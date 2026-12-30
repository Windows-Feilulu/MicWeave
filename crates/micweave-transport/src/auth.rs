//! Shared-key pairing handshake.
//!
//! Client sends `Hello{nonce, HMAC(key, "hello"||nonce)}`; the server verifies it and replies
//! `HelloAck{nonce, HMAC(key, "ack"||nonce)}`. Without a shared key the hello only carries a
//! nonce (open pairing). Connections with an invalid proof are rejected before any audio is
//! accepted.

use hmac::{Hmac, Mac};
use micweave_core::{Error, Result};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

pub const NONCE_LEN: usize = 16;
pub const MAC_LEN: usize = 32;
pub const OPEN_PAYLOAD_LEN: usize = NONCE_LEN;
pub const AUTH_PAYLOAD_LEN: usize = NONCE_LEN + MAC_LEN;

const HELLO_LABEL: &[u8] = b"micweave-v1-hello";
const ACK_LABEL: &[u8] = b"micweave-v1-ack";

/// Generate a 16-byte nonce from OS time and process entropy.
pub fn generate_nonce() -> [u8; NONCE_LEN] {
    let mut seed = 0u64;
    if let Ok(d) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        seed ^= d.as_nanos() as u64;
    }
    seed ^= (std::process::id() as u64) << 32;
    seed ^= &seed as *const _ as u64;
    let mut rng = micweave_core::signal::Rng::new(seed | 1);
    let mut nonce = [0u8; NONCE_LEN];
    for chunk in nonce.chunks_mut(8) {
        let v = rng.next_u64();
        chunk.copy_from_slice(&v.to_le_bytes()[..chunk.len()]);
    }
    nonce
}

fn compute_mac(key: &[u8], label: &[u8], nonce: &[u8]) -> [u8; MAC_LEN] {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(label);
    mac.update(nonce);
    let out = mac.finalize().into_bytes();
    let mut buf = [0u8; MAC_LEN];
    buf.copy_from_slice(&out);
    buf
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn hello_payload(key: Option<&[u8]>, nonce: &[u8; NONCE_LEN]) -> Vec<u8> {
    match key {
        Some(k) => {
            let mut out = Vec::with_capacity(AUTH_PAYLOAD_LEN);
            out.extend_from_slice(nonce);
            out.extend_from_slice(&compute_mac(k, HELLO_LABEL, nonce));
            out
        }
        None => nonce.to_vec(),
    }
}

/// Verify a Hello payload and return the client nonce.
pub fn verify_hello(key: Option<&[u8]>, payload: &[u8]) -> Result<[u8; NONCE_LEN]> {
    match key {
        Some(k) => {
            if payload.len() != AUTH_PAYLOAD_LEN {
                return Err(Error::AuthenticationFailed);
            }
            let (nonce, mac) = payload.split_at(NONCE_LEN);
            let expected = compute_mac(k, HELLO_LABEL, nonce);
            if !constant_time_eq(&expected, mac) {
                return Err(Error::AuthenticationFailed);
            }
            let mut out = [0u8; NONCE_LEN];
            out.copy_from_slice(nonce);
            Ok(out)
        }
        None => {
            if payload.len() != OPEN_PAYLOAD_LEN {
                return Err(Error::AuthenticationFailed);
            }
            let mut out = [0u8; NONCE_LEN];
            out.copy_from_slice(payload);
            Ok(out)
        }
    }
}

pub fn ack_payload(key: Option<&[u8]>, nonce: &[u8; NONCE_LEN]) -> Vec<u8> {
    match key {
        Some(k) => {
            let mut out = Vec::with_capacity(AUTH_PAYLOAD_LEN);
            out.extend_from_slice(nonce);
            out.extend_from_slice(&compute_mac(k, ACK_LABEL, nonce));
            out
        }
        None => nonce.to_vec(),
    }
}

/// Verify a HelloAck payload against the nonce we originally sent.
pub fn verify_ack(
    key: Option<&[u8]>,
    payload: &[u8],
    expected_nonce: &[u8; NONCE_LEN],
) -> Result<()> {
    match key {
        Some(k) => {
            if payload.len() != AUTH_PAYLOAD_LEN {
                return Err(Error::AuthenticationFailed);
            }
            let (nonce, mac) = payload.split_at(NONCE_LEN);
            if !constant_time_eq(nonce, expected_nonce) {
                return Err(Error::AuthenticationFailed);
            }
            let expected = compute_mac(k, ACK_LABEL, nonce);
            if !constant_time_eq(&expected, mac) {
                return Err(Error::AuthenticationFailed);
            }
            Ok(())
        }
        None => {
            if payload.len() != OPEN_PAYLOAD_LEN || !constant_time_eq(payload, expected_nonce) {
                return Err(Error::AuthenticationFailed);
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_handshake_roundtrip() {
        let nonce = generate_nonce();
        let payload = hello_payload(None, &nonce);
        assert_eq!(payload.len(), OPEN_PAYLOAD_LEN);
        let got = verify_hello(None, &payload).unwrap();
        assert_eq!(got, nonce);
        let ack = ack_payload(None, &got);
        verify_ack(None, &ack, &nonce).unwrap();
    }

    #[test]
    fn keyed_handshake_roundtrip() {
        let key = b"correct horse battery staple";
        let nonce = generate_nonce();
        let hello = hello_payload(Some(key), &nonce);
        assert_eq!(hello.len(), AUTH_PAYLOAD_LEN);
        let got = verify_hello(Some(key), &hello).unwrap();
        assert_eq!(got, nonce);
        let ack = ack_payload(Some(key), &got);
        verify_ack(Some(key), &ack, &nonce).unwrap();
    }

    #[test]
    fn wrong_key_is_rejected() {
        let nonce = generate_nonce();
        let hello = hello_payload(Some(b"key-one-123"), &nonce);
        assert!(matches!(
            verify_hello(Some(b"key-two-456"), &hello),
            Err(Error::AuthenticationFailed)
        ));
        // A keyed server must not accept an open hello.
        let open = hello_payload(None, &nonce);
        assert!(verify_hello(Some(b"key-one-123"), &open).is_err());
    }

    #[test]
    fn tampered_mac_or_nonce_is_rejected() {
        let key = b"my-secret-key";
        let nonce = generate_nonce();
        let mut hello = hello_payload(Some(key), &nonce);
        let last = hello.len() - 1;
        hello[last] ^= 0x01;
        assert!(verify_hello(Some(key), &hello).is_err());

        let nonce2 = generate_nonce();
        let ack = ack_payload(Some(key), &nonce2);
        assert!(verify_ack(Some(key), &ack, &nonce).is_err());
    }

    #[test]
    fn nonces_differ() {
        let a = generate_nonce();
        let b = generate_nonce();
        assert_ne!(a, b);
    }
}
