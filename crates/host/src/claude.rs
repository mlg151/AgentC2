//! Inventory saved Claude transcripts without contacting the provider.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, BufRead, BufReader, Read},
    path::Path,
};

use serde_json::{Value, json};

use crate::provider_snapshot::{iso_epoch, iso_time, provider_session_id};

pub fn sessions(projects: &Path) -> io::Result<Value> {
    Ok(Value::Array(
        saved_sessions(projects)?.into_values().collect(),
    ))
}

pub fn sessions_with_agents(projects: &Path, input: impl Read) -> io::Result<Value> {
    const LIMIT: usize = 2 * 1024 * 1024;
    let mut bytes = Vec::new();
    input.take(LIMIT as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Claude agents snapshot exceeds 2 MiB",
        ));
    }
    let agents = serde_json::from_slice::<Vec<Value>>(&bytes)?;
    let mut rows = saved_sessions(projects)?;
    for agent in agents {
        let Some(id) = nonempty(&agent["sessionId"]).or_else(|| nonempty(&agent["id"])) else {
            continue;
        };
        if !provider_session_id(id) {
            continue;
        }
        let row = rows.entry(id.to_owned()).or_insert_with(|| {
            let started = &agent["startedAt"];
            // Deployed `normalize_time` returns any string verbatim, including a
            // numeric one, and converts numbers (with millisecond detection).
            let updated = match started {
                Value::String(_) => started.as_str().map(str::to_owned),
                Value::Number(_) => {
                    let mut seconds = started.as_f64().unwrap_or_default();
                    if seconds > 100_000_000_000.0 {
                        seconds /= 1000.0;
                    }
                    iso_epoch(seconds.floor() as i64)
                }
                _ => None,
            };
            json!({
                "key": format!("claude:{id}"), "provider":"claude", "id":id,
                "title": nonempty(&agent["name"]).unwrap_or("Claude agent"),
                "cwd": nonempty(&agent["cwd"]).unwrap_or_default(), "updatedAt": updated,
                "kind":"background", "canResume":true,
            })
        });
        row["state"] = json!(nonempty(&agent["state"]).unwrap_or("live"));
        if let Some(kind) = nonempty(&agent["kind"]) {
            row["kind"] = json!(kind);
        }
        row["agentId"] = json!(agent["id"].as_str());
    }
    Ok(Value::Array(rows.into_values().collect()))
}

fn nonempty(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.is_empty())
}

fn saved_sessions(projects: &Path) -> io::Result<BTreeMap<String, Value>> {
    if !projects.symlink_metadata()?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Expected a Claude projects snapshot directory",
        ));
    }
    let mut rows = BTreeMap::new();
    let mut directories = vec![projects.to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.is_dir() {
                directories.push(entry.path());
                continue;
            }
            let name = entry.file_name();
            let Some(id) = name
                .to_str()
                .and_then(|name| name.strip_suffix(".jsonl"))
                .filter(|id| provider_session_id(id))
            else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            let Ok(modified) = metadata.modified() else {
                continue;
            };
            if rows
                .get(id)
                .is_some_and(|(previous, _)| *previous >= modified)
            {
                continue;
            }
            let (title, cwd) =
                File::open(entry.path()).map_or_else(|_| (None, None), transcript_metadata);
            rows.insert(id.to_owned(), (modified, json!({
                "key": format!("claude:{id}"), "provider":"claude", "id":id,
                "title": title.unwrap_or_else(|| format!("Claude conversation {}", &id[..id.len().min(8)])),
                "cwd": cwd.unwrap_or_default(), "updatedAt": iso_time(modified),
                "state":"saved", "kind":"conversation", "canResume":true,
            })));
        }
    }
    Ok(rows.into_iter().map(|(id, (_, row))| (id, row)).collect())
}

fn transcript_metadata(file: File) -> (Option<String>, Option<String>) {
    // ponytail: cap the prefix at 2 MiB; use a streaming JSON parser if metadata beyond that becomes necessary.
    let mut input = BufReader::new(file).take(2 * 1024 * 1024);
    let mut line = Vec::new();
    let mut title = None;
    let mut cwd = None;
    for _ in 0..250 {
        line.clear();
        if !matches!(input.read_until(b'\n', &mut line), Ok(n) if n > 0)
            || (input.limit() == 0 && !line.ends_with(b"\n"))
        {
            break;
        }
        let Ok(item) = serde_json::from_str::<Value>(&String::from_utf8_lossy(&line)) else {
            continue;
        };
        if cwd.is_none() {
            cwd = item["cwd"]
                .as_str()
                .filter(|cwd| !cwd.is_empty())
                .map(str::to_owned);
        }
        if title.is_none() && item["type"] == "user" {
            let content = &item["message"]["content"];
            let joined;
            let text = if let Some(parts) = content.as_array() {
                joined = parts
                    .iter()
                    .filter(|part| part["type"] == "text")
                    .filter_map(|part| part["text"].as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                &joined
            } else {
                content.as_str().unwrap_or_default()
            };
            let normalized = text
                .split(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
                .filter(|word| !word.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            if !normalized.is_empty() {
                title = Some(normalized.chars().take(120).collect());
            }
        }
        if title.is_some() && cwd.is_some() {
            break;
        }
    }
    (title, cwd)
}
