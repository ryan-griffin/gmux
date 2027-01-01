//! Window construction and widget setup.
use super::*;
use crate::client::control::BackendReply;

const SIDEBAR_BREAKPOINT_SP: f64 = 700.0;
pub(super) const WINDOW_WIDTH: std::ops::RangeInclusive<i32> = 360..=7680;
pub(super) const WINDOW_HEIGHT: std::ops::RangeInclusive<i32> = 280..=4320;

/// The connection for a new directory launch, or `None` while the local daemon starts.
fn launch_destination(
    sessions: &connections::Connections,
    settings: &Settings,
) -> anyhow::Result<Option<model::DaemonId>> {
    let destination = sessions.default_daemon();
    anyhow::ensure!(
        destination.is_some() || settings.local_daemon_enabled,
        "No connection is selected"
    );
    Ok(destination)
}

impl Ui {
    pub(super) fn new(
        app: &adw::Application,
        settings: Rc<RefCell<Settings>>,
        directory: Option<(PathBuf, Option<PathBuf>)>,
        owner: std::rc::Weak<Windows>,
        id: u64,
        preferred: Option<String>,
    ) -> anyhow::Result<Rc<Self>> {
        let wake = gmux_platform::unix::ipc::Wake::new()?;
        let store = owner
            .upgrade()
            .unwrap()
            .organization
            .borrow()
            .as_ref()
            .unwrap()
            .clone();
        let (sessions, initial) = connections::Connections::new(
            wake.clone(),
            store.clone(),
            settings.borrow().local_daemon_enabled,
            preferred,
        )?;
        if directory.is_some() {
            // Fail before creating a window.
            launch_destination(&sessions, &settings.borrow())?;
        }
        let catalog = initial.catalog;
        let session = initial.session;
        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("Gmux")
            .default_width(if session.width > 0 {
                session.width
            } else {
                1120
            })
            .default_height(if session.height > 0 {
                session.height
            } else {
                740
            })
            .build();
        window.set_size_request(*WINDOW_WIDTH.start(), *WINDOW_HEIGHT.start());
        let split = adw::OverlaySplitView::builder()
            .min_sidebar_width(220.0)
            .max_sidebar_width(280.0)
            .sidebar_width_fraction(0.23)
            .pin_sidebar(true)
            .show_sidebar(settings.borrow().show_sidebar)
            .build();
        // OverlaySplitView styles this pane; the GTK "sidebar" class adds a second border.
        let sidebar_view = adw::ToolbarView::new();
        sidebar_view.set_top_bar_style(adw::ToolbarStyle::Flat);
        let sidebar_header = adw::HeaderBar::new();
        sidebar_header.set_show_end_title_buttons(false);
        let filter_title = adw::WindowTitle::new("All Tabs", "");
        let filter_content = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        filter_content.append(&filter_title);
        filter_content.append(&gtk::Image::from_icon_name("pan-down-symbolic"));
        let workspace_filter = gtk::MenuButton::builder()
            .child(&filter_content)
            .tooltip_text("Filter Tabs by Workspace")
            .build();
        workspace_filter.add_css_class("flat");
        crate::menu::setup_menu_button(&workspace_filter, "Tab Filter");
        sidebar_header.set_title_widget(Some(&workspace_filter));
        let connection_menu = connection_menu::ConnectionMenu::new();
        let sidebar_main_menu = main_menu_button(connection_menu.model());
        let new_tab_popover = connection_menu.dropdown();
        let empty_tab_popover = connection_menu.dropdown();
        let main_menu_popover = sidebar_main_menu
            .popover()
            .unwrap()
            .downcast::<gtk::PopoverMenu>()
            .unwrap();
        connection_menu.attach(&main_menu_popover);
        sidebar_header.pack_end(&sidebar_main_menu);
        let new = adw::SplitButton::builder()
            .icon_name("list-add-symbolic")
            .tooltip_text("New Tab (Ctrl+Shift+T)")
            .dropdown_tooltip("New Tab Options")
            .action_name("win.new")
            .popover(&new_tab_popover)
            .build();
        crate::menu::setup_split_button(&new, "New Tab Options");
        sidebar_header.pack_start(&new);
        sidebar_view.add_top_bar(&sidebar_header);
        let sidebar = gtk::ListBox::new();
        sidebar.add_css_class("navigation-sidebar");
        sidebar.set_selection_mode(gtk::SelectionMode::Single);
        let no_tabs = adw::StatusPage::builder().title("No Tabs").build();
        no_tabs.add_css_class("compact");
        sidebar.set_placeholder(Some(&no_tabs));
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&sidebar)
            .build();
        let sidebar_search = gtk::SearchEntry::builder()
            .placeholder_text("Search tabs")
            .tooltip_text("Search Tabs")
            .margin_start(6)
            .margin_end(6)
            .margin_top(6)
            .margin_bottom(6)
            .build();
        let sidebar_content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        sidebar_content.append(&sidebar_search);
        sidebar_content.append(&scroller);
        sidebar_view.set_content(Some(&sidebar_content));
        split.set_sidebar(Some(&sidebar_view));

        let content_view = adw::ToolbarView::new();
        content_view.set_top_bar_style(adw::ToolbarStyle::Flat);
        let header = adw::HeaderBar::new();
        header.set_show_start_title_buttons(false);
        let toggle = icon_button(
            "sidebar-show-symbolic",
            "Show or Hide Tabs (Ctrl+Shift+B)",
            "win.sidebar",
        );
        header.pack_start(&toggle);
        let heading = adw::WindowTitle::new("Gmux", "");
        header.set_title_widget(Some(&heading));
        let terminal_menu = terminal_menu_button();
        terminal_menu.set_visible(false);
        header.pack_end(&terminal_menu);
        content_view.add_top_bar(&header);
        let content_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let search = gtk::SearchBar::new();
        search.add_css_class("inline");
        let search_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let search_entry = gtk::Text::builder()
            .accessible_role(gtk::AccessibleRole::TextBox)
            .placeholder_text("Find in terminal")
            .hexpand(true)
            .build();
        search_entry.update_property(&[gtk::accessible::Property::Label("Find in terminal")]);
        let search_count = gtk::Label::builder()
            .visible(false)
            .tooltip_text("Current Match and Total Matches")
            .build();
        search_count.add_css_class("dimmed");
        search_count.add_css_class("numeric");
        let search_field = FindField::new(&search_entry, &search_count);
        search_box.append(&search_field);
        let search_previous = gtk::Button::builder()
            .icon_name("go-up-symbolic")
            .tooltip_text("Previous Match (Ctrl+Shift+G)")
            .sensitive(false)
            .build();
        let search_next = gtk::Button::builder()
            .icon_name("go-down-symbolic")
            .tooltip_text("Next Match (Ctrl+G)")
            .sensitive(false)
            .build();
        search_box.append(&search_previous);
        search_box.append(&search_next);
        let search_close = icon_button("window-close-symbolic", "Close search", "win.find");
        search_box.append(&search_close);
        let search_clamp = adw::Clamp::builder()
            .maximum_size(600)
            .tightening_threshold(450)
            .hexpand(true)
            .child(&search_box)
            .build();
        search.set_child(Some(&search_clamp));
        search.connect_entry(&search_entry);
        content_box.append(&search);
        let connection_banner = adw::Banner::builder()
            .button_label("Manage Connections")
            .action_name("win.manage-connections")
            .use_markup(false)
            .build();
        content_box.append(&connection_banner);
        let stack = gtk::Stack::builder()
            .hexpand(true)
            .vexpand(true)
            .transition_type(gtk::StackTransitionType::None)
            .build();
        stack.add_css_class("tab-content");
        let empty = adw::StatusPage::builder()
            .icon_name("utilities-terminal-symbolic")
            .title("No Tabs")
            .description("Open a tab to start a terminal")
            .build();
        let open = adw::SplitButton::builder()
            .label("New Tab")
            .action_name("win.new")
            .popover(&empty_tab_popover)
            .tooltip_text("New Tab (Ctrl+Shift+T)")
            .dropdown_tooltip("New Tab Options")
            .halign(gtk::Align::Center)
            .build();
        open.add_css_class("suggested-action");
        open.add_css_class("empty-tab-button");
        crate::menu::setup_split_button(&open, "New Tab Options");
        let connections = gtk::Button::builder()
            .label("Manage Connections…")
            .action_name("win.manage-connections")
            .halign(gtk::Align::Center)
            .build();
        connections.add_css_class("pill");
        connections.add_css_class("suggested-action");
        let empty_actions = gtk::Stack::new();
        empty_actions.add_named(&open, Some("new"));
        empty_actions.add_named(&connections, Some("connections"));
        empty.set_child(Some(&empty_actions));
        stack.add_named(&empty, Some("empty"));
        content_box.append(&stack);
        content_view.set_content(Some(&content_box));
        split.set_content(Some(&content_view));
        let toast = adw::ToastOverlay::new();
        toast.set_child(Some(&split));
        window.set_content(Some(&toast));
        let breakpoint = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
            adw::BreakpointConditionLengthType::MaxWidth,
            SIDEBAR_BREAKPOINT_SP,
            adw::LengthUnit::Sp,
        ));
        breakpoint.add_setter(&split, "collapsed", Some(&true.to_value()));
        window.add_breakpoint(breakpoint);
        let keyboard = Rc::new(RefCell::new(crate::terminal::KeyboardState::default()));
        let clipboard =
            crate::clipboard::Desktop::new(&window.clipboard(), &window.primary_clipboard());
        let ui = Rc::new(Self {
            clipboard,
            app: app.clone(),
            window,
            wide_sidebar: Cell::new(split.shows_sidebar()),
            crossing_focus: RefCell::new(None),
            requested_size: Cell::new(None),
            split,
            stack,
            sidebar,
            sidebar_search,
            sidebar_placeholder: no_tabs,
            sidebar_main_menu,
            terminal_menu,
            heading,
            toast,
            errors: Rc::new(feedback::Errors::default()),
            connection_banner,
            settings,
            preferences_dialog: RefCell::new(None),
            connections_dialog: RefCell::new(None),
            workspaces_dialog: RefCell::new(None),
            connection_editor_dialog: management::EditorDialog::default(),
            workspace_editor_dialog: management::EditorDialog::default(),
            tabs: RefCell::new(Vec::new()),
            sessions: RefCell::new(sessions),
            catalog: RefCell::new(catalog),
            filter: Cell::new(TabFilter::All),
            filter_title,
            workspace_filter,
            connection_menu,
            workspace_menu_items: RefCell::new(None),
            empty,
            empty_actions,
            directory_launches: RefCell::default(),
            search,
            search_field,
            search_entry,
            search_count,
            search_previous,
            search_next,
            search_status: Cell::new(None),
            active: Cell::new(None),
            changing: Cell::new(false),
            dirty: Cell::new(false),
            save_source: RefCell::new(None),
            owner,
            id,
            last_active: Cell::new(None),
            detaching: Cell::new(false),
            backend: Rc::new(crate::client::backend::Backend::new(
                ipc::Endpoint::local(),
                wake.clone(),
                store,
                None,
            )),
            pending: RefCell::new(HashMap::new()),
            controller: RefCell::new(crate::client::window::Controller::new(initial.revision)),
            command_callbacks: RefCell::new(HashMap::new()),
            held: Default::default(),
            presenting: Cell::new(false),
            keyboard,
            update_source: RefCell::new(None),
            poll_pending: std::cell::Cell::new(false),
            deadline_source: RefCell::new(None),
            theme_handler: RefCell::new(None),
            frame_clock_handler: RefCell::new(None),
        });
        let weak = Rc::downgrade(&ui);
        let visibility_changed = move |_: &adw::ApplicationWindow| {
            if let Some(ui) = weak.upgrade() {
                ui.subscribe_visible();
            }
        };
        ui.window.connect_map(visibility_changed.clone());
        ui.window.connect_unmap(visibility_changed.clone());
        ui.window.connect_suspended_notify(visibility_changed);
        let weak = Rc::downgrade(&ui);
        ui.window.connect_realize(move |window| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if let Some((clock, handler)) = ui.frame_clock_handler.borrow_mut().take() {
                clock.disconnect(handler);
            }
            if let Some(clock) = window.frame_clock() {
                let weak = Rc::downgrade(&ui);
                let handler = clock.connect_after_paint(move |clock| {
                    if let Some(ui) = weak.upgrade() {
                        let (micros, _) = clock.refresh_info(clock.frame_time());
                        ui.sessions
                            .borrow_mut()
                            .set_frame_interval(Duration::from_micros(
                                micros.clamp(1_000, 1_000_000) as u64,
                            ));
                    }
                });
                *ui.frame_clock_handler.borrow_mut() = Some((clock, handler));
            }
        });
        let weak = Rc::downgrade(&ui);
        ui.window.connect_is_active_notify(move |window| {
            if let Some(ui) = weak.upgrade() {
                if window.is_active() {
                    ui.last_active.set(Some(std::time::Instant::now()));
                }
                if let Err(error) = ui.sessions.borrow().set_focused(window.is_active()) {
                    ui.message(&error.to_string());
                }
                if window.is_active()
                    && let Some(pane) = ui.active_pane()
                    && pane.area.has_focus()
                {
                    ui.mark_read(pane.id);
                }
            }
        });
        let weak = Rc::downgrade(&ui);
        ui.window.connect_visible_dialog_notify(move |window| {
            if let Some(ui) = weak.upgrade() {
                let dialogs = window
                    .dialogs()
                    .iter::<adw::Dialog>()
                    .flatten()
                    .filter(|dialog| !dialog.is::<adw::AlertDialog>())
                    .count();
                let alert = (window.visible_dialog()).filter(|d| d.is::<adw::AlertDialog>());
                ui.controller
                    .borrow_mut()
                    .dialog_changed(dialogs, alert.is_some());
                if let Some(alert) = alert {
                    ui.alert_opened(&alert);
                }
            }
            // Libadwaita has already returned focus to the widget that had it before the
            // dialog opened. If that widget is gone, focus is still in the closed dialog.
            if window.visible_dialog().is_none()
                && let Some(ui) = weak.upgrade()
                && ui.focus_widget().is_none_or(|widget| {
                    !widget.is_mapped() || widget.ancestor(adw::Dialog::static_type()).is_some()
                })
            {
                ui.restore_focus(None);
            }
        });
        ui.track_focus();
        // GTK runs the controllers added below first. They recognize shortcuts.
        ui.hold_window_keys();
        ui.install_actions();
        let weak = Rc::downgrade(&ui);
        crate::terminal::KeyboardState::install(&ui.window, ui.keyboard.clone(), move |active| {
            if let Some(ui) = weak.upgrade() {
                for tab in ui.tabs.borrow().iter() {
                    for pane in tab.panes.values() {
                        pane.link_modifiers_changed(active);
                    }
                }
            }
        });
        ui.refresh_client_ui();
        let weak = Rc::downgrade(&ui);
        ui.split.connect_show_sidebar_notify(move |split| {
            if let Some(ui) = weak.upgrade() {
                let visible = split.shows_sidebar();
                if visible && split.is_collapsed() {
                    // The user opened it over the terminal.
                    ui.focus_moved();
                }
                // A collapsed sidebar is a temporary overlay, not a layout choice.
                if split.is_collapsed() || ui.wide_sidebar.replace(visible) == visible {
                    return;
                }
                // Existing windows keep their own visibility. Save only the
                // default for future windows in the shared preferences.
                if ui.settings.borrow().show_sidebar != visible {
                    ui.settings.borrow_mut().show_sidebar = visible;
                    ui.persist_settings();
                }
            }
        });
        let weak = Rc::downgrade(&ui);
        ui.split.connect_collapsed_notify(move |split| {
            if let Some(ui) = weak.upgrade() {
                // Crossing the breakpoint unmaps the content until the next frame, which
                // can lose its focus. If the window crosses again before focus is
                // restored, keep the focus saved first.
                ui.crossing_focus
                    .borrow_mut()
                    .get_or_insert_with(|| ui.focus_widget());
                split.set_show_sidebar(!split.is_collapsed() && ui.wide_sidebar.get());
                // Any focus found in the next frame was then requested meanwhile.
                if ui
                    .focus_widget()
                    .is_some_and(|widget| widget.is_ancestor(split))
                {
                    gtk::prelude::GtkWindowExt::set_focus(&ui.window, gtk::Widget::NONE);
                }
                let weak = Rc::downgrade(&ui);
                ui.window.add_tick_callback(move |_, _| {
                    if let Some(ui) = weak.upgrade() {
                        if let Some(requested) = ui.focus_widget() {
                            ui.crossing_focus.replace(Some(Some(requested)));
                        }
                        // Libadwaita maps the content later in this frame. Restore focus
                        // after that, but before handling more input.
                        let weak = weak.clone();
                        glib::idle_add_local_full(glib::Priority::HIGH, move || {
                            if let Some(ui) = weak.upgrade() {
                                ui.restore_crossing_focus();
                            }
                            glib::ControlFlow::Break
                        });
                    }
                    glib::ControlFlow::Break
                });
            }
        });
        let weak = Rc::downgrade(&ui);
        let handler = adw::StyleManager::default().connect_dark_notify(move |_| {
            if let Some(ui) = weak.upgrade() {
                for tab in ui.tabs.borrow().iter() {
                    for pane in tab.panes.values() {
                        pane.refresh_theme();
                    }
                }
            }
        });
        *ui.theme_handler.borrow_mut() = Some(handler);
        let weak = Rc::downgrade(&ui);
        ui.sidebar.connect_row_selected(move |_, row| {
            if let (Some(ui), Some(row)) = (weak.upgrade(), row)
                && !ui.changing.get()
                && let Ok(id) = row.widget_name().parse()
                && Some(id) != ui.active.get()
            {
                let focused = row.has_focus();
                ui.switch(id);
                if focused && row.is_mapped() {
                    row.grab_focus();
                }
            }
        });
        let weak = Rc::downgrade(&ui);
        ui.sidebar.connect_row_activated(move |_, row| {
            if let Some(ui) = weak.upgrade()
                && !ui.changing.get()
                && let Ok(id) = row.widget_name().parse()
            {
                ui.switch(id);
            }
        });
        let weak = Rc::downgrade(&ui);
        ui.sidebar_search.connect_changed(move |_| {
            if let Some(ui) = weak.upgrade()
                && !ui.changing.get()
            {
                ui.search_changed();
            }
        });
        let weak = Rc::downgrade(&ui);
        ui.sidebar_search.connect_activate(move |_| {
            if let Some(ui) = weak.upgrade() {
                ui.select_search_result();
            }
        });
        let weak = Rc::downgrade(&ui);
        ui.sidebar_search.connect_stop_search(move |entry| {
            entry.set_text("");
            if let Some(ui) = weak.upgrade()
                && let Some(pane) = ui.active_pane()
            {
                pane.area.grab_focus();
            }
        });
        let weak = Rc::downgrade(&ui);
        ui.search_entry.connect_changed(move |_| {
            if let Some(ui) = weak.upgrade() {
                ui.refresh_search();
            }
        });
        for previous in [true, false] {
            let weak = Rc::downgrade(&ui);
            let button = if previous {
                &ui.search_previous
            } else {
                &ui.search_next
            };
            button.connect_clicked(move |_| {
                if let Some(ui) = weak.upgrade() {
                    ui.advance_search(previous);
                }
            });
        }
        let weak = Rc::downgrade(&ui);
        ui.search_entry.connect_activate(move |_| {
            if let Some(ui) = weak.upgrade() {
                ui.advance_search(false);
            }
        });
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(&ui);
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            let Some(ui) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if key == gdk::Key::Escape {
                ui.search.set_search_mode(false);
                return glib::Propagation::Stop;
            }
            let shift = modifiers.contains(gdk::ModifierType::SHIFT_MASK);
            let control = modifiers.contains(gdk::ModifierType::CONTROL_MASK);
            let previous = if matches!(key, gdk::Key::g | gdk::Key::G) && control {
                Some(shift)
            } else if key == gdk::Key::Up
                || matches!(key, gdk::Key::Return | gdk::Key::KP_Enter) && shift
            {
                Some(true)
            } else if key == gdk::Key::Down {
                Some(false)
            } else {
                None
            };
            if let Some(previous) = previous {
                ui.advance_search(previous);
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        ui.search_entry.add_controller(keys);
        let weak = Rc::downgrade(&ui);
        ui.search.connect_search_mode_enabled_notify(move |search| {
            if let Some(ui) = weak.upgrade()
                && !search.is_search_mode()
            {
                ui.search_entry.set_text("");
                if let Some(p) = ui.active_pane() {
                    p.area.grab_focus();
                }
            }
        });
        let weak = Rc::downgrade(&ui);
        ui.window.connect_close_request(move |_| {
            if let Some(ui) = weak.upgrade() {
                ui.detach_frontend();
            }
            glib::Propagation::Stop
        });
        for saved in session.tabs {
            if let Err(error) = ui.restore_tab(saved) {
                ui.message(&format!("Could not restore a tab: {error}"));
            }
        }
        let active = {
            let tabs = ui.tabs.borrow();
            tabs.iter()
                .find(|w| Some(w.id) == session.active)
                .or_else(|| tabs.first())
                .map(|w| w.id)
        };
        ui.apply_filter(session.filter);
        if let Some(active) = active.filter(|id| {
            ui.tabs
                .borrow()
                .iter()
                .any(|tab| tab.id == *id && ui.filter.get().matches(tab.workspace))
        }) {
            ui.switch(active);
        } else {
            ui.set_filter(ui.filter.get());
        }
        if session.maximized {
            ui.window.maximize();
        }
        if let Some(active) = session.active
            && !ui.tabs.borrow().iter().any(|t| t.id == active)
        {
            ui.controller
                .borrow_mut()
                .restore_selection(active, ui.active.get(), ui.filter.get());
        }
        let weak = Rc::downgrade(&ui);
        let source =
            glib_unix::unix_fd_add_local(wake.as_raw_fd(), glib::IOCondition::IN, move |_, _| {
                wake.drain();
                let Some(ui) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                if ui.poll_pending.replace(true) {
                    return glib::ControlFlow::Continue;
                }
                let wake = wake.clone();
                let weak = Rc::downgrade(&ui);
                super::scheduling::enqueue(move |budget| {
                    let Some(ui) = weak.upgrade() else {
                        return;
                    };
                    ui.poll_pending.set(false);
                    ui.poll_updates(&wake, budget);
                });
                glib::ControlFlow::Continue
            });
        *ui.update_source.borrow_mut() = Some(source);
        ui.sessions.borrow_mut().connect_remotes();
        if let Some((directory, directory_base)) = directory {
            ui.queue_directory(None, directory, directory_base)?;
        }
        Ok(ui)
    }
    fn poll_updates(
        self: &Rc<Self>,
        wake: &gmux_platform::unix::ipc::Wake,
        budget: &mut gmux_platform::work::Budget,
    ) {
        let ui = self;
        let replies = ui.backend.replies();
        let received_replies = !replies.is_empty();
        for (id, result) in replies {
            let callback = ui.pending.borrow_mut().remove(&id);
            if let Some(callback) = callback {
                callback(ui, result);
            } else if let Err(error) = result {
                ui.message(&error.to_string());
            }
        }
        let updates =
            ui.sessions
                .borrow_mut()
                .poll_with_budget(budget, |event, remote| match event {
                    connections::ClipboardEvent::Write(write) => {
                        let clipboard = ui.clipboard.clipboard(write.destination);
                        if let Err(error) = crate::clipboard::publish(&clipboard, write.content) {
                            eprintln!("Could not publish clipboard offer: {error}");
                        }
                    }
                    connections::ClipboardEvent::Read { pane, event } => {
                        let target = ui.tabs.borrow().iter().find_map(|tab| {
                            let terminal = tab.panes.get(&pane)?;
                            let name = if tab.panes.len() > 1 {
                                format!("{} · {}", tab.name, terminal.title.text())
                            } else {
                                tab.name.clone()
                            };
                            Some((terminal.clone(), name))
                        });
                        if let Some((terminal, name)) = target {
                            ui.clipboard.handle(
                                &terminal,
                                &name,
                                event,
                                remote.as_deref(),
                                ui.window.is_active(),
                            );
                        }
                    }
                });
        let directory_changed = updates.values().any(|update| update.directory_changed);
        let updates_git_changed = updates.values().any(|update| update.git_changed);
        let mut status_tabs = HashSet::new();
        for (id, update) in updates {
            if update.closed {
                ui.controller.borrow_mut().exited(id);
            }
            let pane = ui.tabs.borrow().iter().find_map(|tab| {
                tab.panes
                    .get(&id)
                    .map(|pane| (tab.id, pane.clone(), tab.panes.len() == 1))
            });
            let Some((tab, pane, single_pane)) = pane else {
                for message in update.notifications {
                    ui.notify(None, id, message);
                }
                continue;
            };
            if let Some((cols, rows)) = update.window_resize
                && single_pane
                && ui.active.get() == Some(tab)
            {
                ui.resize_terminal_window(&pane, cols, rows);
            }
            if update.program_status_changed
                || (update.progress_changed && pane.program_status().is_none())
            {
                status_tabs.insert(tab);
            }
            if update.directory_changed {
                ui.mark_dirty();
            }
            pane.tick(&update);
            ui.refresh_tab_title(tab);
            if let Some(unread) = update.unread {
                ui.set_unread(pane.id, unread);
            }
            for message in update.notifications {
                ui.notify(Some(tab), pane.id, message);
            }
            if update.closed
                && let Err(error) = {
                    let _presenting = ui.presenting();
                    ui.close_pane(pane.id)
                }
            {
                ui.message(&error.to_string());
            }
        }
        let status_changed = ui.sessions.borrow_mut().take_status_changed();
        if directory_changed || status_changed {
            ui.refresh_metadata();
        } else if !status_tabs.is_empty() {
            ui.refresh_activity(
                ui.tabs
                    .borrow()
                    .iter()
                    .filter(|tab| status_tabs.contains(&tab.id)),
            );
        }
        if status_changed {
            ui.refresh_empty();
            ui.refresh_connections_ui();
            ui.connection_menu
                .refresh_availability(&ui.sessions.borrow());
            if let Some(owner) = ui.owner.upgrade() {
                owner.recover_local();
            }
        }
        if updates_git_changed {
            ui.update_branches();
        }
        let state = ui.sessions.borrow_mut().take_state();
        if let Some(state) = state
            && let Err(error) = ui.apply_shared(state)
        {
            ui.message(&error.to_string());
        }
        if status_changed || received_replies {
            ui.open_ready_directories();
        }
        if ui.search.is_search_mode() {
            ui.update_search_count();
        }
        ui.schedule_deadlines(wake);
    }

    fn resize_terminal_window(self: &Rc<Self>, pane: &Terminal, cols: u16, rows: u16) {
        let Some(toplevel) = self.window.surface().and_downcast::<gdk::Toplevel>() else {
            return;
        };
        if pane.exited()
            || !pane.area.is_mapped()
            || !self.window.is_resizable()
            || self.window.is_fullscreen()
            || self.window.is_maximized()
            || toplevel.state().contains(gdk::ToplevelState::TILED)
        {
            return;
        }
        let (width, height) = (self.window.width(), self.window.height());
        let (dx, dy) = pane.grid_resize_delta(cols, rows);
        let new_width = if dx == 0 {
            width
        } else {
            let content = self.split.content().unwrap();
            self.width_with_sidebar(width - self.split.width() + content.width() + dx)
                .clamp(*WINDOW_WIDTH.start(), *WINDOW_WIDTH.end())
        };
        let new_height = if dy == 0 {
            height
        } else {
            (height + dy).clamp(*WINDOW_HEIGHT.start(), *WINDOW_HEIGHT.end())
        };
        if (new_width, new_height) != (width, height) {
            self.resize_window(new_width, new_height);
        }
    }

    /// Resize the window, also when the compositor has just sent it another state.
    pub(super) fn resize_window(self: &Rc<Self>, width: i32, height: i32) {
        self.window.set_default_size(width, height);
        let previous = (self.window.width(), self.window.height());
        self.requested_size.set(Some([previous, (width, height)]));
        let weak = Rc::downgrade(self);
        self.window.add_tick_callback(move |_, _| {
            // A configure event for another change, such as focus, repeats the size that
            // the compositor knows. GTK prefers it to the request in this frame's layout,
            // and applies the request only if something causes another layout. Request
            // the size again if the window kept its previous size. Any other size is
            // newer, such as the one restored by untiling.
            let weak = weak.clone();
            glib::idle_add_local_full(glib::Priority::HIGH, move || {
                if let Some(ui) = weak.upgrade()
                    && let Some([previous, requested]) = ui.requested_size.take()
                    && previous != requested
                    && previous == (ui.window.width(), ui.window.height())
                {
                    ui.window.set_default_size(requested.0, requested.1);
                }
                glib::ControlFlow::Break
            });
            glib::ControlFlow::Break
        });
    }

    fn width_with_sidebar(&self, content_width: i32) -> i32 {
        if !self.wide_sidebar.get() {
            return content_width;
        }
        let settings = self.split.settings();
        let unit = self.split.sidebar_width_unit();
        let sidebar = self.split.sidebar().unwrap();
        let (minimum, _, _, _) = sidebar.measure(gtk::Orientation::Horizontal, -1);
        let minimum = minimum.max(
            unit.to_px(self.split.min_sidebar_width(), Some(&settings))
                .ceil() as i32,
        );
        let maximum = minimum.max(
            unit.to_px(self.split.max_sidebar_width(), Some(&settings))
                .ceil() as i32,
        );
        let fraction = self.split.sidebar_width_fraction();
        // The sidebar's fraction is based on the full width, including the sidebar.
        let sidebar_width = (f64::from(content_width) * fraction / (1.0 - fraction)) as i32;
        let expanded = content_width + sidebar_width.clamp(minimum, maximum);
        let breakpoint = adw::LengthUnit::Sp.to_px(SIDEBAR_BREAKPOINT_SP, Some(&settings));
        if f64::from(content_width) > breakpoint
            || (!self.split.is_collapsed() && f64::from(expanded) > breakpoint)
        {
            expanded
        } else {
            content_width
        }
    }

    /// Wake for connection retries and coalesced scroll releases. Waiting
    /// creates no permanent worker; deadlines are rescheduled on every poll.
    fn schedule_deadlines(self: &Rc<Self>, wake: &gmux_platform::unix::ipc::Wake) {
        let next = {
            let sessions = self.sessions.borrow();
            sessions
                .next_retry()
                .into_iter()
                .chain(sessions.next_scroll())
                .min()
        };
        let mut pending = self.deadline_source.borrow_mut();
        if pending.as_ref().map(|(at, _)| *at) == next {
            return;
        }
        if let Some((_, source)) = pending.take() {
            source.remove();
        }
        if let Some(at) = next {
            let weak = Rc::downgrade(self);
            let wake = wake.clone();
            let source = glib::timeout_add_local_once(
                at.saturating_duration_since(std::time::Instant::now())
                    .max(Duration::from_millis(1)),
                move || {
                    if let Some(ui) = weak.upgrade() {
                        ui.deadline_source.borrow_mut().take();
                        wake.notify();
                    }
                },
            );
            *pending = Some((at, source));
        }
    }
    pub(super) fn queue_directory(
        self: &Rc<Self>,
        connection: Option<String>,
        directory: PathBuf,
        directory_base: Option<PathBuf>,
    ) -> anyhow::Result<()> {
        const MAX_PENDING_LAUNCHES: usize = 128;
        let mut launches = self.directory_launches.borrow_mut();
        anyhow::ensure!(
            launches.len() < MAX_PENDING_LAUNCHES,
            "Directory launch queue is full"
        );
        if let Some(name) = connection {
            self.sessions.borrow_mut().select_default(name)?;
        }
        launches.push(DirectoryLaunch {
            destination: launch_destination(&self.sessions.borrow(), &self.settings.borrow())?,
            directory,
            directory_base,
            workspace: self.selected_workspace(),
            // As in `command_on`
            requested: if self.awaits_pane() {
                0
            } else {
                self.controller.borrow_mut().request_reveal()
            },
        });
        drop(launches);
        self.open_ready_directories();
        Ok(())
    }

    fn open_ready_directories(self: &Rc<Self>) {
        let mut launches = self.directory_launches.borrow_mut();
        if launches.is_empty() {
            return;
        }
        let sessions = self.sessions.borrow();
        let local_enabled = self.settings.borrow().local_daemon_enabled;
        let before = launches.len();
        launches.retain(|launch| match launch.destination {
            Some(id) => sessions.has_connection(id),
            None => local_enabled,
        });
        let cancelled = launches.len() < before;
        let ready: Vec<_> = launches
            .extract_if(.., |launch| {
                launch.destination = launch.destination.or(sessions.local_daemon());
                launch.destination.is_some_and(|id| sessions.connected(id))
            })
            .take(self.backend.available_requests())
            .collect();
        drop(sessions);
        drop(launches);
        if cancelled {
            self.message("Cancelled pending directory launches for a removed connection");
        }
        for launch in ready {
            // A launch outlives its workspace, as tabs do.
            let workspace = launch
                .workspace
                .filter(|&id| self.sessions.borrow().has_workspace(id));
            self.command_requested(
                Command::New {
                    command: Vec::new(),
                    directory: Some(launch.directory),
                    directory_base: launch.directory_base,
                    name: None,
                    workspace: Some(workspace),
                },
                launch.destination,
                None,
                Some(launch.requested),
                |ui, result| {
                    if let Err(error) = result {
                        ui.message(&error.to_string());
                    }
                },
            );
        }
    }

    pub(super) fn handle_control_on(
        self: &Rc<Self>,
        request: Request,
        reply: std::sync::mpsc::SyncSender<Value>,
        state: gmux_platform::unix::ipc::RequestState,
        connection: Option<String>,
    ) {
        let ui = self;
        let reply_or_error = |result: anyhow::Result<Value>| {
            result.unwrap_or_else(|error| gmux_platform::unix::ipc::error_response(&error))
        };
        if matches!(request, Request::Public(PublicRequest::Quit)) {
            if ui.sessions.borrow().local_connected() {
                ui.save_session();
                ui.request_stop(Some(state), false, move |ui, result| {
                    let result = result.and_then(|value| Ok(serde_json::to_value(value)?));
                    let success = result.is_ok();
                    let _ = reply.try_send(reply_or_error(result));
                    if success {
                        ui.app.quit();
                    }
                });
            } else {
                if !state.begin() {
                    return;
                }
                ui.save_session();
                let _ = reply.try_send(json!({"ok":true}));
                ui.app.quit();
            }
            return;
        }
        if matches!(request, Request::Internal(InternalRequest::State)) {
            if !state.begin() {
                return;
            }
            let snapshot = ui.sessions.borrow_mut().snapshot();
            let _ = reply.try_send(serde_json::to_value(snapshot).unwrap());
            return;
        }
        let action_command = if let Request::Public(PublicRequest::Action { name }) = &request {
            if ui
                .window
                .lookup_action(name)
                .is_some_and(|a| a.is_enabled())
            {
                match name.as_str() {
                    "new" => Some(Command::New {
                        command: Vec::new(),
                        directory_base: None,
                        directory: None,
                        name: None,
                        workspace: Some(ui.selected_workspace()),
                    }),
                    "split-right" | "split-down" => ui.active_pane().map(|pane| {
                        Command::Tab(TabCommand::Split {
                            command: Vec::new(),
                            pane: Some(pane.id),
                            down: name == "split-down",
                        })
                    }),
                    _ => None,
                }
            } else {
                None
            }
        } else {
            None
        };
        if let Some(command) = action_command {
            let destination = ui.sessions.borrow().default_daemon();
            ui.command_on(command, destination, Some(state), move |_, result| {
                let _ = reply.try_send(reply_or_error(result.map(|_| json!({"ok":true}))));
            });
            return;
        }
        if let Request::Internal(body) = request {
            let body = body.map_ids(
                &mut |id| ui.sessions.borrow().external_pane(None, id),
                &mut |id| ui.sessions.borrow().external_tab(None, id),
            );
            let body = match body {
                Ok(body) => body,
                Err(error) => {
                    let _ = reply.try_send(gmux_platform::unix::ipc::error_response(&error));
                    return;
                }
            };
            ui.save_session();
            ui.request_reply(body, Some(state), move |ui, result| {
                let result = result.and_then(|raw| {
                    if !matches!(
                        raw,
                        BackendReply::Execution(gmux_protocol::control::ExecutionReply::Snapshot(
                            _
                        )) | BackendReply::Organization { .. }
                    ) {
                        return raw.into_value();
                    }
                    let response = match &raw {
                        BackendReply::Execution(reply) => serde_json::to_value(reply)?,
                        BackendReply::Organization { result } => json!({"result":result}),
                        BackendReply::Value(_) => unreachable!(),
                    };
                    let state = ui.sessions.borrow_mut().project(raw)?;
                    ui.apply_shared(state)?;
                    Ok(response)
                });
                let _ = reply.try_send(reply_or_error(result));
            });
            return;
        }
        if let Request::Layout(command) = request {
            let active_pane = ui.active_pane().map(|pane| pane.id);
            let active_tab = ui.active.get();
            let (command, destination) = match ui.sessions.borrow().incoming_command(
                command,
                connection.as_deref(),
                active_pane,
                active_tab,
            ) {
                Ok(destination) => destination,
                Err(error) => {
                    let _ = reply.try_send(gmux_platform::unix::ipc::error_response(&error));
                    return;
                }
            };
            ui.command_on(command, destination, Some(state), move |_, result| {
                let _ = reply.try_send(reply_or_error(
                    result.map(|result| result.into_external_value(destination)),
                ));
            });
            return;
        }
        if let Request::Public(PublicRequest::Pane(body)) = request {
            let connection = connection.as_deref();
            let resolved = body
                .map_ids(&mut |id| ui.sessions.borrow().external_pane(connection, id))
                .and_then(|mut body| {
                    let target = match &mut body {
                        PaneRequest::Metadata { pane }
                        | PaneRequest::CommandOutput { pane, .. }
                        | PaneRequest::Read { pane, .. }
                        | PaneRequest::Links { pane }
                        | PaneRequest::Send { pane, .. }
                        | PaneRequest::Key { pane, .. }
                        | PaneRequest::Notify { pane, .. } => pane,
                    };
                    let pane = ui.pane(*target)?;
                    if target.is_none()
                        && let Some(name) = connection
                    {
                        anyhow::ensure!(
                            ui.sessions.borrow().connection_id(name)? == pane.id.daemon,
                            "Specify a pane on the selected connection"
                        );
                    }
                    *target = Some(pane.id);
                    Ok((body, pane))
                });
            let (mut body, pane) = match resolved {
                Ok(value) => value,
                Err(error) => {
                    let _ = reply.try_send(gmux_platform::unix::ipc::error_response(&error));
                    return;
                }
            };
            // The daemon has the current view of a pane that this window does not show.
            let visible = ui.sessions.borrow().is_visible(pane.id);
            if visible && matches!(body, PaneRequest::Links { .. }) {
                if !state.begin() {
                    return;
                }
                let _ = reply.try_send(pane.links());
                return;
            }
            if let PaneRequest::Read {
                ansi, start, end, ..
            } = &mut body
                && start.is_none()
                && end.is_none()
                && visible
            {
                if !*ansi {
                    if !state.begin() {
                        return;
                    }
                    let _ = reply.try_send(json!({"text":pane.text()}));
                    return;
                }
                let frame = pane.session.borrow().snapshot().frame;
                if frame.rows == 0 {
                    if !state.begin() {
                        return;
                    }
                    let _ = reply.try_send(json!({"text":""}));
                    return;
                }
                *start = Some(frame.scrollback.offset as u32);
                *end = Some((frame.scrollback.offset + u64::from(frame.rows) - 1) as u32);
            }
            ui.request_reply(body, Some(state), move |_, result| {
                let _ = reply.try_send(reply_or_error(result.and_then(BackendReply::into_value)));
            });
            return;
        }
        if !state.begin() {
            return;
        }
        let response = match request {
            Request::Public(request) => ui.handle_request(request),
            _ => Err(anyhow::anyhow!("Request requires the daemon socket")),
        };
        let response = reply_or_error(response);
        if ui.dirty.replace(false) {
            ui.save_session();
        }
        let _ = reply.try_send(response);
    }
}

fn icon_button(icon: &str, tooltip: &str, action: &str) -> gtk::Button {
    gtk::Button::builder()
        .icon_name(icon)
        .tooltip_text(tooltip)
        .action_name(action)
        .build()
}
fn main_menu_button(connections: &gio::Menu) -> gtk::MenuButton {
    let menu = gio::Menu::new();
    let fullscreen = gio::Menu::new();
    fullscreen.append(Some("_Fullscreen"), Some("win.fullscreen"));
    menu.append_section(None, &fullscreen);
    let creation = gio::Menu::new();
    creation.append(Some("_New Tab"), Some("win.new"));
    creation.append_submenu(Some("New Tab _via Connection"), connections);
    creation.append(Some("New _Window"), Some("win.new-window"));
    menu.append_section(None, &creation);
    let tools = gio::Menu::new();
    tools.append(Some("_Manage Workspaces…"), Some("win.manage-workspaces"));
    tools.append(Some("Manage _Connections…"), Some("win.manage-connections"));
    tools.append(Some("C_ommands…"), Some("win.palette"));
    // Keep Quit available because closing the window leaves the daemon running.
    // This deliberately differs from the HIG's usual primary-menu guidance.
    tools.append(Some("_Quit Gmux"), Some("win.quit"));
    menu.append_section(None, &tools);
    let app = gio::Menu::new();
    app.append(Some("_Preferences"), Some("win.preferences"));
    app.append(Some("_Keyboard Shortcuts"), Some("win.shortcuts"));
    app.append(Some("_About Gmux"), Some("win.about"));
    menu.append_section(None, &app);
    menu_button("open-menu-symbolic", "Main Menu", &menu)
}
fn terminal_menu_button() -> gtk::MenuButton {
    let menu = gio::Menu::new();
    let tab = gio::Menu::new();
    tab.append(Some("Re_name Tab…"), Some("win.rename"));
    let remove_name = gio::MenuItem::new(
        Some("Use _Automatic Tab Name"),
        Some("win.reset-active-tab-name"),
    );
    remove_name.set_attribute_value("hidden-when", Some(&"action-disabled".to_variant()));
    tab.append_item(&remove_name);
    menu.append_section(None, &tab);
    let terminal = gio::Menu::new();
    terminal.append(Some("Split _Right"), Some("win.split-right"));
    terminal.append(Some("Split _Down"), Some("win.split-down"));
    terminal.append(Some("Se_lect All"), Some("win.select-all"));
    terminal.append(Some("_Find in Terminal…"), Some("win.find"));
    terminal.append(Some("_Clear Screen"), Some("win.clear-screen"));
    menu.append_section(None, &terminal);
    let shell = gio::Menu::new();
    shell.append(Some("Go to _Previous Prompt"), Some("win.previous-prompt"));
    shell.append(Some("Go to _Next Prompt"), Some("win.next-prompt"));
    shell.append(
        Some("Select Last Command _Output"),
        Some("win.select-output"),
    );
    shell.append(Some("Cop_y Last Command Output"), Some("win.copy-output"));
    menu.append_submenu(Some("_Shell"), &shell);
    let zoom = gio::Menu::new();
    let zoom_in = gio::MenuItem::new(Some("_Zoom In"), Some("win.zoom-in"));
    // GTK does not infer a displayed accelerator for alternative shortcuts.
    zoom_in.set_attribute_value("accel", Some(&ZOOM_IN_SHORTCUTS[0].to_variant()));
    zoom.append_item(&zoom_in);
    zoom.append(Some("Zoom _Out"), Some("win.zoom-out"));
    zoom.append(Some("Re_set Zoom"), Some("win.zoom-reset"));
    menu.append_section(None, &zoom);
    let close = gio::Menu::new();
    close.append(Some("Close _Pane"), Some("win.close"));
    close.append(Some("Close _Tab"), Some("win.close-active-tab"));
    menu.append_section(None, &close);
    menu_button("view-more-symbolic", "Terminal Actions", &menu)
}
fn menu_button(icon: &str, label: &'static str, menu: &gio::Menu) -> gtk::MenuButton {
    let button = gtk::MenuButton::builder()
        .icon_name(icon)
        .tooltip_text(label)
        .menu_model(menu)
        .build();
    crate::menu::setup_menu_button(&button, label);
    button
}
