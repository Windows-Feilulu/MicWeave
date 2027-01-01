//! Microphone / far-end reference time alignment.
//!
//! The AEC only works when the reference is aligned with the microphone signal. We estimate
//! the residual delay with a normalised cross-correlation search over ±`max_delay` samples
//! (default ±20 ms at 16 kHz) and shift the reference accordingly.
//!
//! 回声测试（`micweave calibrate` / 界面上的「测试回声」）用的是另一套估计器
//! [`estimate_delay_phat`]：GCC-PHAT（广义互相关 + 相位变换白化）。原因很实际——
//! 手机外放音量小、房间混响、扬声器非线性、两端增益差很大时，归一化互相关的峰会被
//! 稀释成「几乎为零」（实测置信度 0.001 / 0.02，等于没测出来）；PHAT 只保留相位，
//! 对幅度失真免疫，再配合多峰候选 + 多轮投票，能把同一个回声路径稳定下来。

use std::collections::VecDeque;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DelayEstimate {
    /// Positive: microphone lags the reference by this many samples (echo arrives later).
    /// Negative: microphone leads the reference.
    pub delay_samples: isize,
    pub delay_ms: f64,
    /// Peak normalised correlation magnitude (0..=1).
    pub confidence: f32,
}

/// PHAT 白化时丢弃的频点门限（相对最强频点的 dB）。
///
/// 全白化会把「几乎没有信号」的频点的数值噪声放大成等幅白噪声，直接把相关峰淹掉；
/// 只保留最强频点 40 dB 以内的分量，既保留相位信息又不会让噪声频点参与投票。
pub const PHAT_WHITEN_FLOOR_DB: f64 = -40.0;
/// 候选峰之间的最小间隔（毫秒）：同一个峰的主瓣只能算一个候选。
const PHAT_CANDIDATE_SEPARATION_MS: f64 = 1.0;
/// 每次估计最多保留多少个候选延迟。
pub const PHAT_MAX_CANDIDATES: usize = 8;
/// FFT 长度的硬上限（2^20 ≈ 1M 点，48 kHz 下约 21 s），防止异常输入把内存吃光。
const PHAT_MAX_FFT: usize = 1 << 20;

/// GCC-PHAT 延迟估计结果。
#[derive(Debug, Clone, PartialEq)]
pub struct PhatEstimate {
    /// Positive: microphone lags the reference by this many samples (echo arrives later).
    pub delay_samples: isize,
    pub delay_ms: f64,
    /// 主峰相对次峰的清晰度（0..=1）。1 = 只有一个明显的峰，0 = 到处都是峰（测不出来）。
    pub confidence: f32,
    /// PHAT 相关面的主峰高度（0..=1）。理想回声路径（只有时延）≈ 1；混响/非线性/加性
    /// 噪声会把它压低，但不像归一化互相关那样被幅度差直接稀释成 0。
    pub peak: f32,
    /// 在主峰对应的 lag 上，麦克风与参考的**归一化互相关**（0..=1，负相关记为 0）。
    ///
    /// `confidence` 量的是「主峰相对次峰有多清晰」，连续强回放时次峰被抹平，主峰本身
    /// 又很低，置信度会掉到 0.5 以下——可「回声确实很强、相干度很高」这个事实没变。
    /// 这条互相关换了个问法：**在估计出来的这个 lag 上，麦克风里到底有多少是参考的
    /// 线性副本**。回声强时它接近 1（实测素材 0.96 以上），近端为主或 lag 错位时接近 0。
    ///
    /// 因此它可以当第二条采信证据，比「把 `confidence` 门限调低」安全得多：错位的 lag
    /// 上互相关几乎为 0，不会把噪声峰采信成延迟。
    pub correlation: f32,
    /// 前几个候选延迟（样本，按峰值降序），供多轮投票使用。
    pub candidates: Vec<(isize, f32)>,
}

impl PhatEstimate {
    fn empty() -> Self {
        Self {
            delay_samples: 0,
            delay_ms: 0.0,
            confidence: 0.0,
            peak: 0.0,
            correlation: 0.0,
            candidates: Vec::new(),
        }
    }
}

/// Estimate the delay of `mic` relative to `reference` (both mono, same length).
pub fn estimate_delay(
    mic: &[f32],
    reference: &[f32],
    max_delay: usize,
    sample_rate: u32,
) -> DelayEstimate {
    let n = mic.len().min(reference.len());
    let max_delay = max_delay.min(n.saturating_sub(1));
    let mut best_lag = 0isize;
    let mut best_corr = 0f32;
    if n == 0 {
        return DelayEstimate {
            delay_samples: 0,
            delay_ms: 0.0,
            confidence: 0.0,
        };
    }
    for lag in -(max_delay as isize)..=(max_delay as isize) {
        let mut dot = 0.0f64;
        let mut e_mic = 0.0f64;
        let mut e_ref = 0.0f64;
        for (i, &m_sample) in mic.iter().enumerate().take(n) {
            let j = i as isize - lag;
            if j < 0 || j >= n as isize {
                continue;
            }
            let m = m_sample as f64;
            let r = reference[j as usize] as f64;
            dot += m * r;
            e_mic += m * m;
            e_ref += r * r;
        }
        let denom = (e_mic * e_ref).sqrt();
        let norm: f64 = if denom > 1e-12 { dot / denom } else { 0.0 };
        if norm.abs() > best_corr as f64 {
            best_corr = norm.abs() as f32;
            best_lag = lag;
        }
    }
    DelayEstimate {
        delay_samples: best_lag,
        delay_ms: best_lag as f64 * 1000.0 / sample_rate as f64,
        confidence: best_corr,
    }
}

/// Coarse delay estimate from the energy envelope of both signals.
///
/// Sample-accurate correlation (`estimate_delay`) costs `O(samples · max_delay)`, which is
/// prohibitive for the hundreds of milliseconds a loudspeaker round trip can span. The
/// envelope runs at 1 kHz, so a ±1 s search stays cheap; the coarse result is afterwards
/// refined with sample-accurate correlation in a narrow window (see `micweave-engine`'s
/// calibration routine).
pub fn estimate_delay_envelope(
    mic: &[f32],
    reference: &[f32],
    max_delay_ms: f64,
    sample_rate: u32,
) -> DelayEstimate {
    let block = (sample_rate as usize / 1000).max(1);
    let env_mic = envelope(mic, block);
    let env_ref = envelope(reference, block);
    let n = env_mic.len().min(env_ref.len());
    if n == 0 {
        return DelayEstimate {
            delay_samples: 0,
            delay_ms: 0.0,
            confidence: 0.0,
        };
    }
    let max_lag = max_delay_ms.round() as isize;
    let max_lag = max_lag.clamp(0, n as isize - 1);
    // Compare the means so silent stretches do not dominate the correlation.
    let mean_mic = env_mic[..n].iter().sum::<f32>() / n as f32;
    let mean_ref = env_ref[..n].iter().sum::<f32>() / n as f32;
    let mut best_lag = 0isize;
    let mut best_corr = 0f64;
    for lag in -max_lag..=max_lag {
        let mut dot = 0.0f64;
        let mut e_m = 0.0f64;
        let mut e_r = 0.0f64;
        for (i, &mic_env) in env_mic.iter().enumerate().take(n) {
            let j = i as isize - lag;
            if j < 0 || j >= n as isize {
                continue;
            }
            let m = (mic_env - mean_mic) as f64;
            let r = (env_ref[j as usize] - mean_ref) as f64;
            dot += m * r;
            e_m += m * m;
            e_r += r * r;
        }
        let denom = (e_m * e_r).sqrt();
        let norm = if denom > 1e-12 { dot / denom } else { 0.0 };
        if norm > best_corr {
            best_corr = norm;
            best_lag = lag;
        }
    }
    let delay_samples = best_lag * block as isize;
    DelayEstimate {
        delay_samples,
        delay_ms: delay_samples as f64 * 1000.0 / sample_rate as f64,
        confidence: best_corr as f32,
    }
}

/// Mean-square envelope at 1 kHz (one value per `block` samples).
fn envelope(samples: &[f32], block: usize) -> Vec<f32> {
    samples
        .chunks(block)
        .map(|c| c.iter().map(|s| s * s).sum::<f32>() / c.len() as f32)
        .collect()
}

/// 原地 radix-2 复数 FFT（长度必须是 2 的幂）。`inverse` 时取共轭旋转因子并除以 N。
///
/// 用 `f64` 而不是 `f32`：PHAT 会把每个频点的幅度归一到 1，`f32` 在 26 万点上的旋转因子
/// 累积误差会被一起放大，直接抬高相关面的旁瓣电平、伪造出错误候选。
pub(crate) fn fft_in_place(re: &mut [f64], im: &mut [f64], inverse: bool) {
    let n = re.len();
    debug_assert_eq!(n, im.len());
    debug_assert!(n.is_power_of_two());
    if n <= 1 {
        return;
    }
    // 位反转置换
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let sign = if inverse { 1.0f64 } else { -1.0f64 };
    let mut len = 2usize;
    while len <= n {
        let angle = sign * 2.0 * std::f64::consts::PI / len as f64;
        let (step_re, step_im) = (angle.cos(), angle.sin());
        let half = len / 2;
        let mut base = 0usize;
        while base < n {
            let mut cur_re = 1.0f64;
            let mut cur_im = 0.0f64;
            for k in 0..half {
                let (ur, ui) = (re[base + k], im[base + k]);
                let (br, bi) = (re[base + k + half], im[base + k + half]);
                let vr = br * cur_re - bi * cur_im;
                let vi = br * cur_im + bi * cur_re;
                re[base + k] = ur + vr;
                im[base + k] = ui + vi;
                re[base + k + half] = ur - vr;
                im[base + k + half] = ui - vi;
                let next_re = cur_re * step_re - cur_im * step_im;
                cur_im = cur_re * step_im + cur_im * step_re;
                cur_re = next_re;
            }
            base += len;
        }
        len <<= 1;
    }
    if inverse {
        let scale = 1.0 / n as f64;
        for (r, i) in re.iter_mut().zip(im.iter_mut()) {
            *r *= scale;
            *i *= scale;
        }
    }
}

/// GCC-PHAT 延迟估计：白化互相关 + 多峰候选。
///
/// 与 [`estimate_delay`] 的区别在「用什么做相关」：这里的交叉谱先按幅度归一
/// （`X / |X|`），等于只比较两个信号的相位。回声路径上的增益差、扬声器压缩、
/// 麦克风 AGC 都不再影响峰的相对高度，而真正的时延信息全在相位里。
///
/// `max_delay_ms` 是搜索上限（正负对称），`sample_rate` 决定 FFT 长度与毫秒换算。
pub fn estimate_delay_phat(
    mic: &[f32],
    reference: &[f32],
    max_delay_ms: f64,
    sample_rate: u32,
) -> PhatEstimate {
    let usable = mic.len().min(reference.len());
    if usable < 256 || sample_rate == 0 {
        return PhatEstimate::empty();
    }
    let max_delay = ((max_delay_ms.max(0.0) * sample_rate as f64 / 1000.0).round() as isize)
        .min(usable as isize - 1);
    if max_delay <= 0 {
        return PhatEstimate::empty();
    }
    // 圆周相关长度必须同时装下「窗口」和「最大延迟」，否则负延迟会绕回正延迟一侧。
    let mut window = usable;
    let mut n = (window + max_delay as usize + 1).next_power_of_two();
    if n > PHAT_MAX_FFT {
        window = PHAT_MAX_FFT - max_delay as usize - 1;
        if window < 256 {
            return PhatEstimate::empty();
        }
        n = PHAT_MAX_FFT;
    }

    let mut mic_re = vec![0.0f64; n];
    let mut mic_im = vec![0.0f64; n];
    let mut ref_re = vec![0.0f64; n];
    let mut ref_im = vec![0.0f64; n];
    fill_window(&mut mic_re, &mic[..window]);
    fill_window(&mut ref_re, &reference[..window]);
    fft_in_place(&mut mic_re, &mut mic_im, false);
    fft_in_place(&mut ref_re, &mut ref_im, false);

    // 交叉谱 M · conj(R)，随后按幅度白化（PHAT）：只保留相位。
    let mut max_mag = 0.0f64;
    let mut spectra = Vec::with_capacity(n);
    for k in 0..n {
        let (mr, mi) = (mic_re[k], mic_im[k]);
        let (rr, ri) = (ref_re[k], -ref_im[k]);
        let cross_re = mr * rr - mi * ri;
        let cross_im = mr * ri + mi * rr;
        let mag = (cross_re * cross_re + cross_im * cross_im).sqrt();
        max_mag = max_mag.max(mag);
        spectra.push((cross_re, cross_im, mag));
    }
    if max_mag <= 1e-12 {
        return PhatEstimate::empty();
    }
    let floor = max_mag * 10f64.powf(PHAT_WHITEN_FLOOR_DB / 20.0);
    for (k, (cross_re, cross_im, mag)) in spectra.iter().enumerate() {
        // 门限以下的频点直接清零（等价于不参与投票），避免把数值噪声白化成等幅信号。
        let scale = if *mag > floor { 1.0 / mag } else { 0.0 };
        mic_re[k] = cross_re * scale;
        mic_im[k] = cross_im * scale;
    }
    drop(spectra);
    fft_in_place(&mut mic_re, &mut mic_im, true);

    // 索引 → 延迟：0..=n/2 是正延迟，n/2..n 是负延迟。
    let mut values = vec![0.0f32; (2 * max_delay + 1) as usize];
    for (idx, slot) in values.iter_mut().enumerate() {
        let lag = idx as isize - max_delay;
        let bin = if lag >= 0 { lag } else { lag + n as isize };
        *slot = mic_re[bin as usize] as f32;
    }
    let peak_index = values
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
        .map(|(i, _)| i)
        .unwrap_or(0);
    let peak_value = values[peak_index].abs();
    if peak_value <= 1e-9 {
        return PhatEstimate::empty();
    }

    // 多峰候选：主瓣外再找局部极大值，按峰值降序、按最小间隔去重。
    let radius =
        ((PHAT_CANDIDATE_SEPARATION_MS * sample_rate as f64 / 1000.0).round() as isize).max(4);
    let mut local: Vec<(isize, f32)> = Vec::new();
    for (idx, value) in values.iter().enumerate() {
        let magnitude = value.abs();
        if magnitude <= 0.0 {
            continue;
        }
        let prev = idx.checked_sub(1).map(|p| values[p].abs()).unwrap_or(0.0);
        let next = values.get(idx + 1).map(|v| v.abs()).unwrap_or(0.0);
        if magnitude >= prev && magnitude >= next {
            local.push((idx as isize - max_delay, magnitude));
        }
    }
    local.sort_by(|a, b| b.1.total_cmp(&a.1));
    let mut candidates: Vec<(isize, f32)> = Vec::new();
    for (lag, value) in local {
        if candidates
            .iter()
            .any(|(taken, _)| (taken - lag).abs() < radius)
        {
            continue;
        }
        candidates.push((lag, value));
        if candidates.len() >= PHAT_MAX_CANDIDATES {
            break;
        }
    }
    if candidates.is_empty() {
        candidates.push((peak_index as isize - max_delay, peak_value));
    }
    // 主峰相对次峰（主瓣之外的最强候选）的清晰度：1 = 独峰，0 = 两个同样强的峰。
    let peak_value = candidates[0].1;
    let second = candidates
        .iter()
        .skip(1)
        .map(|(_, value)| *value)
        .fold(0.0f32, f32::max);
    let confidence = if peak_value > 0.0 {
        ((peak_value - second) / peak_value).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let delay_samples = candidates[0].0;
    let correlation = normalized_correlation(mic, reference, delay_samples);
    PhatEstimate {
        delay_samples,
        delay_ms: delay_samples as f64 * 1000.0 / sample_rate as f64,
        confidence,
        peak: peak_value.clamp(0.0, 1.0),
        correlation,
        candidates,
    }
}

/// `mic[i]` 与 `reference[i - lag]` 的归一化互相关（去均值，只保留正相关，0..=1）。
///
/// 与 [`estimate_delay`] 的区别是「只算**一个** lag」：延迟已经由 PHAT 定下来了，
/// 这里只回答「这个 lag 上的回声有多像」。
fn normalized_correlation(mic: &[f32], reference: &[f32], lag: isize) -> f32 {
    let n = mic.len().min(reference.len());
    if n == 0 {
        return 0.0;
    }
    let mic_mean = mic[..n].iter().map(|v| *v as f64).sum::<f64>() / n as f64;
    let ref_mean = reference[..n].iter().map(|v| *v as f64).sum::<f64>() / n as f64;
    let mut dot = 0.0f64;
    let mut e_mic = 0.0f64;
    let mut e_ref = 0.0f64;
    for (i, &sample) in mic.iter().enumerate().take(n) {
        let j = i as isize - lag;
        if j < 0 || j >= n as isize {
            continue;
        }
        let m = sample as f64 - mic_mean;
        let r = reference[j as usize] as f64 - ref_mean;
        dot += m * r;
        e_mic += m * m;
        e_ref += r * r;
    }
    if e_mic <= 1e-12 || e_ref <= 1e-12 {
        return 0.0;
    }
    ((dot / (e_mic * e_ref).sqrt()) as f32).clamp(0.0, 1.0)
}

/// 把一段时域样本（去均值后）拷进 FFT 输入的前段，其余补零。
fn fill_window(dst: &mut [f64], samples: &[f32]) {
    let mean = samples.iter().map(|s| *s as f64).sum::<f64>() / samples.len().max(1) as f64;
    for (slot, sample) in dst.iter_mut().zip(samples.iter()) {
        *slot = *sample as f64 - mean;
    }
    for slot in dst.iter_mut().skip(samples.len()) {
        *slot = 0.0;
    }
}

/// Streaming reference shifter with a bounded delay line.
pub struct DelayAligner {
    max_delay: usize,
    sample_rate: u32,
    delay: isize,
    /// Most recent `max_delay` reference samples (oldest first).
    line: VecDeque<f32>,
}

impl DelayAligner {
    pub fn new(max_delay: usize, sample_rate: u32) -> Self {
        let max_delay = max_delay.max(1);
        Self {
            max_delay,
            sample_rate,
            delay: 0,
            line: VecDeque::with_capacity(max_delay + 256),
        }
    }

    pub fn max_delay(&self) -> usize {
        self.max_delay
    }

    pub fn delay(&self) -> isize {
        self.delay
    }

    pub fn delay_ms(&self) -> f64 {
        self.delay as f64 * 1000.0 / self.sample_rate as f64
    }

    /// Estimate and apply a new delay from an observation window.
    pub fn update(&mut self, mic: &[f32], reference: &[f32]) -> DelayEstimate {
        let est = estimate_delay(mic, reference, self.max_delay, self.sample_rate);
        self.delay = est.delay_samples;
        est
    }

    pub fn set_delay(&mut self, delay_samples: isize) {
        self.delay = delay_samples.clamp(-(self.max_delay as isize), self.max_delay as isize);
    }

    pub fn reset(&mut self) {
        self.line.clear();
    }

    /// Shift `reference` by the current delay. Positive delay holds samples back (emitting
    /// zeros until the delay line fills); negative delay advances the reference.
    pub fn align(&mut self, reference: &[f32]) -> Vec<f32> {
        let mut out = Vec::with_capacity(reference.len());
        let hist_len = self.line.len();
        if self.delay >= 0 {
            let d = self.delay;
            for i in 0..reference.len() {
                let pos = hist_len as isize + i as isize - d;
                if pos < 0 {
                    out.push(0.0);
                } else if (pos as usize) < hist_len {
                    out.push(self.line[pos as usize]);
                } else {
                    out.push(reference[pos as usize - hist_len]);
                }
            }
            self.line.extend(reference.iter().copied());
            while self.line.len() > self.max_delay {
                self.line.pop_front();
            }
        } else {
            let skip = (-self.delay) as usize;
            for i in 0..reference.len() {
                out.push(*reference.get(i + skip).unwrap_or(&0.0));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use micweave_core::signal::Rng;

    #[test]
    fn estimates_known_delay() {
        let mut rng = Rng::new(4242);
        let reference = rng.white_noise(4096, 0.3);
        let delay = 120usize;
        let mut mic = vec![0.0f32; reference.len()];
        for n in delay..reference.len() {
            mic[n] = 0.5 * reference[n - delay];
        }
        let est = estimate_delay(&mic, &reference, 320, 16_000);
        assert!(
            (est.delay_samples - delay as isize).abs() <= 1,
            "estimate {} (expected {delay})",
            est.delay_samples
        );
        assert!(est.confidence > 0.9, "confidence {}", est.confidence);
        assert!((est.delay_ms - 7.5).abs() < 0.2);
    }

    #[test]
    fn estimates_zero_delay_for_aligned_signals() {
        let mut rng = Rng::new(9);
        let s = rng.white_noise(2048, 0.2);
        let est = estimate_delay(&s, &s, 320, 16_000);
        assert_eq!(est.delay_samples, 0);
        assert!(est.confidence > 0.95);
    }

    #[test]
    fn estimates_negative_delay_when_mic_leads() {
        let mut rng = Rng::new(11);
        let reference = rng.white_noise(4096, 0.2);
        let lead = 80usize;
        let mut mic = vec![0.0f32; reference.len()];
        mic[..reference.len() - lead].copy_from_slice(&reference[lead..]);
        let est = estimate_delay(&mic, &reference, 320, 16_000);
        assert!(
            (est.delay_samples + lead as isize).abs() <= 1,
            "estimate {} expected -{lead}",
            est.delay_samples
        );
    }

    #[test]
    fn aligner_delays_reference_in_streaming_blocks() {
        let mut rng = Rng::new(10);
        let reference = rng.white_noise(2048, 0.2);
        let mut aligner = DelayAligner::new(320, 16_000);
        let delay = 50usize;
        let mut mic = vec![0.0f32; reference.len()];
        mic[delay..].copy_from_slice(&reference[..reference.len() - delay]);
        let est = aligner.update(&mic, &reference);
        assert!((est.delay_samples - delay as isize).abs() <= 1);
        let mut aligned = Vec::new();
        for chunk in reference.chunks(256) {
            aligned.extend(aligner.align(chunk));
        }
        assert_eq!(aligned.len(), reference.len());
        // After the delay line fills, aligned reference matches the delayed mic.
        let start = 200;
        let corr: f32 = aligned[start..]
            .iter()
            .zip(mic[start..].iter())
            .map(|(a, b)| a * b)
            .sum();
        let ea: f32 = aligned[start..].iter().map(|a| a * a).sum();
        let eb: f32 = mic[start..].iter().map(|b| b * b).sum();
        let norm = corr / (ea.sqrt() * eb.sqrt());
        assert!(norm > 0.9, "aligned correlation {norm}");
        assert_eq!(aligner.delay(), est.delay_samples);
        assert!((aligner.delay_ms() - 3.125).abs() < 0.2);
    }

    #[test]
    fn negative_delay_advances_reference() {
        let mut aligner = DelayAligner::new(16, 16_000);
        aligner.set_delay(-2);
        let out = aligner.align(&[1.0, 2.0, 3.0, 4.0]);
        assert_eq!(out, vec![3.0, 4.0, 0.0, 0.0]);
    }

    #[test]
    fn envelope_estimates_large_delay() {
        // 400 ms is far outside the sample-accurate search window used by the stage.
        let mut rng = Rng::new(31_337);
        let reference = rng.white_noise(48_000 * 2, 0.3);
        let delay = 19_200usize;
        let mut mic = vec![0.0f32; reference.len()];
        for i in delay..reference.len() {
            mic[i] = 0.4 * reference[i - delay];
        }
        let est = estimate_delay_envelope(&mic, &reference, 1_000.0, 48_000);
        assert!((est.delay_ms - 400.0).abs() <= 2.0, "{}", est.delay_ms);
        assert!(est.confidence > 0.5, "confidence {}", est.confidence);
    }

    #[test]
    fn envelope_handles_silence() {
        let est = estimate_delay_envelope(&[0.0; 4800], &[0.0; 4800], 500.0, 48_000);
        assert_eq!(est.delay_samples, 0);
        assert!(est.confidence.is_finite());
    }

    #[test]
    fn fft_round_trip_is_identity() {
        let mut rng = Rng::new(7);
        let n = 1024;
        let original = rng.white_noise(n, 0.5);
        let mut re: Vec<f64> = original.iter().map(|s| *s as f64).collect();
        let mut im = vec![0.0f64; n];
        fft_in_place(&mut re, &mut im, false);
        fft_in_place(&mut re, &mut im, true);
        for (a, b) in re.iter().zip(original.iter()) {
            assert!((a - *b as f64).abs() < 1e-9, "{a} vs {b}");
        }
        for v in &im {
            assert!(v.abs() < 1e-9, "imaginary residue {v}");
        }
    }

    /// 温和但真实的回声路径：多抽头混响 + 扬声器非线性 + 两端增益差 + 环境噪声。
    fn realistic_echo(delay: usize, echo_gain: f32, noise: f32, seed: u64) -> (Vec<f32>, Vec<f32>) {
        let mut rng = Rng::new(seed);
        let reference = rng.white_noise(48_000 * 2, 0.4);
        let mut mic = vec![0.0f32; reference.len()];
        // 直达声 + 四个逐渐衰减的反射（房间混响）。
        let taps: [(usize, f32); 5] = [(0, 1.0), (13, 0.55), (29, 0.34), (51, 0.21), (97, 0.12)];
        for (offset, weight) in taps {
            for i in delay + offset..reference.len() {
                mic[i] += echo_gain * weight * reference[i - delay - offset];
            }
        }
        let ambient = rng.white_noise(reference.len(), noise);
        for (i, slot) in mic.iter_mut().enumerate() {
            // 扬声器/功放压缩：小幅软削波，幅度非线性。
            *slot = (*slot * 1.8).tanh() / 1.8 + ambient[i];
        }
        (reference, mic)
    }

    #[test]
    fn phat_estimates_delay_with_large_gain_difference() {
        let (reference, mic) = realistic_echo(5_760, 0.02, 0.002, 20_260_101);
        let est = estimate_delay_phat(&mic, &reference, 500.0, 48_000);
        assert!(
            (est.delay_ms - 120.0).abs() < 1.0,
            "estimated {} ms (expected 120)",
            est.delay_ms
        );
        assert!(est.peak > 0.05, "peak {}", est.peak);
        assert!(est.confidence > 0.5, "confidence {}", est.confidence);
    }

    /// 改进前后对比：同一路「真实」回声上，旧的归一化互相关与 GCC-PHAT 的置信度。
    ///
    /// 旧算法的置信度会随增益差/噪声一起塌到接近 0（实测手机外放 → 电脑麦克风就是
    /// 0.001 / 0.02），PHAT 只比相位，能稳定给出峰。数字用 `cargo test -- --nocapture`
    /// 打出来，可直接抄进报告。
    #[test]
    fn phat_confidence_beats_normalised_correlation() {
        let cases = [
            ("干净直达声", 0.5f32, 0.001f32),
            ("小音量外放", 0.05, 0.002),
            ("小音量 + 噪声", 0.05, 0.02),
            ("极小音量 + 强噪声", 0.02, 0.03),
        ];
        for (name, gain, noise) in cases {
            let (reference, mic) = realistic_echo(5_760, gain, noise, 4_242);
            let legacy = estimate_delay(&mic, &reference, 4_800, 48_000);
            let phat = estimate_delay_phat(&mic, &reference, 500.0, 48_000);
            println!(
                "{name}: 旧算法置信度 {:.4}（{} ms）→ GCC-PHAT 置信度 {:.4} / 峰值 {:.4}（{} ms）",
                legacy.confidence, legacy.delay_ms, phat.confidence, phat.peak, phat.delay_ms
            );
            assert!(
                phat.confidence > legacy.confidence,
                "{name}: PHAT {:.4} should beat correlation {:.4}",
                phat.confidence,
                legacy.confidence
            );
        }
    }

    /// 干净延迟副本：`correlation` 应接近 1 —— 这是「回声强、相干度高」的定义。
    #[test]
    fn correlation_is_near_one_for_a_delayed_copy() {
        let mut rng = Rng::new(11);
        let reference = rng.white_noise(48_000, 0.3);
        let delay = 4_800; // 100 ms @48k
        let mut mic = vec![0.0f32; reference.len()];
        mic[delay..].copy_from_slice(&reference[..reference.len() - delay]);
        let est = estimate_delay_phat(&mic, &reference, 500.0, 48_000);
        assert!(
            (est.delay_ms - 100.0).abs() < 1.0,
            "delay {} ms",
            est.delay_ms
        );
        assert!(est.correlation > 0.95, "correlation {}", est.correlation);
    }

    /// 防护：两条信号毫无关系时（近端为主、回声很小）互相关必须很低。
    ///
    /// 「清晰度不够时可以靠互相关采信」这条新增路径不能变成「随便哪个峰都采信」：
    /// 错位的 lag 上互相关几乎为 0，所以它天然不会把噪声峰采信成延迟。
    #[test]
    fn correlation_is_low_for_an_unrelated_near_end() {
        let mut rng = Rng::new(31);
        let reference = rng.white_noise(48_000, 0.3);
        let mic = rng.white_noise(48_000, 0.3);
        let est = estimate_delay_phat(&mic, &reference, 500.0, 48_000);
        println!(
            "无关信号：置信度 {:.3} · 互相关 {:.3}（{} ms）",
            est.confidence, est.correlation, est.delay_ms
        );
        assert!(est.correlation < 0.3, "correlation {}", est.correlation);
    }

    /// 强回放（两个几乎等强的回声）下，清晰度会被次峰抹平，但互相关依然很高——
    /// 这正是报告里「置信度 0.49、87 次搜索只采信 1 次」的场景。
    #[test]
    fn correlation_survives_when_phat_confidence_is_diluted() {
        let mut rng = Rng::new(7);
        let reference = rng.white_noise(48_000, 0.3);
        let mut mic = vec![0.0f32; reference.len()];
        for i in 4_800..reference.len() {
            mic[i] += 0.6 * reference[i - 4_800];
        }
        for i in 5_760..reference.len() {
            mic[i] += 0.5 * reference[i - 5_760];
        }
        let est = estimate_delay_phat(&mic, &reference, 500.0, 48_000);
        println!(
            "强回放：置信度 {:.3} · 互相关 {:.3} · 主峰 {:.3}（{} ms）",
            est.confidence, est.correlation, est.peak, est.delay_ms
        );
        assert!(
            (est.delay_ms - 100.0).abs() < 5.0,
            "delay {} ms",
            est.delay_ms
        );
        // 次峰把清晰度压到 0.5 以下（实测 0.33），但互相关仍有 0.77：第二条证据成立。
        assert!(est.confidence < 0.5, "confidence {}", est.confidence);
        assert!(est.correlation > 0.7, "correlation {}", est.correlation);
    }

    #[test]
    fn phat_lists_reflections_as_separate_candidates() {
        let mut rng = Rng::new(99);
        let reference = rng.white_noise(48_000, 0.3);
        let mut mic = vec![0.0f32; reference.len()];
        // 直达声在 100 ms，一个很强的早期反射在 130 ms。
        for i in 4_800..reference.len() {
            mic[i] += 0.3 * reference[i - 4_800];
        }
        for i in 6_240..reference.len() {
            mic[i] += 0.28 * reference[i - 6_240];
        }
        let est = estimate_delay_phat(&mic, &reference, 500.0, 48_000);
        assert!(est.candidates.len() >= 2, "candidates {:?}", est.candidates);
        let lags: Vec<f64> = est
            .candidates
            .iter()
            .map(|(lag, _)| *lag as f64 / 48.0)
            .collect();
        assert!(lags.iter().any(|ms| (ms - 100.0).abs() < 2.0), "{lags:?}");
        assert!(lags.iter().any(|ms| (ms - 130.0).abs() < 2.0), "{lags:?}");
    }

    #[test]
    fn phat_handles_silence_and_short_input() {
        let est = estimate_delay_phat(&[0.0; 4_800], &[0.0; 4_800], 500.0, 48_000);
        assert_eq!(est.delay_samples, 0);
        assert_eq!(est.confidence, 0.0);
        assert_eq!(est.peak, 0.0);
        let est = estimate_delay_phat(&[1.0; 32], &[1.0; 32], 500.0, 48_000);
        assert!(est.delay_samples == 0);
        assert!(est.confidence.is_finite());
    }
}
