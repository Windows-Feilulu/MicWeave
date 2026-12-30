//! Linux system-audio loopback capture through the PipeWire monitor of a sink.
//!
//! `pw-record --target <sink>.monitor --format f32 -` streams raw little-endian f32 PCM on
//! stdout; a reader thread forwards it into the same lock-free ring buffer the CPAL sources use,
//! so the engine sees an ordinary [`AudioSource`]. This is the far-end reference required by
//! system-level AEC and the "speaker → virtual microphone" route on Linux.
//!
//! The module is compiled on every platform so the code is type-checked by the regular test
//! suite; opening a monitor source only succeeds where PipeWire's `pw-record` exists.

use micweave_core::{ring_buffer, AudioFormat, AudioSource, Error, Result, RingConsumer};
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// PipeWire converts every source to this format, which keeps the engine contract simple.
pub const CAPTURE_RATE: u32 = 48_000;
pub const CAPTURE_CHANNELS: u16 = 2;
/// Frames read per syscall (1 KiB of f32 samples per channel).
const READ_CHUNK_FRAMES: usize = 1024;

pub struct PipewireMonitorSource {
    format: AudioFormat,
    target: String,
    consumer: RingConsumer<f32>,
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
    dropped: Arc<AtomicU64>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl PipewireMonitorSource {
    /// Capture the monitor of `sink`, or of the default sink when `None`.
    pub fn open(sink: Option<&str>) -> Result<Self> {
        let sink = match sink {
            Some(name) if !name.trim().is_empty() => name.trim().to_string(),
            _ => crate::linux::resolve_default_sink().map_err(Error::Device)?,
        };
        let target = crate::linux::monitor_source(&sink);
        let exe = crate::linux::find_pipewire_tool("pw-record").map_err(|e| {
            Error::Device(format!(
                "{e}; install pipewire and pipewire-utils for system loopback capture"
            ))
        })?;
        let args = crate::linux::pw_record_stdout_args(&target, CAPTURE_RATE, CAPTURE_CHANNELS);
        let mut child = Command::new(&exe)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| Error::Device(format!("spawn {}: {e}", exe.display())))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| Error::Device("pw-record stdout is unavailable".into()))?;

        let format = AudioFormat::new(CAPTURE_RATE, CAPTURE_CHANNELS);
        let capacity = CAPTURE_RATE as usize * CAPTURE_CHANNELS as usize * 2;
        let (mut producer, consumer) = ring_buffer::<f32>(capacity);
        let stop = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicU64::new(0));
        let child = Arc::new(Mutex::new(Some(child)));

        let thread_stop = stop.clone();
        let thread_dropped = dropped.clone();
        let thread_child = child.clone();
        let thread_target = target.clone();
        let (ready_tx, ready_rx) = sync_channel::<Result<()>>(1);
        let join = std::thread::Builder::new()
            .name("pipewire-loopback".into())
            .spawn(move || {
                let mut reader = stdout;
                let mut buf = vec![0u8; READ_CHUNK_FRAMES * CAPTURE_CHANNELS as usize * 4];
                let mut started = false;
                loop {
                    if thread_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    match reader.read(&mut buf) {
                        Ok(0) => {
                            if !started {
                                let _ = ready_tx.send(Err(Error::Device(format!(
                                    "pw-record for '{thread_target}' produced no audio; \
                                     check the sink name and that PipeWire is running"
                                ))));
                            }
                            break;
                        }
                        Ok(n) => {
                            if !started {
                                started = true;
                                let _ = ready_tx.send(Ok(()));
                            }
                            let mut dropped_here = 0usize;
                            for sample in buf[..n].chunks_exact(4) {
                                let value = f32::from_le_bytes([
                                    sample[0], sample[1], sample[2], sample[3],
                                ]);
                                if !producer.push(value) {
                                    dropped_here += 1;
                                }
                            }
                            if dropped_here > 0 {
                                thread_dropped.fetch_add(dropped_here as u64, Ordering::Relaxed);
                            }
                        }
                        Err(e) => {
                            if !started {
                                let _ = ready_tx.send(Err(Error::Device(format!(
                                    "read pw-record stdout: {e}"
                                ))));
                            }
                            break;
                        }
                    }
                }
                if let Ok(mut slot) = thread_child.lock() {
                    if let Some(mut child) = slot.take() {
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                }
            })
            .map_err(|e| Error::Device(format!("spawn loopback reader: {e}")))?;

        let first = ready_rx.recv_timeout(Duration::from_secs(5));
        match first {
            Ok(Ok(())) => Ok(Self {
                format,
                target,
                consumer,
                stop,
                child,
                dropped,
                join: Some(join),
            }),
            Ok(Err(e)) => {
                if let Ok(mut slot) = child.lock() {
                    if let Some(mut child) = slot.take() {
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                }
                Err(e)
            }
            Err(_) => {
                if let Ok(mut slot) = child.lock() {
                    if let Some(mut child) = slot.take() {
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                }
                Err(Error::Timeout)
            }
        }
    }

    /// Monitor source that is being captured (e.g. `alsa_output.pci.monitor`).
    pub fn target(&self) -> &str {
        &self.target
    }

    pub fn format(&self) -> AudioFormat {
        self.format
    }

    /// Samples dropped because the pipeline did not drain the ring buffer fast enough.
    pub fn dropped_samples(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

impl AudioSource for PipewireMonitorSource {
    fn name(&self) -> &str {
        "pipewire-monitor"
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
}

impl Drop for PipewireMonitorSource {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Killing pw-record closes the pipe, which unblocks the reader thread.
        if let Ok(mut slot) = self.child.lock() {
            if let Some(mut child) = slot.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_without_pipewire_reports_clean_error() {
        if crate::linux::find_pipewire_tool("pw-record").is_ok() {
            return; // A real PipeWire host is required for the rest of this test.
        }
        match PipewireMonitorSource::open(Some("no.such.sink")) {
            Ok(_) => panic!("pw-record should be missing on a host without PipeWire"),
            Err(e) => assert!(!e.to_string().is_empty()),
        }
    }
}
