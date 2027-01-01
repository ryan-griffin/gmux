//! Route client actions to the client-owned socket, independently of the daemon.
use super::control::Request;
use anyhow::Context as _;
use gmux_client::ipc;
use serde_json::Value;

fn client_request(body: &Value) -> anyhow::Result<Option<Request>> {
    // The daemon serves these, so its error is the useful one.
    let daemon_serves = matches!(
        body["method"].as_str(),
        Some("stop" | "scrollback" | "state" | "busy" | "copy" | "wait" | "_copy")
    );
    match Request::decode(body.clone()) {
        Ok(request) => Ok(Some(request)),
        Err(error) => {
            // Destination selectors belong to this client, not to the strict daemon
            // request. Validate execution fields without them; `call` checks them.
            let mut execution = body.clone();
            if let Some(fields) = execution.as_object_mut() {
                fields.remove("connection");
                fields.remove("window");
                fields.remove("daemon");
            }
            match gmux_protocol::control::Request::decode(execution) {
                Ok(_) => Ok(None),
                Err(daemon_error) if daemon_serves => Err(daemon_error),
                Err(_) => Err(error),
            }
        }
    }
}

pub fn call(body: impl serde::Serialize) -> anyhow::Result<Value> {
    let mut body = serde_json::to_value(body)?;
    let method = body["method"].as_str().unwrap_or("").to_owned();
    // Configuration requests own their connection field. It is not an
    // execution selector and must reach the configuration handler intact.
    if gmux_client::connections::handles(&method) {
        return gmux_client::connections::call(body);
    }
    let decoded = client_request(&body)?;
    let client = decoded.as_ref().is_some_and(Request::uses_ui);
    let path = gmux_platform::unix::ipc::companion_path(".ui");
    if client && let Some(reply) = gmux_platform::unix::ipc::call_if_running(&path, &body, None)? {
        return Ok(reply);
    }
    if let Some(message) = decoded.as_ref().and_then(Request::ui_requirement) {
        anyhow::bail!(message);
    }
    let mut endpoint = ipc::Endpoint::local();
    if let Some(connection) = body
        .as_object_mut()
        .and_then(|body| body.remove("connection"))
    {
        let name = connection.as_str().context("Invalid connection name")?;
        if name != "local" {
            endpoint = ipc::Endpoint::remote(name.to_owned(), None);
        }
    }
    // The window decides which daemon its numeric IDs belong to, so the request
    // cannot continue to a daemon without it.
    anyhow::ensure!(
        body.get("window").is_none(),
        if client {
            "The window does not exist because the GTK app is not running"
        } else {
            "This request goes directly to a daemon; omit window"
        }
    );
    if method == "new" {
        let Some(Request::Layout(mut command)) = decoded else {
            anyhow::bail!("Invalid new tab request");
        };
        command.resolve_directory(endpoint.is_local())?;
        body = serde_json::to_value(
            command
                .into_execution()
                .map_err(|_| anyhow::anyhow!("Command requires a running GTK app"))?,
        )?;
    }
    endpoint.call(body)
}

/// Workspaces of the active window. They belong to GTK, so there is no daemon fallback.
pub fn workspaces() -> anyhow::Result<Value> {
    use gmux_platform::unix::ipc::{call_if_running, companion_path};
    let mut list = call_if_running(
        &companion_path(".ui"),
        serde_json::json!({"method":"list"}),
        None,
    )?
    .context("Workspaces require a running GTK app")?;
    Ok(serde_json::json!({"workspaces":list["workspaces"].take()}))
}

/// The daemon that a numeric pane ID belongs to when no connection is named: the active
/// window's default, or this computer's if GTK is closed.
pub fn default_endpoint() -> anyhow::Result<ipc::Endpoint> {
    use gmux_client::connections::Catalog;
    use gmux_platform::unix::ipc::{call_if_running, companion_path};
    let list = serde_json::json!({"method":"list"});
    let Some(list) = call_if_running(&companion_path(".ui"), list, None)? else {
        return Ok(ipc::Endpoint::local());
    };
    let daemon = serde_json::from_value(list["daemon"].clone())
        .context("The window has no default connection; use --connection")?;
    let remotes = Catalog::load()?.connections();
    if let Some(remote) = remotes.into_iter().find(|remote| remote.daemon == daemon) {
        return Ok(ipc::Endpoint::remote(remote.name, Some(daemon)));
    }
    // The window can still show a remote whose connection is gone from the catalog.
    // Pane IDs repeat across daemons, so do not take it for this computer.
    let local = ipc::Endpoint::local();
    let unknown = "The window's default connection is neither saved nor the running \
        local daemon; use --connection";
    let hello = local
        .call(serde_json::json!({"method":"_hello"}))
        .context(unknown)?;
    anyhow::ensure!(hello["daemon"] == list["daemon"], unknown);
    Ok(local)
}

/// Inspect a pane on this computer as the active window shows it, or through the
/// daemon if GTK is closed or the window does not have the pane.
pub fn inspect_local(body: Value) -> anyhow::Result<Value> {
    use gmux_platform::unix::ipc::{RequestTimeout, call_if_running, companion_path};
    let mut selected = body.clone();
    selected["connection"] = "local".into();
    match call_if_running(&companion_path(".ui"), selected, None) {
        Ok(Some(reply)) => Ok(reply),
        // The window may be showing the pane, so do not guess its view.
        Err(error) if error.is::<RequestTimeout>() => Err(error),
        // The daemon also has panes that the window does not. Its reply is final.
        Ok(None) | Err(_) => ipc::Endpoint::local().call(body),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn malformed_client_requests_fail_before_daemon_fallback() {
        for body in [
            json!({"method":"send", "text":false}),
            json!({"method":"split", "pane":"invalid"}),
            json!({"method":"resize", "width":false, "height":600}),
        ] {
            assert!(client_request(&body).is_err());
        }
        assert!(client_request(&json!({"method":"stop"})).unwrap().is_none());
        for (body, field) in [
            (json!({"method":"stop", "if_idle":true}), "if_idle"),
            (json!({"method":"scrollback", "max_byts":1}), "max_byts"),
        ] {
            let error = client_request(&body).err().unwrap().to_string();
            assert!(error.contains(field), "{error}");
        }
        assert!(
            client_request(&json!({"method":"scrollback", "connection":"server", "max_bytes":0}))
                .unwrap()
                .is_none()
        );
        assert!(client_request(&json!({"method":"scrollback", "connection":"server", "max_bytes":0, "max_lines":null})).is_err());
        assert!(
            client_request(&json!({"method":"scrollback", "connection":"server", "unknown":true}))
                .is_err()
        );
        assert!(
            client_request(&json!({"method":"read"}))
                .unwrap()
                .is_some_and(|request| request.uses_ui())
        );
    }
}
