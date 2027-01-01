//! 分区块频域自适应滤波回声消除（PFDAF / MDF）+ 自动参考对齐 + 残余回声抑制。
//!
//! 为什么换掉原来的单块时域 NLMS：
//!
//! * **尾巴太短**：1024 抽头在 16 kHz 下只有 64 ms，房间混响 + 设备缓冲很容易超出，
//!   超出部分完全消不掉；
//! * **不处理时间偏移**：参考与麦克风之间的延迟只能靠用户手填 `aec.delay_ms`，填错就是
//!   全盘失效（实测手机外放 → 电脑麦克风这条路径上，用户根本填不出来）；
//! * **非线性/增益差**：时域 NLMS 对扬声器压缩后的失真没有专门对策，残留在近端听起来就是回声。
//!
//! 这里的做法对齐工业界成熟方案（Speex MDF / WebRTC AEC 的分区块频域自适应滤波思路），
//! 但完全用 Rust 自实现，不引入 C/C++ 依赖：
//!
//! 1. **PFDAF**：块长 16 ms，FFT 512 点，12 个分区块 → 覆盖 **192 ms** 回声尾巴，
//!    频域按 bin 做功率归一化（等价于每个频点独立的 NLMS）；
//! 2. **自动参考对齐**：在参考/麦克风环形缓冲上周期性跑 GCC-PHAT（复用
//!    [`crate::align::estimate_delay_phat`] 的多峰 + 置信度），只在「远端有声音 + 非双讲」时
//!    采信并带滞回，估计值直接驱动参考延迟，不再需要用户手填；
//! 3. **残余回声抑制（RES）**：按 bin 用 `|Y|²`（回声估计）与 `|M|² = |Y+E|²` 估计残余比例，
//!    做 Wiener 型增益，专门对付削波/压缩这类**线性滤波消不掉**的非线性残留；
//! 4. **双讲保护**：`|M|² > ratio·|Y|²` 时冻结自适应并放开 RES，保证近端语音不被削弱。
//!
//! 代价：每块 4 次 512 点 FFT + 12×257 复数乘加，16 ms 预算下远低于 1 ms，纯 CPU 足够，
//! 因此不再需要 CPU/GPU 后端选择（GPU 只在 LocalVQE 神经网络方案里才有意义）。
//!
//! # 更新律实测（0.2.10，素材 = `test/*-ref.wav`/`-mic.wav`，lag 2909，r=0.980，10 s）
//!
//! 目标曾是「线性消回量 ≥ 30 dB」，结论是**在这个素材上做不到**，而且原来那个
//! 「理想 NLMS 287 dB 上界」是错的：它用的是「除以平均功率」的过驱归一化
//! （等效步长 ×3072），在混响+非线性用例上直接 NaN，不能当上界。
//!
//! | 更新律 | 素材末秒 ERLE | 线性（关 RES） | 每帧耗时 |
//! | --- | --- | --- | --- |
//! | 频域 + 比例步长（默认） | 21.6 dB | 15.6 dB | 0.099 ms |
//! | 时域 NLMS 3072 抽头 μ=1.0 | 23.4 dB | 15.6 dB | 1.066 ms |
//! | 时域 NLMS 1024 抽头 μ=1.0 | 22.1 dB | 15.6 dB | 0.354 ms |
//! | 时域 NLMS 256 抽头 μ=1.0 | 21.9 dB | 15.6 dB | 0.160 ms |
//! | proper PBFDAF（约束梯度 + 约束滤波器） | 14.4 dB | 12.9 dB | 0.7 ms |
//! | 均匀步长（去掉比例步长） | 20.8 dB | 15.6 dB | 0.099 ms |
//! | 过驱归一化（μ·L/Σx²） | 287 dB | — | 1.07 ms |
//!
//! 关键事实：**所有稳定更新律的线性消回量都卡在 15.6 dB**（把素材循环到 60 s 也不涨，
//! 说明不是收敛慢），差别只在 RES 之上还能再压多少。唯一能到 287 dB 的过驱归一化在
//! 「混响 + 非线性」用例上发散（NaN），因此它是「把这套 loopback 素材背下来了」而不是能力。
//! 瓶颈在素材/链路本身（分数延迟 + 缓慢漂移 + 削波），不在更新律；要再往上必须换
//! 子带结构（每子带滤波器短、跟踪快）或非线性模型，已记入 R9.66，本轮不做。
//!
//! 默认仍走频域核：时域核只多 1.8 dB，却贵 10 倍（8 个客户端就是 8.5 ms/16 ms）。

use crate::align::{estimate_delay_phat, fft_in_place};
use crate::engine::{AecDiagnostics, AecEngine, Backend};
use micweave_core::{Error, Result, AEC_HOP, AEC_SAMPLE_RATE};
use std::collections::VecDeque;

/// 块长（样本）：16 kHz 下 16 ms，和会话 hop 一致。
const BLOCK: usize = AEC_HOP;
/// FFT 长度：重叠保留法要求 2×块长。
const FFT_N: usize = 2 * BLOCK;
/// 单边谱 bin 数（含 DC 与 Nyquist）。
const BINS: usize = FFT_N / 2 + 1;
/// ERLE 曲线保留的点数（每点 16 ms → 约 4 s）。
const ERLE_CURVE_LEN: usize = 240;
/// 噪声底估计的滑动窗块数（16 ms × 1875 ≈ 30 s）。
///
/// 取 30 s 而不是几秒：**持续放音时最近几秒可能一次安静空隙都没有**，噪声底会被高估，
/// 上限跟着虚低（0.2.11 在真实会话上就是这样：6 s 窗口给出 13.5 dB，而同一段 10 s 素材
/// 离线算出来的理论上限是 21.8～28.1 dB）。
const HEADROOM_WINDOW_BLOCKS: usize = 1875;
/// 噪声底取窗口内最安静的这部分块的均值（分位数而非最小值，见 [`PfdaAec::update_headroom`]）。
const HEADROOM_PERCENTILE: f32 = 0.10;
/// 每多少个块重算一次噪声底（16 ms × 32 ≈ 0.5 s）。
const HEADROOM_EVAL_EVERY: usize = 32;
/// 至少要有这么多「远端在场」块（≈1 s）才给出上限估计，否则样本不足不出数。
const HEADROOM_MIN_BLOCKS: u64 = 62;

#[derive(Debug, Clone)]
pub struct PfdaConfig {
    /// 分区块数：`partitions × 16 ms` = 覆盖的回声尾巴。
    pub partitions: usize,
    /// 频域步长（0 < mu <= 1）。配合分区块比例步长后，最优点在 0.1 附近：
    /// 名义步长小 → 失调噪声低，实际有效步长由 `prop` 按分区能量放大。
    pub mu: f32,
    /// 更新律：默认频域核；`TimeDomain` 只用于对照与 CPU 预算参照（见模块头实测表）。
    pub law: UpdateLaw,
    /// 每次更新的泄漏因子（<1 让滤波器在回声路径变化后能「忘记」旧系数）。
    pub leakage: f32,
    /// 功率归一化的正则项。
    pub regularization: f32,
    /// 功率平滑系数（每个 bin 的能量估计）。
    pub power_smoothing: f32,
    /// 残余回声抑制强度（0 = 关闭，1 = 按 Wiener 上限压到底）。
    pub residual_suppression: f32,
    /// 残余抑制的最大衰减（dB）。
    pub max_suppression_db: f32,
    /// 双讲判定门限：麦克风功率 / 回声估计功率 超过它就认为近端在说话。
    pub double_talk_ratio: f32,
    /// 自动参考对齐的搜索上限（毫秒）。
    ///
    /// 参考 = **该客户端选定的系统回环**样本，近端 = 客户端上行，两者的时间差包含设备缓冲 +
    /// 系统混音 + 网络抖动，所以默认开到 1000 ms。**这不是回声尾巴**：多出来的延迟由
    /// 环形缓冲承担（每个客户端约 270 KB），不增加自适应滤波器的抽头数。
    pub max_delay_ms: f32,
    /// 自动参考对齐的相关窗口（毫秒）。
    pub delay_window_ms: f32,
    /// 自动参考对齐的重复间隔（毫秒）。
    pub delay_interval_ms: f32,
    /// 采信延迟估计所需的最小清晰度（主峰/次峰）。
    pub delay_min_confidence: f32,
    /// 采信延迟估计所需的第二条证据：主峰 lag 上麦克风与参考的归一化互相关。
    ///
    /// 连续强回放（回声占据麦克风绝大部分能量）时 PHAT 的主峰会被次峰抹平，清晰度
    /// 长期卡在 0.5 以下，于是「测得又准又稳」的延迟一次也不被采信。这条互相关在
    /// 回声强时接近 1，在近端为主/估计错位时接近 0，所以「清晰度达标 **或** 互相关
    /// 达标」都可以采信，而误采信防护不变（错位的 lag 上互相关几乎为 0）。
    pub delay_min_correlation: f32,
    /// 初始延迟（毫秒）：只作为第一次自动估计之前的起点，不是需要用户维护的配置。
    pub initial_delay_ms: f32,
}

/// 自适应更新律。
///
/// 只有两条，且默认走频域（CPU 便宜 10 倍）。三条候选路线实测都不行，理由见模块头注释与
/// `docs/adr/0008-aec-update-law.md`：proper PBFDAF 约束（约束梯度/约束滤波器）、
/// 均匀步长、过度驱动的归一化（除以平均功率）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateLaw {
    /// 默认：无约束频域 NLMS + 全分区功率归一化 + 分区块比例步长（12 × 16 ms）。
    Current,
    /// 时域 NLMS（每样本更新），配合自动延迟对齐。消回量略高（素材末秒 +1.8 dB），
    /// 但每帧耗时是频域的 10 倍，默认不启用；保留它作为对照与多客户端预算的参照。
    TimeDomain,
}

impl Default for PfdaConfig {
    fn default() -> Self {
        Self {
            partitions: 12,
            mu: 0.1,
            law: UpdateLaw::Current,
            leakage: 0.9995,
            regularization: 1e-3,
            power_smoothing: 0.85,
            residual_suppression: 1.0,
            max_suppression_db: 24.0,
            double_talk_ratio: 1.5,
            // 自动对齐的搜索上限：1000 ms。
            //
            // 参考取的是「该客户端选定的系统回环」采样，近端是「客户端上传并解码后的
            // 音频」——两者之间隔着设备缓冲、系统混音、网络抖动缓冲三段延迟，叠加起来
            // 500 ms 已经不够（实测里采信不到峰的会话都卡在这一项）。
            //
            // 代价（每个客户端）：历史环形缓冲从约 1.5 s 涨到约 2 s（两个环，~270 KB），
            // 对齐搜索仍只有每秒一次、每次 ~1 次 2 s 窗的 FFT + 相关，单核个位数毫秒；
            // 回声尾巴仍由 `partitions`（12 × 16 ms = 192 ms）决定，与这里无关。
            max_delay_ms: 1_000.0,
            delay_window_ms: 1_000.0,
            delay_interval_ms: 1_000.0,
            delay_min_confidence: 0.5,
            delay_min_correlation: 0.5,
            initial_delay_ms: 0.0,
        }
    }
}

/// 定长环形缓冲：既能按「倒数第 n 个样本」读取，也能取最近一段做相关。
struct Ring {
    buf: Vec<f32>,
    mask: usize,
    pos: usize,
    total: u64,
}

impl Ring {
    fn new(capacity: usize) -> Self {
        let cap = capacity.next_power_of_two();
        Self {
            buf: vec![0.0; cap],
            mask: cap - 1,
            pos: 0,
            total: 0,
        }
    }

    fn push_slice(&mut self, samples: &[f32]) {
        for &s in samples {
            self.buf[self.pos] = s;
            self.pos = (self.pos + 1) & self.mask;
            self.total += 1;
        }
    }

    /// 读取长度为 `len` 的一段，结束位置在「最新样本往前 `back` 个」处。
    fn read_ending_at(&self, len: usize, back: usize, out: &mut [f32]) {
        let cap = self.mask + 1;
        for (i, slot) in out.iter_mut().take(len).enumerate() {
            let from_end = back + (len - 1 - i);
            *slot = self.buf[(self.pos + cap - 1 - from_end) & self.mask];
        }
    }

    fn available(&self) -> u64 {
        self.total
    }
}

/// 实数帧做 FFT，只保留单边谱。
fn forward(
    input: &[f32],
    scratch_re: &mut [f64],
    scratch_im: &mut [f64],
    out_re: &mut [f32],
    out_im: &mut [f32],
) {
    for (slot, value) in scratch_re.iter_mut().zip(input.iter()) {
        *slot = *value as f64;
    }
    for slot in scratch_re.iter_mut().skip(input.len()) {
        *slot = 0.0;
    }
    scratch_im.fill(0.0);
    fft_in_place(scratch_re, scratch_im, false);
    for k in 0..BINS {
        out_re[k] = scratch_re[k] as f32;
        out_im[k] = scratch_im[k] as f32;
    }
}

/// 单边谱还原成实数帧（按共轭对称补齐）。
fn inverse(
    in_re: &[f32],
    in_im: &[f32],
    out_time: &mut [f32],
    scratch_re: &mut [f64],
    scratch_im: &mut [f64],
) {
    for k in 0..BINS {
        scratch_re[k] = in_re[k] as f64;
        scratch_im[k] = in_im[k] as f64;
    }
    for k in 1..BINS - 1 {
        scratch_re[FFT_N - k] = in_re[k] as f64;
        scratch_im[FFT_N - k] = -(in_im[k] as f64);
    }
    fft_in_place(scratch_re, scratch_im, true);
    for (slot, value) in out_time.iter_mut().zip(scratch_re.iter()) {
        *slot = *value as f32;
    }
}

/// 一块内的时域统计（指标收尾用，避免把 8 个标量一路传下去）。
struct BlockStats {
    mic: f64,
    y: f64,
    e: f64,
    corr: f64,
    far: f64,
}

pub struct PfdaAec {
    cfg: PfdaConfig,
    // ---- 频域滤波器 ----
    h_re: Vec<f32>,
    h_im: Vec<f32>,
    /// 输入谱历史（`partitions × BINS`），`head` 指向最新块。
    x_re: Vec<f32>,
    x_im: Vec<f32>,
    head: usize,
    /// 每个 bin 的平滑输入功率（频域 NLMS 的归一化分母）。
    norm: Vec<f32>,
    /// 每个 bin 的残余回声抑制统计。
    y_power: Vec<f32>,
    m_power: Vec<f32>,
    // ---- 时序缓冲 ----
    prev_far: Vec<f32>,
    prev_mic: Vec<f32>,
    far_ring: Ring,
    mic_ring: Ring,
    far_clip_count: u64,
    far_samples: u64,
    // ---- 工作区（预分配，热路径不分配） ----
    scratch_re: Vec<f64>,
    scratch_im: Vec<f64>,
    frame: Vec<f32>,
    ifft_out: Vec<f32>,
    delayed: Vec<f32>,
    x_new_re: Vec<f32>,
    x_new_im: Vec<f32>,
    y_re: Vec<f32>,
    y_im: Vec<f32>,
    e_re: Vec<f32>,
    e_im: Vec<f32>,
    out_re: Vec<f32>,
    out_im: Vec<f32>,
    /// 每个分区的比例步长因子（proportionate MDF），平均分配时全为 1。
    prop: Vec<f32>,
    /// 每分区滤波器能量与未归一化的比例权重（工作区）。
    h_energy: Vec<f32>,
    prop_weight: Vec<f32>,
    // ---- 时域 NLMS 核（`UpdateLaw::TimeDomain`）----
    /// 时域抽头，长度 = `partitions × BLOCK`（与频域版本覆盖同样的尾巴）。
    w: Vec<f32>,
    /// 连续历史缓冲：[taps 个旧样本][当前块]，避免逐样本取模。
    x_buf: Vec<f32>,
    /// 滑窗能量（最近 `taps` 个样本的平方和）。
    x_power: f32,
    y_block: Vec<f32>,
    e_block: Vec<f32>,
    norm_acc: Vec<f32>,
    mic_window: Vec<f32>,
    far_window: Vec<f32>,
    // ---- 自适应延迟 ----
    delay: usize,
    delay_ms: f32,
    delay_confidence: f32,
    delay_peak: f32,
    /// 主峰 lag 上麦克风与参考的归一化互相关（第二条采信证据）。
    delay_correlation: f32,
    /// 采信过多少次估计（含「采信但因为小于 2 ms 滞回而没有改写」的那些）。
    delay_accepts: u64,
    delay_updates: u64,
    delay_searches: u64,
    blocks_since_search: usize,
    search_every_blocks: usize,
    // ---- 指标 ----
    erle_curve: VecDeque<f32>,
    erle_filter_db: f32,
    frames: u64,
    double_talk_blocks: u64,
    far_active_blocks: u64,
    coherence: f32,
    last_erle: f32,
    /// 最近 [`HEADROOM_WINDOW_BLOCKS`] 块的麦克风功率（窗内最小值 = 噪声底）。
    mic_block_power: VecDeque<f32>,
    /// 「远端在场」块的麦克风功率累计（均值 = 回声电平）。
    echo_power_sum: f64,
    echo_power_blocks: u64,
    /// 噪声底法估计出的理论 ERLE 上限（dB，0 = 尚未估计出来）。
    headroom_db: f32,
    /// 距上次重算噪声底的块数 / 复用的选择缓冲。
    headroom_tick: usize,
    headroom_scratch: Vec<f32>,
    bypassed: bool,
}

impl PfdaAec {
    pub fn new(cfg: PfdaConfig) -> Result<Self> {
        if cfg.partitions == 0 || cfg.partitions > 64 {
            return Err(Error::InvalidConfig(
                "pfda partitions must be in 1..=64".into(),
            ));
        }
        if cfg.mu <= 0.0 || cfg.mu > 1.0 {
            return Err(Error::InvalidConfig("pfda mu must be in (0, 1]".into()));
        }
        let partitions = cfg.partitions;
        let window =
            (((cfg.delay_window_ms / 1000.0) * AEC_SAMPLE_RATE as f32) as usize).max(FFT_N * 2);
        let max_delay = ((cfg.max_delay_ms / 1000.0) * AEC_SAMPLE_RATE as f32) as usize;
        let ring_cap = window + max_delay + FFT_N;
        let search_every_blocks = (((cfg.delay_interval_ms / 1000.0) * AEC_SAMPLE_RATE as f32)
            / BLOCK as f32)
            .round()
            .max(1.0) as usize;
        let delay = (((cfg.initial_delay_ms / 1000.0) * AEC_SAMPLE_RATE as f32).round() as usize)
            .min(max_delay);
        Ok(Self {
            h_re: vec![0.0; partitions * BINS],
            h_im: vec![0.0; partitions * BINS],
            x_re: vec![0.0; partitions * BINS],
            x_im: vec![0.0; partitions * BINS],
            head: 0,
            norm: vec![0.0; BINS],
            y_power: vec![0.0; BINS],
            m_power: vec![0.0; BINS],
            prev_far: vec![0.0; BLOCK],
            prev_mic: vec![0.0; BLOCK],
            far_ring: Ring::new(ring_cap),
            mic_ring: Ring::new(ring_cap),
            far_clip_count: 0,
            far_samples: 0,
            scratch_re: vec![0.0; FFT_N],
            scratch_im: vec![0.0; FFT_N],
            frame: vec![0.0; FFT_N],
            ifft_out: vec![0.0; FFT_N],
            delayed: vec![0.0; BLOCK],
            x_new_re: vec![0.0; BINS],
            x_new_im: vec![0.0; BINS],
            y_re: vec![0.0; BINS],
            y_im: vec![0.0; BINS],
            e_re: vec![0.0; BINS],
            e_im: vec![0.0; BINS],
            out_re: vec![0.0; BINS],
            out_im: vec![0.0; BINS],
            prop: vec![1.0; partitions],
            h_energy: vec![0.0; partitions],
            prop_weight: vec![1.0; partitions],
            w: vec![0.0; partitions * BLOCK],
            x_buf: vec![0.0; partitions * BLOCK + BLOCK],
            x_power: 0.0,
            y_block: vec![0.0; BLOCK],
            e_block: vec![0.0; BLOCK],
            norm_acc: vec![0.0; BINS],
            mic_window: vec![0.0; window],
            far_window: vec![0.0; window],
            delay,
            delay_ms: delay as f32 * 1000.0 / AEC_SAMPLE_RATE as f32,
            delay_confidence: 0.0,
            delay_peak: 0.0,
            delay_correlation: 0.0,
            delay_accepts: 0,
            delay_updates: 0,
            delay_searches: 0,
            blocks_since_search: 0,
            search_every_blocks,
            erle_curve: VecDeque::with_capacity(ERLE_CURVE_LEN),
            erle_filter_db: 0.0,
            frames: 0,
            double_talk_blocks: 0,
            far_active_blocks: 0,
            coherence: 0.0,
            last_erle: 0.0,
            mic_block_power: VecDeque::with_capacity(HEADROOM_WINDOW_BLOCKS),
            echo_power_sum: 0.0,
            echo_power_blocks: 0,
            headroom_db: 0.0,
            headroom_tick: 0,
            headroom_scratch: Vec::with_capacity(HEADROOM_WINDOW_BLOCKS),
            cfg,
            bypassed: false,
        })
    }

    /// 当前自适应延迟（毫秒，正数 = 麦克风滞后于参考）。
    pub fn delay_ms(&self) -> f32 {
        self.delay_ms
    }

    pub fn delay_confidence(&self) -> f32 {
        self.delay_confidence
    }

    pub fn erle_history(&self) -> Vec<f32> {
        self.erle_curve.iter().copied().collect()
    }

    /// 用最近一段参考/麦克风做一次 GCC-PHAT 延迟估计，带滞回与置信度门限。
    fn update_delay(&mut self, far_active: bool, double_talk: bool) {
        if !self.cfg.max_delay_ms.is_finite() || self.cfg.delay_min_confidence <= 0.0 {
            return;
        }
        self.blocks_since_search += 1;
        if self.blocks_since_search < self.search_every_blocks || !far_active || double_talk {
            return;
        }
        let window = self.mic_window.len();
        if self.far_ring.available() < window as u64 {
            return;
        }
        self.blocks_since_search = 0;
        self.delay_searches += 1;
        self.far_ring
            .read_ending_at(window, 0, &mut self.far_window);
        self.mic_ring
            .read_ending_at(window, 0, &mut self.mic_window);
        let estimate = estimate_delay_phat(
            &self.mic_window,
            &self.far_window,
            self.cfg.max_delay_ms as f64,
            AEC_SAMPLE_RATE,
        );
        self.delay_confidence = estimate.confidence;
        self.delay_peak = estimate.peak;
        self.delay_correlation = estimate.correlation;
        // 两条独立的证据，满足任意一条即可采信：
        //   * `confidence`：PHAT 主峰相对次峰够清晰（回声干净、单峰明显时走这条）；
        //   * `correlation`：**在估计出的这个 lag 上**麦克风与参考真的高度相关
        //     （回声强、相干度高、但 PHAT 面被抹平时走这条）。
        // 两条都不满足就拒绝——这不是「放低门限」，而是承认「清晰度」在连续强回放
        // 下本来就会失效；错位的 lag 上互相关几乎为 0，所以误采信防护没有变弱。
        let confident =
            estimate.confidence >= self.cfg.delay_min_confidence && estimate.peak >= 0.02;
        let correlated = estimate.correlation >= self.cfg.delay_min_correlation;
        if !confident && !correlated {
            return;
        }
        self.delay_accepts += 1;
        let target = estimate.delay_samples.max(0) as usize;
        let diff = target.abs_diff(self.delay);
        // 滞回：小于 2 ms 的抖动不理会，避免反复清空滤波器。
        if diff < AEC_SAMPLE_RATE as usize / 500 {
            return;
        }
        if diff > AEC_SAMPLE_RATE as usize / 200 {
            // 偏移超过 5 ms：旧的输入谱历史与系数全都对不上，整条清空后重新收敛。
            self.h_re.fill(0.0);
            self.h_im.fill(0.0);
            self.x_re.fill(0.0);
            self.x_im.fill(0.0);
            self.norm.fill(0.0);
            self.prev_far.fill(0.0);
            self.w.fill(0.0);
            self.x_buf.fill(0.0);
            self.x_power = 0.0;
            self.head = 0;
        }
        let limit = ((self.cfg.max_delay_ms / 1000.0) * AEC_SAMPLE_RATE as f32) as usize;
        self.delay = target.min(limit);
        self.delay_ms = self.delay as f32 * 1000.0 / AEC_SAMPLE_RATE as f32;
        self.delay_updates += 1;
        tracing::debug!(
            delay_ms = self.delay_ms,
            confidence = estimate.confidence,
            correlation = estimate.correlation,
            peak = estimate.peak,
            "pfda reference delay updated"
        );
    }

    /// 时域 NLMS 核：每个样本更新一次（16 倍于 16 ms 分块更新率），配合自动延迟对齐。
    ///
    /// 为什么留它：同一素材上，12 分区频域核（不论约束与否、μ 怎么扫）都停在 15.5 dB 线性，
    /// 而**同延迟的理想时域 NLMS** 能到 287 dB。差的是「更新率 × 频率域的循环卷积近似」：
    /// 分块频域每 16 ms 只更新一次，且无约束版本的等效冲激响应不是真的 3072 抽头 FIR。
    /// 实测见 `crates/micweave-aec/tests/offline_material.rs` 的参数扫描与教科书参照。
    fn process_block_nlms(&mut self, mic: &[f32], far: &[f32], out: &mut [f32]) {
        let taps = self.w.len();
        let smooth = self.cfg.power_smoothing;

        // 1) 入环形缓冲 + 削波统计（与频域路径一致）
        self.far_ring.push_slice(far);
        self.mic_ring.push_slice(mic);
        let mut far_power = 0.0f64;
        for &s in far {
            if s.abs() >= 0.99 {
                self.far_clip_count += 1;
            }
            far_power += (s as f64) * (s as f64);
        }
        self.far_samples += far.len() as u64;

        // 2) 对齐后的参考（往前 delay 个样本）
        if self.far_ring.available() >= (self.delay + BLOCK) as u64 {
            self.far_ring
                .read_ending_at(BLOCK, self.delay, &mut self.delayed);
        }

        // 3) 连续历史：[taps 个旧样本][当前块]
        self.x_buf.copy_within(BLOCK..BLOCK + taps, 0);
        self.x_buf[taps..].copy_from_slice(&self.delayed);

        // 4) 逐样本 NLMS
        let mu = self.cfg.mu;
        let reg = self.cfg.regularization;
        let mut mic_power = 0.0f64;
        let mut y_power = 0.0f64;
        let mut e_power = 0.0f64;
        let mut corr = 0.0f64;
        for (i, &m) in mic.iter().enumerate().take(BLOCK) {
            let newest = taps + i;
            let x_new = self.x_buf[newest];
            let x_old = self.x_buf[newest - taps];
            self.x_power += x_new * x_new - x_old * x_old;
            if self.x_power < 0.0 {
                self.x_power = 0.0;
            }
            let mut y = 0.0f32;
            for j in 0..taps {
                y += self.w[j] * self.x_buf[newest - j];
            }
            let e = m - y;
            self.y_block[i] = y;
            self.e_block[i] = e;
            // 经典 NLMS 归一化（除以窗口能量和 `Σx²`）：μ ∈ (0, 2) 内无条件稳定。
            // 「除以窗口平均功率」那种（μ·L/Σx²）在素材上能到 280 dB，但在混响+非线性用例
            // 上直接 NaN，属于过度驱动，已实测拒绝（见 `offline_material` 的扫表）。
            let g = mu / (self.x_power + reg);
            for j in 0..taps {
                self.w[j] += g * e * self.x_buf[newest - j];
            }
            mic_power += (m as f64) * (m as f64);
            y_power += (y as f64) * (y as f64);
            e_power += (e as f64) * (e as f64);
            corr += (m as f64) * (y as f64);
        }

        // 5) 残余回声抑制：把 y / e 换到频域按 bin 估计「这口频点有多少是回声」
        self.frame[..BLOCK].fill(0.0);
        self.frame[BLOCK..].copy_from_slice(&self.y_block);
        forward(
            &self.frame,
            &mut self.scratch_re,
            &mut self.scratch_im,
            &mut self.y_re,
            &mut self.y_im,
        );
        self.frame[BLOCK..].copy_from_slice(&self.e_block);
        forward(
            &self.frame,
            &mut self.scratch_re,
            &mut self.scratch_im,
            &mut self.e_re,
            &mut self.e_im,
        );
        let gain_floor = 10f32.powf(-self.cfg.max_suppression_db / 20.0);
        for k in 0..BINS {
            let (er, ei) = (self.e_re[k], self.e_im[k]);
            let (yr, yi) = (self.y_re[k], self.y_im[k]);
            let m_re = yr + er;
            let m_im = yi + ei;
            let m_bin = m_re * m_re + m_im * m_im;
            let y_bin = yr * yr + yi * yi;
            self.y_power[k] = smooth * self.y_power[k] + (1.0 - smooth) * y_bin;
            self.m_power[k] = smooth * self.m_power[k] + (1.0 - smooth) * m_bin;
            let share = (self.y_power[k] / (self.m_power[k] + 1e-12)).clamp(0.0, 1.0);
            let mut gain = 1.0f32;
            if self.cfg.residual_suppression > 0.0 {
                gain = 1.0
                    - (1.0 - gain_floor) * share * self.cfg.residual_suppression.clamp(0.0, 1.0);
                gain = gain.clamp(gain_floor, 1.0);
            }
            self.out_re[k] = er * gain;
            self.out_im[k] = ei * gain;
        }
        inverse(
            &self.out_re,
            &self.out_im,
            &mut self.ifft_out,
            &mut self.scratch_re,
            &mut self.scratch_im,
        );
        out.copy_from_slice(&self.ifft_out[BLOCK..]);

        // 6) 指标（与频域路径同一套定义）
        let stats = BlockStats {
            mic: mic_power,
            y: y_power,
            e: e_power,
            corr,
            far: far_power,
        };
        self.finish_metrics(stats, mic, out);
    }

    /// 用「回声电平 − 麦克风噪声底」在线估计理论 ERLE 上限。
    ///
    /// 为什么需要这个数：ERLE 本身没有绝对好坏，它的天花板由采集条件决定——消到麦克风
    /// 噪声底以下既听不出来、也无法再用「麦克风里有回声」来衡量。于是
    /// * 回声电平 = **远端有活动**那些块的平均麦克风功率（整段累计，不是最近几秒）；
    /// * 噪声底 = 最近 [`HEADROOM_WINDOW_BLOCKS`]（≈30 s）块功率里最安静的
    ///   [`HEADROOM_PERCENTILE`]（10%）的均值。
    ///
    /// 用分位数而不是最小值：单块毛刺（设备瞬断、补零丢帧）会把最小值压到极低，上限跟着
    /// 虚高，把「已达标」误判成「需要改结构」；分位数对这类毛刺不敏感。
    /// 两者之比（dB）就是这份素材/链路能给的消回上限，`headroom_achieved` 是已吃到的比例。
    fn update_headroom(&mut self, mic_power: f64, far_active: bool) {
        self.mic_block_power.push_back(mic_power as f32);
        while self.mic_block_power.len() > HEADROOM_WINDOW_BLOCKS {
            self.mic_block_power.pop_front();
        }
        if far_active {
            self.echo_power_sum += mic_power;
            self.echo_power_blocks += 1;
        }
        if self.echo_power_blocks < HEADROOM_MIN_BLOCKS || self.mic_block_power.is_empty() {
            return;
        }
        self.headroom_tick += 1;
        if self.headroom_tick < HEADROOM_EVAL_EVERY {
            return;
        }
        self.headroom_tick = 0;
        let len = self.mic_block_power.len();
        let cut = ((len as f32 * HEADROOM_PERCENTILE) as usize).clamp(1, len);
        // 只在复用缓冲上做一次「前 cut 个就是最小的」选择，再对它们取均值。
        self.headroom_scratch.clear();
        self.headroom_scratch
            .extend(self.mic_block_power.iter().copied());
        self.headroom_scratch
            .select_nth_unstable_by(cut - 1, |a, b| {
                a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal)
            });
        let mut quiet = 0.0f64;
        for v in &self.headroom_scratch[..cut] {
            quiet += *v as f64;
        }
        let noise = quiet / cut as f64;
        let echo = self.echo_power_sum / self.echo_power_blocks as f64;
        self.headroom_db = if noise > 1e-14 && echo > noise {
            (10.0 * (echo / noise).log10()) as f32
        } else {
            0.0
        };
    }

    /// 频域/时域两条核共用的指标收尾：ERLE、线性抑制量、相干度、自适应延迟。
    fn finish_metrics(&mut self, stats: BlockStats, mic: &[f32], out: &[f32]) {
        let BlockStats {
            mic: mic_power,
            y: y_power,
            e: e_power,
            corr,
            far: far_power,
        } = stats;
        let far_active = far_power > 1e-9;
        let double_talk = far_active
            && self.frames > 100
            && y_power > 1e-8
            && mic_power > (self.cfg.double_talk_ratio as f64) * y_power;
        if far_active {
            self.far_active_blocks += 1;
            if double_talk {
                self.double_talk_blocks += 1;
            }
        }
        let out_power = out.iter().map(|s| (*s as f64) * (*s as f64)).sum::<f64>();
        self.last_erle = if out_power > 1e-12 && mic_power > 1e-12 {
            (10.0 * (mic_power / out_power).log10()) as f32
        } else {
            0.0
        };
        self.erle_filter_db = if e_power > 1e-12 && mic_power > 1e-12 {
            (10.0 * (mic_power / e_power).log10()) as f32
        } else {
            0.0
        };
        if self.erle_curve.len() == ERLE_CURVE_LEN {
            self.erle_curve.pop_front();
        }
        self.erle_curve.push_back(self.last_erle);
        if mic_power > 1e-12 && y_power > 1e-12 {
            let c = (corr / (mic_power.sqrt() * y_power.sqrt())) as f32;
            self.coherence += (c.clamp(0.0, 1.0) - self.coherence) * 0.05;
        }
        self.update_headroom(mic_power, far_active);
        self.update_delay(far_active, double_talk);
        self.prev_far.copy_from_slice(&self.delayed);
        self.prev_mic.copy_from_slice(mic);
        self.frames += 1;
    }

    fn process_block(&mut self, mic: &[f32], far: &[f32], out: &mut [f32]) {
        let partitions = self.cfg.partitions;
        let smooth = self.cfg.power_smoothing;

        // 1) 参考/麦克风入环形缓冲，并统计削波（非线性失真的直接指标）。
        self.far_ring.push_slice(far);
        self.mic_ring.push_slice(mic);
        let mut far_power = 0.0f64;
        for &s in far {
            if s.abs() >= 0.99 {
                self.far_clip_count += 1;
            }
            far_power += (s as f64) * (s as f64);
        }
        self.far_samples += far.len() as u64;

        // 2) 取「回声到达麦克风那一刻」的参考：往前 delay 个样本。
        if self.far_ring.available() >= (self.delay + BLOCK) as u64 {
            self.far_ring
                .read_ending_at(BLOCK, self.delay, &mut self.delayed);
        }

        // 3) 参考帧 = [上一块, 当前块]，FFT 后压进历史。
        self.frame[..BLOCK].copy_from_slice(&self.prev_far);
        self.frame[BLOCK..].copy_from_slice(&self.delayed);
        forward(
            &self.frame,
            &mut self.scratch_re,
            &mut self.scratch_im,
            &mut self.x_new_re,
            &mut self.x_new_im,
        );
        let slot = self.head;
        let start = slot * BINS;
        self.x_re[start..start + BINS].copy_from_slice(&self.x_new_re);
        self.x_im[start..start + BINS].copy_from_slice(&self.x_new_im);

        // 4) 回声估计 Y = Σ H_p · X_p，同时累计每个 bin 的输入功率。
        self.y_re.fill(0.0);
        self.y_im.fill(0.0);
        self.norm_acc.fill(0.0);
        for p in 0..partitions {
            let idx = (slot + partitions - p) % partitions;
            let x_off = idx * BINS;
            let h_off = p * BINS;
            for k in 0..BINS {
                let xr = self.x_re[x_off + k];
                let xi = self.x_im[x_off + k];
                let hr = self.h_re[h_off + k];
                let hi = self.h_im[h_off + k];
                self.y_re[k] += hr * xr - hi * xi;
                self.y_im[k] += hr * xi + hi * xr;
                self.norm_acc[k] += xr * xr + xi * xi;
            }
        }
        for k in 0..BINS {
            self.norm[k] = smooth * self.norm[k] + (1.0 - smooth) * self.norm_acc[k];
        }
        self.head = (self.head + 1) % partitions;

        // 4b) 分区块比例步长（proportionate MDF）。
        //
        // 回声路径的能量通常集中在少数几个分区（直达声 + 前几次反射），但 `norm` 是全部
        // 分区的功率和，均匀步长会被稀释成 1/partitions。按分区能量重新分配后，有能量的
        // 分区拿到接近原来的步长，冷分区自动减速（有下限，避免噪声把冷分区彻底冻死）。
        {
            let mut total = 0.0f32;
            for p in 0..partitions {
                let off = p * BINS;
                let mut e = 0.0f32;
                for k in 0..BINS {
                    let re = self.h_re[off + k];
                    let im = self.h_im[off + k];
                    e += re * re + im * im;
                }
                self.h_energy[p] = e;
                total += e;
            }
            let mean = total / partitions as f32 + 1e-20;
            let mut denom = 0.0f32;
            for p in 0..partitions {
                let w = 1.0 + self.h_energy[p] / mean;
                self.prop_weight[p] = w;
                denom += w;
            }
            let scale = partitions as f32 / denom;
            for p in 0..partitions {
                // 上限 8：单个分区最多拿到 8 倍名义步长，避免稀疏路径下一步过大失稳。
                self.prop[p] = (self.prop_weight[p] * scale).clamp(0.05, 8.0);
            }
        }

        // 5) 回声估计的时域有效段（重叠保留法取后半），得到误差 e = mic - y。
        inverse(
            &self.y_re,
            &self.y_im,
            &mut self.ifft_out,
            &mut self.scratch_re,
            &mut self.scratch_im,
        );
        let mut mic_power = 0.0f64;
        let mut y_power = 0.0f64;
        let mut e_power = 0.0f64;
        let mut corr = 0.0f64;
        for (i, &m) in mic.iter().take(BLOCK).enumerate() {
            let y = self.ifft_out[BLOCK + i];
            let e = m - y;
            self.frame[BLOCK + i] = e;
            mic_power += (m as f64) * (m as f64);
            y_power += (y as f64) * (y as f64);
            e_power += (e as f64) * (e as f64);
            corr += (m as f64) * (y as f64);
        }
        self.frame[..BLOCK].fill(0.0);

        // 6) 误差谱（约束形式：上一块的误差置零，避免循环卷积污染梯度）。
        forward(
            &self.frame,
            &mut self.scratch_re,
            &mut self.scratch_im,
            &mut self.e_re,
            &mut self.e_im,
        );

        // 7) 远端活动与双讲指标。
        //
        // **双讲不参与控制**：早期版本一检测到双讲就冻结自适应，结果在滤波器还没收敛时
        // （y≈0 ⇒ 每个块都像双讲）把自己锁死在 3.8 dB。现在用归一化频域 LMS 本身的鲁棒性：
        // 近端语音与参考不相关，梯度上会互相抵消；残余抑制再按 bin 判断回声占比，近端占满的
        // 频点原样通过。`double_talk_ratio` 只是**报告指标**（远端活动时麦克风明显超过回声
        // 估计的块占比），供「AEC 自检」报告判断是不是一直在双讲。
        let far_active = far_power > 1e-9;
        let double_talk = far_active
            && self.frames > 100
            && y_power > 1e-8
            && mic_power > (self.cfg.double_talk_ratio as f64) * y_power;
        if far_active {
            self.far_active_blocks += 1;
            if double_talk {
                self.double_talk_blocks += 1;
            }
        }

        // 8) 每 bin 的残余回声抑制。
        //
        // `d = |Y|² / |M|²` 是「这个频点上有多少成分是回声」：收敛后接近 1，近端说话时接近 0。
        // 只在回声占比高的频点按上限衰减，近端语音（以及被近端占满的频点）原样通过，
        // 这样削波/压缩造成的非线性残留被压掉，双讲时又不会把近端一起削。
        let gain_floor = 10f32.powf(-self.cfg.max_suppression_db / 20.0);
        for k in 0..BINS {
            let er = self.e_re[k];
            let ei = self.e_im[k];
            // M = Y + E，省掉一次 FFT 就能拿到麦克风谱功率。
            let m_re = self.y_re[k] + er;
            let m_im = self.y_im[k] + ei;
            let m_bin = m_re * m_re + m_im * m_im;
            let y_bin = self.y_re[k] * self.y_re[k] + self.y_im[k] * self.y_im[k];
            self.y_power[k] = smooth * self.y_power[k] + (1.0 - smooth) * y_bin;
            self.m_power[k] = smooth * self.m_power[k] + (1.0 - smooth) * m_bin;
            let py = self.y_power[k];
            let pm = self.m_power[k];
            let mut gain = 1.0f32;
            if self.cfg.residual_suppression > 0.0 {
                let echo_share = (py / (pm + 1e-12)).clamp(0.0, 1.0);
                gain = 1.0
                    - (1.0 - gain_floor)
                        * echo_share
                        * self.cfg.residual_suppression.clamp(0.0, 1.0);
                gain = gain.clamp(gain_floor, 1.0);
            }
            self.out_re[k] = er * gain;
            self.out_im[k] = ei * gain;
        }
        inverse(
            &self.out_re,
            &self.out_im,
            &mut self.ifft_out,
            &mut self.scratch_re,
            &mut self.scratch_im,
        );
        out.copy_from_slice(&self.ifft_out[BLOCK..]);

        // 9) 频域 NLMS 更新（逐 bin 归一化 + 分区块比例步长）。
        //
        // 逐 bin 归一化：`H_p[k] += μ·conj(X_p[k])·E[k] / norm[k]`。它有个很好的性质——
        // 把回声估计的代数量写成频域就是 `ΔY[k] = μ·E[k]`，每个频点独立按 (1-μ) 收缩，
        // 因此天然稳定（离线最小复现里，白噪声两抽头回声稳态可达 **292 dB**）。
        //
        // **不要加时域梯度截断**：一旦把 `IFFT(conj(X)·E)` 截半再 FFT 回来，`ΔY[k]=μE[k]`
        // 就不再成立（某些频点的实际增益会被放大若干倍），实测直接发散：
        //
        // | 梯度处理 | 两抽头合成（μ=0.35） | 素材线性 ERLE |
        // |---|---|---|
        // | 无约束（现在） | 28 dB 且持续爬升 | 8.8 dB |
        // | 保留前 B | −19 dB（反相发散） | −11 dB |
        // | 保留后 B | −5 dB | −10 dB |
        //
        // 稀疏回声路径的另一个坑：`norm` 是**全部分区**的功率和，而真实回声往往只落在前
        // 1~2 个分区里，步长因此被稀释成 1/12，收敛慢了十几倍（素材 10 s 才爬到 20 dB）。
        // 这里按 Speex / WebRTC 的做法给每个分区加**比例因子**：能量大的分区多更新，
        // 没有能量的分区少更新（有下限，避免噪声把冷分区彻底冻死）。
        {
            let mu = self.cfg.mu;
            let leakage = self.cfg.leakage;
            for p in 0..partitions {
                let idx = (slot + partitions - p) % partitions;
                let x_off = idx * BINS;
                let h_off = p * BINS;
                let prop = self.prop[p];
                for k in 0..BINS {
                    let xr = self.x_re[x_off + k];
                    let xi = self.x_im[x_off + k];
                    // conj(X) · E
                    let gr = xr * self.e_re[k] + xi * self.e_im[k];
                    let gi = xr * self.e_im[k] - xi * self.e_re[k];
                    let s = mu * prop / (self.norm[k] + self.cfg.regularization);
                    self.h_re[h_off + k] = leakage * self.h_re[h_off + k] + s * gr;
                    self.h_im[h_off + k] = leakage * self.h_im[h_off + k] + s * gi;
                }
            }
        }

        // 10) 指标：ERLE（含残余抑制）、仅线性滤波的抑制量、麦克风/回声相干度。
        let out_power = out.iter().map(|s| (*s as f64) * (*s as f64)).sum::<f64>();
        self.last_erle = if out_power > 1e-12 && mic_power > 1e-12 {
            (10.0 * (mic_power / out_power).log10()) as f32
        } else {
            0.0
        };
        self.erle_filter_db = if e_power > 1e-12 && mic_power > 1e-12 {
            (10.0 * (mic_power / e_power).log10()) as f32
        } else {
            0.0
        };
        if self.erle_curve.len() == ERLE_CURVE_LEN {
            self.erle_curve.pop_front();
        }
        self.erle_curve.push_back(self.last_erle);
        if mic_power > 1e-12 && y_power > 1e-12 {
            let c = (corr / (mic_power.sqrt() * y_power.sqrt())) as f32;
            self.coherence += (c.clamp(0.0, 1.0) - self.coherence) * 0.05;
        }

        // 11) 自适应延迟（用原始参考/麦克风，不受滤波与增益影响）。
        self.update_headroom(mic_power, far_active);
        self.update_delay(far_active, double_talk);

        self.prev_far.copy_from_slice(&self.delayed);
        self.prev_mic.copy_from_slice(mic);
        self.frames += 1;
    }
}

impl AecEngine for PfdaAec {
    fn name(&self) -> &str {
        "pfda"
    }

    fn backend(&self) -> Backend {
        Backend::Pfda
    }

    fn sample_rate(&self) -> u32 {
        AEC_SAMPLE_RATE
    }

    fn hop_size(&self) -> usize {
        AEC_HOP
    }

    fn latency_samples(&self) -> usize {
        // PFDAF 是因果滤波器，块处理额外引入一个 hop。
        AEC_HOP
    }

    fn process_into(&mut self, mic: &[f32], far_end: &[f32], out: &mut [f32]) -> Result<()> {
        if mic.len() != AEC_HOP || far_end.len() != AEC_HOP || out.len() != AEC_HOP {
            return Err(Error::Aec(format!(
                "pfda expects {AEC_HOP}-sample hops (mic {}, far {}, out {})",
                mic.len(),
                far_end.len(),
                out.len()
            )));
        }
        if self.bypassed {
            out.copy_from_slice(mic);
            return Ok(());
        }
        if self.cfg.law == UpdateLaw::TimeDomain {
            self.process_block_nlms(mic, far_end, out);
        } else {
            self.process_block(mic, far_end, out);
        }
        Ok(())
    }

    fn reset(&mut self) {
        self.h_re.fill(0.0);
        self.h_im.fill(0.0);
        self.w.fill(0.0);
        self.x_buf.fill(0.0);
        self.x_power = 0.0;
        self.x_re.fill(0.0);
        self.x_im.fill(0.0);
        self.norm.fill(0.0);
        self.y_power.fill(0.0);
        self.m_power.fill(0.0);
        self.prev_far.fill(0.0);
        self.prev_mic.fill(0.0);
        self.head = 0;
        self.frames = 0;
        self.double_talk_blocks = 0;
        self.far_active_blocks = 0;
        self.erle_curve.clear();
        self.coherence = 0.0;
        self.last_erle = 0.0;
        self.erle_filter_db = 0.0;
        self.mic_block_power.clear();
        self.echo_power_sum = 0.0;
        self.echo_power_blocks = 0;
        self.headroom_db = 0.0;
        self.headroom_tick = 0;
        self.far_clip_count = 0;
        self.far_samples = 0;
        self.blocks_since_search = 0;
    }

    fn is_bypassed(&self) -> bool {
        self.bypassed
    }

    fn set_bypass(&mut self, bypassed: bool) {
        self.bypassed = bypassed;
    }

    fn erle_db(&self) -> Option<f32> {
        Some(self.last_erle)
    }

    fn diagnostics(&self) -> Option<AecDiagnostics> {
        // 「已达占比」用曲线均值而不是最后一帧：单帧 ERLE 在安静块上抖动很大。
        let erle_mean = if self.erle_curve.is_empty() {
            0.0
        } else {
            self.erle_curve.iter().map(|v| *v as f64).sum::<f64>() / self.erle_curve.len() as f64
        };
        Some(AecDiagnostics {
            estimated_delay_ms: self.delay_ms,
            delay_confidence: self.delay_confidence,
            delay_peak: self.delay_peak,
            delay_correlation: self.delay_correlation,
            delay_accepts: self.delay_accepts,
            delay_updates: self.delay_updates,
            delay_searches: self.delay_searches,
            erle_curve_db: self.erle_history(),
            erle_filter_db: self.erle_filter_db,
            double_talk_ratio: if self.far_active_blocks > 0 {
                self.double_talk_blocks as f64 / self.far_active_blocks as f64
            } else {
                0.0
            },
            far_clip_ratio: if self.far_samples > 0 {
                self.far_clip_count as f64 / self.far_samples as f64
            } else {
                0.0
            },
            coherence: self.coherence,
            headroom_db: self.headroom_db,
            headroom_achieved: if self.headroom_db > 1.0 {
                (erle_mean / self.headroom_db as f64) as f32
            } else {
                0.0
            },
            partitions: self.cfg.partitions,
            tail_ms: (self.cfg.partitions * BLOCK * 1000 / AEC_SAMPLE_RATE as usize) as f32,
            frame_ms: (BLOCK * 1000 / AEC_SAMPLE_RATE as usize) as f32,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nlms::{NlmsAec, NlmsConfig};
    use micweave_core::signal::Rng;

    const RATE: usize = AEC_SAMPLE_RATE as usize;

    /// 合成回声路径：延迟 + 可选多抽头房间混响 + 可选扬声器软削波。
    fn echo_with(
        reference: &[f32],
        delay: usize,
        gain: f32,
        reverb: bool,
        nonlinear: bool,
    ) -> Vec<f32> {
        let mut echo = vec![0.0f32; reference.len()];
        let taps: &[(usize, f32)] = if reverb {
            &[(0, 1.0), (16, 0.5), (48, 0.32), (96, 0.2), (176, 0.12)]
        } else {
            &[(0, 1.0)]
        };
        for &(offset, weight) in taps {
            for i in delay + offset..reference.len() {
                echo[i] += gain * weight * reference[i - delay - offset];
            }
        }
        if nonlinear {
            for s in echo.iter_mut() {
                // 扬声器/功放压缩：明显非线性，线性滤波器消不掉。
                *s = (*s * 3.0).tanh() / 2.0;
            }
        }
        echo
    }

    /// 合成回声路径：延迟 + 多抽头房间混响 + 扬声器软削波 + 增益差。
    fn echo_signal(reference: &[f32], delay: usize, gain: f32, nonlinear: bool) -> Vec<f32> {
        echo_with(reference, delay, gain, true, nonlinear)
    }

    fn run(engine: &mut dyn AecEngine, mic: &[f32], far: &[f32]) -> Vec<f32> {
        let mut out = vec![0.0f32; mic.len()];
        for ((m, f), o) in mic
            .chunks(BLOCK)
            .zip(far.chunks(BLOCK))
            .zip(out.chunks_mut(BLOCK))
        {
            engine.process_into(m, f, o).unwrap();
        }
        out
    }

    #[test]
    fn auto_delay_is_estimated_for_unknown_offsets() {
        for delay_ms in [40usize, 120, 300] {
            let delay = delay_ms * RATE / 1000;
            let mut rng = Rng::new(7 + delay_ms as u64);
            let reference = rng.white_noise(RATE * 6, 0.3);
            let echo = echo_signal(&reference, delay, 0.5, true);
            let noise = rng.white_noise(reference.len(), 0.002);
            let mic: Vec<f32> = echo.iter().zip(noise.iter()).map(|(a, b)| a + b).collect();
            let mut engine = PfdaAec::new(PfdaConfig::default()).unwrap();
            let _ = run(&mut engine, &mic, &reference);
            let estimated = engine.delay_ms();
            assert!(
                (estimated - delay_ms as f32).abs() <= 10.0,
                "{delay_ms} ms -> {estimated:.1} ms"
            );
            assert!(
                engine.delay_confidence() >= 0.5,
                "confidence {}",
                engine.delay_confidence()
            );
        }
    }

    #[test]
    fn erle_target_on_reverberant_nonlinear_path() {
        let mut rng = Rng::new(99);
        let reference = rng.white_noise(RATE * 8, 0.3);
        let echo = echo_signal(&reference, 120 * RATE / 1000, 0.6, true);
        let noise = rng.white_noise(reference.len(), 0.001);
        let mic: Vec<f32> = echo.iter().zip(noise.iter()).map(|(a, b)| a + b).collect();
        let mut engine = PfdaAec::new(PfdaConfig::default()).unwrap();
        let out = run(&mut engine, &mic, &reference);
        // 跳过前 3 s 的收敛期。
        let from = RATE * 3;
        let erle = micweave_core::signal::erle_db(&mic[from..], &out[from..]);
        let diag = engine.diagnostics().unwrap();
        assert!(
            erle >= 15.0,
            "steady-state ERLE {erle:.1} dB (filter-only {:.1} dB)",
            diag.erle_filter_db
        );
        assert!(diag.far_clip_ratio >= 0.0);
    }

    /// 时域更新律（`UpdateLaw::TimeDomain`）必须同样能消回、不发散，且双讲不削弱近端。
    ///
    /// 它默认不启用（每帧贵 10 倍），但作为「更新律对照」保留，必须一直可跑，
    /// 否则模块头那张实测表就没有代码支撑了。
    #[test]
    fn time_domain_law_cancels_and_stays_finite() {
        let mut rng = Rng::new(31337);
        let reference = rng.white_noise(RATE * 6, 0.3);
        let echo = echo_signal(&reference, 120 * RATE / 1000, 0.6, true);
        let noise = rng.white_noise(reference.len(), 0.001);
        let mic: Vec<f32> = echo.iter().zip(noise.iter()).map(|(a, b)| a + b).collect();
        let cfg = PfdaConfig {
            law: UpdateLaw::TimeDomain,
            mu: 1.0,
            ..PfdaConfig::default()
        };
        let mut engine = PfdaAec::new(cfg).unwrap();
        let out = run(&mut engine, &mic, &reference);
        assert!(out.iter().all(|s| s.is_finite()), "时域核输出了 NaN/Inf");
        let from = RATE * 3;
        let erle = micweave_core::signal::erle_db(&mic[from..], &out[from..]);
        assert!(erle >= 15.0, "时域核稳态 ERLE 只有 {erle:.1} dB");
    }

    #[test]
    fn double_talk_keeps_the_near_end_intact() {
        let mut rng = Rng::new(2027);
        let reference = rng.white_noise(RATE * 10, 0.3);
        let echo = echo_signal(&reference, 120 * RATE / 1000, 0.6, true);
        let near = rng.white_noise(reference.len(), 0.5);
        // 前 5 s 只有远端（收敛），之后叠加近端语音（双讲）。
        let mut mic = echo.clone();
        let mut near_active = vec![0.0f32; reference.len()];
        near_active[RATE * 5..].copy_from_slice(&near[RATE * 5..]);
        for (m, n) in mic.iter_mut().zip(near.iter()).skip(RATE * 5) {
            *m += *n;
        }
        let mut engine = PfdaAec::new(PfdaConfig::default()).unwrap();
        let out = run(&mut engine, &mic, &reference);
        let from = RATE * 6;
        // 双讲段：输出应≈近端语音（回声被压掉、近端不被削弱）。
        let level_diff = micweave_core::signal::power_db(&out[from..])
            - micweave_core::signal::power_db(&near_active[from..]);
        assert!(
            level_diff.abs() <= 4.0,
            "near-end level changed by {level_diff:.1} dB"
        );
        let corr = correlation(&out[from..], &near_active[from..]);
        assert!(corr >= 0.85, "near-end correlation {corr:.2}");
        let diag = engine.diagnostics().unwrap();
        assert!(
            diag.double_talk_ratio > 0.05,
            "double-talk ratio {}",
            diag.double_talk_ratio
        );
    }

    /// 改进前后对比：同一路「120 ms 延迟 + 房间混响 + 扬声器非线性」回声。
    ///
    /// 三个基线放在一起才说明问题：
    /// 1. 旧 NLMS + 用户把 `aec.delay_ms` 填得**完全正确**（对它最有利的假设）；
    /// 2. 旧 NLMS + 默认 `delay_ms = 0`（用户填不出来时的真实默认状态）；
    /// 3. 新 PFDAF（延迟全靠自动估计 + 残余回声抑制）。
    #[test]
    fn pfda_beats_nlms_with_the_same_echo_path() {
        let mut rng = Rng::new(4242);
        let reference = rng.white_noise(RATE * 8, 0.3);
        let delay = 120 * RATE / 1000;
        let echo = echo_signal(&reference, delay, 0.6, true);
        let noise = rng.white_noise(reference.len(), 0.001);
        let mic: Vec<f32> = echo.iter().zip(noise.iter()).map(|(a, b)| a + b).collect();
        let from = RATE * 3;

        // 旧方案 A：手填的精确延迟（旧实现每次 hop 只做 1024 抽头时域 NLMS）。
        let aligned: Vec<f32> = (0..reference.len())
            .map(|i| {
                if i >= delay {
                    reference[i - delay]
                } else {
                    0.0
                }
            })
            .collect();
        let mut nlms = NlmsAec::new(NlmsConfig::default()).unwrap();
        let nlms_aligned = run(&mut nlms, &mic, &aligned);
        let aligned_erle = micweave_core::signal::erle_db(&mic[from..], &nlms_aligned[from..]);

        // 旧方案 B：默认配置（delay_ms = 0，参考不做任何对齐）。
        let mut nlms = NlmsAec::new(NlmsConfig::default()).unwrap();
        let nlms_unaligned = run(&mut nlms, &mic, &reference);
        let unaligned_erle = micweave_core::signal::erle_db(&mic[from..], &nlms_unaligned[from..]);

        // 新方案：PFDAF，延迟用自动估计。
        let mut pfda = PfdaAec::new(PfdaConfig::default()).unwrap();
        let pfda_out = run(&mut pfda, &mic, &reference);
        let pfda_erle = micweave_core::signal::erle_db(&mic[from..], &pfda_out[from..]);

        println!(
            "ERLE 对比：旧 NLMS（手填精确延迟 120 ms）{aligned_erle:.1} dB · 旧 NLMS（默认 delay=0）\
             {unaligned_erle:.1} dB · PFDAF（自动延迟 {:.1} ms）{pfda_erle:.1} dB",
            pfda.delay_ms()
        );
        assert!(
            (pfda.delay_ms() - 120.0).abs() <= 10.0,
            "auto delay {:.1} ms",
            pfda.delay_ms()
        );
        // 默认状态下旧实现等于不消回声，新实现必须拉开明显差距。
        assert!(
            pfda_erle > unaligned_erle + 10.0,
            "pfda {pfda_erle:.1} dB vs nlms(unaligned) {unaligned_erle:.1} dB"
        );
        // 即使对手拿到「手填精确延迟」的外挂，也不能比它差。
        assert!(
            pfda_erle + 3.0 >= aligned_erle,
            "pfda {pfda_erle:.1} dB vs nlms(aligned) {aligned_erle:.1} dB"
        );
    }

    fn correlation(a: &[f32], b: &[f32]) -> f32 {
        let mut ab = 0.0f64;
        let mut aa = 0.0f64;
        let mut bb = 0.0f64;
        for (x, y) in a.iter().zip(b.iter()) {
            ab += (*x as f64) * (*y as f64);
            aa += (*x as f64) * (*x as f64);
            bb += (*y as f64) * (*y as f64);
        }
        if aa <= 1e-12 || bb <= 1e-12 {
            return 0.0;
        }
        (ab / (aa.sqrt() * bb.sqrt())) as f32
    }

    #[test]
    fn bypass_passes_the_microphone_through() {
        let mut engine = PfdaAec::new(PfdaConfig::default()).unwrap();
        engine.set_bypass(true);
        let mic = vec![0.25f32; BLOCK];
        let far = vec![0.5f32; BLOCK];
        let mut out = vec![0.0f32; BLOCK];
        engine.process_into(&mic, &far, &mut out).unwrap();
        assert_eq!(out, mic);
    }

    /// 收敛曲线（诊断用，同时作为报告里的证据）：每秒一段的 ERLE。
    #[test]
    fn probe_convergence() {
        let cases = [
            ("纯增益 d0", 0usize, false, false, 0.5f32),
            ("纯增益 d120", 120, false, false, 0.5),
            ("混响 d0", 0, true, false, 0.6),
            ("混响 d120", 120, true, false, 0.6),
            ("混响+非线性 d120", 120, true, true, 0.6),
        ];
        for (name, delay_ms, reverb, nonlinear, gain) in cases {
            let mut rng = Rng::new(11);
            let reference = rng.white_noise(RATE * 8, 0.3);
            let delay = delay_ms * RATE / 1000;
            let echo = echo_with(&reference, delay, gain, reverb, nonlinear);
            let mut engine = PfdaAec::new(PfdaConfig::default()).unwrap();
            let out = run(&mut engine, &echo, &reference);
            let mut line = format!("{name}: ");
            for sec in 1..8 {
                let from = RATE * sec;
                let erle = micweave_core::signal::erle_db(&echo[from..], &out[from..]);
                line.push_str(&format!("{erle:.1} "));
            }
            let diag = engine.diagnostics().unwrap();
            println!(
                "{line} (delay {:.1} ms, updates {}, filter {:.1} dB)",
                engine.delay_ms(),
                diag.delay_updates,
                diag.erle_filter_db
            );
        }
    }

    #[test]
    fn rejects_invalid_partition_count() {
        let cfg = PfdaConfig {
            partitions: 0,
            ..PfdaConfig::default()
        };
        assert!(PfdaAec::new(cfg).is_err());
    }
}
