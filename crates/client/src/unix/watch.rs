//! Linux notifications for the saved destination catalog.
pub struct Watch {
    changed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}
impl Watch {
    pub fn new(wake: gmux_platform::unix::ipc::Wake) -> anyhow::Result<Self> {
        Self::at(&gmux_platform::unix::storage::config_dir(), wake)
    }
    fn at(
        directory: &std::path::Path,
        wake: gmux_platform::unix::ipc::Wake,
    ) -> anyhow::Result<Self> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        std::fs::create_dir_all(directory)?;
        // Saves through a symlink change only the lock in this directory.
        let lock =
            gmux_platform::unix::storage::state_lock_path(&directory.join("connections.json"))?;
        let directory = std::ffi::CString::new(directory.as_os_str().as_encoded_bytes())?;
        let raw = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
        anyhow::ensure!(
            raw >= 0,
            "Could not watch connection settings: {}",
            std::io::Error::last_os_error()
        );
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        anyhow::ensure!(
            unsafe {
                libc::inotify_add_watch(
                    raw,
                    directory.as_ptr(),
                    libc::IN_MOVE | libc::IN_CLOSE_WRITE | libc::IN_DELETE,
                )
            } >= 0,
            "Could not watch connection settings"
        );
        // OwnedFd keeps the descriptor stable until its registration is dropped.
        let fd =
            crate::runtime::block_on(async { unsafe { tokio::io::unix::AsyncFd::register(fd) } })?;
        let changed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let pending = changed.clone();
        let task = crate::runtime::spawn(async move {
            let mut buffer = [0u8; 8192];
            loop {
                let Ok(mut ready) = fd.readable().await else {
                    break;
                };
                let result = ready.try_io(|fd| {
                    let n = unsafe {
                        libc::read(fd.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len())
                    };
                    if n < 0 {
                        Err(std::io::Error::last_os_error())
                    } else {
                        Ok(n as usize)
                    }
                });
                let n = match result {
                    Ok(Ok(0)) => break,
                    Ok(Ok(n)) => n,
                    Err(_) => continue,
                    Ok(Err(error)) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Ok(Err(_)) => break,
                };
                let mut offset = 0;
                let mut notify = false;
                while offset + std::mem::size_of::<libc::inotify_event>() <= n {
                    let event = unsafe {
                        std::ptr::read_unaligned(
                            buffer.as_ptr().add(offset).cast::<libc::inotify_event>(),
                        )
                    };
                    let start = offset + std::mem::size_of::<libc::inotify_event>();
                    let end = start + event.len as usize;
                    if end > n {
                        break;
                    }
                    let name = &buffer[start..end];
                    let name = &name[..name.iter().position(|&b| b == 0).unwrap_or(name.len())];
                    notify |= name == b"connections.json"
                        || lock
                            .file_name()
                            .is_some_and(|lock| lock.as_encoded_bytes() == name)
                        || event.mask & libc::IN_Q_OVERFLOW != 0;
                    offset = end;
                }
                if notify {
                    pending.store(true, std::sync::atomic::Ordering::Release);
                    wake.notify();
                }
            }
        });
        Ok(Self { changed, task })
    }
    pub fn changed(&self) -> bool {
        self.changed
            .swap(false, std::sync::atomic::Ordering::Acquire)
    }
}
impl Drop for Watch {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn replacing_deleting_and_moving_the_catalog_aside_are_reported() {
        let directory = std::env::temp_dir().join(format!(
            "gmux-watch-{}",
            gmux_platform::unix::identity::daemon_id().unwrap()
        ));
        let watch = Watch::at(&directory, gmux_platform::unix::ipc::Wake::new().unwrap()).unwrap();
        let catalog = directory.join("connections.json");
        let staged = directory.join("staged");
        let changed = |label: &str| {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !watch.changed() {
                assert!(Instant::now() < deadline, "{label} was not reported");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        for (label, aside) in [("Deletion", false), ("Moving aside", true)] {
            std::fs::write(&staged, "{}").unwrap();
            std::fs::rename(&staged, &catalog).unwrap();
            changed("Replacement");
            if aside {
                std::fs::rename(&catalog, directory.join("backup")).unwrap();
            } else {
                std::fs::remove_file(&catalog).unwrap();
            }
            changed(label);
        }
        // Saves through a symlink replace a file outside the watched directory.
        let linked = directory.join("linked");
        std::fs::create_dir(&linked).unwrap();
        std::os::unix::fs::symlink("linked/catalog.json", &staged).unwrap();
        std::fs::rename(&staged, &catalog).unwrap();
        changed("Replacement with a link");
        for _ in 0..2 {
            gmux_platform::unix::storage::with_state_lock_at(&catalog, |path| {
                gmux_platform::unix::storage::save_locked_at(
                    path,
                    &crate::connections::Catalog::default(),
                )
            })
            .unwrap();
            changed("A save through the link");
        }
        assert!(catalog.is_symlink() && linked.join("catalog.json").is_file());
        std::fs::remove_dir_all(directory).unwrap();
    }
}
