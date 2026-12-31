//! Deterministic end-to-end latency measurement over the real codec/transport pieces with a
//! simulated network (impairment model + jitter buffer), producing p50/p95/p99 reports.

use micweave_core::{AudioFormat, LatencyStats, Result};
use micweave_transport::{FrameType, Netem, NetemConfig, OpusEncoder, ReceiverPipeline};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LatencyReport {
    pub seconds: u32,
    pub seed: u64,
    pub netem: NetemConfig,
    pub frames_sent: usize,
    pub frames_played: usize,
    pub packets_dropped: u64,
    pub packets_delivered: u64,
    pub decode_normal: u64,
    pub decode_fec: u64,
    pub decode_plc: u64,
    /// End-to-end latency from capture start to playout start of each frame, in ms.
    pub stats: LatencyStats,
    pub budget_ms: f64,
    pub p95_within_budget: bool,
}

/// Measure end-to-end latency of the 48 kHz mono 20 ms Opus pipeline: capture → encode →
/// network (netem) → jitter buffer → decode → playout, simulated at 1 ms resolution.
pub fn measure(netem_cfg: NetemConfig, seconds: u32, seed: u64) -> Result<LatencyReport> {
    let format = AudioFormat::mono(48_000);
    let frame_ms = 20usize;
    let frame_samples = format.samples_for_ms(frame_ms); // 960
    let frames_sent = seconds as usize * 1000 / frame_ms;
    let total_audio_ms = frames_sent as f64 * frame_ms as f64;

    let mut encoder = OpusEncoder::new(format, frame_ms, 32_000, true)?;
    encoder.set_packet_loss_percent(10)?;
    let mut netem = Netem::new(netem_cfg, seed)?;

    // Encode every frame and schedule it through the impairment model.
    //
    // The tone is generated frame by frame with a phase accumulator instead of rendering the
    // whole clip up front: pre-rendering 48 kHz float audio costs ~11 MB per minute, which for a
    // long `--seconds` run is the dominant memory footprint of this tool.
    let mut arrivals: Vec<(f64, u32, Vec<u8>)> = Vec::new();
    let mut send_times: Vec<f64> = Vec::with_capacity(frames_sent);
    let mut payload = vec![0u8; 1500];
    let mut frame = vec![0.0f32; frame_samples];
    let phase_step = 2.0 * std::f64::consts::PI * 440.0 / 48_000.0;
    let mut phase = 0.0f64;
    for i in 0..frames_sent {
        let send_ms = i as f64 * frame_ms as f64;
        for s in frame.iter_mut() {
            *s = (phase.sin() * 0.5) as f32;
            phase += phase_step;
        }
        let n = encoder.encode(&frame, &mut payload)?;
        send_times.push(send_ms);
        for d in netem.schedule(payload[..n].to_vec(), send_ms) {
            arrivals.push((d.at_ms, i as u32, d.payload));
        }
    }
    arrivals.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
    let netem_stats = netem.stats();

    // Seed the playout buffer exactly like a receiving session does: the configured base
    // (`transport.jitter_target_ms`, 40 ms) plus the buffer's own jitter tracking, clamped to
    // the documented 40–80 ms window. Pre-inflating the base by 2× the netem maximum jitter
    // double-counted the jitter allowance (netem's `jitter_ms` is the *maximum* of a uniform
    // distribution, whose standard deviation is only ≈0.29× that value), which pushed p99 past
    // the 100 ms budget on moderate links. One-way delay is not folded in either: it already
    // delays every packet before playout.
    let base_ms = 40u32;
    let mut pipeline =
        ReceiverPipeline::new(format, frame_ms as u32, base_ms, frame_ms as u32, 80, true)?;

    let mut tracker = Vec::with_capacity(frames_sent);
    let mut cursor = 0usize;
    let horizon_ms = total_audio_ms + 1_500.0;
    let mut t_ms = 0usize;
    let mut frame_buf = vec![0.0f32; frame_samples];
    let mut all_played = false;

    while (t_ms as f64) <= horizon_ms && !all_played {
        let now = t_ms as f64;
        while cursor < arrivals.len() && arrivals[cursor].0 <= now {
            let (arrival, seq, payload) = &arrivals[cursor];
            // Opus transport timestamp is a 48 kHz sample counter.
            pipeline.push(
                *seq,
                *seq as u64 * frame_samples as u64,
                FrameType::Opus,
                payload.clone(),
                *arrival,
            );
            cursor += 1;
        }
        while let Some(res) = pipeline.pull(now, &mut frame_buf) {
            if (res.seq as usize) < send_times.len() {
                tracker.push(now - send_times[res.seq as usize]);
            }
            if tracker.len() >= send_times.len() {
                // 整段音频已经播完：对端停止发送之后的补偿帧（接收端现在会按播放时钟继续
                // 产出 PLC，避免声卡回调读空）不属于本次测量，不能算进补偿占比。
                all_played = true;
                break;
            }
        }
        t_ms += 1;
    }

    let stats = micweave_core::latency::stats_from_samples(&tracker);
    let rx_stats = pipeline.stats();
    let p95_within_budget = stats.count > 0 && stats.p95_ms <= 100.0;

    Ok(LatencyReport {
        seconds,
        seed,
        netem: netem_cfg,
        frames_sent,
        frames_played: tracker.len(),
        packets_dropped: netem_stats.dropped,
        packets_delivered: netem_stats.delivered,
        decode_normal: rx_stats.normal,
        decode_fec: rx_stats.fec,
        decode_plc: rx_stats.plc,
        stats,
        budget_ms: 100.0,
        p95_within_budget,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_network_latency_is_within_budget() {
        let cfg = NetemConfig {
            delay_ms: 10.0,
            jitter_ms: 0.0,
            loss_rate: 0.0,
            duplicate_rate: 0.0,
            reorder_rate: 0.0,
        };
        let report = measure(cfg, 2, 7).unwrap();
        assert!(report.stats.count > 80, "count {}", report.stats.count);
        assert!(
            report.stats.p95_ms <= 100.0,
            "p95 {} ms",
            report.stats.p95_ms
        );
        assert!(
            report.stats.p95_ms >= 45.0,
            "p95 too low {}",
            report.stats.p95_ms
        );
        assert!(report.p95_within_budget);
        assert_eq!(report.packets_dropped, 0);
        assert!(report.decode_plc <= 1);
    }

    #[test]
    fn lossy_jittery_network_still_reports_stats() {
        let cfg = NetemConfig {
            delay_ms: 20.0,
            jitter_ms: 10.0,
            loss_rate: 0.03,
            duplicate_rate: 0.01,
            reorder_rate: 0.05,
        };
        let report = measure(cfg, 2, 11).unwrap();
        assert!(report.stats.count > 50, "count {}", report.stats.count);
        assert!(report.packets_dropped > 0);
        assert!(
            report.decode_fec + report.decode_plc > 0,
            "expected concealment/recovery on lossy network"
        );
        assert!(report.stats.p99_ms.is_finite());
    }

    #[test]
    fn moderate_jitter_stays_within_budget() {
        // Regression guard for the former p99 ≈ 104 ms: the simulator inflated the playout base
        // by 2× the netem maximum jitter on top of the buffer's own jitter adaptation.
        let cfg = NetemConfig {
            delay_ms: 20.0,
            jitter_ms: 10.0,
            loss_rate: 0.02,
            duplicate_rate: 0.0,
            reorder_rate: 0.0,
        };
        let report = measure(cfg, 10, 42).unwrap();
        assert!(report.stats.count > 400, "count {}", report.stats.count);
        assert!(
            report.stats.p99_ms <= 100.0,
            "p99 {} ms",
            report.stats.p99_ms
        );
    }

    #[test]
    fn duplicate_deliveries_are_ignored() {
        let cfg = NetemConfig {
            delay_ms: 5.0,
            jitter_ms: 2.0,
            loss_rate: 0.0,
            duplicate_rate: 0.2,
            reorder_rate: 0.0,
        };
        let report = measure(cfg, 1, 5).unwrap();
        assert!(report.packets_delivered > report.frames_sent as u64);
        assert!(report.stats.count <= report.frames_sent);
        assert!(report.stats.p95_ms <= 100.0);
    }
}
