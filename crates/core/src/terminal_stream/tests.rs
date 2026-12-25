use super::*;
use std::sync::mpsc::TryRecvError;

#[test]
fn a_refit_keeps_the_logical_connection_ready_until_the_replacement_fails() {
    let observer = TerminalObserver(Arc::new(Mutex::new(Output::new(100, 30))));
    assert!(!observer.status().2);
    observer.0.lock().unwrap().feed(b"\x1b[?1049h");
    assert!(observer.status().2);
    observer.0.lock().unwrap().reopen(80, 24);
    assert_eq!(observer.status(), (80, 24, true, None));
    assert!(observer.0.lock().unwrap().startup_tail.is_some());
    observer.0.lock().unwrap().close_unverified(1);
    assert_eq!(observer.status(), (80, 24, false, Some(1)));
}

#[test]
fn subscribers_get_a_snapshot_then_ordered_chunks_or_disconnect() {
    let mut output = Output::new(80, 24);
    output.feed(b"before \x1b[31");
    assert!(matches!(
        output.subscribe(),
        Err(SubscribeError::Snapshot(RedrawError::IncompleteOutput))
    ));
    output.feed(b"mafter");
    let slow = output.subscribe().unwrap();
    let fast = output.subscribe().unwrap();
    assert_eq!(fast.snapshot.sequence, 2);
    assert!(fast.snapshot.text.contains("before"));
    assert!(fast.snapshot.text.contains("after"));
    for sequence in 3..=QUEUE_CAPACITY as u64 + 3 {
        output.feed(b".");
        let Event::Output {
            sequence: actual,
            bytes,
        } = fast.events().try_recv().unwrap()
        else {
            panic!("expected output")
        };
        assert_eq!(actual, sequence);
        assert_eq!(&*bytes, b".");
    }
    for expected in 3..3 + QUEUE_CAPACITY as u64 {
        assert!(
            matches!(slow.events().try_recv().unwrap(), Event::Output { sequence, .. } if sequence == expected)
        );
    }
    assert!(matches!(
        slow.events().try_recv(),
        Err(TryRecvError::Disconnected)
    ));
    let late = output.subscribe().unwrap();
    assert_eq!(late.snapshot.sequence, QUEUE_CAPACITY as u64 + 3);
    output.close(23);
    output.close(1);
    assert_eq!(output.exit_code, Some(23));
    assert!(matches!(
        late.events().try_recv(),
        Ok(Event::Closed { code: 23 })
    ));
    assert!(matches!(
        late.events().try_recv(),
        Err(TryRecvError::Disconnected)
    ));
    assert!(matches!(
        output.subscribe(),
        Err(SubscribeError::Closed(23))
    ));
}

#[test]
fn overlong_control_resubscribes_at_the_preserved_screen_and_sequence() {
    let mut output = Output::new(80, 24);
    output.feed(b"http://localhost:517");
    let subscription = output.subscribe().unwrap();
    let chunk = [b"\x1b]0;long title".as_slice(), &[b'x'; 4096]].concat();
    output.feed(&chunk);
    assert!(matches!(
        subscription.events().try_recv(),
        Err(TryRecvError::Disconnected)
    ));
    assert!(matches!(
        output.subscribe(),
        Err(SubscribeError::Snapshot(RedrawError::IncompleteOutput))
    ));
    output.feed(b"title suffix\x07 complete");
    let next = output.subscribe().unwrap();
    assert_eq!(next.snapshot.sequence, 3);
    assert!(next.snapshot.text.contains("http://localhost:517 complete"));
    assert!(!next.snapshot.text.contains("title suffix"));
    output.feed(b".");
    assert!(
        matches!(next.events().try_recv(), Ok(Event::Output { sequence: 4, bytes }) if &*bytes == b".")
    );
}

#[test]
fn terminal_startup_survives_overlong_titles_before_or_after_its_marker() {
    let title = [b"\x1b]0;".as_slice(), &[b'x'; 4096]].concat();
    for marker in STARTUP_MARKERS {
        let mut output = Output::new(80, 24);
        output.feed(&[marker, title.as_slice()].concat());
        assert!(output.connected_once);
        assert!(output.startup_tail.is_none());

        let mut output = Output::new(80, 24);
        output.feed(&title);
        assert!(!output.connected_once);
        output.feed(&[b"TITLE\x07".as_slice(), &marker[..marker.len() - 1]].concat());
        assert!(!output.connected_once);
        output.feed(&[&marker[marker.len() - 1..], b"Ready"].concat());
        assert!(output.connected_once);
        assert!(output.startup_tail.is_none());
        let frame = output.subscribe().unwrap().snapshot;
        assert!(frame.text.contains("Ready"));
        assert!(!frame.text.contains("TITLE"));
    }
}

#[test]
fn conpty_repaint_does_not_unlock_input_until_tmux_starts() {
    let mut output = Output::new(100, 30);
    output.feed(b"\x1b[2J\x1b[m\x1b[H\x1b]0;ssh.exe\x07\x1b[?25h\x1b[25l\x1b[K\r\n");
    output.feed(b"\x1b[H\x1b[?25h\x1b[25l\x1b[22;0;0");
    assert!(output.startup_tail.is_some());
    output.feed(b"t\x1b[K\r\nAC2QA_READY");
    assert_eq!(output.connected_once, cfg!(windows));
    assert_eq!(output.startup_tail.is_none(), cfg!(windows));
    assert!(
        output
            .subscribe()
            .unwrap()
            .snapshot
            .text
            .contains("AC2QA_READY")
    );
}

#[test]
fn banners_do_not_signal_readiness_and_each_marker_can_span_reads() {
    for marker in STARTUP_MARKERS {
        let mut output = Output::new(80, 24);
        output.feed(b"SSH banner\r\n");
        for byte in &marker[..marker.len() - 1] {
            output.feed(&[*byte]);
            assert!(output.startup_tail.is_some());
        }
        output.feed(&marker[marker.len() - 1..]);
        assert!(output.startup_tail.is_none());
    }
}

#[test]
fn readiness_survives_a_long_banner_and_markers_split_across_chunks() {
    // SSH banners can exceed one read; readiness must still be detected
    // when the marker arrives afterwards.
    let mut output = Output::new(80, 24);
    output.feed(&[b'A'; 5000]);
    assert!(output.startup_tail.is_some());
    output.feed(b"login complete\r\n\x1b[?1h\x1b=");
    assert!(output.startup_tail.is_none());
    // Once ready, later output is published without re-detection.
    output.feed(b"later\r\n");
    assert!(output.startup_tail.is_none());
}

#[test]
fn reports_output_bytes_per_ten_second_bucket_like_the_deployed_sparkline() {
    let mut output = Output::new(80, 24);
    assert_eq!(output.output_activity(), [0; 5]);
    output.feed(b"abcdef");
    // Everything in one bucket lands in the newest sample.
    assert_eq!(output.output_activity(), [0, 0, 0, 0, 6]);
    output.feed(b"xy");
    assert_eq!(output.output_activity(), [0, 0, 0, 0, 8]);
    // Older buckets slide left and buckets beyond the five-sample window drop.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        / 10;
    output.activity.clear();
    output
        .activity
        .extend([(now - 2, 3), (now - 1, 4), (now, 5)]);
    assert_eq!(output.output_activity(), [0, 0, 3, 4, 5]);
    output.activity.push_front((now - 9, 99));
    output.record_activity(1);
    assert!(output.activity.iter().all(|(at, _)| *at >= now - 4));
}

#[test]
fn a_readiness_marker_split_across_chunks_is_still_detected() {
    // The tail keeps `STARTUP_TAIL` bytes, so a marker split at any offset has
    // to survive the trim. One byte is fed at a time to force every split.
    let marker = b"\x1b[?1049h";
    for split in 0..marker.len() {
        let mut output = Output::new(80, 24);
        output.feed(b"booting");
        output.feed(&marker[..split]);
        assert!(
            output.startup_tail.is_some(),
            "split {split} was ready too early"
        );
        output.feed(&marker[split..]);
        assert!(
            output.startup_tail.is_none(),
            "split {split} was not detected as ready"
        );
    }
    // The alternate marker works the same way, and unrelated escapes do not.
    let mut output = Output::new(80, 24);
    output.feed(b"\x1b[?1");
    output.feed(b"h\x1b=");
    assert!(output.startup_tail.is_none());
    let mut output = Output::new(80, 24);
    output.feed(b"\x1b[?25h\x1b[?1049l");
    assert!(
        output.startup_tail.is_some(),
        "leave-screen is not a ready marker"
    );
}

#[test]
fn the_attention_tail_is_bounded_and_never_splits_a_character() {
    // `tail` feeds prompt inference, so it must show recent output and stay
    // cheap: a full-screen redraw of a 400x200 terminal is far over the cap.
    let mut output = Output::new(400, 200);
    for row in 0..120 {
        output.feed(format!("row {row} \u{754C}\r\n").as_bytes());
    }
    let text = output.tail();
    assert!(text.len() <= 1200, "tail was {} bytes", text.len());
    assert!(std::str::from_utf8(text.as_bytes()).is_ok());
    assert!(text.contains("row 119"), "recent output must be present");
    // Widening the cut to a character boundary keeps it valid UTF-8 even when
    // the window starts mid-character.
    let mut wide = Output::new(80, 24);
    wide.feed("\u{754C}".repeat(800).as_bytes());
    let tail = wide.tail();
    assert!(tail.len() <= 1200);
    assert!(std::str::from_utf8(tail.as_bytes()).is_ok());
}

#[test]
fn discarded_subscriptions_release_capacity_even_without_output() {
    let mut output = Output::new(80, 24);
    let mut subscribers: Vec<_> = (0..MAX_SUBSCRIBERS)
        .map(|_| output.subscribe().unwrap())
        .collect();
    assert!(matches!(
        output.subscribe(),
        Err(SubscribeError::AtCapacity)
    ));
    subscribers.pop();
    assert!(output.subscribe().is_ok());
}

#[test]
fn an_unverified_exit_carries_its_code_without_claiming_a_failure() {
    // A dropped SSH attachment or an unconfirmed exit still closes the stream
    // with a code for display, but the code is not pane-exit evidence.
    let mut output = Output::new(80, 24);
    output.close_unverified(255);
    assert_eq!(output.exit_code, Some(255));
    assert!(!output.exit_verified);
    let mut verified = Output::new(80, 24);
    verified.close(0);
    assert_eq!(verified.exit_code, Some(0));
    assert!(verified.exit_verified);
    // Closing again is idempotent and cannot upgrade the evidence.
    output.close(0);
    assert_eq!(output.exit_code, Some(255));
    assert!(!output.exit_verified);
}

#[test]
fn desktop_starts_at_the_live_viewport_without_replaying_history() {
    let observer = TerminalObserver(Arc::new(Mutex::new(Output::new(80, 24))));
    let mut output = observer.0.lock().unwrap();
    for _ in 0..2000 {
        output.feed(b"old scrollback row\r\n");
    }
    output.feed(b"live prompt");
    drop(output);
    let desktop = observer.subscribe_viewport().unwrap();
    let full = observer.subscribe().unwrap();
    assert_eq!(desktop.snapshot.sequence, full.snapshot.sequence);
    assert!(desktop.snapshot.text.contains("live prompt"));
    assert!(desktop.snapshot.text.matches("old scrollback row").count() <= 23);
    assert!(full.snapshot.text.matches("old scrollback row").count() > 100);
    observer.0.lock().unwrap().feed(b" next");
    assert!(
        matches!(desktop.events().try_recv(), Ok(Event::Output { sequence, .. }) if sequence == desktop.snapshot.sequence + 1)
    );
}
