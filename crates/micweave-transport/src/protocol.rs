//! MicWeave UDP wire protocol (version 1).
//!
//! ```text
//!  0      1      2        4              12     19     20
//! ┌──────┬──────┬──────┬──────┬──────────┬─────┬──────┬───────────┐
//! │ magic│ ver  │stream│ seq  │ timestamp│ type│ len  │ payload   │
//! │ 1B   │ 1B   │ 2B   │ 4B   │ 8B       │ 1B  │ 2B   │ 0..1400B  │
//! └──────┴──────┴──────┴──────┴──────────┴─────┴──────┴───────────┘
//! ```
//!
//! All multi-byte fields are big-endian. `timestamp` is a 48 kHz sample counter (the Opus
//! transport clock) and is not related to wall-clock time.

use micweave_core::{Error, Result};
use std::fmt;

pub const PROTOCOL_MAGIC: u8 = 0x4D; // 'M'
pub const PROTOCOL_VERSION: u8 = 1;
pub const HEADER_LEN: usize = 19;
pub const MAX_PAYLOAD_LEN: usize = 1400;

/// Byte offsets of header fields.
pub mod offsets {
    pub const MAGIC: usize = 0;
    pub const VERSION: usize = 1;
    pub const STREAM_ID: usize = 2;
    pub const SEQ: usize = 4;
    pub const TIMESTAMP: usize = 8;
    pub const FRAME_TYPE: usize = 16;
    pub const PAYLOAD_LEN: usize = 17;
    pub const END: usize = 19;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameType {
    /// Raw PCM payload (diagnostics / low-latency local links).
    Pcm = 0,
    /// Opus-compressed 20 ms frame.
    Opus = 1,
    /// Keep-alive with empty payload.
    Keepalive = 2,
    /// Connection request carrying a nonce and optional HMAC proof.
    Hello = 3,
    /// Connection accepted echoing the nonce and optional HMAC proof.
    HelloAck = 4,
    /// Graceful disconnect.
    Bye = 5,
    /// Control/error message (UTF-8 text payload).
    Control = 6,
    /// 通讯数据测试（链路探测）包：发送端按节奏发，接收端记录到达时间做丢包/抖动/时钟分析。
    Test = 7,
}

impl FrameType {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            0 => Ok(FrameType::Pcm),
            1 => Ok(FrameType::Opus),
            2 => Ok(FrameType::Keepalive),
            3 => Ok(FrameType::Hello),
            4 => Ok(FrameType::HelloAck),
            5 => Ok(FrameType::Bye),
            6 => Ok(FrameType::Control),
            7 => Ok(FrameType::Test),
            other => Err(Error::Transport(format!("unknown frame type {other}"))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacketHeader {
    pub version: u8,
    pub stream_id: u16,
    pub seq: u32,
    pub timestamp: u64,
    pub frame_type: FrameType,
    pub payload_len: u16,
}

impl PacketHeader {
    pub fn new(
        stream_id: u16,
        seq: u32,
        timestamp: u64,
        frame_type: FrameType,
        payload_len: usize,
    ) -> Result<Self> {
        if payload_len > MAX_PAYLOAD_LEN {
            return Err(Error::Transport(format!(
                "payload length {payload_len} exceeds maximum {MAX_PAYLOAD_LEN}"
            )));
        }
        Ok(Self {
            version: PROTOCOL_VERSION,
            stream_id,
            seq,
            timestamp,
            frame_type,
            payload_len: payload_len as u16,
        })
    }

    /// Encode header + payload into a fresh buffer.
    pub fn encode(&self, payload: &[u8]) -> Result<Vec<u8>> {
        if payload.len() != self.payload_len as usize {
            return Err(Error::Transport("payload length mismatch".into()));
        }
        let mut out = vec![0u8; HEADER_LEN + payload.len()];
        let n = self.encode_into(payload, &mut out)?;
        out.truncate(n);
        Ok(out)
    }

    /// Encode header + payload into `out`, returning bytes written.
    pub fn encode_into(&self, payload: &[u8], out: &mut [u8]) -> Result<usize> {
        if payload.len() != self.payload_len as usize {
            return Err(Error::Transport("payload length mismatch".into()));
        }
        let total = HEADER_LEN + payload.len();
        if out.len() < total {
            return Err(Error::Transport("output buffer too small".into()));
        }
        out[offsets::MAGIC] = PROTOCOL_MAGIC;
        out[offsets::VERSION] = self.version;
        out[offsets::STREAM_ID..offsets::STREAM_ID + 2]
            .copy_from_slice(&self.stream_id.to_be_bytes());
        out[offsets::SEQ..offsets::SEQ + 4].copy_from_slice(&self.seq.to_be_bytes());
        out[offsets::TIMESTAMP..offsets::TIMESTAMP + 8]
            .copy_from_slice(&self.timestamp.to_be_bytes());
        out[offsets::FRAME_TYPE] = self.frame_type as u8;
        out[offsets::PAYLOAD_LEN..offsets::PAYLOAD_LEN + 2]
            .copy_from_slice(&(payload.len() as u16).to_be_bytes());
        out[HEADER_LEN..total].copy_from_slice(payload);
        Ok(total)
    }

    pub fn decode(buf: &[u8]) -> Result<(Self, &[u8])> {
        if buf.len() < HEADER_LEN {
            return Err(Error::Transport(format!(
                "datagram too short: {} < {HEADER_LEN}",
                buf.len()
            )));
        }
        if buf[offsets::MAGIC] != PROTOCOL_MAGIC {
            return Err(Error::Transport("bad protocol magic".into()));
        }
        let version = buf[offsets::VERSION];
        if version != PROTOCOL_VERSION {
            return Err(Error::Transport(format!(
                "unsupported protocol version {version}"
            )));
        }
        let stream_id = u16::from_be_bytes([buf[offsets::STREAM_ID], buf[offsets::STREAM_ID + 1]]);
        let seq = u32::from_be_bytes([
            buf[offsets::SEQ],
            buf[offsets::SEQ + 1],
            buf[offsets::SEQ + 2],
            buf[offsets::SEQ + 3],
        ]);
        let timestamp = u64::from_be_bytes([
            buf[offsets::TIMESTAMP],
            buf[offsets::TIMESTAMP + 1],
            buf[offsets::TIMESTAMP + 2],
            buf[offsets::TIMESTAMP + 3],
            buf[offsets::TIMESTAMP + 4],
            buf[offsets::TIMESTAMP + 5],
            buf[offsets::TIMESTAMP + 6],
            buf[offsets::TIMESTAMP + 7],
        ]);
        let frame_type = FrameType::from_u8(buf[offsets::FRAME_TYPE])?;
        let payload_len =
            u16::from_be_bytes([buf[offsets::PAYLOAD_LEN], buf[offsets::PAYLOAD_LEN + 1]]);
        if payload_len as usize > MAX_PAYLOAD_LEN {
            return Err(Error::Transport(format!(
                "declared payload {payload_len} exceeds maximum"
            )));
        }
        if buf.len() != HEADER_LEN + payload_len as usize {
            return Err(Error::Transport(format!(
                "datagram length {} does not match header ({} + {payload_len})",
                buf.len(),
                HEADER_LEN
            )));
        }
        let header = Self {
            version,
            stream_id,
            seq,
            timestamp,
            frame_type,
            payload_len,
        };
        Ok((header, &buf[HEADER_LEN..]))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    pub header: PacketHeader,
    pub payload: Vec<u8>,
}

impl Packet {
    pub fn new(
        stream_id: u16,
        seq: u32,
        timestamp: u64,
        frame_type: FrameType,
        payload: Vec<u8>,
    ) -> Result<Self> {
        let header = PacketHeader::new(stream_id, seq, timestamp, frame_type, payload.len())?;
        Ok(Self { header, payload })
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        self.header.encode(&self.payload)
    }

    pub fn decode(buf: &[u8]) -> Result<Self> {
        let (header, payload) = PacketHeader::decode(buf)?;
        Ok(Self {
            header,
            payload: payload.to_vec(),
        })
    }

    pub fn keepalive(stream_id: u16, seq: u32, timestamp: u64) -> Self {
        Self {
            header: PacketHeader {
                version: PROTOCOL_VERSION,
                stream_id,
                seq,
                timestamp,
                frame_type: FrameType::Keepalive,
                payload_len: 0,
            },
            payload: Vec::new(),
        }
    }

    pub fn bye(stream_id: u16) -> Self {
        Self {
            header: PacketHeader {
                version: PROTOCOL_VERSION,
                stream_id,
                seq: 0,
                timestamp: 0,
                frame_type: FrameType::Bye,
                payload_len: 0,
            },
            payload: Vec::new(),
        }
    }
}

impl fmt::Display for PacketHeader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "v{} stream={} seq={} ts={} type={:?} len={}",
            self.version,
            self.stream_id,
            self.seq,
            self.timestamp,
            self.frame_type,
            self.payload_len
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_layout_is_documented_and_stable() {
        assert_eq!(HEADER_LEN, 19);
        assert_eq!(offsets::FRAME_TYPE, 16);
        assert_eq!(offsets::PAYLOAD_LEN, 17);
        assert_eq!(offsets::END, 19);
    }

    #[test]
    fn roundtrip_opus_packet() {
        let payload = vec![0xAA; 160];
        let pkt = Packet::new(7, 42, 1_234_567_890, FrameType::Opus, payload.clone()).unwrap();
        let bytes = pkt.encode().unwrap();
        assert_eq!(bytes.len(), HEADER_LEN + 160);
        // Spot-check wire layout.
        assert_eq!(bytes[0], PROTOCOL_MAGIC);
        assert_eq!(bytes[1], PROTOCOL_VERSION);
        assert_eq!(&bytes[2..4], &7u16.to_be_bytes());
        assert_eq!(&bytes[4..8], &42u32.to_be_bytes());
        assert_eq!(bytes[16], FrameType::Opus as u8);
        assert_eq!(&bytes[17..19], &160u16.to_be_bytes());
        let decoded = Packet::decode(&bytes).unwrap();
        assert_eq!(decoded, pkt);
    }

    #[test]
    fn rejects_bad_magic_version_and_truncation() {
        let pkt = Packet::keepalive(1, 1, 1);
        let mut bytes = pkt.encode().unwrap();
        bytes[0] ^= 0xFF;
        assert!(Packet::decode(&bytes).is_err());
        let mut bytes = pkt.encode().unwrap();
        bytes[1] = 99;
        assert!(Packet::decode(&bytes).is_err());
        let bytes = pkt.encode().unwrap();
        assert!(Packet::decode(&bytes[..HEADER_LEN - 1]).is_err());
        let mut bytes = pkt.encode().unwrap();
        bytes.push(0);
        assert!(Packet::decode(&bytes).is_err());
        // Declared payload length larger than the datagram.
        let with_payload = Packet::new(1, 0, 0, FrameType::Opus, vec![0u8; 4]).unwrap();
        let mut bytes = with_payload.encode().unwrap();
        bytes[offsets::PAYLOAD_LEN] = 0xFF;
        bytes[offsets::PAYLOAD_LEN + 1] = 0xFF;
        assert!(Packet::decode(&bytes).is_err());
    }

    #[test]
    fn payload_limit_enforced() {
        let too_big = vec![0u8; MAX_PAYLOAD_LEN + 1];
        assert!(Packet::new(1, 0, 0, FrameType::Opus, too_big).is_err());
    }

    #[test]
    fn all_frame_types_roundtrip() {
        for v in 0..=7u8 {
            let t = FrameType::from_u8(v).unwrap();
            let pkt = Packet::new(1, 0, 0, t, vec![1, 2, 3]).unwrap();
            let dec = Packet::decode(&pkt.encode().unwrap()).unwrap();
            assert_eq!(dec.header.frame_type, t);
        }
        assert!(FrameType::from_u8(8).is_err());
    }
}
