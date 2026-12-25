//! First-run host discovery and read-only prerequisite checks.
//!
//! Discovery only reads SSH configuration. Verification uses BatchMode and
//! StrictHostKeyChecking for SSH, and never starts a provider or session.

use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process::Stdio,
    thread,
    time::Duration,
};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt};

pub const MAX_CHECK_HOSTS: usize = 30;
const MAX_INCLUDE_FILES: usize = 32;
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
const MAX_OUTPUT_BYTES: u64 = 1024 * 1024;
const PROBE: &str = r#"printf 'probe=1\n'
if command -v tmux >/dev/null 2>&1; then
  if tmux -V >/dev/null 2>&1; then
    printf 'tmux=ok\n'
    printf 'tmux_version=%s\n' "$(tmux -V 2>/dev/null)"
  else
    printf 'tmux=error\n'
  fi
else
  printf 'tmux=missing\n'
fi
if command -v python3 >/dev/null 2>&1; then
  python3 -c 'import sys; print("python=" + ".".join(str(item) for item in sys.version_info[:3]))' 2>&1 || printf 'python=error\n'
else
  printf 'python=missing\n'
fi
for cli in codex claude claude3 agy opencode; do
  if cli_path=$(command -v "$cli" 2>/dev/null); then
    printf 'cli_%s=%s\n' "$cli" "$cli_path"
  else
    printf 'cli_%s=missing\n' "$cli"
  fi
done
exit 0"#;

const PROVIDERS: &[(&str, &[&str])] = &[
    ("codex", &["codex"]),
    ("claude", &["claude", "claude3"]),
    ("antigravity", &["agy"]),
    ("opencode", &["opencode"]),
];

fn ssh_kind() -> String {
    "ssh".into()
}
fn enabled_default() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OnboardingHost {
    pub id: String,
    #[serde(default = "ssh_kind")]
    pub kind: String,
    pub name: String,
    pub target: String,
    pub port: u16,
    #[serde(default = "enabled_default")]
    pub enabled: bool,
    #[serde(default)]
    pub auto_forward: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OnboardingDiscovery {
    pub hosts: Vec<OnboardingHost>,
    pub local: OnboardingHost,
    pub omitted: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeStatus {
    pub status: String,
    #[serde(default)]
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PythonStatus {
    pub status: String,
    pub version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderStatus {
    pub id: String,
    pub commands: Vec<String>,
    pub status: String,
    pub path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OnboardingReport {
    pub host: OnboardingHost,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub tmux: ProbeStatus,
    pub python: PythonStatus,
    pub providers: Vec<ProviderStatus>,
}

pub fn local_host() -> OnboardingHost {
    OnboardingHost {
        id: "local".into(),
        kind: "local".into(),
        name: "This computer".into(),
        target: "localhost".into(),
        port: 22,
        enabled: true,
        auto_forward: false,
    }
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 80
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn words(line: &str) -> Option<Vec<String>> {
    let mut result = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut escaped = false;
    for character in line.chars() {
        if escaped {
            word.push(character);
            escaped = false;
            continue;
        }
        if character == '\\' && quote != Some('\'') {
            escaped = true;
            continue;
        }
        if let Some(delimiter) = quote {
            if character == delimiter {
                quote = None;
            } else {
                word.push(character);
            }
            continue;
        }
        if matches!(character, '\'' | '"') {
            quote = Some(character);
            continue;
        }
        if character == '#' && word.is_empty() {
            break;
        }
        if character.is_whitespace() {
            if !word.is_empty() {
                result.push(std::mem::take(&mut word));
            }
        } else {
            word.push(character);
        }
    }
    if escaped || quote.is_some() {
        return None;
    }
    if !word.is_empty() {
        result.push(word);
    }
    Some(result)
}

#[derive(Debug, Clone, Default)]
struct RawHost {
    alias: String,
    hostname: Option<String>,
    user: Option<String>,
    port: Option<String>,
}

fn parse_ssh_config(source: &str) -> (Vec<RawHost>, Vec<String>) {
    let mut hosts: HashMap<String, RawHost> = HashMap::new();
    let mut order = Vec::new();
    let mut includes = Vec::new();
    let mut current: Vec<String> = Vec::new();
    for line in source.lines() {
        let Some(fields) = words(line) else {
            continue;
        };
        let Some(key) = fields.first().map(|key| key.to_ascii_lowercase()) else {
            continue;
        };
        match key.as_str() {
            "host" => {
                current = fields[1..]
                    .iter()
                    .filter(|alias| crate::terminal::valid_ssh_target(alias, 22))
                    .cloned()
                    .collect();
            }
            "match" => current.clear(),
            "include" => includes.extend(fields[1..].iter().cloned()),
            "hostname" | "user" | "port" if !current.is_empty() => {
                let value = fields[1..].join(" ");
                if value.is_empty() {
                    continue;
                }
                for alias in &current {
                    if !hosts.contains_key(alias) {
                        order.push(alias.clone());
                        hosts.insert(
                            alias.clone(),
                            RawHost {
                                alias: alias.clone(),
                                hostname: Some(alias.clone()),
                                ..RawHost::default()
                            },
                        );
                    }
                    let host = hosts.get_mut(alias).expect("host aliases are inserted");
                    match key.as_str() {
                        "hostname"
                            if host.hostname.is_none()
                                || host.hostname.as_deref() == Some(alias.as_str()) =>
                        {
                            host.hostname = Some(value.clone());
                        }
                        "user" if host.user.is_none() => host.user = Some(value.clone()),
                        "port" if host.port.is_none() => host.port = Some(value.clone()),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    (
        order
            .into_iter()
            .filter_map(|alias| hosts.remove(&alias))
            .collect(),
        includes,
    )
}

fn parse_ssh_g(source: &str) -> HashMap<String, String> {
    let mut result = HashMap::new();
    for line in source.lines() {
        let Some((key, value)) = line.split_once(' ') else {
            continue;
        };
        if matches!(key, "hostname" | "user" | "port") && !result.contains_key(key) {
            result.insert(key.into(), value.trim().into());
        }
    }
    result
}

fn include_path(value: &str, file: &Path, home: &Path) -> Option<PathBuf> {
    if let Some(rest) = value.strip_prefix("~/") {
        return Some(home.join(rest));
    }
    if value.starts_with('~') {
        return None;
    }
    let path = PathBuf::from(value);
    Some(if path.is_absolute() {
        path
    } else {
        file.parent().unwrap_or(Path::new(".")).join(path)
    })
}

fn wildcard_match(pattern: &str, value: &str) -> bool {
    let pattern = pattern.as_bytes();
    let value = value.as_bytes();
    let (mut p, mut v, mut star, mut retry) = (0, 0, None, 0);
    while v < value.len() {
        if p < pattern.len() && (pattern[p] == b'?' || pattern[p] == value[v]) {
            p += 1;
            v += 1;
        } else if p < pattern.len() && pattern[p] == b'*' {
            star = Some(p);
            p += 1;
            retry = v;
        } else if let Some(star_index) = star {
            p = star_index + 1;
            retry += 1;
            v = retry;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}

fn include_matches(value: &str, file: &Path, home: &Path) -> Vec<PathBuf> {
    let Some(included) = include_path(value, file, home) else {
        return Vec::new();
    };
    let name = included
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    if !name.contains(['*', '?', '[']) {
        return vec![included];
    }
    let Some(parent) = included.parent() else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut matches: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|candidate| wildcard_match(name, candidate))
        })
        .collect();
    matches.sort();
    matches
}

fn read_configs(
    file: &Path,
    home: &Path,
    seen: &mut HashSet<PathBuf>,
    found: &mut Vec<RawHost>,
) -> Result<(), String> {
    let normalized = fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    if seen.contains(&normalized) || seen.len() >= MAX_INCLUDE_FILES {
        return Ok(());
    }
    seen.insert(normalized.clone());
    let source = match read_config(&normalized) {
        Ok(source) => source,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "Could not read SSH config {}: {error}",
                normalized.display()
            ));
        }
    };
    let (mut hosts, includes) = parse_ssh_config(&source);
    found.append(&mut hosts);
    for include in includes {
        for included in include_matches(&include, &normalized, home) {
            read_configs(&included, home, seen, found)?;
        }
    }
    Ok(())
}

fn read_config(path: &Path) -> io::Result<String> {
    #[cfg(unix)]
    let file = {
        use rustix::fs::{Mode, OFlags, open};
        fs::File::from(open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?)
    };
    #[cfg(not(unix))]
    let file = fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::other("SSH config is not a regular file"));
    }
    let too_large = || io::Error::other("SSH config exceeds the size limit");
    if metadata.len() > MAX_CONFIG_BYTES {
        return Err(too_large());
    }
    let mut source = String::new();
    file.take(MAX_CONFIG_BYTES + 1)
        .read_to_string(&mut source)?;
    if source.len() as u64 > MAX_CONFIG_BYTES {
        return Err(too_large());
    }
    Ok(source)
}

fn ssh_binary() -> PathBuf {
    std::env::var_os("AGENTC2_SSH_BINARY")
        .map(PathBuf::from)
        .unwrap_or_else(crate::terminal::ssh_binary)
}

async fn capture_output(stream: impl AsyncRead + Unpin) -> io::Result<Vec<u8>> {
    let mut output = Vec::new();
    stream
        .take(MAX_OUTPUT_BYTES + 1)
        .read_to_end(&mut output)
        .await?;
    if output.len() as u64 > MAX_OUTPUT_BYTES {
        return Err(io::Error::other("Command output exceeds the size limit"));
    }
    Ok(output)
}

fn execute(binary: impl AsRef<OsStr>, args: &[String]) -> Result<String, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    runtime.block_on(async {
        let mut child = tokio::process::Command::from(crate::host_process::command(binary))
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| error.to_string())?;
        let stdout = child.stdout.take().ok_or("Could not open command output")?;
        let stderr = child
            .stderr
            .take()
            .ok_or("Could not open command diagnostics")?;
        let result = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::try_join!(child.wait(), capture_output(stdout), capture_output(stderr))
        })
        .await;
        match result {
            Ok(Ok((status, stdout, stderr))) => {
                if status.success() {
                    Ok(String::from_utf8_lossy(&stdout).into_owned())
                } else {
                    Err(String::from_utf8_lossy(&stderr)
                        .trim()
                        .chars()
                        .take(500)
                        .collect())
                }
            }
            failure => {
                let _ = child.kill().await;
                Err(match failure {
                    Ok(Err(error)) => error.to_string(),
                    _ => "Command timed out".into(),
                })
            }
        }
    })
}

fn discover_with_ssh(home: &Path, binary: &Path) -> Result<OnboardingDiscovery, String> {
    let mut found = Vec::new();
    read_configs(
        &home.join(".ssh/config"),
        home,
        &mut HashSet::new(),
        &mut found,
    )?;
    let mut seen = HashSet::new();
    let discovered: Vec<RawHost> = found
        .into_iter()
        .filter(|host| seen.insert(host.alias.clone()))
        .collect();
    let mut hosts = Vec::new();
    for host in discovered.iter().take(MAX_CHECK_HOSTS - 1) {
        let resolved = execute(binary, &["-G".into(), "--".into(), host.alias.clone()])
            .map(|output| parse_ssh_g(&output))
            .unwrap_or_default();
        let port = resolved
            .get("port")
            .or(host.port.as_ref())
            .and_then(|port| port.parse::<u16>().ok())
            .filter(|port| *port != 0)
            .unwrap_or(22);
        let hostname = resolved
            .get("hostname")
            .or(host.hostname.as_ref())
            .cloned()
            .unwrap_or_else(|| host.alias.clone());
        let id = format!(
            "ssh-{}",
            host.alias
                .chars()
                .map(|character| {
                    if character.is_ascii_alphanumeric() || matches!(character, '_' | '-') {
                        character
                    } else {
                        '-'
                    }
                })
                .collect::<String>()
        );
        hosts.push(OnboardingHost {
            id,
            kind: "ssh".into(),
            name: if hostname == host.alias {
                host.alias.clone()
            } else {
                format!("{} ({hostname})", host.alias)
            },
            target: host.alias.clone(),
            port,
            enabled: true,
            auto_forward: false,
        });
    }
    Ok(OnboardingDiscovery {
        omitted: discovered.len().saturating_sub(hosts.len()),
        hosts,
        local: local_host(),
    })
}

pub fn discover_ssh_hosts(home: &Path) -> Result<OnboardingDiscovery, String> {
    discover_with_ssh(home, &ssh_binary())
}

fn unknown_report(host: OnboardingHost, error: String) -> OnboardingReport {
    OnboardingReport {
        host,
        error: Some(error),
        tmux: ProbeStatus {
            status: "unknown".into(),
            detail: String::new(),
        },
        python: PythonStatus {
            status: "unknown".into(),
            version: None,
        },
        providers: PROVIDERS
            .iter()
            .map(|(id, commands)| ProviderStatus {
                id: (*id).into(),
                commands: commands.iter().map(|command| (*command).into()).collect(),
                status: "unknown".into(),
                path: None,
            })
            .collect(),
    }
}

fn parse_probe(host: OnboardingHost, output: &str) -> Result<OnboardingReport, String> {
    let values: HashMap<String, String> = output
        .lines()
        .filter_map(|line| {
            line.split_once('=')
                .map(|(key, value)| (key.into(), value.into()))
        })
        .collect();
    if values.get("probe").map(String::as_str) != Some("1") {
        return Err("Prerequisite probe returned an invalid response".into());
    }
    let version = values.get("python").cloned().unwrap_or_default();
    let python_status = match version.as_str() {
        "missing" => "missing",
        "error" => "error",
        _ => {
            let mut parts = version.split('.');
            let major = parts.next().and_then(|part| part.parse::<u32>().ok());
            let minor = parts.next().and_then(|part| part.parse::<u32>().ok());
            match (major, minor) {
                (Some(major), Some(minor)) if major > 3 || major == 3 && minor >= 10 => "ok",
                (Some(_), Some(_)) => "unsupported",
                _ => "error",
            }
        }
    };
    let providers = PROVIDERS
        .iter()
        .map(|(id, commands)| {
            let found = commands.iter().find_map(|command| {
                values
                    .get(&format!("cli_{command}"))
                    .filter(|path| !path.is_empty() && path.as_str() != "missing")
                    .map(|path| ((*command).to_string(), path.clone()))
            });
            ProviderStatus {
                id: (*id).into(),
                commands: commands.iter().map(|command| (*command).into()).collect(),
                status: if found.is_some() {
                    "present"
                } else {
                    "missing"
                }
                .into(),
                path: found.map(|(_, path)| path),
            }
        })
        .collect();
    Ok(OnboardingReport {
        host,
        error: None,
        tmux: ProbeStatus {
            status: values
                .get("tmux")
                .cloned()
                .unwrap_or_else(|| "unknown".into()),
            detail: values.get("tmux_version").cloned().unwrap_or_default(),
        },
        python: PythonStatus {
            status: python_status.into(),
            version: (!version.is_empty()).then_some(version),
        },
        providers,
    })
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn valid_hosts(input: &[OnboardingHost]) -> Result<Vec<OnboardingHost>, String> {
    if input.is_empty() || input.len() > MAX_CHECK_HOSTS {
        return Err("Select between 1 and 30 hosts to check".into());
    }
    let mut hosts = input.to_vec();
    for host in &mut hosts {
        if !valid_id(&host.id) {
            return Err("Invalid onboarding host".into());
        }
        match host.kind.as_str() {
            "local" => {
                host.target = "localhost".into();
                host.port = 22;
            }
            "ssh" => {
                if !crate::terminal::valid_ssh_target(&host.target, host.port) {
                    return Err("Invalid SSH target or port".into());
                }
            }
            _ => return Err("Invalid onboarding host kind".into()),
        }
    }
    Ok(hosts)
}

fn ssh_verification_args(host: &OnboardingHost) -> Vec<String> {
    let mut args: Vec<_> = [
        "-T",
        "-a",
        "-x",
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=10",
        "-o",
        "StrictHostKeyChecking=yes",
        "-o",
        "ControlPath=none",
        "-o",
        "ClearAllForwardings=yes",
        "-p",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    args.extend([
        host.port.to_string(),
        "--".into(),
        host.target.clone(),
        format!("sh -c {}", shell_quote(PROBE)),
    ]);
    args
}

fn verify_host(host: OnboardingHost) -> OnboardingReport {
    let result = if host.kind == "local" {
        #[cfg(windows)]
        let execution = (
            crate::terminal::windows_system32().join("wsl.exe"),
            vec!["--exec".into(), "sh".into(), "-c".into(), PROBE.into()],
        );
        #[cfg(not(windows))]
        let execution = ("sh".to_string(), vec!["-c".into(), PROBE.into()]);
        execute(&execution.0, &execution.1)
    } else {
        execute(ssh_binary(), &ssh_verification_args(&host))
    };
    match result {
        Ok(output) => parse_probe(host.clone(), &output)
            .unwrap_or_else(|error| unknown_report(host.clone(), error)),
        Err(error) => unknown_report(host.clone(), error),
    }
}

pub fn verify_onboarding(input: &[OnboardingHost]) -> Result<Vec<OnboardingReport>, String> {
    let hosts = valid_hosts(input)?;
    Ok(thread::scope(|scope| {
        let handles = hosts
            .iter()
            .cloned()
            .map(|host| {
                let probe_host = host.clone();
                let handle = scope.spawn(move || verify_host(probe_host));
                (host, handle)
            })
            .collect::<Vec<_>>();
        handles
            .into_iter()
            .map(|(host, handle)| {
                handle
                    .join()
                    .unwrap_or_else(|_| unknown_report(host, "Onboarding probe failed".into()))
            })
            .collect()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_exact_aliases_and_probe_statuses() {
        let (hosts, includes) = parse_ssh_config(
            "Host alpha\n HostName first.example\n Host alpha\n HostName second.example\n Port 2222\nHost wildcard-*\n HostName ignored\nHost valid\n HostName\nInclude extra.conf\n",
        );
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].hostname.as_deref(), Some("first.example"));
        assert_eq!(hosts[0].port.as_deref(), Some("2222"));
        assert_eq!(includes, ["extra.conf"]);
        let host = OnboardingHost {
            id: "ssh-alpha".into(),
            kind: "ssh".into(),
            name: "Alpha".into(),
            target: "alpha".into(),
            port: 2222,
            enabled: true,
            auto_forward: false,
        };
        let report = parse_probe(
            host,
            "probe=1\ntmux=ok\ntmux_version=tmux 3.4\npython=3.10.12\ncli_codex=/usr/bin/codex\ncli_claude=missing\ncli_claude3=/opt/claude3\ncli_agy=missing\ncli_opencode=missing\n",
        )
        .unwrap();
        assert_eq!(report.python.status, "ok");
        assert_eq!(report.providers[1].path.as_deref(), Some("/opt/claude3"));
        assert!(parse_probe(local_host(), "not-a-probe").is_err());
    }

    #[cfg(not(windows))]
    #[test]
    fn local_verification_returns_a_read_only_report() {
        let reports = verify_onboarding(&[local_host()]).unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].host.id, "local");
        assert!(reports[0].error.is_none(), "{:?}", reports[0].error);
        assert!(!reports[0].tmux.status.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn verification_drains_both_pipes_and_caps_child_output() {
        let capture = |script: &str| execute("/bin/sh", &["-c".into(), script.into()]);
        let output = capture("head -c 100000 /dev/zero >&2; head -c 100000 /dev/zero").unwrap();
        assert_eq!(output.len(), 100_000);
        let error = capture("head -c 1100000 /dev/zero").unwrap_err();
        assert!(error.contains("output exceeds"), "{error}");
    }

    #[test]
    fn discovery_refuses_to_read_oversized_config_files() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("config");
        fs::write(&file, "# configuration\n".repeat(100_000)).unwrap();
        let error = read_configs(
            &file,
            directory.path(),
            &mut HashSet::new(),
            &mut Vec::new(),
        )
        .unwrap_err();
        assert!(error.contains("exceeds"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn discovery_uses_ssh_fallbacks_and_the_host_cap() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let home = directory.path();
        fs::create_dir_all(home.join(".ssh")).unwrap();
        let config = (0..30)
            .map(|index| format!("Host alias-{index}\n HostName raw-{index}.example\n Port 2222\n"))
            .collect::<String>();
        fs::write(home.join(".ssh/config"), config).unwrap();
        let ssh = home.join("fake-ssh");
        fs::write(
            &ssh,
            "#!/bin/sh\n[ \"$1 $2\" = '-G --' ] || exit 1\nif [ \"$3\" = alias-0 ]; then exit 1; fi\nprintf 'hostname %s.example\\nport 22\\n' \"$3\"\n",
        )
        .unwrap();
        let mut permissions = fs::metadata(&ssh).unwrap().permissions();
        permissions.set_mode(0o700);
        fs::set_permissions(&ssh, permissions).unwrap();

        let discovery = discover_with_ssh(home, &ssh).unwrap();
        assert_eq!(discovery.hosts.len(), 29);
        assert_eq!(discovery.omitted, 1);
        assert_eq!(discovery.hosts[0].target, "alias-0");
        assert_eq!(discovery.hosts[0].port, 2222);
        assert_eq!(discovery.hosts[0].name, "alias-0 (raw-0.example)");
        assert_eq!(discovery.hosts[28].port, 22);
    }

    #[test]
    fn ssh_verification_uses_an_isolated_noninteractive_route() {
        let mut host = local_host();
        host.kind = "ssh".into();
        host.target = "fixture".into();
        host.port = 2222;
        let args = ssh_verification_args(&host);
        assert!(args.starts_with(&["-T", "-a", "-x"].map(str::to_owned)));
        let target = args.iter().position(|argument| argument == "--").unwrap();
        for option in [
            "BatchMode=yes",
            "StrictHostKeyChecking=yes",
            "ControlPath=none",
            "ClearAllForwardings=yes",
        ] {
            assert!(args[..target].windows(2).any(|pair| pair == ["-o", option]));
        }
        assert_eq!(
            &args[target - 2..=target + 1],
            ["-p", "2222", "--", "fixture"]
        );
    }

    #[test]
    fn includes_are_bounded_and_hosts_are_validated() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path();
        fs::create_dir_all(home.join(".ssh/config.d")).unwrap();
        fs::write(
            home.join(".ssh/config"),
            "Host alpha\n HostName alpha.example\nInclude config.d/*.conf\n",
        )
        .unwrap();
        fs::write(
            home.join(".ssh/config.d/beta.conf"),
            "Host beta\n HostName beta.example\n",
        )
        .unwrap();
        let mut found = Vec::new();
        read_configs(
            &home.join(".ssh/config"),
            home,
            &mut HashSet::new(),
            &mut found,
        )
        .unwrap();
        assert_eq!(found.len(), 2);
        assert!(valid_hosts(&[local_host()]).is_ok());
        let mut local = local_host();
        local.target = "ignored".into();
        local.port = 1;
        let normalized = valid_hosts(&[local]).unwrap();
        assert_eq!(normalized[0].target, "localhost");
        assert_eq!(normalized[0].port, 22);
        assert!(valid_hosts(&[]).is_err());
        let mut invalid = local_host();
        invalid.kind = "ssh".into();
        invalid.target = "bad target".into();
        assert!(valid_hosts(&[invalid]).is_err());
    }
}
