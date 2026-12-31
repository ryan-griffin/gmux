use super::*;
use gmux_protocol::retention::{Limit, LimitMode, ScrollbackLimits};
use gmux_protocol::shell::CommandPhase::*;

fn terminal() -> Engine {
    let mut engine = Engine::new().unwrap();
    engine.resize(12, 3, 0, 0).unwrap();
    engine
}

fn command(engine: &mut Engine, text: &str) {
    engine.write(b"\x1b]133;A\x07$ \x1b]133;B\x07run\r\n\x1b]133;C\x07");
    engine.write(text.as_bytes());
    engine.write(b"\r\n\x1b]133;D;0\x07");
}

#[test]
fn lifecycle_copies_optional_bounded_metadata_and_handles_incomplete_events() {
    let mut e = terminal();
    assert_eq!(e.command_state().phase, Unknown);
    e.write(b"\x1b]133;B\x07");
    assert_eq!(e.command_state().phase, Input);
    e.write(b"\x1b]133;C;cmdline_url=echo%20hello\x07");
    assert!(e.semantic_busy());
    assert_eq!(e.command_state().command.as_deref(), Some("echo hello"));
    e.write(b"\x1b]133;C\x07");
    assert_eq!(e.command_state().command.as_deref(), Some("echo hello"));
    e.write(b"\x1b]133;D;-1\x07");
    assert_eq!(e.command_state().last_exit_code, Some(-1));
    assert_eq!(e.command_state().phase, Complete);
    e.write(b"\x1b]133;A\x07$ \x1b]133;B\x07");
    assert_eq!(e.command_state().last_exit_code, Some(-1));
    assert_eq!(e.command_state().command, None);
    e.write(b"\x1b]133;C\x07\x1b]133;D\x07");
    assert_eq!(e.command_state().last_exit_code, None);
    assert_eq!(e.command_state().command, None);
    e.write(b"\x1b]133;C\x07\x1b]133;A\x07");
    assert_eq!(e.command_state().phase, Prompt);
    assert!(!e.semantic_busy());
    // Exercise the bridge's own bound independently of the parser's OSC cap.
    let text = format!("{}界end", "a".repeat(4095));
    let report = GmuxCommandEvent {
        kind: 3,
        has_exit_code: false,
        exit_code: 0,
        command: text.as_ptr(),
        command_len: text.len(),
    };
    unsafe {
        event(
            (&mut *e.events as *mut Events).cast(),
            5,
            (&report as *const GmuxCommandEvent).cast(),
            std::mem::size_of_val(&report),
        );
    }
    assert_eq!(e.command_state().command.unwrap().len(), 4095);
    assert!(e.command_state().command_truncated);
    e.write(b"\x1b]133;D;4\x07\x1b]133;C\x07");
    assert_eq!(e.command_state().command, None);
    assert!(!e.command_state().command_truncated);
}

#[test]
fn auxiliary_prompts_and_redraws_do_not_create_commands_or_primary_anchors() {
    let mut e = terminal();
    e.write(b"\x1b]133;A\x07\x1b]133;P;k=i\x07$ \x1b]133;B\x07");
    assert_eq!(e.memory_usage().unwrap().prompt_anchors, 1);
    assert!(e.memory_usage().unwrap().prompt_anchor_bytes <= 32 * 24);
    for kind in ["r", "c", "s"] {
        e.write(format!("\x1b]133;P;k={kind}\x07> \x1b]133;B\x07").as_bytes());
        assert_eq!(e.command_state().phase, Input);
        assert_eq!(e.memory_usage().unwrap().prompt_anchors, 1);
    }
    e.write(b"\x1b]133;C\x07");
    e.write(b"\x1b]133;P;k=r\x07\x1b]133;B\x07");
    assert_eq!(e.command_state().phase, Running);
    e.write(b"\x1b]133;A\x07$ \x1b]133;B\x07");
    assert_eq!(e.command_state().phase, Input);
}

#[test]
fn output_selection_is_linear_unwraps_and_excludes_prompt_input_and_next_prompt() {
    let mut e = terminal();
    command(&mut e, "1234567890abcdef 界🙂");
    e.write(b"\x1b]133;A\x07$ \x1b]133;B\x07");
    e.select_output(None).unwrap();
    assert_eq!(
        e.selection().unwrap().shape,
        gmux_protocol::selection::Shape::Linear
    );
    assert_eq!(e.copy().unwrap(), "1234567890abcdef 界🙂");
    e.resize(8, 4, 0, 0).unwrap();
    assert_eq!(e.copy().unwrap(), "1234567890abcdef 界🙂");
    e.select_output(None).unwrap();
    assert_eq!(e.copy().unwrap(), "1234567890abcdef 界🙂");
    e.clear_selection();
    assert!(
        e.select_output(Some((0, 0))).is_err(),
        "Input is not output"
    );
    command(&mut e, "second");
    e.select_output(None).unwrap();
    assert_eq!(e.copy().unwrap(), "second");
}

#[test]
fn empty_completed_output_falls_back_to_current_output_only_for_default_target() {
    let mut e = terminal();
    e.resize(40, 10, 0, 0).unwrap();
    command(&mut e, "older");
    e.write(b"\x1b]133;A\x07$ \x1b]133;B\x07true\r\n\x1b]133;C\x07\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07");
    assert!(e.select_output(None).is_err());
    e.anchor_output((0, 3)).unwrap();
    e.write(b"run\r\n\x1b]133;C\x07current output\r\n");
    e.select_output(None).unwrap();
    assert_eq!(e.copy().unwrap(), "current output");
    assert!(e.select_output(Some((0, 3))).is_err());
    assert!(e.select_anchored_output().is_err());
    e.write(b"\x1b]133;D\x07\x1b]133;A\x07$ \x1b]133;B\x07next\r\n\x1b]133;C\x07newer output");
    e.select_output(None).unwrap();
    assert_eq!(e.copy().unwrap(), "current output");
}

#[test]
fn prompt_navigation_and_output_selection_belong_to_each_view() {
    let mut e = terminal();
    for text in ["one", "two", "three", "four"] {
        command(&mut e, text);
    }
    e.write(b"\x1b]133;A\x07$ \x1b]133;B\x07");
    let mut first = e.new_view().unwrap();
    let mut second = e.new_view().unwrap();
    e.with_view(&mut first, |e| {
        e.scroll_to(0);
        e.prompt(false).unwrap();
        e.snapshot().unwrap();
        assert_eq!(e.frame().scrollback.offset, 2);
        e.select_output(Some((0, 3))).unwrap();
        assert_eq!(e.copy().unwrap(), "two");
    })
    .unwrap();
    e.with_view(&mut second, |e| {
        e.snapshot().unwrap();
        assert!(e.frame().scrollback.offset > 2);
        assert_eq!(e.selection(), None);
        e.scroll_to(0);
    })
    .unwrap();
    e.resize(8, 3, 0, 0).unwrap();
    e.with_view(&mut first, |e| {
        assert_eq!(e.copy().unwrap(), "two");
        e.prompt(true).unwrap();
        e.snapshot().unwrap();
        assert_eq!(e.frame().scrollback.offset, 0);
    })
    .unwrap();
    assert_eq!(e.command_state().phase, Input);
}

#[test]
fn alternate_screen_and_reset_do_not_leak_semantic_state_or_selection() {
    let mut e = terminal();
    command(&mut e, "primary");
    let before = e.command_state();
    e.write(b"\x1b[?1049h\x1b]133;A\x07other\x1b]133;C\x07");
    assert_eq!(e.command_state().phase, before.phase);
    assert!(e.prompt(true).is_err());
    assert!(e.select_output(None).is_err());
    e.write(b"\x1b[?1049l");
    e.select_output(None).unwrap();
    assert_eq!(e.copy().unwrap(), "primary");
    e.write(b"\x1bc");
    assert_eq!(e.command_state().phase, Unknown);
    assert_eq!(e.command_state().last_exit_code, None);
    assert_eq!(e.memory_usage().unwrap().prompt_anchors, 0);
    assert_eq!(e.memory_usage().unwrap().prompt_anchor_bytes, 0);
    assert!(e.select_output(None).is_err());
    assert!(e.prompt(true).is_err());
}

#[test]
fn retained_anchors_are_bounded_pruned_and_do_not_restart_idle_compression() {
    let mut e = terminal();
    for _ in 0..3000 {
        command(&mut e, "x");
    }
    assert!(e.memory_usage().unwrap().prompt_anchors <= 2048);
    e.write(&b"output\r\n".repeat(20000));
    assert_eq!(e.memory_usage().unwrap().prompt_anchors, 0);
    assert_eq!(e.memory_usage().unwrap().prompt_anchor_bytes, 0);
    assert!(e.select_output(None).is_err());
    command(&mut e, "retained");
    let activity = e.compression_activity().unwrap();
    for _ in 0..30 {
        let _ = e.command_state();
        let _ = e.memory_usage().unwrap();
    }
    assert_eq!(activity, e.compression_activity().unwrap());
    e.clear_screen().unwrap();
    assert_eq!(e.memory_usage().unwrap().prompt_anchors, 0);
    assert!(e.prompt(true).is_err());
}

#[test]
fn clear_screen_keeps_open_input_and_separates_it_from_the_next_output() {
    let mut e = terminal();
    e.resize(12, 6, 0, 0).unwrap();
    command(&mut e, "old");
    // The input wraps, then continues at a secondary prompt.
    e.write(b"\x1b]133;A\x07top\r\n$ \x1b]133;B\x07for a in 1 2 3\r\n");
    e.write(b"\x1b]133;P;k=s\x07> \x1b]133;B\x07do");
    let kept = "top\n$ for a in 1\n 2 3\n> do";
    for _ in 0..2 {
        e.clear_screen().unwrap();
        assert_eq!(e.text().unwrap(), kept);
        assert_eq!(e.memory_usage().unwrap().prompt_anchors, 1);
        assert!(e.select_output(None).is_err());
    }
    e.snapshot().unwrap();
    assert_eq!(e.frame.scrollback.total, 6);
    assert_eq!((e.frame.cursor_x, e.frame.cursor_y), (4, 3));
    e.write(b"ne\r\n\x1b]133;C\x07new\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07");
    e.select_output(None).unwrap();
    assert_eq!(e.copy().unwrap(), "new");
}

#[test]
fn clear_screen_keeps_input_taller_than_the_screen_and_below_the_cursor() {
    let mut e = terminal();
    for _ in 0..20 {
        command(&mut e, "old");
    }
    e.write(b"\x1b]133;A\x07$ \x1b]133;B\x071\r\n2\r\n3\r\n4\r\n5\x1b[A");
    e.clear_screen().unwrap();
    e.write(b"\rfour");
    assert_eq!(e.text().unwrap(), "3\nfour\n5");
    e.snapshot().unwrap();
    assert_eq!(e.frame.scrollback.total, 5);
    e.scroll_to(0);
    assert_eq!(e.text().unwrap(), "$ 1\n2\n3");
}

#[test]
fn clear_screen_keeps_input_after_the_row_that_starts_the_prompt_is_lost() {
    // A redraw replaces the first prompt row without repeating its marker.
    let mut e = terminal();
    e.resize(12, 8, 0, 0).unwrap();
    command(&mut e, "old");
    e.write(b"\x1b]133;A\x07top\r\n$ \x1b]133;B\x071\r\n\r\n3");
    e.write(b"\x1b[3A\r\x1b[J\x1b]133;P;k=s\x07$ \x1b]133;B\x071\r\n\r\n3");
    for _ in 0..2 {
        e.clear_screen().unwrap();
        assert_eq!(e.text().unwrap(), "$ 1\n\n3");
    }
    // Retention discards the first rows of long input.
    let mut e = terminal();
    e.write(b"\x1b]133;A\x07$ \x1b]133;B\x07");
    e.write("line\r\n".repeat(5000).as_bytes());
    e.set_scrollback_limits(ScrollbackLimits {
        max_bytes: Limit::Mode(LimitMode::Unlimited),
        max_lines: Limit::Count(5),
    })
    .unwrap();
    e.write(b"last");
    let before = e.text().unwrap();
    e.clear_screen().unwrap();
    assert_eq!(e.text().unwrap(), before);
}

#[test]
fn clear_screen_keeps_input_at_a_secondary_prompt_after_a_pasted_command_ran() {
    let mut e = terminal();
    e.resize(12, 8, 0, 0).unwrap();
    command(&mut e, "old");
    e.write(b"\x1b]133;A\x07$ \x1b]133;B\x07echo a\r\nfor b\r\n\x1b]133;C\x07a\r\n");
    e.write(b"\x1b]133;P;k=s\x07> \x1b]133;B\x07do");
    for _ in 0..2 {
        e.clear_screen().unwrap();
        assert_eq!(e.text().unwrap(), "$ echo a\nfor b\na\n> do");
    }
    e.write(b"ne\r\n\x1b]133;C\x07new\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07");
    e.select_output(None).unwrap();
    assert_eq!(e.copy().unwrap(), "new");
}

#[test]
fn output_continues_after_a_secondary_prompt_that_follows_a_pasted_command() {
    let mut e = terminal();
    e.resize(12, 12, 0, 0).unwrap();
    let copy = |e: &mut Engine| {
        e.select_output(None).unwrap();
        e.copy().unwrap()
    };
    for first in ["", "\r\na\r\n"] {
        command(&mut e, "old");
        e.write(b"\x1b]133;A\x07$ \x1b]133;B\x07echo a\r\nfor b\r\n\x1b]133;C\x07");
        e.write(first.as_bytes());
        e.write(b"\x1b]133;P;k=s\x07> \x1b]133;B\x07done\r\n\x1b]133;C\x07b\r\n");
        e.write(b"\x1b]133;D;0\x07hook\r\n");
        let expected = format!("{}> done\nb", first.trim_start().replace('\r', ""));
        assert_eq!(copy(&mut e), expected);
        e.write(b"\x1b]133;A\x07$ \x1b]133;B\x07next\r\n");
        assert_eq!(copy(&mut e), expected);
        e.resize(7, 12, 0, 0).unwrap();
        assert_eq!(copy(&mut e), expected);
        e.resize(12, 12, 0, 0).unwrap();
    }
    command(&mut e, "new");
    assert_eq!(copy(&mut e), "new");
    // Zsh's vared shows a secondary prompt in a command. What is typed there is not output.
    e.write(b"\x1b]133;A\x07$ \x1b]133;B\x07vared a\r\n\x1b]133;C\x07text\r\n");
    e.write(b"\x1b]133;P;k=s\x07> \x1b]133;B\x07secret\r\n\x1b]133;D;0\x07");
    e.write(b"\x1b]133;A\x07$ \x1b]133;B\x07");
    assert_eq!(copy(&mut e), "text");
    // The next prompt can be on the row where the output started.
    e.write(b"\x1b]133;A\x07$ \x1b]133;B\x07:\r\nfor b\r\n\x1b]133;C\x07");
    e.write(b"\x1b]133;P;k=s\x07> \x1b]133;B\x07done\r\n\x1b]133;C\x07\x1b[A\x1b]133;D;0\x07");
    e.write(b"\x1b]133;A\x07$ \x1b]133;B\x07typed");
    assert!(e.select_output(None).is_err());
}

#[test]
fn a_resize_before_the_prompt_does_not_add_hook_text_to_output() {
    let mut e = terminal();
    e.resize(80, 12, 0, 0).unwrap();
    let output = format!("{}abcdef", "x".repeat(38));
    e.write(format!("\x1b]133;C\x07{output}\x1b[4D\x1b]133;D;0\x07").as_bytes());
    e.resize(20, 12, 0, 0).unwrap();
    e.write(b"\nHOOK\r\n\x1b]133;A\x07$ \x1b]133;B\x07");
    e.select_output(None).unwrap();
    assert_eq!(e.copy().unwrap(), output);
}

#[test]
fn text_written_over_the_end_of_a_line_is_not_output() {
    for (output, expected) in [
        ("Downloading\rDone", "Done"),
        ("abc\rx", "x"),
        ("abcd\x1b[2D", "ab"),
    ] {
        for mark in ["%", "HOOK"] {
            let mut e = terminal();
            e.resize(16, 6, 0, 0).unwrap();
            e.write(b"\x1b]133;A\x07$ \x1b]133;B\x07run\r\n\x1b]133;C\x07");
            e.write(format!("{output}\x1b]133;D;0\x07{mark}\x1b[K\r\n").as_bytes());
            e.write(b"\x1b]133;A\x07$ \x1b]133;B\x07");
            e.select_output(None).unwrap();
            assert_eq!(e.copy().unwrap(), expected);
        }
    }
}

#[test]
fn output_after_an_unmarked_prompt_leaves_out_the_prompt() {
    let mut e = terminal();
    // A theme replaced the prompt, so markers follow its text.
    e.write(b"$ \x1b]133;P;k=i\x07\x1b]133;B\x07run\r\n\x1b]133;C\x07one\r\ntwo\r\n");
    for next in ["", "\x1b]133;D;0\x07hook\r\n\x1b]133;A\x07$ \x1b]133;B\x07"] {
        e.write(next.as_bytes());
        e.select_output(None).unwrap();
        assert_eq!(e.copy().unwrap(), "one\ntwo");
    }
}

#[test]
fn a_prompt_can_start_again_before_its_input() {
    let mut e = terminal();
    e.resize(12, 8, 0, 0).unwrap();
    for text in ["one", "two"] {
        // A theme draws two lines, and a single one when the line is accepted.
        e.write(b"\x1b]133;A\x07\r\x1b[Jtop\r\n> \x1b]133;P;k=i\x07\x1b]133;B\x07run");
        e.clear_screen().unwrap();
        assert_eq!(e.text().unwrap(), "top\n> run");
        e.write(b"\r\x1b[A\x1b[J> run\r\n\x1b]133;C\x07");
        e.write(format!("{text}\r\n\x1b]133;D;0\x07").as_bytes());
        e.select_output(None).unwrap();
        assert_eq!(e.copy().unwrap(), text);
    }
    // Other prompts are separate, also in a shell without input markers.
    for input in ["\x1b]133;B\x07", ""] {
        for before in ["", "\r\n", "text"] {
            e.write(b"\x1bc");
            for _ in 0..3 {
                e.write(format!("{before}\x1b]133;A\x07$ {input}").as_bytes());
            }
            e.clear_screen().unwrap();
            assert_eq!(e.text().unwrap(), "$");
        }
    }
}

#[test]
fn clear_screen_keeps_text_from_prompt_hooks_out_of_the_next_output() {
    let mut e = terminal();
    let hook = b"\x1b]133;D;0\x07hook\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07";
    e.write(b"\x1b]133;A\x07$ \x1b]133;B\x07old\r\n\x1b]133;C\x07out\r\n");
    e.write(hook);
    e.write(b"ne");
    e.clear_screen().unwrap();
    assert_eq!(e.text().unwrap(), "$ ne");
    // A redraw of the kept prompt, then a command.
    e.write(b"\r\x1b]133;P;k=i\x07$ \x1b]133;B\x07new\r\n\x1b]133;C\x07new\r\n");
    e.write(hook);
    e.select_output(None).unwrap();
    assert_eq!(e.copy().unwrap(), "new");
}

#[test]
fn clear_screen_keeps_only_the_cursor_line_without_an_open_prompt() {
    let mut e = terminal();
    e.write(b"old\r\nold\r\nold\r\n$ 1234567890abcdef");
    e.clear_screen().unwrap();
    assert_eq!(e.text().unwrap(), "$ 1234567890\nabcdef");
    // A running command owns the screen, so its prompt and output go.
    e.write(b"\r\n\x1b]133;A\x07$ \x1b]133;B\x07run\r\n\x1b]133;C\x07out\r\nName: ");
    e.clear_screen().unwrap();
    assert_eq!(e.text().unwrap(), "Name:");
    assert_eq!(e.memory_usage().unwrap().prompt_anchors, 0);
    e.write(b"\r\n");
    e.clear_screen().unwrap();
    assert_eq!(e.text().unwrap(), "");
}

#[test]
fn restoration_has_text_but_no_old_commands_or_semantic_anchors() {
    let mut e = terminal();
    command(&mut e, "saved output");
    let history = e.checkpoint(MAX_PANE_BYTES).unwrap();
    let mut fresh = Engine::restore(&history, Default::default()).unwrap();
    fresh.prepare_shell((0, 0)).unwrap();
    assert_eq!(fresh.command_state().phase, Unknown);
    assert_eq!(fresh.memory_usage().unwrap().prompt_anchors, 0);
    assert!(fresh.select_output(None).is_err());
}

#[test]
fn captured_output_survives_reflow_and_cannot_select_unrelated_pruned_text() {
    let mut e = terminal();
    command(&mut e, "1234567890abcdef");
    let mut view = e.new_view().unwrap();
    let mut other = e.new_view().unwrap();
    e.with_view(&mut view, |e| e.anchor_output((0, 1)).unwrap())
        .unwrap();
    e.resize(8, 3, 0, 0).unwrap();
    e.with_view(&mut view, |e| {
        e.select_anchored_output().unwrap();
        assert_eq!(e.copy().unwrap(), "1234567890abcdef");
    })
    .unwrap();
    e.with_view(&mut other, |e| assert!(e.select_anchored_output().is_err()))
        .unwrap();
    // The pinned API can clamp partial-page erasures instead of invalidating
    // their pins. Captured targets in that discarded prefix must be released.
    for _ in 0..20 {
        command(&mut e, "x");
    }
    e.write(b"\x1b[2J\x1b[3J\x1b[Hunrelated\r\n\x1b]133;A\x07$ ");
    e.with_view(&mut view, |e| assert!(e.select_anchored_output().is_err()))
        .unwrap();
}

#[test]
fn erasing_the_only_command_cannot_retarget_its_output_to_new_text() {
    let mut e = terminal();
    command(&mut e, &"old output\r\n".repeat(20));
    let mut view = e.new_view().unwrap();
    e.with_view(&mut view, |e| e.anchor_output((0, 1)).unwrap())
        .unwrap();
    e.write(b"\x1b[2J\x1b[3J\x1b[Hunrelated\r\n\x1b]133;A\x07$ ");
    e.with_view(&mut view, |e| assert!(e.select_anchored_output().is_err()))
        .unwrap();
    assert!(e.select_output(None).is_err());
}

#[test]
fn captured_output_rejects_reused_active_cells_with_or_without_a_following_prompt() {
    // A non-prompt on the bottom row forces destructive ED 2. Since Ghostty
    // 1.4, trailing blank rows allow prompt-preserving scroll-clear instead.
    for following_prompt in [false, true] {
        let mut e = terminal();
        e.resize(40, 10, 0, 0).unwrap();
        command(&mut e, "original");
        if following_prompt {
            e.write(b"\x1b]133;A\x07$ \x1b]133;B\x07");
        }
        let mut view = e.new_view().unwrap();
        e.with_view(&mut view, |e| e.anchor_output((0, 1)).unwrap())
            .unwrap();
        e.write(b"\x1b[10;1H.\x1b[2J\x1b[H");
        command(&mut e, "replacement");
        e.with_view(&mut view, |e| assert!(e.select_anchored_output().is_err()))
            .unwrap();
        e.select_output(None).unwrap();
        assert_eq!(e.copy().unwrap(), "replacement");
    }
}

#[test]
fn captured_output_rejects_cells_erased_inside_the_next_command() {
    for lines in [2, 3] {
        let mut e = terminal();
        e.resize(40, 10, 0, 0).unwrap();
        command(&mut e, "original");
        e.write(b"\x1b]133;A\x07$ \x1b]133;B\x07");
        let mut view = e.new_view().unwrap();
        let mut other = e.new_view().unwrap();
        e.with_view(&mut view, |e| e.anchor_output((0, 1)).unwrap())
            .unwrap();
        e.write(b"clear\r\n\x1b]133;C\x07\x1b[10;1H.\x1b[2J\x1b[H");
        e.write("replacement\r\n".repeat(lines).as_bytes());
        e.write(b"\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07");
        // The new prompt is on or below the former prompt's row. A retained
        // prompt ID alone cannot prove that its original row still exists.
        e.with_view(&mut view, |e| assert!(e.select_anchored_output().is_err()))
            .unwrap();
        e.with_view(&mut other, |e| {
            e.anchor_output((0, 0)).unwrap();
            e.select_anchored_output().unwrap();
            assert_eq!(e.copy().unwrap(), vec!["replacement"; lines].join("\n"));
        })
        .unwrap();
    }
}

#[test]
fn output_after_a_command_clears_the_screen_belongs_to_that_command() {
    let mut e = terminal();
    e.resize(20, 8, 0, 0).unwrap();
    for i in 0..8 {
        command(&mut e, &format!("old{i}"));
    }
    command(&mut e, "\x1b[H\x1b[2Jnew");
    e.write(b"\x1b]133;A\x07$ \x1b]133;B\x07");
    e.select_output(None).unwrap();
    assert_eq!(e.copy().unwrap(), "new");
    // Eight commands of two rows and the ninth prompt are in scrollback.
    e.select_output(Some((0, 17))).unwrap();
    assert_eq!(e.copy().unwrap(), "new");
}

#[test]
fn screen_clear_preserves_captured_output_moved_into_native_history() {
    // Filled screens and partially filled prompt screens both scroll-clear.
    for (rows, commands) in [(3, 8), (10, 2)] {
        let mut e = terminal();
        e.resize(40, rows, 0, 0).unwrap();
        for i in 0..commands {
            command(&mut e, &format!("old{i}"));
        }
        e.write(b"\x1b]133;A\x07$ \x1b]133;B\x07");
        let mut history = e.new_view().unwrap();
        let mut active = e.new_view().unwrap();
        e.with_view(&mut history, |e| e.anchor_output((0, 1)).unwrap())
            .unwrap();
        e.with_view(&mut active, |e| {
            e.anchor_output((0, commands * 2 - 1)).unwrap()
        })
        .unwrap();
        e.write(b"\x1b[2J\x1b[H");
        command(&mut e, "replacement");
        e.with_view(&mut active, |e| {
            e.select_anchored_output().unwrap();
            assert_eq!(e.copy().unwrap(), format!("old{}", commands - 1));
        })
        .unwrap();
        e.with_view(&mut history, |e| {
            e.select_anchored_output().unwrap();
            assert_eq!(e.copy().unwrap(), "old0");
        })
        .unwrap();
    }
}

#[test]
fn captured_output_outlives_the_prompt_index_but_rejects_later_rewrites() {
    for forward_prompt in [false, true] {
        let mut e = terminal();
        // Keep all these commands in the grid while the navigation index wraps.
        e.resize(4, 5000, 0, 0).unwrap();
        e.write(b"\x1b]133;A\x07$ \x1b]133;B\x07r\r\n\x1b]133;C\x07keep\r\n\x1b]133;D;0\x07");
        let mut view = e.new_view().unwrap();
        e.with_view(&mut view, |e| e.anchor_output((0, 1)).unwrap())
            .unwrap();
        for _ in 0..2100 {
            e.write(b"\x1b]133;A\x07$ \x1b]133;B\x07r\r\n\x1b]133;C\x07x\r\n\x1b]133;D;0\x07");
        }
        assert_eq!(e.memory_usage().unwrap().prompt_anchors, 2048);
        e.with_view(&mut view, |e| {
            e.select_anchored_output().unwrap();
            assert_eq!(e.copy().unwrap(), "keep");
        })
        .unwrap();
        if forward_prompt {
            e.write(b"\x1b]133;A\x07$ \x1b]133;B\x07r\r\n\x1b]133;C\x07\x1b[5000;1H.\x1b[2J\x1b[Hnew\r\n\x1b]133;D;0\x07\x1b[4500H\x1b]133;A\x07$ \x1b]133;B\x07");
        } else {
            e.write(b"\x1b[5000;1H.\x1b[2J\x1b[H\x1b]133;A\x07$ \x1b]133;B\x07r\r\n\x1b]133;C\x07new\r\n\x1b]133;D;0\x07");
        }
        e.with_view(&mut view, |e| assert!(e.select_anchored_output().is_err()))
            .unwrap();
    }
}

#[test]
fn output_targets_survive_narrow_reflow_and_wide_first_cells() {
    for text in ["x", "界🙂", "1234567890abcdef"] {
        let mut e = terminal();
        command(&mut e, text);
        let mut view = e.new_view().unwrap();
        let mut tail = e.new_view().unwrap();
        e.with_view(&mut view, |e| e.anchor_output((0, 1)).unwrap())
            .unwrap();
        e.with_view(&mut tail, |e| {
            e.anchor_output((u16::from(!text.is_ascii()), 1)).unwrap()
        })
        .unwrap();
        // A grid narrower than a wide glyph cannot retain that glyph.
        for cols in if text.is_ascii() {
            [2, 1, 12]
        } else {
            [2, 3, 12]
        } {
            e.resize(cols, 4, 0, 0).unwrap();
            e.select_output(None)
                .unwrap_or_else(|error| panic!("{text:?} at {cols} columns: {error}"));
            assert_eq!(e.copy().unwrap(), text, "{cols} columns");
            for view in [&mut view, &mut tail] {
                e.with_view(view, |e| {
                    e.select_anchored_output().unwrap();
                    assert_eq!(e.copy().unwrap(), text, "{cols} columns");
                })
                .unwrap();
            }
        }
    }
    let mut e = terminal();
    e.resize(1, 3, 0, 0).unwrap();
    command(&mut e, "x");
    e.select_output(None).unwrap();
    assert_eq!(e.copy().unwrap(), "x");
}

#[test]
fn text_printed_by_prompt_hooks_is_not_output() {
    const PROMPT: &[u8] = b"\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07";
    // The shell reports the end before its hooks, and the Bash hook repeats it.
    for (output, hook, expected) in [
        ("hello\r\n", "HOOK\r\n", Some("hello")),
        ("hello\r\n", "\r\n\r\nHOOK", Some("hello")),
        ("hello\r\n\r\n", "HOOK\r\n", Some("hello")),
        ("one\r\nvalue", "HOOK\r\n", Some("one\nvalue")),
        ("value%", "%\r\n", Some("value%")),
        ("moved\x1b[3D", "\r\nHOOK\r\n", Some("moved")),
        // A hook can leave a row that the cursor returned on, or write over it.
        ("one\r\n50%\r", "\r\nHOOK\r\n", Some("one\n50%")),
        ("one\r\n50%\r", "HOOK\r\n", Some("one")),
        // The cursor waits on the last cell of a full row.
        ("123456789012", "%\r\n", Some("123456789012")),
        ("", "HOOK\r\n", None),
        ("", "\r\nHOOK\r\n", None),
        ("\t", "HOOK\r\n", None),
        // The hook scrolls the output out of the active area.
        ("hello\r\n", "a\r\nb\r\nc\r\nd\r\ne\r\n", Some("hello")),
    ] {
        let case = format!("{output:?} then {hook:?}");
        let mut e = terminal();
        command(&mut e, "older");
        e.write(b"\x1b]133;A\x07$ \x1b]133;B\x07run\r\n\x1b]133;C\x07");
        e.write(format!("{output}\x1b]133;D;0\x07{hook}").as_bytes());
        let check = |e: &mut Engine, when| {
            let actual = e.select_output(None).ok().map(|()| e.copy().unwrap());
            assert_eq!(actual.as_deref(), expected, "{case} {when}");
        };
        check(&mut e, "before the prompt");
        e.write(PROMPT);
        check(&mut e, "at the prompt");
        // Shells repeat the marker when they redraw the prompt.
        e.write(b"\r\x1b]133;A\x07$ \x1b]133;B\x07");
        check(&mut e, "after a redraw");
        for cols in [4, 1, 30, 12] {
            e.resize(cols, 3, 0, 0).unwrap();
            check(&mut e, "after a resize");
        }
    }
}

#[test]
fn output_of_earlier_commands_excludes_hook_text_at_any_cell() {
    let mut e = terminal();
    e.resize(20, 12, 0, 0).unwrap();
    for text in ["one", "two"] {
        e.write(b"\x1b]133;A\x07$ \x1b]133;B\x07run\r\n\x1b]133;C\x07");
        e.write(format!("{text}\r\n\x1b]133;D;0\x07HOOK\r\n").as_bytes());
    }
    e.write(b"\x1b]133;A\x07$ \x1b]133;B\x07");
    for (row, text) in [(1, "one"), (4, "two")] {
        e.select_output(Some((0, row))).unwrap();
        assert_eq!(e.copy().unwrap(), text);
        assert!(e.select_output(Some((0, row + 1))).is_err(), "hook text");
    }
    // A prompt redrawn above its former row still follows the same output.
    e.write(b"\r\n\x1b]133;A\x07$ \x1b[A\r\x1b]133;A\x07$ \x1b]133;B\x07");
    e.select_output(None).unwrap();
    assert_eq!(e.copy().unwrap(), "two");
    // An erased screen leaves no end behind for text printed in its place.
    e.write(b"run\r\n\x1b]133;C\x07\x1b[12;1H.\x1b[2J\x1b[H");
    e.write(b"new\r\nlines\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07");
    e.select_output(Some((0, 0))).unwrap();
    assert_eq!(e.copy().unwrap(), "new\nlines");
}

#[test]
fn hook_text_stays_excluded_when_the_next_input_unwraps() {
    let mut e = terminal();
    e.resize(20, 8, 0, 0).unwrap();
    e.write(b"\x1b]133;A\x07$ \x1b]133;B\x07run\r\n\x1b]133;C\x07one\r\n\x1b]133;D;0\x07HOOK\r\n");
    e.write(
        b"\x1b]133;A\x07$ \x1b]133;B\x07a command longer than the row\r\n\x1b]133;C\x07two\r\n",
    );
    e.resize(60, 8, 0, 0).unwrap();
    for target in [None, Some((0, 1))] {
        e.select_output(target).unwrap();
        assert_eq!(e.copy().unwrap(), "one");
    }
}

#[test]
fn hook_text_stays_excluded_when_the_prompt_row_continues_a_wrap() {
    let mut e = terminal();
    e.resize(20, 12, 0, 0).unwrap();
    e.write(b"\x1b]133;A\x07$ \x1b]133;B\x07run\r\n\x1b]133;C\x07one\x1b]133;D;0\x07");
    // An end-of-line mark wraps onto the next row, and P alone keeps that wrap.
    e.write(format!("%{:19}\r \r", "").as_bytes());
    e.write(b"\x1b]133;P;k=i\x07$ \x1b]133;B\x07next\r\n\x1b]133;C\x07two\r\n");
    for cols in [20, 10] {
        e.resize(cols, 12, 0, 0).unwrap();
        e.select_output(Some((0, 1))).unwrap();
        assert_eq!(e.copy().unwrap(), "one", "{cols} columns");
    }
}

#[test]
fn hook_text_stays_excluded_when_a_partly_cleared_prompt_unwraps() {
    let mut e = terminal();
    e.resize(20, 6, 0, 0).unwrap();
    e.write(b"\x1b]133;A\x07$ \x1b]133;B\x07run\r\n\x1b]133;C\x07one\r\n\x1b]133;D;0\x07HOOK\r\n");
    e.write(format!("\x1b]133;A\x07$ \x1b]133;B\x07{}\r\n", "x".repeat(115)).as_bytes());
    // The prompt starts in history, so only the rest of its input is cleared.
    e.write(b"\x1b]133;C\x07\x1b[H\x1b[2Jnew\r\n");
    for cols in [20, 30] {
        e.resize(cols, 6, 0, 0).unwrap();
        e.select_output(Some((0, 1))).unwrap();
        assert_eq!(e.copy().unwrap(), "one", "{cols} columns");
    }
}

#[test]
fn hook_text_is_not_output_after_the_output_is_discarded() {
    use gmux_protocol::retention::{Limit, LimitMode, ScrollbackLimits};
    for output in ["one\r\n", "one"] {
        let mut e = terminal();
        e.write(b"\x1b]133;A\x07$ \x1b]133;B\x07run\r\n\x1b]133;C\x07");
        e.write(format!("{output}\x1b]133;D;0\x07H1\r\nH2\r\nH3\r\n").as_bytes());
        e.write(b"\x1b]133;A\x07$ \x1b]133;B\x07");
        e.set_scrollback_limits(ScrollbackLimits {
            max_bytes: Limit::Count(0),
            max_lines: Limit::Mode(LimitMode::Unlimited),
        })
        .unwrap();
        assert!(e.text().unwrap().contains("H3"));
        assert!(e.select_output(Some((0, 0))).is_err(), "{output:?}");
        assert!(e.select_output(None).is_err());
    }
}

#[test]
fn first_output_line_keeps_its_tab_indentation() {
    let mut e = terminal();
    e.resize(20, 8, 0, 0).unwrap();
    command(&mut e, "\tfirst\r\n\tsecond");
    e.write(b"\x1b]133;A\x07$ \x1b]133;B\x07");
    for target in [None, Some((0, 1)), Some((9, 2))] {
        e.select_output(target).unwrap();
        assert_eq!(e.copy().unwrap(), "        first\n        second");
    }
    // Output on the input's own row starts after the input.
    e.write(b"run\x1b]133;C\x07 \tx\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07");
    e.select_output(None).unwrap();
    assert_eq!(e.copy().unwrap(), "   x");
}
