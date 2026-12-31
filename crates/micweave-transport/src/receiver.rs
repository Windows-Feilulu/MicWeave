//! Receiver pipeline: jitter buffer → Opus decode with in-band FEC → PLC fallback.

use crate::codec::OpusDecoder;
use crate::jitter::{JitterBuffer, JitterPacket, JitterStats, PopEvent, PushOutcome};
use crate::protocol::FrameType;
use micweave_core::{AudioFormat, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeKind {
    Normal,
    /// Recovered via Opus in-band FEC from the following packet.
    Fec,
    /// Packet-loss concealment (no FEC data available).
    Plc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PullResult {
    pub kind: DecodeKind,
    pub samples: usize,
    /// Transport sequence number this frame corresponds to (for latency tracing).
    pub seq: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ReceiverStats {
    pub normal: u64,
    pub fec: u64,
    pub plc: u64,
    pub push_rejected: u64,
}

pub struct ReceiverPipeline {
    jitter: JitterBuffer,
    decoder: OpusDecoder,
    format: AudioFormat,
    fec_enabled: bool,
    stats: ReceiverStats,
}

impl ReceiverPipeline {
    pub fn new(
        format: AudioFormat,
        frame_ms: u32,
        target_ms: u32,
        min_ms: u32,
        max_ms: u32,
        fec_enabled: bool,
    ) -> Result<Self> {
        let decoder = OpusDecoder::new(format)?;
        Ok(Self {
            jitter: JitterBuffer::new(frame_ms, target_ms, min_ms, max_ms),
            decoder,
            format,
            fec_enabled,
            stats: ReceiverStats::default(),
        })
    }

    pub fn format(&self) -> AudioFormat {
        self.format
    }

    pub fn frame_samples(&self) -> usize {
        self.format.frame_samples()
    }

    pub fn jitter_stats(&self) -> JitterStats {
        self.jitter.stats()
    }

    pub fn stats(&self) -> ReceiverStats {
        self.stats
    }

    pub fn target_delay_ms(&self) -> f64 {
        self.jitter.target_delay_ms()
    }

    /// 队列里待播的包数（诊断用）。
    pub fn pending_packets(&self) -> usize {
        self.jitter.pending()
    }

    /// 队首与播放头的序号差（帧，诊断用）。
    pub fn head_offset_frames(&self) -> Option<i32> {
        self.jitter.head_offset_frames()
    }

    pub fn reset(&mut self) {
        self.jitter.reset();
    }

    /// Feed a received packet into the jitter buffer.
    pub fn push(
        &mut self,
        seq: u32,
        timestamp: u64,
        frame_type: FrameType,
        payload: Vec<u8>,
        arrival_ms: f64,
    ) -> PushOutcome {
        let packet = JitterPacket {
            seq,
            timestamp,
            frame_type,
            payload,
            arrived_at_ms: arrival_ms,
        };
        let outcome = self.jitter.push(packet, arrival_ms);
        if matches!(outcome, PushOutcome::TooOld | PushOutcome::Duplicate) {
            self.stats.push_rejected += 1;
        }
        outcome
    }

    /// Pull the next playable frame into `out` (must hold one frame: `frame_samples()`).
    /// Returns `None` if the playout schedule has not reached the next frame yet.
    pub fn pull(&mut self, now_ms: f64, out: &mut [f32]) -> Option<PullResult> {
        let need = self.frame_samples();
        if out.len() < need {
            return None;
        }
        let out = &mut out[..need];
        match self.jitter.pop(now_ms)? {
            PopEvent::Ready(pkt) => {
                if pkt.frame_type != FrameType::Opus {
                    // Non-Opus payloads are treated as loss for the audio path.
                    out.fill(0.0);
                    self.stats.plc += 1;
                    return Some(PullResult {
                        kind: DecodeKind::Plc,
                        samples: need,
                        seq: pkt.seq,
                    });
                }
                match self.decoder.decode_into(&pkt.payload, out, false) {
                    Ok(n) => {
                        self.stats.normal += 1;
                        Some(PullResult {
                            kind: DecodeKind::Normal,
                            samples: n,
                            seq: pkt.seq,
                        })
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, seq = pkt.seq, "opus decode failed, applying PLC");
                        self.conceal(out, pkt.seq)
                    }
                }
            }
            PopEvent::Missing { seq } => {
                if self.fec_enabled {
                    // Look for the next packet: it carries the redundant copy of the lost frame.
                    if let Some(next) = self.jitter.peek(seq.wrapping_add(1)) {
                        let payload = next.payload.clone();
                        if self.decoder.decode_into(&payload, out, true).is_ok() {
                            self.stats.fec += 1;
                            return Some(PullResult {
                                kind: DecodeKind::Fec,
                                samples: need,
                                seq,
                            });
                        }
                    }
                }
                self.conceal(out, seq)
            }
        }
    }

    fn conceal(&mut self, out: &mut [f32], seq: u32) -> Option<PullResult> {
        match self.decoder.decode_plc(out) {
            Ok(n) => {
                self.stats.plc += 1;
                Some(PullResult {
                    kind: DecodeKind::Plc,
                    samples: n,
                    seq,
                })
            }
            Err(e) => {
                tracing::warn!(error = %e, "PLC failed, emitting silence");
                out.fill(0.0);
                self.stats.plc += 1;
                Some(PullResult {
                    kind: DecodeKind::Plc,
                    samples: self.frame_samples(),
                    seq,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::OpusEncoder;
    use micweave_core::signal::{power_db, sine_blocks};

    fn encode_stream(frames: usize) -> (AudioFormat, Vec<Vec<u8>>) {
        let format = AudioFormat::mono(48_000);
        let mut enc = OpusEncoder::new(format, 20, 48_000, true).unwrap();
        enc.set_packet_loss_percent(10).unwrap();
        let tone = sine_blocks(440.0, 48_000, (frames * 20) as f32 / 1000.0);
        let mut packets = Vec::new();
        let mut buf = vec![0u8; 512];
        for chunk in tone.chunks_exact(960).take(frames) {
            let n = enc.encode(chunk, &mut buf).unwrap();
            packets.push(buf[..n].to_vec());
        }
        (format, packets)
    }

    #[test]
    fn decodes_clean_stream_in_order() {
        let (format, packets) = encode_stream(10);
        let mut rx = ReceiverPipeline::new(format, 20, 60, 40, 80, true).unwrap();
        for (i, p) in packets.iter().enumerate() {
            rx.push(
                i as u32,
                i as u64 * 960,
                FrameType::Opus,
                p.clone(),
                i as f64 * 20.0,
            );
        }
        let mut out = [0.0f32; 960];
        let mut total = 0usize;
        let mut normal = 0;
        let mut now = 0.0;
        while now < 400.0 {
            if let Some(r) = rx.pull(now, &mut out) {
                total += r.samples;
                if r.kind == DecodeKind::Normal {
                    normal += 1;
                }
            }
            now += 1.0;
        }
        assert_eq!(normal, 10);
        assert_eq!(total, 9600);
        assert_eq!(rx.stats().plc, 0);
    }

    #[test]
    fn missing_frame_is_concealed_or_recovered() {
        let (format, packets) = encode_stream(10);
        let mut rx = ReceiverPipeline::new(format, 20, 60, 40, 80, true).unwrap();
        for (i, p) in packets.iter().enumerate() {
            if i == 5 {
                continue; // simulate loss of seq 5
            }
            rx.push(
                i as u32,
                i as u64 * 960,
                FrameType::Opus,
                p.clone(),
                i as f64 * 20.0,
            );
        }
        let mut out = [0.0f32; 960];
        let mut frames = 0usize;
        let mut kinds = Vec::new();
        let mut now = 0.0;
        while now < 450.0 {
            if let Some(r) = rx.pull(now, &mut out) {
                frames += 1;
                kinds.push(r.kind);
                assert_eq!(r.samples, 960);
                assert!(out.iter().all(|x| x.is_finite()));
                assert!(
                    power_db(&out) > -70.0,
                    "concealed frame should not be silent"
                );
            }
            now += 1.0;
        }
        assert_eq!(frames, 10, "kinds={kinds:?}");
        assert!(
            kinds[5] == DecodeKind::Fec || kinds[5] == DecodeKind::Plc,
            "expected FEC/PLC for lost frame, got {:?}",
            kinds[5]
        );
        assert_eq!(rx.jitter_stats().missing, 1);
        assert!(rx.stats().fec + rx.stats().plc >= 1);
    }

    #[test]
    fn plc_only_when_fec_disabled() {
        let (format, packets) = encode_stream(6);
        let mut rx = ReceiverPipeline::new(format, 20, 60, 40, 80, false).unwrap();
        for (i, p) in packets.iter().enumerate() {
            if i == 3 {
                continue;
            }
            rx.push(
                i as u32,
                i as u64 * 960,
                FrameType::Opus,
                p.clone(),
                i as f64 * 20.0,
            );
        }
        let mut out = [0.0f32; 960];
        let mut kinds = Vec::new();
        let mut now = 0.0;
        while now < 300.0 {
            if let Some(r) = rx.pull(now, &mut out) {
                kinds.push(r.kind);
            }
            now += 1.0;
        }
        assert_eq!(kinds.len(), 6);
        assert_eq!(kinds[3], DecodeKind::Plc);
        assert_eq!(rx.stats().plc, 1);
        assert_eq!(rx.stats().fec, 0);
    }

    #[test]
    fn short_output_buffer_rejected() {
        let format = AudioFormat::mono(48_000);
        let mut rx = ReceiverPipeline::new(format, 20, 60, 40, 80, true).unwrap();
        rx.push(0, 0, FrameType::Opus, vec![0u8; 10], 0.0);
        let mut small = [0.0f32; 10];
        assert!(rx.pull(1000.0, &mut small).is_none());
    }
}
