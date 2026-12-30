//! macOS virtual audio adapter built around the BlackHole HAL plugin.
//!
//! macOS does not allow a user-space process to synthesize an audio device; the standard
//! route is a signed AudioServerPlugIn (HAL) bundle installed into
//! `/Library/Audio/Plug-Ins/HAL`. BlackHole is the actively maintained open-source option:
//! MicWeave plays remote audio into BlackHole's input side, and applications record from its
//! output side (the virtual microphone). System loopback uses the same device or, on
//! macOS 14+, ScreenCaptureKit / Core Audio process taps.

use micweave_audio::{list_input_devices, list_output_devices};

pub const HAL_PLUGINS_DIR: &str = "/Library/Audio/Plug-Ins/HAL";
pub const BREW_FORMULA: &str = "blackhole-2ch";

/// Names of installed BlackHole devices (input and output sides).
pub fn detect_blackhole() -> Vec<String> {
    let mut names: Vec<String> = list_input_devices()
        .unwrap_or_default()
        .into_iter()
        .chain(list_output_devices().unwrap_or_default())
        .filter(|d| d.name.contains("BlackHole"))
        .map(|d| d.name)
        .collect();
    names.sort();
    names.dedup();
    names
}

/// BlackHole device name for a channel configuration (2ch, 16ch, 64ch).
pub fn device_name(channels: u16) -> String {
    format!("BlackHole {channels}ch")
}

/// Homebrew command to install BlackHole.
pub fn install_command() -> (&'static str, Vec<&'static str>) {
    ("brew", vec!["install", BREW_FORMULA])
}

/// Homebrew command to uninstall BlackHole.
pub fn uninstall_command() -> (&'static str, Vec<&'static str>) {
    ("brew", vec!["uninstall", BREW_FORMULA])
}

/// Whether the OS provides a native system-audio capture API (macOS 14+ ScreenCaptureKit or
/// Core Audio process taps). Requires runtime version checks; conservatively true only on
/// macOS builds where the feature is compiled in.
pub fn screen_capture_available() -> bool {
    cfg!(target_os = "macos")
}

/// Shell snippet to restart coreaudiod after installing/removing a HAL plugin.
pub fn restart_coreaudio_command() -> (&'static str, Vec<&'static str>) {
    ("sudo", vec!["killall", "coreaudiod"])
}

/// Distribution note for signing/notarization of a HAL plugin bundle.
pub fn signing_note() -> &'static str {
    "HAL plugins must be code-signed with a Developer ID Application certificate, \
     notarized with notarytool, and installed to /Library/Audio/Plug-Ins/HAL with root \
     ownership before coreaudiod will load them. Unsigned or un-notarized plugins are \
     rejected on macOS 10.15+."
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_names_follow_blackhole_convention() {
        assert_eq!(device_name(2), "BlackHole 2ch");
        assert_eq!(device_name(16), "BlackHole 16ch");
        assert_eq!(device_name(64), "BlackHole 64ch");
    }

    #[test]
    fn install_and_uninstall_commands() {
        let (tool, args) = install_command();
        assert_eq!(tool, "brew");
        assert_eq!(args, vec!["install", "blackhole-2ch"]);
        let (tool, args) = uninstall_command();
        assert_eq!(tool, "brew");
        assert_eq!(args, vec!["uninstall", "blackhole-2ch"]);
    }

    #[test]
    fn detect_blackhole_never_panics() {
        let found = detect_blackhole();
        for name in found {
            assert!(name.contains("BlackHole"));
        }
    }

    #[test]
    fn signing_note_mentions_notarization() {
        assert!(signing_note().contains("notarized"));
        assert!(restart_coreaudio_command().1.contains(&"coreaudiod"));
    }
}
