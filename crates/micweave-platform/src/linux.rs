//! Linux virtual devices through PipeWire (no kernel module required).
//!
//! A virtual microphone is a `pw-loopback` pair:
//! * playback side: an `Audio/Sink` that applications and MicWeave play into,
//! * capture side: an `Audio/Source` ("MicWeave Virtual Mic") that any application can record
//!   from; the two are linked by PipeWire, so audio played into the sink appears on the mic.
//!
//! System loopback capture uses the monitor ports of a sink (`<sink>.monitor`).

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

pub const DEFAULT_VIRTUAL_MIC_NAME: &str = "MicWeave Virtual Mic";
pub const DEFAULT_VIRTUAL_MIC_SINK: &str = "MicWeave Virtual Mic Sink";

/// Locate a PipeWire tool on PATH.
pub fn find_pipewire_tool(name: &str) -> Result<PathBuf, String> {
    let path_var = std::env::var_os("PATH").ok_or_else(|| "PATH is not set".to_string())?;
    let exts: Vec<String> = if cfg!(windows) {
        vec![".exe".into(), "".into()]
    } else {
        vec!["".into()]
    };
    for dir in std::env::split_paths(&path_var) {
        for ext in &exts {
            let candidate = dir.join(format!("{name}{ext}"));
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err(format!("{name} not found in PATH"))
}

/// Arguments for `pw-loopback` creating a virtual microphone. The capture node is the virtual
/// mic applications record from; the playback node is the sink MicWeave renders remote audio
/// into.
pub fn virtual_mic_args(name: &str, sink_name: &str) -> Vec<String> {
    vec![
        "--capture-props".into(),
        format!(
            "media.class=Audio/Source node.name=\"{name}\" node.description=\"{name}\" audio.position=[MONO]"
        ),
        "--playback-props".into(),
        format!(
            "media.class=Audio/Sink node.name=\"{sink_name}\" node.description=\"{sink_name}\" audio.position=[MONO]"
        ),
    ]
}

/// PipeWire monitor source name used for system loopback capture of a sink.
pub fn monitor_source(sink_name: &str) -> String {
    format!("{sink_name}.monitor")
}

/// Environment variable that overrides which sink's monitor is captured.
pub const LOOPBACK_SINK_ENV: &str = "MICWEAVE_LOOPBACK_SINK";

/// Parse `wpctl inspect @DEFAULT_AUDIO_SINK@` output for the `node.name` property.
pub fn parse_wpctl_node_name(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let line = line.trim().trim_start_matches('*').trim();
        let rest = line.strip_prefix("node.name")?;
        let rest = rest.trim_start().strip_prefix('=')?.trim();
        let name = rest.trim_matches('"').trim();
        if name.is_empty() {
            None
        } else {
            Some(name.to_string())
        }
    })
}

/// Resolve the sink whose monitor should be captured: `MICWEAVE_LOOPBACK_SINK` first, then the
/// PipeWire/PulseAudio default sink. Returns a message with remediation when nothing is found.
pub fn resolve_default_sink() -> Result<String, String> {
    if let Ok(value) = std::env::var(LOOPBACK_SINK_ENV) {
        let value = value.trim().to_string();
        if !value.is_empty() {
            return Ok(value);
        }
    }
    if let Ok(exe) = find_pipewire_tool("pactl") {
        if let Ok(out) = Command::new(exe).args(["get-default-sink"]).output() {
            if out.status.success() {
                let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !name.is_empty() {
                    return Ok(name);
                }
            }
        }
    }
    if let Ok(exe) = find_pipewire_tool("wpctl") {
        if let Ok(out) = Command::new(exe)
            .args(["inspect", "@DEFAULT_AUDIO_SINK@"])
            .output()
        {
            if out.status.success() {
                if let Some(name) = parse_wpctl_node_name(&String::from_utf8_lossy(&out.stdout)) {
                    return Ok(name);
                }
            }
        }
    }
    Err(format!(
        "cannot determine the default PipeWire sink; set {LOOPBACK_SINK_ENV}=<sink name> \
         (list them with `pactl list short sinks` or `wpctl status`)"
    ))
}

/// Arguments for `pw-record` capturing a source (or monitor) into a raw PCM file.
pub fn pw_record_args(
    source: &str,
    out_file: &str,
    sample_rate: u32,
    channels: u16,
) -> Vec<String> {
    vec![
        "--rate".into(),
        sample_rate.to_string(),
        "--channels".into(),
        channels.to_string(),
        "--format".into(),
        "f32".into(),
        "--target".into(),
        source.into(),
        out_file.into(),
    ]
}

/// Arguments for `pw-play` rendering a raw PCM file into a sink.
pub fn pw_play_args(sink: &str, in_file: &str, sample_rate: u32, channels: u16) -> Vec<String> {
    vec![
        "--rate".into(),
        sample_rate.to_string(),
        "--channels".into(),
        channels.to_string(),
        "--format".into(),
        "f32".into(),
        "--target".into(),
        sink.into(),
        in_file.into(),
    ]
}

/// Arguments for `pw-record` streaming raw f32 PCM to stdout (`-`), used by the loopback source.
pub fn pw_record_stdout_args(source: &str, sample_rate: u32, channels: u16) -> Vec<String> {
    pw_record_args(source, "-", sample_rate, channels)
}

/// A running `pw-loopback` virtual microphone process. Dropping or calling [`Self::destroy`]
/// terminates the PipeWire node.
#[derive(Debug)]
pub struct VirtualMicHandle {
    pub name: String,
    pub sink_name: String,
    child: Child,
}

impl VirtualMicHandle {
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub fn destroy(mut self) -> Result<(), String> {
        self.child
            .kill()
            .map_err(|e| format!("kill pw-loopback: {e}"))?;
        let _ = self.child.wait();
        Ok(())
    }
}

impl Drop for VirtualMicHandle {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Spawn a PipeWire loopback that creates a virtual microphone.
pub fn create_virtual_mic(name: &str) -> Result<VirtualMicHandle, String> {
    let sink_name = format!("{name} Sink");
    let exe = find_pipewire_tool("pw-loopback")?;
    let child = Command::new(&exe)
        .args(virtual_mic_args(name, &sink_name))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("spawn {}: {e}", exe.display()))?;
    Ok(VirtualMicHandle {
        name: name.to_string(),
        sink_name,
        child,
    })
}

/// Query PipeWire nodes (`pw-cli ls Node`).
pub fn list_nodes() -> Result<String, String> {
    let exe = find_pipewire_tool("pw-cli")?;
    let out = Command::new(exe)
        .args(["ls", "Node"])
        .output()
        .map_err(|e| format!("run pw-cli: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Check whether `pw-loopback` is present (used for capability reporting).
pub fn pipewire_available() -> bool {
    find_pipewire_tool("pw-loopback").is_ok()
}

/// Link an existing source to a sink manually using `pw-link`; useful when nodes were created
/// externally.
pub fn link_command(source: &str, sink: &str) -> (String, Vec<String>) {
    ("pw-link".into(), vec![source.into(), sink.into()])
}

/// Resolve a PipeWire node directory for tests/inspection.
pub fn pipewire_config_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".config")))?;
    Some(base.join("pipewire"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_mic_command_exposes_source_and_sink() {
        let args = virtual_mic_args(DEFAULT_VIRTUAL_MIC_NAME, DEFAULT_VIRTUAL_MIC_SINK);
        assert_eq!(args[0], "--capture-props");
        assert!(args[1].contains("media.class=Audio/Source"));
        assert!(args[1].contains(&format!("node.name=\"{DEFAULT_VIRTUAL_MIC_NAME}\"")));
        assert_eq!(args[2], "--playback-props");
        assert!(args[3].contains("media.class=Audio/Sink"));
        assert!(args[3].contains(&format!("node.name=\"{DEFAULT_VIRTUAL_MIC_SINK}\"")));
    }

    #[test]
    fn monitor_and_record_commands_are_well_formed() {
        assert_eq!(monitor_source("alsa_output.pci"), "alsa_output.pci.monitor");
        let args = pw_record_args(&monitor_source("sink"), "capture.raw", 48_000, 1);
        assert!(args.windows(2).any(|w| w[0] == "--rate" && w[1] == "48000"));
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--target" && w[1] == "sink.monitor"));
        assert_eq!(args.last().unwrap(), "capture.raw");
        let play = pw_play_args("sink", "out.raw", 16_000, 2);
        assert!(play.windows(2).any(|w| w[0] == "--channels" && w[1] == "2"));
    }

    #[test]
    fn missing_tool_is_reported() {
        assert!(find_pipewire_tool("definitely-not-a-pipewire-tool-xyz").is_err());
    }

    #[test]
    fn create_virtual_mic_fails_cleanly_without_pipewire() {
        if !pipewire_available() {
            let err = create_virtual_mic(DEFAULT_VIRTUAL_MIC_NAME).unwrap_err();
            assert!(err.contains("not found"), "{err}");
        }
    }

    #[test]
    fn pw_link_command_shape() {
        let (tool, args) = link_command("src", "dst");
        assert_eq!(tool, "pw-link");
        assert_eq!(args, vec!["src", "dst"]);
    }

    #[test]
    fn stdout_capture_arguments_are_well_formed() {
        let args = pw_record_stdout_args(&monitor_source("sink"), 48_000, 2);
        assert_eq!(args.last().unwrap(), "-");
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--target" && w[1] == "sink.monitor"));
        assert!(args.windows(2).any(|w| w[0] == "--format" && w[1] == "f32"));
    }

    #[test]
    fn parses_wpctl_node_name() {
        let output = "id 42, type PipeWire:Interface:Node\n  * node.name = \"alsa_output.pci-0000_00_1f.3.analog-stereo\"\n  * node.description = \"Built-in Audio\"\n";
        assert_eq!(
            parse_wpctl_node_name(output).as_deref(),
            Some("alsa_output.pci-0000_00_1f.3.analog-stereo")
        );
        assert_eq!(parse_wpctl_node_name("no properties here"), None);
        assert_eq!(parse_wpctl_node_name("  * node.name = \"\""), None);
    }

    #[test]
    fn loopback_sink_env_override_wins() {
        // Only assert the env-var contract; the command probes are environment dependent.
        std::env::set_var(LOOPBACK_SINK_ENV, "my.sink");
        assert_eq!(resolve_default_sink().as_deref(), Ok("my.sink"));
        std::env::remove_var(LOOPBACK_SINK_ENV);
    }
}
