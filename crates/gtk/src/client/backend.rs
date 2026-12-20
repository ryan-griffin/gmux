//! Ordered organization work and independent execution queues outside the UI thread.
use super::{
    Store,
    control::BackendReply,
    model::{DaemonId, DesktopState},
    request::RoutedRequest,
};
use gmux_client::ipc;
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    sync::{Arc, Mutex, mpsc},
};

/// Batched worker completions ordered so callers can apply started, assigned,
/// then final replies without losing preceding events.
pub struct BackendEvents {
    pub started: Vec<(u64, ipc::StartedTab)>,
    pub assigned: Vec<(u64, anyhow::Result<BackendReply>)>,
    pub replies: Vec<(u64, anyhow::Result<BackendReply>)>,
}

type AssignReservation = ipc::Reservation<Option<BackendReply>, QueuedRequest>;

struct QueuedRequest {
    id: u64,
    request: RoutedRequest,
    state: Option<gmux_platform::unix::ipc::RequestState>,
    assignment: Option<(Option<u64>, AssignReservation)>,
    assign_reply: Option<mpsc::Sender<(u64, anyhow::Result<BackendReply>)>>,
}
struct Worker {
    client: ipc::Client<Option<BackendReply>, QueuedRequest>,
    started: mpsc::Receiver<(u64, ipc::StartedTab)>,
    cancellation: gmux_platform::unix::ipc::Cancellation,
    execution: bool,
}
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Lane {
    Execution(DaemonId),
    AddConnection,
    Configuration,
}
impl Worker {
    fn new(
        endpoint: ipc::Endpoint,
        wake: gmux_platform::unix::ipc::Wake,
        store: Arc<Store>,
        local: Arc<Mutex<Option<DaemonId>>>,
        assigned_tx: mpsc::Sender<(u64, anyhow::Result<BackendReply>)>,
        execution: bool,
    ) -> Self {
        let cancellation = gmux_platform::unix::ipc::Cancellation::default();
        let calls = cancellation.clone();
        let (started_tx, started) = mpsc::channel();
        let started_wake = wake.clone();
        let client = ipc::Client::with_async_handler(wake, move |job: QueuedRequest| {
            let local = *local.lock().unwrap();
            let store = store.clone();
            let endpoint = endpoint.clone();
            let context = gmux_platform::unix::ipc::RequestContext {
                cancellation: Some(calls.clone()),
                state: job.state,
            };
            let assign_reply = job.assign_reply;
            let reply_wake = started_wake.clone();
            let id = job.id;
            let assignment = job.assignment.map(|item| Arc::new(Mutex::new(Some(item))));
            let expected_local = match &job.request {
                RoutedRequest::Execution {
                    target: super::request::Target::Local(daemon),
                    ..
                } => Some(*daemon),
                _ => None,
            };
            let on_started = job.request.is_local_new().then(|| {
                let tx = started_tx.clone();
                let assign_tx = assigned_tx.clone();
                let wake = started_wake.clone();
                let assignment = assignment.clone();
                Box::new(move |started: ipc::StartedTab| {
                    let _ = tx.send((id, started.clone()));
                    if let Some(slot) = assignment
                        && let Some((workspace, reservation)) = slot.lock().unwrap().take()
                    {
                        enqueue_reserved_assignment(reservation, id, workspace, started, assign_tx);
                    }
                    wake.notify();
                }) as Box<dyn FnOnce(ipc::StartedTab) + Send>
            });
            let fallback_started_tx = started_tx.clone();
            let fallback_assign_tx = assigned_tx.clone();
            let fallback_wake = started_wake.clone();
            async move {
                let result = store
                    .call_cancellable_with_started(
                        endpoint,
                        local,
                        job.request,
                        &context,
                        on_started,
                    )
                    .await;
                if let Some(tx) = assign_reply {
                    let _ = tx.send((id, result));
                    reply_wake.notify();
                    return Ok(None);
                }
                if let (Ok(reply), Some(expected), Some(slot)) =
                    (&result, expected_local, assignment)
                    && let Some((workspace, reservation)) = slot.lock().unwrap().take()
                    && let Some(started) = created_tab_from_reply(reply, expected)
                {
                    let _ = fallback_started_tx.send((id, started.clone()));
                    enqueue_reserved_assignment(
                        reservation,
                        id,
                        workspace,
                        started,
                        fallback_assign_tx,
                    );
                    fallback_wake.notify();
                }
                result.map(Some)
            }
        });
        Self {
            client,
            started,
            cancellation,
            execution,
        }
    }
    fn stop(&self) {
        self.cancellation.cancel();
        if self.execution {
            self.client.cancel_requests();
        } else {
            self.client.close();
        }
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.stop();
        self.client.join();
    }
}

fn created_tab_from_reply(reply: &BackendReply, daemon: DaemonId) -> Option<ipc::StartedTab> {
    let BackendReply::Execution(execution) = reply else {
        return None;
    };
    let (tab, pane, name) = match execution {
        gmux_protocol::control::ExecutionReply::Snapshot(snapshot) => {
            if snapshot.daemon != daemon {
                return None;
            }
            let gmux_protocol::control::CommandOutput::New { tab, pane, .. } =
                snapshot.result.output
            else {
                return None;
            };
            let name = snapshot
                .execution
                .tabs
                .iter()
                .find(|entry| entry.id == tab)
                .map(|entry| entry.name.clone())
                .unwrap_or_default();
            (tab, pane, name)
        }
        gmux_protocol::control::ExecutionReply::Outcome(outcome) => {
            if outcome.daemon != daemon {
                return None;
            }
            let gmux_protocol::control::CommandOutput::New { tab, pane, .. } =
                outcome.result.output
            else {
                return None;
            };
            (tab, pane, String::new())
        }
        _ => return None,
    };
    Some(ipc::StartedTab {
        daemon,
        tab,
        pane,
        name,
    })
}

fn enqueue_reserved_assignment(
    reservation: AssignReservation,
    id: u64,
    workspace: Option<u64>,
    started: ipc::StartedTab,
    assign_reply: mpsc::Sender<(u64, anyhow::Result<BackendReply>)>,
) {
    let pane = crate::client::model::PaneRef {
        daemon: started.daemon,
        id: started.pane,
    };
    let tab = crate::client::model::DesktopTab {
        reference: crate::client::model::TabRef {
            daemon: started.daemon,
            id: started.tab,
        },
        workspace,
        layout: crate::client::model::Layout::Pane(pane),
        active: pane,
        name: started.name,
    };
    reservation.enqueue(
        0,
        QueuedRequest {
            id,
            request: RoutedRequest::Organization(super::request::OrganizationRequest::Assign(tab)),
            state: None,
            assignment: None,
            assign_reply: Some(assign_reply),
        },
    );
}

pub struct Backend {
    organization: Worker,
    workers: RefCell<HashMap<Lane, Worker>>,
    assigned_tx: mpsc::Sender<(u64, anyhow::Result<BackendReply>)>,
    assigned: mpsc::Receiver<(u64, anyhow::Result<BackendReply>)>,
    endpoint: ipc::Endpoint,
    local: Arc<Mutex<Option<DaemonId>>>,
    wake: gmux_platform::unix::ipc::Wake,
    store: Arc<Store>,
    next: Cell<u64>,
    outstanding: Cell<usize>,
    closed: Cell<bool>,
    retired: RefCell<Vec<Worker>>,
}
impl Backend {
    pub fn new(
        endpoint: ipc::Endpoint,
        wake: gmux_platform::unix::ipc::Wake,
        store: Arc<Store>,
        local: impl Into<Option<DaemonId>>,
    ) -> Self {
        let local = Arc::new(Mutex::new(local.into()));
        let (assigned_tx, assigned) = mpsc::channel();
        Self {
            organization: Worker::new(
                endpoint.clone(),
                wake.clone(),
                store.clone(),
                local.clone(),
                assigned_tx.clone(),
                false,
            ),
            workers: RefCell::new(HashMap::new()),
            assigned_tx,
            assigned,
            endpoint,
            local,
            wake,
            store,
            next: Cell::new(1),
            outstanding: Cell::new(0),
            closed: Cell::new(false),
            retired: RefCell::new(Vec::new()),
        }
    }
    pub fn set_local(&self, local: Option<DaemonId>) {
        *self.local.lock().unwrap() = local;
    }
    pub fn available_requests(&self) -> usize {
        128usize.saturating_sub(self.outstanding.get())
    }
    fn next_id(&self) -> anyhow::Result<u64> {
        let id = self.next.get();
        self.next.set(
            id.checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("No request IDs remain"))?,
        );
        Ok(id)
    }
    /// Enqueue a required tab assignment for an already-admitted creation
    /// without consuming spare general request admission capacity.
    pub fn assign(&self, tab: crate::client::model::DesktopTab) -> anyhow::Result<u64> {
        anyhow::ensure!(!self.closed.get(), "Request worker is closed");
        let id = self.next_id()?;
        let request = RoutedRequest::Organization(super::request::OrganizationRequest::Assign(tab));
        self.organization.client.request_with_id(
            id,
            QueuedRequest {
                id,
                request,
                state: None,
                assignment: None,
                assign_reply: None,
            },
        )?;
        self.outstanding.set(self.outstanding.get() + 1);
        Ok(id)
    }
    #[cfg(test)]
    pub fn request(&self, request: RoutedRequest) -> anyhow::Result<u64> {
        self.request_with_state(request, None)
    }
    #[cfg(test)]
    pub fn request_with_state(
        &self,
        request: RoutedRequest,
        state: Option<gmux_platform::unix::ipc::RequestState>,
    ) -> anyhow::Result<u64> {
        self.request_with_assignment(request, state, None)
    }
    /// Admit a request, reserving an organization queue slot up front when
    /// `assign_workspace` requests a durable assignment for a local `new`.
    pub fn request_with_assignment(
        &self,
        request: RoutedRequest,
        state: Option<gmux_platform::unix::ipc::RequestState>,
        assign_workspace: Option<Option<u64>>,
    ) -> anyhow::Result<u64> {
        anyhow::ensure!(!self.closed.get(), "Request worker is closed");
        let has_state = state.is_some();
        let admission_error = |message: &'static str| -> anyhow::Error {
            if has_state {
                gmux_platform::unix::ipc::RequestTimeout::not_started_with(message).into()
            } else {
                anyhow::anyhow!(message)
            }
        };
        if self.available_requests() == 0 {
            return Err(admission_error("Request queue is full"));
        }
        if state
            .as_ref()
            .is_some_and(gmux_platform::unix::ipc::RequestState::is_expired)
        {
            return Err(gmux_platform::unix::ipc::RequestTimeout::not_started().into());
        }
        let assignment = match assign_workspace {
            Some(workspace) if request.is_local_new() => {
                let reservation = self.organization.client.reserve().map_err(|error| {
                    if has_state && error.is::<ipc::QueueFull>() {
                        admission_error("Request queue is full")
                    } else {
                        error
                    }
                })?;
                Some((workspace, reservation))
            }
            _ => None,
        };
        let id = self.next_id()?;
        let enqueue = |client: &ipc::Client<Option<BackendReply>, QueuedRequest>,
                       request,
                       state,
                       assignment| {
            client
                .request_with_id(
                    id,
                    QueuedRequest {
                        id,
                        request,
                        state,
                        assignment,
                        assign_reply: None,
                    },
                )
                .map_err(|error| {
                    if has_state && error.is::<ipc::QueueFull>() {
                        admission_error("Request queue is full")
                    } else {
                        error
                    }
                })
        };
        if matches!(request, RoutedRequest::Organization(_)) {
            enqueue(&self.organization.client, request, state, assignment)?;
        } else {
            let mut workers = self.workers.borrow_mut();
            let lane = match &request {
                RoutedRequest::Execution { target, .. } => Lane::Execution(target.daemon()),
                RoutedRequest::Configuration(
                    gmux_client::connections::ConfigurationRequest::ConnectionAdd { .. },
                ) => Lane::AddConnection,
                // Removal must be able to cancel a stalled credential edit.
                RoutedRequest::Configuration(
                    gmux_client::connections::ConfigurationRequest::ConnectionEdit {
                        daemon: Some(id),
                        ..
                    },
                ) => Lane::Execution(*id),
                RoutedRequest::Configuration(_) => Lane::Configuration,
                RoutedRequest::Organization(_) => unreachable!(),
            };
            if !workers.contains_key(&lane) {
                // One lane per remote, plus local execution, configuration, and connection setup.
                if workers.len() >= gmux_client::connections::MAX_REMOTES + 3 {
                    return Err(admission_error("Too many execution queues"));
                }
                workers.insert(
                    lane,
                    Worker::new(
                        self.endpoint.clone(),
                        self.wake.clone(),
                        self.store.clone(),
                        self.local.clone(),
                        self.assigned_tx.clone(),
                        true,
                    ),
                );
            }
            enqueue(&workers[&lane].client, request, state, assignment)?;
        }
        self.outstanding.set(self.outstanding.get() + 1);
        Ok(id)
    }
    pub fn save_desktop(&self, desktop: DesktopState, revision: u64) -> anyhow::Result<()> {
        anyhow::ensure!(!self.closed.get(), "Request worker is closed");
        let store = self.store.clone();
        self.organization.client.update_with("desktop", move || {
            store.save_desktop(desktop, revision)?;
            Ok(Some(BackendReply::Value(serde_json::json!({"ok":true}))))
        })
    }
    #[cfg(test)]
    pub fn replies(&self) -> Vec<(u64, anyhow::Result<BackendReply>)> {
        self.events().replies
    }
    /// Drain final replies before assigned and started events so every
    /// returned reply is paired with its preceding events. Assignment replies
    /// are owned backend-wide so retiring an execution lane cannot drop them.
    pub fn events(&self) -> BackendEvents {
        let mut started = Vec::new();
        let mut replies = Vec::new();
        let drain_replies =
            |worker: &Worker, replies: &mut Vec<(u64, anyhow::Result<BackendReply>)>| {
                replies.extend(
                    worker
                        .client
                        .replies()
                        .filter_map(|(id, result)| result.transpose().map(|result| (id, result))),
                );
            };
        drain_replies(&self.organization, &mut replies);
        for worker in self.workers.borrow().values() {
            drain_replies(worker, &mut replies);
        }
        let mut retired_finished = Vec::new();
        {
            let mut retired = self.retired.borrow_mut();
            let mut i = 0;
            while i < retired.len() {
                let finished = retired[i].client.is_finished();
                drain_replies(&retired[i], &mut replies);
                if finished {
                    retired_finished.push(retired.swap_remove(i));
                } else {
                    i += 1;
                }
            }
        }
        let assigned = self.assigned.try_iter().collect();
        started.extend(self.organization.started.try_iter());
        for worker in self.workers.borrow().values() {
            started.extend(worker.started.try_iter());
        }
        for worker in &retired_finished {
            started.extend(worker.started.try_iter());
        }
        for worker in self.retired.borrow().iter() {
            started.extend(worker.started.try_iter());
        }
        self.outstanding
            .set(self.outstanding.get() - replies.iter().filter(|(id, _)| *id != 0).count());
        BackendEvents {
            started,
            assigned,
            replies,
        }
    }
    /// Release queues for removed connections, returning cancellations through normal replies.
    pub fn retain_connections(&self, retained: impl Fn(DaemonId) -> bool) {
        let removed: Vec<_> = self
            .workers
            .borrow_mut()
            .extract_if(|lane, _| matches!(lane, Lane::Execution(id) if !retained(*id)))
            .map(|(_, worker)| worker)
            .collect();
        for worker in &removed {
            worker.stop();
        }
        self.retired.borrow_mut().extend(removed);
    }
    /// Stop execution requests and interrupt socket waits; organization edits and saves still flush.
    pub fn shutdown(&self) {
        if self.closed.replace(true) {
            return;
        }
        self.organization.stop();
        for worker in self.workers.borrow().values() {
            worker.stop();
        }
    }
    pub fn is_finished(&self) -> bool {
        self.organization.client.is_finished()
            && self
                .workers
                .borrow()
                .values()
                .chain(self.retired.borrow().iter())
                .all(|worker| worker.client.is_finished())
    }
}
impl Drop for Backend {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests;
