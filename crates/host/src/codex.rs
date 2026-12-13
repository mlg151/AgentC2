//! Inspect saved Codex conversations without opening the live provider database.

use std::path::Path;

use serde_json::{Value, json};

use crate::journal::open_snapshot;

pub fn sessions(path: &Path, offset: i64, limit: i64) -> Result<Value, Box<dyn std::error::Error>> {
    if offset < 0 || !(1..=400).contains(&limit) {
        return Err("Invalid Codex inventory offset or page size (1–400)".into());
    }
    let mut db = open_snapshot(path)?;
    let snapshot = db.transaction()?;
    let present = snapshot.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_list WHERE schema='main' AND type='table' AND name='threads')",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    if !present {
        return Err("Codex snapshot does not contain the threads table".into());
    }
    let mut query = snapshot.prepare(
        "SELECT id, title, cwd, COALESCE(archived,0), strftime('%Y-%m-%dT%H:%M:%SZ',
                COALESCE(updated_at_ms,0) / 1000 - COALESCE(updated_at_ms % 1000 < 0,0),
                'unixepoch')
         FROM main.threads ORDER BY updated_at_ms DESC, id LIMIT ?1 OFFSET ?2",
    )?;
    let rows = query.query_map([limit, offset], |row| {
        let id: String = row.get(0)?;
        let title: Option<String> = row.get(1)?;
        let title = title
            .as_deref()
            .filter(|title| !title.is_empty())
            .unwrap_or("Codex conversation");
        let title: String = title.chars().take(120).collect();
        let archived: bool = row.get(3)?;
        Ok(json!({
            "key": format!("codex:{id}"), "provider": "codex", "id": id,
            "title": title, "cwd": row.get::<_, Option<String>>(2)?.unwrap_or_default(),
            "updatedAt": row.get::<_, Option<String>>(4)?,
            "state": if archived { "archived" } else { "saved" },
            "kind": "conversation", "canResume": true,
        }))
    })?;
    Ok(Value::Array(rows.collect::<Result<_, _>>()?))
}
