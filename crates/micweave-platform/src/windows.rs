//! Windows audio adapter: third-party virtual audio device integration and system loopback.
//!
//! MicWeave does **not** ship a kernel audio driver. Windows has no user-mode API to create an
//! audio endpoint, so a virtual microphone must come from an existing third-party virtual audio
//! device driver that the user installs (VB-Audio Virtual Cable, VoiceMeeter, Virtual Audio
//! Cable, …). MicWeave renders remote/processed audio into the device's *playback* endpoint and
//! applications record from its paired *capture* endpoint, which is the virtual microphone.
//!
//! System loopback capture uses WASAPI shared-mode loopback (`micweave-audio::loopback`) and
//! needs no virtual device at all.

use micweave_core::Result;
use serde::{Deserialize, Serialize};

/// Product name fragments of known third-party virtual audio devices (playback endpoints).
pub const KNOWN_VIRTUAL_PLAYBACK_FRAGMENTS: &[&str] = &[
    "CABLE Input",
    "VoiceMeeter Input",
    "VoiceMeeter Aux Input",
    "Virtual Audio Cable",
    "Virtual Audio",
    "VB-Audio",
];

/// Device that MicWeave recommends on Windows when nothing is installed yet.
pub const RECOMMENDED_PLAYBACK_DEVICE: &str = "CABLE Input (VB-Audio Virtual Cable)";
/// Paired capture endpoint users select as their microphone.
pub const RECOMMENDED_CAPTURE_DEVICE: &str = "CABLE Output (VB-Audio Virtual Cable)";
/// Download page of the recommended device.
pub const RECOMMENDED_VENDOR_URL: &str = "https://vb-audio.com/Cable/";

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct VirtualDeviceStatus {
    /// A known third-party virtual audio device is present.
    pub installed: bool,
    /// Playback endpoint MicWeave renders into.
    pub sink_name: Option<String>,
    /// Capture endpoint applications select as their microphone.
    pub mic_name: Option<String>,
    /// Product that provides the device (VB-CABLE, VoiceMeeter, …).
    pub provider: Option<String>,
}

/// Resolve the product name from a device name fragment.
fn provider_for(name: &str) -> &'static str {
    let lower = name.to_lowercase();
    // VoiceMeeter and Virtual Audio Cable names also contain "VB-Audio"/"cable", so the more
    // specific products must be checked first.
    if lower.contains("voicemeeter") {
        "VoiceMeeter"
    } else if lower.contains("virtual audio cable") {
        "Virtual Audio Cable"
    } else if lower.contains("cable") || lower.contains("vb-audio") {
        "VB-Audio Virtual Cable"
    } else {
        "third-party virtual audio device"
    }
}

/// Detect an installed third-party virtual audio device.
///
/// Installed devices appear as ordinary WASAPI endpoints, so this only inspects the CPAL
/// output/capture lists. It never fails: no audio hardware simply means "not installed".
pub fn detect_virtual_device() -> VirtualDeviceStatus {
    let outputs = micweave_audio::list_output_devices().unwrap_or_default();
    let inputs = micweave_audio::list_input_devices().unwrap_or_default();

    let Some(sink) = outputs.into_iter().find(|d| {
        KNOWN_VIRTUAL_PLAYBACK_FRAGMENTS
            .iter()
            .any(|f| d.name.to_lowercase().contains(&f.to_lowercase()))
    }) else {
        return VirtualDeviceStatus::default();
    };

    // VB-CABLE style pairs: "... Input ..." (playback) ↔ "... Output ..." (capture).
    let paired_capture = sink.name.replace("Input", "Output");
    let mic_name = inputs
        .iter()
        .find(|d| d.name == paired_capture)
        .map(|d| d.name.clone())
        .or_else(|| {
            inputs
                .iter()
                .find(|d| {
                    KNOWN_VIRTUAL_PLAYBACK_FRAGMENTS
                        .iter()
                        .any(|f| d.name.to_lowercase().contains(&f.to_lowercase()))
                })
                .map(|d| d.name.clone())
        });

    VirtualDeviceStatus {
        installed: true,
        provider: Some(provider_for(&sink.name).to_string()),
        sink_name: Some(sink.name),
        mic_name,
    }
}

/// Human-readable installation guidance for the recommended third-party device.
pub fn install_guidance() -> String {
    format!(
        "Windows has no user-mode API for creating an audio endpoint and MicWeave does not ship a \
         kernel driver. Install a third-party virtual audio device (recommended: VB-Audio Virtual \
         Cable, {RECOMMENDED_VENDOR_URL}), reboot, then select '{RECOMMENDED_CAPTURE_DEVICE}' as \
         the microphone in the target application. MicWeave renders into \
         '{RECOMMENDED_PLAYBACK_DEVICE}'."
    )
}

/// Whether a virtual audio device is usable right now.
pub fn virtual_mic_available() -> bool {
    detect_virtual_device().installed
}

/// Validate that a configured Windows virtual microphone endpoint exists.
pub fn resolve_virtual_mic_sink(requested: Option<&str>) -> Result<String> {
    let status = detect_virtual_device();
    match (requested, status.sink_name) {
        (Some(name), Some(detected)) if name.eq_ignore_ascii_case(&detected) => Ok(detected),
        (Some(name), _) => Ok(name.to_string()),
        (None, Some(detected)) => Ok(detected),
        (None, None) => Err(micweave_core::Error::Device(install_guidance())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detection_never_panics_and_is_self_consistent() {
        let status = detect_virtual_device();
        if status.installed {
            assert!(status.sink_name.is_some());
            assert!(status.provider.is_some());
        } else {
            assert!(status.sink_name.is_none());
        }
    }

    #[test]
    fn provider_is_recognised_from_device_name() {
        assert_eq!(
            provider_for("CABLE Input (VB-Audio Virtual Cable)"),
            "VB-Audio Virtual Cable"
        );
        assert_eq!(
            provider_for("VoiceMeeter Input (VB-Audio VoiceMeeter)"),
            "VoiceMeeter"
        );
        assert_eq!(
            provider_for("Line 1 (Virtual Audio Cable)"),
            "Virtual Audio Cable"
        );
    }

    #[test]
    fn guidance_mentions_third_party_device_and_no_driver() {
        let text = install_guidance();
        assert!(text.contains("does not ship a kernel driver"), "{text}");
        assert!(text.contains("VB-Audio"), "{text}");
    }

    #[test]
    fn resolve_prefers_detected_device_unless_overridden() {
        let detected = detect_virtual_device();
        match (&detected.sink_name, resolve_virtual_mic_sink(None)) {
            (Some(name), Ok(chosen)) => assert_eq!(name, &chosen),
            (None, Err(e)) => assert!(e.to_string().contains("VB-Audio")),
            _ => panic!("resolve_virtual_mic_sink disagrees with detection"),
        }
        assert_eq!(
            resolve_virtual_mic_sink(Some("Custom CABLE Input")).unwrap(),
            "Custom CABLE Input"
        );
    }
}
