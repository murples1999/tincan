//! Cross-platform OS login autostart (launches TinCan minimized in the system tray).

pub fn sync_autostart(enabled: bool) {
    #[cfg(target_os = "linux")]
    sync_linux(enabled);

    #[cfg(target_os = "windows")]
    sync_windows(enabled);

    #[cfg(target_os = "macos")]
    sync_macos(enabled);
}

#[cfg(target_os = "linux")]
fn sync_linux(enabled: bool) {
    let Some(base) = directories::BaseDirs::new() else {
        return;
    };
    let autostart_dir = base.config_dir().join("autostart");
    let desktop_path = autostart_dir.join("tincan.desktop");

    if !enabled {
        let _ = std::fs::remove_file(&desktop_path);
        return;
    }

    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let _ = std::fs::create_dir_all(&autostart_dir);
    let content = format!(
        "[Desktop Entry]\nType=Application\nName=TinCan\nComment=Private end-to-end encrypted chat over Tailscale\nExec={} --start-hidden\nIcon=tincan\nTerminal=false\nX-GNOME-Autostart-enabled=true\n",
        exe.display()
    );
    let _ = std::fs::write(&desktop_path, content);
}

#[cfg(target_os = "windows")]
fn sync_windows(enabled: bool) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x08000000;

    if !enabled {
        let _ = std::process::Command::new("reg")
            .args([
                "delete",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                "/v",
                "TinCan",
                "/f",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
        return;
    }

    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let cmd = format!("\"{}\" --start-hidden", exe.display());
    let _ = std::process::Command::new("reg")
        .args([
            "add",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
            "/v",
            "TinCan",
            "/t",
            "REG_SZ",
            "/d",
            &cmd,
            "/f",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .status();
}

#[cfg(target_os = "macos")]
fn sync_macos(enabled: bool) {
    let Some(base) = directories::BaseDirs::new() else {
        return;
    };
    let agents_dir = base.home_dir().join("Library").join("LaunchAgents");
    let plist_path = agents_dir.join("dev.tincan.TinCan.plist");

    if !enabled {
        let _ = std::fs::remove_file(&plist_path);
        return;
    }

    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let _ = std::fs::create_dir_all(&agents_dir);
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>dev.tincan.TinCan</string>
    <key>ProgramArguments</key>
    <array>
        <string>{}</string>
        <string>--start-hidden</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>AbandonProcessGroup</key>
    <true/>
</dict>
</plist>
"#,
        exe.display()
    );
    let _ = std::fs::write(&plist_path, plist);
}
