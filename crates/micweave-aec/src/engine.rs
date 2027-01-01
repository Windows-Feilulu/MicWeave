//! Common interface for echo cancellation engines.

use micweave_core::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// Official LocalVQE GGML engine on CPU.
    LocalVqeCpu,
    /// Official LocalVQE GGML engine with CUDA offload.
    LocalVqeCuda,
    /// Built-in pure-Rust NLMS adaptive filter (legacy engine, kept as the safety fallback).
    Nlms,
    /// Built-in partitioned-block frequency-domain adaptive filter with automatic reference
    /// alignment (the default engine).
    Pfda,
}

impl Backend {
    pub fn as_str(&self) -> &'static str {
        match self {
            Backend::LocalVqeCpu => "localvqe-cpu",
            Backend::LocalVqeCuda => "localvqe-cuda",
            Backend::Nlms => "nlms-cpu",
            Backend::Pfda => "pfda-cpu",
        }
    }
}

/// 引擎级回声诊断快照：给「AEC 自检」报告用的原始数据。
///
/// 这些量必须由引擎自己给出（只有它知道滤波器阶数、自适应延迟、残余回声估计），
/// 会话层只负责搬进状态文件。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AecDiagnostics {
    /// 自适应估计出的参考-麦克风时间差（毫秒，正数 = 麦克风滞后）。
    pub estimated_delay_ms: f32,
    /// 延迟估计的清晰度（主峰/次峰，0..=1）。
    pub delay_confidence: f32,
    /// 延迟估计的 PHAT 主峰高度（0..=1）。
    pub delay_peak: f32,
    /// 主峰 lag 上麦克风与参考的归一化互相关（0..=1）。
    ///
    /// 第二条采信证据：连续强回放时 [`Self::delay_confidence`] 会被次峰抹平到 0.5 以下，
    /// 但这条互相关依然接近 1（回声就是参考的线性副本），因此可以单独支撑采信。
    pub delay_correlation: f32,
    /// 采信过多少次延迟估计（含因为小于滞回阈值而没有真正改写的），与尝试估计的次数。
    ///
    /// `delay_updates` 只统计「真的改写了延迟」，用它算采信率会误判：延迟本来就对时
    /// 每次采信都会因为滞回被跳过，看着像「一次都没采信」。
    pub delay_accepts: u64,
    pub delay_updates: u64,
    pub delay_searches: u64,
    /// 每块 ERLE 的最近若干点（dB），用于画曲线。
    pub erle_curve_db: Vec<f32>,
    /// 只算线性滤波器（不含残余抑制）的抑制量。
    pub erle_filter_db: f32,
    /// 双讲块占比（0..=1）。
    pub double_talk_ratio: f64,
    /// 远端参考削波样本占比（0..=1）：非线性失真的直接指标。
    pub far_clip_ratio: f64,
    /// 麦克风与回声估计的相干度（0..=1）。
    pub coherence: f32,
    /// 麦克风噪声底法在线估计的「理论 ERLE 上限」（dB）：回声在场帧的平均功率与最近
    /// 最安静一帧的功率之比。消到噪声底以下既听不出来也没有意义，所以它就是**这份采集
    /// 条件下能给的最大消回量**。0 = 样本还不够，尚未估计出来。
    pub headroom_db: f32,
    /// 已达占比：`ERLE 均值 / headroom_db`。1.0 = 已经吃满物理上限，继续调算法没有收益；
    /// 大于 1 说明噪声底被残余抑制/安静帧低估（残余抑制能压到噪声底以下，但那是「压掉」
    /// 而不是「消掉」）。
    pub headroom_achieved: f32,
    /// 分区块数 / 覆盖的回声尾巴 / 块长（毫秒）。
    pub partitions: usize,
    pub tail_ms: f32,
    pub frame_ms: f32,
}

/// Frame-based echo canceller. All engines process exactly `hop_size` samples of 16 kHz mono
/// audio per call and may return a residual of the same length.
pub trait AecEngine: Send {
    fn name(&self) -> &str;
    fn backend(&self) -> Backend;
    fn sample_rate(&self) -> u32;
    fn hop_size(&self) -> usize;
    /// Algorithmic delay of the engine, in samples at `sample_rate`.
    fn latency_samples(&self) -> usize;
    /// Process one hop: `mic` (near-end microphone) and `far_end` (speaker reference) are the
    /// same length (`hop_size`); the echo-cancelled result is written to `out`.
    fn process_into(&mut self, mic: &[f32], far_end: &[f32], out: &mut [f32]) -> Result<()>;
    fn reset(&mut self);
    fn is_bypassed(&self) -> bool;
    fn set_bypass(&mut self, bypassed: bool);
    /// Runtime echo-return-loss-enhancement estimate in dB, when the engine tracks one.
    /// Reported in the session status so operators can see whether the canceller converged.
    fn erle_db(&self) -> Option<f32> {
        None
    }
    /// 引擎级回声诊断快照（`None` = 该引擎不提供）。
    fn diagnostics(&self) -> Option<AecDiagnostics> {
        None
    }
}
