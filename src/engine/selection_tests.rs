use super::*;

#[test]
fn rectangles_copy_physical_rows_blanks_and_complete_graphemes_in_every_direction() {
    let mut engine = Engine::new().unwrap();
    engine.resize(10, 6, 8, 16).unwrap();
    engine.write("01界e\u{301}XYZ\r\nabcdefgh\r\nq\r\n\r\nlast".as_bytes());
    for (left, right, top, bottom, expected) in [
        (2, 4, 0, 1, "界e\u{301}\ncde"),
        (3, 3, 0, 1, "界\nd"),
        (2, 2, 0, 1, "界\nc"),
        (3, 4, 0, 0, "界e\u{301}"),
        (1, 3, 2, 4, "   \n   \nast"),
        (8, 9, 0, 5, "  \n  \n  \n  \n  \n  "),
    ] {
        for (start, end) in [
            ((left, top), (right, bottom)),
            ((right, bottom), (left, top)),
            ((right, top), (left, bottom)),
            ((left, bottom), (right, top)),
        ] {
            engine.clear_selection();
            engine.select(start, end, SelectionMode::Rectangle).unwrap();
            assert_eq!(
                engine.selection(),
                Some(Selection::rectangle(
                    u64::from(top) * 10 + u64::from(left),
                    u64::from(bottom) * 10 + u64::from(right),
                    10
                ))
            );
            assert_eq!(engine.copy().unwrap(), expected, "{start:?}..{end:?}");
        }
    }
    engine.clear_selection();
    engine.select((0, 0), (2, 1), SelectionMode::Cell).unwrap();
    assert_eq!(engine.selection().unwrap().shape, Shape::Linear);
    assert_eq!(engine.copy().unwrap(), "01界e\u{301}XYZ\nabc");

    engine.write(b"\r\n");
    engine.clear_screen().unwrap();
    engine.resize(8, 4, 8, 16).unwrap();
    engine.write("1234567界Z".as_bytes());
    engine
        .select((0, 0), (7, 1), SelectionMode::Rectangle)
        .unwrap();
    assert_eq!(engine.copy().unwrap(), "1234567 \n界Z     ");
    engine.clear_selection();
    engine
        .select((7, 0), (7, 1), SelectionMode::Rectangle)
        .unwrap();
    assert_eq!(engine.copy().unwrap(), " \n ");
}

#[test]
fn rectangle_wraps_reflow_mutation_and_screen_changes_use_the_displayed_bounds() {
    let mut engine = Engine::new().unwrap();
    engine.resize(8, 6, 8, 16).unwrap();
    engine.write(b"abcdefghABCDEFGH12");
    engine
        .select((1, 0), (3, 2), SelectionMode::Rectangle)
        .unwrap();
    assert_eq!(engine.copy().unwrap(), "bcd\nBCD\n2  ");
    engine.clear_selection();
    engine
        .select((2, 0), (4, 1), SelectionMode::Rectangle)
        .unwrap();
    engine.resize(4, 6, 8, 16).unwrap();
    assert_eq!(engine.selection(), Some(Selection::rectangle(2, 12, 4)));
    assert_eq!(engine.copy().unwrap(), "abc\nefg\nABC\nEFG");
    engine.write(b"\x1b[HXYZ");
    assert_eq!(engine.copy().unwrap(), "XYZ\nefg\nABC\nEFG");
    engine.write(b"\x1b[?1049hOTHER");
    assert_eq!(engine.selection(), None);
    assert_eq!(engine.copy().unwrap(), "");
    engine.write(b"\x1b[?1049l");
    assert_eq!(engine.copy().unwrap(), "XYZ\nefg\nABC\nEFG");
    engine.write(b"\x1b[6H");
    engine.clear_screen().unwrap();
    assert_eq!(engine.selection(), None);
    assert_eq!(engine.copy().unwrap(), "");
}

#[test]
fn rectangles_belong_to_views_and_follow_retained_rows_until_pruned() {
    let mut engine = Engine::new().unwrap();
    engine.resize(80, 4, 8, 16).unwrap();
    engine.write(b"01234567\r\nabcdefgh\r\n");
    let mut first = engine.new_view().unwrap();
    let mut second = engine.new_view().unwrap();
    engine
        .with_view(&mut first, |view| {
            view.select((2, 0), (4, 1), SelectionMode::Rectangle)
                .unwrap();
            assert_eq!(view.copy().unwrap(), "234\ncde");
        })
        .unwrap();
    engine
        .with_view(&mut second, |view| {
            assert_eq!(view.selection(), None);
            view.select((0, 0), (7, 0), SelectionMode::Cell).unwrap();
        })
        .unwrap();
    engine.write("retained row\r\n".repeat(512).as_bytes());
    engine
        .with_view(&mut first, |view| {
            view.scroll(0, true);
            view.snapshot().unwrap();
            assert_eq!(view.copy().unwrap(), "234\ncde");
            assert_eq!(view.selection().unwrap().shape, Shape::Rectangle);
        })
        .unwrap();
    engine
        .with_view(&mut second, |view| {
            assert_eq!(view.copy().unwrap(), "01234567");
            assert_eq!(view.selection().unwrap().shape, Shape::Linear);
        })
        .unwrap();
    for _ in 0..128 {
        engine.write("pruning row\r\n".repeat(512).as_bytes());
        if engine
            .with_view(&mut first, |view| view.selection().is_none())
            .unwrap()
        {
            break;
        }
    }
    engine
        .with_view(&mut first, |view| {
            assert_eq!(view.selection(), None);
            assert_eq!(view.copy().unwrap(), "");
        })
        .unwrap();
}

#[test]
fn keyboard_selection_tracks_history_and_reveals_only_the_moving_endpoint() {
    use SelectionAdjustment::*;
    let mut engine = Engine::new().unwrap();
    engine.resize(10, 3, 8, 16).unwrap();
    let mut first = engine.new_view().unwrap();
    let mut other = engine.new_view().unwrap();
    let text = "one\r\ntwo\r\nthree\r\nfour\r\nfive\r\nsix\r\nseven";
    engine.write(text.as_bytes());
    engine
        .with_view(&mut first, |v| {
            v.select_all().unwrap();
            assert_eq!(v.copy().unwrap(), text.replace('\r', ""));
            for (movement, end, offset) in [
                (PageUp, 34, 3),
                (Up, 24, 2),
                (Down, 34, 2),
                (PageDown, 64, 4),
                (Home, 0, 0),
                (End, 69, 4),
                (BeginningOfLine, 60, 4),
                (EndOfLine, 69, 4),
            ] {
                v.adjust_selection(movement).unwrap();
                assert_eq!(
                    v.selection(),
                    Some(Selection::linear(0, end)),
                    "{movement:?}"
                );
                v.snapshot().unwrap();
                assert_eq!(v.frame().scrollback.offset, offset, "{movement:?}");
            }
            v.adjust_selection(Home).unwrap();
        })
        .unwrap();
    engine
        .with_view(&mut other, |v| {
            v.adjust_selection(Home).unwrap();
            assert!(v.selection().is_none());
            v.snapshot().unwrap();
            assert_eq!(v.frame().scrollback.offset, 4);
        })
        .unwrap();
    engine.write(b"\x1b[?1049h\x1b[H");
    engine
        .with_view(&mut other, |v| {
            v.select_all().unwrap();
            assert!(v.selection().is_none());
        })
        .unwrap();
    engine.write(b"alt");
    engine
        .with_view(&mut other, |v| {
            v.select_all().unwrap();
            assert_eq!(v.copy().unwrap(), "alt");
        })
        .unwrap();
    engine.write(b"\x1b[?1049l");
    engine
        .with_view(&mut first, |v| {
            assert_eq!(v.copy().unwrap(), "o");
            v.snapshot().unwrap();
            assert_eq!(v.frame().scrollback.offset, 0);
        })
        .unwrap();
}

#[test]
fn keyboard_adjustment_keeps_the_fixed_end_of_reverse_drags() {
    use SelectionAdjustment::*;
    let mut engine = Engine::new().unwrap();
    engine.resize(14, 3, 8, 16).unwrap();
    engine.write("a界b two end\r\n0123456789".as_bytes());
    let mut view = engine.new_view().unwrap();
    engine
        .with_view(&mut view, |v| {
            v.select((9, 0), (6, 0), SelectionMode::Word).unwrap();
            assert_eq!(v.copy().unwrap(), "two end");
            v.adjust_selection(Right).unwrap();
            assert_eq!(v.copy().unwrap(), "wo end");
            v.clear_selection();
            v.select((3, 0), (3, 0), SelectionMode::Cell).unwrap();
            v.adjust_selection(Left).unwrap();
            assert_eq!(v.copy().unwrap(), "界b");
            v.adjust_selection(Left).unwrap();
            assert_eq!(v.copy().unwrap(), "a界b");
            v.clear_selection();
            v.select((6, 1), (4, 0), SelectionMode::Rectangle).unwrap();
            v.adjust_selection(Right).unwrap();
            assert_eq!(v.copy().unwrap(), "tw\n56");
        })
        .unwrap();
}

#[test]
fn copy_separates_rows_after_a_line_edit_removes_a_wrapped_continuation() {
    for edit in ["\x1b[M", "\x1b[L"] {
        let mut engine = Engine::new().unwrap();
        engine.resize(10, 3, 8, 16).unwrap();
        engine.write(b"0123456789ABCDEF");
        engine.select((0, 0), (9, 1), SelectionMode::Cell).unwrap();
        assert_eq!(engine.copy().unwrap(), "0123456789ABCDEF");
        engine.write(format!("\x1b[2;1H{edit}\x1b[Habcdefghi \x1b[2;1Hsecond").as_bytes());
        engine.select((0, 0), (9, 1), SelectionMode::Cell).unwrap();
        assert_eq!(engine.copy().unwrap(), "abcdefghi\nsecond", "{edit:?}");
    }
}
