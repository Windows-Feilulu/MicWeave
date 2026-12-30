//! Platform adapters for virtual audio devices and system loopback.
//!
//! * Windows: WASAPI loopback (in `micweave-audio`) plus detection of third-party virtual audio
//!   devices (VB-CABLE, VoiceMeeter, …). MicWeave does not ship a kernel driver.
//! * Linux: PipeWire virtual source/sink management via `pw-loopback`.
//! * macOS: BlackHole HAL plugin integration and system audio capture guidance.
//! * Android/iOS: no system virtual device; capture/playback endpoints only.

pub mod linux;
pub mod linux_loopback;
pub mod macos;
pub mod mobile;
pub mod windows;

use micweave_core::{Capabilities, Os, VirtualMicSupport};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlatformReport {
    pub capabilities: Capabilities,
    pub virtual_mic_available: bool,
    pub virtual_mic_detail: String,
    pub system_loopback_available: bool,
    pub notes: Vec<String>,
}

/// Detect the virtual microphone/loopback availability of the current host.
pub fn report() -> PlatformReport {
    let capabilities = Capabilities::current_platform();
    let mut notes = Vec::new();
    let (available, detail) = match capabilities.os {
        Os::Windows => {
            let status = windows::detect_virtual_device();
            if status.installed {
                (
                    true,
                    format!(
                        "third-party virtual audio device detected: {} (playback '{}', microphone '{}')",
                        status.provider.as_deref().unwrap_or("unknown provider"),
                        status.sink_name.as_deref().unwrap_or("?"),
                        status.mic_name.as_deref().unwrap_or("?")
                    ),
                )
            } else {
                notes.push(windows::install_guidance());
                (
                    false,
                    "no third-party virtual audio device installed".to_string(),
                )
            }
        }
        Os::Linux => {
            let bin = linux::find_pipewire_tool("pw-loopback");
            match bin {
                Ok(path) => (
                    true,
                    format!(
                        "PipeWire virtual source/sink via {} (user-space, no kernel module)",
                        path.display()
                    ),
                ),
                Err(_) => {
                    notes.push("Install pipewire and pipewire-bin (pw-loopback, pw-cli) to create virtual devices.".into());
                    (false, "pw-loopback not found in PATH".to_string())
                }
            }
        }
        Os::Macos => {
            let found = macos::detect_blackhole();
            if found.is_empty() {
                notes.push("Install BlackHole (brew install blackhole-2ch) to expose a virtual microphone / loopback device.".into());
                (false, "BlackHole HAL plugin not detected".to_string())
            } else {
                (true, format!("BlackHole detected: {}", found.join(", ")))
            }
        }
        Os::Android | Os::Ios | Os::Other => {
            notes.push(
                "Mobile platforms do not provide system-wide virtual audio devices; MicWeave runs as a capture/playback endpoint.".into(),
            );
            (false, "unsupported on this platform".to_string())
        }
    };
    let system_loopback_available = match capabilities.os {
        Os::Windows => true, // WASAPI loopback
        Os::Linux => {
            linux::find_pipewire_tool("pw-cli").is_ok()
                || linux::find_pipewire_tool("pw-record").is_ok()
        }
        Os::Macos => {
            capabilities.system_loopback
                && (!macos::detect_blackhole().is_empty() || macos::screen_capture_available())
        }
        _ => false,
    };
    PlatformReport {
        capabilities,
        virtual_mic_available: available,
        virtual_mic_detail: detail,
        system_loopback_available,
        notes,
    }
}

/// Whether the platform can create a virtual microphone without external software.
pub fn virtual_mic_supported() -> bool {
    matches!(
        Capabilities::current_platform().virtual_mic,
        VirtualMicSupport::Native | VirtualMicSupport::RequiresExternalDriver
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_has_consistent_capabilities() {
        let r = report();
        assert_eq!(r.capabilities.os, Capabilities::current_platform().os);
        if r.capabilities.mobile {
            assert!(!r.virtual_mic_available);
            assert!(!r.notes.is_empty());
        }
    }

    #[test]
    fn mobile_has_no_virtual_mic() {
        assert!(!mobile::supports_virtual_mic());
    }
}
