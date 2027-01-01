mod client;

mod accessible_terminal;
mod activity;
mod app;
mod clipboard;
mod commands;
mod find_field;
mod font;
mod menu;
mod progress;
mod render;
mod renderer;
mod settings;
mod terminal;
mod terminal_canvas;

use crate::client::control::{WindowRequest, layout_method, workspace_method};
use anyhow::Context as _;
type LayoutCommand = crate::client::control::Command<u64, u64>;
use crate::client::model;
use clap::{Parser, Subcommand, parser::ValueSource};
use gmux_client::{
    cli::{
        TerminalCommand, View, WaitCommand, expect_calling_daemon, inherits_target, print_response,
        run_wait,
    },
    ipc,
};
use gmux_protocol::{
    control::{pane_method, target_option},
    directory::Directory,
    theme,
};
use serde::Deserialize as _;
use std::{
    ffi::{OsStr, OsString},
    os::unix::ffi::OsStrExt,
    path::PathBuf,
    process::ExitCode,
};

#[derive(Parser)]
#[command(
    name = "gmux-gtk",
    version,
    about = "GNOME client for persistent local and remote terminals"
)]
struct Cli {
    /// Select a connection by name, or local for this computer.
    #[arg(long, global = true)]
    connection: Option<String>,
    /// Print JSON for scripts. Without it, output is meant for people and may change.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Option<Command>,
    /// Open a new tab in this directory.
    #[arg(long)]
    directory: Option<PathBuf>,
    /// Open another window, inheriting the active window's default connection.
    #[arg(long)]
    new_window: bool,
}
#[derive(Subcommand)]
enum Command {
    /// List tabs, panes, working directories, program status, and progress. Marks unread panes with *.
    ///
    /// With GTK open and no --connection, include all connections in the active window.
    List,
    /// Create a terminal tab.
    ///
    /// With GTK open, use the window's default connection and workspace unless overridden.
    New {
        #[arg(long)]
        name: Option<String>,
        /// Starting directory; remote paths must be absolute or start with ~/.
        #[arg(long)]
        directory: Option<PathBuf>,
        #[arg(long)]
        workspace: Option<u64>,
        /// Program to run instead of the login shell, with its arguments. No shell interprets
        /// them. The pane closes when the program ends.
        #[arg(last = true)]
        command: Vec<OsString>,
    },
    /// Manage the workspaces shown in GTK. Removing one keeps its tabs open.
    ///
    /// Requires a running GTK app. Omit --connection.
    Workspace {
        #[command(subcommand)]
        command: WorkspaceCommand,
    },
    /// Move a tab to a workspace, or remove its assignment when no workspace is supplied.
    Move {
        /// Tab ID; defaults to GMUX_TAB, then the active tab.
        #[arg(short, long, env = "GMUX_TAB")]
        tab: Option<u64>,
        #[arg(long)]
        workspace: Option<u64>,
    },
    #[command(flatten)]
    Terminal(TerminalCommand),
    /// Focus a tab, pane, or workspace in the graphical app.
    ///
    /// Requires a running GTK app. For a workspace, omit --connection.
    #[command(group(clap::ArgGroup::new("target").required(true).args(["tab", "pane", "workspace"])))]
    Focus {
        /// Tab ID on the selected connection.
        #[arg(short, long)]
        tab: Option<u64>,
        /// Workspace ID in the GTK app.
        #[arg(long)]
        workspace: Option<u64>,
        /// Pane ID on the selected connection.
        #[arg(short, long)]
        pane: Option<u64>,
    },
    /// Save a PNG of the application window.
    ///
    /// Requires a running GTK app. Omit --connection.
    Screenshot { path: PathBuf },
    /// Quit the graphical app and stop its connected local daemon.
    ///
    /// Remote terminals keep running. Requires a running GTK app. Omit --connection.
    Quit,
    /// Send a JSON request to the app, or directly to a daemon with --connection, and print the JSON reply.
    Rpc { request: String },
}
impl Command {
    fn view(&self, local: bool) -> View {
        match self {
            Self::Rpc { .. } => View::Json,
            Self::List => View::List {
                home: local.then(gmux_platform::unix::paths::home),
            },
            Self::New { .. } => View::Created(&["tab", "pane"]),
            Self::Workspace {
                command: WorkspaceCommand::List,
            } => View::Workspaces,
            Self::Workspace {
                command: WorkspaceCommand::Add { .. },
            } => View::Created(&["workspace"]),
            Self::Terminal(command) => command.view(),
            Self::Screenshot { path } => View::Saved(path.clone()),
            Self::Workspace { .. } | Self::Move { .. } | Self::Focus { .. } | Self::Quit => {
                View::Quiet
            }
        }
    }
}
#[derive(Subcommand)]
enum WorkspaceCommand {
    /// List workspaces with their IDs and tab counts.
    List,
    /// Add a workspace.
    Add {
        #[arg(long)]
        name: String,
        /// Starting directory on the local connection.
        #[arg(long)]
        directory: Option<PathBuf>,
        /// Starting directory for a connection; repeat for multiple connections.
        #[arg(long, value_name = "CONNECTION=PATH")]
        connection_directory: Vec<OsString>,
    },
    /// Edit a workspace name and starting directories.
    Edit {
        id: u64,
        #[arg(long)]
        name: Option<String>,
        /// Starting directory on the local connection.
        #[arg(long)]
        directory: Option<PathBuf>,
        /// Starting directory for a connection; use CONNECTION=~ to reset to home.
        #[arg(long, value_name = "CONNECTION=PATH")]
        connection_directory: Vec<OsString>,
    },
    /// Remove a workspace and keep its tabs open.
    Remove { id: u64 },
}
fn workspace_directories(
    values: &[OsString],
) -> anyhow::Result<std::collections::BTreeMap<gmux_protocol::model::DaemonId, PathBuf>> {
    let mut directories = std::collections::BTreeMap::new();
    if values.is_empty() {
        return Ok(directories);
    }
    let connections = call(serde_json::json!({"method":"connection-list"}))?;
    let mut choices = connections["remotes"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if let Some(mut local) = connections
        .get("local")
        .filter(|v| v["daemon"].is_string())
        .cloned()
    {
        local["local"] = serde_json::json!(true);
        choices.push(local);
    }
    for value in values {
        let mut parts = value.as_bytes().splitn(2, |&byte| byte == b'=');
        let name = std::str::from_utf8(parts.next().unwrap())?;
        let path = OsStr::from_bytes(
            parts
                .next()
                .filter(|path| !path.is_empty())
                .context("Expected CONNECTION=PATH")?,
        );
        let local = gmux_client::connections::Catalog::selects_local(name)?;
        let connection = choices
            .iter()
            .find(|connection| {
                if local {
                    connection["local"] == true
                } else {
                    connection["name"] == name
                }
            })
            .with_context(|| format!("Connection {name} is not configured"))?;
        directories.insert(
            serde_json::from_value(connection["daemon"].clone())?,
            if connection["local"] == true {
                gmux_platform::unix::paths::absolute(std::path::Path::new(path))?
            } else {
                PathBuf::from(path)
            },
        );
    }
    Ok(directories)
}
use crate::client::ipc::call;

/// Resolve a request's relative directory against the caller's working directory, not the app's.
fn resolve_directory(request: &mut serde_json::Value) -> anyhow::Result<()> {
    let method = request["method"].as_str().unwrap_or("");
    let workspace = workspace_method(method);
    if !workspace && !matches!(method, "new" | "launch") {
        return Ok(());
    }
    // Decoding the whole request later reports an invalid directory.
    let Ok(Directory(path)) = Directory::deserialize(&request["directory"]) else {
        return Ok(());
    };
    // An empty path stays invalid. Joining it to a base would open the base itself.
    if model::is_machine_directory(&path) || path.as_os_str().is_empty() {
        return Ok(());
    }
    if workspace {
        let path = gmux_platform::unix::paths::absolute(&path)?;
        request["directory"] = serde_json::to_value(Directory(path))?;
    } else if request["directory_base"].is_null() {
        // The app may choose a remote destination, which must reject the path.
        let base = gmux_platform::unix::paths::working_directory()?;
        request["directory_base"] = serde_json::to_value(Directory(base))?;
    }
    Ok(())
}

fn launch_in_running_app(cli: &Cli) -> anyhow::Result<bool> {
    if !cli.new_window && cli.connection.is_none() && cli.directory.is_none() {
        return Ok(false);
    }
    let mut request = serde_json::to_value(WindowRequest::Launch {
        connection: cli.connection.clone(),
        directory: cli.directory.clone(),
        directory_base: None,
        new_window: cli.new_window,
    })?;
    resolve_directory(&mut request)?;
    Ok(gmux_platform::unix::ipc::call_if_running(
        &gmux_platform::unix::ipc::companion_path(".ui"),
        request,
        None,
    )?
    .is_some())
}

/// Wait on the pane's daemon, so the wait does not occupy the app.
fn wait(cli: &mut Cli, source: Option<ValueSource>) -> Option<ExitCode> {
    let (command, json) = match &cli.command {
        Some(Command::Terminal(command)) if command.waits() => match cli.command.take() {
            Some(Command::Terminal(command)) => (command.into_wait(source), cli.json),
            _ => unreachable!(),
        },
        Some(Command::Rpc { request }) => (WaitCommand::from_rpc(request)?, true),
        _ => return None,
    };
    let connection = cli.connection.take();
    let endpoint = || match connection {
        None => crate::client::ipc::default_endpoint(),
        connection => ipc::Endpoint::named(connection),
    };
    Some(run_wait(command, endpoint, json))
}

fn main() -> anyhow::Result<ExitCode> {
    let (mut cli, source) = gmux_client::cli::parse::<Cli>()?;
    if let Some(status) = wait(&mut cli, source) {
        return Ok(status);
    }
    if let Some(name) = &cli.connection
        && gmux_client::connections::Catalog::selects_local(name)?
    {
        cli.connection = Some("local".into());
    }
    // IDs inherited from a shell belong to this computer, independently of
    // the active window's default connection.
    let inherited = cli.connection.is_none() && source == Some(ValueSource::EnvVariable);
    if inherited {
        cli.connection = Some("local".into());
    }
    if let Some(command) = cli.command {
        let view = if cli.json {
            View::Json
        } else {
            command.view(cli.connection.as_deref().is_none_or(|name| name == "local"))
        };
        let rpc = matches!(&command, Command::Rpc { .. });
        anyhow::ensure!(
            cli.connection.is_none()
                || !matches!(
                    command,
                    Command::Quit
                        | Command::Screenshot { .. }
                        | Command::Workspace { .. }
                        | Command::Focus {
                            workspace: Some(_),
                            ..
                        }
                ),
            "This command controls the GTK app; omit --connection"
        );
        let mut request = match command {
            Command::Quit => serde_json::to_value(WindowRequest::Quit {})?,
            Command::List => serde_json::to_value(WindowRequest::List {})?,
            Command::New {
                name,
                directory,
                workspace,
                command,
            } => serde_json::to_value(LayoutCommand::New {
                command,
                directory_base: None,
                name,
                directory,
                workspace: workspace.map(Some),
            })?,
            Command::Workspace {
                command: WorkspaceCommand::List,
            } => {
                print_response(crate::client::ipc::workspaces()?, view)?;
                return Ok(ExitCode::SUCCESS);
            }
            Command::Workspace { command } => match command {
                WorkspaceCommand::List => unreachable!(),
                WorkspaceCommand::Add {
                    name,
                    directory,
                    connection_directory,
                } => serde_json::to_value(LayoutCommand::WorkspaceAdd {
                    name,
                    directory,
                    directories: workspace_directories(&connection_directory)?,
                    tab: None,
                })?,
                WorkspaceCommand::Edit {
                    id,
                    name,
                    directory,
                    connection_directory,
                } => serde_json::to_value(LayoutCommand::WorkspaceEdit {
                    workspace: id,
                    name,
                    directory,
                    directories: None,
                    directory_updates: workspace_directories(&connection_directory)?,
                })?,
                WorkspaceCommand::Remove { id } => {
                    serde_json::to_value(LayoutCommand::WorkspaceRemove { workspace: id })?
                }
            },
            Command::Move { tab, workspace } => {
                serde_json::to_value(LayoutCommand::Move { tab, workspace })?
            }
            Command::Terminal(command) => serde_json::to_value(command.request())?,
            Command::Focus {
                tab,
                workspace,
                pane,
            } => serde_json::to_value(WindowRequest::Focus {
                connection: None,
                tab,
                workspace,
                pane,
            })?,
            Command::Screenshot { path } => serde_json::to_value(WindowRequest::Screenshot {
                path: std::path::absolute(path)?,
            })?,
            Command::Rpc { request } => gmux_protocol::json::parse(request.as_bytes())?,
        };
        resolve_directory(&mut request)?;
        if source == Some(ValueSource::EnvVariable) && cli.connection.as_deref() == Some("local") {
            expect_calling_daemon(&mut request)?;
        }
        let response = if inherited && matches!(request["method"].as_str(), Some("read" | "links"))
        {
            crate::client::ipc::inspect_local(request)?
        } else if let Some(connection) = cli.connection {
            anyhow::ensure!(
                request.get("connection").is_none(),
                "Select a connection with either --connection or the connection field, not both"
            );
            if connection != "local" {
                let method = request["method"].as_str().unwrap_or("");
                if rpc {
                    anyhow::ensure!(
                        !pane_method(method) || request["pane"].as_u64().is_some(),
                        "Remote pane requests require an explicit pane field"
                    );
                    anyhow::ensure!(
                        method != "move" || request["tab"].as_u64().is_some(),
                        "Moving a remote tab requires an explicit tab field"
                    );
                } else {
                    anyhow::ensure!(
                        !inherits_target(method) || source == Some(ValueSource::CommandLine),
                        "Remote commands require an explicit {}",
                        target_option(method)
                    );
                }
                anyhow::ensure!(
                    !workspace_method(method),
                    "Workspace commands control the GTK app; omit --connection"
                );
            }
            if request["method"] == "focus"
                || layout_method(request["method"].as_str().unwrap_or(""))
            {
                request["connection"] = serde_json::json!(connection);
                call(request)?
            } else {
                anyhow::ensure!(
                    request.get("window").is_none(),
                    "With --connection, this request goes directly to a daemon; omit window"
                );
                if connection == "local" {
                    ipc::Endpoint::local().call(request)?
                } else {
                    ipc::Endpoint::remote(connection, None).call(request)?
                }
            }
        } else {
            call(request)?
        };
        print_response(response, view)?;
        return Ok(ExitCode::SUCCESS);
    }
    anyhow::ensure!(!cli.json, "--json requires a command");
    if launch_in_running_app(&cli)? {
        return Ok(ExitCode::SUCCESS);
    }
    app::run(cli.directory, cli.new_window, cli.connection)?;
    Ok(ExitCode::SUCCESS)
}
