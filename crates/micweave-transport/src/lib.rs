//! MicWeave transport layer: binary UDP protocol, Opus codec wrapper, adaptive jitter buffer
//! with FEC/PLC, shared-key pairing and a deterministic network impairment simulator.

pub mod auth;
pub mod codec;
pub mod endpoint;
pub mod jitter;
pub mod netem;
pub mod protocol;
pub mod receiver;

pub use codec::{OpusDecoder, OpusEncoder};
pub use endpoint::UdpEndpoint;
pub use jitter::{JitterBuffer, JitterPacket, JitterStats, PopEvent, PushOutcome};
pub use netem::{run_netem_proxy, Netem, NetemConfig, NetemStats};
pub use protocol::{
    FrameType, Packet, PacketHeader, HEADER_LEN, MAX_PAYLOAD_LEN, PROTOCOL_VERSION,
};
pub use receiver::{DecodeKind, PullResult, ReceiverPipeline, ReceiverStats};
