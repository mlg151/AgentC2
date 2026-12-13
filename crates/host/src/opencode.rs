//! Read saved OpenCode conversations from a standalone backup, not a live database.

use std::{collections::HashMap, path::Path};

use rusqlite::types::ValueRef;
use serde_json::{Value, json};

use crate::journal::open_snapshot;

pub fn sessions(path: &Path) -> Result<Value, Box<dyn std::error::Error>> {
    let mut db = open_snapshot(path)?;
    let snapshot = db.transaction()?;
    let mut rows = Vec::new();
    let mut positions = HashMap::new();
    for table in ["session", "session_v2"] {
        let present = snapshot.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_list WHERE schema='main' AND type='table' AND name=?1)",
            [table],
            |row| row.get::<_, bool>(0),
        )?;
        if !present {
            continue;
        }
        // Mirror v1's per-table limit before filtering IDs. A migrated row
        // replaces its legacy counterpart without changing the listing order.
        let mut query = snapshot.prepare(&format!(
            "WITH saved AS (
                SELECT id, substr(title,1,150) AS title, directory, time_updated,
                    CASE WHEN time_updated > 100000000000 THEN time_updated / 1000.0
                         ELSE time_updated END AS seconds
                FROM main.{table} WHERE parent_id IS NULL ORDER BY time_updated DESC LIMIT 400
            )
            SELECT id, title, directory, CASE typeof(time_updated)
                WHEN 'text' THEN time_updated
                WHEN 'integer' THEN strftime('%Y-%m-%dT%H:%M:%SZ', CAST(seconds AS INTEGER), 'unixepoch')
                WHEN 'real' THEN strftime('%Y-%m-%dT%H:%M:%SZ',
                    CAST(seconds AS INTEGER) - (seconds < CAST(seconds AS INTEGER)), 'unixepoch')
            END FROM saved ORDER BY time_updated DESC"
        ))?;
        let mut entries = query.query([])?;
        while let Some(row) = entries.next()? {
            let ValueRef::Text(id) = row.get_ref(0)? else {
                continue;
            };
            let Ok(id) = std::str::from_utf8(id) else {
                continue;
            };
            let Some(suffix) = id.strip_prefix("ses_") else {
                continue;
            };
            if !(1..=96).contains(&suffix.len())
                || !suffix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
            {
                continue;
            }
            let title = row.get::<_, Option<String>>(1)?;
            let entry = json!({
                "key": format!("opencode:{id}"), "id": id, "provider": "opencode",
                "title": title.as_deref().filter(|title| !title.is_empty()).unwrap_or("OpenCode session"),
                "cwd": row.get::<_, Option<String>>(2)?, "updatedAt": row.get::<_, Option<String>>(3)?,
                "state": "saved", "kind": "conversation", "canResume": true, "canAttach": false,
            });
            let position = positions.entry(id.to_owned()).or_insert(rows.len());
            if *position == rows.len() {
                rows.push(entry);
            } else {
                rows[*position] = entry;
            }
        }
    }
    Ok(Value::Array(rows))
}
