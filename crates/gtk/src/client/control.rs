//! Organization and navigation requests served by execution clients.
use crate::client::model::{
    DaemonId, PaneRef, Session, TabRef, WorkspaceCatalog, workspace_directories,
};
use anyhow::Context as _;
use gmux_protocol::directory;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, ffi::OsString, path::PathBuf};

/// An operation for a daemon, with targets that also name that daemon.
pub type ExecutionRequest<P = PaneRef, T = TabRef> = gmux_protocol::control::ExecutionRequest<P, T>;

/// What a window can do: organize its workspaces, or pass an operation to a daemon.
#[derive(Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "kebab-case", deny_unknown_fields)]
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
        #[serde(
            default,
            with = "directory::arguments",
            skip_serializing_if = "Vec::is_empty"
        )]
        command: Vec<OsString>,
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
    /// Decoded by [`Request::decode`]. `New` replaces the daemon's own operation.
    #[serde(skip)]
    Execution(ExecutionRequest<P, T>),
}

// Missing means inherit the current filter; explicit null means unassigned.
fn workspace_selection<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<u64>>, D::Error> {
    Option::<u64>::deserialize(deserializer).map(Some)
}

/// Requests about the app and its windows.
#[derive(Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "kebab-case", deny_unknown_fields)]
pub enum WindowRequest {
    Quit {},
    List {},
    /// The window's session, assembled from its connections.
    WindowState {},
    Launch {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        connection: Option<String>,
        #[serde(default, with = "directory::optional")]
        directory: Option<PathBuf>,
        #[serde(default, with = "directory::optional")]
        directory_base: Option<PathBuf>,
        #[serde(default)]
        new_window: bool,
    },
    Focus {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        connection: Option<String>,
        pane: Option<u64>,
        tab: Option<u64>,
        workspace: Option<u64>,
    },
    Windows {},
    NewWindow {},
    Detach {},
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
}

impl WindowRequest {
    fn supports(method: &str) -> bool {
        matches!(
            method,
            "quit"
                | "list"
                | "window-state"
                | "launch"
                | "focus"
                | "windows"
                | "new-window"
                | "detach"
                | "renderer-info"
                | "search-tabs"
                | "filter"
                | "screenshot"
                | "resize"
                | "action"
        )
    }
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
    Command(Command<Option<u64>, u64>),
    Window(WindowRequest),
}
impl Request {
    pub fn decode(mut value: serde_json::Value) -> anyhow::Result<Self> {
        let method = value["method"]
            .as_str()
            .context("Request requires a method")?
            .to_owned();
        // Only an omitted selector means the default connection.
        anyhow::ensure!(
            value.get("connection").is_none_or(|name| name.is_string()),
            "Invalid connection name"
        );
        // The caller routes these. They are not part of the request itself.
        if let Some(fields) = value.as_object_mut() {
            fields.remove("window");
            fields.remove("daemon");
            if !matches!(method.as_str(), "focus" | "launch") {
                fields.remove("connection");
            }
        }
        Ok(if WindowRequest::supports(&method) {
            let request: WindowRequest = serde_json::from_value(value)?;
            if let WindowRequest::Focus {
                connection,
                pane,
                tab,
                workspace,
            } = &request
            {
                focus_target(connection.as_deref(), *pane, *tab, *workspace)?;
            }
            Self::Window(request)
        } else if matches!(method.as_str(), "new" | "move") || workspace_method(&method) {
            Self::Command(serde_json::from_value(value)?)
        } else {
            Self::Command(Command::Execution(ExecutionRequest::decode(value)?))
        })
    }
    /// Whether a window answers this request, rather than only a daemon.
    pub fn uses_ui(&self) -> bool {
        match self {
            Self::Command(Command::Execution(request)) => {
                request.changes_layout()
                    || matches!(
                        request,
                        ExecutionRequest::Metadata { .. }
                            | ExecutionRequest::CommandOutput { .. }
                            | ExecutionRequest::Read { .. }
                            | ExecutionRequest::Links { .. }
                            | ExecutionRequest::Send { .. }
                            | ExecutionRequest::Key { .. }
                            | ExecutionRequest::Notify { .. }
                    )
            }
            Self::Command(_) | Self::Window(_) => true,
        }
    }
    /// Whether the window can apply the request to a connection that the caller names.
    pub fn accepts_connection(&self) -> bool {
        match self {
            Self::Command(Command::Execution(request)) => {
                request.changes_layout()
                    || matches!(
                        request,
                        ExecutionRequest::Read { .. } | ExecutionRequest::Links { .. }
                    )
            }
            Self::Command(_) => true,
            Self::Window(request) => matches!(
                request,
                WindowRequest::Focus { .. } | WindowRequest::Launch { .. }
            ),
        }
    }
    pub fn ui_requirement(&self) -> Option<&'static str> {
        match self {
            Self::Command(
                Command::Execution(_)
                | Command::New {
                    workspace: None | Some(None),
                    ..
                },
            )
            | Self::Window(WindowRequest::List {}) => None,
            Self::Command(_) => Some("Workspace organization requires a running GTK app"),
            Self::Window(_) => Some("Command requires a running GTK app"),
        }
    }
}

/// Commands that `--connection` leaves to the app, because they affect its tabs.
pub fn layout_method(method: &str) -> bool {
    workspace_method(method)
        || matches!(
            method,
            "new" | "split" | "close" | "close-tab" | "rename" | "reset-name" | "move"
        )
}
pub fn workspace_method(method: &str) -> bool {
    matches!(
        method,
        "workspace-add" | "workspace-edit" | "workspace-remove"
    )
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
    pub fn into_execution(self) -> Result<ExecutionRequest<P, T>, Self> {
        Ok(match self {
            Self::New {
                directory,
                name,
                command,
                ..
            } => ExecutionRequest::New {
                directory,
                name,
                command,
            },
            Self::Execution(request) => request,
            organization => return Err(organization),
        })
    }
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
                command,
            } => Command::New {
                directory,
                directory_base,
                name,
                workspace,
                command,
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
            Self::Execution(request) => Command::Execution(request.map_ids(pane, tab)?),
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
                command: Vec::new(),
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
    fn control_requests_reject_invalid_fields() {
        assert!(Request::decode(json!({"method":"focus","tab":1})).is_ok());
        for wire in [
            json!({"method":"focus","tab":"invalid"}),
            json!({"method":"copy","pane":-1}),
            json!({"method":"busy","panes":["invalid"]}),
            json!({"method":"send","text":false}),
            json!({"method":"notify"}),
            json!({"method":"read","pane":"invalid"}),
            json!({"method":"send","text":"hello","paste":1}),
            json!({"method":"renderer-info","pane":-1}),
            json!({"method":"resize","width":800,"height":false}),
            json!({"method":"screenshot"}),
            json!({"method":"search-tabs","query":null}),
            json!({"method":"action","name":7}),
            json!({"method":"rename","tab":1,"name":"Changed","connection":22}),
            json!({"method":"rename","tab":1,"name":"Changed","connection":["server"]}),
            json!({"method":"rename","tab":1,"name":"Changed","connection":null}),
            json!({"method":"focus","tab":1,"connection":null}),
        ] {
            assert!(Request::decode(wire).is_err());
        }
    }

    #[test]
    fn requests_name_unknown_fields_but_leave_routing_fields_to_the_caller() {
        for (wire, field) in [
            (json!({"method":"send","text":"hello"}), "pnae"),
            (json!({"method":"read"}), "pnae"),
            (json!({"method":"new"}), "comand"),
            (json!({"method":"workspace-add","name":"Work"}), "directry"),
            (json!({"method":"move","workspace":null}), "tba"),
            (json!({"method":"focus","tab":1}), "pnae"),
            (json!({"method":"launch"}), "directry"),
            (json!({"method":"list"}), "pane"),
            (json!({"method":"windows"}), "pane"),
            (json!({"method":"window-state"}), "pane"),
            (json!({"method":"split"}), "snapshot"),
            (json!({"method":"stop"}), "if_idel"),
            (json!({"method":"scrollback","max_bytes":0}), "max_byts"),
        ] {
            let mut routed = wire.clone();
            routed["window"] = json!(1);
            routed["connection"] = json!("server");
            routed["daemon"] = json!(DaemonId::from_bytes([1; 16]));
            assert!(Request::decode(routed).is_ok(), "{wire}");
            let mut unknown = wire;
            unknown[field] = json!(1);
            let error = Request::decode(unknown).err().unwrap().to_string();
            assert!(error.contains(field), "{error}");
        }
        // A misspelled field can also be a required one.
        for (wire, field) in [
            (json!({"method":"workspace-add","nme":"Work"}), "nme"),
            (
                json!({"method":"workspace-edit","worksapce":1}),
                "worksapce",
            ),
            (
                json!({"method":"workspace-remove","worksapce":1}),
                "worksapce",
            ),
            (json!({"method":"move","tab":1,"worksapce":1}), "worksapce"),
        ] {
            let error = Request::decode(wire).err().unwrap().to_string();
            assert!(error.contains(field), "{error}");
        }
        let error = Request::decode(json!({"method":"splt"})).err().unwrap();
        assert_eq!(error.to_string(), "Unknown method `splt`");
    }

    #[test]
    fn focus_requests_require_a_single_target() {
        for wire in [
            json!({"method":"focus","pane":2}),
            json!({"method":"focus","pane":2,"tab":null,"workspace":null}),
            json!({"method":"focus","tab":3,"connection":"server"}),
            json!({"method":"focus","workspace":1}),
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
