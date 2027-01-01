//! Readable command output. The command selects a view; JSON prints the reply unchanged.
use crate::connections::Remote;
use anyhow::Context as _;
use gmux_protocol::{
    control::{PaneLinks, PaneMetadata, ScrollbackReply},
    network::{Authentication, RemoteAccess},
    program_status::{self, Summary, display_text},
    progress::{Progress, ProgressState},
    retention::{Limit, LimitMode, ScrollbackLimits},
};
use serde::Deserialize;
use serde_json::Value;
use std::{
    fmt::Write as _,
    io::{IsTerminal, Write as _},
    path::{Path, PathBuf},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// How to present a successful reply.
pub enum View {
    Json,
    /// Terminal contents, written as they are.
    Text,
    /// Success needs no output.
    Quiet,
    Message(String),
    /// The path of a file written for the user.
    Saved(PathBuf),
    /// A message followed by the reply's connection name.
    Connection(&'static str),
    /// The kinds of ID to report, in order.
    Created(&'static [&'static str]),
    /// Directories in replies from this computer are shortened with its home.
    List {
        home: Option<PathBuf>,
    },
    Metadata {
        home: Option<PathBuf>,
    },
    Status,
    Scrollback,
    Links,
    Connections,
    RemoteAccess,
    /// One line after changing remote access.
    RemoteAccessSaved,
    Workspaces,
}

pub fn print_response(response: Value, view: View) -> anyhow::Result<()> {
    let json = matches!(view, View::Json);
    let warning = response["warning"].as_str().map(display_text);
    let text = match view {
        View::Json => serde_json::to_string_pretty(&response)? + "\n",
        View::Text => {
            let text = response["text"].as_str().context("Reply has no text")?;
            format!("{text}\n")
        }
        view => view.render(response, terminal_width())?,
    };
    super::finish_output(std::io::stdout().lock().write_all(text.as_bytes()))?;
    if !json && let Some(warning) = warning {
        eprintln!("Warning: {warning}");
    }
    Ok(())
}

/// Columns of the terminal on standard output, or none for pipes and files.
fn terminal_width() -> Option<usize> {
    let output = std::io::stdout();
    if !output.is_terminal() {
        return None;
    }
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    let result = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) };
    (result == 0 && size.ws_col > 0).then_some(size.ws_col.into())
}

impl View {
    fn render(self, response: Value, width: Option<usize>) -> anyhow::Result<String> {
        Ok(match self {
            Self::Json | Self::Text => unreachable!("Printed without a layout"),
            Self::Quiet => String::new(),
            Self::Message(message) => display_text(&message) + "\n",
            Self::Saved(path) => format!("Saved {}\n", path_text(&path, None)),
            Self::Connection(message) => {
                let name = response["name"].as_str().unwrap_or_default();
                format!("{message} {}\n", display_text(name))
            }
            Self::Created(kinds) => {
                let ids: Vec<_> = kinds
                    .iter()
                    .map(|kind| format!("{kind} {}", response[*kind]))
                    .collect();
                format!("Created {}\n", ids.join(", "))
            }
            Self::List { home } => {
                serde_json::from_value::<Listing>(response)?.render(home.as_deref(), width)
            }
            Self::Metadata { home } => {
                metadata(serde_json::from_value(response)?, home.as_deref(), width)
            }
            Self::Status => serde_json::from_value::<DaemonStatus>(response)?.render(),
            Self::Scrollback => {
                let limits = serde_json::from_value::<ScrollbackReply>(response)?.limits;
                fields([
                    ("Maximum bytes", limit(limits.max_bytes)),
                    ("Maximum lines", limit(limits.max_lines)),
                ])
            }
            Self::Links => links(serde_json::from_value(response)?),
            Self::Connections => serde_json::from_value::<Connections>(response)?.render(width),
            Self::RemoteAccess => serde_json::from_value::<Incoming>(response)?.render(),
            Self::RemoteAccessSaved => {
                let access = RemoteAccess::deserialize(&response["remote_access"])?;
                if access.enabled {
                    let address = access.listen_address;
                    format!("Remote access is on, listening address {address}\n")
                } else {
                    "Remote access is off\n".into()
                }
            }
            Self::Workspaces => workspaces(Vec::deserialize(&response["workspaces"])?, width),
        })
    }
}

/// The fields shown from a daemon's list or a GTK window's list. Only GTK
/// supplies connections, home directories, and workspaces.
#[derive(Deserialize)]
struct Listing {
    tabs: Vec<Tab>,
    #[serde(default)]
    workspaces: Vec<Workspace>,
}
#[derive(Deserialize)]
struct Tab {
    id: u64,
    name: String,
    workspace: Option<u64>,
    connection: Option<String>,
    connected: Option<bool>,
    #[serde(default, with = "gmux_protocol::directory::optional")]
    home_directory: Option<PathBuf>,
    panes: Vec<Pane>,
}
#[derive(Deserialize)]
struct Pane {
    id: u64,
    title: String,
    #[serde(with = "gmux_protocol::directory")]
    directory: PathBuf,
    exited: bool,
    busy: bool,
    progress: Progress,
    program_status: Option<Summary>,
    unread: bool,
}
#[derive(Deserialize)]
struct Workspace {
    id: u64,
    name: String,
    tabs: usize,
}

impl Listing {
    fn render(self, home: Option<&Path>, width: Option<usize>) -> String {
        let connections = self.tabs.iter().any(|tab| tab.connection.is_some());
        let workspaces = !self.workspaces.is_empty();
        let unread = self
            .tabs
            .iter()
            .any(|tab| tab.panes.iter().any(|pane| pane.unread));
        let mut headers = vec!["TAB", "NAME", "PANE", "STATUS", "DIRECTORY", "TITLE"];
        if unread {
            headers.insert(1, "");
        }
        if workspaces {
            headers.push("WORKSPACE");
        }
        if connections {
            headers.push("CONNECTION");
        }
        let mut rows = Vec::new();
        for tab in self.tabs {
            let home = tab.home_directory.as_deref().or(home);
            for (index, pane) in tab.panes.into_iter().enumerate() {
                // Tab columns are blank on its other panes, which groups the rows.
                let once = |text: String| if index == 0 { text } else { String::new() };
                let mut row = vec![
                    once(tab.id.to_string()),
                    once(display_text(&tab.name)),
                    pane.id.to_string(),
                    if tab.connected == Some(false) {
                        "Disconnected".into()
                    } else {
                        pane_status(
                            pane.exited,
                            pane.busy,
                            pane.progress,
                            pane.program_status.as_ref(),
                        )
                    },
                    path_text(&pane.directory, home),
                    display_text(&pane.title),
                ];
                if unread {
                    row.insert(1, if pane.unread { "*" } else { "" }.into());
                }
                if workspaces {
                    let name = self
                        .workspaces
                        .iter()
                        .find(|workspace| Some(workspace.id) == tab.workspace)
                        .map(|workspace| display_text(&workspace.name));
                    row.push(once(name.unwrap_or_default()));
                }
                if connections {
                    row.push(once(display_text(
                        tab.connection.as_deref().unwrap_or_default(),
                    )));
                }
                rows.push(row);
            }
        }
        if rows.is_empty() {
            return "No tabs\n".into();
        }
        table(&headers, rows, width)
    }
}

fn workspaces(workspaces: Vec<Workspace>, width: Option<usize>) -> String {
    if workspaces.is_empty() {
        return "No workspaces\n".into();
    }
    let rows = workspaces
        .iter()
        .map(|workspace| {
            vec![
                workspace.id.to_string(),
                display_text(&workspace.name),
                workspace.tabs.to_string(),
            ]
        })
        .collect();
    table(&["WORKSPACE", "NAME", "TABS"], rows, width)
}

/// One status, preferring what the program reports about itself.
fn pane_status(exited: bool, busy: bool, progress: Progress, status: Option<&Summary>) -> String {
    // A result stays on its pane after the process exits. Other reports do not apply.
    let status = status.filter(|status| !exited || status.record.state.result());
    let (label, percentage) = if let Some(status) = status {
        (status.record.state_label(), status.record.progress)
    } else if exited {
        ("Exited", None)
    } else {
        match progress.state() {
            ProgressState::Inactive if busy => ("Running", None),
            ProgressState::Inactive => ("Idle", None),
            ProgressState::Indeterminate => ("Working", None),
            ProgressState::Determinate => ("Working", Some(progress.percentage())),
            ProgressState::Paused => ("Paused", Some(progress.percentage())),
            ProgressState::Error => ("Failed", Some(progress.percentage())),
        }
    };
    percentage.map_or_else(|| label.into(), |value| format!("{label}, {value}%"))
}

fn metadata(reply: PaneMetadata, home: Option<&Path>, width: Option<usize>) -> String {
    let meta = reply.meta;
    let mut rows = vec![
        ("Pane", meta.id.to_string()),
        ("Title", display_text(&meta.title)),
        ("Directory", path_text(&meta.directory, home)),
        ("Size", format!("{}×{}", meta.size.0, meta.size.1)),
        (
            "Status",
            pane_status(
                meta.exited,
                meta.busy,
                meta.progress,
                meta.program_status.as_ref(),
            ),
        ),
        (
            "Unread",
            if meta.unread_sequence > 0 {
                "Yes"
            } else {
                "No"
            }
            .into(),
        ),
    ];
    if let Some(command) = &meta.command.command {
        let mut command = escape(command);
        if meta.command.command_truncated {
            command.push('…');
        }
        rows.push(("Command", command));
    }
    if let Some(code) = meta.command.last_exit_code {
        rows.push(("Last exit code", code.to_string()));
    }
    let mut text = fields(rows);
    if !reply.program_status_records.is_empty() {
        let rows = reply
            .program_status_records
            .iter()
            .map(|record| {
                let mut state = record.state_label().to_owned();
                if let Some(value) = record.progress {
                    let _ = write!(state, ", {value}%");
                }
                vec![
                    display_text(&record.id),
                    state,
                    display_text(record.app.as_deref().unwrap_or_default()),
                    display_text(&record.title),
                    display_text(&record.message),
                ]
            })
            .collect();
        text.push('\n');
        text.push_str(&table(
            &["REPORT", "STATE", "APP", "TITLE", "MESSAGE"],
            rows,
            width,
        ));
    }
    text
}

/// The status fields shown by default. The remaining ones are diagnostics.
#[derive(Deserialize)]
struct DaemonStatus {
    version: u32,
    daemon: String,
    hostname: String,
    pid: u32,
    uptime_seconds: u64,
    panes: usize,
    local_clients: usize,
    remote_clients: usize,
    bound_address: Option<String>,
    scrollback_limits: ScrollbackLimits,
    terminal_memory: Vec<TerminalMemory>,
}
#[derive(Deserialize)]
struct TerminalMemory {
    memory: MemoryUsage,
}
#[derive(Deserialize)]
struct MemoryUsage {
    resident_bytes: u64,
    image_bytes: u64,
}
impl DaemonStatus {
    fn render(self) -> String {
        let memory: u64 = self
            .terminal_memory
            .iter()
            .map(|pane| pane.memory.resident_bytes + pane.memory.image_bytes)
            .sum();
        fields([
            ("Host", display_text(&self.hostname)),
            ("Daemon", display_text(&self.daemon)),
            ("Protocol", self.version.to_string()),
            ("Process ID", self.pid.to_string()),
            ("Uptime", duration(self.uptime_seconds)),
            ("Panes", self.panes.to_string()),
            (
                "Clients",
                format!(
                    "{} local, {} remote",
                    self.local_clients, self.remote_clients
                ),
            ),
            (
                "Listening on",
                self.bound_address
                    .as_deref()
                    .map_or_else(|| "Local socket only".into(), display_text),
            ),
            (
                "Terminal memory",
                format!("{:.1} MiB", memory as f64 / 1_048_576.0),
            ),
            (
                "Scrollback limits",
                format!(
                    "{} bytes, {} lines per pane",
                    limit(self.scrollback_limits.max_bytes),
                    limit(self.scrollback_limits.max_lines)
                ),
            ),
        ])
    }
}

fn links(reply: PaneLinks) -> String {
    let cols = u32::from(reply.frame.cols.max(1));
    let rows: Vec<_> = reply
        .hyperlinks
        .spans
        .iter()
        .filter_map(|&[start, _, target]| {
            let target = reply.hyperlinks.targets.get(target as usize)?;
            Some(vec![
                (start / cols).to_string(),
                (start % cols).to_string(),
                escape(target),
            ])
        })
        .collect();
    if rows.is_empty() {
        return "No links\n".into();
    }
    // A shortened target cannot be opened, so let long ones wrap.
    table(&["ROW", "COLUMN", "TARGET"], rows, None)
}

#[derive(Deserialize)]
struct Connections {
    local: LocalConnection,
    remotes: Vec<Remote>,
}
#[derive(Deserialize)]
struct LocalConnection {
    name: String,
}
impl Connections {
    fn render(self, width: Option<usize>) -> String {
        let local = vec![
            display_text(&self.local.name),
            "This computer".into(),
            String::new(),
        ];
        let remotes = self.remotes.iter().map(|remote| {
            vec![
                display_text(&remote.name),
                display_text(&remote.address),
                authentication(&remote.authentication),
            ]
        });
        let rows = std::iter::once(local).chain(remotes).collect();
        table(&["NAME", "ADDRESS", "AUTHENTICATION"], rows, width)
    }
}

/// How this computer accepts connections.
#[derive(Deserialize)]
struct Incoming {
    running: bool,
    remote_access: RemoteAccess,
    remote_access_error: Option<String>,
    bound_address: Option<String>,
}
impl Incoming {
    fn render(self) -> String {
        let access = &self.remote_access;
        let mut rows = vec![
            (
                "Remote access",
                if access.enabled { "On" } else { "Off" }.into(),
            ),
            (
                "Listening address",
                self.bound_address.as_deref().map_or_else(
                    || format!("{} (not listening)", access.listen_address),
                    display_text,
                ),
            ),
            ("Authentication", authentication(&access.authentication)),
            (
                "Daemon",
                if self.running {
                    "Running"
                } else {
                    "Not running"
                }
                .into(),
            ),
        ];
        if let Some(error) = &self.remote_access_error {
            rows.push(("Error", display_text(error)));
        }
        fields(rows)
    }
}

fn authentication(value: &Authentication) -> String {
    match value {
        Authentication::None {} => "None".into(),
        Authentication::Token { file } => format!("Token from {}", path_text(file, None)),
    }
}

fn limit(value: Limit) -> String {
    match value {
        Limit::Count(value) => value.to_string(),
        Limit::Mode(LimitMode::Default) => "default".into(),
        Limit::Mode(LimitMode::Unlimited) => "unlimited".into(),
    }
}

fn duration(seconds: u64) -> String {
    let (days, hours, minutes) = (seconds / 86_400, seconds / 3600 % 24, seconds / 60 % 60);
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else if minutes > 0 {
        format!("{minutes}m {}s", seconds % 60)
    } else {
        format!("{seconds}s")
    }
}

fn path_text(path: &Path, home: Option<&Path>) -> String {
    escape(&home.map_or_else(
        || path.display().to_string(),
        |home| gmux_platform::paths::display_path(path, home),
    ))
}

/// Keep controls and invisible formatting visible where dropping them would
/// name a different path, target, or command.
fn escape(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    for c in text.chars() {
        if program_status::invisible(c) {
            output.extend(c.escape_default());
        } else {
            output.push(c);
        }
    }
    output
}

fn fields(rows: impl IntoIterator<Item = (&'static str, String)>) -> String {
    let rows: Vec<_> = rows.into_iter().collect();
    let width = rows.iter().map(|(label, _)| label.len()).max().unwrap_or(0);
    let mut text = String::new();
    for (label, value) in rows {
        let _ = writeln!(text, "{}", format!("{label:width$}  {value}").trim_end());
    }
    text
}

const GAP: usize = 2;
/// Columns stop shrinking here, which keeps IDs and marks whole.
const MIN_SHORTENED: usize = 8;

/// Align columns by display width. On a terminal, shorten the widest ones to fit.
fn table(headers: &[&str], mut rows: Vec<Vec<String>>, available: Option<usize>) -> String {
    rows.insert(0, headers.iter().map(|&header| header.into()).collect());
    let mut widths: Vec<_> = (0..headers.len())
        .map(|column| rows.iter().map(|row| row[column].width()).max().unwrap())
        .collect();
    if let Some(available) = available {
        let available = available.saturating_sub(GAP * (widths.len() - 1));
        while widths.iter().sum::<usize>() > available {
            let widest = widths
                .iter_mut()
                .zip(headers)
                .filter(|(width, header)| **width > header.len().max(MIN_SHORTENED))
                .max_by_key(|(width, _)| **width);
            let Some((width, _)) = widest else { break };
            *width -= 1;
        }
    }
    let mut text = String::new();
    for row in rows {
        let mut line = String::new();
        for (cell, &width) in row.iter().zip(&widths) {
            let cell = shorten(cell, width);
            line.push_str(&cell);
            line.extend(std::iter::repeat_n(
                ' ',
                width.saturating_sub(cell.width()) + GAP,
            ));
        }
        text.push_str(line.trim_end());
        text.push('\n');
    }
    text
}

fn shorten(text: &str, width: usize) -> std::borrow::Cow<'_, str> {
    if text.width() <= width {
        return text.into();
    }
    let mut used = 1; // The ellipsis.
    let mut output = String::new();
    for c in text.chars() {
        used += c.width().unwrap_or(0);
        if used > width {
            break;
        }
        output.push(c);
    }
    output.push('…');
    output.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pane(id: u64, title: &str) -> Value {
        json!({
            "id": id, "title": title, "directory": "/home/me/app", "exited": false,
            "busy": false, "progress": {"state":"inactive","percentage":0},
            "program_status": null, "unread": false,
        })
    }
    fn list(tabs: Value, width: Option<usize>) -> String {
        let home = Some("/home/me".into());
        View::List { home }
            .render(json!({"tabs": tabs}), width)
            .unwrap()
    }

    #[test]
    fn list_groups_panes_by_tab_and_shows_the_most_specific_status() {
        let mut failed = pane(5, "make");
        failed["unread"] = json!(true);
        failed["busy"] = json!(true);
        failed["progress"] = json!({"state":"determinate","percentage":42});
        let mut blocked = failed.clone();
        blocked["id"] = json!(6);
        blocked["program_status"] = json!({"count":1,"record":{"id":"a","state":"blocked",
            "kind":"permission","progress":null,"app":null,"title":"","message":""}});
        let tabs = json!([
            {"id":1,"name":"server","panes":[pane(2, "zsh"), failed, blocked]},
            {"id":3,"name":"notes","panes":[pane(7, "zsh")]},
        ]);
        assert_eq!(
            list(tabs, None),
            "\
TAB     NAME    PANE  STATUS           DIRECTORY  TITLE
1       server  2     Idle             ~/app      zsh
     *          5     Working, 42%     ~/app      make
     *          6     Approval needed  ~/app      make
3       notes   7     Idle             ~/app      zsh
"
        );
        assert_eq!(list(json!([]), None), "No tabs\n");
    }

    #[test]
    fn untrusted_text_cannot_add_rows_or_reach_the_terminal() {
        let mut hostile = pane(2, "\u{1b}[2Jtitle\n9 fake\u{9b}31m\u{202e}");
        hostile["directory"] = json!("/tmp/a\nb\u{1b}]0;x\u{7}");
        let text = list(json!([{"id":1,"name":"a\rb","panes":[hostile]}]), None);
        assert_eq!(text.lines().count(), 2, "{text:?}");
        assert!(
            !text
                .chars()
                .any(|c| c != '\n' && program_status::invisible(c)),
            "{text:?}"
        );
        // Removing characters would display a different existing path.
        assert!(text.contains(r"/tmp/a\nb\u{1b}]0;x\u{7}"), "{text:?}");
    }

    #[test]
    fn terminal_tables_fit_and_align_wide_text_without_losing_ids() {
        let tabs = json!([{"id":1,"name":"界".repeat(40),"panes":[
            pane(12345, &"long title ".repeat(20)), pane(6, "zsh"),
        ]}]);
        let text = list(tabs.clone(), Some(80));
        assert!(text.lines().all(|line| line.width() <= 80), "{text}");
        assert!(text.contains("12345") && text.contains("…"), "{text}");
        let column = |line: &str, value| line[..line.find(value).unwrap()].width();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(column(lines[0], "PANE"), column(lines[1], "12345"));
        assert_eq!(column(lines[0], "PANE"), column(lines[2], "6"));
        assert!(
            !list(tabs.clone(), None).contains('…'),
            "Pipes receive full text"
        );
        let mut tabs = tabs;
        tabs[0]["panes"][0]["unread"] = json!(true);
        let text = list(tabs, Some(1));
        assert!(text.contains(" * ") && text.contains("12345"), "{text}");
    }
}
