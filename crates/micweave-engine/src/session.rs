//! Session orchestrator: builds routes (source → processing chain → sink), drives the
//! realtime pipeline, manages the network bridge and writes status/latency reports.

use crate::io_adapter::{ResamplingSink, ResamplingSource};
use crate::network::{
    spawn_network_bridge, InboundPacket, NetworkBridge, OutboundAudio, OutboundSender,
};
use micweave_aec::{create_engine, validate_aec_format, AecStage, AecTelemetry};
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
use micweave_transport::{FrameType, OpusEncoder, ReceiverPipeline};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkStatus {
    pub local_addr: String,
    pub peer_addr: String,
    /// Role this endpoint played: listen (server) or connect (client).
    pub role: String,
    /// True while a peer is paired, i.e. calibration may be triggered manually.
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
    pub tx_kbps: f64,
    pub rx_kbps: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AecStatus {
    pub enabled: bool,
    pub bypassed: bool,
    /// Backend actually instantiated in the pipeline (`nlms-cpu`, `localvqe-cpu`, …).
    pub backend: String,
    /// Stage latency: resampling round trip plus one AEC hop.
    pub algorithmic_latency_ms: f64,
    /// Reference delay configured for echo time alignment (`aec.delay_ms`).
    pub delay_ms: f64,
    /// Live ERLE estimate in dB once the canceller has processed frames.
    pub erle_db: Option<f32>,
}

/// Live view of the AEC stage created for a route, shared with the status writer.
#[derive(Clone)]
struct AecRuntime {
    backend: String,
    algorithmic_latency_ms: f64,
    delay_ms: f64,
    telemetry: Arc<AecTelemetry>,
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionReport {
    pub name: String,
    pub duration_secs: f64,
    pub routes: Vec<RouteReport>,
    pub tick_latency: LatencyStats,
    pub network: Option<NetworkStatus>,
    pub aec: AecStatus,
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
    /// session, hence the peer handshake survives.
    pub capture: Arc<AtomicBool>,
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
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RouteMode {
    Local,
    NetworkOut,
    NetworkIn,
}

/// Upper bound of source reads per session tick. Audio sources are drained incrementally;
/// this keeps a single tick bounded in memory and CPU time.
const MAX_PULLS_PER_TICK: usize = 4;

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

struct NetSender {
    tx: OutboundSender,
    encoder: OpusEncoder,
    seq: u32,
    timestamp: u64,
    payload: Vec<u8>,
    frame_samples: usize,
    channels: u16,
    byte_counter: u64,
}

impl NetSender {
    fn new(
        tx: OutboundSender,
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
            tx,
            encoder,
            seq: 0,
            timestamp: 0,
            payload: vec![0u8; 1500],
            frame_samples: format.frame_samples(),
            channels: format.channels,
            byte_counter: 0,
        })
    }

    fn send(&mut self, frame: &[f32]) -> Result<()> {
        let n = self.encoder.encode(frame, &mut self.payload)?;
        let ok = self.tx.send(OutboundAudio {
            seq: self.seq,
            timestamp: self.timestamp,
            frame_type: FrameType::Opus,
            payload: self.payload[..n].to_vec(),
        });
        if ok {
            self.byte_counter += n as u64;
        }
        self.seq = self.seq.wrapping_add(1);
        self.timestamp += (self.frame_samples / self.channels as usize) as u64;
        Ok(())
    }
}

struct NetReceiver {
    inbound: Receiver<InboundPacket>,
    pipeline: ReceiverPipeline,
    clock_start: Instant,
    frame_buf: Vec<f32>,
    pub last_packet_ms: f64,
    /// Audio packets received from the peer (used for the `peer_active` status flag).
    pub rx_frames: u64,
}

impl NetReceiver {
    fn new(
        inbound: Receiver<InboundPacket>,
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
            inbound,
            pipeline,
            clock_start: Instant::now(),
            frame_buf: vec![0.0; frame_samples],
            last_packet_ms: 0.0,
            rx_frames: 0,
        })
    }

    fn drain(&mut self, out: &mut Vec<f32>) {
        let now_ms = self.clock_start.elapsed().as_secs_f64() * 1000.0;
        while let Ok(pkt) = self.inbound.try_recv() {
            // 网桥在对端重新握手或离开时推一个 Hello 标记：新流的序号从头开始，
            // 必须复位抖动缓冲，否则新报文都会被判成“过期”而永远放不出来。
            if pkt.frame_type == FrameType::Hello {
                self.pipeline.reset();
                self.last_packet_ms = 0.0;
                self.rx_frames = 0;
                continue;
            }
            if pkt.frame_type == FrameType::Opus {
                self.pipeline
                    .push(pkt.seq, pkt.timestamp, pkt.frame_type, pkt.payload, now_ms);
                self.last_packet_ms = now_ms;
                self.rx_frames += 1;
            }
        }
        while let Some(res) = self.pipeline.pull(now_ms, &mut self.frame_buf) {
            out.extend_from_slice(&self.frame_buf[..res.samples]);
        }
    }

    fn concealed(&self) -> u64 {
        let s = self.pipeline.stats();
        s.plc + s.fec
    }
}

/// How often the session compares the bound devices with the live device list.
const DEVICE_PROBE_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeviceState {
    Ok,
    Degraded,
}

impl DeviceState {
    fn as_str(&self) -> &'static str {
        match self {
            DeviceState::Ok => "ok",
            DeviceState::Degraded => "degraded",
        }
    }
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

struct RouteRunner {
    name: String,
    mode: RouteMode,
    format: AudioFormat,
    frame_samples: usize,
    source: Option<Box<dyn AudioSource>>,
    stages: Vec<Box<dyn ProcessingStage>>,
    sink: Option<Box<dyn AudioSink>>,
    reference: Option<Box<dyn AudioSource>>,
    pending: Vec<f32>,
    read_buf: Vec<f32>,
    ref_buf: Vec<f32>,
    frame_buf: Vec<f32>,
    net_tx: Option<NetSender>,
    net_rx: Option<NetReceiver>,
    frames: u64,
    samples: u64,
    underruns: u64,
    /// Endpoint definitions kept for hot-plug reattachment.
    source_ep: Option<EndpointConfig>,
    sink_ep: Option<EndpointConfig>,
    synthetic: bool,
    source_device: Option<String>,
    source_is_default: bool,
    source_state: DeviceState,
    sink_device: Option<String>,
    sink_is_default: bool,
    sink_state: DeviceState,
    hotplug_events: u64,
    last_device_probe: Instant,
    /// Records peer audio while a calibration measurement is armed.
    tap: Option<Arc<Mutex<crate::calibrate::InboundTap>>>,
    /// Outbound gate: false = drain the microphone but do not transmit.
    capture: Arc<AtomicBool>,
    /// Smoothed level of the last processed frame, dBFS (floor `-100.0`, i.e. digital silence).
    level_db: f32,
}

/// RMS level of one frame in dBFS. `-100.0` is the floor used for digital silence so the UI can
/// draw a bar without special-casing zeros.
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

impl RouteRunner {
    fn tick(&mut self) -> Result<()> {
        self.probe_devices();
        match self.mode {
            RouteMode::Local | RouteMode::NetworkOut => {
                // Pull what the source can supply. The pull count is bounded per tick: a
                // source that is never drained (synthetic tone) would otherwise loop here
                // forever and grow `pending` until the process runs out of memory.
                let fs = self.frame_samples;
                {
                    let Self {
                        source,
                        pending,
                        read_buf,
                        underruns,
                        frames,
                        ..
                    } = self;
                    let source = source.as_mut().expect("local route has a source");
                    let mut pulls = 0usize;
                    loop {
                        if pulls == MAX_PULLS_PER_TICK {
                            break;
                        }
                        let n = source.read(read_buf)?;
                        if n == 0 {
                            // Before the first frame the source simply has not filled its
                            // first buffer yet; that is start-up latency, not an underrun.
                            if *frames > 0 && pending.len() < fs {
                                *underruns += 1;
                            }
                            break;
                        }
                        pulls += 1;
                        pending.extend_from_slice(&read_buf[..n]);
                        if n < read_buf.len() {
                            break;
                        }
                    }
                }
                // Feed far-end reference to stages that need it (AEC).
                {
                    let Self {
                        reference,
                        ref_buf,
                        stages,
                        ..
                    } = self;
                    if let Some(reference) = reference.as_mut() {
                        let mut ref_pulls = 0usize;
                        loop {
                            if ref_pulls == MAX_PULLS_PER_TICK {
                                break;
                            }
                            let n = reference.read(ref_buf)?;
                            if n == 0 {
                                break;
                            }
                            ref_pulls += 1;
                            for stage in stages.iter_mut() {
                                stage.feed_reference(&ref_buf[..n])?;
                            }
                            if n < ref_buf.len() {
                                break;
                            }
                        }
                    }
                }
                let fs = self.frame_samples;
                while self.pending.len() >= fs {
                    self.frame_buf.copy_from_slice(&self.pending[..fs]);
                    self.pending.drain(..fs);
                    // 录音端显示的是「进 AEC 之前」的原始输入电平。
                    let level = rms_dbfs(&self.frame_buf);
                    self.level_db = 0.6 * self.level_db + 0.4 * level;
                    for stage in &mut self.stages {
                        stage.process(&mut self.frame_buf, &self.format)?;
                    }
                    match self.mode {
                        RouteMode::Local => {
                            if let Some(sink) = &mut self.sink {
                                sink.write(&self.frame_buf)?;
                            }
                        }
                        RouteMode::NetworkOut => {
                            if self.capture.load(Ordering::Relaxed) {
                                if let Some(tx) = &mut self.net_tx {
                                    tx.send(&self.frame_buf)?;
                                }
                            }
                        }
                        RouteMode::NetworkIn => {}
                    }
                    self.frames += 1;
                    self.samples += fs as u64;
                }
            }
            RouteMode::NetworkIn => {
                if let Some(rx) = &mut self.net_rx {
                    rx.drain(&mut self.pending);
                }
                let fs = self.frame_samples;
                while self.pending.len() >= fs {
                    self.frame_buf.copy_from_slice(&self.pending[..fs]);
                    self.pending.drain(..fs);
                    for stage in &mut self.stages {
                        stage.process(&mut self.frame_buf, &self.format)?;
                    }
                    // 接收端显示的是「AEC 之后」的回放电平。
                    let level = rms_dbfs(&self.frame_buf);
                    self.level_db = 0.6 * self.level_db + 0.4 * level;
                    if let Some(tap) = &self.tap {
                        if let Ok(mut tap) = tap.lock() {
                            tap.push(&self.frame_buf);
                        }
                    }
                    if let Some(sink) = &mut self.sink {
                        sink.write(&self.frame_buf)?;
                    }
                    self.frames += 1;
                    self.samples += fs as u64;
                }
            }
        }
        Ok(())
    }

    /// Detect device loss / default-device changes and rebuild or degrade the affected leg.
    ///
    /// Synthetic sessions (tests, CI) have no hardware binding and skip the probe entirely.
    fn probe_devices(&mut self) {
        if self.synthetic || self.last_device_probe.elapsed() < DEVICE_PROBE_INTERVAL {
            return;
        }
        self.last_device_probe = Instant::now();

        if let (Some(ep), Some(recorded)) = (self.source_ep.clone(), self.source_device.clone()) {
            if device_binding_changed(&recorded, self.source_is_default, true) {
                match build_source(&ep, self.format, false, &self.name) {
                    Ok(opened) => {
                        if self.source_state == DeviceState::Degraded {
                            tracing::info!(route = %self.name, device = ?opened.device, "capture device reattached");
                        }
                        self.source = Some(opened.source);
                        self.source_device = opened.device;
                        self.source_is_default = opened.is_default;
                        self.source_state = DeviceState::Ok;
                        self.hotplug_events += 1;
                    }
                    Err(e) => {
                        if self.source_state == DeviceState::Ok {
                            self.source_state = DeviceState::Degraded;
                            self.hotplug_events += 1;
                            self.source = Some(paced(Box::new(SilenceSource::new(self.format))));
                            tracing::warn!(route = %self.name, device = %recorded, error = %e, "capture device lost; route degraded to silence");
                        }
                    }
                }
            }
        }

        if let (Some(ep), Some(recorded)) = (self.sink_ep.clone(), self.sink_device.clone()) {
            if device_binding_changed(&recorded, self.sink_is_default, false) {
                match build_sink(&ep, self.format, false, &self.name) {
                    Ok(opened) => {
                        if self.sink_state == DeviceState::Degraded {
                            tracing::info!(route = %self.name, device = ?opened.device, "playback device reattached");
                        }
                        self.sink = Some(opened.sink);
                        self.sink_device = opened.device;
                        self.sink_is_default = opened.is_default;
                        self.sink_state = DeviceState::Ok;
                        self.hotplug_events += 1;
                    }
                    Err(e) => {
                        if self.sink_state == DeviceState::Ok {
                            self.sink_state = DeviceState::Degraded;
                            self.hotplug_events += 1;
                            self.sink = Some(Box::new(NullSink::new(self.format)));
                            tracing::warn!(route = %self.name, device = %recorded, error = %e, "playback device lost; route degraded to null sink");
                        }
                    }
                }
            }
        }
    }

    fn report(&self) -> RouteReport {
        let state = if self.source_state == DeviceState::Degraded
            || self.sink_state == DeviceState::Degraded
        {
            DeviceState::Degraded
        } else {
            DeviceState::Ok
        };
        RouteReport {
            name: self.name.clone(),
            mode: self.mode.as_str().to_string(),
            frames: self.frames,
            samples: self.samples,
            underruns: self.underruns,
            concealed_frames: self.net_rx.as_ref().map(|r| r.concealed()).unwrap_or(0),
            device: self
                .source_device
                .clone()
                .or_else(|| self.sink_device.clone()),
            device_state: state.as_str().to_string(),
            hotplug_events: self.hotplug_events,
            level_db: self.level_db,
        }
    }
}

/// Whether a bound device disappeared or is no longer the system default.
///
/// Enumeration failures are treated as "unchanged" so a transient probe error never tears
/// down a working stream.
fn device_binding_changed(recorded: &str, is_default: bool, input: bool) -> bool {
    let devices = if input {
        list_input_devices()
    } else {
        list_output_devices()
    };
    let Ok(devices) = devices else { return false };
    if !devices.iter().any(|d| d.name == recorded) {
        return true;
    }
    if is_default {
        if let Some(current) = devices.iter().find(|d| d.is_default) {
            return current.name != recorded;
        }
    }
    false
}

/// Processing chain built for one route, plus the AEC runtime view when the route has AEC.
type BuiltStages = (Vec<Box<dyn ProcessingStage>>, Option<AecRuntime>);

fn build_stages(
    cfg: &Config,
    route: &micweave_core::RouteConfig,
    format: AudioFormat,
) -> Result<BuiltStages> {
    let mut stages: Vec<Box<dyn ProcessingStage>> = Vec::new();
    let mut aec: Option<AecRuntime> = None;
    for p in &route.processing {
        match p {
            ProcessingConfig::Aec => {
                validate_aec_format(&format)?;
                let engine = create_engine(&cfg.aec)?;
                let telemetry = Arc::new(AecTelemetry::new());
                let stage = AecStage::with_options(
                    format,
                    engine,
                    cfg.aec.bypass,
                    cfg.aec.delay_ms,
                    telemetry.clone(),
                )?;
                aec = Some(AecRuntime {
                    backend: stage.backend_name().to_string(),
                    algorithmic_latency_ms: stage.algorithmic_latency_ms(),
                    delay_ms: stage.reference_delay_ms(),
                    telemetry,
                });
                stages.push(Box::new(stage));
            }
            ProcessingConfig::Resample { target_rate } => {
                if let Some(rate) = target_rate {
                    if *rate != format.sample_rate {
                        return Err(Error::Unsupported(format!(
                            "route '{}': route-level resample to {rate} Hz differs from session rate {} Hz; set session.sample_rate instead (device format adapters handle hardware conversion)",
                            route.name, format.sample_rate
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
                    "route '{}': drift compensation is controlled by the resampler ratio inside the network receiver; remove the explicit stage",
                    route.name
                )));
            }
        }
    }
    Ok((stages, aec))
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
                let _ = device;
                let source: Box<dyn AudioSource> = Box::new(WasapiLoopbackSource::open_default()?);
                Ok(OpenedSource {
                    source: adapt_source(source, format)?,
                    device: None,
                    is_default: true,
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

fn open_reference(
    cfg: &Config,
    route: &micweave_core::RouteConfig,
    synthetic: bool,
) -> Result<Option<Box<dyn AudioSource>>> {
    let has_aec = route
        .processing
        .iter()
        .any(|p| matches!(p, ProcessingConfig::Aec));
    if !has_aec || synthetic || !cfg.aec.use_loopback_reference {
        return Ok(None);
    }
    if !matches!(route.source, EndpointConfig::Mic { .. }) {
        return Ok(None);
    }
    #[cfg(target_os = "windows")]
    {
        match WasapiLoopbackSource::open_default() {
            Ok(src) => Ok(Some(Box::new(src))),
            Err(e) => {
                tracing::warn!(error = %e, "WASAPI loopback reference unavailable; AEC will run without far-end reference");
                Ok(None)
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        match micweave_platform::linux_loopback::PipewireMonitorSource::open(None) {
            Ok(src) => Ok(Some(Box::new(src))),
            Err(e) => {
                tracing::warn!(error = %e, "PipeWire monitor reference unavailable; AEC will run without far-end reference");
                Ok(None)
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        let name = micweave_platform::macos::device_name(2);
        if !input_device_present(&name) {
            tracing::warn!(
                device = %name,
                "BlackHole input device not found; AEC will run without far-end reference"
            );
            return Ok(None);
        }
        match CpalSource::open_by_name(&name) {
            Ok(src) => Ok(Some(Box::new(src))),
            Err(e) => {
                tracing::warn!(error = %e, "BlackHole reference unavailable; AEC will run without far-end reference");
                Ok(None)
            }
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        tracing::warn!("system loopback reference capture is not wired for this platform; AEC will run without far-end reference");
        Ok(None)
    }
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
            erle_db: None,
        },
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
}

impl RateSampler {
    fn sample(&mut self, bridge: Option<&NetworkBridge>) -> (f64, f64) {
        let now = Instant::now();
        let (tx, rx) = bridge
            .map(|b| (b.counters.tx_bytes(), b.counters.rx_bytes()))
            .unwrap_or((0, 0));
        if let Some(last_at) = self.last_at {
            let secs = now.duration_since(last_at).as_secs_f64();
            if secs > 0.05 {
                self.tx_kbps = tx.saturating_sub(self.last_tx) as f64 * 8.0 / 1000.0 / secs;
                self.rx_kbps = rx.saturating_sub(self.last_rx) as f64 * 8.0 / 1000.0 / secs;
            }
        }
        self.last_at = Some(now);
        self.last_tx = tx;
        self.last_rx = rx;
        (self.tx_kbps, self.rx_kbps)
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
    let network_status = bridge.as_ref().map(|b| NetworkStatus {
        local_addr: b.local_addr.to_string(),
        peer_addr: b.peer_display(),
        role: b.role.to_string(),
        connected: b.peer_connected(),
        dropped_outbound: b.dropped_outbound.load(Ordering::Relaxed),
        rx_frames: 0,
        last_packet_ms: None,
        peer_active: false,
        tx_bytes: 0,
        rx_bytes: 0,
        tx_kbps: 0.0,
        rx_kbps: 0.0,
    });

    let mut runners: Vec<RouteRunner> = Vec::new();
    let mut inbound_taken = false;
    let mut aec_runtime: Option<AecRuntime> = None;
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
        let (stages, route_aec) = build_stages(cfg, route, format)?;
        if aec_runtime.is_none() {
            aec_runtime = route_aec;
        }
        let reference = if matches!(mode, RouteMode::Local | RouteMode::NetworkOut) {
            open_reference(cfg, route, opts.synthetic)?
        } else {
            None
        };
        let opened_source = if matches!(mode, RouteMode::Local | RouteMode::NetworkOut) {
            Some(build_source(
                &route.source,
                format,
                opts.synthetic,
                &route.name,
            )?)
        } else {
            None
        };
        let opened_sink = if matches!(mode, RouteMode::Local | RouteMode::NetworkIn) {
            Some(build_sink(
                &route.sink,
                format,
                opts.synthetic,
                &route.name,
            )?)
        } else {
            None
        };
        let net_tx = if mode == RouteMode::NetworkOut {
            let bridge = bridge.as_ref().expect("network bridge not initialised");
            Some(NetSender::new(
                bridge.outbound.clone(),
                format,
                cfg.session.frame_ms,
                cfg.transport.bitrate_bps,
                cfg.transport.fec,
            )?)
        } else {
            None
        };
        let net_rx = if mode == RouteMode::NetworkIn {
            if inbound_taken {
                return Err(Error::InvalidConfig(
                    "multiple network-source routes are not supported in one session".into(),
                ));
            }
            inbound_taken = true;
            let rx = bridge
                .as_mut()
                .ok_or_else(|| Error::Transport("network bridge not initialised".into()))?
                .inbound
                .take()
                .ok_or_else(|| {
                    Error::InvalidConfig("network inbound stream already claimed".into())
                })?;
            Some(NetReceiver::new(
                rx,
                format,
                cfg.session.frame_ms,
                cfg.transport.jitter_target_ms,
                cfg.transport.fec,
            )?)
        } else {
            None
        };

        let buf_len = 2048.max(frame_samples) / format.channels as usize * format.channels as usize;
        let (source, source_device, source_is_default) = match opened_source {
            Some(opened) => (Some(opened.source), opened.device, opened.is_default),
            None => (None, None, false),
        };
        let (sink, sink_device, sink_is_default) = match opened_sink {
            Some(opened) => (Some(opened.sink), opened.device, opened.is_default),
            None => (None, None, false),
        };
        runners.push(RouteRunner {
            name: route.name.clone(),
            mode,
            format,
            frame_samples,
            source,
            stages,
            sink,
            reference,
            pending: Vec::with_capacity(frame_samples * 4),
            read_buf: vec![0.0; buf_len],
            ref_buf: vec![0.0; buf_len],
            frame_buf: vec![0.0; frame_samples],
            net_tx,
            net_rx,
            frames: 0,
            samples: 0,
            underruns: 0,
            source_ep: Some(route.source.clone()),
            sink_ep: Some(route.sink.clone()),
            synthetic: opts.synthetic,
            source_device,
            source_is_default,
            source_state: DeviceState::Ok,
            sink_device,
            sink_is_default,
            sink_state: DeviceState::Ok,
            hotplug_events: 0,
            last_device_probe: Instant::now(),
            tap: opts.inbound_tap.clone(),
            capture: opts.capture.clone(),
            level_db: -100.0,
        });
    }

    let build_aec_status = || AecStatus {
        enabled: cfg.aec.enabled,
        bypassed: cfg.aec.bypass,
        backend: match (&aec_runtime, cfg.aec.enabled) {
            (Some(rt), _) => rt.backend.clone(),
            (None, true) => "configured (no route uses aec)".into(),
            (None, false) => "disabled".into(),
        },
        algorithmic_latency_ms: aec_runtime
            .as_ref()
            .map(|rt| rt.algorithmic_latency_ms)
            .unwrap_or(0.0),
        delay_ms: aec_runtime
            .as_ref()
            .map(|rt| rt.delay_ms)
            .unwrap_or(cfg.aec.delay_ms),
        erle_db: aec_runtime.as_ref().and_then(|rt| rt.telemetry.erle_db()),
    };

    let mut tracker = LatencyTracker::new(16_384);
    let session_start = Instant::now();
    let mut last_status_write = Instant::now();
    let status_path = opts.status_path.clone();
    let status_name = cfg.session.name.clone();

    let make_status = |running: bool,
                       runners: &[RouteRunner],
                       tick: &LatencyStats,
                       elapsed: Duration,
                       net: &Option<NetworkStatus>| StatusFile {
        pid: std::process::id(),
        name: status_name.clone(),
        running,
        started_at_unix,
        uptime_secs: elapsed.as_secs_f64(),
        session_format: format,
        routes: runners.iter().map(|r| r.report()).collect(),
        tick_latency: *tick,
        network: net.clone(),
        aec: build_aec_status(),
    };

    // Peer liveness comes from the network-in route, so it has to be sampled per status write
    // instead of once at startup. The peer address and throughput come from the bridge, which
    // is what lets a listener report "waiting" after its client left and re-paired.
    let net_snapshot = |base: &Option<NetworkStatus>,
                        runners: &[RouteRunner],
                        bridge: Option<&NetworkBridge>,
                        rates: (f64, f64)|
     -> Option<NetworkStatus> {
        base.as_ref().map(|n| {
            let rx = runners.iter().find_map(|r| r.net_rx.as_ref());
            let (tx_bytes, rx_bytes) = bridge
                .map(|b| (b.counters.tx_bytes(), b.counters.rx_bytes()))
                .unwrap_or((0, 0));
            NetworkStatus {
                connected: bridge.map(|b| b.peer_connected()).unwrap_or(false),
                peer_addr: bridge
                    .map(|b| b.peer_display())
                    .unwrap_or_else(|| n.peer_addr.clone()),
                rx_frames: rx.map(|r| r.rx_frames).unwrap_or(0),
                last_packet_ms: rx.filter(|r| r.rx_frames > 0).map(|r| r.last_packet_ms),
                peer_active: rx
                    .map(|r| r.rx_frames > 0 && r.last_packet_ms < 1000.0)
                    .unwrap_or(false),
                tx_bytes,
                rx_bytes,
                tx_kbps: rates.0,
                rx_kbps: rates.1,
                ..n.clone()
            }
        })
    };

    // Throughput is a delta over the status interval: instantaneous kbit/s per direction.
    let mut rate_sampler = RateSampler::default();

    let tick_period = Duration::from_millis(2);
    loop {
        let tick_started = Instant::now();
        for runner in &mut runners {
            runner.tick()?;
        }
        tracker.push(tick_started.elapsed().as_secs_f64() * 1000.0);

        let elapsed = session_start.elapsed();
        if opts.stop.load(Ordering::Relaxed) || opts.duration.map(|d| elapsed >= d).unwrap_or(false)
        {
            break;
        }
        if last_status_write.elapsed() >= Duration::from_secs(1) {
            last_status_write = Instant::now();
            let rates = rate_sampler.sample(bridge.as_ref());
            let net = net_snapshot(&network_status, &runners, bridge.as_ref(), rates);
            let status = make_status(true, &runners, &tracker.stats(), elapsed, &net);
            publish_status(&status_path, opts.status_sink.as_ref(), &status);
        }
        let spent = tick_started.elapsed();
        if spent < tick_period {
            sleep_precise(tick_period - spent);
        }
    }

    let elapsed = session_start.elapsed();
    let routes: Vec<RouteReport> = runners.iter().map(|r| r.report()).collect();
    let tick_latency = tracker.stats();
    let final_rates = rate_sampler.sample(bridge.as_ref());
    let mut net_final = net_snapshot(&network_status, &runners, bridge.as_ref(), final_rates);
    if let Some(net) = &mut net_final {
        net.connected = false;
        net.peer_active = false;
        net.last_packet_ms = None;
    }
    let final_status = StatusFile {
        pid: std::process::id(),
        name: cfg.session.name.clone(),
        running: false,
        started_at_unix,
        uptime_secs: elapsed.as_secs_f64(),
        session_format: format,
        routes: routes.clone(),
        tick_latency,
        network: net_final.clone(),
        aec: build_aec_status(),
    };
    publish_status(&opts.status_path, opts.status_sink.as_ref(), &final_status);

    Ok(SessionReport {
        name: cfg.session.name.clone(),
        duration_secs: elapsed.as_secs_f64(),
        routes,
        tick_latency,
        network: net_final,
        aec: build_aec_status(),
    })
}

/// Write the status file and mirror it into the in-memory sink (if any).
fn publish_status(path: &PathBuf, sink: Option<&Arc<Mutex<StatusFile>>>, status: &StatusFile) {
    if let Ok(json) = serde_json::to_string_pretty(status) {
        let _ = std::fs::write(path, json);
    }
    if let Some(sink) = sink {
        if let Ok(mut guard) = sink.lock() {
            *guard = status.clone();
        }
    }
}

/// A session running on its own thread, controlled by an embedder (FFI, GUI, tests).
pub struct SessionHandle {
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<StatusFile>>,
    tap: Arc<Mutex<crate::calibrate::InboundTap>>,
    capture: Arc<AtomicBool>,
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
                erle_db: None,
            },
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
            error,
            join: Some(join),
        })
    }

    /// Fatal error that ended the session thread (handshake timeout, device failure, …).
    pub fn last_error(&self) -> Option<String> {
        self.error.lock().ok().and_then(|e| e.clone())
    }

    /// Start/stop transmitting the local microphone ("开始采集" toggle).
    pub fn set_capture(&self, enabled: bool) {
        self.capture.store(enabled, Ordering::Relaxed);
    }

    /// Whether outbound capture is currently enabled.
    pub fn capture_enabled(&self) -> bool {
        self.capture.load(Ordering::Relaxed)
    }

    /// Echo-delay calibration over the live call: play the probe locally, detect it in the audio
    /// the peer keeps sending back. Requires the peer to be capturing.
    pub fn calibrate_via_peer(
        &self,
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
        crate::calibrate::run_remote_calibration(self.tap.clone(), opts)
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
    use micweave_core::{AecConfig, RouteConfig, SessionConfig, TransportConfig};
    use std::sync::atomic::AtomicBool;

    fn temp_status(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("micweave-test-{}-{name}.json", std::process::id()))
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

    #[test]
    fn vanished_device_binding_is_detected() {
        // Unknown names can never be present, so both legs must report a binding change.
        assert!(device_binding_changed(
            "definitely-not-a-real-capture-device-xyz",
            false,
            true
        ));
        assert!(device_binding_changed(
            "definitely-not-a-real-playback-device-xyz",
            false,
            false
        ));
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
        let report = run_session(SessionOptions {
            config: cfg,
            synthetic: true,
            duration: Some(Duration::from_millis(200)),
            status_path: temp_status("aec"),
            stop: Arc::new(AtomicBool::new(false)),
            status_sink: None,
            inbound_tap: None,
            capture: Arc::new(AtomicBool::new(true)),
        })
        .unwrap();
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
        let report = run_session(SessionOptions {
            config: cfg,
            synthetic: true,
            duration: Some(Duration::from_millis(120)),
            status_path: temp_status("stereo"),
            stop: Arc::new(AtomicBool::new(false)),
            status_sink: None,
            inbound_tap: None,
            capture: Arc::new(AtomicBool::new(true)),
        })
        .unwrap();
        assert!(report.routes[0].frames > 0);
    }
}
