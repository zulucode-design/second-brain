//! Indexing changes the app did not make.
//!
//! The app's own write paths keep the index current as they go. Anything else that
//! touches the vault — another editor, a hand-restored file, and soon the sync sidecar
//! (ADR-0002) — leaves notes on disk that search cannot see. This module closes that gap
//! by turning filesystem events into index updates.
//!
//! Two decisions shape it:
//!
//! **Intent is resolved at flush time, not read from the event.** A path is only ever
//! recorded as *touched*; when the batch flushes, the filesystem is asked whether that
//! path exists, and it becomes an upsert or a removal accordingly. `notify` reports an
//! external move as a rename on some platforms and as an unordered Remove + Create on
//! others, so trusting the event kind risks the removal landing last and deleting a note
//! that is really there. Asking the filesystem makes create, edit, delete and move the
//! same operation, and immune to those differences.
//!
//! **A burst becomes one commit.** A first sync can fire thousands of events; reindexing
//! per event would thrash. Paths coalesce into a set, and a path is only flushed once it
//! has been quiet — and unchanged — for [`SETTLE`], which is also what keeps a note that
//! another process is still writing from being indexed half-written.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use tauri::{AppHandle, Manager};
use walkdir::WalkDir;

use crate::search::{is_absent, is_ignored_by_index, is_missing, SearchIndex};
use crate::semantic_search::SemanticIndex;
use crate::state::AppState;

/// How long a path must be quiet, and unchanged, before it is indexed.
///
/// This is the whole defence against indexing a half-written note: an editor writing in
/// several `write` calls keeps resetting the timer, so the read happens after the writer
/// has stopped rather than in the middle of it.
const SETTLE: Duration = Duration::from_millis(400);

/// How often the loop wakes to check for settled paths when no events are arriving.
const TICK: Duration = Duration::from_millis(100);

/// What a path looked like when it was last seen changing.
///
/// Size and mtime together are enough to tell "still being written" from "quiet": a slow
/// writer that pauses longer than [`SETTLE`] still moves one of them, so the path is held
/// back for another window instead of being read torn.
#[derive(PartialEq, Eq)]
struct Fingerprint {
    len: u64,
    modified: Option<SystemTime>,
}

impl Fingerprint {
    fn of(path: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(path).ok()?;
        Some(Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
        })
    }
}

struct Seen {
    at: Instant,
    fingerprint: Option<Fingerprint>,
}

impl Seen {
    fn now(path: &Path) -> Self {
        Self {
            at: Instant::now(),
            fingerprint: Fingerprint::of(path),
        }
    }
}

/// Handle for reporting that something outside the app touched a path.
#[derive(Clone)]
pub struct ExternalChanges {
    tx: Sender<PathBuf>,
}

impl ExternalChanges {
    /// Record a touched path. Cheap and never blocks: the caller is the watcher thread,
    /// which must stay responsive to the OS event stream.
    pub fn touch(&self, path: PathBuf) {
        let _ = self.tx.send(path);
    }
}

/// Start the coalescing indexer for `vault_path`. The thread ends when the returned
/// [`ExternalChanges`] and all its clones are dropped, which happens when the vault closes.
pub fn start(app: AppHandle, vault_path: String, search: Arc<SearchIndex>) -> ExternalChanges {
    let (tx, rx) = mpsc::channel::<PathBuf>();
    std::thread::spawn(move || {
        let mut pending: HashMap<PathBuf, Seen> = HashMap::new();
        let mut held_back = false;
        loop {
            // Only poll while something is waiting to settle; otherwise block, so an idle
            // vault costs nothing.
            let received = if pending.is_empty() {
                rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
            } else {
                rx.recv_timeout(TICK)
            };
            match received {
                Ok(path) => {
                    pending.insert(path.clone(), Seen::now(&path));
                    // Take whatever else is already queued before doing any work, so a
                    // burst collapses instead of flushing once per event.
                    while let Ok(path) = rx.try_recv() {
                        pending.insert(path.clone(), Seen::now(&path));
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }

            if pending.is_empty() {
                continue;
            }

            // Defer rather than drop while a bulk writer holds the vault. Dropping would
            // leave the index silently missing whatever landed during the import.
            if app.state::<AppState>().importing.load(Ordering::Relaxed) {
                continue;
            }

            // The pass over a vault's new notes can move thousands of them. Indexing each move
            // beside it doubled the time until search was complete.
            if crate::commands::catching_up(&app.state::<AppState>()) {
                held_back = true;
                continue;
            }

            let settled = take_settled(&mut pending, Instant::now());
            if settled.is_empty() {
                continue;
            }
            if std::mem::take(&mut held_back) {
                compare(&app, &vault_path, &search);
            } else {
                flush(&app, &vault_path, &search, settled);
            }
        }
    });
    ExternalChanges { tx }
}

/// Remove and return the paths that have gone quiet, holding back any still changing.
///
/// A path whose fingerprint moved since it was recorded is not settled: its timer is
/// restarted so it gets another full window. That is what stops a long write being read
/// half-finished.
fn take_settled(pending: &mut HashMap<PathBuf, Seen>, now: Instant) -> Vec<PathBuf> {
    let mut settled = Vec::new();
    pending.retain(|path, seen| {
        if now.duration_since(seen.at) < SETTLE {
            return true;
        }
        if Fingerprint::of(path) == seen.fingerprint {
            settled.push(path.clone());
            return false;
        }
        // Still moving, so give it a fresh window rather than reading it half-written.
        *seen = Seen::now(path);
        true
    });
    settled
}

/// Split settled paths by what is actually on disk, then apply them in one commit.
///
/// This is where "resolve intent at flush time" happens: the event that queued a path is
/// never consulted, only whether the path is a file right now.
fn apply(
    search: &SearchIndex,
    vault: &Path,
    settled: Vec<PathBuf>,
) -> Result<AppliedChanges, ApplyFailure> {
    let mut upserts: Vec<String> = Vec::new();
    let mut gone = Vec::new();
    let mut folder_arrived = false;

    for path in settled {
        let text = path.to_string_lossy().to_string();
        if path.is_file() {
            if !is_note_name(&path, vault) {
                // A path can change identity between the notify event and this settled
                // read (Syncthing publishes conflict copies through renames). Treat a file
                // that is no note as absent here so a stale document is also retired.
                gone.push(text);
            } else {
                upserts.push(text);
            }
        } else if path.is_dir() {
            folder_arrived = true;
            // A folder that still exists means it arrived — renamed or moved into place.
            // Linux reports a child event per note and this would be redundant, but
            // Windows reports only the folder, so without walking it the notes inside
            // would leave the index at their old path and never return at the new one.
            match notes_within(&path, vault) {
                Ok(notes) => upserts.extend(notes),
                Err(error) => return Err(ApplyFailure::new(error, gone, vec![text])),
            }
        } else if out_of_reach(&path).is_some() {
            // Out of reach is not gone: reading it fails below, and the failure is reported.
            upserts.push(text);
        } else {
            gone.push(text);
        }
    }

    // A vanished path may be a folder, which the filesystem reports as one event while
    // leaving every note beneath it indexed. Resolve the whole batch in a single pass:
    // a sync burst can remove thousands of paths, and scanning per path would make one
    // flush thousands of full index scans.
    let mut removals: HashSet<String> = match search.indexed_paths_under_any(&gone) {
        Ok(descendants) => descendants.into_iter().collect(),
        Err(error) => return Err(ApplyFailure::new(error, gone, upserts)),
    };
    removals.extend(gone);

    // Windows reports a renamed folder as its new path only, never the old one, so the
    // entries left at the old path have nothing to retire them and search would return
    // each note twice — once pointing at a file that is no longer there. Retire whatever
    // the filesystem no longer backs. Only on a folder event, which is rare, and it makes
    // the index self-healing against any removal the watcher failed to see.
    if folder_arrived {
        match search.indexed_paths_missing_on_disk() {
            Ok(stale) => removals.extend(stale),
            Err(error) => {
                return Err(ApplyFailure::new(
                    error,
                    removals.into_iter().collect(),
                    upserts,
                ))
            }
        }
    }

    // One path can reach a batch twice — a folder event contributes every note inside it
    // while the notes may also arrive as their own events. `apply_note_changes` issues all
    // deletes before all adds, so a repeated path would be deleted once and then added
    // twice, leaving two documents and returning the note twice from search.
    let mut upserts: Vec<String> = {
        let mut seen = HashSet::new();
        upserts.retain(|path| seen.insert(path.clone()));
        upserts
    };

    if upserts.is_empty() && removals.is_empty() {
        return Ok(AppliedChanges {
            removals: Vec::new(),
            upserts,
        });
    }
    let removals: Vec<String> = removals.into_iter().collect();
    if let Err(error) = search.apply_note_changes(&removals, &upserts) {
        return Err(ApplyFailure::new(error, removals, upserts));
    }
    // A path that was absent above may have been restored and indexed by the app before the
    // removal went through, and the app's own writes are not reported again.
    let mut restored = Vec::new();
    let mut gone = Vec::new();
    for path in removals {
        let note = Path::new(&path);
        if note.is_file() && is_note_name(note, vault) {
            restored.push(path);
        } else if let Some(error) = out_of_reach(note) {
            return Err(ApplyFailure::new(error.to_string(), vec![path], upserts));
        } else {
            gone.push(path);
        }
    }
    let removals = gone;
    if !restored.is_empty() {
        if let Err(error) = search.apply_note_changes(&[], &restored) {
            return Err(ApplyFailure::new(error, removals, restored));
        }
        upserts.extend(restored);
    }
    Ok(AppliedChanges { removals, upserts })
}

/// Every note inside `directory`, for when the filesystem reports the folder rather than
/// its contents.
///
/// Bounded by the folder that moved rather than the vault, and only reached on a directory
/// event, so this does not run during ordinary note edits.
fn notes_within(directory: &Path, vault: &Path) -> Result<Vec<String>, String> {
    WalkDir::new(directory)
        .into_iter()
        .filter_entry(|entry| !is_ignored_by_index(entry.path(), vault))
        .filter_map(|entry| match entry {
            Ok(entry) => (entry.file_type().is_file()
                && entry.path().extension().and_then(|value| value.to_str()) == Some("md"))
            .then(|| Ok(entry.path().to_string_lossy().to_string())),
            Err(error) if is_missing(&error) => None,
            Err(error) => Some(Err(error.to_string())),
        })
        .collect()
}

/// Recheck the complete path at flush time rather than trusting its earlier event name.
fn is_note_name(path: &Path, vault: &Path) -> bool {
    path.extension().and_then(|value| value.to_str()) == Some("md")
        && !is_ignored_by_index(path, vault)
}

/// Why it is unknown whether anything is at `path`; `None` when it is known. A link that leads
/// nowhere is known.
fn out_of_reach(path: &Path) -> Option<std::io::Error> {
    let error = std::fs::symlink_metadata(path).err()?;
    (!is_absent(&error)).then_some(error)
}

/// A failed batch, carrying the paths involved so a repair issue can name them.
#[derive(Debug)]
struct ApplyFailure {
    error: String,
    paths: Vec<String>,
}

struct AppliedChanges {
    removals: Vec<String>,
    upserts: Vec<String>,
}

impl ApplyFailure {
    /// Keeps a bounded sample of the paths: a failed sync burst could involve thousands,
    /// and a repair message listing them all helps nobody.
    fn new(error: String, removals: Vec<String>, upserts: Vec<String>) -> Self {
        let mut paths = removals;
        paths.extend(upserts);
        paths.sort();
        paths.truncate(20);
        Self { error, paths }
    }
}

/// The semantic index of `vault_path`, or `None` once another vault is open: this thread can
/// outlive its vault for a moment.
fn semantic_index(state: &AppState, vault_path: &str) -> Option<Arc<SemanticIndex>> {
    let (index, open) = crate::similar_notes::open_index(state)?;
    (open == vault_path).then_some(index)
}

/// Bring the index up to date after changes were held back. Nearly all of them are moves the
/// pass made and indexed itself, so this reads only the notes whose entry is out of date.
fn compare(app: &AppHandle, vault_path: &str, search: &SearchIndex) {
    index_whole_vault(
        app,
        vault_path,
        search,
        &[vault_path.to_string()],
        "Indexing changes made outside the app failed",
        || search.reconcile(vault_path),
    );
}

/// Run `work` on the whole index and publish its outcome, then compare the semantic index as
/// well, unless another vault is open by now.
fn index_whole_vault(
    app: &AppHandle,
    vault_path: &str,
    search: &SearchIndex,
    paths: &[String],
    failure: &str,
    work: impl Fn() -> Result<Vec<String>, String>,
) {
    let state = app.state::<AppState>();
    if !settle(&state, vault_path, search, paths, failure, work) {
        return;
    }
    let Some(semantic) = semantic_index(&state, vault_path) else {
        return;
    };
    if let Err(error) = semantic.reconcile_from_notes(Path::new(vault_path)) {
        log::error!("Could not reconcile semantic changes made outside the app: {error}");
    }
}

/// Run `work` without the note lock, as it can take long, and publish its outcome with it.
/// False when another vault is open by then.
fn settle(
    state: &AppState,
    vault_path: &str,
    search: &SearchIndex,
    paths: &[String],
    failure: &str,
    work: impl Fn() -> Result<Vec<String>, String>,
) -> bool {
    loop {
        let incomplete = search.incomplete_runs.load(Ordering::SeqCst);
        let outcome = work();
        // An opening vault holds the note lock, so under it the vault cannot change before the
        // outcome is published.
        let _mutation = state.note_mutation.lock();
        let active = state.config.lock().ok();
        if active.is_none_or(|config| config.active_vault.as_deref() != Some(vault_path)) {
            return false;
        }
        // Newer work left something out of the index meanwhile, and this success would clear
        // its issue.
        let complete = matches!(&outcome, Ok(left_out) if left_out.is_empty());
        if complete && incomplete != search.incomplete_runs.load(Ordering::SeqCst) {
            continue;
        }
        if let Err(error) = crate::commands::publish_search_outcome(
            state,
            vault_path,
            paths.to_vec(),
            outcome,
            failure,
        ) {
            log::error!("Could not publish the repair status: {error}");
        }
        return true;
    }
}

fn flush(app: &AppHandle, vault_path: &str, search: &Arc<SearchIndex>, settled: Vec<PathBuf>) {
    let semantic = semantic_index(&app.state::<AppState>(), vault_path);
    let applied = match apply(search, Path::new(vault_path), settled) {
        Ok(applied) => applied,
        Err(ApplyFailure { error, paths }) => {
            // Same recovery policy the app's own write paths use.
            let failure = format!(
                "Indexing changes made outside the app failed ({error}); full rebuild also failed"
            );
            index_whole_vault(app, vault_path, search, &paths, &failure, || {
                search.rebuild(vault_path)
            });
            return;
        }
    };

    let Some(semantic) = semantic else {
        return;
    };
    for path in applied.removals {
        if let Err(error) = semantic.note_removed(Path::new(&path)) {
            log::error!("Could not remove an external semantic-search change: {error}");
        }
    }
    for path in applied.upserts {
        if let Err(error) = semantic.note_changed(Path::new(&path)) {
            log::error!("Could not queue an external semantic-search change: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_older_success_does_not_clear_the_issue_of_a_newer_failure() {
        let vault = std::env::temp_dir().join(format!("sb-settle-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&vault).unwrap();
        let path = vault.to_str().unwrap();
        let state = AppState::new(crate::types::AppConfig {
            active_vault: Some(path.to_string()),
            ..Default::default()
        });
        let search = SearchIndex::new(path).unwrap();
        std::fs::write(vault.join("unreadable.md"), b"\xff\xfe").unwrap();
        let missing = vault.join("missing");
        // A save that fails to index, then a sync that brings a note nothing can read.
        for (newer_in, issue) in [(missing.to_str().unwrap(), "failed"), (path, "left out")] {
            let runs = std::cell::Cell::new(0);
            let settled = settle(&state, path, &search, &[], "Indexing failed", || {
                runs.set(runs.get() + 1);
                if runs.get() > 1 {
                    return Err(format!("{issue} again"));
                }
                let newer = search.reconcile(newer_in);
                assert!(newer.as_ref().map_or(true, |left_out| !left_out.is_empty()));
                crate::commands::publish_search_outcome(&state, path, vec![], newer, "Newer")?;
                Ok(Vec::new())
            });
            assert!(settled);
            assert_eq!(runs.get(), 2, "{issue}");
            let status = state.repair_status.lock().unwrap().clone();
            assert_eq!(status.issues.len(), 1);
            assert!(status.issues[0].message.ends_with("again"));
        }
        drop(search);
        std::fs::remove_dir_all(&vault).unwrap();
    }

    fn touched_at(path: &Path, now: Instant, ago: Duration) -> Seen {
        Seen {
            at: now - ago,
            fingerprint: Fingerprint::of(path),
        }
    }

    fn note(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        path
    }

    fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("external-{label}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A vault with a real on-disk index, so these exercise the acceptance criteria
    /// end to end rather than asserting on the plan.
    fn indexed_vault(label: &str) -> (PathBuf, SearchIndex) {
        let vault = scratch(label);
        for category in ["Projects", "Archives"] {
            std::fs::create_dir_all(vault.join(category)).unwrap();
        }
        std::fs::create_dir_all(vault.join(".helixnotes")).unwrap();
        let index = SearchIndex::new(vault.to_str().unwrap()).unwrap();
        index.rebuild(vault.to_str().unwrap()).unwrap();
        (vault, index)
    }

    fn hits(index: &SearchIndex, query: &str) -> Vec<String> {
        index
            .search(query, 50)
            .unwrap()
            .into_iter()
            .map(|result| result.path)
            .collect()
    }

    #[test]
    fn a_note_created_outside_the_app_becomes_findable() {
        let (vault, index) = indexed_vault("created");
        let path = note(
            &vault.join("Projects"),
            "New.md",
            "body about zylophonic things",
        );
        assert!(hits(&index, "zylophonic").is_empty());

        apply(&index, &vault, vec![path.clone()]).unwrap();

        assert_eq!(hits(&index, "zylophonic"), vec![path.to_string_lossy()]);
        std::fs::remove_dir_all(vault).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_be_listed_fails_the_batch_and_keeps_its_notes_findable() {
        use std::os::unix::fs::PermissionsExt;
        let (vault, index) = indexed_vault("unlistable");
        let folder = vault.join("Projects").join("Denied");
        std::fs::create_dir_all(&folder).unwrap();
        let path = note(&folder, "Inside.md", "zylophonic");
        apply(&index, &vault, vec![path.clone()]).unwrap();

        let mode = |mode| std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(&folder, mode(0o000)).unwrap();
        // Root lists it anyway, so there is nothing to test then.
        let denied = std::fs::read_dir(&folder).is_err();
        let listed = apply(&index, &vault, vec![folder.clone()]);
        let reported_note = apply(&index, &vault, vec![path.clone()]);
        std::fs::set_permissions(&folder, mode(0o755)).unwrap();

        if denied {
            assert!(listed.is_err());
            assert!(reported_note.is_err());
        }
        assert_eq!(hits(&index, "zylophonic"), vec![path.to_string_lossy()]);
        std::fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn a_folder_above_the_vault_does_not_hide_its_notes() {
        let (outer, _) = indexed_vault("inside-assets");
        let vault = outer.join("assets").join("Vault");
        let hidden = vault.join("assets");
        std::fs::create_dir_all(&hidden).unwrap();
        let path = note(&vault, "Inside.md", "zylophonic");
        let resource = note(&hidden, "Resource.md", "zylophonic");
        let index = SearchIndex::new_in_memory().unwrap();

        index.rebuild(vault.to_str().unwrap()).unwrap();
        assert_eq!(hits(&index, "zylophonic"), vec![path.to_string_lossy()]);
        apply(&index, &vault, vec![path.clone(), resource]).unwrap();

        assert_eq!(hits(&index, "zylophonic"), vec![path.to_string_lossy()]);
        std::fs::remove_dir_all(outer).unwrap();
    }

    #[test]
    fn a_folder_replaced_by_a_file_takes_its_notes_out_and_adds_nothing() {
        let (vault, index) = indexed_vault("replaced");
        let folder = vault.join("Projects").join("Sub");
        std::fs::create_dir_all(&folder).unwrap();
        let path = note(&folder, "Inside.md", "zylophonic");
        apply(&index, &vault, vec![path.clone()]).unwrap();
        std::fs::remove_dir_all(&folder).unwrap();
        std::fs::write(&folder, "zylophonic").unwrap();

        let applied = apply(&index, &vault, vec![path.clone(), folder]).unwrap();

        assert!(applied.removals.contains(&path.to_string_lossy().into()));
        assert!(applied.upserts.is_empty());
        assert!(hits(&index, "zylophonic").is_empty());
        std::fs::remove_dir_all(vault).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_note_replaced_by_a_link_to_itself_is_gone() {
        let (vault, index) = indexed_vault("looping");
        let path = note(&vault.join("Projects"), "Loop.md", "zylophonic");
        apply(&index, &vault, vec![path.clone()]).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("Loop.md", &path).unwrap();

        apply(&index, &vault, vec![path]).unwrap();

        assert!(hits(&index, "zylophonic").is_empty());
        std::fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn a_conflict_copy_queued_by_the_watcher_never_becomes_findable() {
        let (vault, index) = indexed_vault("conflict-copy");
        let conflict = note(
            &vault.join("Projects"),
            "Plan.sync-conflict-20260914-153417-PEER.md",
            "conflict-only-zylophonic",
        );

        apply(&index, &vault, vec![conflict]).unwrap();

        assert!(hits(&index, "conflict-only-zylophonic").is_empty());
        std::fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn an_edit_outside_the_app_replaces_the_old_content() {
        let (vault, index) = indexed_vault("edited");
        let path = note(
            &vault.join("Projects"),
            "Edit.md",
            "the original quixotrope text",
        );
        apply(&index, &vault, vec![path.clone()]).unwrap();
        assert_eq!(hits(&index, "quixotrope").len(), 1);

        std::fs::write(&path, "replaced with zylophonic text").unwrap();
        apply(&index, &vault, vec![path.clone()]).unwrap();

        assert_eq!(
            hits(&index, "zylophonic").len(),
            1,
            "new content must match"
        );
        assert!(
            hits(&index, "quixotrope").is_empty(),
            "old content must not"
        );
        std::fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn a_note_deleted_outside_the_app_disappears_from_search() {
        let (vault, index) = indexed_vault("deleted");
        let path = note(&vault.join("Projects"), "Doomed.md", "zylophonic");
        apply(&index, &vault, vec![path.clone()]).unwrap();
        assert_eq!(hits(&index, "zylophonic").len(), 1);

        std::fs::remove_file(&path).unwrap();
        apply(&index, &vault, vec![path]).unwrap();

        assert!(hits(&index, "zylophonic").is_empty());
        std::fs::remove_dir_all(vault).unwrap();
    }

    /// The move arrives as two touched paths in one batch, in the order that would break
    /// a naive implementation: the destination first, then the vanished source.
    #[test]
    fn a_note_moved_between_categories_is_found_once_at_its_new_home() {
        let (vault, index) = indexed_vault("moved");
        let source = note(&vault.join("Projects"), "Move.md", "zylophonic content");
        apply(&index, &vault, vec![source.clone()]).unwrap();

        let destination = vault.join("Archives").join("Move.md");
        std::fs::rename(&source, &destination).unwrap();
        apply(&index, &vault, vec![destination.clone(), source.clone()]).unwrap();

        assert_eq!(
            hits(&index, "zylophonic"),
            vec![destination.to_string_lossy()],
            "the note must be found once, at its new location"
        );
        std::fs::remove_dir_all(vault).unwrap();
    }

    /// Deleting a folder reports only the folder, so its notes would otherwise survive in
    /// the index as results pointing at files that no longer exist.
    #[test]
    fn deleting_a_folder_outside_the_app_removes_the_notes_inside_it() {
        let (vault, index) = indexed_vault("folder-deleted");
        let notebook = vault.join("Projects").join("Launch");
        std::fs::create_dir_all(&notebook).unwrap();
        let inside = vec![
            note(&notebook, "One.md", "zylophonic one"),
            note(&notebook, "Two.md", "zylophonic two"),
        ];
        let outside = note(&vault.join("Projects"), "Keep.md", "zylophonic keeper");
        apply(
            &index,
            &vault,
            [inside.clone(), vec![outside.clone()]].concat(),
        )
        .unwrap();
        assert_eq!(hits(&index, "zylophonic").len(), 3);

        std::fs::remove_dir_all(&notebook).unwrap();
        apply(&index, &vault, vec![notebook]).unwrap();

        assert_eq!(
            hits(&index, "zylophonic"),
            vec![outside.to_string_lossy()],
            "only the note outside the deleted folder should remain"
        );
        std::fs::remove_dir_all(vault).unwrap();
    }

    /// The coalescing claim: many events for one note become one indexed document, and a
    /// whole burst is a single commit rather than one per event.
    /// Windows reports a folder rename as a single directory event with no per-note events
    /// to follow, so the batch below contains only the two directory paths. Linux happens to
    /// send child events as well, which is why this only failed on Windows.
    #[test]
    fn a_folder_renamed_with_no_child_events_reindexes_the_notes_inside() {
        let (vault, index) = indexed_vault("folder-renamed");
        let source = vault.join("Projects").join("Launch");
        std::fs::create_dir_all(&source).unwrap();
        let names = ["One.md", "Two.md"];
        for name in names {
            note(&source, name, "zylophonic inside");
        }
        apply(
            &index,
            &vault,
            names.iter().map(|n| source.join(n)).collect(),
        )
        .unwrap();
        assert_eq!(hits(&index, "zylophonic").len(), 2);

        let destination = vault.join("Archives").join("Launch");
        std::fs::rename(&source, &destination).unwrap();

        // Only the destination: Windows reports the folder's new path and never the old
        // one, so nothing here identifies what to retire.
        apply(&index, &vault, vec![destination.clone()]).unwrap();

        let mut found = hits(&index, "zylophonic");
        found.sort();
        let mut expected: Vec<String> = names
            .iter()
            .map(|n| destination.join(n).to_string_lossy().to_string())
            .collect();
        expected.sort();
        assert_eq!(
            found, expected,
            "each note must appear once, at the folder's new location — not lost with the \
             old path, and not duplicated across both"
        );
        std::fs::remove_dir_all(vault).unwrap();
    }

    /// A folder event contributes the notes inside it, and the same notes can arrive as
    /// their own events in the same batch. Both reaching one flush must still leave one
    /// document per note.
    #[test]
    fn a_note_reaching_one_batch_twice_is_indexed_once() {
        let (vault, index) = indexed_vault("duplicate-upsert");
        let notebook = vault.join("Projects").join("Launch");
        std::fs::create_dir_all(&notebook).unwrap();
        let note_path = note(&notebook, "One.md", "zylophonic once");

        apply(
            &index,
            &vault,
            vec![notebook.clone(), note_path.clone(), note_path.clone()],
        )
        .unwrap();

        assert_eq!(
            hits(&index, "zylophonic"),
            vec![note_path.to_string_lossy()],
            "the note must be indexed once, not once per event that mentioned it"
        );
        std::fs::remove_dir_all(vault).unwrap();
    }

    /// Several folders removed in one burst are resolved together, not one scan each.
    #[test]
    fn several_folders_removed_at_once_are_all_swept() {
        let (vault, index) = indexed_vault("many-folders");
        let mut removed = Vec::new();
        for name in ["Alpha", "Beta", "Gamma"] {
            let notebook = vault.join("Projects").join(name);
            std::fs::create_dir_all(&notebook).unwrap();
            note(&notebook, "Note.md", "zylophonic inside");
            removed.push(notebook);
        }
        let keeper = note(&vault.join("Projects"), "Keep.md", "zylophonic keeper");
        let mut everything: Vec<PathBuf> = removed.iter().map(|dir| dir.join("Note.md")).collect();
        everything.push(keeper.clone());
        apply(&index, &vault, everything).unwrap();
        assert_eq!(hits(&index, "zylophonic").len(), 4);

        for notebook in &removed {
            std::fs::remove_dir_all(notebook).unwrap();
        }
        apply(&index, &vault, removed).unwrap();

        assert_eq!(
            hits(&index, "zylophonic"),
            vec![keeper.to_string_lossy()],
            "every removed folder should be swept in the one pass"
        );
        std::fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn a_burst_of_changes_collapses_into_one_batch() {
        let (vault, index) = indexed_vault("burst");
        let projects = vault.join("Projects");
        let mut pending = HashMap::new();
        let mut expected = Vec::new();
        let now = Instant::now();
        for i in 0..50 {
            let path = note(&projects, &format!("Burst{i}.md"), "zylophonic burst");
            expected.push(path.to_string_lossy().to_string());
            // The same path touched repeatedly, as an editor writing in chunks would.
            for _ in 0..5 {
                pending.insert(path.clone(), touched_at(&path, now, SETTLE * 2));
            }
        }
        assert_eq!(pending.len(), 50, "repeat touches must coalesce per path");

        let settled = take_settled(&mut pending, now);
        assert_eq!(settled.len(), 50);
        apply(&index, &vault, settled).unwrap();

        let mut found = hits(&index, "zylophonic");
        found.sort();
        expected.sort();
        assert_eq!(
            found, expected,
            "every note in the burst is indexed exactly once"
        );
        std::fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn a_quiet_path_settles_and_a_fresh_one_waits() {
        let dir = scratch("settle");
        let quiet = note(&dir, "Quiet.md", "done");
        let fresh = note(&dir, "Fresh.md", "still going");
        let mut pending = HashMap::new();
        let now = Instant::now();
        pending.insert(quiet.clone(), touched_at(&quiet, now, SETTLE * 2));
        pending.insert(fresh.clone(), touched_at(&fresh, now, Duration::ZERO));

        let settled = take_settled(&mut pending, now);

        assert_eq!(settled, vec![quiet]);
        assert!(
            pending.contains_key(&fresh),
            "a fresh path must be held back"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The half-written case: quiet long enough, but the bytes moved since we last looked.
    #[test]
    fn a_path_still_changing_is_held_back_for_another_window() {
        let dir = scratch("half-written");
        let path = note(&dir, "Growing.md", "first chunk");
        let mut pending = HashMap::new();
        let now = Instant::now();
        pending.insert(path.clone(), touched_at(&path, now, SETTLE * 2));

        std::fs::write(&path, "first chunk and rather more of it").unwrap();
        let settled = take_settled(&mut pending, now);

        assert!(
            settled.is_empty(),
            "a file still growing must not be indexed"
        );
        assert!(pending.contains_key(&path), "it must stay queued");

        // Once it stops moving, the next window lets it through.
        let refreshed = pending.get_mut(&path).unwrap();
        refreshed.at = now - SETTLE * 2;
        assert_eq!(take_settled(&mut pending, now), vec![path]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_vanished_path_settles_so_it_can_be_removed_from_the_index() {
        let dir = scratch("vanished");
        let path = dir.join("Gone.md");
        let mut pending = HashMap::new();
        let now = Instant::now();
        // Never existed on disk, so its fingerprint is None and stays None.
        pending.insert(path.clone(), touched_at(&path, now, SETTLE * 2));

        assert_eq!(take_settled(&mut pending, now), vec![path]);
        assert!(pending.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
