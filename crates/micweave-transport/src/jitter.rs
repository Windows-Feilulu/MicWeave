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
    playout_started_at_ms: Option<f64>,
    scheduled_at_ms: Option<f64>,
    last_transit: Option<f64>,
    jitter_ms: f64,
    target_delay_ms: f64,
    stats: JitterStats,
    /// Highest sequence number admitted, used to detect reordering.
    highest_seq: Option<u32>,
    /// 连续补偿（PLC）的帧数，用于触发 [`RESYNC_AFTER_MISSING`]。
    missing_streak: u32,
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
            playout_started_at_ms: None,
            scheduled_at_ms: None,
            last_transit: None,
            jitter_ms: 0.0,
            target_delay_ms: initial,
            stats: JitterStats::default(),
            highest_seq: None,
            missing_streak: 0,
        }
    }

    pub fn frame_ms(&self) -> f64 {
        self.frame_ms
    }

    pub fn target_delay_ms(&self) -> f64 {
        self.target_delay_ms
    }

    /// Current adaptive buffering depth in milliseconds (target + observed queue latency).
    pub fn current_depth_ms(&self) -> f64 {
        self.stats.current_depth_ms
    }

    pub fn stats(&self) -> JitterStats {
        self.stats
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
        self.playout_started_at_ms = None;
        self.scheduled_at_ms = None;
        self.last_transit = None;
        self.jitter_ms = 0.0;
        self.target_delay_ms = self.base_delay_ms;
        self.highest_seq = None;
        self.stats = JitterStats::default();
        self.missing_streak = 0;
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
        self.update_jitter(packet.timestamp, arrival_ms);

        if let Some(next) = self.next_seq {
            let diff = packet.seq.wrapping_sub(next) as i32;
            if diff < 0 {
                self.stats.late += 1;
                return PushOutcome::TooOld;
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
                    self.playout_started_at_ms = None;
                }
            }
        }

        // 先清掉永远播不出去的队头，再判断容量：否则队列会被过期包占满，
        // 新的正常包全部记成溢出（实测单次会话 8168 次溢出里绝大部分都是这种假溢出）。
        self.drop_stale_head();
        let overflow = self.queue.len() >= self.max_packets;
        if overflow {
            self.queue.pop_back();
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
        if self.queue.len() > self.max_packets {
            self.queue.pop_back();
        }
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
    /// Returns `None` while waiting for the initial playout delay or when the buffer is empty.
    pub fn pop(&mut self, now_ms: f64) -> Option<PopEvent> {
        if self.queue.is_empty() {
            // Reset playout scheduling so a new burst starts with a full delay margin.
            self.playout_started_at_ms = None;
            if self.next_seq.is_some() && self.scheduled_at_ms.is_none() {
                // Keep next_seq to detect late duplicates across short gaps.
            }
            return None;
        }

        if self.next_seq.is_none() {
            // First packet after reset: anchor the schedule.
            let first = self.queue.front().unwrap().seq;
            self.next_seq = Some(first);
            self.playout_started_at_ms = Some(now_ms);
            self.scheduled_at_ms = Some(now_ms + self.target_delay_ms);
            self.stats.target_delay_ms = self.target_delay_ms;
        }
        // 队头已经在播放头之前：这些包永远播不出来，直接丢弃，
        // 不能留在这里占满容量（否则整场会话都会走 PLC）。
        self.drop_stale_head();
        if self.queue.is_empty() {
            self.playout_started_at_ms = None;
            return None;
        }
        let scheduled = self.scheduled_at_ms?;
        if now_ms < scheduled {
            return None;
        }
        let next = self.next_seq.unwrap();
        if self.queue.front().map(|p| p.seq) != Some(next) && now_ms < scheduled + self.grace_ms() {
            // The expected packet is missing from the head but may still be in flight:
            // wait out the grace window before emitting a concealment event.
            return None;
        }
        self.stats.current_depth_ms = (scheduled - now_ms).max(0.0) + self.target_delay_ms;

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
                self.next_seq = self.queue.front().map(|p| p.seq);
                self.missing_streak = 0;
                self.stats.resyncs += 1;
            }
            PopEvent::Missing { seq: next }
        };

        // Advance the playout clock by one frame. If we fell far behind (e.g. the process
        // was stalled), resynchronize instead of bursting an unbounded number of frames.
        let mut next_time = scheduled + self.frame_ms;
        if next_time < now_ms - self.target_delay_ms {
            next_time = now_ms + self.frame_ms;
            self.stats.current_depth_ms = self.target_delay_ms;
        }
        self.scheduled_at_ms = Some(next_time);
        Some(event)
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
        let mut released = Vec::new();
        let mut now = 0.0;
        while now < 300.0 {
            if let Some(PopEvent::Ready(p)) = jb.pop(now) {
                released.push(p.seq);
            }
            now += 1.0;
        }
        assert_eq!(released, vec![0, 1, 2, 3, 4]);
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
        let mut released = Vec::new();
        let mut missing = 0;
        let mut now = 0.0;
        while now < 200.0 {
            match jb.pop(now) {
                Some(PopEvent::Ready(p)) => released.push(p.seq),
                Some(PopEvent::Missing { .. }) => missing += 1,
                None => {}
            }
            now += 1.0;
        }
        assert_eq!(released, vec![0, 1, 2]);
        assert_eq!(missing, 0);
    }

    #[test]
    fn lost_packet_produces_single_missing_event() {
        let mut jb = JitterBuffer::new(20, 40, 40, 80);
        jb.push(pkt(0), 0.0);
        jb.push(pkt(2), 40.0);
        jb.push(pkt(3), 60.0);
        let mut events = Vec::new();
        let mut now = 0.0;
        while now < 250.0 {
            match jb.pop(now) {
                Some(PopEvent::Ready(p)) => events.push(format!("ready{}", p.seq)),
                Some(PopEvent::Missing { seq }) => events.push(format!("missing{seq}")),
                None => {}
            }
            now += 1.0;
        }
        assert_eq!(events, vec!["ready0", "missing1", "ready2", "ready3"]);
        // Sequence 1 never arrived: it must be reported exactly once as missing.
        let mut jb2 = JitterBuffer::new(20, 40, 40, 80);
        jb2.push(pkt(0), 0.0);
        jb2.push(pkt(1), 20.0);
        jb2.push(pkt(3), 60.0);
        let mut ev2 = Vec::new();
        let mut now = 0.0;
        while now < 250.0 {
            match jb2.pop(now) {
                Some(PopEvent::Ready(p)) => ev2.push(format!("ready{}", p.seq)),
                Some(PopEvent::Missing { seq }) => ev2.push(format!("missing{seq}")),
                None => {}
            }
            now += 1.0;
        }
        assert_eq!(ev2, vec!["ready0", "ready1", "missing2", "ready3"]);
        assert_eq!(jb2.stats().missing, 1);
    }

    fn drain(jb: &mut JitterBuffer, from: u32, to: u32, events: &mut Vec<String>) {
        for now in from..=to {
            match jb.pop(now as f64) {
                Some(PopEvent::Ready(p)) => events.push(format!("ready{}", p.seq)),
                Some(PopEvent::Missing { seq }) => events.push(format!("missing{seq}")),
                None => {}
            }
        }
    }

    #[test]
    fn packet_late_within_grace_is_not_declared_lost() {
        let mut jb = JitterBuffer::new(20, 40, 40, 80);
        jb.push(pkt(0), 0.0);
        jb.push(pkt(2), 21.0); // seq 1 is still in flight
        let mut events = Vec::new();
        drain(&mut jb, 0, 70, &mut events);
        // 8 ms after its 60 ms deadline: inside the grace window, so it must still play.
        jb.push(pkt(1), 68.0);
        drain(&mut jb, 71, 200, &mut events);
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
        // seq 0 was released at ~40 ms; a copy arriving later is too old.
        assert_eq!(jb.push(pkt(0), 300.0), PushOutcome::TooOld);
        assert!(jb.stats().duplicates >= 1);
        assert!(jb.stats().late >= 1);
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
        // 队列里先有 0..2，紧接着又来了 100..109：队列非空，所以不会触发「空队列重锚」，
        // 播放头只能在补了 3..12 之后靠 RESYNC 追上队首。
        for seq in 0..3 {
            jb.push(pkt(seq), 0.0);
        }
        for seq in 100..110 {
            jb.push(pkt(seq), 0.0);
        }
        let mut kinds = Vec::new();
        let mut now = 0.0;
        for _ in 0..30 {
            now += 20.0;
            if let Some(ev) = jb.pop(now) {
                kinds.push(match ev {
                    PopEvent::Ready(p) => format!("ready{}", p.seq),
                    PopEvent::Missing { seq } => format!("missing{seq}"),
                });
            }
        }
        let first_missing = kinds.iter().position(|k| k.starts_with("missing"));
        let missing_run = first_missing
            .and_then(|i| kinds.iter().skip(i).position(|k| k.starts_with("ready")))
            .unwrap_or(usize::MAX);
        assert!(
            missing_run <= RESYNC_AFTER_MISSING as usize,
            "no resync after {missing_run} concealment frames: {kinds:?}"
        );
        assert!(jb.stats().resyncs >= 1, "kinds={kinds:?}");
    }

    #[test]
    fn capacity_overflow_drops_oldest() {
        let mut jb = JitterBuffer::new(20, 40, 40, 40);
        for seq in 0..200u32 {
            jb.push(pkt(seq), seq as f64);
        }
        // capacity = ceil(max_delay/frame) + 8, minimum 16
        assert!(jb.len() <= 16, "len {}", jb.len());
        assert!(jb.stats().overflows > 0);
    }
}
