//! Test-signal helpers shared by tests, benchmarks and the synthetic CLI source.

use std::f32::consts::PI;

/// Generate `seconds` of a mono sine tone.
pub fn sine_blocks(freq_hz: f32, sample_rate: u32, seconds: f32) -> Vec<f32> {
    let n = (sample_rate as f32 * seconds) as usize;
    (0..n)
        .map(|i| (2.0 * PI * freq_hz * i as f32 / sample_rate as f32).sin() * 0.5)
        .collect()
}

/// RMS of a sequence (0 for empty input).
pub fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f64 = samples.iter().map(|&s| (s as f64) * (s as f64)).sum();
    (sum / samples.len() as f64).sqrt() as f32
}

/// Mean power in dBFS.
pub fn power_db(samples: &[f32]) -> f32 {
    let p = rms(samples);
    if p <= 1e-12 {
        -120.0
    } else {
        20.0 * p.log10()
    }
}

/// Echo Return Loss Enhancement: energy reduction from `mic` to `residual`, in dB.
pub fn erle_db(mic: &[f32], residual: &[f32]) -> f32 {
    let n = mic.len().min(residual.len());
    let e_in: f64 = mic[..n].iter().map(|&x| (x as f64) * (x as f64)).sum();
    let e_out: f64 = residual[..n].iter().map(|&x| (x as f64) * (x as f64)).sum();
    if e_out <= 1e-12 {
        return 120.0;
    }
    10.0 * (e_in / e_out).log10() as f32
}

/// Estimate the dominant frequency of a mono signal using zero crossings.
pub fn tone_frequency(samples: &[f32], sample_rate: f32) -> f32 {
    let mut crossings = 0usize;
    let mut first = None;
    let mut last = 0usize;
    for (i, w) in samples.windows(2).enumerate() {
        if w[0] <= 0.0 && w[1] > 0.0 {
            if first.is_none() {
                first = Some(i);
            }
            last = i;
            crossings += 1;
        }
    }
    if crossings < 2 {
        return 0.0;
    }
    let span = (last - first.unwrap_or(0)) as f32 / sample_rate;
    (crossings - 1) as f32 / span
}

/// Deterministic xorshift64* PRNG, avoiding a runtime dependency for test noise.
#[derive(Debug, Clone)]
pub struct Rng {
    state: u64,
}

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self { state: seed.max(1) }
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform in [0, 1).
    pub fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    pub fn next_f32(&mut self) -> f32 {
        self.next_f64() as f32
    }

    /// Uniform in [-1, 1).
    pub fn next_signed(&mut self) -> f32 {
        self.next_f32() * 2.0 - 1.0
    }

    pub fn range_usize(&mut self, upper: usize) -> usize {
        if upper == 0 {
            0
        } else {
            (self.next_u64() % upper as u64) as usize
        }
    }

    pub fn white_noise(&mut self, len: usize, gain: f32) -> Vec<f32> {
        (0..len).map(|_| self.next_signed() * gain).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rng_is_deterministic() {
        let mut a = Rng::new(42);
        let mut b = Rng::new(42);
        for _ in 0..100 {
            assert_eq!(a.next_u64(), b.next_u64());
        }
    }

    #[test]
    fn measures_tone_frequency() {
        let s = sine_blocks(440.0, 16_000, 1.0);
        let f = tone_frequency(&s, 16_000.0);
        assert!((f - 440.0).abs() < 2.0, "f={f}");
    }

    #[test]
    fn erle_of_identical_signals_is_zero() {
        let s = sine_blocks(200.0, 8000, 0.1);
        assert!(erle_db(&s, &s).abs() < 0.01);
        let quiet: Vec<f32> = s.iter().map(|x| x * 0.1).collect();
        assert!((erle_db(&s, &quiet) - 20.0).abs() < 0.05);
    }
}
