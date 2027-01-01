//! Keyboard, pointer, selection, clipboard, and scrolling controllers.
use super::*;
use crate::model::PaneRef;
use keyboard::{ALT, CAPS_LOCK, CONTROL, NUM_LOCK, SHIFT, SUPER, mods};

/// Keys with these do not go through an input method.
pub(crate) const MODIFIED: gdk::ModifierType = gdk::ModifierType::CONTROL_MASK
    .union(gdk::ModifierType::ALT_MASK)
    .union(gdk::ModifierType::SUPER_MASK);

// Action-only modifiers, removed before encoding terminal input.
const META: u16 = 1 << 14;
const HYPER: u16 = 1 << 15;

// GDK has no public repeat flag. Linux keycodes (including the XKB offset)
// fit here. Unknown/zero codes are always presses rather than guessed repeats.
// Fixed storage bounds both memory and work, without allocating on key events.
#[derive(Default)]
struct HeldKeys([u64; 16]);

impl HeldKeys {
    fn contains(&self, code: u32) -> bool {
        code != 0
            && self
                .0
                .get(code as usize / 64)
                .is_some_and(|word| word & (1 << (code % 64)) != 0)
    }

    fn press(&mut self, code: u32) -> KeyAction {
        let Some(word) = self.0.get_mut(code as usize / 64).filter(|_| code != 0) else {
            return KeyAction::Press;
        };
        let bit = 1 << (code % 64);
        let action = if *word & bit == 0 {
            KeyAction::Press
        } else {
            KeyAction::Repeat
        };
        *word |= bit;
        action
    }

    fn release(&mut self, code: u32) -> bool {
        let Some(word) = self.0.get_mut(code as usize / 64) else {
            return false;
        };
        let bit = 1 << (code % 64);
        let held = *word & bit != 0;
        *word &= !bit;
        held
    }
}

/// A key, or text from an input method, for whichever terminal receives it.
#[derive(Clone)]
pub(crate) struct HeldKey {
    pub name: String,
    pub layout: KeyLayout,
    pub mods: u16,
    pub action: KeyAction,
    pub text: String,
}
impl HeldKey {
    /// Text that an input method composed.
    pub(crate) fn from_text(text: &str) -> Self {
        Self {
            name: String::new(),
            layout: KeyLayout::default(),
            mods: 0,
            action: KeyAction::Press,
            text: text.to_owned(),
        }
    }
    pub(crate) fn is_composed(&self) -> bool {
        self.name.is_empty()
    }
    pub(crate) fn is_release(&self) -> bool {
        self.action == KeyAction::Release
    }
    pub(crate) fn ends_line(&self) -> bool {
        (self.plain()).is_some_and(|(key, _)| matches!(key, gdk::Key::Return | gdk::Key::KP_Enter))
    }
    /// The key pressed, and whether Shift was held, unless it is part of a shortcut.
    pub(crate) fn plain(&self) -> Option<(gdk::Key, bool)> {
        (!self.is_release() && self.mods & (CONTROL | ALT | SUPER) == 0)
            .then(|| gdk::Key::from_name(&self.name))
            .flatten()
            .map(|key| (key, self.mods & SHIFT != 0))
    }
}

#[derive(Default)]
pub(crate) struct KeyboardState {
    native: Option<Rc<keyboard::NativeKeyboard>>,
    // Two bits per modifier, in protocol order: Shift L/R, Control L/R,
    // Alt L/R, Super L/R, Meta L/R, Hyper L/R. Each pair preserves the other
    // side on release; Meta/Hyper do not change VT input encoding.
    held: u16,
    encoded: u16,
    caps_lock: Option<bool>,
    extra_modifiers: bool,
    keys: HeldKeys,
    action: KeyAction,
    ignored_keys: HeldKeys,
    ignored_event: bool,
    shortcut_event: bool,
}

impl KeyboardState {
    pub(crate) fn install(
        window: &impl IsA<gtk::Window>,
        keyboard: Rc<RefCell<Self>>,
        changed: impl Fn(bool) + 'static,
    ) {
        let window = window.as_ref();
        keyboard.borrow_mut().native = Some(keyboard::NativeKeyboard::new(
            gtk::prelude::WidgetExt::display(window),
        ));
        if let Some(device) = gtk::prelude::WidgetExt::display(window)
            .default_seat()
            .and_then(|seat| seat.keyboard())
        {
            keyboard.borrow_mut().sync_locks(&device);
        }
        let changed = Rc::new(changed);
        // GTK can activate application accelerators before the terminal's key
        // controller runs. Remember those physical keys here as well.
        let shortcuts = Rc::new(window.application().map_or_else(Vec::new, |application| {
            application
                .list_action_descriptions()
                .iter()
                .flat_map(|action| application.accels_for_action(action))
                .filter_map(gtk::accelerator_parse)
                .collect::<Vec<_>>()
        }));
        // Track the whole window so shortcuts and focus changes between panes
        // cannot hide a modifier press or release from the next terminal.
        let controller = gtk::EventControllerKey::new();
        controller.set_propagation_phase(gtk::PropagationPhase::Capture);
        let pressed = keyboard.clone();
        let press_changed = changed.clone();
        let press_shortcuts = shortcuts.clone();
        controller.connect_key_pressed(move |controller, key, code, modifiers| {
            let shortcut = application_shortcut(controller, &press_shortcuts);
            let (before, active) = {
                let mut keyboard = pressed.borrow_mut();
                keyboard.sync_event_locks(controller);
                let before = keyboard.links_active();
                let action = keyboard.keys.press(code);
                if shortcut {
                    keyboard.ignored_keys.press(code);
                }
                keyboard.ignored_event = keyboard.ignored_keys.contains(code);
                keyboard.shortcut_event = shortcut;
                keyboard.update(key, modifiers, action);
                (before, keyboard.links_active())
            };
            // A pointer can enter with Ctrl already held, without this window
            // observing its press. Always publish modifier events, including
            // releases whose before/after encoded states are both empty.
            if before != active || modifier_event(controller) {
                press_changed(active);
            }
            glib::Propagation::Proceed
        });
        let released = keyboard.clone();
        let release_changed = changed.clone();
        controller.connect_key_released(move |controller, key, code, modifiers| {
            let shortcut = application_shortcut(controller, &shortcuts);
            let (before, active) = {
                let mut keyboard = released.borrow_mut();
                keyboard.sync_event_locks(controller);
                let before = keyboard.links_active();
                keyboard.keys.release(code);
                keyboard.ignored_event = keyboard.ignored_keys.release(code);
                keyboard.shortcut_event = shortcut;
                keyboard.update(key, modifiers, KeyAction::Release);
                (before, keyboard.links_active())
            };
            if before != active || modifier_event(controller) {
                release_changed(active);
            }
        });
        window.add_controller(controller);
        // A pane, menu, or other widget can consume a release. Start a fresh
        // input sequence whenever its destination changes, even within a window.
        let focus_widget = keyboard.clone();
        window.connect_focus_widget_notify(move |_| {
            let mut keyboard = focus_widget.borrow_mut();
            keyboard.keys = HeldKeys::default();
            keyboard.ignored_event = false;
            keyboard.shortcut_event = false;
            keyboard.action = KeyAction::Press;
        });
        let teardown = keyboard.clone();
        window.connect_unrealize(move |_| teardown.borrow_mut().reset());
        let focus = keyboard.clone();
        window.connect_is_active_notify(move |window| {
            if !window.is_active() {
                focus.borrow_mut().reset();
                changed(false);
            } else if let Some(device) = gtk::prelude::WidgetExt::display(window)
                .default_seat()
                .and_then(|seat| seat.keyboard())
            {
                focus.borrow_mut().sync_locks(&device);
            }
        });
    }

    fn reset(&mut self) {
        let native = self.native.take();
        *self = Self {
            native,
            ..Self::default()
        };
    }

    fn sync_locks(&mut self, device: &gdk::Device) {
        if let Some(native) = &self.native {
            self.encoded = (self.encoded & !(CAPS_LOCK | NUM_LOCK)) | native.refresh_locks(device);
        }
    }

    fn sync_event_locks(&mut self, controller: &gtk::EventControllerKey) {
        if let Some(device) = controller.current_event().and_then(|event| event.device())
            && let Some(native) = &self.native
        {
            self.encoded = (self.encoded & !(CAPS_LOCK | NUM_LOCK)) | native.locks(&device);
        }
    }

    fn layout(&self, controller: &gtk::EventControllerKey) -> KeyLayout {
        controller
            .current_event()
            .and_then(|event| event.downcast::<gdk::KeyEvent>().ok())
            .zip(self.native.as_ref())
            .map_or_else(KeyLayout::default, |(event, native)| native.layout(&event))
    }

    /// The terminal input for a key event that this window has just tracked, unless the key
    /// belongs to a shortcut.
    pub(crate) fn held_key(
        &self,
        controller: &gtk::EventControllerKey,
        key: gdk::Key,
    ) -> Option<HeldKey> {
        let text = key
            .to_unicode()
            .filter(|c| self.action != KeyAction::Release && !c.is_control());
        (!self.shortcut_event && !self.ignored_event).then(|| HeldKey {
            name: key.name().unwrap_or_default().into(),
            layout: self.layout(controller),
            mods: self.encoded,
            action: self.action,
            text: text.map(String::from).unwrap_or_default(),
        })
    }

    fn links_active(&self) -> bool {
        !self.extra_modifiers && self.encoded & (SHIFT | CONTROL | ALT | SUPER) == CONTROL
    }

    fn update(&mut self, key: gdk::Key, modifiers: gdk::ModifierType, action: KeyAction) -> u16 {
        self.action = action;
        let release = action == KeyAction::Release;
        let mut encoded = mods(modifiers) | (self.encoded & NUM_LOCK);
        for (mask, flag) in [
            (gdk::ModifierType::META_MASK, META),
            (gdk::ModifierType::HYPER_MASK, HYPER),
        ] {
            if modifiers.contains(mask) {
                encoded |= flag;
            }
        }
        for (group, mask) in [SHIFT, CONTROL, ALT, SUPER, META, HYPER]
            .into_iter()
            .enumerate()
        {
            if encoded & mask == 0 {
                self.held &= !(3 << (2 * group));
            }
        }
        let modifier = match key {
            gdk::Key::Shift_L => Some((0, SHIFT, false)),
            gdk::Key::Shift_R => Some((0, SHIFT, true)),
            gdk::Key::Control_L => Some((1, CONTROL, false)),
            gdk::Key::Control_R => Some((1, CONTROL, true)),
            gdk::Key::Alt_L => Some((2, ALT, false)),
            gdk::Key::Alt_R => Some((2, ALT, true)),
            gdk::Key::Super_L => Some((3, SUPER, false)),
            gdk::Key::Super_R => Some((3, SUPER, true)),
            gdk::Key::Meta_L => Some((4, META, false)),
            gdk::Key::Meta_R => Some((4, META, true)),
            gdk::Key::Hyper_L => Some((5, HYPER, false)),
            gdk::Key::Hyper_R => Some((5, HYPER, true)),
            _ => None,
        };
        if let Some((group, mask, right)) = modifier {
            let sides = 3 << (2 * group);
            let side = 1 << (2 * group + u32::from(right));
            // GTK reports state before this event. If another side was held
            // before the window gained focus, infer it from that state.
            if !release && encoded & mask != 0 && self.held & sides == 0 {
                self.held |= sides ^ side;
            }
            if release {
                self.held &= !side;
            } else {
                self.held |= side;
            }
            encoded &= !mask;
            if self.held & sides != 0 {
                encoded |= mask;
            }
        } else if key == gdk::Key::Caps_Lock {
            if release {
                // GDK can retain the previous lock state on the release
                // that finishes unlocking Caps Lock.
                if let Some(locked) = self.caps_lock.take() {
                    encoded = (encoded & !CAPS_LOCK) | if locked { CAPS_LOCK } else { 0 };
                }
            } else if action == KeyAction::Press {
                encoded ^= CAPS_LOCK;
                self.caps_lock = Some(encoded & CAPS_LOCK != 0);
            }
        }
        self.extra_modifiers = encoded & (META | HYPER) != 0;
        encoded &= !(META | HYPER);
        self.encoded = encoded;
        encoded
    }
}

impl Terminal {
    pub(super) fn install_clipboard_actions(self: &Rc<Self>) {
        let group = gio::SimpleActionGroup::new();
        for (name, copy) in [("select-output", false), ("copy-output", true)] {
            let action = gio::SimpleAction::new(name, None);
            let weak = Rc::downgrade(self);
            action.connect_activate(move |_, _| {
                if let Some(t) = weak.upgrade() {
                    t.select_context_output(copy);
                }
            });
            group.add_action(&action);
        }
        let select_all = gio::SimpleAction::new("select-all", None);
        let weak = Rc::downgrade(self);
        select_all.connect_activate(move |_, _| {
            if let Some(t) = weak.upgrade() {
                t.select_all();
            }
        });
        group.add_action(&select_all);
        group.add_action(&self.copy_action);
        group.add_action(&self.paste_action);
        group.add_action(&self.copy_link_action);
        self.area.insert_action_group("terminal", Some(&group));
        let weak = Rc::downgrade(self);
        self.copy_action.connect_activate(move |_, _| {
            if let Some(t) = weak.upgrade() {
                t.copy();
            }
        });
        let weak = Rc::downgrade(self);
        self.paste_action.connect_activate(move |_, _| {
            if let Some(t) = weak.upgrade() {
                t.paste();
            }
        });
        let weak = Rc::downgrade(self);
        self.copy_link_action.connect_activate(move |_, parameter| {
            if let Some(t) = weak.upgrade()
                && let Some(uri) = parameter.and_then(|value| value.str())
            {
                t.area.clipboard().set_text(uri);
            }
        });
        let weak = Rc::downgrade(self);
        self.context_menu.connect_closed(move |_| {
            if let Some(t) = weak.upgrade() {
                t.refresh_link_hover();
            }
        });
        let weak = Rc::downgrade(self);
        self.area
            .connect_query_tooltip(move |_, x, y, keyboard, tooltip| {
                let Some(t) = weak.upgrade() else {
                    return false;
                };
                let displayed = t.displayed_links.borrow();
                let (x, y) = if keyboard {
                    let frame = displayed.frame;
                    (
                        displayed.cursor_column() as f64 * displayed.metrics.0,
                        frame.cursor_y as f64 * displayed.metrics.1,
                    )
                } else {
                    (x as f64, y as f64)
                };
                if let Some(uri) = displayed.target_at(x, y) {
                    tooltip.set_text(Some(uri));
                    true
                } else {
                    false
                }
            });
        let middle = gtk::GestureClick::new();
        middle.set_button(2);
        let weak = Rc::downgrade(self);
        middle.connect_pressed(move |_, _, _, _| {
            if let Some(t) = weak.upgrade() {
                t.paste_from(&t.area.primary_clipboard());
            }
        });
        self.area.add_controller(middle);
    }
    pub(super) fn install_focus(
        self: &Rc<Self>,
        canvas: &gtk::Overlay,
        on_focus: Rc<dyn Fn(PaneRef)>,
    ) {
        let focus_click = gtk::GestureClick::new();
        focus_click.set_button(0);
        focus_click.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        focus_click.connect_pressed(move |_, _, _, _| {
            if let Some(t) = weak.upgrade()
                && !t.context_menu.is_visible()
            {
                t.area.grab_focus();
            }
        });
        canvas.add_controller(focus_click);
        let focus = gtk::EventControllerFocus::new();
        let weak = Rc::downgrade(self);
        focus.connect_enter(move |_| {
            if let Some(t) = weak.upgrade() {
                t.hold.focus_moves(false);
                if t.hold.input_method(t.id).is_none() {
                    t.use_input_method(true);
                }
                if t.session.borrow().mode(1004) {
                    let _ = t.session.borrow().report_focus(true);
                }
                on_focus(t.id);
            }
        });
        let weak = Rc::downgrade(self);
        focus.connect_leave(move |_| {
            if let Some(t) = weak.upgrade() {
                t.stop_composing(false);
                if t.session.borrow().mode(1004) {
                    let _ = t.session.borrow().report_focus(false);
                }
                t.area.queue_draw();
            }
        });
        self.area.add_controller(focus);
    }
    pub(super) fn install_canvas_callbacks(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.area.set_scroll_func(move |row, down| {
            if let Some(t) = weak.upgrade() {
                if down {
                    t.session.borrow_mut().scroll_down_to(row);
                } else {
                    t.session.borrow_mut().scroll_to(row);
                }
                t.update_drag_selection();
                t.sync_accessible_selection();
                t.area.queue_draw();
            }
        });
        if let Some(range) = self
            .scroller
            .vscrollbar()
            .first_child()
            .and_downcast::<gtk::Range>()
        {
            let weak = self.area.downgrade();
            range.connect_change_value(move |_, _, value| {
                if let Some(area) = weak.upgrade() {
                    area.scrollbar_target(value);
                }
                glib::Propagation::Proceed
            });
        }
        let weak = Rc::downgrade(self);
        self.area.set_snapshot_func(move |snapshot, w, h| {
            if let Some(t) = weak.upgrade() {
                t.paint(w, h, |renderer, scene, font, context| {
                    renderer.snapshot(snapshot, scene, font, context)
                });
            }
        });
    }
    fn clear_selection_for_key(&self) {
        self.stop_selection_drag();
        if self.selection.borrow_mut().take().is_some()
            || self.session.borrow().selection_requested()
        {
            let _ = self.session.borrow().clear_selection();
        }
    }

    /// Take text from an input method. An action can hold it if `holds`.
    pub(crate) fn commit(&self, text: &str, holds: bool) {
        let input = if holds {
            Self::key_input
        } else {
            Self::encode_key
        };
        (self.on_input)();
        self.clear_selection_for_key();
        // Only a synchronous, unchanged text commit belongs to this
        // physical key. Composition and asynchronous commits are text
        // input, with no stale key identity, modifiers, or repeat action.
        if let Some((key, layout, mods, action)) = self.pending_key.take()
            && let Some(cp) = key.to_unicode()
            && text.len() == cp.len_utf8()
            && text.starts_with(cp)
        {
            input(
                self,
                key.name().as_deref().unwrap_or(""),
                layout,
                mods,
                action,
                text,
            );
        } else {
            input(self, "", KeyLayout::default(), 0, KeyAction::Press, text);
        }
    }

    pub(super) fn install_keyboard(self: &Rc<Self>, keyboard: Rc<RefCell<KeyboardState>>) {
        let key = gtk::EventControllerKey::new();
        // Input methods can compose and commit text without any key events.
        let weak = Rc::downgrade(self);
        self.im.connect_preedit_start(move |_| {
            if let Some(t) = weak.upgrade() {
                (t.on_input)();
            }
        });
        let weak = Rc::downgrade(self);
        self.im.connect_preedit_changed(move |_| {
            if let Some(t) = weak.upgrade() {
                t.hold.composition_changed(t.composes());
            }
        });
        let weak = Rc::downgrade(self);
        self.im.connect_commit(move |_, text| {
            if let Some(t) = weak.upgrade() {
                t.commit(text, t.im_used.get() && !t.key_passes.get());
            }
        });
        let weak = Rc::downgrade(self);
        let press_keyboard = keyboard.clone();
        key.connect_key_pressed(move |controller, key, code, modifiers| {
            let Some(t) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if t.context_menu.is_visible() {
                return glib::Propagation::Proceed;
            }
            let (encoded_modifiers, action, shortcut, ignored) = {
                let keyboard = press_keyboard.borrow();
                (
                    keyboard.encoded,
                    keyboard.action,
                    keyboard.shortcut_event,
                    keyboard.ignored_event,
                )
            };
            if crate::menu::context_menu_shortcut(key, modifiers) {
                press_keyboard.borrow_mut().ignored_keys.press(code);
                let displayed = t.displayed_links.borrow();
                let (cw, ch) = displayed.metrics;
                let frame = displayed.frame;
                let position = (
                    displayed.cursor_column() as f64 * cw,
                    frame.cursor_y as f64 * ch,
                );
                drop(displayed);
                t.show_context_menu(position.0, position.1);
                return glib::Propagation::Stop;
            }
            if shortcut {
                return glib::Propagation::Proceed;
            }
            if let Some(adjustment) = selection_adjustment(key, modifiers)
                && (t.selection.borrow().is_some() || t.session.borrow().selection_requested())
            {
                press_keyboard.borrow_mut().ignored_keys.press(code);
                t.send_drag_selection();
                t.stop_selection_drag();
                if let Err(error) = t.session.borrow_mut().adjust_selection(adjustment) {
                    t.report_error("Could not adjust selection", &error.to_string());
                }
                return glib::Propagation::Stop;
            }
            if let Some(previous) = scroll_shortcut(key, modifiers) {
                press_keyboard.borrow_mut().ignored_keys.press(code);
                let delta = if previous {
                    -(t.grid.get().1 as isize)
                } else {
                    t.grid.get().1 as isize
                };
                t.scroll(delta);
                return glib::Propagation::Stop;
            }
            // Keep a consumed shortcut's repeats out of terminal input if its
            // modifiers change before the physical key is released.
            if ignored {
                return glib::Propagation::Stop;
            }
            // Modifier presses precede copy accelerators and must retain selection.
            let modifier = modifier_event(controller);
            if !modifier {
                (t.on_input)();
            }
            let layout = press_keyboard.borrow().layout(controller);
            let mut passes = false;
            if !modifiers.intersects(MODIFIED)
                && let Some(event) = controller.current_event()
            {
                passes = t.hold.passes_input();
                let other = t.hold.input_method(t.id);
                (t.pending_key).set(Some((key, layout, encoded_modifiers, action)));
                // An input method can commit text and leave the key to the program, as Enter
                // after a Hangul syllable.
                let outer_passes = t.key_passes.replace(passes);
                let used = match &other {
                    Some(im) => t.hold.compose(im, key, &event),
                    None if passes => t.im.filter_keypress(&event),
                    None => t.hold.filter(&t.im, &event),
                };
                t.key_passes.set(outer_passes);
                t.pending_key.take();
                if used {
                    return glib::Propagation::Stop;
                }
                // An action that began meanwhile decides only where later keys go.
                let redirected = other.is_none() && t.hold.input_method(t.id).is_some();
                if redirected && !passes && !modifier {
                    t.hold.refuse_paste(t.id);
                    return glib::Propagation::Stop;
                }
            }
            if !modifier {
                t.clear_selection_for_key();
            }
            let text = key
                .to_unicode()
                .filter(|c| !c.is_control())
                .map(|c| c.to_string())
                .unwrap_or_default();
            let input = if passes {
                Terminal::encode_key
            } else {
                Terminal::key_input
            };
            input(
                &t,
                key.name().as_deref().unwrap_or(""),
                layout,
                encoded_modifiers,
                action,
                &text,
            );
            glib::Propagation::Stop
        });
        let weak = Rc::downgrade(self);
        key.connect_key_released(move |controller, key, _, modifiers| {
            let (encoded_modifiers, ignored) = {
                let keyboard = keyboard.borrow();
                (
                    keyboard.encoded,
                    keyboard.ignored_event || keyboard.shortcut_event,
                )
            };
            if ignored
                || scroll_shortcut(key, modifiers).is_some()
                || crate::menu::context_menu_shortcut(key, modifiers)
            {
                return;
            }
            if let Some(t) = weak.upgrade()
                && !t.context_menu.is_visible()
            {
                let layout = keyboard.borrow().layout(controller);
                t.key_input(
                    key.name().as_deref().unwrap_or(""),
                    layout,
                    encoded_modifiers,
                    KeyAction::Release,
                    "",
                );
            }
        });
        self.area.add_controller(key);
    }
    pub(super) fn install_pointer(self: &Rc<Self>) {
        // Pressing a mouse button would reset a gesture that follows a finger.
        for touch in [false, true] {
            let click = gtk::GestureClick::new();
            click.set_button(0);
            click.set_touch_only(touch);
            click.set_propagation_phase(gtk::PropagationPhase::Capture);
            let weak = Rc::downgrade(self);
            click.connect_pressed(move |gesture, _, x, y| {
                if let Some(t) = weak.upgrade() {
                    let sequence = gesture.current_sequence();
                    let state = gesture.current_event_state();
                    if sequence.is_some() != touch || t.context_menu.is_visible() {
                        return;
                    }
                    // Ctrl alone explicitly opens an OSC 8 target. Other clicks
                    // retain selection and terminal mouse-reporting behavior.
                    if gesture.current_button() == 1 && link_modifiers(state) && t.open_link(x, y) {
                        t.stop_selection_drag();
                        gesture.set_state(gtk::EventSequenceState::Claimed);
                        return;
                    }
                    if gesture.current_button() == 3 && !t.reports_mouse(state) {
                        gesture.set_state(gtk::EventSequenceState::Claimed);
                        t.show_context_menu(x, y);
                        return;
                    }
                    if touch && t.reports_mouse(state) {
                        if t.press_mouse(1, (x, y), state) {
                            t.touch.replace(sequence);
                        }
                        gesture.set_state(gtk::EventSequenceState::Claimed);
                    }
                }
            });
            if touch {
                let weak = Rc::downgrade(self);
                click.connect_cancel(move |_, sequence| {
                    if let Some(t) = weak.upgrade()
                        && sequence.is_some_and(|sequence| t.held_by_touch(sequence))
                    {
                        t.release_mouse(1, t.held_modifiers());
                    }
                });
            }
            self.area.add_controller(click);
        }
        // GtkGestureClick follows a single button. Pressing another one, or
        // moving with a side button held, cancels it without a release. Report
        // each pointer button from its own events. A second finger ends the
        // gesture too, so touch is released by the events of its own finger.
        let buttons = gtk::EventControllerLegacy::new();
        buttons.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        buttons.connect_event(move |_, event| {
            let Some(t) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if event.event_type() == gdk::EventType::TouchEnd
                && t.held_by_touch(&event.event_sequence())
            {
                if let Some(position) = t.event_position(event) {
                    t.mouse_position.set(position);
                }
                t.release_mouse(1, event.modifier_state());
            }
            let Some(event) = event.downcast_ref::<gdk::ButtonEvent>() else {
                return glib::Propagation::Proceed;
            };
            let button = match event.button() {
                1 => 1,
                2 => 3,
                3 => 2,
                8 => 8,
                9 => 9,
                _ => return glib::Propagation::Proceed,
            };
            let state = event.modifier_state();
            let Some((x, y)) = t.event_position(event) else {
                return glib::Propagation::Proceed;
            };
            if button == 1 && t.touch.borrow().is_some() {
                return glib::Propagation::Stop;
            }
            if event.event_type() == gdk::EventType::ButtonRelease {
                if t.mouse_buttons.get() != 0 {
                    t.mouse_position.set((x, y));
                }
                return if t.release_mouse(button, state) {
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                };
            }
            if t.context_menu.is_visible()
                || !t.reports_mouse(state)
                || (button == 1
                    && link_modifiers(state)
                    && t.displayed_links.borrow().target_at(x, y).is_some())
            {
                // The context menu cannot take the pointer from a held button.
                return if button == 2 && t.mouse_buttons.get() != 0 {
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                };
            }
            t.press_mouse(button, (x, y), state);
            glib::Propagation::Stop
        });
        self.area.add_controller(buttons);
        let weak = Rc::downgrade(self);
        self.area.connect_unmap(move |_| {
            if let Some(t) = weak.upgrade() {
                t.release_mouse_buttons();
            }
        });
        let motion = gtk::EventControllerMotion::new();
        motion.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        motion.connect_motion(move |controller, x, y| {
            if let Some(t) = weak.upgrade()
                && !t.context_menu.is_visible()
                && t.touch.borrow().is_none()
            {
                t.mouse_position.set((x, y));
                let state = controller.current_event_state();
                t.link_modifiers_changed(link_modifiers(state));
                if t.reports_mouse(state) {
                    t.mouse(2, t.held_mouse_button(), state);
                }
            }
        });
        let weak = Rc::downgrade(self);
        motion.connect_enter(move |controller, x, y| {
            if let Some(t) = weak.upgrade() {
                t.pointer_inside.set(true);
                t.mouse_position.set((x, y));
                t.link_modifiers_changed(link_modifiers(controller.current_event_state()));
            }
        });
        let weak = Rc::downgrade(self);
        motion.connect_leave(move |_| {
            if let Some(t) = weak.upgrade() {
                t.pointer_inside.set(false);
                // While a primary, middle or secondary button is held, GTK sends
                // no leave until a popover takes the pointer. After any leave,
                // the physical releases go elsewhere. The leave also comes just
                // before the last release outside the pane. A touch makes the pointer
                // leave too, but its own events report the release.
                for button in [1, 2, 3, 8, 9] {
                    if button != 1 || t.touch.borrow().is_none() {
                        t.release_mouse(button, t.held_modifiers());
                    }
                }
                t.refresh_link_hover();
            }
        });
        self.area.add_controller(motion);
    }
    pub(super) fn install_selection(self: &Rc<Self>) {
        let click = gtk::GestureClick::new();
        click.set_button(1);
        let weak = Rc::downgrade(self);
        click.connect_pressed(move |gesture, presses, x, y| {
            if let Some(t) = weak.upgrade() {
                t.stop_selection_drag();
                if t.context_menu.is_visible() || t.reports_mouse(gesture.current_event_state()) {
                    return;
                }
                t.drag_kinetic_scrolling
                    .set(Some(t.scroller.is_kinetic_scrolling()));
                t.scroller.set_kinetic_scrolling(false);
                // Stop GTK's animation and reset its retained overshoot before
                // selection autoscroll takes over. Otherwise pointer motion can
                // restart the spring and pull the viewport back to the edge.
                let adjustment = t.scroller.vadjustment();
                adjustment.set_value(adjustment.value());
                adjustment.emit_by_name::<()>("value-changed", &[]);
                t.area.grab_focus();
                t.drag_origin.set((x, y));
                t.selection_mode.set(
                    if gesture
                        .current_event_state()
                        .contains(gdk::ModifierType::CONTROL_MASK)
                    {
                        SelectionMode::Rectangle
                    } else {
                        match (presses - 1) % 3 {
                            1 => SelectionMode::Word,
                            2 => SelectionMode::Line,
                            _ => SelectionMode::Cell,
                        }
                    },
                );
                let offset = t.session.borrow().snapshot().frame.scrollback.offset as usize;
                let cols = t.session.borrow().snapshot().frame.cols as usize;
                t.selection_anchor
                    .set(Some(offset * cols + t.cell_at(x, y)));
                t.selection.borrow_mut().take();
                let _ = t.session.borrow().clear_selection();
                if matches!(
                    t.selection_mode.get(),
                    SelectionMode::Word | SelectionMode::Line
                ) {
                    t.update_drag_selection();
                    t.send_drag_selection();
                }
                t.area.queue_draw();
            }
        });
        let drag = gtk::GestureDrag::new();
        drag.set_button(1);
        let weak = Rc::downgrade(self);
        drag.connect_drag_update(move |_, x, y| {
            if let Some(t) = weak.upgrade()
                && t.selection_anchor.get().is_some()
            {
                let (ox, oy) = t.drag_origin.get();
                // Use GTK's configured threshold to wait for intentional movement.
                if t.drag_position.get().is_none()
                    && !t.area.drag_check_threshold(
                        ox.round() as i32,
                        oy.round() as i32,
                        (ox + x).round() as i32,
                        (oy + y).round() as i32,
                    )
                {
                    return;
                }
                t.drag_position.set(Some((ox + x, oy + y)));
                t.update_drag_selection();
                t.sync_selection_scroll();
            }
        });
        let weak = Rc::downgrade(self);
        drag.connect_drag_end(move |_, x, y| {
            if let Some(t) = weak.upgrade() {
                if t.drag_position.get().is_some() {
                    let (ox, oy) = t.drag_origin.get();
                    t.drag_position.set(Some((ox + x, oy + y)));
                    t.update_drag_selection();
                }
                // Flush pending bounds before Copy can follow release, including
                // a stationary word/line selection refreshed by terminal output.
                t.send_drag_selection();
                t.stop_selection_drag();
            }
        });
        let weak = Rc::downgrade(self);
        drag.connect_cancel(move |_, _| {
            if let Some(t) = weak.upgrade() {
                t.stop_selection_drag();
            }
        });
        self.area.add_controller(click.clone());
        self.area.add_controller(drag.clone());
        click.group_with(&drag);
        let weak = Rc::downgrade(self);
        self.area.connect_unmap(move |_| {
            if let Some(t) = weak.upgrade() {
                t.stop_selection_drag();
                t.pointer_inside.set(false);
                t.refresh_link_hover();
            }
        });
    }
    pub(super) fn install_scrolling(self: &Rc<Self>, canvas: &gtk::Overlay) {
        let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::BOTH_AXES);
        scroll.set_propagation_phase(gtk::PropagationPhase::Capture);
        let scroll_steps = Rc::new(ValueCell::new(ScrollSteps::default()));
        let pending = scroll_steps.clone();
        scroll.connect_scroll_begin(move |_| pending.set(ScrollSteps::default()));
        let weak = Rc::downgrade(self);
        scroll.connect_scroll(move |controller, dx, dy| {
            if let Some(t) = weak.upgrade() {
                let state = controller.current_event_state();
                // Shift scrolls history unless the program captures it.
                // GtkScrolledWindow otherwise redirects Shift-wheel horizontally.
                if state.contains(gdk::ModifierType::SHIFT_MASK) && !t.reports_mouse(state) {
                    scroll_steps.set(ScrollSteps::default());
                    let pixels = if controller.unit() == gdk::ScrollUnit::Surface {
                        dy
                    } else {
                        dy * 3.0 * t.metrics.get().1
                    };
                    let adjustment = t.scroller.vadjustment();
                    adjustment.set_value(adjustment.value() + pixels);
                    return glib::Propagation::Stop;
                }
                let session = t.session.borrow();
                let mouse = session.mode(0);
                // A key press would dismiss a pane whose program has exited.
                if session.exited() || !mouse && !session.alternate_scroll() {
                    scroll_steps.set(ScrollSteps::default());
                    return glib::Propagation::Proceed;
                }
                drop(session);
                let (dx, dy) = if controller.unit() == gdk::ScrollUnit::Surface {
                    let (width, height) = t.metrics.get();
                    (dx / width, dy / height)
                } else {
                    (dx, dy)
                };
                let mut pending = scroll_steps.get();
                let (horizontal, vertical) = pending.take(dx, dy, mouse);
                scroll_steps.set(pending);
                if mouse {
                    for (steps, negative, positive) in [(vertical, 4, 5), (horizontal, 6, 7)] {
                        for _ in 0..steps.unsigned_abs() {
                            t.mouse(0, if steps < 0 { negative } else { positive }, state);
                        }
                    }
                } else if vertical != 0 {
                    t.clear_selection_for_key();
                    let key = if vertical < 0 { "Up" } else { "Down" };
                    for _ in 0..vertical.unsigned_abs() {
                        for action in [KeyAction::Press, KeyAction::Release] {
                            // This is for the pane under the pointer, not typing to hold.
                            t.encode_key(key, KeyLayout::default(), 0, action, "");
                        }
                    }
                }
                return glib::Propagation::Stop;
            }
            // Let GtkScrolledWindow apply its native wheel and touchpad behavior.
            glib::Propagation::Proceed
        });
        canvas.add_controller(scroll);
    }
}

#[derive(Clone, Copy, Default)]
struct ScrollSteps {
    x: f64,
    y: f64,
    mouse: bool,
}

impl ScrollSteps {
    fn take(&mut self, dx: f64, dy: f64, mouse: bool) -> (i32, i32) {
        if self.mouse != mouse {
            *self = Self {
                mouse,
                ..Self::default()
            };
        }
        let x = if mouse {
            wheel_steps(&mut self.x, dx)
        } else {
            0
        };
        (x, wheel_steps(&mut self.y, dy))
    }
}

fn wheel_steps(remainder: &mut f64, delta: f64) -> i32 {
    let total = *remainder + delta;
    *remainder = total.fract();
    (total as i32).clamp(-8, 8)
}

fn link_modifiers(modifiers: gdk::ModifierType) -> bool {
    crate::menu::shortcut_modifiers(modifiers) == gdk::ModifierType::CONTROL_MASK
}
fn selection_adjustment(
    key: gdk::Key,
    modifiers: gdk::ModifierType,
) -> Option<SelectionAdjustment> {
    use SelectionAdjustment::*;
    let shift = gdk::ModifierType::SHIFT_MASK;
    let modifiers = crate::menu::shortcut_modifiers(modifiers);
    if modifiers == shift | gdk::ModifierType::CONTROL_MASK {
        return match key {
            gdk::Key::Home => Some(Home),
            gdk::Key::End => Some(End),
            _ => None,
        };
    }
    if modifiers != shift {
        return None;
    }
    Some(match key {
        gdk::Key::Left => Left,
        gdk::Key::Right => Right,
        gdk::Key::Up => Up,
        gdk::Key::Down => Down,
        gdk::Key::Page_Up => PageUp,
        gdk::Key::Page_Down => PageDown,
        gdk::Key::Home => BeginningOfLine,
        gdk::Key::End => EndOfLine,
        _ => return None,
    })
}

fn scroll_shortcut(key: gdk::Key, modifiers: gdk::ModifierType) -> Option<bool> {
    if crate::menu::shortcut_modifiers(modifiers) != gdk::ModifierType::SHIFT_MASK {
        return None;
    }
    match key {
        gdk::Key::Page_Up => Some(true),
        gdk::Key::Page_Down => Some(false),
        _ => None,
    }
}
fn application_shortcut(
    controller: &gtk::EventControllerKey,
    shortcuts: &[(gdk::Key, gdk::ModifierType)],
) -> bool {
    controller
        .current_event()
        .and_then(|event| event.downcast::<gdk::KeyEvent>().ok())
        .is_some_and(|event| {
            shortcuts
                .iter()
                .any(|&(key, modifiers)| event.matches(key, modifiers) != gdk::KeyMatch::None)
        })
}

pub(crate) fn modifier_event(controller: &gtk::EventControllerKey) -> bool {
    controller.current_event().is_some_and(|event| {
        event
            .downcast_ref::<gdk::KeyEvent>()
            .is_some_and(|key| key.is_modifier())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wheel_steps_preserve_fractions_but_drop_excess_whole_steps() {
        let mut remainder = 0.0;
        assert_eq!(wheel_steps(&mut remainder, -0.75), 0);
        assert_eq!(wheel_steps(&mut remainder, 0.25), 0);
        assert_eq!(wheel_steps(&mut remainder, -0.75), -1);
        assert_eq!(wheel_steps(&mut remainder, 12.75), 8);
        assert_eq!(wheel_steps(&mut remainder, 0.5), 1);
    }

    #[test]
    fn hardware_keys_are_independent_and_tracking_is_bounded() {
        let mut keys = HeldKeys::default();
        let mut other_window = HeldKeys::default();
        assert_eq!(keys.press(38), KeyAction::Press);
        assert_eq!(keys.press(38), KeyAction::Repeat);
        assert_eq!(keys.press(38), KeyAction::Repeat);
        assert_eq!(keys.press(50), KeyAction::Press);
        assert_eq!(other_window.press(38), KeyAction::Press);
        assert!(keys.release(38));
        assert!(!keys.release(38));
        assert_eq!(keys.press(38), KeyAction::Press);
        assert_eq!(keys.press(50), KeyAction::Repeat);
        assert_eq!(keys.press(1023), KeyAction::Press);
        assert_eq!(keys.press(1023), KeyAction::Repeat);
        assert!(keys.release(1023));
        assert!(!keys.contains(1023));
        for unknown in [0, 1024, u32::MAX] {
            assert_eq!(keys.press(unknown), KeyAction::Press);
            assert_eq!(keys.press(unknown), KeyAction::Press);
            assert!(!keys.release(unknown));
        }
    }

    #[test]
    fn touchpad_steps_do_not_cross_between_keys_and_mouse_reports() {
        let mut steps = ScrollSteps::default();
        assert_eq!(steps.take(0.75, -0.75, true), (0, 0));
        assert_eq!(steps.take(2.0, 0.0, false), (0, 0));
        assert_eq!(steps.take(0.0, -0.5, false), (0, 0));
        assert_eq!(steps.take(0.5, -0.5, true), (0, 0));
        assert_eq!(steps.take(0.5, -0.5, true), (1, -1));
        assert_eq!(steps.take(3.0, 2.5, false), (0, 2));
    }

    #[test]
    fn history_scroll_shortcuts_require_only_shift() {
        let shift = gdk::ModifierType::SHIFT_MASK;
        assert_eq!(scroll_shortcut(gdk::Key::Page_Up, shift), Some(true));
        assert_eq!(scroll_shortcut(gdk::Key::Page_Down, shift), Some(false));
        assert_eq!(
            scroll_shortcut(gdk::Key::Page_Up, shift | gdk::ModifierType::LOCK_MASK),
            Some(true)
        );
        for extra in [
            gdk::ModifierType::CONTROL_MASK,
            gdk::ModifierType::ALT_MASK,
            gdk::ModifierType::SUPER_MASK,
            gdk::ModifierType::HYPER_MASK,
            gdk::ModifierType::META_MASK,
        ] {
            assert_eq!(scroll_shortcut(gdk::Key::Page_Up, shift | extra), None);
            assert_eq!(scroll_shortcut(gdk::Key::Page_Down, shift | extra), None);
        }
        assert_eq!(
            scroll_shortcut(gdk::Key::Page_Up, gdk::ModifierType::empty()),
            None
        );
    }

    #[test]
    fn num_lock_is_protocol_state_and_never_an_action_only_modifier() {
        let mut keyboard = KeyboardState {
            encoded: NUM_LOCK,
            ..Default::default()
        };
        let control = gdk::ModifierType::CONTROL_MASK;
        assert_eq!(
            keyboard.update(gdk::Key::a, control, KeyAction::Press),
            NUM_LOCK | CONTROL
        );
        assert!(keyboard.links_active());
        for extra in [gdk::ModifierType::META_MASK, gdk::ModifierType::HYPER_MASK] {
            assert_eq!(
                keyboard.update(gdk::Key::a, control | extra, KeyAction::Repeat),
                NUM_LOCK | CONTROL
            );
            assert!(!keyboard.links_active());
        }
        assert_eq!(
            keyboard.update(gdk::Key::a, control, KeyAction::Release),
            NUM_LOCK | CONTROL
        );
        assert!(keyboard.links_active());
        keyboard.reset();
        assert_eq!(keyboard.encoded, 0);
        assert!(!keyboard.links_active());
    }

    #[test]
    fn modifier_events_include_the_current_press_and_release_and_both_sides() {
        for (left, right, mask, encoded) in [
            (
                gdk::Key::Shift_L,
                gdk::Key::Shift_R,
                gdk::ModifierType::SHIFT_MASK,
                1,
            ),
            (
                gdk::Key::Control_L,
                gdk::Key::Control_R,
                gdk::ModifierType::CONTROL_MASK,
                2,
            ),
            (
                gdk::Key::Alt_L,
                gdk::Key::Alt_R,
                gdk::ModifierType::ALT_MASK,
                4,
            ),
            (
                gdk::Key::Super_L,
                gdk::Key::Super_R,
                gdk::ModifierType::SUPER_MASK,
                8,
            ),
        ] {
            let mut keyboard = KeyboardState::default();
            assert_eq!(
                keyboard.update(left, gdk::ModifierType::empty(), KeyAction::Press),
                encoded
            );
            assert_eq!(keyboard.update(left, mask, KeyAction::Release), 0);
            assert_eq!(
                keyboard.update(left, gdk::ModifierType::empty(), KeyAction::Press),
                encoded
            );
            assert_eq!(keyboard.update(left, mask, KeyAction::Press), encoded);
            assert_eq!(keyboard.update(right, mask, KeyAction::Press), encoded);
            assert_eq!(keyboard.update(left, mask, KeyAction::Release), encoded);
            assert_eq!(keyboard.update(right, mask, KeyAction::Release), 0);

            // A modifier can already be held when the window gains focus.
            assert_eq!(keyboard.update(right, mask, KeyAction::Press), encoded);
            assert_eq!(keyboard.update(right, mask, KeyAction::Release), encoded);
            assert_eq!(keyboard.update(left, mask, KeyAction::Release), 0);
        }
    }

    #[test]
    fn caps_lock_events_report_the_lock_state_after_each_toggle() {
        let mut keyboard = KeyboardState::default();
        let control = gdk::ModifierType::CONTROL_MASK;
        let lock = gdk::ModifierType::LOCK_MASK;
        let locked = control | lock;
        assert_eq!(
            keyboard.update(gdk::Key::Caps_Lock, control, KeyAction::Press),
            18
        );
        assert_eq!(
            keyboard.update(gdk::Key::Caps_Lock, locked, KeyAction::Release),
            18
        );
        assert_eq!(keyboard.update(gdk::Key::a, lock, KeyAction::Press), 16);
        assert_eq!(
            keyboard.update(gdk::Key::Caps_Lock, locked, KeyAction::Press),
            2
        );
        assert_eq!(
            keyboard.update(gdk::Key::Caps_Lock, locked, KeyAction::Release),
            2
        );
        // State from later non-modifier events also clears missed releases.
        assert_eq!(
            keyboard.update(gdk::Key::Shift_L, control, KeyAction::Press),
            3
        );
        assert_eq!(keyboard.update(gdk::Key::a, control, KeyAction::Press), 2);
        assert_eq!(keyboard.held, 0);
    }

    #[test]
    fn link_modifiers_follow_after_event_state_and_ignore_lock_bits() {
        let mut keyboard = KeyboardState::default();
        let control = gdk::ModifierType::CONTROL_MASK;
        keyboard.update(
            gdk::Key::Control_L,
            gdk::ModifierType::empty(),
            KeyAction::Press,
        );
        assert!(keyboard.links_active());
        keyboard.update(gdk::Key::Control_R, control, KeyAction::Press);
        keyboard.update(gdk::Key::Control_L, control, KeyAction::Release);
        assert!(keyboard.links_active());
        for extra in [
            gdk::ModifierType::SHIFT_MASK,
            gdk::ModifierType::ALT_MASK,
            gdk::ModifierType::SUPER_MASK,
            gdk::ModifierType::META_MASK,
            gdk::ModifierType::HYPER_MASK,
        ] {
            keyboard.update(gdk::Key::a, control | extra, KeyAction::Press);
            assert!(!keyboard.links_active());
        }
        keyboard.update(
            gdk::Key::a,
            control | gdk::ModifierType::LOCK_MASK,
            KeyAction::Press,
        );
        assert!(keyboard.links_active());
        keyboard.update(gdk::Key::Control_R, control, KeyAction::Release);
        assert!(!keyboard.links_active());
    }

    #[test]
    fn meta_and_hyper_sides_update_link_actions_without_changing_vt_modifiers() {
        let control = gdk::ModifierType::CONTROL_MASK;
        for (left, right, mask) in [
            (
                gdk::Key::Meta_L,
                gdk::Key::Meta_R,
                gdk::ModifierType::META_MASK,
            ),
            (
                gdk::Key::Hyper_L,
                gdk::Key::Hyper_R,
                gdk::ModifierType::HYPER_MASK,
            ),
        ] {
            let mut keyboard = KeyboardState::default();
            keyboard.update(
                gdk::Key::Control_L,
                gdk::ModifierType::empty(),
                KeyAction::Press,
            );
            assert_eq!(keyboard.update(left, control, KeyAction::Press), CONTROL);
            assert!(!keyboard.links_active());
            assert_eq!(
                keyboard.update(left, control | mask, KeyAction::Release),
                CONTROL
            );
            assert!(keyboard.links_active());
            keyboard.update(left, control, KeyAction::Press);
            keyboard.update(right, control | mask, KeyAction::Press);
            keyboard.update(left, control | mask, KeyAction::Release);
            assert!(!keyboard.links_active());
            assert_eq!(
                keyboard.update(right, control | mask, KeyAction::Release),
                CONTROL
            );
            assert!(keyboard.links_active());
            // Infer the opposite side when focus arrived after its press.
            keyboard.update(right, control | mask, KeyAction::Press);
            keyboard.update(right, control | mask, KeyAction::Release);
            assert!(!keyboard.links_active());
            keyboard.update(left, control | mask, KeyAction::Release);
            assert!(keyboard.links_active());
        }
    }
}
