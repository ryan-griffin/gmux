use crate::scrollback::MAX_PANE_BYTES;
use gmux_protocol::{
    glyphs::Glyphs,
    model::CursorStyle,
    selection::{Selection, Shape},
    theme::Theme,
    transport::{KeyAction, KeyLayout, Notification, SelectionAdjustment, SelectionMode},
};
use std::{
    ffi::{CString, c_void},
    ptr::NonNull,
    rc::Rc,
};

// Generated declarations and compile-time layout checks for our C shim.
mod ffi {
    include!(concat!(env!("OUT_DIR"), "/ghostty_bridge.rs"));
}
use ffi::Frame;
pub(crate) use ffi::GmuxMemoryUsage as MemoryUsage;
use ffi::*;
use gmux_protocol::Cell;

/// The native bridge lends one complete cell for this synchronous call.
unsafe extern "C" fn capture_cell(ud: *mut c_void, index: usize, raw: *const GmuxCell) -> bool {
    let cells = unsafe { &mut *ud.cast::<&mut [Cell]>() };
    let Some(cell) = cells.get_mut(index) else {
        return false;
    };
    let raw = unsafe { &*raw };
    if raw.text_len > gmux_protocol::cells::MAX_GRAPHEME_BYTES || raw.text.is_null() {
        return false;
    }
    let bytes = unsafe { std::slice::from_raw_parts(raw.text, raw.text_len) };
    if cell.set_text_bytes(bytes).is_err() {
        return false;
    }
    cell.fg = raw.fg;
    cell.bg = raw.bg;
    cell.flags = raw.flags;
    cell.decoration = raw.decoration;
    cell.underline_color = raw.underline_color;
    true
}
const _: () = assert!(GMUX_GRAPHEME_MAX_CODEPOINTS == 65);
const _: () = assert!(GMUX_GRAPHEME_MAX_BYTES as usize == gmux_protocol::cells::MAX_GRAPHEME_BYTES);

#[path = "engine/glyphs.rs"]
mod glyphs;
use glyphs::{GlyphState, glyph_hold};
#[path = "engine/graphics.rs"]
mod graphics;
pub(crate) mod kitty_media;
pub(crate) use graphics::{GraphicsBudget, GraphicsLayout, GraphicsViewport, ImageSource};
use graphics::{GraphicsState, capture_hold};

#[cfg(test)]
#[path = "engine/selection_tests.rs"]
mod selection_tests;

#[cfg(test)]
#[path = "engine/view_resource_tests.rs"]
mod view_resource_tests;

#[cfg(test)]
#[path = "engine/retention_tests.rs"]
mod retention_tests;

#[path = "engine/copy_html.rs"]
mod copy_html;
mod export;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CompressionResult {
    Unsupported,
    Pending,
    Complete,
}

const _: () = assert!(GMUX_MAX_GRID_AXIS as usize == gmux_protocol::viewport::MAX_AXIS);
const _: () = assert!(GMUX_MAX_GRID_CELLS as usize == gmux_protocol::viewport::MAX_CELLS);

#[derive(Default)]
struct Events {
    replies: Vec<u8>,
    notifications: Vec<Notification>,
    title_changed: bool,
    directory_changed: bool,
    progress: crate::progress::RetainedProgress,
    program_status: crate::program_status::Records,
    clipboard: Vec<gmux_protocol::clipboard::Write>,
    clipboard_bytes: usize,
    read_enabled: bool,
    read_request: Option<gmux_protocol::clipboard::ReadRequest>,
    read_tokens: f64,
    read_refill: Option<std::time::Instant>,
    command: gmux_protocol::shell::CommandState,
    command_starts: u8,
    prompt_seen: bool,
    resize_request: Option<(u16, u16)>,
    glyphs: GlyphState,
    graphics: GraphicsState,
}
const MAX_CLIPBOARD_EVENTS: usize = 64;
const _: () =
    assert!(GMUX_CLIPBOARD_MAX_BYTES as usize == gmux_protocol::clipboard::MAX_APPLICATION_BYTES);
const _: () =
    assert!(GMUX_CLIPBOARD_MAX_CONTENTS as usize == gmux_protocol::clipboard::MAX_REPRESENTATIONS);

unsafe extern "C" fn clipboard_write(
    ud: *mut c_void,
    destination: u8,
    contents: *const GmuxClipboardContent,
    count: usize,
) -> i32 {
    use gmux_protocol::clipboard::{self, Destination, InvalidOffer, Offer, Representation, Write};
    let events = unsafe { &mut *ud.cast::<Events>() };
    if count > clipboard::MAX_REPRESENTATIONS || (count > 0 && contents.is_null()) {
        return GMUX_CLIPBOARD_INVALID as i32;
    }
    if events.clipboard.len() >= MAX_CLIPBOARD_EVENTS {
        return GMUX_CLIPBOARD_BUSY as i32;
    }
    let destination = match u32::from(destination) {
        GMUX_CLIPBOARD_STANDARD => Destination::Clipboard,
        GMUX_CLIPBOARD_PRIMARY => Destination::Primary,
        _ => return GMUX_CLIPBOARD_INVALID as i32,
    };
    // C has bounded and checked these slices. Keep upstream layouts in C and
    // inspect the complete borrowed offer before allocating or queuing anything.
    let mut borrowed = [("", &[][..]); clipboard::MAX_REPRESENTATIONS];
    let mut len = 0;
    for (index, content) in (0..count).map(|i| (i, unsafe { &*contents.add(i) })) {
        if content.mime.len > "text/plain;charset=utf-8".len() {
            return GMUX_CLIPBOARD_UNSUPPORTED as i32;
        }
        if content.mime.ptr.is_null() || (content.data.len > 0 && content.data.ptr.is_null()) {
            return GMUX_CLIPBOARD_INVALID as i32;
        }
        if content.data.len > clipboard::MAX_APPLICATION_BYTES - len {
            return GMUX_CLIPBOARD_INVALID as i32;
        }
        len += content.data.len;
        let mime = unsafe { std::slice::from_raw_parts(content.mime.ptr, content.mime.len) };
        let Ok(mime) = std::str::from_utf8(mime) else {
            return GMUX_CLIPBOARD_UNSUPPORTED as i32;
        };
        let data = if content.data.len == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(content.data.ptr, content.data.len) }
        };
        borrowed[index] = (mime, data);
    }
    // Capacity admission precedes UTF-8/NUL scans of a potentially large value.
    if len > clipboard::MAX_APPLICATION_BYTES - events.clipboard_bytes {
        return GMUX_CLIPBOARD_BUSY as i32;
    }
    if count != 0 {
        match clipboard::validate_representations(
            borrowed[..count].iter().copied(),
            clipboard::MAX_APPLICATION_BYTES,
        ) {
            Ok(_) => {}
            Err(InvalidOffer::Unsupported) => return GMUX_CLIPBOARD_UNSUPPORTED as i32,
            Err(InvalidOffer::InvalidData) => return GMUX_CLIPBOARD_INVALID as i32,
        }
    }
    let content = (count != 0).then(|| {
        Offer(
            borrowed[..count]
                .iter()
                .map(|(mime, data)| Representation {
                    mime: (*mime).into(),
                    data: data.to_vec(),
                })
                .collect(),
        )
    });
    events.clipboard_bytes += len;
    events.clipboard.push(Write {
        destination,
        content,
    });
    GMUX_CLIPBOARD_SUCCESS as i32
}
unsafe extern "C" fn clipboard_read(ud: *mut c_void, request: *const GmuxClipboardRead) -> i32 {
    use gmux_protocol::clipboard::{Destination, ReadRequest, valid_mime};
    let events = unsafe { &mut *ud.cast::<Events>() };
    let request = unsafe { &*request };
    if !events.read_enabled {
        return GMUX_CLIPBOARD_UNSUPPORTED as i32;
    }
    if events.read_request.is_some() || request.count > 4 {
        return GMUX_CLIPBOARD_BUSY as i32;
    }
    let now = std::time::Instant::now();
    let previous = events.read_refill.replace(now);
    events.read_tokens = previous.map_or(4.0, |t| {
        (events.read_tokens + now.duration_since(t).as_secs_f64()).min(4.0)
    });
    if events.read_tokens < 1.0 {
        return GMUX_CLIPBOARD_BUSY as i32;
    }
    let mimes = unsafe { std::slice::from_raw_parts(request.mimes, request.count) };
    let names: Result<Vec<_>, _> = mimes
        .iter()
        .map(|m| std::str::from_utf8(unsafe { std::slice::from_raw_parts(m.ptr, m.len) }))
        .collect();
    let Ok(names) = names else {
        return GMUX_CLIPBOARD_BUSY as i32;
    };
    if names.iter().any(|m| !valid_mime(m)) {
        return GMUX_CLIPBOARD_BUSY as i32;
    }
    if request.id != 0 {
        events.read_tokens -= 1.0;
        let name = unsafe { std::slice::from_raw_parts(request.name.ptr, request.name.len) };
        events.read_request = Some(ReadRequest {
            id: request.id,
            destination: if u32::from(request.destination) == GMUX_CLIPBOARD_PRIMARY {
                Destination::Primary
            } else {
                Destination::Clipboard
            },
            mimes: names.into_iter().map(str::to_owned).collect(),
            list: request.list,
            name: String::from_utf8_lossy(name).into_owned(),
            granted: request.granted,
            epoch: None,
            paste_serial: None,
        });
    }
    GMUX_CLIPBOARD_SUCCESS as i32
}

unsafe extern "C" fn event(ud: *mut c_void, kind: i32, data: *const u8, len: usize) {
    // The C engine calls synchronously on the thread owning the session.
    // Its userdata is a stable Box owned by Engine, valid until gmux_engine_free.
    let events = unsafe { &mut *ud.cast::<Events>() };
    // Read byte payloads lazily; semantic reports contain C struct padding.
    let bytes = || {
        if len == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(data, len) }
        }
    };
    match kind {
        0 => events.replies.extend_from_slice(bytes()),
        1 if len == std::mem::size_of::<GmuxNotificationEvent>() => {
            let n = unsafe { &*data.cast::<GmuxNotificationEvent>() };
            let field = |ptr, len| {
                if len == 0 {
                    return Box::<str>::default();
                }
                let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
                String::from_utf8_lossy(bytes).into()
            };
            events.notifications.push(Notification::new(
                field(n.title, n.title_len),
                field(n.body, n.body_len),
            ));
        }
        2 => events.title_changed = true,
        3 => events.directory_changed = true,
        4 if len == 2 => {
            let bytes = bytes();
            use gmux_protocol::progress::ProgressState;
            let state = match u32::from(bytes[0]) {
                GMUX_PROGRESS_INACTIVE => ProgressState::Inactive,
                GMUX_PROGRESS_DETERMINATE => ProgressState::Determinate,
                GMUX_PROGRESS_ERROR => ProgressState::Error,
                GMUX_PROGRESS_INDETERMINATE => ProgressState::Indeterminate,
                GMUX_PROGRESS_PAUSED => ProgressState::Paused,
                _ => return,
            };
            let percentage = (bytes[1] <= 100).then_some(bytes[1]);
            events
                .progress
                .report(state, percentage, std::time::Instant::now());
        }
        5 if len == std::mem::size_of::<GmuxCommandEvent>() => {
            // The report and command text are borrowed only for this call.
            let report = unsafe { &*data.cast::<GmuxCommandEvent>() };
            use gmux_protocol::shell::CommandPhase;
            let state = &mut events.command;
            match report.kind {
                1 | 2 => {
                    events.prompt_seen = true;
                    if state.phase == CommandPhase::Running {
                        state.last_exit_code = None;
                    }
                    state.phase = if report.kind == 1 {
                        CommandPhase::Prompt
                    } else {
                        CommandPhase::Input
                    };
                    state.command = None;
                    state.command_truncated = false;
                }
                3 => {
                    if state.phase != CommandPhase::Running {
                        state.command = None;
                        state.command_truncated = false;
                    }
                    events.command_starts = events.command_starts.saturating_add(1);
                    state.phase = CommandPhase::Running;
                    if report.command_len > 0 && !report.command.is_null() {
                        let len = report.command_len.min(4096);
                        let text = unsafe { std::slice::from_raw_parts(report.command, len) };
                        // Do not split the last UTF-8 character at the byte cap.
                        let text = match std::str::from_utf8(text) {
                            Ok(text) => text,
                            Err(error) => {
                                std::str::from_utf8(&text[..error.valid_up_to()]).unwrap()
                            }
                        };
                        state.command_truncated = text.len() < report.command_len;
                        state.command = Some(text.to_owned());
                    }
                }
                4 => {
                    if !matches!(state.phase, CommandPhase::Running | CommandPhase::Complete) {
                        state.command = None;
                        state.command_truncated = false;
                    }
                    state.phase = CommandPhase::Complete;
                    state.last_exit_code = report.has_exit_code.then_some(report.exit_code);
                }
                _ => {}
            }
        }
        6 => {
            events.command = Default::default();
            events.title_changed = true;
            events.directory_changed = true;
        }
        7 if len == std::mem::size_of::<GmuxProgramStatusEvent>() => {
            use gmux_protocol::program_status::{Kind, State};
            let report = unsafe { &*data.cast::<GmuxProgramStatusEvent>() };
            // All strings have been validated and decoded by the pinned parser.
            // Copy during this synchronous callback, never queue borrowed data.
            let text = |value: &GmuxText| -> &str {
                if value.len == 0 {
                    return "";
                }
                let bytes = unsafe { std::slice::from_raw_parts(value.ptr, value.len) };
                std::str::from_utf8(bytes).unwrap_or("")
            };
            let id = text(&report.id);
            if report.state == 5 {
                events.program_status.clear(id);
                return;
            }
            let state = match report.state {
                0 => State::Idle,
                1 => State::Working,
                2 => State::Done,
                3 => State::Blocked,
                4 => State::Error,
                _ => return,
            };
            events.program_status.report(crate::program_status::Report {
                id,
                state,
                kind: match report.kind {
                    1 => Some(Kind::Permission),
                    2 => Some(Kind::Question),
                    3 => Some(Kind::Auth),
                    _ => None,
                },
                progress: u8::try_from(report.progress).ok(),
                app: (!text(&report.app).is_empty()).then(|| text(&report.app)),
                title: text(&report.title),
                message: text(&report.message),
            });
        }
        8 => events.program_status.end_execution(),
        9 if len == std::mem::size_of::<GmuxResizeEvent>() => {
            let size = unsafe { &*data.cast::<GmuxResizeEvent>() };
            if size.cols != 0 || size.rows != 0 {
                events.resize_request = Some((size.cols, size.rows));
            }
        }
        _ => {}
    }
}

pub struct Engine {
    pub(crate) revision: u64,
    snapshot_revision: u64,
    pub(crate) history: GmuxHistory,
    raw: NonNull<GmuxEngine>,
    graphics_budget: Option<Rc<GraphicsBudget>>,
    events: Box<Events>,
    pub frame: Frame,
    pub cells: Vec<Cell>,
    pub row_flags: Vec<u8>,
    pub hyperlinks: gmux_protocol::hyperlinks::Hyperlinks,
    held_cells: Vec<Cell>,
    held_row_flags: Vec<u8>,
    held_hyperlinks: gmux_protocol::hyperlinks::Hyperlinks,
    link_revision: u64,
    held_link_revision: u64,
    size: (u16, u16),
    find: crate::search::HistorySearch,
    find_row: Vec<Cell>,
    retention_revision: u64,
    pty_password_input: bool,
}

pub(crate) const MAX_VIEWS: usize = 256;
pub(crate) const MAX_VIEW_NATIVE_BYTES: usize = 128 * 1024 * 1024;
pub(crate) const MAX_GRAPHICS_HOLD_BYTES: usize = 128 * 1024 * 1024;
/// The Rc outlives every native allocator and view registered in this pool.
pub(crate) struct ViewResources {
    raw: NonNull<GmuxViewBudget>,
    pub(crate) search: crate::search::SearchBudget,
    graphics_hold: Rc<std::cell::Cell<usize>>,
}
impl Default for ViewResources {
    fn default() -> Self {
        Self::new(MAX_VIEW_NATIVE_BYTES, MAX_VIEWS)
    }
}
impl ViewResources {
    fn new(bytes: usize, views: usize) -> Self {
        Self {
            raw: NonNull::new(unsafe { gmux_engine_view_budget_new(bytes, views) })
                .expect("view budget"),
            search: Default::default(),
            graphics_hold: Default::default(),
        }
    }
    pub(crate) fn render_bytes(&self) -> usize {
        unsafe { gmux_engine_view_budget_bytes(self.raw.as_ptr()) }
    }
    pub(crate) fn native_reserved(&self) -> usize {
        unsafe { gmux_engine_view_budget_reserved(self.raw.as_ptr()) }
    }
    pub(crate) fn count(&self) -> usize {
        unsafe { gmux_engine_view_budget_count(self.raw.as_ptr()) }
    }
    pub(crate) fn graphics_hold_bytes(&self) -> usize {
        self.graphics_hold.get()
    }
    #[cfg(test)]
    pub(crate) fn set_graphics_hold_bytes(&self, bytes: usize) {
        self.graphics_hold.set(bytes);
    }
}
impl Drop for ViewResources {
    fn drop(&mut self) {
        unsafe { gmux_engine_view_budget_free(self.raw.as_ptr()) }
    }
}

/// Presentation state for one client, independent of the PTY and terminal modes.
pub(crate) struct EngineView {
    _resources: Rc<ViewResources>,
    raw: NonNull<GmuxView>,
    held_frame: Frame,
    graphics: Rc<std::cell::RefCell<graphics::Snapshot>>,
    find: crate::search::HistorySearch,
    find_row: Vec<Cell>,
    retention_revision: u64,
}
impl EngineView {
    pub(crate) fn disable_graphics(&self) {
        unsafe { gmux_engine_view_graphics_data(self.raw.as_ptr(), std::ptr::null_mut()) };
    }
    pub(crate) fn set_graphics_viewport(&mut self, geometry: GraphicsViewport) {
        self.graphics.borrow_mut().geometry = geometry;
        let [width, height] = geometry.cell_pixels;
        let [subpixel_width, subpixel_height] = geometry.cell_subpixels.unwrap_or_default();
        unsafe {
            gmux_engine_view_graphics_size(
                self.raw.as_ptr(),
                width,
                height,
                subpixel_width,
                subpixel_height,
            )
        };
    }
    pub(crate) fn check_resources(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !unsafe { gmux_engine_view_failed(self.raw.as_ptr()) },
            "Terminal view snapshot memory limit reached"
        );
        Ok(())
    }
    pub(crate) fn memory_size(&self) -> usize {
        size_of::<Self>()
            + self.find.memory_size()
            + self.find_row.capacity() * size_of::<Cell>()
            + self.find_row.iter().map(Cell::heap_bytes).sum::<usize>()
            + self.graphics.borrow().memory_size()
            + unsafe { gmux_engine_view_memory(self.raw.as_ptr()) }
    }

    pub(crate) fn set_active(&mut self, active: bool) {
        unsafe { gmux_engine_view_set_active(self.raw.as_ptr(), active) }
        if !active {
            self.graphics.borrow_mut().clear();
        }
    }
    pub(crate) fn render_captured(&self) -> bool {
        unsafe { gmux_engine_view_captured(self.raw.as_ptr()) }
    }
    pub(crate) fn shows_images(&self, changed: &[u32]) -> bool {
        self.graphics.borrow().live.shows_images(changed)
    }
    pub(crate) fn set_theme(&mut self, theme: &Theme) {
        unsafe {
            gmux_engine_view_theme(
                self.raw.as_ptr(),
                theme.background.as_ptr(),
                theme.foreground.as_ptr(),
                theme.cursor.as_ptr(),
                theme.palette.as_ptr().cast(),
                theme.dark,
            )
        }
    }
    pub(crate) fn set_cursor_blink(&mut self, blink: bool) -> anyhow::Result<()> {
        let result = unsafe { gmux_engine_view_cursor_blink(self.raw.as_ptr(), blink) };
        anyhow::ensure!(
            result == 0,
            "Ghostty view cursor blink update failed ({result})"
        );
        Ok(())
    }
    pub(crate) fn set_cursor_style(&mut self, style: CursorStyle) -> anyhow::Result<()> {
        let result = unsafe { gmux_engine_view_cursor_style(self.raw.as_ptr(), style as u8) };
        anyhow::ensure!(
            result == 0,
            "Ghostty view cursor style update failed ({result})"
        );
        Ok(())
    }
    pub(crate) fn find_pending(&self) -> bool {
        self.find.pending || self.find.dirty
    }
    pub(crate) fn invalidate(&mut self) {
        self.find.invalidate();
    }
    pub(crate) fn restart_find(&mut self) {
        self.find.restart();
    }
}
use gmux_protocol::cells::viewport_text;
impl Drop for EngineView {
    fn drop(&mut self) {
        unsafe { gmux_engine_view_free(self.raw.as_ptr()) }
    }
}
fn native_retention_limits(
    limits: gmux_protocol::retention::ScrollbackLimits,
) -> anyhow::Result<GmuxRetentionLimits> {
    let (max_bytes, max_lines) = limits.resolve_values()?;
    let limit = |value: Option<usize>| GmuxRetentionLimit {
        value: value.unwrap_or(0),
        unlimited: value.is_none(),
    };
    Ok(GmuxRetentionLimits {
        max_bytes: limit(max_bytes),
        max_lines: limit(max_lines),
    })
}

impl Engine {
    pub(crate) fn command_state(&self) -> gmux_protocol::shell::CommandState {
        let mut state = self.events.command.clone();
        state.at_prompt = unsafe { gmux_engine_cursor_at_prompt(self.raw.as_ptr()) };
        state
    }
    pub(crate) fn take_prompt(&mut self) -> bool {
        std::mem::take(&mut self.events.prompt_seen)
    }
    pub(crate) fn take_command_starts(&mut self) -> u8 {
        std::mem::take(&mut self.events.command_starts)
    }
    pub(crate) fn clear_running_command(&mut self) {
        if self.semantic_busy() {
            self.events.command = Default::default();
        }
    }
    pub(crate) fn semantic_busy(&self) -> bool {
        self.events.command.phase == gmux_protocol::shell::CommandPhase::Running
    }
    fn prompt(&mut self, previous: bool) -> anyhow::Result<()> {
        let result = unsafe { gmux_engine_prompt(self.raw.as_ptr(), previous) };
        anyhow::ensure!(
            result == 0,
            "No {} prompt available",
            if previous { "previous" } else { "next" }
        );
        Ok(())
    }
    fn select_output(&mut self, point: Option<(u16, u32)>) -> anyhow::Result<()> {
        self.select_output_target(u8::from(point.is_some()), point.unwrap_or_default())
    }
    /// Control requests copy output in the terminal's default view.
    pub(crate) fn command_output(
        &mut self,
        point: Option<(u16, u32)>,
        formats: gmux_protocol::control::OutputFormat,
    ) -> anyhow::Result<gmux_protocol::clipboard::Content> {
        use gmux_protocol::{clipboard::Formats, control::OutputFormat};
        self.select_output(point)?;
        match formats {
            OutputFormat::Text => self.copy_content(Formats::Text),
            OutputFormat::TextHtml => self.copy_content(Formats::TextHtml),
            OutputFormat::Ansi => {
                let Some(range) = self.selection() else {
                    return Ok(String::new().into());
                };
                Ok(self
                    .export_range(range.start, range.end, true, true)?
                    .into())
            }
        }
    }
    fn select_anchored_output(&mut self) -> anyhow::Result<()> {
        self.select_output_target(2, (0, 0))
    }
    fn select_output_target(&mut self, target: u8, (x, y): (u16, u32)) -> anyhow::Result<()> {
        let result = unsafe { gmux_engine_select_output(self.raw.as_ptr(), target, x, y) };
        anyhow::ensure!(result == 0, "No command output available");
        Ok(())
    }
    fn anchor_output(&mut self, (x, y): (u16, u32)) -> anyhow::Result<()> {
        let result = unsafe { gmux_engine_output_anchor(self.raw.as_ptr(), x, y) };
        anyhow::ensure!(result == 0, "No command output available");
        Ok(())
    }
    pub(crate) fn checkpoint_stale(&self) -> bool {
        unsafe { gmux_engine_checkpoint_stale(self.raw.as_ptr()) }
    }

    pub(crate) fn checkpoint_captured(&mut self) {
        unsafe { gmux_engine_checkpoint_captured(self.raw.as_ptr()) }
    }

    pub(crate) fn checkpoint_saved(&mut self) {
        unsafe { gmux_engine_checkpoint_saved(self.raw.as_ptr()) }
    }

    pub(crate) fn set_scrollback_limits(
        &mut self,
        limits: gmux_protocol::retention::ScrollbackLimits,
    ) -> anyhow::Result<()> {
        let limits = native_retention_limits(limits)?;
        let result = unsafe { gmux_engine_retention(self.raw.as_ptr(), &limits) };
        self.revision = self.revision.wrapping_add(1);
        self.retention_revision = self.retention_revision.wrapping_add(1);
        self.find.restart();
        anyhow::ensure!(result == 0, "Ghostty retention update failed ({result})");
        Ok(())
    }
    pub(crate) fn memory_usage(&self) -> anyhow::Result<MemoryUsage> {
        let mut usage = MemoryUsage::default();
        let result = unsafe { gmux_engine_memory_usage(self.raw.as_ptr(), &mut usage) };
        anyhow::ensure!(result == 0, "Ghostty memory query failed ({result})");
        Ok(usage)
    }

    pub(crate) fn compression_activity(&self) -> anyhow::Result<u64> {
        let mut activity = 0;
        let result = unsafe { gmux_engine_compression_activity(self.raw.as_ptr(), &mut activity) };
        anyhow::ensure!(
            result == 0,
            "Ghostty compression activity query failed ({result})"
        );
        Ok(activity)
    }

    pub(crate) fn compress(&mut self) -> anyhow::Result<CompressionResult> {
        // Engine is !Send/!Sync and the daemon owns it. This call runs between
        // terminal operations, outside any entered frontend view.
        let mut result = 0;
        let error = unsafe { gmux_engine_compress(self.raw.as_ptr(), &mut result) };
        anyhow::ensure!(error == 0, "Ghostty compression failed ({error})");
        match result as u32 {
            GMUX_COMPRESSION_UNSUPPORTED => Ok(CompressionResult::Unsupported),
            GMUX_COMPRESSION_PENDING => Ok(CompressionResult::Pending),
            GMUX_COMPRESSION_COMPLETE => Ok(CompressionResult::Complete),
            _ => anyhow::bail!("Invalid Ghostty compression result ({result})"),
        }
    }

    /// Enable admission only while a connected recipient owns the next PTY poll.
    pub(crate) fn set_clipboard_enabled(&mut self, enabled: bool) {
        unsafe {
            gmux_engine_clipboard_callback(self.raw.as_ptr(), enabled.then_some(clipboard_write))
        }
    }
    pub(crate) fn set_read_enabled(&mut self, enabled: bool) {
        self.events.read_enabled = enabled;
    }
    pub(crate) fn take_read_request(&mut self) -> Option<gmux_protocol::clipboard::ReadRequest> {
        self.events.read_request.take()
    }
    pub(crate) fn read_pending(&self) -> u64 {
        unsafe { gmux_engine_read_pending(self.raw.as_ptr()) }
    }
    pub(crate) fn discard_read(&mut self) {
        unsafe { gmux_engine_read_discard(self.raw.as_ptr()) };
        self.events.read_request = None;
    }
    pub(crate) fn clear_grants(&mut self) {
        unsafe { gmux_engine_grants_clear(self.raw.as_ptr()) };
    }
    pub(crate) fn complete_read(
        &mut self,
        result: &gmux_protocol::clipboard::ReadResult,
        data: &[u8],
    ) -> anyhow::Result<Vec<u8>> {
        anyhow::ensure!(
            result.byte_len()? == data.len(),
            "Invalid clipboard payload length"
        );
        let start = self.events.replies.len();
        let mut offset = 0;
        let values: Vec<_> = result
            .contents
            .iter()
            .map(|c| {
                let bytes = &data[offset..offset + c.len];
                offset += c.len;
                GmuxClipboardContent {
                    mime: GmuxText {
                        ptr: c.mime.as_ptr(),
                        len: c.mime.len(),
                    },
                    data: GmuxText {
                        ptr: bytes.as_ptr(),
                        len: bytes.len(),
                    },
                }
            })
            .collect();
        let available: Vec<_> = result
            .available
            .iter()
            .map(|s| GmuxText {
                ptr: s.as_ptr(),
                len: s.len(),
            })
            .collect();
        let rc = unsafe {
            gmux_engine_read_complete(
                self.raw.as_ptr(),
                result.id,
                result.status as u8,
                values.as_ptr(),
                values.len(),
                available.as_ptr(),
                available.len(),
            )
        };
        anyhow::ensure!(rc == 0, "Native clipboard read completion failed ({rc})");
        Ok(self.events.replies.split_off(start))
    }
    pub(crate) fn step_read(&mut self) -> anyhow::Result<(bool, Vec<u8>)> {
        let start = self.events.replies.len();
        let mut done = false;
        let rc = unsafe { gmux_engine_read_step(self.raw.as_ptr(), &mut done) };
        anyhow::ensure!(rc == 0, "Native clipboard response failed ({rc})");
        Ok((done, self.events.replies.split_off(start)))
    }
    pub(crate) fn user_paste(
        &mut self,
        destination: gmux_protocol::clipboard::Destination,
        mimes: &[String],
    ) -> anyhow::Result<Vec<u8>> {
        gmux_protocol::clipboard::validate_targets(mimes)?;
        let names: Vec<_> = mimes
            .iter()
            .map(|s| GmuxText {
                ptr: s.as_ptr(),
                len: s.len(),
            })
            .collect();
        let start = self.events.replies.len();
        let rc = unsafe {
            gmux_engine_user_paste(
                self.raw.as_ptr(),
                destination as u8,
                names.as_ptr(),
                names.len(),
            )
        };
        anyhow::ensure!(rc == 0, "Native paste event failed ({rc})");
        Ok(self.events.replies.split_off(start))
    }
    pub(crate) fn feed(&mut self, bytes: &[u8]) -> (bool, usize) {
        let mut consumed = 0;
        let changed = unsafe {
            gmux_engine_feed(
                self.raw.as_ptr(),
                bytes.as_ptr(),
                bytes.len(),
                &mut consumed,
            )
        };
        if self.events.graphics.has_held_pixels() && !self.mode(2026) {
            self.events.graphics.clear_held();
        }
        if changed {
            self.revision = self.revision.wrapping_add(1);
            self.find.invalidate();
        }
        (changed, consumed)
    }
    pub(crate) fn take_clipboard_writes(&mut self) -> Vec<gmux_protocol::clipboard::Write> {
        self.events.clipboard_bytes = 0;
        std::mem::take(&mut self.events.clipboard)
    }
    pub(crate) fn set_visible(&mut self, visible: bool) {
        unsafe { gmux_engine_set_visible(self.raw.as_ptr(), visible) }
    }

    pub(crate) fn use_view_appearance(&mut self, view: &EngineView) -> anyhow::Result<()> {
        let result =
            unsafe { gmux_engine_use_view_appearance(self.raw.as_ptr(), view.raw.as_ptr()) };
        anyhow::ensure!(
            result == 0,
            "Ghostty view appearance update failed ({result})"
        );
        Ok(())
    }
    #[cfg(test)]
    pub(crate) fn new_view(&self) -> anyhow::Result<EngineView> {
        self.new_view_in(&Rc::default())
    }
    pub(crate) fn new_view_in(&self, resources: &Rc<ViewResources>) -> anyhow::Result<EngineView> {
        let raw = NonNull::new(unsafe {
            gmux_engine_view_new(self.raw.as_ptr(), resources.raw.as_ptr())
        })
        .ok_or_else(|| anyhow::anyhow!("Terminal view admission limit reached"))?;
        let graphics = Rc::new(std::cell::RefCell::new(graphics::Snapshot::new(
            resources.graphics_hold.clone(),
        )));
        // The native view borrows the capture until it is freed.
        unsafe {
            gmux_engine_view_graphics_data(raw.as_ptr(), Rc::as_ptr(&graphics).cast_mut().cast())
        };
        Ok(EngineView {
            raw,
            graphics,
            _resources: resources.clone(),
            find: crate::search::HistorySearch::with_budget(resources.search.clone()),
            find_row: Vec::new(),
            retention_revision: 0,
            held_frame: Frame::default(),
        })
    }
    /// Enter one frontend's presentation state for this call only. The guard is
    /// owned here so it cannot escape or be forgotten by the caller.
    pub(crate) fn with_view<T>(
        &mut self,
        view: &mut EngineView,
        f: impl FnOnce(&mut ActiveView<'_>) -> T,
    ) -> anyhow::Result<T> {
        view.check_resources()?;
        anyhow::ensure!(
            unsafe { gmux_engine_view_enter(self.raw.as_ptr(), view.raw.as_ptr()) },
            "Terminal view does not belong to this idle engine"
        );
        self.swap_view(view);
        let mut active = ActiveView {
            engine: self,
            view,
            held: false,
        };
        if active.view.retention_revision != active.engine.retention_revision {
            active.engine.find.restart();
            active.view.retention_revision = active.engine.retention_revision;
        }
        if active.engine.mode(2026) {
            // Every held snapshot extracts all rows, so one scratch buffer
            // serves every view while preserving the normal incremental cells.
            let engine = &mut active.engine;
            engine
                .held_cells
                .resize(engine.cells.len(), Cell::default());
            engine.held_row_flags.resize(engine.row_flags.len(), 0);
            active.swap_held();
            active.held = true;
        } else {
            active.engine.held_hyperlinks = Default::default();
            active.engine.held_link_revision = 0;
        }
        Ok(f(&mut active))
    }
    fn swap_view(&mut self, view: &mut EngineView) {
        std::mem::swap(&mut self.find, &mut view.find);
        std::mem::swap(&mut self.find_row, &mut view.find_row);
    }
    pub(crate) fn dimensions(&self) -> (u16, u16) {
        self.size
    }
    #[cfg(test)]
    pub(crate) fn checkpoint(&self, limit: usize) -> anyhow::Result<Vec<u8>> {
        self.capture_checkpoint(limit).map(|(bytes, _)| bytes)
    }
    pub(crate) fn capture_checkpoint(&self, limit: usize) -> anyhow::Result<(Vec<u8>, bool)> {
        struct Output {
            bytes: Vec<u8>,
            limit: usize,
            over_budget: bool,
        }
        unsafe extern "C" fn write(ud: *mut c_void, data: *const u8, len: usize) -> bool {
            let out = unsafe { &mut *ud.cast::<Output>() };
            if len > out.limit - out.bytes.len() {
                out.over_budget = true;
                return false;
            }
            let required = out.bytes.len() + len;
            if required > out.bytes.capacity() {
                let capacity = required.max(out.bytes.capacity() * 2).min(out.limit);
                if out
                    .bytes
                    .try_reserve_exact(capacity - out.bytes.len())
                    .is_err()
                {
                    return false;
                }
            }
            out.bytes
                .extend_from_slice(unsafe { std::slice::from_raw_parts(data, len) });
            true
        }
        anyhow::ensure!(
            limit != 0,
            "Terminal snapshot exceeds checkpoint byte budget"
        );
        let mut out = Output {
            bytes: Vec::new(),
            limit: limit.min(MAX_PANE_BYTES),
            over_budget: false,
        };
        let mut has_images = false;
        let mut result = unsafe {
            gmux_engine_checkpoint(
                self.raw.as_ptr(),
                Some(write),
                (&mut out as *mut Output).cast(),
                true,
                &mut has_images,
            )
        };
        let omitted_images = out.over_budget && has_images;
        if omitted_images {
            out.bytes.clear();
            out.over_budget = false;
            result = unsafe {
                gmux_engine_checkpoint(
                    self.raw.as_ptr(),
                    Some(write),
                    (&mut out as *mut Output).cast(),
                    false,
                    std::ptr::null_mut(),
                )
            };
        }
        anyhow::ensure!(
            !out.over_budget,
            "Terminal snapshot exceeds checkpoint byte budget"
        );
        anyhow::ensure!(result == 0, "Ghostty snapshot encoding failed ({result})");
        out.bytes.shrink_to_fit();
        Ok((out.bytes, omitted_images))
    }

    pub(crate) fn restore(
        bytes: &[u8],
        limits: gmux_protocol::retention::ScrollbackLimits,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(bytes.len() <= MAX_PANE_BYTES, "Snapshot exceeds 8 MiB");
        let limits = native_retention_limits(limits)?;
        let mut events = Box::<Events>::default();
        let mut raw = std::ptr::null_mut();
        let mut size = (0, 0);
        let result = unsafe {
            gmux_engine_restore(
                bytes.as_ptr(),
                bytes.len(),
                &limits,
                (&mut *events as *mut Events).cast(),
                Some(event),
                &mut raw,
                &mut size.0,
                &mut size.1,
            )
        };
        anyhow::ensure!(result == 0, "Ghostty restore failed ({result})");
        Self::from_raw(raw, events, size)
    }

    pub(crate) fn prepare_shell(&mut self, (cw, ch): (u32, u32)) -> anyhow::Result<()> {
        let result = unsafe { gmux_engine_prepare_shell(self.raw.as_ptr(), cw, ch) };
        anyhow::ensure!(result == 0, "Ghostty shell handoff failed ({result})");
        self.events.replies.clear();
        Ok(())
    }

    pub fn new() -> anyhow::Result<Self> {
        let mut events = Box::<Events>::default();
        let raw = unsafe { gmux_engine_new((&mut *events as *mut Events).cast(), Some(event)) };
        let mut engine = Self::from_raw(raw, events, (80, 24))?;
        engine.set_theme(&Theme::adwaita(true))?;
        engine.set_cursor_style(CursorStyle::default())?;
        engine.set_cursor_blink(true)?;
        Ok(engine)
    }

    fn from_raw(
        raw: *mut GmuxEngine,
        events: Box<Events>,
        size: (u16, u16),
    ) -> anyhow::Result<Self> {
        let raw = NonNull::new(raw)
            .ok_or_else(|| anyhow::anyhow!("Could not initialize libghostty-vt"))?;
        unsafe {
            gmux_engine_read_callback(raw.as_ptr(), Some(clipboard_read));
            gmux_engine_glyph_hold_callback(raw.as_ptr(), Some(glyph_hold));
            gmux_engine_graphics_hold_callback(raw.as_ptr(), Some(capture_hold));
        }
        Ok(Self {
            revision: 1,
            snapshot_revision: 0,
            history: GmuxHistory {
                generation: 0,
                grid_generation: 0,
                origin: 0,
            },
            raw,
            graphics_budget: None,
            events,
            frame: Frame::default(),
            cells: vec![Cell::default(); usize::from(size.0) * usize::from(size.1)],
            row_flags: vec![0; usize::from(size.1)],
            hyperlinks: Default::default(),
            size,
            find: crate::search::HistorySearch::default(),
            find_row: Vec::new(),
            retention_revision: 0,
            pty_password_input: false,
            held_cells: Vec::new(),
            held_row_flags: Vec::new(),
            held_hyperlinks: Default::default(),
            link_revision: 0,
            held_link_revision: 0,
        })
    }
    pub fn set_cursor_blink(&mut self, blink: bool) -> anyhow::Result<()> {
        let result = unsafe { gmux_engine_cursor_blink(self.raw.as_ptr(), blink) };
        anyhow::ensure!(result == 0, "Ghostty cursor blink update failed ({result})");
        Ok(())
    }
    pub fn set_cursor_style(&mut self, style: CursorStyle) -> anyhow::Result<()> {
        let result = unsafe { gmux_engine_cursor_style(self.raw.as_ptr(), style as u8) };
        anyhow::ensure!(result == 0, "Ghostty cursor style update failed ({result})");
        Ok(())
    }
    pub fn set_theme(&mut self, theme: &Theme) -> anyhow::Result<()> {
        let result = unsafe {
            gmux_engine_theme(
                self.raw.as_ptr(),
                theme.background.as_ptr(),
                theme.foreground.as_ptr(),
                theme.cursor.as_ptr(),
                theme.palette.as_ptr().cast(),
                theme.dark,
            )
        };
        anyhow::ensure!(result == 0, "Ghostty theme update failed ({result})");
        Ok(())
    }
    pub(crate) fn progress(&self) -> gmux_protocol::progress::Progress {
        self.events.progress.value
    }
    pub(crate) fn program_status(&self) -> &crate::program_status::Records {
        &self.events.program_status
    }
    pub(crate) fn program_status_mut(&mut self) -> &mut crate::program_status::Records {
        &mut self.events.program_status
    }
    pub(crate) fn progress_deadline(&self) -> Option<std::time::Instant> {
        self.events.progress.deadline
    }
    pub(crate) fn clear_progress(&mut self) {
        self.events.progress.clear();
    }
    pub(crate) fn take_progress_changed(&mut self) -> bool {
        self.events.progress.take_changed(std::time::Instant::now())
    }
    #[cfg(test)]
    pub fn write(&mut self, mut bytes: &[u8]) -> bool {
        let mut changed = false;
        while !bytes.is_empty() {
            let (updated, consumed) = self.feed(bytes);
            assert!(
                consumed != 0,
                "Terminal stopped before consuming the fixture input"
            );
            changed |= updated;
            bytes = &bytes[consumed..];
        }
        changed
    }
    #[cfg(test)]
    pub fn resize(&mut self, cols: u16, rows: u16, cw: u32, ch: u32) -> anyhow::Result<()> {
        self.resize_with_cell_subpixels(cols, rows, cw, ch, None)
    }

    pub(crate) fn resize_with_cell_subpixels(
        &mut self,
        cols: u16,
        rows: u16,
        cw: u32,
        ch: u32,
        cell_subpixels: Option<[u32; 2]>,
    ) -> anyhow::Result<()> {
        let [subpixel_width, subpixel_height] = cell_subpixels.unwrap_or_default();
        let result = unsafe {
            gmux_engine_resize(
                self.raw.as_ptr(),
                cols,
                rows,
                cw,
                ch,
                subpixel_width,
                subpixel_height,
            )
        };
        anyhow::ensure!(result == 0, "Ghostty resize failed ({result})");
        if self.size != (cols, rows) {
            self.revision = self.revision.wrapping_add(1);
            self.row_flags.resize(rows as usize, 0);
            self.find.invalidate();
            self.find.pending = false;
            self.cells
                .resize(cols as usize * rows as usize, Cell::default());
            self.size = (cols, rows);
        }
        Ok(())
    }
    pub(crate) fn set_pty_password_input(&mut self, active: bool) -> bool {
        std::mem::replace(&mut self.pty_password_input, active) != active
    }

    /// Refresh frame metadata and changed rows, returning whether cells changed.
    pub fn snapshot(&mut self) -> anyhow::Result<bool> {
        self.snapshot_with_password_input(self.pty_password_input)
    }

    pub(crate) fn snapshot_with_password_input(
        &mut self,
        pty_password_input: bool,
    ) -> anyhow::Result<bool> {
        let result = unsafe {
            gmux_engine_snapshot(
                self.raw.as_ptr(),
                &mut self.frame,
                pty_password_input,
                Some(capture_cell),
                (&mut self.cells.as_mut_slice() as *mut &mut [Cell]).cast(),
                self.cells.len(),
                self.row_flags.as_mut_ptr(),
            )
        };
        anyhow::ensure!(result >= 0, "Ghostty render-state update failed");
        if result != 0 {
            self.snapshot_revision = self.snapshot_revision.wrapping_add(1);
        }
        self.history = unsafe { gmux_engine_history_state(self.raw.as_ptr()) };
        if !self.mode(2026) {
            self.held_hyperlinks = Default::default();
            self.held_link_revision = 0;
        }
        // The C snapshot owns hold-time targets. Never resolve a held cell
        // against the terminal's newer, hidden grid.
        let revision = unsafe { gmux_engine_links_revision(self.raw.as_ptr()) };
        if revision == self.link_revision {
            return Ok(result != 0);
        }
        self.link_revision = revision;
        let mut links = std::mem::take(&mut self.hyperlinks);
        links.spans.clear();
        struct Capture<'a> {
            links: &'a mut gmux_protocol::hyperlinks::Hyperlinks,
            targets: usize,
        }
        unsafe extern "C" fn collect(
            ud: *mut c_void,
            start: u32,
            end: u32,
            target: u32,
            uri: *const u8,
            len: usize,
        ) {
            let capture = unsafe { &mut *ud.cast::<Capture<'_>>() };
            if end == 0 {
                let bytes = unsafe { std::slice::from_raw_parts(uri, len) };
                let text = std::str::from_utf8(bytes).unwrap_or("");
                let index = capture.targets;
                if let Some(previous) = capture.links.targets.get_mut(index) {
                    previous.clear();
                    previous.push_str(text);
                } else {
                    capture.links.targets.push(text.to_owned());
                }
                capture.targets += 1;
            } else {
                capture.links.spans.push([start, end, target]);
            }
        }
        let mut capture = Capture {
            links: &mut links,
            targets: 0,
        };
        unsafe {
            gmux_engine_links(
                self.raw.as_ptr(),
                Some(collect),
                (&mut capture as *mut Capture<'_>).cast(),
            )
        };
        let targets = capture.targets;
        links.targets.truncate(targets);
        if links.spans.is_empty() || links.validate(self.cells.len()).is_err() {
            links = Default::default();
        }
        links.bound_capacity();
        self.hyperlinks = links;
        Ok(result != 0)
    }
    fn cache_rows(&self, range: std::ops::Range<u64>) -> anyhow::Result<(Vec<Cell>, Vec<u8>)> {
        let cols = self.frame.cols as usize;
        let count = range
            .end
            .checked_sub(range.start)
            .filter(|count| *count <= gmux_protocol::transport::cache_row_limit(cols) as u64)
            .ok_or_else(|| anyhow::anyhow!("Invalid scrollback cache range"))?
            as usize;
        anyhow::ensure!(
            range.end <= self.frame.scrollback.total,
            "Invalid scrollback cache range"
        );
        let start = u32::try_from(range.start)?;
        let mut cells = vec![Cell::default(); count * cols];
        let mut flags = vec![0; count];
        let result = unsafe {
            gmux_engine_styled_rows(
                self.raw.as_ptr(),
                start,
                count,
                Some(capture_cell),
                (&mut cells.as_mut_slice() as *mut &mut [Cell]).cast(),
                cols,
                flags.as_mut_ptr(),
            )
        };
        anyhow::ensure!(result == 0, "Could not read scrollback rows");
        Ok((cells, flags))
    }
    fn find(&mut self, query: &str) {
        self.find.set_query(query);
        if !self.find_pending() {
            self.find_row = Vec::new();
        }
    }
    fn find_pending(&self) -> bool {
        self.find.pending || self.find.dirty
    }
    fn poll_find(&mut self) -> bool {
        if !self.find_pending() {
            return false;
        }
        if !self.find.pending {
            let (mut cols, mut rows) = (0, 0);
            if unsafe { gmux_engine_history_size(self.raw.as_ptr(), &mut cols, &mut rows) } != 0
                || cols == 0
            {
                return false;
            }
            self.find.begin(rows as u64, cols as usize);
            self.find_row.resize(cols as usize, Cell::default());
            if rows == 0 {
                self.find.finish();
            }
        }
        for _ in 0..64 {
            if !self.find.pending {
                break;
            }
            let mut wrapped = false;
            if unsafe {
                gmux_engine_history_row(
                    self.raw.as_ptr(),
                    self.find.next as u32,
                    Some(capture_cell),
                    (&mut self.find_row.as_mut_slice() as *mut &mut [Cell]).cast(),
                    self.find.cols,
                    &mut wrapped,
                )
            } != 0
            {
                self.find.restart();
                break;
            }
            self.find.feed(&self.find_row, wrapped);
        }
        if !self.find_pending() {
            self.find_row = Vec::new();
        }
        true
    }
    fn find_state(&self) -> gmux_protocol::search::FindState {
        self.find
            .state(self.frame.scrollback.offset, self.cells.len())
    }
    fn find_advance(&mut self, previous: bool) {
        if let Some(row) = self.find.advance(previous) {
            let offset = self.frame.scrollback.offset;
            if row < offset || row >= offset + self.frame.rows as u64 {
                self.scroll_to(row);
            }
        }
    }
    fn select(
        &mut self,
        start: (u16, u32),
        end: (u16, u32),
        mode: SelectionMode,
    ) -> anyhow::Result<()> {
        let result = unsafe {
            gmux_engine_select(
                self.raw.as_ptr(),
                start.0,
                start.1,
                end.0,
                end.1,
                mode as u8,
            )
        };
        anyhow::ensure!(result == 0, "Selection is outside terminal history");
        Ok(())
    }
    fn clear_selection(&mut self) {
        unsafe { gmux_engine_clear_selection(self.raw.as_ptr()) }
    }
    fn selection_origin(&self) -> Option<u64> {
        let mut origin = 0;
        (unsafe { gmux_engine_selection_origin(self.raw.as_ptr(), &mut origin) } == 0)
            .then_some(origin)
    }
    pub fn clear_screen(&mut self) -> anyhow::Result<()> {
        anyhow::ensure!(
            unsafe { gmux_engine_clear_screen(self.raw.as_ptr()) } == 0,
            "Clear Screen is unavailable while a full-screen application is using the terminal"
        );
        self.revision = self.revision.wrapping_add(1);
        self.find.restart();
        Ok(())
    }
    fn selection(&self) -> Option<Selection> {
        let (mut start, mut end, mut rectangle) = (0, 0, false);
        (unsafe { gmux_engine_selection(self.raw.as_ptr(), &mut start, &mut end, &mut rectangle) }
            == 0)
            .then_some(Selection {
                start,
                end,
                shape: if rectangle {
                    Shape::Rectangle
                } else {
                    Shape::Linear
                },
            })
    }
    fn copy(&self) -> anyhow::Result<String> {
        anyhow::ensure!(!self.mode(2026), "Terminal update in progress");
        self.format_copy(false, gmux_protocol::transport::MAX_PASTE)
            .map(|(text, _)| text)
    }
    fn copy_content(
        &self,
        formats: gmux_protocol::clipboard::Formats,
    ) -> anyhow::Result<gmux_protocol::clipboard::Content> {
        let text = self.copy()?;
        let html = if formats == gmux_protocol::clipboard::Formats::TextHtml {
            self.format_copy(true, gmux_protocol::clipboard::MAX_HTML)
                .ok()
                .and_then(|(raw, colors)| copy_html::normalize(&raw, &text, &colors))
        } else {
            None
        };
        let mut content = gmux_protocol::clipboard::Content { text, html };
        content.bound_html();
        Ok(content)
    }
    fn format_copy(&self, html: bool, limit: usize) -> anyhow::Result<(String, GmuxCopyColors)> {
        let mut colors = GmuxCopyColors {
            foreground: [0; 3],
            background: [0; 3],
            palette: [[0; 3]; 256],
        };
        let bytes = Self::formatted_bytes(limit, |write, ud| unsafe {
            gmux_engine_copy(self.raw.as_ptr(), html, write, ud, &mut colors)
        })?;
        Ok((String::from_utf8(bytes)?, colors))
    }
    fn formatted_bytes(
        limit: usize,
        format: impl FnOnce(GmuxWriterFn, *mut c_void) -> i32,
    ) -> anyhow::Result<Vec<u8>> {
        struct Output {
            bytes: Vec<u8>,
            limit: usize,
        }
        unsafe extern "C" fn write(ud: *mut c_void, data: *const u8, len: usize) -> bool {
            let out = unsafe { &mut *ud.cast::<Output>() };
            if len > out.limit - out.bytes.len() {
                return false;
            }
            out.bytes
                .extend_from_slice(unsafe { std::slice::from_raw_parts(data, len) });
            true
        }
        let mut out = Output {
            bytes: Vec::new(),
            limit,
        };
        let result = format(Some(write), (&mut out as *mut Output).cast());
        anyhow::ensure!(
            result == 0,
            "Could not copy terminal selection within its size limit"
        );
        Ok(out.bytes)
    }
    pub(crate) fn enable_local_graphics_transfers(
        &mut self,
        temp_directory: &std::path::Path,
    ) -> anyhow::Result<()> {
        let path = temp_directory.as_os_str().as_encoded_bytes();
        let result = unsafe {
            gmux_engine_graphics_enable_local_transfers(
                self.raw.as_ptr(),
                GmuxText {
                    ptr: path.as_ptr(),
                    len: path.len(),
                },
            )
        };
        anyhow::ensure!(result == 0, "Could not enable local Kitty image transfers");
        Ok(())
    }

    pub(crate) fn tick_graphics(&mut self) -> (Vec<u32>, Option<std::time::Duration>) {
        unsafe extern "C" fn changed(data: *mut c_void, id: u32) {
            unsafe { &mut *data.cast::<Vec<u32>>() }.push(id);
        }
        let mut images = Vec::new();
        let mut delay = 0;
        unsafe {
            gmux_engine_graphics_tick(
                self.raw.as_ptr(),
                &mut delay,
                Some(graphics::visible_ids),
                Some(changed),
                (&mut images as *mut Vec<u32>).cast(),
            )
        };
        (
            images,
            (delay != u64::MAX).then(|| std::time::Duration::from_millis(delay)),
        )
    }

    pub fn expire_render_hold(&mut self) -> bool {
        unsafe { gmux_engine_expire_render_hold(self.raw.as_ptr()) }
    }
    pub(crate) fn held_graphics(&self) -> bool {
        unsafe { gmux_engine_held_graphics(self.raw.as_ptr()) }
    }
    fn scroll(&mut self, delta: isize, bottom: bool) {
        unsafe { gmux_engine_scroll(self.raw.as_ptr(), delta, bottom) }
    }
    fn scroll_to(&mut self, row: u64) {
        unsafe { gmux_engine_scroll_to(self.raw.as_ptr(), row) }
    }
    pub fn metadata(&self, pwd: bool) -> String {
        let mut out = [0; 8192];
        let len = unsafe {
            gmux_engine_string(self.raw.as_ptr(), pwd as i32, out.as_mut_ptr(), out.len())
        };
        String::from_utf8_lossy(&out[..len]).into_owned()
    }
    pub(crate) fn alternate_scroll(&self) -> bool {
        unsafe { gmux_engine_alternate_screen(self.raw.as_ptr()) != 0 && self.mode(1007) }
    }
    pub fn mode(&self, mode: i32) -> bool {
        unsafe { gmux_engine_mode(self.raw.as_ptr(), mode) != 0 }
    }
    pub fn paste(&mut self, text: &str) -> anyhow::Result<Vec<u8>> {
        self.encode_paste(text, true)?
            .ok_or_else(|| anyhow::anyhow!("Ghostty rejected approved paste"))
    }
    pub(crate) fn encode_paste(
        &mut self,
        text: &str,
        allow_unsafe: bool,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        // Keep queued device replies separate from the paste's allocation.
        let replies = std::mem::take(&mut self.events.replies);
        let mut rejected = false;
        let result = unsafe {
            gmux_engine_paste(
                self.raw.as_ptr(),
                text.as_ptr(),
                text.len(),
                allow_unsafe,
                &mut rejected,
            )
        };
        let bytes = std::mem::replace(&mut self.events.replies, replies);
        if rejected {
            return Ok(None);
        }
        anyhow::ensure!(result == 0, "Ghostty paste failed ({result})");
        Ok(Some(bytes))
    }
    pub fn take_events(&mut self) -> (Vec<u8>, Vec<Notification>) {
        (
            std::mem::take(&mut self.events.replies),
            std::mem::take(&mut self.events.notifications),
        )
    }
    pub(crate) fn reply_bytes(&self) -> usize {
        self.events.replies.len()
    }
    pub(crate) fn drain_replies(&mut self, start: usize) -> impl Iterator<Item = u8> + '_ {
        self.events.replies.drain(start..)
    }
    pub(crate) fn take_resize_request(&mut self) -> Option<(u16, u16)> {
        self.events.resize_request.take()
    }
    pub fn take_title_update(&mut self) -> Option<String> {
        std::mem::take(&mut self.events.title_changed).then(|| self.metadata(false))
    }
    pub fn take_directory_update(&mut self) -> bool {
        std::mem::take(&mut self.events.directory_changed)
    }
    pub fn encode_key(
        &mut self,
        name: &str,
        layout: KeyLayout,
        mods: u16,
        action: KeyAction,
        text: &str,
    ) -> anyhow::Result<Vec<u8>> {
        let name = CString::new(name)?;
        let encode = |out: &mut [u8]| -> anyhow::Result<usize> {
            let mut written = 0;
            let result = unsafe {
                gmux_engine_key(
                    self.raw.as_ptr(),
                    name.as_ptr(),
                    layout.physical,
                    layout.unshifted,
                    layout.consumed_mods,
                    mods,
                    match action {
                        KeyAction::Press => GMUX_KEY_ACTION_PRESS,
                        KeyAction::Repeat => GMUX_KEY_ACTION_REPEAT,
                        KeyAction::Release => GMUX_KEY_ACTION_RELEASE,
                    } as u8,
                    text.as_ptr().cast(),
                    text.len(),
                    out.as_mut_ptr(),
                    out.len(),
                    &mut written,
                )
            };
            anyhow::ensure!(result == 0, "Ghostty key encoding failed ({result})");
            Ok(written)
        };
        let mut short = [0; 64];
        let len = encode(&mut short)?;
        if len <= short.len() {
            return Ok(short[..len].to_vec());
        }
        let mut bytes = vec![0; len];
        anyhow::ensure!(
            encode(&mut bytes)? == len,
            "Ghostty key encoding length changed"
        );
        Ok(bytes)
    }
    pub fn text(&mut self) -> anyhow::Result<String> {
        self.snapshot()?;
        Ok(viewport_text(self.frame, &self.cells))
    }
    pub fn mouse(
        &mut self,
        position: (f32, f32),
        ((cw, ch), [subpixel_width, subpixel_height]): ((u32, u32), [u32; 2]),
        action: i32,
        button: i32,
        mods: u16,
        pressed: bool,
    ) -> Vec<u8> {
        let mut out = [0; 128];
        let len = unsafe {
            gmux_engine_mouse(
                self.raw.as_ptr(),
                position.0,
                position.1,
                cw,
                ch,
                subpixel_width,
                subpixel_height,
                action,
                button,
                mods,
                pressed,
                out.as_mut_ptr(),
                out.len(),
            )
        };
        out[..len].to_vec()
    }
}
/// Scoped access to one frontend's presentation. No terminal mutation or
/// mutable Engine access is available while the native view is entered.
/// Snapshot slices borrow the engine's shared scratch and cannot escape the call.
pub(crate) struct ActiveView<'a> {
    engine: &'a mut Engine,
    view: &'a mut EngineView,
    held: bool,
}
impl ActiveView<'_> {
    fn swap_held(&mut self) {
        let engine = &mut self.engine;
        std::mem::swap(&mut engine.cells, &mut engine.held_cells);
        std::mem::swap(&mut engine.row_flags, &mut engine.held_row_flags);
        std::mem::swap(&mut engine.frame, &mut self.view.held_frame);
        std::mem::swap(&mut engine.hyperlinks, &mut engine.held_hyperlinks);
        std::mem::swap(&mut engine.link_revision, &mut engine.held_link_revision);
    }
    pub(crate) fn frame(&self) -> Frame {
        self.engine.frame
    }
    pub(crate) fn cells(&self) -> &[Cell] {
        &self.engine.cells
    }
    pub(crate) fn row_flags(&self) -> &[u8] {
        &self.engine.row_flags
    }
    pub(crate) fn glyphs(&mut self) -> (u64, &Glyphs) {
        let state = &mut self.engine.events.glyphs;
        if !self.held {
            state.live.refresh(self.engine.raw.as_ptr());
            return (state.live.revision, &state.live.glyphs);
        }
        (state.held.revision, &state.held.glyphs)
    }
    pub(crate) fn graphics(&mut self) -> (Option<std::sync::Arc<GraphicsLayout>>, bool) {
        let mut snapshot = self.view.graphics.borrow_mut();
        let newly_visible = (!self.held || self.view.render_captured())
            && snapshot.refresh(
                self.engine.raw.as_ptr(),
                &mut self.engine.events.graphics.pixels,
                self.held,
                self.engine.frame,
                self.engine.snapshot_revision,
                &self.engine.cells,
            );
        (snapshot.publish(self.held), !self.held && newly_visible)
    }
    pub(crate) fn graphics_image(
        &mut self,
        source: ImageSource,
    ) -> Option<std::sync::Arc<gmux_protocol::graphics::Image>> {
        self.engine
            .events
            .graphics
            .image(self.engine.raw.as_ptr(), source)
    }
    pub(crate) fn hyperlinks(&self) -> &gmux_protocol::hyperlinks::Hyperlinks {
        &self.engine.hyperlinks
    }
    pub(crate) fn revision(&self) -> u64 {
        self.engine.revision
    }
    pub(crate) fn history(&self) -> GmuxHistory {
        self.engine.history
    }
    pub(crate) fn mode(&self, mode: i32) -> bool {
        self.engine.mode(mode)
    }
    pub(crate) fn prompt(&mut self, previous: bool) -> anyhow::Result<()> {
        self.engine.prompt(previous)
    }
    pub(crate) fn select_output(&mut self, point: Option<(u16, u32)>) -> anyhow::Result<()> {
        self.engine.select_output(point)
    }
    pub(crate) fn select_anchored_output(&mut self) -> anyhow::Result<()> {
        self.engine.select_anchored_output()
    }
    pub(crate) fn anchor_output(&mut self, point: (u16, u32)) -> anyhow::Result<()> {
        self.engine.anchor_output(point)
    }
    pub(crate) fn snapshot(&mut self) -> anyhow::Result<bool> {
        self.engine.snapshot()
    }
    pub(crate) fn cache_rows(
        &self,
        range: std::ops::Range<u64>,
    ) -> anyhow::Result<(Vec<Cell>, Vec<u8>)> {
        self.engine.cache_rows(range)
    }
    pub(crate) fn find(&mut self, query: &str) {
        self.engine.find(query)
    }
    pub(crate) fn find_pending(&self) -> bool {
        self.engine.find_pending()
    }
    pub(crate) fn poll_find(&mut self) -> bool {
        self.engine.poll_find()
    }
    pub(crate) fn find_state(&self) -> gmux_protocol::search::FindState {
        self.engine.find_state()
    }
    pub(crate) fn find_advance(&mut self, previous: bool) {
        self.engine.find_advance(previous)
    }
    pub(crate) fn select(
        &mut self,
        start: (u16, u32),
        end: (u16, u32),
        mode: SelectionMode,
    ) -> anyhow::Result<()> {
        self.engine.select(start, end, mode)
    }
    pub(crate) fn select_all(&mut self) -> anyhow::Result<()> {
        anyhow::ensure!(
            unsafe { gmux_engine_select_all(self.engine.raw.as_ptr()) } == 0,
            "Could not select terminal content"
        );
        Ok(())
    }
    pub(crate) fn adjust_selection(
        &mut self,
        adjustment: SelectionAdjustment,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            unsafe { gmux_engine_adjust_selection(self.engine.raw.as_ptr(), adjustment as u8) }
                == 0,
            "Could not adjust terminal selection"
        );
        Ok(())
    }
    pub(crate) fn clear_selection(&mut self) {
        self.engine.clear_selection()
    }
    pub(crate) fn selection_origin(&self) -> Option<u64> {
        self.engine.selection_origin()
    }
    pub(crate) fn selection(&self) -> Option<Selection> {
        self.engine.selection()
    }
    #[cfg(test)]
    pub(crate) fn copy(&self) -> anyhow::Result<String> {
        self.engine.copy()
    }
    pub(crate) fn copy_content(
        &self,
        formats: gmux_protocol::clipboard::Formats,
    ) -> anyhow::Result<gmux_protocol::clipboard::Content> {
        self.engine.copy_content(formats)
    }
    pub(crate) fn scroll(&mut self, delta: isize, bottom: bool) {
        self.engine.scroll(delta, bottom)
    }
    pub(crate) fn scroll_to(&mut self, row: u64) {
        self.engine.scroll_to(row)
    }
    #[cfg(test)]
    pub(crate) fn text(&mut self) -> anyhow::Result<String> {
        self.engine.text()
    }
}
impl Drop for ActiveView<'_> {
    fn drop(&mut self) {
        if self.held {
            self.swap_held();
        }
        self.engine.swap_view(self.view);
        unsafe { gmux_engine_view_leave(self.engine.raw.as_ptr(), self.view.raw.as_ptr()) }
    }
}
impl Drop for Engine {
    fn drop(&mut self) {
        unsafe { gmux_engine_free(self.raw.as_ptr()) }
    }
}

#[cfg(test)]
mod tests {
    fn layout(unshifted: u32) -> gmux_protocol::transport::KeyLayout {
        gmux_protocol::transport::KeyLayout {
            unshifted,
            ..Default::default()
        }
    }
    use super::*;

    impl Engine {
        fn key(
            &mut self,
            name: &str,
            layout: KeyLayout,
            mods: u16,
            action: KeyAction,
            text: &str,
        ) -> Vec<u8> {
            self.encode_key(name, layout, mods, action, text).unwrap()
        }
    }

    fn finish_compression(engine: &mut Engine) -> CompressionResult {
        for _ in 0..4096 {
            let result = engine.compress().unwrap();
            if result != CompressionResult::Pending {
                return result;
            }
        }
        panic!("Incremental compression did not complete");
    }

    #[test]
    fn compression_preserves_views_history_identity_rendition_search_and_checkpoint() {
        let mut engine = Engine::new().unwrap();
        engine.resize(80, 4, 0, 0).unwrap();
        for row in 0..1024 {
            engine.write(format!("\x1b[31;4:3mrow {row:04} 界é\x1b[0m \x1b]8;;https://example.com/{row}\x07link\x1b]8;;\x07\r\n").as_bytes());
        }
        engine.snapshot().unwrap();
        let revision = engine.revision;
        let history = engine.history;
        let live = engine.cells.clone();
        let (cached, flags) = engine.cache_rows(20..24).unwrap();
        let query: String = cached.iter().take(8).map(Cell::text).collect();
        assert!(query.starts_with("row "));
        // Compare checkpoints captured before and after compression.
        let mut reference = Engine::restore(
            &engine.checkpoint(MAX_PANE_BYTES).unwrap(),
            Default::default(),
        )
        .unwrap();
        reference.snapshot().unwrap();
        let recovered_cache = reference.cache_rows(20..24).unwrap();
        let recovered_query: String = recovered_cache.0.iter().take(8).map(Cell::text).collect();
        reference.find(&recovered_query);
        while reference.find_pending() {
            reference.poll_find();
        }
        let recovered_matches = reference.find_state().total;
        assert_eq!(recovered_matches, 1);
        let mut view = engine.new_view().unwrap();
        let viewed = engine
            .with_view(&mut view, |engine| {
                engine.scroll_to(100);
                engine.snapshot().unwrap();
                engine
                    .select((0, 100), (7, 100), SelectionMode::Cell)
                    .unwrap();
                (
                    engine.frame(),
                    engine.cells().to_vec(),
                    engine.hyperlinks().clone(),
                    engine.copy().unwrap(),
                )
            })
            .unwrap();
        view.set_active(false);
        let before = engine.memory_usage().unwrap();
        let mut live_view = engine.new_view().unwrap();
        let token = engine.compression_activity().unwrap();
        let result = finish_compression(&mut engine);
        assert_eq!(engine.compression_activity().unwrap(), token);
        let after = engine.memory_usage().unwrap();
        if before.compression_supported {
            assert_eq!(result, CompressionResult::Complete);
            assert!(after.compressed_pages > 0);
            assert!(after.resident_bytes < before.resident_bytes);
            assert_eq!(before.virtual_bytes, after.virtual_bytes);
        } else {
            assert_eq!(result, CompressionResult::Unsupported);
        }
        for _ in 0..8 {
            engine
                .with_view(&mut live_view, |engine| engine.snapshot().unwrap())
                .unwrap();
        }
        assert_eq!(
            engine.compression_activity().unwrap(),
            token,
            "Live frames must not keep restarting the idle delay"
        );
        engine.snapshot().unwrap();
        assert_eq!(engine.revision, revision);
        assert!(engine.history == history);
        assert!(engine.cells == live);
        let (restored_cache, restored_flags) = engine.cache_rows(20..24).unwrap();
        assert!(restored_cache == cached);
        assert_eq!(restored_flags, flags);
        view.set_active(true);
        engine
            .with_view(&mut view, |engine| {
                engine.snapshot().unwrap();
                assert!(engine.frame() == viewed.0);
                assert!(engine.cells() == viewed.1);
                assert_eq!(engine.hyperlinks(), &viewed.2);
                assert_eq!(engine.copy().unwrap(), viewed.3);
            })
            .unwrap();
        engine.find(&query);
        while engine.find_pending() {
            engine.poll_find();
        }
        assert_eq!(engine.find_state().total, 1);
        if before.compression_supported {
            assert_ne!(
                engine.compression_activity().unwrap(),
                token,
                "Reading compressed history must restart the idle delay"
            );
        }
        finish_compression(&mut engine);
        let mut fresh = Engine::restore(
            &engine.checkpoint(MAX_PANE_BYTES).unwrap(),
            Default::default(),
        )
        .unwrap();
        fresh.snapshot().unwrap();
        let (restored_cache, restored_flags) = fresh.cache_rows(20..24).unwrap();
        assert!(restored_cache == recovered_cache.0);
        assert_eq!(restored_flags, recovered_cache.1);
        fresh.find(&recovered_query);
        while fresh.find_pending() {
            fresh.poll_find();
        }
        assert_eq!(fresh.find_state().total, recovered_matches);
        let complete = engine.text().unwrap();
        engine.write(b"\x1b[?2026h\r\x1b[2Kpartial");
        finish_compression(&mut engine);
        assert_eq!(engine.text().unwrap(), complete);
        engine.write(b" frame\x1b[?2026l");
        assert!(engine.text().unwrap().contains("partial frame"));
        engine.write(b"\x1b[?1049halternate\x1b[?1049l\r\nresponsive");
        assert!(engine.text().unwrap().contains("responsive"));
        engine.resize(60, 5, 0, 0).unwrap();
        finish_compression(&mut engine);
        engine.clear_screen().unwrap();
        finish_compression(&mut engine);
        assert_eq!(engine.text().unwrap(), "");
    }

    #[test]
    fn history_identity_survives_output_and_pruning_but_resets_for_grid_and_color_changes() {
        let mut engine = Engine::new().unwrap();
        engine.resize(80, 4, 0, 0).unwrap();
        let lines = "history row\r\n".repeat(512);
        engine.write(lines.as_bytes());
        engine.snapshot().unwrap();
        let generation = engine.history.generation;
        let (history, flags) = engine.cache_rows(0..4).unwrap();
        engine.write(b"\x1b[4;1Hlive edit");
        engine.snapshot().unwrap();
        assert_eq!(engine.history.generation, generation);
        let (after, after_flags) = engine.cache_rows(0..4).unwrap();
        assert!(history == after);
        assert_eq!(flags, after_flags);
        for _ in 0..128 {
            engine.write(lines.as_bytes());
            engine.snapshot().unwrap();
            assert_eq!(engine.history.generation, generation);
            if engine.history.origin != 0 {
                break;
            }
        }
        assert!(
            engine.history.origin > 0,
            "Expected bounded scrollback to prune old rows"
        );
        for change in [
            b"\x1b[3J".as_slice(),
            b"\x1b]4;2;rgb:ab/cd/ef\x07",
            b"\x1b[?5h",
            b"\x1b[?1049h",
            b"\x1b[?1049l",
        ] {
            let previous = engine.history.generation;
            engine.write(change);
            engine.snapshot().unwrap();
            assert_ne!(engine.history.generation, previous, "change {change:?}");
            assert_eq!(engine.history.origin, 0);
        }
        let previous = engine.history.generation;
        engine.resize(40, 4, 0, 0).unwrap();
        engine.resize(80, 4, 0, 0).unwrap();
        engine.snapshot().unwrap();
        assert_ne!(engine.history.generation, previous);
        engine.write(lines.as_bytes());
        engine.snapshot().unwrap();
        let previous = engine.history.generation;
        engine.write(format!("\x1b[3J{lines}").as_bytes());
        engine.snapshot().unwrap();
        assert_ne!(
            engine.history.generation, previous,
            "Clear and refill in one write"
        );
    }

    #[test]
    fn history_extraction_uses_wire_bounds_independently_of_prefetch_policy() {
        let mut engine = Engine::new().unwrap();
        engine
            .set_scrollback_limits(gmux_protocol::retention::ScrollbackLimits::default())
            .unwrap();
        engine.resize(1000, 20, 0, 0).unwrap();
        engine.write("history\r\n".repeat(100).as_bytes());
        engine.snapshot().unwrap();
        let limit = gmux_protocol::transport::cache_row_limit(1000) as u64;
        let frame = engine.frame;
        assert!(
            frame.scrollback.total >= limit,
            "history rows={}, limit={limit}, cols={}",
            frame.scrollback.total,
            frame.cols
        );
        let (cells, flags) = engine.cache_rows(0..limit).unwrap();
        assert_eq!(cells.len(), limit as usize * 1000);
        assert_eq!(flags.len(), limit as usize);
        for range in [
            0..limit + 1,
            frame.scrollback.total..frame.scrollback.total + 1,
            limit..limit - 1,
            u64::MAX..u64::MAX,
        ] {
            assert!(engine.cache_rows(range).is_err());
        }
        assert!(engine.frame == frame);
    }

    #[test]
    fn prefetched_history_matches_rendered_rendition_without_moving_the_view() {
        let mut engine = Engine::new().unwrap();
        engine.resize(24, 4, 0, 0).unwrap();
        for sequence in [
            "\x1b[1;3;4:3;53;58:2::10:20:30;38;5;2;48;2;7;8;9m界é\x1b[0m\r\n",
            "\x1b[7;31;44minverse\x1b[0m\r\n",
            "\x1b[48;5;3m\x1b[K\x1b[0m\r\n",
            "\x1b[48;2;12;34;56m\x1b[K\x1b[0m\r\n",
            "a long wrapped line with wide 界 and combining é characters\r\n",
            "\x1b]4;2;rgb:ab/cd/ef\x07tail\r\n",
        ] {
            engine.write(sequence.as_bytes());
        }
        engine.write(format!("a{}\r\n", "\u{301}".repeat(40)).as_bytes());
        engine.snapshot().unwrap();
        let total = engine.frame.scrollback.total;
        for offset in 0..=total.saturating_sub(4) {
            engine.scroll_to(offset);
            engine.snapshot().unwrap();
            let frame = engine.frame;
            let expected = engine.cells.clone();
            let flags = engine.row_flags.clone();
            let (cached, cached_flags) = engine.cache_rows(offset..offset + 4).unwrap();
            assert!(
                cached == expected,
                "Cached rendition differed at history offset {offset}"
            );
            assert_eq!(cached_flags, flags);
            engine.snapshot().unwrap();
            assert!(engine.frame == frame);
            assert!(engine.cells == expected);
        }
        engine.write(b"\x1b[?2026hheld");
        engine.snapshot().unwrap();
        assert!(engine.cache_rows(0..1).is_err());
    }

    #[test]
    fn clear_screen_erases_history_selection_and_search_without_resetting_session_state() {
        let mut engine = Engine::new().unwrap();
        engine.resize(20, 3, 0, 0).unwrap();
        for _ in 0..12 {
            engine.write("old 你好 e\u{301}\r\n".as_bytes());
        }
        engine.write(b"\x1b]2;Keep title\x07\x1b]7;file:///tmp\x07\x1b[?2004h\x1b[31m");
        engine.scroll_to(0);
        engine.snapshot().unwrap();
        assert!(engine.frame.scrollback.total > 3);
        engine.select((0, 0), (2, 0), SelectionMode::Cell).unwrap();
        engine.find("old");
        while engine.find_pending() {
            engine.poll_find();
        }
        assert_eq!(engine.find_state().total, 12);

        engine.clear_screen().unwrap();
        engine.snapshot().unwrap();
        assert_eq!(engine.frame.scrollback.total, 3);
        assert_eq!(engine.frame.scrollback.offset, 0);
        assert_eq!((engine.frame.cursor_x, engine.frame.cursor_y), (0, 0));
        assert_eq!(engine.text().unwrap(), "");
        assert!(engine.selection().is_none());
        while engine.find_pending() {
            engine.poll_find();
        }
        assert_eq!(engine.find_state().total, 0);
        assert!(engine.mode(2004));
        assert_eq!(engine.metadata(false), "Keep title");
        assert_eq!(engine.metadata(true), "file:///tmp");
        let mut restored = Engine::restore(
            &engine.checkpoint(MAX_PANE_BYTES).unwrap(),
            Default::default(),
        )
        .unwrap();
        assert_eq!(restored.text().unwrap(), "");

        engine.write(b"old\x1b[6n");
        engine.snapshot().unwrap();
        assert_eq!(engine.text().unwrap(), "old");
        assert_eq!(engine.cells[0].fg, Theme::adwaita(true).palette[1]);
        assert_eq!(engine.take_events().0, b"\x1b[1;4R");
        while engine.find_pending() {
            engine.poll_find();
        }
        assert_eq!(engine.find_state().total, 1);
    }

    #[test]
    fn clear_screen_waits_for_partial_vt_and_utf8_before_erasing() {
        for (prefix, suffix) in [
            (b"\x1b]2;Partial title".as_slice(), b"\x07NEW".as_slice()),
            (b"\x1b[38;2;1;2;".as_slice(), b"3mNEW".as_slice()),
            (b"\xf0\x9f".as_slice(), b"\xa6\x80NEW".as_slice()),
        ] {
            let mut engine = Engine::new().unwrap();
            engine.write(b"OLD\r\n");
            engine.write(prefix);
            engine.clear_screen().unwrap();
            engine.write(suffix);
            assert_eq!(engine.text().unwrap(), "NEW");
            assert_eq!(engine.take_events().0, b"");
        }
    }

    #[test]
    fn feed_marks_a_deferred_clear_when_only_the_osc_terminator_arrives() {
        let mut engine = Engine::new().unwrap();
        engine.write(b"visible\x1b]9;4;1;50");
        engine.clear_screen().unwrap();
        engine.write(b"\x1b");
        assert_eq!(engine.feed(b"\\"), (true, 1));
        assert_eq!(engine.text().unwrap(), "");
    }

    #[test]
    fn clear_screen_ends_render_hold_and_clears_every_client_selection_and_scroll_anchor() {
        let mut engine = Engine::new().unwrap();
        engine.resize(20, 3, 0, 0).unwrap();
        engine.write(b"old\r\nold\r\nold\r\nold\r\nold");
        let mut first = engine.new_view().unwrap();
        let mut second = engine.new_view().unwrap();
        for view in [&mut first, &mut second] {
            engine
                .with_view(view, |engine| {
                    engine.scroll_to(0);
                    engine.select((0, 0), (2, 0), SelectionMode::Cell).unwrap();
                    engine.snapshot().unwrap();
                })
                .unwrap();
        }
        engine.write(b"\x1b[?2026hHELD");
        engine.clear_screen().unwrap();
        assert!(!engine.mode(2026));
        for view in [&mut first, &mut second] {
            engine
                .with_view(view, |engine| {
                    assert_eq!(engine.text().unwrap(), "");
                    assert!(engine.selection().is_none());
                    assert_eq!(engine.frame().scrollback.total, 3);
                    assert_eq!(engine.frame().scrollback.offset, 0);
                })
                .unwrap();
        }
    }

    #[test]
    fn clear_screen_preserves_alternate_screen_applications() {
        let mut engine = Engine::new().unwrap();
        engine.write(b"PRIMARY\x1b[?1049h\x1b[HALTERNATE");
        assert!(engine.clear_screen().is_err());
        assert_eq!(engine.text().unwrap(), "ALTERNATE");
        engine.write(b"\x1b[?1049l");
        assert_eq!(engine.text().unwrap(), "PRIMARY");
    }

    #[test]
    fn client_views_share_output_but_keep_scroll_selection_and_search() {
        let mut engine = Engine::new().unwrap();
        engine.resize(30, 3, 8, 16).unwrap();
        engine.write(b"one\r\ntwo\r\nthree\r\nfour\r\nfive");
        let mut first = engine.new_view().unwrap();
        let mut second = engine.new_view().unwrap();
        engine
            .with_view(&mut first, |engine| {
                engine.scroll_to(0);
                engine.select((1, 0), (1, 0), SelectionMode::Word).unwrap();
                engine.find("one");
                while engine.find_pending() {
                    engine.poll_find();
                }
                assert!(engine.text().unwrap().starts_with("one"));
                assert_eq!(engine.copy().unwrap(), "one");
            })
            .unwrap();
        engine
            .with_view(&mut second, |engine| {
                assert!(engine.text().unwrap().contains("five"));
                assert!(engine.selection().is_none());
                assert_eq!(engine.find_state().total, 0);
                engine.select((1, 1), (1, 1), SelectionMode::Line).unwrap();
                assert_eq!(engine.copy().unwrap(), "two");
            })
            .unwrap();
        engine.write(b"\r\nsix");
        first.invalidate();
        second.invalidate();
        // A normal snapshot can consume Ghostty's dirty flags before either client.
        assert!(engine.text().unwrap().contains("six"));
        engine
            .with_view(&mut second, |engine| {
                assert!(engine.text().unwrap().contains("six"));
            })
            .unwrap();
        engine
            .with_view(&mut first, |engine| {
                assert!(engine.text().unwrap().starts_with("one"));
                assert_eq!(engine.copy().unwrap(), "one");
                while engine.find_pending() {
                    engine.poll_find();
                }
                assert_eq!(engine.find_state().total, 1);
            })
            .unwrap();
        engine.resize(20, 4, 8, 16).unwrap();
        engine
            .with_view(&mut first, |engine| {
                assert_eq!(engine.copy().unwrap(), "one");
                engine.select((1, 0), (2, 2), SelectionMode::Word).unwrap();
                assert_eq!(engine.copy().unwrap(), "one\ntwo\nthree");
            })
            .unwrap();
        engine
            .with_view(&mut second, |engine| {
                assert_eq!(engine.copy().unwrap(), "two");
                engine.select((1, 1), (1, 0), SelectionMode::Line).unwrap();
                assert_eq!(engine.copy().unwrap(), "one\ntwo");
            })
            .unwrap();
        // Tracked view references can be freed after their terminal disappears.
        drop(engine);
        drop(first);
        drop(second);
    }

    #[test]
    fn synchronized_output_holds_each_clients_own_viewport() {
        let mut engine = Engine::new().unwrap();
        engine.resize(20, 3, 8, 16).unwrap();
        engine.write(b"one\r\ntwo\r\nthree\r\nfour\r\nfive");
        let mut first = engine.new_view().unwrap();
        let mut second = engine.new_view().unwrap();
        let earlier = engine
            .with_view(&mut first, |engine| {
                engine.scroll_to(0);
                engine.text().unwrap()
            })
            .unwrap();
        let later = engine
            .with_view(&mut second, |engine| engine.text().unwrap())
            .unwrap();
        engine.write(b"\x1b[?2026h\r\x1b[2Kchanged");
        let mut attached_during_hold = engine.new_view().unwrap();
        engine
            .with_view(&mut attached_during_hold, |engine| {
                assert_eq!(engine.text().unwrap(), later)
            })
            .unwrap();
        for _ in 0..2 {
            engine
                .with_view(&mut first, |engine| {
                    assert_eq!(engine.text().unwrap(), earlier)
                })
                .unwrap();
            engine
                .with_view(&mut second, |engine| {
                    assert_eq!(engine.text().unwrap(), later)
                })
                .unwrap();
        }
        engine.write(b"\x1b[?2026l");
        engine
            .with_view(&mut second, |engine| {
                assert!(engine.text().unwrap().contains("changed"))
            })
            .unwrap();
        engine
            .with_view(&mut first, |engine| {
                assert_eq!(engine.text().unwrap(), earlier)
            })
            .unwrap();
        // An empty hold fills the shared scratch buffer with a scrolled view.
        // The normal incremental buffer must retain its own unchanged rows.
        let complete = engine.text().unwrap();
        engine.write(b"\x1b[?2026h");
        engine
            .with_view(&mut first, |engine| {
                assert_eq!(engine.text().unwrap(), earlier)
            })
            .unwrap();
        engine.write(b"\x1b[?2026l");
        assert_eq!(engine.text().unwrap(), complete);
    }

    #[test]
    fn reused_hold_caches_refresh_rows_consumed_by_other_views() {
        let mut engine = Engine::new().unwrap();
        engine.resize(30, 3, 0, 0).unwrap();
        let mut first = engine.new_view().unwrap();
        let mut second = engine.new_view().unwrap();
        for frame in 0..4 {
            let complete = format!("complete {frame}");
            // The shared cache consumes the changed row before both held
            // caches. All views have the same appearance and viewport.
            engine.write(format!("\r\x1b[2K{complete}").as_bytes());
            assert_eq!(engine.text().unwrap(), complete);
            engine.write(b"\x1b[?2026h\r\x1b[2Kpartial");
            for index in 0..4 {
                let view = if index % 2 == 0 {
                    &mut first
                } else {
                    &mut second
                };
                engine
                    .with_view(view, |engine| assert_eq!(engine.text().unwrap(), complete))
                    .unwrap();
            }
            engine.write(b" frame\x1b[?2026l");
            engine
                .with_view(&mut second, |engine| {
                    assert_eq!(engine.text().unwrap(), "partial frame")
                })
                .unwrap();
        }
        // Reuse also follows a changed grid size after resize ends a hold.
        engine.write(b"\x1b[?2026h\r\x1b[2Kresized");
        engine.resize(40, 4, 0, 0).unwrap();
        engine.write(b"\x1b[?2026h\r\x1b[2Kunfinished");
        for view in [&mut first, &mut second] {
            engine
                .with_view(view, |engine| {
                    assert_eq!(engine.text().unwrap(), "resized");
                    assert_eq!((engine.frame().cols, engine.frame().rows), (40, 4));
                })
                .unwrap();
        }
    }

    #[test]
    fn output_before_a_hold_survives_a_view_reopened_during_it() {
        let mut engine = Engine::new().unwrap();
        engine.resize(20, 3, 0, 0).unwrap();
        engine.write(b"old\r\n\r\nend");
        let mut view = engine.new_view().unwrap();
        engine
            .with_view(&mut view, |view| {
                assert_eq!(view.text().unwrap(), "old\n\nend")
            })
            .unwrap();
        view.set_active(false);
        engine.write(b"\x1b[Hnew\x1b[3H\x1b[?2026h");
        view.set_active(true);
        engine
            .with_view(&mut view, |view| {
                view.snapshot().unwrap();
                assert_eq!(viewport_text(view.frame(), view.cells()), "new\n\nend");
            })
            .unwrap();
        engine.write(b"!\x1b[?2026l");
        engine
            .with_view(&mut view, |view| {
                view.snapshot().unwrap();
                assert_eq!(viewport_text(view.frame(), view.cells()), "new\n\n!nd");
            })
            .unwrap();
    }

    #[test]
    fn inactive_views_keep_scroll_selection_search_and_theme_when_reactivated_during_a_hold() {
        let mut engine = Engine::new().unwrap();
        engine.resize(20, 3, 0, 0).unwrap();
        engine.write(b"one\r\ntwo\r\nthree\r\nfour\r\nfive");
        let mut view = engine.new_view().unwrap();
        let light = Theme::adwaita(false);
        view.set_theme(&light);
        engine
            .with_view(&mut view, |engine| {
                engine.scroll_to(0);
                engine.select((0, 0), (2, 0), SelectionMode::Cell).unwrap();
                engine.find("one");
            })
            .unwrap();
        engine.write(b"\x1b[?2026h");
        engine
            .with_view(&mut view, |engine| {
                assert_eq!(engine.text().unwrap(), "one\ntwo\nthree")
            })
            .unwrap();
        view.set_active(false);
        engine.write(b"\x1b[?2026l");
        for _ in 0..3 {
            engine.write(b"\x1b[?2026h\r\x1b[2Kcomplete\x1b[?2026l");
        }
        engine.write(b"\x1b[?2026h\r\x1b[2Kpartial");
        view.set_active(true);
        let mut new_view = engine.new_view().unwrap();
        let complete = engine
            .with_view(&mut new_view, |engine| engine.text().unwrap())
            .unwrap();
        engine
            .with_view(&mut view, |engine| {
                // As for a new subscription, use the complete base frozen frame
                // until release; never read the already modified live terminal.
                assert_eq!(engine.text().unwrap(), complete);
                assert!(!complete.contains("partial"));
                assert!(engine.copy().is_err());
            })
            .unwrap();
        engine.write(b"\x1b[?2026l");
        engine
            .with_view(&mut view, |engine| {
                assert_eq!(engine.text().unwrap(), "one\ntwo\nthree");
                assert_eq!(engine.frame().scrollback.offset, 0);
                assert_eq!(engine.frame().background, light.background);
                assert_eq!(engine.copy().unwrap(), "one");
                while engine.find_pending() {
                    engine.poll_find();
                }
                assert_eq!(engine.find_state().total, 1);
            })
            .unwrap();
    }

    type HistoryRendition = (String, [u8; 3], [u8; 3], u8, u8, [u8; 3]);

    fn rendered_history(engine: &mut Engine) -> Vec<HistoryRendition> {
        engine.snapshot().unwrap();
        let total = engine.frame.scrollback.total;
        let mut result = Vec::new();
        for row in 0..total {
            engine.scroll_to(row);
            engine.snapshot().unwrap();
            let local = row - engine.frame.scrollback.offset;
            let start = local as usize * engine.frame.cols as usize;
            for cell in &engine.cells[start..start + engine.frame.cols as usize] {
                // VT represents a background-only blank as a literal space.
                // Include those cells in the exact rendition comparison too.
                if cell.flags & 64 == 0 {
                    let text = if cell.text().is_empty() && cell.bg != engine.frame.background {
                        " "
                    } else {
                        cell.text()
                    };
                    if !text.is_empty() {
                        result.push((
                            text.to_owned(),
                            cell.fg,
                            cell.bg,
                            cell.flags,
                            cell.decoration,
                            cell.underline_color,
                        ));
                    }
                }
            }
        }
        result
    }

    #[test]
    fn checkpoints_restore_cell_colors_attributes_and_unicode_across_reflow() {
        let mut old = Engine::new().unwrap();
        old.resize(12, 3, 0, 0).unwrap();
        old.set_theme(&Theme::adwaita(true)).unwrap();
        old.write(
            concat!(
                "\x1b[31;44mINDEX\x1b[38;5;201;48;5;22mEXTENDED\x1b[0m\r\n",
                "\x1b[38;2;12;34;56;48;2;78;90;123;1;3;4;5;9m你好 e\u{301} 🦀 wrapped",
                "\x1b[0m plain\r\n\r\n",
                "\x1b[4:2;53;58;2;200;30;70mDOUBLE\x1b[4:3mCURLY\x1b[4:4mDOT\x1b[4:5mDASH\x1b[0m\r\n",
                "\x1b[7;2;8mATTR\x1b[0m\r\n",
                // No SGR reset before capture, with a background on the last row.
                "\x1b[38;2;111;112;113;48;2;21;22;23mFINAL"
            )
            .as_bytes(),
        );
        let snapshot = old.checkpoint(MAX_PANE_BYTES).unwrap();
        let expected = rendered_history(&mut old);
        let mut fresh = Engine::restore(&snapshot, Default::default()).unwrap();
        fresh.set_theme(&Theme::adwaita(true)).unwrap();
        for cols in [12, 19, 9] {
            fresh.resize(cols, 3, 0, 0).unwrap();
            assert_eq!(rendered_history(&mut fresh), expected, "{cols} columns");
            fresh
                .select(
                    (0, 0),
                    (cols - 1, fresh.frame.scrollback.total as u32 - 1),
                    SelectionMode::Cell,
                )
                .unwrap();
            assert!(
                fresh
                    .copy()
                    .unwrap()
                    .contains("你好 e\u{301} 🦀 wrapped plain\n\nDOUBLECURLYDOTDASH\nATTR\nFINAL")
            );
            fresh.find("你好 e\u{301} 🦀 wrapped");
            while fresh.find_pending() {
                fresh.poll_find();
            }
            assert_eq!(fresh.find_state().total, 1);
        }
        fresh.scroll(0, true);
        fresh.prepare_shell((0, 0)).unwrap();
        fresh.write(b"Z");
        fresh.snapshot().unwrap();
        let new = fresh.cells.iter().find(|cell| cell.text() == "Z").unwrap();
        assert_eq!(
            (new.fg, new.bg, new.flags),
            (
                Theme::adwaita(true).foreground,
                Theme::adwaita(true).background,
                0
            )
        );
        assert!(fresh.events.replies.is_empty());
        assert!(fresh.events.notifications.is_empty());
    }

    #[test]
    fn restored_colors_keep_program_overrides_and_use_current_theme_defaults() {
        let mut old = Engine::new().unwrap();
        old.set_theme(&Theme::adwaita(true)).unwrap();
        old.write(b"\x1b]4;1;rgb:01/02/03\x1b\\\x1b]10;rgb:04/05/06\x1b\\\x1b[31mI\x1b[0mD\x1b[38;2;7;8;9mR\x1b[32mT");
        let mut fresh =
            Engine::restore(&old.checkpoint(MAX_PANE_BYTES).unwrap(), Default::default()).unwrap();
        for dark in [false, true] {
            let theme = Theme::adwaita(dark);
            fresh.set_theme(&theme).unwrap();
            fresh.snapshot().unwrap();
            assert_eq!(fresh.cells[0].fg, [1, 2, 3]);
            assert_eq!(fresh.cells[1].fg, [4, 5, 6]);
            assert_eq!(fresh.cells[2].fg, [7, 8, 9]);
            assert_eq!(fresh.cells[3].fg, theme.palette[2]);
            assert_eq!(fresh.cells[0].bg, theme.background);
        }
    }

    #[test]
    fn restored_unwritten_gaps_have_default_rendition() {
        let mut old = Engine::new().unwrap();
        old.resize(12, 3, 0, 0).unwrap();
        old.set_theme(&Theme::adwaita(true)).unwrap();
        old.write("\x1b[31;44mA\x1b[0m\x1b[4CB\x1b[32;45mC\x1b[0m\x1b[2CD\r\n\r\n\x1b[31;44m你好 e\u{301} 🦀\x1b[0m\x1b[2CZ wrapped\r\n".as_bytes());
        let mut fresh =
            Engine::restore(&old.checkpoint(MAX_PANE_BYTES).unwrap(), Default::default()).unwrap();
        fresh.set_theme(&Theme::adwaita(true)).unwrap();
        old.scroll_to(0);
        fresh.scroll_to(0);
        old.snapshot().unwrap();
        fresh.snapshot().unwrap();
        for x in 0..10 {
            assert_eq!(
                (fresh.cells[x].fg, fresh.cells[x].bg, fresh.cells[x].flags),
                (old.cells[x].fg, old.cells[x].bg, old.cells[x].flags),
                "column {x}"
            );
        }
        for cols in [12, 19] {
            fresh.resize(cols, 3, 0, 0).unwrap();
            fresh.snapshot().unwrap();
            fresh
                .select(
                    (0, 0),
                    (cols - 1, fresh.frame.scrollback.total as u32 - 1),
                    SelectionMode::Cell,
                )
                .unwrap();
            assert_eq!(
                fresh.copy().unwrap(),
                "A    BC  D\n\n你好 e\u{301} 🦀  Z wrapped"
            );
        }
    }

    #[test]
    fn compact_styled_snapshot_restores_without_replay_expansion() {
        let mut old = Engine::new().unwrap();
        old.resize(1000, 131, 0, 0).unwrap();
        let line = concat!(
            "\x1b[1;2;3;5;7;8;9;53m\x1b[4:3m\x1b[38;2;1;2;3m\x1b[48;2;4;5;6m\x1b[58;2;13;14;15mA",
            "\x1b[4:5m\x1b[38;2;7;8;9m\x1b[48;2;10;11;12m\x1b[58;2;16;17;18mB"
        )
        .repeat(500);
        for _ in 0..131 {
            old.write(line.as_bytes());
            old.write(b"\r\n");
        }
        // A compact style table and cell grid can expand beyond the replay
        // budget when every cell switches styles. The valid file stays small.
        let snapshot = old.checkpoint(MAX_PANE_BYTES).unwrap();
        let mut fresh = Engine::restore(&snapshot, Default::default()).unwrap();
        assert_eq!(fresh.dimensions(), (1000, 131));
        fresh.scroll_to(0);
        fresh.snapshot().unwrap();
        assert_eq!(fresh.cells[0].text(), "A");
        assert_eq!(fresh.cells[0].fg, [4, 5, 6]);
        assert_eq!(fresh.cells[1].text(), "B");
        assert_eq!(fresh.cells[1].fg, [10, 11, 12]);
        assert!(Engine::restore(&vec![0; MAX_PANE_BYTES + 1], Default::default()).is_err());
    }

    #[test]
    fn snapshot_controls_are_sanitized_and_invalid_page_dimensions_are_rejected() {
        let mut old = Engine::new().unwrap();
        old.resize(2, 1, 0, 0).unwrap();
        old.write(b"X");
        let snapshot = old.checkpoint(MAX_PANE_BYTES).unwrap();
        // Pinned v1 envelope is 10 bytes; records have tag/length/CRC32C.
        // Locate the first PAGE, whose 20-byte header precedes this fixture's
        // empty style/hyperlink tables and one row of bare one-byte cells.
        let mut record = 10;
        while u16::from_le_bytes(snapshot[record..record + 2].try_into().unwrap()) != 3 {
            let len = u32::from_le_bytes(snapshot[record + 2..record + 6].try_into().unwrap());
            record += 10 + len as usize;
        }
        let len = u32::from_le_bytes(snapshot[record + 2..record + 6].try_into().unwrap()) as usize;
        let page = record + 10;
        assert_eq!(&snapshot[page + 4..page + 8], &[0; 4]);
        assert_eq!((snapshot[page + 20] >> 4) & 3, 0);
        assert_eq!(snapshot[page + 23], b'X');
        for (offset, replacement) in [
            (page + 23, vec![0x07]),
            (page + 23, vec![0x1b]),
            (page + 23, vec![0x9b]),
            (page, vec![0xff; 4]),
        ] {
            let mut damaged = snapshot.clone();
            damaged[offset..offset + replacement.len()].copy_from_slice(&replacement);
            let mut crc = !0u32;
            for byte in damaged[record..record + 6]
                .iter()
                .chain(&damaged[page..page + len])
            {
                crc ^= *byte as u32;
                for _ in 0..8 {
                    crc = (crc >> 1) ^ (0x82f63b78 & 0u32.wrapping_sub(crc & 1));
                }
            }
            damaged[record + 6..record + 10].copy_from_slice(&(!crc).to_le_bytes());
            let result = Engine::restore(&damaged, Default::default());
            if offset == page {
                assert!(result.is_err());
                continue;
            }
            let mut fresh = result.unwrap();
            assert_eq!(fresh.text().unwrap(), "?");
            fresh.write(b"Y");
            assert_eq!(fresh.text().unwrap(), "?Y");
            assert!(fresh.events.replies.is_empty());
            assert!(fresh.events.notifications.is_empty());
        }
    }

    #[test]
    fn checkpoints_restore_unicode_and_reflow_wrapped_history() {
        let mut old = Engine::new().unwrap();
        old.resize(12, 3, 0, 0).unwrap();
        let line = "before 你好 e\u{301} 🦀 after a long wrapped line";
        old.write(format!("{line}\r\nsecond hard line\r\nthird\r\nfourth\r\n").as_bytes());
        let snapshot = old.checkpoint(MAX_PANE_BYTES).unwrap();
        let mut fresh = Engine::restore(&snapshot, Default::default()).unwrap();
        assert_eq!(fresh.dimensions(), (12, 3));
        for cols in [12, 19] {
            fresh.resize(cols, 3, 0, 0).unwrap();
            fresh.find(line);
            while fresh.find_pending() {
                fresh.poll_find();
            }
            assert_eq!(fresh.find_state().total, 1);
            fresh.snapshot().unwrap();
            let total = fresh.frame.scrollback.total;
            fresh
                .select((0, 0), (cols - 1, total as u32 - 1), SelectionMode::Cell)
                .unwrap();
            let text = fresh.copy().unwrap();
            assert!(text.contains(line), "{text:?}");
            assert!(text.contains("second hard line\nthird\nfourth"), "{text:?}");
        }
    }

    #[test]
    fn checkpoint_restores_native_state_before_clean_shell_handoff() {
        for unfinished in [
            b"\x1b[".as_slice(),
            b"\x1b]2;unfinished",
            b"\xf0\x9f",
            b"\x1bPqunfinished",
            b"\x1b_Ga=T;unfinished",
        ] {
            let mut old = Engine::new().unwrap();
            old.write(b"\x1b]2;old title\x07\x1b]8;;https://example.com\x07primary history\x1b]8;;\x07\r\n\x1b[?1h\x1b[?1004h\x1b[?2004h\x1b[?1000h\x1b[?5;2031h\x1b[?1049halternate content\x1b[>31u\x1b[4 q\x1b[?2026h");
            old.write(unfinished);
            old.snapshot().unwrap();
            let mut fresh =
                Engine::restore(&old.checkpoint(MAX_PANE_BYTES).unwrap(), Default::default())
                    .unwrap();
            assert!(fresh.mode(0));
            assert!(fresh.mode(1004));
            assert!(fresh.mode(2004));
            assert!(fresh.mode(2026));
            assert!(fresh.mode(2031));
            assert!(fresh.events.replies.is_empty());
            assert_eq!(fresh.metadata(false), "old title");
            assert!(fresh.text().unwrap().contains("alternate content"));
            fresh.snapshot().unwrap();
            assert_eq!(fresh.frame.cursor_style, CursorStyle::Underline as u8);
            assert_eq!(
                (fresh.frame.cursor_x, fresh.frame.cursor_y),
                (old.frame.cursor_x, old.frame.cursor_y)
            );
            assert_eq!(fresh.frame.cursor_blink, 0);
            fresh.prepare_shell((0, 0)).unwrap();
            assert!(!fresh.mode(0));
            assert!(!fresh.mode(1004));
            assert!(!fresh.mode(2026));
            assert!(fresh.mode(5));
            assert_eq!(
                fresh.key("Up", layout(0), 0, KeyAction::Press, ""),
                b"\x1b[A"
            );
            assert_eq!(fresh.paste("input").unwrap(), b"input");
            assert_eq!(fresh.metadata(false), "");
            fresh.write(b"fresh shell\r\n");
            let text = fresh.text().unwrap();
            assert!(
                text.contains("primary history") && text.contains("fresh shell"),
                "{text:?}"
            );
            assert!(!text.contains("alternate content") && !text.contains("unfinished"));
            fresh.snapshot().unwrap();
            assert_eq!(fresh.hyperlinks.targets, ["https://example.com"]);
            fresh.write(b"\x1b[?47h");
            assert!(fresh.text().unwrap().contains("alternate content"));
        }
    }

    #[test]
    fn checkpoint_keeps_primary_cursor_shape_after_alternate_selects_default() {
        let mut old = Engine::new().unwrap();
        old.write(b"\x1b[3 q\x1b[?1049h\x1b[0 q");
        let checkpoint = old.checkpoint(MAX_PANE_BYTES).unwrap();
        let mut fresh = Engine::restore(&checkpoint, Default::default()).unwrap();
        fresh.prepare_shell((0, 0)).unwrap();
        fresh.set_cursor_style(CursorStyle::default()).unwrap();
        fresh.set_cursor_blink(true).unwrap();
        fresh.snapshot().unwrap();
        assert_eq!(fresh.frame.cursor_style, CursorStyle::Underline as u8);
    }

    #[test]
    fn checkpoints_omit_large_unfinished_input_without_mutating_the_live_parser() {
        let mut old = Engine::new().unwrap();
        old.write(b"primary history\r\n");
        let before = old.checkpoint(MAX_PANE_BYTES).unwrap();
        old.write(b"\x1b]2;");
        old.write(&vec![b'a'; 64 * 1024 + 1]);
        let snapshot = old.checkpoint(MAX_PANE_BYTES).unwrap();
        assert_eq!(snapshot, before);
        // The oversized title is discarded by the parser's own limits. A
        // smaller continuation still completes normally after checkpointing.
        old.write(b"\x07\x1b]2;live ");
        old.checkpoint(MAX_PANE_BYTES).unwrap();
        old.write(b"parser\x07");
        assert_eq!(old.metadata(false), "live parser");
        let mut fresh = Engine::restore(&snapshot, Default::default()).unwrap();
        fresh.write(b"fresh shell");
        assert!(fresh.text().unwrap().contains("fresh shell"));
    }

    #[test]
    fn checkpoints_keep_complete_kitty_images_and_omit_unfinished_transfers() {
        let mut old = Engine::new().unwrap();
        old.resize(80, 24, 8, 16).unwrap();
        old.write(b"\x1b_Ga=t,f=32,s=1,v=1,i=6122;BwcH/w==\x1b\\");
        old.write(b"\x1b_Ga=T,f=32,s=2,v=2,i=6123,c=1,r=1,m=1;CVF8A9Na\x1b\\");
        assert_eq!(old.events.replies, b"\x1b_Gi=6122;OK\x1b\\");
        let checkpoint = old.checkpoint(MAX_PANE_BYTES).unwrap();
        assert!(
            !checkpoint
                .windows(6)
                .any(|bytes| bytes == [9, 81, 124, 3, 211, 90])
        );
        let mut fresh = Engine::restore(&checkpoint, Default::default()).unwrap();
        fresh.prepare_shell((8, 16)).unwrap();
        let last_chunk = b"\x1b_Gm=0;B/8HBwf/BwcH/w==\x1b\\";
        old.events.replies.clear();
        old.write(last_chunk);
        assert_eq!(old.events.replies, b"\x1b_Gi=6123;OK\x1b\\");
        fresh.write(last_chunk);
        assert!(!fresh.events.replies.windows(4).any(|part| part == b"6123"));
        fresh.events.replies.clear();
        fresh.write(b"\x1b_Ga=p,i=6122,c=1,r=1\x1b\\");
        assert_eq!(fresh.events.replies, b"\x1b_Gi=6122;OK\x1b\\");
        let mut view = fresh.new_view().unwrap();
        fresh
            .with_view(&mut view, |active| {
                active.snapshot().unwrap();
                let graphics = active.graphics().0.unwrap();
                let [placement] = graphics.placements.as_slice() else {
                    panic!("Expected a restored image placement");
                };
                let image = active.graphics_image(graphics.images[0]).unwrap();
                assert_eq!(image.pixels, [7, 7, 7, 255]);
                assert_eq!(placement.image, graphics.images[0].key);
                let pixels = std::sync::Arc::downgrade(&image);
                drop(image);
                assert!(pixels.upgrade().is_none());
            })
            .unwrap();
    }

    #[test]
    fn exhausted_hold_budget_does_not_copy_uncached_graphics_pixels() {
        let mut engine = Engine::new().unwrap();
        engine.resize(12, 4, 8, 16).unwrap();
        let resources = Rc::new(ViewResources::default());
        let view = engine.new_view_in(&resources).unwrap();
        resources.set_graphics_hold_bytes(MAX_GRAPHICS_HOLD_BYTES);
        engine.write(b"\x1b_Ga=T,f=24,s=1,v=1,c=1,r=1,C=1,q=2;/wAA\x1b\\\x1b[?2026h");
        assert!(view.check_resources().is_ok());
        assert!(!view.render_captured());
        assert!(engine.events.graphics.pixels.is_empty());
        assert!(!engine.events.graphics.has_held_pixels());
        assert_eq!(resources.graphics_hold_bytes(), MAX_GRAPHICS_HOLD_BYTES);
        resources.set_graphics_hold_bytes(0);
        engine.write(b"\x1b[?2026l\x1b[?2026h");
        assert!(view.render_captured());
    }

    #[test]
    fn synchronized_captures_release_old_generations_without_view_updates() {
        let mut engine = Engine::new().unwrap();
        engine.resize(12, 4, 8, 16).unwrap();
        let _view = engine.new_view().unwrap();
        for id in 1..=16 {
            engine.write(
                format!("\x1bc\x1b_Ga=T,i={id},f=24,s=1,v=1,c=1,r=1,C=1,q=2;/wAA\x1b\\\x1b[?2026h")
                    .as_bytes(),
            );
            assert!(engine.events.graphics.has_held_pixels());
            assert_eq!(engine.events.graphics.pixels.len(), 1);
            engine.write(b"\x1b[?2026l");
            assert!(engine.events.graphics.pixels.is_empty());
        }
    }

    #[test]
    fn fresh_shell_prompt_starts_below_restored_above_text_images() {
        let mut old = Engine::new().unwrap();
        old.resize(24, 5, 8, 16).unwrap();
        old.write(b"\x1b[2;1H\x1b_Ga=T,f=24,i=5,s=4,v=1,c=16,r=2,C=1,q=2;/wAA/wAA/wAA/wAA\x1b\\");
        let checkpoint = old.checkpoint(MAX_PANE_BYTES).unwrap();
        let mut fresh = Engine::restore(&checkpoint, Default::default()).unwrap();
        fresh.prepare_shell((8, 16)).unwrap();
        fresh.write(b"$ ");
        let mut view = fresh.new_view().unwrap();
        fresh
            .with_view(&mut view, |active| {
                active.snapshot().unwrap();
                assert_eq!(active.frame().cursor_y, 3);
                assert_eq!(active.cells()[3 * 24].text(), "$");
                let graphics = active.graphics().0.unwrap();
                assert_eq!(graphics.placements[0].cell, [0, 1]);
            })
            .unwrap();
    }

    #[test]
    fn restored_images_that_extend_past_the_grid_are_clipped_before_the_new_prompt() {
        for sizing in ["c=8,r=10", "c=8"] {
            let mut old = Engine::new().unwrap();
            old.resize(24, 5, 8, 16).unwrap();
            old.write(
                format!(
                    "\x1b[2;1H\x1b_Ga=T,f=24,i=5,s=2,v=5,{sizing},C=1,q=2;{}\x1b\\",
                    "/wAA".repeat(10)
                )
                .as_bytes(),
            );
            let checkpoint = old.checkpoint(MAX_PANE_BYTES).unwrap();
            let mut fresh = Engine::restore(&checkpoint, Default::default()).unwrap();
            fresh.prepare_shell((8, 16)).unwrap();
            fresh.write(b"$ ");
            let checkpoint = fresh.checkpoint(MAX_PANE_BYTES).unwrap();
            let mut restored = Engine::restore(&checkpoint, Default::default()).unwrap();
            restored.resize(24, 5, 8, 16).unwrap();
            let mut view = restored.new_view().unwrap();
            restored
                .with_view(&mut view, |active| {
                    active.snapshot().unwrap();
                    assert_eq!(active.cells()[4 * 24].text(), "$");
                    let graphics = active.graphics().0.unwrap();
                    let placement = graphics.placements[0];
                    assert_eq!(placement.cell, [0, 0]);
                    assert_eq!(placement.source, [0, 0, 2, 5]);
                    assert_eq!(placement.fit_rows, Some([0, 4]));
                    for metrics in [[8.0, 16.0], [16.0, 16.0]] {
                        assert_eq!(
                            placement
                                .bounds(metrics, graphics.cell_pixels, graphics.cell_subpixels)
                                .clip_y,
                            Some([0.0, 64.0])
                        );
                    }
                })
                .unwrap();
        }
    }

    #[test]
    fn restored_margin_rows_drive_scrolling_and_deletion_across_viewer_sizes() {
        for (sizing, [width, height], owner_after) in [
            ("c=1,", [1, 6], [2, 16]),
            ("r=3,", [1, 6], [4, 28]),
            ("", [8, 48], [8, 64]),
            ("c=1,r=3,", [1, 6], [4, 24]),
        ] {
            let mut engine = Engine::new().unwrap();
            engine.resize(12, 4, 8, 16).unwrap();
            engine.write(
                format!(
                    "\x1b[2;4r\x1b[2;1H\x1b_Ga=T,f=24,i=5,s={width},v={height},{sizing}C=1,q=2;{}\x1b\\",
                    "/wAA".repeat((width * height) as usize)
                )
                .as_bytes(),
            );
            engine.write(b"\x1b[4;1H\n\x1b[2;1H\x1bM\x1bM");

            let checkpoint = engine.checkpoint(MAX_PANE_BYTES).unwrap();
            let mut restored = Engine::restore(&checkpoint, Default::default()).unwrap();
            restored.resize(12, 4, 8, 16).unwrap();
            let mut view = restored.new_view().unwrap();
            restored
                .with_view(&mut view, |active| {
                    active.snapshot().unwrap();
                    let layout = active.graphics().0.unwrap();
                    let [placement] = layout.placements.as_slice() else {
                        panic!("Expected a clipped image placement for {sizing:?}");
                    };
                    assert_eq!(placement.cell, [0, 3]);
                    assert_eq!(placement.source, [0, 0, width, height]);
                    assert_eq!(placement.fit_rows, Some([1, 1]));
                    let bounds =
                        placement.bounds([8.0, 16.0], layout.cell_pixels, layout.cell_subpixels);
                    assert_eq!(bounds.rect, [0.0, 32.0, 8.0, 48.0]);
                    assert_eq!(bounds.visible_y(64.0), Some([48.0, 64.0]));
                })
                .unwrap();

            restored
                .resize(12, 4, owner_after[0], owner_after[1])
                .unwrap();
            view.set_graphics_viewport(GraphicsViewport {
                cell_pixels: [8, 16],
                canvas_pixels: [96, 64],
                cell_subpixels: None,
            });
            restored.write(b"\x1b[2;4r\x1b[4;1H\n");
            restored
                .with_view(&mut view, |active| {
                    active.snapshot().unwrap();
                    let layout = active.graphics().0.unwrap();
                    let [placement] = layout.placements.as_slice() else {
                        panic!(
                            "Expected the subscriber to see the scrolled placement for {sizing:?}"
                        );
                    };
                    assert_eq!(placement.cell, [0, 2]);
                    assert_eq!(placement.fit_rows, Some([1, 1]));
                    let bounds =
                        placement.bounds([8.0, 16.0], layout.cell_pixels, layout.cell_subpixels);
                    assert_eq!(bounds.visible_y(64.0), Some([32.0, 48.0]));
                })
                .unwrap();

            restored.write(b"\x1b_Ga=d,d=y,y=3,q=2\x1b\\");
            restored
                .with_view(&mut view, |active| {
                    active.snapshot().unwrap();
                    assert!(
                        active.graphics().0.is_none(),
                        "Placement still visible for {sizing:?}"
                    );
                })
                .unwrap();
        }
    }

    #[test]
    fn restored_margin_footprint_survives_owner_font_narrowing() {
        let mut engine = Engine::new().unwrap();
        engine.resize(12, 4, 8, 16).unwrap();
        engine.write(
            format!(
                "\x1b[?69h\x1b[2;4s\x1b[2;4r\x1b[2;4H\x1b_Ga=T,f=24,i=5,s=8,v=48,C=1,q=2;{}\x1b\\",
                "/wAA".repeat(8 * 48)
            )
            .as_bytes(),
        );
        engine.write(b"\x1b[4;2H\n");

        let checkpoint = engine.checkpoint(MAX_PANE_BYTES).unwrap();
        let mut restored = Engine::restore(&checkpoint, Default::default()).unwrap();
        restored.resize(12, 4, 4, 16).unwrap();
        let mut view = restored.new_view().unwrap();
        view.set_graphics_viewport(GraphicsViewport {
            cell_pixels: [8, 16],
            canvas_pixels: [96, 64],
            cell_subpixels: None,
        });

        restored.write(b"\x1b[?69h\x1b[2;4s\x1b[2;4r\x1b[4;2H\n");
        restored
            .with_view(&mut view, |active| {
                active.snapshot().unwrap();
                let layout = active.graphics().0.unwrap();
                let [placement] = layout.placements.as_slice() else {
                    panic!("Expected a placement clipped at both scrolls");
                };
                assert_eq!(placement.cell, [3, 1]);
                assert_eq!(placement.fit_rows, Some([2, 1]));
                assert_eq!(placement.source, [0, 0, 8, 48]);
            })
            .unwrap();
    }

    #[test]
    fn margin_scroll_preserves_a_fractionally_occupied_row() {
        let mut engine = Engine::new().unwrap();
        engine.resize(12, 4, 8, 16).unwrap();
        engine.write(
            format!(
                "\x1b[2;4r\x1b[2;1H\x1b_Ga=T,f=24,i=5,s=17,v=35,c=1,C=1,q=2;{}\x1b\\",
                "/wAA".repeat(17 * 35)
            )
            .as_bytes(),
        );
        // The original height of 280/17 pixels occupies part of a second row.
        engine.write(b"\x1b[4;1H\n");
        let mut view = engine.new_view().unwrap();
        view.set_graphics_viewport(GraphicsViewport {
            cell_pixels: [12, 16],
            canvas_pixels: [144, 64],
            cell_subpixels: None,
        });
        engine
            .with_view(&mut view, |active| {
                active.snapshot().unwrap();
                let layout = active.graphics().0.unwrap();
                let [placement] = layout.placements.as_slice() else {
                    panic!("Expected the wider viewport to show the surviving row");
                };
                assert_eq!(placement.cell, [0, 1]);
                assert_eq!(placement.source, [0, 0, 17, 35]);
                assert_eq!(placement.fit_rows, Some([1, 1]));
                assert_eq!(
                    placement
                        .bounds([12.0, 16.0], layout.cell_pixels, layout.cell_subpixels)
                        .clip_y,
                    Some([16.0, 32.0])
                );
            })
            .unwrap();
    }

    #[test]
    fn restored_history_images_cannot_cover_the_new_prompt_at_wider_cell_sizes() {
        use gmux_protocol::graphics::Layer;

        for relative in [false, true] {
            let mut old = Engine::new().unwrap();
            old.resize(24, 5, 8, 16).unwrap();
            if relative {
                old.write(b"\x1b_Ga=T,U=1,f=24,i=5,p=1,s=1,v=1,c=1,r=1,q=2;AAD/\x1b\\");
                old.write("\x1b[38;5;5m\u{10eeee}\u{0305}\u{0305}\x1b[39m".as_bytes());
                old.write(
                    b"\x1b_Ga=T,f=24,i=6,p=1,P=5,Q=1,V=-4,s=1,v=4,c=1,q=2;/wAA/wAA/wAA/wAA\x1b\\",
                );
            } else {
                old.write(b"\x1b_Ga=T,f=24,i=5,s=1,v=4,c=1,C=1,q=2;/wAA/wAA/wAA/wAA\x1b\\");
                old.write(&b"\r\n".repeat(8));
            }
            old.write(b"\x1b[1;3Hhistory");
            let checkpoint = old.checkpoint(MAX_PANE_BYTES).unwrap();
            let mut fresh = Engine::restore(&checkpoint, Default::default()).unwrap();
            fresh.prepare_shell((8, 16)).unwrap();
            fresh.write(b"$ ");

            let mut view = fresh.new_view().unwrap();
            fresh
                .with_view(&mut view, |active| {
                    active.snapshot().unwrap();
                    assert!(active.graphics().0.is_none_or(|graphics| {
                        graphics
                            .placements
                            .iter()
                            .all(|p| p.layer != Layer::AboveText)
                    }));
                    assert_eq!(active.frame().cursor_y, 1);
                })
                .unwrap();
            view.set_graphics_viewport(GraphicsViewport {
                cell_pixels: [24, 16],
                canvas_pixels: [576, 80],
                cell_subpixels: None,
            });
            fresh
                .with_view(&mut view, |active| {
                    active.snapshot().unwrap();
                    assert_eq!(active.cells()[24].text(), "$");
                    let graphics = active.graphics().0.unwrap();
                    let mut above = graphics
                        .placements
                        .iter()
                        .filter(|p| p.layer == Layer::AboveText);
                    let placement = above.next().expect("Restored image in wider viewport");
                    assert!(above.next().is_none());
                    assert_eq!(placement.cell, [0, -4]);
                    assert_eq!(
                        placement
                            .bounds([24.0, 16.0], graphics.cell_pixels, graphics.cell_subpixels)
                            .clip_y,
                        Some([-64.0, 16.0])
                    );
                })
                .unwrap();
        }
    }

    #[test]
    fn oversized_image_checkpoint_preserves_text() {
        let mut old = Engine::new().unwrap();
        old.write(b"saved text\r\n\x1b_Ga=t,f=32,s=1,v=1,i=6122;BwcH/w==\x1b\\");
        assert_eq!(old.events.replies, b"\x1b_Gi=6122;OK\x1b\\");
        let full = old.checkpoint(MAX_PANE_BYTES).unwrap();

        let (checkpoint, omitted_images) = old.capture_checkpoint(full.len() - 1).unwrap();
        assert!(omitted_images);
        let mut fresh = Engine::restore(&checkpoint, Default::default()).unwrap();
        assert!(fresh.text().unwrap().contains("saved text"));
        fresh.write(b"\x1b_Ga=p,i=6122,c=1,r=1\x1b\\");
        assert!(fresh.events.replies.starts_with(b"\x1b_Gi=6122;ENOENT:"));

        assert_eq!(old.checkpoint(MAX_PANE_BYTES).unwrap(), full);
    }

    #[test]
    fn checkpoint_writer_enforces_its_byte_limit() {
        let mut engine = Engine::new().unwrap();
        engine.write(b"checkpoint sample\r\n");
        let snapshot = engine.checkpoint(MAX_PANE_BYTES).unwrap();
        assert!(engine.checkpoint(0).is_err());
        assert!(engine.checkpoint(snapshot.len() - 1).is_err());
        assert_eq!(engine.checkpoint(snapshot.len()).unwrap(), snapshot);
    }

    #[test]
    fn damaged_ghostty_snapshots_never_install_partial_history() {
        let mut old = Engine::new().unwrap();
        old.write(b"saved history");
        let snapshot = old.checkpoint(MAX_PANE_BYTES).unwrap();
        let mut damaged = snapshot.clone();
        let middle = damaged.len() / 2;
        damaged[middle] ^= 0xff;
        let mut trailing = snapshot.clone();
        trailing.push(0);
        for bytes in [
            &snapshot[..0],
            &snapshot[..32],
            &snapshot[..snapshot.len() / 2],
            &snapshot[..snapshot.len() - 1],
            &damaged,
            &trailing,
        ] {
            assert!(Engine::restore(bytes, Default::default()).is_err());
        }
    }
    #[test]
    fn viewport_selection_matches_engine_bounds_across_wraps_wide_cells_and_empty_cells() {
        use gmux_protocol::{selection::Preview, session::ScreenSnapshot};
        let mut engine = Engine::new().unwrap();
        engine.resize(12, 6, 8, 16).unwrap();
        let mut preview = Preview::default();
        for (revision, text) in [
            "12345678901界 café\u{301} /tmp/a.rs\r\n     \r\nlast_line",
            "\x1b[2J\x1b[Hone two\r\nnext",
        ]
        .into_iter()
        .enumerate()
        {
            engine.write(text.as_bytes());
            for rows in [6, 3] {
                engine.resize(12, rows, 8, 16).unwrap();
                for offset in [0, 2] {
                    engine.scroll_to(offset);
                    engine.snapshot().unwrap();
                    let base = engine.frame.scrollback.offset as usize * 12;
                    let limit = base + engine.cells.len() - 1;
                    let clip = |range: Option<Selection>| {
                        range.and_then(|selection| {
                            selection.viewport((base / 12) as u64, 12, limit - base + 1)
                        })
                    };
                    for mode in [
                        SelectionMode::Cell,
                        SelectionMode::Word,
                        SelectionMode::Line,
                        SelectionMode::Rectangle,
                    ] {
                        for origin in [0, 11, 13, 17, 36, 47, limit] {
                            for endpoint in base..base + engine.cells.len() {
                                let predicted = preview.range(
                                    &ScreenSnapshot {
                                        hyperlinks: &Default::default(),
                                        hyperlink_revision: 0,
                                        glyphs: &Glyphs::default(),
                                        graphics: None,
                                        frame: engine.frame,
                                        cells: &engine.cells,
                                        row_flags: &engine.row_flags,
                                        revision: revision as u64,
                                        text_revision: revision as u64,
                                    },
                                    origin,
                                    endpoint,
                                    mode,
                                );
                                engine.clear_selection();
                                engine
                                    .select(
                                        ((origin % 12) as u16, (origin / 12) as u32),
                                        ((endpoint % 12) as u16, (endpoint / 12) as u32),
                                        mode,
                                    )
                                    .unwrap();
                                assert_eq!(
                                    clip(predicted),
                                    clip(engine.selection()),
                                    "mode {}, origin {origin}, endpoint {endpoint}, revision {revision}",
                                    mode as u8
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn selection_bounds_cache_is_invalidated_by_terminal_output() {
        let mut engine = Engine::new().unwrap();
        engine.write(b"longword tail");
        engine.select((1, 0), (4, 0), SelectionMode::Word).unwrap();
        assert_eq!(engine.copy().unwrap(), "longword");
        engine.write(b"\r\x1b[2Kone two");
        engine.select((1, 0), (1, 0), SelectionMode::Word).unwrap();
        assert_eq!(engine.copy().unwrap(), "one");
    }

    #[test]
    fn word_drag_reversal_keeps_the_starting_word_and_skips_unwritten_cells() {
        let mut engine = Engine::new().unwrap();
        engine.resize(16, 4, 8, 16).unwrap();
        engine.write(b"one middle two\r\nnext\r\n");
        engine.select((6, 0), (12, 0), SelectionMode::Word).unwrap();
        assert_eq!(engine.copy().unwrap(), "middle two");
        engine.select((6, 0), (1, 0), SelectionMode::Word).unwrap();
        assert_eq!(engine.copy().unwrap(), "one middle");
        engine.select((6, 0), (6, 0), SelectionMode::Word).unwrap();
        assert_eq!(engine.copy().unwrap(), "middle");
        engine.select((6, 0), (15, 1), SelectionMode::Word).unwrap();
        assert_eq!(engine.copy().unwrap(), "middle two\nnext");
        engine.clear_selection();
        engine.select((15, 0), (1, 0), SelectionMode::Word).unwrap();
        assert_eq!(engine.copy().unwrap(), "one middle two");
        engine
            .select((15, 0), (15, 0), SelectionMode::Word)
            .unwrap();
        assert_eq!(engine.selection(), None);
        assert_eq!(engine.copy().unwrap(), "");
        // An empty range must retain the tracked click for the next movement.
        assert_eq!(engine.selection_origin(), Some(15));
        engine.select((15, 0), (1, 1), SelectionMode::Word).unwrap();
        assert_eq!(engine.copy().unwrap(), "next");
    }

    #[test]
    fn line_selection_skips_empty_rows_but_includes_them_in_drags() {
        let mut engine = Engine::new().unwrap();
        engine.resize(16, 4, 8, 16).unwrap();
        engine.write(b"one\r\n  next  \r\n\r\n");
        engine.select((5, 1), (3, 2), SelectionMode::Line).unwrap();
        assert_eq!(engine.selection(), Some(Selection::linear(16, 47)));
        assert_eq!(engine.copy().unwrap(), "  next");
        engine.select((5, 1), (15, 1), SelectionMode::Line).unwrap();
        assert_eq!(engine.selection(), Some(Selection::linear(16, 31)));
        engine.clear_selection();
        engine.select((3, 2), (3, 2), SelectionMode::Line).unwrap();
        assert_eq!(engine.selection(), None);
        assert_eq!(engine.copy().unwrap(), "");
        assert_eq!(engine.selection_origin(), Some(35));
        engine.select((3, 2), (15, 2), SelectionMode::Line).unwrap();
        assert_eq!(engine.selection(), None);
        engine.select((3, 2), (5, 1), SelectionMode::Line).unwrap();
        assert_eq!(engine.selection(), Some(Selection::linear(16, 47)));
        engine.select((3, 2), (3, 2), SelectionMode::Line).unwrap();
        assert_eq!(engine.selection(), None);
        engine.select((3, 2), (3, 3), SelectionMode::Line).unwrap();
        assert_eq!(engine.selection(), Some(Selection::linear(32, 63)));
        engine.select((3, 2), (3, 2), SelectionMode::Line).unwrap();
        assert_eq!(engine.selection(), None);
        engine.write(b"\x1b[3;1Hnew");
        engine.select((3, 2), (3, 2), SelectionMode::Line).unwrap();
        assert_eq!(engine.selection(), Some(Selection::linear(32, 47)));
        assert_eq!(engine.copy().unwrap(), "new");
        engine.write(b"\r\x1b[2K");
        engine.select((3, 2), (3, 2), SelectionMode::Line).unwrap();
        assert_eq!(engine.selection(), None);
    }

    #[test]
    fn unit_selection_crosses_wraps_and_keeps_the_click_anchor_through_reflow() {
        let mut engine = Engine::new().unwrap();
        engine.resize(8, 5, 8, 16).unwrap();
        engine.write(b"  wrapped_word end\r\nlast");
        engine.select((0, 1), (0, 1), SelectionMode::Word).unwrap();
        assert_eq!(engine.copy().unwrap(), "wrapped_word");
        // The old click coordinates now point to "last" on a different line.
        engine.resize(20, 5, 8, 16).unwrap();
        engine.select((0, 1), (16, 0), SelectionMode::Word).unwrap();
        assert_eq!(engine.copy().unwrap(), "wrapped_word end");
        engine.clear_selection();
        engine.resize(8, 5, 8, 16).unwrap();
        engine.select((2, 1), (2, 1), SelectionMode::Line).unwrap();
        assert_eq!(engine.selection(), Some(Selection::linear(0, 23)));
        assert_eq!(engine.copy().unwrap(), "  wrapped_word end");
        engine.clear_screen().unwrap();
        engine.write(b"                      ");
        engine.select((2, 1), (2, 1), SelectionMode::Line).unwrap();
        assert_eq!(engine.selection(), Some(Selection::linear(0, 23)));
    }

    #[test]
    fn history_find_preserves_unicode_matching_and_selection_across_scrolling() {
        let mut engine = Engine::new().unwrap();
        engine.resize(30, 3, 8, 16).unwrap();
        engine.write("needle É e\u{301} İ\r\n".as_bytes());
        for i in 0..200 {
            engine.write(format!("line-{i:03}\r\n").as_bytes());
        }
        for query in ["needle", "é", "e\u{301}", "i\u{307}"] {
            engine.find(query);
            for _ in 0..100 {
                if !engine.find_pending() {
                    break;
                }
                engine.poll_find();
            }
            assert!(!engine.find_pending());
            assert_eq!(engine.find_state().total, 1, "{query}");
        }
        engine.find("needle");
        engine.poll_find();
        assert!(
            engine.find_pending(),
            "History scans must yield between batches"
        );
        while engine.find_pending() {
            engine.poll_find();
        }
        engine.snapshot().unwrap();
        assert!(engine.frame.scrollback.offset > 0);
        engine.find_advance(false);
        assert!(engine.text().unwrap().starts_with("needle"));
        engine.select((0, 0), (7, 1), SelectionMode::Cell).unwrap();
        let copied = engine.copy().unwrap();
        assert!(copied.starts_with("needle É"));
        assert!(copied.contains("line-000"));
        engine.scroll(0, true);
        engine.write(b"another line\r\n");
        assert_eq!(engine.copy().unwrap(), copied);
        engine.clear_selection();
        assert_eq!(engine.copy().unwrap(), "");
        engine
            .select((11, 201), (0, 0), SelectionMode::Cell)
            .unwrap();
        let copied = engine.copy().unwrap();
        assert!(copied.starts_with("needle É"));
        assert!(copied.ends_with("another line"));
        assert!(copied.contains("line-199"));
        engine.resize(10, 3, 8, 16).unwrap();
        assert_eq!(
            engine.copy().unwrap(),
            copied,
            "Reflow must retain selection endpoints"
        );
    }

    #[test]
    fn cell_metric_updates_preserve_completed_and_pending_history_searches() {
        let mut engine = Engine::new().unwrap();
        engine.resize(30, 3, 8, 16).unwrap();
        for i in 0..200 {
            engine.write(format!("needle {i}\r\n").as_bytes());
        }
        engine.find("needle");
        engine.poll_find();
        assert!(engine.find.pending);
        let next = engine.find.next;
        engine.resize(30, 3, 9, 18).unwrap();
        assert!(engine.find.pending);
        assert_eq!(engine.find.next, next);
        while engine.find_pending() {
            engine.poll_find();
        }
        assert_eq!(engine.find_state().total, 200);
        engine.resize(30, 3, 10, 20).unwrap();
        assert!(!engine.find_pending());
        assert_eq!(engine.find_state().total, 200);
        engine.resize(15, 3, 10, 20).unwrap();
        assert!(engine.find_pending(), "Grid reflow must restart the search");
    }
    #[test]
    fn reading_text_preserves_blank_rows_indentation_and_unicode() {
        let mut engine = Engine::new().unwrap();
        engine.resize(20, 7, 8, 16).unwrap();
        engine.write("\r\n  界é   \r\n\r\n second  \r\n\r\n".as_bytes());
        assert_eq!(engine.text().unwrap(), "\n  界é\n\n second");
    }
    #[test]
    fn interactive_paste_checks_the_active_mode_before_writing() {
        let mut engine = Engine::new().unwrap();
        engine.write(b"\x1b[6n");
        for text in ["one\rtwo", "one\ntwo", "\x1b[201~"] {
            assert_eq!(engine.encode_paste(text, false).unwrap(), None);
        }
        assert_eq!(engine.take_events().0, b"\x1b[1;1R");
        engine.write(b"\x1b[?2004h");
        assert_eq!(
            engine.encode_paste("one\ntwo", false).unwrap().unwrap(),
            b"\x1b[200~one\ntwo\x1b[201~"
        );
        assert_eq!(engine.encode_paste("\x1b[201~", false).unwrap(), None);
        assert!(engine.take_events().0.is_empty());
    }
    #[test]
    fn paste_uses_terminal_modes_and_preserves_queued_device_replies() {
        let mut engine = Engine::new().unwrap();
        engine.write(b"\x1b[6n");
        let capacity = engine.events.replies.capacity();
        let text = "one\ntwo".repeat(16384);
        assert_eq!(engine.paste(&text).unwrap(), b"one\rtwo".repeat(16384));
        assert_eq!(engine.events.replies.capacity(), capacity);
        assert_eq!(engine.take_events().0, b"\x1b[1;1R");
        engine.write(b"\x1b[?2004h");
        assert_eq!(
            engine.paste("one\ntwo 界").unwrap(),
            "\x1b[200~one\ntwo 界\x1b[201~".as_bytes()
        );
        assert_eq!(
            engine.paste("\x1b[201~\0").unwrap(),
            b"\x1b[200~ [201~ \x1b[201~"
        );
        assert!(engine.paste("").unwrap().is_empty());
    }
    #[test]
    fn incremental_snapshots_keep_clean_rows_and_follow_resize_and_scrollback() {
        let mut engine = Engine::new().unwrap();
        engine.resize(12, 3, 8, 16).unwrap();
        engine.write(b"one\r\ntwo\r\nthree");
        assert!(engine.snapshot().unwrap());
        assert!(!engine.snapshot().unwrap());
        engine.write(b"\x1b[2;1HTWO");
        assert!(engine.snapshot().unwrap());
        assert_eq!(engine.text().unwrap(), "one\nTWO\nthree");
        engine.resize(20, 3, 8, 16).unwrap();
        assert_eq!(engine.text().unwrap(), "one\nTWO\nthree");
        engine.write(b"\x1b[3;1H\r\nfour\r\nfive");
        assert_eq!(engine.text().unwrap(), "three\nfour\nfive");
        engine.scroll(-2, false);
        assert_eq!(engine.text().unwrap(), "one\nTWO\nthree");
        engine.scroll(0, true);
        assert_eq!(engine.text().unwrap(), "three\nfour\nfive");
    }

    #[test]
    fn combining_marks_appear_when_they_arrive_after_their_base() {
        let mut engine = Engine::new().unwrap();
        engine.write(b"cafe");
        engine.snapshot().unwrap();
        engine.write("\u{301}".as_bytes());
        engine.snapshot().unwrap();
        assert_eq!(engine.cells[3].text(), "e\u{301}");
    }

    #[test]
    fn narrowing_without_reflow_clears_split_wide_characters_before_editing() {
        // Ghostty #14509: a clipped wide head used to retain a missing tail,
        // so editing the last column could write past the row's cells.
        for screen in ["primary-no-wrap", "alternate", "inactive-alternate"] {
            for edit in [b"\x1b[@".as_slice(), b"\x1b[P", b"\x1b[X", b""] {
                let mut engine = Engine::new().unwrap();
                engine.resize(6, 3, 8, 16).unwrap();
                if screen == "primary-no-wrap" {
                    engine.write(b"\x1b[?7l");
                } else {
                    engine.write(b"\x1b[?47h");
                }
                engine.write("界ab一\r\nKEEP".as_bytes());
                assert_eq!(engine.text().unwrap(), "界ab一\nKEEP");
                if screen == "inactive-alternate" {
                    engine.write(b"\x1b[?47l");
                }
                engine.resize(5, 3, 8, 16).unwrap();
                if screen == "inactive-alternate" {
                    engine.write(b"\x1b[?47h");
                }
                assert_eq!(engine.text().unwrap(), "界ab\nKEEP", "{screen}");
                assert_eq!(engine.cells[4].text(), "", "Clipped head on {screen}");
                assert_eq!(engine.cells[4].flags & 64, 0);
                assert_ne!(engine.cells[1].flags & 64, 0, "Intact wide tail");
                engine.write(b"\x1b[1;5H");
                engine.write(edit);
                engine.write(b"X");
                assert_eq!(engine.text().unwrap(), "界abX\nKEEP", "{screen}: {edit:?}");
                engine.resize(6, 3, 8, 16).unwrap();
                assert_eq!(engine.text().unwrap(), "界abX\nKEEP", "{screen}");
                assert_eq!(engine.cells[5].text(), "", "Clipped tail must stay cleared");
                assert_eq!(engine.cells[5].flags & 64, 0);
            }
        }
    }

    #[test]
    fn column_mode_clears_the_screen_without_changing_the_owned_grid() {
        let mut engine = Engine::new().unwrap();
        engine.resize(12, 4, 8, 16).unwrap();
        for mode in ["\x1b[?40h\x1b[?3h", "\x1b[?3l"] {
            engine.write(format!("\x1b[2;3rold{mode}new").as_bytes());
            assert_eq!(engine.take_resize_request(), None);
            assert_eq!(engine.text().unwrap(), "new");
            assert_eq!((engine.frame.cols, engine.frame.rows), (12, 4));
            engine.write(b"\x1b[4H\n");
            assert_eq!(
                engine.text().unwrap(),
                "",
                "{mode:?} must reset the margins"
            );
        }
    }

    #[test]
    fn same_grid_resize_updates_size_reports_and_releases_synchronized_output() {
        // Ghostty #14482: unchanged rows/columns still have resize effects.
        let mut engine = Engine::new().unwrap();
        engine.resize(12, 3, 8, 16).unwrap();
        engine.write(b"before\x1b[?2048h");
        engine.take_events();
        for (width, height) in [(9, 18), (9, 18), (10, 20)] {
            engine.write(b"\x1b[?2026h\r\x1b[2Kafter");
            assert!(engine.mode(2026));
            engine.resize(12, 3, width, height).unwrap();
            assert!(!engine.mode(2026));
            assert_eq!(engine.text().unwrap(), "after");
            assert_eq!((engine.frame.cols, engine.frame.rows), (12, 3));
            assert_eq!(
                engine.take_events().0,
                format!("\x1b[48;3;12;{};{}t", 3 * height, 12 * width).as_bytes()
            );
            engine.write(b"\r\x1b[2Kbefore");
            assert_eq!(engine.text().unwrap(), "before");
        }
    }

    #[test]
    fn synchronized_output_preserves_the_last_complete_frame() {
        let mut engine = Engine::new().unwrap();
        engine.write(b"previous");
        assert_eq!(engine.text().unwrap(), "previous");
        // Capture output before the hold, not merely the most recent snapshot.
        engine.write(b"\r\x1b[2Kcomplete\x1b[?2026h\r\x1b[2Kpartial");
        assert_eq!(engine.text().unwrap(), "complete");
        assert_eq!(engine.text().unwrap(), "complete");
        engine.write(b" frame\x1b[?2026l");
        assert_eq!(engine.text().unwrap(), "partial frame");
        // Back-to-back frames in one read must not freeze on the first frame.
        engine.write(b"\x1b[?2026h\r\x1b[2Knext\x1b[?2026l\x1b[?2026h\r\x1b[2Kunfinished");
        assert_eq!(engine.text().unwrap(), "next");
        engine.resize(100, 30, 8, 16).unwrap();
        assert_eq!(engine.text().unwrap(), "unfinished");
    }

    #[test]
    fn scrollbar_rows_round_trip_and_follow_output_and_screen_changes() {
        let mut engine = Engine::new().unwrap();
        engine.resize(12, 3, 8, 16).unwrap();
        engine.snapshot().unwrap();
        assert_eq!(
            engine.frame.scrollback,
            Scrollback {
                total: 3,
                offset: 0,
                len: 3
            }
        );
        engine.write(b"one\r\ntwo\r\nthree\r\nfour\r\nfive");
        engine.snapshot().unwrap();
        assert_eq!(
            engine.frame.scrollback,
            Scrollback {
                total: 5,
                offset: 2,
                len: 3
            }
        );
        engine.scroll_to(1);
        assert_eq!(engine.text().unwrap(), "two\nthree\nfour");
        assert_eq!(engine.frame.scrollback.offset, 1);
        engine.write(b"\r\nsix");
        engine.snapshot().unwrap();
        assert_eq!(
            engine.frame.scrollback,
            Scrollback {
                total: 6,
                offset: 1,
                len: 3
            }
        );
        engine.scroll_to(u64::MAX);
        assert_eq!(engine.text().unwrap(), "four\nfive\nsix");
        assert_eq!(engine.frame.scrollback.offset, 3);
        engine.write(b"\x1b[?1049halternate");
        engine.scroll_to(100);
        engine.snapshot().unwrap();
        assert_eq!(
            engine.frame.scrollback,
            Scrollback {
                total: 3,
                offset: 0,
                len: 3
            }
        );
        engine.write(b"\x1b[?1049l");
        engine.snapshot().unwrap();
        assert_eq!(
            engine.frame.scrollback,
            Scrollback {
                total: 6,
                offset: 3,
                len: 3
            }
        );
        engine.resize(12, 4, 8, 16).unwrap();
        engine.snapshot().unwrap();
        assert_eq!(
            engine.frame.scrollback,
            Scrollback {
                total: 6,
                offset: 2,
                len: 4
            }
        );
        engine.write(b"\x1b[3J");
        engine.snapshot().unwrap();
        assert_eq!(
            engine.frame.scrollback,
            Scrollback {
                total: 4,
                offset: 0,
                len: 4
            }
        );
    }

    #[test]
    fn synchronized_output_holds_scrollback_metadata_with_the_visible_frame() {
        let mut engine = Engine::new().unwrap();
        engine.resize(12, 3, 8, 16).unwrap();
        engine.write(b"one\r\ntwo\r\nthree\x1b[?2026h\r\nfour\r\nfive");
        engine.snapshot().unwrap();
        assert_eq!(
            engine.frame.scrollback,
            Scrollback {
                total: 3,
                offset: 0,
                len: 3
            }
        );
        engine.write(b"\x1b[?2026l");
        engine.snapshot().unwrap();
        assert_eq!(
            engine.frame.scrollback,
            Scrollback {
                total: 5,
                offset: 2,
                len: 3
            }
        );
    }

    #[test]
    fn abandoned_synchronized_output_expires_without_more_pty_output() {
        let mut engine = Engine::new().unwrap();
        let mut first = engine.new_view().unwrap();
        let mut second = engine.new_view().unwrap();
        engine.write(b"before\x1b[?2026h\r\x1b[2Kafter");
        for view in [&mut first, &mut second] {
            engine
                .with_view(view, |engine| assert_eq!(engine.text().unwrap(), "before"))
                .unwrap();
        }
        assert!(engine.tick_graphics().1.is_some());
        assert!(!engine.expire_render_hold());
        std::thread::sleep(std::time::Duration::from_millis(1050));
        assert!(engine.expire_render_hold());
        assert!(!engine.mode(2026));
        assert_eq!(engine.text().unwrap(), "after");
        for view in [&mut first, &mut second] {
            engine
                .with_view(view, |engine| assert_eq!(engine.text().unwrap(), "after"))
                .unwrap();
        }
    }

    #[test]
    fn terminal_state_and_device_replies() {
        let mut e = Engine::new().unwrap();
        e.write(b"hello\r\n\x1b[31mred\x1b[0m\x1b[6n");
        assert!(e.text().unwrap().starts_with("hello\nred"));
        assert_eq!(e.take_events().0, b"\x1b[2;4R");
        assert_ne!(e.cells[80].fg, e.cells[0].fg);
        e.write(b"\x1b[?1049halt screen\x1b[?1049l");
        assert!(e.text().unwrap().starts_with("hello\nred"));
    }
    #[test]
    fn terminal_size_queries_follow_grid_and_cell_metrics() {
        let mut engine = Engine::new().unwrap();
        let queries = b"\x1b[18t\x1b[14t\x1b[16t";
        engine.write(queries);
        assert_eq!(
            engine.take_events().0,
            b"\x1b[8;24;80t\x1b[4;0;0t\x1b[6;0;0t"
        );
        for ((cols, rows, cw, ch), expected) in [
            (
                (100, 40, 9, 18),
                "\x1b[8;40;100t\x1b[4;720;900t\x1b[6;18;9t",
            ),
            (
                (100, 40, 10, 20),
                "\x1b[8;40;100t\x1b[4;800;1000t\x1b[6;20;10t",
            ),
            ((57, 19, 0, 0), "\x1b[8;19;57t\x1b[4;0;0t\x1b[6;0;0t"),
        ] {
            engine.resize(cols, rows, cw, ch).unwrap();
            assert!(engine.take_events().0.is_empty());
            engine.write(queries);
            assert_eq!(engine.take_events().0, expected.as_bytes());
        }
    }
    #[test]
    fn visibility_queries_and_mode_follow_the_view_across_resets() {
        let mut engine = Engine::new().unwrap();
        engine.write(b"\x1b[?998n\x1b[?2033$p");
        assert_eq!(engine.take_events().0, b"\x1b[?999;2n\x1b[?2033;2$y");
        engine.set_visible(true);
        engine.write(b"\x1b[?2033h\x1b[?2033h\x1b[?2033$p");
        assert_eq!(
            engine.take_events().0,
            b"\x1b[?999;1n\x1b[?999;1n\x1b[?2033;1$y"
        );
        engine.set_visible(true);
        engine.set_visible(false);
        engine.write(b"\x1b[?2033l");
        engine.set_visible(true);
        assert_eq!(engine.take_events().0, b"\x1b[?999;2n");
        engine.set_visible(false);
        engine.write(b"\x1b[?2033h\x1bc\x1b[?998n\x1b[?2033$p");
        engine.set_visible(true);
        assert_eq!(
            engine.take_events().0,
            b"\x1b[?999;2n\x1b[?999;2n\x1b[?2033;2$y"
        );
    }
    #[test]
    fn in_band_size_reports_use_current_geometry_once_per_enable_or_resize() {
        let mut engine = Engine::new().unwrap();
        engine.resize(100, 40, 9, 18).unwrap();
        assert!(engine.take_events().0.is_empty());
        for _ in 0..2 {
            engine.write(b"\x1b[?2048h");
            assert_eq!(engine.take_events().0, b"\x1b[48;40;100;720;900t");
        }
        engine.resize(120, 50, 10, 20).unwrap();
        assert_eq!(engine.take_events().0, b"\x1b[48;50;120;1000;1200t");
        // Failed resizes must preserve geometry and cached history.
        engine.snapshot().unwrap();
        let generation = engine.history.generation;
        assert!(engine.resize(0, 50, 11, 22).is_err());
        assert!(engine.take_events().0.is_empty());
        engine.snapshot().unwrap();
        assert_eq!(engine.history.generation, generation);
        engine.write(b"\x1b[?2048h");
        assert_eq!(engine.take_events().0, b"\x1b[48;50;120;1000;1200t");
        engine.write(b"\x1b[?2048l");
        engine.resize(90, 30, 8, 16).unwrap();
        assert!(engine.take_events().0.is_empty());
        engine.write(b"\x1b[?2048h");
        assert_eq!(engine.take_events().0, b"\x1b[48;30;90;480;720t");
    }
    #[test]
    fn terminal_identity_queries_match_shell_environment() {
        let mut engine = Engine::new().unwrap();
        engine.write(b"\x1bP+q544e\x1b\\\x1b[>q");
        assert_eq!(
            engine.take_events().0,
            concat!(
                "\x1bP1+r544E=787465726D2D323536636F6C6F72\x1b\\",
                "\x1bP>|gmux ",
                env!("CARGO_PKG_VERSION"),
                "\x1b\\"
            )
            .as_bytes()
        );
    }
    #[test]
    fn notifications_title_and_chunked_utf8() {
        let mut e = Engine::new().unwrap();
        e.write(b"\x1b]2;project\x07\x1b]777;notify;Agent;Ready\x07");
        assert_eq!(e.metadata(false), "project");
        e.write(b"\x1b]777;notify;Title only;\x07\x1b]9;Body only\x07");
        assert_eq!(
            e.take_events().1,
            [
                Notification::new("Agent", "Ready"),
                Notification::new("Title only", ""),
                Notification::new("", "Body only"),
            ]
        );
        e.write(&[0xc3]);
        e.write(&[0xa9]);
        assert!(e.text().unwrap().contains('é'));
    }
    #[test]
    fn title_updates_include_repeated_and_empty_titles() {
        let mut e = Engine::new().unwrap();
        assert_eq!(e.take_title_update(), None);
        e.write(b"\x1b]2;OpenCode\x07");
        assert_eq!(e.take_title_update().as_deref(), Some("OpenCode"));
        e.write(b"ordinary output");
        assert_eq!(e.take_title_update(), None);
        e.write(b"\x1b]0;OpenCode\x1b\\");
        assert_eq!(e.take_title_update().as_deref(), Some("OpenCode"));
        e.write(b"\x1b]2;\x07");
        assert_eq!(e.take_title_update().as_deref(), Some(""));
    }
    #[test]
    fn directory_events_wait_for_complete_sequences_and_include_clears() {
        let mut e = Engine::new().unwrap();
        assert!(!e.take_directory_update());
        e.write(b"\x1b]7;file://localhost/tmp/project");
        assert!(!e.take_directory_update());
        e.write(b"\x07");
        assert!(e.take_directory_update());
        assert_eq!(e.metadata(true), "file://localhost/tmp/project");
        assert!(!e.take_directory_update());
        e.write(b"ordinary output");
        assert!(!e.take_directory_update());
        e.write(b"\x1b]7;\x1b\\");
        assert!(e.take_directory_update());
        assert_eq!(e.metadata(true), "");
    }
    #[test]
    fn long_text_commits_reach_the_terminal_intact() {
        let mut engine = Engine::new().unwrap();
        let text = "漢".repeat(342);
        assert_eq!(
            engine.key("", KeyLayout::default(), 0, KeyAction::Press, &text),
            text.as_bytes()
        );
    }

    #[test]
    fn keys_respect_terminal_modes() {
        let mut e = Engine::new().unwrap();
        assert_eq!(
            e.key("space", layout(' ' as u32), 0, KeyAction::Press, " "),
            b" "
        );
        assert_eq!(
            e.key("c", layout('c' as u32), 2, KeyAction::Press, "c"),
            vec![3]
        );
        assert_eq!(e.key("Up", layout(0), 0, KeyAction::Press, ""), b"\x1b[A");
        e.write(b"\x1b[?1h");
        assert_eq!(e.key("Up", layout(0), 0, KeyAction::Press, ""), b"\x1bOA");
        e.write(b"\x1b[?2004h");
        assert!(e.mode(2004));
    }

    #[test]
    fn native_keys_keep_layout_text_and_physical_alternates_separate() {
        use KeyAction::{Press, Release, Repeat};
        let mut engine = Engine::new().unwrap();
        engine.write(b"\x1b[=31u");
        for (physical, unshifted, text, mods, press, repeat) in [
            (2, '1', "!", 1, "\x1b[49:33;2;33u", "\x1b[49:33;2:2;33u"),
            (
                21,
                'z',
                "z",
                0,
                "\x1b[122::121;;122u",
                "\x1b[122::121;1:2;122u",
            ),
            (3, 'é', "2", 1, "\x1b[233:50;2;50u", "\x1b[233:50;2:2;50u"),
            (
                46,
                'с',
                "с",
                0,
                "\x1b[1089::99;;1089u",
                "\x1b[1089::99;1:2;1089u",
            ),
        ] {
            let layout = KeyLayout {
                physical,
                unshifted: unshifted as u32,
                consumed_mods: mods & 1,
            };
            assert_eq!(engine.key("", layout, mods, Press, text), press.as_bytes());
            assert_eq!(
                engine.key("", layout, mods, Repeat, text),
                repeat.as_bytes()
            );
        }
        let russian = KeyLayout {
            physical: 46,
            unshifted: 'с' as u32,
            consumed_mods: 0,
        };
        assert_eq!(
            engine.key("", russian, 0, Release, ""),
            b"\x1b[1089::99;1:3u"
        );
        engine.write(b"\x1b[=0u");
        assert_eq!(engine.key("", russian, 2, Press, "с"), b"\x03");
        assert_eq!(engine.key("", russian, 0, Press, "с"), "с".as_bytes());
        // A composed commit is text even in report-all mode, without stale key state.
        engine.write(b"\x1b[=31u");
        assert_eq!(
            engine.key("", KeyLayout::default(), 0, Press, "é界"),
            "é界".as_bytes()
        );
        assert!(
            engine
                .key("", KeyLayout::default(), 0, Release, "")
                .is_empty()
        );
    }

    #[test]
    fn num_lock_state_survives_keypad_events_and_modifier_combinations() {
        use KeyAction::{Press, Release, Repeat};
        let mut engine = Engine::new().unwrap();
        engine.write(b"\x1b[=27u");
        for (name, mods, action, text, expected) in [
            ("KP_1", 0, Press, "1", b"\x1b[57400;;49u".as_slice()),
            ("KP_1", 32, Press, "1", b"\x1b[57400;129;49u"),
            ("KP_1", 32, Repeat, "1", b"\x1b[57400;129:2;49u"),
            ("KP_1", 32, Release, "", b"\x1b[57400;129:3u"),
            ("KP_End", 0, Press, "", b"\x1b[57424u"),
            ("KP_End", 32, Release, "", b"\x1b[57424;129:3u"),
            ("KP_1", 63, Press, "1", b"\x1b[57400;208u"),
            ("KP_1", 63, Repeat, "1", b"\x1b[57400;208:2u"),
        ] {
            assert_eq!(
                engine.key(name, layout(0), mods, action, text),
                expected,
                "{name} {mods} {action:?}"
            );
        }
        engine.write(b"\x1b[=0u");
        assert_eq!(engine.key("KP_1", layout(49), 32, Press, "1"), b"1");
        assert_eq!(engine.key("KP_End", layout(0), 0, Press, ""), b"\x1b[F");
    }

    #[test]
    fn key_actions_follow_negotiated_event_reporting() {
        use KeyAction::{Press, Release, Repeat};
        let mut engine = Engine::new().unwrap();
        for (mode, press, repeat, release) in [
            (
                b"\x1b[=0u".as_slice(),
                b"a".as_slice(),
                b"a".as_slice(),
                b"".as_slice(),
            ),
            (b"\x1b[=9u", b"\x1b[97u", b"\x1b[97u", b""),
            (b"\x1b[=11u", b"\x1b[97u", b"\x1b[97;1:2u", b"\x1b[97;1:3u"),
            (
                b"\x1b[=31u",
                b"\x1b[97;;97u",
                b"\x1b[97;1:2;97u",
                b"\x1b[97;1:3u",
            ),
        ] {
            engine.write(mode);
            for (action, expected) in [
                (Press, press),
                (Repeat, repeat),
                (Repeat, repeat),
                (Release, release),
            ] {
                assert_eq!(
                    engine.key(
                        "a",
                        layout(97),
                        0,
                        action,
                        if action == Release { "" } else { "a" }
                    ),
                    expected
                );
            }
        }
        engine.write(b"\x1b[=2u");
        assert_eq!(engine.key("Up", layout(0), 0, Repeat, ""), b"\x1b[1;1:2A");
        engine.write(b"\x1b[=0u\x1b[?1h");
        assert_eq!(engine.key("Up", layout(0), 0, Repeat, ""), b"\x1bOA");
        assert_eq!(engine.key("c", layout(99), 2, Repeat, "c"), b"\x03");
        assert!(engine.key("Up", layout(0), 0, Release, "").is_empty());
    }

    #[test]
    fn media_keys_encode_standard_kitty_codes_and_actions() {
        use KeyAction::{Press, Release, Repeat};
        let mut engine = Engine::new().unwrap();
        // Codes from Kitty's functional-key definitions, not Ghostty's enum values.
        for (name, code) in [
            ("AudioPlay", 57430),
            ("AudioStop", 57432),
            ("AudioNext", 57435),
            ("AudioPrev", 57436),
            ("AudioLowerVolume", 57438),
            ("AudioRaiseVolume", 57439),
            ("AudioMute", 57440),
        ] {
            for flags in [0, 1, 2, 3, 8, 11, 31] {
                engine.write(format!("\x1b[={flags}u").as_bytes());
                for (mods, parameter) in
                    [(0, 1), (1, 2), (2, 5), (4, 3), (8, 9), (16, 65), (15, 16)]
                {
                    for (action, event) in [(Press, 1), (Repeat, 2), (Release, 3)] {
                        let expected = if flags == 0 || (action == Release && flags & 2 == 0) {
                            String::new()
                        } else if flags & 2 != 0 && action != Press {
                            format!("\x1b[{code};{parameter}:{event}u")
                        } else if mods != 0 {
                            format!("\x1b[{code};{parameter}u")
                        } else {
                            format!("\x1b[{code}u")
                        };
                        assert_eq!(
                            engine.key(name, layout(0), mods, action, ""),
                            expected.as_bytes(),
                            "{name}, flags={flags}, mods={mods}, action={action:?}"
                        );
                    }
                }
            }
        }
        // Popping the application's negotiation restores legacy behavior.
        engine.write(b"\x1b[=0u\x1b[>3u");
        assert_eq!(
            engine.key("AudioPlay", layout(0), 0, Press, ""),
            b"\x1b[57430u"
        );
        engine.write(b"\x1b[<u\x1b[>4;2m\x1b[?1h\x1b=");
        assert!(engine.key("AudioPlay", layout(0), 0, Press, "").is_empty());
        assert_eq!(engine.key("c", layout(99), 2, Press, "c"), b"\x1b[27;5;99~");
        engine.write(b"\x1b[>4m");
        assert_eq!(engine.key("c", layout(99), 2, Press, "c"), b"\x03");
    }

    #[test]
    fn unsupported_browser_keys_never_insert_terminal_bytes() {
        use KeyAction::{Press, Release, Repeat};
        let mut engine = Engine::new().unwrap();
        for mode in [
            b"\x1b[=0u".as_slice(),
            b"\x1b[>4;2m",
            b"\x1b[=1u",
            b"\x1b[=31u",
        ] {
            engine.write(mode);
            for name in [
                "Back",
                "Forward",
                "Refresh",
                "Reload",
                "Stop",
                "Search",
                "Favorites",
                "HomePage",
                "AudioPause",
            ] {
                for mods in [0, 1, 2, 4, 8, 15] {
                    for action in [Press, Repeat, Release] {
                        // Reuse the event after text input to catch stale UTF-8/codepoints.
                        assert!(!engine.key("a", layout(97), 0, Press, "a").is_empty());
                        assert!(
                            engine.key(name, layout(0), mods, action, "").is_empty(),
                            "{name}, mods={mods}, action={action:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn keypad_keys_respect_application_mode() {
        let mut e = Engine::new().unwrap();
        assert_eq!(
            e.key("KP_1", layout('1' as u32), 0, KeyAction::Press, "1"),
            b"1"
        );
        e.write(b"\x1b[?1035l\x1b=");
        assert_eq!(
            e.key("KP_1", layout('1' as u32), 0, KeyAction::Press, "1"),
            b"\x1bOq"
        );
        assert_eq!(
            e.key("KP_Add", layout('+' as u32), 0, KeyAction::Press, "+"),
            b"\x1bOk"
        );
        assert_eq!(
            e.key("KP_Enter", layout('\r' as u32), 0, KeyAction::Press, ""),
            b"\x1bOM"
        );
        e.write(b"\x1b>");
        assert_eq!(
            e.key("KP_1", layout('1' as u32), 0, KeyAction::Press, "1"),
            b"1"
        );
        e.write(b"\x1b[>31u");
        assert_eq!(
            e.key("KP_1", layout('1' as u32), 0, KeyAction::Press, "1"),
            b"\x1b[57400;;49u"
        );
    }

    #[test]
    fn extended_keyboard_reports_modifier_and_lock_keys() {
        let mut engine = Engine::new().unwrap();
        assert!(
            engine
                .key("Shift_L", layout(0), 0, KeyAction::Press, "")
                .is_empty()
        );
        assert!(
            engine
                .key("Control_R", layout(0), 0, KeyAction::Release, "")
                .is_empty()
        );
        assert_eq!(
            engine.key("Menu", layout(0), 2, KeyAction::Press, ""),
            b"\x1b[29;5~"
        );
        assert_eq!(
            engine.key("Menu", layout(0), 1, KeyAction::Press, ""),
            b"\x1b[29;2~"
        );
        engine.write(b"\x1b[>31u");
        assert_eq!(
            engine.key("Shift_L", layout(0), 1, KeyAction::Press, ""),
            b"\x1b[57441;2u"
        );
        assert_eq!(
            engine.key("Shift_L", layout(0), 0, KeyAction::Release, ""),
            b"\x1b[57441;1:3u"
        );
        assert_eq!(
            engine.key("Control_R", layout(0), 2, KeyAction::Press, ""),
            b"\x1b[57448;5u"
        );
        assert_eq!(
            engine.key("Alt_L", layout(0), 4, KeyAction::Press, ""),
            b"\x1b[57443;3u"
        );
        assert_eq!(
            engine.key("Super_R", layout(0), 8, KeyAction::Press, ""),
            b"\x1b[57450;9u"
        );
        for (name, code) in [
            ("Caps_Lock", 57358),
            ("Scroll_Lock", 57359),
            ("Num_Lock", 57360),
            ("Print", 57361),
            ("Pause", 57362),
        ] {
            assert_eq!(
                engine.key(name, layout(0), 0, KeyAction::Press, ""),
                format!("\x1b[{code}u").as_bytes()
            );
        }
    }

    #[test]
    fn mouse_reporting_uses_the_terminal_protocol() {
        let mut e = Engine::new().unwrap();
        e.write(b"\x1b[?1000h\x1b[?1006h");
        assert!(e.mode(0));
        assert_eq!(
            e.mouse((15.0, 26.0), ((10, 20), [0; 2]), 0, 1, 0, true),
            b"\x1b[<0;2;2M"
        );
        assert_eq!(
            e.mouse((15.0, 26.0), ((10, 20), [0; 2]), 1, 1, 0, true),
            b"\x1b[<0;2;2m"
        );
        let fractional = ((13, 16), [25 * 32768, 16 * 65536]);
        e.write(b"\x1b[?1016h");
        assert_eq!(
            e.mouse((130.0, 32.0), fractional, 0, 1, 0, true),
            b"\x1b[<0;125;32M"
        );
        e.write(b"\x1b[?1006h");
        assert_eq!(
            e.mouse((130.0, 32.0), fractional, 0, 1, 0, true),
            b"\x1b[<0;11;3M"
        );
    }

    #[test]
    fn wide_and_combining_characters_survive_render_state() {
        let mut e = Engine::new().unwrap();
        e.write("你好 e\u{301}".as_bytes());
        assert_eq!(e.text().unwrap(), "你好 e\u{301}");
        assert_ne!(e.cells[1].flags & 64, 0);
        assert_ne!(e.cells[3].flags & 64, 0);
    }

    #[test]
    fn adwaita_colors_update_existing_text_and_color_scheme_reports() {
        let mut e = Engine::new().unwrap();
        let dark = Theme::adwaita(true);
        e.write(b"plain\x1b[34mblue\x1b[0m\x1b[?996n");
        e.snapshot().unwrap();
        assert_eq!(e.frame.background, dark.background);
        assert_eq!(e.frame.foreground, dark.foreground);
        assert_eq!(e.frame.cursor, dark.cursor);
        assert_eq!(e.cells[0].fg, dark.foreground);
        assert_eq!(e.cells[5].fg, dark.palette[4]);
        assert_eq!(e.take_events().0, b"\x1b[?997;1n");
        e.write(b"\x1b[?2031h");
        e.take_events();
        let light = Theme::adwaita(false);
        e.set_theme(&light).unwrap();
        assert_eq!(e.take_events().0, b"\x1b[?997;2n");
        e.snapshot().unwrap();
        assert_eq!(e.frame.background, light.background);
        assert_eq!(e.frame.foreground, light.foreground);
        assert_eq!(e.frame.cursor, light.cursor);
        assert_eq!(e.cells[0].fg, light.foreground);
        assert_eq!(e.cells[5].fg, light.palette[4]);
        assert!(e.text().unwrap().contains("plainblue"));
    }

    #[test]
    fn view_appearance_preserves_program_overrides_and_shared_query_defaults() {
        let mut e = Engine::new().unwrap();
        e.resize(20, 3, 0, 0).unwrap();
        let dark = Theme::adwaita(true);
        let light = Theme::adwaita(false);
        let mut first = e.new_view().unwrap();
        let mut second = e.new_view().unwrap();
        first.set_theme(&dark);
        first.set_cursor_style(CursorStyle::Bar).unwrap();
        second.set_theme(&light);
        second.set_cursor_style(CursorStyle::Underline).unwrap();
        e.write(b"A\x1b[34mB\x1b[0m\x1b[38;2;1;2;3mC\x1b[0m\x1b[?2031h");
        e.take_events();
        for _ in 0..3 {
            for (view, theme, style) in [
                (&mut first, dark, CursorStyle::Bar),
                (&mut second, light, CursorStyle::Underline),
            ] {
                e.with_view(view, |e| {
                    e.snapshot().unwrap();
                    assert_eq!(e.frame().background, theme.background);
                    assert_eq!(e.cells()[0].fg, theme.foreground);
                    assert_eq!(e.cells()[1].fg, theme.palette[4]);
                    assert_eq!(e.cells()[2].fg, [1, 2, 3]);
                    assert_eq!(e.frame().cursor_style, style as u8);
                })
                .unwrap();
            }
        }
        assert!(
            e.take_events().0.is_empty(),
            "Rendering must not change program color-scheme reports"
        );
        e.write(b"\x1b[?996n");
        assert_eq!(e.take_events().0, b"\x1b[?997;1n");

        // An override equal to one theme's default must remain an override in the other.
        e.write(b"\x1b]10;#ffffff\x07\x1b]11;#112233\x07\x1b]4;4;#1e78e4\x07\x1b[2 q");
        for view in [&mut first, &mut second] {
            e.with_view(view, |e| {
                e.snapshot().unwrap();
                assert_eq!(e.frame().background, [0x11, 0x22, 0x33]);
                assert_eq!(e.cells()[0].fg, [255; 3]);
                assert_eq!(e.cells()[1].fg, dark.palette[4]);
                assert_eq!(e.frame().cursor_style, CursorStyle::Block as u8);
            })
            .unwrap();
        }
        e.write(b"\x1b]110\x07\x1b]111\x07\x1b]104;4\x07\x1b[0 q");
        for (view, theme, style) in [
            (&mut first, dark, CursorStyle::Bar),
            (&mut second, light, CursorStyle::Underline),
        ] {
            e.with_view(view, |e| {
                e.snapshot().unwrap();
                assert_eq!(e.frame().background, theme.background);
                assert_eq!(e.cells()[0].fg, theme.foreground);
                assert_eq!(e.cells()[1].fg, theme.palette[4]);
                assert_eq!(e.frame().cursor_style, style as u8);
            })
            .unwrap();
        }
        e.use_view_appearance(&second).unwrap();
        assert_eq!(e.take_events().0, b"\x1b[?997;2n");
        e.snapshot().unwrap();
        assert_eq!(e.frame.background, light.background);
        e.with_view(&mut first, |e| {
            e.snapshot().unwrap();
            assert_eq!(e.frame().background, dark.background);
        })
        .unwrap();
        e.write(b"\x1b[?996n");
        assert_eq!(e.take_events().0, b"\x1b[?997;2n");
    }

    #[test]
    fn synchronized_output_retains_each_views_appearance() {
        let mut e = Engine::new().unwrap();
        e.resize(20, 3, 0, 0).unwrap();
        let mut first = e.new_view().unwrap();
        let mut second = e.new_view().unwrap();
        let dark = Theme::adwaita(true);
        let light = Theme::adwaita(false);
        second.set_theme(&light);
        for (sequence, foreground) in [
            (b"".as_slice(), None),
            (b"\x1b]10;#abcdef\x07".as_slice(), Some([0xab, 0xcd, 0xef])),
            (b"\x1b]110\x07".as_slice(), None),
        ] {
            e.write(sequence);
            for _ in 0..2 {
                e.write(b"\rOLD\x1b[?2026h\rNEW");
                for (view, theme) in [(&mut first, &dark), (&mut second, &light)] {
                    e.with_view(view, |e| {
                        e.snapshot().unwrap();
                        assert_eq!(e.frame().background, theme.background);
                        assert_eq!(e.cells()[0].fg, foreground.unwrap_or(theme.foreground));
                        assert_eq!(e.cells()[0].text(), "O");
                    })
                    .unwrap();
                }
                e.write(b"\x1b[?2026l");
                for (view, theme) in [(&mut first, &dark), (&mut second, &light)] {
                    e.with_view(view, |e| {
                        e.snapshot().unwrap();
                        assert_eq!(e.frame().background, theme.background);
                        assert_eq!(e.cells()[0].fg, foreground.unwrap_or(theme.foreground));
                        assert_eq!(e.cells()[0].text(), "N");
                    })
                    .unwrap();
                }
            }
        }
    }

    #[test]
    fn text_blink_sgr_resets_history_holds_and_screens() {
        let mut e = Engine::new().unwrap();
        e.resize(12, 3, 0, 0).unwrap();
        e.write("\x1b[5mA\x1b[25mB\x1b[6m界e\u{301}\x1b[0mC".as_bytes());
        e.snapshot().unwrap();
        assert_eq!(
            e.cells[..6].iter().map(Cell::blink).collect::<Vec<_>>(),
            [true, false, true, true, true, false]
        );
        let expected = e.cells[..12].to_vec();
        e.write(b"\x1b[?2026h\r\x1b[25mZ");
        e.snapshot().unwrap();
        assert!(e.cells[..12] == expected);
        e.write(b"\x1b[?2026l");
        e.snapshot().unwrap();
        assert!(!e.cells[0].blink());
        e.write(b"\r\x1b[5mA\x1b[25m\r\nline2\r\nline3\r\nline4");
        e.snapshot().unwrap();
        let (cached, _) = e.cache_rows(0..1).unwrap();
        assert!(
            cached == expected,
            "Styled history must retain wide/combining blink"
        );
        e.scroll_to(0);
        e.snapshot().unwrap();
        assert!(e.cells[..12] == expected);
        e.write(b"\x1b[?1049h\x1b[H\x1b[6mX\x1b[25mY");
        e.snapshot().unwrap();
        assert!(e.cells[0].blink() && !e.cells[1].blink());
        e.write(b"\x1b[?1049l");
        e.scroll_to(0);
        e.snapshot().unwrap();
        assert!(e.cells[..12] == expected);
        e.resize(16, 3, 0, 0).unwrap();
        e.scroll_to(0);
        e.snapshot().unwrap();
        assert!(e.cells[..12] == expected);
    }

    #[test]
    fn decoration_styles_colors_resets_and_held_frames() {
        use gmux_protocol::cells::{decoration, underline};
        let mut e = Engine::new().unwrap();
        let dark = Theme::adwaita(true);
        e.set_theme(&dark).unwrap();
        e.write(
            b"\x1b[4mA\x1b[4:2;58;5;4mB\x1b[4:3;58;2;1;2;3;53mC\x1b[4:4mD\x1b[4:5mE\x1b[24;55;59mF",
        );
        e.snapshot().unwrap();
        assert_eq!(
            e.cells[..6].iter().map(Cell::underline).collect::<Vec<_>>(),
            [
                underline::SINGLE,
                underline::DOUBLE,
                underline::CURLY,
                underline::DOTTED,
                underline::DASHED,
                underline::NONE
            ]
        );
        assert!(!e.cells[0].has_underline_color());
        assert_eq!(e.cells[1].underline_color, dark.palette[4]);
        assert_eq!(
            e.cells[2].decoration,
            underline::CURLY | decoration::OVERLINE | decoration::UNDERLINE_COLOR
        );
        assert_eq!(e.cells[2].underline_color, [1, 2, 3]);
        assert_eq!(e.cells[5].decoration, 0);
        e.write(b"\x1b]4;4;#123456\x07");
        e.snapshot().unwrap();
        assert_eq!(e.cells[1].underline_color, [0x12, 0x34, 0x56]);
        e.write(b"\x1b]104;4\x07");
        let light = Theme::adwaita(false);
        e.set_theme(&light).unwrap();
        e.snapshot().unwrap();
        assert_eq!(e.cells[1].underline_color, light.palette[4]);
        assert_eq!(e.cells[2].underline_color, [1, 2, 3]);
        e.write(b"\r\x1b[?2026h\x1b[4:5;58;2;0;0;0mZ");
        e.snapshot().unwrap();
        assert_eq!(e.cells[0].text(), "A");
        assert_eq!(e.cells[0].decoration, underline::SINGLE);
        e.write(b"\x1b[?2026l");
        e.snapshot().unwrap();
        assert_eq!(
            e.cells[0].decoration,
            underline::DASHED | decoration::UNDERLINE_COLOR
        );
        assert_eq!(e.cells[0].underline_color, [0; 3]);
    }

    #[test]
    fn blink_modes_defaults_views_and_sync_output_preserve_effective_state() {
        let mut e = Engine::new().unwrap();
        let mut first = e.new_view().unwrap();
        let mut second = e.new_view().unwrap();
        first.set_cursor_blink(false).unwrap();
        second.set_cursor_blink(true).unwrap();
        for (sequence, expected) in [
            ("", None),
            ("\x1b[2 q", Some(0)),
            ("\x1b[1 q", Some(1)),
            ("\x1b[?12l", Some(0)),
            ("\x1b[?12h", Some(1)),
            ("\x1b[0 q", None),
            ("\x1b[6 q\x1bc", None),
        ] {
            e.write(sequence.as_bytes());
            for (view, default) in [(&mut first, 0), (&mut second, 1)] {
                e.with_view(view, |e| {
                    e.snapshot().unwrap();
                    assert_eq!(
                        e.frame().cursor_blink,
                        expected.unwrap_or(default),
                        "{sequence:?}"
                    );
                })
                .unwrap();
            }
        }
        e.write(b"\x1b[1 q\x1b[?2026h\x1b[2 q");
        e.snapshot().unwrap();
        assert_eq!(e.frame.cursor_blink, 1);
        e.write(b"\x1b[?2026l");
        e.snapshot().unwrap();
        assert_eq!(e.frame.cursor_blink, 0);
    }

    #[test]
    fn mouse_shape_defaults_unknown_names_reset_and_sync_output() {
        use gmux_protocol::cells::mouse_shape;
        let mut e = Engine::new().unwrap();
        for (sequence, shape) in [
            ("", mouse_shape::TEXT),
            ("\x1b]22;pointer\x07", mouse_shape::POINTER),
            ("\x1b]22;unknown-name\x07", mouse_shape::POINTER),
            ("\x1b]22;default\x1b\\", mouse_shape::DEFAULT),
            ("\x1b]22;\x07", mouse_shape::TEXT),
            ("\x1b]22;zoom-in\x07", mouse_shape::ZOOM_IN),
            ("\x1b[?2026h\x1b]22;crosshair\x07", mouse_shape::CROSSHAIR),
            ("\x1b[?2026l", mouse_shape::CROSSHAIR),
        ] {
            e.write(sequence.as_bytes());
            e.snapshot().unwrap();
            assert_eq!(e.frame.mouse_shape, shape, "{sequence:?}");
        }
        e.write(b"\rOLD\x1b[?2026h\rNEW\x1b]22;pointer\x07");
        e.snapshot().unwrap();
        assert_eq!(e.frame.mouse_shape, mouse_shape::POINTER);
        assert_eq!(e.cells[0].text(), "O");
        e.write(b"\x1b[?2026l");
        e.snapshot().unwrap();
        assert_eq!(e.cells[0].text(), "N");
    }

    #[test]
    fn cursor_defaults_update_live_and_survive_application_overrides_and_resets() {
        let mut e = Engine::new().unwrap();
        e.snapshot().unwrap();
        assert_eq!(e.frame.cursor_style, CursorStyle::Block as u8);
        for style in CursorStyle::ALL {
            e.set_cursor_style(style).unwrap();
            e.snapshot().unwrap();
            assert_eq!(e.frame.cursor_style, style as u8);
        }
        e.write(b"\x1b[2 q");
        e.set_cursor_style(CursorStyle::Underline).unwrap();
        e.snapshot().unwrap();
        assert_eq!(e.frame.cursor_style, CursorStyle::Block as u8);
        e.write(b"\x1b[0 q");
        e.snapshot().unwrap();
        assert_eq!(e.frame.cursor_style, CursorStyle::Underline as u8);
        e.write(b"\x1b[6 q\x1bc");
        e.snapshot().unwrap();
        assert_eq!(e.frame.cursor_style, CursorStyle::Underline as u8);
        e.write(b"\x1b[?1049h\x1b[0 q");
        e.snapshot().unwrap();
        assert_eq!(e.frame.cursor_style, CursorStyle::Underline as u8);
        e.write(b"\x1b[?1049l\x1b[0 q");
        e.snapshot().unwrap();
        assert_eq!(e.frame.cursor_style, CursorStyle::Underline as u8);
    }

    #[test]
    fn program_color_overrides_survive_theme_changes_and_reset_to_new_defaults() {
        let mut e = Engine::new().unwrap();
        e.write(b"\x1b]10;#abcdef\x07\x1b]11;#123456\x07\x1b]12;#fedcba\x07\x1b]4;4;#456789\x07\x1b[34mblue");
        let light = Theme::adwaita(false);
        e.set_theme(&light).unwrap();
        e.snapshot().unwrap();
        assert_eq!(e.frame.foreground, [0xab, 0xcd, 0xef]);
        assert_eq!(e.frame.background, [0x12, 0x34, 0x56]);
        assert_eq!(e.frame.cursor, [0xfe, 0xdc, 0xba]);
        assert_eq!(e.cells[0].fg, [0x45, 0x67, 0x89]);
        e.write(b"\x1b]110\x07\x1b]111\x07\x1b]112\x07\x1b]104;4\x07");
        e.snapshot().unwrap();
        assert_eq!(e.frame.foreground, light.foreground);
        assert_eq!(e.frame.background, light.background);
        assert_eq!(e.frame.cursor, light.cursor);
        assert_eq!(e.cells[0].fg, light.palette[4]);
    }

    #[test]
    fn default_color_and_reverse_video_changes_update_displayed_cells() {
        let mut engine = Engine::new().unwrap();
        let theme = Theme::adwaita(true);
        engine.write(b"text");
        engine.snapshot().unwrap();
        for (change, foreground, background) in [
            ("\x1b]10;#abcdef\x07", [0xab, 0xcd, 0xef], theme.background),
            ("\x1b]110\x07", theme.foreground, theme.background),
            ("\x1b]11;#123456\x07", theme.foreground, [0x12, 0x34, 0x56]),
            ("\x1b]111\x07", theme.foreground, theme.background),
            ("\x1b[?5h", theme.background, theme.foreground),
            ("\x1b[?5l", theme.foreground, theme.background),
        ] {
            engine.write(change.as_bytes());
            engine.snapshot().unwrap();
            assert_eq!(engine.frame.background, background, "{change:?}");
            for cell in [&engine.cells[0], engine.cells.last().unwrap()] {
                assert_eq!((cell.fg, cell.bg), (foreground, background), "{change:?}");
            }
        }
    }

    #[test]
    fn full_reset_restores_the_latest_configured_palette() {
        // Ghostty #14480: RIS must discard OSC 4 overrides, including the
        // extended palette, while retaining the application's defaults.
        let mut engine = Engine::new().unwrap();
        engine.write(b"\x1b[38;5;200mE");
        engine.snapshot().unwrap();
        let extended_default = engine.cells[0].fg;
        engine.write(b"\x1b]4;2;#ffff00;200;#112233\x07\r\x1b[32mG\x1b[38;5;200mE");
        engine.snapshot().unwrap();
        assert_eq!(engine.cells[0].fg, [0xff, 0xff, 0x00]);
        assert_eq!(engine.cells[1].fg, [0x11, 0x22, 0x33]);
        let mut theme = Theme::adwaita(false);
        theme.palette[2] = [0xa1, 0xb2, 0xc3];
        engine.set_theme(&theme).unwrap();
        engine.snapshot().unwrap();
        assert_eq!(engine.cells[0].fg, [0xff, 0xff, 0x00]);
        assert_eq!(engine.cells[1].fg, [0x11, 0x22, 0x33]);
        engine.write(b"\x1bc\x1b[32mG\x1b[38;5;200mE");
        assert_eq!(engine.text().unwrap(), "GE");
        assert_eq!(engine.cells[0].fg, theme.palette[2]);
        assert_eq!(engine.cells[1].fg, extended_default);
        assert_eq!(engine.frame.foreground, theme.foreground);
        assert_eq!(engine.frame.background, theme.background);
    }
}

#[cfg(test)]
mod search_tests;

#[cfg(test)]
mod progress_tests {
    use super::*;
    use gmux_protocol::progress::{Progress, ProgressState::*};
    #[test]
    fn pinned_reports_resolve_values_reset_and_do_not_modify_viewport() {
        let mut engine = Engine::new().unwrap();
        engine.write(b"visible text");
        engine.snapshot().unwrap();
        let cells = engine.cells.clone();
        let frame = engine.frame;
        for (sequence, state, percentage) in [
            ("\x1b]9;4;1;42\x07", Determinate, 42),
            ("\x1b]9;4;2\x1b\\", Error, 42),
            ("\x1b]9;4;4;81\x07", Paused, 81),
            ("\x1b]9;4;3;5\x07", Indeterminate, 81),
            ("\x1b]9;4;4\x07", Paused, 81),
            ("\x1b]9;4;0;99\x07", Inactive, 0),
            ("\x1b]9;4;1\x07", Determinate, 0),
            ("\x1b]9;4;1;999\x07", Determinate, 100),
            ("\x1b]9;4;1;invalid\x07", Determinate, 0),
        ] {
            // Fragmented input always goes through the pinned parser.
            for byte in sequence.bytes() {
                engine.write(&[byte]);
            }
            assert_eq!(
                (engine.progress().state(), engine.progress().percentage()),
                (state, percentage)
            );
            assert!(!engine.snapshot().unwrap());
            assert!(engine.cells == cells);
            assert!(engine.frame == frame);
        }
        engine.write(b"\x1b[!p"); // DECSTR is not RIS.
        assert!(engine.progress().active());
        engine.write(b"\x1bc");
        assert_eq!(engine.progress(), Progress::default());
        assert!(engine.progress_deadline().is_none());
    }
    #[test]
    fn progress_is_independent_of_a_held_viewport() {
        let mut engine = Engine::new().unwrap();
        engine.write(b"before");
        engine.snapshot().unwrap();
        let cells = engine.cells.clone();
        engine.write(b"\x1b[?2026h\x1b]9;4;1;57\x07after");
        assert_eq!(engine.progress().percentage(), 57);
        engine.snapshot().unwrap();
        assert!(engine.cells == cells);
        engine.write(b"\x1b[?2026l");
        engine.snapshot().unwrap();
        assert!(engine.text().unwrap().contains("beforeafter"));
        assert_eq!(engine.progress().percentage(), 57);
    }

    #[test]
    fn mixed_text_and_reports_and_fresh_history_restore() {
        let mut engine = Engine::new().unwrap();
        engine.write(b"\x1b]9;4;1;42\x07mixed text");
        engine.snapshot().unwrap();
        assert_eq!(engine.progress().percentage(), 42);
        assert!(engine.text().unwrap().contains("mixed text"));
        let checkpoint = engine.checkpoint(MAX_PANE_BYTES).unwrap();
        let mut fresh = Engine::restore(&checkpoint, Default::default()).unwrap();
        assert_eq!(fresh.progress(), Progress::default());
        assert!(fresh.progress_deadline().is_none());
        fresh.snapshot().unwrap();
        assert!(fresh.text().unwrap().contains("mixed text"));
    }
}

#[cfg(test)]
mod clipboard_tests;
#[cfg(test)]
mod hyperlink_tests;

#[cfg(test)]
mod shell_tests;

#[cfg(test)]
#[path = "engine/program_status_tests.rs"]
mod program_status_tests;

#[cfg(test)]
#[path = "engine/grapheme_tests.rs"]
mod grapheme_tests;
