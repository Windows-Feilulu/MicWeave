//! 原始采样环形缓冲：把 AEC 的「远端参考」与「近端麦克风」按 hop 存下来，
//! 供诊断报告导出成 WAV 做离线复现。
//!
//! 只保留最近 [`PCM_SECONDS`] 秒（16 kHz / 16 bit / 单声道 ≈ 320 KB 每条信号），
//! 导出时由调用方决定写盘位置；不参与任何音频处理路径。

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Mutex;

/// 与 AEC 引擎一致的分析采样率。
pub const PCM_RATE: u32 = 16_000;

/// 每条信号保留的秒数（体积上限：10 s × 16000 × 2 B = 320 KB）。
pub const PCM_SECONDS: f64 = 10.0;

/// 一份原始采样快照（16 kHz 单声道 i16）。
#[derive(Debug, Clone)]
pub struct PcmSnapshot {
    pub sample_rate: u32,
    /// 远端参考（该客户端上传的音频）。
    pub reference: Vec<i16>,
    /// 近端麦克风（进 AEC 之前）。
    pub mic: Vec<i16>,
    /// 实际时间跨度（秒）。
    pub seconds: f64,
}

impl PcmSnapshot {
    pub fn is_empty(&self) -> bool {
        self.reference.is_empty() && self.mic.is_empty()
    }
}

struct Inner {
    capacity: usize,
    reference: VecDeque<i16>,
    mic: VecDeque<i16>,
}

/// 线程安全的原始采样缓冲（AEC 线程写，诊断导出线程读）。
pub struct AecPcmTap {
    inner: Mutex<Inner>,
}

impl Default for AecPcmTap {
    fn default() -> Self {
        Self::new(PCM_SECONDS)
    }
}

impl AecPcmTap {
    pub fn new(seconds: f64) -> Self {
        let capacity = (seconds.max(0.0) * PCM_RATE as f64).round() as usize;
        Self {
            inner: Mutex::new(Inner {
                capacity,
                reference: VecDeque::with_capacity(capacity),
                mic: VecDeque::with_capacity(capacity),
            }),
        }
    }

    /// 写入一对已对齐的 16 kHz 块（参考与近端长度相同）。
    pub fn push(&self, mic: &[f32], reference: &[f32]) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        if inner.capacity == 0 {
            return;
        }
        let n = mic.len().min(reference.len());
        let capacity = inner.capacity;
        for i in 0..n {
            push_capped(&mut inner.mic, capacity, to_i16(mic[i]));
            push_capped(&mut inner.reference, capacity, to_i16(reference[i]));
        }
    }

    /// 拷贝出当前缓冲（最多 [`PCM_SECONDS`] 秒）。
    pub fn snapshot(&self) -> PcmSnapshot {
        let Ok(inner) = self.inner.lock() else {
            return PcmSnapshot {
                sample_rate: PCM_RATE,
                reference: Vec::new(),
                mic: Vec::new(),
                seconds: 0.0,
            };
        };
        let mic: Vec<i16> = inner.mic.iter().copied().collect();
        let reference: Vec<i16> = inner.reference.iter().copied().collect();
        PcmSnapshot {
            sample_rate: PCM_RATE,
            seconds: mic.len().max(reference.len()) as f64 / PCM_RATE as f64,
            reference,
            mic,
        }
    }
}

fn push_capped(buf: &mut VecDeque<i16>, capacity: usize, value: i16) {
    if buf.len() == capacity {
        buf.pop_front();
    }
    buf.push_back(value);
}

fn to_i16(sample: f32) -> i16 {
    (sample.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16
}

/// 写 16 bit 单声道 WAV，返回文件字节数。
pub fn write_wav_i16(path: &Path, sample_rate: u32, samples: &[i16]) -> std::io::Result<u64> {
    let data_len = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // fmt 块长度
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // 单声道
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes()); // 字节率
    out.extend_from_slice(&2u16.to_le_bytes()); // 块对齐
    out.extend_from_slice(&16u16.to_le_bytes()); // 位深
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for sample in samples {
        out.extend_from_slice(&sample.to_le_bytes());
    }
    std::fs::write(path, &out)?;
    Ok(out.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_only_the_last_seconds() {
        let tap = AecPcmTap::new(0.01); // 160 样本
        let mic = vec![0.5f32; 100];
        let far = vec![0.25f32; 100];
        tap.push(&mic, &far);
        tap.push(&mic, &far);
        let snap = tap.snapshot();
        assert_eq!(snap.mic.len(), 160);
        assert_eq!(snap.reference.len(), 160);
        assert!((snap.seconds - 0.01).abs() < 1e-9);
    }

    #[test]
    fn wav_header_matches_pcm_payload() {
        let dir = std::env::temp_dir().join("micweave-tap-wav");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.wav");
        let samples = vec![0i16, 100, -100];
        let bytes = write_wav_i16(&path, PCM_RATE, &samples).unwrap();
        assert_eq!(bytes, 44 + 6);
        let data = std::fs::read(&path).unwrap();
        assert_eq!(&data[0..4], b"RIFF");
        assert_eq!(&data[8..12], b"WAVE");
        assert_eq!(
            u32::from_le_bytes([data[24], data[25], data[26], data[27]]),
            PCM_RATE
        );
        assert_eq!(u16::from_le_bytes([data[34], data[35]]), 16);
        assert_eq!(&data[44..], &[0u8, 0, 100, 0, 156, 255]);
    }
}
