//! Windows system-audio loopback capture (WASAPI shared-mode `AUDCLNT_STREAMFLAGS_LOOPBACK`).
//!
//! Captures whatever the default render endpoint is playing, which is the far-end
//! reference required for system-level AEC and for the "speaker → virtual microphone" route.

#![cfg(target_os = "windows")]

use micweave_core::{ring_buffer, AudioFormat, AudioSource, Error, Result, RingConsumer};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use windows::Win32::Foundation::{CloseHandle, BOOL, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

const SUBTYPE_PCM: [u8; 16] = [
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71,
];
const SUBTYPE_IEEE_FLOAT: [u8; 16] = [
    0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SampleKind {
    F32,
    I16,
    I24Packed,
    I32,
}

struct ComGuard;

impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

pub struct WasapiLoopbackSource {
    format: AudioFormat,
    consumer: RingConsumer<f32>,
    stop: Arc<AtomicBool>,
    dropped: Arc<AtomicU64>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl WasapiLoopbackSource {
    /// Open a loopback capture stream on the default render endpoint.
    pub fn open_default() -> Result<Self> {
        let (producer, consumer) = ring_buffer::<f32>(48_000 * 2 * 2);
        let (tx, rx) = std::sync::mpsc::sync_channel::<Result<AudioFormat>>(1);
        let stop = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicU64::new(0));
        let thread_stop = stop.clone();
        let thread_dropped = dropped.clone();
        let join = std::thread::Builder::new()
            .name("wasapi-loopback".into())
            .spawn(move || {
                let init = run_capture(producer, thread_stop, thread_dropped, tx.clone());
                if let Err(e) = init {
                    let _ = tx.send(Err(e));
                }
            })
            .map_err(|e| Error::Device(format!("spawn loopback thread: {e}")))?;
        let format = rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| Error::Timeout)??;
        Ok(Self {
            format,
            consumer,
            stop,
            dropped,
            handle: Some(join),
        })
    }

    pub fn format(&self) -> AudioFormat {
        self.format
    }

    /// Samples dropped because the consumer was not draining the ring buffer fast enough.
    pub fn dropped_samples(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

impl AudioSource for WasapiLoopbackSource {
    fn name(&self) -> &str {
        "wasapi-loopback"
    }

    fn format(&self) -> AudioFormat {
        self.format
    }

    fn read(&mut self, out: &mut [f32]) -> Result<usize> {
        Ok(self.consumer.pop_slice(out))
    }

    fn buffered_samples(&self) -> usize {
        self.consumer.available()
    }

    fn overflow_samples(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

impl Drop for WasapiLoopbackSource {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn parse_format(mix_ptr: *const WAVEFORMATEX) -> Result<(AudioFormat, SampleKind)> {
    let wfx = unsafe { &*mix_ptr };
    let channels = wfx.nChannels;
    let rate = wfx.nSamplesPerSec;
    let bits = wfx.wBitsPerSample;
    let block_align = wfx.nBlockAlign as usize;
    if channels == 0 || rate < 8_000 {
        return Err(Error::Device(format!(
            "invalid WASAPI mix format: {channels} ch @ {rate} Hz"
        )));
    }
    let bytes_per_sample = block_align / channels as usize;
    let mut tag = wfx.wFormatTag;
    if tag == 0xFFFE && wfx.cbSize >= 22 {
        let ext = unsafe { &*(mix_ptr as *const WAVEFORMATEXTENSIBLE) };
        let sub = unsafe {
            let ptr = std::ptr::addr_of!(ext.SubFormat) as *const u8;
            std::slice::from_raw_parts(ptr, 16)
        };
        if sub == SUBTYPE_IEEE_FLOAT {
            tag = 3;
        } else if sub == SUBTYPE_PCM {
            tag = 1;
        }
    }
    let kind = match (tag, bits, bytes_per_sample) {
        (3, 32, 4) => SampleKind::F32,
        (1, 16, 2) => SampleKind::I16,
        (1, 24, 3) => SampleKind::I24Packed,
        (1, 24, 4) | (1, 32, 4) => SampleKind::I32,
        _ => {
            return Err(Error::Device(format!(
                "unsupported WASAPI mix format: tag=0x{tag:x} bits={bits} block_align={block_align}"
            )))
        }
    };
    Ok((AudioFormat::new(rate, channels), kind))
}

#[inline]
unsafe fn read_sample(data: *const u8, offset: usize, kind: SampleKind) -> f32 {
    match kind {
        SampleKind::F32 => {
            let p = data.add(offset) as *const f32;
            p.read_unaligned()
        }
        SampleKind::I16 => {
            let p = data.add(offset) as *const i16;
            p.read_unaligned() as f32 / 32768.0
        }
        SampleKind::I32 => {
            let p = data.add(offset) as *const i32;
            p.read_unaligned() as f32 / 2_147_483_648.0
        }
        SampleKind::I24Packed => {
            let b = std::slice::from_raw_parts(data.add(offset), 3);
            let raw = (b[0] as i32) | ((b[1] as i32) << 8) | ((b[2] as i32) << 16);
            let signed = if raw & 0x0080_0000 != 0 {
                raw | !0x00FF_FFFF
            } else {
                raw
            };
            signed as f32 / 8_388_608.0
        }
    }
}

fn run_capture(
    mut producer: micweave_core::RingProducer<f32>,
    stop: Arc<AtomicBool>,
    dropped: Arc<AtomicU64>,
    tx: std::sync::mpsc::SyncSender<Result<AudioFormat>>,
) -> Result<()> {
    unsafe {
        let init = CoInitializeEx(None, COINIT_MULTITHREADED);
        // S_FALSE means already initialized on this thread, which is fine.
        let _ = init;
        let _com = ComGuard;
    }
    let mut inner = || -> Result<()> {
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .map_err(|e| Error::Device(format!("create MMDeviceEnumerator: {e}")))?;
            let device = enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .map_err(|e| Error::Device(format!("open default render endpoint: {e}")))?;
            let client: IAudioClient = device
                .Activate(CLSCTX_ALL, None)
                .map_err(|e| Error::Device(format!("activate IAudioClient: {e}")))?;
            let mix_ptr = client
                .GetMixFormat()
                .map_err(|e| Error::Device(format!("GetMixFormat: {e}")))?;
            let (format, kind) = parse_format(mix_ptr)?;
            let event = CreateEventW(None, BOOL(0), BOOL(0), windows::core::PCWSTR::null())
                .map_err(|e| Error::Device(format!("create capture event: {e}")))?;
            let flags = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
            let init_res = client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                2_000_000, // 200 ms engine buffer
                0,
                mix_ptr,
                None,
            );
            CoTaskMemFree(Some(mix_ptr as *const core::ffi::c_void));
            init_res.map_err(|e| Error::Device(format!("IAudioClient::Initialize: {e}")))?;
            client
                .SetEventHandle(event)
                .map_err(|e| Error::Device(format!("SetEventHandle: {e}")))?;
            let capture: IAudioCaptureClient = client
                .GetService()
                .map_err(|e| Error::Device(format!("GetService IAudioCaptureClient: {e}")))?;
            client
                .Start()
                .map_err(|e| Error::Device(format!("start loopback capture: {e}")))?;
            let _ = tx.send(Ok(format));

            let ch = format.channels as usize;
            let block_align = ch * sample_bytes(kind);
            let mut data: *mut u8 = std::ptr::null_mut();
            while !stop.load(Ordering::Relaxed) {
                let wr = WaitForSingleObject(event, 50);
                if wr != WAIT_OBJECT_0 {
                    continue;
                }
                loop {
                    let next_frames = capture.GetNextPacketSize().unwrap_or(0);
                    if next_frames == 0 {
                        break;
                    }
                    let mut frames = 0u32;
                    let mut flags = 0u32;
                    if capture
                        .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
                        .is_err()
                    {
                        break;
                    }
                    if frames > 0 {
                        let silent = (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0;
                        let mut dropped_here = 0usize;
                        for f in 0..frames as usize {
                            for c in 0..ch {
                                let v = if silent || data.is_null() {
                                    0.0
                                } else {
                                    read_sample(
                                        data,
                                        f * block_align + c * sample_bytes(kind),
                                        kind,
                                    )
                                };
                                if !producer.push(v) {
                                    dropped_here += 1;
                                }
                            }
                        }
                        if dropped_here > 0 {
                            dropped.fetch_add(dropped_here as u64, Ordering::Relaxed);
                        }
                    }
                    let _ = capture.ReleaseBuffer(frames);
                }
            }
            let _ = client.Stop();
            let _ = CloseHandle(event);
            Ok(())
        }
    };
    let res = inner();
    if let Err(e) = &res {
        tracing::warn!(error = %e, "WASAPI loopback capture terminated early");
    }
    res
}

fn sample_bytes(kind: SampleKind) -> usize {
    match kind {
        SampleKind::F32 | SampleKind::I32 => 4,
        SampleKind::I16 => 2,
        SampleKind::I24Packed => 3,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_open_reports_device_or_clean_error() {
        match WasapiLoopbackSource::open_default() {
            Ok(src) => {
                assert!(src.format().sample_rate >= 8_000);
                assert!(src.format().channels >= 1);
            }
            Err(e) => assert!(!e.to_string().is_empty()),
        }
    }

    #[test]
    fn parses_float_mix_format() {
        let wfx = WAVEFORMATEX {
            wFormatTag: 3,
            nChannels: 2,
            nSamplesPerSec: 48_000,
            nAvgBytesPerSec: 384_000,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        let (fmt, kind) = parse_format(&wfx as *const _).unwrap();
        assert_eq!(fmt, AudioFormat::new(48_000, 2));
        assert_eq!(kind, SampleKind::F32);
    }

    #[test]
    fn rejects_unknown_mix_format() {
        let wfx = WAVEFORMATEX {
            wFormatTag: 0x1234,
            nChannels: 2,
            nSamplesPerSec: 48_000,
            nAvgBytesPerSec: 384_000,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        assert!(parse_format(&wfx as *const _).is_err());
    }
}
