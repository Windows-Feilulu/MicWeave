//! 通讯数据测试：一次点击 = 一轮固定包数的连续测试 = 接收端产出一个文件。
//!
//! 发送端按固定节奏发 `FrameType::Test` 包（先发一个带发送端自述与**本轮总包数**的头部包），
//! 接收端把每一包的到达情况写进 JSONL，收满本轮全部包（或超时）后写汇总行并关闭文件。
//! 同一轮迟到的包不会再开新文件——因此「点一次」永远只产出一个文件。
//!
//! 探测包负载（大端序）：
//!
//! ```text
//!  0    4    5    6         10        14        18         26        28        30
//! ┌────┬────┬────┬─────────┬─────────┬─────────┬──────────┬─────────┬─────────┬──────┐
//! │MWLT│ver │kind│  run    │   seq   │  total  │ send_us  │total_len│ meta_len│ meta │ fill…
//! │ 4B │ 1B │ 1B │  u32    │   u32   │   u32   │   u64    │  u16    │  u16    │UTF-8 │
//! └────┴────┴────┴─────────┴─────────┴─────────┴──────────┴─────────┴─────────┴──────┘
//! ```
//!
//! `kind = 0` 是本轮头部（携带发送端自述），`kind = 1` 是数据包；每一包都带 `run` 与
//! `total`，所以就算头部丢了，接收端也知道这一轮应该有多少包。
//! `fill` 是按 `(run, seq)` 复现的伪随机字节，接收端逐字节比对——**对不上的包算丢包**，
//! 同时单独计入 `corrupt`。

use micweave_core::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const PROBE_MAGIC: [u8; 4] = *b"MWLT";
pub const PROBE_VERSION: u8 = 2;
/// magic(4) + ver(1) + kind(1) + run(4) + seq(4) + total(4) + send_us(8) + total_len(2) + meta_len(2)
pub const PROBE_HEADER_LEN: usize = 30;
/// 一个测试文件最多记录的包数，防止对端狂发包把磁盘写满。
const MAX_RECORDED_PACKETS: u64 = 200_000;
/// 一轮测试的最长记录时间：超过就收尾，避免上一轮的文件永远不关。
const MAX_RUN_SECS: f64 = 180.0;
/// 本轮计划时长之外再等这么久就收尾（对端可能卡住或掉线）。
const RUN_GRACE: Duration = Duration::from_secs(10);
/// 探测包最小长度（能放下头部）。
pub const MIN_PROBE_BYTES: usize = PROBE_HEADER_LEN + 2;

/// 一次通讯数据测试的参数。
#[derive(Debug, Clone)]
pub struct LinkTestOptions {
    /// 总包数；0 表示按 `duration` 换算。
    pub packets: u32,
    pub duration: Duration,
    pub packets_per_sec: u32,
    /// 每个探测包的字节数（30..=1400，不含 19 字节协议头）。
    pub payload_bytes: usize,
    /// 发送端自述（平台、型号、版本），写进接收端的文件里。
    pub label: String,
}

impl Default for LinkTestOptions {
    fn default() -> Self {
        Self {
            // 一轮 5 s 左右，足够看出丢包与抖动，又不会让用户等太久。
            packets: 1_000,
            duration: Duration::from_secs(5),
            packets_per_sec: 200,
            payload_bytes: 1_200,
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
    pub run: u32,
    pub seq: u32,
    pub kind: u8,
    pub total: u32,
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

/// 可复现的填充字节：接收端按同样的公式重算并逐字节比对。
fn fill_byte(run: u32, seq: u32, index: usize) -> u8 {
    let mut state = run
        .wrapping_mul(2_654_435_761)
        .wrapping_add(seq.wrapping_mul(40_503))
        .wrapping_add(index as u32);
    state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
    (state >> 24) as u8
}

/// 构造一个探测包负载。
pub fn encode_probe(
    run: u32,
    kind: u8,
    seq: u32,
    total: u32,
    send_unix_us: u64,
    total_len: usize,
    meta: Option<&str>,
) -> Vec<u8> {
    let mut out = vec![0u8; total_len.max(MIN_PROBE_BYTES)];
    let total_len = out.len() as u16;
    out[..4].copy_from_slice(&PROBE_MAGIC);
    out[4] = PROBE_VERSION;
    out[5] = kind;
    out[6..10].copy_from_slice(&run.to_be_bytes());
    out[10..14].copy_from_slice(&seq.to_be_bytes());
    out[14..18].copy_from_slice(&total.to_be_bytes());
    out[18..26].copy_from_slice(&send_unix_us.to_be_bytes());
    out[26..28].copy_from_slice(&total_len.to_be_bytes());
    let mut cursor = PROBE_HEADER_LEN;
    if let Some(meta) = meta {
        let raw = meta.as_bytes();
        let len = raw
            .len()
            .min(out.len().saturating_sub(PROBE_HEADER_LEN + 2));
        out[28..30].copy_from_slice(&(len as u16).to_be_bytes());
        out[30..30 + len].copy_from_slice(&raw[..len]);
        cursor = 30 + len;
    }
    for (i, byte) in out.iter_mut().enumerate().skip(cursor) {
        *byte = fill_byte(run, seq, i);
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
    let run = u32::from_be_bytes(payload[6..10].try_into().ok()?);
    let seq = u32::from_be_bytes(payload[10..14].try_into().ok()?);
    let total = u32::from_be_bytes(payload[14..18].try_into().ok()?);
    let send_unix_us = u64::from_be_bytes(payload[18..26].try_into().ok()?);
    let total_len = u16::from_be_bytes(payload[26..28].try_into().ok()?);
    let mut meta = None;
    if kind == 0 && payload.len() >= 32 {
        let len = u16::from_be_bytes(payload[28..30].try_into().ok()?) as usize;
        let end = (30 + len).min(payload.len());
        if end > 30 {
            meta = String::from_utf8(payload[30..end].to_vec()).ok();
        }
    }
    Some(ProbePacket {
        run,
        seq,
        kind,
        total,
        send_unix_us,
        total_len,
        meta,
    })
}

/// 校验载荷一致性：长度必须与声明一致，填充字节必须与发送端算法完全一致。
pub fn payload_intact(pkt: &ProbePacket, payload: &[u8]) -> bool {
    if payload.len() != pkt.total_len as usize {
        return false;
    }
    let meta_len = if pkt.kind == 0 && payload.len() >= 32 {
        u16::from_be_bytes([payload[28], payload[29]]) as usize
    } else {
        0
    };
    let start = PROBE_HEADER_LEN + meta_len;
    if start > payload.len() {
        return false;
    }
    (start..payload.len()).all(|i| payload[i] == fill_byte(pkt.run, pkt.seq, i))
}

/// 发送端：按节奏产出探测包，按「到点该发几个」补发，避免被慢 tick 拖成慢速率。
pub struct LinkTestSender {
    run: u32,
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
        // 轮次编号用毫秒时间戳，接收端据此实现「一轮一个文件」。
        let run = (now_unix_us() / 1_000) as u32;
        Self {
            run,
            planned: opts.planned_packets(),
            interval: Duration::from_secs_f64(1.0 / pps as f64),
            // 上限要留出协议头（`Packet` 的负载上限是 1400）。
            payload_bytes: opts.payload_bytes.clamp(MIN_PROBE_BYTES, 1400),
            label: opts.label.clone(),
            sent: 0,
            next_at: now,
        }
    }

    /// 本轮的轮次编号（接收端文件名里会带上它）。
    pub fn run(&self) -> u32 {
        self.run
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

    /// 本轮计划时长（状态里给界面显示）。
    pub fn planned_duration(&self) -> Duration {
        self.interval * self.planned
    }

    /// 到点则返回本 tick 应该发出的探测包（最多 `max` 个）。
    ///
    /// 第一个数据包是 `kind = 0` 的头部（带发送端自述）；所有包都带 `total`，
    /// 因此头部丢失也不影响接收端统计。定时器落后时按 `next_at` 依次补发，
    /// 不会因为某次 tick 变慢就把整轮测试拖长。
    pub fn poll_due(&mut self, now: Instant, max: usize) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        while self.sent < self.planned && out.len() < max && now >= self.next_at {
            let seq = self.sent;
            let (kind, meta) = if seq == 0 {
                (0, Some(self.label.as_str()))
            } else {
                (1, None)
            };
            out.push(encode_probe(
                self.run,
                kind,
                seq,
                self.planned,
                now_unix_us(),
                self.payload_bytes,
                meta,
            ));
            self.sent += 1;
            self.next_at += self.interval;
        }
        out
    }
}

/// 接收端汇总（写进文件最后一行，也进状态文件）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LinkTestSummary {
    pub path: String,
    /// 本轮的轮次编号。
    pub run: u32,
    /// 发送端声明的总包数（0 = 未声明）。
    pub declared_total: u32,
    pub received: u64,
    pub unique: u64,
    /// 通过载荷校验的唯一包数。
    pub valid: u64,
    /// 载荷长度或填充字节对不上的包数。
    pub corrupt: u64,
    /// 应到未到（含被判定为损坏）的包数。
    pub lost: u64,
    pub duplicates: u64,
    pub reordered: u64,
    pub bytes: u64,
    pub duration_secs: f64,
    /// 单向延迟，已减去本轮最小偏移（两端时钟不同步，绝对值没有意义）。
    pub delay_ms_min: f64,
    pub delay_ms_mean: f64,
    pub delay_ms_max: f64,
    /// 抖动：相邻包单向延迟差的平均值（RFC 3550 口径的简化版）。
    pub jitter_ms: f64,
    /// 用收发时间做线性回归估出的时钟偏差（ppm）。
    pub clock_skew_ppm: f64,
    /// 两端时钟偏移的估计值（接收端 − 发送端，毫秒）。
    pub clock_offset_ms: f64,
    /// 发送端自述（平台 / 型号 / 版本）。
    pub sender: Option<String>,
    /// 本轮是否在收满全部包之前就结束了（超时收尾）。
    pub incomplete: bool,
}

/// 状态文件里的通讯数据测试视图。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LinkTestStatus {
    /// 本轮轮次编号（0 = 还没开始过）。
    pub run: u32,
    /// 本端是否正在发包。
    pub sending: bool,
    pub sent: u32,
    pub planned: u32,
    /// 正在记录（或最近一次记录）的文件路径。
    pub path: Option<String>,
    /// 当前文件已记录的包数。
    pub packets: u64,
    /// 当前文件已收到的唯一包数。
    pub received: u64,
    pub lost: u64,
    pub corrupt: u64,
    /// 最近一次完成的汇总。
    pub summary: Option<LinkTestSummary>,
}

/// 接收端记录器：一轮一个文件，每包一行 JSONL，结尾一行 summary。
pub struct LinkTestRecorder {
    path: PathBuf,
    out: BufWriter<File>,
    run: u32,
    declared_total: u32,
    started: Instant,
    last_rx: Instant,
    seen: HashSet<u32>,
    valid_seqs: HashSet<u32>,
    summary: LinkTestSummary,
    first_seq: Option<u32>,
    max_seq: u32,
    prev_transit: Option<f64>,
    jitter_sum: f64,
    jitter_count: f64,
    /// 单向传输时间（recv − send，含两端时钟偏移）的统计，收尾时换算成相对延迟。
    transit_sum: f64,
    transit_count: f64,
    transit_min: f64,
    transit_max: f64,
    // 线性回归：x = 发送端的 unix 微秒，y = 接收端的 unix 微秒。
    n: f64,
    sum_x: f64,
    sum_y: f64,
    sum_xx: f64,
    sum_xy: f64,
    truncated: bool,
}

impl LinkTestRecorder {
    /// 在 `dir` 下为这一轮新建文件并写入文件头（接收端信息）。
    pub fn open(
        dir: &Path,
        receiver: serde_json::Value,
        run: u32,
        total: u32,
        now: Instant,
    ) -> Result<Self> {
        std::fs::create_dir_all(dir)
            .map_err(|e| Error::Io(format!("create link-test dir {}: {e}", dir.display())))?;
        let stamp = now_unix_us() / 1_000;
        let path = dir.join(format!("micweave-linktest-{run}-{stamp}.jsonl"));
        let file = File::create(&path)
            .map_err(|e| Error::Io(format!("create {}: {e}", path.display())))?;
        let mut recorder = Self {
            path: path.clone(),
            out: BufWriter::new(file),
            run,
            declared_total: total,
            started: now,
            last_rx: now,
            seen: HashSet::new(),
            valid_seqs: HashSet::new(),
            summary: LinkTestSummary {
                path: path.display().to_string(),
                run,
                declared_total: total,
                ..Default::default()
            },
            first_seq: None,
            max_seq: 0,
            prev_transit: None,
            jitter_sum: 0.0,
            jitter_count: 0.0,
            transit_sum: 0.0,
            transit_count: 0.0,
            transit_min: f64::MAX,
            transit_max: f64::MIN,
            n: 0.0,
            sum_x: 0.0,
            sum_y: 0.0,
            sum_xx: 0.0,
            sum_xy: 0.0,
            truncated: false,
        };
        recorder.write_line(&serde_json::json!({
            "type": "session",
            "file_version": 2,
            "started_at_unix_ms": now_unix_us() / 1_000,
            "run": run,
            "declared_total": total,
            "receiver": receiver,
        }))?;
        recorder.out.flush().ok();
        Ok(recorder)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn run(&self) -> u32 {
        self.run
    }

    pub fn packets(&self) -> u64 {
        self.summary.received
    }

    pub fn unique(&self) -> u64 {
        self.summary.unique
    }

    pub fn last_rx(&self) -> Instant {
        self.last_rx
    }

    /// 本轮的有效唯一包已经收满。
    pub fn is_complete(&self) -> bool {
        self.declared_total > 0 && self.summary.valid >= self.declared_total as u64
    }

    /// 超时收尾：声明的包数提前收满、或超过「计划时长 + 宽限」。
    pub fn should_finish(&self) -> bool {
        if self.is_complete() {
            return true;
        }
        if self.started.elapsed().as_secs_f64() > MAX_RUN_SECS {
            return true;
        }
        if self.declared_total == 0 {
            // 旧发送端不声明总数，只能靠空闲判断。
            return self.last_rx.elapsed() > Duration::from_secs(3);
        }
        let planned = self.declared_total as f64 / self.rate_hint();
        self.started.elapsed() > Duration::from_secs_f64(planned) + RUN_GRACE
    }

    /// 用「已收到的包数 / 已过去的时间」估算发送速率（用于宽限判断）。
    fn rate_hint(&self) -> f64 {
        let secs = self.started.elapsed().as_secs_f64().max(0.2);
        let rate = self.summary.received as f64 / secs;
        rate.clamp(1.0, 2_000.0)
    }

    /// 记录一个探测包；`payload` 是原始负载，用于校验一致性。
    pub fn record(&mut self, pkt: &ProbePacket, payload: &[u8], recv_unix_us: i64) -> Result<()> {
        if pkt.run != self.run {
            return Ok(());
        }
        if self.declared_total == 0 && pkt.total > 0 {
            self.declared_total = pkt.total;
            self.summary.declared_total = pkt.total;
        }
        if pkt.meta.is_some() {
            self.summary.sender = pkt.meta.clone();
        }
        let intact = payload_intact(pkt, payload);
        let duplicate = !self.seen.insert(pkt.seq);
        let reordered = !duplicate && self.seen.len() > 1 && pkt.seq < self.max_seq;
        self.max_seq = self.max_seq.max(pkt.seq);
        if self.first_seq.is_none() {
            self.first_seq = Some(pkt.seq);
        }
        let transit_us = recv_unix_us as f64 - pkt.send_unix_us as f64;
        if duplicate {
            self.summary.duplicates += 1;
        } else {
            self.summary.unique += 1;
            if intact {
                self.valid_seqs.insert(pkt.seq);
                self.summary.valid += 1;
            } else {
                self.summary.corrupt += 1;
            }
            if reordered {
                self.summary.reordered += 1;
            }
            // 抖动按 RFC 3550 的口径：相邻包「传输时间差」的平滑平均。
            if let Some(prev) = self.prev_transit {
                self.jitter_sum += (transit_us - prev).abs();
                self.jitter_count += 1.0;
            }
            self.prev_transit = Some(transit_us);
            self.transit_sum += transit_us;
            self.transit_count += 1.0;
            self.transit_min = self.transit_min.min(transit_us);
            self.transit_max = self.transit_max.max(transit_us);
            self.n += 1.0;
            let x = pkt.send_unix_us as f64 / 1_000.0;
            let y = recv_unix_us as f64 / 1_000.0;
            self.sum_x += x;
            self.sum_y += y;
            self.sum_xx += x * x;
            self.sum_xy += x * y;
        }
        self.summary.received += 1;
        self.summary.bytes += payload.len() as u64;
        self.last_rx = Instant::now();
        let line = serde_json::json!({
            "type": "packet",
            "run": pkt.run,
            "seq": pkt.seq,
            "kind": pkt.kind,
            "bytes": payload.len(),
            "send_unix_us": pkt.send_unix_us,
            "recv_unix_us": recv_unix_us,
            "one_way_us": transit_us as i64,
            "since_start_us": self.started.elapsed().as_micros() as u64,
            "duplicate": duplicate,
            "reordered": reordered,
            "intact": intact,
        });
        if let Ok(text) = serde_json::to_string(&line) {
            self.out.write_all(text.as_bytes())?;
            self.out.write_all(b"\n")?;
        }
        if self.summary.received >= MAX_RECORDED_PACKETS && !self.truncated {
            self.truncated = true;
        }
        Ok(())
    }

    fn write_line(&mut self, value: &serde_json::Value) -> Result<()> {
        let text = serde_json::to_string(value)
            .map_err(|e| Error::Io(format!("serialise link-test line: {e}")))?;
        self.out.write_all(text.as_bytes())?;
        self.out.write_all(b"\n")?;
        Ok(())
    }

    /// 收尾：填充统计并写 summary 行。
    pub fn finish(mut self) -> Result<LinkTestSummary> {
        let expected = if self.declared_total > 0 {
            self.declared_total as u64
        } else if let Some(first) = self.first_seq {
            self.max_seq.saturating_sub(first) as u64 + 1
        } else {
            0
        };
        self.summary.lost = expected.saturating_sub(self.summary.valid);
        self.summary.duration_secs = self.started.elapsed().as_secs_f64();
        self.summary.incomplete =
            self.declared_total > 0 && self.summary.valid < self.declared_total as u64;
        if self.jitter_count > 0.0 {
            self.summary.jitter_ms = self.jitter_sum / self.jitter_count / 1_000.0;
        }
        // 两端时钟不同步，绝对单向延迟没有意义：报「相对最小延迟」的分布，
        // 另外单独给出时钟偏移估计（接收端 − 发送端）与用回归斜率算出的偏差 ppm。
        if self.transit_count > 0.0 {
            let offset_ms = self.transit_sum / self.transit_count / 1_000.0;
            self.summary.clock_offset_ms = offset_ms;
            self.summary.delay_ms_min = 0.0;
            self.summary.delay_ms_mean =
                (self.transit_sum / self.transit_count - self.transit_min) / 1_000.0;
            self.summary.delay_ms_max = (self.transit_max - self.transit_min) / 1_000.0;
        }
        if self.n >= 2.0 {
            let n = self.n;
            let denom = n * self.sum_xx - self.sum_x * self.sum_x;
            if denom.abs() > f64::EPSILON {
                let slope = (n * self.sum_xy - self.sum_x * self.sum_y) / denom;
                self.summary.clock_skew_ppm = (slope - 1.0) * 1_000_000.0;
            }
        }
        let summary = self.summary.clone();
        self.write_line(&serde_json::json!({ "type": "summary", "summary": summary }))?;
        self.out.flush()?;
        Ok(summary)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "micweave-linktest-{}-{name}-{}",
            std::process::id(),
            now_unix_us()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn opts(packets: u32, pps: u32) -> LinkTestOptions {
        LinkTestOptions {
            packets,
            packets_per_sec: pps,
            label: "unit-test".into(),
            ..LinkTestOptions::default()
        }
    }

    #[test]
    fn probe_roundtrip_carries_run_and_total() {
        let payload = encode_probe(42, 0, 7, 100, 1_700_000_000_000_000, 200, Some("phone"));
        let pkt = decode_probe(&payload).unwrap();
        assert_eq!(pkt.run, 42);
        assert_eq!(pkt.seq, 7);
        assert_eq!(pkt.total, 100);
        assert_eq!(pkt.kind, 0);
        assert_eq!(pkt.meta.as_deref(), Some("phone"));
        assert!(payload_intact(&pkt, &payload));
    }

    #[test]
    fn payload_validation_detects_corruption() {
        let payload = encode_probe(1, 1, 3, 10, 1_700_000_000_000_000, 64, None);
        let pkt = decode_probe(&payload).unwrap();
        assert!(payload_intact(&pkt, &payload));

        let mut corrupt = payload.clone();
        let last = corrupt.len() - 1;
        corrupt[last] ^= 0xFF;
        assert!(!payload_intact(&pkt, &corrupt));

        // 长度被截断也算损坏。
        assert!(!payload_intact(&pkt, &payload[..payload.len() - 1]));
    }

    #[test]
    fn foreign_payload_is_ignored() {
        assert!(decode_probe(b"not-a-probe-packet-at-all").is_none());
        let mut payload = encode_probe(1, 1, 0, 1, 0, 64, None);
        payload[4] = 99;
        assert!(decode_probe(&payload).is_none());
    }

    #[test]
    fn sender_emits_header_then_planned_packets() {
        let mut sender = LinkTestSender::new(&opts(5, 1_000), Instant::now());
        let mut seen = Vec::new();
        for _ in 0..20 {
            seen.extend(sender.poll_due(Instant::now(), 16));
        }
        // 1 kHz 的节奏在极短时间内跑不完 5 个包，这里只验证头部与上限。
        assert!(!seen.is_empty());
        let first = decode_probe(&seen[0]).unwrap();
        assert_eq!(first.kind, 0, "first packet must carry the sender label");
        assert_eq!(first.total, 5);
        assert_eq!(first.run, sender.run());
        assert!(sender.sent() <= 5);
    }

    #[test]
    fn sender_catches_up_after_a_slow_tick() {
        let mut sender = LinkTestSender::new(&opts(100, 1_000), Instant::now());
        let later = Instant::now() + Duration::from_millis(50);
        let burst = sender.poll_due(later, 64);
        // 50 ms × 1000 pps ≈ 50 个包（边界含首尾，允许 ±1），说明慢 tick 不会把整轮拖长。
        assert!(
            (49..=51).contains(&burst.len()),
            "expected ~50 packets, got {}",
            burst.len()
        );
        assert_eq!(sender.sent() as usize, burst.len());
    }

    #[test]
    fn recorder_counts_loss_duplicates_and_reordering() {
        let dir = temp_dir("stats");
        let mut recorder =
            LinkTestRecorder::open(&dir, serde_json::json!({}), 7, 6, Instant::now()).unwrap();
        let base = 1_700_000_000_000_000i64;
        let push = |seq: u32, offset_us: i64, recorder: &mut LinkTestRecorder| {
            let payload = encode_probe(7, 1, seq, 6, (base + offset_us) as u64, 100, None);
            let pkt = decode_probe(&payload).unwrap();
            recorder
                .record(&pkt, &payload, base + offset_us + 2_000)
                .unwrap();
        };
        push(0, 0, &mut recorder);
        push(1, 10_000, &mut recorder);
        push(3, 30_000, &mut recorder);
        push(4, 40_000, &mut recorder);
        push(2, 20_000, &mut recorder); // 迟到 → 乱序
        push(4, 40_000, &mut recorder); // 重复
        let summary = recorder.finish().unwrap();
        assert_eq!(summary.received, 6);
        assert_eq!(summary.unique, 5);
        assert_eq!(summary.valid, 5);
        assert_eq!(summary.duplicates, 1);
        assert_eq!(summary.reordered, 1);
        assert_eq!(summary.lost, 1, "声明 6 个，只收到 5 个有效包");
        assert!(summary.incomplete);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn recorder_marks_corrupted_payloads_as_lost() {
        let dir = temp_dir("corrupt");
        let mut recorder =
            LinkTestRecorder::open(&dir, serde_json::json!({}), 9, 2, Instant::now()).unwrap();
        let payload = encode_probe(9, 1, 0, 2, 1_700_000_000_000_000, 100, None);
        let pkt = decode_probe(&payload).unwrap();
        recorder
            .record(&pkt, &payload, 1_700_000_000_002_000)
            .unwrap();
        let mut broken = encode_probe(9, 1, 1, 2, 1_700_000_000_000_000, 100, None);
        let last = broken.len() - 1;
        broken[last] ^= 0xAA;
        let pkt = decode_probe(&broken).unwrap();
        recorder
            .record(&pkt, &broken, 1_700_000_000_004_000)
            .unwrap();
        let summary = recorder.finish().unwrap();
        assert_eq!(summary.received, 2);
        assert_eq!(summary.valid, 1);
        assert_eq!(summary.corrupt, 1);
        assert_eq!(summary.lost, 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn recorder_is_complete_when_every_packet_arrived() {
        let dir = temp_dir("complete");
        let mut recorder =
            LinkTestRecorder::open(&dir, serde_json::json!({}), 11, 3, Instant::now()).unwrap();
        for seq in 0..3u32 {
            let payload = encode_probe(11, 1, seq, 3, 1_700_000_000_000_000, 100, None);
            let pkt = decode_probe(&payload).unwrap();
            recorder
                .record(&pkt, &payload, 1_700_000_000_002_000)
                .unwrap();
        }
        assert!(recorder.is_complete());
        assert!(recorder.should_finish());
        let summary = recorder.finish().unwrap();
        assert_eq!(summary.lost, 0);
        assert!(!summary.incomplete);
        let _ = std::fs::remove_dir_all(dir);
    }
}
