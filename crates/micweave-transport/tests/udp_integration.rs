//! End-to-end transport tests over real loopback UDP sockets.
//!
//! These cover the pairing handshake, authenticated audio transport, simultaneous streams,
//! network impairment recovery and the bidirectional impairment proxy.

use micweave_core::signal::{power_db, sine_blocks};
use micweave_core::{AudioFormat, Error};
use micweave_transport::{
    FrameType, Netem, NetemConfig, OpusEncoder, Packet, ReceiverPipeline, UdpEndpoint,
};
use std::time::Duration;

fn encode_frames(frames: usize) -> (AudioFormat, Vec<Vec<u8>>) {
    let format = AudioFormat::mono(48_000);
    let mut enc = OpusEncoder::new(format, 20, 32_000, true).unwrap();
    enc.set_packet_loss_percent(10).unwrap();
    let tone = sine_blocks(440.0, 48_000, frames as f32 * 0.02);
    let mut buf = vec![0u8; 512];
    let mut packets = Vec::with_capacity(frames);
    for chunk in tone.chunks_exact(960).take(frames) {
        let n = enc.encode(chunk, &mut buf).unwrap();
        packets.push(buf[..n].to_vec());
    }
    (format, packets)
}

/// One packet on the receiver timeline.
struct Feed {
    at_ms: f64,
    seq: u32,
    timestamp: u64,
    frame_type: FrameType,
    payload: Vec<u8>,
}

/// Drive a receiver pipeline in real time: packets are pushed as their arrival time is
/// reached and the playout clock is advanced in 1 ms steps. Pushing a whole burst before any
/// playout would overflow the bounded jitter buffer, which never happens on a live link.
fn play(rx: &mut ReceiverPipeline, mut feed: Vec<Feed>, until_ms: f64) -> Vec<f32> {
    feed.sort_by(|a, b| a.at_ms.partial_cmp(&b.at_ms).unwrap());
    let mut iter = feed.into_iter().peekable();
    let mut out = [0.0f32; 960];
    let mut played = Vec::new();
    let mut now = 0.0;
    while now < until_ms {
        while iter.peek().map(|f| f.at_ms <= now).unwrap_or(false) {
            let f = iter.next().unwrap();
            rx.push(f.seq, f.timestamp, f.frame_type, f.payload, f.at_ms);
        }
        if rx.pull(now, &mut out).is_some() {
            played.extend_from_slice(&out);
        }
        // 全部包都已入队且队列播空：之后再拉到的都是「对端停止发送」之后的尾音补偿帧
        // （接收端的播放时钟不会因为缓冲空就停），不属于本次回放。
        if iter.peek().is_none() && rx.pending_packets() == 0 {
            break;
        }
        now += 1.0;
    }
    played
}

#[tokio::test]
async fn pairing_with_shared_key_and_audio_roundtrip() {
    let server = UdpEndpoint::bind("127.0.0.1:0").await.unwrap();
    let server_addr = server.local_addr();
    let key = b"integration-pairing-key".to_vec();

    let acceptor = {
        let endpoint = server.clone();
        let key = key.clone();
        tokio::spawn(async move { endpoint.accept(Some(&key)).await.unwrap() })
    };
    let client = UdpEndpoint::bind("127.0.0.1:0").await.unwrap();
    client
        .connect(server_addr, Some(&key), Duration::from_secs(3))
        .await
        .unwrap();
    assert_eq!(acceptor.await.unwrap().0, client.local_addr());

    let (format, packets) = encode_frames(20);
    for (i, payload) in packets.iter().enumerate() {
        client
            .send_audio(
                server_addr,
                7,
                i as u32,
                i as u64 * 960,
                FrameType::Opus,
                payload,
            )
            .await
            .unwrap();
    }

    let mut rx = ReceiverPipeline::new(format, 20, 60, 40, 80, true).unwrap();
    let mut feed = Vec::new();
    let mut received = 0usize;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while received < packets.len() {
        let (from, packet) = tokio::time::timeout_at(deadline, server.recv_packet())
            .await
            .expect("audio packets must arrive")
            .unwrap();
        assert_eq!(from, client.local_addr());
        assert_eq!(packet.header.stream_id, 7);
        assert_eq!(packet.header.frame_type, FrameType::Opus);
        feed.push(Feed {
            at_ms: packet.header.seq as f64 * 20.0,
            seq: packet.header.seq,
            timestamp: packet.header.timestamp,
            frame_type: packet.header.frame_type,
            payload: packet.payload,
        });
        received += 1;
    }
    let played = play(&mut rx, feed, packets.len() as f64 * 20.0 + 300.0);
    assert_eq!(rx.stats().normal, packets.len() as u64);
    assert_eq!(rx.stats().plc, 0);
    assert_eq!(played.len(), packets.len() * 960);
    assert!(
        power_db(&played[960 * 3..]) > -25.0,
        "decoded power {}",
        power_db(&played[960 * 3..])
    );
}

#[tokio::test]
async fn unauthorized_client_is_rejected_and_server_stays_usable() {
    let server = UdpEndpoint::bind("127.0.0.1:0").await.unwrap();
    let server_addr = server.local_addr();
    let acceptor = {
        let endpoint = server.clone();
        tokio::spawn(async move { endpoint.accept(Some(b"correct-key-123")).await })
    };

    let intruder = UdpEndpoint::bind("127.0.0.1:0").await.unwrap();
    let err = intruder
        .connect(server_addr, Some(b"wrong-key-4567"), Duration::from_secs(2))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::AuthenticationFailed), "{err:?}");

    // The server must keep serving after rejecting the unauthorized hello. The authorized
    // client has to connect before awaiting the acceptor, which only resolves on a valid hello.
    let client = UdpEndpoint::bind("127.0.0.1:0").await.unwrap();
    client
        .connect(
            server_addr,
            Some(b"correct-key-123"),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
    let peer = acceptor.await.unwrap().unwrap();
    assert_eq!(peer.0, client.local_addr());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_pairs_and_stream_ids_do_not_block() {
    async fn exchange(tag: u8) -> (usize, usize) {
        let server = UdpEndpoint::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr();
        let acceptor = {
            let endpoint = server.clone();
            tokio::spawn(async move { endpoint.accept(None).await.unwrap() })
        };
        let client = UdpEndpoint::bind("127.0.0.1:0").await.unwrap();
        client
            .connect(addr, None, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(acceptor.await.unwrap().0, client.local_addr());

        // Two logical streams multiplexed over one socket.
        for i in 0..25u32 {
            let stream_id = if i % 2 == 0 { 1 } else { 2 };
            client
                .send_audio(
                    addr,
                    stream_id,
                    i,
                    i as u64 * 960,
                    FrameType::Pcm,
                    &[tag, i as u8],
                )
                .await
                .unwrap();
        }
        let mut stream1 = 0usize;
        let mut stream2 = 0usize;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while stream1 + stream2 < 25 {
            let (from, packet) = tokio::time::timeout_at(deadline, server.recv_packet())
                .await
                .expect("all multiplexed packets must arrive")
                .unwrap();
            assert_eq!(from, client.local_addr());
            assert_eq!(packet.payload[0], tag);
            match packet.header.stream_id {
                1 => stream1 += 1,
                2 => stream2 += 1,
                other => panic!("unexpected stream id {other}"),
            }
        }
        (stream1, stream2)
    }

    let (a, b) = tokio::join!(exchange(0xA1), exchange(0xB2));
    assert_eq!(a, (13, 12));
    assert_eq!(b, (13, 12));
}

#[test]
fn impaired_network_still_yields_continuous_audio() {
    let (format, payloads) = encode_frames(60);
    let mut wire = Vec::with_capacity(payloads.len());
    for (i, payload) in payloads.iter().enumerate() {
        let packet = Packet::new(
            1,
            i as u32,
            i as u64 * 960,
            FrameType::Opus,
            payload.clone(),
        )
        .unwrap()
        .encode()
        .unwrap();
        wire.push((i as f64 * 20.0, packet));
    }

    let cfg = NetemConfig {
        delay_ms: 20.0,
        jitter_ms: 5.0,
        loss_rate: 0.1,
        duplicate_rate: 0.02,
        reorder_rate: 0.1,
    };
    let mut netem = Netem::new(cfg, 7).unwrap();
    let deliveries = netem.simulate(wire);
    assert!(netem.stats().dropped > 0, "{:?}", netem.stats());
    assert!(netem.stats().reordered > 0, "{:?}", netem.stats());

    let mut rx = ReceiverPipeline::new(format, 20, 60, 40, 80, true).unwrap();
    let mut feed = Vec::with_capacity(deliveries.len());
    for delivery in &deliveries {
        let packet = Packet::decode(&delivery.payload).unwrap();
        feed.push(Feed {
            at_ms: delivery.at_ms,
            seq: packet.header.seq,
            timestamp: packet.header.timestamp,
            frame_type: packet.header.frame_type,
            payload: packet.payload,
        });
    }

    let until_ms = payloads.len() as f64 * 20.0 + 400.0;
    let audio = play(&mut rx, feed, until_ms);
    let frames = audio.len() / 960;
    assert!(
        (payloads.len() - 8..=payloads.len()).contains(&frames),
        "played {frames} of {} frames",
        payloads.len()
    );
    assert!(audio.iter().all(|s| s.is_finite()));
    let stats = rx.stats();
    let recovered = stats.normal + stats.fec;
    assert!(
        recovered as f64 / frames as f64 > 0.85,
        "normal={} fec={} plc={} frames={frames}",
        stats.normal,
        stats.fec,
        stats.plc
    );
    assert!(
        power_db(&audio[960 * 5..960 * 25]) > -35.0,
        "impaired audio power {}",
        power_db(&audio[960 * 5..960 * 25])
    );
}

#[tokio::test]
async fn netem_proxy_impairs_a_live_udp_session() {
    let server = UdpEndpoint::bind("127.0.0.1:0").await.unwrap();
    let server_addr = server.local_addr();
    let proxy = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy.local_addr().unwrap();
    drop(proxy);

    let cfg = NetemConfig {
        delay_ms: 5.0,
        jitter_ms: 1.0,
        loss_rate: 0.0,
        duplicate_rate: 0.0,
        reorder_rate: 0.0,
    };
    let proxy_task = tokio::spawn(async move {
        micweave_transport::run_netem_proxy(proxy_addr, server_addr, cfg, 11).await
    });

    let acceptor = {
        let endpoint = server.clone();
        tokio::spawn(async move { endpoint.accept(None).await.unwrap() })
    };
    let client = UdpEndpoint::bind("127.0.0.1:0").await.unwrap();
    client
        .connect(proxy_addr, None, Duration::from_secs(3))
        .await
        .unwrap();
    let peer = acceptor.await.unwrap().0;

    let (_, payloads) = encode_frames(5);
    for (i, payload) in payloads.iter().enumerate() {
        client
            .send_audio(
                proxy_addr,
                1,
                i as u32,
                i as u64 * 960,
                FrameType::Opus,
                payload,
            )
            .await
            .unwrap();
    }
    // The server sees the proxy as its peer; packets must still traverse the impairment proxy.
    for _ in 0..payloads.len() {
        let (from, packet) = tokio::time::timeout(Duration::from_secs(3), server.recv_packet())
            .await
            .expect("proxied packet must arrive")
            .unwrap();
        assert_eq!(from, peer);
        assert_eq!(packet.header.frame_type, FrameType::Opus);
    }
    proxy_task.abort();
}
