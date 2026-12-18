//! Organization and navigation requests served by execution clients.
use crate::client::model::{
    DaemonId, PaneRef, Session, TabRef, WorkspaceCatalog, workspace_directories,
};
use gmux_protocol::directory;
pub type PaneRequest = gmux_protocol::control::PaneRequest<PaneRef>;
pub type TabCommand = gmux_protocol::control::TabCommand<PaneRef, TabRef>;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf};

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "kebab-case")]
pub enum Command<P = PaneRef, T = TabRef> {
    New {
        #[serde(default, with = "directory::optional")]
        directory: Option<PathBuf>,
        /// Resolve relative paths against the CLI's directory only for local execution.
        #[serde(
            default,
            with = "directory::optional",
            skip_serializing_if = "Option::is_none"
        )]
        directory_base: Option<PathBuf>,
        name: Option<String>,
        #[serde(
            default,
            deserialize_with = "workspace_selection",
            skip_serializing_if = "Option::is_none"
        )]
        workspace: Option<Option<u64>>,
    },
    WorkspaceAdd {
        name: String,
        #[serde(default, with = "directory::optional")]
        directory: Option<PathBuf>,
        #[serde(default, with = "workspace_directories")]
        directories: BTreeMap<DaemonId, PathBuf>,
        tab: Option<T>,
    },
    WorkspaceEdit {
        workspace: u64,
        name: Option<String>,
        #[serde(default, with = "directory::optional")]
        directory: Option<PathBuf>,
        #[serde(default, with = "workspace_directories::optional")]
        directories: Option<BTreeMap<DaemonId, PathBuf>>,
        #[serde(
            default,
            with = "workspace_directories",
            skip_serializing_if = "BTreeMap::is_empty"
        )]
        directory_updates: BTreeMap<DaemonId, PathBuf>,
    },
    WorkspaceRemove {
        workspace: u64,
    },
    Move {
        tab: Option<T>,
        #[serde(deserialize_with = "Option::deserialize")]
        workspace: Option<u64>,
    },
    #[serde(untagged)]
    Tab(gmux_protocol::control::TabCommand<P, T>),
}

// Missing means inherit the current filter; explicit null means unassigned.
fn workspace_selection<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<u64>>, D::Error> {
    Option::<u64>::deserialize(deserializer).map(Some)
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "method")]
pub enum InternalRequest<P = PaneRef, T = TabRef> {
    #[serde(rename = "_hello")]
    Hello,
    #[serde(rename = "_execution")]
    Execution {
        request: gmux_protocol::control::ExecutionRequest<P, T>,
    },
    #[serde(rename = "_busy")]
    Busy { panes: Vec<P> },
    #[serde(rename = "_command")]
    Command { command: Command<P, T> },
    #[serde(rename = "_desktop-save")]
    DesktopSave {
        desktop: crate::client::model::DesktopState,
        revision: u64,
    },
    #[serde(rename = "_desktop-tab")]
    DesktopTab {
        tab: crate::client::model::DesktopTab,
    },
    #[serde(rename = "_state")]
    State,
    #[serde(rename = "_metadata")]
    Metadata { pane: Option<P> },
    #[serde(rename = "_copy")]
    Copy { pane: Option<P> },
    #[serde(rename = "_read")]
    Read { pane: Option<P> },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "kebab-case")]
pub enum PublicRequest {
    Status,
    Quit,
    List,
    Launch {
        connection: Option<String>,
        #[serde(default, with = "directory::optional")]
        directory: Option<PathBuf>,
        #[serde(default, with = "directory::optional")]
        directory_base: Option<PathBuf>,
        #[serde(default)]
        new_window: bool,
    },
    Focus {
        connection: Option<String>,
        pane: Option<u64>,
        tab: Option<u64>,
        workspace: Option<u64>,
    },
    Windows,
    NewWindow,
    Detach,
    RendererInfo {
        pane: Option<u64>,
    },
    SearchTabs {
        query: String,
    },
    Filter {
        workspace: Option<u64>,
        value: Option<String>,
    },
    Screenshot {
        path: PathBuf,
    },
    Resize {
        width: i32,
        height: i32,
    },
    Action {
        name: String,
    },
    #[serde(untagged)]
    Pane(gmux_protocol::control::PaneRequest),
}

#[derive(Debug, PartialEq, Eq)]
pub enum FocusTarget<'a> {
    Pane {
        connection: Option<&'a str>,
        id: u64,
    },
    Tab {
        connection: Option<&'a str>,
        id: u64,
    },
    Workspace(u64),
}

/// Validate that a focus request specifies exactly one target and honors workspace routing.
pub fn focus_target(
    connection: Option<&str>,
    pane: Option<u64>,
    tab: Option<u64>,
    workspace: Option<u64>,
) -> anyhow::Result<FocusTarget<'_>> {
    match (pane, tab, workspace) {
        (Some(id), None, None) => Ok(FocusTarget::Pane { connection, id }),
        (None, Some(id), None) => Ok(FocusTarget::Tab { connection, id }),
        (None, None, Some(id)) => {
            anyhow::ensure!(
                connection.is_none(),
                "Workspace focus controls the GTK app; omit connection"
            );
            Ok(FocusTarget::Workspace(id))
        }
        (None, None, None) => anyhow::bail!("focus requires a tab, workspace, or pane"),
        _ => anyhow::bail!("focus accepts one target at a time"),
    }
}

pub enum Request {
    Layout(Command<u64, u64>),
    Internal(InternalRequest<u64, u64>),
    Public(PublicRequest),
}
impl Request {
    pub fn decode(mut value: serde_json::Value) -> anyhow::Result<Self> {
        let method = value["method"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("Request requires a method"))?;
        Ok(if Command::<u64, u64>::supports(method) {
            if let Some(fields) = value.as_object_mut() {
                fields.remove("window");
                fields.remove("connection");
            }
            Self::Layout(serde_json::from_value(value)?)
        } else if method.starts_with('_') {
            Self::Internal(serde_json::from_value(value)?)
        } else {
            let request: PublicRequest = serde_json::from_value(value)?;
            if let PublicRequest::Focus {
                connection,
                pane,
                tab,
                workspace,
            } = &request
            {
                focus_target(connection.as_deref(), *pane, *tab, *workspace)?;
            }
            Self::Public(request)
        })
    }
    pub fn uses_ui(&self) -> bool {
        matches!(
            self,
            Self::Layout(_)
                | Self::Internal(
                    InternalRequest::State
                        | InternalRequest::DesktopSave { .. }
                        | InternalRequest::DesktopTab { .. }
                )
        ) || matches!(self, Self::Public(request) if !matches!(request, PublicRequest::Status))
    }
    pub fn ui_requirement(&self) -> Option<&'static str> {
        match self {
            Self::Layout(
                Command::WorkspaceAdd { .. }
                | Command::WorkspaceEdit { .. }
                | Command::WorkspaceRemove { .. }
                | Command::Move { .. }
                | Command::New {
                    workspace: Some(Some(_)),
                    ..
                },
            ) => Some("Workspace organization requires a running GTK app"),
            Self::Layout(_)
            | Self::Public(PublicRequest::List | PublicRequest::Status | PublicRequest::Pane(_)) => {
                None
            }
            Self::Public(_)
            | Self::Internal(
                InternalRequest::DesktopSave { .. } | InternalRequest::DesktopTab { .. },
            ) => Some("Command requires a running GTK app"),
            Self::Internal(_) => None,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CommandOutput {
    New {
        tab: TabRef,
        pane: PaneRef,
        workspace: Option<u64>,
    },
    Split {
        pane: PaneRef,
    },
    Workspace {
        workspace: u64,
    },
    Done {
        ok: bool,
    },
}
#[derive(Debug, Serialize, Deserialize)]
pub struct CommandResult {
    #[serde(flatten)]
    pub output: CommandOutput,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}
impl From<CommandOutput> for CommandResult {
    fn from(output: CommandOutput) -> Self {
        Self {
            output,
            warning: None,
        }
    }
}

impl CommandResult {
    pub fn into_external_value(self, mut daemon: Option<DaemonId>) -> serde_json::Value {
        let output = match self.output {
            CommandOutput::New {
                tab,
                pane,
                workspace,
            } => {
                daemon = Some(pane.daemon);
                serde_json::json!({"tab":tab.id, "pane":pane.id, "workspace":workspace})
            }
            CommandOutput::Split { pane } => {
                daemon = Some(pane.daemon);
                serde_json::json!({"pane":pane.id})
            }
            CommandOutput::Workspace { workspace } => serde_json::json!({"workspace":workspace}),
            CommandOutput::Done { ok } => serde_json::json!({"ok":ok}),
        };
        let mut value = output;
        if let Some(warning) = self.warning {
            value["warning"] = serde_json::json!(warning);
        }
        value["daemon"] = serde_json::json!(daemon);
        value
    }
}

/// Worker results keep execution separate from GTK organization until the window combines them.
pub enum BackendReply {
    Execution(gmux_protocol::control::ExecutionReply),
    Organization { result: CommandResult },
    Value(serde_json::Value),
}
impl BackendReply {
    pub fn into_value(self) -> anyhow::Result<serde_json::Value> {
        Ok(match self {
            Self::Execution(reply) => serde_json::to_value(reply)?,
            Self::Organization { result } => serde_json::json!({"result":result}),
            Self::Value(value) => value,
        })
    }
}

#[derive(Serialize, Deserialize)]
pub struct CommandReply {
    pub daemon: Option<crate::model::DaemonId>,
    pub revision: u64,
    pub result: CommandResult,
    pub session: Session,
    pub catalog: WorkspaceCatalog,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop: Option<crate::client::model::DesktopState>,
}

impl<P, T> Command<P, T> {
    pub fn resolve_directory(&mut self, local: bool) -> anyhow::Result<()> {
        if let Self::New {
            directory,
            directory_base,
            ..
        } = self
        {
            if local && let Some(path) = directory {
                let expanded = gmux_platform::unix::paths::expand_home(path);
                *path = if let Some(base) = directory_base.as_ref() {
                    std::path::absolute(base.join(expanded))?
                } else {
                    std::path::absolute(expanded)?
                };
            }
            *directory_base = None;
        }
        Ok(())
    }
    /// Convert after the client resolves workspace membership and its destination directory.
    pub fn into_execution(self) -> Result<gmux_protocol::control::Command<P, T>, Self> {
        use gmux_protocol::control::Command as Execution;
        Ok(match self {
            Self::New {
                directory, name, ..
            } => Execution::New { directory, name },
            Self::Tab(command) => Execution::Tab(command),
            organization => return Err(organization),
        })
    }
    pub fn supports(method: &str) -> bool {
        gmux_protocol::control::Command::supports(method)
            || Self::workspace_method(method)
            || method == "move"
    }
    pub fn workspace_method(method: &str) -> bool {
        matches!(
            method,
            "workspace-add" | "workspace-edit" | "workspace-remove"
        )
    }
}

impl<P, T> Command<P, T> {
    pub fn map_ids<Q, U>(
        self,
        pane: &mut impl FnMut(P) -> anyhow::Result<Q>,
        tab: &mut impl FnMut(T) -> anyhow::Result<U>,
    ) -> anyhow::Result<Command<Q, U>> {
        Ok(match self {
            Self::New {
                directory,
                directory_base,
                name,
                workspace,
            } => Command::New {
                directory,
                directory_base,
                name,
                workspace,
            },
            Self::WorkspaceAdd {
                name,
                directory,
                directories,
                tab: target,
            } => Command::WorkspaceAdd {
                name,
                directory,
                directories,
                tab: target.map(&mut *tab).transpose()?,
            },
            Self::WorkspaceEdit {
                workspace,
                name,
                directory,
                directories,
                directory_updates,
            } => Command::WorkspaceEdit {
                workspace,
                name,
                directory,
                directories,
                directory_updates,
            },
            Self::WorkspaceRemove { workspace } => Command::WorkspaceRemove { workspace },
            Self::Move {
                tab: target,
                workspace,
            } => Command::Move {
                tab: target.map(&mut *tab).transpose()?,
                workspace,
            },
            Self::Tab(command) => Command::Tab(command.map_ids(pane, tab)?),
        })
    }
}

impl<P, T> InternalRequest<P, T> {
    pub fn map_ids<Q, U>(
        self,
        pane: &mut impl FnMut(P) -> anyhow::Result<Q>,
        tab: &mut impl FnMut(T) -> anyhow::Result<U>,
    ) -> anyhow::Result<InternalRequest<Q, U>> {
        Ok(match self {
            Self::Hello => InternalRequest::Hello,
            Self::State => InternalRequest::State,
            Self::DesktopSave { desktop, revision } => {
                InternalRequest::DesktopSave { desktop, revision }
            }
            Self::DesktopTab { tab } => InternalRequest::DesktopTab { tab },
            Self::Command { command } => InternalRequest::Command {
                command: command.map_ids(pane, tab)?,
            },
            Self::Execution { request } => InternalRequest::Execution {
                request: request.map_ids(pane, tab)?,
            },
            Self::Busy { panes } => InternalRequest::Busy {
                panes: panes.into_iter().map(pane).collect::<anyhow::Result<_>>()?,
            },
            Self::Metadata { pane: id } => InternalRequest::Metadata {
                pane: id.map(pane).transpose()?,
            },
            Self::Copy { pane: id } => InternalRequest::Copy {
                pane: id.map(pane).transpose()?,
            },
            Self::Read { pane: id } => InternalRequest::Read {
                pane: id.map(pane).transpose()?,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn workspace_selection_distinguishes_inheritance_from_explicit_assignment() {
        for (request, expected) in [
            (json!({"method":"new"}), None),
            (json!({"method":"new","workspace":null}), Some(None)),
            (json!({"method":"new","workspace":7}), Some(Some(7))),
        ] {
            let command: Command = serde_json::from_value(request.clone()).unwrap();
            let Command::New { workspace, .. } = command else {
                panic!("Expected new")
            };
            assert_eq!(workspace, expected);
            let encoded = serde_json::to_value(Command::<u64, u64>::New {
                directory_base: None,
                directory: None,
                name: None,
                workspace,
            })
            .unwrap();
            assert_eq!(encoded.get("workspace"), request.get("workspace"));
        }
        assert!(serde_json::from_value::<Command>(json!({"method":"move"})).is_err());
        assert!(
            serde_json::from_value::<Command>(json!({"method":"new","workspace":"invalid"}))
                .is_err()
        );
    }
    #[test]
    fn client_sessions_round_trip_qualified_directories() {
        use crate::client::model::{Layout, TabState};
        use std::{collections::HashMap, ffi::OsStr, os::unix::ffi::OsStrExt};
        let directory = OsStr::from_bytes(b"/tmp/\xff");
        let daemon = DaemonId::from_bytes([1; 16]);
        let tab = TabRef { daemon, id: 1 };
        let pane = PaneRef { daemon, id: 2 };
        let session = Session {
            tabs: vec![TabState {
                id: tab,
                created_at: 1,
                name: "Terminal".into(),
                custom_name: false,
                workspace: None,
                layout: Layout::Pane(pane),
                directories: HashMap::from([(pane, directory.into())]),
                active: pane,
            }],
            active: Some(tab),
            ..Session::default()
        };
        let wire = serde_json::to_value(&session).unwrap();
        let decoded: Session = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(decoded.tabs[0].directories[&pane], directory);
        assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
        let mut invalid = wire;
        invalid["tabs"][0]["directories"] = json!([[pane, "/tmp"], [pane, "/other"]]);
        assert!(serde_json::from_value::<Session>(invalid).is_err());
    }

    #[test]
    fn desktop_save_requires_an_explicit_revision() {
        let mut request = json!({"method":"_desktop-save", "desktop":crate::client::model::DesktopState::default()});
        for revision in [serde_json::Value::Null, json!("zero"), json!(-1)] {
            request["revision"] = revision;
            assert!(serde_json::from_value::<InternalRequest>(request.clone()).is_err());
        }
        request.as_object_mut().unwrap().remove("revision");
        assert!(serde_json::from_value::<InternalRequest>(request.clone()).is_err());
        request["revision"] = json!(0);
        assert!(serde_json::from_value::<InternalRequest>(request).is_ok());
    }

    #[test]
    fn control_requests_reject_invalid_fields() {
        assert!(Request::decode(json!({"method":"focus","tab":1})).is_ok());
        for wire in [
            json!({"method":"focus","tab":"invalid"}),
            json!({"method":"_read","pane":-1}),
            json!({"method":"_busy","panes":["invalid"]}),
            json!({"method":"_command","command":{"method":"move"}}),
            json!({"method":"send","text":false}),
            json!({"method":"notify"}),
            json!({"method":"read","pane":"invalid"}),
            json!({"method":"send","text":"hello","paste":1}),
            json!({"method":"renderer-info","pane":-1}),
            json!({"method":"resize","width":800,"height":false}),
            json!({"method":"screenshot"}),
            json!({"method":"search-tabs","query":null}),
            json!({"method":"action","name":7}),
        ] {
            assert!(Request::decode(wire).is_err());
        }
    }

    #[test]
    fn focus_requests_require_a_single_target() {
        for wire in [
            json!({"method":"focus","pane":2}),
            json!({"method":"focus","connection":null,"pane":2,"tab":null,"workspace":null}),
            json!({"method":"focus","tab":3,"connection":"server"}),
            json!({"method":"focus","workspace":1}),
            json!({"method":"focus","workspace":1,"connection":null}),
        ] {
            assert!(Request::decode(wire.clone()).is_ok(), "{wire}");
        }
        for wire in [
            json!({"method":"focus"}),
            json!({"method":"focus","pane":null,"tab":null,"workspace":null}),
            json!({"method":"focus","pane":2,"tab":3}),
            json!({"method":"focus","pane":2,"workspace":1}),
            json!({"method":"focus","tab":3,"workspace":1}),
            json!({"method":"focus","pane":2,"tab":3,"workspace":1}),
            json!({"method":"focus","workspace":1,"connection":"local"}),
            json!({"method":"focus","workspace":1,"connection":"server"}),
        ] {
            assert!(Request::decode(wire.clone()).is_err(), "{wire}");
        }
    }
}
