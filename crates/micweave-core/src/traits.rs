use crate::types::AudioFormat;
use crate::Result;

/// A pull-based audio producer (microphone, system loopback, test tone, network receiver).
///
/// `read` fills `out` with interleaved samples and returns how many samples were written.
/// Implementations used on audio threads must not allocate, block or panic.
pub trait AudioSource: Send {
    fn name(&self) -> &str;
    fn format(&self) -> AudioFormat;
    /// Fill `out` with up to `out.len()` interleaved samples. Returns the number written.
    fn read(&mut self, out: &mut [f32]) -> Result<usize>;
    /// Number of samples currently buffered and immediately readable.
    fn buffered_samples(&self) -> usize {
        0
    }
    /// 设备侧已经丢弃的样本数（采集环形缓冲满、回调扑空等）。
    ///
    /// 管线诊断用它区分「设备没给数据」和「给了但没人取」：前者是驱动/回调问题，
    /// 后者说明会话线程被卡住了。
    fn overflow_samples(&self) -> u64 {
        0
    }
    /// 设备/宿主报告的错误次数（流错误、回调错误）。
    fn error_count(&self) -> u64 {
        0
    }
}

/// A push-based audio consumer (speaker, virtual microphone, network sender, null sink).
pub trait AudioSink: Send {
    fn name(&self) -> &str;
    fn format(&self) -> AudioFormat;
    /// Consume interleaved samples. Returns the number accepted.
    fn write(&mut self, input: &[f32]) -> Result<usize>;
    /// 播放侧缓冲里还没被硬件取走的样本数。
    fn buffered_samples(&self) -> usize {
        0
    }
    /// 播放侧缓冲深度（毫秒）。
    ///
    /// 默认按 [`Self::format`] 换算，**设备层必须按真实设备格式覆盖**：`buffered_samples`
    /// 数的是设备侧的交错样本（设备采样率 × 设备声道），而 `format()` 报的是会话格式。
    /// 两者不同时（手机 48 kHz 立体声设 vs 16 kHz 单声道会话，或 2 倍升采样）直接换算
    /// 会把 55 ms 的缓冲报成 110 ms，诊断据此判「缓冲很深还欠载」，结论就全错了。
    fn buffered_ms(&self) -> f64 {
        let format = self.format();
        let per_ms = format.sample_rate as usize * format.channels as usize;
        if per_ms == 0 {
            0.0
        } else {
            self.buffered_samples() as f64 * 1000.0 / per_ms as f64
        }
    }
    /// 硬件回调因缓冲为空而补静音的次数（欠载）。
    fn underrun_count(&self) -> u64 {
        0
    }
    /// 设备/宿主报告的错误次数。
    fn error_count(&self) -> u64 {
        0
    }
}

/// An in-place processing stage operating on interleaved f32 samples.
///
/// In-place operation lets the realtime pipeline stay allocation-free: buffers are owned
/// by the caller and are preallocated before the audio stream starts.
pub trait ProcessingStage: Send {
    fn name(&self) -> &str;
    /// Process `buf` in place. The buffer format is guaranteed by the caller.
    fn process(&mut self, buf: &mut [f32], format: &AudioFormat) -> Result<()>;
    /// Clear internal state (echo tails, filter history) when a stream restarts.
    fn reset(&mut self);
    /// Feed a far-end reference block (speaker playback) to stages that use it (AEC).
    /// Stages that do not need a reference ignore this call.
    fn feed_reference(&mut self, _far_end: &[f32]) -> Result<()> {
        Ok(())
    }
    /// Whether the stage is currently bypassed.
    fn is_bypassed(&self) -> bool {
        false
    }
    fn set_bypass(&mut self, bypassed: bool);

    /// 运行时改远端参考延迟（毫秒）。每个客户端的回声路径不同，切换客户端时调用。
    /// 不需要参考的 stage 忽略这个调用。
    fn set_reference_delay_ms(&mut self, _ms: f64) -> Result<()> {
        Ok(())
    }
}
