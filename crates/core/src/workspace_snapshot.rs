//! Local, read-only projection of deployed `workspace.json`. Cached units
//! are historical summaries, never a source of live routes or permissions.

use std::{
    collections::{BTreeMap, HashSet},
    fs::File,
    io::{self, Read, Write},
    path::Path,
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};

pub(crate) const MAX_WORKSPACE_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceSnapshot {
    pub tabs: Vec<String>,
    pub selected_key: Option<String>,
    pub split_key: Option<String>,
    pub metadata: BTreeMap<String, Metadata>,
    pub hosts: Vec<HostSummary>,
    /// The deployed settings section verbatim, so a writable desktop UI can
    /// edit and save it back through the store. The phone never sees this;
    /// its bootstrap is the separate phone-safe projection.
    pub settings: Value,
    /// The situation room verbatim, for layout saves that must not lose it.
    pub situation: Value,
    /// The metadata map verbatim (including notes and any future fields),
    /// for layout saves that must not lose what the typed view drops.
    pub metadata_raw: Value,
}

#[derive(Deserialize, Serialize)]
pub struct Metadata {
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub project: String,
}

#[derive(Serialize)]
pub struct HostSummary {
    pub id: String,
    pub name: String,
    pub stale: bool,
    pub units: Vec<CachedUnit>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedUnit {
    pub key: String,
    pub id: String,
    pub provider: String,
    pub kind: String,
    pub title: String,
    pub state: String,
    pub updated_at: Option<String>,
    #[serde(
        default = "default_terminal_transport",
        skip_serializing_if = "is_terminal_transport"
    )]
    pub transport: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_session_id: Option<String>,
}

fn default_terminal_transport() -> String {
    "terminal".to_string()
}

fn is_terminal_transport(transport: &String) -> bool {
    transport == "terminal"
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Saved {
    settings: Settings,
    workspace: Layout,
    #[serde(default)]
    cached_units: BTreeMap<String, Vec<CachedUnit>>,
    #[serde(default)]
    deleted_sessions: Vec<String>,
}

#[derive(Deserialize)]
struct Settings {
    hosts: Vec<SavedHost>,
}

#[derive(Deserialize)]
struct SavedHost {
    id: String,
    name: String,
    enabled: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Layout {
    tabs: Vec<String>,
    selected_key: Option<String>,
    split_key: Option<String>,
    metadata: BTreeMap<String, Metadata>,
    situation: Option<BTreeMap<String, Value>>,
}

impl WorkspaceSnapshot {
    pub fn load(file: &Path) -> io::Result<Self> {
        Self::parse(&read_workspace(file)?)
    }

    pub fn parse(bytes: &[u8]) -> io::Result<Self> {
        Self::parse_with_limit(bytes, MAX_WORKSPACE_BYTES)
    }

    /// Parse with an explicit size ceiling: the writable store serves workspaces
    /// the read-only projection's 64 MiB preview cap would reject, while the
    /// deployed model limits (tabs, metadata, hosts) still apply.
    pub fn parse_with_limit(bytes: &[u8], limit: u64) -> io::Result<Self> {
        if bytes.len() as u64 > limit {
            return Err(invalid());
        }
        // One parse for the typed view, one verbatim pass for the raw
        // sections the writable UI round-trips (settings, situation,
        // metadata). Both passes reject the same malformed input.
        let verbatim: Value = serde_json::from_slice(bytes).map_err(|_| invalid())?;
        let Saved {
            settings,
            mut workspace,
            mut cached_units,
            deleted_sessions,
        } = serde_json::from_value(verbatim.clone()).map_err(|_| invalid())?;
        if settings.hosts.is_empty()
            || settings.hosts.len() > 30
            || cached_units.len() > 30
            || workspace.tabs.len() > 40
            || workspace.metadata.len() > 10_000
            || deleted_sessions.len() > 10_000
        {
            return Err(invalid());
        }
        let mut ids = HashSet::new();
        if !settings.hosts.iter().any(|host| host.enabled)
            || settings.hosts.iter().any(|host| {
                !valid_id(&host.id, 80)
                    || !ids.insert(host.id.as_str())
                    || !valid_text(&host.name, 100)
            })
        {
            return Err(invalid());
        }
        for (host, units) in &cached_units {
            let mut keys = HashSet::new();
            if !valid_id(host, 80)
                || units.len() > 200
                || units
                    .iter()
                    .any(|unit| !valid_unit(host, unit) || !keys.insert(unit.key.as_str()))
            {
                return Err(invalid());
            }
        }
        if workspace
            .tabs
            .iter()
            .chain(&deleted_sessions)
            .any(|key| !valid_text(key, 300))
            || workspace
                .metadata
                .iter()
                .any(|(key, entry)| !valid_text(key, 300) || !valid_text(&entry.project, 100))
        {
            return Err(invalid());
        }
        let deleted: HashSet<_> = deleted_sessions.iter().map(String::as_str).collect();
        let mut seen = HashSet::new();
        workspace
            .tabs
            .retain(|key| !deleted.contains(key.as_str()) && seen.insert(key.clone()));
        workspace
            .metadata
            .retain(|key, _| !deleted.contains(key.as_str()));
        let (selected_key, split_key) = workspace.focus()?;
        let hosts = settings
            .hosts
            .into_iter()
            .filter(|host| host.enabled)
            .map(|host| {
                let mut units = cached_units.remove(&host.id).unwrap_or_default();
                units.retain(|unit| !deleted.contains(unit.key.as_str()));
                HostSummary {
                    id: host.id,
                    name: host.name,
                    stale: true,
                    units,
                }
            })
            .collect();
        let workspace_section = verbatim
            .get("workspace")
            .filter(|workspace| workspace.is_object())
            .cloned()
            .unwrap_or_else(|| Value::Object(Default::default()));
        Ok(Self {
            tabs: workspace.tabs,
            selected_key,
            split_key,
            metadata: workspace.metadata,
            hosts,
            settings: verbatim.get("settings").cloned().unwrap_or(Value::Null),
            situation: workspace_section
                .get("situation")
                .cloned()
                .unwrap_or(Value::Null),
            metadata_raw: workspace_section
                .get("metadata")
                .cloned()
                .unwrap_or(Value::Null),
        })
    }
}

pub fn read_workspace(path: &Path) -> io::Result<Vec<u8>> {
    read_workspace_with_limit(path, MAX_WORKSPACE_BYTES)
}

/// Read a workspace file with an explicit size ceiling. A file larger than
/// `limit` fails with a distinct "exceeds" error so callers can tell an
/// oversized (but otherwise valid) input from corruption before offering any
/// recovery path.
pub fn read_workspace_with_limit(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    if !path.metadata()?.is_file() {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    File::open(path)?.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Deployed workspace exceeds the supported size limit",
        ));
    }
    Ok(bytes)
}

/// Export a new v1 workspace with one pin changed. Never overwrite an existing
/// file or grant live permissions to any cached session.
pub fn export_pin(source: &Path, destination: &Path, key: &str, pinned: bool) -> io::Result<()> {
    export_pin_from_bytes(&read_workspace(source)?, destination, key, pinned)
}

pub fn export_pin_from_bytes(
    bytes: &[u8],
    destination: &Path,
    key: &str,
    pinned: bool,
) -> io::Result<()> {
    export_metadata_field(bytes, destination, key, "pinned", &pinned)
}

/// Export one v1 project assignment. An empty string clears the assignment.
pub fn export_project(
    source: &Path,
    destination: &Path,
    key: &str,
    project: &str,
) -> io::Result<()> {
    export_project_from_bytes(&read_workspace(source)?, destination, key, project)
}

pub fn export_project_from_bytes(
    bytes: &[u8],
    destination: &Path,
    key: &str,
    project: &str,
) -> io::Result<()> {
    if !valid_text(project, 100) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Project must be at most 100 UTF-16 units and contain no NUL",
        ));
    }
    export_metadata_field(bytes, destination, key, "project", &project)
}

/// Read notes from a bounded UTF-8 stream rather than exposing them in argv.
pub fn export_notes(
    source: &Path,
    destination: &Path,
    key: &str,
    input: impl Read,
) -> io::Result<()> {
    // The stream cap is a byte ceiling, so it must fit the widest UTF-8 encoding
    // for 20,000 UTF-16 units: four bytes per astral character.
    const MAX_BYTES: u64 = 20_000 * 4;
    let mut notes = String::new();
    input.take(MAX_BYTES + 1).read_to_string(&mut notes)?;
    export_notes_from_bytes(&read_workspace(source)?, destination, key, &notes)
}

pub fn export_notes_from_bytes(
    bytes: &[u8],
    destination: &Path,
    key: &str,
    notes: &str,
) -> io::Result<()> {
    if !valid_text(notes, 20_000) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Notes must be at most 20,000 UTF-16 units and contain no NUL",
        ));
    }
    export_metadata_field(bytes, destination, key, "notes", &notes)
}

fn export_metadata_field(
    bytes: &[u8],
    destination: &Path,
    key: &str,
    field: &str,
    value: &impl Serialize,
) -> io::Result<()> {
    let snapshot = WorkspaceSnapshot::parse(bytes)?;
    if !snapshot
        .hosts
        .iter()
        .flat_map(|host| &host.units)
        .any(|unit| unit.key == key)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Session is not in the enabled cached roster",
        ));
    }
    // Raw fields retain unknown settings and number literals outside the one edited field.
    type Fields = BTreeMap<String, Box<RawValue>>;
    let mut root: Fields = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    let mut workspace: Fields =
        serde_json::from_str(root["workspace"].get()).map_err(|_| invalid())?;
    let mut metadata: Fields =
        serde_json::from_str(workspace["metadata"].get()).map_err(|_| invalid())?;
    let mut entry: Fields = if let Some(entry) = metadata.get(key) {
        serde_json::from_str(entry.get()).map_err(|_| invalid())?
    } else {
        if metadata.len() >= 10_000 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Session metadata limit reached",
            ));
        }
        serde_json::from_str(r#"{"pinned":false,"project":"","notes":""}"#)
            .map_err(|_| invalid())?
    };
    use serde_json::value::to_raw_value;
    entry.insert(field.into(), to_raw_value(value)?);
    metadata.insert(key.into(), to_raw_value(&entry)?);
    workspace.insert("metadata".into(), to_raw_value(&metadata)?);
    root.insert("workspace".into(), to_raw_value(&workspace)?);
    let output = serde_json::to_vec(&root)?;
    if output.len() as u64 > MAX_WORKSPACE_BYTES {
        return Err(invalid());
    }
    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(&output)?;
    temporary.as_file().sync_all()?;
    temporary
        .persist_noclobber(destination)
        .map_err(|error| error.error)?;
    Ok(())
}

impl Layout {
    fn focus(&self) -> io::Result<(Option<String>, Option<String>)> {
        let pref = |name| self.situation.as_ref().and_then(|prefs| prefs.get(name));
        if pref("version").is_some_and(|value| value.as_u64() != Some(1)) {
            return Err(invalid());
        }
        let slot = |name, legacy| {
            let key: Option<&str> = match pref(name) {
                Some(Value::Null) => None,
                Some(Value::String(key)) => Some(key),
                None => legacy,
                _ => return Err(invalid()),
            };
            if key.is_some_and(|k| !valid_text(k, 300)) {
                return Err(invalid());
            }
            Ok(key
                .filter(|key| self.tabs.iter().any(|tab| tab == key))
                .map(str::to_owned))
        };
        let anchor = slot("anchorKey", self.selected_key.as_deref())?;
        let mut target = slot("targetKey", self.split_key.as_deref())?;
        if target == anchor {
            target = None;
        }
        if target.is_some()
            && (anchor.is_none() || pref("focusedPane").and_then(Value::as_str) == Some("target"))
        {
            Ok((target, anchor))
        } else {
            Ok((anchor, target))
        }
    }
}

pub(crate) fn valid_id(id: &str, limit: usize) -> bool {
    !id.is_empty()
        && id.len() <= limit
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}

pub(crate) fn valid_text(text: &str, limit: usize) -> bool {
    text.encode_utf16().count() <= limit && !text.contains('\0')
}

fn valid_unit(host: &str, unit: &CachedUnit) -> bool {
    let Some((key_host, key)) = unit.key.split_once('/') else {
        return false;
    };
    let Some((kind, id)) = key.split_once(':') else {
        return false;
    };
    key_host == host
        && id == unit.id
        && !id.is_empty()
        && id.len() <= 200
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
        && matches!(
            kind,
            "tmux" | "process" | "codex" | "claude" | "antigravity" | "opencode"
        )
        && matches!(
            unit.provider.as_str(),
            "terminal" | "codex" | "claude" | "antigravity" | "opencode"
        )
        && matches!(
            unit.kind.as_str(),
            "managed" | "external-tmux" | "unmanaged" | "conversation" | "background"
        )
        && valid_text(&unit.title, 150)
        && valid_text(&unit.state, 40)
        && unit
            .updated_at
            .as_deref()
            .is_none_or(|at| valid_text(at, 80))
        && matches!(unit.transport.as_str(), "terminal" | "chat")
        && unit
            .chat_session_id
            .as_deref()
            .is_none_or(|id| valid_text(id, 300))
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Invalid deployed workspace snapshot",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cached_units_keep_chat_transport_and_legacy_terminal_default() {
        let mut document: Value =
            serde_json::from_slice(include_bytes!("../../../tests/fixtures/workspace-v1.json"))
                .unwrap();
        document["cachedUnits"]["primary"][0]["transport"] = json!("chat");
        document["cachedUnits"]["primary"][0]["chatSessionId"] = json!("chat-123");
        let snapshot = WorkspaceSnapshot::parse(&serde_json::to_vec(&document).unwrap()).unwrap();
        let chat = &snapshot.hosts[0].units[0];
        assert_eq!(chat.transport, "chat");
        assert_eq!(chat.chat_session_id.as_deref(), Some("chat-123"));
        let terminal = snapshot
            .hosts
            .iter()
            .flat_map(|host| &host.units)
            .find(|unit| unit.id == "plain-terminal")
            .unwrap();
        assert_eq!(terminal.transport, "terminal");
    }
}
