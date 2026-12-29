//! Effects of owner-thread mutations, separate from control reply delivery.
use super::*;
use crate::persistence::{SaveMode, SaveResult};
use crate::scrollback::Refresh;
use gmux_protocol::{
    control::{PaneFailure, ScrollbackReply, StopReply},
    retention::ScrollbackLimits,
};

#[must_use]
pub(super) struct Mutation<T> {
    pub(super) value: T,
    pub(super) effects: Effects,
}
impl<T> Mutation<T> {
    pub(super) fn unchanged(value: T) -> Self {
        Self {
            value,
            effects: Effects::None,
        }
    }
}

// These variants specify the permitted order, rather than independent flags
// that could accidentally apply destructive settings before saving them.
#[must_use]
pub(super) enum Effects {
    None,
    /// The process/topology change is already live. Publish even if saving fails.
    Execution(SavedExecution),
    /// Save first, then publish the policy and prune history on the owner thread.
    ScrollbackSettings(ScrollbackLimits),
    /// Preserve topology while shutting down; checkpoint completion tracks durability.
    Shutdown(Save),
}
enum AfterSave {
    None,
    ScrollbackSettings(ScrollbackLimits),
    Refreshed(ScrollbackReply),
    Shutdown,
}
pub(super) enum Completion {
    Saved,
    SavedWithWarning(String),
    SaveFailed(String),
    Scrollback(ScrollbackReply),
}
pub(super) enum Progress {
    Complete(Completion),
    Saving(PendingEffects),
}
pub(super) struct PendingEffects {
    pub(super) id: u64,
    after_save: AfterSave,
}
impl Effects {
    pub(super) fn start(self, daemon: &mut Daemon, worker: &Worker, mode: SaveMode) -> Progress {
        let (save, after_save) = match self {
            Self::None => return Progress::Complete(Completion::Saved),
            Self::Execution(execution) => {
                // Revision identifies live topology, not disk completion or reply
                // delivery. Reads and streams must never see new topology at an
                // older revision while a command save is pending.
                daemon.revision += 1;
                (Save::Execution(execution), AfterSave::None)
            }
            Self::ScrollbackSettings(limits) => {
                // A looser policy must not expose rows evicted by earlier output.
                let save = daemon.prepare_settings(limits);
                return AfterSave::ScrollbackSettings(limits).submit(daemon, worker, mode, save);
            }
            Self::Shutdown(save) => {
                daemon.quitting = true;
                (save, AfterSave::Shutdown)
            }
        };
        after_save.submit(daemon, worker, mode, Ok(save))
    }
}
impl PendingEffects {
    pub(super) fn complete(
        self,
        daemon: &mut Daemon,
        worker: &Worker,
        result: SaveResult,
    ) -> Progress {
        self.after_save.complete(daemon, worker, result)
    }
}
impl AfterSave {
    fn submit(
        self,
        daemon: &mut Daemon,
        worker: &Worker,
        mode: SaveMode,
        save: anyhow::Result<Save>,
    ) -> Progress {
        match save.and_then(|save| worker.submit(save, mode)) {
            Ok(id) => Progress::Saving(PendingEffects {
                id,
                after_save: self,
            }),
            Err(error) => self.complete(daemon, worker, Err(error.to_string())),
        }
    }

    fn complete(self, daemon: &mut Daemon, worker: &Worker, result: SaveResult) -> Progress {
        let completion = match self {
            Self::ScrollbackSettings(limits) => match result {
                Ok(_) => {
                    if daemon.raises_limit(limits) {
                        daemon.unread_checkpoints.clear();
                        daemon.checkpoints_saved();
                    }
                    let reply = daemon.apply_scrollback_limits(limits);
                    // Capture after pruning. Even an old active screen may now
                    // contain rows that the new policy erased.
                    let save = match daemon.prepare_refresh(false) {
                        Ok(None) => return Progress::Complete(Completion::Scrollback(reply)),
                        Ok(Some(refresh)) => Ok(Save::Refresh(refresh)),
                        Err(error) => Err(error),
                    };
                    return Self::Refreshed(reply).submit(daemon, worker, SaveMode::Explicit, save);
                }
                Err(error) => Completion::Scrollback(ScrollbackReply {
                    limits: daemon.limits,
                    saved: Some(false),
                    applied: Some(false),
                    failures: vec![],
                    error: Some(format!(
                        "Could not durably save scrollback settings; running limits and history are unchanged: {error}"
                    )),
                }),
            },
            Self::Refreshed(mut reply) => {
                match result {
                    Ok(_) => daemon.checkpoints_saved(),
                    Err(error) => {
                        let message =
                            format!("Could not save pruned terminal checkpoints: {error}");
                        reply.error = Some(match reply.error {
                            Some(previous) => format!("{previous}. {message}"),
                            None => message,
                        });
                    }
                }
                Completion::Scrollback(reply)
            }
            Self::None | Self::Shutdown => {
                if matches!(self, Self::Shutdown) {
                    // Failed explicit checkpoints get another attempt at final
                    // shutdown, after preceding writes have drained.
                    daemon.checkpointed = result.is_ok();
                }
                match result {
                    Ok(Some(warning)) => Completion::SavedWithWarning(warning),
                    Ok(None) => Completion::Saved,
                    Err(error) => Completion::SaveFailed(error),
                }
            }
        };
        Progress::Complete(completion)
    }
}
impl Daemon {
    fn raises_limit(&self, limits: ScrollbackLimits) -> bool {
        use gmux_protocol::retention::Limit;
        // Both policies have already resolved defaults.
        let raised = |old, new| match (old, new) {
            (Limit::Count(a), Limit::Count(b)) => b > a,
            (Limit::Count(_), Limit::Mode(_)) => true,
            _ => false,
        };
        raised(self.limits.max_bytes, limits.max_bytes)
            || raised(self.limits.max_lines, limits.max_lines)
    }

    fn prepare_settings(&mut self, limits: ScrollbackLimits) -> anyhow::Result<Save> {
        let refresh = if self.raises_limit(limits) {
            self.prepare_refresh(true)?
        } else {
            None
        };
        Ok(Save::Settings(limits, refresh))
    }

    fn prepare_refresh(&mut self, raising: bool) -> anyhow::Result<Option<Refresh>> {
        let mut panes = HashMap::new();
        let mut remaining = crate::scrollback::MAX_TOTAL_BYTES;
        for &id in self.state.scrollback.keys() {
            let session = self.sessions.get_mut(&id).unwrap();
            if let Some(pane) = session
                .refresh_checkpoint(remaining)
                .with_context(|| format!("Could not refresh checkpoint for pane {id}"))?
            {
                remaining -= pane.snapshot.len();
                panes.insert(id, pane);
            }
        }
        // An unread checkpoint cannot be rewritten to fit the current policy, so
        // it is only safe to restore under limits at least as strict.
        let unread: Vec<_> = self
            .unread_checkpoints
            .keys()
            .map(|&id| (id, !raising && !self.sessions[&id].checkpoint_stale()))
            .collect();
        let discards = unread.iter().any(|&(_, restorable)| !restorable);
        Ok((!panes.is_empty() || discards).then(|| Refresh {
            references: if panes.is_empty() {
                HashMap::new()
            } else {
                self.state.scrollback.clone()
            },
            panes,
            unread,
        }))
    }

    fn checkpoints_saved(&mut self) {
        for &id in self.state.scrollback.keys() {
            self.sessions.get_mut(&id).unwrap().checkpoint_saved();
        }
    }

    fn apply_scrollback_limits(&mut self, limits: ScrollbackLimits) -> ScrollbackReply {
        // Publication precedes irreversible pruning. Never roll back a policy
        // after applying it to only part of the history.
        self.limits = limits;
        let mut failures = Vec::new();
        for (&id, session) in &mut self.sessions {
            if let Err(error) = session.set_scrollback_limits(limits) {
                failures.push(PaneFailure {
                    pane: id,
                    error: error.to_string(),
                });
            }
            self.changed.insert(id);
        }
        let applied = failures.is_empty();
        ScrollbackReply {
            limits, saved: Some(true), applied: Some(applied), failures,
            error: (!applied).then(|| "Settings were saved, but some terminals could not apply them. Removed history cannot be restored".into()),
        }
    }

    pub(super) fn execution_mutation<T>(&mut self, value: T) -> Mutation<T> {
        Mutation {
            value,
            effects: Effects::Execution(self.saved_execution()),
        }
    }

    pub(super) fn process_exits(&mut self, panes: impl Iterator<Item = u64>) -> Mutation<()> {
        // Shutdown checkpoints retain shells for restart, even when they exit
        // while a write is pending. No topology change means no new revision.
        if self.quitting {
            return Mutation::unchanged(());
        }
        let mut changed = false;
        for pane in panes {
            if self.sessions.contains_key(&pane) {
                if let Some(notifications) = self.notifications.remove(&pane)
                    && let Some((_, frontend)) = self
                        .frontends
                        .iter_mut()
                        .filter(|(_, frontend)| frontend.attached && !frontend.output.closed())
                        .min_by_key(|(id, frontend)| (!frontend.focused, **id))
                {
                    let _ = frontend.queue_notifications(pane, notifications.messages.into());
                }
                self.close(pane);
                changed = true;
            }
        }
        if changed {
            self.execution_mutation(())
        } else {
            Mutation::unchanged(())
        }
    }

    pub(super) fn shutdown(&mut self) -> Mutation<StopReply> {
        let (save, warning) = match self.prepare_checkpoint() {
            Ok(checkpoint) => (Save::Checkpoint(checkpoint), None),
            Err(error) => (
                self.state_save(),
                Some(format!("Could not capture scrollback: {error}")),
            ),
        };
        Mutation {
            value: StopReply { ok: true, warning },
            effects: Effects::Shutdown(save),
        }
    }
}
