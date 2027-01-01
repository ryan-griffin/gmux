//! Execution requests and replies independent of client organization and toolkit.
use crate::{
    model::{DaemonId, ExecutionSnapshot, PaneRef, PaneTree, TabRef},
    transport::Metadata,
};
use anyhow::Context as _;

mod replies;
mod targets;
pub use replies::*;
use serde::{Deserialize, Serialize};
use std::{ffi::OsString, path::PathBuf};

/// Another process owns the daemon socket or state directory.
#[derive(Debug)]
pub struct DaemonAlreadyRunning;

impl DaemonAlreadyRunning {
    /// Process exit status for a competing launcher, distinct from startup failure.
    pub const EXIT_CODE: u8 = 3;
}

impl std::fmt::Display for DaemonAlreadyRunning {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(
            "The local daemon is already running or starting. With the same GMUX_SOCKET, use gmux remote-access to change its settings or gmux stop before restarting it.",
        )
    }
}
impl std::error::Error for DaemonAlreadyRunning {}

/// Public commands whose CLI pane selector can be inherited from GMUX_PANE.
pub fn pane_method(method: &str) -> bool {
    matches!(
        method,
        "split"
            | "close"
            | "send"
            | "key"
            | "read"
            | "links"
            | "notify"
            | "metadata"
            | "command-output"
            | "wait"
    )
}

/// The option that names a request's target explicitly.
pub fn target_option(method: &str) -> &'static str {
    if pane_method(method) {
        "--pane"
    } else {
        "--tab"
    }
}

/// Take the identity a local request expects its daemon to have. Pane and tab IDs
/// repeat across daemons, so the receiver passes this to `ensure_expected_daemon`.
pub fn take_expected_daemon(request: &mut serde_json::Value) -> anyhow::Result<Option<DaemonId>> {
    request
        .as_object_mut()
        .and_then(|fields| fields.remove("daemon"))
        .map(|daemon| serde_json::from_value(daemon).context("Invalid daemon identity"))
        .transpose()
}

pub fn ensure_expected_daemon(expected: DaemonId, daemon: DaemonId) -> anyhow::Result<()> {
    anyhow::ensure!(
        expected == daemon,
        "The target belongs to another daemon; select one on this daemon with an explicit --pane or --tab"
    );
    Ok(())
}

/// Reject destination fields that this request cannot honor. Ignoring one would
/// run the command on whichever daemon received it. Internal requests nest another
/// request.
pub fn reject_destination(request: &serde_json::Value) -> anyhow::Result<()> {
    let method = request["method"].as_str().unwrap_or("This request");
    anyhow::ensure!(
        request.get("connection").is_none(),
        "{method} does not accept a connection field; select the destination with --connection"
    );
    anyhow::ensure!(
        request.get("window").is_none(),
        "{method} does not accept a window field; only a running GTK app can address a window"
    );
    for nested in ["request", "command"] {
        if let Some(nested) = request.get(nested) {
            reject_destination(nested)?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OutputFormat {
    #[default]
    Text,
    TextHtml,
    Ansi,
}

/// Numeric selectors are the wire format. Clients can carry qualified pane/tab
/// references until choosing their execution endpoint.
///
/// In request types, write variants without fields as `Name {}`. Serde ignores extra
/// fields on `Name`, even with `deny_unknown_fields`.
#[derive(Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "kebab-case", deny_unknown_fields)]
pub enum ExecutionRequest<P = u64, T = u64> {
    State {},
    List {},
    Status {},
    Scrollback {
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::retention::update_field"
        )]
        max_bytes: Option<crate::retention::Limit>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::retention::update_field"
        )]
        max_lines: Option<crate::retention::Limit>,
    },
    Stop {
        /// Keep running, and reply with `ok` false, if any pane is busy.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        if_idle: bool,
    },
    New {
        #[serde(default, with = "crate::directory::optional")]
        directory: Option<PathBuf>,
        name: Option<String>,
        /// A program to run instead of the login shell, and its arguments.
        #[serde(
            default,
            with = "crate::directory::arguments",
            skip_serializing_if = "Vec::is_empty"
        )]
        command: Vec<OsString>,
    },
    Split {
        pane: P,
        #[serde(default)]
        down: bool,
        /// A program to run instead of the login shell, and its arguments.
        #[serde(
            default,
            with = "crate::directory::arguments",
            skip_serializing_if = "Vec::is_empty"
        )]
        command: Vec<OsString>,
    },
    Close {
        pane: P,
        /// Keep the pane, and reply with `ok` false, if it is busy.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        if_idle: bool,
    },
    CloseTab {
        tab: T,
        /// Keep the tab, and reply with `ok` false, if any of its panes is busy.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        if_idle: bool,
    },
    Rename {
        tab: T,
        name: String,
    },
    ResetName {
        tab: T,
    },
    Read {
        pane: P,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        ansi: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        start: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        end: Option<u32>,
    },
    Links {
        pane: P,
    },
    Send {
        pane: P,
        text: String,
        #[serde(default)]
        paste: bool,
        #[serde(default)]
        enter: bool,
    },
    Key {
        pane: P,
        keys: Vec<String>,
    },
    /// Wait for a command to finish, after sending `text` as a command line if given.
    /// The reply has no deadline. Closing the connection cancels the wait.
    Wait {
        pane: P,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    Notify {
        pane: P,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        title: String,
        message: String,
    },
    Busy {
        panes: Vec<P>,
    },
    Metadata {
        pane: P,
    },
    CommandOutput {
        pane: P,
        point: Option<(u16, u32)>,
        #[serde(default)]
        formats: OutputFormat,
    },
    Copy {
        pane: P,
        #[serde(default)]
        formats: crate::clipboard::Formats,
    },
}
impl ExecutionRequest {
    pub fn mutates_state(&self) -> bool {
        self.changes_layout()
            || matches!(
                self,
                Self::Stop { .. }
                    | Self::Scrollback {
                        max_bytes: Some(_),
                        ..
                    }
                    | Self::Scrollback {
                        max_lines: Some(_),
                        ..
                    }
            )
    }
    pub fn changes_layout(&self) -> bool {
        matches!(
            self,
            Self::New { .. }
                | Self::Split { .. }
                | Self::Close { .. }
                | Self::CloseTab { .. }
                | Self::Rename { .. }
                | Self::ResetName { .. }
        )
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Command<P = u64, T = u64> {
    New {
        #[serde(default, with = "crate::directory::optional")]
        directory: Option<PathBuf>,
        name: Option<String>,
        /// A program to run instead of the login shell, and its arguments.
        #[serde(
            default,
            with = "crate::directory::arguments",
            skip_serializing_if = "Vec::is_empty"
        )]
        command: Vec<OsString>,
    },
    #[serde(untagged)]
    Tab(TabCommand<P, T>),
}

/// Commands that act on an existing tab or one of its panes.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "kebab-case", deny_unknown_fields)]
pub enum TabCommand<P = u64, T = u64> {
    Split {
        pane: Option<P>,
        #[serde(default)]
        down: bool,
        #[serde(
            default,
            with = "crate::directory::arguments",
            skip_serializing_if = "Vec::is_empty"
        )]
        command: Vec<OsString>,
    },
    Close {
        pane: Option<P>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        if_idle: bool,
    },
    CloseTab {
        tab: T,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        if_idle: bool,
    },
    Rename {
        tab: T,
        name: String,
    },
    ResetName {
        tab: T,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "method", deny_unknown_fields)]
pub enum InternalRequest<P = u64, T = u64> {
    #[serde(rename = "_hello")]
    Hello {},
    #[serde(rename = "_execution")]
    Execution { request: ExecutionRequest<P, T> },
    #[serde(rename = "_busy")]
    Busy { panes: Vec<P> },
    #[serde(rename = "_command")]
    Command { command: Command<P, T> },
    #[serde(rename = "_state")]
    State {},
    #[serde(rename = "_metadata")]
    Metadata { pane: Option<P> },
    #[serde(rename = "_copy")]
    Copy {
        pane: Option<P>,
        #[serde(default)]
        formats: crate::clipboard::Formats,
    },
    #[serde(rename = "_read")]
    Read { pane: Option<P> },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "kebab-case", deny_unknown_fields)]
pub enum PublicRequest {
    Status {},
    Stop {},
    List {},
}

/// Input and inspection requests with the same options in every client.
#[derive(Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "kebab-case", deny_unknown_fields)]
pub enum PaneRequest<P = u64> {
    Metadata {
        pane: Option<P>,
    },
    CommandOutput {
        pane: Option<P>,
        point: Option<(u16, u32)>,
        #[serde(default)]
        formats: OutputFormat,
    },
    Read {
        pane: Option<P>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        ansi: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        start: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        end: Option<u32>,
    },
    Links {
        pane: Option<P>,
    },
    Send {
        pane: Option<P>,
        text: String,
        #[serde(default)]
        paste: bool,
        #[serde(default)]
        enter: bool,
    },
    /// Press keys in order. The daemon parses their names.
    Key {
        pane: Option<P>,
        keys: Vec<String>,
    },
    Notify {
        pane: Option<P>,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        title: String,
        message: String,
    },
}

#[derive(Serialize)]
#[serde(untagged)]
pub enum Request<P = u64, T = u64> {
    Layout(Command<P, T>),
    Execution(ExecutionRequest<P, T>),
    Internal(InternalRequest<P, T>),
    Public(PublicRequest),
    Pane(PaneRequest<P>),
}
impl<P, T> Request<P, T> {
    /// Whether a daemon reports a live tab or pane before replying.
    pub fn is_creation(&self) -> bool {
        matches!(
            self,
            Self::Layout(Command::New { .. } | Command::Tab(TabCommand::Split { .. }))
                | Self::Internal(InternalRequest::Command {
                    command: Command::New { .. } | Command::Tab(TabCommand::Split { .. })
                })
                | Self::Execution(ExecutionRequest::New { .. } | ExecutionRequest::Split { .. })
                | Self::Internal(InternalRequest::Execution {
                    request: ExecutionRequest::New { .. } | ExecutionRequest::Split { .. }
                })
        )
    }
}
impl Request {
    /// Normalize control requests, resolving and validating pane targets through
    /// the destination's policy. The boolean selects a public command result
    /// rather than a full execution snapshot.
    pub fn into_execution(
        self,
        mut resolve_pane: impl FnMut(Option<u64>) -> anyhow::Result<u64>,
    ) -> anyhow::Result<(ExecutionRequest, bool)> {
        let mut command = |command: Command| -> anyhow::Result<ExecutionRequest> {
            Ok(match command {
                Command::New {
                    directory,
                    name,
                    command,
                } => ExecutionRequest::New {
                    directory,
                    name,
                    command,
                },
                Command::Tab(command) => command.into_execution(&mut resolve_pane)?,
            })
        };
        Ok(match self {
            Self::Layout(value) => (command(value)?, true),
            Self::Internal(InternalRequest::Command { command: value }) => (command(value)?, false),
            Self::Execution(mut request)
            | Self::Internal(InternalRequest::Execution { mut request }) => {
                if let ExecutionRequest::New {
                    directory: Some(directory),
                    ..
                } = &request
                {
                    anyhow::ensure!(
                        crate::model::is_machine_directory(directory),
                        "Remote directories must be absolute paths or start with ~/ on the remote machine"
                    );
                }
                match &mut request {
                    ExecutionRequest::Split { pane: id, .. }
                    | ExecutionRequest::Close { pane: id, .. }
                    | ExecutionRequest::Read { pane: id, .. }
                    | ExecutionRequest::Links { pane: id }
                    | ExecutionRequest::Send { pane: id, .. }
                    | ExecutionRequest::Key { pane: id, .. }
                    | ExecutionRequest::Wait { pane: id, .. }
                    | ExecutionRequest::Notify { pane: id, .. }
                    | ExecutionRequest::Metadata { pane: id }
                    | ExecutionRequest::CommandOutput { pane: id, .. }
                    | ExecutionRequest::Copy { pane: id, .. } => *id = resolve_pane(Some(*id))?,
                    _ => (),
                }
                (request, false)
            }
            Self::Internal(InternalRequest::State {}) => (ExecutionRequest::State {}, false),
            Self::Internal(InternalRequest::Busy { panes }) => {
                (ExecutionRequest::Busy { panes }, false)
            }
            Self::Internal(InternalRequest::Metadata { pane }) => {
                let pane = resolve_pane(pane)?;
                (ExecutionRequest::Metadata { pane }, false)
            }
            Self::Internal(InternalRequest::Copy { pane, formats }) => {
                let pane = resolve_pane(pane)?;
                (ExecutionRequest::Copy { pane, formats }, false)
            }
            Self::Internal(InternalRequest::Read { pane }) => {
                let request = PaneRequest::Read {
                    pane,
                    ansi: false,
                    start: None,
                    end: None,
                };
                (request.into_execution(resolve_pane)?, false)
            }
            Self::Internal(InternalRequest::Hello {}) => {
                anyhow::bail!("Hello is part of connection setup")
            }
            Self::Public(PublicRequest::Status {}) => (ExecutionRequest::Status {}, false),
            Self::Public(PublicRequest::Stop {}) => {
                (ExecutionRequest::Stop { if_idle: false }, false)
            }
            Self::Public(PublicRequest::List {}) => (ExecutionRequest::List {}, false),
            Self::Pane(request) => (request.into_execution(resolve_pane)?, false),
        })
    }
    pub fn decode(value: serde_json::Value) -> anyhow::Result<Self> {
        let method = value["method"]
            .as_str()
            .context("Request requires a method")?;
        reject_destination(&value)?;
        // Receivers that check this field take it first. Never ignore it.
        anyhow::ensure!(
            value.get("daemon").is_none(),
            "Only local requests accept a daemon field"
        );
        // Choose the type by method. Serde's error then names a field it does not accept,
        // which errors of types with untagged variants do not.
        Ok(if TabCommand::supports(method) {
            Self::Layout(Command::Tab(serde_json::from_value(value)?))
        } else if method == "new" {
            let ExecutionRequest::<u64, u64>::New {
                directory,
                name,
                command,
            } = serde_json::from_value(value)?
            else {
                unreachable!("The method selects the variant")
            };
            Self::Layout(Command::New {
                directory,
                name,
                command,
            })
        } else if PaneRequest::supports(method) {
            Self::Pane(serde_json::from_value(value)?)
        } else if matches!(method, "state" | "busy" | "copy" | "scrollback" | "wait") {
            Self::Execution(serde_json::from_value(value)?)
        } else if method.starts_with('_') {
            Self::Internal(serde_json::from_value(value)?)
        } else {
            anyhow::ensure!(
                matches!(method, "status" | "stop" | "list"),
                "Unknown method `{method}`"
            );
            Self::Public(serde_json::from_value(value)?)
        })
    }
    pub fn mutates_state(&self) -> bool {
        match self {
            Self::Execution(request) | Self::Internal(InternalRequest::Execution { request }) => {
                request.mutates_state()
            }
            Self::Layout(_)
            | Self::Internal(InternalRequest::Command { .. })
            | Self::Public(PublicRequest::Stop {}) => true,
            _ => false,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CommandOutput {
    New { tab: u64, pane: u64 },
    Split { pane: u64 },
    Done { ok: bool },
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
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandReply {
    pub daemon: crate::model::DaemonId,
    #[serde(with = "crate::directory")]
    pub home_directory: PathBuf,
    pub machine_kind: crate::model::MachineKind,
    pub hostname: String,
    pub revision: u64,
    pub result: CommandResult,
    pub execution: ExecutionSnapshot,
    pub metadata: Vec<Metadata>,
}

/// A command result without an execution snapshot, for clients that only need IDs.
#[derive(Serialize, Deserialize)]
pub struct CommandOutcome {
    pub daemon: crate::model::DaemonId,
    #[serde(flatten)]
    pub result: CommandResult,
}

impl Command {
    pub fn supports(method: &str) -> bool {
        method == "new" || TabCommand::supports(method)
    }
}
impl PaneRequest {
    pub fn supports(method: &str) -> bool {
        matches!(
            method,
            "metadata" | "command-output" | "read" | "links" | "send" | "key" | "notify"
        )
    }
}
impl TabCommand {
    pub fn supports(method: &str) -> bool {
        matches!(
            method,
            "split" | "close" | "close-tab" | "rename" | "reset-name"
        )
    }
    pub fn into_execution(
        self,
        mut resolve_pane: impl FnMut(Option<u64>) -> anyhow::Result<u64>,
    ) -> anyhow::Result<ExecutionRequest> {
        Ok(match self {
            Self::Split {
                pane,
                down,
                command,
            } => ExecutionRequest::Split {
                pane: resolve_pane(pane)?,
                down,
                command,
            },
            Self::Close { pane, if_idle } => ExecutionRequest::Close {
                pane: resolve_pane(pane)?,
                if_idle,
            },
            Self::CloseTab { tab, if_idle } => ExecutionRequest::CloseTab { tab, if_idle },
            Self::Rename { tab, name } => ExecutionRequest::Rename { tab, name },
            Self::ResetName { tab } => ExecutionRequest::ResetName { tab },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalization_resolves_local_targets_and_requires_remote_targets() {
        for body in [
            json!({"method":"split"}),
            json!({"method":"_command","command":{"method":"split"}}),
            json!({"method":"read"}),
            json!({"method":"_read"}),
            json!({"method":"_execution","request":{"method":"read","pane":7}}),
        ] {
            let (request, _) = Request::decode(body.clone())
                .unwrap()
                .into_execution(|pane| Ok(pane.unwrap_or(7)))
                .unwrap();
            assert!(matches!(
                request,
                ExecutionRequest::Split { pane: 7, .. } | ExecutionRequest::Read { pane: 7, .. }
            ));
            let remote = Request::decode(body.clone())
                .unwrap()
                .into_execution(|pane| pane.context("Explicit pane required"));
            assert_eq!(remote.is_ok(), body["method"] == "_execution");
        }
        for method in ["new", "_command", "_execution"] {
            let command = json!({"method":"new","directory":"relative"});
            let body = match method {
                "new" => command,
                "_command" => json!({"method":method,"command":command}),
                _ => json!({"method":method,"request":command}),
            };
            let normalized = Request::decode(body)
                .unwrap()
                .into_execution(|_| unreachable!());
            assert_eq!(normalized.is_ok(), method != "_execution");
        }
    }

    #[test]
    fn requests_reject_destination_fields_instead_of_ignoring_them() {
        for method in ["send", "split", "stop", "status", "state", "_state"] {
            for (field, value) in [
                ("connection", json!("server")),
                ("connection", json!(null)),
                ("window", json!(1)),
            ] {
                let mut body = json!({"method":method, "pane":2, "text":"hello"});
                body[field] = value;
                for body in [json!({"method":"_execution", "request":&body}), body] {
                    let error = Request::decode(body).err().unwrap().to_string();
                    assert!(error.contains(&format!("{method} does not accept a {field}")));
                }
            }
        }
    }

    #[test]
    fn requests_name_fields_they_do_not_accept() {
        for (body, field) in [
            (json!({"method":"send", "pnae":2, "text":"hello"}), "pnae"),
            (json!({"method":"read", "pane":2, "strat":1}), "strat"),
            (json!({"method":"new", "comand":["ls"]}), "comand"),
            (json!({"method":"split", "pane":2, "dwon":true}), "dwon"),
            (json!({"method":"stop", "if_idle":true}), "if_idle"),
            (json!({"method":"list", "pane":2}), "pane"),
            (json!({"method":"state", "pane":2}), "pane"),
            (json!({"method":"_state", "pane":2}), "pane"),
        ] {
            let method = body["method"].as_str().unwrap().to_owned();
            let error = Request::decode(body).err().unwrap().to_string();
            assert!(error.contains(field), "{method}: {error}");
        }
        // Nested requests are as strict, though a nested command's error does not name the field.
        for nested in [
            json!({"method":"_execution", "request":{"method":"state", "pane":2}}),
            json!({"method":"_command", "command":{"method":"new", "comand":["ls"]}}),
        ] {
            assert!(Request::decode(nested).is_err());
        }
    }

    #[test]
    fn an_expected_daemon_is_checked_or_refused_but_never_ignored() {
        let [own, other] = [1, 2].map(|byte| DaemonId::from_bytes([byte; 16]));
        let mut body = json!({"method":"send", "pane":2, "text":"hello", "daemon":own});
        assert!(Request::decode(body.clone()).is_err());
        assert_eq!(take_expected_daemon(&mut body).unwrap(), Some(own));
        assert!(Request::decode(body.clone()).is_ok());
        assert!(ensure_expected_daemon(own, own).is_ok());
        assert!(ensure_expected_daemon(own, other).is_err());
        body["daemon"] = json!(null);
        assert!(take_expected_daemon(&mut body).is_err());
    }

    #[test]
    fn nested_execution_commands_and_layouts_reject_presentation_fields() {
        assert!(
            Request::decode(
                json!({"method":"_command","command":{"method":"new","workspace":null}})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<crate::model::PaneTree>(json!({"Split":{
            "vertical":false,"first":{"Pane":2},"second":{"Pane":3},"ratio":0.5}}))
            .is_err()
        );
    }
}
