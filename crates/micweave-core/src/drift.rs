//! Clock-drift compensation.
//!
//! Sender and receiver audio devices run on independent crystals, typically ±50–500 ppm apart.
//! Over a long session that turns into buffer underruns or overflows. The compensator watches
//! the fill level reported by the receiver queue and nudges the resampling ratio by up to
//! `max_correction` (default ±5000 ppm) so the queue stays near its target depth without
//! audible frame drops.

use crate::resample::SincResampler;
use crate::{Error, Result};

pub struct DriftCompensator {
    resampler: SincResampler,
    channels: usize,
    nominal_ratio: f64,
    target_fill: f64,
    max_correction: f64,
    kp: f64,
    smoothing: f64,
    correction: f64,
}

impl DriftCompensator {
    pub fn new(sample_rate: u32, channels: u16, target_fill_samples: usize) -> Self {
        let nominal_ratio = 1.0;
        let mut resampler = SincResampler::new(sample_rate, sample_rate, channels);
        resampler.set_rate_ratio(nominal_ratio);
        Self {
            resampler,
            channels: channels as usize,
            nominal_ratio,
            target_fill: target_fill_samples.max(1) as f64,
            max_correction: 0.005,
            kp: 0.5,
            smoothing: 0.05,
            correction: 0.0,
        }
    }

    pub fn with_limits(mut self, max_ppm: f64, kp: f64) -> Self {
        self.max_correction = (max_ppm / 1e6).max(0.0);
        self.kp = kp.max(0.0);
        self
    }

    pub fn target_fill_samples(&self) -> usize {
        self.target_fill as usize
    }

    /// Current ratio correction in parts-per-million (positive = consume input faster).
    pub fn correction_ppm(&self) -> f64 {
        self.correction * 1e6
    }

    /// Feed the current output-queue fill (in frames) and update the resampling ratio.
    /// Returns the newly applied correction in ppm.
    pub fn update_fill(&mut self, fill_samples: usize) -> f64 {
        let error = (fill_samples as f64 - self.target_fill) / self.target_fill;
        let desired = (error * self.kp).clamp(-self.max_correction, self.max_correction);
        self.correction += (desired - self.correction) * self.smoothing;
        let ratio = self.nominal_ratio * (1.0 + self.correction);
        self.resampler.set_rate_ratio(ratio);
        self.correction_ppm()
    }

    /// Resample `input`, updating the drift estimate from `fill_samples` first.
    pub fn process_into(
        &mut self,
        input: &[f32],
        fill_samples: usize,
        out: &mut [f32],
    ) -> Result<usize> {
        if input.len() % self.channels != 0 {
            return Err(Error::InvalidFormat(
                "drift compensator input is not frame aligned".into(),
            ));
        }
        self.update_fill(fill_samples);
        self.resampler.process_into(input, out)
    }

    pub fn max_out_samples(&self, input_samples: usize) -> usize {
        self.resampler.max_out_samples(input_samples) + self.channels
    }

    pub fn reset(&mut self) {
        self.resampler.reset();
        self.resampler.set_rate_ratio(self.nominal_ratio);
        self.correction = 0.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Simulate a sender whose clock is `ppm` faster than the receiver over `seconds`.
    #[test]
    fn compensates_1000ppm_fast_sender() {
        let ppm = 1_000.0;
        let sample_rate = 48_000u32;
        let block = 960usize; // 20 ms
        let target_fill = 1920usize; // 40 ms
        let mut comp = DriftCompensator::new(sample_rate, 1, target_fill);

        let seconds = 120;
        let ticks = seconds * 50;
        let frames_per_tick = block as f64 * (1.0 + ppm / 1e6);
        let mut sender_pos = 0.0f64;
        let mut block_buf = vec![0.0f32; block + 2];
        let mut out = vec![0.0f32; 4096];
        let mut produced: Vec<f32> = Vec::new();
        let mut consumed_total = 0usize;
        let mut max_fill = 0usize;
        let mut total_out = 0usize;

        for _ in 0..ticks {
            let end = sender_pos + frames_per_tick;
            let len = end.floor() as usize - sender_pos.floor() as usize;
            for (i, v) in block_buf[..len].iter_mut().enumerate() {
                let t = (sender_pos.floor() as usize + i) as f64 / sample_rate as f64;
                *v = (2.0 * std::f64::consts::PI * 1000.0 * t).sin() as f32 * 0.5;
            }
            sender_pos = end;
            let n = comp
                .process_into(&block_buf[..len], produced.len(), &mut out)
                .unwrap();
            produced.extend_from_slice(&out[..n]);
            total_out += n;
            let take = block.min(produced.len());
            produced.drain(..take);
            consumed_total += take;
            max_fill = max_fill.max(produced.len());
        }

        let expected = (sample_rate as f64 * seconds as f64) as usize;
        let ppm_out = (total_out as f64 - expected as f64) / expected as f64 * 1e6;
        assert!(
            (consumed_total as f64 - expected as f64).abs() < expected as f64 * 0.02,
            "consumed {consumed_total} expected {expected}"
        );
        assert!(
            max_fill < 6 * block,
            "buffer fill grew unbounded: {max_fill} frames"
        );
        assert!(
            ppm_out.abs() < 3000.0,
            "produced sample count off nominal by {ppm_out} ppm"
        );
        assert_eq!(comp.target_fill_samples(), target_fill);
    }

    #[test]
    fn zero_drift_keeps_ratio_near_nominal() {
        let mut comp = DriftCompensator::new(16_000, 1, 640);
        for _ in 0..500 {
            comp.update_fill(640);
        }
        assert!(comp.correction_ppm().abs() < 1.0);
    }

    #[test]
    fn correction_is_clamped_to_limit() {
        let mut comp = DriftCompensator::new(48_000, 1, 480).with_limits(2_000.0, 1.0);
        for _ in 0..2000 {
            comp.update_fill(100_000);
        }
        assert!(comp.correction_ppm() <= 2_000.0 + 1e-6);
        assert!(comp.correction_ppm() > 1_500.0);
    }

    #[test]
    fn rejects_misaligned_input() {
        let mut comp = DriftCompensator::new(48_000, 2, 480);
        let mut out = [0.0f32; 64];
        assert!(comp.process_into(&[0.0; 3], 480, &mut out).is_err());
    }
}
