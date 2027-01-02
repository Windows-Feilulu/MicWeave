//! Windows system-audio loopback capture (WASAPI shared-mode `AUDCLNT_STREAMFLAGS_LOOPBACK`).
//!
//! Captures whatever a render endpoint is playing, which is the far-end reference required for
//! system-level AEC and for the "speaker → virtual microphone" route. The endpoint can be the
//! system default or any render device chosen by name (AEC reference selection).

#![cfg(target_os = "windows")]

use micweave_core::{ring_buffer, AudioFormat, AudioSource, Error, Result, RingConsumer};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, BOOL, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK, DEVICE_STATE_ACTIVE,
    WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::Variant::VT_LPWSTR;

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

/// 本线程的 COM 套间生命周期守卫。
///
/// 必须在**整个采集线程的生命周期内**存活：`IMMDeviceEnumerator` / `IAudioClient` 都是
/// COM 对象，COM 一旦被反初始化（或者根本没初始化成功）再去 `CoCreateInstance` 就会直接
/// 失败（`0x800401F0 尚未调用 CoInitialize`）。曾经把它放进一个内层 `unsafe {}` 块里，
/// 块一结束就 `CoUninitialize`，于是回环永远打不开、AEC 永远「没有参考」。
struct ComGuard {
    /// 这次调用是否真的把本线程的 COM 引用计数 +1。
    ///
    /// `S_OK`（首次初始化）与 `S_FALSE`（本线程已初始化，引用计数仍 +1）都要在 Drop 时配对
    /// `CoUninitialize`；`RPC_E_CHANGED_MODE`（本线程已被别处以另一种套间模型初始化）没有 +1，
    /// 此时绝不能 -1，否则会把别人的 COM 反初始化掉。
    owned: bool,
}

impl ComGuard {
    fn init() -> Self {
        // SAFETY: 调用发生在创建 enumerator 的同一个线程上（采集线程），只影响本线程。
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self { owned: hr.is_ok() }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.owned {
            unsafe { CoUninitialize() };
        }
    }
}

pub struct WasapiLoopbackSource {
    format: AudioFormat,
    /// 实际打开的输出设备名（设备友好名；报告里如实写出「回环来自哪台设备」）。
    device_name: String,
    consumer: RingConsumer<f32>,
    stop: Arc<AtomicBool>,
    dropped: Arc<AtomicU64>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl WasapiLoopbackSource {
    /// 打开**系统默认**输出设备上的回环采集流。
    pub fn open_default() -> Result<Self> {
        Self::open(None)
    }

    /// 打开**指定输出设备**（设备友好名，支持大小写不敏感的子串匹配）上的回环采集流。
    pub fn open_by_name(name: &str) -> Result<Self> {
        Self::open(Some(name))
    }

    fn open(selector: Option<&str>) -> Result<Self> {
        let (producer, consumer) = ring_buffer::<f32>(48_000 * 2 * 2);
        let (tx, rx) = std::sync::mpsc::sync_channel::<Result<(AudioFormat, String)>>(1);
        let stop = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicU64::new(0));
        let thread_stop = stop.clone();
        let thread_dropped = dropped.clone();
        let selector = selector.map(|s| s.to_string());
        let join = std::thread::Builder::new()
            .name("wasapi-loopback".into())
            .spawn(move || {
                let init = run_capture(producer, thread_stop, thread_dropped, tx.clone(), selector);
                if let Err(e) = init {
                    let _ = tx.send(Err(e));
                }
            })
            .map_err(|e| Error::Device(format!("spawn loopback thread: {e}")))?;
        let (format, device_name) = rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| Error::Timeout)??;
        Ok(Self {
            format,
            device_name,
            consumer,
            stop,
            dropped,
            handle: Some(join),
        })
    }

    pub fn format(&self) -> AudioFormat {
        self.format
    }

    /// 回环取自哪台输出设备（设备友好名）。
    pub fn device_name(&self) -> &str {
        &self.device_name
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

/// 一台输出设备的友好名（`PKEY_Device_FriendlyName`，与 CPAL 枚举出来的名字一致）。
unsafe fn friendly_name(device: &IMMDevice) -> Result<String> {
    let store = device
        .OpenPropertyStore(STGM_READ)
        .map_err(|e| Error::Device(format!("OpenPropertyStore: {e}")))?;
    let value = store
        .GetValue(&PKEY_Device_FriendlyName)
        .map_err(|e| Error::Device(format!("GetValue(PKEY_Device_FriendlyName): {e}")))?;
    // `PROPVARIANT` 自己持有并在 drop 时释放字符串，所以这里只读、不手动释放。
    let raw = value.as_raw();
    let inner = raw.Anonymous.Anonymous;
    if inner.vt != VT_LPWSTR.0 {
        return Err(Error::Device(format!(
            "device name property has unexpected type {}",
            inner.vt
        )));
    }
    let ptr = inner.Anonymous.pwszVal;
    if ptr.is_null() {
        return Err(Error::Device("device name property is null".into()));
    }
    windows::core::PWSTR(ptr)
        .to_string()
        .map_err(|e| Error::Device(format!("device name is not valid UTF-16: {e}")))
}

/// 按名字找一台**活动的输出设备**（先精确匹配，再退化为大小写不敏感的包含匹配）。
///
/// 名字来自界面里的设备下拉框（CPAL 枚举，用的也是友好名），所以两者能对上；这也让
/// 「AEC 参考设备」在 Windows 上可以按名字挑，而不是只能用系统默认输出。
unsafe fn find_render_endpoint(enumerator: &IMMDeviceEnumerator, query: &str) -> Result<IMMDevice> {
    let collection = enumerator
        .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
        .map_err(|e| Error::Device(format!("enumerate render endpoints: {e}")))?;
    let count = collection
        .GetCount()
        .map_err(|e| Error::Device(format!("render endpoint count: {e}")))?;
    let needle = query.to_lowercase();
    let mut fallback: Option<IMMDevice> = None;
    for index in 0..count {
        let Ok(device) = collection.Item(index) else {
            continue;
        };
        let Ok(name) = friendly_name(&device) else {
            continue;
        };
        if name.eq_ignore_ascii_case(query) {
            return Ok(device);
        }
        if fallback.is_none() && name.to_lowercase().contains(&needle) {
            fallback = Some(device);
        }
    }
    fallback.ok_or_else(|| Error::Device(format!("render device '{query}' not found")))
}

fn run_capture(
    mut producer: micweave_core::RingProducer<f32>,
    stop: Arc<AtomicBool>,
    dropped: Arc<AtomicU64>,
    tx: std::sync::mpsc::SyncSender<Result<(AudioFormat, String)>>,
    selector: Option<String>,
) -> Result<()> {
    // 守卫必须活到本函数返回（即采集流的整个生命周期），不能放进内层块里。
    let _com = ComGuard::init();
    let mut inner = || -> Result<()> {
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .map_err(|e| Error::Device(format!("create MMDeviceEnumerator: {e}")))?;
            let device = match selector.as_deref() {
                Some(query) => find_render_endpoint(&enumerator, query)?,
                None => enumerator
                    .GetDefaultAudioEndpoint(eRender, eConsole)
                    .map_err(|e| Error::Device(format!("open default render endpoint: {e}")))?,
            };
            let resolved = friendly_name(&device)?;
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
            let _ = tx.send(Ok((format, resolved)));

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

    /// 从已打开的回环里尽量读一点样本（最多等 `window`；设备空闲时 WASAPI 仍按帧送静音包）。
    fn read_for_ms(src: &mut WasapiLoopbackSource, window: Duration) -> usize {
        let mut buf = vec![0.0f32; 1024];
        let mut total = 0usize;
        let deadline = std::time::Instant::now() + window;
        while std::time::Instant::now() < deadline {
            total += src.read(&mut buf).unwrap_or(0);
            std::thread::sleep(Duration::from_millis(10));
        }
        total
    }

    #[test]
    fn loopback_open_reports_device_or_clean_error() {
        match WasapiLoopbackSource::open_default() {
            Ok(mut src) => {
                assert!(src.format().sample_rate >= 8_000);
                assert!(src.format().channels >= 1);
                assert!(
                    !src.device_name().is_empty(),
                    "回环必须说清楚取自哪台输出设备"
                );
                // 回归：采集线程上的 COM 必须活到整条采流结束。
                //
                // 旧实现把 COM 守卫放进内层 `unsafe {}` 块，块一结束就 `CoUninitialize`，
                // 于是 `CoCreateInstance(MMDeviceEnumerator)` 直接失败（0x800401F0「尚未调用
                // CoInitialize」），回环永远打不开——客户端勾了 AEC、选了参考设备，界面却一直
                // 显示「未处理：没有参考」，AEC 整条透传。
                assert!(
                    read_for_ms(&mut src, Duration::from_millis(500)) > 0,
                    "回环打开后必须真的采到样本（否则 AEC 拿不到参考）"
                );
            }
            Err(e) => {
                // 没有输出设备的环境里打不开是合法的；但绝不能是 COM 没初始化。
                let msg = e.to_string();
                assert!(
                    !msg.contains("CoInitialize") && !msg.contains("0x800401F0"),
                    "COM 必须在采集线程上保持初始化：{msg}"
                );
            }
        }
    }

    /// 按名字打开：必须落在**下拉框里选的那台设备**上，并且真的能采到样本。
    #[test]
    fn opening_by_name_targets_the_requested_device() {
        let outputs = match crate::devices::list_output_devices() {
            Ok(devices) => devices,
            Err(_) => return,
        };
        // 有的虚拟端点会被别的进程独占（AUDCLNT_E_DEVICE_IN_USE），打不开是环境事实；
        // 只要有一台能打开，就必须是「名字一致 + 有样本」。
        for device in outputs.iter().take(8) {
            let Ok(mut src) = WasapiLoopbackSource::open_by_name(&device.name) else {
                continue;
            };
            assert_eq!(
                src.device_name(),
                device.name,
                "按名字打开必须落在同一台设备上（参考不能悄悄漂到别的设备）"
            );
            assert!(
                read_for_ms(&mut src, Duration::from_millis(300)) > 0,
                "按名字打开的回环也必须真的采到样本（{}）",
                device.name
            );
            return;
        }
    }

    /// 按名字选设备：名字不存在时必须干净地报错（不能悄悄退回默认设备，否则参考会错位）。
    #[test]
    fn unknown_loopback_device_is_reported_not_silently_defaulted() {
        match WasapiLoopbackSource::open_by_name("micweave-no-such-render-device") {
            Ok(src) => panic!("unexpectedly opened {:?}", src.device_name()),
            Err(e) => assert!(
                e.to_string().contains("not found") || !e.to_string().is_empty(),
                "unexpected error text: {e}"
            ),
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
