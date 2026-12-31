//! CPAL microphone capture source.

use crate::devices::{lookup, DeviceKind};
use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{FromSample, Sample, SizedSample, StreamConfig};
use micweave_core::{
    ring_buffer, AudioFormat, AudioSource, Error, Result, RingConsumer, RingProducer,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

pub struct CpalSource {
    name: String,
    device_name: String,
    format: AudioFormat,
    _stream: cpal::Stream,
    consumer: RingConsumer<f32>,
    errors: Arc<AtomicU64>,
    overflows: Arc<AtomicU64>,
    /// 回调里因为环形缓冲满而丢掉的样本数（不是回调次数）。
    dropped_samples: Arc<AtomicU64>,
}

// SAFETY: CPAL's `Stream` handle contains a raw pointer only as a marker; on every backend
// MicWeave targets (WASAPI, CoreAudio, ALSA) the stream object may be moved between threads
// and stopped from the owning thread. Ownership stays exclusive to `CpalSource`, which is
// moved into the audio pipeline thread before playback starts.
unsafe impl Send for CpalSource {}

impl CpalSource {
    /// Open the system default input device.
    pub fn open_default() -> Result<Self> {
        crate::host::run(|| Self::open_device(None, "default-input".into()))?
    }

    /// Open an input device by name (case-insensitive substring).
    pub fn open_by_name(name: &str) -> Result<Self> {
        let owned = name.to_string();
        crate::host::run(move || Self::open_device(Some(owned.clone()), owned))?
    }

    /// Build the capture stream; must run on the CPAL host thread.
    fn open_device(query: Option<String>, name: String) -> Result<Self> {
        let device = lookup(DeviceKind::Input, query.as_deref())?;
        let device_name = device.name().unwrap_or_else(|_| name.clone());
        let default_cfg = device
            .default_input_config()
            .map_err(|e| Error::Device(format!("default input config: {e}")))?;
        let format = AudioFormat::new(default_cfg.sample_rate().0, default_cfg.channels());
        let stream_config: StreamConfig = default_cfg.config();
        let sample_format = default_cfg.sample_format();
        // Two seconds of headroom between the audio callback and the pipeline.
        let capacity = format.sample_rate as usize * format.channels as usize * 2;
        let (producer, consumer) = ring_buffer::<f32>(capacity);
        let errors = Arc::new(AtomicU64::new(0));
        let overflows = Arc::new(AtomicU64::new(0));
        let dropped_samples = Arc::new(AtomicU64::new(0));
        let stream = build_input_stream(
            &device,
            &stream_config,
            sample_format,
            producer,
            errors.clone(),
            overflows.clone(),
            dropped_samples.clone(),
        )?;
        stream
            .play()
            .map_err(|e| Error::Device(format!("start input stream: {e}")))?;
        Ok(Self {
            name,
            device_name,
            format,
            _stream: stream,
            consumer,
            errors,
            overflows,
            dropped_samples,
        })
    }

    /// Resolved name of the underlying hardware device (for hot-plug tracking).
    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    pub fn format(&self) -> AudioFormat {
        self.format
    }

    /// Number of callback errors reported by CPAL.
    pub fn error_count(&self) -> u64 {
        self.errors.load(Ordering::Relaxed)
    }

    /// Number of samples dropped because the pipeline did not drain the ring fast enough.
    pub fn overflow_count(&self) -> u64 {
        self.overflows.load(Ordering::Relaxed)
    }

    /// 回调丢掉的样本数（环形缓冲满）。用于区分「设备没给数据」和「没人取数据」。
    pub fn dropped_samples(&self) -> u64 {
        self.dropped_samples.load(Ordering::Relaxed)
    }
}

impl AudioSource for CpalSource {
    fn name(&self) -> &str {
        &self.name
    }

    fn format(&self) -> AudioFormat {
        self.format
    }

    fn read(&mut self, out: &mut [f32]) -> Result<usize> {
        Ok(self.consumer.pop_slice(out))
    }

    fn buffered_samples(&self) -> usize {
        self.consumer.available()
    }

    fn overflow_samples(&self) -> u64 {
        self.dropped_samples.load(Ordering::Relaxed)
    }

    fn error_count(&self) -> u64 {
        self.errors.load(Ordering::Relaxed)
    }
}

fn build_input_stream(
    device: &cpal::Device,
    config: &StreamConfig,
    sample_format: cpal::SampleFormat,
    producer: RingProducer<f32>,
    errors: Arc<AtomicU64>,
    overflows: Arc<AtomicU64>,
    dropped_samples: Arc<AtomicU64>,
) -> Result<cpal::Stream> {
    match sample_format {
        cpal::SampleFormat::F32 => {
            build_typed::<f32>(device, config, producer, errors, overflows, dropped_samples)
        }
        cpal::SampleFormat::I16 => {
            build_typed::<i16>(device, config, producer, errors, overflows, dropped_samples)
        }
        cpal::SampleFormat::U16 => {
            build_typed::<u16>(device, config, producer, errors, overflows, dropped_samples)
        }
        cpal::SampleFormat::I32 => {
            build_typed::<i32>(device, config, producer, errors, overflows, dropped_samples)
        }
        other => Err(Error::Device(format!(
            "unsupported input sample format {other:?}"
        ))),
    }
}

fn build_typed<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    mut producer: RingProducer<f32>,
    errors: Arc<AtomicU64>,
    overflows: Arc<AtomicU64>,
    dropped_samples: Arc<AtomicU64>,
) -> Result<cpal::Stream>
where
    T: SizedSample + Sample,
    f32: FromSample<T>,
{
    let err_cb = move |err: cpal::StreamError| {
        errors.fetch_add(1, Ordering::Relaxed);
        tracing::warn!(error = %err, "CPAL input stream error");
    };
    device
        .build_input_stream(
            config,
            move |data: &[T], _info: &cpal::InputCallbackInfo| {
                let mut dropped = 0usize;
                for (idx, &sample) in data.iter().enumerate() {
                    let v: f32 = f32::from_sample(sample);
                    if !producer.push(v) {
                        dropped = data.len() - idx;
                        break;
                    }
                }
                if dropped > 0 {
                    overflows.fetch_add(1, Ordering::Relaxed);
                    dropped_samples.fetch_add(dropped as u64, Ordering::Relaxed);
                }
            },
            err_cb,
            None,
        )
        .map_err(|e| Error::Device(format!("build input stream: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_default_input_reports_device_or_unavailable() {
        // On machines without a capture device this must fail cleanly, never panic.
        match CpalSource::open_default() {
            Ok(src) => {
                assert!(src.format().sample_rate >= 8_000);
            }
            Err(e) => {
                let msg = e.to_string();
                assert!(!msg.is_empty());
            }
        }
    }
}
