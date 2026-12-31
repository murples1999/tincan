#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    ShowWindow,
    Quit,
}

/// Send a cross-platform desktop notification (Linux D-Bus, macOS Notification Center, Windows Toast).
pub fn send_desktop_notification(title: &str, body: &str) {
    let title = title.to_string();
    let body = body.to_string();
    std::thread::spawn(move || {
        #[cfg(target_os = "windows")]
        ensure_windows_toast_app_id();

        let mut n = notify_rust::Notification::new();
        n.appname("TinCan").summary(&title).body(&body);
        #[cfg(target_os = "windows")]
        n.app_id("dev.tincan.TinCan");
        let _ = n.show();
    });
}

/// Registers TinCan's AppUserModelID in HKCU (no admin required) so Windows Toast notifications
/// display "TinCan" instead of "Windows PowerShell".
#[cfg(target_os = "windows")]
fn ensure_windows_toast_app_id() {
    use std::os::windows::process::CommandExt;
    use std::sync::Once;

    static REGISTER: Once = Once::new();
    REGISTER.call_once(|| {
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        let _ = std::process::Command::new("reg")
            .args([
                "add",
                r"HKCU\Software\Classes\AppUserModelId\dev.tincan.TinCan",
                "/v",
                "DisplayName",
                "/t",
                "REG_SZ",
                "/d",
                "TinCan",
                "/f",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    });
}

/// Renders a crisp 32x32 RGBA TinCan tray icon in pure Rust, optionally drawing a vivid red
/// iOS-style unread count badge (`1`..`9`, `9+`) in the top-right corner.
fn render_tincan_rgba(unread: u32, show_badge: bool) -> (Vec<u8>, u32, u32) {
    const W: usize = 32;
    const H: usize = 32;
    let mut rgba = vec![0u8; W * H * 4];

    // The rounded tile and paired cans use the same grid as TinCanLogo.
    let ink = [21, 34, 71, 255];
    for y in 0..H {
        for x in 0..W {
            let dx = (x as f32 - 15.5).abs();
            let dy = (y as f32 - 15.5).abs();
            let distance = (dx - 6.5).max(0.0).hypot((dy - 6.5).max(0.0));
            let alpha = (9.5 - distance).clamp(0.0, 1.0);
            set_px(&mut rgba, W, x, y, [173, 193, 255, (255.0 * alpha) as u8]);

            // Mirror the can and rim about the center of the tile.
            let x0 = 16.0 - dx;
            let y0 = y as f32 + 0.5;
            let rim = (4.0..12.5).contains(&x0) && (y0 + 0.375 * x0 - 12.5).abs() < 1.0;
            let can = (14.5..23.0).contains(&(y0 + 0.36 * x0))
                && (0.0..7.8).contains(&(x0 - 0.32 * y0 - 1.0));
            let cord = dx <= 6.0 && (y0 - 22.5 + 5.5 * (dx / 6.0).powi(2)).abs() < 1.1;
            if rim || can || cord {
                set_px(&mut rgba, W, x, y, ink);
            }
        }
    }

    // Unread count badge in top-right corner
    if show_badge && unread > 0 {
        let bx = 23.0_f32;
        let by = 8.5_f32;
        let br = 8.0_f32;
        for y in 0..H {
            for x in 0..W {
                let dx = x as f32 - bx;
                let dy = y as f32 - by;
                let dist = (dx * dx + dy * dy).sqrt();
                if dist <= br {
                    set_px(&mut rgba, W, x, y, [255, 59, 48, 255]); // iOS red
                }
            }
        }

        if unread <= 9 {
            draw_digit_3x5(&mut rgba, W, unread as u8, 22, 6);
        } else {
            // Draw "9+"
            draw_digit_3x5(&mut rgba, W, 9, 19, 6);
            set_px(&mut rgba, W, 25, 7, [255, 255, 255, 255]);
            set_px(&mut rgba, W, 25, 8, [255, 255, 255, 255]);
            set_px(&mut rgba, W, 25, 9, [255, 255, 255, 255]);
            set_px(&mut rgba, W, 24, 8, [255, 255, 255, 255]);
            set_px(&mut rgba, W, 26, 8, [255, 255, 255, 255]);
        }
    }

    (rgba, W as u32, H as u32)
}

fn set_px(buf: &mut [u8], width: usize, x: usize, y: usize, color: [u8; 4]) {
    let idx = (y * width + x) * 4;
    if idx + 3 < buf.len() {
        buf[idx..idx + 4].copy_from_slice(&color);
    }
}

fn draw_digit_3x5(buf: &mut [u8], width: usize, digit: u8, ox: usize, oy: usize) {
    const FONT: [[u8; 5]; 10] = [
        [0b111, 0b101, 0b101, 0b101, 0b111], // 0
        [0b010, 0b110, 0b010, 0b010, 0b111], // 1
        [0b111, 0b001, 0b111, 0b100, 0b111], // 2
        [0b111, 0b001, 0b111, 0b001, 0b111], // 3
        [0b101, 0b101, 0b111, 0b001, 0b001], // 4
        [0b111, 0b100, 0b111, 0b001, 0b111], // 5
        [0b111, 0b100, 0b111, 0b101, 0b111], // 6
        [0b111, 0b001, 0b001, 0b010, 0b010], // 7
        [0b111, 0b101, 0b111, 0b101, 0b111], // 8
        [0b111, 0b101, 0b111, 0b001, 0b111], // 9
    ];
    let glyph = FONT[(digit % 10) as usize];
    for (row, bits) in glyph.iter().enumerate() {
        for col in 0..3 {
            if (bits >> (2 - col)) & 1 == 1 {
                set_px(buf, width, ox + col, oy + row, [255, 255, 255, 255]);
            }
        }
    }
}

fn format_tooltip(unread: u32) -> String {
    if unread == 0 {
        "TinCan — Private Tailscale Chat".to_string()
    } else if unread == 1 {
        "TinCan — 1 unread message".to_string()
    } else {
        format!("TinCan — {} unread messages", unread)
    }
}

// ==================== LINUX IMPLEMENTATION (pure Rust ksni / StatusNotifierItem) ====================
#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use ksni::blocking::TrayMethods;
    use ksni::{Icon, MenuItem, ToolTip, Tray};
    use std::sync::Arc;
    use tracing::warn;

    struct LinuxTinCanTray {
        unread: u32,
        show_badge: bool,
        on_action: Arc<dyn Fn(TrayAction) + Send + Sync>,
    }

    impl Tray for LinuxTinCanTray {
        fn id(&self) -> String {
            "dev.tincan.TinCan".into()
        }

        fn title(&self) -> String {
            format_tooltip(self.unread)
        }

        fn tool_tip(&self) -> ToolTip {
            ToolTip {
                title: "TinCan".into(),
                description: format_tooltip(self.unread),
                ..Default::default()
            }
        }

        fn icon_pixmap(&self) -> Vec<Icon> {
            let (rgba, w, h) = render_tincan_rgba(self.unread, self.show_badge);
            // StatusNotifierItem expects ARGB32 in network byte order (A, R, G, B).
            let mut argb = Vec::with_capacity(rgba.len());
            for px in rgba.chunks_exact(4) {
                argb.push(px[3]);
                argb.push(px[0]);
                argb.push(px[1]);
                argb.push(px[2]);
            }
            vec![Icon {
                width: w as i32,
                height: h as i32,
                data: argb,
            }]
        }

        fn activate(&mut self, _x: i32, _y: i32) {
            (self.on_action)(TrayAction::ShowWindow);
        }

        fn menu(&self) -> Vec<MenuItem<Self>> {
            use ksni::menu::*;
            vec![
                StandardItem {
                    label: "Open TinCan".into(),
                    activate: Box::new(|this: &mut Self| (this.on_action)(TrayAction::ShowWindow)),
                    ..Default::default()
                }
                .into(),
                MenuItem::Separator,
                StandardItem {
                    label: "Quit TinCan".into(),
                    activate: Box::new(|this: &mut Self| (this.on_action)(TrayAction::Quit)),
                    ..Default::default()
                }
                .into(),
            ]
        }
    }

    pub struct TrayHandle {
        handle: ksni::blocking::Handle<LinuxTinCanTray>,
    }

    impl TrayHandle {
        pub fn spawn<F>(on_action: F) -> Option<Self>
        where
            F: Fn(TrayAction) + Send + Sync + 'static,
        {
            let tray = LinuxTinCanTray {
                unread: 0,
                show_badge: true,
                on_action: Arc::new(on_action),
            };
            match tray.spawn() {
                Ok(handle) => Some(Self { handle }),
                Err(err) => {
                    warn!("System tray unavailable on this desktop session: {}", err);
                    None
                }
            }
        }

        pub fn is_available(&self) -> bool {
            true
        }

        pub fn set_unread(&self, count: u32, show_badge: bool) {
            self.handle.update(move |t| {
                t.unread = count;
                t.show_badge = show_badge;
            });
        }
    }
}

// ==================== MACOS IMPLEMENTATION (tray-icon on the main thread) ====================
// AppKit only allows menus and status items on the main thread, and tray-icon requires the event
// loop to be running already, so all work is queued onto Slint's event loop.
#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use std::cell::RefCell;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tracing::warn;
    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

    thread_local! {
        static TRAY: RefCell<Option<TrayIcon>> = const { RefCell::new(None) };
    }

    pub struct TrayHandle {
        available: Arc<AtomicBool>,
    }

    impl TrayHandle {
        /// Must be called after the Slint backend is initialized (i.e. once a window exists).
        pub fn spawn<F>(on_action: F) -> Option<Self>
        where
            F: Fn(TrayAction) + Send + Sync + 'static,
        {
            let available = Arc::new(AtomicBool::new(false));
            let ready = available.clone();
            slint::invoke_from_event_loop(move || match build_tray(on_action) {
                Ok(tray) => {
                    TRAY.with_borrow_mut(|slot| *slot = Some(tray));
                    ready.store(true, Ordering::Relaxed);
                }
                Err(err) => warn!("Menu bar icon unavailable: {}", err),
            })
            .ok()?;
            Some(Self { available })
        }

        /// False until the event loop has created the icon, or if creating it failed.
        pub fn is_available(&self) -> bool {
            self.available.load(Ordering::Relaxed)
        }

        pub fn set_unread(&self, count: u32, show_badge: bool) {
            let _ = slint::invoke_from_event_loop(move || {
                TRAY.with_borrow(|slot| {
                    let Some(tray) = slot else { return };
                    let (rgba, w, h) = render_tincan_rgba(count, show_badge);
                    if let Ok(icon) = Icon::from_rgba(rgba, w, h) {
                        let _ = tray.set_icon(Some(icon));
                    }
                    let _ = tray.set_tooltip(Some(&format_tooltip(count)));
                });
            });
        }
    }

    fn build_tray<F>(on_action: F) -> anyhow::Result<TrayIcon>
    where
        F: Fn(TrayAction) + Send + Sync + 'static,
    {
        let open_item = MenuItem::new("Open TinCan", true, None);
        let quit_item = MenuItem::new("Quit TinCan", true, None);
        let menu = Menu::with_items(&[&open_item, &PredefinedMenuItem::separator(), &quit_item])?;

        let open_id = open_item.id().clone();
        let quit_id = quit_item.id().clone();
        MenuEvent::set_event_handler(Some(move |ev: MenuEvent| {
            if ev.id == open_id {
                on_action(TrayAction::ShowWindow);
            } else if ev.id == quit_id {
                on_action(TrayAction::Quit);
            }
        }));

        // Clicking the icon opens the menu, as is usual for macOS menu bar items.
        let (rgba, w, h) = render_tincan_rgba(0, false);
        Ok(TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip(format_tooltip(0))
            .with_icon(Icon::from_rgba(rgba, w, h)?)
            .build()?)
    }
}

// ==================== WINDOWS IMPLEMENTATION (tray-icon) ====================
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod platform {
    use super::*;
    use std::sync::mpsc;
    use tracing::warn;
    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

    enum TrayCommand {
        UpdateUnread { count: u32, show_badge: bool },
    }

    pub struct TrayHandle {
        cmd_tx: mpsc::Sender<TrayCommand>,
    }

    impl TrayHandle {
        pub fn spawn<F>(on_action: F) -> Option<Self>
        where
            F: Fn(TrayAction) + Send + Sync + 'static,
        {
            let (cmd_tx, cmd_rx) = mpsc::channel::<TrayCommand>();
            let (ready_tx, ready_rx) = mpsc::channel::<bool>();

            std::thread::spawn(move || {
                let open_item = MenuItem::new("Open TinCan", true, None);
                let quit_item = MenuItem::new("Quit TinCan", true, None);
                let open_id = open_item.id().clone();
                let quit_id = quit_item.id().clone();

                let menu = Menu::new();
                let _ = menu.append(&open_item);
                let _ = menu.append(&PredefinedMenuItem::separator());
                let _ = menu.append(&quit_item);

                let (rgba, w, h) = render_tincan_rgba(0, false);
                let icon = Icon::from_rgba(rgba, w, h).expect("valid RGBA icon");
                let tray: TrayIcon = match TrayIconBuilder::new()
                    .with_menu(Box::new(menu))
                    .with_tooltip("TinCan — Private Tailscale Chat")
                    .with_icon(icon)
                    .build()
                {
                    Ok(t) => {
                        let _ = ready_tx.send(true);
                        t
                    }
                    Err(err) => {
                        warn!("System tray unavailable: {}", err);
                        let _ = ready_tx.send(false);
                        return;
                    }
                };

                let menu_rx = MenuEvent::receiver();
                let tray_rx = TrayIconEvent::receiver();

                loop {
                    while let Ok(cmd) = cmd_rx.try_recv() {
                        match cmd {
                            TrayCommand::UpdateUnread { count, show_badge } => {
                                let (rgba, w, h) = render_tincan_rgba(count, show_badge);
                                if let Ok(new_icon) = Icon::from_rgba(rgba, w, h) {
                                    let _ = tray.set_icon(Some(new_icon));
                                }
                                let _ = tray.set_tooltip(Some(&format_tooltip(count)));
                            }
                        }
                    }

                    while let Ok(ev) = menu_rx.try_recv() {
                        if ev.id == open_id {
                            on_action(TrayAction::ShowWindow);
                        } else if ev.id == quit_id {
                            on_action(TrayAction::Quit);
                            return;
                        }
                    }

                    while let Ok(ev) = tray_rx.try_recv() {
                        if let TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            ..
                        } = ev
                        {
                            on_action(TrayAction::ShowWindow);
                        }
                    }

                    std::thread::sleep(std::time::Duration::from_millis(60));
                }
            });

            match ready_rx.recv_timeout(std::time::Duration::from_secs(2)) {
                Ok(true) => Some(Self { cmd_tx }),
                _ => None,
            }
        }

        pub fn is_available(&self) -> bool {
            true
        }

        pub fn set_unread(&self, count: u32, show_badge: bool) {
            let _ = self
                .cmd_tx
                .send(TrayCommand::UpdateUnread { count, show_badge });
        }
    }
}

pub use platform::TrayHandle;
