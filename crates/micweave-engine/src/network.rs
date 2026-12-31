//! Tokio UDP bridge isolating network I/O from the audio pipeline threads.
//!
//! 服务端（`listen`）可以在同一个端口上同时接入多个客户端：每个 `Hello` 分配一个
//! `ClientId`（1..=65535），并通过 `HelloAck` 报文头的 `stream_id` 下发。上行音频用
//! `stream_id = ClientId` 区分来源，下行音频由 `OutboundAudio::target` 指定收件客户端。

use micweave_core::{Error, Result, TransportConfig, TransportRole};
use micweave_transport::{FrameType, Packet, UdpEndpoint};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc as tokio_mpsc;

/// 服务端给客户端分配的编号（1..=65535）。`0` 保留给「对端是服务端」。
pub type ClientId = u16;

/// 客户端视角里服务端的编号：客户端只连一个服务端，用固定编号表示它。
pub const SERVER_PEER: ClientId = 0;

#[derive(Debug, Clone)]
pub struct OutboundAudio {
    /// 收件客户端；`None` = 发给所有已配对客户端（客户端角色时只有服务端一个对端）。
    pub target: Option<ClientId>,
    /// 下行流的编号（服务端按「源」分配）；客户端角色由网桥改写成本端 ClientId。
    pub stream_id: u16,
    pub seq: u32,
    pub timestamp: u64,
    pub frame_type: FrameType,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct InboundPacket {
    /// 发送方编号：服务端视角是客户端 id；客户端视角是 [`SERVER_PEER`]。
    pub peer: ClientId,
    /// 发送方使用的流编号（服务端视角等于该客户端的 `ClientId`）。
    pub stream: u16,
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
    dropped: Arc<AtomicU64>,
}

impl OutboundSender {
    pub fn send(&self, msg: OutboundAudio) -> bool {
        if self.tx.try_send(msg).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            false
        } else {
            true
        }
    }
}

/// 已配对客户端的只读快照（界面用）。
#[derive(Debug, Clone)]
pub struct ClientSnapshot {
    pub id: ClientId,
    pub addr: String,
    pub name: Option<String>,
    /// 该客户端自会话开始累计收发的负载字节数。
    pub tx_bytes: u64,
    pub rx_bytes: u64,
    /// 距最后一包**音频**过去多少毫秒（`None` = 从未收到音频）。
    ///
    /// 由网络线程直接按收到的包记录，不依赖引擎解码流的生命周期，因此不会因为
    /// 抖动缓冲重建、路由刷新等原因抖动，「对端正在采集」的判据是稳定的。
    pub audio_age_ms: Option<f64>,
    /// 收到的音频包总数。
    pub rx_frames: u64,
    /// 音频序号跳变（step > 1）次数与跳过的帧数合计。
    ///
    /// 计入这里说明**对端的序号本身不连续**，接收端抖动缓冲会把中间当成丢包走 PLC；
    /// 全为 0 则说明序号是连续的，问题在接收端的缓冲/播放逻辑。
    pub seq_jumps: u64,
    pub seq_jump_frames: u64,
    /// 序号重复（step == 0）与回退（step < 0）次数。
    pub seq_duplicates: u64,
    pub seq_backwards: u64,
}

#[derive(Debug, Clone)]
struct ClientRecord {
    id: ClientId,
    addr: SocketAddr,
    name: Option<String>,
    last_rx: Instant,
    /// 最后一包 Opus 音频的到达时间（只统计音频，保活/测试包不算）。
    last_audio: Option<Instant>,
    tx_bytes: u64,
    rx_bytes: u64,
    rx_frames: u64,
    last_seq: Option<u32>,
    seq_jumps: u64,
    seq_jump_frames: u64,
    seq_duplicates: u64,
    seq_backwards: u64,
}

impl ClientRecord {
    fn new(id: ClientId, addr: SocketAddr, name: Option<String>) -> Self {
        Self {
            id,
            addr,
            name,
            last_rx: Instant::now(),
            last_audio: None,
            tx_bytes: 0,
            rx_bytes: 0,
            rx_frames: 0,
            last_seq: None,
            seq_jumps: 0,
            seq_jump_frames: 0,
            seq_duplicates: 0,
            seq_backwards: 0,
        }
    }

    fn snapshot(&self) -> ClientSnapshot {
        ClientSnapshot {
            id: self.id,
            addr: self.addr.to_string(),
            name: self.name.clone(),
            tx_bytes: self.tx_bytes,
            rx_bytes: self.rx_bytes,
            audio_age_ms: self
                .last_audio
                .map(|at| at.elapsed().as_secs_f64() * 1000.0),
            rx_frames: self.rx_frames,
            seq_jumps: self.seq_jumps,
            seq_jump_frames: self.seq_jump_frames,
            seq_duplicates: self.seq_duplicates,
            seq_backwards: self.seq_backwards,
        }
    }
}

type Registry = Arc<Mutex<BTreeMap<ClientId, ClientRecord>>>;

pub struct NetworkBridge {
    pub outbound: OutboundSender,
    pub inbound: Option<Receiver<InboundPacket>>,
    pub local_addr: SocketAddr,
    /// 当前已配对的客户端（服务端角色）或服务端（客户端角色，编号 [`SERVER_PEER`]）。
    clients: Registry,
    /// Role this endpoint actually played (`listen` = server, `connect` = client).
    pub role: &'static str,
    /// 本端在服务端侧登记的编号（客户端角色由握手得到；服务端为 `0`）。
    pub self_id: ClientId,
    pub dropped_outbound: Arc<AtomicU64>,
    /// 入站队列满被丢掉的包数（会话线程跟不上网络线程时增长）。
    dropped_inbound: Arc<AtomicU64>,
    pub counters: Arc<NetworkCounters>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl NetworkBridge {
    /// 已配对的客户端列表（按编号排序）。
    pub fn clients(&self) -> Vec<ClientSnapshot> {
        match self.clients.lock() {
            Ok(guard) => guard.values().map(|c| c.snapshot()).collect(),
            Err(_) => Vec::new(),
        }
    }

    /// 客户端数量（服务端视角）。
    pub fn client_count(&self) -> usize {
        self.clients.lock().map(|g| g.len()).unwrap_or(0)
    }

    /// 第一个已配对客户端的地址；`None` 表示当前没有对端。
    pub fn peer_addr(&self) -> Option<SocketAddr> {
        self.clients
            .lock()
            .ok()
            .and_then(|g| g.values().next().map(|c| c.addr))
    }

    /// Whether a peer is currently paired (drives the `connected` status flag).
    pub fn peer_connected(&self) -> bool {
        self.peer_addr().is_some()
    }

    /// 入站队列溢出的包数（诊断用）。
    pub fn dropped_inbound(&self) -> u64 {
        self.dropped_inbound.load(Ordering::Relaxed)
    }

    /// Address shown in the UI: the live peer, or `waiting` when a listener is alone again.
    pub fn peer_display(&self) -> String {
        match self.clients.lock() {
            Ok(guard) if guard.len() == 1 => guard
                .values()
                .next()
                .map(|c| c.addr.to_string())
                .unwrap_or_else(|| "waiting".into()),
            Ok(guard) if guard.len() > 1 => format!("{} clients", guard.len()),
            _ => "waiting".into(),
        }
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
    let (out_tx, mut out_rx) = tokio_mpsc::channel::<OutboundAudio>(1024);
    let (in_tx, in_rx) = mpsc::sync_channel::<InboundPacket>(1024);
    let (init_tx, init_rx) = mpsc::sync_channel::<Result<(SocketAddr, &'static str, ClientId)>>(1);
    let dropped_outbound = Arc::new(AtomicU64::new(0));
    let dropped_inbound = Arc::new(AtomicU64::new(0));
    let counters = Arc::new(NetworkCounters::default());
    let registry: Registry = Arc::new(Mutex::new(BTreeMap::new()));
    let cfg = transport.clone();
    let thread_stop = stop.clone();
    let thread_registry = registry.clone();
    let thread_counters = counters.clone();
    let thread_dropped = dropped_outbound.clone();
    let thread_dropped_in = dropped_inbound.clone();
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
                let mut next_id: ClientId = 1;
                let mut self_id: ClientId = 0;

                // ---- handshake (interruptible: a user may stop while waiting) ----
                match role {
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
                        let handshake = endpoint.connect_as(
                            addr,
                            key.as_deref(),
                            Duration::from_secs(5),
                            cfg.client_name.as_deref(),
                        );
                        tokio::pin!(handshake);
                        let assigned = loop {
                            tokio::select! {
                                res = &mut handshake => {
                                    match res {
                                        Ok(id) => break id,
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
                        };
                        self_id = if assigned == 0 { cfg.stream_id } else { assigned };
                        // 客户端只连一个服务端，用固定编号登记，界面上显示成「服务端」。
                        if let Ok(mut guard) = thread_registry.lock() {
                            guard.insert(
                                SERVER_PEER,
                                ClientRecord::new(SERVER_PEER, addr, Some("server".into())),
                            );
                        }
                    }
                    _ => loop {
                        tokio::select! {
                            res = endpoint.accept_as(key.as_deref(), next_id) => match res {
                                Ok((peer, name)) => {
                                    if let Ok(mut guard) = thread_registry.lock() {
                                        guard.insert(next_id, ClientRecord::new(next_id, peer, name));
                                    }
                                    next_id = next_id.wrapping_add(1).max(1);
                                    break;
                                }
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
                }
                if init_tx.send(Ok((local, role.as_str(), self_id))).is_err() {
                    return;
                }
                tracing::info!(%local, role = role.as_str(), self_id, "network bridge established");

                let keepalive_ms = cfg.keepalive_ms.max(100);
                let mut ticker = tokio::time::interval(Duration::from_millis(keepalive_ms));
                // A peer that stops sending keepalives is considered gone; the listener then
                // drops it instead of blasting audio into a dead address.
                let peer_timeout = Duration::from_millis((keepalive_ms * 3).max(3_000));
                let mut ka_seq: u32 = 0;
                loop {
                    tokio::select! {
                        outbound = out_rx.recv() => {
                            let Some(msg) = outbound else { break };
                            let targets: Vec<(ClientId, SocketAddr)> = match thread_registry.lock() {
                                Ok(guard) => match msg.target {
                                    Some(id) => guard
                                        .get(&id)
                                        .map(|c| vec![(c.id, c.addr)])
                                        .unwrap_or_default(),
                                    None => guard.values().map(|c| (c.id, c.addr)).collect(),
                                },
                                Err(_) => Vec::new(),
                            };
                            if targets.is_empty() {
                                thread_dropped.fetch_add(1, Ordering::Relaxed);
                                continue;
                            }
                            // 客户端角色：上行流编号必须是自己被分配的 ClientId。
                            let stream_id = if role == TransportRole::Connect {
                                self_id
                            } else {
                                msg.stream_id
                            };
                            let bytes = msg.payload.len() as u64;
                            for (id, dest) in targets {
                                let Ok(packet) = Packet::new(
                                    stream_id,
                                    msg.seq,
                                    msg.timestamp,
                                    msg.frame_type,
                                    msg.payload.clone(),
                                ) else {
                                    continue;
                                };
                                match endpoint.send_packet(dest, &packet).await {
                                    Ok(()) => {
                                        thread_counters.tx_bytes.fetch_add(bytes, Ordering::Relaxed);
                                        if let Ok(mut guard) = thread_registry.lock() {
                                            if let Some(record) = guard.get_mut(&id) {
                                                record.tx_bytes += bytes;
                                            }
                                        }
                                    }
                                    Err(e) => tracing::debug!(error = %e, "udp send failed"),
                                }
                            }
                        }
                        received = endpoint.recv_packet() => {
                            let Ok((from, pkt)) = received else { continue };
                            match pkt.header.frame_type {
                                FrameType::Hello => {
                                    // 只有服务端接受握手。每个 hello 都分配（或复用）一个
                                    // 客户端编号，因此新客户端随时能加入，不影响别人。
                                    if role != TransportRole::Listen {
                                        continue;
                                    }
                                    let existing = thread_registry.lock().ok().and_then(|g| {
                                        g.iter()
                                            .find(|(_, c)| c.addr == from)
                                            .map(|(id, _)| *id)
                                    });
                                    let id = existing.unwrap_or(next_id);
                                    if let Some(name) = endpoint
                                        .handle_hello(from, &pkt.payload, key.as_deref(), id)
                                        .await
                                    {
                                        if existing.is_none() {
                                            next_id = next_id.wrapping_add(1).max(1);
                                        }
                                        if let Ok(mut guard) = thread_registry.lock() {
                                            let record = guard.entry(id).or_insert_with(|| {
                                                ClientRecord::new(id, from, name.clone())
                                            });
                                            record.last_rx = Instant::now();
                                            if record.name.is_none() {
                                                record.name = name;
                                            }
                                        }
                                        tracing::info!(%from, client = id, "client paired");
                                        // 只有真正换了地址才复位接收路径：客户端握手会重发
                                        // 同一个 hello，重复复位会让抖动缓冲一直重建。
                                        if existing.is_none() {
                                            reset_receive_path(&in_tx, id);
                                        }
                                    }
                                    continue;
                                }
                                FrameType::HelloAck | FrameType::Keepalive => {
                                    mark_seen(&thread_registry, from);
                                    continue;
                                }
                                FrameType::Bye => {
                                    let id = thread_registry.lock().ok().and_then(|g| {
                                        g.values().find(|c| c.addr == from).map(|c| c.id)
                                    });
                                    let Some(id) = id else { continue };
                                    if let Ok(mut guard) = thread_registry.lock() {
                                        guard.remove(&id);
                                    }
                                    if role == TransportRole::Listen {
                                        tracing::info!(%from, client = id, "client said goodbye");
                                        reset_receive_path(&in_tx, id);
                                    } else {
                                        break;
                                    }
                                    continue;
                                }
                                _ => {}
                            }
                            let mut registered: Option<ClientId> = None;
                            let id = thread_registry.lock().ok().and_then(|mut g| {
                                // 未知地址的上行包：Hello 是单个 UDP 包，丢一次（或服务端还没
                                // bind 完就收到）就再也不会重发，客户端那边照样显示「已连接」，
                                // 服务端却没有任何记录——界面看不到客户端、音频也被静默丢弃，
                                // 必须重启服务端才好。这里补登记，保证「收到包 = 界面上可见」。
                                if !g.values().any(|c| c.addr == from) {
                                    if role != TransportRole::Listen {
                                        return None;
                                    }
                                    let id = next_id;
                                    next_id = next_id.wrapping_add(1).max(1);
                                    g.insert(id, ClientRecord::new(id, from, None));
                                    registered = Some(id);
                                    tracing::info!(%from, client = id, "registered client from inbound packet");
                                }
                                g.values_mut().find(|c| c.addr == from).map(|c| {
                                    c.last_rx = Instant::now();
                                    if pkt.header.frame_type == FrameType::Opus {
                                        c.last_audio = Some(Instant::now());
                                        // 记录对端音频序号是否连续：序号跳变会让接收端抖动缓冲
                                        // 以为中间丢了包，从而整段走 PLC（补偿）。
                                        let seq = pkt.header.seq;
                                        if let Some(prev) = c.last_seq {
                                            let step = seq.wrapping_sub(prev) as i32;
                                            if step == 0 {
                                                c.seq_duplicates += 1;
                                            } else if step < 0 {
                                                c.seq_backwards += 1;
                                            } else if step > 1 {
                                                c.seq_jumps += 1;
                                                c.seq_jump_frames += (step - 1) as u64;
                                            }
                                        }
                                        c.last_seq = Some(seq);
                                        c.rx_frames += 1;
                                    }
                                    c.rx_bytes += pkt.payload.len() as u64;
                                    c.id
                                })
                            });
                            if let Some(id) = registered {
                                reset_receive_path(&in_tx, id);
                            }
                            let Some(id) = id else { continue };
                            thread_counters
                                .rx_bytes
                                .fetch_add(pkt.payload.len() as u64, Ordering::Relaxed);
                            let inbound = InboundPacket {
                                peer: id,
                                stream: pkt.header.stream_id,
                                seq: pkt.header.seq,
                                timestamp: pkt.header.timestamp,
                                frame_type: pkt.header.frame_type,
                                payload: pkt.payload,
                            };
                            if in_tx.try_send(inbound).is_err() {
                                thread_dropped_in.fetch_add(1, Ordering::Relaxed);
                                tracing::debug!("inbound packet queue full, dropping");
                            }
                        }
                        _ = ticker.tick() => {
                            let stream_id = if role == TransportRole::Connect { self_id } else { cfg.stream_id };
                            let targets: Vec<SocketAddr> = thread_registry
                                .lock()
                                .map(|g| g.values().map(|c| c.addr).collect())
                                .unwrap_or_default();
                            for dest in targets {
                                let _ = endpoint.send_keepalive(dest, stream_id, ka_seq, 0).await;
                            }
                            ka_seq = ka_seq.wrapping_add(1);
                        }
                        _ = watchdog.tick() => {
                            if net_stop.load(Ordering::Relaxed) {
                                break;
                            }
                            if role == TransportRole::Listen {
                                let stale: Vec<ClientId> = thread_registry
                                    .lock()
                                    .map(|g| {
                                        g.values()
                                            .filter(|c| c.last_rx.elapsed() > peer_timeout)
                                            .map(|c| c.id)
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                for id in stale {
                                    if let Ok(mut guard) = thread_registry.lock() {
                                        guard.remove(&id);
                                    }
                                    tracing::info!(client = id, "client silent; dropped");
                                    reset_receive_path(&in_tx, id);
                                }
                            }
                        }
                    }
                }
                // Say goodbye so the other side can return to its waiting state immediately.
                let stream_id = if role == TransportRole::Connect { self_id } else { cfg.stream_id };
                let targets: Vec<SocketAddr> = thread_registry
                    .lock()
                    .map(|g| g.values().map(|c| c.addr).collect())
                    .unwrap_or_default();
                for dest in targets {
                    let _ = endpoint.send_packet(dest, &Packet::bye(stream_id)).await;
                }
            });
        })
        .map_err(|e| Error::Transport(format!("spawn network thread: {e}")))?;
    let (local_addr, role, self_id) = init_rx
        .recv_timeout(Duration::from_secs(10))
        .map_err(|_| Error::Timeout)??;
    Ok(NetworkBridge {
        outbound: OutboundSender {
            tx: out_tx,
            dropped: dropped_outbound.clone(),
        },
        inbound: Some(in_rx),
        local_addr,
        clients: registry,
        role,
        self_id,
        dropped_outbound,
        dropped_inbound,
        counters,
        stop,
        thread: Some(thread),
    })
}

fn mark_seen(registry: &Registry, addr: SocketAddr) {
    if let Ok(mut guard) = registry.lock() {
        if let Some(record) = guard.values_mut().find(|c| c.addr == addr) {
            record.last_rx = Instant::now();
        }
    }
}

/// Tell the receive path that one client's stream restarted (re-paired or left): its jitter
/// buffer has to re-anchor its sequence numbers, otherwise every packet looks "too old".
fn reset_receive_path(in_tx: &mpsc::SyncSender<InboundPacket>, peer: ClientId) {
    let _ = in_tx.try_send(InboundPacket {
        peer,
        stream: 0,
        seq: 0,
        timestamp: 0,
        frame_type: FrameType::Hello,
        payload: Vec::new(),
    });
}
