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
//! Estimation is two-stage:
//! 1. a 1 kHz energy-envelope correlation gives a coarse delay over a ±1 s search range at
//!    negligible cost (`estimate_delay_envelope`),
//! 2. sample-accurate normalised correlation refines the coarse result inside a ±4 ms window
//!    (`estimate_delay`).

use crate::io_adapter::{ResamplingSink, ResamplingSource};
use micweave_aec::{estimate_delay, estimate_delay_envelope, DelayEstimate};
use micweave_audio::{CpalSink, CpalSource};
use micweave_core::signal::Rng;
use micweave_core::{AudioFormat, AudioSink, AudioSource, Error, Result};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

/// Calibration always runs at the session rate so the result maps directly onto `aec.delay_ms`.
pub const CALIBRATION_RATE: u32 = 48_000;
/// Block written to the sink per iteration (10 ms).
const BLOCK: usize = 480;
/// Sample-accurate refinement window around the coarse estimate.
const FINE_WINDOW_SAMPLES: usize = 192; // ±4 ms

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
    pub delay_ms: f64,
    pub delay_samples: isize,
    pub confidence: f32,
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
    /// Averaged loudspeaker→microphone round-trip delay.
    pub delay_ms: f64,
    /// Spread between the smallest and largest round (`max - min`).
    pub delay_spread_ms: f64,
    pub delay_samples: isize,
    /// Mean sample-accurate correlation peak (0..=1).
    pub confidence: f32,
    /// Envelope correlation peak (0..=1) of the first round, used for the coarse stage.
    pub coarse_confidence: f32,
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

/// Two-stage delay estimate between a recording and the played reference.
pub fn measure_delay(
    mic: &[f32],
    reference: &[f32],
    sample_rate: u32,
    max_delay_ms: f64,
) -> DelayEstimate {
    let coarse = estimate_delay_envelope(mic, reference, max_delay_ms, sample_rate);
    // Refine around the coarse peak: compare the same stretch of reference with the
    // recording shifted by the coarse delay.
    let guard = sample_rate as usize / 20; // 50 ms leading silence in the probe
    let window = (sample_rate as usize).min(reference.len().saturating_sub(guard));
    if window < FINE_WINDOW_SAMPLES * 2 {
        return coarse;
    }
    let mic_start = (guard as isize + coarse.delay_samples).max(0) as usize;
    let mic_end = (mic_start + window).min(mic.len());
    if mic_end <= mic_start {
        return coarse;
    }
    let len = (mic_end - mic_start).min(window);
    let fine = estimate_delay(
        &mic[mic_start..mic_start + len],
        &reference[guard..guard + len],
        FINE_WINDOW_SAMPLES,
        sample_rate,
    );
    let delay_samples = coarse.delay_samples + fine.delay_samples;
    DelayEstimate {
        delay_samples,
        delay_ms: delay_samples as f64 * 1000.0 / sample_rate as f64,
        confidence: if fine.confidence > 0.0 {
            fine.confidence
        } else {
            coarse.confidence
        },
    }
}

/// Play the probe through the output device, record it from the input device and estimate the
/// resulting delay. With `synthetic` the hardware is bypassed and a known delay is simulated.
///
/// The measurement is repeated `options.rounds` times (default 3) and the arithmetic mean of the
/// per-round delays is reported, because a single chirp is easily biased by a stray click or a
/// device buffer hiccup. Callers must trigger this manually **after** the session is connected.
pub fn run_calibration(opts: &CalibrationOptions) -> Result<CalibrationReport> {
    let format = AudioFormat::mono(CALIBRATION_RATE);
    let reference = chirp_probe(CALIBRATION_RATE, opts.probe);
    let rounds = opts.rounds.max(1);
    let mut measurements: Vec<CalibrationRound> = Vec::with_capacity(rounds);
    let mut coarse_confidence = 0.0f32;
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
        if round == 1 {
            coarse_confidence =
                estimate_delay_envelope(&mic, &reference, opts.max_delay_ms, CALIBRATION_RATE)
                    .confidence;
        }
        recording_samples = recording_samples.max(mic.len());
        tracing::info!(
            round,
            delay_ms = estimate.delay_ms,
            confidence = estimate.confidence,
            "calibration round finished"
        );
        measurements.push(CalibrationRound {
            round: round as u32,
            delay_ms: estimate.delay_ms,
            delay_samples: estimate.delay_samples,
            confidence: estimate.confidence,
        });
    }

    let count = measurements.len() as f64;
    let mean_delay = measurements.iter().map(|m| m.delay_ms).sum::<f64>() / count;
    let min_delay = measurements
        .iter()
        .map(|m| m.delay_ms)
        .fold(f64::INFINITY, f64::min);
    let max_delay = measurements
        .iter()
        .map(|m| m.delay_ms)
        .fold(f64::NEG_INFINITY, f64::max);
    let mean_confidence = measurements.iter().map(|m| m.confidence).sum::<f32>() / count as f32;
    let delay_samples = (mean_delay * CALIBRATION_RATE as f64 / 1000.0).round() as isize;
    let recommended = (mean_delay.max(0.0) * 10.0).round() / 10.0;
    let note = if opts.synthetic {
        format!(
            "synthetic loop with {:.1} ms simulated echo, {} round(s) averaged; no audio hardware was used",
            opts.simulated_delay_ms, rounds
        )
    } else {
        format!(
            "measured loudspeaker→microphone round trip, {rounds} round(s) averaged ({recording_samples} recording samples); set aec.delay_ms = {recommended} and re-run `micweave aec bench` to confirm convergence"
        )
    };
    Ok(CalibrationReport {
        input_device: input_name,
        output_device: output_name,
        synthetic: opts.synthetic,
        sample_rate: CALIBRATION_RATE,
        probe_secs: opts.probe.as_secs_f64(),
        rounds_taken: rounds as u32,
        rounds: measurements,
        delay_ms: mean_delay,
        delay_spread_ms: max_delay - min_delay,
        delay_samples,
        confidence: mean_confidence,
        coarse_confidence,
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
    let mut measurements: Vec<CalibrationRound> = Vec::with_capacity(rounds);
    let mut coarse_confidence = 0.0f32;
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
        if round == 1 {
            coarse_confidence =
                estimate_delay_envelope(&mic, &reference, opts.max_delay_ms, rate).confidence;
        }
        // A silent or unrelated recording correlates weakly; report that explicitly instead of
        // returning a meaningless 0 ms.
        if estimate.confidence < 0.05 || coarse_confidence < 0.02 {
            return Err(Error::Device(format!(
                "第 {round} 轮没有在对端回传的音频里检测到校准音（置信度 {:.3}/0.02）。\
                 请确认对端正在采集、外放音量足够且环境安静",
                estimate.confidence
            )));
        }
        tracing::info!(
            round,
            delay_ms = estimate.delay_ms,
            confidence = estimate.confidence,
            "remote calibration round finished"
        );
        measurements.push(CalibrationRound {
            round: round as u32,
            delay_ms: estimate.delay_ms,
            delay_samples: estimate.delay_samples,
            confidence: estimate.confidence,
        });
    }

    let count = measurements.len() as f64;
    let mean_delay = measurements.iter().map(|m| m.delay_ms).sum::<f64>() / count;
    let min_delay = measurements
        .iter()
        .map(|m| m.delay_ms)
        .fold(f64::INFINITY, f64::min);
    let max_delay = measurements
        .iter()
        .map(|m| m.delay_ms)
        .fold(f64::NEG_INFINITY, f64::max);
    let mean_confidence = measurements.iter().map(|m| m.confidence).sum::<f32>() / count as f32;
    let delay_samples = (mean_delay * rate as f64 / 1000.0).round() as isize;
    let recommended = (mean_delay.max(0.0) * 10.0).round() / 10.0;
    let note = format!(
        "本机外放 → 对端麦克风 → 网络回传 → 本机检测：{rounds} 轮平均（{recording_samples} 个采样点）；\
         该值包含对端采集与网络缓冲，建议写入 aec.delay_ms = {recommended}"
    );
    Ok(CalibrationReport {
        input_device: Some("对端麦克风（网络回传）".into()),
        output_device: output_name,
        synthetic: false,
        sample_rate: rate,
        probe_secs: opts.probe.as_secs_f64(),
        rounds_taken: rounds as u32,
        rounds: measurements,
        delay_ms: mean_delay,
        delay_spread_ms: max_delay - min_delay,
        delay_samples,
        confidence: mean_confidence,
        coarse_confidence,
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
        assert!(est.confidence > 0.6, "confidence {}", est.confidence);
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
    }

    #[test]
    fn three_rounds_are_averaged() {
        let opts = CalibrationOptions {
            synthetic: true,
            simulated_delay_ms: 80.0,
            probe: Duration::from_secs(1),
            rounds: 3,
            ..CalibrationOptions::default()
        };
        let report = run_calibration(&opts).unwrap();
        assert_eq!(report.rounds.len(), 3);
        let mean = report.rounds.iter().map(|r| r.delay_ms).sum::<f64>() / 3.0;
        assert!(
            (report.delay_ms - mean).abs() < 1e-9,
            "reported {} vs mean {}",
            report.delay_ms,
            mean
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
        }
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
    fn silent_recording_falls_back_to_coarse_estimate() {
        let reference = chirp_probe(48_000, Duration::from_millis(500));
        let mic = vec![0.0f32; reference.len()];
        let est = measure_delay(&mic, &reference, 48_000, 200.0);
        assert!(est.delay_ms.is_finite());
    }
}
