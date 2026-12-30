use crate::engine::{Engine, EngineView};
use gmux_protocol::{
    cells::viewport_text,
    retention::{Limit, LimitMode, ScrollbackLimits},
    search::*,
    theme::Theme,
};

fn screen(text: &str, cols: u16, rows: u16) -> Engine {
    let mut engine = Engine::new().unwrap();
    engine.set_theme(&Theme::adwaita(true)).unwrap();
    engine.resize(cols, rows, 8, 16).unwrap();
    engine.write(text.as_bytes());
    engine.snapshot().unwrap();
    engine
}
fn history_find(engine: &mut Engine, query: &str) -> FindState {
    engine.find(query);
    for _ in 0..1000 {
        if !engine.find_pending() {
            engine.snapshot().unwrap();
            return engine.find_state();
        }
        engine.poll_find();
    }
    panic!("Find did not finish");
}
fn status(engine: &Engine) -> (usize, usize) {
    let state = engine.find_state();
    (state.current, state.total)
}
#[test]
fn history_find_joins_soft_wraps_but_preserves_hard_line_breaks_and_wide_spacers() {
    let mut engine = screen("123456needle\r\nneed\r\nle", 8, 5);
    let found = history_find(&mut engine, "needle");
    assert_eq!(found.total, 1);
    assert_eq!(found.highlights, vec![(6, 12, 2)]);
    engine.resize(32, 5, 8, 16).unwrap();
    assert_eq!(history_find(&mut engine, "needle").total, 1);
    let mut engine = screen("1234567界É", 8, 3);
    let found = history_find(&mut engine, "7界é");
    assert_eq!(found.total, 1);
    assert_eq!(found.highlights, vec![(6, 11, 2)]);
}
#[test]
fn wrapped_matches_cross_scan_batches_without_duplicate_or_overlapping_matches() {
    let mut engine = screen(&("\r\n".repeat(63) + "123456needle"), 8, 3);
    assert_eq!(history_find(&mut engine, "needle").total, 1);
    let mut engine = screen("aaaaaaaa", 3, 4);
    assert_eq!(history_find(&mut engine, "aa").total, 4);
    assert_eq!(history_find(&mut engine, "aaaaaaaa").total, 1);
    engine.write(b"\x1b[3J\x1b[2J\x1b[Hnew");
    assert_eq!(history_find(&mut engine, "aaaaaaaa").total, 0);
}

#[test]
fn counts_case_insensitive_matches_and_wraps_in_both_directions() {
    let mut engine = screen("one ONE one", 20, 2);
    history_find(&mut engine, "One");
    assert_eq!(status(&engine), (1, 3));
    engine.find_advance(true);
    assert_eq!(status(&engine), (3, 3));
    engine.find_advance(false);
    assert_eq!(status(&engine), (1, 3));
    engine.find_advance(false);
    history_find(&mut engine, "one");
    assert_eq!(status(&engine), (2, 3));
    history_find(&mut engine, "missing");
    engine.find_advance(true);
    assert_eq!(status(&engine), (0, 0));
}

#[test]
fn handles_unicode_and_highlights_the_whole_wide_character() {
    let mut engine = screen("界 É e\u{301} İ", 20, 2);
    let state = history_find(&mut engine, "界");
    assert_eq!(status(&engine), (1, 1));
    assert_eq!(state.highlights, vec![(0, 2, 2)]);
    for query in ["é", "e\u{301}", "i\u{307}"] {
        history_find(&mut engine, query);
        assert_eq!(status(&engine), (1, 1), "{query}");
    }
}

#[test]
fn updates_when_output_changes_and_does_not_join_separate_rows() {
    let mut engine = screen("one one\r\none", 12, 3);
    history_find(&mut engine, "one");
    engine.find_advance(false);
    engine.write(b"\x1b[1;1Hxxx");
    let state = history_find(&mut engine, "one");
    assert_eq!(status(&engine), (1, 2));
    assert_eq!(state.highlights, vec![(4, 7, 2), (12, 15, 1)]);
    history_find(&mut engine, "one one");
    assert_eq!(status(&engine), (0, 0));
    assert!(history_find(&mut engine, "").highlights.is_empty());
}
#[test]
fn highlights_follow_navigation_query_changes_and_viewport_updates() {
    let mut engine = screen("one one", 12, 2);
    assert_eq!(
        history_find(&mut engine, "one").highlights,
        vec![(0, 3, 2), (4, 7, 1)]
    );
    engine.find_advance(false);
    assert_eq!(engine.find_state().highlights, vec![(0, 3, 1), (4, 7, 2)]);
    engine.write(b"\x1b[1;1Hxxx");
    assert_eq!(history_find(&mut engine, "one").highlights, vec![(4, 7, 2)]);
    assert!(history_find(&mut engine, "").highlights.is_empty());
    assert_eq!(history_find(&mut engine, "xxx").highlights, vec![(0, 3, 2)]);
}

fn published_find(engine: &mut Engine, view: &mut EngineView, output: bool) -> (String, FindState) {
    engine
        .with_view(view, |view| {
            view.follow_find(output);
            for _ in 0..1000 {
                if !view.find_pending() {
                    break;
                }
                view.poll_find();
            }
            assert!(!view.find_pending());
            view.snapshot().unwrap();
            (viewport_text(view.frame(), view.cells()), view.find_state())
        })
        .unwrap()
}

#[test]
fn held_searches_match_the_published_frame() {
    let mut engine = screen("abc  old", 12, 4);
    let mut view = engine.new_view().unwrap();
    engine
        .with_view(&mut view, |view| view.find("new"))
        .unwrap();
    let mut publish = |output: &str| {
        engine.write(output.as_bytes());
        published_find(&mut engine, &mut view, true)
    };
    assert_eq!(publish("").1.total, 0);
    let (text, find) = publish("\x1b[?2026h\rnew     ");
    assert_eq!((text.as_str(), find.total), ("abc  old", 0));
    assert!(!find.pending);
    // One read can publish a frame and hold the next. Search the published one.
    let (text, find) = publish("\r  new   \x1b[?2026l\x1b[?2026h\rnew new ");
    assert_eq!(text, "  new");
    assert_eq!(find.highlights, [(2, 5, 2)]);
    let (_, find) = publish("\rnew new new");
    assert_eq!((find.total, find.pending), (1, false));
    let (text, find) = publish("\rfinal      \x1b[?2026l");
    assert_eq!((text.as_str(), find.total), ("final", 0));
}

#[test]
fn held_searches_read_history_that_the_next_frame_scrolls() {
    let mut engine = screen("new 0\r\nabc\r\nx界new\r\nabcdefghne", 10, 3);
    let mut view = engine.new_view().unwrap();
    // The published frame ends at a soft wrap. Everything after it is held.
    engine.write(b"w\x1b[?2026h\x1b[H\x1b[2Knew new\x1b[3;1H\r\nnew\r\nnew\r\nnew\r\nnew");
    engine
        .with_view(&mut view, |view| view.find("new"))
        .unwrap();
    let (text, find) = published_find(&mut engine, &mut view, true);
    assert_eq!(text, "x界new\nabcdefghne\nw");
    assert_eq!((find.total, find.pending), (3, false));
    assert_eq!(find.highlights, [(3, 6, 1), (18, 21, 1)]);
    engine.write(b"\x1b[?2026l");
    let (_, find) = published_find(&mut engine, &mut view, true);
    assert_eq!((find.total, find.pending), (8, false));
}

#[test]
fn searches_count_replaced_rows_while_every_frame_prunes_history() {
    for (lines, release_first) in [(200, false), (200, true), (600, false), (600, true)] {
        let mut engine = screen("", 80, 3);
        engine
            .set_scrollback_limits(ScrollbackLimits {
                max_bytes: Limit::Mode(LimitMode::Unlimited),
                max_lines: Limit::Count(2000),
            })
            .unwrap();
        let output = "needle\r\n1\r\n2\r\n3\r\n4\r\n5\r\n6\r\n7\r\n8\r\n9\r\n".repeat(lines / 10);
        for _ in 0..5000 / lines {
            engine.write(output.as_bytes());
        }
        let mut view = engine.new_view().unwrap();
        engine
            .with_view(&mut view, |view| view.find("needle"))
            .unwrap();
        let mut frame_rows = Vec::new();
        let mut totals = Vec::new();
        for _ in 0..200 {
            // The scan reads one batch per frame, during the hold or after its release.
            let frame = if release_first {
                format!("\x1b[?2026l\x1b[?2026h{output}")
            } else {
                format!("\x1b[?2026h{output}\x1b[?2026l")
            };
            engine.write(frame.as_bytes());
            engine
                .with_view(&mut view, |view| {
                    view.follow_find(true);
                    view.poll_find();
                    view.snapshot().unwrap();
                    frame_rows.push(view.frame().scrollback.total as usize);
                    totals.push(view.find_state().total);
                })
                .unwrap();
        }
        totals.dedup();
        assert!(totals.len() > 5, "{totals:?}");
        // One row in ten matches. History shrinks by whole pages, so its size varies.
        frame_rows.sort();
        let expected = frame_rows[0] / 10..=frame_rows[frame_rows.len() - 1].div_ceil(10);
        assert!(
            totals[1..].iter().all(|total| expected.contains(total)),
            "{lines} lines, release first {release_first}: {totals:?}, not {expected:?}"
        );
    }
}

/// Write held output until it prunes published history.
fn prune_held(engine: &mut Engine) {
    let pruned = |engine: &Engine| engine.history_origin().1;
    let before = pruned(engine);
    while pruned(engine) == before {
        engine.write(b"held\r\n");
    }
}

/// When to navigate, relative to the scan of the held frame.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Navigate {
    Before,
    During,
    After,
}

#[test]
fn navigation_during_a_hold_keeps_its_match_when_history_is_pruned() {
    let mut failures = Vec::new();
    for when in [Navigate::Before, Navigate::During, Navigate::After] {
        for finish_in_hold in [true, false] {
            for prune_again in [true, false] {
                for end in ["\x1b[?2026l", "\x1b[?2026l\x1b[?2026h"] {
                    let mut engine = screen("", 80, 3);
                    engine
                        .set_scrollback_limits(ScrollbackLimits {
                            max_bytes: Limit::Mode(LimitMode::Unlimited),
                            max_lines: Limit::Count(2000),
                        })
                        .unwrap();
                    for row in 0..4000 {
                        let text = if row % 50 == 0 { "needle" } else { "row" };
                        engine.write(format!("{text} {row}\r\n").as_bytes());
                    }
                    let mut view = engine.new_view().unwrap();
                    engine
                        .with_view(&mut view, |view| view.find("needle"))
                        .unwrap();
                    published_find(&mut engine, &mut view, true);
                    // Select needle 3850, away from both ends of the index.
                    engine
                        .with_view(&mut view, |view| {
                            (0..3).for_each(|_| view.find_advance(true))
                        })
                        .unwrap();
                    let (text, _) = published_find(&mut engine, &mut view, false);
                    assert!(text.contains("needle 3850"), "{text}");

                    engine.write(b"\x1b[?2026h");
                    prune_held(&mut engine);
                    if when == Navigate::After {
                        published_find(&mut engine, &mut view, true);
                    }
                    engine
                        .with_view(&mut view, |view| {
                            view.snapshot().unwrap();
                            view.follow_find(true);
                            if when == Navigate::During {
                                view.poll_find();
                                assert!(view.find_pending());
                            }
                            view.find_advance(true);
                            view.poll_find();
                        })
                        .unwrap();
                    if finish_in_hold {
                        published_find(&mut engine, &mut view, true);
                    }
                    if prune_again {
                        prune_held(&mut engine);
                    }
                    engine.write(end.as_bytes());
                    let (text, find) = published_find(&mut engine, &mut view, true);
                    let selected = find.highlights.iter().find(|range| range.2 == 2);
                    let selected = selected.and_then(|range| text.lines().nth(range.0 / 80));
                    if selected.map(str::trim_end) != Some("needle 3800") {
                        failures.push(format!(
                            "{when:?} finish_in_hold={finish_in_hold} \
                                 prune_again={prune_again} end={end:?}: {selected:?} of {text:?}"
                        ));
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn searches_wait_for_release_when_a_hold_hides_published_history() {
    for hide in ["\x1b[3J", "\x1b[?1049h"] {
        let mut engine = screen("new\r\nnew\r\nabc\r\nabc", 10, 3);
        let mut view = engine.new_view().unwrap();
        engine
            .with_view(&mut view, |view| view.find("new"))
            .unwrap();
        assert_eq!(published_find(&mut engine, &mut view, true).1.total, 2);
        // The published index stays. Only the scan of this frame waits.
        engine.write(format!("\x1b[?2026h{hide}new new new").as_bytes());
        let (_, find) = published_find(&mut engine, &mut view, true);
        assert_eq!((find.total, find.pending), (2, true), "{hide:?}");
        engine
            .with_view(&mut view, |view| view.find("abc"))
            .unwrap();
        let (_, find) = published_find(&mut engine, &mut view, true);
        assert_eq!((find.total, find.pending), (0, true), "{hide:?}");
        engine.write(b"\r\x1b[2K\x1b[?2026l");
        // Release alone must resume the scan, such as when a hold times out.
        let (text, find) = published_find(&mut engine, &mut view, false);
        assert!(!find.pending);
        assert_eq!(find.total, text.matches("abc").count(), "{hide:?}");
    }
}
