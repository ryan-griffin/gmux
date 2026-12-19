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
    sync::{Arc, Mutex},
};

struct QueuedRequest {
    request: RoutedRequest,
    state: Option<gmux_platform::unix::ipc::RequestState>,
}
struct Worker {
    client: ipc::Client<BackendReply, QueuedRequest>,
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
        execution: bool,
    ) -> Self {
        let cancellation = gmux_platform::unix::ipc::Cancellation::default();
        let calls = cancellation.clone();
        let client = ipc::Client::with_async_handler(wake, move |job: QueuedRequest| {
            let local = *local.lock().unwrap();
            let store = store.clone();
            let endpoint = endpoint.clone();
            let context = gmux_platform::unix::ipc::RequestContext {
                cancellation: Some(calls.clone()),
                state: job.state,
            };
            async move {
                store
                    .call_cancellable(endpoint, local, job.request, &context)
                    .await
            }
        });
        Self {
            client,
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

pub struct Backend {
    organization: Worker,
    workers: RefCell<HashMap<Lane, Worker>>,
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
        Self {
            organization: Worker::new(
                endpoint.clone(),
                wake.clone(),
                store.clone(),
                local.clone(),
                false,
            ),
            workers: RefCell::new(HashMap::new()),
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
        128 - self.outstanding.get()
    }
    #[cfg(test)]
    pub fn request(&self, request: RoutedRequest) -> anyhow::Result<u64> {
        self.request_with_state(request, None)
    }
    pub fn request_with_state(
        &self,
        request: RoutedRequest,
        state: Option<gmux_platform::unix::ipc::RequestState>,
    ) -> anyhow::Result<u64> {
        anyhow::ensure!(!self.closed.get(), "Request worker is closed");
        anyhow::ensure!(self.available_requests() > 0, "Request queue is full");
        if state
            .as_ref()
            .is_some_and(gmux_platform::unix::ipc::RequestState::is_expired)
        {
            anyhow::bail!("Application did not respond");
        }
        let id = self.next.get();
        self.next.set(
            id.checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("No request IDs remain"))?,
        );
        if matches!(request, RoutedRequest::Organization(_)) {
            self.organization
                .client
                .request_with_id(id, QueuedRequest { request, state })?;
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
                anyhow::ensure!(
                    workers.len() < gmux_client::connections::MAX_REMOTES + 3,
                    "Too many execution queues"
                );
                workers.insert(
                    lane,
                    Worker::new(
                        self.endpoint.clone(),
                        self.wake.clone(),
                        self.store.clone(),
                        self.local.clone(),
                        true,
                    ),
                );
            }
            workers[&lane]
                .client
                .request_with_id(id, QueuedRequest { request, state })?;
        }
        self.outstanding.set(self.outstanding.get() + 1);
        Ok(id)
    }
    pub fn save_desktop(&self, desktop: DesktopState, revision: u64) -> anyhow::Result<()> {
        anyhow::ensure!(!self.closed.get(), "Request worker is closed");
        let store = self.store.clone();
        self.organization.client.update_with("desktop", move || {
            store.save_desktop(desktop, revision)?;
            Ok(BackendReply::Value(serde_json::json!({"ok":true})))
        })
    }
    pub fn replies(&self) -> Vec<(u64, anyhow::Result<BackendReply>)> {
        let mut replies: Vec<_> = self.organization.client.replies().collect();
        for worker in self.workers.borrow().values() {
            replies.extend(worker.client.replies());
        }
        self.retired.borrow_mut().retain(|worker| {
            // Check before draining so the final reply cannot arrive between
            // the drain and dropping the receiver.
            let finished = worker.client.is_finished();
            replies.extend(worker.client.replies());
            !finished
        });
        self.outstanding
            .set(self.outstanding.get() - replies.iter().filter(|(id, _)| *id != 0).count());
        replies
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
