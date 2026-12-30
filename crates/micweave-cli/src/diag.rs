//! One-shot diagnostic bundle for bug reports.
//!
//! The bundle collects version/build info, platform capabilities, audio device names, config
//! validation results and the last session status. Audio samples are never included, and IP
//! addresses as well as user home directories are masked before anything is written.

use serde_json::{json, Map, Value};
use std::path::Path;

/// Redaction rules applied to every string value of the bundle.
const REDACTIONS: [&str; 3] = [
    "IPv4 addresses keep only their first two octets (loopback and 0.0.0.0 are preserved)",
    "IPv6 addresses keep at most their first two groups (::1 is preserved)",
    "user home directories are replaced with ~",
];

/// Build the bundle. `status_file` and `config_file` are optional probes; missing files are
/// reported as such instead of failing the export.
pub fn build_report(status_file: Option<&Path>, config_file: Option<&Path>) -> Value {
    let mut report = Map::new();
    report.insert(
        "generated_at_unix".into(),
        json!(std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)),
    );
    report.insert(
        "micweave".into(),
        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "target_os": std::env::consts::OS,
            "target_arch": std::env::consts::ARCH,
            "build_profile": if cfg!(debug_assertions) { "debug" } else { "release" },
        }),
    );
    report.insert(
        "platform".into(),
        serde_json::to_value(micweave_platform::report()).unwrap_or(Value::Null),
    );
    report.insert(
        "devices".into(),
        json!({
            "inputs": micweave_audio::list_input_devices().unwrap_or_default(),
            "outputs": micweave_audio::list_output_devices().unwrap_or_default(),
        }),
    );
    report.insert("config".into(), config_section(config_file));
    report.insert("session_status".into(), status_section(status_file));
    report.insert(
        "privacy".into(),
        json!({
            "audio_included": false,
            "redactions": REDACTIONS,
        }),
    );
    Value::Object(report)
}

/// Parse and validate a config file without halting the export on errors.
fn config_section(path: Option<&Path>) -> Value {
    let Some(path) = path else {
        return json!({ "provided": false });
    };
    match micweave_core::Config::from_path(path) {
        Ok(cfg) => match cfg.validate() {
            Ok(()) => json!({
                "provided": true,
                "path": path.display().to_string(),
                "valid": true,
                "routes": cfg.routes,
                "aec": cfg.aec,
                "jitter_target_ms": cfg.transport.jitter_target_ms,
            }),
            Err(e) => json!({
                "provided": true,
                "path": path.display().to_string(),
                "valid": false,
                "error": e.to_string(),
                "routes": cfg.routes,
            }),
        },
        Err(e) => json!({
            "provided": true,
            "path": path.display().to_string(),
            "valid": false,
            "error": e.to_string(),
        }),
    }
}

/// Include the last session status file, if one exists at `path`.
fn status_section(path: Option<&Path>) -> Value {
    let Some(path) = path else {
        return Value::Null;
    };
    if !path.exists() {
        return json!({
            "path": path.display().to_string(),
            "found": false,
        });
    }
    match std::fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str::<micweave_engine::StatusFile>(&text) {
            Ok(status) => serde_json::to_value(status).unwrap_or(Value::Null),
            Err(e) => json!({
                "path": path.display().to_string(),
                "found": true,
                "parse_error": e.to_string(),
            }),
        },
        Err(e) => json!({
            "path": path.display().to_string(),
            "found": false,
            "read_error": e.to_string(),
        }),
    }
}

/// Redact the bundle and pretty-print it as JSON text.
pub fn render(report: &Value) -> anyhow::Result<String> {
    Ok(serde_json::to_string_pretty(&redact_value(report))?)
}

/// Recursively redact every string value of a JSON document.
pub fn redact_value(value: &Value) -> Value {
    match value {
        Value::String(s) => Value::String(redact_string(s)),
        Value::Array(items) => Value::Array(items.iter().map(redact_value).collect()),
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.clone(), redact_value(v));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Mask IP addresses and home directories inside a single string.
pub fn redact_string(input: &str) -> String {
    let masked = mask_addresses(input);
    redact_home_dirs(&masked)
}

fn is_address_char(c: char) -> bool {
    c.is_ascii_hexdigit() || c == ':' || c == '.' || c == '%'
}

/// Walk the string and mask every token that parses as an IPv4/IPv6 address.
fn mask_addresses(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < chars.len() {
        if is_address_char(chars[i]) {
            let start = i;
            while i < chars.len() && is_address_char(chars[i]) {
                i += 1;
            }
            let run: String = chars[start..i].iter().collect();
            match mask_address_run(&run) {
                Some(masked) => out.push_str(&masked),
                None => out.push_str(&run),
            }
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

/// Mask one candidate token; `None` means "not an address, keep as is".
fn mask_address_run(run: &str) -> Option<String> {
    if run.contains(':') {
        mask_ipv6(run).or_else(|| mask_ipv4_with_port(run))
    } else {
        mask_ipv4(run)
    }
}

fn mask_ipv4(run: &str) -> Option<String> {
    let parts: Vec<&str> = run.split('.').collect();
    if parts.len() != 4
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let octets: Option<Vec<u32>> = parts.iter().map(|p| p.parse::<u32>().ok()).collect();
    let octets = octets?;
    if octets.iter().any(|o| *o > 255) {
        return None;
    }
    if octets[0] == 127 || octets.iter().all(|o| *o == 0) {
        return Some(run.to_string());
    }
    Some(format!("{}.{}.x.x", octets[0], octets[1]))
}

/// `192.168.1.10:5000` → `192.168.x.x:5000`.
fn mask_ipv4_with_port(run: &str) -> Option<String> {
    let (addr, port) = run.rsplit_once(':')?;
    if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let masked = mask_ipv4(addr)?;
    Some(format!("{masked}:{port}"))
}

/// Keep at most the first two groups of an IPv6 address; loopback is preserved.
fn mask_ipv6(run: &str) -> Option<String> {
    let (addr, scope) = match run.split_once('%') {
        Some((a, s)) => (a, Some(s)),
        None => (run, None),
    };
    if !addr.contains(':') {
        return None;
    }
    let groups: Vec<&str> = addr.split(':').collect();
    if groups.len() < 3
        || groups
            .iter()
            .any(|g| g.len() > 4 || !g.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return None;
    }
    if addr == "::1" || addr == "::" {
        return Some(run.to_string());
    }
    let mut kept: Vec<&str> = groups
        .iter()
        .copied()
        .filter(|g| !g.is_empty())
        .take(2)
        .collect();
    kept.retain(|g| !g.is_empty());
    let masked = match kept.len() {
        0 => "::x".to_string(),
        1 => format!("{}::x", kept[0]),
        _ => format!("{}:{}::x", kept[0], kept[1]),
    };
    Some(match scope {
        Some(s) => format!("{masked}%{s}"),
        None => masked,
    })
}

/// Replace the current user's home directory and generic `/home/<user>` style prefixes by `~`.
fn redact_home_dirs(input: &str) -> String {
    let mut out = input.to_string();
    for var in ["USERPROFILE", "HOME"] {
        if let Ok(home) = std::env::var(var) {
            let home = home.trim_end_matches(['\\', '/']).to_string();
            if home.len() > 3 {
                out = replace_ci(&out, &home, "~");
            }
        }
    }
    for prefix in ["C:\\Users\\", "C:/Users/", "/home/", "/Users/"] {
        out = mask_user_segment(&out, prefix);
    }
    out
}

/// ASCII case-insensitive `find` returning a byte index.
fn find_ci(haystack: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    let hay = haystack.as_bytes();
    let needle = needle.as_bytes();
    (0..=hay.len() - needle.len()).find(|&i| hay[i..i + needle.len()].eq_ignore_ascii_case(needle))
}

fn replace_ci(haystack: &str, needle: &str, with: &str) -> String {
    let mut out = String::with_capacity(haystack.len());
    let mut rest = haystack;
    while let Some(pos) = find_ci(rest, needle) {
        out.push_str(&rest[..pos]);
        out.push_str(with);
        rest = &rest[pos + needle.len()..];
    }
    out.push_str(rest);
    out
}

/// Replace `<prefix><user>` by `~`, keeping the separator that follows the user name.
fn mask_user_segment(input: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = find_ci(rest, prefix) {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + prefix.len()..];
        let end = after
            .find(['\\', '/', '"', '\'', ' ', '\t', ',', '}', ']'])
            .unwrap_or(after.len());
        if end == 0 {
            // The prefix is already followed by a separator: nothing to strip.
            out.push_str(prefix);
        } else {
            out.push('~');
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv4_private_and_public_are_masked() {
        assert_eq!(redact_string("192.168.1.10:5000"), "192.168.x.x:5000");
        assert_eq!(
            redact_string("peer 203.0.113.7 dropped"),
            "peer 203.0.x.x dropped"
        );
    }

    #[test]
    fn loopback_and_unspecified_are_preserved() {
        assert_eq!(redact_string("127.0.0.1:47777"), "127.0.0.1:47777");
        assert_eq!(redact_string("bind 0.0.0.0:0"), "bind 0.0.0.0:0");
        assert_eq!(redact_string("::1"), "::1");
    }

    #[test]
    fn ipv6_is_masked() {
        assert_eq!(redact_string("fe80::1ff:fe23:4567:890a"), "fe80:1ff::x");
        assert_eq!(redact_string("[2001:db8::5]:9"), "[2001:db8::x]:9");
    }

    #[test]
    fn versions_and_device_names_are_not_treated_as_addresses() {
        assert_eq!(redact_string("MicWeave 0.1.0"), "MicWeave 0.1.0");
        assert_eq!(
            redact_string("alsa_output.pci-0000_00_1f.3.analog-stereo"),
            "alsa_output.pci-0000_00_1f.3.analog-stereo"
        );
    }

    #[test]
    fn home_directories_are_masked() {
        assert_eq!(
            redact_string("C:\\Users\\alice\\AppData\\Roaming\\micweave.toml"),
            "~\\AppData\\Roaming\\micweave.toml"
        );
        assert_eq!(redact_string("/home/bob/micweave.toml"), "~/micweave.toml");
        assert_eq!(
            redact_string("/Users/carol/Library/Application Support/x"),
            "~/Library/Application Support/x"
        );
    }

    #[test]
    fn nested_values_are_redacted() {
        let value = json!({
            "addr": "10.0.0.5:9000",
            "list": ["/home/dave/a.wav", "127.0.0.1:1"],
            "nested": { "path": "C:/Users/erin/x" },
            "count": 3,
        });
        let redacted = redact_value(&value);
        assert_eq!(redacted["addr"], json!("10.0.x.x:9000"));
        assert_eq!(redacted["list"][0], json!("~/a.wav"));
        assert_eq!(redacted["list"][1], json!("127.0.0.1:1"));
        assert_eq!(redacted["nested"]["path"], json!("~/x"));
        assert_eq!(redacted["count"], json!(3));
    }

    #[test]
    fn report_has_expected_sections_without_audio() {
        let report = build_report(None, None);
        for key in [
            "generated_at_unix",
            "micweave",
            "platform",
            "devices",
            "config",
            "session_status",
            "privacy",
        ] {
            assert!(report.get(key).is_some(), "missing section {key}");
        }
        assert_eq!(report["privacy"]["audio_included"], json!(false));
        assert_eq!(report["config"]["provided"], json!(false));
        let text = render(&report).expect("render");
        assert!(text.contains("\"version\""));
        assert!(!text.to_lowercase().contains("pcm"));
    }

    #[test]
    fn missing_status_file_is_reported_not_fatal() {
        let missing = std::env::temp_dir().join("micweave-diag-does-not-exist.json");
        let report = build_report(Some(&missing), None);
        assert_eq!(report["session_status"]["found"], json!(false));
    }
}
