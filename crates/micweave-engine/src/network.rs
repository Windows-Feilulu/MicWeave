//! Tokio UDP bridge isolating network I/O from the audio pipeline threads.

use micweave_core::{Error, Result, TransportConfig, TransportRole};
use micweave_transport::{FrameType, Packet, UdpEndpoint};
use std::net::SocketAddr;
use std::sync::mpsc::{self, Receiver};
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
    pub peer_addr: SocketAddr,
    /// Role this endpoint actually played (`listen` = server, `connect` = client).
    pub role: &'static str,
    pub dropped_outbound: std::sync::Arc<std::sync::atomic::AtomicU64>,
    _thread: Option<std::thread::JoinHandle<()>>,
}

/// Spawn the network thread: bind (or connect), complete the handshake, then run a
/// full-duplex loop that exchanges audio packets and keepalives.
pub fn spawn_network_bridge(transport: &TransportConfig) -> Result<NetworkBridge> {
    let (out_tx, mut out_rx) = tokio_mpsc::channel::<OutboundAudio>(256);
    let (in_tx, in_rx) = mpsc::sync_channel::<InboundPacket>(512);
    let (init_tx, init_rx) =
        mpsc::sync_channel::<Result<(SocketAddr, SocketAddr, &'static str)>>(1);
    let dropped_outbound = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let cfg = transport.clone();
    let thread = std::thread::Builder::new()
        .name("micweave-net".into())
        .spawn(move || {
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
                let endpoint = match UdpEndpoint::bind(&cfg.bind).await {
                    Ok(ep) => ep,
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                        return;
                    }
                };
                let local = endpoint.local_addr();
                let key = cfg.shared_key.as_ref().map(|k| k.as_bytes().to_vec());
                let role = cfg.effective_role();
                let peer = match role {
                    TransportRole::Connect => {
                        let Some(p) = &cfg.peer else {
                            let _ = init_tx.send(Err(Error::Transport(
                                "transport.role = \"connect\" requires transport.peer".into(),
                            )));
                            return;
                        };
                        let addr: SocketAddr = match p.parse() {
                            Ok(a) => a,
                            Err(e) => {
                                let _ = init_tx
                                    .send(Err(Error::Transport(format!("invalid peer {p}: {e}"))));
                                return;
                            }
                        };
                        if let Err(e) = endpoint
                            .connect(addr, key.as_deref(), Duration::from_secs(5))
                            .await
                        {
                            let _ = init_tx.send(Err(e));
                            return;
                        }
                        addr
                    }
                    _ => match endpoint.accept(key.as_deref()).await {
                        Ok(a) => a,
                        Err(e) => {
                            let _ = init_tx.send(Err(e));
                            return;
                        }
                    },
                };
                if init_tx.send(Ok((local, peer, role.as_str()))).is_err() {
                    return;
                }
                tracing::info!(%local, %peer, role = role.as_str(), "network bridge established");
                let stream_id = cfg.stream_id;
                let keepalive_ms = cfg.keepalive_ms.max(100);
                let mut ticker =
                    tokio::time::interval(Duration::from_millis(keepalive_ms));
                let start = Instant::now();
                let mut ka_seq: u32 = 0;
                loop {
                    tokio::select! {
                        outbound = out_rx.recv() => {
                            let Some(msg) = outbound else { break };
                            if let Ok(packet) = Packet::new(stream_id, msg.seq, msg.timestamp, msg.frame_type, msg.payload) {
                                if let Err(e) = endpoint.send_packet(peer, &packet).await {
                                    tracing::debug!(error = %e, "udp send failed");
                                }
                            }
                        }
                        received = endpoint.recv_packet() => {
                            let Ok((from, pkt)) = received else { continue };
                            if from != peer { continue; }
                            match pkt.header.frame_type {
                                FrameType::Keepalive | FrameType::Hello | FrameType::HelloAck => continue,
                                FrameType::Bye => break,
                                _ => {
                                    let _ = start.elapsed();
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
                            }
                        }
                        _ = ticker.tick() => {
                            let _ = endpoint.send_keepalive(peer, stream_id, ka_seq, 0).await;
                            ka_seq = ka_seq.wrapping_add(1);
                        }
                    }
                }
                let _ = endpoint.send_packet(peer, &Packet::bye(stream_id)).await;
            });
        })
        .map_err(|e| Error::Transport(format!("spawn network thread: {e}")))?;
    let (local_addr, peer_addr, role) = init_rx
        .recv_timeout(Duration::from_secs(10))
        .map_err(|_| Error::Timeout)??;
    Ok(NetworkBridge {
        outbound: OutboundSender {
            tx: out_tx,
            dropped: dropped_outbound.clone(),
        },
        inbound: Some(in_rx),
        local_addr,
        peer_addr,
        role,
        dropped_outbound,
        _thread: Some(thread),
    })
}
