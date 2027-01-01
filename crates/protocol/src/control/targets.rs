//! Type-preserving target conversion at client and transport boundaries.
use super::*;

impl<P, T> ExecutionRequest<P, T> {
    pub fn map_ids<Q, U>(
        self,
        map_pane: &mut impl FnMut(P) -> anyhow::Result<Q>,
        map_tab: &mut impl FnMut(T) -> anyhow::Result<U>,
    ) -> anyhow::Result<ExecutionRequest<Q, U>> {
        Ok(match self {
            Self::State => ExecutionRequest::State,
            Self::List => ExecutionRequest::List,
            Self::Status => ExecutionRequest::Status,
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
}

impl<P, T> Command<P, T> {
    pub fn map_ids<Q, U>(
        self,
        map_pane: &mut impl FnMut(P) -> anyhow::Result<Q>,
        map_tab: &mut impl FnMut(T) -> anyhow::Result<U>,
    ) -> anyhow::Result<Command<Q, U>> {
        Ok(match self {
            Self::New {
                directory,
                name,
                command,
            } => Command::New {
                directory,
                name,
                command,
            },
            Self::Tab(value) => Command::Tab(value.map_ids(map_pane, map_tab)?),
        })
    }
}

impl<P, T> TabCommand<P, T> {
    pub fn map_ids<Q, U>(
        self,
        map_pane: &mut impl FnMut(P) -> anyhow::Result<Q>,
        map_tab: &mut impl FnMut(T) -> anyhow::Result<U>,
    ) -> anyhow::Result<TabCommand<Q, U>> {
        Ok(match self {
            Self::Split {
                pane,
                down,
                command,
            } => TabCommand::Split {
                pane: pane.map(&mut *map_pane).transpose()?,
                down,
                command,
            },
            Self::Close { pane, if_idle } => TabCommand::Close {
                pane: pane.map(&mut *map_pane).transpose()?,
                if_idle,
            },
            Self::CloseTab { tab, if_idle } => TabCommand::CloseTab {
                tab: map_tab(tab)?,
                if_idle,
            },
            Self::Rename { tab, name } => TabCommand::Rename {
                tab: map_tab(tab)?,
                name,
            },
            Self::ResetName { tab } => TabCommand::ResetName { tab: map_tab(tab)? },
        })
    }
}

impl<P, T> InternalRequest<P, T> {
    pub fn map_ids<Q, U>(
        self,
        map_pane: &mut impl FnMut(P) -> anyhow::Result<Q>,
        map_tab: &mut impl FnMut(T) -> anyhow::Result<U>,
    ) -> anyhow::Result<InternalRequest<Q, U>> {
        Ok(match self {
            Self::Hello => InternalRequest::Hello,
            Self::Execution { request } => InternalRequest::Execution {
                request: request.map_ids(map_pane, map_tab)?,
            },
            Self::Busy { panes } => InternalRequest::Busy {
                panes: panes
                    .into_iter()
                    .map(&mut *map_pane)
                    .collect::<anyhow::Result<_>>()?,
            },
            Self::Command { command } => InternalRequest::Command {
                command: command.map_ids(map_pane, map_tab)?,
            },
            Self::State => InternalRequest::State,
            Self::Metadata { pane } => InternalRequest::Metadata {
                pane: pane.map(&mut *map_pane).transpose()?,
            },
            Self::Copy { pane, formats } => InternalRequest::Copy {
                pane: pane.map(&mut *map_pane).transpose()?,
                formats,
            },
            Self::Read { pane } => InternalRequest::Read {
                pane: pane.map(&mut *map_pane).transpose()?,
            },
        })
    }
}

impl<P> PublicRequest<P> {
    pub fn map_ids<Q>(
        self,
        map_pane: &mut impl FnMut(P) -> anyhow::Result<Q>,
    ) -> anyhow::Result<PublicRequest<Q>> {
        Ok(match self {
            Self::Status => PublicRequest::Status,
            Self::Stop => PublicRequest::Stop,
            Self::List => PublicRequest::List,
            Self::Pane(value) => PublicRequest::Pane(value.map_ids(map_pane)?),
        })
    }
}

// Both conversions preserve the request payload. Only the pane selector changes.
macro_rules! pane_targets {
    ($($variant:ident { $($field:ident),* }),* $(,)?) => {
        impl<P> PaneRequest<P> {
            pub fn map_ids<Q>(
                self,
                map_pane: &mut impl FnMut(P) -> anyhow::Result<Q>,
            ) -> anyhow::Result<PaneRequest<Q>> {
                Ok(match self {
                    $(Self::$variant { pane, $($field),* } => PaneRequest::$variant {
                        pane: pane.map(map_pane).transpose()?,
                        $($field),*
                    }),*
                })
            }
        }

        impl PaneRequest {
            pub fn into_execution(
                self,
                mut resolve_pane: impl FnMut(Option<u64>) -> anyhow::Result<u64>,
            ) -> anyhow::Result<ExecutionRequest> {
                Ok(match self {
                    $(Self::$variant { pane, $($field),* } => ExecutionRequest::$variant {
                        pane: resolve_pane(pane)?,
                        $($field),*
                    }),*
                })
            }
        }
    };
}

pane_targets! {
    Metadata {},
    CommandOutput { point, formats },
    Read { ansi, start, end },
    Links {},
    Send { text, paste, enter },
    Key { keys },
    Notify { title, message },
}

impl<P, T> Request<P, T> {
    pub fn map_ids<Q, U>(
        self,
        map_pane: &mut impl FnMut(P) -> anyhow::Result<Q>,
        map_tab: &mut impl FnMut(T) -> anyhow::Result<U>,
    ) -> anyhow::Result<Request<Q, U>> {
        Ok(match self {
            Self::Layout(value) => Request::Layout(value.map_ids(map_pane, map_tab)?),
            Self::Execution(value) => Request::Execution(value.map_ids(map_pane, map_tab)?),
            Self::Internal(value) => Request::Internal(value.map_ids(map_pane, map_tab)?),
            Self::Public(value) => Request::Public(value.map_ids(map_pane)?),
        })
    }
}
