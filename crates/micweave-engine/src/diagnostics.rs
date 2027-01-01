//! 管线诊断：把「采集 → 处理 → 编码 → 发送 → 接收 → 解码 → 播放」每一级的实时指标
//! 聚合成一份结构化的快照。
//!
//! 存在的理由很具体：手机作为客户端时听感断断续续，仅凭「有声音 / 没声音」无法判断
//! 是**采集侧**没拿到数据、**传输侧**丢包断流，还是**播放侧**缓冲欠载。每一级都记录
//! 「速率、耗时分布、队列深度、丢弃量」，三者一比就能定位到某一级：
//!
//! * 采集侧 `realtime_ratio` 明显小于 1、`device_dropped_samples` 增长 → 采集/会话线程被卡；
//! * 采集侧正常但 `receive.gaps_gt_500ms` 增长 → 数据在路上丢了或对端没发；
//! * 接收正常但 `decode.conceal_ratio` 高 → 抖动缓冲把迟到包判成丢失；
//! * 以上都正常而 `playback.underruns` 增长 → 播放设备的缓冲垫不住。
//!
//! 这个模块只在会话线程里被调用（单线程独占），所有字段都是普通计数器，没有锁。

use micweave_core::{AudioFormat, LatencyStats, LatencyTracker};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

/// 一次 tick 超过这个时长就算「慢 tick」：正常 tick 是 2 ms 级，50 ms 已经是 25 帧的量。
pub const SLOW_TICK_MS: f64 = 50.0;
/// 接收侧相邻两包间隔超过这个值算一次断流（20 ms 帧的 25 倍）。
pub const GAP_THRESHOLD_MS: f64 = 500.0;

fn zero_stats() -> LatencyStats {
    LatencyStats {
        count: 0,
        min_ms: 0.0,
        p50_ms: 0.0,
        p95_ms: 0.0,
        p99_ms: 0.0,
        max_ms: 0.0,
        mean_ms: 0.0,
    }
}

/// 空指标（会话还没跑起来时的占位）。
pub fn empty_diagnostics(frame_ms: usize) -> PipelineDiagnostics {
    let stats = || zero_stats();
    PipelineDiagnostics {
        uptime_secs: 0.0,
        window_secs: 0.0,
        frame_ms,
        capture: CaptureDiag {
            enabled: false,
            frames_per_sec: 0.0,
            expected_frames_per_sec: 1000.0 / frame_ms.max(1) as f64,
            realtime_ratio: 0.0,
            enabled_secs: 0.0,
            frames: 0,
            samples: 0,
            read_calls: 0,
            empty_reads: 0,
            read_ms: stats(),
            frame_interval_ms: stats(),
            ring_depth_ms: 0.0,
            device_dropped_samples: 0,
            device_errors: 0,
            open_attempts: 0,
            open_failures: 0,
            open_ms: stats(),
            processing_ms: stats(),
            backlog_dropped_samples: 0,
        },
        send: SendDiag {
            packets: 0,
            bytes: 0,
            packets_per_sec: 0.0,
            encode_ms: stats(),
            queue_dropped: 0,
            link_test_packets: 0,
        },
        receive: ReceiveDiag {
            packets: 0,
            bytes: 0,
            packets_per_sec: 0.0,
            inter_arrival_ms: stats(),
            max_gap_ms: 0.0,
            gaps_gt_500ms: 0,
            queue_dropped: 0,
        },
        decode: DecodeDiag {
            frames: 0,
            frames_per_sec: 0.0,
            normal: 0,
            fec: 0,
            plc: 0,
            conceal_ratio: 0.0,
            decode_ms: stats(),
            jitter_depth_ms: 0.0,
            jitter_target_ms: 0.0,
            jitter_missing: 0,
            jitter_overflows: 0,
            jitter_received: 0,
            jitter_duplicates: 0,
            jitter_late: 0,
            jitter_stale: 0,
            jitter_resyncs: 0,
            jitter_trimmed: 0,
            jitter_pending_packets: 0,
            jitter_head_offset_frames: None,
        },
        playback: PlaybackDiag {
            frames: 0,
            frames_per_sec: 0.0,
            write_ms: stats(),
            ring_depth_ms: 0.0,
            underruns: 0,
            errors: 0,
        },
        loop_stats: LoopDiag {
            ticks: 0,
            ticks_per_sec: 0.0,
            tick_ms: stats(),
            slow_ticks: 0,
            longest_stall_ms: 0.0,
            longest_stall_stage: String::new(),
            status_write_ms: stats(),
            device_probe_ms: stats(),
            registry_lock_ms: stats(),
        },
        verdict: "会话尚未启动".into(),
    }
}

/// 单个阶段的指标快照。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureDiag {
    /// 本端当前是否打开了采集设备。
    pub enabled: bool,
    /// 最近一个状态窗口里的采集帧率（正常应等于 1000 / frame_ms）。
    pub frames_per_sec: f64,
    /// 按当前 `frame_ms` 期望的帧率。
    pub expected_frames_per_sec: f64,
    /// 累计「实际读到的样本 / 采集开启时长应产生的样本」。1.0 = 实时，0.1 = 只跑到十分之一。
    ///
    /// 注意：分母是**采集开启的时长**，不是会话运行时长。会话前 20 s 没开采集、后面才开，
    /// 用「样本数 / 会话时长」算出来的比值会凭空少一截（0.2.7 报告里 117.9 s 音频 ÷ 143.2 s
    /// 会话 = 0.82 就是这么来的），并不代表丢了 18% 的音频。
    pub realtime_ratio: f64,
    /// 采集累计开启了多少秒（上面那个比值的分母）。
    ///
    /// 旧版本写的状态文件里没有这个字段，反序列化时按 0 处理，不要因此报错。
    #[serde(default)]
    pub enabled_secs: f64,
    pub frames: u64,
    pub samples: u64,
    /// 读设备的调用次数与其中「读到 0」的次数（0 多说明设备回调供数不足）。
    pub read_calls: u64,
    pub empty_reads: u64,
    /// 单次读设备的耗时分布（阻塞在这里说明驱动/宿主慢）。
    pub read_ms: LatencyStats,
    /// 相邻两帧的间隔分布：p50 应接近 `frame_ms`，max 远大于它说明成批到达。
    pub frame_interval_ms: LatencyStats,
    /// 设备环形缓冲里还剩多少毫秒没取走（持续偏高 = 会话线程跟不上）。
    pub ring_depth_ms: f64,
    /// 设备回调因缓冲满而丢弃的样本数。
    pub device_dropped_samples: u64,
    pub device_errors: u64,
    pub open_attempts: u64,
    pub open_failures: u64,
    pub open_ms: LatencyStats,
    /// 处理链（AEC 等）每帧耗时。
    pub processing_ms: LatencyStats,
    /// 因为积压过多主动丢弃的最旧样本数（保延迟，不保完整）。
    pub backlog_dropped_samples: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendDiag {
    pub packets: u64,
    pub bytes: u64,
    pub packets_per_sec: f64,
    pub encode_ms: LatencyStats,
    /// 出站队列满导致没发出去的包数。
    pub queue_dropped: u64,
    /// 通讯数据测试额外发出的探测包数。
    pub link_test_packets: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReceiveDiag {
    pub packets: u64,
    pub bytes: u64,
    pub packets_per_sec: f64,
    /// 相邻两包的到达间隔分布。
    pub inter_arrival_ms: LatencyStats,
    pub max_gap_ms: f64,
    /// 超过 [`GAP_THRESHOLD_MS`] 的断流次数。
    pub gaps_gt_500ms: u64,
    /// 入站队列满被网络线程丢掉的包数。
    pub queue_dropped: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecodeDiag {
    pub frames: u64,
    pub frames_per_sec: f64,
    /// 正常解码帧数、FEC 恢复帧数、PLC 补偿帧数。
    pub normal: u64,
    pub fec: u64,
    pub plc: u64,
    /// `(plc + fec) / frames`：补偿占比高说明包没按时到。
    pub conceal_ratio: f64,
    pub decode_ms: LatencyStats,
    /// 抖动缓冲当前深度与目标深度（毫秒）。
    pub jitter_depth_ms: f64,
    pub jitter_target_ms: f64,
    /// 抖动缓冲判定「缺包」的次数与溢出丢弃次数。
    pub jitter_missing: u64,
    pub jitter_overflows: u64,
    /// 抖动缓冲的入队/重复/过期/队首过期/重对齐计数。
    ///
    /// 这组数字是判断「包到底去哪了」的关键：`late`/`stale` 高说明播放头跑在包前面，
    /// `overflows` 高且 `pending` 长期等于容量说明队列被过期包占满，`resyncs` 高说明
    /// 反复脱节（网络抖动超出缓冲能力）。
    pub jitter_received: u64,
    pub jitter_duplicates: u64,
    pub jitter_late: u64,
    pub jitter_stale: u64,
    pub jitter_resyncs: u64,
    /// 队列深度超过目标后被主动裁掉的「最旧」包数（播放头直接跳过，不计缺包）。
    pub jitter_trimmed: u64,
    /// 队列里待播的包数与队首相对播放头的偏移（帧）。
    pub jitter_pending_packets: usize,
    pub jitter_head_offset_frames: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaybackDiag {
    pub frames: u64,
    pub frames_per_sec: f64,
    pub write_ms: LatencyStats,
    /// 播放环形缓冲的深度（毫秒）。
    pub ring_depth_ms: f64,
    /// 硬件回调读空补静音的次数。
    pub underruns: u64,
    pub errors: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoopDiag {
    pub ticks: u64,
    pub ticks_per_sec: f64,
    pub tick_ms: LatencyStats,
    pub slow_ticks: u64,
    pub longest_stall_ms: f64,
    /// 最长的那次卡顿发生在哪一级（`capture-read` / `status-write` / `device-probe` / …）。
    pub longest_stall_stage: String,
    /// 每秒写状态文件（含 JSON 序列化与落盘）的耗时，已移出会话线程，这里记的是提交耗时。
    pub status_write_ms: LatencyStats,
    /// 设备探活（枚举设备的往返耗时，可能阻塞几百毫秒）。
    pub device_probe_ms: LatencyStats,
    /// 每 tick 读取客户端注册表（加锁 + 分配）的耗时。
    pub registry_lock_ms: LatencyStats,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PipelineDiagnostics {
    pub uptime_secs: f64,
    /// 速率类指标的时间窗口（通常 1 s）。
    pub window_secs: f64,
    /// 会话使用的帧长（毫秒）。
    pub frame_ms: usize,
    pub capture: CaptureDiag,
    pub send: SendDiag,
    pub receive: ReceiveDiag,
    pub decode: DecodeDiag,
    pub playback: PlaybackDiag,
    pub loop_stats: LoopDiag,
    /// 中文一句话结论：瓶颈落在哪一级，以及判断依据。
    pub verdict: String,
}

fn tracker() -> LatencyTracker {
    // 4096 个样本足够覆盖几十秒，又不会让状态文件变大。
    LatencyTracker::new(4096)
}

fn ms_since(a: Instant, b: Instant) -> f64 {
    b.saturating_duration_since(a).as_secs_f64() * 1000.0
}

/// 会话线程独占的采集器。
pub struct PipelineProbe {
    started: Instant,
    last_snapshot: Instant,
    // ---- 采集 ----
    capture_enabled_secs: f64,
    capture_frames: u64,
    capture_samples: u64,
    capture_read_calls: u64,
    capture_empty_reads: u64,
    capture_read: LatencyTracker,
    capture_interval: LatencyTracker,
    last_capture_frame: Option<Instant>,
    capture_ring_depth_samples: usize,
    capture_device_dropped: u64,
    capture_device_errors: u64,
    open_attempts: u64,
    open_failures: u64,
    open_time: LatencyTracker,
    processing_time: LatencyTracker,
    backlog_dropped: u64,
    // ---- 发送 ----
    send_packets: u64,
    send_bytes: u64,
    encode_time: LatencyTracker,
    send_queue_dropped: u64,
    link_test_packets: u64,
    // ---- 接收 ----
    recv_packets: u64,
    recv_bytes: u64,
    recv_interval: LatencyTracker,
    last_recv: Option<Instant>,
    recv_max_gap_ms: f64,
    recv_gaps: u64,
    recv_queue_dropped: u64,
    // ---- 解码 ----
    decode_frames: u64,
    decode_normal: u64,
    decode_fec: u64,
    decode_plc: u64,
    decode_time: LatencyTracker,
    jitter_depth_ms: f64,
    jitter_target_ms: f64,
    jitter_missing: u64,
    jitter_overflows: u64,
    jitter_received: u64,
    jitter_duplicates: u64,
    jitter_late: u64,
    jitter_stale: u64,
    jitter_resyncs: u64,
    jitter_trimmed: u64,
    jitter_pending: usize,
    jitter_head_offset: Option<i32>,
    // ---- 播放 ----
    play_frames: u64,
    play_time: LatencyTracker,
    play_ring_depth_ms: f64,
    play_underruns: u64,
    play_errors: u64,
    // ---- 循环 ----
    ticks: u64,
    tick_time: LatencyTracker,
    slow_ticks: u64,
    longest_stall_ms: f64,
    longest_stall_stage: String,
    status_write: LatencyTracker,
    device_probe: LatencyTracker,
    registry_lock: LatencyTracker,
    // ---- 窗口基准 ----
    prev_ticks: u64,
    prev_capture_frames: u64,
    prev_send_packets: u64,
    prev_recv_packets: u64,
    prev_decode_frames: u64,
    prev_play_frames: u64,
    frame_ms: usize,
    channels: u16,
    sample_rate: u32,
}

impl PipelineProbe {
    pub fn new(format: AudioFormat, frame_ms: usize) -> Self {
        let now = Instant::now();
        Self {
            started: now,
            last_snapshot: now,
            capture_enabled_secs: 0.0,
            capture_frames: 0,
            capture_samples: 0,
            capture_read_calls: 0,
            capture_empty_reads: 0,
            capture_read: tracker(),
            capture_interval: tracker(),
            last_capture_frame: None,
            capture_ring_depth_samples: 0,
            capture_device_dropped: 0,
            capture_device_errors: 0,
            open_attempts: 0,
            open_failures: 0,
            open_time: tracker(),
            processing_time: tracker(),
            backlog_dropped: 0,
            send_packets: 0,
            send_bytes: 0,
            encode_time: tracker(),
            send_queue_dropped: 0,
            link_test_packets: 0,
            recv_packets: 0,
            recv_bytes: 0,
            recv_interval: tracker(),
            last_recv: None,
            recv_max_gap_ms: 0.0,
            recv_gaps: 0,
            recv_queue_dropped: 0,
            decode_frames: 0,
            decode_normal: 0,
            decode_fec: 0,
            decode_plc: 0,
            decode_time: tracker(),
            jitter_depth_ms: 0.0,
            jitter_target_ms: 0.0,
            jitter_missing: 0,
            jitter_overflows: 0,
            jitter_received: 0,
            jitter_duplicates: 0,
            jitter_late: 0,
            jitter_stale: 0,
            jitter_resyncs: 0,
            jitter_trimmed: 0,
            jitter_pending: 0,
            jitter_head_offset: None,
            play_frames: 0,
            play_time: tracker(),
            play_ring_depth_ms: 0.0,
            play_underruns: 0,
            play_errors: 0,
            ticks: 0,
            tick_time: tracker(),
            slow_ticks: 0,
            longest_stall_ms: 0.0,
            longest_stall_stage: String::new(),
            status_write: tracker(),
            device_probe: tracker(),
            registry_lock: tracker(),
            prev_ticks: 0,
            prev_capture_frames: 0,
            prev_send_packets: 0,
            prev_recv_packets: 0,
            prev_decode_frames: 0,
            prev_play_frames: 0,
            frame_ms: frame_ms.max(1),
            channels: format.channels.max(1),
            sample_rate: format.sample_rate,
        }
    }

    /// 一个 tick 结束：记录耗时；超过 [`SLOW_TICK_MS`] 时把最慢的那一级记下来。
    pub fn tick(
        &mut self,
        dt: Duration,
        capture_enabled: bool,
        slowest_stage: Option<(&str, f64)>,
    ) {
        let ms = dt.as_secs_f64() * 1000.0;
        self.ticks += 1;
        self.tick_time.push(ms);
        if capture_enabled {
            self.capture_enabled_secs += dt.as_secs_f64();
        }
        if ms >= SLOW_TICK_MS {
            self.slow_ticks += 1;
        }
        if ms > self.longest_stall_ms {
            self.longest_stall_ms = ms;
            // 只有当某一级确实占了这次卡顿的大头时才算它的账；否则是线程被系统调度走了
            // （或 sleep 过冲），再报一个只有 0.3 ms 的阶段只会误导排查。
            self.longest_stall_stage = match slowest_stage {
                Some((name, stage_ms)) if stage_ms >= ms * 0.5 => name.to_string(),
                _ => "external(线程被调度走/失眠)".to_string(),
            };
        }
    }

    pub fn capture_read(&mut self, samples: usize, elapsed: Duration) {
        self.capture_read_calls += 1;
        if samples == 0 {
            self.capture_empty_reads += 1;
        }
        self.capture_read.push(elapsed.as_secs_f64() * 1000.0);
    }

    /// 从采集源凑出一整帧（送进处理链/编码器之前）。
    pub fn capture_frame(&mut self, now: Instant) {
        self.capture_frames += 1;
        if let Some(last) = self.last_capture_frame {
            self.capture_interval.push(ms_since(last, now));
        }
        self.last_capture_frame = Some(now);
    }

    pub fn capture_samples(&mut self, samples: usize) {
        self.capture_samples += samples as u64;
    }

    pub fn capture_backlog(&mut self, ring_samples: usize, dropped_samples: u64, errors: u64) {
        self.capture_ring_depth_samples = ring_samples;
        self.capture_device_dropped = dropped_samples;
        self.capture_device_errors = errors;
    }

    pub fn capture_backlog_dropped(&mut self, samples: usize) {
        self.backlog_dropped += samples as u64;
    }

    pub fn open_attempt(&mut self, ok: bool, elapsed: Duration) {
        self.open_attempts += 1;
        if !ok {
            self.open_failures += 1;
        }
        self.open_time.push(elapsed.as_secs_f64() * 1000.0);
    }

    pub fn processing(&mut self, elapsed: Duration) {
        self.processing_time.push(elapsed.as_secs_f64() * 1000.0);
    }

    pub fn encoded(&mut self, packets: u64, bytes: u64, elapsed: Duration, queue_dropped: u64) {
        self.send_packets += packets;
        self.send_bytes += bytes;
        self.send_queue_dropped = queue_dropped;
        self.encode_time.push(elapsed.as_secs_f64() * 1000.0);
    }

    pub fn link_test_packet(&mut self, bytes: usize) {
        self.link_test_packets += 1;
        self.send_bytes += bytes as u64;
    }

    pub fn received(&mut self, now: Instant, bytes: usize) {
        self.recv_packets += 1;
        self.recv_bytes += bytes as u64;
        if let Some(last) = self.last_recv {
            let gap = ms_since(last, now);
            self.recv_interval.push(gap);
            if gap > self.recv_max_gap_ms {
                self.recv_max_gap_ms = gap;
            }
            if gap > GAP_THRESHOLD_MS {
                self.recv_gaps += 1;
            }
        }
        self.last_recv = Some(now);
    }

    pub fn recv_queue_dropped(&mut self, total: u64) {
        self.recv_queue_dropped = total;
    }

    pub fn decoded(&mut self, frames: u64, normal: u64, fec: u64, plc: u64, elapsed: Duration) {
        self.decode_frames += frames;
        self.decode_normal = self.decode_normal.saturating_add(normal);
        self.decode_fec = self.decode_fec.saturating_add(fec);
        self.decode_plc = self.decode_plc.saturating_add(plc);
        self.decode_time.push(elapsed.as_secs_f64() * 1000.0);
    }

    pub fn jitter(
        &mut self,
        stats: &micweave_transport::JitterStats,
        pending: usize,
        head_offset: Option<i32>,
    ) {
        self.jitter_depth_ms = stats.current_depth_ms;
        self.jitter_target_ms = stats.target_delay_ms;
        self.jitter_missing = stats.missing;
        self.jitter_overflows = stats.overflows;
        self.jitter_received = stats.packets_received;
        self.jitter_duplicates = stats.duplicates;
        self.jitter_late = stats.late;
        self.jitter_stale = stats.stale;
        self.jitter_resyncs = stats.resyncs;
        self.jitter_trimmed = stats.trimmed;
        self.jitter_pending = pending;
        self.jitter_head_offset = head_offset;
    }

    /// `ring_depth_ms` 由播放设备层直接给出毫秒值：设备采样率/声道数与会话格式不同时，
    /// 用样本数换算会把深度算错（常见的是立体声设备把 55 ms 报成 110 ms）。
    pub fn played(&mut self, frames: u64, elapsed: Duration, ring_depth_ms: f64) {
        self.play_frames += frames;
        self.play_time.push(elapsed.as_secs_f64() * 1000.0);
        self.play_ring_depth_ms = ring_depth_ms;
    }

    pub fn playback_health(&mut self, underruns: u64, errors: u64) {
        self.play_underruns = underruns;
        self.play_errors = errors;
    }

    pub fn status_write(&mut self, elapsed: Duration) {
        self.status_write.push(elapsed.as_secs_f64() * 1000.0);
    }

    pub fn device_probe(&mut self, elapsed: Duration) {
        self.device_probe.push(elapsed.as_secs_f64() * 1000.0);
    }

    pub fn registry_lock(&mut self, elapsed: Duration) {
        self.registry_lock.push(elapsed.as_secs_f64() * 1000.0);
    }

    /// 采集侧累计拿到多少秒实际音频（用于判断是否跑满实时）。
    fn captured_audio_secs(&self) -> f64 {
        self.capture_samples as f64 / (self.sample_rate as f64 * self.channels as f64)
    }

    fn samples_to_ms(&self, samples: usize) -> f64 {
        samples as f64 * 1000.0 / (self.sample_rate as f64 * self.channels as f64)
    }

    /// 生成快照。速率类字段按「距上次快照的增量」计算，因此反映的是最近一秒的实时表现。
    pub fn snapshot(&mut self, capture_enabled: bool) -> PipelineDiagnostics {
        let now = Instant::now();
        let window = now
            .saturating_duration_since(self.last_snapshot)
            .as_secs_f64()
            .max(0.05);
        let per_sec = |delta: u64| delta as f64 / window;

        let frames_per_sec = per_sec(self.capture_frames - self.prev_capture_frames);
        let expected_fps = 1000.0 / self.frame_ms as f64;
        let realtime_ratio = if self.capture_enabled_secs > 0.5 {
            self.captured_audio_secs() / self.capture_enabled_secs
        } else {
            0.0
        };
        let conceal = self.decode_fec + self.decode_plc;
        let conceal_ratio = if self.decode_frames > 0 {
            conceal as f64 / self.decode_frames as f64
        } else {
            0.0
        };

        let capture_diag = CaptureDiag {
            enabled: capture_enabled,
            frames_per_sec,
            expected_frames_per_sec: expected_fps,
            realtime_ratio,
            enabled_secs: self.capture_enabled_secs,
            frames: self.capture_frames,
            samples: self.capture_samples,
            read_calls: self.capture_read_calls,
            empty_reads: self.capture_empty_reads,
            read_ms: self.capture_read.stats(),
            frame_interval_ms: self.capture_interval.stats(),
            ring_depth_ms: self.samples_to_ms(self.capture_ring_depth_samples),
            device_dropped_samples: self.capture_device_dropped,
            device_errors: self.capture_device_errors,
            open_attempts: self.open_attempts,
            open_failures: self.open_failures,
            open_ms: self.open_time.stats(),
            processing_ms: self.processing_time.stats(),
            backlog_dropped_samples: self.backlog_dropped,
        };
        let send_diag = SendDiag {
            packets: self.send_packets,
            bytes: self.send_bytes,
            packets_per_sec: per_sec(self.send_packets - self.prev_send_packets),
            encode_ms: self.encode_time.stats(),
            queue_dropped: self.send_queue_dropped,
            link_test_packets: self.link_test_packets,
        };
        let receive_diag = ReceiveDiag {
            packets: self.recv_packets,
            bytes: self.recv_bytes,
            packets_per_sec: per_sec(self.recv_packets - self.prev_recv_packets),
            inter_arrival_ms: self.recv_interval.stats(),
            max_gap_ms: self.recv_max_gap_ms,
            gaps_gt_500ms: self.recv_gaps,
            queue_dropped: self.recv_queue_dropped,
        };
        let decode_diag = DecodeDiag {
            frames: self.decode_frames,
            frames_per_sec: per_sec(self.decode_frames - self.prev_decode_frames),
            normal: self.decode_normal,
            fec: self.decode_fec,
            plc: self.decode_plc,
            conceal_ratio,
            decode_ms: self.decode_time.stats(),
            jitter_depth_ms: self.jitter_depth_ms,
            jitter_target_ms: self.jitter_target_ms,
            jitter_missing: self.jitter_missing,
            jitter_overflows: self.jitter_overflows,
            jitter_received: self.jitter_received,
            jitter_duplicates: self.jitter_duplicates,
            jitter_late: self.jitter_late,
            jitter_stale: self.jitter_stale,
            jitter_resyncs: self.jitter_resyncs,
            jitter_trimmed: self.jitter_trimmed,
            jitter_pending_packets: self.jitter_pending,
            jitter_head_offset_frames: self.jitter_head_offset,
        };
        let playback_diag = PlaybackDiag {
            frames: self.play_frames,
            frames_per_sec: per_sec(self.play_frames - self.prev_play_frames),
            write_ms: self.play_time.stats(),
            ring_depth_ms: self.play_ring_depth_ms,
            underruns: self.play_underruns,
            errors: self.play_errors,
        };
        let loop_diag = LoopDiag {
            ticks: self.ticks,
            ticks_per_sec: per_sec(self.ticks - self.prev_ticks),
            tick_ms: self.tick_time.stats(),
            slow_ticks: self.slow_ticks,
            longest_stall_ms: self.longest_stall_ms,
            longest_stall_stage: self.longest_stall_stage.clone(),
            status_write_ms: self.status_write.stats(),
            device_probe_ms: self.device_probe.stats(),
            registry_lock_ms: self.registry_lock.stats(),
        };

        let verdict = verdict(
            &capture_diag,
            &receive_diag,
            &decode_diag,
            &playback_diag,
            &loop_diag,
            self.frame_ms as f64,
        );

        self.last_snapshot = now;
        self.prev_ticks = self.ticks;
        self.prev_capture_frames = self.capture_frames;
        self.prev_send_packets = self.send_packets;
        self.prev_recv_packets = self.recv_packets;
        self.prev_decode_frames = self.decode_frames;
        self.prev_play_frames = self.play_frames;

        PipelineDiagnostics {
            uptime_secs: self.started.elapsed().as_secs_f64(),
            window_secs: window,
            frame_ms: self.frame_ms,
            capture: capture_diag,
            send: send_diag,
            receive: receive_diag,
            decode: decode_diag,
            playback: playback_diag,
            loop_stats: loop_diag,
            verdict,
        }
    }
}

/// 按「从源头到设备」的顺序判断瓶颈，返回中文结论。
fn verdict(
    capture: &CaptureDiag,
    receive: &ReceiveDiag,
    decode: &DecodeDiag,
    playback: &PlaybackDiag,
    loop_stats: &LoopDiag,
    frame_ms: f64,
) -> String {
    if capture.enabled && capture.frames > 0 {
        if capture.realtime_ratio > 0.0 && capture.realtime_ratio < 0.85 {
            return format!(
                "采集侧欠供：只拿到 {:.0}% 的实时音频（{:.1} 帧/秒，期望 {:.1}），会话线程最长卡顿 {:.0} ms（{}），设备回调已丢弃 {} 个样本",
                capture.realtime_ratio * 100.0,
                capture.frames_per_sec,
                capture.expected_frames_per_sec,
                loop_stats.longest_stall_ms,
                if loop_stats.longest_stall_stage.is_empty() {
                    "unknown"
                } else {
                    &loop_stats.longest_stall_stage
                },
                capture.device_dropped_samples
            );
        }
        if capture.empty_reads > 0 && capture.read_calls > 10 {
            let ratio = capture.empty_reads as f64 / capture.read_calls as f64;
            if ratio > 0.9 && capture.frames_per_sec < capture.expected_frames_per_sec * 0.85 {
                return format!(
                    "采集设备供数不足：{:.0}% 的读取返回 0 样本，实际 {:.1} 帧/秒（期望 {:.1}）；设备错误 {} 次",
                    ratio * 100.0,
                    capture.frames_per_sec,
                    capture.expected_frames_per_sec,
                    capture.device_errors
                );
            }
        }
    }
    if receive.gaps_gt_500ms > 0 || receive.max_gap_ms > GAP_THRESHOLD_MS {
        return format!(
            "传输侧断流：接收最大间隔 {:.0} ms，>{:.0} ms 的断流 {} 次（丢包 {} 帧，抖动缓冲缺包 {} 次）",
            receive.max_gap_ms,
            GAP_THRESHOLD_MS,
            receive.gaps_gt_500ms,
            decode.plc,
            decode.jitter_missing
        );
    }
    if receive.packets > 0 && decode.conceal_ratio > 0.3 {
        return format!(
            "传输丢包/播放头脱节：解码 {:.0}% 的帧靠 FEC/PLC 补出来（正常 {} / FEC {} / PLC {}）；抖动缓冲：入队 {}、重复 {}、过期 {}、队首过期 {}、溢出 {}、裁剪 {}、重对齐 {}，当前队列 {} 包（{:.0} ms）、队首偏移 {} 帧",
            decode.conceal_ratio * 100.0,
            decode.normal,
            decode.fec,
            decode.plc,
            decode.jitter_received,
            decode.jitter_duplicates,
            decode.jitter_late,
            decode.jitter_stale,
            decode.jitter_overflows,
            decode.jitter_trimmed,
            decode.jitter_resyncs,
            decode.jitter_pending_packets,
            decode.jitter_pending_packets as f64 * frame_ms,
            decode
                .jitter_head_offset_frames
                .map(|v| v.to_string())
                .unwrap_or_else(|| "-".into()),
        );
    }
    // 播放设备只是「开着但没人往里写」时，回调读空是正常空闲，不是欠载。
    if playback.underruns > 0 {
        return format!(
            "播放侧欠载：硬件回调读空 {} 次，播放缓冲深度 {:.0} ms（{:.2} 帧/秒）",
            playback.underruns, playback.ring_depth_ms, playback.frames_per_sec
        );
    }
    if loop_stats.slow_ticks > 0 && loop_stats.longest_stall_ms > 200.0 {
        return format!(
            "会话线程被拖慢：{} 次慢 tick，最长 {:.0} ms，发生在 {}；每一级速率暂未受影响",
            loop_stats.slow_ticks,
            loop_stats.longest_stall_ms,
            if loop_stats.longest_stall_stage.is_empty() {
                "unknown"
            } else {
                &loop_stats.longest_stall_stage
            }
        );
    }
    "各级指标正常".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe() -> PipelineProbe {
        PipelineProbe::new(AudioFormat::mono(48_000), 20)
    }

    #[test]
    fn a_healthy_probe_reports_no_bottleneck() {
        let mut p = probe();
        // 1 秒实时：50 帧 × 960 样本，tick 2 ms。
        for _ in 0..500 {
            p.tick(Duration::from_millis(2), true, None);
        }
        for _ in 0..50 {
            p.capture_frame(Instant::now());
            p.capture_samples(960);
            p.capture_backlog(0, 0, 0);
        }
        let snap = p.snapshot(true);
        assert_eq!(snap.verdict, "各级指标正常");
        assert!((snap.capture.realtime_ratio - 1.0).abs() < 0.01);
        assert_eq!(snap.capture.expected_frames_per_sec, 50.0);
    }

    #[test]
    fn a_starved_capture_is_blamed_on_the_capture_side() {
        let mut p = probe();
        for _ in 0..500 {
            p.tick(Duration::from_millis(2), true, None);
        }
        // 一秒只有 5 帧（0.1 秒音频/秒）。
        for _ in 0..5 {
            p.capture_frame(Instant::now());
            p.capture_samples(960);
        }
        p.tick(
            Duration::from_millis(1800),
            true,
            Some(("capture-read", 1800.0)),
        );
        let snap = p.snapshot(true);
        assert!(snap.verdict.contains("采集侧欠供"), "{}", snap.verdict);
        assert!(snap.verdict.contains("capture-read"), "{}", snap.verdict);
        assert!(snap.capture.realtime_ratio < 0.2);
    }

    #[test]
    fn gaps_point_at_the_transport() {
        let mut p = probe();
        let mut now = Instant::now();
        p.received(now, 100);
        now += Duration::from_millis(1600);
        p.received(now, 100);
        // 让采集侧看起来正常，验证结论确实来自接收侧。
        for _ in 0..50 {
            p.capture_frame(Instant::now());
            p.capture_samples(960);
        }
        p.capture_enabled_secs = 1.0;
        let snap = p.snapshot(true);
        assert!(snap.verdict.contains("传输侧断流"), "{}", snap.verdict);
        assert_eq!(snap.receive.gaps_gt_500ms, 1);
    }

    #[test]
    fn heavy_concealment_points_at_packet_loss() {
        let mut p = probe();
        p.decoded(100, 20, 10, 70, Duration::from_micros(300));
        p.received(Instant::now(), 100);
        p.capture_enabled_secs = 1.0;
        p.capture_frame(Instant::now());
        for _ in 0..50 {
            p.capture_samples(960);
        }
        let snap = p.snapshot(true);
        assert!(snap.verdict.contains("传输丢包"), "{}", snap.verdict);
        assert!((snap.decode.conceal_ratio - 0.8).abs() < 1e-9);
    }

    #[test]
    fn playback_underruns_are_reported_last() {
        let mut p = probe();
        p.playback_health(12, 0);
        p.played(50, Duration::from_micros(200), 10.0);
        p.capture_enabled_secs = 1.0;
        for _ in 0..50 {
            p.capture_frame(Instant::now());
            p.capture_samples(960);
        }
        let snap = p.snapshot(true);
        assert!(snap.verdict.contains("播放侧欠载"), "{}", snap.verdict);
        assert!((snap.playback.ring_depth_ms - 10.0).abs() < 0.01);
    }

    #[test]
    fn idle_sink_is_not_reported_as_underrun() {
        let mut p = probe();
        // 设备开着但没有任何源往里写：帧数 0、欠载也不再累计 → 不应把结论指向播放侧。
        p.playback_health(0, 0);
        p.played(0, Duration::from_micros(0), 0.0);
        p.capture_enabled_secs = 1.0;
        for _ in 0..50 {
            p.capture_frame(Instant::now());
            p.capture_samples(960);
        }
        let snap = p.snapshot(true);
        assert!(!snap.verdict.contains("播放侧欠载"), "{}", snap.verdict);
    }

    #[test]
    fn window_rates_reflect_the_last_interval_not_the_total() {
        let mut p = probe();
        for _ in 0..10 {
            p.capture_samples(960);
            p.capture_frame(Instant::now());
        }
        let first = p.snapshot(true);
        assert!(first.capture.frames_per_sec > 0.0);
        // 第二个窗口没有新帧：帧率必须掉到 0，而不是被累计值拉平。
        std::thread::sleep(Duration::from_millis(60));
        let second = p.snapshot(true);
        assert_eq!(second.capture.frames_per_sec, 0.0);
        assert_eq!(second.capture.frames, 10);
    }
}
