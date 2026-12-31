//! 通讯数据测试（链路探测）。
//!
//! 发送端按固定节奏发 `FrameType::Test` 包，接收端把**每一个包**的到达时间写进 JSONL 文件，
//! 结尾追加一行汇总。文件落在程序运行目录，用户可以直接把它交给别人分析丢包、乱序、抖动与
//! 时钟偏差。
//!
//! 探测包负载（大端序，总长 = 报文头 + 负载）：
//!
//! ```text
//!  0    4    5    6          10         18        20
//! ┌────┬────┬────┬──────────┬──────────┬─────────┬──────────┬─────────┐
//! │MWLT│ver │kind│ seq  u32 │send_us   │total_len│ meta_len │ meta    │ fill…
//! │ 4B │ 1B │ 1B │   4B     │   u64    │   u16   │  u16     │ UTF-8   │
//! └────┴────┴────┴──────────┴──────────┴─────────┴──────────┴─────────┘
//! ```
//!
//! `kind = 0` 是带发送端自述（平台/型号/版本）的元数据包，`kind = 1` 是普通数据包；
//! 两者都计入序号与字节统计，`fill` 用可复现的伪随机字节填满，便于发现链路压缩/篡改。

use micweave_core::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const PROBE_MAGIC: [u8; 4] = *b"MWLT";
pub const PROBE_VERSION: u8 = 1;
/// magic + version + kind + seq + send_us + total_len = 20 字节。
pub const PROBE_HEADER_LEN: usize = 20;
/// 一个测试最多记录的包数，防止对端狂发包把磁盘写满。
const MAX_RECORDED_PACKETS: u64 = 200_000;
/// 探测包最小长度（要能放下元数据头）。
pub const MIN_PROBE_BYTES: usize = PROBE_HEADER_LEN + 2;

/// 一次通讯数据测试的参数。
#[derive(Debug, Clone)]
pub struct LinkTestOptions {
    /// 总包数；0 表示按 `duration` 换算。
    pub packets: u32,
    pub duration: Duration,
    pub packets_per_sec: u32,
    /// 每个探测包的字节数（14..=1400，不含 19 字节协议头）。
    pub payload_bytes: usize,
    /// 发送端自述（平台、型号、版本），写进接收端的文件里。
    pub label: String,
}

impl Default for LinkTestOptions {
    fn default() -> Self {
        Self {
            packets: 0,
            duration: Duration::from_secs(10),
            packets_per_sec: 100,
            payload_bytes: 1200,
            label: String::new(),
        }
    }
}

impl LinkTestOptions {
    fn planned_packets(&self) -> u32 {
        if self.packets > 0 {
            return self.packets;
        }
        let secs = self.duration.as_secs_f64();
        ((secs * self.packets_per_sec as f64).round() as u32).max(1)
    }
}

/// 解析出来的探测包。
#[derive(Debug, Clone)]
pub struct ProbePacket {
    pub seq: u32,
    pub kind: u8,
    pub send_unix_us: u64,
    pub total_len: u16,
    pub meta: Option<String>,
}

pub fn now_unix_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

fn fill_byte(index: usize) -> u8 {
    // 简单可复现的填充：接收端可以据此发现链路压缩或内容被改。
    (index as u8).wrapping_mul(31).wrapping_add(7)
}

/// 构造一个探测包负载。
pub fn encode_probe(seq: u32, send_unix_us: u64, total_len: usize, meta: Option<&str>) -> Vec<u8> {
    let mut out = vec![0u8; total_len.max(MIN_PROBE_BYTES)];
    let total_len = out.len() as u16;
    out[..4].copy_from_slice(&PROBE_MAGIC);
    out[4] = PROBE_VERSION;
    out[5] = if meta.is_some() { 0 } else { 1 };
    out[6..10].copy_from_slice(&seq.to_be_bytes());
    out[10..18].copy_from_slice(&send_unix_us.to_be_bytes());
    out[18..20].copy_from_slice(&total_len.to_be_bytes());
    let mut cursor = PROBE_HEADER_LEN;
    if let Some(meta) = meta {
        let raw = meta.as_bytes();
        let len = raw
            .len()
            .min(out.len().saturating_sub(PROBE_HEADER_LEN + 2));
        out[20..22].copy_from_slice(&(len as u16).to_be_bytes());
        out[22..22 + len].copy_from_slice(&raw[..len]);
        cursor = 22 + len;
    }
    for (i, byte) in out.iter_mut().enumerate().skip(cursor) {
        *byte = fill_byte(i);
    }
    out
}

/// 解析探测包负载；不是探测包时返回 `None`（旧端/杂包不会让接收端出错）。
pub fn decode_probe(payload: &[u8]) -> Option<ProbePacket> {
    if payload.len() < MIN_PROBE_BYTES || payload[..4] != PROBE_MAGIC {
        return None;
    }
    if payload[4] != PROBE_VERSION {
        return None;
    }
    let kind = payload[5];
    let seq = u32::from_be_bytes(payload[6..10].try_into().ok()?);
    let send_unix_us = u64::from_be_bytes(payload[10..18].try_into().ok()?);
    let total_len = u16::from_be_bytes(payload[18..20].try_into().ok()?);
    let mut meta = None;
    if kind == 0 && payload.len() >= 22 {
        let len = u16::from_be_bytes(payload[20..22].try_into().ok()?) as usize;
        let end = (22 + len).min(payload.len());
        if end > 22 {
            meta = String::from_utf8(payload[22..end].to_vec()).ok();
        }
    }
    Some(ProbePacket {
        seq,
        kind,
        send_unix_us,
        total_len,
        meta,
    })
}

/// 发送端：按节奏产出探测包。
pub struct LinkTestSender {
    planned: u32,
    interval: Duration,
    payload_bytes: usize,
    label: String,
    sent: u32,
    next_at: Instant,
}

impl LinkTestSender {
    pub fn new(opts: &LinkTestOptions, now: Instant) -> Self {
        let pps = opts.packets_per_sec.max(1);
        Self {
            planned: opts.planned_packets(),
            interval: Duration::from_secs_f64(1.0 / pps as f64),
            // 上限要留出协议头（`Packet` 的负载上限是 1400）。
            payload_bytes: opts.payload_bytes.clamp(MIN_PROBE_BYTES, 1400),
            label: opts.label.clone(),
            sent: 0,
            next_at: now,
        }
    }

    pub fn planned(&self) -> u32 {
        self.planned
    }

    pub fn sent(&self) -> u32 {
        self.sent
    }

    pub fn is_done(&self) -> bool {
        self.sent >= self.planned
    }

    /// 到点则返回一个待发送的探测包负载（第一个包带发送端自述）。
    pub fn poll(&mut self, now: Instant) -> Option<Vec<u8>> {
        if self.is_done() || now < self.next_at {
            return None;
        }
        let seq = self.sent;
        let meta = if seq == 0 {
            Some(self.label.as_str())
        } else {
            None
        };
        self.sent += 1;
        self.next_at += self.interval;
        Some(encode_probe(seq, now_unix_us(), self.payload_bytes, meta))
    }
}

/// 接收端汇总（同时写进文件的最后一行与状态文件）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LinkTestSummary {
    pub path: String,
    pub received: u64,
    pub unique: u64,
    pub lost: u64,
    pub duplicates: u64,
    pub reordered: u64,
    pub bytes: u64,
    pub duration_secs: f64,
    /// 单向延迟（依赖两端时钟大致同步；只作为参考）。
    pub delay_ms_min: f64,
    pub delay_ms_mean: f64,
    pub delay_ms_max: f64,
    /// 抖动：相邻包单向延迟差的平均值（RFC 3550 口径的简化版）。
    pub jitter_ms: f64,
    /// 用收发时间做线性回归估出的时钟偏差（ppm）。
    pub clock_skew_ppm: f64,
    pub clock_offset_ms: f64,
}

/// 接收端记录器：每包一行 JSONL，结尾一行 summary。
pub struct LinkTestRecorder {
    path: PathBuf,
    out: BufWriter<File>,
    started: Instant,
    last_rx: Instant,
    seen: HashSet<u32>,
    summary: LinkTestSummary,
    first_seq: Option<u32>,
    max_seq: u32,
    prev_transit: Option<f64>,
    jitter_sum: f64,
    jitter_count: f64,
    delay_sum: f64,
    delay_sq_sum: f64,
    delay_min: f64,
    delay_max: f64,
    // 线性回归：x = 发送端的 unix 微秒，y = 接收端的 unix 微秒。
    n: f64,
    sum_x: f64,
    sum_y: f64,
    sum_xx: f64,
    sum_xy: f64,
    truncated: bool,
}

impl LinkTestRecorder {
    /// 在 `dir` 下新建一个测试文件，并写入文件头（接收端信息）。
    pub fn open(dir: &Path, receiver: serde_json::Value, now: Instant) -> Result<Self> {
        std::fs::create_dir_all(dir)
            .map_err(|e| Error::Io(format!("create link-test dir {}: {e}", dir.display())))?;
        let stamp = now_unix_us() / 1_000;
        let path = dir.join(format!("micweave-linktest-{stamp}.jsonl"));
        let file = File::create(&path)
            .map_err(|e| Error::Io(format!("create {}: {e}", path.display())))?;
        let mut recorder = Self {
            path: path.clone(),
            out: BufWriter::new(file),
            started: now,
            last_rx: now,
            seen: HashSet::new(),
            summary: LinkTestSummary {
                path: path.display().to_string(),
                ..Default::default()
            },
            first_seq: None,
            max_seq: 0,
            prev_transit: None,
            jitter_sum: 0.0,
            jitter_count: 0.0,
            delay_sum: 0.0,
            delay_sq_sum: 0.0,
            delay_min: f64::MAX,
            delay_max: f64::MIN,
            n: 0.0,
            sum_x: 0.0,
            sum_y: 0.0,
            sum_xx: 0.0,
            sum_xy: 0.0,
            truncated: false,
        };
        recorder.write_line(&serde_json::json!({
            "type": "session",
            "file_version": 1,
            "started_at_unix_ms": now_unix_us() / 1_000,
            "receiver": receiver,
        }))?;
        recorder.out.flush().ok();
        Ok(recorder)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn packets(&self) -> u64 {
        self.summary.received
    }

    pub fn last_rx(&self) -> Instant {
        self.last_rx
    }

    pub fn is_truncated(&self) -> bool {
        self.truncated
    }

    /// 记录一个探测包；重复包、乱序包都会单独标注。
    pub fn record(&mut self, pkt: &ProbePacket, recv_unix_us: i64) -> Result<()> {
        self.last_rx = Instant::now();
        self.summary.received += 1;
        self.summary.bytes += pkt.total_len as u64;
        let duplicate = !self.seen.insert(pkt.seq);
        let mut reordered = false;
        if !duplicate {
            match self.first_seq {
                None => self.first_seq = Some(pkt.seq),
                Some(first) => {
                    if pkt.seq < self.max_seq {
                        reordered = true;
                    }
                    let _ = first;
                }
            }
            if pkt.seq > self.max_seq {
                self.max_seq = pkt.seq;
            }
            self.summary.unique += 1;
            if reordered {
                self.summary.reordered += 1;
            }
        } else {
            self.summary.duplicates += 1;
        }
        let transit = recv_unix_us as f64 - pkt.send_unix_us as f64;
        if !duplicate {
            if let Some(prev) = self.prev_transit {
                self.jitter_sum += (transit - prev).abs();
                self.jitter_count += 1.0;
            }
            self.prev_transit = Some(transit);
            self.delay_sum += transit;
            self.delay_sq_sum += transit * transit;
            self.delay_min = self.delay_min.min(transit);
            self.delay_max = self.delay_max.max(transit);
            let x = pkt.send_unix_us as f64;
            let y = recv_unix_us as f64;
            self.n += 1.0;
            self.sum_x += x;
            self.sum_y += y;
            self.sum_xx += x * x;
            self.sum_xy += x * y;
        }
        if self.summary.received <= MAX_RECORDED_PACKETS {
            self.write_line(&serde_json::json!({
                "type": "packet",
                "seq": pkt.seq,
                "kind": pkt.kind,
                "bytes": pkt.total_len,
                "send_unix_us": pkt.send_unix_us,
                "recv_unix_us": recv_unix_us,
                "one_way_us": transit as i64,
                "since_start_us": self.started.elapsed().as_micros() as u64,
                "duplicate": duplicate,
                "reordered": reordered,
                "meta": pkt.meta,
            }))?;
        } else if !self.truncated {
            self.truncated = true;
            self.write_line(&serde_json::json!({
                "type": "truncated",
                "reason": format!("超过 {MAX_RECORDED_PACKETS} 包，后续不再逐包记录"),
            }))?;
        }
        Ok(())
    }

    /// 收尾：算出汇总、写最后一行并落盘。
    pub fn finish(&mut self) -> Result<LinkTestSummary> {
        let elapsed = self.started.elapsed().as_secs_f64();
        self.summary.duration_secs = elapsed;
        if let Some(first) = self.first_seq {
            let expected = self.max_seq.saturating_sub(first) + 1;
            self.summary.lost = expected.saturating_sub(self.summary.unique as u32) as u64;
        }
        if self.summary.unique > 0 {
            let mean = self.delay_sum / self.summary.unique as f64;
            self.summary.delay_ms_mean = mean / 1000.0;
            // 两端时钟不同步时单向延迟会带一个常量偏移，min/max 仍能看出抖动范围。
            self.summary.delay_ms_min = self.delay_min / 1000.0;
            self.summary.delay_ms_max = self.delay_max / 1000.0;
        }
        if self.jitter_count > 0.0 {
            self.summary.jitter_ms = self.jitter_sum / self.jitter_count / 1000.0;
        }
        // 时钟偏差：y ≈ a + b·x，b−1 即相对速率差。
        if self.n > 2.0 {
            let denom = self.n * self.sum_xx - self.sum_x * self.sum_x;
            if denom.abs() > f64::EPSILON {
                let slope = (self.n * self.sum_xy - self.sum_x * self.sum_y) / denom;
                let intercept = (self.sum_y - slope * self.sum_x) / self.n;
                self.summary.clock_skew_ppm = (slope - 1.0) * 1e6;
                self.summary.clock_offset_ms = intercept - self.sum_x / self.n;
            }
        }
        let summary = self.summary.clone();
        self.write_line(&serde_json::json!({
            "type": "summary",
            "summary": summary,
        }))?;
        self.out.flush().ok();
        Ok(summary)
    }

    fn write_line(&mut self, value: &serde_json::Value) -> Result<()> {
        let line = serde_json::to_string(value)
            .map_err(|e| Error::Io(format!("serialize link-test line: {e}")))?;
        writeln!(self.out, "{line}").map_err(|e| Error::Io(format!("write link-test file: {e}")))
    }
}

/// 运行中的测试状态（写进 `StatusFile`，界面显示）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LinkTestStatus {
    /// 接收端文件路径（本端是否在记录）。
    pub path: Option<String>,
    /// 接收端记录到的包数。
    pub packets: u64,
    /// 发送端进度（本端是否在发）。
    pub sending: bool,
    pub sent: u32,
    pub planned: u32,
    /// 最近一次收尾的汇总（有汇总说明测试已经结束）。
    pub summary: Option<LinkTestSummary>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_roundtrip_carries_metadata() {
        let payload = encode_probe(7, 1_700_000_000_000_000, 200, Some("android-13/pixel"));
        assert_eq!(payload.len(), 200);
        let pkt = decode_probe(&payload).expect("probe");
        assert_eq!(pkt.seq, 7);
        assert_eq!(pkt.kind, 0);
        assert_eq!(pkt.total_len, 200);
        assert_eq!(pkt.send_unix_us, 1_700_000_000_000_000);
        assert_eq!(pkt.meta.as_deref(), Some("android-13/pixel"));
    }

    #[test]
    fn non_probe_payloads_are_ignored() {
        assert!(decode_probe(b"not-a-probe").is_none());
        let mut payload = encode_probe(1, 1, 100, None);
        payload[0] = b'X';
        assert!(decode_probe(&payload).is_none());
    }

    #[test]
    fn recorder_counts_loss_duplicates_and_reordering() {
        let dir = std::env::temp_dir().join(format!("micweave-linktest-{}", std::process::id()));
        let now = Instant::now();
        let mut recorder = LinkTestRecorder::open(&dir, serde_json::json!({"test": true}), now)
            .expect("open recorder");
        let base = 1_700_000_000_000_000i64;
        // 0,1,3,4（缺 2）→ 2 迟到（乱序）→ 6（缺 5）→ 4 重复
        for (seq, offset_us) in [(0u32, 0i64), (1, 10_000), (3, 30_000), (4, 40_000)] {
            let pkt = ProbePacket {
                seq,
                kind: 1,
                send_unix_us: base as u64 + offset_us as u64,
                total_len: 100,
                meta: None,
            };
            recorder.record(&pkt, base + offset_us + 2_000).unwrap();
        }
        for (seq, offset_us) in [(2u32, 20_000i64), (6, 60_000)] {
            let pkt = ProbePacket {
                seq,
                kind: 1,
                send_unix_us: base as u64 + offset_us as u64,
                total_len: 100,
                meta: None,
            };
            recorder.record(&pkt, base + 50_000).unwrap();
        }
        let dup = ProbePacket {
            seq: 4,
            kind: 1,
            send_unix_us: base as u64 + 40_000,
            total_len: 100,
            meta: None,
        };
        recorder.record(&dup, base + 70_000).unwrap();
        let summary = recorder.finish().expect("finish");
        assert_eq!(summary.received, 7);
        assert_eq!(summary.unique, 6);
        assert_eq!(summary.duplicates, 1);
        assert_eq!(summary.reordered, 1);
        assert_eq!(summary.lost, 1, "seq 0..=6 期望 7 个，只收到 6 个唯一包");
        assert!(summary.delay_ms_mean > 0.0);
        let text = std::fs::read_to_string(&summary.path).expect("file");
        assert!(text.contains("\"type\":\"summary\""));
        assert!(text.contains("\"duplicate\":true"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn sender_paces_the_planned_packet_count() {
        let opts = LinkTestOptions {
            packets: 5,
            packets_per_sec: 1_000_000,
            payload_bytes: 64,
            ..LinkTestOptions::default()
        };
        let mut sender = LinkTestSender::new(&opts, Instant::now());
        assert_eq!(sender.planned(), 5);
        let mut produced = 0;
        for _ in 0..10 {
            if sender.poll(Instant::now()).is_some() {
                produced += 1;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(produced, 5);
        assert!(sender.is_done());
    }
}
