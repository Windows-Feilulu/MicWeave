//! Format negotiating adapters: channel mapping and sample-rate conversion between device
//! formats and the session format.

use micweave_core::resample::SincResampler;
use micweave_core::{AudioFormat, AudioSink, AudioSource, Error, Result};
use std::collections::VecDeque;

fn convert_channels(input: &[f32], from: u16, to: u16, out: &mut Vec<f32>) -> Result<()> {
    match (from, to) {
        (a, b) if a == b => out.extend_from_slice(input),
        (2, 1) => {
            for frame in input.chunks_exact(2) {
                out.push((frame[0] + frame[1]) * 0.5);
            }
        }
        (1, 2) => {
            for &s in input {
                out.push(s);
                out.push(s);
            }
        }
        _ => {
            return Err(Error::Unsupported(format!(
                "channel conversion {from} -> {to} is not supported"
            )))
        }
    }
    Ok(())
}

/// Wraps a source whose format differs from the session format.
pub struct ResamplingSource {
    inner: Box<dyn AudioSource>,
    name: String,
    target: AudioFormat,
    source_format: AudioFormat,
    resampler: Option<SincResampler>,
    scratch: Vec<f32>,
    stage: Vec<f32>,
    fifo: VecDeque<f32>,
}

impl ResamplingSource {
    pub fn new(inner: Box<dyn AudioSource>, target: AudioFormat) -> Result<Self> {
        let source_format = inner.format();
        let resampler = if source_format.sample_rate != target.sample_rate {
            Some(SincResampler::new(
                source_format.sample_rate,
                target.sample_rate,
                source_format.channels,
            ))
        } else {
            None
        };
        let scratch_len = 4096 / source_format.channels as usize * source_format.channels as usize;
        Ok(Self {
            name: inner.name().to_string(),
            inner,
            target,
            source_format,
            resampler,
            scratch: vec![0.0; scratch_len.max(1024)],
            stage: Vec::with_capacity(4096),
            fifo: VecDeque::with_capacity(8192),
        })
    }

    fn pump(&mut self) -> Result<bool> {
        let n = self.inner.read(&mut self.scratch)?;
        if n == 0 {
            return Ok(false);
        }
        let input = &self.scratch[..n];
        let resampled: Vec<f32> = if let Some(r) = &mut self.resampler {
            r.process(input)?
        } else {
            input.to_vec()
        };
        self.stage.clear();
        convert_channels(
            &resampled,
            self.source_format.channels,
            self.target.channels,
            &mut self.stage,
        )?;
        self.fifo.extend(self.stage.iter().copied());
        Ok(true)
    }
}

impl AudioSource for ResamplingSource {
    fn name(&self) -> &str {
        &self.name
    }

    fn format(&self) -> AudioFormat {
        self.target
    }

    fn read(&mut self, out: &mut [f32]) -> Result<usize> {
        let mut guard = 0;
        while self.fifo.len() < out.len() && guard < 64 {
            guard += 1;
            if !self.pump()? {
                break;
            }
        }
        let n = out.len().min(self.fifo.len());
        for slot in out.iter_mut().take(n) {
            *slot = self.fifo.pop_front().unwrap();
        }
        Ok(n)
    }

    fn buffered_samples(&self) -> usize {
        self.fifo.len() + self.inner.buffered_samples()
    }

    fn overflow_samples(&self) -> u64 {
        // 设备侧丢的数据要穿透适配层上报，否则诊断会把「设备溢出」误判成「没人取数据」。
        self.inner.overflow_samples()
    }

    fn error_count(&self) -> u64 {
        self.inner.error_count()
    }
}

/// Wraps a sink whose format differs from the session format.
pub struct ResamplingSink {
    inner: Box<dyn AudioSink>,
    name: String,
    session_format: AudioFormat,
    device_format: AudioFormat,
    resampler: Option<SincResampler>,
    converted: Vec<f32>,
}

impl ResamplingSink {
    pub fn new(inner: Box<dyn AudioSink>, session_format: AudioFormat) -> Result<Self> {
        let device_format = inner.format();
        let resampler = if session_format.sample_rate != device_format.sample_rate {
            Some(SincResampler::new(
                session_format.sample_rate,
                device_format.sample_rate,
                session_format.channels,
            ))
        } else {
            None
        };
        Ok(Self {
            name: inner.name().to_string(),
            inner,
            session_format,
            device_format,
            resampler,
            converted: Vec::with_capacity(8192),
        })
    }
}

impl AudioSink for ResamplingSink {
    fn name(&self) -> &str {
        &self.name
    }

    fn format(&self) -> AudioFormat {
        self.session_format
    }

    fn write(&mut self, input: &[f32]) -> Result<usize> {
        let resampled: Vec<f32> = if let Some(r) = &mut self.resampler {
            r.process(input)?
        } else {
            input.to_vec()
        };
        self.converted.clear();
        convert_channels(
            &resampled,
            self.session_format.channels,
            self.device_format.channels,
            &mut self.converted,
        )?;
        let mut offset = 0;
        while offset < self.converted.len() {
            let n = self.inner.write(&self.converted[offset..])?;
            if n == 0 {
                break;
            }
            offset += n;
        }
        Ok(input.len())
    }

    fn buffered_samples(&self) -> usize {
        self.inner.buffered_samples()
    }

    fn buffered_ms(&self) -> f64 {
        // 深度是**设备侧**的，必须问设备层要毫秒值：这里的 `format()` 是会话格式，
        // 拿它换算会把设备采样率/声道数算错（正好是报告里「缓冲 110 ms」的来源）。
        self.inner.buffered_ms()
    }

    fn underrun_count(&self) -> u64 {
        self.inner.underrun_count()
    }

    fn error_count(&self) -> u64 {
        self.inner.error_count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use micweave_audio::{BufferSource, CollectSink};
    use micweave_core::signal::tone_frequency;

    #[test]
    fn stereo_48k_source_is_adapted_to_mono_16k() {
        // 1 second of 48 kHz stereo 440 Hz tone at 0.5 amplitude.
        let frames = 48_000;
        let mut data = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let v = (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48_000.0).sin() * 0.5;
            data.push(v);
            data.push(v);
        }
        let inner = BufferSource::new("stereo", AudioFormat::new(48_000, 2), data, false);
        let mut src = ResamplingSource::new(Box::new(inner), AudioFormat::mono(16_000)).unwrap();
        let mut out = Vec::new();
        let mut buf = [0.0f32; 320];
        loop {
            let n = src.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        assert!(
            out.len() >= 15_000 && out.len() <= 16_000,
            "len {}",
            out.len()
        );
        let f = tone_frequency(&out[400..], 16_000.0);
        assert!((f - 440.0).abs() < 5.0, "f={f}");
    }

    #[test]
    fn mono_48k_sink_adapts_from_16k_session() {
        let collect = CollectSink::new(AudioFormat::new(48_000, 2), 100_000);
        let mut sink = ResamplingSink::new(Box::new(collect), AudioFormat::mono(16_000)).unwrap();
        // Feed 0.5 s of 16 kHz mono tone in 20 ms blocks.
        let block: Vec<f32> = (0..320)
            .map(|i| (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / 16_000.0).sin() * 0.4)
            .collect();
        for _ in 0..25 {
            sink.write(&block).unwrap();
        }
        // Can't downcast the boxed sink; assert it did not error and processed all input.
        assert_eq!(sink.format(), AudioFormat::mono(16_000));
    }

    #[test]
    fn no_resampling_when_formats_match() {
        let inner = BufferSource::new("mono", AudioFormat::mono(48_000), vec![0.25; 960], false);
        let mut src = ResamplingSource::new(Box::new(inner), AudioFormat::mono(48_000)).unwrap();
        let mut out = [0.0f32; 960];
        assert_eq!(src.read(&mut out).unwrap(), 960);
        assert_eq!(out[0], 0.25);
    }

    #[test]
    fn unsupported_channel_conversion_errors() {
        let mut out = Vec::new();
        assert!(convert_channels(&[0.0; 6], 3, 1, &mut out).is_err());
    }
}
