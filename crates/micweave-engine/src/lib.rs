//! MicWeave session engine.
//!
//! Builds and drives the realtime audio pipeline (multi-source × multi-destination graph),
//! adapts device formats to the session format and bridges audio over Opus/UDP. The CLI and
//! the C ABI bridge (`micweave-ffi`) are both thin front-ends over this crate.

pub mod calibrate;
pub mod io_adapter;
pub mod linktest;
pub mod network;
pub mod session;

pub use calibrate::{
    chirp_probe, measure_delay, run_calibration, run_remote_calibration, CalibrationOptions,
    CalibrationReport, CalibrationRound, InboundTap, CALIBRATION_RATE,
};
pub use io_adapter::{ResamplingSink, ResamplingSource};
pub use linktest::{
    decode_probe, encode_probe, LinkTestOptions, LinkTestRecorder, LinkTestSender, LinkTestStatus,
    LinkTestSummary,
};
pub use network::{
    spawn_network_bridge, ClientId, ClientSnapshot, InboundPacket, NetworkBridge, OutboundAudio,
    OutboundSender, SERVER_PEER,
};
pub use session::{
    run_session, AecStatus, ClientStatus, ForwardEdge, NetworkStatus, RouteReport, SessionControl,
    SessionHandle, SessionOptions, SessionReport, StatusFile,
};
