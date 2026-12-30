//! MicWeave core: shared types, realtime-safe primitives and configuration.

pub mod allocation;
pub mod config;
pub mod drift;
pub mod error;
pub mod latency;
pub mod resample;
pub mod ringbuf;
pub mod route;
pub mod signal;
pub mod traits;
pub mod types;

pub use config::{
    AecBackend, AecConfig, Config, EndpointConfig, ProcessingConfig, RouteConfig, SessionConfig,
    TransportConfig, TransportRole,
};
pub use drift::DriftCompensator;
pub use error::{Error, Result};
pub use latency::{LatencyBudget, LatencyStats, LatencyTracker};
pub use resample::{resample_offline, SincResampler};
pub use ringbuf::{ring_buffer, RingConsumer, RingProducer};
pub use route::{config_from_presets, RoutePreset};
pub use traits::{AudioSink, AudioSource, ProcessingStage};
pub use types::{
    AudioFormat, Capabilities, Os, StreamId, VirtualMicSupport, AEC_HOP, AEC_LATENCY_MS,
    AEC_SAMPLE_RATE, FRAME_MS, TRANSPORT_SAMPLE_RATE,
};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
