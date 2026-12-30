//! Merge daemon snapshots with frontend selections and observed pane exits.
use crate::client::control::CommandReply;
use crate::model::{PaneRef, Session, TabFilter, TabRef, WorkspaceCatalog};
use std::collections::{HashMap, HashSet};

#[derive(Clone)]
pub struct Selection {
    pub active: Option<TabRef>,
    pub filter: TabFilter,
    /// Text in the sidebar search limits which tabs are visible.
    pub searching: bool,
    /// Tabs visible in the sidebar, in order, and the active tab even if it is hidden.
    pub rows: Vec<TabRef>,
    pub tabs: HashMap<TabRef, TabSelection>,
}

#[derive(Clone)]
pub struct TabSelection {
    pub active: PaneRef,
    pub workspace: Option<u64>,
}

pub(super) fn remove_exited_panes(reply: &mut CommandReply, exited: &HashSet<PaneRef>) {
    if exited.is_empty() {
        return;
    }
    reply.session.tabs.retain_mut(|saved| {
        let old_ids = saved.layout.ids();
        let removed: Vec<_> = old_ids
            .iter()
            .filter(|id| exited.contains(id))
            .copied()
            .collect();
        if removed.is_empty() {
            return true;
        }
        let mut layout = Some(saved.layout.clone());
        for id in removed {
            layout = layout.and_then(|layout| layout.remove(id));
            saved.directories.remove(&id);
        }
        let Some(layout) = layout else {
            return false;
        };
        let ids = layout.ids();
        if !ids.contains(&saved.active) {
            let index = old_ids
                .iter()
                .position(|id| *id == saved.active)
                .unwrap_or(0);
            saved.active = old_ids[index..]
                .iter()
                .find(|id| ids.contains(id))
                .copied()
                .unwrap_or_else(|| *ids.last().unwrap());
        }
        saved.layout = layout;
        true
    });
}

/// A daemon snapshot carries shared objects; each window keeps its own selection.
pub(super) fn preserve_window_state(
    state: &mut Session,
    catalog: &WorkspaceCatalog,
    current: &Selection,
) {
    state.active = current.active;
    state.filter = match current.filter {
        TabFilter::Workspace(id)
            if !catalog
                .workspaces
                .iter()
                .any(|workspace| workspace.id == id) =>
        {
            TabFilter::All
        }
        filter => filter,
    };
    for saved in &mut state.tabs {
        if let Some(tab) = current.tabs.get(&saved.id)
            && saved.layout.contains(tab.active)
        {
            saved.active = tab.active;
        }
    }
    repair_active_tab(state, current);
}

/// Choose a tab whenever one matches the filter, unless a sidebar search emptied the view.
fn repair_active_tab(state: &mut Session, current: &Selection) {
    let filter = state.filter;
    let matches = |id: TabRef| {
        state
            .tabs
            .iter()
            .any(|tab| tab.id == id && filter.matches(tab.workspace))
    };
    if state.active.is_some_and(matches) {
        return;
    }
    // Typing in the sidebar does not choose a tab. Only a new filter, or a tab that
    // joins the filtered workspace, fills a view that a search left empty.
    if state.active.is_none()
        && current.searching
        && filter == current.filter
        && !state.tabs.iter().any(|saved| {
            filter.matches(saved.workspace)
                && current
                    .tabs
                    .get(&saved.id)
                    .is_none_or(|tab| !filter.matches(tab.workspace))
        })
    {
        return;
    }
    // A closed tab gives way to the next row, or else the previous one.
    let neighbor = state
        .active
        .filter(|active| state.tabs.iter().all(|tab| tab.id != *active))
        .and_then(|active| current.rows.iter().position(|row| *row == active))
        .and_then(|index| {
            let (before, after) = current.rows.split_at(index);
            after
                .iter()
                .chain(before.iter().rev())
                .copied()
                .find(|row| matches(*row))
        });
    let first = state
        .tabs
        .iter()
        .find(|tab| filter.matches(tab.workspace))
        .map(|tab| tab.id);
    state.active = neighbor.or(first);
}

#[cfg(test)]
mod tests {
    use super::*;
    fn p(id: u64) -> PaneRef {
        PaneRef {
            daemon: crate::model::DaemonId::from_bytes([1; 16]),
            id,
        }
    }
    fn t(id: u64) -> Option<TabRef> {
        (id != 0).then_some(TabRef {
            daemon: crate::model::DaemonId::from_bytes([1; 16]),
            id,
        })
    }

    use crate::client::control::CommandOutput;
    use crate::model::{Layout, TabState, WorkspaceDefinition};

    fn tab(id: u64, pane: u64, workspace: Option<u64>) -> TabState {
        TabState {
            id: t(id).unwrap(),
            created_at: id,
            name: format!("Tab {id}"),
            custom_name: false,
            workspace,
            layout: Layout::Pane(p(pane)),
            directories: HashMap::from([(p(pane), ".".into())]),
            active: p(pane),
        }
    }

    fn session(tabs: Vec<TabState>, active: u64, filter: TabFilter) -> Session {
        Session {
            tabs,
            active: t(active),
            filter,
            ..Session::default()
        }
    }
    #[test]
    fn workspace_filter_repairs_selection_across_connections() {
        let local = crate::model::DaemonId::from_bytes([1; 16]);
        let remote = crate::model::DaemonId::from_bytes([2; 16]);
        let mut own = tab(1, 2, None);
        own.id.daemon = local;
        own.active.daemon = local;
        own.layout = Layout::Pane(own.active);
        let mut foreign = tab(1, 2, Some(7));
        foreign.id.daemon = remote;
        foreign.active.daemon = remote;
        foreign.layout = Layout::Pane(foreign.active);
        foreign.directories = HashMap::from([(foreign.active, ".".into())]);
        let mut state = session(vec![own, foreign], 1, TabFilter::Workspace(7));
        let catalog = WorkspaceCatalog {
            last_id: 7,
            workspaces: vec![WorkspaceDefinition {
                id: 7,
                name: "Shared".into(),
                directories: Default::default(),
            }],
        };
        let current = Selection {
            active: t(1),
            filter: state.filter,
            searching: false,
            rows: Vec::new(),
            tabs: HashMap::new(),
        };
        preserve_window_state(&mut state, &catalog, &current);
        assert_eq!(
            state.active,
            Some(TabRef {
                daemon: remote,
                id: 1
            })
        );
        state.tabs.pop();
        preserve_window_state(&mut state, &catalog, &current);
        assert_eq!(state.active, t(0));
    }

    fn selection(state: &Session) -> Selection {
        Selection {
            active: state.active,
            filter: state.filter,
            searching: false,
            rows: state.tabs.iter().map(|tab| tab.id).collect(),
            tabs: state
                .tabs
                .iter()
                .map(|tab| {
                    (
                        tab.id,
                        TabSelection {
                            active: tab.active,
                            workspace: tab.workspace,
                        },
                    )
                })
                .collect(),
        }
    }

    #[test]
    fn shared_snapshots_preserve_the_windows_existing_tab_pane_and_filter() {
        let mut split = tab(1, 101, Some(10));
        split.layout.split(p(101), p(102), false);
        let local = session(
            vec![split.clone(), tab(2, 201, None)],
            1,
            TabFilter::Workspace(10),
        );
        let current = selection(&local);
        let catalog = WorkspaceCatalog {
            last_id: 0,
            workspaces: vec![WorkspaceDefinition {
                id: 10,
                name: "Project".into(),
                directories: Default::default(),
            }],
        };
        split.active = p(102);
        let mut incoming = session(
            vec![tab(3, 301, None), split, tab(2, 201, None)],
            3,
            TabFilter::All,
        );
        preserve_window_state(&mut incoming, &catalog, &current);
        assert_eq!(incoming.active, t(1));
        assert!(incoming.filter == TabFilter::Workspace(10));
        assert_eq!(incoming.tabs[1].active, p(101));
        let empty = selection(&session(local.tabs, 0, TabFilter::All));
        preserve_window_state(&mut incoming, &catalog, &empty);
        // A new shared tab populates a previously empty view without changing its filter.
        assert!(incoming.filter == TabFilter::All);
        assert_eq!(incoming.active, t(3));
    }

    fn reconcile(state: &mut Session, current: &Selection) {
        let catalog = WorkspaceCatalog {
            last_id: 0,
            workspaces: [10, 20]
                .into_iter()
                .map(|id| WorkspaceDefinition {
                    id,
                    name: format!("Workspace {id}"),
                    directories: Default::default(),
                })
                .collect(),
        };
        preserve_window_state(state, &catalog, current);
    }

    #[test]
    fn moves_populate_empty_views_and_replace_selections_outside_the_workspace() {
        for populated in [false, true] {
            let mut state = session(
                vec![tab(1, 101, Some(10)), tab(2, 201, Some(10))],
                2,
                TabFilter::All,
            );
            if populated {
                state.tabs.push(tab(3, 301, Some(20)));
            }
            let mut current = selection(&state);
            current.active = t(0);
            current.filter = TabFilter::Workspace(20);
            state.tabs[0].workspace = Some(20);
            reconcile(&mut state, &current);
            assert_eq!(state.active, t(1));
            assert!(state.filter == TabFilter::Workspace(20));
        }

        let mut state = session(
            vec![tab(1, 101, Some(10)), tab(2, 201, Some(10))],
            2,
            TabFilter::Workspace(10),
        );
        let mut current = selection(&state);
        current.active = t(1);
        state.tabs[0].workspace = Some(20);
        reconcile(&mut state, &current);
        assert_eq!(state.active, t(2));
        assert!(state.filter == TabFilter::Workspace(10));
    }

    #[test]
    fn only_a_sidebar_search_can_keep_a_view_with_matching_tabs_empty() {
        // A search keeps it empty until the filter changes, here because its workspace
        // was deleted.
        for (searching, filter, expected) in [
            (true, TabFilter::Workspace(20), 0),
            (false, TabFilter::Workspace(20), 1),
            (true, TabFilter::Workspace(30), 1),
            (false, TabFilter::Workspace(30), 1),
        ] {
            let mut state = session(vec![tab(1, 101, Some(20))], 1, filter);
            let mut current = selection(&state);
            current.active = t(0);
            current.searching = searching;
            reconcile(&mut state, &current);
            assert_eq!(state.active, t(expected));
        }
    }

    #[test]
    fn a_deleted_workspace_filter_resets_without_changing_the_active_tab() {
        let mut state = session(
            vec![tab(1, 101, None), tab(2, 201, None)],
            2,
            TabFilter::Workspace(30),
        );
        let current = selection(&state);
        reconcile(&mut state, &current);
        assert!(state.filter == TabFilter::All);
        assert_eq!(state.active, t(2));
    }

    #[test]
    fn a_closed_tab_is_replaced_by_its_visible_neighbor_or_else_a_new_tab() {
        // Tab 3 is hidden by a search, and tab 9 is new.
        for (closed, expected) in [
            (vec![2], 4),
            (vec![2, 4], 1),
            (vec![1, 2, 4], 9),
            (vec![1, 2, 3, 4], 9),
        ] {
            let open = [1, 2, 3, 4].map(|id| tab(id, id * 100, None));
            let mut current = selection(&session(open.to_vec(), 2, TabFilter::All));
            current.searching = true;
            current.rows.remove(2);
            let mut state = session(open.to_vec(), 0, TabFilter::All);
            state.tabs.insert(0, tab(9, 900, None));
            state.tabs.retain(|tab| !closed.contains(&tab.id.id));
            reconcile(&mut state, &current);
            assert_eq!(state.active, t(expected));
        }
    }

    #[test]
    fn observed_exits_prune_layouts_and_focus_the_next_or_last_surviving_pane() {
        for (active, exiting, expected) in
            [(102, [101, 102, 301], 103), (104, [103, 104, 301], 102)]
        {
            let mut split = tab(1, 101, None);
            for id in 102..=104 {
                split.layout.split(p(id - 1), p(id), false);
                split.directories.insert(p(id), ".".into());
            }
            split.active = p(active);
            let mut reply = CommandReply {
                daemon: Some(crate::model::DaemonId::from_bytes([2; 16])),
                revision: 0,
                result: CommandOutput::Done { ok: true }.into(),
                session: session(vec![split, tab(3, 301, None)], 1, TabFilter::All),
                catalog: WorkspaceCatalog::default(),
            };
            let original = serde_json::to_value(&reply).unwrap();
            remove_exited_panes(&mut reply, &HashSet::new());
            assert_eq!(serde_json::to_value(&reply).unwrap(), original);

            let exited = HashSet::from(exiting.map(p));
            remove_exited_panes(&mut reply, &exited);
            assert_eq!(reply.session.tabs.len(), 1);
            assert_eq!(reply.session.tabs[0].active, p(expected));
            assert_eq!(reply.session.tabs[0].layout.ids().len(), 2);
            assert_eq!(reply.session.tabs[0].directories.len(), 2);
        }
    }
}
