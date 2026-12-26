//! Measure terminal scene preparation and completed rendering work.
//! Run on a native display with `cargo run --release --example renderer-benchmark`.

#[allow(dead_code)]
#[path = "../src/render.rs"]
mod render;
#[allow(dead_code)]
#[path = "../src/renderer.rs"]
mod renderer;

use anyhow::Context as _;
use clap::Parser;
use gmux_protocol::{
    Cell, Frame,
    cells::{decoration, underline},
    theme::Theme,
};
use gtk::{graphene, pango, prelude::*};
use renderer::{Renderer, Scene};
use serde_json::{Value, json};
use std::{path::PathBuf, time::Instant};

// Counts Rust allocations during scene preparation. GTK/Pango/GSK allocations
// are outside this allocator; requested bytes are not retained heap usage.
struct CountingAllocator;
static COUNT_ALLOCATIONS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static ALLOCATIONS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static ALLOCATED_BYTES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
unsafe impl std::alloc::GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        count_allocation(layout.size());
        unsafe { std::alloc::System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        unsafe { std::alloc::System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, size: usize) -> *mut u8 {
        count_allocation(size);
        unsafe { std::alloc::System.realloc(ptr, layout, size) }
    }
}
fn count_allocation(size: usize) {
    use std::sync::atomic::Ordering::Relaxed;
    if COUNT_ALLOCATIONS.load(Relaxed) {
        ALLOCATIONS.fetch_add(1, Relaxed);
        ALLOCATED_BYTES.fetch_add(size, Relaxed);
    }
}
#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

#[derive(Parser)]
struct Options {
    #[arg(long, default_value_t = 60)]
    frames: usize,
    /// Measure changing linear and rectangular selections over unchanged text.
    #[arg(long)]
    selection: bool,
    /// Alternate retained text phases with no, sparse, dense and alternating blink.
    #[arg(long)]
    blink: bool,
    #[arg(long, default_value_t = 120)]
    cols: u16,
    #[arg(long, default_value_t = 40)]
    rows: u16,
    #[arg(long, default_value = "Monospace 12")]
    font: String,
    #[arg(long, default_value = "artifacts/renderer-benchmark")]
    output: PathBuf,
}

fn summary(mut samples: Vec<f64>) -> Value {
    samples.sort_by(f64::total_cmp);
    json!({"median_ms": samples[samples.len() / 2], "p95_ms": samples[(samples.len() * 95 / 100).min(samples.len() - 1)]})
}

fn cell(text: &str, fg: [u8; 3], bg: [u8; 3], flags: u8) -> Cell {
    let mut cell = Cell {
        fg,
        bg,
        flags,
        ..Cell::default()
    };
    cell.set_text(text).unwrap();
    cell
}

fn fixture(cols: u16, rows: u16, theme: Theme, mixed: bool) -> Vec<Cell> {
    let mut cells = Vec::with_capacity(cols as usize * rows as usize);
    let ascii =
        b"2026-10-02 12:34:56 INFO worker: received request and completed task successfully | ";
    let unicode = [
        "界",
        "e\u{301}",
        "👩‍💻",
        "┃",
        "▀",
        "▄",
        "▚",
        "░",
        "▒",
        "▓",
        "█",
        "┼",
    ];
    for y in 0..rows as usize {
        let mut x = 0;
        while x < cols as usize {
            let fg = theme.palette[1 + (x / 20 + y / 4) % 7];
            let flags = if mixed { [0, 1, 2, 4, 0, 16][y % 6] } else { 0 };
            if mixed && x % 18 < 2 && x + 1 < cols as usize {
                let text = unicode[(x / 18 + y) % unicode.len()];
                cells.push(cell(text, fg, theme.background, flags));
                x += 1;
                if text == "界" || text == "👩‍💻" {
                    cells.push(cell("", fg, theme.background, flags | 64));
                    x += 1;
                }
            } else {
                let text = (ascii[(x + y) % ascii.len()] as char).to_string();
                cells.push(cell(&text, fg, theme.background, flags));
                x += 1;
            }
        }
    }
    if mixed {
        for (index, cell) in cells.iter_mut().enumerate() {
            if (index / cols as usize) % 6 == 4 {
                cell.decoration = underline::SINGLE;
            }
        }
    }
    cells
}

fn main() -> anyhow::Result<()> {
    let options = Options::parse();
    anyhow::ensure!((10..=300).contains(&options.frames), "Use 10 to 300 frames");
    anyhow::ensure!(
        (20..=240).contains(&options.cols) && (8..=100).contains(&options.rows),
        "Grid is outside benchmark limits"
    );
    std::fs::create_dir_all(&options.output)?;
    gtk::init()?;
    let window = gtk::Window::builder()
        .title("Gmux renderer benchmark")
        .build();
    window.present();
    let gpu = window.renderer().context("Window has no renderer")?;
    let context = window.pango_context();
    let font = pango::FontDescription::from_string(&options.font);
    let measure = pango::Layout::new(&context);
    measure.set_font_description(Some(&font));
    measure.set_text("M");
    let (cw, ch) = measure.pixel_size();
    let metrics = (cw.max(1) as f64, (ch + 2).max(1) as f64);
    let width = (options.cols as f64 * metrics.0) as i32;
    let height = (options.rows as f64 * metrics.1) as i32;
    let viewport = graphene::Rect::new(0.0, 0.0, width as f32, height as f32);
    let theme = Theme::adwaita(true);
    let frame = Frame {
        cols: options.cols,
        rows: options.rows,
        background: theme.background,
        foreground: theme.foreground,
        cursor: theme.cursor,
        ..Frame::default()
    };
    let mut results = Vec::new();
    for fixture_name in [
        "ascii",
        "mixed",
        "tui",
        "fallback",
        "ligatures",
        "unique",
        "decorations",
        "rtl",
    ] {
        let workloads: &[&str] = if options.blink {
            &[
                "no-blink",
                "sparse-blink",
                "dense-blink",
                "alternating-blink",
            ]
        } else if options.selection {
            &["linear-selection", "rectangle-selection"]
        } else {
            &[
                "static",
                "single-row",
                "full-screen",
                "all-rows",
                "cursor-blink",
            ]
        };
        for &workload in workloads {
            let mut renderer = Renderer::new();
            let tui = fixture_name == "tui";
            let mut cells = fixture(
                options.cols,
                options.rows,
                theme,
                !tui && !matches!(fixture_name, "ascii" | "rtl"),
            );
            if fixture_name == "rtl" {
                for row in cells.chunks_exact_mut(options.cols as usize) {
                    for (target, ch) in row
                        .iter_mut()
                        .skip(4)
                        .zip("العربية 123 السلام عليكم".chars())
                    {
                        *target = cell(
                            ch.encode_utf8(&mut [0; 4]),
                            theme.foreground,
                            theme.background,
                            0,
                        );
                    }
                }
            }
            if fixture_name == "ligatures" {
                let code = b"fn main() -> bool { a != b && c <= d || x === y; foo => bar; } ";
                for (index, target) in cells.iter_mut().enumerate() {
                    let x = index % options.cols as usize;
                    let y = index / options.cols as usize;
                    *target = cell(
                        &(code[(x + y) % code.len()] as char).to_string(),
                        theme.palette[1 + y % 7],
                        theme.background,
                        0,
                    );
                }
            }
            if fixture_name == "fallback" {
                for (index, cell) in cells.iter_mut().enumerate() {
                    let x = index % options.cols as usize;
                    let y = index / options.cols as usize;
                    *cell = self::cell(
                        ["a", "b", "c", "界", "", "🙂", "", " "][x % 8],
                        theme.palette[1 + y % 7],
                        theme.background,
                        if matches!(x % 8, 4 | 6) { 64 } else { 0 },
                    );
                }
            }
            if tui {
                let cols = options.cols as usize;
                let rows = options.rows as usize;
                for (index, target) in cells.iter_mut().enumerate() {
                    let x = index % cols;
                    let y = index / cols;
                    target.bg = if y == 0 || y == rows - 1 {
                        theme.palette[4]
                    } else if y.is_multiple_of(10) {
                        theme.palette[8]
                    } else if x < cols / 3 {
                        [30, 45, 55]
                    } else {
                        theme.background
                    };
                    let border = match (x, y) {
                        (0, 0) => "╭",
                        (0, y) if y == rows - 1 => "╰",
                        (x, 0) if x == cols - 1 => "╮",
                        (x, y) if x == cols - 1 && y == rows - 1 => "╯",
                        (_, y) if y == 0 || y == rows - 1 => "─",
                        (x, _) if x == 0 || x == cols - 1 => "│",
                        _ => continue,
                    };
                    *target = cell(border, theme.foreground, target.bg, 0);
                }
            }
            if fixture_name == "decorations" {
                for (index, cell) in cells.iter_mut().enumerate() {
                    cell.decoration = underline::STYLES[(index / options.cols as usize) % 5]
                        | decoration::OVERLINE
                        | decoration::UNDERLINE_COLOR;
                    cell.underline_color = theme.palette[1 + (index / options.cols as usize) % 7];
                }
            }
            for (index, cell) in cells.iter_mut().enumerate() {
                if match workload {
                    "sparse-blink" => index == (options.rows as usize / 2) * options.cols as usize,
                    "dense-blink" => true,
                    "alternating-blink" => index % 2 == 0,
                    _ => false,
                } {
                    cell.flags |= gmux_protocol::cells::flags::BLINK;
                }
            }
            let highlights = vec![0; cells.len()];
            let mut prepare = Vec::new();
            let mut complete = Vec::new();
            let mut total = Vec::new();
            let mut rebuilt_rows = 0;
            let mut expected_rebuilt_rows = 0;
            let mut new_text_nodes = 0;
            let mut cached_shapes = 0;
            let mut cached_shape_bytes = 0;
            let mut allocations = 0;
            let mut allocated_bytes = 0;
            let mut bidi = None;
            let mut pixels = vec![0; width as usize * height as usize * 4];
            for iteration in 0..options.frames + 5 {
                let text_changed = !options.blink
                    && !options.selection
                    && !matches!(workload, "static" | "cursor-blink");
                if text_changed {
                    if workload == "full-screen" {
                        cells.rotate_left(options.cols as usize);
                    }
                    let inset = usize::from(tui);
                    let y = if workload == "single-row" {
                        inset
                    } else {
                        options.rows as usize - 1
                    };
                    {
                        let index = y * options.cols as usize + options.cols as usize - 1 - inset;
                        // Keep updates distinct when a scrolled row returns
                        // after the alphabet's 26-character cycle.
                        let mut fg = theme.foreground;
                        fg[0] = fg[0].wrapping_add((iteration / 26) as u8);
                        cells[index] = cell(
                            &((b'a' + (iteration % 26) as u8) as char).to_string(),
                            fg,
                            theme.background,
                            0,
                        );
                    }
                    if workload == "all-rows" {
                        for y in 0..options.rows as usize {
                            let index = y * options.cols as usize + inset;
                            if tui && (y == 0 || y == options.rows as usize - 1) {
                                cells[index].fg[0] = iteration as u8;
                                continue;
                            }
                            cells[index] = cell(
                                &((b'a' + (iteration % 26) as u8) as char).to_string(),
                                theme.foreground,
                                theme.background,
                                0,
                            );
                        }
                    }
                    if fixture_name == "unique" {
                        let rows = if workload == "all-rows" {
                            0..options.rows as usize
                        } else {
                            y..y + 1
                        };
                        for y in rows {
                            let word = format!("{:016x}", iteration * options.rows as usize + y);
                            for (x, ch) in word.chars().enumerate() {
                                cells[y * options.cols as usize + x] = cell(
                                    &ch.to_string(),
                                    theme.foreground,
                                    theme.background,
                                    (y % 4) as u8,
                                );
                            }
                        }
                    }
                }
                let mut frame = frame;
                if workload == "cursor-blink" {
                    frame.cursor_visible = (iteration % 2) as u8;
                    frame.cursor_style = 1;
                    frame.cursor_x = options.cols / 2;
                    frame.cursor_y = options.rows / 2;
                }
                let selection_column = 2 + iteration % (options.cols as usize - 3);
                let started = Instant::now();
                let snapshot = gtk::Snapshot::new();
                ALLOCATIONS.store(0, std::sync::atomic::Ordering::Relaxed);
                ALLOCATED_BYTES.store(0, std::sync::atomic::Ordering::Relaxed);
                COUNT_ALLOCATIONS.store(true, std::sync::atomic::Ordering::Relaxed);
                if iteration == 0 || text_changed {
                    bidi = gmux_protocol::bidi::Grid::update(
                        options.cols as usize,
                        &cells,
                        bidi.as_ref(),
                    );
                }
                let scene = Scene {
                    frame,
                    cells: &cells,
                    graphics: None,
                    bidi: bidi.as_deref(),
                    metrics,
                    scale: 1.0,
                    origin: (0.0, 0.0),
                    width,
                    height,
                    theme,
                    selection: if options.selection {
                        let end = u64::from(options.rows - 1) * u64::from(options.cols)
                            + selection_column as u64;
                        Some(if workload == "rectangle-selection" {
                            gmux_protocol::selection::Selection::rectangle(1, end, options.cols)
                        } else {
                            gmux_protocol::selection::Selection::linear(1, end)
                        })
                    } else {
                        None
                    },
                    hovered_link: None,
                    matches: &highlights,
                    focused: workload == "cursor-blink",
                    exited: false,
                    text_blink_visible: !options.blink || iteration % 2 == 0,
                };
                let stats = renderer.snapshot(&snapshot, &scene, &font, &context);
                let node = snapshot.to_node().unwrap();
                COUNT_ALLOCATIONS.store(false, std::sync::atomic::Ordering::Relaxed);
                let frame_allocations = ALLOCATIONS.load(std::sync::atomic::Ordering::Relaxed);
                let frame_bytes = ALLOCATED_BYTES.load(std::sync::atomic::Ordering::Relaxed);
                let prepared = started.elapsed().as_secs_f64() * 1000.0;
                let gpu_started = Instant::now();
                let texture = gpu.render_texture(&node, Some(&viewport));
                // Download forces GPU completion. Command submission alone is
                // not a valid comparison with Cairo's CPU painting time.
                texture.download(&mut pixels, width as usize * 4);
                let rendered = gpu_started.elapsed().as_secs_f64() * 1000.0;
                if iteration >= 5 {
                    let expected = match workload {
                        "static" | "no-blink" | "sparse-blink" | "dense-blink"
                        | "alternating-blink" => 0,
                        "single-row" => 1,
                        "all-rows" => options.rows as usize,
                        // Moving from a wide glyph's head to its spacer tail
                        // keeps exactly the same cells selected in that row.
                        "rectangle-selection" if selection_column != 2 => cells
                            .chunks(options.cols as usize)
                            .filter(|row| row[selection_column].flags & 64 == 0)
                            .count(),
                        "rectangle-selection" => options.rows as usize,
                        _ => 1,
                    };
                    assert_eq!(
                        stats.rebuilt_rows, expected,
                        "Row cache invalidation in {workload}"
                    );
                    expected_rebuilt_rows += expected;
                    if options.blink {
                        assert_eq!(
                            (stats.background_rows, stats.text_nodes),
                            (0, 0),
                            "Blink must retain every node"
                        );
                    }
                    allocations += frame_allocations;
                    allocated_bytes += frame_bytes;
                    prepare.push(prepared);
                    complete.push(rendered);
                    total.push(prepared + rendered);
                    rebuilt_rows += stats.rebuilt_rows;
                    new_text_nodes += stats.text_nodes;
                    cached_shapes = stats.cached_shapes;
                    cached_shape_bytes = stats.cached_shape_bytes;
                }
                if iteration == options.frames + 4 {
                    let name = format!("{fixture_name}-{workload}-gsk");
                    texture.save_to_png(options.output.join(format!("{name}.png")))?;
                    node.write_to_file(options.output.join(format!("{name}.node")))?;
                }
            }
            let result = json!({"fixture": fixture_name, "workload": workload, "terminal_renderer": "gsk",
                    "prepare": summary(prepare), "render_and_download": summary(complete), "total": summary(total),
                    "rebuilt_rows": rebuilt_rows, "expected_rebuilt_rows": expected_rebuilt_rows, "new_text_nodes": new_text_nodes,
                    "rust_allocations_per_frame": allocations as f64 / options.frames as f64,
                    "rust_allocated_bytes_per_frame": allocated_bytes as f64 / options.frames as f64,
                    "cached_shapes": cached_shapes, "cached_shape_bytes": cached_shape_bytes});
            println!("{result}");
            results.push(result);
        }
    }
    let report = json!({"gtk_renderer": gpu.type_().name(),
        "gtk_version": format!("{}.{}.{}", gtk::major_version(), gtk::minor_version(), gtk::micro_version()),
        "font": font.to_string(), "cols": options.cols, "rows": options.rows, "metrics": metrics,
        "width": width, "height": height, "frames": options.frames, "warmup_frames": 5, "results": results});
    std::fs::write(
        options.output.join("results.json"),
        serde_json::to_string_pretty(&report)?,
    )?;
    window.close();
    gpu.unrealize();
    Ok(())
}
