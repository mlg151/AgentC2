//! Inventory Antigravity conversation files without opening provider databases.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read},
    path::Path,
};

use serde_json::{Value, json};

use crate::provider_snapshot::{iso_time, provider_session_id};

pub fn sessions(root: &Path) -> io::Result<Value> {
    if !root.symlink_metadata()?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Expected an Antigravity snapshot directory",
        ));
    }
    let mut rows = BTreeMap::new();
    for (layout, suffix) in [("antigravity-cli", ".db"), ("antigravity", ".pb")] {
        let layout = root.join(layout);
        let conversations = layout.join("conversations");
        if ![layout, conversations.clone()].iter().all(|path| {
            path.symlink_metadata()
                .is_ok_and(|metadata| metadata.is_dir())
        }) {
            continue;
        }
        for entry in fs::read_dir(conversations)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(id) = name.to_str().and_then(|name| name.strip_suffix(suffix)) else {
                continue;
            };
            if !provider_session_id(id) || rows.contains_key(id) {
                continue;
            }
            // symlink_metadata via DirEntry::metadata: do not follow a linked conversation.
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            if suffix == ".db" {
                let mut header = [0; 16];
                if File::open(entry.path())
                    .and_then(|mut file| file.read_exact(&mut header))
                    .is_err()
                    || &header != b"SQLite format 3\0"
                {
                    continue;
                }
            }
            let Ok(modified) = metadata.modified() else {
                continue;
            };
            rows.insert(id.to_owned(), json!({
                "key": format!("antigravity:{id}"), "provider":"antigravity", "id":id,
                "title": format!("Antigravity conversation {}", &id[..id.len().min(8)]),
                "cwd":"", "updatedAt": iso_time(modified), "state":"saved", "kind":"conversation", "canResume":true,
            }));
        }
    }
    Ok(Value::Array(rows.into_values().collect()))
}
