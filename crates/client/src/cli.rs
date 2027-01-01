//! Commands accepted by both Gmux executables, and how they print replies.
mod output;
mod wait;
pub use output::{View, print_response};
pub use wait::{WaitCommand, run_wait};

use anyhow::Context as _;
use clap::parser::ValueSource;
use gmux_protocol::{
    control::{PaneRequest, pane_method, target_option},
    model::DaemonId,
};
use serde_json::Value;
use std::ffi::OsString;
type TabCommand = gmux_protocol::control::TabCommand;

/// Parse arguments, and report where the selected pane or tab came from. A tab given
/// as an option replaces a pane inherited from the shell.
pub fn parse<T: clap::Parser>() -> anyhow::Result<(T, Option<ValueSource>)> {
    let mut command = T::command();
    let mut matches = command.get_matches_mut();
    let source = matches.subcommand().and_then(|(name, args)| {
        let source = |id| {
            args.try_contains_id(id)
                .is_ok_and(|given| given)
                .then(|| args.value_source(id))
                .flatten()
        };
        match (source("pane"), source("tab")) {
            (Some(ValueSource::CommandLine), Some(ValueSource::CommandLine)) => command
                .find_subcommand_mut(name)
                .expect("The matched subcommand exists")
                .error(
                    clap::error::ErrorKind::ArgumentConflict,
                    "--pane and --tab cannot be used together",
                )
                .exit(),
            (_, Some(ValueSource::CommandLine)) => Some(ValueSource::CommandLine),
            (pane, tab) => pane.or(tab),
        }
    });
    Ok((T::from_arg_matches_mut(&mut matches)?, source))
}

/// Whether an omitted target could be inherited from the calling shell.
pub fn inherits_target(method: &str) -> bool {
    pane_method(method) || matches!(method, "move" | "rename" | "reset-name")
}

/// The daemon that owns the calling shell's pane and tab.
pub fn calling_daemon() -> Option<DaemonId> {
    std::env::var("GMUX_DAEMON").ok()?.parse().ok()
}

/// Make the receiver refuse a target inherited from the calling shell unless that
/// shell belongs to the daemon it addresses.
pub fn expect_calling_daemon(request: &mut Value) -> anyhow::Result<()> {
    let method = request["method"].as_str().unwrap_or_default();
    let daemon = calling_daemon().with_context(|| {
        format!(
            "Cannot tell which daemon the calling shell's target belongs to, because GMUX_DAEMON is missing or invalid; use an explicit {}",
            target_option(method)
        )
    })?;
    request["daemon"] = serde_json::to_value(daemon)?;
    Ok(())
}

#[derive(clap::Subcommand)]
pub enum TerminalCommand {
    /// Split a pane. Defaults to the calling shell's pane when available.
    Split {
        /// Pane ID; defaults to GMUX_PANE, then the active pane in GTK or the only local pane.
        #[arg(short, long, env = "GMUX_PANE")]
        pane: Option<u64>,
        /// Put the new pane below instead of to the right.
        #[arg(long)]
        down: bool,
        /// Program to run instead of the login shell, with its arguments. No shell interprets
        /// them. The pane closes when the program ends.
        #[arg(last = true)]
        command: Vec<OsString>,
    },
    /// Send literal text to a pane. Add --enter to run a command.
    Send {
        text: String,
        /// Pane ID; defaults to GMUX_PANE, then the active pane in GTK or the only local pane.
        #[arg(short, long, env = "GMUX_PANE")]
        pane: Option<u64>,
        /// Press Enter after the text.
        #[arg(long)]
        enter: bool,
        /// Run the text as a command, wait for it, and exit with its status. Requires --pane.
        ///
        /// Fails without sending anything if the pane is running a command. Exits with 124
        /// on timeout and 125 if Gmux cannot tell how the command ended.
        #[arg(long)]
        wait: bool,
        /// Stop waiting after this many seconds. The command keeps running.
        #[arg(long, value_name = "SECONDS", requires = "wait", value_parser = wait::parse_seconds)]
        timeout: Option<std::time::Duration>,
    },
    /// Wait for the command running in a pane, and exit with its status.
    ///
    /// In a pane created to run a program, waits for that program.
    ///
    /// If none is running, exits at once with the last command's status. Exits with 124 on
    /// timeout and 125 if Gmux cannot tell how the command ended.
    Wait {
        /// Pane ID. Required, and cannot be the calling shell's own pane.
        #[arg(short, long)]
        pane: Option<u64>,
        /// Stop waiting after this many seconds. The command keeps running.
        #[arg(long, value_name = "SECONDS", value_parser = wait::parse_seconds)]
        timeout: Option<std::time::Duration>,
    },
    /// Press keys in a pane, such as ctrl+c, or several in order: escape : w q enter
    #[command(
        after_help = "Keys are single characters, enter, escape, tab, backspace, insert, delete, up, down, left, right, home, end, page-up, page-down, space, and f1 to f25. Names ignore case.\nPut ctrl, alt, shift, or super before a key with +, as in ctrl+shift+up. Press + itself with + or ctrl++.\nLetters keep their case on their own. After a modifier, add shift for a capital."
    )]
    Key {
        #[arg(required = true, value_name = "KEY")]
        keys: Vec<String>,
        /// Pane ID; defaults to GMUX_PANE, then the active pane in GTK or the only local pane.
        #[arg(short, long, env = "GMUX_PANE")]
        pane: Option<u64>,
    },
    /// Read the visible screen or a range of retained rows.
    Read {
        /// Pane ID; defaults to GMUX_PANE, then the active pane in GTK or the only local pane.
        #[arg(short, long, env = "GMUX_PANE")]
        pane: Option<u64>,
        /// Include ANSI colors and text attributes.
        #[arg(long)]
        ansi: bool,
        /// First retained row (zero-based, inclusive). Defaults to the oldest with --end.
        #[arg(long)]
        start: Option<u32>,
        /// Last retained row (inclusive). Defaults to the newest with --start.
        #[arg(long)]
        end: Option<u32>,
    },
    /// List OSC 8 targets and where they start in the terminal viewport. Add --json for cell ranges.
    Links {
        #[arg(short, long, env = "GMUX_PANE")]
        pane: Option<u64>,
    },
    /// Deliver a notification to clients viewing a pane.
    Notify {
        #[arg(long, default_value = "")]
        title: String,
        message: String,
        /// Pane ID; defaults to GMUX_PANE, then the active pane in GTK or the only local pane.
        #[arg(short, long, env = "GMUX_PANE")]
        pane: Option<u64>,
    },
    /// Close a pane, or a tab and all of its panes, and terminate their processes.
    Close {
        /// Pane ID; defaults to GMUX_PANE, then the active pane in GTK or the only local pane.
        #[arg(short, long, env = "GMUX_PANE")]
        pane: Option<u64>,
        /// Close this whole tab instead.
        #[arg(short, long)]
        tab: Option<u64>,
    },
    /// Set a tab's shared name, or restore its automatic one.
    Rename {
        #[arg(required_unless_present = "reset", conflicts_with = "reset")]
        name: Option<String>,
        /// Tab ID; defaults to GMUX_TAB.
        #[arg(short, long, env = "GMUX_TAB")]
        tab: u64,
        /// Restore the automatic name.
        #[arg(long)]
        reset: bool,
    },
}

impl TerminalCommand {
    pub fn view(&self) -> View {
        match self {
            Self::Read { .. } => View::Text,
            Self::Links { .. } => View::Links,
            Self::Split { .. } => View::Created(&["pane"]),
            Self::Send { .. }
            | Self::Key { .. }
            | Self::Wait { .. }
            | Self::Notify { .. }
            | Self::Close { .. }
            | Self::Rename { .. } => View::Quiet,
        }
    }
    #[inline]
    pub fn request(self) -> anyhow::Result<Value> {
        Ok(match self {
            Self::Split {
                pane,
                down,
                command,
            } => serde_json::to_value(TabCommand::Split {
                pane,
                down,
                command,
            })?,
            Self::Close { tab: Some(tab), .. } => serde_json::to_value(TabCommand::CloseTab {
                tab,
                if_idle: false,
            })?,
            Self::Close { pane, tab: None } => serde_json::to_value(TabCommand::Close {
                pane,
                if_idle: false,
            })?,
            Self::Rename {
                tab,
                name: Some(name),
                ..
            } => serde_json::to_value(TabCommand::Rename { tab, name })?,
            Self::Rename {
                tab, name: None, ..
            } => serde_json::to_value(TabCommand::ResetName { tab })?,
            Self::Wait { .. } | Self::Send { wait: true, .. } => {
                unreachable!("run_wait handles waits")
            }
            Self::Send {
                text, pane, enter, ..
            } => serde_json::to_value(PaneRequest::Send {
                pane,
                text,
                paste: true,
                enter,
            })?,
            Self::Key { keys, pane } => serde_json::to_value(PaneRequest::Key { pane, keys })?,
            Self::Links { pane } => serde_json::to_value(PaneRequest::Links { pane })?,
            Self::Read {
                pane,
                ansi,
                start,
                end,
            } => serde_json::to_value(PaneRequest::Read {
                pane,
                ansi,
                start,
                end,
            })?,
            Self::Notify {
                title,
                message,
                pane,
            } => serde_json::to_value(PaneRequest::Notify {
                pane,
                title,
                message,
            })?,
        })
    }
}

/// A reader that closes the pipe has what it needs, as in `gmux read | head -1`.
pub fn finish_output(result: std::io::Result<()>) -> anyhow::Result<()> {
    match result {
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        result => Ok(result?),
    }
}
