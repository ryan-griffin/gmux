//! Persistent daemon identity coupled with durable monotonic tab/pane ID reservation.
use gmux_platform::unix::storage::{
    self, DAEMON_IDENTITY_FILE as FILE_NAME, DaemonIdentity, MAX_ENTITY_ID as MAX_ID,
    load_daemon_identity_at as load_identity_at,
};
use gmux_protocol::model::DaemonId;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, mpsc},
    thread::JoinHandle,
};

/// Reserve enough IDs per sync to keep routine creations off the disk path
/// while keeping restart gaps small and readable.
pub(crate) const DEFAULT_BLOCK_SIZE: u64 = 64;
/// Largest single allocation (`New` reserves a tab and its first pane).
const MAX_REQUEST_IDS: u64 = 2;

fn block_target(from: u64, block_size: u64) -> Option<u64> {
    if from >= MAX_ID {
        return None;
    }
    Some(from.saturating_add(block_size.max(1)).min(MAX_ID))
}

fn write_identity_locked(path: &Path, value: DaemonIdentity, creating: bool) -> anyhow::Result<()> {
    storage::atomic_write_at(
        path,
        |writer| {
            serde_json::to_writer_pretty(writer, &value)?;
            Ok(())
        },
        || {
            let latest = load_identity_at(path)?;
            if creating {
                anyhow::ensure!(latest.is_none(), "Daemon identity changed during save");
            } else {
                anyhow::ensure!(
                    latest.is_some_and(|current| current.daemon == value.daemon
                        && current.reserved_through <= value.reserved_through),
                    "Daemon identity or ID reservation changed during save"
                );
            }
            Ok(())
        },
    )
}

/// Durably advance `daemon-id.json` for `daemon` to at least `minimum`.
/// Uses a non-blocking cooperative lock so external contention never hangs
/// shutdown, and always confirms parent directory durability even when the file
/// already contains `>= minimum` (e.g., after a rename whose directory sync failed).
fn reserve_ids_at(path: &Path, daemon: DaemonId, minimum: u64) -> anyhow::Result<u64> {
    anyhow::ensure!(minimum <= MAX_ID, "No IDs remain");
    storage::try_with_lock_at(path, || {
        let current = load_identity_at(path)?.ok_or_else(|| {
            anyhow::anyhow!(
                "Daemon identity is missing in {}",
                storage::diagnostic_path(path).display()
            )
        })?;
        anyhow::ensure!(
            current.daemon == daemon,
            "Daemon identity changed in {}",
            storage::diagnostic_path(path).display()
        );
        let reserved = current.reserved_through.max(minimum);
        if reserved > current.reserved_through {
            write_identity_locked(
                path,
                DaemonIdentity {
                    daemon,
                    reserved_through: reserved,
                },
                false,
            )?;
        } else {
            storage::sync_parent_dir(path)?;
        }
        Ok(reserved)
    })?
    .ok_or_else(|| anyhow::anyhow!("{} is locked by another process", FILE_NAME))
}

pub(crate) enum AllocResult {
    Allocated(u64),
    Cancelled,
    NeedRefill,
    Exhausted,
}

pub(crate) struct IdAllocator {
    path: PathBuf,
    daemon: DaemonId,
    /// Next ID to issue (always >= 1; u64::MAX means exhausted).
    next_id: u64,
    /// Highest ID confirmed durable in `daemon-id.json` (<= MAX_ID).
    reserved_through: u64,
    block_size: u64,
    /// Whether the single background durable reservation is currently running.
    in_flight: bool,
    /// Suppress repeated automatic prefetches after a background failure until
    /// a refill succeeds or a foreground caller waits for a new block.
    prefetch_blocked: bool,
}

impl IdAllocator {
    /// Load or atomically initialize `daemon-id.json` (blocking lock so startup
    /// serializes cleanly), skip any previously reserved IDs unused at restart,
    /// incorporate restored topology IDs, and confirm durability before any
    /// shell is restored or created.
    pub(crate) fn open(min_used_id: u64) -> anyhow::Result<Self> {
        let path = storage::config_dir().join(FILE_NAME);
        std::fs::create_dir_all(path.parent().unwrap())?;
        Self::open_at(path, min_used_id, DEFAULT_BLOCK_SIZE)
    }

    pub(crate) fn open_at(
        path: PathBuf,
        min_used_id: u64,
        block_size: u64,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(min_used_id <= MAX_ID, "Invalid restored ID");
        let block_size = block_size.max(MAX_REQUEST_IDS);
        let (daemon, next_id, reserved_through) = storage::with_lock_at(&path, || {
            let current = load_identity_at(&path)?;
            let (daemon, creating, previous) = match current {
                Some(identity) => (identity.daemon, false, identity.reserved_through),
                None => (gmux_platform::unix::identity::daemon_id()?, true, 0),
            };
            let floor = previous.max(min_used_id);
            let next_id = floor.saturating_add(1);
            let target = block_target(floor, block_size).unwrap_or(MAX_ID);
            let reserved_through = previous.max(target);
            if creating || reserved_through > previous {
                write_identity_locked(
                    &path,
                    DaemonIdentity {
                        daemon,
                        reserved_through,
                    },
                    creating,
                )?;
            } else {
                storage::sync_parent_dir(&path)?;
            }
            Ok((daemon, next_id, reserved_through))
        })?;
        Ok(Self {
            path,
            daemon,
            next_id,
            reserved_through,
            block_size,
            in_flight: false,
            prefetch_blocked: false,
        })
    }

    #[cfg(test)]
    pub(crate) fn for_test(daemon: DaemonId, last_id: u64, reserved_through: u64) -> Self {
        Self {
            path: PathBuf::new(),
            daemon,
            next_id: last_id.saturating_add(1),
            reserved_through: reserved_through.min(MAX_ID),
            block_size: DEFAULT_BLOCK_SIZE,
            in_flight: false,
            prefetch_blocked: false,
        }
    }

    pub(crate) fn daemon_id(&self) -> DaemonId {
        self.daemon
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Claim the request only when its entire range is durable.
    pub(crate) fn allocate_if(&mut self, count: u64, begin: impl FnOnce() -> bool) -> AllocResult {
        assert!((1..=MAX_REQUEST_IDS).contains(&count));
        let Some(last) = self
            .next_id
            .checked_add(count - 1)
            .filter(|&id| id <= MAX_ID)
        else {
            return AllocResult::Exhausted;
        };
        if last > self.reserved_through {
            return AllocResult::NeedRefill;
        }
        if !begin() {
            return AllocResult::Cancelled;
        }
        let first = self.next_id;
        self.next_id = last + 1;
        AllocResult::Allocated(first)
    }

    #[cfg(test)]
    pub(crate) fn allocate(&mut self, count: u64) -> AllocResult {
        self.allocate_if(count, || true)
    }

    fn remaining(&self) -> u64 {
        if self.next_id <= self.reserved_through {
            self.reserved_through - self.next_id + 1
        } else {
            0
        }
    }

    /// Submit an asynchronous durable refill when the current block drops to half capacity.
    pub(crate) fn maybe_prefetch(&mut self, worker: &IdWorker) {
        if self.prefetch_blocked || self.in_flight {
            return;
        }
        if self.remaining() <= self.block_size / 2
            && let Some(target) = block_target(self.reserved_through, self.block_size)
            && let Err(error) = self.submit_refill(target, worker)
        {
            eprintln!("Could not queue ID reservation: {error}");
        }
    }

    /// A single block covers the largest request, including one waiting on prefetch.
    pub(crate) fn request_refill(&mut self, worker: &IdWorker) -> anyhow::Result<()> {
        if self.in_flight {
            return Ok(());
        }
        let target = block_target(self.reserved_through, self.block_size)
            .ok_or_else(|| anyhow::anyhow!("No IDs remain"))?;
        self.submit_refill(target, worker)
    }

    fn submit_refill(&mut self, target: u64, worker: &IdWorker) -> anyhow::Result<()> {
        if let Err(error) = worker.submit(target) {
            self.in_flight = false;
            self.prefetch_blocked = true;
            return Err(error);
        }
        self.in_flight = true;
        Ok(())
    }

    pub(crate) fn complete_refill(&mut self, result: Result<u64, String>) -> Result<(), String> {
        self.in_flight = false;
        match result {
            Ok(reserved) => {
                self.reserved_through = self.reserved_through.max(reserved);
                self.prefetch_blocked = false;
                Ok(())
            }
            Err(error) => {
                self.prefetch_blocked = true;
                Err(error)
            }
        }
    }
}

#[derive(Default)]
struct Pending {
    target: Option<u64>,
    closed: bool,
}

/// Dedicated background writer for `daemon-id.json` so durable ID refills
/// never run on the PTY owner thread or stall behind `execution.json` locks.
pub(crate) struct IdWorker {
    pending: Arc<(Mutex<Pending>, Condvar)>,
    completed: mpsc::Receiver<Result<u64, String>>,
    thread: Option<JoinHandle<()>>,
}

impl IdWorker {
    pub(crate) fn new(
        path: PathBuf,
        daemon: DaemonId,
        wake: gmux_platform::unix::ipc::Wake,
    ) -> Self {
        Self::with_reserve(wake, move |target| reserve_ids_at(&path, daemon, target))
    }

    fn with_reserve(
        wake: gmux_platform::unix::ipc::Wake,
        reserve: impl Fn(u64) -> anyhow::Result<u64> + Send + 'static,
    ) -> Self {
        let pending = Arc::new((Mutex::new(Pending::default()), Condvar::new()));
        let worker = pending.clone();
        let (sender, completed) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            loop {
                let target = {
                    let (lock, ready) = &*worker;
                    let mut state = lock.lock().unwrap();
                    while state.target.is_none() && !state.closed {
                        state = ready.wait(state).unwrap();
                    }
                    if state.closed {
                        break;
                    }
                    let Some(target) = state.target.take() else {
                        break;
                    };
                    target
                };
                let result = reserve(target).map_err(|error| error.to_string());
                if sender.send(result).is_err() {
                    break;
                }
                wake.notify();
            }
        });
        Self {
            pending,
            completed,
            thread: Some(thread),
        }
    }

    fn submit(&self, target: u64) -> anyhow::Result<()> {
        let (lock, ready) = &*self.pending;
        let mut state = lock.lock().unwrap();
        anyhow::ensure!(!state.closed, "ID reservation worker is closed");
        anyhow::ensure!(state.target.is_none(), "ID reservation already pending");
        state.target = Some(target);
        ready.notify_one();
        Ok(())
    }

    pub(crate) fn results(&self) -> impl Iterator<Item = Result<u64, String>> + '_ {
        self.completed.try_iter()
    }

    fn close(&self) {
        let (lock, ready) = &*self.pending;
        let mut state = lock.lock().unwrap();
        state.closed = true;
        state.target = None;
        ready.notify_one();
    }

    pub(crate) fn finish(&mut self) {
        self.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for IdWorker {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn test_directory() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "gmux-ids-test-{}-{}",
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
    fn identity_and_reservation_initialize_atomically_and_keep_one_id_under_contention() {
        let dir = test_directory();
        let path = dir.join(FILE_NAME);
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let path = path.clone();
                    scope.spawn(move || IdAllocator::open_at(path, 0, 8).unwrap().daemon_id())
                })
                .collect();
            let ids: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
            assert!(ids.iter().all(|id| *id == ids[0]));
            let saved = load_identity_at(&path).unwrap().unwrap();
            assert_eq!(saved.daemon, ids[0]);
            assert!(saved.reserved_through >= 8);
        });
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn open_skips_unused_reserved_ids_and_respects_restored_high_water() {
        let dir = test_directory();
        let path = dir.join(FILE_NAME);

        let mut first = IdAllocator::open_at(path.clone(), 0, 8).unwrap();
        let daemon = first.daemon_id();
        assert_eq!(
            load_identity_at(&path).unwrap().unwrap().reserved_through,
            8
        );
        assert!(matches!(first.allocate(2), AllocResult::Allocated(1)));
        assert!(matches!(first.allocate(2), AllocResult::Allocated(3)));
        drop(first);

        // Simulate crash before execution.json recorded (3, 4); restart skips 3..=8.
        let mut restarted = IdAllocator::open_at(path.clone(), 2, 8).unwrap();
        assert_eq!(restarted.daemon_id(), daemon);
        assert_eq!(
            load_identity_at(&path).unwrap().unwrap().reserved_through,
            16
        );
        assert!(matches!(restarted.allocate(2), AllocResult::Allocated(9)));
        drop(restarted);

        // Restored topology with IDs above daemon-id.json advances both memory and disk.
        let mut migrated = IdAllocator::open_at(path.clone(), 1000, 8).unwrap();
        assert_eq!(migrated.daemon_id(), daemon);
        assert_eq!(
            load_identity_at(&path).unwrap().unwrap().reserved_through,
            1008
        );
        assert!(matches!(migrated.allocate(2), AllocResult::Allocated(1001)));
        drop(migrated);

        // Deleting daemon-id.json yields a new daemon identity rather than reusing the old one.
        std::fs::remove_file(&path).unwrap();
        let replacement = IdAllocator::open_at(path.clone(), 0, 8).unwrap();
        assert_ne!(replacement.daemon_id(), daemon);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn old_writes_never_regress_and_busy_lock_fails_immediately() {
        let dir = test_directory();
        let path = dir.join(FILE_NAME);
        let daemon = IdAllocator::open_at(path.clone(), 0, 8)
            .unwrap()
            .daemon_id();

        assert_eq!(reserve_ids_at(&path, daemon, 200).unwrap(), 200);
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(reserve_ids_at(&path, daemon, 100).unwrap(), 200);
        assert_eq!(reserve_ids_at(&path, daemon, 200).unwrap(), 200);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(
            load_identity_at(&path).unwrap().unwrap().reserved_through,
            200
        );

        let wrong_daemon = gmux_platform::unix::identity::daemon_id().unwrap();
        assert!(reserve_ids_at(&path, wrong_daemon, 300).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);

        // Holding the cooperative lock fails runtime reservation without blocking.
        let mut worker = IdWorker::new(
            path.clone(),
            daemon,
            gmux_platform::unix::ipc::Wake::new().unwrap(),
        );
        storage::with_lock_at(&path, || {
            let err = reserve_ids_at(&path, daemon, 300).unwrap_err();
            assert!(err.to_string().contains("locked"), "{err}");
            worker.submit(300).unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            let result = loop {
                if let Some(item) = worker.results().next() {
                    break item;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "Worker blocked on lock"
                );
                std::thread::yield_now();
            };
            assert!(result.is_err());
            Ok(())
        })
        .unwrap();
        worker.finish();
        assert_eq!(
            load_identity_at(&path).unwrap().unwrap().reserved_through,
            200
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn invalid_and_out_of_range_identity_files_fail_without_modification() {
        let dir = test_directory();
        let path = dir.join(FILE_NAME);
        let daemon = gmux_platform::unix::identity::daemon_id().unwrap();

        for invalid in [
            "{broken".to_owned(),
            "null".to_owned(),
            format!("[\"{daemon}\", 64]"),
            format!("\"{daemon}\""),
            format!("{{\"daemon\": \"{daemon}\"}}"),
            format!(
                "{{\"daemon\": \"{daemon}\", \"reserved_through\": 1, \"reserved_through\": 2}}"
            ),
            format!(
                "{{\"daemon\": \"{daemon}\", \"reserved_through\": {}}}",
                u64::MAX
            ),
            format!("{{\"daemon\": \"{daemon}\", \"reserved_through\": 1, \"extra\": true}}"),
        ] {
            std::fs::write(&path, &invalid).unwrap();
            assert!(
                IdAllocator::open_at(path.clone(), 0, 8).is_err(),
                "{invalid}"
            );
            assert!(reserve_ids_at(&path, daemon, 10).is_err(), "{invalid}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), invalid);
        }

        // Missing file during runtime reservation must fail rather than mint a new identity.
        std::fs::remove_file(&path).unwrap();
        assert!(reserve_ids_at(&path, daemon, 10).is_err());
        assert!(!path.exists());

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn non_regular_identity_paths_fail_without_blocking_or_hanging_shutdown() {
        let dir = test_directory();
        let path = dir.join(FILE_NAME);
        let target = dir.join("target.json");
        let daemon = IdAllocator::open_at(target.clone(), 0, 8)
            .unwrap()
            .daemon_id();

        // Valid and broken symlinks are rejected without following them.
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(IdAllocator::open_at(path.clone(), 0, 8).is_err());
        assert!(reserve_ids_at(&path, daemon, 16).is_err());
        std::fs::remove_file(&path).unwrap();

        std::os::unix::fs::symlink(dir.join("missing.json"), &path).unwrap();
        assert!(IdAllocator::open_at(path.clone(), 0, 8).is_err());
        assert!(reserve_ids_at(&path, daemon, 16).is_err());
        std::fs::remove_file(&path).unwrap();

        // Directories are rejected via descriptor metadata.
        std::fs::create_dir(&path).unwrap();
        assert!(IdAllocator::open_at(path.clone(), 0, 8).is_err());
        assert!(reserve_ids_at(&path, daemon, 16).is_err());
        std::fs::remove_dir(&path).unwrap();

        // FIFOs fail immediately on open/fstat instead of blocking reads or worker shutdown.
        let c_path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        assert!(IdAllocator::open_at(path.clone(), 0, 8).is_err());
        assert!(reserve_ids_at(&path, daemon, 16).is_err());
        let mut worker = IdWorker::new(
            path.clone(),
            daemon,
            gmux_platform::unix::ipc::Wake::new().unwrap(),
        );
        worker.submit(16).unwrap();
        let result = worker
            .completed
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert!(result.is_err());
        worker.finish();

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn exhaustion_preserves_last_valid_id_and_allows_startup_at_limit() {
        let dir = test_directory();
        let path = dir.join(FILE_NAME);

        let mut allocator = IdAllocator::open_at(path.clone(), u64::MAX - 4, 8).unwrap();
        assert_eq!(
            load_identity_at(&path).unwrap().unwrap().reserved_through,
            u64::MAX - 1
        );
        assert!(matches!(allocator.allocate(2), AllocResult::Allocated(id) if id == u64::MAX - 3));
        assert!(matches!(allocator.allocate(2), AllocResult::Exhausted));
        assert!(matches!(allocator.allocate(1), AllocResult::Allocated(id) if id == u64::MAX - 1));
        assert!(matches!(allocator.allocate(1), AllocResult::Exhausted));
        drop(allocator);

        // Starting with u64::MAX - 1 already in use still succeeds so existing panes restore.
        let mut full = IdAllocator::open_at(path.clone(), u64::MAX - 1, 8).unwrap();
        assert!(matches!(full.allocate(1), AllocResult::Exhausted));
        assert!(matches!(full.allocate(2), AllocResult::Exhausted));

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn single_refill_handles_prefetch_failure_retry_and_close() {
        let (started, began) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let (seen, writes) = mpsc::channel();
        let fail_next = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let failing = fail_next.clone();
        let mut worker = IdWorker::with_reserve(
            gmux_platform::unix::ipc::Wake::new().unwrap(),
            move |target| {
                started.send(target).unwrap();
                gate.recv_timeout(Duration::from_secs(3)).unwrap();
                seen.send(target).unwrap();
                if failing.swap(false, std::sync::atomic::Ordering::AcqRel) {
                    anyhow::bail!("simulated disk failure");
                }
                Ok(target)
            },
        );
        let daemon = gmux_platform::unix::identity::daemon_id().unwrap();
        let mut allocator = IdAllocator::for_test(daemon, 32, 64);

        // Prefetch triggers once remaining IDs drop to half a block, and only one runs at a time.
        allocator.maybe_prefetch(&worker);
        assert_eq!(began.recv_timeout(Duration::from_secs(3)).unwrap(), 128);
        allocator.maybe_prefetch(&worker);
        allocator.request_refill(&worker).unwrap();
        release.send(()).unwrap();
        let result = worker
            .completed
            .recv_timeout(Duration::from_secs(3))
            .unwrap();
        assert!(allocator.complete_refill(result).is_err());
        assert_eq!(allocator.reserved_through, 64);

        // Background failure blocks automatic prefetch until a foreground refill succeeds.
        allocator.maybe_prefetch(&worker);
        assert!(began.try_recv().is_err());
        allocator.request_refill(&worker).unwrap();
        assert_eq!(began.recv_timeout(Duration::from_secs(3)).unwrap(), 128);
        release.send(()).unwrap();
        let result = worker
            .completed
            .recv_timeout(Duration::from_secs(3))
            .unwrap();
        assert!(allocator.complete_refill(result).is_ok());
        assert_eq!(allocator.reserved_through, 128);
        assert!(!allocator.prefetch_blocked);

        // Closing rejects subsequent refills while allowing an active one to finish.
        allocator = IdAllocator::for_test(daemon, 96, 128);
        allocator.maybe_prefetch(&worker);
        assert_eq!(began.recv_timeout(Duration::from_secs(3)).unwrap(), 192);
        worker.close();
        assert!(worker.submit(256).is_err());
        release.send(()).unwrap();
        worker.finish();
        assert_eq!(writes.try_iter().collect::<Vec<_>>(), vec![128, 128, 192]);
    }

    #[test]
    fn one_block_refill_satisfies_boundary_allocations_near_limit() {
        let daemon = gmux_platform::unix::identity::daemon_id().unwrap();
        let mut allocator = IdAllocator::for_test(daemon, MAX_ID - 2, MAX_ID - 1);
        assert!(matches!(allocator.allocate(2), AllocResult::NeedRefill));
        let (seen, writes) = mpsc::channel();
        let mut worker = IdWorker::with_reserve(
            gmux_platform::unix::ipc::Wake::new().unwrap(),
            move |target| {
                seen.send(target).unwrap();
                Ok(target)
            },
        );
        allocator.request_refill(&worker).unwrap();
        let result = worker
            .completed
            .recv_timeout(Duration::from_secs(3))
            .unwrap();
        assert!(allocator.complete_refill(result).is_ok());
        assert_eq!(writes.try_iter().collect::<Vec<_>>(), vec![MAX_ID]);
        assert!(matches!(
            allocator.allocate(2),
            AllocResult::Allocated(id) if id == MAX_ID - 1
        ));
        assert!(matches!(allocator.allocate(1), AllocResult::Exhausted));
        worker.finish();
    }
}
