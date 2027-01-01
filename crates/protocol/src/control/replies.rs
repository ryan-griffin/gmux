//! Typed execution results. Their serialization preserves the control JSON API.
use super::*;

/// The request selects the reply shape at the socket boundary. Diagnostic status
/// fields remain dynamic because they expose daemon and engine instrumentation.
#[derive(Serialize)]
#[serde(untagged)]
pub enum ExecutionReply {
    Snapshot(Box<CommandReply>),
    Outcome(CommandOutcome),
    List(ExecutionList),
    Status(serde_json::Value),
    Scrollback(ScrollbackReply),
    Stopped(StopReply),
    Done(Acknowledgement),
    Busy(BusyReply),
    Metadata(Box<PaneMetadata>),
    Content(crate::clipboard::Content),
    Links(PaneLinks),
    Waited(WaitReply),
}

/// How a wait ended. Only `Finished` has the command's exit status.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WaitOutcome {
    Finished,
    /// The caller's time limit passed. The command may still be running.
    Timeout,
    /// The pane was not at a prompt, so nothing was sent.
    Busy,
    /// The submitted text did not start a command.
    NotStarted,
    /// The command ended, or none ran, without an exit status being reported.
    NoStatus,
    /// The shell does not report its commands, or text was given for a pane without a shell.
    Unsupported,
    /// The pane closed or its shell exited. A program that the pane was created to run
    /// finishes instead.
    Closed,
    DaemonStopped,
    /// The connection to the daemon was lost.
    Disconnected,
    /// The wait could not begin.
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitReply {
    pub pane: u64,
    pub outcome: WaitOutcome,
    pub exit_code: Option<i32>,
    /// Whether the text reached the pane. Missing without text, or if that is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}
impl WaitReply {
    pub const TIMEOUT_STATUS: u8 = 124;
    pub const FAILURE_STATUS: u8 = 125;

    /// The process exit status of a client that waited, like that of `timeout`.
    pub fn exit_status(&self) -> u8 {
        match self.outcome {
            WaitOutcome::Finished => self
                .exit_code
                .and_then(|code| u8::try_from(code).ok())
                .unwrap_or(u8::MAX),
            WaitOutcome::Timeout => Self::TIMEOUT_STATUS,
            _ => Self::FAILURE_STATUS,
        }
    }
}

/// Precedes a wait's reply once its text is in the pane's input.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WaitSent {
    pub sent: bool,
}

#[derive(Serialize, Deserialize)]
pub struct Acknowledgement {
    pub ok: bool,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct StopReply {
    pub ok: bool,
    pub warning: Option<String>,
}
#[derive(Serialize, Deserialize)]
pub struct BusyReply {
    pub busy: bool,
}
#[derive(Serialize, Deserialize)]
pub struct PaneMetadata {
    pub meta: Metadata,
    pub program_status_records: Vec<crate::program_status::Record>,
}
#[derive(Serialize, Deserialize)]
pub struct PaneLinks {
    pub frame: crate::Frame,
    pub hyperlinks: crate::hyperlinks::Hyperlinks,
}
#[derive(Serialize, Deserialize)]
pub struct ScrollbackReply {
    pub limits: crate::retention::ScrollbackLimits,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub applied: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<PaneFailure>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}
#[derive(Serialize, Deserialize)]
pub struct PaneFailure {
    pub pane: u64,
    pub error: String,
}
#[derive(Serialize, Deserialize)]
pub struct ExecutionList {
    pub daemon: DaemonId,
    pub tabs: Vec<ListTab>,
}
#[derive(Serialize, Deserialize)]
pub struct ListTab {
    pub id: u64,
    pub created_at: u64,
    pub reference: TabRef,
    pub name: String,
    pub unread: bool,
    pub progress: Option<crate::progress::PaneProgress>,
    pub program_status: Option<crate::program_status::PaneStatus>,
    pub layout: PaneTree,
    pub panes: Vec<ListPane>,
}
#[derive(Serialize, Deserialize)]
pub struct ListPane {
    pub id: u64,
    pub reference: PaneRef,
    pub title: String,
    #[serde(with = "crate::directory")]
    pub directory: PathBuf,
    pub exited: bool,
    pub busy: bool,
    pub command: crate::shell::CommandState,
    pub progress: crate::progress::Progress,
    pub program_status: Option<crate::program_status::Summary>,
    pub unread: bool,
}

impl ExecutionReply {
    pub fn into_snapshot(self) -> anyhow::Result<CommandReply> {
        match self {
            Self::Snapshot(reply) => Ok(*reply),
            _ => anyhow::bail!("Expected an execution snapshot reply"),
        }
    }
    pub fn into_stopped(self) -> anyhow::Result<StopReply> {
        match self {
            Self::Stopped(reply) => Ok(reply),
            _ => anyhow::bail!("Expected a daemon stop reply"),
        }
    }
    pub fn into_busy(self) -> anyhow::Result<bool> {
        match self {
            Self::Busy(reply) => Ok(reply.busy),
            _ => anyhow::bail!("Expected a busy reply"),
        }
    }
}

impl ExecutionRequest {
    /// Decode into the request's concrete reply, without constructing a JSON
    /// object tree for snapshots, clipboard content, or acknowledgements.
    pub fn decode_reply(&self, bytes: &[u8]) -> anyhow::Result<ExecutionReply> {
        self.decode_reply_from(bytes, None)
    }
    /// TCP peers must also match the identity established during authentication.
    pub fn decode_reply_from(
        &self,
        bytes: &[u8],
        expected: Option<DaemonId>,
    ) -> anyhow::Result<ExecutionReply> {
        crate::network::check_response_from(bytes, expected)?;
        self.decode_payload(bytes)
    }
    fn decode_payload(&self, bytes: &[u8]) -> anyhow::Result<ExecutionReply> {
        use ExecutionReply as Reply;
        Ok(match self {
            Self::State
            | Self::New { .. }
            | Self::Split { .. }
            | Self::Close { .. }
            | Self::CloseTab { .. }
            | Self::Rename { .. }
            | Self::ResetName { .. } => Reply::Snapshot(serde_json::from_slice(bytes)?),
            Self::List => Reply::List(serde_json::from_slice(bytes)?),
            Self::Status => Reply::Status(crate::json::parse(bytes)?),
            Self::Scrollback { .. } => Reply::Scrollback(serde_json::from_slice(bytes)?),
            Self::Stop { .. } => Reply::Stopped(serde_json::from_slice(bytes)?),
            Self::Send { .. } | Self::Key { .. } | Self::Notify { .. } => {
                Reply::Done(serde_json::from_slice(bytes)?)
            }
            Self::Busy { .. } => Reply::Busy(serde_json::from_slice(bytes)?),
            Self::Metadata { .. } => Reply::Metadata(serde_json::from_slice(bytes)?),
            Self::Read { .. } | Self::CommandOutput { .. } | Self::Copy { .. } => {
                Reply::Content(serde_json::from_slice(bytes)?)
            }
            Self::Links { .. } => Reply::Links(serde_json::from_slice(bytes)?),
            Self::Wait { .. } => Reply::Waited(serde_json::from_slice(bytes)?),
        })
    }
}

impl Request {
    /// Select the control reply without resolving implicit targets. The daemon
    /// owns Unix target resolution; reply decoding never needs a fabricated ID.
    pub fn decode_reply(&self, bytes: &[u8]) -> anyhow::Result<ExecutionReply> {
        crate::network::check_response(bytes)?;
        use ExecutionReply as Reply;
        Ok(match self {
            Self::Execution(request) | Self::Internal(InternalRequest::Execution { request }) => {
                return request.decode_payload(bytes);
            }
            Self::Layout(_) => Reply::Outcome(serde_json::from_slice(bytes)?),
            Self::Internal(InternalRequest::Command { .. } | InternalRequest::State) => {
                Reply::Snapshot(serde_json::from_slice(bytes)?)
            }
            Self::Internal(InternalRequest::Busy { .. }) => {
                Reply::Busy(serde_json::from_slice(bytes)?)
            }
            Self::Internal(InternalRequest::Metadata { .. })
            | Self::Public(PublicRequest::Pane(PaneRequest::Metadata { .. })) => {
                Reply::Metadata(serde_json::from_slice(bytes)?)
            }
            Self::Internal(InternalRequest::Read { .. } | InternalRequest::Copy { .. })
            | Self::Public(PublicRequest::Pane(
                PaneRequest::Read { .. } | PaneRequest::CommandOutput { .. },
            )) => Reply::Content(serde_json::from_slice(bytes)?),
            Self::Public(PublicRequest::Pane(PaneRequest::Links { .. })) => {
                Reply::Links(serde_json::from_slice(bytes)?)
            }
            Self::Public(PublicRequest::Pane(
                PaneRequest::Send { .. } | PaneRequest::Key { .. } | PaneRequest::Notify { .. },
            )) => Reply::Done(serde_json::from_slice(bytes)?),
            Self::Public(PublicRequest::Status) => Reply::Status(crate::json::parse(bytes)?),
            Self::Public(PublicRequest::List) => Reply::List(serde_json::from_slice(bytes)?),
            Self::Public(PublicRequest::Stop) => Reply::Stopped(serde_json::from_slice(bytes)?),
            Self::Internal(InternalRequest::Hello) => {
                anyhow::bail!("Hello is part of connection setup")
            }
        })
    }
}
