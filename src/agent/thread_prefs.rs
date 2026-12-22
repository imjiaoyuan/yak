//! Per-conversation preferences that live beside the append-only thread file.
//!
//! The thinking effort chosen inside one conversation is a property of that
//! conversation: resuming the thread must restore it even if the global
//! default changed elsewhere. The thread turns also record the effective
//! effort in their options as a fallback for reloads; this small sidecar
//! table keeps an idle `/thinking` change before the next turn.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn table_path() -> PathBuf {
    crate::core::threads::prefs_path()
}

/// The saved thinking preference for `thread`:
/// `None` = no conversation record, `Some(None)` = explicitly model default,
/// `Some(Some(level))` = that level.
pub fn thinking(thread: &str) -> Result<Option<Option<String>>, String> {
    let table = read_table_at(&table_path())?;
    Ok(decode_thinking(&table, thread))
}

fn decode_thinking(
    table: &BTreeMap<String, BTreeMap<String, String>>,
    thread: &str,
) -> Option<Option<String>> {
    table
        .get(thread)
        .and_then(|m| m.get("thinking"))
        .map(|value| {
            if value.is_empty() {
                None
            } else {
                Some(value.clone())
            }
        })
}

/// Persist one conversation's thinking preference. An empty string records
/// the explicit model default so it overrides a newer global default.
pub fn set_thinking(thread: &str, level: Option<&str>) -> Result<(), String> {
    let path = table_path();
    let mut table = read_table_at(&path)?;
    let entry = table.entry(thread.to_string()).or_default();
    entry.insert("thinking".to_string(), level.unwrap_or("").to_string());
    write_table_at(&path, &table)
}

fn read_table_at(path: &Path) -> Result<BTreeMap<String, BTreeMap<String, String>>, String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    if raw.trim().is_empty() {
        return Ok(BTreeMap::new());
    }
    serde_json::from_str(&raw).map_err(|e| {
        format!(
            "{} does not hold a valid thread preferences table: {e}",
            path.display()
        )
    })
}

fn write_table_at(
    path: &Path,
    table: &BTreeMap<String, BTreeMap<String, String>>,
) -> Result<(), String> {
    let body =
        crate::jsonfmt::dumps_indent(&serde_json::to_value(table).expect("map serializes"), 2)
            + "\n";
    if let Some(dir) = path.parent() {
        crate::core::fsx::create_private_dir_all(dir)
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    crate::core::fsx::write_atomic(path, body.as_bytes(), Some(0o600))
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thread_thinking_round_trips_levels_and_explicit_defaults() {
        let dir = crate::core::testutil::scratch_dir("thread-prefs");
        let table = dir.join("thread-prefs.json");
        assert_eq!(read_table_at(&table).unwrap().len(), 0);

        let mut map = BTreeMap::new();
        map.entry("thread-a".to_string())
            .or_insert_with(BTreeMap::new)
            .insert("thinking".to_string(), "high".to_string());
        map.entry("thread-b".to_string())
            .or_insert_with(BTreeMap::new)
            .insert("thinking".to_string(), String::new());
        write_table_at(&table, &map).unwrap();

        let read = read_table_at(&table).unwrap();
        assert_eq!(
            decode_thinking(&read, "thread-a"),
            Some(Some("high".into()))
        );
        assert_eq!(decode_thinking(&read, "thread-b"), Some(None));
        assert_eq!(decode_thinking(&read, "thread-c"), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
