//! Session orchestrator: builds a multi-source × multi-destination audio graph, drives the
//! realtime pipeline, manages the network bridge and writes status/latency reports.
//!
//! 会话不再是「两条固定路由」，而是一张图：
//!
//! ```text
//! 本机采集（麦克风 / 系统回放） ─┐
//! 客户端 1 的上行音频 ───────────┼─▶ 目的地：本机扬声器 / 虚拟麦克风 / 指定客户端
//! 客户端 2 的上行音频 ───────────┘
//! ```
//!
//! 每条「源 → 目的地」边都可以在运行时开关（[`SessionControl::set_forward`]），因此服务端
//! 可以决定「自己采到的声音推给哪几个客户端」「每个客户端的声音播到哪个设备或转发给谁」，
//! 客户端则决定自己的播放设备与是否播放。转发按独立流编码（每个源一个 Opus 编码器），
//! 不做混音广播。

use crate::diagnostics::{empty_diagnostics, PipelineDiagnostics, PipelineProbe};
use crate::io_adapter::{ResamplingSink, ResamplingSource};
use crate::linktest::{
    decode_probe, LinkTestOptions, LinkTestRecorder, LinkTestSender, LinkTestStatus,
    LinkTestSummary,
};
use crate::network::{
    spawn_network_bridge, ClientId, ClientSnapshot, InboundPacket, NetworkBridge, OutboundAudio,
    OutboundSender,
};
use micweave_aec::{
    create_engine, validate_aec_format, AecDiagnostics, AecOutputStats, AecStage, AecTelemetry,
};
#[cfg(target_os = "windows")]
use micweave_audio::WasapiLoopbackSource;
use micweave_audio::{
    list_input_devices, list_output_devices, CpalSink, CpalSource, NullSink, PacedSource,
    SilenceSource, SineSource,
};
use micweave_core::{
    AudioFormat, AudioSink, AudioSource, Config, EndpointConfig, Error, LatencyStats,
    LatencyTracker, ProcessingConfig, ProcessingStage, Result,
};
use micweave_transport::{DecodeKind, FrameType, OpusEncoder, ReceiverPipeline};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteReport {
    pub name: String,
    pub mode: String,
    pub frames: u64,
    pub samples: u64,
    pub underruns: u64,
    pub concealed_frames: u64,
    /// Resolved hardware device bound to this route (source first, then sink).
    pub device: Option<String>,
    /// `"ok"` while the bound device is alive, `"degraded"` after it disappeared.
    pub device_state: String,
    /// Number of hot-plug events (loss, reattach, default-device switch) observed.
    pub hotplug_events: u64,
    /// Live level in dBFS for this route: raw input on capture routes, post-AEC on playback routes.
    pub level_db: f32,
    /// 本机目的地上的每一路上游（混音道）统计。
    ///
    /// 有它才能回答「AEC 结果是不是和该客户端的原始音频叠在同一个设备上」：两条道各自
    /// 给出帧数与期望帧数，叠没叠、谁多喂了一眼可见。非本机目的地为空。
    #[serde(default)]
    pub lanes: Vec<LaneReport>,
}

/// 一个本机目的地上的**一路**上游（`remote:<客户端>` / 采集路由名 / `<路由名>#<客户端>`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LaneReport {
    /// 道名（出站分项统计里用的是同一套命名）。
    pub label: String,
    /// 这道送进混音器的帧数。
    pub frames: u64,
    /// 按这道自己的供数时长算，实时供数「应当」有多少帧（`frames` 明显更大 = 喂快了）。
    pub expected_frames: u64,
    /// 因这道积压超过上限而被丢掉的最旧样本数（> 0 = 这一路本身在追不上）。
    pub dropped_samples: u64,
}

/// 一个已配对客户端的实时状态（服务端视角；客户端视角只有一条「服务端」记录）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientStatus {
    pub id: ClientId,
    pub addr: String,
    pub name: Option<String>,
    /// True while audio from this client arrived within the last second.
    pub capturing: bool,
    /// Smoothed level of the audio decoded from this client, dBFS —— 也就是**处理之前**的
    /// 原始上行电平（诊断报告与采集端用；界面客户端行不再显示它）。
    pub level_db: f32,
    /// **处理后**（AEC + 音量）那一路的电平，dBFS：界面客户端行只显示这一份。
    #[serde(default)]
    pub processed_level_db: f32,
    /// 这个客户端那一路上「处理后」信号的线性增益（界面唯一一个音量滑块，1.0 = 原样）。
    #[serde(default = "unity_gain")]
    pub volume: f32,
    pub rx_frames: u64,
    /// Instantaneous inbound / outbound throughput attributed to this client.
    pub rx_kbps: f64,
    pub tx_kbps: f64,
    /// 这个客户端自会话开始累计的负载字节（不含包头）。
    #[serde(default)]
    pub rx_bytes: u64,
    #[serde(default)]
    pub tx_bytes: u64,
    /// 这路音频的去向（本机目的地名和/或 `remote:N`，逗号分隔）。
    pub destination: Option<String>,
    /// 对端音频序号的跳变次数 / 跳过的帧数（不为 0 说明对端序号本身不连续）。
    #[serde(default)]
    pub seq_jumps: u64,
    #[serde(default)]
    pub seq_jump_frames: u64,
    /// 序号重复 / 回退次数。
    #[serde(default)]
    pub seq_duplicates: u64,
    #[serde(default)]
    pub seq_backwards: u64,
}

/// 一条出站流的分项统计（状态里的「出站构成」）。
///
/// 只有一个 `tx_kbps` 时看不出这些字节是谁发出去的：曾经出现「没点开始采集、对端仍收到
/// ~30 KB/s」，却无法判断是原始推流、AEC 回传还是客户端音频转发造成的。这里按流逐条列出，
/// 总速率 ≈ 各条之和（保活包负载为 0，本来就不计入；丢包会让总速率略小）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TxStreamStatus {
    /// 流名：源路由名（原始推流 / AEC 落地），或 `remote:<客户端>`（客户端音频转发）。
    pub label: String,
    /// `push` = 本机采集原始推流；`aec` = AEC 处理后的近端音频；`forward` = 客户端音频转发；
    /// `linktest` = 通讯数据测试的探测包。
    pub kind: String,
    pub stream_id: u16,
    /// 收件客户端编号（只落在本机输出设备的流为空）。
    pub targets: Vec<ClientId>,
    /// 自会话开始累计的负载字节（不含 UDP/IP 包头）。
    pub bytes: u64,
    /// 最近一个采样窗口的速率（kbit/s，按真实间隔换算）。
    pub kbps: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkStatus {
    pub local_addr: String,
    pub peer_addr: String,
    /// Role this endpoint played: listen (server) or connect (client).
    pub role: String,
    /// True while at least one client is paired.
    pub connected: bool,
    pub dropped_outbound: u64,
    /// Audio frames received from the peer since the session started.
    pub rx_frames: u64,
    /// Milliseconds since the last audio packet from the peer (`null` = never received).
    pub last_packet_ms: Option<f64>,
    /// True while the peer is actively sending audio, i.e. the peer is capturing.
    pub peer_active: bool,
    /// Audio payload bytes sent / received since the session started.
    pub tx_bytes: u64,
    pub rx_bytes: u64,
    /// Instantaneous throughput in kbit/s, resampled every status write.
    ///
    /// 只算音频负载（`payload`），不含 UDP/IP 包头的开销，也不含保活包（其负载为 0）。
    pub tx_kbps: f64,
    pub rx_kbps: f64,
    /// 每个已配对客户端的独立状态（服务端会有多条）。
    pub clients: Vec<ClientStatus>,
    /// 出站流的构成：每条流一行，`kbps` 之和应当等于 `tx_kbps`。
    #[serde(default)]
    pub tx_streams: Vec<TxStreamStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AecStatus {
    pub enabled: bool,
    pub bypassed: bool,
    /// Backend actually instantiated in the pipeline (`pfda-cpu`, `localvqe-cpu`, …).
    pub backend: String,
    /// Stage latency: resampling round trip plus one AEC hop.
    pub algorithmic_latency_ms: f64,
    /// 手填的参考延迟覆盖值（`aec.delay_ms`）。
    ///
    /// 正常应为 0：参考-近端时间差由引擎自动估计（见 [`Self::engine`]）。这个值只在
    /// 自动估计失效时作为后备，等于「先手动把参考推后多少毫秒」。
    pub delay_ms: f64,
    /// 引擎级诊断快照：自动估计的延迟、ERLE 曲线、双讲/削波指标、滤波器尾巴。
    ///
    /// `None` = 引擎不提供（或还没产出）。界面「AEC 自检」与诊断报告都读这一份。
    #[serde(default)]
    pub engine: Option<AecDiagnostics>,
    /// Live ERLE estimate in dB once the canceller has processed frames.
    pub erle_db: Option<f32>,
    /// ERLE 的最小 / 最大 / 均值（dB），诊断报告用来判断「收敛了没有」。
    #[serde(default)]
    pub erle_min_db: Option<f32>,
    #[serde(default)]
    pub erle_max_db: Option<f32>,
    #[serde(default)]
    pub erle_mean_db: Option<f32>,
    /// 参与统计的 ERLE 样本数（AEC hop 数）。
    #[serde(default)]
    pub erle_samples: u64,
    /// 最近一帧远端参考电平（dBFS）。
    #[serde(default)]
    pub reference_level_db: Option<f32>,
    /// 整段平均的远端参考电平（dBFS，按能量累加，不是取最后一帧）。
    ///
    /// 「参考-近端电平差」这种结论必须用整段平均：最后一帧可能正好落在静音间隙里，
    /// 直接相减得到的是「两个随机时刻的电平差」，不是回声路径的增益差。
    #[serde(default)]
    pub reference_mean_level_db: Option<f32>,
    /// 参考信号里全静音帧的占比（0..=1）。接近 1 说明对端根本在放空。
    #[serde(default)]
    pub reference_silent_ratio: f64,
    /// 最近一帧近端电平（dBFS，客户端上行，进 AEC 之前）。
    #[serde(default)]
    pub mic_level_db: Option<f32>,
    /// 整段平均的近端电平（dBFS，客户端上行，进 AEC 之前，按能量累加）。
    #[serde(default)]
    pub mic_mean_level_db: Option<f32>,
    /// 是否真的收到过有声音的远端参考（false = 整条 AEC 在透传）。
    #[serde(default)]
    pub reference_seen: bool,
    /// 当前是否在真正跑 AEC 处理（false = 无参考透传）。
    #[serde(default)]
    pub processing: bool,
    /// AEC 已处理的 hop 数（所有客户端实例之和）。
    #[serde(default)]
    pub hops: u64,
    /// AEC 输出路径自检：输入/输出样本数、补零/丢弃、重采样比例、与近端的对齐度。
    ///
    /// 「开启 AEC 就听不清」先看这一块：样本数不相等、补零或丢弃不为 0、重采样比例不是
    /// 整数、互相关低，都说明是输出路径把声音做坏了，而不是消回不够。
    #[serde(default)]
    pub output: AecOutputStats,
    /// 按客户端的 AEC 实例状态：每个客户端一套独立引擎与延迟。
    #[serde(default)]
    pub clients: Vec<ClientAecStatus>,
}

/// 一条「源 → 目的地」转发边。
///
/// 源的名字：本机采集路由的路由名，或 `remote:<ClientId>`（客户端声音）。
/// 目的地的名字：本机播放路由的路由名，或 `remote:<ClientId>`（转发给该客户端）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForwardEdge {
    pub from: String,
    pub to: String,
    pub enabled: bool,
}

/// 单个客户端的 AEC 设置（按客户端编号保存在 [`SessionControl`] 里）。
///
/// 每个客户端的回声路径（外放设备、系统混音延迟）都不一样，所以延迟、开关与**参考设备**
/// 都按客户端存。
#[derive(Debug, Clone, PartialEq)]
pub struct ClientAecSettings {
    /// 是否为这个客户端启用 AEC。
    ///
    /// 参考 = **该客户端选定的系统回环**（电脑实际放出来的声音）；近端 = 该客户端上传并
    /// 解码后的音频。两者都不是「本机麦克风」，也与该客户端的声音落到哪里无关。
    pub enabled: bool,
    /// 「测试回声」实测的回声延迟（毫秒），作为该客户端 AEC 的初始参考延迟。
    pub delay_ms: Option<f64>,
    /// 参考（系统回环）的设备名：`None` = 系统默认播放设备（随系统默认实时跟随）。
    pub reference_device: Option<String>,
}

impl ClientAecSettings {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            delay_ms: None,
            reference_device: None,
        }
    }
}

/// 一个客户端 AEC 实例的运行状态（状态文件 / 诊断报告的来源）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientAecStatus {
    pub id: ClientId,
    pub enabled: bool,
    /// 「测试回声」实测、并已作为初始延迟下发给引擎的值（毫秒）。
    pub measured_delay_ms: Option<f64>,
    /// 引擎里**实际生效**的初始参考延迟（毫秒，量化到 16 kHz 采样点）。
    pub applied_delay_ms: f64,
    /// 引擎自动估计出的参考延迟（毫秒）。
    pub estimated_delay_ms: f64,
    pub delay_confidence: f32,
    /// 主峰 lag 上近端与参考的归一化互相关（第二条采信证据）。
    pub delay_correlation: f32,
    /// 采信 / 真正改写 / 尝试估计的次数。
    pub delay_accepts: u64,
    pub delay_updates: u64,
    pub delay_searches: u64,
    /// 当前是否在真正跑 AEC（false = 没有参考或没有近端，整条在透传）。
    pub processing: bool,
    pub reference_seen: bool,
    pub hops: u64,
    pub erle_db: Option<f32>,
    pub reference_level_db: Option<f32>,
    pub reference_mean_level_db: Option<f32>,
    pub reference_silent_ratio: f64,
    pub mic_level_db: Option<f32>,
    pub mic_mean_level_db: Option<f32>,
    /// 参考取自哪台**输出设备的系统回环**（实际打开的设备名）。
    ///
    /// `None` = 这个客户端的参考采流还没打开（设备不存在、还没开始采、或该客户端没启用 AEC）：
    /// 此时 AEC 整条在透传，状态与报告必须明说「未处理」，不能让人以为已经消了。
    #[serde(default)]
    pub reference_device: Option<String>,
    /// 该客户端**选的**参考设备名（`None` = 系统默认播放设备）。
    ///
    /// 与 [`Self::reference_device`] 配合使用：选「系统默认」时后者是解析出来的具体设备名，
    /// 前者说明这是「跟随默认」。
    #[serde(default)]
    pub reference_selected: Option<String>,
    /// 从参考回环采到的样本数（0 = 还没采到任何东西 → 无参考，AEC 未处理）。
    #[serde(default)]
    pub reference_frames: u64,
    /// 参考回环**打不开**的原因（设备不存在、被别的进程独占……）。
    ///
    /// 与 [`Self::reference_device`] 互补：打开成功时是 `None`；打不开时这里写出具体原因，
    /// 界面与报告才能把「未处理：没有参考」解释成「哪台设备、为什么打不开」，而不是只留一个 0。
    #[serde(default)]
    pub reference_error: Option<String>,
    /// 刚刚换过参考设备、滤波器正在**重新对齐**（界面据此提示，约 5 s 后自动消失）。
    #[serde(default)]
    pub realigning: bool,
    /// 这个客户端累计**换过几次参考设备**（每次都会重建滤波器并重新收敛）。
    ///
    /// 报告里用来说明「为什么这一轮的 ERLE/延迟和上一轮对不上」：换过一次就是重新开始。
    #[serde(default)]
    pub realign_count: u64,
    /// AEC 输出路径自检（与「消回效果」并列的证据：样本数、补零、丢弃、重采样比例、对齐度）。
    #[serde(default)]
    pub output: AecOutputStats,
}

/// 一个客户端 AEC 的运行时：独立的引擎、滤波器与延迟。
///
/// 语义（0.4.0 起）：
///
/// * **参考** = **该客户端选定的系统回环**（电脑实际放出来的声音，按客户端各选一台设备）；
/// * **近端** = 这个客户端上传并解码后的音频（人声 + 房间里被它收回去的外放声 + 环境噪声）；
/// * **输出** = 消完回声的上行，仍然按该客户端那一行的「去向」落地/转发，且不回传原客户端。
///
/// 参考由 [`ReferenceSource`] 采集、在 [`Graph::tick`] 第 2 步（客户端上行）与近端汇合，
/// 因此每个客户端的参考设备、延迟与收敛过程互不影响。
struct ClientAecNode {
    settings: ClientAecSettings,
    stage: AecStage,
    telemetry: Arc<AecTelemetry>,
    /// 参考/近端的原始采样（诊断导出用）。
    tap: Arc<micweave_aec::AecPcmTap>,
    backend: String,
    algorithmic_latency_ms: f64,
    /// 换过参考设备后开始「重新对齐」的时刻（滤波器已重建，界面据此提示）。
    realign_since: Option<Instant>,
    /// 累计换过几次参考设备（节点会被重建，所以由 `sync_client_aec` 把旧值带过来）。
    realign_count: u64,
}

impl ClientAecNode {
    fn new(cfg: &Config, settings: ClientAecSettings) -> Result<Self> {
        let format = AudioFormat::new(cfg.session.sample_rate, cfg.session.channels);
        validate_aec_format(&format)?;
        let engine = create_engine(&cfg.aec)?;
        let telemetry = Arc::new(AecTelemetry::new());
        let delay_ms = settings.delay_ms.unwrap_or(cfg.aec.delay_ms);
        let mut stage =
            AecStage::with_options(format, engine, cfg.aec.bypass, delay_ms, telemetry.clone())?;
        // 原始采样按**会话原始采样率**记录（不降到 AEC 的 16 kHz）：离线分析要能直接看
        // 波形、电平与噪声底，重采样会把这三样都改掉。
        let tap = Arc::new(micweave_aec::AecPcmTap::new(
            micweave_aec::PCM_SECONDS,
            format.sample_rate,
        ));
        stage.set_pcm_tap(tap.clone());
        Ok(Self {
            backend: stage.backend_name().to_string(),
            algorithmic_latency_ms: stage.algorithmic_latency_ms(),
            settings,
            stage,
            telemetry,
            tap,
            realign_since: None,
            realign_count: 0,
        })
    }

    /// 换过参考设备 → 滤波器已重建，从此刻起算「正在重新对齐」。
    fn mark_realigning(&mut self) {
        self.realign_since = Some(Instant::now());
    }

    fn realigning(&self) -> bool {
        self.realign_since
            .map(|at| at.elapsed() < REALIGN_HINT_WINDOW)
            .unwrap_or(false)
    }

    fn status(&self, id: ClientId) -> ClientAecStatus {
        let diag = self.telemetry.diagnostics();
        ClientAecStatus {
            id,
            enabled: self.settings.enabled,
            measured_delay_ms: self.settings.delay_ms,
            applied_delay_ms: self.stage.reference_delay_ms(),
            estimated_delay_ms: diag
                .as_ref()
                .map(|d| d.estimated_delay_ms as f64)
                .unwrap_or(0.0),
            delay_confidence: diag.as_ref().map(|d| d.delay_confidence).unwrap_or(0.0),
            delay_correlation: diag.as_ref().map(|d| d.delay_correlation).unwrap_or(0.0),
            delay_accepts: diag.as_ref().map(|d| d.delay_accepts).unwrap_or(0),
            delay_updates: diag.as_ref().map(|d| d.delay_updates).unwrap_or(0),
            delay_searches: diag.as_ref().map(|d| d.delay_searches).unwrap_or(0),
            processing: self.telemetry.processing(),
            reference_seen: self.telemetry.reference_seen(),
            hops: self.telemetry.hops(),
            erle_db: self.telemetry.erle_db(),
            reference_level_db: self.telemetry.reference_level_db(),
            reference_mean_level_db: self.telemetry.reference_mean_level_db(),
            reference_silent_ratio: self.telemetry.reference_silent_ratio(),
            mic_level_db: self.telemetry.mic_level_db(),
            mic_mean_level_db: self.telemetry.mic_mean_level_db(),
            // 参考采流的情况由 [`build_aec_status`] 从会话图里补齐（这里只有引擎自己的账）。
            reference_device: None,
            reference_selected: self.settings.reference_device.clone(),
            reference_frames: 0,
            reference_error: None,
            realigning: self.realigning(),
            realign_count: self.realign_count,
            output: self.stage.output_stats(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusFile {
    pub pid: u32,
    pub name: String,
    pub running: bool,
    pub started_at_unix: u64,
    pub uptime_secs: f64,
    pub session_format: AudioFormat,
    pub routes: Vec<RouteReport>,
    pub tick_latency: LatencyStats,
    pub network: Option<NetworkStatus>,
    pub aec: AecStatus,
    /// 当前所有可用的转发边（含被关闭的），界面据此渲染「去向」多选。
    #[serde(default)]
    pub forwards: Vec<ForwardEdge>,
    /// 通讯数据测试（链路探测）状态：接收端文件路径与汇总。
    #[serde(default)]
    pub link_test: Option<LinkTestStatus>,
    /// 管线诊断：采集 / 编码 / 发送 / 接收 / 解码 / 播放每一级的实时指标与结论。
    #[serde(default)]
    pub pipeline: Option<PipelineDiagnostics>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionReport {
    pub name: String,
    pub duration_secs: f64,
    pub routes: Vec<RouteReport>,
    pub tick_latency: LatencyStats,
    pub network: Option<NetworkStatus>,
    pub aec: AecStatus,
    /// 会话收尾时的管线诊断（与状态文件里的同一份）。
    pub pipeline: PipelineDiagnostics,
}

/// 会话运行时控制：采集开关 + 转发边开关 + 校准目标客户端。
///
/// 会话线程每个 tick 检查 [`SessionControl::version`]，只有变化时才重建路由表，
/// 因此界面上的开关是即时的，又不会在音频路径上每帧加锁。
pub struct SessionControl {
    capture: Arc<AtomicBool>,
    version: AtomicU64,
    edges: Mutex<BTreeMap<(String, String), bool>>,
    tap_client: Mutex<Option<ClientId>>,
    /// 待启动的通讯数据测试（被会话线程取走后清空）。
    link_test: Mutex<Option<LinkTestOptions>>,
    /// 每个客户端的 AEC 设置（按客户端编号）。界面按客户端一行开关，写入这里，
    /// 会话线程发现版本变化后重建/更新对应的 AEC 实例。
    aec_clients: Mutex<BTreeMap<ClientId, ClientAecSettings>>,
    /// 新客户端的 AEC 默认开关（会话启动时取 `aec.enabled`）。
    aec_default_enabled: AtomicBool,
    /// 新客户端的默认参考设备（会话启动时取 `aec.reference_device`，`None` = 系统默认）。
    aec_default_reference: Mutex<Option<String>>,
    /// 每个客户端 AEC 的原始采样缓冲（诊断导出写 WAV 用）。
    aec_taps: Mutex<BTreeMap<ClientId, Arc<micweave_aec::AecPcmTap>>>,
    /// 每个客户端那一路上「处理后」信号的增益（界面上唯一一个音量滑块）。
    volumes: Mutex<BTreeMap<ClientId, f32>>,
}

impl SessionControl {
    pub fn new(capture: Arc<AtomicBool>) -> Self {
        Self {
            capture,
            version: AtomicU64::new(1),
            edges: Mutex::new(BTreeMap::new()),
            tap_client: Mutex::new(None),
            link_test: Mutex::new(None),
            aec_clients: Mutex::new(BTreeMap::new()),
            aec_default_enabled: AtomicBool::new(false),
            aec_default_reference: Mutex::new(None),
            aec_taps: Mutex::new(BTreeMap::new()),
            volumes: Mutex::new(BTreeMap::new()),
        }
    }

    /// 登记某个客户端 AEC 的原始采样缓冲（诊断导出时按客户端写 WAV）。
    fn register_aec_tap(&self, client: ClientId, tap: Arc<micweave_aec::AecPcmTap>) {
        if let Ok(mut guard) = self.aec_taps.lock() {
            guard.insert(client, tap);
        }
    }

    /// 当前所有客户端的原始采样缓冲快照（导出诊断时用）。
    pub fn aec_taps(&self) -> BTreeMap<ClientId, Arc<micweave_aec::AecPcmTap>> {
        self.aec_taps
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// 会话启动时用配置里的总开关作为「新客户端」的默认值。
    pub fn set_aec_default_enabled(&self, enabled: bool) {
        self.aec_default_enabled.store(enabled, Ordering::Relaxed);
        self.bump();
    }

    /// 会话启动时用配置里的参考设备作为「新客户端」的默认值（`None` = 系统默认）。
    pub fn set_aec_default_reference(&self, device: Option<String>) {
        if let Ok(mut guard) = self.aec_default_reference.lock() {
            *guard = device;
        }
        self.bump();
    }

    fn aec_defaults(&self) -> (bool, Option<String>) {
        (
            self.aec_default_enabled.load(Ordering::Relaxed),
            self.aec_default_reference
                .lock()
                .ok()
                .and_then(|guard| guard.clone()),
        )
    }

    /// 某个客户端当前的 AEC 设置（没有显式设置过就用默认开关与默认参考设备）。
    pub fn client_aec(&self, client: ClientId) -> ClientAecSettings {
        if let Some(settings) = self
            .aec_clients
            .lock()
            .ok()
            .and_then(|g| g.get(&client).cloned())
        {
            return settings;
        }
        let (enabled, reference) = self.aec_defaults();
        ClientAecSettings {
            enabled,
            delay_ms: None,
            reference_device: reference,
        }
    }

    /// 改某个客户端的 AEC 开关。
    pub fn set_client_aec(&self, client: ClientId, enabled: bool) {
        if let Ok(mut guard) = self.aec_clients.lock() {
            let defaults = self.aec_defaults();
            let entry = guard.entry(client).or_insert_with(|| ClientAecSettings {
                enabled: defaults.0,
                delay_ms: None,
                reference_device: defaults.1,
            });
            entry.enabled = enabled;
        }
        self.bump();
    }

    /// 改某个客户端的参考设备（系统回环）：`None` = 系统默认播放设备。
    ///
    /// 运行中改也立即生效：会话线程下一次同步就重开参考采流并重建该客户端的 AEC
    /// （滤波器重置 → 重新对齐），不需要重连。
    pub fn set_client_aec_reference(&self, client: ClientId, device: Option<String>) {
        if let Ok(mut guard) = self.aec_clients.lock() {
            let defaults = self.aec_defaults();
            let entry = guard.entry(client).or_insert_with(|| ClientAecSettings {
                enabled: defaults.0,
                delay_ms: None,
                reference_device: defaults.1.clone(),
            });
            entry.reference_device = device;
        }
        self.bump();
    }

    /// 把「测试回声」的实测值作为该客户端的初始参考延迟（下一次路由重建时生效）。
    pub fn set_client_aec_delay(&self, client: ClientId, ms: f64) {
        if let Ok(mut guard) = self.aec_clients.lock() {
            let defaults = self.aec_defaults();
            let entry = guard.entry(client).or_insert_with(|| ClientAecSettings {
                enabled: defaults.0,
                delay_ms: None,
                reference_device: defaults.1,
            });
            entry.delay_ms = Some(ms.clamp(0.0, 1_000.0));
            entry.enabled = true;
        }
        self.bump();
    }

    pub fn capture(&self) -> &Arc<AtomicBool> {
        &self.capture
    }

    /// 某个客户端的音量（线性增益，1.0 = 原样）。没有设置过就是 1.0。
    pub fn client_volume(&self, client: ClientId) -> f32 {
        self.volumes
            .lock()
            .ok()
            .and_then(|guard| guard.get(&client).copied())
            .unwrap_or(1.0)
    }

    /// 改某个客户端的音量（作用于**处理之后**、这一路要出去的信号，范围 0..=4）。
    ///
    /// 运行中改立即生效：下一个 tick 就按新增益算，不需要重连。
    pub fn set_client_volume(&self, client: ClientId, gain: f32) {
        if let Ok(mut guard) = self.volumes.lock() {
            if (gain - 1.0).abs() < 1e-4 {
                guard.remove(&client);
            } else {
                guard.insert(client, gain.clamp(0.0, 4.0));
            }
        }
        self.bump();
    }

    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Relaxed)
    }

    fn bump(&self) {
        self.version.fetch_add(1, Ordering::Relaxed);
    }

    /// 开/关一条转发边。`to`/`from` 用 [`ForwardEdge`] 里说明的名字。
    ///
    /// 客户端声音（`from = remote:<id>`）的落地目标**三选一**：打开一条新目标会顺手关掉
    /// 这个客户端其余的边，所以调用方不可能凑出「同时写虚拟声卡 + 转发」这种组合。
    /// 本机采集（`from` = 采集路由名）不受影响：一份采集可以推给多个客户端。
    pub fn set_forward(&self, from: &str, to: &str, enabled: bool) {
        if let Ok(mut guard) = self.edges.lock() {
            if enabled && remote_source(from).is_some() {
                for ((other_from, other_to), on) in guard.iter_mut() {
                    if *on && other_from == from && other_to != to {
                        *on = false;
                    }
                }
            }
            guard.insert((from.to_string(), to.to_string()), enabled);
        }
        self.bump();
    }

    /// 当前所有转发边（默认边由会话线程计算，这里只有用户显式改过的）。
    pub fn forwards(&self) -> Vec<ForwardEdge> {
        self.edges
            .lock()
            .map(|guard| {
                guard
                    .iter()
                    .map(|((from, to), enabled)| ForwardEdge {
                        from: from.clone(),
                        to: to.clone(),
                        enabled: *enabled,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 回声延迟校准只记录这个客户端回传的音频（`None` = 所有对端）。
    pub fn set_tap_client(&self, client: Option<ClientId>) {
        if let Ok(mut guard) = self.tap_client.lock() {
            *guard = client;
        }
    }

    fn tap_client(&self) -> Option<ClientId> {
        self.tap_client.lock().ok().and_then(|guard| *guard)
    }

    /// 安排一次通讯数据测试：会话线程下一 tick 开始按节奏发包，对端收到后写文件。
    pub fn start_link_test(&self, opts: LinkTestOptions) {
        if let Ok(mut guard) = self.link_test.lock() {
            *guard = Some(opts);
        }
    }

    fn take_link_test(&self) -> Option<LinkTestOptions> {
        self.link_test
            .lock()
            .ok()
            .and_then(|mut guard| guard.take())
    }
}

pub struct SessionOptions {
    pub config: Config,
    pub synthetic: bool,
    pub duration: Option<Duration>,
    pub status_path: PathBuf,
    pub stop: Arc<AtomicBool>,
    /// In-memory copy of the status file, used by embedders (FFI) that cannot read the file.
    pub status_sink: Option<Arc<Mutex<StatusFile>>>,
    /// Optional recorder for peer audio, used by echo-delay calibration.
    pub inbound_tap: Option<Arc<Mutex<crate::calibrate::InboundTap>>>,
    /// Gate for outbound audio: while false the microphone is still drained (so the device keeps
    /// its timing) but nothing is sent. This is the "开始采集" toggle and does not restart the
    /// session, hence the client handshakes survive.
    pub capture: Arc<AtomicBool>,
    /// 运行时转发控制（由 [`SessionHandle`] 共享；直接调用 `run_session` 时可为空）。
    pub control: Option<Arc<SessionControl>>,
}

impl SessionOptions {
    pub fn new(config: Config, status_path: PathBuf) -> Self {
        Self {
            config,
            synthetic: false,
            duration: None,
            status_path,
            stop: Arc::new(AtomicBool::new(false)),
            status_sink: None,
            inbound_tap: None,
            capture: Arc::new(AtomicBool::new(true)),
            control: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RouteMode {
    Local,
    NetworkOut,
    NetworkIn,
}

impl RouteMode {
    fn as_str(&self) -> &'static str {
        match self {
            RouteMode::Local => "local",
            RouteMode::NetworkOut => "network-out",
            RouteMode::NetworkIn => "network-in",
        }
    }
}

/// Simple gain stage.
struct GainStage {
    factor: f32,
    bypassed: bool,
}

impl ProcessingStage for GainStage {
    fn name(&self) -> &str {
        "gain"
    }

    fn process(&mut self, buf: &mut [f32], _format: &AudioFormat) -> Result<()> {
        if !self.bypassed {
            for s in buf.iter_mut() {
                *s *= self.factor;
            }
        }
        Ok(())
    }

    fn reset(&mut self) {}

    fn is_bypassed(&self) -> bool {
        self.bypassed
    }

    fn set_bypass(&mut self, bypassed: bool) {
        self.bypassed = bypassed;
    }
}

/// 单个 tick 里从采集设备读数据的时间预算。
///
/// 读设备本身是非阻塞的，正常情况一次就返回 0；只有会话线程被拖慢之后才有积压。给一段
/// 时间预算而不是「最多读几次」，才能在缓冲积压时一次追平，又不至于让播放侧等到饿死。
const CAPTURE_DRAIN_BUDGET: Duration = Duration::from_millis(3);

/// 采集积压超过这么多帧（20 ms 帧约 1 秒）就认为落后太多，宁可丢掉最旧的一段。
const MAX_BACKLOG_FRAMES: usize = 50;

/// 积压超限时保留最新的帧数（约 100 ms）。
const BACKLOG_KEEP_FRAMES: usize = 5;

/// 播放混音里每一路上游最多保留的帧数（20 ms 帧约 100 ms）。
///
/// 上游偶发追平（采集积压、AEC 刚打完底）时，多出来的这段延迟不必永久留在播放侧：
/// 超过上限就丢掉最旧的一段，宁可少听 100 ms 也不要把缓冲深度攒成秒级。
const SINK_LANE_FRAMES: usize = 5;

/// 播放侧一次 tick 最多允许「补写」多少帧。
///
/// 输出速率按真实时间发配额（见 [`SinkNode::flush_at`]），积压的配额不能无限攒：会话线程
/// 被系统停顿 1 s 之后一次补写 50 帧，会把播放环形缓冲顶到容量上限。
const SINK_BURST_FRAMES: f64 = 3.0;

/// 采集设备打开失败后的重试间隔。
///
/// 打开设备可能阻塞几百毫秒（Android AAudio 尤其明显）。失败后每个 tick 都重试会让会话
/// 线程几乎一直卡在打开设备上，采集只剩零星几帧。
const OPEN_RETRY_BACKOFF: Duration = Duration::from_secs(1);

/// 播放目的地超过这么久没写进过任何数据，就认为它「空闲」。
///
/// 空闲期设备回调读空是正常现象（设备开着但这一路没接通），不能记成欠载：一个始终没接
/// 源的目的地一秒能攒 50 次假欠载，报告里的「播放侧欠载 799 次」大半来自这种口径错误。
const SINK_IDLE_BASELINE: Duration = Duration::from_millis(500);

/// 换过参考设备后，「正在重新对齐」提示持续多久。
///
/// 参考一换，滤波器与延迟估计都要从头收敛；这里只在界面上给出一个如实的提示窗口，
/// 不是判据（判据永远是用户听感）。
const REALIGN_HINT_WINDOW: Duration = Duration::from_secs(5);

/// How often the session compares the bound devices with the live device list.
const DEVICE_PROBE_INTERVAL: Duration = Duration::from_secs(2);

/// 状态（内存副本）的刷新间隔。
///
/// 0.4.0 起从 1 s 提到 100 ms：界面上的电平与音量必须跟手，1 Hz 只能是「一秒跳一格」。
/// 内存副本供嵌入方（FFI / 界面）直接读，不经过文件，所以高频更新很便宜。
const STATUS_PUBLISH_INTERVAL: Duration = Duration::from_millis(100);

/// 状态**文件**的落盘间隔（外部工具 / 命令行读它）。
///
/// 序列化整份状态再写盘比更新内存副本贵得多，而且外部读者不需要 10 Hz 的粒度；
/// 分成两个节奏后，界面跟手，磁盘与 CPU 也不必跟着翻十倍。
const STATUS_FILE_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeviceState {
    /// 采集关闭：设备根本没打开（不用麦克风时不占用设备）。
    Idle,
    Ok,
    Degraded,
}

impl DeviceState {
    fn as_str(&self) -> &'static str {
        match self {
            DeviceState::Idle => "idle",
            DeviceState::Ok => "ok",
            DeviceState::Degraded => "degraded",
        }
    }
}

/// 出站流的种类（状态里「出站构成」的分类依据）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TxKind {
    /// 本机采集的原始推流（用户勾了「开始采集 → 该客户端」）。
    Push,
    /// 客户端上行音频（开了 AEC 时是消完回声的那一版）转发给别的客户端。
    Forward,
    /// 通讯数据测试的探测包。
    LinkTest,
}

impl TxKind {
    fn as_str(self) -> &'static str {
        match self {
            TxKind::Push => "push",
            TxKind::Forward => "forward",
            TxKind::LinkTest => "linktest",
        }
    }
}

/// 一个本机上行源 → 某个客户端的 Opus 编码流。
///
/// 每个源只有一个编码器：同一帧编码一次后发给所有目标客户端（每路独立单播，不混音）。
struct RemoteOut {
    stream_id: u16,
    kind: TxKind,
    encoder: OpusEncoder,
    seq: u32,
    timestamp: u64,
    frame_samples: usize,
    channels: u16,
    payload: Vec<u8>,
    frames: u64,
    /// 累计真正发出去的负载字节（按实际收件客户端数计，不含包头）。
    tx_bytes: u64,
    /// 最近一次发送的收件客户端，状态里显示这条流去了谁那里。
    targets: BTreeSet<ClientId>,
}

impl RemoteOut {
    fn new(
        stream_id: u16,
        kind: TxKind,
        format: AudioFormat,
        frame_ms: usize,
        bitrate: u32,
        fec: bool,
    ) -> Result<Self> {
        let mut encoder = OpusEncoder::new(format, frame_ms, bitrate, fec)?;
        if fec {
            // Opus 只有在知道预期丢包率时才会真正分配 in-band FEC 的冗余比特；
            // 不设置的话 `fec = true` 只是白打开一个不生效的开关。
            encoder.set_packet_loss_percent(10)?;
        }
        Ok(Self {
            stream_id,
            kind,
            encoder,
            seq: 0,
            timestamp: 0,
            frame_samples: format.frame_samples(),
            channels: format.channels,
            payload: vec![0u8; 1500],
            frames: 0,
            tx_bytes: 0,
            targets: BTreeSet::new(),
        })
    }

    fn send(
        &mut self,
        frame: &[f32],
        targets: &BTreeSet<ClientId>,
        tx: Option<&OutboundSender>,
    ) -> Result<usize> {
        let n = self.encoder.encode(frame, &mut self.payload)?;
        if let Some(tx) = tx {
            let mut delivered = 0u64;
            for id in targets {
                if tx.send(OutboundAudio {
                    target: Some(*id),
                    stream_id: self.stream_id,
                    seq: self.seq,
                    timestamp: self.timestamp,
                    frame_type: FrameType::Opus,
                    payload: self.payload[..n].to_vec(),
                }) {
                    delivered += 1;
                }
            }
            self.tx_bytes += n as u64 * delivered;
        }
        self.targets.clear();
        self.targets.extend(targets.iter().copied());
        self.seq = self.seq.wrapping_add(1);
        self.timestamp += (self.frame_samples / self.channels as usize) as u64;
        self.frames += 1;
        Ok(n)
    }
}

/// 一次 `RemoteIn::pump` 解出的帧数明细（用于诊断补偿占比）。
#[derive(Debug, Clone, Copy, Default)]
struct PumpCounts {
    frames: u64,
    normal: u64,
    fec: u64,
    plc: u64,
}

/// 一个客户端的上行音频解码流（每个 `(客户端, 流)` 一套抖动缓冲与解码器）。
struct RemoteIn {
    pipeline: ReceiverPipeline,
    clock_start: Instant,
    frame_buf: Vec<f32>,
    pending: Vec<f32>,
    rx_frames: u64,
    frames: u64,
    samples: u64,
    /// 解码后的**原始**上行电平（进 AEC 之前）：采集端看的是这一份。
    level_db: f32,
    /// 处理之后（AEC + 音量）这一路的电平：界面客户端行只显示这一份。
    processed_level_db: f32,
}

impl RemoteIn {
    fn new(
        _peer: ClientId,
        _stream: u16,
        format: AudioFormat,
        frame_ms: usize,
        target_ms: u32,
        fec: bool,
    ) -> Result<Self> {
        let min_ms = target_ms.saturating_sub(20).max(frame_ms as u32);
        let max_ms = (target_ms + 20).max(80);
        let pipeline =
            ReceiverPipeline::new(format, frame_ms as u32, target_ms, min_ms, max_ms, fec)?;
        let frame_samples = pipeline.frame_samples();
        Ok(Self {
            pipeline,
            clock_start: Instant::now(),
            frame_buf: vec![0.0; frame_samples],
            pending: Vec::with_capacity(frame_samples * 4),
            rx_frames: 0,
            frames: 0,
            samples: 0,
            level_db: -100.0,
            processed_level_db: -100.0,
        })
    }

    fn now_ms(&self) -> f64 {
        self.clock_start.elapsed().as_secs_f64() * 1000.0
    }

    fn push(&mut self, pkt: &InboundPacket) {
        let now_ms = self.now_ms();
        self.pipeline.push(
            pkt.seq,
            pkt.timestamp,
            pkt.frame_type,
            pkt.payload.clone(),
            now_ms,
        );
        self.rx_frames += 1;
    }

    fn pump(&mut self) -> PumpCounts {
        let now_ms = self.now_ms();
        let mut counts = PumpCounts::default();
        while let Some(res) = self.pipeline.pull(now_ms, &mut self.frame_buf) {
            self.pending
                .extend_from_slice(&self.frame_buf[..res.samples]);
            self.frames += 1;
            self.samples += res.samples as u64;
            counts.frames += 1;
            match res.kind {
                DecodeKind::Normal => counts.normal += 1,
                DecodeKind::Fec => counts.fec += 1,
                DecodeKind::Plc => counts.plc += 1,
            }
        }
        counts
    }

    fn concealed(&self) -> u64 {
        let s = self.pipeline.stats();
        s.plc + s.fec
    }
}

/// 一个本机采集源（麦克风 / 系统回放 / 测试音）。
///
/// `source` 为 `None` 表示**采集关闭**：设备没有被打开，系统里也不会显示「麦克风正在使用」。
/// 只有用户点了「开始采集」才会打开设备，关掉后立即释放。
struct SourceNode {
    /// 路由名，同时是转发边里的源名字。
    name: String,
    ep: EndpointConfig,
    source: Option<Box<dyn AudioSource>>,
    stages: Vec<Box<dyn ProcessingStage>>,
    pending: Vec<f32>,
    read_buf: Vec<f32>,
    frame_buf: Vec<f32>,
    frames: u64,
    samples: u64,
    underruns: u64,
    /// 从哪一刻起「攒不够一帧」；用来把真正的断供和「环形缓冲本来就被抽空」区分开。
    starved_since: Option<Instant>,
    device: Option<String>,
    is_default: bool,
    state: DeviceState,
    hotplug_events: u64,
    last_device_probe: Instant,
    /// 设备打开失败后的下次重试时间。
    ///
    /// 打开设备（尤其 Android 的 AAudio）可能阻塞几百毫秒，而失败时如果每个 tick 都重试，
    /// 会话线程就会被反复卡住，采集只剩零星的帧——听感正是「一秒只出一小段声音」。
    next_open_attempt: Instant,
    level_db: f32,
}

/// 一个本机目的地（扬声器 / 虚拟麦克风）。多个源的音频在这里按帧求和后写入设备。
struct SinkNode {
    /// 播放路由名，同时是转发边里的目的地名字。
    name: String,
    ep: EndpointConfig,
    sink: Box<dyn AudioSink>,
    stages: Vec<Box<dyn ProcessingStage>>,
    /// 混音器：每路上游一条队列，写设备前按帧逐样本求和。
    mix: SinkMixer,
    frame_buf: Vec<f32>,
    frames: u64,
    samples: u64,
    /// 最后一次真正写进设备的时刻（`None` = 还没写过，用来识别空闲期）。
    last_write_at: Option<Instant>,
    /// 上一次调用 `flush` 的时刻：输出速率按真实时间发配额（见 [`SinkNode::flush_at`]）。
    last_flush_at: Option<Instant>,
    /// 还没用完的「可以写几帧」配额（单位是帧，带小数）。
    credit_frames: f64,
    /// 播放设备欠载计数基线（只统计自上次对账以来的增量）。
    underrun_baseline: u64,
    /// 累计「该有声音却读空」的次数（空闲期不计，设备重建也不会串账）。
    underruns: u64,
    device: Option<String>,
    is_default: bool,
    state: DeviceState,
    hotplug_events: u64,
    last_device_probe: Instant,
    level_db: f32,
}

/// 一个目的地上的混音器：按**上游流**分道缓冲，写设备时按帧逐样本求和。
///
/// 这里原先是一个 `Vec<f32>`，所有源都往同一个队列 `extend` —— 那是**拼接**，不是求和。
/// 只有一路源时看不出问题；一旦两路同时落到同一个目的地（客户端音频 + 该客户端的 AEC
/// 结果，或者两个客户端都选了同一个本机设备），设备就会收到 2 倍实时的样本：播放环形
/// 缓冲的容量正好是 2 s，于是立刻被写满，之后每一帧只能写进一部分、剩下的被丢掉。
/// 听感正是「断断续续、像颤音，延迟约 2 s」，诊断报告里则是 `ring_depth_ms` 恒等于
/// 2000 ms（= 容量上限）与 `frames_per_sec` ≈ 100（20 ms 帧写了 2 倍）。
///
/// 现在每路上游各存一条队列，写设备前把所有**已凑够一帧**的队头逐样本相加：多路实时
/// 源合起来仍然只写 1 倍实时，各路内容也都还能听见（不会互相把对方顶掉）。
struct SinkMixer {
    /// 上游流键 → 待混音样本。键用 `remote:<id>` / 采集路由名 / `<路由名>#<客户端>`，
    /// 三种命名空间互不重叠，因此「原始音频」与「同一客户端的 AEC 结果」是两条独立的道。
    lanes: BTreeMap<String, VecDeque<f32>>,
    /// 每条道最多保留多少样本（超出丢最旧的）。
    ///
    /// 某一路突然加速（积压追平、AEC 刚打完底）时不能让它把延迟越攒越大：宁可丢掉最旧的
    /// 一小段，也不要让「延迟 = 队列长度」变成秒级。
    lane_cap: usize,
    /// 每道的累计统计（与队列分开存，队列被回收后统计仍然保留）。
    lane_stats: BTreeMap<String, LaneStat>,
}

/// 一条混音道的累计统计（诊断报告用）。
#[derive(Debug, Clone, Default)]
struct LaneStat {
    /// 这道送进来的帧数。
    frames: u64,
    /// 因为积压超过 `lane_cap` 被丢掉的最旧样本数。
    dropped: u64,
    /// 第一次/最近一次送数的时刻：用来算「实时供数应当有多少帧」。
    first_at: Option<Instant>,
    last_at: Option<Instant>,
}

impl SinkMixer {
    fn new(lane_cap: usize) -> Self {
        Self {
            lanes: BTreeMap::new(),
            lane_cap: lane_cap.max(1),
            lane_stats: BTreeMap::new(),
        }
    }

    /// 某一路送来一帧。
    ///
    /// 队列按需增长（初始只留一帧），因此「本帧写空 → flush 回收 → 下一帧重建」这条
    /// 常态路径每次只有一次小分配，代价在每 20 ms 一帧的量级上可以忽略。
    fn push(&mut self, lane: &str, frame: &[f32]) {
        let now = Instant::now();
        let stat = self.lane_stats.entry(lane.to_string()).or_default();
        stat.frames += 1;
        stat.first_at.get_or_insert(now);
        stat.last_at = Some(now);
        if let Some(queue) = self.lanes.get_mut(lane) {
            queue.extend(frame.iter().copied());
            let excess = queue.len().saturating_sub(self.lane_cap);
            if excess > 0 {
                queue.drain(..excess);
                stat.dropped += excess as u64;
            }
            return;
        }
        let mut queue = VecDeque::with_capacity(frame.len().max(1));
        queue.extend(frame.iter().copied());
        self.lanes.insert(lane.to_string(), queue);
    }

    /// 取一帧混音结果：所有已凑够一帧的道，队头逐样本相加并出队。
    ///
    /// 返回 `false` = 没有任何一路够一帧（这一帧要先攒够，不能拿 0 去补帧尾）。
    /// 只在部分道有数据时只累加那些道——缺数据的一路按静音处理，不会拖住其他路。
    fn pop_frame(&mut self, frame: &mut [f32]) -> bool {
        let len = frame.len();
        let mut any = false;
        frame.fill(0.0);
        for queue in self.lanes.values_mut() {
            if queue.len() < len {
                continue;
            }
            for (slot, sample) in frame.iter_mut().zip(queue.iter()) {
                *slot += *sample;
            }
            queue.drain(..len);
            any = true;
        }
        any
    }

    /// 丢掉已经空掉的道（转发边关掉、客户端离开），不让空通道常驻。
    fn prune(&mut self) {
        self.lanes.retain(|_, queue| !queue.is_empty());
    }

    /// 每道的统计快照：帧数、按供数时长算的期望帧数、因积压被丢的样本数。
    ///
    /// 「期望帧数」用的是这道自己的供数时长，所以两路同时落一个目的地时，报告里可以直接
    /// 看出谁多喂了（`frames > expected_frames`）、谁在丢样本，而不用再猜。
    fn lane_report(&self, frame_ms: f64) -> Vec<LaneReport> {
        let mut out = Vec::with_capacity(self.lane_stats.len());
        for (label, stat) in &self.lane_stats {
            let expected = match (stat.first_at, stat.last_at) {
                (Some(first), Some(last)) if frame_ms > 0.0 => {
                    (last.duration_since(first).as_secs_f64() * 1000.0 / frame_ms) as u64
                }
                _ => 0,
            };
            out.push(LaneReport {
                label: label.clone(),
                frames: stat.frames,
                expected_frames: expected,
                dropped_samples: stat.dropped,
            });
        }
        out
    }
}

/// **本机采集**的源 → 目的地的解析结果（每 tick 复用，不在音频路径上分配）。
///
/// 只用于本机采集：一份采集可以同时推给多个客户端、也可以同时落多个本机设备
/// （需求保留「多客户端」这一条）。客户端声音的落地目标见 [`Landing`]，是**互斥**的。
#[derive(Default, Clone)]
struct Dests {
    sinks: Vec<usize>,
    clients: BTreeSet<ClientId>,
}

/// 客户端（处理后）声音的落地目标：**三选一，同一时刻只允许一个**。
///
/// 需求把输出限定为「指定输入设备（写进虚拟声卡，成为系统麦克风）/ 指定输出设备
/// （扬声器、耳机）/ 转发给另一个客户端」，外加「暂不输出」，**禁止任何组合**。这里用
/// 互斥的枚举而不是列表来表达，引擎层因此构造不出「又落地又转发」的状态。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Landing {
    /// 暂不输出。
    #[default]
    Off,
    /// 落地到本机某个输出端点：`SinkNode` 的索引。
    ///
    /// 「指定输入设备」与「指定输出设备」在写入这一层是同一件事（都是往一个播放端点写），
    /// 区别只在于设备选的是虚拟声卡还是扬声器；两者在引擎里都是这个分支。
    Sink(usize),
    /// 转发给另一个客户端（独立编码流，不做混音广播）。
    Client(ClientId),
}

#[derive(Default)]
struct Routing {
    /// 本机采集路由名 → 目的地（可多路）。
    local: HashMap<String, Dests>,
    /// 客户端 id → 它那一路声音唯一的落地目标。
    remote: HashMap<ClientId, Landing>,
    /// 客户端 id → 目的地描述（状态里给界面看）。
    labels: HashMap<ClientId, String>,
    /// 当前全部转发边（含被关闭的），界面据此渲染去向。
    edges: Vec<ForwardEdge>,
}

/// 一条路由在报告里的视角。
struct RouteView {
    name: String,
    mode: RouteMode,
    /// 采集源节点索引（本机采集路由）。
    source: Option<usize>,
    /// 目的地节点索引（本机播放路由）。
    sink: Option<usize>,
    /// 网络源路由：报告汇总所有客户端解码流。
    aggregates_remotes: bool,
}

/// 一帧的上下文：格式、网络桥与路由表。
struct TickEnv<'a> {
    cfg: &'a Config,
    synthetic: bool,
    format: AudioFormat,
    frame_samples: usize,
    frame_ms: usize,
    jitter_target_ms: u32,
    fec: bool,
    /// 用户是否点了「开始采集」：只有它为真才打开本机采集设备、才把采集音频推给客户端。
    ///
    /// AEC **不看**这个开关：它消的是「客户端上行里的回声」，参考取自本机输出设备，
    /// 与本机是否在采集无关（服务端本来就可能没有麦克风）。
    push: bool,
    inbound: Option<&'a Receiver<InboundPacket>>,
    outbound: Option<&'a OutboundSender>,
    routing: &'a Routing,
    tap: Option<&'a Arc<Mutex<crate::calibrate::InboundTap>>>,
    tap_client: Option<ClientId>,
}

/// 通讯数据测试在本端的运行时状态。
///
/// **一轮 = 一个文件**：以探测包里的 `run` 编号为准，收满本轮声明的包数（或超时）后收尾；
/// 同一轮迟到的包不会再开新文件，因此用户点一次只会在磁盘上留下一个文件。
struct LinkTestState {
    dir: PathBuf,
    receiver: serde_json::Value,
    recorder: Option<LinkTestRecorder>,
    /// 已收尾的轮次，用来丢弃迟到的包（避免为同一轮再开一个文件）。
    finished_runs: Vec<u32>,
    summary: Option<LinkTestSummary>,
}

impl LinkTestState {
    fn new(dir: PathBuf, receiver: serde_json::Value) -> Self {
        Self {
            dir,
            receiver,
            recorder: None,
            finished_runs: Vec::new(),
            summary: None,
        }
    }

    /// 处理一个探测包：换轮次时先收尾上一轮，再为这一轮建文件（只建一次）。
    fn handle(&mut self, pkt: &InboundPacket) {
        let Some(probe) = decode_probe(&pkt.payload) else {
            return;
        };
        if self.finished_runs.contains(&probe.run) {
            // 这一轮已经收尾（多半是超时后才到达的尾部包），不再开新文件。
            return;
        }
        let same_run = self
            .recorder
            .as_ref()
            .map(|r| r.run() == probe.run)
            .unwrap_or(false);
        if !same_run {
            self.finish();
            match LinkTestRecorder::open(
                &self.dir,
                self.receiver.clone(),
                probe.run,
                probe.total,
                Instant::now(),
            ) {
                Ok(recorder) => {
                    tracing::info!(
                        path = %recorder.path().display(),
                        run = probe.run,
                        total = probe.total,
                        "link test recording started"
                    );
                    self.recorder = Some(recorder);
                }
                Err(e) => {
                    tracing::warn!(error = %e, "cannot start link-test recording");
                    return;
                }
            }
        }
        if let Some(recorder) = self.recorder.as_mut() {
            let now_us = crate::linktest::now_unix_us() as i64;
            if let Err(e) = recorder.record(&probe, &pkt.payload, now_us) {
                tracing::warn!(error = %e, "link-test recording failed");
            }
        }
    }

    /// 收满本轮全部包、或超过「计划时长 + 宽限」后收尾（不靠空闲判断，
    /// 否则发送端一卡顿就会把同一轮拆成好几个文件）。
    fn poll(&mut self) {
        let Some(recorder) = self.recorder.as_ref() else {
            return;
        };
        if recorder.packets() == 0 || !recorder.should_finish() {
            return;
        }
        self.finish();
    }

    fn finish(&mut self) {
        let Some(recorder) = self.recorder.take() else {
            return;
        };
        let run = recorder.run();
        match recorder.finish() {
            Ok(summary) => {
                tracing::info!(
                    path = %summary.path,
                    received = summary.received,
                    valid = summary.valid,
                    lost = summary.lost,
                    corrupt = summary.corrupt,
                    "link test finished"
                );
                self.summary = Some(summary);
            }
            Err(e) => tracing::warn!(error = %e, "link-test summary failed"),
        }
        self.finished_runs.push(run);
        if self.finished_runs.len() > 16 {
            self.finished_runs.remove(0);
        }
    }

    fn status(&self, sender: Option<&LinkTestSender>) -> Option<LinkTestStatus> {
        let path = self
            .recorder
            .as_ref()
            .map(|r| r.path().display().to_string())
            .or_else(|| self.summary.as_ref().map(|s| s.path.clone()));
        if path.is_none() && sender.is_none() && self.summary.is_none() {
            return None;
        }
        let (packets, received) = match self.recorder.as_ref() {
            Some(recorder) => (recorder.packets(), recorder.unique()),
            None => (0, 0),
        };
        Some(LinkTestStatus {
            run: sender
                .map(|s| s.run())
                .or_else(|| self.summary.as_ref().map(|s| s.run))
                .unwrap_or(0),
            path,
            packets,
            received,
            lost: self.summary.as_ref().map(|s| s.lost).unwrap_or(0),
            corrupt: self.summary.as_ref().map(|s| s.corrupt).unwrap_or(0),
            sending: sender.map(|s| !s.is_done()).unwrap_or(false),
            sent: sender.map(|s| s.sent()).unwrap_or(0),
            planned: sender.map(|s| s.planned()).unwrap_or(0),
            summary: self.summary.clone(),
        })
    }
}

struct Graph {
    sources: Vec<SourceNode>,
    sinks: Vec<SinkNode>,
    remotes: BTreeMap<(ClientId, u16), RemoteIn>,
    outs: BTreeMap<String, RemoteOut>,
    /// 按客户端的 AEC 实例（每个客户端一套引擎、滤波器与延迟）。
    aec: BTreeMap<ClientId, ClientAecNode>,
    /// 每个客户端 AEC 的**参考采流**（该客户端选定的系统回环设备）。
    ///
    /// 参考与「该客户端的声音落到哪里」无关：它取自电脑实际放出来的声音。多个客户端选同一
    /// 台设备时各自开一路回环（内容相同，但各自的 AEC 仍独立估计延迟与收敛）。
    refs: BTreeMap<ClientId, ReferenceSource>,
    /// 每个客户端那一路的增益（界面上唯一一个音量滑块，作用 = 处理后要出去的信号）。
    volumes: HashMap<ClientId, f32>,
    /// 喂参考用的临时帧（长度 = 一帧样本数），每帧复用不分配。
    ref_frame: Vec<f32>,
    routes: Vec<RouteView>,
    /// 通讯数据测试累计发出的负载字节（探测包不走 [`RemoteOut`]，单独记一笔，
    /// 这样「出站构成」的和能对上总速率）。
    link_tx_bytes: u64,
}

/// `volume` 的 serde 默认值：1.0 = 原样（旧状态文件没有这个字段时不能变成 0，否则静音）。
fn unity_gain() -> f32 {
    1.0
}

fn rms_dbfs(buf: &[f32]) -> f32 {
    if buf.is_empty() {
        return -100.0;
    }
    let sum: f64 = buf.iter().map(|s| (*s as f64) * (*s as f64)).sum();
    let rms = (sum / buf.len() as f64).sqrt();
    if rms <= 1e-10 {
        -100.0
    } else {
        (20.0 * rms.log10()).max(-100.0) as f32
    }
}

impl Graph {
    /// 跑一个 tick，返回本 tick 里最耗时的阶段（名字, 毫秒），供诊断报告定位卡顿。
    fn tick(
        &mut self,
        env: &TickEnv,
        link: &mut LinkTestState,
        diag: &mut PipelineProbe,
    ) -> Result<(&'static str, f64)> {
        let fs = env.frame_samples;
        let mut slowest: (&'static str, f64) = ("tick", 0.0);
        macro_rules! timed {
            ($name:literal, $body:expr) => {{
                let started = Instant::now();
                let value = $body;
                let ms = started.elapsed().as_secs_f64() * 1000.0;
                if ms > slowest.1 {
                    slowest = ($name, ms);
                }
                value
            }};
        }
        // ---- 1. 入站包：按 (客户端, 流) 分发到各自的抖动缓冲 ----
        if let Some(inbound) = env.inbound {
            while let Ok(pkt) = inbound.try_recv() {
                match pkt.frame_type {
                    FrameType::Test => {
                        link.handle(&pkt);
                        continue;
                    }
                    FrameType::Hello => {
                        // 复位标记：该客户端重新握手或离开，丢弃旧的解码状态。
                        if pkt.stream == 0 {
                            self.remotes.retain(|(peer, _), _| *peer != pkt.peer);
                        } else {
                            self.remotes.remove(&(pkt.peer, pkt.stream));
                        }
                        continue;
                    }
                    FrameType::Opus => {}
                    _ => continue,
                }
                diag.received(Instant::now(), pkt.payload.len());
                let key = (pkt.peer, pkt.stream);
                if let std::collections::btree_map::Entry::Vacant(slot) = self.remotes.entry(key) {
                    slot.insert(RemoteIn::new(
                        pkt.peer,
                        pkt.stream,
                        env.format,
                        env.frame_ms,
                        env.jitter_target_ms,
                        env.fec,
                    )?);
                }
                if let Some(rx) = self.remotes.get_mut(&key) {
                    rx.push(&pkt);
                }
            }
        }

        // ---- 1.5 AEC 参考采流：系统回环 ----
        //
        // 与「开始采集」无关：参考是电脑实际放出来的声音，服务端本来就可能没有麦克风。
        // 必须在第 2 步（近端处理）之前采，参考才不会永远慢一帧。
        for reference in self.refs.values_mut() {
            reference.poll(env);
        }

        // ---- 2. 客户端音频：解码 → 转发 ----
        for ((peer, _), rx) in self.remotes.iter_mut() {
            let decode_started = Instant::now();
            let decoded = rx.pump();
            let decode_ms = decode_started.elapsed().as_secs_f64() * 1000.0;
            if decode_ms > slowest.1 {
                slowest = ("decode", decode_ms);
            }
            diag.decoded(
                decoded.frames,
                decoded.normal,
                decoded.fec,
                decoded.plc,
                decode_started.elapsed(),
            );
            let jitter = rx.pipeline.jitter_stats();
            diag.jitter(
                &jitter,
                rx.pipeline.pending_packets(),
                rx.pipeline.head_offset_frames(),
            );
            let landing = env
                .routing
                .remote
                .get(peer)
                .copied()
                .unwrap_or(Landing::Off);
            // 这一路的上游名：本机目的地按它分道混音，出站转发流也用它做键。
            let lane = remote_key(*peer);
            // 音量（界面上唯一一个滑块）：作用在**处理之后**、这一路要出去的那个信号上。
            let gain = self.volumes.get(peer).copied().unwrap_or(1.0);
            while rx.pending.len() >= fs {
                rx.frame_buf.copy_from_slice(&rx.pending[..fs]);
                rx.pending.drain(..fs);
                let level = rms_dbfs(&rx.frame_buf);
                rx.level_db = 0.6 * rx.level_db + 0.4 * level;
                if let Some(tap) = env.tap {
                    if env.tap_client.is_none() || env.tap_client == Some(*peer) {
                        if let Ok(mut tap) = tap.lock() {
                            tap.push(&rx.frame_buf);
                        }
                    }
                }
                // ---- 按客户端 AEC：近端 = 这个客户端上传并解码后的音频 ----
                //
                // 参考 = **该客户端选定的系统回环**，已在第 1.5 步采进 `refs`。这里每帧只取
                // 恰好一帧的量：不足补 0（等价于设备那时在放静音），多了留到下一帧，参考与
                // 近端因此始终同速率。
                //
                // 「无参考 → 未处理」不是靠猜：参考采流没打开（或一直读到 0）时缓冲全是 0，
                // `reference_seen` 永远为假，`process` 原样透传，状态里 `processing = false`、
                // `reference_frames = 0`，报告直接写「未处理」。
                if let Some(node) = self.aec.get_mut(peer) {
                    if node.settings.enabled {
                        self.ref_frame.fill(0.0);
                        if let Some(reference) = self.refs.get_mut(peer) {
                            reference.take_frame(&mut self.ref_frame);
                        }
                        let process_started = Instant::now();
                        node.stage.feed_reference(&self.ref_frame)?;
                        node.stage.process(&mut rx.frame_buf, &env.format)?;
                        let process_ms = process_started.elapsed().as_secs_f64() * 1000.0;
                        if process_ms > slowest.1 {
                            slowest = ("aec-client", process_ms);
                        }
                    }
                }
                // 音量作用在「处理之后」：AEC 先按原始电平对齐，再对要出去的信号调增益。
                // 削顶在这个位置夹住（超了就是听感上的破音，不如直接夹）。
                if (gain - 1.0).abs() > 1e-4 {
                    for sample in rx.frame_buf.iter_mut() {
                        *sample = (*sample * gain).clamp(-1.0, 1.0);
                    }
                }
                // 界面只显示这一份电平（处理后那一路）；原始上行电平仍记录在
                // `level_db` 里给诊断报告与采集端看。
                let processed = rms_dbfs(&rx.frame_buf);
                rx.processed_level_db = 0.6 * rx.processed_level_db + 0.4 * processed;
                // 消完回声的上行按这个客户端那一行**唯一的**去向落地或转发（三选一，引擎层
                // 不存在组合）。**永远不回传原客户端**——AEC 是本地处理，不该让对端多收到
                // 一份自己的声音。
                match landing {
                    Landing::Off => {}
                    Landing::Sink(idx) => {
                        if let Some(sink) = self.sinks.get_mut(idx) {
                            sink.mix.push(&lane, &rx.frame_buf);
                        }
                    }
                    Landing::Client(id) if id != *peer => {
                        if let Some(out) = self.outs.get_mut(&lane) {
                            let mut targets = BTreeSet::new();
                            targets.insert(id);
                            out.send(&rx.frame_buf, &targets, env.outbound)?;
                        }
                    }
                    Landing::Client(_) => {}
                }
            }
        }

        // ---- 3. 本机采集：读取 → 处理 → 转发 ----
        for src in self.sources.iter_mut() {
            // 采集开关决定设备的开与关：关闭时设备根本没打开，系统里也不会显示被占用。
            if env.push && !src.is_open() && Instant::now() >= src.next_open_attempt {
                let started = Instant::now();
                let opened = src.open(env.cfg, env.synthetic);
                diag.open_attempt(opened.is_ok(), started.elapsed());
                match opened {
                    Ok(()) => {
                        tracing::info!(route = %src.name, device = ?src.device, "capture device opened");
                    }
                    Err(e) => {
                        // 打开失败后按退避重试：每个 tick 都重试会把会话线程钉在 open 上。
                        src.next_open_attempt = Instant::now() + OPEN_RETRY_BACKOFF;
                        if src.state != DeviceState::Degraded {
                            src.state = DeviceState::Degraded;
                            src.hotplug_events += 1;
                            tracing::warn!(route = %src.name, error = %e, "cannot open capture device");
                        }
                    }
                }
            } else if !env.push && src.is_open() {
                src.close();
                tracing::info!(route = %src.name, "capture device closed");
            }
            timed!("capture-read", src.read_available(env.format, diag));
            let dests = env.routing.local.get(&src.name);
            while src.pending.len() >= fs {
                src.frame_buf.copy_from_slice(&src.pending[..fs]);
                src.pending.drain(..fs);
                // 录音端显示的是「进 AEC 之前」的原始输入电平。
                let level = rms_dbfs(&src.frame_buf);
                src.level_db = 0.6 * src.level_db + 0.4 * level;
                let process_started = Instant::now();
                for stage in &mut src.stages {
                    stage.process(&mut src.frame_buf, &env.format)?;
                }
                let process_ms = process_started.elapsed().as_secs_f64() * 1000.0;
                if process_ms > slowest.1 {
                    slowest = ("capture-process", process_ms);
                }
                diag.processing(process_started.elapsed());
                src.frames += 1;
                src.samples += fs as u64;
                diag.capture_frame(Instant::now());
                diag.capture_samples(fs);
                if let Some(dests) = dests {
                    for idx in &dests.sinks {
                        if let Some(sink) = self.sinks.get_mut(*idx) {
                            sink.mix.push(&src.name, &src.frame_buf);
                        }
                    }
                    // 「开始采集」= 把本机采集推送给勾选的客户端。只有用户显式打开这个
                    // 开关才会发（默认关）；AEC 开关不参与这里的判断。
                    if env.push && !dests.clients.is_empty() {
                        if let Some(out) = self.outs.get_mut(&src.name) {
                            let started = Instant::now();
                            let encoded = out.send(&src.frame_buf, &dests.clients, env.outbound);
                            let elapsed = started.elapsed();
                            let bytes = timed!("encode", encoded)?;
                            diag.encoded(1, bytes as u64, elapsed, 0);
                        }
                    }
                }
            }
        }

        // ---- 4. 目的地混音：按帧写入设备 ----
        // 多个目的地各写各的设备，欠载/深度要**汇总**而不是「最后写的那个说了算」：
        // 之前同一个诊断字段被每个 sink 轮流覆盖，报告里那个数时而来自有声音的
        // 目的地、时而来自空闲目的地，根本没法判读。
        let mut playback = PlaybackTick::default();
        timed!("playback-write", {
            for sink in self.sinks.iter_mut() {
                playback.merge(&sink.flush(&env.format)?);
            }
        });
        diag.played(playback.frames, playback.elapsed, playback.depth_ms);
        diag.playback_health(playback.underruns, playback.errors);
        Ok(slowest)
    }

    /// 按当前设置（重）建每个客户端的 AEC 实例。
    ///
    /// 设置没变就复用（滤波器状态不丢）；开关、实测延迟、**参考设备**变了就重建一个
    /// （参考换了或延迟变了，旧滤波器的历史都对不上，必须重新收敛）。客户端离开就释放它的
    /// 引擎与缓冲。
    fn sync_client_aec(
        &mut self,
        cfg: &Config,
        settings: &BTreeMap<ClientId, ClientAecSettings>,
    ) -> Result<()> {
        self.aec.retain(|id, _| settings.contains_key(id));
        for (id, want) in settings {
            let existing = self.aec.get(id);
            if existing.map(|node| node.settings == *want).unwrap_or(false) {
                continue;
            }
            let reference_changed = existing
                .map(|node| node.settings.reference_device != want.reference_device)
                .unwrap_or(false);
            let mut node = ClientAecNode::new(cfg, want.clone())?;
            // 换参考的次数跨重建累计（报告要能解释「这一轮为什么又没收敛」）。
            if let Some(previous) = existing {
                node.realign_count = previous.realign_count;
            }
            if reference_changed && want.enabled {
                node.mark_realigning();
                node.realign_count += 1;
                tracing::info!(
                    client = *id,
                    reference = ?want.reference_device,
                    "AEC reference device changed; realigning"
                );
            }
            self.aec.insert(*id, node);
        }
        Ok(())
    }

    /// 给每个启用 AEC 的客户端接上参考采流：**该客户端选定的系统回环设备**。
    ///
    /// 参考设备与「这个客户端的声音落到哪里」完全无关；换设备时旧采流直接丢掉（宁可重新
    /// 对齐，也不能拿另一台设备的样本继续消）。`None` = 系统默认播放设备。
    fn sync_reference_sources(&mut self, settings: &BTreeMap<ClientId, ClientAecSettings>) {
        self.refs.retain(|id, source| {
            settings
                .get(id)
                .map(|s| s.enabled && s.reference_device == source.device)
                .unwrap_or(false)
        });
        for (id, want) in settings {
            if !want.enabled || self.refs.contains_key(id) {
                continue;
            }
            self.refs.insert(
                *id,
                ReferenceSource::new(want.reference_device.clone(), self.ref_frame.len()),
            );
        }
    }
}

fn remote_key(peer: ClientId) -> String {
    format!("remote:{peer}")
}

impl SourceNode {
    /// 打开（或重新打开）采集设备。`capture` 关闭时不调用，设备保持未打开状态。
    fn open(&mut self, cfg: &Config, synthetic: bool) -> Result<()> {
        let format = AudioFormat::new(cfg.session.sample_rate, cfg.session.channels);
        let opened = build_source(&self.ep, format, synthetic, &self.name)?;
        self.source = Some(opened.source);
        self.device = opened.device;
        self.is_default = opened.is_default;
        self.state = DeviceState::Ok;
        self.starved_since = None;
        Ok(())
    }

    /// 关掉采集设备（用户停止采集时调用）。
    fn close(&mut self) {
        self.source = None;
        self.device = None;
        self.state = DeviceState::Idle;
        self.pending.clear();
        self.starved_since = None;
        self.level_db = -100.0;
    }

    fn is_open(&self) -> bool {
        self.source.is_some()
    }

    /// 把设备环形缓冲里的数据全部取出来，不做「每次最多 4 次读取」的人为限流。
    ///
    /// 旧实现每 tick 最多读 4 个缓冲：一旦某个 tick 被拖慢（设备打开、状态写盘、系统调度），
    /// 一个 tick 只能救回约 170 ms 的音频，其余全部在设备环形缓冲里溢出丢掉。手机上一秒只
    /// 剩 0.1 秒声音就是这种「慢 tick + 定量读取」叠加的结果。现在改为读空为止，只在
    /// 单 tick 耗时超过预算时留到下一个 tick（数据仍在缓冲里，不会静默丢失）。
    fn read_available(&mut self, format: AudioFormat, diag: &mut PipelineProbe) {
        let Some(source) = self.source.as_mut() else {
            return;
        };
        let frame_samples = self.frame_buf.len();
        let budget = CAPTURE_DRAIN_BUDGET;
        let drain_started = Instant::now();
        loop {
            let started = Instant::now();
            let n = match source.read(&mut self.read_buf) {
                Ok(n) => n,
                Err(e) => {
                    tracing::warn!(source = %self.name, error = %e, "capture read failed");
                    diag.capture_read(0, started.elapsed());
                    break;
                }
            };
            diag.capture_read(n, started.elapsed());
            if n == 0 {
                break;
            }
            self.pending.extend_from_slice(&self.read_buf[..n]);
            // 一帧都没凑齐时不要因为预算退出：否则小缓冲设备（例如 2 ms 回调）永远凑不满帧。
            if drain_started.elapsed() >= budget && self.pending.len() >= frame_samples {
                break;
            }
            if n < self.read_buf.len() {
                break;
            }
        }
        // 采集「欠载」只按**真实断供**计：会话 tick 只有 2 ms，而设备一次回调通常供 20 ms 音频，
        // 因此环形缓冲在大部分 tick 里本来就是空的（0.2.7 实测 51124 次读取里 39946 次读到 0）。
        // 旧实现把每一次空读都记成一次欠载，于是一个健康会话也报出 39938 次「采集欠载」，
        // 还把诊断报告引向「近端被切碎」这个根本不存在的结论。现在只有「连续两个帧周期都
        // 没凑出一帧」才算一次断供（容忍一次丢回调与调度抖动）；真正丢掉的样本由设备侧
        // device_dropped_samples 与积压裁剪 backlog_dropped_samples 单独记账。
        let frame_secs =
            frame_samples as f64 / (format.sample_rate as f64 * format.channels as f64);
        if self.frames > 0 && self.pending.len() < frame_samples {
            let now = Instant::now();
            match self.starved_since {
                None => self.starved_since = Some(now),
                Some(since) => {
                    if now.duration_since(since).as_secs_f64() > frame_secs * 2.0 {
                        self.underruns += 1;
                        self.starved_since = Some(now);
                    }
                }
            }
        } else {
            self.starved_since = None;
        }
        // 积压过多时宁可丢掉最旧的一段：保留「最新」的数据，延迟才不会越攒越大。
        let max_backlog = self.frame_buf.len() * MAX_BACKLOG_FRAMES;
        if self.pending.len() > max_backlog {
            let excess = self.pending.len() - self.frame_buf.len() * BACKLOG_KEEP_FRAMES;
            self.pending.drain(..excess);
            diag.capture_backlog_dropped(excess);
            tracing::warn!(
                source = %self.name,
                dropped_ms = excess as f64 * 1000.0
                    / (format.sample_rate as f64 * format.channels as f64),
                "capture backlog too deep, dropped oldest samples"
            );
        }
        diag.capture_backlog(
            source.buffered_samples(),
            source.overflow_samples(),
            source.error_count(),
        );
    }
}

/// 一个客户端 AEC 的**参考采流**：该客户端选定的**系统回环**设备。
///
/// 这是「电脑实际放出来的声音」——不是编码器输出、不是某个客户端的上行、也不是「往某个
/// 输出设备写了什么」。对端麦克风里真正收回去的回声就来自它，所以只有它才能拿来对齐与抵消。
///
/// 打开与关闭与「开始采集」无关：服务端通常没有麦克风，但参考一定要有。
struct ReferenceSource {
    /// 配置里选的设备名（`None` = 系统默认播放设备，随系统默认实时跟随）。
    device: Option<String>,
    source: Option<Box<dyn AudioSource>>,
    /// 实际打开的设备名（状态/报告里如实写出参考来自哪台设备）。
    resolved: Option<String>,
    /// 待喂给 AEC 的样本（超过上限丢最旧的：陈旧参考比没有参考更坏才是常态）。
    samples: VecDeque<f32>,
    /// 最多保留多少样本（约 240 ms）。
    cap: usize,
    /// 累计采到的样本数（0 = 从来没采到东西 → 无参考，AEC 未处理）。
    total: u64,
    /// 上一次打开失败的原因（打开成功后清空；状态与报告据此说明「为什么没有参考」）。
    last_error: Option<String>,
    read_buf: Vec<f32>,
    /// 设备打开失败后的重试时间。
    next_open_attempt: Instant,
    /// 上一次探活时刻（掉线/默认设备切换的检查节奏，见 [`DEVICE_PROBE_INTERVAL`]）。
    last_device_probe: Instant,
    state: DeviceState,
    /// 采流被重开（设备掉线、默认设备切换、手动换设备）的次数。
    rebinds: u64,
}

impl ReferenceSource {
    /// 参考缓冲最多保留多少帧（20 ms 帧 → 240 ms）。
    ///
    /// 稳态下「回环采集」与「AEC 消费」都是 1 倍实时，队列长度只在 0～几帧之间摆动；这个上限
    /// 只在**客户端停止上行一段时间**时起作用：那时参考没人消费，队列会攒满，新样本把最旧的
    /// 顶掉，于是缓冲里始终是「最近 240 ms 的系统声音」。
    ///
    /// 不能留成秒级：参考相对近端的时间偏移会永久变成队列长度，而引擎的对齐搜索上限是
    /// 1000 ms，攒到 2 s 就再也对不上了（恢复上行后会一直错位）。
    const QUEUE_FRAMES: usize = 12;

    fn new(device: Option<String>, frame_samples: usize) -> Self {
        Self {
            device,
            source: None,
            resolved: None,
            samples: VecDeque::new(),
            cap: frame_samples * Self::QUEUE_FRAMES,
            total: 0,
            last_error: None,
            read_buf: vec![0.0; 2048.max(frame_samples)],
            next_open_attempt: Instant::now(),
            last_device_probe: Instant::now(),
            state: DeviceState::Idle,
            rebinds: 0,
        }
    }

    /// 每 tick 把回环设备里已有的数据全部取出来（读空为止）。
    fn poll(&mut self, env: &TickEnv) {
        if self.source.is_none() {
            if Instant::now() < self.next_open_attempt {
                return;
            }
            let ep = EndpointConfig::Loopback {
                device: self.device.clone(),
            };
            match build_source(&ep, env.format, env.synthetic, "aec-reference") {
                Ok(opened) => {
                    tracing::info!(
                        requested = ?self.device,
                        device = ?opened.device,
                        "AEC reference loopback opened"
                    );
                    self.resolved = opened.device.or_else(|| {
                        // 合成会话没有真实回环设备，但状态仍要如实写出「参考是系统回环」。
                        env.synthetic.then(|| "synthetic-loopback".to_string())
                    });
                    self.source = Some(opened.source);
                    self.state = DeviceState::Ok;
                    self.last_error = None;
                }
                Err(e) => {
                    self.next_open_attempt = Instant::now() + OPEN_RETRY_BACKOFF;
                    self.last_error = Some(e.to_string());
                    if self.state != DeviceState::Degraded {
                        self.state = DeviceState::Degraded;
                        self.rebinds += 1;
                        tracing::warn!(
                            requested = ?self.device,
                            error = %e,
                            "cannot open AEC reference loopback; AEC has no reference"
                        );
                    }
                }
            }
            return;
        }
        loop {
            let n = match self
                .source
                .as_mut()
                .expect("checked above")
                .read(&mut self.read_buf)
            {
                Ok(n) => n,
                Err(e) => {
                    tracing::warn!(error = %e, "AEC reference loopback read failed; reopening");
                    self.reopen();
                    break;
                }
            };
            if n == 0 {
                break;
            }
            self.total += n as u64;
            self.samples.extend(self.read_buf[..n].iter().copied());
            let excess = self.samples.len().saturating_sub(self.cap);
            if excess > 0 {
                self.samples.drain(..excess);
            }
            if n < self.read_buf.len() {
                break;
            }
        }
    }

    /// 丢掉当前采流，按退避重开（设备掉线、默认设备换了、或读失败）。
    fn reopen(&mut self) {
        self.source = None;
        self.resolved = None;
        self.samples.clear();
        self.next_open_attempt = Instant::now() + OPEN_RETRY_BACKOFF;
        self.rebinds += 1;
    }

    /// 立刻重开（探活发现设备变了）：不等退避，参考尽快回到正确的那台设备。
    fn rebind_now(&mut self) {
        self.source = None;
        self.resolved = None;
        self.samples.clear();
        self.next_open_attempt = Instant::now();
        self.rebinds += 1;
    }

    /// 取恰好一帧参考样本（不足补 0，多了留到下一帧）。
    fn take_frame(&mut self, out: &mut [f32]) {
        let n = out.len().min(self.samples.len());
        for (slot, sample) in out.iter_mut().zip(self.samples.drain(..n)) {
            *slot = sample;
        }
    }
}

/// 一个本机目的地这一 tick 的播放指标（多个目的地由 [`Graph::tick`] 汇总）。
#[derive(Debug, Clone, Copy, Default)]
struct PlaybackTick {
    frames: u64,
    elapsed: Duration,
    /// 播放缓冲深度（毫秒，设备真实格式）。
    depth_ms: f64,
    /// 累计欠载次数（只统计「该有声音却读空」的）。
    underruns: u64,
    errors: u64,
}

impl PlaybackTick {
    fn merge(&mut self, other: &Self) {
        self.frames += other.frames;
        self.elapsed += other.elapsed;
        self.depth_ms = self.depth_ms.max(other.depth_ms);
        self.underruns += other.underruns;
        self.errors += other.errors;
    }
}

impl SinkNode {
    fn flush(&mut self, format: &AudioFormat) -> Result<PlaybackTick> {
        self.flush_at(format, Instant::now())
    }

    /// 按**真实时间**给输出发配额，最多写这么多帧。
    ///
    /// 为什么不能「谁够一帧就写一帧」：一个目的地上的多条上游来自完全不同的节奏——客户端
    /// 音频来自网络包解码，AEC 结果来自采集回调——它们几乎不会在同一个 tick 里同时凑够
    /// 一帧。按道发放时，只要任意一道够一帧就写一帧，两条 1 倍实时上游合起来就是 2 倍
    /// 实时（实测报告：目的地 `sink:speaker|…` 写了 2838 帧 = `remote:1` 1440 +
    /// `capture-to-network#1` 1398，播放 99.9 帧/秒，`ring_depth_ms` 恒等于 2000 ms 的容量
    /// 上限）。其中一半的帧只含有静音那一路，听感就是「断断续续、像颤音、延迟约 2 s」。
    ///
    /// 现在输出速率只由经过的时间决定：多路实时源合起来仍然只写 1 倍实时，各路内容也都
    /// 还能听见（按帧求和，不会被对方顶掉）。
    fn flush_at(&mut self, format: &AudioFormat, now: Instant) -> Result<PlaybackTick> {
        let fs = self.frame_buf.len();
        let started = Instant::now();
        let frame_ms = if format.sample_rate > 0 {
            fs as f64 * 1000.0 / format.sample_rate as f64
        } else {
            micweave_core::FRAME_MS as f64
        };
        let elapsed_ms = match self.last_flush_at {
            // 第一次调用：允许立刻写一帧，别凭空给播放侧加 20 ms 延迟。
            None => frame_ms,
            Some(last) => now.saturating_duration_since(last).as_secs_f64() * 1000.0,
        };
        self.last_flush_at = Some(now);
        if frame_ms > 0.0 {
            self.credit_frames =
                (self.credit_frames + elapsed_ms / frame_ms).min(SINK_BURST_FRAMES);
        }
        let mut written = 0u64;
        while self.credit_frames >= 1.0 {
            if !self.mix.pop_frame(&mut self.frame_buf) {
                // 没有任何一路凑够一帧：配额不往后攒（否则数据一到就爆发式补写），
                // 只留到「下一帧可以立刻写」为止。
                self.credit_frames = self.credit_frames.min(1.0);
                break;
            }
            self.credit_frames -= 1.0;
            for stage in &mut self.stages {
                stage.process(&mut self.frame_buf, format)?;
            }
            // 接收端显示的是「AEC 之后」的回放电平。
            let level = rms_dbfs(&self.frame_buf);
            self.level_db = 0.6 * self.level_db + 0.4 * level;
            self.sink.write(&self.frame_buf)?;
            self.frames += 1;
            self.samples += fs as u64;
            written += 1;
            self.last_write_at = Some(now);
        }
        let counter = self.sink.underrun_count();
        let idle = self
            .last_write_at
            .map(|at| now.saturating_duration_since(at) > SINK_IDLE_BASELINE)
            .unwrap_or(true);
        if idle {
            // 设备开着但这一路没数据（还没连上、路由切走、源关了）：回调读空是正常的，
            // 只把基线对齐到当前值，不计欠载。否则一个始终没供数的目的地一秒就能攒出
            // 50 次「欠载」，把「播放侧欠载」的结论彻底带偏。
            self.underrun_baseline = counter;
        } else {
            self.underruns += counter.saturating_sub(self.underrun_baseline);
            self.underrun_baseline = counter;
        }
        // 一道空了就回收它：没有源供数时不留空队列（例如对端掉线）。
        self.mix.prune();
        Ok(PlaybackTick {
            frames: written,
            elapsed: started.elapsed(),
            depth_ms: self.sink.buffered_ms(),
            underruns: self.underruns,
            errors: self.sink.error_count(),
        })
    }
}

/// Whether a bound device disappeared or is no longer the system default.
///
/// Enumeration failures are treated as "unchanged" so a transient probe error never tears
/// down a working stream.
/// 设备枚举结果（在工作线程里算好，音频线程只做比较）。
#[derive(Debug, Clone, Default)]
struct DeviceLists {
    inputs: Vec<(String, bool)>,
    outputs: Vec<(String, bool)>,
}

/// 周期性设备探活：枚举在工作线程里做，结果通过容量 1 的通道交给音频线程。
///
/// Windows 的 WASAPI 枚举一次要 ~200 ms（实测报告里 86 次枚举合计卡住 17.6 s），
/// 之前直接在会话线程调用，直接把播放缓冲饿空（1379 次欠载）。枚举本身不涉及音频数据，
/// 挪到工作线程后音频线程只做「名字比对」，几乎不花时间。
struct DeviceWatcher {
    rx: Option<std::sync::mpsc::Receiver<DeviceLists>>,
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl DeviceWatcher {
    fn new(interval: Duration) -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel::<DeviceLists>(1);
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let join = std::thread::Builder::new()
            .name("micweave-devices".into())
            .spawn(move || {
                while !thread_stop.load(Ordering::Relaxed) {
                    let lists = DeviceLists {
                        inputs: list_input_devices()
                            .map(|v| v.into_iter().map(|d| (d.name, d.is_default)).collect())
                            .unwrap_or_default(),
                        outputs: list_output_devices()
                            .map(|v| v.into_iter().map(|d| (d.name, d.is_default)).collect())
                            .unwrap_or_default(),
                    };
                    // 通道满说明上一份结果还没被取走，直接覆盖语义即可（丢掉旧的）。
                    let _ = tx.try_send(lists);
                    // 分片睡眠，退出时不必等满一个周期。
                    let deadline = Instant::now() + interval;
                    while Instant::now() < deadline && !thread_stop.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
            })
            .ok();
        Self {
            rx: Some(rx),
            stop,
            join,
        }
    }

    /// 非阻塞取一份最新的设备列表。
    fn poll(&mut self) -> Option<DeviceLists> {
        let rx = self.rx.as_ref()?;
        let mut latest = None;
        while let Ok(lists) = rx.try_recv() {
            latest = Some(lists);
        }
        latest
    }
}

impl Drop for DeviceWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.rx.take();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// 记录的设备名是否还在列表里、默认设备是否换了。
fn device_binding_changed(recorded: &str, is_default: bool, devices: &[(String, bool)]) -> bool {
    // 空列表说明枚举失败（或还没拿到结果），不能据此判定设备掉线。
    if devices.is_empty() {
        return false;
    }
    if !devices.iter().any(|(name, _)| name == recorded) {
        return true;
    }
    if is_default {
        if let Some((current, _)) = devices.iter().find(|(_, default)| *default) {
            return current != recorded;
        }
    }
    false
}

/// 手写的采集路由处理链。
///
/// AEC **不在这里**：回声消除按客户端运行（参考 = 该客户端选定的系统回环、近端 = 该
/// 客户端上传的音频），与本机采集链无关。
/// 由 [`Graph::sync_client_aec`] 为每个客户端单独维护一套实例，路由上的 `aec` 只保留意图。
fn build_stages(
    cfg: &Config,
    route_name: &str,
    processing: &[ProcessingConfig],
) -> Result<Vec<Box<dyn ProcessingStage>>> {
    let format = AudioFormat::new(cfg.session.sample_rate, cfg.session.channels);
    let mut stages: Vec<Box<dyn ProcessingStage>> = Vec::new();
    for p in processing {
        match p {
            ProcessingConfig::Aec => {
                tracing::debug!(
                    route = %route_name,
                    "route-level aec ignored: echo cancellation runs per client"
                );
            }
            ProcessingConfig::Resample { target_rate } => {
                if let Some(rate) = target_rate {
                    if *rate != format.sample_rate {
                        return Err(Error::Unsupported(format!(
                            "route '{route_name}': route-level resample to {rate} Hz differs from session rate {} Hz; set session.sample_rate instead (device format adapters handle hardware conversion)",
                            format.sample_rate
                        )));
                    }
                }
            }
            ProcessingConfig::Gain { db } => {
                stages.push(Box::new(GainStage {
                    factor: 10f32.powf(*db / 20.0),
                    bypassed: false,
                }));
            }
            ProcessingConfig::DriftCompensation => {
                return Err(Error::Unsupported(format!(
                    "route '{route_name}': drift compensation is controlled by the resampler ratio inside the network receiver; remove the explicit stage"
                )));
            }
        }
    }
    Ok(stages)
}

fn adapt_source(source: Box<dyn AudioSource>, format: AudioFormat) -> Result<Box<dyn AudioSource>> {
    if source.format() == format {
        Ok(source)
    } else {
        Ok(Box::new(ResamplingSource::new(source, format)?))
    }
}

/// Wrap a synthetic source so it produces audio at real-time pace.
fn paced(source: Box<dyn AudioSource>) -> Box<dyn AudioSource> {
    Box::new(PacedSource::new(source))
}

fn adapt_sink(sink: Box<dyn AudioSink>, format: AudioFormat) -> Result<Box<dyn AudioSink>> {
    if sink.format() == format {
        Ok(sink)
    } else {
        Ok(Box::new(ResamplingSink::new(sink, format)?))
    }
}

fn build_source(
    ep: &EndpointConfig,
    format: AudioFormat,
    synthetic: bool,
    route: &str,
) -> Result<OpenedSource> {
    match ep {
        EndpointConfig::TestTone {
            frequency_hz,
            amplitude,
        } => Ok(OpenedSource {
            source: paced(Box::new(SineSource::new(format, *frequency_hz, *amplitude))),
            device: None,
            is_default: false,
        }),
        EndpointConfig::Mic { device } => {
            if synthetic {
                return Ok(OpenedSource {
                    source: paced(Box::new(SineSource::new(format, 440.0, 0.25))),
                    device: None,
                    is_default: false,
                });
            }
            let (source, resolved): (Box<dyn AudioSource>, String) = match device.as_deref() {
                Some(name) => {
                    let src = CpalSource::open_by_name(name)?;
                    let resolved = src.device_name().to_string();
                    (Box::new(src), resolved)
                }
                None => {
                    let src = CpalSource::open_default()?;
                    let resolved = src.device_name().to_string();
                    (Box::new(src), resolved)
                }
            };
            Ok(OpenedSource {
                source: adapt_source(source, format)?,
                device: Some(resolved),
                is_default: device.is_none(),
            })
        }
        EndpointConfig::Loopback { device } => {
            if synthetic {
                return Ok(OpenedSource {
                    source: paced(Box::new(SineSource::new(format, 1_000.0, 0.2))),
                    device: None,
                    is_default: false,
                });
            }
            #[cfg(target_os = "windows")]
            {
                // 可选设备：`None` = 系统默认输出，`Some(name)` = 指定输出设备（AEC 参考设备）。
                // 打不开时必须报错，不能悄悄退回默认设备——那会让参考与用户选的对不上。
                let (source, resolved): (Box<dyn AudioSource>, String) = match device.as_deref() {
                    Some(name) => {
                        let src = WasapiLoopbackSource::open_by_name(name)?;
                        let resolved = src.device_name().to_string();
                        (Box::new(src), resolved)
                    }
                    None => {
                        let src = WasapiLoopbackSource::open_default()?;
                        let resolved = src.device_name().to_string();
                        (Box::new(src), resolved)
                    }
                };
                Ok(OpenedSource {
                    source: adapt_source(source, format)?,
                    device: Some(resolved),
                    is_default: device.is_none(),
                })
            }
            #[cfg(target_os = "linux")]
            {
                let source = micweave_platform::linux_loopback::PipewireMonitorSource::open(
                    device.as_deref(),
                )?;
                let target = source.target().to_string();
                Ok(OpenedSource {
                    source: adapt_source(Box::new(source), format)?,
                    device: Some(target),
                    is_default: device.is_none(),
                })
            }
            #[cfg(target_os = "macos")]
            {
                // macOS has no user-space loopback API: system audio is routed into BlackHole,
                // whose capture side is then an ordinary input device.
                let name = device
                    .clone()
                    .unwrap_or_else(|| micweave_platform::macos::device_name(2));
                if !input_device_present(&name) {
                    return Err(Error::Unsupported(format!(
                        "route '{route}': macOS system loopback uses BlackHole as an input device, but '{name}' is not available; install it with `micweave virtual backend install` (brew install blackhole-2ch) and route system audio into it; see docs/virtual-audio.md"
                    )));
                }
                let source = CpalSource::open_by_name(&name)?;
                let resolved = source.device_name().to_string();
                Ok(OpenedSource {
                    source: adapt_source(Box::new(source), format)?,
                    device: Some(resolved),
                    is_default: false,
                })
            }
            #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
            {
                let _ = device;
                Err(Error::Unsupported(format!(
                    "route '{route}': system loopback capture is not available on this platform; see docs/virtual-audio.md"
                )))
            }
        }
        EndpointConfig::Network => Err(Error::InvalidConfig(format!(
            "route '{route}': network endpoint is used as a source through the transport bridge"
        ))),
        other => Err(Error::InvalidConfig(format!(
            "route '{route}': {other:?} cannot be used as a source"
        ))),
    }
}

fn build_sink(
    ep: &EndpointConfig,
    format: AudioFormat,
    synthetic: bool,
    route: &str,
) -> Result<OpenedSink> {
    match ep {
        EndpointConfig::Null => Ok(OpenedSink {
            sink: Box::new(NullSink::new(format)),
            device: None,
            is_default: false,
        }),
        EndpointConfig::Speaker { device } => {
            if synthetic {
                return Ok(OpenedSink {
                    sink: Box::new(NullSink::new(format)),
                    device: None,
                    is_default: false,
                });
            }
            let (sink, resolved): (Box<dyn AudioSink>, String) = match device.as_deref() {
                Some(name) => {
                    let s = CpalSink::open_by_name(name)?;
                    let resolved = s.device_name().to_string();
                    (Box::new(s), resolved)
                }
                None => {
                    let s = CpalSink::open_default()?;
                    let resolved = s.device_name().to_string();
                    (Box::new(s), resolved)
                }
            };
            Ok(OpenedSink {
                sink: adapt_sink(sink, format)?,
                device: Some(resolved),
                is_default: device.is_none(),
            })
        }
        EndpointConfig::VirtualMic { device } => {
            if synthetic {
                return Ok(OpenedSink {
                    sink: Box::new(NullSink::new(format)),
                    device: None,
                    is_default: false,
                });
            }
            #[cfg(target_os = "windows")]
            {
                // Windows virtual microphones come from a user-installed third-party device.
                let name = micweave_platform::windows::resolve_virtual_mic_sink(device.as_deref())?;
                let sink = CpalSink::open_by_name(&name)?;
                let resolved = sink.device_name().to_string();
                Ok(OpenedSink {
                    sink: adapt_sink(Box::new(sink), format)?,
                    device: Some(resolved),
                    is_default: false,
                })
            }
            #[cfg(not(target_os = "windows"))]
            {
                // Linux (PipeWire `pw-loopback`) and macOS (BlackHole) expose the virtual device
                // as a regular output device; bind to it when it has been created.
                let default_name = if cfg!(target_os = "macos") {
                    micweave_platform::macos::device_name(2)
                } else {
                    micweave_platform::linux::DEFAULT_VIRTUAL_MIC_SINK.to_string()
                };
                let wanted = device.clone().unwrap_or(default_name);
                if !virtual_output_present(&wanted) {
                    return Err(Error::Unsupported(format!(
                        "route '{route}': virtual device '{wanted}' is not available; run `micweave virtual create` (Linux: pw-loopback) or install BlackHole (macOS, `micweave virtual backend install`); see docs/virtual-audio.md"
                    )));
                }
                let sink = CpalSink::open_by_name(&wanted)?;
                let resolved = sink.device_name().to_string();
                Ok(OpenedSink {
                    sink: adapt_sink(Box::new(sink), format)?,
                    device: Some(resolved),
                    is_default: false,
                })
            }
        }
        EndpointConfig::Network => Err(Error::InvalidConfig(format!(
            "route '{route}': network endpoint is used as a sink through the transport bridge"
        ))),
        other => Err(Error::InvalidConfig(format!(
            "route '{route}': {other:?} cannot be used as a sink"
        ))),
    }
}

/// Whether an output device whose name matches `wanted` is currently present.
#[cfg(not(target_os = "windows"))]
fn virtual_output_present(wanted: &str) -> bool {
    let needle = wanted.to_lowercase();
    list_output_devices()
        .map(|devices| {
            devices
                .iter()
                .any(|d| d.name.to_lowercase().contains(&needle))
        })
        .unwrap_or(false)
}

/// Whether an input device whose name matches `wanted` is currently present.
#[cfg(target_os = "macos")]
fn input_device_present(wanted: &str) -> bool {
    let needle = wanted.to_lowercase();
    list_input_devices()
        .map(|devices| {
            devices
                .iter()
                .any(|d| d.name.to_lowercase().contains(&needle))
        })
        .unwrap_or(false)
}

/// An opened endpoint together with the hardware device it resolved to.
struct OpenedSource {
    source: Box<dyn AudioSource>,
    device: Option<String>,
    is_default: bool,
}

struct OpenedSink {
    sink: Box<dyn AudioSink>,
    device: Option<String>,
    is_default: bool,
}

/// Report returned when a session is cancelled before the pipeline started (e.g. the user
/// pressed "断开连接" while a listener was still waiting for its first client).
fn empty_report(cfg: &Config) -> SessionReport {
    SessionReport {
        name: cfg.session.name.clone(),
        duration_secs: 0.0,
        routes: Vec::new(),
        tick_latency: LatencyStats {
            count: 0,
            min_ms: 0.0,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            max_ms: 0.0,
            mean_ms: 0.0,
        },
        network: None,
        aec: AecStatus {
            enabled: cfg.aec.enabled,
            bypassed: cfg.aec.bypass,
            backend: "not started".into(),
            algorithmic_latency_ms: 0.0,
            delay_ms: cfg.aec.delay_ms,
            ..AecStatus::default()
        },
        pipeline: empty_diagnostics(cfg.session.frame_ms),
    }
}

/// Samples the bridge byte counters once per status write and turns the delta into kbit/s.
#[derive(Default)]
struct RateSampler {
    last_at: Option<Instant>,
    last_tx: u64,
    last_rx: u64,
    tx_kbps: f64,
    rx_kbps: f64,
    /// 每个客户端：(上次采样时刻, 上次出站字节, 上次入站字节, 出站 kbps, 入站 kbps)。
    clients: HashMap<ClientId, (Instant, u64, u64, f64, f64)>,
    /// 每条出站流：(上次采样时刻, 上次字节, kbps)。
    streams: HashMap<String, (Instant, u64, f64)>,
}

impl RateSampler {
    fn sample(&mut self, bridge: Option<&NetworkBridge>) -> (f64, f64) {
        let now = Instant::now();
        let (tx, rx) = bridge
            .map(|b| (b.counters.tx_bytes(), b.counters.rx_bytes()))
            .unwrap_or((0, 0));
        if let Some(last_at) = self.last_at {
            let secs = now.duration_since(last_at).as_secs_f64();
            // 0.2 s 一档：状态 10 Hz 刷新，但速率仍按 ≥200 ms 的窗口统计，数字不会抖成噪声。
            // 窗口没攒够就**不推进基准**（否则每次都从刚更新的时刻重新计时，永远攒不够）。
            if secs < 0.2 {
                return (self.tx_kbps, self.rx_kbps);
            }
            self.tx_kbps = tx.saturating_sub(self.last_tx) as f64 * 8.0 / 1000.0 / secs;
            self.rx_kbps = rx.saturating_sub(self.last_rx) as f64 * 8.0 / 1000.0 / secs;
        }
        self.last_at = Some(now);
        self.last_tx = tx;
        self.last_rx = rx;
        (self.tx_kbps, self.rx_kbps)
    }

    /// 每个客户端的实时吞吐（按各自累计字节数算增量）。
    ///
    /// 用**真实采样间隔**换算，不假设「状态每秒写一次」：状态的实际写盘频率会随负载
    /// 变化（界面轮询也更快），固定按 1 s 算会把速率报小。增量为 0 就直接是 0，不能
    /// 沿用上一次的非零值——否则流已经停了，「网速」还挂着旧数字，看不出空闲。
    fn sample_clients(&mut self, clients: &[ClientSnapshot]) -> HashMap<ClientId, (f64, f64)> {
        let now = Instant::now();
        let mut out = HashMap::new();
        for c in clients {
            let entry = self
                .clients
                .entry(c.id)
                .or_insert((now, c.tx_bytes, c.rx_bytes, 0.0, 0.0));
            let secs = now.duration_since(entry.0).as_secs_f64();
            if secs >= 0.2 {
                entry.3 = c.tx_bytes.saturating_sub(entry.1) as f64 * 8.0 / 1000.0 / secs;
                entry.4 = c.rx_bytes.saturating_sub(entry.2) as f64 * 8.0 / 1000.0 / secs;
                entry.0 = now;
                entry.1 = c.tx_bytes;
                entry.2 = c.rx_bytes;
            }
            out.insert(c.id, (entry.4, entry.3));
        }
        self.clients
            .retain(|id, _| clients.iter().any(|c| c.id == *id));
        out
    }

    /// 每条出站流的实时速率（状态里的「出站构成」）。
    ///
    /// 口径与总量一致：只算负载字节，按真实间隔换算。一条流停了它的 kbps 立刻归零，
    /// 这样「空闲会话出站为 0」在界面上就是一眼可见，而不是一堆旧数字。
    fn sample_streams(&mut self, graph: &Graph) -> Vec<TxStreamStatus> {
        let now = Instant::now();
        let mut rows: Vec<TxStreamStatus> = Vec::with_capacity(graph.outs.len() + 1);
        for (key, out) in &graph.outs {
            rows.push(TxStreamStatus {
                label: key.clone(),
                kind: out.kind.as_str().to_string(),
                stream_id: out.stream_id,
                targets: out.targets.iter().copied().collect(),
                bytes: out.tx_bytes,
                kbps: 0.0,
            });
        }
        if graph.link_tx_bytes > 0 {
            rows.push(TxStreamStatus {
                label: "link-test".into(),
                kind: TxKind::LinkTest.as_str().to_string(),
                stream_id: 0,
                targets: Vec::new(),
                bytes: graph.link_tx_bytes,
                kbps: 0.0,
            });
        }
        for row in rows.iter_mut() {
            let entry = self
                .streams
                .entry(row.label.clone())
                .or_insert((now, row.bytes, 0.0));
            let secs = now.duration_since(entry.0).as_secs_f64();
            if secs >= 0.2 {
                entry.2 = row.bytes.saturating_sub(entry.1) as f64 * 8.0 / 1000.0 / secs;
                entry.0 = now;
                entry.1 = row.bytes;
            }
            row.kbps = entry.2;
        }
        self.streams
            .retain(|label, _| rows.iter().any(|row| &row.label == label));
        rows
    }
}

/// Sleep for `dur` with the system timer resolution raised, so the 2 ms pipeline tick really
/// runs every ~2 ms.
///
/// On Windows `thread::sleep` otherwise rounds up to the default timer granularity (~15.6 ms),
/// which batches audio frames into bursts: capture leaves in clumps and playback starves between
/// them, which is audible as stutter and dropouts.
fn sleep_precise(dur: Duration) {
    #[cfg(target_os = "windows")]
    raise_timer_resolution();
    std::thread::sleep(dur);
}

#[cfg(target_os = "windows")]
fn raise_timer_resolution() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // SAFETY: `timeBeginPeriod` only lowers the per-process timer granularity; the setting
        // is reverted by the OS when the process exits.
        unsafe {
            timeBeginPeriod(1);
        }
    });
}

#[cfg(target_os = "windows")]
#[link(name = "winmm")]
extern "system" {
    fn timeBeginPeriod(period: u32) -> u32;
}

/// 由配置 + 当前客户端 + 运行时开关算出每条边的最终去留。
/// 计算所有转发边的默认开关，并叠加用户显式改动。
///
/// 默认值刻意保守（0.2.7 起）：
/// * **服务端**（`listen`）本机采集 → 客户端默认**全不勾选**：「开始采集」只表示
///   「准备推送音频」，要不要推给某个客户端由用户逐个勾（`server` 不会默认把麦克风
///   广播给所有连上的客户端）。
/// * 客户端（`connect`）本机采集 → 服务端默认勾选：客户端只有这一个去处，手机界面也没有
///   逐客户端勾选。
/// * 客户端声音 → 本机目的地默认**不勾选**：要不要放出来由用户决定（手机上的
///   「本机播放」默认不勾）。
fn effective_edges(
    routes: &[RouteView],
    clients: &[ClientId],
    overrides: &BTreeMap<(String, String), bool>,
    role: &str,
) -> BTreeMap<(String, String), bool> {
    let mut effective: BTreeMap<(String, String), bool> = BTreeMap::new();
    let server = role == "listen";
    for view in routes {
        match view.mode {
            RouteMode::NetworkOut => {
                for c in clients {
                    effective.insert((view.name.clone(), remote_key(*c)), !server);
                }
            }
            RouteMode::NetworkIn => {
                for c in clients {
                    effective.insert((remote_key(*c), view.name.clone()), false);
                }
            }
            RouteMode::Local => {
                // local→local 路由：源和目的地同名，固定直连。
                effective.insert((view.name.clone(), view.name.clone()), true);
            }
        }
    }
    for (key, enabled) in overrides {
        effective.insert(key.clone(), *enabled);
    }
    effective
}

/// `sink:speaker|设备名` / `sink:virtual_mic|设备名` → 本机端点配置。
///
/// 服务端要「为每个客户端单独选播放设备」时，目的地就是这种临时设备名，
/// 会话会按需打开对应设备（不存在时忽略这条边，不会打断会话）。
fn parse_sink_spec(spec: &str) -> Option<EndpointConfig> {
    let rest = spec.strip_prefix("sink:")?;
    let (kind, device) = rest.split_once('|')?;
    let device = if device.is_empty() {
        None
    } else {
        Some(device.to_string())
    };
    match kind {
        "speaker" => Some(EndpointConfig::Speaker { device }),
        "virtual_mic" => Some(EndpointConfig::VirtualMic { device }),
        _ => None,
    }
}

fn build_routing(
    sinks_by_name: &HashMap<String, usize>,
    effective: BTreeMap<(String, String), bool>,
) -> Routing {
    let mut routing = Routing::default();
    // ---- 客户端声音：三选一，一条声音只有一个落地目标 ----
    //
    // 名字排序在前的那条边胜出，其余按**关闭**上报。这样即使有旧配置或绕过界面的调用方
    // 同时打开了多条边，引擎真正做的仍然是「只有一个目标」，界面与报告看到的也是真相
    // （而不是一条自以为生效、实际被忽略的边）。
    for ((from, to), wanted) in &effective {
        let mut enabled = *wanted;
        if let Some(peer) = remote_source(from) {
            if enabled {
                let landing = match landing_for(to, sinks_by_name) {
                    // 转发给自己不是落地目标：AEC 的输出永远不回传原客户端。
                    Landing::Client(id) if id == peer => Landing::Off,
                    other => other,
                };
                if landing == Landing::Off || routing.remote.contains_key(&peer) {
                    enabled = false;
                } else {
                    routing.remote.insert(peer, landing);
                    routing.labels.insert(peer, to.clone());
                }
            }
        }
        routing.edges.push(ForwardEdge {
            from: from.clone(),
            to: to.clone(),
            enabled,
        });
    }
    // ---- 本机采集：可同时推给多个客户端 / 多个本机设备 ----
    for ((from, to), enabled) in effective {
        if !enabled || remote_source(&from).is_some() {
            continue;
        }
        let dests = routing.local.entry(from).or_default();
        match remote_source(&to) {
            Some(id) => {
                dests.clients.insert(id);
            }
            None => {
                if let Some(idx) = sinks_by_name.get(&to) {
                    if !dests.sinks.contains(idx) {
                        dests.sinks.push(*idx);
                    }
                }
            }
        }
    }
    routing
}

/// `remote:<id>` → 客户端编号；其它名字（路由名、`sink:` 临时设备名）返回 `None`。
fn remote_source(name: &str) -> Option<ClientId> {
    name.strip_prefix("remote:")
        .and_then(|v| v.parse::<u16>().ok())
}

/// 目的地名字 → 落地目标。`sink:` 临时设备要等设备真的打开后才在 `sinks_by_name` 里，
/// 打不开的目标因此天然是 [`Landing::Off`]（这条边会被报成关闭）。
fn landing_for(to: &str, sinks_by_name: &HashMap<String, usize>) -> Landing {
    if let Some(id) = remote_source(to) {
        return Landing::Client(id);
    }
    match sinks_by_name.get(to) {
        Some(idx) => Landing::Sink(*idx),
        None => Landing::Off,
    }
}

/// Run a session until `stop` is signalled or `duration` elapses.
pub fn run_session(opts: SessionOptions) -> Result<SessionReport> {
    let cfg = &opts.config;
    if opts.synthetic {
        // Synthetic sessions emulate platform capabilities so any route can be dry-run.
        let caps = micweave_core::Capabilities {
            os: micweave_core::Capabilities::current_platform().os,
            virtual_mic: micweave_core::VirtualMicSupport::Native,
            system_loopback: true,
            mobile: false,
        };
        cfg.validate_with(&caps)?;
    } else {
        cfg.validate()?;
    }
    let format = AudioFormat::new(cfg.session.sample_rate, cfg.session.channels);
    let frame_samples = format.samples_for_ms(cfg.session.frame_ms);
    if frame_samples == 0 || format.frame_samples() == 0 {
        return Err(Error::InvalidConfig("empty frame size".into()));
    }
    let started_at_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let control = opts
        .control
        .clone()
        .unwrap_or_else(|| Arc::new(SessionControl::new(opts.capture.clone())));
    // 配置里的总开关决定「新客户端默认是否启用 AEC」；每个客户端还能在界面上单独改。
    control.set_aec_default_enabled(cfg.aec.enabled);
    control.set_aec_default_reference(cfg.aec.reference_device.clone());

    let needs_network = cfg.routes.iter().any(|r| {
        matches!(r.source, EndpointConfig::Network) || matches!(r.sink, EndpointConfig::Network)
    });
    let mut bridge: Option<NetworkBridge> = if needs_network {
        match spawn_network_bridge(&cfg.transport, opts.stop.clone()) {
            Ok(bridge) => Some(bridge),
            Err(e) => {
                // 用户在握手完成前就点了「断开连接」：这是正常收尾，不是故障。
                if opts.stop.load(Ordering::Relaxed) {
                    return Ok(empty_report(cfg));
                }
                return Err(e);
            }
        }
    } else {
        None
    };
    let inbound = bridge.as_mut().and_then(|b| b.inbound.take());

    // ---- 组装图：先建目的地（索引稳定），再建源，最后建路由视图 ----
    let mut graph = Graph {
        sources: Vec::new(),
        sinks: Vec::new(),
        remotes: BTreeMap::new(),
        outs: BTreeMap::new(),
        aec: BTreeMap::new(),
        refs: BTreeMap::new(),
        volumes: HashMap::new(),
        ref_frame: vec![0.0; frame_samples],
        routes: Vec::new(),
        link_tx_bytes: 0,
    };
    let mut sinks_by_name: HashMap<String, usize> = HashMap::new();
    for route in &cfg.routes {
        if !matches!(route.sink, EndpointConfig::Network) {
            let stages = build_stages(cfg, &route.name, &route.processing)?;
            let opened = build_sink(&route.sink, format, opts.synthetic, &route.name)?;
            sinks_by_name.insert(route.name.clone(), graph.sinks.len());
            graph.sinks.push(SinkNode {
                name: route.name.clone(),
                ep: route.sink.clone(),
                sink: opened.sink,
                stages,
                mix: SinkMixer::new(frame_samples * SINK_LANE_FRAMES),
                frame_buf: vec![0.0; frame_samples],
                frames: 0,
                samples: 0,
                underrun_baseline: 0,
                last_write_at: None,
                last_flush_at: None,
                credit_frames: 0.0,
                underruns: 0,
                device: opened.device,
                is_default: opened.is_default,
                state: DeviceState::Ok,
                hotplug_events: 0,
                last_device_probe: Instant::now(),
                level_db: -100.0,
            });
        }
    }
    for route in &cfg.routes {
        let src_network = matches!(route.source, EndpointConfig::Network);
        let sink_network = matches!(route.sink, EndpointConfig::Network);
        let mode = match (src_network, sink_network) {
            (true, false) => RouteMode::NetworkIn,
            (false, true) => RouteMode::NetworkOut,
            (false, false) => RouteMode::Local,
            (true, true) => {
                return Err(Error::InvalidConfig(format!(
                    "route '{}': network → network routing is not allowed",
                    route.name
                )))
            }
        };
        let mut source_idx = None;
        let mut sink_idx = None;
        if src_network {
            sink_idx = sinks_by_name.get(&route.name).copied();
        } else {
            let stages = build_stages(cfg, &route.name, &route.processing)?;
            // 采集关闭时**根本不打开设备**：服务端默认不采集任何东西，等用户手动开启。
            let capture_on = opts.capture.load(Ordering::Relaxed);
            let mut source = None;
            let mut device = None;
            let mut is_default = false;
            if capture_on {
                let opened = build_source(&route.source, format, opts.synthetic, &route.name)?;
                source = Some(opened.source);
                device = opened.device;
                is_default = opened.is_default;
            }
            source_idx = Some(graph.sources.len());
            graph.sources.push(SourceNode {
                name: route.name.clone(),
                ep: route.source.clone(),
                source,
                stages,
                pending: Vec::with_capacity(frame_samples * 4),
                read_buf: vec![0.0; 2048.max(frame_samples)],
                frame_buf: vec![0.0; frame_samples],
                frames: 0,
                samples: 0,
                underruns: 0,
                starved_since: None,
                device,
                is_default,
                next_open_attempt: Instant::now(),
                state: if capture_on {
                    DeviceState::Ok
                } else {
                    DeviceState::Idle
                },
                hotplug_events: 0,
                last_device_probe: Instant::now(),
                level_db: -100.0,
            });
            if !sink_network {
                sink_idx = sinks_by_name.get(&route.name).copied();
            }
        }
        graph.routes.push(RouteView {
            name: route.name.clone(),
            mode,
            source: source_idx,
            sink: sink_idx,
            aggregates_remotes: src_network,
        });
    }

    let tick_period = Duration::from_millis(2);
    let mut tracker = LatencyTracker::new(16_384);
    let session_start = Instant::now();
    let mut last_status_write = Instant::now();
    // 文件落盘另有一个节奏（见 [`STATUS_FILE_INTERVAL`]）：起始值往前挪一格，
    // 保证会话起来后**第一份状态一定落盘**。
    let mut last_file_write = Instant::now()
        .checked_sub(STATUS_FILE_INTERVAL)
        .unwrap_or_else(Instant::now);
    let status_path = opts.status_path.clone();
    let mut rate_sampler = RateSampler::default();
    let mut routing = Routing::default();
    let mut routing_version = u64::MAX;
    let mut routing_clients: Vec<ClientId> = Vec::new();
    // 通讯数据测试：文件落在程序运行目录，方便用户直接取走分析。
    let mut link_state = LinkTestState::new(
        link_test_dir(),
        link_test_receiver_meta(cfg, bridge.as_ref()),
    );
    let mut link_sender: Option<LinkTestSender> = None;
    // 管线诊断：会话线程独占的计数器，每秒生成一份快照写进状态。
    let mut probe = PipelineProbe::new(format, cfg.session.frame_ms);
    // 状态文件写盘移到独立线程：`std::fs::write` 在某些平台（Android 外部存储）会阻塞
    // 上百毫秒，把它留在会话线程上会直接吃掉音频帧。
    let status_writer = StatusWriter::new(opts.status_path.clone());
    let mut device_watcher = DeviceWatcher::new(DEVICE_PROBE_INTERVAL);
    let mut last_tick_at = Instant::now();
    // 转发边的默认值按本端角色区分：服务端不默认把麦克风推给任何客户端。
    let bridge_role: &str = bridge.as_ref().map(|b| b.role).unwrap_or("listen");

    loop {
        let tick_started = Instant::now();
        // 一轮测试跑完（或本端没有在对端记录）之前，忽略新的点击：一次点击 = 一轮 = 一个文件。
        let sender_busy = link_sender.as_ref().map(|s| !s.is_done()).unwrap_or(false);
        if let Some(opts) = control.take_link_test() {
            if sender_busy {
                tracing::info!("link test already running; ignoring the new request");
            } else {
                tracing::info!(
                    packets = opts.packets,
                    pps = opts.packets_per_sec,
                    bytes = opts.payload_bytes,
                    "starting link test"
                );
                link_sender = Some(LinkTestSender::new(&opts, Instant::now()));
                link_state.summary = None;
            }
        }
        if let Some(sender) = link_sender.as_mut() {
            // 每个 tick 补发到点该发的包：某次 tick 变慢也不会把整轮拖长。
            for payload in sender.poll_due(Instant::now(), 64) {
                if let Some(bridge) = bridge.as_ref() {
                    let bytes = payload.len();
                    let _ = bridge.outbound.send(OutboundAudio {
                        target: None,
                        stream_id: 0,
                        seq: 0,
                        timestamp: 0,
                        frame_type: FrameType::Test,
                        payload,
                    });
                    probe.link_test_packet(bytes);
                    // 探测包是广播（target = None）：实际发出的负载 = 负载 × 收件端数。
                    let copies = bridge.client_count().max(1) as u64;
                    graph.link_tx_bytes += bytes as u64 * copies;
                }
            }
        }
        // 路由表只在开关或客户端集合变化时重建。
        let registry_started = Instant::now();
        let clients: Vec<ClientId> = bridge
            .as_ref()
            .map(|b| b.clients().into_iter().map(|c| c.id).collect())
            .unwrap_or_default();
        probe.registry_lock(registry_started.elapsed());
        let version = control.version();
        if version != routing_version || clients != routing_clients {
            let overrides: BTreeMap<(String, String), bool> = control
                .forwards()
                .into_iter()
                .map(|e| ((e.from, e.to), e.enabled))
                .collect();
            let effective = effective_edges(&graph.routes, &clients, &overrides, bridge_role);
            // 「按客户端选播放设备」的目的地是临时的 `sink:<kind>|<device>`：
            // 第一次出现时才打开设备，打不开就跳过这条边（不影响会话）。
            for ((_, to), enabled) in &effective {
                if !enabled || sinks_by_name.contains_key(to) {
                    continue;
                }
                let Some(ep) = parse_sink_spec(to) else {
                    continue;
                };
                match build_sink(&ep, format, opts.synthetic, to) {
                    Ok(opened) => {
                        let stages = build_stages(cfg, to, &[])?;
                        sinks_by_name.insert(to.clone(), graph.sinks.len());
                        graph.sinks.push(SinkNode {
                            name: to.clone(),
                            ep,
                            sink: opened.sink,
                            stages,
                            mix: SinkMixer::new(frame_samples * SINK_LANE_FRAMES),
                            frame_buf: vec![0.0; frame_samples],
                            frames: 0,
                            samples: 0,
                            underrun_baseline: 0,
                            last_write_at: None,
                            last_flush_at: None,
                            credit_frames: 0.0,
                            underruns: 0,
                            device: opened.device,
                            is_default: opened.is_default,
                            state: DeviceState::Ok,
                            hotplug_events: 0,
                            last_device_probe: Instant::now(),
                            level_db: -100.0,
                        });
                    }
                    Err(e) => {
                        tracing::warn!(destination = %to, error = %e, "cannot open requested output device; edge ignored");
                    }
                }
            }
            routing = build_routing(&sinks_by_name, effective);
            routing_version = version;
            routing_clients = clients.clone();
            // 每个客户端的音量（界面上的唯一一个滑块）：随开关一起同步，下一个 tick 生效。
            graph.volumes = clients
                .iter()
                .map(|id| (*id, control.client_volume(*id)))
                .collect();
            // 按客户端 AEC：每个客户端一套实例（参考 = 该客户端选定的系统回环，
            // 近端 = 它的上行音频）。
            let aec_settings: BTreeMap<ClientId, ClientAecSettings> = clients
                .iter()
                .map(|id| (*id, control.client_aec(*id)))
                .collect();
            graph.sync_client_aec(cfg, &aec_settings)?;
            // 原始采样缓冲登记给状态导出用（AEC 线程写、导出线程读）。
            for (id, node) in &graph.aec {
                control.register_aec_tap(*id, node.tap.clone());
            }
            // 参考采流：每个启用 AEC 的客户端按**自己选的系统回环设备**开一路采流。
            // 换设备、关 AEC、客户端离开都在这里生效（不需要重连）。
            graph.sync_reference_sources(&aec_settings);
            // 出站流按需建立：没有收件客户端就不需要编码器，也不再常驻。
            //
            // 每条流一个编码器（独立流号）：源推流、客户端音频（含 AEC 之后的那一版）
            // 转发流两种，互不共用，避免两套 seq 挤在同一条 wire 流上。
            let mut desired: Vec<(String, TxKind, u16)> = Vec::new();
            for (idx, src) in graph.sources.iter().enumerate() {
                let push_needed = routing
                    .local
                    .get(&src.name)
                    .map(|d| !d.clients.is_empty())
                    .unwrap_or(false);
                if push_needed {
                    desired.push((
                        src.name.clone(),
                        TxKind::Push,
                        (idx as u16).saturating_add(1),
                    ));
                }
            }
            for peer in &clients {
                // 只有「转发给另一个客户端」这一种落地方式需要编码流；落地本机设备不用。
                let needed = matches!(
                    routing.remote.get(peer),
                    Some(Landing::Client(id)) if id != peer
                );
                if needed {
                    desired.push((
                        remote_key(*peer),
                        TxKind::Forward,
                        (0x1000u16).wrapping_add(*peer),
                    ));
                }
            }
            // 不再需要的流（开关关了、客户端走了）就地回收，状态里的「出站构成」也就
            // 不会留着一堆 0 kbit/s 的僵尸行。
            let keep: BTreeSet<String> = desired.iter().map(|(key, _, _)| key.clone()).collect();
            graph.outs.retain(|key, _| keep.contains(key));
            for (key, kind, stream_id) in desired {
                if graph.outs.contains_key(&key) {
                    continue;
                }
                let out = RemoteOut::new(
                    stream_id,
                    kind,
                    format,
                    cfg.session.frame_ms,
                    cfg.transport.bitrate_bps,
                    cfg.transport.fec,
                )?;
                graph.outs.insert(key, out);
            }
        }

        // 本机采集只看用户开关：勾上 AEC **不再**顺带打开麦克风。
        //
        // AEC 的参考来自本机输出设备、近端来自客户端上行，两者都与本机麦克风无关；
        // 服务端电脑通常根本没有麦克风，强制打开采集设备只会平白多一次打开失败
        // （报告里那句「采集设备打不开」就是这么来的）。
        let push_on = opts.capture.load(Ordering::Relaxed);
        let env = TickEnv {
            cfg,
            synthetic: opts.synthetic,
            format,
            frame_samples,
            frame_ms: cfg.session.frame_ms,
            jitter_target_ms: cfg.transport.jitter_target_ms,
            fec: cfg.transport.fec,
            push: push_on,
            inbound: inbound.as_ref(),
            outbound: bridge.as_ref().map(|b| &b.outbound),
            routing: &routing,
            tap: opts.inbound_tap.as_ref(),
            tap_client: control.tap_client(),
        };
        let slowest = graph.tick(&env, &mut link_state, &mut probe)?;
        link_state.poll();
        // 每秒对账一次「设备侧到底丢了多少」：出站队列满的包数由网桥记录。
        if let Some(bridge) = bridge.as_ref() {
            probe.recv_queue_dropped(bridge.dropped_inbound());
        }
        let probe_started = Instant::now();
        // 枚举在工作线程里做；音频线程只取结果做名字比对，不再被 WASAPI 枚举卡住 200 ms。
        if let Some(lists) = device_watcher.poll() {
            probe_devices(&mut graph, cfg, opts.synthetic, &lists, &mut probe);
        }
        let probe_ms = probe_started.elapsed().as_secs_f64() * 1000.0;
        let slowest = if probe_ms > slowest.1 {
            // 探活也算进「本 tick 最慢阶段」，否则卡在枚举设备上会被误记到别的阶段。
            ("device-probe", probe_ms)
        } else {
            slowest
        };
        // tick 间隔（而不是 tick 内的净工作时间）才反映会话循环有没有被拖慢：
        // 一次 1.7 s 的卡顿会直接体现在下一次的间隔里。
        let interval = tick_started.saturating_duration_since(last_tick_at);
        last_tick_at = tick_started;
        tracker.push(tick_started.elapsed().as_secs_f64() * 1000.0);
        probe.tick(interval, push_on, Some(slowest));

        let elapsed = session_start.elapsed();
        if opts.stop.load(Ordering::Relaxed) || opts.duration.map(|d| elapsed >= d).unwrap_or(false)
        {
            break;
        }
        if last_status_write.elapsed() >= STATUS_PUBLISH_INTERVAL {
            last_status_write = Instant::now();
            let rates = rate_sampler.sample(bridge.as_ref());
            let pipeline = probe.snapshot(push_on);
            let (status, _) = make_status(
                cfg,
                &graph,
                &routing,
                bridge.as_ref(),
                &mut rate_sampler,
                &tracker,
                elapsed,
                started_at_unix,
                true,
                rates,
                &build_aec_status(cfg, &graph),
                link_state.status(link_sender.as_ref()),
                pipeline,
            );
            // 内存副本每次更新（界面/FFI 直接读它，要跟手）；**文件**仍按 1 s 落盘：
            // 外部读状态文件的工具不需要 10 Hz，序列化 + 写盘才是真正贵的部分。
            let to_file = last_file_write.elapsed() >= STATUS_FILE_INTERVAL;
            if to_file {
                last_file_write = Instant::now();
            }
            let publish_started = Instant::now();
            publish_status(
                &status_path,
                opts.status_sink.as_ref(),
                &status_writer,
                &status,
                to_file,
            );
            probe.status_write(publish_started.elapsed());
        }
        let spent = tick_started.elapsed();
        if spent < tick_period {
            sleep_precise(tick_period - spent);
        }
    }

    // 会话结束时把还没收尾的测试文件补上汇总行，用户拿到的文件总是完整的。
    link_state.finish();
    let elapsed = session_start.elapsed();
    let tick_latency = tracker.stats();
    let final_rates = rate_sampler.sample(bridge.as_ref());
    let final_pipeline = probe.snapshot(opts.capture.load(Ordering::Relaxed));
    let (final_status, report) = make_status(
        cfg,
        &graph,
        &routing,
        bridge.as_ref(),
        &mut rate_sampler,
        &tracker,
        elapsed,
        started_at_unix,
        false,
        final_rates,
        &build_aec_status(cfg, &graph),
        link_state.status(link_sender.as_ref()),
        final_pipeline,
    );
    // 收尾这一次必须落盘（用户要拿到最终状态），所以同步写。
    publish_status_blocking(
        &opts.status_path,
        opts.status_sink.as_ref(),
        &status_writer,
        &final_status,
    );
    let _ = tick_latency;
    Ok(report)
}

/// 数据目录覆盖（移动端必须显式设置：进程工作目录 `/` 不可写）。
static DATA_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// 指定通讯测试记录与诊断报告的默认输出目录（桌面端可不设，默认用程序运行目录）。
pub fn set_data_dir(dir: PathBuf) {
    let _ = DATA_DIR.set(dir);
}

/// 通讯数据测试文件放在程序运行目录；`MICWEAVE_LINKTEST_DIR` 可以指定到别处（测试与
/// 便携用法），文件里仍然记录绝对路径。
fn link_test_dir() -> PathBuf {
    if let Some(dir) = DATA_DIR.get() {
        return dir.clone();
    }
    std::env::var_os("MICWEAVE_LINKTEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

fn stats_line(label: &str, stats: &LatencyStats) -> String {
    if stats.count == 0 {
        return format!("- {label}：无样本\n");
    }
    format!(
        "- {label}：p50 {:.2} ms · p95 {:.2} ms · max {:.2} ms（{} 个样本）\n",
        stats.p50_ms, stats.p95_ms, stats.max_ms, stats.count
    )
}

/// AEC 现状判读：**只记事实与下一步，不设达标门槛**。
///
/// 0.4.0 起删掉固定 dB 档位（原来的「≥20 dB 很强 / 12–20 良好 / …」）与「已达标 / 未达标」
/// 结论：验收的唯一口径是用户实际听感（`docs/requirements-alignment.md` §6.1）。理由也写在
/// 那儿——为了把数字做大会去堆算力（听感不会更好），而颤音、破音、断续、卡顿这些真问题在
/// ERLE 里根本看不见，甚至会被为了冲高数字的操作制造出来。这里给出的数字只用来定位问题。
fn aec_acceptance(aec: &AecStatus, engine: &AecDiagnostics) -> (&'static str, String) {
    if engine.headroom_db <= 0.0 {
        return (
            "还没有可判读的数据",
            "理论上限还没估计出来（远端放音不足约 1 s，或 AEC 没在跑）；这一项先空着，\
             等有声音再导一份"
                .to_string(),
        );
    }
    let achieved = engine.headroom_achieved;
    let headroom = engine.headroom_db;
    // 上游是否干净只决定「下一步该查哪里」，与「过不过」无关。
    let upstream_ok = engine.far_clip_ratio < 0.001
        && aec.reference_silent_ratio < 0.3
        && engine.coherence >= 0.5
        && (engine.delay_accepts > 0
            || engine.delay_confidence >= 0.5
            || engine.delay_correlation >= 0.5);
    let facts = format!(
        "已消 {:.1} dB（这条链路按近端噪声底算的上限约 {:.1} dB，占 {:.0}%）；\
         参考削波 {:.3}%、参考静音 {:.0}%、相干度 {:.2}、延迟采信 {} 次",
        headroom * achieved,
        headroom,
        achieved * 100.0,
        engine.far_clip_ratio * 100.0,
        aec.reference_silent_ratio * 100.0,
        engine.coherence,
        engine.delay_accepts
    );
    let next = if upstream_ok {
        "上游指标看着干净：以听感为准——还能听到回声就继续调算法；颤音、破音、断续这类问题\
         要单独听、单独查（它们不会体现在 ERLE 上）"
    } else {
        "先把采集条件理顺（削波/参考静音/延迟置信度）再听一次，别急着改算法"
    };
    ("按听感判定（不设 dB 门槛）", format!("{facts}。{next}"))
}

/// 把 ERLE 曲线压成一行（最多 12 个等距采样点）：报告里看趋势比看 240 个数字有用。
fn erle_curve_summary(curve: &[f32]) -> Option<String> {
    let curve: Vec<f32> = curve.iter().copied().filter(|v| v.is_finite()).collect();
    if curve.len() < 2 {
        return None;
    }
    let points = 12.min(curve.len());
    let mut out = Vec::with_capacity(points);
    for i in 0..points {
        let idx = i * (curve.len() - 1) / (points - 1);
        out.push(format!("{:.1}", curve[idx]));
    }
    Some(out.join(" → "))
}

/// 一句话结论：回声没消掉时，先看 AEC 有没有在工作，再看参考，最后看 ERLE。
fn echo_verdict(aec: &AecStatus) -> String {
    if !aec.enabled {
        return "AEC 未启用（没有任何客户端启用）：在「客户端」面板里按客户端勾选「AEC（本客户端）」——\
                参考取自该客户端选定的系统回环（电脑实际放出来的声音），近端是该客户端上传的音频"
            .into();
    }
    if aec.bypassed {
        return "AEC 被显式旁路（bypass）：处理链整段跳过，回声不会被抑制".into();
    }
    if aec
        .clients
        .iter()
        .any(|c| c.enabled && c.reference_frames == 0)
    {
        let ids: Vec<String> = aec
            .clients
            .iter()
            .filter(|c| c.enabled && c.reference_frames == 0)
            .map(|c| format!("#{}", c.id))
            .collect();
        // 能拿到「为什么打不开」就直接写出来：只说「没打开」等于让用户去猜。
        let reasons: Vec<String> = aec
            .clients
            .iter()
            .filter(|c| c.enabled && c.reference_frames == 0)
            .filter_map(|c| c.reference_error.clone())
            .collect();
        let why = if reasons.is_empty() {
            "（它的参考设备=系统回环没打开，或一直没采到样本）".to_string()
        } else {
            format!("（参考回环打不开：{}）", reasons.join("；"))
        };
        return format!(
            "客户端 {} 没有参考{why}：这些 AEC 整条在透传，本次**没有**消掉任何回声——\
             在那一行的参考设备下拉框里换一台可用的输出设备",
            ids.join(" / ")
        );
    }
    if !aec.reference_seen {
        return "参考回环里一直没有声音：整条 AEC 在透传（那台输出设备一直放的是静音，或客户端没在上传）"
            .into();
    }
    if aec.reference_silent_ratio > 0.98 {
        return "远端参考几乎全是静音：AEC 没有可对齐的参考，实际仍在透传".into();
    }
    match aec.erle_mean_db.or(aec.erle_db) {
        None => "AEC 已收到参考但还没产出 ERLE：再让它跑十几秒后重新导出".into(),
        Some(erle) => {
            let delay = match aec.engine.as_ref() {
                Some(engine) => format!(
                    "自动估计的参考延迟 {:.1} ms（置信度 {:.2} / 互相关 {:.2}，采信 {}/{} 次，改写 {} 次）",
                    engine.estimated_delay_ms,
                    engine.delay_confidence,
                    engine.delay_correlation,
                    engine.delay_accepts,
                    engine.delay_searches,
                    engine.delay_updates
                ),
                None => "引擎还没给出延迟估计".into(),
            };
            // 不给「强/弱」档位：同一个 dB 数在不同链路上听感完全不同，档位只会诱导「把
            // 数字做上去」。这里只说现状与下一步该查什么。
            let next = if erle < 6.0 {
                "偏小：先看下面那条延迟估计的置信度——参考里没有清晰的对齐峰时（对端外放音量太小、\
                 手机离那台设备太远），消回量上不去"
            } else if erle < 12.0 {
                "已生效；多跑十几秒再看是否继续收敛（延迟刚采信时滤波器还在适应）"
            } else {
                "数字上已经消掉相当一部分；能不能接受仍以你听到的为准（颤音/破音/断续这类问题\
                 不体现在 ERLE 上）"
            };
            format!("回声抑制量 {erle:.1} dB；{delay}；{next}")
        }
    }
}

/// 依据状态给出可执行的下一步（按重要性排序，最多几条）。
fn echo_actions(aec: &AecStatus, diag: &PipelineDiagnostics) -> Vec<String> {
    let mut actions = Vec::new();
    if !aec.enabled {
        actions.push(
            "在「客户端」面板里给对应客户端勾选「AEC（本客户端）」：参考 = 该客户端选定的\
             系统回环（电脑实际放出来的声音），近端 = 它上传的音频"
                .into(),
        );
        return actions;
    }
    if aec.bypassed {
        actions.push("关闭 AEC 旁路（配置 `aec.bypass = false`）".into());
    }
    let no_reference: Vec<String> = aec
        .clients
        .iter()
        .filter(|c| c.enabled && c.reference_frames == 0)
        .map(|c| format!("#{}", c.id))
        .collect();
    if !no_reference.is_empty() {
        let reasons: Vec<String> = aec
            .clients
            .iter()
            .filter(|c| c.enabled && c.reference_frames == 0)
            .filter_map(|c| c.reference_error.clone())
            .collect();
        let why = if reasons.is_empty() {
            "打不开或一直没采到样本".to_string()
        } else {
            format!("打不开：{}", reasons.join("；"))
        };
        actions.push(format!(
            "客户端 {} 还没有参考：它选的那台参考设备（系统回环）{why}。\
             在那一行的参考设备下拉框里换一台可用的输出设备（或先关掉占用它的程序）——\
             没有参考时 AEC 不处理，整条透传",
            no_reference.join(" / ")
        ));
    }
    if !aec.reference_seen {
        actions.push(
            "先让本机那台输出设备真的出声（客户端在放音、音量不为 0、设备没被切走）：没有参考信号，AEC 无从下手"
                .into(),
        );
    } else if aec.reference_silent_ratio > 0.9 {
        actions.push(format!(
            "参考有 {:.0}% 的帧是静音：确认目的地设备真的在放音（音量、是否静音、输出设备是否正确）",
            aec.reference_silent_ratio * 100.0
        ));
    }
    if aec.reference_seen && aec.erle_mean_db.unwrap_or(0.0) < 6.0 {
        match aec.engine.as_ref() {
            Some(engine) if engine.delay_accepts == 0 => actions.push(
                "引擎还没采信过一次延迟估计：参考信号太弱或太吵（那台输出设备的音量、手机的位置），\
                 先把回声能量抬高再评估"
                    .into(),
            ),
            Some(engine) if engine.delay_confidence < 0.5 && engine.delay_correlation < 0.5 => {
                actions.push(format!(
                    "延迟估计两条证据都不足（置信度 {:.2}、互相关 {:.2}）：参考里既没有清晰的直达声峰，\
                     麦克风里也没有多少参考的线性副本；检查本机是否在向虚拟声卡/耳机静音输出，\
                     或对端是否把对端声音混进了别的处理",
                    engine.delay_confidence, engine.delay_correlation
                ))
            }
            _ => {}
        }
    }
    if let Some(engine) = aec.engine.as_ref() {
        if engine.far_clip_ratio > 0.001 {
            actions.push(format!(
                "远端参考有 {:.2}% 的样本削波：这是非线性失真的直接来源（线性滤波消不掉），\
                 把对端外放音量或本机采集增益调低",
                engine.far_clip_ratio * 100.0
            ));
        }
        if engine.double_talk_ratio > 0.6 {
            actions.push(format!(
                "双讲占比 {:.0}%：本端几乎一直在说话，双讲期间自适应只能保守更新，\
                 建议在只有对端放音时评估 ERLE",
                engine.double_talk_ratio * 100.0
            ));
        }
        if engine.estimated_delay_ms > 0.0 && aec.delay_ms > 0.5 {
            actions.push(format!(
                "检测到手填覆盖值 `aec.delay_ms` = {:.1} ms，同时引擎自动估计为 {:.1} ms：\
                 除非你在做对照实验，否则清掉手填值让引擎自己对齐",
                aec.delay_ms, engine.estimated_delay_ms
            ));
        }
    }
    if let (Some(mic), Some(reference)) = (aec.mic_level_db, aec.reference_level_db) {
        if reference - mic < -20.0 {
            actions.push(format!(
                "参考比近端低 {:.0} dB：那台输出设备的音量偏小，或手机离它太远，回声弱到测不准，也会让 ERLE 失真",
                mic - reference
            ));
        }
    }
    if diag.decode.conceal_ratio > 0.05 {
        actions.push(format!(
            "客户端上行有 {:.0}% 的帧靠解码补帧（PLC）：AEC 的输入本身是碎的，先让上行跑稳再评估消回效果",
            diag.decode.conceal_ratio * 100.0
        ));
    }
    actions
}

/// 把状态文件渲染成一份**回声消除**诊断报告（末尾附完整 JSON）。
///
/// 这份报告只回答一个问题：回声为什么没消掉。所以它按回声链路的因果顺序组织——
/// **回声路径延迟 → 消回效果（ERLE）→ 参考信号质量 → 建议动作**，通用管线指标压缩成
/// 一张附表，只用来排除「根本没收/没发」这类前置故障。
pub fn diagnostics_markdown(status: &StatusFile) -> String {
    diagnostics_markdown_with_audio(status, "")
}

/// 同 [`diagnostics_markdown`]，但可以插入「原始采样」小节（由 [`export_diagnostics_with_audio`] 生成）。
fn diagnostics_markdown_with_audio(status: &StatusFile, audio: &str) -> String {
    let mut out = String::with_capacity(8192);
    out.push_str("# MicWeave 回声消除诊断报告\n\n");
    out.push_str(&format!(
        "- 会话：{}（pid {}）\n- 运行时长：{:.1} s\n- 版本：{} / {} {}\n- 帧格式：{} Hz · {} ch · {} ms\n- 网络角色：{}\n",
        status.name,
        status.pid,
        status.uptime_secs,
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        status.session_format.sample_rate,
        status.session_format.channels,
        status
            .pipeline
            .as_ref()
            .map(|p| p.frame_ms)
            .unwrap_or(micweave_core::FRAME_MS),
        status
            .network
            .as_ref()
            .map(|n| n.role.as_str())
            .unwrap_or("local"),
    ));
    let Some(diag) = status.pipeline.as_ref() else {
        out.push_str("\n> 会话尚未产出管线指标。\n");
        return out;
    };
    out.push_str(&format!("\n## 结论\n\n> {}\n\n", echo_verdict(&status.aec)));
    let aec = &status.aec;
    out.push_str("## 回声路径\n\n");
    out.push_str(
        "- 信号定义（全报告统一）：**参考** = 该客户端选定的**系统回环**（那台输出设备实际\
         放出来的声音）；**近端** = 该客户端上传并解码后的音频（人声 + 房间里被它收回去的\
         外放声 + 环境噪声）。两者都不是本机麦克风\n",
    );
    out.push_str(&format!(
        "- AEC：{}（enabled {}，bypass {}，引擎 `{}`）\n",
        if aec.processing {
            "正在消回"
        } else {
            "当前透传"
        },
        aec.enabled,
        aec.bypassed,
        aec.backend
    ));
    // 近端连续性：近端现在是客户端上行，断供/补帧会让参考与近端出现空洞，自适应对不齐。
    out.push_str(&format!(
        "- 近端连续性：解码补帧（PLC）占比 {:.1}%（> 5% 说明客户端上行本身在断，\
         AEC 的输入是碎的；先解决上行链路再谈消回量）\n",
        diag.decode.conceal_ratio * 100.0
    ));
    match aec.engine.as_ref() {
        Some(engine) => {
            out.push_str(&format!(
                "- 参考-近端延迟（**自动估计**，搜索上限 1000 ms）：{:.1} ms · 置信度 {:.2} · 互相关 {:.2} · 主峰 {:.2} · \
                 采信 {} 次 / 改写 {} 次 / 搜索 {} 次\n",
                engine.estimated_delay_ms,
                engine.delay_confidence,
                engine.delay_correlation,
                engine.delay_peak,
                engine.delay_accepts,
                engine.delay_updates,
                engine.delay_searches
            ));
            out.push_str(
                "- 两条采信证据（满足任一即采信）：**置信度** = PHAT 主峰相对次峰的清晰度（连续强回放时\
                 峰会被抹平）；**互相关** = 主峰 lag 上近端与参考的归一化相关（回声强、相干度高时接近 1）。\
                 两者都不够才拒绝，所以错位/噪声峰不会被采信\n",
            );
            out.push_str(&format!(
                "- 自适应滤波器：{} 个分区块 × {:.0} ms = {:.0} ms 回声尾巴（覆盖对齐之后的房间混响与设备抖动）；\
                 最长 1000 ms 的延迟由环形缓冲承担，不靠加抽头\n",
                engine.partitions, engine.frame_ms, engine.tail_ms
            ));
        }
        None => out.push_str("- 引擎未提供延迟估计（该引擎不做自动对齐）\n"),
    }
    out.push_str(&format!(
        "- 初始化延迟（`aec.delay_ms` / 该客户端实测值）：{:.1} ms —— 正常应为 0：延迟由引擎自动估计，\
         实测值只作为第一个估计之前的起点\n",
        aec.delay_ms
    ));
    out.push_str(&format!(
        "- AEC 算法延迟：{:.2} ms（重采样往返 + 一个 hop）\n",
        aec.algorithmic_latency_ms
    ));
    out.push_str(&format!(
        "- 处理进度：{} 个 hop{}；参考是否到达过：{}\n",
        aec.hops,
        if aec.hops == 0 {
            "（AEC 还没跑起来：客户端没在上传音频，或参考里一直没有声音）"
        } else {
            ""
        },
        if aec.reference_seen { "是" } else { "否" }
    ));
    if !aec.clients.is_empty() {
        out.push_str("\n### 每个客户端（各自一套引擎与延迟）\n\n");
        out.push_str(
            "参考取自**这个客户端选定的系统回环设备**（电脑实际放出来的声音），\
             近端是**它自己上传的音频**；参考设备、延迟、滤波器各自独立。\n\n",
        );
        for client in &aec.clients {
            out.push_str(&format!(
                "- 客户端 #{}：AEC {} · 参考设备 {} · 已灌参考 {} 样本 · 实测初始延迟 {}（引擎生效 {:.1} ms）· \
                 自动估计 {:.1} ms（置信度 {:.2} / 互相关 {:.2}，采信 {}/{} 次，改写 {} 次）· \
                 ERLE {} · hop {} · 参考{} · 处理{}\n",
                client.id,
                if client.enabled {
                    "已启用"
                } else {
                    "未启用"
                },
                client
                    .reference_device
                    .as_deref()
                    .map(|d| format!("`{d}`"))
                    .unwrap_or_else(|| match client.reference_error.as_deref() {
                        Some(err) => format!("**无**（回环打不开：`{err}`）"),
                        None => "**无**（回环没打开）".into(),
                    }),
                client.reference_frames,
                client
                    .measured_delay_ms
                    .map(|v| format!("{v:.1} ms"))
                    .unwrap_or_else(|| "未测".into()),
                client.applied_delay_ms,
                client.estimated_delay_ms,
                client.delay_confidence,
                client.delay_correlation,
                client.delay_accepts,
                client.delay_searches,
                client.delay_updates,
                client
                    .erle_db
                    .map(|v| format!("{v:.1} dB"))
                    .unwrap_or_else(|| "无样本".into()),
                client.hops,
                if client.reference_seen {
                    "到达"
                } else {
                    "未到达"
                },
                if client.reference_frames == 0 {
                    "**未处理（无参考）**"
                } else if client.processing {
                    "中"
                } else {
                    "未开始（近端还没来）"
                }
            ));
            if client.realigning {
                out.push_str(
                    "  - 刚换过参考设备：滤波器已重置，**正在重新对齐**（几秒内延迟与 ERLE 会重新收敛）\n",
                );
            }
            out.push_str(&format!(
                "  - 换过参考设备 {} 次（每次都会重建滤波器；这一轮的延迟/ERLE 与之前不可直接比较）\n",
                client.realign_count
            ));
            out.push_str(&format!(
                "  - 参考选择：{}（`None` = 跟随系统默认播放设备）\n",
                client
                    .reference_selected
                    .as_deref()
                    .map(|d| format!("`{d}`"))
                    .unwrap_or_else(|| "系统默认".into()),
            ));
            if client.enabled && client.reference_frames == 0 {
                match (client.reference_error.as_deref(), client.reference_device.as_deref()) {
                    (Some(err), _) => out.push_str(&format!(
                        "  - 它的参考（系统回环）**打不开**：`{err}`。设备不存在、被别的程序独占、\
                         或系统把它禁用了都会这样；**没有参考就不处理，整条透传**。\
                         在参考设备下拉框里换一台可用的输出设备，或先把占用它的程序关掉\n"
                    )),
                    (None, Some(device)) => out.push_str(&format!(
                        "  - 它的参考（系统回环）已打开（`{device}`）但一直没采到样本：那台设备上现在\
                         没有声音在放。**没有参考就不处理，整条透传**；让那台设备出声（客户端在放音、\
                         音量不为 0）后参考样本数才会增长\n"
                    )),
                    (None, None) => out.push_str(
                        "  - 它的参考（系统回环）还没打开：**没有参考就不处理，整条透传**，\
                         稍后会按退避自动重试\n",
                    ),
                }
            }
        }
    }

    // ---- 接线与电平：报告要能回答「这路声音到底去了哪、音量多大」 ----
    if let Some(net) = status.network.as_ref() {
        if !net.clients.is_empty() {
            out.push_str("\n## 接线与电平（每个客户端）\n\n");
            out.push_str(
                "去向只有三选一 + 暂不输出（引擎只保留一个目标）；音量作用在**处理后**那一路，\
                 「处理后电平」就是实际出去的那个信号的电平，原始上行只用于看清采集条件。\n\n",
            );
            for client in &net.clients {
                out.push_str(&format!(
                    "- 客户端 #{}：去向 {} · 音量 {:.0}% · 原始上行 {:.1} dBFS · 处理后 {:.1} dBFS · 收 {} 帧 · ↓{:.1} / ↑{:.1} kbit/s\n",
                    client.id,
                    client.destination.as_deref().unwrap_or("（暂不输出）"),
                    client.volume * 100.0,
                    client.level_db,
                    client.processed_level_db,
                    client.rx_frames,
                    client.rx_kbps,
                    client.tx_kbps
                ));
            }
        }
    }
    let enabled_edges: Vec<String> = status
        .forwards
        .iter()
        .filter(|e| e.enabled)
        .map(|e| format!("`{}` → `{}`", e.from, e.to))
        .collect();
    out.push_str(&format!(
        "- 当前生效的转发边：{}\n",
        if enabled_edges.is_empty() {
            "（无）".to_string()
        } else {
            enabled_edges.join("、")
        }
    ));

    out.push_str("\n## AEC 输出路径（先看这里）\n\n");
    out.push_str(
        "> 这里的「近端」= 该客户端上传并解码后的音频。输出按它那一行的**去向**落地/转发，\
         且从不回传原客户端。\n\n",
    );
    {
        let o = aec.output;
        let ratio = if o.resample_ratio > 0.0 {
            o.resample_ratio
        } else {
            1.0
        };
        out.push_str(&format!(
            "- 近端输入 {} 样本 → AEC 输出 {} 样本（{} 帧）· 会话格式 {} Hz × {} 声道\n",
            o.in_samples,
            o.out_samples,
            o.out_frames,
            status.session_format.sample_rate,
            status.session_format.channels
        ));
        out.push_str(&format!(
            "- 重采样比例 {ratio:.3}（48k→16k→48k 应为 3.000）· 补零 {} 样本 · 超限丢弃 {} 样本\n",
            o.padded_samples, o.dropped_samples
        ));
        out.push_str(&format!(
            "- 输出 vs 近端互相关 {:.2}（< 0.5 = 变调/错位/被参考污染）· 对齐延迟 {:.1} ms（应 ≈ 算法延迟 {:.1} + 打底 40 ms）\n",
            o.align_correlation, o.align_lag_ms, aec.algorithmic_latency_ms
        ));
        if o.out_samples != o.in_samples || o.padded_samples > 0 || o.dropped_samples > 0 {
            out.push_str(
                "> 输出与近端不等长、或有补零/丢样本：**这就是「听不清」的直接原因**。AEC 的 \
                 16 kHz / 256 样本 hop 与会话帧的换算必须严格等比率，输出也不许凑不满就补零。\n",
            );
        } else if o.align_correlation > 0.0 && o.align_correlation < 0.5 {
            out.push_str(
                "> 输出与近端对不上（互相关低）：时间轴被搬动或被参考信号污染，听感是变调、\
                 重影、对方的声音从本机这一路又漏了一遍。\n",
            );
        }
    }
    // 「没有参考」是「AEC 开了也没用」的最常见前提，必须在报告里直接写清楚，避免下次再从
    // 听感（断续、颤音、听不清）倒推原因：参考 = 本机写进输出设备的样本，一个客户端没有任何
    // 本机目的地时，它的 AEC 根本没有可对齐的信号，整条透传。
    let no_reference: Vec<ClientId> = aec
        .clients
        .iter()
        .filter(|c| c.enabled && c.reference_frames == 0)
        .map(|c| c.id)
        .collect();
    if !no_reference.is_empty() {
        out.push_str("\n### 无参考：这些客户端的 AEC 没有在消（整条透传）\n\n");
        out.push_str(&format!(
            "- 客户端 {}：参考 = 它们各自选定的系统回环设备，而这路回环没打开或一个样本都没采到\
             （`reference_frames = 0`）。没有参考就没有可对齐/可抵消的信号，AEC **原样透传**，\
             这里不假装已经消了\n",
            no_reference
                .iter()
                .map(|id| format!("#{id}"))
                .collect::<Vec<_>>()
                .join(" / ")
        ));
        out.push_str(
            "- 两种真实情况：① 选的那台输出设备不存在/被禁用/被别的程序独占——报告顶上按客户端\
             写出的打开错误就是原因，换一台可用的设备即可；② 设备存在但一直没出声（静音、音量 0、\
             程序没往它放东西）——先让它真的放音，再看参考样本数是否增长\n",
        );
        out.push_str(
            "- 为什么参考必须是系统回环：它就是「电脑实际放出去的声音」，对端麦克风收回去的回声\
             只来自它；编码器输出、某个客户端的上行、本机麦克风都不是\n",
        );
    }

    out.push_str("\n## 消回效果（ERLE）\n\n");
    match (aec.erle_db, aec.erle_mean_db) {
        (Some(last), Some(mean)) => {
            out.push_str(&format!(
                "- 当前 {:.1} dB · 均值 {:.1} dB · 最小 {:.1} dB · 最大 {:.1} dB（{} 个样本）\n",
                last,
                mean,
                aec.erle_min_db.unwrap_or(mean),
                aec.erle_max_db.unwrap_or(mean),
                aec.erle_samples
            ));
            out.push_str(&format!(
                "- 波动：极差 {:.1} dB，{}（只描述收敛过程，不作判据）\n",
                aec.erle_max_db.unwrap_or(mean) - aec.erle_min_db.unwrap_or(mean),
                if aec.erle_max_db.unwrap_or(mean) - aec.erle_min_db.unwrap_or(mean) > 12.0 {
                    "只在部分时段收敛（参考断续或延迟不匹配）"
                } else {
                    "收敛过程平稳"
                }
            ));
        }
        _ => out.push_str("- 尚无 ERLE 样本：AEC 还没处理过任何一帧（见上一节「处理进度」）\n"),
    }
    if let Some(engine) = aec.engine.as_ref() {
        let (verdict, reason) = aec_acceptance(aec, engine);
        out.push_str("\n## 判读（按听感判定，不设 dB 门槛）\n\n");
        out.push_str(&format!("- **{verdict}** —— {reason}\n"));
        out.push_str(
            "- 为什么没有「达标线」：验收口径是你实际听到的结果（`docs/requirements-alignment.md` §6）。\
             不设 ERLE ≥ N dB 之类的门限，是因为①为了把数字做大会去堆算力，而听感并不会更好；\
             ②颤音、破音、断续、卡顿在 ERLE/延迟数字里看不出来，甚至会被「冲高数字」的操作制造出来。\
             下面的数字只用于定位问题\n",
        );
        if engine.erle_filter_db > 0.0 {
            out.push_str(&format!(
                "- 只算线性滤波器（不含残余抑制）：{:.1} dB；与上者之差就是残余抑制贡献的部分（专门对付非线性残留）\n",
                engine.erle_filter_db
            ));
        }
        if engine.headroom_db > 0.0 {
            out.push_str(&format!(
                "- 理论 ERLE 上限（近端噪声底法）：{:.1} dB · 已达 {:.0}%\n",
                engine.headroom_db,
                engine.headroom_achieved * 100.0
            ));
            out.push_str(
                "- 上限怎么来的：远端有活动那些帧的近端功率均值 ÷ 最近约 30 s 里最安静的 10%\
                 帧的功率均值（≈近端噪声底）。消到噪声底以下既听不出来、也无法再用「近端里\
                 还有回声」来度量，所以这个数就是当前链路条件能给的最大消回量。「已达」接近或\
                 超过 100% 时继续调算法不会有收益，要提升只能改采集条件（见「建议重测条件」）\n",
            );
            if engine.headroom_achieved > 1.05 {
                out.push_str(
                    "- 已达占比大于 100%：残余抑制能压到噪声底以下，但那是「压掉」不是「消掉」；\
                     也可能噪声底被安静帧的低谷低估，按「已到上限」理解即可\n",
                );
            }
        }
        if let Some(curve) = erle_curve_summary(&engine.erle_curve_db) {
            out.push_str(&format!(
                "- ERLE 曲线（每点 {:.0} ms，等距采样）：{curve} dB\n",
                engine.frame_ms
            ));
        }
    }

    out.push_str("\n## 参考信号质量\n\n");
    // 电平一律给「整段平均」：最后一帧可能正好落在静音间隙里，拿两帧相减得到的是
    // 「两个随机时刻的电平差」，不是回声路径的增益差（实测报告里 -15.6 dB 就是这么来的）。
    let reference_level = aec.reference_mean_level_db.or(aec.reference_level_db);
    let mic_level = aec.mic_mean_level_db.or(aec.mic_level_db);
    out.push_str(&format!(
        "- 参考电平（本机设备级，整段平均）：{} · 近端电平（客户端上行，进 AEC 前，整段平均）：{}\n",
        reference_level
            .map(|v| format!("{v:.1} dBFS"))
            .unwrap_or_else(|| "无样本".into()),
        mic_level
            .map(|v| format!("{v:.1} dBFS"))
            .unwrap_or_else(|| "无样本".into()),
    ));
    out.push_str(&format!(
        "- 参考静音占比：{:.0}%（接近 100% = 本机那台目的地一直在放静音，AEC 无参考可消）\n",
        aec.reference_silent_ratio * 100.0
    ));
    if let (Some(mic), Some(reference)) = (mic_level, reference_level) {
        out.push_str(&format!(
            "- 参考-近端电平差（整段平均）：{:+.1} dB（回声比人声弱太多时，消回后的残留更容易被听出来）\n",
            reference - mic
        ));
    }
    if let Some(engine) = aec.engine.as_ref() {
        out.push_str("\n## 非线性与双讲\n\n");
        out.push_str(&format!(
            "- 双讲占比：{:.0}%（本端说话时段；双讲时自适应照常更新，残余抑制放开以保住近端语音）\n",
            engine.double_talk_ratio * 100.0
        ));
        out.push_str(&format!(
            "- 远端参考削波样本占比：{:.3}%（>0 就是那台输出设备/增益造成的非线性失真，线性滤波消不掉，只能靠残余抑制压）\n",
            engine.far_clip_ratio * 100.0
        ));
        out.push_str(&format!(
            "- 参考-近端相干度：{:.2}（1 = 近端里几乎全是参考的回声，最适合自适应滤波器）\n",
            engine.coherence
        ));
    }
    let actions = echo_actions(aec, diag);
    if !actions.is_empty() {
        out.push_str("\n## 建议动作\n\n");
        for action in actions {
            out.push_str(&format!("- {action}\n"));
        }
    }

    out.push_str("\n## 建议重测条件\n\n");
    out.push_str(
        "> ERLE 的天花板由采集条件决定。上面「消回效果」里的数只有在下面这些条件下才代表\
         算法能力；不满足时先把条件补齐再复测，否则再怎么调算法都不会变好。\n\n",
    );
    out.push_str(
        "- **把那台输出设备的音量提到接近满幅**：回声电平越接近近端满幅，能消的动态范围越大。\
         实测素材（参考/近端都只有 −52 dBFS 量级）理论最大 ERLE 只有 ~18 dB，\
         这种情况下 15~16 dB 已经接近天花板\n",
    );
    out.push_str(
        "- **手机靠近电脑扬声器（该客户端声音落地的那台设备）**：外放增益高、直达声占比大，\
         混响与非线性失真都少；距离远时会先撞上噪声底\n",
    );
    out.push_str("- **关掉风扇/空调等背景噪声**：噪声底越低，可消回的空间越大\n");
    out.push_str(
        "- **手机不要静音、关闭「通话降噪/免提优化」**：这类处理会给回声加上时变非线性，\
         线性滤波器消不掉\n",
    );
    out.push_str(
        "- **每次复测 10 s 以上**，中途不要切换前台应用或改音量（设备链路一变，滤波器就得重新收敛）\n",
    );

    out.push_str("\n## 附：链路快照\n\n");
    out.push_str("> 回声诊断成立的前提是音频链路本身正常；下面几项用来排除「根本没收/没发」。\n\n");
    out.push_str(&format!(
        "- 本机采集（**与 AEC 无关**：参考取输出设备、近端取客户端上行，都不走本机麦克风）：\
         {:.1} 帧/秒（期望 {:.1}），实时比 {:.3}（= 采集样本数 ÷ 采集开启时长 {:.0} s，\
         不是 ÷ 会话时长 {:.0} s），设备丢弃 {} 样本{}\n",
        diag.capture.frames_per_sec,
        diag.capture.expected_frames_per_sec,
        diag.capture.realtime_ratio,
        diag.capture.enabled_secs,
        status.uptime_secs,
        diag.capture.device_dropped_samples,
        if diag.capture.frames == 0 {
            "；本机没在采集（服务端只做转发时就是这样，属正常）"
        } else {
            ""
        }
    ));
    // 「近端是不是真的在采」必须能从文字部分直接判读，不用去翻 JSON：
    // 设备名 + 打开次数 + 空读比例 + 采集路由的输入电平。
    let capture_devices: Vec<String> = status
        .routes
        .iter()
        .filter(|r| r.mode != "network-in")
        .map(|r| {
            format!(
                "`{}` → {:?}（电平 {:.1} dBFS，{}）",
                r.name,
                r.device.as_deref().unwrap_or("（未打开）"),
                r.level_db,
                r.device_state
            )
        })
        .collect();
    if !capture_devices.is_empty() {
        out.push_str(&format!(
            "- 采集设备：{}· 打开 {} 次 / 失败 {} 次，读调用 {} 次（空读 {} 次，{:.0}%）\n",
            capture_devices.join("、"),
            diag.capture.open_attempts,
            diag.capture.open_failures,
            diag.capture.read_calls,
            diag.capture.empty_reads,
            if diag.capture.read_calls > 0 {
                diag.capture.empty_reads as f64 * 100.0 / diag.capture.read_calls as f64
            } else {
                0.0
            }
        ));
    }
    out.push_str(&stats_line("AEC 等处理链耗时", &diag.capture.processing_ms));
    out.push_str(&format!(
        "- 传输：发 {:.1} 包/秒 · 收 {:.1} 包/秒，>500 ms 断流 {} 次\n",
        diag.send.packets_per_sec, diag.receive.packets_per_sec, diag.receive.gaps_gt_500ms
    ));
    out.push_str(&format!(
        "- 播放：{:.1} 帧/秒，缓冲 {:.0} ms，欠载 {} 次；抖动缓冲 {} ms（目标 {:.0} ms），PLC 占比 {:.1}%\n",
        diag.playback.frames_per_sec,
        diag.playback.ring_depth_ms,
        diag.playback.underruns,
        diag.decode.jitter_depth_ms,
        diag.decode.jitter_target_ms,
        diag.decode.conceal_ratio * 100.0
    ));
    let play_expected = diag.capture.expected_frames_per_sec.max(1.0);
    if diag.playback.frames_per_sec > play_expected * 1.2 {
        out.push_str(&format!(
            "> 播放写出 {:.1} 帧/秒，是 {:.0} 帧/秒的 {:.1} 倍（缓冲深度 {:.0} ms）：目的地被写入了\
             超过 1 倍实时的样本，听感是「断断续续、像颤音、延迟约 2 s」。混音器必须按真实时间\
             发放输出配额，多路上游只能逐样本求和，不能「谁够一帧就给谁写一帧」。\n",
            diag.playback.frames_per_sec,
            play_expected,
            diag.playback.frames_per_sec / play_expected,
            diag.playback.ring_depth_ms
        ));
    }
    out.push_str(&stats_line("会话 tick 耗时", &diag.loop_stats.tick_ms));

    out.push_str("\n## 路由\n\n");
    for route in &status.routes {
        out.push_str(&format!(
            "- `{}`（{}）{} 帧 / {} 样本，电平 {:.1} dBFS，设备 {:?}（{}），热插拔 {}\n",
            route.name,
            route.mode,
            route.frames,
            route.samples,
            route.level_db,
            route.device,
            route.device_state,
            route.hotplug_events
        ));
        for lane in &route.lanes {
            out.push_str(&format!(
                "  - 混音道 `{}`：{} 帧 / 期望 {} 帧{}，丢弃 {} 样本\n",
                lane.label,
                lane.frames,
                lane.expected_frames,
                if lane.expected_frames > 0 && lane.frames > lane.expected_frames * 3 / 2 {
                    "（喂快了：同一目的地被多路叠加）"
                } else {
                    ""
                },
                lane.dropped_samples
            ));
        }
    }
    if let Some(net) = status.network.as_ref() {
        out.push_str(&format!(
            "\n## 网络\n\n- 本端 {}（role {}），对端 {}，已连接 {}，客户端 {}\n- 收 {} 帧，发 {} 字节 / 收 {} 字节\n",
            net.local_addr,
            net.role,
            net.peer_addr,
            net.connected,
            net.clients.len(),
            net.rx_frames,
            net.tx_bytes,
            net.rx_bytes
        ));
        for client in &net.clients {
            out.push_str(&format!(
                "  - 客户端 #{} {} 名={:?} 采集中={} 电平 {:.1} dBFS {} 帧（序号跳变 {} 次 / 跳过 {} 帧，重复 {}，回退 {}）\n",
                client.id,
                client.addr,
                client.name,
                client.capturing,
                client.level_db,
                client.rx_frames,
                client.seq_jumps,
                client.seq_jump_frames,
                client.seq_duplicates,
                client.seq_backwards
            ));
        }
    }
    if let Some(link) = status.link_test.as_ref() {
        if let Some(summary) = link.summary.as_ref() {
            out.push_str(&format!(
                "\n## 通讯数据测试\n\n- 文件 {}\n- 收到 {}/{}，丢 {}，损坏 {}，重复 {}，乱序 {}\n- 相对延迟 {:.2}/{:.2}/{:.2} ms（min/mean/max），抖动 {:.2} ms，时钟偏差 {:.1} ppm\n",
                summary.path,
                summary.unique,
                summary.declared_total,
                summary.lost,
                summary.corrupt,
                summary.duplicates,
                summary.reordered,
                summary.delay_ms_min,
                summary.delay_ms_mean,
                summary.delay_ms_max,
                summary.jitter_ms,
                summary.clock_skew_ppm
            ));
        }
    }

    if !audio.is_empty() {
        out.push_str(audio);
    }
    out.push_str("\n## 原始状态（JSON）\n\n```json\n");
    match serde_json::to_string_pretty(status) {
        Ok(json) => out.push_str(&json),
        Err(e) => out.push_str(&format!("{{\"error\":\"{e}\"}}")),
    }
    out.push_str("\n```\n");
    out
}

/// 一份已落盘的原始采样（诊断报告里引用文件名与格式）。
#[derive(Debug, Clone)]
pub struct AecAudioDump {
    pub client: ClientId,
    pub reference: PathBuf,
    pub mic: PathBuf,
    pub sample_rate: u32,
    pub seconds: f64,
    pub bytes: u64,
    /// 两条信号的样本数与「被环形缓冲覆盖掉的更早样本数」。
    pub reference_samples: usize,
    pub mic_samples: usize,
    pub dropped_reference_samples: u64,
    pub dropped_mic_samples: u64,
}

/// 原始采样小节：来源、格式、截断说明。
///
/// 三条硬约束（用户要求）：**原始采样率**、**不做增益/重采样**、**不静默截断**。
fn aec_audio_section(dumps: &[AecAudioDump], failed: usize) -> String {
    if dumps.is_empty() && failed == 0 {
        return String::new();
    }
    let mut out = String::from(
        "\n## 原始采样（可离线复现）\n\n\
         每个启用 AEC 的客户端各存两份**原始采样率**的 PCM（16 bit · 单声道 · WAV），\n\
         **不重采样、不做增益**（只做 f32 → 16 bit 量化），波形与音量与链路里的真实样本一致：\n\n\
         - **参考**（`-ref.wav`）= 该客户端选定的**系统回环**采样（电脑实际放出来的声音）；\n\
         - **近端**（`-mic.wav`）= 该客户端上传并解码后的音频（**进 AEC 之前**）。\n\n\
         两份都**不是**本机麦克风：服务端电脑通常没有麦克风，AEC 也完全不需要它。\n\n",
    );
    let mut total_kb = 0.0f64;
    for dump in dumps {
        total_kb += dump.bytes as f64 / 1024.0;
        out.push_str(&format!(
            "- 客户端 #{}：参考 `{}` · 近端 `{}`\n  格式：{} Hz · 16 bit · 单声道 PCM（WAV）· \
             参考 {} 样本 / 近端 {} 样本（{:.3} s）· 合计 {:.0} KB\n",
            dump.client,
            dump.reference
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default(),
            dump.mic
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default(),
            dump.sample_rate,
            dump.reference_samples,
            dump.mic_samples,
            dump.seconds,
            dump.bytes as f64 / 1024.0
        ));
        out.push_str(&format!(
            "  截断说明：每条信号只保留**最近 {:.0} s**（环形缓冲上限 {:.0} s），{}；\
             不按文件体积另做截断\n",
            micweave_aec::PCM_SECONDS,
            micweave_aec::PCM_SECONDS,
            truncation_note(dump)
        ));
        let diff = dump.reference_samples as i64 - dump.mic_samples as i64;
        let frame = (dump.sample_rate as i64 * micweave_core::FRAME_MS as i64) / 1000;
        if diff.abs() > frame {
            out.push_str(&format!(
                "  对齐提示：参考比近端多 {:.0} ms 样本，说明其中一路在此期间没有逐帧成对写入；\
                 导出时按各自**尾部**（都以「现在」结束）对齐，做互相关时请留出这个不确定度\n",
                diff.abs() as f64 * 1000.0 / dump.sample_rate as f64
            ));
        }
    }
    out.push_str(&format!(
        "- 本次合计落盘 {} 个客户端 / {} 个文件 / {:.0} KB：**不设总量上限，不会静默跳过**\n",
        dumps.len(),
        dumps.len() * 2,
        total_kb
    ));
    if failed > 0 {
        out.push_str(&format!(
            "- 有 {failed} 个客户端的 WAV 写盘失败（磁盘只读/空间不足等），文件已清理，详情见日志\n"
        ));
    }
    out
}

/// 一句话说明这份 WAV 里缺了哪一段（环形缓冲覆盖），或者「没有截断」。
fn truncation_note(dump: &AecAudioDump) -> String {
    let rate = dump.sample_rate.max(1) as f64;
    let ref_missing = dump.dropped_reference_samples as f64 / rate;
    let mic_missing = dump.dropped_mic_samples as f64 / rate;
    match (ref_missing > 0.01, mic_missing > 0.01) {
        (false, false) => "两条信号都没有被覆盖（本次采集不足 10 s）".to_string(),
        (true, false) => format!("参考更早的 {ref_missing:.1} s 已被覆盖（不在文件里）"),
        (false, true) => format!("近端更早的 {mic_missing:.1} s 已被覆盖（不在文件里）"),
        (true, true) => format!(
            "参考更早的 {ref_missing:.1} s、近端更早的 {mic_missing:.1} s 已被覆盖（不在文件里）"
        ),
    }
}

/// 把当前状态导出成一份完整的 Markdown 诊断报告（含原始 JSON），返回文件路径。
pub fn export_diagnostics(status: &StatusFile) -> Result<PathBuf> {
    export_diagnostics_to(status, &link_test_dir())
}

/// 导出诊断报告，并把每个客户端 AEC 的参考/近端原始 PCM 写成 WAV 一起落盘。
///
/// 写的是**原始采样率**的 16 bit 单声道 WAV（不重采样、不调增益），每条信号保留最近
/// [`micweave_aec::PCM_SECONDS`] 秒；**不设总量上限**，也不静默截断——被环形缓冲覆盖掉的
/// 时间跨度会写进报告。
pub fn export_diagnostics_with_audio(
    status: &StatusFile,
    taps: &BTreeMap<ClientId, Arc<micweave_aec::AecPcmTap>>,
) -> Result<PathBuf> {
    export_diagnostics_with_audio_to(status, taps, &link_test_dir())
}

/// 同 [`export_diagnostics_with_audio`]，但显式指定输出目录（测试用）。
pub fn export_diagnostics_with_audio_to(
    status: &StatusFile,
    taps: &BTreeMap<ClientId, Arc<micweave_aec::AecPcmTap>>,
    dir: &std::path::Path,
) -> Result<PathBuf> {
    let dir = dir.to_path_buf();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::warn!(dir = %dir.display(), error = %e, "cannot create diagnostics directory");
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut dumps: Vec<AecAudioDump> = Vec::new();
    let mut failed = 0usize;
    for (client, tap) in taps {
        let snapshot = tap.snapshot();
        if snapshot.is_empty() {
            continue;
        }
        let reference = dir.join(format!("micweave-aec-{stamp}-c{client}-ref.wav"));
        let mic = dir.join(format!("micweave-aec-{stamp}-c{client}-mic.wav"));
        let mut bytes = 0u64;
        let mut write_failed = false;
        for (path, samples) in [(&reference, &snapshot.reference), (&mic, &snapshot.mic)] {
            match micweave_aec::write_wav_i16(path, snapshot.sample_rate, samples) {
                Ok(written) => bytes += written,
                Err(e) => {
                    write_failed = true;
                    tracing::warn!(path = %path.display(), error = %e, "cannot write aec pcm dump");
                    break;
                }
            }
        }
        if write_failed {
            let _ = std::fs::remove_file(&reference);
            let _ = std::fs::remove_file(&mic);
            failed += 1;
            continue;
        }
        dumps.push(AecAudioDump {
            client: *client,
            reference,
            mic,
            sample_rate: snapshot.sample_rate,
            seconds: snapshot.seconds,
            bytes,
            reference_samples: snapshot.reference.len(),
            mic_samples: snapshot.mic.len(),
            dropped_reference_samples: snapshot.dropped_reference_samples,
            dropped_mic_samples: snapshot.dropped_mic_samples,
        });
    }
    let audio = aec_audio_section(&dumps, failed);
    let path = dir.join(format!("micweave-pipeline-{stamp}.md"));
    std::fs::write(&path, diagnostics_markdown_with_audio(status, &audio))
        .map_err(|e| Error::Device(format!("写诊断报告失败 {}: {e}", path.display())))?;
    tracing::info!(
        path = %path.display(),
        wav = dumps.len(),
        "pipeline diagnostics report written"
    );
    Ok(path)
}

/// 同 [`export_diagnostics`]，但显式指定输出目录（测试与自定义归档位置）。
pub fn export_diagnostics_to(status: &StatusFile, dir: &std::path::Path) -> Result<PathBuf> {
    if let Err(e) = std::fs::create_dir_all(dir) {
        tracing::warn!(dir = %dir.display(), error = %e, "cannot create diagnostics directory");
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let path = dir.join(format!("micweave-pipeline-{stamp}.md"));
    std::fs::write(&path, diagnostics_markdown(status))
        .map_err(|e| Error::Device(format!("写诊断报告失败 {}: {e}", path.display())))?;
    tracing::info!(path = %path.display(), "pipeline diagnostics report written");
    Ok(path)
}

/// 通讯数据测试文件里记录的「接收端信息」：平台、版本、网络与会话配置、设备列表。
fn link_test_receiver_meta(cfg: &Config, bridge: Option<&NetworkBridge>) -> serde_json::Value {
    let input_devices: Vec<String> = list_input_devices()
        .map(|devices| devices.into_iter().map(|d| d.name).collect())
        .unwrap_or_default();
    let output_devices: Vec<String> = list_output_devices()
        .map(|devices| devices.into_iter().map(|d| d.name).collect())
        .unwrap_or_default();
    serde_json::json!({
        "app": "micweave",
        "app_version": env!("CARGO_PKG_VERSION"),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "pid": std::process::id(),
        "role": bridge.map(|b| b.role).unwrap_or("local"),
        "local_addr": bridge.map(|b| b.local_addr.to_string()),
        "peer_addr": bridge.map(|b| b.peer_display()),
        "session": {
            "name": cfg.session.name,
            "sample_rate": cfg.session.sample_rate,
            "channels": cfg.session.channels,
            "frame_ms": cfg.session.frame_ms,
        },
        "transport": {
            "bind": cfg.transport.bind,
            "bitrate_bps": cfg.transport.bitrate_bps,
            "fec": cfg.transport.fec,
            "jitter_target_ms": cfg.transport.jitter_target_ms,
            "keepalive_ms": cfg.transport.keepalive_ms,
            "shared_key": cfg.transport.shared_key.is_some(),
        },
        "routes": cfg.routes.iter().map(|r| serde_json::json!({
            "name": r.name,
            "source": format!("{:?}", r.source),
            "sink": format!("{:?}", r.sink),
        })).collect::<Vec<_>>(),
        "input_devices": input_devices,
        "output_devices": output_devices,
    })
}

/// 根据工作线程给出的设备列表判断是否需要重建某一侧（设备掉线 / 默认设备变了）。
fn probe_devices(
    graph: &mut Graph,
    cfg: &Config,
    synthetic: bool,
    lists: &DeviceLists,
    diag: &mut PipelineProbe,
) {
    if synthetic {
        return;
    }
    // 移动端没有「换设备」入口，枚举本身又要打开临时 AAudio 流来查询，直接跳过。
    if cfg!(target_os = "android") {
        return;
    }
    if lists.inputs.is_empty() && lists.outputs.is_empty() {
        return;
    }
    let started = Instant::now();
    let format = AudioFormat::new(cfg.session.sample_rate, cfg.session.channels);
    for src in &mut graph.sources {
        // 采集关闭的源没有打开设备，不参与探活，也不会被“降级”。
        if !src.is_open() {
            continue;
        }
        if src.last_device_probe.elapsed() < DEVICE_PROBE_INTERVAL {
            continue;
        }
        src.last_device_probe = Instant::now();
        let Some(recorded) = src.device.clone() else {
            continue;
        };
        if !device_binding_changed(&recorded, src.is_default, &lists.inputs) {
            continue;
        }
        match build_source(&src.ep, format, false, &src.name) {
            Ok(opened) => {
                if src.state == DeviceState::Degraded {
                    tracing::info!(route = %src.name, device = ?opened.device, "capture device reattached");
                }
                src.source = Some(opened.source);
                src.device = opened.device;
                src.is_default = opened.is_default;
                src.state = DeviceState::Ok;
                src.hotplug_events += 1;
            }
            Err(e) => {
                if src.state == DeviceState::Ok {
                    src.state = DeviceState::Degraded;
                    src.hotplug_events += 1;
                    src.source = Some(paced(Box::new(SilenceSource::new(format))));
                    tracing::warn!(route = %src.name, device = %recorded, error = %e, "capture device lost; route degraded to silence");
                }
            }
        }
    }
    for sink in &mut graph.sinks {
        if sink.last_device_probe.elapsed() < DEVICE_PROBE_INTERVAL {
            continue;
        }
        sink.last_device_probe = Instant::now();
        let Some(recorded) = sink.device.clone() else {
            continue;
        };
        if !device_binding_changed(&recorded, sink.is_default, &lists.outputs) {
            continue;
        }
        match build_sink(&sink.ep, format, false, &sink.name) {
            Ok(opened) => {
                if sink.state == DeviceState::Degraded {
                    tracing::info!(route = %sink.name, device = ?opened.device, "playback device reattached");
                }
                sink.sink = opened.sink;
                sink.device = opened.device;
                sink.is_default = opened.is_default;
                sink.state = DeviceState::Ok;
                sink.hotplug_events += 1;
            }
            Err(e) => {
                if sink.state == DeviceState::Ok {
                    sink.state = DeviceState::Degraded;
                    sink.hotplug_events += 1;
                    sink.sink = Box::new(NullSink::new(format));
                    tracing::warn!(route = %sink.name, device = %recorded, error = %e, "playback device lost; route degraded to null sink");
                }
            }
        }
    }
    // 参考采流：选「系统默认」的必须跟随默认播放设备的切换；选了具体设备的，设备消失就重开
    // （打不开时状态里 reference_device 会变成 null，报告直接写「无参考，未处理」）。
    for reference in graph.refs.values_mut() {
        if reference.last_device_probe.elapsed() < DEVICE_PROBE_INTERVAL {
            continue;
        }
        reference.last_device_probe = Instant::now();
        let Some(resolved) = reference.resolved.clone() else {
            continue;
        };
        let changed = match reference.device.as_deref() {
            None => lists
                .outputs
                .iter()
                .find(|(_, is_default)| *is_default)
                .map(|(name, _)| name != &resolved)
                .unwrap_or(false),
            Some(_) => !lists.outputs.iter().any(|(name, _)| name == &resolved),
        };
        if changed {
            tracing::info!(
                requested = ?reference.device,
                device = %resolved,
                "AEC reference device changed; reopening loopback"
            );
            reference.rebind_now();
        }
    }
    diag.device_probe(started.elapsed());
}

/// 汇总按客户端 AEC 的运行状态。
///
/// 语义（0.4.0）：AEC「每个客户端一条」，参考 = **该客户端选定的系统回环**（电脑实际放出来
/// 的声音），近端 = 该客户端上传并解码后的音频。状态里 `aec.clients` 给出每个客户端自己的
/// 延迟/置信度/ERLE 以及**参考到底有没有接上**（`reference_frames` / `reference_device` /
/// `reference_selected` / `realigning`）；会话级字段保留给「AEC 自检」面板与诊断报告，
/// 取第一个启用 AEC 的客户端做主视图，`hops` 则是所有客户端实例之和。
fn build_aec_status(cfg: &Config, graph: &Graph) -> AecStatus {
    let mut clients: Vec<ClientAecStatus> = graph
        .aec
        .iter()
        .map(|(id, node)| {
            let mut st = node.status(*id);
            // 参考采流只有会话图知道（哪台设备、采到多少样本、有没有重开过）。
            if let Some(reference) = graph.refs.get(id) {
                st.reference_frames = reference.total;
                st.reference_device = reference.resolved.clone();
                st.reference_error = reference.last_error.clone();
            }
            st
        })
        .collect();
    clients.sort_by_key(|c| c.id);
    let primary = graph.aec.values().find(|node| node.settings.enabled);
    let stats = primary.and_then(|node| node.telemetry.erle_stats());
    AecStatus {
        enabled: primary.is_some(),
        bypassed: cfg.aec.bypass,
        backend: match (primary, cfg.aec.enabled) {
            (Some(node), _) => node.backend.clone(),
            (None, true) => "per-client (waiting for a client)".into(),
            (None, false) => "disabled".into(),
        },
        algorithmic_latency_ms: primary.map(|n| n.algorithmic_latency_ms).unwrap_or(0.0),
        delay_ms: primary
            .and_then(|n| n.settings.delay_ms)
            .unwrap_or(cfg.aec.delay_ms),
        engine: primary.and_then(|n| n.telemetry.diagnostics()),
        // ERLE 钳到 120 dB：数值上「几乎完全抵消」时（浮点残差趋零）会算出几百 dB，
        // 直接写进报告像 bug。120 dB 已经远超任何实际可用范围。
        erle_db: stats.map(|s| s.last_db.min(120.0)),
        erle_min_db: stats.map(|s| s.min_db),
        erle_max_db: stats.map(|s| s.max_db.min(120.0)),
        erle_mean_db: stats.map(|s| s.mean_db.min(120.0)),
        erle_samples: stats.map(|s| s.samples).unwrap_or(0),
        reference_level_db: primary.and_then(|n| n.telemetry.reference_level_db()),
        reference_mean_level_db: primary.and_then(|n| n.telemetry.reference_mean_level_db()),
        reference_silent_ratio: primary
            .map(|n| n.telemetry.reference_silent_ratio())
            .unwrap_or(0.0),
        mic_level_db: primary.and_then(|n| n.telemetry.mic_level_db()),
        mic_mean_level_db: primary.and_then(|n| n.telemetry.mic_mean_level_db()),
        reference_seen: graph
            .aec
            .values()
            .any(|n| n.settings.enabled && n.telemetry.reference_seen()),
        processing: graph
            .aec
            .values()
            .any(|n| n.settings.enabled && n.telemetry.processing()),
        hops: graph.aec.values().map(|n| n.telemetry.hops()).sum(),
        output: primary.map(|n| n.stage.output_stats()).unwrap_or_default(),
        clients,
    }
}

#[allow(clippy::too_many_arguments)]
fn make_status(
    cfg: &Config,
    graph: &Graph,
    routing: &Routing,
    bridge: Option<&NetworkBridge>,
    rates: &mut RateSampler,
    tracker: &LatencyTracker,
    elapsed: Duration,
    started_at_unix: u64,
    running: bool,
    totals: (f64, f64),
    aec: &AecStatus,
    link_test: Option<LinkTestStatus>,
    pipeline: PipelineDiagnostics,
) -> (StatusFile, SessionReport) {
    let snapshots = bridge.map(|b| b.clients()).unwrap_or_default();
    let per_client = rates.sample_clients(&snapshots);
    let tx_streams = rates.sample_streams(graph);

    let mut routes = Vec::with_capacity(graph.routes.len());
    for view in &graph.routes {
        let mut report = RouteReport {
            name: view.name.clone(),
            mode: view.mode.as_str().to_string(),
            frames: 0,
            samples: 0,
            underruns: 0,
            concealed_frames: 0,
            device: None,
            device_state: DeviceState::Ok.as_str().to_string(),
            hotplug_events: 0,
            level_db: -100.0,
            lanes: Vec::new(),
        };
        if let Some(idx) = view.source {
            if let Some(src) = graph.sources.get(idx) {
                report.frames = src.frames;
                report.samples = src.samples;
                report.underruns = src.underruns;
                report.device = src.device.clone();
                report.level_db = src.level_db;
                report.hotplug_events = src.hotplug_events;
                if src.state == DeviceState::Degraded {
                    report.device_state = DeviceState::Degraded.as_str().into();
                }
            }
        }
        if let Some(idx) = view.sink {
            if let Some(sink) = graph.sinks.get(idx) {
                if view.source.is_none() {
                    report.frames = sink.frames;
                    report.samples = sink.samples;
                    report.level_db = sink.level_db;
                }
                if report.device.is_none() {
                    report.device = sink.device.clone();
                }
                // 这道目的地上的每一路上游：谁在写、写了多少帧、期望多少帧、丢了多少样本。
                report.lanes = sink.mix.lane_report(micweave_core::FRAME_MS as f64);
                report.hotplug_events = report.hotplug_events.max(sink.hotplug_events);
                if sink.state == DeviceState::Degraded {
                    report.device_state = DeviceState::Degraded.as_str().into();
                }
            }
        }
        if view.aggregates_remotes {
            // 网络源路由：汇总所有客户端的解码流。
            let mut frames = 0;
            let mut samples = 0;
            let mut concealed = 0;
            let mut level = -100.0f32;
            for rx in graph.remotes.values() {
                frames += rx.frames;
                samples += rx.samples;
                concealed += rx.concealed();
                level = level.max(rx.level_db);
            }
            if frames > 0 {
                report.frames = frames;
                report.samples = samples;
                report.concealed_frames = concealed;
                report.level_db = level;
            }
        }
        routes.push(report);
    }

    // 按客户端临时打开的设备（`sink:<kind>|<device>`）也出现在报告里，
    // 这样「客户 X 的声音到底进了哪个设备」可以核对帧数与电平。
    let referenced: BTreeSet<usize> = graph.routes.iter().filter_map(|v| v.sink).collect();
    for (idx, sink) in graph.sinks.iter().enumerate() {
        if referenced.contains(&idx) {
            continue;
        }
        routes.push(RouteReport {
            name: sink.name.clone(),
            mode: RouteMode::Local.as_str().to_string(),
            frames: sink.frames,
            samples: sink.samples,
            underruns: 0,
            concealed_frames: 0,
            device: sink.device.clone(),
            device_state: sink.state.as_str().to_string(),
            hotplug_events: sink.hotplug_events,
            level_db: sink.level_db,
            lanes: sink.mix.lane_report(micweave_core::FRAME_MS as f64),
        });
    }

    let network = bridge.map(|b| {
        let mut clients = Vec::with_capacity(snapshots.len());
        let mut peer_active = false;
        let mut last_packet: Option<f64> = None;
        let mut total_rx_frames = 0u64;
        for snap in &snapshots {
            let (mut frames, mut level, mut processed) = (0u64, -100.0f32, -100.0f32);
            for ((peer, _), rx) in &graph.remotes {
                if *peer == snap.id {
                    frames += rx.rx_frames;
                    level = level.max(rx.level_db);
                    processed = processed.max(rx.processed_level_db);
                }
            }
            // 采集判据只看网络线程记下的「最后一包音频多久之前」，与解码流是否重建无关，
            // 这样状态横幅不会在「对端正在采集 / 已连接」之间来回闪。
            let age = snap.audio_age_ms;
            let capturing = age.map(|ms| ms < 1_500.0).unwrap_or(false);
            peer_active |= capturing;
            if frames > 0 {
                total_rx_frames += frames;
                if let Some(ms) = age {
                    last_packet = Some(match last_packet {
                        Some(prev) => f64::min(prev, ms),
                        None => ms,
                    });
                }
            }
            let (rx_kbps, tx_kbps) = per_client.get(&snap.id).copied().unwrap_or((0.0, 0.0));
            clients.push(ClientStatus {
                id: snap.id,
                addr: snap.addr.clone(),
                name: snap.name.clone(),
                capturing,
                level_db: level,
                processed_level_db: processed,
                volume: graph.volumes.get(&snap.id).copied().unwrap_or(1.0),
                rx_frames: frames,
                rx_kbps,
                tx_kbps,
                rx_bytes: snap.rx_bytes,
                tx_bytes: snap.tx_bytes,
                destination: routing.labels.get(&snap.id).cloned(),
                seq_jumps: snap.seq_jumps,
                seq_jump_frames: snap.seq_jump_frames,
                seq_duplicates: snap.seq_duplicates,
                seq_backwards: snap.seq_backwards,
            });
        }
        NetworkStatus {
            local_addr: b.local_addr.to_string(),
            peer_addr: b.peer_display(),
            role: b.role.to_string(),
            connected: b.peer_connected(),
            dropped_outbound: b.dropped_outbound.load(Ordering::Relaxed),
            rx_frames: total_rx_frames,
            last_packet_ms: last_packet,
            peer_active,
            tx_bytes: b.counters.tx_bytes(),
            rx_bytes: b.counters.rx_bytes(),
            tx_kbps: totals.0,
            rx_kbps: totals.1,
            clients,
            tx_streams,
        }
    });

    let status = StatusFile {
        pid: std::process::id(),
        name: cfg.session.name.clone(),
        running,
        started_at_unix,
        uptime_secs: elapsed.as_secs_f64(),
        session_format: AudioFormat::new(cfg.session.sample_rate, cfg.session.channels),
        routes: routes.clone(),
        tick_latency: tracker.stats(),
        network: network.clone(),
        aec: aec.clone(),
        forwards: routing.edges.clone(),
        link_test,
        pipeline: Some(pipeline.clone()),
    };
    let report = SessionReport {
        name: cfg.session.name.clone(),
        duration_secs: elapsed.as_secs_f64(),
        routes,
        tick_latency: tracker.stats(),
        network,
        aec: aec.clone(),
        pipeline,
    };
    (status, report)
}

/// 状态文件的落盘线程。
///
/// 会话线程每秒产出一份 [`StatusFile`]：内存里的副本（界面直接读）同步更新，文件写盘交给
/// 这个线程。这样即使文件系统卡住几百毫秒，音频管线也不受影响——旧实现直接在会话线程里
/// `fs::write`，在 Android 上足以把采集打断成「一秒只出一小段」。
struct StatusWriter {
    tx: Option<std::sync::mpsc::SyncSender<StatusFile>>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl StatusWriter {
    fn new(path: PathBuf) -> Self {
        // 只留两个槽位：写盘跟不上时宁可丢掉一帧状态，也不要排队拖慢会话。
        let (tx, rx) = std::sync::mpsc::sync_channel::<StatusFile>(2);
        let join = std::thread::Builder::new()
            .name("micweave-status".into())
            .spawn(move || {
                for status in rx {
                    write_status_file(&path, &status);
                }
            })
            .ok();
        Self { tx: Some(tx), join }
    }

    fn try_publish(&self, status: &StatusFile) {
        if let Some(tx) = &self.tx {
            // 队列满说明上一份还没写完：这一份只更新内存副本即可。
            let _ = tx.try_send(status.clone());
        }
    }

    fn publish_blocking(&self, status: StatusFile) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(status);
        }
    }
}

impl Drop for StatusWriter {
    fn drop(&mut self) {
        // 先关掉发送端让写线程退出，再等它把最后一份写完，避免退出时丢状态文件。
        self.tx.take();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn write_status_file(path: &PathBuf, status: &StatusFile) {
    if let Ok(json) = serde_json::to_string_pretty(status) {
        if let Err(e) = std::fs::write(path, json) {
            tracing::debug!(error = %e, path = %path.display(), "status file write failed");
        }
    }
}

/// 更新内存副本并请写线程落盘（不阻塞音频线程）。
fn publish_status(
    _path: &PathBuf,
    sink: Option<&Arc<Mutex<StatusFile>>>,
    writer: &StatusWriter,
    status: &StatusFile,
    to_file: bool,
) {
    if let Some(sink) = sink {
        if let Ok(mut guard) = sink.lock() {
            *guard = status.clone();
        }
    }
    if to_file {
        writer.try_publish(status);
    }
}

/// 会话收尾用：必须确保最后一份状态真的写到磁盘上。
fn publish_status_blocking(
    _path: &PathBuf,
    sink: Option<&Arc<Mutex<StatusFile>>>,
    writer: &StatusWriter,
    status: &StatusFile,
) {
    if let Some(sink) = sink {
        if let Ok(mut guard) = sink.lock() {
            *guard = status.clone();
        }
    }
    writer.publish_blocking(status.clone());
}

/// A session running on its own thread, controlled by an embedder (FFI, GUI, tests).
pub struct SessionHandle {
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<StatusFile>>,
    tap: Arc<Mutex<crate::calibrate::InboundTap>>,
    capture: Arc<AtomicBool>,
    control: Arc<SessionControl>,
    /// First fatal error from the session thread (e.g. handshake timeout). Needed because a
    /// failed session otherwise just stops updating its status, with no visible reason.
    error: Arc<Mutex<Option<String>>>,
    join: Option<std::thread::JoinHandle<Result<SessionReport>>>,
}

impl SessionHandle {
    /// Start a session on a background thread.
    pub fn spawn(mut opts: SessionOptions) -> Result<Self> {
        let stop = opts.stop.clone();
        let tap = opts.inbound_tap.clone().unwrap_or_else(|| {
            Arc::new(Mutex::new(crate::calibrate::InboundTap::new(
                opts.config.session.sample_rate,
            )))
        });
        opts.inbound_tap = Some(tap.clone());
        let control = opts
            .control
            .clone()
            .unwrap_or_else(|| Arc::new(SessionControl::new(opts.capture.clone())));
        opts.control = Some(control.clone());
        let status = Arc::new(Mutex::new(StatusFile {
            pid: std::process::id(),
            name: opts.config.session.name.clone(),
            running: true,
            started_at_unix: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            uptime_secs: 0.0,
            session_format: AudioFormat::new(
                opts.config.session.sample_rate,
                opts.config.session.channels,
            ),
            routes: Vec::new(),
            tick_latency: LatencyStats {
                count: 0,
                min_ms: 0.0,
                p50_ms: 0.0,
                p95_ms: 0.0,
                p99_ms: 0.0,
                max_ms: 0.0,
                mean_ms: 0.0,
            },
            network: None,
            aec: AecStatus {
                enabled: opts.config.aec.enabled,
                bypassed: opts.config.aec.bypass,
                backend: "starting".into(),
                algorithmic_latency_ms: 0.0,
                delay_ms: opts.config.aec.delay_ms,
                ..AecStatus::default()
            },
            forwards: Vec::new(),
            link_test: None,
            pipeline: Some(empty_diagnostics(opts.config.session.frame_ms)),
        }));
        opts.status_sink = Some(status.clone());
        let capture = opts.capture.clone();
        let error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let error_slot = error.clone();
        let join = std::thread::Builder::new()
            .name("micweave-session".into())
            .spawn(move || {
                let result = run_session(opts);
                if let Err(e) = &result {
                    if let Ok(mut slot) = error_slot.lock() {
                        *slot = Some(e.to_string());
                    }
                }
                result
            })
            .map_err(|e| Error::Device(format!("spawn session thread: {e}")))?;
        Ok(Self {
            stop,
            status,
            tap,
            capture,
            control,
            error,
            join: Some(join),
        })
    }

    /// Fatal error that ended the session thread (handshake timeout, device failure, …).
    pub fn last_error(&self) -> Option<String> {
        self.error.lock().ok().and_then(|e| e.clone())
    }

    /// Start/stop transmitting the local audio ("开始采集" toggle).
    pub fn set_capture(&self, enabled: bool) {
        self.capture.store(enabled, Ordering::Relaxed);
    }

    /// Whether outbound capture is currently enabled.
    pub fn capture_enabled(&self) -> bool {
        self.capture.load(Ordering::Relaxed)
    }

    /// 运行时增删一条转发边。`from` / `to` 见 [`ForwardEdge`]。
    pub fn set_forward(&self, from: &str, to: &str, enabled: bool) {
        self.control.set_forward(from, to, enabled);
    }

    /// 当前转发边（含用户显式关闭的）。
    pub fn forwards(&self) -> Vec<ForwardEdge> {
        self.status
            .lock()
            .ok()
            .map(|s| s.forwards.clone())
            .filter(|f| !f.is_empty())
            .unwrap_or_else(|| self.control.forwards())
    }

    /// 当前已连接客户端（服务端返回全部，客户端返回服务端一条）。
    pub fn clients(&self) -> Vec<ClientStatus> {
        self.status
            .lock()
            .ok()
            .and_then(|s| s.network.clone())
            .map(|n| n.clients)
            .unwrap_or_default()
    }

    /// 启动一次通讯数据测试：本端按节奏发包，对端收到后把逐包记录写进运行目录下的文件。
    pub fn start_link_test(&self, opts: crate::linktest::LinkTestOptions) {
        self.control.start_link_test(opts);
    }

    /// 通讯数据测试的当前状态（文件路径、进度、最近一次汇总）。
    pub fn link_test_status(&self) -> Option<LinkTestStatus> {
        self.status.lock().ok().and_then(|s| s.link_test.clone())
    }

    /// 一键导出管线诊断报告（Markdown，末尾附完整 JSON + 每个客户端 AEC 的原始 PCM），
    /// 返回报告路径。
    pub fn export_diagnostics(&self) -> Result<PathBuf> {
        let status = self
            .status()
            .ok_or_else(|| Error::Device("会话状态不可用，无法导出诊断报告".into()))?;
        export_diagnostics_with_audio(&status, &self.control.aec_taps())
    }

    /// Echo-delay calibration over the live call: play the probe locally, detect it in the audio
    /// the peer keeps sending back. Requires the peer to be capturing.
    pub fn calibrate_via_peer(
        &self,
        opts: &crate::calibrate::CalibrationOptions,
    ) -> Result<crate::calibrate::CalibrationReport> {
        self.calibrate_with_peer(None, opts)
    }

    /// 同 [`Self::calibrate_via_peer`]，但只采信 `client` 回传的音频（`None` = 所有对端）。
    pub fn calibrate_with_peer(
        &self,
        client: Option<ClientId>,
        opts: &crate::calibrate::CalibrationOptions,
    ) -> Result<crate::calibrate::CalibrationReport> {
        let connected = self
            .status()
            .and_then(|s| s.network)
            .map(|n| n.connected)
            .unwrap_or(false);
        if !connected {
            return Err(Error::Transport(
                "会话尚未连接对端，无法做回声延迟测量".into(),
            ));
        }
        self.control.set_tap_client(client);
        let result = crate::calibrate::run_remote_calibration(self.tap.clone(), opts);
        self.control.set_tap_client(None);
        result
    }

    /// Ask the session loop to stop.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    pub fn is_running(&self) -> bool {
        self.status.lock().map(|s| s.running).unwrap_or(false)
    }

    pub fn status(&self) -> Option<StatusFile> {
        self.status.lock().ok().map(|s| s.clone())
    }

    /// 开关某个客户端的 AEC（参考 = 该客户端选定的系统回环，近端 = 它的上行音频）。
    pub fn set_client_aec(&self, client: ClientId, enabled: bool) {
        self.control.set_client_aec(client, enabled);
    }

    /// 改某个客户端的参考设备（系统回环）：`None` = 系统默认播放设备。运行中立即生效。
    pub fn set_client_aec_reference(&self, client: ClientId, device: Option<String>) {
        self.control.set_client_aec_reference(client, device);
    }

    /// 把「测试回声」的实测值作为该客户端 AEC 的初始参考延迟（下一次路由同步时生效）。
    pub fn set_client_aec_delay(&self, client: ClientId, ms: f64) {
        self.control.set_client_aec_delay(client, ms);
    }

    /// 某个客户端当前的 AEC 设置（界面据此渲染每行的开关）。
    pub fn client_aec(&self, client: ClientId) -> ClientAecSettings {
        self.control.client_aec(client)
    }

    /// 改某个客户端的音量（线性增益，1.0 = 原样，范围 0..=4）。运行中立即生效。
    pub fn set_client_volume(&self, client: ClientId, gain: f32) {
        self.control.set_client_volume(client, gain);
    }

    /// 某个客户端当前的音量（线性增益）。
    pub fn client_volume(&self, client: ClientId) -> f32 {
        self.control.client_volume(client)
    }

    pub fn status_json(&self) -> String {
        match self.status() {
            Some(status) => serde_json::to_string_pretty(&status)
                .unwrap_or_else(|_| "{\"error\":\"status serialisation failed\"}".into()),
            None => "{\"error\":\"status unavailable\"}".into(),
        }
    }

    /// Stop the session and wait for its final report.
    pub fn shutdown(mut self) -> Result<SessionReport> {
        self.stop();
        self.join
            .take()
            .ok_or_else(|| Error::Device("session already joined".into()))?
            .join()
            .map_err(|_| Error::Device("session thread panicked".into()))?
    }
}

impl Drop for SessionHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use micweave_core::{AecConfig, Config, RouteConfig, SessionConfig, TransportConfig};
    use std::sync::atomic::AtomicBool;

    fn temp_status(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("micweave-test-{}-{name}.json", std::process::id()))
    }

    fn run(cfg: Config, name: &str, ms: u64) -> SessionReport {
        run_session(SessionOptions {
            config: cfg,
            synthetic: true,
            duration: Some(Duration::from_millis(ms)),
            status_path: temp_status(name),
            stop: Arc::new(AtomicBool::new(false)),
            status_sink: None,
            inbound_tap: None,
            capture: Arc::new(AtomicBool::new(true)),
            control: None,
        })
        .unwrap()
    }

    #[test]
    fn synthetic_local_session_processes_frames() {
        let cfg = Config {
            session: SessionConfig::default(),
            transport: TransportConfig::default(),
            aec: AecConfig::default(),
            routes: vec![RouteConfig {
                name: "tone-null".into(),
                source: EndpointConfig::TestTone {
                    frequency_hz: 440.0,
                    amplitude: 0.25,
                },
                processing: vec![ProcessingConfig::Gain { db: -6.0 }],
                sink: EndpointConfig::Null,
            }],
        };
        let status = temp_status("local");
        let report = run_session(SessionOptions {
            config: cfg,
            synthetic: true,
            duration: Some(Duration::from_millis(300)),
            status_path: status.clone(),
            stop: Arc::new(AtomicBool::new(false)),
            status_sink: None,
            inbound_tap: None,
            capture: Arc::new(AtomicBool::new(true)),
            control: None,
        })
        .unwrap();
        assert!(
            report.routes[0].frames >= 10,
            "frames {}",
            report.routes[0].frames
        );
        assert!(report.duration_secs >= 0.29);
        let saved: StatusFile =
            serde_json::from_str(&std::fs::read_to_string(&status).unwrap()).unwrap();
        assert!(!saved.running);
        assert_eq!(saved.routes[0].mode, "local");
        assert_eq!(saved.routes[0].device_state, "ok");
        assert_eq!(saved.routes[0].hotplug_events, 0);
        let _ = std::fs::remove_file(status);
    }

    /// 采集侧一次要把设备缓冲读空：旧实现每 tick 最多读 4 个缓冲（约 170 ms），
    /// 会话线程被拖慢一次就永久丢掉其余音频，手机上表现为「一秒只出 0.1 秒声音」。
    #[test]
    fn capture_drains_the_whole_device_buffer_in_one_tick() {
        let format = AudioFormat::mono(48_000);
        let frame_samples = format.samples_for_ms(micweave_core::FRAME_MS);
        // 0.5 秒的数据 = 24000 样本，超过旧实现 4 × 2048 = 8192 的上限。
        let data = vec![0.25f32; 24_000];
        let source = micweave_audio::BufferSource::new("dump", format, data, false);
        let mut node = SourceNode {
            name: "dump".into(),
            ep: EndpointConfig::Mic { device: None },
            source: Some(Box::new(source)),
            stages: Vec::new(),
            pending: Vec::new(),
            read_buf: vec![0.0; 2048.max(frame_samples)],
            frame_buf: vec![0.0; frame_samples],
            frames: 0,
            samples: 0,
            underruns: 0,
            starved_since: None,
            device: None,
            is_default: false,
            state: DeviceState::Ok,
            hotplug_events: 0,
            last_device_probe: Instant::now(),
            next_open_attempt: Instant::now(),
            level_db: -100.0,
        };
        let mut probe = PipelineProbe::new(format, micweave_core::FRAME_MS);
        node.read_available(format, &mut probe);
        assert_eq!(
            node.pending.len(),
            24_000,
            "must drain the whole buffer, got {}",
            node.pending.len()
        );
        let snap = probe.snapshot(true);
        assert_eq!(snap.capture.backlog_dropped_samples, 0);
    }

    /// 积压超过上限时丢最旧的样本，保住延迟；丢弃量必须计入诊断。
    #[test]
    fn deep_capture_backlog_drops_oldest_and_counts_it() {
        let format = AudioFormat::mono(48_000);
        let frame_samples = format.samples_for_ms(micweave_core::FRAME_MS);
        // 3 秒缓冲，远超 MAX_BACKLOG_FRAMES（50 帧 = 1 秒）。
        let data = vec![0.1f32; 48_000 * 3];
        let source = micweave_audio::BufferSource::new("deep", format, data, false);
        let mut node = SourceNode {
            name: "deep".into(),
            ep: EndpointConfig::Mic { device: None },
            source: Some(Box::new(source)),
            stages: Vec::new(),
            pending: Vec::new(),
            read_buf: vec![0.0; 2048.max(frame_samples)],
            frame_buf: vec![0.0; frame_samples],
            frames: 0,
            samples: 0,
            underruns: 0,
            starved_since: None,
            device: None,
            is_default: false,
            state: DeviceState::Ok,
            hotplug_events: 0,
            last_device_probe: Instant::now(),
            next_open_attempt: Instant::now(),
            level_db: -100.0,
        };
        let mut probe = PipelineProbe::new(format, micweave_core::FRAME_MS);
        node.read_available(format, &mut probe);
        let snap = probe.snapshot(true);
        assert!(
            snap.capture.backlog_dropped_samples > 0,
            "deep backlog must be trimmed"
        );
        assert!(
            node.pending.len() <= frame_samples * BACKLOG_KEEP_FRAMES,
            "pending {} frames",
            node.pending.len() / frame_samples
        );
    }

    /// 能手动设置欠载计数的假播放设备（没有声卡也能验证欠载口径）。
    struct FakeSink {
        format: AudioFormat,
        underruns: Arc<AtomicU64>,
        written: usize,
    }

    impl AudioSink for FakeSink {
        fn name(&self) -> &str {
            "fake"
        }

        fn format(&self) -> AudioFormat {
            self.format
        }

        fn write(&mut self, input: &[f32]) -> Result<usize> {
            self.written += input.len();
            Ok(input.len())
        }

        fn buffered_samples(&self) -> usize {
            0
        }

        fn underrun_count(&self) -> u64 {
            self.underruns.load(Ordering::Relaxed)
        }
    }

    fn fake_sink_node(format: AudioFormat, counter: Arc<AtomicU64>) -> SinkNode {
        let frame_samples = format.samples_for_ms(micweave_core::FRAME_MS);
        SinkNode {
            name: "fake".into(),
            ep: EndpointConfig::Null,
            sink: Box::new(FakeSink {
                format,
                underruns: counter,
                written: 0,
            }),
            stages: Vec::new(),
            mix: SinkMixer::new(frame_samples * SINK_LANE_FRAMES),
            frame_buf: vec![0.0; frame_samples],
            frames: 0,
            samples: 0,
            last_write_at: None,
            last_flush_at: None,
            credit_frames: 0.0,
            underrun_baseline: 0,
            underruns: 0,
            device: None,
            is_default: false,
            state: DeviceState::Ok,
            hotplug_events: 0,
            last_device_probe: Instant::now(),
            level_db: -100.0,
        }
    }

    /// 按固定 20 ms 的播放时钟驱动一次 `flush`（真机 tick 约 2 ms 一次，这里按帧粒度推进）。
    ///
    /// 输出配额是按真实时间发的，所以测试里必须自己推进时钟，否则「一 tick 写几帧」没有意义。
    fn flush_after(
        node: &mut SinkNode,
        format: &AudioFormat,
        clock: &mut Instant,
        ms: u64,
    ) -> PlaybackTick {
        *clock += Duration::from_millis(ms);
        node.flush_at(format, *clock).unwrap()
    }

    /// 播放欠载的口径：只有「刚写过数据、设备却读空」才算欠载；空闲期读空一律不计。
    ///
    /// 报告里的 799 次欠载有相当一部分是空闲目的地（路由切走、对端还没连上）在
    /// 一秒 50 次地刷出来的假欠载，被当成「播放侧缓冲垫不住」的证据。
    #[test]
    fn idle_playback_device_is_not_counted_as_underrun() {
        let format = AudioFormat::mono(48_000);
        let counter = Arc::new(AtomicU64::new(0));
        let mut node = fake_sink_node(format, counter.clone());
        let mut clock = Instant::now();
        let frame_samples = format.samples_for_ms(micweave_core::FRAME_MS);
        let frame = vec![0.1f32; frame_samples];

        // 从没写过数据时设备一直是空的：即使回调读空 5 次，也不算欠载。
        counter.store(5, Ordering::Relaxed);
        let tick = flush_after(&mut node, &format, &mut clock, 20);
        assert_eq!(tick.underruns, 0, "idle device must not report underruns");

        // 正常供数：没有新欠载。
        node.mix.push("remote:1", &frame);
        let tick = flush_after(&mut node, &format, &mut clock, 20);
        assert_eq!(tick.frames, 1);
        assert_eq!(tick.underruns, 0);

        // 刚写过数据、设备读空 3 次 → 这 3 次是真欠载。
        counter.store(8, Ordering::Relaxed);
        let tick = flush_after(&mut node, &format, &mut clock, 20);
        assert_eq!(tick.frames, 0);
        assert_eq!(tick.underruns, 3);

        // 空闲超过判定窗口后回调继续读空：只对齐基线，不累计。
        clock += SINK_IDLE_BASELINE + Duration::from_millis(50);
        counter.store(20, Ordering::Relaxed);
        let tick = flush_after(&mut node, &format, &mut clock, 20);
        assert_eq!(tick.underruns, 3, "idle stretch must not add underruns");

        // 重新供数之后再欠载，才继续累计（不会把空闲期那 12 次算进去）。
        counter.store(23, Ordering::Relaxed);
        node.mix.push("remote:1", &frame);
        let tick = flush_after(&mut node, &format, &mut clock, 20);
        assert_eq!(tick.frames, 1);
        assert_eq!(tick.underruns, 6);
    }

    /// 一个目的地同时收两路上游（客户端音频 + 该客户端的 AEC 结果，或两个客户端都选
    /// 同一个本机设备）：混音必须**求和**，写出去的速率仍是 1 倍实时。
    ///
    /// 曾经的实现把所有源拼进同一个 `Vec<f32>`，两路 1 倍实时源叠加就写 2 倍实时，
    /// 播放环形缓冲（容量 2 s）被写满、之后每帧只写进一部分——听感是「断断续续、
    /// 像颤音，延迟约 2 s」。
    #[test]
    fn sink_mixer_sums_lanes_instead_of_concatenating() {
        let fs = 8;
        let mut mixer = SinkMixer::new(fs * 2);
        mixer.push("remote:1", &[0.25f32; 8]);
        mixer.push("capture-to-network#1", &[0.5f32; 8]);
        let mut out = vec![0.0f32; fs];
        assert!(mixer.pop_frame(&mut out));
        assert!(
            out.iter().all(|v| (*v - 0.75).abs() < 1e-6),
            "两路必须逐样本相加：{out:?}"
        );
        // 两路各一帧只产出一帧：不会写出 2 倍实时。
        assert!(!mixer.pop_frame(&mut out));
    }

    /// 目的地层面的同一条约束：两路各送一帧 → 只写一帧；单路供数照常推进。
    #[test]
    fn two_sources_on_one_sink_stay_at_realtime() {
        let format = AudioFormat::mono(48_000);
        let counter = Arc::new(AtomicU64::new(0));
        let mut node = fake_sink_node(format, counter);
        let mut clock = Instant::now();
        let fs = format.samples_for_ms(micweave_core::FRAME_MS);
        let remote = vec![0.25f32; fs];
        let aec = vec![0.5f32; fs];

        node.mix.push("remote:1", &remote);
        node.mix.push("capture-to-network#1", &aec);
        let tick = flush_after(&mut node, &format, &mut clock, 20);
        assert_eq!(tick.frames, 1, "两路 1 倍实时不能写出 2 倍实时");
        assert_eq!(node.samples, fs as u64);

        // 只有一路供数时照常推进，不会被另一路拖住。
        node.mix.push("remote:1", &remote);
        let tick = flush_after(&mut node, &format, &mut clock, 20);
        assert_eq!(tick.frames, 1);
        // 空掉的道必须被回收，否则下一个 tick 还会拿它当「有上游」。
        assert!(node.mix.lanes.is_empty(), "{:?}", node.mix.lanes.keys());
    }

    /// 真实节奏：两路上游**不在同一个 tick** 凑够一帧（客户端音频来自网络包、AEC 结果来自
    /// 采集回调），交替到达。写出去的速率必须仍然是 1 倍实时。
    ///
    /// 这是 0.3.1 实测报告里的形态：目的地写了 2838 帧 = `remote:1` 1440 + `capture-to-
    /// network#1` 1398，播放 99.9 帧/秒，`ring_depth_ms` 恒等于 2000 ms 容量上限，一半的帧
    /// 只有静音的那一路（回放电平因此比输入低 27 dB）——听感就是断续/颤音、延迟约 2 s。
    #[test]
    fn staggered_lanes_still_write_at_realtime() {
        let format = AudioFormat::mono(48_000);
        let counter = Arc::new(AtomicU64::new(0));
        let mut node = fake_sink_node(format, counter);
        let mut clock = Instant::now();
        let fs = format.samples_for_ms(micweave_core::FRAME_MS);
        let remote = vec![0.25f32; fs];
        let aec = vec![0.0f32; fs];

        // 模拟 2 s：每 2 ms 一个 tick，两路各自 20 ms 一帧、相位错开 10 ms。
        let mut written = 0u64;
        for tick in 0..1_000u64 {
            let ms = tick * 2;
            if ms % 20 == 0 {
                node.mix.push("remote:1", &remote);
            }
            if ms % 20 == 10 {
                node.mix.push("capture-to-network#1", &aec);
            }
            clock += Duration::from_millis(2);
            written += node.flush_at(&format, clock).unwrap().frames;
        }
        // 2 s 只允许写出约 100 帧（1 倍实时）；交替到达时的旧实现会写出 200 帧。
        assert!(
            (95..=105).contains(&written),
            "2 s 写了 {written} 帧（20 ms 帧应约 100 帧，200 帧 = 2 倍实时 = 断续/颤音）"
        );
        // 静音那一路不能把有声的那一路挤成「一半帧是静音」：写出的样本总量也是 1 倍。
        assert_eq!(node.samples, written * fs as u64);
    }

    /// 每一路的队列有上限：某一路突然追平（积压、AEC 打底）时不能把延迟攒成秒级。
    #[test]
    fn sink_lane_depth_is_bounded() {
        let fs = 960;
        let mut mixer = SinkMixer::new(fs * 2);
        let frame = vec![0.1f32; fs];
        for _ in 0..10 {
            mixer.push("remote:1", &frame);
        }
        assert_eq!(mixer.lanes["remote:1"].len(), fs * 2);
        let mut out = vec![0.0f32; fs];
        assert!(mixer.pop_frame(&mut out));
        assert!((out[0] - 0.1).abs() < 1e-6);
    }

    /// 参考 = 该客户端选定的系统回环：采到的样本按帧喂给 AEC，没采到时必须如实为 0。
    ///
    /// 三条必须同时成立：① 还没采到任何样本时 `total = 0`（= 报告里的「无参考，未处理」，
    /// 绝不假装已消）；② 采到样本后 `take_frame` 正好取走一帧；③ 样本多于 / 少于一帧时
    /// 分别是「留下余额」与「补 0」，参考与近端始终同速率。
    #[test]
    fn reference_source_feeds_loopback_samples_frame_by_frame() {
        let fs = 960;
        let mut reference = ReferenceSource::new(Some("Speakers".into()), fs);
        assert_eq!(reference.total, 0, "还没采到样本时参考数必须是 0");
        let mut frame = vec![0.0f32; fs];
        reference.take_frame(&mut frame);
        assert!(
            frame.iter().all(|s| *s == 0.0),
            "无参考时必须补 0，不能留旧数据"
        );

        // 采到一帧半：先取走一帧，余额留到下一帧。
        reference
            .samples
            .extend(std::iter::repeat_n(0.3f32, fs + 100));
        reference.total = (fs + 100) as u64;
        reference.take_frame(&mut frame);
        assert!(frame.iter().all(|s| (*s - 0.3).abs() < 1e-6));
        assert_eq!(reference.samples.len(), 100, "多出来的样本要留到下一帧");

        // 不足一帧：剩余部分补 0（等价于设备那时在放静音）。
        reference.samples.clear();
        reference.samples.extend(std::iter::repeat_n(0.5f32, 10));
        frame.fill(0.0);
        reference.take_frame(&mut frame);
        assert!((frame[0] - 0.5).abs() < 1e-6);
        assert!(frame[10..].iter().all(|s| *s == 0.0), "不足一帧要补 0");
        assert!(reference.samples.is_empty());
    }

    /// 运行中换参考设备：AEC 实例重建（滤波器重新收敛）并报「正在重新对齐」。
    ///
    /// 这条固定住 P1 的「热切换立即生效」：设置一变，`sync_client_aec` 必须换掉节点
    /// （`hops` 归零 = 旧的收敛历史被丢掉），状态里 `realigning = true`；设置不变时不重建。
    #[test]
    fn switching_the_reference_device_rebuilds_aec_and_marks_realigning() {
        let mut cfg = Config::default();
        cfg.aec.enabled = true;
        let mut graph = Graph {
            sources: Vec::new(),
            sinks: Vec::new(),
            remotes: BTreeMap::new(),
            outs: BTreeMap::new(),
            aec: BTreeMap::new(),
            refs: BTreeMap::new(),
            volumes: HashMap::new(),
            ref_frame: vec![0.0; 960],
            routes: Vec::new(),
            link_tx_bytes: 0,
        };
        let mut settings = BTreeMap::new();
        settings.insert(1, ClientAecSettings::new(true));
        graph.sync_client_aec(&cfg, &settings).unwrap();
        graph.sync_reference_sources(&settings);
        assert!(
            !graph.aec[&1].status(1).realigning,
            "首次建立实例时不算「刚换过参考」"
        );
        assert!(
            graph.refs.contains_key(&1),
            "启用 AEC 的客户端必须有参考采流"
        );

        // 换设备：节点重建 + 重新对齐。
        let mut changed = settings.clone();
        changed.get_mut(&1).unwrap().reference_device = Some("Line 1".into());
        graph.sync_client_aec(&cfg, &changed).unwrap();
        graph.sync_reference_sources(&changed);
        let status = graph.aec[&1].status(1);
        assert!(status.realigning, "换参考设备后必须报「正在重新对齐」");
        assert_eq!(status.reference_selected.as_deref(), Some("Line 1"));
        assert_eq!(graph.refs[&1].device.as_deref(), Some("Line 1"));

        // 设置不变：复用同一套实例（不重建 = 收敛不丢）。
        graph.sync_client_aec(&cfg, &changed).unwrap();
        graph.sync_reference_sources(&changed);
        assert!(graph.refs.contains_key(&1), "设置没变时不能把参考采流丢掉");

        // 关掉 AEC：参考采流不再存在（不采没人用的回环）。
        changed.get_mut(&1).unwrap().enabled = false;
        graph.sync_client_aec(&cfg, &changed).unwrap();
        graph.sync_reference_sources(&changed);
        assert!(!graph.refs.contains_key(&1), "关掉 AEC 后不应继续采参考");
    }

    /// 报告必须把「没参考 → 未处理」写成文字，不能只留在 JSON 里。
    #[test]
    fn report_states_untouched_when_reference_is_missing() {
        let mut status = sample_status();
        status.aec.clients[0].reference_frames = 0;
        status.aec.clients[0].reference_device = None;
        status.aec.clients[0].reference_seen = false;
        status.aec.clients[0].processing = false;
        let md = diagnostics_markdown(&status);
        assert!(md.contains("无参考"), "无参考小节缺失");
        assert!(md.contains("未处理"), "必须明说没有处理，不能假装消了");
        assert!(md.contains("系统回环"), "报告必须写明参考的来源是系统回环");

        // 打不开时必须写出原因：只留一个 0 等于让用户去猜。
        status.aec.clients[0].reference_error = Some("AUDCLNT_E_DEVICE_IN_USE (0x8889000A)".into());
        let md = diagnostics_markdown(&status);
        assert!(
            md.contains("0x8889000A"),
            "报告必须写出参考回环打不开的具体原因"
        );
    }

    /// 参考采流打不开时，状态必须写出原因（界面据此把「未处理」解释成「为什么」）。
    #[test]
    fn status_reports_why_the_reference_could_not_open() {
        let cfg = Config::default();
        let mut graph = Graph {
            sources: Vec::new(),
            sinks: Vec::new(),
            remotes: BTreeMap::new(),
            outs: BTreeMap::new(),
            aec: BTreeMap::new(),
            refs: BTreeMap::new(),
            volumes: HashMap::new(),
            ref_frame: vec![0.0; 960],
            routes: Vec::new(),
            link_tx_bytes: 0,
        };
        let mut settings = BTreeMap::new();
        settings.insert(1, ClientAecSettings::new(true));
        graph.sync_client_aec(&cfg, &settings).unwrap();
        graph.sync_reference_sources(&settings);
        let failure = "render device 'Nope' not found".to_string();
        graph.refs.get_mut(&1).unwrap().last_error = Some(failure.clone());

        let status = build_aec_status(&cfg, &graph);
        let client = status
            .clients
            .iter()
            .find(|c| c.id == 1)
            .expect("client #1");
        assert_eq!(client.reference_frames, 0);
        assert_eq!(client.reference_error.as_deref(), Some(failure.as_str()));
        assert!(
            client.reference_device.is_none(),
            "打不开时不能假装参考已经接上"
        );
    }

    /// 模拟真实设备节奏的采集源：每 `period` 才供一帧，其余时刻读到 0。
    ///
    /// 这正是 2 ms 会话 tick + 20 ms 设备回调的常态：环形缓冲大部分时间不足一帧。
    struct PacedSource {
        format: AudioFormat,
        period: Duration,
        next_at: Instant,
        remaining: usize,
        buf: Vec<f32>,
    }

    impl PacedSource {
        fn new(format: AudioFormat, period_ms: u64, frames: usize) -> Self {
            let n = format.samples_for_ms(micweave_core::FRAME_MS);
            Self {
                format,
                period: Duration::from_millis(period_ms),
                next_at: Instant::now(),
                remaining: frames,
                buf: vec![0.05; n],
            }
        }
    }

    impl AudioSource for PacedSource {
        fn name(&self) -> &str {
            "paced"
        }
        fn format(&self) -> AudioFormat {
            self.format
        }
        fn read(&mut self, out: &mut [f32]) -> Result<usize> {
            let now = Instant::now();
            if self.remaining == 0 || now < self.next_at {
                return Ok(0);
            }
            self.next_at = now + self.period;
            self.remaining -= 1;
            let n = out.len().min(self.buf.len());
            out[..n].copy_from_slice(&self.buf[..n]);
            Ok(n)
        }
    }

    fn paced_node(period_ms: u64, frames: usize) -> (SourceNode, AudioFormat) {
        let format = AudioFormat::mono(48_000);
        let frame_samples = format.samples_for_ms(micweave_core::FRAME_MS);
        let node = SourceNode {
            name: "paced".into(),
            ep: EndpointConfig::Mic { device: None },
            source: Some(Box::new(PacedSource::new(format, period_ms, frames))),
            stages: Vec::new(),
            pending: Vec::new(),
            read_buf: vec![0.0; 2048.max(frame_samples)],
            frame_buf: vec![0.0; frame_samples],
            frames: 0,
            samples: 0,
            underruns: 0,
            starved_since: None,
            device: None,
            is_default: false,
            state: DeviceState::Ok,
            hotplug_events: 0,
            last_device_probe: Instant::now(),
            next_open_attempt: Instant::now(),
            level_db: -100.0,
        };
        (node, format)
    }

    /// 按真实节奏采集（每 20 ms 一帧、2 ms 一 tick）几乎不能报出「欠载」。
    ///
    /// 回归 0.2.7 的误报：那时每个 tick 的最后一次读都会读到 0，被逐次记成欠载，
    /// 143 s 的会话报出 39938 次，直接推导出「近端被切碎」的错误结论。
    #[test]
    fn paced_capture_is_not_reported_as_underrun() {
        let (mut node, format) = paced_node(20, 6);
        let frame_samples = format.samples_for_ms(micweave_core::FRAME_MS);
        let mut probe = PipelineProbe::new(format, micweave_core::FRAME_MS);
        let deadline = Instant::now() + Duration::from_millis(150);
        while Instant::now() < deadline {
            node.read_available(format, &mut probe);
            while node.pending.len() >= frame_samples {
                node.pending.drain(..frame_samples);
                node.frames += 1;
                node.samples += frame_samples as u64;
            }
            sleep_precise(Duration::from_millis(2));
        }
        assert!(node.frames >= 5, "只产出了 {} 帧", node.frames);
        // 旧实现按「每次空读」计数，这个窗口里会报出几十次；新口径允许极少数由系统调度
        // 抖出来的（一次卡顿 > 2 个帧周期），但不能回到「每个 tick 一次」的量级。
        assert!(
            node.underruns <= 2,
            "正常节奏的采集被误记为欠载 {} 次（{} 帧）",
            node.underruns,
            node.frames
        );
    }

    /// 设备真的停止供数（超过 1.5 个帧周期）时，欠载必须增长。
    #[test]
    fn capture_starvation_is_counted_as_underrun() {
        let (mut node, format) = paced_node(20, 3);
        let frame_samples = format.samples_for_ms(micweave_core::FRAME_MS);
        let mut probe = PipelineProbe::new(format, micweave_core::FRAME_MS);
        let deadline = Instant::now() + Duration::from_millis(200);
        while Instant::now() < deadline {
            node.read_available(format, &mut probe);
            while node.pending.len() >= frame_samples {
                node.pending.drain(..frame_samples);
                node.frames += 1;
                node.samples += frame_samples as u64;
            }
            sleep_precise(Duration::from_millis(2));
        }
        assert!(node.frames >= 3, "只产出了 {} 帧", node.frames);
        assert!(
            node.underruns > 0,
            "设备停供后竟然一次欠载都没记（{} 帧）",
            node.frames
        );
    }

    fn sample_status() -> StatusFile {
        StatusFile {
            pid: std::process::id(),
            name: "diag-test".into(),
            running: true,
            started_at_unix: 0,
            uptime_secs: 12.5,
            session_format: AudioFormat::mono(48_000),
            routes: Vec::new(),
            tick_latency: micweave_core::LatencyStats {
                count: 0,
                min_ms: 0.0,
                p50_ms: 0.0,
                p95_ms: 0.0,
                p99_ms: 0.0,
                max_ms: 0.0,
                mean_ms: 0.0,
            },
            network: None,
            aec: AecStatus {
                enabled: true,
                bypassed: false,
                backend: "pfda-cpu".into(),
                algorithmic_latency_ms: 8.0,
                delay_ms: 120.0,
                engine: Some(AecDiagnostics {
                    estimated_delay_ms: 121.5,
                    delay_confidence: 0.82,
                    delay_peak: 0.41,
                    delay_correlation: 0.96,
                    delay_accepts: 8,
                    delay_updates: 6,
                    delay_searches: 9,
                    erle_curve_db: vec![4.0, 12.0, 19.0, 23.5, 25.0, 26.5],
                    erle_filter_db: 21.0,
                    double_talk_ratio: 0.18,
                    far_clip_ratio: 0.004,
                    coherence: 0.73,
                    headroom_db: 17.5,
                    headroom_achieved: 0.94,
                    partitions: 12,
                    tail_ms: 192.0,
                    frame_ms: 16.0,
                }),
                erle_db: Some(18.0),
                erle_min_db: Some(11.0),
                erle_max_db: Some(22.0),
                erle_mean_db: Some(16.5),
                erle_samples: 640,
                reference_level_db: Some(-21.0),
                reference_mean_level_db: Some(-22.4),
                reference_silent_ratio: 0.12,
                mic_level_db: Some(-34.0),
                mic_mean_level_db: Some(-33.1),
                reference_seen: true,
                processing: true,
                hops: 640,
                output: micweave_aec::AecOutputStats {
                    in_samples: 12_288_000,
                    out_samples: 12_288_000,
                    out_frames: 640,
                    padded_samples: 0,
                    dropped_samples: 0,
                    resample_ratio: 3.0,
                    align_correlation: 0.93,
                    align_lag_ms: 56.7,
                },
                clients: vec![ClientAecStatus {
                    id: 1,
                    enabled: true,
                    measured_delay_ms: Some(120.0),
                    applied_delay_ms: 120.0,
                    estimated_delay_ms: 121.5,
                    delay_confidence: 0.82,
                    delay_correlation: 0.96,
                    delay_accepts: 8,
                    delay_updates: 6,
                    delay_searches: 9,
                    processing: true,
                    reference_seen: true,
                    hops: 640,
                    erle_db: Some(18.0),
                    reference_level_db: Some(-21.0),
                    reference_mean_level_db: Some(-22.4),
                    reference_silent_ratio: 0.12,
                    mic_level_db: Some(-34.0),
                    mic_mean_level_db: Some(-33.1),
                    reference_device: Some("Speakers (Realtek)".into()),
                    reference_selected: None,
                    reference_frames: 12_288_000,
                    reference_error: None,
                    realigning: false,
                    realign_count: 1,
                    output: micweave_aec::AecOutputStats {
                        in_samples: 12_288_000,
                        out_samples: 12_288_000,
                        out_frames: 640,
                        resample_ratio: 3.0,
                        align_correlation: 0.93,
                        align_lag_ms: 56.7,
                        ..Default::default()
                    },
                }],
            },
            forwards: Vec::new(),
            link_test: None,
            pipeline: Some(empty_diagnostics(20)),
        }
    }

    /// 报告要落在调用方指定的目录里（移动端传的是应用可写目录，不是进程工作目录）。
    #[test]
    fn export_writes_one_report_into_the_given_directory() {
        let dir = std::env::temp_dir().join(format!(
            "micweave-diag-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let path = export_diagnostics_to(&sample_status(), &dir).expect("export");
        assert!(
            path.starts_with(&dir),
            "{} not inside {}",
            path.display(),
            dir.display()
        );
        assert_eq!(path.extension().and_then(|e| e.to_str()), Some("md"));
        let text = std::fs::read_to_string(&path).expect("read report");
        assert!(text.contains("# MicWeave 回声消除诊断报告"));
        assert!(text.contains("## 结论"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_writes_reference_and_mic_pcm_next_to_the_report() {
        let dir = std::env::temp_dir().join(format!(
            "micweave-diag-audio-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        // 会话是 48 kHz：导出的 WAV 必须是 48 kHz（不重采样），样本数与写入的一模一样。
        let tap = Arc::new(micweave_aec::AecPcmTap::new(1.0, 48_000));
        tap.push_mic(&vec![0.5f32; 4800]);
        tap.push_reference(&vec![-0.5f32; 4800]);
        let mut taps = BTreeMap::new();
        taps.insert(1u16, tap);
        let path =
            export_diagnostics_with_audio_to(&sample_status(), &taps, &dir).expect("export audio");
        let text = std::fs::read_to_string(&path).expect("read report");
        assert!(text.contains("## 原始采样（可离线复现）"));
        assert!(text.contains("-ref.wav"), "reference file not cited");
        assert!(text.contains("-mic.wav"), "mic file not cited");
        assert!(
            text.contains("48000 Hz · 16 bit · 单声道"),
            "format missing"
        );
        // 来源必须写清楚（用户要拿这对文件做离线分析）：ref = 系统回环、mic = 客户端上行。
        assert!(text.contains("**系统回环**"), "ref provenance");
        assert!(
            text.contains("该客户端上传并解码后的音频"),
            "mic provenance"
        );
        assert!(text.contains("进 AEC 之前"), "mic provenance");
        assert!(text.contains("不设总量上限"), "cap notice missing");
        let wavs: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().and_then(|v| v.to_str()) == Some("wav"))
            .collect();
        assert_eq!(wavs.len(), 2, "expected two wav dumps");
        for wav in wavs {
            let bytes = std::fs::read(wav.path()).unwrap();
            assert_eq!(bytes.len(), 44 + 4800 * 2, "unexpected wav size");
            assert_eq!(&bytes[0..4], b"RIFF");
            assert_eq!(
                u32::from_le_bytes([bytes[24], bytes[25], bytes[26], bytes[27]]),
                48_000
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn echo_report_covers_path_erle_and_reference_quality() {
        let status = sample_status();
        let md = diagnostics_markdown(&status);
        for section in [
            "# MicWeave 回声消除诊断报告",
            "## 结论",
            "## 回声路径",
            "## AEC 输出路径（先看这里）",
            "## 消回效果（ERLE）",
            "## 参考信号质量",
            "## 非线性与双讲",
            "## 建议动作",
            "## 附：链路快照",
            "## 原始状态（JSON）",
        ] {
            assert!(md.contains(section), "missing section {section}");
        }
        // 报告围绕「自动估计的延迟 / ERLE / 参考信号 / 非线性」四件事，数值都要在正文里出现。
        assert!(md.contains("121.5 ms"), "estimated delay missing");
        assert!(md.contains("置信度 0.82"), "delay confidence missing");
        assert!(md.contains("12 个分区块"), "filter tail missing");
        assert!(md.contains("16.5 dB"), "ERLE mean missing");
        assert!(md.contains("ERLE 曲线"), "ERLE curve missing");
        assert!(md.contains("21.0 dB"), "filter-only ERLE missing");
        // 电平一律给整段平均（不是最后一帧），电平差也要用平均值算。
        assert!(
            md.contains("整段平均") && md.contains("-22.4 dBFS"),
            "reference mean level missing"
        );
        assert!(
            md.contains("参考-近端电平差（整段平均）：+10.7 dB"),
            "level difference must use the whole-session average"
        );
        assert!(md.contains("双讲占比：18%"), "double-talk share missing");
        // 输出路径自检：样本数、重采样比例、互相关、对齐延迟都要在正文里。
        assert!(
            md.contains("近端输入 12288000 样本 → AEC 输出 12288000 样本"),
            "AEC output sample counts missing"
        );
        assert!(md.contains("重采样比例 3.000"), "resample ratio missing");
        assert!(md.contains("互相关 0.93"), "near-end correlation missing");
        assert!(md.contains("对齐延迟 56.7 ms"), "alignment lag missing");
        assert!(
            md.contains("削波样本占比：0.400%"),
            "clipping ratio missing"
        );
        // 验收口径（0.4.0）：不设 dB 门槛，报告必须写明「按听感判定」并记下事实数字。
        assert!(md.contains("按听感判定"), "acceptance verdict missing");
        assert!(md.contains("不设 dB"), "acceptance criteria missing");
        // 旧版「达标 / 未达标」这类固定档位结论必须彻底消失。
        for banned in ["已达标", "没达标", "未达标", "验收判据", "参考档位"] {
            assert!(
                !md.contains(banned),
                "fixed-threshold wording survived: {banned}"
            );
        }
        // 报告是「一份」完整文件：正文 + 附录 JSON 都在里面。
        assert!(md.contains("\"pipeline\""));
    }

    #[test]
    fn acceptance_reports_facts_and_next_step_without_thresholds() {
        let aec = sample_status().aec.clone();
        let mut eng = aec.engine.clone().expect("sample engine diag");
        // 上限还没估出来 → 只说「还没有可判读的数据」。
        eng.headroom_db = 0.0;
        assert!(aec_acceptance(&aec, &eng).0.contains("还没有可判读"));
        // 上游干净：下一步是「按听感继续调」，不出现「达标」字样。
        eng.headroom_db = 24.0;
        eng.headroom_achieved = 0.96;
        eng.far_clip_ratio = 0.0;
        eng.coherence = 0.9;
        eng.delay_accepts = 3;
        let (verdict, reason) = aec_acceptance(&aec, &eng);
        assert!(verdict.contains("按听感判定"), "{verdict}");
        assert!(reason.contains("听感为准"), "{reason}");
        assert!(!reason.contains("达标"), "{reason}");
        // 上游不干净：下一步是「先理采集条件」，与过不过无关。
        eng.far_clip_ratio = 0.02;
        let (_, reason) = aec_acceptance(&aec, &eng);
        assert!(reason.contains("先"), "{reason}");
        assert!(reason.contains("削波"), "{reason}");
        assert!(!reason.contains("达标"), "{reason}");
    }

    /// 报告要能回答「这路声音去了哪、音量多大、换过几次参考」——「尽可能多记录」的具体体现。
    #[test]
    fn report_records_wiring_volume_and_realign_count() {
        let mut status = sample_status();
        status.forwards = vec![ForwardEdge {
            from: "remote:1".into(),
            to: "sink:virtual_mic|CABLE Input".into(),
            enabled: true,
        }];
        status.network = Some(NetworkStatus {
            local_addr: "0.0.0.0:47777".into(),
            peer_addr: "192.168.1.7:51234".into(),
            role: "listen".into(),
            connected: true,
            dropped_outbound: 0,
            rx_frames: 640,
            last_packet_ms: Some(20.0),
            peer_active: true,
            tx_bytes: 0,
            rx_bytes: 12_288,
            tx_kbps: 0.0,
            rx_kbps: 24.0,
            clients: vec![ClientStatus {
                id: 1,
                addr: "192.168.1.7:51234".into(),
                name: Some("phone".into()),
                capturing: true,
                level_db: -34.0,
                processed_level_db: -52.5,
                volume: 0.4,
                rx_frames: 640,
                rx_kbps: 24.0,
                tx_kbps: 0.0,
                rx_bytes: 12_288,
                tx_bytes: 0,
                destination: Some("sink:virtual_mic|CABLE Input".into()),
                seq_jumps: 0,
                seq_jump_frames: 0,
                seq_duplicates: 0,
                seq_backwards: 0,
            }],
            tx_streams: Vec::new(),
        });
        let md = diagnostics_markdown(&status);
        assert!(md.contains("接线与电平"), "wiring section missing");
        assert!(
            md.contains("去向 sink:virtual_mic|CABLE Input"),
            "destination missing"
        );
        assert!(md.contains("音量 40%"), "volume missing");
        assert!(md.contains("原始上行 -34.0 dBFS"), "raw level missing");
        assert!(md.contains("处理后 -52.5 dBFS"), "processed level missing");
        assert!(md.contains("换过参考设备 1 次"), "realign count missing");
        assert!(
            md.contains("`remote:1` → `sink:virtual_mic|CABLE Input`"),
            "enabled edges missing"
        );
    }

    #[test]
    fn echo_verdict_explains_a_bypassed_or_reference_less_stage() {
        let mut aec = AecStatus {
            enabled: false,
            ..AecStatus::default()
        };
        assert!(echo_verdict(&aec).contains("未启用"));
        aec.enabled = true;
        aec.bypassed = true;
        assert!(echo_verdict(&aec).contains("旁路"));
        aec.bypassed = false;
        aec.reference_seen = false;
        assert!(echo_verdict(&aec).contains("参考"));
        // 参考有了但 ERLE 很低 → 结论必须指向自动估计的延迟与参考质量。
        aec.reference_seen = true;
        aec.reference_silent_ratio = 0.1;
        aec.erle_mean_db = Some(2.0);
        aec.engine = Some(AecDiagnostics {
            estimated_delay_ms: 118.0,
            delay_confidence: 0.21,
            ..AecDiagnostics::default()
        });
        let verdict = echo_verdict(&aec);
        assert!(verdict.contains("2.0 dB"), "{verdict}");
        assert!(verdict.contains("118.0 ms"), "{verdict}");
        assert!(verdict.contains("置信度"), "{verdict}");
    }

    #[test]
    fn sink_specs_resolve_to_local_endpoints() {
        // 「按客户端选播放设备」用的目的地写法：`sink:<kind>|<device>`。
        assert!(matches!(
            parse_sink_spec("sink:speaker|Headphones"),
            Some(EndpointConfig::Speaker { device: Some(_) })
        ));
        assert!(matches!(
            parse_sink_spec("sink:virtual_mic|CABLE Input"),
            Some(EndpointConfig::VirtualMic { device: Some(_) })
        ));
        // 空设备名 = 系统默认设备。
        assert!(matches!(
            parse_sink_spec("sink:speaker|"),
            Some(EndpointConfig::Speaker { device: None })
        ));
        // 不是目的地写法的一律忽略（路由名、客户端、未知种类）。
        assert!(parse_sink_spec("playback").is_none());
        assert!(parse_sink_spec("remote:2").is_none());
        assert!(parse_sink_spec("sink:usb|X").is_none());
    }

    #[test]
    fn remote_landing_is_exclusive_in_the_routing_table() {
        let mut sinks = HashMap::new();
        sinks.insert("playback".to_string(), 0);
        sinks.insert("sink:speaker|Headphones".to_string(), 1);
        let mut effective = BTreeMap::new();
        // 同一个客户端被同时打开了两个落地目标：只允许一个生效。
        effective.insert(("remote:1".to_string(), "playback".to_string()), true);
        effective.insert(
            (
                "remote:1".to_string(),
                "sink:speaker|Headphones".to_string(),
            ),
            true,
        );
        // 本机采集不受限制：一份声音可以同时推给两个客户端。
        effective.insert(("capture".to_string(), "remote:2".to_string()), true);
        effective.insert(("capture".to_string(), "remote:3".to_string()), true);
        // 转发给自己不是落地目标。
        effective.insert(("remote:4".to_string(), "remote:4".to_string()), true);

        let routing = build_routing(&sinks, effective);
        assert_eq!(routing.remote.get(&1), Some(&Landing::Sink(0)));
        assert_eq!(routing.labels.get(&1).map(String::as_str), Some("playback"));
        let enabled_for_one: Vec<&str> = routing
            .edges
            .iter()
            .filter(|e| e.from == "remote:1" && e.enabled)
            .map(|e| e.to.as_str())
            .collect();
        assert_eq!(
            enabled_for_one,
            vec!["playback"],
            "landing must be exclusive"
        );
        assert_eq!(routing.remote.get(&4), None);
        assert!(
            !routing
                .edges
                .iter()
                .any(|e| e.from == "remote:4" && e.enabled),
            "forwarding to itself must not be reported as enabled"
        );
        assert_eq!(
            routing.local.get("capture").map(|d| d.clients.len()),
            Some(2),
            "local capture keeps every selected client"
        );
    }

    #[test]
    fn enabling_a_destination_closes_the_others_for_the_same_client() {
        let control = SessionControl::new(Arc::new(AtomicBool::new(false)));
        control.set_forward("remote:1", "playback", true);
        control.set_forward("remote:1", "sink:virtual_mic|CABLE Input", true);
        let enabled: Vec<String> = control
            .forwards()
            .into_iter()
            .filter(|e| e.enabled)
            .map(|e| e.to)
            .collect();
        assert_eq!(enabled, vec!["sink:virtual_mic|CABLE Input"]);
        // 本机采集仍是多选：推给两个客户端两条边都保持打开。
        control.set_forward("capture", "remote:2", true);
        control.set_forward("capture", "remote:3", true);
        let push: Vec<String> = control
            .forwards()
            .into_iter()
            .filter(|e| e.enabled && e.from == "capture")
            .map(|e| e.to)
            .collect();
        assert_eq!(push, vec!["remote:2", "remote:3"]);
    }

    #[test]
    fn volume_defaults_to_unity_and_is_clamped() {
        let control = SessionControl::new(Arc::new(AtomicBool::new(false)));
        assert_eq!(control.client_volume(7), 1.0, "默认是原样（1.0）");
        control.set_client_volume(7, 0.25);
        assert!((control.client_volume(7) - 0.25).abs() < 1e-6);
        // 上下限：不允许负增益（相位反转）也不允许无限放大。
        control.set_client_volume(7, 99.0);
        assert_eq!(control.client_volume(7), 4.0);
        control.set_client_volume(7, -3.0);
        assert_eq!(control.client_volume(7), 0.0);
        control.set_client_volume(7, 1.0);
        assert_eq!(control.client_volume(7), 1.0);
    }

    #[test]
    fn vanished_device_binding_is_detected() {
        // 记录的名字不在列表里 → 必须判定为「绑定变了」（设备掉线）。
        let inputs = vec![("Microphone (USB)".to_string(), true)];
        assert!(device_binding_changed(
            "definitely-not-a-real-capture-device-xyz",
            false,
            &inputs
        ));
        // 记录的就是当前默认设备 → 没变。
        assert!(!device_binding_changed("Microphone (USB)", true, &inputs));
        // 记录的是非默认设备，且默认设备换成了别的 → 视为需要重建（跟随默认设备）。
        let changed = vec![
            ("Microphone (USB)".to_string(), false),
            ("Headset Mic".to_string(), true),
        ];
        assert!(device_binding_changed("Microphone (USB)", true, &changed));
        // 空列表（枚举失败）不应触发重建。
        assert!(!device_binding_changed("Microphone (USB)", true, &[]));
    }

    #[test]
    fn synthetic_aec_route_runs() {
        let cfg = Config {
            session: SessionConfig::default(),
            transport: TransportConfig::default(),
            aec: AecConfig {
                enabled: true,
                ..AecConfig::default()
            },
            routes: vec![RouteConfig {
                name: "mic-aec".into(),
                source: EndpointConfig::Mic { device: None },
                processing: vec![ProcessingConfig::Aec],
                sink: EndpointConfig::Speaker { device: None },
            }],
        };
        let report = run(cfg, "aec", 200);
        assert!(report.routes[0].frames > 0);
    }

    #[test]
    fn stereo_session_works() {
        let cfg = Config {
            session: SessionConfig {
                channels: 2,
                ..SessionConfig::default()
            },
            transport: TransportConfig::default(),
            aec: AecConfig::default(),
            routes: vec![RouteConfig {
                name: "stereo".into(),
                source: EndpointConfig::TestTone {
                    frequency_hz: 440.0,
                    amplitude: 0.2,
                },
                processing: vec![],
                sink: EndpointConfig::Null,
            }],
        };
        let report = run(cfg, "stereo", 120);
        assert!(report.routes[0].frames > 0);
    }

    #[test]
    fn split_capture_and_playback_routes_reach_the_sink() {
        // 新模型下「本机采集 → 网络」与「网络 → 本机播放」是两条独立路由，
        // local→local 的拆分同样要能跑通（源与目的地同名直连）。
        let cfg = Config {
            session: SessionConfig::default(),
            transport: TransportConfig::default(),
            aec: AecConfig::default(),
            routes: vec![RouteConfig {
                name: "monitor".into(),
                source: EndpointConfig::TestTone {
                    frequency_hz: 440.0,
                    amplitude: 0.2,
                },
                processing: vec![],
                sink: EndpointConfig::Null,
            }],
        };
        let report = run(cfg, "monitor", 150);
        assert!(report.routes[0].frames > 0);
        assert!(report.routes[0].level_db > -40.0);
    }
}
