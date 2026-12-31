//! Route Linux desktop launches to the already-running profile, including the tray.
//! On macOS, receive the links and Dock clicks that the system delivers as Apple events.
//! Keep one-use invitation links in memory only.
#[cfg(target_os = "linux")]
mod linux {
    use super::super::invitations::MAX_LINK;
    use anyhow::{Context, Result, ensure};
    use std::{
        fs::{self, File},
        os::unix::{fs::DirBuilderExt, net::UnixDatagram},
        path::Path,
    };

    pub struct Receiver {
        _lock: File,
        socket: UnixDatagram,
    }

    impl Receiver {
        pub fn start(dir: &Path, input: Option<&str>) -> Result<Option<Self>> {
            let dir = dir.join("links");
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir)?;
            let path = dir.join("open.sock");
            let lock = File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(dir.join("instance"))?;
            match lock.try_lock() {
                Ok(()) => (),
                Err(std::fs::TryLockError::WouldBlock) => {
                    let data = input.unwrap_or("");
                    ensure!(data.len() <= MAX_LINK, "Invitation is too long.");
                    let sender = UnixDatagram::unbound()?;
                    sender.set_write_timeout(Some(std::time::Duration::from_secs(1)))?;
                    sender
                        .send_to(data.as_bytes(), path)
                        .context("Cannot reach the running TinCan window")?;
                    return Ok(None);
                }
                Err(e) => return Err(e.into()),
            }
            if path.exists() {
                fs::remove_file(&path)?;
            }
            let socket = UnixDatagram::bind(path)?;
            socket.set_nonblocking(true)?;
            Ok(Some(Self {
                _lock: lock,
                socket,
            }))
        }

        pub fn receive(&self) -> Option<String> {
            let mut buf = [0; MAX_LINK + 1];
            let read = self.socket.recv(&mut buf).ok()?;
            (read <= MAX_LINK).then(|| String::from_utf8_lossy(&buf[..read]).into_owned())
        }
    }
}
#[cfg(target_os = "linux")]
pub use linux::Receiver;

/// macOS never passes a clicked link as an argument. It sends the app a "get URL" Apple event,
/// both at launch and while running. Opening the app again, e.g. from the Dock, sends "reopen".
/// Winit owns the application delegate, so register for the events directly instead of
/// implementing `application:openURLs:` and `applicationShouldHandleReopen:hasVisibleWindows:`.
#[cfg(target_os = "macos")]
mod macos {
    use super::super::invitations::MAX_LINK;
    use objc2::{DefinedClass, MainThreadOnly, define_class, msg_send, rc::Retained, sel};
    use objc2_foundation::{
        MainThreadMarker, NSAppleEventDescriptor, NSAppleEventManager, NSObject,
    };
    use std::{
        cell::{Cell, RefCell},
        collections::VecDeque,
    };

    const GET_URL: u32 = u32::from_be_bytes(*b"GURL"); // kInternetEventClass and kAEGetURL
    const CORE_EVENT: u32 = u32::from_be_bytes(*b"aevt"); // kCoreEventClass
    const REOPEN: u32 = u32::from_be_bytes(*b"rapp"); // kAEReopenApplication
    const DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----"); // keyDirectObject

    define_class!(
        // SAFETY: NSObject has no subclassing requirements, and this type does not implement Drop.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "TinCanLinkHandler"]
        #[ivars = RefCell<VecDeque<String>>]
        struct Handler;

        impl Handler {
            // SAFETY: This is the signature NSAppleEventManager requires of a handler.
            #[unsafe(method(handleEvent:withReplyEvent:))]
            fn handle_event(&self, event: &NSAppleEventDescriptor, _reply: &NSAppleEventDescriptor) {
                // SAFETY: Takes no arguments and returns an AEEventID (u32).
                let id: u32 = unsafe { msg_send![event, eventID] };
                if id == REOPEN {
                    // As on Linux, an empty message means "show the window".
                    self.ivars().borrow_mut().push_back(String::new());
                    return;
                }
                // SAFETY: Takes an AEKeyword (u32) and returns a nullable descriptor.
                let url: Option<Retained<NSAppleEventDescriptor>> =
                    unsafe { msg_send![event, paramDescriptorForKeyword: DIRECT_OBJECT] };
                if let Some(url) = url.and_then(|u| u.stringValue()) {
                    let url = url.to_string();
                    if url.len() <= MAX_LINK {
                        self.ivars().borrow_mut().push_back(url);
                    }
                }
            }
        }
    );

    pub struct Receiver {
        handler: Retained<Handler>,
        reopen_registered: Cell<bool>,
    }

    impl Receiver {
        /// Call on the main thread before the event loop starts, or the launch link is lost.
        pub fn start() -> Self {
            let mtm = MainThreadMarker::new().expect("links are received on the main thread");
            let handler = Handler::alloc(mtm).set_ivars(RefCell::default());
            // SAFETY: Plain NSObject initializer.
            let handler = unsafe { msg_send![super(handler), init] };
            let receiver = Self {
                handler,
                reopen_registered: Cell::new(false),
            };
            receiver.register(GET_URL, GET_URL);
            receiver
        }

        /// Call from the running event loop.
        pub fn receive(&self) -> Option<String> {
            // AppKit installs its own reopen handler while launching, replacing any earlier one.
            if !self.reopen_registered.replace(true) {
                self.register(CORE_EVENT, REOPEN);
            }
            self.handler.ivars().borrow_mut().pop_front()
        }

        fn register(&self, class: u32, id: u32) {
            let manager = NSAppleEventManager::sharedAppleEventManager();
            // SAFETY: The selector exists on Handler with the required signature. The manager does
            // not retain the handler, so Drop unregisters it.
            unsafe {
                let _: () = msg_send![
                    &manager,
                    setEventHandler: &*self.handler,
                    andSelector: sel!(handleEvent:withReplyEvent:),
                    forEventClass: class,
                    andEventID: id,
                ];
            }
        }
    }

    impl Drop for Receiver {
        fn drop(&mut self) {
            let manager = NSAppleEventManager::sharedAppleEventManager();
            for (class, id) in [(GET_URL, GET_URL), (CORE_EVENT, REOPEN)] {
                // SAFETY: Both arguments are four-character codes (u32).
                unsafe {
                    let _: () = msg_send![
                        &manager,
                        removeEventHandlerForEventClass: class,
                        andEventID: id,
                    ];
                }
            }
        }
    }
}
#[cfg(target_os = "macos")]
pub use macos::Receiver;

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    #[test]
    fn forwards_to_live_profile_and_recovers_after_exit() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let running = Receiver::start(&dir, None).unwrap().unwrap();
        assert!(running.receive().is_none());
        let url = "tincan://join/tc-test";
        assert!(Receiver::start(&dir, Some(url)).unwrap().is_none());
        assert_eq!(running.receive().as_deref(), Some(url));
        assert!(Receiver::start(&dir, None).unwrap().is_none());
        assert_eq!(running.receive().as_deref(), Some(""));
        drop(running);
        assert!(Receiver::start(&dir, None).unwrap().is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
