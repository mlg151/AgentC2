//! Read-only Linux process inventory; a process name never grants control.

use std::{
    collections::{BTreeMap, HashSet},
    io,
    path::Path,
    process::Stdio,
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

use crate::worker::{self, Read};

pub async fn sessions(worker_directory: Option<&Path>) -> io::Result<Value> {
    let worker_pid = if let Some(path) = worker_directory {
        let health = worker::request(path, Read::Health).await?;
        Some(
            health["pid"]
                .as_u64()
                .and_then(|pid| u32::try_from(pid).ok())
                .filter(|&pid| pid != 0)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Invalid worker PID"))?,
        )
    } else {
        None
    };
    timeout(Duration::from_secs(5), async {
        const MAX: u64 = 8 * 1024 * 1024;
        let mut ps = Command::from(agentc2_core::host_process::command("ps"))
            .env("LC_ALL", "C")
            .args(["-ww", "-eo", "pid=,ppid=,comm=,tty="])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let mut output = Vec::new();
        ps.stdout
            .take()
            .expect("piped stdout")
            .take(MAX + 1)
            .read_to_end(&mut output)
            .await?;
        if output.len() as u64 > MAX {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Process listing exceeds 8 MiB",
            ));
        }
        if !ps.wait().await?.success() {
            return Err(io::Error::other("Could not list processes"));
        }
        Ok(classify(&String::from_utf8_lossy(&output), worker_pid))
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Process listing timed out"))?
}

fn classify(output: &str, worker_pid: Option<u32>) -> Value {
    let processes: BTreeMap<_, _> = output
        .lines()
        .filter_map(|line| {
            let (pid, rest) = line.trim().split_once(char::is_whitespace)?;
            let (parent, rest) = rest.trim_start().split_once(char::is_whitespace)?;
            let (command, tty) = rest.trim_start().rsplit_once(char::is_whitespace)?;
            let pid = pid.parse::<u32>().ok().filter(|&id| id > 0)?;
            Some((pid, (parent.parse::<u32>().ok()?, command.trim_end(), tty)))
        })
        .collect();
    let rows = processes
        .iter()
        .filter_map(|(&pid, &(_, command, tty))| {
            // Labels follow the deployed `provider.title()`: exactly these four.
            let (provider, label) = match command {
                "codex" => ("codex", "Codex"),
                "claude" => ("claude", "Claude"),
                "agy" => ("antigravity", "Antigravity"),
                "opencode" | "opencode.exe" => ("opencode", "Opencode"),
                _ => return None,
            };
            // ponytail: walk each provider's ancestry independently; cache ancestry if process fleets grow.
            let mut seen = HashSet::new();
            let mut cursor = pid;
            while seen.insert(cursor) {
                if Some(cursor) == worker_pid {
                    return None;
                }
                let Some(&(parent, command, _)) = processes.get(&cursor) else {
                    break;
                };
                if command.starts_with("tmux") {
                    return None;
                }
                cursor = parent;
            }
            Some(json!({
                "key":format!("process:{pid}"), "provider":provider, "id":pid.to_string(),
                "title":format!("{label} process {pid}"), "cwd":"", "updatedAt":null,
                "state":"live", "kind":"unmanaged", "tty":tty, "canAttach":false, "canResume":false,
            }))
        })
        .collect();
    Value::Array(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excludes_terminal_and_worker_descendants_without_inferring_ownership() {
        let rows = classify(
            "\
            10 1 tmux: server ?\n\
            11 10 bash pts/3\n\
            12 11 claude pts/3\n\
            13 40 agy ?\n\
            20 1 opencode.exe pts/1\n\
            21 1 codex helper ?\n\
            30 31 codex ?\n\
            31 30 sh ?\n\
            40 1 python3 ?\n\
            bad-row\n",
            Some(40),
        );
        let rows = rows.as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0],
            json!({
                "key":"process:20", "provider":"opencode", "id":"20", "title":"Opencode process 20",
                "cwd":"", "updatedAt":null, "state":"live", "kind":"unmanaged", "tty":"pts/1",
                "canAttach":false, "canResume":false,
            })
        );
        assert_eq!(rows[1]["id"], "30");
    }

    #[test]
    fn labels_every_provider_row_like_the_deployed_title_case() {
        // `provider.title()` is the deployed label: "Opencode", not "OpenCode".
        let rows = classify(
            "1 1 codex pts/0\n2 1 claude pts/1\n3 1 agy pts/2\n4 1 opencode pts/3\n",
            None,
        );
        let labels: Vec<_> = rows
            .as_array()
            .unwrap()
            .iter()
            .map(|row| (row["provider"].clone(), row["title"].clone()))
            .collect();
        assert_eq!(
            labels,
            vec![
                (json!("codex"), json!("Codex process 1")),
                (json!("claude"), json!("Claude process 2")),
                (json!("antigravity"), json!("Antigravity process 3")),
                (json!("opencode"), json!("Opencode process 4")),
            ]
        );
    }
}
