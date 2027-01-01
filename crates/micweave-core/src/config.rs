//! Configuration schema for MicWeave sessions, routes, AEC and transport.

use crate::types::Capabilities;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub session: SessionConfig,
    pub transport: TransportConfig,
    pub aec: AecConfig,
    pub routes: Vec<RouteConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct SessionConfig {
    pub name: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub frame_ms: usize,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TransportRole {
    /// Listen for an inbound peer (server). Works on every platform.
    Listen,
    /// Connect to `transport.peer` (client). Works on every platform.
    Connect,
    /// Unset: `connect` when `peer` is set, otherwise `listen`.
    #[default]
    #[serde(alias = "auto")]
    Auto,
}

impl TransportRole {
    /// Role actually used by the network bridge once `peer` is taken into account.
    pub fn resolve(self, peer: Option<&str>) -> Self {
        match self {
            TransportRole::Auto => {
                if peer.is_some() {
                    TransportRole::Connect
                } else {
                    TransportRole::Listen
                }
            }
            other => other,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            TransportRole::Listen => "listen",
            TransportRole::Connect => "connect",
            TransportRole::Auto => "auto",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct TransportConfig {
    /// Local UDP bind address for the audio/control endpoint.
    pub bind: String,
    /// Remote UDP address for outbound audio. Required for the `connect` role.
    pub peer: Option<String>,
    /// Client/server role of this endpoint. Every platform supports both.
    pub role: TransportRole,
    pub stream_id: u16,
    pub bitrate_bps: u32,
    pub fec: bool,
    pub jitter_target_ms: u32,
    pub keepalive_ms: u64,
    pub shared_key: Option<String>,
    /// 客户端自报的显示名（服务端「客户端列表」里显示）；留空则不发送。
    pub client_name: Option<String>,
}

impl TransportConfig {
    /// Role the network bridge will use (resolves [`TransportRole::Auto`]).
    pub fn effective_role(&self) -> TransportRole {
        self.role.resolve(self.peer.as_deref())
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AecBackend {
    Cpu,
    Cuda,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct AecConfig {
    pub enabled: bool,
    /// LocalVQE 模型有 CPU / CUDA 两种推理后端；默认引擎（PFDAF）不用这个字段。
    pub backend: AecBackend,
    /// Path to the LocalVQE GGML model directory. When absent, the built-in PFDAF engine
    /// (pure CPU, automatic reference alignment) is used.
    pub model_path: Option<String>,
    /// When true, the stage passes audio through unmodified.
    pub bypass: bool,
    /// 「测试回声」实测的参考延迟（毫秒），只作为自动估计前的起点/后备。
    ///
    /// 正常应为 0：外放 → 麦克风的时间差由引擎（PFDAF）用 GCC-PHAT 自动估计并跟踪。
    /// 只有当自动估计在特定环境里持续失效时才需要手工指定。
    pub delay_ms: f64,
    /// AEC 参考（**系统回环**）的设备名，`None` = 系统默认播放设备（随系统默认实时跟随）。
    ///
    /// 参考是「电脑实际放出来的声音」，只能从某个输出设备的回环采集；它与该客户端的声音
    /// 落到哪里**无关**。这里只是新客户端的默认值，界面上每个客户端可以各选一个。
    pub reference_device: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct RouteConfig {
    pub name: String,
    pub source: EndpointConfig,
    pub processing: Vec<ProcessingConfig>,
    pub sink: EndpointConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EndpointConfig {
    Mic {
        #[serde(default)]
        device: Option<String>,
    },
    Loopback {
        #[serde(default)]
        device: Option<String>,
    },
    Speaker {
        #[serde(default)]
        device: Option<String>,
    },
    VirtualMic {
        #[serde(default)]
        device: Option<String>,
    },
    Network,
    Null,
    TestTone {
        #[serde(default = "default_tone_freq")]
        frequency_hz: f32,
        #[serde(default = "default_tone_amp")]
        amplitude: f32,
    },
}

fn default_tone_freq() -> f32 {
    440.0
}
fn default_tone_amp() -> f32 {
    0.25
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProcessingConfig {
    Aec,
    Resample {
        #[serde(default)]
        target_rate: Option<u32>,
    },
    DriftCompensation,
    Gain {
        db: f32,
    },
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            name: "micweave".into(),
            sample_rate: 48_000,
            channels: 1,
            frame_ms: crate::types::FRAME_MS,
        }
    }
}

impl Default for TransportConfig {
    fn default() -> Self {
        Self {
            bind: "0.0.0.0:47777".into(),
            peer: None,
            role: TransportRole::Auto,
            stream_id: 1,
            // 32 kbit/s 的 VoIP 模式在语音上已经能听清，但留一点余量（48k）后
            // 摩擦音/爆破音不再发闷，链路带宽代价可以忽略（约 6 KB/s）。
            bitrate_bps: 48_000,
            fec: true,
            jitter_target_ms: 40,
            keepalive_ms: 1_000,
            shared_key: None,
            client_name: None,
        }
    }
}

impl Default for AecConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            backend: AecBackend::Cpu,
            model_path: None,
            bypass: false,
            delay_ms: 0.0,
            reference_device: None,
        }
    }
}

impl Default for RouteConfig {
    fn default() -> Self {
        Self {
            name: "default".into(),
            source: EndpointConfig::Mic { device: None },
            processing: Vec::new(),
            sink: EndpointConfig::Null,
        }
    }
}

impl Config {
    pub fn from_toml_str(text: &str) -> Result<Self> {
        let cfg: Config = toml::from_str(text)?;
        Ok(cfg)
    }

    pub fn from_path(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path).map_err(|e| {
            Error::InvalidConfig(format!("cannot read config {}: {e}", path.display()))
        })?;
        Self::from_toml_str(&text)
    }

    pub fn to_toml_string(&self) -> Result<String> {
        toml::to_string_pretty(self).map_err(|e| Error::InvalidConfig(e.to_string()))
    }

    /// Validate configuration against the capabilities of the current platform.
    pub fn validate(&self) -> Result<()> {
        self.validate_with(&Capabilities::current_platform())
    }

    pub fn validate_with(&self, caps: &Capabilities) -> Result<()> {
        let s = &self.session;
        if !matches!(s.sample_rate, 8_000 | 12_000 | 16_000 | 24_000 | 48_000) {
            return Err(Error::InvalidConfig(format!(
                "session.sample_rate {} is not an Opus-supported rate",
                s.sample_rate
            )));
        }
        if !matches!(s.frame_ms, 10 | 20 | 40 | 60) {
            return Err(Error::InvalidConfig(format!(
                "session.frame_ms {} must be one of 10, 20, 40, 60",
                s.frame_ms
            )));
        }
        if s.channels == 0 || s.channels > 2 {
            return Err(Error::InvalidConfig(format!(
                "session.channels {} must be 1 or 2",
                s.channels
            )));
        }
        if s.name.trim().is_empty() {
            return Err(Error::InvalidConfig(
                "session.name must not be empty".into(),
            ));
        }
        if self.routes.is_empty() {
            return Err(Error::InvalidConfig(
                "at least one [[routes]] entry is required".into(),
            ));
        }

        if let Some(key) = &self.transport.shared_key {
            if key.len() < 8 {
                return Err(Error::InvalidConfig(
                    "transport.shared_key must be at least 8 characters when set".into(),
                ));
            }
        }
        if let Some(peer) = &self.transport.peer {
            if peer.parse::<std::net::SocketAddr>().is_err() {
                return Err(Error::InvalidConfig(format!(
                    "transport.peer '{peer}' is not a valid ip:port address"
                )));
            }
        }
        // 角色显式化：客户端必须有对端地址，服务端不能同时配死对端（对端在握手时学习）。
        match self.transport.role {
            TransportRole::Connect if self.transport.peer.is_none() => {
                return Err(Error::InvalidConfig(
                    "transport.role = \"connect\" requires transport.peer".into(),
                ));
            }
            TransportRole::Listen if self.transport.peer.is_some() => {
                return Err(Error::InvalidConfig(
                    "transport.role = \"listen\" must not set transport.peer (the peer is learned during the handshake)"
                        .into(),
                ));
            }
            _ => {}
        }
        if self.transport.bind.parse::<std::net::SocketAddr>().is_err() {
            return Err(Error::InvalidConfig(format!(
                "transport.bind '{}' is not a valid ip:port address",
                self.transport.bind
            )));
        }

        let mut seen = HashSet::new();
        let mut needs_peer = false;
        let mut network_sources = 0;
        for route in &self.routes {
            if route.name.trim().is_empty() {
                return Err(Error::InvalidConfig("route.name must not be empty".into()));
            }
            if !seen.insert(route.name.as_str()) {
                return Err(Error::InvalidConfig(format!(
                    "duplicate route name '{}'",
                    route.name
                )));
            }
            if matches!(route.source, EndpointConfig::Network) {
                network_sources += 1;
            }
            for (side, ep) in [("source", &route.source), ("sink", &route.sink)] {
                match ep {
                    // Outbound audio needs a destination. An inbound `network` source is a
                    // listener: the peer address is learned during the handshake.
                    EndpointConfig::Network => {
                        if side == "sink" {
                            needs_peer = true;
                        }
                    }
                    EndpointConfig::VirtualMic { .. } => {
                        if caps.virtual_mic == crate::types::VirtualMicSupport::Unsupported {
                            return Err(Error::InvalidConfig(format!(
                                "route '{}': {side} virtual_mic is not supported on {:?} (mobile platforms are capture/playback endpoints only)",
                                route.name, caps.os
                            )));
                        }
                    }
                    EndpointConfig::Loopback { .. } => {
                        if !caps.system_loopback {
                            return Err(Error::InvalidConfig(format!(
                                "route '{}': {side} loopback capture is not supported on {:?}",
                                route.name, caps.os
                            )));
                        }
                    }
                    EndpointConfig::Speaker { .. }
                    | EndpointConfig::Mic { .. }
                    | EndpointConfig::Null
                    | EndpointConfig::TestTone { .. } => {}
                }
            }
        }
        // 处理后的客户端声音只允许**一个**落地目标（指定输入设备 / 指定输出设备 /
        // 转发给另一个客户端，三选一）。配置里每多一条 `network → *` 路由就等于多一个
        // 落地目标，也就是需求明确禁止的「组合输出」。
        if network_sources > 1 {
            return Err(Error::InvalidConfig(format!(
                "found {network_sources} routes with a 'network' source; processed audio may have exactly one landing target (virtual microphone, output device or another client)"
            )));
        }
        // `listen` 角色下对端地址在握手时学习，因此不需要 transport.peer。
        if needs_peer
            && self.transport.effective_role() != TransportRole::Listen
            && self.transport.peer.is_none()
        {
            return Err(Error::InvalidConfig(
                "a route uses 'network' but transport.peer is not set (set transport.role = \"listen\" to accept an inbound peer)"
                    .into(),
            ));
        }
        for route in &self.routes {
            if matches!(route.source, EndpointConfig::Network)
                && matches!(route.sink, EndpointConfig::Network)
            {
                return Err(Error::InvalidConfig(format!(
                    "route '{}': network → network routing is not allowed",
                    route.name
                )));
            }
            for p in &route.processing {
                if let ProcessingConfig::Resample {
                    target_rate: Some(r),
                } = p
                {
                    if !(8_000..=192_000).contains(r) {
                        return Err(Error::InvalidConfig(format!(
                            "route '{}': resample target_rate {r} out of range",
                            route.name
                        )));
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Os, VirtualMicSupport};

    fn caps() -> Capabilities {
        Capabilities {
            os: Os::Windows,
            virtual_mic: VirtualMicSupport::RequiresExternalDriver,
            system_loopback: true,
            mobile: false,
        }
    }

    #[test]
    fn default_config_is_invalid_without_routes() {
        let cfg = Config::default();
        assert!(cfg.validate_with(&caps()).is_err());
    }

    #[test]
    fn parses_full_toml_config() {
        let text = r#"
[session]
name = "desk"
sample_rate = 48000
channels = 1
frame_ms = 20

[transport]
bind = "127.0.0.1:47777"
peer = "127.0.0.1:47778"
stream_id = 7
bitrate_bps = 24000
fec = true
jitter_target_ms = 60
keepalive_ms = 1000
shared_key = "supersecret"

[aec]
enabled = true
backend = "cpu"

[[routes]]
name = "mic-to-virtual"
source = { kind = "mic" }
processing = [ { kind = "aec" }, { kind = "resample", target_rate = 48000 } ]
sink = { kind = "virtual_mic", device = "MicWeave Virtual Mic" }
"#;
        let cfg = Config::from_toml_str(text).unwrap();
        cfg.validate_with(&caps()).unwrap();
        assert_eq!(cfg.routes.len(), 1);
        assert_eq!(cfg.transport.stream_id, 7);
        assert_eq!(cfg.routes[0].processing.len(), 2);
        let round = cfg.to_toml_string().unwrap();
        let cfg2 = Config::from_toml_str(&round).unwrap();
        assert_eq!(cfg, cfg2);
    }

    #[test]
    fn rejects_unknown_fields() {
        let text = r#"
[[routes]]
name = "x"
source = { kind = "mic" }
sink = { kind = "null" }
typo_field = 1
"#;
        assert!(Config::from_toml_str(text).is_err());
    }

    #[test]
    fn connect_role_requires_peer() {
        let text = r#"
[transport]
role = "connect"

[[routes]]
name = "to-net"
source = { kind = "mic" }
sink = { kind = "network" }
"#;
        let cfg = Config::from_toml_str(text).unwrap();
        let err = cfg.validate_with(&caps()).unwrap_err().to_string();
        assert!(err.contains("transport.peer"), "{err}");
    }

    #[test]
    fn listen_role_rejects_peer() {
        let text = r#"
[transport]
role = "listen"
peer = "127.0.0.1:5000"

[[routes]]
name = "from-net"
source = { kind = "network" }
sink = { kind = "null" }
"#;
        let cfg = Config::from_toml_str(text).unwrap();
        let err = cfg.validate_with(&caps()).unwrap_err().to_string();
        assert!(err.contains("listen"), "{err}");
    }

    #[test]
    fn network_sink_is_allowed_for_listening_server() {
        // A listening endpoint still sends audio back to the peer it learned at handshake time.
        let text = r#"
[[routes]]
name = "to-net"
source = { kind = "mic" }
sink = { kind = "network" }
"#;
        let cfg = Config::from_toml_str(text).unwrap();
        assert_eq!(cfg.transport.effective_role(), TransportRole::Listen);
        cfg.validate_with(&caps())
            .expect("listen role must not require transport.peer");
    }

    #[test]
    fn role_auto_resolves_from_peer() {
        let mut cfg = Config::default();
        assert_eq!(cfg.transport.effective_role(), TransportRole::Listen);
        cfg.transport.peer = Some("127.0.0.1:47778".into());
        assert_eq!(cfg.transport.effective_role(), TransportRole::Connect);
        cfg.transport.role = TransportRole::Listen;
        // Explicit role wins over the presence of a peer (validation rejects that combination).
        assert_eq!(cfg.transport.effective_role(), TransportRole::Listen);
    }

    #[test]
    fn inbound_network_route_may_listen_without_peer() {
        // A receiver learns its peer during the handshake, so `peer` stays optional there.
        let text = r#"
[[routes]]
name = "from-net"
source = { kind = "network" }
sink = { kind = "virtual_mic" }
"#;
        let cfg = Config::from_toml_str(text).unwrap();
        cfg.validate_with(&caps())
            .expect("inbound network route must validate without transport.peer");
    }

    #[test]
    fn mobile_rejects_virtual_mic() {
        let caps = Capabilities {
            os: Os::Android,
            virtual_mic: VirtualMicSupport::Unsupported,
            system_loopback: false,
            mobile: true,
        };
        let text = r#"
[[routes]]
name = "mic-to-vmic"
source = { kind = "mic" }
sink = { kind = "virtual_mic" }
"#;
        let cfg = Config::from_toml_str(text).unwrap();
        let err = cfg.validate_with(&caps).unwrap_err().to_string();
        assert!(err.contains("virtual_mic"), "{err}");
    }

    #[test]
    fn duplicate_route_names_rejected() {
        let text = r#"
[[routes]]
name = "dup"
source = { kind = "mic" }
sink = { kind = "null" }

[[routes]]
name = "dup"
source = { kind = "mic" }
sink = { kind = "null" }
"#;
        let cfg = Config::from_toml_str(text).unwrap();
        assert!(cfg.validate_with(&caps()).is_err());
    }

    #[test]
    fn two_landing_targets_for_the_network_source_are_rejected() {
        // 处理后的客户端声音只能有一个落地目标（三选一）。两条 `network → *` 路由 =
        // 「同时写虚拟声卡 + 再播放」这种被明确禁止的组合。
        let text = r#"
[[routes]]
name = "net-to-mic"
source = { kind = "network" }
sink = { kind = "virtual_mic" }

[[routes]]
name = "net-to-speaker"
source = { kind = "network" }
sink = { kind = "speaker" }
"#;
        let cfg = Config::from_toml_str(text).unwrap();
        let err = cfg.validate_with(&caps()).unwrap_err().to_string();
        assert!(err.contains("one landing target"), "{err}");
    }

    #[test]
    fn one_network_route_plus_local_capture_is_allowed() {
        // 反例：只有一条 `network → *`（落地目标一个），本机采集另有自己的去处，合法。
        let text = r#"
[[routes]]
name = "net-to-vmic"
source = { kind = "network" }
sink = { kind = "virtual_mic" }

[[routes]]
name = "mic-to-net"
source = { kind = "mic" }
sink = { kind = "network" }
"#;
        let cfg = Config::from_toml_str(text).unwrap();
        cfg.validate_with(&caps()).unwrap();
    }

    #[test]
    fn short_shared_key_rejected() {
        let mut cfg = Config::default();
        cfg.transport.shared_key = Some("short".into());
        cfg.routes.push(RouteConfig {
            source: EndpointConfig::TestTone {
                frequency_hz: 440.0,
                amplitude: 0.1,
            },
            sink: EndpointConfig::Null,
            ..Default::default()
        });
        assert!(cfg.validate_with(&caps()).is_err());
    }
}
