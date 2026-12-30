use super::*;
use gmux_protocol::retention::{Limit, LimitMode, ScrollbackLimits};

fn limits(bytes: Option<usize>, lines: Option<usize>) -> ScrollbackLimits {
    let limit =
        |value: Option<usize>| value.map_or(Limit::Mode(LimitMode::Unlimited), Limit::Count);
    ScrollbackLimits {
        max_bytes: limit(bytes),
        max_lines: limit(lines),
    }
}
fn history() -> Engine {
    let mut engine = Engine::new().unwrap();
    engine.set_scrollback_limits(limits(None, None)).unwrap();
    engine.resize(80, 6, 0, 0).unwrap();
    for row in 0..1800 {
        engine.write(format!("\x1b]133;A\x07prompt{row:04}\x1b]133;B\x07cmd\r\n\x1b]133;C\x07\x1b[31mrow{row:04} 界é\x1b[0m\r\n\x1b]133;D;0\x07").as_bytes());
    }
    engine.snapshot().unwrap();
    engine
}
fn finish_find(engine: &mut ActiveView<'_>) -> usize {
    engine.finish_find();
    engine.find_state().total
}

#[test]
fn immediate_pruning_updates_views_search_selection_prompts_and_history_identity() {
    let mut engine = history();
    let mut old = engine.new_view().unwrap();
    let mut retained = engine.new_view().unwrap();
    let total = engine.frame.scrollback.total;
    let origin = engine.history.origin;
    let generation = engine.history.generation;
    let revision = engine.revision;
    engine
        .with_view(&mut old, |e| {
            e.scroll_to(0);
            e.snapshot().unwrap();
            e.select((0, 0), (15, 1), SelectionMode::Cell).unwrap();
            e.anchor_output((0, 1)).unwrap();
            e.find("row");
            // Leave a search in flight to catch scanning against the old origin.
            e.poll_find();
            assert!(e.find_pending());
        })
        .unwrap();
    let (selected, cells) = engine
        .with_view(&mut retained, |e| {
            e.scroll_to(total - 40);
            e.snapshot().unwrap();
            e.select(
                (0, total as u32 - 39),
                (15, total as u32 - 37),
                SelectionMode::Rectangle,
            )
            .unwrap();
            e.find("row179");
            assert!(finish_find(e) > 0);
            e.anchor_output((0, total as u32 - 38)).unwrap();
            (e.copy().unwrap(), e.cells().to_vec())
        })
        .unwrap();
    assert!(selected.contains("界é"));
    let active = engine.text().unwrap();
    engine
        .set_scrollback_limits(limits(None, Some(160)))
        .unwrap();
    engine.snapshot().unwrap();
    let remaining = engine.frame.scrollback.total;
    let removed = total - remaining;
    assert!(
        removed > 3000 && remaining > 6 && remaining < 400,
        "remaining={remaining}, removed={removed}"
    );
    assert_eq!(engine.history.generation, generation);
    assert_eq!(engine.history.origin, origin + removed);
    assert_ne!(engine.revision, revision);
    assert_eq!(engine.text().unwrap(), active);
    engine
        .with_view(&mut old, |e| {
            e.snapshot().unwrap();
            assert!(e.copy().unwrap().is_empty());
            assert_eq!(e.frame().scrollback.offset, 0);
            assert!(e.select_anchored_output().is_err());
            assert!(e.find_state().highlights.is_empty());
            assert!(finish_find(e) as u64 <= remaining / 2 + 1);
            e.scroll_to(0);
            assert!(e.prompt(true).is_err());
            e.scroll(0, true);
            e.prompt(true).unwrap();
            e.snapshot().unwrap();
            assert!(e.frame().scrollback.offset < remaining - 6);
        })
        .unwrap();
    engine
        .with_view(&mut retained, |e| {
            e.snapshot().unwrap();
            assert_eq!(e.copy().unwrap(), selected);
            assert!(
                e.cells() == cells,
                "Pruning must preserve retained text and rendition"
            );
            assert_eq!(e.frame().scrollback.offset, total - 40 - removed);
            assert!(finish_find(e) > 0);
            assert!(matches!(e.selection().unwrap().shape, Shape::Rectangle));
            e.select_anchored_output().unwrap();
            assert!(e.copy().unwrap().contains("row"));
        })
        .unwrap();
}

#[test]
fn byte_and_line_limits_are_independent_zero_is_native_and_active_application_survives() {
    let mut engine = history();
    engine
        .set_scrollback_limits(limits(Some(128 * 1024), None))
        .unwrap();
    engine.snapshot().unwrap();
    let byte_rows = engine.frame.scrollback.total;
    assert!(byte_rows < 3600);
    engine.set_scrollback_limits(limits(None, Some(0))).unwrap();
    engine.snapshot().unwrap();
    let line_rows = engine.frame.scrollback.total;
    assert!(line_rows > 6 && line_rows < byte_rows);
    // Byte zero erases even a partial page. Keep active-area selections valid.
    let mut retained = engine.new_view().unwrap();
    let mut erased = engine.new_view().unwrap();
    engine
        .with_view(&mut retained, |e| {
            e.select(
                (0, line_rows as u32 - 2),
                (12, line_rows as u32 - 2),
                SelectionMode::Cell,
            )
            .unwrap();
        })
        .unwrap();
    engine
        .with_view(&mut erased, |e| {
            e.select((0, 0), (12, 0), SelectionMode::Rectangle).unwrap();
        })
        .unwrap();
    let selected = engine
        .with_view(&mut retained, |e| e.copy().unwrap())
        .unwrap();
    engine.write(b"\x1b[?1049h\x1b[?2004h\x1b[?1004h\x1b[2;3Happ\x1b[38;5;42m");
    let alternate = engine.text().unwrap();
    engine.set_scrollback_limits(limits(Some(0), None)).unwrap();
    assert_eq!(engine.text().unwrap(), alternate);
    assert!(engine.mode(2004) && engine.mode(1004));
    engine.write(b"\x1b[?1049l");
    engine.snapshot().unwrap();
    assert_eq!(engine.frame.scrollback.total, 6);
    engine
        .with_view(&mut retained, |e| assert_eq!(e.copy().unwrap(), selected))
        .unwrap();
    engine
        .with_view(&mut erased, |e| assert!(e.copy().unwrap().is_empty()))
        .unwrap();
    engine.write(b"more\r\n".repeat(400).as_slice());
    engine.snapshot().unwrap();
    assert_eq!(engine.frame.scrollback.total, 6);
    engine.set_scrollback_limits(limits(None, None)).unwrap();
    engine.write(b"again\r\n".repeat(400).as_slice());
    engine.snapshot().unwrap();
    assert!(engine.frame.scrollback.total >= 400);
}

#[test]
fn restored_history_obeys_current_limits_and_keeps_fresh_shell_state() {
    let source = history();
    let checkpoint = source.checkpoint(MAX_PANE_BYTES).unwrap();
    for policy in [limits(None, Some(80)), limits(Some(0), None)] {
        let mut fresh = Engine::restore(&checkpoint, policy).unwrap();
        fresh.prepare_shell((0, 0)).unwrap();
        fresh.snapshot().unwrap();
        assert!(fresh.frame.scrollback.total < 350);
        if policy.max_bytes == Limit::Count(0) {
            assert_eq!(fresh.frame.scrollback.total, 6);
        }
        assert!(!fresh.mode(2004));
        assert_eq!(
            fresh.command_state().phase,
            gmux_protocol::shell::CommandPhase::Unknown
        );
        assert_eq!(fresh.memory_usage().unwrap().prompt_anchors, 0);
    }
}

#[test]
fn checkpoints_become_stale_only_when_their_history_is_discarded() {
    // Whether each change makes the checkpoint stale, and whether it is a clear.
    type Change = (&'static str, (bool, bool), fn(&mut Engine));
    let changes: [Change; 13] = [
        ("output", (false, false), |e| {
            e.write("more\r\n".repeat(200).as_bytes());
        }),
        ("narrower", (false, false), |e| {
            e.resize(20, 24, 0, 0).unwrap()
        }),
        ("wider", (false, false), |e| {
            e.resize(200, 24, 0, 0).unwrap()
        }),
        ("alternate screen", (false, false), |e| {
            e.write(b"\x1b[?1049h\x1b[2J\x1b[3J");
            e.write(b"\x1b[H\x1b[3J\x1b[?1049l");
        }),
        ("clear after a full-screen program", (true, true), |e| {
            e.write(b"\x1b[?1049h\x1b[3J\x1b[?1049l\x1b[H\x1b[2J\x1b[3J\x1b[?1049h");
        }),
        ("clear after a full-screen refresh", (true, true), |e| {
            e.write(b"\x1b[?1049h");
            e.checkpoint_captured();
            e.checkpoint_saved();
            e.write(b"\x1b[?1049l");
            assert!(!e.checkpoint_cleared());
            e.write(b"\x1b[H\x1b[2J\x1b[3J");
        }),
        ("program clear", (true, true), |e| {
            e.write(b"\x1b[H\x1b[2J\x1b[3J");
        }),
        ("clear split between reads", (true, true), |e| {
            for byte in b"\x1b[H\x1b[2J\x1b[3J" {
                e.write(&[*byte]);
            }
        }),
        ("Clear Screen", (true, true), |e| e.clear_screen().unwrap()),
        ("reset", (true, true), |e| {
            e.write(b"\x1bc");
        }),
        ("reset split between reads", (true, true), |e| {
            e.write(b"\x1b[?1049h\x1b");
            e.write(b"c");
        }),
        ("zero limit", (true, false), |e| {
            e.set_scrollback_limits(limits(Some(0), None)).unwrap();
        }),
        ("eviction", (true, false), |e| {
            e.set_scrollback_limits(limits(None, Some(300))).unwrap();
            assert!(!e.checkpoint_stale());
            e.write("more\r\n".repeat(3000).as_bytes());
        }),
    ];
    // The first line wraps, so resizing moves the tracked row. The shorter
    // content fits on the screen, where clearing discards no rows.
    for (rows, full_screen) in [(3, false), (100, false), (100, true)] {
        let mut source = Engine::new().unwrap();
        source.write("x".repeat(200).as_bytes());
        source.write("\r\nline".repeat(rows).as_bytes());
        if full_screen {
            source.write(b"\x1b[?1049heditor");
        }
        let checkpoint = source.checkpoint(MAX_PANE_BYTES).unwrap();
        for (name, expected, change) in changes {
            let mut engine = Engine::restore(&checkpoint, limits(None, None)).unwrap();
            engine.prepare_shell((0, 0)).unwrap();
            change(&mut engine);
            assert_eq!(
                (engine.checkpoint_stale(), engine.checkpoint_cleared()),
                expected,
                "{name} with {rows} rows, full screen {full_screen}"
            );
        }
    }
}

#[test]
fn clears_are_found_at_any_offset_in_colored_output() {
    let checkpoint = Engine::new().unwrap().checkpoint(MAX_PANE_BYTES).unwrap();
    let mut engine = Engine::restore(&checkpoint, limits(None, None)).unwrap();
    engine.prepare_shell((0, 0)).unwrap();
    let colored = "\x1b[31mJc".repeat(50);
    engine.write(colored.as_bytes());
    assert!(!engine.checkpoint_cleared());
    // Splits leave the start of each clear in an earlier read.
    for clear in ["\x1b[3J", "\x1bc"] {
        for offset in 0..=colored.len() / 7 {
            for split in 0..clear.len() {
                let mut engine = Engine::restore(&checkpoint, limits(None, None)).unwrap();
                engine.prepare_shell((0, 0)).unwrap();
                let (before, after) = colored.split_at(offset * 7);
                engine.write(format!("{before}{}", &clear[..split]).as_bytes());
                assert!(!engine.checkpoint_cleared());
                engine.write(format!("{}{after}", &clear[split..]).as_bytes());
                assert!(
                    engine.checkpoint_cleared(),
                    "{clear:?} at {offset}, {split}"
                );
                // The whole clear in one read, at a different alignment.
                let mut engine = Engine::restore(&checkpoint, limits(None, None)).unwrap();
                engine.prepare_shell((0, 0)).unwrap();
                let padding = "x".repeat(split);
                engine.write(format!("{padding}{before}{clear}{after}").as_bytes());
                assert!(
                    engine.checkpoint_cleared(),
                    "{clear:?} at {offset}, {split}"
                );
            }
        }
    }
}

#[test]
fn checkpoint_staleness_follows_the_first_row_through_restore_and_reflow() {
    // Without scrollback, output evicts single rows. A narrower first line can
    // then lose only its beginning.
    let mut source = Engine::new().unwrap();
    source.write("x".repeat(64).as_bytes());
    source.write(b"\r\nline\r\nline");
    let checkpoint = source.checkpoint(MAX_PANE_BYTES).unwrap();
    let mut engine = Engine::restore(&checkpoint, limits(Some(0), None)).unwrap();
    engine.prepare_shell((0, 0)).unwrap();
    engine.resize(20, 24, 0, 0).unwrap();
    assert!(!engine.checkpoint_stale());
    let mut lines = 0;
    while engine.text().unwrap().matches('x').count() == 64 {
        assert!(!engine.checkpoint_stale(), "{lines} lines of output");
        engine.write(b"more\r\n");
        lines += 1;
        assert!(lines < 100);
    }
    assert!(engine.checkpoint_stale());

    // The shell handoff evicts a row from a full primary screen.
    for full_screen in [false, true] {
        let mut source = Engine::new().unwrap();
        source.write(format!("first{}", "\r\nline".repeat(23)).as_bytes());
        if full_screen {
            source.write(b"\x1b[?1049heditor");
        }
        let checkpoint = source.checkpoint(MAX_PANE_BYTES).unwrap();
        let mut engine = Engine::restore(&checkpoint, limits(Some(0), None)).unwrap();
        engine.prepare_shell((0, 0)).unwrap();
        assert!(!engine.text().unwrap().contains("first"));
        assert!(engine.checkpoint_stale(), "full screen {full_screen}");
    }

    // Resizing alone keeps rows whose tracked cell is blank.
    for first in ["", "$", "$ ", "\u{754c}"] {
        let mut source = Engine::new().unwrap();
        source.write(format!("{first}{}", "\r\nline".repeat(100)).as_bytes());
        let checkpoint = source.checkpoint(MAX_PANE_BYTES).unwrap();
        let mut engine = Engine::restore(&checkpoint, limits(None, None)).unwrap();
        engine.prepare_shell((0, 0)).unwrap();
        for cols in [20, 200, 3, 80] {
            engine.resize(cols, 24, 0, 0).unwrap();
            assert!(!engine.checkpoint_stale(), "{first:?} at {cols} columns");
        }
    }
}

#[test]
fn linked_pages_fit_the_same_byte_limit_after_restore() {
    let policy = ScrollbackLimits::default();
    let mut source = Engine::new().unwrap();
    source.set_scrollback_limits(policy).unwrap();
    for row in 0..12_000 {
        source.write(
            format!(
                "\x1b[38;5;{}m{row:06} build src/module_{:02}.rs compiled successfully 界é \x1b[0m\x1b]8;;https://example.com/log/{}\x07details\x1b]8;;\x07\r\n",
                row % 16, row % 97, row % 32,
            )
            .as_bytes(),
        );
    }
    let checkpoint = source.checkpoint(MAX_PANE_BYTES).unwrap();
    source.scroll_to(0);
    source.snapshot().unwrap();
    assert!(source.frame.scrollback.total < 12_000);

    let mut restored = Engine::restore(&checkpoint, policy).unwrap();
    restored.scroll_to(0);
    restored.snapshot().unwrap();
    assert_eq!(
        restored.frame.scrollback.total,
        source.frame.scrollback.total
    );
    assert_eq!(restored.text().unwrap(), source.text().unwrap());
    assert!(!restored.hyperlinks.targets.is_empty());
    assert_eq!(restored.hyperlinks, source.hyperlinks);
}

#[test]
fn pruning_during_a_render_hold_refreshes_each_view_after_expiry_without_output() {
    for policy in [limits(None, Some(160)), limits(Some(0), None)] {
        let mut engine = history();
        let mut first = engine.new_view().unwrap();
        let mut second = engine.new_view().unwrap();
        let total = engine.frame.scrollback.total;
        let original = [(0, &mut first), (total - 40, &mut second)]
            .into_iter()
            .map(|(offset, view)| {
                engine
                    .with_view(view, |e| {
                        e.scroll_to(offset);
                        e.snapshot().unwrap();
                        (e.frame(), e.cells().to_vec(), e.history())
                    })
                    .unwrap()
            })
            .collect::<Vec<_>>();
        let pages = engine.memory_usage().unwrap().pages;
        engine.write(b"\x1b[?2026h");
        engine.set_scrollback_limits(policy).unwrap();
        assert!(
            engine.mode(2026),
            "Retention must preserve the application's hold"
        );
        assert!(engine.memory_usage().unwrap().pages < pages);
        for (view, (frame, cells, history)) in [&mut first, &mut second].into_iter().zip(&original)
        {
            engine
                .with_view(view, |e| {
                    e.snapshot().unwrap();
                    assert!(e.frame() == *frame && e.cells() == *cells);
                    assert!(e.history() == *history);
                })
                .unwrap();
        }
        std::thread::sleep(std::time::Duration::from_millis(1050));
        assert!(engine.expire_render_hold());
        for (view, (frame, _, _)) in [&mut first, &mut second].into_iter().zip(&original) {
            engine
                .with_view(view, |e| {
                    e.snapshot().unwrap();
                    let remaining = e.frame().scrollback.total;
                    assert!(remaining < 400);
                    let removed = total - remaining;
                    assert_eq!(
                        e.frame().scrollback.offset,
                        frame.scrollback.offset.saturating_sub(removed)
                    );
                    assert!(e.history() != original[0].2);
                })
                .unwrap();
        }
    }
}

#[test]
fn scroll_clear_migrates_styled_hyperlinked_cursor_off_a_pruned_page() {
    // GHSA-w9q4-5jvv-mcv4. Place the cursor on the last row of a page,
    // with the other two active rows on the next page. Clearing must migrate
    // its page-local style and hyperlink before the old page is freed.
    for policy in [
        limits(Some(0), None),
        limits(Some(1), None),
        limits(None, Some(0)),
        limits(None, Some(1)),
    ] {
        for clear in [b"\x1b[22J".as_slice(), b"\x1b[2J".as_slice()] {
            let mut e = Engine::new().unwrap();
            e.resize(80, 3, 0, 0).unwrap();
            e.set_scrollback_limits(policy).unwrap();
            if policy.max_bytes != Limit::Count(0) {
                let pages = e.memory_usage().unwrap().pages;
                let mut crossed = false;
                for _ in 0..10000 {
                    e.write(b"x\r\n");
                    if e.memory_usage().unwrap().pages > pages {
                        crossed = true;
                        break;
                    }
                }
                assert!(crossed, "Fixture must span two native pages");
            } else {
                // Byte zero uses the separate no-scrollback path.
                e.write(b"x\r\n");
            }
            // Mark the last row as a prompt, exercising CSI 2 J's scroll-clear
            // heuristic as well as the explicit CSI 22 J operation.
            e.write(b"x\r\n\x1b]133;A\x07x\x1b[H\x1b[1;38;2;123;45;67m\x1b]8;;test:cursor\x1b\\");
            e.snapshot().unwrap();
            let pages = e.memory_usage().unwrap().pages;
            e.write(clear);
            e.write(b"Y\x1b]8;;\x1b\\\x1b[0mZ");
            e.snapshot().unwrap();
            if matches!(policy.max_lines, Limit::Count(_)) {
                assert!(
                    e.memory_usage().unwrap().pages < pages,
                    "Clear must prune the cursor page"
                );
            }
            assert_eq!(e.cells[0].text(), "Y");
            assert_eq!(e.cells[0].fg, [123, 45, 67]);
            assert_eq!(e.cells[0].flags & 1, 1, "Cursor bold style was lost");
            assert_eq!(e.hyperlinks.target_at(0), Some("test:cursor"));
            assert_eq!(e.cells[1].text(), "Z");
            assert_eq!(e.cells[1].flags & 1, 0);
            assert_eq!(e.hyperlinks.target_at(1), None);
            // Reset and reuse the tables after releasing their cursor refs.
            e.write(b"\x1bc\x1b[3m\x1b]8;;test:after\x07ok\x1b]8;;\x07\x1b[0m");
            e.snapshot().unwrap();
            assert_eq!(e.hyperlinks.target_at(0), Some("test:after"));
        }
    }
}

#[test]
fn one_row_line_limit_preserves_cursor_style_and_link_after_reflow_and_pruning() {
    // GHSA-qjfx-r533-6vx3. Reflow creates a page whose capacity exceeds
    // the line limit, then linefeeds eventually prune the cursor's page.
    let mut e = Engine::new().unwrap();
    e.resize(3, 1, 0, 0).unwrap();
    e.set_scrollback_limits(limits(None, Some(0))).unwrap();
    e.write(b"\x1b[1m\x1b]8;;test:one-row\x07");
    e.write(&[b'a'; 103]);
    e.resize(80, 1, 0, 0).unwrap();
    e.write(&[b'\n'; 1000]);
    e.write(b"b\x1b]8;;\x07\x1b[0m");
    e.snapshot().unwrap();
    let index = e.cells.iter().position(|c| c.text() == "b").unwrap();
    assert_eq!(e.cells[index].flags & 1, 1);
    assert_eq!(e.hyperlinks.target_at(index), Some("test:one-row"));
}
