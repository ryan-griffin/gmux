//! Ordered disk writes outside the daemon's PTY owner thread.
use crate::scrollback::{Checkpoint, Refresh};
use gmux_platform::unix::storage;
use std::{
    cell::Cell,
    collections::VecDeque,
    sync::{Arc, Condvar, Mutex, mpsc},
    thread::JoinHandle,
};

mod execution;
mod ids;
pub(crate) use execution::SavedExecution;
pub(crate) use ids::{AllocResult, IdAllocator, IdWorker};
pub(crate) enum Save {
    Execution(SavedExecution),
    Settings(gmux_protocol::retention::ScrollbackLimits, Option<Refresh>),
    Refresh(Refresh),
    Checkpoint(Checkpoint),
    Prune,
}
pub(crate) type SaveResult = Result<Option<String>, String>;

impl Save {
    fn write(self) -> anyhow::Result<Option<String>> {
        match self {
            Self::Settings(value, refresh) => {
                storage::with_state_lock("daemon-settings.json", |path| {
                    storage::save_prepared_locked_at(path, &value, || {
                        refresh.map_or(Ok(()), Refresh::write)
                    })
                })
            }
            Self::Refresh(refresh) => refresh.write(),
            Self::Execution(value) => crate::scrollback::save_execution(&value),
            Self::Checkpoint(value) => return value.write(),
            Self::Prune => crate::scrollback::prune_committed(),
        }?;
        Ok(None)
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SaveMode {
    Explicit,
    Automatic,
}

struct Job {
    id: u64,
    save: Save,
    mode: SaveMode,
}
#[derive(Default)]
struct Jobs {
    queue: VecDeque<Job>,
    closed: bool,
}
pub(crate) struct Worker {
    jobs: Arc<(Mutex<Jobs>, Condvar)>,
    completed: mpsc::Receiver<(u64, SaveResult)>,
    next: Cell<u64>,
    thread: Option<JoinHandle<()>>,
}
impl Worker {
    pub(crate) fn new(wake: gmux_platform::unix::ipc::Wake) -> Self {
        Self::with_save(wake, Save::write)
    }
    pub(crate) fn with_save(
        wake: gmux_platform::unix::ipc::Wake,
        save: impl Fn(Save) -> anyhow::Result<Option<String>> + Send + 'static,
    ) -> Self {
        let jobs = Arc::new((Mutex::new(Jobs::default()), Condvar::new()));
        let worker = jobs.clone();
        let (sender, completed) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            loop {
                let job = {
                    let (lock, ready) = &*worker;
                    let mut jobs = lock.lock().unwrap();
                    while jobs.queue.is_empty() && !jobs.closed {
                        jobs = ready.wait(jobs).unwrap();
                    }
                    let Some(job) = jobs.queue.pop_front() else {
                        break;
                    };
                    job
                };
                let result = save(job.save).map_err(|error| error.to_string());
                if sender.send((job.id, result)).is_err() {
                    break;
                }
                wake.notify();
            }
        });
        Self {
            jobs,
            completed,
            next: Cell::new(1),
            thread: Some(thread),
        }
    }
    pub(crate) fn submit(&self, save: Save, mode: SaveMode) -> anyhow::Result<u64> {
        let (lock, ready) = &*self.jobs;
        let mut jobs = lock.lock().unwrap();
        anyhow::ensure!(!jobs.closed, "Persistence worker is closed");
        if mode == SaveMode::Automatic
            && let Some(last) = jobs.queue.back_mut()
            && last.mode == SaveMode::Automatic
            && std::mem::discriminant(&last.save) == std::mem::discriminant(&save)
        {
            last.save = save;
            return Ok(last.id);
        }
        anyhow::ensure!(jobs.queue.len() < 32, "Persistence queue is full");
        let id = self.next.get();
        self.next.set(
            id.checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("No save IDs remain"))?,
        );
        jobs.queue.push_back(Job { id, save, mode });
        ready.notify_one();
        Ok(id)
    }
    pub(crate) fn results(&self) -> impl Iterator<Item = (u64, SaveResult)> + '_ {
        self.completed.try_iter()
    }
    pub(crate) fn finish(&mut self) {
        let (lock, ready) = &*self.jobs;
        lock.lock().unwrap().closed = true;
        ready.notify_one();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn saved_execution_preserves_disk_fields_and_projects_only_client_topology() {
        use gmux_protocol::model::ExecutionSnapshot;
        use serde_json::json;

        // A disk record with a committed checkpoint; ID reservations live separately.
        let disk = json!({
            "scrollback": {"2": "2-0123456789abcdef0123456789abcdef.snapshot"},
            "tabs": [{
                "id": 1, "created_at": 10, "name": "Build", "custom_name": true,
                "layout": {"Split": {"vertical": true, "first": {"Pane": 2}, "second": {"Pane": 3}}},
                "directories": {"2": "/srv/project", "3": "/tmp"}
            }]
        });
        let saved: SavedExecution = serde_json::from_value(disk.clone()).unwrap();
        assert_eq!(serde_json::to_value(&saved).unwrap(), disk);
        let snapshot = serde_json::to_value(saved.snapshot()).unwrap();
        assert_eq!(snapshot, json!({"tabs": disk["tabs"]}));
        assert!(serde_json::from_value::<ExecutionSnapshot>(disk.clone()).is_err());
        assert!(serde_json::from_value::<SavedExecution>(snapshot.clone()).is_err());
        let decoded: ExecutionSnapshot = serde_json::from_value(snapshot.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), snapshot);
        // Projection cannot mutate checkpoint ownership.
        assert_eq!(serde_json::to_value(saved).unwrap(), disk);
    }

    #[test]
    fn slow_saves_leave_the_caller_free_and_coalesce_only_automatic_snapshots() {
        let (started, began) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let (seen, writes) = mpsc::channel();
        let mut worker = Worker::with_save(
            gmux_platform::unix::ipc::Wake::new().unwrap(),
            move |save| {
                match save {
                    Save::Execution(value) => {
                        let id = value.tabs[0].id;
                        if id == 1 {
                            started.send(()).unwrap();
                            gate.recv_timeout(Duration::from_secs(3)).unwrap();
                        }
                        seen.send(id).unwrap();
                    }
                    Save::Prune => seen.send(6).unwrap(),
                    _ => panic!("Expected execution"),
                }
                Ok(None)
            },
        );
        let session = |id| {
            Save::Execution(SavedExecution {
                tabs: vec![gmux_protocol::model::ExecutionTab {
                    id,
                    created_at: id,
                    name: String::new(),
                    custom_name: false,
                    layout: gmux_protocol::model::PaneTree::Pane(id + 1),
                    directories: Default::default(),
                }],
                ..Default::default()
            })
        };
        worker.submit(session(1), SaveMode::Explicit).unwrap();
        began.recv_timeout(Duration::from_secs(3)).unwrap();
        worker.submit(session(2), SaveMode::Automatic).unwrap();
        worker.submit(session(3), SaveMode::Automatic).unwrap();
        worker.submit(session(4), SaveMode::Explicit).unwrap();
        worker.submit(session(5), SaveMode::Automatic).unwrap();
        worker.submit(Save::Prune, SaveMode::Automatic).unwrap();
        worker.submit(session(7), SaveMode::Automatic).unwrap();
        release.send(()).unwrap();
        worker.finish();
        assert_eq!(
            writes.try_iter().collect::<Vec<_>>(),
            vec![1, 3, 4, 5, 6, 7]
        );
        assert_eq!(worker.results().count(), 6);
    }
}
