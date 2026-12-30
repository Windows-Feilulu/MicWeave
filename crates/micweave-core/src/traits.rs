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
}

/// A push-based audio consumer (speaker, virtual microphone, network sender, null sink).
pub trait AudioSink: Send {
    fn name(&self) -> &str;
    fn format(&self) -> AudioFormat;
    /// Consume interleaved samples. Returns the number accepted.
    fn write(&mut self, input: &[f32]) -> Result<usize>;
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
}
