use anyhow::Context as _;
use gmux_protocol::model::DaemonId;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Actionable classification of a local Unix IPC timeout or post-connect disconnect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeoutOutcome {
    /// Definitively expired or failed to connect before starting; safe to retry.
    NotStarted,
    /// Started on the daemon (with committed IDs when known); do not retry blindly.
    Started,
    /// May have been accepted or started across a timeout or disconnect.
    Unknown,
}

/// Identifiers of a live tab or pane creation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommittedCreation {
    pub daemon: DaemonId,
    pub tab: u64,
    pub pane: u64,
}

const RECEIPT_PREFIX: &[u8] = b"{\"receipt\":";

/// Encode the line a daemon sends as soon as a creation is live, ahead of the
/// final reply that waits for its save.
pub fn receipt_line(created: CommittedCreation) -> Vec<u8> {
    #[derive(Serialize)]
    struct Receipt {
        receipt: CommittedCreation,
    }
    let mut line = serde_json::to_vec(&Receipt { receipt: created }).expect("Receipts are valid");
    debug_assert!(line.starts_with(RECEIPT_PREFIX));
    line.push(b'\n');
    line
}

/// Return the creation when `line` is a receipt instead of a final reply.
pub fn parse_receipt(line: &[u8]) -> anyhow::Result<Option<CommittedCreation>> {
    let Some(created) = line.strip_prefix(RECEIPT_PREFIX) else {
        return Ok(None);
    };
    let created = created
        .strip_suffix(b"}\n")
        .context("Invalid creation receipt")?;
    Ok(Some(serde_json::from_slice(created)?))
}

/// Structured timeout error preserved across local Unix transport replies.
#[derive(Clone, Debug)]
pub struct RequestTimeout {
    pub outcome: TimeoutOutcome,
    pub message: String,
    pub created: Option<CommittedCreation>,
}

impl RequestTimeout {
    pub fn not_started() -> Self {
        Self::not_started_with("Request expired before starting; safe to retry")
    }

    pub fn not_started_with(message: impl Into<String>) -> Self {
        Self {
            outcome: TimeoutOutcome::NotStarted,
            message: message.into(),
            created: None,
        }
    }

    pub fn started(created: Option<CommittedCreation>) -> Self {
        let message = match created {
            Some(ids) => format!(
                "Request started but did not finish in time; check state before retrying (tab {}, pane {})",
                ids.tab, ids.pane
            ),
            None => {
                "Request started but did not finish in time; check state before retrying".into()
            }
        };
        Self {
            outcome: TimeoutOutcome::Started,
            message,
            created,
        }
    }

    pub fn with_detail(mut self, detail: &str) -> Self {
        self.message.push_str("; ");
        self.message.push_str(detail);
        self
    }

    pub fn unknown() -> Self {
        Self {
            outcome: TimeoutOutcome::Unknown,
            message: "Timed out waiting for a reply; the request may have started. Check state before retrying".into(),
            created: None,
        }
    }

    /// Classify a missed reply deadline, using the creation's receipt when it arrived.
    pub fn timed_out(created: Option<CommittedCreation>) -> Self {
        match created {
            Some(_) => Self::started(created),
            None => Self::unknown(),
        }
    }

    /// Classify a post-connect Unix socket I/O disconnect, preserving committed IDs when known.
    pub fn from_disconnect(
        error: &std::io::Error,
        created: Option<CommittedCreation>,
    ) -> Option<Self> {
        let detail = match error.kind() {
            std::io::ErrorKind::BrokenPipe => "the connection broke before finishing the request",
            std::io::ErrorKind::ConnectionReset => "the connection was reset by the peer",
            std::io::ErrorKind::ConnectionAborted => "the connection was aborted by the peer",
            std::io::ErrorKind::UnexpectedEof => {
                "the connection closed before completing the reply"
            }
            std::io::ErrorKind::WriteZero => "the connection closed before sending the request",
            _ => return None,
        };
        Some(Self::disconnected(created, detail))
    }

    pub fn disconnected(created: Option<CommittedCreation>, detail: &str) -> Self {
        match created {
            Some(ids) => Self {
                outcome: TimeoutOutcome::Started,
                message: format!(
                    "Request started but {detail}; check state before retrying (tab {}, pane {})",
                    ids.tab, ids.pane
                ),
                created: Some(ids),
            },
            None => Self {
                outcome: TimeoutOutcome::Unknown,
                message: format!(
                    "Request may have started because {detail}; check state before retrying"
                ),
                created: None,
            },
        }
    }

    pub fn to_json(&self) -> Value {
        let mut value = serde_json::json!({
            "error": self.message,
            "outcome": self.outcome,
        });
        if let Some(ids) = self.created {
            let object = value.as_object_mut().unwrap();
            object.insert("daemon".into(), serde_json::json!(ids.daemon));
            object.insert("tab".into(), serde_json::json!(ids.tab));
            object.insert("pane".into(), serde_json::json!(ids.pane));
        }
        value
    }
}

impl std::fmt::Display for RequestTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RequestTimeout {}

/// Serialize an error for a local Unix control reply, preserving timeout metadata.
pub fn error_response(error: &anyhow::Error) -> Value {
    error.downcast_ref::<RequestTimeout>().map_or_else(
        || serde_json::json!({"error": error.to_string()}),
        RequestTimeout::to_json,
    )
}

/// Enrich a failed local Unix reply decode with structured timeout metadata
/// without scanning or re-parsing successful replies.
pub fn decode_response<T>(
    bytes: &[u8],
    decode: impl FnOnce(&[u8]) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    decode(bytes).map_err(|error| timeout_from_response(bytes).map_or(error, Into::into))
}

/// Parse an untyped local Unix control reply once, preserving timeout metadata on errors.
pub fn parse_response(bytes: &[u8]) -> anyhow::Result<Value> {
    decode_response(bytes, |bytes| {
        let value = gmux_protocol::json::parse(bytes)?;
        gmux_protocol::network::check_error(&value)?;
        Ok(value)
    })
}

fn timeout_from_response(bytes: &[u8]) -> Option<RequestTimeout> {
    #[derive(Deserialize)]
    struct TimeoutEnvelope {
        error: Value,
        outcome: TimeoutOutcome,
        daemon: Option<DaemonId>,
        tab: Option<u64>,
        pane: Option<u64>,
    }
    let envelope: TimeoutEnvelope = serde_json::from_slice(bytes).ok()?;
    let message = envelope
        .error
        .as_str()
        .unwrap_or("Request failed")
        .to_owned();
    let created = match (envelope.daemon, envelope.tab, envelope.pane) {
        (Some(daemon), Some(tab), Some(pane)) => Some(CommittedCreation { daemon, tab, pane }),
        _ => None,
    };
    Some(RequestTimeout {
        outcome: envelope.outcome,
        message,
        created,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structured_timeout_round_trips_and_preserves_non_timeout_paths() {
        let ids = CommittedCreation {
            daemon: DaemonId::from_bytes([0xab; 16]),
            tab: 7,
            pane: 42,
        };
        let timeout = RequestTimeout::started(Some(ids));
        let wire = error_response(&timeout.clone().into());
        assert_eq!(wire["outcome"], "started");
        assert_eq!(wire["daemon"], ids.daemon.to_string());
        assert_eq!(wire["tab"], 7);
        assert_eq!(wire["pane"], 42);
        let bytes = serde_json::to_vec(&wire).unwrap();

        let parsed = parse_response(&bytes).unwrap_err();
        let parsed = parsed.downcast_ref::<RequestTimeout>().unwrap();
        assert_eq!(parsed.outcome, TimeoutOutcome::Started);
        assert_eq!(parsed.message, timeout.message);
        assert_eq!(parsed.created, Some(ids));

        let decoded =
            decode_response::<u64>(&bytes, |_| anyhow::bail!("decode failed")).unwrap_err();
        let decoded = decoded.downcast_ref::<RequestTimeout>().unwrap();
        assert_eq!(decoded.outcome, TimeoutOutcome::Started);
        assert_eq!(decoded.created, Some(ids));

        // Successful decodes are returned untouched without inspecting timeout fields.
        assert_eq!(decode_response(&bytes, |_| Ok(99u64)).unwrap(), 99);

        // Plain errors remain untyped, and timeouts without IDs omit ID fields.
        let plain = parse_response(br#"{"error":"boom"}"#).unwrap_err();
        assert!(plain.downcast_ref::<RequestTimeout>().is_none());
        assert_eq!(plain.to_string(), "boom");

        for (item, expected) in [
            (RequestTimeout::not_started(), TimeoutOutcome::NotStarted),
            (RequestTimeout::unknown(), TimeoutOutcome::Unknown),
        ] {
            let json = error_response(&item.into());
            assert_eq!(json["outcome"], serde_json::json!(expected));
            assert!(json.get("daemon").is_none());
            assert!(json.get("tab").is_none());
            assert!(json.get("pane").is_none());
            let err = parse_response(&serde_json::to_vec(&json).unwrap()).unwrap_err();
            let err = err.downcast_ref::<RequestTimeout>().unwrap();
            assert_eq!(err.outcome, expected);
            assert_eq!(err.created, None);
        }
    }
}
