//! Reading many new notes after a vault opens, instead of while it opens.
//!
//! Opening a vault needs every note read once: to file it under its category and to index
//! it. Where an antivirus checks each new file, that is about 2 ms a note however many
//! threads read, so a vault that gained 10,000 notes took over 20 seconds to open. Those
//! notes are listed by name at open and read here, in the background.
//!
//! These rules keep the result the same as reading them at open:
//!
//! **A note is filed before it is indexed**, so the index never records a path the note is
//! about to move away from. Each move holds the note lock on its own, so saves fit between.
//!
//! **An older read never replaces a newer entry.** [`SearchIndex::put`] checks the file again
//! under the writer lock.
//!
//! **A note is filed even if it is already indexed.** The watcher may index one first, so what
//! is left to file is tracked apart from what is left to index.
//!
//! **The pass ends only when the vault has no note it has not tried.** Notes added, moved, or
//! deleted meanwhile are found by comparing again. A pass that is cut short loses nothing:
//! what it did not index is still missing from the index, so the next open continues.

use super::{batches, is_gone, Changes, SearchIndex, StaleNote};
use crate::state::AppState;
use crate::types::FileEvent;
use crate::vault::para;
use crate::vault::relocation;
use crate::vault::repair::{RepairIssue, RepairStage};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::watch;

/// Up to this many new notes are read while the vault opens, which takes under half a second
/// even with an antivirus checking each file, and spares the user a list that fills in later.
const READ_AT_OPEN: usize = 200;

/// Reading more files at once gains nothing against an antivirus, and leaves the shared
/// thread pool free for the note list.
const READERS: usize = 4;

/// How long indexed notes may wait before they become findable. The pass reads nothing during
/// a commit, which takes about 0.1 s: committing every 2 s made search over 10,000 new notes
/// complete 0.7 s later on Windows.
const COMMIT_EVERY: Duration = Duration::from_secs(10);

/// Another program, such as an antivirus or an editor, can hold a new note for a moment, so
/// the notes that could not be read get this many more tries before they are reported.
const RETRIES: usize = 3;
const RETRY_AFTER: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Progress {
    pub done: usize,
    pub total: usize,
}

/// What the pass and the commands that ask about it share.
#[derive(Default)]
struct Shared {
    /// New or changed notes nothing has read yet.
    unread: Mutex<HashSet<PathBuf>>,
    /// Notes opened since the vault opened. The pass leaves them where they are, because
    /// moving a note out from under the editor would fail its next save; the next open files
    /// them instead.
    opened: Mutex<BTreeSet<NoteKey>>,
    cancelled: AtomicBool,
}

/// The background pass of the open vault.
pub struct CatchUp {
    vault_path: String,
    shared: Arc<Shared>,
    /// Closed when the pass ends, however it ends.
    progress: watch::Receiver<Progress>,
    worker: std::thread::JoinHandle<()>,
}

/// The notes to leave for the background, or `None` when there are few enough to read now.
pub struct Backlog(Changes);

impl Backlog {
    pub fn of(search: &SearchIndex, vault_path: &str) -> Option<Self> {
        match search.changes(vault_path) {
            Ok(changes) if changes.upserts.len() > READ_AT_OPEN => Some(Self(changes)),
            Ok(_) => None,
            Err(error) => {
                // The ordinary reconcile meets the same error and falls back to a rebuild.
                log::warn!("Could not compare the search index with the vault: {error}");
                None
            }
        }
    }

    pub fn paths(&self) -> HashSet<PathBuf> {
        self.0
            .upserts
            .iter()
            .map(|note| PathBuf::from(&note.path))
            .collect()
    }
}

impl CatchUp {
    /// Start reading `backlog`. `file_notes` is false while an interrupted notebook move
    /// needs repair, when no note may be moved. `then` runs after the pass, unless the vault
    /// was switched first.
    pub fn start(
        app: AppHandle,
        vault_path: String,
        search: Arc<SearchIndex>,
        backlog: Backlog,
        file_notes: bool,
        then: impl FnOnce() + Send + 'static,
    ) -> Self {
        Self::spawn(vault_path, search, backlog, file_notes, move |pass| {
            let state = app.state::<AppState>();
            let vault_path = pass.vault_path.clone();
            let ended = pass.run_to_end(&state.note_mutation, |outcome, issues| {
                crate::commands::record_catch_up_outcome(&state, &vault_path, outcome, issues)
            });
            if ended {
                // The watcher kept quiet meanwhile, so every window rereads what it shows.
                let changed = FileEvent {
                    event_type: "modify".to_string(),
                    path: vault_path,
                };
                let _ = app.emit(crate::events::FILE_CHANGED, &changed);
                std::thread::spawn(then);
            }
        })
    }

    fn spawn(
        vault_path: String,
        search: Arc<SearchIndex>,
        backlog: Backlog,
        file_notes: bool,
        work: impl FnOnce(Pass) + Send + 'static,
    ) -> Self {
        let shared = Arc::new(Shared {
            unread: Mutex::new(backlog.paths()),
            ..Default::default()
        });
        let (progress, receiver) = watch::channel(Progress {
            done: 0,
            total: backlog.0.upserts.len(),
        });
        let rebuilds = search.rebuilds.load(Ordering::SeqCst);
        let pass = Pass {
            tries: HashMap::new(),
            rebuilds,
            vault_path: vault_path.clone(),
            search,
            shared: shared.clone(),
            progress,
            to_file: if file_notes {
                let notes = backlog.0.upserts.iter();
                notes.map(|note| (note.path.clone(), note.len)).collect()
            } else {
                HashMap::new()
            },
            backlog: Some(backlog.0),
            issues: HashMap::new(),
            #[cfg(test)]
            before_comparing: None,
            #[cfg(test)]
            before_moving: None,
        };
        Self {
            vault_path,
            shared,
            progress: receiver,
            worker: std::thread::spawn(move || work(pass)),
        }
    }

    /// How far the pass is, or `None` once search covers the whole vault.
    pub fn progress(&self) -> Option<Progress> {
        self.progress
            .has_changed()
            .is_ok()
            .then(|| *self.progress.borrow())
    }

    /// New or changed notes nothing has read yet.
    pub fn unread(&self) -> HashSet<PathBuf> {
        lock(&self.shared.unread).clone()
    }

    /// Record that the app is about to read `path` for the user.
    /// After an error the note must not be opened, as the pass could still move it.
    ///
    /// The app may know the note by another spelling than the pass, which goes by how the vault
    /// lists it: Windows still opens `note.md` after another program renamed it to `Note.md`.
    pub fn note_opened(&self, path: &Path) -> Result<(), String> {
        let root = Path::new(&self.vault_path);
        let real_root = crate::vault::path::canonicalize(root, "vault path")?;
        let real = crate::vault::path::canonicalize(path, "note path")?;
        // The pass moves nothing that is really outside the vault.
        if let Ok(inside) = real.strip_prefix(real_root) {
            let listed = root.join(inside);
            lock(&self.shared.opened).insert(NoteKey::new(&listed));
            lock(&self.shared.unread).remove(&listed);
        }
        Ok(())
    }

    pub fn waiter(&self) -> Waiter {
        Waiter {
            shared: self.shared.clone(),
            progress: self.progress.clone(),
        }
    }

    /// End the pass without waiting for more than the move it is in. Once this returns it moves
    /// no note.
    ///
    /// Never takes the note lock: the caller holds the lock on the running pass, which others
    /// take after the note lock.
    pub fn end_moves(&self) {
        self.shared.cancelled.store(true, Ordering::SeqCst);
        drop(lock(&self.shared.opened));
    }

    /// End the pass and wait until it has released its index, so the same vault can be opened
    /// again: only one writer may hold an index. The wait is a batch and a commit, or a pause
    /// between retries and one more comparison of the vault with its index.
    /// Safe to call with the note lock held, which the pass never waits for once cancelled.
    pub fn stop(self) {
        self.shared.cancelled.store(true, Ordering::SeqCst);
        if self.worker.join().is_err() {
            log::error!("The background indexing pass ended unexpectedly");
        }
    }
}

/// The path of a note, equal to that of the same note renamed only in case while the pass runs.
#[cfg(not(windows))]
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct NoteKey(PathBuf);

#[cfg(not(windows))]
impl NoteKey {
    fn new(path: &Path) -> Self {
        Self(path.to_path_buf())
    }
}

/// The path of a note, equal to that of the same note renamed only in case while the pass runs.
/// Windows compares them itself, as Rust folds the case of some letters differently.
#[cfg(windows)]
struct NoteKey(Vec<u16>);

#[cfg(windows)]
impl NoteKey {
    fn new(path: &Path) -> Self {
        use std::os::windows::ffi::OsStrExt;
        let path: PathBuf = path.components().collect();
        Self(path.as_os_str().encode_wide().collect())
    }
}

#[cfg(windows)]
impl Ord for NoteKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use windows::Win32::Globalization::{CompareStringOrdinal, CSTR_EQUAL};
        // 1, 2 and 3 are less, equal and greater.
        let order = unsafe { CompareStringOrdinal(&self.0, &other.0, true) };
        order.0.cmp(&CSTR_EQUAL.0)
    }
}

#[cfg(windows)]
impl PartialOrd for NoteKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(windows)]
impl PartialEq for NoteKey {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

#[cfg(windows)]
impl Eq for NoteKey {}

/// Waits for a pass to end without holding on to it.
pub struct Waiter {
    shared: Arc<Shared>,
    progress: watch::Receiver<Progress>,
}

impl Waiter {
    pub async fn wait(mut self) -> Result<(), String> {
        while self.progress.changed().await.is_ok() {}
        self.still_open()
    }

    pub fn wait_blocking(self) -> Result<(), String> {
        while self.progress.has_changed().is_ok() {
            std::thread::sleep(Duration::from_millis(50));
        }
        self.still_open()
    }

    /// The caller waited on behalf of one vault, so it must not go on in another.
    fn still_open(&self) -> Result<(), String> {
        if self.shared.cancelled.load(Ordering::SeqCst) {
            return Err("Another vault was opened before this could start".to_string());
        }
        Ok(())
    }
}

struct Pass {
    vault_path: String,
    search: Arc<SearchIndex>,
    shared: Arc<Shared>,
    progress: watch::Sender<Progress>,
    /// What the opening vault found, for the first round.
    backlog: Option<Changes>,
    /// Notes, with their size, that are not yet known to be where their category calls for.
    to_file: HashMap<String, u64>,
    /// How often each note was read.
    tries: HashMap<String, usize>,
    /// [`SearchIndex::rebuilds`] when `tries` was last valid.
    rebuilds: usize,
    /// What went wrong filing a note of `to_file`, by its path.
    issues: HashMap<String, RepairIssue>,
    /// Run before the vault is compared again and before each move, so that a test acts at a
    /// known point of the pass and not after a delay.
    #[cfg(test)]
    before_comparing: Option<Box<dyn Fn() + Send>>,
    #[cfg(test)]
    before_moving: Option<Box<dyn Fn() + Send>>,
}

/// The vault was switched, so the pass has nothing left to do.
struct Cancelled;

impl Pass {
    /// Run, then hand the outcome to `record` with the note lock held. False when the vault was
    /// switched first, and nothing was recorded.
    fn run_to_end(
        mut self,
        note_mutation: &Mutex<()>,
        record: impl FnOnce(Result<Vec<String>, String>, Vec<RepairIssue>),
    ) -> bool {
        let started = Instant::now();
        let (outcome, _mutation) = loop {
            // A panic would otherwise end the pass looking finished.
            let outcome =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.run(note_mutation)))
                    .unwrap_or_else(|_| Err("indexing stopped unexpectedly".to_string()));
            // An opening vault holds the note lock, so with it held and the pass not cancelled
            // this is still the open vault.
            let Ok(mutation) = self.lock_notes(note_mutation) else {
                return false;
            };
            if outcome.is_err() || self.rebuilds == self.search.rebuilds.load(Ordering::SeqCst) {
                break (outcome, mutation);
            }
        };
        // Notes deleted or moved before their turn, and all the rest after a failure: from here
        // on every note is read when it is listed.
        lock(&self.shared.unread).clear();
        match &outcome {
            Ok(left_out) => log::info!(
                "Read the vault's new notes in {:?}, all but {}",
                started.elapsed(),
                left_out.len()
            ),
            Err(error) => log::error!("Could not index the vault's new notes: {error}"),
        }
        record(
            outcome,
            self.issues.drain().map(|(_, issue)| issue).collect(),
        );
        // Ended before the note lock is free, so whoever takes it next no longer counts on
        // this pass to compare the vault again.
        drop(self);
        true
    }

    /// Index until the vault holds no note this pass has not tried, or it is cancelled.
    /// Returns the paths whose entry still differs from the vault.
    ///
    /// Every round drops an entry or uses up one of a note's few tries, so this always ends.
    fn run(&mut self, note_mutation: &Mutex<()>) -> Result<Vec<String>, String> {
        let readers = rayon::ThreadPoolBuilder::new()
            .num_threads(READERS)
            .build()
            .map_err(|error| error.to_string())?;
        loop {
            let rebuilds = self.search.rebuilds.load(Ordering::SeqCst);
            if rebuilds != self.rebuilds {
                self.rebuilds = rebuilds;
                self.tries.clear();
            }
            let Changes { removals, upserts } = match self.backlog.take() {
                Some(backlog) => backlog,
                None => self.changes()?,
            };
            let kept = self.search.stage(&self.vault_path, &removals, Vec::new())?;
            let dropped = removals.len() > kept.len();
            let mut different = upserts;
            different.extend(kept.into_iter().map(|path| StaleNote { path, len: 0 }));
            // A note tried before and still different could not be read, or was edited since.
            // The watcher holds such edits back, so they are read again here before search
            // counts as complete. Tries are counted for each note, as someone may be writing
            // in several.
            let to_file = self.to_file.iter().map(|(path, len)| StaleNote {
                path: path.clone(),
                len: *len,
            });
            let mut left: Vec<StaleNote> = different.iter().cloned().chain(to_file).collect();
            let untried = |note: &StaleNote| !self.tries.contains_key(&note.path);
            if left.iter().any(untried) {
                left.retain(untried);
            } else {
                left.retain(|note| self.tries[&note.path] <= RETRIES);
                if left.is_empty() && !dropped {
                    return Ok(different.into_iter().map(|note| note.path).collect());
                }
                if !left.is_empty() {
                    std::thread::sleep(RETRY_AFTER);
                }
            }
            let mut listed = HashSet::new();
            left.retain(|note| listed.insert(note.path.clone()));
            for note in &left {
                *self.tries.entry(note.path.clone()).or_default() += 1;
            }
            let mut committed = Instant::now();
            for batch in batches(&left) {
                if self.index(&readers, batch, note_mutation)?.is_err() {
                    break;
                }
                if committed.elapsed() >= COMMIT_EVERY {
                    self.search.commit()?;
                    committed = Instant::now();
                }
            }
            self.search.commit()?;
            if self.cancelled() {
                return Ok(Vec::new());
            }
        }
    }

    /// On Windows a folder being deleted refuses to be listed for a moment, so one failed
    /// comparison is not yet an error.
    fn changes(&self) -> Result<Changes, String> {
        #[cfg(test)]
        if let Some(change) = &self.before_comparing {
            change();
        }
        const ATTEMPTS: usize = 5;
        for _ in 1..ATTEMPTS {
            match self.search.changes(&self.vault_path) {
                Ok(changes) => return Ok(changes),
                Err(error) => log::warn!("Comparing the search index again: {error}"),
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        self.search.changes(&self.vault_path)
    }

    fn index(
        &mut self,
        readers: &rayon::ThreadPool,
        batch: &[StaleNote],
        note_mutation: &Mutex<()>,
    ) -> Result<Result<(), Cancelled>, String> {
        if self.cancelled() {
            return Ok(Err(Cancelled));
        }
        let (mut notes, unreadable) = readers.install(|| self.search.read_batch(batch));
        let mut misfiled = Vec::new();
        notes.retain(|note| {
            let to_file = self.to_file.contains_key(&note.path);
            let path = Path::new(&note.path);
            if to_file && para::is_misfiled(&self.vault_path, path, note.category) {
                misfiled.push(note.path.clone());
                return false;
            }
            if to_file {
                self.settle_filing(&note.path, Ok(()));
            }
            true
        });
        for note in unreadable {
            if self.to_file.contains_key(&note.path) {
                let gone = is_gone(&note.path);
                self.settle_filing(&note.path, if gone { Ok(()) } else { Err(note.error) });
            }
        }
        for (moves, path) in misfiled.into_iter().enumerate() {
            match self.file(&path, note_mutation) {
                // The pause lets a save waiting for the note lock take it between two moves.
                Ok(true) if moves % 10 == 0 => std::thread::sleep(Duration::from_millis(1)),
                Ok(true) => {}
                // Left where it is, so index it there.
                Ok(false) => notes.extend(self.search.read(&path).ok()),
                Err(Cancelled) => return Ok(Err(Cancelled)),
            }
        }

        // The next comparison finds the notes left out here again.
        self.search.stage(&self.vault_path, &[], notes)?;
        let mut unread = lock(&self.shared.unread);
        for note in batch {
            unread.remove(Path::new(&note.path));
        }
        drop(unread);
        self.progress.send_modify(|progress| {
            progress.done = progress.total.min(progress.done + batch.len());
        });
        Ok(Ok(()))
    }

    /// Move a note to the folder its category calls for. False when it stays where it is; a
    /// moved note is indexed at its new path by the next comparison.
    fn file(&mut self, path: &str, note_mutation: &Mutex<()>) -> Result<bool, Cancelled> {
        #[cfg(test)]
        if let Some(wait) = &self.before_moving {
            wait();
        }
        let shared = self.shared.clone();
        let _mutation = self.lock_notes(note_mutation)?;
        // Held across the move, so a note cannot be opened between the check and the move, and
        // `end_moves` waits for it.
        let opened = lock(&shared.opened);
        if self.cancelled() {
            return Err(Cancelled);
        }
        let outcome = if opened.contains(&NoteKey::new(Path::new(path))) {
            Ok(())
        } else {
            para::refile_note(&self.vault_path, Path::new(path))
        };
        self.settle_move(path, outcome);
        Ok(is_gone(path))
    }

    /// A move that failed after the note left its place, or that left a copy, is not tried
    /// again, and stays reported: the user has to know where the copy is.
    fn settle_move(&mut self, path: &str, outcome: Result<(), String>) {
        let unfinished = outcome
            .as_ref()
            .is_err_and(|error| relocation::left_a_copy(error) || is_gone(path));
        self.settle_filing(path, outcome);
        if unfinished {
            self.to_file.remove(path);
        }
    }

    /// A note that could not be filed stays in `to_file`, so a later round tries it again.
    fn settle_filing(&mut self, path: &str, outcome: Result<(), String>) {
        if let Err(error) = outcome {
            let issue = filing_issue(&self.vault_path, path, &error);
            self.issues.insert(path.to_string(), issue);
        } else {
            self.to_file.remove(path);
            self.issues.remove(path);
        }
    }

    fn cancelled(&self) -> bool {
        self.shared.cancelled.load(Ordering::SeqCst)
    }

    /// Take the note lock, giving up once cancelled: whoever cancels may hold it and be
    /// waiting for this thread.
    fn lock_notes<'a>(
        &self,
        note_mutation: &'a Mutex<()>,
    ) -> Result<MutexGuard<'a, ()>, Cancelled> {
        loop {
            if self.cancelled() {
                return Err(Cancelled);
            }
            match note_mutation.try_lock() {
                Ok(guard) => return Ok(guard),
                Err(TryLockError::Poisoned(poisoned)) => return Ok(poisoned.into_inner()),
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
    }
}

/// The issue opening a vault records for a note it could not file.
fn filing_issue(vault_path: &str, path: &str, error: &str) -> RepairIssue {
    let relative = Path::new(path)
        .strip_prefix(vault_path)
        .unwrap_or(Path::new(path));
    let relative = crate::vault::path::to_portable_string(relative);
    RepairIssue {
        key: format!("reconciliation:{relative}"),
        stage: RepairStage::Reconciliation,
        message: error.to_string(),
        paths: vec![relative],
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn vault(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("catch-up-{label}-{}", uuid::Uuid::new_v4()));
        for folder in ["Projects", "Areas", "Resources", "Archives", ".helixnotes"] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        root
    }

    fn write(path: &Path, category: Option<&str>, body: &str) {
        let category = category.map_or(String::new(), |name| format!("category: {name}\n"));
        std::fs::write(path, format!("---\ntitle: \"t\"\n{category}---\n{body}\n")).unwrap();
    }

    fn open(root: &Path) -> Arc<SearchIndex> {
        Arc::new(SearchIndex::new(root.to_str().unwrap()).unwrap())
    }

    fn backlog(search: &SearchIndex, root: &Path) -> Backlog {
        Backlog(search.changes(root.to_str().unwrap()).unwrap())
    }

    fn hits(search: &SearchIndex, query: &str) -> Vec<String> {
        let found = search.search(query, 5_000).unwrap();
        found.into_iter().map(|hit| hit.path).collect()
    }

    fn close(root: PathBuf, search: Arc<SearchIndex>) {
        drop(search);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Run a pass over everything not indexed yet, with `during` called on the running pass.
    fn run(
        root: &Path,
        search: &Arc<SearchIndex>,
        notes: &Arc<Mutex<()>>,
        file_notes: bool,
        during: impl FnOnce(&CatchUp),
    ) -> (Result<Vec<String>, String>, Vec<RepairIssue>) {
        let (begin, begun) = mpsc::channel::<()>();
        let (send, outcome) = mpsc::channel();
        let notes = notes.clone();
        let pass = CatchUp::spawn(
            root.to_str().unwrap().to_string(),
            search.clone(),
            backlog(search, root),
            file_notes,
            move |pass| {
                let _ = begun.recv();
                pass.run_to_end(&notes, |result, issues| {
                    send.send((result, issues)).unwrap()
                });
            },
        );
        during(&pass);
        begin.send(()).unwrap();
        let ended = outcome.recv().unwrap();
        while pass.progress().is_some() {
            std::thread::yield_now();
        }
        assert!(pass.unread().is_empty());
        ended
    }

    /// Run a pass, with `change` called each time before it compares the vault again.
    fn run_changing(
        root: &Path,
        search: &Arc<SearchIndex>,
        change: impl Fn() + Send + 'static,
    ) -> (Result<Vec<String>, String>, Vec<RepairIssue>) {
        let (send, outcome) = mpsc::channel();
        let pass = CatchUp::spawn(
            root.to_str().unwrap().to_string(),
            search.clone(),
            backlog(search, root),
            true,
            move |mut pass| {
                pass.before_comparing = Some(Box::new(change));
                pass.run_to_end(&Mutex::new(()), |result, issues| {
                    send.send((result, issues)).unwrap()
                });
            },
        );
        let ended = outcome.recv().unwrap();
        pass.stop();
        ended
    }

    /// Makes a pass wait before move `at` until the sender is dropped, so that it has notes left
    /// to move however late the test gets there.
    fn hold_before_move(at: usize) -> (mpsc::Sender<()>, Box<dyn Fn() + Send>) {
        let (release, released) = mpsc::channel::<()>();
        let moves = std::cell::Cell::new(0);
        let wait = move || {
            moves.set(moves.get() + 1);
            if moves.get() == at {
                let _ = released.recv();
            }
        };
        (release, Box::new(wait))
    }

    #[test]
    fn no_note_moves_once_the_app_may_quit() {
        for note_lock_taken in [false, true] {
            let root = vault("quit");
            for index in 0..400 {
                let note = root.join("Areas").join(format!("{index}.md"));
                write(&note, Some("Projects"), "x");
            }
            let names = |folder: &str| -> HashSet<_> {
                let entries = std::fs::read_dir(root.join(folder)).unwrap();
                entries.map(|entry| entry.unwrap().file_name()).collect()
            };
            let search = open(&root);
            let notes = Arc::new(Mutex::new(()));
            let held = notes.clone();
            let (release, wait) = hold_before_move(200);
            let pass = CatchUp::spawn(
                root.to_str().unwrap().to_string(),
                search.clone(),
                backlog(&search, &root),
                true,
                move |mut pass| {
                    pass.before_moving = Some(wait);
                    assert!(!pass.run_to_end(&held, |_, _| ()));
                },
            );
            while names("Projects").len() < 20 {
                std::thread::yield_now();
            }
            // A quit must not wait for whoever holds the note lock.
            let _busy = note_lock_taken.then(|| notes.lock().unwrap());
            pass.end_moves();
            let (left, moved) = (names("Areas"), names("Projects"));
            assert!(!left.is_empty(), "the pass must still have notes to move");
            assert!(left.is_disjoint(&moved));
            assert_eq!(left.len() + moved.len(), 400);
            drop(release);
            // It must end without being stopped as well.
            while pass.progress().is_some() {
                std::thread::yield_now();
            }
            pass.stop();
            assert_eq!((names("Areas"), names("Projects")), (left, moved));
            close(root, search);
        }
    }

    #[test]
    fn a_vault_with_few_new_notes_is_read_while_it_opens() {
        let root = vault("threshold");
        for index in 0..READ_AT_OPEN {
            write(
                &root.join("Areas").join(format!("{index}.md")),
                Some("Areas"),
                "x",
            );
        }
        let search = open(&root);
        let path = root.to_str().unwrap();
        assert!(Backlog::of(&search, path).is_none());
        write(&root.join("Areas").join("one more.md"), Some("Areas"), "x");
        assert_eq!(
            Backlog::of(&search, path).unwrap().paths().len(),
            READ_AT_OPEN + 1
        );
        close(root, search);
    }

    #[test]
    fn new_notes_are_filed_before_they_are_indexed() {
        let root = vault("filing");
        write(
            &root.join("Areas").join("right.md"),
            Some("Areas"),
            "marmalade",
        );
        write(
            &root.join("Areas").join("wrong.md"),
            Some("Projects"),
            "marmalade",
        );
        write(&root.join("Areas").join("none.md"), None, "marmalade");
        let search = open(&root);

        let (result, issues) = run(&root, &search, &Default::default(), true, |_| {});

        assert_eq!((result, issues.len()), (Ok(Vec::new()), 0));
        assert!(root
            .join(".helixnotes")
            .join("unfiled")
            .join("none.md")
            .is_file());
        let mut found = hits(&search, "marmalade");
        found.sort();
        let expected = [("Areas", "right.md"), ("Projects", "wrong.md")];
        assert_eq!(
            found,
            expected.map(|(folder, name)| {
                let path = root.join(folder).join(name);
                path.to_str().unwrap().to_string()
            })
        );
        close(root, search);
    }

    #[test]
    fn a_note_the_user_opened_is_indexed_where_it_is() {
        let root = vault("opened");
        let note = root.join("Areas").join("wrong.md");
        write(&note, Some("Projects"), "marmalade");
        let search = open(&root);

        let (result, _) = run(&root, &search, &Default::default(), true, |pass| {
            assert!(pass.unread().contains(&note));
            pass.note_opened(&note).unwrap();
            assert!(pass.unread().is_empty());
        });

        assert_eq!(result, Ok(Vec::new()));
        assert_eq!(hits(&search, "marmalade"), [note.to_str().unwrap()]);
        close(root, search);
    }

    #[test]
    fn a_note_opened_by_another_spelling_of_its_path_stays_where_it_is() {
        let root = vault("spelling");
        let note = root.join("Areas").join("Wrong.md");
        write(&note, Some("Projects"), "marmalade");
        let search = open(&root);
        let spelling = if cfg!(windows) {
            root.join("areas").join("wrong.md")
        } else {
            root.join("Areas").join("..").join("Areas").join("Wrong.md")
        };
        assert!(spelling.is_file() && spelling != note);

        let (result, _) = run(&root, &search, &Default::default(), true, |pass| {
            pass.note_opened(&spelling).unwrap();
            assert!(pass.unread().is_empty());
        });

        assert_eq!(result, Ok(Vec::new()));
        assert_eq!(hits(&search, "marmalade"), [note.to_str().unwrap()]);
        close(root, search);
    }

    #[cfg(windows)]
    #[test]
    fn an_open_note_stays_where_it_is_after_a_rename_in_case_only() {
        let root = vault("renamed");
        // Rust lowercases a sigma that ends a word to another letter, which Windows does not.
        let note = root.join("Areas").join("ΟΔΟΣ Wrong.md");
        let renamed = root.join("Areas").join("οδοσ WRONG.md");
        write(&note, Some("Projects"), "marmalade");
        let search = open(&root);

        let (result, _) = run(&root, &search, &Default::default(), true, |pass| {
            std::fs::rename(&note, &renamed).unwrap();
            pass.note_opened(&renamed).unwrap();
        });

        assert_eq!(result, Ok(Vec::new()));
        assert_eq!(hits(&search, "marmalade"), [renamed.to_str().unwrap()]);
        close(root, search);
    }

    #[test]
    fn a_note_the_pass_cannot_be_told_about_is_not_opened() {
        let root = vault("untold");
        let note = root.join("Areas").join("note.md");
        write(&note, Some("Areas"), "marmalade");
        let search = open(&root);
        run(&root, &search, &Default::default(), true, |pass| {
            assert!(pass.note_opened(&note.with_file_name("gone.md")).is_err());
            pass.note_opened(&note).unwrap();
        })
        .0
        .unwrap();
        close(root, search);
    }

    #[test]
    fn no_note_moves_while_a_notebook_move_needs_repair() {
        let root = vault("blocked");
        write(&root.join("Areas").join("none.md"), None, "marmalade");
        let search = open(&root);
        run(&root, &search, &Default::default(), false, |_| {})
            .0
            .unwrap();
        assert_eq!(hits(&search, "marmalade").len(), 1);
        assert!(root.join("Areas").join("none.md").is_file());
        close(root, search);
    }

    #[test]
    fn an_unreadable_note_is_reported_and_leaves_the_rest_searchable() {
        let root = vault("unreadable");
        std::fs::write(root.join("Areas").join("bad.md"), b"\xff\xfe").unwrap();
        write(
            &root.join("Areas").join("good.md"),
            Some("Areas"),
            "marmalade",
        );
        let search = open(&root);
        let (result, issues) = run(&root, &search, &Default::default(), true, |_| {});
        let bad = root
            .join("Areas")
            .join("bad.md")
            .to_str()
            .unwrap()
            .to_string();
        assert_eq!(result, Ok(vec![bad]));
        assert_eq!(hits(&search, "marmalade").len(), 1);
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].key, "reconciliation:Areas/bad.md");
        close(root, search);
    }

    #[test]
    fn a_note_that_is_briefly_unreadable_is_filed_and_indexed_after_all() {
        let root = vault("briefly");
        let note = root.join("Areas").join("busy.md");
        std::fs::write(&note, b"\xff\xfe").unwrap();
        let search = open(&root);
        let (result, issues) = run_changing(&root, &search, move || {
            if std::fs::read(&note).is_ok_and(|bytes| bytes == b"\xff\xfe") {
                write(&note, Some("Projects"), "marmalade");
            }
        });
        assert_eq!((result, issues.len()), (Ok(Vec::new()), 0));
        let filed = root.join("Projects").join("busy.md");
        assert_eq!(hits(&search, "marmalade"), [filed.to_str().unwrap()]);
        close(root, search);
    }

    #[test]
    fn a_restore_during_the_pass_is_refused_before_it_replaces_anything() {
        let root = vault("restore");
        write(
            &root.join("Areas").join("new.md"),
            Some("Areas"),
            "marmalade",
        );
        let search = open(&root);
        let (end, ended) = mpsc::channel::<()>();
        let state = crate::state::AppState::new(crate::types::AppConfig {
            active_vault: Some(root.to_str().unwrap().to_string()),
            ..Default::default()
        });
        let restore = || {
            let mut ran = false;
            crate::commands::restore_and_reconcile(&state, root.to_str().unwrap(), || {
                ran = true;
                Err("stopped here".into())
            });
            ran
        };
        std::thread::scope(|scope| {
            let opening = state.note_mutation.lock().unwrap();
            let waiting = scope.spawn(restore);
            std::thread::sleep(Duration::from_millis(50));
            *state.catch_up.lock().unwrap() = Some(CatchUp::spawn(
                root.to_str().unwrap().to_string(),
                search.clone(),
                backlog(&search, &root),
                true,
                move |_pass| ended.recv().unwrap_or_default(),
            ));
            drop(opening);
            assert!(!waiting.join().unwrap(), "a vault opened first");
        });
        assert!(!restore());
        drop(end);
        while crate::commands::catching_up(&state) {
            std::thread::yield_now();
        }
        assert!(restore());
        drop(state);
        close(root, search);
    }

    /// The watcher can index a file that is no note, and a link that leads nowhere is none either.
    #[test]
    fn the_pass_ends_and_drops_entries_the_vault_has_no_note_for() {
        let root = vault("no-note");
        let list = root.join("Areas").join("list.txt");
        let linked = root.join("Areas").join("linked.md");
        write(&list, None, "marmalade");
        write(&linked, Some("Areas"), "marmalade");
        let search = open(&root);
        search.index_note(list.to_str().unwrap()).unwrap();
        search.index_note(linked.to_str().unwrap()).unwrap();
        assert_eq!(hits(&search, "marmalade").len(), 2);
        std::fs::remove_file(&linked).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("linked.md", &linked).unwrap();
        let (result, issues) = run(&root, &search, &Default::default(), true, |_| {});
        assert_eq!((result, issues.len()), (Ok(Vec::new()), 0));
        assert!(hits(&search, "marmalade").is_empty());
        close(root, search);
    }

    /// Readable, but never the same twice: search must not count as complete with an old copy.
    #[test]
    fn a_note_edited_to_the_end_of_the_pass_is_reported() {
        use std::io::Write;
        let root = vault("edited");
        let note = root.join("Areas").join("log.md");
        write(&note, Some("Areas"), "marmalade");
        let search = open(&root);
        let edited = note.clone();
        let (result, _) = run_changing(&root, &search, move || {
            let mut log = std::fs::OpenOptions::new()
                .append(true)
                .open(&edited)
                .unwrap();
            log.write_all(b"x").unwrap();
        });
        assert_eq!(result, Ok(vec![note.to_str().unwrap().to_string()]));
        assert_eq!(hits(&search, "marmalade").len(), 1);
        close(root, search);
    }

    /// A folder in the way stops the move, not the reading, until it is taken away.
    #[test]
    fn a_note_that_could_not_be_moved_is_filed_by_a_retry_even_when_indexed() {
        let root = vault("blocked-move");
        let note = root.join("Areas").join("wrong.md");
        write(&note, Some("Projects"), "marmalade");
        std::fs::remove_dir(root.join("Projects")).unwrap();
        std::fs::write(root.join("Projects"), "in the way").unwrap();
        let search = open(&root);
        let (blocker, blocked) = (root.join("Projects"), note.clone());
        let (result, issues) = run_changing(&root, &search, move || {
            if blocker.is_file() {
                assert!(blocked.is_file());
                std::fs::remove_file(&blocker).unwrap();
                std::fs::create_dir(&blocker).unwrap();
            }
        });
        assert_eq!((result, issues.len()), (Ok(Vec::new()), 0));
        let filed = root.join("Projects").join("wrong.md");
        assert_eq!(hits(&search, "marmalade"), [filed.to_str().unwrap()]);
        close(root, search);
    }

    #[test]
    fn a_move_that_left_something_behind_is_reported_and_not_tried_again() {
        for source_is_gone in [false, true] {
            let root = vault("left-behind");
            let note = root.join("Areas").join("wrong.md");
            write(&note, Some("Projects"), "marmalade");
            let search = open(&root);
            let (send, outcome) = mpsc::channel();
            let moved = note.clone();
            let pass = CatchUp::spawn(
                root.to_str().unwrap().to_string(),
                search.clone(),
                backlog(&search, &root),
                true,
                move |mut pass| {
                    let error = if source_is_gone {
                        std::fs::remove_file(&moved).unwrap();
                        "Could not sync claimed source location"
                    } else {
                        "x; a recovery copy remains at y because cleanup failed: z"
                    };
                    pass.settle_move(moved.to_str().unwrap(), Err(error.to_string()));
                    pass.run_to_end(&Mutex::new(()), |result, issues| {
                        send.send((result, issues)).unwrap()
                    });
                },
            );
            let (result, issues) = outcome.recv().unwrap();
            pass.stop();
            assert_eq!((result, issues.len()), (Ok(Vec::new()), 1));
            assert_eq!(note.is_file(), !source_is_gone);
            assert_eq!(
                hits(&search, "marmalade").len(),
                usize::from(!source_is_gone)
            );
            close(root, search);
        }
    }

    #[test]
    fn a_note_the_watcher_indexed_first_is_still_filed() {
        let root = vault("watcher");
        let note = root.join("Areas").join("wrong.md");
        write(&note, Some("Projects"), "marmalade");
        let search = open(&root);
        let (result, _) = run(&root, &search, &Default::default(), true, |_| {
            search.index_note(note.to_str().unwrap()).unwrap();
        });
        assert_eq!(result, Ok(Vec::new()));
        let filed = root.join("Projects").join("wrong.md");
        assert_eq!(hits(&search, "marmalade"), [filed.to_str().unwrap()]);
        close(root, search);
    }

    /// The app saves, renames, and deletes notes, each under the note lock, while another
    /// program does the same without it and no watcher reports it.
    #[test]
    fn changes_made_during_the_pass_leave_the_index_matching_the_vault() {
        let root = vault("changes");
        let path = |index: usize| root.join("Areas").join(format!("{index}.md"));
        for index in 0..3_000 {
            write(&path(index), Some("Areas"), "original");
        }
        let search = open(&root);
        let notes = Arc::new(Mutex::new(()));

        let result = std::thread::scope(|scope| {
            for part in 0..3 {
                let (search, notes) = (&search, &notes);
                scope.spawn(move || {
                    for index in (part..3_000).step_by(60) {
                        let note = path(index);
                        let _notes = notes.lock().unwrap();
                        match part {
                            0 => {
                                write(&note, Some("Areas"), "edited by the app, once");
                                search.index_note(note.to_str().unwrap()).unwrap();
                            }
                            1 => {
                                std::fs::remove_file(&note).unwrap();
                                search.remove_note(note.to_str().unwrap()).unwrap();
                            }
                            _ => {
                                let renamed = note.with_file_name(format!("renamed {index}.md"));
                                std::fs::rename(&note, &renamed).unwrap();
                                let (old, new) =
                                    (note.to_str().unwrap(), renamed.to_str().unwrap());
                                search
                                    .apply_note_changes(&[old.into()], &[new.into()])
                                    .unwrap();
                            }
                        }
                    }
                });
            }
            scope.spawn(|| {
                for index in (10..3_000).step_by(60) {
                    std::fs::remove_file(path(index)).unwrap();
                    write(
                        &path(100_000 + index),
                        Some("Areas"),
                        "added outside the app",
                    );
                }
            });
            run(&root, &search, &notes, true, |_| {}).0
        });
        assert_eq!(result, Ok(Vec::new()));

        // What the outside program did after the last comparison is the watcher's to report.
        search.reconcile(root.to_str().unwrap()).unwrap();
        let mut indexed = hits(&search, "original");
        indexed.extend(hits(&search, "edited"));
        indexed.extend(hits(&search, "outside"));
        indexed.sort();
        let mut on_disk: Vec<String> = std::fs::read_dir(root.join("Areas"))
            .unwrap()
            .map(|entry| entry.unwrap().path().to_str().unwrap().to_string())
            .collect();
        on_disk.sort();
        assert_eq!(indexed.len(), on_disk.len());
        assert_eq!(indexed, on_disk);
        assert_eq!(hits(&search, "edited").len(), 50);
        close(root, search);
    }

    /// The watcher holds changes back while the pass runs, and search counts as complete once it
    /// ends, so nothing else would report this edit in time.
    #[test]
    fn a_note_edited_after_it_was_read_is_current_when_the_pass_ends() {
        let root = vault("edited");
        let note = root.join("Areas").join("a.md");
        write(&note, Some("Areas"), "marmalade");
        let search = open(&root);
        let notes = Mutex::new(());
        let (ended, outcome) = mpsc::channel();
        let edited = note.clone();
        let pass = CatchUp::spawn(
            root.to_str().unwrap().to_string(),
            search.clone(),
            backlog(&search, &root),
            true,
            move |mut pass| {
                pass.run(&notes).unwrap();
                write(&edited, Some("Areas"), "marmalade with lemon");
                pass.run_to_end(&notes, |result, _| ended.send(result).unwrap());
            },
        );
        assert_eq!(outcome.recv().unwrap(), Ok(Vec::new()));
        assert_eq!(hits(&search, "lemon").len(), 1);
        pass.stop();
        close(root, search);
    }

    /// A rebuild that fails has already emptied the index, so what the pass indexed before it
    /// is missing again.
    #[test]
    fn a_failed_rebuild_during_the_pass_is_repaired_by_it() {
        let root = vault("rebuild");
        write(&root.join("Areas").join("a.md"), Some("Areas"), "marmalade");
        let search = open(&root);
        let notes = Mutex::new(());
        let (ended, outcome) = mpsc::channel();
        let pass = CatchUp::spawn(
            root.to_str().unwrap().to_string(),
            search.clone(),
            backlog(&search, &root),
            true,
            move |mut pass| {
                pass.run(&notes).unwrap();
                // Stands in for one that failed after it emptied the index.
                let empty = vault("rebuild-empty");
                pass.search.rebuild(empty.to_str().unwrap()).unwrap();
                std::fs::remove_dir_all(empty).unwrap();
                assert!(hits(&pass.search, "marmalade").is_empty());
                pass.run_to_end(&notes, |result, _| ended.send(result).unwrap());
            },
        );
        assert_eq!(outcome.recv().unwrap(), Ok(Vec::new()));
        assert_eq!(hits(&search, "marmalade").len(), 1);
        pass.stop();
        close(root, search);
    }

    #[test]
    fn a_waiter_goes_on_after_the_pass_but_not_into_another_vault() {
        let root = vault("waiter");
        let search = open(&root);
        for switched in [false, true] {
            let (end, ended) = mpsc::channel::<()>();
            let pass = CatchUp::spawn(
                root.to_str().unwrap().to_string(),
                search.clone(),
                Backlog(Changes::default()),
                true,
                move |_pass| ended.recv().unwrap(),
            );
            let (blocking, waiting) = (pass.waiter(), pass.waiter());
            assert!(pass.progress().is_some());
            end.send(()).unwrap();
            if switched {
                pass.stop();
            }
            assert_eq!(blocking.wait_blocking().is_err(), switched);
            let result = tauri::async_runtime::block_on(waiting.wait());
            assert_eq!(result.is_err(), switched);
        }
        close(root, search);
    }

    #[test]
    fn a_stopped_pass_releases_the_index_and_the_next_open_finishes_the_work() {
        let root = vault("stopped");
        for index in 0..2_000 {
            write(
                &root.join("Areas").join(format!("{index}.md")),
                None,
                "marmalade",
            );
        }
        let search = open(&root);
        let backlog = backlog(&search, &root);
        let notes = Arc::new(Mutex::new(()));
        let pass_notes = notes.clone();
        let (release, wait) = hold_before_move(1_000);
        let pass = CatchUp::spawn(
            root.to_str().unwrap().to_string(),
            search,
            backlog,
            true,
            move |mut pass| {
                pass.before_moving = Some(wait);
                let recorded = pass.run_to_end(&pass_notes, |_, _| panic!("recorded"));
                assert!(!recorded);
            },
        );
        while !root.join(".helixnotes").join("unfiled").is_dir() {
            std::thread::yield_now();
        }
        // As opening another vault does: the lock is held, and the pass wants it to move a note.
        let opening = notes.lock().unwrap();
        drop(release);
        pass.stop();
        drop(opening);

        let search = open(&root);
        run(&root, &search, &notes, true, |_| {}).0.unwrap();
        let unfiled = std::fs::read_dir(root.join(".helixnotes").join("unfiled")).unwrap();
        assert_eq!(unfiled.count(), 2_000);
        assert!(hits(&search, "marmalade").is_empty());
        close(root, search);
    }

    #[test]
    fn a_panic_is_reported_instead_of_passing_for_a_finished_pass() {
        let root = vault("panic");
        write(&root.join("Areas").join("a.md"), Some("Areas"), "x");
        let search = open(&root);
        let poisoned = search.clone();
        let _ = std::thread::spawn(move || {
            let _writer = poisoned.writer.lock().unwrap();
            panic!("poison the writer");
        })
        .join();
        let (result, _) = run(&root, &search, &Default::default(), true, |_| {});
        assert!(result.is_err());
        close(root, search);
    }
}
