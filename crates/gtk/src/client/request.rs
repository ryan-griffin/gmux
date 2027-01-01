//! Typed operations and destinations retained from the window to its request worker.
use super::{
    control::{Command, ExecutionRequest},
    model::DaemonId,
};
use gmux_client::{connections, ipc};
use gmux_protocol::control as execution;

/// Qualified identities stay intact until routing selects one daemon.
pub enum Request {
    Execution(ExecutionRequest),
    Configuration(connections::ConfigurationRequest),
}
impl From<ExecutionRequest> for Request {
    fn from(request: ExecutionRequest) -> Self {
        Self::Execution(request)
    }
}
impl From<connections::ConfigurationRequest> for Request {
    fn from(request: connections::ConfigurationRequest) -> Self {
        Self::Configuration(request)
    }
}

/// Remote names are selectors; a queued operation always pins their daemon identity.
pub enum Target {
    Local(DaemonId),
    Remote { name: String, daemon: DaemonId },
}
impl Target {
    pub fn daemon(&self) -> DaemonId {
        match self {
            Self::Local(id) | Self::Remote { daemon: id, .. } => *id,
        }
    }
    pub fn into_endpoint(self, local: ipc::Endpoint) -> ipc::Endpoint {
        match self {
            Self::Local(_) => local,
            Self::Remote { name, daemon } => ipc::Endpoint::remote(name, Some(daemon)),
        }
    }
}

pub enum RoutedRequest {
    Execution {
        target: Target,
        request: execution::Request,
        /// Workspace for the tab that `request` creates.
        workspace: Option<u64>,
    },
    Organization(Command),
    Configuration(connections::ConfigurationRequest),
}
