//! MicWeave desktop control panel (eframe/egui).
//!
//! 界面按「通话」模型组织：客户端 / 服务端只决定网络角色（connect / listen），与采集方向
//! 无关。连接成功后任意一端都能点「开始采集」把本机声音发给对端，对端自动转为输出（播放
//! 到扬声器或写入虚拟麦克风）。采集开关走 [`SessionHandle::set_capture`]，不重建会话，因此
//! 对端握手不受影响。
//!
//! 顶部横幅一眼可见连接状态（未连接 / 连接中 / 监听中 / 已连接 / 失败）；回声延迟测量走真实
//! 的「本机外放 → 对端麦克风 → 网络回传 → 本机检测」路径（[`SessionHandle::calibrate_via_peer`]），
//! 失败时原样显示引擎给出的中文原因，而不是一个假的 0 ms。
//!
//! 其余部分是设备选择、AEC 后端、状态文件路径和实时状态（帧数、tick 延迟、路由表格）。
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
    AecBackend, AecConfig, Config, EndpointConfig, ProcessingConfig, RouteConfig, RoutePreset,
    SessionConfig, TransportConfig, TransportRole,
};
use micweave_engine::{
    CalibrationOptions, CalibrationReport, NetworkStatus, SessionHandle, SessionOptions, StatusFile,
};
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
            .with_inner_size([980.0, 720.0])
            .with_min_inner_size([680.0, 480.0]),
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

/// 预设说明的 i18n 键：选中某个预设后就在下拉框下方逐条解释它做什么。
fn preset_desc_key(preset: RoutePreset) -> &'static str {
    match preset {
        RoutePreset::MicToVirtualMic => "preset_desc_mic_to_virtual_mic",
        RoutePreset::MicToSpeaker => "preset_desc_mic_to_speaker",
        RoutePreset::SpeakerToVirtualMic => "preset_desc_speaker_to_virtual_mic",
        RoutePreset::SpeakerToSpeaker => "preset_desc_speaker_to_speaker",
        RoutePreset::LocalLoopback => "preset_desc_local_loopback",
        RoutePreset::NetworkToVirtualMic => "preset_desc_network_to_virtual_mic",
    }
}

struct App {
    inputs: Vec<DeviceInfo>,
    outputs: Vec<DeviceInfo>,
    input_sel: usize,
    output_sel: usize,
    /// 「写入虚拟麦克风」时要写入的设备（虚拟设备同样挂在输出设备列表里）。
    virtual_mic_sel: usize,
    write_virtual_mic: bool,
    /// 当前平台是否能用虚拟麦克风（不可用时勾选框置灰并给出说明）。
    virtual_mic_available: bool,
    virtual_mic_detail: String,
    preset_sel: usize,
    aec_enabled: bool,
    aec_delay_ms: f64,
    gpu: bool,
    synthetic: bool,
    peer: String,
    /// `true` = 客户端（连接 `peer`），`false` = 服务端（监听）。只决定网络角色。
    client_mode: bool,
    lang: Lang,
    session: Option<Arc<SessionHandle>>,
    status_path: PathBuf,
    message: Option<String>,
    last_error: Option<String>,
    device_error: Option<String>,
    /// 进行中的回声延迟测量（后台线程跑，逐帧轮询结果）。
    calibration: Option<mpsc::Receiver<Result<CalibrationReport, String>>>,
    /// 最近一次校准报告的可读说明（引擎的 note + 各轮统计）。
    calibration_note: Option<String>,
}

impl App {
    fn new() -> Self {
        let mut app = Self {
            inputs: Vec::new(),
            outputs: Vec::new(),
            input_sel: 0,
            output_sel: 0,
            virtual_mic_sel: 0,
            write_virtual_mic: false,
            virtual_mic_available: false,
            virtual_mic_detail: String::new(),
            preset_sel: 0,
            aec_enabled: false,
            aec_delay_ms: 0.0,
            gpu: false,
            synthetic: false,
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
        };
        app.refresh_devices();
        app.refresh_platform();
        app.apply_preset_defaults();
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
                self.input_sel = self.inputs.iter().position(|d| d.is_default).unwrap_or(0);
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
                if self.virtual_mic_sel >= self.outputs.len() {
                    self.virtual_mic_sel = 0;
                }
            }
            Err(e) => {
                let msg = format!("output devices: {e}");
                self.device_error = Some(match self.device_error.take() {
                    Some(prev) => format!("{prev}; {msg}"),
                    None => msg,
                });
            }
        }
    }

    /// 探测虚拟麦克风可用性：不可用时把勾选框复位，并在界面上说明原因。
    fn refresh_platform(&mut self) {
        let report = micweave_platform::report();
        self.virtual_mic_available = report.virtual_mic_available;
        self.virtual_mic_detail = report.virtual_mic_detail;
        if !self.virtual_mic_available {
            self.write_virtual_mic = false;
        }
    }

    fn selected_input(&self) -> Option<String> {
        self.inputs.get(self.input_sel).map(|d| d.name.clone())
    }

    fn selected_output(&self) -> Option<String> {
        self.outputs.get(self.output_sel).map(|d| d.name.clone())
    }

    fn selected_virtual_mic(&self) -> Option<String> {
        self.outputs
            .get(self.virtual_mic_sel)
            .map(|d| d.name.clone())
    }

    /// 对端声音的去向：虚拟麦克风（勾选且可用）或扬声器。
    fn output_endpoint(&self) -> EndpointConfig {
        if self.write_virtual_mic && self.virtual_mic_available {
            EndpointConfig::VirtualMic {
                device: self.selected_virtual_mic(),
            }
        } else {
            EndpointConfig::Speaker {
                device: self.selected_output(),
            }
        }
    }

    /// 输出端点的设备名（横幅里显示「本机输出到 <设备名>」）。
    fn output_label(&self) -> String {
        match self.output_endpoint() {
            EndpointConfig::VirtualMic { .. } => self
                .selected_virtual_mic()
                .unwrap_or_else(|| self.s("no_output_device")),
            _ => self
                .selected_output()
                .unwrap_or_else(|| self.s("no_output_device")),
        }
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

    /// 会话在跑且网络握手已完成。
    fn connected(&self) -> bool {
        self.status()
            .map(|s| s.running && self.network().map(|n| n.connected).unwrap_or(false))
            .unwrap_or(false)
    }

    /// 对端正在发音频，说明对端在采集。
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
        if self.peer_capturing() {
            let device = self.output_label();
            return (
                self.sf("state_peer_capturing", &[("device", &device)]),
                COLOR_OK,
            );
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

    /// 换预设时套用它声明的默认输出端点（用户随后仍可用勾选框覆盖）。
    fn apply_preset_defaults(&mut self) {
        let route = RoutePreset::ALL[self.preset_sel].to_route(None);
        let wants_virtual_mic = matches!(route.sink, EndpointConfig::VirtualMic { .. });
        self.write_virtual_mic = wants_virtual_mic && self.virtual_mic_available;
    }

    /// 按当前界面状态拼出会话配置。
    ///
    /// 会话固定包含两条路由：`采集设备 → [AEC] → network` 与
    /// `network → 扬声器 / 虚拟麦克风`，两条路由共存，是否真的发送由
    /// `set_capture` 控制，所以「开始采集」不需要重连。
    fn build_config(&self) -> Result<Config, String> {
        let preset = RoutePreset::ALL[self.preset_sel];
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
            ..TransportConfig::default()
        };
        let aec = AecConfig {
            enabled: self.aec_enabled,
            backend: if self.gpu {
                AecBackend::Cuda
            } else {
                AecBackend::Cpu
            },
            delay_ms: self.aec_delay_ms,
            ..AecConfig::default()
        };
        // 采集侧沿用预设声明的源：两个 speaker-to-* 预设采集系统回放，其余采集麦克风。
        let source = match preset {
            RoutePreset::SpeakerToVirtualMic | RoutePreset::SpeakerToSpeaker => {
                EndpointConfig::Loopback { device: None }
            }
            _ => EndpointConfig::Mic {
                device: self.selected_input(),
            },
        };
        let mut capture = RouteConfig {
            name: "capture-to-network".into(),
            source,
            processing: Vec::new(),
            sink: EndpointConfig::Network,
        };
        if self.aec_enabled {
            capture.processing.push(ProcessingConfig::Aec);
        }
        let playback = RouteConfig {
            name: "network-to-output".into(),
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
        let mut opts = SessionOptions::new(cfg, self.status_path.clone());
        opts.synthetic = self.synthetic;
        // 连接成功但双方都没采集时保持静默：默认不把麦克风发出去。
        opts.capture.store(false, Ordering::Relaxed);
        match SessionHandle::spawn(opts) {
            Ok(handle) => {
                handle.set_capture(false);
                self.calibration_note = None;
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

    /// 开始 / 停止本机采集并发送。不重建会话，因此对端握手保持。
    fn toggle_capture(&mut self) {
        let Some(handle) = self.session.clone() else {
            return;
        };
        if !self.connected() {
            self.last_error = Some(self.s("capture_needs_connection"));
            return;
        }
        let next = !handle.capture_enabled();
        if next && self.peer_capturing() {
            self.message = Some(self.s("capture_peer_busy"));
            return;
        }
        handle.set_capture(next);
        self.message = Some(if next {
            self.s("capture_started")
        } else {
            self.s("capture_stopped")
        });
    }

    /// 对端开始采集后本机自动让出采集：一方采集、另一方输出。
    fn sync_capture(&mut self) {
        let peer_capturing = self.peer_capturing();
        let Some(handle) = self.session.clone() else {
            return;
        };
        if peer_capturing && handle.capture_enabled() {
            handle.set_capture(false);
        }
    }

    /// 在后台线程走「本机外放 → 对端麦克风 → 网络回传 → 本机检测」测回声延迟，
    /// 结果写回 `aec.delay_ms`；失败时原样显示引擎的中文原因（不是 0 ms）。
    fn start_calibration(&mut self) {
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
        self.message = None;
        self.last_error = None;
        self.calibration_note = None;
        let opts = CalibrationOptions {
            // 回采来自对端麦克风（网络回传），本机不录音，只从输出设备外放。
            input_device: None,
            output_device: self.selected_output(),
            probe: Duration::from_secs(2),
            tail: Duration::from_millis(400),
            rounds: 3,
            synthetic: false,
            ..CalibrationOptions::default()
        };
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(handle.calibrate_via_peer(&opts).map_err(|e| e.to_string()));
        });
        self.calibration = Some(rx);
        self.message = Some(self.s("calibrating"));
    }

    fn poll_calibration(&mut self) {
        let Some(rx) = &self.calibration else { return };
        match rx.try_recv() {
            Ok(Ok(report)) => {
                self.aec_delay_ms = report.recommended_aec_delay_ms;
                self.calibration_note = Some(format!(
                    "{} {:.1} ms · {} {} · {} {:.2} ms · {} {:.2}\n{}",
                    self.s("echo_delay_result"),
                    report.delay_ms,
                    report.rounds_taken,
                    self.s("rounds_avg"),
                    self.s("spread"),
                    report.delay_spread_ms,
                    self.s("confidence"),
                    report.confidence,
                    report.note
                ));
                self.message = Some(format!(
                    "{} {:.1} ms → aec.delay_ms = {:.1}",
                    self.s("echo_delay_result"),
                    report.delay_ms,
                    report.recommended_aec_delay_ms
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

    fn config_panel(&mut self, ui: &mut egui::Ui) {
        let has_session = self.session.is_some();
        ui.heading(self.s("session"));
        ui.add_space(4.0);

        let presets: Vec<&str> = RoutePreset::ALL.iter().map(|p| p.as_str()).collect();
        let mut preset_sel = self.preset_sel;
        egui::ComboBox::from_label(self.s("route_preset"))
            .selected_text(presets[preset_sel])
            .show_ui(ui, |ui| {
                for (i, name) in presets.iter().enumerate() {
                    ui.selectable_value(&mut preset_sel, i, *name);
                }
            });
        if preset_sel != self.preset_sel {
            self.preset_sel = preset_sel;
            self.apply_preset_defaults();
        }
        // 预设说明：让用户看懂当前选中的预设到底做什么。
        let desc_key = preset_desc_key(RoutePreset::ALL[self.preset_sel]);
        ui.add(egui::Label::new(egui::RichText::new(self.s(desc_key)).small()).wrap());
        ui.add_space(4.0);

        let input_label = self
            .inputs
            .get(self.input_sel)
            .map(|d| d.name.clone())
            .unwrap_or_else(|| self.s("no_input_device"));
        egui::ComboBox::from_label(self.s("input_device"))
            .selected_text(input_label)
            .show_ui(ui, |ui| {
                for (i, d) in self.inputs.iter().enumerate() {
                    ui.selectable_value(&mut self.input_sel, i, &d.name);
                }
            });

        ui.add_space(6.0);
        ui.label(self.s("output_endpoint"));
        let virtual_mic_label = self.s("write_virtual_mic");
        ui.add_enabled(
            self.virtual_mic_available,
            egui::Checkbox::new(&mut self.write_virtual_mic, virtual_mic_label),
        );
        // 虚拟麦克风不可用（手机、缺少第三方驱动的机器）时置灰并说明原因。
        if self.virtual_mic_available {
            ui.label(self.s("virtual_mic_enabled_hint"));
        } else {
            ui.add(
                egui::Label::new(
                    egui::RichText::new(format!(
                        "{}{}",
                        self.s("virtual_mic_unavailable"),
                        self.virtual_mic_detail
                    ))
                    .small()
                    .color(COLOR_HINT),
                )
                .wrap(),
            );
        }

        let output_label = self
            .outputs
            .get(self.output_sel)
            .map(|d| d.name.clone())
            .unwrap_or_else(|| self.s("no_output_device"));
        ui.add_enabled_ui(!self.write_virtual_mic, |ui| {
            egui::ComboBox::from_label(self.s("output_device"))
                .selected_text(output_label)
                .show_ui(ui, |ui| {
                    for (i, d) in self.outputs.iter().enumerate() {
                        ui.selectable_value(&mut self.output_sel, i, &d.name);
                    }
                });
        });

        let virtual_mic_name = self
            .outputs
            .get(self.virtual_mic_sel)
            .map(|d| d.name.clone())
            .unwrap_or_else(|| self.s("no_output_device"));
        ui.add_enabled_ui(self.write_virtual_mic && self.virtual_mic_available, |ui| {
            egui::ComboBox::from_label(self.s("virtual_mic_device"))
                .selected_text(virtual_mic_name)
                .show_ui(ui, |ui| {
                    for (i, d) in self.outputs.iter().enumerate() {
                        ui.selectable_value(&mut self.virtual_mic_sel, i, &d.name);
                    }
                });
        });

        if ui.button(self.s("refresh_devices")).clicked() {
            self.refresh_devices();
            self.refresh_platform();
        }
        if let Some(err) = &self.device_error {
            ui.colored_label(COLOR_ERROR, err);
        }

        ui.add_space(8.0);
        ui.separator();
        ui.heading(self.s("echo_cancellation"));
        let aec_label = self.s("enable_aec");
        ui.checkbox(&mut self.aec_enabled, aec_label);
        let cpu_label = self.s("backend_cpu");
        let gpu_label = self.s("backend_gpu");
        ui.horizontal(|ui| {
            ui.radio_value(&mut self.gpu, false, cpu_label);
            ui.radio_value(&mut self.gpu, true, gpu_label);
        });
        ui.label(self.s("gpu_hint"));
        ui.horizontal(|ui| {
            ui.label(self.s("far_end_delay"));
            ui.add(
                egui::DragValue::new(&mut self.aec_delay_ms)
                    .range(0.0..=1_000.0)
                    .speed(1.0),
            );
        });
        let calibrating = self.calibration.is_some();
        let can_calibrate = !calibrating && self.connected() && self.peer_capturing();
        if ui
            .add_enabled(can_calibrate, egui::Button::new(self.s("measure_delay")))
            .clicked()
        {
            self.start_calibration();
        }
        if !self.connected() {
            ui.colored_label(COLOR_HINT, self.s("measure_locked"));
        } else if !self.peer_capturing() {
            ui.colored_label(COLOR_HINT, self.s("measure_locked_peer"));
        } else {
            ui.add(egui::Label::new(egui::RichText::new(self.s("measure_hint")).small()).wrap());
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
        let synthetic_label = self.s("synthetic");
        ui.checkbox(&mut self.synthetic, synthetic_label);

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
        ui.horizontal(|ui| {
            let capturing = self.capture_on();
            let ready = has_session && self.connected();
            // 对端在采集时禁用「开始采集」，本机只做输出。
            let can_toggle = ready && (capturing || !self.peer_capturing());
            let label = if capturing {
                self.s("capture_stop")
            } else {
                self.s("capture_start")
            };
            if ui
                .add_enabled(can_toggle, egui::Button::new(label))
                .clicked()
            {
                self.toggle_capture();
            }
        });
        if has_session && self.connected() && self.peer_capturing() && !self.capture_on() {
            ui.colored_label(COLOR_HINT, self.s("capture_peer_busy"));
        }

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
        ui.label(format!(
            "{}{}    {}{}",
            self.s("capture_state"),
            if self.capture_on() {
                self.s("on")
            } else {
                self.s("off")
            },
            self.s("peer_capture_state"),
            if self.peer_capturing() {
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
                ui.label(format!("{}{}", self.s("peer_addr"), peer));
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
                // 实时网速：状态每秒刷新一次，这里就是最近一秒的实测吞吐。
                ui.horizontal(|ui| {
                    ui.label(format!(
                        "{}↑ {:.1} kbit/s   ↓ {:.1} kbit/s",
                        self.s("throughput"),
                        net.tx_kbps,
                        net.rx_kbps
                    ));
                    ui.add(
                        egui::ProgressBar::new((net.tx_kbps / 128.0).clamp(0.0, 1.0) as f32)
                            .desired_width(60.0),
                    );
                    ui.add(
                        egui::ProgressBar::new((net.rx_kbps / 128.0).clamp(0.0, 1.0) as f32)
                            .desired_width(60.0),
                    );
                });
                ui.label(format!(
                    "{} ↑ {:.1} KB / ↓ {:.1} KB",
                    self.s("total_bytes"),
                    net.tx_bytes as f64 / 1024.0,
                    net.rx_bytes as f64 / 1024.0
                ));
            }
            None => {
                ui.label(format!("{}{}", self.s("network"), self.s("never")));
            }
        }
        ui.label(format!(
            "{}{} · {} {:.1} ms · {} {:.1} ms · ERLE {}",
            self.s("echo_cancellation"),
            status.aec.backend,
            self.s("aec_delay"),
            status.aec.delay_ms,
            self.s("aec_stage_latency"),
            status.aec.algorithmic_latency_ms,
            status
                .aec
                .erle_db
                .map(|v| format!("{v:.1} dB"))
                .unwrap_or_else(|| "n/a".into())
        ));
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

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.poll_calibration();
        self.sync_capture();
        if self.is_running() || self.calibration.is_some() {
            ui.ctx().request_repaint_after(Duration::from_millis(500));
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
            .default_size(340.0)
            .show(ui, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    self.config_panel(ui);
                });
            });
        egui::CentralPanel::default().show(ui, |ui| {
            self.status_panel(ui);
        });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.disconnect();
    }
}
