//! Keys typed after New Tab, Split, Close Pane, Close Tab, or Quit, until the outcome is known.
//!
//! A window holds one queue of keys, all for the place its latest action leads to. Once no
//! action can change that place, it receives the whole queue before GTK handles another
//! event. If the place becomes unclear, the queue is discarded with the rest of its line, so
//! that no command runs in part.
//!
//! Text being composed belongs to the line where its composition started. One input method
//! composes for the whole window, so that a composition continues in the place that an action
//! leads to. Choosing that action or moving the focus ends an earlier composition. Its text
//! goes to the terminal where it started, or is discarded with its held line.
use super::dialogs::Closing;
use super::*;
use crate::client::control::CommandOutput;
use crate::terminal::{HeldKey, HoldInput};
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
    /// Whether text is being composed, which continues its line however long it takes.
    composing: bool,
    /// Whether that text follows the queue.
    composes_held: bool,
    /// An alert received the start of that line, and the user was not told.
    unreported: bool,
    /// Composes text for the whole window, so that a composition can follow its line.
    pub(super) im: gtk::IMMulticontext,
    /// The terminal, if any, that gets what the input method commits as its composition ends.
    ending: Option<Option<Rc<Terminal>>>,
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
        let continues =
            (self.discarding).is_some_and(|last| self.composing || last.elapsed() < TYPING_PAUSE);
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
    fn redirects(&self, pane: PaneRef) -> bool {
        let focus = self.focus_serial();
        (self.held.borrow().actions.iter()).any(|action| match action.closing {
            Some(closing) => self.closes(closing, Some(pane)),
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
        let mut discarded = false;
        if let Some(pane) = &active
            && closing.is_none_or(|closing| self.closes(closing, Some(pane.id)))
        {
            // Text being composed there is not for the place that the action leads to.
            discarded = self.end_composing(Some(pane));
            self.compose_held();
        } else if active.is_none() {
            discarded = self.end_composing(None);
        }
        // Earlier keys were for another place.
        let mut held = self.held.borrow_mut();
        discarded |= held.discard();
        let id = held.next_id();
        held.actions.push(Action { id, closing, focus });
        drop(held);
        if discarded {
            self.report_discarded();
        }
        Some(id)
    }
    /// Deliver or discard the queue, unless another action still decides where it goes.
    /// `outcome` is nothing if the action failed, or else the pane it created, if any.
    pub(super) fn finish_action(self: &Rc<Self>, id: u64, outcome: Option<Option<PaneRef>>) {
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
        let pending = !held.keys.is_empty() || held.composes_held;
        if (known || !pending) && self.undecided(&held, shown).is_some() {
            return;
        }
        drop(held);
        if let Some(pane) = active.as_ref().filter(|pane| pane.area.has_focus()) {
            pane.sync_input_purpose();
        }
        let mut held = self.held.borrow_mut();
        // The window chose the pane that takes over from a closed one.
        let took_over = held.closing && held.pane.is_none_or(|pane| self.pane(pane).is_err());
        let focus = self.focus_widget();
        let shown_area = (active.as_ref()).map(|pane| pane.area.clone().upcast::<gtk::Widget>());
        let pane = active.filter(|pane| {
            known
                && (shown == held.pane || took_over)
                && focus.as_ref() == Some(pane.area.upcast_ref())
        });
        if let Some(pane) = pane {
            let keys = std::mem::take(&mut held.keys);
            // What is still being composed follows them.
            held.composes_held = false;
            drop(held);
            for key in keys {
                pane.send_key(&key);
            }
        } else {
            let mut lost = held.discard();
            let ends = held.composes_held || focus.as_ref() != shown_area.as_ref();
            drop(held);
            if ends {
                lost |= self.end_composing(None);
                if focus.is_some() && focus == shown_area {
                    self.held.borrow().im.clone().focus_in();
                }
            }
            if lost {
                self.report_discarded();
            }
        }
    }
    /// Compose for the place that an action leads to, which a password prompt at the focus
    /// says nothing about.
    fn compose_held(&self) {
        let im = self.held.borrow().im.clone();
        im.set_input_hints(gtk::InputHints::NONE);
        im.set_input_purpose(gtk::InputPurpose::FreeForm);
        im.focus_in();
    }
    /// Stop composing. `terminal` gets the text, unless it is part of a held or discarded
    /// line. That line is discarded, and this returns true.
    fn end_composing(&self, terminal: Option<&Rc<Terminal>>) -> bool {
        let mut held = self.held.borrow_mut();
        let im = held.im.clone();
        let lost = held.composing && (held.composes_held || held.discarding.is_some());
        held.ending = Some(terminal.filter(|_| !lost).cloned());
        drop(held);
        im.focus_out();
        im.reset();
        let mut held = self.held.borrow_mut();
        held.ending = None;
        held.composing = false;
        held.composes_held = false;
        if lost {
            held.keys.clear();
            held.discarding = Some(Instant::now());
        }
        lost
    }
    /// The focus leaves a terminal. A composition for the place that an action leads to stays
    /// if the window moves the focus there or the terminal `closes`.
    pub(super) fn composing_leaves(&self, terminal: &Rc<Terminal>, closes: bool) {
        let held = self.held.borrow();
        let stays = held.composes_held
            && held.focus == self.focus_serial()
            && (closes || self.presenting.get() || self.changing.get());
        drop(held);
        if !stays && self.end_composing(Some(terminal)) {
            self.report_discarded();
        }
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
            }
            self.compose_held();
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

    fn composition_changed(&self, composing: bool) {
        if self.held.borrow().ending.is_some() {
            return;
        }
        let pane = self.active_pane().filter(|pane| pane.area.has_focus());
        let pane = pane.map(|pane| pane.id);
        let mut held = self.held.borrow_mut();
        held.continues_discarded(false);
        let begins = composing && !held.composing;
        held.composing = composing;
        if begins {
            let undecided = self.undecided(&held, pane);
            held.composes_held = undecided.is_some();
            if let Some(closing) = undecided
                && held.keys.is_empty()
            {
                (held.focus, held.pane, held.closing) = (self.focus_serial(), pane, closing);
            }
        }
    }

    /// Hold keys typed outside a terminal, which would otherwise reach a button or a row there.
    /// Terminals hold their own.
    pub(super) fn hold_window_keys(self: &Rc<Self>) {
        let im = self.held.borrow().im.clone();
        im.set_client_widget(Some(&self.window));
        let weak = Rc::downgrade(self);
        im.connect_commit(move |im, text| {
            if let Some(ui) = weak.upgrade() {
                let ending = ui.held.borrow().ending.clone();
                if let Some(terminal) = ending {
                    terminal.inspect(|terminal| terminal.commit(text, false));
                    return;
                }
                let pane = (ui.active_pane()).filter(|pane| pane.area.has_focus());
                if let Some(pane) = pane {
                    pane.commit(text, true);
                } else {
                    ui.hold_key(None, &|| HeldKey::from_text(text));
                }
                // What is composed next can follow without a change to none.
                ui.held.borrow_mut().composing = false;
                ui.composition_changed(!im.preedit_string().0.is_empty());
            }
        });
        let weak = Rc::downgrade(self);
        im.connect_preedit_changed(move |im| {
            if let Some(ui) = weak.upgrade() {
                ui.composition_changed(!im.preedit_string().0.is_empty());
            }
        });
        let weak = Rc::downgrade(self);
        im.connect_preedit_start(move |_| {
            if let Some(ui) = weak.upgrade() {
                ui.controller.borrow_mut().typed();
            }
        });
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
            let Some(key) = ui.keyboard.borrow().held_key(keys, key) else {
                return false;
            };
            let composes = key.plain().is_some() && ui.undecided(&ui.held.borrow(), None).is_some();
            if composes {
                ui.compose_held();
            }
            composes && (keys.current_event()).is_some_and(|event| im.filter_keypress(&event))
                || ui.hold_key(None, &|| key.clone())
        };
        let pressed = hold.clone();
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |keys, key, _, _| {
            if let Some(ui) = weak.upgrade().filter(|ui| !ui.passes_input()) {
                ui.key_pressed();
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
    fn redirects(&self, pane: PaneRef) -> bool {
        self.upgrade().is_some_and(|ui| ui.redirects(pane))
    }
    fn focus_enters(&self) {
        if let Some(ui) = self.upgrade() {
            ui.held.borrow().im.clone().focus_in();
        }
    }
    fn focus_leaves(&self, terminal: &Rc<Terminal>) {
        if let Some(ui) = self.upgrade() {
            ui.composing_leaves(terminal, false);
        }
    }
}
