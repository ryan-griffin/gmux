//! Saved destinations and direct execution calls. Opening this catalog starts no daemon.
use crate::{ipc, network};
use anyhow::Context as _;
use gmux_platform::unix::{ipc::RequestContext, storage};
use gmux_protocol::model::{DaemonId, Machine, MachineKind};
use gmux_protocol::network::Authentication;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const MAX_REMOTES: usize = 32;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Remote {
    pub name: String,
    #[serde(deserialize_with = "deserialize_address")]
    pub address: String,
    pub authentication: Authentication,
    pub daemon: DaemonId,
    pub machine_kind: MachineKind,
}

fn deserialize_address<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<String, D::Error> {
    let address = String::deserialize(deserializer)?;
    Ok(gmux_protocol::network::with_default_port(&address).into_owned())
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Catalog {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_name: Option<String>,
    pub remotes: Vec<Remote>,
}
impl Catalog {
    pub fn load() -> anyhow::Result<Self> {
        storage::load("connections.json")
    }
    pub fn local_name(&self) -> &str {
        self.local_name
            .as_deref()
            .unwrap_or(gmux_platform::unix::machine::hostname())
    }
    /// Whether a name selects this computer. The local display name can start to match
    /// a saved remote when the hostname changes, so that name then selects neither.
    pub fn is_local(&self, name: &str) -> anyhow::Result<bool> {
        if name == "local" {
            return Ok(true);
        }
        let local = name == self.local_name();
        anyhow::ensure!(
            !local || !self.remotes.iter().any(|r| r.name == name),
            "Connection name {name} matches both this computer and a saved remote. Use --connection local for this computer. To select the remote, first rename this computer's entry with gmux connection edit local --name NEW_NAME"
        );
        Ok(local)
    }
    /// Resolve a user's selector. `local` works even when the saved catalog is unreadable.
    pub fn selects_local(name: &str) -> anyhow::Result<bool> {
        Ok(name == "local" || Self::load()?.is_local(name)?)
    }
    pub fn connections(&self) -> Vec<Machine> {
        self.remotes
            .iter()
            .map(|r| Machine {
                name: r.name.clone(),
                daemon: r.daemon,
                machine_kind: r.machine_kind,
            })
            .collect()
    }
    pub fn remote(&self, name: &str, expected: Option<DaemonId>) -> anyhow::Result<&Remote> {
        let remote = self
            .remotes
            .iter()
            .find(|r| r.name == name)
            .with_context(|| format!("Connection {name} does not exist"))?;
        anyhow::ensure!(
            expected.is_none_or(|id| id == remote.daemon),
            "Remote connection identity changed"
        );
        Ok(remote)
    }
    fn name_taken(&self, name: &str) -> bool {
        name == "local" || name == self.local_name() || self.remotes.iter().any(|r| r.name == name)
    }
    fn edit<T>(operation: impl FnOnce(&mut Self) -> anyhow::Result<T>) -> anyhow::Result<T> {
        Self::edit_prepared(operation, || Ok(()))
    }
    fn edit_prepared<T>(
        operation: impl FnOnce(&mut Self) -> anyhow::Result<T>,
        before_publish: impl FnOnce() -> anyhow::Result<()>,
    ) -> anyhow::Result<T> {
        storage::with_state_lock("connections.json", |path| {
            let mut catalog: Self = storage::load_at(path)?;
            let output = operation(&mut catalog)?;
            storage::save_prepared_locked_at(path, &catalog, before_publish)?;
            Ok(output)
        })
    }
}
/// Client-owned configuration and local daemon lifecycle operations.
#[derive(Deserialize)]
#[serde(tag = "method", rename_all = "kebab-case", deny_unknown_fields)]
pub enum ConfigurationRequest {
    ConnectionList,
    RemoteAccessGet,
    RemoteAccessSet {
        remote_access: gmux_protocol::network::RemoteAccessChanges,
    },
    ConnectionAdd {
        name: Option<String>,
        address: String,
        authentication: Authentication,
    },
    /// Omitted fields keep their saved values.
    ConnectionEdit {
        connection: String,
        daemon: Option<DaemonId>,
        #[serde(default, deserialize_with = "optional_name")]
        name: Option<Option<String>>,
        address: Option<String>,
        authentication: Option<Authentication>,
        remote_access: Option<gmux_protocol::network::RemoteAccessChanges>,
    },
    ConnectionRemove {
        connection: String,
        daemon: Option<DaemonId>,
    },
    LocalDaemonStart,
    LocalDaemonStop {
        /// Keep the daemon running, and reply with `ok` false, if any pane is busy.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        if_idle: bool,
    },
}

// JSON forwarding exists only at the CLI/RPC boundary, never in typed work queues.
#[derive(Deserialize)]
#[serde(tag = "method", deny_unknown_fields)]
enum ForwardRequest {
    #[serde(rename = "_connection-call")]
    ConnectionCall {
        connection: String,
        daemon: Option<DaemonId>,
        request: Value,
    },
}

fn optional_name<'de, D: serde::Deserializer<'de>>(
    de: D,
) -> Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(de).map(Some)
}
/// Decode a configuration request without dropping a destination it cannot honor.
/// Serde ignores extra fields on requests that have none of their own.
fn configuration_request(body: Value) -> anyhow::Result<ConfigurationRequest> {
    if !matches!(
        body["method"].as_str(),
        Some("connection-edit" | "connection-remove")
    ) {
        anyhow::ensure!(
            body.get("connection").is_none(),
            "{} manages this computer's own configuration; omit connection",
            body["method"].as_str().unwrap_or("This request")
        );
        gmux_protocol::control::reject_destination(&body)?;
    }
    Ok(serde_json::from_value(body)?)
}
pub fn handles(method: &str) -> bool {
    matches!(
        method,
        "connection-list"
            | "connection-add"
            | "connection-edit"
            | "connection-remove"
            | "remote-access-get"
            | "remote-access-set"
            | "local-daemon-start"
            | "local-daemon-stop"
            | "_connection-call"
    )
}
fn validate_name(name: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !name.is_empty()
            && name.len() <= 64
            && name
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.')),
        "Connection name must contain 1 to 64 letters, digits, dots, hyphens, or underscores"
    );
    Ok(())
}
fn validate_address(address: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !address.is_empty() && address.len() <= 255,
        "Invalid connection address"
    );
    Ok(())
}
/// Resolve client configuration locally and send execution requests directly to their destination.
pub fn call(body: impl Serialize) -> anyhow::Result<Value> {
    call_at(&ipc::Endpoint::local(), serde_json::to_value(body)?, None)
}
/// A routed reply retains execution types until an external JSON boundary.
pub enum Reply {
    Execution(gmux_protocol::control::ExecutionReply),
    Configuration(Value),
}
impl Reply {
    pub fn into_value(self) -> anyhow::Result<Value> {
        Ok(match self {
            Self::Execution(reply) => serde_json::to_value(reply)?,
            Self::Configuration(value) => value,
        })
    }
}
/// Async routing keeps execution I/O off the bounded filesystem workers.
pub async fn request_at_async(
    mut endpoint: ipc::Endpoint,
    mut body: Value,
    cancellation: Option<gmux_platform::unix::ipc::Cancellation>,
) -> anyhow::Result<Reply> {
    loop {
        let method = body["method"].as_str().unwrap_or("");
        if method == "_connection-call" {
            let ForwardRequest::ConnectionCall {
                connection,
                daemon,
                request,
            } = serde_json::from_value(body)?;
            endpoint = ipc::Endpoint::remote(connection, daemon);
            body = request;
        } else if handles(method) {
            return request_async(
                configuration_request(body)?,
                RequestContext::from_cancellation(cancellation.as_ref()),
            )
            .await;
        } else {
            let context = RequestContext::from_cancellation(cancellation.as_ref());
            if method == "_hello" {
                return endpoint
                    .call_async(body, &context)
                    .await
                    .map(Reply::Configuration);
            }
            return endpoint
                .execute_control_async(body, &context)
                .await
                .map(Reply::Execution);
        }
    }
}
/// Dispatch an already decoded configuration request. Execution callers use Endpoint directly.
pub async fn request_async(
    request: ConfigurationRequest,
    context: RequestContext,
) -> anyhow::Result<Reply> {
    match request {
        ConfigurationRequest::LocalDaemonStart => {
            let cancellation = context.cancellation;
            crate::local::ensure_daemon(cancellation.as_ref()).await?;
            let mut state = ipc::Endpoint::local()
                .call_async(
                    json!({"method":"remote-access-get"}),
                    &RequestContext::from_cancellation(cancellation.as_ref()),
                )
                .await?;
            let catalog = crate::runtime::blocking(Catalog::load).await?;
            state["local"]["name"] = json!(catalog.local_name());
            if let Some(cancellation) = &cancellation {
                cancellation.check()?;
            }
            Ok(Reply::Configuration(state))
        }
        ConfigurationRequest::LocalDaemonStop { if_idle } => {
            let stopped = crate::local::stop_if_running(
                &gmux_platform::unix::ipc::socket_path(),
                if_idle,
                &context,
            )
            .await?;
            Ok(Reply::Execution(match stopped {
                Some(reply) => gmux_protocol::control::ExecutionReply::Stopped(reply),
                None => gmux_protocol::control::ExecutionReply::Done(
                    gmux_protocol::control::Acknowledgement { ok: true },
                ),
            }))
        }
        request => {
            crate::runtime::blocking(move || configure(request, context.cancellation.as_ref()))
                .await
                .map(Reply::Configuration)
        }
    }
}

pub async fn call_at_async(
    endpoint: ipc::Endpoint,
    body: Value,
    cancellation: Option<gmux_platform::unix::ipc::Cancellation>,
) -> anyhow::Result<Value> {
    request_at_async(endpoint, body, cancellation)
        .await?
        .into_value()
}

pub fn call_at(
    endpoint: &ipc::Endpoint,
    body: Value,
    cancellation: Option<&gmux_platform::unix::ipc::Cancellation>,
) -> anyhow::Result<Value> {
    if matches!(
        body["method"].as_str(),
        Some("local-daemon-start" | "local-daemon-stop")
    ) {
        crate::runtime::block_on(call_at_async(endpoint.clone(), body, cancellation.cloned()))
    } else {
        call_configuration(endpoint, body, cancellation)
    }
}

fn call_configuration(
    endpoint: &ipc::Endpoint,
    body: Value,
    cancellation: Option<&gmux_platform::unix::ipc::Cancellation>,
) -> anyhow::Result<Value> {
    let call = |endpoint: &ipc::Endpoint, request: Value| match cancellation {
        Some(c) => endpoint.call_cancellable(request, c),
        None => endpoint.call(request),
    };
    if body["method"] == "_connection-call" {
        let ForwardRequest::ConnectionCall {
            connection,
            daemon,
            request,
        } = serde_json::from_value(body)?;
        return call(&ipc::Endpoint::remote(connection, daemon), request);
    }
    if !handles(body["method"].as_str().unwrap_or("")) {
        return call(endpoint, body);
    }
    if let Some(c) = cancellation {
        c.check()?;
    }
    configure(configuration_request(body)?, cancellation)
}
fn configure(
    request: ConfigurationRequest,
    cancellation: Option<&gmux_platform::unix::ipc::Cancellation>,
) -> anyhow::Result<Value> {
    if let Some(c) = cancellation {
        c.check()?;
    }
    let result = match request {
        ConfigurationRequest::ConnectionList => {
            let catalog = Catalog::load()?;
            let mut result = remote_access_status(cancellation)?;
            result["local"]["name"] = json!(catalog.local_name());
            result["hostname"] = json!(gmux_platform::unix::machine::hostname());
            result["remotes"] = json!(catalog.remotes);
            result
        }
        ConfigurationRequest::RemoteAccessGet => remote_access_status(cancellation)?,
        ConfigurationRequest::RemoteAccessSet { remote_access } => {
            json!({"remote_access":set_remote_access(remote_access, cancellation)?})
        }
        ConfigurationRequest::LocalDaemonStart | ConfigurationRequest::LocalDaemonStop { .. } => {
            unreachable!("Local lifecycle requests are routed asynchronously")
        }
        ConfigurationRequest::ConnectionAdd {
            name,
            address,
            authentication,
        } => {
            let address = gmux_protocol::network::with_default_port(&address).into_owned();
            validate_address(&address)?;
            if let Some(name) = &name {
                validate_name(name)?;
            }
            let client = network::Client::connect_cancellable(
                &address,
                &network::credentials(&authentication)?,
                None,
                cancellation,
            )?;
            // An optional existing identity detects self without consulting a running
            // local server. Remote-only clients never allocate a local identity.
            check_not_local(
                client.daemon,
                &storage::config_dir().join(storage::DAEMON_IDENTITY_FILE),
            )?;
            if let Some(c) = cancellation {
                c.check()?;
            }
            Catalog::edit(|catalog| {
                anyhow::ensure!(
                    catalog.remotes.len() < MAX_REMOTES,
                    "Up to {MAX_REMOTES} remote connections can be configured"
                );
                anyhow::ensure!(
                    !catalog.remotes.iter().any(|r| r.daemon == client.daemon),
                    "Connection is already configured"
                );
                let name = if let Some(name) = name {
                    name
                } else {
                    let base = client
                        .hostname
                        .split('.')
                        .next()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("remote");
                    let base: String = base
                        .chars()
                        .filter(|c| c.is_alphanumeric() || matches!(c, '-' | '_'))
                        .take(48)
                        .collect();
                    let base = if base.is_empty() {
                        "remote".into()
                    } else {
                        base
                    };
                    let mut candidate = base.clone();
                    let mut suffix = 2;
                    while catalog.name_taken(&candidate) {
                        candidate = format!("{base}-{suffix}");
                        suffix += 1;
                    }
                    candidate
                };
                validate_name(&name)?;
                anyhow::ensure!(
                    !catalog.name_taken(&name),
                    "Connection name is already in use"
                );
                catalog.remotes.push(Remote {
                    name: name.clone(),
                    address,
                    authentication,
                    daemon: client.daemon,
                    machine_kind: client.machine_kind,
                });
                Ok(json!({"name":name,"daemon":client.daemon}))
            })?
        }
        ConfigurationRequest::ConnectionEdit {
            connection,
            daemon,
            name,
            address,
            authentication,
            remote_access,
        } => {
            // An editor pins the daemon, which finds a connection renamed since it opened
            // and tells a remote apart from this computer when they share a name.
            let pinned = match daemon {
                Some(daemon) if connection != "local" => Catalog::load()?
                    .remotes
                    .into_iter()
                    .find(|r| r.daemon == daemon),
                _ => None,
            };
            if pinned.is_none() && Catalog::selects_local(&connection)? {
                anyhow::ensure!(daemon.is_none(), "Remote connection identity changed");
                anyhow::ensure!(
                    address.is_none() && authentication.is_none(),
                    "Use remote access settings to configure incoming connections to the local daemon"
                );
                let mut result = json!({"ok":true});
                if let Some(name) = name {
                    let name = Catalog::edit_prepared(
                        |catalog| {
                            if let Some(n) = &name {
                                validate_name(n)?;
                            }
                            let effective_name = name
                                .as_deref()
                                .unwrap_or(gmux_platform::unix::machine::hostname());
                            anyhow::ensure!(
                                name.as_deref() != Some("local")
                                    && !catalog.remotes.iter().any(|r| r.name == effective_name),
                                "Connection name is already in use"
                            );
                            catalog.local_name = name
                                .filter(|name| name != gmux_platform::unix::machine::hostname());
                            Ok(catalog.local_name().to_owned())
                        },
                        || {
                            // Both inputs and the catalog's file write are prepared
                            // before changing the daemon; publish the name last.
                            if let Some(changes) = remote_access {
                                result["remote_access"] = set_remote_access(changes, cancellation)?;
                            }
                            Ok(())
                        },
                    )?;
                    result["name"] = json!(name);
                } else if let Some(changes) = remote_access {
                    result["remote_access"] = set_remote_access(changes, cancellation)?;
                }
                result
            } else {
                anyhow::ensure!(
                    remote_access.is_none(),
                    "Remote access settings belong to the local connection"
                );
                let original = match pinned {
                    Some(remote) => remote,
                    None => Catalog::load()?.remote(&connection, daemon)?.clone(),
                };
                let name = name
                    .map(|name| {
                        name.context("Only the local connection can use this computer's hostname")
                    })
                    .transpose()?;
                if let Some(name) = &name {
                    validate_name(name)?;
                }
                let mut remote = original.clone();
                if let Some(a) = address {
                    remote.address = gmux_protocol::network::with_default_port(&a).into_owned();
                }
                if let Some(a) = authentication {
                    remote.authentication = a;
                }
                validate_address(&remote.address)?;
                let reconnect = remote.address != original.address
                    || remote.authentication != original.authentication;
                if reconnect {
                    let client = network::Client::connect_cancellable(
                        &remote.address,
                        &crate::network::credentials(&remote.authentication)?,
                        Some(remote.daemon),
                        cancellation,
                    )?;
                    remote.machine_kind = client.machine_kind;
                }
                if let Some(c) = cancellation {
                    c.check()?;
                }
                Catalog::edit(|catalog| {
                    if let Some(name) = &name {
                        anyhow::ensure!(
                            name != "local"
                                && name != catalog.local_name()
                                && !catalog
                                    .remotes
                                    .iter()
                                    .any(|r| r.daemon != original.daemon && r.name == *name),
                            "Connection name is already in use"
                        );
                    }
                    let saved = catalog
                        .remotes
                        .iter_mut()
                        .find(|r| r.daemon == original.daemon)
                        .context("Connection was removed while editing")?;
                    if let Some(name) = name {
                        saved.name = name;
                    }
                    if reconnect {
                        // The address and authentication were only checked together.
                        anyhow::ensure!(
                            saved.address == original.address
                                && saved.authentication == original.authentication,
                            "Connection changed while it was being checked. Try again"
                        );
                        saved.address = remote.address;
                        saved.authentication = remote.authentication;
                        saved.machine_kind = remote.machine_kind;
                    }
                    Ok(json!({"name":saved.name,"daemon":saved.daemon}))
                })?
            }
        }
        ConfigurationRequest::ConnectionRemove { connection, daemon } => {
            Catalog::edit(|catalog| {
                anyhow::ensure!(
                    !catalog.is_local(&connection)?,
                    "The local connection cannot be removed"
                );
                let daemon = catalog.remote(&connection, daemon)?.daemon;
                catalog.remotes.retain(|r| r.daemon != daemon);
                Ok(json!({"ok":true,"daemon":daemon}))
            })?
        }
    };
    if let Some(c) = cancellation {
        c.check()?;
    }
    Ok(result)
}

fn remote_access_status(
    cancellation: Option<&gmux_platform::unix::ipc::Cancellation>,
) -> anyhow::Result<Value> {
    let current = gmux_platform::unix::ipc::call_if_running(
        &gmux_platform::unix::ipc::socket_path(),
        json!({"method":"remote-access-get"}),
        cancellation,
    )?;
    let running = current.is_some();
    let mut result = match current {
        Some(value) => value,
        None => json!({
            "remote_access":storage::load::<gmux_protocol::network::RemoteAccess>("remote-access.json")?,
            "bound_address":null,"remote_access_error":null,
            "local":{"name":gmux_platform::unix::machine::hostname(),"machine_kind":gmux_platform::unix::machine::machine_kind(),"daemon":null}
        }),
    };
    result["running"] = json!(running);
    Ok(result)
}

/// Merge the changes where saves are serialized: in the daemon, or under its
/// state lock while it is stopped. Returns the saved configuration.
fn set_remote_access(
    changes: gmux_protocol::network::RemoteAccessChanges,
    cancellation: Option<&gmux_platform::unix::ipc::Cancellation>,
) -> anyhow::Result<Value> {
    if let Some(mut reply) = gmux_platform::unix::ipc::call_if_running(
        &gmux_platform::unix::ipc::socket_path(),
        json!({"method":"remote-access-set","remote_access":changes}),
        cancellation,
    )? {
        if let Some(current) = reply.get_mut("conflict") {
            let current = serde_json::from_value(current.take())?;
            return Err(gmux_protocol::network::RemoteAccessConflict { current }.into());
        }
        return Ok(reply["remote_access"].take());
    }
    storage::with_state_lock("remote-access.json", |path| {
        let directory = storage::config_dir();
        let state = storage::try_lock_daemon_state(&directory)?.context(
            "The daemon state is in use. Check GMUX_SOCKET before changing remote access.",
        )?;
        // Save through the locked directory unless a symlink leads elsewhere.
        let path = if path == directory.join("remote-access.json") {
            state.path().join("remote-access.json")
        } else {
            path.to_owned()
        };
        let check_only = changes.is_empty();
        let config = changes.merge(&storage::load_at(&path)?)?;
        if !check_only {
            if config.enabled {
                gmux_platform::unix::network::token(&config.authentication)?;
            }
            storage::save_locked_at(&path, &config)?;
        }
        Ok(serde_json::to_value(config)?)
    })
}

fn check_not_local(remote: DaemonId, identity_path: &std::path::Path) -> anyhow::Result<()> {
    if let Some(local) = storage::load_daemon_identity_at(identity_path)? {
        anyhow::ensure!(
            local.daemon != remote,
            "This address belongs to the local connection"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn self_detection_handles_missing_valid_and_non_regular_identity_files() {
        let dir = std::env::temp_dir().join(format!(
            "gmux-client-id-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join(storage::DAEMON_IDENTITY_FILE);
        let local = gmux_platform::unix::identity::daemon_id().unwrap();
        let remote = gmux_platform::unix::identity::daemon_id().unwrap();

        // Missing identity allows remote-only clients.
        check_not_local(remote, &path).unwrap();

        // Valid regular file distinguishes local self from remote daemons.
        let valid = serde_json::to_vec(&storage::DaemonIdentity {
            daemon: local,
            reserved_through: 64,
        })
        .unwrap();
        std::fs::write(&path, &valid).unwrap();
        assert!(check_not_local(local, &path).is_err());
        check_not_local(remote, &path).unwrap();

        // Corrupt, null, and out-of-range files fail without modifying the file.
        for invalid in [
            "null".to_owned(),
            "{broken".to_owned(),
            format!("{{\"daemon\":\"{local}\"}}"),
            format!(
                "{{\"daemon\":\"{local}\",\"reserved_through\":{}}}",
                u64::MAX
            ),
            format!("{{\"daemon\":\"{local}\",\"reserved_through\":1,\"extra\":true}}"),
        ] {
            std::fs::write(&path, &invalid).unwrap();
            assert!(check_not_local(remote, &path).is_err(), "{invalid}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), invalid);
        }

        // Valid and broken symlinks fail without following them.
        let target = dir.join("target.json");
        std::fs::write(&target, &valid).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(check_not_local(remote, &path).is_err());
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(dir.join("missing.json"), &path).unwrap();
        assert!(check_not_local(remote, &path).is_err());
        std::fs::remove_file(&path).unwrap();

        // Directory and FIFO fail immediately without blocking.
        std::fs::create_dir(&path).unwrap();
        assert!(check_not_local(remote, &path).is_err());
        std::fs::remove_dir(&path).unwrap();
        let c_path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        assert!(check_not_local(remote, &path).is_err());

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_name_shared_by_this_computer_and_a_remote_selects_neither() {
        let hostname = gmux_platform::unix::machine::hostname();
        let mut catalog = Catalog {
            local_name: Some("desktop".into()),
            remotes: vec![Remote {
                name: hostname.into(),
                address: "server.example:7331".into(),
                authentication: Authentication::None,
                daemon: gmux_platform::unix::identity::daemon_id().unwrap(),
                machine_kind: MachineKind::Unknown,
            }],
        };
        assert!(catalog.is_local("desktop").unwrap());
        assert!(!catalog.is_local(hostname).unwrap());
        // Without a saved alias, the local entry takes the hostname.
        catalog.local_name = None;
        let error = catalog.is_local(hostname).unwrap_err().to_string();
        assert!(error.contains("--connection local"), "{error}");
        assert!(catalog.is_local("local").unwrap());
    }

    #[test]
    fn saved_remote_addresses_include_ports_and_preserve_hostnames() {
        let daemon = gmux_platform::unix::identity::daemon_id().unwrap();
        for (input, expected) in [
            ("server.example", "server.example:7331"),
            ("127.0.0.1", "127.0.0.1:7331"),
            ("::1", "[::1]:7331"),
            ("[::1]", "[::1]:7331"),
            ("fe80::1%3", "[fe80::1%3]:7331"),
            ("::7331", "[::7331]:7331"),
            ("server.example:8400", "server.example:8400"),
            ("127.0.0.1:8400", "127.0.0.1:8400"),
            ("[::1]:8400", "[::1]:8400"),
        ] {
            let remote: Remote = serde_json::from_value(json!({
                "name":"server", "address":input, "authentication":{"mode":"none"},
                "daemon":daemon, "machine_kind":"unknown"
            }))
            .unwrap();
            assert_eq!(remote.address, expected);
            assert_eq!(serde_json::to_value(remote).unwrap()["address"], expected);
        }
    }
}
