//! Named routing presets covering the six product-level route combinations.

use crate::config::{
    AecConfig, Config, EndpointConfig, ProcessingConfig, RouteConfig, SessionConfig,
    TransportConfig,
};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutePreset {
    /// Microphone → virtual microphone (local capture shared to remote apps)
    MicToVirtualMic,
    /// Microphone → speaker (local monitoring / echo cancellation test)
    MicToSpeaker,
    /// System speaker loopback → virtual microphone (share system audio)
    SpeakerToVirtualMic,
    /// System speaker loopback → speaker (relay system audio)
    SpeakerToSpeaker,
    /// Local device → local device loopback (mic → speaker, self test)
    LocalLoopback,
    /// Network peer → virtual microphone (receive remote audio as a microphone)
    NetworkToVirtualMic,
}

impl RoutePreset {
    pub const ALL: [RoutePreset; 6] = [
        RoutePreset::MicToVirtualMic,
        RoutePreset::MicToSpeaker,
        RoutePreset::SpeakerToVirtualMic,
        RoutePreset::SpeakerToSpeaker,
        RoutePreset::LocalLoopback,
        RoutePreset::NetworkToVirtualMic,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            RoutePreset::MicToVirtualMic => "mic-to-virtual-mic",
            RoutePreset::MicToSpeaker => "mic-to-speaker",
            RoutePreset::SpeakerToVirtualMic => "speaker-to-virtual-mic",
            RoutePreset::SpeakerToSpeaker => "speaker-to-speaker",
            RoutePreset::LocalLoopback => "local-loopback",
            RoutePreset::NetworkToVirtualMic => "network-to-virtual-mic",
        }
    }

    pub fn parse(name: &str) -> Result<Self> {
        match name.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "mic-to-virtual-mic" | "mic-to-virtual" => Ok(RoutePreset::MicToVirtualMic),
            "mic-to-speaker" => Ok(RoutePreset::MicToSpeaker),
            "speaker-to-virtual-mic" => Ok(RoutePreset::SpeakerToVirtualMic),
            "speaker-to-speaker" => Ok(RoutePreset::SpeakerToSpeaker),
            "local-loopback" | "local-to-local" => Ok(RoutePreset::LocalLoopback),
            "network-to-virtual-mic" => Ok(RoutePreset::NetworkToVirtualMic),
            other => Err(Error::InvalidConfig(format!(
                "unknown route preset '{other}'; available: {}",
                Self::ALL.map(|p| p.as_str()).join(", ")
            ))),
        }
    }

    /// Build the route definition for this preset.
    pub fn to_route(&self, name: Option<String>) -> RouteConfig {
        let name = name.unwrap_or_else(|| self.as_str().to_string());
        match self {
            RoutePreset::MicToVirtualMic => RouteConfig {
                name,
                source: EndpointConfig::Mic { device: None },
                processing: Vec::new(),
                sink: EndpointConfig::VirtualMic { device: None },
            },
            RoutePreset::MicToSpeaker => RouteConfig {
                name,
                source: EndpointConfig::Mic { device: None },
                processing: Vec::new(),
                sink: EndpointConfig::Speaker { device: None },
            },
            RoutePreset::SpeakerToVirtualMic => RouteConfig {
                name,
                source: EndpointConfig::Loopback { device: None },
                processing: Vec::new(),
                sink: EndpointConfig::VirtualMic { device: None },
            },
            RoutePreset::SpeakerToSpeaker => RouteConfig {
                name,
                source: EndpointConfig::Loopback { device: None },
                processing: Vec::new(),
                sink: EndpointConfig::Speaker { device: None },
            },
            RoutePreset::LocalLoopback => RouteConfig {
                name,
                source: EndpointConfig::Mic { device: None },
                processing: Vec::new(),
                sink: EndpointConfig::Speaker { device: None },
            },
            RoutePreset::NetworkToVirtualMic => RouteConfig {
                name,
                source: EndpointConfig::Network,
                processing: Vec::new(),
                sink: EndpointConfig::VirtualMic { device: None },
            },
        }
    }

    /// Whether the preset exchanges audio over the network (needs a peer or a listener).
    pub fn uses_network(&self) -> bool {
        matches!(self, RoutePreset::NetworkToVirtualMic)
    }
}

/// Build a complete config from preset names.
pub fn config_from_presets(
    preset_names: &[&str],
    peer: Option<String>,
    aec: AecConfig,
) -> Result<Config> {
    let mut routes = Vec::new();
    for name in preset_names {
        let preset = RoutePreset::parse(name)?;
        routes.push(preset.to_route(None));
    }
    Ok(Config {
        session: SessionConfig::default(),
        transport: TransportConfig {
            peer,
            ..TransportConfig::default()
        },
        aec,
        routes,
    })
}

/// Add an AEC processing stage to every route that carries a microphone or loopback source.
pub fn enable_aec_on_capture_routes(cfg: &mut Config) {
    for route in &mut cfg.routes {
        let capture = matches!(
            route.source,
            EndpointConfig::Mic { .. } | EndpointConfig::Loopback { .. }
        );
        if capture
            && !route
                .processing
                .iter()
                .any(|p| matches!(p, ProcessingConfig::Aec))
        {
            route.processing.insert(0, ProcessingConfig::Aec);
        }
    }
    cfg.aec.enabled = true;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Capabilities, Os, VirtualMicSupport};

    fn desktop_caps() -> Capabilities {
        Capabilities {
            os: Os::Linux,
            virtual_mic: VirtualMicSupport::Native,
            system_loopback: true,
            mobile: false,
        }
    }

    #[test]
    fn all_six_presets_parse_and_validate() {
        assert_eq!(RoutePreset::ALL.len(), 6);
        for preset in RoutePreset::ALL {
            let route = preset.to_route(None);
            let cfg = Config {
                session: SessionConfig::default(),
                transport: TransportConfig {
                    peer: Some("127.0.0.1:5000".into()),
                    ..TransportConfig::default()
                },
                aec: AecConfig::default(),
                routes: vec![route],
            };
            cfg.validate_with(&desktop_caps())
                .unwrap_or_else(|e| panic!("preset {} failed validation: {e}", preset.as_str()));
            assert_eq!(RoutePreset::parse(preset.as_str()).unwrap(), preset);
        }
    }

    #[test]
    fn unknown_preset_lists_available() {
        let err = RoutePreset::parse("nope").unwrap_err().to_string();
        assert!(err.contains("mic-to-virtual-mic"), "{err}");
    }

    #[test]
    fn inbound_network_preset_listens_without_peer_but_outbound_needs_one() {
        // The network→virtual-mic preset is a receiver: it may wait for an incoming peer.
        let cfg =
            config_from_presets(&["network-to-virtual-mic"], None, AecConfig::default()).unwrap();
        cfg.validate_with(&desktop_caps())
            .expect("inbound preset must validate without transport.peer");

        // An outbound audio route needs a destination address *unless* the endpoint listens:
        // a server learns its peer during the handshake and can then send audio back.
        let transport = TransportConfig {
            role: crate::config::TransportRole::Connect,
            ..TransportConfig::default()
        };
        let cfg = Config {
            session: SessionConfig::default(),
            transport,
            aec: AecConfig::default(),
            routes: vec![RouteConfig {
                name: "to-net".into(),
                source: EndpointConfig::Mic { device: None },
                processing: Vec::new(),
                sink: EndpointConfig::Network,
            }],
        };
        let err = cfg.validate_with(&desktop_caps()).unwrap_err().to_string();
        assert!(err.contains("transport.peer"), "{err}");

        // The same route is valid as a listening server.
        let mut listening = cfg.clone();
        listening.transport.role = crate::config::TransportRole::Listen;
        listening
            .validate_with(&desktop_caps())
            .expect("listening server may send to the peer learned at handshake time");
    }

    #[test]
    fn aec_inserted_for_capture_routes_only() {
        let mut cfg = config_from_presets(
            &["mic-to-virtual-mic", "network-to-virtual-mic"],
            None,
            AecConfig::default(),
        )
        .unwrap();
        enable_aec_on_capture_routes(&mut cfg);
        assert!(cfg.aec.enabled);
        assert!(matches!(cfg.routes[0].processing[0], ProcessingConfig::Aec));
        assert!(cfg.routes[1].processing.is_empty());
    }
}
