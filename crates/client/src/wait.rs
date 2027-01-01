//! Wait for a command in a pane, for as long as it takes.
use crate::ipc::Endpoint;
use gmux_platform::unix::ipc::{RequestTimeout, TimeoutOutcome, parse_response};
use gmux_protocol::{
    control::{ExecutionRequest, WaitOutcome, WaitReply, WaitSent},
    model::DaemonId,
};
use std::{cell::Cell, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncReadExt};

const MAX_LINE: u64 = 64 * 1024;

pub struct Wait {
    pub pane: u64,
    /// A command line to send first.
    pub text: Option<String>,
    /// The daemon that must own the pane.
    pub daemon: Option<DaemonId>,
}

/// Wait for the pane's command to finish, or send `text` as a command and wait for that.
/// Failures are part of the reply. Stopping early leaves the command running, but text
/// that the pane was not ready for is never sent. `timeout` includes `endpoint`.
pub async fn wait(
    endpoint: impl Future<Output = anyhow::Result<Endpoint>>,
    Wait { pane, text, daemon }: Wait,
    timeout: Option<Duration>,
) -> WaitReply {
    // Missing while the request is on its way, until the daemon reports the text sent.
    let sent = Cell::new(text.is_some().then_some(false));
    let request = ExecutionRequest::Wait {
        pane: Some(pane),
        text,
    };
    let reply = async { exchange(&endpoint.await?, pane, &request, daemon, &sent).await };
    let result = match timeout {
        Some(limit) => tokio::time::timeout(limit, reply).await,
        None => Ok(reply.await),
    };
    let failed = |outcome, error: String| WaitReply {
        pane,
        outcome,
        exit_code: None,
        sent: sent.get(),
        error: Some(error),
    };
    match result {
        Ok(Ok(reply)) => reply,
        Ok(Err(error)) => {
            let outcome = if error.is::<Disconnected>() {
                WaitOutcome::Disconnected
            } else {
                WaitOutcome::Error
            };
            failed(outcome, format!("{error:#}"))
        }
        Err(_) => failed(
            WaitOutcome::Timeout,
            format!(
                "The command did not finish within {} seconds",
                timeout.unwrap_or_default().as_secs_f64()
            ),
        ),
    }
}

#[derive(Debug)]
struct Disconnected;
impl std::fmt::Display for Disconnected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The connection to the daemon was lost")
    }
}
impl std::error::Error for Disconnected {}

async fn exchange(
    endpoint: &Endpoint,
    pane: u64,
    request: &ExecutionRequest,
    daemon: Option<DaemonId>,
    sent: &Cell<Option<bool>>,
) -> anyhow::Result<WaitReply> {
    let mut reader = endpoint
        .open_wait(request, pane, daemon, || sent.set(None))
        .await?;
    loop {
        let mut line = Vec::new();
        let read = (&mut reader)
            .take(MAX_LINE)
            .read_until(b'\n', &mut line)
            .await;
        if read.is_err() || line.last() != Some(&b'\n') {
            return Err(Disconnected.into());
        }
        if let Ok(receipt) = serde_json::from_slice::<WaitSent>(&line) {
            sent.set(Some(receipt.sent));
        } else if let Ok(reply) = serde_json::from_slice(&line) {
            return Ok(reply);
        } else {
            // The daemon refused the request, so nothing was sent. A late reply from
            // its request handler may leave that open.
            let error = parse_response(&line)
                .err()
                .unwrap_or_else(|| anyhow::anyhow!("Unexpected reply to a wait"));
            let refused = error
                .downcast_ref::<RequestTimeout>()
                .is_none_or(|timeout| timeout.outcome == TimeoutOutcome::NotStarted);
            if refused && matches!(request, ExecutionRequest::Wait { text: Some(_), .. }) {
                sent.set(Some(false));
            }
            return Err(error);
        }
    }
}

/// Whether this process runs in a pane with this ID, which another daemon can also use.
pub(crate) fn may_be_own_pane(pane: u64) -> bool {
    std::env::var("GMUX_PANE").is_ok_and(|own| own.parse() == Ok(pane))
}

/// Refuse a pane that `may_be_own_pane` if its daemon owns the calling shell too.
/// The caller is part of the command that the pane is running.
pub(crate) fn refuse_own_pane(daemon: DaemonId) -> anyhow::Result<()> {
    let own = std::env::var("GMUX_DAEMON")
        .is_ok_and(|own| own.parse().is_ok_and(|own: DaemonId| own == daemon));
    anyhow::ensure!(
        !own,
        "This command runs in that pane, so waiting for it would never end"
    );
    Ok(())
}
