//! Keys typed after New Tab, Split, Close Pane, Close Tab, or Quit, until the outcome is known.
//!
//! A window holds one queue of keys, all for the place its latest action leads to. Once no
//! action can change that place, it receives the whole queue before GTK handles another
//! event. If the place becomes unclear, the queue is discarded with the rest of its line, so
//! that no command runs in part.
use super::dialogs::Closing;
use super::*;
use crate::client::control::CommandOutput;
use crate::terminal::HeldKey;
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
    /// A confirmation received the start of that line, and the user was not told.
    unreported: bool,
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
        let continues = (self.discarding).is_some_and(|last| last.elapsed() < TYPING_PAUSE);
        self.discarding = (continues && !ends_line).then(Instant::now);
        continues
    }
}

impl Ui {
    /// Whether pending actions decide where keys typed in `pane` go, and close that pane.
    fn undecided(&self, held: &HeldInput, pane: Option<PaneRef>) -> Option<bool> {
        let focus = self.focus_serial();
        let closes = |closing: Closing| match closing {
            Closing::Pane(id) => pane == Some(id),
            // An input method can commit text while the terminal is being removed.
            Closing::Tab(id) => self.tabs.try_borrow().is_ok_and(|tabs| {
                (tabs.iter().find(|tab| tab.id == id))
                    .is_some_and(|tab| pane.is_some_and(|pane| tab.panes.contains_key(&pane)))
            }),
            Closing::Quit => pane.is_some(),
        };
        let closed = held.actions.iter().filter_map(|a| a.closing).any(closes);
        // Closing leaves the focus in a search field or the sidebar, unlike a new pane.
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
    /// Discard a paste that must not reach the focus now, along with its whole line.
    pub(super) fn discard_paste(&self, pane: Option<PaneRef>) -> bool {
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
        let mut held = self.held.borrow_mut();
        if closing.is_some() && held.actions.iter().any(|a| a.closing == closing) {
            return None;
        }
        // Earlier keys were for another place.
        let discarded = held.discard();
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
        if held.keys.is_empty() {
            return;
        }
        let mut known = outcome.is_some() && held.focus == self.focus_serial();
        if let Some(Some(created)) = outcome
            && action.focus == held.focus
        {
            known &= shown == Some(created);
            (held.pane, held.closing) = (Some(created), false);
        }
        if known && self.undecided(&held, shown).is_some() {
            return;
        }
        // The window chose the pane that takes over from a closed one.
        let took_over = held.closing && self.pane(held.pane).is_err();
        if let Some(pane) = active.filter(|_| known && (shown == held.pane || took_over)) {
            let keys = std::mem::take(&mut held.keys);
            drop(held);
            for key in keys {
                pane.send_key(&key);
            }
        } else if held.discard() {
            drop(held);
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
    /// Text typed in a confirmation does nothing there, so the rest of its line, typed after
    /// the confirmation closes, must not run either.
    pub(super) fn typed_in_confirmation(&self, key: gdk::Key) {
        let mut held = self.held.borrow_mut();
        if matches!(
            key,
            gdk::Key::Return | gdk::Key::KP_Enter | gdk::Key::Escape
        ) {
            held.discarding = None;
        } else if held.continues_discarded(false)
            // A lone Space answers the confirmation.
            || key.to_unicode().is_some_and(|c| !c.is_control() && c != ' ')
        {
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
            ui.finish_action(id, created.map(Some));
        });
        // Creating a pane counts as moving, so that a later one takes the focus instead.
        let focus = self.focus_serial();
        if let Some(action) = (self.held.borrow_mut().actions.iter_mut()).find(|a| a.id == id) {
            action.focus = focus;
        }
    }

    /// Hold keys that would reach other widgets, such as a search field, while a new pane is
    /// about to take the focus. Terminals hold their own, after input methods.
    pub(super) fn hold_window_keys(self: &Rc<Self>) {
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        let hold = move |keys: &gtk::EventControllerKey, key| {
            let Some(ui) = weak.upgrade() else {
                return false;
            };
            if ui.focus_widget().is_some_and(|focus| {
                focus.is::<crate::terminal_canvas::TerminalCanvas>()
                    || focus.ancestor(gtk::Popover::static_type()).is_some()
                    || focus.ancestor(adw::Dialog::static_type()).is_some()
            }) {
                return false;
            }
            let key = ui.keyboard.borrow().held_key(keys, key);
            key.is_some_and(|key| ui.hold_key(None, &|| key.clone()))
        };
        let pressed = hold.clone();
        keys.connect_key_pressed(move |keys, key, _, _| pressed(keys, key).into());
        keys.connect_key_released(move |keys, key, _, _| {
            hold(keys, key);
        });
        self.window.add_controller(keys);
    }
}
