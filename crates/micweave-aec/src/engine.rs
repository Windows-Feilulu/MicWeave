//! Common interface for echo cancellation engines.

use micweave_core::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// Official LocalVQE GGML engine on CPU.
    LocalVqeCpu,
    /// Official LocalVQE GGML engine with CUDA offload.
    LocalVqeCuda,
    /// Built-in pure-Rust NLMS adaptive filter (always available).
    Nlms,
}

impl Backend {
    pub fn as_str(&self) -> &'static str {
        match self {
            Backend::LocalVqeCpu => "localvqe-cpu",
            Backend::LocalVqeCuda => "localvqe-cuda",
            Backend::Nlms => "nlms-cpu",
        }
    }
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
}
