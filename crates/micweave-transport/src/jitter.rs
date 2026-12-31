//! Adaptive jitter buffer and loss/reorder handling.
//!
//! Packets are stored in sequence order and released on a playout schedule whose delay adapts
//! to measured inter-arrival jitter (RFC 3550-style smoothed estimate). Missing packets are
//! reported once so the receiver can run Opus in-band FEC or PLC.

use crate::protocol::FrameType;
use std::collections::VecDeque;

/// How long a packet may trail its playout deadline before it is declared lost.
///
/// The playout clock is driven by a timer loop, so packets routinely arrive a few
/// milliseconds after the deadline. Declaring loss at the first late tick would drop that
/// packet as "too old" when it finally arrives, turning normal timing jitter into a permanent
/// hole in the stream.
const LATE_GRACE_MS: f64 = 15.0;

/// 连续补偿（PLC）多少帧后强制把播放头对齐到队列里最新的包。
///
/// 一旦 `next_seq` 越过了队列头（典型场景：某包超过宽限期才判定为丢失，随后该包又迟到被
/// 丢弃），队列头就**永远**不再被取出：每次 pop 都走到 `Missing` 分支，只推进 `next_seq`，
/// 队列却一直占满容量，之后每个新包都算溢出丢弃——实测就是这样一路 94% PLC 到结束的。
/// 这里给它一个上限：连续补偿 10 帧（200 ms）就把头对齐到队首，宁可丢一段也不再永久走 PLC。
const RESYNC_AFTER_MISSING: u32 = 10;

/// 队列已经空了（包还没到）时，最多继续补偿多久。
///
/// 播放时钟**不能**因为缓冲空就停：下游是「弹出一帧就写一帧给设备」，时钟一停，写入速率
/// 就低于设备消耗速率，声卡回调读空 → 垫底静音被插入，听感是周期性停顿。实测报告里
/// 播放 2769 帧 / 69.1 s = 40 帧/秒（设备需要 50 帧/秒）、欠载 1363 次、一次听感
/// 「约 50 ms 停顿」正好是垫底静音的深度——这就是 200 ms 周期的直接来源。
///
/// 但对端真的走了之后不能无限补偿（Opus PLC 会一直跑），超过这个时间就停表等新包重新锚定。
const CONCEAL_WHILE_STARVED_MS: f64 = 400.0;

#[derive(Debug, Clone, PartialEq)]
pub struct JitterPacket {
    pub seq: u32,
    pub timestamp: u64,
    pub frame_type: FrameType,
    pub payload: Vec<u8>,
    pub arrived_at_ms: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushOutcome {
    Accepted,
    Duplicate,
    /// Older than the next expected sequence number.
    TooOld,
    /// Buffer capacity reached; oldest packet dropped to make room.
    DroppedOldest,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PopEvent {
    /// Next packet is ready for decoding.
    Ready(JitterPacket),
    /// Sequence `seq` is missing; emit concealed audio (PLC/FEC) and advance.
    Missing { seq: u32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct JitterStats {
    pub packets_received: u64,
    pub duplicates: u64,
    pub late: u64,
    pub reordered: u64,
    pub missing: u64,
    pub released: u64,
    pub overflows: u64,
    /// 队头包已经被播放头越过、永远不可能播出的次数（会被直接丢弃）。
    pub stale: u64,
    /// 连续补偿过多后强制重新对齐播放头的次数。
    pub resyncs: u64,
    /// 队列深度超过目标后被主动裁掉的「最旧」包数（播放头直接跳过，不计缺包）。
    pub trimmed: u64,
    pub jitter_ms: f64,
    pub target_delay_ms: f64,
    pub current_depth_ms: f64,
}

pub struct JitterBuffer {
    frame_ms: f64,
    min_delay_ms: f64,
    max_delay_ms: f64,
    base_delay_ms: f64,
    max_packets: usize,
    queue: VecDeque<JitterPacket>,
    next_seq: Option<u32>,
    scheduled_at_ms: Option<f64>,
    last_transit: Option<f64>,
    jitter_ms: f64,
    target_delay_ms: f64,
    stats: JitterStats,
    /// Highest sequence number admitted, used to detect reordering.
    highest_seq: Option<u32>,
    /// 连续补偿（PLC）的帧数，用于触发 [`RESYNC_AFTER_MISSING`]。
    missing_streak: u32,
    /// 最近一次收到包的时刻，用于判断「缓冲空是暂时缺包还是对端已经走了」。
    last_packet_at_ms: Option<f64>,
}

impl JitterBuffer {
    /// `target_delay_ms` is the initial/minimum depth; adaptive depth is clamped to
    /// `[min_delay_ms, max_delay_ms]`.
    pub fn new(
        frame_ms: u32,
        initial_target_ms: u32,
        min_delay_ms: u32,
        max_delay_ms: u32,
    ) -> Self {
        let frame_ms = frame_ms.max(1) as f64;
        let min = min_delay_ms as f64;
        let max = max_delay_ms.max(min_delay_ms) as f64;
        let initial = (initial_target_ms as f64).clamp(min, max);
        Self {
            frame_ms,
            min_delay_ms: min,
            max_delay_ms: max,
            base_delay_ms: initial,
            max_packets: ((max / frame_ms).ceil() as usize + 8).max(16),
            queue: VecDeque::with_capacity(64),
            next_seq: None,
            scheduled_at_ms: None,
            last_transit: None,
            jitter_ms: 0.0,
            target_delay_ms: initial,
            stats: JitterStats::default(),
            highest_seq: None,
            missing_streak: 0,
            last_packet_at_ms: None,
        }
    }

    pub fn frame_ms(&self) -> f64 {
        self.frame_ms
    }

    pub fn target_delay_ms(&self) -> f64 {
        self.target_delay_ms
    }

    /// 队列里真实排队的时长（毫秒）。
    ///
    /// 这是「还没播出去的包一共多少毫秒」，也是端到端延迟里能优化的那部分。
    /// 旧实现返回的是「播放时刻减去当前时刻再加目标深度」，恒等于目标深度，
    /// 看不出队列是不是已经顶到容量上限。
    pub fn current_depth_ms(&self) -> f64 {
        self.queue.len() as f64 * self.frame_ms
    }

    pub fn stats(&self) -> JitterStats {
        let mut stats = self.stats;
        stats.current_depth_ms = self.current_depth_ms();
        stats.target_delay_ms = self.target_delay_ms;
        stats
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    /// 队列里还有多少包没播。
    pub fn pending(&self) -> usize {
        self.queue.len()
    }

    /// 队首序号减播放头序号（帧）。正数 = 播放头落后（即将连续补偿）；负数/None = 无队列。
    ///
    /// 诊断用：这个值持续为正且队列满，就是「播放头和队列脱节」的直接证据。
    pub fn head_offset_frames(&self) -> Option<i32> {
        let head = self.queue.front()?.seq;
        let next = self.next_seq?;
        Some(head.wrapping_sub(next) as i32)
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    pub fn reset(&mut self) {
        self.queue.clear();
        self.next_seq = None;
        self.scheduled_at_ms = None;
        self.last_transit = None;
        self.jitter_ms = 0.0;
        self.target_delay_ms = self.base_delay_ms;
        self.highest_seq = None;
        self.stats = JitterStats::default();
        self.missing_streak = 0;
        self.last_packet_at_ms = None;
    }

    /// 丢掉播放头已经越过的包。
    ///
    /// 这些包的序号小于 `next_seq`，永远不会被播出；如果留在队列里，它们会一直占满容量，
    /// 让后面每个正常到达的包都被判成「溢出丢弃」，并且让 pop 每次都走补偿分支。
    fn drop_stale_head(&mut self) {
        let Some(next) = self.next_seq else {
            return;
        };
        while let Some(front) = self.queue.front() {
            if next.wrapping_sub(front.seq) as i32 > 0 {
                self.queue.pop_front();
                self.stats.stale += 1;
            } else {
                break;
            }
        }
    }

    /// 判定「缺包」前愿意等待的时间：网络抖动越大，等得越久（最多 60 ms）。
    ///
    /// 15 ms 的固定宽限期在实测的 Wi-Fi 抖动（包间隔 p99 ≈ 197 ms）面前太短，
    /// 会把仍在路上的包直接判死。
    fn grace_ms(&self) -> f64 {
        (self.target_delay_ms * 0.5).clamp(LATE_GRACE_MS, 60.0)
    }

    /// 队列深度上限（包数）：目标深度向上取整，再加 2 帧余量吸收突发。
    ///
    /// 目标 56 ms + 2 帧 = 5 包（100 ms）。余量是为了吸收 Wi-Fi 省电、调度抖动造成的
    /// 「一次来 2–3 个包」，再多就没有意义了——那只是延迟，不是缓冲能力。
    fn max_depth_packets(&self) -> usize {
        let target = (self.target_delay_ms / self.frame_ms).ceil() as usize;
        (target + 2).clamp(3, self.max_packets)
    }

    /// 队列超深时裁掉**最旧**的包，并让播放头直接跳过它们。
    ///
    /// 旧实现在容量上限处用 `pop_back()` 丢**最新**的包：刚排到时序的包被扔掉，立刻在
    /// 播放头正前方挖出一个洞，随后必然以一帧 PLC 补上——实测报告里 1337 次溢出几乎
    /// 一比一对应 1324 次缺包，48% 的帧因此走 FEC/PLC。同时队列长期顶在 320 ms 上限，
    /// 端到端延迟也永远降不下来。裁最旧的包则只是丢掉「已经过时的一段」，播放头照常前进。
    fn trim_to_target(&mut self) {
        let limit = self.max_depth_packets();
        while self.queue.len() + 1 > limit {
            let Some(dropped) = self.queue.pop_front() else {
                break;
            };
            self.stats.trimmed += 1;
            // 播放头跳过被裁掉的包：这是主动裁延迟，不是缺包，不计 missing / PLC。
            if let Some(next) = self.next_seq {
                if dropped.seq.wrapping_sub(next) as i32 >= 0 {
                    self.next_seq = Some(dropped.seq.wrapping_add(1));
                    self.missing_streak = 0;
                }
            }
        }
    }

    fn update_jitter(&mut self, timestamp: u64, arrival_ms: f64) {
        // Transit time in the sender's media clock domain (ms).
        let media_ms = timestamp as f64 / 48.0; // 48 kHz clock → ms
        let transit = arrival_ms - media_ms;
        if let Some(last) = self.last_transit {
            let d = (transit - last).abs();
            self.jitter_ms += (d - self.jitter_ms) / 16.0;
        }
        self.last_transit = Some(transit);
        // Adaptive target: base margin plus 2x the smoothed jitter.
        self.target_delay_ms =
            (self.base_delay_ms + 2.0 * self.jitter_ms).clamp(self.min_delay_ms, self.max_delay_ms);
        self.stats.jitter_ms = self.jitter_ms;
        self.stats.target_delay_ms = self.target_delay_ms;
    }

    /// Insert a packet that arrived at `arrival_ms` (monotonic clock in milliseconds).
    pub fn push(&mut self, packet: JitterPacket, arrival_ms: f64) -> PushOutcome {
        self.stats.packets_received += 1;
        self.last_packet_at_ms = Some(arrival_ms);
        self.update_jitter(packet.timestamp, arrival_ms);

        if let Some(next) = self.next_seq {
            let diff = packet.seq.wrapping_sub(next) as i32;
            if diff < 0 {
                if !self.queue.is_empty() {
                    // 队列里还有更晚的包：这只是普通的迟到/重复包，丢掉。
                    self.stats.late += 1;
                    return PushOutcome::TooOld;
                }
                // 队列已经空了，说明是**播放头自己跑到了发送端前面**：对端发包略慢于
                // 50 帧/秒时的累积漂移，或者刚发生过一次长时间补偿。旧实现把它也判成
                // 过期丢掉，`next_seq` 只会越跑越远，最终整场会话把所有包都丢掉
                // （实测「过期 3402 / 缺包 3432」= 68 秒完全无声，必须重启采集才恢复）。
                // 这里把播放头拉回对端（保留播放时钟，所以下一帧立刻播出，不再补一次延迟）。
                self.next_seq = Some(packet.seq);
                self.missing_streak = 0;
                self.stats.resyncs += 1;
            }
        }
        if self.queue.iter().any(|p| p.seq == packet.seq) {
            self.stats.duplicates += 1;
            return PushOutcome::Duplicate;
        }
        if let Some(highest) = self.highest_seq {
            if packet.seq < highest {
                self.stats.reordered += 1;
            }
        }
        self.highest_seq = Some(self.highest_seq.map_or(packet.seq, |h| h.max(packet.seq)));

        // A long silence followed by a new stream burst should re-anchor playout instead
        // of emitting hundreds of "missing" frames.
        if self.queue.is_empty() {
            if let Some(next) = self.next_seq {
                let gap = packet.seq.wrapping_sub(next) as i32;
                if gap > 2 {
                    self.next_seq = None;
                    self.scheduled_at_ms = None;
                }
            }
        }

        // 先清掉永远播不出去的队头，再判断容量：否则队列会被过期包占满，
        // 新的正常包全部记成溢出（实测单次会话 8168 次溢出里绝大部分都是这种假溢出）。
        self.drop_stale_head();
        // 深度超过目标就裁最旧的包（而不是丢最新包），见 `trim_to_target`。
        self.trim_to_target();
        let overflow = self.queue.len() >= self.max_packets;
        if overflow {
            self.queue.pop_front();
            self.stats.overflows += 1;
        }
        // Ordered insertion by sequence number (after making room).
        let pos = self
            .queue
            .iter()
            .position(|p| p.seq.wrapping_sub(packet.seq) as i32 > 0)
            .unwrap_or(self.queue.len())
            .min(self.queue.len());
        self.queue.insert(pos, packet);
        if !overflow {
            PushOutcome::Accepted
        } else {
            PushOutcome::DroppedOldest
        }
    }

    /// Peek at the packet with exactly `seq`, if buffered.
    pub fn peek(&self, seq: u32) -> Option<&JitterPacket> {
        self.queue.iter().find(|p| p.seq == seq)
    }

    /// Release the next packet if the playout schedule allows it.
    ///
    /// Returns `None` while waiting for the initial playout delay. **缓冲空不是「不产出」**：
    /// 只要还在播放（已经锚定过）且对端没走，每个帧周期都会给出一帧（`Ready` 或 `Missing`），
    /// 这样下游才能稳定地拿到 50 帧/秒。
    pub fn pop(&mut self, now_ms: f64) -> Option<PopEvent> {
        if self.scheduled_at_ms.is_none() {
            // 还没有播放时钟（首次收到包，或刚做过一次重对齐）：锚定到「现在 + 目标延迟」。
            let anchor = self
                .next_seq
                .or_else(|| self.queue.front().map(|p| p.seq))?;
            self.next_seq = Some(anchor);
            self.scheduled_at_ms = Some(now_ms + self.target_delay_ms);
            self.stats.target_delay_ms = self.target_delay_ms;
        }
        let scheduled = self.scheduled_at_ms?;
        if now_ms < scheduled {
            return None;
        }
        // 队头已经在播放头之前：这些包永远播不出来，直接丢弃，
        // 不能留在这里占满容量（否则整场会话都会走 PLC）。
        self.drop_stale_head();
        let next = self.next_seq.unwrap();
        if self.queue.is_empty() {
            // 缓冲被掏空：包还没到。播放时钟照常推进并给出补偿帧，否则声卡回调读空、
            // 垫底静音被插入，就成了周期性停顿；对端真的走了才停表（见常量注释）。
            let idle = now_ms - self.last_packet_at_ms.unwrap_or(now_ms);
            if idle > CONCEAL_WHILE_STARVED_MS {
                self.stop_playout();
                return None;
            }
        } else if self.queue.front().map(|p| p.seq) != Some(next)
            && now_ms < scheduled + self.grace_ms()
        {
            // The expected packet is missing from the head but may still be in flight:
            // wait out the grace window before emitting a concealment event.
            return None;
        }

        let event = if self.queue.front().map(|p| p.seq) == Some(next) {
            let pkt = self.queue.pop_front().unwrap();
            self.stats.released += 1;
            self.next_seq = Some(next.wrapping_add(1));
            self.missing_streak = 0;
            PopEvent::Ready(pkt)
        } else {
            // The head has a higher sequence number: `next` was lost or is late.
            self.stats.missing += 1;
            self.next_seq = Some(next.wrapping_add(1));
            self.missing_streak += 1;
            if self.missing_streak >= RESYNC_AFTER_MISSING {
                // 连续补偿太多，说明播放头已经和队列脱节：对齐到队首，
                // 让下一个 tick 直接把真实音频播出去，而不是继续无限补偿。
                // 队列本身就是空的（对端断流）时没有「队首」可对齐，保持推进即可。
                if let Some(head) = self.queue.front().map(|p| p.seq) {
                    self.next_seq = Some(head);
                    self.stats.resyncs += 1;
                }
                self.missing_streak = 0;
            }
            PopEvent::Missing { seq: next }
        };

        // Advance the playout clock by one frame. If we fell far behind (e.g. the process
        // was stalled), resynchronize instead of bursting an unbounded number of frames.
        let mut next_time = scheduled + self.frame_ms;
        if next_time < now_ms - self.target_delay_ms {
            next_time = now_ms + self.frame_ms;
        }
        self.scheduled_at_ms = Some(next_time);
        Some(event)
    }

    /// 停止播放时钟（对端已经不再发数据）。
    fn stop_playout(&mut self) {
        self.scheduled_at_ms = None;
        self.next_seq = None;
        self.missing_streak = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkt(seq: u32) -> JitterPacket {
        JitterPacket {
            seq,
            timestamp: seq as u64 * 960,
            frame_type: FrameType::Opus,
            payload: vec![seq as u8; 8],
            arrived_at_ms: 0.0,
        }
    }

    #[test]
    fn in_order_packets_release_in_order_after_initial_delay() {
        let mut jb = JitterBuffer::new(20, 60, 40, 80);
        for seq in 0..5 {
            jb.push(pkt(seq), seq as f64 * 20.0);
        }
        let events = collect(&mut jb, 5);
        assert_eq!(
            events,
            vec!["ready0", "ready1", "ready2", "ready3", "ready4"]
        );
        assert_eq!(jb.stats().missing, 0);
        assert_eq!(jb.stats().released, 5);
    }

    #[test]
    fn reordered_packets_are_replayed_in_sequence() {
        let mut jb = JitterBuffer::new(20, 60, 40, 80);
        jb.push(pkt(0), 0.0);
        jb.push(pkt(2), 21.0);
        jb.push(pkt(1), 25.0); // arrives late but before playout
        assert!(jb.stats().reordered >= 1);
        let events = collect(&mut jb, 3);
        assert_eq!(events, vec!["ready0", "ready1", "ready2"]);
        assert_eq!(jb.stats().missing, 0);
    }

    /// 逐步推进播放时钟直到收集到 `count` 个事件（自适应目标深度会改变具体毫秒数，
    /// 因此不能按固定的毫秒边界断言）。
    fn collect(jb: &mut JitterBuffer, count: usize) -> Vec<String> {
        let mut events = Vec::new();
        let mut now = 0u32;
        while events.len() < count && now < 400 {
            match jb.pop(now as f64) {
                Some(PopEvent::Ready(p)) => events.push(format!("ready{}", p.seq)),
                Some(PopEvent::Missing { seq }) => events.push(format!("missing{seq}")),
                None => {}
            }
            now += 1;
        }
        events
    }

    #[test]
    fn lost_packet_produces_single_missing_event() {
        let mut jb = JitterBuffer::new(20, 40, 40, 80);
        jb.push(pkt(0), 0.0);
        jb.push(pkt(2), 40.0);
        jb.push(pkt(3), 60.0);
        let events = collect(&mut jb, 4);
        assert_eq!(events, vec!["ready0", "missing1", "ready2", "ready3"]);
        // Sequence 1 never arrived: it must be reported exactly once as missing.
        let mut jb2 = JitterBuffer::new(20, 40, 40, 80);
        jb2.push(pkt(0), 0.0);
        jb2.push(pkt(1), 20.0);
        jb2.push(pkt(3), 60.0);
        let ev2 = collect(&mut jb2, 4);
        assert_eq!(ev2, vec!["ready0", "ready1", "missing2", "ready3"]);
        assert_eq!(jb2.stats().missing, 1);
    }

    #[test]
    fn packet_late_within_grace_is_not_declared_lost() {
        let mut jb = JitterBuffer::new(20, 40, 40, 80);
        jb.push(pkt(0), 0.0);
        jb.push(pkt(2), 21.0); // seq 1 is still in flight
        let mut events = Vec::new();
        let mut now = 0u32;
        let mut pushed = false;
        while events.len() < 3 && now < 400 {
            // 8 ms after its deadline: inside the grace window, so it must still play.
            if !pushed && now == 68 {
                jb.push(pkt(1), 68.0);
                pushed = true;
            }
            if let Some(ev) = jb.pop(now as f64) {
                events.push(match ev {
                    PopEvent::Ready(p) => format!("ready{}", p.seq),
                    PopEvent::Missing { seq } => format!("missing{seq}"),
                });
            }
            now += 1;
        }
        assert_eq!(events, vec!["ready0", "ready1", "ready2"]);
        assert_eq!(jb.stats().missing, 0);
    }

    #[test]
    fn duplicate_and_late_packets_are_rejected() {
        let mut jb = JitterBuffer::new(20, 40, 40, 80);
        jb.push(pkt(0), 0.0);
        assert_eq!(jb.push(pkt(0), 1.0), PushOutcome::Duplicate);
        let mut now = 0.0;
        while now < 200.0 {
            let _ = jb.pop(now);
            now += 1.0;
        }
        // 队列里还有更晚的包时，迟到/重复的老包才会被丢掉。
        jb.push(pkt(5), 300.0);
        assert_eq!(jb.push(pkt(0), 301.0), PushOutcome::TooOld);
        assert!(jb.stats().duplicates >= 1);
        assert!(jb.stats().late >= 1);
        // 队列空的时候老包不是「过期」而是「播放头跑快了」，要重新锚定并播出，
        // 否则整场会话会把所有包都丢掉（见 playhead_drift_ahead_of_the_sender_recovers）。
        let mut jb2 = JitterBuffer::new(20, 40, 40, 80);
        jb2.push(pkt(0), 0.0);
        let mut now = 0.0;
        while now < 200.0 {
            let _ = jb2.pop(now);
            now += 1.0;
        }
        assert_eq!(jb2.push(pkt(0), 300.0), PushOutcome::Accepted);
        assert_eq!(jb2.stats().resyncs, 1);
    }

    #[test]
    fn jitter_increases_target_depth_within_bounds() {
        let mut jb = JitterBuffer::new(20, 40, 40, 80);
        let mut now = 0.0;
        for seq in 0..40u32 {
            // Alternate arrival times to create large jitter.
            let arrival = now + if seq % 2 == 0 { 0.0 } else { 15.0 };
            jb.push(pkt(seq), arrival);
            now += 20.0;
        }
        let target = jb.target_delay_ms();
        assert!((40.0..=80.0).contains(&target), "target={target}");
        assert!(
            target > 40.0,
            "jitter should raise target depth, got {target}"
        );
    }

    #[test]
    fn empty_buffer_returns_none() {
        let mut jb = JitterBuffer::new(20, 40, 40, 80);
        assert_eq!(jb.pop(100.0), None);
        assert!(jb.is_empty());
    }

    /// 播放头越过队首之后，队首包永远播不出来：必须丢弃，不能占着容量让后续包全部
    /// 「溢出」——实测报告里 8636 个包有 8168 次溢出、94% 帧走 PLC 就是这种状态。
    #[test]
    fn stale_head_is_dropped_instead_of_wedging_the_buffer() {
        let mut jb = JitterBuffer::new(20, 40, 40, 80);
        // 锚定并播出 seq 0，播放头走到 1。
        jb.push(pkt(0), 0.0);
        let mut now = 0.0;
        while now < 200.0 {
            if let Some(PopEvent::Ready(p)) = jb.pop(now) {
                if p.seq == 0 {
                    break;
                }
            }
            now += 1.0;
        }
        // 手动把播放头推过去（模拟已经连续补偿到 seq 6），队列里则是 5、6……
        for seq in 5..10 {
            jb.push(pkt(seq), now);
        }
        let mut events = Vec::new();
        for _ in 0..40 {
            now += 20.0;
            if let Some(ev) = jb.pop(now) {
                events.push(match ev {
                    PopEvent::Ready(p) => format!("ready{}", p.seq),
                    PopEvent::Missing { seq } => format!("missing{seq}"),
                });
            }
        }
        // 必须出现真实音频（不能一直 Missing），并且过期的队首被计为 stale。
        assert!(
            events.iter().any(|e| e.starts_with("ready")),
            "buffer never recovered: {events:?}"
        );
        assert!(jb.pending() < 10, "queue stayed full: {}", jb.pending());
    }

    /// 连续补偿达到上限时必须把播放头对齐到队首，避免整场会话一直 PLC。
    #[test]
    fn long_missing_streak_resyncs_to_the_head() {
        let mut jb = JitterBuffer::new(20, 40, 40, 80);
        // 先锚定并播出 seq 0，让播放头走到 1。
        jb.push(pkt(0), 0.0);
        let mut now = 0.0;
        while now < 200.0 {
            match jb.pop(now) {
                Some(PopEvent::Ready(p)) if p.seq == 0 => break,
                _ => {}
            }
            now += 1.0;
        }
        // 队列里还有一个 2（队列非空，所以 100 到来时不会触发「空队列重锚」），
        // 之后 100 远在播放头之外：只能在连补 3..12 之后靠 RESYNC 追上队首。
        jb.push(pkt(2), now);
        jb.push(pkt(100), now);
        let mut kinds = Vec::new();
        for _ in 0..30 {
            now += 20.0;
            if let Some(ev) = jb.pop(now) {
                kinds.push(match ev {
                    PopEvent::Ready(p) => format!("ready{}", p.seq),
                    PopEvent::Missing { seq } => format!("missing{seq}"),
                });
            }
        }
        let mut run = 0usize;
        let mut longest = 0usize;
        for kind in &kinds {
            if kind.starts_with("missing") {
                run += 1;
                longest = longest.max(run);
            } else {
                run = 0;
            }
        }
        assert!(
            longest <= RESYNC_AFTER_MISSING as usize,
            "{longest} concealment frames in a row without resync: {kinds:?}"
        );
        assert!(
            kinds.iter().any(|k| k == "ready100"),
            "播放头没有对齐到队首: {kinds:?}"
        );
        assert!(jb.stats().resyncs >= 1, "kinds={kinds:?}");
    }

    /// 队列深度必须被裁回目标附近，而不是顶在容量上限（320 ms）后靠「丢最新包」维持。
    #[test]
    fn deep_buffer_is_trimmed_to_target_depth() {
        let mut jb = JitterBuffer::new(20, 40, 40, 40);
        for seq in 0..200u32 {
            jb.push(pkt(seq), seq as f64);
        }
        // 目标 40 ms = 2 包，上限 = 目标 + 2 帧 = 4 包（80 ms）。
        assert!(jb.len() <= 4, "len {}", jb.len());
        assert_eq!(jb.stats().overflows, 0, "不该再靠容量溢出丢包");
        assert!(jb.stats().trimmed >= 190, "trimmed {}", jb.stats().trimmed);
    }

    /// 回归：队列很深的时候来一批突发包，必须丢「最旧」的。
    ///
    /// 旧实现（`pop_back`）丢的是刚到的包，每丢一个就在播放头正前方挖一个洞，
    /// 随后必然以一帧 PLC 补上——实测报告里 1337 次溢出对应 1324 次缺包、48% 的帧
    /// 靠 FEC/PLC 补出来。裁最旧的包之后，剩下的包序号必须是连号的。
    #[test]
    fn burst_while_deep_does_not_punch_holes_in_the_playhead() {
        let mut jb = JitterBuffer::new(20, 40, 40, 160);
        jb.push(pkt(0), 0.0);
        let mut now = 0.0;
        while now < 200.0 {
            match jb.pop(now) {
                Some(PopEvent::Ready(p)) if p.seq == 0 => break,
                _ => {}
            }
            now += 1.0;
        }
        // 25 个包一次性到达（Wi-Fi 省电/调度造成的突发）。
        for seq in 1..26 {
            jb.push(pkt(seq), now);
        }
        // 突发会把自适应目标抬到上限 80 ms，此时队列上限是 6 包（120 ms），而不是容量 16 包。
        assert!(jb.pending() <= 6, "队列没有裁到目标深度: {}", jb.pending());
        let mut seqs = Vec::new();
        for _ in 0..jb.pending() {
            now += 20.0;
            match jb.pop(now) {
                Some(PopEvent::Ready(p)) => seqs.push(p.seq),
                other => panic!("突发之后不该有补偿帧: {other:?}"),
            }
        }
        assert!(seqs.len() >= 3, "队列里的包没有全部播出: {seqs:?}");
        assert!(
            seqs.windows(2).all(|w| w[1] == w[0] + 1),
            "播放序列出现空洞: {seqs:?}"
        );
        assert_eq!(jb.stats().missing, 0);
    }

    /// 回归：播放头一旦跑到发送端前面，整场会话再也不会出声。
    ///
    /// 旧实现把所有 `seq < next_seq` 的包都判成「过期」丢掉，而 `next_seq` 只会越跑越远
    /// （每次补偿又把播放头推前一帧），于是每个包都被丢掉、每帧都走 PLC。实测报告里
    /// 过期 3402 / 缺包 3432 = 连续 68 秒完全无声，必须停止采集再开始采集才恢复。
    /// 触发原因是对端发包速率略低于 50 帧/秒（49.3 帧/秒）造成的累积漂移。
    #[test]
    fn playhead_drift_ahead_of_the_sender_recovers() {
        let mut jb = JitterBuffer::new(20, 50, 30, 80);
        let mut seq = 0u32;
        let mut send_at = 0.0f64;
        let mut ready = 0usize;
        let mut now = 0.0f64;
        while now < 20_000.0 {
            // 发送端 49.5 帧/秒：比播放时钟慢 0.5 帧/秒。
            while send_at <= now {
                jb.push(pkt(seq), send_at);
                seq += 1;
                send_at += 20.4;
            }
            if let Some(PopEvent::Ready(_)) = jb.pop(now) {
                ready += 1;
            }
            now += 1.0;
        }
        assert!(seq > 950, "发送端只发了 {seq} 包");
        assert!(
            ready > 900,
            "只播出 {ready} 帧真实音频（旧的漂移逻辑会让整场会话 PLC）"
        );
        assert!(jb.stats().resyncs > 0, "漂移没有被重新锚定");
        assert!(jb.stats().late < 100, "过期包太多：{}", jb.stats().late);
    }

    /// 回归：缓冲被掏空时播放时钟必须继续走。
    ///
    /// 旧实现只要队列空就返回 `None`、一帧都不产出，下游写入速率因此低于设备消耗速率
    /// （实测 2769 帧 / 69.1 s = 40 帧/秒，而设备需要 50 帧/秒），声卡回调读空后把
    /// 45 ms 的垫底静音插进播放流，听感就是「每 200 ms 一次约 50 ms 停顿」。
    #[test]
    fn playout_clock_keeps_running_when_the_buffer_runs_dry() {
        let mut jb = JitterBuffer::new(20, 40, 40, 80);
        jb.push(pkt(0), 0.0);
        let mut frames = 0;
        let mut now = 0.0;
        while now < 240.0 {
            if jb.pop(now).is_some() {
                frames += 1;
            }
            now += 1.0;
        }
        assert_eq!(frames, 10, "空缓冲期间播放时钟停了");
        // 对端真的走了（> 400 ms 没有包）：停表，不要一直吐 PLC。
        let mut later = 0;
        let mut now = 500.0;
        while now < 700.0 {
            if jb.pop(now).is_some() {
                later += 1;
            }
            now += 1.0;
        }
        assert_eq!(later, 0, "对端离开后仍在不断补偿");
    }
}
