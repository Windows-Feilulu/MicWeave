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
/// 客户端显示名的最大字节数（超过截断）。名称跟在证明之后，旧实现只读前缀，
/// 因此新客户端仍能和旧服务端握手。
pub const MAX_NAME_LEN: usize = 31;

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
    hello_payload_with_name(key, nonce, None)
}

/// `Hello` 负载：`nonce | mac(可选) | name_len(1) | name`。
///
/// 名称段是可选的尾部扩展：旧实现在校验时只比较固定长度的前缀，因此带名称的
/// `Hello` 对旧服务端依然可读；新服务端也能接受旧客户端不带名称的负载。
pub fn hello_payload_with_name(
    key: Option<&[u8]>,
    nonce: &[u8; NONCE_LEN],
    name: Option<&str>,
) -> Vec<u8> {
    let mut out = match key {
        Some(k) => {
            let mut buf = Vec::with_capacity(AUTH_PAYLOAD_LEN);
            buf.extend_from_slice(nonce);
            buf.extend_from_slice(&compute_mac(k, HELLO_LABEL, nonce));
            buf
        }
        None => nonce.to_vec(),
    };
    if let Some(name) = name {
        let raw = name.trim();
        if !raw.is_empty() {
            let bytes = raw.as_bytes();
            let len = bytes.len().min(MAX_NAME_LEN);
            out.push(len as u8);
            out.extend_from_slice(&bytes[..len]);
        }
    }
    out
}

/// 校验 `Hello` 负载并返回客户端 nonce 与可选的显示名。
pub fn verify_hello(
    key: Option<&[u8]>,
    payload: &[u8],
) -> Result<([u8; NONCE_LEN], Option<String>)> {
    let (prefix_len, expected_mac) = match key {
        Some(k) => (AUTH_PAYLOAD_LEN, Some(k)),
        None => (OPEN_PAYLOAD_LEN, None),
    };
    if payload.len() < prefix_len {
        return Err(Error::AuthenticationFailed);
    }
    let (nonce_bytes, rest) = payload.split_at(NONCE_LEN);
    let mut nonce = [0u8; NONCE_LEN];
    nonce.copy_from_slice(nonce_bytes);
    if let Some(k) = expected_mac {
        let mac = &payload[NONCE_LEN..prefix_len];
        let expected = compute_mac(k, HELLO_LABEL, nonce_bytes);
        if !constant_time_eq(&expected, mac) {
            return Err(Error::AuthenticationFailed);
        }
    }
    // 尾部名称段：长度前缀 + 至多 MAX_NAME_LEN 字节。残缺的尾部按「无名称」处理，
    // 鉴权本身已经通过，不值得为一段可选文本拒绝整个连接。
    let name = match rest.first() {
        Some(len) if !rest[1..].is_empty() => {
            let len = (*len as usize).min(MAX_NAME_LEN).min(rest.len() - 1);
            String::from_utf8(rest[1..1 + len].to_vec()).ok()
        }
        _ => None,
    };
    Ok((nonce, name))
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
///
/// 只比较固定长度的前缀：`HelloAck` 尾部不再追加任何字段（客户端 id 走报文头），
/// 但仍允许将来追加，旧端不会因此拒收。
pub fn verify_ack(
    key: Option<&[u8]>,
    payload: &[u8],
    expected_nonce: &[u8; NONCE_LEN],
) -> Result<()> {
    let prefix_len = if key.is_some() {
        AUTH_PAYLOAD_LEN
    } else {
        OPEN_PAYLOAD_LEN
    };
    if payload.len() < prefix_len {
        return Err(Error::AuthenticationFailed);
    }
    let (nonce, rest) = payload.split_at(NONCE_LEN);
    if !constant_time_eq(nonce, expected_nonce) {
        return Err(Error::AuthenticationFailed);
    }
    match key {
        Some(k) => {
            let expected = compute_mac(k, ACK_LABEL, nonce);
            if !constant_time_eq(&expected, &rest[..MAC_LEN]) {
                return Err(Error::AuthenticationFailed);
            }
            Ok(())
        }
        None => Ok(()),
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
        assert_eq!(got.0, nonce);
        assert!(got.1.is_none());
        let ack = ack_payload(None, &got.0);
        verify_ack(None, &ack, &nonce).unwrap();
    }

    #[test]
    fn keyed_handshake_roundtrip() {
        let key = b"correct horse battery staple";
        let nonce = generate_nonce();
        let hello = hello_payload(Some(key), &nonce);
        assert_eq!(hello.len(), AUTH_PAYLOAD_LEN);
        let got = verify_hello(Some(key), &hello).unwrap();
        assert_eq!(got.0, nonce);
        let ack = ack_payload(Some(key), &got.0);
        verify_ack(Some(key), &ack, &nonce).unwrap();
    }

    #[test]
    fn hello_carries_an_optional_display_name() {
        let nonce = generate_nonce();
        let hello = hello_payload_with_name(None, &nonce, Some("phone"));
        let (got, name) = verify_hello(None, &hello).unwrap();
        assert_eq!(got, nonce);
        assert_eq!(name.as_deref(), Some("phone"));

        // 旧客户端的固定长度负载仍然可用，且不会误判出名称。
        let legacy = hello_payload(None, &nonce);
        let (_, name) = verify_hello(None, &legacy).unwrap();
        assert!(name.is_none());

        // 名称段被截断到上限，且不影响鉴权。
        let long = "x".repeat(200);
        let hello = hello_payload_with_name(None, &nonce, Some(&long));
        let (got, name) = verify_hello(None, &hello).unwrap();
        assert_eq!(got, nonce);
        assert_eq!(name.unwrap().len(), MAX_NAME_LEN);
    }

    #[test]
    fn ack_accepts_a_trailing_extension() {
        let nonce = generate_nonce();
        let mut ack = ack_payload(None, &nonce);
        ack.push(0xAA);
        verify_ack(None, &ack, &nonce).unwrap();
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
