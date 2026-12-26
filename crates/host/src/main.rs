use std::{
    env,
    ffi::OsStr,
    io::{self, Read, Write},
    path::Path,
    process::ExitCode,
};

use agentc2_host::{
    antigravity,
    chat_protocol::WIRE_BYTES,
    claude, codex,
    journal::{self, open_snapshot},
    opencode,
};

const USAGE: &str = "Usage: agentc2-host journal SNAPSHOT (sessions OFFSET LIMIT | history CHAT_ID AFTER LIMIT | receipt COMMAND_ID | check-receipt | rename CHAT_ID MANAGED_NAME | retirement-blockers)\n       agentc2-host worker DIRECTORY (health | capabilities | list | history CHAT_ID AFTER LIMIT | receipt COMMAND_ID | prune CHAT_ID | submit-once) [Linux]\n       agentc2-host opencode SNAPSHOT sessions\n       agentc2-host codex SNAPSHOT sessions OFFSET LIMIT\n       agentc2-host antigravity SNAPSHOT_DIRECTORY sessions\n       agentc2-host claude PROJECTS_SNAPSHOT (sessions | sessions-with-agents < AGENTS_JSON)\n       agentc2-host inventory processes list [WORKER_DIRECTORY] [Linux]\n       agentc2-host inventory health sample [--include-gpu] [Linux]\n       agentc2-host telemetry-ssh v1 [Linux]\n       agentc2-host worktree (list | state | prepare | confirm | archive | files | detail | hunk | review | artifact | checkpoints | checkpoint-create | checkpoint-restore) < PAYLOAD_JSON [Linux]";

fn text(arg: &OsStr) -> Result<&str, Box<dyn std::error::Error>> {
    arg.to_str().ok_or("Invalid chat argument encoding".into())
}

fn stdin_command() -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let mut input = Vec::new();
    io::stdin()
        .lock()
        .take(WIRE_BYTES as u64 + 3)
        .read_to_end(&mut input)?;
    if input.len() > WIRE_BYTES + 2 {
        return Err("Chat command input exceeds size limit".into());
    }
    Ok(serde_json::from_slice(&input)?)
}

#[cfg(target_os = "linux")]
fn linux_runtime() -> io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
}

#[cfg(target_os = "linux")]
fn worker(
    path: &Path,
    action: Option<&str>,
    args: &[std::ffi::OsString],
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    use agentc2_host::worker::{Read, request, submit};
    let runtime = linux_runtime()?;
    if matches!((action, args), (Some("submit-once"), [])) {
        return Ok(runtime.block_on(submit(path, &stdin_command()?))?);
    }
    let read = match (action, args) {
        (Some("health"), []) => Read::Health,
        (Some("capabilities"), []) => Read::Capabilities {
            prepare_provider: None,
        },
        (Some("list"), []) => Read::List,
        (Some("history"), [id, after, limit]) => Read::History {
            session_id: text(id)?,
            after: text(after)?.parse()?,
            limit: text(limit)?.parse()?,
        },
        (Some("receipt"), [id]) => Read::Receipt {
            command_id: text(id)?,
        },
        (Some("prune"), [id]) => Read::Prune {
            session_id: text(id)?,
        },
        _ => return Err(USAGE.into()),
    };
    Ok(runtime.block_on(request(path, read))?)
}

#[cfg(target_os = "linux")]
fn worktree_mode(args: &[std::ffi::OsString]) -> Result<(), Box<dyn std::error::Error>> {
    use agentc2_host::worktree::{Service, default_root};
    let [action] = args else {
        return Err(USAGE.into());
    };
    let action = text(action)?;
    let root = default_root().ok_or("HOME is unset; cannot locate the worktree root")?;
    let service = Service::open(root);
    let payload = if action == "list" {
        serde_json::Value::Null
    } else {
        stdin_command()?
    };
    let result = match (action, &payload) {
        ("list", _) => serde_json::json!({"units": service.list()?}),
        ("state", _) => {
            let operation_id = payload
                .get("operationId")
                .and_then(serde_json::Value::as_str)
                .ok_or("Invalid worktree operation ID")?;
            let record = service
                .load_record(operation_id)?
                .ok_or("Owned worktree is unavailable")?;
            let detailed = payload
                .get("detailed")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(true);
            serde_json::json!({"status": service.state(&record, detailed)?})
        }
        ("prepare", _) => service.prepare(&payload)?,
        ("confirm", _) => service.confirm(&payload)?,
        ("archive", _) => service.archive(&payload)?,
        ("files", _) => service.files(&payload)?,
        ("detail", _) => service.detail(&payload)?,
        ("hunk", _) => service.hunk_action(&payload)?,
        ("review", _) => service.review_action(&payload)?,
        ("artifact", _) => service.artifact_read(&payload)?,
        ("checkpoints", _) => service.checkpoints(&payload)?,
        ("checkpoint-create", _) => service.create_checkpoint(&payload)?,
        ("checkpoint-restore", _) => service.restore_checkpoint(&payload)?,
        _ => return Err(USAGE.into()),
    };
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, &result)?;
    writeln!(out)?;
    Ok(())
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args = env::args_os().skip(1).collect::<Vec<_>>();
    #[cfg(target_os = "linux")]
    if let [mode, version, action] = args.as_slice()
        && mode == agentc2_host::project_remote::MODE
        && (version == "v1" || version == agentc2_host::project_remote::PROTOCOL)
    {
        let mut input = Vec::new();
        io::stdin()
            .lock()
            .take(agentc2_host::project_remote::LIMIT as u64 + 1)
            .read_to_end(&mut input)?;
        let result = match agentc2_host::project_remote::serve(text(action)?, &input) {
            Ok(value) => serde_json::json!({"ok":true,"result":value}),
            Err(error) => serde_json::json!({"ok":false,"error":error}),
        };
        serde_json::to_writer(io::stdout().lock(), &result)?;
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    if let [mode, version, action] = args.as_slice()
        && mode == agentc2_host::worktree_remote::MODE
    {
        use agentc2_host::worktree_remote::{
            CHECKPOINT_DEADLINE, HOST_DEADLINE, LAUNCH_DEADLINE, LAUNCH_MODE, SITREP_LAUNCH_MODE,
            serve, serve_launch, write_response,
        };
        let sitrep = action == SITREP_LAUNCH_MODE;
        let launch = action == LAUNCH_MODE || sitrep;
        let checkpoint = matches!(
            text(action)?,
            "checkpoints" | "checkpoint-create" | "checkpoint-restore"
        );
        let deadline = if launch {
            LAUNCH_DEADLINE
        } else if checkpoint {
            CHECKPOINT_DEADLINE
        } else {
            HOST_DEADLINE
        };
        // Bound the entire exchange, including stdin, Git, and stdout. Checkpoint
        // actions get enough time for their safety snapshot and rollback; the
        // client deadline is longer so it cannot kill the helper first.
        std::thread::spawn(move || {
            std::thread::sleep(deadline);
            std::process::exit(124);
        });
        if launch {
            serve_launch(
                text(version)?,
                sitrep,
                io::stdin().lock(),
                io::stdout().lock(),
            )?;
        } else {
            let response = serve(text(version)?, text(action)?, io::stdin().lock());
            write_response(&response, io::stdout().lock())?;
        }
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    if let [mode, version] = args.as_slice()
        && mode == agentc2_host::telemetry_remote::MODE
    {
        let home = env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .ok_or("HOME is unset; cannot locate provider telemetry")?;
        let response =
            agentc2_host::telemetry_remote::serve(text(version)?, io::stdin().lock(), &home);
        let mut out = io::stdout().lock();
        serde_json::to_writer(&mut out, &response)?;
        writeln!(out)?;
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    if args.first().and_then(|arg| arg.to_str()) == Some("worktree") {
        return worktree_mode(&args[1..]);
    }
    let [mode, path, action, args @ ..] = args.as_slice() else {
        return Err(USAGE.into());
    };
    let path = Path::new(path);
    let result = match (mode.to_str(), action.to_str(), args) {
        #[cfg(target_os = "linux")]
        (Some("worker"), action, args) => worker(path, action, args)?,
        #[cfg(target_os = "linux")]
        (Some("inventory"), Some("list"), args)
            if path == Path::new("processes") && args.len() <= 1 =>
        {
            linux_runtime()?.block_on(agentc2_host::process_inventory::sessions(
                args.first().map(Path::new),
            ))?
        }
        #[cfg(target_os = "linux")]
        (Some("inventory"), Some("sample"), args)
            if path == Path::new("health")
                && (args.is_empty() || matches!(args, [flag] if flag == "--include-gpu")) =>
        {
            let mut sample = agentc2_host::health::sample()?;
            if !args.is_empty() {
                sample["gpu"] = linux_runtime()?.block_on(agentc2_host::health::sample_gpu());
            }
            sample
        }
        (Some("antigravity"), Some("sessions"), []) => antigravity::sessions(path)?,
        (Some("claude"), Some("sessions"), []) => claude::sessions(path)?,
        (Some("claude"), Some("sessions-with-agents"), []) => {
            claude::sessions_with_agents(path, io::stdin().lock())?
        }
        (Some("opencode"), Some("sessions"), []) => opencode::sessions(path)?,
        (Some("codex"), Some("sessions"), [offset, limit]) => {
            codex::sessions(path, text(offset)?.parse()?, text(limit)?.parse()?)?
        }
        (Some("journal"), Some("sessions"), [offset, limit]) => {
            let (offset, limit) = (text(offset)?.parse()?, text(limit)?.parse()?);
            journal::sessions(&open_snapshot(path)?, offset, limit)?
        }
        (Some("journal"), Some("history"), [id, after, limit]) => {
            let (id, after, limit) = (text(id)?, text(after)?.parse()?, text(limit)?.parse()?);
            journal::history(&open_snapshot(path)?, id, after, limit)?
        }
        (Some("journal"), Some("receipt"), [id]) => {
            journal::receipt(&open_snapshot(path)?, text(id)?)?
        }
        (Some("journal"), Some("check-receipt"), []) => {
            journal::receipt_for_command(&open_snapshot(path)?, &stdin_command()?)?
        }
        (Some("journal"), Some("rename"), [id, managed_name]) => {
            let title = io::read_to_string(io::stdin().lock())?;
            journal::rename_target(
                &open_snapshot(path)?,
                text(id)?,
                text(managed_name)?,
                &title,
            )?;
            serde_json::json!({"title": journal::rename_title(&title).unwrap_or_default()})
        }
        (Some("journal"), Some("retirement-blockers"), []) => {
            journal::retirement_blockers(&open_snapshot(path)?)?
        }
        _ => return Err(USAGE.into()),
    };
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, &result)?;
    writeln!(out)?;
    Ok(())
}

fn main() -> ExitCode {
    if let Err(error) = run() {
        eprintln!("agentc2-host: {error}");
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
