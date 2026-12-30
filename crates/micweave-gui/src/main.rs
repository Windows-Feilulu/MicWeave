//! MicWeave desktop control panel (eframe/egui).
//!
//! Minimal UI over the engine's [`SessionHandle`]: choose a route preset, pick the transport
//! role (client/server), bind input/output devices, toggle AEC and the CPU/GPU backend, start
//! and stop a session and watch its live status (frames, underruns, tick latency, network
//! endpoints, AEC backend).
//!
//! The window is intentionally thin: everything it does maps onto the same config schema and
//! engine entry points the CLI uses, so behaviour cannot drift between front-ends.
//!
//! Release builds are linked with `windows_subsystem = "windows"` so double-clicking the
//! executable does not open a console window; diagnostics go to the session status file and to
//! `tracing` (visible when the binary is started from a console with `RUST_LOG`).

#![cfg_attr(windows, windows_subsystem = "windows")]

mod fonts;
mod i18n;

use eframe::egui;
use i18n::{t, Lang};
use micweave_audio::DeviceInfo;
use micweave_core::{AecBackend, AecConfig, EndpointConfig, TransportRole};
use micweave_engine::{
    run_calibration, CalibrationOptions, CalibrationReport, SessionHandle, SessionOptions,
    StatusFile,
};
use std::path::PathBuf;
use std::time::Duration;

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
            .with_inner_size([900.0, 660.0])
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

struct App {
    inputs: Vec<DeviceInfo>,
    outputs: Vec<DeviceInfo>,
    input_sel: usize,
    output_sel: usize,
    preset_sel: usize,
    aec_enabled: bool,
    aec_delay_ms: f64,
    gpu: bool,
    synthetic: bool,
    peer: String,
    /// `true` = client (connect to `peer`), `false` = server (listen). Both work on every OS.
    client_mode: bool,
    lang: Lang,
    session: Option<SessionHandle>,
    status_path: PathBuf,
    message: Option<String>,
    last_error: Option<String>,
    device_error: Option<String>,
    /// In-flight echo-delay measurement (runs on a worker thread, polled each frame).
    calibration: Option<std::sync::mpsc::Receiver<Result<CalibrationReport, String>>>,
}

impl App {
    fn new() -> Self {
        let mut app = Self {
            inputs: Vec::new(),
            outputs: Vec::new(),
            input_sel: 0,
            output_sel: 0,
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
        };
        app.refresh_devices();
        app
    }

    /// 取当前语言的文案（返回 `String`，避免与 `&mut self` 字段同时借用）。
    fn s(&self, key: &str) -> String {
        t(self.lang, key).to_string()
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

    fn selected_input(&self) -> Option<String> {
        self.inputs.get(self.input_sel).map(|d| d.name.clone())
    }

    fn selected_output(&self) -> Option<String> {
        self.outputs.get(self.output_sel).map(|d| d.name.clone())
    }

    fn is_running(&self) -> bool {
        self.session
            .as_ref()
            .map(|s| s.is_running())
            .unwrap_or(false)
    }

    /// True once the session runs and its network peer (if any) finished the handshake.
    /// Echo calibration is only offered in that state: the far-end reference it aligns
    /// against only exists on a live connection.
    fn connected(&self) -> bool {
        match self.status() {
            Some(status) => {
                status.running && status.network.as_ref().map(|n| n.connected).unwrap_or(true)
            }
            None => false,
        }
    }

    fn start(&mut self) {
        self.message = None;
        self.last_error = None;
        if self.session.is_some() {
            self.message = Some(self.s("session_active"));
            return;
        }
        let preset = micweave_core::route::RoutePreset::ALL[self.preset_sel];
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
        let peer = if self.client_mode {
            match self.peer.trim() {
                "" => None,
                p => Some(p.to_string()),
            }
        } else {
            None
        };
        if self.client_mode && peer.is_none() {
            let prefix = self.s("config_invalid");
            self.last_error = Some(format!("{prefix} {}", self.s("peer_label")));
            return;
        }
        let mut cfg = match micweave_core::config_from_presets(&[preset.as_str()], peer, aec) {
            Ok(cfg) => cfg,
            Err(e) => {
                self.last_error = Some(e.to_string());
                return;
            }
        };
        cfg.transport.role = if self.client_mode {
            TransportRole::Connect
        } else {
            TransportRole::Listen
        };
        // Bind the device selections to the endpoints the preset actually uses.
        let input_name = self.selected_input();
        let output_name = self.selected_output();
        for route in &mut cfg.routes {
            match &mut route.source {
                EndpointConfig::Mic { device } => *device = input_name.clone(),
                EndpointConfig::Loopback { device } => *device = None,
                _ => {}
            }
            if let EndpointConfig::Speaker { device } = &mut route.sink {
                *device = output_name.clone();
            }
        }
        if self.aec_enabled {
            micweave_core::route::enable_aec_on_capture_routes(&mut cfg);
        }
        if let Err(e) = cfg.validate() {
            let prefix = self.s("config_invalid");
            self.last_error = Some(format!("{prefix} {e}"));
            return;
        }
        let mut opts = SessionOptions::new(cfg, self.status_path.clone());
        opts.synthetic = self.synthetic;
        match SessionHandle::spawn(opts) {
            Ok(handle) => {
                let routes = handle.status().map(|s| s.routes.len()).unwrap_or(0);
                self.message = Some(format!(
                    "{} '{}' ({} {})",
                    self.s("session_started"),
                    preset.as_str(),
                    routes,
                    self.s("routes_count")
                ));
                self.session = Some(handle);
            }
            Err(e) => self.last_error = Some(e.to_string()),
        }
    }

    fn stop(&mut self) {
        if let Some(handle) = self.session.take() {
            match handle.shutdown() {
                Ok(report) => {
                    self.message = Some(format!(
                        "{} ({:.1}s, {} {})",
                        self.s("session_stopped"),
                        report.duration_secs,
                        report.routes.len(),
                        self.s("routes_count")
                    ));
                }
                Err(e) => self.last_error = Some(format!("stop: {e}")),
            }
        }
    }

    fn status(&self) -> Option<StatusFile> {
        self.session.as_ref().and_then(|s| s.status())
    }

    /// Measure the loudspeaker→microphone echo delay on a worker thread and apply the result
    /// to `aec.delay_ms`. Three rounds are averaged so a single stray click cannot skew the
    /// value; the measurement is only offered while the session is connected.
    fn start_calibration(&mut self) {
        if self.calibration.is_some() {
            self.message = Some(self.s("calibration_busy"));
            return;
        }
        if !self.connected() {
            self.last_error = Some(self.s("measure_locked"));
            return;
        }
        self.message = None;
        self.last_error = None;
        let opts = CalibrationOptions {
            input_device: if self.synthetic {
                None
            } else {
                self.selected_input()
            },
            output_device: if self.synthetic {
                None
            } else {
                self.selected_output()
            },
            synthetic: self.synthetic,
            ..CalibrationOptions::default()
        };
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(run_calibration(&opts).map_err(|e| e.to_string()));
        });
        self.calibration = Some(rx);
        self.message = Some(self.s("calibrating"));
    }

    fn poll_calibration(&mut self) {
        let Some(rx) = &self.calibration else { return };
        match rx.try_recv() {
            Ok(Ok(report)) => {
                self.aec_delay_ms = report.recommended_aec_delay_ms;
                let rounds = format!("{} {}", report.rounds_taken, self.s("rounds_avg"));
                self.message = Some(format!(
                    "{} {:.1} ms ({}, {:.2} ms, {} {:.2}) → aec.delay_ms = {:.1}",
                    self.s("echo_delay_result"),
                    report.delay_ms,
                    rounds,
                    report.delay_spread_ms,
                    self.s("confidence"),
                    report.confidence,
                    report.recommended_aec_delay_ms
                ));
                self.calibration = None;
            }
            Ok(Err(e)) => {
                let prefix = self.s("calibration_failed");
                self.last_error = Some(format!("{prefix} {e}"));
                self.calibration = None;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.last_error = Some(self.s("worker_stopped"));
                self.calibration = None;
            }
        }
    }

    fn config_panel(&mut self, ui: &mut egui::Ui) {
        ui.heading(self.s("session"));
        ui.add_space(4.0);

        let presets: Vec<&str> = micweave_core::route::RoutePreset::ALL
            .iter()
            .map(|p| p.as_str())
            .collect();
        egui::ComboBox::from_label(self.s("route_preset"))
            .selected_text(presets[self.preset_sel])
            .show_ui(ui, |ui| {
                for (i, name) in presets.iter().enumerate() {
                    ui.selectable_value(&mut self.preset_sel, i, *name);
                }
            });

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

        if ui.button(self.s("refresh_devices")).clicked() {
            self.refresh_devices();
        }
        if let Some(err) = &self.device_error {
            ui.colored_label(egui::Color32::from_rgb(200, 80, 80), err);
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
        let can_calibrate = !calibrating && self.connected();
        if ui
            .add_enabled(can_calibrate, egui::Button::new(self.s("measure_delay")))
            .clicked()
        {
            self.start_calibration();
        }
        if self.connected() {
            ui.label(self.s("measure_hint"));
        } else {
            ui.colored_label(
                egui::Color32::from_rgb(170, 140, 60),
                self.s("measure_locked"),
            );
        }

        ui.add_space(8.0);
        ui.separator();
        ui.heading(self.s("transport"));
        let role_label = self.s("role");
        let server_label = self.s("role_server");
        let client_label = self.s("role_client");
        ui.horizontal(|ui| {
            ui.label(role_label);
            ui.radio_value(&mut self.client_mode, false, server_label);
            ui.radio_value(&mut self.client_mode, true, client_label);
        });
        ui.label(self.s("role_hint"));
        if self.client_mode {
            ui.label(self.s("peer_label"));
            ui.text_edit_singleline(&mut self.peer);
        } else {
            ui.label(self.s("peer_disabled"));
        }
        let synthetic_label = self.s("synthetic");
        ui.checkbox(&mut self.synthetic, synthetic_label);

        ui.add_space(12.0);
        ui.horizontal(|ui| {
            let running = self.is_running();
            if ui
                .add_enabled(!running, egui::Button::new(self.s("start_session")))
                .clicked()
            {
                self.start();
            }
            if ui
                .add_enabled(running, egui::Button::new(self.s("stop_session")))
                .clicked()
            {
                self.stop();
            }
        });

        ui.add_space(8.0);
        if let Some(msg) = &self.message {
            ui.colored_label(egui::Color32::from_rgb(70, 160, 90), msg);
        }
        if let Some(err) = &self.last_error {
            ui.colored_label(egui::Color32::from_rgb(200, 80, 80), err);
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
            "AEC: enabled={} bypassed={} backend={} delay={:.1} ms stage latency={:.1} ms ERLE={}",
            status.aec.enabled,
            status.aec.bypassed,
            status.aec.backend,
            status.aec.delay_ms,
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
        if let Some(net) = &status.network {
            ui.label(format!(
                "{} {} ↔ {} ({}={} connected={} dropped={})",
                self.s("network"),
                net.local_addr,
                net.peer_addr,
                self.s("role"),
                net.role,
                net.connected,
                net.dropped_outbound
            ));
        }
        ui.add_space(8.0);
        let headers = [
            self.s("col_route"),
            self.s("col_mode"),
            self.s("col_frames"),
            self.s("col_underruns"),
            self.s("col_concealed"),
            self.s("col_device"),
        ];
        egui::ScrollArea::vertical().show(ui, |ui| {
            egui::Grid::new("routes")
                .striped(true)
                .num_columns(6)
                .show(ui, |ui| {
                    for h in &headers {
                        ui.strong(h);
                    }
                    ui.end_row();
                    for r in &status.routes {
                        ui.label(&r.name);
                        ui.label(&r.mode);
                        ui.label(r.frames.to_string());
                        ui.label(r.underruns.to_string());
                        ui.label(r.concealed_frames.to_string());
                        ui.label(r.device.clone().unwrap_or_else(|| "-".into()));
                        ui.end_row();
                    }
                });
        });
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.poll_calibration();
        if self.is_running() || self.calibration.is_some() {
            ui.ctx().request_repaint_after(Duration::from_millis(500));
        }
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
        });
        egui::Panel::left("controls")
            .resizable(true)
            .default_size(320.0)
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
        self.stop();
    }
}
