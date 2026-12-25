//! Isolate client scroll latency with a simulated round trip, in milliseconds.
//! Arguments: reply delay in ms (default 100), unix|tcp, ascii|long.
use gmux_client::{ipc, remote::SessionManager};
use gmux_protocol::{
    Cell, Frame, Scrollback,
    compression::{Decoder, Encoder},
    theme::Theme,
    transport::{CachedRows, Metadata, Packet, PaneHeader},
};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::net::UnixStream,
    time::{Duration, Instant},
};

// Count only the calling frontend thread. The simulated daemon and shared I/O
// executor allocate independently and are excluded from reconciliation costs.
struct Counted;
thread_local! {
    static ALLOCATIONS: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}
#[global_allocator]
static ALLOCATOR: Counted = Counted;
fn count_allocation(bytes: usize) {
    let _ = ALLOCATIONS.try_with(|count| {
        let (allocations, allocated_bytes) = count.get();
        count.set((allocations + 1, allocated_bytes + bytes));
    });
}
unsafe impl std::alloc::GlobalAlloc for Counted {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        count_allocation(layout.size());
        unsafe { std::alloc::System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        unsafe { std::alloc::System.dealloc(ptr, layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: std::alloc::Layout) -> *mut u8 {
        count_allocation(layout.size());
        unsafe { std::alloc::System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, size: usize) -> *mut u8 {
        count_allocation(size);
        unsafe { std::alloc::System.realloc(ptr, layout, size) }
    }
}

/// The daemon's side of a connection. TCP streams are compressed.
struct Peer {
    stream: ipc::Stream,
    codec: Option<(Encoder, Decoder)>,
}
impl Peer {
    fn send(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        let Some((encoder, _)) = &mut self.codec else {
            return self.stream.write_all(bytes);
        };
        let mut wire = Vec::new();
        encoder.write(bytes, &mut wire)?;
        encoder.flush(&mut wire)?;
        self.stream.write_all(&wire)
    }
}
/// Commands are small and unpipelined, so one decoded buffer holds each read.
impl Read for Peer {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        let Some((_, decoder)) = &mut self.codec else {
            return self.stream.read(bytes);
        };
        loop {
            let mut wire = [0; 512];
            let count = self.stream.read(&mut wire)?;
            let (consumed, produced) = decoder.read(&wire[..count], bytes)?;
            assert!(consumed == count && produced < bytes.len());
            if count == 0 || produced != 0 {
                return Ok(produced);
            }
        }
    }
}

fn cells(start: u64, rows: usize, long: bool) -> Vec<Cell> {
    (start..start + rows as u64)
        .flat_map(|row| {
            let mut cell = Cell::default();
            let text = row_text(row, long);
            cell.set_text(&text).unwrap();
            std::iter::repeat_n(cell, 80)
        })
        .collect()
}

fn row_text(row: u64, long: bool) -> String {
    if long {
        format!("{row:04}{}", "\u{1d185}".repeat(64))
    } else {
        format!("{row:04}")
    }
}

fn run(cached: bool, rtt: Duration, tcp: bool, long: bool) -> anyhow::Result<serde_json::Value> {
    let (client, server): (ipc::Stream, ipc::Stream) = if tcp {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let client = TcpStream::connect(listener.local_addr()?)?;
        let (server, _) = listener.accept()?;
        client.set_nodelay(true)?;
        server.set_nodelay(true)?;
        (client.into(), server.into())
    } else {
        let (client, server) = UnixStream::pair()?;
        (client.into(), server.into())
    };
    let meta = Metadata {
        id: 1,
        size: (80, 24),
        ..Metadata::default()
    };
    let frame = Frame {
        cols: 80,
        rows: 24,
        scrollback: Scrollback {
            total: 1000,
            offset: 80,
            len: 24,
        },
        ..Frame::default()
    };
    let initial_meta = meta.clone();
    let worker = std::thread::spawn(move || -> anyhow::Result<()> {
        // The attach request precedes compression.
        BufReader::with_capacity(1, server.try_clone()?).read_line(&mut String::new())?;
        let mut server = BufReader::new(Peer {
            stream: server,
            codec: tcp.then(Default::default),
        });
        let mut initial = cells(80, 24, long);
        if cached {
            initial.extend(cells(32, 120, long));
        }
        let packet = Packet::Pane(gmux_protocol::transport::PaneUpdate {
            header: PaneHeader {
                meta: initial_meta.clone(),
                frame: Some(frame),
                rows: (0..24).collect(),
                generation: 1,
                cache: cached.then(|| CachedRows {
                    start: 32,
                    row_flags: vec![0; 120],
                }),
                ..PaneHeader::default()
            },
            cells: initial,
        });
        let mut bytes = Vec::new();
        packet.encode_into(&mut bytes)?;
        server.get_mut().send(&bytes)?;
        let mut line = String::new();
        while server.read_line(&mut line)? != 0 {
            let command: serde_json::Value = serde_json::from_str(&line)?;
            line.clear();
            if command["method"] != "scroll-to" {
                continue;
            }
            std::thread::sleep(rtt);
            let row = command["row"].as_u64().unwrap();
            let packet = Packet::Pane(gmux_protocol::transport::PaneUpdate {
                header: PaneHeader {
                    meta: initial_meta.clone(),
                    frame: Some(Frame {
                        scrollback: Scrollback {
                            offset: row,
                            ..frame.scrollback
                        },
                        ..frame
                    }),
                    generation: 1,
                    scroll_serial: command["serial"].as_u64().unwrap(),
                    rows: (0..24).collect(),
                    ..PaneHeader::default()
                },
                cells: cells(row, 24, long),
            });
            bytes.clear();
            packet.encode_into(&mut bytes)?;
            if server.get_mut().send(&bytes).is_err() {
                break;
            }
        }
        Ok(())
    });
    let mut manager = SessionManager::from_stream(
        ipc::Endpoint::local(),
        gmux_platform::unix::ipc::Wake::new()?,
        gmux_platform::unix::identity::daemon_id()?,
        client,
        true,
    )?;
    manager.install_metadata(&[meta], 0);
    let session = manager.attach(1, &Theme::adwaita(true))?;
    manager.set_subscription([1].into(), false)?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while session.borrow().snapshot().frame.scrollback.offset != 80 {
        manager.poll();
        anyhow::ensure!(Instant::now() < deadline, "Initial viewport timed out");
        std::thread::sleep(Duration::from_micros(100));
    }
    let cache_retained_bytes = session.borrow().scroll_cache_bytes();
    // Keep assertion fixtures outside the measured allocation interval.
    let expected = [row_text(80, long), row_text(81, long)];
    let mut timings = Vec::with_capacity(40);
    let (allocations_before, bytes_before) = ALLOCATIONS.with(|count| count.get());
    for index in 1..=40 {
        let target = 80 + (index % 2) as u64;
        let start = Instant::now();
        session.borrow_mut().scroll_to(target);
        while session.borrow().snapshot().frame.scrollback.offset != target {
            manager.poll();
            anyhow::ensure!(start.elapsed() < Duration::from_secs(3), "Scroll timed out");
            std::thread::sleep(Duration::from_micros(100));
        }
        timings.push(start.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(
            session.borrow().snapshot().cells[0].text(),
            expected[index % 2].as_str()
        );
    }
    let (allocations, allocated_bytes) = ALLOCATIONS.with(|count| count.get());
    let allocations = allocations - allocations_before;
    let allocated_bytes = allocated_bytes - bytes_before;
    timings.sort_by(f64::total_cmp);
    drop(manager);
    worker.join().expect("Scroll responder panicked")?;
    Ok(
        serde_json::json!({ "cached": cached, "samples": timings.len(),
        "median_ms": timings[timings.len()/2], "p95_ms": timings[timings.len()*95/100],
        "cache_retained_bytes": cache_retained_bytes,
        "frontend_allocations": allocations, "frontend_allocated_bytes": allocated_bytes,
        "prefetched_rows": if cached { 120 } else { 0 } }),
    )
}

fn main() -> anyhow::Result<()> {
    let rtt = Duration::from_millis(
        std::env::args()
            .nth(1)
            .as_deref()
            .unwrap_or("100")
            .parse()?,
    );
    let tcp = match std::env::args().nth(2).as_deref().unwrap_or("unix") {
        "unix" => false,
        "tcp" => true,
        _ => anyhow::bail!("Expected unix or tcp"),
    };
    let long = match std::env::args().nth(3).as_deref().unwrap_or("ascii") {
        "ascii" => false,
        "long" => true,
        _ => anyhow::bail!("Expected ascii or long"),
    };
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "simulated_rtt_ms": rtt.as_millis(), "transport": if tcp { "tcp" } else { "unix" },
            "text": if long { "long" } else { "ascii" },
            "uncached": run(false, rtt, tcp, long)?, "cached": run(true, rtt, tcp, long)?
        }))?
    );
    Ok(())
}
