//! Echo time-alignment calibration.
//!
//! The AEC only converges when the far-end reference is time-aligned with the microphone
//! signal. Real loudspeaker→microphone round trips (buffering, room distance, device
//! latency) easily exceed the adaptive filter tail, so the measured delay has to be
//! configured explicitly (`aec.delay_ms`).
//!
//! The procedure is the one described in the requirements: the measuring side plays a known
//! chirp through a chosen output device while recording from a chosen input device (which may
//! be the far end of a call, i.e. audio that travelled over the network and came back through
//! the peer's loudspeaker). The recording is correlated against the played signal to recover
//! the round-trip delay.
//!
//! 估计器是 **GCC-PHAT（白化互相关）+ 多峰候选 + 多轮投票**：
//!
//! 1. 每轮做一次 PHAT 相关，取前 [`micweave_aec::PHAT_MAX_CANDIDATES`] 个候选延迟；
//! 2. 所有轮的候选按 5 ms 粒度分桶投票（票权 = 该候选的峰值），最重的桶胜出，
//!    桶内再按峰值加权平均得到最终延迟；
//! 3. 同时报告旧算法（归一化互相关）的置信度，便于对比「改进前」的数值。
//!
//! 换算法的理由来自实测：手机外放（音量小）→ 电脑麦克风这条路径上，旧算法给出的
//! 置信度只有 0.001 / 0.02，等于没有检测到校准音；PHAT 只比较相位，对两端增益差、
//! 扬声器非线性、房间混响都不敏感。

use crate::io_adapter::{ResamplingSink, ResamplingSource};
use micweave_aec::{estimate_delay, estimate_delay_envelope, estimate_delay_phat, PhatEstimate};
use micweave_audio::{CpalSink, CpalSource};
use micweave_core::signal::Rng;
use micweave_core::{AudioFormat, AudioSink, AudioSource, Error, Result};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

/// Calibration always runs at the session rate so the result maps directly onto `aec.delay_ms`.
pub const CALIBRATION_RATE: u32 = 48_000;
/// Block written to the sink per iteration (10 ms).
const BLOCK: usize = 480;
/// Sample-accurate refinement window used by the legacy estimator comparison.
const FINE_WINDOW_SAMPLES: usize = 192; // ±4 ms
/// 多轮投票的桶宽（毫秒）：同一个回声路径的重复测量会落在同一个桶里。
const VOTE_BIN_MS: f64 = 5.0;

#[derive(Debug, Clone)]
pub struct CalibrationOptions {
    /// Capture device: name/substring, or `None` for the system default.
    pub input_device: Option<String>,
    /// Playback device: name/substring, or `None` for the system default.
    pub output_device: Option<String>,
    /// Playback duration of the chirp probe.
    pub probe: Duration,
    /// How long capture continues after playback stops (room tail).
    pub tail: Duration,
    /// Upper bound of the delay search, in milliseconds.
    pub max_delay_ms: f64,
    /// Number of independent measurements averaged into the reported delay (>= 1).
    pub rounds: usize,
    /// Run without hardware: synthesise the echo path with `simulated_delay_ms`.
    pub synthetic: bool,
    /// Echo delay used by the synthetic loop.
    pub simulated_delay_ms: f64,
}

impl Default for CalibrationOptions {
    fn default() -> Self {
        Self {
            input_device: None,
            output_device: None,
            probe: Duration::from_secs(3),
            tail: Duration::from_millis(400),
            max_delay_ms: 1_000.0,
            rounds: 3,
            synthetic: false,
            simulated_delay_ms: 150.0,
        }
    }
}

/// One measurement of a multi-round calibration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationRound {
    /// 1-based round index.
    pub round: u32,
    /// 该轮 PHAT 相关的主峰延迟。
    pub delay_ms: f64,
    pub delay_samples: isize,
    /// 主峰相对次峰的清晰度（0..=1）。
    pub confidence: f32,
    /// PHAT 主峰高度（0..=1）。小音量/混响/非线性会压低它，但不会被增益差直接稀释成 0。
    pub peak: f32,
    /// 该轮的前 3 个候选延迟（毫秒），多次反射或歧义时能一眼看出来。
    pub candidates_ms: Vec<f64>,
    /// 旧算法（归一化互相关）在同一段录音上的置信度，仅用于对比。
    pub legacy_confidence: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationReport {
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    pub synthetic: bool,
    pub sample_rate: u32,
    pub probe_secs: f64,
    /// Number of rounds actually averaged.
    pub rounds_taken: u32,
    /// Every individual measurement, so callers can show the spread.
    pub rounds: Vec<CalibrationRound>,
    /// 多轮投票后的回声路径延迟（毫秒）。
    pub delay_ms: f64,
    /// Spread between the smallest and largest round (`max - min`).
    pub delay_spread_ms: f64,
    pub delay_samples: isize,
    /// 各轮「主峰 / 次峰」清晰度的平均值（0..=1，GCC-PHAT）。
    pub confidence: f32,
    /// 各轮 PHAT 主峰高度的平均值（0..=1）。
    pub peak: f32,
    /// 多轮投票的一致性：支持胜出延迟的轮数 / 总轮数（0..=1）。
    pub vote_share: f32,
    /// 旧算法（归一化互相关）的平均置信度，用于展示改进前后的差别。
    pub legacy_confidence: f32,
    /// Value to write into `aec.delay_ms`.
    pub recommended_aec_delay_ms: f64,
    /// Human-readable explanation of what was measured and how to apply it.
    pub note: String,
}

/// Linear chirp probe with 50 ms of leading/trailing silence, 200 Hz → 7 kHz.
///
/// A sweep has a sharp autocorrelation peak, so the correlation peak maps to a unique delay
/// instead of repeating like a pure tone would.
pub fn chirp_probe(sample_rate: u32, probe: Duration) -> Vec<f32> {
    let guard = (sample_rate as usize / 20).max(1); // 50 ms
    let body = (sample_rate as f64 * probe.as_secs_f64()).round() as usize;
    let body = body.max(sample_rate as usize / 10);
    let frames = body + 2 * guard;
    let fade = (sample_rate as usize / 100).max(1); // 10 ms fade
    let f0 = 200.0f32;
    let f1 = 7_000.0f32.min(sample_rate as f32 * 0.4);
    let mut out = vec![0.0f32; frames];
    let mut phase = 0.0f32;
    for i in 0..body {
        let t = i as f32 / body as f32;
        let f = f0 * (f1 / f0).powf(t);
        phase = (phase + 2.0 * std::f32::consts::PI * f / sample_rate as f32)
            % (2.0 * std::f32::consts::PI);
        let mut amp = 0.5f32;
        if i < fade {
            amp *= i as f32 / fade as f32;
        }
        if body - i < fade {
            amp *= (body - i) as f32 / fade as f32;
        }
        out[guard + i] = phase.sin() * amp;
    }
    out
}

/// GCC-PHAT 延迟估计（当前使用的方法）。
pub fn measure_delay(
    mic: &[f32],
    reference: &[f32],
    sample_rate: u32,
    max_delay_ms: f64,
) -> PhatEstimate {
    estimate_delay_phat(mic, reference, max_delay_ms, sample_rate)
}

/// 旧算法（能量包络粗估 + 归一化互相关精修）的置信度，只用于「改进前 / 改进后」对比。
pub fn legacy_confidence(
    mic: &[f32],
    reference: &[f32],
    sample_rate: u32,
    max_delay_ms: f64,
) -> f32 {
    let coarse = estimate_delay_envelope(mic, reference, max_delay_ms, sample_rate);
    let guard = sample_rate as usize / 20; // 50 ms leading silence in the probe
    let window = (sample_rate as usize).min(reference.len().saturating_sub(guard));
    if window < FINE_WINDOW_SAMPLES * 2 {
        return coarse.confidence;
    }
    let mic_start = (guard as isize + coarse.delay_samples).max(0) as usize;
    let mic_end = (mic_start + window).min(mic.len());
    if mic_end <= mic_start {
        return coarse.confidence;
    }
    let len = (mic_end - mic_start).min(window);
    let fine = estimate_delay(
        &mic[mic_start..mic_start + len],
        &reference[guard..guard + len],
        FINE_WINDOW_SAMPLES,
        sample_rate,
    );
    if fine.confidence > 0.0 {
        fine.confidence
    } else {
        coarse.confidence
    }
}

/// 多轮候选投票的胜出结果。
struct VoteOutcome {
    /// 胜出桶内按峰值加权平均后的延迟（样本）。
    delay_samples: isize,
    /// 支持胜出桶的轮数 / 总轮数（0..=1）。
    share: f32,
}

/// 多轮候选投票：把每轮的前几个候选按 [`VOTE_BIN_MS`] 分桶，票权 = 该候选的 PHAT 峰值。
///
/// 单轮测量很容易选到某个强反射（多峰候选里第一峰不一定是对的），但**同一路回声**在
/// 重复测量里会反复落在同一个桶；被误选的那一轮每次都换位置，票数自然分散。所以
/// 「哪个桶票最重」比「哪一轮峰值最高」更可靠。
fn vote_candidates(rounds: &[&PhatEstimate], sample_rate: u32) -> VoteOutcome {
    let bin = ((VOTE_BIN_MS * sample_rate as f64 / 1000.0).round() as isize).max(1);
    // (桶, 总票权, 支持该桶的轮数)
    let mut buckets: Vec<(isize, f32, usize)> = Vec::new();
    for estimate in rounds {
        // 同一轮里同一个桶只记一次「支持」，避免一轮的多个候选给它刷票。
        let mut seen: Vec<isize> = Vec::new();
        for (lag, peak) in &estimate.candidates {
            if *peak <= 0.0 {
                continue;
            }
            let key = lag.div_euclid(bin);
            let first_time = !seen.contains(&key);
            if first_time {
                seen.push(key);
            }
            match buckets.iter_mut().find(|(k, _, _)| *k == key) {
                Some((_, weight, support)) => {
                    *weight += *peak;
                    if first_time {
                        *support += 1;
                    }
                }
                None => buckets.push((key, *peak, 1)),
            }
        }
    }
    let Some(&(winner, _, support)) = buckets
        .iter()
        .max_by(|a, b| a.1.total_cmp(&b.1).then(b.2.cmp(&a.2)))
    else {
        return VoteOutcome {
            delay_samples: 0,
            share: 0.0,
        };
    };
    // 桶内按峰值加权平均，把 5 ms 的量化误差还原成实际延迟。
    let mut weight_sum = 0.0f32;
    let mut weighted = 0.0f64;
    for estimate in rounds {
        for (lag, peak) in &estimate.candidates {
            if *peak > 0.0 && lag.div_euclid(bin) == winner {
                weight_sum += *peak;
                weighted += *lag as f64 * *peak as f64;
            }
        }
    }
    VoteOutcome {
        delay_samples: if weight_sum > 0.0 {
            (weighted / weight_sum as f64).round() as isize
        } else {
            0
        },
        share: (support as f32 / rounds.len().max(1) as f32).clamp(0.0, 1.0),
    }
}

/// 一次测量的完整汇总（多轮投票 + 各轮统计）。
struct MeasurementSummary {
    rounds: Vec<CalibrationRound>,
    delay_ms: f64,
    delay_samples: isize,
    delay_spread_ms: f64,
    confidence: f32,
    peak: f32,
    vote_share: f32,
    legacy_confidence: f32,
    recommended: f64,
}

/// 把逐轮结果汇总成最终延迟：先投票定桶，再桶内加权平均。
fn summarize(
    measured: Vec<(CalibrationRound, PhatEstimate)>,
    sample_rate: u32,
) -> MeasurementSummary {
    let count = measured.len().max(1) as f64;
    let estimates: Vec<&PhatEstimate> = measured.iter().map(|(_, est)| est).collect();
    let votes = vote_candidates(&estimates, sample_rate);
    let delay_samples = votes.delay_samples;
    let delay_ms = delay_samples as f64 * 1000.0 / sample_rate as f64;
    let min_delay = measured
        .iter()
        .map(|(r, _)| r.delay_ms)
        .fold(f64::INFINITY, f64::min);
    let max_delay = measured
        .iter()
        .map(|(r, _)| r.delay_ms)
        .fold(f64::NEG_INFINITY, f64::max);
    let confidence = measured.iter().map(|(r, _)| r.confidence).sum::<f32>() / count as f32;
    let peak = measured.iter().map(|(r, _)| r.peak).sum::<f32>() / count as f32;
    let legacy = measured
        .iter()
        .map(|(r, _)| r.legacy_confidence)
        .sum::<f32>()
        / count as f32;
    MeasurementSummary {
        rounds: measured.into_iter().map(|(round, _)| round).collect(),
        delay_ms,
        delay_samples,
        delay_spread_ms: max_delay - min_delay,
        confidence,
        peak,
        vote_share: votes.share,
        legacy_confidence: legacy,
        recommended: (delay_ms.max(0.0) * 10.0).round() / 10.0,
    }
}

/// 单轮的候选延迟（毫秒，最多前 3 个），写进报告便于看出多次反射。
fn candidates_ms(estimate: &PhatEstimate, sample_rate: u32) -> Vec<f64> {
    estimate
        .candidates
        .iter()
        .take(3)
        .map(|(lag, _)| *lag as f64 * 1000.0 / sample_rate as f64)
        .collect()
}

/// Play the probe through the output device, record it from the input device and estimate the
/// resulting delay. With `synthetic` the hardware is bypassed and a known delay is simulated.
///
/// The measurement is repeated `options.rounds` times (default 3) and the rounds are combined by
/// candidate voting (5 ms buckets, weight = PHAT peak) instead of a plain average, because a single
/// chirp is easily biased by a stray click, a loudspeaker reflection or a device buffer hiccup.
/// Callers must trigger this manually **after** the session is connected.
pub fn run_calibration(opts: &CalibrationOptions) -> Result<CalibrationReport> {
    let format = AudioFormat::mono(CALIBRATION_RATE);
    let reference = chirp_probe(CALIBRATION_RATE, opts.probe);
    let rounds = opts.rounds.max(1);
    let mut measurements: Vec<(CalibrationRound, PhatEstimate)> = Vec::with_capacity(rounds);
    let mut recording_samples = 0usize;
    let mut input_name: Option<String> = None;
    let mut output_name: Option<String> = None;

    for round in 1..=rounds {
        let (mic, in_name, out_name) = capture_round(opts, &reference, format, round)?;
        if mic.len() < CALIBRATION_RATE as usize / 10 {
            return Err(Error::Device(format!(
                "calibration round {round} captured less than 100 ms of audio; check the input device"
            )));
        }
        if input_name.is_none() {
            input_name = in_name;
            output_name = out_name;
        }
        let estimate = measure_delay(&mic, &reference, CALIBRATION_RATE, opts.max_delay_ms);
        let legacy = legacy_confidence(&mic, &reference, CALIBRATION_RATE, opts.max_delay_ms);
        recording_samples = recording_samples.max(mic.len());
        tracing::info!(
            round,
            delay_ms = estimate.delay_ms,
            confidence = estimate.confidence,
            peak = estimate.peak,
            legacy_confidence = legacy,
            candidates = ?candidates_ms(&estimate, CALIBRATION_RATE),
            "calibration round finished"
        );
        measurements.push((
            CalibrationRound {
                round: round as u32,
                delay_ms: estimate.delay_ms,
                delay_samples: estimate.delay_samples,
                confidence: estimate.confidence,
                peak: estimate.peak,
                candidates_ms: candidates_ms(&estimate, CALIBRATION_RATE),
                legacy_confidence: legacy,
            },
            estimate,
        ));
    }

    let summary = summarize(measurements, CALIBRATION_RATE);
    let recommended = summary.recommended;
    let note = if opts.synthetic {
        format!(
            "synthetic loop with {:.1} ms simulated echo, {} round(s) voted (GCC-PHAT); no audio hardware was used",
            opts.simulated_delay_ms, rounds
        )
    } else {
        format!(
            "measured loudspeaker→microphone round trip with GCC-PHAT, {rounds} round(s) voted ({recording_samples} recording samples, \
             vote share {:.0}%, legacy correlation confidence {:.3}); set aec.delay_ms = {recommended} and re-run `micweave aec bench` to confirm convergence",
            summary.vote_share * 100.0,
            summary.legacy_confidence
        )
    };
    Ok(CalibrationReport {
        input_device: input_name,
        output_device: output_name,
        synthetic: opts.synthetic,
        sample_rate: CALIBRATION_RATE,
        probe_secs: opts.probe.as_secs_f64(),
        rounds_taken: rounds as u32,
        rounds: summary.rounds,
        delay_ms: summary.delay_ms,
        delay_spread_ms: summary.delay_spread_ms,
        delay_samples: summary.delay_samples,
        confidence: summary.confidence,
        peak: summary.peak,
        vote_share: summary.vote_share,
        legacy_confidence: summary.legacy_confidence,
        recommended_aec_delay_ms: recommended,
        note,
    })
}

/// Records the audio a running session receives from the peer, so calibration can correlate
/// "what we played" with "what came back through the peer's microphone".
#[derive(Debug)]
pub struct InboundTap {
    rate: u32,
    enabled: bool,
    samples: Vec<f32>,
    cap: usize,
}

impl InboundTap {
    pub fn new(rate: u32) -> Self {
        Self {
            rate,
            enabled: false,
            samples: Vec::new(),
            // 30 s is more than any probe + tail, and bounds memory if nobody collects it.
            cap: rate as usize * 30,
        }
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Start a new measurement: drop everything recorded so far.
    pub fn arm(&mut self) {
        self.samples.clear();
        self.enabled = true;
    }

    /// Stop recording and hand the samples over.
    pub fn disarm(&mut self) -> Vec<f32> {
        self.enabled = false;
        std::mem::take(&mut self.samples)
    }

    /// Called by the network-in route for every processed frame while armed.
    pub fn push(&mut self, data: &[f32]) {
        if !self.enabled || self.samples.len() >= self.cap {
            return;
        }
        let take = data.len().min(self.cap - self.samples.len());
        self.samples.extend_from_slice(&data[..take]);
    }
}

/// Play the probe through the local output device and measure the delay from the audio the peer
/// sends back (peer microphone → network → our receiver).
///
/// This is the only calibration path that exercises the real call loop: local loudspeaker →
/// peer microphone → peer encoder → network → our decoder. It therefore needs a connected
/// session whose peer is capturing; without inbound audio it fails loudly instead of
/// reporting 0 ms.
pub fn run_remote_calibration(
    tap: std::sync::Arc<std::sync::Mutex<InboundTap>>,
    opts: &CalibrationOptions,
) -> Result<CalibrationReport> {
    let rate = {
        let guard = tap
            .lock()
            .map_err(|_| Error::Device("tap lock poisoned".into()))?;
        guard.rate()
    };
    let format = AudioFormat::mono(rate);
    let reference = chirp_probe(rate, opts.probe);
    let rounds = opts.rounds.max(1);
    let mut measurements: Vec<(CalibrationRound, PhatEstimate)> = Vec::with_capacity(rounds);
    let mut recording_samples = 0usize;
    let mut output_name: Option<String> = None;

    let mut sink: Box<dyn AudioSink> = match &opts.output_device {
        Some(name) => Box::new(CpalSink::open_by_name(name)?),
        None => Box::new(CpalSink::open_default()?),
    };
    if output_name.is_none() {
        output_name = Some(sink.name().to_string());
    }
    sink = Box::new(ResamplingSink::new(sink, format)?);

    for round in 1..=rounds {
        {
            let mut guard = tap
                .lock()
                .map_err(|_| Error::Device("tap lock poisoned".into()))?;
            guard.arm();
        }
        play_probe(&mut sink, &reference, rate)?;
        std::thread::sleep(opts.tail);
        let mic = {
            let mut guard = tap
                .lock()
                .map_err(|_| Error::Device("tap lock poisoned".into()))?;
            guard.disarm()
        };
        if mic.len() < rate as usize / 10 {
            return Err(Error::Device(format!(
                "第 {round} 轮没有收到对端回传的音频（只收到 {} ms）。请先在对端点击「开始采集」，\
                 确认对端麦克风在采集且网络已连通",
                mic.len() * 1000 / rate as usize
            )));
        }
        recording_samples = recording_samples.max(mic.len());
        let estimate = measure_delay(&mic, &reference, rate, opts.max_delay_ms);
        let legacy = legacy_confidence(&mic, &reference, rate, opts.max_delay_ms);
        // A silent or unrelated recording has no usable PHAT peak; report that explicitly instead
        // of returning a meaningless 0 ms.
        if estimate.peak < 0.02 {
            return Err(Error::Device(format!(
                "第 {round} 轮没有在对端回传的音频里检测到校准音（PHAT 峰值 {:.3}，需要 ≥0.02）。\
                 请确认对端正在采集、外放音量足够且环境安静",
                estimate.peak
            )));
        }
        tracing::info!(
            round,
            delay_ms = estimate.delay_ms,
            confidence = estimate.confidence,
            peak = estimate.peak,
            legacy_confidence = legacy,
            candidates = ?candidates_ms(&estimate, rate),
            "remote calibration round finished"
        );
        measurements.push((
            CalibrationRound {
                round: round as u32,
                delay_ms: estimate.delay_ms,
                delay_samples: estimate.delay_samples,
                confidence: estimate.confidence,
                peak: estimate.peak,
                candidates_ms: candidates_ms(&estimate, rate),
                legacy_confidence: legacy,
            },
            estimate,
        ));
    }

    let summary = summarize(measurements, rate);
    let recommended = summary.recommended;
    let note = format!(
        "本机外放 → 对端麦克风 → 网络回传 → 本机检测（GCC-PHAT，{rounds} 轮投票，{recording_samples} 个采样点）：\
         投票一致性 {:.0}% · 峰值 {:.2} · 清晰度 {:.2} · 旧算法置信度 {:.3}；\
         该值包含对端采集与网络缓冲，建议写入 aec.delay_ms = {recommended}",
        summary.vote_share * 100.0,
        summary.peak,
        summary.confidence,
        summary.legacy_confidence
    );
    Ok(CalibrationReport {
        input_device: Some("对端麦克风（网络回传）".into()),
        output_device: output_name,
        synthetic: false,
        sample_rate: rate,
        probe_secs: opts.probe.as_secs_f64(),
        rounds_taken: rounds as u32,
        rounds: summary.rounds,
        delay_ms: summary.delay_ms,
        delay_spread_ms: summary.delay_spread_ms,
        delay_samples: summary.delay_samples,
        confidence: summary.confidence,
        peak: summary.peak,
        vote_share: summary.vote_share,
        legacy_confidence: summary.legacy_confidence,
        recommended_aec_delay_ms: recommended,
        note,
    })
}

/// Push the probe to the sink at real-time pace (no recording side: the peer provides it).
fn play_probe(sink: &mut Box<dyn AudioSink>, reference: &[f32], rate: u32) -> Result<()> {
    let started = Instant::now();
    let mut played = 0usize;
    while played < reference.len() {
        let end = (played + BLOCK).min(reference.len());
        sink.write(&reference[played..end])?;
        played = end;
        let deadline = Duration::from_secs_f64(played as f64 / rate as f64);
        while started.elapsed() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    Ok(())
}

/// One measurement: either the synthetic echo path or a real play/record round trip.
fn capture_round(
    opts: &CalibrationOptions,
    reference: &[f32],
    format: AudioFormat,
    round: usize,
) -> Result<(Vec<f32>, Option<String>, Option<String>)> {
    if !opts.synthetic {
        return capture(opts, reference, format);
    }
    let delay =
        (opts.simulated_delay_ms.max(0.0) * CALIBRATION_RATE as f64 / 1000.0).round() as usize;
    let mut rng = Rng::new(2026 + round as u64);
    let noise = rng.white_noise(reference.len(), 0.01);
    let mut mic = vec![0.0f32; reference.len()];
    for i in delay..reference.len() {
        mic[i] = 0.35 * reference[i - delay] + noise[i];
    }
    Ok((mic, None, None))
}

/// Real-device measurement: play and record simultaneously at real-time pace.
fn capture(
    opts: &CalibrationOptions,
    reference: &[f32],
    format: AudioFormat,
) -> Result<(Vec<f32>, Option<String>, Option<String>)> {
    let mut sink: Box<dyn AudioSink> = match &opts.output_device {
        Some(name) => Box::new(CpalSink::open_by_name(name)?),
        None => Box::new(CpalSink::open_default()?),
    };
    let output_name = sink.name().to_string();
    sink = Box::new(ResamplingSink::new(sink, format)?);

    let source: Box<dyn AudioSource> = match &opts.input_device {
        Some(name) => Box::new(CpalSource::open_by_name(name)?),
        None => Box::new(CpalSource::open_default()?),
    };
    let input_name = source.name().to_string();
    let mut source = ResamplingSource::new(source, format)?;

    let mut mic: Vec<f32> = Vec::with_capacity(reference.len() + CALIBRATION_RATE as usize);
    let mut read_buf = vec![0.0f32; BLOCK];
    let started = Instant::now();
    let mut played = 0usize;
    while played < reference.len() {
        let end = (played + BLOCK).min(reference.len());
        sink.write(&reference[played..end])?;
        played = end;
        // Pace playback at real time; the sink ring buffer would overflow otherwise.
        let deadline = Duration::from_secs_f64(played as f64 / CALIBRATION_RATE as f64);
        while started.elapsed() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        drain(&mut source, &mut read_buf, &mut mic)?;
    }
    // Keep recording for the room tail so late echoes are included in the correlation.
    let tail_deadline = started.elapsed() + opts.tail;
    while started.elapsed() < tail_deadline {
        std::thread::sleep(Duration::from_millis(5));
        drain(&mut source, &mut read_buf, &mut mic)?;
    }
    Ok((mic, Some(input_name), Some(output_name)))
}

fn drain(source: &mut ResamplingSource, buf: &mut [f32], mic: &mut Vec<f32>) -> Result<()> {
    // Bound the recording so a stalled device cannot grow the buffer without limit.
    let cap = CALIBRATION_RATE as usize * 10;
    loop {
        let n = source.read(buf)?;
        if n == 0 {
            break;
        }
        if mic.len() < cap {
            let take = n.min(cap - mic.len());
            mic.extend_from_slice(&buf[..take]);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn simulated_echo(delay_ms: f64, sample_rate: u32, secs: f64) -> (Vec<f32>, Vec<f32>) {
        let reference = chirp_probe(sample_rate, Duration::from_secs_f64(secs));
        let delay = (delay_ms * sample_rate as f64 / 1000.0).round() as usize;
        let mut rng = Rng::new(4242);
        let noise = rng.white_noise(reference.len(), 0.01);
        let mut mic = vec![0.0f32; reference.len()];
        for i in delay..reference.len() {
            mic[i] = 0.4 * reference[i - delay] + noise[i];
        }
        (reference, mic)
    }

    #[test]
    fn measures_short_delay_accurately() {
        let (reference, mic) = simulated_echo(35.0, 48_000, 2.0);
        let est = measure_delay(&mic, &reference, 48_000, 500.0);
        assert!((est.delay_ms - 35.0).abs() < 1.0, "{}", est.delay_ms);
        assert!(est.confidence > 0.5, "confidence {}", est.confidence);
    }

    #[test]
    fn measures_long_delay_beyond_filter_tail() {
        let (reference, mic) = simulated_echo(420.0, 48_000, 2.0);
        let est = measure_delay(&mic, &reference, 48_000, 1_000.0);
        assert!((est.delay_ms - 420.0).abs() < 2.0, "{}", est.delay_ms);
    }

    #[test]
    fn synthetic_calibration_reports_recommended_delay() {
        let opts = CalibrationOptions {
            synthetic: true,
            simulated_delay_ms: 120.0,
            probe: Duration::from_secs(1),
            ..CalibrationOptions::default()
        };
        let report = run_calibration(&opts).unwrap();
        assert!(report.synthetic);
        assert_eq!(report.sample_rate, CALIBRATION_RATE);
        assert_eq!(report.rounds_taken, 3);
        assert_eq!(report.rounds.len(), 3);
        assert!(
            (report.recommended_aec_delay_ms - 120.0).abs() < 2.0,
            "recommended {}",
            report.recommended_aec_delay_ms
        );
        assert!(report.confidence > 0.5);
        // 三轮都落在同一个桶里，投票一致性必须是满的。
        assert!(
            (report.vote_share - 1.0).abs() < 1e-6,
            "vote share {}",
            report.vote_share
        );
        // 峰值是「窗口里有多少比例是相干的」，合成回声只重叠了大部分窗口（前 120 ms 是
        // 直达声还没到、尾部又被窗口截掉），所以门槛按 0.1 设；清晰度（confidence）才是判据。
        assert!(report.peak > 0.1, "peak {}", report.peak);
    }

    #[test]
    fn three_rounds_are_combined_by_voting() {
        let opts = CalibrationOptions {
            synthetic: true,
            simulated_delay_ms: 80.0,
            probe: Duration::from_secs(1),
            rounds: 3,
            ..CalibrationOptions::default()
        };
        let report = run_calibration(&opts).unwrap();
        assert_eq!(report.rounds.len(), 3);
        assert!(
            (report.delay_ms - report.recommended_aec_delay_ms).abs() <= 0.05,
            "delay {} vs recommended {}",
            report.delay_ms,
            report.recommended_aec_delay_ms
        );
        assert!(report.delay_spread_ms >= 0.0);
        // Every round must land close to the simulated delay.
        for round in &report.rounds {
            assert!(
                (round.delay_ms - 80.0).abs() < 2.0,
                "round {} measured {}",
                round.round,
                round.delay_ms
            );
            assert!(!round.candidates_ms.is_empty());
        }
    }

    #[test]
    fn voting_ignores_a_round_that_picks_a_reflection() {
        // 三轮里有两轮选中 100 ms（直达声），一轮被 130 ms 的强反射带偏；
        // 投票必须把结果拉回 100 ms。
        let direct = PhatEstimate {
            delay_samples: 4_800,
            delay_ms: 100.0,
            confidence: 0.7,
            peak: 0.6,
            correlation: 0.9,
            candidates: vec![(4_800, 0.6), (6_240, 0.3)],
        };
        let reflection = PhatEstimate {
            delay_samples: 6_240,
            delay_ms: 130.0,
            confidence: 0.4,
            peak: 0.7,
            correlation: 0.6,
            candidates: vec![(6_240, 0.7), (4_800, 0.4)],
        };
        let outcome = vote_candidates(&[&direct, &direct, &reflection], 48_000);
        assert!(
            (outcome.delay_samples - 4_800).abs() <= 240,
            "voted {}",
            outcome.delay_samples
        );
        assert!(outcome.share > 0.9, "share {}", outcome.share);
    }

    #[test]
    fn single_round_option_is_honoured() {
        let opts = CalibrationOptions {
            synthetic: true,
            simulated_delay_ms: 60.0,
            probe: Duration::from_millis(300),
            rounds: 1,
            ..CalibrationOptions::default()
        };
        let report = run_calibration(&opts).unwrap();
        assert_eq!(report.rounds_taken, 1);
        assert_eq!(report.rounds.len(), 1);
    }

    #[test]
    fn silent_recording_reports_zero_peak_instead_of_a_fake_delay() {
        let reference = chirp_probe(48_000, Duration::from_millis(500));
        let mic = vec![0.0f32; reference.len()];
        let est = measure_delay(&mic, &reference, 48_000, 200.0);
        assert!(est.delay_ms.is_finite());
        assert_eq!(est.peak, 0.0);
        assert_eq!(est.confidence, 0.0);
        assert_eq!(est.delay_samples, 0);
    }
}
