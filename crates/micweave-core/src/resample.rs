//! Streaming band-limited sample-rate converter.
//!
//! A windowed-sinc (Hann) fractional interpolator with a fixed tap budget, designed for
//! deterministic latency and allocation-free steady-state operation. The core knows its
//! exact group delay, which the latency budget in `docs/latency-budget.md` depends on.

use crate::types::AudioFormat;
use crate::{Error, Result};

const DEFAULT_HALF_TAPS: usize = 8; // 16-tap kernel

pub struct SincResampler {
    in_rate: u32,
    out_rate: u32,
    channels: usize,
    half: usize,
    ratio: f64,
    pos: f64,
    hist: Vec<f32>,
    hist_frames: usize,
}

impl SincResampler {
    pub fn new(in_rate: u32, out_rate: u32, channels: u16) -> Self {
        Self::with_quality(in_rate, out_rate, channels, DEFAULT_HALF_TAPS)
    }

    pub fn with_quality(in_rate: u32, out_rate: u32, channels: u16, half: usize) -> Self {
        assert!(in_rate > 0 && out_rate > 0 && channels > 0);
        let half = half.max(1);
        let channels = channels as usize;
        let ratio = in_rate as f64 / out_rate as f64;
        let mut s = Self {
            in_rate,
            out_rate,
            channels,
            half,
            ratio,
            pos: half as f64,
            hist: vec![0.0; half * channels],
            hist_frames: half,
        };
        s.hist.reserve(2048 * channels);
        s
    }

    /// Preallocate history so `process_into` never reallocates for blocks up to `frames`.
    pub fn reserve_frames(&mut self, frames: usize) {
        self.hist.reserve(frames * self.channels);
    }

    pub fn format_in(&self) -> AudioFormat {
        AudioFormat::new(self.in_rate, self.channels as u16)
    }

    pub fn format_out(&self) -> AudioFormat {
        AudioFormat::new(self.out_rate, self.channels as u16)
    }

    /// Group delay introduced by the filter, in seconds, at the input rate.
    pub fn delay_seconds(&self) -> f64 {
        self.half as f64 / self.in_rate as f64
    }

    pub fn delay_samples_out(&self) -> usize {
        (self.delay_seconds() * self.out_rate as f64).round() as usize * self.channels
    }

    /// Nominal input/output ratio currently applied (1.0 = no clock correction).
    pub fn rate_ratio(&self) -> f64 {
        self.ratio
    }

    /// Override the input/output sample ratio, e.g. for drift compensation (±5000 ppm).
    pub fn set_rate_ratio(&mut self, ratio: f64) {
        self.ratio = ratio.clamp(0.5, 2.0);
    }

    pub fn reset_rate_ratio(&mut self) {
        self.ratio = self.in_rate as f64 / self.out_rate as f64;
    }

    /// Clear history (used when a stream restarts).
    pub fn reset(&mut self) {
        self.hist.clear();
        self.hist.resize(self.half * self.channels, 0.0);
        self.hist_frames = self.half;
        self.pos = self.half as f64;
    }

    /// Upper bound of interleaved output samples produced for `input_samples` input samples.
    pub fn max_out_samples(&self, input_samples: usize) -> usize {
        let frames_in = input_samples / self.channels;
        let out_frames = (frames_in as f64 / self.ratio).ceil() as usize + 2;
        out_frames * self.channels
    }

    fn cutoff(&self) -> f64 {
        // ratio = in/out; when downsampling (ratio > 1) lower the cutoff to prevent aliasing.
        0.95 * (1.0 / self.ratio.max(1.0))
    }

    #[inline]
    fn kernel(x: f64, cutoff: f64, half: f64) -> f64 {
        if x.abs() > half {
            return 0.0;
        }
        let arg = std::f64::consts::PI * x;
        let sinc = if x.abs() < 1e-9 {
            cutoff
        } else {
            (cutoff * arg).sin() / arg
        };
        let window = 0.5 * (1.0 + (std::f64::consts::PI * x / half).cos());
        sinc * window
    }

    fn append(&mut self, input: &[f32]) -> Result<()> {
        if input.len() % self.channels != 0 {
            return Err(Error::InvalidFormat(format!(
                "resampler input length {} is not a multiple of {} channels",
                input.len(),
                self.channels
            )));
        }
        if input.is_empty() {
            return Ok(());
        }
        self.hist.extend_from_slice(input);
        self.hist_frames += input.len() / self.channels;
        Ok(())
    }

    fn render(&mut self, out: &mut [f32]) -> usize {
        let ch = self.channels;
        let half = self.half as isize;
        let cutoff = self.cutoff();
        let half_f = self.half as f64;
        let mut written = 0usize;
        let mut pos = self.pos;

        while (pos + half_f) < self.hist_frames as f64 {
            if written + ch > out.len() {
                break;
            }
            let base = pos.floor() as isize;
            for c in 0..ch {
                let mut acc = 0.0f64;
                let mut wsum = 0.0f64;
                for k in (-half + 1)..=half {
                    let idx = base + k;
                    let w = Self::kernel(pos - idx as f64, cutoff, half_f);
                    acc += self.hist[idx as usize * ch + c] as f64 * w;
                    wsum += w;
                }
                out[written + c] = if wsum.abs() > 1e-12 {
                    (acc / wsum) as f32
                } else {
                    0.0
                };
            }
            written += ch;
            pos += self.ratio;
        }
        self.pos = pos;

        let drop_frames = (pos.floor() as isize - half).max(0) as usize;
        let drop_frames = drop_frames.min(self.hist_frames);
        if drop_frames > 0 {
            self.hist.drain(..drop_frames * ch);
            self.hist_frames -= drop_frames;
            self.pos -= drop_frames as f64;
        }
        written
    }

    /// Push `input` and render as many output samples as possible into preallocated `out`.
    /// Returns the number of interleaved samples written to `out`.
    pub fn process_into(&mut self, input: &[f32], out: &mut [f32]) -> Result<usize> {
        self.append(input)?;
        Ok(self.render(out))
    }

    /// Convenience allocating wrapper for offline processing.
    pub fn process(&mut self, input: &[f32]) -> Result<Vec<f32>> {
        let mut out = vec![0.0f32; self.max_out_samples(input.len())];
        let n = self.process_into(input, &mut out)?;
        out.truncate(n);
        Ok(out)
    }
}

/// Offline one-shot resampling. Output length is `ceil(frames * out_rate / in_rate)`.
pub fn resample_offline(
    input: &[f32],
    channels: u16,
    in_rate: u32,
    out_rate: u32,
) -> Result<Vec<f32>> {
    if in_rate == out_rate {
        return Ok(input.to_vec());
    }
    let mut r = SincResampler::with_quality(in_rate, out_rate, channels, 16);
    let frames_in = input.len() / channels as usize;
    let target_frames = (frames_in as u64 * out_rate as u64 / in_rate as u64) as usize;
    let target = target_frames * channels as usize;
    let mut out = Vec::with_capacity(target + channels as usize);
    // Feed in blocks and flush with silence for the filter tail.
    out.extend_from_slice(&r.process(input)?);
    let padding = vec![0.0f32; r.channels * (r.half + 2)];
    out.extend_from_slice(&r.process(&padding)?);
    out.truncate(target);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signal::{rms, sine_blocks, tone_frequency};

    fn test_tone(freq: f64, rate: u32, seconds: f64) -> Vec<f32> {
        let n = (rate as f64 * seconds) as usize;
        (0..n)
            .map(|i| {
                (2.0 * std::f64::consts::PI * freq * i as f64 / rate as f64).sin() as f32 * 0.5
            })
            .collect()
    }

    #[test]
    fn downsample_48k_to_16k_preserves_tone() {
        let input = test_tone(440.0, 48_000, 1.0);
        let out = resample_offline(&input, 1, 48_000, 16_000).unwrap();
        assert!((out.len() as i64 - 16_000).abs() <= 2, "len={}", out.len());
        let f = tone_frequency(&out[400..], 16_000.0);
        assert!((f - 440.0).abs() < 4.0, "freq={f}");
        assert!(
            (rms(&out[400..]) - 0.3535).abs() < 0.02,
            "rms={}",
            rms(&out[400..])
        );
    }

    #[test]
    fn upsample_16k_to_48k_preserves_tone() {
        let input = test_tone(1000.0, 16_000, 0.5);
        let out = resample_offline(&input, 1, 16_000, 48_000).unwrap();
        assert!((out.len() as i64 - 24_000).abs() <= 2, "len={}", out.len());
        let f = tone_frequency(&out[2000..], 48_000.0);
        assert!((f - 1000.0).abs() < 3.0, "freq={f}");
    }

    #[test]
    fn stereo_channels_stay_separate() {
        let mut input = Vec::new();
        for i in 0..4800 {
            let l = ((i as f32) * 0.05).sin();
            let r = 0.0f32;
            input.push(l);
            input.push(r);
        }
        let out = resample_offline(&input, 2, 48_000, 16_000).unwrap();
        assert_eq!(out.len() % 2, 0);
        // Right channel must remain silent.
        let right: Vec<f32> = out.iter().skip(1).step_by(2).copied().collect();
        let right_rms = rms(&right);
        assert!(right_rms < 1e-3, "right rms={right_rms}");
        let left: Vec<f32> = out.iter().step_by(2).copied().collect();
        let left_rms = rms(&left);
        assert!(left_rms > 0.3, "left rms={left_rms}");
    }

    #[test]
    fn streaming_with_small_blocks_matches_single_shot() {
        let input: Vec<f32> = sine_blocks(300.0, 48_000, 0.2);
        let one_shot = resample_offline(&input, 1, 48_000, 16_000).unwrap();
        let mut r = SincResampler::with_quality(48_000, 16_000, 1, 16);
        let mut streamed = Vec::new();
        for chunk in input.chunks(137) {
            streamed.extend_from_slice(&r.process(chunk).unwrap());
        }
        let padding = vec![0.0f32; 18];
        streamed.extend_from_slice(&r.process(&padding).unwrap());
        streamed.truncate(one_shot.len());
        assert_eq!(streamed.len(), one_shot.len());
        let max_diff = streamed
            .iter()
            .zip(one_shot.iter())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(max_diff < 1e-4, "max diff {max_diff}");
    }

    #[test]
    fn reject_bad_channel_layout() {
        let mut r = SincResampler::new(48_000, 16_000, 2);
        let mut out = [0.0f32; 64];
        assert!(r.process_into(&[0.0; 3], &mut out).is_err());
    }

    #[test]
    fn pass_through_ratio_keeps_signal() {
        let input = test_tone(500.0, 48_000, 0.1);
        let mut r = SincResampler::with_quality(48_000, 48_000, 1, 16);
        let out = r.process(&input).unwrap();
        let skip = 40;
        assert!(out.len() > input.len() - 100);
        let a = rms(&input[skip..input.len() - skip]);
        let b = rms(&out[skip..out.len() - skip]);
        assert!((a - b).abs() < 0.02, "a={a} b={b}");
    }
}
