//! Tokio UDP bridge isolating network I/O from the audio pipeline threads.

use micweave_core::{Error, Result, TransportConfig, TransportRole};
use micweave_transport::{FrameType, Packet, UdpEndpoint};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc as tokio_mpsc;

#[derive(Debug, Clone)]
pub struct OutboundAudio {
    pub seq: u32,
    pub timestamp: u64,
    pub frame_type: FrameType,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct InboundPacket {
    pub seq: u32,
    pub timestamp: u64,
    pub frame_type: FrameType,
    pub payload: Vec<u8>,
}

/// Payload bytes crossing the socket, sampled by the status writer to report live throughput.
#[derive(Default)]
pub struct NetworkCounters {
    pub tx_bytes: AtomicU64,
    pub rx_bytes: AtomicU64,
}

impl NetworkCounters {
    pub fn tx_bytes(&self) -> u64 {
        self.tx_bytes.load(Ordering::Relaxed)
    }

    pub fn rx_bytes(&self) -> u64 {
        self.rx_bytes.load(Ordering::Relaxed)
    }
}

/// Cloneable sending handle used by outbound audio routes.
#[derive(Clone)]
pub struct OutboundSender {
    tx: tokio_mpsc::Sender<OutboundAudio>,
    dropped: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl OutboundSender {
    pub fn send(&self, msg: OutboundAudio) -> bool {
        if self.tx.try_send(msg).is_err() {
            self.dropped
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            false
        } else {
            true
        }
    }
}

pub struct NetworkBridge {
    pub outbound: OutboundSender,
    pub inbound: Option<Receiver<InboundPacket>>,
    pub local_addr: SocketAddr,
    /// Authenticated peer; `None` while a listener waits for (or has lost) its client.
    peer: Arc<Mutex<Option<SocketAddr>>>,
    /// Role this endpoint actually played (`listen` = server, `connect` = client).
    pub role: &'static str,
    pub dropped_outbound: std::sync::Arc<std::sync::atomic::AtomicU64>,
    pub counters: Arc<NetworkCounters>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl NetworkBridge {
    /// Current peer address; `None` when a listener has no authenticated client right now.
    pub fn peer_addr(&self) -> Option<SocketAddr> {
        self.peer.lock().ok().and_then(|p| *p)
    }

    /// Whether a peer is currently paired (drives the `connected` status flag).
    pub fn peer_connected(&self) -> bool {
        self.peer_addr().is_some()
    }

    /// Address shown in the UI: the live peer, or `waiting` when a listener is alone again.
    pub fn peer_display(&self) -> String {
        self.peer_addr()
            .map(|a| a.to_string())
            .unwrap_or_else(|| "waiting".into())
    }
}

impl Drop for NetworkBridge {
    fn drop(&mut self) {
        // Ask the network thread to leave, then wait for it: the UDP socket lives inside that
        // thread, so joining here is what guarantees the local port is free again *before* the
        // caller starts another session (otherwise a restart can hit "address in use").
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Spawn the network thread: bind (or connect), complete the handshake, then run a
/// full-duplex loop that exchanges audio packets and keepalives.
///
/// `stop` is the session stop flag. The thread watches it so that stopping a listener that is
/// still waiting for a client does not block `SessionHandle::shutdown` (which joins the session
/// thread) until the handshake timeout expires.
pub fn spawn_network_bridge(
    transport: &TransportConfig,
    stop: Arc<AtomicBool>,
) -> Result<NetworkBridge> {
    let (out_tx, mut out_rx) = tokio_mpsc::channel::<OutboundAudio>(256);
    let (in_tx, in_rx) = mpsc::sync_channel::<InboundPacket>(512);
    let (init_tx, init_rx) =
        mpsc::sync_channel::<Result<(SocketAddr, SocketAddr, &'static str)>>(1);
    let dropped_outbound = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let counters = Arc::new(NetworkCounters::default());
    let peer_slot: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));
    let cfg = transport.clone();
    let thread_stop = stop.clone();
    let thread_peer = peer_slot.clone();
    let thread_counters = counters.clone();
    let thread_dropped = dropped_outbound.clone();
    let thread = std::thread::Builder::new()
        .name("micweave-net".into())
        .spawn(move || {
            let net_stop = thread_stop.clone();
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = init_tx.send(Err(Error::Transport(format!("tokio runtime: {e}"))));
                    return;
                }
            };
            rt.block_on(async move {
                // The previous session may still be releasing the port; retry briefly
                // instead of failing the whole session.
                let endpoint =
                    match UdpEndpoint::bind_with_retry(&cfg.bind, 25, Duration::from_millis(100))
                        .await
                    {
                        Ok(ep) => ep,
                        Err(e) => {
                            let _ = init_tx.send(Err(e));
                            return;
                        }
                    };
                let local = endpoint.local_addr();
                let key = cfg.shared_key.as_ref().map(|k| k.as_bytes().to_vec());
                let role = cfg.effective_role();
                let mut watchdog = tokio::time::interval(Duration::from_millis(100));

                // ---- handshake (interruptible: a user may stop while waiting) ----
                let first_peer = match role {
                    TransportRole::Connect => {
                        let Some(raw) = cfg.peer.clone() else {
                            let _ = init_tx.send(Err(Error::Transport(
                                "transport.role = \"connect\" requires transport.peer".into(),
                            )));
                            return;
                        };
                        let addr: SocketAddr = match raw.parse() {
                            Ok(a) => a,
                            Err(e) => {
                                let _ = init_tx
                                    .send(Err(Error::Transport(format!("invalid peer {raw}: {e}"))));
                                return;
                            }
                        };
                        // One handshake future for the whole phase: rebuilding it on every
                        // watchdog tick would generate a fresh nonce each time and the ack of a
                        // previous hello would then fail verification.
                        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                        let handshake = endpoint.connect(addr, key.as_deref(), Duration::from_secs(5));
                        tokio::pin!(handshake);
                        loop {
                            tokio::select! {
                                res = &mut handshake => {
                                    match res {
                                        Ok(()) => break addr,
                                        Err(e) => {
                                            let _ = init_tx.send(Err(e));
                                            return;
                                        }
                                    }
                                }
                                _ = watchdog.tick() => {
                                    if net_stop.load(Ordering::Relaxed) {
                                        return;
                                    }
                                    if tokio::time::Instant::now() >= deadline {
                                        let _ = init_tx.send(Err(Error::Timeout));
                                        return;
                                    }
                                }
                            }
                        }
                    }
                    _ => loop {
                        tokio::select! {
                            res = endpoint.accept(key.as_deref()) => match res {
                                Ok(peer) => break peer,
                                Err(e) => {
                                    let _ = init_tx.send(Err(e));
                                    return;
                                }
                            },
                            _ = watchdog.tick() => {
                                if net_stop.load(Ordering::Relaxed) {
                                    return;
                                }
                            }
                        }
                    },
                };
                if let Ok(mut slot) = thread_peer.lock() {
                    *slot = Some(first_peer);
                }
                if init_tx
                    .send(Ok((local, first_peer, role.as_str())))
                    .is_err()
                {
                    return;
                }
                tracing::info!(%local, peer = %first_peer, role = role.as_str(), "network bridge established");

                let stream_id = cfg.stream_id;
                let keepalive_ms = cfg.keepalive_ms.max(100);
                let mut ticker = tokio::time::interval(Duration::from_millis(keepalive_ms));
                // A peer that stops sending keepalives is considered gone; the listener then
                // waits for a fresh hello instead of blasting audio into a dead address.
                let peer_timeout = Duration::from_millis((keepalive_ms * 3).max(3_000));
                let mut last_rx = Instant::now();
                let mut ka_seq: u32 = 0;
                loop {
                    tokio::select! {
                        outbound = out_rx.recv() => {
                            let Some(msg) = outbound else { break };
                            let dest = thread_peer.lock().ok().and_then(|p| *p);
                            let Some(dest) = dest else {
                                thread_dropped.fetch_add(1, Ordering::Relaxed);
                                continue;
                            };
                            let bytes = msg.payload.len() as u64;
                            if let Ok(packet) = Packet::new(
                                stream_id,
                                msg.seq,
                                msg.timestamp,
                                msg.frame_type,
                                msg.payload,
                            ) {
                                match endpoint.send_packet(dest, &packet).await {
                                    Ok(()) => {
                                        thread_counters.tx_bytes.fetch_add(bytes, Ordering::Relaxed);
                                    }
                                    Err(e) => tracing::debug!(error = %e, "udp send failed"),
                                }
                            }
                        }
                        received = endpoint.recv_packet() => {
                            let Ok((from, pkt)) = received else { continue };
                            match pkt.header.frame_type {
                                FrameType::Hello => {
                                    // Only a listener re-pairs. This is what makes a client
                                    // restart work: the surviving side keeps listening instead
                                    // of staying pinned to the old address.
                                    if role == TransportRole::Listen
                                        && endpoint
                                            .handle_hello(from, &pkt.payload, key.as_deref())
                                            .await
                                    {
                                        let switched = switch_peer(&thread_peer, Some(from));
                                        last_rx = Instant::now();
                                        if switched {
                                            tracing::info!(%from, "peer paired; resetting the receive path");
                                            reset_receive_path(&in_tx);
                                        }
                                    }
                                    continue;
                                }
                                FrameType::HelloAck | FrameType::Keepalive => {
                                    if peer_is(&thread_peer, from) {
                                        last_rx = Instant::now();
                                    }
                                    continue;
                                }
                                FrameType::Bye => {
                                    if !peer_is(&thread_peer, from) {
                                        continue;
                                    }
                                    if role == TransportRole::Listen {
                                        switch_peer(&thread_peer, None);
                                        tracing::info!(%from, "peer disconnected; waiting for a new client");
                                        reset_receive_path(&in_tx);
                                    } else {
                                        break;
                                    }
                                    continue;
                                }
                                _ => {}
                            }
                            if !peer_is(&thread_peer, from) {
                                continue;
                            }
                            last_rx = Instant::now();
                            thread_counters
                                .rx_bytes
                                .fetch_add(pkt.payload.len() as u64, Ordering::Relaxed);
                            let inbound = InboundPacket {
                                seq: pkt.header.seq,
                                timestamp: pkt.header.timestamp,
                                frame_type: pkt.header.frame_type,
                                payload: pkt.payload,
                            };
                            if in_tx.try_send(inbound).is_err() {
                                tracing::debug!("inbound packet queue full, dropping");
                            }
                        }
                        _ = ticker.tick() => {
                            if let Some(dest) = thread_peer.lock().ok().and_then(|p| *p) {
                                let _ = endpoint.send_keepalive(dest, stream_id, ka_seq, 0).await;
                                ka_seq = ka_seq.wrapping_add(1);
                            }
                        }
                        _ = watchdog.tick() => {
                            if net_stop.load(Ordering::Relaxed) {
                                break;
                            }
                            if role == TransportRole::Listen
                                && last_rx.elapsed() > peer_timeout
                            {
                                if switch_peer(&thread_peer, None) {
                                    tracing::info!("peer silent; waiting for a new client");
                                    reset_receive_path(&in_tx);
                                }
                                last_rx = Instant::now();
                            }
                        }
                    }
                }
                // Say goodbye so the other side can return to its waiting state immediately.
                if let Some(peer) = thread_peer.lock().ok().and_then(|p| *p) {
                    let _ = endpoint.send_packet(peer, &Packet::bye(stream_id)).await;
                }
            });
        })
        .map_err(|e| Error::Transport(format!("spawn network thread: {e}")))?;
    let (local_addr, _peer_addr, role) = init_rx
        .recv_timeout(Duration::from_secs(10))
        .map_err(|_| Error::Timeout)??;
    Ok(NetworkBridge {
        outbound: OutboundSender {
            tx: out_tx,
            dropped: dropped_outbound.clone(),
        },
        inbound: Some(in_rx),
        local_addr,
        peer: peer_slot,
        role,
        dropped_outbound,
        counters,
        stop,
        thread: Some(thread),
    })
}

/// Replace the paired peer; returns `true` when the address actually changed.
fn switch_peer(slot: &Arc<Mutex<Option<SocketAddr>>>, next: Option<SocketAddr>) -> bool {
    match slot.lock() {
        Ok(mut guard) => {
            if *guard == next {
                false
            } else {
                *guard = next;
                true
            }
        }
        Err(_) => false,
    }
}

fn peer_is(slot: &Arc<Mutex<Option<SocketAddr>>>, addr: SocketAddr) -> bool {
    slot.lock().ok().and_then(|p| *p) == Some(addr)
}

/// Tell the receive route that the stream restarted (new peer, or none): the jitter buffer has
/// to re-anchor its sequence numbers, otherwise every packet of the new stream looks "too old".
fn reset_receive_path(in_tx: &mpsc::SyncSender<InboundPacket>) {
    let _ = in_tx.try_send(InboundPacket {
        seq: 0,
        timestamp: 0,
        frame_type: FrameType::Hello,
        payload: Vec::new(),
    });
}
