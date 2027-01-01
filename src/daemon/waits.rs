//! Replies held until a pane's command finishes. A wait keeps its caller's socket but
//! no thread, control slot, or periodic timer.
use super::*;
use crate::commands::{Activity, START_TIMEOUT};
use gmux_protocol::control::{WaitOutcome, WaitReply, WaitSent};

const MAX_WAITS: usize = 64;
/// How many programs that closed their panes can still be waited for.
const MAX_FINISHED: usize = 256;

/// The caller's end of a wait. Its closing cancels the wait.
pub(super) enum Peer {
    Local(std::sync::Arc<UnixStream>),
    Remote {
        // The connection closes when its reactor finds this dropped, so it has to be
        // dropped before `wake`.
        reply: std::sync::mpsc::SyncSender<Value>,
        wake: WakeOnDrop,
        cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    },
}
pub(super) struct WakeOnDrop(pub(super) gmux_platform::unix::ipc::Wake);
impl Drop for WakeOnDrop {
    fn drop(&mut self) {
        self.0.notify();
    }
}
impl Peer {
    fn send(&self, value: &impl serde::Serialize) {
        let value = serde_json::to_value(value).expect("Wait replies are plain JSON");
        match self {
            Self::Local(stream) => {
                // These short lines are the only ones on the socket, so they fit its
                // buffer and never block the owner thread.
                let line = format!("{value}\n");
                unsafe {
                    libc::send(
                        stream.as_raw_fd(),
                        line.as_ptr().cast(),
                        line.len(),
                        libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
                    );
                }
            }
            Self::Remote { reply, wake, .. } => {
                let _ = reply.try_send(value);
                wake.0.notify();
            }
        }
    }
    fn cancelled(&self) -> bool {
        match self {
            // The event loop polls the socket.
            Self::Local(_) => false,
            Self::Remote { cancelled, .. } => cancelled.load(std::sync::atomic::Ordering::Acquire),
        }
    }
}

enum Stage {
    /// Hold the text until the shell can read it.
    Holding { text: String, until: Instant },
    /// Give a shell that has not reported anything time to start.
    Starting { until: Instant },
    /// A command is running, or a submitted line is about to start one.
    Watching,
}

struct Wait {
    pane: u64,
    peer: Peer,
    stage: Stage,
    /// Whether the text was sent, for a wait that has one.
    sent: Option<bool>,
    deadline: Option<Instant>,
}

type Ended = (WaitOutcome, Option<i32>, Option<String>);

fn failed(outcome: WaitOutcome, message: impl Into<String>) -> Ended {
    (outcome, None, Some(message.into()))
}
fn finished(status: Option<i32>) -> Ended {
    match status {
        Some(_) => (WaitOutcome::Finished, status, None),
        None => failed(
            WaitOutcome::NoStatus,
            "The shell did not report an exit status",
        ),
    }
}

impl Wait {
    /// Move on as far as the pane's state allows, and return how the wait ended if it did.
    fn advance(&mut self, session: &mut TerminalSession, now: Instant) -> Option<Ended> {
        self.deadline = None;
        if session.runs_program() {
            if self.sent.is_some() {
                return Some(failed(
                    WaitOutcome::Unsupported,
                    "The pane runs a program instead of a shell, so nothing was sent",
                ));
            }
            // Markers can only come from something inside the program.
            return session.exited().then(|| match session.exit_status() {
                Some(status) => finished(Some(status)),
                None => closed(),
            });
        }
        let activity = session.commands().activity(now);
        if let Stage::Holding { text, until } = &self.stage {
            let until = *until;
            if session.exited() {
                return Some(exited());
            }
            let retry = match activity {
                Activity::Running => {
                    return Some(failed(
                        WaitOutcome::Busy,
                        "The pane is running a command, so nothing was sent",
                    ));
                }
                Activity::Idle { ready } if ready > now => ready,
                // Without bracketed paste, each line would run as its own command.
                Activity::Idle { .. } if text.contains(['\n', '\r']) && !session.mode(2004) => {
                    until
                }
                Activity::Idle { .. } => {
                    if let Err(error) = session.send_text(text, true) {
                        return Some(failed(WaitOutcome::Error, error.to_string()));
                    }
                    session.commands_mut().watch();
                    self.sent = Some(true);
                    self.stage = Stage::Watching;
                    self.peer.send(&WaitSent { sent: true });
                    self.deadline = Some(now + START_TIMEOUT);
                    return None;
                }
                Activity::Submitted { until } => until,
                Activity::Unknown | Activity::Unfinished => until,
            };
            if now < until {
                self.deadline = Some(retry.min(until));
                return None;
            }
            return Some(match activity {
                Activity::Unknown => unsupported(),
                Activity::Idle { .. } => failed(
                    WaitOutcome::Unsupported,
                    "The shell does not accept several lines at once, so nothing was sent",
                ),
                _ => failed(
                    WaitOutcome::Busy,
                    "The pane has an unfinished command line, so nothing was sent",
                ),
            });
        }
        if let Some(status) = session.commands().completed() {
            return Some(finished(status));
        }
        if session.exited() {
            return Some(exited());
        }
        match (activity, &self.stage) {
            (Activity::Running, _) => self.stage = Stage::Watching,
            (Activity::Submitted { until }, _) => {
                self.stage = Stage::Watching;
                self.deadline = Some(until);
            }
            (Activity::Unknown, &Stage::Starting { until }) if now < until => {
                self.deadline = Some(until);
            }
            (Activity::Unknown, _) => return Some(unsupported()),
            (Activity::Idle { .. }, Stage::Starting { .. }) => {
                return Some(finished(session.commands().last_status()));
            }
            (Activity::Idle { .. }, _) => {
                return Some(failed(
                    WaitOutcome::NotStarted,
                    "The command line did not start a command",
                ));
            }
            (Activity::Unfinished, _) => {
                return Some(failed(
                    WaitOutcome::NotStarted,
                    "The shell is waiting for the rest of an unfinished command line",
                ));
            }
        }
        None
    }

    fn finish(&self, (outcome, exit_code, error): Ended) {
        self.peer.send(&WaitReply {
            pane: self.pane,
            outcome,
            exit_code,
            sent: self.sent,
            error,
        });
    }
}
fn exited() -> Ended {
    failed(WaitOutcome::Closed, "The pane's shell exited")
}
fn closed() -> Ended {
    failed(WaitOutcome::Closed, "The pane was closed")
}
fn unsupported() -> Ended {
    failed(
        WaitOutcome::Unsupported,
        "The shell does not report its commands. See shell integration in the Gmux documentation",
    )
}

#[derive(Default)]
pub(super) struct Waits {
    active: Vec<Wait>,
    /// Panes that closed as their program ended, with its exit status. A quick program can
    /// end before its creator starts to wait. Pane IDs are never reused.
    finished: VecDeque<(u64, i32)>,
}

impl Waits {
    pub(super) fn len(&self) -> usize {
        self.active.len()
    }
    pub(super) fn deadline(&self) -> Option<Instant> {
        self.active.iter().filter_map(|wait| wait.deadline).min()
    }
    /// One entry per wait, in order. Only a hangup is reported, so a caller can close
    /// its sending side. Remote callers are watched by their own reactor.
    pub(super) fn poll_fds(&self) -> impl Iterator<Item = libc::pollfd> {
        self.active.iter().map(|wait| libc::pollfd {
            fd: match &wait.peer {
                Peer::Local(stream) => stream.as_raw_fd(),
                Peer::Remote { .. } => -1,
            },
            events: 0,
            revents: 0,
        })
    }
    /// Drop waits whose callers left, given the polled entries. Unsent text stays unsent.
    pub(super) fn disconnect(&mut self, polled: &[libc::pollfd]) {
        let mut polled = polled.iter();
        self.active.retain(|wait| {
            polled.next().is_none_or(|fd| fd.revents == 0) && !wait.peer.cancelled()
        });
    }
    pub(super) fn finished_program(&self, pane: u64) -> Option<i32> {
        self.finished
            .iter()
            .find_map(|&(id, status)| (id == pane).then_some(status))
    }
    /// End a pane's waits. `status` is that of its program, if it ended by itself.
    pub(super) fn close(&mut self, pane: u64, status: Option<i32>) {
        if let Some(status) = status {
            if self.finished.len() == MAX_FINISHED {
                self.finished.pop_front();
            }
            self.finished.push_back((pane, status));
        }
        self.active.retain(|wait| {
            let open = wait.pane != pane;
            if !open {
                wait.finish(closed());
            }
            open
        });
    }
    fn settle(
        &mut self,
        sessions: &mut HashMap<u64, TerminalSession>,
        now: Instant,
        holding: bool,
    ) {
        self.active.retain_mut(|wait| {
            if matches!(wait.stage, Stage::Holding { .. }) != holding {
                return true;
            }
            let session = sessions.get_mut(&wait.pane).expect("Closing ends waits");
            let ended = wait.advance(session, now);
            ended.map(|ended| wait.finish(ended)).is_none()
        });
    }
}
impl Daemon {
    pub(super) fn start_wait(&mut self, pane: u64, text: Option<String>, peer: Peer) {
        let now = Instant::now();
        let mut wait = Wait {
            pane,
            peer,
            sent: text.is_some().then_some(false),
            stage: match text {
                Some(text) => Stage::Holding {
                    text,
                    until: now + START_TIMEOUT,
                },
                None => Stage::Starting {
                    until: now + START_TIMEOUT,
                },
            },
            deadline: None,
        };
        if self.quitting {
            return wait.finish(stopped());
        }
        if !self.sessions.contains_key(&pane) {
            return wait.finish(finished(self.waits.finished_program(pane)));
        }
        if self.waits.len() >= MAX_WAITS {
            return wait.finish(failed(
                WaitOutcome::Error,
                format!("At most {MAX_WAITS} waits can be active at once"),
            ));
        }
        if matches!(&wait.stage, Stage::Holding { text, .. } if text.trim().is_empty()) {
            return wait.finish(failed(
                WaitOutcome::Error,
                "The text is blank, so there is no command to wait for",
            ));
        }
        // Earlier waits have settled by now, as each loop turn ends with that.
        let session = self.sessions.get_mut(&pane).expect("Resolved pane exists");
        session.commands_mut().watch();
        match wait.advance(session, now) {
            Some(ended) => wait.finish(ended),
            None => self.waits.active.push(wait),
        }
    }
    /// Settle waits after terminal output, input, or a deadline.
    pub(super) fn advance_waits(&mut self) {
        if self.waits.active.is_empty() {
            return;
        }
        let now = Instant::now();
        // Sending held text starts watching for another command, so answer waits for the
        // previous one first.
        self.waits.settle(&mut self.sessions, now, false);
        self.waits.settle(&mut self.sessions, now, true);
    }
    pub(super) fn stop_waits(&mut self) {
        for wait in self.waits.active.drain(..) {
            wait.finish(stopped());
        }
    }
}
fn stopped() -> Ended {
    failed(WaitOutcome::DaemonStopped, "The daemon stopped")
}
