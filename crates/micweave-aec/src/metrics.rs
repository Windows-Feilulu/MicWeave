//! Objective AEC metrics: ERLE, segmental SNR improvement and a JSON evaluation report.
//!
//! PESQ and STOI require external reference implementations; MicWeave reports ERLE and
//! SNR-based proxies in-process and can optionally invoke the `pesq` Python package
//! (`scripts/aec_metrics.py`) for standardized scores.

use micweave_core::signal::erle_db;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct AecEvaluation {
    /// Echo return loss enhancement on the measured window (dB).
    pub erle_db: f32,
    /// Segmental SNR of the residual compared to the microphone signal (dB) — a proxy for
    /// how much cleaner the output is, without damaging near-end speech.
    pub seg_snr_db: f32,
    /// Energy ratio of residual to mic (linear).
    pub residual_to_mic_ratio: f32,
    pub window_samples: usize,
}

/// Evaluate echo suppression over `mic` (microphone) and `residual` (AEC output).
pub fn evaluate(mic: &[f32], residual: &[f32]) -> AecEvaluation {
    let n = mic.len().min(residual.len());
    let mic = &mic[..n];
    let residual = &residual[..n];
    let erle = erle_db(mic, residual);
    let seg = segmental_snr(mic, residual, 256);
    let e_mic: f64 = mic.iter().map(|x| (*x as f64).powi(2)).sum();
    let e_res: f64 = residual.iter().map(|x| (*x as f64).powi(2)).sum();
    let ratio = if e_mic > 1e-12 {
        (e_res / e_mic).sqrt() as f32
    } else {
        0.0
    };
    AecEvaluation {
        erle_db: erle,
        seg_snr_db: seg,
        residual_to_mic_ratio: ratio,
        window_samples: n,
    }
}

/// Average segmental SNR improvement over 256-sample segments, ignoring silent segments.
pub fn segmental_snr(mic: &[f32], residual: &[f32], segment_len: usize) -> f32 {
    let n = mic.len().min(residual.len());
    if n < segment_len {
        return 0.0;
    }
    let mut total = 0.0f64;
    let mut segments = 0usize;
    for (m, r) in mic.chunks(segment_len).zip(residual.chunks(segment_len)) {
        let e_m: f64 = m.iter().map(|x| (*x as f64).powi(2)).sum();
        if e_m < 1e-8 {
            continue;
        }
        let e_r: f64 = r.iter().map(|x| (*x as f64).powi(2)).sum();
        if e_r < 1e-12 {
            total += 60.0;
        } else {
            total += 10.0 * (e_m / e_r).log10();
        }
        segments += 1;
    }
    if segments == 0 {
        0.0
    } else {
        (total / segments as f64) as f32
    }
}

/// Measure steady-state ERLE over the last `tail_ratio` of a run (after filter convergence).
pub fn steady_state_erle(mic: &[f32], residual: &[f32], tail_ratio: f32) -> f32 {
    let n = mic.len().min(residual.len());
    let start = n - (n as f32 * tail_ratio.clamp(0.0, 1.0)) as usize;
    erle_db(&mic[start..], &residual[start..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluate_reports_erle_for_attenuated_residual() {
        let mic: Vec<f32> = (0..4096).map(|i| (i as f32 * 0.05).sin() * 0.5).collect();
        let residual: Vec<f32> = mic.iter().map(|x| x * 0.1).collect();
        let ev = evaluate(&mic, &residual);
        assert!((ev.erle_db - 20.0).abs() < 0.2, "erle {}", ev.erle_db);
        assert!((ev.residual_to_mic_ratio - 0.1).abs() < 0.01);
        assert!((ev.seg_snr_db - 20.0).abs() < 0.5, "seg {}", ev.seg_snr_db);
        assert_eq!(ev.window_samples, 4096);
    }

    #[test]
    fn silent_mic_yields_zero_segmental_snr() {
        let mic = vec![0.0f32; 1024];
        let residual = vec![0.0f32; 1024];
        assert_eq!(segmental_snr(&mic, &residual, 256), 0.0);
        let ev = evaluate(&mic, &residual);
        assert!(ev.erle_db >= 0.0 || ev.erle_db.is_finite());
    }

    #[test]
    fn steady_state_uses_tail_window() {
        let mic = vec![1.0f32; 1000];
        let mut residual = vec![1.0f32; 500];
        residual.extend(vec![0.1f32; 500]);
        let e = steady_state_erle(&mic, &residual, 0.5);
        assert!((e - 20.0).abs() < 0.1, "e={e}");
    }
}
