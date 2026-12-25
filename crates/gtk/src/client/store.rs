//! Durable GTK organization shared by application windows.
use super::{
    control::{BackendReply, Command, CommandOutput},
    model::*,
    request::RoutedRequest,
};
use gmux_client::ipc;
use gmux_platform::unix::{
    ipc::{CommittedCreation, RequestContext, RequestTimeout},
    storage,
};
use gmux_protocol::control as execution;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

/// Organization published by the store and shared immutably between clients.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub catalog: WorkspaceCatalog,
    #[serde(with = "assignments")]
    pub assignments: Assignments,
    pub desktop: DesktopState,
}
impl Snapshot {
    pub(super) fn execution_result(
        &self,
        daemon: DaemonId,
        result: execution::CommandResult,
    ) -> super::control::CommandResult {
        let output = match result.output {
            execution::CommandOutput::New { tab, pane } => {
                let tab = TabRef { daemon, id: tab };
                CommandOutput::New {
                    tab,
                    pane: PaneRef { daemon, id: pane },
                    workspace: self.assignments.get(&tab).copied(),
                }
            }
            execution::CommandOutput::Split { pane } => CommandOutput::Split {
                pane: PaneRef { daemon, id: pane },
            },
            execution::CommandOutput::Done { ok } => CommandOutput::Done { ok },
        };
        super::control::CommandResult {
            output,
            warning: result.warning,
        }
    }

    fn normalize(&mut self) {
        self.catalog.retain_valid();
        let workspaces: HashSet<_> = self.catalog.workspaces.iter().map(|w| w.id).collect();
        self.assignments.retain(|_, id| workspaces.contains(id));
        if let TabFilter::Workspace(id) = self.desktop.filter
            && !workspaces.contains(&id)
        {
            self.desktop.filter = TabFilter::All;
        }
    }
}
struct Shared {
    state: Arc<Snapshot>,
    revision: u64,
    subscribers: HashMap<u64, gmux_platform::unix::ipc::Wake>,
    next_subscriber: u64,
}
pub struct Store {
    path: PathBuf,
    shared: Mutex<Shared>,
    editing: Mutex<()>,
}
impl Store {
    /// Different clients can choose independent profiles without changing the daemon.
    pub fn open(profile: &str) -> anyhow::Result<Arc<Self>> {
        anyhow::ensure!(
            !profile.is_empty()
                && profile
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "Invalid client profile"
        );
        Self::at(
            storage::config_dir()
                .join("clients")
                .join(profile)
                .join("state.json"),
        )
    }
    pub(super) fn at(path: PathBuf) -> anyhow::Result<Arc<Self>> {
        let mut state: Snapshot = storage::load_at(&path)?;
        state.normalize();
        Ok(Arc::new(Self {
            path,
            editing: Mutex::new(()),
            shared: Mutex::new(Shared {
                state: Arc::new(state),
                revision: 0,
                subscribers: HashMap::new(),
                next_subscriber: 0,
            }),
        }))
    }
    pub fn subscribe(self: &Arc<Self>, wake: gmux_platform::unix::ipc::Wake) -> Subscription {
        let mut shared = self.shared.lock().unwrap();
        let id = shared.next_subscriber;
        shared.next_subscriber += 1;
        shared.subscribers.insert(id, wake);
        Subscription {
            store: Arc::downgrade(self),
            id,
        }
    }
    /// Share one immutable view without copying it while holding the store lock.
    pub fn snapshot(&self) -> (Arc<Snapshot>, u64) {
        let shared = self.shared.lock().unwrap();
        (Arc::clone(&shared.state), shared.revision)
    }
    pub fn revision(&self) -> u64 {
        self.shared.lock().unwrap().revision
    }
    fn edit(
        &self,
        publish: bool,
        operation: impl FnOnce(&mut Snapshot) -> anyhow::Result<CommandOutput>,
    ) -> anyhow::Result<CommandOutput> {
        let _editing = self.editing.lock().unwrap();
        std::fs::create_dir_all(self.path.parent().unwrap())?;
        // Reload under the writer lock so another client process cannot lose a catalog edit.
        let (next, output) = storage::with_lock_at(&self.path, || {
            let mut next: Snapshot = storage::load_at(&self.path)?;
            next.normalize();
            let output = operation(&mut next)?;
            storage::save_locked_at(&self.path, &next)?;
            Ok((next, output))
        })?;
        let mut shared = self.shared.lock().unwrap();
        shared.state = Arc::new(next);
        if publish {
            shared.revision += 1;
            for wake in shared.subscribers.values() {
                wake.notify();
            }
        }
        Ok(output)
    }
    /// Save the tabs a window shows. Keep records it does not show until their
    /// tabs are confirmed closed; another window or daemon may still need them.
    pub fn save_desktop(
        &self,
        mut desktop: DesktopState,
        observed: &ObservedTabs,
    ) -> anyhow::Result<()> {
        let mut references = HashSet::new();
        for saved in &desktop.tabs {
            anyhow::ensure!(references.insert(saved.reference), "Duplicate desktop tab");
            validate_tab(saved)?;
        }
        self.edit(false, |state| {
            desktop
                .tabs
                .extend(
                    std::mem::take(&mut state.desktop.tabs)
                        .into_iter()
                        .filter(|tab| {
                            !references.contains(&tab.reference)
                                && !confirmed_closed(observed, tab.reference)
                        }),
                );
            state.desktop = desktop;
            state
                .assignments
                .retain(|&tab, _| !confirmed_closed(observed, tab));
            Ok(CommandOutput::Done { ok: true })
        })?;
        Ok(())
    }
    #[cfg(test)]
    pub fn command(&self, local: DaemonId, command: Command) -> anyhow::Result<CommandOutput> {
        self.command_at(Some(local), command)
    }
    fn command_at(
        &self,
        local: Option<DaemonId>,
        command: Command,
    ) -> anyhow::Result<CommandOutput> {
        self.edit(true, |state| match command {
            Command::WorkspaceAdd {
                name,
                directory,
                mut directories,
                tab,
            } => {
                if let Some(directory) = directory {
                    directories.insert(
                        local.ok_or_else(|| {
                            anyhow::anyhow!(
                                "Local execution is not enabled; use a connection directory"
                            )
                        })?,
                        directory,
                    );
                }
                validate_directories(local, &mut directories)?;
                drop_home_directories(local, &mut directories);
                let name = state.catalog.validate_name(&name, None)?;
                let workspace = state.catalog.reserve_id()?;
                state.catalog.workspaces.push(WorkspaceDefinition {
                    id: workspace,
                    name,
                    directories,
                });
                if let Some(tab) = tab {
                    state.assignments.insert(tab, workspace);
                }
                Ok(CommandOutput::Workspace { workspace })
            }
            Command::WorkspaceEdit {
                workspace,
                name,
                directory,
                directories,
                directory_updates,
            } => {
                let name = name
                    .map(|name| state.catalog.validate_name(&name, Some(workspace)))
                    .transpose()?;
                let definition = state
                    .catalog
                    .workspaces
                    .iter_mut()
                    .find(|w| w.id == workspace)
                    .ok_or_else(|| anyhow::anyhow!("Workspace no longer exists"))?;
                // Saved directories may have disappeared since. Check only the new ones.
                let unchanged = match directories {
                    Some(_) => BTreeMap::new(),
                    None => definition.directories.clone(),
                };
                let mut directories = directories.unwrap_or_default();
                directories.extend(directory_updates);
                if let Some(directory) = directory {
                    directories.insert(
                        local.ok_or_else(|| {
                            anyhow::anyhow!(
                                "Local execution is not enabled; use a connection directory"
                            )
                        })?,
                        directory,
                    );
                }
                validate_directories(local, &mut directories)?;
                if let Some(name) = name {
                    definition.name = name;
                }
                definition.directories = unchanged;
                definition.directories.extend(directories);
                drop_home_directories(local, &mut definition.directories);
                Ok(CommandOutput::Workspace { workspace })
            }
            Command::WorkspaceRemove { workspace } => {
                anyhow::ensure!(
                    state.catalog.workspaces.iter().any(|w| w.id == workspace),
                    "Workspace {workspace} does not exist"
                );
                state.catalog.workspaces.retain(|w| w.id != workspace);
                state.assignments.retain(|_, id| *id != workspace);
                if state.desktop.filter == TabFilter::Workspace(workspace) {
                    state.desktop.filter = TabFilter::All;
                }
                Ok(CommandOutput::Done { ok: true })
            }
            Command::Move {
                tab: Some(tab),
                workspace,
            } => {
                if let Some(workspace) = workspace {
                    anyhow::ensure!(
                        state.catalog.workspaces.iter().any(|w| w.id == workspace),
                        "Workspace does not exist"
                    );
                    state.assignments.insert(tab, workspace);
                } else {
                    state.assignments.remove(&tab);
                }
                Ok(CommandOutput::Done { ok: true })
            }
            _ => anyhow::bail!("Command requires an execution endpoint"),
        })
    }
    /// Resolve a workspace directory on the client; home expansion belongs to the destination.
    pub fn starting_directory(
        &self,
        workspace: Option<u64>,
        destination: DaemonId,
        explicit: Option<PathBuf>,
    ) -> anyhow::Result<Option<PathBuf>> {
        let shared = self.shared.lock().unwrap();
        let configured = workspace
            .map(|id| {
                shared
                    .state
                    .catalog
                    .workspaces
                    .iter()
                    .find(|w| w.id == id)
                    .ok_or_else(|| anyhow::anyhow!("Workspace {id} does not exist"))
            })
            .transpose()?
            .and_then(|w| w.directories.get(&destination));
        Ok(explicit.or_else(|| configured.cloned()))
    }

    /// Execute typed work. Organization requests never reach a daemon socket.
    pub async fn call_cancellable(
        self: &Arc<Self>,
        endpoint: ipc::Endpoint,
        local: Option<DaemonId>,
        request: RoutedRequest,
        context: &RequestContext,
    ) -> anyhow::Result<BackendReply> {
        match request {
            RoutedRequest::Organization(command) => {
                let store = self.clone();
                let state = context.state.clone();
                gmux_client::runtime::blocking(move || {
                    if let Some(state) = &state
                        && !state.begin()
                    {
                        return Err(gmux_platform::unix::ipc::RequestTimeout::not_started().into());
                    }
                    Ok(BackendReply::Organization {
                        result: store.command_at(local, command)?.into(),
                    })
                })
                .await
            }
            RoutedRequest::Execution {
                target,
                request,
                workspace,
            } if request.is_creation() => {
                self.create(
                    target.daemon(),
                    target.into_endpoint(endpoint),
                    local,
                    request,
                    workspace,
                    context,
                )
                .await
            }
            RoutedRequest::Execution {
                target, request, ..
            } => {
                let endpoint = target.into_endpoint(endpoint);
                if matches!(
                    request,
                    execution::Request::Internal(execution::InternalRequest::Hello)
                ) {
                    return endpoint
                        .call_async(json!({"method":"_hello"}), context)
                        .await
                        .map(BackendReply::Value);
                }
                endpoint
                    .request_async(request, context)
                    .await
                    .map(BackendReply::Execution)
            }
            RoutedRequest::Configuration(request) => {
                match gmux_client::connections::request_async(request, context.clone()).await? {
                    gmux_client::connections::Reply::Execution(reply) => {
                        Ok(BackendReply::Execution(reply))
                    }
                    gmux_client::connections::Reply::Configuration(value) => {
                        Ok(BackendReply::Value(value))
                    }
                }
            }
        }
    }

    /// Create a tab or pane, which does not depend on the window that asked for it once
    /// sent. A tab joins its workspace as soon as it is live, before the daemon's save.
    async fn create(
        self: &Arc<Self>,
        daemon: DaemonId,
        endpoint: ipc::Endpoint,
        local: Option<DaemonId>,
        request: execution::Request,
        workspace: Option<u64>,
        context: &RequestContext,
    ) -> anyhow::Result<BackendReply> {
        let store = self.clone();
        let state = context.state.clone();
        let assign = |created: CommittedCreation| async move {
            if workspace.is_none() {
                return Ok(());
            }
            let command = Command::Move {
                tab: Some(TabRef {
                    daemon,
                    id: created.tab,
                }),
                workspace,
            };
            gmux_client::runtime::blocking(move || store.command_at(local, command))
                .await
                .map(drop)
                .map_err(|error| {
                    let warning = format!("Could not add the tab to its workspace: {error}");
                    if let Some(state) = state {
                        state.record_warning(&warning);
                    }
                    warning
                })
        };
        let (reply, assigned) = endpoint.create_async(request, context, assign).await?;
        let Err(warning) = assigned else {
            return reply.map(BackendReply::Execution);
        };
        let mut reply = match reply {
            Ok(reply) => reply.into_snapshot()?,
            Err(lost) => {
                return Err(match lost.downcast::<RequestTimeout>() {
                    Ok(timeout) => timeout.with_detail(&warning).into(),
                    Err(lost) => lost,
                });
            }
        };
        reply.result.warning = Some(match reply.result.warning.take() {
            Some(saving) => format!("{saving}; {warning}"),
            None => warning,
        });
        Ok(BackendReply::Execution(
            execution::ExecutionReply::Snapshot(Box::new(reply)),
        ))
    }
}
fn validate_tab(tab: &DesktopTab) -> anyhow::Result<()> {
    anyhow::ensure!(
        tab.layout.contains(tab.active),
        "Invalid desktop pane reference"
    );
    validate_layout(tab.reference, &tab.layout)
}
fn validate_directories(
    local: Option<DaemonId>,
    directories: &mut BTreeMap<DaemonId, PathBuf>,
) -> anyhow::Result<()> {
    for (&machine, directory) in directories.iter_mut() {
        if Some(machine) == local {
            *directory = std::path::absolute(expand_home(directory))?;
            anyhow::ensure!(directory.is_dir(), "Choose an existing directory");
        } else {
            anyhow::ensure!(
                is_machine_directory(directory),
                "Remote directories must be absolute paths or start with ~/"
            );
        }
    }
    Ok(())
}
/// Home is the default, so only other directories are saved.
fn drop_home_directories(local: Option<DaemonId>, directories: &mut BTreeMap<DaemonId, PathBuf>) {
    directories.retain(|&machine, path| {
        path != Path::new("~") && !(Some(machine) == local && *path == home())
    });
}

pub struct Subscription {
    store: std::sync::Weak<Store>,
    id: u64,
}
impl Drop for Subscription {
    fn drop(&mut self) {
        if let Some(store) = self.store.upgrade() {
            store.shared.lock().unwrap().subscribers.remove(&self.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fixture {
        path: PathBuf,
        store: Arc<Store>,
        local: DaemonId,
        remote: DaemonId,
    }
    impl Fixture {
        fn new() -> Self {
            let local = gmux_platform::unix::identity::daemon_id().unwrap();
            let path = std::env::temp_dir().join(format!("gmux-client-store-{local}"));
            let store = Store::at(path.join("state.json")).unwrap();
            Self {
                path,
                store,
                local,
                remote: gmux_platform::unix::identity::daemon_id().unwrap(),
            }
        }
        fn workspace(&self, name: &str) -> u64 {
            let CommandOutput::Workspace { workspace } = self
                .store
                .command(
                    self.local,
                    Command::WorkspaceAdd {
                        name: name.into(),
                        directory: None,
                        directories: BTreeMap::new(),
                        tab: None,
                    },
                )
                .unwrap()
            else {
                panic!("Expected workspace")
            };
            workspace
        }
        fn assign(&self, tab: TabRef, workspace: Option<u64>) {
            self.store
                .command(
                    self.local,
                    Command::Move {
                        tab: Some(tab),
                        workspace,
                    },
                )
                .unwrap();
        }
        fn tab(&self, daemon: DaemonId) -> DesktopTab {
            DesktopTab {
                reference: TabRef { daemon, id: 1 },
                layout: Layout::Pane(PaneRef { daemon, id: 2 }),
                active: PaneRef { daemon, id: 2 },
                name: "shell".into(),
            }
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn desktop_saves_reject_layouts_with_foreign_panes_even_when_numeric_ids_match() {
        let f = Fixture::new();
        let mut tab = f.tab(f.local);
        tab.layout = Layout::Split {
            vertical: false,
            first: Box::new(Layout::Pane(tab.active)),
            second: Box::new(Layout::Pane(PaneRef {
                daemon: f.remote,
                id: 3,
            })),
            ratio: 0.5,
        };
        let desktop = DesktopState {
            tabs: vec![tab],
            ..DesktopState::default()
        };
        assert!(f.store.save_desktop(desktop, &ObservedTabs::new()).is_err());
        assert!(f.store.snapshot().0.desktop.tabs.is_empty());
    }

    #[test]
    fn window_saves_drop_only_tabs_confirmed_closed_and_never_change_assignments() {
        let f = Fixture::new();
        let workspace = f.workspace("Project");
        let desktop = |tabs| DesktopState {
            tabs,
            width: 1200,
            ..DesktopState::default()
        };
        let reference = |daemon, id| TabRef { daemon, id };
        let (local, remote) = (f.tab(f.local), f.tab(f.remote));
        f.store
            .save_desktop(desktop(vec![remote.clone()]), &ObservedTabs::new())
            .unwrap();
        // The tab's daemon is unavailable, or a window has not shown the tab yet.
        let unavailable = remote.reference;
        let ahead = reference(f.local, 9);
        for tab in [unavailable, ahead, local.reference] {
            f.assign(tab, Some(workspace));
        }
        let observed = |live: &[u64]| {
            ObservedTabs::from([(
                f.local,
                ObservedDaemon {
                    greatest_id: 8,
                    live: live.iter().copied().collect(),
                },
            )])
        };
        let references = |state: &Snapshot| -> HashSet<_> {
            state.desktop.tabs.iter().map(|tab| tab.reference).collect()
        };

        f.store
            .save_desktop(desktop(vec![local.clone()]), &observed(&[1]))
            .unwrap();
        // Another window that does not show either tab saves later.
        f.store
            .save_desktop(desktop(vec![]), &observed(&[1]))
            .unwrap();
        let reopened = Store::at(f.store.path.clone()).unwrap().snapshot().0;
        assert_eq!(reopened.desktop.width, 1200);
        assert_eq!(
            references(&reopened),
            HashSet::from([local.reference, unavailable])
        );
        let expected = HashMap::from([
            (unavailable, workspace),
            (ahead, workspace),
            (local.reference, workspace),
        ]);
        assert_eq!(reopened.assignments, expected);

        f.store
            .save_desktop(desktop(vec![]), &observed(&[]))
            .unwrap();
        let closed = f.store.snapshot().0;
        assert_eq!(references(&closed), HashSet::from([unavailable]));
        assert_eq!(
            closed.assignments,
            HashMap::from([(unavailable, workspace), (ahead, workspace)])
        );

        f.assign(ahead, None);
        assert!(!f.store.snapshot().0.assignments.contains_key(&ahead));
        f.store
            .command(f.local, Command::WorkspaceRemove { workspace })
            .unwrap();
        let removed = f.store.snapshot().0;
        assert!(removed.catalog.workspaces.is_empty() && removed.assignments.is_empty());
        assert!(f.workspace("Replacement") > workspace);
    }

    #[test]
    fn adding_a_workspace_for_a_tab_assigns_it_in_the_same_edit() {
        let f = Fixture::new();
        let tab = f.tab(f.remote).reference;
        let revision = f.store.revision();
        let CommandOutput::Workspace { workspace } = f
            .store
            .command(
                f.local,
                Command::WorkspaceAdd {
                    name: "Project".into(),
                    directory: None,
                    directories: BTreeMap::new(),
                    tab: Some(tab),
                },
            )
            .unwrap()
        else {
            panic!("Expected workspace")
        };
        assert_eq!(
            f.store.snapshot().0.assignments,
            HashMap::from([(tab, workspace)])
        );
        assert_eq!(f.store.revision(), revision + 1);
    }

    #[test]
    fn loading_stale_client_assignments_repairs_the_view_without_rewriting_the_file() {
        let f = Fixture::new();
        let workspace = f.workspace("Deleted externally");
        f.store
            .save_desktop(
                DesktopState {
                    tabs: vec![f.tab(f.remote)],
                    ..DesktopState::default()
                },
                &ObservedTabs::new(),
            )
            .unwrap();
        f.assign(f.tab(f.remote).reference, Some(workspace));
        let mut saved: Snapshot = storage::load_at(&f.store.path).unwrap();
        saved.catalog.workspaces.clear();
        saved.desktop.filter = TabFilter::Workspace(workspace);
        let bytes = serde_json::to_vec(&saved).unwrap();
        std::fs::write(&f.store.path, &bytes).unwrap();
        let reopened = Store::at(f.store.path.clone()).unwrap();
        let (snapshot, _) = reopened.snapshot();
        let desktop = &snapshot.desktop;
        assert!(desktop.filter == TabFilter::All);
        assert!(snapshot.assignments.is_empty());
        assert_eq!(desktop.tabs[0].reference.daemon, f.remote);
        assert_eq!(std::fs::read(&f.store.path).unwrap(), bytes);
    }

    #[test]
    fn workspace_edits_are_atomic_and_remote_paths_are_never_expanded_on_the_receiver() {
        let f = Fixture::new();
        let workspace = f.workspace("Project");
        let directories = BTreeMap::from([
            (f.remote, PathBuf::from("~/remote-only")),
            (f.local, std::env::temp_dir()),
        ]);
        f.store
            .command(
                f.local,
                Command::WorkspaceEdit {
                    workspace,
                    name: None,
                    directory: None,
                    directories: None,
                    directory_updates: directories.clone(),
                },
            )
            .unwrap();
        assert_eq!(
            f.store
                .starting_directory(Some(workspace), f.remote, None)
                .unwrap(),
            Some(PathBuf::from("~/remote-only"))
        );
        assert_eq!(
            f.store
                .starting_directory(
                    Some(workspace),
                    gmux_platform::unix::identity::daemon_id().unwrap(),
                    None
                )
                .unwrap(),
            None
        );
        assert_eq!(
            f.store
                .starting_directory(Some(workspace), f.remote, Some(PathBuf::from("/explicit")))
                .unwrap(),
            Some(PathBuf::from("/explicit"))
        );
        let before = std::fs::read(&f.store.path).unwrap();
        let invalid = BTreeMap::from([(f.remote, PathBuf::from("relative"))]);
        assert!(
            f.store
                .command(
                    f.local,
                    Command::WorkspaceEdit {
                        workspace,
                        name: Some("Invalid".into()),
                        directory: None,
                        directories: Some(invalid),
                        directory_updates: Default::default()
                    }
                )
                .is_err()
        );
        assert_eq!(std::fs::read(&f.store.path).unwrap(), before);
        assert_eq!(
            f.store.snapshot().0.catalog.workspaces[0].directories,
            directories
        );
        let reset = BTreeMap::from([(f.remote, PathBuf::from("~"))]);
        f.store
            .command(
                f.local,
                Command::WorkspaceEdit {
                    workspace,
                    name: None,
                    directory: None,
                    directories: None,
                    directory_updates: reset,
                },
            )
            .unwrap();
        let state = f.store.snapshot().0;
        let saved = &state.catalog.workspaces[0];
        assert_eq!(saved.name, "Project");
        assert_eq!(saved.directories.get(&f.local), directories.get(&f.local));
        assert!(!saved.directories.contains_key(&f.remote));
    }

    #[test]
    fn workspace_edits_keep_saved_directories_that_no_longer_exist() {
        let f = Fixture::new();
        let workspace = f.workspace("Project");
        let missing = f.path.join("missing");
        std::fs::create_dir_all(&missing).unwrap();
        let edit = |name: Option<&str>, directory: Option<&Path>, updates| {
            f.store.command(
                f.local,
                Command::WorkspaceEdit {
                    workspace,
                    name: name.map(Into::into),
                    directory: directory.map(Into::into),
                    directories: None,
                    directory_updates: updates,
                },
            )
        };
        edit(None, Some(&missing), BTreeMap::new()).unwrap();
        std::fs::remove_dir(&missing).unwrap();
        let remote = BTreeMap::from([(f.remote, PathBuf::from("/srv"))]);
        edit(Some("Renamed"), None, remote).unwrap();
        assert!(edit(None, Some(&missing), BTreeMap::new()).is_err());
        let state = f.store.snapshot().0;
        let saved = &state.catalog.workspaces[0];
        assert_eq!(saved.name, "Renamed");
        assert_eq!(
            saved.directories,
            BTreeMap::from([(f.local, missing), (f.remote, PathBuf::from("/srv"))])
        );
    }

    #[test]
    fn blocked_disk_writes_leave_client_snapshots_available() {
        use std::{
            fs::OpenOptions,
            os::fd::AsRawFd,
            sync::mpsc,
            time::{Duration, Instant},
        };
        let f = Fixture::new();
        std::fs::create_dir_all(&f.path).unwrap();
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(f.path.join(".state.json.lock"))
            .unwrap();
        assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
        std::thread::scope(|scope| {
            let writer = scope.spawn(|| f.workspace("Waiting for disk"));
            let deadline = Instant::now() + Duration::from_secs(2);
            while f.store.editing.try_lock().is_ok() {
                assert!(Instant::now() < deadline);
                std::thread::yield_now();
            }
            let (sender, reply) = mpsc::channel();
            let store = &f.store;
            scope.spawn(move || {
                sender
                    .send(store.snapshot().0.catalog.workspaces.len())
                    .unwrap()
            });
            let result = reply.recv_timeout(Duration::from_millis(200));
            assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN) }, 0);
            assert_eq!(result.unwrap(), 0);
            writer.join().unwrap();
        });
        assert_eq!(f.store.snapshot().0.catalog.workspaces.len(), 1);
    }

    #[test]
    fn concurrent_catalog_writers_keep_every_edit_and_release_window_subscriptions() {
        let f = Fixture::new();
        std::thread::scope(|scope| {
            let threads: Vec<_> = (0..8)
                .map(|i| {
                    let f = &f;
                    scope.spawn(move || f.workspace(&format!("Project {i}")))
                })
                .collect();
            let ids: HashSet<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
            assert_eq!(ids.len(), 8);
        });
        assert_eq!(
            Store::at(f.store.path.clone())
                .unwrap()
                .snapshot()
                .0
                .catalog
                .workspaces
                .len(),
            8
        );
        let subscription = f
            .store
            .subscribe(gmux_platform::unix::ipc::Wake::new().unwrap());
        assert_eq!(f.store.shared.lock().unwrap().subscribers.len(), 1);
        drop(subscription);
        assert!(f.store.shared.lock().unwrap().subscribers.is_empty());
        // Presentation defaults are private to a window and cannot cause idle save loops.
        let revision = f.store.revision();
        f.store
            .save_desktop(DesktopState::default(), &ObservedTabs::new())
            .unwrap();
        assert_eq!(f.store.revision(), revision);
    }
}
