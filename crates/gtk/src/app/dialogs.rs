//! Commands and dialogs for tab and application lifecycle.
use super::*;
use crate::client::control::CommandOutput;
use crate::terminal::HeldKey;

/// Build a dialog whose "confirm" response is destructive and whose default is to cancel.
pub(crate) fn destructive_dialog(heading: &str, body: &str, action: &str) -> adw::AlertDialog {
    let dialog = adw::AlertDialog::new(Some(heading), Some(body));
    dialog.add_responses(&[("cancel", "Cancel"), ("confirm", action)]);
    dialog.set_response_appearance("confirm", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    dialog
}

/// Present a dialog from [`destructive_dialog`]. Without a chosen focus, Libadwaita
/// focuses the destructive button in short windows, where the buttons scroll.
pub(crate) fn present_destructive(dialog: &adw::AlertDialog, parent: &impl IsA<gtk::Widget>) {
    present(dialog, parent, &dialog.default_widget().unwrap());
}

/// Keys pressed before a dialog can receive them.
#[derive(Default)]
struct EarlyInput {
    text: String,
    activate: bool,
    move_focus: Option<gtk::DirectionType>,
    /// Enter and Tab end the input: later keys would act on the outcome or another widget.
    ended: bool,
}
impl EarlyInput {
    /// Record a key. Returns false for one that does not act on the dialog.
    fn press(&mut self, key: gdk::Key, shift: bool, is_button: bool) -> bool {
        let enter = matches!(key, gdk::Key::Return | gdk::Key::KP_Enter);
        match key {
            _ if self.ended => {}
            gdk::Key::Tab | gdk::Key::ISO_Left_Tab => {
                self.move_focus = Some(if shift {
                    gtk::DirectionType::TabBackward
                } else {
                    gtk::DirectionType::TabForward
                });
                self.ended = true;
            }
            _ if enter && !shift => {
                self.activate = true;
                self.ended = true;
            }
            gdk::Key::space | gdk::Key::KP_Space if is_button && !shift => {
                self.activate = true;
                self.ended = true;
            }
            _ => match key.to_unicode().filter(|c| !c.is_control()) {
                Some(character) => self.text.push(character),
                None => return false,
            },
        }
        true
    }
}

/// Present a dialog, focus a widget in it, and keep the keys pressed meanwhile for it.
///
/// Libadwaita maps the content two frames after the dialog, and may move it to a bottom
/// sheet in between. Changing the content or its focus until then can go wrong, so only
/// record keys, and enter them once the widget has the focus. Escape closes at once.
pub(super) fn present(
    dialog: &impl IsA<adw::Dialog>,
    parent: &impl IsA<gtk::Widget>,
    focus: &impl IsA<gtk::Widget>,
) {
    present_with(dialog, parent, focus, &[], |_| {});
}

/// Present a dialog as [`present`] does, for a user who has already typed `held`. Calls
/// `typed` for each key kept for the dialog.
fn present_with(
    dialog: &impl IsA<adw::Dialog>,
    parent: &impl IsA<gtk::Widget>,
    focus: &impl IsA<gtk::Widget>,
    held: &[HeldKey],
    typed: impl Fn(gdk::Key) + 'static,
) {
    let dialog = dialog.as_ref();
    let is_button = focus.is::<gtk::Button>();
    let mut input = EarlyInput::default();
    let mut dismissed = false;
    for (key, shift) in held.iter().filter_map(HeldKey::plain) {
        typed(key);
        if key == gdk::Key::Escape && !shift && !input.ended {
            dismissed = true;
            input.ended = true;
        } else {
            input.press(key, shift, is_button);
        }
    }
    let input = Rc::new(RefCell::new(input));
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let opening = dialog.downgrade();
    let recorded = input.clone();
    keys.connect_key_pressed(move |_, key, _, modifiers| {
        if modifiers.intersects(
            gdk::ModifierType::CONTROL_MASK
                | gdk::ModifierType::ALT_MASK
                | gdk::ModifierType::SUPER_MASK,
        ) {
            return glib::Propagation::Proceed;
        }
        typed(key);
        let shift = modifiers.contains(gdk::ModifierType::SHIFT_MASK);
        if key == gdk::Key::Escape && !shift {
            if let Some(dialog) = opening.upgrade() {
                dialog.close();
            }
            return glib::Propagation::Stop;
        }
        recorded.borrow_mut().press(key, shift, is_button).into()
    });
    let remove = |keys: &gtk::EventControllerKey| {
        if let Some(widget) = keys.widget() {
            widget.remove_controller(keys);
        }
    };
    let closing = keys.clone();
    dialog.connect_closed(move |_| remove(&closing));
    let recording = keys.clone();
    focus.as_ref().connect_map(move |widget| {
        let (widget, keys, input) = (widget.downgrade(), recording.clone(), input.clone());
        // Libadwaita focuses the widget after mapping it. Run before later keys arrive.
        glib::idle_add_local_full(glib::Priority::HIGH, move || {
            remove(&keys);
            // Resizing can map the widget again. Never enter these keys then.
            let input = input.take();
            if let Some(widget) = widget.upgrade()
                && let Some(focus) = widget.root().and_then(|root| root.focus())
                && (focus == widget || focus.is_ancestor(&widget))
            {
                enter_early_input(&focus, &input);
            }
            glib::ControlFlow::Break
        });
    });
    dialog.present(Some(parent));
    dialog.set_focus(Some(focus));
    if let Some(window) = dialog.root() {
        // A dialog behind this one keeps the focus for now, and the window never sees
        // keys sent to a dialog.
        window
            .focus()
            .and_then(|focus| focus.ancestor(adw::Dialog::static_type()))
            .unwrap_or_else(|| window.upcast())
            .add_controller(keys);
    }
    if dismissed {
        dialog.close();
    }
}

/// Replace the selection, then activate or leave the widget, as in an open dialog.
fn enter_early_input(focus: &gtk::Widget, input: &EarlyInput) {
    let text = focus.downcast_ref::<gtk::Text>();
    if let Some(text) = text
        && !input.text.is_empty()
    {
        text.delete_selection();
        let mut position = text.position();
        text.insert_text(&input.text, &mut position);
        text.set_position(position);
    }
    if let Some(direction) = input.move_focus {
        focus.emit_move_focus(direction);
    }
    if input.activate {
        // GTK delays activating a button, and ignores repeated presses meanwhile.
        match text {
            Some(text) => text.emit_activate(),
            None => {
                focus.activate();
            }
        }
    }
}

/// What a close action stops.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Closing {
    Pane(PaneRef),
    Tab(TabRef),
    Quit,
}
impl Closing {
    fn dialog(self) -> adw::AlertDialog {
        let (label, body) = match self {
            Self::Pane(_) => (
                "Close Pane",
                "Closing this pane will stop its running processes",
            ),
            Self::Tab(_) => (
                "Close Tab",
                "Closing this tab will stop the processes in all its panes",
            ),
            Self::Quit => (
                "Quit Gmux",
                "The local daemon and all of its terminals will stop, including terminals used by other clients. Remote terminals will keep running",
            ),
        };
        destructive_dialog(&format!("{label}?"), body, label)
    }
}

impl Ui {
    pub(super) fn request_close(self: &Rc<Self>, id: PaneRef) {
        self.confirm_if_busy(Closing::Pane(id), vec![id]);
    }
    pub(super) fn request_close_tab(self: &Rc<Self>, id: TabRef) {
        let panes: Vec<_> = self
            .tabs
            .borrow()
            .iter()
            .find(|t| t.id == id)
            .map(|t| t.panes.keys().copied().collect())
            .unwrap_or_default();
        if !panes.is_empty() {
            self.confirm_if_busy(Closing::Tab(id), panes);
        }
    }
    pub(super) fn request_quit(self: &Rc<Self>) {
        if !self.sessions.borrow().local_connected() {
            self.save_session();
            self.app.quit();
            return;
        }
        let panes: Vec<_> = self
            .tabs
            .borrow()
            .iter()
            .filter(|t| self.sessions.borrow().is_local(t.id))
            .flat_map(|t| t.panes.keys().copied())
            .collect();
        self.confirm_if_busy(Closing::Quit, panes);
    }

    /// Close a target, or ask first if it is busy.
    ///
    /// The daemon answers the first check at once, but may finish saving before it closes
    /// anything. It checks again then, since a job can have started, including in panes
    /// that this window does not show yet.
    fn confirm_if_busy(self: &Rc<Self>, closing: Closing, panes: Vec<PaneRef>) {
        let focus = self.focus_serial();
        // A repeated shortcut must not ask twice.
        let Some(action) = self.begin_action(Some(closing)) else {
            return;
        };
        if panes.is_empty() {
            return self.close_if_idle(closing, action, focus);
        }
        self.request_busy(InternalRequest::Busy { panes }, move |ui, result| {
            if let Ok(false) = result {
                ui.close_if_idle(closing, action, focus);
            } else {
                ui.finish_closing(closing, action, focus, result.map(|busy| !busy));
            }
        });
    }
    fn close_if_idle(self: &Rc<Self>, closing: Closing, action: u64, focus: u64) {
        self.close(closing, true, move |ui, result| {
            ui.finish_closing(closing, action, focus, result);
        });
    }
    /// Ask whether to close a target that was left open because it is busy.
    fn finish_closing(
        self: &Rc<Self>,
        closing: Closing,
        action: u64,
        focus: u64,
        closed: anyhow::Result<bool>,
    ) {
        if let Ok(false) = closed {
            let dialog = closing.dialog();
            let weak = Rc::downgrade(self);
            dialog.connect_response(None, move |_, response| {
                let Some(ui) = weak.upgrade() else { return };
                if response == "confirm" {
                    ui.close(closing, false, move |ui, result| {
                        ui.finish_closing(closing, action, focus, result);
                    });
                } else {
                    ui.finish_action(action, None);
                }
            });
            let weak = Rc::downgrade(self);
            let typed = move |key| {
                if let Some(ui) = weak.upgrade() {
                    ui.typed_in_confirmation(key);
                }
            };
            let keys = gtk::EventControllerKey::new();
            keys.set_propagation_phase(gtk::PropagationPhase::Capture);
            let received = typed.clone();
            keys.connect_key_pressed(move |_, key, _, _| {
                received(key);
                glib::Propagation::Proceed
            });
            dialog.add_controller(keys);
            let cancel = dialog.default_widget().unwrap();
            return present_with(
                &dialog,
                &self.window,
                &cancel,
                &self.take_held(action),
                typed,
            );
        }
        self.finish_action(action, closed.is_ok().then_some(None));
        match closed {
            Ok(_) if self.unmoved_since(focus) => self.return_to_terminal(),
            Ok(_) => {}
            Err(error) => self.message(&error.to_string()),
        }
    }
    /// Report whether the target closed. Only an `if_idle` request can leave it open.
    fn close(
        self: &Rc<Self>,
        closing: Closing,
        if_idle: bool,
        callback: impl FnOnce(&Rc<Self>, anyhow::Result<bool>) + 'static,
    ) {
        let command = match closing {
            Closing::Pane(id) => TabCommand::Close {
                pane: Some(id),
                if_idle,
            },
            Closing::Tab(tab) => TabCommand::CloseTab { tab, if_idle },
            Closing::Quit => {
                self.save_session();
                return self.request_stop(None, if_idle, move |ui, result| match result {
                    Ok(reply) if reply.ok => {
                        if let Some(warning) = reply.warning {
                            eprintln!("{warning}");
                        }
                        ui.app.quit();
                    }
                    result => callback(ui, result.map(|reply| reply.ok)),
                });
            }
        };
        self.command(Command::Tab(command), move |ui, result| {
            callback(
                ui,
                result.map(|result| !matches!(result.output, CommandOutput::Done { ok: false })),
            );
        });
    }

    pub(super) fn detach_frontend(self: &Rc<Self>) {
        if self.detaching.replace(true) {
            return;
        }
        self.save_session();
        // The application retains pending saves after this window closes.
        self.close_window();
    }
    pub(super) fn close_window(&self) {
        self.controller.borrow_mut().close();
        self.pending.borrow_mut().clear();
        self.held.take();
        self.command_callbacks.borrow_mut().clear();
        if let Some(source) = self.update_source.borrow_mut().take() {
            source.remove();
        }
        self.backend.shutdown();
        self.sessions.borrow_mut().clear();
        self.window.destroy();
        if let Some(owner) = self.owner.upgrade() {
            owner.retire_backend(self.backend.clone());
            owner.windows.borrow_mut().retain(|ui| ui.id != self.id);
        }
    }
    pub(super) fn rename_tab(self: &Rc<Self>, id: TabRef) {
        let Some(name) = self
            .tabs
            .borrow()
            .iter()
            .find(|w| w.id == id)
            .map(|tab| tab.name.clone())
        else {
            return;
        };
        let entry = adw::EntryRow::builder()
            .title("Name")
            .text(name)
            .activates_default(true)
            .build();
        let group = adw::PreferencesGroup::new();
        group.set_description(Some("This name is shared with other clients"));
        group.add(&entry);
        let dialog = adw::Dialog::builder()
            .title("Rename Tab")
            .content_width(400)
            .content_height(150)
            .build();
        let view = adw::ToolbarView::new();
        let (header, rename) = management::editor_header(&dialog, "Rename");
        rename.set_sensitive(!entry.text().trim().is_empty());
        view.add_top_bar(&header);
        let body = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .margin_start(18)
            .margin_end(18)
            .margin_top(18)
            .margin_bottom(18)
            .build();
        body.append(&group);
        view.set_content(Some(&body));
        dialog.set_child(Some(&view));
        let button = rename.downgrade();
        entry.connect_changed(move |entry| {
            if let Some(button) = button.upgrade() {
                button.set_sensitive(!entry.text().trim().is_empty());
            }
        });
        let initial_focus = entry.downgrade();
        let default_button = rename.downgrade();
        let weak = Rc::downgrade(self);
        let close = dialog.downgrade();
        rename.connect_clicked(move |_| {
            if let Some(ui) = weak.upgrade() {
                let name = entry.text().trim().to_string();
                if name.is_empty() {
                    return;
                }
                let close = close.clone();
                let focus = ui.focus_serial();
                ui.command(
                    Command::Tab(TabCommand::Rename { tab: id, name }),
                    move |ui, result| match result {
                        Ok(_) => {
                            let unmoved = ui.unmoved_since(focus);
                            if let Some(dialog) = close.upgrade() {
                                dialog.close();
                            }
                            if unmoved {
                                ui.return_to_terminal();
                            }
                        }
                        Err(error) => ui.message(&error.to_string()),
                    },
                );
            }
        });
        management::present_editor(&dialog, &self.window, &default_button, &initial_focus);
    }
    pub(super) fn palette(self: &Rc<Self>) {
        let dialog = adw::Dialog::builder()
            .title("Commands")
            .content_width(480)
            .content_height(460)
            .build();
        let view = adw::ToolbarView::new();
        let header = adw::HeaderBar::new();
        view.add_top_bar(&header);
        let search = gtk::SearchEntry::builder()
            .placeholder_text("Search commands")
            .build();
        search.update_property(&[gtk::accessible::Property::Label("Search commands")]);
        search.update_property(&[gtk::accessible::Property::Description(
            "Use Up and Down to select a command, and Enter to run it",
        )]);
        let search_focus = gtk::EventControllerFocus::new();
        search.add_controller(search_focus.clone());
        let weak_dialog = dialog.downgrade();
        search.connect_stop_search(move |_| {
            if let Some(dialog) = weak_dialog.upgrade() {
                dialog.close();
            }
        });
        let search_clamp = adw::Clamp::builder()
            .maximum_size(400)
            .hexpand(true)
            .child(&search)
            .build();
        header.set_title_widget(Some(&search_clamp));
        let list = gtk::ListBox::new();
        list.add_css_class("navigation-sidebar");
        list.set_selection_mode(gtk::SelectionMode::Single);
        search.update_relation(&[gtk::accessible::Relation::Controls(&[list.upcast_ref()])]);
        let no_commands = adw::StatusPage::builder()
            .title("No Matching Commands")
            .build();
        no_commands.add_css_class("compact");
        list.set_placeholder(Some(&no_commands));
        let mut command_rows = Vec::new();
        let scores = Rc::new(
            COMMANDS
                .iter()
                .enumerate()
                .map(|(index, command)| (command.action, (Cell::new(Some(0)), index)))
                .collect::<HashMap<_, _>>(),
        );
        let sort_scores = scores.clone();
        list.set_sort_func(move |first, second| {
            let key = |row: &gtk::ListBoxRow| {
                let (score, index) = &sort_scores[row.widget_name().as_str()];
                (score.get().unwrap_or(u32::MAX), *index)
            };
            key(first).cmp(&key(second)).into()
        });
        for command in COMMANDS {
            let action = command.action;
            let row = adw::ActionRow::builder()
                .title(command.title)
                .title_lines(1)
                .activatable(true)
                .build();
            row.set_widget_name(action);
            if let Some(action) = self.window.lookup_action(action) {
                action
                    .bind_property("enabled", &row, "sensitive")
                    .sync_create()
                    .build();
            }
            let shortcut_action = if action == "close-window" {
                "close"
            } else {
                action
            };
            if let Some(shortcut) = self
                .app
                .accels_for_action(&format!("win.{shortcut_action}"))
                .first()
            {
                let key = adw::ShortcutLabel::new(shortcut);
                key.set_valign(gtk::Align::Center);
                if action == "close-window" {
                    // Close Window is always available, but it shares the
                    // pane shortcut only while the empty page is shown.
                    key.set_visible(false);
                    if let Some(empty_close) = self.window.lookup_action("close-empty-window") {
                        empty_close
                            .bind_property("enabled", &key, "visible")
                            .sync_create()
                            .build();
                    }
                }
                row.add_suffix(&key);
            }
            list.append(&row);
            command_rows.push((row, command));
        }
        let viewport = gtk::Viewport::builder().child(&list).build();
        let scroll = gtk::ScrolledWindow::builder()
            .vexpand(true)
            .child(&viewport)
            .build();
        let weak_list = list.downgrade();
        let weak_viewport = viewport.downgrade();
        let weak_adjustment = scroll.vadjustment().downgrade();
        let keep_selected_visible = move || {
            if let (Some(list), Some(viewport), Some(adjustment)) = (
                weak_list.upgrade(),
                weak_viewport.upgrade(),
                weak_adjustment.upgrade(),
            ) && let Some(row) = list.selected_row()
                && let Some(bounds) = row.compute_bounds(&viewport)
            {
                // Viewport coordinates include the list's CSS padding.
                let top = adjustment.value() + f64::from(bounds.y());
                // Include Adwaita's 2px navigation-row margins around the border box.
                adjustment.clamp_page(top - 2.0, top + f64::from(bounds.height()) + 2.0);
            }
        };
        let scroll_selected = keep_selected_visible.clone();
        let selected_search = search.downgrade();
        let selected_focus = search_focus.clone();
        list.connect_row_selected(move |_, row| {
            scroll_selected();
            if let Some(search) = selected_search.upgrade() {
                if let Some(row) = row {
                    search.update_relation(&[gtk::accessible::Relation::ActiveDescendant(
                        row.upcast_ref(),
                    )]);
                    if selected_focus.contains_focus() {
                        announce_command(&search, row);
                    }
                } else {
                    search.reset_relation(gtk::AccessibleRelation::ActiveDescendant);
                }
            }
        });
        // Wait for layout to finish when filtering or resizing changes the viewport.
        scroll.vadjustment().connect_changed(move |_| {
            glib::idle_add_local_once(keep_selected_visible.clone());
        });
        view.set_content(Some(&scroll));
        dialog.set_child(Some(&view));
        let weak = Rc::downgrade(self);
        let d = dialog.downgrade();
        // The active pane can close or change while the palette is open.
        let target = self.action_target();
        list.connect_row_activated(move |_, row| {
            if let Some(dialog) = d.upgrade() {
                dialog.close();
            }
            if let Some(ui) = weak.upgrade() {
                ui.action_on(&row.widget_name(), target);
            }
        });
        let filter_list = list.clone();
        // The delayed search-changed signal would let Enter run a command that
        // matched an earlier query.
        search.connect_changed(move |entry| {
            let query = Query::new(&entry.text());
            for (_, command) in &command_rows {
                scores[command.action].0.set(query.score(command));
            }
            filter_list.unselect_all();
            for (row, command) in &command_rows {
                row.set_visible(scores[command.action].0.get().is_some());
            }
            filter_list.invalidate_sort();
            let first = command_rows
                .iter()
                .filter(|(row, _)| row.is_visible() && row.is_sensitive())
                .min_by_key(|(_, command)| {
                    let (score, index) = &scores[command.action];
                    (score.get(), *index)
                })
                .map(|(row, _)| row);
            filter_list.select_row(first);
            if first.is_none() && search_focus.contains_focus() {
                let message = if command_rows.iter().any(|(row, _)| row.is_visible()) {
                    "No Available Commands"
                } else {
                    "No Matching Commands"
                };
                entry.announce(message, gtk::AccessibleAnnouncementPriority::Medium);
            }
        });
        let activate_list = list.clone();
        search.connect_activate(move |_| {
            if let Some(row) = activate_list
                .selected_row()
                .filter(|row| row.is_sensitive())
            {
                row.emit_activate();
            }
        });
        let keys = gtk::EventControllerKey::new();
        let navigation_list = list.clone();
        keys.connect_key_pressed(move |_, key, _, _| {
            if !matches!(key, gdk::Key::Up | gdk::Key::Down) {
                return glib::Propagation::Proceed;
            }
            let current = navigation_list
                .selected_row()
                .map(|r| r.index())
                .unwrap_or(-1);
            let direction = if key == gdk::Key::Down { 1 } else { -1 };
            let mut index = current + direction;
            while let Some(row) = navigation_list.row_at_index(index) {
                if row.is_visible() && row.is_sensitive() {
                    navigation_list.select_row(Some(&row));
                    break;
                }
                index += direction;
            }
            glib::Propagation::Stop
        });
        search.add_controller(keys);
        list.select_row(list.row_at_index(0).as_ref());
        present(&dialog, &self.window, &search);
        if let Some(row) = list.selected_row() {
            announce_command(&search, &row);
        }
    }
    pub(super) fn shortcuts(&self) {
        let dialog = adw::ShortcutsDialog::new();
        let sections: &[(&str, &[(&str, &str)])] = &[
            (
                "Tabs",
                &[
                    ("New Tab", "new"),
                    ("Next Tab", "next-tab"),
                    ("Previous Tab", "previous-tab"),
                    ("Show or Hide Tabs", "sidebar"),
                ],
            ),
            (
                "Panes",
                &[
                    ("Split Right", "split-right"),
                    ("Split Down", "split-down"),
                    ("Close Pane", "close"),
                    ("Next Pane", "next-pane"),
                    ("Previous Pane", "previous-pane"),
                ],
            ),
            (
                "Terminal",
                &[
                    ("Copy Selection", "copy"),
                    ("Paste", "paste"),
                    ("Find in Terminal…", "find"),
                    ("Go to Previous Prompt", "previous-prompt"),
                    ("Go to Next Prompt", "next-prompt"),
                    ("Zoom In", "zoom-in"),
                    ("Zoom Out", "zoom-out"),
                    ("Reset Zoom", "zoom-reset"),
                ],
            ),
            (
                "Application",
                &[
                    ("New Window", "new-window"),
                    ("Main Menu", "main-menu"),
                    ("Commands…", "palette"),
                    ("Preferences", "preferences"),
                    ("Keyboard Shortcuts", "shortcuts"),
                    ("Toggle Fullscreen", "fullscreen"),
                    ("Quit Gmux", "quit"),
                ],
            ),
        ];
        for (title, actions) in sections {
            let section = adw::ShortcutsSection::new(Some(title));
            for (title, action) in *actions {
                let item = adw::ShortcutsItem::from_action(title, &format!("win.{action}"));
                if *action == "copy" {
                    item.set_subtitle("Ctrl+drag selects a rectangle. Add Shift when an application captures pointer input.");
                }
                if *action == "close" {
                    item.set_subtitle("Closes the window when the empty state is shown");
                }
                section.add(item);
            }
            dialog.add(section);
        }
        let selection = adw::ShortcutsSection::new(Some("Text Selection"));
        selection.add(adw::ShortcutsItem::from_action(
            "Select All",
            "win.select-all",
        ));
        for (title, keys) in [
            ("Adjust Selection by Character", "<Shift>Left <Shift>Right"),
            ("Adjust Selection by Row", "<Shift>Up <Shift>Down"),
            (
                "Adjust Selection by Page",
                "<Shift>Page_Up <Shift>Page_Down",
            ),
            (
                "Adjust Selection to Row Start or End",
                "<Shift>Home <Shift>End",
            ),
            ("Adjust Selection to Buffer Start", "<Control><Shift>Home"),
            ("Adjust Selection to Buffer End", "<Control><Shift>End"),
        ] {
            selection.add(adw::ShortcutsItem::new(title, keys));
        }
        dialog.add(selection);
        dialog.present(Some(&self.window));
    }
    pub(super) fn about(&self) {
        let dialog = adw::AboutDialog::builder()
            .application_name("Gmux")
            .application_icon(APP_ID)
            .version(env!("CARGO_PKG_VERSION"))
            .comments("Persistent local and remote terminals for GNOME")
            .license_type(gtk::License::MitX11)
            .build();
        dialog.add_acknowledgement_section(Some("Terminal Engine"), &["Ghostty contributors"]);
        dialog.present(Some(&self.window));
    }
}

fn announce_command(search: &gtk::SearchEntry, row: &gtk::ListBoxRow) {
    if let Some(row) = row.downcast_ref::<adw::ActionRow>() {
        search.announce(&row.title(), gtk::AccessibleAnnouncementPriority::Medium);
    }
}
