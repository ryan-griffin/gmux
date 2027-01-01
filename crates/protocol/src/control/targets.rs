//! Type-preserving target conversion at client and transport boundaries.
use super::*;

impl<P, T> ExecutionRequest<P, T> {
    pub fn map_ids<Q, U>(
        self,
        map_pane: &mut impl FnMut(P) -> anyhow::Result<Q>,
        map_tab: &mut impl FnMut(T) -> anyhow::Result<U>,
    ) -> anyhow::Result<ExecutionRequest<Q, U>> {
        Ok(match self {
            Self::Hello {} => ExecutionRequest::Hello {},
            Self::State {} => ExecutionRequest::State {},
            Self::List {} => ExecutionRequest::List {},
            Self::Status {} => ExecutionRequest::Status {},
            Self::Scrollback {
                max_bytes,
                max_lines,
            } => ExecutionRequest::Scrollback {
                max_bytes,
                max_lines,
            },
            Self::Stop { if_idle } => ExecutionRequest::Stop { if_idle },
            Self::New {
                directory,
                name,
                command,
            } => ExecutionRequest::New {
                directory,
                name,
                command,
            },
            Self::Split {
                pane,
                down,
                command,
            } => ExecutionRequest::Split {
                pane: map_pane(pane)?,
                down,
                command,
            },
            Self::Close { pane, if_idle } => ExecutionRequest::Close {
                pane: map_pane(pane)?,
                if_idle,
            },
            Self::CloseTab { tab, if_idle } => ExecutionRequest::CloseTab {
                tab: map_tab(tab)?,
                if_idle,
            },
            Self::Rename { tab, name } => ExecutionRequest::Rename {
                tab: map_tab(tab)?,
                name,
            },
            Self::ResetName { tab } => ExecutionRequest::ResetName { tab: map_tab(tab)? },
            Self::Read {
                pane,
                ansi,
                start,
                end,
            } => ExecutionRequest::Read {
                ansi,
                start,
                end,
                pane: map_pane(pane)?,
            },
            Self::Links { pane } => ExecutionRequest::Links {
                pane: map_pane(pane)?,
            },
            Self::Send {
                pane,
                text,
                paste,
                enter,
            } => ExecutionRequest::Send {
                pane: map_pane(pane)?,
                text,
                paste,
                enter,
            },
            Self::Key { pane, keys } => ExecutionRequest::Key {
                pane: map_pane(pane)?,
                keys,
            },
            Self::Wait { pane, text } => ExecutionRequest::Wait {
                pane: map_pane(pane)?,
                text,
            },
            Self::Notify {
                pane,
                title,
                message,
            } => ExecutionRequest::Notify {
                pane: map_pane(pane)?,
                title,
                message,
            },
            Self::Busy { panes } => ExecutionRequest::Busy {
                panes: panes
                    .into_iter()
                    .map(&mut *map_pane)
                    .collect::<anyhow::Result<_>>()?,
            },
            Self::Metadata { pane } => ExecutionRequest::Metadata {
                pane: map_pane(pane)?,
            },
            Self::CommandOutput {
                pane,
                point,
                formats,
            } => ExecutionRequest::CommandOutput {
                pane: map_pane(pane)?,
                point,
                formats,
            },
            Self::Copy { pane, formats } => ExecutionRequest::Copy {
                pane: map_pane(pane)?,
                formats,
            },
        })
    }
    /// The one pane this operation acts on, if any.
    pub fn pane(&self) -> Option<&P> {
        match self {
            Self::Split { pane, .. }
            | Self::Close { pane, .. }
            | Self::Read { pane, .. }
            | Self::Links { pane }
            | Self::Send { pane, .. }
            | Self::Key { pane, .. }
            | Self::Wait { pane, .. }
            | Self::Notify { pane, .. }
            | Self::Metadata { pane }
            | Self::CommandOutput { pane, .. }
            | Self::Copy { pane, .. } => Some(pane),
            _ => None,
        }
    }
}

impl ExecutionRequest {
    /// Validate targets through the daemon's policy.
    pub fn resolve(
        self,
        mut resolve_pane: impl FnMut(Option<u64>) -> anyhow::Result<u64>,
    ) -> anyhow::Result<ExecutionRequest<u64>> {
        if let Self::Busy { .. } = self {
            // These panes may have closed already.
            return self.map_ids(&mut |pane| pane.context("busy requires pane IDs"), &mut Ok);
        }
        if let Self::New {
            directory: Some(directory),
            ..
        } = &self
        {
            anyhow::ensure!(
                crate::model::is_machine_directory(directory),
                "Directories must be absolute paths or start with ~/ on the daemon's machine"
            );
        }
        self.map_ids(&mut resolve_pane, &mut Ok)
    }
}
