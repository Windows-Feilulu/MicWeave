//! [`ProcessingStage`] wrapper that runs an [`AecEngine`] inside the 48 kHz session
//! pipeline: resample 48k→16k, process 256-sample hops, resample back 16k→48k, keep the
//! output frame-aligned with the input.

use crate::align::DelayAligner;
use crate::controller::validate_aec_format;
use crate::engine::{AecDiagnostics, AecEngine};
use micweave_core::resample::SincResampler;
use micweave_core::{AudioFormat, Error, ProcessingStage, Result, AEC_HOP, AEC_SAMPLE_RATE};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const OUT_FIFO_CAPACITY: usize = 48_000; // 1 s of 48 kHz mono
/// 引擎诊断快照的采样间隔（hop 数）：16 ms/hop → 32 hop ≈ 0.5 s。
///
/// `diagnostics()` 会克隆 ERLE 曲线，不能每个 hop 都做；状态文件本来就是每秒写一次。
const DIAGNOSTICS_EVERY_HOPS: u64 = 32;
/// Upper bound of the configurable reference delay (1 s at 16 kHz).
const MAX_REFERENCE_DELAY_SAMPLES: usize = AEC_SAMPLE_RATE as usize;
/// 判定「远端参考里有声音」的幅度阈值（约 -80 dBFS）。
///
/// 参考信号全是 0 时 NLMS 什么也抵消不了（滤波器输出恒为 0），却仍要付
/// 2–19 ms/帧的算力——手机实测 `processing_ms` p50 2.42 ms、p95 12.65 ms、max 18.66 ms，
/// 而一帧只有 20 ms，直接把采集与发包节奏挤成突发。这种场景下原样透传。
const REFERENCE_SILENCE: f32 = 1e-4;

/// Live counters published by the AEC stage and read by the session status writer.
///
/// The stage runs on the pipeline thread while the status file is written from the session
/// loop, so values are exchanged through atomics (f32 stored as raw bits).
///
/// 这些计数器就是「回声消除诊断报告」的数据源：ERLE 的当前/最小/最大/均值、参考与麦克风
/// 电平、参考静音占比、是否真的在跑 AEC。只有管线线程写，读侧只做 relaxed load。
#[derive(Debug, Default)]
pub struct AecTelemetry {
    erle_db_bits: AtomicU32,
    erle_valid: AtomicU64,
    hops: AtomicU64,
    erle_min_bits: AtomicU32,
    erle_max_bits: AtomicU32,
    erle_sum_bits: AtomicU64,
    erle_samples: AtomicU64,
    mic_level_bits: AtomicU32,
    reference_level_bits: AtomicU32,
    reference_frames: AtomicU64,
    reference_silent_frames: AtomicU64,
    /// 整段能量的累加（f64 存在 u64 里）：用来算**整段平均电平**，而不是「最后一帧」。
    ///
    /// 电平差（参考 vs 麦克风）是判断「回声比本机声音弱多少」的唯一依据，取最后一帧
    /// 等于拿两个随机时刻相减：正好落在静音间隙时差 30 dB，结论就完全反了。
    reference_energy_bits: AtomicU64,
    reference_energy_frames: AtomicU64,
    mic_energy_bits: AtomicU64,
    mic_energy_frames: AtomicU64,
    /// 1 = 收到过有声音的远端参考（AEC 真的在跑），0 = 一直在透传。
    reference_seen: AtomicU64,
    /// 1 = 当前走的是真正跑 AEC 的处理路径。
    processing: AtomicU64,
    /// 引擎级的完整诊断快照（自动延迟估计、ERLE 曲线、双讲/削波指标）。
    ///
    /// 用 `try_lock` 读写：管线线程绝不能被状态读取阻塞，读侧也不在乎偶尔漏掉一版。
    diagnostics: Mutex<Option<AecDiagnostics>>,
}

/// ERLE（回声抑制量）的分布，单位 dB。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ErleStats {
    pub last_db: f32,
    pub min_db: f32,
    pub max_db: f32,
    pub mean_db: f32,
    pub samples: u64,
}

impl AecTelemetry {
    pub fn new() -> Self {
        Self::default()
    }

    fn store_db(slot: &AtomicU32, value: f32) {
        slot.store(value.to_bits(), Ordering::Relaxed);
    }

    fn load_db(slot: &AtomicU32) -> f32 {
        f32::from_bits(slot.load(Ordering::Relaxed))
    }

    /// Latest ERLE estimate in dB (`None` until the engine has produced one).
    pub fn erle_db(&self) -> Option<f32> {
        if self.erle_valid.load(Ordering::Relaxed) == 0 {
            return None;
        }
        Some(f32::from_bits(self.erle_db_bits.load(Ordering::Relaxed)))
    }

    /// ERLE 的当前/最小/最大/均值（`None` 直到引擎给出第一个有效值）。
    pub fn erle_stats(&self) -> Option<ErleStats> {
        let samples = self.erle_samples.load(Ordering::Relaxed);
        let last = self.erle_db()?;
        if samples == 0 {
            return Some(ErleStats {
                last_db: last,
                min_db: last,
                max_db: last,
                mean_db: last,
                samples: 0,
            });
        }
        Some(ErleStats {
            last_db: last,
            min_db: Self::load_db(&self.erle_min_bits),
            max_db: Self::load_db(&self.erle_max_bits),
            mean_db: (f64::from_bits(self.erle_sum_bits.load(Ordering::Relaxed)) / samples as f64)
                as f32,
            samples,
        })
    }

    pub fn hops(&self) -> u64 {
        self.hops.load(Ordering::Relaxed)
    }

    /// 最近一帧远端参考的电平（dBFS）。
    pub fn reference_level_db(&self) -> Option<f32> {
        let frames = self.reference_frames.load(Ordering::Relaxed);
        (frames > 0).then(|| Self::load_db(&self.reference_level_bits))
    }

    /// 参考信号里「全静音」帧的占比（0..=1）。持续接近 1 说明对端根本没在放音。
    pub fn reference_silent_ratio(&self) -> f64 {
        let frames = self.reference_frames.load(Ordering::Relaxed);
        if frames == 0 {
            return 0.0;
        }
        self.reference_silent_frames.load(Ordering::Relaxed) as f64 / frames as f64
    }

    /// 最近一帧麦克风信号的电平（dBFS，进 AEC 之前）。
    pub fn mic_level_db(&self) -> Option<f32> {
        (self.hops() > 0).then(|| Self::load_db(&self.mic_level_bits))
    }

    /// 整段平均的远端参考电平（dBFS）：按能量累加后再开方，不是「最后一帧」。
    pub fn reference_mean_level_db(&self) -> Option<f32> {
        Self::mean_level_db(&self.reference_energy_bits, &self.reference_energy_frames)
    }

    /// 整段平均的麦克风电平（dBFS，进 AEC 之前）。
    pub fn mic_mean_level_db(&self) -> Option<f32> {
        Self::mean_level_db(&self.mic_energy_bits, &self.mic_energy_frames)
    }

    fn mean_level_db(energy_bits: &AtomicU64, frames: &AtomicU64) -> Option<f32> {
        let count = frames.load(Ordering::Relaxed);
        if count == 0 {
            return None;
        }
        // 记的是「每帧 RMS 的平方和」，除以帧数再开方就是整段的 RMS。
        let energy = f64::from_bits(energy_bits.load(Ordering::Relaxed)) / count as f64;
        if !energy.is_finite() || energy <= 1e-20 {
            return Some(-100.0);
        }
        Some((10.0 * energy.log10()).clamp(-100.0, 0.0) as f32)
    }

    pub fn reference_seen(&self) -> bool {
        self.reference_seen.load(Ordering::Relaxed) != 0
    }

    pub fn processing(&self) -> bool {
        self.processing.load(Ordering::Relaxed) != 0
    }

    fn record_reference(&self, far_end: &[f32]) {
        self.reference_frames.fetch_add(1, Ordering::Relaxed);
        let level = dbfs(far_end);
        Self::store_db(&self.reference_level_bits, level);
        Self::accumulate_power(
            &self.reference_energy_bits,
            &self.reference_energy_frames,
            mean_power(far_end),
        );
        if level <= dbfs_threshold(REFERENCE_SILENCE) {
            self.reference_silent_frames.fetch_add(1, Ordering::Relaxed);
        } else {
            self.reference_seen.store(1, Ordering::Relaxed);
        }
    }

    fn record_mic(&self, mic: &[f32]) {
        Self::store_db(&self.mic_level_bits, dbfs(mic));
        Self::accumulate_power(
            &self.mic_energy_bits,
            &self.mic_energy_frames,
            mean_power(mic),
        );
    }

    /// 累加一帧的均方功率（只有管线线程写，读侧 relaxed load，不需要锁）。
    fn accumulate_power(energy_bits: &AtomicU64, frames: &AtomicU64, power: f64) {
        let sum = f64::from_bits(energy_bits.load(Ordering::Relaxed)) + power;
        energy_bits.store(sum.to_bits(), Ordering::Relaxed);
        frames.fetch_add(1, Ordering::Relaxed);
    }

    fn set_processing(&self, processing: bool) {
        self.processing
            .store(u64::from(processing), Ordering::Relaxed);
    }

    /// 取一份引擎诊断快照（`None` = 引擎还没给出过，或该引擎不提供）。
    ///
    /// 读侧只做 `try_lock`：状态是「上一版也够用」的数据，绝不值得让界面线程去抢锁。
    pub fn diagnostics(&self) -> Option<AecDiagnostics> {
        self.diagnostics
            .try_lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    fn record_diagnostics(&self, diag: Option<AecDiagnostics>) {
        let Some(diag) = diag else {
            return;
        };
        if let Ok(mut guard) = self.diagnostics.try_lock() {
            *guard = Some(diag);
        }
    }

    fn record(&self, erle_db: Option<f32>) {
        self.hops.fetch_add(1, Ordering::Relaxed);
        if let Some(v) = erle_db.filter(|v| v.is_finite()) {
            self.erle_db_bits.store(v.to_bits(), Ordering::Relaxed);
            self.erle_valid.store(1, Ordering::Relaxed);
            // 只有管线线程会写这三个累计量，读侧不需要一致性快照。
            if self.erle_samples.load(Ordering::Relaxed) == 0 {
                Self::store_db(&self.erle_min_bits, v);
                Self::store_db(&self.erle_max_bits, v);
            } else {
                let min = Self::load_db(&self.erle_min_bits).min(v);
                let max = Self::load_db(&self.erle_max_bits).max(v);
                Self::store_db(&self.erle_min_bits, min);
                Self::store_db(&self.erle_max_bits, max);
            }
            let sum = f64::from_bits(self.erle_sum_bits.load(Ordering::Relaxed)) + v as f64;
            self.erle_sum_bits.store(sum.to_bits(), Ordering::Relaxed);
            self.erle_samples.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// 一段样本的 RMS 电平（dBFS，-100 表示静音）。
fn dbfs(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return -100.0;
    }
    let sum = samples
        .iter()
        .map(|s| (*s as f64) * (*s as f64))
        .sum::<f64>();
    let rms = (sum / samples.len() as f64).sqrt() as f32;
    if rms <= 1e-10 {
        -100.0
    } else {
        (20.0 * rms.log10()).clamp(-100.0, 0.0)
    }
}

/// 一段样本的平均功率（均方）。
///
/// 电平要说「整段平均」时必须先平均功率再开方（`10·log10(mean(x²))`），
/// 直接平均 dB 值会被静音帧的 -100 dB 拖死。
fn mean_power(samples: &[f32]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    samples
        .iter()
        .map(|s| (*s as f64) * (*s as f64))
        .sum::<f64>()
        / samples.len() as f64
}

/// 幅度阈值换算成 dBFS（用于判断参考帧是否算「静音」）。
fn dbfs_threshold(amplitude: f32) -> f32 {
    if amplitude <= 0.0 {
        return -100.0;
    }
    20.0 * amplitude.log10()
}

pub struct AecStage {
    format: AudioFormat,
    engine: Box<dyn AecEngine>,
    down: Option<SincResampler>,
    up: Option<SincResampler>,
    down_buf: Vec<f32>,
    up_buf: Vec<f32>,
    mic16: Vec<f32>,
    ref16: Vec<f32>,
    /// Optional reference delay line (echo time alignment), fed at 16 kHz.
    aligner: Option<DelayAligner>,
    delay_ms: f64,
    telemetry: Arc<AecTelemetry>,
    out_fifo: VecDeque<f32>,
    bypassed: bool,
    /// 是否真的收到过「有声音」的远端参考（见 [`REFERENCE_SILENCE`]）。
    reference_seen: bool,
    /// 是否已经切到「真正跑 AEC」的处理路径（false = 透传）。
    processing: bool,
    /// 原始采样缓冲（诊断导出用，`None` = 不记录）。
    tap: Option<Arc<crate::tap::AecPcmTap>>,
}

impl AecStage {
    pub fn new(format: AudioFormat, engine: Box<dyn AecEngine>, bypassed: bool) -> Result<Self> {
        Self::with_options(format, engine, bypassed, 0.0, Arc::new(AecTelemetry::new()))
    }

    /// Build a stage with an explicit reference delay (see `aec.delay_ms`) and a shared
    /// telemetry cell so the session can report ERLE without borrowing the pipeline.
    pub fn with_options(
        format: AudioFormat,
        engine: Box<dyn AecEngine>,
        bypassed: bool,
        delay_ms: f64,
        telemetry: Arc<AecTelemetry>,
    ) -> Result<Self> {
        validate_aec_format(&format)?;
        engine.check_rate()?;
        let (down, up) = if format.sample_rate == 48_000 {
            let mut d = SincResampler::new(48_000, AEC_SAMPLE_RATE, 1);
            let mut u = SincResampler::new(AEC_SAMPLE_RATE, 48_000, 1);
            d.reserve_frames(2048);
            u.reserve_frames(1024);
            (Some(d), Some(u))
        } else {
            (None, None)
        };
        let delay_samples = (delay_ms.max(0.0) * AEC_SAMPLE_RATE as f64 / 1000.0).round() as isize;
        let aligner = if delay_samples > 0 {
            let mut a = DelayAligner::new(MAX_REFERENCE_DELAY_SAMPLES, AEC_SAMPLE_RATE);
            a.set_delay(delay_samples);
            Some(a)
        } else {
            None
        };
        if delay_ms < 0.0 {
            tracing::warn!(
                delay_ms,
                "negative aec.delay_ms ignored (reference can only be delayed)"
            );
        }
        // 用两帧静音给输出 FIFO 打底。
        //
        // 48 kHz 下每帧 960 样本 → 16 kHz 320 样本，而 AEC 的 hop 是 256 样本：每帧只能跑
        // 1 或 2 个 hop（768 / 1536 样本），单帧产出永远凑不满 960。打底之后每帧都有富余，
        // `process` 不会再拿 0 去补帧尾——否则每 4 帧里有 3 帧的末尾 192 个样本被清零，
        // 听感就是持续的「断续」。
        let prime = format.samples_for_ms(micweave_core::FRAME_MS) * 2;
        let mut out_fifo = VecDeque::with_capacity(OUT_FIFO_CAPACITY);
        out_fifo.extend(std::iter::repeat_n(0.0, prime));
        Ok(Self {
            format,
            engine,
            down,
            up,
            down_buf: Vec::with_capacity(4096),
            up_buf: Vec::with_capacity(4096),
            mic16: Vec::with_capacity(2048),
            ref16: Vec::with_capacity(2048),
            aligner,
            delay_ms: delay_samples as f64 * 1000.0 / AEC_SAMPLE_RATE as f64,
            telemetry,
            out_fifo,
            bypassed,
            reference_seen: false,
            processing: false,
            tap: None,
        })
    }

    /// 打开原始采样记录（参考 + 近端，**原始采样率**）。诊断导出时据此写 WAV。
    pub fn set_pcm_tap(&mut self, tap: Arc<crate::tap::AecPcmTap>) {
        self.tap = Some(tap);
    }

    pub fn engine(&self) -> &dyn AecEngine {
        self.engine.as_ref()
    }

    pub fn format(&self) -> AudioFormat {
        self.format
    }

    /// Backend actually running inside the stage (`pfda-cpu`, `localvqe-cpu`, `nlms-cpu`).
    pub fn backend_name(&self) -> &'static str {
        self.engine.backend().as_str()
    }

    /// Configured reference delay (quantised to the 16 kHz AEC rate), in milliseconds.
    pub fn reference_delay_ms(&self) -> f64 {
        self.delay_ms
    }

    /// 运行时改远端参考延迟（每个客户端一行独立的值，切换时调用）。
    ///
    /// 延迟一变，对齐器里的历史就不再匹配，所以顺带复位整条处理链。
    pub fn set_reference_delay_ms(&mut self, ms: f64) -> Result<()> {
        let ms = ms.clamp(0.0, 1_000.0);
        if (ms - self.delay_ms).abs() < 0.01 {
            return Ok(());
        }
        self.delay_ms = ms;
        let samples = (ms * AEC_SAMPLE_RATE as f64 / 1000.0).round() as isize;
        if samples > 0 {
            match &mut self.aligner {
                Some(aligner) => aligner.set_delay(samples),
                None => {
                    let mut aligner =
                        DelayAligner::new(MAX_REFERENCE_DELAY_SAMPLES, AEC_SAMPLE_RATE);
                    aligner.set_delay(samples);
                    self.aligner = Some(aligner);
                }
            }
        } else {
            self.aligner = None;
        }
        self.reset();
        Ok(())
    }

    pub fn telemetry(&self) -> Arc<AecTelemetry> {
        self.telemetry.clone()
    }

    /// Latest ERLE estimate reported by the engine.
    pub fn erle_db(&self) -> Option<f32> {
        self.telemetry.erle_db()
    }

    fn push_reference(aligner: &mut Option<DelayAligner>, ref16: &mut Vec<f32>, block: &[f32]) {
        match aligner {
            Some(aligner) => {
                let aligned = aligner.align(block);
                ref16.extend_from_slice(&aligned);
            }
            None => ref16.extend_from_slice(block),
        }
    }

    /// Algorithmic latency of the stage (resamplers + one AEC hop), in milliseconds.
    pub fn algorithmic_latency_ms(&self) -> f64 {
        let resample_delay = match (&self.down, &self.up) {
            (Some(d), Some(u)) => (d.delay_seconds() + u.delay_seconds()) * 1000.0,
            _ => 0.0,
        };
        resample_delay + (AEC_HOP as f64 * 1000.0 / AEC_SAMPLE_RATE as f64)
    }

    /// Feed the far-end reference (speaker playback) at the session rate. Call once per
    /// processed block, before or after [`Self::process`] of the same block.
    pub fn feed_reference(&mut self, far_end: &[f32]) -> Result<()> {
        if self.bypassed || far_end.is_empty() {
            return Ok(());
        }
        if far_end.len() % self.format.channels as usize != 0 {
            return Err(Error::InvalidFormat(
                "far-end reference is not frame aligned".into(),
            ));
        }
        if !self.reference_seen && far_end.iter().any(|v| v.abs() > REFERENCE_SILENCE) {
            self.reference_seen = true;
        }
        // 参考信号质量（电平 / 静音占比）是回声诊断的核心指标，逐帧记账。
        self.telemetry.record_reference(far_end);
        // 原始采样率记录（进重采样与对齐之前的样本），供离线分析直接比对波形与电平。
        if let Some(tap) = &self.tap {
            tap.push_reference(far_end);
        }
        if let Some(down) = &mut self.down {
            self.down_buf.clear();
            self.down_buf.resize(4096, 0.0);
            let n = down.process_into(far_end, &mut self.down_buf)?;
            Self::push_reference(&mut self.aligner, &mut self.ref16, &self.down_buf[..n]);
        } else {
            Self::push_reference(&mut self.aligner, &mut self.ref16, far_end);
        }
        // Keep the reference queue bounded if the mic path stalls.
        let max_ref = AEC_SAMPLE_RATE as usize; // 1 s
        if self.ref16.len() > max_ref {
            let excess = self.ref16.len() - max_ref;
            self.ref16.drain(..excess);
        }
        Ok(())
    }

    fn run_pending_hops(&mut self) -> Result<()> {
        let mut mic_chunk = [0.0f32; AEC_HOP];
        let mut ref_chunk = [0.0f32; AEC_HOP];
        let mut out16 = [0.0f32; AEC_HOP];
        while self.mic16.len() >= AEC_HOP {
            mic_chunk.copy_from_slice(&self.mic16[..AEC_HOP]);
            self.mic16.drain(..AEC_HOP);
            while self.ref16.len() < AEC_HOP {
                self.ref16.push(0.0);
            }
            ref_chunk.copy_from_slice(&self.ref16[..AEC_HOP]);
            self.ref16.drain(..AEC_HOP);

            self.engine
                .process_into(&mic_chunk, &ref_chunk, &mut out16)?;
            self.telemetry.record(self.engine.erle_db());
            if self.telemetry.hops() % DIAGNOSTICS_EVERY_HOPS == 0 {
                let diag = self.engine.diagnostics();
                self.telemetry.record_diagnostics(diag);
            }

            if let Some(up) = &mut self.up {
                self.up_buf.clear();
                self.up_buf.resize(up.max_out_samples(AEC_HOP), 0.0);
                let n = up.process_into(&out16, &mut self.up_buf)?;
                self.out_fifo.extend(&self.up_buf[..n]);
            } else {
                self.out_fifo.extend(out16.iter().copied());
            }
            // Safety valve: never let the FIFO grow without bound.
            while self.out_fifo.len() > OUT_FIFO_CAPACITY {
                self.out_fifo.pop_front();
            }
        }
        Ok(())
    }
}

impl ProcessingStage for AecStage {
    fn name(&self) -> &str {
        "aec"
    }

    fn process(&mut self, buf: &mut [f32], _format: &AudioFormat) -> Result<()> {
        if self.bypassed {
            self.telemetry.set_processing(false);
            return Ok(());
        }
        // 近端原始采样（**进 AEC 之前**、原始采样率）：即使当前只是透传也照记，
        // 这样诊断导出的两条信号始终成对，离线分析不会一边为空。
        if let Some(tap) = &self.tap {
            tap.push_mic(buf);
        }
        if !self.reference_seen {
            // 没收到过远端参考（对方没说话 / 本端没在放音）时整条 AEC 无事可做：
            // 原样透传，省掉重采样与 NLMS 的 2–19 ms/帧 算力。
            self.telemetry.set_processing(false);
            return Ok(());
        }
        self.telemetry.record_mic(buf);
        self.telemetry.set_processing(true);
        let n_out = buf.len();
        if !self.processing {
            // 从「透传」切回「处理」的第一帧：用当前帧给输出 FIFO 打底，
            // 否则会先把 FIFO 里预置的两帧静音吐出去（听感是一次 40 ms 的断点）。
            self.processing = true;
            self.out_fifo.clear();
            self.out_fifo.extend(buf.iter().copied());
            self.out_fifo.extend(buf.iter().copied());
        }
        if let Some(down) = &mut self.down {
            self.down_buf.clear();
            self.down_buf.resize(down.max_out_samples(buf.len()), 0.0);
            let n = down.process_into(buf, &mut self.down_buf)?;
            self.mic16.extend_from_slice(&self.down_buf[..n]);
        } else {
            self.mic16.extend_from_slice(buf);
        }
        self.run_pending_hops()?;
        for slot in buf.iter_mut() {
            *slot = self.out_fifo.pop_front().unwrap_or(0.0);
        }
        if self.out_fifo.len() > n_out * 4 + 4096 {
            // The input ran ahead of consumption (should not happen in normal flow).
            self.out_fifo.clear();
        }
        Ok(())
    }

    fn feed_reference(&mut self, far_end: &[f32]) -> Result<()> {
        AecStage::feed_reference(self, far_end)
    }

    fn reset(&mut self) {
        self.engine.reset();
        if let Some(d) = &mut self.down {
            d.reset();
        }
        if let Some(u) = &mut self.up {
            u.reset();
        }
        if let Some(a) = &mut self.aligner {
            a.reset();
        }
        self.mic16.clear();
        self.ref16.clear();
        // 复位后重新给输出 FIFO 打底，否则第一个淡入段又会出现帧尾补零的断点。
        self.out_fifo.clear();
        let prime = self.format.samples_for_ms(micweave_core::FRAME_MS) * 2;
        self.out_fifo.extend(std::iter::repeat_n(0.0, prime));
        // 下一次真正处理时用输入帧重新打底（见 `process`）。
        self.processing = false;
    }

    fn is_bypassed(&self) -> bool {
        self.bypassed
    }

    fn set_bypass(&mut self, bypassed: bool) {
        if bypassed != self.bypassed {
            self.bypassed = bypassed;
            self.engine.set_bypass(bypassed);
            self.reset();
        }
    }

    fn set_reference_delay_ms(&mut self, ms: f64) -> Result<()> {
        AecStage::set_reference_delay_ms(self, ms)
    }
}

trait EngineRateCheck {
    fn check_rate(&self) -> Result<()>;
}

impl EngineRateCheck for Box<dyn AecEngine> {
    fn check_rate(&self) -> Result<()> {
        if self.sample_rate() != AEC_SAMPLE_RATE {
            return Err(Error::Aec(format!(
                "engine {} runs at {} Hz, expected {AEC_SAMPLE_RATE} Hz",
                self.name(),
                self.sample_rate()
            )));
        }
        if self.hop_size() != AEC_HOP {
            return Err(Error::Aec(format!(
                "engine {} hop is {}, expected {AEC_HOP}",
                self.name(),
                self.hop_size()
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::create_engine;
    use crate::nlms::{NlmsAec, NlmsConfig};
    use micweave_core::signal::{erle_db, rms, Rng};
    use micweave_core::{AecConfig, AudioFormat};

    fn make_stage(rate: u32) -> AecStage {
        let engine: Box<dyn AecEngine> = Box::new(NlmsAec::new(NlmsConfig::default()).unwrap());
        AecStage::new(AudioFormat::mono(rate), engine, false).unwrap()
    }

    #[test]
    fn sixteen_k_stage_suppresses_echo_after_convergence() {
        let format = AudioFormat::mono(16_000);
        let mut stage = make_stage(16_000);
        let n = 16_000 * 5;
        let mut rng = Rng::new(2025);
        let reference = rng.white_noise(n, 0.25);
        let mut mic = vec![0.0f32; n];
        for i in 131..n {
            mic[i] = 0.6 * reference[i - 128] + 0.2 * reference[i - 131];
        }
        // Feed in 20 ms blocks.
        let mut processed = Vec::with_capacity(n);
        for (m, r) in mic.chunks(320).zip(reference.chunks(320)) {
            stage.feed_reference(r).unwrap();
            let mut block = m.to_vec();
            stage.process(&mut block, &format).unwrap();
            processed.extend_from_slice(&block);
        }
        let start = n - 16_000 * 2;
        let erle = erle_db(&mic[start..], &processed[start..]);
        assert!(erle > 12.0, "stage ERLE {erle} dB");
        assert_eq!(processed.len(), n);
        assert!(processed.iter().all(|x| x.is_finite()));
    }

    #[test]
    fn output_stays_frame_aligned_at_48k() {
        let format = AudioFormat::mono(48_000);
        let mut stage = make_stage(48_000);
        let n = 48_000;
        let mut rng = Rng::new(99);
        let reference = rng.white_noise(n, 0.2);
        // Microphone captures an independent tone plus a small amount of the reference.
        let mic: Vec<f32> = (0..n)
            .map(|i| (i as f32 * 2.0 * std::f32::consts::PI * 440.0 / 48_000.0).sin() * 0.3)
            .collect();
        let mut outputs = Vec::new();
        for (m, r) in mic.chunks(960).zip(reference.chunks(960)) {
            stage.feed_reference(r).unwrap();
            let mut block: Vec<f32> = m.to_vec();
            stage.process(&mut block, &format).unwrap();
            assert_eq!(block.len(), m.len());
            outputs.extend_from_slice(&block);
        }
        assert_eq!(outputs.len(), n);
        assert!(outputs.iter().all(|x| x.is_finite()));
        // After the warm-up latency the signal must be present (not stuck at zero).
        let tail = &outputs[outputs.len() - 9600..];
        assert!(rms(tail) > 0.01, "rms {}", rms(tail));
        let lat = stage.algorithmic_latency_ms();
        assert!((lat - 16.5).abs() < 2.0, "latency {lat} ms");
    }

    /// 48 kHz 下每帧 960 样本，而一个 hop 输出 768 样本：没有打底时帧尾会被补零，
    /// 听感就是每 20 ms 出现一个 4 ms 的静音洞。这里断言稳态下帧尾仍有信号。
    #[test]
    fn steady_state_frames_have_no_zero_tail() {
        let format = AudioFormat::mono(48_000);
        let mut stage = make_stage(48_000);
        // 这里要验证的是「AEC 处理路径」的帧对齐，所以显式进入处理路径（参考为静音）。
        stage.reference_seen = true;
        let block_in: Vec<f32> = vec![0.3; 960];
        let reference = vec![0.0f32; 960];
        // 前几帧是打底淡入，从第 12 帧开始检查稳态。
        for frame in 0..40 {
            let mut block = block_in.clone();
            stage.feed_reference(&reference).unwrap();
            stage.process(&mut block, &format).unwrap();
            if frame >= 12 {
                let tail = &block[block.len() - 192..];
                assert!(
                    tail.iter().all(|v| v.abs() > 0.05),
                    "frame {frame} tail was zero-padded: {:?}",
                    &tail[..8]
                );
            }
        }
    }

    /// 没有远端参考时（对端没说话 / 本端没放音）AEC 必须原样透传。
    ///
    /// NLMS 用全零参考什么也抵消不了，却仍要花 2–19 ms/帧：手机实测
    /// `processing_ms` p50 2.42 ms / p95 12.65 ms / max 18.66 ms，而一帧只有 20 ms，
    /// 采集与发包节奏因此被挤成突发，接收端抖动缓冲只能靠丢包维持。
    #[test]
    fn passes_mic_through_when_no_reference_is_fed() {
        let format = AudioFormat::mono(48_000);
        let mut stage = make_stage(48_000);
        let block_in: Vec<f32> = (0..960).map(|i| (i as f32 * 0.01).sin() * 0.3).collect();
        for _ in 0..8 {
            let mut block = block_in.clone();
            stage.feed_reference(&vec![0.0f32; 960]).unwrap();
            stage.process(&mut block, &format).unwrap();
            assert_eq!(block, block_in, "无参考时必须逐样本原样透传");
        }
        assert!(!stage.processing);
        assert_eq!(stage.erle_db(), None, "透传时不应报告 ERLE");
        // 有声音的参考一出现，就必须切回真正的处理路径。
        let reference: Vec<f32> = (0..960).map(|i| (i as f32 * 0.02).sin() * 0.25).collect();
        for _ in 0..40 {
            let mut block = block_in.clone();
            stage.feed_reference(&reference).unwrap();
            stage.process(&mut block, &format).unwrap();
            assert!(block.iter().all(|x| x.is_finite()));
        }
        assert!(stage.processing, "有参考时必须切回 AEC 处理路径");
        assert!(stage.telemetry().hops() > 0);
    }

    #[test]
    fn bypass_passes_audio_unmodified() {
        let format = AudioFormat::mono(48_000);
        let mut stage = make_stage(48_000);
        stage.set_bypass(true);
        assert!(stage.is_bypassed());
        let mut block: Vec<f32> = (0..960).map(|i| (i as f32 * 0.01).sin()).collect();
        let original = block.clone();
        stage.process(&mut block, &format).unwrap();
        assert_eq!(block, original);
        // Re-enable clears state without panicking.
        stage.set_bypass(false);
        stage.feed_reference(&original).unwrap();
        stage.process(&mut block, &format).unwrap();
        assert!(block.iter().all(|x| x.is_finite()));
    }

    #[test]
    fn rejects_unsupported_format() {
        let engine: Box<dyn AecEngine> = Box::new(NlmsAec::new(NlmsConfig::default()).unwrap());
        assert!(AecStage::new(AudioFormat::new(48_000, 2), engine, false).is_err());
    }

    #[test]
    fn factory_engine_runs_in_stage() {
        let format = AudioFormat::mono(16_000);
        let engine = create_engine(&AecConfig::default()).unwrap();
        let mut stage = AecStage::new(format, engine, false).unwrap();
        let mut block = vec![0.1f32; 320];
        stage.feed_reference(&vec![0.05f32; 320]).unwrap();
        stage.process(&mut block, &format).unwrap();
        assert!(block.iter().all(|x| x.is_finite()));
    }

    /// Run the stage over a synthetic echo path with `echo_delay` samples of loudspeaker
    /// round trip and return the steady-state ERLE.
    fn erle_for_path(echo_delay: usize, configured_delay_ms: f64) -> f32 {
        let format = AudioFormat::mono(16_000);
        let engine: Box<dyn AecEngine> = Box::new(NlmsAec::new(NlmsConfig::default()).unwrap());
        let mut stage = AecStage::with_options(
            format,
            engine,
            false,
            configured_delay_ms,
            Arc::new(AecTelemetry::new()),
        )
        .unwrap();
        let n = 16_000 * 8;
        let mut rng = Rng::new(6060);
        let reference = rng.white_noise(n, 0.25);
        let mut mic = vec![0.0f32; n];
        for i in echo_delay..n {
            mic[i] = 0.6 * reference[i - echo_delay];
        }
        let mut processed = Vec::with_capacity(n);
        for (m, r) in mic.chunks(320).zip(reference.chunks(320)) {
            stage.feed_reference(r).unwrap();
            let mut block = m.to_vec();
            stage.process(&mut block, &format).unwrap();
            processed.extend_from_slice(&block);
        }
        let start = n - 16_000 * 2;
        // The aligner buffers exactly the configured delay before emitting reference.
        let erle = erle_db(&mic[start..], &processed[start..]);
        assert!(stage.erle_db().is_some(), "telemetry must report ERLE");
        assert!((stage.reference_delay_ms() - configured_delay_ms).abs() < 0.1);
        assert_eq!(stage.backend_name(), "nlms-cpu");
        erle
    }

    #[test]
    fn reference_delay_alignment_cancels_echo_beyond_filter_tail() {
        // 75 ms round trip exceeds the 1024-tap (64 ms) NLMS tail, so an unaligned reference
        // cannot be cancelled; configuring the measured delay must restore suppression.
        let echo_delay = 1_200;
        let aligned = erle_for_path(echo_delay, 75.0);
        let unaligned = erle_for_path(echo_delay, 0.0);
        assert!(
            aligned > unaligned + 6.0,
            "aligned ERLE {aligned} dB vs unaligned {unaligned} dB"
        );
        assert!(aligned > 12.0, "aligned ERLE {aligned} dB");
    }

    #[test]
    fn zero_delay_keeps_reference_untouched() {
        let format = AudioFormat::mono(16_000);
        let engine: Box<dyn AecEngine> = Box::new(NlmsAec::new(NlmsConfig::default()).unwrap());
        let stage =
            AecStage::with_options(format, engine, false, 0.0, Arc::new(AecTelemetry::new()))
                .unwrap();
        assert_eq!(stage.reference_delay_ms(), 0.0);
    }
}
