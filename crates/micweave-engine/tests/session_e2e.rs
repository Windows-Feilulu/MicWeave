//! Session-level integration tests: real UDP audio between two sessions, AEC bypass and the
//! six routing presets running against synthetic endpoints (no audio hardware needed).

use micweave_core::{
    AecConfig, Config, EndpointConfig, ProcessingConfig, RouteConfig, RoutePreset, TransportConfig,
};
use micweave_engine::{run_session, SessionHandle, SessionOptions};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

static STATUS_SEQ: AtomicU32 = AtomicU32::new(0);

fn status_path(tag: &str) -> PathBuf {
    let seq = STATUS_SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "micweave-e2e-{}-{tag}-{seq}.json",
        std::process::id()
    ))
}

fn free_udp_port() -> u16 {
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.local_addr().unwrap().port()
}

/// Listener (server) config: `network → virtual_mic`, fixed port.
fn listener_config(port: u16, key: Option<&str>, name: &str) -> Config {
    let mut cfg = micweave_core::config_from_presets(
        &[RoutePreset::NetworkToVirtualMic.as_str()],
        None,
        AecConfig::default(),
    )
    .unwrap();
    cfg.session.name = name.into();
    cfg.transport.bind = format!("127.0.0.1:{port}");
    cfg.transport.peer = None;
    cfg.transport.shared_key = key.map(|k| k.to_string());
    cfg
}

/// Client config: `mic → network`, ephemeral local port (a client must not take the
/// server's port when both run on one machine).
fn sender_config(port: u16, key: Option<&str>, name: &str) -> Config {
    let mut cfg = Config {
        transport: TransportConfig {
            bind: "127.0.0.1:0".into(),
            peer: Some(format!("127.0.0.1:{port}")),
            shared_key: key.map(|k| k.to_string()),
            ..TransportConfig::default()
        },
        routes: vec![RouteConfig {
            name: "mic-to-network".into(),
            source: EndpointConfig::Mic { device: None },
            processing: Vec::new(),
            sink: EndpointConfig::Network,
        }],
        ..Config::default()
    };
    cfg.session.name = name.into();
    cfg
}

fn options(config: Config) -> SessionOptions {
    let tag = config.session.name.clone();
    SessionOptions::new(config, status_path(&tag))
}

/// 合成端点：不打开真实声卡（CI runner 上没有音频设备），
/// `mic` 变正弦源、`virtual_mic`/`speaker` 变空 sink，只保留网络收发与编解码。
fn synthetic_options(config: Config) -> SessionOptions {
    let mut opts = options(config);
    opts.synthetic = true;
    opts
}

#[test]
fn network_session_pair_delivers_audio_end_to_end() {
    let port = free_udp_port();
    let key = "micweave-e2e-shared-key";

    // Receiver: network → virtual microphone, which synthetic mode maps to a null sink.
    let mut recv_cfg = micweave_core::config_from_presets(
        &[RoutePreset::NetworkToVirtualMic.as_str()],
        None,
        AecConfig::default(),
    )
    .unwrap();
    recv_cfg.session.name = "e2e-recv".into();
    recv_cfg.transport.bind = format!("127.0.0.1:{port}");
    recv_cfg.transport.peer = None;
    recv_cfg.transport.shared_key = Some(key.into());

    // Sender: microphone (synthetic tone) → network.
    let mut send_cfg = Config {
        transport: TransportConfig {
            bind: "127.0.0.1:0".into(),
            peer: Some(format!("127.0.0.1:{port}")),
            shared_key: Some(key.into()),
            ..TransportConfig::default()
        },
        routes: vec![RouteConfig {
            name: "mic-to-network".into(),
            source: EndpointConfig::Mic { device: None },
            processing: Vec::new(),
            sink: EndpointConfig::Network,
        }],
        ..Config::default()
    };
    send_cfg.session.name = "e2e-send".into();

    for cfg in [&recv_cfg, &send_cfg] {
        cfg.validate_with(&micweave_core::Capabilities {
            os: micweave_core::Capabilities::current_platform().os,
            virtual_mic: micweave_core::VirtualMicSupport::Native,
            system_loopback: true,
            mobile: false,
        })
        .unwrap();
    }

    // The receiver blocks in the UDP accept until the sender's hello arrives.
    let recv = SessionHandle::spawn(synthetic_options(recv_cfg)).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let send = SessionHandle::spawn(synthetic_options(send_cfg)).unwrap();
    std::thread::sleep(Duration::from_millis(2_200));

    let send_report = send.shutdown().unwrap();
    let recv_report = recv.shutdown().unwrap();

    let send_route = &send_report.routes[0];
    assert_eq!(send_route.mode, "network-out");
    assert!(send_route.frames >= 25, "sent {} frames", send_route.frames);
    assert!(send_report.network.is_some(), "sender bridge missing");
    assert_eq!(
        send_report.network.as_ref().unwrap().dropped_outbound,
        0,
        "outbound queue overflowed"
    );

    let recv_route = &recv_report.routes[0];
    assert_eq!(recv_route.mode, "network-in");
    assert!(
        recv_route.frames >= 20,
        "received {} frames",
        recv_route.frames
    );
    assert!(
        recv_route.concealed_frames * 2 < recv_route.frames,
        "too much concealment: {} of {}",
        recv_route.concealed_frames,
        recv_route.frames
    );
    assert_eq!(recv_route.device_state, "ok");
}

#[test]
fn listener_repairs_with_a_second_client_after_the_first_left() {
    let port = free_udp_port();
    let key = "micweave-e2e-reconnect";
    let recv = SessionHandle::spawn(synthetic_options(listener_config(
        port,
        Some(key),
        "recv-repair",
    )))
    .unwrap();
    std::thread::sleep(Duration::from_millis(250));

    let first = SessionHandle::spawn(synthetic_options(sender_config(
        port,
        Some(key),
        "send-first",
    )))
    .unwrap();
    // 会话状态每秒才写一次，读客户端地址前必须等过一次刷新。
    std::thread::sleep(Duration::from_millis(1_300));
    let first_local = first
        .status()
        .and_then(|s| s.network)
        .map(|n| n.local_addr)
        .expect("first client bridge");
    first.shutdown().unwrap();

    // The listener must stay up after the client says goodbye: a phone that reconnects has to
    // find someone listening, otherwise every retry just times out.
    std::thread::sleep(Duration::from_millis(250));
    assert!(
        recv.is_running(),
        "listener stopped when its client disconnected"
    );

    let second = SessionHandle::spawn(synthetic_options(sender_config(
        port,
        Some(key),
        "send-second",
    )))
    .unwrap();
    // Long enough for at least one status refresh after the new client paired.
    std::thread::sleep(Duration::from_millis(1_600));
    let second_local = second
        .status()
        .and_then(|s| s.network)
        .map(|n| n.local_addr)
        .expect("second client bridge");
    assert_ne!(
        first_local, second_local,
        "both clients must bind different source ports"
    );

    // Sample the listener while the second client is still alive (it goes back to `waiting`
    // once that client says goodbye).
    let live = recv.status().expect("listener status");
    let net = live.network.expect("listener bridge");
    assert!(net.connected, "listener did not re-pair: {net:?}");
    assert_eq!(
        net.peer_addr, second_local,
        "listener still points at the old client"
    );
    assert!(
        net.rx_frames > 5,
        "no audio from the reconnected client: {} frames",
        net.rx_frames
    );

    second.shutdown().unwrap();
    recv.shutdown().unwrap();
}

#[test]
fn listener_rebinds_the_same_port_immediately() {
    // Restarting a listener on the same port used to fail with "address in use" because the
    // previous session's UDP socket was still being closed in the background.
    let port = free_udp_port();
    for round in 0..3 {
        let recv = SessionHandle::spawn(synthetic_options(listener_config(
            port,
            None,
            &format!("recv-round{round}"),
        )))
        .unwrap_or_else(|e| panic!("round {round}: listen spawn failed: {e}"));
        std::thread::sleep(Duration::from_millis(200));
        let send = SessionHandle::spawn(synthetic_options(sender_config(
            port,
            None,
            &format!("send-round{round}"),
        )))
        .unwrap_or_else(|e| panic!("round {round}: client spawn failed: {e}"));
        std::thread::sleep(Duration::from_millis(350));
        let report = recv
            .shutdown()
            .unwrap_or_else(|e| panic!("round {round}: listener restart failed: {e}"));
        send.shutdown()
            .unwrap_or_else(|e| panic!("round {round}: client shutdown failed: {e}"));
        assert!(
            report.routes[0].frames > 0,
            "round {round}: listener received nothing"
        );
    }
}

#[test]
fn aec_bypass_keeps_audio_flowing() {
    let cfg = Config {
        aec: AecConfig {
            enabled: true,
            bypass: true,
            ..AecConfig::default()
        },
        routes: vec![RouteConfig {
            name: "aec-bypass".into(),
            source: EndpointConfig::Mic { device: None },
            processing: vec![ProcessingConfig::Aec],
            sink: EndpointConfig::Speaker { device: None },
        }],
        ..Config::default()
    };
    let report = run_session(SessionOptions {
        config: cfg,
        synthetic: true,
        duration: Some(Duration::from_millis(300)),
        status_path: status_path("aec"),
        stop: Arc::new(AtomicBool::new(false)),
        status_sink: None,
        inbound_tap: None,
        capture: Arc::new(AtomicBool::new(true)),
    })
    .unwrap();
    assert!(report.aec.enabled);
    assert!(report.aec.bypassed);
    assert!(
        report.routes[0].frames >= 10,
        "bypassed AEC route produced {} frames",
        report.routes[0].frames
    );
    assert_eq!(report.routes[0].underruns, 0);
}

#[test]
fn every_local_preset_runs_with_synthetic_endpoints() {
    // `network-to-virtual-mic` needs a live peer and is covered by the pair test above.
    let mut ran = 0;
    for preset in RoutePreset::ALL {
        if preset.uses_network() {
            continue;
        }
        let mut cfg =
            micweave_core::config_from_presets(&[preset.as_str()], None, AecConfig::default())
                .unwrap();
        cfg.session.name = format!("preset-{}", preset.as_str());
        cfg.transport.bind = "127.0.0.1:0".into();
        let report = run_session(SessionOptions {
            config: cfg,
            synthetic: true,
            duration: Some(Duration::from_millis(200)),
            status_path: status_path(preset.as_str()),
            stop: Arc::new(AtomicBool::new(false)),
            status_sink: None,
            inbound_tap: None,
            capture: Arc::new(AtomicBool::new(true)),
        })
        .unwrap_or_else(|e| panic!("preset {} failed: {e}", preset.as_str()));
        assert!(
            report.routes[0].frames >= 5,
            "preset {} produced {} frames",
            preset.as_str(),
            report.routes[0].frames
        );
        ran += 1;
    }
    assert_eq!(ran, RoutePreset::ALL.len() - 1);
}
