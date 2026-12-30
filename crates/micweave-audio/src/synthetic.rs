//! Synthetic endpoints for tests, CI and hardware-free loopback sessions.

use micweave_core::{AudioFormat, AudioSink, AudioSource, Result};
use std::f32::consts::PI;
use std::time::Instant;

/// Deterministic sine-tone source (interleaved, all channels share the tone).
pub struct SineSource {
    name: String,
    format: AudioFormat,
    frequency_hz: f32,
    amplitude: f32,
    phase: f64,
    total_frames: u64,
}

impl SineSource {
    pub fn new(format: AudioFormat, frequency_hz: f32, amplitude: f32) -> Self {
        Self {
            name: format!("tone-{frequency_hz:.0}hz"),
            format,
            frequency_hz,
            amplitude,
            phase: 0.0,
            total_frames: 0,
        }
    }

    pub fn frames_generated(&self) -> u64 {
        self.total_frames
    }
}

impl AudioSource for SineSource {
    fn name(&self) -> &str {
        &self.name
    }

    fn format(&self) -> AudioFormat {
        self.format
    }

    fn read(&mut self, out: &mut [f32]) -> Result<usize> {
        let ch = self.format.channels as usize;
        let frames = out.len() / ch;
        let phase_inc =
            2.0 * std::f64::consts::PI * self.frequency_hz as f64 / self.format.sample_rate as f64;
        for f in 0..frames {
            let v = ((self.phase + f as f64 * phase_inc).sin() * self.amplitude as f64) as f32;
            for c in 0..ch {
                out[f * ch + c] = v;
            }
        }
        self.phase += phase_inc * frames as f64;
        self.total_frames += frames as u64;
        Ok(frames * ch)
    }

    fn buffered_samples(&self) -> usize {
        usize::MAX / 2
    }
}

/// Paces a source against the wall clock so it never generates more audio than real time.
///
/// Synthetic sources ([`SineSource`], [`BufferSource`] in looping mode) can produce samples
/// arbitrarily fast. Feeding such a source directly into a real-time session makes the
/// pipeline accumulate frames without bound, so every synthetic endpoint used by a session
/// is wrapped in `PacedSource`.
pub struct PacedSource {
    inner: Box<dyn AudioSource>,
    name: String,
    format: AudioFormat,
    start: Instant,
    produced: u64,
}

impl PacedSource {
    pub fn new(inner: Box<dyn AudioSource>) -> Self {
        let format = inner.format();
        let name = format!("paced:{}", inner.name());
        Self {
            inner,
            name,
            format,
            start: Instant::now(),
            produced: 0,
        }
    }

    /// Samples the wall clock currently allows since the source was created.
    fn budget_samples(&self) -> u64 {
        let elapsed = self.start.elapsed().as_secs_f64();
        let frames = (elapsed * self.format.sample_rate as f64) as u64;
        frames * self.format.channels as u64
    }
}

impl AudioSource for PacedSource {
    fn name(&self) -> &str {
        &self.name
    }

    fn format(&self) -> AudioFormat {
        self.format
    }

    fn read(&mut self, out: &mut [f32]) -> Result<usize> {
        let available = self.budget_samples().saturating_sub(self.produced) as usize;
        let take = out.len().min(available);
        if take == 0 {
            return Ok(0);
        }
        let n = self.inner.read(&mut out[..take])?;
        self.produced += n as u64;
        Ok(n)
    }

    fn buffered_samples(&self) -> usize {
        self.inner.buffered_samples()
    }
}

/// Source that yields silence at the requested format.
///
/// Used as a degraded placeholder when a capture device disappears at runtime: the route keeps
/// its timing and frame accounting alive until the device is reattached.
pub struct SilenceSource {
    name: String,
    format: AudioFormat,
}

impl SilenceSource {
    pub fn new(format: AudioFormat) -> Self {
        Self {
            name: "silence".into(),
            format,
        }
    }
}

impl AudioSource for SilenceSource {
    fn name(&self) -> &str {
        &self.name
    }

    fn format(&self) -> AudioFormat {
        self.format
    }

    fn read(&mut self, out: &mut [f32]) -> Result<usize> {
        out.fill(0.0);
        Ok(out.len())
    }

    fn buffered_samples(&self) -> usize {
        usize::MAX / 2
    }
}

/// Sink that discards everything and counts samples.
pub struct NullSink {
    format: AudioFormat,
    samples_written: u64,
}

impl NullSink {
    pub fn new(format: AudioFormat) -> Self {
        Self {
            format,
            samples_written: 0,
        }
    }

    pub fn samples_written(&self) -> u64 {
        self.samples_written
    }
}

impl AudioSink for NullSink {
    fn name(&self) -> &str {
        "null"
    }

    fn format(&self) -> AudioFormat {
        self.format
    }

    fn write(&mut self, input: &[f32]) -> Result<usize> {
        self.samples_written += input.len() as u64;
        Ok(input.len())
    }
}

/// Bounded collecting sink used by integration tests.
pub struct CollectSink {
    format: AudioFormat,
    capacity: usize,
    samples: Vec<f32>,
    dropped: u64,
}

impl CollectSink {
    pub fn new(format: AudioFormat, capacity: usize) -> Self {
        Self {
            format,
            capacity,
            samples: Vec::with_capacity(capacity),
            dropped: 0,
        }
    }

    pub fn samples(&self) -> &[f32] {
        &self.samples
    }

    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    pub fn take(&mut self) -> Vec<f32> {
        std::mem::take(&mut self.samples)
    }
}

impl AudioSink for CollectSink {
    fn name(&self) -> &str {
        "collect"
    }

    fn format(&self) -> AudioFormat {
        self.format
    }

    fn write(&mut self, input: &[f32]) -> Result<usize> {
        let room = self.capacity.saturating_sub(self.samples.len());
        let take = room.min(input.len());
        self.samples.extend_from_slice(&input[..take]);
        self.dropped += (input.len() - take) as u64;
        Ok(input.len())
    }
}

/// Buffered PCM source over a preloaded sample vector, for replaying recorded/synthetic data.
pub struct BufferSource {
    name: String,
    format: AudioFormat,
    data: Vec<f32>,
    pos: usize,
    looping: bool,
}

impl BufferSource {
    pub fn new(
        name: impl Into<String>,
        format: AudioFormat,
        data: Vec<f32>,
        looping: bool,
    ) -> Self {
        Self {
            name: name.into(),
            format,
            data,
            pos: 0,
            looping,
        }
    }
}

impl AudioSource for BufferSource {
    fn name(&self) -> &str {
        &self.name
    }

    fn format(&self) -> AudioFormat {
        self.format
    }

    fn read(&mut self, out: &mut [f32]) -> Result<usize> {
        if self.data.is_empty() {
            return Ok(0);
        }
        let mut written = 0;
        while written < out.len() {
            if self.pos >= self.data.len() {
                if self.looping {
                    self.pos = 0;
                } else {
                    break;
                }
            }
            let n = (self.data.len() - self.pos).min(out.len() - written);
            out[written..written + n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            written += n;
        }
        Ok(written)
    }

    fn buffered_samples(&self) -> usize {
        self.data.len() - self.pos
    }
}

/// Generate a multi-tone test pattern with alternating amplitude (useful for latency probes).
pub fn probe_signal(frequency_hz: f32, sample_rate: u32, frames: usize) -> Vec<f32> {
    (0..frames)
        .map(|i| {
            let t = i as f32 / sample_rate as f32;
            let envelope = if (i / (sample_rate as usize / 10)) % 2 == 0 {
                0.8
            } else {
                0.2
            };
            (2.0 * PI * frequency_hz * t).sin() * envelope
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use micweave_core::signal::tone_frequency;

    #[test]
    fn sine_source_produces_expected_frequency() {
        let format = AudioFormat::mono(16_000);
        let mut src = SineSource::new(format, 440.0, 0.5);
        let mut buf = vec![0.0f32; 16_000];
        assert_eq!(src.read(&mut buf).unwrap(), 16_000);
        let f = tone_frequency(&buf, 16_000.0);
        assert!((f - 440.0).abs() < 2.0, "f={f}");
        assert_eq!(src.frames_generated(), 16_000);
    }

    #[test]
    fn stereo_sine_source_repeats_channel_data() {
        let format = AudioFormat::new(48_000, 2);
        let mut src = SineSource::new(format, 1000.0, 0.25);
        let mut buf = vec![0.0f32; 960 * 2];
        src.read(&mut buf).unwrap();
        for f in 0..960 {
            assert_eq!(buf[f * 2], buf[f * 2 + 1]);
        }
    }

    #[test]
    fn buffer_source_loops_and_ends() {
        let format = AudioFormat::mono(16_000);
        let mut src = BufferSource::new("buf", format, vec![1.0, 2.0, 3.0], false);
        let mut out = [0.0f32; 5];
        assert_eq!(src.read(&mut out).unwrap(), 3);
        assert_eq!(&out[..3], &[1.0, 2.0, 3.0]);
        assert_eq!(src.read(&mut out).unwrap(), 0);

        let mut looper = BufferSource::new("loop", format, vec![1.0, 2.0], true);
        let mut out = [0.0f32; 5];
        assert_eq!(looper.read(&mut out).unwrap(), 5);
        assert_eq!(out, [1.0, 2.0, 1.0, 2.0, 1.0]);
    }

    #[test]
    fn silence_source_fills_requested_length() {
        let mut src = SilenceSource::new(AudioFormat::mono(48_000));
        let mut buf = [1.0f32; 960];
        assert_eq!(src.read(&mut buf).unwrap(), 960);
        assert!(buf.iter().all(|s| *s == 0.0));
    }

    #[test]
    fn null_and_collect_sinks_consume() {
        let format = AudioFormat::mono(48_000);
        let mut null = NullSink::new(format);
        assert_eq!(null.write(&[0.1; 960]).unwrap(), 960);
        assert_eq!(null.samples_written(), 960);

        let mut collect = CollectSink::new(format, 4);
        collect.write(&[1.0, 2.0, 3.0, 4.0, 5.0]).unwrap();
        assert_eq!(collect.samples(), &[1.0, 2.0, 3.0, 4.0]);
        assert_eq!(collect.dropped(), 1);
        assert_eq!(collect.take().len(), 4);
    }

    #[test]
    fn paced_source_limits_output_to_realtime() {
        let format = AudioFormat::mono(16_000);
        let inner = SineSource::new(format, 440.0, 0.3);
        let mut paced = PacedSource::new(Box::new(inner));
        let mut buf = vec![0.0f32; 16_000];
        // Immediately after construction almost nothing is allowed.
        let first = paced.read(&mut buf).unwrap();
        assert!(
            first < 1_000,
            "paced source emitted {first} samples instantly"
        );
        std::thread::sleep(std::time::Duration::from_millis(120));
        let mut total = first;
        loop {
            let n = paced.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            total += n;
        }
        // ~120 ms of audio at 16 kHz, allow scheduler slop but stay far below "infinite".
        assert!(total >= 1_000, "total {total}");
        assert!(
            total <= 16_000,
            "paced source ran ahead of real time: {total}"
        );
    }

    #[test]
    fn probe_signal_alternates_amplitude() {
        let s = probe_signal(1000.0, 48_000, 9600);
        let early = s[..480].iter().map(|x| x.abs()).fold(0.0f32, f32::max);
        let late = s[4800..5280].iter().map(|x| x.abs()).fold(0.0f32, f32::max);
        assert!(early > 0.5);
        assert!(late < 0.3);
    }
}
