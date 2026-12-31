//! Commands that wait, and exit with another command's status.
use super::{TerminalCommand, View, print_response};
use crate::{ipc::Endpoint, runtime, wait::Wait};
use clap::parser::ValueSource;
use gmux_protocol::{
    control::{ExecutionRequest, WaitReply, reject_destination, take_expected_daemon},
    program_status::display_text,
};
use std::{process::ExitCode, time::Duration};

pub struct WaitCommand {
    wait: Wait,
    timeout: Option<Duration>,
}

pub(super) fn parse_seconds(value: &str) -> Result<Duration, String> {
    value
        .parse()
        .ok()
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
        .filter(|duration| !duration.is_zero())
        .ok_or_else(|| "expected a positive number of seconds".into())
}

impl TerminalCommand {
    pub fn waits(&self) -> bool {
        matches!(self, Self::Wait { .. } | Self::Send { wait: true, .. })
    }
    /// `source` tells where the pane came from. The calling shell's own pane is never idle.
    pub fn into_wait(self, source: Option<ValueSource>) -> anyhow::Result<WaitCommand> {
        let (pane, text, timeout) = match self {
            Self::Wait { pane, timeout } => (pane, None, timeout),
            Self::Send {
                text,
                pane,
                timeout,
                ..
            } => (pane, Some(text), timeout),
            _ => anyhow::bail!("This command does not wait"),
        };
        match pane {
            Some(pane) if source == Some(ValueSource::CommandLine) => Ok(WaitCommand {
                wait: Wait {
                    pane,
                    text,
                    daemon: None,
                },
                timeout,
            }),
            _ => anyhow::bail!("Waiting requires an explicit --pane"),
        }
    }
}
impl WaitCommand {
    /// Recognize a `wait` request given to `rpc`. Its reply can take any time.
    pub fn from_rpc(request: &str) -> Option<anyhow::Result<Self>> {
        let mut request = gmux_protocol::json::parse(request.as_bytes()).ok()?;
        (request["method"] == "wait").then(|| {
            reject_destination(&request)?;
            let daemon = take_expected_daemon(&mut request)?;
            match serde_json::from_value(request)? {
                ExecutionRequest::<u64, u64>::Wait { pane, text } => Ok(Self {
                    wait: Wait { pane, text, daemon },
                    timeout: None,
                }),
                _ => unreachable!("The method selects the variant"),
            }
        })
    }
}

/// Wait, report failures, and return the status to exit with. With `json`, the reply goes
/// to standard output, however the wait ended. `endpoint` can block.
pub fn run_wait(
    command: anyhow::Result<WaitCommand>,
    endpoint: impl FnOnce() -> anyhow::Result<Endpoint> + Send + 'static,
    json: bool,
) -> ExitCode {
    let WaitCommand { wait, timeout } = match command {
        Ok(command) => command,
        Err(error) => {
            eprintln!("Error: {error:#}");
            return WaitReply::FAILURE_STATUS.into();
        }
    };
    let endpoint = runtime::blocking(endpoint);
    let reply = runtime::block_on(crate::wait::wait(endpoint, wait, timeout));
    let status = reply.exit_status();
    if json {
        let printed = serde_json::to_value(&reply)
            .map_err(Into::into)
            .and_then(|reply| print_response(reply, View::Json));
        if let Err(error) = printed {
            eprintln!("Error: {error:#}");
            return WaitReply::FAILURE_STATUS.into();
        }
    } else if let Some(error) = &reply.error {
        eprintln!("Error: {}", display_text(error));
    }
    status.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gmux_protocol::control::WaitOutcome;

    #[test]
    fn exit_statuses_separate_commands_from_failures() {
        let status = |outcome, exit_code| {
            WaitReply {
                pane: 1,
                outcome,
                exit_code,
                sent: None,
                error: None,
            }
            .exit_status()
        };
        for (code, expected) in [(0, 0), (101, 101), (256, 255), (-1, 255)] {
            assert_eq!(status(WaitOutcome::Finished, Some(code)), expected);
        }
        assert_eq!(status(WaitOutcome::Timeout, None), 124);
        assert_eq!(status(WaitOutcome::NoStatus, None), 125);
        for invalid in ["0", "-1", "nan", "inf", "1e300", "soon"] {
            assert!(parse_seconds(invalid).is_err(), "{invalid}");
        }
        assert_eq!(parse_seconds("0.5"), Ok(Duration::from_millis(500)));
    }
}
