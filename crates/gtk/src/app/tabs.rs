//! Tabs, pane layout, and focus.
use super::*;
use anyhow::Context as _;

impl Ui {
    pub(super) fn display_directory(&self, pane: PaneRef, path: &Path) -> String {
        let sessions = self.sessions.borrow();
        sessions.display_directory(pane.daemon, path)
    }
    pub(super) fn terminal(self: &Rc<Self>, id: PaneRef) -> anyhow::Result<Rc<Terminal>> {
        let weak = Rc::downgrade(self);
        let focus = Rc::new(move |id| {
            if let Some(ui) = weak.upgrade() {
                ui.focus_pane(id);
            }
        });
        let weak = Rc::downgrade(self);
        let close = Rc::new(move |id| {
            if let Some(ui) = weak.upgrade() {
                ui.request_close(id);
            }
        });
        let session = self
            .sessions
            .borrow_mut()
            .attach(id, &Theme::adwaita(adw::StyleManager::default().is_dark()))?;
        let weak = Rc::downgrade(self);
        let on_input = Rc::new(move || {
            if let Some(ui) = weak.upgrade() {
                ui.controller.borrow_mut().typed();
            }
        });
        let weak = Rc::downgrade(self);
        let holds = weak.clone();
        let composes = weak.clone();
        Ok(Terminal::new(
            id,
            session,
            self.settings.clone(),
            focus,
            close,
            self.app.upcast_ref(),
            crate::terminal::InputContext {
                keyboard: self.keyboard.clone(),
                clipboard: self.clipboard.clone(),
                on_input,
                hold: Rc::new(move |pane, key| {
                    holds.upgrade().is_some_and(|ui| match key {
                        Some(key) => ui.hold_key(Some(pane), key),
                        None => ui.discard_input(Some(pane)),
                    })
                }),
                on_compose: Rc::new(move |composing| {
                    if let Some(ui) = composes.upgrade() {
                        ui.composition_changed(composing);
                    }
                }),
                on_error: Rc::new(move |pane, source, summary, details| {
                    if let Some(ui) = weak.upgrade() {
                        ui.pane_error(pane, source, summary, details);
                    }
                }),
            },
        ))
    }
    pub(super) fn new_tab(self: &Rc<Self>) {
        let destination = self.sessions.borrow().default_daemon();
        if let Some(destination) = destination {
            self.create_tab_on(destination, None, self.selected_workspace());
        } else {
            self.manage_connections();
        }
    }
    pub(super) fn new_tab_on_machine(self: &Rc<Self>, daemon: model::DaemonId) {
        if !self.sessions.borrow().connected(daemon) {
            return;
        }
        self.create_tab_on(daemon, None, self.selected_workspace());
    }
    pub(super) fn create_tab_on(
        self: &Rc<Self>,
        daemon: model::DaemonId,
        directory: Option<PathBuf>,
        workspace: Option<u64>,
    ) {
        self.create_pane(
            Command::New {
                directory_base: None,
                directory,
                name: None,
                workspace: Some(workspace),
            },
            Some(daemon),
        );
    }
    pub(super) fn restore_tab(self: &Rc<Self>, saved: TabState) -> anyhow::Result<()> {
        saved.validate()?;
        let ids = saved.layout.ids();
        anyhow::ensure!(
            self.tabs
                .borrow()
                .iter()
                .all(|w| { w.id != saved.id && ids.iter().all(|id| !w.panes.contains_key(id)) }),
            "Saved tab IDs conflict with another tab"
        );
        let mut panes = HashMap::new();
        for id in ids {
            match self.terminal(id) {
                Ok(terminal) => {
                    panes.insert(id, terminal);
                }
                Err(error) => {
                    for id in panes.keys() {
                        self.sessions.borrow_mut().close(*id);
                    }
                    return Err(error);
                }
            }
        }
        let active = if panes.contains_key(&saved.active) {
            saved.active
        } else {
            saved.layout.ids()[0]
        };
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.set_hexpand(true);
        content.set_vexpand(true);
        let row = gtk::ListBoxRow::new();
        row.add_css_class("tab-row");
        row.set_widget_name(&saved.id.to_string());
        let row_actions = gio::SimpleActionGroup::new();
        let unavailable = gio::SimpleAction::new("move-unavailable", None);
        unavailable.set_enabled(false);
        row_actions.add_action(&unavailable);
        row.insert_action_group("tab", Some(&row_actions));
        let row_box = gtk::Grid::builder()
            .column_spacing(8)
            .row_spacing(3)
            .build();
        // Activity and unread alerts share one leading slot.
        let name_line = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let activity = crate::activity::Indicator::new();
        name_line.append(&activity.widget);
        let name_label = gtk::Label::builder()
            .label(&saved.name)
            .xalign(0.0)
            .hexpand(true)
            .single_line_mode(true)
            .ellipsize(pango::EllipsizeMode::End)
            .build();
        name_label.add_css_class("heading");
        ellipsized_tooltip(&name_label);
        name_line.append(&name_label);
        row_box.attach(&name_line, 0, 0, 1, 1);
        let machine_box = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        machine_box.add_css_class("dimmed");
        machine_box.set_halign(gtk::Align::End);
        let kind = self.sessions.borrow().machine_kind(saved.id);
        let machine_icon = machine::icon(kind);
        machine_box.append(&machine_icon);
        let machine_label = gtk::Label::builder()
            .xalign(1.0)
            .max_width_chars(10)
            .single_line_mode(true)
            .ellipsize(pango::EllipsizeMode::End)
            .build();
        machine_label.add_css_class("caption");
        machine_label.set_widget_name("machine-label");
        machine_box.append(&machine_label);
        row_box.attach(&machine_box, 1, 0, 1, 1);
        let path_label = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .single_line_mode(true)
            .ellipsize(pango::EllipsizeMode::Middle)
            .build();
        path_label.add_css_class("caption");
        path_label.add_css_class("dimmed");
        row_box.attach(&path_label, 0, 1, 2, 1);
        let branch_box = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        branch_box.add_css_class("dimmed");
        branch_box.set_visible(false);
        let branch_icon = gtk::Image::from_icon_name("gmux-branch-symbolic");
        branch_icon.set_pixel_size(16);
        branch_icon.set_tooltip_text(Some("Git Branch"));
        branch_icon.update_property(&[gtk::accessible::Property::Label("Git Branch")]);
        branch_box.append(&branch_icon);
        let branch_label = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .max_width_chars(14)
            .single_line_mode(true)
            .ellipsize(pango::EllipsizeMode::End)
            .build();
        branch_label.add_css_class("caption");
        ellipsized_tooltip(&branch_label);
        branch_box.append(&branch_label);
        row_box.attach(&branch_box, 0, 2, 1, 1);
        let workspace_label = gtk::Label::builder()
            .height_request(16)
            .xalign(1.0)
            .max_width_chars(12)
            .valign(gtk::Align::Center)
            .visible(false)
            .single_line_mode(true)
            .ellipsize(pango::EllipsizeMode::End)
            .build();
        workspace_label.add_css_class("caption-heading");
        workspace_label.add_css_class("dimmed");
        ellipsized_tooltip(&workspace_label);
        row_box.attach(&workspace_label, 1, 2, 1, 1);
        row.set_child(Some(&row_box));
        let menu = gtk::PopoverMenu::from_model(None::<&gio::Menu>);
        crate::menu::setup_popover(&menu, "Tab Actions");
        menu.set_has_arrow(false);
        menu.set_halign(gtk::Align::Start);
        menu.set_position(gtk::PositionType::Bottom);
        menu.set_parent(&row);
        let click = gtk::GestureClick::new();
        click.set_button(3);
        let popover = menu.downgrade();
        click.connect_pressed(move |gesture, _, x, y| {
            if let Some(menu) = popover.upgrade() {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                menu.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 0, 0)));
                menu.popup();
            }
        });
        row.add_controller(click);
        let middle_click = gtk::GestureClick::new();
        middle_click.set_button(2);
        middle_click.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        let id = saved.id;
        middle_click.connect_pressed(move |gesture, _, _, _| {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            if let Some(ui) = weak.upgrade() {
                ui.request_close_tab(id);
            }
        });
        row.add_controller(middle_click);
        let keys = gtk::EventControllerKey::new();
        let popover = menu.downgrade();
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            if crate::menu::context_menu_shortcut(key, modifiers) {
                if let Some(menu) = popover.upgrade() {
                    menu.set_pointing_to(None);
                    menu.popup();
                }
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        row.add_controller(keys);
        self.changing.set(true);
        self.stack.add_named(&content, Some(&saved.id.to_string()));
        self.sidebar.append(&row);
        let unread: HashSet<_> = panes
            .iter()
            .filter_map(|(&id, pane)| pane.unread().then_some(id))
            .collect();
        self.tabs.borrow_mut().push(Tab {
            id: saved.id,
            created_at: saved.created_at,
            name: saved.name,
            custom_name: saved.custom_name,
            workspace: saved.workspace.filter(|id| {
                self.catalog
                    .borrow()
                    .workspaces
                    .iter()
                    .any(|workspace| workspace.id == *id)
            }),
            layout: Rc::new(RefCell::new(saved.layout)),
            panes,
            active,
            content,
            row,
            name_label,
            machine_icon,
            machine_icon_kind: Some(kind),
            machine_label,
            machine_box,
            workspace_label,
            path_label,
            branch_box,
            branch_label,
            unread,
            activity,
            menu,
            menu_state: None,
        });
        self.refresh_tab_activity(self.tabs.borrow().last().unwrap());
        self.changing.set(false);
        self.rebuild(saved.id);
        self.refresh_client_ui();
        self.refresh_tab_title(saved.id);
        self.refresh_metadata();
        self.mark_dirty();
        Ok(())
    }
    pub(super) fn rebuild(self: &Rc<Self>, tab: TabRef) {
        let tabs = self.tabs.borrow();
        let Some(w) = tabs.iter().find(|w| w.id == tab) else {
            return;
        };
        let focused = self.focus_widget().filter(|widget| {
            self.active.get() == Some(tab)
                && widget.is::<crate::terminal_canvas::TerminalCanvas>()
                && widget.is_ancestor(&w.content)
        });
        let content = w.content.clone();
        // Detach each terminal before destroying its old split containers.
        for pane in w.panes.values() {
            detach(&pane.root);
        }
        while let Some(child) = w.content.first_child() {
            w.content.remove(&child);
        }
        let widget = layout_widget(
            &w.layout.borrow(),
            &w.panes,
            w.layout.clone(),
            vec![],
            Rc::downgrade(self),
        );
        w.content.append(&widget);
        for p in w.panes.values() {
            p.set_active(p.id == w.active);
        }
        drop(tabs);
        // GTK keeps reporting the reparented terminal as focused, then moves focus
        // elsewhere unless it is focused again.
        if let Some(widget) = focused.filter(|widget| widget.is_ancestor(&content)) {
            let changing = self.changing.replace(true);
            widget.grab_focus();
            self.changing.set(changing);
        }
    }
    pub(super) fn switch(self: &Rc<Self>, id: TabRef) {
        self.navigated();
        self.refresh_tab_title(id);
        let workspace = self
            .tabs
            .borrow()
            .iter()
            .find(|tab| tab.id == id)
            .map(|tab| tab.workspace);
        if let Some(workspace) = workspace
            && !self.filter.get().matches(workspace)
        {
            self.apply_filter(TabFilter::All);
        }
        let hidden = self
            .tabs
            .borrow()
            .iter()
            .find(|tab| tab.id == id)
            .is_some_and(|tab| !self.tab_is_visible(tab));
        if hidden {
            let changing = self.changing.replace(true);
            self.sidebar_search.set_text("");
            self.changing.set(changing);
            self.refresh_sidebar();
        }
        self.show_tab(id, true);
    }
    pub(super) fn show_tab(self: &Rc<Self>, id: TabRef, focus_terminal: bool) {
        let (row, pane, name) = {
            let tabs = self.tabs.borrow();
            let Some(w) = tabs.iter().find(|w| w.id == id) else {
                return;
            };
            (
                w.row.clone(),
                w.panes.get(&w.active).cloned(),
                w.name.clone(),
            )
        };
        self.active.set(Some(id));
        self.refresh_connection_banner();
        self.subscribe_visible();
        self.update_tab_actions(true);
        self.changing.set(true);
        self.sidebar.select_row(Some(&row));
        self.stack.set_visible_child_name(&id.to_string());
        self.heading.set_title(&name);
        self.window.set_title(Some(&format!("{name} — Gmux")));
        if focus_terminal && self.split.is_collapsed() {
            self.split.set_show_sidebar(false);
        }
        if let Some(p) = pane {
            for tab in self.tabs.borrow().iter().filter(|tab| tab.id == id) {
                for terminal in tab.panes.values() {
                    terminal.set_active(terminal.id == p.id);
                }
            }
            self.heading
                .set_subtitle(&self.display_directory(p.id, &p.directory()));
            p.search(&self.search_entry.text());
            if focus_terminal {
                p.area.grab_focus();
            }
            if focus_terminal && self.window.is_active() {
                self.mark_read(p.id);
            }
        }
        self.changing.set(false);
        self.mark_dirty();
    }
    /// Show a tab for a change the user did not make in this window. Focus stays in
    /// `focused`, such as a search field or dialog. If the change removed that widget,
    /// focus moves to the nearest place that leaves dialogs and the sidebar open.
    pub(super) fn show_tab_keeping_focus(
        self: &Rc<Self>,
        id: TabRef,
        focused: Option<gtk::Widget>,
    ) {
        self.refresh_tab_title(id);
        self.show_tab(id, false);
        self.restore_focus(focused);
    }
    pub(super) fn restore_focus(self: &Rc<Self>, focused: Option<gtk::Widget>) {
        // Focus is cleared while the window crosses the sidebar breakpoint, and
        // `restore_crossing_focus` restores it in the next frame.
        if self.crossing_focus.borrow().is_some() {
            return;
        }
        // A search field that was just opened is mapped in the next frame.
        let opening = |widget: &gtk::Widget| {
            (*widget == self.search_entry && self.search.is_search_mode())
                || (widget.is_ancestor(&self.sidebar_search) && self.split.shows_sidebar())
        };
        if let Some(widget) = focused
            .as_ref()
            .filter(|widget| widget.is_mapped() || opening(widget))
        {
            // Keep the query and cursor in an entry instead of selecting all its text.
            if let Some(text) = widget.downcast_ref::<gtk::Text>() {
                text.grab_focus_without_selecting();
            } else {
                widget.grab_focus();
            }
        } else if let Some(dialog) = self.window.visible_dialog() {
            // The change replaced a row in this dialog. A dialog that had no focus,
            // such as an editor waiting for its reply, keeps its own state.
            if focused.is_some() {
                dialog.child_focus(gtk::DirectionType::TabForward);
            }
        } else if self.split.is_collapsed() && self.split.shows_sidebar() {
            // The open sidebar covers the terminal.
            match self.sidebar.selected_row().filter(|row| row.is_visible()) {
                Some(row) => row.grab_focus(),
                None => self.sidebar_search.grab_focus(),
            };
        } else if let Some(id) = self.active.get() {
            self.show_tab(id, true);
        } else {
            // GTK would send keys to a removed widget until the next frame.
            gtk::prelude::GtkWindowExt::set_focus(&self.window, gtk::Widget::NONE);
        }
    }
    /// Restore focus after crossing the sidebar breakpoint, leaving a hidden sidebar.
    pub(super) fn restore_crossing_focus(self: &Rc<Self>) {
        // The window has crossed again. Its next frame restores focus.
        if !self.split.is_mapped() {
            return;
        }
        let Some(focused) = self.crossing_focus.take() else {
            return;
        };
        let hidden = self.split.sidebar().filter(|_| !self.split.shows_sidebar());
        self.restore_focus(focused.filter(|widget| {
            hidden
                .as_ref()
                .is_none_or(|sidebar| !widget.is_ancestor(sidebar))
        }));
    }
    pub(super) fn focus_widget(&self) -> Option<gtk::Widget> {
        gtk::prelude::GtkWindowExt::focus(&self.window)
    }
    pub(super) fn update_tab_actions(&self, enabled: bool) {
        if !enabled {
            self.terminal_menu.popdown();
        }
        self.terminal_menu.set_visible(enabled);
        if let Some(action) = self
            .window
            .lookup_action("close-empty-window")
            .and_then(|a| a.downcast::<gio::SimpleAction>().ok())
        {
            action.set_enabled(!enabled);
        }
        for name in TAB_ACTIONS {
            if let Some(action) = self
                .window
                .lookup_action(name)
                .and_then(|a| a.downcast::<gio::SimpleAction>().ok())
            {
                let available = enabled
                    && (*name != "reset-active-tab-name"
                        || self
                            .tabs
                            .borrow()
                            .iter()
                            .any(|tab| Some(tab.id) == self.active.get() && tab.custom_name));
                action.set_enabled(available);
            }
        }
    }
    pub(super) fn show_empty(self: &Rc<Self>) {
        self.navigated();
        self.active.set(None);
        self.refresh_connection_banner();
        self.subscribe_visible();
        self.changing.set(true);
        self.sidebar.select_row(None::<&gtk::ListBoxRow>);
        self.changing.set(false);
        self.stack.set_visible_child_name("empty");
        self.heading.set_title("Gmux");
        self.heading.set_subtitle("");
        self.window.set_title(Some("Gmux"));
        self.search.set_search_mode(false);
        self.update_tab_actions(false);
        self.mark_dirty();
    }
    pub(super) fn subscribe_visible(&self) {
        let visible = self
            .tabs
            .borrow()
            .iter()
            .find(|tab| Some(tab.id) == self.active.get())
            .into_iter()
            .flat_map(|tab| tab.panes.keys().copied())
            .collect();
        let window_visible = self.window.is_mapped() && !self.window.is_suspended();
        if let Err(error) = self
            .sessions
            .borrow_mut()
            .set_visible(visible, window_visible)
        {
            eprintln!("{error}");
        }
    }
    pub(super) fn focus_pane(self: &Rc<Self>, id: PaneRef) {
        // GtkStack may briefly restore the previous pane's focus when showing
        // a tab. Only the explicitly selected pane should clear unread alerts.
        if self.changing.get() {
            return;
        }
        let tab = {
            let mut tabs = self.tabs.borrow_mut();
            let Some(w) = tabs.iter_mut().find(|w| w.panes.contains_key(&id)) else {
                return;
            };
            w.active = id;
            for p in w.panes.values() {
                p.set_active(p.id == id);
            }
            w.id
        };
        self.refresh_tab_title(tab);
        self.refresh_metadata();
        if self.active.get() != Some(tab) {
            self.switch(tab);
        }
        self.mark_read(id);
        self.mark_dirty();
        self.refresh_search();
    }
    pub(super) fn active_pane(&self) -> Option<Rc<Terminal>> {
        self.tabs
            .borrow()
            .iter()
            .find(|w| Some(w.id) == self.active.get())
            .and_then(|w| w.panes.get(&w.active).cloned())
    }
    pub(super) fn pane(&self, id: Option<PaneRef>) -> anyhow::Result<Rc<Terminal>> {
        if let Some(id) = id {
            self.tabs
                .borrow()
                .iter()
                .find_map(|w| w.panes.get(&id).cloned())
                .with_context(|| format!("Pane {id} does not exist"))
        } else {
            self.active_pane().context("No active terminal")
        }
    }
    pub(super) fn split_pane(self: &Rc<Self>, id: PaneRef, down: bool) {
        let split = TabCommand::Split {
            pane: Some(id),
            down,
        };
        self.create_pane(Command::Tab(split), None);
    }
    pub(super) fn close_pane(self: &Rc<Self>, id: PaneRef) -> anyhow::Result<()> {
        let tab = self
            .tabs
            .borrow()
            .iter()
            .find(|w| w.panes.contains_key(&id))
            .map(|w| w.id)
            .with_context(|| format!("Pane {id} does not exist"))?;
        let focused = self.focus_widget();
        // Its terminal cannot notice the focus leaving while it is being removed.
        let closing = self.pane(Some(id))?;
        closing.discard_composition(closing.area.has_focus());
        self.sessions.borrow_mut().close(id);
        let was_active = self.active.get() == Some(tab);
        let remaining = {
            let mut tabs = self.tabs.borrow_mut();
            let w = tabs.iter_mut().find(|w| w.id == tab).unwrap();
            let old_ids = w.layout.borrow().ids();
            let layout = w.layout.borrow().clone().remove(id);
            if let Some(p) = w.panes.remove(&id) {
                detach(&p.root);
            }
            w.unread.remove(&id);
            self.refresh_tab_activity(w);
            if let Some(layout) = layout {
                if w.active == id {
                    let ids = layout.ids();
                    let index = old_ids.iter().position(|pane| *pane == id).unwrap_or(0);
                    w.active = ids[index.min(ids.len() - 1)];
                }
                *w.layout.borrow_mut() = layout;
                true
            } else {
                false
            }
        };
        if remaining {
            self.rebuild(tab);
            if was_active {
                self.show_tab_keeping_focus(tab, focused);
            }
        } else {
            let (w, index) = {
                let mut list = self.tabs.borrow_mut();
                let index = list.iter().position(|w| w.id == tab).unwrap();
                let visible_index = list[..index]
                    .iter()
                    .filter(|tab| self.tab_is_visible(tab))
                    .count();
                (list.remove(index), visible_index)
            };
            self.changing.set(true);
            self.stack.remove(&w.content);
            self.sidebar.remove(&w.row);
            self.changing.set(false);
            if was_active {
                let next = {
                    let list = self.tabs.borrow();
                    let visible = list
                        .iter()
                        .filter(|tab| self.tab_is_visible(tab))
                        .collect::<Vec<_>>();
                    visible
                        .get(index.min(visible.len().saturating_sub(1)))
                        .map(|tab| tab.id)
                };
                if let Some(next) = next {
                    self.show_tab_keeping_focus(next, focused);
                } else {
                    self.show_empty();
                    self.restore_focus(focused);
                }
            }
        }
        self.refresh_branches();
        self.refresh_sidebar();
        self.mark_dirty();
        Ok(())
    }
    pub(super) fn refresh_tab_title(self: &Rc<Self>, id: TabRef) {
        let mut tabs = self.tabs.borrow_mut();
        let Some(tab) = tabs.iter_mut().find(|tab| tab.id == id) else {
            return;
        };
        if tab.custom_name {
            return;
        }
        let Some(pane) = tab.panes.get(&tab.active) else {
            return;
        };
        let title = pane.automatic_title();
        if title.is_empty() || tab.name == title.as_str() {
            return;
        }
        tab.name = title;
        tab.name_label.set_text(&tab.name);
        if Some(tab.id) == self.active.get() {
            self.heading.set_title(&tab.name);
            self.window.set_title(Some(&format!("{} — Gmux", tab.name)));
        }
        self.mark_dirty();
        drop(tabs);
        self.refresh_sidebar();
    }
    pub(super) fn tab_progress(&self, tab: &Tab) -> Option<gmux_protocol::progress::PaneProgress> {
        gmux_protocol::progress::representative(
            tab.panes.iter().map(|(&id, pane)| (id.id, pane.progress())),
        )
    }
    pub(super) fn tab_program_status(
        &self,
        tab: &Tab,
    ) -> Option<gmux_protocol::program_status::PaneStatus> {
        gmux_protocol::program_status::representative(
            tab.panes
                .iter()
                .map(|(&id, pane)| (id.id, pane.program_status())),
        )
    }
    pub(super) fn refresh_tab_activity(&self, tab: &Tab) {
        let selected = gmux_protocol::activity::representative(
            tab.panes
                .iter()
                .map(|(&id, pane)| (id.id, pane.program_status(), pane.progress())),
        );
        tab.activity.update(
            selected.as_ref().map(|s| s.activity()),
            !tab.unread.is_empty(),
        );
    }
    pub(super) fn refresh_activity<'a>(&self, tabs: impl IntoIterator<Item = &'a Tab>) {
        for tab in tabs {
            self.refresh_tab_activity(tab);
        }
    }
    pub(super) fn refresh_metadata(self: &Rc<Self>) {
        self.refresh_connection_banner();
        self.refresh_activity(self.tabs.borrow().iter());
        for w in self.tabs.borrow_mut().iter_mut() {
            machine::update_tab(w, &self.sessions.borrow());
            if let Some(p) = w.panes.get(&w.active) {
                let path = p.directory();
                let display = self.display_directory(p.id, &path);
                w.path_label.set_text(&display);
                w.path_label
                    .set_tooltip_text(Some(&path.display().to_string()));
                if Some(w.id) == self.active.get() {
                    self.heading.set_title(&w.name);
                    self.window.set_title(Some(&format!("{} — Gmux", w.name)));
                    self.heading.set_subtitle(&display);
                }
            }
        }
        self.refresh_sidebar();
        self.refresh_branches();
    }
}

fn ellipsized_tooltip(label: &gtk::Label) {
    label.set_has_tooltip(true);
    label.connect_query_tooltip(|label, _, _, _, tooltip| {
        if !label.layout().is_ellipsized() {
            return false;
        }
        tooltip.set_text(Some(&label.text()));
        true
    });
}

pub(super) fn detach(widget: &gtk::Box) {
    if let Some(parent) = widget.parent() {
        if let Some(paned) = parent.downcast_ref::<gtk::Paned>() {
            if paned.start_child().as_ref() == Some(widget.upcast_ref()) {
                paned.set_start_child(None::<&gtk::Widget>);
            } else {
                paned.set_end_child(None::<&gtk::Widget>);
            }
        } else if let Some(box_) = parent.downcast_ref::<gtk::Box>() {
            box_.remove(widget);
        }
    }
}
fn layout_widget(
    layout: &Layout,
    panes: &HashMap<PaneRef, Rc<Terminal>>,
    saved: Rc<RefCell<Layout>>,
    path: Vec<bool>,
    ui: std::rc::Weak<Ui>,
) -> gtk::Widget {
    match layout {
        Layout::Pane(id) => panes[id].root.clone().upcast(),
        Layout::Split {
            vertical,
            first,
            second,
            ratio,
        } => {
            let mut first_path = path.clone();
            first_path.push(false);
            let mut second_path = path.clone();
            second_path.push(true);
            let changed_layout = saved.clone();
            let changed_path = path;
            let changed_ui = ui.clone();
            let split = super::split::SplitPane::new(
                if *vertical {
                    gtk::Orientation::Vertical
                } else {
                    gtk::Orientation::Horizontal
                },
                *ratio,
                move |value| {
                    let mut layout = changed_layout.borrow_mut();
                    let mut node = &mut *layout;
                    for end in &changed_path {
                        if let Layout::Split { first, second, .. } = node {
                            node = if *end { second } else { first };
                        }
                    }
                    if let Layout::Split { ratio, .. } = node {
                        *ratio = value;
                    }
                    if let Some(ui) = changed_ui.upgrade() {
                        ui.mark_dirty();
                    }
                },
            );
            let paned = split.paned();
            paned.set_start_child(Some(&layout_widget(
                first,
                panes,
                saved.clone(),
                first_path,
                ui.clone(),
            )));
            paned.set_end_child(Some(&layout_widget(second, panes, saved, second_path, ui)));
            split.upcast()
        }
    }
}
