//! CPAL speaker playback sink.

use crate::devices::{lookup, DeviceKind};
use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{FromSample, Sample, SizedSample, StreamConfig};
use micweave_core::{
    ring_buffer, AudioFormat, AudioSink, Error, Result, RingConsumer, RingProducer,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct CpalSink {
    name: String,
    device_name: String,
    format: AudioFormat,
    _stream: cpal::Stream,
    producer: RingProducer<f32>,
    /// 一段预分配的静音，用于把输出缓冲垫到 [`CushionPolicy`] 给出的深度。
    silence: Vec<f32>,
    /// 每秒设备样本数（采样率 × 声道），把毫秒深度换算成样本。
    per_second: usize,
    cushion: CushionPolicy,
    /// 上一次在 `underruns` 上看到的计数（累计值，用来算增量）。
    underruns_seen: u64,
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
/// 垫底深度的上限（毫秒）。
///
/// 45 ms 挡不住「会话线程被系统调度走」这种长停顿：实测报告里 tick 最长停顿 139 ms，
/// 一次就够让回调连读空十几次（报告里的 799 次欠载绝大部分来自这类停顿）。
/// 所以垫底改成自适应：**一观察到回调读空就加深 15 ms**，最多到 200 ms。
const CUSHION_MAX_MS: usize = 200;
/// 每观察到一次欠载加深多少毫秒。
const CUSHION_STEP_MS: usize = 15;
/// 连续干净播放多久才允许回落一档。
const CUSHION_HOLD: Duration = Duration::from_secs(5);
/// 每档回落多少毫秒。
const CUSHION_DECAY_MS: usize = 5;

/// 播放垫底深度策略：只做「深度是多少」的决策，与 cpal/设备无关，便于单测。
///
/// 规则：从 [`CUSHION_MS`] 起步；设备回调读空（欠载）就把深度加一档，最多
/// [`CUSHION_MAX_MS`]；连续 [`CUSHION_HOLD`] 没有欠载再回落一档，最低回到起点。
/// 深度只会被欠载推高，不会被抖动推高，所以延迟不会无故膨胀。
#[derive(Debug, Clone)]
struct CushionPolicy {
    depth_ms: usize,
    last_change: Option<Instant>,
}

impl CushionPolicy {
    fn new() -> Self {
        Self {
            depth_ms: CUSHION_MS,
            last_change: None,
        }
    }

    fn depth_ms(&self) -> usize {
        self.depth_ms
    }

    /// 观察到一次欠载：加深一档。返回是否真的变了。
    fn on_starvation(&mut self, now: Instant) -> bool {
        if self.depth_ms >= CUSHION_MAX_MS {
            return false;
        }
        self.depth_ms = (self.depth_ms + CUSHION_STEP_MS).min(CUSHION_MAX_MS);
        self.last_change = Some(now);
        true
    }

    /// 一段时间没有欠载：到点回落一档（不会低于起点）。返回是否真的变了。
    fn on_clean(&mut self, now: Instant) -> bool {
        if self.depth_ms <= CUSHION_MS {
            return false;
        }
        let since = self.last_change.map(|at| now.duration_since(at));
        if since.map(|d| d < CUSHION_HOLD).unwrap_or(false) {
            return false;
        }
        self.depth_ms = (self.depth_ms - CUSHION_DECAY_MS).max(CUSHION_MS);
        self.last_change = Some(now);
        true
    }
}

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
        let per_second = format.sample_rate as usize * format.channels as usize;
        let cushion = CushionPolicy::new();
        let cushion_samples = per_second * cushion.depth_ms() / 1000;
        Ok(Self {
            name,
            device_name,
            format,
            _stream: stream,
            producer,
            silence: vec![0.0; cushion_samples.max(1)],
            per_second: per_second.max(1),
            cushion,
            underruns_seen: 0,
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

    /// 把输出缓冲垫到当前垫底深度；已经更深时保持不动，不额外增加延迟。
    fn top_up_cushion(&mut self) {
        let depth = self.queued_samples();
        let cushion = self.silence.len();
        if depth < cushion {
            let _ = self.producer.push_slice(&self.silence[..cushion - depth]);
        }
    }

    /// 按设备回调有没有读空来调整垫底深度。
    ///
    /// 读空 = 「上一次写入到这一次写入之间的空档比垫底深度还长」，只有两种可能：会话线程
    /// 被系统停顿，或者设备时钟比会话时钟快。两种情况都只能靠加深缓冲吸收，所以这里
    /// 直接加深一档；长时间干净再慢慢回落，延迟不会永久膨胀。
    fn adapt_cushion(&mut self) {
        let now = Instant::now();
        let counter = self.underruns.load(Ordering::Relaxed);
        let starved = counter > self.underruns_seen;
        self.underruns_seen = counter;
        let changed = if starved {
            self.cushion.on_starvation(now)
        } else {
            self.cushion.on_clean(now)
        };
        if !changed {
            return;
        }
        let samples = self.per_second * self.cushion.depth_ms() / 1000;
        self.silence.resize(samples.max(1), 0.0);
        // 加深是「发生过了才加」，所以补到位是安全的；回落时不再补，让多出来的
        // 静音自然被放掉（宁可比目标深一点，也不要为了对齐目标而垫出延迟）。
        if starved {
            self.top_up_cushion();
        }
        tracing::debug!(
            cushion_ms = self.cushion.depth_ms(),
            starved,
            "playback cushion adjusted"
        );
    }

    /// 播放缓冲深度（毫秒，按设备真实采样率与声道数换算）。
    fn queued_ms(&self) -> f64 {
        self.queued_samples() as f64 * 1000.0 / self.per_second as f64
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
        self.adapt_cushion();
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

    fn buffered_ms(&self) -> f64 {
        self.queued_ms()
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
    fn cushion_grows_on_starvation_and_decays_when_clean() {
        let mut policy = CushionPolicy::new();
        let start = Instant::now();
        assert_eq!(policy.depth_ms(), CUSHION_MS);
        // 干净播放不会把垫底推高（延迟不会自己长）。
        assert!(!policy.on_clean(start));
        assert_eq!(policy.depth_ms(), CUSHION_MS);

        // 每次读空加一档。
        assert!(policy.on_starvation(start));
        assert_eq!(policy.depth_ms(), CUSHION_MS + CUSHION_STEP_MS);

        // 一路读空到上限就停住。
        for _ in 0..64 {
            policy.on_starvation(start);
        }
        assert_eq!(policy.depth_ms(), CUSHION_MAX_MS);

        // 干净时间不够不回落。
        assert!(!policy.on_clean(start + CUSHION_HOLD / 2));
        assert_eq!(policy.depth_ms(), CUSHION_MAX_MS);

        // 到点回落一档，且逐步回到起点。
        let later = start + CUSHION_HOLD + Duration::from_millis(1);
        assert!(policy.on_clean(later));
        assert_eq!(policy.depth_ms(), CUSHION_MAX_MS - CUSHION_DECAY_MS);
        let mut now = later;
        for _ in 0..64 {
            now += CUSHION_HOLD;
            policy.on_clean(now);
        }
        assert_eq!(policy.depth_ms(), CUSHION_MS);
    }

    #[test]
    fn open_default_output_reports_device_or_unavailable() {
        match CpalSink::open_default() {
            Ok(sink) => assert!(sink.format().channels >= 1),
            Err(e) => assert!(!e.to_string().is_empty()),
        }
    }
}
