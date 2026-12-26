//! Lightweight Tailscale discovery and `tailscale serve` management.
//!
//! Never shells out on the render or PTY hot path; always invoked on a background thread
//! or when the user explicitly toggles Mobile PWA / retries Tailscale setup.

use std::collections::HashMap;
use std::io::{ErrorKind, Read};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::Deserialize;

/// Default HTTPS port used with `tailscale serve` so we never overwrite a user's `:443` service.
pub const DEFAULT_HTTPS_PORT: u16 = 8443;
pub const OPERATOR_CMD: &str = "sudo tailscale set --operator=$USER";
pub const INSTALL_URL: &str = "https://tailscale.com/download";
pub const ANDROID_STORE_URL: &str = "https://play.google.com/store/apps/details?id=com.tailscale.ipn";
pub const IOS_STORE_URL: &str = "https://apps.apple.com/app/tailscale/id1470499037";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TailscaleInfo {
    pub installed: bool,
    pub running: bool,
    pub dns_name: Option<String>,
    pub ipv4: Option<String>,
    pub mobile_peers_total: usize,
    pub mobile_peers_online: usize,
    pub serve_https_url: Option<String>,
    pub serve_enable_url: Option<String>,
    pub serve_operator_cmd: Option<String>,
    pub serve_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServeOutcome {
    Ready(String),
    NeedsOperator { command: String },
    NeedsEnable { url: String, message: String },
    Error(String),
}

#[derive(Deserialize)]
struct StatusJson {
    #[serde(rename = "BackendState")]
    backend_state: Option<String>,
    #[serde(rename = "TailscaleIPs", default)]
    tailscale_ips: Vec<String>,
    #[serde(rename = "Self")]
    self_node: Option<SelfNode>,
    #[serde(rename = "Peer", default)]
    peers: HashMap<String, PeerNode>,
}

#[derive(Deserialize)]
struct SelfNode {
    #[serde(rename = "DNSName")]
    dns_name: Option<String>,
}

#[derive(Deserialize)]
struct PeerNode {
    #[serde(rename = "OS")]
    os: Option<String>,
    #[serde(rename = "Online", default)]
    online: bool,
}

/// Parses `tailscale status --json` into `TailscaleInfo` including mobile peer counts.
pub fn parse_status_json(bytes: &[u8]) -> Option<TailscaleInfo> {
    let parsed = serde_json::from_slice::<StatusJson>(bytes).ok()?;
    let running = parsed.backend_state.as_deref() == Some("Running");
    let dns_name = parsed
        .self_node
        .and_then(|node| node.dns_name)
        .map(|name| name.trim().trim_end_matches('.').to_string())
        .filter(|name| !name.is_empty());
    let ipv4 = parsed
        .tailscale_ips
        .into_iter()
        .find(|ip| ip.starts_with("100.") && ip.parse::<std::net::Ipv4Addr>().is_ok());
    let mut mobile_peers_total = 0usize;
    let mut mobile_peers_online = 0usize;
    for peer in parsed.peers.values() {
        let is_mobile = peer.os.as_deref().is_some_and(|os| {
            os.eq_ignore_ascii_case("android") || os.eq_ignore_ascii_case("ios")
        });
        if is_mobile {
            mobile_peers_total += 1;
            if peer.online {
                mobile_peers_online += 1;
            }
        }
    }
    Some(TailscaleInfo {
        installed: true,
        running,
        dns_name,
        ipv4,
        mobile_peers_total,
        mobile_peers_online,
        serve_https_url: None,
        serve_enable_url: None,
        serve_operator_cmd: None,
        serve_error: None,
    })
}

/// Inspects local Tailscale status with a bounded timeout.
pub fn detect() -> TailscaleInfo {
    let (success, stdout, _) = match run_with_timeout(
        Command::new("tailscale").args(["status", "--json"]),
        Duration::from_secs(3),
    ) {
        Ok(res) => res,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return TailscaleInfo::default();
        }
        Err(_) => {
            return TailscaleInfo {
                installed: true,
                ..TailscaleInfo::default()
            };
        }
    };
    if !success {
        return TailscaleInfo {
            installed: true,
            ..TailscaleInfo::default()
        };
    }
    parse_status_json(&stdout).unwrap_or_else(|| TailscaleInfo {
        installed: true,
        ..TailscaleInfo::default()
    })
}

/// Exposes `http://127.0.0.1:<local_port>` over HTTPS on the tailnet via `tailscale serve`.
pub fn start_serve(local_port: u16, https_port: u16) -> ServeOutcome {
    let info = detect();
    if !info.installed {
        return ServeOutcome::Error("Tailscale is not installed".to_string());
    }
    if !info.running {
        return ServeOutcome::Error("Tailscale is not running".to_string());
    }
    let https_arg = format!("--https={https_port}");
    let target = format!("http://127.0.0.1:{local_port}");
    let (success, stdout, stderr) = match run_with_timeout(
        Command::new("tailscale").args(["serve", "--bg", &https_arg, &target]),
        Duration::from_secs(3),
    ) {
        Ok(res) => res,
        Err(err) => return ServeOutcome::Error(format!("tailscale serve unavailable: {err}")),
    };

    let stdout_s = String::from_utf8_lossy(&stdout);
    let stderr_s = String::from_utf8_lossy(&stderr);
    let combined = format!("{stderr_s}\n{stdout_s}");

    if let Some(url) = extract_enable_url(&combined) {
        return ServeOutcome::NeedsEnable {
            url,
            message: "Enable Serve on your tailnet".to_string(),
        };
    }

    if !success {
        let lower = combined.to_ascii_lowercase();
        if lower.contains("access denied")
            || lower.contains("operator")
            || lower.contains("permission")
            || lower.contains("root")
        {
            return ServeOutcome::NeedsOperator {
                command: OPERATOR_CMD.to_string(),
            };
        }
        if lower.contains("https") && lower.contains("not enabled") {
            return ServeOutcome::Error("Enable HTTPS in Tailscale Admin > DNS".to_string());
        }
        if lower.contains("serve is not enabled") {
            return ServeOutcome::Error("Enable Serve in Tailscale Admin".to_string());
        }
        let msg = stderr_s
            .lines()
            .chain(stdout_s.lines())
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("tailscale serve failed");
        return ServeOutcome::Error(msg.chars().take(64).collect());
    }

    if let Some(dns) = info.dns_name {
        let url = if https_port == 443 {
            format!("https://{dns}")
        } else {
            format!("https://{dns}:{https_port}")
        };
        ServeOutcome::Ready(url)
    } else {
        ServeOutcome::Error("Tailscale MagicDNS name missing".to_string())
    }
}

/// Removes the `tailscale serve` mapping Rustty created.
pub fn stop_serve(https_port: u16) {
    let https_arg = format!("--https={https_port}");
    let _ = run_with_timeout(
        Command::new("tailscale").args(["serve", &https_arg, "off"]),
        Duration::from_secs(3),
    );
}

/// Returns true when native Polkit elevation (`pkexec`) is available (Linux).
pub fn supports_pkexec() -> bool {
    #[cfg(target_os = "linux")]
    {
        std::path::Path::new("/usr/bin/pkexec").exists()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Runs `pkexec tailscale set --operator=<user>` so the user can approve HTTPS Serve with 1 click.
#[cfg(target_os = "linux")]
pub fn authorize_operator_pkexec() -> Result<(), String> {
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .map_err(|_| "Could not determine username".to_string())?;
    let valid = !user.is_empty()
        && user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !valid {
        return Err("Invalid username".to_string());
    }
    let op_arg = format!("--operator={user}");
    let (success, _stdout, stderr) = run_with_timeout(
        Command::new("/usr/bin/pkexec").args(["tailscale", "set", &op_arg]),
        Duration::from_secs(60),
    )
    .map_err(|err| format!("pkexec failed: {err}"))?;
    if success {
        Ok(())
    } else {
        let msg = String::from_utf8_lossy(&stderr);
        let first = msg.lines().map(str::trim).find(|l| !l.is_empty());
        Err(first.unwrap_or("Authorization cancelled").chars().take(64).collect())
    }
}

#[cfg(not(target_os = "linux"))]
pub fn authorize_operator_pkexec() -> Result<(), String> {
    Err("Run command in terminal".to_string())
}

/// Extracts an interactive `https://login.tailscale.com/...` URL printed by `tailscale serve`.
pub fn extract_enable_url(text: &str) -> Option<String> {
    let marker = "https://login.tailscale.com/";
    let start = text.find(marker)?;
    let tail = &text[start..];
    let end = tail
        .find(|ch: char| ch.is_whitespace() || matches!(ch, '"' | '\'' | '>' | ')'))
        .unwrap_or(tail.len());
    let url = &tail[..end];
    (url.len() > marker.len()).then(|| url.to_string())
}

/// Runs a subprocess capturing stdout/stderr concurrently so output printed before a
/// blocking prompt (like `tailscale serve`'s enable link) is preserved on timeout.
fn run_with_timeout(
    cmd: &mut Command,
    timeout: Duration,
) -> std::io::Result<(bool, Vec<u8>, Vec<u8>)> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stdout_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let err_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stderr_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    let success = loop {
        match child.try_wait()? {
            Some(status) => break status.success(),
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
            None => std::thread::sleep(Duration::from_millis(25)),
        }
    };

    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();
    Ok((success, stdout, stderr))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_tailscale_serve_enable_url() {
        let sample = "\nServe is not enabled on your tailnet.\nTo enable, visit:\n\n         https://login.tailscale.com/f/serve?node=nkgwkw3FGQ11CNTRL\n\n";
        assert_eq!(
            extract_enable_url(sample).as_deref(),
            Some("https://login.tailscale.com/f/serve?node=nkgwkw3FGQ11CNTRL")
        );
        assert_eq!(extract_enable_url("access denied: operator required"), None);
    }

    #[test]
    fn counts_online_and_offline_mobile_peers() {
        let json = br#"{
            "BackendState": "Running",
            "TailscaleIPs": ["100.116.138.93"],
            "Self": { "DNSName": "fedora.tail.ts.net." },
            "Peer": {
                "a": { "OS": "android", "Online": false },
                "b": { "OS": "iOS", "Online": true },
                "c": { "OS": "linux", "Online": true }
            }
        }"#;
        let info = parse_status_json(json).expect("parse status");
        assert!(info.running);
        assert_eq!(info.dns_name.as_deref(), Some("fedora.tail.ts.net"));
        assert_eq!(info.ipv4.as_deref(), Some("100.116.138.93"));
        assert_eq!(info.mobile_peers_total, 2);
        assert_eq!(info.mobile_peers_online, 1);
    }
}
