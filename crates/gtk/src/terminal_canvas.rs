use gmux_protocol::Scrollback;
use gtk::{gdk, glib, prelude::*, subclass::prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::OnceLock,
};

type SnapshotCallback = Box<dyn Fn(&gtk::Snapshot, i32, i32)>;
type ScrollCallback = Box<dyn Fn(u64, bool)>;

mod imp {
    use super::*;

    pub struct TerminalCanvas {
        pub text: RefCell<crate::accessible_terminal::Text>,
        pub spare_text: RefCell<Option<crate::accessible_terminal::Text>>,
        pub text_buffer: RefCell<Option<gtk::TextBuffer>>,
        pub text_revision: Cell<Option<(u64, u16, u16, u64)>>,
        pub metrics: Cell<(f32, f32)>,
        pub callback: RefCell<Option<SnapshotCallback>>,
        pub scroll_callback: RefCell<Option<ScrollCallback>>,
        pub hadjustment: RefCell<Option<gtk::Adjustment>>,
        pub vadjustment: RefCell<Option<gtk::Adjustment>>,
        pub hscroll_policy: Cell<gtk::ScrollablePolicy>,
        pub vscroll_policy: Cell<gtk::ScrollablePolicy>,
        pub adjustment_handler: RefCell<Option<glib::SignalHandlerId>>,
        pub surface_scale_handler: RefCell<Option<(gdk::Surface, glib::SignalHandlerId)>>,
        pub layout_handler: RefCell<Option<(gdk::FrameClock, glib::SignalHandlerId)>>,
        pub painted_origin: Cell<(f64, f64)>,
        pub scrollback: Cell<Scrollback>,
        pub scroll_pending: Cell<bool>,
        pub syncing: Cell<bool>,
        pub scroll_row: Cell<u64>,
        /// The user scrolled since output last moved a view at the live bottom.
        pub scrolled: Cell<bool>,
        /// The bottom row a scrollbar click is moving to.
        pub paging_to_bottom: Cell<Option<u64>>,
        pub row_height: Cell<f64>,
    }

    impl Default for TerminalCanvas {
        fn default() -> Self {
            Self {
                text: RefCell::default(),
                spare_text: RefCell::default(),
                text_buffer: RefCell::default(),
                text_revision: Cell::new(None),
                metrics: Cell::new((9.6, 22.0)),
                callback: RefCell::default(),
                scroll_callback: RefCell::default(),
                hadjustment: RefCell::default(),
                vadjustment: RefCell::default(),
                hscroll_policy: Cell::new(gtk::ScrollablePolicy::Minimum),
                vscroll_policy: Cell::new(gtk::ScrollablePolicy::Minimum),
                adjustment_handler: RefCell::default(),
                surface_scale_handler: RefCell::default(),
                layout_handler: RefCell::default(),
                painted_origin: Cell::default(),
                scrollback: Cell::default(),
                scroll_pending: Cell::default(),
                syncing: Cell::default(),
                scroll_row: Cell::default(),
                scrolled: Cell::default(),
                paging_to_bottom: Cell::default(),
                row_height: Cell::new(22.0),
            }
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for TerminalCanvas {
        const NAME: &'static str = "GmuxTerminalCanvas";
        type Type = super::TerminalCanvas;
        type ParentType = gtk::Widget;
        type Interfaces = (gtk::Scrollable, gtk::AccessibleText);

        fn class_init(klass: &mut Self::Class) {
            klass.set_accessible_role(gtk::AccessibleRole::Terminal);
        }
    }

    impl ObjectImpl for TerminalCanvas {
        fn properties() -> &'static [glib::ParamSpec] {
            static PROPERTIES: OnceLock<Vec<glib::ParamSpec>> = OnceLock::new();
            PROPERTIES.get_or_init(|| {
                [
                    "hadjustment",
                    "vadjustment",
                    "hscroll-policy",
                    "vscroll-policy",
                ]
                .map(glib::ParamSpecOverride::for_interface::<gtk::Scrollable>)
                .into()
            })
        }

        fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
            match pspec.name() {
                "hadjustment" => {
                    let adjustment: Option<gtk::Adjustment> = value.get().unwrap();
                    if let Some(adjustment) = &adjustment {
                        adjustment.configure(0.0, 0.0, 0.0, 1.0, 1.0, 0.0);
                    }
                    self.hadjustment.replace(adjustment);
                }
                "vadjustment" => self.set_vadjustment(value.get().unwrap()),
                "hscroll-policy" => self.hscroll_policy.set(value.get().unwrap()),
                "vscroll-policy" => self.vscroll_policy.set(value.get().unwrap()),
                name => unreachable!("Unknown property {name}"),
            }
            self.obj().queue_allocate();
        }

        fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
            match pspec.name() {
                "hadjustment" => self.hadjustment.borrow().to_value(),
                "vadjustment" => self.vadjustment.borrow().to_value(),
                "hscroll-policy" => self.hscroll_policy.get().to_value(),
                "vscroll-policy" => self.vscroll_policy.get().to_value(),
                name => unreachable!("Unknown property {name}"),
            }
        }

        fn dispose(&self) {
            self.set_vadjustment(None);
            self.hadjustment.borrow_mut().take();
            self.callback.borrow_mut().take();
            self.scroll_callback.borrow_mut().take();
        }
    }

    impl TerminalCanvas {
        fn set_vadjustment(&self, adjustment: Option<gtk::Adjustment>) {
            if let Some(previous) = self.vadjustment.borrow_mut().take()
                && let Some(handler) = self.adjustment_handler.borrow_mut().take()
            {
                previous.disconnect(handler);
            }
            if let Some(adjustment) = &adjustment {
                let weak = self.obj().downgrade();
                let handler = adjustment.connect_value_changed(move |adjustment| {
                    let Some(canvas) = weak.upgrade() else {
                        return;
                    };
                    let imp = canvas.imp();
                    if imp.syncing.get() {
                        return;
                    }
                    let row = (adjustment.value() / imp.row_height.get()).round() as u64;
                    let previous = imp.scroll_row.replace(row);
                    if previous != row
                        && let Some(callback) = &*imp.scroll_callback.borrow()
                    {
                        imp.scroll_pending.set(true);
                        imp.scrolled.set(true);
                        let down = row > previous;
                        // Output can move the bottom while GTK animates toward it.
                        let paging = imp.paging_to_bottom.get();
                        let reached = down && paging.is_some_and(|bottom| row >= bottom);
                        if reached || !down {
                            imp.paging_to_bottom.set(None);
                        }
                        callback(if reached { u64::MAX } else { row }, down);
                    }
                });
                self.adjustment_handler.replace(Some(handler));
            }
            self.vadjustment.replace(adjustment);
            self.obj().sync_adjustment();
        }
    }

    impl ScrollableImpl for TerminalCanvas {}

    impl AccessibleTextImpl for TerminalCanvas {
        fn caret_position(&self) -> u32 {
            self.text.borrow().caret
        }
        fn contents(&self, start: u32, end: u32) -> Option<glib::Bytes> {
            Some(glib::Bytes::from_owned(
                self.text.borrow().bytes(start, end),
            ))
        }
        fn contents_at(
            &self,
            offset: u32,
            granularity: gtk::AccessibleTextGranularity,
        ) -> Option<(u32, u32, glib::Bytes)> {
            let text = self.text.borrow();
            if offset >= text.char_count() {
                return None;
            }
            let buffer = self
                .text_buffer
                .borrow_mut()
                .get_or_insert_with(|| {
                    let buffer = gtk::TextBuffer::new(None::<&gtk::TextTagTable>);
                    buffer.set_text(&text.value);
                    buffer
                })
                .clone();
            let mut start = buffer.iter_at_offset(offset as i32);
            let mut end = start;
            match granularity {
                gtk::AccessibleTextGranularity::Character => {
                    if !start.is_cursor_position() {
                        start.backward_cursor_position();
                    }
                    end.forward_cursor_position();
                }
                gtk::AccessibleTextGranularity::Word
                    if start.inside_word() || start.starts_word() =>
                {
                    if !start.starts_word() {
                        start.backward_word_start();
                    }
                    end.forward_word_end();
                }
                gtk::AccessibleTextGranularity::Sentence => {
                    if !start.starts_sentence() {
                        start.backward_sentence_start();
                    }
                    end.forward_sentence_end();
                }
                gtk::AccessibleTextGranularity::Word => {
                    end.forward_cursor_position();
                }
                _ => {
                    start.set_line_offset(0);
                    if !end.ends_line() {
                        end.forward_to_line_end();
                    }
                    end.forward_char();
                }
            }
            let (start, end) = (start.offset() as u32, end.offset() as u32);
            Some((start, end, glib::Bytes::from_owned(text.bytes(start, end))))
        }
        fn attributes(
            &self,
            _: u32,
        ) -> Vec<(gtk::AccessibleTextRange, glib::GString, glib::GString)> {
            Vec::new()
        }
        fn default_attributes(&self) -> Vec<(glib::GString, glib::GString)> {
            vec![("editable".into(), "false".into())]
        }
        fn selection(&self) -> Vec<gtk::AccessibleTextRange> {
            self.text
                .borrow()
                .selection
                .iter()
                .map(|&(start, end)| {
                    gtk::AccessibleTextRange::new(start as usize, (end - start) as usize)
                })
                .collect()
        }
        fn extents(&self, start: u32, end: u32) -> Option<gtk::graphene::Rect> {
            let text = self.text.borrow();
            let (cw, ch) = self.metrics.get();
            text.extents(start, end, cw, ch)
                .map(|(x, y, width, height)| gtk::graphene::Rect::new(x, y, width, height))
        }
        fn offset(&self, point: &gtk::graphene::Point) -> Option<u32> {
            let text = self.text.borrow();
            let (cw, ch) = self.metrics.get();
            text.offset_at(point.x(), point.y(), cw, ch)
        }
        fn set_caret_position(&self, _: u32) -> bool {
            false
        }
        fn set_selection(&self, _: usize, _: gtk::AccessibleTextRange) -> bool {
            false
        }
    }

    impl WidgetImpl for TerminalCanvas {
        fn realize(&self) {
            self.parent_realize();
            let widget = self.obj();
            if let Some(surface) = widget.native().and_then(|native| native.surface()) {
                let weak = widget.downgrade();
                let handler = surface.connect_scale_notify(move |_| {
                    if let Some(widget) = weak.upgrade() {
                        widget.queue_draw();
                    }
                });
                self.surface_scale_handler.replace(Some((surface, handler)));
            }
            // GTK reuses the last snapshot when a widget moves without being
            // resized. Cell edges are snapped to device pixels, so a move by a
            // fraction of one needs a new snapshot. GTK's own layout handler
            // was connected first and has already allocated the window.
            if let Some(clock) = widget.frame_clock() {
                let weak = widget.downgrade();
                let handler = clock.connect_layout(move |_| {
                    if let Some(widget) = weak.upgrade()
                        && widget.is_mapped()
                        && !whole_pixel_move(
                            widget.device_origin(),
                            widget.imp().painted_origin.get(),
                        )
                    {
                        widget.queue_draw();
                    }
                });
                self.layout_handler.replace(Some((clock, handler)));
            }
        }

        fn unrealize(&self) {
            if let Some((surface, handler)) = self.surface_scale_handler.borrow_mut().take() {
                surface.disconnect(handler);
            }
            if let Some((clock, handler)) = self.layout_handler.borrow_mut().take() {
                clock.disconnect(handler);
            }
            self.parent_unrealize();
        }

        fn size_allocate(&self, width: i32, height: i32, baseline: i32) {
            self.parent_size_allocate(width, height, baseline);
            self.obj().sync_adjustment();
            let mut child = self.obj().first_child();
            while let Some(widget) = child {
                child = widget.next_sibling();
                if let Some(popover) = widget.downcast_ref::<gtk::Popover>() {
                    popover.present();
                }
            }
        }
        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            if let Some(callback) = &*self.callback.borrow() {
                let widget = self.obj();
                self.painted_origin.set(widget.device_origin());
                callback(snapshot, widget.width(), widget.height());
            }
        }
    }
}

glib::wrapper! {
    pub struct TerminalCanvas(ObjectSubclass<imp::TerminalCanvas>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::AccessibleText, gtk::Buildable, gtk::ConstraintTarget, gtk::Scrollable;
}

impl TerminalCanvas {
    pub fn update_text(
        &self,
        screen: &gmux_protocol::session::ScreenSnapshot<'_>,
        selection: Option<gmux_protocol::selection::Selection>,
        bidi: Option<Rc<gmux_protocol::bidi::Grid>>,
    ) {
        let imp = self.imp();
        let key = (
            screen.text_revision,
            screen.frame.cols,
            screen.frame.rows,
            screen.frame.scrollback.offset,
        );
        let mut next = if imp.text_revision.get() != Some(key) {
            // Keep the old text readable until GTK's removal notification has
            // completed, then reuse its allocations for the next rebuild.
            if let Some(mut text) = imp.spare_text.borrow_mut().take() {
                text.rebuild(screen.frame, screen.cells, selection);
                text
            } else {
                crate::accessible_terminal::Text::from_frame(screen.frame, screen.cells, selection)
            }
        } else {
            let mut old = imp.text.borrow_mut();
            old.bidi = bidi;
            let caret = old.caret;
            let selection_changed = old.update_positions(screen.frame, selection);
            let caret_changed = old.caret != caret;
            drop(old);
            if caret_changed {
                self.update_caret_position();
            }
            if selection_changed {
                self.update_selection_bound();
            }
            return;
        };
        next.bidi = bidi;
        let (content_changed, caret_changed, selection_changed, old_len) = {
            let old = imp.text.borrow();
            (
                old.value != next.value,
                old.caret != next.caret,
                old.selection != next.selection,
                old.char_count(),
            )
        };
        let new_len = next.char_count();
        if content_changed {
            self.update_contents(gtk::AccessibleTextContentChange::Remove, 0, old_len);
            imp.text_buffer.borrow_mut().take();
        }
        let used_bytes = next.used_bytes();
        let mut old = imp.text.replace(next);
        old.bidi = None;
        let spare = (!old.has_excess_capacity(used_bytes)).then_some(old);
        imp.spare_text.replace(spare);
        imp.text_revision.set(Some(key));
        if content_changed {
            self.update_contents(gtk::AccessibleTextContentChange::Insert, 0, new_len);
        }
        if content_changed || caret_changed {
            self.update_caret_position();
        }
        if content_changed || selection_changed {
            self.update_selection_bound();
        }
    }
    /// The surface scale, and the canvas origin in surface coordinates.
    pub fn surface_position(&self) -> (f64, (f64, f64)) {
        let Some(native) = self.native() else {
            return (1.0, (0.0, 0.0));
        };
        let scale = native.surface().map_or(1.0, |surface| surface.scale());
        let (surface_x, surface_y) = native.surface_transform();
        // GTK translates widget drawing into the surface by this offset,
        // including the space reserved for window shadows.
        let origin = self
            .compute_point(&native, &gtk::graphene::Point::new(0.0, 0.0))
            .map_or((0.0, 0.0), |point| {
                (point.x() as f64 + surface_x, point.y() as f64 + surface_y)
            });
        (scale, origin)
    }
    /// The origin in device pixels. Its fraction decides where cell edges snap.
    fn device_origin(&self) -> (f64, f64) {
        let (scale, (x, y)) = self.surface_position();
        (x * scale, y * scale)
    }
    pub fn set_text_metrics(&self, cw: f32, ch: f32) {
        self.imp().metrics.set((cw, ch));
    }
    pub fn new() -> Self {
        let canvas: Self = glib::Object::new();
        canvas.set_focusable(true);
        canvas.set_hexpand(true);
        canvas.set_vexpand(true);
        canvas.set_overflow(gtk::Overflow::Hidden);
        canvas
    }

    pub fn set_snapshot_func(&self, callback: impl Fn(&gtk::Snapshot, i32, i32) + 'static) {
        *self.imp().callback.borrow_mut() = Some(Box::new(callback));
        self.queue_draw();
    }

    /// Record whether a scrollbar click or drag is going to the current bottom.
    pub fn scrollbar_target(&self, value: f64) {
        let imp = self.imp();
        let scrollback = imp.scrollback.get();
        let bottom = scrollback.total.saturating_sub(scrollback.len);
        let row = (value / imp.row_height.get()).round() as u64;
        imp.paging_to_bottom.set((row >= bottom).then_some(bottom));
    }

    /// Called with the new top row, or `u64::MAX` for the live bottom, and whether
    /// the user scrolled down to it.
    pub fn set_scroll_func(&self, callback: impl Fn(u64, bool) + 'static) {
        *self.imp().scroll_callback.borrow_mut() = Some(Box::new(callback));
    }

    pub fn set_scrollback(&self, scrollback: Scrollback, pending: bool) {
        self.imp().scrollback.set(scrollback);
        self.imp().scroll_pending.set(pending);
        self.sync_adjustment();
    }

    pub fn set_row_height(&self, height: f64) {
        let height = height.max(1.0);
        let previous = self.imp().row_height.replace(height);
        if previous != height {
            self.configure_adjustment(previous);
        }
    }

    fn sync_adjustment(&self) {
        self.configure_adjustment(self.imp().row_height.get());
    }

    /// GTK animates scrolling toward positions fixed when it began. Once output has
    /// moved the bottom, its next frame would scroll back into history.
    fn stop_scrolling(&self, adjustment: &gtk::Adjustment) {
        // Setting a value ends the animation of a scrollbar click.
        self.imp().syncing.set(true);
        adjustment.set_value(adjustment.value());
        self.imp().syncing.set(false);
        if let Some(scroller) = self.parent().and_downcast::<gtk::ScrolledWindow>()
            && scroller.is_kinetic_scrolling()
        {
            scroller.set_kinetic_scrolling(false);
            scroller.set_kinetic_scrolling(true);
        }
    }

    fn configure_adjustment(&self, previous_row_height: f64) {
        let imp = self.imp();
        let Some(adjustment) = imp.vadjustment.borrow().clone() else {
            return;
        };
        let scrollback = imp.scrollback.get();
        let height = imp.row_height.get();
        // Preserve fractional rows through acknowledgements and font changes.
        // GTK handles touchpad deltas and momentum in logical pixels.
        let value = if imp.scroll_pending.get() || scrollback.offset == imp.scroll_row.get() {
            adjustment.value() / previous_row_height * height
        } else {
            // Output, search or another command moved the view.
            imp.paging_to_bottom.set(None);
            let live = scrollback.offset + scrollback.len >= scrollback.total;
            if live && imp.scrolled.take() {
                self.stop_scrolling(&adjustment);
            }
            scrollback.offset as f64 * height
        };
        imp.syncing.set(true);
        adjustment.configure(
            value,
            0.0,
            scrollback.total as f64 * height,
            height,
            scrollback.len.saturating_sub(1).max(1) as f64 * height,
            scrollback.len as f64 * height,
        );
        imp.scroll_row
            .set((adjustment.value() / height).round() as u64);
        imp.syncing.set(false);
    }
}

/// Whether two device origins differ by whole pixels. Fractional scales leave
/// rounding errors in their fractions.
fn whole_pixel_move(a: (f64, f64), b: (f64, f64)) -> bool {
    let whole = |distance: f64| (distance - distance.round()).abs() < 1e-3;
    whole(a.0 - b.0) && whole(a.1 - b.1)
}
