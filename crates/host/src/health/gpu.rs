use serde_json::{Value, json};
use std::{ffi::OsStr, io, process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

fn devices(output: &str) -> Vec<Value> {
    const MIB: u64 = 1024 * 1024;
    output
        .lines()
        .take(16)
        .filter_map(|line| {
            let mut columns = line.rsplitn(3, ',').map(str::trim);
            let used: u64 = columns.next()?.parse().ok()?;
            let total: u64 = columns.next()?.parse().ok()?;
            let name = columns.next()?;
            if name.is_empty() || used > total {
                return None;
            }
            Some(json!({"name":name.chars().take(100).collect::<String>(),
            "memoryUsed":used.checked_mul(MIB)?,"memoryTotal":total.checked_mul(MIB)?}))
        })
        .collect()
}

pub(super) async fn sample(executable: &OsStr, deadline: Duration) -> Value {
    const MAX_OUTPUT: u64 = 64 * 1024;
    let child = Command::from(agentc2_core::host_process::command(executable))
        .args([
            "--query-gpu=name,memory.total,memory.used",
            "--format=csv,noheader,nounits",
        ])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn();
    let (status, sampled_at, devices) = match child {
        Err(error) if error.kind() == io::ErrorKind::NotFound => ("unsupported", None, vec![]),
        Err(_) => ("unknown", None, vec![]),
        Ok(mut child) => {
            let read = timeout(deadline, async {
                let mut buffer = Vec::new();
                child
                    .stdout
                    .take()
                    .expect("piped stdout")
                    .take(MAX_OUTPUT + 1)
                    .read_to_end(&mut buffer)
                    .await?;
                if buffer.len() as u64 > MAX_OUTPUT || !child.wait().await?.success() {
                    return Err(super::invalid());
                }
                Ok(devices(
                    std::str::from_utf8(&buffer).map_err(|_| super::invalid())?,
                ))
            })
            .await;
            match read {
                Ok(Ok(devices)) if !devices.is_empty() => {
                    ("reported", super::now_ms().ok(), devices)
                }
                _ => ("unknown", None, vec![]),
            }
        }
    };
    json!({"status":status,"sampledAt":sampled_at,"devices":devices})
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn probes_fixed_arguments_and_handles_bad_rows_oversized_output_and_timeout() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .enable_io()
            .build()
            .unwrap();
        let fixture = tempfile::tempdir().unwrap();
        let command = fixture.path().join("gpu");
        let run =
            |millis| runtime.block_on(sample(command.as_os_str(), Duration::from_millis(millis)));
        assert_eq!(run(500)["status"], "unsupported");
        fs::write(&command, "#!/bin/sh\n[ \"$#\" -eq 2 ] && [ \"$1\" = '--query-gpu=name,memory.total,memory.used' ] && [ \"$2\" = '--format=csv,noheader,nounits' ] || exit 1\nprintf '%s\\n' 'GPU, Test, 32, 4' 'bad, 16, 17' 'bad, 18446744073709551615, 0' 'bad, [N/A], [N/A]'\n").unwrap();
        fs::set_permissions(&command, fs::Permissions::from_mode(0o700)).unwrap();
        let good = run(500);
        assert_eq!(good["status"], "reported");
        assert!(good["sampledAt"].is_number());
        assert_eq!(
            good["devices"],
            json!([{"name":"GPU, Test","memoryTotal":33_554_432,"memoryUsed":4_194_304}])
        );
        assert_eq!(devices(&"GPU, 1, 0\n".repeat(17)).len(), 16);
        fs::write(&command, "#!/bin/sh\nexec /bin/sleep 10\n").unwrap();
        let before = std::time::Instant::now();
        assert_eq!(
            run(50),
            json!({"status":"unknown","sampledAt":null,"devices":[]})
        );
        assert!(before.elapsed() < Duration::from_secs(2));
        fs::write(&command, "#!/bin/sh\nprintf '%65537s' ''\n").unwrap();
        assert_eq!(run(500)["status"], "unknown");
    }
}
