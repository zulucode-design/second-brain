use std::fs;
use std::path::{Component, Path, PathBuf};

use chrono::{DateTime, Utc};

use crate::types::VersionEntry;

/// A single, ordinary path component, or an error.
///
/// Note ids reach this from frontmatter, which is user-editable and arrives from other
/// machines, so an id like `../../secret` must never become a path. Shared with the Notion
/// map, which files state under the same ids for the same reason.
pub(crate) fn safe_path_component<'a>(value: &'a str, label: &str) -> Result<&'a str, String> {
    let mut components = Path::new(value).components();
    if value.is_empty()
        || !matches!(components.next(), Some(Component::Normal(_)))
        || components.next().is_some()
    {
        return Err(format!("Invalid {label}"));
    }
    Ok(value)
}

/// One snapshot write at a time. Snapshots are named by the second, so a save's queued snapshot
/// and an append's forced one (#9) can want the same file; taking turns, neither overwrites.
static WRITING: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Directory: .helixnotes/history/<note-id>/
fn history_dir(vault_path: &str, note_id: &str) -> Result<PathBuf, String> {
    Ok(Path::new(vault_path)
        .join(".helixnotes")
        .join("history")
        .join(safe_path_component(note_id, "note ID")?))
}

/// Save a version snapshot if enough time has passed since the last one.
/// Minimum interval: 5 minutes between snapshots.
pub fn maybe_snapshot(vault_path: &str, note_id: &str, raw_content: &str, max_versions: u32) {
    let _writing = WRITING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Ok(dir) = history_dir(vault_path, note_id) else {
        log::warn!("Skipping history snapshot with an invalid note ID");
        return;
    };

    // Check if we should create a snapshot (5 min cooldown)
    if let Some(last_time) = latest_snapshot_time(&dir) {
        if (Utc::now() - last_time).num_minutes() < 5 {
            return; // Too soon, skip
        }
    }

    // Create snapshot
    if let Err(e) = fs::create_dir_all(&dir) {
        eprintln!("Failed to create history dir: {}", e);
        return;
    }

    let timestamp = Utc::now().format("%Y-%m-%dT%H-%M-%S").to_string();
    let filename = format!("{}.md", timestamp);
    let path = dir.join(&filename);

    // Never over an existing snapshot: one forced in this same second (an append's undo point,
    // #9) holds newer text than this one, which a save queued before it.
    // The note may be private.
    match crate::durable::create(
        &path,
        raw_content.as_bytes(),
        &crate::durable::Readers::Owner,
    ) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return,
        Err(e) => {
            eprintln!("Failed to write version snapshot: {}", e);
            return;
        }
    }

    // Prune old versions
    if max_versions > 0 {
        let _ = prune_versions(&dir, max_versions);
    }
}

/// Force-create a version snapshot, bypassing the cooldown.
pub fn force_snapshot(
    vault_path: &str,
    note_id: &str,
    raw_content: &str,
    max_versions: u32,
) -> Result<(), String> {
    let _writing = WRITING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let dir = history_dir(vault_path, note_id)?;
    fs::create_dir_all(&dir).map_err(|error| error.to_string())?;

    // Names are by the second, so a forced snapshot (an append's undo point, #9) landing in the
    // second of the newest one takes the second after it: never overwritten, and still newest,
    // so pruning removes older ones first.
    let mut at = Utc::now();
    if let Some(latest) = latest_snapshot_time(&dir) {
        if latest.timestamp() >= at.timestamp() {
            at = latest + chrono::Duration::seconds(1);
        }
    }
    let path = dir.join(format!("{}.md", at.format("%Y-%m-%dT%H-%M-%S")));
    crate::durable::create(
        &path,
        raw_content.as_bytes(),
        &crate::durable::Readers::Owner,
    )
    .map_err(|error| error.to_string())?;

    // The snapshot is there, and the next one prunes again.
    if max_versions > 0 {
        let _ = prune_versions(&dir, max_versions);
    }
    Ok(())
}

/// When the newest snapshot in `dir` was taken, from its name (`2026-02-08T18-30-00.md`).
fn latest_snapshot_time(dir: &Path) -> Option<DateTime<Utc>> {
    let latest = fs::read_dir(dir)
        .ok()?
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter_map(|name| name.strip_suffix(".md").map(str::to_string))
        .max()?;
    let (date, time) = latest.split_once('T')?;
    format!("{}T{}Z", date, time.replace('-', ":")).parse().ok()
}

/// List all version snapshots for a note, newest first.
pub fn list_versions(vault_path: &str, note_id: &str) -> Result<Vec<VersionEntry>, String> {
    let dir = history_dir(vault_path, note_id)?;
    if !dir.exists() {
        return Ok(Vec::new());
    }

    let mut entries: Vec<VersionEntry> = Vec::new();

    for entry in fs::read_dir(&dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "md") {
            let filename = path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            let meta = fs::metadata(&path).map_err(|e| e.to_string())?;

            // Parse timestamp from filename
            let timestamp = if let Some(t_pos) = filename.find('T') {
                let date_part = &filename[..t_pos];
                let time_part = &filename[t_pos + 1..];
                let time_colons = time_part.replace('-', ":");
                format!("{}T{}Z", date_part, time_colons)
            } else {
                filename.clone()
            };

            entries.push(VersionEntry {
                timestamp,
                size: meta.len(),
            });
        }
    }

    // Newest first
    entries.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
    Ok(entries)
}

/// Get the raw content of a specific version.
pub fn get_version(vault_path: &str, note_id: &str, timestamp: &str) -> Result<String, String> {
    safe_path_component(timestamp, "version timestamp")?;
    // Convert ISO timestamp back to filename: 2026-02-08T18:30:00Z → 2026-02-08T18-30-00.md
    let filename = if let Some(t_pos) = timestamp.find('T') {
        let date_part = &timestamp[..t_pos];
        let time_part = timestamp[t_pos + 1..].trim_end_matches('Z');
        let time_dashes = time_part.replace(':', "-");
        format!("{date_part}T{time_dashes}.md")
    } else {
        format!("{}.md", timestamp)
    };

    let path = history_dir(vault_path, note_id)?.join(&filename);
    fs::read_to_string(&path).map_err(|e| format!("Version not found: {}", e))
}

/// Remove old versions keeping only the newest `max` entries.
fn prune_versions(dir: &Path, max: u32) -> Result<(), String> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|e| e.to_string())?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "md"))
        .collect();

    // Sort by name (timestamps sort lexicographically) - newest last
    files.sort();

    if files.len() as u32 > max {
        let to_remove = files.len() as u32 - max;
        for path in files.iter().take(to_remove as usize) {
            let _ = fs::remove_file(path);
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{force_snapshot, get_version, list_versions};
    use std::fs;
    use uuid::Uuid;

    #[test]
    fn rejects_history_path_traversal() {
        let vault =
            std::env::temp_dir().join(format!("helixnotes-history-test-{}", Uuid::new_v4()));
        let metadata = vault.join(".helixnotes");
        let escaped_history = metadata.join("escaped");
        fs::create_dir_all(&escaped_history).unwrap();
        fs::write(escaped_history.join("2026-01-01T00-00-00.md"), "escaped").unwrap();
        fs::create_dir_all(metadata.join("history").join("safe")).unwrap();
        fs::write(metadata.join("secret.md"), "secret").unwrap();

        assert!(list_versions(&vault.to_string_lossy(), "../escaped").is_err());
        assert!(get_version(&vault.to_string_lossy(), "safe", "../../secret").is_err());

        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn forced_snapshots_in_one_second_keep_the_newest_text() {
        let vault =
            std::env::temp_dir().join(format!("helixnotes-history-test-{}", Uuid::new_v4()));
        let vault_path = vault.to_string_lossy();
        let texts = |vault_path: &str| -> Vec<String> {
            list_versions(vault_path, "note")
                .unwrap()
                .iter()
                .map(|version| get_version(vault_path, "note", &version.timestamp).unwrap())
                .collect()
        };

        force_snapshot(&vault_path, "note", "first", 0).unwrap();
        force_snapshot(&vault_path, "note", "second", 0).unwrap();
        // Newest first.
        assert_eq!(texts(&vault_path), ["second", "first"]);

        // Keeping one, each new snapshot must outlive the pruning it triggers.
        force_snapshot(&vault_path, "note", "third", 1).unwrap();
        force_snapshot(&vault_path, "note", "fourth", 1).unwrap();
        assert_eq!(texts(&vault_path), ["fourth"]);

        fs::remove_dir_all(vault).unwrap();
    }

    /// A snapshot has the text of a note that may be private.
    #[cfg(unix)]
    #[test]
    fn snapshots_can_only_be_read_by_their_owner() {
        use std::os::unix::fs::PermissionsExt;
        let vault =
            std::env::temp_dir().join(format!("helixnotes-history-test-{}", Uuid::new_v4()));
        let vault_path = vault.to_string_lossy();
        super::maybe_snapshot(&vault_path, "one", "text", 0);
        force_snapshot(&vault_path, "two", "text", 0).unwrap();
        let files: Vec<_> = walkdir::WalkDir::new(&vault)
            .into_iter()
            .map(Result::unwrap)
            .filter(|entry| entry.file_type().is_file())
            .collect();
        assert_eq!(files.len(), 2);
        for file in files {
            assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
        fs::remove_dir_all(vault).unwrap();
    }
}
