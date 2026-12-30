//! MicWeave audio I/O: CPAL device discovery, microphone/speaker streams, Windows WASAPI
//! loopback and synthetic test endpoints.

pub mod android;
pub mod devices;
pub mod host;
#[cfg(target_os = "windows")]
pub mod loopback;
pub mod sink;
pub mod source;
pub mod synthetic;

pub use devices::{list_devices, list_input_devices, list_output_devices, DeviceInfo, DeviceKind};
#[cfg(target_os = "windows")]
pub use loopback::WasapiLoopbackSource;
pub use sink::CpalSink;
pub use source::CpalSource;
pub use synthetic::{
    probe_signal, BufferSource, CollectSink, NullSink, PacedSource, SilenceSource, SineSource,
};
