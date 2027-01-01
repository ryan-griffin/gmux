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
/// run the command on whichever daemon received it.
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

/// An operation that a daemon performs. On the wire, panes are optional numbers; the
/// daemon resolves them to `ExecutionRequest<u64>`. Clients can carry qualified pane and
/// tab references until they choose an endpoint.
///
/// In request types, write variants without fields as `Name {}`. Serde ignores extra
/// fields on `Name`, even with `deny_unknown_fields`.
#[derive(Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "kebab-case", deny_unknown_fields)]
pub enum ExecutionRequest<P = Option<u64>, T = u64> {
    /// Identify the daemon while setting up a connection.
    #[serde(rename = "_hello")]
    Hello {},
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
    /// Press keys in order. The daemon parses their names.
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
impl<P, T> ExecutionRequest<P, T> {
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
    /// Whether a daemon reports a live tab or pane before replying.
    pub fn is_creation(&self) -> bool {
        matches!(self, Self::New { .. } | Self::Split { .. })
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

impl ExecutionRequest {
    /// Decode an operation without the fields that only its receiver understands.
    pub fn decode(value: serde_json::Value) -> anyhow::Result<Self> {
        let method = value["method"]
            .as_str()
            .context("Request requires a method")?
            .to_owned();
        serde_json::from_value(value).map_err(|error| {
            // Serde would list every method.
            if error
                .to_string()
                .starts_with(&format!("unknown variant `{method}`"))
            {
                anyhow::anyhow!("Unknown method `{method}`")
            } else {
                error.into()
            }
        })
    }
}

/// An operation as control sockets receive it.
#[derive(Serialize)]
pub struct Request {
    #[serde(flatten)]
    pub operation: ExecutionRequest,
    /// Answer a layout change with a [`CommandReply`], which includes the execution
    /// snapshot, instead of a [`CommandOutcome`].
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub snapshot: bool,
}
impl From<ExecutionRequest> for Request {
    fn from(operation: ExecutionRequest) -> Self {
        Self {
            operation,
            snapshot: false,
        }
    }
}
impl Request {
    pub fn decode(mut value: serde_json::Value) -> anyhow::Result<Self> {
        reject_destination(&value)?;
        // Receivers that check this field take it first. Never ignore it.
        anyhow::ensure!(
            value.get("daemon").is_none(),
            "Only local requests accept a daemon field"
        );
        let snapshot = value
            .as_object_mut()
            .and_then(|fields| fields.remove("snapshot"));
        let operation = ExecutionRequest::decode(value)?;
        anyhow::ensure!(
            snapshot.is_none() || operation.changes_layout(),
            "Only requests that change tabs or panes accept a snapshot field"
        );
        Ok(Self {
            operation,
            snapshot: snapshot
                .map(serde_json::from_value)
                .transpose()
                .context("Invalid snapshot field")?
                .unwrap_or_default(),
        })
    }
    /// A remote daemon cannot tell which pane its caller means.
    pub fn require_pane(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !matches!(self.operation.pane(), Some(None)),
            "Remote pane requests require an explicit pane field"
        );
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn resolve(
        body: serde_json::Value,
        pane: impl FnMut(Option<u64>) -> anyhow::Result<u64>,
    ) -> anyhow::Result<ExecutionRequest<u64>> {
        Request::decode(body)?.operation.resolve(pane)
    }

    #[test]
    fn only_local_requests_may_leave_the_pane_to_the_daemon() {
        for (body, explicit) in [
            (json!({"method":"split"}), false),
            (json!({"method":"read", "pane":null}), false),
            (json!({"method":"read", "pane":7}), true),
        ] {
            let request = Request::decode(body.clone()).unwrap();
            assert_eq!(request.require_pane().is_ok(), explicit);
            let request = resolve(body, |pane| Ok(pane.unwrap_or(7))).unwrap();
            assert_eq!(request.pane(), Some(&7));
        }
        // Panes that closed are not busy, so their IDs are not resolved.
        let busy = |panes| {
            resolve(json!({"method":"busy", "panes":panes}), |_| {
                anyhow::bail!("Resolved")
            })
        };
        assert!(
            matches!(busy(json!([1, 2])), Ok(ExecutionRequest::Busy { panes }) if panes == [1, 2])
        );
        assert!(busy(json!([1, null])).is_err());
    }

    #[test]
    fn new_tabs_reject_directories_relative_to_the_daemon() {
        for (directory, accepted) in [("relative", false), ("/tmp", true), ("~/project", true)] {
            let body = json!({"method":"new", "directory":directory});
            assert_eq!(resolve(body, |_| unreachable!()).is_ok(), accepted);
        }
    }

    #[test]
    fn only_layout_changes_choose_between_a_result_and_a_snapshot() {
        for (fields, snapshot) in [(json!({}), false), (json!({"snapshot":true}), true)] {
            let mut body = fields;
            body["method"] = json!("close");
            let request = Request::decode(body).unwrap();
            assert_eq!(request.snapshot, snapshot);
            let wire = serde_json::to_value(request).unwrap();
            assert_eq!(Request::decode(wire).unwrap().snapshot, snapshot);
        }
        for body in [
            json!({"method":"close", "snapshot":null}),
            json!({"method":"read", "snapshot":true}),
        ] {
            let error = Request::decode(body).err().unwrap().to_string();
            assert!(error.contains("snapshot"), "{error}");
        }
    }

    #[test]
    fn requests_reject_destination_fields_instead_of_ignoring_them() {
        for method in ["send", "split", "stop", "status", "state", "_hello"] {
            for (field, value) in [
                ("connection", json!("server")),
                ("connection", json!(null)),
                ("window", json!(1)),
            ] {
                let mut body = json!({"method":method, "pane":2, "text":"hello"});
                body[field] = value;
                let error = Request::decode(body).err().unwrap().to_string();
                assert!(error.contains(&format!("{method} does not accept a {field}")));
            }
        }
    }

    #[test]
    fn requests_name_methods_and_fields_they_do_not_accept() {
        for (body, field) in [
            (json!({"method":"send", "pnae":2, "text":"hello"}), "pnae"),
            (json!({"method":"read", "pane":2, "strat":1}), "strat"),
            (json!({"method":"new", "comand":["ls"]}), "comand"),
            (json!({"method":"new", "workspace":null}), "workspace"),
            (json!({"method":"split", "pane":2, "dwon":true}), "dwon"),
            (json!({"method":"stop", "if_idel":true}), "if_idel"),
            (json!({"method":"list", "pane":2}), "pane"),
            (json!({"method":"state", "pane":2}), "pane"),
            (json!({"method":"_hello", "pane":2}), "pane"),
        ] {
            let error = Request::decode(body).err().unwrap().to_string();
            assert!(
                error.contains(&format!("unknown field `{field}`")),
                "{error}"
            );
        }
        let error = Request::decode(json!({"method":"splt"})).err().unwrap();
        assert_eq!(error.to_string(), "Unknown method `splt`");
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
    fn layouts_reject_presentation_fields() {
        assert!(
            serde_json::from_value::<crate::model::PaneTree>(json!({"Split":{
            "vertical":false,"first":{"Pane":2},"second":{"Pane":3},"ratio":0.5}}))
            .is_err()
        );
    }
}
