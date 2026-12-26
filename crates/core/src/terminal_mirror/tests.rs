use super::*;
use alacritty_terminal::index::Point;

#[test]
fn redraw_reconstructs_visible_cells_and_interactive_modes() {
    let mut source = Mirror::new(80, 24);
    assert_eq!(
        source.feed(b"saved on primary\x1b[?1049h\x1b[?2004h\x1b[?1h"),
        1
    );
    assert_eq!(
        source.feed(b"\x1b[?1002h\x1b[?1006h\x1b[?25l\x1b[2;3H\x1b[1;31;48;2;3;9;27m\xe7"),
        2
    );
    assert_eq!(source.feed("界".as_bytes().get(1..).unwrap()), 3);
    assert_eq!(
        source.feed("e\u{301}\x1b[4:3;58;5;17mZ\x1b[0m\x1b[5;6H".as_bytes()),
        4
    );
    assert_eq!(source.feed(b""), 4);
    source.resize(72, 20);
    let frame = source.redraw().unwrap();
    assert_eq!((frame.sequence, frame.cols, frame.rows), (4, 72, 20));
    assert!(frame.text.contains("saved on primary"));

    let mut view = Mirror::new(frame.cols, frame.rows);
    view.feed(frame.text.as_bytes());
    let grid = source.term.grid();
    let painted = view.term.grid();
    for row in 0..grid.screen_lines() {
        for col in 0..grid.columns() {
            let point = Point::new(Line(row as i32), Column(col));
            assert_eq!(grid[point], painted[point], "row {row}, col {col}");
        }
    }
    assert_eq!(grid.cursor.point, painted.cursor.point);
    assert_eq!(source.term.mode(), view.term.mode());
    for mirror in [&mut source, &mut view] {
        mirror.feed(b"\x1b[?1049l");
        assert!(mirror.primary.is_none());
    }
    assert_eq!(source.term.grid().cursor, view.term.grid().cursor);
    assert_eq!(
        source.term.bounds_to_string(
            Point::new(Line(0), Column(0)),
            Point::new(Line(0), Column(15))
        ),
        view.term.bounds_to_string(
            Point::new(Line(0), Column(0)),
            Point::new(Line(0), Column(15))
        )
    );
}

#[test]
fn redraw_tracks_alternate_transitions_inside_synchronized_output_and_reset() {
    let mut mirror = Mirror::new(80, 24);
    mirror.feed(b"primary\x1b[?2026h\x1b[?1049hfullscreen");
    assert!(mirror.primary.is_none());
    let deadline = mirror.parser.sync_timeout().sync_timeout().unwrap();
    let frame = mirror.redraw_at(deadline).unwrap();
    assert!(frame.text.contains("primary"));
    assert!(frame.text.contains("fullscreen"));
    mirror.feed(b"\x1b[?1049h\x1bc");
    assert!(mirror.primary.is_none());
    assert!(!mirror.term.mode().contains(TermMode::ALT_SCREEN));
}

#[test]
fn redraw_refuses_oversized_cells_without_returning_partial_terminal_bytes() {
    let mut source = Mirror::new(80, 24);
    // Simulate a pathological combining-character run without parsing 4 MB of input.
    let cell = &mut source.term.grid_mut()[Point::new(Line(0), Column(0))];
    cell.c = 'x';
    for _ in 0..MAX_REDRAW_BYTES / 2 {
        cell.push_zerowidth('\u{301}');
    }
    assert!(matches!(source.redraw(), Err(RedrawError::TooLarge)));
}

#[test]
fn boundary_waits_at_each_split_inside_utf8_and_terminal_controls() {
    for full in [
        "🦀".as_bytes(),
        b"\x1b[31m",
        b"\x1b(B",
        b"\x1b]2;fixture title\x07",
        b"\x1b]2;fixture title\x1b\\",
        b"\x1bP$qm\x1b\\",
        b"\x1b_ignore this\x1b\\",
        b"\x1b[3\x18",
        "\u{9d}2;fixture title\u{9c}".as_bytes(),
    ] {
        for split in 1..full.len() {
            let mut mirror = Mirror::new(80, 24);
            mirror.feed(b"before ");
            mirror.feed(&full[..split]);
            assert!(
                matches!(mirror.redraw(), Err(RedrawError::IncompleteOutput)),
                "{full:?} at {split}"
            );
            mirror.feed(&full[split..]);
            assert_eq!(mirror.redraw().unwrap().sequence, 3, "{full:?} at {split}");
        }
    }
}

#[test]
fn overlong_control_preserves_scrollback_and_both_screens() {
    let mut mirror = Mirror::new(80, 24);
    for _ in 0..25 {
        mirror.feed(b"saved history\r\n");
    }
    mirror.feed(b"primary\x1b[?1049h\x1b[?2004hvisible ");
    mirror.feed(b"\x1b]0;long title");
    for _ in 0..4 {
        mirror.feed(&[b'x'; MAX_INCOMPLETE_BYTES]);
        assert!(mirror.pending.len() < MAX_INCOMPLETE_BYTES);
    }
    assert!(matches!(
        mirror.redraw(),
        Err(RedrawError::IncompleteOutput)
    ));
    mirror.feed(b"title suffix\x07after");
    let frame = mirror.redraw().unwrap();
    assert_eq!(frame.sequence, 32);
    assert!(frame.text.contains("saved history"));
    assert!(frame.text.contains("primary"));
    assert!(frame.text.contains("visible after"));
    assert!(frame.text.contains("\x1b[?2004h"));
    assert!(!frame.text.contains("title suffix"));
}

#[test]
fn overlong_controls_recover_at_the_correct_boundary() {
    for (start, end) in [
        (b"\x1b]0;".as_slice(), b"\x1b\\".as_slice()),
        (b"\x1bP$q", b"\x18"),
        (b"\x1bP$q", b"\x9c"),
        (b"\x1b_", b"\x1a"),
        (b"\x1b^", "\u{9c}".as_bytes()),
        ("\u{9d}0;".as_bytes(), "\u{9c}".as_bytes()),
    ] {
        for split in 0..=end.len() {
            let mut mirror = Mirror::new(80, 24);
            mirror.feed(b"before ");
            mirror.feed(start);
            mirror.feed(&[b'x'; MAX_INCOMPLETE_BYTES + 30]);
            mirror.feed(&end[..split]);
            let tail = [&end[split..], b"after"].concat();
            mirror.feed(&tail);
            assert!(
                mirror.redraw().unwrap().text.contains("before after"),
                "{start:?} {end:?} at {split}"
            );
        }
    }
}

#[test]
fn overlong_control_keeps_the_next_escape_and_synchronized_text() {
    let mut mirror = Mirror::new(80, 24);
    mirror.feed(b"\x1b[?2026hbefore \x1b]0;");
    mirror.feed(&[b'x'; MAX_INCOMPLETE_BYTES]);
    mirror.feed(b"discarded\x1b");
    assert!(matches!(
        mirror.redraw(),
        Err(RedrawError::IncompleteOutput)
    ));
    mirror.feed(b"[?2004hafter\x1b[?2026l");
    let frame = mirror.redraw().unwrap();
    assert!(frame.text.contains("before after"));
    assert!(frame.text.contains("\x1b[?2004h"));
    assert!(!frame.text.contains("discarded"));
}

#[test]
fn overlong_control_keeps_a_new_escape_at_the_cutoff() {
    let mut mirror = Mirror::new(80, 24);
    let title = b"\x1b]0;";
    mirror.feed(b"before ");
    mirror.feed(title);
    mirror.feed(&vec![b'x'; MAX_INCOMPLETE_BYTES - title.len() - 1]);
    mirror.feed(b"\x1b");
    assert!(matches!(
        mirror.redraw(),
        Err(RedrawError::IncompleteOutput)
    ));
    mirror.feed(b"[?2004hafter");
    let frame = mirror.redraw().unwrap();
    assert!(frame.text.contains("before after"));
    assert!(frame.text.contains("\x1b[?2004h"));
}

#[test]
fn synchronized_update_cannot_advance_redraw_until_end_or_timeout() {
    let mut mirror = Mirror::new(80, 24);
    mirror.feed(b"\x1b[?2026hbuffered");
    let deadline = mirror.parser.sync_timeout().sync_timeout().unwrap();
    let before = deadline - std::time::Duration::from_millis(1);
    assert!(matches!(
        mirror.redraw_at(before),
        Err(RedrawError::IncompleteOutput)
    ));
    let timed_out = mirror.redraw_at(deadline).unwrap();
    assert!(timed_out.text.contains("buffered"));
    assert_eq!(timed_out.sequence, 1);
    mirror.feed(b"\x1b[?2026h more\x1b[?2026l");
    let completed = mirror.redraw().unwrap();
    assert!(completed.text.contains("buffered more"));
    assert_eq!(completed.sequence, 2);
}
