//! 原始采样环形缓冲：把 AEC 的「参考」与「近端」按到达顺序存下来，
//! 供诊断报告导出成 WAV 做离线复现。
//!
//! 两条信号的定义（0.3.3 起，与界面/报告/文件名保持一致）：
//!
//! * **参考**（`-ref.wav`）= 本机**混音之后、写进输出设备**的设备级样本（电脑实际放出来的声音）；
//! * **近端**（`-mic.wav`）= 该客户端上传并解码后的音频（进 AEC 之前）。
//!
//! 两者都不是「本机麦克风」——服务端电脑通常没有麦克风。
//!
//! **采样率跟随会话（48 kHz 等原始采样率），不重采样、不调增益**：写出的样本就是链路
//! 里真实流动的样本（只做 f32 → i16 的量化），因此波形、电平、噪声底都能直接拿去分析。
//! 早期版本在这里固定降到 16 kHz，离线比对时噪声底与高频残留都会被重采样掩盖，故改掉。
//!
//! 只保留最近 [`PCM_SECONDS`] 秒（10 s × 48000 × 2 B ≈ 960 KB 每条信号），
//! 更早的部分会被覆盖；快照里带上「被覆盖的样本数」，报告据此写明截断位置，不静默丢弃。

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Mutex;

/// AEC 分析采样率（16 kHz）。只在调用方没给出会话采样率时兜底。
pub const PCM_RATE: u32 = 16_000;

/// 每条信号保留的秒数（10 s × 48000 × 2 B ≈ 960 KB）。
pub const PCM_SECONDS: f64 = 10.0;

/// 一份原始采样快照（原始采样率 · 单声道 i16）。
#[derive(Debug, Clone)]
pub struct PcmSnapshot {
    pub sample_rate: u32,
    /// 远端参考（本机写进输出设备的设备级样本）。
    pub reference: Vec<i16>,
    /// 近端（该客户端上传并解码后的音频，进 AEC 之前）。
    pub mic: Vec<i16>,
    /// 实际时间跨度（秒，取两条信号里较长的）。
    pub seconds: f64,
    /// 因环形缓冲被覆盖掉的更早样本数（>0 = 文件缺了开头那一段，报告要写明）。
    pub dropped_reference_samples: u64,
    pub dropped_mic_samples: u64,
}

impl PcmSnapshot {
    pub fn is_empty(&self) -> bool {
        self.reference.is_empty() && self.mic.is_empty()
    }
}

struct Inner {
    capacity: usize,
    sample_rate: u32,
    reference: VecDeque<i16>,
    mic: VecDeque<i16>,
    pushed_reference: u64,
    pushed_mic: u64,
}

/// 线程安全的原始采样缓冲（AEC 线程写，诊断导出线程读）。
pub struct AecPcmTap {
    inner: Mutex<Inner>,
}

impl Default for AecPcmTap {
    fn default() -> Self {
        Self::new(PCM_SECONDS, PCM_RATE)
    }
}

impl AecPcmTap {
    /// `seconds` = 每条信号保留的时长，`sample_rate` = **会话原始采样率**（不重采样）。
    pub fn new(seconds: f64, sample_rate: u32) -> Self {
        let rate = if sample_rate == 0 {
            PCM_RATE
        } else {
            sample_rate
        };
        let capacity = (seconds.max(0.0) * rate as f64).round() as usize;
        Self {
            inner: Mutex::new(Inner {
                capacity,
                sample_rate: rate,
                reference: VecDeque::with_capacity(capacity),
                mic: VecDeque::with_capacity(capacity),
                pushed_reference: 0,
                pushed_mic: 0,
            }),
        }
    }

    /// 写入一段远端参考（本机写进输出设备的设备级样本，原始采样率）。
    pub fn push_reference(&self, reference: &[f32]) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        let capacity = inner.capacity;
        if capacity == 0 {
            return;
        }
        for &s in reference {
            push_capped(&mut inner.reference, capacity, to_i16(s));
        }
        inner.pushed_reference += reference.len() as u64;
    }

    /// 写入一段近端（该客户端上传并解码后的音频，原始采样率，进 AEC 之前）。
    pub fn push_mic(&self, mic: &[f32]) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        let capacity = inner.capacity;
        if capacity == 0 {
            return;
        }
        for &s in mic {
            push_capped(&mut inner.mic, capacity, to_i16(s));
        }
        inner.pushed_mic += mic.len() as u64;
    }

    /// 拷贝出当前缓冲（最多 [`PCM_SECONDS`] 秒）。
    pub fn snapshot(&self) -> PcmSnapshot {
        let Ok(inner) = self.inner.lock() else {
            return PcmSnapshot {
                sample_rate: PCM_RATE,
                reference: Vec::new(),
                mic: Vec::new(),
                seconds: 0.0,
                dropped_reference_samples: 0,
                dropped_mic_samples: 0,
            };
        };
        let mic: Vec<i16> = inner.mic.iter().copied().collect();
        let reference: Vec<i16> = inner.reference.iter().copied().collect();
        PcmSnapshot {
            sample_rate: inner.sample_rate,
            seconds: mic.len().max(reference.len()) as f64 / inner.sample_rate as f64,
            dropped_reference_samples: inner
                .pushed_reference
                .saturating_sub(reference.len() as u64),
            dropped_mic_samples: inner.pushed_mic.saturating_sub(mic.len() as u64),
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
        let tap = AecPcmTap::new(0.01, 16_000); // 160 样本
        let mic = vec![0.5f32; 100];
        let far = vec![0.25f32; 100];
        tap.push_mic(&mic);
        tap.push_reference(&far);
        tap.push_mic(&mic);
        tap.push_reference(&far);
        let snap = tap.snapshot();
        assert_eq!(snap.mic.len(), 160);
        assert_eq!(snap.reference.len(), 160);
        assert!((snap.seconds - 0.01).abs() < 1e-9);
        // 被覆盖掉的样本数要如实报出来（报告据此写截断说明）。
        assert_eq!(snap.dropped_mic_samples, 40);
        assert_eq!(snap.dropped_reference_samples, 40);
    }

    #[test]
    fn keeps_the_original_sample_rate() {
        let tap = AecPcmTap::new(1.0, 48_000);
        tap.push_mic(&[0.1; 960]);
        tap.push_reference(&[0.2; 960]);
        let snap = tap.snapshot();
        assert_eq!(snap.sample_rate, 48_000);
        assert_eq!(snap.mic.len(), 960);
        assert!((snap.seconds - 0.02).abs() < 1e-9);
        assert_eq!(snap.dropped_mic_samples, 0);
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
