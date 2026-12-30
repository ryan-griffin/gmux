//! Commands accepted by both Gmux executables, and how they print replies.
mod output;
pub use output::{View, print_response};

use clap::parser::ValueSource;
use gmux_protocol::control::{PaneRequest, pane_method};
use serde_json::Value;
type TabCommand = gmux_protocol::control::TabCommand;

/// Only selectors that can be inherited from a shell need a source check.
pub fn parse<T: clap::Parser>() -> anyhow::Result<(T, Option<ValueSource>)> {
    let mut matches = T::command().get_matches();
    let source = matches.subcommand().and_then(|(name, args)| match name {
        "move" => args.value_source("tab"),
        name if pane_method(name) => args.value_source("pane"),
        _ => None,
    });
    Ok((T::from_arg_matches_mut(&mut matches)?, source))
}

#[derive(clap::Subcommand)]
pub enum TerminalCommand {
    /// Split a pane. Defaults to the calling shell's pane when available.
    Split {
        /// Pane ID; defaults to GMUX_PANE, then the active pane in GTK or the only local pane.
        #[arg(long, env = "GMUX_PANE")]
        pane: Option<u64>,
        #[arg(long)]
        down: bool,
    },
    /// Send literal text to a pane. Add --enter to run a command.
    Send {
        text: String,
        /// Pane ID; defaults to GMUX_PANE, then the active pane in GTK or the only local pane.
        #[arg(long, env = "GMUX_PANE")]
        pane: Option<u64>,
        #[arg(long)]
        enter: bool,
    },
    /// Read the visible screen or a range of retained rows.
    Read {
        /// Pane ID; defaults to GMUX_PANE, then the active pane in GTK or the only local pane.
        #[arg(long, env = "GMUX_PANE")]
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
        #[arg(long, env = "GMUX_PANE")]
        pane: Option<u64>,
    },
    /// Deliver a notification to clients viewing a pane.
    Notify {
        #[arg(long, default_value = "")]
        title: String,
        message: String,
        /// Pane ID; defaults to GMUX_PANE, then the active pane in GTK or the only local pane.
        #[arg(long, env = "GMUX_PANE")]
        pane: Option<u64>,
    },
    /// Close a pane and terminate its process.
    Close {
        /// Pane ID; defaults to GMUX_PANE, then the active pane in GTK or the only local pane.
        #[arg(long, env = "GMUX_PANE")]
        pane: Option<u64>,
    },
    /// Close a tab and all of its terminal processes.
    CloseTab {
        /// Tab ID on the selected connection.
        #[arg(long)]
        tab: u64,
    },
    /// Set a tab's shared name.
    Rename {
        /// Tab ID on the selected connection.
        #[arg(long)]
        tab: u64,
        name: String,
    },
    /// Restore the tab's automatic name.
    ResetName {
        /// Tab ID on the selected connection.
        #[arg(long)]
        tab: u64,
    },
}

impl TerminalCommand {
    pub fn view(&self) -> View {
        match self {
            Self::Read { .. } => View::Text,
            Self::Links { .. } => View::Links,
            Self::Split { .. } => View::Created(&["pane"]),
            Self::Send { .. }
            | Self::Notify { .. }
            | Self::Close { .. }
            | Self::CloseTab { .. }
            | Self::Rename { .. }
            | Self::ResetName { .. } => View::Quiet,
        }
    }
    #[inline]
    pub fn request(self) -> anyhow::Result<Value> {
        Ok(match self {
            Self::Split { pane, down } => serde_json::to_value(TabCommand::Split { pane, down })?,
            Self::Close { pane } => serde_json::to_value(TabCommand::Close {
                pane,
                if_idle: false,
            })?,
            Self::CloseTab { tab } => serde_json::to_value(TabCommand::CloseTab {
                tab,
                if_idle: false,
            })?,
            Self::Rename { tab, name } => serde_json::to_value(TabCommand::Rename { tab, name })?,
            Self::ResetName { tab } => serde_json::to_value(TabCommand::ResetName { tab })?,
            Self::Send { text, pane, enter } => serde_json::to_value(PaneRequest::Send {
                pane,
                text,
                paste: true,
                enter,
            })?,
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
