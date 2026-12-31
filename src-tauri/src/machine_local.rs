//! Machine-local vault state: everything that must NOT travel with a synced vault.
//!
//! The vault folder is meant to be synced wholesale between machines (ADR-0002), so the
//! boundary here is physical rather than an ignore list: state that is unsafe or useless
//! to share does not live in the vault at all. It lives under the per-machine data
//! directory, keyed by the vault's identity so it survives the vault folder being moved
//! or renamed.
//!
//! What lives here:
//!
//! - `search/` and `semantic.sqlite3` — derived search indexes; each machine builds its own.
//! - `relocation/` — directory-move manifests. Replaying another machine's in-flight
//!   manifest is exactly the data loss the manifests exist to prevent.
//! - `state.json`, `sync_state.json`, and `repair_issues.json` — UI state and records of
//!   what *this* machine saw.
//! - `deferred_similarity.json` — similarity checks kept while they run, and kept on if they
//!   fail while the embedding backend is away, waiting to run (#216).
//!
//! What deliberately does NOT live here: the staging directory used to publish rewritten
//! notes (`.helixnotes/staging/`). Publishing is an `fs::rename` onto the note's own path,
//! which requires the staged bytes to sit on the vault's filesystem — machine-local
//! staging would fail with `EXDEV` for any vault on a separate partition or mount. Staged
//! bytes are safe to leave in the vault because nothing ever replays them: only a
//! `directory-move.json` manifest authorizes recovery, and those are machine-local. A
//! leftover staging entry is inert garbage, swept on the next vault open.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Filename of the vault's identity marker, inside `.helixnotes/`.
///
/// This is intentionally part of the synced set: it names *the vault*, not the machine,
/// so every machine agrees which machine-local directory belongs to which vault. The
/// per-machine state is already separated by living on a different machine.
const VAULT_ID_FILE: &str = "vault_id";

fn helixnotes_dir(vault_path: &Path) -> PathBuf {
    vault_path.join(".helixnotes")
}

/// Overrides the machine-local root in test builds. See `machine_root`.
#[cfg(all(test, unix))]
pub const TEST_ROOT_VAR: &str = "HELIXNOTES_TEST_MACHINE_ROOT";

/// This process's machine-local root, for a test that must share one with a child process.
///
/// The test adopts whatever root is already in force rather than pinning one of its own:
/// pinning would work only if it happened to run before any other test initialised the
/// root, and fail silently — parent and child disagreeing — if it did not. The child
/// receives this path through `TEST_ROOT_VAR`, which it only ever reads, so no test
/// mutates the environment of a multi-threaded binary.
#[cfg(all(test, unix))]
pub fn test_root() -> PathBuf {
    machine_root().expect("the test machine root is always available")
}

/// Root of all machine-local state, shared by every vault on this machine.
///
/// Tests get a throwaway root per process, so a temp vault's machine-local state never
/// lands in (or leaks out of) the real per-machine directory. `TEST_ROOT_VAR` overrides
/// it so a test can hand the same state to a child process — the crash-recovery test
/// needs the child that dies and the parent that recovers to agree on where manifests live.
#[cfg(test)]
fn machine_root() -> Result<PathBuf, String> {
    #[cfg(unix)]
    if let Ok(root) = std::env::var(TEST_ROOT_VAR) {
        return Ok(PathBuf::from(root));
    }
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    Ok(ROOT
        .get_or_init(|| {
            std::env::temp_dir().join(format!("helixnotes-machine-state-{}", uuid::Uuid::new_v4()))
        })
        .clone())
}

/// Root of all machine-local state, shared by every vault on this machine.
///
/// There is deliberately no in-vault fallback: failing to open a vault is better
/// than silently writing recovery manifests into a synced folder.
#[cfg(not(test))]
fn machine_root() -> Result<PathBuf, String> {
    crate::app_dirs::machine_root()
}

/// How long to wait for another process to finish claiming the identity.
///
/// Only a live writer can hold the lock, and writing 36 bytes is instant, so this is a
/// generous allowance for a slow mount rather than a real expectation.
const CLAIM_LOCK_ATTEMPTS: u32 = 50;
const CLAIM_LOCK_WAIT: std::time::Duration = std::time::Duration::from_millis(10);

/// `ERROR_SHARING_VIOLATION` on Windows.
const ERROR_SHARING_VIOLATION: i32 = 32;

/// Whether a failed `File::try_lock` means another handle holds the lock, rather than that
/// locking failed or is unavailable here.
///
/// The standard library already reports a held lock as `WouldBlock`: `EWOULDBLOCK` from
/// `flock` on Unix, and `ERROR_LOCK_VIOLATION` (33) from `LockFileEx` on Windows. Windows has
/// always counted `ERROR_SHARING_VIOLATION` as contention here too, and still does. Elsewhere
/// no raw error number is contention: on Linux, 32 and 33 are `EPIPE` and `EDOM`.
pub(crate) fn is_lock_contention(error: &std::fs::TryLockError) -> bool {
    match error {
        std::fs::TryLockError::WouldBlock => true,
        std::fs::TryLockError::Error(error) => {
            cfg!(windows) && error.raw_os_error() == Some(ERROR_SHARING_VIOLATION)
        }
    }
}

/// Read the vault's identity, creating it on first open.
///
/// `create_new` still decides who creates the file, but it is no longer the whole claim.
/// Creating a file and writing it are two steps, so a claim is briefly an empty file, and a
/// process killed inside that window used to leave it empty permanently: every later open
/// waited for a writer that no longer existed, gave up, and failed. The vault became
/// unopenable for good, not just for one run.
///
/// An exclusive lock answers what waiting could not — is that writer still alive? The kernel
/// releases it when its holder dies, so an empty file under a *free* lock is abandoned
/// rather than in flight, and can be taken over. Beyond the creator, nothing writes to the
/// file without holding that lock, which is what keeps two processes opening one vault at
/// the same time agreeing on one id.
pub(crate) fn vault_id(vault_path: &Path) -> Result<String, String> {
    let metadata = std::fs::metadata(vault_path)
        .map_err(|error| format!("Could not read the vault directory: {error}"))?;
    if !metadata.is_dir() {
        return Err("The vault path is not a directory".to_string());
    }
    let metadata_dir = helixnotes_dir(vault_path);
    std::fs::create_dir_all(&metadata_dir)
        .map_err(|error| format!("Could not create the vault metadata directory: {error}"))?;
    let path = metadata_dir.join(VAULT_ID_FILE);

    // Claiming as the creator comes first because `create_new` answers, atomically and
    // without needing a lock, the one question a filesystem that cannot lock can still
    // settle: has anyone started a claim here at all? Only one process is ever the creator,
    // so only it may write into a file no one else can be holding — which is what keeps a
    // lockless filesystem working exactly as it did before locks existed.
    // guard-allow weakened-guard: the attribute gives the reason, and fails once the call is gone
    #[expect(
        clippy::disallowed_methods,
        reason = "ADR 0006: whoever creates this file decides the identity, and an empty one is taken over"
    )]
    let created = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path);
    match created {
        Ok(file) => {
            // Hold the lock across the write so a process that opens the file in the gap
            // waits for this claim instead of reading it as abandoned.
            let _claim = ClaimLock::acquire(&file)?;
            return settle_identity(&file);
        }
        // Could not create it at all. If one is already recorded, that is answer enough, so
        // a vault on a read-only mount still opens.
        Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
            return recorded_identity(&path)
                .ok_or_else(|| format!("Could not create the vault identity: {error}"));
        }
        Err(_) => {}
    }

    let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) => {
            return recorded_identity(&path)
                .ok_or_else(|| format!("Could not open the vault identity: {error}"))
        }
    };

    let claim = ClaimLock::acquire(&file)?;
    let id = if claim.is_some() {
        settle_identity(&file)
    } else {
        // No lock to ask, so a writer that stalled cannot be told from one that died and an
        // empty file is waited out rather than taken over. That is the pre-lock trade, now
        // reachable only on a filesystem that cannot lock.
        unlocked_vault_id(&path)
    };
    drop(claim);
    id
}

/// Decide the identity of a file this process is entitled to write: it either created the
/// file, or it holds the lock on it.
///
/// Re-reading before writing is what makes the creator path safe against a process that
/// opened the file in the gap between `create_new` and the lock and claimed it first.
fn settle_identity(file: &std::fs::File) -> Result<String, String> {
    if let Some(id) = read_well_formed_id(file)? {
        return Ok(id);
    }
    let replacement = uuid::Uuid::new_v4().to_string();
    write_identity(file, &replacement)?;
    Ok(replacement)
}

/// An identity already on disk, read without needing to write anything.
fn recorded_identity(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|contents| contents.trim().to_string())
        .filter(|id| is_well_formed_id(id))
}

/// The id currently in the file, if it is one.
fn read_well_formed_id(file: &std::fs::File) -> Result<Option<String>, String> {
    use std::io::{Read, Seek};

    let mut handle = file;
    handle
        .rewind()
        .map_err(|error| format!("Could not read the vault identity: {error}"))?;
    let mut contents = String::new();
    handle
        .read_to_string(&mut contents)
        .map_err(|error| format!("Could not read the vault identity: {error}"))?;
    let id = contents.trim().to_string();
    Ok(is_well_formed_id(&id).then_some(id))
}

fn write_identity(file: &std::fs::File, id: &str) -> Result<(), String> {
    use std::io::{Seek, Write};

    let mut handle = file;
    handle
        .rewind()
        .and_then(|()| handle.set_len(0))
        .and_then(|()| handle.write_all(id.as_bytes()))
        .and_then(|()| handle.sync_all())
        .map_err(|error| format!("Could not write the vault identity: {error}"))
}

/// An exclusive claim on the identity file.
///
/// Released on drop, and — the property the design rests on — by the kernel if the process
/// holding it dies without dropping anything.
struct ClaimLock<'a>(&'a std::fs::File);

impl<'a> ClaimLock<'a> {
    /// `Ok(None)` means this filesystem cannot lock, not that the lock was refused.
    fn acquire(file: &'a std::fs::File) -> Result<Option<ClaimLock<'a>>, String> {
        Self::acquire_with(file, std::fs::File::try_lock)
    }

    /// `acquire`, with the lock attempt passed in, so its retry policy can be tested without
    /// a second process holding the lock.
    fn acquire_with(
        file: &'a std::fs::File,
        mut try_lock: impl FnMut(&std::fs::File) -> Result<(), std::fs::TryLockError>,
    ) -> Result<Option<ClaimLock<'a>>, String> {
        for attempt in 0..CLAIM_LOCK_ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(CLAIM_LOCK_WAIT);
            }
            match try_lock(file) {
                Ok(()) => return Ok(Some(ClaimLock(file))),
                Err(error) if is_lock_contention(&error) => continue,
                // Locking is unsupported here, or failed for some reason other than another
                // holder. Refusing to open the vault over that would be a worse failure than
                // the one locks are here to fix.
                Err(error) => {
                    // A `TryLockError` prints only that an I/O error happened; the `io::Error`
                    // inside it says which.
                    let error = std::io::Error::from(error);
                    log::warn!("Vault identity locking is unavailable: {error}");
                    return Ok(None);
                }
            }
        }
        Err(
            "The vault identity is held by another process that never finished writing it"
                .to_string(),
        )
    }
}

impl Drop for ClaimLock<'_> {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// The pre-lock behaviour, kept for filesystems that cannot lock.
fn unlocked_vault_id(path: &Path) -> Result<String, String> {
    let contents = std::fs::read_to_string(path)
        .map_err(|error| format!("Could not read the vault identity: {error}"))?;
    let id = contents.trim().to_string();
    if is_well_formed_id(&id) {
        return Ok(id);
    }
    if id.is_empty() {
        return read_claimed_vault_id(path);
    }
    let replacement = uuid::Uuid::new_v4().to_string();
    crate::durable::replace(path, replacement.as_bytes(), crate::durable::Mode::Shared)
        .map_err(|error| format!("Could not repair the vault identity: {error}"))?;
    Ok(replacement)
}

fn is_well_formed_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Read an id another process is in the middle of claiming, without a lock to ask.
///
/// Reachable only on a filesystem that cannot lock. A writer stalled on a slow mount is
/// indistinguishable from a dead one here, so replacing the file on a timeout could let two
/// processes key the same vault to two directories. Failing the open is the safe answer;
/// where locking works, `vault_id` no longer has to make that trade.
fn read_claimed_vault_id(path: &Path) -> Result<String, String> {
    for attempt in 0..CLAIM_LOCK_ATTEMPTS {
        if attempt > 0 {
            std::thread::sleep(CLAIM_LOCK_WAIT);
        }
        if let Ok(contents) = std::fs::read_to_string(path) {
            let id = contents.trim().to_string();
            if is_well_formed_id(&id) {
                return Ok(id);
            }
        }
    }
    Err("The vault identity was never finished being written".to_string())
}

fn cache() -> &'static Mutex<HashMap<PathBuf, PathBuf>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, PathBuf>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// This machine's state directory for `vault_path`, created if absent.
///
/// Recreating on demand is what makes deleting the directory outside the app survivable:
/// every caller goes through here, so a missing directory is rebuilt rather than fatal.
pub fn vault_dir(vault_path: &Path) -> Result<PathBuf, String> {
    let cached = cache()
        .lock()
        .ok()
        .and_then(|cache| cache.get(vault_path).cloned());
    if let Some(dir) = cached {
        std::fs::create_dir_all(&dir)
            .map_err(|error| format!("Could not create machine-local state: {error}"))?;
        return Ok(dir);
    }
    let dir = machine_root()?.join("vaults").join(vault_id(vault_path)?);
    std::fs::create_dir_all(&dir)
        .map_err(|error| format!("Could not create machine-local state: {error}"))?;
    if let Ok(mut cache) = cache().lock() {
        cache.insert(vault_path.to_path_buf(), dir.clone());
    }
    Ok(dir)
}

// Every accessor below shares one contract: the directory it names — or the parent of the
// file it names — exists by the time it returns. That is what lets callers treat a vault
// whose machine-local state was deleted outside the app as an ordinary open.

fn machine_local_dir(vault_path: &Path, name: &str) -> Result<PathBuf, String> {
    let dir = vault_dir(vault_path)?.join(name);
    std::fs::create_dir_all(&dir)
        .map_err(|error| format!("Could not create machine-local {name}: {error}"))?;
    Ok(dir)
}

/// Directory holding in-flight directory-move manifests for this vault, on this machine.
pub fn relocation_dir(vault_path: &Path) -> Result<PathBuf, String> {
    machine_local_dir(vault_path, "relocation")
}

/// Records of the backups that this machine is writing. No vault's own: a backup folder can serve
/// several.
pub fn unfinished_backups_dir() -> Result<PathBuf, String> {
    let dir = machine_root()?.join("unfinished-backups");
    std::fs::create_dir_all(&dir)
        .map_err(|error| format!("Could not create machine-local state: {error}"))?;
    Ok(dir)
}

/// Directory holding this machine's Tantivy index for the vault.
pub fn search_dir(vault_path: &Path) -> Result<PathBuf, String> {
    machine_local_dir(vault_path, "search")
}

/// SQLite store for embeddings, semantic metadata, and the durable inference queue.
pub fn semantic_database_path(vault_path: &Path) -> Result<PathBuf, String> {
    vault_dir(vault_path).map(|dir| dir.join("semantic.sqlite3"))
}

/// Per-machine window, navigation, and list preferences for this vault.
pub fn vault_state_path(vault_path: &Path) -> Result<PathBuf, String> {
    vault_dir(vault_path).map(|dir| dir.join("state.json"))
}

/// File recording what this machine last saw on the sync remote.
pub fn sync_state_path(vault_path: &Path) -> Result<PathBuf, String> {
    vault_dir(vault_path).map(|dir| dir.join("sync_state.json"))
}

/// App-owned Syncthing config, certificates, database, and logs for this vault.
pub fn syncthing_dir(vault_path: &Path) -> Result<PathBuf, String> {
    machine_local_dir(vault_path, "syncthing")
}

/// File recording repairs this machine's vault needs.
pub fn repair_ledger_path(vault_path: &Path) -> Result<PathBuf, String> {
    vault_dir(vault_path).map(|dir| dir.join("repair_issues.json"))
}

/// Move state that used to live in the vault out to this machine's directory.
///
/// Runs on every vault open and is a no-op once there is nothing left in the vault to
/// move, which is what makes a second open free. Follows the same shape as the WebDAV
/// settings migration in `commands::migrate_global_sync_to_vault`: relocate what exists,
/// leave everything else alone.
pub fn migrate(vault_path: &Path) -> Result<(), String> {
    let metadata_dir = helixnotes_dir(vault_path);

    // Derived from the accessors rather than spelled again, so adding machine-local state
    // cannot leave a file behind in the vault because one list was updated and one was not.
    let ledger = repair_ledger_path(vault_path)?;
    for target in [
        vault_state_path(vault_path)?,
        sync_state_path(vault_path)?,
        ledger.clone(),
        ledger.with_extension("json.backup"),
    ] {
        let Some(name) = target.file_name() else {
            continue;
        };
        let legacy = metadata_dir.join(name);
        // Not knowing is an error: the app would write a new file, and the next open would drop
        // this one for it.
        match std::fs::metadata(&legacy) {
            Ok(metadata) if metadata.is_file() => move_path(&legacy, &target)?,
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(format!("Could not look at {}: {error}", legacy.display()));
            }
            _ => {}
        }
    }

    // Older sync builds could create conflict copies of per-machine UI state before this
    // file moved out of the vault. Neither copy is shared user data: the exact state.json
    // above preserves this machine's current state, while peer conflict copies can contain
    // foreign absolute paths and must not remain in the sync boundary.
    if let Ok(entries) = std::fs::read_dir(&metadata_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("state.sync-conflict-") && name.ends_with(".json") {
                std::fs::remove_file(entry.path()).map_err(|error| {
                    format!("Could not remove legacy machine-state conflict: {error}")
                })?;
            }
        }
    }

    // Derived state is deleted rather than moved: the index rebuilds from the notes, and
    // carrying a stale copy across would only delay the rebuild.
    // guard-allow weakened-guard: the attribute gives the reason, and fails once the call is gone
    #[expect(
        clippy::disallowed_methods,
        reason = "the index is made from the notes and rebuilt"
    )]
    let _ = std::fs::remove_dir_all(metadata_dir.join("search_index"));
    let _ = std::fs::remove_file(metadata_dir.join("search_index.version"));
    let _ = std::fs::remove_file(metadata_dir.join("repair_issues.json.tmp"));

    Ok(())
}

/// Move the recovery records that older versions kept in the vault out to this machine's directory,
/// and the notes that only their folders have to the holding area.
///
/// Not a part of [`migrate`], because the vault can open when this fails.
pub fn migrate_relocation(vault_path: &Path) -> Result<(), String> {
    let Some(legacy) = crate::vault::relocation::app_folder(vault_path, "relocation-recovery")?
    else {
        return Ok(());
    };
    rescue_legacy_staged_notes(&legacy, vault_path)?;
    let destination = relocation_dir(vault_path)?;
    let unread = |error| format!("Could not read vault state being migrated: {error}");
    // One at a time, so that a migration that is cut short goes on where it stopped.
    for entry in std::fs::read_dir(&legacy).map_err(unread)? {
        let entry = entry.map_err(unread)?;
        let target = destination.join(entry.file_name());
        if is_there(&target)? && crate::vault::relocation::is_manifest_transaction(&entry.path())? {
            // An earlier version may not have finished this copy. The one in the vault is whole as
            // long as it has its manifest.
            remove_any(&target)
                .map_err(|error| format!("Could not replace an unfinished copy: {error}"))?;
        }
        move_path(&entry.path(), &target)?;
    }
    let _ = std::fs::remove_dir(&legacy);
    Ok(())
}

fn is_there(path: &Path) -> Result<bool, String> {
    path.try_exists()
        .map_err(|error| format!("Could not look at {}: {error}", path.display()))
}

/// Return notes stranded in the pre-split recovery directory to the vault's holding area.
///
/// Before #27 one directory served both directory-move manifests and note staging, so a
/// vault upgraded while a note rewrite was in flight can hold that note's *only* copy in a
/// transaction directory. Migrating those bytes to the machine-local directory would strand
/// them: `sweep_staging` only looks in `.helixnotes/staging/`, and recovery only acts on
/// entries carrying a manifest.
///
/// The original path is unknowable — the `origin` marker did not exist yet — so the note
/// goes to the holding area for the user to refile rather than to a guessed location. A
/// transaction from `relocate_file` also published its destination before claiming, so its
/// claimed copy may be a duplicate; surfacing a duplicate in the holding area is the
/// tolerable error here and losing the note is not.
///
/// Every file here is rescued, including one named `replacement.md` — not just whatever
/// isn't. Ordinarily `replacement.md` is the rewritten copy, redundant because the real
/// note is safely still in the tree; but a note genuinely named `replacement.md` collided
/// with that exact file (#31), and *this* ancient layout wrote no origin marker, so there
/// is no way to tell the redundant case from the collided one apart by name or by content.
/// Skipping the redundant case saves nothing worth the risk of silently burying the
/// collided one — this is the same tolerable-duplicate-over-lost-note trade the paragraph
/// above already makes for `relocate_file`'s transactions.
fn rescue_legacy_staged_notes(legacy_relocation: &Path, vault_path: &Path) -> Result<(), String> {
    // What this passes over goes where nothing looks for a note, so not knowing is an error.
    let unread = |error| format!("Could not look for stranded notes: {error}");
    for entry in std::fs::read_dir(legacy_relocation).map_err(unread)? {
        let entry = entry.map_err(unread)?;
        let transaction_dir = entry.path();
        if !entry.file_type().map_err(unread)?.is_dir()
            || crate::vault::relocation::is_manifest_transaction(&transaction_dir)?
        {
            continue;
        }
        for file in std::fs::read_dir(&transaction_dir).map_err(unread)? {
            let file = file.map_err(unread)?;
            let path = file.path();
            let name = file.file_name();
            if !file.file_type().map_err(unread)?.is_file() {
                continue;
            }
            let holding = crate::vault::para::ensure_holding_area(vault_path)?;
            // Through relocation so a rescued `Plan.md` lands beside an existing one as
            // `Plan 1.md`: the vault's own collision policy.
            crate::vault::relocation::rescue_note(&path, &holding, &name)?;
        }
    }
    Ok(())
}

/// Move `source` onto `destination`, falling back to copy-and-delete across filesystems.
///
/// The vault and the machine-local directory are routinely on different mounts (an
/// external drive, a NAS), where `rename` fails with `EXDEV`.
fn move_path(source: &Path, destination: &Path) -> Result<(), String> {
    if is_there(destination)? {
        // Already migrated by an earlier open that was interrupted after the move but
        // before the source was removed. The destination is authoritative.
        let _ = remove_any(source);
        return Ok(());
    }
    if crate::durable::rename_new(source, destination).is_ok() {
        return Ok(());
    }
    move_by_copy(source, destination)
}

/// The destination gets its name once all of it is there: `move_path` takes one that exists for a
/// finished move, and deletes the source.
fn move_by_copy(source: &Path, destination: &Path) -> Result<(), String> {
    let copy = destination.with_file_name(crate::durable::temporary_name());
    copy_recursively(source, &copy)
        .and_then(|()| crate::durable::rename_new(&copy, destination))
        .inspect_err(|_| {
            let _ = remove_any(&copy);
        })
        .map_err(|error| format!("Could not migrate vault state out of the vault: {error}"))?;
    remove_any(source).map_err(|error| format!("Could not clear migrated vault state: {error}"))
}

// guard-allow weakened-guard: the attribute gives the reason, and fails once the call is gone
#[expect(
    clippy::disallowed_methods,
    reason = "only given state that was moved, or an unfinished copy of it"
)]
fn remove_any(path: &Path) -> std::io::Result<()> {
    if path.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
}

fn copy_recursively(source: &Path, destination: &Path) -> std::io::Result<()> {
    if source.is_dir() {
        std::fs::create_dir_all(destination)?;
        for entry in std::fs::read_dir(source)? {
            let entry = entry?;
            copy_recursively(&entry.path(), &destination.join(entry.file_name()))?;
        }
        Ok(())
    } else {
        // It can hold text of notes, and `copy` would keep it open to everybody who could read it.
        let data = std::fs::read(source)?;
        crate::durable::replace(destination, &data, crate::durable::Mode::Private)
            .map_err(std::io::Error::other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Another window of the app has moved it after this one has looked.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn state_that_appears_meanwhile_is_not_replaced() {
        use crate::fault_sweep::libc_hooks::{watch, Fault};
        let act = |step: &str| {
            let Some((from, to)) = step.split_once(" -> ") else {
                return;
            };
            if ["rename ", "publish "]
                .iter()
                .any(|how| from.starts_with(how))
            {
                std::fs::write(to, "theirs").unwrap();
            }
        };
        for move_it in [move_path, move_by_copy] {
            let folder =
                std::env::temp_dir().join(format!("machine-taken-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&folder).unwrap();
            let (old, new) = (folder.join("old.json"), folder.join("new.json"));
            std::fs::write(&old, "ours").unwrap();
            let roots = std::slice::from_ref(&folder);
            let result = watch(roots, Fault::Meanwhile(act), false, || move_it(&old, &new)).result;
            assert_eq!(std::fs::read_to_string(&new).unwrap(), "theirs");
            assert_eq!(std::fs::read_to_string(&old).unwrap(), "ours");
            assert!(result.is_err());
            std::fs::remove_dir_all(folder).unwrap();
        }
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn state_copied_to_another_disk_is_there_whole_or_not_at_all() {
        crate::fault_sweep::interrupt(
            |folder| {
                std::fs::create_dir(folder.join("old")).unwrap();
                std::fs::write(folder.join("old/one.json"), "one").unwrap();
                std::fs::write(folder.join("old/two.json"), "two").unwrap();
            },
            |folder| drop(move_by_copy(&folder.join("old"), &folder.join("new"))),
            |folder, step| {
                let read = |path: &str| std::fs::read_to_string(folder.join(path)).ok();
                let new = folder.join("new");
                if new.exists() {
                    // The next start takes what is there for all of it, and drops the old one.
                    assert_eq!(read("new/one.json").as_deref(), Some("one"), "{step}");
                    assert_eq!(read("new/two.json").as_deref(), Some("two"), "{step}");
                } else {
                    assert_eq!(read("old/one.json").as_deref(), Some("one"), "{step}");
                    assert_eq!(read("old/two.json").as_deref(), Some("two"), "{step}");
                }
            },
        );
    }

    /// It can hold the text of a private note, and the vault may be on a disk without permissions.
    #[cfg(unix)]
    #[test]
    fn state_copied_to_another_disk_can_only_be_read_by_its_owner() {
        use std::os::unix::fs::PermissionsExt;
        let folder = std::env::temp_dir().join(format!("state-mode-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(folder.join("old")).unwrap();
        let (old, new) = (folder.join("old/one.json"), folder.join("new/one.json"));
        std::fs::write(&old, "text of a note").unwrap();
        std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o644)).unwrap();
        move_by_copy(&folder.join("old"), &folder.join("new")).unwrap();
        let mode = std::fs::metadata(&new).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(std::fs::read_to_string(new).unwrap(), "text of a note");
        std::fs::remove_dir_all(folder).unwrap();
    }

    /// A vault directory with the legacy layout: machine-local state still inside
    /// `.helixnotes/`, exactly as an app built before this change would leave it.
    fn legacy_vault(label: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("machine-local-{label}-{}", uuid::Uuid::new_v4()));
        let metadata = root.join(".helixnotes");
        std::fs::create_dir_all(metadata.join("relocation-recovery/abc")).unwrap();
        std::fs::write(
            metadata.join("relocation-recovery/abc/directory-move.json"),
            b"{}",
        )
        .unwrap();
        std::fs::write(metadata.join("sync_state.json"), b"{\"files\":{}}").unwrap();
        std::fs::write(metadata.join("repair_issues.json"), b"{\"issues\":[]}").unwrap();
        std::fs::write(
            metadata.join("state.json"),
            b"{\"last_view_mode\":\"tasks\"}",
        )
        .unwrap();
        std::fs::write(
            metadata.join("state.sync-conflict-20260914-144012-PEER.json"),
            b"{\"last_open_note\":\"C:\\\\peer\\\\note.md\"}",
        )
        .unwrap();
        std::fs::create_dir_all(metadata.join("search_index")).unwrap();
        root
    }

    fn open(vault: &Path) {
        migrate(vault).unwrap();
        migrate_relocation(vault).unwrap();
    }

    fn bare_vault(label: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("machine-local-{label}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join(".helixnotes")).unwrap();
        root
    }

    /// The bug this file's locking exists for: a process killed between creating the
    /// identity file and writing it leaves an empty file, and before locks that made the
    /// vault unopenable for good rather than for one run.
    #[test]
    fn adopts_an_identity_a_crashed_process_never_finished_writing() {
        let vault = bare_vault("abandoned-claim");
        let path = helixnotes_dir(&vault).join(VAULT_ID_FILE);
        std::fs::write(&path, b"").unwrap();

        let id = vault_id(&vault).expect("an abandoned claim is claimable");

        assert!(is_well_formed_id(&id));
        assert_eq!(std::fs::read_to_string(&path).unwrap().trim(), id);
    }

    #[test]
    fn keeps_an_identity_that_is_already_written() {
        let vault = bare_vault("existing-id");
        let path = helixnotes_dir(&vault).join(VAULT_ID_FILE);
        std::fs::write(&path, b"11111111-2222-3333-4444-555555555555\n").unwrap();

        assert_eq!(
            vault_id(&vault).unwrap(),
            "11111111-2222-3333-4444-555555555555"
        );
    }

    #[test]
    fn replaces_an_identity_that_is_damaged_rather_than_empty() {
        let vault = bare_vault("damaged-id");
        let path = helixnotes_dir(&vault).join(VAULT_ID_FILE);
        std::fs::write(&path, b"not a vault id -- \x00 garbage").unwrap();

        let id = vault_id(&vault).unwrap();

        assert!(is_well_formed_id(&id));
        assert_eq!(std::fs::read_to_string(&path).unwrap().trim(), id);
    }

    /// Replacing a damaged id must not leave any of the old bytes behind: the file is
    /// rewritten in place, so a shorter id written over a longer one would otherwise trail
    /// the remainder of what was there.
    #[test]
    fn leaves_no_remnant_of_a_longer_previous_value() {
        let vault = bare_vault("truncation");
        let path = helixnotes_dir(&vault).join(VAULT_ID_FILE);
        std::fs::write(&path, "!".repeat(4096).as_bytes()).unwrap();

        let id = vault_id(&vault).unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), id);
    }

    /// Opening the marker for writing is how a claim is made, but reading a vault that
    /// already has one must not depend on being able to.
    #[test]
    #[cfg(unix)]
    fn reads_an_existing_identity_even_when_it_cannot_be_written() {
        use std::os::unix::fs::PermissionsExt;

        let vault = bare_vault("read-only-id");
        let path = helixnotes_dir(&vault).join(VAULT_ID_FILE);
        std::fs::write(&path, b"aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();

        let id = vault_id(&vault);

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(id.unwrap(), "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee");
    }

    /// A first open must claim an identity through the creator path alone, without the lock
    /// having to work. Creating the marker before testing for lockability would leave a
    /// filesystem that cannot lock staring at an empty file it is not allowed to fill —
    /// reintroducing, on that filesystem, exactly the permanent failure locks are here to fix.
    #[test]
    fn a_first_open_claims_an_identity_without_relying_on_the_lock() {
        let vault = bare_vault("first-open");
        let path = helixnotes_dir(&vault).join(VAULT_ID_FILE);
        assert!(!path.exists(), "the marker must not exist yet");

        let id = vault_id(&vault).expect("a first open claims an identity");

        assert!(is_well_formed_id(&id));
        assert_eq!(std::fs::read_to_string(&path).unwrap().trim(), id);
        // And the claim is stable: opening again adopts it rather than minting another.
        assert_eq!(vault_id(&vault).unwrap(), id);
    }

    /// What the lock buys, stated as a contrast: the lockless path still cannot tell a dead
    /// writer from a slow one, so it waits and fails — which is what every open of a vault
    /// with an abandoned claim used to do, forever.
    #[test]
    fn without_a_lock_an_abandoned_claim_is_still_indistinguishable_from_a_live_one() {
        let vault = bare_vault("unlocked-fallback");
        let path = helixnotes_dir(&vault).join(VAULT_ID_FILE);
        std::fs::write(&path, b"").unwrap();

        let error = unlocked_vault_id(&path).expect_err("an empty file cannot be adopted");

        assert!(error.contains("never finished being written"));
    }

    /// The guarantee `create_new` used to provide, which the lock now has to carry: many
    /// processes opening one vault at once still settle on a single identity.
    #[test]
    fn concurrent_opens_agree_on_one_identity() {
        let vault = bare_vault("concurrent");

        let ids: Vec<_> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| scope.spawn(|| vault_id(&vault).unwrap()))
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect()
        });

        let first = &ids[0];
        assert!(
            ids.iter().all(|id| id == first),
            "processes disagreed on the vault identity: {ids:?}"
        );
    }

    /// The text `ClaimLock::acquire` gives up with, spelled out so that changing it fails here.
    const CLAIM_HELD: &str =
        "The vault identity is held by another process that never finished writing it";

    /// A scratch directory holding one empty file to take the claim lock on, outside any
    /// vault and the machine-local root.
    fn claim_scratch(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("machine-local-{label}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("claim"), b"").unwrap();
        dir
    }

    /// A handle on the scratch claim file, opened the way `vault_id` opens the marker.
    fn open_claim(dir: &Path) -> std::fs::File {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(dir.join("claim"))
            .unwrap()
    }

    /// `acquire`'s outcome in a comparable form: `Ok(true)` locked, `Ok(false)` no lock here.
    fn claim_outcome(result: Result<Option<ClaimLock<'_>>, String>) -> Result<bool, String> {
        result.map(|claim| claim.is_some())
    }

    #[test]
    fn only_another_holder_counts_as_lock_contention() {
        assert!(is_lock_contention(&std::fs::TryLockError::WouldBlock));
        assert!(!is_lock_contention(&std::fs::TryLockError::Error(
            std::io::ErrorKind::Unsupported.into()
        )));
    }

    /// The standard library maps only `ERROR_LOCK_VIOLATION` (33) to `WouldBlock`. A sharing
    /// violation arrives as an error, and the app has always read it as another holder.
    #[test]
    #[cfg(windows)]
    fn a_sharing_violation_is_lock_contention_on_windows() {
        let error = std::fs::TryLockError::Error(std::io::Error::from_raw_os_error(32));

        assert!(is_lock_contention(&error));
    }

    /// The numbers the app once read as lock errors on every platform are Windows codes. On
    /// Linux they are `EPIPE` and `EDOM`, which say nothing about another holder.
    #[test]
    #[cfg(not(windows))]
    fn no_raw_os_error_is_lock_contention_off_windows() {
        for code in [32, 33] {
            let error = std::fs::TryLockError::Error(std::io::Error::from_raw_os_error(code));

            assert!(!is_lock_contention(&error), "OS error {code}");
        }
    }

    /// A filesystem that cannot lock still opens the vault, and is asked once rather than
    /// waited on.
    #[test]
    fn an_unsupported_lock_opens_without_one_and_is_not_retried() {
        let dir = claim_scratch("lock-unsupported");
        let file = open_claim(&dir);
        let mut attempts = 0;

        let outcome = claim_outcome(ClaimLock::acquire_with(&file, |_| {
            attempts += 1;
            Err(std::fs::TryLockError::Error(
                std::io::ErrorKind::Unsupported.into(),
            ))
        }));

        assert_eq!(outcome, Ok(false));
        assert_eq!(attempts, 1);
        drop(file);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A holder that never lets go is waited out for the bounded time, then refused.
    #[test]
    fn a_lock_that_stays_held_is_refused_after_every_attempt() {
        let dir = claim_scratch("lock-held");
        let file = open_claim(&dir);
        let mut attempts = 0;
        let started = std::time::Instant::now();

        let outcome = claim_outcome(ClaimLock::acquire_with(&file, |_| {
            attempts += 1;
            Err(std::fs::TryLockError::WouldBlock)
        }));

        assert_eq!(outcome, Err(CLAIM_HELD.to_string()));
        assert_eq!(attempts, CLAIM_LOCK_ATTEMPTS);
        // Waited between attempts rather than spinning through them.
        assert!(started.elapsed() >= CLAIM_LOCK_WAIT * (CLAIM_LOCK_ATTEMPTS - 1));
        drop(file);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_held_lock_is_retried_until_it_frees() {
        let dir = claim_scratch("lock-frees");
        let file = open_claim(&dir);
        let mut attempts = 0;

        let outcome = claim_outcome(ClaimLock::acquire_with(&file, |_| {
            attempts += 1;
            if attempts < 3 {
                Err(std::fs::TryLockError::WouldBlock)
            } else {
                Ok(())
            }
        }));

        assert_eq!(outcome, Ok(true));
        assert_eq!(attempts, 3);
        drop(file);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Set in a process test's child to the scratch directory whose claim it holds.
    const HOLDER_DIR_VAR: &str = "HELIXNOTES_TEST_CLAIM_HOLDER_DIR";
    /// Written by the holder once it has the claim.
    const HOLDER_READY: &str = "holder-ready";
    /// Written by the parent to tell the holder to exit.
    const HOLDER_EXIT: &str = "holder-exit";
    /// How long the parent waits for the holder to reach each step.
    const HOLDER_DEADLINE: std::time::Duration = std::time::Duration::from_secs(20);

    /// The child side of the process tests: take the claim, say so, and keep it until killed
    /// or told to exit. Never returns.
    fn hold_the_claim(dir: &Path) -> ! {
        let file = open_claim(dir);
        let Ok(Some(_claim)) = ClaimLock::acquire(&file) else {
            // The parent sees the exit before any ready marker and fails with it.
            std::process::exit(3);
        };
        std::fs::write(dir.join(HOLDER_READY), b"ready").unwrap();
        // Bounded, so a parent that died without killing its child does not leave it behind.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while std::time::Instant::now() < deadline {
            if dir.join(HOLDER_EXIT).exists() {
                // `exit` runs no destructors, so `_claim` is never dropped: the lock is still
                // held as the process ends, and only the operating system can release it.
                std::process::exit(0);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        std::process::exit(2);
    }

    /// A child process of this test binary that holds the claim in a scratch directory.
    ///
    /// Dropping it kills and reaps the child, so no failure path leaves one running.
    struct Holder(std::process::Child);

    impl Holder {
        /// Run the test named `test` again as the holder for `dir`, and wait until it holds
        /// the claim.
        fn start(test: &str, dir: &Path) -> Holder {
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .arg(format!("machine_local::tests::{test}"))
                .arg("--exact")
                .env(HOLDER_DIR_VAR, dir)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let mut holder = Holder(child);
            let ready = dir.join(HOLDER_READY);
            let deadline = std::time::Instant::now() + HOLDER_DEADLINE;
            while !ready.exists() {
                if let Some(status) = holder.0.try_wait().unwrap() {
                    panic!("the holder exited before it took the claim: {status}");
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "the holder never took the claim"
                );
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            holder
        }

        /// Tell the child to exit normally, still holding the claim, and reap it.
        fn exit(&mut self, dir: &Path) -> std::process::ExitStatus {
            std::fs::write(dir.join(HOLDER_EXIT), b"exit").unwrap();
            let deadline = std::time::Instant::now() + HOLDER_DEADLINE;
            while self.0.try_wait().unwrap().is_none() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the holder never exited"
                );
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            self.0.wait().unwrap()
        }

        /// Kill the child while it holds the claim, and reap it.
        fn kill(&mut self) {
            self.0.kill().unwrap();
            self.0.wait().unwrap();
        }
    }

    impl Drop for Holder {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// The parent's own handle on the claim is refused while the holder has it. Checked
    /// without reading the file, which on Windows the lock covers.
    fn assert_claim_is_held_elsewhere(file: &std::fs::File) {
        let attempt = file.try_lock();
        assert!(
            matches!(attempt, Err(std::fs::TryLockError::WouldBlock)),
            "a claim held by another process was not refused: {attempt:?}"
        );
    }

    /// What the lock is for, seen from a second process: while another process holds the
    /// claim, this one waits its bounded time and is refused, rather than taking the claim
    /// over as abandoned.
    #[test]
    fn a_claim_held_by_another_process_is_refused() {
        if let Ok(dir) = std::env::var(HOLDER_DIR_VAR) {
            hold_the_claim(Path::new(&dir));
        }
        let dir = claim_scratch("claim-held");
        let holder = Holder::start("a_claim_held_by_another_process_is_refused", &dir);
        let file = open_claim(&dir);

        assert_claim_is_held_elsewhere(&file);
        assert_eq!(
            claim_outcome(ClaimLock::acquire(&file)),
            Err(CLAIM_HELD.to_string())
        );

        drop(holder);
        drop(file);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// ADR-0006 rests on the operating system releasing the lock when its holder ends. The
    /// holder here exits without dropping its claim, so nothing but the OS can release it.
    #[test]
    fn a_claim_is_released_when_its_holder_exits() {
        if let Ok(dir) = std::env::var(HOLDER_DIR_VAR) {
            hold_the_claim(Path::new(&dir));
        }
        let dir = claim_scratch("claim-exit");
        let mut holder = Holder::start("a_claim_is_released_when_its_holder_exits", &dir);
        let file = open_claim(&dir);
        assert_claim_is_held_elsewhere(&file);

        let status = holder.exit(&dir);

        assert!(
            status.success(),
            "the holder did not exit normally: {status}"
        );
        assert_eq!(claim_outcome(ClaimLock::acquire(&file)), Ok(true));
        drop(holder);
        drop(file);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The case the lock exists for: a process killed while it holds the claim, as a crash
    /// mid-claim would leave it, does not keep the claim from the next process.
    #[test]
    fn a_claim_is_released_when_its_holder_is_killed() {
        if let Ok(dir) = std::env::var(HOLDER_DIR_VAR) {
            hold_the_claim(Path::new(&dir));
        }
        let dir = claim_scratch("claim-kill");
        let mut holder = Holder::start("a_claim_is_released_when_its_holder_is_killed", &dir);
        let file = open_claim(&dir);
        assert_claim_is_held_elsewhere(&file);

        holder.kill();

        assert_eq!(claim_outcome(ClaimLock::acquire(&file)), Ok(true));
        drop(holder);
        drop(file);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn migration_moves_machine_local_state_out_and_leaves_the_vault_syncable() {
        let vault = legacy_vault("migrate");
        let metadata = helixnotes_dir(&vault);

        open(&vault);

        let local = vault_dir(&vault).unwrap();
        assert_eq!(
            std::fs::read(local.join("relocation/abc/directory-move.json")).unwrap(),
            b"{}"
        );
        assert!(local.join("sync_state.json").is_file());
        assert!(local.join("repair_issues.json").is_file());
        assert_eq!(
            std::fs::read(local.join("state.json")).unwrap(),
            b"{\"last_view_mode\":\"tasks\"}"
        );

        // Nothing unsafe to sync is left behind.
        assert!(!metadata.join("relocation-recovery").exists());
        assert!(!metadata.join("sync_state.json").exists());
        assert!(!metadata.join("repair_issues.json").exists());
        assert!(!metadata.join("state.json").exists());
        assert!(!metadata
            .join("state.sync-conflict-20260914-144012-PEER.json")
            .exists());
        assert!(!metadata.join("search_index").exists());
        std::fs::remove_dir_all(vault).unwrap();
    }

    /// Before #27 one directory served both manifests and note staging, so an upgrade can
    /// find a note whose only copy is in a transaction directory.
    #[test]
    fn upgrading_mid_rewrite_returns_the_stranded_note_instead_of_burying_it() {
        let vault = legacy_vault("legacy-staging");
        let metadata = helixnotes_dir(&vault);
        let stranded = metadata.join("relocation-recovery/def");
        std::fs::create_dir_all(&stranded).unwrap();
        std::fs::write(stranded.join("replacement.md"), b"derived").unwrap();
        std::fs::write(stranded.join("Plan.md"), b"only copy").unwrap();

        open(&vault);

        let rescued = metadata
            .join(crate::vault::para::UNFILED_DIR)
            .join("Plan.md");
        assert_eq!(std::fs::read(rescued).unwrap(), b"only copy");
        // The manifest-bearing transaction still migrated normally.
        assert!(vault_dir(&vault)
            .unwrap()
            .join("relocation/abc/directory-move.json")
            .is_file());
        std::fs::remove_dir_all(vault).unwrap();
    }

    /// Whatever step the app dies in, the note is whole, and in one place unless it had to be copied
    /// to another filesystem.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn a_rescue_that_dies_shows_no_empty_note() {
        use crate::fault_sweep::libc_hooks::{apart, watch, Fault};
        let copied = ".helixnotes/unfiled";
        for folder in ["no such folder", copied] {
            for step in 1.. {
                let vault = legacy_vault("legacy-kill");
                let stranded = helixnotes_dir(&vault).join("relocation-recovery");
                std::fs::create_dir_all(stranded.join("def")).unwrap();
                let staged = stranded.join("def/Plan.md");
                std::fs::write(&staged, b"only copy").unwrap();

                let roots = std::slice::from_ref(&vault);
                let run = watch(roots, Fault::Kill(step), false, || {
                    apart(folder, || rescue_legacy_staged_notes(&stranded, &vault))
                });

                let rescued = vault.join(copied).join("Plan.md");
                let finished = run.steps.len() < step;
                let mut kept: Vec<_> = [&staged, &rescued]
                    .into_iter()
                    .filter_map(|path| std::fs::read(path).ok())
                    .collect();
                // The next rescue removes the one that it came from.
                if folder == copied && !finished {
                    kept.dedup();
                }
                assert_eq!(kept, [b"only copy"], "{step} of {:?}", run.steps);
                std::fs::remove_dir_all(vault).unwrap();
                if finished {
                    assert!(run.result.is_ok());
                    break;
                }
            }
        }
    }

    /// What the rescue passes over leaves the vault for a folder where nothing looks for a note.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn a_stranded_note_that_cannot_be_seen_stays_in_the_vault() {
        use crate::fault_sweep::libc_hooks::{watch, Fault};
        for step in 1.. {
            let vault = legacy_vault("legacy-unseen");
            let stranded = helixnotes_dir(&vault).join("relocation-recovery/def");
            std::fs::create_dir_all(&stranded).unwrap();
            std::fs::write(stranded.join("Plan.md"), b"only copy").unwrap();

            let roots = std::slice::from_ref(&vault);
            let run = watch(roots, Fault::Error(step), false, || {
                migrate_relocation(&vault)
            });

            let rescued = helixnotes_dir(&vault).join("unfiled/Plan.md");
            assert!(
                stranded.join("Plan.md").exists() || rescued.exists(),
                "{step} of {:?}",
                run.steps
            );
            std::fs::remove_dir_all(vault).unwrap();
            if run.steps.len() < step {
                break;
            }
        }
    }

    /// The app makes neither of these links, so what is behind one is not to be moved or added to.
    #[test]
    fn an_older_folder_that_is_a_link_is_reported_and_left_alone() {
        for linked in ["relocation-recovery", crate::vault::para::UNFILED_DIR] {
            let vault = legacy_vault("legacy-link");
            let metadata = helixnotes_dir(&vault);
            let stranded = metadata.join("relocation-recovery/def/Plan.md");
            std::fs::create_dir_all(stranded.parent().unwrap()).unwrap();
            std::fs::write(&stranded, b"only copy").unwrap();
            std::fs::create_dir_all(metadata.join(linked)).unwrap();
            let target = vault.with_extension("outside");
            crate::vault::relocation::tests::move_and_link(&metadata.join(linked), &target);
            let before = std::fs::read_dir(&target).unwrap().count();

            assert!(migrate_relocation(&vault).is_err(), "{linked}");

            assert_eq!(std::fs::read(&stranded).unwrap(), b"only copy");
            assert_eq!(std::fs::read_dir(&target).unwrap().count(), before);
            std::fs::remove_dir_all(vault).unwrap();
            std::fs::remove_dir_all(target).unwrap();
        }
    }

    /// An earlier version copied it into place, and died in that.
    #[test]
    fn a_record_that_was_copied_in_part_is_moved_again() {
        for part in [None, Some("{"), Some("{}")] {
            let vault = legacy_vault("legacy-part");
            let copy = relocation_dir(&vault).unwrap().join("abc");
            std::fs::create_dir(&copy).unwrap();
            if let Some(part) = part {
                std::fs::write(copy.join("directory-move.json"), part).unwrap();
            }

            migrate_relocation(&vault).unwrap();

            let manifest = std::fs::read(copy.join("directory-move.json")).unwrap();
            assert_eq!(manifest, b"{}");
            assert!(!helixnotes_dir(&vault).join("relocation-recovery").exists());

            // What a whole move left behind does not replace what it moved.
            std::fs::create_dir_all(helixnotes_dir(&vault).join("relocation-recovery/abc"))
                .unwrap();
            migrate_relocation(&vault).unwrap();
            assert!(copy.join("directory-move.json").is_file());
            std::fs::remove_dir_all(vault).unwrap();
        }
    }

    /// With this machine's folder on the vault's filesystem and on another one, whatever step fails
    /// or is the last: nothing gets its new place before it is whole, or is given up for a file that
    /// could not be seen.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn a_migration_that_is_cut_short_loses_nothing() {
        use crate::fault_sweep::libc_hooks::{apart, watch, Fault};
        const MANIFEST: &str = "relocation/abc/directory-move.json";
        for folder in ["no such folder", ".helixnotes"] {
            for fault in [Fault::Error as fn(usize) -> Fault, Fault::Kill] {
                for step in 1.. {
                    let vault = legacy_vault("legacy-cut-short");
                    let metadata = helixnotes_dir(&vault);
                    let local = vault_dir(&vault).unwrap();
                    let roots = [vault.clone(), local.clone()];
                    let run = watch(&roots, fault(step), false, || {
                        apart(folder, || {
                            migrate(&vault).and_then(|()| migrate_relocation(&vault))
                        })
                    });
                    let context = format!("{:?} of {:#?}", fault(step), run.steps);
                    let files = [
                        (
                            "relocation-recovery/abc/directory-move.json",
                            MANIFEST,
                            "{}",
                        ),
                        ("sync_state.json", "sync_state.json", "{\"files\":{}}"),
                        ("state.json", "state.json", "{\"last_view_mode\":\"tasks\"}"),
                    ];
                    let is = |path: PathBuf, text: &str| {
                        std::fs::read(path).is_ok_and(|bytes| bytes == text.as_bytes())
                    };
                    for (old, new, text) in files {
                        let moved = local.join(new);
                        assert!(
                            !moved.exists() || is(moved.clone(), text),
                            "{new} {context}"
                        );
                        assert!(is(moved.clone(), text) || is(metadata.join(old), text));
                        if run.result.is_ok() && matches!(fault(step), Fault::Error(_)) {
                            assert!(moved.exists(), "it says nothing of {new}: {context}");
                        }
                    }
                    open(&vault);
                    for (old, new, text) in files {
                        assert!(is(local.join(new), text), "{new} {context}");
                        assert!(!metadata.join(old).exists(), "{old} {context}");
                    }
                    std::fs::remove_dir_all(vault).unwrap();
                    if run.steps.len() < step {
                        break;
                    }
                }
            }
        }
    }

    /// The file that this machine has is newer than the one that an earlier open left in the vault.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn a_state_file_that_cannot_be_seen_is_not_replaced_by_an_older_one() {
        use crate::fault_sweep::libc_hooks::{watch, Fault};
        for step in 1.. {
            let vault = legacy_vault("legacy-newer");
            let local = vault_dir(&vault).unwrap();
            std::fs::write(local.join("sync_state.json"), b"newer").unwrap();

            let roots = [vault.clone(), local.clone()];
            let run = watch(&roots, Fault::Error(step), false, || migrate(&vault));

            let kept = std::fs::read(local.join("sync_state.json")).unwrap();
            assert_eq!(kept, b"newer", "{step} of {:?}", run.steps);
            std::fs::remove_dir_all(vault).unwrap();
            if run.steps.len() < step {
                break;
            }
        }
    }

    /// Two stranded notes sharing a name must both survive, using the vault's own collision
    /// policy rather than a scheme invented for the rescue.
    #[test]
    fn two_stranded_notes_with_the_same_name_both_survive() {
        let vault = legacy_vault("legacy-collision");
        let metadata = helixnotes_dir(&vault);
        for transaction in ["one", "two"] {
            let stranded = metadata.join("relocation-recovery").join(transaction);
            std::fs::create_dir_all(&stranded).unwrap();
            std::fs::write(stranded.join("Plan.md"), transaction.as_bytes()).unwrap();
        }

        open(&vault);

        let holding = metadata.join(crate::vault::para::UNFILED_DIR);
        let mut rescued: Vec<String> = std::fs::read_dir(&holding)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        rescued.sort();
        assert_eq!(
            rescued,
            vec!["Plan 1.md".to_string(), "Plan.md".to_string()]
        );
        std::fs::remove_dir_all(vault).unwrap();
    }

    /// #31: the ancient pre-#27 layout has no origin marker, so there is no way to tell
    /// "replacement.md is the redundant rewritten copy" apart from "replacement.md is the
    /// collided claimed original, wearing the redundant copy's name" — the crash could have
    /// landed on either side of the clobbering rename. A note whose only surviving copy is
    /// named exactly `replacement.md` must still be rescued, not silently folded into
    /// machine-local state on the theory that it was surely the redundant case.
    #[test]
    fn a_stranded_note_literally_named_replacement_md_is_still_rescued() {
        let vault = legacy_vault("legacy-replacement-collision");
        let metadata = helixnotes_dir(&vault);
        let stranded = metadata.join("relocation-recovery").join("collided");
        std::fs::create_dir_all(&stranded).unwrap();
        // Only one file: whichever side of the clobbering rename the crash landed on, the
        // ancient layout leaves exactly one file at this name, and it may be either bytes.
        std::fs::write(stranded.join("replacement.md"), b"only surviving copy").unwrap();

        open(&vault);

        let rescued = metadata
            .join(crate::vault::para::UNFILED_DIR)
            .join("replacement.md");
        assert_eq!(
            std::fs::read(rescued).unwrap(),
            b"only surviving copy",
            "a note literally named replacement.md must not be assumed redundant and skipped"
        );
        std::fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn a_second_open_migrates_nothing_and_disturbs_nothing() {
        let vault = legacy_vault("idempotent");
        open(&vault);
        let local = vault_dir(&vault).unwrap();
        // Stand in for state written after the first open; a re-run must not clobber it.
        std::fs::write(local.join("sync_state.json"), b"fresh").unwrap();

        open(&vault);

        assert_eq!(
            std::fs::read(local.join("sync_state.json")).unwrap(),
            b"fresh"
        );
        assert!(local.join("relocation/abc/directory-move.json").is_file());
        std::fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn deleting_the_machine_local_directory_rebuilds_it_instead_of_failing() {
        let vault = legacy_vault("rebuild");
        let local = vault_dir(&vault).unwrap();
        std::fs::remove_dir_all(&local).unwrap();

        // Every accessor recreates what it needs, so the vault still opens.
        assert_eq!(vault_dir(&vault).unwrap(), local);
        assert!(relocation_dir(&vault).unwrap().is_dir());
        assert!(local.is_dir());
        std::fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn renaming_the_vault_folder_keeps_the_same_machine_local_state() {
        let vault = legacy_vault("rename");
        let before = vault_dir(&vault).unwrap();

        let moved = vault.with_file_name(format!(
            "{}-moved",
            vault.file_name().unwrap().to_string_lossy()
        ));
        std::fs::rename(&vault, &moved).unwrap();

        // Keyed by the vault's identity, not its path: the state follows the folder.
        assert_eq!(vault_dir(&moved).unwrap(), before);
        std::fs::remove_dir_all(moved).unwrap();
    }
}
