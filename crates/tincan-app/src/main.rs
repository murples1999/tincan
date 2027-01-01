#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autostart;
mod groups;
mod invitations;
mod links;
mod markdown;
mod media;
mod onboarding;
mod tray;
mod updater;

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Local, Utc};
use directories::{ProjectDirs, UserDirs};
use slint::{CloseRequestResponse, ComponentHandle, Model, ModelRc, SharedString, VecModel, Weak};
use tincan_core::models::{
    AppSettings, ChatMessage, ConversationKind, DeliveryStatus, TransferStatus, format_bytes,
    is_inline_media,
};
use tincan_core::tailscale::{
    TailscaleState, detect_network_health, fix_firewall, fix_shields_up, launch_automated_install,
    open_in_browser, recommended_install_command, start_tailscale_login,
};
use tincan_core::{EngineEvent, TinCanEngine};
use tokio::runtime::Runtime;
use tracing_subscriber::EnvFilter;
use tray::{TrayAction, TrayHandle, send_desktop_notification};

slint::include_modules!();

thread_local! {
    static MEDIA_CACHE: std::cell::RefCell<media::MediaCache> =
        std::cell::RefCell::new(media::MediaCache::default());
}

struct AppState {
    active_conv_id: Mutex<String>,
    search_query: Mutex<String>,
    selected_peer_ids: Mutex<Vec<String>>,
    settings: Mutex<AppSettings>,
    window_visible: AtomicBool,
    anim_start: std::time::Instant,
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    // Optional `--profile <name>` or `--demo` flag makes it easy to preview or run side-by-side.
    let demo_mode = std::env::args().any(|a| a == "--demo");
    let profile_override = if demo_mode {
        Some("Demo".to_string())
    } else {
        parse_profile_arg()
    };

    let app_name = profile_override
        .as_ref()
        .map_or_else(|| "TinCan".to_string(), |p| format!("TinCan-{p}"));
    let proj = ProjectDirs::from("dev", "tincan", &app_name).expect("project dirs");
    let data = proj.data_dir();
    let db_path = data.join("tincan.db");
    let incoming = std::env::args()
        .skip(1)
        .find(|a| a.starts_with("tincan://"));
    #[cfg(target_os = "linux")]
    let Some(receiver) = links::Receiver::start(data, incoming.as_deref())? else {
        return Ok(());
    };
    #[cfg(target_os = "macos")]
    let receiver = links::Receiver::start();
    let rt = Arc::new(Runtime::new()?);
    let engine = rt.block_on(async {
        if let Some(ref custom) = profile_override {
            let download_dir = UserDirs::new()
                .and_then(|u| {
                    u.download_dir()
                        .map(|d| d.join(format!("TinCan-{}", custom)))
                })
                .unwrap_or_else(|| proj.data_dir().join("downloads"));
            let eng = TinCanEngine::start_with_paths(&db_path, &download_dir, custom, None).await?;
            if demo_mode {
                let _ = eng.seed_demo_data().await;
            }
            Ok(eng)
        } else {
            TinCanEngine::start_default().await
        }
    })?;
    let engine = Arc::new(engine);

    let initial_settings = engine.load_settings().unwrap_or_default();
    let app_state = Arc::new(AppState {
        active_conv_id: Mutex::new(String::new()),
        search_query: Mutex::new(String::new()),
        selected_peer_ids: Mutex::new(Vec::new()),
        settings: Mutex::new(initial_settings.clone()),
        window_visible: AtomicBool::new(true),
        anim_start: std::time::Instant::now(),
    });

    let ui = MainWindow::new()?;
    let ui_weak = ui.as_weak();

    // Spawn system tray icon (with dynamic unread badge)
    let tray_ui_weak = ui_weak.clone();
    let tray_app_state = app_state.clone();
    let tray_rt = rt.clone();
    let tray = Arc::new(TrayHandle::spawn(move |action| {
        let weak = tray_ui_weak.clone();
        let state = tray_app_state.clone();
        let rt_show = tray_rt.clone();
        match action {
            TrayAction::ShowWindow => {
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        state.window_visible.store(true, Ordering::Relaxed);
                        let _ = ui.show();
                        // If a silent background update installed while hidden, show What's New once on restore.
                        let unseen = state.settings.lock().unwrap().last_seen_version != updater::CURRENT_VERSION;
                        if unseen && ui.get_active_modal().is_empty() {
                            show_whats_new_modal(&ui, &weak, &rt_show);
                        }
                    }
                });
            }
            TrayAction::Quit => {
                let _ = slint::invoke_from_event_loop(move || {
                    let _ = slint::quit_event_loop();
                });
            }
        }
    }));

    // Close-to-tray behavior (enabled by default, configurable in Settings)
    {
        let close_state = app_state.clone();
        let tray = tray.clone();
        ui.window().on_close_requested(move || {
            let close_to_tray = close_state.settings.lock().unwrap().close_to_tray;
            let has_tray = tray.as_ref().as_ref().is_some_and(TrayHandle::is_available);
            if close_to_tray && has_tray {
                close_state.window_visible.store(false, Ordering::Relaxed);
                CloseRequestResponse::HideWindow
            } else {
                let _ = slint::quit_event_loop();
                CloseRequestResponse::HideWindow
            }
        });
    }

    // Populate initial state
    let initial_profile = rt.block_on(engine.profile());
    let initial_ts = rt.block_on(engine.tailscale_state());
    ui.set_username(initial_profile.display_name.clone().into());
    ui.set_peer_id(initial_profile.peer_id.clone().into());
    ui.set_listen_port(initial_profile.listen_port as i32);
    ui.set_local_preview(profile_override.is_some());
    ui.set_download_dir(initial_profile.download_dir.clone().into());
    ui.set_tailscale_install_cmd(recommended_install_command().into());
    apply_settings_to_ui(&ui, &initial_settings);
    if profile_override.is_none() {
        autostart::sync_autostart(initial_settings.launch_at_startup);
    }
    apply_tailscale_to_ui(&ui, &initial_ts, &engine);
    update_tray_unread(&tray, &engine, &app_state);

    if !demo_mode && !data.join("name-chosen").exists() && engine.list_conversations()?.is_empty() {
        ui.set_setup_name(ui.get_username());
        ui.set_active_modal("welcome".into());
    } else if !initial_ts.is_connected() && profile_override.is_none() {
        ui.set_active_modal("tailscale".into());
    }

    // If in demo mode, auto-select the first conversation so the chat view is immediately populated.
    if demo_mode {
        if let Ok(convs) = engine.list_conversations() {
            if let Some(first) = convs.first() {
                *app_state.active_conv_id.lock().unwrap() = first.id.clone();
                ui.set_active_conversation_id(first.id.clone().into());
            }
        }
    }

    refresh_conversations_ui(&ui, &engine, &app_state);
    refresh_peers_ui(&ui, &engine, &app_state);
    refresh_active_messages_ui(&ui, &engine, &app_state);

    // Subscribe to background engine events and push updates to Slint UI thread.
    {
        let mut rx = engine.subscribe();
        let ui_weak = ui_weak.clone();
        let engine = engine.clone();
        let app_state = app_state.clone();
        let tray = tray.clone();
        let rt_bg = rt.clone();
        rt.spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(EngineEvent::TailscaleUpdated(ts)) => {
                        let e = engine.clone();
                        let state = app_state.clone();
                        let weak = ui_weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak.upgrade() {
                                apply_tailscale_to_ui(&ui, &ts, &e);
                                refresh_peers_ui(&ui, &e, &state);
                            }
                        });
                    }
                    Ok(EngineEvent::PeersUpdated) => {
                        let weak = ui_weak.clone();
                        let engine = engine.clone();
                        let app_state = app_state.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak.upgrade() {
                                refresh_peers_ui(&ui, &engine, &app_state);
                                refresh_conversations_ui(&ui, &engine, &app_state);
                            }
                        });
                    }
                    Ok(EngineEvent::ConversationsUpdated) => {
                        let weak = ui_weak.clone();
                        let engine = engine.clone();
                        let app_state = app_state.clone();
                        let tray = tray.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak.upgrade() {
                                refresh_conversations_ui(&ui, &engine, &app_state);
                                refresh_active_messages_ui(&ui, &engine, &app_state);
                                if ui.get_group_add() {
                                    refresh_peers_ui(&ui, &engine, &app_state);
                                }
                                update_tray_unread(&tray, &engine, &app_state);
                            }
                        });
                    }
                    Ok(EngineEvent::MessageReceived {
                        conversation_id,
                        sender_name,
                        preview,
                        incoming,
                    }) => {
                        let weak = ui_weak.clone();
                        let engine = engine.clone();
                        let app_state = app_state.clone();
                        let tray = tray.clone();

                        // Fire desktop notification for incoming messages when enabled
                        if incoming {
                            let settings = app_state.settings.lock().unwrap().clone();
                            let active = app_state.active_conv_id.lock().unwrap().clone();
                            let visible = app_state.window_visible.load(Ordering::Relaxed);
                            if settings.desktop_notifications
                                && (!visible || active != conversation_id)
                            {
                                let title =
                                    sender_name.unwrap_or_else(|| "New TinCan Message".to_string());
                                let body = if settings.notification_previews {
                                    preview.unwrap_or_else(|| "New encrypted message".to_string())
                                } else {
                                    "New encrypted message".to_string()
                                };
                                send_desktop_notification(&title, &body);
                            }
                        }

                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak.upgrade() {
                                let active = app_state.active_conv_id.lock().unwrap().clone();
                                let visible = app_state.window_visible.load(Ordering::Relaxed);
                                if visible && active == conversation_id {
                                    let _ = engine.mark_conversation_read(&conversation_id);
                                }
                                refresh_conversations_ui(&ui, &engine, &app_state);
                                if active == conversation_id {
                                    refresh_active_messages_ui(&ui, &engine, &app_state);
                                }
                                update_tray_unread(&tray, &engine, &app_state);
                            }
                        });
                    }
                    Ok(EngineEvent::FileOffered {
                        transfer_id,
                        file_name,
                        file_size,
                        ..
                    }) => {
                        if is_inline_media(&file_name, file_size) {
                            let eng = engine.clone();
                            rt_bg.spawn(async move {
                                let _ = eng.download_file(&transfer_id).await;
                            });
                        }
                    }
                    Ok(EngineEvent::TransferUpdated { .. }) => {
                        let weak = ui_weak.clone();
                        let engine = engine.clone();
                        let app_state = app_state.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak.upgrade() {
                                refresh_active_messages_ui(&ui, &engine, &app_state);
                            }
                        });
                    }
                    Ok(EngineEvent::Notice(msg)) => {
                        show_toast(&ui_weak, &rt_bg, msg);
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    // ==================== UI CALLBACKS ====================

    // Select conversation
    {
        let ui_weak = ui_weak.clone();
        let engine = engine.clone();
        let app_state = app_state.clone();
        let tray = tray.clone();
        ui.on_select_conversation(move |conv_id| {
            let cid = conv_id.to_string();
            *app_state.active_conv_id.lock().unwrap() = cid.clone();
            let _ = engine.mark_conversation_read(&cid);
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_active_conversation_id(conv_id);
                refresh_conversations_ui(&ui, &engine, &app_state);
                refresh_active_messages_ui(&ui, &engine, &app_state);
                update_tray_unread(&tray, &engine, &app_state);
            }
        });
    }

    // Search conversations
    {
        let ui_weak = ui_weak.clone();
        let engine = engine.clone();
        let app_state = app_state.clone();
        ui.on_search_changed(move |query| {
            *app_state.search_query.lock().unwrap() = query.to_string();
            if let Some(ui) = ui_weak.upgrade() {
                refresh_conversations_ui(&ui, &engine, &app_state);
            }
        });
    }

    // Send text message
    {
        let ui_weak = ui_weak.clone();
        let engine = engine.clone();
        let app_state = app_state.clone();
        let rt = rt.clone();
        ui.on_send_message(move |text| {
            let conv_id = app_state.active_conv_id.lock().unwrap().clone();
            if conv_id.is_empty() {
                return;
            }
            let body = text.to_string();
            let engine = engine.clone();
            let weak = ui_weak.clone();
            let rt_toast = rt.clone();
            rt.spawn(async move {
                if let Err(err) = engine.send_text(&conv_id, &body).await {
                    show_toast(&weak, &rt_toast, format!("Send failed: {}", err));
                }
            });
        });
    }

    // Attach & offer unlimited-size file (streams on demand per recipient)
    {
        let ui_weak = ui_weak.clone();
        let engine = engine.clone();
        let app_state = app_state.clone();
        let rt = rt.clone();
        ui.on_pick_and_send_file(move || {
            let conv_id = app_state.active_conv_id.lock().unwrap().clone();
            if conv_id.is_empty() {
                return;
            }
            let engine = engine.clone();
            let weak = ui_weak.clone();
            let rt_toast = rt.clone();
            rt.spawn(async move {
                if let Some(handle) = rfd::AsyncFileDialog::new()
                    .set_title("Share File over TinCan (Unlimited Size)")
                    .pick_file()
                    .await
                {
                    let path = handle.path().to_path_buf();
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| "file".into());
                    show_toast(&weak, &rt_toast, format!("Preparing {}…", name));
                    match engine.offer_file(&conv_id, path).await {
                        Ok(_) => show_toast(
                            &weak,
                            &rt_toast,
                            format!("Shared {} (recipients choose to download)", name),
                        ),
                        Err(err) => {
                            show_toast(&weak, &rt_toast, format!("File share error: {}", err))
                        }
                    }
                }
            });
        });
    }

    // Download file on demand
    {
        let ui_weak = ui_weak.clone();
        let engine = engine.clone();
        let rt = rt.clone();
        ui.on_download_file(move |transfer_id| {
            let tid = transfer_id.to_string();
            let engine = engine.clone();
            let weak = ui_weak.clone();
            let rt_toast = rt.clone();
            rt.spawn(async move {
                if let Err(err) = engine.download_file(&tid).await {
                    show_toast(&weak, &rt_toast, format!("Download error: {}", err));
                }
            });
        });
    }

    // Decline file individually
    {
        let ui_weak = ui_weak.clone();
        let engine = engine.clone();
        let rt = rt.clone();
        ui.on_decline_file(move |transfer_id| {
            let _ = engine.decline_file(&transfer_id);
            show_toast(&ui_weak, &rt, "File declined".into());
        });
    }

    // Cancel active download
    {
        let engine = engine.clone();
        let rt = rt.clone();
        ui.on_cancel_download(move |transfer_id| {
            let tid = transfer_id.to_string();
            let engine = engine.clone();
            rt.spawn(async move {
                engine.cancel_download(&tid).await;
            });
        });
    }

    // Open downloaded file folder
    {
        let ui_weak = ui_weak.clone();
        let rt = rt.clone();
        ui.on_open_file_folder(move |path_str| {
            let p = PathBuf::from(path_str.to_string());
            let dir = p.parent().unwrap_or(&p).to_path_buf();
            if let Err(err) = open_folder_in_os(&dir) {
                show_toast(&ui_weak, &rt, format!("Could not open folder: {}", err));
            }
        });
    }

    // Open inline image/GIF directly in the OS viewer
    {
        let ui_weak = ui_weak.clone();
        let rt = rt.clone();
        ui.on_open_media_file(move |path_str| {
            let p = PathBuf::from(path_str.to_string());
            if let Err(err) = open_folder_in_os(&p) {
                show_toast(&ui_weak, &rt, format!("Could not open image: {}", err));
            }
        });
    }

    // Paste image from clipboard (Ctrl+V / Cmd+V in composer)
    {
        let ui_weak = ui_weak.clone();
        let engine = engine.clone();
        let app_state = app_state.clone();
        let rt = rt.clone();
        let media_dir = data.join("media");
        ui.on_paste_image(move || {
            let conv_id = app_state.active_conv_id.lock().unwrap().clone();
            if conv_id.is_empty() {
                return;
            }
            let engine = engine.clone();
            let weak = ui_weak.clone();
            let rt_toast = rt.clone();
            let dir = media_dir.clone();
            rt.spawn(async move {
                let maybe_path = tokio::task::spawn_blocking(move || media::save_clipboard_image(&dir))
                    .await
                    .ok()
                    .flatten();
                if let Some(path) = maybe_path {
                    match engine.offer_file(&conv_id, path).await {
                        Ok(_) => show_toast(&weak, &rt_toast, "Sent clipboard image".into()),
                        Err(err) => show_toast(&weak, &rt_toast, format!("Image send failed: {}", err)),
                    }
                }
            });
        });
    }

    // Copy to clipboard: on Wayland use wl-copy (native Wayland selection that persists),
    // falling back to arboard (kept alive for X11 ownership).
    {
        let clipboard = std::cell::RefCell::new(None);
        let weak = ui_weak.clone();
        let rt = rt.clone();
        ui.on_copy_text(move |text| {
            let value = text.to_string();
            #[allow(unused_mut)]
            let mut copied = false;

            #[cfg(target_os = "linux")]
            if std::env::var_os("WAYLAND_DISPLAY").is_some() {
                use std::io::Write;
                use std::process::{Command, Stdio};
                if let Ok(mut child) = Command::new("wl-copy")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    if let Some(mut stdin) = child.stdin.take() {
                        let _ = stdin.write_all(value.as_bytes());
                    }
                    if let Ok(status) = child.wait() {
                        copied = status.success();
                    }
                }
            }

            if copied {
                show_toast(&weak, &rt, "Copied to clipboard".into());
                return;
            }

            let mut slot = clipboard.borrow_mut();
            let result = (|| {
                if slot.is_none() {
                    *slot = Some(arboard::Clipboard::new()?);
                }
                slot.as_mut().unwrap().set_text(value)
            })();
            match result {
                Ok(_) => show_toast(&weak, &rt, "Copied to clipboard".into()),
                Err(err) => show_toast(&weak, &rt, format!("Clipboard error: {err}")),
            }
        });
    }

    {
        let weak = ui_weak.clone();
        ui.on_copy_invite_message(move || {
            let Some(ui) = weak.upgrade() else { return };
            match invitations::link(&ui.get_my_invite_code(), &ui.get_network_link()) {
                Ok(link) => {
                    ui.set_flow_error("".into());
                    ui.invoke_copy_text(link.into());
                }
                Err(err) => ui.set_flow_error(err.to_string().into()),
            }
        });
    }

    // Open Tailscale Users invite page in browser
    {
        let ui_weak = ui_weak.clone();
        let rt = rt.clone();
        ui.on_open_tailscale_admin(move || {
            let _guard = rt.enter();
            match open_in_browser("https://login.tailscale.com/admin/users") {
                Ok(_) => show_toast(&ui_weak, &rt, "Opened Tailscale Users page".into()),
                Err(err) => show_toast(&ui_weak, &rt, format!("Browser error: {}", err)),
            }
        });
    }

    // Open Tailscale Access Controls (grants) page in browser
    {
        let ui_weak = ui_weak.clone();
        let rt = rt.clone();
        ui.on_open_tailscale_acls(move || {
            let _guard = rt.enter();
            match open_in_browser("https://login.tailscale.com/admin/acls/file") {
                Ok(_) => show_toast(&ui_weak, &rt, "Opened Tailscale Access Controls".into()),
                Err(err) => show_toast(&ui_weak, &rt, format!("Browser error: {}", err)),
            }
        });
    }

    // One-click fix for Tailscale Shields Up (blocks incoming messages)
    {
        let ui_weak = ui_weak.clone();
        let rt = rt.clone();
        ui.on_fix_shields_up(move || {
            let weak = ui_weak.clone();
            let rt_bg = rt.clone();
            rt.spawn(async move {
                match fix_shields_up().await {
                    Ok(msg) => {
                        let health = detect_network_health().await;
                        let weak2 = weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak2.upgrade() {
                                ui.set_network_shields_up(health.shields_up);
                                ui.set_network_firewall_check(health.firewall_needs_check);
                            }
                        });
                        show_toast(&weak, &rt_bg, msg);
                    }
                    Err(err) => show_toast(&weak, &rt_bg, format!("{}", err)),
                }
            });
        });
    }

    // One-click firewall allow on tailscale0 (Linux ufw / Windows Firewall / macOS)
    {
        let ui_weak = ui_weak.clone();
        let engine = engine.clone();
        let rt = rt.clone();
        ui.on_fix_firewall(move || {
            let weak = ui_weak.clone();
            let engine = engine.clone();
            let rt_bg = rt.clone();
            rt.spawn(async move {
                let port = engine.profile().await.listen_port;
                match fix_firewall(port).await {
                    Ok(msg) => show_toast(&weak, &rt_bg, msg),
                    Err(err) => show_toast(&weak, &rt_bg, format!("{}", err)),
                }
            });
        });
    }

    // Manual "Check for updates" button (also triggers automatic install when found)
    {
        let ui_weak = ui_weak.clone();
        let rt = rt.clone();
        ui.set_app_version(updater::CURRENT_VERSION.into());
        ui.on_check_for_updates(move || {
            let weak = ui_weak.clone();
            let rt_bg = rt.clone();
            if let Some(ui) = weak.upgrade() {
                ui.set_update_checking(true);
                ui.set_update_status("Checking GitHub Releases…".into());
            }
            rt.spawn(async move {
                match updater::check_for_update().await {
                    Ok(updater::UpdateCheck::UpToDate) => {
                        let weak2 = weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak2.upgrade() {
                                ui.set_update_checking(false);
                                ui.set_update_status(
                                    format!("Up to date (v{})", updater::CURRENT_VERSION).into(),
                                );
                            }
                        });
                        show_toast(
                            &weak,
                            &rt_bg,
                            format!("TinCan v{} is up to date", updater::CURRENT_VERSION),
                        );
                    }
                    Ok(updater::UpdateCheck::Available(info)) => {
                        let ver = info.version.clone();
                        let weak2 = weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak2.upgrade() {
                                ui.set_update_status(
                                    format!("Downloading {}… restarting automatically", ver).into(),
                                );
                            }
                        });
                        show_toast(&weak, &rt_bg, format!("Updating TinCan to {}…", info.version));
                        if let Err(err) = updater::download_and_install(&info, false).await {
                            let msg = format!("Update failed: {}", err);
                            let weak3 = weak.clone();
                            let msg2 = msg.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak3.upgrade() {
                                    ui.set_update_checking(false);
                                    ui.set_update_status(msg2.into());
                                }
                            });
                            show_toast(&weak, &rt_bg, msg);
                        }
                    }
                    Err(err) => {
                        let msg = format!("Update check failed: {}", err);
                        let weak2 = weak.clone();
                        let msg2 = msg.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak2.upgrade() {
                                ui.set_update_checking(false);
                                ui.set_update_status(msg2.into());
                            }
                        });
                        show_toast(&weak, &rt_bg, msg);
                    }
                }
            });
        });
    }

    // Open & dismiss "What's New" release notes modal
    {
        let ui_weak = ui_weak.clone();
        let rt = rt.clone();
        ui.on_open_whats_new(move || {
            if let Some(ui) = ui_weak.upgrade() {
                show_whats_new_modal(&ui, &ui_weak, &rt);
            }
        });
    }
    {
        let engine = engine.clone();
        let app_state = app_state.clone();
        ui.on_dismiss_whats_new(move || {
            let updated = {
                let mut guard = app_state.settings.lock().unwrap();
                guard.last_seen_version = updater::CURRENT_VERSION.to_string();
                guard.clone()
            };
            let _ = engine.save_settings(&updated);
        });
    }

    // Background network health check + automatic GitHub release updater (polls on startup & every 30 min)
    {
        let weak = ui_weak.clone();
        let rt_bg = rt.clone();
        let bg_state = app_state.clone();
        rt.spawn(async move {
            // Check ShieldsUp / firewall status right away
            let health = detect_network_health().await;
            let weak_h = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak_h.upgrade() {
                    ui.set_network_shields_up(health.shields_up);
                    ui.set_network_firewall_check(health.firewall_needs_check);
                }
            });
            if health.shields_up {
                show_toast(
                    &weak,
                    &rt_bg,
                    "Tailscale Shields Up is blocking incoming messages — open Tailscale status to fix".into(),
                );
            }

            // Wait briefly after launch, then poll GitHub Releases every 30 minutes
            tokio::time::sleep(std::time::Duration::from_secs(8)).await;
            let mut failure_shown = false;
            loop {
                if let Ok(updater::UpdateCheck::Available(info)) = updater::check_for_update().await {
                    let was_hidden = !bg_state.window_visible.load(Ordering::Relaxed);
                    let ver = info.version.clone();
                    let weak_u = weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_u.upgrade() {
                            ui.set_update_status(
                                format!("Installing {}… restarting automatically", ver).into(),
                            );
                        }
                    });
                    if !was_hidden {
                        show_toast(&weak, &rt_bg, format!("Updating TinCan to {}…", info.version));
                    }
                    if let Err(err) = updater::download_and_install(&info, was_hidden).await {
                        tracing::warn!("Auto-update to {} failed: {}", info.version, err);
                        let msg = format!("Couldn't update to {}: {}", info.version, err);
                        let weak_e = weak.clone();
                        let status = msg.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak_e.upgrade() {
                                ui.set_update_status(status.into());
                            }
                        });
                        // Retries repeat every 30 minutes; only interrupt the user once.
                        if !was_hidden && !std::mem::replace(&mut failure_shown, true) {
                            show_toast(&weak, &rt_bg, msg);
                        }
                    }
                }
                tokio::time::sleep(std::time::Duration::from_secs(30 * 60)).await;
            }
        });
    }

    // One-click connect to a device already on your Tailscale tailnet
    {
        let ui_weak = ui_weak.clone();
        let engine = engine.clone();
        let app_state = app_state.clone();
        let rt = rt.clone();
        ui.on_connect_tailnet_device(move |ip| {
            let ip_str = ip.to_string();
            let engine = engine.clone();
            let app_state = app_state.clone();
            let weak = ui_weak.clone();
            let rt_toast = rt.clone();
            show_toast(&weak, &rt_toast, format!("Connecting to {}…", ip_str));
            rt.spawn(async move {
                match groups::connect(&engine, &ip_str).await {
                    Ok(conv) => {
                        *app_state.active_conv_id.lock().unwrap() = conv.id.clone();
                        let cid = conv.id.clone();
                        let title = conv.title.clone();
                        let weak2 = weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak2.upgrade() {
                                ui.set_active_conversation_id(cid.into());
                                refresh_conversations_ui(&ui, &engine, &app_state);
                                refresh_peers_ui(&ui, &engine, &app_state);
                                refresh_active_messages_ui(&ui, &engine, &app_state);
                            }
                        });
                        show_toast(&weak, &rt_toast, format!("Connected to {}!", title));
                    }
                    Err(err) => show_toast(&weak, &rt_toast, format!("{}", err)),
                }
            });
        });
    }

    // Generate direct invite code
    {
        let ui_weak = ui_weak.clone();
        let engine = engine.clone();
        let rt = rt.clone();
        ui.on_request_direct_invite(move || {
            let engine = engine.clone();
            let weak = ui_weak.clone();
            let rt_toast = rt.clone();
            rt.spawn(async move {
                match engine.generate_direct_invite().await {
                    Ok(code) => {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak.upgrade().filter(|ui| !ui.get_group_code()) {
                                ui.set_my_invite_code(code.into());
                            }
                        });
                    }
                    Err(err) => show_toast(&weak, &rt_toast, format!("Invite error: {}", err)),
                }
            });
        });
    }

    // Generate group invite code
    {
        let ui_weak = ui_weak.clone();
        let engine = engine.clone();
        let app_state = app_state.clone();
        let rt = rt.clone();
        ui.on_request_group_invite(move || {
            let conv_id = app_state.active_conv_id.lock().unwrap().clone();
            let engine = engine.clone();
            let weak = ui_weak.clone();
            let rt_toast = rt.clone();
            rt.spawn(async move {
                match engine.generate_group_invite(&conv_id).await {
                    Ok(code) => {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak.upgrade().filter(|ui| {
                                ui.get_group_code()
                                    && ui.get_active_conversation_id().as_str() == conv_id
                            }) {
                                ui.set_my_invite_code(code.into());
                            }
                        });
                    }
                    Err(err) => {
                        show_toast(&weak, &rt_toast, format!("Group invite error: {}", err))
                    }
                }
            });
        });
    }

    onboarding::wire(&ui, &engine, &app_state, &rt, data);
    groups::wire(&ui, &engine, &app_state, &rt, &db_path);

    // Save username
    {
        let ui_weak = ui_weak.clone();
        let engine = engine.clone();
        let rt = rt.clone();
        ui.on_save_username(move |name| {
            let trimmed = name.trim().to_string();
            let engine = engine.clone();
            let weak = ui_weak.clone();
            let rt_toast = rt.clone();
            rt.spawn(async move {
                match engine.set_display_name(&trimmed).await {
                    Ok(_) => {
                        let weak2 = weak.clone();
                        let t2 = trimmed.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak2.upgrade() {
                                ui.set_username(t2.into());
                            }
                        });
                    }
                    Err(err) => show_toast(&weak, &rt_toast, format!("{}", err)),
                }
            });
        });
    }

    // Save persisted app settings (tray, notifications, theme)
    {
        let ui_weak = ui_weak.clone();
        let engine = engine.clone();
        let app_state = app_state.clone();
        let tray = tray.clone();
        let rt = rt.clone();
        let profile_is_default = profile_override.is_none();
        ui.on_save_settings(
            move |close_to_tray,
                  tray_unread_badge,
                  desktop_notifications,
                  notification_previews,
                  dark_mode,
                  launch_at_startup| {
                let (current_zoom, last_seen) = {
                    let g = app_state.settings.lock().unwrap();
                    (g.zoom_percent, g.last_seen_version.clone())
                };
                let updated = AppSettings {
                    close_to_tray,
                    tray_unread_badge,
                    desktop_notifications,
                    notification_previews,
                    dark_mode,
                    zoom_percent: current_zoom,
                    last_seen_version: last_seen,
                    launch_at_startup,
                };
                *app_state.settings.lock().unwrap() = updated.clone();
                if profile_is_default {
                    autostart::sync_autostart(launch_at_startup);
                }
                if let Err(err) = engine.save_settings(&updated) {
                    show_toast(&ui_weak, &rt, format!("Failed to save settings: {}", err));
                } else {
                    update_tray_unread(&tray, &engine, &app_state);
                    show_toast(&ui_weak, &rt, "Settings saved".into());
                }
            },
        );
    }

    // Zoom in/out/reset (Ctrl + = / - / 0) and persist immediately
    {
        let ui_weak = ui_weak.clone();
        let engine = engine.clone();
        let app_state = app_state.clone();
        let rt = rt.clone();
        ui.on_adjust_zoom(move |delta| {
            let updated = {
                let mut guard = app_state.settings.lock().unwrap();
                let next = if delta == 0 {
                    100
                } else {
                    ((guard.zoom_percent as i32) + delta).clamp(70, 160) as u32
                };
                guard.zoom_percent = next;
                guard.clone()
            };
            let _ = engine.save_settings(&updated);
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_setting_zoom_percent(updated.zoom_percent as i32);
                ui.global::<Theme>()
                    .set_zoom(updated.zoom_percent as f32 / 100.0);
            }
            show_toast(&ui_weak, &rt, format!("Zoom: {}%", updated.zoom_percent));
        });
    }

    // Choose download folder
    {
        let ui_weak = ui_weak.clone();
        let engine = engine.clone();
        let rt = rt.clone();
        ui.on_choose_download_dir(move || {
            let engine = engine.clone();
            let weak = ui_weak.clone();
            let rt_toast = rt.clone();
            rt.spawn(async move {
                if let Some(folder) = rfd::AsyncFileDialog::new()
                    .set_title("Select TinCan Downloads Folder")
                    .pick_folder()
                    .await
                {
                    let dir_str = folder.path().to_string_lossy().to_string();
                    if engine.set_download_dir(&dir_str).await.is_ok() {
                        let weak2 = weak.clone();
                        let d2 = dir_str.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak2.upgrade() {
                                ui.set_download_dir(d2.into());
                            }
                        });
                        show_toast(&weak, &rt_toast, "Downloads folder updated".into());
                    }
                }
            });
        });
    }

    // The engine publishes TailscaleUpdated even if the status is unchanged.
    {
        let engine = engine.clone();
        let rt = rt.clone();
        ui.on_refresh_tailscale(move || {
            let engine = engine.clone();
            rt.spawn(async move {
                engine.refresh_tailscale().await;
            });
        });
    }

    // Start Tailscale login
    {
        let ui_weak = ui_weak.clone();
        let engine = engine.clone();
        let rt = rt.clone();
        ui.on_start_tailscale_login(move || {
            let weak = ui_weak.clone();
            let engine = engine.clone();
            let rt_toast = rt.clone();
            rt.spawn(async move {
                match start_tailscale_login().await {
                    Ok(msg) => {
                        let feedback = if msg.contains("https://") {
                            "Finish signing in to Tailscale in your browser.".to_string()
                        } else {
                            msg
                        };
                        show_toast(&weak, &rt_toast, feedback);
                        engine.refresh_tailscale().await;
                    }
                    Err(err) => show_toast(&weak, &rt_toast, format!("{}", err)),
                }
            });
        });
    }

    // Automated / guided Tailscale install
    {
        let ui_weak = ui_weak.clone();
        let rt = rt.clone();
        ui.on_install_tailscale(move || {
            let weak = ui_weak.clone();
            let rt_toast = rt.clone();
            rt.spawn(async move {
                match launch_automated_install().await {
                    Ok(msg) => show_toast(&weak, &rt_toast, msg),
                    Err(err) => show_toast(&weak, &rt_toast, format!("Install error: {}", err)),
                }
            });
        });
    }

    if let Some(input) = incoming {
        onboarding::open_link(&ui, &input);
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let _links_timer = {
        let timer = slint::Timer::default();
        let links_weak = ui_weak.clone();
        let links_state = app_state.clone();
        timer.start(
            slint::TimerMode::Repeated,
            std::time::Duration::from_millis(300),
            move || {
                if let Some(ui) = links_weak.upgrade() {
                    if ui.get_flow_busy() {
                        return;
                    }
                    if let Some(input) = receiver.receive() {
                        let _ = ui.show();
                        #[cfg(target_os = "macos")]
                        if ui.window().is_minimized() {
                            ui.window().set_minimized(false);
                        }
                        links_state.window_visible.store(true, Ordering::Relaxed);
                        if !input.is_empty()
                            && input.as_str() != ui.get_join_invite_input().as_str()
                        {
                            onboarding::open_link(&ui, &input);
                        }
                    }
                }
            },
        );
        timer
    };

    // Lightweight GIF animation timer (only updates rows marked media_animated == true)
    let _gif_timer = {
        let timer = slint::Timer::default();
        let gif_weak = ui_weak.clone();
        let gif_state = app_state.clone();
        timer.start(
            slint::TimerMode::Repeated,
            std::time::Duration::from_millis(60),
            move || {
                let Some(ui) = gif_weak.upgrade() else { return };
                if !gif_state.window_visible.load(Ordering::Relaxed) {
                    return;
                }
                let model = ui.get_messages();
                let count = model.row_count();
                let mut any_anim = false;
                for i in 0..count {
                    if let Some(row) = model.row_data(i) {
                        if row.media_animated {
                            any_anim = true;
                            break;
                        }
                    }
                }
                if !any_anim {
                    return;
                }
                let elapsed = gif_state.anim_start.elapsed().as_millis() as u64;
                MEDIA_CACHE.with(|cell| {
                    let mut cache = cell.borrow_mut();
                    for i in 0..count {
                        if let Some(mut row) = model.row_data(i) {
                            if row.media_animated && !row.file_local_path.is_empty() {
                                if let Some((img, _, _, _)) =
                                    cache.get_or_load(row.file_local_path.as_str()).frame_at(elapsed)
                                {
                                    row.media_image = img;
                                    model.set_row_data(i, row);
                                }
                            }
                        }
                    }
                });
            },
        );
        timer
    };

    // Run Slint event loop (stays alive when hidden to tray until explicitly quit!)
    let start_hidden = std::env::args().any(|a| a == "--start-hidden");
    // On macOS the icon is only created once the event loop runs, so check it from there.
    #[cfg(target_os = "macos")]
    let has_tray = tray.is_some();
    #[cfg(not(target_os = "macos"))]
    let has_tray = tray.as_ref().as_ref().is_some_and(TrayHandle::is_available);
    if start_hidden && has_tray {
        app_state.window_visible.store(false, Ordering::Relaxed);
        // Runs after the icon's own creation, which was queued first.
        #[cfg(target_os = "macos")]
        {
            let weak = ui_weak.clone();
            let state = app_state.clone();
            let tray = tray.clone();
            slint::invoke_from_event_loop(move || {
                let has_icon = tray.as_ref().as_ref().is_some_and(TrayHandle::is_available);
                if !has_icon && let Some(ui) = weak.upgrade() {
                    state.window_visible.store(true, Ordering::Relaxed);
                    let _ = ui.show();
                }
            })?;
        }
    } else {
        // Show "What's New" once per version when launching visibly (skip if first-time welcome modal is active).
        let unseen = initial_settings.last_seen_version != updater::CURRENT_VERSION;
        if unseen && ui.get_active_modal().is_empty() && !demo_mode {
            show_whats_new_modal(&ui, &ui_weak, &rt);
        }
        ui.show()?;
    }
    slint::run_event_loop_until_quit()?;
    Ok(())
}

fn show_whats_new_modal(ui: &MainWindow, ui_weak: &Weak<MainWindow>, rt: &Arc<Runtime>) {
    let fallback_blocks: Vec<MdBlockItem> =
        markdown::parse_markdown_blocks(updater::fallback_release_notes())
            .into_iter()
            .map(|b| MdBlockItem {
                kind: b.kind.into(),
                text: b.text.into(),
                bold: b.bold,
                italic: b.italic,
            })
            .collect();
    ui.set_whats_new_blocks(ModelRc::from(Rc::new(VecModel::from(fallback_blocks))));
    ui.set_active_modal("whats_new".into());

    let weak = ui_weak.clone();
    rt.spawn(async move {
        let notes = updater::fetch_current_release_notes().await;
        let blocks: Vec<(String, String, bool, bool)> = markdown::parse_markdown_blocks(&notes)
            .into_iter()
            .map(|b| (b.kind, b.text, b.bold, b.italic))
            .collect();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                let items: Vec<MdBlockItem> = blocks
                    .into_iter()
                    .map(|(kind, text, bold, italic)| MdBlockItem {
                        kind: kind.into(),
                        text: text.into(),
                        bold,
                        italic,
                    })
                    .collect();
                ui.set_whats_new_blocks(ModelRc::from(Rc::new(VecModel::from(items))));
            }
        });
    });
}

fn parse_profile_arg() -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--profile" {
            return args.next();
        }
    }
    None
}

fn apply_settings_to_ui(ui: &MainWindow, s: &AppSettings) {
    ui.set_setting_close_to_tray(s.close_to_tray);
    ui.set_setting_tray_unread_badge(s.tray_unread_badge);
    ui.set_setting_desktop_notifications(s.desktop_notifications);
    ui.set_setting_notification_previews(s.notification_previews);
    ui.set_setting_launch_at_startup(s.launch_at_startup);
    ui.set_setting_zoom_percent(s.zoom_percent as i32);
    ui.global::<Theme>().set_dark(s.dark_mode);
    ui.global::<Theme>().set_zoom(s.zoom_percent as f32 / 100.0);
    ui.global::<Theme>()
        .set_mono_font(detect_system_mono_font().into());
}

fn detect_system_mono_font() -> String {
    #[cfg(target_os = "macos")]
    {
        "Menlo".to_string()
    }
    #[cfg(target_os = "windows")]
    {
        "Consolas".to_string()
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Ok(out) = std::process::Command::new("fc-match")
            .args(["-f", "%{family}", "monospace"])
            .output()
        {
            if out.status.success() {
                let raw = String::from_utf8_lossy(&out.stdout);
                if let Some(first) = raw.split(',').next() {
                    let trimmed = first.trim();
                    if !trimmed.is_empty() {
                        return trimmed.to_string();
                    }
                }
            }
        }
        "DejaVu Sans Mono".to_string()
    }
}

fn update_tray_unread(tray: &Option<TrayHandle>, engine: &TinCanEngine, state: &AppState) {
    if let Some(t) = tray {
        let count = engine.total_unread_count();
        let show_badge = state.settings.lock().unwrap().tray_unread_badge;
        t.set_unread(count, show_badge);
    }
}

fn apply_tailscale_to_ui(ui: &MainWindow, ts: &TailscaleState, engine: &TinCanEngine) {
    let old_ip = ui.get_tailscale_ip();
    ui.set_tailscale_summary(ts.summary().into());
    if !ts.is_connected() {
        ui.set_tailnet_devices(ModelRc::default());
    }
    match ts {
        TailscaleState::Connected {
            self_ip,
            dns_name,
            hostname,
            tailnet_name,
            peers,
            ..
        } => {
            ui.set_tailscale_status_kind("connected".into());
            ui.set_tailscale_ip(self_ip.clone().into());
            let online_count = peers.iter().filter(|p| p.online).count();
            let details = format!(
                "Device: {} · Tailnet: {} · MagicDNS: {} · {} tailnet peer(s) online",
                hostname,
                tailnet_name.as_deref().unwrap_or("Active"),
                dns_name.as_deref().unwrap_or("N/A"),
                online_count
            );
            let known = engine.list_peers().unwrap_or_default();
            let devices: Vec<TailnetDeviceItem> = peers
                .iter()
                .map(|p| {
                    let contact_name = known
                        .iter()
                        .find(|contact| {
                            contact.tailscale_ip == p.tailscale_ip
                                && contact.peer_id != ui.get_peer_id().as_str()
                        })
                        .map(|c| c.display_name.clone());
                    let owner = contact_name
                        .filter(|n| !n.is_empty())
                        .unwrap_or_else(|| p.owner_name.clone());
                    TailnetDeviceItem {
                        host_name: p.host_name.clone().into(),
                        owner_name: owner.into(),
                        tailscale_ip: p.tailscale_ip.clone().into(),
                        os: p.os.clone().into(),
                        online: p.online,
                    }
                })
                .collect();
            ui.set_tailnet_devices(ModelRc::from(Rc::new(VecModel::from(devices))));
            ui.set_tailscale_details(details.into());
        }
        TailscaleState::NeedsLogin { auth_url, .. } => {
            ui.set_tailscale_status_kind("needs_login".into());
            ui.set_tailscale_ip("".into());

            let details = if auth_url.is_some() {
                "Tailscale is installed and ready — click Sign In to authenticate in your browser."
            } else {
                "Tailscale is installed but signed out. Click Sign In to connect to your tailnet."
            };
            ui.set_tailscale_details(details.into());
        }
        TailscaleState::DaemonStopped { details, .. } => {
            ui.set_tailscale_status_kind("stopped".into());
            ui.set_tailscale_ip("".into());
            ui.set_tailscale_details(
                format!(
                    "Tailscale is installed, but TinCan couldn't read its status ({}).",
                    details
                )
                .into(),
            );
        }
        TailscaleState::NotInstalled => {
            ui.set_tailscale_status_kind("not_installed".into());
            ui.set_tailscale_ip("".into());
            ui.set_tailscale_details(
                "Tailscale wasn't detected on this device. Click Install Tailscale below for a quick automated setup."
                    .into(),
            );
        }
    }
    if ui.get_active_modal() == "waiting" {
        ui.invoke_check_join();
    }
    if old_ip != ui.get_tailscale_ip()
        && ui.get_active_modal() == "invite"
        && ui.get_invite_tab() == 1
    {
        ui.set_my_invite_code("".into());
        ui.set_network_link("".into());
        if ts.is_connected() {
            if ui.get_group_code() {
                ui.invoke_request_group_invite();
            } else {
                ui.invoke_request_direct_invite();
            }
        }
    }
}

fn refresh_conversations_ui(ui: &MainWindow, engine: &TinCanEngine, state: &AppState) {
    let query = state.search_query.lock().unwrap().to_lowercase();
    let active_id = state.active_conv_id.lock().unwrap().clone();
    let peers = engine.list_peers().unwrap_or_default();
    let convs = engine.list_conversations().unwrap_or_default();

    let mut items = Vec::new();
    for conv in &convs {
        if !query.is_empty() && !conv.title.to_lowercase().contains(&query) {
            continue;
        }
        let is_group = conv.kind == ConversationKind::Group;
        let online = conv
            .member_ids
            .iter()
            .any(|id| peers.iter().any(|p| &p.peer_id == id && p.online));

        if conv.id == active_id {
            ui.set_active_conversation_title(conv.title.clone().into());
            ui.set_active_conversation_initials(initials(&conv.title).into());
            ui.set_active_conversation_is_group(is_group);
            ui.set_active_conversation_online(online);
            ui.set_active_conversation_member_count(conv.member_ids.len() as i32);

            if is_group {
                let mut group_members = Vec::new();
                // Include self first
                let self_name = ui.get_username().to_string();
                let self_ip = ui.get_tailscale_ip().to_string();
                let self_pid = ui.get_peer_id().to_string();
                group_members.push(PeerItem {
                    peer_id: self_pid.clone().into(),
                    display_name: format!("{} (You)", self_name).into(),
                    initials: initials(&self_name).into(),
                    tailscale_ip: if self_ip.is_empty() {
                        "Local".into()
                    } else {
                        self_ip.into()
                    },
                    online: true,
                    selected: false,
                });
                for mid in &conv.member_ids {
                    if mid == &self_pid {
                        continue;
                    }
                    if let Some(p) = peers.iter().find(|p| &p.peer_id == mid) {
                        group_members.push(PeerItem {
                            peer_id: p.peer_id.clone().into(),
                            display_name: p.display_name.clone().into(),
                            initials: initials(&p.display_name).into(),
                            tailscale_ip: p.tailscale_ip.clone().into(),
                            online: p.online,
                            selected: false,
                        });
                    }
                }
                ui.set_active_group_members(ModelRc::from(Rc::new(VecModel::from(group_members))));
            } else {
                ui.set_show_members_panel(false);
            }

            let subtitle = if is_group {
                format!(
                    "{} members · End-to-End Encrypted Group",
                    conv.member_ids.len()
                )
            } else if let Some(peer) = conv
                .member_ids
                .iter()
                .find_map(|id| peers.iter().find(|p| &p.peer_id == id))
            {
                let status = if peer.online {
                    "Online"
                } else {
                    "Offline (messages queue locally)"
                };
                format!("{} · {}", status, peer.tailscale_ip)
            } else {
                "Direct Message".into()
            };
            ui.set_active_conversation_subtitle(subtitle.into());
        }

        items.push(ConversationItem {
            id: conv.id.clone().into(),
            title: conv.title.clone().into(),
            initials: initials(&conv.title).into(),
            preview: conv.last_message_preview.clone().into(),
            time: format_short_time(conv.updated_at).into(),
            unread: conv.unread_count as i32,
            online,
            is_group,
            member_count: conv.member_ids.len() as i32,
        });
    }

    let model = Rc::new(VecModel::from(items));
    ui.set_conversations(ModelRc::from(model));
}

fn refresh_peers_ui(ui: &MainWindow, engine: &TinCanEngine, state: &AppState) {
    let mut selected = state.selected_peer_ids.lock().unwrap();
    let mut items: Vec<PeerItem> = engine
        .list_peers()
        .unwrap_or_default()
        .into_iter()
        .filter(|p| p.peer_id != ui.get_peer_id().as_str())
        .map(|p| PeerItem {
            selected: false,
            initials: initials(&p.display_name).into(),
            peer_id: p.peer_id.into(),
            display_name: p.display_name.into(),
            tailscale_ip: p.tailscale_ip.into(),
            online: p.online,
        })
        .collect();
    for device in ui.get_tailnet_devices().iter() {
        let key = format!("device:{}", device.tailscale_ip);
        if let Some(known) = items.iter().find(|p| p.tailscale_ip == device.tailscale_ip) {
            // The handshake may finish before a second selected device responds.
            for id in selected.iter_mut().filter(|id| **id == key) {
                *id = known.peer_id.to_string();
            }
        } else {
            items.push(PeerItem {
                selected: false,
                initials: initials(&device.host_name).into(),
                peer_id: key.into(),
                display_name: device.host_name,
                tailscale_ip: device.tailscale_ip,
                online: device.online,
            });
        }
    }
    if ui.get_group_add() {
        let members = ui.get_active_group_members();
        items.retain(|p| !members.iter().any(|m| m.peer_id == p.peer_id));
    }
    selected.retain(|id| items.iter().any(|p| p.peer_id.as_str() == id));
    for item in &mut items {
        item.selected = selected.iter().any(|id| id == item.peer_id.as_str());
    }
    ui.set_selected_count(selected.len() as i32);
    drop(selected);
    ui.set_peers(ModelRc::from(Rc::new(VecModel::from(items))));
}

fn refresh_active_messages_ui(ui: &MainWindow, engine: &TinCanEngine, state: &AppState) {
    let active_id = state.active_conv_id.lock().unwrap().clone();
    if active_id.is_empty() {
        return;
    }
    let msgs = engine.list_messages(&active_id).unwrap_or_default();
    let elapsed = state.anim_start.elapsed().as_millis() as u64;
    let items: Vec<MessageItem> = MEDIA_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        msgs.into_iter()
            .map(|m| chat_msg_to_ui(m, &mut cache, elapsed))
            .collect()
    });
    ui.set_messages(ModelRc::from(Rc::new(VecModel::from(items))));
}

fn chat_msg_to_ui(m: ChatMessage, media_cache: &mut media::MediaCache, elapsed_ms: u64) -> MessageItem {
    let delivery = match m.delivery {
        DeliveryStatus::Queued => "Queued",
        DeliveryStatus::Sent => "Sent",
        DeliveryStatus::Delivered => "Delivered",
        DeliveryStatus::Failed => "Failed",
    };

    let md_blocks: Vec<MdBlockItem> = if m.file_offer.is_some() {
        Vec::new()
    } else {
        markdown::parse_markdown_blocks(&m.body)
            .into_iter()
            .map(|b| MdBlockItem {
                kind: b.kind.into(),
                text: b.text.into(),
                bold: b.bold,
                italic: b.italic,
            })
            .collect()
    };
    let blocks_model = ModelRc::from(Rc::new(VecModel::from(md_blocks)));

    if let Some(offer) = m.file_offer {
        let status_str = match offer.status {
            TransferStatus::Available => "available",
            TransferStatus::Downloading => "downloading",
            TransferStatus::Completed => "completed",
            TransferStatus::Declined => "declined",
            TransferStatus::Canceled => "canceled",
            TransferStatus::Failed => "failed",
            TransferStatus::Hosting => "hosting",
        };
        let progress = if offer.file_size == 0 {
            1.0
        } else {
            (offer.bytes_transferred as f64 / offer.file_size as f64).clamp(0.0, 1.0) as f32
        };

        let inline = is_inline_media(&offer.file_name, offer.file_size);
        let local_path_str = offer.local_path.unwrap_or_default();
        let (has_media, media_image, media_width, media_height, media_animated, media_loading) =
            if inline {
                if !local_path_str.is_empty()
                    && matches!(
                        offer.status,
                        TransferStatus::Hosting | TransferStatus::Completed
                    )
                {
                    if let Some((img, w, h, anim)) =
                        media_cache.get_or_load(&local_path_str).frame_at(elapsed_ms)
                    {
                        (true, img, w, h, anim, false)
                    } else {
                        (false, slint::Image::default(), 0.0, 0.0, false, false)
                    }
                } else if matches!(
                    offer.status,
                    TransferStatus::Available | TransferStatus::Downloading
                ) {
                    (false, slint::Image::default(), 0.0, 0.0, false, true)
                } else {
                    (false, slint::Image::default(), 0.0, 0.0, false, false)
                }
            } else {
                (false, slint::Image::default(), 0.0, 0.0, false, false)
            };

        MessageItem {
            id: m.id.into(),
            sender_name: m.sender_name.into(),
            body: m.body.into(),
            blocks: blocks_model,
            time: format_short_time(m.timestamp).into(),
            is_outgoing: m.is_outgoing,
            delivery: delivery.into(),
            has_file: true,
            transfer_id: offer.transfer_id.into(),
            file_name: offer.file_name.into(),
            file_size_str: format_bytes(offer.file_size).into(),
            file_status: status_str.into(),
            file_progress: progress,
            file_local_path: local_path_str.into(),
            file_error: offer.error_message.unwrap_or_default().into(),
            has_media,
            media_image,
            media_width,
            media_height,
            media_animated,
            media_loading,
        }
    } else {
        MessageItem {
            id: m.id.into(),
            sender_name: m.sender_name.into(),
            body: m.body.into(),
            blocks: blocks_model,
            time: format_short_time(m.timestamp).into(),
            is_outgoing: m.is_outgoing,
            delivery: delivery.into(),
            has_file: false,
            transfer_id: SharedString::default(),
            file_name: SharedString::default(),
            file_size_str: SharedString::default(),
            file_status: SharedString::default(),
            file_progress: 0.0,
            file_local_path: SharedString::default(),
            file_error: SharedString::default(),
            has_media: false,
            media_image: slint::Image::default(),
            media_width: 0.0,
            media_height: 0.0,
            media_animated: false,
            media_loading: false,
        }
    }
}

fn initials(name: &str) -> String {
    let parts: Vec<&str> = name.split_whitespace().collect();
    if parts.is_empty() {
        return "TC".into();
    }
    if parts.len() == 1 {
        return parts[0].chars().take(2).collect::<String>().to_uppercase();
    }
    let first = parts[0].chars().next().unwrap_or('T');
    let second = parts[1].chars().next().unwrap_or('C');
    format!("{}{}", first, second).to_uppercase()
}

fn format_short_time(ts: DateTime<Utc>) -> String {
    let local: DateTime<Local> = ts.with_timezone(&Local);
    local.format("%H:%M").to_string()
}

fn show_toast(ui_weak: &Weak<MainWindow>, rt: &Runtime, message: String) {
    let weak = ui_weak.clone();
    let msg_clone = message.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_toast_message(msg_clone.into());
        }
    });

    let weak_clear = ui_weak.clone();
    rt.spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(3500)).await;
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak_clear.upgrade() {
                if ui.get_toast_message().as_str() == message {
                    ui.set_toast_message("".into());
                }
            }
        });
    });
}

fn open_folder_in_os(dir: &PathBuf) -> anyhow::Result<()> {
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer").arg(dir).spawn()?;
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open").arg(dir).spawn()?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open").arg(dir).spawn()?;
    }
    Ok(())
}
