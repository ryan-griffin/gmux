use super::outcome::RequestTimeout;
use serde_json::Value;
use std::time::{Duration, Instant};

pub(super) const DEADLINE_FIELD: &str = "_gmux_deadline_ns";
const DEADLINE_PREFIX: &str = "{\"_gmux_deadline_ns\":";
pub(super) const MAX_REQUEST_BYTES: usize = 1_048_576;
// Extra bytes allowed only for the canonical `"_gmux_deadline_ns":<u64>,` prefix;
// the leading `{` is already counted in MAX_REQUEST_BYTES.
pub(super) const MAX_DEADLINE_PREFIX_BYTES: usize = DEADLINE_PREFIX.len() - 1 + 20 + 1;

pub(super) fn monotonic_now_ns() -> Option<u64> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) } != 0 {
        return None;
    }
    u64::try_from(time.tv_sec)
        .ok()
        .and_then(|s| s.checked_mul(1_000_000_000))
        .and_then(|ns| ns.checked_add(u64::try_from(time.tv_nsec).ok()?))
}

/// Encode a local Unix IPC request line, optionally carrying an absolute
/// monotonic start deadline so forwarded or delayed requests cannot extend it.
pub fn encode_request(
    body: &impl serde::Serialize,
    deadline: Option<Instant>,
) -> anyhow::Result<Vec<u8>> {
    #[derive(serde::Serialize)]
    struct RequestEnvelope<'a, T> {
        _gmux_deadline_ns: u64,
        #[serde(flatten)]
        body: &'a T,
    }
    let mut bytes = if let Some(deadline) = deadline {
        // Sample in this order so scheduling pauses and serialization can only shorten the deadline.
        let now_ns =
            monotonic_now_ns().ok_or_else(|| anyhow::anyhow!("Monotonic clock unavailable"))?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(RequestTimeout::not_started().into());
        }
        let target_ns = now_ns
            .checked_add(u64::try_from(remaining.as_nanos())?)
            .ok_or_else(|| anyhow::anyhow!("Invalid request deadline"))?;
        serde_json::to_vec(&RequestEnvelope {
            _gmux_deadline_ns: target_ns,
            body,
        })?
    } else {
        serde_json::to_vec(body)?
    };
    bytes.push(b'\n');
    Ok(bytes)
}

pub(super) fn canonical_deadline_prefix_len(line: &str) -> Option<usize> {
    let rest = line.strip_prefix(DEADLINE_PREFIX)?;
    let digits_len = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits_len == 0 || digits_len > 20 {
        return None;
    }
    let (digits, after_digits) = rest.split_at(digits_len);
    if (digits_len > 1 && digits.starts_with('0')) || digits.parse::<u64>().is_err() {
        return None;
    }
    let suffix_overhead = if after_digits.starts_with(',') {
        1
    } else if after_digits.starts_with('}') {
        0
    } else {
        return None;
    };
    Some(DEADLINE_PREFIX.len() - 1 + digits_len + suffix_overhead)
}

/// Whether a client library encoded this request with a deadline.
pub(super) fn has_deadline(line: &str) -> bool {
    canonical_deadline_prefix_len(line).is_some()
}

/// Parse a local Unix IPC request line, enforcing the 1 MiB body limit plus
/// only actual canonical `_gmux_deadline_ns` prefix overhead. Returns `Ok(None)`
/// if the request deadline has already expired.
pub(super) fn parse_request_line(
    line: &str,
    max_timeout: Duration,
) -> Result<Option<(Value, Instant)>, &'static str> {
    let prefix_bytes = canonical_deadline_prefix_len(line).unwrap_or(0);
    if line.len() - prefix_bytes > MAX_REQUEST_BYTES {
        return Err("Request is too large");
    }
    let mut body =
        gmux_protocol::json::parse(line.as_bytes()).map_err(|_| "Invalid JSON request")?;
    extract_deadline(&mut body, max_timeout).map(|start| start.map(|start| (body, start)))
}

fn extract_deadline(
    body: &mut Value,
    max_timeout: Duration,
) -> Result<Option<Instant>, &'static str> {
    let now = Instant::now();
    let Some(object) = body.as_object_mut() else {
        return Ok(Some(now + max_timeout));
    };
    let Some(value) = object.remove(DEADLINE_FIELD) else {
        return Ok(Some(now + max_timeout));
    };
    let Some(target_ns) = value.as_u64() else {
        return Err("Invalid request deadline");
    };
    let now_ns = monotonic_now_ns().ok_or("Monotonic clock unavailable")?;
    let remaining = Duration::from_nanos(target_ns.saturating_sub(now_ns));
    if remaining.is_zero() {
        return Ok(None);
    }
    Ok(Some(now + remaining.min(max_timeout)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::unix::ipc::TimeoutOutcome;

    fn padded_body(line_len: usize) -> String {
        let overhead = r#"{"p":""}"#.len() + 1;
        format!(r#"{{"p":"{}"}}"#, "x".repeat(line_len - overhead))
    }

    #[test]
    fn encode_request_handles_plain_deadlines_and_expiry() {
        let body = serde_json::json!({"method": "hello"});
        assert_eq!(
            encode_request(&body, None).unwrap(),
            br#"{"method":"hello"}"#.iter().chain(b"\n").copied().collect::<Vec<_>>()
        );

        let budget = Duration::from_secs(5);
        let before_ns = monotonic_now_ns().unwrap();
        let bytes = encode_request(&body, Some(Instant::now() + budget)).unwrap();
        let after_ns = monotonic_now_ns().unwrap();
        let line = std::str::from_utf8(&bytes).unwrap();
        assert!(line.ends_with('\n'));
        assert!(canonical_deadline_prefix_len(line).is_some(), "{line}");
        let parsed = gmux_protocol::json::parse(line.as_bytes()).unwrap();
        let target_ns = parsed[DEADLINE_FIELD].as_u64().unwrap();
        let budget_ns = budget.as_nanos() as u64;
        assert!(target_ns >= (before_ns + budget_ns).saturating_sub(after_ns - before_ns));
        assert!(target_ns <= after_ns + budget_ns);

        let err = encode_request(&body, Some(Instant::now())).unwrap_err();
        assert_eq!(
            err.downcast_ref::<RequestTimeout>().unwrap().outcome,
            TimeoutOutcome::NotStarted
        );
    }

    #[test]
    fn parse_request_line_strips_validates_clamps_and_rejects_expired_deadlines() {
        let max_timeout = Duration::from_secs(5);

        let (plain, start) = parse_request_line("{\"method\":\"hello\"}\n", max_timeout)
            .unwrap()
            .unwrap();
        assert_eq!(plain, serde_json::json!({"method": "hello"}));
        let rem = start.saturating_duration_since(Instant::now());
        assert!(rem > Duration::from_secs(4) && rem <= max_timeout);

        let (non_object, _) = parse_request_line("null\n", max_timeout).unwrap().unwrap();
        assert_eq!(non_object, Value::Null);

        let now_ns = monotonic_now_ns().unwrap();
        let (parsed, start) = parse_request_line(
            &format!(
                "{DEADLINE_PREFIX}{},\"method\":\"hello\"}}\n",
                now_ns + 500_000_000
            ),
            max_timeout,
        )
        .unwrap()
        .unwrap();
        assert_eq!(parsed, serde_json::json!({"method": "hello"}));
        assert!(start.saturating_duration_since(Instant::now()) <= Duration::from_millis(500));

        let (_, clamped) = parse_request_line(
            &format!("{DEADLINE_PREFIX}{},\"method\":\"hello\"}}\n", u64::MAX),
            max_timeout,
        )
        .unwrap()
        .unwrap();
        assert!(clamped.saturating_duration_since(Instant::now()) <= max_timeout);

        for expired in [
            format!("{DEADLINE_PREFIX}0,\"method\":\"hello\"}}\n"),
            format!("{DEADLINE_PREFIX}0}}\n"),
            format!(
                "{DEADLINE_PREFIX}{},\"method\":\"hello\"}}\n",
                now_ns.saturating_sub(1)
            ),
        ] {
            assert_eq!(parse_request_line(&expired, max_timeout), Ok(None));
        }

        for invalid in [
            format!("{DEADLINE_PREFIX}\"bad\",\"method\":\"hello\"}}\n"),
            format!("{DEADLINE_PREFIX}-1,\"method\":\"hello\"}}\n"),
            format!("{DEADLINE_PREFIX}1.5,\"method\":\"hello\"}}\n"),
            format!("{DEADLINE_PREFIX}true,\"method\":\"hello\"}}\n"),
            format!("{DEADLINE_PREFIX}null,\"method\":\"hello\"}}\n"),
        ] {
            assert_eq!(
                parse_request_line(&invalid, max_timeout),
                Err("Invalid request deadline"),
                "{invalid}"
            );
        }

        let duplicate =
            format!("{DEADLINE_PREFIX}100,\"{DEADLINE_FIELD}\":200,\"method\":\"hello\"}}\n");
        assert_eq!(
            parse_request_line(&duplicate, max_timeout),
            Err("Invalid JSON request")
        );
    }

    #[test]
    fn parse_request_line_enforces_exact_body_limit_plus_actual_canonical_prefix() {
        let max_timeout = Duration::from_secs(5);
        let max_body = padded_body(MAX_REQUEST_BYTES);
        let tail = &max_body[1..];
        let future_20 = format!("{:020}", u64::MAX);
        assert_eq!(future_20.len(), 20);

        assert!(parse_request_line(&format!("{max_body}\n"), max_timeout).is_ok());
        assert_eq!(
            parse_request_line(
                &format!("{}\n", padded_body(MAX_REQUEST_BYTES + 1)),
                max_timeout
            ),
            Err("Request is too large")
        );

        let exact_with_prefix = format!("{DEADLINE_PREFIX}{future_20},{tail}\n");
        assert_eq!(
            exact_with_prefix.len(),
            MAX_REQUEST_BYTES + MAX_DEADLINE_PREFIX_BYTES
        );
        assert!(
            parse_request_line(&exact_with_prefix, max_timeout)
                .unwrap()
                .is_some()
        );

        let over_with_prefix = format!(
            "{DEADLINE_PREFIX}{future_20},{}\n",
            &padded_body(MAX_REQUEST_BYTES + 1)[1..]
        );
        assert_eq!(
            parse_request_line(&over_with_prefix, max_timeout),
            Err("Request is too large")
        );

        // A shorter canonical deadline only grants its actual prefix length, not the 20-digit max.
        let padded_for_short = format!(
            "{DEADLINE_PREFIX}100,{}\n",
            &padded_body(MAX_REQUEST_BYTES + 1)[1..]
        );
        assert!(padded_for_short.len() < MAX_REQUEST_BYTES + MAX_DEADLINE_PREFIX_BYTES);
        assert_eq!(
            parse_request_line(&padded_for_short, max_timeout),
            Err("Request is too large")
        );

        for non_canonical in [
            format!("{DEADLINE_PREFIX}01,{tail}\n"),
            format!("{DEADLINE_PREFIX} 1,{tail}\n"),
            format!("{DEADLINE_PREFIX}1 ,{tail}\n"),
            format!("{DEADLINE_PREFIX}111111111111111111111,{tail}\n"),
            format!("{DEADLINE_PREFIX}99999999999999999999,{tail}\n"),
            format!(
                "{{\"{}\":\"{future_20}\",\"{DEADLINE_FIELD}\":{future_20}}}\n",
                "p".repeat(MAX_REQUEST_BYTES - 50)
            ),
        ] {
            assert_eq!(
                parse_request_line(&non_canonical, max_timeout),
                Err("Request is too large"),
                "len={}",
                non_canonical.len()
            );
        }
    }
}
