//! Deterministic network impairment model and a UDP impairment proxy.
//!
//! Loss, duplication, delay, jitter and reordering are driven by a seeded PRNG so tests are
//! reproducible. The same model backs `micweave netem` for interactive experiments.

use micweave_core::signal::Rng;
use micweave_core::{Error, Result};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::time::Duration;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct NetemConfig {
    /// One-way base delay in milliseconds.
    pub delay_ms: f64,
    /// Additional uniform random jitter in `[0, jitter_ms]`.
    pub jitter_ms: f64,
    /// Packet loss probability (0..=1).
    pub loss_rate: f64,
    /// Packet duplication probability (0..=1).
    pub duplicate_rate: f64,
    /// Probability of an extra reorder delay (0..=1).
    pub reorder_rate: f64,
}

impl Default for NetemConfig {
    fn default() -> Self {
        Self {
            delay_ms: 20.0,
            jitter_ms: 5.0,
            loss_rate: 0.02,
            duplicate_rate: 0.0,
            reorder_rate: 0.05,
        }
    }
}

impl NetemConfig {
    pub fn validate(&self) -> Result<()> {
        for (name, v) in [
            ("loss_rate", self.loss_rate),
            ("duplicate_rate", self.duplicate_rate),
            ("reorder_rate", self.reorder_rate),
        ] {
            if !(0.0..=1.0).contains(&v) || v.is_nan() {
                return Err(Error::Transport(format!(
                    "netem {name}={v} must be within 0..=1"
                )));
            }
        }
        if self.delay_ms < 0.0
            || self.jitter_ms < 0.0
            || !self.delay_ms.is_finite()
            || !self.jitter_ms.is_finite()
        {
            return Err(Error::Transport(
                "netem delay/jitter must be non-negative finite values".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct Delivery {
    pub at_ms: f64,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
pub struct NetemStats {
    pub scheduled: u64,
    pub dropped: u64,
    pub duplicated: u64,
    pub reordered: u64,
    pub delivered: u64,
}

pub struct Netem {
    cfg: NetemConfig,
    rng: Rng,
    stats: NetemStats,
}

impl Netem {
    pub fn new(cfg: NetemConfig, seed: u64) -> Result<Self> {
        cfg.validate()?;
        Ok(Self {
            cfg,
            rng: Rng::new(seed),
            stats: NetemStats::default(),
        })
    }

    pub fn config(&self) -> &NetemConfig {
        &self.cfg
    }

    pub fn stats(&self) -> NetemStats {
        self.stats
    }

    /// Decide the fate of one packet sent at `now_ms`. Returns 0..n deliveries with arrival times.
    pub fn schedule(&mut self, payload: Vec<u8>, now_ms: f64) -> Vec<Delivery> {
        self.stats.scheduled += 1;
        if self.rng.next_f64() < self.cfg.loss_rate {
            self.stats.dropped += 1;
            return Vec::new();
        }
        let mut deliveries = Vec::with_capacity(2);
        let base = now_ms + self.cfg.delay_ms + self.rng.next_f64() * self.cfg.jitter_ms;
        let reorder = self.rng.next_f64() < self.cfg.reorder_rate;
        let at = if reorder {
            self.stats.reordered += 1;
            base + 30.0 + self.rng.next_f64() * 40.0
        } else {
            base
        };
        deliveries.push(Delivery {
            at_ms: at,
            payload: payload.clone(),
        });
        self.stats.delivered += 1;
        if self.rng.next_f64() < self.cfg.duplicate_rate {
            self.stats.duplicated += 1;
            self.stats.delivered += 1;
            deliveries.push(Delivery {
                at_ms: at + 2.0 + self.rng.next_f64() * 5.0,
                payload,
            });
        }
        deliveries
    }

    /// Run a batch of `(sent_at_ms, payload)` packets through the model and return them
    /// sorted by arrival time.
    pub fn simulate(&mut self, input: Vec<(f64, Vec<u8>)>) -> Vec<Delivery> {
        let mut out: Vec<Delivery> = Vec::new();
        for (t, payload) in input {
            out.extend(self.schedule(payload, t));
        }
        out.sort_by(|a, b| a.at_ms.partial_cmp(&b.at_ms).unwrap());
        out
    }
}

/// Run a bidirectional UDP impairment proxy on a single socket: packets arriving on `listen`
/// from the client are forwarded to `target` (forward `Netem`), replies from `target` are
/// forwarded back to the most recent client (backward `Netem`).
pub async fn run_netem_proxy(
    listen: SocketAddr,
    target: SocketAddr,
    cfg: NetemConfig,
    seed: u64,
) -> Result<()> {
    let socket = tokio::net::UdpSocket::bind(listen)
        .await
        .map_err(|e| Error::Transport(format!("netem proxy bind {listen}: {e}")))?;
    let socket = std::sync::Arc::new(socket);

    let mut forward = Netem::new(cfg, seed)?;
    let mut backward = Netem::new(cfg, seed ^ 0xA5A5_5A5A)?;
    let start = std::time::Instant::now();
    let mut client_addr: Option<SocketAddr> = None;
    let mut buf = vec![0u8; 2048];

    loop {
        let (n, from) = socket
            .recv_from(&mut buf)
            .await
            .map_err(|e| Error::Transport(format!("netem proxy recv: {e}")))?;
        let now_ms = start.elapsed().as_secs_f64() * 1000.0;
        let (deliveries, dest) = if from == target {
            match client_addr {
                Some(client) => (backward.schedule(buf[..n].to_vec(), now_ms), client),
                None => continue,
            }
        } else {
            client_addr = Some(from);
            (forward.schedule(buf[..n].to_vec(), now_ms), target)
        };
        for d in deliveries {
            let sock = socket.clone();
            let delay_ms = (d.at_ms - now_ms).max(0.0);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs_f64(delay_ms / 1000.0)).await;
                let _ = sock.send_to(&d.payload, dest).await;
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_impairment_delivers_everything_in_order() {
        let cfg = NetemConfig {
            delay_ms: 20.0,
            jitter_ms: 0.0,
            loss_rate: 0.0,
            duplicate_rate: 0.0,
            reorder_rate: 0.0,
        };
        let mut netem = Netem::new(cfg, 1).unwrap();
        let input: Vec<(f64, Vec<u8>)> =
            (0..100).map(|i| (i as f64 * 20.0, vec![i as u8])).collect();
        let out = netem.simulate(input);
        assert_eq!(out.len(), 100);
        for (i, d) in out.iter().enumerate() {
            assert_eq!(d.payload, vec![i as u8]);
            assert!((d.at_ms - (i as f64 * 20.0 + 20.0)).abs() < 1e-9);
        }
        assert_eq!(netem.stats().dropped, 0);
    }

    #[test]
    fn loss_rate_matches_statistics_and_is_reproducible() {
        let cfg = NetemConfig {
            delay_ms: 0.0,
            jitter_ms: 0.0,
            loss_rate: 0.25,
            duplicate_rate: 0.0,
            reorder_rate: 0.0,
        };
        let run = || {
            let mut n = Netem::new(cfg, 0xDEADBEEF).unwrap();
            let input: Vec<(f64, Vec<u8>)> = (0..4000).map(|i| (i as f64, vec![0u8; 16])).collect();
            let out = n.simulate(input);
            (out.len(), n.stats())
        };
        let (count_a, stats_a) = run();
        let (count_b, stats_b) = run();
        assert_eq!(count_a, count_b);
        assert_eq!(stats_a, stats_b);
        assert_eq!(stats_a.dropped + stats_a.delivered, 4000);
        let loss = stats_a.dropped as f64 / 4000.0;
        assert!((loss - 0.25).abs() < 0.03, "loss={loss}");
        assert_eq!(count_a as u64, stats_a.delivered);
    }

    #[test]
    fn jitter_and_reorder_change_arrival_times() {
        let cfg = NetemConfig {
            delay_ms: 10.0,
            jitter_ms: 10.0,
            loss_rate: 0.0,
            duplicate_rate: 0.0,
            reorder_rate: 0.3,
        };
        let mut netem = Netem::new(cfg, 7).unwrap();
        let input: Vec<(f64, Vec<u8>)> = (0..500u32)
            .map(|i| (i as f64 * 20.0, i.to_le_bytes().to_vec()))
            .collect();
        let out = netem.simulate(input);
        assert_eq!(out.len(), 500);
        assert!(
            netem.stats().reordered > 50,
            "reordered={}",
            netem.stats().reordered
        );
        // Out-of-order arrivals must exist after sorting by time.
        let mut inversions = 0;
        for w in out.windows(2) {
            let a = u32::from_le_bytes(w[0].payload[..4].try_into().unwrap());
            let b = u32::from_le_bytes(w[1].payload[..4].try_into().unwrap());
            if a > b {
                inversions += 1;
            }
        }
        assert!(inversions > 10, "inversions={inversions}");
    }

    #[test]
    fn duplicate_rate_produces_extra_copies() {
        let cfg = NetemConfig {
            delay_ms: 0.0,
            jitter_ms: 0.0,
            loss_rate: 0.0,
            duplicate_rate: 0.5,
            reorder_rate: 0.0,
        };
        let mut netem = Netem::new(cfg, 99).unwrap();
        let input: Vec<(f64, Vec<u8>)> = (0..1000).map(|i| (i as f64, vec![i as u8])).collect();
        let out = netem.simulate(input);
        assert!(out.len() > 1400 && out.len() < 1600, "len={}", out.len());
        assert!(netem.stats().duplicated > 400);
    }

    #[test]
    fn invalid_config_is_rejected() {
        let cfg = NetemConfig {
            loss_rate: 1.5,
            ..NetemConfig::default()
        };
        assert!(Netem::new(cfg, 1).is_err());
        let cfg = NetemConfig {
            delay_ms: -1.0,
            ..NetemConfig::default()
        };
        assert!(Netem::new(cfg, 1).is_err());
    }
}
