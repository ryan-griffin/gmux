//! Drive one interactive session through gmux or OpenSSH and report latency,
//! link traffic, and process costs. `scripts/remote-comparison-benchmark.py`
//! provides the servers and emulated links.
//!
//! Arguments: SERVER_PID LINK FIXTURES SAMPLES gmux ADDRESS DAEMON PANE | ssh COMMAND...
use gmux_client::{
    connection::{Connection, Status},
    ipc::Endpoint,
    network::Credentials,
    remote::SessionHandle,
};
use gmux_platform::unix::ipc::Wake;
use gmux_protocol::theme::Theme;
use std::{
    collections::HashSet,
    fs::File,
    io::{Read, Write},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

const COLS: u16 = 120;
const ROWS: u16 = 40;
const PROMPT: &str = "READY$ ";
const TIMEOUT: Duration = Duration::from_secs(30);

fn readable(fd: i32, timeout: Duration) -> bool {
    let mut poll = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    unsafe { libc::poll(&mut poll, 1, timeout.as_millis().max(1) as i32) > 0 }
}

/// A terminal as its user sees it. `wait` returns once `text` is presented.
trait Terminal {
    fn send(&mut self, bytes: &[u8]) -> anyhow::Result<()>;
    /// Process available output for up to `timeout`.
    fn pump(&mut self, timeout: Duration) -> anyhow::Result<()>;
    /// Whether output since the last `mark` presents `text` before the cursor.
    fn shows(&self, text: &str) -> bool;
    fn mark(&mut self);
    fn client_pid(&self) -> u32;

    fn wait(&mut self, text: &str) -> anyhow::Result<()> {
        let start = Instant::now();
        while !self.shows(text) {
            anyhow::ensure!(start.elapsed() < TIMEOUT, "Timed out waiting for {text:?}");
            self.pump(Duration::from_millis(100))?;
        }
        Ok(())
    }
}

struct Gmux {
    connection: Connection,
    session: SessionHandle,
    wake: Wake,
}
impl Gmux {
    /// Follow the application's connection lifecycle with a saved identity.
    fn connect(address: &str, daemon: &str, pane: u64) -> anyhow::Result<Self> {
        let wake = Wake::new()?;
        let endpoint = Endpoint::tcp(address.into(), Credentials::default(), None);
        let daemon = serde_json::from_value(daemon.into())?;
        let mut connection = Connection::new(daemon, endpoint, wake.clone());
        connection.connect();
        while connection.poll().state.is_none() {
            anyhow::ensure!(
                !matches!(connection.status(), Status::Disconnected { .. }),
                "Could not connect: {:?}",
                connection.status()
            );
            if readable(wake.as_raw_fd(), TIMEOUT) {
                wake.drain();
            }
        }
        let manager = connection.manager_mut().expect("connected session");
        let session = manager.attach(pane, &Theme::adwaita(true))?;
        session.borrow_mut().resize(COLS, ROWS, 8, 16, 960, 640)?;
        manager.set_subscription(HashSet::from([pane]), true)?;
        Ok(Self {
            connection,
            session,
            wake,
        })
    }
}
impl Terminal for Gmux {
    fn send(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        self.session.borrow().send(bytes)
    }
    fn pump(&mut self, timeout: Duration) -> anyhow::Result<()> {
        if readable(self.wake.as_raw_fd(), timeout) {
            self.wake.drain();
        }
        self.connection.poll();
        anyhow::ensure!(
            self.connection.status() == Status::Connected,
            "Disconnected: {:?}",
            self.connection.status()
        );
        Ok(())
    }
    fn shows(&self, text: &str) -> bool {
        let session = self.session.borrow();
        let screen = session.snapshot();
        let (cols, row) = (screen.frame.cols as usize, screen.frame.cursor_y as usize);
        let start = row * cols;
        let end = start + screen.frame.cursor_x as usize;
        screen.frame.cols == COLS
            && screen.frame.rows == ROWS
            && screen.cells.get(start..end).is_some_and(|cells| {
                cells
                    .iter()
                    .map(|cell| {
                        if cell.text().is_empty() {
                            " "
                        } else {
                            cell.text()
                        }
                    })
                    .collect::<String>()
                    .ends_with(text)
            })
    }
    fn mark(&mut self) {}
    fn client_pid(&self) -> u32 {
        std::process::id()
    }
}

/// OpenSSH writing to a local terminal. Output is matched as it leaves ssh,
/// so its results exclude all terminal emulation.
struct Ssh {
    child: Child,
    terminal: File,
    output: Vec<u8>,
}
impl Ssh {
    fn connect(command: &[String]) -> anyhow::Result<Self> {
        let size = libc::winsize {
            ws_row: ROWS,
            ws_col: COLS,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let (mut master, mut slave) = (-1, -1);
        let result = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                &size,
            )
        };
        anyhow::ensure!(result == 0, "Could not open a terminal");
        let (terminal, slave) = unsafe { (File::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
        let child = Command::new(&command[0])
            .args(&command[1..])
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave))
            .spawn()?;
        Ok(Self {
            child,
            terminal,
            output: Vec::new(),
        })
    }
}
impl Terminal for Ssh {
    fn send(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        Ok(self.terminal.write_all(bytes)?)
    }
    fn pump(&mut self, timeout: Duration) -> anyhow::Result<()> {
        if readable(self.terminal.as_raw_fd(), timeout) {
            let mut bytes = [0; 64 * 1024];
            let count = self.terminal.read(&mut bytes)?;
            self.output.extend_from_slice(&bytes[..count]);
            let keep = self.output.len().min(1024);
            self.output.drain(..self.output.len() - keep);
        }
        Ok(())
    }
    fn shows(&self, text: &str) -> bool {
        self.output
            .windows(text.len())
            .any(|window| window == text.as_bytes())
    }
    fn mark(&mut self) {
        self.output.clear();
    }
    fn client_pid(&self) -> u32 {
        self.child.id()
    }
}
impl Drop for Ssh {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn cpu_ms(pid: u32) -> f64 {
    // The first field of schedstat is on-CPU time in nanoseconds per thread.
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return 0.0;
    };
    tasks
        .flatten()
        .filter_map(|task| std::fs::read_to_string(task.path().join("schedstat")).ok())
        .filter_map(|text| text.split_whitespace().next()?.parse::<f64>().ok())
        .sum::<f64>()
        / 1e6
}
fn memory_kib(pid: u32) -> u64 {
    // Private memory excludes program text shared with other processes.
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .unwrap_or_default()
        .lines()
        .find_map(|line| {
            line.strip_prefix("RssAnon:")?
                .split_whitespace()
                .next()?
                .parse()
                .ok()
        })
        .unwrap_or(0)
}
/// The server and its sshd children, excluding shells and workloads.
fn servers(root: u32) -> Vec<u32> {
    let mut parents = Vec::new();
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let (name, rest) = stat.split_once(") ").unwrap_or_default();
        let parent = rest.split(' ').nth(1).and_then(|s| s.parse::<u32>().ok());
        if name.contains("(sshd") {
            parents.push((pid, parent.unwrap_or(0)));
        }
    }
    let mut result = vec![root];
    while let Some(&(pid, _)) = parents
        .iter()
        .find(|(pid, parent)| result.contains(parent) && !result.contains(pid))
    {
        result.push(pid);
    }
    result
}

struct Meter {
    server: u32,
    link: String,
}
struct Reading {
    at: Instant,
    received: u64,
    sent: u64,
    server_ms: f64,
    client_ms: f64,
}
impl Meter {
    fn read(&self, client: u32) -> Reading {
        let counter = |name: &str| {
            std::fs::read_to_string("/proc/net/dev")
                .unwrap()
                .lines()
                .find_map(|line| {
                    let (link, values) = line.trim().split_once(':')?;
                    let field = if name == "received" { 0 } else { 8 };
                    (link == self.link)
                        .then(|| values.split_whitespace().nth(field)?.parse::<u64>().ok())?
                })
                .expect("benchmark link")
        };
        Reading {
            at: Instant::now(),
            received: counter("received"),
            sent: counter("sent"),
            server_ms: servers(self.server).into_iter().map(cpu_ms).sum(),
            client_ms: cpu_ms(client),
        }
    }
    fn since(&self, before: &Reading, client: u32) -> serde_json::Value {
        let after = self.read(client);
        serde_json::json!({
            "wall_ms": (after.at - before.at).as_secs_f64() * 1000.0,
            "received_bytes": after.received - before.received,
            "sent_bytes": after.sent - before.sent,
            "server_cpu_ms": after.server_ms - before.server_ms,
            "client_cpu_ms": after.client_ms - before.client_ms,
        })
    }
}

fn distribution(mut values: Vec<f64>) -> serde_json::Value {
    values.sort_by(f64::total_cmp);
    let at = |q: f64| values[((values.len() - 1) as f64 * q).round() as usize];
    serde_json::json!({"p50": at(0.5), "p95": at(0.95), "max": at(1.0)})
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (meter, fixtures) = (
        Meter {
            server: args[0].parse()?,
            link: args[1].clone(),
        },
        &args[2],
    );
    let samples: usize = args[3].parse()?;

    // Setup includes process startup for ssh, as a user would experience it.
    let start = meter.read(std::process::id());
    let mut terminal: Box<dyn Terminal> = if args[4] == "gmux" {
        Box::new(Gmux::connect(&args[5], &args[6], args[7].parse()?)?)
    } else {
        Box::new(Ssh::connect(&args[5..])?)
    };
    let client = terminal.client_pid();
    terminal.wait(PROMPT)?;
    let mut setup = meter.since(&start, client);
    setup["client_cpu_ms"] = cpu_ms(client).into();
    let mut result = serde_json::json!({"setup": setup});

    // Kernel echo isolates the transports from shell line editing.
    terminal.mark();
    terminal.send(b"seq 500; printf G''O; cat >/dev/null\r")?;
    terminal.wait("GO")?;
    std::thread::sleep(Duration::from_millis(300));
    terminal.pump(Duration::from_millis(1))?;
    let before = meter.read(client);
    let mut latency = Vec::new();
    let mut typed = String::new();
    for index in 0..samples {
        terminal.mark();
        // Type about seven keys per second, varying phase against display pacing.
        let pause = Instant::now() + Duration::from_millis(120 + (index as u64 * 7) % 37);
        while Instant::now() < pause {
            terminal.pump(Duration::from_millis(1))?;
        }
        typed.push((b'a' + (index % 26) as u8) as char);
        let at = Instant::now();
        terminal.send(&typed.as_bytes()[index..])?;
        let expected = if args[4] == "gmux" {
            typed.as_str()
        } else {
            &typed[index..]
        };
        terminal.wait(expected)?;
        latency.push(at.elapsed().as_secs_f64() * 1000.0);
    }
    result["echo"] = meter.since(&before, client);
    result["echo"]["latency_ms"] = distribution(latency);
    result["echo"]["samples"] = samples.into();
    terminal.mark();
    terminal.send(b"\x03")?;
    terminal.wait(PROMPT)?;

    // Interrupt endless output and wait for the prompt to become visible.
    let before = meter.read(client);
    terminal.send(format!("sh {fixtures}/flood.sh\r").as_bytes())?;
    let end = Instant::now() + Duration::from_secs(2);
    while Instant::now() < end {
        terminal.pump(Duration::from_millis(5))?;
    }
    result["flood"] = meter.since(&before, client);
    terminal.mark();
    let at = Instant::now();
    terminal.send(b"\x03")?;
    if terminal.wait(PROMPT).is_err() {
        // Report an unusable session. Later phases would only measure its backlog.
        result["flood"]["interrupt_ms"] = serde_json::Value::Null;
        println!("{result}");
        return Ok(());
    }
    result["flood"]["interrupt_ms"] = (at.elapsed().as_secs_f64() * 1000.0).into();

    for name in ["bulk", "tui"] {
        std::thread::sleep(Duration::from_millis(300));
        terminal.pump(Duration::from_millis(1))?;
        terminal.mark();
        let before = meter.read(client);
        terminal.send(format!("sh {fixtures}/{name}.sh\r").as_bytes())?;
        terminal.wait("DONE")?;
        result[name] = meter.since(&before, client);
        terminal.wait(PROMPT)?;
    }
    result["server_private_kib"] = servers(meter.server)
        .into_iter()
        .map(memory_kib)
        .sum::<u64>()
        .into();
    result["client_private_kib"] = memory_kib(client).into();
    println!("{result}");
    Ok(())
}
