use super::*;
use crate::client::{
    model::{Layout, TabState},
    request::Target,
};
use gmux_protocol::control as execution;

fn daemon(host: u8) -> DaemonId {
    DaemonId::from_bytes([host; 16])
}
fn tab(host: u8, id: u64) -> TabRef {
    TabRef {
        daemon: daemon(host),
        id,
    }
}
fn pane(host: u8, id: u64) -> PaneRef {
    PaneRef {
        daemon: daemon(host),
        id,
    }
}
fn saved(host: u8, id: u64) -> TabState {
    TabState {
        id: tab(host, id),
        created_at: id,
        name: format!("Tab {id}"),
        custom_name: false,
        workspace: None,
        layout: Layout::Pane(pane(host, id + 1)),
        active: pane(host, id + 1),
        directories: HashMap::new(),
    }
}
fn selection(tabs: &[TabState], active: Option<TabRef>) -> Selection {
    Selection {
        active,
        filter: TabFilter::All,
        searching: false,
        rows: tabs.iter().map(|t| t.id).collect(),
        tabs: tabs
            .iter()
            .map(|t| {
                (
                    t.id,
                    TabSelection {
                        active: t.active,
                        workspace: t.workspace,
                    },
                )
            })
            .collect(),
    }
}
fn reply(revision: u64, tabs: Vec<TabState>, output: CommandOutput) -> CommandReply {
    CommandReply {
        daemon: Some(daemon(1)),
        revision,
        result: output.into(),
        session: Session {
            tabs,
            ..Session::default()
        },
        catalog: WorkspaceCatalog::default(),
    }
}
fn done(revision: u64, tabs: Vec<TabState>) -> CommandReply {
    reply(revision, tabs, CommandOutput::Done { ok: true })
}
fn created(revision: u64, tabs: Vec<TabState>, host: u8, id: u64) -> CommandReply {
    reply(
        revision,
        tabs,
        CommandOutput::New {
            tab: tab(host, id),
            pane: pane(host, id + 1),
            workspace: None,
        },
    )
}
fn begin(c: &mut Controller, host: u8, create: bool) -> CommandId {
    begin_requested(c, host, create, None)
}
fn begin_requested(
    c: &mut Controller,
    host: u8,
    create: bool,
    requested: Option<u64>,
) -> CommandId {
    c.begin(
        RoutedRequest::Execution {
            target: Target::Local(daemon(host)),
            request: execution::Request::Internal(execution::InternalRequest::Command {
                command: if create {
                    execution::Command::New {
                        command: Vec::new(),
                        directory: None,
                        name: None,
                    }
                } else {
                    execution::Command::Tab(execution::TabCommand::Rename {
                        tab: 1,
                        name: "renamed".into(),
                    })
                },
            }),
            workspace: None,
        },
        requested,
    )
    .unwrap()
    .0
}
fn complete(
    c: &mut Controller,
    id: CommandId,
    reply: anyhow::Result<CommandReply>,
    current: Selection,
) -> Update {
    let update = finish(c.reply(id, reply, current));
    c.settled(id);
    update
}
fn finish(finished: Option<Finished>) -> Update {
    finished.unwrap().update.unwrap()
}

#[test]
fn stream_announcements_wait_for_the_reply_and_only_the_latest_creation_reveals() {
    // Independent daemon lanes can finish in either order. IDs deliberately overlap.
    for newest_first in [false, true] {
        let mut c = Controller::new(0);
        let local = vec![saved(1, 1)];
        let current = || selection(&local, Some(tab(1, 1)));
        let earlier = begin(&mut c, 1, true);
        let newer = begin(&mut c, 2, true);
        let tabs = vec![saved(1, 1), saved(1, 3), saved(2, 3), saved(3, 3)];
        let state = c
            .shared(done(1, tabs.clone()), current())
            .unwrap()
            .state
            .unwrap()
            .0;
        assert_eq!(
            state.tabs.iter().map(|t| t.id).collect::<Vec<_>>(),
            [tab(1, 1), tab(3, 3)]
        );
        let (first, second) = if newest_first {
            ((newer, 2), (earlier, 1))
        } else {
            ((earlier, 1), (newer, 2))
        };
        let reply = created(2, tabs.clone(), first.1, 3);
        let update = complete(&mut c, first.0, Ok(reply), current());
        assert_eq!(update.reveal, newest_first);
        if !newest_first {
            assert!(
                !update
                    .state
                    .as_ref()
                    .unwrap()
                    .0
                    .tabs
                    .iter()
                    .any(|t| t.id == tab(2, 3))
            );
        }
        let update = complete(
            &mut c,
            second.0,
            Ok(created(3, tabs, second.1, 3)),
            current(),
        );
        assert_eq!(update.reveal, !newest_first);
        assert!(c.pending.is_empty() && c.creating.is_empty());
    }
}

#[test]
fn navigation_during_creation_cancels_reveal_even_after_navigating_back() {
    let mut c = Controller::new(0);
    let local = vec![saved(1, 1), saved(1, 3)];
    let current = || selection(&local, Some(tab(1, 1)));
    let id = begin(&mut c, 1, true);
    c.navigated();
    c.navigated(); // Return to the original selection. Equality alone cannot detect this.
    let tabs = vec![saved(1, 1), saved(1, 3), saved(1, 5)];
    let update = complete(&mut c, id, Ok(created(1, tabs, 1, 5)), current());
    assert!(!update.reveal);
    assert_eq!(update.state.unwrap().0.active, Some(tab(1, 1)));
}

#[test]
fn delayed_creations_reveal_only_for_the_latest_request_without_navigation() {
    for navigated in [false, true] {
        let mut c = Controller::new(0);
        let local = vec![saved(1, 1)];
        let current = || selection(&local, Some(tab(1, 1)));
        let earlier = c.request_reveal();
        let latest = c.request_reveal();
        if navigated {
            c.navigated();
        }
        // The latest request can be sent first.
        let latest = begin_requested(&mut c, 2, true, Some(latest));
        let earlier = begin_requested(&mut c, 3, true, Some(earlier));
        let tabs = vec![saved(1, 1), saved(2, 3), saved(3, 3)];
        let update = complete(
            &mut c,
            latest,
            Ok(created(1, tabs.clone(), 2, 3)),
            current(),
        );
        assert_eq!(update.reveal, !navigated);
        let update = complete(&mut c, earlier, Ok(created(2, tabs, 3, 3)), current());
        assert!(!update.reveal);
    }
}

#[test]
fn an_alert_holds_replies_back_only_while_open_but_other_dialogs_are_navigation() {
    let mut c = Controller::new(0);
    // Each step is the count of other dialogs, and whether an alert is on top.
    let mut unmoved_after = |steps: &[(usize, bool)]| {
        let serial = c.focus_serial();
        for &(dialogs, alert) in steps {
            c.dialog_changed(dialogs, alert);
        }
        c.unmoved_since(serial)
    };
    assert!(!unmoved_after(&[(0, true)]));
    assert!(unmoved_after(&[(0, false)]));
    assert!(!unmoved_after(&[(1, false)]));
    // An alert over a dialog that stays open.
    assert!(unmoved_after(&[(1, true), (1, false)]));
    // The user dismisses the dialog before its reply.
    assert!(!unmoved_after(&[(0, false)]));
    // A dialog opens and closes over an alert.
    assert!(!unmoved_after(&[
        (0, true),
        (1, false),
        (0, true),
        (0, false)
    ]));
}

#[test]
fn exits_before_attachment_survive_streams_and_other_outstanding_commands() {
    let mut c = Controller::new(0);
    let local = vec![saved(1, 1)];
    let current = || selection(&local, Some(tab(1, 1)));
    let new = begin(&mut c, 1, true);
    let other = begin(&mut c, 2, false);
    let tabs = vec![saved(1, 1), saved(1, 3), saved(2, 3)];
    let live = |update: Update| -> Vec<_> {
        let tabs = update.state.unwrap().0.tabs;
        tabs.iter().map(|tab| tab.id).collect()
    };
    c.exited(pane(1, 4));
    let reply = created(1, tabs.clone(), 1, 3);
    let update = complete(&mut c, new, Ok(reply), current());
    assert_eq!(live(update), [tab(1, 1), tab(2, 3)]);
    let update = c.shared(done(3, tabs.clone()), current()).unwrap();
    assert_eq!(live(update), [tab(1, 1), tab(2, 3)]);
    let update = complete(&mut c, other, Ok(done(4, tabs)), current());
    assert_eq!(live(update), [tab(1, 1), tab(2, 3)]);
    assert!(c.exits.is_empty());
}

#[test]
fn a_failed_creation_releases_its_tabs_and_keeps_exits_through_the_refresh() {
    let mut c = Controller::new(0);
    let local = vec![saved(1, 1)];
    let current = || selection(&local, Some(tab(1, 1)));
    let id = begin(&mut c, 1, true);
    let tabs = vec![saved(1, 1), saved(1, 3), saved(1, 5)];
    let deferred = c.shared(done(2, tabs.clone()), current()).unwrap();
    assert_eq!(deferred.state.unwrap().0.tabs.len(), 1);
    c.exited(pane(1, 6));
    let failed = c
        .reply(id, Err(anyhow::anyhow!("reply lost")), current())
        .unwrap();
    assert!(failed.update.is_err() && failed.refresh_on_failure);
    assert!(c.creating.is_empty());
    // The refresh shows the created tab but cannot resurrect the exited one.
    let update = c.shared(done(3, tabs), current()).unwrap();
    assert_eq!(update.state.unwrap().0.tabs.len(), 2);
    c.settled(id);
    assert!(c.pending.is_empty() && c.exits.is_empty());
    assert!(c.reply(id, Ok(done(4, vec![])), current()).is_none());
}

#[test]
fn newer_stream_state_wins_over_delayed_completion_but_retains_the_command_result() {
    let mut c = Controller::new(0);
    let local = vec![saved(1, 1), saved(1, 3)];
    let current = || selection(&local, Some(tab(1, 3)));
    let id = begin(&mut c, 1, false);
    let state = c
        .shared(done(10, local.clone()), current())
        .unwrap()
        .state
        .unwrap()
        .0;
    assert_eq!(state.active, Some(tab(1, 3)));
    let update = complete(&mut c, id, Ok(done(9, vec![saved(1, 1)])), current());
    assert!(update.state.is_none());
    assert!(matches!(
        update.result.output,
        CommandOutput::Done { ok: true }
    ));
    assert!(c.shared(done(10, vec![]), current()).is_none());
    assert_eq!(c.revision, 10);
}

#[test]
fn cached_selection_restores_after_reconnection_until_the_user_navigates_or_types() {
    for (navigated, typed) in [(false, false), (true, false), (false, true)] {
        let mut c = Controller::new(0);
        let local = vec![saved(1, 1)];
        let current = || selection(&local, Some(tab(1, 1)));
        c.restore_selection(tab(2, 1), Some(tab(1, 1)), TabFilter::All);
        c.shared(done(1, local.clone()), current()).unwrap();
        c.focus_moved(); // Opening the sidebar does not choose another tab.
        assert!(c.restore.is_some());
        if navigated {
            c.navigated();
        }
        let serial = c.focus_serial();
        if typed {
            c.typed();
        }
        // Typing does not stop other replies from changing the view.
        assert!(c.unmoved_since(serial));
        let update = c
            .shared(done(2, vec![saved(1, 1), saved(2, 1)]), current())
            .unwrap();
        assert_eq!(
            update.state.unwrap().0.active,
            Some(tab(if navigated || typed { 1 } else { 2 }, 1))
        );
        assert!(c.restore.is_none());
    }
}

#[test]
fn startup_selection_survives_fallback_tabs_arriving_before_the_saved_tab() {
    for navigated in [false, true] {
        let mut c = Controller::new(0);
        c.restore_selection(tab(2, 1), None, TabFilter::All);
        let state = c
            .shared(done(1, vec![]), selection(&[], None))
            .unwrap()
            .state
            .unwrap()
            .0;
        let state = c
            .shared(
                done(2, vec![saved(1, 1)]),
                selection(&state.tabs, state.active),
            )
            .unwrap()
            .state
            .unwrap()
            .0;
        assert_eq!(state.active, Some(tab(1, 1)));
        // A later snapshot of the fallback must not cancel the pending restore.
        let state = c
            .shared(
                done(3, state.tabs.clone()),
                selection(&state.tabs, state.active),
            )
            .unwrap()
            .state
            .unwrap()
            .0;
        if navigated {
            c.navigated();
        }
        let restored = c
            .shared(
                done(4, vec![saved(1, 1), saved(2, 1)]),
                selection(&state.tabs, state.active),
            )
            .unwrap()
            .state
            .unwrap()
            .0;
        assert_eq!(restored.active, Some(tab(if navigated { 1 } else { 2 }, 1)));
        assert!(c.restore.is_none());
    }
}

#[test]
fn window_close_discards_commands_and_ignores_late_events() {
    let mut c = Controller::new(0);
    let current = || selection(&[], None);
    let id = begin(&mut c, 1, true);
    c.exited(pane(1, 2));
    c.close();
    assert!(c.pending.is_empty() && c.creating.is_empty() && c.exits.is_empty());
    assert!(c.reply(id, Ok(done(2, vec![])), current()).is_none());
    assert!(c.shared(done(3, vec![]), current()).is_none());
    assert!(
        c.begin(
            RoutedRequest::Organization(Command::WorkspaceRemove { workspace: 7 }),
            None
        )
        .is_err()
    );
}

#[test]
fn window_targets_remain_qualified() {
    let local = vec![saved(2, 1)];
    let mut current = selection(&local, Some(tab(2, 1)));
    current.filter = TabFilter::Workspace(7);
    let mut split = Command::Tab(TabCommand::Split {
        command: Vec::new(),
        pane: None,
        down: false,
    });
    Controller::resolve(
        &mut split,
        current.active,
        Some(local[0].active),
        current.filter,
    )
    .unwrap();
    assert!(
        matches!(split, Command::Tab(TabCommand::Split { pane: Some(p), .. }) if p == pane(2, 2))
    );
}

#[test]
fn split_completion_respects_stream_revisions_and_later_pane_navigation() {
    for navigated in [false, true] {
        let mut c = Controller::new(0);
        let mut tabs = vec![saved(1, 1)];
        tabs[0].layout.split(pane(1, 2), pane(1, 4), false);
        let current = || selection(&tabs, Some(tab(1, 1)));
        let id = c
            .begin(
                RoutedRequest::Execution {
                    target: Target::Local(daemon(1)),
                    request: execution::Request::Internal(execution::InternalRequest::Command {
                        command: execution::Command::Tab(execution::TabCommand::Split {
                            command: Vec::new(),
                            pane: Some(2),
                            down: false,
                        }),
                    }),
                    workspace: None,
                },
                None,
            )
            .unwrap()
            .0;
        let streamed = c.shared(done(3, tabs.clone()), current()).unwrap();
        assert_eq!(streamed.state.unwrap().0.tabs[0].active, pane(1, 2));
        if navigated {
            c.navigated();
        }
        let update = complete(
            &mut c,
            id,
            Ok(reply(
                2,
                tabs.clone(),
                CommandOutput::Split { pane: pane(1, 4) },
            )),
            current(),
        );
        assert!(update.state.is_none());
        assert_eq!(update.reveal, !navigated);
    }
}

#[test]
fn exits_remain_until_every_completed_update_is_applied() {
    let mut c = Controller::new(0);
    let local = vec![saved(1, 1)];
    let current = || selection(&local, Some(tab(1, 1)));
    let first = begin(&mut c, 1, false);
    let second = begin(&mut c, 2, false);
    c.settled(first); // An acknowledgment cannot retire a command still executing.
    finish(c.reply(first, Ok(done(1, local.clone())), current()));
    finish(c.reply(second, Ok(done(2, local.clone())), current()));
    assert!(c.reply(first, Ok(done(3, vec![])), current()).is_none());
    c.exited(pane(1, 2));
    c.settled(second);
    let update = c.shared(done(4, local), selection(&[], None)).unwrap();
    assert!(update.state.unwrap().0.tabs.is_empty());
    c.settled(first);
    assert!(c.pending.is_empty() && c.exits.is_empty());
}
