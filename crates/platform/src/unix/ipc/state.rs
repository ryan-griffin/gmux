use super::{
    Cancellation,
    outcome::{CommittedCreation, RequestTimeout, receipt_line},
};
use std::{
    os::fd::AsRawFd,
    os::unix::net::UnixStream,
    sync::{
        Arc, OnceLock, Weak,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};

const REQUEST_PENDING: u8 = 0;
const REQUEST_FORWARDED: u8 = 1;
const REQUEST_STARTED: u8 = 2;
const REQUEST_EXPIRED: u8 = 3;
const REQUEST_DETACHED: u8 = 4;

/// Cancellation and deadline context shared across local Unix and client IPC calls.
#[derive(Clone, Default)]
pub struct RequestContext {
    pub cancellation: Option<Cancellation>,
    pub state: Option<RequestState>,
}

impl RequestContext {
    pub fn from_cancellation(cancellation: Option<&Cancellation>) -> Self {
        Self {
            cancellation: cancellation.cloned(),
            state: None,
        }
    }
}

/// Coordinates timeout expiry and pre-start peer hangup checks between the IPC
/// server thread and a handler. Once [`Self::begin`] succeeds, timeout expiry
/// no longer cancels the in-progress work. Forwarded requests transition via
/// [`Self::mark_forwarded`] so expiry never falsely reports `not_started`.
#[derive(Clone)]
pub struct RequestState(Arc<RequestStateInner>);

struct RequestStateInner {
    phase: AtomicU8,
    deadline: Instant,
    started: OnceLock<CommittedCreation>,
    /// Wakes tasks waiting in [`RequestState::created`].
    recorded: event_listener::Event,
    warning: OnceLock<String>,
    peer: Option<Peer>,
}
pub(super) struct Peer {
    pub stream: Weak<UnixStream>,
    /// Send a creation receipt ahead of the final reply.
    pub receipts: bool,
}

impl RequestState {
    /// Start a fresh deadline window for an originating local Unix request.
    pub fn originating() -> Self {
        Self::with_deadline(Instant::now() + super::SERVER_RESPONSE_TIMEOUT)
    }

    pub fn with_deadline(deadline: Instant) -> Self {
        Self::new(deadline, None)
    }

    pub(super) fn with_peer(deadline: Instant, peer: Peer) -> Self {
        Self::new(deadline, Some(peer))
    }

    fn new(deadline: Instant, peer: Option<Peer>) -> Self {
        Self(Arc::new(RequestStateInner {
            phase: AtomicU8::new(REQUEST_PENDING),
            deadline,
            started: OnceLock::new(),
            recorded: event_listener::Event::new(),
            warning: OnceLock::new(),
            peer,
        }))
    }

    pub fn deadline(&self) -> Instant {
        self.0.deadline
    }

    /// Return `true` if the peer fully disconnected (normal `SHUT_WR` remains valid).
    pub fn peer_disconnected(&self) -> bool {
        let Some(peer) = &self.0.peer else {
            return false;
        };
        let Some(stream) = peer.stream.upgrade() else {
            return true;
        };
        let mut pfd = libc::pollfd {
            fd: stream.as_raw_fd(),
            events: 0,
            revents: 0,
        };
        loop {
            let ready = unsafe { libc::poll(&mut pfd, 1, 0) };
            if ready < 0
                && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
            {
                continue;
            }
            return ready > 0 && (pfd.revents & (libc::POLLHUP | libc::POLLERR)) != 0;
        }
    }

    /// Cheap deadline and phase check without polling the peer socket.
    pub fn is_expired(&self) -> bool {
        match self.0.phase.load(Ordering::Acquire) {
            REQUEST_EXPIRED => true,
            REQUEST_STARTED => false,
            _ => Instant::now() >= self.0.deadline,
        }
    }

    pub(super) fn is_disconnected_or_expired(&self) -> bool {
        if self.is_expired() {
            self.cancel_if_pending();
            return true;
        }
        if !self.is_started() && self.peer_disconnected() {
            self.cancel_if_pending();
            return true;
        }
        false
    }

    /// Mark a pending request as started locally unless expired, disconnected, or forwarded.
    pub fn begin(&self) -> bool {
        match self.0.phase.load(Ordering::Acquire) {
            REQUEST_STARTED => return true,
            REQUEST_EXPIRED | REQUEST_FORWARDED => return false,
            _ => {}
        }
        if Instant::now() >= self.0.deadline || self.peer_disconnected() {
            self.cancel_if_pending();
            return false;
        }
        match self.0.phase.compare_exchange(
            REQUEST_PENDING,
            REQUEST_STARTED,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => true,
            Err(current) => current == REQUEST_STARTED,
        }
    }

    /// Take over a started request's socket, for a reply without a deadline. Drop the
    /// request's reply sender afterwards, so its handler exits without answering.
    pub fn detach(&self) -> Option<Arc<UnixStream>> {
        let stream = self.0.peer.as_ref()?.stream.upgrade()?;
        self.0
            .phase
            .compare_exchange(
                REQUEST_STARTED,
                REQUEST_DETACHED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
            .then_some(stream)
    }

    pub(super) fn is_detached(&self) -> bool {
        self.0.phase.load(Ordering::Acquire) == REQUEST_DETACHED
    }

    /// Mark a pending request as handed off to a downstream local daemon so a
    /// local deadline expiry never falsely reports `not_started`.
    pub fn mark_forwarded(&self) -> bool {
        match self.0.phase.load(Ordering::Acquire) {
            REQUEST_FORWARDED => {
                return Instant::now() < self.0.deadline && !self.peer_disconnected();
            }
            REQUEST_EXPIRED | REQUEST_STARTED => return false,
            _ => {}
        }
        if Instant::now() >= self.0.deadline || self.peer_disconnected() {
            self.cancel_if_pending();
            return false;
        }
        match self.0.phase.compare_exchange(
            REQUEST_PENDING,
            REQUEST_FORWARDED,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => true,
            Err(current) => {
                current == REQUEST_FORWARDED
                    && Instant::now() < self.0.deadline
                    && !self.peer_disconnected()
            }
        }
    }

    /// Mark an already-forwarded request as acknowledged on the daemon so later
    /// expiry reports `started` instead of `unknown` without relaxing pre-ack checks.
    /// Keep the acknowledgement's warning in case the final reply arrives too late.
    pub fn mark_forwarded_started(&self, warning: Option<&str>) {
        if let Some(warning) = warning {
            self.record_warning(warning);
        }
        self.start_forwarded();
    }

    /// Keep a warning for a caller that is answered before the final reply arrives.
    pub fn record_warning(&self, warning: &str) {
        let _ = self.0.warning.set(warning.to_owned());
    }

    fn start_forwarded(&self) {
        let _ = self.0.phase.compare_exchange(
            REQUEST_FORWARDED,
            REQUEST_STARTED,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    /// Record a live creation and pass its receipt to the caller. The daemon calls
    /// this when it commits; a forwarder calls it when the daemon's receipt arrives.
    pub fn record_started(&self, ids: CommittedCreation) {
        if self.0.started.set(ids).is_err() {
            return;
        }
        self.start_forwarded();
        if let Some(peer) = &self.0.peer
            && peer.receipts
            && let Some(stream) = peer.stream.upgrade()
        {
            // The first bytes on this socket always fit its send buffer, so this
            // neither blocks the daemon's owner thread nor writes a partial line.
            let line = receipt_line(ids);
            unsafe {
                libc::send(
                    stream.as_raw_fd(),
                    line.as_ptr().cast(),
                    line.len(),
                    libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
                );
            }
        }
        self.0.recorded.notify(usize::MAX);
    }

    /// Wait until the requested creation is live. Never finishes for other requests.
    pub async fn created(&self) -> CommittedCreation {
        loop {
            let recorded = self.0.recorded.listen();
            if let Some(ids) = self.started_ids() {
                return ids;
            }
            recorded.await;
        }
    }

    pub fn started_ids(&self) -> Option<CommittedCreation> {
        self.0.started.get().copied()
    }

    pub(super) fn started_warning(&self) -> Option<&str> {
        self.0.warning.get().map(String::as_str)
    }

    pub(super) fn is_started(&self) -> bool {
        self.0.phase.load(Ordering::Acquire) == REQUEST_STARTED
    }

    pub(super) fn is_expired_phase(&self) -> bool {
        self.0.phase.load(Ordering::Acquire) == REQUEST_EXPIRED
    }

    pub(super) fn remaining(&self) -> Duration {
        self.0.deadline.saturating_duration_since(Instant::now())
    }

    /// Expire a request that was not sent or started. Returns `true` if it never will be,
    /// including when it had already expired.
    pub fn withdraw(&self) -> bool {
        self.cancel_if_pending() || self.is_expired_phase()
    }

    /// Stop waiting for this request and report what is known about it.
    pub fn abandon(&self) -> RequestTimeout {
        if self.withdraw() {
            return RequestTimeout::not_started_with("Request canceled");
        }
        let created = self.started_ids();
        if created.is_none() && self.is_started() {
            return RequestTimeout::started(None);
        }
        RequestTimeout::disconnected(created, "the client stopped waiting for its reply")
    }

    /// Return `true` if cancellation won the race with the handler and forwarder.
    pub fn cancel_if_pending(&self) -> bool {
        self.0
            .phase
            .compare_exchange(
                REQUEST_PENDING,
                REQUEST_EXPIRED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }
}
