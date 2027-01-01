use anyhow::{Context, Result, anyhow};
use serde::Deserialize;
#[cfg(target_os = "macos")]
use std::{
    path::{Path, PathBuf},
    process::Command,
};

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
    body: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

/// Built-in fallback release notes for the current version (used instantly before or without network).
pub fn fallback_release_notes() -> &'static str {
    "### Auto-Updater & macOS Login Reliability\n- **Smarter cross-platform auto-updater:** TinCan now checks recent releases and selects the newest release that includes a build for your operating system, so staggered platform builds never cause update errors.\n- **macOS login-item relaunch fix:** Updated the macOS LaunchAgent (`AbandonProcessGroup`) so TinCan reliably reopens after auto-updating when started at login."
}

/// Fetches the release notes markdown for the currently running version from GitHub Releases.
pub async fn fetch_current_release_notes() -> String {
    let url = format!(
        "https://api.github.com/repos/{}/{}/releases/tags/v{}",
        REPO_OWNER, REPO_NAME, CURRENT_VERSION
    );
    if let Ok(client) = http_client() {
        if let Ok(resp) = client
            .get(&url)
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(rel) = resp.json::<GithubRelease>().await {
                    let trimmed = rel.body.trim();
                    if !trimmed.is_empty() {
                        return trimmed.to_string();
                    }
                }
            }
        }
    }
    fallback_release_notes().to_string()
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

fn select_update(
    releases: Vec<GithubRelease>,
    current_version: &str,
    asset_name: &str,
) -> UpdateCheck {
    let current = parse_semver(current_version).unwrap_or((0, 0, 0));
    let mut best: Option<((u32, u32, u32), AvailableUpdate)> = None;

    for release in releases {
        if release.draft || release.prerelease {
            continue;
        }
        let Some(ver) = parse_semver(&release.tag_name) else {
            continue;
        };
        if ver <= current {
            continue;
        }
        let Some(asset) = release.assets.into_iter().find(|a| a.name == asset_name) else {
            continue;
        };
        if best.as_ref().is_none_or(|(best_ver, _)| ver > *best_ver) {
            best = Some((
                ver,
                AvailableUpdate {
                    version: release.tag_name,
                    asset_name: asset.name,
                    download_url: asset.browser_download_url,
                },
            ));
        }
    }

    match best {
        Some((_, update)) => UpdateCheck::Available(update),
        None => UpdateCheck::UpToDate,
    }
}

pub async fn check_for_update() -> Result<UpdateCheck> {
    let Some(asset_name) = expected_asset_name() else {
        return Ok(UpdateCheck::UpToDate);
    };

    let url = format!(
        "https://api.github.com/repos/{}/{}/releases?per_page=10",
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

    let releases: Vec<GithubRelease> = resp.json().await.context("Parse GitHub releases JSON")?;
    Ok(select_update(releases, CURRENT_VERSION, asset_name))
}

pub async fn download_and_install(update: &AvailableUpdate, start_hidden: bool) -> Result<()> {
    // Check before downloading, so a copy that can't be replaced keeps running.
    #[cfg(target_os = "macos")]
    let target_app =
        updatable_app(&std::env::current_exe().context("Locate current executable")?)?;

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
        install_linux(&bytes, &tmp_dir, start_hidden)?;
    }

    #[cfg(target_os = "windows")]
    {
        install_windows(&bytes, &tmp_dir, start_hidden)?;
    }

    #[cfg(target_os = "macos")]
    {
        let installed = install_macos(&bytes, &tmp_dir, &target_app, start_hidden);
        let _ = std::fs::remove_dir_all(&tmp_dir);
        installed?;
    }

    Ok(())
}

#[cfg(target_os = "linux")]
fn install_linux(tar_gz_bytes: &[u8], tmp_dir: &std::path::Path, start_hidden: bool) -> Result<()> {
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

    let mut cmd = std::process::Command::new(&current_exe);
    if start_hidden {
        cmd.arg("--start-hidden");
    }
    let _ = cmd.spawn();
    std::process::exit(0);
}

#[cfg(target_os = "windows")]
fn install_windows(exe_bytes: &[u8], tmp_dir: &std::path::Path, start_hidden: bool) -> Result<()> {
    use std::os::windows::process::CommandExt;

    let current_exe = std::env::current_exe().context("Locate current executable")?;
    let staged = tmp_dir.join("TinCan.new.exe");
    std::fs::write(&staged, exe_bytes).context("Write updated Windows executable")?;

    let extra_arg = if start_hidden { " --start-hidden" } else { "" };
    let script = tmp_dir.join("apply-update.cmd");
    let script_body = format!(
        "@echo off\r\nping 127.0.0.1 -n 3 > nul\r\nmove /Y \"{}\" \"{}\"\r\nstart \"\" \"{}\"{}\r\nrmdir /S /Q \"{}\"\r\n",
        staged.display(),
        current_exe.display(),
        current_exe.display(),
        extra_arg,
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
fn install_macos(
    dmg_bytes: &[u8],
    tmp_dir: &Path,
    target_app: &Path,
    start_hidden: bool,
) -> Result<()> {
    let dmg_path = tmp_dir.join("TinCan.dmg");
    let mount_dir = tmp_dir.join("mnt");
    std::fs::write(&dmg_path, dmg_bytes).context("Write macOS DMG")?;
    std::fs::create_dir_all(&mount_dir)?;

    let status = Command::new("hdiutil")
        .args(["attach", "-nobrowse", "-readonly", "-quiet", "-mountpoint"])
        .arg(&mount_dir)
        .arg(&dmg_path)
        .status()
        .context("Mount update DMG")?;
    if !status.success() {
        return Err(anyhow!("Failed to mount update DMG"));
    }
    let replaced = replace_app(&mount_dir.join("TinCan.app"), target_app);
    let _ = Command::new("hdiutil")
        .args(["detach", "-force", "-quiet"])
        .arg(&mount_dir)
        .status();
    replaced?;
    let _ = std::fs::remove_dir_all(tmp_dir);

    // Relaunch once this process has exited.
    let mut relaunch = Command::new("/bin/sh");
    relaunch
        .args(["-c", "sleep 1; exec open -n \"$@\"", "sh"])
        .arg(target_app);
    if start_hidden {
        relaunch.args(["--args", "--start-hidden"]);
    }
    relaunch
        .spawn()
        .context("Update installed. Quit and reopen TinCan to finish")?;
    std::process::exit(0);
}

/// Finds the app bundle containing `exe`, or explains why it can't be updated in place.
/// Apps opened from the DMG, or relocated by Gatekeeper, run from a read-only volume.
#[cfg(target_os = "macos")]
fn updatable_app(exe: &Path) -> Result<PathBuf> {
    let app = exe
        .ancestors()
        .find(|p| p.extension().is_some_and(|e| e == "app"))
        .ok_or_else(|| anyhow!("TinCan isn't running from TinCan.app"))?;
    let staging = staging_dir(app)?;
    match std::fs::create_dir(&staging) {
        Ok(()) => {
            let _ = std::fs::remove_dir(&staging);
            Ok(app.to_path_buf())
        }
        Err(err) if app.starts_with("/Applications") => Err(anyhow!(
            "TinCan can't write to Applications ({err}). Install the new version from the DMG instead"
        )),
        Err(_) => Err(anyhow!(
            "Move TinCan to Applications and open it from there to get updates"
        )),
    }
}

/// A new directory next to `app`, so that moving bundles in and out of it is a plain rename.
#[cfg(target_os = "macos")]
fn staging_dir(app: &Path) -> Result<PathBuf> {
    let parent = app.parent().context("Invalid app path")?;
    Ok(parent.join(format!(".tincan-update-{}", uuid::Uuid::new_v4())))
}

/// Replaces `target` with a verified copy of `src`. On failure `target` is left as it was.
#[cfg(target_os = "macos")]
fn replace_app(src: &Path, target: &Path) -> Result<()> {
    let staging = staging_dir(target)?;
    std::fs::create_dir(&staging).context("Create update folder")?;
    let staged = staging.join("new.app");
    let previous = staging.join("previous.app");

    let result = (|| {
        let copied = Command::new("cp")
            .arg("-R")
            .arg(src)
            .arg(&staged)
            .status()
            .context("Copy new version")?;
        if !copied.success() {
            return Err(anyhow!("Could not copy the new version"));
        }
        let verified = Command::new("codesign")
            .args(["--verify", "--deep", "--strict"])
            .arg(&staged)
            .status()
            .context("Verify new version")?;
        if !verified.success() {
            return Err(anyhow!("The new version is damaged"));
        }

        std::fs::rename(target, &previous).context("Move the old version aside")?;
        if let Err(err) = std::fs::rename(&staged, target) {
            std::fs::rename(&previous, target).with_context(|| {
                format!("Restore the old version from {}", previous.display())
            })?;
            return Err(err).context("Move the new version into place");
        }
        Ok(())
    })();

    // Never delete the only remaining copy of the app.
    if target.exists() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    result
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

    #[cfg(target_os = "macos")]
    mod macos {
        use super::*;
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        struct TempDir(PathBuf);

        impl TempDir {
            fn new() -> Self {
                let dir = std::env::temp_dir().join(format!("tincan-test-{}", uuid::Uuid::new_v4()));
                fs::create_dir_all(dir.join("installed")).unwrap();
                Self(dir)
            }
        }

        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        fn bundle(app: &Path, version: &str) {
            let macos = app.join("Contents/MacOS");
            fs::create_dir_all(&macos).unwrap();
            fs::write(
                app.join("Contents/Info.plist"),
                format!(
                    "<plist version=\"1.0\"><dict><key>CFBundleExecutable</key><string>tincan</string>\
                     <key>CFBundleIdentifier</key><string>dev.tincan.test</string>\
                     <key>CFBundleVersion</key><string>{version}</string></dict></plist>"
                ),
            )
            .unwrap();
            fs::copy("/usr/bin/true", macos.join("tincan")).unwrap();
            let signed = Command::new("codesign")
                .args(["--force", "--sign", "-"])
                .arg(app)
                .output()
                .unwrap();
            assert!(signed.status.success(), "{signed:?}");
        }

        fn is_version(app: &Path, version: &str) -> bool {
            fs::read_to_string(app.join("Contents/Info.plist"))
                .is_ok_and(|p| p.contains(&format!("<string>{version}</string>")))
        }

        fn entries(dir: &Path) -> usize {
            fs::read_dir(dir).unwrap().count()
        }

        #[test]
        fn replaces_app_and_cleans_up() {
            let tmp = TempDir::new();
            let (src, app) = (tmp.0.join("TinCan.app"), tmp.0.join("installed/TinCan.app"));
            bundle(&src, "2");
            bundle(&app, "1");
            replace_app(&src, &app).unwrap();
            assert!(is_version(&app, "2"));
            assert_eq!(entries(app.parent().unwrap()), 1);
        }

        #[test]
        fn failed_update_keeps_old_app() {
            let tmp = TempDir::new();
            let (src, app) = (tmp.0.join("TinCan.app"), tmp.0.join("installed/TinCan.app"));
            bundle(&app, "1");

            assert!(replace_app(&src, &app).is_err(), "missing source");
            assert!(is_version(&app, "1"));

            bundle(&src, "2");
            fs::write(src.join("Contents/Info.plist"), "truncated").unwrap();
            assert!(replace_app(&src, &app).is_err(), "damaged source");
            assert!(is_version(&app, "1"));
            assert_eq!(entries(app.parent().unwrap()), 1);
        }

        #[test]
        fn read_only_location_is_not_updatable() {
            let tmp = TempDir::new();
            let dir = tmp.0.join("installed");
            let exe = dir.join("TinCan.app/Contents/MacOS/tincan");
            assert_eq!(updatable_app(&exe).unwrap(), dir.join("TinCan.app"));
            assert_eq!(entries(&dir), 0);

            fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
            let err = updatable_app(&exe).unwrap_err().to_string();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
            assert!(err.contains("Move TinCan to Applications"), "{err}");
        }
    }
}

#[cfg(test)]
mod release_selection_tests {
    use super::*;

    fn make_release(tag: &str, assets: &[&str]) -> GithubRelease {
        GithubRelease {
            tag_name: tag.to_string(),
            body: String::new(),
            draft: false,
            prerelease: false,
            assets: assets
                .iter()
                .map(|name| GithubAsset {
                    name: (*name).to_string(),
                    browser_download_url: format!("https://example.test/{tag}/{name}"),
                })
                .collect(),
        }
    }

    #[test]
    fn falls_back_to_newest_release_with_matching_platform_asset() {
        let releases = vec![
            make_release("v0.3.1", &["TinCan-Linux-x86_64.tar.gz", "TinCan-Windows-x86_64.exe"]),
            make_release(
                "v0.3.0",
                &[
                    "TinCan-Linux-x86_64.tar.gz",
                    "TinCan-Windows-x86_64.exe",
                    "TinCan-macOS-AppleSilicon.dmg",
                ],
            ),
        ];

        match select_update(releases, "0.2.2", "TinCan-macOS-AppleSilicon.dmg") {
            UpdateCheck::Available(u) => {
                assert_eq!(u.version, "v0.3.0");
                assert_eq!(u.asset_name, "TinCan-macOS-AppleSilicon.dmg");
            }
            UpdateCheck::UpToDate => panic!("expected v0.3.0 macOS update to be selected"),
        }
    }

    #[test]
    fn reports_up_to_date_when_newer_release_lacks_platform_asset() {
        let releases = vec![
            make_release("v0.3.1", &["TinCan-Linux-x86_64.tar.gz"]),
            make_release("v0.3.0", &["TinCan-macOS-AppleSilicon.dmg"]),
        ];

        assert!(matches!(
            select_update(releases, "0.3.0", "TinCan-macOS-AppleSilicon.dmg"),
            UpdateCheck::UpToDate
        ));
    }
}
