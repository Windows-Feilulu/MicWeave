//! Microphone / far-end reference time alignment.
//!
//! The AEC only works when the reference is aligned with the microphone signal. We estimate
//! the residual delay with a normalised cross-correlation search over ±`max_delay` samples
//! (default ±20 ms at 16 kHz) and shift the reference accordingly.

use std::collections::VecDeque;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DelayEstimate {
    /// Positive: microphone lags the reference by this many samples (echo arrives later).
    /// Negative: microphone leads the reference.
    pub delay_samples: isize,
    pub delay_ms: f64,
    /// Peak normalised correlation magnitude (0..=1).
    pub confidence: f32,
}

/// Estimate the delay of `mic` relative to `reference` (both mono, same length).
pub fn estimate_delay(
    mic: &[f32],
    reference: &[f32],
    max_delay: usize,
    sample_rate: u32,
) -> DelayEstimate {
    let n = mic.len().min(reference.len());
    let max_delay = max_delay.min(n.saturating_sub(1));
    let mut best_lag = 0isize;
    let mut best_corr = 0f32;
    if n == 0 {
        return DelayEstimate {
            delay_samples: 0,
            delay_ms: 0.0,
            confidence: 0.0,
        };
    }
    for lag in -(max_delay as isize)..=(max_delay as isize) {
        let mut dot = 0.0f64;
        let mut e_mic = 0.0f64;
        let mut e_ref = 0.0f64;
        for (i, &m_sample) in mic.iter().enumerate().take(n) {
            let j = i as isize - lag;
            if j < 0 || j >= n as isize {
                continue;
            }
            let m = m_sample as f64;
            let r = reference[j as usize] as f64;
            dot += m * r;
            e_mic += m * m;
            e_ref += r * r;
        }
        let denom = (e_mic * e_ref).sqrt();
        let norm: f64 = if denom > 1e-12 { dot / denom } else { 0.0 };
        if norm.abs() > best_corr as f64 {
            best_corr = norm.abs() as f32;
            best_lag = lag;
        }
    }
    DelayEstimate {
        delay_samples: best_lag,
        delay_ms: best_lag as f64 * 1000.0 / sample_rate as f64,
        confidence: best_corr,
    }
}

/// Coarse delay estimate from the energy envelope of both signals.
///
/// Sample-accurate correlation (`estimate_delay`) costs `O(samples · max_delay)`, which is
/// prohibitive for the hundreds of milliseconds a loudspeaker round trip can span. The
/// envelope runs at 1 kHz, so a ±1 s search stays cheap; the coarse result is afterwards
/// refined with sample-accurate correlation in a narrow window (see `micweave-engine`'s
/// calibration routine).
pub fn estimate_delay_envelope(
    mic: &[f32],
    reference: &[f32],
    max_delay_ms: f64,
    sample_rate: u32,
) -> DelayEstimate {
    let block = (sample_rate as usize / 1000).max(1);
    let env_mic = envelope(mic, block);
    let env_ref = envelope(reference, block);
    let n = env_mic.len().min(env_ref.len());
    if n == 0 {
        return DelayEstimate {
            delay_samples: 0,
            delay_ms: 0.0,
            confidence: 0.0,
        };
    }
    let max_lag = max_delay_ms.round() as isize;
    let max_lag = max_lag.clamp(0, n as isize - 1);
    // Compare the means so silent stretches do not dominate the correlation.
    let mean_mic = env_mic[..n].iter().sum::<f32>() / n as f32;
    let mean_ref = env_ref[..n].iter().sum::<f32>() / n as f32;
    let mut best_lag = 0isize;
    let mut best_corr = 0f64;
    for lag in -max_lag..=max_lag {
        let mut dot = 0.0f64;
        let mut e_m = 0.0f64;
        let mut e_r = 0.0f64;
        for (i, &mic_env) in env_mic.iter().enumerate().take(n) {
            let j = i as isize - lag;
            if j < 0 || j >= n as isize {
                continue;
            }
            let m = (mic_env - mean_mic) as f64;
            let r = (env_ref[j as usize] - mean_ref) as f64;
            dot += m * r;
            e_m += m * m;
            e_r += r * r;
        }
        let denom = (e_m * e_r).sqrt();
        let norm = if denom > 1e-12 { dot / denom } else { 0.0 };
        if norm > best_corr {
            best_corr = norm;
            best_lag = lag;
        }
    }
    let delay_samples = best_lag * block as isize;
    DelayEstimate {
        delay_samples,
        delay_ms: delay_samples as f64 * 1000.0 / sample_rate as f64,
        confidence: best_corr as f32,
    }
}

/// Mean-square envelope at 1 kHz (one value per `block` samples).
fn envelope(samples: &[f32], block: usize) -> Vec<f32> {
    samples
        .chunks(block)
        .map(|c| c.iter().map(|s| s * s).sum::<f32>() / c.len() as f32)
        .collect()
}

/// Streaming reference shifter with a bounded delay line.
pub struct DelayAligner {
    max_delay: usize,
    sample_rate: u32,
    delay: isize,
    /// Most recent `max_delay` reference samples (oldest first).
    line: VecDeque<f32>,
}

impl DelayAligner {
    pub fn new(max_delay: usize, sample_rate: u32) -> Self {
        let max_delay = max_delay.max(1);
        Self {
            max_delay,
            sample_rate,
            delay: 0,
            line: VecDeque::with_capacity(max_delay + 256),
        }
    }

    pub fn max_delay(&self) -> usize {
        self.max_delay
    }

    pub fn delay(&self) -> isize {
        self.delay
    }

    pub fn delay_ms(&self) -> f64 {
        self.delay as f64 * 1000.0 / self.sample_rate as f64
    }

    /// Estimate and apply a new delay from an observation window.
    pub fn update(&mut self, mic: &[f32], reference: &[f32]) -> DelayEstimate {
        let est = estimate_delay(mic, reference, self.max_delay, self.sample_rate);
        self.delay = est.delay_samples;
        est
    }

    pub fn set_delay(&mut self, delay_samples: isize) {
        self.delay = delay_samples.clamp(-(self.max_delay as isize), self.max_delay as isize);
    }

    pub fn reset(&mut self) {
        self.line.clear();
    }

    /// Shift `reference` by the current delay. Positive delay holds samples back (emitting
    /// zeros until the delay line fills); negative delay advances the reference.
    pub fn align(&mut self, reference: &[f32]) -> Vec<f32> {
        let mut out = Vec::with_capacity(reference.len());
        let hist_len = self.line.len();
        if self.delay >= 0 {
            let d = self.delay;
            for i in 0..reference.len() {
                let pos = hist_len as isize + i as isize - d;
                if pos < 0 {
                    out.push(0.0);
                } else if (pos as usize) < hist_len {
                    out.push(self.line[pos as usize]);
                } else {
                    out.push(reference[pos as usize - hist_len]);
                }
            }
            self.line.extend(reference.iter().copied());
            while self.line.len() > self.max_delay {
                self.line.pop_front();
            }
        } else {
            let skip = (-self.delay) as usize;
            for i in 0..reference.len() {
                out.push(*reference.get(i + skip).unwrap_or(&0.0));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use micweave_core::signal::Rng;

    #[test]
    fn estimates_known_delay() {
        let mut rng = Rng::new(4242);
        let reference = rng.white_noise(4096, 0.3);
        let delay = 120usize;
        let mut mic = vec![0.0f32; reference.len()];
        for n in delay..reference.len() {
            mic[n] = 0.5 * reference[n - delay];
        }
        let est = estimate_delay(&mic, &reference, 320, 16_000);
        assert!(
            (est.delay_samples - delay as isize).abs() <= 1,
            "estimate {} (expected {delay})",
            est.delay_samples
        );
        assert!(est.confidence > 0.9, "confidence {}", est.confidence);
        assert!((est.delay_ms - 7.5).abs() < 0.2);
    }

    #[test]
    fn estimates_zero_delay_for_aligned_signals() {
        let mut rng = Rng::new(9);
        let s = rng.white_noise(2048, 0.2);
        let est = estimate_delay(&s, &s, 320, 16_000);
        assert_eq!(est.delay_samples, 0);
        assert!(est.confidence > 0.95);
    }

    #[test]
    fn estimates_negative_delay_when_mic_leads() {
        let mut rng = Rng::new(11);
        let reference = rng.white_noise(4096, 0.2);
        let lead = 80usize;
        let mut mic = vec![0.0f32; reference.len()];
        mic[..reference.len() - lead].copy_from_slice(&reference[lead..]);
        let est = estimate_delay(&mic, &reference, 320, 16_000);
        assert!(
            (est.delay_samples + lead as isize).abs() <= 1,
            "estimate {} expected -{lead}",
            est.delay_samples
        );
    }

    #[test]
    fn aligner_delays_reference_in_streaming_blocks() {
        let mut rng = Rng::new(10);
        let reference = rng.white_noise(2048, 0.2);
        let mut aligner = DelayAligner::new(320, 16_000);
        let delay = 50usize;
        let mut mic = vec![0.0f32; reference.len()];
        mic[delay..].copy_from_slice(&reference[..reference.len() - delay]);
        let est = aligner.update(&mic, &reference);
        assert!((est.delay_samples - delay as isize).abs() <= 1);
        let mut aligned = Vec::new();
        for chunk in reference.chunks(256) {
            aligned.extend(aligner.align(chunk));
        }
        assert_eq!(aligned.len(), reference.len());
        // After the delay line fills, aligned reference matches the delayed mic.
        let start = 200;
        let corr: f32 = aligned[start..]
            .iter()
            .zip(mic[start..].iter())
            .map(|(a, b)| a * b)
            .sum();
        let ea: f32 = aligned[start..].iter().map(|a| a * a).sum();
        let eb: f32 = mic[start..].iter().map(|b| b * b).sum();
        let norm = corr / (ea.sqrt() * eb.sqrt());
        assert!(norm > 0.9, "aligned correlation {norm}");
        assert_eq!(aligner.delay(), est.delay_samples);
        assert!((aligner.delay_ms() - 3.125).abs() < 0.2);
    }

    #[test]
    fn negative_delay_advances_reference() {
        let mut aligner = DelayAligner::new(16, 16_000);
        aligner.set_delay(-2);
        let out = aligner.align(&[1.0, 2.0, 3.0, 4.0]);
        assert_eq!(out, vec![3.0, 4.0, 0.0, 0.0]);
    }

    #[test]
    fn envelope_estimates_large_delay() {
        // 400 ms is far outside the sample-accurate search window used by the stage.
        let mut rng = Rng::new(31_337);
        let reference = rng.white_noise(48_000 * 2, 0.3);
        let delay = 19_200usize;
        let mut mic = vec![0.0f32; reference.len()];
        for i in delay..reference.len() {
            mic[i] = 0.4 * reference[i - delay];
        }
        let est = estimate_delay_envelope(&mic, &reference, 1_000.0, 48_000);
        assert!((est.delay_ms - 400.0).abs() <= 2.0, "{}", est.delay_ms);
        assert!(est.confidence > 0.5, "confidence {}", est.confidence);
    }

    #[test]
    fn envelope_handles_silence() {
        let est = estimate_delay_envelope(&[0.0; 4800], &[0.0; 4800], 500.0, 48_000);
        assert_eq!(est.delay_samples, 0);
        assert!(est.confidence.is_finite());
    }
}
