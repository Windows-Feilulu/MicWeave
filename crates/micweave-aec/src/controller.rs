//! Engine selection and runtime degradation.
//!
//! * 默认引擎是内置 PFDAF（[`crate::pfda`]）：分区块频域自适应滤波 + 自动参考对齐 +
//!   残余回声抑制，纯 CPU 就能跑满实时，因此**没有** CPU/GPU 后端选择。
//! * 只有显式配置了 LocalVQE 模型（`aec.model_path`）时才加载神经网络引擎；那时才用
//!   `aec.backend` 决定 CPU / CUDA，加载失败自动退回 CPU，再失败退回 NLMS。
//! * 运行期保护：连续多个 hop 超出实时预算、或引擎报错，控制器自动切到 NLMS 兜底，
//!   音频流不中断。

use crate::engine::{AecDiagnostics, AecEngine, Backend};
use crate::localvqe::LocalVqeEngine;
use crate::nlms::{NlmsAec, NlmsConfig};
use crate::pfda::{PfdaAec, PfdaConfig};
use micweave_core::{AecBackend, AecConfig, AudioFormat, Error, Result};
use std::time::Instant;

/// Realtime budget for a single 16 ms hop, leaving headroom for resampling and transport.
pub const DEFAULT_FRAME_BUDGET_MS: f64 = 12.0;

pub struct AecController {
    primary: Box<dyn AecEngine>,
    fallback: NlmsAec,
    using_fallback: bool,
    frame_budget_ms: f64,
    slow_streak: u32,
    switch_threshold: u32,
    fallback_switches: u32,
    fallback_reason: Option<String>,
    bypassed: bool,
    frames: u64,
}

impl AecController {
    pub fn new(primary: Box<dyn AecEngine>, fallback: NlmsAec, frame_budget_ms: f64) -> Self {
        Self {
            primary,
            fallback,
            using_fallback: false,
            frame_budget_ms,
            slow_streak: 0,
            switch_threshold: 5,
            fallback_switches: 0,
            fallback_reason: None,
            bypassed: false,
            frames: 0,
        }
    }

    pub fn is_using_fallback(&self) -> bool {
        self.using_fallback
    }

    pub fn fallback_switches(&self) -> u32 {
        self.fallback_switches
    }

    pub fn fallback_reason(&self) -> Option<&str> {
        self.fallback_reason.as_deref()
    }

    pub fn frames_processed(&self) -> u64 {
        self.frames
    }

    fn switch_to_fallback(&mut self, reason: impl Into<String>) {
        let reason = reason.into();
        tracing::warn!(reason = %reason, "switching AEC engine to NLMS fallback");
        self.using_fallback = true;
        self.fallback_switches += 1;
        self.fallback_reason = Some(reason);
    }

    fn run_fallback(&mut self, mic: &[f32], far_end: &[f32], out: &mut [f32]) -> Result<()> {
        self.fallback.set_bypass(self.bypassed);
        self.fallback.process_into(mic, far_end, out)
    }
}

impl AecEngine for AecController {
    fn name(&self) -> &str {
        "aec-controller"
    }

    fn backend(&self) -> Backend {
        if self.using_fallback {
            Backend::Nlms
        } else {
            self.primary.backend()
        }
    }

    fn sample_rate(&self) -> u32 {
        self.primary.sample_rate()
    }

    fn hop_size(&self) -> usize {
        self.primary.hop_size()
    }

    fn latency_samples(&self) -> usize {
        self.primary.latency_samples()
    }

    fn process_into(&mut self, mic: &[f32], far_end: &[f32], out: &mut [f32]) -> Result<()> {
        if self.using_fallback {
            self.run_fallback(mic, far_end, out)?;
            self.frames += 1;
            return Ok(());
        }
        let started = Instant::now();
        let result = self.primary.process_into(mic, far_end, out);
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        match result {
            Ok(()) => {
                if elapsed_ms > self.frame_budget_ms {
                    self.slow_streak += 1;
                    if self.slow_streak >= self.switch_threshold {
                        self.switch_to_fallback(format!(
                            "{} exceeded budget ({elapsed_ms:.1} ms > {:.1} ms) for {} hops",
                            self.primary.name(),
                            self.frame_budget_ms,
                            self.slow_streak
                        ));
                        // Re-run this hop on the fallback so the switch is seamless.
                        self.run_fallback(mic, far_end, out)?;
                    }
                } else {
                    self.slow_streak = 0;
                }
                self.frames += 1;
                Ok(())
            }
            Err(e) => {
                self.switch_to_fallback(format!("{} failed: {e}", self.primary.name()));
                self.run_fallback(mic, far_end, out)?;
                self.frames += 1;
                Ok(())
            }
        }
    }

    fn reset(&mut self) {
        self.primary.reset();
        self.fallback.reset();
        self.slow_streak = 0;
    }

    fn is_bypassed(&self) -> bool {
        self.bypassed
    }

    fn set_bypass(&mut self, bypassed: bool) {
        self.bypassed = bypassed;
        self.primary.set_bypass(bypassed);
        self.fallback.set_bypass(bypassed);
    }

    fn erle_db(&self) -> Option<f32> {
        if self.using_fallback {
            self.fallback.erle_db()
        } else {
            self.primary.erle_db()
        }
    }

    fn diagnostics(&self) -> Option<AecDiagnostics> {
        if self.using_fallback {
            self.fallback.diagnostics()
        } else {
            self.primary.diagnostics()
        }
    }
}

/// 创建 AEC 引擎。
///
/// 默认（也是常规情况下唯一）引擎是内置 PFDAF：它自己估计参考-麦克风时间差、覆盖
/// 192 ms 回声尾巴、对非线性残留做频域抑制，纯 CPU 负载远低于一帧预算，所以不需要
/// 后端选择。`aec.delay_ms` 只作为第一次自动估计之前的起点（覆盖/后备），不是必须
/// 维护的配置。
pub fn create_engine(cfg: &AecConfig) -> Result<Box<dyn AecEngine>> {
    let fallback_config = NlmsConfig::default();
    let Some(model_path) = cfg.model_path.as_deref() else {
        tracing::info!("using built-in PFDAF echo canceller (auto reference alignment, pure CPU)");
        let pfda = PfdaConfig {
            initial_delay_ms: cfg.delay_ms as f32,
            ..PfdaConfig::default()
        };
        return Ok(Box::new(PfdaAec::new(pfda)?));
    };
    let model_path = std::path::Path::new(model_path);
    let preferred = match cfg.backend {
        AecBackend::Cuda => Backend::LocalVqeCuda,
        AecBackend::Cpu => Backend::LocalVqeCpu,
    };
    let mut errors = Vec::new();
    for backend in [preferred, Backend::LocalVqeCpu] {
        if errors.iter().any(|(b, _)| *b == backend) {
            continue;
        }
        match LocalVqeEngine::load(model_path, backend) {
            Ok(engine) => {
                let controller = AecController::new(
                    Box::new(engine),
                    NlmsAec::new(fallback_config.clone())?,
                    DEFAULT_FRAME_BUDGET_MS,
                );
                return Ok(Box::new(controller));
            }
            Err(e) => {
                tracing::warn!(
                    backend = backend.as_str(),
                    error = %e,
                    "LocalVQE backend unavailable"
                );
                errors.push((backend, e.to_string()));
            }
        }
    }
    tracing::warn!(
        "LocalVQE unavailable ({:?}); falling back to built-in NLMS echo canceller",
        errors
    );
    Ok(Box::new(NlmsAec::new(fallback_config)?))
}

/// Validate that a session format is supported by the AEC pipeline.
pub fn validate_aec_format(format: &AudioFormat) -> Result<()> {
    if format.channels != 1 {
        return Err(Error::Unsupported(format!(
            "AEC stage currently supports mono sessions (got {} channels)",
            format.channels
        )));
    }
    if !matches!(format.sample_rate, 16_000 | 48_000) {
        return Err(Error::Unsupported(format!(
            "AEC stage supports 16 kHz and 48 kHz sessions (got {})",
            format.sample_rate
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use micweave_core::{AEC_HOP, AEC_SAMPLE_RATE};

    struct SlowEngine;
    impl AecEngine for SlowEngine {
        fn name(&self) -> &str {
            "slow-mock"
        }
        fn backend(&self) -> Backend {
            Backend::LocalVqeCuda
        }
        fn sample_rate(&self) -> u32 {
            16_000
        }
        fn hop_size(&self) -> usize {
            AEC_HOP
        }
        fn latency_samples(&self) -> usize {
            AEC_HOP
        }
        fn process_into(&mut self, mic: &[f32], _far: &[f32], out: &mut [f32]) -> Result<()> {
            std::thread::sleep(std::time::Duration::from_millis(25));
            out.copy_from_slice(mic);
            Ok(())
        }
        fn reset(&mut self) {}
        fn is_bypassed(&self) -> bool {
            false
        }
        fn set_bypass(&mut self, _: bool) {}
    }

    struct FailingEngine;
    impl AecEngine for FailingEngine {
        fn name(&self) -> &str {
            "failing-mock"
        }
        fn backend(&self) -> Backend {
            Backend::LocalVqeCpu
        }
        fn sample_rate(&self) -> u32 {
            16_000
        }
        fn hop_size(&self) -> usize {
            AEC_HOP
        }
        fn latency_samples(&self) -> usize {
            AEC_HOP
        }
        fn process_into(&mut self, _mic: &[f32], _far: &[f32], _out: &mut [f32]) -> Result<()> {
            Err(Error::Aec("simulated inference failure".into()))
        }
        fn reset(&mut self) {}
        fn is_bypassed(&self) -> bool {
            false
        }
        fn set_bypass(&mut self, _: bool) {}
    }

    fn run(controller: &mut AecController, hops: usize) {
        let mic = [0.1f32; AEC_HOP];
        let far = [0.2f32; AEC_HOP];
        let mut out = [0.0f32; AEC_HOP];
        for _ in 0..hops {
            controller.process_into(&mic, &far, &mut out).unwrap();
        }
    }

    #[test]
    fn slow_primary_switches_to_fallback_after_threshold() {
        let mut c = AecController::new(
            Box::new(SlowEngine),
            NlmsAec::new(NlmsConfig::default()).unwrap(),
            5.0,
        );
        run(&mut c, 2);
        assert!(!c.is_using_fallback());
        run(&mut c, 3);
        assert!(c.is_using_fallback());
        assert_eq!(c.backend(), Backend::Nlms);
        assert!(c.fallback_reason().unwrap().contains("exceeded budget"));
        // Fallback keeps producing output.
        run(&mut c, 3);
        assert!(c.frames_processed() == 8);
    }

    #[test]
    fn engine_error_switches_immediately() {
        let mut c = AecController::new(
            Box::new(FailingEngine),
            NlmsAec::new(NlmsConfig::default()).unwrap(),
            5.0,
        );
        run(&mut c, 1);
        assert!(c.is_using_fallback());
        assert_eq!(c.fallback_switches(), 1);
        assert!(c.fallback_reason().unwrap().contains("failed"));
    }

    #[test]
    fn missing_model_falls_back_to_nlms() {
        let cfg = AecConfig {
            enabled: true,
            backend: AecBackend::Cuda,
            model_path: Some("C:/nonexistent/localvqe".into()),
            bypass: false,
            use_loopback_reference: true,
            delay_ms: 0.0,
        };
        let engine = create_engine(&cfg).unwrap();
        assert_eq!(engine.backend(), Backend::Nlms);
    }

    /// 默认配置必须落到 PFDAF：这是唯一需要引擎能力的路径（自动对齐 + 长尾巴）。
    #[test]
    fn default_config_uses_pfda_engine() {
        let engine = create_engine(&AecConfig::default()).unwrap();
        assert_eq!(engine.backend(), Backend::Pfda);
        assert_eq!(engine.backend().as_str(), "pfda-cpu");
        assert_eq!(engine.hop_size(), 256);
        assert_eq!(engine.sample_rate(), AEC_SAMPLE_RATE);
        let diag = engine.diagnostics().expect("pfda must report diagnostics");
        assert!(diag.tail_ms >= 150.0, "tail {} ms", diag.tail_ms);
        assert!(diag.partitions > 0);
    }

    /// 手填的 `aec.delay_ms` 只作为第一次自动估计的起点，必须原样交给引擎。
    #[test]
    fn configured_delay_seeds_the_engine() {
        let cfg = AecConfig {
            enabled: true,
            delay_ms: 120.0,
            ..AecConfig::default()
        };
        let engine = create_engine(&cfg).unwrap();
        let diag = engine.diagnostics().unwrap();
        assert!((diag.estimated_delay_ms - 120.0).abs() < 1.0);
    }

    #[test]
    fn stereo_and_44k_formats_rejected() {
        assert!(validate_aec_format(&AudioFormat::new(48_000, 2)).is_err());
        assert!(validate_aec_format(&AudioFormat::mono(44_100)).is_err());
        assert!(validate_aec_format(&AudioFormat::mono(48_000)).is_ok());
        assert!(validate_aec_format(&AudioFormat::mono(16_000)).is_ok());
    }
}
