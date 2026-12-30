//! Cross-platform device enumeration built on CPAL.

use cpal::traits::{DeviceTrait, HostTrait};
use micweave_core::{Error, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceKind {
    Input,
    Output,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub name: String,
    pub kind: DeviceKind,
    pub is_default: bool,
    pub default_sample_rate: Option<u32>,
    pub default_channels: Option<u16>,
}

impl DeviceInfo {
    pub fn format(&self) -> Option<micweave_core::AudioFormat> {
        match (self.default_sample_rate, self.default_channels) {
            (Some(sr), Some(ch)) => Some(micweave_core::AudioFormat::new(sr, ch)),
            _ => None,
        }
    }
}

fn describe(
    device: &cpal::Device,
    kind: DeviceKind,
    default_name: Option<&str>,
) -> Option<DeviceInfo> {
    let name = device.name().ok()?;
    let is_default = default_name.map(|d| d == name).unwrap_or(false);
    let (default_sample_rate, default_channels) = match kind {
        DeviceKind::Input => device
            .default_input_config()
            .ok()
            .map(|c| (Some(c.sample_rate().0), Some(c.channels()))),
        DeviceKind::Output => device
            .default_output_config()
            .ok()
            .map(|c| (Some(c.sample_rate().0), Some(c.channels()))),
    }
    .unwrap_or((None, None));
    Some(DeviceInfo {
        name,
        kind,
        is_default,
        default_sample_rate,
        default_channels,
    })
}

pub fn list_input_devices() -> Result<Vec<DeviceInfo>> {
    crate::host::run(|| enumerate(DeviceKind::Input))?
}

pub fn list_output_devices() -> Result<Vec<DeviceInfo>> {
    crate::host::run(|| enumerate(DeviceKind::Output))?
}

fn enumerate(kind: DeviceKind) -> Result<Vec<DeviceInfo>> {
    let host = cpal::default_host();
    let default_name = match kind {
        DeviceKind::Input => host.default_input_device().and_then(|d| d.name().ok()),
        DeviceKind::Output => host.default_output_device().and_then(|d| d.name().ok()),
    };
    let devices = match kind {
        DeviceKind::Input => host
            .input_devices()
            .map_err(|e| Error::Device(format!("enumerate input devices: {e}")))?,
        DeviceKind::Output => host
            .output_devices()
            .map_err(|e| Error::Device(format!("enumerate output devices: {e}")))?,
    };
    Ok(devices
        .filter_map(|d| describe(&d, kind, default_name.as_deref()))
        .collect())
}

/// All CPAL input and output devices (loopback devices are platform adapters and are listed
/// separately by `micweave-platform`).
pub fn list_devices() -> Result<Vec<DeviceInfo>> {
    let mut all = list_input_devices()?;
    all.extend(list_output_devices()?);
    Ok(all)
}

/// Resolve a device on the CPAL host thread.
///
/// Only call this from inside [`crate::host::run`]: `cpal::Device` is apartment-bound and must
/// not cross threads.
pub(crate) fn lookup(kind: DeviceKind, name: Option<&str>) -> Result<cpal::Device> {
    let host = cpal::default_host();
    let (default, devices) = match kind {
        DeviceKind::Input => (host.default_input_device(), host.input_devices()),
        DeviceKind::Output => (host.default_output_device(), host.output_devices()),
    };
    let label = match kind {
        DeviceKind::Input => "input",
        DeviceKind::Output => "output",
    };
    match name {
        None => {
            default.ok_or_else(|| Error::Device(format!("no default {label} device available")))
        }
        Some(query) => {
            let devices =
                devices.map_err(|e| Error::Device(format!("enumerate {label} devices: {e}")))?;
            let mut fallback = None;
            for d in devices {
                let Ok(n) = d.name() else { continue };
                if n.eq_ignore_ascii_case(query) {
                    return Ok(d);
                }
                if fallback.is_none() && n.to_lowercase().contains(&query.to_lowercase()) {
                    fallback = Some(d);
                }
            }
            fallback.ok_or_else(|| Error::Device(format!("{label} device '{query}' not found")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listing_devices_does_not_error_on_host_without_audio() {
        // CI runners typically have no audio hardware; enumeration must return Ok (possibly empty).
        let inputs = list_input_devices().unwrap();
        let outputs = list_output_devices().unwrap();
        for d in inputs {
            assert_eq!(d.kind, DeviceKind::Input);
        }
        for d in outputs {
            assert_eq!(d.kind, DeviceKind::Output);
        }
    }

    #[test]
    fn enumeration_is_safe_from_short_lived_threads() {
        // Regression test: WASAPI's cached IMMDeviceEnumerator used to die with the thread that
        // created it, crashing every later enumeration with an access violation.
        let handles: Vec<_> = (0..4)
            .map(|_| {
                std::thread::spawn(|| {
                    list_input_devices().unwrap();
                    list_output_devices().unwrap();
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
    }

    #[test]
    fn missing_named_device_reports_error() {
        let err = crate::host::run(|| {
            lookup(DeviceKind::Input, Some("definitely-not-a-real-device-xyz")).err()
        })
        .unwrap()
        .expect("unknown device name must not resolve");
        assert!(err.to_string().contains("not found"), "{err}");
    }

    #[test]
    fn missing_output_device_reports_error() {
        let err = crate::host::run(|| {
            lookup(DeviceKind::Output, Some("definitely-not-a-real-device-xyz")).err()
        })
        .unwrap()
        .expect("unknown device name must not resolve");
        assert!(err.to_string().contains("not found"), "{err}");
    }

    #[test]
    fn device_info_format_roundtrip() {
        let info = DeviceInfo {
            name: "Mic".into(),
            kind: DeviceKind::Input,
            is_default: true,
            default_sample_rate: Some(48_000),
            default_channels: Some(2),
        };
        let f = info.format().unwrap();
        assert_eq!(f.sample_rate, 48_000);
        assert_eq!(f.channels, 2);
    }
}
