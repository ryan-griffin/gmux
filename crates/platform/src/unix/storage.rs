//! State-file reads and durable, serialized atomic writes.
use serde::Serialize;
use std::{
    fs::{File, OpenOptions, TryLockError},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

// Only the daemon binds its process to a directory. Clients and launcher
// probes continue to resolve the configured path.
static DAEMON_DIRECTORY: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

pub fn config_dir() -> PathBuf {
    if let Some(path) = DAEMON_DIRECTORY.lock().unwrap().as_ref() {
        return path.clone();
    }
    configured_directory()
}

fn configured_directory() -> PathBuf {
    directories::ProjectDirs::from("", "", "gmux")
        .unwrap()
        .config_dir()
        .to_owned()
}

fn open_lock(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .mode(0o600)
        .open(path)
}

fn try_lock(lock: File) -> std::io::Result<Option<File>> {
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

const CONTROL_ID: &str = ".control-socket";

fn socket_id(socket: &Path) -> std::io::Result<[u8; 16]> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let metadata = socket.metadata()?;
    if !metadata.file_type().is_socket() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    let mut id = [0; 16];
    id[..8].copy_from_slice(&metadata.dev().to_le_bytes());
    id[8..].copy_from_slice(&metadata.ino().to_le_bytes());
    Ok(id)
}

pub struct DaemonStorage {
    state: DaemonState,
    _socket: File,
}

impl DaemonStorage {
    /// Bind all daemon workers to the locked directory until shutdown.
    pub fn acquire(socket: &Path) -> anyhow::Result<Self> {
        let (socket, state) = try_lock_daemon(socket, &configured_directory())?
            .ok_or(gmux_protocol::control::DaemonAlreadyRunning)?;
        let mut active = DAEMON_DIRECTORY.lock().unwrap();
        anyhow::ensure!(active.is_none(), "Daemon storage already active");
        *active = Some(state.path());
        Ok(Self {
            state,
            _socket: socket,
        })
    }

    /// Publish the bound socket identity before restoration can block Hello.
    pub fn record_control(&self, socket: &Path) -> anyhow::Result<()> {
        let id = socket_id(socket)?;
        let path = self.state.path().join(CONTROL_ID);
        atomic_write_file_at(
            &path,
            |file| {
                file.write_all(&id)?;
                Ok(())
            },
            || {
                if let Ok(metadata) = path.symlink_metadata() {
                    anyhow::ensure!(metadata.is_file(), "Invalid control identity file");
                }
                Ok(())
            },
        )
    }
}

impl Drop for DaemonStorage {
    fn drop(&mut self) {
        *DAEMON_DIRECTORY.lock().unwrap() = None;
    }
}

/// A busy socket can still accept a client. A busy state directory alone
/// means there is no daemon to attach to at this socket.
pub fn socket_busy(socket: &Path, directory: &Path) -> anyhow::Result<bool> {
    use std::io::Read;
    // Hard links need not share a companion lock. A stale identity after a
    // crash is harmless because the directory must still be locked.
    let mut id = [0; 16];
    if let Ok(actual) = socket_id(socket)
        && let Ok(mut file) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(directory.join(CONTROL_ID))
        && file.read_exact(&mut id).is_ok()
        && actual == id
        && try_lock(File::open(directory)?)?.is_none()
    {
        return Ok(true);
    }
    let target = std::fs::canonicalize(socket);
    Ok(try_lock_daemon(target.as_deref().unwrap_or(socket), directory)?.is_none())
}

fn try_lock_daemon(socket: &Path, directory: &Path) -> anyhow::Result<Option<(File, DaemonState)>> {
    if let Some(parent) = socket.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let Some(socket) = try_lock(open_lock(&super::ipc::companion_at(socket, ".lock"))?)? else {
        return Ok(None);
    };
    let state =
        try_lock_daemon_state(directory)?.ok_or(gmux_protocol::control::DaemonAlreadyRunning)?;
    Ok(Some((socket, state)))
}

pub struct DaemonState {
    directory: File,
    _location: Option<File>,
}

impl DaemonState {
    /// Keep I/O on the locked directory even if its name is replaced.
    pub fn path(&self) -> PathBuf {
        use std::os::fd::AsRawFd;
        PathBuf::from(format!("/proc/self/fd/{}", self.directory.as_raw_fd()))
    }
}

pub fn try_lock_daemon_state(directory: &Path) -> std::io::Result<Option<DaemonState>> {
    use std::io::ErrorKind;
    std::fs::create_dir_all(directory)?;
    // The directory lock protects the actual saved files. Reserve the name
    // across replacements where the parent permits creating a sibling.
    let location = match open_lock(&directory.with_file_name(".gmux-owner")) {
        Ok(file) => match try_lock(file)? {
            Some(lock) => Some(lock),
            None => return Ok(None),
        },
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem
            ) =>
        {
            None
        }
        Err(error) => return Err(error),
    };
    Ok(
        try_lock(File::open(directory)?)?.map(|directory| DaemonState {
            directory,
            _location: location,
        }),
    )
}

/// Resolve the directory descriptor while it is live, even for a missing file.
pub fn diagnostic_path(path: &Path) -> PathBuf {
    let descriptors = Path::new("/proc/self/fd");
    if let Ok(relative) = path.strip_prefix(descriptors) {
        let mut parts = relative.iter();
        if let Some(fd) = parts.next() {
            let root =
                std::fs::read_link(descriptors.join(fd)).unwrap_or_else(|_| configured_directory());
            return root.join(parts.as_path());
        }
    }
    path.to_owned()
}

pub const DAEMON_IDENTITY_FILE: &str = "daemon-id.json";
pub const MAX_ENTITY_ID: u64 = u64::MAX - 1;
const MAX_DAEMON_IDENTITY_BYTES: u64 = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaemonIdentity {
    pub daemon: gmux_protocol::model::DaemonId,
    /// Highest tab or pane ID durably reserved for this daemon identity.
    pub reserved_through: u64,
}

fn read_daemon_identity_bytes(reader: impl std::io::Read) -> std::io::Result<Option<Vec<u8>>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    reader
        .take(MAX_DAEMON_IDENTITY_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_DAEMON_IDENTITY_BYTES {
        return Ok(None);
    }
    Ok(Some(bytes))
}

/// Load `daemon-id.json` without blocking on FIFOs, following symlinks, or
/// reading past 4 KiB. Returns `Ok(None)` only when the file does not exist.
pub fn load_daemon_identity_at(path: &Path) -> anyhow::Result<Option<DaemonIdentity>> {
    use anyhow::Context;
    let display = || diagnostic_path(path).display().to_string();
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("Could not read {}", display())),
    };
    let metadata = file
        .metadata()
        .with_context(|| format!("Could not inspect {}", display()))?;
    anyhow::ensure!(
        metadata.file_type().is_file(),
        "Invalid daemon identity in {}: not a regular file",
        display()
    );
    let oversize = || {
        anyhow::anyhow!(
            "Could not load {}: file exceeds {} bytes. The file is unchanged. Repair it or move it aside to start with defaults",
            display(),
            MAX_DAEMON_IDENTITY_BYTES
        )
    };
    if metadata.len() > MAX_DAEMON_IDENTITY_BYTES {
        return Err(oversize());
    }
    let bytes = read_daemon_identity_bytes(file)
        .with_context(|| format!("Could not read {}", display()))?
        .ok_or_else(oversize)?;
    let load_error = || {
        format!(
            "Could not load {}. The file is unchanged. Repair it or move it aside to start with defaults",
            display()
        )
    };
    let value = gmux_protocol::json::parse(&bytes).with_context(load_error)?;
    anyhow::ensure!(value.is_object(), "{}", load_error());
    let identity: DaemonIdentity = serde_json::from_value(value).with_context(load_error)?;
    anyhow::ensure!(
        identity.reserved_through <= MAX_ENTITY_ID,
        "Invalid ID reservation in {}: exceeds maximum ID",
        display()
    );
    Ok(Some(identity))
}

pub fn load<T: serde::de::DeserializeOwned + Default>(name: &str) -> anyhow::Result<T> {
    load_at(&config_dir().join(name))
}
pub fn load_at<T: serde::de::DeserializeOwned + Default>(path: &Path) -> anyhow::Result<T> {
    use anyhow::Context;
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).with_context(|| {
            format!("Could not load {}. The file is unchanged. Repair it or move it aside to start with defaults", diagnostic_path(path).display())
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(error) => Err(error).with_context(|| format!("Could not read {}", diagnostic_path(path).display())),
    }
}
pub fn save<T: Serialize + serde::de::DeserializeOwned + Default>(
    name: &str,
    value: &T,
) -> anyhow::Result<()> {
    with_state_lock(name, |path| save_locked_at(path, value))
}
pub fn with_state_lock<T>(
    name: &str,
    operation: impl FnOnce(&Path) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let directory = config_dir();
    std::fs::create_dir_all(&directory)?;
    let path = directory.join(name);
    std::fs::create_dir_all(path.parent().unwrap())?;
    with_lock_at(&path, || operation(&path))
}
#[cfg(test)]
fn save_at<T: Serialize + serde::de::DeserializeOwned + Default>(
    path: &Path,
    value: &T,
) -> anyhow::Result<()> {
    with_lock_at(path, || save_locked_at(path, value))
}

fn open_state_lock(path: &Path) -> anyhow::Result<File> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("Invalid state path"))?;
    let mut lock_name = std::ffi::OsString::from(".");
    lock_name.push(name);
    lock_name.push(".lock");
    Ok(open_lock(&parent.join(lock_name))?)
}

/// Hold the state writer lock through publication and any dependent cleanup.
pub fn with_lock_at<T>(
    path: &Path,
    operation: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    use std::os::fd::AsRawFd;
    let lock = open_state_lock(path)?;
    loop {
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } == 0 {
            break;
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error.into());
        }
    }
    operation()
}

/// Like `with_lock_at`, but returns `Ok(None)` immediately if another process
/// holds the cooperative lock.
pub fn try_with_lock_at<T>(
    path: &Path,
    operation: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<Option<T>> {
    let Some(_lock) = try_lock(open_state_lock(path)?)? else {
        return Ok(None);
    };
    operation().map(Some)
}

/// The caller must hold this path's state writer lock.
pub fn save_locked_at<T: Serialize + serde::de::DeserializeOwned + Default>(
    path: &Path,
    value: &T,
) -> anyhow::Result<()> {
    save_prepared_locked_at(path, value, || Ok(()))
}

/// Stage and sync the file before applying dependent configuration. A rejected
/// preparation leaves the old file intact. The caller must hold its writer lock.
pub fn save_prepared_locked_at<T: Serialize + serde::de::DeserializeOwned + Default>(
    path: &Path,
    value: &T,
    before_publish: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    // An autosave must not replace a file that became unreadable or invalid
    // after startup. Missing files are the only case that starts from defaults.
    let _: T = load_at(path)?;
    atomic_write_at(
        path,
        |writer| {
            serde_json::to_writer_pretty(writer, value)?;
            Ok(())
        },
        || {
            let _: T = load_at(path)?;
            before_publish()
        },
    )
}

/// Sync the parent directory of `path` to make directory entry updates durable.
pub fn sync_parent_dir(path: &Path) -> std::io::Result<()> {
    File::open(path.parent().unwrap_or_else(|| Path::new(".")))?.sync_all()
}

/// Publish bytes durably. Callers serialize ownership and validate as needed.
pub fn atomic_write_at(
    path: &Path,
    write: impl FnOnce(&mut dyn std::io::Write) -> anyhow::Result<()>,
    validate: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    atomic_write_file_at(path, write, validate)?;
    sync_parent_dir(path)?;
    Ok(())
}

/// Sync and atomically rename a file. The caller must sync the directory
/// before publishing references to the file.
pub fn atomic_write_file_at(
    path: &Path,
    write: impl FnOnce(&mut dyn std::io::Write) -> anyhow::Result<()>,
    validate: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    use std::{
        fs::OpenOptions,
        io::Write,
        os::unix::fs::OpenOptionsExt,
        sync::atomic::{AtomicU64, Ordering},
    };
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("Invalid state path"))?;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let (temp, mut file) = loop {
        let mut temp_name = std::ffi::OsString::from(".");
        temp_name.push(name);
        temp_name.push(format!(
            ".{}-{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let temp = parent.join(temp_name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)
        {
            Ok(file) => break (temp, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    };
    struct Temporary(PathBuf);
    impl Drop for Temporary {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let temp = Temporary(temp);
    let mut writer = std::io::BufWriter::new(&mut file);
    write(&mut writer)?;
    writer.flush()?;
    drop(writer);
    file.sync_all()?;
    // Recheck after writing, too, in case an external editor damaged the file.
    validate()?;
    std::fs::rename(&temp.0, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Default, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Record {
        sequence: u64,
        values: std::collections::HashMap<u64, String>,
    }

    fn test_directory() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "gmux-state-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&path).unwrap();
        path
    }
    #[test]
    fn missing_state_uses_defaults_but_invalid_and_unreadable_state_is_preserved() {
        let path = test_directory();
        let file = path.join("execution.json");
        assert!(load_at::<Record>(&file).unwrap().values.is_empty());
        assert!(load_at::<Record>(&path).is_err());
        for bytes in [
            b"{broken".as_slice(),
            b"{\"values\":\"invalid\"}".as_slice(),
        ] {
            std::fs::write(&file, bytes).unwrap();
            assert!(load_at::<Record>(&file).is_err());
            assert!(save_at(&file, &Record::default()).is_err());
            assert_eq!(std::fs::read(&file).unwrap(), bytes);
            assert!(!file.with_extension("tmp").exists());
        }
        let mut outdated = serde_json::to_value(Record::default()).unwrap();
        outdated.as_object_mut().unwrap().remove("values");
        let bytes = serde_json::to_vec(&outdated).unwrap();
        std::fs::write(&file, &bytes).unwrap();
        assert!(load_at::<Record>(&file).is_err());
        assert!(save_at(&file, &Record::default()).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), bytes);
        std::fs::remove_dir_all(path).unwrap();
    }
    #[test]
    fn concurrent_saves_publish_complete_files_and_leave_no_temporary_files() {
        use std::{
            os::unix::fs::PermissionsExt,
            sync::atomic::{AtomicBool, Ordering},
        };
        let path = test_directory();
        let file = path.join("execution.json");
        let stale = path.join("execution.tmp");
        std::fs::write(&stale, b"previous temporary file").unwrap();
        save_at(&file, &Record::default()).unwrap();
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    let value = load_at::<Record>(&file).unwrap();
                    assert_eq!(
                        value.sequence.to_string(),
                        value.values.get(&0).cloned().unwrap_or_else(|| "0".into())
                    );
                }
            });
            let writers = (1..=8)
                .map(|sequence| {
                    let file = &file;
                    scope.spawn(move || {
                        for _ in 0..16 {
                            save_at(
                                file,
                                &Record {
                                    sequence,
                                    values: std::collections::HashMap::from([(
                                        0,
                                        sequence.to_string(),
                                    )]),
                                },
                            )
                            .unwrap();
                        }
                    })
                })
                .collect::<Vec<_>>();
            let results = writers
                .into_iter()
                .map(|writer| writer.join())
                .collect::<Vec<_>>();
            done.store(true, Ordering::Relaxed);
            for result in results {
                result.unwrap();
            }
        });
        assert!((1..=8).contains(&load_at::<Record>(&file).unwrap().sequence));
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(std::fs::read(&stale).unwrap(), b"previous temporary file");
        assert_eq!(std::fs::read_dir(&path).unwrap().count(), 3);
        std::fs::remove_dir_all(path).unwrap();
    }
    #[test]
    fn serialization_failure_preserves_state_and_removes_temporary_file() {
        #[derive(Default, Deserialize)]
        struct Invalid;
        impl Serialize for Invalid {
            fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom(
                    "deliberate serialization failure",
                ))
            }
        }
        let path = test_directory();
        let file = path.join("state.json");
        std::fs::write(&file, b"null").unwrap();
        assert!(
            save_at(&file, &Invalid)
                .unwrap_err()
                .to_string()
                .contains("deliberate")
        );
        assert_eq!(std::fs::read(&file).unwrap(), b"null");
        assert_eq!(std::fs::read_dir(&path).unwrap().count(), 2);
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn daemon_identity_reader_bounds_size() {
        use std::io::Read;
        let dir = test_directory();
        let path = dir.join(DAEMON_IDENTITY_FILE);
        let identity = DaemonIdentity {
            daemon: crate::unix::identity::daemon_id().unwrap(),
            reserved_through: 64,
        };
        let valid = serde_json::to_vec(&identity).unwrap();
        let mut exact = valid.clone();
        exact.resize(MAX_DAEMON_IDENTITY_BYTES as usize, b' ');
        std::fs::write(&path, &exact).unwrap();
        assert_eq!(load_daemon_identity_at(&path).unwrap(), Some(identity));

        for suffix in *b" x" {
            let mut oversize = valid.clone();
            oversize.resize(MAX_DAEMON_IDENTITY_BYTES as usize + 1, suffix);
            std::fs::write(&path, &oversize).unwrap();
            let err = load_daemon_identity_at(&path).unwrap_err().to_string();
            assert!(err.contains("exceeds 4096 bytes"), "{err}");
            assert_eq!(std::fs::read(&path).unwrap(), oversize);
        }

        let mut tail = std::io::repeat(b' ').take(64 * 1024);
        assert_eq!(
            read_daemon_identity_bytes(valid.as_slice().chain(&mut tail)).unwrap(),
            None
        );
        let consumed = 64 * 1024 - tail.limit();
        assert_eq!(valid.len() as u64 + consumed, MAX_DAEMON_IDENTITY_BYTES + 1);

        std::fs::remove_dir_all(dir).unwrap();
    }
}
