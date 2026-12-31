use anyhow::{Context, Result, anyhow};
use serde::Deserialize;

pub const REPO_OWNER: &str = "murples1999";
pub const REPO_NAME: &str = "tincan";
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone)]
pub struct AvailableUpdate {
    pub version: String,
    #[allow(dead_code)]
    pub asset_name: String,
    pub download_url: String,
}

#[derive(Debug, Clone)]
pub enum UpdateCheck {
    UpToDate,
    Available(AvailableUpdate),
}

#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

#[derive(Debug, Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
}

pub fn parse_semver(raw: &str) -> Option<(u32, u32, u32)> {
    let clean = raw.trim().trim_start_matches('v');
    let core = clean.split('-').next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

fn expected_asset_name() -> Option<&'static str> {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        Some("TinCan-Linux-x86_64.tar.gz")
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        Some("TinCan-Windows-x86_64.exe")
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        Some("TinCan-macOS-AppleSilicon.dmg")
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        Some("TinCan-macOS-Intel.dmg")
    }
    #[cfg(not(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
    )))]
    {
        None
    }
}

fn http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(format!("TinCan/{}", CURRENT_VERSION))
        .timeout(std::time::Duration::from_secs(60))
        .build()
        .context("build HTTP client")
}

pub async fn check_for_update() -> Result<UpdateCheck> {
    let Some(asset_name) = expected_asset_name() else {
        return Ok(UpdateCheck::UpToDate);
    };

    let url = format!(
        "https://api.github.com/repos/{}/{}/releases/latest",
        REPO_OWNER, REPO_NAME
    );
    let client = http_client()?;
    let resp = client
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .context("Could not reach GitHub releases")?;

    if !resp.status().is_success() {
        return Err(anyhow!("GitHub returned HTTP {}", resp.status()));
    }

    let release: GithubRelease = resp.json().await.context("Parse GitHub release JSON")?;
    if release.draft || release.prerelease {
        return Ok(UpdateCheck::UpToDate);
    }

    let current = parse_semver(CURRENT_VERSION).unwrap_or((0, 0, 0));
    let latest = parse_semver(&release.tag_name)
        .ok_or_else(|| anyhow!("Unrecognized release version {}", release.tag_name))?;

    if latest <= current {
        return Ok(UpdateCheck::UpToDate);
    }

    let asset = release
        .assets
        .into_iter()
        .find(|a| a.name == asset_name)
        .ok_or_else(|| anyhow!("Release {} does not have {} yet", release.tag_name, asset_name))?;

    Ok(UpdateCheck::Available(AvailableUpdate {
        version: release.tag_name,
        asset_name: asset.name,
        download_url: asset.browser_download_url,
    }))
}

pub async fn download_and_install(update: &AvailableUpdate) -> Result<()> {
    let client = http_client()?;
    let resp = client
        .get(&update.download_url)
        .send()
        .await
        .context("Download update failed")?;
    if !resp.status().is_success() {
        return Err(anyhow!("Download failed with HTTP {}", resp.status()));
    }
    let bytes = resp.bytes().await.context("Read update bytes")?;

    let tmp_dir = std::env::temp_dir().join(format!("tincan-update-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp_dir)?;

    #[cfg(target_os = "linux")]
    {
        install_linux(&bytes, &tmp_dir)?;
    }

    #[cfg(target_os = "windows")]
    {
        install_windows(&bytes, &tmp_dir)?;
    }

    #[cfg(target_os = "macos")]
    {
        install_macos(&bytes, &tmp_dir)?;
    }

    Ok(())
}

#[cfg(target_os = "linux")]
fn install_linux(tar_gz_bytes: &[u8], tmp_dir: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let gz = flate2::read::GzDecoder::new(tar_gz_bytes);
    let mut archive = tar::Archive::new(gz);
    archive.unpack(tmp_dir).context("Extract Linux update archive")?;

    let new_bin = tmp_dir.join("TinCan").join("tincan");
    if !new_bin.is_file() {
        return Err(anyhow!("Update archive did not contain TinCan/tincan"));
    }

    let current_exe = std::env::current_exe().context("Locate current executable")?;
    let parent = current_exe
        .parent()
        .ok_or_else(|| anyhow!("Invalid executable path"))?;
    let staged = parent.join("tincan.new");
    std::fs::copy(&new_bin, &staged).context("Stage updated binary")?;
    std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))?;

    // Unlink old binary first (avoids ETXTBSY on Linux while running) and rename new one in place.
    let _ = std::fs::remove_file(&current_exe);
    std::fs::rename(&staged, &current_exe).context("Replace binary with updated version")?;
    let _ = std::fs::remove_dir_all(tmp_dir);

    let _ = std::process::Command::new(&current_exe).spawn();
    std::process::exit(0);
}

#[cfg(target_os = "windows")]
fn install_windows(exe_bytes: &[u8], tmp_dir: &std::path::Path) -> Result<()> {
    use std::os::windows::process::CommandExt;

    let current_exe = std::env::current_exe().context("Locate current executable")?;
    let staged = tmp_dir.join("TinCan.new.exe");
    std::fs::write(&staged, exe_bytes).context("Write updated Windows executable")?;

    let script = tmp_dir.join("apply-update.cmd");
    let script_body = format!(
        "@echo off\r\nping 127.0.0.1 -n 3 > nul\r\nmove /Y \"{}\" \"{}\"\r\nstart \"\" \"{}\"\r\nrmdir /S /Q \"{}\"\r\n",
        staged.display(),
        current_exe.display(),
        current_exe.display(),
        tmp_dir.display(),
    );
    std::fs::write(&script, script_body)?;

    const CREATE_NO_WINDOW: u32 = 0x08000000;
    std::process::Command::new("cmd")
        .args(["/C", script.to_str().unwrap_or("")])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .context("Launch Windows update helper")?;
    std::process::exit(0);
}

#[cfg(target_os = "macos")]
fn install_macos(dmg_bytes: &[u8], tmp_dir: &std::path::Path) -> Result<()> {
    let dmg_path = tmp_dir.join("TinCan.dmg");
    let mount_dir = tmp_dir.join("mnt");
    std::fs::write(&dmg_path, dmg_bytes).context("Write macOS DMG")?;
    std::fs::create_dir_all(&mount_dir)?;

    let status = std::process::Command::new("hdiutil")
        .args([
            "attach",
            dmg_path.to_str().unwrap_or(""),
            "-nobrowse",
            "-quiet",
            "-mountpoint",
            mount_dir.to_str().unwrap_or(""),
        ])
        .status()
        .context("Mount update DMG")?;
    if !status.success() {
        return Err(anyhow!("Failed to mount update DMG"));
    }

    let current_exe = std::env::current_exe().context("Locate current executable")?;
    // Typical path: /Applications/TinCan.app/Contents/MacOS/tincan
    let target_app = current_exe
        .ancestors()
        .find(|p| p.extension().and_then(|e| e.to_str()) == Some("app"))
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("/Applications/TinCan.app"));

    let src_app = mount_dir.join("TinCan.app");
    if !src_app.exists() {
        let _ = std::process::Command::new("hdiutil")
            .args(["detach", mount_dir.to_str().unwrap_or(""), "-quiet"])
            .status();
        return Err(anyhow!("TinCan.app not found inside update DMG"));
    }

    let script = format!(
        "sleep 1; rm -rf \"{dst}\" && cp -R \"{src}\" \"{dst}\" && hdiutil detach \"{mnt}\" -quiet; rm -rf \"{tmp}\"; open -n \"{dst}\"",
        dst = target_app.display(),
        src = src_app.display(),
        mnt = mount_dir.display(),
        tmp = tmp_dir.display(),
    );
    std::process::Command::new("/bin/sh")
        .args(["-c", &script])
        .spawn()
        .context("Launch macOS update helper")?;
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_semver_tags() {
        assert!(parse_semver("v0.2.0") > parse_semver("0.1.0"));
        assert!(parse_semver("v1.0.0") > parse_semver("v0.9.9"));
        assert_eq!(parse_semver("v0.2.0"), parse_semver("0.2.0"));
    }
}
