//! Latency instrumentation: per-sample end-to-end measurements with percentile statistics
//! and JSON export for reports (p50/p95/p99 against the latency budget).

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct LatencyStats {
    pub count: usize,
    pub min_ms: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
    pub mean_ms: f64,
}

/// Nearest-rank percentile on a sorted slice.
pub fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = (p / 100.0 * sorted.len() as f64).ceil() as usize;
    let idx = rank.saturating_sub(1).min(sorted.len() - 1);
    sorted[idx]
}

pub fn stats_from_samples(samples: &[f64]) -> LatencyStats {
    if samples.is_empty() {
        return LatencyStats {
            count: 0,
            min_ms: 0.0,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            max_ms: 0.0,
            mean_ms: 0.0,
        };
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mean = sorted.iter().sum::<f64>() / sorted.len() as f64;
    LatencyStats {
        count: sorted.len(),
        min_ms: sorted[0],
        p50_ms: percentile(&sorted, 50.0),
        p95_ms: percentile(&sorted, 95.0),
        p99_ms: percentile(&sorted, 99.0),
        max_ms: sorted[sorted.len() - 1],
        mean_ms: mean,
    }
}

/// Bounded ring of latency samples (milliseconds).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LatencyTracker {
    capacity: usize,
    samples: VecDeque<f64>,
}

impl LatencyTracker {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            samples: VecDeque::with_capacity(capacity.max(1)),
        }
    }

    pub fn push(&mut self, latency_ms: f64) {
        if self.samples.len() == self.capacity {
            self.samples.pop_front();
        }
        self.samples.push_back(latency_ms);
    }

    pub fn len(&self) -> usize {
        self.samples.len()
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    pub fn stats(&self) -> LatencyStats {
        let v: Vec<f64> = self.samples.iter().copied().collect();
        stats_from_samples(&v)
    }

    pub fn clear(&mut self) {
        self.samples.clear();
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(&self.stats()).unwrap_or_else(|_| "{}".into())
    }
}

/// Fixed-size end-to-end probe budget check used by CI and the CLI report.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct LatencyBudget {
    pub capture_ms: f64,
    pub processing_ms: f64,
    pub encode_ms: f64,
    pub network_ms: f64,
    pub jitter_buffer_ms: f64,
    pub decode_ms: f64,
    pub playback_ms: f64,
}

impl LatencyBudget {
    pub fn total_ms(&self) -> f64 {
        self.capture_ms
            + self.processing_ms
            + self.encode_ms
            + self.network_ms
            + self.jitter_buffer_ms
            + self.decode_ms
            + self.playback_ms
    }

    /// The documented budget (see `docs/latency-budget.md`), total 80 ms ≤ 100 ms.
    pub fn documented() -> Self {
        Self {
            capture_ms: 10.0,
            processing_ms: 4.0,
            encode_ms: 4.0,
            network_ms: 10.0,
            jitter_buffer_ms: 40.0,
            decode_ms: 2.0,
            playback_ms: 10.0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_are_nearest_rank() {
        let samples: Vec<f64> = (1..=100).map(|i| i as f64).collect();
        let s = stats_from_samples(&samples);
        assert_eq!(s.p50_ms, 50.0);
        assert_eq!(s.p95_ms, 95.0);
        assert_eq!(s.p99_ms, 99.0);
        assert_eq!(s.min_ms, 1.0);
        assert_eq!(s.max_ms, 100.0);
        assert!((s.mean_ms - 50.5).abs() < 1e-9);
        assert_eq!(s.count, 100);
    }

    #[test]
    fn tracker_is_bounded_and_evicts_oldest() {
        let mut t = LatencyTracker::new(4);
        for v in [10.0, 20.0, 30.0, 40.0, 50.0] {
            t.push(v);
        }
        assert_eq!(t.len(), 4);
        let s = t.stats();
        assert_eq!(s.min_ms, 20.0);
        assert_eq!(s.max_ms, 50.0);
    }

    #[test]
    fn empty_stats_are_zero() {
        let t = LatencyTracker::new(8);
        let s = t.stats();
        assert_eq!(s.count, 0);
        assert_eq!(s.p95_ms, 0.0);
    }

    #[test]
    fn documented_budget_within_100ms() {
        let b = LatencyBudget::documented();
        assert!(b.total_ms() <= 100.0, "total {}", b.total_ms());
        assert_eq!(b.total_ms(), 80.0);
    }

    #[test]
    fn exports_json() {
        let mut t = LatencyTracker::new(8);
        t.push(12.5);
        let j = t.to_json();
        let parsed: serde_json::Value = serde_json::from_str(&j).unwrap();
        assert_eq!(parsed["count"], 1);
    }
}
