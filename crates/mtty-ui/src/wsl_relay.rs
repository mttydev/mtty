//! Windows WSL distro discovery & zero-install agent hook relay (mtty P1 track).
//!
//! Host mtty detects installed WSL distributions (`wsl.exe --list --verbose`),
//! translates paths between WSL POSIX paths and Windows UNC paths
//! (`\\wsl$\<distro>\...`), and generates a lightweight POSIX shell relay hook
//! that forwards agent status events from inside WSL to host mtty over
//! localhost without installing mtty inside WSL.

use serde::{Deserialize, Serialize};

/// One discovered Windows Subsystem for Linux distribution.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WslDistro {
    pub name: String,
    pub state: String,
    pub version: u8,
    pub is_default: bool,
}

/// Structured hook/status event forwarded from an agent running inside WSL to
/// the Windows host mtty instance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WslRelayEvent {
    pub distro: String,
    pub agent: String,
    pub session_id: String,
    pub cwd: String,
    pub state: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub timestamp_ms: u64,
}

/// Decode `wsl.exe --list --verbose` output (which Windows emits as UTF-16LE
/// by default, or UTF-8 when `WSL_UTF8=1`) into structured [`WslDistro`] rows.
pub fn parse_wsl_list_output(raw: &[u8]) -> Vec<WslDistro> {
    let text = decode_wsl_text(raw);
    let mut distros = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("NAME") {
            continue;
        }
        let is_default = trimmed.starts_with('*');
        let body = trimmed.trim_start_matches('*').trim();
        let parts: Vec<&str> = body.split_whitespace().collect();
        if parts.len() < 3 {
            continue;
        }
        let Ok(version) = parts[parts.len() - 1].parse::<u8>() else {
            continue;
        };
        let state = parts[parts.len() - 2].to_owned();
        let name = parts[..parts.len() - 2].join(" ");
        if name.is_empty() {
            continue;
        }
        distros.push(WslDistro {
            name,
            state,
            version,
            is_default,
        });
    }
    distros
}

fn decode_wsl_text(raw: &[u8]) -> String {
    if raw.len() >= 2 && raw[0] == 0xFF && raw[1] == 0xFE {
        return decode_utf16_le(&raw[2..]);
    }
    // Heuristic for BOM-less UTF-16LE from `wsl.exe`: high ratio of zero high bytes.
    if raw.len() >= 4 && raw.len() % 2 == 0 {
        let zero_odd = raw.iter().skip(1).step_by(2).filter(|&&b| b == 0).count();
        if zero_odd * 4 >= raw.len() {
            return decode_utf16_le(raw);
        }
    }
    String::from_utf8_lossy(raw)
        .trim_start_matches('\u{feff}')
        .to_owned()
}

fn decode_utf16_le(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
        .collect();
    String::from_utf16_lossy(&units)
}

/// Convert a WSL POSIX path (`/home/dev/repo`) into a Windows UNC path
/// (`\\wsl$\Ubuntu\home\dev\repo`), or map `/mnt/<drive>/...` back to
/// `<DRIVE>:\...`.
pub fn wsl_to_windows_path(distro: &str, posix_path: &str) -> String {
    let trimmed = posix_path.trim();
    if let Some(rest) = trimmed.strip_prefix("/mnt/") {
        let mut parts = rest.splitn(2, '/');
        if let Some(drive) = parts
            .next()
            .filter(|d| d.len() == 1 && d.bytes().all(|b| b.is_ascii_alphabetic()))
        {
            let tail = parts.next().unwrap_or("").replace('/', "\\");
            let drive_upper = drive.to_ascii_uppercase();
            return if tail.is_empty() {
                format!("{drive_upper}:\\")
            } else {
                format!("{drive_upper}:\\{tail}")
            };
        }
    }
    let rel = trimmed.trim_start_matches('/').replace('/', "\\");
    if rel.is_empty() {
        format!(r"\\wsl$\{distro}")
    } else {
        format!(r"\\wsl$\{distro}\{rel}")
    }
}

/// Convert a Windows path (`C:\Users\dev\repo`) into a WSL `/mnt/c/...` path.
pub fn windows_to_wsl_path(win_path: &str) -> Option<String> {
    let trimmed = win_path.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = (bytes[0] as char).to_ascii_lowercase();
        let rest = trimmed[2..]
            .trim_start_matches(['\\', '/'])
            .replace('\\', "/");
        return Some(if rest.is_empty() {
            format!("/mnt/{drive}")
        } else {
            format!("/mnt/{drive}/{rest}")
        });
    }
    None
}

/// Generate a zero-dependency POSIX shell hook script that forwards agent
/// status events from inside WSL to the Windows host mtty loopback relay
/// endpoint (no mtty installation inside WSL required).
pub fn generate_wsl_relay_script(host_port: u16, token: &str) -> String {
    format!(
        r#"#!/usr/bin/env sh
# Lightweight mtty WSL agent status relay (no mtty binary needed inside WSL).
set -eu
MTTY_RELAY_HOST="${{MTTY_RELAY_HOST:-127.0.0.1}}"
MTTY_RELAY_PORT="{host_port}"
MTTY_RELAY_TOKEN="{token}"
DISTRO="${{WSL_DISTRO_NAME:-WSL}}"
AGENT="${{1:-unknown}}"
STATE="${{2:-working}}"
SESSION_ID="${{3:-default}}"
SUMMARY="${{4:-}}"
CWD="$(pwd)"
TS="$(date +%s)000"

PAYLOAD="$(printf '{{"distro":"%s","agent":"%s","session_id":"%s","cwd":"%s","state":"%s","summary":"%s","timestamp_ms":%s}}' \
  "$DISTRO" "$AGENT" "$SESSION_ID" "$CWD" "$STATE" "$SUMMARY" "$TS")"

if command -v curl >/dev/null 2>&1; then
  curl -fsS --max-time 2 \
    -H "Content-Type: application/json" \
    -H "Authorization: Bearer $MTTY_RELAY_TOKEN" \
    -d "$PAYLOAD" \
    "http://$MTTY_RELAY_HOST:$MTTY_RELAY_PORT/wsl/relay" >/dev/null 2>&1 || true
fi
"#
    )
}

/// Parse and validate a JSON relay payload received from a WSL hook script.
pub fn parse_relay_event(json_line: &str) -> Result<WslRelayEvent, String> {
    let event: WslRelayEvent =
        serde_json::from_str(json_line).map_err(|e| format!("invalid wsl relay payload: {e}"))?;
    if event.distro.trim().is_empty() || event.agent.trim().is_empty() {
        return Err("wsl relay event requires non-empty distro and agent".into());
    }
    Ok(event)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_utf16le_and_utf8_wsl_list_verbose() {
        let text = "  NAME            STATE           VERSION\r\n* Ubuntu-24.04    Running         2\r\n  Debian          Stopped         2\r\n";
        let mut utf16 = vec![0xFFu8, 0xFEu8];
        for unit in text.encode_utf16() {
            utf16.extend_from_slice(&unit.to_le_bytes());
        }
        let parsed = parse_wsl_list_output(&utf16);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].name, "Ubuntu-24.04");
        assert!(parsed[0].is_default);
        assert_eq!(parsed[0].state, "Running");
        assert_eq!(parsed[0].version, 2);
        assert_eq!(parsed[1].name, "Debian");
        assert!(!parsed[1].is_default);

        let parsed_utf8 = parse_wsl_list_output(text.as_bytes());
        assert_eq!(parsed_utf8, parsed);
    }

    #[test]
    fn translates_wsl_and_windows_paths_and_parses_relay_events() {
        assert_eq!(
            wsl_to_windows_path("Ubuntu-24.04", "/home/dev/repo"),
            r"\\wsl$\Ubuntu-24.04\home\dev\repo"
        );
        assert_eq!(
            wsl_to_windows_path("Ubuntu-24.04", "/mnt/c/Users/dev/miao"),
            r"C:\Users\dev\miao"
        );
        assert_eq!(
            windows_to_wsl_path(r"D:\workspace\mtty").as_deref(),
            Some("/mnt/d/workspace/mtty")
        );

        let script = generate_wsl_relay_script(45123, "tok-abc");
        assert!(script.contains("45123"));
        assert!(script.contains("/wsl/relay"));

        let evt = parse_relay_event(
            r#"{"distro":"Ubuntu-24.04","agent":"claude-code","session_id":"s1","cwd":"/home/dev/repo","state":"needs_you","summary":"Approval required","timestamp_ms":1700000000000}"#,
        )
        .unwrap();
        assert_eq!(evt.distro, "Ubuntu-24.04");
        assert_eq!(evt.state, "needs_you");
    }
}
