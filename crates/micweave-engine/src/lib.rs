//! MicWeave session engine.
//!
//! Builds and drives the realtime audio pipeline (source → processing chain → sink),
//! adapts device formats to the session format and bridges audio over Opus/UDP. The CLI and
//! the C ABI bridge (`micweave-ffi`) are both thin front-ends over this crate.

pub mod calibrate;
pub mod io_adapter;
pub mod network;
pub mod session;

pub use calibrate::{
    chirp_probe, measure_delay, run_calibration, run_remote_calibration, CalibrationOptions,
    CalibrationReport, CalibrationRound, InboundTap, CALIBRATION_RATE,
};
pub use io_adapter::{ResamplingSink, ResamplingSource};
pub use network::{
    spawn_network_bridge, InboundPacket, NetworkBridge, OutboundAudio, OutboundSender,
};
pub use session::{
    run_session, AecStatus, NetworkStatus, RouteReport, SessionHandle, SessionOptions,
    SessionReport, StatusFile,
};
