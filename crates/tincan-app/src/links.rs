//! Route Linux desktop launches to the already-running profile, including the tray.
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
