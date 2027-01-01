//! Keys typed after New Tab, Split, Close Pane, Close Tab, or Quit, until the outcome is known.
//!
//! A window holds one queue of keys, all for the place its latest action leads to. Once no
//! action can change that place, it receives the whole queue before GTK handles another
//! event. If the place becomes unclear, the queue is discarded with the rest of its line, so
//! that no command runs in part.
//!
//! Text being composed belongs to the line where its composition started. A terminal's input
//! method therefore only composes for that terminal, and the window's own one for a place that
//! an action still decides. A composition cannot move, so its held line is discarded with it
//! if the focus or the action ends it.
use super::dialogs::Closing;
use super::*;
use crate::client::control::CommandOutput;
use crate::terminal::{HeldKey, HoldInput, MODIFIED};
use std::time::Instant;

/// How long typing pauses before it no longer continues a discarded line.
const TYPING_PAUSE: Duration = Duration::from_secs(1);
/// How long keys are held before the window says so. Every request ends by itself later.
const SLOW: Duration = Duration::from_secs(2);

/// A pending action, which closes something or creates a pane.
struct Action {
    id: u64,
    closing: Option<Closing>,
    /// Where the user was when they chose it.
    focus: u64,
}

#[derive(Default)]
pub(super) struct HeldInput {
    next: u64,
    actions: Vec<Action>,
    keys: Vec<HeldKey>,
    /// Where the user typed the keys: the focus serial, the terminal, and whether a pending
    /// action closes that terminal.
    focus: u64,
    pane: Option<PaneRef>,
    closing: bool,
    /// The last key of a line that is being discarded.
    discarding: Option<Instant>,
    /// Whether the focus is composing text, which continues its line however long it takes.
    composing: bool,
    /// An alert received the start of that line, and the user was not told.
    unreported: bool,
    /// Composes text for the place that an action decides.
    im: Option<gtk::IMMulticontext>,
    /// Whether it does so instead of the terminal that has the focus.
    replaces_im: bool,
    composition: Composition,
    /// How many keys any input method is handling for this window, if input is held or
    /// discarded. That time is not a pause in typing.
    filtering: u32,
    /// How many keys the window's input method is handling, each while it handles the one before.
    handling: u32,
    /// Whether something happened meanwhile that discards the line.
    interrupted: bool,
    /// Whether that was a later key.
    overtaken: bool,
}

/// Text that the window's input method composes. IBus can drop it at any time.
#[derive(Default)]
struct Composition {
    /// Whether text is shown now.
    shown: bool,
    /// Whether text was shown that was neither committed nor removed by the user.
    uncommitted: bool,
    /// The text shown last.
    text: String,
    /// Keys that remove shown text, until it changes. That can follow the next key.
    removals: u32,
    /// The character of the latest key.
    key: Option<char>,
}
impl Composition {
    fn key_pressed(&mut self, key: gdk::Key) {
        // Delete usually has nothing to remove, since text is composed before the cursor.
        let removes = matches!(key, gdk::Key::BackSpace | gdk::Key::Escape);
        self.removals += u32::from(removes && self.shown);
        self.key = key.to_unicode();
    }
    /// The shown text changed. Returns whether earlier text was lost.
    fn changed(&mut self, text: &str) -> bool {
        let shown = !text.is_empty();
        let lost = shown && self.dropped();
        if shown {
            text.clone_into(&mut self.text);
        }
        self.shown = shown;
        self.uncommitted = shown || self.uncommitted && self.removals == 0;
        self.removals = if shown {
            self.removals.saturating_sub(1)
        } else {
            0
        };
        lost
    }
    /// The input method committed text. Returns whether earlier text was lost, and this is
    /// only the key that followed it, such as Space.
    fn committed(&mut self, text: &str) -> bool {
        let key = self.key.is_some_and(|key| text.chars().eq([key]));
        let lost = key && text != self.text && self.dropped();
        self.uncommitted = false;
        lost
    }
    /// Whether text went away by itself. It can still be committed until the next key.
    fn dropped(&self) -> bool {
        self.uncommitted && !self.shown
    }
    /// Whether a key that the input method does not take would precede or skip text.
    fn unsettled(&self) -> bool {
        self.shown || self.uncommitted
    }
}
impl HeldInput {
    fn next_id(&mut self) -> u64 {
        self.next += 1;
        self.next
    }
    /// Drop the queue, and the rest of its line if that is still being typed.
    fn discard(&mut self) -> bool {
        let Some(last) = self.keys.iter().rfind(|key| !key.is_release()) else {
            return false;
        };
        if !last.ends_line() {
            self.discarding = Some(Instant::now());
        }
        self.keys.clear();
        true
    }
    /// Whether to drop a key as part of a discarded line.
    fn continues_discarded(&mut self, ends_line: bool) -> bool {
        let typing = self.composing || self.filtering > 0;
        let continues =
            (self.discarding).is_some_and(|last| typing || last.elapsed() < TYPING_PAUSE);
        self.discarding = (continues && !ends_line).then(Instant::now);
        continues
    }
}

impl Ui {
    /// Whether a close action removes `pane`, or without one, the widget that has the focus.
    fn closes(&self, closing: Closing, pane: Option<PaneRef>) -> bool {
        // An input method can commit text while the terminal is being removed.
        let Ok(tabs) = self.tabs.try_borrow() else {
            return false;
        };
        let focus = self.focus_widget().filter(|_| pane.is_none());
        let focused = |widget: &gtk::Widget| {
            (focus.as_ref()).is_some_and(|focus| focus == widget || focus.is_ancestor(widget))
        };
        match closing {
            Closing::Pane(id) => {
                let Some(tab) = tabs.iter().find(|tab| tab.panes.contains_key(&id)) else {
                    return pane == Some(id);
                };
                pane == Some(id)
                    || focused(tab.panes[&id].root.upcast_ref())
                    || tab.panes.len() == 1 && focused(tab.row.upcast_ref())
            }
            Closing::Tab(id) => tabs.iter().find(|tab| tab.id == id).is_some_and(|tab| {
                pane.is_some_and(|pane| tab.panes.contains_key(&pane))
                    || focused(tab.content.upcast_ref())
                    || focused(tab.row.upcast_ref())
            }),
            Closing::Quit => !self.focus_edits_text(),
        }
    }
    /// Whether pending actions send what is typed in `pane` elsewhere.
    fn redirects(&self, held: &HeldInput, pane: Option<PaneRef>) -> bool {
        let focus = self.focus_serial();
        (held.actions.iter()).any(|action| match action.closing {
            Some(closing) => self.closes(closing, pane),
            None => action.focus == focus,
        })
    }
    /// Whether pending actions decide where keys typed in `pane` go, and close that pane or,
    /// without one, the widget that has the focus.
    fn undecided(&self, held: &HeldInput, pane: Option<PaneRef>) -> Option<bool> {
        let focus = self.focus_serial();
        let closed = held
            .actions
            .iter()
            .filter_map(|a| a.closing)
            .any(|closing| self.closes(closing, pane));
        // Closing something else leaves the focus in a search field or the sidebar, unlike a
        // new pane.
        let in_terminal = pane.is_some() || self.active.get().is_none();
        let awaited = (held.actions.iter())
            .any(|action| action.focus == focus && (action.closing.is_none() || in_terminal));
        (closed || awaited).then_some(closed)
    }
    /// Whether keys go straight to the focus. Every key asks this first.
    fn passes_input(&self) -> bool {
        let held = self.held.borrow();
        held.actions.is_empty() && held.discarding.is_none()
    }
    /// A key was pressed. Keep discarding its line while an input method handles the key.
    fn key_pressed(&self) {
        let mut held = self.held.borrow_mut();
        if held.discarding.is_some()
            && (!self.focus_edits_text() || self.undecided(&held, None).is_some())
        {
            held.continues_discarded(false);
        }
    }
    fn focus_edits_text(&self) -> bool {
        self.focus_widget()
            .is_some_and(|focus| focus.is::<gtk::Text>())
    }
    /// Take a key that must not reach the focus now. `pane` is the terminal with the focus.
    pub(super) fn hold_key(
        self: &Rc<Self>,
        pane: Option<PaneRef>,
        key: &dyn Fn() -> HeldKey,
    ) -> bool {
        if self.passes_input() {
            return false;
        }
        let key = key();
        let focus = self.focus_serial();
        let mut held = self.held.borrow_mut();
        let undecided = self.undecided(&held, pane);
        if key.layout.modifier {
            return undecided.is_some();
        }
        if key.is_release() {
            // Its press can have reached the focus before, such as for a shortcut.
            let started = !held.keys.is_empty();
            if started {
                held.keys.push(key);
            }
            return started;
        }
        // The focus is elsewhere now.
        let mut discarded = (undecided.is_none() || held.focus != focus) && held.discard();
        let taken = if undecided.is_none() && self.focus_edits_text() {
            false
        } else if held.continues_discarded(key.ends_line()) {
            discarded |= std::mem::take(&mut held.unreported);
            true
        } else if let Some(closing) = undecided {
            if held.keys.is_empty() {
                (held.focus, held.pane, held.closing) = (focus, pane, closing);
                let id = held.next_id();
                self.report_slow(id);
            }
            held.keys.push(key);
            true
        } else {
            false
        };
        drop(held);
        if discarded {
            self.report_discarded();
        }
        taken
    }
    /// Discard input that cannot be held, such as a paste, along with its whole line.
    /// Returns false if it may reach the focus.
    pub(super) fn discard_input(&self, pane: Option<PaneRef>) -> bool {
        if self.passes_input() {
            return false;
        }
        let mut held = self.held.borrow_mut();
        let undecided = self.undecided(&held, pane).is_some();
        let passes = !undecided
            && (self.focus_edits_text() || !held.discard() && !held.continues_discarded(false));
        if !passes {
            held.keys.clear();
            held.discarding = Some(Instant::now());
            drop(held);
            self.report_discarded();
        }
        !passes
    }
    /// Say that keys are held, unless the queue that started with `id` is gone by then.
    fn report_slow(self: &Rc<Self>, id: u64) {
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(SLOW, move || {
            if let Some(ui) = weak.upgrade()
                && ui.held.borrow().next == id
                && !ui.held.borrow().keys.is_empty()
            {
                ui.message("Still working. What you type is held until it finishes");
            }
        });
    }
    fn report_discarded(&self) {
        self.message("Your input was discarded, because its pane was not ready");
    }

    /// Hold keys until an action finishes. Returns nothing if the same one is pending.
    pub(super) fn begin_action(self: &Rc<Self>, closing: Option<Closing>) -> Option<u64> {
        let focus = self.focus_serial();
        if closing.is_some() && (self.held.borrow().actions.iter()).any(|a| a.closing == closing) {
            return None;
        }
        let active = self.active_pane().filter(|pane| pane.area.has_focus());
        if let Some(pane) = &active
            && closing.is_none_or(|closing| self.closes(closing, Some(pane.id)))
        {
            // Text being composed there is not for the place that the action leads to.
            pane.stop_composing(false);
        }
        // Earlier keys were for another place.
        let mut discarded = self.end_composing();
        let mut held = self.held.borrow_mut();
        discarded |= held.discard();
        let id = held.next_id();
        held.actions.push(Action { id, closing, focus });
        drop(held);
        if let Some(pane) = active {
            self.input_method(pane.id);
        }
        if discarded {
            self.report_discarded();
        }
        Some(id)
    }
    /// Deliver or discard the queue, unless another action still decides where it goes.
    /// `outcome` is nothing if the action failed, or else the pane it created, if any.
    pub(super) fn finish_action(self: &Rc<Self>, id: u64, outcome: Option<Option<PaneRef>>) {
        self.interrupt();
        let active = self.active_pane();
        let shown = active.as_ref().map(|pane| pane.id);
        let mut held = self.held.borrow_mut();
        let Some(index) = held.actions.iter().position(|action| action.id == id) else {
            return;
        };
        let action = held.actions.remove(index);
        let mut known = outcome.is_some() && held.focus == self.focus_serial();
        if let Some(Some(created)) = outcome
            && action.focus == held.focus
        {
            known &= shown == Some(created);
            (held.pane, held.closing) = (Some(created), false);
        }
        let redirects = self.redirects(&held, shown);
        drop(held);
        let composing = !redirects && self.end_composing();
        let mut held = self.held.borrow_mut();
        if !composing && (known || held.keys.is_empty()) && self.undecided(&held, shown).is_some() {
            return;
        }
        // The window chose the pane that takes over from a closed one.
        let took_over = held.closing && held.pane.is_none_or(|pane| self.pane(pane).is_err());
        let focus = self.focus_widget();
        let pane = active.filter(|pane| {
            known
                && !composing
                && (shown == held.pane || took_over)
                && focus.as_ref() == Some(pane.area.upcast_ref())
        });
        if let Some(pane) = pane {
            let keys = std::mem::take(&mut held.keys);
            drop(held);
            for key in keys {
                pane.send_key(&key);
            }
        } else if held.discard() || composing {
            drop(held);
            self.report_discarded();
        }
    }
    /// The window's input method, if keys typed in `pane` are for another place.
    fn input_method(&self, pane: PaneRef) -> Option<gtk::IMMulticontext> {
        if self.held.borrow().actions.is_empty() {
            return None;
        }
        let mut held = self.held.borrow_mut();
        let im = held.im.clone()?;
        if !self.redirects(&held, Some(pane)) {
            return None;
        }
        let replaced = std::mem::replace(&mut held.replaces_im, true);
        drop(held);
        if !replaced {
            if let Ok(pane) = self.pane(pane) {
                pane.use_input_method(false);
            }
            im.focus_in();
            self.held.borrow_mut().composing = false;
        }
        Some(im)
    }
    /// Drop the queue and the rest of its line, which lost some text.
    fn discard_line(&self) {
        let mut held = self.held.borrow_mut();
        held.keys.clear();
        held.discarding = Some(Instant::now());
    }
    /// Let an input method handle a key while input is held or discarded.
    fn filter(&self, im: &gtk::IMMulticontext, event: &gdk::Event) -> bool {
        self.held.borrow_mut().filtering += 1;
        let used = im.filter_keypress(event);
        let mut held = self.held.borrow_mut();
        // Closing the window resets this.
        held.filtering = held.filtering.saturating_sub(1);
        if held.discarding.is_some() {
            held.discarding = Some(Instant::now());
        }
        used
    }
    /// Let the window's input method `im` handle a key. Returns whether the key needs nothing
    /// more. Other events can run meanwhile, and any that matter to the line discard it.
    fn compose(&self, im: &gtk::IMMulticontext, key: gdk::Key, event: &gdk::Event) -> bool {
        let pressed = (event.downcast_ref::<gdk::KeyEvent>()).is_some_and(|event| {
            event.event_type() == gdk::EventType::KeyPress && !event.is_modifier()
        });
        if !pressed {
            return im.filter_keypress(event);
        }
        if self.held.borrow().composition.dropped() {
            self.lose_composition();
        }
        let focus = self.focus_serial();
        let mut held = self.held.borrow_mut();
        held.composition.key_pressed(key);
        held.handling += 1;
        drop(held);
        let used = self.filter(im, event);
        if self.held.borrow().handling == 0 {
            return true; // The window closed.
        }
        if self.focus_serial() != focus {
            self.interrupt();
        }
        let mut held = self.held.borrow_mut();
        if held.handling == 1 && held.interrupted {
            let abandoned = !held.replaces_im && held.composition.unsettled();
            drop(held);
            if abandoned {
                im.reset();
            }
            let mut held = self.held.borrow_mut();
            (held.handling, held.interrupted) = (0, false);
            if abandoned {
                held.composition = Composition::default();
            }
            if !std::mem::take(&mut held.overtaken) {
                let ends_line = !used && matches!(key, gdk::Key::Return | gdk::Key::KP_Enter);
                held.discarding = (!ends_line).then(Instant::now);
            }
            return true;
        }
        held.handling -= 1;
        let (shown, unsettled) = (held.composition.shown, held.composition.unsettled());
        drop(held);
        if !used && unsettled {
            self.lose_composition();
        }
        used || shown
    }
    fn lose_composition(&self) {
        self.held.borrow_mut().composition.uncommitted = false;
        self.discard_line();
        self.report_discarded();
    }
    /// Something happened that decides where keys go or their order. If the input method is
    /// handling a key, its place in the line is unclear.
    fn interrupt(&self) {
        if self.held.borrow().handling > 0 {
            self.discard_line();
            if !std::mem::replace(&mut self.held.borrow_mut().interrupted, true) {
                self.report_discarded();
            }
        }
    }
    /// A key other than a modifier was pressed. `skips` is whether the input method does not
    /// get it, as with Ctrl.
    fn overtake(&self, skips: bool) {
        self.interrupt();
        let mut held = self.held.borrow_mut();
        held.overtaken = held.handling > 0;
        let lost = skips && held.composition.unsettled();
        drop(held);
        if lost {
            self.lose_composition();
        }
    }
    /// Stop composing text for a place that an action decides. If that loses any, discard its
    /// line and return true.
    fn end_composing(&self) -> bool {
        let Some(im) = self.held.borrow().im.clone() else {
            return false;
        };
        self.interrupt();
        let mut held = self.held.borrow_mut();
        // An interruption was reported already.
        let lost = std::mem::take(&mut held.composition).unsettled() && !held.interrupted;
        drop(held);
        if lost {
            self.discard_line();
        }
        im.focus_out();
        im.reset();
        if std::mem::take(&mut self.held.borrow_mut().replaces_im) {
            self.held.borrow_mut().composing = false;
            if let Some(pane) = self.active_pane().filter(|pane| pane.area.has_focus()) {
                pane.use_input_method(true);
            }
        }
        lost
    }
    /// Take the keys that a close action's confirmation receives. The action stays pending.
    pub(super) fn take_held(&self, id: u64) -> Vec<HeldKey> {
        let focus = self.focus_serial();
        let creating = self.awaits_pane();
        let mut held = self.held.borrow_mut();
        let latest = (held.actions.iter()).any(|a| a.id == id && a.focus == held.focus);
        if held.focus == focus && (latest || !creating) {
            std::mem::take(&mut held.keys)
        } else {
            Vec::new()
        }
    }
    /// An alert took the focus, which does not count as moving. Keys that it was not given
    /// have no clear place any more.
    pub(super) fn alert_opened(self: &Rc<Self>, alert: &adw::Dialog) {
        self.interrupt();
        let discarded = self.held.borrow_mut().discard();
        if discarded {
            self.report_discarded();
        }
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, _| {
            if let Some(ui) = weak.upgrade() {
                ui.typed_in_alert(Some(key));
            }
            glib::Propagation::Proceed
        });
        alert.add_controller(keys);
    }
    /// Text typed in an alert does nothing there, so the rest of its line, typed after the
    /// alert closes, must not run either.
    pub(super) fn typed_in_alert(&self, key: Option<gdk::Key>) {
        let mut held = self.held.borrow_mut();
        // A lone Space answers the alert. Composed text has no key.
        let text = key.is_none_or(|key| {
            (key.to_unicode()).is_some_and(|character| !character.is_control() && character != ' ')
        });
        if matches!(
            key,
            Some(gdk::Key::Return | gdk::Key::KP_Enter | gdk::Key::Escape)
        ) {
            held.discarding = None;
        } else if held.continues_discarded(false) || text && !held.actions.is_empty() {
            held.discarding = Some(Instant::now());
            held.unreported = true;
        }
    }
    /// Whether the user waits for a pane they are creating.
    pub(super) fn awaits_pane(&self) -> bool {
        let focus = self.focus_serial();
        (self.held.borrow().actions.iter())
            .any(|action| action.closing.is_none() && action.focus == focus)
    }
    /// Run a command that creates a pane for the user, and hold keys for that pane.
    pub(super) fn create_pane(
        self: &Rc<Self>,
        command: Command,
        destination: Option<model::DaemonId>,
    ) {
        let id = self.begin_action(None).unwrap();
        // Leave a search field at once, since only terminals and an empty window compose and
        // hold text for the new pane.
        let previous = self.focus_widget();
        if self.window.visible_dialog().is_none() {
            let _presenting = self.presenting();
            if let Some(pane) = self.active_pane() {
                pane.area.grab_focus();
            } else {
                gtk::prelude::GtkWindowExt::set_focus(&self.window, gtk::Widget::NONE);
                let im = self.held.borrow().im.clone();
                im.inspect(|im| im.focus_in());
            }
        }
        self.command_requested(command, destination, None, None, move |ui, result| {
            let created = match result {
                Ok(result) => match result.output {
                    CommandOutput::New { pane, .. } | CommandOutput::Split { pane } => Some(pane),
                    _ => None,
                },
                Err(error) => {
                    ui.message(&error.to_string());
                    None
                }
            };
            let waiting = ui.awaits_pane();
            ui.finish_action(id, created.map(Some));
            let unmoved = waiting && !ui.awaits_pane();
            if created.is_none() && unmoved && ui.window.visible_dialog().is_none() {
                let _presenting = ui.presenting();
                ui.restore_focus(previous);
            }
        });
        // Creating a pane counts as moving, so that a later one takes the focus instead.
        let focus = self.focus_serial();
        if let Some(action) = (self.held.borrow_mut().actions.iter_mut()).find(|a| a.id == id) {
            action.focus = focus;
        }
    }

    /// Hold keys typed outside a terminal, which would otherwise reach a button or a row there.
    /// Terminals hold their own.
    pub(super) fn hold_window_keys(self: &Rc<Self>) {
        let im = gtk::IMMulticontext::new();
        im.set_client_widget(Some(&self.window));
        let weak = Rc::downgrade(self);
        im.connect_commit(move |_, text| {
            if let Some(ui) = weak.upgrade() {
                let mut held = ui.held.borrow_mut();
                let lost = held.composition.committed(text);
                if held.interrupted {
                    return;
                }
                drop(held);
                if lost {
                    ui.lose_composition();
                }
                let pane = (ui.active_pane()).filter(|pane| pane.area.has_focus());
                if let Some(pane) = pane {
                    pane.commit(text, true);
                } else {
                    ui.hold_key(None, &|| HeldKey::from_text(text));
                }
            }
        });
        let weak = Rc::downgrade(self);
        im.connect_preedit_changed(move |im| {
            let text = im.preedit_string().0;
            if let Some(ui) = weak.upgrade() {
                let lost = ui.held.borrow_mut().composition.changed(&text);
                if lost {
                    ui.lose_composition();
                    ui.held.borrow_mut().composition.changed(&text);
                }
            }
            weak.composition_changed(!text.is_empty());
        });
        self.held.borrow_mut().im = Some(im.clone());
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        let hold = move |keys: &gtk::EventControllerKey, key| {
            let Some(ui) = weak.upgrade().filter(|ui| !ui.passes_input()) else {
                return false;
            };
            if ui.focus_widget().is_some_and(|focus| {
                focus.is::<crate::terminal_canvas::TerminalCanvas>()
                    || focus.ancestor(gtk::Popover::static_type()).is_some()
                    || focus.ancestor(adw::Dialog::static_type()).is_some()
            }) {
                return false;
            }
            let Some(held) = ui.keyboard.borrow().held_key(keys, key) else {
                return false;
            };
            let composes =
                held.plain().is_some() && ui.undecided(&ui.held.borrow(), None).is_some();
            if composes {
                im.focus_in();
            }
            composes && (keys.current_event()).is_some_and(|event| ui.compose(&im, key, &event))
                || ui.hold_key(None, &|| held.clone())
        };
        let pressed = hold.clone();
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |keys, key, _, modifiers| {
            if let Some(ui) = weak.upgrade() {
                if !crate::terminal::modifier_event(keys) {
                    let skips = modifiers.intersects(MODIFIED)
                        && ui.keyboard.borrow().held_key(keys, key).is_some();
                    ui.overtake(skips);
                }
                if !ui.passes_input() {
                    ui.key_pressed();
                }
            }
            pressed(keys, key).into()
        });
        keys.connect_key_released(move |keys, key, _, _| {
            hold(keys, key);
        });
        self.window.add_controller(keys);
    }
}

impl HoldInput for std::rc::Weak<Ui> {
    fn hold(&self, pane: PaneRef, key: &dyn Fn() -> HeldKey) -> bool {
        self.upgrade()
            .is_some_and(|ui| ui.hold_key(Some(pane), key))
    }
    fn refuse_paste(&self, pane: PaneRef) -> bool {
        self.upgrade()
            .is_some_and(|ui| ui.discard_input(Some(pane)))
    }
    fn input_method(&self, pane: PaneRef) -> Option<gtk::IMMulticontext> {
        self.upgrade()?.input_method(pane)
    }
    fn compose(&self, im: &gtk::IMMulticontext, key: gdk::Key, event: &gdk::Event) -> bool {
        self.upgrade().is_some_and(|ui| ui.compose(im, key, event))
    }
    fn filter(&self, im: &gtk::IMMulticontext, event: &gdk::Event) -> bool {
        self.upgrade().is_some_and(|ui| ui.filter(im, event))
    }
    fn passes_input(&self) -> bool {
        self.upgrade().is_none_or(|ui| ui.passes_input())
    }
    fn composition_changed(&self, composing: bool) {
        if let Some(ui) = self.upgrade() {
            let mut held = ui.held.borrow_mut();
            held.continues_discarded(false);
            held.composing = composing;
        }
    }
    fn focus_moves(&self, composes: bool) -> bool {
        let Some(ui) = self.upgrade() else {
            return false;
        };
        let mut held = ui.held.borrow_mut();
        // While the window composes, the terminal keeps an unrelated earlier composition.
        let held_line = composes
            && !held.replaces_im
            && (!held.keys.is_empty() || held.continues_discarded(false));
        if held_line {
            held.keys.clear();
            held.discarding = Some(Instant::now());
        }
        held.composing = false;
        drop(held);
        if ui.end_composing() || held_line {
            ui.report_discarded();
        }
        held_line
    }
}

#[cfg(test)]
mod tests {
    use super::{Composition, HeldInput, TYPING_PAUSE};
    use gtk::gdk;

    #[test]
    fn a_slow_input_method_does_not_end_a_discarded_line() {
        let mut held = HeldInput {
            discarding: Some(std::time::Instant::now() - 2 * TYPING_PAUSE),
            filtering: 1,
            ..Default::default()
        };
        assert!(held.continues_discarded(true));
        assert!(
            !held.continues_discarded(false),
            "Enter did not end the line"
        );
        held.discarding = Some(std::time::Instant::now() - 2 * TYPING_PAUSE);
        held.filtering = 0;
        assert!(
            !held.continues_discarded(false),
            "A pause did not end the line"
        );
    }

    #[test]
    fn composed_text_that_goes_away_by_itself_is_lost() {
        let composing = || {
            let mut composition = Composition::default();
            assert!(!composition.changed("x"));
            composition
        };
        let mut dropped = composing();
        assert!(!dropped.changed(""));
        assert!(dropped.dropped());
        assert!(dropped.changed("y"), "New text hid the loss");

        // Input methods commit before or after they clear the shown text.
        for commit_first in [true, false] {
            let mut committed = composing();
            committed.key_pressed(gdk::Key::x);
            if commit_first {
                assert!(!committed.committed("x"));
            }
            committed.changed("");
            if !commit_first {
                assert!(!committed.committed("x"));
            }
            assert!(!committed.unsettled());
        }

        let mut dropped = composing();
        dropped.key_pressed(gdk::Key::space);
        dropped.changed("");
        assert!(dropped.committed(" "), "The next key hid the loss");

        let mut dropped = composing();
        dropped.key_pressed(gdk::Key::Return);
        dropped.changed("");
        assert!(dropped.unsettled(), "Enter does not remove text");

        // The input method can clear the text after the next key.
        for next in [None, Some(gdk::Key::a), Some(gdk::Key::BackSpace)] {
            let mut removed = composing();
            removed.key_pressed(gdk::Key::BackSpace);
            if let Some(next) = next {
                removed.key_pressed(next);
            }
            removed.changed("");
            assert!(!removed.unsettled());
        }

        let mut shortened = composing();
        shortened.key_pressed(gdk::Key::BackSpace);
        shortened.changed("y");
        shortened.changed("");
        assert!(shortened.unsettled(), "An earlier Backspace hid the loss");
    }
}
