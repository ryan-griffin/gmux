//! Frontend socket buffering, terminal input, and viewport updates.
use super::*;
use crate::engine::{GraphicsLayout, ImageSource};
use gmux_protocol::glyphs::{GlyphUpdate, Glyphs};
use gmux_protocol::graphics::{GraphicsUpdate, Image};
use gmux_protocol::transport::{KeyAction, PasteOptions, StreamCommand, StreamRequest};
use std::sync::{Arc, Weak};

type TerminalSize = (u16, u16, u32, u32, u16, u16);
const READ_CHUNK: usize = 16 * 1024;
const MAX_INPUT_PER_VISIT: usize = 512 * 1024;
const MAX_REQUESTS_PER_VISIT: usize = 8;
const MAX_COMMAND: usize = 1_048_577;
// JSON escaping can expand a 16 KiB paste chunk sixfold.
const IDLE_COMMAND: usize = 128 * 1024;
const PASSWORD_POLL_INTERVAL: Duration = Duration::from_millis(200);

#[derive(Default)]
struct SentScreen {
    frame: Frame,
    cells: Vec<Cell>,
    row_flags: Vec<u8>,
    source_revision: Option<u64>,
    generation: u64,
    history_generation: u64,
    grid_generation: u64,
    cache_origin: u64,
    cached: std::ops::Range<u64>,
    cache_active: bool,
    prefetch_at: Option<Instant>,
    hyperlinks: gmux_protocol::hyperlinks::Hyperlinks,
    glyphs: SentGlyphs,
    cache_bytes: usize,
    last_used: Option<Instant>,
}

#[derive(Default)]
struct SentGlyphs {
    revision: Option<u64>,
    codepoints: Vec<char>,
}

impl SentGlyphs {
    fn update(&mut self, revision: u64, glossary: &Glyphs) -> Option<GlyphUpdate> {
        if self.revision == Some(revision) {
            return None;
        }
        let update = if let Some(previous) = self.revision.filter(|&old| old < revision) {
            let defined = Glyphs::new(
                glossary
                    .entries()
                    .iter()
                    .filter(|glyph| glyph.revision > previous)
                    .cloned()
                    .collect(),
            );
            let removed: Vec<_> = self
                .codepoints
                .iter()
                .copied()
                .filter(|&cp| glossary.get(cp).is_none())
                .collect();
            (!defined.is_empty() || !removed.is_empty())
                .then_some(GlyphUpdate::Patch { defined, removed })
        } else {
            Some(GlyphUpdate::Replace(glossary.clone()))
        };
        self.revision = Some(revision);
        self.codepoints.clear();
        self.codepoints
            .extend(glossary.entries().iter().map(|glyph| glyph.codepoint));
        update
    }
}
#[derive(Default)]
struct SentGraphics {
    known: bool,
    snapshot: Option<Weak<GraphicsLayout>>,
    presented_layout: Option<Arc<GraphicsLayout>>,
    offered: Option<Arc<GraphicsLayout>>,
    keys: Vec<u64>,
    incomplete: bool,
}

impl SentGraphics {
    fn missing_pixels(
        &self,
        current: &GraphicsLayout,
        mut read_image: impl FnMut(ImageSource) -> Option<Arc<Image>>,
    ) -> anyhow::Result<Vec<Arc<Image>>> {
        current
            .images
            .iter()
            .filter(|image| self.keys.binary_search(&image.key).is_err())
            .map(|source| {
                read_image(*source).ok_or_else(|| anyhow::anyhow!("Missing terminal image pixels"))
            })
            .collect()
    }

    fn update(
        &mut self,
        current: Option<&Arc<GraphicsLayout>>,
        ready: Option<&[Arc<Image>]>,
        same_grid: bool,
    ) -> Option<GraphicsUpdate> {
        let same = match (&self.snapshot, current) {
            (None, None) => self.known,
            (Some(old), Some(current)) => std::ptr::eq(old.as_ptr(), Arc::as_ptr(current)),
            _ => false,
        };
        if !same_grid
            || (!same
                && self.offered.as_ref().is_some_and(|offered| {
                    current.is_none_or(|layout| !offered.same_placement_geometry(layout))
                }))
        {
            self.offered = None;
        }
        let offered = ready.and_then(|_| self.offered.take());
        if same && (!self.incomplete || (same_grid && ready.is_none())) {
            return None;
        }
        self.snapshot = current.map(Arc::downgrade);
        let Some(current) = current else {
            self.keys.clear();
            self.presented_layout = None;
            self.incomplete = false;
            return Some(GraphicsUpdate {
                replace: !std::mem::replace(&mut self.known, true),
                ..Default::default()
            });
        };
        let ready = ready.unwrap_or_default();
        // Finish one compatible frame, then offer the most recent generation.
        let layout = offered.as_ref().unwrap_or(current);
        let mut images = Vec::with_capacity(ready.len());
        let mut keys = Vec::with_capacity(layout.images.len());
        for source in &layout.images {
            let key = source.key;
            if self.keys.binary_search(&key).is_ok() {
                keys.push(key);
            } else if let Ok(index) = ready.binary_search_by_key(&key, |image| image.key) {
                images.push(ready[index].clone());
                keys.push(key);
            }
        }
        self.incomplete = keys.len() != current.images.len()
            || current
                .images
                .iter()
                .map(|image| image.key)
                .ne(keys.iter().copied());
        let complete_layout = keys.len() == layout.images.len();
        if !complete_layout
            && same_grid
            && ready.is_empty()
            && self
                .presented_layout
                .as_ref()
                .is_some_and(|presented| presented.same_placement_geometry(current))
        {
            return None;
        }
        let replace = self.keys.is_empty();
        if keys.is_empty() && replace && self.known {
            return None;
        }
        self.presented_layout = complete_layout.then(|| layout.clone());
        self.keys = keys;
        self.known = true;
        Some(GraphicsUpdate {
            replace,
            cell_pixels: layout.cell_pixels,
            cell_subpixels: layout.cell_subpixels,
            unicode_cell_pixels: layout.unicode_cell_pixels,
            frozen_cell_pixels: layout.frozen_cell_pixels,
            placements: if complete_layout {
                layout.placements.clone()
            } else if self.keys.is_empty() {
                Vec::new()
            } else {
                layout
                    .placements
                    .iter()
                    .copied()
                    .filter(|placement| self.keys.binary_search(&placement.image).is_ok())
                    .collect()
            },
            images,
        })
    }
}

struct SentSelection {
    range: Option<gmux_protocol::selection::Selection>,
    serial: u64,
}
/// One frontend's ownership of a pane. Metadata-only panes never allocate a
/// presentation, native view, or screen baseline.
#[derive(Default)]
struct PaneViewState {
    metadata: Option<Metadata>,
    presentation: Option<Box<PanePresentation>>,
    size: Option<TerminalSize>,
    cell_subpixels: Option<[u32; 2]>,
    error: Option<String>,
    git_sent: Option<Box<transport::GitMetadata>>,
    git_subscribed: bool,
    visible: bool,
    changed: bool,
    metadata_changed: bool,
    terminal_changed: bool,
    waiting_for_graphics: bool,
}

struct PanePresentation {
    view: crate::engine::EngineView,
    screen: Option<Box<SentScreen>>,
    graphics: SentGraphics,
    find: Option<gmux_protocol::search::FindStatus>,
    selection: Option<SentSelection>,
    scroll_serial: u64,
    sent_scroll_serial: Option<u64>,
    selection_serial: u64,
}

impl PanePresentation {
    fn new(view: crate::engine::EngineView) -> Self {
        Self {
            view,
            screen: None,
            graphics: SentGraphics::default(),
            find: None,
            selection: None,
            scroll_serial: 0,
            sent_scroll_serial: None,
            selection_serial: 0,
        }
    }
}

impl PaneViewState {
    fn set_visible(&mut self, visible: bool) {
        if self.visible == visible {
            return;
        }
        self.visible = visible;
        self.changed |= visible;
        self.waiting_for_graphics = false;
        if let Some(presentation) = &mut self.presentation {
            // Reattachment always needs a full viewport. Keep per-view state.
            presentation.screen = None;
            presentation.graphics = SentGraphics::default();
            presentation.view.set_active(visible);
        }
    }

    fn presentation(
        &mut self,
        session: &TerminalSession,
        resources: &std::rc::Rc<crate::engine::ViewResources>,
        graphics: bool,
    ) -> anyhow::Result<&mut PanePresentation> {
        if self.presentation.is_none() {
            let mut view = session.new_view_in(resources)?;
            view.set_active(self.visible);
            if !graphics {
                view.disable_graphics();
            }
            view.set_graphics_viewport(self.graphics_viewport());
            self.presentation = Some(Box::new(PanePresentation::new(view)));
        }
        self.presentation.as_ref().unwrap().view.check_resources()?;
        Ok(self.presentation.as_mut().unwrap())
    }

    fn graphics_viewport(&self) -> crate::engine::GraphicsViewport {
        self.size
            .map_or_else(Default::default, |(_, _, cw, ch, width, height)| {
                crate::engine::GraphicsViewport {
                    cell_pixels: [cw, ch],
                    canvas_pixels: [width, height],
                    cell_subpixels: self.cell_subpixels,
                }
            })
    }

    fn screen(&self) -> Option<&SentScreen> {
        self.presentation.as_ref()?.screen.as_deref()
    }

    fn find_pending(&self) -> bool {
        self.presentation
            .as_ref()
            .map(|p| &p.view)
            .is_some_and(crate::engine::EngineView::find_pending)
    }

    fn pending(&self) -> bool {
        self.changed
            || self.metadata_changed
            || self.terminal_changed
            || self.error.is_some()
            || self.find_pending()
    }

    fn invalidate_cache(&mut self) {
        if let Some(screen) = self.presentation.as_mut().and_then(|p| p.screen.as_mut()) {
            screen.release_cache();
        }
    }
}

pub(super) struct Frontend {
    pub(super) socket: super::connection::Socket,
    read_closed: bool,
    /// The current or last frame was planned after input ended.
    final_frame: bool,
    pub(super) drain_deadline: Option<Instant>,
    panes: HashMap<u64, PaneViewState>,
    pub(super) input: Vec<u8>,
    read_buffer: Vec<u8>,
    read_offset: usize,
    pub(super) output: resources::Output,
    pub(super) attached: bool,
    pub(super) remote: bool,
    git_revision: Option<u64>,
    pub(super) discarding: bool,
    pub(super) paste: Option<Paste>,
    clipboard_writes: bool,
    graphics: bool,
    image_cursor: u64,
    pub(super) clipboard_reads: bool,
    pub(super) clipboard_epochs: [u64; 2],
    pub(super) paste_serial: u64,
    binary: Option<StreamRequest>,
    pub(super) binary_deadline: Option<Instant>,
    pub(super) state_revision: Option<u64>,
    pub(super) focused: bool,
    last_focus: u64,
    window_visible: bool,
    frame_interval: Duration,
    next_frame: Instant,
    frame_panes: VecDeque<u64>,
    frame_started: Option<Instant>,
    frame_activity: bool,
    frame_git_revision: Option<u64>,
}
pub(super) struct Paste {
    pub(super) pane: u64,
    pub(super) size: usize,
    pub(super) text: String,
    pub(super) options: PasteOptions,
    user: Option<(u64, u64)>,
}
impl Frontend {
    pub(super) fn is_visible(&self, pane: u64) -> bool {
        self.panes.get(&pane).is_some_and(|pane| pane.visible)
    }

    fn visible_pane_mut(&mut self, id: u64) -> Option<&mut PaneViewState> {
        self.panes.get_mut(&id).filter(|pane| pane.visible)
    }

    pub(super) fn view(&self, pane: u64) -> Option<&crate::engine::EngineView> {
        self.panes
            .get(&pane)?
            .presentation
            .as_ref()
            .map(|p| &p.view)
    }

    pub(super) fn view_mut(&mut self, pane: u64) -> Option<&mut crate::engine::EngineView> {
        self.panes
            .get_mut(&pane)?
            .presentation
            .as_mut()
            .map(|p| &mut p.view)
    }

    pub(super) fn git_panes(&self) -> impl Iterator<Item = u64> + '_ {
        self.panes
            .iter()
            .filter_map(|(&id, pane)| pane.git_subscribed.then_some(id))
    }

    pub(super) fn has_git_subscriptions(&self) -> bool {
        self.panes.values().any(|pane| pane.git_subscribed)
    }

    fn pane_pending(&self, id: u64, pane: &PaneViewState) -> bool {
        pane.pending()
            || (pane.waiting_for_graphics && !self.read_closed && !self.output.images_pending())
            || self.output.ready_pane() == Some(id)
    }

    pub(super) fn output_deadline(&self) -> Option<Instant> {
        self.drain_deadline
            .into_iter()
            .chain(self.output.image_deadline())
            .min()
    }

    /// The next frame carries the latest error, after the effects of earlier
    /// commands. An error it replaces joins the ordered output instead, except
    /// before attachment, when a stream receives nothing.
    pub(super) fn pane_error(&mut self, pane: u64, error: String) -> anyhow::Result<()> {
        let replaced = self.panes.entry(pane).or_default().error.replace(error);
        if self.attached
            && let Some(error) = replaced
        {
            self.queue(Packet::PaneError(transport::PaneError { pane, error }))?;
        }
        Ok(())
    }

    pub(super) fn redraw_graphics(&mut self, id: u64, images: &[u32]) {
        if let Some(pane) = self.panes.get_mut(&id)
            && pane.visible
            && pane
                .presentation
                .as_ref()
                .is_some_and(|p| p.view.shows_images(images))
        {
            pane.changed = true;
        }
    }

    /// Dropping the owner releases native views and every pane-local cache and
    /// subscription. Connection-level transfers need separate cancellation.
    pub(super) fn close_pane(&mut self, pane: u64) {
        self.output.cancel_images(pane);
        // No later frame can carry the last error.
        if let Some(error) = self.panes.remove(&pane).and_then(|state| state.error)
            && self.attached
        {
            // Exhausting the output budget closes the stream at its next flush.
            let _ = self.queue(Packet::PaneError(transport::PaneError { pane, error }));
        }
        // Release bucket capacity too once the last pane closes. Avoid keeping
        // a frontend's largest layout allocation for an empty connection.
        if self.panes.is_empty() {
            self.panes = HashMap::new();
        }
        if self.paste.as_ref().is_some_and(|paste| paste.pane == pane) {
            self.paste = None;
        }
    }

    #[cfg(test)]
    pub(super) fn retained_output(&self) -> usize {
        self.output.capacity()
    }
    pub(super) fn retained_screens(&self) -> usize {
        self.panes
            .values()
            .filter_map(PaneViewState::screen)
            .map(|screen| screen.cache_bytes)
            .sum()
    }
    pub(super) fn retained_views(&self) -> usize {
        self.panes
            .values()
            .filter_map(|p| p.presentation.as_ref())
            .map(|p| {
                size_of::<PanePresentation>() - size_of::<crate::engine::EngineView>()
                    + p.view.memory_size()
                    + p.graphics.keys.capacity() * size_of::<u64>()
            })
            .sum()
    }
    fn queue_clipboard(&mut self, write: gmux_protocol::clipboard::Write) -> anyhow::Result<()> {
        self.queue(Packet::Clipboard(write))
    }
    pub(super) fn new(
        socket: impl Into<super::connection::Socket>,
        budget: &resources::OutputBudget,
    ) -> Self {
        Self {
            socket: socket.into(),
            read_closed: false,
            final_frame: false,
            drain_deadline: None,
            input: Vec::new(),
            read_buffer: Vec::new(),
            read_offset: 0,
            output: resources::Output::new(budget),
            attached: false,
            remote: false,
            panes: HashMap::new(),
            git_revision: None,
            discarding: false,
            paste: None,
            clipboard_writes: false,
            graphics: false,
            image_cursor: 0,
            clipboard_reads: false,
            clipboard_epochs: [0; 2],
            paste_serial: 0,
            binary: None,
            binary_deadline: None,
            state_revision: None,
            focused: false,
            last_focus: 0,
            window_visible: false,
            frame_interval: transport::DEFAULT_FRAME_INTERVAL,
            next_frame: Instant::now(),
            frame_panes: VecDeque::new(),
            frame_started: None,
            frame_activity: false,
            frame_git_revision: None,
        }
    }
    pub(super) fn queue(&mut self, packet: Packet) -> anyhow::Result<()> {
        self.output.queue(packet)
    }
    pub(super) fn queue_notifications(
        &mut self,
        pane: u64,
        messages: Vec<Notification>,
    ) -> anyhow::Result<()> {
        if !messages.is_empty() {
            self.queue(Packet::PaneNotifications(transport::PaneNotifications {
                pane,
                messages,
            }))?;
        }
        Ok(())
    }
    pub(super) fn queue_encoded(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        self.output.queue_encoded(bytes)
    }
    fn send(&mut self) -> anyhow::Result<()> {
        anyhow::ensure!(!self.socket.cancelled(), "Frontend cancelled");
        // TCP send work runs on the owner now. Bound the send work between
        // unrelated input turns, even with a large writable TCP window.
        let bytes = if matches!(self.socket, super::connection::Socket::Remote(_)) {
            64 * 1024
        } else {
            256 * 1024
        };
        match self.socket.flush() {
            Err(error) if error.kind() != std::io::ErrorKind::WouldBlock => Err(error.into()),
            _ => self.output.flush(&mut self.socket, bytes),
        }
    }
    pub(super) fn flush(&mut self) -> anyhow::Result<()> {
        self.send()?;
        // Flush accepted replies and the results of the last commands before
        // releasing a write-half-closed channel.
        anyhow::ensure!(
            !(self.read_closed
                && self.output.is_empty()
                && !self.socket.output_pending()
                && !self.final_frame_pending()),
            "Frontend drained"
        );
        Ok(())
    }
    /// One frame is enough. Later terminal output must not keep a stream open.
    fn final_frame_pending(&self) -> bool {
        self.attached
            && (!self.frame_panes.is_empty()
                || (!self.final_frame && self.panes.values().any(PaneViewState::pending)))
    }
    pub(super) fn poll_events(&self) -> i16 {
        (if self.read_closed { 0 } else { libc::POLLIN })
            | if self.output.writable() || self.socket.output_pending() {
                libc::POLLOUT
            } else {
                0
            }
            | if self.drain_deadline.is_none() {
                libc::POLLRDHUP
            } else {
                0
            }
    }
    pub(super) fn note_events(&mut self, events: i16) {
        if events & (libc::POLLRDHUP | libc::POLLHUP) != 0 {
            self.drain_deadline
                .get_or_insert_with(|| Instant::now() + gmux_protocol::network::TIMEOUT);
        }
    }
    pub(super) fn input_pending(&self) -> bool {
        self.input_buffered() || (!self.read_closed && self.socket.input_pending())
    }
    fn input_buffered(&self) -> bool {
        self.read_offset < self.read_buffer.len()
    }
    /// The socket refused output, whether still queued or already compressed.
    fn backlogged(&self) -> bool {
        self.output.backlogged() || self.socket.output_pending()
    }
    /// Frames describe current state, so one that waits behind unsent output is
    /// already stale. Keep changes marked and build the next frame once the
    /// socket accepts it. Accepted replies and image chunks still flow. Pixels
    /// can keep the socket full, so frames wait only for records to pass them.
    fn frame_blocked(&self) -> bool {
        self.frame_panes.is_empty()
            && (self.output.records_pending()
                || (self.socket.output_pending() && !self.output.pixels_pending()))
    }
    pub(super) fn requests(&mut self) -> anyhow::Result<Vec<StreamRequest>> {
        anyhow::ensure!(!self.socket.cancelled(), "Frontend cancelled");
        anyhow::ensure!(!self.output.closed(), "Frontend output budget exhausted");
        // Keep the decoded batch small even for empty or invalid JSON lines.
        // The unread suffix survives the request limit and schedules another turn.
        let mut requests = Vec::new();
        let mut budget = MAX_INPUT_PER_VISIT;
        let mut reads = 0;
        while budget > 0 && requests.len() < MAX_REQUESTS_PER_VISIT {
            if !self.input_buffered() {
                if self.read_closed {
                    break;
                }
                if reads == 32 {
                    break;
                }
                reads += 1;
                self.read_offset = 0;
                self.read_buffer.resize(READ_CHUNK.min(budget), 0);
                let result = self.socket.read(&mut self.read_buffer);
                if result.is_err() {
                    self.read_buffer.clear();
                }
                match result {
                    Ok(0) => {
                        self.read_closed = true;
                        self.output.finish_input();
                        self.read_buffer.clear();
                        self.note_events(libc::POLLRDHUP);
                        break;
                    }
                    Ok(n) => self.read_buffer.truncate(n),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e.into()),
                }
            }
            if let Some(mut request) = self.binary.take() {
                let StreamCommand::ClipboardReadData { size, bytes, .. } = &mut request.command
                else {
                    unreachable!()
                };
                let n = (*size - bytes.len())
                    .min(budget)
                    .min(self.read_buffer.len() - self.read_offset);
                bytes.extend_from_slice(&self.read_buffer[self.read_offset..self.read_offset + n]);
                self.read_offset += n;
                budget -= n;
                if bytes.len() == *size {
                    self.binary_deadline = None;
                    requests.push(request);
                } else {
                    self.binary = Some(request);
                }
                continue;
            }
            let end = self.read_buffer.len().min(self.read_offset + budget);
            for part in self.read_buffer[self.read_offset..end].split_inclusive(|c| *c == b'\n') {
                if requests.len() == MAX_REQUESTS_PER_VISIT {
                    break;
                }
                self.read_offset += part.len();
                budget -= part.len();
                let complete = part.ends_with(b"\n");
                if self.discarding {
                    self.discarding = !complete;
                    continue;
                }
                if self.input.len() + part.len() > MAX_COMMAND {
                    self.input = Vec::new();
                    self.discarding = !complete;
                    requests.push(StreamRequest::invalid("Frontend command is too large"));
                    continue;
                }
                self.input.extend_from_slice(part);
                if complete {
                    if self.input.len() > gmux_protocol::clipboard::MAX_HEADER_BYTES {
                        #[derive(serde::Deserialize)]
                        struct Method {
                            method: Option<String>,
                        }
                        let method = serde_json::from_slice::<Method>(&self.input)
                            .ok()
                            .and_then(|m| m.method);
                        anyhow::ensure!(
                            !matches!(
                                method.as_deref(),
                                Some(
                                    "clipboard-read-result" | "user-paste" | "clipboard-read-data"
                                )
                            ),
                            "Clipboard metadata is too large"
                        );
                    }
                    let request = StreamRequest::decode(&self.input);
                    if self.input.capacity() > IDLE_COMMAND {
                        self.input = Vec::new();
                    } else {
                        self.input.clear();
                    }
                    if let StreamCommand::ClipboardReadData { size, .. } = &request.command {
                        anyhow::ensure!(
                            (1..=gmux_protocol::clipboard::READ_CHUNK).contains(size),
                            "Invalid clipboard chunk length"
                        );
                        self.binary = Some(request);
                        self.binary_deadline =
                            Some(Instant::now() + gmux_protocol::clipboard::TRANSFER_TIMEOUT);
                        break;
                    }
                    requests.push(request);
                }
            }
        }
        Ok(requests)
    }
}

impl SentScreen {
    fn memory_size(&self) -> usize {
        self.cells.capacity() * size_of::<Cell>()
            + self.cells.iter().map(Cell::heap_bytes).sum::<usize>()
            + self.row_flags.capacity()
            + self.hyperlinks.memory_size()
            + self.glyphs.codepoints.capacity() * size_of::<char>()
    }
    fn release_cache(&mut self) {
        self.cells = Vec::new();
        self.row_flags = Vec::new();
        self.hyperlinks = Default::default();
        self.glyphs = Default::default();
        self.cache_bytes = 0;
        self.source_revision = None;
        self.prefetch_at = None;
        // Keep generation and cache_active until the next full snapshot sends
        // an invalidation. EngineView owns viewport, selection and appearance.
    }
}

fn trim_screen_caches(current: &mut Frontend, others: &mut HashMap<u64, Frontend>, limit: usize) {
    let mut total = current.retained_screens()
        + others
            .values()
            .map(Frontend::retained_screens)
            .sum::<usize>();
    while total > limit {
        let victim = std::iter::once((None, &*current))
            .chain(others.iter().map(|(&id, frontend)| (Some(id), frontend)))
            .flat_map(|(id, frontend)| {
                frontend
                    .panes
                    .iter()
                    .filter_map(|(pane, state)| state.screen().map(|screen| (pane, screen)))
                    .filter(|(_, screen)| screen.cache_bytes != 0)
                    .map(move |(&pane, screen)| {
                        (
                            (
                                !frontend.backlogged(),
                                frontend.focused,
                                screen.last_used,
                                id,
                                pane,
                            ),
                            id,
                            pane,
                        )
                    })
            })
            .min_by_key(|(rank, _, _)| *rank);
        let Some((_, id, pane)) = victim else { break };
        let frontend = match id {
            Some(id) => others.get_mut(&id).unwrap(),
            None => &mut *current,
        };
        let state = frontend.panes.get_mut(&pane).unwrap();
        total -= state.screen().unwrap().cache_bytes;
        state.invalidate_cache();
    }
}

#[derive(Default)]
struct PaneViewers<'a> {
    visible: bool,
    size_owner: Option<(u64, &'a Frontend)>,
}

fn pane_viewers<'a>(
    pane: u64,
    frontends: impl Iterator<Item = (u64, &'a Frontend)>,
) -> PaneViewers<'a> {
    let mut viewers = PaneViewers::default();
    for (id, frontend) in frontends {
        let Some(view) = frontend
            .panes
            .get(&pane)
            .filter(|v| frontend.attached && v.visible)
        else {
            continue;
        };
        viewers.visible |= frontend.window_visible;
        // Focus in an unrelated window must not change this pane’s size.
        if view.size.is_some()
            && viewers.size_owner.is_none_or(|(other_id, other)| {
                (frontend.last_focus, other_id) > (other.last_focus, id)
            })
        {
            viewers.size_owner = Some((id, frontend));
        }
    }
    viewers
}
#[cfg(test)]
fn requested_size<'a>(
    pane: u64,
    frontends: impl Iterator<Item = (u64, &'a Frontend)>,
) -> Option<TerminalSize> {
    pane_viewers(pane, frontends)
        .size_owner
        .map(|(_, frontend)| frontend.panes[&pane].size.unwrap())
}

impl Daemon {
    pub(super) fn admit_frontend(&mut self, socket: UnixStream) -> anyhow::Result<bool> {
        if self.frontends.len() >= resources::MAX_FRONTENDS {
            return Ok(false);
        }
        socket.set_nonblocking(true)?;
        self.next_frontend += 1;
        self.frontends.insert(
            self.next_frontend,
            Frontend::new(socket, &self.output_budget),
        );
        Ok(true)
    }
    pub(super) fn admit_remote(&mut self, stream: super::network::Stream) -> anyhow::Result<bool> {
        if self.frontends.len() >= resources::MAX_FRONTENDS || stream.connection.cancelled() {
            return Ok(false);
        }
        self.next_frontend += 1;
        let id = self.next_frontend;
        let mut frontend = Frontend::new(
            super::connection::Socket::Remote(Box::new(super::connection::Remote::new(
                stream.connection,
                stream.prefix,
            ))),
            &self.output_budget,
        );
        self.input(id, &mut frontend, stream.attach)?;
        self.frontends.insert(id, frontend);
        Ok(true)
    }
    pub(super) fn clipboard_recipient(&self, pane: u64) -> Option<u64> {
        self.frontends
            .iter()
            .filter(|(_, frontend)| {
                frontend.attached && frontend.clipboard_writes && frontend.is_visible(pane)
            })
            .min_by_key(|(id, frontend)| (!frontend.focused, **id))
            .map(|(&id, _)| id)
    }
    pub(super) fn deliver_clipboard(
        &mut self,
        recipient: u64,
        writes: Vec<gmux_protocol::clipboard::Write>,
    ) {
        let Some(frontend) = self.frontends.get_mut(&recipient) else {
            return;
        };
        for write in writes {
            if let Err(error) = frontend.queue_clipboard(write) {
                eprintln!("Detaching frontend: {error}");
                self.frontends.remove(&recipient);
                self.git_dirty = true;
                self.sync_views(None);
                break;
            }
        }
    }
    pub(super) fn sync_views(&mut self, current: Option<(u64, &Frontend)>) {
        let panes: Vec<_> = self.sessions.keys().copied().collect();
        for pane in panes {
            self.sync_view(pane, current);
        }
    }

    pub(super) fn request_window_resize(&mut self, pane: u64, cols: u16, rows: u16) {
        let viewers = pane_viewers(
            pane,
            self.frontends.iter().map(|(&id, frontend)| (id, frontend)),
        );
        if let Some((id, _)) = viewers.size_owner {
            let frontend = self.frontends.get_mut(&id).unwrap();
            if let Err(error) = frontend.queue(Packet::WindowResize(transport::WindowResize {
                pane,
                cols,
                rows,
            })) {
                eprintln!("Could not deliver window resize request: {error}");
            }
            return;
        }
        match self
            .sessions
            .get_mut(&pane)
            .unwrap()
            .resize_detached(cols, rows)
        {
            Ok(false) => {}
            Ok(true) => {
                self.changed.insert(pane);
            }
            Err(error) => {
                self.errors.insert(pane, error.to_string());
                self.changed.insert(pane);
            }
        }
    }

    fn sync_view(&mut self, pane: u64, current: Option<(u64, &Frontend)>) {
        // Input processing temporarily removes its frontend from the map.
        let viewers = pane_viewers(
            pane,
            self.frontends
                .iter()
                .map(|(&id, frontend)| (id, frontend))
                .chain(current),
        );
        let Some(session) = self.sessions.get_mut(&pane) else {
            return;
        };
        session.set_visible(viewers.visible);
        let Some((_, owner)) = viewers.size_owner else {
            return;
        };
        if let Some(view) = owner.view(pane)
            && let Err(error) = session.use_view_appearance(view)
        {
            self.errors.insert(pane, error.to_string());
            self.changed.insert(pane);
        }
        let (cols, rows, cw, ch, width, height) = owner.panes[&pane].size.unwrap();
        match session.resize(
            (cols, rows),
            (cw, ch),
            (width, height),
            owner.panes[&pane].cell_subpixels,
        ) {
            Ok(true) => {
                self.changed.insert(pane);
            }
            Ok(false) => {}
            Err(error) => {
                self.errors.insert(pane, error.to_string());
                self.changed.insert(pane);
            }
        }
    }

    pub(super) fn flush_frontends_budgeted(&mut self, budget: &mut gmux_platform::work::Budget) {
        let before = self.frontends.len();
        let now = Instant::now();
        self.frontends.retain(|_, frontend| {
            !frontend.output.closed()
                && !frontend.socket.cancelled()
                && !frontend.output_deadline().is_some_and(|at| now >= at)
        });
        let mut ids: Vec<_> = self.frontends.keys().copied().collect();
        ids.sort_unstable();
        let start = ids.partition_point(|id| *id <= self.flush_cursor);
        let count = ids.len();
        ids.rotate_left(if start == count { 0 } else { start });
        for id in ids {
            if !budget.take() {
                break;
            }
            self.flush_cursor = id;
            if self.frontends.get_mut(&id).unwrap().flush().is_err() {
                self.frontends.remove(&id);
            }
        }
        if self.frontends.len() != before {
            self.git_dirty = true;
            self.sync_views(None);
        }
    }

    pub(super) fn input(
        &mut self,
        frontend_id: u64,
        frontend: &mut Frontend,
        request: StreamRequest,
    ) -> anyhow::Result<()> {
        let StreamRequest { pane, command } = request;
        match command {
            StreamCommand::Attach {
                version,
                daemon,
                remote,
                graphics,
            } => {
                anyhow::ensure!(!self.quitting, "Daemon is shutting down");
                anyhow::ensure!(!frontend.attached, "Frontend already attached");
                anyhow::ensure!(
                    version == transport::VERSION,
                    "Incompatible frontend protocol"
                );
                anyhow::ensure!(daemon == self.id, "Frontend attached to a different daemon");
                frontend.attached = true;
                frontend.graphics = graphics;
                frontend.remote =
                    remote || matches!(frontend.socket, super::connection::Socket::Remote(_));
                // Clients expect the state before any other record. Send it now
                // so that it does not hold back the first frame.
                self.queue_state(frontend, &self.state_packet()?)?;
                return frontend.send();
            }
            StreamCommand::Invalid { message, .. } => {
                frontend.paste = None;
                anyhow::bail!("{message}");
            }
            _ => {}
        }
        anyhow::ensure!(frontend.attached, "Frontend must attach first");
        if let StreamCommand::Ping = command {
            frontend.output.keep_image_offer_alive(Instant::now());
            return frontend.queue_encoded(transport::HEARTBEAT_REPLY);
        }
        if let StreamCommand::ImagesReceived { through } = command {
            return frontend.output.acknowledge_images(through);
        }
        if let StreamCommand::ImagesReady { id } = command {
            return frontend.output.accept_images(id);
        }
        anyhow::ensure!(!self.quitting, "Daemon is shutting down");
        if let StreamCommand::FrameInterval { micros } = command {
            anyhow::ensure!(
                (1_000..=1_000_000).contains(&micros),
                "Invalid frame interval"
            );
            frontend.frame_interval = Duration::from_micros(micros as u64);
            frontend.next_frame = Instant::now();
            return Ok(());
        }
        if let StreamCommand::ClipboardWrites { enabled } = command {
            frontend.clipboard_writes = enabled;
            return Ok(());
        }
        if let StreamCommand::ClipboardReads { enabled } = command {
            frontend.clipboard_reads = enabled;
            if !enabled {
                self.cancel_frontend_reads(frontend_id);
            }
            return Ok(());
        }
        if let StreamCommand::ClipboardChanged { destination, epoch } = command {
            let previous = &mut frontend.clipboard_epochs[destination as usize];
            anyhow::ensure!(epoch >= *previous, "Stale clipboard generation");
            if epoch == *previous {
                return Ok(());
            }
            *previous = epoch;
            self.clipboard_changed(frontend_id, destination);
            return Ok(());
        }
        if let StreamCommand::Focused { active } = command {
            // Keep the last focused client as size owner while another app has focus.
            if active {
                self.focus_serial += 1;
                frontend.last_focus = self.focus_serial;
                frontend.focused = true;
                for other in self.frontends.values_mut() {
                    other.focused = false;
                }
                self.sync_views(Some((frontend_id, frontend)));
            }
            return Ok(());
        }
        if let StreamCommand::Subscribe {
            panes,
            window_visible,
        } = command
        {
            frontend.window_visible = window_visible;
            if let Some(pane) = frontend.output.image_pane()
                && !panes.contains(&pane)
            {
                frontend.output.cancel_images(pane);
            }
            for (&id, state) in &mut frontend.panes {
                state.set_visible(panes.contains(&id));
            }
            for id in panes {
                // Do not retain subscriptions to closed or unknown panes.
                if self.sessions.contains_key(&id) {
                    frontend.panes.entry(id).or_default().set_visible(true);
                }
            }
            self.sync_views(Some((frontend_id, frontend)));
            return Ok(());
        }
        if let StreamCommand::GitSubscribe { mut panes } = command {
            panes.retain(|id| self.sessions.contains_key(id));
            for (&id, state) in &mut frontend.panes {
                if !panes.contains(&id) {
                    state.git_subscribed = false;
                    state.git_sent = None;
                }
            }
            for id in panes {
                let state = frontend.panes.entry(id).or_default();
                // A continued frame can publish its old Git revision after
                // this request. Keep new subscriptions pending on the pane.
                state.metadata_changed |= !state.git_subscribed;
                state.git_subscribed = true;
            }
            frontend.git_revision = None;
            self.git_dirty = true;
            return Ok(());
        }
        let target = if frontend.remote && pane.is_none() {
            Err(anyhow::anyhow!(
                "Remote pane commands require an explicit pane"
            ))
        } else {
            self.resolve_pane(pane)
        };
        let id = match target {
            Ok(id) => id,
            Err(error) => {
                frontend.paste = None;
                return Err(error);
            }
        };
        if let StreamCommand::UserPasteText {
            serial,
            epoch,
            text,
        } = command
        {
            return self.desktop_paste_text(frontend_id, frontend, id, serial, epoch, text);
        }
        if self.clipboard_input(frontend_id, frontend, id, &command)? {
            return Ok(());
        }
        if let StreamCommand::Resize {
            cols,
            rows,
            cw,
            ch,
            width,
            height,
            cell_subpixels,
        } = command
        {
            anyhow::ensure!(
                gmux_protocol::viewport::valid(cols.into(), rows.into())
                    && cell_subpixels.is_none_or(|size| !size.contains(&0)),
                "Invalid terminal size"
            );
            let pane = frontend.panes.entry(id).or_default();
            let size = Some((cols, rows, cw, ch, width, height));
            pane.changed |=
                pane.visible && (pane.size != size || pane.cell_subpixels != cell_subpixels);
            pane.size = size;
            pane.cell_subpixels = cell_subpixels;
            let geometry = pane.graphics_viewport();
            if let Some(presentation) = &mut pane.presentation {
                presentation.view.set_graphics_viewport(geometry);
            }
            self.sync_view(id, Some((frontend_id, frontend)));
            return Ok(());
        }
        match command {
            StreamCommand::PasteBegin { size, options } => {
                frontend.paste = None;
                anyhow::ensure!(
                    size <= transport::MAX_PASTE,
                    "Paste is too large. The limit is 4 MiB."
                );
                frontend.paste = Some(Paste {
                    pane: id,
                    size,
                    text: String::with_capacity(size),
                    options,
                    user: None,
                });
                return Ok(());
            }
            StreamCommand::UserPasteBegin {
                serial,
                epoch,
                size,
            } => {
                anyhow::ensure!(
                    frontend.clipboard_reads
                        && frontend.is_visible(id)
                        && size <= transport::MAX_PASTE,
                    "Invalid desktop paste transfer"
                );
                frontend.paste = Some(Paste {
                    pane: id,
                    size,
                    text: String::with_capacity(size),
                    options: Default::default(),
                    user: Some((serial, epoch)),
                });
                return Ok(());
            }
            StreamCommand::PasteData { text } => {
                let mut paste = frontend
                    .paste
                    .take()
                    .ok_or_else(|| anyhow::anyhow!("No paste is in progress"))?;
                anyhow::ensure!(
                    paste.pane == id
                        && text.len() <= transport::PASTE_CHUNK
                        && paste.text.len() + text.len() <= paste.size,
                    "Invalid paste chunk"
                );
                paste.text.push_str(&text);
                frontend.paste = Some(paste);
                return Ok(());
            }
            StreamCommand::PasteEnd => {
                let paste = frontend
                    .paste
                    .take()
                    .ok_or_else(|| anyhow::anyhow!("No paste is in progress"))?;
                anyhow::ensure!(
                    paste.pane == id && paste.text.len() == paste.size,
                    "Incomplete paste"
                );
                return self.input(
                    frontend_id,
                    frontend,
                    StreamRequest::pane(
                        id,
                        if let Some((serial, epoch)) = paste.user {
                            StreamCommand::UserPasteText {
                                serial,
                                epoch,
                                text: paste.text,
                            }
                        } else {
                            StreamCommand::Paste {
                                text: paste.text,
                                options: paste.options,
                            }
                        },
                    ),
                );
            }
            StreamCommand::MarkRead { through } => {
                if self
                    .unread
                    .get(&id)
                    .is_some_and(|&sequence| sequence <= through)
                {
                    self.unread.remove(&id);
                    self.changed.insert(id);
                }
                return Ok(());
            }
            StreamCommand::ClearScreen => {
                self.sessions.get_mut(&id).unwrap().clear_screen()?;
                for client in std::iter::once(&mut *frontend).chain(self.frontends.values_mut()) {
                    if let Some(view) = client.view_mut(id) {
                        view.restart_find();
                    }
                }
                self.changed.insert(id);
                return Ok(());
            }
            _ => {}
        }
        let session = self.sessions.get_mut(&id).unwrap();
        // Only an interaction delivered by a viewing frontend acknowledges a
        // result. Focus/read synchronization and CLI sends do not consume it.
        let interaction = match &command {
            StreamCommand::Key { action, .. } => *action != KeyAction::Release,
            StreamCommand::Input { bytes } => !bytes.is_empty(),
            StreamCommand::Paste { text, .. } => !text.is_empty(),
            _ => false,
        };
        if interaction && frontend.is_visible(id) && session.acknowledge_program_status() {
            self.metadata_changed.insert(id);
            if session.exited() && !session.retain_exited() {
                self.acknowledged_exits.push(id);
            }
        }
        if interaction && session.exited() {
            return Ok(());
        }
        let pane = frontend.panes.entry(id).or_default();
        let cell_subpixels = pane.cell_subpixels;
        let presentation = pane.presentation(session, &self.view_resources, frontend.graphics)?;
        if matches!(command, StreamCommand::Find { .. }) {
            // A new query can finish in one batch with identical counts but
            // different highlights. Its scalar summary cannot detect that.
            presentation.find = None;
        }
        let view = &mut presentation.view;
        let appearance_changed = matches!(
            command,
            StreamCommand::Theme { .. } | StreamCommand::Style { .. }
        );
        let mut copy = None;
        match command {
            StreamCommand::Input { bytes } => session.send(&bytes)?,
            StreamCommand::Paste { text, options } => {
                anyhow::ensure!(
                    text.len() <= transport::MAX_PASTE,
                    "Paste is too large. The limit is 4 MiB."
                );
                let mut bytes = session.paste(&text)?;
                if options.enter {
                    bytes.push(b'\r');
                }
                if options.bottom {
                    session.with_view(view, |active| active.scroll(0, true))?;
                }
                session.send(&bytes)?;
            }
            StreamCommand::Key {
                name,
                layout,
                mods,
                action,
                text,
            } => {
                let bytes = session.key(&name, layout, mods, action, &text)?;
                if !bytes.is_empty() {
                    if action != KeyAction::Release {
                        session.with_view(view, |active| active.scroll(0, true))?;
                    }
                    session.send(&bytes)?;
                }
            }
            StreamCommand::Mouse {
                position,
                metrics,
                action,
                button,
                mods,
                pressed,
            } => {
                let bytes = session.mouse(
                    position,
                    (metrics, cell_subpixels.unwrap_or_default()),
                    action,
                    button,
                    mods,
                    pressed,
                );
                if !bytes.is_empty() {
                    session.send(&bytes)?;
                }
            }
            StreamCommand::Theme { theme } => {
                view.set_theme(&theme);
                if let Some(screen) = presentation.screen.as_mut() {
                    screen.source_revision = None;
                }
            }
            StreamCommand::Style { style, blink } => {
                view.set_cursor_style(style)?;
                view.set_cursor_blink(blink)?;
            }
            StreamCommand::Scroll { delta, bottom } => {
                session.with_view(view, |active| active.scroll(delta, bottom))?;
            }
            StreamCommand::ScrollTo { row, serial } => {
                let previous = &mut presentation.scroll_serial;
                if serial >= *previous {
                    session.with_view(view, |active| active.scroll_to(row))?;
                    *previous = serial;
                }
            }
            StreamCommand::Prompt { previous, serial } => {
                let old = &mut presentation.scroll_serial;
                if serial >= *old {
                    *old = serial;
                    // A missing target is harmless, but still acknowledge the
                    // viewport serial so the client can drop its prediction.
                    let _ = session.with_view(view, |active| active.prompt(previous))?;
                }
            }
            command => session.with_view(view, |active| -> anyhow::Result<()> {
                // Search navigation uses this client's current viewport metadata.
                if matches!(command, StreamCommand::FindAdvance { .. }) {
                    active.snapshot()?;
                }
                match command {
                    StreamCommand::Copy { formats } => {
                        anyhow::ensure!(
                            active.selection().is_some(),
                            "Select terminal text to copy it"
                        );
                        copy = Some(active.copy_content(formats)?);
                    }
                    StreamCommand::SelectOutput {
                        point,
                        anchored,
                        copy: should_copy,
                        serial,
                    } => {
                        presentation.selection_serial = serial;
                        if anchored {
                            active.select_anchored_output()?;
                        } else {
                            active.select_output(point)?;
                        }
                        if let Some(formats) = should_copy {
                            copy = Some(active.copy_content(formats)?);
                        }
                    }
                    StreamCommand::AnchorOutput { point } => active.anchor_output(point)?,
                    StreamCommand::Find { query } => active.find(&query),
                    StreamCommand::FindAdvance { previous } => active.find_advance(previous),
                    StreamCommand::Select {
                        start,
                        end,
                        mode,
                        serial,
                    } => {
                        presentation.selection_serial = serial;
                        active.select(start, end, mode)?
                    }
                    StreamCommand::SelectAll { serial } => {
                        presentation.selection_serial = serial;
                        active.select_all()?;
                    }
                    StreamCommand::AdjustSelection {
                        adjustment,
                        serial,
                        scroll_serial,
                    } => {
                        presentation.selection_serial = serial;
                        if scroll_serial >= presentation.scroll_serial {
                            presentation.scroll_serial = scroll_serial;
                            active.adjust_selection(adjustment)?;
                        }
                    }
                    StreamCommand::ClearSelection { serial } => {
                        presentation.selection_serial = serial;
                        active.clear_selection();
                    }
                    _ => unreachable!(),
                }
                Ok(())
            })??,
        }
        pane.changed = true;
        if let Some(content) = copy {
            frontend.queue_clipboard(gmux_protocol::clipboard::Write {
                destination: gmux_protocol::clipboard::Destination::Clipboard,
                content: Some(content.into()),
            })?;
        }
        if appearance_changed {
            self.sync_view(id, Some((frontend_id, frontend)));
        }
        Ok(())
    }
    pub(super) fn poll_password_input(&mut self) {
        let Some(deadline) = self.password_poll else {
            return;
        };
        let now = Instant::now();
        if now < deadline {
            return;
        }
        // Termios changes can happen without producing any PTY output.
        self.password_poll = None;
        for (&id, session) in &mut self.sessions {
            if session.exited() {
                continue;
            }
            let mut views = self
                .frontends
                .values_mut()
                .filter_map(|frontend| frontend.visible_pane_mut(id))
                .peekable();
            if views.peek().is_some() {
                self.password_poll = Some(now + PASSWORD_POLL_INTERVAL);
                if session.refresh_password_input() {
                    for pane in views {
                        pane.changed = true;
                    }
                }
            }
        }
    }

    /// Whether alerts can go to clients that wait for their unsent output. A
    /// stalled client must not take them from one that can show them now.
    fn alerts_reach_blocked(&self) -> bool {
        !self.notifications.is_empty()
            && !self
                .frontends
                .values()
                .any(|frontend| frontend.attached && !frontend.frame_blocked())
    }
    pub(super) fn next_update(&self) -> Option<Instant> {
        let _cost = profile::scope(profile::Stage::NextUpdate, self.frontends.len());
        let alerts = !self.notifications.is_empty();
        let alerts_reach_blocked = self.alerts_reach_blocked();
        self.frontends
            .values()
            .filter(|frontend| frontend.attached)
            .filter_map(|frontend| {
                if frontend.frame_blocked() {
                    // Socket readiness resumes frames held back by unsent output.
                    // Broadcast errors move to each stream before others replace them.
                    return (!self.errors.0.is_empty()
                        || (alerts && (frontend.focused || alerts_reach_blocked)))
                        .then_some(frontend.next_frame);
                }
                if !frontend.frame_panes.is_empty() {
                    return Some(Instant::now());
                }
                let pending = !self.changed.is_empty()
                    || !self.metadata_changed.is_empty()
                    || alerts
                    || !self.errors.0.is_empty()
                    || frontend.output.ready_pane().is_some()
                    || frontend
                        .panes
                        .iter()
                        .any(|(&id, pane)| frontend.pane_pending(id, pane))
                    || frontend.state_revision != Some(self.revision)
                    || (frontend.has_git_subscriptions()
                        && frontend.git_revision
                            != self.git.as_ref().map(crate::branch::Service::revision));
                let prefetch = frontend
                    .panes
                    .values()
                    .filter_map(PaneViewState::screen)
                    .filter_map(|screen| screen.prefetch_at)
                    .min()
                    .map(|at| at.max(frontend.next_frame));
                pending
                    .then_some(frontend.next_frame)
                    .into_iter()
                    .chain(prefetch)
                    .min()
            })
            .min()
    }
    /// Publish each connection's due updates without coupling display intervals.
    #[cfg(test)]
    pub(super) fn updates(&mut self, metadata_due: bool) {
        let mut budget = gmux_platform::work::Budget::new(Duration::from_secs(60), usize::MAX);
        self.updates_budgeted(metadata_due, &mut budget);
    }
    pub(super) fn updates_budgeted(
        &mut self,
        metadata_due: bool,
        budget: &mut gmux_platform::work::Budget,
    ) {
        let before = self.frontends.len();
        let mut ids: Vec<_> = self.frontends.keys().copied().collect();
        ids.sort_unstable();
        let alerts_reach_blocked = self.alerts_reach_blocked();
        let recipient = ids
            .iter()
            .copied()
            .filter(|id| {
                let frontend = &self.frontends[id];
                frontend.attached
                    && !self.notifications.is_empty()
                    && (!frontend.frame_blocked() || frontend.focused || alerts_reach_blocked)
                    && (metadata_due
                        || !frontend.frame_panes.is_empty()
                        || Instant::now() >= frontend.next_frame)
            })
            .min_by_key(|id| (!self.frontends[id].focused, *id));
        let start = ids.partition_point(|id| *id <= self.update_cursor);
        let count = ids.len();
        ids.rotate_left(if start == count { 0 } else { start });
        // Every client receives the same execution revision. Serialize each transport snapshot once per broadcast.
        let mut state = None;
        // Deliver each alert once, preferring a focused client. All clients receive unread state.
        let mut notifications = std::mem::take(&mut self.notifications);
        let fanout_cost = profile::scope(
            profile::Stage::Fanout,
            self.frontends.len()
                * (self.changed.len()
                    + self.metadata_changed.len()
                    + self.errors.0.len()
                    + if metadata_due { self.sessions.len() } else { 0 }),
        );
        for &id in &self.changed {
            let mut visible = false;
            for frontend in self.frontends.values_mut().filter(|f| f.attached) {
                let pane = frontend.panes.entry(id).or_default();
                pane.terminal_changed = true;
                visible |= pane.visible;
            }
            // Sample once for all subscribers before a prompt's output is sent.
            if visible && let Some(session) = self.sessions.get_mut(&id) {
                session.refresh_password_input();
            }
        }
        for frontend in self
            .frontends
            .values_mut()
            .filter(|frontend| frontend.attached)
        {
            if metadata_due {
                for &id in self.sessions.keys() {
                    frontend.panes.entry(id).or_default().metadata_changed = true;
                }
            }
            for &id in &self.metadata_changed {
                frontend.panes.entry(id).or_default().metadata_changed = true;
            }
        }
        self.broadcast_errors();
        drop(fanout_cost);
        for id in ids {
            if budget.expired() {
                break;
            }
            let mut frontend = self.frontends.remove(&id).unwrap();
            let blocked = frontend.frame_blocked();
            if !frontend.attached
                || (blocked && Some(id) != recipient)
                || (frontend.frame_panes.is_empty()
                    && !metadata_due
                    && Instant::now() < frontend.next_frame)
            {
                self.frontends.insert(id, frontend);
                continue;
            }
            self.update_cursor = id;
            let result = (|| {
                if blocked {
                    // Alerts are events, so they join the ordered output instead
                    // of waiting for a frame in their bounded queue.
                    for (pane, queue) in notifications.drain() {
                        frontend.queue_notifications(pane, queue.messages.into())?;
                    }
                    return Ok(());
                }
                if frontend.state_revision != Some(self.revision) {
                    let bytes = state
                        .get_or_insert_with(|| self.state_packet())
                        .as_ref()
                        .map_err(|error| anyhow::anyhow!("{error}"))?;
                    self.queue_state(&mut frontend, bytes)?;
                }
                let mut none = HashMap::new();
                self.update_frontend_budgeted(
                    &mut frontend,
                    if Some(id) == recipient {
                        &mut notifications
                    } else {
                        &mut none
                    },
                    budget,
                )
            })();
            match result {
                Ok(()) => {
                    self.frontends.insert(id, frontend);
                }
                Err(error) => eprintln!("Detaching frontend: {error}"),
            }
        }
        notifications.retain(|id, _| self.sessions.contains_key(id));
        self.notifications = notifications;
        self.changed.clear();
        self.metadata_changed.clear();
        if self.frontends.len() != before {
            self.git_dirty = true;
            // Keep handoff changes pending even if survivors were already sent a frame.
            self.sync_views(None);
        }
        // Another stream's enqueue may have evicted a frontend already visited
        // by this broadcast. Release its view state and socket this turn.
        self.flush_frontends_budgeted(budget);
    }
    /// Hand each attached stream the errors that concern every viewer.
    pub(super) fn broadcast_errors(&mut self) {
        for (id, error) in self.errors.0.drain(..) {
            for frontend in self.frontends.values_mut().filter(|f| f.attached) {
                // A condition can repeat until this stream's frame is due.
                let pane = frontend.panes.get(&id);
                if pane.is_none_or(|pane| pane.error.as_ref() != Some(&error)) {
                    // Exhausting the output budget closes the stream at its next flush.
                    let _ = frontend.pane_error(id, error.clone());
                }
            }
        }
    }
    fn state_packet(&self) -> anyhow::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        let _cost = profile::scope(profile::Stage::Encode, 1);
        Packet::Execution(self.execution_reply()).encode_into(&mut bytes)?;
        Ok(bytes)
    }
    fn queue_state(&self, frontend: &mut Frontend, state: &[u8]) -> anyhow::Result<()> {
        frontend.queue_encoded(state)?;
        frontend.state_revision = Some(self.revision);
        for &id in self.sessions.keys() {
            if !frontend.panes.contains_key(&id) {
                frontend.panes.entry(id).or_default().metadata_changed = true;
            }
        }
        Ok(())
    }
    #[cfg(test)]
    fn update_frontend(
        &mut self,
        frontend: &mut Frontend,
        metadata_due: bool,
        notifications: &mut HashMap<u64, NotificationQueue>,
    ) -> anyhow::Result<()> {
        if metadata_due {
            for &id in self.sessions.keys() {
                frontend.panes.entry(id).or_default().metadata_changed = true;
            }
        }
        let mut budget = gmux_platform::work::Budget::new(Duration::from_secs(60), usize::MAX);
        self.update_frontend_budgeted(frontend, notifications, &mut budget)
    }
    fn update_frontend_budgeted(
        &mut self,
        frontend: &mut Frontend,
        notifications: &mut HashMap<u64, NotificationQueue>,
        budget: &mut gmux_platform::work::Budget,
    ) -> anyhow::Result<()> {
        let mut frame_activity = false;
        if let Some(pane) = frontend.output.ready_pane()
            && (!frontend.is_visible(pane) || !self.sessions.contains_key(&pane))
        {
            frontend.output.cancel_images(pane);
        }
        if frontend.frame_panes.is_empty() {
            let _cost = profile::scope(
                profile::Stage::FramePlan,
                self.sessions.len() + frontend.panes.len(),
            );
            let now = Instant::now();
            let git_revision = self.git.as_ref().map(crate::branch::Service::revision);
            let mut ids: Vec<_> = self
                .sessions
                .keys()
                .filter(|id| {
                    let pane = frontend.panes.get(id);
                    let git_changed = pane.is_some_and(|pane| pane.git_subscribed)
                        && frontend.git_revision != git_revision;
                    git_changed
                        || notifications.contains_key(id)
                        || pane.is_none_or(|pane| {
                            frontend.pane_pending(**id, pane)
                                || pane.metadata.is_none()
                                || (pane.visible && pane.screen().is_none())
                                || pane.screen().is_some_and(|screen| {
                                    screen.prefetch_at.is_some_and(|at| at <= now)
                                })
                        })
                })
                // Normally closure removes the pane state too. A queued frame
                // can still outlive its session; retain the cleanup visit.
                .chain(
                    frontend
                        .panes
                        .keys()
                        .filter(|id| !self.sessions.contains_key(id)),
                )
                .copied()
                .collect();
            // Only actual work occupies the cooperative pane budget or keeps a
            // frame continuation alive. Idle topology must not create frames
            // which in turn perpetually schedule more idle frames.
            ids.sort_unstable_by_key(|id| {
                let waiting = frontend
                    .panes
                    .get(id)
                    .is_some_and(|pane| pane.waiting_for_graphics);
                (
                    frontend.output.ready_pane() != Some(*id),
                    !waiting,
                    waiting && *id <= frontend.image_cursor,
                    *id,
                )
            });
            frontend.frame_panes.extend(ids);
            frontend.frame_git_revision = self.git.as_ref().map(crate::branch::Service::revision);
            frontend.frame_started = Some(Instant::now());
            frontend.final_frame = frontend.read_closed;
        }
        while !frontend.frame_panes.is_empty() && budget.take() {
            let _cost = profile::scope(profile::Stage::PaneVisit, 1);
            let id = frontend.frame_panes.pop_front().unwrap();
            let Some(session) = self.sessions.get_mut(&id) else {
                if let Some(pane) = frontend.panes.get_mut(&id) {
                    pane.changed = false;
                    pane.terminal_changed = false;
                    pane.metadata_changed = false;
                    pane.error = None;
                }
                continue;
            };
            if let Some(git) = &self.git {
                let pane = frontend.panes.entry(id).or_default();
                if pane.git_subscribed
                    && let Some(meta) = git.metadata(id)
                    && pane.git_sent.as_deref() != Some(&meta)
                {
                    pane.git_sent = Some(Box::new(meta.clone()));
                    frontend.output.queue(Packet::Git(meta))?;
                }
            }
            let notify: Vec<_> = notifications
                .remove(&id)
                .unwrap_or_default()
                .messages
                .into_iter()
                .collect();
            let images_pending = frontend.output.images_pending();
            let ready = images_pending && frontend.output.ready_pane() == Some(id);
            let can_offer_images = !frontend.read_closed && !images_pending;
            let notify = if images_pending && !notify.is_empty() {
                frontend.queue_notifications(id, notify)?;
                Vec::new()
            } else {
                notify
            };
            let pane = frontend.panes.entry(id).or_default();
            let error = pane.error.take();
            let terminal_changed = std::mem::take(&mut pane.terminal_changed);
            let requested = std::mem::take(&mut pane.changed);
            let metadata_changed = std::mem::take(&mut pane.metadata_changed);
            let graphics_work = ready || (pane.waiting_for_graphics && can_offer_images);
            let changed = terminal_changed
                || requested
                || pane.screen().is_some_and(|screen| {
                    screen.prefetch_at.is_some_and(|at| at <= Instant::now())
                })
                || pane.find_pending();
            let awaiting_first_frame = pane.visible && pane.screen().is_none();
            let screen_work = awaiting_first_frame || changed;
            let graphics_visible = frontend.graphics && pane.visible;
            let uncaptured_hold = graphics_visible
                && (screen_work || graphics_work)
                && session.held_graphics()
                && !pane
                    .presentation(session, &self.view_resources, frontend.graphics)?
                    .view
                    .render_captured();
            let screen = pane.visible && screen_work && !uncaptured_hold;
            let update_graphics = graphics_visible
                && !uncaptured_hold
                && (screen || (graphics_work && pane.screen().is_some()));
            let first_frame = awaiting_first_frame && screen;
            if !metadata_changed
                && !changed
                && !screen
                && !graphics_work
                && notify.is_empty()
                && error.is_none()
                && pane.metadata.is_some()
            {
                continue;
            }
            let meta = Self::metadata(session, self.unread.get(&id).copied().unwrap_or(0));
            if !screen
                && !changed
                && !graphics_work
                && notify.is_empty()
                && error.is_none()
                && pane.metadata.as_ref() == Some(&meta)
            {
                continue;
            }
            if first_frame && !session.exited() {
                self.password_poll
                    .get_or_insert_with(|| Instant::now() + PASSWORD_POLL_INTERVAL);
                if session.refresh_password_input() {
                    for other in self
                        .frontends
                        .values_mut()
                        .filter_map(|f| f.visible_pane_mut(id))
                    {
                        other.changed = true;
                    }
                }
            }
            let mut rows = Vec::new();
            let mut cells = Vec::new();
            let mut row_flags = Vec::new();
            let mut row_shift = 0;
            let mut generation = 0;
            let mut cache_origin = 0;
            let mut cache_valid_before = None;
            let mut cache = None;
            let mut cache_invalidated = false;
            let mut hyperlinks = None;
            let mut glyphs = None;
            let mut graphics = None;
            let mut image_batch = Vec::new();
            let mut waiting_for_graphics = pane.waiting_for_graphics && !uncaptured_hold;
            let mut newly_visible_images = false;
            let viewport = if screen || pane.presentation.is_some() {
                let presentation =
                    pane.presentation(session, &self.view_resources, frontend.graphics)?;
                let view = &mut presentation.view;
                if terminal_changed {
                    view.invalidate();
                }
                session.with_view(view, |active| -> anyhow::Result<_> {
                    // Search scans bounded batches even when its visible state
                    // is unchanged. Keep those batches paced instead of spinning.
                    frame_activity |= active.find_pending();
                    if active.poll_find() && !active.find_pending() {
                        // A rescan can move highlights without changing visible
                        // cells or counts, including when it fits in one batch.
                        presentation.find = None;
                    }
                    if screen {
                        // Repeated output can dirty and extract rows without
                        // changing their final cells. Coalesce that work too.
                        let _cost = profile::scope(profile::Stage::Snapshot, 1);
                        frame_activity |= active.snapshot()?;
                    }
                    if update_graphics {
                        let (visible, same_grid) = if screen {
                            let (visible, newly_visible) = active.graphics();
                            newly_visible_images = newly_visible;
                            let frame = active.frame();
                            let history = active.history();
                            let same_grid = presentation.screen.as_ref().is_some_and(|old| {
                                old.frame.cols == frame.cols
                                    && old.frame.rows == frame.rows
                                    && old.frame.scrollback.offset == frame.scrollback.offset
                                    && old.grid_generation == history.grid_generation
                                    && old.cache_origin == history.origin
                            });
                            (visible, same_grid)
                        } else {
                            (
                                presentation
                                    .graphics
                                    .snapshot
                                    .as_ref()
                                    .and_then(Weak::upgrade),
                                true,
                            )
                        };
                        graphics = presentation.graphics.update(
                            visible.as_ref(),
                            frontend.output.ready_images(id).as_deref(),
                            same_grid,
                        );
                        if screen
                            && images_pending
                            && !ready
                            && presentation.graphics.offered.is_none()
                        {
                            frontend.output.cancel_images_unless(id, |pending| {
                                visible.as_ref().is_some_and(|layout| {
                                    pending.iter().any(|image| {
                                        layout
                                            .images
                                            .binary_search_by_key(&image.key, |source| source.key)
                                            .is_ok()
                                    })
                                })
                            });
                        }
                        waiting_for_graphics = presentation.graphics.incomplete;
                        if can_offer_images
                            && waiting_for_graphics
                            && let Some(layout) = visible.as_ref()
                        {
                            image_batch = presentation
                                .graphics
                                .missing_pixels(layout, |source| active.graphics_image(source))?;
                            presentation.graphics.offered = Some(layout.clone());
                        }
                    } else if ready {
                        presentation.graphics.offered = None;
                    }
                    let frame = if screen {
                        let frame = active.frame();
                        let old = presentation.screen.get_or_insert_with(Default::default);
                        let (revision, glossary) = active.glyphs();
                        glyphs = old.glyphs.update(revision, glossary);
                        let cells_snapshot = active.cells();
                        self.snapshots += 1;
                        let cols = frame.cols as usize;
                        let full = old.frame.cols != frame.cols
                            || old.frame.rows != frame.rows
                            || old.cells.len() != cells_snapshot.len();
                        let same_content = old.source_revision == Some(active.revision()) && !full;
                        let reset = full
                            || old.source_revision.is_none()
                            || old.history_generation != active.history().generation;
                        let removed = if reset {
                            0
                        } else {
                            active.history().origin.saturating_sub(old.cache_origin)
                        };
                        if reset {
                            cache_invalidated = old.cache_active;
                            old.generation = old.generation.wrapping_add(1).max(1);
                            old.cached = 0..0;
                        } else if !same_content || removed != 0 {
                            let valid = old
                                .frame
                                .scrollback
                                .total
                                .saturating_sub(old.frame.rows as u64)
                                .saturating_sub(removed)
                                .min(frame.scrollback.total.saturating_sub(frame.rows as u64));
                            cache_valid_before = old.cache_active.then_some(valid);
                            old.cached = old.cached.start.saturating_sub(removed)
                                ..old.cached.end.saturating_sub(removed).min(valid);
                            if old.cached.start >= old.cached.end {
                                old.cached = 0..0;
                            }
                        }
                        if !same_content {
                            old.prefetch_at = (!active.mode(2026)
                                && !super::prefetch::window(frame).is_empty())
                            .then(|| Instant::now() + Duration::from_millis(100));
                        }
                        old.source_revision = Some(active.revision());
                        old.history_generation = active.history().generation;
                        old.grid_generation = active.history().grid_generation;
                        old.cache_origin = active.history().origin;
                        generation = old.generation;
                        cache_origin = old.cache_origin;
                        if full {
                            old.cells.resize(cells_snapshot.len(), Cell::default());
                            old.row_flags.resize(frame.rows as usize, 0);
                        }
                        let delta = frame.scrollback.offset as i128
                            - old.frame.scrollback.offset.saturating_sub(removed) as i128;
                        if !reset && delta != 0 && delta.unsigned_abs() < frame.rows as u128 {
                            row_shift = delta as i16;
                            gmux_protocol::viewport::shift_rows(&mut old.cells, cols, row_shift);
                            gmux_protocol::viewport::shift_rows(&mut old.row_flags, 1, row_shift);
                        }
                        for (row, data) in cells_snapshot.chunks_exact(cols).enumerate() {
                            let previous = &mut old.cells[row * cols..(row + 1) * cols];
                            let flags = active.row_flags()[row];
                            let exposed = (row_shift > 0
                                && row >= frame.rows as usize - row_shift as usize)
                                || (row_shift < 0 && row < row_shift.unsigned_abs() as usize);
                            if full || exposed || *previous != *data || old.row_flags[row] != flags
                            {
                                rows.push(row as u16);
                                row_flags.push(flags);
                                old.row_flags[row] = flags;
                                cells.extend_from_slice(data);
                                previous.clone_from_slice(data);
                            }
                        }
                        self.sent_rows += rows.len() as u64;
                        // A client can discard every row while detached; attachment always resends a full viewport.
                        let serial = presentation.scroll_serial;
                        let view_changed = full
                            || !rows.is_empty()
                            || old.frame != frame
                            || removed != 0
                            || presentation.sent_scroll_serial != Some(serial);
                        let mut refresh_cache = false;
                        let view =
                            frame.scrollback.offset..frame.scrollback.offset + frame.rows as u64;
                        let mut wanted = super::prefetch::window(frame);
                        // An active client cache stores each viewport it receives.
                        if old.cache_active && view_changed && !wanted.is_empty() {
                            old.cached = super::prefetch::store_view(&old.cached, &view, &wanted);
                        }
                        // Immutable history remains useful during output. Only
                        // prefetch live screen rows after output has settled.
                        if !active.mode(2026) {
                            let quiet = old.prefetch_at.is_none_or(|at| at <= Instant::now());
                            let history_end =
                                frame.scrollback.total.saturating_sub(frame.rows as u64);
                            let mut near = super::prefetch::margin(frame, &wanted);
                            let covered = |near: &std::ops::Range<u64>| {
                                near.is_empty()
                                    || (old.cached.start <= near.start
                                        && near.end <= old.cached.end)
                            };
                            if covered(&near) {
                                old.prefetch_at = None;
                            } else if quiet || view.start < history_end {
                                if !quiet {
                                    wanted.end = wanted.end.min(history_end);
                                    wanted.start = wanted.start.min(wanted.end);
                                    near = super::prefetch::margin(frame, &wanted);
                                }
                                if !covered(&near) {
                                    let missing =
                                        super::prefetch::missing(&old.cached, &wanted, &view);
                                    if !missing.is_empty() {
                                        let (extra, flags) = active.cache_rows(missing.clone())?;
                                        cells.extend(extra);
                                        cache = Some(transport::CachedRows {
                                            start: missing.start,
                                            row_flags: flags,
                                        });
                                        old.cache_active = true;
                                    }
                                    if old.cache_active {
                                        old.cached = wanted.clone();
                                        refresh_cache = true;
                                    }
                                }
                                if quiet || wanted.end < history_end {
                                    old.prefetch_at = None;
                                }
                            }
                            // Otherwise a view following output has new history
                            // every frame. Wait for a pause or a scroll into it.
                        }
                        if &old.hyperlinks != active.hyperlinks() || full {
                            old.hyperlinks.clone_from(active.hyperlinks());
                            hyperlinks = Some(active.hyperlinks().clone());
                        }
                        let send = hyperlinks.is_some()
                            || glyphs.is_some()
                            || graphics.is_some()
                            || view_changed
                            || refresh_cache;
                        old.frame = frame;
                        old.cache_bytes = old.memory_size();
                        old.last_used = Some(Instant::now());
                        send.then_some(frame)
                    } else {
                        None
                    };
                    Ok((
                        frame,
                        active.find_state(),
                        active.selection(),
                        active.selection_origin(),
                    ))
                })??
            } else {
                (
                    None,
                    gmux_protocol::search::FindState::default(),
                    None,
                    None,
                )
            };
            if newly_visible_images {
                session.resume_graphics();
            }
            let (frame, find, selection, selection_origin) = viewport;
            pane.waiting_for_graphics = waiting_for_graphics && !frontend.read_closed;
            let uses_ready = graphics
                .as_ref()
                .is_some_and(|graphics| !graphics.images.is_empty());
            if ready && !uses_ready {
                frontend.output.finish_images(id, false)?;
            }
            if !image_batch.is_empty() {
                frontend.output.start_images(id, image_batch)?;
                frontend.image_cursor = id;
            }
            let presentation = pane.presentation.as_mut();
            // Highlights travel with viewport changes and completed rescans.
            // Retain only the scalar summary, not another highlight vector.
            let find_summary = find.status();
            let find_changed = (frame.is_some() && find.total != 0)
                || presentation.as_ref().map_or(pane.metadata.is_none(), |p| {
                    p.find.as_ref() != Some(&find_summary)
                });
            let selection_serial = presentation.as_ref().map_or(0, |p| p.selection_serial);
            let previous = presentation.as_ref().and_then(|p| p.selection.as_ref());
            let selection_changed =
                previous.map_or(pane.metadata.is_none(), |sent| sent.range != selection);
            let selection_ack_changed = previous.map_or(pane.metadata.is_none(), |sent| {
                sent.serial != selection_serial
            });
            if frame.is_none()
                && graphics.is_none()
                && !cache_invalidated
                && cache_valid_before.is_none()
                && !find_changed
                && !selection_changed
                && !selection_ack_changed
                && notify.is_empty()
                && error.is_none()
                && pane.metadata.as_ref() == Some(&meta)
            {
                continue;
            }
            let scroll_serial = if let Some(presentation) = presentation {
                presentation.find = Some(find_summary);
                presentation.selection = Some(SentSelection {
                    range: selection,
                    serial: selection_serial,
                });
                presentation.sent_scroll_serial = Some(presentation.scroll_serial);
                presentation.scroll_serial
            } else {
                0
            };
            let status_changed = pane.metadata.as_ref().is_some_and(|previous| {
                previous.progress != meta.progress || previous.program_status != meta.program_status
            });
            pane.metadata = Some(meta.clone());
            let viewport_changed = graphics.is_some()
                || (screen && (frame.is_some() || find_changed || selection_changed));
            if screen {
                trim_screen_caches(frontend, &mut self.frontends, resources::MAX_SCREEN_CACHES);
            }
            frontend.queue(Packet::Pane(gmux_protocol::transport::PaneUpdate {
                header: PaneHeader {
                    meta,
                    frame,
                    hyperlinks,
                    glyphs,
                    graphics,
                    scroll_serial,
                    generation,
                    cache_origin,
                    cache_valid_before,
                    row_shift,
                    cache,
                    rows,
                    row_flags: if row_flags.iter().any(|flags| *flags != 0) {
                        row_flags
                    } else {
                        Vec::new()
                    },
                    notifications: notify,
                    error,
                    find: find_changed.then_some(find),
                    selection,
                    selection_serial,
                    selection_origin,
                },
                cells,
            }))?;
            if uses_ready {
                frontend.output.finish_images(id, true)?;
            }
            frame_activity |= viewport_changed || status_changed;
        }
        frontend.frame_activity |= frame_activity;
        if frontend.frame_panes.is_empty() {
            if std::mem::take(&mut frontend.frame_activity) {
                frontend.next_frame = frontend.frame_started.unwrap() + frontend.frame_interval;
            }
            frontend.frame_started = None;
            frontend.git_revision = frontend.frame_git_revision;
        }
        frontend.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Shutdown;

    #[test]
    fn sparse_frames_settle_and_keep_work_added_during_a_continuation() {
        let mut daemon = Daemon::empty_for_test();
        for id in 1..=3 {
            daemon.sessions.insert(id, session(id));
            daemon.changed.insert(id);
        }
        let mut peers = Vec::new();
        for id in 1..=2 {
            let (mut frontend, peer) = connection();
            frontend.attached = true;
            daemon.frontends.insert(id, frontend);
            peers.push(peer);
        }
        daemon.updates(false);
        assert!(daemon.next_update().is_none());

        // Each connection has three panes but only one needs work. A one-pane
        // slice must settle after two visits, without idle continuations.
        daemon.changed.insert(3);
        for _ in 0..2 {
            let mut budget = gmux_platform::work::Budget::new(Duration::from_secs(60), 1);
            daemon.updates_budgeted(false, &mut budget);
        }
        assert!(daemon.next_update().is_none());
        assert!(daemon.frontends.values().all(|f| f.frame_panes.is_empty()));

        // A newly dirty pane excluded from the original plan belongs to the
        // next frame, even when another broadcast consumes shared dirty IDs.
        daemon.frontends.remove(&2);
        daemon.changed.extend([1, 2]);
        let mut budget = gmux_platform::work::Budget::new(Duration::from_secs(60), 1);
        daemon.updates_budgeted(false, &mut budget);
        assert_eq!(daemon.frontends[&1].frame_panes, [2]);
        daemon.changed.insert(3);
        let mut budget = gmux_platform::work::Budget::new(Duration::from_secs(60), 1);
        daemon.updates_budgeted(false, &mut budget);
        assert!(daemon.frontends[&1].panes[&3].terminal_changed);
        assert!(daemon.changed.is_empty());
        assert!(daemon.next_update().is_some());
        daemon.updates(false);
        assert!(daemon.next_update().is_none());
    }

    #[test]
    fn git_subscriptions_added_during_a_frame_remain_pending() {
        let mut daemon = Daemon::empty_for_test();
        for id in 1..=3 {
            daemon.sessions.insert(id, session(id));
        }
        let wake = gmux_platform::unix::ipc::Wake::new().unwrap();
        let mut git = crate::branch::Service::new(wake);
        // Another frontend can already have all these panes cached.
        git.sync((1..=3).map(|id| (id, PathBuf::from("/tmp"))).collect());
        daemon.git = Some(git);
        let (mut frontend, peer) = connection();
        frontend.attached = true;
        frontend.state_revision = Some(0);
        daemon
            .update_frontend(&mut frontend, true, &mut HashMap::new())
            .unwrap();
        daemon
            .input(
                1,
                &mut frontend,
                StreamRequest::pane(
                    1,
                    StreamCommand::GitSubscribe {
                        panes: HashSet::from([1, 2]),
                    },
                ),
            )
            .unwrap();
        let mut budget = gmux_platform::work::Budget::new(Duration::from_secs(60), 1);
        daemon
            .update_frontend_budgeted(&mut frontend, &mut HashMap::new(), &mut budget)
            .unwrap();
        assert_eq!(frontend.frame_panes, [2]);
        daemon
            .input(
                1,
                &mut frontend,
                StreamRequest::pane(
                    1,
                    StreamCommand::GitSubscribe {
                        panes: HashSet::from([1, 2, 3]),
                    },
                ),
            )
            .unwrap();
        let mut budget = gmux_platform::work::Budget::new(Duration::from_secs(60), 1);
        daemon
            .update_frontend_budgeted(&mut frontend, &mut HashMap::new(), &mut budget)
            .unwrap();
        assert!(frontend.panes[&3].git_sent.is_none());
        daemon.frontends.insert(1, frontend);
        assert!(
            daemon.next_update().is_some(),
            "new Git subscription must remain pending"
        );
        daemon.updates(false);
        assert!(daemon.next_update().is_none());
        peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let mut peer = std::io::BufReader::new(peer);
        let mut git_ids = Vec::new();
        while git_ids.len() < 3 {
            if let Packet::Git(meta) = Packet::read(&mut peer).unwrap() {
                git_ids.push(meta.id);
            }
        }
        assert_eq!(git_ids, [1, 2, 3]);
        // Repeating subscriptions must not dirty their pane metadata.
        let mut frontend = daemon.frontends.remove(&1).unwrap();
        daemon
            .input(
                1,
                &mut frontend,
                StreamRequest::pane(
                    1,
                    StreamCommand::GitSubscribe {
                        panes: HashSet::from([1, 2, 3]),
                    },
                ),
            )
            .unwrap();
        assert!(frontend.panes.values().all(|pane| !pane.metadata_changed));
    }

    #[test]
    fn deferred_frontends_rotate_and_keep_unvisited_dirty_panes() {
        let mut daemon = Daemon::empty_for_test();
        for id in 1..=3 {
            daemon.sessions.insert(id, session(id));
            daemon.changed.insert(id);
        }
        let mut peers = Vec::new();
        for id in 1..=2 {
            let (mut frontend, peer) = connection();
            frontend.attached = true;
            frontend.state_revision = Some(0);
            daemon.frontends.insert(id, frontend);
            peers.push(peer);
        }
        for turn in 1..=6 {
            let mut budget = gmux_platform::work::Budget::new(Duration::from_secs(60), 1);
            daemon.updates_budgeted(false, &mut budget);
            let serviced = daemon
                .frontends
                .values()
                .flat_map(|f| f.panes.values())
                .filter(|p| p.metadata.is_some())
                .count();
            assert_eq!(serviced, turn);
            assert!(daemon.changed.is_empty());
            if turn < 6 {
                assert!(daemon.next_update().is_some_and(|at| at <= Instant::now()));
            }
            if turn == 3 {
                // A pane already visited in this pass changes again.
                daemon.changed.insert(1);
            }
            if turn == 2 {
                assert!(
                    daemon
                        .frontends
                        .values()
                        .all(|f| f.panes[&1].metadata.is_some())
                );
                assert!(
                    daemon
                        .frontends
                        .values()
                        .all(|f| f.panes[&3].terminal_changed)
                );
            }
        }
        assert!(
            daemon
                .frontends
                .values()
                .all(|f| f.panes[&1].terminal_changed)
        );
        assert!(daemon.next_update().is_some());
        daemon.updates(false);
        assert!(daemon.next_update().is_none());
    }

    pub(super) fn session(id: u64) -> TerminalSession {
        TerminalSession::spawn(
            id,
            id,
            PathBuf::from("/tmp"),
            CursorStyle::default(),
            &Theme::adwaita(true),
            None,
            Default::default(),
        )
        .unwrap()
    }

    #[test]
    fn deferred_pane_updates_keep_each_frontends_serials_errors_and_dirty_state() {
        let mut daemon = Daemon::empty_for_test();
        let mut session = session(1);
        session.feed(b"first row\r\nsecond row\r\n");
        daemon.sessions.insert(1, session);
        let (mut fast, fast_peer) = connection();
        let (mut slow, slow_peer) = connection();
        fast_peer
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        slow_peer
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut fast_peer = std::io::BufReader::new(fast_peer);
        let mut slow_peer = std::io::BufReader::new(slow_peer);
        for frontend in [&mut fast, &mut slow] {
            frontend.attached = true;
            frontend.state_revision = Some(0);
            daemon
                .input(
                    1,
                    frontend,
                    StreamRequest::pane(
                        1,
                        StreamCommand::Subscribe {
                            window_visible: true,
                            panes: HashSet::from([1]),
                        },
                    ),
                )
                .unwrap();
        }
        daemon.frontends = HashMap::from([(1, fast), (2, slow)]);
        daemon.updates(true);
        for peer in [&mut fast_peer, &mut slow_peer] {
            assert!(
                Packet::read(peer)
                    .unwrap()
                    .into_pane()
                    .unwrap()
                    .header
                    .frame
                    .is_some()
            );
        }
        let mut slow = daemon.frontends.remove(&2).unwrap();
        slow.next_frame = Instant::now() + Duration::from_secs(60);
        slow.focused = true;
        daemon
            .input(
                2,
                &mut slow,
                StreamRequest::pane(1, StreamCommand::ScrollTo { row: 0, serial: 7 }),
            )
            .unwrap();
        daemon
            .input(
                2,
                &mut slow,
                StreamRequest::pane(
                    1,
                    StreamCommand::Select {
                        start: (0, 0),
                        end: (4, 0),
                        mode: Default::default(),
                        serial: 9,
                    },
                ),
            )
            .unwrap();
        daemon.frontends.insert(2, slow);
        daemon.frontends.get_mut(&1).unwrap().next_frame = Instant::now();
        daemon.changed.insert(1);
        daemon.metadata_changed.insert(1);
        daemon.errors.insert(1, "pending error".into());
        daemon.queue_notifications(1, [Notification::new("Job", "paced-alert")]);
        daemon.updates(false);
        let fast = Packet::read(&mut fast_peer)
            .unwrap()
            .into_pane()
            .unwrap()
            .header;
        assert_eq!(fast.scroll_serial, 0);
        assert_eq!(fast.selection_serial, 0);
        assert!(fast.selection.is_none());
        assert_eq!(fast.error.as_deref(), Some("pending error"));
        assert_eq!(
            fast.notifications,
            [Notification::new("Job", "paced-alert")]
        );
        assert!(daemon.changed.is_empty() && daemon.errors.0.is_empty());
        // Another broadcast may clear shared dirty state before the slow frame is due.
        daemon.updates(false);
        daemon.frontends.get_mut(&2).unwrap().next_frame = Instant::now();
        daemon.updates(false);
        let slow = Packet::read(&mut slow_peer)
            .unwrap()
            .into_pane()
            .unwrap()
            .header;
        assert_eq!(slow.scroll_serial, 7);
        assert_eq!(slow.selection_serial, 9);
        assert!(slow.selection.is_some());
        assert_eq!(slow.error.as_deref(), Some("pending error"));
    }

    #[test]
    fn closing_a_pane_releases_visible_retained_and_metadata_only_owners() {
        let mut daemon = Daemon::empty_for_test();
        daemon.sessions.insert(1, session(1));
        let mut peers = Vec::new();
        for id in 1..=3 {
            let (mut frontend, peer) = connection();
            frontend.attached = true;
            frontend.state_revision = Some(0);
            if id != 3 {
                daemon
                    .input(
                        id,
                        &mut frontend,
                        StreamRequest::pane(
                            1,
                            StreamCommand::Subscribe {
                                window_visible: true,
                                panes: HashSet::from([1]),
                            },
                        ),
                    )
                    .unwrap();
            }
            daemon
                .update_frontend(&mut frontend, true, &mut HashMap::new())
                .unwrap();
            if id == 2 {
                daemon
                    .input(
                        id,
                        &mut frontend,
                        StreamRequest::pane(
                            1,
                            StreamCommand::Subscribe {
                                window_visible: true,
                                panes: HashSet::new(),
                            },
                        ),
                    )
                    .unwrap();
                assert!(frontend.view(1).is_some());
                assert_eq!(frontend.retained_screens(), 0);
            } else if id == 3 {
                assert!(frontend.view(1).is_none());
                assert_eq!(frontend.retained_screens(), 0);
            } else {
                assert!(frontend.retained_screens() > 0);
            }
            daemon
                .input(
                    id,
                    &mut frontend,
                    StreamRequest::pane(
                        1,
                        StreamCommand::GitSubscribe {
                            panes: HashSet::from([1]),
                        },
                    ),
                )
                .unwrap();
            daemon
                .input(
                    id,
                    &mut frontend,
                    StreamRequest::pane(
                        1,
                        StreamCommand::PasteBegin {
                            size: 100,
                            options: Default::default(),
                        },
                    ),
                )
                .unwrap();
            frontend.pane_error(1, "held".into()).unwrap();
            daemon.frontends.insert(id, frontend);
            peers.push(peer);
        }
        daemon.errors.insert(1, "last".into());
        daemon.close(1);
        for (id, peer) in (1..).zip(&peers) {
            daemon.frontends.get_mut(&id).unwrap().flush().unwrap();
            let mut peer = std::io::BufReader::new(peer);
            let mut errors = Vec::new();
            while errors.len() < 2 {
                if let Packet::PaneError(update) = Packet::read(&mut peer).unwrap() {
                    errors.push(update.error);
                }
            }
            assert_eq!(errors, ["held", "last"]);
        }
        for frontend in daemon.frontends.values() {
            assert!(!frontend.is_visible(1));
            assert!(frontend.view(1).is_none());
            assert!(!frontend.has_git_subscriptions());
            assert_eq!(frontend.retained_screens(), 0);
            assert!(frontend.paste.is_none());
            assert!(frontend.panes.is_empty());
            assert_eq!(frontend.panes.capacity(), 0);
        }
        assert!(daemon.next_update().is_none());
        // A stale queued subscription cannot recreate a closed pane owner.
        let mut frontend = daemon.frontends.remove(&1).unwrap();
        daemon
            .input(
                1,
                &mut frontend,
                StreamRequest::pane(
                    1,
                    StreamCommand::Subscribe {
                        window_visible: true,
                        panes: HashSet::from([1]),
                    },
                ),
            )
            .unwrap();
        assert!(frontend.panes.is_empty());
    }

    #[test]
    fn admission_counts_unattached_streams_and_releases_slots_on_disconnect() {
        let mut daemon = Daemon::empty_for_test();
        let mut peers = Vec::new();
        for _ in 0..resources::MAX_FRONTENDS {
            let (socket, peer) = UnixStream::pair().unwrap();
            assert!(daemon.admit_frontend(socket).unwrap());
            peers.push(peer);
        }
        let (socket, mut rejected) = UnixStream::pair().unwrap();
        assert!(!daemon.admit_frontend(socket).unwrap());
        assert_eq!(rejected.read(&mut [0]).unwrap(), 0);
        let peer = peers.pop().unwrap();
        // Signal EOF even if a parallel test's child still holds the peer socket.
        peer.shutdown(Shutdown::Write).unwrap();
        drop(peer);
        daemon
            .frontends
            .retain(|_, frontend| frontend.requests().is_ok() && frontend.flush().is_ok());
        assert_eq!(daemon.frontends.len(), resources::MAX_FRONTENDS - 1);
        let (socket, _peer) = UnixStream::pair().unwrap();
        assert!(daemon.admit_frontend(socket).unwrap());
    }

    #[test]
    fn cache_pressure_releases_capacity_and_keeps_delta_invalidation_identity() {
        let (mut focused, _peer) = connection();
        let (mut hidden, _other_peer) = connection();
        focused.focused = true;
        for frontend in [&mut focused, &mut hidden] {
            let mut screen = SentScreen {
                cells: Vec::with_capacity(1024),
                source_revision: Some(9),
                generation: 7,
                cache_active: true,
                cached: 10..20,
                ..SentScreen::default()
            };
            screen.cache_bytes = screen.memory_size();
            let engine = crate::engine::Engine::new().unwrap();
            let mut presentation = PanePresentation::new(engine.new_view().unwrap());
            presentation.screen = Some(Box::new(screen));
            presentation.graphics = SentGraphics {
                known: true,
                keys: vec![15],
                ..SentGraphics::default()
            };
            frontend.panes.entry(1).or_default().presentation = Some(Box::new(presentation));
        }
        let limit = focused.retained_screens();
        let mut others = HashMap::from([(2, hidden)]);
        trim_screen_caches(&mut focused, &mut others, limit);
        assert_eq!(focused.retained_screens(), limit);
        let screen = others[&2].panes[&1].screen().unwrap();
        assert_eq!(screen.memory_size(), 0);
        assert_eq!(screen.source_revision, None);
        assert_eq!(screen.generation, 7);
        assert!(screen.cache_active);
        assert_eq!(screen.cached, 10..20);
        let presentation = others[&2].panes[&1].presentation.as_ref().unwrap();
        assert!(presentation.graphics.known);
        assert_eq!(presentation.graphics.keys, [15]);
        trim_screen_caches(&mut focused, &mut others, 0);
        assert_eq!(focused.retained_screens(), 0);
        assert_eq!(focused.panes[&1].screen().unwrap().memory_size(), 0);
    }

    #[test]
    fn clipboard_binary_chunks_preserve_newlines_and_following_commands() {
        let (socket, mut peer) = UnixStream::pair().unwrap();
        socket.set_nonblocking(true).unwrap();
        let mut frontend = Frontend::new(socket, &resources::OutputBudget::default());
        let mut header =
            serde_json::to_vec(&json!({"method":"clipboard-read-data","pane":1,"id":7,"size":6}))
                .unwrap();
        header.push(b'\n');
        peer.write_all(&header).unwrap();
        peer.write_all(b"a\n").unwrap();
        assert!(frontend.requests().unwrap().is_empty());
        assert!(frontend.binary_deadline.is_some());
        peer.write_all(b"\0{}x").unwrap();
        let mut ping = serde_json::to_vec(&json!({"method":"ping"})).unwrap();
        ping.push(b'\n');
        peer.write_all(&ping).unwrap();
        let requests = frontend.requests().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(
            matches!(&requests[0].command, StreamCommand::ClipboardReadData { id: 7, size: 6, bytes } if bytes == b"a\n\0{}x")
        );
        assert!(matches!(requests[1].command, StreamCommand::Ping));
        assert!(frontend.binary_deadline.is_none());
    }

    #[test]
    fn alternate_scroll_follows_the_active_screen_and_mode_only_updates() {
        let mut daemon = Daemon::empty_for_test();
        daemon.sessions.insert(1, session(1));
        let (mut frontend, peer) = client((80, 24, 8, 16, 640, 384));
        peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut peer = std::io::BufReader::new(peer);
        for (output, alternate) in [
            ("primary", false),
            ("\x1b[?1049h", true),
            ("\x1b[?1007l", false),
            ("\x1b[?1007h", true),
            ("\x1b[?47l", false),
            ("\x1b[?1047h", true),
            ("\x1b[?1007l\x1b[?1047l\x1b[?47h", false),
            ("\x1bc\x1b[?47h", true),
        ] {
            let (changed, _) = daemon.sessions.get_mut(&1).unwrap().feed(output.as_bytes());
            frontend.panes.get_mut(&1).unwrap().terminal_changed = changed;
            daemon
                .update_frontend(&mut frontend, false, &mut HashMap::new())
                .unwrap();
            let pane = Packet::read(&mut peer).unwrap().into_pane().unwrap();
            assert_eq!(pane.header.meta.modes[2], alternate, "{output:?}");
        }
    }

    #[test]
    fn same_count_query_changes_send_new_highlights_without_terminal_output() {
        let mut daemon = Daemon::empty_for_test();
        let mut session = session(1);
        session.feed(b"one two one two");
        daemon.sessions.insert(1, session);
        let (mut frontend, peer) = client((80, 24, 8, 16, 640, 384));
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut peer = std::io::BufReader::new(peer);
        for (query, start) in [("one", 0), ("two", 4)] {
            daemon
                .input(
                    1,
                    &mut frontend,
                    StreamRequest::pane(
                        1,
                        StreamCommand::Find {
                            query: query.into(),
                        },
                    ),
                )
                .unwrap();
            daemon
                .update_frontend(&mut frontend, false, &mut HashMap::new())
                .unwrap();
            let state = Packet::read(&mut peer)
                .unwrap()
                .into_pane()
                .unwrap()
                .header
                .find
                .unwrap();
            assert_eq!(state.total, 2);
            assert_eq!(
                state.highlights,
                [(start, start + 3, 2), (start + 8, start + 11, 1)]
            );
        }
    }

    #[test]
    fn same_count_rescans_send_highlights_without_a_viewport_change() {
        let mut daemon = Daemon::empty_for_test();
        let mut session = session(1);
        session.resize((10, 4), (8, 16), (80, 64), None).unwrap();
        session.feed(b"zero\r\nfirst\r\nsecond\r\nthird\r\n         abc");
        daemon.sessions.insert(1, session);
        let (mut frontend, peer) = client((10, 4, 8, 16, 80, 64));
        peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let mut peer = std::io::BufReader::new(peer);
        for command in [
            StreamCommand::ScrollTo { row: 1, serial: 1 },
            StreamCommand::Find {
                query: "abc".into(),
            },
        ] {
            daemon
                .input(1, &mut frontend, StreamRequest::pane(1, command))
                .unwrap();
        }
        daemon
            .update_frontend(&mut frontend, false, &mut HashMap::new())
            .unwrap();
        let first = Packet::read(&mut peer)
            .unwrap()
            .into_pane()
            .unwrap()
            .header
            .find
            .unwrap();
        assert_eq!(first.highlights, [(39, 40, 2)]);
        assert_eq!(first.total, 1);
        assert!(!first.pending);

        // Move the wrapped match wholly below the viewport, preserving the
        // visible cells, cursor, count, and selected ordinal. This scan fits
        // in one batch, so the client never sees an intermediate pending state.
        daemon
            .sessions
            .get_mut(&1)
            .unwrap()
            .feed(b"\x1b[4;1Hzzabc\x1b[4;3H");
        frontend.panes.get_mut(&1).unwrap().terminal_changed = true;
        daemon
            .update_frontend(&mut frontend, false, &mut HashMap::new())
            .unwrap();
        let header = Packet::read(&mut peer).unwrap().into_pane().unwrap().header;
        assert!(header.frame.is_none());
        assert!(header.rows.is_empty());
        let second = header.find.unwrap();
        assert!(second.status() == first.status());
        assert!(second.highlights.is_empty());
    }

    #[test]
    fn search_limit_is_sent_as_an_outcome_and_hidden_views_keep_admission() {
        let mut daemon = Daemon::empty_for_test();
        std::rc::Rc::get_mut(&mut daemon.view_resources)
            .unwrap()
            .search = crate::search::SearchBudget::new(32 * 1024);
        let mut session = session(1);
        session.feed(&vec![b'a'; 16000]);
        daemon.sessions.insert(1, session);
        let (mut frontend, _peer) = client((80, 24, 8, 16, 640, 384));
        daemon
            .input(
                1,
                &mut frontend,
                StreamRequest::pane(1, StreamCommand::Find { query: "a".into() }),
            )
            .unwrap();
        for _ in 0..10 {
            daemon
                .update_frontend(&mut frontend, false, &mut HashMap::new())
                .unwrap();
            if !frontend.panes[&1].find_pending() {
                break;
            }
        }
        assert!(
            frontend.panes[&1]
                .presentation
                .as_ref()
                .unwrap()
                .find
                .as_ref()
                .unwrap()
                .resource_limited
        );
        assert_eq!(daemon.view_resources.search.used(), 0);
        frontend.panes.get_mut(&1).unwrap().set_visible(false);
        assert_eq!(daemon.view_resources.count(), 1);
        frontend.close_pane(1);
        assert_eq!(daemon.view_resources.count(), 0);
        assert_eq!(daemon.view_resources.native_reserved(), 0);
    }

    #[test]
    fn completed_static_images_survive_an_unfinished_replacement() {
        let mut session = session(1);
        session.resize((12, 4), (8, 16), (96, 64), None).unwrap();
        let mut view = session.new_view().unwrap();
        let mut draw = |output: &[u8]| {
            session.feed(output);
            session
                .with_view(&mut view, |active| {
                    active.snapshot().unwrap();
                    let layout = active.graphics().0.unwrap();
                    let pixels: Vec<_> = layout
                        .images
                        .iter()
                        .map(|source| active.graphics_image(*source).unwrap())
                        .collect();
                    (layout, pixels)
                })
                .unwrap()
        };
        let (initial, pixels) = draw(b"\x1b_Ga=T,i=1,f=24,s=1,v=1,c=1,r=1,C=1,q=2;/wAA\x1b\\");
        let mut graphics = SentGraphics::default();
        let baseline = graphics.update(Some(&initial), None, true).unwrap();
        assert!(baseline.replace && baseline.placements.is_empty());
        let first_image = graphics
            .update(Some(&initial), Some(&pixels), true)
            .unwrap();
        assert!(first_image.replace && first_image.placements.len() == 1);
        let (offered, pixels) = draw(
            concat!(
                "\x1b_Ga=d,d=I,i=1,q=2;\x1b\\",
                "\x1b[1;1H\x1b_Ga=T,i=2,f=24,s=1,v=1,c=1,r=1,C=1,q=2;AP8A\x1b\\",
                "\x1b[1;3H\x1b_Ga=T,i=3,f=24,s=1,v=1,c=1,r=1,C=1,q=2;AAD/\x1b\\",
            )
            .as_bytes(),
        );
        let cleared = graphics.update(Some(&offered), None, true).unwrap();
        assert!(cleared.placements.is_empty());
        graphics.offered = Some(offered);
        let (latest, _) = draw(b"\x1b[1;5H\x1b_Ga=T,i=3,f=24,s=1,v=1,c=2,r=1,C=1,q=2;/wAA\x1b\\");
        let update = graphics.update(Some(&latest), Some(&pixels), true).unwrap();
        assert_eq!(update.placements.len(), 1);
        assert_eq!(update.placements[0].cell, [0, 0]);
        assert_eq!(update.images.len(), 1);
        assert_eq!(update.images[0].pixels, [0, 255, 0]);
        assert!(graphics.incomplete);

        let (old, pixels) = draw(b"\x1bc\x1b_Ga=T,i=1,f=24,s=1,v=1,c=1,r=1,C=1,q=2;/wAA\x1b\\");
        let (new, _) = draw(b"\x1b_Ga=T,i=1,f=24,s=1,v=1,c=1,r=1,C=1,q=2;AAD/\x1b\\");
        assert!(old.same_placement_geometry(&new));
        let (other, _) = draw(b"\x1bc\x1b_Ga=T,i=2,f=24,s=1,v=1,c=1,r=1,C=1,q=2;AAD/\x1b\\");
        assert!(!old.same_placement_geometry(&other));
        let mut repeated = SentGraphics {
            known: true,
            offered: Some(old),
            ..Default::default()
        };
        assert!(repeated.update(Some(&new), Some(&pixels), false).is_none());
        assert!(repeated.incomplete);
    }

    #[test]
    fn viewport_updates_continue_while_image_credit_is_paused() {
        use gmux_protocol::graphics::PixelFormat;

        let mut daemon = Daemon::empty_for_test();
        daemon.sessions.insert(1, session(1));
        let (mut frontend, mut peer) = connection();
        peer.set_nonblocking(true).unwrap();
        frontend.attached = true;
        frontend.state_revision = Some(daemon.revision);
        frontend.panes.entry(1).or_default().set_visible(true);
        frontend
            .output
            .start_images(
                1,
                vec![Arc::new(Image {
                    key: 1,
                    width: 512,
                    height: 512,
                    format: PixelFormat::Rgba,
                    pixels: vec![255; 512 * 512 * 4],
                })],
            )
            .unwrap();
        let wake = gmux_platform::unix::ipc::Wake::new().unwrap();
        let mut git = crate::branch::Service::new(wake);
        git.sync(HashMap::from([(1, PathBuf::from("/tmp"))]));
        frontend.git_revision = Some(git.revision());
        let pane = frontend.panes.get_mut(&1).unwrap();
        pane.git_subscribed = true;
        pane.git_sent = git.metadata(1).map(Box::new);
        let directory = PathBuf::from("/var/tmp");
        git.sync(HashMap::from([(1, directory.clone())]));
        daemon.git = Some(git);

        daemon.frontends.insert(1, frontend);
        daemon.sessions.get_mut(&1).unwrap().feed(b"echo");
        daemon.changed.insert(1);
        daemon.updates(false);
        let pane = &daemon.frontends[&1].panes[&1];
        assert!(daemon.frontends[&1].output.images_pending());
        assert!(!pane.terminal_changed);
        assert_eq!(pane.git_sent.as_ref().unwrap().directory, directory);
        assert!(
            pane.screen()
                .unwrap()
                .cells
                .iter()
                .any(|cell| cell.text() == "e")
        );
        assert!(daemon.next_update().is_none());
        assert_eq!(daemon.snapshots, 1);

        let deadline = Instant::now() + Duration::from_secs(5);
        let frontend = daemon.frontends.get_mut(&1).unwrap();
        frontend.output.accept_images(1).unwrap();
        let mut bytes = [0; 64 * 1024];
        let mut through = 0;
        while frontend.output.ready_pane().is_none() {
            assert!(Instant::now() < deadline);
            while peer.read(&mut bytes).is_ok_and(|len| len != 0) {}
            frontend.flush().unwrap();
            if !frontend.output.writable() && frontend.output.ready_pane().is_none() {
                through += transport::IMAGE_WINDOW;
                frontend.output.acknowledge_images(through).unwrap();
            }
        }
        frontend.next_frame = Instant::now();
        assert!(daemon.next_update().is_some());
        daemon.updates(false);
        assert!(!daemon.frontends[&1].output.images_pending());
        assert!(!daemon.frontends[&1].panes[&1].terminal_changed);
    }

    #[test]
    fn a_write_closed_frontend_finishes_accepted_images_without_starting_another_offer() {
        let mut daemon = Daemon::empty_for_test();
        let (mut frontend, mut peer) = connection();
        frontend.graphics = true;
        frontend.attached = true;
        for id in 1..=2 {
            let mut session = session(id);
            session.resize((12, 4), (8, 16), (96, 64), None).unwrap();
            session.feed(b"\x1b_Ga=T,i=1,f=24,s=1,v=1,c=1,r=1,C=1,q=2;/wAA\x1b\\");
            daemon.sessions.insert(id, session);
            frontend.panes.entry(id).or_default().set_visible(true);
        }

        let mut notifications = HashMap::new();
        daemon
            .update_frontend(&mut frontend, false, &mut notifications)
            .unwrap();
        assert_eq!(frontend.output.image_pane(), Some(1));
        assert!(frontend.panes[&2].waiting_for_graphics);
        frontend.flush().unwrap();
        frontend.output.accept_images(1).unwrap();

        peer.shutdown(std::net::Shutdown::Write).unwrap();
        assert!(frontend.requests().unwrap().is_empty());
        frontend.flush().unwrap();
        assert_eq!(frontend.output.ready_pane(), Some(1));
        daemon.sessions.get_mut(&2).unwrap().feed(b"still visible");
        frontend.panes.get_mut(&2).unwrap().terminal_changed = true;
        let drained = daemon
            .update_frontend(&mut frontend, false, &mut notifications)
            .unwrap_err();
        assert_eq!(drained.to_string(), "Frontend drained");
        assert!(frontend.output.is_empty());
        let other = &frontend.panes[&2];
        assert!(!other.waiting_for_graphics);
        assert!(
            other
                .presentation
                .as_ref()
                .unwrap()
                .graphics
                .offered
                .is_none()
        );
        drop(frontend);

        let mut bytes = Vec::new();
        peer.read_to_end(&mut bytes).unwrap();
        let mut wire = bytes.as_slice();
        let mut committed = false;
        let mut text_delivered = false;
        while !wire.is_empty() {
            if let Packet::Pane(update) = Packet::read(&mut wire).unwrap() {
                committed |= update.header.meta.id == 1
                    && update
                        .header
                        .graphics
                        .is_some_and(|graphics| graphics.images.len() == 1);
                text_delivered |= update.header.meta.id == 2
                    && update.cells.iter().any(|cell| cell.text() == "v");
            }
        }
        assert!(committed && text_delivered);
    }

    #[test]
    fn a_waiting_image_viewport_shares_the_stream_with_text_updates() {
        let mut daemon = Daemon::empty_for_test();
        let (mut frontend, _peer) = connection();
        frontend.graphics = true;
        frontend.attached = true;
        for id in 1..=3 {
            let mut session = session(id);
            session.resize((12, 4), (8, 16), (96, 64), None).unwrap();
            if id <= 2 {
                session.feed(b"\x1b_Ga=T,i=1,f=24,s=1,v=1,c=1,r=1,C=1,q=2;/wAA\x1b\\");
                if id == 2 {
                    session.feed(b"\x1b[1;3H\x1b_Ga=T,i=2,f=24,s=1,v=1,c=1,r=1,C=1,q=2;AP8A\x1b\\");
                }
            } else {
                session.feed(b"text viewport");
            }
            daemon.sessions.insert(id, session);
            let pane = frontend.panes.entry(id).or_default();
            pane.size = Some((12, 4, 8, 16, 96, 64));
            pane.set_visible(true);
        }
        let mut notifications = HashMap::new();
        daemon
            .update_frontend(&mut frontend, false, &mut notifications)
            .unwrap();
        assert!(frontend.output.images_pending());
        assert!(frontend.panes[&2].waiting_for_graphics);
        assert!(frontend.panes[&2].screen().is_some());
        assert!(frontend.panes[&3].screen().is_some());

        frontend
            .pane_error(2, "metadata-only error".into())
            .unwrap();
        daemon
            .update_frontend(&mut frontend, false, &mut notifications)
            .unwrap();
        assert!(frontend.panes[&2].waiting_for_graphics);

        frontend.output.accept_images(1).unwrap();
        frontend.flush().unwrap();
        assert_eq!(frontend.output.ready_pane(), Some(1));
        daemon
            .update_frontend(&mut frontend, false, &mut notifications)
            .unwrap();
        assert!(!frontend.output.images_pending());

        daemon
            .view_resources
            .set_graphics_hold_bytes(crate::engine::MAX_GRAPHICS_HOLD_BYTES);
        let held = daemon.sessions.get_mut(&2).unwrap();
        held.feed(b"\x1b_Ga=d,d=I,i=1,q=2;\x1b\\\x1b[?2026h");
        assert!(held.held_graphics());
        frontend.panes.get_mut(&2).unwrap().terminal_changed = true;
        daemon
            .update_frontend(&mut frontend, false, &mut notifications)
            .unwrap();
        assert!(!frontend.output.images_pending());
        assert!(!frontend.pane_pending(2, &frontend.panes[&2]));

        daemon.view_resources.set_graphics_hold_bytes(0);
        daemon.sessions.get_mut(&2).unwrap().feed(b"\x1b[?2026l");
        frontend.panes.get_mut(&2).unwrap().terminal_changed = true;
        daemon
            .update_frontend(&mut frontend, false, &mut notifications)
            .unwrap();
        assert!(frontend.output.images_pending());
        assert!(frontend.panes[&2].waiting_for_graphics);
        frontend.flush().unwrap();
        frontend.output.accept_images(2).unwrap();
        frontend.flush().unwrap();
        assert_eq!(frontend.output.ready_pane(), Some(2));
        let ready = frontend.output.ready_images(2).unwrap();
        assert_eq!(ready.len(), 1);
        let layout = frontend.panes[&2]
            .presentation
            .as_ref()
            .unwrap()
            .graphics
            .snapshot
            .as_ref()
            .unwrap()
            .upgrade()
            .unwrap();
        let [remaining] = &*layout.images else {
            panic!("Expected the remaining image");
        };
        assert_eq!(layout.placements[0].cell, [2, 0]);
        assert_eq!(ready[0].key, remaining.key);
        drop(ready);
        daemon
            .update_frontend(&mut frontend, false, &mut notifications)
            .unwrap();
        assert!(!frontend.panes[&2].waiting_for_graphics);
        assert!(!frontend.output.images_pending());
    }

    #[test]
    fn a_blocked_stream_skips_to_the_latest_frame() {
        let mut daemon = Daemon::empty_for_test();
        daemon.sessions.insert(1, session(1));
        let (mut frontend, mut peer) = connection();
        peer.set_nonblocking(true).unwrap();
        frontend.attached = true;
        frontend.state_revision = Some(daemon.revision);
        frontend.panes.entry(1).or_default().set_visible(true);
        let backlog = vec![0; 1024 * 1024];
        frontend.queue_encoded(&backlog).unwrap();
        frontend.flush().unwrap();
        daemon.frontends.insert(1, frontend);

        for text in ["\x1b[Hfirst", "\x1b[Hfinal"] {
            daemon.sessions.get_mut(&1).unwrap().feed(text.as_bytes());
            daemon.changed.insert(1);
            daemon.updates(false);
            assert_eq!(daemon.snapshots, 0);
            assert!(daemon.next_update().is_none(), "Only writability can help");
        }
        // Alerts are events. More than the pending queue holds must all arrive.
        let alerts: Vec<_> = (0..=transport::MAX_NOTIFICATIONS)
            .map(|index| Notification::new("Job", format!("{index}")))
            .collect();
        for alert in &alerts {
            daemon.queue_notifications(1, [alert.clone()]);
            assert!(daemon.next_update().is_some());
            daemon.updates(false);
        }
        assert_eq!(daemon.snapshots, 0);
        assert!(daemon.next_update().is_none());

        // So are errors. The latest waits for the frame, the others go first.
        let errors = ["one", "two", "three"];
        for batch in [&errors[..2], &errors[2..]] {
            for error in batch {
                daemon.errors.insert(1, (*error).into());
            }
            // A condition that repeats is reported once.
            for _ in 0..2 {
                daemon.errors.insert(1, batch[batch.len() - 1].into());
                assert!(daemon.next_update().is_some());
                daemon.updates(false);
            }
        }
        assert_eq!(daemon.snapshots, 0);
        assert!(daemon.next_update().is_none());

        // A stalled client leaves alerts to one that can show them, even while
        // that one waits for its next frame.
        let (mut responsive, responsive_peer) = connection();
        responsive.attached = true;
        responsive.state_revision = Some(daemon.revision);
        responsive.next_frame = Instant::now() + Duration::from_secs(60);
        daemon.frontends.insert(2, responsive);
        daemon.queue_notifications(1, [Notification::new("Job", "responsive")]);
        daemon.updates(false);
        assert_eq!(daemon.notifications.len(), 1);
        daemon.frontends.get_mut(&2).unwrap().next_frame = Instant::now();
        daemon.updates(false);
        let update = Packet::read(&mut std::io::BufReader::new(responsive_peer))
            .unwrap()
            .into_pane()
            .unwrap();
        assert_eq!(
            update.header.notifications,
            [Notification::new("Job", "responsive")]
        );
        // The focused client keeps its alerts while it catches up.
        daemon.frontends.get_mut(&1).unwrap().focused = true;
        let focused = Notification::new("Job", "focused");
        daemon.queue_notifications(1, [focused.clone()]);
        daemon.frontends.get_mut(&2).unwrap().next_frame = Instant::now();
        daemon.updates(false);
        daemon.frontends.remove(&2);

        let mut received = Vec::new();
        let mut buffer = vec![0; 64 * 1024];
        let mut drain = |daemon: &mut Daemon| {
            let frontend = daemon.frontends.get_mut(&1).unwrap();
            loop {
                frontend.flush().unwrap();
                while let Ok(count) = peer.read(&mut buffer) {
                    received.extend_from_slice(&buffer[..count]);
                }
                if frontend.output.is_empty() {
                    break;
                }
            }
            std::mem::take(&mut received)
        };
        let sent = drain(&mut daemon);
        let (first, mut rest) = sent.split_at(backlog.len());
        assert_eq!(first, backlog);
        let mut received_alerts = Vec::new();
        let mut received_errors = Vec::new();
        while !rest.is_empty() {
            match Packet::read(&mut rest).unwrap() {
                Packet::PaneNotifications(update) => received_alerts.extend(update.messages),
                Packet::PaneError(update) => received_errors.push(update.error),
                _ => panic!("Expected only events"),
            }
        }
        assert!(
            received_alerts
                .into_iter()
                .eq(alerts.into_iter().chain([focused]))
        );
        assert_eq!(received_errors, errors[..2]);
        daemon.updates(false);
        assert_eq!(daemon.snapshots, 1);
        let frames = drain(&mut daemon);
        let mut frames = frames.as_slice();
        let Packet::Pane(update) = Packet::read(&mut frames).unwrap() else {
            panic!("Expected a viewport")
        };
        assert_eq!(update.cells[0].text(), "f");
        assert_eq!(update.cells[1].text(), "i");
        assert_eq!(update.cells[2].text(), "n");
        assert_eq!(update.header.error.as_deref(), Some(errors[2]));
        assert!(frames.is_empty());
    }

    #[test]
    fn attachment_reports_the_state_before_other_events() {
        let mut daemon = Daemon::empty_for_test();
        daemon.sessions.insert(1, session(1));
        let (mut frontend, peer) = connection();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut peer = std::io::BufReader::new(peer);
        let attach = StreamRequest::connection(StreamCommand::Attach {
            version: transport::VERSION,
            daemon: daemon.id,
            remote: false,
            graphics: false,
        });
        daemon.input(1, &mut frontend, attach).unwrap();
        for error in ["first", "second"] {
            frontend.pane_error(1, error.into()).unwrap();
        }
        frontend.flush().unwrap();
        daemon.frontends.insert(1, frontend);
        daemon.updates(false);
        let mut next = || Packet::read(&mut peer).unwrap();
        assert!(matches!(next(), Packet::Execution(_)));
        assert!(matches!(next(), Packet::PaneError(update) if update.error == "first"));
        // The state is not repeated, and every pane still reports its metadata.
        let update = next().into_pane().unwrap();
        assert_eq!(update.header.error.as_deref(), Some("second"));
        assert_eq!(update.header.meta.id, 1);
    }

    #[test]
    fn a_write_closed_stream_sends_its_last_results_before_closing() {
        let mut daemon = Daemon::empty_for_test();
        daemon.sessions.insert(1, session(1));
        let (mut frontend, mut peer) = connection();
        frontend.attached = true;
        frontend.state_revision = Some(daemon.revision);
        let backlog = vec![0; 1024 * 1024];
        frontend.queue_encoded(&backlog).unwrap();
        frontend.flush().unwrap();
        peer.shutdown(Shutdown::Write).unwrap();
        assert!(frontend.requests().unwrap().is_empty());
        frontend.pane_error(1, "rejected".into()).unwrap();
        daemon.frontends.insert(1, frontend);

        let reader = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            peer.read_to_end(&mut bytes).unwrap();
            bytes
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !daemon.frontends.is_empty() {
            assert!(Instant::now() < deadline, "Stream stayed open");
            // Continuous output must not postpone closing.
            daemon.changed.insert(1);
            daemon.updates(false);
        }
        let bytes = reader.join().unwrap();
        let mut frames = &bytes[backlog.len()..];
        let update = Packet::read(&mut frames).unwrap().into_pane().unwrap();
        assert_eq!(update.header.error.as_deref(), Some("rejected"));
        assert!(frames.is_empty());
    }

    #[test]
    fn history_waits_while_a_view_follows_output() {
        let mut daemon = Daemon::empty_for_test();
        let mut session = session(1);
        session.feed("line\r\n".repeat(200).as_bytes());
        daemon.sessions.insert(1, session);
        let (mut frontend, peer) = connection();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut peer = std::io::BufReader::new(peer);
        frontend.attached = true;
        frontend.state_revision = Some(daemon.revision);
        frontend.panes.entry(1).or_default().set_visible(true);
        daemon.frontends.insert(1, frontend);
        let mut update = |daemon: &mut Daemon| {
            daemon.frontends.get_mut(&1).unwrap().next_frame = Instant::now();
            daemon.updates(false);
            let Packet::Pane(update) = Packet::read(&mut peer).unwrap() else {
                panic!("Expected a viewport")
            };
            update
        };
        for _ in 0..2 {
            daemon.sessions.get_mut(&1).unwrap().feed(b"more\r\n");
            daemon.changed.insert(1);
            assert!(update(&mut daemon).header.cache.is_none());
        }
        // The pending deadline survives and supplies history after a pause.
        let pane = daemon.frontends.get_mut(&1).unwrap().panes.get_mut(&1);
        let presentation = pane.unwrap().presentation.as_mut().unwrap();
        let prefetch_at = &mut presentation.screen.as_mut().unwrap().prefetch_at;
        assert!(prefetch_at.is_some());
        *prefetch_at = Some(Instant::now());
        let settled = update(&mut daemon).header;
        let cache = settled.cache.unwrap();
        assert_eq!(
            cache.start + cache.row_flags.len() as u64,
            settled.frame.unwrap().scrollback.offset,
            "The viewport itself is not history"
        );
        // Later output adds only its own rows to the history already sent.
        daemon.sessions.get_mut(&1).unwrap().feed(b"more\r\n");
        daemon.changed.insert(1);
        assert!(update(&mut daemon).header.cache.is_none());
        let pane = daemon.frontends.get_mut(&1).unwrap().panes.get_mut(&1);
        let presentation = pane.unwrap().presentation.as_mut().unwrap();
        presentation.screen.as_mut().unwrap().prefetch_at = Some(Instant::now());
        let settled = update(&mut daemon).header;
        assert_eq!(settled.cache.unwrap().row_flags.len(), 1);
        // Echo changes only rows that arrive with the viewport.
        daemon.sessions.get_mut(&1).unwrap().feed(b"$");
        daemon.changed.insert(1);
        assert!(update(&mut daemon).header.cache.is_none());
        let screen = daemon.frontends[&1].panes[&1].screen().unwrap();
        assert!(screen.prefetch_at.is_none());

        // Identical redraws drop live rows from the client's cache without a
        // frame. A frame after the pause lets the client store them again.
        daemon.sessions.get_mut(&1).unwrap().feed(b"\x08$");
        daemon.changed.insert(1);
        let redraw = update(&mut daemon).header;
        assert!(redraw.frame.is_none() && redraw.cache_valid_before.is_some());
        let pane = daemon.frontends.get_mut(&1).unwrap().panes.get_mut(&1);
        let presentation = pane.unwrap().presentation.as_mut().unwrap();
        let prefetch_at = &mut presentation.screen.as_mut().unwrap().prefetch_at;
        assert!(prefetch_at.is_some());
        *prefetch_at = Some(Instant::now());
        let restored = update(&mut daemon).header;
        assert!(restored.frame.is_some() && restored.rows.is_empty() && restored.cache.is_none());
    }

    fn remote_connection() -> (Frontend, std::net::TcpStream) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let peer = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (socket, _) = listener.accept().unwrap();
        socket.set_nonblocking(true).unwrap();
        gmux_platform::unix::network::limit_unsent_output(&socket).unwrap();
        let frontend = Frontend::new(
            super::super::connection::Socket::Remote(Box::new(
                super::super::connection::Remote::new(
                    super::super::network::Connection::for_test(socket),
                    Vec::new(),
                ),
            )),
            &resources::OutputBudget::default(),
        );
        (frontend, peer)
    }

    #[test]
    fn a_stalled_connection_is_backlogged_after_its_queue_empties() {
        let (mut frontend, _peer) = remote_connection();
        let mut noise = 1u32;
        while !frontend.socket.output_pending() {
            assert!(!frontend.backlogged());
            let record: Vec<_> = (0..16 * 1024)
                .map(|_| {
                    noise ^= noise << 13;
                    noise ^= noise >> 17;
                    noise ^= noise << 5;
                    noise as u8
                })
                .collect();
            frontend.queue_encoded(&record).unwrap();
            frontend.flush().unwrap();
        }
        assert!(frontend.output.is_empty());
        assert!(frontend.backlogged(), "Its caches are evicted first");
    }

    #[test]
    fn frames_advance_while_image_pixels_fill_a_connection() {
        let (mut frontend, _peer) = remote_connection();
        let mut daemon = Daemon::empty_for_test();
        daemon.sessions.insert(1, session(1));
        frontend.attached = true;
        frontend.state_revision = Some(daemon.revision);
        frontend.panes.entry(1).or_default().set_visible(true);
        // Noise fills the socket buffers despite compression.
        let mut noise = 1u32;
        let pixels = (0..4 * 2048 * 1024)
            .map(|_| {
                noise ^= noise << 13;
                noise ^= noise >> 17;
                noise ^= noise << 5;
                noise as u8
            })
            .collect();
        let image = gmux_protocol::graphics::Image {
            key: 1,
            width: 2048,
            height: 1024,
            format: gmux_protocol::graphics::PixelFormat::Rgba,
            pixels,
        };
        frontend
            .output
            .start_images(2, vec![Arc::new(image)])
            .unwrap();
        frontend.flush().unwrap();
        frontend.output.accept_images(1).unwrap();
        // The peer never acknowledges chunks, so lift their window.
        frontend.output.finish_input();
        daemon.frontends.insert(1, frontend);

        // The peer reads nothing, so pixels soon fill the socket.
        while !daemon.frontends[&1].socket.output_pending() {
            daemon.frontends.get_mut(&1).unwrap().flush().unwrap();
        }
        assert!(daemon.frontends[&1].output.pixels_pending());
        daemon.sessions.get_mut(&1).unwrap().feed(b"latest");
        daemon.changed.insert(1);
        assert!(daemon.next_update().is_some());
        daemon.updates(false);
        assert_eq!(daemon.snapshots, 1);
    }

    #[test]
    fn metadata_dirty_ids_survive_a_skipped_frontend_deadline() {
        // Exercise the fan-out and due filter without PTYs, snapshots or sleeps.
        // Actual progress values/expiry delivery are covered by the stream smoke.
        let mut daemon = Daemon::empty_for_test();
        daemon.metadata_changed.insert(1);
        let (mut fast, _fast_peer) = connection();
        let (mut slow, _slow_peer) = connection();
        fast.attached = true;
        slow.attached = true;
        fast.state_revision = Some(0);
        slow.state_revision = Some(0);
        slow.next_frame = Instant::now() + Duration::from_secs(60);
        let slow_deadline = slow.next_frame;
        daemon.frontends = HashMap::from([(1, fast), (2, slow)]);
        daemon.updates(false);
        assert!(daemon.metadata_changed.is_empty());
        assert!(
            !daemon.frontends[&1]
                .panes
                .values()
                .any(|p| p.metadata_changed)
        );
        assert!(daemon.frontends[&2].panes[&1].metadata_changed);
        assert_eq!(daemon.next_update(), Some(slow_deadline));
        // Another connection's pass must not drain the slower pending value.
        daemon.updates(false);
        assert!(daemon.frontends[&2].panes[&1].metadata_changed);
        daemon.frontends.get_mut(&2).unwrap().next_frame = Instant::now();
        daemon.updates(false);
        assert!(
            !daemon.frontends[&2]
                .panes
                .values()
                .any(|p| p.metadata_changed)
        );
        assert!(daemon.next_update().is_none());
        daemon
            .frontends
            .get_mut(&2)
            .unwrap()
            .panes
            .entry(1)
            .or_default()
            .metadata_changed = true;
        daemon.close(1);
        assert!(
            !daemon.frontends[&2]
                .panes
                .values()
                .any(|p| p.metadata_changed)
        );
        assert_eq!((daemon.snapshots, daemon.sent_rows), (0, 0));
    }

    fn client(size: TerminalSize) -> (Frontend, UnixStream) {
        let (socket, peer) = UnixStream::pair().unwrap();
        let mut frontend = Frontend::new(socket, &resources::OutputBudget::default());
        frontend.attached = true;
        let pane = frontend.panes.entry(1).or_default();
        pane.visible = true;
        pane.size = Some(size);
        (frontend, peer)
    }

    #[test]
    fn rich_clipboard_queue_preserves_offers_and_clear_then_closes_on_overflow() {
        use gmux_protocol::clipboard::{Content, Destination, Write};
        let (mut frontend, _peer) = client((80, 24, 8, 16, 640, 384));
        let offer = |character: char| {
            let text = character.to_string().repeat(transport::MAX_PASTE);
            let html = Some(format!("<div>{text}</div>"));
            Write {
                destination: Destination::Clipboard,
                content: Some(Content { text, html }.into()),
            }
        };
        for character in ['a', 'b', 'c', 'd', 'e', 'f', 'g'] {
            frontend.queue_clipboard(offer(character)).unwrap();
        }
        frontend
            .queue_clipboard(Write {
                destination: Destination::Clipboard,
                content: None,
            })
            .unwrap();
        let storage = frontend.output.inspect();
        let mut reader = storage.bytes.as_slice();
        for character in ['a', 'b', 'c', 'd', 'e', 'f', 'g'] {
            let packet = Packet::read(&mut reader).unwrap();
            let Packet::Clipboard(write) = packet else {
                panic!("expected clipboard");
            };
            let content = write.content.unwrap();
            let text = content.plain_text().unwrap();
            assert!(text.chars().all(|c| c == character));
            assert_eq!(
                content.get("text/html").unwrap(),
                format!("<div>{text}</div>").as_bytes()
            );
        }
        assert!(
            matches!(Packet::read(&mut reader).unwrap(), Packet::Clipboard(write) if write.content.is_none())
        );
        assert!(reader.is_empty());
        drop(storage);
        assert!(frontend.queue_clipboard(offer('h')).is_err());
        assert!(frontend.output.closed());
        assert_eq!(frontend.retained_output(), 0);
    }

    #[test]
    fn a_read_is_rejected_when_an_earlier_write_detached_its_recipient() {
        use gmux_protocol::clipboard::{Destination, Offer, Write};
        let mut daemon = Daemon::empty_for_test();
        let mut session = session(1);
        session.set_read_enabled(true);
        session.feed(b"\x1b]52;c;?\x07");
        let request = session.take_read_request().unwrap();
        daemon.sessions.insert(1, session);
        let (mut frontend, _peer) = client((80, 24, 8, 16, 640, 384));
        frontend.attached = true;
        frontend.clipboard_reads = true;
        daemon.frontends.insert(1, frontend);
        let recipient = daemon.read_recipient(1);
        assert_eq!(recipient, Some(1));
        // An empty offer fails to encode, which detaches like a full queue.
        daemon.deliver_clipboard(
            1,
            vec![Write {
                destination: Destination::Clipboard,
                content: Some(Offer(vec![])),
            }],
        );
        assert!(daemon.frontends.is_empty());
        daemon.admit_read(1, recipient, request);
        assert_eq!(daemon.sessions[&1].read_pending(), 0);
    }

    #[test]
    fn size_selection_prefers_focus_then_connection_order_including_the_current_client() {
        let first_size = (50, 12, 8, 16, 400, 192);
        let second_size = (70, 20, 10, 20, 700, 400);
        let (first, _first_peer) = client(first_size);
        let (mut second, _second_peer) = client(second_size);
        assert_eq!(
            requested_size(1, [(2, &second), (1, &first)].into_iter()),
            Some(first_size)
        );
        second.last_focus = 1;
        let stored = HashMap::from([(1, first)]);
        assert_eq!(
            requested_size(
                1,
                stored
                    .iter()
                    .map(|(&id, client)| (id, client))
                    .chain(Some((2, &second)))
            ),
            Some(second_size)
        );
        second.panes.get_mut(&1).unwrap().set_visible(false);
        assert_eq!(
            requested_size(
                1,
                stored
                    .iter()
                    .map(|(&id, client)| (id, client))
                    .chain(Some((2, &second)))
            ),
            Some(first_size)
        );
    }

    #[test]
    fn size_selection_skips_unsized_hidden_and_unattached_clients() {
        let size = (70, 20, 10, 20, 700, 400);
        let (mut focused, _focused_peer) = client(size);
        focused.last_focus = 1;
        focused.panes.get_mut(&1).unwrap().size = None;
        let (mut fallback, _fallback_peer) = client(size);
        assert_eq!(
            requested_size(1, [(1, &focused), (2, &fallback)].into_iter()),
            Some(size)
        );
        fallback.panes.get_mut(&1).unwrap().set_visible(false);
        assert_eq!(
            requested_size(1, [(1, &focused), (2, &fallback)].into_iter()),
            None
        );
        fallback.panes.get_mut(&1).unwrap().set_visible(true);
        fallback.attached = false;
        assert_eq!(
            requested_size(1, [(1, &focused), (2, &fallback)].into_iter()),
            None
        );
        assert_eq!(
            requested_size(2, [(1, &focused), (2, &fallback)].into_iter()),
            None
        );
    }

    fn connection() -> (Frontend, UnixStream) {
        let (socket, writer) = UnixStream::pair().unwrap();
        socket.set_nonblocking(true).unwrap();
        (
            Frontend::new(socket, &resources::OutputBudget::default()),
            writer,
        )
    }

    #[test]
    fn request_limit_preserves_order_and_buffered_work_without_socket_readiness() {
        let (mut frontend, mut writer) = connection();
        let count = MAX_REQUESTS_PER_VISIT * 3 + 1;
        let mut wire = Vec::new();
        for serial in 0..count {
            writeln!(
                wire,
                r#"{{"method":"scroll-to","row":0,"serial":{serial}}}"#
            )
            .unwrap();
        }
        writer.write_all(&wire).unwrap();
        let first = frontend.requests().unwrap();
        assert_eq!(first.len(), MAX_REQUESTS_PER_VISIT);
        assert!(frontend.input_pending());
        let mut fd = libc::pollfd {
            fd: frontend.socket.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut fd, 1, 0) }, 0);
        let mut received = first;
        while frontend.input_pending() {
            let batch = frontend.requests().unwrap();
            assert!(batch.len() <= MAX_REQUESTS_PER_VISIT);
            received.extend(batch);
        }
        assert_eq!(received.len(), count);
        for (serial, request) in received.into_iter().enumerate() {
            assert!(
                matches!(request.command, StreamCommand::ScrollTo { serial: n, .. } if n == serial as u64)
            );
        }
        assert!(frontend.requests().unwrap().is_empty());
        assert!(!frontend.input_pending());
    }

    #[test]
    fn byte_limit_preserves_partial_lines_without_scheduling_an_idle_spin() {
        let (mut frontend, mut writer) = connection();
        writer.write_all(&vec![b' '; READ_CHUNK + 1]).unwrap();
        assert!(frontend.requests().unwrap().is_empty());
        assert_eq!(frontend.input.len(), READ_CHUNK + 1);
        assert!(!frontend.input_pending());
        let sender = std::thread::spawn(move || {
            writer
                .write_all(&vec![b' '; MAX_INPUT_PER_VISIT + 1])
                .unwrap();
            writer
                .write_all(b"{\"method\":\"attach\",\"version\":9,\"daemon\":\"00000000000000000000000000000001\"}\n")
                .unwrap();
            writer
        });
        let mut requests = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while requests.is_empty() {
            assert!(Instant::now() < deadline, "Partial line did not complete");
            let before = frontend.input.len();
            requests = frontend.requests().unwrap();
            if requests.is_empty() {
                assert!(frontend.input.len() - before <= MAX_INPUT_PER_VISIT);
                assert!(!frontend.input_pending());
            }
            std::thread::yield_now();
        }
        let _writer = sender.join().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(matches!(
            requests[0].command,
            StreamCommand::Attach { version: 9, .. }
        ));
        assert_eq!(frontend.input.capacity(), 0);
    }

    #[test]
    fn invalid_lines_also_count_toward_the_request_limit() {
        let (mut frontend, mut writer) = connection();
        writer
            .write_all(&[b'\n'; MAX_REQUESTS_PER_VISIT + 1])
            .unwrap();
        let batch = frontend.requests().unwrap();
        assert_eq!(batch.len(), MAX_REQUESTS_PER_VISIT);
        assert!(
            batch
                .iter()
                .all(|r| matches!(r.command, StreamCommand::Invalid { .. }))
        );
        assert!(frontend.input_pending());
        assert_eq!(frontend.requests().unwrap().len(), 1);
        assert!(!frontend.input_pending());
    }

    #[test]
    fn fragmented_utf8_and_paste_commands_survive_request_and_byte_limits() {
        let (mut frontend, mut writer) = connection();
        writer.write_all(&[b'\n'; MAX_REQUESTS_PER_VISIT]).unwrap();
        writer.write_all(b"{\"method\":\"attach\",\"version\":9,\"daemon\":\"00000000000000000000000000000001\"}\n{\"method\":\"paste-begin\",\"size\":6}\n{\"method\":\"paste-data\",\"text\":\"").unwrap();
        writer.write_all(&[0xc3]).unwrap();
        assert_eq!(frontend.requests().unwrap().len(), MAX_REQUESTS_PER_VISIT);
        let batch = frontend.requests().unwrap();
        assert_eq!(batch.len(), 2);
        assert!(matches!(
            batch[0].command,
            StreamCommand::Attach { version: 9, .. }
        ));
        assert!(matches!(
            batch[1].command,
            StreamCommand::PasteBegin { size: 6, .. }
        ));
        writer.write_all(&[0xa9]).unwrap();
        writer
            .write_all("🙂\"}\n{\"method\":\"paste-end\"}\n".as_bytes())
            .unwrap();
        let batch = frontend.requests().unwrap();
        assert_eq!(batch.len(), 2);
        assert!(matches!(&batch[0].command, StreamCommand::PasteData { text } if text == "é🙂"));
        assert!(matches!(batch[1].command, StreamCommand::PasteEnd));
        assert!(frontend.input.is_empty());
        assert!(!frontend.input_pending());
    }

    #[test]
    fn oversized_lines_report_once_and_discard_across_turns_before_recovering() {
        let (mut frontend, mut writer) = connection();
        let sender = std::thread::spawn(move || {
            writer
                .write_all(&vec![b'x'; MAX_COMMAND + MAX_INPUT_PER_VISIT * 2])
                .unwrap();
            writer
                .write_all(b"\n{\"method\":\"attach\",\"version\":9,\"daemon\":\"00000000000000000000000000000001\"}\n")
                .unwrap();
            writer
        });
        let mut received = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while received.len() < 2 {
            assert!(
                Instant::now() < deadline,
                "Oversized command did not recover"
            );
            received.extend(frontend.requests().unwrap());
            assert!(frontend.input.len() <= MAX_COMMAND);
            if frontend.discarding {
                assert_eq!(frontend.input.capacity(), 0);
            }
            std::thread::yield_now();
        }
        let _writer = sender.join().unwrap();
        assert_eq!(received.len(), 2);
        assert!(
            matches!(&received[0].command, StreamCommand::Invalid { message, .. } if message == "Frontend command is too large")
        );
        assert!(matches!(
            received[1].command,
            StreamCommand::Attach { version: 9, .. }
        ));
        assert!(!frontend.discarding);
        assert!(frontend.input.is_empty());
        assert!((1..=READ_CHUNK).contains(&frontend.input.capacity()));
        assert!(!frontend.input_pending());
    }
}

#[cfg(test)]
#[path = "frontend_benchmark.rs"]
mod benchmark;
