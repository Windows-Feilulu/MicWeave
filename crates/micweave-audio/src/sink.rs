//! CPAL speaker playback sink.

use crate::devices::{lookup, DeviceKind};
use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{FromSample, Sample, SizedSample, StreamConfig};
use micweave_core::{
    ring_buffer, AudioFormat, AudioSink, Error, Result, RingConsumer, RingProducer,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

pub struct CpalSink {
    name: String,
    device_name: String,
    format: AudioFormat,
    _stream: cpal::Stream,
    producer: RingProducer<f32>,
    /// 一段预分配的静音，用于把输出缓冲垫到 [`CUSHION_MS`] 深度。
    silence: Vec<f32>,
    underruns: Arc<AtomicU64>,
    errors: Arc<AtomicU64>,
}

/// 输出缓冲的最小深度（毫秒）。
///
/// 会话按 2 ms 的节拍把 20 ms 帧写进环形缓冲，而声卡回调按自己的周期取数据：两者相位
/// 一旦错开，回调就会读到空洞（听感是断续、发闷）。留一段垫底静音吸收这种抖动，
/// 深度低于垫底值时补静音，高于时不动，因此不会累积延迟。
///
/// 20 ms 只够盖住一个帧周期：会话线程只要被拖慢一次（设备打开、状态写盘、系统调度），
/// 回调就会在两次写入之间读空，听感上就是「一秒只出一小段声音」。45 ms 能吸收
/// 两帧以上的抖动，代价是固定的 45 ms 回放延迟。
const CUSHION_MS: usize = 45;

// SAFETY: see the note on `CpalSource`: the stream handle is owned exclusively and may be
// moved to the audio pipeline thread on all supported backends.
unsafe impl Send for CpalSink {}

impl CpalSink {
    pub fn open_default() -> Result<Self> {
        crate::host::run(|| Self::open_device(None, "default-output".into()))?
    }

    pub fn open_by_name(name: &str) -> Result<Self> {
        let owned = name.to_string();
        crate::host::run(move || Self::open_device(Some(owned.clone()), owned))?
    }

    /// Build the playback stream; must run on the CPAL host thread.
    fn open_device(query: Option<String>, name: String) -> Result<Self> {
        let device = lookup(DeviceKind::Output, query.as_deref())?;
        let device_name = device.name().unwrap_or_else(|_| name.clone());
        let default_cfg = device
            .default_output_config()
            .map_err(|e| Error::Device(format!("default output config: {e}")))?;
        let format = AudioFormat::new(default_cfg.sample_rate().0, default_cfg.channels());
        let stream_config: StreamConfig = default_cfg.config();
        let sample_format = default_cfg.sample_format();
        let capacity = format.sample_rate as usize * format.channels as usize * 2;
        let (producer, consumer) = ring_buffer::<f32>(capacity);
        let errors = Arc::new(AtomicU64::new(0));
        let underruns = Arc::new(AtomicU64::new(0));
        let stream = build_output_stream(
            &device,
            &stream_config,
            sample_format,
            consumer,
            errors.clone(),
            underruns.clone(),
        )?;
        stream
            .play()
            .map_err(|e| Error::Device(format!("start output stream: {e}")))?;
        let cushion = format.sample_rate as usize * format.channels as usize * CUSHION_MS / 1000;
        Ok(Self {
            name,
            device_name,
            format,
            _stream: stream,
            producer,
            silence: vec![0.0; cushion.max(1)],
            underruns,
            errors,
        })
    }

    /// 缓冲里已有的样本数（回调还没取走的部分）。
    fn queued_samples(&self) -> usize {
        self.producer
            .capacity()
            .saturating_sub(self.producer.available())
    }

    /// 把输出缓冲垫到 [`CUSHION_MS`] 深度；已经更深时保持不动，不额外增加延迟。
    fn top_up_cushion(&mut self) {
        let depth = self.queued_samples();
        let cushion = self.silence.len();
        if depth < cushion {
            let _ = self.producer.push_slice(&self.silence[..cushion - depth]);
        }
    }

    /// Resolved name of the underlying hardware device (for hot-plug tracking).
    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    pub fn format(&self) -> AudioFormat {
        self.format
    }

    pub fn underrun_count(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }

    pub fn error_count(&self) -> u64 {
        self.errors.load(Ordering::Relaxed)
    }
}

impl AudioSink for CpalSink {
    fn name(&self) -> &str {
        &self.name
    }

    fn format(&self) -> AudioFormat {
        self.format
    }

    fn write(&mut self, input: &[f32]) -> Result<usize> {
        self.top_up_cushion();
        let written = self.producer.push_slice(input);
        if written < input.len() {
            tracing::debug!(dropped = input.len() - written, "output ring buffer full");
        }
        Ok(written)
    }

    fn buffered_samples(&self) -> usize {
        self.queued_samples()
    }

    fn underrun_count(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }

    fn error_count(&self) -> u64 {
        self.errors.load(Ordering::Relaxed)
    }
}

fn build_output_stream(
    device: &cpal::Device,
    config: &StreamConfig,
    sample_format: cpal::SampleFormat,
    consumer: RingConsumer<f32>,
    errors: Arc<AtomicU64>,
    underruns: Arc<AtomicU64>,
) -> Result<cpal::Stream> {
    match sample_format {
        cpal::SampleFormat::F32 => build_typed::<f32>(device, config, consumer, errors, underruns),
        cpal::SampleFormat::I16 => build_typed::<i16>(device, config, consumer, errors, underruns),
        cpal::SampleFormat::U16 => build_typed::<u16>(device, config, consumer, errors, underruns),
        cpal::SampleFormat::I32 => build_typed::<i32>(device, config, consumer, errors, underruns),
        other => Err(Error::Device(format!(
            "unsupported output sample format {other:?}"
        ))),
    }
}

fn build_typed<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    mut consumer: RingConsumer<f32>,
    errors: Arc<AtomicU64>,
    underruns: Arc<AtomicU64>,
) -> Result<cpal::Stream>
where
    T: SizedSample + Sample,
    T: FromSample<f32>,
{
    let err_cb = move |err: cpal::StreamError| {
        errors.fetch_add(1, Ordering::Relaxed);
        tracing::warn!(error = %err, "CPAL output stream error");
    };
    device
        .build_output_stream(
            config,
            move |data: &mut [T], _info: &cpal::OutputCallbackInfo| {
                let mut starved = false;
                for slot in data.iter_mut() {
                    match consumer.pop() {
                        Some(v) => *slot = T::from_sample(v),
                        None => {
                            *slot = T::from_sample(0.0f32);
                            starved = true;
                        }
                    }
                }
                if starved {
                    underruns.fetch_add(1, Ordering::Relaxed);
                }
            },
            err_cb,
            None,
        )
        .map_err(|e| Error::Device(format!("build output stream: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_default_output_reports_device_or_unavailable() {
        match CpalSink::open_default() {
            Ok(sink) => assert!(sink.format().channels >= 1),
            Err(e) => assert!(!e.to_string().is_empty()),
        }
    }
}
