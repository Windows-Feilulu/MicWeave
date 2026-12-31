mod diag;
mod latency;

use clap::{Parser, Subcommand};
use micweave_aec::{create_engine, library_candidates, probe_library};
use micweave_audio::{list_input_devices, list_output_devices};
use micweave_core::latency::stats_from_samples;
use micweave_core::{
    route::RoutePreset, AecBackend, AecConfig, Config, EndpointConfig, RouteConfig,
};
use micweave_engine::{run_session, SessionOptions, StatusFile};
use micweave_transport::{Netem, NetemConfig};
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const DEFAULT_STATUS_FILE: &str = "micweave-status.json";

#[derive(Parser, Debug)]
#[command(
    name = "micweave",
    version,
    about = "MicWeave — cross-platform shared audio microphone (Opus/UDP + AEC)"
)]
struct Cli {
    /// Increase log verbosity.
    #[arg(long, global = true)]
    verbose: bool,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// List input/output audio devices and platform capabilities.
    Devices {
        #[arg(long)]
        json: bool,
    },
    /// Show or validate routes from a config file or presets.
    Routes {
        #[arg(long)]
        config: Option<PathBuf>,
        /// Comma-separated preset names (or repeat the flag).
        #[arg(long, value_delimiter = ',')]
        preset: Vec<String>,
        #[arg(long)]
        peer: Option<String>,
    },
    /// List the six built-in route presets.
    Presets,
    /// Start a session (runs in the foreground until Ctrl-C, --duration-secs or stop file).
    Start {
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long, value_delimiter = ',')]
        preset: Vec<String>,
        #[arg(long)]
        peer: Option<String>,
        /// Client/server role of this endpoint: listen (server) or connect (client).
        /// Every platform supports both; omitted = connect when --peer is given, else listen.
        #[arg(long, value_name = "ROLE")]
        role: Option<String>,
        /// Use synthetic sources/sinks (no audio hardware required).
        #[arg(long)]
        synthetic: bool,
        #[arg(long)]
        duration_secs: Option<u64>,
        #[arg(long)]
        status_file: Option<PathBuf>,
        /// Enable AEC on capture routes (adds the AEC stage).
        #[arg(long)]
        aec: bool,
        /// Far-end reference delay override, in milliseconds (normal use: 0 — the engine
        /// estimates the reference-to-microphone delay automatically).
        #[arg(long)]
        aec_delay_ms: Option<f64>,
        /// Capture device for every input endpoint (name or unique substring).
        #[arg(long)]
        input_device: Option<String>,
        /// Playback device for every output endpoint (name or unique substring).
        #[arg(long)]
        output_device: Option<String>,
        /// LocalVQE model directory; without it the built-in PFDAF engine is used.
        #[arg(long)]
        model: Option<String>,
        /// Prefer the CUDA LocalVQE backend (falls back to CPU/NLMS automatically).
        #[arg(long)]
        gpu: bool,
        /// Value to write into the status file's running flag stop mechanism (testing).
        #[arg(long, hide = true)]
        no_ctrlc: bool,
    },
    /// Show status of the last/current session.
    Status {
        #[arg(long)]
        status_file: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Echo cancellation tools.
    Aec {
        #[command(subcommand)]
        command: AecCommands,
    },
    /// Measure the loudspeaker→microphone echo delay and recommend `aec.delay_ms`.
    Calibrate {
        /// Capture device (name or unique substring); default device when omitted.
        #[arg(long)]
        input_device: Option<String>,
        /// Playback device (name or unique substring); default device when omitted.
        #[arg(long)]
        output_device: Option<String>,
        /// Chirp playback duration in seconds.
        #[arg(long, default_value_t = 3.0)]
        seconds: f64,
        /// Upper bound of the delay search in milliseconds.
        #[arg(long, default_value_t = 1000.0)]
        max_delay_ms: f64,
        /// Independent measurements averaged into the reported delay.
        #[arg(long, default_value_t = 3)]
        rounds: usize,
        /// Run without audio hardware, simulating `--simulated-delay-ms` of echo.
        #[arg(long)]
        synthetic: bool,
        /// Echo delay used by the synthetic loop.
        #[arg(long, default_value_t = 150.0)]
        simulated_delay_ms: f64,
        #[arg(long)]
        json: bool,
    },
    /// Measure echo delay over a live call: play the probe locally, detect it in the audio the
    /// peer sends back (needs the peer to be capturing).
    CalibratePeer {
        /// Address to listen on when acting as the server.
        #[arg(long, default_value = "0.0.0.0:47777")]
        bind: String,
        /// Connect to this peer instead of listening (client role).
        #[arg(long)]
        peer: Option<String>,
        /// Playback device used for the probe; default device when omitted.
        #[arg(long)]
        output_device: Option<String>,
        /// Chirp playback duration in seconds.
        #[arg(long, default_value_t = 2.0)]
        seconds: f64,
        /// Upper bound of the delay search in milliseconds.
        #[arg(long, default_value_t = 1000.0)]
        max_delay_ms: f64,
        /// Independent measurements averaged into the reported delay.
        #[arg(long, default_value_t = 3)]
        rounds: usize,
        /// How long to wait for the peer to connect and start capturing.
        #[arg(long, default_value_t = 30)]
        wait_secs: u64,
        #[arg(long)]
        json: bool,
    },
    /// Measure end-to-end pipeline latency over a simulated network.
    Latency {
        #[arg(long, default_value_t = 5)]
        seconds: u32,
        #[arg(long, default_value_t = 20.0)]
        delay_ms: f64,
        #[arg(long, default_value_t = 5.0)]
        jitter_ms: f64,
        #[arg(long, default_value_t = 0.02)]
        loss: f64,
        #[arg(long, default_value_t = 0.0)]
        reorder: f64,
        #[arg(long, default_value_t = 42)]
        seed: u64,
    },
    /// Network impairment simulation and UDP proxy.
    Netem {
        #[command(subcommand)]
        command: NetemCommands,
    },
    /// Manage the platform virtual microphone (create/destroy/list/backend).
    Virtual {
        #[command(subcommand)]
        command: VirtualCommands,
    },
    /// Validate config, platform capabilities and AEC availability.
    Check {
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Export a support bundle (version, platform, devices, config, session status).
    ///
    /// Audio is never included; IP addresses and home directories are masked.
    Diag {
        /// Write the bundle to this file instead of stdout.
        #[arg(long)]
        output: Option<PathBuf>,
        #[arg(long)]
        status_file: Option<PathBuf>,
        #[arg(long)]
        config: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
enum AecCommands {
    /// Benchmark per-hop processing time of the default (PFDAF, pure CPU) engine.
    Bench {
        #[arg(long, default_value_t = 500)]
        frames: usize,
    },
    /// Probe the LocalVQE bridge library / model and show the selected backend.
    Probe {
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        gpu: bool,
    },
}

#[derive(Subcommand, Debug)]
enum NetemCommands {
    /// Simulate packet loss/jitter/reorder over a synthetic packet stream.
    Simulate {
        #[arg(long, default_value_t = 1000)]
        packets: usize,
        #[arg(long, default_value_t = 0.02)]
        loss: f64,
        #[arg(long, default_value_t = 5.0)]
        jitter_ms: f64,
        #[arg(long, default_value_t = 20.0)]
        delay_ms: f64,
        #[arg(long, default_value_t = 0.0)]
        reorder: f64,
        #[arg(long, default_value_t = 42)]
        seed: u64,
    },
    /// Bidirectional UDP impairment proxy (client ↔ proxy ↔ server).
    Proxy {
        #[arg(long)]
        listen: String,
        #[arg(long)]
        target: String,
        #[arg(long, default_value_t = 0.02)]
        loss: f64,
        #[arg(long, default_value_t = 5.0)]
        jitter_ms: f64,
        #[arg(long, default_value_t = 20.0)]
        delay_ms: f64,
        #[arg(long, default_value_t = 0.0)]
        reorder: f64,
        #[arg(long, default_value_t = 42)]
        seed: u64,
    },
}

fn init_logging(verbose: bool) {
    let filter = if verbose { "debug" } else { "info" };
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(filter)),
        )
        .with_writer(std::io::stderr)
        .try_init();
}

fn load_config(
    config: &Option<PathBuf>,
    presets: &[String],
    peer: Option<String>,
    aec_flag: bool,
    model: Option<String>,
    gpu: bool,
) -> anyhow::Result<Config> {
    let mut cfg = if let Some(path) = config {
        Config::from_path(path)?
    } else if !presets.is_empty() {
        let names: Vec<&str> = presets.iter().map(|s| s.as_str()).collect();
        micweave_core::config_from_presets(
            &names,
            peer,
            AecConfig {
                enabled: aec_flag,
                backend: if gpu {
                    AecBackend::Cuda
                } else {
                    AecBackend::Cpu
                },
                model_path: model.clone(),
                ..AecConfig::default()
            },
        )?
    } else {
        return Err(anyhow::anyhow!(
            "either --config <file> or --preset <names> is required"
        ));
    };
    if aec_flag {
        micweave_core::route::enable_aec_on_capture_routes(&mut cfg);
    }
    if let Some(m) = model {
        cfg.aec.model_path = Some(m);
    }
    if gpu {
        cfg.aec.backend = AecBackend::Cuda;
    }
    Ok(cfg)
}

fn cmd_devices(json_out: bool) -> anyhow::Result<()> {
    let inputs = list_input_devices()?;
    let outputs = list_output_devices()?;
    let report = micweave_platform::report();
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "inputs": inputs,
                "outputs": outputs,
                "platform": report,
            }))?
        );
    } else {
        println!("Input devices ({}):", inputs.len());
        for d in &inputs {
            println!(
                "  {} {} @ {} Hz / {} ch{}",
                if d.is_default { "*" } else { " " },
                d.name,
                d.default_sample_rate.unwrap_or(0),
                d.default_channels.unwrap_or(0),
                if d.is_default { " (default)" } else { "" }
            );
        }
        println!("Output devices ({}):", outputs.len());
        for d in &outputs {
            println!(
                "  {} {} @ {} Hz / {} ch{}",
                if d.is_default { "*" } else { " " },
                d.name,
                d.default_sample_rate.unwrap_or(0),
                d.default_channels.unwrap_or(0),
                if d.is_default { " (default)" } else { "" }
            );
        }
        println!("Platform: {:?}", report.capabilities.os);
        println!("Virtual microphone: {}", report.virtual_mic_detail);
        println!(
            "System loopback: {}",
            if report.system_loopback_available {
                "available"
            } else {
                "unavailable"
            }
        );
        for note in &report.notes {
            println!("  note: {note}");
        }
    }
    Ok(())
}

fn cmd_presets() -> anyhow::Result<()> {
    println!("Built-in route presets:");
    for preset in RoutePreset::ALL {
        let route: RouteConfig = preset.to_route(None);
        println!(
            "  {:<26} {:?} → {:?}{}",
            preset.as_str(),
            route.source,
            route.sink,
            if preset.uses_network() {
                "  (needs a network peer or listener)"
            } else {
                ""
            }
        );
    }
    Ok(())
}

fn cmd_routes(
    config: Option<PathBuf>,
    presets: Vec<String>,
    peer: Option<String>,
) -> anyhow::Result<()> {
    if config.is_none() && presets.is_empty() {
        return cmd_presets();
    }
    let cfg = load_config(&config, &presets, peer, false, None, false)?;
    cfg.validate()?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({ "routes": cfg.routes }))?
    );
    Ok(())
}

struct StartArgs {
    config: Option<PathBuf>,
    presets: Vec<String>,
    peer: Option<String>,
    role: Option<String>,
    synthetic: bool,
    duration_secs: Option<u64>,
    status_file: Option<PathBuf>,
    aec: bool,
    aec_delay_ms: Option<f64>,
    input_device: Option<String>,
    output_device: Option<String>,
    model: Option<String>,
    gpu: bool,
    no_ctrlc: bool,
}

/// Bind every capture/playback endpoint of the config to the requested devices.
///
/// The same selection is applied to all routes so `--input-device` / `--output-device` behave
/// predictably for the built-in presets (which may contain several routes).
fn bind_devices(cfg: &mut Config, input: Option<&str>, output: Option<&str>) {
    fn capture(device: &mut Option<String>, wanted: Option<&str>) {
        if let Some(name) = wanted {
            *device = Some(name.to_string());
        }
    }
    for route in &mut cfg.routes {
        for ep in [&mut route.source, &mut route.sink] {
            match ep {
                EndpointConfig::Mic { device } | EndpointConfig::Loopback { device } => {
                    capture(device, input)
                }
                EndpointConfig::Speaker { device } | EndpointConfig::VirtualMic { device } => {
                    capture(device, output)
                }
                EndpointConfig::Network
                | EndpointConfig::Null
                | EndpointConfig::TestTone { .. } => {}
            }
        }
    }
}

fn cmd_start(args: StartArgs) -> anyhow::Result<()> {
    let mut cfg = load_config(
        &args.config,
        &args.presets,
        args.peer,
        args.aec,
        args.model,
        args.gpu,
    )?;
    bind_devices(
        &mut cfg,
        args.input_device.as_deref(),
        args.output_device.as_deref(),
    );
    if let Some(ms) = args.aec_delay_ms {
        cfg.aec.delay_ms = ms;
    }
    if let Some(role) = &args.role {
        cfg.transport.role = match role.to_ascii_lowercase().as_str() {
            "listen" | "server" => micweave_core::TransportRole::Listen,
            "connect" | "client" => micweave_core::TransportRole::Connect,
            "auto" => micweave_core::TransportRole::Auto,
            other => anyhow::bail!("unknown role '{other}': expected listen|connect|auto"),
        };
    }
    let status_path = args
        .status_file
        .unwrap_or_else(|| PathBuf::from(DEFAULT_STATUS_FILE));
    let stop = Arc::new(AtomicBool::new(false));
    if !args.no_ctrlc {
        let flag = stop.clone();
        let _ = ctrlc::set_handler(move || {
            flag.store(true, Ordering::Relaxed);
        });
    }
    let report = run_session(SessionOptions {
        config: cfg,
        synthetic: args.synthetic,
        duration: args.duration_secs.map(Duration::from_secs),
        status_path: status_path.clone(),
        stop,
        status_sink: None,
        inbound_tap: None,
        // CLI 保持“启动即采集”的旧行为；SIGINT/--duration 结束后进程退出。
        capture: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        control: None,
    })?;
    for route in &report.routes {
        println!(
            "route {:<24} device={} state={} hotplug={}",
            route.name,
            route.device.as_deref().unwrap_or("(synthetic)"),
            route.device_state,
            route.hotplug_events
        );
    }
    println!("{}", serde_json::to_string_pretty(&report)?);
    println!("status written to {}", status_path.display());
    Ok(())
}

#[allow(clippy::too_many_arguments)]
/// 真实链路的回声延迟测量：开一个只收不放的通话会话，等对端开始采集后，
/// 本机外放校准音并从对端回传的音频里做互相关。
fn cmd_calibrate_peer(
    bind: String,
    peer: Option<String>,
    output_device: Option<String>,
    seconds: f64,
    max_delay_ms: f64,
    rounds: usize,
    wait_secs: u64,
    json_out: bool,
) -> anyhow::Result<()> {
    let role_line = match &peer {
        Some(p) => format!("role = \"connect\"\npeer = \"{p}\""),
        None => "role = \"listen\"".to_string(),
    };
    let toml = format!(
        r#"
[session]
name = "calibrate-peer"
sample_rate = 48000
channels = 1
frame_ms = 20

[aec]
enabled = false

[transport]
bind = "{bind}"
{role_line}

[[routes]]
name = "peer-to-null"
source = {{ kind = "network" }}
sink = {{ kind = "null" }}
"#
    );
    let cfg = micweave_core::Config::from_toml_str(&toml)?;
    let status_path = std::env::temp_dir().join("micweave-calibrate-peer-status.json");
    let mut opts = SessionOptions::new(cfg, status_path);
    opts.capture = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let handle = micweave_engine::SessionHandle::spawn(opts)?;
    println!("waiting for peer to connect and start capturing (max {wait_secs}s) …");
    let deadline = Instant::now() + Duration::from_secs(wait_secs.max(1));
    let mut ready = false;
    while Instant::now() < deadline {
        if let Some(status) = handle.status() {
            if let Some(net) = status.network {
                if net.connected && net.peer_active {
                    println!(
                        "peer connected: {} (rx_frames={}, role={})",
                        net.peer_addr, net.rx_frames, net.role
                    );
                    ready = true;
                    break;
                }
            }
        }
        if let Some(err) = handle.last_error() {
            anyhow::bail!("session failed: {err}");
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    if !ready {
        handle.stop();
        anyhow::bail!("对端没有在 {wait_secs}s 内连接并开始采集，无法测量");
    }
    let calib = micweave_engine::CalibrationOptions {
        input_device: None,
        output_device,
        probe: Duration::from_secs_f64(seconds.max(0.2)),
        max_delay_ms,
        rounds: rounds.max(1),
        synthetic: false,
        simulated_delay_ms: 0.0,
        ..micweave_engine::CalibrationOptions::default()
    };
    let result = handle.calibrate_via_peer(&calib);
    handle.stop();
    let report = result?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    println!(
        "output: {}  input: {}",
        report.output_device.as_deref().unwrap_or("(default)"),
        report.input_device.as_deref().unwrap_or("(peer)")
    );
    for round in &report.rounds {
        println!(
            "round {}: {:.2} ms ({} samples), PHAT peak {:.2} / clarity {:.2} / legacy {:.3}, candidates {:?}",
            round.round,
            round.delay_ms,
            round.delay_samples,
            round.peak,
            round.confidence,
            round.legacy_confidence,
            round.candidates_ms
        );
    }
    println!(
        "echo delay: {:.2} ms (voted from {} round(s), spread {:.2} ms, vote share {:.0}%), {} samples @ {} Hz",
        report.delay_ms,
        report.rounds_taken,
        report.delay_spread_ms,
        report.vote_share * 100.0,
        report.delay_samples,
        report.sample_rate
    );
    println!(
        "confidence: GCC-PHAT peak {:.2} / clarity {:.2} · legacy correlation {:.3} (before the rewrite)",
        report.peak, report.confidence, report.legacy_confidence
    );
    println!(
        "engine estimate: compare with aec.engine.estimated_delay_ms in the status file\nnote: {}",
        report.note
    );
    Ok(())
}

// CLI 分发函数，参数直接来自 clap 字段，拆成结构体只会增加噪音。
#[allow(clippy::too_many_arguments)]
fn cmd_calibrate(
    input_device: Option<String>,
    output_device: Option<String>,
    seconds: f64,
    max_delay_ms: f64,
    rounds: usize,
    synthetic: bool,
    simulated_delay_ms: f64,
    json_out: bool,
) -> anyhow::Result<()> {
    let opts = micweave_engine::CalibrationOptions {
        input_device,
        output_device,
        probe: Duration::from_secs_f64(seconds.max(0.2)),
        max_delay_ms,
        rounds: rounds.max(1),
        synthetic,
        simulated_delay_ms,
        ..micweave_engine::CalibrationOptions::default()
    };
    let report = micweave_engine::run_calibration(&opts)?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    println!(
        "input:  {}",
        report.input_device.as_deref().unwrap_or("(synthetic loop)")
    );
    println!(
        "output: {}",
        report
            .output_device
            .as_deref()
            .unwrap_or("(synthetic loop)")
    );
    for round in &report.rounds {
        println!(
            "round {}: {:.2} ms ({} samples), PHAT peak {:.2} / clarity {:.2} / legacy {:.3}, candidates {:?}",
            round.round,
            round.delay_ms,
            round.delay_samples,
            round.peak,
            round.confidence,
            round.legacy_confidence,
            round.candidates_ms
        );
    }
    println!(
        "echo delay: {:.2} ms (voted from {} round(s), spread {:.2} ms, vote share {:.0}%), {} samples @ {} Hz",
        report.delay_ms,
        report.rounds_taken,
        report.delay_spread_ms,
        report.vote_share * 100.0,
        report.delay_samples,
        report.sample_rate
    );
    println!(
        "confidence: GCC-PHAT peak {:.2} / clarity {:.2} · legacy correlation {:.3} (before the rewrite)",
        report.peak, report.confidence, report.legacy_confidence
    );
    println!(
        "engine estimate: compare with aec.engine.estimated_delay_ms\nnote: {}",
        report.note
    );
    println!(
        "\nthe AEC aligns the reference automatically; only override when needed:\n  micweave start --preset <name> --aec --aec-delay-ms {:.1}",
        report.recommended_aec_delay_ms
    );
    Ok(())
}

fn cmd_status(status_file: Option<PathBuf>, json_out: bool) -> anyhow::Result<()> {
    let path = status_file.unwrap_or_else(|| PathBuf::from(DEFAULT_STATUS_FILE));
    if !path.exists() {
        println!("no session status at {}", path.display());
        if json_out {
            println!("{}", json!({ "running": false, "status_file": path }));
        }
        return Ok(());
    }
    let text = std::fs::read_to_string(&path)?;
    if json_out {
        println!("{text}");
    } else {
        let status: StatusFile = serde_json::from_str(&text)?;
        println!(
            "session '{}' pid={} running={} uptime={:.1}s",
            status.name, status.pid, status.running, status.uptime_secs
        );
        println!(
            "format: {} Hz / {} ch",
            status.session_format.sample_rate, status.session_format.channels
        );
        for r in &status.routes {
            println!(
                "  route {:<24} mode={:<11} frames={} underruns={} concealed={}",
                r.name, r.mode, r.frames, r.underruns, r.concealed_frames
            );
        }
        println!(
            "tick latency: p50={:.3}ms p95={:.3}ms p99={:.3}ms",
            status.tick_latency.p50_ms, status.tick_latency.p95_ms, status.tick_latency.p99_ms
        );
        if let Some(net) = &status.network {
            println!(
                "network: {} ↔ {} dropped_outbound={}",
                net.local_addr, net.peer_addr, net.dropped_outbound
            );
        }
        let aec = &status.aec;
        if aec.enabled {
            println!(
                "aec: backend={} delay={:.1}ms stage_latency={:.1}ms erle={}",
                aec.backend,
                aec.delay_ms,
                aec.algorithmic_latency_ms,
                aec.erle_db
                    .map(|v| format!("{v:.1}dB"))
                    .unwrap_or_else(|| "n/a".into())
            );
        } else {
            println!("aec: disabled");
        }
    }
    Ok(())
}

fn cmd_aec_bench(frames: usize) -> anyhow::Result<()> {
    // 默认引擎（PFDAF）：这才是实际跑在通话里的那个，CPU 预算要按它评估。
    let mut aec = create_engine(&AecConfig::default())?;
    let mic = vec![0.05f32; 256];
    let far = vec![0.05f32; 256];
    let mut out = [0.0f32; 256];
    let mut samples = Vec::with_capacity(frames);
    for _ in 0..frames.max(1) {
        let t = Instant::now();
        aec.process_into(&mic, &far, &mut out)?;
        samples.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    let stats = stats_from_samples(&samples);
    let hop_ms = 256.0f32 * 1000.0 / 16_000.0;
    let rtf = hop_ms as f64 / stats.mean_ms.max(1e-9);
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "engine": aec.name(),
            "backend": aec.backend().as_str(),
            "frames": frames,
            "hop_ms": hop_ms,
            "mean_ms": stats.mean_ms,
            "p50_ms": stats.p50_ms,
            "p95_ms": stats.p95_ms,
            "p99_ms": stats.p99_ms,
            "realtime_factor": rtf,
            "budget_ms": hop_ms,
            "within_budget": stats.p95_ms <= hop_ms as f64,
        }))?
    );
    Ok(())
}

fn cmd_aec_probe(model: Option<String>, gpu: bool) -> anyhow::Result<()> {
    let candidates: Vec<String> = library_candidates()
        .iter()
        .map(|p| p.display().to_string())
        .collect();
    let probe = match probe_library() {
        Ok(p) => format!("found: {}", p.display()),
        Err(e) => format!("not found: {e}"),
    };
    let cfg = AecConfig {
        enabled: true,
        backend: if gpu {
            AecBackend::Cuda
        } else {
            AecBackend::Cpu
        },
        model_path: model.clone(),
        ..AecConfig::default()
    };
    let engine = create_engine(&cfg)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "localvqe_bridge": probe,
            "candidates": candidates,
            "model": model,
            "preferred_backend": if gpu { "cuda" } else { "cpu" },
            "selected_backend": engine.backend().as_str(),
            "selected_engine": engine.name(),
            "hop_size": engine.hop_size(),
            "sample_rate": engine.sample_rate(),
        }))?
    );
    Ok(())
}

fn cmd_latency(
    seconds: u32,
    delay_ms: f64,
    jitter_ms: f64,
    loss: f64,
    reorder: f64,
    seed: u64,
) -> anyhow::Result<()> {
    if seconds == 0 || seconds > 600 {
        anyhow::bail!("--seconds must be between 1 and 600 (got {seconds})");
    }
    let cfg = NetemConfig {
        delay_ms,
        jitter_ms,
        loss_rate: loss,
        duplicate_rate: 0.0,
        reorder_rate: reorder,
    };
    let report = latency::measure(cfg, seconds, seed)?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

fn cmd_netem_simulate(
    packets: usize,
    loss: f64,
    jitter_ms: f64,
    delay_ms: f64,
    reorder: f64,
    seed: u64,
) -> anyhow::Result<()> {
    let cfg = NetemConfig {
        delay_ms,
        jitter_ms,
        loss_rate: loss,
        duplicate_rate: 0.0,
        reorder_rate: reorder,
    };
    let mut netem = Netem::new(cfg, seed)?;
    let input: Vec<(f64, Vec<u8>)> = (0..packets)
        .map(|i| (i as f64 * 20.0, (i as u32).to_le_bytes().to_vec()))
        .collect();
    let out = netem.simulate(input);
    let mut seqs: Vec<u32> = out
        .iter()
        .map(|d| u32::from_le_bytes(d.payload[..4].try_into().unwrap()))
        .collect();
    let in_order = seqs.windows(2).all(|w| w[0] < w[1]);
    let mut inversions = 0usize;
    for w in seqs.windows(2) {
        if w[0] > w[1] {
            inversions += 1;
        }
    }
    let delivered = out.len();
    let ordered = seqs.len();
    seqs.clear();
    let _ = ordered;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "config": cfg,
            "packets": packets,
            "stats": netem.stats(),
            "delivered": delivered,
            "in_order_after_sort": in_order,
            "inversions": inversions,
        }))?
    );
    Ok(())
}

fn cmd_netem_proxy(
    listen: String,
    target: String,
    loss: f64,
    jitter_ms: f64,
    delay_ms: f64,
    reorder: f64,
    seed: u64,
) -> anyhow::Result<()> {
    let listen: std::net::SocketAddr = listen.parse()?;
    let target: std::net::SocketAddr = target.parse()?;
    let cfg = NetemConfig {
        delay_ms,
        jitter_ms,
        loss_rate: loss,
        duplicate_rate: 0.0,
        reorder_rate: reorder,
    };
    cfg.validate()?;
    println!("netem proxy {listen} -> {target} (Ctrl-C to stop)");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(micweave_transport::run_netem_proxy(
        listen, target, cfg, seed,
    ))?;
    Ok(())
}

#[derive(Subcommand, Debug)]
enum VirtualCommands {
    /// Create a virtual microphone (Linux: spawn pw-loopback; macOS/Windows: bind the installed device).
    Create {
        #[arg(long)]
        name: Option<String>,
        /// Keep pw-loopback in the foreground instead of detaching it.
        #[arg(long)]
        foreground: bool,
        #[arg(long)]
        json: bool,
    },
    /// Destroy a virtual microphone created by `micweave virtual create`.
    Destroy {
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// List created virtual microphones and the platform backend state.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Install/uninstall the platform virtual audio backend.
    Backend {
        #[command(subcommand)]
        command: VirtualBackendCommands,
    },
}

#[derive(Subcommand, Debug)]
enum VirtualBackendCommands {
    /// Show how the virtual audio backend is provided on this platform.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Install the backend (macOS: `brew install blackhole-2ch`).
    Install,
    /// Uninstall the backend (macOS: `brew uninstall blackhole-2ch`).
    Uninstall,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct VirtualDeviceRecord {
    name: String,
    sink_name: String,
    pid: u32,
    backend: String,
}

fn virtual_state_file(name: &str) -> PathBuf {
    let slug: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    std::env::temp_dir().join(format!("micweave-virtual-{slug}.json"))
}

/// Records written by `micweave virtual create` on this machine.
fn known_virtual_devices() -> Vec<VirtualDeviceRecord> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) {
        for entry in entries.flatten() {
            let path = entry.path();
            let file = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if !(file.starts_with("micweave-virtual-") && file.ends_with(".json")) {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(&path) {
                if let Ok(record) = serde_json::from_str::<VirtualDeviceRecord>(&text) {
                    out.push(record);
                }
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn cmd_virtual_create(
    name: Option<String>,
    foreground: bool,
    json_out: bool,
) -> anyhow::Result<()> {
    let os = micweave_core::Capabilities::current_platform().os;
    match os {
        micweave_core::Os::Linux => {
            let name = name
                .unwrap_or_else(|| micweave_platform::linux::DEFAULT_VIRTUAL_MIC_NAME.to_string());
            let sink_name = format!("{name} Sink");
            let exe = micweave_platform::linux::find_pipewire_tool("pw-loopback").map_err(|e| {
                anyhow::anyhow!("{e}; install pipewire and pipewire-bin to create virtual devices")
            })?;
            let mut child = std::process::Command::new(&exe)
                .args(micweave_platform::linux::virtual_mic_args(
                    &name, &sink_name,
                ))
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .map_err(|e| anyhow::anyhow!("spawn {}: {e}", exe.display()))?;
            let pid = child.id();
            if foreground {
                println!("virtual microphone '{name}' running (pid {pid}); Ctrl-C to destroy");
                let status = child.wait()?;
                anyhow::bail!("pw-loopback exited: {status}");
            }
            let record = VirtualDeviceRecord {
                name: name.clone(),
                sink_name: sink_name.clone(),
                pid,
                backend: "pipewire (pw-loopback)".into(),
            };
            std::fs::write(
                virtual_state_file(&name),
                serde_json::to_string_pretty(&record)?,
            )?;
            // The PipeWire node must outlive this process: drop the handle without killing it.
            std::mem::forget(child);
            if json_out {
                println!("{}", serde_json::to_string_pretty(&record)?);
            } else {
                println!("created virtual microphone '{name}' (pid {pid})");
                println!("  capture device (apps record from): {name}");
                println!("  playback sink (MicWeave renders into): {sink_name}");
                println!("  route it with: micweave start --preset mic-to-virtual-mic");
                println!("  destroy with:  micweave virtual destroy --name \"{name}\"");
            }
            Ok(())
        }
        micweave_core::Os::Macos => {
            let found = micweave_platform::macos::detect_blackhole();
            if found.is_empty() {
                anyhow::bail!(
                    "BlackHole is not installed; run `micweave virtual backend install` and restart coreaudiod"
                );
            }
            let device = name.unwrap_or_else(|| micweave_platform::macos::device_name(2));
            let payload = json!({
                "platform": "macos",
                "backend": "BlackHole HAL plugin",
                "devices": found,
                "playback_sink": device,
                "instruction": "route MicWeave audio into the BlackHole device; applications select BlackHole as their microphone",
            });
            if json_out {
                println!("{}", serde_json::to_string_pretty(&payload)?);
            } else {
                println!("BlackHole is already installed (HAL plugin); no new device is created.");
                println!("  MicWeave plays into: {device}");
                println!("  Applications record from: {device}");
                println!("  route it with: micweave start --preset mic-to-virtual-mic");
            }
            Ok(())
        }
        micweave_core::Os::Windows => {
            let status = micweave_platform::windows::detect_virtual_device();
            if !status.installed {
                anyhow::bail!("{}", micweave_platform::windows::install_guidance());
            }
            let payload = json!({
                "platform": "windows",
                "backend": status.provider,
                "playback_endpoint": status.sink_name,
                "capture_endpoint": status.mic_name,
                "note": "MicWeave ships no kernel driver; the virtual microphone is provided by the installed third-party device.",
            });
            if json_out {
                println!("{}", serde_json::to_string_pretty(&payload)?);
            } else {
                println!(
                    "Using third-party virtual audio device: {}",
                    status.provider.as_deref().unwrap_or("unknown")
                );
                println!(
                    "  MicWeave renders into: {}",
                    status.sink_name.as_deref().unwrap_or("?")
                );
                println!(
                    "  Applications record from: {}",
                    status.mic_name.as_deref().unwrap_or("?")
                );
                println!("  route it with: micweave start --preset mic-to-virtual-mic");
            }
            Ok(())
        }
        micweave_core::Os::Android | micweave_core::Os::Ios | micweave_core::Os::Other => {
            anyhow::bail!(
                "mobile platforms do not provide system-wide virtual audio devices; MicWeave runs as a capture/playback endpoint (see docs/platform-matrix.md)"
            )
        }
    }
}

fn cmd_virtual_destroy(name: Option<String>, json_out: bool) -> anyhow::Result<()> {
    let os = micweave_core::Capabilities::current_platform().os;
    let name =
        name.unwrap_or_else(|| micweave_platform::linux::DEFAULT_VIRTUAL_MIC_NAME.to_string());
    match os {
        micweave_core::Os::Linux => {
            let state = virtual_state_file(&name);
            let text = std::fs::read_to_string(&state).map_err(|e| {
                anyhow::anyhow!(
                    "no virtual microphone '{name}' recorded at {}: {e}",
                    state.display()
                )
            })?;
            let record: VirtualDeviceRecord = serde_json::from_str(&text)?;
            let killed = std::process::Command::new("kill")
                .arg(record.pid.to_string())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            let _ = std::fs::remove_file(&state);
            let payload = json!({
                "name": record.name,
                "pid": record.pid,
                "killed": killed,
            });
            if json_out {
                println!("{}", serde_json::to_string_pretty(&payload)?);
            } else if killed {
                println!(
                    "destroyed virtual microphone '{}' (pid {})",
                    record.name, record.pid
                );
            } else {
                println!(
                    "virtual microphone '{}' (pid {}) was not running; removed its state file",
                    record.name, record.pid
                );
            }
            Ok(())
        }
        micweave_core::Os::Macos => {
            anyhow::bail!(
                "BlackHole is a system HAL plugin, not a process; remove it with `micweave virtual backend uninstall`"
            )
        }
        micweave_core::Os::Windows => {
            anyhow::bail!(
                "the virtual microphone is a third-party device; remove it with the vendor's uninstaller (VB-CABLE: run VBCABLE_Setup and choose Remove Driver)"
            )
        }
        _ => anyhow::bail!("virtual audio devices are not supported on this platform"),
    }
}

fn cmd_virtual_list(json_out: bool) -> anyhow::Result<()> {
    let report = micweave_platform::report();
    let records = known_virtual_devices();
    let inputs: Vec<String> = micweave_audio::list_input_devices()
        .unwrap_or_default()
        .into_iter()
        .map(|d| d.name)
        .collect();
    let outputs: Vec<String> = micweave_audio::list_output_devices()
        .unwrap_or_default()
        .into_iter()
        .map(|d| d.name)
        .collect();
    let matching: Vec<&String> = inputs
        .iter()
        .chain(outputs.iter())
        .filter(|n| {
            let n = n.to_lowercase();
            n.contains("micweave")
                || n.contains("blackhole")
                || n.contains("cable")
                || n.contains("voicemeeter")
        })
        .collect();
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "platform": report,
                "created": records,
                "detected_devices": matching,
            }))?
        );
    } else {
        println!("Virtual microphone backend: {}", report.virtual_mic_detail);
        println!("Created by this CLI ({}):", records.len());
        for r in &records {
            println!(
                "  {} (pid {}, sink '{}', backend '{}')",
                r.name, r.pid, r.sink_name, r.backend
            );
        }
        println!("Detected virtual devices ({}):", matching.len());
        for d in &matching {
            println!("  {d}");
        }
        for note in &report.notes {
            println!("  note: {note}");
        }
    }
    Ok(())
}

fn cmd_virtual_backend(command: VirtualBackendCommands) -> anyhow::Result<()> {
    let os = micweave_core::Capabilities::current_platform().os;
    match command {
        VirtualBackendCommands::Status { json: json_out } => {
            let report = micweave_platform::report();
            let commands = match os {
                micweave_core::Os::Macos => {
                    let (t, a) = micweave_platform::macos::install_command();
                    json!({ "install": format!("{t} {}", a.join(" ")) })
                }
                micweave_core::Os::Linux => json!({
                    "install": "apt install pipewire pipewire-bin (or your distribution equivalent)",
                }),
                micweave_core::Os::Windows => json!({
                    "install": format!(
                        "install a third-party virtual audio device (recommended: VB-Audio Virtual Cable, {}) — MicWeave does not ship a kernel driver",
                        micweave_platform::windows::RECOMMENDED_VENDOR_URL
                    ),
                }),
                _ => json!({ "install": null }),
            };
            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &json!({ "platform": report, "commands": commands })
                    )?
                );
            } else {
                println!("Virtual microphone: {}", report.virtual_mic_detail);
                println!("System loopback: {}", report.system_loopback_available);
                println!("Install: {}", commands["install"]);
                for note in &report.notes {
                    println!("  note: {note}");
                }
            }
            Ok(())
        }
        VirtualBackendCommands::Install => {
            if os != micweave_core::Os::Macos {
                anyhow::bail!(
                    "automatic backend install is only implemented for macOS (BlackHole); see `micweave virtual backend status` for this platform"
                );
            }
            let (tool, args) = micweave_platform::macos::install_command();
            let status = std::process::Command::new(tool).args(&args).status()?;
            if !status.success() {
                anyhow::bail!("{tool} {} failed: {status}", args.join(" "));
            }
            println!("BlackHole installed; restarting coreaudiod");
            let (tool, args) = micweave_platform::macos::restart_coreaudio_command();
            let _ = std::process::Command::new(tool).args(&args).status();
            Ok(())
        }
        VirtualBackendCommands::Uninstall => {
            if os != micweave_core::Os::Macos {
                anyhow::bail!(
                    "automatic backend uninstall is only implemented for macOS (BlackHole); see `micweave virtual backend status`"
                );
            }
            let (tool, args) = micweave_platform::macos::uninstall_command();
            let status = std::process::Command::new(tool).args(&args).status()?;
            if !status.success() {
                anyhow::bail!("{tool} {} failed: {status}", args.join(" "));
            }
            let (tool, args) = micweave_platform::macos::restart_coreaudio_command();
            let _ = std::process::Command::new(tool).args(&args).status();
            println!("BlackHole uninstalled");
            Ok(())
        }
    }
}

fn cmd_check(config: Option<PathBuf>) -> anyhow::Result<()> {
    let report = micweave_platform::report();
    let mut result = json!({ "platform": report });
    if let Some(path) = config {
        let cfg = Config::from_path(&path)?;
        match cfg.validate() {
            Ok(()) => result["config"] = json!({ "valid": true, "path": path }),
            Err(e) => {
                result["config"] = json!({ "valid": false, "path": path, "error": e.to_string() });
                println!("{}", serde_json::to_string_pretty(&result)?);
                return Err(anyhow::anyhow!("config validation failed: {e}"));
            }
        }
    }
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

fn cmd_diag(
    output: Option<PathBuf>,
    status_file: Option<PathBuf>,
    config: Option<PathBuf>,
) -> anyhow::Result<()> {
    let status_path = status_file.unwrap_or_else(|| PathBuf::from(DEFAULT_STATUS_FILE));
    let report = diag::build_report(Some(&status_path), config.as_deref());
    let text = diag::render(&report)?;
    match output {
        Some(path) => {
            std::fs::write(&path, &text)?;
            println!(
                "diagnostic bundle written to {} ({} bytes; audio excluded, IPs and home directories masked)",
                path.display(),
                text.len()
            );
        }
        None => println!("{text}"),
    }
    Ok(())
}

fn run() -> anyhow::Result<()> {
    let cli = Cli::parse();
    init_logging(cli.verbose);
    match cli.command {
        Commands::Devices { json } => cmd_devices(json),
        Commands::Routes {
            config,
            preset,
            peer,
        } => cmd_routes(config, preset, peer),
        Commands::Presets => cmd_presets(),
        Commands::Start {
            config,
            preset,
            peer,
            role,
            synthetic,
            duration_secs,
            status_file,
            aec,
            aec_delay_ms,
            input_device,
            output_device,
            model,
            gpu,
            no_ctrlc,
        } => cmd_start(StartArgs {
            config,
            presets: preset,
            peer,
            role,
            synthetic,
            duration_secs,
            status_file,
            aec,
            aec_delay_ms,
            input_device,
            output_device,
            model,
            gpu,
            no_ctrlc,
        }),
        Commands::Status { status_file, json } => cmd_status(status_file, json),
        Commands::Calibrate {
            input_device,
            output_device,
            seconds,
            max_delay_ms,
            rounds,
            synthetic,
            simulated_delay_ms,
            json,
        } => cmd_calibrate(
            input_device,
            output_device,
            seconds,
            max_delay_ms,
            rounds,
            synthetic,
            simulated_delay_ms,
            json,
        ),
        Commands::CalibratePeer {
            bind,
            peer,
            output_device,
            seconds,
            max_delay_ms,
            rounds,
            wait_secs,
            json,
        } => cmd_calibrate_peer(
            bind,
            peer,
            output_device,
            seconds,
            max_delay_ms,
            rounds,
            wait_secs,
            json,
        ),
        Commands::Aec { command } => match command {
            AecCommands::Bench { frames } => cmd_aec_bench(frames),
            AecCommands::Probe { model, gpu } => cmd_aec_probe(model, gpu),
        },
        Commands::Latency {
            seconds,
            delay_ms,
            jitter_ms,
            loss,
            reorder,
            seed,
        } => cmd_latency(seconds, delay_ms, jitter_ms, loss, reorder, seed),
        Commands::Netem { command } => match command {
            NetemCommands::Simulate {
                packets,
                loss,
                jitter_ms,
                delay_ms,
                reorder,
                seed,
            } => cmd_netem_simulate(packets, loss, jitter_ms, delay_ms, reorder, seed),
            NetemCommands::Proxy {
                listen,
                target,
                loss,
                jitter_ms,
                delay_ms,
                reorder,
                seed,
            } => cmd_netem_proxy(listen, target, loss, jitter_ms, delay_ms, reorder, seed),
        },
        Commands::Virtual { command } => match command {
            VirtualCommands::Create {
                name,
                foreground,
                json,
            } => cmd_virtual_create(name, foreground, json),
            VirtualCommands::Destroy { name, json } => cmd_virtual_destroy(name, json),
            VirtualCommands::List { json } => cmd_virtual_list(json),
            VirtualCommands::Backend { command } => cmd_virtual_backend(command),
        },
        Commands::Check { config } => cmd_check(config),
        Commands::Diag {
            output,
            status_file,
            config,
        } => cmd_diag(output, status_file, config),
    }
}

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}
