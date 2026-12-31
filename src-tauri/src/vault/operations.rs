use crate::durable::Readers;
use crate::types::{
    NoteContent, NoteEntry, NoteMeta, NoteTitleEntry, NotebookEntry, TrashContents,
    TrashNotebookEntry, VaultState,
};
use crate::vault::frontmatter;
use crate::vault::para::{self, ParaCategory};
use chrono::{DateTime, Utc};
use rayon::prelude::*;
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use uuid::Uuid;
use walkdir::WalkDir;

pub fn helixnotes_dir(vault_path: &str) -> PathBuf {
    Path::new(vault_path).join(".helixnotes")
}

fn canonicalize_path(path: &Path, label: &str) -> Result<PathBuf, String> {
    crate::vault::path::canonicalize(path, label)
}

fn ensure_vault_content_path(
    vault_path: &str,
    requested_path: &Path,
    allow_root: bool,
) -> Result<PathBuf, String> {
    let vault = canonicalize_path(Path::new(vault_path), "vault path")?;
    let requested = canonicalize_path(requested_path, "vault item path")?;
    let metadata = vault.join(".helixnotes");

    if !requested.starts_with(&vault)
        || requested.starts_with(&metadata)
        || (!allow_root && requested == vault)
    {
        return Err("Path must stay inside the active vault".to_string());
    }

    Ok(requested)
}

fn ensure_vault_content_dir(vault_path: &str, requested_path: &Path) -> Result<PathBuf, String> {
    let requested = ensure_vault_content_path(vault_path, requested_path, true)?;
    if !requested.is_dir() {
        return Err("Vault destination is not a directory".to_string());
    }
    Ok(requested)
}

fn ensure_note_path(vault_path: &str, requested_path: &Path) -> Result<PathBuf, String> {
    let requested = ensure_vault_content_path(vault_path, requested_path, false)?;
    if !requested.is_file()
        || requested
            .extension()
            .and_then(|extension| extension.to_str())
            != Some("md")
    {
        return Err("Note path must point to a Markdown file".to_string());
    }
    Ok(requested)
}

fn ensure_readable_note_path(vault_path: &str, requested_path: &Path) -> Result<PathBuf, String> {
    if let Ok(note) = ensure_note_path(vault_path, requested_path) {
        return Ok(note);
    }

    let trashed_note = ensure_trash_entry(vault_path, requested_path)?;
    if !trashed_note.is_file()
        || trashed_note
            .extension()
            .and_then(|extension| extension.to_str())
            != Some("md")
    {
        return Err("Note path must point to a Markdown file".to_string());
    }
    Ok(trashed_note)
}

fn ensure_notebook_path(vault_path: &str, requested_path: &Path) -> Result<PathBuf, String> {
    let requested = ensure_vault_content_path(vault_path, requested_path, false)?;
    if !requested.is_dir() {
        return Err("Notebook path must point to a directory".to_string());
    }
    Ok(requested)
}

fn ensure_trash_entry(vault_path: &str, requested_path: &Path) -> Result<PathBuf, String> {
    let trash = canonicalize_path(&helixnotes_dir(vault_path).join("trash"), "trash path")?;
    let requested = canonicalize_path(requested_path, "trash item path")?;
    if requested == trash || !requested.starts_with(&trash) {
        return Err("Path must be an item inside the active vault trash".to_string());
    }
    Ok(requested)
}

fn safe_relative_path(path: &str) -> Result<&Path, String> {
    let relative = Path::new(path);
    if relative.as_os_str().is_empty()
        || !relative
            .components()
            .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
    {
        return Err("Path must be a safe vault-relative path".to_string());
    }
    Ok(relative)
}

fn safe_child_name(name: &str) -> Result<&str, String> {
    let mut components = Path::new(name).components();
    if name.trim().is_empty()
        || !matches!(components.next(), Some(Component::Normal(_)))
        || components.next().is_some()
    {
        return Err("Name must not contain path separators".to_string());
    }
    // Windows drops them, so the folder would get another name than the one recorded for it.
    if cfg!(windows) && name.ends_with(['.', ' ']) {
        return Err("Name must not end with a full stop or a space".to_string());
    }
    Ok(name)
}

pub fn ensure_vault_structure(vault_path: &str) -> Result<(), String> {
    let hn_dir = helixnotes_dir(vault_path);
    fs::create_dir_all(hn_dir.join("trash")).map_err(|e| e.to_string())?;
    fs::create_dir_all(hn_dir.join("attachments")).map_err(|e| e.to_string())?;

    // Runs on every open, not just on creation, so a vault made before PARA gains the
    // four folders.
    para::ensure_scaffold(vault_path)?;

    // No `.helixnotes/config.json` is written. Nothing reads it, and a second machine joining
    // a vault opened it, and so wrote its own copy with its own `created` time, before pairing.
    // Syncthing then kept a conflict copy on both machines (#112). A copy left by an earlier
    // release is not touched: it syncs from the first machine like any other file.

    let gitignore_path = hn_dir.join(".gitignore");
    if !gitignore_path.exists() {
        match crate::durable::create(
            &gitignore_path,
            b"trash/\nindex.json\nstate.json\n",
            &Readers::Default,
        ) {
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
                return Err(error.to_string())
            }
            _ => {}
        }
    }

    Ok(())
}

fn digit_run(value: &[u8], start: usize) -> (usize, &[u8]) {
    let mut end = start;
    while end < value.len() && value[end].is_ascii_digit() {
        end += 1;
    }
    let mut significant = start;
    while significant + 1 < end && value[significant] == b'0' {
        significant += 1;
    }
    (end, &value[significant..end])
}

fn compare_natural_names(left: &str, right: &str) -> Ordering {
    let left_lower = left.to_lowercase();
    let right_lower = right.to_lowercase();
    let left = left_lower.as_bytes();
    let right = right_lower.as_bytes();
    let (mut left_index, mut right_index) = (0, 0);
    let mut leading_zero_order = Ordering::Equal;

    while left_index < left.len() && right_index < right.len() {
        if left[left_index].is_ascii_digit() && right[right_index].is_ascii_digit() {
            let (left_end, left_number) = digit_run(left, left_index);
            let (right_end, right_number) = digit_run(right, right_index);
            let number_order = left_number
                .len()
                .cmp(&right_number.len())
                .then_with(|| left_number.cmp(right_number));
            if number_order != Ordering::Equal {
                return number_order;
            }
            if leading_zero_order == Ordering::Equal {
                leading_zero_order = (left_end - left_index).cmp(&(right_end - right_index));
            }
            left_index = left_end;
            right_index = right_end;
        } else {
            let character_order = left[left_index].cmp(&right[right_index]);
            if character_order != Ordering::Equal {
                return character_order;
            }
            left_index += 1;
            right_index += 1;
        }
    }

    match (left_index == left.len(), right_index == right.len()) {
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        _ => leading_zero_order,
    }
}

pub fn scan_notebooks(vault_path: &str) -> Result<Vec<NotebookEntry>, String> {
    let root = Path::new(vault_path);
    if !root.exists() {
        return Err("Vault path does not exist".to_string());
    }
    Ok(scan_dir_recursive(root, vault_path))
}

fn scan_dir_recursive(dir: &Path, vault_root: &str) -> Vec<NotebookEntry> {
    let root = Path::new(vault_root);

    let Ok(read_dir) = fs::read_dir(dir) else {
        return Vec::new();
    };

    // Collect subdirs (root level only lists directories, note counts come from scan_dir_with_count)
    let mut dirs: Vec<_> = read_dir
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|ft| ft.is_dir()).unwrap_or(false) && !is_hidden(&e.path()))
        .collect();

    dirs.sort_by(|a, b| {
        compare_natural_names(
            &a.file_name().to_string_lossy(),
            &b.file_name().to_string_lossy(),
        )
    });

    // Scan sibling notebooks in parallel: each subtree is independent, so
    // overlapping the per-directory read_dir calls hides filesystem latency.
    // par_iter().collect() preserves the (already-sorted) order.
    let paths: Vec<PathBuf> = dirs.iter().map(|e| e.path()).collect();
    paths
        .par_iter()
        .map(|path| {
            let name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            let relative =
                crate::vault::path::to_portable_string(path.strip_prefix(root).unwrap_or(path));
            let (children, child_note_count) = scan_dir_with_count(path, vault_root);
            NotebookEntry {
                name,
                path: path.to_string_lossy().to_string(),
                relative_path: relative,
                children,
                // Parent notebook views display notes from the entire subtree,
                // so their badge must include descendant notes as well.
                note_count: child_note_count,
            }
        })
        .collect()
}

/// Combined scan: returns (children, note_count) in a single read_dir pass.
fn scan_dir_with_count(dir: &Path, vault_root: &str) -> (Vec<NotebookEntry>, usize) {
    let root = Path::new(vault_root);

    let Ok(read_dir) = fs::read_dir(dir) else {
        return (Vec::new(), 0);
    };

    let mut subdirs = Vec::new();
    let mut note_count = 0usize;
    for entry in read_dir.filter_map(|e| e.ok()) {
        let ft = match entry.file_type() {
            Ok(ft) => ft,
            Err(_) => continue,
        };
        if ft.is_dir() && !is_hidden(&entry.path()) {
            subdirs.push(entry);
        } else if ft.is_file()
            && !is_hidden(&entry.path())
            && entry.path().extension().and_then(|x| x.to_str()) == Some("md")
        {
            note_count += 1;
        }
    }

    subdirs.sort_by(|a, b| {
        compare_natural_names(
            &a.file_name().to_string_lossy(),
            &b.file_name().to_string_lossy(),
        )
    });

    let paths: Vec<PathBuf> = subdirs.iter().map(|e| e.path()).collect();
    let (entries, descendant_counts): (Vec<NotebookEntry>, Vec<usize>) = paths
        .par_iter()
        .map(|path| {
            let name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            let relative =
                crate::vault::path::to_portable_string(path.strip_prefix(root).unwrap_or(path));
            let (children, child_note_count) = scan_dir_with_count(path, vault_root);
            (
                NotebookEntry {
                    name,
                    path: path.to_string_lossy().to_string(),
                    relative_path: relative,
                    children,
                    note_count: child_note_count,
                },
                child_note_count,
            )
        })
        .unzip();
    note_count += descendant_counts.into_iter().sum::<usize>();

    (entries, note_count)
}

pub(crate) fn is_hidden(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(|n| {
            n.starts_with('.')
                || crate::vault::conflicts::is_conflict_copy(path)
                || matches!(
                    n,
                    "_res" | "_resources" | "_attachments" | "_assets" | "assets" | "node_modules"
                )
        })
        .unwrap_or(false)
}

/// Whether a walked entry is a Markdown file. Uses the type the walk already has: asking the
/// filesystem again for each of 10,000 notes cost 0.6 s of Windows startup.
pub(crate) fn is_markdown_file(entry: &walkdir::DirEntry) -> bool {
    entry.path().extension().and_then(|x| x.to_str()) == Some("md")
        && (entry.file_type().is_file() || (entry.path_is_symlink() && entry.path().is_file()))
}

pub fn count_root_notes(vault_path: &str) -> Result<usize, String> {
    let root = Path::new(vault_path);
    if !root.exists() {
        return Err("Vault path does not exist".to_string());
    }
    let count = fs::read_dir(root)
        .map_err(|e| e.to_string())?
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_type().map(|ft| ft.is_file()).unwrap_or(false)
                && !is_hidden(&e.path())
                && e.path().extension().and_then(|x| x.to_str()) == Some("md")
        })
        .count();
    Ok(count)
}

/// List the notes of the vault or one notebook, newest first, without opening the notes in
/// `unread`. Those are listed from their name, folder, and file times, marked
/// [`NoteEntry::unread`].
pub fn scan_notes(
    vault_path: &str,
    notebook_path: Option<&str>,
    unread: &HashSet<PathBuf>,
) -> Result<Vec<NoteEntry>, String> {
    let scan_path = notebook_path.unwrap_or(vault_path);
    let root = Path::new(scan_path);
    ensure_vault_content_dir(vault_path, root)?;
    let vault_root = Path::new(vault_path);
    let category_filter = canonicalize_path(root, "notebook path")
        .ok()
        .and_then(|scan_root| {
            canonicalize_path(vault_root, "vault path")
                .ok()
                .and_then(|vault| scan_root.strip_prefix(vault).ok().map(Path::to_path_buf))
        })
        .and_then(|relative| {
            let mut components = relative.components();
            let category = match (components.next(), components.next()) {
                (Some(Component::Normal(name)), None) => name.to_str(),
                _ => None,
            }?;
            ParaCategory::from_name(category)
        });
    let recursive_scan = notebook_path.is_none() || category_filter.is_some();

    log::info!(
        "scan_notes: vault={}, scan={}, exists={}",
        vault_path,
        scan_path,
        root.exists()
    );

    if !root.exists() {
        return Err("Path does not exist".to_string());
    }

    let walk = if recursive_scan {
        WalkDir::new(root)
    } else {
        fs::read_dir(root).map_err(|e| e.to_string())?;
        WalkDir::new(root).max_depth(1)
    };
    let md_files: Vec<walkdir::DirEntry> = walk
        .into_iter()
        .filter_entry(|e| {
            !recursive_scan
                || (!is_hidden(e.path()) && !e.path().starts_with(helixnotes_dir(vault_path)))
        })
        .filter_map(|e| e.ok())
        .filter(|e| is_markdown_file(e) && !is_hidden(e.path()))
        .collect();

    let mut notes: Vec<NoteEntry> = md_files
        .par_iter()
        .filter_map(|entry| {
            if unread.contains(entry.path()) {
                unread_note_entry(entry, vault_root).ok()
            } else {
                read_note_entry_fast(entry.path(), vault_root).ok()
            }
        })
        .collect();

    if let Some(category) = category_filter {
        notes.retain(|note| note.meta.category == Some(category));
    }

    notes.sort_by_key(|note| std::cmp::Reverse(note.meta.modified));
    Ok(notes)
}

fn read_note_entry(path: &Path, vault_root: &Path) -> Result<NoteEntry, String> {
    let raw = fs::read_to_string(path).map_err(|e| e.to_string())?;
    read_note_entry_from_str(&raw, path, vault_root, fs::metadata(path).ok())
}

/// An entry for a note nothing has read yet: opening thousands of new files takes tens of
/// seconds where an antivirus checks each one, and the list must not wait for that. On Windows
/// the walk already holds the file times, so this opens nothing at all.
fn unread_note_entry(walked: &walkdir::DirEntry, vault_root: &Path) -> Result<NoteEntry, String> {
    let fs_meta = walked.metadata().map_err(|e| e.to_string())?;
    let mut entry = read_note_entry_from_str("", walked.path(), vault_root, Some(fs_meta))?;
    entry.meta.category = para::category_for_relative_path(&entry.relative_path);
    entry.unread = true;
    Ok(entry)
}

/// Fast version: reads only the first ~2KB of the file (enough for frontmatter + preview).
fn read_note_entry_fast(path: &Path, vault_root: &Path) -> Result<NoteEntry, String> {
    let mut file = fs::File::open(path).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 2048];
    let bytes_read = file.read(&mut buf).map_err(|e| e.to_string())?;
    buf.truncate(bytes_read);
    let raw = String::from_utf8_lossy(&buf);
    read_note_entry_from_str(&raw, path, vault_root, file.metadata().ok())
}

fn read_note_entry_from_str(
    raw: &str,
    path: &Path,
    vault_root: &Path,
    fs_meta: Option<fs::Metadata>,
) -> Result<NoteEntry, String> {
    let filename = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();

    let (mut meta, content) = frontmatter::parse_note(raw, &filename);

    // Use filesystem times only if frontmatter didn't have created/modified fields
    let has_created = raw.contains("\ncreated:") || raw.starts_with("created:");
    let has_modified = raw.contains("\nmodified:") || raw.starts_with("modified:");
    if let Some(fs_meta) = fs_meta {
        if !has_modified {
            if let Ok(modified) = fs_meta.modified() {
                meta.modified = modified.into();
            }
        }
        if !has_created {
            if let Ok(created) = fs_meta.created() {
                meta.created = created.into();
            }
        }
    }

    let relative =
        crate::vault::path::to_portable_string(path.strip_prefix(vault_root).unwrap_or(path));

    let preview = frontmatter::extract_preview(&content, 120);

    Ok(NoteEntry {
        path: path.to_string_lossy().to_string(),
        relative_path: relative,
        meta,
        preview,
        unread: false,
    })
}

pub fn read_note(vault_path: &str, path: &str) -> Result<NoteContent, String> {
    let validated = ensure_readable_note_path(vault_path, Path::new(path))?;
    read_note_content(&validated, path)
}

pub fn read_vault_note(vault_path: &str, path: &str) -> Result<NoteContent, String> {
    let validated = ensure_note_path(vault_path, Path::new(path))?;
    read_note_content(&validated, path)
}

/// Read a Markdown file the user opened from outside the vault. Callers must have already
/// checked the filesystem scope; this only refuses paths the viewer cannot render, and takes
/// no vault path, so it cannot widen the validators every mutation command uses.
pub fn read_external_note(path: &str) -> Result<NoteContent, String> {
    let requested = Path::new(path);
    // Case-insensitive: a Windows file association hands back whatever case the
    // filesystem stored, and `NOTE.MD` is the same Markdown file.
    let is_markdown = requested
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("md"));
    if !is_markdown {
        return Err("Note path must point to a Markdown file".to_string());
    }
    read_note_content(requested, path)
}

/// Read a note waiting for category assignment without opening access to the rest of
/// `.helixnotes`. The same validator used by filing keeps preview and mutation aligned.
pub fn read_unfiled_note(vault_path: &str, path: &str) -> Result<NoteContent, String> {
    let validated = ensure_unfiled_note_path(vault_path, Path::new(path))?;
    read_note_content(&validated, path)
}

fn note_content_from_raw(reported_path: &str, raw: String, filename: &str) -> NoteContent {
    let (meta, content) = frontmatter::parse_note(&raw, filename);
    let revision = content_sha256(raw.as_bytes());
    NoteContent {
        path: reported_path.to_string(),
        meta,
        content,
        raw,
        revision,
    }
}

fn read_note_content(validated: &Path, reported_path: &str) -> Result<NoteContent, String> {
    let p = validated;
    let raw = fs::read_to_string(p).map_err(|e| e.to_string())?;
    let filename = p
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();

    let (mut meta, content) = frontmatter::parse_note(&raw, &filename);

    // Fall back to filesystem times when the frontmatter has no created/modified, matching the
    // note-list scan (read_note_entry_from_str). Without this, a missing `created:` defaults to
    // Utc::now() here and then gets written to disk on the next save (e.g. a title change),
    // resetting the create date of imported/frontmatter-less notes. (issue #139)
    let has_created = raw.contains("\ncreated:") || raw.starts_with("created:");
    let has_modified = raw.contains("\nmodified:") || raw.starts_with("modified:");
    if let Ok(fs_meta) = fs::metadata(p) {
        if !has_modified {
            if let Ok(modified) = fs_meta.modified() {
                meta.modified = modified.into();
            }
        }
        if !has_created {
            if let Ok(created) = fs_meta.created() {
                meta.created = created.into();
            }
        }
    }

    let revision = content_sha256(raw.as_bytes());
    Ok(NoteContent {
        path: reported_path.to_string(),
        meta,
        content,
        raw,
        revision,
    })
}

#[derive(Debug)]
pub struct SaveNoteOutcome {
    pub revision: String,
    pub old_raw: String,
    pub note: NoteContent,
}

pub fn save_note_if_revision(
    vault_path: &str,
    path: &str,
    meta: &NoteMeta,
    body: &str,
    expected_revision: &str,
    before_replace: impl FnOnce(&Path, &str),
) -> Result<SaveNoteOutcome, String> {
    let reported_path = path;
    let path = ensure_note_path(vault_path, Path::new(path))?;

    // Compare the exact bytes read by this editor before deriving or publishing a replacement.
    let existing = fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let current_revision = content_sha256(existing.as_bytes());
    if current_revision != expected_revision {
        return Err(
            "Save conflict: this note changed after it was opened. Reload it before saving again."
                .to_string(),
        );
    }
    commit_note_save(&path, reported_path, existing, meta, body, before_replace)
}

fn saved_meta(meta: &NoteMeta) -> NoteMeta {
    let mut updated_meta = meta.clone();
    updated_meta.modified = Utc::now();

    // Generate UUID on first save if note didn't have one
    if updated_meta.id.is_empty() {
        updated_meta.id = Uuid::new_v4().to_string();
    }
    updated_meta
}

fn commit_note_save(
    path: &Path,
    reported_path: &str,
    existing: String,
    meta: &NoteMeta,
    body: &str,
    before_replace: impl FnOnce(&Path, &str),
) -> Result<SaveNoteOutcome, String> {
    let raw = frontmatter::merge_frontmatter(&existing, &saved_meta(meta), body);
    let revision = content_sha256(raw.as_bytes());
    let filename = path.file_name().unwrap_or_default().to_string_lossy();
    let note = note_content_from_raw(reported_path, raw.clone(), &filename);

    // Before the write, not after: the watcher can observe the replacement before this
    // function returns.
    before_replace(path, &revision);
    crate::durable::replace(path, raw.as_bytes(), crate::durable::Mode::Shared)?;
    Ok(SaveNoteOutcome {
        revision,
        old_raw: existing,
        note,
    })
}

#[derive(Debug)]
pub enum DraftSave {
    Saved(SaveNoteOutcome),
    /// The draft is in the conflict copy at `copy_path`; `disk` is the note as it is now, or
    /// `None` when it was moved or deleted.
    Preserved {
        copy_path: PathBuf,
        disk: Option<NoteContent>,
    },
}

/// The editor's save (#192). It saves like `save_note_if_revision` while the note on disk is
/// still the revision the editor read. When the note changed or is gone, the draft goes to a
/// Syncthing-style conflict copy beside it instead, so the user can choose a version without
/// losing either. `copy_path` is the copy an earlier call made: while the conflict is
/// unresolved, every save refreshes that copy (or makes a new one if it is gone) and never
/// writes the note, even if the disk happens to return to the expected revision.
pub fn save_note_or_preserve(
    vault_path: &str,
    path: &str,
    meta: &NoteMeta,
    body: &str,
    expected_revision: &str,
    copy_path: Option<&str>,
    before_replace: impl FnOnce(&Path, &str),
) -> Result<DraftSave, String> {
    let (note, existing) = match fs::symlink_metadata(path) {
        Ok(_) => {
            let note = ensure_note_path(vault_path, Path::new(path))?;
            let existing = fs::read_to_string(&note).map_err(|error| error.to_string())?;
            (note, Some(existing))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            (missing_note_destination(vault_path, Path::new(path))?, None)
        }
        Err(error) => return Err(error.to_string()),
    };
    if let (None, Some(existing)) = (copy_path, &existing) {
        if content_sha256(existing.as_bytes()) == expected_revision {
            let existing = existing.clone();
            return commit_note_save(&note, path, existing, meta, body, before_replace)
                .map(DraftSave::Saved);
        }
    }
    let raw = frontmatter::merge_frontmatter(
        existing.as_deref().unwrap_or_default(),
        &saved_meta(meta),
        body,
    );
    let copy_path = preserve_draft(&note, copy_path, raw.as_bytes())?;
    let filename = note.file_name().unwrap_or_default().to_string_lossy();
    let disk = existing.map(|raw| note_content_from_raw(path, raw, &filename));
    Ok(DraftSave::Preserved { copy_path, disk })
}

/// Where a note that is gone from disk would live. Only `NotFound` counts as gone. The nearest
/// existing ancestor must resolve inside the vault and outside its metadata, and every missing
/// component below it must be a plain name, so the result cannot escape through `..`, a
/// symlink or a junction.
fn missing_note_destination(vault_path: &str, requested: &Path) -> Result<PathBuf, String> {
    let outside = || "Path must stay inside the active vault".to_string();
    if requested
        .extension()
        .and_then(|extension| extension.to_str())
        != Some("md")
    {
        return Err("Note path must point to a Markdown file".to_string());
    }
    let mut missing = Vec::new();
    let mut ancestor = requested;
    loop {
        match fs::symlink_metadata(ancestor) {
            Ok(_) => break,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let Some(Component::Normal(name)) = ancestor.components().next_back() else {
                    return Err(outside());
                };
                missing.push(name.to_owned());
                ancestor = ancestor.parent().ok_or_else(outside)?;
            }
            Err(error) => return Err(error.to_string()),
        }
    }
    let vault = canonicalize_path(Path::new(vault_path), "vault path")?;
    let base = canonicalize_path(ancestor, "vault item path")?;
    let destination = missing
        .iter()
        .rev()
        .fold(base.clone(), |path, name| path.join(name));
    if !base.is_dir()
        || !base.starts_with(&vault)
        || destination.starts_with(vault.join(".helixnotes"))
    {
        return Err(outside());
    }
    Ok(destination)
}

/// Writes the draft durably into `requested` when that is still a regular conflict copy of
/// `note`, or else into a new conflict copy beside `note`, recreating the note's folder if it
/// is gone so the conflict list can later restore the copy to the note's path.
fn preserve_draft(note: &Path, requested: Option<&str>, raw: &[u8]) -> Result<PathBuf, String> {
    if let Some(copy) = requested.and_then(|copy| conflict_copy_of(note, Path::new(copy))) {
        crate::durable::replace(&copy, raw, crate::durable::Mode::Shared)?;
        return Ok(copy);
    }
    // The copy is as private as the note.
    let readers = Readers::of(note).map_err(|error| error.to_string())?;
    let folder = note.parent().ok_or("Note has no folder")?;
    create_folders_durable(folder)?;
    let stem = note
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or("Note has no valid filename")?;
    for _ in 0..8 {
        let device = Uuid::new_v4().simple().to_string()[..7].to_ascii_uppercase();
        let name = format!(
            "{stem}{}{}-{device}.md",
            crate::vault::conflicts::MARKER,
            Utc::now().format("%Y%m%d-%H%M%S")
        );
        let copy = folder.join(name);
        match crate::durable::create(&copy, raw, &readers) {
            Ok(()) => return Ok(copy),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!(
                    "Could not keep your edits in a conflict copy: {error}"
                ))
            }
        }
    }
    Err("Could not find a free name for the conflict copy".to_string())
}

fn conflict_copy_of(note: &Path, copy: &Path) -> Option<PathBuf> {
    if !fs::symlink_metadata(copy).ok()?.file_type().is_file() {
        return None;
    }
    let copy = canonicalize_path(copy.parent()?, "conflict copy folder")
        .ok()?
        .join(copy.file_name()?);
    (crate::vault::conflicts::original_for_conflict(&copy)? == note).then_some(copy)
}

/// `create_dir_all`, with each new folder's entry synced into its parent on Unix.
fn create_folders_durable(folder: &Path) -> Result<(), String> {
    let mut missing = Vec::new();
    let mut current = folder;
    while matches!(fs::symlink_metadata(current), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
    {
        missing.push(current);
        current = current.parent().ok_or("Note has no folder")?;
    }
    for folder in missing.into_iter().rev() {
        match fs::create_dir(folder) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.to_string()),
        }
        crate::durable::sync_folder_of(folder).map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// The note-list row for a note this process just saved, so the list can be updated without
/// rescanning the vault.
pub fn saved_note_entry(vault_path: &str, note: &NoteContent) -> NoteEntry {
    let path = Path::new(&note.path);
    NoteEntry {
        path: note.path.clone(),
        relative_path: crate::vault::path::to_portable_string(
            path.strip_prefix(vault_path).unwrap_or(path),
        ),
        meta: note.meta.clone(),
        preview: frontmatter::extract_preview(&note.content, 120),
        unread: false,
    }
}

pub fn save_note(
    vault_path: &str,
    path: &str,
    meta: &NoteMeta,
    body: &str,
) -> Result<SaveNoteOutcome, String> {
    let current = read_vault_note(vault_path, path)?;
    save_note_if_revision(vault_path, path, meta, body, &current.revision, |_, _| {})
}

pub fn create_note(
    vault_path: &str,
    notebook_relative: Option<&str>,
    title: &str,
) -> Result<NoteEntry, String> {
    // Every note is filed under exactly one PARA category, so the destination has to
    // resolve to one. Refusing here is what keeps an uncategorised note from ever being
    // created in the first place, and it means the vault root is no longer a valid home.
    let uncategorised = || {
        "Notes must be filed under a PARA category: Projects, Areas, Resources, or Archives"
            .to_string()
    };
    let notebook_relative = notebook_relative.ok_or_else(uncategorised)?;
    let category = para::category_for_relative_path(notebook_relative).ok_or_else(uncategorised)?;

    let requested_dir = Path::new(vault_path).join(safe_relative_path(notebook_relative)?);
    let dir = ensure_vault_content_dir(vault_path, &requested_dir)?;

    let now = Utc::now();
    let meta = NoteMeta {
        id: Uuid::new_v4().to_string(),
        title: title.to_string(),
        tags: Vec::new(),
        pinned: false,
        created: now,
        modified: now,
        category: Some(category),
        source_url: None,
    };

    let raw = frontmatter::update_note_raw(&meta, "\n");
    let file_path = create_file(
        &dir,
        &format!("{}.md", note_file_stem(title)),
        raw.as_bytes(),
    )?;

    let vault_root = Path::new(vault_path);
    let relative = crate::vault::path::to_portable_string(
        file_path.strip_prefix(vault_root).unwrap_or(&file_path),
    );

    Ok(NoteEntry {
        path: file_path.to_string_lossy().to_string(),
        relative_path: relative,
        meta,
        preview: String::new(),
        unread: false,
    })
}

/// Write a fully formed web clipping in one file-creation operation.
///
/// Fetching and extraction happen before this function is called, and a file gets its name once it
/// is whole, so a failed clipping never leaves a blank or partial note behind.
pub fn create_web_clipping(
    vault_path: &str,
    notebook_relative: &str,
    title: &str,
    markdown: &str,
    source_url: &str,
) -> Result<NoteEntry, String> {
    let category = para::category_for_relative_path(notebook_relative).ok_or_else(|| {
        "Web clippings must be filed under a PARA category: Projects, Areas, Resources, or Archives"
            .to_string()
    })?;
    let requested_dir = Path::new(vault_path).join(safe_relative_path(notebook_relative)?);
    let dir = ensure_vault_content_dir(vault_path, &requested_dir)?;
    let now = Utc::now();
    let meta = NoteMeta {
        id: Uuid::new_v4().to_string(),
        title: title.to_string(),
        tags: Vec::new(),
        pinned: false,
        created: now,
        modified: now,
        category: Some(category),
        source_url: Some(source_url.to_string()),
    };
    let raw = frontmatter::update_note_raw(&meta, markdown);

    let file_path = create_file(
        &dir,
        &format!("{}.md", note_file_stem(title)),
        raw.as_bytes(),
    )?;

    let vault_root = Path::new(vault_path);
    let relative = crate::vault::path::to_portable_string(
        file_path.strip_prefix(vault_root).unwrap_or(&file_path),
    );
    Ok(NoteEntry {
        path: file_path.to_string_lossy().to_string(),
        relative_path: relative,
        meta,
        preview: markdown.lines().next().unwrap_or_default().to_string(),
        unread: false,
    })
}

/// Create a file under the first name that is free: `a.md`, `a 1.md`, `a 2.md` and so on. For
/// something new, which anybody can read who can read any new file.
fn create_file(dir: &Path, name: &str, data: &[u8]) -> Result<PathBuf, String> {
    let (stem, extension) = name.split_at(name.rfind('.').unwrap_or(name.len()));
    for counter in 0.. {
        let path = dir.join(match counter {
            0 => name.to_string(),
            _ => format!("{stem} {counter}{extension}"),
        });
        // Only saves work: it also says no when it could not look.
        if path.exists() {
            continue;
        }
        match crate::durable::create(&path, data, &Readers::Default) {
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            written => return written.map(|()| path).map_err(|error| error.to_string()),
        }
    }
    unreachable!("the unbounded filename collision loop always returns")
}

pub fn duplicate_note(path: &str, vault_path: &str) -> Result<NoteEntry, String> {
    let validated = ensure_note_path(vault_path, Path::new(path))?;
    let src = validated.as_path();

    let parent = src
        .parent()
        .ok_or_else(|| "Note has no parent directory".to_string())?;
    let raw = fs::read_to_string(src).map_err(|e| e.to_string())?;
    let readers = Readers::of(src).map_err(|error| error.to_string())?;
    let filename = src
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    let (mut meta, body) = frontmatter::parse_note(&raw, &filename);
    let source_title = meta.title.clone();
    let base_title = format!("{} copy", source_title.trim_end());
    // The number goes after the capped stem, not into the title before capping: on a long title
    // the cap would cut it off again, and every candidate would be the same taken name.
    let stem = note_file_stem(&base_title);

    let now = Utc::now();
    meta.id = Uuid::new_v4().to_string();
    meta.pinned = false;
    meta.created = now;
    meta.modified = now;

    for copy_number in 1.. {
        let (copy_title, copy_path) = match copy_number {
            1 => (base_title.clone(), parent.join(format!("{stem}.md"))),
            _ => (
                format!("{base_title} {copy_number}"),
                parent.join(format!("{stem} {copy_number}.md")),
            ),
        };
        if copy_path.exists() {
            continue;
        }
        meta.title = copy_title;
        let body = retitle_leading_heading(&body, &source_title, &meta.title);
        let copy_raw = frontmatter::merge_frontmatter(&raw, &meta, &body);
        match crate::durable::create(&copy_path, copy_raw.as_bytes(), &readers) {
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            written => written.map_err(|error| error.to_string())?,
        }
        let written = fs::metadata(&copy_path).ok();
        return read_note_entry_from_str(&copy_raw, &copy_path, Path::new(vault_path), written);
    }
    unreachable!("the unbounded filename collision loop always returns")
}

fn retitle_leading_heading(body: &str, old_title: &str, new_title: &str) -> String {
    let trimmed = body.trim_start();
    let leading_len = body.len() - trimmed.len();
    let first_line_end = trimmed.find('\n').unwrap_or(trimmed.len());
    let first_line = &trimmed[..first_line_end];
    let heading_len = first_line.chars().take_while(|&c| c == '#').count();

    if !(1..=6).contains(&heading_len) {
        return body.to_string();
    }

    let Some(heading_title) = first_line[heading_len..].strip_prefix(' ') else {
        return body.to_string();
    };
    if !heading_title.trim().eq_ignore_ascii_case(old_title.trim()) {
        return body.to_string();
    }

    let mut retitled = String::with_capacity(body.len() + new_title.len());
    retitled.push_str(&body[..leading_len]);
    retitled.push_str(&"#".repeat(heading_len));
    retitled.push(' ');
    retitled.push_str(new_title);
    retitled.push_str(&trimmed[first_line_end..]);
    retitled
}

pub fn create_notebook(
    vault_path: &str,
    parent_relative: Option<&str>,
    name: &str,
) -> Result<NotebookEntry, String> {
    let parent_relative = parent_relative
        .ok_or_else(|| "Notebooks must be created beneath a PARA category".to_string())?;
    let requested_parent = Path::new(vault_path).join(safe_relative_path(parent_relative)?);
    let (parent, _) = ensure_para_destination_dir(vault_path, &requested_parent)?;
    let dir_path = parent.join(safe_child_name(name)?);
    if dir_path.exists() {
        return Err("Notebook already exists".to_string());
    }

    fs::create_dir_all(&dir_path).map_err(|e| e.to_string())?;

    let vault_root = Path::new(vault_path);
    let relative = crate::vault::path::to_portable_string(
        dir_path.strip_prefix(vault_root).unwrap_or(&dir_path),
    );

    Ok(NotebookEntry {
        name: name.to_string(),
        path: dir_path.to_string_lossy().to_string(),
        relative_path: relative,
        children: Vec::new(),
        note_count: 0,
    })
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct TrashedNoteManifest {
    note_id: String,
    original_relative_path: String,
    #[serde(default)]
    quick_access_index: Option<usize>,
    /// Detects a file replaced after deletion even when legacy frontmatter has no ID.
    #[serde(default)]
    content_sha256: Option<String>,
}

fn trashed_note_manifest_path(trash_note: &Path) -> PathBuf {
    let filename = trash_note.file_name().unwrap_or_default().to_string_lossy();
    trash_note.with_file_name(format!("{filename}.restore.json"))
}

/// The SHA-256 of `content` as lowercase hex, two digits per byte: 64 characters.
///
/// Saves, the file watcher and Trash compare this text, Trash restore manifests persist it, and
/// the semantic index stores it for each note. Text an earlier build wrote must keep matching, so
/// its form never changes.
pub(crate) fn content_sha256(content: &[u8]) -> String {
    Sha256::digest(content)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn ensure_file_identity(
    path: &Path,
    expected: &same_file::Handle,
    label: &str,
) -> Result<(), String> {
    let current = same_file::Handle::from_path(path)
        .map_err(|error| format!("Could not identify {label}: {error}"))?;
    if &current != expected {
        return Err(format!("{label} was replaced by another writer"));
    }
    Ok(())
}

fn read_file_snapshot(path: &Path, label: &str) -> Result<(same_file::Handle, Vec<u8>), String> {
    let mut file = File::open(path).map_err(|error| format!("Could not open {label}: {error}"))?;
    let identity = same_file::Handle::from_file(
        file.try_clone()
            .map_err(|error| format!("Could not identify {label}: {error}"))?,
    )
    .map_err(|error| format!("Could not identify {label}: {error}"))?;
    let mut content = Vec::new();
    file.read_to_end(&mut content)
        .map_err(|error| format!("Could not read {label}: {error}"))?;
    Ok((identity, content))
}

fn ensure_file_snapshot(
    path: &Path,
    expected_identity: &same_file::Handle,
    expected_hash: &str,
    label: &str,
) -> Result<(), String> {
    let (identity, content) = read_file_snapshot(path, label)?;
    if &identity != expected_identity {
        return Err(format!("{label} was replaced by another writer"));
    }
    if content_sha256(&content) != expected_hash {
        return Err(format!("{label} was changed by another writer"));
    }
    Ok(())
}

const NOTE_CHANGED_BEFORE_TRASH: &str =
    "The note changed since it was last read, so it was not moved to Trash";

pub fn delete_note(vault_path: &str, note_path: &str) -> Result<(), String> {
    delete_note_inner(vault_path, note_path, None, false)
}

/// [`delete_note`] only if the note is still at `expected_revision`; otherwise it stays.
pub fn delete_note_if_revision(
    vault_path: &str,
    note_path: &str,
    expected_revision: &str,
) -> Result<(), String> {
    delete_note_inner(vault_path, note_path, Some(expected_revision), false)
}

fn delete_note_inner(
    vault_path: &str,
    note_path: &str,
    expected_revision: Option<&str>,
    fail_manifest_write: bool,
) -> Result<(), String> {
    let validated = ensure_note_path(vault_path, Path::new(note_path))?;
    let src = validated.as_path();
    let vault_root = canonicalize_path(Path::new(vault_path), "vault path")?;

    let raw = fs::read_to_string(src).map_err(|error| error.to_string())?;
    let source_hash = content_sha256(raw.as_bytes());
    if expected_revision.is_some_and(|expected| expected != source_hash) {
        return Err(NOTE_CHANGED_BEFORE_TRASH.to_string());
    }
    let filename = src.file_name().unwrap_or_default().to_string_lossy();
    let note_id = frontmatter::parse_note(&raw, &filename).0.id;
    let original_relative_path = src
        .strip_prefix(&vault_root)
        .map_err(|_| "Note path must stay inside the active vault".to_string())?
        .to_string_lossy()
        .replace('\\', "/");
    let mut quick_access = load_quick_access_entries(vault_path)?;
    let quick_access_index = quick_access.iter().position(|entry| {
        (!note_id.is_empty() && entry.note_id.as_deref() == Some(note_id.as_str()))
            || entry.relative_path == original_relative_path
    });
    let original_quick_access = quick_access.clone();

    let trash_dir = helixnotes_dir(vault_path).join("trash");
    fs::create_dir_all(&trash_dir).map_err(|e| e.to_string())?;
    let manifest = TrashedNoteManifest {
        note_id,
        original_relative_path,
        quick_access_index,
        content_sha256: Some(source_hash),
    };
    let manifest_data = serde_json::to_vec_pretty(&manifest).map_err(|error| error.to_string())?;

    let restore_quick_access = || match quick_access_index {
        Some(_) => save_quick_access_entries(vault_path, &original_quick_access),
        None => Ok(()),
    };
    if let Some(index) = quick_access_index {
        quick_access.remove(index);
        save_quick_access_entries(vault_path, &quick_access)?;
    }

    let filename = src
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();

    let timestamp = Utc::now().format("%Y%m%d%H%M%S%3f");
    let trash_name = format!("{}_{}", timestamp, filename);
    let dest = match crate::vault::relocation::relocate_file(
        &vault_root,
        src,
        &trash_dir,
        std::ffi::OsStr::new(&trash_name),
        // Only the text read above, which the restore metadata describes: a note changed since
        // stays where it is.
        |bytes| {
            if Some(content_sha256(bytes).as_str()) == manifest.content_sha256.as_deref() {
                Ok(bytes.to_vec())
            } else {
                Err(NOTE_CHANGED_BEFORE_TRASH.to_string())
            }
        },
    ) {
        Ok(path) => path,
        Err(error) => {
            restore_quick_access().map_err(|rollback_error| {
                format!(
                    "Repair required: Could not delete note ({error}); Quick Access rollback also failed: {rollback_error}"
                )
            })?;
            return Err(error);
        }
    };
    let manifest_path = trashed_note_manifest_path(&dest);
    let (destination_identity, destination_content) =
        match read_file_snapshot(&dest, "the note in Trash") {
            Ok(snapshot) => snapshot,
            Err(error) => {
                let note_rollback = rollback_note_relocation(
                    &vault_root.to_string_lossy(),
                    &dest,
                    raw.as_bytes(),
                    src,
                    raw.as_bytes(),
                );
                let quick_access_rollback = restore_quick_access();
                return Err(rolled_back(
                    "Could not verify the note in Trash",
                    &error,
                    &note_rollback,
                    &quick_access_rollback,
                ));
            }
        };
    let expected_hash = manifest.content_sha256.as_deref().unwrap_or_default();
    if content_sha256(&destination_content) != expected_hash {
        return Err(
            "Repair required: the note in Trash was replaced before its restore metadata could be saved"
                .to_string(),
        );
    }
    let manifest_write = if fail_manifest_write {
        Err("injected Trash manifest write failure".to_string())
    } else {
        ensure_file_snapshot(
            &dest,
            &destination_identity,
            expected_hash,
            "the note in Trash",
        )
        .and_then(|_| {
            crate::durable::create(&manifest_path, &manifest_data, &Readers::Default)
                .map_err(|error| error.to_string())
        })
        .and_then(|_| {
            ensure_file_snapshot(
                &dest,
                &destination_identity,
                expected_hash,
                "the note in Trash",
            )
        })
    };
    if let Err(error) = manifest_write {
        let _ = fs::remove_file(&manifest_path);
        let note_rollback = rollback_owned_note_relocation(
            vault_path,
            &dest,
            &destination_identity,
            src,
            raw.as_bytes(),
        );
        let quick_access_rollback = restore_quick_access();
        return Err(rolled_back(
            "Could not save Trash restore metadata",
            &error,
            &note_rollback,
            &quick_access_rollback,
        ));
    }
    Ok(())
}

pub fn delete_notebook(vault_path: &str, notebook_path: &str) -> Result<(), String> {
    let validated = ensure_notebook_path(vault_path, Path::new(notebook_path))?;
    reject_category_root(vault_path, validated.as_path(), "deleted")?;
    let src = validated.as_path();

    let trash_dir = helixnotes_dir(vault_path).join("trash");
    fs::create_dir_all(&trash_dir).map_err(|e| e.to_string())?;

    let mut dirname = src
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();

    let timestamp = Utc::now().format("%Y%m%d%H%M%S%3f");
    // A name can have 255 bytes, and the time and `.meta` go around this one. The record has it whole.
    while dirname.len() > 232 {
        dirname.pop();
    }
    let trash_name = format!("{}_{}", timestamp, dirname);
    let dest = trash_dir.join(&trash_name);

    // Restore reads where the notebook was from here. The notebook path is a real one, so it is not
    // below a vault that was opened through a symlink.
    let vault = canonicalize_path(Path::new(vault_path), "vault path")?;
    let relative = crate::vault::path::to_portable_string(
        src.strip_prefix(&vault)
            .map_err(|error| error.to_string())?,
    );
    let meta_path = trash_dir.join(format!("{}.meta", trash_name));
    crate::durable::create(&meta_path, relative.as_bytes(), &Readers::Default)
        .map_err(|error| format!("Could not record where the notebook was: {error}"))?;

    crate::durable::rename_new(src, &dest).map_err(|error| {
        let _ = fs::remove_file(&meta_path);
        crate::durable::explain_rename(&error)
    })
}

/// Return every Markdown note below a validated notebook path.
///
/// This is used by integrations that must durably record descendant lifecycle changes
/// before a whole notebook is moved into trash.
pub fn notebook_note_paths(vault_path: &str, notebook_path: &str) -> Result<Vec<String>, String> {
    let validated = ensure_notebook_path(vault_path, Path::new(notebook_path))?;
    let mut paths = Vec::new();
    for entry in WalkDir::new(validated.as_path()).min_depth(1) {
        let entry = entry.map_err(|error| format!("Could not scan notebook: {error}"))?;
        if entry.file_type().is_file()
            && entry.path().extension().and_then(|value| value.to_str()) == Some("md")
        {
            paths.push(entry.path().to_string_lossy().to_string());
        }
    }
    Ok(paths)
}

/// Return every Markdown note below a validated trashed notebook.
pub fn trash_notebook_note_paths(
    vault_path: &str,
    trash_path: &str,
) -> Result<Vec<String>, String> {
    let validated = ensure_trash_entry(vault_path, Path::new(trash_path))?;
    if !validated.as_path().is_dir() {
        return Err("Trashed notebook does not exist".to_string());
    }
    let mut paths = Vec::new();
    for entry in WalkDir::new(validated.as_path()).min_depth(1) {
        let entry = entry.map_err(|error| format!("Could not scan trashed notebook: {error}"))?;
        if entry.file_type().is_file()
            && entry.path().extension().and_then(|value| value.to_str()) == Some("md")
        {
            paths.push(entry.path().to_string_lossy().to_string());
        }
    }
    Ok(paths)
}

#[cfg(test)]
pub fn rename_note(path: &str, new_title: &str, vault_path: &str) -> Result<String, String> {
    rename_note_with_outcome(path, new_title, vault_path).map(|outcome| outcome.path)
}

pub fn rename_note_with_outcome(
    path: &str,
    new_title: &str,
    vault_path: &str,
) -> Result<NoteMoveOutcome, String> {
    rename_note_with_outcome_inner(path, new_title, vault_path, None)
}

fn rename_note_with_outcome_inner(
    path: &str,
    new_title: &str,
    vault_path: &str,
    fail_link_write: Option<usize>,
) -> Result<NoteMoveOutcome, String> {
    let validated = ensure_note_path(vault_path, Path::new(path))?;
    let src = validated.as_path();
    let vault_root = canonicalize_path(Path::new(vault_path), "vault path")?;
    let canonical_vault = vault_root.to_string_lossy();

    let raw = fs::read_to_string(src).map_err(|e| e.to_string())?;
    let filename = src
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    let (mut meta, content) = frontmatter::parse_note(&raw, &filename);
    let old_title = meta.title.clone();
    let old_path_str = src.to_string_lossy().to_string();

    // Update frontmatter
    meta.title = new_title.to_string();
    meta.modified = Utc::now();
    if meta.id.is_empty() {
        meta.id = Uuid::new_v4().to_string();
    }
    let updated = frontmatter::merge_frontmatter(&raw, &meta, &content);

    let new_filename = note_file_stem(new_title);
    if new_filename.is_empty() {
        return Err("Note title must contain a valid filename character".to_string());
    }
    let new_path = src.parent().unwrap().join(format!("{}.md", new_filename));
    let source_identity = same_file::Handle::from_path(src)
        .map_err(|error| format!("Could not identify the note being renamed: {error}"))?;
    let same_file_target = if new_path == src {
        true
    } else if new_path.exists() {
        same_file::Handle::from_path(&new_path)
            .map(|identity| identity == source_identity)
            .map_err(|error| format!("Could not identify the rename destination: {error}"))?
    } else {
        false
    };
    if new_path.exists() && !same_file_target {
        return Err("A note with that name already exists".to_string());
    }
    if same_file_target && new_title == old_title {
        return Ok(NoteMoveOutcome {
            path: old_path_str.clone(),
            rewritten_paths: Vec::new(),
            note: note_content_from_raw(&old_path_str, updated, &filename),
        });
    }
    preflight_wikilink_reads(&canonical_vault, src)?;

    let published_path = if same_file_target {
        crate::vault::relocation::rewrite_file(&vault_root, src, |_| {
            Ok(updated.as_bytes().to_vec())
        })?;
        src.to_path_buf()
    } else {
        crate::vault::relocation::relocate_file(
            &vault_root,
            src,
            src.parent()
                .ok_or_else(|| "Note has no parent directory".to_string())?,
            new_path.file_name().unwrap_or_default(),
            |_| Ok(updated.as_bytes().to_vec()),
        )?
    };
    if !same_file_target && published_path != new_path {
        let rollback = rollback_note_relocation(
            &canonical_vault,
            &published_path,
            updated.as_bytes(),
            src,
            raw.as_bytes(),
        );
        let repair_prefix = if rollback.is_err() {
            "Repair required: "
        } else {
            ""
        };
        return Err(format!(
            "{repair_prefix}A note with that name appeared during the rename. Rename rollback: {}",
            rollback_result(&rollback)
        ));
    }

    let new_path_str = published_path.to_string_lossy().to_string();

    let link_update = match update_wikilinks_after_rename_with_fault(
        &canonical_vault,
        &old_path_str,
        &new_path_str,
        &old_title,
        new_title,
        fail_link_write,
    ) {
        Ok(update) => update,
        Err(error) => {
            let note_rollback = if same_file_target {
                crate::vault::relocation::rewrite_file(&vault_root, src, |_| {
                    Ok(raw.as_bytes().to_vec())
                })
            } else {
                rollback_note_relocation(
                    &canonical_vault,
                    &published_path,
                    updated.as_bytes(),
                    src,
                    raw.as_bytes(),
                )
            };
            let repair_prefix = if note_rollback.is_err() {
                "Repair required: "
            } else {
                ""
            };
            return Err(format!(
                "{repair_prefix}{error}. Note rollback: {}",
                rollback_result(&note_rollback)
            ));
        }
    };

    let authoritative_note = note_content_from_raw(
        &new_path_str,
        updated,
        &published_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy(),
    );
    Ok(NoteMoveOutcome {
        path: new_path_str,
        rewritten_paths: link_update.rewritten_paths(),
        note: authoritative_note,
    })
}

/// A linked note as it was before its links were changed, and as it was written.
struct RewrittenNote {
    path: PathBuf,
    before: String,
    after: String,
}

/// The notes whose links were changed, to put back if a later step fails.
struct WikilinkUpdate {
    vault_root: PathBuf,
    notes: Vec<RewrittenNote>,
}

impl WikilinkUpdate {
    fn rewritten_paths(&self) -> Vec<String> {
        self.notes
            .iter()
            .map(|note| note.path.to_string_lossy().to_string())
            .collect()
    }

    fn rollback(&self) -> Result<(), String> {
        let mut failures = Vec::new();
        for note in self.notes.iter().rev() {
            let restored = match fs::read_to_string(&note.path) {
                Ok(text) if text == note.before => Ok(()),
                Ok(text) if text == note.after => {
                    replace_linked_note(&self.vault_root, &note.path, &note.before)
                }
                Ok(_) => Err("it was changed by another writer, so it was kept".to_string()),
                Err(error) => Err(error.to_string()),
            };
            if let Err(error) = restored {
                failures.push(format!("{}: {error}", note.path.display()));
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "Could not restore rewritten backlinks: {}",
                failures.join("; ")
            ))
        }
    }
}

/// Replace a note whose links change, so that it is only ever its old or its new text. A symlink
/// stays one, and the note it names is replaced, but only inside the vault. A read-only note is
/// refused on every platform: replacing a file needs no write permission on it on Unix.
fn replace_linked_note(vault_root: &Path, path: &Path, text: &str) -> Result<(), String> {
    let target = canonicalize_path(path, "linked note")?;
    if !crate::vault::path::is_inside(&target, vault_root).map_err(|error| error.to_string())? {
        return Err("the note is outside the vault".to_string());
    }
    let metadata = fs::metadata(&target).map_err(|error| error.to_string())?;
    if metadata.permissions().readonly() {
        return Err("the note is read-only".to_string());
    }
    crate::durable::replace(&target, text.as_bytes(), crate::durable::Mode::Shared)
}

/// Whether a walked entry is a Markdown file, by the type the walk already has. A symlink that
/// leads nowhere is not one, but a symlink that cannot be followed is an error, because taking it
/// for something else would leave the note out unnoticed.
pub(super) fn is_walked_note(entry: &walkdir::DirEntry) -> Result<bool, String> {
    if entry.path().extension().and_then(|value| value.to_str()) != Some("md") {
        return Ok(false);
    }
    if !entry.path_is_symlink() {
        return Ok(entry.file_type().is_file());
    }
    match fs::metadata(entry.path()) {
        Ok(metadata) => Ok(metadata.is_file()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!(
            "Could not look at {}: {error}",
            entry.path().display()
        )),
    }
}

/// Every note in the vault that can link to another one.
fn linking_notes(vault_path: &str) -> Result<Vec<PathBuf>, String> {
    let helixnotes = helixnotes_dir(vault_path);
    let mut notes = Vec::new();
    // Sorted, so that a change that is cut off leaves the same notes changed on every filesystem.
    for entry in WalkDir::new(vault_path)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| !is_hidden(entry.path()) && !entry.path().starts_with(&helixnotes))
    {
        let entry = entry.map_err(|error| format!("Could not scan note links: {error}"))?;
        if is_walked_note(&entry)? {
            notes.push(entry.into_path());
        }
    }
    Ok(notes)
}

/// Update the wikilinks to a note that was renamed or moved, in every note of the vault. On an
/// error every note it had already changed has its old text again, or the error starts with
/// "Repair required".
fn update_wikilinks_after_rename_with_fault(
    vault_path: &str,
    old_path: &str,
    new_path: &str,
    old_title: &str,
    new_title: &str,
    fail_on_write: Option<usize>,
) -> Result<WikilinkUpdate, String> {
    let vault = Path::new(vault_path);

    // Vault-relative path ref (without .md), normalized to forward slashes so it
    // matches [[folder/note]] wikilinks on Windows (OS paths use backslashes there).
    let rel_ref = |p: &str| -> String {
        // Windows APIs may hand us a verbatim `\\?\` path for the renamed
        // source while the vault root is a normal path. Strip that namespace
        // lexically before comparing; the old source no longer exists, so it
        // cannot be canonicalized after the rename.
        let normalized_path = dunce::simplified(Path::new(p));
        let normalized_vault = dunce::simplified(vault);
        let rel = normalized_path
            .strip_prefix(normalized_vault)
            .map(|r| r.to_string_lossy().into_owned())
            .unwrap_or_else(|_| p.to_string())
            .replace('\\', "/");
        rel.strip_suffix(".md").unwrap_or(&rel).to_string()
    };
    let old_rel_ref = rel_ref(old_path);
    let new_rel_ref = rel_ref(new_path);

    let mut note_paths = linking_notes(vault_path)?;
    note_paths.retain(|path| path.to_string_lossy() != new_path);

    // Check if another note with the same old_title exists in the vault.
    // If so, title-based replacements (rules 1-3) are ambiguous and must be skipped,
    // because we can't tell which [[Old Title]] ref points to the renamed note
    // vs. the other note with the same title.
    let title_is_unique = !note_paths.iter().any(|path| {
        // Check if this note's filename (without .md) matches the old title
        path.file_stem()
            .and_then(|s| s.to_str())
            .map(|s| s.eq_ignore_ascii_case(old_title))
            .unwrap_or(false)
    });

    let relink = |content: &str| {
        let mut result = content.to_string();

        // Notes are saved as markdown with [[ref]] or [[ref|display]] syntax.
        // Update all wikilink forms that reference the renamed note:

        // Title-based rules only apply when the old title is unique in the vault.
        // If another note shares the same title, these would be ambiguous.
        if old_title != new_title && title_is_unique {
            // 1. Short title ref: [[Old Title]] → [[New Title]]
            result = result.replace(&format!("[[{}]]", old_title), &format!("[[{}]]", new_title));

            // 2. Short title with alias: [[Old Title|display]] → [[New Title|display]]
            result = result.replace(&format!("[[{}|", old_title), &format!("[[{}|", new_title));

            // 3. Short title as alias display: [[ref|Old Title]] → [[ref|New Title]]
            result = result.replace(&format!("|{}]]", old_title), &format!("|{}]]", new_title));
        }

        // Path-based rules are always safe (paths are unique).
        if old_rel_ref != new_rel_ref {
            // 4. Path-based ref: [[folder/Old Name]] → [[folder/New Name]]
            // 5. Path-based ref with alias: [[folder/Old Name|display]] → [[folder/New Name|display]]
            //    Also update the alias if it matches the old title.
            //    e.g. [[folder/Old Name|Old Title]] → [[folder/New Name|New Title]]
            if old_title != new_title {
                result = result.replace(
                    &format!("[[{}|{}]]", old_rel_ref, old_title),
                    &format!("[[{}|{}]]", new_rel_ref, new_title),
                );
            }
            // For aliases that DON'T match the old title, just update the ref part
            result = replace_path_refs(&result, &old_rel_ref, &new_rel_ref);
        }
        result
    };
    rewrite_linking_notes(vault_path, note_paths, relink, fail_on_write)
}

/// Point the wikilinks that name a note by its path to its new path, with or without an alias.
fn replace_path_refs(content: &str, old_ref: &str, new_ref: &str) -> String {
    content
        .replace(&format!("[[{old_ref}]]"), &format!("[[{new_ref}]]"))
        .replace(&format!("[[{old_ref}|"), &format!("[[{new_ref}|"))
}

/// Update the wikilinks that name a note of a moved notebook by its path, in one pass over the
/// vault. `notes` are relative to the notebook. An error leaves the links as it does for one note.
fn update_wikilinks_after_notebook_move(
    vault_path: &str,
    old_relative: &str,
    new_relative: &str,
    notes: &[PathBuf],
) -> Result<WikilinkUpdate, String> {
    let into_notebook = format!("[[{old_relative}/");
    let relink = |content: &str| {
        // Most notes hold no such link, and a notebook can hold many notes.
        if !content.contains(&into_notebook) {
            return content.to_string();
        }
        notes.iter().fold(content.to_string(), |content, note| {
            let note = crate::vault::path::to_portable_string(&note.with_extension(""));
            replace_path_refs(
                &content,
                &format!("{old_relative}/{note}"),
                &format!("{new_relative}/{note}"),
            )
        })
    };
    rewrite_linking_notes(vault_path, linking_notes(vault_path)?, relink, None)
}

/// Replace each note that `relink` changes. A note outside the vault, which a symlink shows in it, is
/// left as it is, because the app writes to nothing there. On an error every note it had already changed has its
/// old text again, or the error starts with "Repair required".
fn rewrite_linking_notes(
    vault_path: &str,
    note_paths: Vec<PathBuf>,
    relink: impl Fn(&str) -> String,
    fail_on_write: Option<usize>,
) -> Result<WikilinkUpdate, String> {
    let mut update = WikilinkUpdate {
        vault_root: canonicalize_path(Path::new(vault_path), "vault path")?,
        notes: Vec::new(),
    };
    let undo = |update: WikilinkUpdate, error: String| match update.rollback() {
        Ok(()) => error,
        Err(rollback_error) => format!("Repair required: {error}. {rollback_error}"),
    };
    for path in note_paths {
        let content = match fs::read_to_string(&path) {
            Ok(content) => content,
            Err(error) => {
                let error = format!("Could not read links in {}: {error}", path.display());
                return Err(undo(update, error));
            }
        };
        let result = relink(&content);
        if result != content {
            if crate::vault::path::is_inside(&path, &update.vault_root).is_ok_and(|inside| !inside)
            {
                log::warn!("Links in {path:?} stay as they are: the note is outside the vault");
                continue;
            }
            let written = if fail_on_write == Some(update.notes.len()) {
                Err("injected backlink write failure".to_string())
            } else {
                replace_linked_note(&update.vault_root, &path, &result)
            };
            if let Err(error) = written {
                let error = format!("Could not update links in {}: {error}", path.display());
                return Err(undo(update, error));
            }
            update.notes.push(RewrittenNote {
                path,
                before: content,
                after: result,
            });
        }
    }
    Ok(update)
}

fn preflight_wikilink_reads(vault_path: &str, source_path: &Path) -> Result<(), String> {
    for path in linking_notes(vault_path)? {
        if path != source_path {
            fs::read_to_string(&path)
                .map_err(|error| format!("Could not read links in {}: {error}", path.display()))?;
        }
    }
    Ok(())
}

/// Take a moved note back to `original_path` with its old text, unless it no longer holds the
/// `moved_bytes` that the move gave it.
fn rollback_note_relocation(
    vault_path: &str,
    moved_path: &Path,
    moved_bytes: &[u8],
    original_path: &Path,
    original_bytes: &[u8],
) -> Result<(), String> {
    let original_parent = original_path
        .parent()
        .ok_or_else(|| "Original note has no parent directory".to_string())?;
    let original_name = original_path
        .file_name()
        .ok_or_else(|| "Original note has no filename".to_string())?;
    if original_path.exists() {
        return Err(format!(
            "the original path is occupied; the note remains at {}",
            moved_path.display()
        ));
    }
    let restored = crate::vault::relocation::relocate_file(
        Path::new(vault_path),
        moved_path,
        original_parent,
        original_name,
        |current| {
            if current == moved_bytes {
                Ok(original_bytes.to_vec())
            } else {
                Err(format!(
                    "the note was changed by another writer and remains at {}",
                    moved_path.display()
                ))
            }
        },
    )?;
    if restored != original_path {
        let returned = crate::vault::relocation::relocate_file(
            Path::new(vault_path),
            &restored,
            moved_path
                .parent()
                .ok_or_else(|| "Moved note has no parent directory".to_string())?,
            moved_path
                .file_name()
                .ok_or_else(|| "Moved note has no filename".to_string())?,
            |_| Ok(original_bytes.to_vec()),
        );
        return Err(format!(
            "the original path became occupied during rollback; returning the note to its prior location: {}",
            match returned {
                Ok(path) => path.display().to_string(),
                Err(error) => error,
            }
        ));
    }
    Ok(())
}

fn rollback_owned_note_relocation(
    vault_path: &str,
    moved_path: &Path,
    expected_identity: &same_file::Handle,
    original_path: &Path,
    original_bytes: &[u8],
) -> Result<(), String> {
    ensure_file_identity(moved_path, expected_identity, "the relocated note")?;
    rollback_note_relocation(
        vault_path,
        moved_path,
        original_bytes,
        original_path,
        original_bytes,
    )
}

/// Give a notebook another name, which moves it within its folder. Its notes keep their text.
pub fn rename_notebook_with_active(
    vault_path: &str,
    path: &str,
    new_name: &str,
    active_note_path: Option<&str>,
) -> Result<MoveNotebookOutcome, String> {
    let src = ensure_notebook_path(vault_path, Path::new(path))?;
    reject_category_root(vault_path, &src, "renamed")?;
    let parent = src.parent().ok_or("Notebook has no parent folder")?;
    let dest = parent.join(safe_child_name(new_name)?);
    if is_taken(&src, &dest) {
        return Err("A notebook with that name already exists".to_string());
    }
    relocate_notebook(vault_path, &src, &dest, None, active_note_path)
}

/// Whether another file or folder has the name that `src` is to get. Where case makes no
/// difference, a name that only changes in case is that of `src` itself.
fn is_taken(src: &Path, dest: &Path) -> bool {
    let only_case_changes = dest != src
        && dest.to_string_lossy().to_lowercase() == src.to_string_lossy().to_lowercase()
        && same_file::is_same_file(src, dest).unwrap_or(false);
    dest.exists() && !only_case_changes
}

#[derive(Debug, Clone)]
pub struct NoteMoveOutcome {
    pub path: String,
    pub rewritten_paths: Vec<String>,
    pub note: NoteContent,
}

#[cfg(test)]
pub fn move_note(vault_path: &str, note_path: &str, dest_notebook: &str) -> Result<String, String> {
    move_note_with_outcome(vault_path, note_path, dest_notebook).map(|outcome| outcome.path)
}

pub fn move_note_with_outcome(
    vault_path: &str,
    note_path: &str,
    dest_notebook: &str,
) -> Result<NoteMoveOutcome, String> {
    move_note_with_outcome_inner(vault_path, note_path, dest_notebook, None)
}

fn move_note_with_outcome_inner(
    vault_path: &str,
    note_path: &str,
    dest_notebook: &str,
    fail_link_write: Option<usize>,
) -> Result<NoteMoveOutcome, String> {
    let validated = ensure_note_path(vault_path, Path::new(note_path))?;
    let src = validated.as_path();
    let vault_root = canonicalize_path(Path::new(vault_path), "vault path")?;
    let canonical_vault = vault_root.to_string_lossy();
    let (dest_dir, category) = ensure_para_destination_dir(vault_path, Path::new(dest_notebook))?;
    if src.parent() == Some(dest_dir.as_path()) {
        return Err("Note is already in that location".to_string());
    }

    // Quick Access is authoritative user state, so malformed data must stop the move
    // before the source is changed. The exact replacement path is filled in after the
    // relocation has chosen its collision-safe filename.
    let mut quick_access = load_quick_access_entries(vault_path)?;
    let original_quick_access = quick_access.clone();
    let old_relative = src
        .strip_prefix(&vault_root)
        .map_err(|_| "Note path must stay inside the active vault".to_string())?
        .to_string_lossy()
        .replace('\\', "/");
    let source_raw = fs::read_to_string(src).map_err(|error| error.to_string())?;
    let source_filename = src.file_name().unwrap_or_default().to_string_lossy();
    let source_id = frontmatter::parse_note(&source_raw, &source_filename).0.id;
    let quick_access_position = quick_access.iter().position(|entry| {
        (!source_id.is_empty() && entry.note_id.as_deref() == Some(source_id.as_str()))
            || entry.relative_path == old_relative
    });
    preflight_wikilink_reads(&canonical_vault, src)?;

    let filename = src.file_name().unwrap_or_default();
    let title = std::cell::RefCell::new(None);
    let original_bytes = std::cell::RefCell::new(None);
    let published_bytes = std::cell::RefCell::new(None);
    let old_path = src.to_string_lossy().to_string();
    let dest =
        crate::vault::relocation::relocate_file(&vault_root, src, &dest_dir, filename, |raw| {
            original_bytes.replace(Some(raw.to_vec()));
            let raw = std::str::from_utf8(raw)
                .map_err(|error| format!("Note is not valid UTF-8: {error}"))?;
            let filename = filename.to_string_lossy();
            title.replace(Some(
                frontmatter::extract_title(raw)
                    .unwrap_or_else(|| frontmatter::filename_to_title(&filename)),
            ));
            let bytes = frontmatter::set_category(raw, category)?.into_bytes();
            published_bytes.replace(Some(bytes.clone()));
            Ok(bytes)
        })?;
    let title = title
        .into_inner()
        .ok_or_else(|| "Could not determine moved note title".to_string())?;
    let original_bytes = original_bytes
        .into_inner()
        .ok_or_else(|| "Could not retain the original note for rollback".to_string())?;
    let published_raw = String::from_utf8(
        published_bytes
            .into_inner()
            .ok_or_else(|| "Could not retain authoritative moved note content".to_string())?,
    )
    .map_err(|error| format!("Moved note is not valid UTF-8: {error}"))?;
    let new_path = dest.to_string_lossy().to_string();
    let link_update = match update_wikilinks_after_rename_with_fault(
        &canonical_vault,
        &old_path,
        &new_path,
        &title,
        &title,
        fail_link_write,
    ) {
        Ok(update) => update,
        Err(error) => {
            return match rollback_note_relocation(
                &canonical_vault,
                &dest,
                published_raw.as_bytes(),
                Path::new(&old_path),
                &original_bytes,
            ) {
                Ok(()) => Err(error),
                Err(rollback_error) => Err(format!(
                    "Repair required: {error}; the note relocation could not be fully rolled back: {rollback_error}"
                )),
            };
        }
    };

    if let Some(position) = quick_access_position {
        quick_access[position].relative_path = dest
            .strip_prefix(&vault_root)
            .map_err(|_| "Moved note escaped the active vault".to_string())?
            .to_string_lossy()
            .replace('\\', "/");
        if let Err(error) = save_quick_access_entries(vault_path, &quick_access) {
            let link_rollback = link_update.rollback();
            let note_rollback = rollback_note_relocation(
                &canonical_vault,
                &dest,
                published_raw.as_bytes(),
                Path::new(&old_path),
                &original_bytes,
            );
            let quick_access_rollback =
                save_quick_access_entries(vault_path, &original_quick_access);
            let repair_prefix = if link_rollback.is_err()
                || note_rollback.is_err()
                || quick_access_rollback.is_err()
            {
                "Repair required: "
            } else {
                ""
            };
            return Err(format!(
                "{repair_prefix}Could not update Quick Access after moving the note: {error}. Backlink rollback: {}. Note rollback: {}. Quick Access rollback: {}",
                rollback_result(&link_rollback),
                rollback_result(&note_rollback),
                rollback_result(&quick_access_rollback),
            ));
        }
    }
    let authoritative_note = note_content_from_raw(
        &new_path,
        published_raw,
        &dest.file_name().unwrap_or_default().to_string_lossy(),
    );
    Ok(NoteMoveOutcome {
        path: new_path,
        rewritten_paths: link_update.rewritten_paths(),
        note: authoritative_note,
    })
}

/// What to tell the user about a delete or restore that failed after the note had moved.
fn rolled_back(
    failure: &str,
    error: &str,
    note: &Result<(), String>,
    quick_access: &Result<(), String>,
) -> String {
    let repair_prefix = if note.is_err() || quick_access.is_err() {
        "Repair required: "
    } else {
        ""
    };
    format!(
        "{repair_prefix}{failure}: {error}. Note rollback: {}. Quick Access rollback: {}",
        rollback_result(note),
        rollback_result(quick_access)
    )
}

fn rollback_result(result: &Result<(), String>) -> &str {
    match result {
        Ok(()) => "completed",
        Err(error) => error,
    }
}

fn ensure_para_destination_dir(
    vault_path: &str,
    requested_path: &Path,
) -> Result<(PathBuf, ParaCategory), String> {
    let metadata = fs::symlink_metadata(requested_path)
        .map_err(|error| format!("Invalid PARA destination: {error}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("PARA destination must be a real directory".to_string());
    }

    let vault = canonicalize_path(Path::new(vault_path), "vault path")?;
    let destination = canonicalize_path(requested_path, "PARA destination")?;
    let relative = destination
        .strip_prefix(&vault)
        .map_err(|_| "PARA destination must stay inside the active vault".to_string())?;
    let relative = relative.to_string_lossy();
    let category = para::category_for_relative_path(&relative)
        .ok_or_else(|| "Notes must stay inside one of the four PARA categories".to_string())?;

    Ok((destination, category))
}

/// Where notes with no category wait for the user to file them.
pub fn unfiled_dir(vault_path: &str) -> PathBuf {
    helixnotes_dir(vault_path).join(para::UNFILED_DIR)
}

fn ensure_unfiled_directory(vault_path: &str, create: bool) -> Result<PathBuf, String> {
    let vault = canonicalize_path(Path::new(vault_path), "vault path")?;
    let app_data_path = helixnotes_dir(vault_path);
    let holding_path = unfiled_dir(vault_path);

    let app_data_metadata = fs::symlink_metadata(&app_data_path)
        .map_err(|error| format!("Invalid vault app-data directory: {error}"))?;
    if app_data_metadata.file_type().is_symlink() || !app_data_metadata.is_dir() {
        return Err("vault app-data directory must be a real directory".to_string());
    }
    if create {
        match fs::create_dir(&holding_path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(format!("Could not create Holding Area: {error}")),
        }
    }
    let holding_metadata = fs::symlink_metadata(&holding_path)
        .map_err(|error| format!("Invalid Holding Area directory: {error}"))?;
    if holding_metadata.file_type().is_symlink() || !holding_metadata.is_dir() {
        return Err("Holding Area directory must be a real directory".to_string());
    }

    let app_data = canonicalize_path(&app_data_path, "vault app-data directory")?;
    let holding = canonicalize_path(&holding_path, "Holding Area directory")?;
    if app_data.parent() != Some(vault.as_path())
        || app_data.file_name().and_then(|name| name.to_str()) != Some(".helixnotes")
        || holding.parent() != Some(app_data.as_path())
    {
        return Err(
            "Holding Area must stay inside the active vault app-data directory".to_string(),
        );
    }

    Ok(holding)
}

fn ensure_unfiled_note_path(vault_path: &str, requested_path: &Path) -> Result<PathBuf, String> {
    let holding = ensure_unfiled_directory(vault_path, false)?;

    let metadata = fs::symlink_metadata(requested_path)
        .map_err(|error| format!("Invalid Holding Area note path: {error}"))?;
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || requested_path
            .extension()
            .and_then(|extension| extension.to_str())
            != Some("md")
    {
        return Err("Holding Area note must be a regular Markdown file".to_string());
    }

    let requested = canonicalize_path(requested_path, "Holding Area note path")?;
    if requested.parent() != Some(holding.as_path()) {
        return Err("That note is not waiting in the active vault Holding Area".to_string());
    }

    Ok(requested)
}

fn ensure_category_destination(
    vault_path: &str,
    category: ParaCategory,
) -> Result<PathBuf, String> {
    let vault = canonicalize_path(Path::new(vault_path), "vault path")?;
    let destination_path = Path::new(vault_path).join(category.folder_name());
    let metadata = fs::symlink_metadata(&destination_path)
        .map_err(|error| format!("Invalid PARA category destination: {error}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("PARA category destination must be a real directory".to_string());
    }

    let destination = canonicalize_path(&destination_path, "PARA category destination")?;
    if destination.parent() != Some(vault.as_path())
        || destination.file_name().and_then(|name| name.to_str()) != Some(category.folder_name())
    {
        return Err("PARA category destination must stay inside the active vault".to_string());
    }

    Ok(destination)
}

/// Put every note in the folder its own category calls for, and collect the ones that
/// have no category and so cannot be filed.
pub fn reconcile_categories(vault_path: &str) -> Result<para::ReconcileReport, String> {
    para::reconcile_vault(vault_path)
}

/// Notes waiting in the holding area for the user to give them a category.
pub fn list_unfiled_notes(vault_path: &str) -> Result<Vec<NoteEntry>, String> {
    let dir = unfiled_dir(vault_path);
    if !dir.is_dir() {
        return Ok(Vec::new());
    }

    let root = Path::new(vault_path);
    let mut notes: Vec<NoteEntry> = fs::read_dir(&dir)
        .map_err(|e| e.to_string())?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter_map(|path| ensure_unfiled_note_path(vault_path, &path).ok())
        .filter_map(|path| read_note_entry(&path, root).ok())
        .collect();

    notes.sort_by(|a, b| compare_natural_names(&a.meta.title, &b.meta.title));
    Ok(notes)
}

/// Give an unfiled note a category and move it into that category's folder.
///
/// Writes the category onto the note first, because the note is the source of truth; the
/// move only puts the file where the note now says it belongs.
pub fn file_unfiled_note(
    vault_path: &str,
    note_path: &str,
    category: &str,
) -> Result<String, String> {
    let category = ParaCategory::from_name(category)
        .ok_or_else(|| format!("Not a PARA category: {}", category))?;

    let src = ensure_unfiled_note_path(vault_path, Path::new(note_path))?;
    let dest_dir = ensure_category_destination(vault_path, category)?;

    let filename = src.file_name().unwrap_or_default();
    crate::vault::relocation::relocate_file(
        Path::new(vault_path),
        &src,
        &dest_dir,
        filename,
        |raw| {
            let raw = std::str::from_utf8(raw)
                .map_err(|error| format!("Note is not valid UTF-8: {error}"))?;
            frontmatter::set_category(raw, category).map(String::into_bytes)
        },
    )
    .map(|p| p.to_string_lossy().to_string())
}

/// Refuse an operation that would rename, move, or delete one of the four category
/// folders. They are fixed by the method, so protecting them here covers every caller
/// rather than relying on the UI to hide the option.
fn reject_category_root(vault_path: &str, target: &Path, verb: &str) -> Result<(), String> {
    // `target` has its symlinks resolved.
    let vault = canonicalize_path(Path::new(vault_path), "vault path")?;
    let relative = match target.strip_prefix(vault) {
        Ok(rel) => rel.to_string_lossy().to_string(),
        Err(_) => return Ok(()),
    };
    if para::is_category_root(&relative) {
        return Err(format!(
            "PARA categories are fixed and cannot be {}: {}",
            verb, relative
        ));
    }
    Ok(())
}

pub struct MoveNotebookOutcome {
    pub path: String,
    pub active_note: Option<NoteContent>,
}

pub fn move_notebook_with_active(
    vault_path: &str,
    notebook_path: &str,
    dest_parent: &str,
    active_note_path: Option<&str>,
) -> Result<MoveNotebookOutcome, String> {
    let src = ensure_notebook_path(vault_path, Path::new(notebook_path))?;
    reject_category_root(vault_path, &src, "moved")?;
    let (dest_parent_path, destination_category) =
        ensure_para_destination_dir(vault_path, Path::new(dest_parent))?;

    // No-op if already in that parent
    if src.parent() == Some(dest_parent_path.as_path()) {
        return Err("Notebook is already in that location".to_string());
    }

    let dest = dest_parent_path.join(src.file_name().unwrap_or_default());

    // Prevent moving into itself or a descendant
    if dest.starts_with(&src) {
        return Err("Cannot move a notebook into itself or its descendants".to_string());
    }

    if dest.exists() {
        return Err("A notebook with that name already exists in the destination".to_string());
    }
    let category = Some(destination_category);
    relocate_notebook(vault_path, &src, &dest, category, active_note_path)
}

/// Move the notebook `src` to `dest` with everything that names it or its notes by path: links,
/// Quick Access and icons. Its notes are filed under `category`, if there is one. A failure puts
/// all of it back.
fn relocate_notebook(
    vault_path: &str,
    src: &Path,
    dest: &Path,
    category: Option<ParaCategory>,
    active_note_path: Option<&str>,
) -> Result<MoveNotebookOutcome, String> {
    // `src` has its symlinks resolved, so the vault it is compared with has to as well.
    let vault = canonicalize_path(Path::new(vault_path), "vault path")?;
    let vault_path = vault.to_str().ok_or("Vault path is not valid UTF-8")?;
    let relative_to_vault = |path: &Path| {
        path.strip_prefix(&vault)
            .map(crate::vault::path::to_portable_string)
            .map_err(|_| "Notebook must stay inside the active vault".to_string())
    };
    let old_relative = relative_to_vault(src)?;
    let new_relative = relative_to_vault(dest)?;
    let active_relative = active_note_path
        .map(|active_path| {
            ensure_note_path(vault_path, Path::new(active_path))?
                .strip_prefix(src)
                .map(Path::to_path_buf)
                .map_err(|_| "Active note is not inside the notebook being moved".to_string())
        })
        .transpose()?;

    let mut notes = Vec::new();
    let mut rewrites = Vec::new();
    for entry in WalkDir::new(src).sort_by_file_name() {
        let entry = entry.map_err(|error| format!("Could not scan notebook: {error}"))?;
        let path = entry.path();
        if !is_walked_note(&entry)? {
            continue;
        }
        let relative_path = path
            .strip_prefix(src)
            .map_err(|error| error.to_string())?
            .to_path_buf();
        notes.push(relative_path.clone());
        let Some(category) = category else { continue };
        let before = fs::read(path)
            .map_err(|error| format!("Could not read {}: {error}", path.display()))?;
        let raw = std::str::from_utf8(&before)
            .map_err(|error| format!("{} is not valid UTF-8: {error}", path.display()))?;
        let after = frontmatter::set_category(raw, category)?.into_bytes();
        rewrites.push(crate::vault::relocation::DirectoryRewrite {
            relative_path,
            before,
            after,
        });
    }
    preflight_wikilink_reads(vault_path, src)?;

    let mut quick_access = load_quick_access_entries(vault_path)?;
    let original_quick_access = quick_access.clone();
    let old_prefix = format!("{old_relative}/");
    let mut quick_access_changed = false;
    for entry in &mut quick_access {
        if let Some(rest) = entry.relative_path.strip_prefix(&old_prefix) {
            entry.relative_path = format!("{new_relative}/{rest}");
            quick_access_changed = true;
        }
    }

    let original_icons = load_notebook_icons(vault_path)?;
    let updated_icons = remap_notebook_icons(&original_icons, &old_relative, &new_relative);
    let icons_changed = updated_icons != original_icons;

    let mut transaction =
        crate::vault::relocation::relocate_directory(&vault, src, dest, rewrites)?;
    if let Err(error) = transaction.forget_record() {
        let rollback = transaction.rollback().err().into_iter().collect();
        return Err(notebook_move_failure(error, rollback, false));
    }

    let link_update = match update_wikilinks_after_notebook_move(
        vault_path,
        &old_relative,
        &new_relative,
        &notes,
    ) {
        Ok(update) => update,
        Err(error) => {
            let rollback = rollback_notebook_move(
                vault_path,
                transaction,
                &WikilinkUpdate {
                    vault_root: vault.clone(),
                    notes: Vec::new(),
                },
                &original_quick_access,
                &original_icons,
            );
            return Err(notebook_move_failure(error, rollback, false));
        }
    };

    if quick_access_changed {
        if let Err(error) = save_quick_access_entries(vault_path, &quick_access) {
            let rollback = rollback_notebook_move(
                vault_path,
                transaction,
                &link_update,
                &original_quick_access,
                &original_icons,
            );
            return Err(notebook_move_failure(
                format!("Could not update Quick Access after moving the notebook: {error}"),
                rollback,
                false,
            ));
        }
    }
    if icons_changed {
        if let Err(error) = save_notebook_icons(vault_path, &updated_icons) {
            let rollback = rollback_notebook_move(
                vault_path,
                transaction,
                &link_update,
                &original_quick_access,
                &original_icons,
            );
            return Err(notebook_move_failure(
                format!("Could not update notebook icons after the move: {error}"),
                rollback,
                false,
            ));
        }
    }

    // Acquire the active document's final category/backlink-rewritten bytes while the
    // directory transaction can still roll back. After that, commands must not fail in a
    // way that strands the frontend on the vanished source path.
    let active_note = match active_relative {
        Some(relative) => {
            let active_path = dest.join(relative);
            let reported_path = active_path.to_string_lossy().to_string();
            match read_note(vault_path, &reported_path) {
                Ok(note) => Some(note),
                Err(error) => {
                    let rollback = rollback_notebook_move(
                        vault_path,
                        transaction,
                        &link_update,
                        &original_quick_access,
                        &original_icons,
                    );
                    return Err(notebook_move_failure(
                        format!("Could not acquire the moved active note: {error}"),
                        rollback,
                        false,
                    ));
                }
            }
        }
        None => None,
    };

    Ok(MoveNotebookOutcome {
        path: dest.to_string_lossy().to_string(),
        active_note,
    })
}

fn notebook_move_failure(
    error: String,
    rollback_failures: Vec<String>,
    repair_already_required: bool,
) -> String {
    if rollback_failures.is_empty() && !repair_already_required {
        return format!("{error}. Notebook rollback completed");
    }
    let rollback = if rollback_failures.is_empty() {
        "rollback completed, but durable recovery still requires reconciliation".to_string()
    } else {
        format!("rollback incomplete: {}", rollback_failures.join("; "))
    };
    format!("Repair required: {error}. Notebook {rollback}")
}

fn remap_notebook_icons(
    icons: &std::collections::HashMap<String, String>,
    old_relative: &str,
    new_relative: &str,
) -> std::collections::HashMap<String, String> {
    let old_key = normalize_notebook_icon_key(old_relative);
    let new_key = normalize_notebook_icon_key(new_relative);
    let old_prefix = format!("{old_key}/");
    let (moved, mut remapped): (
        std::collections::HashMap<_, _>,
        std::collections::HashMap<_, _>,
    ) = icons
        .clone()
        .into_iter()
        .partition(|(key, _)| *key == old_key || key.starts_with(&old_prefix));
    // Last, because a deleted notebook can have left an icon under the new name.
    remapped.extend(
        moved
            .into_iter()
            .map(|(key, value)| (format!("{new_key}{}", &key[old_key.len()..]), value)),
    );
    remapped
}

fn save_notebook_icons(
    vault_path: &str,
    icons: &std::collections::HashMap<String, String>,
) -> Result<(), String> {
    let data = serde_json::to_string_pretty(icons).map_err(|error| error.to_string())?;
    crate::durable::replace(
        &helixnotes_dir(vault_path).join("notebook_icons.json"),
        data.as_bytes(),
        crate::durable::Mode::Shared,
    )
}

fn rollback_notebook_move(
    vault_path: &str,
    transaction: crate::vault::relocation::DirectoryRelocation,
    link_update: &WikilinkUpdate,
    quick_access: &[QuickAccessEntry],
    icons: &std::collections::HashMap<String, String>,
) -> Vec<String> {
    let mut failures = Vec::new();
    if let Err(error) = link_update.rollback() {
        failures.push(error);
    }
    if let Err(error) = transaction.rollback() {
        failures.push(error);
    }
    if let Err(error) = save_quick_access_entries(vault_path, quick_access) {
        failures.push(format!("Quick Access: {error}"));
    }
    if let Err(error) = save_notebook_icons(vault_path, icons) {
        failures.push(format!("notebook icons: {error}"));
    }
    failures
}

/// Remove a directory inside trash if it's empty (after restoring/deleting its last note).
fn cleanup_empty_trash_dir(vault_path: &str, dir: Option<&Path>) {
    let trash_dir = helixnotes_dir(vault_path).join("trash");
    if let Some(d) = dir {
        if d != trash_dir && d.starts_with(&trash_dir) {
            if let Ok(mut entries) = fs::read_dir(d) {
                if entries.next().is_none() {
                    let _ = fs::remove_dir(d);
                }
            }
        }
    }
}

pub fn get_trash_contents(vault_path: &str) -> Result<TrashContents, String> {
    let trash_dir = helixnotes_dir(vault_path).join("trash");
    if !trash_dir.exists() {
        return Ok(TrashContents {
            notes: Vec::new(),
            notebooks: Vec::new(),
        });
    }

    let vault_root = Path::new(vault_path);
    let mut notes = Vec::new();
    let mut notebooks = Vec::new();

    for entry in fs::read_dir(&trash_dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        if path.is_file() && path.extension().and_then(|x| x.to_str()) == Some("md") {
            if let Ok(note) = read_note_entry(&path, vault_root) {
                notes.push(note);
            }
        } else if path.is_dir() {
            let note_count = WalkDir::new(&path)
                .min_depth(1)
                .into_iter()
                .filter_map(|e| e.ok())
                .filter(|e| {
                    e.path().is_file()
                        && e.path().extension().and_then(|x| x.to_str()) == Some("md")
                })
                .count();
            let dirname = path.file_name().unwrap_or_default().to_string_lossy();
            // Strip timestamp prefix to get original notebook name
            let name = if dirname.len() > 18 && dirname.chars().nth(17) == Some('_') {
                dirname[18..].to_string()
            } else if dirname.len() > 15 && dirname.chars().nth(14) == Some('_') {
                dirname[15..].to_string()
            } else {
                dirname.to_string()
            };
            let modified = fs::metadata(&path)
                .and_then(|m| m.modified())
                .map(DateTime::<Utc>::from)
                .unwrap_or_else(|_| Utc::now());
            notebooks.push(TrashNotebookEntry {
                name,
                path: path.to_string_lossy().to_string(),
                note_count,
                modified,
            });
        }
    }

    notes.sort_by_key(|note| std::cmp::Reverse(note.meta.modified));
    notebooks.sort_by_key(|notebook| std::cmp::Reverse(notebook.modified));
    Ok(TrashContents { notes, notebooks })
}

pub fn restore_note(vault_path: &str, trash_path: &str) -> Result<String, String> {
    restore_note_inner(vault_path, trash_path, false, false)
}

fn restore_note_inner(
    vault_path: &str,
    trash_path: &str,
    fail_quick_access_save: bool,
    fail_manifest_remove: bool,
) -> Result<String, String> {
    let validated = ensure_trash_entry(vault_path, Path::new(trash_path))?;
    let src = validated.as_path();
    let vault_root = canonicalize_path(Path::new(vault_path), "vault path")?;
    if !src.is_file() {
        return Err("Trashed note does not exist".to_string());
    }

    let raw = fs::read_to_string(src).map_err(|error| error.to_string())?;
    let source_hash = content_sha256(raw.as_bytes());
    let source_filename = src.file_name().unwrap_or_default().to_string_lossy();
    let source_meta = frontmatter::parse_note(&raw, &source_filename).0;
    let manifest_path = trashed_note_manifest_path(src);
    let manifest = if let Some(data) = read_if_present(&manifest_path)? {
        let manifest: TrashedNoteManifest =
            serde_json::from_str(&data).map_err(|error| error.to_string())?;
        // Byte-identical to what was trashed, so an id that reads differently now is the parser's.
        let unchanged = manifest.content_sha256.as_ref() == Some(&source_hash);
        if !unchanged && manifest.note_id != source_meta.id {
            return Err("Trash restore metadata does not match the note identity".to_string());
        }
        if manifest
            .content_sha256
            .as_ref()
            .is_some_and(|expected| expected != &source_hash)
        {
            return Err("Trash restore metadata does not match the note content".to_string());
        }
        Some(manifest)
    } else {
        None
    };
    let mut quick_access = if manifest
        .as_ref()
        .and_then(|value| value.quick_access_index)
        .is_some()
    {
        Some(load_quick_access_entries(vault_path)?)
    } else {
        None
    };
    let original_quick_access = quick_access.clone();
    let category = source_meta.category;
    let dest_dir = match category {
        Some(category) => ensure_category_destination(vault_path, category)?,
        None => ensure_unfiled_directory(vault_path, true)?,
    };

    // Strip timestamp prefix from trash filename (17-char with millis or 14-char legacy)
    let filename = src.file_name().unwrap_or_default().to_string_lossy();
    let original_name = if filename.len() > 18 && filename.chars().nth(17) == Some('_') {
        &filename[18..]
    } else if filename.len() > 15 && filename.chars().nth(14) == Some('_') {
        &filename[15..]
    } else {
        &filename
    };

    let parent = src.parent().map(|p| p.to_path_buf());
    let dest = crate::vault::relocation::relocate_file(
        &vault_root,
        src,
        &dest_dir,
        std::ffi::OsStr::new(original_name),
        |raw| Ok(raw.to_vec()),
    )?;
    let (destination_identity, restored_content) =
        match read_file_snapshot(&dest, "the restored note") {
            Ok(snapshot) => snapshot,
            Err(error) => {
                let note_rollback = rollback_note_relocation(
                    &vault_root.to_string_lossy(),
                    &dest,
                    raw.as_bytes(),
                    src,
                    raw.as_bytes(),
                );
                return Err(rolled_back(
                    "Could not verify the restored note",
                    &error,
                    &note_rollback,
                    &Ok(()),
                ));
            }
        };
    let restored_hash = content_sha256(&restored_content);
    if restored_hash != source_hash {
        return Err(
            "Repair required: the restored path was replaced while the note left Trash".to_string(),
        );
    }

    if let (Some(manifest), Some(entries)) = (&manifest, quick_access.as_mut()) {
        // The manifest may hold an older reading of the id; the entry takes the one read now.
        entries.retain(|entry| {
            entry.note_id.as_deref() != Some(manifest.note_id.as_str())
                && entry.note_id.as_deref() != Some(source_meta.id.as_str())
        });
        let insert_at = manifest
            .quick_access_index
            .unwrap_or(entries.len())
            .min(entries.len());
        let relative_path = match dest.strip_prefix(&vault_root) {
            Ok(relative) => relative.to_string_lossy().replace('\\', "/"),
            Err(_) => {
                let note_rollback = rollback_owned_note_relocation(
                    vault_path,
                    &dest,
                    &destination_identity,
                    src,
                    raw.as_bytes(),
                );
                return Err(format!(
                    "Restored note escaped the active vault. Note rollback: {}",
                    rollback_result(&note_rollback)
                ));
            }
        };
        entries.insert(
            insert_at,
            QuickAccessEntry {
                note_id: (!source_meta.id.is_empty()).then(|| source_meta.id.clone()),
                relative_path,
            },
        );
        let quick_access_save = if fail_quick_access_save {
            Err("injected Quick Access save failure".to_string())
        } else {
            ensure_file_snapshot(
                &dest,
                &destination_identity,
                &source_hash,
                "the restored note",
            )
            .and_then(|_| save_quick_access_entries(vault_path, entries))
            .and_then(|_| {
                ensure_file_snapshot(
                    &dest,
                    &destination_identity,
                    &source_hash,
                    "the restored note",
                )
            })
        };
        if let Err(error) = quick_access_save {
            let note_rollback = rollback_owned_note_relocation(
                vault_path,
                &dest,
                &destination_identity,
                src,
                raw.as_bytes(),
            );
            let quick_access_rollback = original_quick_access
                .as_ref()
                .map(|original| save_quick_access_entries(vault_path, original))
                .unwrap_or(Ok(()));
            return Err(rolled_back(
                "Could not restore Quick Access with the note",
                &error,
                &note_rollback,
                &quick_access_rollback,
            ));
        }
    }
    if manifest.is_some() {
        let manifest_remove = if fail_manifest_remove {
            Err("injected Trash manifest removal failure".to_string())
        } else {
            ensure_file_snapshot(
                &dest,
                &destination_identity,
                &source_hash,
                "the restored note",
            )
            .and_then(|_| fs::remove_file(&manifest_path).map_err(|error| error.to_string()))
        };
        if let Err(error) = manifest_remove {
            let note_rollback = rollback_owned_note_relocation(
                vault_path,
                &dest,
                &destination_identity,
                src,
                raw.as_bytes(),
            );
            let quick_access_rollback = original_quick_access
                .as_ref()
                .map(|original| save_quick_access_entries(vault_path, original))
                .unwrap_or(Ok(()));
            return Err(rolled_back(
                "Could not remove Trash restore metadata",
                &error,
                &note_rollback,
                &quick_access_rollback,
            ));
        }
    }

    if manifest.is_some() {
        // Too late to take the restore back, and a power cut could only bring back metadata for a
        // note that is no longer in Trash.
        if let Err(error) = crate::durable::sync_folder_of(&manifest_path) {
            log::warn!("Could not sync the removal of Trash restore metadata: {error}");
        }
    }

    // Clean up empty parent directory (deleted notebook folder) in trash
    cleanup_empty_trash_dir(vault_path, parent.as_deref());

    Ok(dest.to_string_lossy().to_string())
}

pub fn restore_notebook(vault_path: &str, trash_path: &str) -> Result<String, String> {
    let validated = ensure_trash_entry(vault_path, Path::new(trash_path))?;
    let src = validated.as_path();
    if !src.is_dir() {
        return Err("Trashed notebook does not exist".to_string());
    }

    let dirname = src.file_name().unwrap_or_default().to_string_lossy();

    // Try to read original path from sidecar .meta file
    let meta_path = src
        .with_extension("")
        .with_file_name(format!("{}.meta", dirname));
    let relative = if let Some(original) = read_if_present(&meta_path)? {
        original
    } else {
        // Fallback for notebooks trashed before .meta files existed:
        // strip timestamp prefix to get notebook name, restore to root
        let name = if dirname.len() > 18 && dirname.chars().nth(17) == Some('_') {
            &dirname[18..]
        } else if dirname.len() > 15 && dirname.chars().nth(14) == Some('_') {
            &dirname[15..]
        } else {
            &dirname
        };
        name.to_string()
    };

    let dest = Path::new(vault_path).join(safe_relative_path(&relative)?);

    // Recreate parent directories if needed
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }

    crate::durable::rename_new(src, &dest).map_err(|error| match error.kind() {
        std::io::ErrorKind::AlreadyExists => format!("There is already something at {relative}"),
        _ => crate::durable::explain_rename(&error),
    })?;
    // Clean up .meta file
    let _ = fs::remove_file(&meta_path);
    Ok(dest.to_string_lossy().to_string())
}

pub fn permanent_delete(vault_path: &str, path: &str) -> Result<(), String> {
    let validated = ensure_trash_entry(vault_path, Path::new(path))?;
    let p = validated.as_path();
    let parent = p.parent().map(|pp| pp.to_path_buf());
    let sidecar = if p.is_dir() {
        let name = p.file_name().unwrap_or_default().to_string_lossy();
        Some(p.with_file_name(format!("{name}.meta")))
    } else if p.extension().and_then(|extension| extension.to_str()) == Some("md") {
        Some(trashed_note_manifest_path(p))
    } else {
        None
    };
    if p.is_dir() {
        // guard-allow weakened-guard: the attribute gives the reason, and fails once the call is gone
        #[expect(
            clippy::disallowed_methods,
            reason = "the user deletes this item of the trash for good"
        )]
        fs::remove_dir_all(p).map_err(|e| e.to_string())?;
    } else {
        fs::remove_file(p).map_err(|e| e.to_string())?;
    }
    if let Some(sidecar) = sidecar {
        match fs::remove_file(sidecar) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "Trash item was deleted, but its metadata remains: {error}"
                ))
            }
        }
    }

    // Clean up empty parent directory (deleted notebook folder) in trash
    cleanup_empty_trash_dir(vault_path, parent.as_deref());

    Ok(())
}

pub fn empty_trash(vault_path: &str) -> Result<(), String> {
    let trash_dir = helixnotes_dir(vault_path).join("trash");
    if trash_dir.exists() {
        // guard-allow weakened-guard: the attribute gives the reason, and fails once the call is gone
        #[expect(clippy::disallowed_methods, reason = "the user empties the trash")]
        fs::remove_dir_all(&trash_dir).map_err(|e| e.to_string())?;
        fs::create_dir_all(&trash_dir).map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub fn load_vault_state(vault_path: &str) -> Result<VaultState, String> {
    let state_path = crate::machine_local::vault_state_path(Path::new(vault_path))?;
    if state_path.exists() {
        let data = fs::read_to_string(&state_path).map_err(|e| e.to_string())?;
        serde_json::from_str(&data).map_err(|e| e.to_string())
    } else {
        Ok(VaultState::default())
    }
}

pub fn save_vault_state(vault_path: &str, state: &VaultState) -> Result<(), String> {
    let state_path = crate::machine_local::vault_state_path(Path::new(vault_path))?;
    let data = serde_json::to_string_pretty(state).map_err(|e| e.to_string())?;
    crate::durable::replace(&state_path, data.as_bytes(), crate::durable::Mode::Shared)?;
    Ok(())
}

/// Tags with how many notes use each, without opening the notes in `unread`.
pub fn get_all_tags(
    vault_path: &str,
    unread: &HashSet<PathBuf>,
) -> Result<Vec<(String, usize)>, String> {
    let hn_dir = helixnotes_dir(vault_path);
    let md_files: Vec<PathBuf> = WalkDir::new(vault_path)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| {
            let p = e.path();
            is_markdown_file(e) && !is_hidden(p) && !p.starts_with(&hn_dir) && !unread.contains(p)
        })
        .map(|e| e.into_path())
        .collect();

    // Read frontmatter in parallel (only need tags, so partial read is fine)
    let all_tags: Vec<Vec<String>> = md_files
        .par_iter()
        .filter_map(|path| {
            let mut file = fs::File::open(path).ok()?;
            let mut buf = vec![0u8; 1024]; // Tags are in frontmatter, 1KB is plenty
            let n = file.read(&mut buf).ok()?;
            buf.truncate(n);
            let raw = String::from_utf8_lossy(&buf);
            let filename = path.file_name()?.to_string_lossy().to_string();
            let (meta, _) = frontmatter::parse_note(&raw, &filename);
            Some(meta.tags)
        })
        .collect();

    let mut tag_counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for tags in all_tags {
        for tag in tags {
            *tag_counts.entry(tag).or_insert(0) += 1;
        }
    }

    let mut tags: Vec<(String, usize)> = tag_counts.into_iter().collect();
    tags.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    Ok(tags)
}

pub fn save_image(vault_path: &str, name: &str, data: &[u8]) -> Result<String, String> {
    save_attachment(vault_path, name, data)
}

pub fn save_attachment(vault_path: &str, name: &str, data: &[u8]) -> Result<String, String> {
    let attachments_dir = helixnotes_dir(vault_path).join("attachments");
    fs::create_dir_all(&attachments_dir).map_err(|e| e.to_string())?;

    // Two files pasted at once can have the same name in the same second.
    let name = format!(
        "{}_{}",
        Utc::now().format("%Y%m%d%H%M%S"),
        sanitize_filename(name)
    );
    let path = create_file(&attachments_dir, &name, data)?;

    // Return relative path from vault root
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    Ok(format!(".helixnotes/attachments/{name}"))
}

pub(crate) fn normalize_notebook_icon_key(path: &str) -> String {
    path.replace('\\', "/")
}

/// The text of a file, or `None` only when there is no such file: whoever saves next would
/// replace one that merely could not be read.
fn read_if_present(path: &Path) -> Result<Option<String>, String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("Could not read {}: {error}", path.display())),
    }
}

pub fn load_notebook_icons(
    vault_path: &str,
) -> Result<std::collections::HashMap<String, String>, String> {
    let icons_path = helixnotes_dir(vault_path).join("notebook_icons.json");
    let Some(data) = read_if_present(&icons_path)? else {
        return Ok(std::collections::HashMap::new());
    };
    let icons: std::collections::HashMap<String, String> =
        serde_json::from_str(&data).map_err(|e| e.to_string())?;
    Ok(icons
        .into_iter()
        .map(|(path, icon)| (normalize_notebook_icon_key(&path), icon))
        .collect())
}

pub fn set_notebook_icon(
    vault_path: &str,
    notebook_relative: &str,
    icon_relative: Option<&str>,
) -> Result<(), String> {
    let mut icons = load_notebook_icons(vault_path)?;
    let notebook_key = normalize_notebook_icon_key(notebook_relative);
    match icon_relative {
        Some(icon) => {
            icons.insert(notebook_key, icon.to_string());
        }
        None => {
            icons.remove(&notebook_key);
        }
    }
    save_notebook_icons(vault_path, &icons)
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
struct QuickAccessEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    note_id: Option<String>,
    relative_path: String,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct QuickAccessFile {
    version: u8,
    entries: Vec<QuickAccessEntry>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(untagged)]
enum StoredQuickAccess {
    Current(QuickAccessFile),
    Legacy(Vec<String>),
}

fn quick_access_note_id(vault_path: &str, relative_path: &str) -> Result<Option<String>, String> {
    let path = Path::new(vault_path).join(relative_path);
    let Some(raw) = read_if_present(&path)? else {
        return Ok(None);
    };
    let filename = path.file_name().unwrap_or_default().to_string_lossy();
    let id = frontmatter::parse_note(&raw, &filename).0.id;
    Ok((!id.is_empty()).then_some(id))
}

fn save_quick_access_entries(vault_path: &str, entries: &[QuickAccessEntry]) -> Result<(), String> {
    let qa_path = helixnotes_dir(vault_path).join("quick_access.json");
    let data = serde_json::to_string_pretty(&QuickAccessFile {
        version: 1,
        entries: entries.to_vec(),
    })
    .map_err(|error| error.to_string())?;
    crate::durable::replace(&qa_path, data.as_bytes(), crate::durable::Mode::Shared)
}

fn load_quick_access_entries(vault_path: &str) -> Result<Vec<QuickAccessEntry>, String> {
    let qa_path = helixnotes_dir(vault_path).join("quick_access.json");
    let Some(data) = read_if_present(&qa_path)? else {
        return Ok(Vec::new());
    };
    match serde_json::from_str::<StoredQuickAccess>(&data).map_err(|error| error.to_string())? {
        StoredQuickAccess::Current(file) if file.version == 1 => Ok(file.entries),
        StoredQuickAccess::Current(file) => Err(format!(
            "Unsupported Quick Access version: {}",
            file.version
        )),
        // Not saved here: the list is also read in the background, where saving it could undo what a
        // move has just written. Whoever changes the list next saves it in the current form.
        StoredQuickAccess::Legacy(paths) => Ok(paths
            .into_iter()
            .map(|relative_path| QuickAccessEntry {
                note_id: quick_access_note_id(vault_path, &relative_path)
                    .ok()
                    .flatten(),
                relative_path,
            })
            .collect()),
    }
}

pub fn load_quick_access(vault_path: &str) -> Result<Vec<String>, String> {
    Ok(load_quick_access_entries(vault_path)?
        .into_iter()
        .map(|entry| entry.relative_path)
        .collect())
}

fn save_quick_access(vault_path: &str, paths: &[String]) -> Result<(), String> {
    let stored = load_quick_access_entries(vault_path)?;
    let entries = paths
        .iter()
        .map(|relative_path| {
            let known = stored
                .iter()
                .find(|entry| entry.relative_path == *relative_path);
            let note_id = match (quick_access_note_id(vault_path, relative_path), known) {
                (Ok(Some(id)), _) => Some(id),
                // The note cannot be read or is away. Its id is what finds it again, so it stays.
                (_, Some(known)) => known.note_id.clone(),
                (id, None) => id?,
            };
            Ok(QuickAccessEntry {
                note_id,
                relative_path: relative_path.clone(),
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    save_quick_access_entries(vault_path, &entries)
}

/// Only changes the order. The caller read the list a while ago, and it shows no note that is away,
/// so every note it does not name keeps its place, and a name that is no longer in it is refused.
pub fn reorder_quick_access(vault_path: &str, paths: &[String]) -> Result<(), String> {
    let mut list = load_quick_access(vault_path)?;
    let places: Vec<usize> = (0..list.len())
        .filter(|&place| paths.contains(&list[place]))
        .collect();
    if places.len() != paths.len() || paths.iter().any(|path| !list.contains(path)) {
        return Err("Quick Access has changed since it was shown".to_string());
    }
    for (place, path) in places.into_iter().zip(paths) {
        list[place] = path.clone();
    }
    save_quick_access(vault_path, &list)
}

pub fn add_quick_access(vault_path: &str, note_relative: &str) -> Result<(), String> {
    if !Path::new(vault_path).join(note_relative).is_file() {
        return Err(format!("There is no note at {note_relative}"));
    }
    let mut list = load_quick_access(vault_path)?;
    if !list.contains(&note_relative.to_string()) {
        list.push(note_relative.to_string());
        save_quick_access(vault_path, &list)?;
    }
    Ok(())
}

pub fn remove_quick_access(vault_path: &str, note_relative: &str) -> Result<(), String> {
    let mut list = load_quick_access(vault_path)?;
    list.retain(|p| p != note_relative);
    save_quick_access(vault_path, &list)?;
    Ok(())
}

const NOTE_SWITCHER_RECENT_LIMIT: usize = 6;

pub fn get_note_switcher_titles(
    vault_path: &str,
    recent_paths: &[String],
) -> Result<Vec<NoteTitleEntry>, String> {
    let vault_root = Path::new(vault_path);
    if !vault_root.is_dir() {
        return Err("Vault path does not exist".to_string());
    }

    let mut seen = HashSet::new();
    let mut titles = Vec::with_capacity(NOTE_SWITCHER_RECENT_LIMIT);

    for requested_path in recent_paths {
        if titles.len() >= NOTE_SWITCHER_RECENT_LIMIT {
            break;
        }

        let path = Path::new(requested_path);
        let Ok(relative) = path.strip_prefix(vault_root) else {
            continue;
        };
        let safe_relative = !relative.as_os_str().is_empty()
            && relative.components().all(|component| match component {
                Component::Normal(name) => !is_hidden(Path::new(name)),
                Component::CurDir => true,
                _ => false,
            });
        if !safe_relative
            || path.extension().and_then(|extension| extension.to_str()) != Some("md")
            || !path.is_file()
        {
            continue;
        }

        let relative_path = relative.to_path_buf();
        if !seen.insert(relative_path.clone()) {
            continue;
        }
        let Ok(entry) = read_note_entry_fast(path, vault_root) else {
            continue;
        };

        titles.push(NoteTitleEntry {
            title: entry.meta.title,
            path: relative_path.to_string_lossy().replace('\\', "/"),
        });
    }

    Ok(titles)
}

pub fn get_quick_access_notes(vault_path: &str) -> Result<Vec<NoteEntry>, String> {
    let list = load_quick_access(vault_path)?;
    let vault_root = Path::new(vault_path);
    let mut notes = Vec::new();

    for relative in &list {
        let full_path = vault_root.join(relative);
        if full_path.exists() {
            if let Ok(entry) = read_note_entry_fast(&full_path, vault_root) {
                notes.push(entry);
            }
        }
    }

    Ok(notes)
}

/// The longest file name, in characters, that a note's title becomes (#213). The title keeps its
/// full length in the frontmatter. Uncapped, a sentence-long title could not be saved at all:
/// Linux refuses names over 255 bytes.
const NOTE_FILE_STEM_CHARS: usize = 100;
/// The same limit in UTF-8 bytes, for titles in scripts that take 3 or 4 bytes a character. It
/// leaves room under 255 for a collision number such as " 12" and the `.md`.
const NOTE_FILE_STEM_BYTES: usize = 200;

/// The file name, without `.md`, for a note titled `title`.
///
/// Attachments keep plain `sanitize_filename`: cutting theirs would cut off the extension.
fn note_file_stem(title: &str) -> String {
    let stem = sanitize_filename(title);
    let cut = stem
        .char_indices()
        .enumerate()
        .find(|&(count, (at, c))| {
            count == NOTE_FILE_STEM_CHARS || at + c.len_utf8() > NOTE_FILE_STEM_BYTES
        })
        .map(|(_, (at, _))| at);
    match cut {
        // A cut can land just after a space or a full stop; neither belongs at the end of a name.
        // A title of nothing but full stops would trim to nothing, and `.md` alone is no note.
        Some(cut) => match stem[..cut].trim_end_matches(|c: char| c.is_whitespace() || c == '.') {
            "" => stem[..cut].to_string(),
            trimmed => trimmed.to_string(),
        },
        None => stem,
    }
}

pub fn sanitize_filename(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '-',
            _ => c,
        })
        .collect::<String>()
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::{
        compare_natural_names, create_note, create_notebook, create_web_clipping, duplicate_note,
        ensure_vault_structure, get_note_switcher_titles, helixnotes_dir, load_notebook_icons,
        load_quick_access, load_vault_state, move_note, move_note_with_outcome, note_file_stem,
        permanent_delete, read_note, read_vault_note, rename_note, restore_notebook, save_note,
        save_note_if_revision, save_note_or_preserve, save_quick_access, save_vault_state,
        scan_notebooks, set_notebook_icon, DraftSave, ParaCategory,
    };
    use crate::search::SearchIndex;
    use crate::types::VaultState;
    use crate::vault::frontmatter;
    use std::fs;
    use uuid::Uuid;

    /// A vault with the PARA scaffold already in place.
    fn scaffolded_vault(label: &str) -> std::path::PathBuf {
        let vault = std::env::temp_dir().join(format!("para-ops-{}-{}", label, Uuid::new_v4()));
        fs::create_dir_all(&vault).unwrap();
        let vault = crate::vault::path::canonicalize(&vault, "test vault").unwrap();
        ensure_vault_structure(&vault.to_string_lossy()).unwrap();
        vault
    }

    fn category_recorded_in(path: &std::path::Path) -> Option<ParaCategory> {
        let raw = fs::read_to_string(path).unwrap();
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        frontmatter::parse_note(&raw, &name).0.category
    }

    #[test]
    fn opening_a_vault_creates_the_para_folders() {
        let vault = scaffolded_vault("structure");
        for category in ParaCategory::ALL {
            assert!(vault.join(category.folder_name()).is_dir());
        }
        fs::remove_dir_all(vault).unwrap();
    }

    /// Whatever opening a vault writes, every machine writes identically, so a second
    /// machine joining it adds nothing for Syncthing to keep as a conflict copy (#112).
    #[test]
    fn opening_a_vault_writes_no_machine_specific_config_and_keeps_an_old_one() {
        let vault = scaffolded_vault("no-vault-config");
        let config = helixnotes_dir(&vault.to_string_lossy()).join("config.json");
        assert!(!config.exists());

        let legacy = r#"{"version":"0.1.0","created":"2026-09-15T21:47:34.412177500+00:00"}"#;
        fs::write(&config, legacy).unwrap();
        ensure_vault_structure(&vault.to_string_lossy()).unwrap();
        assert_eq!(fs::read_to_string(&config).unwrap(), legacy);
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn vault_ui_state_is_machine_local_from_its_first_write() {
        let vault = scaffolded_vault("machine-local-state");
        let vault_str = vault.to_string_lossy().to_string();
        let state = VaultState {
            last_view_mode: "tasks".to_string(),
            ..VaultState::default()
        };

        save_vault_state(&vault_str, &state).unwrap();

        assert_eq!(
            load_vault_state(&vault_str).unwrap().last_view_mode,
            "tasks"
        );
        assert!(!vault.join(".helixnotes/state.json").exists());
        assert!(crate::machine_local::vault_state_path(&vault)
            .unwrap()
            .is_file());
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn a_new_note_records_the_category_it_was_filed_under() {
        let vault = scaffolded_vault("create");
        let vault_str = vault.to_string_lossy().to_string();

        let entry = create_note(&vault_str, Some("Projects"), "Launch plan").unwrap();

        assert_eq!(entry.meta.category, Some(ParaCategory::Projects));
        assert_eq!(
            category_recorded_in(std::path::Path::new(&entry.path)),
            Some(ParaCategory::Projects),
            "the category must be on disk, not just in the returned value"
        );
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn a_web_clipping_is_complete_and_records_its_source_url() {
        let vault = scaffolded_vault("web-clipping");
        let vault_str = vault.to_string_lossy().to_string();

        let entry = create_web_clipping(
            &vault_str,
            "Resources",
            "Field Notes",
            "# Field Notes\n\nA clipped article body.",
            "https://example.com/field-notes",
        )
        .unwrap();
        let raw = fs::read_to_string(&entry.path).unwrap();
        let (meta, body) = frontmatter::parse_note(&raw, "Field Notes.md");

        assert_eq!(meta.category, Some(ParaCategory::Resources));
        assert_eq!(
            meta.source_url.as_deref(),
            Some("https://example.com/field-notes")
        );
        assert!(body.contains("A clipped article body."));
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn a_note_cannot_be_created_outside_a_category() {
        let vault = scaffolded_vault("uncategorised");
        let vault_str = vault.to_string_lossy().to_string();

        // At the vault root, and in a folder that is not a PARA category.
        assert!(create_note(&vault_str, None, "Homeless").is_err());
        fs::create_dir(vault.join("Inbox")).unwrap();
        assert!(create_note(&vault_str, Some("Inbox"), "Homeless").is_err());

        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn a_note_can_be_created_in_a_sub_folder_of_a_category() {
        let vault = scaffolded_vault("subfolder");
        let vault_str = vault.to_string_lossy().to_string();
        create_notebook(&vault_str, Some("Areas"), "Health").unwrap();

        let entry = create_note(&vault_str, Some("Areas/Health"), "Running").unwrap();

        assert_eq!(entry.meta.category, Some(ParaCategory::Areas));
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn saving_and_renaming_preserve_only_the_user_authored_body() {
        let vault = scaffolded_vault("save-rename-body");
        let vault_str = vault.to_string_lossy().to_string();
        let note = create_note(&vault_str, Some("Areas"), "My hobbies").unwrap();
        let authored_body = "this is the test of ollama being offline";

        assert_eq!(read_note(&vault_str, &note.path).unwrap().content, "");
        save_note(&vault_str, &note.path, &note.meta, authored_body).unwrap();
        assert_eq!(
            read_note(&vault_str, &note.path).unwrap().content,
            authored_body
        );
        let renamed_path = super::rename_note(&note.path, "test", &vault_str).unwrap();
        let renamed = read_note(&vault_str, &renamed_path).unwrap();
        assert_eq!(renamed.content, authored_body);
        save_note(&vault_str, &renamed_path, &renamed.meta, authored_body).unwrap();
        assert_eq!(
            read_note(&vault_str, &renamed_path).unwrap().content,
            authored_body
        );
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn compare_and_swap_rejects_both_stale_writer_orders() {
        let vault = scaffolded_vault("save-conflict");
        let vault_str = vault.to_string_lossy().to_string();

        for (first_body, stale_body) in [
            ("main window wins", "secondary window is stale"),
            ("secondary window wins", "main window is stale"),
        ] {
            let note = create_note(&vault_str, Some("Areas"), first_body).unwrap();
            let first_read = read_note(&vault_str, &note.path).unwrap();
            let stale_read = read_note(&vault_str, &note.path).unwrap();
            assert_eq!(first_read.revision, stale_read.revision);

            let saved = save_note_if_revision(
                &vault_str,
                &note.path,
                &first_read.meta,
                first_body,
                &first_read.revision,
                |_, _| {},
            )
            .unwrap();
            assert_ne!(saved.revision, first_read.revision);

            let conflict = save_note_if_revision(
                &vault_str,
                &note.path,
                &stale_read.meta,
                stale_body,
                &stale_read.revision,
                |_, _| {},
            )
            .unwrap_err();
            assert!(conflict.contains("Save conflict"));
            assert_eq!(
                read_note(&vault_str, &note.path).unwrap().content,
                first_body
            );
        }

        fs::remove_dir_all(vault).unwrap();
    }

    fn conflict_copies_in(folder: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut copies: Vec<_> = fs::read_dir(folder)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| crate::vault::conflicts::is_conflict_copy(path))
            .collect();
        copies.sort();
        copies
    }

    fn body_of(path: &std::path::Path) -> String {
        let raw = fs::read_to_string(path).unwrap();
        frontmatter::parse_note(&raw, "copy.md").1
    }

    fn preserved(outcome: DraftSave) -> (std::path::PathBuf, Option<crate::types::NoteContent>) {
        match outcome {
            DraftSave::Preserved { copy_path, disk } => (copy_path, disk),
            DraftSave::Saved(_) => panic!("expected the draft in a conflict copy"),
        }
    }

    #[test]
    fn editor_save_keeps_a_draft_whose_note_changed_on_disk_in_one_conflict_copy() {
        let vault = scaffolded_vault("draft-preserve");
        let vault_str = vault.to_string_lossy().to_string();
        let note = create_note(&vault_str, Some("Areas"), "Plan").unwrap();
        let opened = read_note(&vault_str, &note.path).unwrap();
        let note_path = std::path::PathBuf::from(&note.path);
        let folder = note_path.parent().unwrap();

        // Unchanged on disk: an ordinary save, through the own-write hook.
        let mut recorded = None;
        let saved = save_note_or_preserve(
            &vault_str,
            &note.path,
            &opened.meta,
            "First edit",
            &opened.revision,
            None,
            |path, revision| recorded = Some((path.to_path_buf(), revision.to_string())),
        )
        .unwrap();
        let DraftSave::Saved(saved) = saved else {
            panic!("expected an ordinary save");
        };
        assert_eq!(recorded, Some((note_path.clone(), saved.revision.clone())));
        assert_eq!(
            read_note(&vault_str, &note.path).unwrap().content,
            "First edit"
        );

        // A sync run rewrites the note; the editor still holds the revision it saved.
        let synced = "---\ntitle: Plan\ncategory: Areas\n---\nFrom the other machine\n";
        fs::write(&note_path, synced).unwrap();
        let (copy, disk) = preserved(
            save_note_or_preserve(
                &vault_str,
                &note.path,
                &opened.meta,
                "Draft A",
                &saved.revision,
                None,
                |_, _| panic!("a preserved draft must not touch the note"),
            )
            .unwrap(),
        );
        assert_eq!(fs::read_to_string(&note_path).unwrap(), synced);
        assert_eq!(
            crate::vault::conflicts::original_for_conflict(&copy).as_deref(),
            Some(note_path.as_path())
        );
        assert_eq!(body_of(&copy), "Draft A");
        let disk = disk.unwrap();
        assert_eq!(disk.content.trim(), "From the other machine");
        assert_eq!(disk.revision, super::content_sha256(synced.as_bytes()));

        // Later saves refresh the same copy, even once the disk is back at the revision the
        // editor expects: the conflict stays unresolved until the user chooses.
        let (again, _) = preserved(
            save_note_or_preserve(
                &vault_str,
                &note.path,
                &opened.meta,
                "Draft B",
                &super::content_sha256(synced.as_bytes()),
                Some(&copy.to_string_lossy()),
                |_, _| panic!("an unresolved conflict must not touch the note"),
            )
            .unwrap(),
        );
        assert_eq!(again, copy);
        assert_eq!(body_of(&copy), "Draft B");
        assert_eq!(fs::read_to_string(&note_path).unwrap(), synced);
        assert_eq!(conflict_copies_in(folder), vec![copy.clone()]);

        // The copy was resolved elsewhere (Settings): the next save makes a new one.
        fs::remove_file(&copy).unwrap();
        let (fresh, _) = preserved(
            save_note_or_preserve(
                &vault_str,
                &note.path,
                &opened.meta,
                "Draft C",
                &saved.revision,
                Some(&copy.to_string_lossy()),
                |_, _| {},
            )
            .unwrap(),
        );
        assert_ne!(fresh, copy);
        assert_eq!(body_of(&fresh), "Draft C");
        assert_eq!(conflict_copies_in(folder), vec![fresh]);

        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn editor_save_keeps_a_draft_whose_note_and_folder_are_gone() {
        let vault = scaffolded_vault("draft-missing");
        let vault_str = vault.to_string_lossy().to_string();
        let projects = vault.join("Projects");
        create_notebook(&vault_str, Some("Projects"), "Trip").unwrap();
        let note = create_note(&vault_str, Some("Projects/Trip"), "Packing").unwrap();
        let opened = read_note(&vault_str, &note.path).unwrap();
        fs::remove_dir_all(projects.join("Trip")).unwrap();

        let (copy, disk) = preserved(
            save_note_or_preserve(
                &vault_str,
                &note.path,
                &opened.meta,
                "Passport",
                &opened.revision,
                None,
                |_, _| panic!("a missing note must not be recreated"),
            )
            .unwrap(),
        );
        assert!(disk.is_none());
        assert!(!std::path::Path::new(&note.path).exists());
        assert_eq!(copy.parent(), Some(projects.join("Trip").as_path()));
        assert_eq!(body_of(&copy), "Passport");

        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn editor_save_never_writes_a_draft_outside_its_own_conflict_copies() {
        let vault = scaffolded_vault("draft-bounds");
        let vault_str = vault.to_string_lossy().to_string();
        let note = create_note(&vault_str, Some("Areas"), "Mine").unwrap();
        let other = create_note(&vault_str, Some("Areas"), "Other").unwrap();
        let opened = read_note(&vault_str, &note.path).unwrap();
        let other_before = fs::read(&other.path).unwrap();
        let areas = vault.join("Areas");
        let others_copy = areas.join("Other.sync-conflict-20261002-101010-ABCDEFG.md");
        fs::write(&others_copy, "other draft").unwrap();
        let outside = std::env::temp_dir().join(format!("draft-outside-{}", Uuid::new_v4()));
        fs::create_dir_all(&outside).unwrap();
        let outside_copy = outside.join("Mine.sync-conflict-20261002-101010-ABCDEFG.md");
        fs::write(&outside_copy, "outside").unwrap();

        fs::write(&note.path, "changed on disk").unwrap();
        for foreign in [&others_copy, &outside_copy] {
            let (copy, _) = preserved(
                save_note_or_preserve(
                    &vault_str,
                    &note.path,
                    &opened.meta,
                    "Draft",
                    &opened.revision,
                    Some(&foreign.to_string_lossy()),
                    |_, _| {},
                )
                .unwrap(),
            );
            assert_eq!(copy.parent(), Some(areas.as_path()));
            assert!(copy
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("Mine.sync-conflict-"));
            fs::remove_file(copy).unwrap();
        }
        assert_eq!(fs::read_to_string(&others_copy).unwrap(), "other draft");
        assert_eq!(fs::read_to_string(&outside_copy).unwrap(), "outside");
        assert_eq!(fs::read(&other.path).unwrap(), other_before);

        // A missing note may only be kept inside the vault and outside its metadata.
        let escapes = [
            areas.join("..").join("..").join("escape.md"),
            vault.join(".helixnotes").join("gone").join("note.md"),
            areas.join("gone.txt"),
        ];
        #[cfg(unix)]
        let escapes = {
            let link = areas.join("link");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            let mut all = escapes.to_vec();
            all.push(link.join("gone.md"));
            all
        };
        for escape in escapes.iter() {
            let result = save_note_or_preserve(
                &vault_str,
                &escape.to_string_lossy(),
                &opened.meta,
                "Draft",
                &opened.revision,
                None,
                |_, _| {},
            );
            assert!(result.is_err(), "{} was accepted", escape.display());
        }
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
        assert!(!vault.join(".helixnotes").join("gone").exists());

        fs::remove_dir_all(outside).unwrap();
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn renaming_a_note_never_overwrites_an_existing_note() {
        let vault = scaffolded_vault("rename-collision");
        let vault_str = vault.to_string_lossy().to_string();
        let source = create_note(&vault_str, Some("Projects"), "Source").unwrap();
        let existing = create_note(&vault_str, Some("Projects"), "Existing").unwrap();
        let source_before = fs::read(&source.path).unwrap();
        let existing_before = fs::read(&existing.path).unwrap();

        let result = super::rename_note(&source.path, "Existing", &vault_str);

        assert!(result.is_err());
        assert_eq!(fs::read(&source.path).unwrap(), source_before);
        assert_eq!(fs::read(&existing.path).unwrap(), existing_before);
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn renaming_frontmatter_when_the_sanitized_filename_is_unchanged_is_supported() {
        let vault = scaffolded_vault("rename-same-filename");
        let vault_str = vault.to_string_lossy().to_string();
        let note = create_note(&vault_str, Some("Projects"), "Plan-").unwrap();
        let raw = fs::read_to_string(&note.path).unwrap();
        fs::write(&note.path, format!("{raw}valuable body\n")).unwrap();

        let renamed = super::rename_note(&note.path, "Plan?", &vault_str).unwrap();

        assert_eq!(
            std::path::Path::new(&renamed),
            std::path::Path::new(&note.path)
        );
        let after = fs::read_to_string(&renamed).unwrap();
        let metadata = frontmatter::parse_note(&after, "Plan-.md").0;
        assert_eq!(metadata.title, "Plan?");
        assert!(after.contains("valuable body"));
        fs::remove_dir_all(vault).unwrap();
    }

    /// #31: `rename_note` reaches `rewrite_file` whenever the sanitized new title still
    /// names the same file, and `rewrite_file` used to collide with its own staging file
    /// for a note literally named `replacement.md`. Verified at this level, not just
    /// inside `rewrite_file` directly, because this is the actual entry point a rename in
    /// the app drives.
    #[test]
    fn renaming_a_note_literally_called_replacement_is_supported() {
        let vault = scaffolded_vault("rename-replacement-md");
        let vault_str = vault.to_string_lossy().to_string();
        let note = create_note(&vault_str, Some("Projects"), "replacement").unwrap();
        assert!(note.path.ends_with("replacement.md"));
        let raw = fs::read_to_string(&note.path).unwrap();
        fs::write(
            &note.path,
            format!(
                "{raw}precious body
"
            ),
        )
        .unwrap();

        // Trailing whitespace keeps the sanitized filename identical while still being a
        // genuinely different title, so this exercises the same_file_target path.
        let renamed = super::rename_note(&note.path, "replacement ", &vault_str).unwrap();

        assert_eq!(
            std::path::Path::new(&renamed),
            std::path::Path::new(&note.path)
        );
        let after = fs::read_to_string(&renamed).unwrap();
        let metadata = frontmatter::parse_note(&after, "replacement.md").0;
        assert_eq!(metadata.title, "replacement ");
        assert!(after.contains("precious body"));
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn failed_backlink_rewrite_rolls_back_the_note_rename_and_prior_links() {
        let vault = scaffolded_vault("rename-backlink-rollback");
        let vault_str = vault.to_string_lossy().to_string();
        let target = create_note(&vault_str, Some("Projects"), "Target").unwrap();
        let first = create_note(&vault_str, Some("Areas"), "First reference").unwrap();
        let second = create_note(&vault_str, Some("Resources"), "Second reference").unwrap();
        for reference in [&first, &second] {
            let raw = fs::read_to_string(&reference.path).unwrap();
            fs::write(&reference.path, format!("{raw}See [[Target]].\n")).unwrap();
        }
        let target_before = fs::read(&target.path).unwrap();
        let first_before = fs::read(&first.path).unwrap();
        let second_before = fs::read(&second.path).unwrap();

        let result = super::rename_note_with_outcome_inner(
            &target.path,
            "Renamed Target",
            &vault_str,
            Some(1),
        );

        assert!(result.is_err());
        assert_eq!(fs::read(&target.path).unwrap(), target_before);
        assert_eq!(fs::read(&first.path).unwrap(), first_before);
        assert_eq!(fs::read(&second.path).unwrap(), second_before);
        assert!(!vault.join("Projects/Renamed Target.md").exists());
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn attachments_of_one_name_and_second_are_both_kept() {
        let vault = scaffolded_vault("attachment-names");
        let vault_str = vault.to_string_lossy().to_string();
        let saved = ["one", "two", "three"].map(|text| {
            let path = super::save_attachment(&vault_str, "a.b.png", text.as_bytes()).unwrap();
            (path, text)
        });
        for (path, text) in saved {
            assert!(path.ends_with(".png"), "{path}");
            assert_eq!(fs::read_to_string(vault.join(path)).unwrap(), text);
        }
        fs::remove_dir_all(vault).unwrap();
    }

    /// The trash puts the time before the name and `.meta` after it.
    #[test]
    fn a_notebook_with_the_longest_name_can_be_deleted_and_restored() {
        let vault = scaffolded_vault("longest-name");
        let vault_str = vault.to_string_lossy().to_string();
        // 255 bytes on Linux, and 128 characters on Windows, which counts those.
        let kit = vault.join("Projects").join(format!("a{}", "é".repeat(127)));
        fs::create_dir(&kit).unwrap();
        fs::write(kit.join("One.md"), "The text.").unwrap();
        let deleted = super::delete_notebook(&vault_str, &kit.to_string_lossy());
        assert_eq!(deleted, Ok(()));
        assert!(!kit.exists());
        let trashed = fs::read_dir(vault.join(".helixnotes/trash"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.is_dir())
            .unwrap();
        restore_notebook(&vault_str, &trashed.to_string_lossy()).unwrap();
        assert_eq!(fs::read_to_string(kit.join("One.md")).unwrap(), "The text.");
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn a_restored_notebook_never_takes_the_place_of_another() {
        let vault = scaffolded_vault("restore-taken");
        let vault_str = vault.to_string_lossy().to_string();
        let kit = vault.join("Projects/Kit");
        fs::create_dir(&kit).unwrap();
        super::delete_notebook(&vault_str, &kit.to_string_lossy()).unwrap();
        let trashed = fs::read_dir(vault.join(".helixnotes/trash"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.is_dir())
            .unwrap();
        fs::create_dir(&kit).unwrap();

        let error = restore_notebook(&vault_str, &trashed.to_string_lossy()).unwrap_err();

        assert!(error.contains("Projects/Kit"), "{error}");
        assert!(trashed.is_dir());
        fs::remove_dir(&kit).unwrap();
        restore_notebook(&vault_str, &trashed.to_string_lossy()).unwrap();
        assert!(kit.is_dir());
        fs::remove_dir_all(vault).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_notebook_deleted_in_a_vault_behind_a_symlink_can_be_restored() {
        let vault = scaffolded_vault("symlinked-restore");
        let link = vault.with_extension("link");
        std::os::unix::fs::symlink(&vault, &link).unwrap();
        let link_str = link.to_str().unwrap();
        fs::create_dir(vault.join("Projects/Kit")).unwrap();
        super::delete_notebook(link_str, link.join("Projects/Kit").to_str().unwrap()).unwrap();
        let trashed = fs::read_dir(vault.join(".helixnotes/trash"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.is_dir())
            .unwrap();

        restore_notebook(link_str, trashed.to_str().unwrap()).unwrap();

        assert!(vault.join("Projects/Kit").is_dir());
        fs::remove_file(link).unwrap();
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn a_new_file_can_have_the_longest_name_there_is() {
        let vault = scaffolded_vault("longest-name");
        let path = vault.join("Areas").join("n".repeat(255));
        crate::durable::create(&path, b"text", &super::Readers::Default).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"text");
        fs::remove_dir_all(vault).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_note_that_is_a_symlink_stays_one() {
        let vault = scaffolded_vault("rename-backlink-symlink");
        let vault_str = vault.to_string_lossy().to_string();
        let target = create_note(&vault_str, Some("Projects"), "Target").unwrap();
        let real = vault.join(".helixnotes/elsewhere.md");
        fs::write(&real, "See [[Target]].").unwrap();
        let link = vault.join("Areas/Link.md");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        super::rename_note(&target.path, "Renamed", &vault_str).unwrap();

        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(fs::read_to_string(&real).unwrap(), "See [[Renamed]].");
        fs::remove_dir_all(vault).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_note_outside_the_vault_is_never_changed() {
        let vault = scaffolded_vault("rename-backlink-outside");
        let vault_str = vault.to_string_lossy().to_string();
        create_notebook(&vault_str, Some("Projects"), "Kit").unwrap();
        let target = create_note(&vault_str, Some("Projects/Kit"), "Target").unwrap();
        let near = create_note(&vault_str, Some("Areas"), "Near").unwrap().path;
        let outside = vault.with_extension("outside.md");
        let text = "See [[Projects/Kit/Target]].";
        fs::write(&near, text).unwrap();
        fs::write(&outside, text).unwrap();
        std::os::unix::fs::symlink(&outside, vault.join("Areas/Link.md")).unwrap();

        let kit = vault.join("Projects/Kit").to_string_lossy().to_string();
        super::rename_notebook_with_active(&vault_str, &kit, "Set", None).unwrap();
        assert_eq!(
            fs::read_to_string(&near).unwrap(),
            "See [[Projects/Set/Target]]."
        );
        assert_eq!(fs::read_to_string(&outside).unwrap(), text);

        let moved = target.path.replace("Kit", "Set");
        fs::write(&outside, "See [[Target]].").unwrap();
        super::rename_note(&moved, "Renamed", &vault_str).unwrap();
        assert_eq!(fs::read_to_string(&outside).unwrap(), "See [[Target]].");
        fs::remove_file(outside).unwrap();
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn links_change_in_notes_with_any_name_the_filesystem_takes() {
        let vault = scaffolded_vault("rename-backlink-names");
        let vault_str = vault.to_string_lossy().to_string();
        let target = create_note(&vault_str, Some("Projects"), "Target").unwrap();
        #[cfg_attr(any(windows, target_os = "macos"), allow(unused_mut))]
        let mut linked = vec![vault.join("Areas").join("n".repeat(251) + ".md")];
        // macOS refuses such a name itself.
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            use std::os::unix::ffi::OsStrExt;
            linked.push(
                vault
                    .join("Areas")
                    .join(std::ffi::OsStr::from_bytes(b"caf\xe9.md")),
            );
        }
        for path in &linked {
            fs::write(path, "See [[Target]].").unwrap();
        }

        super::rename_note(&target.path, "Renamed", &vault_str).unwrap();

        for path in &linked {
            assert_eq!(fs::read_to_string(path).unwrap(), "See [[Renamed]].");
        }
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn a_read_only_linked_note_undoes_the_rename() {
        let vault = scaffolded_vault("rename-backlink-read-only");
        let vault_str = vault.to_string_lossy().to_string();
        let target = create_note(&vault_str, Some("Projects"), "Target").unwrap();
        let before = fs::read(&target.path).unwrap();
        let locked = vault.join("Areas/Locked.md");
        fs::write(&locked, "See [[Target]].").unwrap();
        let writable = fs::metadata(&locked).unwrap().permissions();
        let mut read_only = writable.clone();
        read_only.set_readonly(true);
        fs::set_permissions(&locked, read_only).unwrap();

        let error = super::rename_note(&target.path, "Renamed", &vault_str).unwrap_err();

        assert!(error.contains("read-only"), "{error}");
        assert_eq!(fs::read_to_string(&locked).unwrap(), "See [[Target]].");
        assert_eq!(fs::read(&target.path).unwrap(), before);
        assert!(!vault.join("Projects/Renamed.md").exists());
        fs::set_permissions(&locked, writable).unwrap();
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn a_rollback_keeps_a_linked_note_that_another_writer_changed() {
        let vault = scaffolded_vault("rollback-other-writer");
        let note = |name: &str, now: &str| {
            let path = vault.join("Areas").join(name);
            fs::write(&path, now).unwrap();
            super::RewrittenNote {
                path,
                before: "old".to_string(),
                after: "new".to_string(),
            }
        };
        let update = super::WikilinkUpdate {
            vault_root: vault.canonicalize().unwrap(),
            notes: vec![note("Ours.md", "new"), note("Theirs.md", "newer")],
        };

        let error = update.rollback().unwrap_err();

        assert!(error.contains("Theirs.md") && !error.contains("Ours.md"));
        let text = |name: &str| fs::read_to_string(vault.join("Areas").join(name)).unwrap();
        assert_eq!(text("Ours.md"), "old");
        assert_eq!(text("Theirs.md"), "newer");
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn renaming_a_note_reports_every_path_that_search_must_reindex() {
        let vault = scaffolded_vault("rename-search-consumers");
        let vault_str = vault.to_string_lossy().to_string();
        let target = create_note(&vault_str, Some("Projects"), "Old Unique Target").unwrap();
        let reference = create_note(&vault_str, Some("Resources"), "Reference").unwrap();
        let reference_raw = fs::read_to_string(&reference.path).unwrap();
        fs::write(
            &reference.path,
            format!("{reference_raw}See [[Old Unique Target]].\n"),
        )
        .unwrap();
        let search = SearchIndex::new_in_memory().unwrap();
        search.index_note(&target.path).unwrap();
        search.index_note(&reference.path).unwrap();

        let outcome =
            super::rename_note_with_outcome(&target.path, "New Unique Target", &vault_str).unwrap();
        let mut upserts = vec![outcome.path.clone()];
        upserts.extend(outcome.rewritten_paths.clone());
        search
            .apply_note_changes(std::slice::from_ref(&target.path), &upserts)
            .unwrap();

        assert!(search.search("Old Unique Target", 10).unwrap().is_empty());
        let updated = search.search("New Unique Target", 10).unwrap();
        assert_eq!(updated.len(), 2);
        assert!(updated.iter().any(|result| result.path == outcome.path));
        assert!(updated.iter().any(|result| result.path == reference.path));
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn category_scan_is_recursive_and_filters_by_recorded_category() {
        let vault = scaffolded_vault("recursive-category-scan");
        let vault_str = vault.to_string_lossy().to_string();
        create_notebook(&vault_str, Some("Projects"), "Launch").unwrap();
        create_notebook(&vault_str, Some("Projects/Launch"), "Research").unwrap();
        let nested = create_note(
            &vault_str,
            Some("Projects/Launch/Research"),
            "Nested project",
        )
        .unwrap();
        let mismatched = create_note(&vault_str, Some("Areas"), "Wrong category").unwrap();
        let mismatched_path = vault.join("Projects/Launch/Wrong category.md");
        fs::rename(&mismatched.path, &mismatched_path).unwrap();

        let projects = super::scan_notes(
            &vault_str,
            Some(vault.join("Projects").to_string_lossy().as_ref()),
            &std::collections::HashSet::new(),
        )
        .unwrap();

        assert!(projects.iter().any(|note| note.path == nested.path));
        assert!(projects
            .iter()
            .all(|note| note.meta.category == Some(ParaCategory::Projects)));
        assert!(projects
            .iter()
            .all(|note| note.path != mismatched_path.to_string_lossy()));
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn an_unread_note_is_listed_from_its_name_and_folder_without_its_contents() {
        let vault = scaffolded_vault("unread-entries");
        let vault_str = vault.to_string_lossy().to_string();
        let text = "---\ntitle: \"Real title\"\ntags: [alpha]\ncategory: Areas\n---\nbody\n";
        let (read, unread) = (
            vault.join("Areas").join("read.md"),
            vault.join("Areas").join("un-read.md"),
        );
        fs::write(&read, text).unwrap();
        fs::write(&unread, text).unwrap();
        // Unread but deleted since: listed neither from the set nor from the disk.
        let skip =
            std::collections::HashSet::from([unread.clone(), vault.join("Areas").join("gone.md")]);

        let areas = vault.join("Areas");
        for scope in [None, areas.to_str()] {
            let notes = super::scan_notes(&vault_str, scope, &skip).unwrap();
            assert_eq!(notes.len(), 2);
            let entry = |path: &std::path::Path| {
                let path = path.to_str().unwrap();
                notes.iter().find(|note| note.path == path).unwrap()
            };
            assert_eq!(entry(&read).meta.title, "Real title");
            assert!(!entry(&read).unread);
            let listed = entry(&unread);
            assert!(listed.unread);
            assert_eq!(listed.meta.title, "un read");
            assert_eq!(listed.meta.category, Some(ParaCategory::Areas));
            assert!(listed.meta.tags.is_empty() && listed.preview.is_empty());
        }
        let tags = super::get_all_tags(&vault_str, &skip).unwrap();
        assert_eq!(tags, [("alpha".to_string(), 1)]);
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn conflict_copies_are_not_notes_or_para_counts() {
        let vault = scaffolded_vault("conflict-copy-isolation");
        let vault_str = vault.to_string_lossy().to_string();
        create_note(&vault_str, Some("Projects"), "Plan").unwrap();
        fs::write(
            vault.join("Projects/Plan.sync-conflict-20260913-142233-ABCDEF.md"),
            "conflict",
        )
        .unwrap();
        let notes = super::scan_notes(
            &vault_str,
            Some(vault.join("Projects").to_string_lossy().as_ref()),
            &std::collections::HashSet::new(),
        )
        .unwrap();
        assert_eq!(notes.len(), 1);
        let notebooks = super::scan_notebooks(&vault_str).unwrap();
        assert_eq!(
            notebooks
                .iter()
                .find(|entry| entry.name == "Projects")
                .unwrap()
                .note_count,
            1
        );
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn moving_a_note_between_categories_updates_its_recorded_category() {
        let vault = scaffolded_vault("move");
        let vault_str = vault.to_string_lossy().to_string();
        let entry = create_note(&vault_str, Some("Projects"), "Finished thing").unwrap();
        let original_id = entry.meta.id.clone();

        let archives = vault.join("Archives").to_string_lossy().to_string();
        let moved = move_note(&vault_str, &entry.path, &archives).unwrap();
        let moved_path = std::path::Path::new(&moved);

        assert_eq!(
            category_recorded_in(moved_path),
            Some(ParaCategory::Archives)
        );
        // Identity must survive the move, or version history keyed by id is orphaned.
        let raw = fs::read_to_string(moved_path).unwrap();
        let name = moved_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        assert_eq!(frontmatter::parse_note(&raw, &name).0.id, original_id);

        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn every_ordered_category_pair_preserves_note_identity_and_body() {
        let vault = scaffolded_vault("move-category-matrix");
        let vault_str = vault.to_string_lossy().to_string();

        for source_category in ParaCategory::ALL {
            for destination_category in ParaCategory::ALL {
                if source_category == destination_category {
                    continue;
                }
                let title = format!(
                    "{} to {}",
                    source_category.folder_name(),
                    destination_category.folder_name()
                );
                let entry =
                    create_note(&vault_str, Some(source_category.folder_name()), &title).unwrap();
                let raw = fs::read_to_string(&entry.path).unwrap();
                fs::write(&entry.path, format!("{raw}matrix-body-{title}\n")).unwrap();

                let moved = move_note(
                    &vault_str,
                    &entry.path,
                    &vault
                        .join(destination_category.folder_name())
                        .to_string_lossy(),
                )
                .unwrap();
                let moved_raw = fs::read_to_string(&moved).unwrap();
                let moved_meta = frontmatter::parse_note(&moved_raw, &format!("{title}.md")).0;

                assert_eq!(moved_meta.id, entry.meta.id);
                assert_eq!(moved_meta.category, Some(destination_category));
                assert!(moved_raw.contains(&format!("matrix-body-{title}")));
                assert!(!std::path::Path::new(&entry.path).exists());
            }
        }

        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn moving_a_note_preserves_its_body() {
        let vault = scaffolded_vault("move-body");
        let vault_str = vault.to_string_lossy().to_string();
        let entry = create_note(&vault_str, Some("Resources"), "Reference").unwrap();
        let raw = fs::read_to_string(&entry.path).unwrap();
        let body = frontmatter::parse_note(&raw, "Reference.md").1;
        fs::write(
            &entry.path,
            raw.replace(&body, "important content worth keeping\n"),
        )
        .unwrap();

        let archives = vault.join("Archives").to_string_lossy().to_string();
        let moved = move_note(&vault_str, &entry.path, &archives).unwrap();

        let moved_raw = fs::read_to_string(&moved).unwrap();
        assert!(moved_raw.contains("important content worth keeping"));
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn moving_a_note_never_overwrites_a_same_named_destination() {
        let vault = scaffolded_vault("move-collision");
        let vault_str = vault.to_string_lossy().to_string();
        let incoming = create_note(&vault_str, Some("Projects"), "Plan").unwrap();
        let incoming_raw = fs::read_to_string(&incoming.path).unwrap();
        fs::write(&incoming.path, format!("{incoming_raw}incoming body\n")).unwrap();
        let existing = create_note(&vault_str, Some("Resources"), "Plan").unwrap();
        let existing_raw = fs::read_to_string(&existing.path).unwrap();
        fs::write(&existing.path, format!("{existing_raw}existing body\n")).unwrap();

        let resources = vault.join("Resources");
        let moved = move_note(&vault_str, &incoming.path, &resources.to_string_lossy()).unwrap();
        let moved_path = std::path::Path::new(&moved);
        let existing_after = fs::read_to_string(&existing.path).unwrap();
        let moved_after = fs::read_to_string(moved_path).unwrap();

        assert_eq!(moved_path.file_name().unwrap(), "Plan 1.md");
        assert!(existing_after.contains("existing body"));
        assert!(moved_after.contains("incoming body"));
        assert_eq!(
            category_recorded_in(moved_path),
            Some(ParaCategory::Resources)
        );
        assert!(!std::path::Path::new(&incoming.path).exists());
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn moving_a_note_rejects_destinations_outside_para_categories() {
        let vault = scaffolded_vault("move-destination-policy");
        let vault_str = vault.to_string_lossy().to_string();
        let root_note = create_note(&vault_str, Some("Projects"), "Root attempt").unwrap();
        let legacy_note = create_note(&vault_str, Some("Projects"), "Legacy attempt").unwrap();
        let legacy_dir = vault.join("Inbox");
        fs::create_dir(&legacy_dir).unwrap();

        let root_result = move_note(&vault_str, &root_note.path, &vault_str);
        let legacy_result = move_note(&vault_str, &legacy_note.path, &legacy_dir.to_string_lossy());

        assert!(root_result.is_err(), "the vault root is not a category");
        assert!(
            legacy_result.is_err(),
            "a legacy top-level folder is not a category"
        );
        assert!(std::path::Path::new(&root_note.path).is_file());
        assert!(std::path::Path::new(&legacy_note.path).is_file());
        assert_eq!(
            category_recorded_in(std::path::Path::new(&root_note.path)),
            Some(ParaCategory::Projects)
        );
        assert_eq!(
            category_recorded_in(std::path::Path::new(&legacy_note.path)),
            Some(ParaCategory::Projects)
        );
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn moving_a_note_updates_path_based_wikilinks() {
        let vault = scaffolded_vault("move-wikilinks");
        let vault_str = vault.to_string_lossy().to_string();
        let target = create_note(&vault_str, Some("Projects"), "Target").unwrap();
        let reference = create_note(&vault_str, Some("Resources"), "Reference").unwrap();
        let reference_raw = fs::read_to_string(&reference.path).unwrap();
        fs::write(
            &reference.path,
            format!("{reference_raw}See [[Projects/Target]] and [[Projects/Target|the target]].\n"),
        )
        .unwrap();

        let archives = vault.join("Archives");
        move_note(&vault_str, &target.path, &archives.to_string_lossy()).unwrap();
        let reference_after = fs::read_to_string(&reference.path).unwrap();

        assert!(reference_after.contains("[[Archives/Target]]"));
        assert!(reference_after.contains("[[Archives/Target|the target]]"));
        assert!(!reference_after.contains("[[Projects/Target"));
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn moving_a_note_updates_quick_access_to_the_collision_safe_destination() {
        let vault = scaffolded_vault("move-quick-access");
        let vault_str = vault.to_string_lossy().to_string();
        let target = create_note(&vault_str, Some("Projects"), "Plan").unwrap();
        let _collision = create_note(&vault_str, Some("Archives"), "Plan").unwrap();
        save_quick_access(&vault_str, &["Projects/Plan.md".to_string()]).unwrap();

        let moved = move_note(
            &vault_str,
            &target.path,
            &vault.join("Archives").to_string_lossy(),
        )
        .unwrap();

        assert_eq!(
            std::path::Path::new(&moved),
            vault.join("Archives/Plan 1.md")
        );
        assert_eq!(
            load_quick_access(&vault_str).unwrap(),
            ["Archives/Plan 1.md"]
        );
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn corrupt_quick_access_blocks_a_move_before_the_source_changes() {
        let vault = scaffolded_vault("move-corrupt-quick-access");
        let vault_str = vault.to_string_lossy().to_string();
        let target = create_note(&vault_str, Some("Projects"), "Plan").unwrap();
        let source_before = fs::read(&target.path).unwrap();
        fs::write(helixnotes_dir(&vault_str).join("quick_access.json"), "{").unwrap();

        let result = move_note(
            &vault_str,
            &target.path,
            &vault.join("Archives").to_string_lossy(),
        );

        assert!(result.is_err());
        assert_eq!(fs::read(&target.path).unwrap(), source_before);
        assert!(!vault.join("Archives/Plan.md").exists());
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn unreadable_backlink_content_blocks_a_move_before_the_source_changes() {
        let vault = scaffolded_vault("move-unreadable-backlink");
        let vault_str = vault.to_string_lossy().to_string();
        let target = create_note(&vault_str, Some("Projects"), "Plan").unwrap();
        let source_before = fs::read(&target.path).unwrap();
        fs::write(vault.join("Resources/Invalid.md"), [0xff, 0xfe, 0xfd]).unwrap();

        let result = move_note(
            &vault_str,
            &target.path,
            &vault.join("Archives").to_string_lossy(),
        );

        assert!(result.is_err());
        assert_eq!(fs::read(&target.path).unwrap(), source_before);
        assert!(!vault.join("Archives/Plan.md").exists());
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn backlink_write_failure_rolls_back_the_note_links_and_quick_access() {
        let vault = scaffolded_vault("move-backlink-rollback");
        let vault_str = vault.to_string_lossy().to_string();
        let target = create_note(&vault_str, Some("Projects"), "Target").unwrap();
        let first = create_note(&vault_str, Some("Resources"), "First reference").unwrap();
        let second = create_note(&vault_str, Some("Areas"), "Second reference").unwrap();
        for reference in [&first, &second] {
            let raw = fs::read_to_string(&reference.path).unwrap();
            fs::write(&reference.path, format!("{raw}See [[Projects/Target]].\n")).unwrap();
        }
        super::add_quick_access(&vault_str, "Projects/Target.md").unwrap();
        let source_before = fs::read(&target.path).unwrap();
        let first_before = fs::read(&first.path).unwrap();
        let second_before = fs::read(&second.path).unwrap();
        let quick_access_path = helixnotes_dir(&vault_str).join("quick_access.json");
        let quick_access_before = fs::read(&quick_access_path).unwrap();

        let result = super::move_note_with_outcome_inner(
            &vault_str,
            &target.path,
            &vault.join("Archives").to_string_lossy(),
            Some(1),
        );

        assert!(result.is_err());
        assert_eq!(fs::read(&target.path).unwrap(), source_before);
        assert_eq!(fs::read(&first.path).unwrap(), first_before);
        assert_eq!(fs::read(&second.path).unwrap(), second_before);
        assert_eq!(fs::read(quick_access_path).unwrap(), quick_access_before);
        assert!(!vault.join("Archives/Target.md").exists());
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn moving_a_note_reindexes_the_target_and_every_rewritten_backlink() {
        let vault = scaffolded_vault("move-search-consumers");
        let vault_str = vault.to_string_lossy().to_string();
        create_notebook(&vault_str, Some("Projects"), "OldUniqueFolder").unwrap();
        create_notebook(&vault_str, Some("Archives"), "NewUniqueFolder").unwrap();
        let target = create_note(&vault_str, Some("Projects/OldUniqueFolder"), "Target").unwrap();
        let reference = create_note(&vault_str, Some("Resources"), "Reference").unwrap();
        let reference_raw = fs::read_to_string(&reference.path).unwrap();
        fs::write(
            &reference.path,
            format!("{reference_raw}See [[Projects/OldUniqueFolder/Target]].\n"),
        )
        .unwrap();
        let search = SearchIndex::new_in_memory().unwrap();
        search.index_note(&target.path).unwrap();
        search.index_note(&reference.path).unwrap();

        let outcome = move_note_with_outcome(
            &vault_str,
            &target.path,
            &vault.join("Archives/NewUniqueFolder").to_string_lossy(),
        )
        .unwrap();
        let mut upserts = vec![outcome.path.clone()];
        upserts.extend(outcome.rewritten_paths.clone());
        search
            .apply_note_changes(std::slice::from_ref(&target.path), &upserts)
            .unwrap();

        assert!(search.search("OldUniqueFolder", 10).unwrap().is_empty());
        let new_results = search.search("NewUniqueFolder", 10).unwrap();
        assert_eq!(new_results.len(), 1);
        assert_eq!(new_results[0].path, reference.path);
        let target_results = search.search("Target", 10).unwrap();
        assert!(target_results
            .iter()
            .any(|result| result.path == outcome.path));
        assert!(target_results
            .iter()
            .all(|result| result.path != target.path));
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn moving_a_note_with_malformed_frontmatter_leaves_the_source_unchanged() {
        let vault = scaffolded_vault("move-malformed-frontmatter");
        let vault_str = vault.to_string_lossy().to_string();
        let source = vault.join("Projects").join("Broken.md");
        let original =
            "---\nid: \"stable-id\"\ntitle: [broken\ncategory: Projects\n---\nvaluable body\n";
        fs::write(&source, original).unwrap();

        let resources = vault.join("Resources");
        let result = move_note(
            &vault_str,
            &source.to_string_lossy(),
            &resources.to_string_lossy(),
        );
        let source_after = fs::read_to_string(&source).ok();
        let destination_exists = resources.join("Broken.md").exists();

        fs::remove_dir_all(vault).unwrap();

        assert!(result.is_err(), "malformed frontmatter must block the move");
        assert_eq!(source_after.as_deref(), Some(original));
        assert!(!destination_exists);
    }

    #[test]
    fn a_note_changed_since_it_was_read_is_not_moved_to_trash() {
        let vault = scaffolded_vault("delete-if-revision");
        let vault_str = vault.to_string_lossy().to_string();
        let note = create_note(&vault_str, Some("Projects"), "Plan").unwrap();
        let checked = read_note(&vault_str, &note.path).unwrap().revision;
        fs::write(&note.path, "---\ntitle: Plan\n---\nEdited elsewhere.\n").unwrap();

        let refused = super::delete_note_if_revision(&vault_str, &note.path, &checked);
        let kept = fs::read_to_string(&note.path).unwrap();
        let current = read_note(&vault_str, &note.path).unwrap().revision;
        let deleted = super::delete_note_if_revision(&vault_str, &note.path, &current);
        let gone = !std::path::Path::new(&note.path).exists();
        fs::remove_dir_all(vault).unwrap();

        assert_eq!(refused, Err(super::NOTE_CHANGED_BEFORE_TRASH.to_string()));
        assert!(kept.contains("Edited elsewhere."));
        assert_eq!(deleted, Ok(()));
        assert!(gone);
    }

    #[test]
    fn restoring_a_categorized_note_uses_its_category_without_overwriting() {
        let vault = scaffolded_vault("restore-category");
        let vault_str = vault.to_string_lossy().to_string();
        let original = create_note(&vault_str, Some("Projects"), "Plan").unwrap();
        let original_id = original.meta.id.clone();
        super::delete_note(&vault_str, &original.path).unwrap();
        let replacement = create_note(&vault_str, Some("Projects"), "Plan").unwrap();
        let replacement_id = replacement.meta.id.clone();
        let trash = super::get_trash_contents(&vault_str).unwrap();
        let trash_path = trash.notes.first().unwrap().path.clone();

        let restored = super::restore_note(&vault_str, &trash_path).unwrap();
        let restored_path = std::path::Path::new(&restored);

        assert_eq!(restored_path, vault.join("Projects").join("Plan 1.md"));
        assert_eq!(
            category_recorded_in(restored_path),
            Some(ParaCategory::Projects)
        );
        let restored_raw = fs::read_to_string(restored_path).unwrap();
        let restored_meta = frontmatter::parse_note(&restored_raw, "Plan 1.md").0;
        assert_eq!(restored_meta.id, original_id);
        assert_eq!(
            category_recorded_in(std::path::Path::new(&replacement.path)),
            Some(ParaCategory::Projects)
        );
        let replacement_raw = fs::read_to_string(&replacement.path).unwrap();
        assert_eq!(
            frontmatter::parse_note(&replacement_raw, "Plan.md").0.id,
            replacement_id
        );
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn restoring_an_uncategorized_legacy_note_uses_the_holding_area() {
        let vault = scaffolded_vault("restore-uncategorized");
        let vault_str = vault.to_string_lossy().to_string();
        let trash = helixnotes_dir(&vault_str).join("trash");
        let trashed = trash.join("20240101000000000_Legacy.md");
        fs::write(
            &trashed,
            "---\nid: \"legacy-id\"\ntitle: \"Legacy\"\n---\nlegacy body\n",
        )
        .unwrap();

        let restored = super::restore_note(&vault_str, &trashed.to_string_lossy()).unwrap();
        let expected = super::unfiled_dir(&vault_str).join("Legacy.md");

        assert_eq!(std::path::Path::new(&restored), expected);
        assert!(expected.is_file());
        assert!(!vault.join("Legacy.md").exists());
        assert_eq!(category_recorded_in(&expected), None);
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn delete_create_restore_preserves_quick_access_by_note_identity() {
        let vault = scaffolded_vault("restore-quick-access-identity");
        let vault_str = vault.to_string_lossy().to_string();
        let original = create_note(&vault_str, Some("Projects"), "Plan").unwrap();
        super::add_quick_access(&vault_str, "Projects/Plan.md").unwrap();

        super::delete_note(&vault_str, &original.path).unwrap();
        let replacement = create_note(&vault_str, Some("Projects"), "Plan").unwrap();
        let trash_path = super::get_trash_contents(&vault_str).unwrap().notes[0]
            .path
            .clone();
        let restored = super::restore_note(&vault_str, &trash_path).unwrap();

        assert_eq!(
            std::path::Path::new(&restored),
            vault.join("Projects/Plan 1.md")
        );
        assert_eq!(
            super::load_quick_access(&vault_str).unwrap(),
            ["Projects/Plan 1.md"]
        );
        let stored = super::load_quick_access_entries(&vault_str).unwrap();
        assert_eq!(
            stored[0].note_id.as_deref(),
            Some(original.meta.id.as_str())
        );
        assert_ne!(
            stored[0].note_id.as_deref(),
            Some(replacement.meta.id.as_str())
        );
        let restored_raw = fs::read_to_string(restored).unwrap();
        assert_eq!(
            frontmatter::parse_note(&restored_raw, "Plan 1.md").0.id,
            original.meta.id
        );
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn trash_manifest_failure_rolls_back_the_note_and_quick_access() {
        let vault = scaffolded_vault("delete-manifest-rollback");
        let vault_str = vault.to_string_lossy().to_string();
        let note = create_note(&vault_str, Some("Projects"), "Plan").unwrap();
        super::add_quick_access(&vault_str, "Projects/Plan.md").unwrap();
        let note_before = fs::read(&note.path).unwrap();
        let quick_access_path = helixnotes_dir(&vault_str).join("quick_access.json");
        let quick_access_before = fs::read(&quick_access_path).unwrap();

        let result = super::delete_note_inner(&vault_str, &note.path, None, true);

        assert!(result.is_err());
        assert_eq!(fs::read(&note.path).unwrap(), note_before);
        assert_eq!(fs::read(&quick_access_path).unwrap(), quick_access_before);
        let trash = helixnotes_dir(&vault_str).join("trash");
        assert!(fs::read_dir(trash).unwrap().next().is_none());
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn restore_quick_access_failure_rolls_the_note_back_into_trash() {
        let vault = scaffolded_vault("restore-quick-access-rollback");
        let vault_str = vault.to_string_lossy().to_string();
        let note = create_note(&vault_str, Some("Projects"), "Plan").unwrap();
        super::add_quick_access(&vault_str, "Projects/Plan.md").unwrap();
        super::delete_note(&vault_str, &note.path).unwrap();
        let trash_path = super::get_trash_contents(&vault_str).unwrap().notes[0]
            .path
            .clone();
        let trash_before = fs::read(&trash_path).unwrap();
        let quick_access_path = helixnotes_dir(&vault_str).join("quick_access.json");
        let quick_access_before = fs::read(&quick_access_path).unwrap();
        let manifest = super::trashed_note_manifest_path(std::path::Path::new(&trash_path));

        let result = super::restore_note_inner(&vault_str, &trash_path, true, false);

        assert!(result.is_err());
        assert_eq!(fs::read(&trash_path).unwrap(), trash_before);
        assert_eq!(fs::read(&quick_access_path).unwrap(), quick_access_before);
        assert!(manifest.is_file());
        assert!(!vault.join("Projects/Plan.md").exists());
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn restore_manifest_cleanup_failure_rolls_back_note_and_quick_access() {
        let vault = scaffolded_vault("restore-manifest-rollback");
        let vault_str = vault.to_string_lossy().to_string();
        let note = create_note(&vault_str, Some("Projects"), "Plan").unwrap();
        super::add_quick_access(&vault_str, "Projects/Plan.md").unwrap();
        super::delete_note(&vault_str, &note.path).unwrap();
        let trash_path = super::get_trash_contents(&vault_str).unwrap().notes[0]
            .path
            .clone();
        let trash_before = fs::read(&trash_path).unwrap();
        let quick_access_path = helixnotes_dir(&vault_str).join("quick_access.json");
        let quick_access_before = fs::read(&quick_access_path).unwrap();
        let manifest = super::trashed_note_manifest_path(std::path::Path::new(&trash_path));

        let result = super::restore_note_inner(&vault_str, &trash_path, false, true);

        assert!(result.is_err());
        assert_eq!(fs::read(&trash_path).unwrap(), trash_before);
        assert_eq!(fs::read(&quick_access_path).unwrap(), quick_access_before);
        assert!(manifest.is_file());
        assert!(!vault.join("Projects/Plan.md").exists());
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn restore_rejects_a_trash_note_replaced_after_manifest_creation() {
        let vault = scaffolded_vault("restore-replaced-content");
        let vault_str = vault.to_string_lossy().to_string();
        let note = create_note(&vault_str, Some("Projects"), "Plan").unwrap();
        super::delete_note(&vault_str, &note.path).unwrap();
        let trash_path = super::get_trash_contents(&vault_str).unwrap().notes[0]
            .path
            .clone();
        let raw = fs::read_to_string(&trash_path).unwrap();
        fs::write(&trash_path, format!("{raw}\nreplacement body\n")).unwrap();

        let result = super::restore_note(&vault_str, &trash_path);

        assert!(result
            .as_deref()
            .unwrap_err()
            .contains("does not match the note content"));
        assert!(std::path::Path::new(&trash_path).is_file());
        assert!(!vault.join("Projects/Plan.md").exists());
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn content_sha256_keeps_the_revision_text_earlier_builds_wrote() {
        // sha2 0.10's `{:x}` text for each input. `s` hashes to a leading `0` digit and
        // `note-577` to a leading `00` byte, where a lost pad would show.
        for (content, expected) in [
            (
                "",
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            ),
            (
                "abc",
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            ),
            (
                "s",
                "043a718774c572bd8a25adbeb1bfcd5c0256ae11cecf9f9c3f925d0e52beaf89",
            ),
            (
                "note-577",
                "00511c426017213585bacdb6ebf70bf85a19a39b992d2b7109cd4f3fb7a97aec",
            ),
        ] {
            let revision = super::content_sha256(content.as_bytes());
            assert_eq!(revision, expected, "content_sha256({content:?})");
            assert_eq!(revision.len(), 64);
            assert!(revision
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')));
        }
    }

    #[test]
    fn restore_accepts_a_manifest_hash_written_by_the_previous_build() {
        // A note and its restore metadata as the build before sha2 0.11 left them in Trash. The
        // hash is that build's `content_sha256` of NOTE, kept as text so the test does not take
        // its expected value from the code under test.
        const NOTE: &str = "---\nid: \"previous-build-note\"\ntitle: \"Kept\"\ncategory: Projects\n---\nKept across the update.\n";
        const MANIFEST: &str = r#"{
  "note_id": "previous-build-note",
  "original_relative_path": "Projects/Kept.md",
  "quick_access_index": null,
  "content_sha256": "8a9cb7eca98b496c828a909e926f0a821906873aafc42bcfcf86941c05d96a10"
}"#;
        let vault = scaffolded_vault("restore-previous-build-manifest");
        let vault_str = vault.to_string_lossy().to_string();
        let trash = helixnotes_dir(&vault_str).join("trash");
        let trashed = trash.join("20261001000000000_Kept.md");
        let manifest = trash.join("20261001000000000_Kept.md.restore.json");
        fs::write(&trashed, NOTE).unwrap();
        fs::write(&manifest, MANIFEST).unwrap();

        let restored = super::restore_note(&vault_str, &trashed.to_string_lossy()).unwrap();

        let expected = vault.join("Projects").join("Kept.md");
        assert_eq!(std::path::Path::new(&restored), expected);
        assert_eq!(fs::read_to_string(&expected).unwrap(), NOTE);
        assert!(!trashed.exists());
        assert!(
            !manifest.exists(),
            "a restore that used the metadata removes it"
        );
        fs::remove_dir_all(vault).unwrap();
    }

    /// A note with `id: TRUE`: the release before gray_matter 0.3 read that id as "TRUE", and the
    /// parser now reads "true".
    const NOTE_WITH_CAPITALISED_BOOLEAN_ID: &str =
        "---\nid: TRUE\ntitle: Plan\ncategory: Projects\n---\nbody\n";

    /// Puts that note in Trash with the manifest that release wrote for it, whose `note_id` is
    /// "TRUE". Returns the trashed path.
    fn trash_the_note_with_the_old_id_reading(
        vault_str: &str,
        content_sha256: Option<String>,
    ) -> String {
        let trashed = helixnotes_dir(vault_str)
            .join("trash")
            .join("20240101000000000_Plan.md");
        fs::write(&trashed, NOTE_WITH_CAPITALISED_BOOLEAN_ID).unwrap();
        let manifest = super::TrashedNoteManifest {
            note_id: "TRUE".to_string(),
            original_relative_path: "Projects/Plan.md".to_string(),
            quick_access_index: Some(1),
            content_sha256,
        };
        fs::write(
            super::trashed_note_manifest_path(&trashed),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        trashed.to_string_lossy().to_string()
    }

    #[test]
    fn restore_accepts_an_id_that_now_reads_differently_when_the_content_is_unchanged() {
        let vault = scaffolded_vault("restore-old-id-reading");
        let vault_str = vault.to_string_lossy().to_string();
        let entry = |note_id: &str, relative_path: &str| super::QuickAccessEntry {
            note_id: Some(note_id.to_string()),
            relative_path: relative_path.to_string(),
        };
        // A stale entry under each reading of the id, and one that is not this note's.
        super::save_quick_access_entries(
            &vault_str,
            &[
                entry("TRUE", "Resources/Stale-old.md"),
                entry("other-id", "Resources/Other.md"),
                entry("true", "Resources/Stale-new.md"),
            ],
        )
        .unwrap();
        let trash_path = trash_the_note_with_the_old_id_reading(
            &vault_str,
            Some(super::content_sha256(
                NOTE_WITH_CAPITALISED_BOOLEAN_ID.as_bytes(),
            )),
        );
        let trashed = std::path::Path::new(&trash_path);

        let restored = super::restore_note(&vault_str, &trash_path).unwrap();

        assert_eq!(
            std::path::Path::new(&restored),
            vault.join("Projects/Plan.md")
        );
        assert_eq!(
            fs::read_to_string(&restored).unwrap(),
            NOTE_WITH_CAPITALISED_BOOLEAN_ID
        );
        assert!(!trashed.exists());
        assert!(!super::trashed_note_manifest_path(trashed).exists());
        assert_eq!(
            super::load_quick_access_entries(&vault_str).unwrap(),
            [
                entry("other-id", "Resources/Other.md"),
                entry("true", "Projects/Plan.md")
            ]
        );
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn restore_refuses_a_different_id_reading_unless_the_content_hash_matches() {
        for recorded_hash in [None, Some(super::content_sha256(b"another note"))] {
            let vault = scaffolded_vault("restore-id-mismatch");
            let vault_str = vault.to_string_lossy().to_string();
            let trash_path = trash_the_note_with_the_old_id_reading(&vault_str, recorded_hash);

            let result = super::restore_note(&vault_str, &trash_path);

            assert_eq!(
                result,
                Err("Trash restore metadata does not match the note identity".to_string())
            );
            assert_eq!(
                fs::read_to_string(&trash_path).unwrap(),
                NOTE_WITH_CAPITALISED_BOOLEAN_ID
            );
            assert!(!vault.join("Projects/Plan.md").exists());
            fs::remove_dir_all(vault).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn note_move_delete_and_restore_accept_a_symlinked_vault_path() {
        use std::os::unix::fs::symlink;

        let vault = scaffolded_vault("canonical-vault");
        let alias =
            vault.with_file_name(format!("para-ops-canonical-alias-{}", uuid::Uuid::new_v4()));
        symlink(&vault, &alias).unwrap();
        let alias_str = alias.to_string_lossy().to_string();
        let note = create_note(&alias_str, Some("Projects"), "Plan").unwrap();

        let moved = super::move_note(
            &alias_str,
            &note.path,
            &alias.join("Archives").to_string_lossy(),
        )
        .unwrap();
        super::delete_note(&alias_str, &moved).unwrap();
        let trash_path = super::get_trash_contents(&alias_str).unwrap().notes[0]
            .path
            .clone();
        let restored = super::restore_note(&alias_str, &trash_path).unwrap();

        assert!(std::path::Path::new(&restored).starts_with(&vault));
        assert_eq!(
            category_recorded_in(std::path::Path::new(&restored)),
            Some(ParaCategory::Archives)
        );
        fs::remove_file(alias).unwrap();
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn legacy_quick_access_migrates_to_note_ids_without_reordering() {
        let vault = scaffolded_vault("quick-access-migration");
        let vault_str = vault.to_string_lossy().to_string();
        let first = create_note(&vault_str, Some("Projects"), "First").unwrap();
        let second = create_note(&vault_str, Some("Resources"), "Second").unwrap();
        let legacy = vec!["Resources/Second.md", "Projects/First.md"];
        let file = helixnotes_dir(&vault_str).join("quick_access.json");
        let old = serde_json::to_vec(&legacy).unwrap();
        fs::write(&file, &old).unwrap();

        assert_eq!(super::load_quick_access(&vault_str).unwrap(), legacy);
        let stored = super::load_quick_access_entries(&vault_str).unwrap();
        assert_eq!(stored.len(), 2);
        assert_eq!(stored[0].note_id.as_deref(), Some(second.meta.id.as_str()));
        assert_eq!(stored[1].note_id.as_deref(), Some(first.meta.id.as_str()));
        assert_eq!(super::get_quick_access_notes(&vault_str).unwrap().len(), 2);
        // It is read in the background too, so only a change of the list writes it.
        assert_eq!(fs::read(&file).unwrap(), old);

        let paths = super::load_quick_access(&vault_str).unwrap();
        save_quick_access(&vault_str, &paths).unwrap();
        let disk: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(disk["version"], 1);
        assert_eq!(disk["entries"][0]["note_id"], second.meta.id);
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn a_reorder_of_quick_access_never_drops_a_pin() {
        let vault = scaffolded_vault("quick-access-reorder");
        let vault_str = vault.to_string_lossy().to_string();
        create_notebook(&vault_str, Some("Projects"), "Kit").unwrap();
        for title in ["One", "Two", "Three"] {
            create_note(&vault_str, Some("Projects/Kit"), title).unwrap();
            super::add_quick_access(&vault_str, &format!("Projects/Kit/{title}.md")).unwrap();
        }
        let list = || super::load_quick_access(&vault_str).unwrap();
        let reorder = |titles: &[&str]| {
            let paths: Vec<String> = titles
                .iter()
                .map(|title| format!("Projects/Kit/{title}.md"))
                .collect();
            super::reorder_quick_access(&vault_str, &paths)
        };

        // The list does not show a note that is away.
        let two = vault.join("Projects/Kit/Two.md");
        fs::rename(&two, vault.join("away")).unwrap();
        reorder(&["Three", "One"]).unwrap();
        let kept = ["Three", "Two", "One"];
        assert_eq!(list(), kept.map(|title| format!("Projects/Kit/{title}.md")));
        fs::rename(vault.join("away"), &two).unwrap();

        assert!(reorder(&["One", "One", "Two"]).is_err());

        // The order was read before the notebook got another name.
        let kit = vault.join("Projects/Kit").to_string_lossy().to_string();
        super::rename_notebook_with_active(&vault_str, &kit, "Tools", None).unwrap();
        assert!(reorder(&["One", "Two", "Three"]).is_err());
        assert_eq!(
            list(),
            kept.map(|title| format!("Projects/Tools/{title}.md"))
        );
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn filing_an_unfiled_note_gives_it_a_category_and_moves_it() {
        let vault = scaffolded_vault("filing");
        let vault_str = vault.to_string_lossy().to_string();
        let unfiled = super::unfiled_dir(&vault_str);
        fs::create_dir_all(&unfiled).unwrap();
        let waiting = unfiled.join("waiting.md");
        fs::write(&waiting, "---\nid: \"x\"\ntitle: \"Waiting\"\n---\nbody\n").unwrap();

        let filed =
            super::file_unfiled_note(&vault_str, &waiting.to_string_lossy(), "Resources").unwrap();

        let filed_path = std::path::Path::new(&filed);
        assert!(filed_path.starts_with(vault.join("Resources")));
        assert_eq!(
            category_recorded_in(filed_path),
            Some(ParaCategory::Resources),
            "the category must be written onto the note, not just implied by the folder"
        );
        assert!(!waiting.exists());
        assert!(super::list_unfiled_notes(&vault_str).unwrap().is_empty());
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn filing_rejects_a_category_that_is_not_one_of_the_four() {
        let vault = scaffolded_vault("filing-bad");
        let vault_str = vault.to_string_lossy().to_string();
        let unfiled = super::unfiled_dir(&vault_str);
        fs::create_dir_all(&unfiled).unwrap();
        let waiting = unfiled.join("waiting.md");
        fs::write(&waiting, "---\nid: \"x\"\ntitle: \"Waiting\"\n---\nbody\n").unwrap();

        assert!(super::file_unfiled_note(&vault_str, &waiting.to_string_lossy(), "Inbox").is_err());
        assert!(
            waiting.exists(),
            "a rejected filing must leave the note alone"
        );
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn filing_only_applies_to_notes_in_the_holding_area() {
        let vault = scaffolded_vault("filing-scope");
        let vault_str = vault.to_string_lossy().to_string();
        let entry = create_note(&vault_str, Some("Projects"), "Already filed").unwrap();

        assert!(super::file_unfiled_note(&vault_str, &entry.path, "Archives").is_err());
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn filing_rejects_a_traversal_path_without_touching_the_outside_file() {
        let vault = scaffolded_vault("filing-traversal");
        let vault_str = vault.to_string_lossy().to_string();
        let unfiled = super::unfiled_dir(&vault_str);
        fs::create_dir_all(&unfiled).unwrap();

        let outside = std::env::temp_dir().join(format!("outside-{}.md", Uuid::new_v4()));
        let original = "---\nid: \"outside\"\ntitle: \"Outside\"\n---\nuntouched\n";
        fs::write(&outside, original).unwrap();
        let traversal = unfiled
            .join("..")
            .join("..")
            .join("..")
            .join(outside.file_name().unwrap());

        let result =
            super::file_unfiled_note(&vault_str, &traversal.to_string_lossy(), "Resources");
        let outside_after = fs::read_to_string(&outside).ok();

        fs::remove_dir_all(&vault).unwrap();
        if outside.exists() {
            fs::remove_file(&outside).unwrap();
        }

        assert!(result.is_err(), "path traversal must be rejected");
        assert_eq!(
            outside_after.as_deref(),
            Some(original),
            "a rejected path must not read-modify-write an outside file"
        );
    }

    #[cfg(unix)]
    #[test]
    fn filing_rejects_a_symlinked_note_without_touching_its_target() {
        use std::os::unix::fs::symlink;

        let vault = scaffolded_vault("filing-note-symlink");
        let vault_str = vault.to_string_lossy().to_string();
        let unfiled = super::unfiled_dir(&vault_str);
        fs::create_dir_all(&unfiled).unwrap();

        let outside = std::env::temp_dir().join(format!("outside-{}.md", Uuid::new_v4()));
        let original = "---\nid: \"outside\"\ntitle: \"Outside\"\n---\nuntouched\n";
        fs::write(&outside, original).unwrap();
        let linked_note = unfiled.join("linked.md");
        symlink(&outside, &linked_note).unwrap();

        let result =
            super::file_unfiled_note(&vault_str, &linked_note.to_string_lossy(), "Resources");
        let outside_after = fs::read_to_string(&outside).unwrap();

        fs::remove_dir_all(&vault).unwrap();
        fs::remove_file(&outside).unwrap();

        assert!(result.is_err(), "symlinked notes must be rejected");
        assert_eq!(
            outside_after, original,
            "a rejected symlink must not mutate its outside target"
        );
    }

    #[cfg(unix)]
    #[test]
    fn filing_rejects_a_symlinked_holding_directory() {
        use std::os::unix::fs::symlink;

        let vault = scaffolded_vault("filing-dir-symlink");
        let vault_str = vault.to_string_lossy().to_string();
        let unfiled = super::unfiled_dir(&vault_str);
        let outside_dir = std::env::temp_dir().join(format!("outside-holding-{}", Uuid::new_v4()));
        fs::create_dir_all(&outside_dir).unwrap();
        symlink(&outside_dir, &unfiled).unwrap();
        let outside_note = outside_dir.join("waiting.md");
        let original = "---\nid: \"outside\"\ntitle: \"Outside\"\n---\nuntouched\n";
        fs::write(&outside_note, original).unwrap();

        let linked_note = unfiled.join("waiting.md");
        let result =
            super::file_unfiled_note(&vault_str, &linked_note.to_string_lossy(), "Resources");
        let outside_after = fs::read_to_string(&outside_note).ok();

        fs::remove_dir_all(&vault).unwrap();
        fs::remove_dir_all(&outside_dir).unwrap();

        assert!(
            result.is_err(),
            "a symlinked holding directory must be rejected"
        );
        assert_eq!(
            outside_after.as_deref(),
            Some(original),
            "a rejected holding directory must not move or rewrite an outside note"
        );
    }

    #[cfg(unix)]
    #[test]
    fn filing_rejects_a_symlinked_category_destination_before_rewriting_the_note() {
        use std::os::unix::fs::symlink;

        let vault = scaffolded_vault("filing-destination-symlink");
        let vault_str = vault.to_string_lossy().to_string();
        let unfiled = super::unfiled_dir(&vault_str);
        fs::create_dir_all(&unfiled).unwrap();
        let waiting = unfiled.join("waiting.md");
        let original = "---\nid: \"waiting\"\ntitle: \"Waiting\"\n---\nuntouched\n";
        fs::write(&waiting, original).unwrap();

        let resources = vault.join("Resources");
        fs::remove_dir(&resources).unwrap();
        let outside_dir = std::env::temp_dir().join(format!("outside-category-{}", Uuid::new_v4()));
        fs::create_dir_all(&outside_dir).unwrap();
        symlink(&outside_dir, &resources).unwrap();

        let result = super::file_unfiled_note(&vault_str, &waiting.to_string_lossy(), "Resources");
        let source_after = fs::read_to_string(&waiting).ok();
        let outside_entries = fs::read_dir(&outside_dir).unwrap().count();

        fs::remove_dir_all(&vault).unwrap();
        fs::remove_dir_all(&outside_dir).unwrap();

        assert!(result.is_err(), "symlinked category roots must be rejected");
        assert_eq!(
            source_after.as_deref(),
            Some(original),
            "destination validation must happen before the source is rewritten"
        );
        assert_eq!(
            outside_entries, 0,
            "a rejected category destination must not receive a note"
        );
    }

    #[test]
    fn filing_only_accepts_regular_markdown_files() {
        let vault = scaffolded_vault("filing-kind");
        let vault_str = vault.to_string_lossy().to_string();
        let unfiled = super::unfiled_dir(&vault_str);
        fs::create_dir_all(&unfiled).unwrap();
        let text_file = unfiled.join("waiting.txt");
        let original = "not a note";
        fs::write(&text_file, original).unwrap();
        let directory = unfiled.join("directory.md");
        fs::create_dir(&directory).unwrap();

        let text_result =
            super::file_unfiled_note(&vault_str, &text_file.to_string_lossy(), "Resources");
        let directory_result =
            super::file_unfiled_note(&vault_str, &directory.to_string_lossy(), "Resources");
        let text_after = fs::read_to_string(&text_file).ok();

        fs::remove_dir_all(&vault).unwrap();

        assert!(text_result.is_err(), "non-Markdown files must be rejected");
        assert!(directory_result.is_err(), "directories must be rejected");
        assert_eq!(
            text_after.as_deref(),
            Some(original),
            "a rejected non-Markdown file must not be moved or rewritten"
        );
    }

    #[test]
    fn the_category_folders_cannot_be_renamed_deleted_or_moved() {
        let vault = scaffolded_vault("protected");
        let vault_str = vault.to_string_lossy().to_string();
        let projects = vault.join("Projects").to_string_lossy().to_string();

        assert!(super::rename_notebook_with_active(&vault_str, &projects, "Stuff", None).is_err());
        assert!(super::delete_notebook(&vault_str, &projects).is_err());
        let areas = vault.join("Areas").to_string_lossy().to_string();
        assert!(super::move_notebook_with_active(&vault_str, &projects, &areas, None).is_err());
        assert!(create_notebook(&vault_str, None, "Inbox").is_err());

        // Still there, and still a category.
        assert!(vault.join("Projects").is_dir());
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn folders_inside_a_category_remain_editable() {
        // Only the four roots are fixed; ordinary organisation within them is not.
        let vault = scaffolded_vault("sub-editable");
        let vault_str = vault.to_string_lossy().to_string();
        create_notebook(&vault_str, Some("Projects"), "Launch").unwrap();
        let sub = vault.join("Projects/Launch").to_string_lossy().to_string();

        let renamed = super::rename_notebook_with_active(&vault_str, &sub, "Relaunch", None)
            .unwrap()
            .path;

        assert!(std::path::Path::new(&renamed).is_dir());
        assert!(vault.join("Projects/Relaunch").is_dir());
        fs::remove_dir_all(vault).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_vault_opened_through_a_symlink_keeps_its_categories_and_moves_its_notebooks() {
        let vault = scaffolded_vault("symlinked-notebooks");
        let link = vault.with_extension("link");
        std::os::unix::fs::symlink(&vault, &link).unwrap();
        let link_str = link.to_str().unwrap();
        fs::create_dir(vault.join("Projects/Launch")).unwrap();
        super::set_notebook_icon(link_str, "Projects/Launch", Some("box")).unwrap();
        let at = |path: &str| link.join(path).to_string_lossy().into_owned();

        let projects = at("Projects");
        assert!(super::delete_notebook(link_str, &projects).is_err());
        assert!(
            super::rename_notebook_with_active(link_str, &projects, "Stuff", None).is_err(),
            "a category got another name"
        );
        assert!(
            super::move_notebook_with_active(link_str, &projects, &at("Areas"), None).is_err(),
            "a category was moved"
        );
        assert!(vault.join("Projects").is_dir());

        super::rename_notebook_with_active(link_str, &at("Projects/Launch"), "Set", None).unwrap();
        super::move_notebook_with_active(link_str, &at("Projects/Set"), &at("Areas"), None)
            .unwrap();
        let icons = super::load_notebook_icons(link_str).unwrap();
        assert_eq!(icons.get("Areas/Set").map(String::as_str), Some("box"));
        fs::remove_file(link).unwrap();
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn notebook_lifecycle_enumerates_all_descendant_notes() {
        let vault = scaffolded_vault("notebook-note-paths");
        let vault_str = vault.to_string_lossy().to_string();
        let notebook = vault.join("Projects/Launch");
        fs::create_dir_all(notebook.join("Research")).unwrap();
        fs::write(notebook.join("Plan.md"), "plan").unwrap();
        fs::write(notebook.join("Research/Source.md"), "source").unwrap();
        fs::write(notebook.join("Research/ignore.txt"), "not a note").unwrap();

        let mut paths = super::notebook_note_paths(&vault_str, &notebook.to_string_lossy())
            .unwrap()
            .into_iter()
            .map(|path| {
                std::path::Path::new(&path)
                    .strip_prefix(&vault)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect::<Vec<_>>();
        paths.sort();

        assert_eq!(
            paths,
            vec![
                "Projects/Launch/Plan.md",
                "Projects/Launch/Research/Source.md"
            ]
        );
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn moving_notebook_between_categories_updates_descendants_and_survives_reconciliation() {
        let vault = scaffolded_vault("move-notebook-category");
        let vault_str = vault.to_string_lossy().to_string();
        create_notebook(&vault_str, Some("Projects"), "Launch").unwrap();
        create_notebook(&vault_str, Some("Projects/Launch"), "Drafts").unwrap();
        let plan = create_note(&vault_str, Some("Projects/Launch"), "Plan").unwrap();
        let draft = create_note(&vault_str, Some("Projects/Launch/Drafts"), "Draft").unwrap();
        let plan_raw = fs::read_to_string(&plan.path).unwrap();
        fs::write(
            &plan.path,
            format!("{plan_raw}unique-folder-move-search-token\n"),
        )
        .unwrap();
        let reference = create_note(&vault_str, Some("Resources"), "Reference").unwrap();
        let reference_raw = fs::read_to_string(&reference.path).unwrap();
        fs::write(
            &reference.path,
            format!("{reference_raw}[[Projects/Launch/Plan]] [[Projects/Launch/Drafts/Draft]]\n"),
        )
        .unwrap();
        super::add_quick_access(&vault_str, "Projects/Launch/Drafts/Draft.md").unwrap();
        let search = SearchIndex::new_in_memory().unwrap();
        search.rebuild(&vault_str).unwrap();

        let plan_before_move = super::read_note(&vault_str, &plan.path).unwrap();
        let moved_outcome = super::move_notebook_with_active(
            &vault_str,
            &vault.join("Projects/Launch").to_string_lossy(),
            &vault.join("Archives").to_string_lossy(),
            Some(&plan.path),
        )
        .unwrap();
        let moved = moved_outcome.path;
        let moved_active_note = moved_outcome.active_note.unwrap();
        let moved_root = std::path::Path::new(&moved);
        let moved_plan = moved_root.join("Plan.md");
        let moved_draft = moved_root.join("Drafts/Draft.md");
        assert_eq!(
            moved_active_note.path,
            moved_plan.to_string_lossy().to_string(),
            "the command-facing move outcome must identify the committed destination"
        );
        assert_eq!(
            moved_active_note.meta.category,
            Some(ParaCategory::Archives),
            "the authoritative active note must include the category rewrite"
        );
        assert_ne!(
            moved_active_note.revision, plan_before_move.revision,
            "the authoritative active note must carry the post-rewrite CAS revision"
        );

        assert_eq!(
            category_recorded_in(&moved_plan),
            Some(ParaCategory::Archives)
        );
        assert_eq!(
            category_recorded_in(&moved_draft),
            Some(ParaCategory::Archives)
        );
        for (path, original) in [(&moved_plan, &plan), (&moved_draft, &draft)] {
            let raw = fs::read_to_string(path).unwrap();
            let filename = path.file_name().unwrap().to_string_lossy();
            assert_eq!(
                frontmatter::parse_note(&raw, &filename).0.id,
                original.meta.id
            );
        }
        let reference_after = fs::read_to_string(&reference.path).unwrap();
        assert!(reference_after.contains("[[Archives/Launch/Plan]]"));
        assert!(reference_after.contains("[[Archives/Launch/Drafts/Draft]]"));
        assert_eq!(
            super::load_quick_access(&vault_str).unwrap(),
            ["Archives/Launch/Drafts/Draft.md"]
        );
        let report = super::reconcile_categories(&vault_str).unwrap();
        search.rebuild(&vault_str).unwrap();
        let search_results = search
            .search("unique-folder-move-search-token", 10)
            .unwrap();
        assert_eq!(report.relocated, 0);
        assert_eq!(search_results.len(), 1);
        assert_eq!(search_results[0].path, moved_plan.to_string_lossy());
        assert!(search_results
            .iter()
            .all(|result| !result.path.contains("Projects/Launch")));
        assert!(moved_plan.is_file());
        assert!(moved_draft.is_file());
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn a_pre_para_vault_keeps_its_notes_when_opened() {
        // Opening an existing vault must add structure without moving or losing notes.
        let vault = std::env::temp_dir().join(format!("para-legacy-{}", Uuid::new_v4()));
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("existing.md"), "# Existing\n\nvaluable\n").unwrap();

        ensure_vault_structure(&vault.to_string_lossy()).unwrap();

        assert_eq!(
            fs::read_to_string(vault.join("existing.md")).unwrap(),
            "# Existing\n\nvaluable\n",
            "an existing note must be left exactly as it was"
        );
        assert_eq!(category_recorded_in(&vault.join("existing.md")), None);
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn compares_numeric_segments_anywhere_in_names() {
        let mut names = ["Class 10b", "Class 2b", "Class 10a", "Class 2a"];
        names.sort_by(|left, right| compare_natural_names(left, right));
        assert_eq!(names, ["Class 2a", "Class 2b", "Class 10a", "Class 10b"]);
        assert_eq!(
            compare_natural_names("Class 02", "Class 2b"),
            std::cmp::Ordering::Less
        );
    }

    #[test]
    fn sorts_notebooks_with_numeric_names_naturally() {
        let vault =
            std::env::temp_dir().join(format!("helixnotes-natural-sort-test-{}", Uuid::new_v4()));
        let nested = vault.join("Classes");
        fs::create_dir_all(&nested).unwrap();
        let expected = ["5g", "6g", "7g", "8g", "9g", "10g", "11g", "12g"];
        for name in ["10g", "11g", "12g", "5g", "6g", "7g", "8g", "9g"] {
            fs::create_dir(vault.join(name)).unwrap();
            fs::create_dir(nested.join(name)).unwrap();
        }

        let notebooks = scan_notebooks(&vault.to_string_lossy()).unwrap();
        let root_names: Vec<_> = notebooks
            .iter()
            .filter(|notebook| notebook.name != "Classes")
            .map(|notebook| notebook.name.as_str())
            .collect();
        assert_eq!(root_names, expected);
        let nested_names: Vec<_> = notebooks
            .iter()
            .find(|notebook| notebook.name == "Classes")
            .unwrap()
            .children
            .iter()
            .map(|notebook| notebook.name.as_str())
            .collect();
        assert_eq!(nested_names, expected);

        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn persists_and_removes_builtin_notebook_icons() {
        let vault =
            std::env::temp_dir().join(format!("helixnotes-notebook-icon-test-{}", Uuid::new_v4()));
        let vault_path = vault.to_string_lossy();
        fs::create_dir_all(helixnotes_dir(&vault_path)).unwrap();

        set_notebook_icon(&vault_path, r"Projects\Client", Some("builtin:briefcase")).unwrap();
        let stored: std::collections::HashMap<String, String> = serde_json::from_str(
            &fs::read_to_string(helixnotes_dir(&vault_path).join("notebook_icons.json")).unwrap(),
        )
        .unwrap();
        assert!(stored.contains_key("Projects/Client"));
        assert!(!stored.contains_key(r"Projects\Client"));

        let icons = load_notebook_icons(&vault_path).unwrap();
        assert_eq!(
            icons.get("Projects/Client").map(String::as_str),
            Some("builtin:briefcase")
        );

        set_notebook_icon(&vault_path, "Projects/Client", None).unwrap();
        assert!(load_notebook_icons(&vault_path).unwrap().is_empty());

        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn normalizes_legacy_notebook_icon_keys_when_loading() {
        let vault =
            std::env::temp_dir().join(format!("helixnotes-notebook-icon-test-{}", Uuid::new_v4()));
        let vault_path = vault.to_string_lossy();
        let icons_path = helixnotes_dir(&vault_path).join("notebook_icons.json");
        fs::create_dir_all(helixnotes_dir(&vault_path)).unwrap();
        fs::write(&icons_path, r#"{"Projects\\Client":"builtin:folder"}"#).unwrap();

        let icons = load_notebook_icons(&vault_path).unwrap();
        assert_eq!(
            icons.get("Projects/Client").map(String::as_str),
            Some("builtin:folder")
        );

        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn loads_only_requested_note_switcher_titles() {
        let vault =
            std::env::temp_dir().join(format!("helixnotes-note-switcher-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&vault).unwrap();

        let mut note_paths = Vec::new();
        for index in 0..8 {
            let path = vault.join(format!("Note {index}.md"));
            fs::write(
                &path,
                format!("---\ntitle: Note {index}\n---\n\nNote {index} body.\n"),
            )
            .unwrap();
            note_paths.push(path);
        }
        fs::write(
            vault.join("Unrelated.md"),
            "---\ntitle: Unrelated\n---\n\nMust not be loaded.\n",
        )
        .unwrap();

        let outside =
            std::env::temp_dir().join(format!("helixnotes-outside-note-{}.md", Uuid::new_v4()));
        fs::write(&outside, "---\ntitle: Outside\n---\n").unwrap();

        let requested = vec![
            note_paths[0].to_string_lossy().into_owned(),
            note_paths[0].to_string_lossy().into_owned(),
            vault.join("Missing.md").to_string_lossy().into_owned(),
            outside.to_string_lossy().into_owned(),
            note_paths[1].to_string_lossy().into_owned(),
            note_paths[2].to_string_lossy().into_owned(),
            note_paths[3].to_string_lossy().into_owned(),
            note_paths[4].to_string_lossy().into_owned(),
            note_paths[5].to_string_lossy().into_owned(),
            note_paths[6].to_string_lossy().into_owned(),
            note_paths[7].to_string_lossy().into_owned(),
        ];

        let vault_path = vault.to_string_lossy();
        let titles = get_note_switcher_titles(&vault_path, &requested).unwrap();
        assert_eq!(titles.len(), 6);
        assert_eq!(
            titles
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            vec![
                "Note 0.md",
                "Note 1.md",
                "Note 2.md",
                "Note 3.md",
                "Note 4.md",
                "Note 5.md",
            ]
        );
        assert!(titles.iter().all(|entry| entry.title != "Unrelated"));
        assert!(titles.iter().all(|entry| entry.title != "Outside"));

        fs::remove_dir_all(vault).unwrap();
        fs::remove_file(outside).unwrap();
    }

    #[test]
    fn reads_markdown_notes_from_trash_without_allowing_external_files() {
        let test_root =
            std::env::temp_dir().join(format!("helixnotes-path-security-test-{}", Uuid::new_v4()));
        let vault = test_root.join("vault");
        let trash = helixnotes_dir(&vault.to_string_lossy()).join("trash");
        let trashed_note = trash.join("20240101000000000_Note.md");
        let outside = test_root.join("outside.md");
        fs::create_dir_all(&trash).unwrap();
        fs::write(&trashed_note, "---\ntitle: Note\n---\n\ntrashed").unwrap();
        fs::write(&outside, "outside").unwrap();

        assert!(read_note(&vault.to_string_lossy(), &trashed_note.to_string_lossy()).is_ok());
        assert!(read_note(&vault.to_string_lossy(), &outside.to_string_lossy()).is_err());

        fs::remove_dir_all(test_root).unwrap();
    }

    #[test]
    fn holding_notes_are_readable_but_other_metadata_paths_are_not() {
        let vault = scaffolded_vault("holding-read");
        let vault_str = vault.to_string_lossy().to_string();
        let holding = super::unfiled_dir(&vault_str);
        let waiting = holding.join("waiting.md");
        let metadata_note = helixnotes_dir(&vault_str).join("private.md");
        let trash_note = helixnotes_dir(&vault_str).join("trash").join("deleted.md");
        let outside = std::env::temp_dir().join(format!("outside-holding-{}.md", Uuid::new_v4()));
        fs::create_dir(&holding).unwrap();
        fs::write(&waiting, "---\ntitle: Waiting\n---\n\npreview me").unwrap();
        fs::write(&metadata_note, "metadata").unwrap();
        fs::write(&trash_note, "trash").unwrap();
        fs::write(&outside, "outside").unwrap();

        let preview = super::read_unfiled_note(&vault_str, &waiting.to_string_lossy()).unwrap();
        assert_eq!(preview.content.trim(), "preview me");
        assert!(super::read_unfiled_note(&vault_str, &metadata_note.to_string_lossy()).is_err());
        assert!(super::read_unfiled_note(&vault_str, &trash_note.to_string_lossy()).is_err());
        assert!(super::read_unfiled_note(&vault_str, &outside.to_string_lossy()).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let linked = holding.join("linked.md");
            symlink(&outside, &linked).unwrap();
            assert!(super::read_unfiled_note(&vault_str, &linked.to_string_lossy()).is_err());
            assert!(
                super::list_unfiled_notes(&vault_str)
                    .unwrap()
                    .iter()
                    .all(|note| note.path != linked.to_string_lossy()),
                "the holding list must not expose a symlink target's metadata or preview"
            );
        }

        fs::remove_dir_all(vault).unwrap();
        fs::remove_file(outside).unwrap();
    }

    #[test]
    fn rejects_permanent_deletion_outside_trash() {
        let test_root =
            std::env::temp_dir().join(format!("helixnotes-path-security-test-{}", Uuid::new_v4()));
        let vault = test_root.join("vault");
        let outside = test_root.join("outside.md");
        fs::create_dir_all(helixnotes_dir(&vault.to_string_lossy()).join("trash")).unwrap();
        fs::write(&outside, "must survive").unwrap();

        let result = permanent_delete(&vault.to_string_lossy(), &outside.to_string_lossy());

        assert!(result.is_err());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "must survive");
        fs::remove_dir_all(test_root).unwrap();
    }

    #[test]
    fn permanent_deletion_removes_the_note_restore_manifest() {
        let vault = scaffolded_vault("permanent-delete-manifest");
        let vault_str = vault.to_string_lossy().to_string();
        let note = create_note(&vault_str, Some("Projects"), "Disposable").unwrap();
        super::delete_note(&vault_str, &note.path).unwrap();
        let trash_path = super::get_trash_contents(&vault_str).unwrap().notes[0]
            .path
            .clone();
        let manifest = super::trashed_note_manifest_path(std::path::Path::new(&trash_path));
        assert!(manifest.is_file());

        permanent_delete(&vault_str, &trash_path).unwrap();

        assert!(!std::path::Path::new(&trash_path).exists());
        assert!(!manifest.exists());
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn rejects_notebook_creation_outside_vault() {
        let test_root =
            std::env::temp_dir().join(format!("helixnotes-path-security-test-{}", Uuid::new_v4()));
        let vault = test_root.join("vault");
        fs::create_dir_all(&vault).unwrap();

        let result = create_notebook(&vault.to_string_lossy(), Some(".."), "escaped");

        assert!(result.is_err());
        assert!(!test_root.join("escaped").exists());
        fs::remove_dir_all(test_root).unwrap();
    }

    #[test]
    fn rejects_traversal_in_restored_notebook_metadata() {
        let test_root =
            std::env::temp_dir().join(format!("helixnotes-path-security-test-{}", Uuid::new_v4()));
        let vault = test_root.join("vault");
        let trash = helixnotes_dir(&vault.to_string_lossy()).join("trash");
        let trashed_notebook = trash.join("20240101000000000_Notebook");
        fs::create_dir_all(&trashed_notebook).unwrap();
        fs::write(trash.join("20240101000000000_Notebook.meta"), "../escaped").unwrap();

        let result = restore_notebook(
            &vault.to_string_lossy(),
            &trashed_notebook.to_string_lossy(),
        );

        assert!(result.is_err());
        assert!(trashed_notebook.exists());
        assert!(!test_root.join("escaped").exists());
        fs::remove_dir_all(test_root).unwrap();
    }

    #[test]
    fn duplicates_note_content_and_assigns_unique_identity_and_name() {
        let vault =
            std::env::temp_dir().join(format!("helixnotes-duplicate-note-test-{}", Uuid::new_v4()));
        let notebook = vault.join("Projects");
        fs::create_dir_all(&notebook).unwrap();
        let vault = crate::vault::path::canonicalize(&vault, "test vault").unwrap();
        let notebook = vault.join("Projects");
        let source_path = notebook.join("Project.md");
        let source_raw = "---\nid: source-id\ntitle: Project\ntags:\n  - work\npinned: true\ncreated: 2020-01-01T00:00:00Z\nmodified: 2020-01-02T00:00:00Z\naliases:\n  - Plan\n---\n# Project\n\nOriginal body.\n";
        fs::write(&source_path, source_raw).unwrap();

        let vault_path = vault.to_string_lossy();
        let first = duplicate_note(&source_path.to_string_lossy(), &vault_path).unwrap();
        let second = duplicate_note(&source_path.to_string_lossy(), &vault_path).unwrap();

        assert_eq!(first.meta.title, "Project copy");
        assert_eq!(second.meta.title, "Project copy 2");
        assert_eq!(first.meta.tags, vec!["work"]);
        assert!(!first.meta.pinned);
        assert_ne!(first.meta.id, "source-id");
        assert_ne!(first.meta.id, second.meta.id);
        assert_eq!(first.relative_path, "Projects/Project copy.md");
        assert_eq!(second.relative_path, "Projects/Project copy 2.md");

        let first_raw = fs::read_to_string(&first.path).unwrap();
        assert!(first_raw.contains("aliases:\n- Plan"));
        assert!(first_raw.contains("# Project copy\n\nOriginal body."));
        assert!(!first_raw.contains("\n# Project\n"));
        assert_eq!(fs::read_to_string(&source_path).unwrap(), source_raw);

        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn a_long_title_is_cut_to_a_short_file_name_and_kept_whole_in_the_note() {
        // 300 two-byte characters: 600 bytes, more than Linux allows in one file name (#213).
        let vault = scaffolded_vault("long-title");
        let vault_str = vault.to_string_lossy().to_string();
        let title = "é".repeat(300);

        let first = create_note(&vault_str, Some("Areas"), &title).unwrap();
        let second = create_note(&vault_str, Some("Areas"), &title).unwrap();

        let cut = "é".repeat(100);
        assert_eq!(first.relative_path, format!("Areas/{cut}.md"));
        assert_eq!(second.relative_path, format!("Areas/{cut} 1.md"));
        assert_eq!(first.meta.title, title);
        let raw = fs::read_to_string(&first.path).unwrap();
        assert_eq!(frontmatter::parse_note(&raw, "x.md").0.title, title);
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn a_title_in_wide_characters_is_cut_by_bytes_and_still_saves() {
        // 100 three- or four-byte characters would be 300 or 400 bytes, over Linux's 255.
        let vault = scaffolded_vault("wide-title");
        let vault_str = vault.to_string_lossy().to_string();
        for (title, kept) in [
            ("中".repeat(150), "中".repeat(66)),
            ("😀".repeat(150), "😀".repeat(50)),
        ] {
            let first = create_note(&vault_str, Some("Areas"), &title).unwrap();
            let second = create_note(&vault_str, Some("Areas"), &title).unwrap();
            assert_eq!(first.relative_path, format!("Areas/{kept}.md"));
            assert_eq!(second.relative_path, format!("Areas/{kept} 1.md"));
            assert_eq!(first.meta.title, title);
        }
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn a_cut_file_name_does_not_end_in_a_space_or_a_full_stop() {
        let vault = scaffolded_vault("cut-ending");
        let vault_str = vault.to_string_lossy().to_string();
        let words = "a".repeat(97);

        let entry =
            create_note(&vault_str, Some("Areas"), &format!("{words}. . and more")).unwrap();

        assert_eq!(entry.relative_path, format!("Areas/{words}.md"));
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn a_long_title_of_full_stops_is_not_trimmed_to_an_empty_name() {
        let vault = scaffolded_vault("all-dots");
        let vault_str = vault.to_string_lossy().to_string();
        let title = ".".repeat(101);

        let entry = create_note(&vault_str, Some("Areas"), &title).unwrap();

        assert_eq!(entry.relative_path, format!("Areas/{}.md", ".".repeat(100)));
        let read = read_vault_note(&vault_str, &entry.path).unwrap();
        assert_eq!(read.meta.title, title);
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn a_short_title_ending_in_a_full_stop_keeps_it() {
        // Only a cut trims; a whole title is named as typed.
        let vault = scaffolded_vault("short-dot");
        let vault_str = vault.to_string_lossy().to_string();

        let entry = create_note(&vault_str, Some("Areas"), "Buy paint etc.").unwrap();

        assert_eq!(entry.relative_path, "Areas/Buy paint etc..md");
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn duplicating_a_long_titled_note_finds_a_free_name_each_time() {
        // The copy number used to go into the title before the name was made from it; with a cap
        // that number would be cut off, and the search for a free name would never end.
        let vault = scaffolded_vault("duplicate-long");
        let vault_str = vault.to_string_lossy().to_string();
        let title = "word ".repeat(40).trim_end().to_string();
        let source = create_note(&vault_str, Some("Areas"), &title).unwrap();

        let first = duplicate_note(&source.path, &vault_str).unwrap();
        let second = duplicate_note(&source.path, &vault_str).unwrap();

        // " copy" falls past the cut, so the first free name is the source's own plus " 2".
        let stem = note_file_stem(&title);
        assert_eq!(note_file_stem(&format!("{title} copy")), stem);
        assert_eq!(first.meta.title, format!("{title} copy 2"));
        assert_eq!(second.meta.title, format!("{title} copy 3"));
        assert_eq!(first.relative_path, format!("Areas/{stem} 2.md"));
        assert_eq!(second.relative_path, format!("Areas/{stem} 3.md"));
        assert_eq!(source.relative_path, format!("Areas/{stem}.md"));
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn renaming_to_a_long_title_cuts_the_file_name_and_keeps_the_title() {
        let vault = scaffolded_vault("rename-long");
        let vault_str = vault.to_string_lossy().to_string();
        let source = create_note(&vault_str, Some("Areas"), "Short").unwrap();
        let title = "é".repeat(300);

        let renamed = rename_note(&source.path, &title, &vault_str).unwrap();

        assert!(renamed.ends_with(&format!("{}.md", "é".repeat(100))));
        let raw = fs::read_to_string(&renamed).unwrap();
        assert_eq!(frontmatter::parse_note(&raw, "x.md").0.title, title);
        fs::remove_dir_all(vault).unwrap();
    }
}
