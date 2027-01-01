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

#[test]
fn pipeline_diagnostics_track_a_realtime_synthetic_feed() {
    // 合成正弦源按实时节奏供给（50 帧/秒）：诊断里的实时比应接近 1，且没有任何积压丢弃。
    let cfg = Config {
        routes: vec![RouteConfig {
            name: "tone-null".into(),
            source: EndpointConfig::TestTone {
                frequency_hz: 440.0,
                amplitude: 0.25,
            },
            processing: Vec::new(),
            sink: EndpointConfig::Null,
        }],
        ..Config::default()
    };
    let mut opts = synthetic_options(cfg);
    opts.duration = Some(Duration::from_millis(2_000));
    let handle = SessionHandle::spawn(opts).unwrap();
    std::thread::sleep(Duration::from_millis(1_400));
    let live = handle.status().expect("live status");
    let live_diag = live.pipeline.expect("pipeline section present");
    assert!(
        live_diag.capture.frames_per_sec > 30.0,
        "capture rate {} fps",
        live_diag.capture.frames_per_sec
    );
    std::thread::sleep(Duration::from_millis(700));
    let report = handle.shutdown().unwrap();
    let diag = &report.pipeline;
    assert!(
        diag.capture.realtime_ratio > 0.9,
        "realtime ratio {}",
        diag.capture.realtime_ratio
    );
    assert!(
        diag.capture.frames >= 80,
        "captured {} frames in 2 s",
        diag.capture.frames
    );
    assert_eq!(diag.capture.backlog_dropped_samples, 0);
    assert!(
        diag.loop_stats.tick_ms.p95_ms < 50.0,
        "tick p95 {}",
        diag.loop_stats.tick_ms.p95_ms
    );
    assert!(
        diag.playback.frames >= 80,
        "played {} frames",
        diag.playback.frames
    );
    assert!(!diag.verdict.is_empty());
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

    // 客户端
    let recv = SessionHandle::spawn(synthetic_options(recv_cfg)).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let send = SessionHandle::spawn(synthetic_options(send_cfg)).unwrap();
    std::thread::sleep(Duration::from_millis(600));
    // 0.2.7 起默认**不**把客户端声音写到本机目的地（手机上「本机播放」也默认不勾），
    // 这里显式打开接收端的播放边。
    recv.set_forward("remote:1", "network-to-virtual-mic", true);
    std::thread::sleep(Duration::from_millis(1_600));

    let send_report = send.shutdown().unwrap();
    let recv_report = recv.shutdown().unwrap();

    let send_route = &send_report.routes[0];
    assert_eq!(send_route.mode, "network-out");
    assert!(send_route.frames >= 25, "sent {} frames", send_route.frames);
    assert!(send_report.network.is_some(), "sender bridge missing");
    // 个别帧可能因为对端在这一帧之后才离开（Bye / 超时）而被丢弃；成百上千才是队列溢出。
    let dropped = send_report.network.as_ref().unwrap().dropped_outbound;
    assert!(dropped <= 5, "outbound queue overflowed: {dropped} dropped");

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
        // 这一段等的是「握手完成 + 抖动缓冲攒够一帧」：debug 构建下整个测试文件并发跑
        // （十几个会话同时编码 Opus）时 350 ms 不够，给足 900 ms。本用例要证明的是
        // **端口能立刻重绑**，不是链路延迟。
        std::thread::sleep(Duration::from_millis(900));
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

/// 双向服务端配置：既采集（本机麦克风推给客户端），也回放（接收客户端音频）。
fn duplex_server_config(port: u16, name: &str) -> Config {
    let mut cfg = sender_config(port, None, name);
    cfg.transport.peer = None;
    cfg.transport.role = micweave_core::TransportRole::Listen;
    cfg.transport.bind = format!("127.0.0.1:{port}");
    cfg.routes[0].name = "capture-to-network".into();
    cfg.routes.push(RouteConfig {
        name: "playback".into(),
        source: EndpointConfig::Network,
        processing: Vec::new(),
        sink: EndpointConfig::VirtualMic { device: None },
    });
    cfg
}

#[test]
fn one_server_serves_two_clients_at_the_same_time() {
    let port = free_udp_port();
    let server = SessionHandle::spawn(synthetic_options(duplex_server_config(
        port,
        "multi-server",
    )))
    .unwrap();
    std::thread::sleep(Duration::from_millis(250));
    let a = SessionHandle::spawn(synthetic_options(sender_config(port, None, "client-a"))).unwrap();
    let b = SessionHandle::spawn(synthetic_options(sender_config(port, None, "client-b"))).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    // 服务端默认不把麦克风推给任何客户端（「开始采集」只是推送开关），这里显式勾上两路。
    for id in [1u16, 2] {
        server.set_forward("capture-to-network", &format!("remote:{id}"), true);
    }
    std::thread::sleep(Duration::from_millis(2_200));

    let live = server.status().expect("server status");
    let net = live.network.expect("server bridge");
    assert_eq!(net.clients.len(), 2, "clients: {:?}", net.clients);
    for client in &net.clients {
        assert!(
            client.rx_frames > 5,
            "client {} only sent {} frames",
            client.id,
            client.rx_frames
        );
        assert!(
            client.capturing,
            "client {} not marked as capturing",
            client.id
        );
    }

    // 服务端在采集：两个客户端都应同时收到下行音频。
    for (tag, client) in [("a", &a), ("b", &b)] {
        let status = client.status().expect("client status");
        let net = status.network.expect("client bridge");
        assert!(
            net.rx_frames > 5,
            "client {tag} received {} frames",
            net.rx_frames
        );
        assert_eq!(
            net.clients.len(),
            1,
            "client {tag} should see exactly one server"
        );
    }

    a.shutdown().unwrap();
    b.shutdown().unwrap();
    server.shutdown().unwrap();
}

/// 用客户端自己的本地地址在服务端的客户列表里找到它的编号。
///
/// 编号是按 `Hello` 到达顺序分配的，和测试里的启动顺序不一定一致，所以必须按地址匹配。
fn client_id_of(server: &SessionHandle, client: &SessionHandle) -> u16 {
    let local = client
        .status()
        .and_then(|s| s.network)
        .map(|n| n.local_addr)
        .expect("client bridge");
    server
        .status()
        .and_then(|s| s.network)
        .expect("server bridge")
        .clients
        .iter()
        .find(|c| c.addr == local)
        .unwrap_or_else(|| panic!("client {local} missing from the server client list"))
        .id
}

#[test]
fn server_relays_one_clients_audio_to_another() {
    let port = free_udp_port();
    let server =
        SessionHandle::spawn(synthetic_options(listener_config(port, None, "relay"))).unwrap();
    std::thread::sleep(Duration::from_millis(250));
    let a = SessionHandle::spawn(synthetic_options(sender_config(port, None, "relay-a"))).unwrap();
    let b = SessionHandle::spawn(synthetic_options(sender_config(port, None, "relay-b"))).unwrap();
    std::thread::sleep(Duration::from_millis(1_600));

    let net = server
        .status()
        .expect("server status")
        .network
        .expect("bridge");
    assert_eq!(net.clients.len(), 2, "clients: {:?}", net.clients);
    let (id_a, id_b) = (client_id_of(&server, &a), client_id_of(&server, &b));

    // 服务端只有「网络 → 本机」一条路由，默认不会往下发任何音频。
    let before = b
        .status()
        .unwrap()
        .network
        .map(|n| n.rx_frames)
        .unwrap_or(0);
    assert!(
        before < 5,
        "client b received audio before the relay: {before}"
    );

    // 把客户端 A 的声音转发给客户端 B（独立流，不混音）。
    server.set_forward(&format!("remote:{id_a}"), &format!("remote:{id_b}"), true);
    std::thread::sleep(Duration::from_millis(1_200));
    let after = b
        .status()
        .unwrap()
        .network
        .map(|n| n.rx_frames)
        .unwrap_or(0);
    assert!(
        after >= before + 10,
        "relay delivered {before} → {after} frames"
    );

    a.shutdown().unwrap();
    b.shutdown().unwrap();
    server.shutdown().unwrap();
}

#[test]
fn server_capture_goes_only_to_the_selected_clients() {
    let port = free_udp_port();
    let server =
        SessionHandle::spawn(synthetic_options(duplex_server_config(port, "selective"))).unwrap();
    std::thread::sleep(Duration::from_millis(250));
    let a = SessionHandle::spawn(synthetic_options(sender_config(port, None, "sel-a"))).unwrap();
    let b = SessionHandle::spawn(synthetic_options(sender_config(port, None, "sel-b"))).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    // 服务端默认一路都不勾：先显式把「本机采集 → 两个客户端」都打开，再验证只关掉 B。
    for id in [1u16, 2] {
        server.set_forward("capture-to-network", &format!("remote:{id}"), true);
    }
    std::thread::sleep(Duration::from_millis(1_600));

    let net = server
        .status()
        .expect("server status")
        .network
        .expect("bridge");
    assert_eq!(net.clients.len(), 2, "clients: {:?}", net.clients);
    let id_b = client_id_of(&server, &b);

    // 关掉「本机采集 → 客户端 B」，客户端 A 不受影响。
    server.set_forward("capture-to-network", &format!("remote:{id_b}"), false);
    // 先让 B 的抖动缓冲/在途包排空，再取样，否则「已关闭」的判定会被这几帧缓冲干扰。
    std::thread::sleep(Duration::from_millis(1_200));
    let (a0, b0) = (
        a.status()
            .unwrap()
            .network
            .map(|n| n.rx_frames)
            .unwrap_or(0),
        b.status()
            .unwrap()
            .network
            .map(|n| n.rx_frames)
            .unwrap_or(0),
    );
    std::thread::sleep(Duration::from_millis(900));
    let (a1, b1) = (
        a.status()
            .unwrap()
            .network
            .map(|n| n.rx_frames)
            .unwrap_or(0),
        b.status()
            .unwrap()
            .network
            .map(|n| n.rx_frames)
            .unwrap_or(0),
    );
    assert!(
        a1 > a0 + 15,
        "selected client stalled: {a0} → {a1} (a error: {:?}, b error: {:?})",
        a.last_error(),
        b.last_error()
    );
    assert!(
        b1 <= b0 + 3,
        "disabled client still received audio: {b0} → {b1}"
    );

    a.shutdown().unwrap();
    b.shutdown().unwrap();
    server.shutdown().unwrap();
}

#[test]
fn link_test_writes_a_per_packet_file_on_the_peer() {
    let port = free_udp_port();
    let dir = std::env::temp_dir().join(format!("micweave-linktest-e2e-{port}"));
    let _ = std::fs::remove_dir_all(&dir);
    // 文件目录可覆盖，避免测试往仓库根目录写东西。
    std::env::set_var("MICWEAVE_LINKTEST_DIR", &dir);
    let server = SessionHandle::spawn(synthetic_options(listener_config(
        port,
        None,
        "link-server",
    )))
    .unwrap();
    std::thread::sleep(Duration::from_millis(250));
    let client =
        SessionHandle::spawn(synthetic_options(sender_config(port, None, "link-client"))).unwrap();
    std::thread::sleep(Duration::from_millis(1_200));

    client.start_link_test(micweave_engine::LinkTestOptions {
        packets: 80,
        packets_per_sec: 200,
        payload_bytes: 600,
        label: "e2e-client".into(),
        ..micweave_engine::LinkTestOptions::default()
    });
    // 0.4 s 发完 + 2 s 空闲收尾 + 状态刷新余量。
    std::thread::sleep(Duration::from_millis(3_000));

    let entries: Vec<_> = std::fs::read_dir(&dir)
        .expect("link test dir")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().map(|e| e == "jsonl").unwrap_or(false))
        .collect();
    assert_eq!(
        entries.len(),
        1,
        "expected exactly one link-test file: {entries:?}"
    );
    let text = std::fs::read_to_string(&entries[0]).expect("read link-test file");
    assert!(
        text.contains("\"type\":\"session\""),
        "missing session header"
    );
    assert!(text.contains("e2e-client"), "sender metadata missing");
    assert!(text.contains("\"type\":\"summary\""), "missing summary");
    let packets = text.matches("\"type\":\"packet\"").count();
    assert!(packets >= 70, "recorded {packets} packets");

    // 接收端状态里给出文件路径与包数，方便界面显示。
    let status = server.link_test_status().expect("link test status");
    assert!(status.path.is_some());
    let summary = status.summary.expect("summary");
    assert!(
        summary.received >= 70,
        "summary received {}",
        summary.received
    );
    assert_eq!(summary.duplicates, 0);

    client.shutdown().unwrap();
    server.shutdown().unwrap();
    std::env::remove_var("MICWEAVE_LINKTEST_DIR");
    let _ = std::fs::remove_dir_all(&dir);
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
        control: None,
    })
    .unwrap();
    // AEC 现在按客户端运行：本用例没有网络、没有客户端，所以不存在任何 AEC 实例
    // （`enabled = false`），采集到扬声器这条本地链路必须照常出音频。
    // AEC 本身的行为由 `aec_runs_per_client_with_the_client_uplink_as_reference` 覆盖。
    assert!(
        !report.aec.enabled,
        "no client ⇒ no per-client AEC instance"
    );
    assert!(report.aec.clients.is_empty());
    assert!(report.aec.bypassed);
    assert!(
        report.routes[0].frames >= 10,
        "route with aec/bypass produced {} frames",
        report.routes[0].frames
    );
    assert_eq!(report.routes[0].underruns, 0);
}

/// **问题 1 的回归测试（首次连接可见性）**：服务端先启动、客户端晚到。
///
/// 旧实现里会话线程卡在 `UdpEndpoint::accept_as` 上等第一个 `Hello`，调用方 10 s 超时后
/// 整条会话直接结束，状态永远停在初始值（`network = None`）：界面看着像「正在监听」，
/// 客户端之后再连上也没有任何人在收包，只能重启服务端再让它「刚好」接住握手。
///
/// 这里断言两件事：
/// 1. **没有任何客户端时**，服务端状态里就必须有监听地址（bind 成功即返回）；
/// 2. 客户端晚到（1.3 s 后）仍能被登记进 `network.clients` 并收到音频。
#[test]
fn listener_reports_its_address_before_any_client_connects() {
    let port = free_udp_port();
    let server =
        SessionHandle::spawn(synthetic_options(listener_config(port, None, "early-bind"))).unwrap();
    // 状态每秒写一次，等一次刷新。
    std::thread::sleep(Duration::from_millis(1_300));

    let live = server.status().expect("server status");
    let net = live
        .network
        .expect("listener must publish its address before the first client");
    assert_eq!(net.clients.len(), 0, "no client has connected yet");
    assert!(
        net.local_addr.ends_with(&port.to_string()),
        "listener address {} does not carry port {port}",
        net.local_addr
    );
    assert!(
        server.last_error().is_none(),
        "listener failed before the client arrived: {:?}",
        server.last_error()
    );

    // 客户端晚到：仍然必须被接住。
    let client =
        SessionHandle::spawn(synthetic_options(sender_config(port, None, "early-late"))).unwrap();
    std::thread::sleep(Duration::from_millis(1_600));
    let net = server
        .status()
        .expect("server status")
        .network
        .expect("server bridge");
    assert_eq!(
        net.clients.len(),
        1,
        "late client missing from the server client list: {:?}",
        net.clients
    );
    assert!(
        net.clients[0].rx_frames > 5,
        "late client sent {} frames",
        net.clients[0].rx_frames
    );

    client.shutdown().unwrap();
    server.shutdown().unwrap();
}

/// **问题 2/3 的回归测试（AEC 按客户端）**：服务端启用 AEC，客户端持续发音频，
/// 断言服务端为「这个客户端」建了 AEC 实例、**参考来自该客户端选定的系统回环**、
/// 近端来自它自己的上行，并且真的跑起来了。
///
/// 旧实现把 AEC 挂在采集路由上、参考取系统回环：状态里只有一个会话级实例，
/// 对端音频这条真正会形成回声的信号根本没进 AEC，于是永远是「尚未估计」。
/// 0.4.0 起参考 = **该客户端选定的系统回环设备**，与「它的声音落到哪个本机目的地」无关：
/// 本测试刻意**不**给这个客户端接任何本机目的地，参考仍然必须存在并且在增长。
#[test]
fn aec_runs_per_client_with_system_loopback_reference() {
    let port = free_udp_port();
    let mut cfg = duplex_server_config(port, "aec-per-client");
    cfg.aec.enabled = true;
    let server = SessionHandle::spawn(synthetic_options(cfg)).unwrap();
    // 模拟「用户没点开始采集」：推送开关是关的，AEC 与它无关（服务端也常常没有麦克风）。
    server.set_capture(false);
    std::thread::sleep(Duration::from_millis(300));
    let client =
        SessionHandle::spawn(synthetic_options(sender_config(port, None, "aec-client"))).unwrap();
    // 参考要跑满 1 s 以上，引擎才有机会搜索延迟。
    std::thread::sleep(Duration::from_millis(3_700));

    let live = server.status().expect("server status");
    let aec = &live.aec;
    assert!(aec.enabled, "per-client AEC not enabled: {aec:?}");
    assert!(
        !server.capture_enabled(),
        "this test must not rely on the push switch"
    );
    assert_eq!(aec.clients.len(), 1, "expected one client AEC: {aec:?}");
    let per_client = &aec.clients[0];
    assert!(per_client.enabled);
    assert!(
        per_client.reference_frames > 0,
        "no loopback reference was captured: {per_client:?}"
    );
    assert!(
        per_client.reference_device.is_some(),
        "reference device not reported: {per_client:?}"
    );
    assert!(
        per_client.reference_seen,
        "loopback reference never reached the AEC: {per_client:?}"
    );
    assert!(
        per_client.hops > 0,
        "AEC never processed a hop: {per_client:?}"
    );
    assert!(
        per_client.erle_db.is_some(),
        "no ERLE produced: {per_client:?}"
    );

    // 「测试回声」的实测值必须作为该客户端 AEC 的**初始延迟**真的下发给引擎
    // （不是只显示一下）：`applied_delay_ms` 读的是引擎里实际生效的延迟。
    let id = per_client.id;
    // 运行中换参考设备：立即生效（不用重连），并提示「正在重新对齐」。
    server.set_client_aec_reference(id, Some("Line 1".into()));
    std::thread::sleep(Duration::from_millis(1_300));
    let switched = server.status().expect("server status").aec;
    let entry = switched
        .clients
        .iter()
        .find(|c| c.id == id)
        .expect("client entry");
    assert_eq!(
        entry.reference_selected.as_deref(),
        Some("Line 1"),
        "参考设备的选择没有生效：{entry:?}"
    );
    assert!(
        entry.realigning,
        "换参考设备后必须提示「正在重新对齐」：{entry:?}"
    );
    server.set_client_aec_reference(id, None);
    server.set_client_aec_delay(id, 120.0);
    std::thread::sleep(Duration::from_millis(1_300));
    let with_delay = server.status().expect("server status").aec;
    let entry = with_delay
        .clients
        .iter()
        .find(|c| c.id == id)
        .expect("client entry");
    assert_eq!(entry.measured_delay_ms, Some(120.0));
    assert!(
        (entry.applied_delay_ms - 120.0).abs() < 0.5,
        "measured delay never reached the engine: {entry:?}"
    );

    // 关掉这个客户端的 AEC：状态必须立刻反映，且不再报 ERLE。
    server.set_client_aec(id, false);
    std::thread::sleep(Duration::from_millis(1_300));
    let off = server.status().expect("server status").aec;
    let entry = off
        .clients
        .iter()
        .find(|c| c.id == id)
        .expect("client entry kept while disabled");
    assert!(!entry.enabled, "AEC still enabled after toggle: {entry:?}");
    assert!(!off.enabled, "no client has AEC on: {off:?}");

    client.shutdown().unwrap();
    server.shutdown().unwrap();
}

#[test]
fn aec_enabled_client_still_gets_exactly_one_uplink_stream() {
    // 实测报告的故障形态：客户端勾上「按客户端 AEC」之后，同一个采集帧会同时走
    // 「原始推流（mic → network）」和「AEC 上行（编码后发回对端）」两条流。Connect
    // 角色下网桥会把两条流的 stream_id 都改成本端 ClientId，于是接收端在**同一条**
    // wire 流上看到两套 seq（0,0,1,1,…）：收包数正好是解码帧数的两倍，
    // `seq_duplicates` ≈ 收包数一半，而 `seq_jumps` / `seq_backwards` 都是 0。
    //
    // 0.2.14 删掉了「AEC 结果回传原客户端」这条路径，所以现在只剩一条上行流；
    // 这条断言继续守住「一条采集帧只发一条流」。
    let port = free_udp_port();
    let server =
        SessionHandle::spawn(synthetic_options(listener_config(port, None, "dup-server"))).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let mut cfg = sender_config(port, None, "dup-client");
    cfg.aec.enabled = true;
    let client = SessionHandle::spawn(synthetic_options(cfg)).unwrap();
    std::thread::sleep(Duration::from_millis(1_200));

    // 前提：客户端那边确实挂着 AEC 实例（服务端不发声，所以参考为空；按新语义
    // 这也意味着它不会为了 AEC 多发任何一条流出去）。
    let client_status = client.status().expect("client status");
    let aec = client_status
        .aec
        .clients
        .first()
        .expect("client-side AEC entry");
    assert!(aec.enabled, "client AEC not enabled: {aec:?}");

    // 1 s 的上行速率：正常是 50 帧/秒（一条流），双发时接近 100。
    let first = server
        .status()
        .expect("server status")
        .network
        .expect("network section")
        .clients[0]
        .rx_frames;
    std::thread::sleep(Duration::from_millis(1_000));
    let live = server.status().expect("server status");
    let record = &live.network.expect("network section").clients[0];
    let rate = record.rx_frames.saturating_sub(first) as f64;
    assert!(
        rate < 60.0,
        "uplink carries both the raw and the AEC stream: {rate} frames/s ({record:?})"
    );
    assert_eq!(
        record.seq_duplicates, 0,
        "duplicate uplink packets on one wire stream: {record:?}"
    );

    client.shutdown().unwrap();
    server.shutdown().unwrap();
}

/// **AEC 结果的去向**：AEC 是本地处理，结果按该客户端那一行的「去向」落地/转发，
/// 绝不会编码后回传给该客户端自己。
///
/// 0.3.3 起 AEC 的输出去掉单独的出站流：它直接替换该客户端上行在 `remote:<id>` 那一路里的
/// 内容。这里把 A 的去向设成「本机 playback + 转发给 B」，断言：参考确实接上了（AEC 在跑）、
/// `remote:A` 这条流转发出去且收件人只有 B、发给 A 的音频为 0、B 真的收到。
#[test]
fn aec_output_follows_the_client_destination_and_never_goes_back() {
    let port = free_udp_port();
    let mut cfg = duplex_server_config(port, "aec-destination");
    cfg.aec.enabled = true;
    let server = SessionHandle::spawn(synthetic_options(cfg)).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let a = SessionHandle::spawn(synthetic_options(sender_config(port, None, "aec-a"))).unwrap();
    let b = SessionHandle::spawn(synthetic_options(sender_config(port, None, "aec-b"))).unwrap();
    // 状态每秒写一次：等一次刷新，才拿得到客户端的本地地址。
    std::thread::sleep(Duration::from_millis(1_300));
    let (id_a, id_b) = (client_id_of(&server, &a), client_id_of(&server, &b));

    // 去向：先落本机 playback，再改成「转发给 B」。三选一互斥——打开转发时 playback
    // 必须被自动关掉，引擎里不存在「又落地又转发」。「开始采集」保持关闭，用来证明
    // 出站与推送开关无关。
    server.set_capture(false);
    let lane = format!("remote:{id_a}");
    server.set_forward(&lane, "playback", true);
    server.set_forward(&lane, &format!("remote:{id_b}"), true);
    std::thread::sleep(Duration::from_millis(2_400));

    let live = server.status().expect("server status");
    let net = live.network.clone().expect("server bridge");
    let enabled: Vec<String> = live
        .forwards
        .iter()
        .filter(|e| e.from == lane && e.enabled)
        .map(|e| e.to.clone())
        .collect();
    assert_eq!(
        enabled,
        vec![format!("remote:{id_b}")],
        "the landing target must be exclusive: {:?}",
        live.forwards
    );
    let entry = live
        .aec
        .clients
        .iter()
        .find(|c| c.id == id_a)
        .expect("client A AEC entry");
    assert!(
        entry.enabled && entry.hops > 0 && entry.reference_frames > 0,
        "AEC never ran with a loopback reference: {entry:?}"
    );

    // 出站构成：A 的上行转发流（kind = forward），收件人只有 B，而且真的在发。
    let stream = net
        .tx_streams
        .iter()
        .find(|s| s.label == format!("remote:{id_a}") && s.kind == "forward")
        .unwrap_or_else(|| panic!("no forward stream for client A: {:?}", net.tx_streams));
    assert_eq!(
        stream.targets,
        vec![id_b],
        "AEC output must only go to the destination client: {stream:?}"
    );
    assert!(stream.kbps > 1.0, "forward stream is idle: {stream:?}");

    // 反向证据：服务端发给 A 的音频是 0（不存在「编码后回传原客户端」这条路径）。
    let record_a = net.clients.iter().find(|c| c.id == id_a).expect("client A");
    assert_eq!(
        record_a.tx_kbps, 0.0,
        "server still sends audio back to the AEC client: {record_a:?}"
    );

    // B 真的收到了这条转发流。
    let before = b
        .status()
        .unwrap()
        .network
        .map(|n| n.rx_frames)
        .unwrap_or(0);
    std::thread::sleep(Duration::from_millis(1_000));
    let after = b
        .status()
        .unwrap()
        .network
        .map(|n| n.rx_frames)
        .unwrap_or(0);
    assert!(
        after > before + 20,
        "client B never received the AEC stream: {before} → {after}"
    );

    a.shutdown().unwrap();
    b.shutdown().unwrap();
    server.shutdown().unwrap();
}

/// 音量滑块的作用点：只改「处理之后」那一路的增益，原始上行电平不受影响。
///
/// 界面上客户端行显示的是处理后的电平，所以把音量拉到 0 时，**显示的电平必须归零**，
/// 而 `level_db`（原始上行）仍然有数值——这两条同时成立才能说明滑块不是在骗人。
#[test]
fn volume_scales_only_the_processed_path() {
    let port = free_udp_port();
    let server =
        SessionHandle::spawn(synthetic_options(duplex_server_config(port, "volume"))).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let client = SessionHandle::spawn(synthetic_options(sender_config(
        port,
        None,
        "volume-client",
    )))
    .unwrap();
    std::thread::sleep(Duration::from_millis(800));
    let id = client_id_of(&server, &client);

    // 音量 0：这一路出去的是静音，但客户端仍在正常上传。
    server.set_client_volume(id, 0.0);
    std::thread::sleep(Duration::from_millis(600));
    let live = server.status().expect("server status");
    let row = live
        .network
        .as_ref()
        .expect("server bridge")
        .clients
        .iter()
        .find(|c| c.id == id)
        .expect("client row");
    assert!(
        row.level_db > -60.0,
        "raw uplink must keep its own level: {row:?}"
    );
    assert!(
        row.processed_level_db < -90.0,
        "volume 0 must silence the processed path: {row:?}"
    );

    // 还原成 1.0：处理后与原始是同一个信号，两边的电平必须对得上。
    server.set_client_volume(id, 1.0);
    std::thread::sleep(Duration::from_millis(600));
    let live = server.status().expect("server status");
    let row = live
        .network
        .as_ref()
        .expect("server bridge")
        .clients
        .iter()
        .find(|c| c.id == id)
        .expect("client row");
    assert!(
        (row.processed_level_db - row.level_db).abs() < 6.0,
        "with unity gain the processed level must match the uplink: {row:?}"
    );

    client.shutdown().unwrap();
    server.shutdown().unwrap();
}

/// 服务端空闲 3 s 的实测：返回 (出站增长字节, 出站 kbps, AEC hops 合计)。
///
/// `aec_enabled` 决定「有没有勾某个客户端的 AEC」。两种情况下「开始采集」都是关的。
fn idle_server_probe(tag: &str, aec_enabled: bool) -> (u64, f64, u64) {
    let port = free_udp_port();
    let mut cfg = duplex_server_config(port, tag);
    cfg.aec.enabled = aec_enabled;
    let server = SessionHandle::spawn(synthetic_options(cfg)).unwrap();
    // 空闲 = 没点「开始采集」：推送开关关闭（`SessionOptions` 默认是开的，这里显式关掉）。
    server.set_capture(false);
    std::thread::sleep(Duration::from_millis(300));
    let client = SessionHandle::spawn(synthetic_options(sender_config(port, None, tag))).unwrap();
    // 等握手完成 + 状态刷新一次，再开始量 3 s 的空闲出站。
    std::thread::sleep(Duration::from_millis(1_500));

    let before = server
        .status()
        .expect("server status")
        .network
        .expect("server bridge");
    assert!(
        !server.capture_enabled(),
        "idle means the push switch is off"
    );
    std::thread::sleep(Duration::from_millis(3_000));
    let live = server.status().expect("server status");
    let after = live.network.expect("server bridge");

    let sent = after.tx_bytes.saturating_sub(before.tx_bytes);
    let kbps = after.tx_kbps;
    let hops: u64 = live.aec.clients.iter().map(|c| c.hops).sum();
    // 反向确认「不是整条会话都停了」：客户端上行仍在被计数。
    let inbound = after.clients[0].rx_frames;
    let inbound_before = before.clients[0].rx_frames;
    assert!(
        inbound > inbound_before + 50,
        "{tag}: client uplink stalled: {inbound_before} → {inbound} frames"
    );
    assert_eq!(
        after.clients[0].tx_bytes, 0,
        "{tag}: server sent payload bytes to the client"
    );
    for stream in &after.tx_streams {
        assert_eq!(
            stream.bytes, 0,
            "{tag}: idle server keeps an outbound stream alive: {stream:?}"
        );
    }

    client.shutdown().unwrap();
    server.shutdown().unwrap();
    (sent, kbps, hops)
}

/// **空闲会话出站为 0，AEC 也不再「为了跑而打开麦克风」**。
///
/// 实测报告的故障是「电脑作服务端、没开采集，手机仍收到 ~30 KB/s」：旧实现里只要
/// 某个客户端勾了 AEC，就会把消完回声的近端编码后回传给该客户端。0.4.0 起参考 = 该客户端
/// 选定的系统回环，与「有没有本机目的地」无关，因此：
///
/// - (a) 只勾了 AEC、没点开始采集：AEC **确实在跑**（`hops > 0`、`reference_frames > 0`，
///   参考来自系统回环），但出站必须为 0——处理结果不会偷偷回传给这个客户端；
/// - (b) 既没勾 AEC 也没点开始采集：出站 0、`hops = 0`（没有 AEC 实例）。
///
/// 「参考来自系统回环、与该客户端声音落到哪里无关」由
/// [`aec_runs_per_client_with_system_loopback_reference`] 覆盖。
#[test]
fn idle_session_sends_no_audio_at_all() {
    let (bytes_aec, kbps_aec, hops_aec) = idle_server_probe("idle-aec", true);
    assert_eq!(
        bytes_aec, 0,
        "AEC-only idle server sent {bytes_aec} payload bytes"
    );
    assert_eq!(kbps_aec, 0.0, "AEC-only idle server reports a tx rate");
    assert!(
        hops_aec > 0,
        "AEC must run on the client uplink regardless of destinations (hops = {hops_aec})"
    );

    let (bytes_plain, kbps_plain, hops_plain) = idle_server_probe("idle-plain", false);
    assert_eq!(
        bytes_plain, 0,
        "idle server without AEC sent {bytes_plain} payload bytes"
    );
    assert_eq!(kbps_plain, 0.0, "idle server reports a tx rate");
    assert_eq!(
        hops_plain, 0,
        "no AEC client and no capture ⇒ nothing to cancel"
    );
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
            control: None,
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
