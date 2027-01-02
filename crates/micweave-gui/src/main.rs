//! MicWeave desktop control panel (eframe/egui).
//!
//! 界面按「多源 × 多目的地」的通话模型组织：
//!
//! - **本机采集**：选采集源（麦克风 / 系统回放），再勾选这份声音要推给哪些客户端；
//! - **客户端**（服务端才有）：每个已连接客户端一行，显示电平与实时网速，并能独立选择
//!   「这份声音去哪」——本机播放、写入虚拟麦克风，或者转发给另一个客户端；
//! - 客户端自己决定是否播放服务端声音、以及用哪个本机设备播放。
//!
//! 所有开关都通过 [`SessionHandle::set_forward`] 在运行中的会话里即时生效，不重建会话，
//! 因此不会打断客户端握手。回声延迟测量走真实链路（本机外放 → 指定客户端麦克风 → 网络
//! 回传 → 本机检测），失败时原样显示引擎给出的原因。
//!
//! Release 构建链接 `windows_subsystem = "windows"`，双击可执行文件不会弹控制台；诊断信息
//! 写状态文件并走 `tracing`（从控制台启动并设置 `RUST_LOG` 时可见）。

#![cfg_attr(windows, windows_subsystem = "windows")]

mod fonts;
mod i18n;

use eframe::egui;
use i18n::{t, Lang};
use micweave_audio::DeviceInfo;
use micweave_core::{
    AecConfig, Config, EndpointConfig, RouteConfig, SessionConfig, TransportConfig, TransportRole,
};
use micweave_engine::{
    AecStatus, CalibrationOptions, CalibrationReport, ClientId, ClientStatus, ForwardEdge,
    LinkTestOptions, NetworkStatus, SessionHandle, SessionOptions, StatusFile,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc};
use std::time::Duration;

/// 状态横幅配色：灰 = 未连接，橙 = 连接中 / 监听中，绿 = 已连接，红 = 失败。
const COLOR_IDLE: egui::Color32 = egui::Color32::from_rgb(150, 150, 150);
const COLOR_PENDING: egui::Color32 = egui::Color32::from_rgb(214, 138, 0);
const COLOR_OK: egui::Color32 = egui::Color32::from_rgb(46, 160, 90);
const COLOR_ERROR: egui::Color32 = egui::Color32::from_rgb(200, 70, 70);
const COLOR_HINT: egui::Color32 = egui::Color32::from_rgb(160, 135, 60);
/// 客户端握手超时（秒）：超过后仍未连接就按「连接失败」显示红色横幅。
const CONNECT_TIMEOUT_SECS: f64 = 8.0;
/// 本机采集路由名：同时是转发边里的源名字，必须和引擎侧的边保持一致。
const CAPTURE_ROUTE: &str = "capture-to-network";
/// 本机播放路由名：同时是转发边里的目的地名字。
const PLAYBACK_ROUTE: &str = "playback";

fn main() -> eframe::Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .try_init();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1_060.0, 760.0])
            .with_min_inner_size([720.0, 520.0])
            .with_icon(window_icon()),
        ..Default::default()
    };
    eframe::run_native(
        "MicWeave",
        options,
        Box::new(|cc| {
            // 先装中文字体回退，否则切到中文后整屏都是豆腐块。
            match fonts::install_cjk_fallback(&cc.egui_ctx) {
                Some(path) => tracing::info!(font = path, "已加载系统中文字体作为回退"),
                None => tracing::warn!("未找到系统中文字体，中文可能显示为方框"),
            }
            Ok(Box::new(App::new()))
        }),
    )
}

/// 窗口图标（标题栏 / 任务栏 / Alt-Tab）。
///
/// 只把 `.ico` 嵌进 exe 资源是不够的：那管的是资源管理器里的**文件**图标，而运行中的
/// 窗口图标由窗口自己设置——eframe 在没设图标时会自己塞一个「egui 的白 e」，任务栏与
/// 标题栏于是永远显示那个默认图标。图标源和 exe 资源、macOS `.icns`、Android mipmap
/// 用的是同一张 `packaging/icons/micweave.png`，不另画一套。
fn window_icon() -> egui::IconData {
    const ICON_PNG: &[u8] = include_bytes!("../../../packaging/icons/micweave.png");
    match eframe::icon_data::from_png_bytes(ICON_PNG) {
        Ok(icon) => icon,
        Err(e) => {
            tracing::warn!(error = %e, "窗口图标解码失败，沿用默认图标");
            egui::IconData::default()
        }
    }
}

/// 会话监听所用的本地 bind（端口与 `transport.bind` 一致），服务端横幅直接显示端口号。
fn listen_bind() -> String {
    TransportConfig::default().bind
}

fn listen_port() -> String {
    let bind = listen_bind();
    bind.rsplit(':').next().unwrap_or(bind.as_str()).to_string()
}

/// dBFS 电平条：-60 dB 以下视为静音，-60..0 线性映射到 0..1，文字同时给数值。
fn level_meter(ui: &mut egui::Ui, db: f32) {
    let ratio = ((db.clamp(-60.0, 0.0) + 60.0) / 60.0).clamp(0.0, 1.0);
    let text = if db <= -99.0 {
        "-∞ dBFS".to_string()
    } else {
        format!("{db:.1} dBFS")
    };
    ui.add(
        egui::ProgressBar::new(ratio)
            .desired_width(120.0)
            .text(text),
    );
}

/// 一个客户端声音的去向：**三选一** +「暂不输出」，引擎层同样只允许一个目标。
#[derive(Clone, PartialEq, Eq)]
enum DestChoice {
    /// 暂不输出（先连上，暂时不落地）。
    None,
    /// 指定输入设备：写进虚拟声卡的播放端点，从而在系统里成为一个**录音设备（麦克风）**。
    VirtualMic(String),
    /// 指定输出设备：扬声器 / 耳机，本机听。`None` = 走 `playback` 路由（跟随「本机输出」）。
    Speaker(Option<String>),
    /// 转发给另一个客户端：`remote:<id>`。
    Client(ClientId),
}

impl DestChoice {
    fn target(&self) -> Option<String> {
        match self {
            DestChoice::None => None,
            DestChoice::VirtualMic(device) => Some(format!("sink:virtual_mic|{device}")),
            DestChoice::Speaker(Some(device)) => Some(format!("sink:speaker|{device}")),
            DestChoice::Speaker(None) => Some(PLAYBACK_ROUTE.to_string()),
            DestChoice::Client(id) => Some(format!("remote:{id}")),
        }
    }
}

/// 「去向」下拉框里的一行：分组标题或可选项。
///
/// 三种落地方式在设备这一层是同一份列表（程序不检测虚拟声卡，只如实枚举设备），所以用
/// 分组标题把「写进虚拟声卡（成为麦克风）」与「播放到扬声器」分开，用户自己按名字选。
enum DestRow {
    Header(String),
    Choice(DestChoice, String),
}

/// 一个可采集设备：界面里的一行，直接对应一个采集端点。
///
/// 界面上**只有一个下拉框**，麦克风与系统回放（桌面混音）排在同一个列表里——
/// 用户只关心「从哪采」，不需要先选「哪一类」。
#[derive(Clone, PartialEq)]
struct CaptureChoice {
    label: String,
    endpoint: EndpointConfig,
}

struct App {
    inputs: Vec<DeviceInfo>,
    outputs: Vec<DeviceInfo>,
    /// 可采集设备（麦克风 + 系统回放），由 [`App::capture_sel`] 选中。
    capture_devices: Vec<CaptureChoice>,
    capture_sel: usize,
    /// 本机输出设备（扬声器 / 虚拟麦克风共用一份列表）。
    output_sel: usize,
    peer: String,
    /// `true` = 客户端（连接 `peer`），`false` = 服务端（监听）。只决定网络角色。
    client_mode: bool,
    lang: Lang,
    session: Option<Arc<SessionHandle>>,
    status_path: PathBuf,
    message: Option<String>,
    last_error: Option<String>,
    device_error: Option<String>,
    /// 进行中的回声延迟测量：哪个客户端 + 后台线程的结果通道。
    calibration: Option<(ClientId, mpsc::Receiver<Result<CalibrationReport, String>>)>,
    /// 最近一次校准报告的可读说明（引擎的 note + 各轮统计）。
    calibration_note: Option<String>,
    /// 每个客户端测到的回声延迟（毫秒），客户端面板里显示。
    echo_results: HashMap<ClientId, f64>,
    /// 每个客户端选定的 **AEC 参考设备（系统回环）**：`None` = 系统默认播放设备。
    ///
    /// 与「去向」无关：参考是电脑实际放出来的声音，取自这台设备的回环。
    reference_device: HashMap<ClientId, Option<String>>,
    /// 每个客户端的音量（线性增益，1.0 = 原样）。界面上只有一个滑块。
    volumes: HashMap<ClientId, f32>,
    /// 界面上显示的电平（处理后那一路），按帧做指数平滑，避免 10 Hz 的状态看着一格一格跳。
    display_levels: HashMap<ClientId, f32>,
}

impl App {
    fn new() -> Self {
        let mut app = Self {
            inputs: Vec::new(),
            outputs: Vec::new(),
            capture_devices: Vec::new(),
            capture_sel: 0,
            output_sel: 0,
            peer: String::new(),
            client_mode: false,
            lang: Lang::detect(),
            session: None,
            status_path: std::env::temp_dir().join("micweave-gui-status.json"),
            message: None,
            last_error: None,
            device_error: None,
            calibration: None,
            calibration_note: None,
            echo_results: HashMap::new(),
            reference_device: HashMap::new(),
            volumes: HashMap::new(),
            display_levels: HashMap::new(),
        };
        app.refresh_devices();
        app
    }

    /// 取当前语言的文案（返回 `String`，避免与 `&mut self` 字段同时借用）。
    fn s(&self, key: &str) -> String {
        t(self.lang, key).to_string()
    }

    /// 带占位符的文案：`{peer}`、`{port}`、`{device}`、`{reason}` 在这里被替换。
    fn sf(&self, key: &str, args: &[(&str, &str)]) -> String {
        let mut text = self.s(key);
        for (name, value) in args {
            text = text.replace(&format!("{{{name}}}"), value);
        }
        text
    }

    fn refresh_devices(&mut self) {
        self.device_error = None;
        match micweave_audio::list_input_devices() {
            Ok(devices) => {
                self.inputs = devices;
            }
            Err(e) => {
                let prefix = self.s("device_error");
                self.device_error = Some(format!("{prefix} input devices: {e}"));
            }
        }
        match micweave_audio::list_output_devices() {
            Ok(devices) => {
                self.outputs = devices;
                self.output_sel = self.outputs.iter().position(|d| d.is_default).unwrap_or(0);
            }
            Err(e) => {
                let msg = format!("output devices: {e}");
                self.device_error = Some(match self.device_error.take() {
                    Some(prev) => format!("{prev}; {msg}"),
                    None => msg,
                });
            }
        }
        self.rebuild_capture_devices();
    }

    /// 把「麦克风列表 + 系统回放」合并成一个下拉框的数据源。
    ///
    /// 系统回放（WASAPI loopback / PipeWire monitor）在 Windows 上固定采默认渲染端点，
    /// 所以它只占一行；麦克风按设备逐条列出。
    fn rebuild_capture_devices(&mut self) {
        let loopback_label = self.s("source_loopback");
        let mut devices: Vec<CaptureChoice> = self
            .inputs
            .iter()
            .map(|d| CaptureChoice {
                label: d.name.clone(),
                endpoint: EndpointConfig::Mic {
                    device: Some(d.name.clone()),
                },
            })
            .collect();
        devices.push(CaptureChoice {
            label: loopback_label,
            endpoint: EndpointConfig::Loopback { device: None },
        });
        let previous = self
            .capture_devices
            .get(self.capture_sel)
            .map(|c| c.label.clone());
        self.capture_devices = devices;
        self.capture_sel = previous
            .and_then(|label| self.capture_devices.iter().position(|c| c.label == label))
            .unwrap_or_else(|| {
                // 默认选系统默认麦克风，找不到就退回第一项。
                self.inputs.iter().position(|d| d.is_default).unwrap_or(0)
            });
    }

    fn selected_capture(&self) -> EndpointConfig {
        self.capture_devices
            .get(self.capture_sel)
            .map(|c| c.endpoint.clone())
            .unwrap_or(EndpointConfig::Mic { device: None })
    }

    fn selected_output(&self) -> Option<String> {
        self.outputs.get(self.output_sel).map(|d| d.name.clone())
    }

    /// 本机输出端点：设备只枚举一次，写入虚拟声卡时它本身就是「麦克风」。
    fn output_endpoint(&self) -> EndpointConfig {
        EndpointConfig::Speaker {
            device: self.selected_output(),
        }
    }

    /// 输出端点的设备名（横幅与客户端去向里显示「本机输出到 <设备名>」）。
    fn output_label(&self) -> String {
        self.selected_output()
            .unwrap_or_else(|| self.s("no_output_device"))
    }

    fn is_running(&self) -> bool {
        self.session
            .as_ref()
            .map(|s| s.is_running())
            .unwrap_or(false)
    }

    fn status(&self) -> Option<StatusFile> {
        self.session.as_ref().and_then(|s| s.status())
    }

    fn network(&self) -> Option<NetworkStatus> {
        self.status().and_then(|s| s.network)
    }

    /// 会话在跑且至少有一个对端已配对。
    fn connected(&self) -> bool {
        self.status()
            .map(|s| s.running && self.network().map(|n| n.connected).unwrap_or(false))
            .unwrap_or(false)
    }

    /// 任何一个客户端正在发音频，说明对端在采集。
    fn peer_capturing(&self) -> bool {
        self.connected() && self.network().map(|n| n.peer_active).unwrap_or(false)
    }

    fn capture_on(&self) -> bool {
        self.session
            .as_ref()
            .map(|s| s.capture_enabled())
            .unwrap_or(false)
    }

    /// 本会话实际用的网络角色（连接后以状态里的 role 为准，界面单选不再影响它）。
    fn is_client_session(&self) -> bool {
        match self.network() {
            Some(net) => net.role == "connect",
            None => self.client_mode,
        }
    }

    /// 客户端连了超过 [`CONNECT_TIMEOUT_SECS`] 还没握手，基本可以判定连接失败。
    fn connect_failed(&self) -> bool {
        match self.status() {
            Some(status) => {
                !self.connected()
                    && self.is_client_session()
                    && status.uptime_secs > CONNECT_TIMEOUT_SECS
            }
            None => false,
        }
    }

    /// 顶部横幅文案与颜色：一眼看出连接/采集状态。
    fn banner(&self) -> (String, egui::Color32) {
        if let Some(err) = &self.last_error {
            return (self.sf("state_error", &[("reason", err)]), COLOR_ERROR);
        }
        if self.session.is_none() {
            return (self.s("state_idle"), COLOR_IDLE);
        }
        let peer_addr = self
            .network()
            .map(|n| n.peer_addr)
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| self.peer.trim().to_string());
        if self.connect_failed() {
            return (
                self.sf("state_failed", &[("reason", &peer_addr)]),
                COLOR_ERROR,
            );
        }
        if !self.connected() {
            let text = if self.is_client_session() {
                self.sf("state_connecting", &[("peer", &peer_addr)])
            } else {
                self.sf("state_listening", &[("port", &listen_port())])
            };
            return (text, COLOR_PENDING);
        }
        if self.capture_on() {
            return (
                self.sf("state_capturing", &[("peer", &peer_addr)]),
                COLOR_OK,
            );
        }
        (
            self.sf("state_connected_idle", &[("peer", &peer_addr)]),
            COLOR_OK,
        )
    }

    /// 按当前界面状态拼出会话配置。
    ///
    /// 会话固定包含两条路由：「采集源 → 网络」与「网络 → 本机输出」。两条路由共存，
    /// 具体把音频推给哪个客户端、每个客户端的声音去哪，都由客户端面板在运行时决定，
    /// 因此开关目的地不需要重连。
    fn build_config(&self) -> Result<Config, String> {
        let peer = self.peer.trim().to_string();
        if self.client_mode && peer.is_empty() {
            return Err(format!(
                "{} {}",
                self.s("config_invalid"),
                self.s("peer_label")
            ));
        }
        let transport = TransportConfig {
            // 客户端用临时端口：服务端固定监听 47777，同一台机器双开时若客户端也去绑
            // 47777 会直接“端口被占用”（对端地址是通过 peer 指定的，不依赖本端端口）。
            bind: if self.client_mode {
                "0.0.0.0:0".into()
            } else {
                listen_bind()
            },
            peer: if self.client_mode { Some(peer) } else { None },
            role: if self.client_mode {
                TransportRole::Connect
            } else {
                TransportRole::Listen
            },
            // 客户端自报显示名，服务端的客户端面板里能看出是谁。
            client_name: if self.client_mode {
                Some(format!("client-{}", std::process::id()))
            } else {
                None
            },
            ..TransportConfig::default()
        };
        // AEC 只有一个引擎（内置 PFDAF，纯 CPU）且按客户端开关：桌面端不再有总开关，
        // `aec.enabled` 保持默认（false = 新客户端默认不启用）。
        let aec = AecConfig::default();
        let source = self.selected_capture();
        let capture = RouteConfig {
            name: CAPTURE_ROUTE.into(),
            source,
            // AEC 不在路由上：它按客户端运行（参考 = 本机写进该客户端目的地的设备级样本，
            // 近端 = 该客户端上传的音频），每个客户端在「客户端」面板里单独开关，
            // `aec.enabled` 只是新客户端的默认值。
            processing: Vec::new(),
            sink: EndpointConfig::Network,
        };
        let playback = RouteConfig {
            name: PLAYBACK_ROUTE.into(),
            source: EndpointConfig::Network,
            processing: Vec::new(),
            sink: self.output_endpoint(),
        };
        let cfg = Config {
            session: SessionConfig::default(),
            transport,
            aec,
            routes: vec![capture, playback],
        };
        cfg.validate()
            .map_err(|e| format!("{} {e}", self.s("config_invalid")))?;
        Ok(cfg)
    }

    /// 建立会话（只决定网络角色）。连接成功后默认不采集，等用户点「开始采集」。
    fn connect(&mut self) {
        self.message = None;
        self.last_error = None;
        if self.session.is_some() {
            self.message = Some(self.s("session_active"));
            return;
        }
        let cfg = match self.build_config() {
            Ok(cfg) => cfg,
            Err(msg) => {
                self.last_error = Some(msg);
                return;
            }
        };
        let opts = SessionOptions::new(cfg, self.status_path.clone());
        // 连接成功但双方都没采集时保持静默：默认不把麦克风发出去。
        opts.capture.store(false, Ordering::Relaxed);
        match SessionHandle::spawn(opts) {
            Ok(handle) => {
                handle.set_capture(false);
                self.calibration_note = None;
                // 每个客户端的编号在重连后会变，旧的测量结果不再对应任何客户端。
                self.echo_results.clear();
                self.reference_device.clear();
                self.volumes.clear();
                self.display_levels.clear();
                self.message = Some(self.s("session_started"));
                self.session = Some(Arc::new(handle));
            }
            Err(e) => self.last_error = Some(e.to_string()),
        }
    }

    fn disconnect(&mut self) {
        self.calibration = None;
        // 断开后横幅回到「未连接」，旧的报错只保留在左侧面板里没有意义，直接清掉。
        self.last_error = None;
        let Some(handle) = self.session.take() else {
            return;
        };
        match Arc::try_unwrap(handle) {
            Ok(handle) => match handle.shutdown() {
                Ok(report) => {
                    self.message = Some(format!(
                        "{} ({:.1}s, {} {})",
                        self.s("session_stopped"),
                        report.duration_secs,
                        report.routes.len(),
                        self.s("routes_count")
                    ));
                }
                Err(e) => self.last_error = Some(format!("{} {e}", self.s("session_stopped"))),
            },
            // 校准线程还持有句柄：只能请求停止，等它退出时会话一起收尾。
            Err(shared) => {
                shared.stop();
                self.message = Some(self.s("session_stopped"));
            }
        }
    }

    /// 设置本机采集开关（勾选 = 开始采集并发送）。不重建会话，因此客户端握手保持。
    fn set_capture_enabled(&mut self, next: bool) {
        let Some(handle) = self.session.clone() else {
            return;
        };
        if !self.connected() {
            self.last_error = Some(self.s("capture_needs_connection"));
            return;
        }
        if handle.capture_enabled() == next {
            return;
        }
        handle.set_capture(next);
        self.message = Some(if next {
            self.s("capture_started")
        } else {
            self.s("capture_stopped")
        });
    }

    /// 转发边的当前状态（引擎每秒刷新一次，未连上之前按关闭显示）。
    fn edge_enabled(&self, edges: &[ForwardEdge], from: &str, to: &str) -> bool {
        edges
            .iter()
            .find(|e| e.from == from && e.to == to)
            .map(|e| e.enabled)
            .unwrap_or(false)
    }

    fn set_edge(&self, from: &str, to: &str, enabled: bool) {
        if let Some(handle) = self.session.as_ref() {
            handle.set_forward(from, to, enabled);
        }
    }

    /// 某个源当前生效的去向（引擎保证客户端声音最多一个目标）。
    fn current_destination(&self, edges: &[ForwardEdge], from: &str) -> DestChoice {
        let enabled: Vec<&ForwardEdge> = edges
            .iter()
            .filter(|e| e.from == from && e.enabled)
            .collect();
        if enabled.iter().any(|e| e.to == PLAYBACK_ROUTE) {
            return DestChoice::Speaker(None);
        }
        if let Some(edge) = enabled.iter().find(|e| e.to.starts_with("sink:")) {
            if let Some((kind, device)) = edge.to.split_once('|') {
                if device.is_empty() {
                    return DestChoice::None;
                }
                // `sink:virtual_mic|…` = 「指定输入设备」（写进虚拟声卡 → 系统麦克风），
                // `sink:speaker|…` = 「指定输出设备」（扬声器 / 耳机）。
                return if kind == "sink:virtual_mic" {
                    DestChoice::VirtualMic(device.to_string())
                } else {
                    DestChoice::Speaker(Some(device.to_string()))
                };
            }
        }
        if let Some(edge) = enabled.iter().find(|e| e.to.starts_with("remote:")) {
            if let Ok(id) = edge.to.trim_start_matches("remote:").parse() {
                return DestChoice::Client(id);
            }
        }
        DestChoice::None
    }

    /// 切换某个源的去向：先关掉它现有全部目的地，再打开新目的地。
    fn apply_destination(&self, edges: &[ForwardEdge], from: &str, choice: &DestChoice) {
        let Some(handle) = self.session.as_ref() else {
            return;
        };
        for edge in edges.iter().filter(|e| e.from == from && e.enabled) {
            handle.set_forward(from, &edge.to, false);
        }
        if let Some(target) = choice.target() {
            handle.set_forward(from, target.as_str(), true);
        }
    }

    fn dest_label(&self, choice: &DestChoice) -> String {
        match choice {
            DestChoice::None => self.s("dest_none"),
            DestChoice::VirtualMic(device) => {
                format!("{} · {device}", self.s("dest_input_device"))
            }
            DestChoice::Speaker(None) => {
                format!("{} ({})", self.s("dest_local_output"), self.output_label())
            }
            DestChoice::Speaker(Some(device)) => {
                format!("{} · {device}", self.s("dest_output_device"))
            }
            DestChoice::Client(id) => format!("{} #{}", self.s("dest_forward_to"), id),
        }
    }

    /// 客户端「去向」的全部候选：三选一（+ 暂不输出），按落地方式分组。
    fn dest_choices(&self, clients: &[ClientStatus], owner: ClientId) -> Vec<DestRow> {
        let mut rows = vec![DestRow::Choice(DestChoice::None, self.s("dest_none"))];
        // 指定输入设备：写入虚拟声卡的播放端点后，系统里对应的录音端点就成了麦克风。
        // 程序不检测哪一台是虚拟声卡，只把全部输出端点如实列出来让用户自己选。
        rows.push(DestRow::Header(self.s("dest_group_input_device")));
        for device in &self.outputs {
            rows.push(DestRow::Choice(
                DestChoice::VirtualMic(device.name.clone()),
                device.name.clone(),
            ));
        }
        // 指定输出设备：本机听。
        rows.push(DestRow::Header(self.s("dest_group_output_device")));
        rows.push(DestRow::Choice(
            DestChoice::Speaker(None),
            format!("{} ({})", self.s("dest_local_output"), self.output_label()),
        ));
        for device in &self.outputs {
            rows.push(DestRow::Choice(
                DestChoice::Speaker(Some(device.name.clone())),
                device.name.clone(),
            ));
        }
        if clients.iter().any(|other| other.id != owner) {
            rows.push(DestRow::Header(self.s("dest_group_forward")));
        }
        for other in clients {
            if other.id == owner {
                continue;
            }
            rows.push(DestRow::Choice(
                DestChoice::Client(other.id),
                client_label(other),
            ));
        }
        rows
    }

    /// 对**指定客户端**做回声测试：本机用该客户端选定的输出设备外放，
    /// 该客户端麦克风采到后经网络回传，本机检测延迟。每个客户端的回声路径不同，
    /// 所以按钮放在客户端列表里、结果也按客户端分别显示。
    fn start_calibration(&mut self, client: ClientId) {
        if self.calibration.is_some() {
            self.message = Some(self.s("calibration_busy"));
            return;
        }
        let Some(handle) = self.session.clone() else {
            self.last_error = Some(self.s("measure_locked"));
            return;
        };
        if !self.connected() {
            self.last_error = Some(self.s("measure_locked"));
            return;
        }
        if !self.peer_capturing() {
            self.last_error = Some(self.s("measure_locked_peer"));
            return;
        }
        // 该客户端这次测试用的输出设备：跟随它选的参考设备（系统默认 = 本机选的输出）。
        let device = self
            .reference_device
            .get(&client)
            .cloned()
            .flatten()
            .or_else(|| self.selected_output());
        self.message = None;
        self.last_error = None;
        self.calibration_note = None;
        let opts = CalibrationOptions {
            // 回采来自客户端麦克风（网络回传），本机不录音，只从输出设备外放。
            input_device: None,
            output_device: device,
            probe: Duration::from_secs(2),
            tail: Duration::from_millis(400),
            rounds: 3,
            synthetic: false,
            ..CalibrationOptions::default()
        };
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(
                handle
                    .calibrate_with_peer(Some(client), &opts)
                    .map_err(|e| e.to_string()),
            );
        });
        self.calibration = Some((client, rx));
        self.message = Some(self.s("calibrating"));
    }

    /// 把某个客户端自己的远端参考延迟推给正在跑的 AEC。
    ///
    /// 每个客户端的回声路径不同（不同输出设备、不同系统混音延迟），所以这个值按客户端
    /// 存、按客户端应用；会话没在跑时只记住，下次启动用它。
    fn poll_calibration(&mut self) {
        let Some((client, rx)) = self.calibration.as_ref() else {
            return;
        };
        let client = *client;
        match rx.try_recv() {
            Ok(Ok(report)) => {
                self.echo_results.insert(client, report.delay_ms);
                // 「测试回声」的实测值现在**直接作为该客户端 AEC 的初始延迟**下发：
                // 每个客户端的回声路径不同，这个值只对它自己有效。
                if let Some(handle) = self.session.as_ref() {
                    handle.set_client_aec_delay(client, report.delay_ms);
                }
                self.calibration_note = Some(format!(
                    "{} #{} {:.1} ms → {} · {} {} · {} {:.2} ms · {} {:.2} · {} {:.0}% · {} {:.2}\n{}",
                    self.s("echo_result"),
                    client,
                    report.delay_ms,
                    self.s("aec_initial_delay_applied"),
                    report.rounds_taken,
                    self.s("rounds_avg"),
                    self.s("spread"),
                    report.delay_spread_ms,
                    self.s("confidence"),
                    report.confidence,
                    self.s("vote_share"),
                    report.vote_share * 100.0,
                    self.s("peak"),
                    report.peak,
                    report.note
                ));
                self.message = Some(format!(
                    "{} #{} {:.1} ms · {}",
                    self.s("echo_result"),
                    client,
                    report.delay_ms,
                    self.s("aec_initial_delay_applied")
                ));
                self.calibration = None;
            }
            Ok(Err(e)) => {
                self.last_error = Some(e);
                self.calibration = None;
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                self.last_error = Some(self.s("worker_stopped"));
                self.calibration = None;
            }
        }
    }

    /// 左侧面板：本机输出、AEC、传输与连接控制。
    ///
    /// 「采集源」与「开始采集」已经移到右侧「本机采集」区块（见 [`Self::capture_destinations`]），
    /// 这里只留连接相关的配置。
    fn config_panel(&mut self, ui: &mut egui::Ui) {
        let has_session = self.session.is_some();
        ui.heading(self.s("session"));
        ui.add_space(4.0);

        // ---- 本机输出：一份设备列表 + 用途（扬声器 / 虚拟麦克风） ----
        ui.label(self.s("output_endpoint"));
        let output_label = self
            .outputs
            .get(self.output_sel)
            .map(|d| d.name.clone())
            .unwrap_or_else(|| self.s("no_output_device"));
        egui::ComboBox::from_label(self.s("output_device"))
            .selected_text(output_label)
            .show_ui(ui, |ui| {
                for (i, d) in self.outputs.iter().enumerate() {
                    ui.selectable_value(&mut self.output_sel, i, &d.name);
                }
            });
        // 设备只枚举一次：写到虚拟声卡时它本身就是「麦克风」，不再单列一份虚拟麦克风设备。
        ui.add(
            egui::Label::new(egui::RichText::new(self.s("output_endpoint_hint")).small()).wrap(),
        );

        if ui.button(self.s("refresh_devices")).clicked() {
            self.refresh_devices();
        }
        if let Some(err) = &self.device_error {
            ui.colored_label(COLOR_ERROR, err);
        }

        ui.add_space(8.0);
        ui.separator();
        ui.heading(self.s("transport"));
        let role_label = self.s("role");
        let server_label = self.s("role_server");
        let client_label = self.s("role_client");
        // 网络角色与对端地址只在连接前可改：改了要断开重连才生效。
        ui.add_enabled_ui(!has_session, |ui| {
            ui.horizontal(|ui| {
                ui.label(role_label);
                ui.radio_value(&mut self.client_mode, false, server_label);
                ui.radio_value(&mut self.client_mode, true, client_label);
            });
            if self.client_mode {
                ui.label(self.s("peer_label"));
                ui.text_edit_singleline(&mut self.peer);
            } else {
                ui.label(self.s("peer_disabled"));
            }
        });
        ui.add(egui::Label::new(egui::RichText::new(self.s("role_hint")).small()).wrap());
        // 服务端明确显示监听端口；客户端用临时端口（避免与服务端抢端口）。
        if self.client_mode {
            ui.label(format!(
                "{}{}",
                self.s("listen_port_local"),
                self.s("listen_port")
            ));
        } else {
            ui.label(format!(
                "{}{}（{}）",
                self.s("listen_port"),
                listen_port(),
                listen_bind()
            ));
        }

        ui.add_space(12.0);
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!has_session, egui::Button::new(self.s("connect")))
                .clicked()
            {
                self.connect();
            }
            if ui
                .add_enabled(has_session, egui::Button::new(self.s("disconnect")))
                .clicked()
            {
                self.disconnect();
            }
        });

        ui.add_space(8.0);
        if let Some(msg) = &self.message {
            ui.add(egui::Label::new(egui::RichText::new(msg).color(COLOR_OK)).wrap());
        }
        if let Some(err) = &self.last_error {
            ui.add(egui::Label::new(egui::RichText::new(err).color(COLOR_ERROR)).wrap());
        }
        ui.label(format!(
            "{} {}",
            self.s("status_file"),
            self.status_path.display()
        ));
    }

    /// 「本机采集」区块：勾选开关 → 选设备 → （服务端）勾选要推给哪些客户端。
    ///
    /// 顺序就是操作顺序：不勾采集时看不到设备和客户端列表，避免误以为已经在发声音。
    /// 服务端默认不采集；客户端勾选后直接推给服务端，不显示客户端列表。
    fn capture_destinations(
        &mut self,
        ui: &mut egui::Ui,
        edges: &[ForwardEdge],
        clients: &[ClientStatus],
    ) {
        ui.heading(self.s("local_capture"));
        let has_session = self.session.is_some();
        let connected = self.connected();
        let mut capturing = self.capture_on();
        let toggle_label = if capturing {
            self.s("capture_stop")
        } else {
            self.s("capture_start")
        };
        // 勾选 = 开始采集：同一个开关既表示「采不采」也表示「推不推」。
        if ui
            .add_enabled(
                has_session && connected,
                egui::Checkbox::new(&mut capturing, toggle_label),
            )
            .changed()
        {
            self.set_capture_enabled(capturing);
            capturing = self.capture_on();
        }
        if !has_session || !connected {
            ui.colored_label(COLOR_HINT, self.s("capture_needs_connection"));
        }
        // 采集设备在连接前选：设备是会话路由的一部分，改了要重连才生效。
        let device_label = self
            .capture_devices
            .get(self.capture_sel)
            .map(|c| c.label.clone())
            .unwrap_or_else(|| self.s("no_input_device"));
        ui.add_enabled_ui(!has_session, |ui| {
            egui::ComboBox::from_label(self.s("capture_device"))
                .selected_text(device_label)
                .show_ui(ui, |ui| {
                    for (i, choice) in self.capture_devices.iter().enumerate() {
                        ui.selectable_value(&mut self.capture_sel, i, &choice.label);
                    }
                });
        });
        ui.add(egui::Label::new(egui::RichText::new(self.s("capture_device_hint")).small()).wrap());
        if !capturing {
            return;
        }
        if self.is_client_session() {
            ui.add(
                egui::Label::new(
                    egui::RichText::new(self.s("capture_direct_to_server"))
                        .small()
                        .color(COLOR_HINT),
                )
                .wrap(),
            );
            return;
        }
        ui.label(self.s("capture_dest_hint"));
        let mut pending: Vec<(String, bool)> = Vec::new();
        if clients.is_empty() {
            ui.colored_label(COLOR_HINT, self.s("no_clients"));
        }
        for client in clients {
            let to = format!("remote:{}", client.id);
            let mut on = self.edge_enabled(edges, CAPTURE_ROUTE, &to);
            let label = format!("{} {}", self.s("client_label"), client_label(client));
            if ui.checkbox(&mut on, label).changed() {
                pending.push((to, on));
            }
        }
        for (to, on) in pending {
            self.set_edge(CAPTURE_ROUTE, &to, on);
        }
    }

    /// 客户端面板：每个客户端一行，独立选择它的声音去哪。
    fn clients_panel(
        &mut self,
        ui: &mut egui::Ui,
        clients: &[ClientStatus],
        edges: &[ForwardEdge],
        aec: &AecStatus,
    ) {
        ui.heading(self.s("clients"));
        if clients.is_empty() {
            ui.colored_label(COLOR_HINT, self.s("no_clients"));
            return;
        }
        let mut pending: Vec<(String, DestChoice)> = Vec::new();
        // 电平的平滑用真实帧间隔（界面 20 Hz 重绘），不靠状态刷新频率。
        let dt = ui.input(|i| i.stable_dt).clamp(0.001, 0.2);
        for client in clients {
            let from = format!("remote:{}", client.id);
            // 只显示**处理之后**那一路的电平（AEC + 音量之后），原始上行不在这里显示。
            let shown_level = self.smooth_level(client.id, client.processed_level_db, dt);
            egui::Grid::new(format!("client-{from}"))
                .num_columns(3)
                .striped(true)
                .show(ui, |ui| {
                    ui.label(client_label(client));
                    level_meter(ui, shown_level);
                    ui.label(format!(
                        "{}↓ {:.1} kbit/s  {}↑ {:.1} kbit/s",
                        self.s("rate_rx"),
                        client.rx_kbps,
                        self.s("rate_tx"),
                        client.tx_kbps
                    ));
                    ui.end_row();
                });
            // 音量：整个界面只有这一个滑块，作用 = 该客户端处理后那一路的增益。
            let mut percent = self
                .volumes
                .get(&client.id)
                .copied()
                .unwrap_or(1.0)
                .clamp(0.0, 2.0)
                * 100.0;
            ui.horizontal(|ui| {
                ui.label(self.s("volume"));
                let changed = ui
                    .add(
                        egui::Slider::new(&mut percent, 0.0..=200.0)
                            .suffix("%")
                            .fixed_decimals(0),
                    )
                    .changed();
                if changed {
                    let gain = percent / 100.0;
                    self.volumes.insert(client.id, gain);
                    if let Some(handle) = self.session.as_ref() {
                        handle.set_client_volume(client.id, gain);
                    }
                }
            });
            // 每个客户端单选去向：指定输入设备（写进虚拟声卡 → 系统麦克风）/ 指定输出设备 /
            // 转发给另一个客户端，外加「暂不输出」；引擎层同样只保留一个目标。
            let current = self.current_destination(edges, &from);
            let mut chosen = current.clone();
            let choices = self.dest_choices(clients, client.id);
            ui.horizontal(|ui| {
                ui.label(self.s("client_destination"));
                egui::ComboBox::from_id_salt(format!("dest-{from}"))
                    .selected_text(self.dest_label(&current))
                    .show_ui(ui, |ui| {
                        for row in &choices {
                            match row {
                                DestRow::Header(text) => {
                                    ui.add_space(2.0);
                                    ui.label(egui::RichText::new(text).small().color(COLOR_HINT));
                                }
                                DestRow::Choice(choice, label) => {
                                    ui.selectable_value(&mut chosen, choice.clone(), label);
                                }
                            }
                        }
                    });
            });
            if chosen != current {
                pending.push((from.clone(), chosen));
            }
            // ---- 按客户端 AEC：开关 + 参考设备（系统回环） + 自动估计延迟 + ERLE ----
            let aec_status = aec.clients.iter().find(|c| c.id == client.id);
            let mut aec_on = aec_status.map(|c| c.enabled).unwrap_or(false);
            // 当前参考设备：用户显式选过的优先，否则取状态里回显的选择（`None` = 系统默认）。
            let current_ref: Option<String> = match self.reference_device.get(&client.id) {
                Some(device) => device.clone(),
                None => aec_status.and_then(|c| c.reference_selected.clone()),
            };
            ui.horizontal_wrapped(|ui| {
                let toggled = ui
                    .checkbox(&mut aec_on, self.s("client_aec_toggle"))
                    .changed();
                if toggled {
                    if let Some(handle) = self.session.as_ref() {
                        handle.set_client_aec(client.id, aec_on);
                    }
                }
                // 参考设备：**系统回环**（电脑实际放出来的声音），候选 = 系统默认 + 全部输出设备。
                // 与「去向」无关：换它不会改动这个客户端的声音落到哪。
                ui.label(self.s("reference_device"));
                let selected_text = current_ref
                    .clone()
                    .unwrap_or_else(|| self.s("reference_system_default"));
                let mut chosen: Option<Option<String>> = None;
                egui::ComboBox::from_id_salt(format!("ref-dev-{}", client.id))
                    .selected_text(selected_text)
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_label(
                                current_ref.is_none(),
                                self.s("reference_system_default"),
                            )
                            .clicked()
                        {
                            chosen = Some(None);
                        }
                        for device in &self.outputs {
                            let picked = current_ref.as_deref() == Some(device.name.as_str());
                            if ui.selectable_label(picked, &device.name).clicked() {
                                chosen = Some(Some(device.name.clone()));
                            }
                        }
                    });
                if let Some(device) = chosen {
                    self.reference_device.insert(client.id, device.clone());
                    if let Some(handle) = self.session.as_ref() {
                        handle.set_client_aec_reference(client.id, device);
                    }
                }
            });
            // 状态行：为什么还没估计 / 估计值 + ERLE。
            ui.horizontal_wrapped(|ui| match aec_status {
                Some(st) if st.enabled => {
                    if st.reference_frames == 0 {
                        // 参考 = 该客户端选定的系统回环设备。一个样本都没采到就是「没参考」，
                        // 这时 AEC 整条透传：必须直说没处理，并区分「打不开」与「打开了但没声音」。
                        if let Some(err) = st.reference_error.clone() {
                            let text = self.sf("client_aec_reference_error", &[("reason", &err)]);
                            ui.colored_label(COLOR_HINT, text);
                        } else if st.reference_device.is_some() {
                            ui.colored_label(COLOR_HINT, self.s("client_aec_reference_silent"));
                        } else {
                            ui.colored_label(COLOR_HINT, self.s("client_aec_waiting_reference"));
                        }
                    } else if st.hops == 0 {
                        ui.colored_label(COLOR_HINT, self.s("client_aec_waiting_mic"));
                    } else {
                        ui.colored_label(
                            COLOR_OK,
                            format!(
                                "{} {:.1} ms · {} {:.2} · ERLE {}",
                                self.s("far_end_delay"),
                                st.estimated_delay_ms,
                                self.s("confidence"),
                                st.delay_confidence,
                                st.erle_db
                                    .map(|v| format!("{v:.1} dB"))
                                    .unwrap_or_else(|| "n/a".into())
                            ),
                        );
                    }
                    if st.realigning {
                        ui.colored_label(COLOR_PENDING, self.s("client_aec_realigning"));
                    }
                    if let Some(measured) = st.measured_delay_ms {
                        ui.colored_label(
                            COLOR_HINT,
                            format!(
                                "{} {:.1} ms（{}）",
                                self.s("echo_result"),
                                measured,
                                self.s("aec_initial_delay_applied")
                            ),
                        );
                    }
                    ui.label(format!("{} {}", self.s("aec_processed_hops"), st.hops));
                }
                _ => {
                    ui.colored_label(COLOR_HINT, self.s("client_aec_off"));
                }
            });
            // 回声测试：每个客户端一个按钮（每个客户端的回声路径不同，延迟也各不相同）。
            let mut echo_start: Option<ClientId> = None;
            ui.horizontal_wrapped(|ui| {
                let busy = self.calibration.is_some();
                let can_test = !busy && self.peer_capturing();
                if ui
                    .add_enabled(can_test, egui::Button::new(self.s("echo_test")))
                    .clicked()
                {
                    echo_start = Some(client.id);
                }
                if let Some(delay) = self.echo_results.get(&client.id) {
                    ui.colored_label(
                        COLOR_OK,
                        format!("{} {:.1} ms", self.s("echo_result"), delay),
                    );
                }
                if self.calibration.as_ref().map(|(id, _)| *id) == Some(client.id) {
                    ui.colored_label(COLOR_PENDING, self.s("calibrating"));
                }
            });
            ui.add_space(4.0);
            if let Some(id) = echo_start {
                self.start_calibration(id);
            }
        }
        for (from, choice) in pending {
            self.apply_destination(edges, &from, &choice);
        }
        // 已经离开的客户端不再占用电平/音量表。
        self.display_levels
            .retain(|id, _| clients.iter().any(|c| c.id == *id));
        self.volumes
            .retain(|id, _| clients.iter().any(|c| c.id == *id));
        ui.add(egui::Label::new(egui::RichText::new(self.s("client_dest_hint")).small()).wrap());
    }

    /// 电平的显示值：向目标做指数逼近（时间常数约 120 ms）。
    ///
    /// 状态 10 Hz 刷新，直接画会在两次刷新之间「不动 → 跳一格」；这里按界面的真实帧间隔
    /// 平滑，看上去才是连续的电平表。第一次出现直接取目标值，不做从 -∞ 爬上来的假动作。
    fn smooth_level(&mut self, id: ClientId, target: f32, dt: f32) -> f32 {
        let entry = self.display_levels.entry(id).or_insert(target);
        let k = 1.0 - (-dt / 0.12).exp();
        *entry += (target - *entry) * k;
        *entry
    }

    /// 通讯数据测试面板：本端可以发起（发包），对端的逐包记录写在它的运行目录里。
    ///
    /// 一次点击 = 一轮固定包数（默认 1000 包 / 200 pps ≈ 5 s）；轮次进行中按钮禁用，
    /// 所以不会因为连点产生一堆文件。
    fn link_test_panel(&mut self, ui: &mut egui::Ui, status: &StatusFile) {
        ui.heading(self.s("link_test"));
        ui.add(egui::Label::new(egui::RichText::new(self.s("link_test_hint")).small()).wrap());
        let sending = status
            .link_test
            .as_ref()
            .map(|l| l.sending)
            .unwrap_or(false);
        if ui
            .add_enabled(
                self.connected() && !sending,
                egui::Button::new(self.s("link_test_start")),
            )
            .clicked()
        {
            if let Some(handle) = self.session.as_ref() {
                let role = if self.is_client_session() {
                    "client"
                } else {
                    "server"
                };
                let label = format!(
                    "{} {} · micweave {} · {role}",
                    std::env::consts::OS,
                    std::env::consts::ARCH,
                    env!("CARGO_PKG_VERSION")
                );
                handle.start_link_test(LinkTestOptions {
                    label,
                    ..LinkTestOptions::default()
                });
                self.message = Some(self.s("link_test_started"));
            }
        }
        if let Some(link) = status.link_test.as_ref() {
            if link.sending {
                ui.label(format!(
                    "{} #{} {}/{}",
                    self.s("link_test_sending"),
                    link.run,
                    link.sent,
                    link.planned
                ));
            }
            if let Some(path) = &link.path {
                ui.label(format!("{} {path}", self.s("link_test_file")));
            }
            if link.packets > 0 {
                ui.label(format!(
                    "{} {} / {} {}",
                    self.s("link_test_packets"),
                    link.packets,
                    self.s("link_test_received"),
                    link.received
                ));
            }
            if let Some(summary) = &link.summary {
                ui.label(format!(
                    "{} {} · {} {} · {} {} · {} {} · {} {:.2} ms · {} {:.1} ppm",
                    self.s("link_test_lost"),
                    summary.lost,
                    self.s("link_test_corrupt"),
                    summary.corrupt,
                    self.s("link_test_dup"),
                    summary.duplicates,
                    self.s("link_test_reorder"),
                    summary.reordered,
                    self.s("link_test_jitter"),
                    summary.jitter_ms,
                    self.s("link_test_skew"),
                    summary.clock_skew_ppm
                ));
                ui.label(format!(
                    "{} {:.1} / {:.1} / {:.1} ms · {} {:.1} ms",
                    self.s("link_test_delay"),
                    summary.delay_ms_min,
                    summary.delay_ms_mean,
                    summary.delay_ms_max,
                    self.s("link_test_offset"),
                    summary.clock_offset_ms
                ));
            }
        }
    }

    /// 管线诊断面板：七级指标 + 一句话结论 + 一键导出。
    ///
    /// 语音断断续续时，这一屏能直接区分「采集没供上数」「传输断流/丢包」「播放欠载」：
    /// 采集实时比、接收断流次数、PLC 占比、播放欠载次数与各阶段耗时都在这里。
    fn pipeline_panel(&mut self, ui: &mut egui::Ui, status: &StatusFile) {
        ui.heading(self.s("pipeline_diag"));
        let Some(diag) = status.pipeline.as_ref() else {
            ui.label(self.s("no_session"));
            return;
        };
        ui.add(egui::Label::new(egui::RichText::new(&diag.verdict).strong()).wrap());
        ui.label(format!(
            "{} {:.1} fps / {:.1} · {} {:.2} · {} {:.0} ms (p95 {:.0} / max {:.0})",
            self.s("diag_capture"),
            diag.capture.frames_per_sec,
            diag.capture.expected_frames_per_sec,
            self.s("diag_realtime"),
            diag.capture.realtime_ratio,
            self.s("diag_tick"),
            diag.loop_stats.tick_ms.p50_ms,
            diag.loop_stats.tick_ms.p95_ms,
            diag.loop_stats.tick_ms.max_ms
        ));
        ui.label(format!(
            "{} {:.1} pkt/s · {} {:.1} pkt/s · {} {:.0} ms · {} {:.0}%",
            self.s("diag_send"),
            diag.send.packets_per_sec,
            self.s("diag_recv"),
            diag.receive.packets_per_sec,
            self.s("diag_jitter"),
            diag.decode.jitter_depth_ms,
            self.s("diag_conceal"),
            diag.decode.conceal_ratio * 100.0
        ));
        ui.label(format!(
            "{} {:.1} fps · {} {:.0} ms · {} {} · {} {}",
            self.s("diag_playback"),
            diag.playback.frames_per_sec,
            self.s("diag_buffer"),
            diag.playback.ring_depth_ms,
            self.s("diag_underrun"),
            diag.playback.underruns,
            self.s("diag_stall"),
            diag.loop_stats.slow_ticks
        ));
        if ui.button(self.s("diag_export")).clicked() {
            match self.session.as_ref().map(|s| s.export_diagnostics()) {
                Some(Ok(path)) => {
                    self.message = Some(format!("{} {}", self.s("diag_export_ok"), path.display()));
                }
                Some(Err(e)) => {
                    self.last_error = Some(format!("{} {e}", self.s("diag_export_failed")));
                }
                None => {
                    self.last_error = Some(self.s("no_session").to_string());
                }
            }
        }
    }

    /// 「AEC 自检」：把引擎级诊断（自动延迟、ERLE 曲线、双讲/削波）摊在界面上，
    /// 并给一个导出按钮——导出的就是回声消除诊断报告，正文与这里同源。
    fn aec_panel(&mut self, ui: &mut egui::Ui, status: &StatusFile) {
        let aec = &status.aec;
        ui.heading(self.s("aec_selfcheck"));
        ui.label(format!(
            "{} {} · {} {:.1} ms · ERLE {}",
            self.s("echo_cancellation"),
            aec.backend,
            self.s("aec_stage_latency"),
            aec.algorithmic_latency_ms,
            aec.erle_db
                .map(|v| format!("{v:.1} dB"))
                .unwrap_or_else(|| "n/a".into())
        ));
        // 每个客户端一套 AEC（参考 = 该客户端选定的系统回环）：谁没跑、为什么没跑一目了然。
        for client in &aec.clients {
            let state = if client.enabled {
                self.s("aec_on")
            } else {
                self.s("aec_off")
            };
            let measured = client
                .measured_delay_ms
                .map(|v| format!("{v:.1} ms"))
                .unwrap_or_else(|| "-".into());
            ui.label(format!(
                "#{} · {} {} · {} {} · {} {:.1} ms ({:.2}) · ERLE {} · {} {}",
                client.id,
                self.s("echo_cancellation"),
                state,
                self.s("echo_result"),
                measured,
                self.s("aec_est_delay"),
                client.estimated_delay_ms,
                client.delay_confidence,
                client
                    .erle_db
                    .map(|v| format!("{v:.1} dB"))
                    .unwrap_or_else(|| "n/a".into()),
                self.s("aec_processed_hops"),
                client.hops
            ));
            // 参考到底有没有接上：`reference_frames == 0` = 没参考 = 没处理。
            let source = client
                .reference_device
                .as_deref()
                .map(|d| format!("{d}（{} 样本）", client.reference_frames))
                .unwrap_or_else(|| self.s("client_aec_waiting_reference"));
            ui.colored_label(COLOR_HINT, source);
            if client.realigning {
                ui.colored_label(COLOR_PENDING, self.s("client_aec_realigning"));
            }
        }
        match aec.engine.as_ref() {
            Some(engine) => {
                ui.label(format!(
                    "{} {:.1} ms · {} {:.2} · {} {}/{} · {} {:.0} ms（{} × {:.0} ms）",
                    self.s("aec_est_delay"),
                    engine.estimated_delay_ms,
                    self.s("confidence"),
                    engine.delay_confidence,
                    self.s("aec_delay_searches"),
                    engine.delay_searches,
                    engine.delay_updates,
                    self.s("aec_tail"),
                    engine.tail_ms,
                    engine.partitions,
                    engine.frame_ms
                ));
                ui.label(format!(
                    "{} {:.1} dB · {} {:.0}% · {} {:.2} · {} {:.3}%",
                    self.s("aec_erle_filter"),
                    engine.erle_filter_db,
                    self.s("aec_double_talk"),
                    engine.double_talk_ratio * 100.0,
                    self.s("aec_coherence"),
                    engine.coherence,
                    self.s("aec_clip"),
                    engine.far_clip_ratio * 100.0
                ));
                self.erle_curve(ui, &engine.erle_curve_db);
            }
            None => {
                ui.colored_label(COLOR_HINT, self.s("aec_delay_auto_pending"));
            }
        }
        ui.add(egui::Label::new(egui::RichText::new(self.s("aec_selfcheck_hint")).small()).wrap());
        if ui.button(self.s("aec_export")).clicked() {
            match self.session.as_ref().map(|s| s.export_diagnostics()) {
                Some(Ok(path)) => {
                    self.message = Some(format!("{} {}", self.s("diag_export_ok"), path.display()));
                }
                Some(Err(e)) => {
                    self.last_error = Some(format!("{} {e}", self.s("diag_export_failed")));
                }
                None => {
                    self.last_error = Some(self.s("no_session").to_string());
                }
            }
        }
    }

    /// 把 ERLE 曲线画成一条折线：只看趋势（随时间抬高 = 还在收敛），不做坐标轴。
    fn erle_curve(&self, ui: &mut egui::Ui, curve: &[f32]) {
        let curve: Vec<f32> = curve.iter().copied().filter(|v| v.is_finite()).collect();
        ui.label(format!("{}（{} 点）", self.s("aec_curve"), curve.len()));
        if curve.len() < 2 {
            return;
        }
        let (rect, _) = ui.allocate_exact_size(
            egui::vec2(ui.available_width().min(360.0), 60.0),
            egui::Sense::hover(),
        );
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 2.0, ui.visuals().extreme_bg_color);
        let min = curve.iter().copied().fold(f32::INFINITY, f32::min);
        let max = curve.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        let span = (max - min).max(1.0);
        let points: Vec<egui::Pos2> = curve
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let x = rect.left() + rect.width() * i as f32 / (curve.len() - 1) as f32;
                let y = rect.bottom() - rect.height() * ((v - min) / span);
                egui::pos2(x, y)
            })
            .collect();
        painter.add(egui::Shape::line(points, egui::Stroke::new(1.5, COLOR_OK)));
    }

    fn status_panel(&mut self, ui: &mut egui::Ui) {
        ui.heading(self.s("live_status"));
        let Some(status) = self.status() else {
            ui.label(self.s("no_session"));
            return;
        };
        ui.label(format!(
            "session '{}' pid={} {}={} {}{:.1}s",
            status.name,
            status.pid,
            self.s("running"),
            status.running,
            self.s("uptime"),
            status.uptime_secs
        ));
        ui.label(format!(
            "{} {} Hz / {} ch",
            self.s("format"),
            status.session_format.sample_rate,
            status.session_format.channels
        ));
        let clients = status
            .network
            .as_ref()
            .map(|n| n.clients.clone())
            .unwrap_or_default();
        let edges = status.forwards.clone();
        ui.label(format!(
            "{}{}",
            self.s("capture_state"),
            if self.capture_on() {
                self.s("on")
            } else {
                self.s("off")
            }
        ));
        match &status.network {
            Some(net) => {
                ui.label(format!(
                    "{}{}  ({}={})",
                    self.s("listen_addr"),
                    net.local_addr,
                    self.s("role"),
                    net.role
                ));
                // 服务端在对端离开后地址会变成 “waiting”，此时不该再显示一个已经死掉的地址。
                let peer = if net.peer_addr == "waiting" {
                    self.s("waiting_peer")
                } else {
                    net.peer_addr.clone()
                };
                ui.label(format!(
                    "{}{} · {} {}",
                    self.s("peer_addr"),
                    peer,
                    self.s("clients"),
                    net.clients.len()
                ));
                ui.label(format!(
                    "{}{}    {}{}    {}{}",
                    self.s("rx_frames"),
                    net.rx_frames,
                    self.s("last_packet"),
                    match net.last_packet_ms {
                        Some(ms) => format!("{ms:.0}{}", self.s("ms_ago")),
                        None => self.s("never"),
                    },
                    self.s("dropped"),
                    net.dropped_outbound
                ));
                // 实时网速：状态每秒刷新一次，这里就是最近一秒的实测吞吐（只算音频负载）。
                ui.horizontal(|ui| {
                    ui.label(format!(
                        "{}↑ {:.1} kbit/s   {}↓ {:.1} kbit/s",
                        self.s("rate_tx"),
                        net.tx_kbps,
                        self.s("rate_rx"),
                        net.rx_kbps
                    ));
                    ui.add(
                        egui::ProgressBar::new((net.tx_kbps / 256.0).clamp(0.0, 1.0) as f32)
                            .desired_width(60.0),
                    );
                    ui.add(
                        egui::ProgressBar::new((net.rx_kbps / 256.0).clamp(0.0, 1.0) as f32)
                            .desired_width(60.0),
                    );
                });
                ui.label(egui::RichText::new(self.s("payload_note")).small());
                // 出站构成：每条流一行。总速率只有一条数字，看不出这些字节是谁发的；
                // 排查「没开采集却有流量」时这里直接给出种类与去向。
                if !net.tx_streams.is_empty() {
                    ui.label(format!("{}：", self.s("tx_breakdown")));
                    for stream in &net.tx_streams {
                        let kind = self.s(match stream.kind.as_str() {
                            "push" => "kind_push",
                            "forward" => "kind_forward",
                            _ => "kind_linktest",
                        });
                        let targets = if stream.targets.is_empty() {
                            "-".to_string()
                        } else {
                            stream
                                .targets
                                .iter()
                                .map(|id| format!("#{id}"))
                                .collect::<Vec<_>>()
                                .join(",")
                        };
                        ui.label(format!(
                            "    {} · {} · stream {} · {:.1} kbit/s · {} {}",
                            stream.label,
                            kind,
                            stream.stream_id,
                            stream.kbps,
                            self.s("col_targets"),
                            targets
                        ));
                    }
                }
                ui.label(format!(
                    "{} ↑ {:.1} KB / ↓ {:.1} KB",
                    self.s("total_bytes"),
                    net.tx_bytes as f64 / 1024.0,
                    net.rx_bytes as f64 / 1024.0
                ));
                ui.add_space(8.0);
                self.capture_destinations(ui, &edges, &clients);
                ui.add_space(8.0);
                self.clients_panel(ui, &clients, &edges, &status.aec);
            }
            None => {
                ui.label(format!("{}{}", self.s("network"), self.s("never")));
            }
        }
        ui.add_space(8.0);
        ui.separator();
        self.link_test_panel(ui, &status);
        ui.add_space(8.0);
        ui.separator();
        self.pipeline_panel(ui, &status);
        ui.add_space(8.0);
        ui.separator();
        self.aec_panel(ui, &status);
        ui.label(format!(
            "{} p50={:.2} ms  p95={:.2} ms  p99={:.2} ms",
            self.s("tick_latency"),
            status.tick_latency.p50_ms,
            status.tick_latency.p95_ms,
            status.tick_latency.p99_ms
        ));
        ui.add_space(8.0);
        let headers = [
            self.s("col_route"),
            self.s("col_mode"),
            self.s("col_level"),
            self.s("col_frames"),
            self.s("col_underruns"),
            self.s("col_concealed"),
            self.s("col_device"),
        ];
        egui::ScrollArea::vertical().show(ui, |ui| {
            egui::Grid::new("routes")
                .striped(true)
                .num_columns(7)
                .show(ui, |ui| {
                    for h in &headers {
                        ui.strong(h);
                    }
                    ui.end_row();
                    for r in &status.routes {
                        ui.label(&r.name);
                        ui.label(&r.mode);
                        // 电平条 + dBFS 数值：录音路是进 AEC 前的输入电平，播放路是 AEC 之后的回放电平。
                        level_meter(ui, r.level_db);
                        ui.label(r.frames.to_string());
                        ui.label(r.underruns.to_string());
                        ui.label(r.concealed_frames.to_string());
                        ui.label(r.device.clone().unwrap_or_else(|| "-".into()));
                        ui.end_row();
                    }
                });
        });
        ui.add_space(6.0);
        if self.calibration.is_some() {
            ui.colored_label(COLOR_PENDING, self.s("calibrating"));
        }
        if let Some(note) = &self.calibration_note {
            ui.label(self.s("calibration_note"));
            ui.add(egui::Label::new(egui::RichText::new(note).small()).wrap());
        }
    }
}

/// 客户端行的显示名：`#1 phone (192.168.1.7:51234)`。
fn client_label(client: &ClientStatus) -> String {
    let name = client.name.clone().unwrap_or_default();
    if name.is_empty() {
        format!("#{} {}", client.id, client.addr)
    } else {
        format!("#{} {} ({})", client.id, name, client.addr)
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.poll_calibration();
        if self.is_running() || self.calibration.is_some() {
            // 电平/音量要跟手：状态 10 Hz 刷新，界面按 20 Hz 重绘（再靠 `smooth_level` 平滑）。
            ui.ctx().request_repaint_after(Duration::from_millis(50));
        }
        let (banner_text, banner_color) = self.banner();
        egui::Panel::top("title").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading(self.s("app_title"));
                ui.label(format!("v{}", env!("CARGO_PKG_VERSION")));
                ui.separator();
                ui.label(if self.is_running() {
                    self.s("running")
                } else {
                    self.s("stopped")
                });
                ui.separator();
                // 语言切换：按钮显示目标语言，点击即切换。
                let next = self.lang.toggle();
                if ui.button(next.label()).clicked() {
                    self.lang = next;
                }
            });
            // 状态横幅：未连接=灰、连接中/监听中=橙、已连接=绿、失败=红。
            ui.label(
                egui::RichText::new(banner_text)
                    .size(18.0)
                    .strong()
                    .color(banner_color),
            );
            ui.add_space(4.0);
        });
        egui::Panel::left("controls")
            .resizable(true)
            .default_size(360.0)
            .show(ui, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    self.config_panel(ui);
                });
            });
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                self.status_panel(ui);
            });
        });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.disconnect();
    }
}
