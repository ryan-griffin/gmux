//! Clipboard authority is tied to one attached desktop connection and one pane.
use super::*;
use gmux_protocol::{
    clipboard::{self, Destination, ReadEvent, ReadRequest, ReadResult, ReadStatus},
    transport::StreamCommand,
};

const MAX_PENDING_READS: usize = 16;
const MAX_READ_MEMORY: usize = 16 * 1024 * 1024;

// The pinned native Kitty encoder adds less than 1024 header bytes to each
// 5464-byte base64 DATA packet. OSC 52 is smaller. Count duplicate requests
// before reserving, and leave room for status and the bounded targets listing.
fn response_budget(request: &ReadRequest, result: &ReadResult) -> anyhow::Result<(usize, usize)> {
    let mut raw = 0;
    let mut packets = 0;
    for mime in &request.mimes {
        if let Some(c) = result.contents.iter().find(|c| &c.mime == mime) {
            raw += c.len;
            anyhow::ensure!(
                raw <= clipboard::MAX_READ_BYTES,
                "Expanded clipboard reply is too large"
            );
            packets += c.len.div_ceil(4096);
        }
    }
    Ok((
        4096 + usize::from(request.list) * 8192 + packets * 6500,
        raw,
    ))
}

struct Pending {
    request: ReadRequest,
    frontend: u64,
    deadline: Instant,
    result: Option<ReadResult>,
    data: Vec<u8>,
    reserved: usize,
    responding: bool,
}
struct PasteLease {
    frontend: u64,
    destination: Destination,
    epoch: u64,
    serial: u64,
    state: PasteState,
}
enum PasteState {
    Kitty(Instant),
    Text(Instant),
    Confirm { text: String, bracketed: bool },
}
impl PasteState {
    fn deadline(&self) -> Option<Instant> {
        match self {
            Self::Kitty(end) | Self::Text(end) => Some(*end),
            Self::Confirm { .. } => None,
        }
    }
}
#[derive(Default)]
pub(super) struct Broker {
    pending: HashMap<u64, Pending>,
    leases: HashMap<u64, PasteLease>,
    pump: VecDeque<u64>,
    cooldown: HashMap<u64, Instant>,
    rates: HashMap<u64, (f64, Instant)>,
}

impl Frontend {
    fn queue_read(&mut self, pane: u64, event: ReadEvent) -> anyhow::Result<()> {
        self.queue(Packet::ClipboardRead(
            gmux_protocol::transport::ClipboardRead { pane, event },
        ))
    }
}
impl Daemon {
    pub(super) fn read_recipient(&self, pane: u64) -> Option<u64> {
        self.frontends
            .iter()
            .filter(|(_, f)| f.attached && f.clipboard_reads && f.is_visible(pane))
            .min_by_key(|(id, f)| (!f.focused, **id))
            .map(|(&id, _)| id)
    }
    pub(super) fn clipboard_deadline(&self) -> Option<Instant> {
        if !self.clipboard.pump.is_empty() {
            return Some(Instant::now());
        }
        self.clipboard
            .pending
            .values()
            .map(|p| p.deadline)
            .chain(
                self.clipboard
                    .leases
                    .values()
                    .filter_map(|p| p.state.deadline()),
            )
            .chain(self.frontends.values().filter_map(|f| f.binary_deadline))
            .min()
    }
    fn failure_result(id: u64, status: ReadStatus) -> ReadResult {
        ReadResult {
            id,
            status,
            epoch: 0,
            available: vec![],
            contents: vec![],
        }
    }
    fn reject_read(&mut self, pane: u64, id: u64, status: ReadStatus) {
        if let Some(session) = self.sessions.get_mut(&pane)
            && session.read_pending() == id
            && let Err(error) = session.complete_read(&Self::failure_result(id, status), &[], 0)
        {
            self.errors.insert(pane, error.to_string());
        }
    }
    fn cancel_read(&mut self, pane: u64, status: ReadStatus) {
        let Some(pending) = self.clipboard.pending.remove(&pane) else {
            return;
        };
        if pending.responding {
            // Already-authorized bytes must finish their frame. Keep pumping;
            // lifecycle validation is no longer a reason to truncate the OSC.
            self.clipboard.pending.insert(pane, pending);
            return;
        }
        self.reject_read(pane, pending.request.id, status);
        if let Some(frontend) = self.frontends.get_mut(&pending.frontend) {
            let _ = frontend.queue_read(
                pane,
                ReadEvent::Cancel {
                    id: pending.request.id,
                },
            );
        }
    }
    pub(super) fn cancel_frontend_reads(&mut self, frontend: u64) {
        let panes: Vec<_> = self
            .clipboard
            .pending
            .iter()
            .filter(|(_, p)| p.frontend == frontend)
            .map(|(&id, _)| id)
            .collect();
        for pane in panes {
            self.cancel_read(pane, ReadStatus::Denied);
        }
        let panes: Vec<_> = self
            .clipboard
            .leases
            .iter()
            .filter(|(_, p)| p.frontend == frontend)
            .map(|(&id, _)| id)
            .collect();
        for pane in panes {
            self.revoke_paste(pane);
        }
    }
    fn revoke_paste(&mut self, pane: u64) {
        self.clipboard.leases.remove(&pane);
        if let Some(session) = self.sessions.get_mut(&pane) {
            session.clear_grants();
        }
    }
    pub(super) fn clipboard_changed(&mut self, frontend: u64, destination: Destination) {
        let panes: Vec<_> = self
            .clipboard
            .leases
            .iter()
            .filter(|(_, p)| p.frontend == frontend && p.destination == destination)
            .map(|(&id, _)| id)
            .collect();
        for pane in panes {
            self.revoke_paste(pane);
        }
        let panes: Vec<_> = self
            .clipboard
            .pending
            .iter()
            .filter(|(_, p)| {
                p.frontend == frontend && p.request.granted && p.request.destination == destination
            })
            .map(|(&id, _)| id)
            .collect();
        for pane in panes {
            self.cancel_read(pane, ReadStatus::Denied);
        }
    }
    pub(super) fn admit_read(
        &mut self,
        pane: u64,
        recipient: Option<u64>,
        mut request: ReadRequest,
    ) {
        if self
            .sessions
            .get(&pane)
            .is_none_or(|s| s.exited() || s.read_pending() != request.id)
        {
            return;
        }
        // Delivering clipboard writes from the same poll can detach the recipient.
        let Some((frontend_id, frontend)) =
            recipient.and_then(|id| Some((id, self.frontends.get(&id)?)))
        else {
            self.reject_read(pane, request.id, ReadStatus::Unsupported);
            return;
        };
        let now = Instant::now();
        if request.granted {
            let lease = self.clipboard.leases.get(&pane).filter(|p| {
                matches!(p.state, PasteState::Kitty(end) if end > now)
                    && p.frontend == frontend_id
                    && p.destination == request.destination
                    && p.epoch == frontend.clipboard_epochs[p.destination as usize]
            });
            // A native grant alone cannot authorize a different window or clipboard.
            let Some(lease) = lease else {
                self.reject_read(pane, request.id, ReadStatus::Denied);
                return;
            };
            request.epoch = Some(lease.epoch);
            request.paste_serial = Some(lease.serial);
            self.revoke_paste(pane);
        }
        if request.validate().is_err()
            || self.clipboard.pending.len() >= MAX_PENDING_READS
            || self
                .clipboard
                .pending
                .values()
                .any(|p| p.frontend == frontend_id)
            || self
                .clipboard
                .cooldown
                .get(&pane)
                .is_some_and(|until| *until > now && !request.granted && !request.mimes.is_empty())
        {
            self.reject_read(pane, request.id, ReadStatus::Busy);
            return;
        }
        let bucket = self
            .clipboard
            .rates
            .entry(frontend_id)
            .or_insert((8.0, now));
        bucket.0 = (bucket.0 + 2.0 * now.duration_since(bucket.1).as_secs_f64()).min(8.0);
        bucket.1 = now;
        if bucket.0 < 1.0 {
            self.reject_read(pane, request.id, ReadStatus::Busy);
            return;
        }
        bucket.0 -= 1.0;
        let event = ReadEvent::Request {
            request: request.clone(),
        };
        let frontend = self.frontends.get_mut(&frontend_id).unwrap();
        let mut deadline = now + clipboard::READ_TIMEOUT;
        if frontend.output.image_delivery_pending() {
            deadline += clipboard::DELIVERY_TIMEOUT;
        }
        if frontend.queue_read(pane, event).is_err() {
            self.reject_read(pane, request.id, ReadStatus::Busy);
            return;
        }
        self.clipboard.pending.insert(
            pane,
            Pending {
                request,
                frontend: frontend_id,
                deadline,
                result: None,
                data: vec![],
                reserved: 0,
                responding: false,
            },
        );
    }
    fn send_desktop_paste(&mut self, pane: u64, text: &str, bytes: &[u8]) -> anyhow::Result<()> {
        let session = self.sessions.get_mut(&pane).unwrap();
        session.send(bytes)?;
        if !text.is_empty() && session.acknowledge_program_status() {
            self.metadata_changed.insert(pane);
        }
        Ok(())
    }
    pub(super) fn desktop_paste_text(
        &mut self,
        frontend_id: u64,
        frontend: &mut Frontend,
        pane: u64,
        serial: u64,
        epoch: u64,
        text: String,
    ) -> anyhow::Result<()> {
        let lease = self
            .clipboard
            .leases
            .get_mut(&pane)
            .filter(|p| {
                matches!(p.state, PasteState::Text(end) if end > Instant::now())
                    && p.frontend == frontend_id
                    && p.serial == serial
                    && p.epoch == epoch
                    && epoch == frontend.clipboard_epochs[p.destination as usize]
            })
            .ok_or_else(|| anyhow::anyhow!("Expired desktop paste"))?;
        anyhow::ensure!(
            frontend.is_visible(pane) && text.len() <= clipboard::MAX_READ_BYTES,
            "Invalid desktop paste"
        );
        let session = self.sessions.get_mut(&pane).unwrap();
        let bytes = session.checked_paste(&text)?;
        frontend.queue_read(
            pane,
            ReadEvent::PasteResult {
                serial,
                confirm: bytes.is_none(),
            },
        )?;
        if let Some(bytes) = bytes {
            self.clipboard.leases.remove(&pane);
            self.send_desktop_paste(pane, &text, &bytes)?;
        } else {
            lease.state = PasteState::Confirm {
                text,
                bracketed: session.mode(2004),
            };
        }
        Ok(())
    }
    /// Called with the current frontend temporarily removed from self.frontends.
    pub(super) fn clipboard_input(
        &mut self,
        frontend_id: u64,
        frontend: &mut Frontend,
        pane: u64,
        command: &StreamCommand,
    ) -> anyhow::Result<bool> {
        match command {
            StreamCommand::UserPaste {
                serial,
                destination,
                epoch,
                mimes,
            } => {
                anyhow::ensure!(
                    frontend.clipboard_reads
                        && frontend.is_visible(pane)
                        && *serial > frontend.paste_serial,
                    "Invalid desktop paste intent"
                );
                clipboard::validate_targets(mimes)?;
                anyhow::ensure!(
                    *epoch == frontend.clipboard_epochs[*destination as usize],
                    "Clipboard changed before paste"
                );
                frontend.paste_serial = *serial;
                // Only one desktop text transfer or confirmation per window.
                self.clipboard.leases.retain(|_, p| {
                    p.frontend != frontend_id || matches!(p.state, PasteState::Kitty(_))
                });
                self.revoke_paste(pane);
                // Each frontend has at most one unanswered read. A new paste
                // supersedes it even in another pane. This frontend is removed
                // from self.frontends during input, so queue its cancel here.
                if let Some((previous, id)) =
                    self.clipboard.pending.iter().find_map(|(&pane, p)| {
                        (p.frontend == frontend_id && !p.responding).then_some((pane, p.request.id))
                    })
                {
                    self.cancel_read(previous, ReadStatus::Busy);
                    frontend.queue_read(previous, ReadEvent::Cancel { id })?;
                }
                // A response already encoding finishes its OSC; send() queues
                // a paste for that pane after the complete response.
                self.cancel_read(pane, ReadStatus::Busy);
                let session = self.sessions.get_mut(&pane).unwrap();
                anyhow::ensure!(!session.exited(), "Session is closed");
                let rich = session.mode(5522);
                let now = Instant::now();
                let lease = PasteLease {
                    frontend: frontend_id,
                    destination: *destination,
                    epoch: *epoch,
                    serial: *serial,
                    state: if rich {
                        PasteState::Kitty(now + clipboard::TRANSFER_TIMEOUT)
                    } else {
                        PasteState::Text(now + clipboard::DELIVERY_TIMEOUT)
                    },
                };
                if rich {
                    session.user_paste(*destination, mimes)?;
                } else {
                    frontend.queue_read(
                        pane,
                        ReadEvent::PasteText {
                            serial: *serial,
                            destination: *destination,
                            epoch: *epoch,
                        },
                    )?;
                }
                self.clipboard.leases.insert(pane, lease);
            }
            StreamCommand::UserPasteBegin { serial, epoch, .. } => {
                let now = Instant::now();
                let lease = self.clipboard.leases.get_mut(&pane).filter(|p| {
                    matches!(p.state, PasteState::Text(end) if end > now)
                        && p.frontend == frontend_id
                        && p.serial == *serial
                        && p.epoch == *epoch
                        && *epoch == frontend.clipboard_epochs[p.destination as usize]
                });
                let Some(PasteLease {
                    state: PasteState::Text(end),
                    ..
                }) = lease
                else {
                    anyhow::bail!("Expired desktop paste");
                };
                *end = (*end).min(now + clipboard::TRANSFER_TIMEOUT);
                return Ok(false);
            }
            StreamCommand::UserPasteDecision { serial, approve } => {
                let Some(lease) = self.clipboard.leases.get(&pane).filter(|p| {
                    p.frontend == frontend_id
                        && p.serial == *serial
                        && matches!(p.state, PasteState::Confirm { .. })
                }) else {
                    return Ok(true);
                };
                let valid = *approve
                    && frontend.clipboard_reads
                    && frontend.is_visible(pane)
                    && lease.epoch == frontend.clipboard_epochs[lease.destination as usize];
                let lease = self.clipboard.leases.remove(&pane).unwrap();
                let session = self.sessions.get_mut(&pane).unwrap();
                if valid
                    && !session.exited()
                    && let PasteState::Confirm { text, bracketed } = lease.state
                    && session.mode(2004) == bracketed
                    && !session.mode(5522)
                {
                    let bytes = session.paste(&text)?;
                    self.send_desktop_paste(pane, &text, &bytes)?;
                }
            }
            StreamCommand::ClipboardReadResult { result } => {
                let Some(p) = self.clipboard.pending.get(&pane) else {
                    return Ok(true);
                };
                if p.frontend != frontend_id
                    || p.request.id != result.id
                    || p.responding
                    || p.deadline <= Instant::now()
                {
                    return Ok(true);
                }
                let total = result.byte_len()?;
                let used: usize = self.clipboard.pending.values().map(|p| p.reserved).sum();
                let p = self
                    .clipboard
                    .pending
                    .get_mut(&pane)
                    .ok_or_else(|| anyhow::anyhow!("Expired clipboard read"))?;
                anyhow::ensure!(
                    p.frontend == frontend_id
                        && p.request.id == result.id
                        && p.result.is_none()
                        && !p.responding
                        && p.deadline > Instant::now(),
                    "Stale clipboard result"
                );
                anyhow::ensure!(
                    result
                        .contents
                        .iter()
                        .all(|c| p.request.mimes.contains(&c.mime))
                        && (p.request.list || result.available.is_empty()),
                    "Unrequested clipboard data"
                );
                let Ok((_, expanded)) = response_budget(&p.request, result) else {
                    self.cancel_read(pane, ReadStatus::Busy);
                    return Ok(true);
                };
                // Reserve both exact-sized raw copies during completion. The
                // native copy expands repeated MIME entries and has less than
                // 8 KiB of descriptors. Include the owned request metadata too.
                let memory = total + expanded + 16 * 1024;
                if used + memory > MAX_READ_MEMORY || self.clipboard.pump.len() >= 4 {
                    self.cancel_read(pane, ReadStatus::Busy);
                    return Ok(true);
                }
                let p = self.clipboard.pending.get_mut(&pane).unwrap();
                if p.request.granted && result.status == ReadStatus::Success {
                    anyhow::ensure!(
                        Some(result.epoch) == p.request.epoch
                            && result.epoch
                                == frontend.clipboard_epochs[p.request.destination as usize],
                        "Clipboard changed after paste"
                    );
                }
                if result.status == ReadStatus::Denied {
                    self.clipboard
                        .cooldown
                        .insert(pane, Instant::now() + Duration::from_secs(30));
                }
                if p.data.try_reserve_exact(total).is_err() {
                    self.cancel_read(pane, ReadStatus::Busy);
                    return Ok(true);
                }
                p.reserved = memory;
                p.deadline = Instant::now() + clipboard::TRANSFER_TIMEOUT;
                p.result = Some(result.clone());
            }
            StreamCommand::ClipboardReadData { id, size, bytes } => {
                anyhow::ensure!(
                    *size == bytes.len() && *size <= clipboard::READ_CHUNK,
                    "Invalid clipboard chunk"
                );
                let Some(p) = self.clipboard.pending.get_mut(&pane) else {
                    return Ok(true);
                };
                if p.frontend != frontend_id
                    || p.request.id != *id
                    || p.responding
                    || p.deadline <= Instant::now()
                {
                    return Ok(true);
                }
                let result = p
                    .result
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("Missing clipboard descriptors"))?;
                anyhow::ensure!(
                    p.data.len() + size <= result.byte_len()?,
                    "Excess clipboard data"
                );
                p.data.extend_from_slice(bytes);
            }
            StreamCommand::ClipboardReadEnd { id } => {
                let Some(p) = self.clipboard.pending.get_mut(&pane) else {
                    return Ok(true);
                };
                if p.frontend != frontend_id
                    || p.request.id != *id
                    || p.responding
                    || p.deadline <= Instant::now()
                {
                    return Ok(true);
                }
                let result = p
                    .result
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("Missing clipboard descriptors"))?;
                anyhow::ensure!(
                    p.data.len() == result.byte_len()?,
                    "Incomplete clipboard data"
                );
                anyhow::ensure!(
                    result.status != ReadStatus::Success
                        || result.epoch
                            == frontend.clipboard_epochs[p.request.destination as usize],
                    "Clipboard changed during read"
                );
                let mut offset = 0;
                for c in &result.contents {
                    let data = &p.data[offset..offset + c.len];
                    offset += c.len;
                    if c.mime == "text/plain" || c.mime == "text/plain;charset=utf-8" {
                        anyhow::ensure!(
                            !data.contains(&0) && std::str::from_utf8(data).is_ok(),
                            "Invalid clipboard text"
                        );
                    }
                }
                let reservation = if result.status == ReadStatus::Success {
                    let Ok((bytes, _)) = response_budget(&p.request, result) else {
                        self.cancel_read(pane, ReadStatus::Busy);
                        return Ok(true);
                    };
                    bytes
                } else {
                    0
                };
                let queued: usize = self
                    .sessions
                    .values()
                    .map(TerminalSession::clipboard_queue_budget)
                    .sum();
                if result.status == ReadStatus::Success && queued + reservation > 32 * 1024 * 1024 {
                    self.cancel_read(pane, ReadStatus::Busy);
                    return Ok(true);
                }
                let status = result.status;
                if self
                    .sessions
                    .get_mut(&pane)
                    .unwrap()
                    .complete_read(result, &p.data, reservation)
                    .is_err()
                {
                    self.cancel_read(pane, ReadStatus::Busy);
                    return Ok(true);
                }
                p.data = vec![];
                if status == ReadStatus::Success {
                    p.responding = true;
                    self.clipboard.pump.push_back(pane);
                } else {
                    self.clipboard.pending.remove(&pane);
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
    pub(super) fn maintain_clipboard(&mut self) {
        let now = Instant::now();
        let stalled: Vec<_> = self
            .frontends
            .iter()
            .filter(|(_, f)| f.binary_deadline.is_some_and(|at| at <= now))
            .map(|(&id, _)| id)
            .collect();
        for &id in &stalled {
            let panes: Vec<_> = self
                .clipboard
                .pending
                .iter()
                .filter(|(_, p)| p.frontend == id)
                .map(|(&pane, _)| pane)
                .collect();
            for pane in panes {
                self.cancel_read(pane, ReadStatus::Busy);
            }
            self.frontends.remove(&id);
            self.cancel_frontend_reads(id);
        }
        if !stalled.is_empty() {
            self.git_dirty = true;
            self.sync_views(None);
        }
        self.clipboard
            .rates
            .retain(|id, _| self.frontends.contains_key(id));
        let revoked: Vec<_> = self
            .clipboard
            .leases
            .iter()
            .filter(|(pane, p)| {
                p.state.deadline().is_some_and(|end| end <= now)
                    || self.sessions.get(pane).is_none_or(TerminalSession::exited)
                    || self
                        .frontends
                        .get(&p.frontend)
                        .is_none_or(|f| !f.clipboard_reads || !f.is_visible(**pane))
                    || self.read_recipient(**pane) != Some(p.frontend)
            })
            .map(|(&id, _)| id)
            .collect();
        for pane in revoked {
            self.revoke_paste(pane);
        }
        let invalid: Vec<_> = self
            .clipboard
            .pending
            .iter()
            .filter(|(pane, p)| {
                !p.responding
                    && (p.deadline <= now
                        || self.sessions.get(pane).is_none_or(TerminalSession::exited)
                        || self
                            .frontends
                            .get(&p.frontend)
                            .is_none_or(|f| !f.clipboard_reads || !f.is_visible(**pane)))
            })
            .map(|(&id, _)| id)
            .collect();
        for pane in invalid {
            self.cancel_read(pane, ReadStatus::Busy);
        }
        self.clipboard
            .cooldown
            .retain(|pane, deadline| *deadline > now && self.sessions.contains_key(pane));
        // Exactly one bounded native encoding step per event-loop turn.
        if let Some(pane) = self.clipboard.pump.pop_front() {
            let Some(session) = self
                .sessions
                .get_mut(&pane)
                .filter(|s| s.read_pending() != 0)
            else {
                self.clipboard.pending.remove(&pane);
                return;
            };
            match session.step_read() {
                Ok(false) => self.clipboard.pump.push_back(pane),
                Err(error) => {
                    session.abort_read();
                    self.errors.insert(pane, error.to_string());
                    self.changed.insert(pane);
                    self.clipboard.pending.remove(&pane);
                }
                Ok(true) => {
                    if let Some(pending) = self.clipboard.pending.remove(&pane)
                        && pending.request.granted
                        && let Some(result) = pending.result
                        && result.contents.iter().any(|item| item.len != 0)
                        && session.acknowledge_program_status()
                    {
                        self.metadata_changed.insert(pane);
                    }
                }
            }
        }
    }
}
