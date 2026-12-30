//! Android/iOS capability boundary: capture/playback endpoints only, no system virtual mic.

/// Mobile operating systems do not allow user-space apps to create global audio endpoints.
pub fn supports_virtual_mic() -> bool {
    false
}

/// Routes available on mobile endpoints (no virtual microphone sink/source).
pub fn supported_route_presets() -> &'static [&'static str] {
    &[
        "mic-to-speaker",
        "local-loopback",
        "mic-to-network",
        "network-to-speaker",
    ]
}

/// Documented permission requirements for the mobile shells.
pub fn required_permissions() -> &'static [&'static str] {
    &["RECORD_AUDIO", "INTERNET"]
}

/// Human-readable platform note surfaced by the CLI and the mobile UI.
pub fn capability_note() -> &'static str {
    "Mobile endpoints support microphone capture, speaker playback and network transport. \
     A system-wide virtual microphone is not provided on mobile."
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mobile_never_advertises_virtual_mic() {
        assert!(!supports_virtual_mic());
        assert!(capability_note().contains("virtual microphone is not provided"));
        assert!(required_permissions().contains(&"RECORD_AUDIO"));
        assert!(required_permissions().contains(&"INTERNET"));
    }
}
