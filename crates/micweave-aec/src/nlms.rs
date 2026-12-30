//! Built-in NLMS acoustic echo canceller.
//!
//! A time-domain normalised least-mean-squares adaptive filter with:
//! - 512–1024 tap echo tail (default 1024 samples = 64 ms at 16 kHz, matching the far-end
//!   reference alignment window),
//! - double-talk detection that freezes adaptation while local speech is present,
//! - optional comfort noise and residual echo suppression.
//!
//! This engine is the deterministic CPU fallback when the LocalVQE model/library is not
//! installed, and it is used by tests and benchmarks as a reference.

use crate::engine::{AecEngine, Backend};
use micweave_core::{Error, Result, AEC_HOP, AEC_SAMPLE_RATE};

#[derive(Debug, Clone)]
pub struct NlmsConfig {
    /// Filter length in samples. Must be a power of two (e.g. 512, 1024, 2048).
    pub filter_len: usize,
    /// Normalised step size (0 < mu <= 1).
    pub mu: f32,
    /// Adaptation is frozen when the near-end energy exceeds estimated echo energy by this
    /// factor (double-talk guard).
    pub double_talk_ratio: f32,
    /// Residual echo suppression strength in 0..=1 (0 = off).
    pub residual_suppression: f32,
    /// Regularisation added to the input power (prevents division by zero in silence).
    pub regularization: f32,
}

impl Default for NlmsConfig {
    fn default() -> Self {
        Self {
            filter_len: 1024,
            mu: 0.5,
            double_talk_ratio: 2.0,
            residual_suppression: 0.0,
            regularization: 1e-6,
        }
    }
}

pub struct NlmsAec {
    cfg: NlmsConfig,
    w: Vec<f32>,
    x_ring: Vec<f32>,
    pos: usize,
    power: f32,
    /// Smoothed power of the echo estimate `y` (used for double-talk detection).
    y_power: f32,
    /// Smoothed power of the residual `e` (used for ERLE estimate).
    echo_power: f32,
    mic_power: f32,
    bypassed: bool,
    frames_processed: u64,
}

impl NlmsAec {
    pub fn new(cfg: NlmsConfig) -> Result<Self> {
        if cfg.filter_len < 16 || !cfg.filter_len.is_power_of_two() {
            return Err(Error::InvalidConfig(
                "nlms filter_len must be a power of two >= 16".into(),
            ));
        }
        if cfg.mu <= 0.0 || cfg.mu > 1.0 {
            return Err(Error::InvalidConfig("nlms mu must be in (0, 1]".into()));
        }
        Ok(Self {
            w: vec![0.0; cfg.filter_len],
            x_ring: vec![0.0; cfg.filter_len],
            cfg,
            pos: 0,
            power: 0.0,
            y_power: 0.0,
            echo_power: 0.0,
            mic_power: 0.0,
            bypassed: false,
            frames_processed: 0,
        })
    }

    /// Current filter coefficients (for diagnostics/tests).
    pub fn weights(&self) -> &[f32] {
        &self.w
    }

    pub fn frames_processed(&self) -> u64 {
        self.frames_processed
    }

    /// Smoothed ERLE estimate in dB based on internal power trackers.
    pub fn estimated_erle_db(&self) -> f32 {
        if self.echo_power <= 1e-12 || self.mic_power <= 1e-12 {
            0.0
        } else {
            10.0 * (self.mic_power / self.echo_power).log10()
        }
    }

    #[inline]
    fn process_sample(&mut self, mic: f32, far: f32) -> f32 {
        let len = self.cfg.filter_len;
        let mask = len - 1;
        // Push the new far-end sample into the ring buffer.
        self.pos = (self.pos + 1) & mask;
        let old = self.x_ring[self.pos];
        self.x_ring[self.pos] = far;
        self.power += far * far - old * old;
        if self.power < 0.0 {
            self.power = 0.0;
        }

        // Echo estimate: y = sum_j w[j] * x[n-j].
        let mut y = 0.0f32;
        for j in 0..len {
            let idx = (self.pos + len - j) & mask;
            y += self.w[j] * self.x_ring[idx];
        }

        let e = mic - y;
        let e_power = e * e;
        let mic_p2 = mic * mic;

        // Smooth power envelopes.
        self.y_power += (y * y - self.y_power) * 0.002;
        self.echo_power += (e_power - self.echo_power) * 0.002;
        self.mic_power += (mic_p2 - self.mic_power) * 0.002;

        // Double-talk guard: once the filter has converged, the echo estimate explains most
        // of the microphone signal during single talk. If the mic becomes much louder than
        // the echo estimate, local speech is present — freeze adaptation so the filter does
        // not diverge while cancelling the near-end talker.
        let double_talk = self.frames_processed > 50
            && self.y_power > 1e-7
            && self.mic_power > self.cfg.double_talk_ratio * self.y_power;
        // Freeze adaptation during double talk; the converged filter is preserved and
        // adaptation resumes as soon as the near-end talker stops.
        let mu = if double_talk { 0.0 } else { self.cfg.mu };

        let denom = self.power + self.cfg.regularization;
        if denom > 1e-9 && far != 0.0 {
            let step = mu * e / denom;
            // w += step * x[n-j]
            for j in 0..len {
                let idx = (self.pos + len - j) & mask;
                self.w[j] += step * self.x_ring[idx];
            }
        }

        // Optional residual echo suppression (Wiener-like scalar gain).
        if self.cfg.residual_suppression > 0.0 && e_power > 1e-12 {
            let ratio = (e_power + self.echo_power * 0.25) / e_power;
            let g = (1.0 / ratio.sqrt()).clamp(1.0 - self.cfg.residual_suppression, 1.0);
            e * g
        } else {
            e
        }
    }
}

impl AecEngine for NlmsAec {
    fn name(&self) -> &str {
        "nlms"
    }

    fn backend(&self) -> Backend {
        Backend::Nlms
    }

    fn sample_rate(&self) -> u32 {
        AEC_SAMPLE_RATE
    }

    fn hop_size(&self) -> usize {
        AEC_HOP
    }

    fn latency_samples(&self) -> usize {
        // NLMS is a causal FIR; block processing adds one hop of latency.
        AEC_HOP
    }

    fn process_into(&mut self, mic: &[f32], far_end: &[f32], out: &mut [f32]) -> Result<()> {
        if mic.len() != AEC_HOP || far_end.len() != AEC_HOP || out.len() != AEC_HOP {
            return Err(Error::Aec(format!(
                "nlms expects {AEC_HOP}-sample hops (mic {}, far {}, out {})",
                mic.len(),
                far_end.len(),
                out.len()
            )));
        }
        if self.bypassed {
            out.copy_from_slice(mic);
            return Ok(());
        }
        for i in 0..AEC_HOP {
            out[i] = self.process_sample(mic[i], far_end[i]);
        }
        self.frames_processed += 1;
        Ok(())
    }

    fn reset(&mut self) {
        self.w.fill(0.0);
        self.x_ring.fill(0.0);
        self.pos = 0;
        self.power = 0.0;
        self.y_power = 0.0;
        self.echo_power = 0.0;
        self.mic_power = 0.0;
        self.frames_processed = 0;
    }

    fn is_bypassed(&self) -> bool {
        self.bypassed
    }

    fn set_bypass(&mut self, bypassed: bool) {
        self.bypassed = bypassed;
    }

    fn erle_db(&self) -> Option<f32> {
        Some(self.estimated_erle_db())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use micweave_core::signal::{erle_db, rms, sine_blocks, Rng};

    /// Simulate an echo path: mic[n] = 0.6*ref[n-300] + 0.25*ref[n-305] - 0.1*ref[n-312].
    fn echo_path(reference: &[f32]) -> Vec<f32> {
        let mut mic = vec![0.0f32; reference.len()];
        for n in 0..reference.len() {
            let mut v = 0.0;
            if n >= 300 {
                v += 0.6 * reference[n - 300];
            }
            if n >= 305 {
                v += 0.25 * reference[n - 305];
            }
            if n >= 312 {
                v -= 0.1 * reference[n - 312];
            }
            mic[n] = v;
        }
        mic
    }

    fn run_frames(aec: &mut NlmsAec, mic: &[f32], far: &[f32]) -> Vec<f32> {
        let mut out = Vec::with_capacity(mic.len());
        for (m, f) in mic.chunks_exact(AEC_HOP).zip(far.chunks_exact(AEC_HOP)) {
            let mut o = [0.0f32; AEC_HOP];
            aec.process_into(m, f, &mut o).unwrap();
            out.extend_from_slice(&o);
        }
        out
    }

    #[test]
    fn converges_and_suppresses_echo_by_more_than_15db() {
        let sample_rate = 16_000;
        let seconds = 5.0;
        let n = (sample_rate as f32 * seconds) as usize;
        let mut rng = Rng::new(1234);
        let reference = rng.white_noise(n, 0.3);
        let mic = echo_path(&reference);

        let mut aec = NlmsAec::new(NlmsConfig::default()).unwrap();
        let residual = run_frames(&mut aec, &mic, &reference);

        // Measure on the last 1.5 s after convergence.
        let start = n - sample_rate as usize * 3 / 2;
        let before = erle_db(&mic[start..], &residual[start..]);
        assert!(before > 15.0, "ERLE {before} dB too low");
        assert!(
            aec.weights().iter().any(|w| w.abs() > 0.1),
            "filter failed to adapt"
        );
        assert!(residual.iter().all(|x| x.is_finite()));
    }

    #[test]
    fn near_end_speech_is_preserved_during_double_talk() {
        let sample_rate = 16_000;
        let n = sample_rate as usize * 4;
        let mut rng = Rng::new(77);
        let reference = rng.white_noise(n, 0.2);
        let echo = echo_path(&reference);
        // Near-end speech appears from second 2 to 4 (sine bursts).
        let near = sine_blocks(300.0, 16_000, 2.0);
        let mut mic = echo.clone();
        for (i, s) in near.iter().enumerate() {
            mic.saturating_index_add(2 * sample_rate as usize + i, *s * 0.4);
        }
        let mut aec = NlmsAec::new(NlmsConfig::default()).unwrap();
        let residual = run_frames(&mut aec, &mic, &reference);

        // During double talk, echo energy is reduced substantially relative to the combined mic.
        let start = 3 * sample_rate as usize;
        let end = start + sample_rate as usize;
        let mic_energy = rms(&mic[start..end]);
        let res_energy = rms(&residual[start..end]);
        let near_rms = rms(&near[sample_rate as usize..2 * sample_rate as usize]) * 0.4;
        // Residual should be dominated by near-end speech, not echo.
        assert!(
            res_energy < mic_energy,
            "residual {res_energy} mic {mic_energy}"
        );
        assert!(
            res_energy > 0.4 * near_rms,
            "near-end speech over-suppressed: residual {res_energy}, near {near_rms}"
        );
        assert!(residual.iter().all(|x| x.is_finite()));
    }

    #[test]
    fn bypass_passes_mic_through() {
        let mut aec = NlmsAec::new(NlmsConfig::default()).unwrap();
        aec.set_bypass(true);
        let mic = [0.25f32; AEC_HOP];
        let far = [0.0f32; AEC_HOP];
        let mut out = [0.0f32; AEC_HOP];
        aec.process_into(&mic, &far, &mut out).unwrap();
        assert_eq!(out, mic);
        assert!(aec.is_bypassed());
    }

    #[test]
    fn rejects_wrong_hop_and_bad_config() {
        let mut aec = NlmsAec::new(NlmsConfig::default()).unwrap();
        let mut out = [0.0f32; 10];
        assert!(aec.process_into(&[0.0; 10], &[0.0; 10], &mut out).is_err());
        assert!(NlmsAec::new(NlmsConfig {
            filter_len: 1000,
            ..Default::default()
        })
        .is_err());
        assert!(NlmsAec::new(NlmsConfig {
            mu: 0.0,
            ..Default::default()
        })
        .is_err());
    }

    #[test]
    fn reset_clears_state() {
        let mut aec = NlmsAec::new(NlmsConfig::default()).unwrap();
        let n = 4096;
        let mut rng = Rng::new(5);
        let far = rng.white_noise(n, 0.2);
        let mic = echo_path(&far);
        run_frames(&mut aec, &mic, &far);
        assert!(aec.frames_processed() > 0);
        aec.reset();
        assert_eq!(aec.frames_processed(), 0);
        assert!(aec.weights().iter().all(|w| *w == 0.0));
        assert_eq!(aec.estimated_erle_db(), 0.0);
    }

    trait SaturatingIndexAdd {
        fn saturating_index_add(&mut self, idx: usize, val: f32);
    }
    impl SaturatingIndexAdd for Vec<f32> {
        fn saturating_index_add(&mut self, idx: usize, val: f32) {
            if idx < self.len() {
                self[idx] += val;
            }
        }
    }
}
