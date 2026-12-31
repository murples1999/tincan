use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tokio::time::{Duration, timeout};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TailscalePeerInfo {
    pub host_name: String,
    pub dns_name: String,
    pub tailscale_ip: String,
    pub online: bool,
    pub os: String,
    #[serde(default)]
    pub owner_name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NetworkHealth {
    pub shields_up: bool,
    pub firewall_needs_check: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum TailscaleState {
    NotInstalled,
    DaemonStopped {
        binary_path: String,
        details: String,
    },
    NeedsLogin {
        binary_path: String,
        auth_url: Option<String>,
    },
    Connected {
        binary_path: String,
        self_ip: String,
        dns_name: Option<String>,
        hostname: String,
        tailnet_name: Option<String>,
        peers: Vec<TailscalePeerInfo>,
    },
}

impl TailscaleState {
    pub fn is_connected(&self) -> bool {
        matches!(self, Self::Connected { .. })
    }

    pub fn self_ip(&self) -> Option<&str> {
        match self {
            Self::Connected { self_ip, .. } => Some(self_ip.as_str()),
            _ => None,
        }
    }

    pub fn dns_name(&self) -> Option<&str> {
        match self {
            Self::Connected { dns_name, .. } => dns_name.as_deref(),
            _ => None,
        }
    }

    pub fn summary(&self) -> String {
        match self {
            Self::NotInstalled => "Tailscale not installed".into(),
            Self::DaemonStopped { .. } => "Tailscale not responding".into(),
            Self::NeedsLogin { .. } => "Tailscale sign-in required".into(),
            Self::Connected {
                self_ip,
                tailnet_name,
                ..
            } => {
                if let Some(net) = tailnet_name {
                    format!("Connected ({}) · {}", net, self_ip)
                } else {
                    format!("Connected · {}", self_ip)
                }
            }
        }
    }
}

/// Locate the Tailscale CLI binary across Linux, macOS, and Windows.
pub fn find_tailscale_binary() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    let candidates = [
        "tailscale.exe",
        r"C:\Program Files\Tailscale\tailscale.exe",
        r"C:\Program Files (x86)\Tailscale\tailscale.exe",
    ];

    #[cfg(target_os = "macos")]
    let candidates = [
        "tailscale",
        "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
        "/opt/homebrew/bin/tailscale",
        "/usr/local/bin/tailscale",
    ];

    #[cfg(all(unix, not(target_os = "macos")))]
    let candidates = [
        "tailscale",
        "/usr/bin/tailscale",
        "/usr/local/bin/tailscale",
        "/snap/bin/tailscale",
    ];

    for candidate in candidates {
        let path = PathBuf::from(candidate);
        if path.is_absolute() {
            if path.is_file() {
                return Some(path);
            }
        } else if which_in_path(candidate).is_some() {
            return Some(path);
        }
    }
    None
}

fn which_in_path(bin: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let full = dir.join(bin);
        if full.is_file() {
            return Some(full);
        }
    }
    None
}

#[derive(Debug, Deserialize)]
struct RawStatus {
    #[serde(rename = "BackendState")]
    backend_state: Option<String>,
    #[serde(rename = "AuthURL")]
    auth_url: Option<String>,
    #[serde(rename = "Self")]
    self_node: Option<RawNode>,
    #[serde(rename = "Peer")]
    peer: Option<HashMap<String, RawNode>>,
    #[serde(rename = "User")]
    user: Option<HashMap<String, RawUser>>,
    #[serde(rename = "CurrentTailnet")]
    current_tailnet: Option<RawTailnet>,
}

#[derive(Debug, Deserialize)]
struct RawUser {
    #[serde(rename = "LoginName")]
    login_name: Option<String>,
    #[serde(rename = "DisplayName")]
    display_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawTailnet {
    #[serde(rename = "Name")]
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawNode {
    #[serde(rename = "HostName")]
    host_name: Option<String>,
    #[serde(rename = "DNSName")]
    dns_name: Option<String>,
    #[serde(rename = "TailscaleIPs")]
    tailscale_ips: Option<Vec<String>>,
    #[serde(rename = "Online")]
    online: Option<bool>,
    #[serde(rename = "OS")]
    os: Option<String>,
    #[serde(rename = "UserID")]
    user_id: Option<u64>,
}

/// Build a command that runs the Tailscale CLI.
fn tailscale_command(bin: &Path) -> Command {
    #[allow(unused_mut)]
    let mut command = Command::new(bin);
    // The macOS app and its CLI are the same executable. Without this, it can try to start the app
    // instead of the CLI when it is not run from a terminal.
    #[cfg(target_os = "macos")]
    command.env("TAILSCALE_BE_CLI", "1");
    command
}

/// Inspect existing Tailscale installation and live connection state without modifying it.
pub async fn detect_tailscale() -> TailscaleState {
    let Some(bin) = find_tailscale_binary() else {
        return TailscaleState::NotInstalled;
    };
    query_tailscale(&bin).await
}

async fn query_tailscale(bin: &Path) -> TailscaleState {
    let bin_str = bin.to_string_lossy().to_string();

    let output = match timeout(
        Duration::from_secs(4),
        tailscale_command(bin)
            .args(["status", "--json"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output(),
    )
    .await
    {
        Ok(Ok(out)) => out,
        Ok(Err(err)) => {
            return TailscaleState::DaemonStopped {
                binary_path: bin_str,
                details: err.to_string(),
            };
        }
        Err(_) => {
            return TailscaleState::DaemonStopped {
                binary_path: bin_str,
                details: "Timed out querying tailscale status".into(),
            };
        }
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    if let Ok(raw) = serde_json::from_str::<RawStatus>(&stdout) {
        let state = raw.backend_state.as_deref().unwrap_or("");
        let auth_url = raw.auth_url.filter(|u| !u.trim().is_empty());

        if state == "Running" {
            let self_node = raw.self_node;
            let self_ip = self_node
                .as_ref()
                .and_then(|n| n.tailscale_ips.as_ref())
                .and_then(|ips| {
                    ips.iter()
                        .find(|ip| ip.starts_with("100."))
                        .or_else(|| ips.first())
                })
                .cloned()
                .unwrap_or_default();

            if !self_ip.is_empty() {
                let dns_name = self_node
                    .as_ref()
                    .and_then(|n| n.dns_name.clone())
                    .map(|d| d.trim_end_matches('.').to_string())
                    .filter(|d| !d.is_empty());
                let hostname = self_node
                    .as_ref()
                    .and_then(|n| n.host_name.clone())
                    .unwrap_or_else(|| "this-device".into());
                let tailnet_name = raw.current_tailnet.and_then(|t| t.name);

                let users = raw.user.unwrap_or_default();
                let mut peers = Vec::new();
                if let Some(peer_map) = raw.peer {
                    for node in peer_map.into_values() {
                        let ip = node
                            .tailscale_ips
                            .as_ref()
                            .and_then(|ips| {
                                ips.iter()
                                    .find(|ip| ip.starts_with("100."))
                                    .or_else(|| ips.first())
                            })
                            .cloned()
                            .unwrap_or_default();
                        if ip.is_empty() {
                            continue;
                        }
                        let owner_name = node
                            .user_id
                            .and_then(|uid| users.get(&uid.to_string()))
                            .map(|u| {
                                let disp = u.display_name.as_deref().unwrap_or("").trim();
                                if !disp.is_empty() {
                                    disp.to_string()
                                } else {
                                    u.login_name
                                        .as_deref()
                                        .unwrap_or("")
                                        .split('@')
                                        .next()
                                        .unwrap_or("")
                                        .to_string()
                                }
                            })
                            .unwrap_or_default();

                        peers.push(TailscalePeerInfo {
                            host_name: node.host_name.unwrap_or_else(|| ip.clone()),
                            dns_name: node
                                .dns_name
                                .unwrap_or_default()
                                .trim_end_matches('.')
                                .to_string(),
                            tailscale_ip: ip,
                            online: node.online.unwrap_or(false),
                            os: node.os.unwrap_or_default(),
                            owner_name,
                        });
                    }
                }
                peers.sort_by(|a, b| {
                    b.online
                        .cmp(&a.online)
                        .then_with(|| a.host_name.to_lowercase().cmp(&b.host_name.to_lowercase()))
                });

                return TailscaleState::Connected {
                    binary_path: bin_str,
                    self_ip,
                    dns_name,
                    hostname,
                    tailnet_name,
                    peers,
                };
            }
        }

        if matches!(state, "NeedsLogin" | "NeedsMachineAuth" | "Stopped" | "NoState") {
            return TailscaleState::NeedsLogin {
                binary_path: bin_str,
                auth_url,
            };
        }
    }

    let combined = format!("{} {}", stdout.trim(), stderr.trim());
    if combined.to_lowercase().contains("logged out")
        || combined.to_lowercase().contains("needs login")
    {
        return TailscaleState::NeedsLogin {
            binary_path: bin_str,
            auth_url: extract_https_url(&combined),
        };
    }

    TailscaleState::DaemonStopped {
        binary_path: bin_str,
        details: if combined.trim().is_empty() {
            "Tailscale daemon is not responding".into()
        } else {
            combined.trim().to_string()
        },
    }
}

/// Start an easy guided Tailscale login flow (`tailscale up` / `tailscale login`) and open the
/// browser login URL when Tailscale provides one.
pub async fn start_tailscale_login() -> Result<String> {
    let bin = find_tailscale_binary()
        .ok_or_else(|| anyhow!("Tailscale is not installed on this machine yet"))?;

    let child = tailscale_command(&bin)
        .args(["up"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Failed to launch `tailscale up`")?;

    // Wait briefly to see if it finishes immediately or prints a login URL.
    match timeout(Duration::from_secs(3), child.wait_with_output()).await {
        Ok(Ok(out)) => {
            let combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            if let Some(url) = extract_https_url(&combined) {
                let _ = open_in_browser(&url);
                return Ok(format!("Opened Tailscale sign-in page: {}", url));
            }
            if out.status.success() {
                return Ok("Tailscale connected!".into());
            }
            Err(anyhow!("tailscale up returned: {}", combined.trim()))
        }
        Ok(Err(err)) => Err(anyhow!("tailscale up failed: {}", err)),
        Err(_) => {
            // `tailscale up` blocks waiting for interactive browser sign-in; check status for AuthURL.
            if let TailscaleState::NeedsLogin {
                auth_url: Some(url),
                ..
            } = detect_tailscale().await
            {
                let _ = open_in_browser(&url);
                return Ok(format!("Opened Tailscale sign-in in your browser: {}", url));
            }
            Ok("Tailscale login started — complete sign-in in your browser, then click Refresh.".into())
        }
    }
}

/// Automated / guided installation helper for users who do not have Tailscale installed yet.
pub async fn launch_automated_install() -> Result<String> {
    #[cfg(target_os = "windows")]
    {
        if which_in_path("winget.exe").is_some() || which_in_path("winget").is_some() {
            Command::new("winget")
                .args([
                    "install",
                    "--id",
                    "Tailscale.Tailscale",
                    "-e",
                    "--accept-package-agreements",
                    "--accept-source-agreements",
                ])
                .spawn()
                .context("Failed to launch winget Tailscale installer")?;
            return Ok("Started Tailscale installation via winget. Click Refresh once it finishes.".into());
        }
        open_in_browser("https://tailscale.com/download/windows")?;
        return Ok("Opened Tailscale for Windows download page.".into());
    }

    #[cfg(target_os = "macos")]
    {
        if which_in_path("brew").is_some() {
            Command::new("brew")
                .args(["install", "--cask", "tailscale"])
                .spawn()
                .context("Failed to launch Homebrew Tailscale install")?;
            return Ok("Started Tailscale installation via Homebrew. Open Tailscale from Applications once complete.".into());
        }
        open_in_browser("https://tailscale.com/download/macos")?;
        return Ok("Opened Tailscale for macOS download page.".into());
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        open_in_browser("https://tailscale.com/download/linux")?;
        Ok("Opened Tailscale for Linux setup page (or run: curl -fsSL https://tailscale.com/install.sh | sh).".into())
    }
}

pub fn recommended_install_command() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        "winget install Tailscale.Tailscale"
    }
    #[cfg(target_os = "macos")]
    {
        "brew install --cask tailscale"
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        "curl -fsSL https://tailscale.com/install.sh | sh && sudo tailscale up"
    }
}

pub fn open_in_browser(url: &str) -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        Command::new("cmd").args(["/C", "start", "", url]).spawn()?;
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open").arg(url).spawn()?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Command::new("xdg-open").arg(url).spawn()?;
    }
    Ok(())
}

fn extract_https_url(text: &str) -> Option<String> {
    text.split_whitespace()
        .find(|w| w.starts_with("https://"))
        .map(|w| w.trim_matches(|c: char| c == '"' || c == '\'' || c == ')' || c == '.').to_string())
}

/// Checks for the two most common Tailscale / OS firewall blockers:
/// 1. Tailscale `ShieldsUp` ("Block incoming connections")
/// 2. Active Linux `ufw` firewall that may need port 48721 allowed on `tailscale0`
pub async fn detect_network_health() -> NetworkHealth {
    let mut health = NetworkHealth::default();

    if let Some(bin) = find_tailscale_binary() {
        if let Ok(Ok(out)) = timeout(
            Duration::from_secs(3),
            tailscale_command(&bin)
                .args(["debug", "prefs"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .output(),
        )
        .await
        {
            let text = String::from_utf8_lossy(&out.stdout);
            if text.contains("\"ShieldsUp\": true") || text.contains("\"ShieldsUp\":true") {
                health.shields_up = true;
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        if let Ok(Ok(out)) = timeout(
            Duration::from_secs(2),
            Command::new("systemctl")
                .args(["is-active", "ufw"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .output(),
        )
        .await
        {
            if String::from_utf8_lossy(&out.stdout).trim() == "active" {
                health.firewall_needs_check = true;
            }
        }
    }

    health
}

/// Automatically disables Tailscale ShieldsUp (`--shields-up=false`) so peers on your tailnet
/// can initiate connections to TinCan.
pub async fn fix_shields_up() -> Result<String> {
    let bin = find_tailscale_binary().ok_or_else(|| anyhow!("Tailscale not found"))?;

    let direct = tailscale_command(&bin)
        .args(["set", "--shields-up=false"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await;

    if let Ok(out) = direct {
        if out.status.success() {
            return Ok("Disabled Tailscale Shields Up — incoming connections allowed!".into());
        }
    }

    #[cfg(target_os = "linux")]
    {
        let out = Command::new("pkexec")
            .arg(&bin)
            .args(["set", "--shields-up=false"])
            .output()
            .await
            .context("Failed to run pkexec tailscale set")?;
        if out.status.success() {
            return Ok("Disabled Tailscale Shields Up — incoming connections allowed!".into());
        }
        return Err(anyhow!(
            "Could not disable Shields Up. Run: sudo tailscale set --shields-up=false"
        ));
    }

    #[cfg(not(target_os = "linux"))]
    Err(anyhow!(
        "Turn off 'Allow Incoming Connections' block (Shields Up) in the Tailscale menu."
    ))
}

/// Safely allows TinCan's TCP port ONLY over Tailscale (never exposing LAN or public internet).
pub async fn fix_firewall(port: u16) -> Result<String> {
    #[cfg(target_os = "linux")]
    {
        let port_str = port.to_string();
        let out = Command::new("pkexec")
            .args([
                "ufw",
                "allow",
                "in",
                "on",
                "tailscale0",
                "to",
                "any",
                "port",
                &port_str,
                "proto",
                "tcp",
            ])
            .output()
            .await
            .context("Failed to run pkexec ufw")?;
        if out.status.success() {
            return Ok(format!(
                "Allowed TinCan (port {}) on tailscale0 firewall!",
                port
            ));
        }
        return Err(anyhow!(
            "Could not update ufw. Run: sudo ufw allow in on tailscale0 to any port {} proto tcp",
            port
        ));
    }

    #[cfg(target_os = "windows")]
    {
        let ps = format!(
            "Start-Process netsh -Verb RunAs -Wait -ArgumentList 'advfirewall firewall add rule name=\"TinCan Tailscale\" dir=in action=allow protocol=TCP localport={}'",
            port
        );
        let status = Command::new("powershell")
            .args(["-NoProfile", "-Command", &ps])
            .status()
            .await
            .context("Failed to launch Windows Firewall elevation")?;
        if status.success() {
            return Ok(format!("Added Windows Firewall rule for TinCan port {}.", port));
        }
        return Err(anyhow!("Windows Firewall rule was canceled or failed."));
    }

    #[cfg(target_os = "macos")]
    {
        let _ = open_in_browser("x-apple.systempreferences:com.apple.Network-Settings.extension");
        Ok(format!(
            "Opened macOS Network Settings — allow TinCan (port {}) under Firewall if enabled.",
            port
        ))
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[tokio::test]
    async fn runs_macos_app_binary_as_cli() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).unwrap();
        let bin = dir.join("Tailscale");
        std::fs::write(
            &bin,
            r#"#!/bin/sh
if [ "$TAILSCALE_BE_CLI" != 1 ]; then echo "The Tailscale GUI failed to start"; exit 1; fi
echo '{"BackendState":"Running","Self":{"HostName":"mac","TailscaleIPs":["100.64.0.1"]}}'
"#,
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        let state = query_tailscale(&bin).await;
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(state.self_ip(), Some("100.64.0.1"), "{state:?}");
    }
}
