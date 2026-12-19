use super::*;

#[test]
fn conpty_consumes_only_the_initial_exact_cursor_query() {
    for (bytes, observed, expected) in [
        (&b"\x1b[6n\x1b[6n"[..], &b"\x1b[6n"[..], &b"\x1b[1;1R"[..]),
        (&b"banner\x1b[6n"[..], &b"banner\x1b[6n"[..], &b""[..]),
        (&b"\x1b[6x\x1b[6n"[..], &b"\x1b[6x\x1b[6n"[..], &b""[..]),
        (&b"\x1b[6"[..], &b"\x1b[6"[..], &b""[..]),
        (&b"\x1b[6nAGENTC2"[..], &b"AGENTC2"[..], &b"\x1b[1;1R"[..]),
    ] {
        let input = Arc::new(Mutex::new(Vec::new()));
        let mut reader = CursorReader {
            reader: bytes,
            input: Arc::clone(&input),
            bootstrap: Vec::new(),
            checking: true,
        };
        let mut seen = Vec::new();
        let mut chunk = [0; 2];
        loop {
            let count = reader.read(&mut chunk).unwrap();
            if count == 0 {
                break;
            }
            seen.extend_from_slice(&chunk[..count]);
        }
        assert_eq!(seen, observed);
        assert_eq!(*input.lock().unwrap(), expected);
    }
}

#[test]
fn tmux_client_queries_are_answered_by_their_own_pty_across_split_output() {
    struct Chunked<'a> {
        source: &'a [u8],
        width: usize,
    }

    impl Read for Chunked<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let count = buffer.len().min(self.width);
            self.source.read(&mut buffer[..count])
        }
    }

    let startup = b"\x1b[?1049h\x1b[c\x1b[>c\x1b]10;?\x1b\\\x1b]11;?\x07FIXTURE READY\r\n";
    let passthrough = b"\x1bPtopic\x1b[c\x1b\\\x1b[6n\x1b]0;title\x07\x1b[";
    let source = [startup.as_slice(), passthrough].concat();
    let displayed = [b"\x1b[?1049hFIXTURE READY\r\n".as_slice(), passthrough].concat();
    let reported =
        b"\x1b[?1;2c\x1b[>0;276;0c\x1b]10;rgb:e3e3/f1f1/eeee\x1b\\\x1b]11;rgb:1010/1717/1919\x1b\\";
    for width in [1, 2, 5, source.len()] {
        let input = Arc::new(Mutex::new(Vec::new()));
        let mut reader = replies::ReplyReader::new(
            Chunked {
                source: &source,
                width,
            },
            Arc::clone(&input),
        );
        let mut actual = Vec::new();
        reader.read_to_end(&mut actual).unwrap();
        assert_eq!(actual, displayed);
        assert_eq!(*input.lock().unwrap(), reported);
    }
}

#[test]
fn tmux_probe_does_not_stall_display_behind_a_busy_writer() {
    let input = Arc::new(Mutex::new(Vec::<u8>::new()));
    let writer = input.lock().unwrap();
    let mut reader = replies::ReplyReader::new(b"\x1b[cvisible".as_slice(), Arc::clone(&input));
    let mut display = Vec::new();
    reader.read_to_end(&mut display).unwrap();
    assert_eq!(display, b"visible");
    assert!(writer.is_empty());
}

#[test]
fn input_handle_replacement_routes_through_clones() {
    use crate::terminal_stream::{Input, InputHandle};
    use tokio::sync::mpsc;

    let (old_sender, mut old_receiver) = mpsc::unbounded_channel();
    let handle = InputHandle::new(old_sender);
    let cloned = handle.clone();
    let (new_sender, mut new_receiver) = mpsc::unbounded_channel();

    let old_sender = handle.replace(new_sender).unwrap().unwrap();
    old_sender.send(Input::Write(b"old".to_vec())).unwrap();
    assert!(matches!(
        old_receiver.try_recv(),
        Ok(Input::Write(bytes)) if bytes == b"old".to_vec()
    ));
    cloned.send(Input::Write(b"new".to_vec())).unwrap();
    assert!(matches!(
        new_receiver.try_recv(),
        Ok(Input::Write(bytes)) if bytes == b"new".to_vec()
    ));
    assert!(old_receiver.try_recv().is_err());
    let cleared = cloned.clear().unwrap().unwrap();
    assert!(cloned.send(Input::Write(b"closed".to_vec())).is_err());
    cleared.send(Input::Stop).unwrap();
    assert!(matches!(new_receiver.try_recv(), Ok(Input::Stop)));
}

#[cfg(unix)]
#[test]
fn collects_a_nonzero_pty_exit_code() {
    use crate::terminal_stream::TerminalStream;
    use std::time::{Duration, Instant};

    let mut command = CommandBuilder::new("sh");
    command.args(["-c", "exit 37"]);
    let attachment = spawn(command, dimensions(80, 24), true).unwrap();
    let mut stream = TerminalStream::from_attachment(attachment, 80, 24).unwrap();
    let observer = stream.observer();
    let deadline = Instant::now() + Duration::from_secs(2);
    while observer.status().3.is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(observer.status().3, Some(37));
    assert_eq!(stream.try_wait().unwrap().unwrap().exit_code(), 37);
    drop(stream);
    assert_eq!(observer.status().3, Some(37));
}

#[cfg(not(target_os = "windows"))]
#[test]
fn appends_the_deployed_local_path_locations_in_order() {
    use std::ffi::OsString;
    let home = std::path::Path::new("/home/qa");
    let paths = local_path(home, Some(OsString::from("/custom/bin::/usr/bin")));
    let rendered: Vec<String> = paths
        .iter()
        .map(|path| path.display().to_string())
        .collect();
    // Caller entries first (empty entries dropped, duplicates kept, as the
    // deployed join does), then the fixed package-manager locations in order.
    assert_eq!(
        rendered,
        [
            "/custom/bin",
            "/usr/bin",
            "/home/qa/.local/bin",
            "/home/qa/.nix-profile/bin",
            "/nix/var/nix/profiles/default/bin",
            "/home/linuxbrew/.linuxbrew/bin",
            "/snap/bin",
            "/opt/homebrew/bin",
            "/usr/local/bin",
            "/usr/bin",
            "/bin",
            "/usr/sbin",
            "/sbin",
        ]
    );
    // An unset PATH still yields the fallbacks so a GUI launch can find tmux.
    let fallback = local_path(home, None);
    assert_eq!(fallback.len(), 11);
    assert_eq!(
        fallback.first().unwrap(),
        std::path::Path::new("/home/qa/.local/bin")
    );
}

#[test]
fn resolves_the_ssh_binary_like_the_deployed_helper_on_every_platform() {
    use std::ffi::OsStr;
    // Windows: bundled OpenSSH under SystemRoot, defaulting when unset or empty.
    assert_eq!(
        platform_ssh_binary(true, Some(OsStr::new("D:\\Win"))),
        std::path::PathBuf::from("D:\\Win")
            .join("System32")
            .join("OpenSSH")
            .join("ssh.exe")
    );
    for unset in [None, Some(OsStr::new(""))] {
        assert_eq!(
            platform_ssh_binary(true, unset),
            std::path::PathBuf::from("C:\\Windows")
                .join("System32")
                .join("OpenSSH")
                .join("ssh.exe")
        );
    }
    // macOS uses the absolute path; elsewhere the bare name resolves via PATH.
    #[cfg(target_os = "macos")]
    assert_eq!(
        platform_ssh_binary(false, None),
        std::path::PathBuf::from("/usr/bin/ssh")
    );
    #[cfg(not(target_os = "macos"))]
    assert_eq!(
        platform_ssh_binary(false, None),
        std::path::PathBuf::from("ssh")
    );
}

#[test]
fn remote_lines_quote_arguments_that_carry_spaces_and_metacharacters() {
    // The deployed helper never put a multi-word command through ssh argv;
    // the preview does for launches, renames, and inventory, so a title,
    // path, or wrapper with a space must survive OpenSSH's unescaped join.
    let route = Route::Ssh {
        target: "qa@localhost",
        port: 22,
    };
    let command = tmux_command(
        route,
        Path::new("."),
        false,
        &[
            "set-option",
            "-t",
            "hq-012345abcdef",
            "@hq_title",
            "My 'quoted' $title",
        ],
    )
    .unwrap();
    let line = command.get_argv().last().unwrap().to_str().unwrap();
    assert_eq!(
        line,
        "env TERM=xterm-256color tmux set-option -t hq-012345abcdef @hq_title 'My '\\''quoted'\\'' $title'",
        "{line}"
    );
}

#[test]
fn ssh_attachment_keeps_host_verification_and_rejects_command_syntax() {
    let route = Route::Ssh {
        target: "user@dev-box",
        port: 2222,
    };
    let command = attach_command(route, "hq-012345abcdef", Path::new(".")).unwrap();
    assert_eq!(
        command.get_argv()[1..],
        [
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=10",
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            "ControlPath=none",
            "-o",
            "ServerAliveInterval=15",
            "-o",
            "ServerAliveCountMax=2",
            "-p",
            "2222",
            "-tt",
            "--",
            "user@dev-box",
            // One remote line: OpenSSH joins argv without escaping, so every
            // tmux argument is quoted for the remote shell before it rides
            // after the target.
            "env TERM=xterm-256color tmux attach-session -t =hq-012345abcdef",
        ]
    );
    // A non-tty helper call never adds the interactive liveness options.
    let control = history::history_command(route, "hq-012345abcdef", Path::new(".")).unwrap();
    for flag in [
        "ControlPath=none",
        "ServerAliveInterval=15",
        "ServerAliveCountMax=2",
    ] {
        assert!(!control.get_argv().iter().any(|arg| arg == flag), "{flag}");
    }
    for flag in [
        "BatchMode=yes",
        "ConnectTimeout=10",
        "StrictHostKeyChecking=yes",
    ] {
        assert!(control.get_argv().iter().any(|arg| arg == flag), "{flag}");
    }

    // The target is validated before it can reach OpenSSH: no shell
    // metacharacters, no option-looking prefix, no port 0, bounded length.
    for (target, port) in [
        ("-oProxyCommand=touch /tmp/pwned", 22),
        ("user@host name", 22),
        ("user@host;rm -rf /", 22),
        ("$(id)@host", 22),
        ("host/../etc", 22),
        ("host\n", 22),
        ("", 22),
        ("user@dev-box", 0),
    ] {
        assert!(
            attach_command(
                Route::Ssh { target, port },
                "hq-012345abcdef",
                Path::new(".")
            )
            .is_err(),
            "{target:?}:{port}"
        );
    }
    let long = format!("user@{}", "a".repeat(251));
    assert!(
        attach_command(
            Route::Ssh {
                target: &long,
                port: 22
            },
            "hq-012345abcdef",
            Path::new(".")
        )
        .is_err()
    );
    // Session names are interpolated into tmux's exact-match target syntax, so
    // anything outside the documented alphabet must be refused up front.
    for name in [
        "",
        "hq 012345abcdef",
        "hq-012345abcdef;kill-server",
        "hq-012345abcdef
",
        "$(id)",
        "'quoted'",
    ] {
        assert!(
            attach_command(route, name, Path::new(".")).is_err(),
            "{name:?} must not reach tmux"
        );
    }
    assert!(
        attach_command(route, &"a".repeat(81), Path::new(".")).is_err(),
        "over-long names must not reach tmux"
    );
    assert!(
        attach_command(route, &"a".repeat(80), Path::new(".")).is_ok(),
        "the deployed 80-character limit stays usable"
    );
    // A colon is a legal character, so `hq:0.1` parses as a window target rather
    // than a session. Attaching still names it exactly, so tmux never treats the
    // suffix as a pane or window selector.
    let windowed = attach_command(route, "hq:0.1", Path::new(".")).unwrap();
    assert_eq!(
        windowed.get_argv().last().unwrap(),
        "env TERM=xterm-256color tmux attach-session -t =hq:0.1"
    );
    let capture = history::history_command(route, "hq-012345abcdef", Path::new(".")).unwrap();
    assert!(
        capture
            .get_argv()
            .iter()
            .any(|arg| arg == "StrictHostKeyChecking=yes")
    );
    assert!(capture.get_argv().iter().any(|arg| arg == "-T"));
    assert_eq!(
        capture.get_argv()[12..],
        ["env TERM=xterm-256color tmux capture-pane -p -J -t =hq-012345abcdef: -S -50000"]
    );
    assert!(history::history_command(route, "name:other-window", Path::new(".")).is_err());
    for bad in ["", "bad;id", "$(id)", "two words", "bad\nname"] {
        assert!(attach_command(route, bad, Path::new(".")).is_err());
    }
    for bad in ["", "-oProxyCommand=x", "user@host;id", "host\nname"] {
        assert!(
            attach_command(
                Route::Ssh {
                    target: bad,
                    port: 22
                },
                "name",
                Path::new(".")
            )
            .is_err()
        );
    }
    assert_eq!((dimensions(0, 0).cols, dimensions(0, 0).rows), (100, 30));
    assert_eq!(
        (dimensions(1, 999).cols, dimensions(1, 999).rows),
        (20, 150)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn local_pty_resizes_and_detaches_without_stopping_tmux() {
    use std::process::Command;
    use std::sync::mpsc::{Receiver, RecvTimeoutError};
    use std::time::{Duration, Instant};

    use crate::terminal_stream::{Event, TerminalStream};

    const SESSION: &str = "hq-012345abcdef";
    struct Server(std::path::PathBuf);
    impl Server {
        fn command(&self) -> Command {
            let mut command = Command::new("tmux");
            command
                .arg("-S")
                .arg(&self.0)
                .env_remove("TMUX")
                .env("TERM", TERM);
            command
        }
    }
    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.command().arg("kill-server").output();
        }
    }
    fn wait_output(rx: &Receiver<Event>, mut output: Vec<u8>, expected: &str, sequence: &mut u64) {
        let deadline = Instant::now() + Duration::from_secs(8);
        while !output
            .windows(expected.len())
            .any(|window| window == expected.as_bytes())
        {
            if let Event::Output {
                sequence: actual,
                bytes,
            } = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|e| {
                    panic!(
                        "waiting for {expected:?}: {e}; output: {:?}",
                        String::from_utf8_lossy(&output)
                    )
                })
            {
                *sequence += 1;
                assert_eq!(actual, *sequence);
                output.extend_from_slice(&bytes);
            }
        }
    }

    let home = tempfile::tempdir().unwrap();
    let server = Server(home.path().join("server.sock"));
    let fixture = server.command().env("HOME", home.path()).args([
        "-f", "/dev/null", "new-session", "-d", "-s", SESSION, "/bin/sh", "-c",
        "stty -echo; printf 'RUST_PTY_READY\\n'; while IFS= read -r line; do case \"$line\" in size) stty size;; esac; done",
        ";", "set-option", "-t", SESSION, "status", "off",
    ]).output().unwrap();
    assert!(
        fixture.status.success(),
        "{}",
        String::from_utf8_lossy(&fixture.stderr)
    );
    let attach = || {
        let mut command = tmux_command(Route::Local, home.path(), true, &[]).unwrap();
        // Isolate from real sessions without adding a socket override to the app API.
        command
            .get_argv_mut()
            .splice(1..1, ["-S".into(), server.0.as_os_str().into()]);
        let attachment = open_local(command, SESSION, dimensions(80, 24)).unwrap();
        TerminalStream::from_attachment(attachment, 80, 24).unwrap()
    };
    let wait_subscribe = |terminal: &TerminalStream| {
        use crate::{terminal_mirror::RedrawError, terminal_stream::SubscribeError};
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            match terminal.subscribe() {
                Ok(subscription) => break subscription,
                Err(SubscribeError::Snapshot(RedrawError::IncompleteOutput))
                    if Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(error) => panic!("cannot subscribe: {error}"),
            }
        }
    };
    let mut terminal = attach();
    let first = wait_subscribe(&terminal);
    let mut first_sequence = first.snapshot.sequence;
    wait_output(
        first.events(),
        first.snapshot.text.as_bytes().to_vec(),
        "RUST_PTY_READY",
        &mut first_sequence,
    );
    let late = wait_subscribe(&terminal);
    assert!(late.snapshot.text.contains("RUST_PTY_READY"));
    let mut sequence = late.snapshot.sequence;
    terminal.resize(90, 31).unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let result = server
            .command()
            .args([
                "display-message",
                "-p",
                "-t",
                SESSION,
                "#{pane_height} #{pane_width}",
            ])
            .output()
            .unwrap();
        if result.stdout == b"31 90\n" {
            break;
        }
        assert!(Instant::now() < deadline, "tmux did not apply the new size");
        std::thread::sleep(Duration::from_millis(20));
    }
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        match late
            .events()
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap()
        {
            Event::Output {
                sequence: actual, ..
            } => {
                sequence += 1;
                assert_eq!(actual, sequence);
            }
            Event::Closed { .. } => panic!("terminal closed before resize completed"),
            Event::Resize { cols, rows } => {
                assert_eq!((cols, rows), (90, 31));
                break;
            }
        }
    }
    // The replacement client is the one tmux now writes to, so input sent
    // through it must reach the session exactly as before the fit.
    terminal.write(b"size\r").unwrap();
    wait_output(late.events(), Vec::new(), "31 90", &mut sequence);
    drop(late);
    let mut history = history::history_command(Route::Local, SESSION, home.path()).unwrap();
    history
        .get_argv_mut()
        .splice(1..1, ["-S".into(), server.0.as_os_str().into()]);
    let capture = server
        .command()
        .args(["capture-pane", "-p", "-J", "-t", SESSION, "-S", "-50000"])
        .output()
        .unwrap();
    assert!(capture.status.success());
    let expected = String::from_utf8(capture.stdout).unwrap();
    assert!(
        expected.contains("31 90"),
        "tmux never recorded the echoed size"
    );
    let late = wait_subscribe(&terminal);
    check_phone_observer(
        &mut terminal,
        SESSION,
        TerminalHistory::from_command(history),
        expected.trim(),
        || {
            assert!(
                server
                    .command()
                    .args(["detach-client", "-s", SESSION])
                    .status()
                    .unwrap()
                    .success()
            )
        },
    );
    drop(terminal);
    loop {
        match late.events().recv_timeout(Duration::from_secs(1)).unwrap() {
            Event::Output { .. } => {}
            Event::Closed { code } => {
                assert_eq!(code, 0);
                break;
            }
            Event::Resize { .. } => panic!("unexpected resize"),
        }
    }
    assert_eq!(
        late.events()
            .recv_timeout(Duration::from_secs(1))
            .unwrap_err(),
        RecvTimeoutError::Disconnected
    );
    assert!(
        server
            .command()
            .args(["has-session", "-t", SESSION])
            .status()
            .unwrap()
            .success()
    );

    let mut terminal = attach();
    let reattached = wait_subscribe(&terminal);
    let mut reattach_sequence = reattached.snapshot.sequence;
    wait_output(
        reattached.events(),
        reattached.snapshot.text.as_bytes().to_vec(),
        "RUST_PTY_READY",
        &mut reattach_sequence,
    );
    assert!(terminal.try_wait().unwrap().is_none());
}

#[cfg(target_os = "linux")]
fn check_phone_observer(
    terminal: &mut crate::terminal_stream::TerminalStream,
    name: &str,
    history: TerminalHistory,
    expected_history: &str,
    detach: impl FnOnce(),
) {
    use crate::{
        companion_access::AccessState,
        companion_gateway::{Bootstrap, ObservedTerminal, serve},
    };
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use std::time::Duration;
    use tokio::{
        net::{TcpListener, TcpStream},
        time::timeout,
    };
    use tokio_tungstenite::{
        MaybeTlsStream, WebSocketStream, connect_async,
        tungstenite::{Message, client::IntoClientRequest},
    };
    type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

    async fn message(socket: &mut Socket) -> Value {
        let frame = socket.next().await.unwrap().unwrap();
        serde_json::from_str(frame.to_text().unwrap()).unwrap()
    }

    async fn call(socket: &mut Socket, method: &str, args: Value) -> Value {
        // A unique id per call: the companion dedup ledger keys on
        // {device}/{request id}, so reusing one id across different methods
        // would be rejected as a signature collision.
        let id = format!("req-{}", uuid::Uuid::new_v4());
        call_with_id(socket, method, args, &id).await
    }

    async fn call_with_id(socket: &mut Socket, method: &str, args: Value, id: &str) -> Value {
        socket
            .send(Message::Text(
                json!({"id":id, "method":method, "args":args})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        loop {
            let response = message(socket).await;
            if response["id"] == id {
                return response;
            }
        }
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        timeout(Duration::from_secs(8), async {
            let fixture: Value = serde_json::from_slice(include_bytes!(
                "../../../../tests/fixtures/companion-access-v1.json"
            ))
            .unwrap();
            let access = AccessState::parse(fixture["saved"].to_string().as_bytes()).unwrap();
            let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let addr = listener.local_addr().unwrap();
            let (_display_owner, display) = tokio::sync::watch::channel(terminal.observer());
            let (input, mut commands) = tokio::sync::mpsc::unbounded_channel();
            // A managed fixture with a stop channel, so the phone's stop reaches
            // the desktop's handler instead of being refused.
            let (stop, mut stops): (
                crate::companion_gateway::StopSession,
                _,
            ) = tokio::sync::mpsc::unbounded_channel();
            let stop_seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let counter = stop_seen.clone();
            let operations = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let seen_operations = operations.clone();
            tokio::spawn(async move {
                while let Some((_client_id, operation, reply)) = stops.recv().await {
                    seen_operations.lock().unwrap().push(operation);
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let _ = reply.send(Ok(()));
                }
            });
            let (rename, mut renames): (
                crate::companion_gateway::RenameSession,
                _,
            ) = tokio::sync::mpsc::unbounded_channel();
            let renamed = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let seen = renamed.clone();
            tokio::spawn(async move {
                while let Some((title, reply)) = renames.recv().await {
                    seen.lock().unwrap().push(title);
                    let _ = reply.send(Ok(()));
                }
            });
            let flash_id = "3".repeat(32);
            let flash_decisions = std::sync::Arc::new(std::sync::Mutex::new(0usize));
            let worker_decisions = flash_decisions.clone();
            let worker_id = flash_id.clone();
            let worker_name = name.to_owned();
            let (flash, mut flash_queue): (crate::companion_gateway::FlashSession, _) =
                tokio::sync::mpsc::unbounded_channel();
            tokio::spawn(async move {
                while let Some((request, reply)) = flash_queue.recv().await {
                    let result = match request {
                        None => Ok(json!([{"id":worker_id.as_str(),"name":worker_name.as_str(),"provider":"claude","tool":"Read","action":"notes.txt","decision":null,"state":"pending"}])),
                        Some(_) => {
                            *worker_decisions.lock().unwrap() += 1;
                            Ok(json!({"id":worker_id.as_str(),"state":"submitted","decision":"allow","duplicate":false}))
                        }
                    };
                    let _ = reply.send(result);
                }
            });
            let image_uploads = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let worker_image_uploads = image_uploads.clone();
            let (image_upload, mut image_upload_queue): (
                crate::companion_gateway::ImageUploadSession,
                _,
            ) = tokio::sync::mpsc::unbounded_channel();
            tokio::spawn(async move {
                while let Some((png, reply)) = image_upload_queue.recv().await {
                    worker_image_uploads.lock().unwrap().push(png);
                    let _ = reply.send(Ok(format!(
                        "/tmp/.cache/agent-hq/uploads/agentc2-{}.png",
                        "a".repeat(32)
                    )));
                }
            });
            let (worktree, _worktree_queue): (crate::companion_gateway::WorktreeSession, _) =
                tokio::sync::mpsc::unbounded_channel();
            let source = ObservedTerminal {
                managed: true,
                stop: Some(stop),
                rename: Some(rename),
                name: name.into(),
                host_id: "fixture".into(),
                display,
                history: history.into(),
                health: None,
                input: Some(crate::terminal_stream::InputHandle::new(input)),
                workspace_host_id: None,
                worktree_operation: None,
                worktree: Some(worktree),
                flash: Some(flash),
                image_upload: Some(image_upload),
                desktop_fallback: true,
                controller: std::sync::Mutex::new(None),
                action_in_flight: Default::default(),
            };
            let bootstrap = Bootstrap {
                settings: json!({}),
                metadata: json!({}),
                attention: json!([]),
                capabilities: vec![],
            };
            let gateway = tokio::spawn(serve(
                listener,
                access,
                bootstrap,
                None,
                Some(source),
                None,
                Default::default(),
                None,
                None,
                None,
                None,
                None,
            ));
            let connect = || async {
                let mut request = format!("ws://{addr}/api/v1/socket")
                    .into_client_request()
                    .unwrap();
                request
                    .headers_mut()
                    .insert("host", "fixture.qa.ts.net:8443".parse().unwrap());
                request.headers_mut().insert(
                    "origin",
                    fixture["saved"]["url"].as_str().unwrap().parse().unwrap(),
                );
                request.headers_mut().insert(
                    "cookie",
                    fixture["cookie"].as_str().unwrap().parse().unwrap(),
                );
                let mut socket = connect_async(request).await.unwrap().0;
                let connected = message(&mut socket).await;
                assert_eq!(connected["event"], "connected");
                for capability in [
                    "flash:list",
                    "flash:decide",
                    "image:upload",
                    "session:rename",
                    "worktrees:list",
                    "worktrees:archive",
                    "diff:files",
                    "diff:detail",
                    "diff:hunk",
                    "terminal:previews",
                    "terminal:search",
                ] {
                    assert!(
                        connected["value"]["capabilities"]
                            .as_array()
                            .unwrap()
                            .contains(&json!(capability)),
                        "missing companion capability {capability}"
                    );
                }
                socket
            };
            let mut phone = connect().await;
            assert_eq!(
                call(&mut phone, "terminal:open", json!([name, 80, 24, "other"])).await["error"],
                "Unknown terminal session"
            );
            let inventory = call(&mut phone, "inventory", json!([])).await;
            let sessions = inventory["result"]["sessions"].as_array().unwrap();
            assert_eq!(sessions.len(), 1);
            let session = &sessions[0];
            assert_eq!(session["id"], name);
            assert_eq!(session["hostId"], "fixture");
            // The preview created this fixture, so the row is managed in both
            // fields; the PWA's attention inbox only lists managed sessions.
            assert_eq!(session["kind"], "managed");
            assert_eq!(session["canAttach"], true);
            // Every field the phone's `Session` type requires must be present, or
            // its terminal view refuses to render the row.
            for field in [
                "id", "hostId", "hostName", "provider", "title", "cwd", "kind", "state",
                "transport", "managed", "canAttach", "canInterrupt", "canResume", "canStop",
                "stale",
            ] {
                assert!(
                    session.get(field).is_some(),
                    "session row is missing {field}: {session}"
                );
            }
            // The preview created this fixture, so the phone may stop it.
            assert_eq!(session["managed"], true);
            assert_eq!(session["canStop"], true);
            let handle = call(
                &mut phone,
                "terminal:open",
                json!([session["id"], 80, 24, session["hostId"]]),
            )
            .await["result"]
                .clone();
            let mut other = connect().await;
            assert_eq!(
                call(&mut other, "terminal:ready", json!([handle])).await["error"],
                "Terminal view not found"
            );
            assert_eq!(
                call(&mut other, "terminal:history", json!([handle])).await["error"],
                "Terminal view not found"
            );
            assert_eq!(
                call(&mut phone, "terminal:history", json!([handle])).await["result"],
                json!({"text":expected_history,"truncated":false})
            );
            let observed_key = session["key"].as_str().unwrap();
            let previews = call(
                &mut phone,
                "terminal:previews",
                json!([[observed_key, "other/tmux:hq-000000000000"]]),
            )
            .await;
            let rows = previews["result"].as_array().unwrap();
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0]["key"], json!(observed_key));
            assert_eq!(rows[0]["error"], json!(false));
            assert!(rows[0]["sampledAt"].is_number());
            assert!(rows[0]["text"].as_str().is_some());
            assert_eq!(rows[1]["error"], json!(true));
            assert_eq!(rows[1]["sampledAt"], Value::Null);
            assert_eq!(
                call(
                    &mut phone,
                    "terminal:previews",
                    json!([[observed_key, observed_key]]),
                )
                .await["error"],
                "Choose up to 16 unique units"
            );
            let search = call(
                &mut phone,
                "terminal:search",
                json!(["rust_pty_ready", [observed_key, "other/tmux:hq-000000000000"]]),
            )
            .await;
            let result = &search["result"];
            assert_eq!(result["searched"], json!(1));
            assert_eq!(result["total"], json!(2));
            assert_eq!(result["truncated"], json!(true));
            assert_eq!(result["errors"], json!(["other/tmux:hq-000000000000"]));
            let matches = result["matches"].as_array().unwrap();
            assert!(!matches.is_empty());
            assert_eq!(matches[0]["key"], json!(observed_key));
            assert!(
                matches[0]["excerpt"]
                    .as_str()
                    .unwrap()
                    .to_lowercase()
                    .contains("rust_pty_ready")
            );
            assert_eq!(
                call(
                    &mut phone,
                    "terminal:search",
                    json!(["x", [observed_key]]),
                )
                .await["error"],
                "History search needs 3–200 characters and up to 200 unit keys"
            );
            let frame = call(&mut phone, "terminal:ready", json!([handle])).await["result"].clone();
            let mut sequence = frame["sequence"].as_u64().unwrap();
            assert!(frame["text"].as_str().unwrap().contains("RUST_PTY_READY"));
            assert_eq!(frame["state"]["cols"], 90);
            assert_eq!(frame["state"]["canControl"], false);
            // Before a take nothing may write; the desktop holds the mirror.
            assert_eq!(
                call(&mut phone, "terminal:write", json!([handle, "size\r"])).await["error"],
                "Terminal control is unavailable in the read-only preview"
            );
            assert_eq!(
                call(&mut phone, "terminal:state", json!([handle])).await["result"]["controller"]["name"],
                "This desktop"
            );
            // After an explicit take this socket is the controller.
            let taken = call(&mut phone, "terminal:take", json!([handle])).await["result"].clone();
            assert_eq!(taken["canControl"], true);
            assert_eq!(taken["controller"]["name"], "This phone");
            let flash_list = call(&mut phone, "flash:list", json!([])).await;
            assert_eq!(flash_list["result"][0]["hostId"], "fixture", "{flash_list}");
            assert_eq!(flash_list["result"][0]["connected"], true);
            assert!(flash_list["result"][0]["attachment"].is_null());
            let decision = json!({"hostId":"fixture","name":name,"id":flash_id.as_str(),"decision":"allow"});
            assert_eq!(
                call(&mut other, "flash:decide", json!([decision.clone()])).await["error"],
                "This action is only available for AgentC2 sessions"
            );
            let first = call_with_id(&mut phone, "flash:decide", json!([decision.clone()]), "flash-decision").await;
            assert!(first.get("error").is_none(), "{first}");
            let replay = call_with_id(&mut phone, "flash:decide", json!([decision]), "flash-decision").await;
            assert_eq!(replay, first);
            assert_eq!(*flash_decisions.lock().unwrap(), 1);
            use base64::Engine as _;
            let mut png_bytes = vec![0; 45];
            png_bytes[..8].copy_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
            png_bytes[8..12].copy_from_slice(&13u32.to_be_bytes());
            png_bytes[12..16].copy_from_slice(b"IHDR");
            png_bytes[16..20].copy_from_slice(&1u32.to_be_bytes());
            png_bytes[20..24].copy_from_slice(&1u32.to_be_bytes());
            png_bytes[33..45].copy_from_slice(&[0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130]);
            let png = base64::engine::general_purpose::STANDARD.encode(png_bytes);
            let other_handle = call(
                &mut other,
                "terminal:open",
                json!([session["id"], 80, 24, session["hostId"]]),
            )
            .await["result"]
                .clone();
            assert!(other_handle.as_str().is_some(), "{other_handle}");
            assert_eq!(
                call(
                    &mut other,
                    "image:upload",
                    json!([other_handle.clone(), png.clone()])
                )
                .await["error"],
                "Take control of this session first"
            );
            assert_eq!(
                call(&mut phone, "image:upload", json!(["other", png.clone()]))
                    .await["error"],
                "Terminal view not found"
            );
            assert!(
                call(
                    &mut phone,
                    "image:upload",
                    json!([handle.clone(), "not base64"])
                )
                .await
                .get("error")
                .is_some()
            );
            assert!(image_uploads.lock().unwrap().is_empty());
            let first_image = call_with_id(
                &mut phone,
                "image:upload",
                json!([handle.clone(), png.clone()]),
                "image-upload",
            )
            .await;
            assert!(first_image.get("error").is_none(), "{first_image}");
            assert!(
                first_image["result"]
                    .as_str()
                    .is_some_and(|path| path.contains("/.cache/agent-hq/uploads/agentc2-"))
            );
            let replay = call_with_id(
                &mut phone,
                "image:upload",
                json!([handle.clone(), png.clone()]),
                "image-upload",
            )
            .await;
            assert_eq!(replay, first_image);
            {
                let uploads = image_uploads.lock().unwrap();
                assert_eq!(uploads.len(), 1);
                assert_eq!(uploads[0].as_str(), png.as_str());
            }
            // The controlling socket's keystrokes reach the desktop's channel and
            // are queued for the PTY writer; nobody else can enqueue anything.
            assert!(call(&mut phone, "terminal:write", json!([handle, "typed\r"]))
                .await
                .get("error")
                .is_none());
            assert!(call(&mut phone, "terminal:resize", json!([handle, 120, 40]))
                .await
                .get("error")
                .is_none());
            match commands.try_recv().unwrap() {
                crate::terminal_stream::Input::Write(bytes) => {
                    assert_eq!(bytes, b"typed\r")
                }
                _ => panic!("expected a write"),
            }
            match commands.try_recv().unwrap() {
                crate::terminal_stream::Input::Resize(cols, rows) => assert_eq!((cols, rows), (120, 40)),
                _ => panic!("expected a resize"),
            }
            assert!(commands.try_recv().is_err());
            // The controller may stop the session this preview created; the stop
            // reaches the desktop's channel exactly once. The request carries the
            // session's inventory identity — (name, hostId) — the way the phone
            // and the deployed `action()` route use it.
            assert!(
                call(&mut phone, "stop", json!([name, "fixture"]))
                    .await
                    .get("error")
                    .is_none()
            );
            for _ in 0..40 {
                if stop_seen.load(std::sync::atomic::Ordering::SeqCst) == 1 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            assert_eq!(stop_seen.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(*operations.lock().unwrap(), vec!["stop".to_owned()]);
            // A request naming a different session cannot ride this route.
            assert_eq!(
                call(&mut phone, "interrupt", json!(["other-session", "fixture"]))
                    .await["error"],
                "Open the session and take control first"
            );
            // A real desktop source routes interrupt through the lifecycle
            // callback, never through a direct pane Ctrl-C.
            assert!(
                call(&mut phone, "interrupt", json!([name, "fixture"]))
                    .await
                    .get("error")
                    .is_none()
            );
            assert_eq!(
                *operations.lock().unwrap(),
                vec!["stop".to_owned(), "interrupt".to_owned()]
            );
            assert!(commands.try_recv().is_err());
            // Ownership is shared, one controller per session: another phone
            // that never took control cannot stop it, managed or not.
            assert_eq!(
                call(&mut other, "stop", json!([name, "fixture"]))
                    .await["error"],
                "This action is only available for AgentC2 sessions"
            );
            // Rename carries the trimmed title to the desktop, and the deployed
            // length rule is enforced before it is sent.
            assert_eq!(
                call(&mut phone, "session:rename", json!([handle, "  Rust client  "]))
                    .await
                    .get("error"),
                None
            );
            assert_eq!(
                call(&mut phone, "session:rename", json!([handle, "   "])).await["error"],
                "Use a session title of 1\u{2013}100 characters without control characters"
            );
            assert_eq!(
                call(&mut phone, "session:rename", json!([handle, &"x".repeat(101)])).await["error"],
                "Use a session title of 1\u{2013}100 characters without control characters"
            );
            for _ in 0..40 {
                if !renamed.lock().unwrap().is_empty() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            assert_eq!(*renamed.lock().unwrap(), vec!["Rust client".to_owned()]);
            // The first argument of every call is the handle from `terminal:open`.
            // Passing the session name instead is refused, not silently accepted.
            assert_eq!(
                call(&mut phone, "terminal:state", json!([name])).await["error"],
                "Terminal view not found"
            );
            assert!(call(&mut phone, "terminal:state", json!([handle]))
                .await
                .get("result")
                .is_some());
            // `isManaged` in the PWA is `managed === true || kind === 'managed'`;
            // the attention inbox only lists such sessions, so the row must say so
            // in both fields once the preview has created it.
            assert_eq!(session["managed"], true);
            assert_eq!(session["kind"], "managed");
            // Structured chat needs a live worker; the request methods say so
            // when this listener has no chat registry attached. `chat:state`
            // and `chat:events` are pushed events, not requests, so the
            // deployed gateway's unknown-operation answer is the right one.
            for method in [
                "chat:open",
                "chat:ready",
                "chat:history",
                "chat:submit",
                "chat:take",
                "chat:close",
                "chat:prune",
                "chat:receipt",
            ] {
                assert_eq!(
                    call(&mut phone, method, json!([handle])).await["error"],
                    "Structured chat needs a live worker on the host. The preview reads saved transcripts offline; open chat from the desktop.",
                    "{method}"
                );
            }
            for method in ["chat:state", "chat:events"] {
                assert_eq!(
                    call(&mut phone, method, json!([handle])).await["error"],
                    "Unsupported companion operation",
                    "{method}"
                );
            }
            // Creating a provider session needs presets and the provider CLI on
            // the host, so the phone is told that rather than "unknown operation".
            assert_eq!(
                call(&mut phone, "create", json!([{"provider": "codex", "cwd": "/tmp", "title": "x"}]))
                    .await["error"],
                "Creating sessions needs launch presets and the provider CLI on the host. Create it from the desktop, then attach here."
            );
            // Pinning commits through the shared workspace store; a preview
            // companion started without one says so instead of pretending the
            // operation is unknown.
            let pinned = call(&mut phone, "session:pin", json!([handle, true])).await;
            assert_eq!(
                pinned["error"],
                "Pinning needs the writable workspace store; start the companion from the desktop workspace."
            );

            // Oversized batches and non-positive sizes are refused before the PTY.
            let big = "a".repeat(16 * 1024 + 1);
            assert_eq!(
                call(&mut phone, "terminal:write", json!([handle, big])).await["error"],
                "Terminal input is too large"
            );
            assert_eq!(
                call(&mut phone, "terminal:resize", json!([handle, 0, 40])).await["error"],
                "Invalid request"
            );
            // Releasing hands control back: the phone keeps its view but cannot
            // type, and only the controller may release.
            let before_release = handle.clone();
            let released = call(&mut phone, "terminal:release", json!([handle])).await["result"].clone();
            assert_eq!(released["canControl"], false);
            assert_eq!(released["controller"]["name"], "This desktop");
            assert_eq!(
                call(&mut phone, "terminal:write", json!([handle, "x"])).await["error"],
                "Terminal control is unavailable in the read-only preview"
            );
            assert_eq!(
                call(&mut phone, "terminal:release", json!([handle])).await["error"],
                "Take control of this session first"
            );
            // The display is still subscribed after the release.
            call(&mut phone, "terminal:ready", json!([before_release]))
                .await
                .get("result")
                .expect("the view must survive a release");
            terminal.write(b"size\r").unwrap();
            let mut data = String::new();
            let echo_deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
            while !data.contains("31 90") {
                assert!(
                    std::time::Instant::now() < echo_deadline,
                    "the replacement client never echoed the typed size: {data:?}"
                );
                let event = message(&mut phone).await;
                if event["event"] != "terminal:data" {
                    continue;
                }
                sequence += 1;
                assert_eq!(event["value"]["sequence"], sequence);
                assert_eq!(event["value"]["id"], handle);
                data.push_str(event["value"]["data"].as_str().unwrap());
            }
            let closed = call(&mut phone, "terminal:close", json!([handle])).await;
            assert!(closed.get("result").is_none(), "{closed}");
            assert!(closed.get("error").is_none(), "{closed}");
            assert!(closed["id"].is_string());
            let handle = call(
                &mut phone,
                "terminal:open",
                json!([name, 80, 24, "fixture"]),
            )
            .await["result"]
                .clone();
            let ready = call(&mut phone, "terminal:ready", json!([handle])).await;
            let mut sequence = ready["result"]["sequence"].as_u64().unwrap();
            detach();
            loop {
                let event = message(&mut phone).await;
                assert_eq!(event["value"]["id"], handle);
                if event["event"] == "terminal:state" {
                    assert_eq!(event["value"]["connection"], "exited");
                    assert_eq!(event["value"]["exitCode"], 0);
                    break;
                }
                sequence += 1;
                assert_eq!(event["event"], "terminal:data");
                assert_eq!(event["value"]["sequence"], sequence);
            }
            assert_eq!(
                message(&mut phone).await,
                json!({"event":"terminal:exit","value":{"id":handle,"code":0}})
            );
            let push = message(&mut phone).await;
            assert_eq!(push, message(&mut other).await);
            assert_eq!(push["event"], "inventory:updated");
            assert_eq!(push["value"]["sessions"][0]["stale"], true);
            assert_eq!(push["value"]["sessions"][0]["canAttach"], false);
            assert_eq!(push["value"]["hosts"][0]["connected"], false);
            assert_eq!(
                call(&mut phone, "terminal:state", json!([handle])).await["result"]["connection"],
                "exited"
            );
            let closed = call(&mut phone, "terminal:close", json!([handle])).await;
            assert!(closed.get("result").is_none(), "{closed}");
            assert!(closed.get("error").is_none(), "{closed}");
            assert!(closed["id"].is_string());
            let inventory = call(&mut phone, "inventory", json!([])).await;
            assert_eq!(inventory["result"]["sessions"][0]["canAttach"], false);
            gateway.abort();
        })
        .await
        .expect("phone observer timed out");
    });
}

#[cfg(unix)]
#[test]
fn local_resize_sizes_a_live_tmux_session_beyond_the_attached_client() {
    use crate::terminal_stream::TerminalStream;
    use std::process::Command;
    use std::time::{Duration, Instant};

    if let Err(error) = Command::new("tmux").arg("-V").output() {
        if error.kind() == io::ErrorKind::NotFound {
            eprintln!("Skipping private resize test: tmux is absent");
            return;
        }
        panic!("cannot run tmux: {error}");
    }

    struct Server(tempfile::TempDir);
    impl Server {
        fn command(&self) -> Command {
            let mut command = Command::new("tmux");
            command
                .env_remove("TMUX")
                .env_remove("TMUX_PANE")
                .env("TMUX_TMPDIR", self.0.path())
                .args(["-f", "/dev/null", "-L", "resize"]);
            command
        }

        fn run(&self, args: &[&str]) -> String {
            let result = self.command().args(args).output().unwrap();
            assert!(
                result.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&result.stderr)
            );
            String::from_utf8(result.stdout).unwrap().trim().to_owned()
        }

        fn wait_for(&self, args: &[&str], expected: &str) {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let line = self.run(args);
                if line == expected {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "expected {expected:?}, got {line:?}"
                );
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    }
    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.command().arg("kill-server").output();
        }
    }
    let server = Server(tempfile::tempdir().unwrap());
    server.run(&["new-session", "-d", "-s", "resize", "cat"]);
    let mut tmux = tmux_command(Route::Local, server.0.path(), true, &[]).unwrap();
    tmux.env("TMUX_TMPDIR", server.0.path());
    tmux.args(["-f", "/dev/null", "-L", "resize"]);
    // The attached client is a real tmux client on a real PTY; its raw-mode
    // marker is what makes the stream ready.
    let attachment = open_local(tmux, "resize", dimensions(100, 30)).unwrap();
    let mut stream = TerminalStream::from_attachment(attachment, 100, 30).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !stream.ready() {
        assert!(Instant::now() < deadline, "the client never became ready");
        std::thread::sleep(Duration::from_millis(25));
    }
    let clients = [
        "list-clients",
        "-t",
        "=resize",
        "-F",
        "#{client_pid} #{client_width} #{client_height}",
    ];
    let pane = [
        "display-message",
        "-p",
        "-t",
        "=resize:",
        "-F",
        "#{pane_width} #{pane_height}",
    ];
    // tmux reserves the status line, so the client's 100x30 leaves a 100x29
    // pane once it owns the layout.
    server.wait_for(&pane, "100 29");
    let first = server.run(&clients);
    let (pid, _) = first.split_once(' ').unwrap();

    // A fit larger than the window the attached client holds must reach the
    // session: a bare `resize-pane` on a client-held layout cannot do that.
    stream.resize(160, 48).unwrap();
    server.wait_for(&pane, "160 48");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let line = server.run(&clients);
        if let Some((next, size)) = line.split_once(' ')
            && next != pid
        {
            assert_eq!(
                size, "160 48",
                "the replacement client takes the session size"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no replacement client attached after the release: {line:?}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[cfg(unix)]
#[test]
fn local_resize_releases_the_client_sizes_the_session_and_reattaches() {
    use crate::terminal_stream::{Event, TerminalStream};
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    // The stub uses the actual client PTY. Its redraw identifies each new
    // size so a stale snapshot cannot pass for the replacement's output.
    let home = tempfile::tempdir().unwrap();
    let stub = home.path().join("tmux 'stub");
    std::fs::write(
        &stub,
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$0.commands"
case "$1" in
  has-session) [ "$3" = "=fixture" ] ;;
  attach-session)
    stty raw -echo
    printf 'RUST_PTY_READY %s\033[?1h\033=' "$(stty size)"
    exec cat ;;
  list-clients) [ -f "$0.clients" ] && cat "$0.clients"; exit 0 ;;
  resize-window) [ ! -f "$0.refuse" ] ;;
  *) exit 0 ;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    let commands =
        || std::fs::read_to_string(format!("{}.commands", stub.display())).unwrap_or_default();
    let count = |needle: &str| commands().lines().filter(|line| *line == needle).count();
    let mut tmux = CommandBuilder::new(&stub);
    tmux.cwd(home.path());
    assert!(open_local(tmux.clone(), "missing", dimensions(100, 30)).is_err());
    assert_eq!(commands().trim(), "has-session -t =missing");
    let attachment = open_local(tmux, "fixture", dimensions(100, 30)).unwrap();

    let mut stream = TerminalStream::from_attachment(attachment, 100, 30).unwrap();
    let startup = stream.subscribe().unwrap();
    while !stream.ready() {
        assert!(
            matches!(
                startup.events().recv_timeout(Duration::from_secs(2)),
                Ok(Event::Output { .. })
            ),
            "no startup output: {}",
            commands()
        );
    }

    drop(startup);
    let sub = stream.subscribe().unwrap();
    // Nothing attached: the session is sized, and a replacement attaches.
    stream.resize(81, 22).unwrap();
    assert_eq!(count("list-clients -t =fixture -F #{client_name}"), 1);
    assert_eq!(count("detach-client -s =fixture"), 0);
    assert_eq!(count("resize-window -t =fixture -x 81 -y 22"), 1);
    assert!(stream.ready());

    let observer = stream.observer();
    let closed = observer.closure_notifications();
    let snapshot = observer.subscribe().unwrap().snapshot;
    assert!(snapshot.text.contains("RUST_PTY_READY 22 81"));
    assert_eq!((snapshot.cols, snapshot.rows), (81, 22));

    // A failed window command leaves a writable display at the old size
    // and does not suppress the next request for the same dimensions.
    let refuse = format!("{}.refuse", stub.display());
    std::fs::write(&refuse, "").unwrap();
    assert!(stream.resize(64, 18).is_err());
    assert_eq!(observer.status(), (81, 22, true, None));
    std::fs::remove_file(refuse).unwrap();

    // An attached client is released first, so it cannot override the size.
    std::fs::write(format!("{}.clients", stub.display()), "client-0\n").unwrap();
    stream.resize(64, 18).unwrap();
    let lines: Vec<_> = commands().lines().map(str::to_owned).collect();
    let detach = lines
        .iter()
        .position(|line| line == "detach-client -s =fixture")
        .unwrap();
    let size = lines
        .iter()
        .rposition(|line| line == "resize-window -t =fixture -x 64 -y 18")
        .unwrap();
    assert!(detach < size, "{lines:?}");
    assert!(stream.ready());
    stream.resize(64, 18).unwrap();
    assert_eq!(count("resize-window -t =fixture -x 64 -y 18"), 2);
    let mut sequence = sub.snapshot.sequence;
    let sizes: Vec<_> = sub
        .events()
        .try_iter()
        .filter_map(|event| match event {
            Event::Resize { cols, rows } => Some((cols, rows)),
            Event::Output { sequence: next, .. } => {
                sequence += 1;
                assert_eq!(next, sequence);
                None
            }
            Event::Closed { .. } => panic!("a refit closed the stream"),
        })
        .collect();
    assert_eq!(sizes, [(81, 22), (64, 18)]);
    assert_eq!(sequence, observer.subscribe().unwrap().snapshot.sequence);

    // The phone writer must accept a second command even when the client is
    // idle, and forward each queued write to the current PTY in order.
    use crate::terminal_stream::Input;
    let (input, commands) = tokio::sync::mpsc::unbounded_channel();
    stream.start_input(commands);
    for (cols, rows, text) in [(88, 26, "first"), (96, 32, "second")] {
        input.send(Input::Resize(cols, rows)).unwrap();
        input.send(Input::Write(text.as_bytes().to_vec())).unwrap();
        assert!(matches!(
            sub.events().recv_timeout(Duration::from_secs(2)),
            Ok(Event::Resize { cols: x, rows: y }) if (x, y) == (cols, rows)
        ));
        let mut data = Vec::new();
        while !data.ends_with(text.as_bytes()) {
            let Event::Output {
                sequence: next,
                bytes,
            } = sub.events().recv_timeout(Duration::from_secs(2)).unwrap()
            else {
                panic!("expected replacement output")
            };
            sequence += 1;
            assert_eq!(next, sequence);
            data.extend_from_slice(&bytes);
        }
        assert!(String::from_utf8_lossy(&data).contains(&format!("RUST_PTY_READY {rows} {cols}")));
        assert!(!closed.has_changed().unwrap());
    }
    input.send(Input::Stop).unwrap();
    assert!(matches!(
        sub.events().recv_timeout(Duration::from_secs(2)),
        Ok(Event::Closed { .. })
    ));
    assert!(observer.status().3.is_some());
    assert!(closed.has_changed().unwrap());
}
