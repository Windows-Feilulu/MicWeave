use serde::{Deserialize, Serialize};

/// Opus transport sample rate (network domain).
pub const TRANSPORT_SAMPLE_RATE: u32 = 48_000;
/// LocalVQE / AEC sample rate.
pub const AEC_SAMPLE_RATE: u32 = 16_000;
/// LocalVQE hop size in samples at [`AEC_SAMPLE_RATE`] (16 ms).
pub const AEC_HOP: usize = 256;
/// Algorithmic latency of the AEC at [`AEC_SAMPLE_RATE`], in milliseconds.
pub const AEC_LATENCY_MS: f64 = AEC_HOP as f64 * 1000.0 / AEC_SAMPLE_RATE as f64;

/// Canonical name for the 20 ms Opus frame duration used across the project.
pub const FRAME_MS: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u16,
}

impl AudioFormat {
    pub const fn new(sample_rate: u32, channels: u16) -> Self {
        Self {
            sample_rate,
            channels,
        }
    }

    pub const fn mono(sample_rate: u32) -> Self {
        Self::new(sample_rate, 1)
    }

    pub fn validate(&self) -> Result<(), crate::Error> {
        if !(8_000..=192_000).contains(&self.sample_rate) {
            return Err(crate::Error::InvalidFormat(format!(
                "sample rate {} out of range 8000..=192000",
                self.sample_rate
            )));
        }
        if self.channels == 0 || self.channels > 2 {
            return Err(crate::Error::InvalidFormat(format!(
                "channel count {} not supported (1 or 2)",
                self.channels
            )));
        }
        Ok(())
    }

    /// Number of interleaved samples in `ms` milliseconds.
    pub fn samples_for_ms(&self, ms: usize) -> usize {
        self.sample_rate as usize * ms / 1000 * self.channels as usize
    }

    /// Number of interleaved samples in one 20 ms frame.
    pub fn frame_samples(&self) -> usize {
        self.samples_for_ms(FRAME_MS)
    }

    pub fn frames(&self, interleaved_len: usize) -> usize {
        interleaved_len / self.channels as usize
    }
}

/// Logical audio stream identifier carried in the transport header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct StreamId(pub u16);

impl StreamId {
    pub const DEFAULT: Self = Self(1);
    pub const HELLO: Self = Self(0);
}

/// Static description of the platform capabilities relevant for routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub os: Os,
    pub virtual_mic: VirtualMicSupport,
    pub system_loopback: bool,
    pub mobile: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Os {
    Windows,
    Linux,
    Macos,
    Android,
    Ios,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VirtualMicSupport {
    /// Operating system exposes a virtual microphone endpoint (Win/Linux/macOS).
    Native,
    /// Only available when the user installs a third-party HAL plugin (macOS/BlackHole).
    RequiresExternalDriver,
    /// Mobile platforms do not allow creating system-wide audio endpoints.
    Unsupported,
}

impl Capabilities {
    pub const fn current_platform() -> Self {
        if cfg!(target_os = "windows") {
            Self {
                os: Os::Windows,
                virtual_mic: VirtualMicSupport::RequiresExternalDriver,
                system_loopback: true,
                mobile: false,
            }
        } else if cfg!(target_os = "linux") {
            Self {
                os: Os::Linux,
                virtual_mic: VirtualMicSupport::Native,
                system_loopback: true,
                mobile: false,
            }
        } else if cfg!(target_os = "macos") {
            Self {
                os: Os::Macos,
                virtual_mic: VirtualMicSupport::RequiresExternalDriver,
                system_loopback: true,
                mobile: false,
            }
        } else if cfg!(target_os = "android") {
            Self {
                os: Os::Android,
                virtual_mic: VirtualMicSupport::Unsupported,
                system_loopback: false,
                mobile: true,
            }
        } else if cfg!(target_os = "ios") {
            Self {
                os: Os::Ios,
                virtual_mic: VirtualMicSupport::Unsupported,
                system_loopback: false,
                mobile: true,
            }
        } else {
            Self {
                os: Os::Other,
                virtual_mic: VirtualMicSupport::Unsupported,
                system_loopback: false,
                mobile: false,
            }
        }
    }
}
