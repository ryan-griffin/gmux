//! Window command state machine. No widgets, callbacks, I/O, or duplicate execution cache.
//!
//! Connections projects accepted daemon revisions and current organization. The adapter
//! submits commands through Backend, supplies a small selection at command/snapshot
//! boundaries, and applies the returned updates. Viewport ticks do not build or update
//! a window model.
use super::{
    control::{Command, CommandOutput, CommandReply, CommandResult, TabCommand},
    model::{DaemonId, PaneRef, Session, TabFilter, TabRef, WorkspaceCatalog},
    request::RoutedRequest,
};
use anyhow::Context as _;
use std::collections::{HashMap, HashSet};
mod reconcile;
pub use reconcile::{Selection, TabSelection};
use reconcile::{preserve_window_state, remove_exited_panes};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CommandId(u64);

struct Pending {
    reveal: Option<u64>,
    creating: Option<DaemonId>,
    /// The reply arrived and its widget changes are being applied.
    applying: bool,
}

/// A finished command and the presentation change its reply allows.
pub struct Finished {
    pub update: anyhow::Result<Update>,
    pub refresh_on_failure: bool,
}

/// An accepted presentation change. A stale reply still completes its command,
/// but must not replace newer rows. Revealing its surviving output is safe.
pub struct Update {
    pub result: CommandResult,
    pub state: Option<(Session, WorkspaceCatalog)>,
    pub reveal: bool,
    pub previous: Selection,
}

pub struct Controller {
    next: u64,
    revision: u64,
    focus_serial: u64,
    /// Open dialogs, not counting alerts.
    dialogs: usize,
    /// The topmost dialog is an alert.
    alert: bool,
    pending: HashMap<CommandId, Pending>,
    creating: HashMap<DaemonId, usize>,
    exits: HashSet<PaneRef>,
    restore: Option<(TabRef, Option<TabRef>, TabFilter)>,
    closed: bool,
}
impl Controller {
    pub fn new(revision: u64) -> Self {
        Self {
            next: 0,
            revision,
            focus_serial: 0,
            dialogs: 0,
            alert: false,
            pending: HashMap::new(),
            creating: HashMap::new(),
            exits: HashSet::new(),
            restore: None,
            closed: false,
        }
    }

    /// Resolve native actions with the same qualified window targets as socket actions.
    pub fn resolve(
        command: &mut Command,
        active_tab: Option<TabRef>,
        active_pane: Option<PaneRef>,
        filter: TabFilter,
    ) -> anyhow::Result<()> {
        match command {
            Command::New { workspace, .. } if workspace.is_none() => {
                *workspace = Some(match filter {
                    TabFilter::All => None,
                    TabFilter::Workspace(id) => Some(id),
                });
            }
            Command::Tab(TabCommand::Split { pane, .. } | TabCommand::Close { pane, .. })
                if pane.is_none() =>
            {
                *pane = Some(active_pane.context("No active terminal")?);
            }
            Command::Move { tab, .. } if tab.is_none() => {
                *tab = Some(active_tab.context("No active tab")?);
            }
            _ => (),
        }
        Ok(())
    }

    /// Start a command. If it waited to be sent, `requested` is the serial that
    /// [`Self::request_reveal`] returned when the user asked for it.
    pub fn begin(
        &mut self,
        request: RoutedRequest,
        requested: Option<u64>,
    ) -> anyhow::Result<(CommandId, RoutedRequest)> {
        anyhow::ensure!(!self.closed, "Window is closed");
        self.next = self.next.checked_add(1).context("No command IDs remain")?;
        let id = CommandId(self.next);
        use gmux_protocol::control::{Command as E, InternalRequest, Request};
        let (reveal, creating) = match &request {
            RoutedRequest::Execution {
                target,
                request: Request::Internal(InternalRequest::Command { command }),
                ..
            } => match command {
                E::New { .. } => (true, Some(target.daemon())),
                E::Tab(gmux_protocol::control::TabCommand::Split { .. }) => (true, None),
                _ => (false, None),
            },
            _ => (false, None),
        };
        if let Some(daemon) = creating {
            *self.creating.entry(daemon).or_default() += 1;
        }
        let reveal = reveal.then(|| requested.unwrap_or_else(|| self.request_reveal()));
        self.pending.insert(
            id,
            Pending {
                reveal,
                creating,
                applying: false,
            },
        );
        Ok((id, request))
    }

    /// Let a new request decide what the window shows, instead of any earlier one.
    pub fn request_reveal(&mut self) -> u64 {
        self.focus_serial += 1;
        self.focus_serial
    }

    /// Every reply enters here, including dispatch failures. Unknown replies
    /// after teardown have no effects.
    pub fn reply(
        &mut self,
        id: CommandId,
        reply: anyhow::Result<CommandReply>,
        current: Selection,
    ) -> Option<Finished> {
        let pending = self.pending.get_mut(&id)?;
        if std::mem::replace(&mut pending.applying, true) {
            return None;
        }
        let creating = pending.creating.take();
        let requested = pending.reveal;
        let reveal = requested.is_some_and(|serial| self.unmoved_since(serial));
        if let Some(daemon) = creating {
            let count = self.creating.get_mut(&daemon).unwrap();
            *count -= 1;
            if *count == 0 {
                self.creating.remove(&daemon);
            }
        }
        Some(Finished {
            update: reply.map(|reply| self.prepare(reply, reveal, current)),
            refresh_on_failure: creating.is_some(),
        })
    }

    /// Acknowledge widget application and any refresh after a presentation failure.
    /// Keep exits until then so even a failed final command cannot resurrect panes
    /// from the cached execution used to release deferred rows.
    pub fn settled(&mut self, id: CommandId) {
        if self
            .pending
            .get(&id)
            .is_some_and(|pending| pending.applying)
        {
            self.pending.remove(&id);
        }
        if self.pending.is_empty() {
            self.exits.clear();
        }
    }

    pub fn shared(&mut self, reply: CommandReply, current: Selection) -> Option<Update> {
        if self.closed || reply.revision <= self.revision {
            return None;
        }
        // Shared snapshots never reveal a command's output.
        Some(self.prepare(reply, false, current))
    }

    fn prepare(&mut self, mut reply: CommandReply, reveal: bool, mut current: Selection) -> Update {
        if reply.revision < self.revision {
            return Update {
                result: reply.result,
                state: None,
                reveal,
                previous: current,
            };
        }
        self.revision = reply.revision;
        remove_exited_panes(&mut reply, &self.exits);
        let revealed = match reply.result.output {
            CommandOutput::New { tab, .. } if reveal => Some(tab),
            _ => None,
        };
        reply.session.tabs.retain(|tab| {
            current.tabs.contains_key(&tab.id)
                || revealed == Some(tab.id)
                || !self.creating.contains_key(&tab.id.daemon)
        });
        if let Some((desired, fallback, filter)) = self.restore {
            if current.active != fallback || current.filter != filter {
                self.restore = None;
            } else if reply.session.tabs.iter().any(|t| t.id == desired) {
                current.active = Some(desired);
                self.restore = None;
            }
        }
        preserve_window_state(&mut reply.session, &reply.catalog, &current);
        if let Some((_, fallback, filter)) = &mut self.restore {
            // Reconciliation can select a fallback before the saved connection
            // arrives. Only navigation should cancel the pending restoration.
            *fallback = reply.session.active;
            *filter = reply.session.filter;
        }
        Update {
            result: reply.result,
            state: Some((reply.session, reply.catalog)),
            reveal,
            previous: current,
        }
    }

    /// Explicit navigation invalidates pending reveals even if the user returns to
    /// their original selection. Adapter-driven focus restoration is not navigation.
    pub fn navigated(&mut self) {
        self.focus_moved();
        self.restore = None;
    }
    /// The user typed in the terminal shown while the saved tab's connection is pending,
    /// so keep showing it. Replies to their own commands can still change the view.
    pub fn typed(&mut self) {
        self.restore = None;
    }
    /// The user moved to another part of the window. Commands they started before no
    /// longer decide what it shows.
    pub fn focus_moved(&mut self) {
        self.focus_serial += 1;
    }
    /// The visible dialog changed. The user opened or dismissed it, unless it is an
    /// alert, which only holds replies back while it is on top. `dialogs` counts the
    /// others, which can be above or below an alert.
    pub fn dialog_changed(&mut self, dialogs: usize, alert: bool) {
        self.alert = alert;
        if std::mem::replace(&mut self.dialogs, dialogs) != dialogs {
            self.focus_moved();
        }
    }
    /// Identifies where the user is now, for a later [`Self::unmoved_since`].
    pub fn focus_serial(&self) -> u64 {
        self.focus_serial
    }
    /// Whether the reply to a request made at `focus_serial` may still change the
    /// selected tab, the sidebar, or keyboard focus.
    pub fn unmoved_since(&self, focus_serial: u64) -> bool {
        !self.alert && self.focus_serial == focus_serial
    }
    pub fn restore_selection(
        &mut self,
        desired: TabRef,
        fallback: Option<TabRef>,
        filter: TabFilter,
    ) {
        self.restore = Some((desired, fallback, filter));
    }
    pub fn exited(&mut self, pane: PaneRef) {
        if !self.pending.is_empty() {
            self.exits.insert(pane);
        }
    }
    pub fn close(&mut self) {
        self.closed = true;
        self.pending.clear();
        self.creating.clear();
        self.exits.clear();
        self.restore = None;
    }
}

#[cfg(test)]
mod tests;
