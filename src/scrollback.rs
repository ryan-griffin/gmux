//! Optional, bounded Ghostty checkpoints owned by the daemon's saved layout.
use crate::persistence::SavedExecution;
use anyhow::Context;
use gmux_platform::unix::storage;
use std::{
    collections::{HashMap, HashSet},
    fs::OpenOptions,
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

pub(crate) const MAX_PANE_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const MAX_TOTAL_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const MAX_PANES: usize = 128;
const MAGIC: &[u8; 8] = b"GMUXSNP\0";
const FORMAT: u32 = 3;
const SOURCE: &str = env!("GMUX_GHOSTTY_REVISION");
const HEADER: usize = 8 + 4 + 40 + 8 + 8 + 2 + 2 + 4 + 4 + 4 + 4;

pub(crate) struct PaneCheckpoint {
    pub(crate) snapshot: Vec<u8>,
    pub(crate) pixel_size: (u16, u16),
    pub(crate) cell_size: (u32, u32),
    pub(crate) cell_subpixels: Option<[u32; 2]>,
}

pub(crate) struct Checkpoint {
    /// Until written, its checkpoint references mark the panes that may keep
    /// their previous checkpoint. Those also in `panes` keep it only if the new
    /// one cannot be saved.
    pub(crate) session: SavedExecution,
    pub(crate) panes: Vec<(u64, PaneCheckpoint)>,
    pub(crate) warnings: Vec<String>,
}
impl Checkpoint {
    pub(crate) fn new(
        session: SavedExecution,
        panes: Vec<(u64, PaneCheckpoint)>,
        warnings: Vec<String>,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            panes.len() <= MAX_PANES
                && panes
                    .iter()
                    .all(|(_, pane)| pane.snapshot.len() <= MAX_PANE_BYTES)
                && panes
                    .iter()
                    .map(|(_, pane)| pane.snapshot.len())
                    .sum::<usize>()
                    <= MAX_TOTAL_BYTES,
            "Checkpoint exceeds aggregate budget"
        );
        Ok(Self {
            session,
            panes,
            warnings,
        })
    }

    // Called only by the ordered disk worker. Layout publication is the commit
    // point. A crash before it leaves the previous layout and snapshots usable.
    pub(crate) fn write(self) -> anyhow::Result<Option<String>> {
        storage::with_state_lock("execution.json", |path| {
            self.write_locked(path, &directory(), write_pane)
        })
    }

    fn write_locked(
        mut self,
        path: &Path,
        directory: &Path,
        mut write_snapshot: impl FnMut(&Path, u64, &PaneCheckpoint) -> anyhow::Result<()>,
    ) -> anyhow::Result<Option<String>> {
        use std::os::unix::fs::DirBuilderExt;
        // Reclaim interrupted publications before adding another generation.
        // A damaged layout must still remain untouched, as for normal saves.
        let committed: SavedExecution = storage::load_at(path)?;
        // Use the names on disk. An earlier attempt may have published its layout
        // before failing, and pruning keeps only those files.
        let mut previous = committed.scrollback.clone();
        previous.retain(|id, _| self.session.scrollback.contains_key(id));
        self.session.scrollback.clear();
        let ready = prune_at(&committed, directory).and_then(|()| {
            if !directory.is_dir() {
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(directory)?;
                // A layout saved through a symlink does not sync this parent.
                storage::sync_parent_dir(directory)?;
            }
            // Generation names and all filesystem work belong to this worker.
            if !self.panes.is_empty() {
                let mut random = [0u8; 16];
                std::fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
                let token = random
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>();
                self.session.scrollback = self
                    .panes
                    .iter()
                    .map(|(id, _)| (*id, format!("{id}-{token}.snapshot")))
                    .collect();
            }
            Ok(())
        });
        let directory_failed = ready.is_err();
        if let Err(error) = ready {
            self.session.scrollback = std::mem::take(&mut previous);
            self.warnings.push(format!("Scrollback directory: {error}"));
            self.panes.clear();
        }
        let mut keep: Vec<_> = self
            .session
            .tabs
            .iter()
            .flat_map(|tab| tab.layout.ids())
            .filter(|id| {
                previous.contains_key(id) && !self.panes.iter().any(|(pane, _)| pane == id)
            })
            .collect();
        let mut written = Vec::new();
        let mut failed = Vec::new();
        for (id, pane) in self.panes {
            let target = directory.join(&self.session.scrollback[&id]);
            if write_snapshot(&target, id, &pane).is_ok() {
                written.push(pane.snapshot.len());
            } else {
                failed.push((target, id, pane));
            }
        }
        for (target, id, pane) in failed {
            if let Err(error) = write_snapshot(&target, id, &pane) {
                self.session.scrollback.remove(&id);
                self.warnings.push(format!("Pane {id}: {error}"));
                keep.push(id);
            } else {
                written.push(pane.snapshot.len());
            }
        }
        if !written.is_empty() {
            std::fs::File::open(directory)?.sync_all()?;
        }
        // Older checkpoints must not take restore budget from the new ones.
        let mut remaining = MAX_TOTAL_BYTES - written.iter().sum::<usize>();
        for id in keep {
            let Some(name) = previous.remove(&id) else {
                continue;
            };
            let size = saved_len(&directory.join(&name)).unwrap_or(0);
            if size <= remaining {
                remaining -= size;
                self.session.scrollback.insert(id, name);
            } else {
                self.warnings.push(format!(
                    "Pane {id}: Earlier checkpoint omitted: checkpoint byte budget reached"
                ));
            }
        }
        storage::save_locked_at(path, &self.session)?;
        if let Err(error) = prune_at(&self.session, directory) {
            self.warnings.push(format!("Checkpoint cleanup: {error}"));
        }
        anyhow::ensure!(!directory_failed, "{}", self.warnings.join("; "));
        Ok((!self.warnings.is_empty()).then(|| self.warnings.join("; ")))
    }
}

pub(crate) struct Refresh {
    pub(crate) references: HashMap<u64, String>,
    pub(crate) panes: HashMap<u64, PaneCheckpoint>,
    /// Panes with an unread checkpoint, and whether it may still be restored.
    /// It is kept only if the refreshed ones leave room for it.
    pub(crate) unread: Vec<(u64, bool)>,
}

impl Refresh {
    // Keep references valid for layout saves queued during the settings update.
    pub(crate) fn write(self) -> anyhow::Result<()> {
        storage::with_state_lock("execution.json", |path| {
            self.write_locked(path, &directory())
        })
    }

    fn write_locked(mut self, path: &Path, directory: &Path) -> anyhow::Result<()> {
        let mut committed: SavedExecution = storage::load_at(path)?;
        let mut remaining = MAX_TOTAL_BYTES;
        let mut writes = Vec::new();
        // Only checkpoints accepted at startup belong to the live layout.
        for (id, name) in self.references {
            anyhow::ensure!(
                owned_name(&name) == Some(id) && committed.scrollback.get(&id) == Some(&name),
                "Saved checkpoint reference changed or missing for pane {id}"
            );
            let target = directory.join(name);
            let old_size = saved_len(&target)?;
            let size = if let Some(pane) = self.panes.remove(&id) {
                let size = pane.snapshot.len();
                writes.push((size > old_size, target, id, pane));
                size
            } else {
                old_size
            };
            remaining = remaining
                .checked_sub(size)
                .context("Checkpoint exceeds aggregate budget")?;
        }
        anyhow::ensure!(self.panes.is_empty(), "Missing checkpoint references");
        let (kept, discarded): (Vec<_>, Vec<_>) = self.unread.iter().partition(|pane| pane.1);
        let ids = |panes: Vec<(u64, bool)>| panes.into_iter().map(|(id, _)| id).collect::<Vec<_>>();
        if !writes.is_empty() {
            // Older checkpoints must not take restore budget from the new ones.
            let mut omitted = ids(kept);
            omitted.sort_unstable();
            omitted.retain(|id| {
                let size = committed
                    .scrollback
                    .get(id)
                    .map_or(0, |name| saved_len(&directory.join(name)).unwrap_or(0));
                let fits = size <= remaining;
                if fits {
                    remaining -= size;
                } else {
                    eprintln!(
                        "Pane {id}: Unread checkpoint discarded: checkpoint byte budget reached"
                    );
                }
                !fits
            });
            discard(&mut committed, &omitted, path, directory)?;
            // Shrink first so even an interrupted refresh fits the restore budget.
            writes.sort_unstable_by_key(|write| write.0);
            for (_, target, id, pane) in writes {
                write_pane(&target, id, &pane)?;
            }
            std::fs::File::open(directory)?.sync_all()?;
        }
        discard(&mut committed, &ids(discarded), path, directory)
    }
}

fn discard(
    committed: &mut SavedExecution,
    panes: &[u64],
    path: &Path,
    directory: &Path,
) -> anyhow::Result<()> {
    let saved = committed.scrollback.len();
    committed.scrollback.retain(|id, _| !panes.contains(id));
    // A missing layout has nothing to discard and must not be replaced.
    if committed.scrollback.len() < saved {
        storage::save_locked_at(path, committed)?;
        // The directory may still be inaccessible. Later saves retry this.
        let _ = prune_at(committed, directory);
    }
    Ok(())
}

/// Payload bytes a saved checkpoint can use at restore. Files that restore
/// would reject use none.
fn saved_len(path: &Path) -> std::io::Result<usize> {
    match path.symlink_metadata() {
        Ok(meta) if meta.is_file() && meta.len() <= (HEADER + MAX_PANE_BYTES) as u64 => {
            Ok((meta.len() as usize).saturating_sub(HEADER))
        }
        Ok(_) => Ok(0),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error),
    }
}

fn write_pane(path: &Path, id: u64, pane: &PaneCheckpoint) -> anyhow::Result<()> {
    storage::atomic_write_file_at(
        path,
        |writer| {
            writer.write_all(&header(id, pane)?)?;
            writer.write_all(&pane.snapshot)?;
            Ok(())
        },
        || Ok(()),
    )
}

fn header(id: u64, pane: &PaneCheckpoint) -> anyhow::Result<[u8; HEADER]> {
    let len = pane.snapshot.len();
    anyhow::ensure!(len <= MAX_PANE_BYTES, "Snapshot exceeds 8 MiB");
    let mut header = [0u8; HEADER];
    header[..8].copy_from_slice(MAGIC);
    header[8..12].copy_from_slice(&FORMAT.to_le_bytes());
    header[12..52].copy_from_slice(SOURCE.as_bytes());
    header[52..60].copy_from_slice(&id.to_le_bytes());
    header[60..68].copy_from_slice(&(len as u64).to_le_bytes());
    header[68..70].copy_from_slice(&pane.pixel_size.0.to_le_bytes());
    header[70..72].copy_from_slice(&pane.pixel_size.1.to_le_bytes());
    header[72..76].copy_from_slice(&pane.cell_size.0.to_le_bytes());
    header[76..80].copy_from_slice(&pane.cell_size.1.to_le_bytes());
    let [width, height] = pane.cell_subpixels.unwrap_or_default();
    header[80..84].copy_from_slice(&width.to_le_bytes());
    header[84..88].copy_from_slice(&height.to_le_bytes());
    Ok(header)
}
fn payload_len(id: u64, header: &[u8], max_bytes: usize) -> anyhow::Result<usize> {
    anyhow::ensure!(header.len() == HEADER, "Truncated snapshot header");
    anyhow::ensure!(&header[..8] == MAGIC, "Invalid snapshot magic");
    anyhow::ensure!(
        u32::from_le_bytes(header[8..12].try_into()?) == FORMAT,
        "Incompatible Gmux snapshot format"
    );
    // Ghostty's format version 1 can change without a version bump. Only the
    // exact build pin is accepted, even when its own envelope version matches.
    anyhow::ensure!(
        &header[12..52] == SOURCE.as_bytes(),
        "Incompatible Ghostty source revision"
    );
    anyhow::ensure!(
        u64::from_le_bytes(header[52..60].try_into()?) == id,
        "Snapshot belongs to another pane"
    );
    let len = u64::from_le_bytes(header[60..68].try_into()?);
    anyhow::ensure!(
        len <= MAX_PANE_BYTES.min(max_bytes) as u64,
        "Snapshot exceeds restore byte budget"
    );
    Ok(len as usize)
}
fn owned_name(name: &str) -> Option<u64> {
    let (id, token) = name.strip_suffix(".snapshot")?.split_once('-')?;
    let id: u64 = id.parse().ok()?;
    (id > 0 && token.len() == 32 && token.bytes().all(|b| b.is_ascii_hexdigit())).then_some(id)
}

/// Checkpoints stay here even if the layout is a symlink to another directory.
fn directory() -> std::path::PathBuf {
    storage::config_dir().join("scrollback")
}

pub(crate) fn load(id: u64, name: &str, max_bytes: usize) -> anyhow::Result<PaneCheckpoint> {
    let path = directory().join(name);
    load_at(id, name, &path, max_bytes).with_context(|| {
        format!(
            "Could not load terminal checkpoint for pane {id} from {}",
            storage::diagnostic_path(&path).display()
        )
    })
}
/// Whether a failed load may succeed later. Missing, damaged and incompatible
/// checkpoints cannot recover by themselves.
pub(crate) fn may_recover(error: &anyhow::Error) -> bool {
    use std::io::ErrorKind;
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| match error.kind() {
            ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::UnexpectedEof => false,
            // The checkpoint path is a symlink or a socket.
            _ => !matches!(error.raw_os_error(), Some(libc::ELOOP | libc::ENXIO)),
        })
}
fn load_at(id: u64, name: &str, path: &Path, max_bytes: usize) -> anyhow::Result<PaneCheckpoint> {
    anyhow::ensure!(owned_name(name) == Some(id), "Invalid snapshot reference");
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    anyhow::ensure!(
        metadata.is_file() && metadata.len() <= (HEADER + MAX_PANE_BYTES) as u64,
        "Invalid snapshot file size or type"
    );
    let mut header = [0u8; HEADER];
    file.read_exact(&mut header)?;
    let len = payload_len(id, &header, max_bytes)?;
    anyhow::ensure!(
        metadata.len() == (HEADER + len) as u64,
        "Truncated snapshot or trailing bytes"
    );
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len)?;
    bytes.resize(len, 0);
    file.read_exact(&mut bytes)?;
    anyhow::ensure!(file.read(&mut [0])? == 0, "Trailing snapshot bytes");
    let cell_subpixels = [
        u32::from_le_bytes(header[80..84].try_into()?),
        u32::from_le_bytes(header[84..88].try_into()?),
    ];
    Ok(PaneCheckpoint {
        snapshot: bytes,
        pixel_size: (
            u16::from_le_bytes(header[68..70].try_into()?),
            u16::from_le_bytes(header[70..72].try_into()?),
        ),
        cell_size: (
            u32::from_le_bytes(header[72..76].try_into()?),
            u32::from_le_bytes(header[76..80].try_into()?),
        ),
        cell_subpixels: (!cell_subpixels.contains(&0)).then_some(cell_subpixels),
    })
}

pub(crate) fn save_execution(mut session: SavedExecution) -> anyhow::Result<()> {
    storage::with_state_lock("execution.json", |path| {
        if path.exists() {
            // Only checkpoints add references. A settings update may have removed
            // one after this layout was queued.
            let committed: SavedExecution = storage::load_at(path)?;
            session
                .scrollback
                .retain(|id, name| committed.scrollback.get(id) == Some(name));
        }
        storage::save_locked_at(path, &session)?;
        prune_at(&session, &directory())
    })
}

pub(crate) fn prune_committed() -> anyhow::Result<()> {
    storage::with_state_lock("execution.json", |path| {
        let session = storage::load_at(path)?;
        prune_at(&session, &directory())
    })
}
fn prune_at(session: &SavedExecution, directory: &Path) -> anyhow::Result<()> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let panes: HashSet<_> = session
        .tabs
        .iter()
        .flat_map(|tab| tab.layout.ids())
        .collect();
    let keep: HashSet<_> = session
        .scrollback
        .iter()
        .filter(|(id, _)| panes.contains(id))
        .map(|(_, name)| name.as_str())
        .collect();
    let mut changed = false;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if (owned_name(name).is_some() && !keep.contains(name)) || temporary_name(name) {
            std::fs::remove_file(entry.path())?;
            changed = true;
        }
    }
    if changed {
        std::fs::File::open(directory)?.sync_all()?;
    }
    Ok(())
}

fn temporary_name(name: &str) -> bool {
    let Some((snapshot, suffix)) = name
        .strip_prefix('.')
        .and_then(|name| name.strip_suffix(".tmp"))
        .and_then(|name| name.split_once(".snapshot."))
    else {
        return false;
    };
    let Some((pid, next)) = suffix.split_once('-') else {
        return false;
    };
    owned_name(&format!("{snapshot}.snapshot")).is_some()
        && pid.parse::<u32>().is_ok()
        && next.parse::<u64>().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_directory;
    use gmux_protocol::model::{ExecutionTab, PaneTree};

    fn saved_pane() -> SavedExecution {
        SavedExecution {
            tabs: vec![ExecutionTab {
                id: 1,
                created_at: 1,
                layout: PaneTree::Pane(2),
                name: String::new(),
                custom_name: false,
                directories: HashMap::new(),
            }],
            ..SavedExecution::default()
        }
    }

    fn test_checkpoint(snapshot: Vec<u8>) -> PaneCheckpoint {
        PaneCheckpoint {
            snapshot,
            pixel_size: (341, 205),
            cell_size: (120_000_000, 400_000_000),
            cell_subpixels: Some([819_200, 1_064_960]),
        }
    }

    #[test]
    fn concurrent_checkpoints_keep_committed_history_and_preserve_damaged_layouts() {
        let directory = test_directory();
        let path = directory.join("execution.json");
        let cache = directory.join("scrollback");
        std::thread::scope(|scope| {
            for writer in 0..4 {
                let path = &path;
                let cache = &cache;
                scope.spawn(move || {
                    for _ in 0..8 {
                        let checkpoint = Checkpoint::new(
                            saved_pane(),
                            vec![(2, test_checkpoint(vec![writer]))],
                            vec![],
                        )
                        .unwrap();
                        storage::with_lock_at(path, || {
                            checkpoint.write_locked(path, cache, write_pane)
                        })
                        .unwrap();
                        storage::with_lock_at(path, || {
                            let committed: SavedExecution = storage::load_at(path)?;
                            prune_at(&committed, cache)?;
                            let name = &committed.scrollback[&2];
                            let pane = load_at(2, name, &cache.join(name), MAX_PANE_BYTES)?;
                            assert!(pane.snapshot.len() == 1 && pane.snapshot[0] < 4);
                            assert_eq!(pane.pixel_size, (341, 205));
                            assert_eq!(pane.cell_size, (120_000_000, 400_000_000));
                            assert_eq!(pane.cell_subpixels, Some([819_200, 1_064_960]));
                            Ok(())
                        })
                        .unwrap();
                    }
                });
            }
        });
        assert_eq!(std::fs::read_dir(&cache).unwrap().count(), 1);
        std::fs::write(&path, b"{damaged layout").unwrap();
        let checkpoint =
            Checkpoint::new(saved_pane(), vec![(2, test_checkpoint(vec![]))], vec![]).unwrap();
        assert!(
            storage::with_lock_at(&path, || checkpoint.write_locked(&path, &cache, write_pane))
                .is_err()
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"{damaged layout");
        assert_eq!(std::fs::read_dir(&cache).unwrap().count(), 1);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn checkpoint_storage_failure_preserves_layout_and_reports_failure() {
        let directory = test_directory();
        let path = directory.join("execution.json");
        let cache = directory.join("scrollback");
        std::fs::write(&cache, b"unavailable").unwrap();
        let checkpoint = || {
            Checkpoint::new(
                saved_pane(),
                vec![(2, test_checkpoint(b"payload".to_vec()))],
                vec![],
            )
            .unwrap()
        };

        assert!(
            storage::with_lock_at(&path, || checkpoint()
                .write_locked(&path, &cache, write_pane))
            .is_err()
        );
        let saved: SavedExecution = storage::load_at(&path).unwrap();
        assert_eq!(saved.tabs[0].layout.ids(), [2]);
        assert!(saved.scrollback.is_empty());

        std::fs::remove_file(&cache).unwrap();
        storage::with_lock_at(&path, || {
            checkpoint().write_locked(&path, &cache, write_pane)
        })
        .unwrap();
        let saved: SavedExecution = storage::load_at(&path).unwrap();
        let name = &saved.scrollback[&2];
        let pane = load_at(2, name, &cache.join(name), MAX_PANE_BYTES).unwrap();
        assert_eq!(pane.snapshot, b"payload");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn checkpoint_retries_only_failed_panes_and_publishes_successes() {
        let directory = test_directory();
        let path = directory.join("execution.json");
        let cache = directory.join("scrollback");
        let mut session = saved_pane();
        for id in [3, 4] {
            session.tabs.push(ExecutionTab {
                id: id + 10,
                layout: PaneTree::Pane(id),
                ..session.tabs[0].clone()
            });
        }
        let checkpoint = Checkpoint::new(
            session,
            [2, 3, 4]
                .into_iter()
                .map(|id| (id, test_checkpoint(vec![id as u8])))
                .collect(),
            vec![],
        )
        .unwrap();
        let mut attempts = Vec::new();
        let warning = storage::with_lock_at(&path, || {
            checkpoint.write_locked(&path, &cache, |target, id, pane| {
                let retry = attempts.contains(&id);
                attempts.push(id);
                if id == 4 || (id == 3 && !retry) {
                    anyhow::bail!("write failed");
                }
                write_pane(target, id, pane)
            })
        })
        .unwrap();
        assert_eq!(attempts, [2, 3, 4, 3, 4]);
        assert_eq!(warning.as_deref(), Some("Pane 4: write failed"));
        let saved: SavedExecution = storage::load_at(&path).unwrap();
        assert_eq!(saved.scrollback.len(), 2);
        for id in [2, 3] {
            let name = &saved.scrollback[&id];
            let pane = load_at(id, name, &cache.join(name), MAX_PANE_BYTES).unwrap();
            assert_eq!(pane.snapshot, [id as u8]);
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn failed_writes_keep_previous_checkpoints_only_for_permitted_panes() {
        let directory = test_directory();
        let path = directory.join("execution.json");
        let cache = directory.join("scrollback");
        let write = |ids: &[u64], keep: &[u64], payload: &[u8], fail: &[u64]| {
            let saved: SavedExecution = storage::load_at(&path).unwrap();
            let mut session = saved_pane();
            session.tabs = ids
                .iter()
                .map(|&id| ExecutionTab {
                    id: id + 10,
                    layout: PaneTree::Pane(id),
                    ..session.tabs[0].clone()
                })
                .collect();
            session.scrollback = saved.scrollback;
            session.scrollback.retain(|id, _| keep.contains(id));
            let panes = ids
                .iter()
                .map(|&id| (id, test_checkpoint(payload.to_vec())))
                .collect();
            let checkpoint = Checkpoint::new(session, panes, vec![]).unwrap();
            storage::with_lock_at(&path, || {
                checkpoint.write_locked(&path, &cache, |target, id, pane| {
                    anyhow::ensure!(!fail.contains(&id), "write failed");
                    write_pane(target, id, pane)
                })
            })
        };
        // What the next startup restores after its own cleanup.
        let restored = || {
            let saved: SavedExecution = storage::load_at(&path).unwrap();
            prune_at(&saved, &cache).unwrap();
            assert_eq!(
                std::fs::read_dir(&cache).unwrap().count(),
                saved.scrollback.len()
            );
            let mut panes = saved
                .scrollback
                .iter()
                .map(|(&id, name)| {
                    let pane = load_at(id, name, &cache.join(name), MAX_PANE_BYTES).unwrap();
                    (id, pane.snapshot)
                })
                .collect::<Vec<_>>();
            panes.sort_unstable();
            panes
        };
        let first = || b"first".to_vec();
        let second = || b"second".to_vec();

        assert!(write(&[2, 3, 4, 5], &[], b"first", &[]).unwrap().is_none());
        // Pane 3 discarded its history and pane 5 was closed.
        let warning = write(&[2, 3, 4], &[2, 4], b"second", &[2, 3]).unwrap();
        assert_eq!(
            warning.as_deref(),
            Some("Pane 2: write failed; Pane 3: write failed")
        );
        assert_eq!(restored(), [(2, first()), (4, second())]);

        // Pane 2 could not be read at startup and has nothing new to save.
        let saved: SavedExecution = storage::load_at(&path).unwrap();
        let warning = storage::with_lock_at(&path, || {
            Checkpoint::new(saved, vec![(4, test_checkpoint(second()))], vec![])
                .unwrap()
                .write_locked(&path, &cache, write_pane)
        })
        .unwrap();
        assert!(warning.is_none());
        assert_eq!(restored(), [(2, first()), (4, second())]);

        // A file in place of the directory cannot be listed, even by root.
        let hidden = directory.join("hidden");
        std::fs::rename(&cache, &hidden).unwrap();
        std::fs::write(&cache, b"unavailable").unwrap();
        assert!(write(&[2, 4], &[2], b"third", &[]).is_err());
        std::fs::remove_file(&cache).unwrap();
        std::fs::rename(&hidden, &cache).unwrap();
        assert_eq!(restored(), [(2, first())]);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn refreshed_checkpoints_take_budget_before_unread_ones() {
        let directory = test_directory();
        let path = directory.join("execution.json");
        let cache = directory.join("scrollback");
        std::fs::create_dir(&cache).unwrap();
        let mut session = saved_pane();
        let tab = session.tabs[0].clone();
        session.tabs.clear();
        // Panes 8 and 9 are unread. Growing pane 7 leaves room for only one.
        for id in 1..=9 {
            session.tabs.push(ExecutionTab {
                id: id + 10,
                layout: PaneTree::Pane(id),
                ..tab.clone()
            });
            let name = format!("{id}-{}.snapshot", "a".repeat(32));
            let len = if id == 7 { 1 } else { MAX_PANE_BYTES };
            let file = std::fs::File::create(cache.join(&name)).unwrap();
            file.set_len((HEADER + len) as u64).unwrap();
            session.scrollback.insert(id, name);
        }
        storage::with_lock_at(&path, || storage::save_locked_at(&path, &session)).unwrap();
        let mut references = session.scrollback.clone();
        references.retain(|id, _| *id <= 7);
        let refresh = Refresh {
            references,
            panes: [(7, test_checkpoint(vec![7; MAX_PANE_BYTES]))].into(),
            unread: vec![(9, true), (8, true)],
        };
        storage::with_lock_at(&path, || refresh.write_locked(&path, &cache)).unwrap();
        let saved: SavedExecution = storage::load_at(&path).unwrap();
        let dropped = session.scrollback.remove(&9).unwrap();
        assert_eq!(saved.scrollback, session.scrollback);
        assert!(!cache.join(dropped).exists());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn snapshot_envelopes_reject_incompatible_sources_ownership_and_lengths() {
        let directory = test_directory();
        let name = format!("2-{}.snapshot", "a".repeat(32));
        let path = directory.join(&name);
        let pane = test_checkpoint(b"payload".to_vec());
        let mut file = header(2, &pane).unwrap().to_vec();
        file.extend_from_slice(&pane.snapshot);
        let load = |file: &[u8]| {
            std::fs::write(&path, file).unwrap();
            load_at(2, &name, &path, MAX_PANE_BYTES)
        };
        assert_eq!(load(&file).unwrap().snapshot, b"payload");
        for offset in [0, 8, 12, 52, 60] {
            let mut changed = file.clone();
            changed[offset] ^= 1;
            assert!(!may_recover(&load(&changed).err().unwrap()));
        }
        for len in [0, 1, HEADER - 1, file.len() - 1] {
            assert!(!may_recover(&load(&file[..len]).err().unwrap()));
        }
        let mut trailing = file;
        trailing.push(0);
        assert!(!may_recover(&load(&trailing).err().unwrap()));
        std::fs::remove_file(&path).unwrap();
        let load = |path: &Path| load_at(2, &name, path, MAX_PANE_BYTES).err().unwrap();
        assert!(!may_recover(&load(&path)));
        std::os::unix::fs::symlink("elsewhere", &path).unwrap();
        assert!(!may_recover(&load(&path)));
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"").unwrap();
        assert!(!may_recover(&load(&path.join("child"))));
        // Permission checks do not apply to root, so build the errors directly.
        for code in [libc::EACCES, libc::EIO, libc::ESTALE, libc::EMFILE] {
            let error = anyhow::Error::from(std::io::Error::from_raw_os_error(code));
            assert!(may_recover(&error.context("load")));
        }
        assert!(header(2, &test_checkpoint(vec![0; MAX_PANE_BYTES + 1])).is_err());
        assert!(
            Checkpoint::new(
                SavedExecution::default(),
                (1..=MAX_PANES as u64 + 1)
                    .map(|id| (id, test_checkpoint(vec![])))
                    .collect(),
                vec![]
            )
            .is_err()
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn cleanup_removes_deleted_panes_and_orphans_without_following_references() {
        let directory = test_directory();
        let live = format!("2-{}.snapshot", "a".repeat(32));
        let deleted = format!("3-{}.snapshot", "b".repeat(32));
        let orphan = format!("4-{}.snapshot", "c".repeat(32));
        let temporary = format!(".{orphan}.123-0.tmp");
        let pane = test_checkpoint(b"payload".to_vec());
        let mut file = header(2, &pane).unwrap().to_vec();
        file.extend_from_slice(&pane.snapshot);
        for name in [&live, &deleted, &orphan] {
            std::fs::write(directory.join(name), &file).unwrap();
        }
        std::fs::write(directory.join("unrelated"), b"keep").unwrap();
        std::fs::write(directory.join(&temporary), b"incomplete write").unwrap();
        let session = SavedExecution {
            scrollback: HashMap::from([(2, live.clone()), (3, deleted.clone())]),
            ..saved_pane()
        };
        prune_at(&session, &directory).unwrap();
        assert!(directory.join(&live).exists());
        assert!(!directory.join(deleted).exists() && !directory.join(orphan).exists());
        assert!(directory.join("unrelated").exists());
        assert!(!directory.join(temporary).exists());
        assert_eq!(
            load_at(2, &live, &directory.join(&live), MAX_PANE_BYTES)
                .unwrap()
                .snapshot,
            b"payload"
        );
        assert!(load_at(2, &live, &directory.join(&live), 3).is_err());
        assert!(
            load_at(
                2,
                "../../execution.json",
                &directory.join(&live),
                MAX_PANE_BYTES
            )
            .is_err()
        );
        std::os::unix::fs::symlink("unrelated", directory.join("link")).unwrap();
        assert!(load_at(2, &live, &directory.join("link"), MAX_PANE_BYTES).is_err());
        OpenOptions::new()
            .write(true)
            .open(directory.join(&live))
            .unwrap()
            .set_len((HEADER + MAX_PANE_BYTES + 1) as u64)
            .unwrap();
        assert!(load_at(2, &live, &directory.join(&live), MAX_PANE_BYTES).is_err());
        std::fs::remove_dir_all(directory).unwrap();
    }
}
