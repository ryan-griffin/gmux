//! Network handshake values, limits, and bounded JSON framing.
use crate::model::DaemonId;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    borrow::Cow,
    io::{BufRead, Read, Write},
    net::{AddrParseError, Ipv6Addr, SocketAddr},
    path::PathBuf,
    time::Duration,
};
pub const DEFAULT_PORT: u16 = 7331;
pub const TIMEOUT: Duration = Duration::from_secs(5);
pub const CONTROL_TIMEOUT: Duration = TIMEOUT.saturating_add(TIMEOUT);
pub const MAX_HANDSHAKE: usize = 4096;
/// A home directory of up to 4095 bytes can expand sixfold in JSON.
pub const MAX_HANDSHAKE_REPLY: usize = 32 * 1024;
pub const MAX_REQUEST: usize = 1024 * 1024;
pub const MAX_REPLY: usize = 16 * 1024 * 1024;

/// Supply the default port without resolving hostnames on the caller's thread.
pub fn with_default_port(address: &str) -> Cow<'_, str> {
    if !address.contains(':') || address.ends_with(']') {
        format!("{address}:{DEFAULT_PORT}").into()
    } else if address
        .split_once('%')
        .map_or(address, |(ip, _)| ip)
        .parse::<Ipv6Addr>()
        .is_ok()
    {
        format!("[{address}]:{DEFAULT_PORT}").into()
    } else {
        address.into()
    }
}

/// Parse a listening IP address, using the default port when omitted.
pub fn parse_listen_address(address: &str) -> Result<SocketAddr, AddrParseError> {
    with_default_port(address).parse()
}

fn deserialize_listen_address<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<SocketAddr, D::Error> {
    let address = String::deserialize(deserializer)?;
    parse_listen_address(&address).map_err(serde::de::Error::custom)
}

fn deserialize_listen_address_change<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<SocketAddr>, D::Error> {
    deserialize_listen_address(deserializer).map(Some)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Authentication {
    None {},
    Token {
        #[serde(with = "crate::directory")]
        file: PathBuf,
    },
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteAccess {
    pub enabled: bool,
    #[serde(deserialize_with = "deserialize_listen_address")]
    pub listen_address: SocketAddr,
    pub authentication: Authentication,
}
impl Default for RemoteAccess {
    fn default() -> Self {
        Self {
            enabled: false,
            listen_address: SocketAddr::from(([127, 0, 0, 1], DEFAULT_PORT)),
            authentication: Authentication::None {},
        }
    }
}
/// Edited fields only, so whoever saves them keeps newer values of the others.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RemoteAccessChanges {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_listen_address_change"
    )]
    pub listen_address: Option<SocketAddr>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authentication: Option<Authentication>,
    /// The settings these changes were based on. When set, a result that allows
    /// connections is refused if it would include values its author has not seen.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected: Option<RemoteAccess>,
}
/// Remote access would have been on with settings that differ from the expected ones.
#[derive(Clone, Debug)]
pub struct RemoteAccessConflict {
    pub current: RemoteAccess,
}
impl std::fmt::Display for RemoteAccessConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let current = &self.current;
        write!(
            f,
            "Remote access settings were changed elsewhere, so nothing was saved. Remote access is now {}, with listening address {} and ",
            if current.enabled { "on" } else { "off" },
            current.listen_address
        )?;
        match &current.authentication {
            Authentication::None {} => f.write_str("no authentication"),
            Authentication::Token { file } => write!(f, "token file {}", file.display()),
        }
    }
}
impl std::error::Error for RemoteAccessConflict {}
impl RemoteAccessChanges {
    pub fn is_empty(&self) -> bool {
        self.enabled.is_none() && self.listen_address.is_none() && self.authentication.is_none()
    }
    /// Combine the changes with the settings saved now. Call this where saves are serialized.
    pub fn merge(self, current: &RemoteAccess) -> Result<RemoteAccess, RemoteAccessConflict> {
        if let Some(expected) = &self.expected
            && self.enabled.unwrap_or(current.enabled)
            && (!self.enabled.unwrap_or(expected.enabled)
                || current.listen_address != expected.listen_address
                || current.authentication != expected.authentication)
        {
            return Err(RemoteAccessConflict {
                current: current.clone(),
            });
        }
        let mut config = current.clone();
        self.apply(&mut config);
        Ok(config)
    }
    pub fn apply(self, config: &mut RemoteAccess) {
        if let Some(enabled) = self.enabled {
            config.enabled = enabled;
        }
        if let Some(address) = self.listen_address {
            config.listen_address = address;
        }
        if let Some(authentication) = self.authentication {
            config.authentication = authentication;
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Channel {
    Control,
    Stream,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Handshake {
    pub version: u32,
    pub channel: Channel,
    pub token: Option<String>,
    pub daemon: Option<DaemonId>,
    /// Report tab and pane creations on a control connection before they are saved.
    #[serde(default)]
    pub receipts: bool,
}
#[derive(Serialize, Deserialize)]
pub struct ConnectionInfo {
    pub version: u32,
    pub daemon: DaemonId,
    #[serde(with = "crate::directory")]
    pub home_directory: PathBuf,
    pub machine_kind: crate::model::MachineKind,
    pub hostname: String,
}

pub fn read_json(reader: &mut impl BufRead, limit: usize) -> anyhow::Result<Value> {
    let mut bytes = Vec::new();
    reader
        .take(limit as u64 + 1)
        .read_until(b'\n', &mut bytes)?;
    anyhow::ensure!(
        bytes.len() <= limit && bytes.last() == Some(&b'\n'),
        "Invalid or oversized network message"
    );
    Ok(crate::json::parse(&bytes)?)
}
pub fn write_json(writer: &mut impl Write, value: &impl Serialize) -> anyhow::Result<()> {
    // Serialize before writing so JSON fragments do not each need a socket
    // write and deadline update with TCP_NODELAY enabled.
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    writer.write_all(&bytes)?;
    Ok(())
}

pub fn check_error(value: &Value) -> anyhow::Result<()> {
    if let Some(error) = value.get("error") {
        anyhow::bail!("{}", error.as_str().unwrap_or("Connection request failed"));
    }
    Ok(())
}

/// Check the error envelope without allocating JSON trees for successful payloads.
pub fn check_response(bytes: &[u8]) -> anyhow::Result<()> {
    check_response_from(bytes, None)
}

/// Validate any supplied identity, including on otherwise payload-free replies.
pub fn check_response_from(bytes: &[u8], expected: Option<DaemonId>) -> anyhow::Result<()> {
    use serde_json::value::RawValue;
    fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<&'de RawValue>, D::Error> {
        <&RawValue>::deserialize(d).map(Some)
    }
    #[derive(Deserialize)]
    struct Envelope<'a> {
        #[serde(default, borrow, deserialize_with = "present")]
        error: Option<&'a RawValue>,
        #[serde(default, borrow, deserialize_with = "present")]
        daemon: Option<&'a RawValue>,
    }
    let envelope: Envelope<'_> = serde_json::from_slice(bytes)?;
    if let Some(error) = envelope.error {
        let error: Value = serde_json::from_str(error.get())?;
        anyhow::bail!("{}", error.as_str().unwrap_or("Connection request failed"));
    }
    if let (Some(expected), Some(daemon)) = (expected, envelope.daemon) {
        anyhow::ensure!(
            serde_json::from_str::<DaemonId>(daemon.get())? == expected,
            "Remote connection identity changed"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Cursor;
    #[test]
    fn error_envelopes_take_precedence_over_otherwise_valid_payloads() {
        for error in [
            json!("Pane has closed"),
            Value::Null,
            json!(false),
            json!({}),
        ] {
            let value = json!({"error":error,"busy":false});
            let bytes = serde_json::to_vec(&value).unwrap();
            assert_eq!(
                check_response(&bytes).unwrap_err().to_string(),
                check_error(&value).unwrap_err().to_string(),
            );
            assert!(
                crate::control::ExecutionRequest::Busy { panes: vec![] }
                    .decode_reply(&bytes)
                    .is_err()
            );
        }
    }

    #[test]
    fn listener_settings_accept_optional_ports_and_save_the_resolved_port() {
        for (input, expected) in [
            ("127.0.0.1", "127.0.0.1:7331"),
            ("::1", "[::1]:7331"),
            ("[::1]", "[::1]:7331"),
            ("fe80::1%3", "[fe80::1%3]:7331"),
            ("127.0.0.1:0", "127.0.0.1:0"),
            ("127.0.0.1:8400", "127.0.0.1:8400"),
            ("[::1]:8400", "[::1]:8400"),
        ] {
            assert_eq!(parse_listen_address(input).unwrap().to_string(), expected);
            let settings: RemoteAccess = serde_json::from_value(json!({
                "enabled":true,"listen_address":input,"authentication":{"mode":"none"}
            }))
            .unwrap();
            assert_eq!(settings.listen_address.to_string(), expected);
            assert_eq!(
                serde_json::to_value(settings).unwrap()["listen_address"],
                expected
            );
        }
        for input in [
            "",
            "localhost",
            "[::1",
            "127.0.0.1:",
            "[::1]:",
            "127.0.0.1:65536",
        ] {
            assert!(parse_listen_address(input).is_err(), "Accepted {input}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn authentication_token_paths_preserve_non_utf8_bytes() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        let path = OsStr::from_bytes(b"/tmp/token-\xff");
        let auth = Authentication::Token { file: path.into() };
        let encoded = serde_json::to_value(&auth).unwrap();
        assert_eq!(
            encoded,
            json!({"mode":"token","file":{"unix_base64":"L3RtcC90b2tlbi3/"}})
        );
        assert!(serde_json::from_value::<Authentication>(encoded.clone()).unwrap() == auth);
        let text = Authentication::Token {
            file: "/tmp/token".into(),
        };
        assert_eq!(
            serde_json::to_value(&text).unwrap(),
            json!({"mode":"token","file":"/tmp/token"})
        );
        assert!(
            serde_json::from_value::<Authentication>(json!({
                "mode":"token","file":"/tmp/token"
            }))
            .unwrap()
                == text
        );
        // A token file with the wrong mode must not turn authentication off.
        assert!(
            serde_json::from_value::<Authentication>(json!({"mode":"none","file":"/tmp/token"}))
                .is_err()
        );
    }

    #[test]
    fn messages_require_a_newline_and_obey_the_byte_limit() {
        let mut pipelined = Cursor::new(b"{}\n{\"next\":true}\n");
        assert_eq!(read_json(&mut pipelined, 3).unwrap(), json!({}));
        assert_eq!(read_json(&mut pipelined, 14).unwrap(), json!({"next":true}));
        assert!(read_json(&mut Cursor::new(b"{}"), 3).is_err());
        let mut oversized = Cursor::new(vec![b' '; MAX_HANDSHAKE * 2]);
        assert!(read_json(&mut oversized, MAX_HANDSHAKE).is_err());
        assert_eq!(oversized.position(), MAX_HANDSHAKE as u64 + 1);
    }
}
