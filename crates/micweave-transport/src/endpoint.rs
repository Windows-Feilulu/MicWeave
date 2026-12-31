//! Async UDP endpoint: bind, shared-key handshake, audio/keepalive send and receive.

use crate::auth::{ack_payload, generate_nonce, hello_payload, verify_ack, verify_hello};
use crate::protocol::{FrameType, Packet};
use micweave_core::{Error, Result};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::time::timeout;

#[derive(Clone)]
pub struct UdpEndpoint {
    socket: Arc<UdpSocket>,
    local_addr: SocketAddr,
}

impl UdpEndpoint {
    pub async fn bind(addr: &str) -> Result<Self> {
        let socket = UdpSocket::bind(addr)
            .await
            .map_err(|e| Error::Transport(format!("bind {addr}: {e}")))?;
        Self::from_socket(socket)
    }

    pub async fn bind_addr(addr: SocketAddr) -> Result<Self> {
        let socket = UdpSocket::bind(addr)
            .await
            .map_err(|e| Error::Transport(format!("bind {addr}: {e}")))?;
        Self::from_socket(socket)
    }

    /// Bind with retries while the address is still in use.
    ///
    /// A previous session's socket may not be released the instant the session stops
    /// (the OS closes it asynchronously), so restarting a listener in the same process can
    /// hit `WSAEADDRINUSE` even though the port is about to become free. Retrying briefly
    /// turns that race into a normal startup delay instead of a user-visible failure.
    pub async fn bind_with_retry(addr: &str, attempts: u32, backoff: Duration) -> Result<Self> {
        let attempts = attempts.max(1);
        let mut last_error = String::new();
        for attempt in 0..attempts {
            match UdpSocket::bind(addr).await {
                Ok(socket) => return Self::from_socket(socket),
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                    last_error = e.to_string();
                    if attempt + 1 < attempts {
                        tokio::time::sleep(backoff).await;
                    }
                }
                Err(e) => return Err(Error::Transport(format!("bind {addr}: {e}"))),
            }
        }
        Err(Error::Transport(format!(
            "bind {addr}: address still in use after {attempts} attempts ({last_error})"
        )))
    }

    fn from_socket(socket: UdpSocket) -> Result<Self> {
        let local_addr = socket
            .local_addr()
            .map_err(|e| Error::Transport(format!("local_addr: {e}")))?;
        Ok(Self {
            socket: Arc::new(socket),
            local_addr,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn socket(&self) -> Arc<UdpSocket> {
        self.socket.clone()
    }

    pub async fn send_packet(&self, to: SocketAddr, packet: &Packet) -> Result<()> {
        let bytes = packet.encode()?;
        self.socket
            .send_to(&bytes, to)
            .await
            .map_err(|e| Error::Transport(format!("udp send to {to}: {e}")))?;
        Ok(())
    }

    pub async fn send_audio(
        &self,
        to: SocketAddr,
        stream_id: u16,
        seq: u32,
        timestamp: u64,
        frame_type: FrameType,
        payload: &[u8],
    ) -> Result<()> {
        let packet = Packet::new(stream_id, seq, timestamp, frame_type, payload.to_vec())?;
        self.send_packet(to, &packet).await
    }

    pub async fn send_keepalive(
        &self,
        to: SocketAddr,
        stream_id: u16,
        seq: u32,
        timestamp: u64,
    ) -> Result<()> {
        self.send_packet(to, &Packet::keepalive(stream_id, seq, timestamp))
            .await
    }

    /// Receive one datagram, ignoring malformed packets (returns only valid ones).
    pub async fn recv_packet(&self) -> Result<(SocketAddr, Packet)> {
        let mut buf = vec![0u8; 2048];
        loop {
            let (n, from) = self
                .socket
                .recv_from(&mut buf)
                .await
                .map_err(|e| Error::Transport(format!("udp recv: {e}")))?;
            match Packet::decode(&buf[..n]) {
                Ok(packet) => return Ok((from, packet)),
                Err(e) => {
                    tracing::debug!(%from, error = %e, "dropping malformed datagram");
                }
            }
        }
    }

    /// Client-side handshake. Sends `Hello` (retrying every 250 ms) until a valid `HelloAck`
    /// arrives or `auth_timeout` elapses.
    pub async fn connect(
        &self,
        server: SocketAddr,
        key: Option<&[u8]>,
        auth_timeout: Duration,
    ) -> Result<()> {
        let nonce = generate_nonce();
        let payload = hello_payload(key, &nonce);
        let deadline = tokio::time::Instant::now() + auth_timeout;
        let mut retry = tokio::time::interval(Duration::from_millis(250));
        let mut buf = vec![0u8; 2048];
        loop {
            tokio::select! {
                _ = retry.tick() => {
                    let hello = Packet::new(0, 0, 0, FrameType::Hello, payload.clone())?;
                    self.send_packet(server, &hello).await?;
                }
                res = timeout_at(deadline, self.socket.recv_from(&mut buf)) => {
                    let (n, from) = match res {
                        Ok(Ok(v)) => v,
                        Ok(Err(e)) => return Err(Error::Transport(format!("handshake recv: {e}"))),
                        Err(_) => return Err(Error::Timeout),
                    };
                    if from != server {
                        continue;
                    }
                    let Ok(packet) = Packet::decode(&buf[..n]) else { continue };
                    match packet.header.frame_type {
                        FrameType::HelloAck => {
                            verify_ack(key, &packet.payload, &nonce)?;
                            return Ok(());
                        }
                        FrameType::Control => {
                            return Err(Error::AuthenticationFailed);
                        }
                        _ => continue,
                    }
                }
            }
        }
    }

    /// Server-side handshake: waits for a valid `Hello`, replies `HelloAck` and returns the
    /// authenticated peer address. Invalid proofs are rejected (client receives Control/error).
    pub async fn accept(&self, key: Option<&[u8]>) -> Result<SocketAddr> {
        let mut buf = vec![0u8; 2048];
        loop {
            let (n, from) = self
                .socket
                .recv_from(&mut buf)
                .await
                .map_err(|e| Error::Transport(format!("accept recv: {e}")))?;
            let Ok(packet) = Packet::decode(&buf[..n]) else {
                continue;
            };
            if packet.header.frame_type != FrameType::Hello {
                continue;
            }
            if self.handle_hello(from, &packet.payload, key).await {
                return Ok(from);
            }
        }
    }

    /// Handle one `Hello` received from `from`; replies `HelloAck` when the proof is valid.
    ///
    /// Returns `true` when the peer is authenticated. The listener calls this for *every*
    /// hello, not just the first one: a peer that restarts (or reconnects from a new source
    /// port) has to be able to pair again, otherwise the survivor side stays stuck on a dead
    /// address and the other end just times out.
    pub async fn handle_hello(&self, from: SocketAddr, payload: &[u8], key: Option<&[u8]>) -> bool {
        match verify_hello(key, payload) {
            Ok(nonce) => {
                match Packet::new(0, 0, 0, FrameType::HelloAck, ack_payload(key, &nonce)) {
                    Ok(ack) => match self.send_packet(from, &ack).await {
                        Ok(()) => true,
                        Err(e) => {
                            tracing::warn!(%from, error = %e, "failed to send hello ack");
                            false
                        }
                    },
                    Err(_) => false,
                }
            }
            Err(_) => {
                tracing::warn!(%from, "rejected unauthorized hello");
                if let Ok(ctrl) = Packet::new(0, 0, 0, FrameType::Control, b"auth-failed".to_vec())
                {
                    let _ = self.send_packet(from, &ctrl).await;
                }
                false
            }
        }
    }
}

async fn timeout_at<F: std::future::Future>(
    deadline: tokio::time::Instant,
    fut: F,
) -> std::result::Result<F::Output, ()> {
    let now = tokio::time::Instant::now();
    if deadline <= now {
        return Err(());
    }
    match timeout(deadline - now, fut).await {
        Ok(v) => Ok(v),
        Err(_) => Err(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::FrameType;
    use std::time::Duration;

    #[tokio::test]
    async fn handshake_with_shared_key_succeeds() {
        let server = UdpEndpoint::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr();
        let key = b"pairing-secret-42".to_vec();
        let acceptor = {
            let endpoint = server.clone();
            let key = key.clone();
            tokio::spawn(async move { endpoint.accept(Some(&key)).await.unwrap() })
        };
        let client = UdpEndpoint::bind("127.0.0.1:0").await.unwrap();
        client
            .connect(addr, Some(&key), Duration::from_secs(2))
            .await
            .unwrap();
        let peer = acceptor.await.unwrap();
        assert_eq!(peer, client.local_addr());
    }

    #[tokio::test]
    async fn handshake_with_wrong_key_is_rejected() {
        let server = UdpEndpoint::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr();
        let acceptor = {
            let endpoint = server.clone();
            tokio::spawn(async move { endpoint.accept(Some(b"right-key-123")).await })
        };
        let client = UdpEndpoint::bind("127.0.0.1:0").await.unwrap();
        let res = client
            .connect(addr, Some(b"wrong-key-999"), Duration::from_secs(2))
            .await;
        assert!(matches!(res, Err(Error::AuthenticationFailed)), "{res:?}");
        acceptor.abort();
    }

    #[tokio::test]
    async fn open_handshake_and_audio_roundtrip() {
        let server = UdpEndpoint::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr();
        let client = UdpEndpoint::bind("127.0.0.1:0").await.unwrap();
        let acceptor = {
            let endpoint = server.clone();
            tokio::spawn(async move { endpoint.accept(None).await.unwrap() })
        };
        client
            .connect(addr, None, Duration::from_secs(1))
            .await
            .unwrap();
        let peer = acceptor.await.unwrap();
        assert_eq!(peer, client.local_addr());

        client
            .send_audio(addr, 1, 42, 9600, FrameType::Opus, &[1, 2, 3, 4])
            .await
            .unwrap();
        let (from, packet) = server.recv_packet().await.unwrap();
        assert_eq!(from, client.local_addr());
        assert_eq!(packet.header.seq, 42);
        assert_eq!(packet.header.stream_id, 1);
        assert_eq!(packet.header.timestamp, 9600);
        assert_eq!(packet.header.frame_type, FrameType::Opus);
        assert_eq!(packet.payload, vec![1, 2, 3, 4]);
    }

    #[tokio::test]
    async fn malformed_datagrams_are_skipped() {
        let server = UdpEndpoint::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr();
        let raw = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        raw.send_to(b"garbage", addr).await.unwrap();
        let client = UdpEndpoint::bind("127.0.0.1:0").await.unwrap();
        client
            .send_audio(addr, 1, 1, 0, FrameType::Keepalive, &[])
            .await
            .unwrap();
        let (_, packet) = server.recv_packet().await.unwrap();
        assert_eq!(packet.header.seq, 1);
    }
}
