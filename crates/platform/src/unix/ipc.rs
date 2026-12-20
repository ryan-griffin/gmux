use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Write},
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    os::unix::{
        fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

// Leave time for durable execution saves and GTK organization updates.
const SERVER_RESPONSE_TIMEOUT: Duration = gmux_protocol::network::CONTROL_TIMEOUT
    .saturating_add(gmux_protocol::network::TIMEOUT)
    .saturating_add(gmux_protocol::network::TIMEOUT);

const SERVER_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum reply line size for local Unix IPC (matches the stream packet bound).
pub const MAX_REPLY_BYTES: usize = gmux_protocol::transport::MAX_PACKET;

/// Allow a control reply to arrive after the server's response deadline.
pub const RESPONSE_TIMEOUT: Duration =
    SERVER_RESPONSE_TIMEOUT.saturating_add(Duration::from_secs(1));
/// Leave a margin over the shared network setup deadline for a control write.
pub const REQUEST_TIMEOUT: Duration =
    gmux_protocol::network::TIMEOUT.saturating_add(Duration::from_secs(1));

/// Coalesced, nonblocking notifications for a poll loop or GLib fd source.
#[derive(Clone)]
pub struct Wake(Arc<OwnedFd>);

impl Wake {
    pub fn new() -> std::io::Result<Self> {
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self(Arc::new(unsafe { OwnedFd::from_raw_fd(fd) })))
    }

    pub fn notify(&self) {
        let value = 1u64;
        loop {
            let result = unsafe { libc::write(self.as_raw_fd(), (&value as *const u64).cast(), 8) };
            if result >= 0
                || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
            {
                break;
            }
        }
    }

    pub fn drain(&self) {
        let mut value = 0u64;
        loop {
            let result =
                unsafe { libc::read(self.as_raw_fd(), (&mut value as *mut u64).cast(), 8) };
            if result >= 0
                || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
            {
                break;
            }
        }
    }
}

impl AsRawFd for Wake {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

/// Shared admission for local handlers and directly dispatched remote controls.
#[derive(Clone, Default)]
pub struct ControlAdmission(Arc<std::sync::atomic::AtomicUsize>);
pub struct ControlSlot(ControlAdmission);
impl ControlAdmission {
    pub fn acquire(&self) -> Option<ControlSlot> {
        use std::sync::atomic::Ordering;
        self.0
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |active| {
                (active < 64).then_some(active + 1)
            })
            .ok()
            .map(|_| ControlSlot(self.clone()))
    }
}
impl Drop for ControlSlot {
    fn drop(&mut self) {
        self.0.0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

const REQUEST_PENDING: u8 = 0;
const REQUEST_FORWARDED: u8 = 1;
const REQUEST_STARTED: u8 = 2;
const REQUEST_EXPIRED: u8 = 3;
const MAX_REQUEST_BYTES: usize = 1_048_576;
const DEADLINE_FIELD: &str = "_gmux_deadline_ns";
const NOTIFY_STARTED_FIELD: &str = "_gmux_notify_started";
const STARTED_RDHUP_FIELD: &str = "_gmux_started_rdhup";
const DEADLINE_PREFIX: &str = "{\"_gmux_deadline_ns\":";
const NOTIFY_STARTED_PREFIX: &str = "\"_gmux_notify_started\":true";
const STARTED_RDHUP_PREFIX: &str = "\"_gmux_started_rdhup\":true";
const _: () = assert!(STARTED_RDHUP_PREFIX.len() <= NOTIFY_STARTED_PREFIX.len());
// Extra bytes allowed solely for canonical internal metadata prefixes:
// `"_gmux_deadline_ns":<u64>,` and optional `"_gmux_notify_started":true,`
// or `"_gmux_started_rdhup":true,`.
// The leading `{` is already counted in MAX_REQUEST_BYTES.
const MAX_METADATA_PREFIX_BYTES: usize =
    DEADLINE_PREFIX.len() - 1 + 20 + 1 + NOTIFY_STARTED_PREFIX.len() + 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StartedNotify {
    None,
    /// `_gmux_notify_started:true`: emit early progress and retain SHUT_WR half-close.
    KeepHalfClose,
    /// `_gmux_started_rdhup:true`: emit early progress and treat SHUT_WR (POLLRDHUP)
    /// before claim as upstream cancellation while keeping the read side open.
    CancelOnRdhup,
}

/// Actionable classification of a local Unix IPC timeout or expiry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeoutOutcome {
    /// Definitively expired or failed to connect before starting; safe to retry.
    NotStarted,
    /// Started on the daemon (with committed IDs when known); do not retry blindly.
    Started,
    /// May have been accepted or started across a disconnect or forwarding race.
    Unknown,
}

/// Copyable identifiers for a committed tab creation (avoids JSON work on the PTY thread).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StartedIds {
    pub daemon: gmux_protocol::model::DaemonId,
    pub tab: u64,
    pub pane: u64,
}

/// Structured timeout error preserved across local Unix transport, CLI, and GTK forwarding.
#[derive(Clone, Debug)]
pub struct RequestTimeout {
    pub outcome: TimeoutOutcome,
    pub message: String,
    pub started: Option<StartedIds>,
}

impl RequestTimeout {
    pub fn not_started() -> Self {
        Self::not_started_with("Request expired before starting; safe to retry")
    }

    pub fn not_started_with(message: impl Into<String>) -> Self {
        Self {
            outcome: TimeoutOutcome::NotStarted,
            message: message.into(),
            started: None,
        }
    }

    pub fn started(ids: Option<StartedIds>) -> Self {
        let message = match ids {
            Some(ids) => format!(
                "Request started but did not finish in time; check state before retrying (tab {}, pane {})",
                ids.tab, ids.pane
            ),
            None => {
                "Request started but did not finish in time; check state before retrying".into()
            }
        };
        Self {
            outcome: TimeoutOutcome::Started,
            message,
            started: ids,
        }
    }

    pub fn unknown() -> Self {
        Self {
            outcome: TimeoutOutcome::Unknown,
            message: "Timed out waiting for a reply; the request may have started. Check state before retrying".into(),
            started: None,
        }
    }

    /// Classify a post-send Unix socket I/O disconnect, preserving committed IDs when known.
    pub fn from_disconnect(error: &std::io::Error, ids: Option<StartedIds>) -> Option<Self> {
        let detail = match error.kind() {
            std::io::ErrorKind::BrokenPipe => "the connection broke before finishing the request",
            std::io::ErrorKind::ConnectionReset => "the connection was reset by the peer",
            std::io::ErrorKind::ConnectionAborted => "the connection was aborted by the peer",
            std::io::ErrorKind::UnexpectedEof => {
                "the connection closed before completing the reply"
            }
            std::io::ErrorKind::WriteZero => "the connection closed before sending the request",
            _ => return None,
        };
        Some(Self::disconnected(ids, detail))
    }

    pub fn disconnected(ids: Option<StartedIds>, detail: &str) -> Self {
        match ids {
            Some(ids) => Self {
                outcome: TimeoutOutcome::Started,
                message: format!(
                    "Request started but {detail}; check state before retrying (tab {}, pane {})",
                    ids.tab, ids.pane
                ),
                started: Some(ids),
            },
            None => Self {
                outcome: TimeoutOutcome::Unknown,
                message: format!(
                    "Request may have started because {detail}; check state before retrying"
                ),
                started: None,
            },
        }
    }

    pub fn with_detail(mut self, detail: &str) -> Self {
        self.message.push_str("; ");
        self.message.push_str(detail);
        self
    }

    pub fn to_json(&self) -> Value {
        let mut value = serde_json::json!({
            "error": self.message,
            "outcome": self.outcome,
        });
        if let Some(ids) = self.started {
            let object = value.as_object_mut().unwrap();
            object.insert("daemon".into(), serde_json::json!(ids.daemon));
            object.insert("tab".into(), serde_json::json!(ids.tab));
            object.insert("pane".into(), serde_json::json!(ids.pane));
        }
        value
    }
}

impl std::fmt::Display for RequestTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RequestTimeout {}

/// Serialize an error for a local Unix control reply, preserving timeout metadata.
pub fn error_response(error: &anyhow::Error) -> Value {
    error.downcast_ref::<RequestTimeout>().map_or_else(
        || serde_json::json!({"error": error.to_string()}),
        RequestTimeout::to_json,
    )
}

/// Enrich a failed local Unix reply decode with structured timeout metadata
/// without scanning or re-parsing successful replies.
pub fn decode_response<T>(
    bytes: &[u8],
    decode: impl FnOnce(&[u8]) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    decode(bytes).map_err(|error| timeout_from_response(bytes).map_or(error, Into::into))
}

/// Parse an untyped local Unix control reply once, preserving timeout metadata on errors.
pub fn parse_response(bytes: &[u8]) -> anyhow::Result<Value> {
    decode_response(bytes, |bytes| {
        let value = gmux_protocol::json::parse(bytes)?;
        gmux_protocol::network::check_error(&value)?;
        Ok(value)
    })
}

fn timeout_from_response(bytes: &[u8]) -> Option<RequestTimeout> {
    #[derive(serde::Deserialize)]
    struct TimeoutEnvelope {
        error: Value,
        outcome: TimeoutOutcome,
        daemon: Option<gmux_protocol::model::DaemonId>,
        tab: Option<u64>,
        pane: Option<u64>,
    }
    let envelope: TimeoutEnvelope = serde_json::from_slice(bytes).ok()?;
    let message = envelope
        .error
        .as_str()
        .unwrap_or("Request failed")
        .to_owned();
    let started = match (envelope.daemon, envelope.tab, envelope.pane) {
        (Some(daemon), Some(tab), Some(pane)) => Some(StartedIds { daemon, tab, pane }),
        _ => None,
    };
    Some(RequestTimeout {
        outcome: envelope.outcome,
        message,
        started,
    })
}

/// Shared deadline policy for synchronous and asynchronous local Unix IPC calls.
#[derive(Clone, Copy, Debug)]
pub struct UnixDeadlines {
    pub start: Instant,
    pub read: Instant,
}

impl UnixDeadlines {
    pub fn new(state: &RequestState) -> Self {
        let now = Instant::now();
        // The daemon enforces the start deadline. Keep the reply channel open for claimed work.
        let read = now + RESPONSE_TIMEOUT;
        let start = state.deadline().min(read);
        Self { start, read }
    }

    pub fn write_deadline(&self, now: Instant) -> Instant {
        (now + REQUEST_TIMEOUT).min(self.start)
    }
}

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

    pub fn check(&self) -> anyhow::Result<()> {
        if let Some(cancellation) = &self.cancellation {
            cancellation.check()?;
        }
        if let Some(state) = &self.state
            && state.is_expired()
        {
            return Err(RequestTimeout::not_started().into());
        }
        Ok(())
    }

    /// Mark a non-forwarded request as started unless cancelled or expired.
    pub fn begin(&self) -> anyhow::Result<()> {
        if let Some(cancellation) = &self.cancellation {
            cancellation.check()?;
        }
        if let Some(state) = &self.state
            && !state.begin()
        {
            return Err(RequestTimeout::not_started().into());
        }
        Ok(())
    }

    pub fn without_state(&self) -> Self {
        Self {
            cancellation: self.cancellation.clone(),
            state: None,
        }
    }
}

/// Coordinates timeout expiry between the IPC server thread and a handler
/// before work begins. Once [`Self::begin`] succeeds, timeout expiry no longer
/// cancels the in-progress work. Forwarded requests transition via
/// [`Self::mark_forwarded`] so timeout expiry reports a conservative outcome
/// instead of claiming the downstream never started.
#[derive(Clone)]
pub struct RequestState(Arc<RequestStateInner>);

struct RequestStateInner {
    phase: AtomicU8,
    deadline: Instant,
    started: std::sync::OnceLock<StartedIds>,
    peer: Option<std::sync::Weak<UnixStream>>,
    disconnect_on_rdhup: bool,
}

impl RequestState {
    /// Start a fresh deadline window for an originating local Unix request.
    pub fn originating() -> Self {
        Self::with_deadline(Instant::now() + SERVER_RESPONSE_TIMEOUT)
    }

    pub fn with_deadline(deadline: Instant) -> Self {
        Self(Arc::new(RequestStateInner {
            phase: AtomicU8::new(REQUEST_PENDING),
            deadline,
            started: std::sync::OnceLock::new(),
            peer: None,
            disconnect_on_rdhup: false,
        }))
    }

    fn with_peer(
        deadline: Instant,
        peer: std::sync::Weak<UnixStream>,
        disconnect_on_rdhup: bool,
    ) -> Self {
        Self(Arc::new(RequestStateInner {
            phase: AtomicU8::new(REQUEST_PENDING),
            deadline,
            started: std::sync::OnceLock::new(),
            peer: Some(peer),
            disconnect_on_rdhup,
        }))
    }

    pub fn deadline(&self) -> Instant {
        self.0.deadline
    }

    pub fn peer_stream(&self) -> Option<Arc<UnixStream>> {
        self.0.peer.as_ref()?.upgrade()
    }

    /// Return the peer socket to watch with `POLLRDHUP` while an opted-in
    /// request remains unclaimed, cancelling immediately if already dropped.
    pub fn rdhup_peer(&self) -> Option<Arc<UnixStream>> {
        if !self.0.disconnect_on_rdhup || self.is_started() || self.is_expired_phase() {
            return None;
        }
        let weak = self.0.peer.as_ref()?;
        match weak.upgrade() {
            Some(stream) => Some(stream),
            None => {
                self.cancel_if_pending();
                None
            }
        }
    }

    pub fn peer_disconnected(&self) -> bool {
        let Some(weak) = &self.0.peer else {
            return false;
        };
        let Some(stream) = weak.upgrade() else {
            return true;
        };
        let rdhup = if self.0.disconnect_on_rdhup {
            libc::POLLRDHUP
        } else {
            0
        };
        let mut pfd = libc::pollfd {
            fd: stream.as_raw_fd(),
            events: rdhup,
            revents: 0,
        };
        loop {
            let ready = unsafe { libc::poll(&mut pfd, 1, 0) };
            if ready < 0
                && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
            {
                continue;
            }
            return ready > 0 && (pfd.revents & (libc::POLLHUP | libc::POLLERR | rdhup)) != 0;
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

    fn is_disconnected_or_expired(&self) -> bool {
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

    /// Mark a pending request as started locally unless expired, cancelled, or forwarded.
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
    pub fn mark_forwarded_started(&self) {
        let mut phase = self.0.phase.load(Ordering::Acquire);
        while phase == REQUEST_FORWARDED {
            match self.0.phase.compare_exchange_weak(
                REQUEST_FORWARDED,
                REQUEST_STARTED,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(current) => phase = current,
            }
        }
    }

    /// Record committed tab/pane IDs learned before completion or timeout.
    pub fn record_started(&self, ids: StartedIds) {
        let _ = self.0.started.set(ids);
    }

    pub fn started_ids(&self) -> Option<StartedIds> {
        self.0.started.get().copied()
    }

    fn is_started(&self) -> bool {
        self.0.phase.load(Ordering::Acquire) == REQUEST_STARTED
    }

    fn is_expired_phase(&self) -> bool {
        self.0.phase.load(Ordering::Acquire) == REQUEST_EXPIRED
    }

    fn remaining(&self) -> Duration {
        self.0.deadline.saturating_duration_since(Instant::now())
    }

    /// Returns true if cancellation won the race with the handler and forwarder.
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

fn monotonic_now_ns() -> Option<u64> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) } != 0 {
        return None;
    }
    u64::try_from(time.tv_sec)
        .ok()
        .and_then(|s| s.checked_mul(1_000_000_000))
        .and_then(|ns| ns.checked_add(time.tv_nsec as u64))
}

/// Encode a local Unix IPC request line, carrying the caller's remaining
/// monotonic deadline so forwarded requests cannot reset the daemon timeout.
pub fn encode_request(
    body: &impl serde::Serialize,
    state: Option<&RequestState>,
) -> anyhow::Result<Vec<u8>> {
    encode_request_with_options(body, state, StartedNotify::None)
}

/// Encode a local Unix IPC request line that also opts into a single early
/// `{"started":...}` progress line once live execution commits.
pub fn encode_request_with_started(
    body: &impl serde::Serialize,
    state: &RequestState,
) -> anyhow::Result<Vec<u8>> {
    encode_request_with_options(body, Some(state), StartedNotify::KeepHalfClose)
}

/// Encode a local Unix IPC request line that opts into a single early
/// `{"started":...}` progress line and treats peer `SHUT_WR` (`POLLRDHUP`)
/// before claim as cancellation while keeping the reply direction open.
pub fn encode_request_with_started_cancel(
    body: &impl serde::Serialize,
    state: &RequestState,
) -> anyhow::Result<Vec<u8>> {
    encode_request_with_options(body, Some(state), StartedNotify::CancelOnRdhup)
}

fn encode_request_with_options(
    body: &impl serde::Serialize,
    state: Option<&RequestState>,
    started: StartedNotify,
) -> anyhow::Result<Vec<u8>> {
    #[derive(serde::Serialize)]
    struct RequestEnvelope<'a, T> {
        _gmux_deadline_ns: u64,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        _gmux_notify_started: bool,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        _gmux_started_rdhup: bool,
        #[serde(flatten)]
        body: &'a T,
    }
    let mut bytes = if let Some(state) = state {
        // Sample in this order so scheduling and serialization can only shorten the deadline.
        let now =
            monotonic_now_ns().ok_or_else(|| anyhow::anyhow!("Monotonic clock unavailable"))?;
        let remaining = state.remaining();
        if remaining.is_zero() || state.is_expired() {
            return Err(RequestTimeout::not_started().into());
        }
        let deadline = now
            .checked_add(u64::try_from(remaining.as_nanos())?)
            .ok_or_else(|| anyhow::anyhow!("Invalid request deadline"))?;
        serde_json::to_vec(&RequestEnvelope {
            _gmux_deadline_ns: deadline,
            _gmux_notify_started: started == StartedNotify::KeepHalfClose,
            _gmux_started_rdhup: started == StartedNotify::CancelOnRdhup,
            body,
        })?
    } else {
        anyhow::ensure!(
            started == StartedNotify::None,
            "Started notifications require a deadline"
        );
        serde_json::to_vec(body)?
    };
    bytes.push(b'\n');
    Ok(bytes)
}

fn canonical_metadata_prefix_len(line: &str) -> Option<usize> {
    let rest = line.strip_prefix(DEADLINE_PREFIX)?;
    let digits_len = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits_len == 0 || digits_len > 20 {
        return None;
    }
    let (digits, after_digits) = rest.split_at(digits_len);
    if digits_len > 1 && digits.starts_with('0') {
        return None;
    }
    if after_digits.starts_with('}') {
        return Some(DEADLINE_PREFIX.len() - 1 + digits_len);
    }
    let after_comma = after_digits.strip_prefix(',')?;
    let deadline_len = DEADLINE_PREFIX.len() - 1 + digits_len + 1;
    for flag_prefix in [NOTIFY_STARTED_PREFIX, STARTED_RDHUP_PREFIX] {
        if let Some(after_flag) = after_comma.strip_prefix(flag_prefix) {
            if after_flag.starts_with(',') {
                return Some(deadline_len + flag_prefix.len() + 1);
            }
            if after_flag.starts_with('}') {
                return Some(deadline_len + flag_prefix.len());
            }
        }
    }
    Some(deadline_len)
}

#[cfg(test)]
fn canonical_deadline_prefix_len(line: &str) -> Option<usize> {
    canonical_metadata_prefix_len(line)
}

fn parse_request_line(
    line: &str,
    max_timeout: Duration,
) -> Result<Option<(Value, Instant, Instant, StartedNotify)>, &'static str> {
    let metadata_bytes = canonical_metadata_prefix_len(line).unwrap_or(0);
    if line.len() - metadata_bytes > MAX_REQUEST_BYTES {
        return Err("Request is too large");
    }
    let mut body =
        gmux_protocol::json::parse(line.as_bytes()).map_err(|_| "Invalid JSON request")?;
    let metadata = extract_metadata(&mut body, max_timeout)?;
    Ok(metadata
        .map(|(start, completion, started_notify)| (body, start, completion, started_notify)))
}

#[cfg(test)]
fn extract_deadline(
    body: &mut Value,
    max_timeout: Duration,
) -> Result<Option<(Instant, Instant)>, &'static str> {
    extract_metadata(body, max_timeout)
        .map(|metadata| metadata.map(|(start, completion, _)| (start, completion)))
}

fn extract_metadata(
    body: &mut Value,
    max_timeout: Duration,
) -> Result<Option<(Instant, Instant, StartedNotify)>, &'static str> {
    let now = Instant::now();
    let completion_deadline = now + max_timeout;
    let Some(object) = body.as_object_mut() else {
        return Ok(Some((
            completion_deadline,
            completion_deadline,
            StartedNotify::None,
        )));
    };
    let notify_field = object.remove(NOTIFY_STARTED_FIELD);
    let rdhup_field = object.remove(STARTED_RDHUP_FIELD);
    if notify_field.is_some() && rdhup_field.is_some() {
        return Err("Invalid request metadata");
    }
    let started_notify = match (notify_field, rdhup_field) {
        (None, None) | (Some(Value::Bool(false)), None) => StartedNotify::None,
        (Some(Value::Bool(true)), None) => StartedNotify::KeepHalfClose,
        (None, Some(Value::Bool(true))) => StartedNotify::CancelOnRdhup,
        _ => return Err("Invalid request metadata"),
    };
    let Some(value) = object.remove(DEADLINE_FIELD) else {
        if started_notify == StartedNotify::CancelOnRdhup {
            return Err("Invalid request metadata");
        }
        return Ok(Some((
            completion_deadline,
            completion_deadline,
            started_notify,
        )));
    };
    let Some(target_ns) = value.as_u64() else {
        return Err("Invalid request deadline");
    };
    let now_ns = monotonic_now_ns().ok_or("Monotonic clock unavailable")?;
    let remaining = Duration::from_nanos(target_ns.saturating_sub(now_ns));
    if remaining.is_zero() {
        return Ok(None);
    }
    Ok(Some((
        now + remaining.min(max_timeout),
        completion_deadline,
        started_notify,
    )))
}

enum CommittedNotice {
    Ids,
    Tab(String),
}

enum ReplyMessage {
    Committed {
        ids: StartedIds,
        notice: Option<CommittedNotice>,
    },
    Final(Value),
}

/// Sends an optional committed-creation notice followed by the final reply.
#[derive(Clone)]
pub struct ReplySender {
    sender: mpsc::SyncSender<ReplyMessage>,
    notify_started: bool,
}

impl ReplySender {
    /// Report whether the caller opted into an early `started` notification.
    pub fn wants_started(&self) -> bool {
        self.notify_started
    }

    /// Record committed tab/pane IDs nonblockingly. JSON serialization runs on
    /// the IPC server thread and only when the caller opted in.
    pub fn send_committed(&self, ids: StartedIds, notify_name: Option<String>) {
        let notice = self
            .notify_started
            .then(|| notify_name.map_or(CommittedNotice::Ids, CommittedNotice::Tab));
        let _ = self
            .sender
            .try_send(ReplyMessage::Committed { ids, notice });
    }

    pub fn send(&self, value: Value) -> Result<(), mpsc::SendError<Value>> {
        self.sender
            .send(ReplyMessage::Final(value))
            .map_err(|error| match error.0 {
                ReplyMessage::Final(value) => mpsc::SendError(value),
                ReplyMessage::Committed { .. } => mpsc::SendError(Value::Null),
            })
    }

    pub fn try_send(&self, value: Value) -> Result<(), mpsc::TrySendError<Value>> {
        self.sender
            .try_send(ReplyMessage::Final(value))
            .map_err(|error| match error {
                mpsc::TrySendError::Full(ReplyMessage::Final(v)) => mpsc::TrySendError::Full(v),
                mpsc::TrySendError::Disconnected(ReplyMessage::Final(v)) => {
                    mpsc::TrySendError::Disconnected(v)
                }
                mpsc::TrySendError::Full(ReplyMessage::Committed { .. }) => {
                    mpsc::TrySendError::Full(Value::Null)
                }
                mpsc::TrySendError::Disconnected(ReplyMessage::Committed { .. }) => {
                    mpsc::TrySendError::Disconnected(Value::Null)
                }
            })
    }
}

/// Receiver paired with [`ReplySender`] for tests and internal server threads.
pub struct ReplyReceiver(mpsc::Receiver<ReplyMessage>);

impl ReplyReceiver {
    pub fn recv(&self) -> Result<Value, mpsc::RecvError> {
        loop {
            if let ReplyMessage::Final(value) = self.0.recv()? {
                return Ok(value);
            }
        }
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Result<Value, mpsc::RecvTimeoutError> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if let ReplyMessage::Final(value) = self.0.recv_timeout(remaining)? {
                return Ok(value);
            }
        }
    }

    pub fn try_recv(&self) -> Result<Value, mpsc::TryRecvError> {
        loop {
            if let ReplyMessage::Final(value) = self.0.try_recv()? {
                return Ok(value);
            }
        }
    }
}

pub fn reply_channel() -> (ReplySender, ReplyReceiver) {
    let (sender, receiver) = mpsc::sync_channel(2);
    (
        ReplySender {
            sender,
            notify_started: false,
        },
        ReplyReceiver(receiver),
    )
}

fn timeout_reply(state: &RequestState, started_ids: Option<StartedIds>) -> Value {
    let ids = started_ids.or_else(|| state.started_ids());
    if state.is_started() || ids.is_some() {
        RequestTimeout::started(ids).to_json()
    } else if state.is_expired_phase() {
        RequestTimeout::not_started().to_json()
    } else {
        RequestTimeout::unknown().to_json()
    }
}

fn encode_started_line(ids: StartedIds, notice: &CommittedNotice) -> Option<Vec<u8>> {
    #[derive(serde::Serialize)]
    struct StartedEnvelope<'a> {
        started: StartedWire<'a>,
    }
    #[derive(serde::Serialize)]
    struct StartedWire<'a> {
        daemon: gmux_protocol::model::DaemonId,
        tab: u64,
        pane: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<&'a str>,
    }
    let mut bytes = serde_json::to_vec(&StartedEnvelope {
        started: StartedWire {
            daemon: ids.daemon,
            tab: ids.tab,
            pane: ids.pane,
            name: match notice {
                CommittedNotice::Tab(name) => Some(name.as_str()),
                CommittedNotice::Ids => None,
            },
        },
    })
    .ok()?;
    bytes.push(b'\n');
    Some(bytes)
}

/// Write an early progress line under an absolute deadline without toggling
/// `O_NONBLOCK` on the shared server socket.
fn write_progress_with_deadline(stream: &UnixStream, mut bytes: &[u8], deadline: Instant) -> bool {
    while !bytes.is_empty() {
        if Instant::now() >= deadline {
            return false;
        }
        let n = unsafe {
            libc::send(
                stream.as_raw_fd(),
                bytes.as_ptr().cast(),
                bytes.len(),
                libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
            )
        };
        if n > 0 {
            bytes = &bytes[n as usize..];
            continue;
        }
        if n == 0 {
            return false;
        }
        let error = std::io::Error::last_os_error();
        match error.kind() {
            std::io::ErrorKind::Interrupted => continue,
            std::io::ErrorKind::WouldBlock => {
                if wait_fd(
                    stream.as_raw_fd(),
                    libc::POLLOUT,
                    deadline,
                    None,
                    i32::MAX,
                    || RequestTimeout::started(None),
                )
                .is_err()
                {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

fn wait_for_reply(
    stream: &UnixStream,
    response: &mpsc::Receiver<ReplyMessage>,
    state: &RequestState,
    completion_deadline: Instant,
    wake: &Wake,
) -> Option<Value> {
    let mut started_ids = state.started_ids();
    let mut timeout = state.remaining();
    loop {
        let result = match response.recv_timeout(timeout) {
            Err(mpsc::RecvTimeoutError::Timeout) if state.cancel_if_pending() => {
                wake.notify();
                return Some(RequestTimeout::not_started().to_json());
            }
            Err(mpsc::RecvTimeoutError::Timeout) if state.is_expired_phase() => {
                return Some(RequestTimeout::not_started().to_json());
            }
            Err(mpsc::RecvTimeoutError::Timeout)
                if state.is_started() && completion_deadline > Instant::now() =>
            {
                response.recv_timeout(completion_deadline.saturating_duration_since(Instant::now()))
            }
            result => result,
        };
        match result {
            Ok(ReplyMessage::Committed { ids, notice }) => {
                started_ids = Some(ids);
                state.record_started(ids);
                if let Some(notice) = notice {
                    if Instant::now() >= completion_deadline {
                        return Some(timeout_reply(state, started_ids));
                    }
                    let write_deadline =
                        (Instant::now() + SERVER_WRITE_TIMEOUT).min(completion_deadline);
                    let bytes = encode_started_line(ids, &notice)?;
                    if !write_progress_with_deadline(stream, &bytes, write_deadline) {
                        return None;
                    }
                }
                timeout = if state.is_started() {
                    completion_deadline.saturating_duration_since(Instant::now())
                } else {
                    state.remaining()
                };
            }
            Ok(ReplyMessage::Final(value)) => return Some(value),
            Err(mpsc::RecvTimeoutError::Disconnected)
                if state.cancel_if_pending() || state.is_expired_phase() =>
            {
                return Some(RequestTimeout::not_started().to_json());
            }
            Err(_) => return Some(timeout_reply(state, started_ids)),
        }
    }
}

pub struct Request {
    pub body: Value,
    pub reply: ReplySender,
    pub state: RequestState,
}
pub struct Server {
    pub receiver: mpsc::Receiver<Request>,
    pub admission: ControlAdmission,
    _socket: SocketCleanup,
    stop: Wake,
    thread: Option<std::thread::JoinHandle<()>>,
}
pub fn socket_path() -> PathBuf {
    std::env::var_os("GMUX_SOCKET")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("XDG_RUNTIME_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    std::env::temp_dir().join(format!("gmux-{}", unsafe { libc::getuid() }))
                })
                .join("gmux.sock")
        })
}

/// Keep the socket inode open while connecting through a short Linux pathname.
pub struct ConnectPath<'a> {
    path: std::borrow::Cow<'a, Path>,
    _socket: Option<std::fs::File>,
}

impl ConnectPath<'_> {
    pub fn as_path(&self) -> &Path {
        &self.path
    }
}

pub fn connect_path(path: &Path) -> std::io::Result<ConnectPath<'_>> {
    use std::os::unix::fs::OpenOptionsExt;
    if std::os::unix::net::SocketAddr::from_pathname(path).is_ok() {
        return Ok(ConnectPath {
            path: path.into(),
            _socket: None,
        });
    }
    let socket = std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_PATH)
        .open(path)?;
    Ok(ConnectPath {
        path: PathBuf::from(format!("/proc/self/fd/{}", socket.as_raw_fd())).into(),
        _socket: Some(socket),
    })
}

/// Outcome of a single nonblocking local `AF_UNIX` connect attempt.
pub enum ConnectAttempt {
    Connected(UnixStream),
    /// Peer listen backlog is full (`EAGAIN`): server is present, retry within deadline.
    Retry,
    /// Connect handshake in progress (`EINPROGRESS`).
    InProgress(UnixStream),
}

/// Perform one nonblocking local Unix connect attempt while preserving
/// long socket paths and `NotFound` / `ConnectionRefused` errors.
pub fn connect_unix_attempt(path: &Path) -> std::io::Result<ConnectAttempt> {
    let target = connect_path(path)?;
    let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
    socket.set_nonblocking(true)?;
    let addr = socket2::SockAddr::unix(target.as_path())?;
    match socket.connect(&addr) {
        Ok(()) => Ok(ConnectAttempt::Connected(UnixStream::from(OwnedFd::from(
            socket,
        )))),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(ConnectAttempt::Retry),
        Err(error) if error.raw_os_error() == Some(libc::EINPROGRESS) => Ok(
            ConnectAttempt::InProgress(UnixStream::from(OwnedFd::from(socket))),
        ),
        Err(error) => Err(error),
    }
}

fn wait_fd(
    fd: RawFd,
    events: libc::c_short,
    deadline: Instant,
    cancellation: Option<&Cancellation>,
    max_slice_ms: i32,
    on_timeout: impl FnOnce() -> RequestTimeout,
) -> anyhow::Result<()> {
    let mut pfd = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    loop {
        if let Some(c) = cancellation {
            c.check()?;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(on_timeout().into());
        }
        let ms = remaining
            .as_nanos()
            .div_ceil(1_000_000)
            .min(max_slice_ms as u128) as i32;
        let ready = unsafe { libc::poll(&mut pfd, 1, ms) };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        if ready > 0 {
            if let Some(c) = cancellation {
                c.check()?;
            }
            return Ok(());
        }
    }
}

fn finish_in_progress_connect(
    stream: UnixStream,
    deadline: Instant,
    cancellation: Option<&Cancellation>,
) -> anyhow::Result<UnixStream> {
    wait_fd(
        stream.as_raw_fd(),
        libc::POLLOUT,
        deadline,
        cancellation,
        25,
        || {
            RequestTimeout::not_started_with(
                "Timed out connecting to gmux before sending request; safe to retry",
            )
        },
    )?;
    if let Some(error) = socket2::SockRef::from(&stream).take_error()? {
        return Err(error.into());
    }
    Ok(stream)
}

fn write_all_with_deadline(
    stream: &mut UnixStream,
    mut bytes: &[u8],
    deadline: Instant,
    cancellation: Option<&Cancellation>,
    started: Option<StartedIds>,
) -> anyhow::Result<()> {
    while !bytes.is_empty() {
        if let Some(c) = cancellation {
            c.check()?;
        }
        if Instant::now() >= deadline {
            return Err(RequestTimeout::unknown().into());
        }
        match stream.write(bytes) {
            Ok(0) => {
                if let Some(c) = cancellation {
                    c.check()?;
                }
                return Err(RequestTimeout::disconnected(
                    started,
                    "the connection closed before sending the request",
                )
                .into());
            }
            Ok(written) => bytes = &bytes[written..],
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                wait_fd(
                    stream.as_raw_fd(),
                    libc::POLLOUT,
                    deadline,
                    cancellation,
                    i32::MAX,
                    RequestTimeout::unknown,
                )?;
            }
            Err(error) => {
                if let Some(c) = cancellation {
                    c.check()?;
                }
                return Err(RequestTimeout::from_disconnect(&error, started)
                    .map_or_else(|| anyhow::Error::from(error), Into::into));
            }
        }
    }
    Ok(())
}

fn read_line_with_deadline(
    stream: &mut UnixStream,
    limit: usize,
    deadline: Instant,
    cancellation: Option<&Cancellation>,
    started: Option<StartedIds>,
) -> anyhow::Result<Vec<u8>> {
    use std::io::Read;
    let mut response = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        if let Some(c) = cancellation {
            c.check()?;
        }
        if Instant::now() >= deadline {
            return Err(match started {
                Some(_) => RequestTimeout::started(started),
                None => RequestTimeout::unknown(),
            }
            .into());
        }
        let avail = (limit + 1 - response.len()).min(buf.len());
        match stream.read(&mut buf[..avail]) {
            Ok(0) => {
                if let Some(c) = cancellation {
                    c.check()?;
                }
                let detail = if response.is_empty() {
                    "the connection closed before receiving a reply"
                } else {
                    "the connection closed before completing the reply"
                };
                return Err(RequestTimeout::disconnected(started, detail).into());
            }
            Ok(read) => {
                let chunk = &buf[..read];
                if let Some(end) = chunk.iter().position(|&b| b == b'\n') {
                    response.extend_from_slice(&chunk[..=end]);
                    break;
                }
                response.extend_from_slice(chunk);
                anyhow::ensure!(response.len() <= limit, "Invalid or oversized reply");
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                wait_fd(
                    stream.as_raw_fd(),
                    libc::POLLIN,
                    deadline,
                    cancellation,
                    i32::MAX,
                    || match started {
                        Some(_) => RequestTimeout::started(started),
                        None => RequestTimeout::unknown(),
                    },
                )?;
            }
            Err(error) => {
                if let Some(c) = cancellation {
                    c.check()?;
                }
                return Err(RequestTimeout::from_disconnect(&error, started)
                    .map_or_else(|| anyhow::Error::from(error), Into::into));
            }
        }
    }
    anyhow::ensure!(
        response.len() <= limit && response.last() == Some(&b'\n'),
        "Invalid or oversized reply"
    );
    Ok(response)
}

fn connect_with_deadline(
    path: &Path,
    deadline: Instant,
    cancellation: Option<&Cancellation>,
    allow_absent: bool,
) -> anyhow::Result<Option<UnixStream>> {
    let mut backoff = Duration::from_millis(2);
    loop {
        if let Some(c) = cancellation {
            c.check()?;
        }
        if Instant::now() >= deadline {
            return Err(RequestTimeout::not_started_with(
                "Timed out connecting to gmux before sending request; safe to retry",
            )
            .into());
        }
        match connect_unix_attempt(path) {
            Ok(ConnectAttempt::Connected(stream)) => {
                return Ok(Some(stream));
            }
            Ok(ConnectAttempt::Retry) => {
                let wait_until = (Instant::now() + backoff).min(deadline);
                let cancelled = match cancellation {
                    Some(c) => c.wait_deadline(wait_until),
                    None => {
                        std::thread::sleep(wait_until.saturating_duration_since(Instant::now()));
                        false
                    }
                };
                if cancelled {
                    anyhow::bail!("Request canceled");
                }
                backoff = (backoff * 2).min(Duration::from_millis(25));
            }
            Ok(ConnectAttempt::InProgress(socket)) => {
                let stream = finish_in_progress_connect(socket, deadline, cancellation)?;
                return Ok(Some(stream));
            }
            Err(error)
                if allow_absent
                    && matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                    ) =>
            {
                if let Some(c) = cancellation {
                    c.check()?;
                }
                return Ok(None);
            }
            Err(error) => {
                return Err(if allow_absent {
                    error.into()
                } else {
                    anyhow::anyhow!(
                        "Cannot connect to gmux at {}: {error}. Run gmux serve first.",
                        path.display()
                    )
                });
            }
        }
    }
}

#[cfg(test)]
fn connect(path: &Path) -> std::io::Result<UnixStream> {
    UnixStream::connect(connect_path(path)?.as_path())
}

pub struct SocketCleanup {
    path: PathBuf,
    socket: std::fs::File,
}

fn pin_socket(path: &Path) -> anyhow::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(path)?;
    anyhow::ensure!(
        file.metadata()?.file_type().is_socket(),
        "Refusing to replace a non-socket file at {}",
        path.display()
    );
    Ok(file)
}

fn socket_identity(path: &Path) -> std::io::Result<(u64, u64)> {
    let metadata = path.symlink_metadata()?;
    Ok((metadata.dev(), metadata.ino()))
}

// Keep staging on the same filesystem so publication and recovery are atomic.
struct SocketStage(PathBuf);

impl SocketStage {
    fn new(path: &Path) -> anyhow::Result<Self> {
        let directory = path.with_file_name(format!(".gmux-{}", super::identity::daemon_id()?));
        std::fs::DirBuilder::new().mode(0o700).create(&directory)?;
        Ok(Self(directory))
    }

    fn socket(&self) -> PathBuf {
        self.0.join("socket")
    }
}

impl Drop for SocketStage {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}

fn publish(source: &Path, destination: &Path) -> std::io::Result<()> {
    let from = std::ffi::CString::new(source.as_os_str().as_encoded_bytes())?;
    let to = std::ffi::CString::new(destination.as_os_str().as_encoded_bytes())?;
    if unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn remove_socket(path: &Path, socket: &std::fs::File) -> anyhow::Result<()> {
    let metadata = socket.metadata()?;
    let identity = (metadata.dev(), metadata.ino());
    anyhow::ensure!(
        socket_identity(path)? == identity,
        "Socket changed at {}",
        path.display()
    );
    let stage = SocketStage::new(path)?;
    let moved = stage.socket();
    std::fs::rename(path, &moved)?;
    remove_claimed_socket(&moved, path, identity)
}

fn remove_claimed_socket(moved: &Path, path: &Path, identity: (u64, u64)) -> anyhow::Result<()> {
    if !socket_identity(moved).is_ok_and(|actual| actual == identity) {
        if let Err(error) = publish(moved, path) {
            eprintln!(
                "Could not restore {} from {}: {error}",
                path.display(),
                moved.display()
            );
        }
        anyhow::bail!("Socket changed at {}", path.display());
    }
    std::fs::remove_file(moved)?;
    Ok(())
}

impl Drop for SocketCleanup {
    fn drop(&mut self) {
        let _ = remove_socket(&self.path, &self.socket);
    }
}

pub fn bind_socket(path: PathBuf) -> anyhow::Result<(UnixListener, SocketCleanup)> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        std::fs::create_dir_all(parent)?;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
    }
    if path.try_exists()? {
        let socket = pin_socket(&path)?;
        let probe = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
        probe.set_nonblocking(true)?;
        match probe.connect(&socket2::SockAddr::unix(format!(
            "/proc/self/fd/{}",
            socket.as_raw_fd()
        ))?) {
            Ok(()) => anyhow::bail!("gmux is already listening on {}", path.display()),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                anyhow::bail!("gmux is already listening on {}", path.display())
            }
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => {
                remove_socket(&path, &socket)?;
            }
            Err(error) => return Err(error.into()),
        }
    }
    let stage = SocketStage::new(&path)?;
    let staged = stage.socket();
    // A short descriptor path also works when the final name exceeds sun_path.
    let directory = std::fs::File::open(&stage.0)?;
    let listener = UnixListener::bind(format!("/proc/self/fd/{}/socket", directory.as_raw_fd()))?;
    let mut cleanup = SocketCleanup {
        socket: pin_socket(&staged)?,
        path: staged,
    };
    std::fs::set_permissions(&cleanup.path, std::fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    publish(&cleanup.path, &path)?;
    cleanup.path = path;
    Ok((listener, cleanup))
}

impl Server {
    pub fn start_at(path: PathBuf, wake: Wake) -> anyhow::Result<Self> {
        Self::start_at_with_timeout(path, wake, SERVER_RESPONSE_TIMEOUT)
    }

    fn start_at_with_timeout(path: PathBuf, wake: Wake, timeout: Duration) -> anyhow::Result<Self> {
        let (listener, socket) = bind_socket(path)?;
        let stop = Wake::new()?;
        let stopping = stop.clone();
        let (sender, receiver) = mpsc::sync_channel(32);
        let admission = ControlAdmission::default();
        let slots = admission.clone();
        let thread = std::thread::spawn(move || {
            let mut fds = [
                libc::pollfd {
                    fd: listener.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: stopping.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            loop {
                if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) } < 0 {
                    if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                if fds[1].revents != 0 {
                    break;
                }
                let stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            || error.kind() == std::io::ErrorKind::Interrupted =>
                    {
                        continue;
                    }
                    Err(_) => break,
                };
                let Some(slot) = slots.acquire() else {
                    continue;
                };
                let sender = sender.clone();
                let wake = wake.clone();
                std::thread::spawn(move || {
                    let _slot = slot;
                    let _ = stream.set_read_timeout(Some(SERVER_WRITE_TIMEOUT));
                    let _ = stream.set_write_timeout(Some(SERVER_WRITE_TIMEOUT));
                    let stream = Arc::new(stream);
                    let mut line = String::new();
                    use std::io::Read;
                    let response = if BufReader::new(&*stream)
                        .take((MAX_REQUEST_BYTES + MAX_METADATA_PREFIX_BYTES + 1) as u64)
                        .read_line(&mut line)
                        .is_err()
                    {
                        Some(serde_json::json!({"error": "Could not read request"}))
                    } else {
                        match parse_request_line(&line, timeout) {
                            Err(error) => Some(serde_json::json!({"error": error})),
                            Ok(None) => Some(RequestTimeout::not_started().to_json()),
                            Ok(Some((
                                body,
                                start_deadline,
                                completion_deadline,
                                started_notify,
                            ))) => {
                                let (reply_tx, response) = mpsc::sync_channel(2);
                                let reply = ReplySender {
                                    sender: reply_tx,
                                    notify_started: started_notify != StartedNotify::None,
                                };
                                let state = RequestState::with_peer(
                                    start_deadline,
                                    Arc::downgrade(&stream),
                                    started_notify == StartedNotify::CancelOnRdhup,
                                );
                                if state.is_disconnected_or_expired() {
                                    Some(RequestTimeout::not_started().to_json())
                                } else if sender
                                    .try_send(Request {
                                        body,
                                        reply,
                                        state: state.clone(),
                                    })
                                    .is_err()
                                {
                                    Some(serde_json::json!({
                                        "error": "Request queue is full",
                                        "outcome": TimeoutOutcome::NotStarted,
                                    }))
                                } else {
                                    wake.notify();
                                    wait_for_reply(
                                        &stream,
                                        &response,
                                        &state,
                                        completion_deadline,
                                        &wake,
                                    )
                                }
                            }
                        }
                    };
                    if let Some(response) = response {
                        let _ = writeln!(&*stream, "{response}");
                    }
                });
            }
        });
        Ok(Self {
            receiver,
            admission,
            _socket: socket,
            stop,
            thread: Some(thread),
        })
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stop.notify();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
pub fn call(request: impl serde::Serialize) -> anyhow::Result<Value> {
    call_at(&socket_path(), request)
}
pub fn call_at(path: &Path, request: impl serde::Serialize) -> anyhow::Result<Value> {
    call_at_cancellable(path, request, None)
}
/// Probe a client socket, returning None only when no request could have been sent.
pub fn call_if_running(
    path: &Path,
    request: impl serde::Serialize,
    cancellation: Option<&Cancellation>,
) -> anyhow::Result<Option<Value>> {
    call_if_running_with_context(
        path,
        request,
        &RequestContext::from_cancellation(cancellation),
    )
}
fn originating_context(context: &RequestContext) -> Option<RequestContext> {
    context.state.is_none().then(|| RequestContext {
        cancellation: context.cancellation.clone(),
        state: Some(RequestState::originating()),
    })
}

pub fn call_if_running_with_context(
    path: &Path,
    request: impl serde::Serialize,
    context: &RequestContext,
) -> anyhow::Result<Option<Value>> {
    context.check()?;
    let originating = originating_context(context);
    let context = originating.as_ref().unwrap_or(context);
    let deadlines = UnixDeadlines::new(context.state.as_ref().unwrap());
    let Some(stream) =
        connect_with_deadline(path, deadlines.start, context.cancellation.as_ref(), true)?
    else {
        return Ok(None);
    };
    call_on(stream, request, context, deadlines).map(Some)
}

/// Interrupt one active control call or stream handshake without waiting for its socket timeout.
#[derive(Clone, Default)]
pub struct Cancellation(Arc<CancellationState>);
#[derive(Default)]
struct CancellationState {
    call: Mutex<CancelableCall>,
    canceled: event_listener::Event,
}
#[derive(Default)]
struct CancelableCall {
    stopped: bool,
    socket: Option<OwnedFd>,
}
impl Cancellation {
    pub fn cancel(&self) {
        let mut call = self.0.call.lock().unwrap();
        call.stopped = true;
        if let Some(socket) = &call.socket {
            unsafe {
                libc::shutdown(socket.as_raw_fd(), libc::SHUT_RDWR);
            }
        }
        drop(call);
        self.0.canceled.notify(usize::MAX);
    }
    /// Wait for cancellation without polling or blocking a worker.
    pub async fn cancelled(&self) {
        let listener = self.0.canceled.listen();
        if self.check().is_ok() {
            listener.await;
        }
    }
    /// Block until cancelled or `deadline` elapses. Returns `true` if cancelled.
    pub fn wait_deadline(&self, deadline: Instant) -> bool {
        use event_listener::Listener;
        let listener = self.0.canceled.listen();
        if self.check().is_err() {
            return true;
        }
        let _ = listener.wait_deadline(deadline);
        self.check().is_err()
    }
    pub fn check(&self) -> anyhow::Result<()> {
        anyhow::ensure!(!self.0.call.lock().unwrap().stopped, "Request canceled");
        Ok(())
    }
    pub fn register(&self, socket: &impl AsRawFd) -> anyhow::Result<ActiveCall> {
        let mut call = self.0.call.lock().unwrap();
        anyhow::ensure!(!call.stopped, "Request canceled");
        anyhow::ensure!(
            call.socket.is_none(),
            "Request worker already has an active call"
        );
        let fd = unsafe { libc::fcntl(socket.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        call.socket = Some(unsafe { OwnedFd::from_raw_fd(fd) });
        Ok(ActiveCall(self.clone()))
    }
}
pub struct ActiveCall(Cancellation);
impl Drop for ActiveCall {
    fn drop(&mut self) {
        self.0.0.call.lock().unwrap().socket.take();
    }
}
pub fn call_at_cancellable(
    path: &Path,
    request: impl serde::Serialize,
    cancellation: Option<&Cancellation>,
) -> anyhow::Result<Value> {
    if let Some(cancellation) = cancellation {
        cancellation.check()?;
    }
    let context = RequestContext {
        cancellation: cancellation.cloned(),
        state: Some(RequestState::originating()),
    };
    let deadlines = UnixDeadlines::new(context.state.as_ref().unwrap());
    let stream = connect_with_deadline(path, deadlines.start, cancellation, false)?
        .expect("allow_absent=false always connects or returns Err");
    call_on(stream, request, &context, deadlines)
}
fn call_on(
    mut stream: UnixStream,
    request: impl serde::Serialize,
    context: &RequestContext,
    deadlines: UnixDeadlines,
) -> anyhow::Result<Value> {
    let state = context.state.as_ref().unwrap();
    let _active = context
        .cancellation
        .as_ref()
        .map(|cancellation| cancellation.register(&stream))
        .transpose()?;
    let now = Instant::now();
    let write_deadline = deadlines.write_deadline(now);
    if write_deadline <= now || state.is_expired() {
        return Err(RequestTimeout::not_started().into());
    }
    let bytes = encode_request(&request, Some(state))?;
    if !state.mark_forwarded() {
        return Err(RequestTimeout::not_started().into());
    }
    let started = state.started_ids();
    let result = (|| {
        write_all_with_deadline(
            &mut stream,
            &bytes,
            write_deadline,
            context.cancellation.as_ref(),
            started,
        )?;
        let response = read_line_with_deadline(
            &mut stream,
            MAX_REPLY_BYTES,
            deadlines.read,
            context.cancellation.as_ref(),
            state.started_ids(),
        )?;
        parse_response(&response)
    })();
    if let Some(cancellation) = &context.cancellation {
        cancellation.check()?;
    }
    result
}

/// Separate sockets share the explicitly selected runtime directory.
pub fn companion_path(suffix: &str) -> PathBuf {
    companion_at(&socket_path(), suffix)
}
pub fn companion_at(path: &Path, suffix: &str) -> PathBuf {
    let mut path = path.as_os_str().to_os_string();
    path.push(suffix);
    PathBuf::from(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_ui_socket_can_be_published_probed_and_recovered() {
        let path = std::env::temp_dir().join(format!(
            "{}-{}.ui",
            super::super::identity::daemon_id().unwrap(),
            "s".repeat(99)
        ));
        let (listener, cleanup) = bind_socket(path.clone()).unwrap();
        assert!(bind_socket(path.clone()).is_err());
        connect(&path).unwrap();
        drop(listener);
        let (_replacement, current) = bind_socket(path.clone()).unwrap();
        drop(cleanup);
        connect(&path).unwrap();
        drop(current);
        assert!(!path.exists());
    }

    #[test]
    fn cleanup_restores_a_replacement_claimed_during_rename() {
        let directory = SocketStage::new(&std::env::temp_dir().join("socket")).unwrap();
        let path = directory.socket();
        let moved = directory.0.join("moved");
        std::fs::write(&moved, b"replacement").unwrap();
        assert!(remove_claimed_socket(&moved, &path, (0, 0)).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"replacement");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn local_handlers_reserve_the_shared_control_allowance_until_reply() {
        let path = std::env::temp_dir().join(format!(
            "gmux-admission-{}.sock",
            crate::unix::identity::daemon_id().unwrap()
        ));
        let server = Server::start_at(path.clone(), Wake::new().unwrap()).unwrap();
        let _occupied: Vec<_> = (0..63)
            .map(|_| server.admission.acquire().unwrap())
            .collect();
        let client = std::thread::spawn(move || {
            call_at(&path, serde_json::json!({"method":"hello"})).unwrap()
        });
        let request = server
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert!(server.admission.acquire().is_none());
        request.reply.send(serde_json::json!({"ok":true})).unwrap();
        assert_eq!(client.join().unwrap()["ok"], true);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while server.admission.acquire().is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "Local handler retained admission"
            );
            std::thread::yield_now();
        }
    }

    #[test]
    fn client_probe_falls_back_only_before_sending_a_request() {
        let path = std::env::temp_dir().join(format!(
            "gmux-client-probe-{}.sock",
            crate::unix::identity::daemon_id().unwrap()
        ));
        let request = serde_json::json!({"method":"new"});
        assert!(call_if_running(&path, &request, None).unwrap().is_none());
        let listener = UnixListener::bind(&path).unwrap();
        // Another test can fork while this listener is open. Shutdown also
        // disables the child's inherited descriptor before it reaches exec.
        assert_eq!(
            unsafe { libc::shutdown(listener.as_raw_fd(), libc::SHUT_RDWR) },
            0
        );
        drop(listener);
        assert!(path.exists());
        assert!(call_if_running(&path, &request, None).unwrap().is_none());
        std::fs::remove_file(&path).unwrap();
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut line = String::new();
            BufReader::new(socket).read_line(&mut line).unwrap();
            assert!(canonical_deadline_prefix_len(&line).is_some(), "{line}");
            let mut decoded = serde_json::from_str::<Value>(&line).unwrap();
            assert!(
                decoded
                    .as_object_mut()
                    .unwrap()
                    .remove(DEADLINE_FIELD)
                    .and_then(|v| v.as_u64())
                    .is_some()
            );
            assert_eq!(decoded, request);
            // A crash after accepting a mutation must never resubmit it elsewhere.
        });
        assert!(call_if_running(&path, serde_json::json!({"method":"new"}), None).is_err());
        server.join().unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn canceling_a_client_probe_interrupts_the_reply_without_triggering_offline_fallback() {
        let path = std::env::temp_dir().join(format!(
            "gmux-cancel-probe-{}.sock",
            crate::unix::identity::daemon_id().unwrap()
        ));
        let server = Server::start_at(path.clone(), Wake::new().unwrap()).unwrap();
        let cancellation = Cancellation::default();
        let calls = cancellation.clone();
        let control = path.clone();
        let worker = std::thread::spawn(move || {
            call_if_running(
                &control,
                serde_json::json!({"method":"remote-access-get"}),
                Some(&calls),
            )
        });
        let held = server
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        cancellation.cancel();
        let started = std::time::Instant::now();
        assert_eq!(
            worker.join().unwrap().unwrap_err().to_string(),
            "Request canceled"
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        drop(held);
        drop(server);
        assert!(
            call_if_running(
                &path,
                serde_json::json!({"method":"remote-access-get"}),
                Some(&cancellation)
            )
            .is_err()
        );
    }

    #[test]
    fn dropping_a_server_releases_its_listener_and_allows_restarting() {
        let path = std::env::temp_dir().join(format!(
            "gmux-server-lifecycle-test-{}.sock",
            std::process::id()
        ));
        let wake = Wake::new().unwrap();
        let retained_wake = Arc::downgrade(&wake.0);
        let server = Server::start_at(path.clone(), wake).unwrap();
        assert!(retained_wake.upgrade().is_some());
        drop(server);
        assert!(retained_wake.upgrade().is_none());
        assert!(!path.exists());

        let server = Server::start_at(path.clone(), Wake::new().unwrap()).unwrap();
        let client = std::thread::spawn(move || {
            call_at(&path, serde_json::json!({"method": "hello"})).unwrap()
        });
        let request = server
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert_eq!(request.body["method"], "hello");
        request.reply.send(serde_json::json!({"ok": true})).unwrap();
        assert_eq!(client.join().unwrap()["ok"], true);
    }

    #[test]
    fn timed_out_pending_request_expires_and_wakes_without_cancelling_started_work() {
        let path = std::env::temp_dir().join(format!(
            "gmux-expiry-{}.sock",
            crate::unix::identity::daemon_id().unwrap()
        ));
        let wake = Wake::new().unwrap();
        let server =
            Server::start_at_with_timeout(path.clone(), wake.clone(), Duration::from_secs(4))
                .unwrap();

        wake.drain();
        let client = std::thread::spawn(move || {
            call_if_running_with_context(
                &path,
                serde_json::json!({"method": "new"}),
                &RequestContext {
                    cancellation: None,
                    state: Some(RequestState::with_deadline(
                        Instant::now() + Duration::from_millis(250),
                    )),
                },
            )
        });
        let request = server
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        let before = Instant::now();
        let error = client.join().unwrap().unwrap_err();
        assert!(before.elapsed() < Duration::from_secs(2));
        let timeout = error.downcast_ref::<RequestTimeout>().unwrap();
        assert_eq!(timeout.outcome, TimeoutOutcome::NotStarted);
        assert!(request.state.is_expired());
        assert!(!request.state.begin());
        // eventfd sums both notifications (request arrival + timeout expiry) even if coalesced.
        let mut count = 0u64;
        assert_eq!(
            unsafe { libc::read(wake.as_raw_fd(), (&mut count as *mut u64).cast(), 8) },
            8
        );
        assert_eq!(count, 2);

        let started = RequestState::with_deadline(Instant::now() + SERVER_RESPONSE_TIMEOUT);
        assert!(started.begin());
        assert!(!started.cancel_if_pending());
        assert!(!started.is_expired());

        let expired = RequestState::with_deadline(Instant::now());
        assert!(!expired.begin());
        assert!(expired.is_expired());
    }

    #[test]
    fn forwarded_deadlines_can_only_shorten_the_server_timeout() {
        let original = RequestState::with_deadline(Instant::now() + Duration::from_secs(10));
        let body = serde_json::json!({"method": "hello"});
        let bytes = encode_request(&body, Some(&original)).unwrap();
        let mut forwarded = gmux_protocol::json::parse(&bytes).unwrap();
        let (deadline, completion) = extract_deadline(&mut forwarded, SERVER_RESPONSE_TIMEOUT)
            .unwrap()
            .unwrap();
        assert_eq!(forwarded, body);
        assert!(deadline <= original.deadline());
        assert!(deadline > Instant::now());
        assert!(completion > deadline);

        let mut expired = serde_json::json!({DEADLINE_FIELD: 0});
        assert_eq!(
            extract_deadline(&mut expired, SERVER_RESPONSE_TIMEOUT),
            Ok(None)
        );
        let mut invalid = serde_json::json!({DEADLINE_FIELD: "invalid"});
        assert!(extract_deadline(&mut invalid, SERVER_RESPONSE_TIMEOUT).is_err());

        let mut oversized = serde_json::json!({DEADLINE_FIELD: u64::MAX});
        let before = Instant::now();
        let (clamped, completion) = extract_deadline(&mut oversized, SERVER_RESPONSE_TIMEOUT)
            .unwrap()
            .unwrap();
        assert!(clamped >= before + SERVER_RESPONSE_TIMEOUT);
        assert!(clamped <= Instant::now() + SERVER_RESPONSE_TIMEOUT);
        assert_eq!(clamped, completion);
    }

    #[test]
    fn claimed_request_still_times_out_at_the_completion_deadline() {
        let (_tx, rx) = mpsc::sync_channel(2);
        let wake = Wake::new().unwrap();
        let state = RequestState::with_deadline(Instant::now() + Duration::from_millis(50));
        assert!(state.begin());
        let completion = state.deadline() + Duration::from_millis(50);
        let (stream, _peer) = UnixStream::pair().unwrap();
        let reply = wait_for_reply(&stream, &rx, &state, completion, &wake).unwrap();
        assert_eq!(reply["outcome"], "started");
        assert!(Instant::now() >= completion);

        // Forwarded state with no started IDs reports unknown conservatively at its deadline.
        let forwarded = RequestState::with_deadline(Instant::now() + Duration::from_millis(50));
        assert!(forwarded.mark_forwarded());
        assert!(!forwarded.cancel_if_pending());
        assert!(!forwarded.begin());
        let (stream, _peer) = UnixStream::pair().unwrap();
        let reply = wait_for_reply(
            &stream,
            &rx,
            &forwarded,
            completion + Duration::from_secs(1),
            &wake,
        )
        .unwrap();
        assert_eq!(reply["outcome"], "unknown");

        // Forwarded state with committed IDs reports started + IDs at its deadline.
        let daemon = crate::unix::identity::daemon_id().unwrap();
        forwarded.record_started(StartedIds {
            daemon,
            tab: 7,
            pane: 8,
        });
        let (stream, _peer) = UnixStream::pair().unwrap();
        let reply = wait_for_reply(
            &stream,
            &rx,
            &forwarded,
            completion + Duration::from_secs(1),
            &wake,
        )
        .unwrap();
        assert_eq!(reply["outcome"], "started");
        assert_eq!(reply["daemon"], serde_json::json!(daemon));
        assert_eq!(reply["tab"], 7);
        assert_eq!(reply["pane"], 8);

        // mark_forwarded_started transitions only REQUEST_FORWARDED -> REQUEST_STARTED.
        let acked = RequestState::with_deadline(Instant::now() + Duration::from_millis(50));
        assert!(acked.mark_forwarded());
        acked.mark_forwarded_started();
        assert!(acked.is_started());
        let (stream, _peer) = UnixStream::pair().unwrap();
        let reply = wait_for_reply(&stream, &rx, &acked, completion, &wake).unwrap();
        assert_eq!(reply["outcome"], "started");
        let pending = RequestState::with_deadline(Instant::now() + Duration::from_secs(1));
        pending.mark_forwarded_started();
        assert!(!pending.is_started());
        assert!(pending.cancel_if_pending());
        pending.mark_forwarded_started();
        assert!(pending.is_expired_phase());
    }

    #[test]
    fn started_notification_flushes_before_final_reply_and_keeps_completion_deadline() {
        let path = std::env::temp_dir().join(format!(
            "gmux-started-notify-{}.sock",
            crate::unix::identity::daemon_id().unwrap()
        ));
        let daemon = crate::unix::identity::daemon_id().unwrap();
        let server = Server::start_at_with_timeout(
            path.clone(),
            Wake::new().unwrap(),
            Duration::from_secs(2),
        )
        .unwrap();
        let state = RequestState::with_deadline(Instant::now() + Duration::from_secs(2));
        let encoded =
            encode_request_with_started(&serde_json::json!({"method": "new"}), &state).unwrap();
        let mut client = connect(&path).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(4)))
            .unwrap();
        client.write_all(&encoded).unwrap();
        let incoming = server
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert!(incoming.body.get(DEADLINE_FIELD).is_none());
        assert!(incoming.body.get(NOTIFY_STARTED_FIELD).is_none());
        assert!(incoming.state.begin());
        incoming.reply.send_committed(
            StartedIds {
                daemon,
                tab: 1,
                pane: 2,
            },
            Some("Early".into()),
        );
        let mut reader = BufReader::new(&client);
        let mut first = String::new();
        reader.read_line(&mut first).unwrap();
        let parsed = gmux_protocol::json::parse(first.as_bytes()).unwrap();
        assert_eq!(parsed["started"]["tab"], 1);
        assert_eq!(parsed["started"]["name"], "Early");
        incoming
            .reply
            .send(serde_json::json!({"ok": true}))
            .unwrap();
        let mut second = String::new();
        reader.read_line(&mut second).unwrap();
        assert_eq!(
            gmux_protocol::json::parse(second.as_bytes()).unwrap()["ok"],
            true
        );

        // Non-opted-in callers receive no started frame but still get started IDs on timeout.
        let mut plain = connect(&path).unwrap();
        plain
            .set_read_timeout(Some(Duration::from_secs(4)))
            .unwrap();
        plain
            .write_all(
                &encode_request(&serde_json::json!({"method": "new"}), Some(&state)).unwrap(),
            )
            .unwrap();
        let incoming = server
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert!(!incoming.reply.wants_started());
        assert!(incoming.state.begin());
        incoming.reply.send_committed(
            StartedIds {
                daemon,
                tab: 3,
                pane: 4,
            },
            None,
        );
        let mut line = String::new();
        BufReader::new(&plain).read_line(&mut line).unwrap();
        let timeout = gmux_protocol::json::parse(line.as_bytes()).unwrap();
        assert_eq!(timeout["outcome"], "started");
        assert_eq!(timeout["daemon"], serde_json::json!(daemon));
        assert_eq!(timeout["tab"], 3);
        assert_eq!(timeout["pane"], 4);

        // Non-bool _gmux_notify_started is rejected cleanly.
        let mut invalid = serde_json::json!({NOTIFY_STARTED_FIELD: "yes"});
        assert_eq!(
            extract_metadata(&mut invalid, SERVER_RESPONSE_TIMEOUT),
            Err("Invalid request metadata")
        );
    }

    #[test]
    fn request_size_limit_accounts_separately_for_the_canonical_deadline_prefix() {
        let send_with_len = |target: usize| {
            let overhead =
                r#"{"method":"send","pane":2,"text":"","paste":false,"enter":false}"#.len() + 1;
            serde_json::json!({
                "method": "send",
                "pane": 2,
                "text": "x".repeat(target - overhead),
                "paste": false,
                "enter": false,
            })
        };
        let state = RequestState::with_deadline(Instant::now() + Duration::from_secs(10));

        // Exact 1 MiB public payload succeeds both directly and when forwarded with a deadline.
        let max_body = send_with_len(MAX_REQUEST_BYTES);
        let plain = String::from_utf8(encode_request(&max_body, None).unwrap()).unwrap();
        assert_eq!(plain.len(), MAX_REQUEST_BYTES);
        let (parsed, _, _, _) = parse_request_line(&plain, SERVER_RESPONSE_TIMEOUT)
            .unwrap()
            .unwrap();
        assert_eq!(
            parsed["text"].as_str().unwrap().len(),
            max_body["text"].as_str().unwrap().len()
        );

        let forwarded =
            String::from_utf8(encode_request(&max_body, Some(&state)).unwrap()).unwrap();
        assert!(forwarded.len() > MAX_REQUEST_BYTES);
        let (parsed, deadline, _, started_notify) =
            parse_request_line(&forwarded, SERVER_RESPONSE_TIMEOUT)
                .unwrap()
                .unwrap();
        assert_eq!(started_notify, StartedNotify::None);
        assert!(parsed.get(DEADLINE_FIELD).is_none());
        assert_eq!(
            parsed["text"].as_str().unwrap().len(),
            max_body["text"].as_str().unwrap().len()
        );
        assert!(deadline <= state.deadline());

        // Exact 1 MiB public payload succeeds and 1 MiB + 1 fails for both
        // canonical started flags without increasing MAX_METADATA_PREFIX_BYTES.
        let over_body = send_with_len(MAX_REQUEST_BYTES + 1);
        let over_plain = String::from_utf8(encode_request(&over_body, None).unwrap()).unwrap();
        assert_eq!(over_plain.len(), MAX_REQUEST_BYTES + 1);
        assert_eq!(
            parse_request_line(&over_plain, SERVER_RESPONSE_TIMEOUT).unwrap_err(),
            "Request is too large"
        );
        let over_forwarded =
            String::from_utf8(encode_request(&over_body, Some(&state)).unwrap()).unwrap();
        assert_eq!(
            parse_request_line(&over_forwarded, SERVER_RESPONSE_TIMEOUT).unwrap_err(),
            "Request is too large"
        );
        let body_tail = &plain[1..plain.len() - 1];
        for (field, encode, expected) in [
            (
                NOTIFY_STARTED_FIELD,
                encode_request_with_started as fn(&Value, &RequestState) -> anyhow::Result<Vec<u8>>,
                StartedNotify::KeepHalfClose,
            ),
            (
                STARTED_RDHUP_FIELD,
                encode_request_with_started_cancel,
                StartedNotify::CancelOnRdhup,
            ),
        ] {
            let encoded = String::from_utf8(encode(&max_body, &state).unwrap()).unwrap();
            assert!(encoded.len() > forwarded.len());
            assert!(encoded.len() - MAX_REQUEST_BYTES <= MAX_METADATA_PREFIX_BYTES);
            let (parsed, deadline, _, started_notify) =
                parse_request_line(&encoded, SERVER_RESPONSE_TIMEOUT)
                    .unwrap()
                    .unwrap();
            assert_eq!(started_notify, expected);
            assert!(parsed.get(DEADLINE_FIELD).is_none());
            assert!(parsed.get(field).is_none());
            assert_eq!(
                parsed["text"].as_str().unwrap().len(),
                max_body["text"].as_str().unwrap().len()
            );
            assert!(deadline <= state.deadline());

            let over = String::from_utf8(encode(&over_body, &state).unwrap()).unwrap();
            assert_eq!(
                parse_request_line(&over, SERVER_RESPONSE_TIMEOUT).unwrap_err(),
                "Request is too large"
            );
            for noncanonical in [
                format!("{DEADLINE_PREFIX}100,\"{field}\":false,{body_tail}\n"),
                format!("{DEADLINE_PREFIX}100,\"{field}\": true,{body_tail}\n"),
                format!("{{\"{field}\":true,{body_tail}\n"),
                format!("{DEADLINE_PREFIX}100,\"{field}\":true}}\n"),
                format!("{DEADLINE_PREFIX}100,\"{field}\":truefalse,{body_tail}\n"),
            ] {
                let result = parse_request_line(&noncanonical, SERVER_RESPONSE_TIMEOUT);
                if noncanonical.ends_with("}\n") && noncanonical.contains("text") {
                    assert_eq!(
                        result.unwrap_err(),
                        "Request is too large",
                        "{noncanonical}"
                    );
                } else {
                    assert_eq!(result, Ok(None), "{noncanonical}");
                }
            }
        }
        let combined = format!(
            "{DEADLINE_PREFIX}100,\"{STARTED_RDHUP_FIELD}\":true,\"{NOTIFY_STARTED_FIELD}\":true,{body_tail}\n"
        );
        assert_eq!(
            parse_request_line(&combined, SERVER_RESPONSE_TIMEOUT).unwrap_err(),
            "Request is too large"
        );
        for mut body in [
            serde_json::json!({DEADLINE_FIELD: 100, STARTED_RDHUP_FIELD: false}),
            serde_json::json!({DEADLINE_FIELD: 100, STARTED_RDHUP_FIELD: "yes"}),
            serde_json::json!({STARTED_RDHUP_FIELD: true}),
            serde_json::json!({DEADLINE_FIELD: 100, NOTIFY_STARTED_FIELD: false, STARTED_RDHUP_FIELD: true}),
        ] {
            assert_eq!(
                extract_metadata(&mut body, SERVER_RESPONSE_TIMEOUT),
                Err("Invalid request metadata")
            );
        }

        // Duplicate deadline keys and non-canonical prefixes cannot bypass limits or uniqueness.
        let duplicate =
            format!("{DEADLINE_PREFIX}100,\"_gmux_deadline_ns\":200,\"method\":\"hello\"}}\n");
        assert_eq!(
            parse_request_line(&duplicate, SERVER_RESPONSE_TIMEOUT).unwrap_err(),
            "Invalid JSON request"
        );
        let leading_zero = format!("{DEADLINE_PREFIX}01,{}\n", &plain[1..plain.len() - 1]);
        assert_eq!(
            parse_request_line(&leading_zero, SERVER_RESPONSE_TIMEOUT).unwrap_err(),
            "Request is too large"
        );
        let too_many_digits = format!(
            "{DEADLINE_PREFIX}111111111111111111111,{}\n",
            &plain[1..plain.len() - 1]
        );
        assert_eq!(
            parse_request_line(&too_many_digits, SERVER_RESPONSE_TIMEOUT).unwrap_err(),
            "Request is too large"
        );
        let empty = format!("{DEADLINE_PREFIX}100}}\n");
        assert_eq!(
            parse_request_line(&empty, SERVER_RESPONSE_TIMEOUT),
            Ok(None)
        );

        // Exercise Server's socket read bound end-to-end for forwarded 1 MiB (with and
        // without notify_started) and 1 MiB + 1 payloads.
        let path = std::env::temp_dir().join(format!(
            "gmux-size-limit-{}.sock",
            crate::unix::identity::daemon_id().unwrap()
        ));
        let server = Server::start_at(path.clone(), Wake::new().unwrap()).unwrap();
        let client_path = path.clone();
        let state_copy = state.clone();
        let ok_client = std::thread::spawn(move || {
            call_if_running_with_context(
                &client_path,
                max_body,
                &RequestContext {
                    cancellation: None,
                    state: Some(state_copy),
                },
            )
            .unwrap()
            .unwrap()
        });
        let received = server
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert!(received.body.get(DEADLINE_FIELD).is_none());
        received
            .reply
            .send(serde_json::json!({"ok": true}))
            .unwrap();
        assert_eq!(ok_client.join().unwrap()["ok"], true);

        let started_ok = send_with_len(MAX_REQUEST_BYTES);
        for (field, encode, expect_rdhup) in [
            (
                NOTIFY_STARTED_FIELD,
                encode_request_with_started as fn(&Value, &RequestState) -> anyhow::Result<Vec<u8>>,
                false,
            ),
            (
                STARTED_RDHUP_FIELD,
                encode_request_with_started_cancel,
                true,
            ),
        ] {
            let mut stream = connect(&path).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            stream
                .write_all(&encode(&started_ok, &state).unwrap())
                .unwrap();
            let received = server
                .receiver
                .recv_timeout(Duration::from_secs(2))
                .unwrap();
            assert!(received.reply.wants_started());
            assert_eq!(received.state.0.disconnect_on_rdhup, expect_rdhup);
            assert!(received.body.get(DEADLINE_FIELD).is_none());
            assert!(received.body.get(field).is_none());
            received
                .reply
                .send(serde_json::json!({"ok": true}))
                .unwrap();
            let mut reply = String::new();
            BufReader::new(&stream).read_line(&mut reply).unwrap();
            assert_eq!(
                gmux_protocol::json::parse(reply.as_bytes()).unwrap()["ok"],
                true
            );

            let mut over_stream = connect(&path).unwrap();
            over_stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            over_stream
                .write_all(&encode(&over_body, &state).unwrap())
                .unwrap();
            let mut reply = String::new();
            BufReader::new(&over_stream).read_line(&mut reply).unwrap();
            assert_eq!(
                gmux_protocol::json::parse(reply.as_bytes()).unwrap()["error"],
                "Request is too large"
            );
            assert!(server.receiver.try_recv().is_err());
        }

        let err = call_if_running_with_context(
            &path,
            over_body,
            &RequestContext {
                cancellation: None,
                state: Some(state),
            },
        )
        .unwrap_err()
        .to_string();
        assert_eq!(err, "Request is too large");
        assert!(server.receiver.try_recv().is_err());
    }

    #[test]
    fn originating_unix_calls_carry_a_canonical_start_deadline() {
        let path = std::env::temp_dir().join(format!(
            "gmux-originating-deadline-{}.sock",
            crate::unix::identity::daemon_id().unwrap()
        ));
        let listener = UnixListener::bind(&path).unwrap();
        let (tx, rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                tx.send(line).unwrap();
                writeln!(stream, "{{\"ok\":true}}").unwrap();
            }
        });
        for use_probe in [false, true] {
            let before_ns = monotonic_now_ns().unwrap();
            let reply = if use_probe {
                call_if_running(&path, serde_json::json!({"method": "hello"}), None)
                    .unwrap()
                    .unwrap()
            } else {
                call_at(&path, serde_json::json!({"method": "hello"})).unwrap()
            };
            let after_ns = monotonic_now_ns().unwrap();
            assert_eq!(reply["ok"], true);
            let line = rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(canonical_deadline_prefix_len(&line).is_some(), "{line}");
            let parsed = gmux_protocol::json::parse(line.as_bytes()).unwrap();
            let target_ns = parsed[DEADLINE_FIELD].as_u64().unwrap();
            let limit_ns = SERVER_RESPONSE_TIMEOUT.as_nanos() as u64;
            // Encoding samples CLOCK_MONOTONIC before remaining(), which can shorten the deadline.
            assert!(target_ns >= (before_ns + limit_ns).saturating_sub(after_ns - before_ns));
            assert!(target_ns <= after_ns + limit_ns);
        }
        server.join().unwrap();
        std::fs::remove_file(&path).unwrap();

        // A delayed accept after the encoded deadline has passed is rejected without queuing.
        let server = Server::start_at(path.clone(), Wake::new().unwrap()).unwrap();
        let mut stream = connect(&path).unwrap();
        let expired = format!("{DEADLINE_PREFIX}0,\"method\":\"new\"}}\n");
        stream.write_all(expired.as_bytes()).unwrap();
        let mut reply = String::new();
        BufReader::new(&stream).read_line(&mut reply).unwrap();
        let parsed = gmux_protocol::json::parse(reply.as_bytes()).unwrap();
        assert_eq!(parsed["outcome"], "not_started");
        assert!(server.receiver.try_recv().is_err());
    }

    #[test]
    fn full_listen_backlog_bounds_sync_connect_supports_cancellation_and_never_falls_back() {
        for long in [false, true] {
            let path = if long {
                std::env::temp_dir().join(format!(
                    "{}-{}.ui",
                    crate::unix::identity::daemon_id().unwrap(),
                    "b".repeat(99)
                ))
            } else {
                std::env::temp_dir().join(format!(
                    "gmux-backlog-{}.sock",
                    crate::unix::identity::daemon_id().unwrap()
                ))
            };
            let target = {
                let socket =
                    socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)
                        .unwrap();
                let bind = SocketStage::new(&path).unwrap();
                let dir = std::fs::File::open(&bind.0).unwrap();
                let staged = bind.socket();
                socket
                    .bind(
                        &socket2::SockAddr::unix(format!(
                            "/proc/self/fd/{}/socket",
                            dir.as_raw_fd()
                        ))
                        .unwrap(),
                    )
                    .unwrap();
                socket.listen(0).unwrap();
                publish(&staged, &path).unwrap();
                socket
            };
            // Fill the listen(0) backlog with one unaccepted peer.
            let _blocker = connect(&path).unwrap();

            // Short deadline fails with NotStarted instead of blocking or returning Ok(None).
            let start = Instant::now();
            let err = call_if_running_with_context(
                &path,
                serde_json::json!({"method": "new"}),
                &RequestContext {
                    cancellation: None,
                    state: Some(RequestState::with_deadline(
                        Instant::now() + Duration::from_millis(120),
                    )),
                },
            )
            .unwrap_err();
            assert!(start.elapsed() < Duration::from_secs(2));
            assert_eq!(
                err.downcast_ref::<RequestTimeout>().unwrap().outcome,
                TimeoutOutcome::NotStarted
            );

            // Cancellation wakes the backlog wait immediately.
            let cancellation = Cancellation::default();
            let cancel_copy = cancellation.clone();
            let path_copy = path.clone();
            let waiter = std::thread::spawn(move || {
                call_at_cancellable(
                    &path_copy,
                    serde_json::json!({"method": "new"}),
                    Some(&cancel_copy),
                )
            });
            std::thread::sleep(Duration::from_millis(30));
            let cancel_at = Instant::now();
            cancellation.cancel();
            assert_eq!(
                waiter.join().unwrap().unwrap_err().to_string(),
                "Request canceled"
            );
            assert!(cancel_at.elapsed() < Duration::from_secs(1));

            // Accepting the blocker unblocks a waiting caller cleanly.
            let path_copy = path.clone();
            let waiter = std::thread::spawn(move || {
                call_if_running_with_context(
                    &path_copy,
                    serde_json::json!({"method": "hello"}),
                    &RequestContext {
                        cancellation: None,
                        state: Some(RequestState::with_deadline(
                            Instant::now() + Duration::from_secs(2),
                        )),
                    },
                )
            });
            std::thread::sleep(Duration::from_millis(30));
            let (_accepted_blocker, _) = target.accept().unwrap();
            let (accepted_client, _) = target.accept().unwrap();
            let mut stream = UnixStream::from(OwnedFd::from(accepted_client));
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            writeln!(stream, "{{\"ok\":true}}").unwrap();
            assert_eq!(waiter.join().unwrap().unwrap().unwrap()["ok"], true);
            std::fs::remove_file(&path).unwrap();
        }
    }

    #[test]
    fn sync_call_enforces_absolute_deadlines_across_partial_transfers_and_cancellation() {
        // Every chunk gap stays well below the 180 ms budget so a per-read
        // timeout would succeed, while the final newline lands past the
        // absolute deadline and must fail with Unknown.
        let (client, mut peer) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        let peer_thread = std::thread::spawn(move || {
            let mut req = String::new();
            BufReader::new(&mut peer).read_line(&mut req).unwrap();
            for chunk in [b"{\"o".as_slice(), b"k\"", b":", b"tr", b"ue", b"}\n"] {
                if peer.write_all(chunk).is_err() {
                    break;
                }
                if !chunk.ends_with(b"\n") {
                    std::thread::sleep(Duration::from_millis(60));
                }
            }
        });
        let now = Instant::now();
        let state = RequestState::with_deadline(now + Duration::from_millis(180));
        let deadlines = UnixDeadlines {
            start: now + Duration::from_millis(180),
            read: now + Duration::from_millis(180),
        };
        let err = call_on(
            client,
            serde_json::json!({"method": "list"}),
            &RequestContext {
                cancellation: None,
                state: Some(state),
            },
            deadlines,
        )
        .unwrap_err();
        assert_eq!(
            err.downcast_ref::<RequestTimeout>().unwrap().outcome,
            TimeoutOutcome::Unknown
        );
        peer_thread.join().unwrap();

        // Fill the send buffer deterministically regardless of system defaults,
        // then drain 1 KiB every 60 ms across the 180 ms write deadline.
        let (mut client, mut peer) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        let fill = [b'z'; 1024];
        for chunk in [fill.as_slice(), &fill[..1]] {
            loop {
                match client.write(chunk) {
                    Ok(0) => panic!("unexpected zero write while filling socket buffer"),
                    Ok(_) => continue,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(error) => panic!("unexpected error while filling socket buffer: {error}"),
                }
            }
        }
        let (done_tx, done_rx) = mpsc::channel();
        let drainer = std::thread::spawn(move || {
            use std::io::Read;
            let mut chunk = [0u8; 1024];
            for _ in 0..5 {
                if done_rx.recv_timeout(Duration::from_millis(60)).is_ok() {
                    return;
                }
                if peer.read(&mut chunk).unwrap_or(0) == 0 {
                    return;
                }
            }
            let mut sink = [0u8; 4096];
            while done_rx.try_recv().is_err() {
                if peer.read(&mut sink).unwrap_or(0) == 0 {
                    break;
                }
            }
        });
        let payload = vec![b'x'; 16 * 1024];
        let err = write_all_with_deadline(
            &mut client,
            &payload,
            Instant::now() + Duration::from_millis(180),
            None,
            None,
        )
        .unwrap_err();
        let _ = done_tx.send(());
        drop(client);
        drainer.join().unwrap();
        assert_eq!(
            err.downcast_ref::<RequestTimeout>().unwrap().outcome,
            TimeoutOutcome::Unknown
        );

        // Size limit stops before reading past MAX_REPLY + 1 and rejects cleanly.
        let (mut client, mut peer) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        let oversized = std::thread::spawn(move || {
            let chunk = vec![b'a'; 16 * 1024];
            while peer.write_all(&chunk).is_ok() {}
        });
        let err = read_line_with_deadline(
            &mut client,
            1024,
            Instant::now() + Duration::from_secs(1),
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "Invalid or oversized reply");
        drop(client);
        oversized.join().unwrap();

        // Exact limit + 1 ending in newline is still oversized.
        let (mut client, mut peer) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        let mut exact_over = vec![b'a'; 1024];
        exact_over.push(b'\n');
        let writer = std::thread::spawn(move || {
            peer.write_all(&exact_over).unwrap();
        });
        let err = read_line_with_deadline(
            &mut client,
            1024,
            Instant::now() + Duration::from_secs(1),
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "Invalid or oversized reply");
        writer.join().unwrap();

        // Cancellation interrupts a blocked synchronous read promptly.
        let (mut client, _peer) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        let cancellation = Cancellation::default();
        let _active = cancellation.register(&client).unwrap();
        let cancel_copy = cancellation.clone();
        let waiter = std::thread::spawn(move || {
            read_line_with_deadline(
                &mut client,
                1024,
                Instant::now() + Duration::from_secs(5),
                Some(&cancel_copy),
                None,
            )
        });
        std::thread::sleep(Duration::from_millis(30));
        let cancel_at = Instant::now();
        cancellation.cancel();
        assert_eq!(
            waiter.join().unwrap().unwrap_err().to_string(),
            "Request canceled"
        );
        assert!(cancel_at.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn committed_ids_without_started_notice_still_populate_timeout_reply() {
        let path = std::env::temp_dir().join(format!(
            "gmux-committed-timeout-{}.sock",
            crate::unix::identity::daemon_id().unwrap()
        ));
        let daemon = crate::unix::identity::daemon_id().unwrap();
        let ids = StartedIds {
            daemon,
            tab: 1,
            pane: 3,
        };
        let server = Server::start_at_with_timeout(
            path.clone(),
            Wake::new().unwrap(),
            Duration::from_millis(120),
        )
        .unwrap();
        let state = RequestState::with_deadline(Instant::now() + Duration::from_secs(2));

        // Non-opt-in split emits no early line and still reports committed IDs on timeout.
        let encoded =
            encode_request(&serde_json::json!({"method": "split"}), Some(&state)).unwrap();
        let mut client = connect(&path).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        client.write_all(&encoded).unwrap();
        let incoming = server
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert!(incoming.state.begin());
        incoming.reply.send_committed(ids, None);
        let mut line = String::new();
        BufReader::new(&client).read_line(&mut line).unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert!(reply.get("started").is_none(), "{reply}");
        assert_eq!(reply["outcome"], "started", "{reply}");
        assert_eq!(reply["daemon"], serde_json::json!(daemon), "{reply}");
        assert_eq!(reply["tab"], 1, "{reply}");
        assert_eq!(reply["pane"], 3, "{reply}");

        // Opt-in split emits ID-only progress (no tab name) before the final timeout reply.
        let opt_in =
            encode_request_with_started(&serde_json::json!({"method": "split"}), &state).unwrap();
        let mut client = connect(&path).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        client.write_all(&opt_in).unwrap();
        let incoming = server
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert!(incoming.state.begin());
        incoming.reply.send_committed(ids, None);
        let mut reader = BufReader::new(&client);
        let mut first = String::new();
        reader.read_line(&mut first).unwrap();
        let progress: Value = serde_json::from_str(&first).unwrap();
        assert_eq!(progress["started"]["daemon"], serde_json::json!(daemon));
        assert_eq!(progress["started"]["tab"], 1);
        assert_eq!(progress["started"]["pane"], 3);
        assert!(progress["started"].get("name").is_none(), "{progress}");
        let mut second = String::new();
        reader.read_line(&mut second).unwrap();
        let final_reply: Value = serde_json::from_str(&second).unwrap();
        assert_eq!(final_reply["outcome"], "started", "{final_reply}");
        assert_eq!(final_reply["tab"], 1, "{final_reply}");
        assert_eq!(final_reply["pane"], 3, "{final_reply}");
    }

    #[test]
    fn local_reply_limit_and_pre_claim_disconnect_and_expired_sender_drop() {
        assert_eq!(MAX_REPLY_BYTES, gmux_protocol::transport::MAX_PACKET);
        const { assert!(MAX_REPLY_BYTES > gmux_protocol::network::MAX_REPLY) };

        let path = std::env::temp_dir().join(format!(
            "gmux-preclaim-disconnect-{}.sock",
            crate::unix::identity::daemon_id().unwrap()
        ));
        let server = Server::start_at_with_timeout(
            path.clone(),
            Wake::new().unwrap(),
            Duration::from_secs(2),
        )
        .unwrap();
        let state = RequestState::with_deadline(Instant::now() + Duration::from_secs(2));
        let encoded = encode_request(&serde_json::json!({"method": "new"}), Some(&state)).unwrap();

        // Half-close SHUT_WR stays valid and still receives the reply.
        let mut client = connect(&path).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        client.write_all(&encoded).unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let incoming = server
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert!(!incoming.state.is_expired());
        assert!(incoming.state.begin());
        incoming
            .reply
            .send(serde_json::json!({"ok": true}))
            .unwrap();
        let mut line = String::new();
        BufReader::new(&client).read_line(&mut line).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["ok"], true);

        // Full SHUT_RDWR before claim prevents begin and mark_forwarded, while
        // is_expired stays syscall-free for hot owner-loop pruning.
        let mut client = connect(&path).unwrap();
        client.write_all(&encoded).unwrap();
        let incoming = server
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        client.shutdown(std::net::Shutdown::Both).unwrap();
        drop(client);
        assert!(!incoming.state.is_expired());
        assert!(incoming.state.is_disconnected_or_expired());
        assert!(!incoming.state.begin());
        assert!(!incoming.state.mark_forwarded());
        drop(incoming.reply);

        // Repeat mark_forwarded (e.g. Hello followed by Stop) rechecks peer disconnect
        // while preserving valid SHUT_WR half-close.
        let mut client = connect(&path).unwrap();
        client.write_all(&encoded).unwrap();
        let incoming = server
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert!(incoming.state.mark_forwarded());
        client.shutdown(std::net::Shutdown::Write).unwrap();
        assert!(incoming.state.mark_forwarded());
        client.shutdown(std::net::Shutdown::Both).unwrap();
        drop(client);
        assert!(!incoming.state.mark_forwarded());
        drop(incoming.reply);

        // Dropping the client after claim does not cancel already-claimed work.
        let mut client = connect(&path).unwrap();
        client.write_all(&encoded).unwrap();
        let incoming = server
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert!(incoming.state.begin());
        drop(client);
        assert!(!incoming.state.is_expired());
        assert!(incoming.state.begin());
        drop(incoming.reply);

        // Expired pending state losing the cancellation race before sender drop
        // still reports not_started, not unknown.
        let mut client = connect(&path).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        client.write_all(&encoded).unwrap();
        let incoming = server
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert!(incoming.state.cancel_if_pending());
        assert!(!incoming.state.begin());
        drop(incoming.reply);
        let mut line = String::new();
        BufReader::new(&client).read_line(&mut line).unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["outcome"], "not_started", "{reply}");

        // Contrast SHUT_WR on ordinary _gmux_notify_started:true vs opt-in _gmux_started_rdhup:true.
        let ids = StartedIds {
            daemon: crate::unix::identity::daemon_id().unwrap(),
            tab: 4,
            pane: 5,
        };
        let body = serde_json::json!({"method": "new"});
        for (rdhup, claim_first) in [(false, false), (true, false), (true, true)] {
            let encoded = if rdhup {
                encode_request_with_started_cancel(&body, &state).unwrap()
            } else {
                encode_request_with_started(&body, &state).unwrap()
            };
            let mut client = connect(&path).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            client.write_all(&encoded).unwrap();
            let incoming = server
                .receiver
                .recv_timeout(Duration::from_secs(2))
                .unwrap();
            if claim_first {
                assert!(incoming.state.begin());
            }
            client.shutdown(std::net::Shutdown::Write).unwrap();
            assert!(!incoming.state.is_expired());
            let mut reader = BufReader::new(&client);
            let mut first = String::new();
            if rdhup && !claim_first {
                assert!(incoming.state.is_disconnected_or_expired());
                assert!(!incoming.state.begin());
                assert!(!incoming.state.mark_forwarded());
                drop(incoming.reply);
                reader.read_line(&mut first).unwrap();
                assert_eq!(
                    serde_json::from_str::<Value>(&first).unwrap()["outcome"],
                    "not_started"
                );
            } else {
                assert!(!incoming.state.is_disconnected_or_expired());
                assert!(incoming.state.begin());
                incoming.reply.send_committed(ids, Some("Keep".into()));
                incoming
                    .reply
                    .send(serde_json::json!({"ok": true}))
                    .unwrap();
                let mut second = String::new();
                reader.read_line(&mut first).unwrap();
                reader.read_line(&mut second).unwrap();
                assert_eq!(
                    serde_json::from_str::<Value>(&first).unwrap()["started"]["tab"],
                    4
                );
                assert_eq!(serde_json::from_str::<Value>(&second).unwrap()["ok"], true);
            }
        }
    }

    #[test]
    fn sync_unix_disconnects_preserve_outcome_ids_and_non_timeout_guidance() {
        let daemon = crate::unix::identity::daemon_id().unwrap();
        let ids = StartedIds {
            daemon,
            tab: 1,
            pane: 3,
        };
        let path = std::env::temp_dir().join(format!("gmux-sync-disconnect-{daemon}.sock"));
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            for mode in 0..3 {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut line = String::new();
                BufReader::new(socket.try_clone().unwrap())
                    .read_line(&mut line)
                    .unwrap();
                match mode {
                    0 => {} // Clean EOF after reading complete line.
                    1 => {
                        let _ = socket.write_all(b"{\"tab\":1");
                    } // Truncated EOF.
                    _ => {
                        let _ = socket.write_all(b"{not-json\n");
                    } // Complete malformed JSON line.
                }
            }
        });

        // Clean EOF via call_if_running must never fall back to Ok(None).
        let err = call_if_running(&path, serde_json::json!({"method": "new"}), None).unwrap_err();
        let timeout = err.downcast_ref::<RequestTimeout>().unwrap();
        assert_eq!(timeout.outcome, TimeoutOutcome::Unknown);
        assert_eq!(timeout.started, None);
        assert!(timeout.message.contains("closed before receiving a reply"));
        assert!(timeout.message.contains("check state before retrying"));
        assert!(!timeout.message.to_ascii_lowercase().contains("timed out"));
        let forwarded = error_response(&err);
        let roundtrip = parse_response(&serde_json::to_vec(&forwarded).unwrap()).unwrap_err();
        assert_eq!(
            roundtrip.downcast_ref::<RequestTimeout>().unwrap().outcome,
            TimeoutOutcome::Unknown
        );

        // Truncated EOF reports Unknown with clear non-timeout diagnostic.
        let err = call_at(&path, serde_json::json!({"method": "new"})).unwrap_err();
        let timeout = err.downcast_ref::<RequestTimeout>().unwrap();
        assert_eq!(timeout.outcome, TimeoutOutcome::Unknown);
        assert!(timeout.message.contains("before completing the reply"));
        assert!(timeout.message.contains("check state before retrying"));

        // Complete malformed JSON stays a parse error, not a disconnect outcome.
        let err = call_at(&path, serde_json::json!({"method": "new"})).unwrap_err();
        assert!(err.downcast_ref::<RequestTimeout>().is_none());
        server.join().unwrap();
        std::fs::remove_file(path).unwrap();

        // Known started IDs are preserved across clean EOF and truncated EOF.
        for partial in [None, Some(b"{\"result\":".as_slice())] {
            let (mut client, mut peer) = UnixStream::pair().unwrap();
            client.set_nonblocking(true).unwrap();
            if let Some(bytes) = partial {
                peer.write_all(bytes).unwrap();
            }
            drop(peer);
            let err = read_line_with_deadline(
                &mut client,
                1024,
                Instant::now() + Duration::from_secs(1),
                None,
                Some(ids),
            )
            .unwrap_err();
            let timeout = err.downcast_ref::<RequestTimeout>().unwrap();
            assert_eq!(timeout.outcome, TimeoutOutcome::Started);
            assert_eq!(timeout.started, Some(ids));
            assert!(timeout.message.contains("tab 1, pane 3"));
            assert!(timeout.message.contains("check state before retrying"));
            let forwarded = error_response(&err);
            let roundtrip = parse_response(&serde_json::to_vec(&forwarded).unwrap()).unwrap_err();
            let rt = roundtrip.downcast_ref::<RequestTimeout>().unwrap();
            assert_eq!(rt.outcome, TimeoutOutcome::Started);
            assert_eq!(rt.started, Some(ids));
        }

        // Write broken pipe reports disconnect outcome while preserving known IDs.
        let (mut client, peer) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        drop(peer);
        let err = write_all_with_deadline(
            &mut client,
            b"{\"method\":\"new\"}\n",
            Instant::now() + Duration::from_secs(1),
            None,
            Some(ids),
        )
        .unwrap_err();
        let timeout = err.downcast_ref::<RequestTimeout>().unwrap();
        assert_eq!(timeout.outcome, TimeoutOutcome::Started);
        assert_eq!(timeout.started, Some(ids));
        assert!(timeout.message.contains("broke before finishing"));
        assert!(timeout.message.contains("check state before retrying"));

        // Direct IO error classification covers reset, broken pipe, abort, EOF, and write zero.
        for kind in [
            std::io::ErrorKind::BrokenPipe,
            std::io::ErrorKind::ConnectionReset,
            std::io::ErrorKind::ConnectionAborted,
            std::io::ErrorKind::UnexpectedEof,
            std::io::ErrorKind::WriteZero,
        ] {
            let io_err = std::io::Error::new(kind, "peer gone");
            let classified = RequestTimeout::from_disconnect(&io_err, None).unwrap();
            assert_eq!(classified.outcome, TimeoutOutcome::Unknown);
            assert!(classified.message.contains("check state before retrying"));
        }
        assert!(
            RequestTimeout::from_disconnect(&std::io::Error::from(std::io::ErrorKind::Other), None)
                .is_none()
        );
    }

    #[test]
    fn wake_coalesces_notifications_and_rearms_after_drain() {
        let wake = Wake::new().unwrap();
        let mut fd = libc::pollfd {
            fd: wake.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = |fd: &mut libc::pollfd| unsafe { libc::poll(fd, 1, 0) };
        wake.drain();
        assert_eq!(ready(&mut fd), 0);
        let writer = wake.clone();
        std::thread::spawn(move || {
            for _ in 0..1000 {
                writer.notify();
            }
        })
        .join()
        .unwrap();
        assert_eq!(ready(&mut fd), 1);
        wake.drain();
        assert_eq!(ready(&mut fd), 0);
        wake.notify();
        assert_eq!(ready(&mut fd), 1);
        wake.drain();
        assert_eq!(ready(&mut fd), 0);
    }

    #[test]
    fn progress_write_obeys_absolute_deadline_under_slow_reader_backpressure() {
        let daemon = crate::unix::identity::daemon_id().unwrap();
        let ids = StartedIds {
            daemon,
            tab: 1,
            pane: 2,
        };
        let (server, mut client) = UnixStream::pair().unwrap();
        server
            .set_write_timeout(Some(SERVER_WRITE_TIMEOUT))
            .unwrap();
        let fill = [b'z'; 1024];
        loop {
            let n = unsafe {
                libc::send(
                    server.as_raw_fd(),
                    fill.as_ptr().cast(),
                    fill.len(),
                    libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
                )
            };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
                break;
            }
        }
        // Drain 1 KiB every 40 ms so per-write timeouts would keep resetting.
        let (done_tx, done_rx) = mpsc::channel();
        let drainer = std::thread::spawn(move || {
            use std::io::Read;
            let mut buf = [0u8; 1024];
            while done_rx.recv_timeout(Duration::from_millis(40)).is_err() {
                if client.read(&mut buf).unwrap_or(0) == 0 {
                    break;
                }
            }
        });
        let state = RequestState::with_deadline(Instant::now() + Duration::from_secs(2));
        assert!(state.begin());
        let (tx, rx) = mpsc::sync_channel(2);
        tx.send(ReplyMessage::Committed {
            ids,
            notice: Some(CommittedNotice::Tab("x".repeat(64 * 1024))),
        })
        .unwrap();
        let started = Instant::now();
        let reply = wait_for_reply(
            &server,
            &rx,
            &state,
            Instant::now() + Duration::from_millis(160),
            &Wake::new().unwrap(),
        );
        let elapsed = started.elapsed();
        let _ = done_tx.send(());
        drainer.join().unwrap();
        assert!(reply.is_none(), "{reply:?}");
        assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
        assert_eq!(
            unsafe { libc::fcntl(server.as_raw_fd(), libc::F_GETFL) } & libc::O_NONBLOCK,
            0
        );

        // Already-expired completion deadline preserves the final started timeout reply.
        let (server, _client) = UnixStream::pair().unwrap();
        let (tx, rx) = mpsc::sync_channel(2);
        tx.send(ReplyMessage::Committed {
            ids,
            notice: Some(CommittedNotice::Tab("Late".into())),
        })
        .unwrap();
        let reply = wait_for_reply(
            &server,
            &rx,
            &state,
            Instant::now() - Duration::from_millis(1),
            &Wake::new().unwrap(),
        )
        .unwrap();
        assert_eq!(reply["outcome"], "started");
        assert_eq!(reply["tab"], 1);
        assert_eq!(reply["pane"], 2);
    }
}
