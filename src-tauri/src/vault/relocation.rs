use crate::durable::sync_folder as sync_directory;
use same_file::Handle;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, Read, Write};
use std::path::{Component, Path, PathBuf};

/// In-vault staging area for note bytes awaiting an atomic rename into place.
const STAGING_DIR: &str = "staging";

/// Marker naming the vault-relative path a staged file was claimed from. See `sweep_staging`.
const ORIGIN_MARKER: &str = "origin";

/// Ends the marker of an earlier version's transaction that has nothing left to put back.
const SETTLED: &str = "\n\n";

/// The rewritten copy a `rewrite_file` transaction stages before publishing it.
///
/// While it is there the next start may put the claimed note back. Publishing moves it away, so
/// that same step takes this right away, and what is left of the transaction is litter whatever
/// the user does to the note afterwards. A rollback moves it back first.
pub(crate) const STAGED_REPLACEMENT: &str = "replacement.md";

/// Subdirectory holding the note `rewrite_file` claimed from the vault.
///
/// Its own filename is the one thing in a rewrite transaction we do not control — a note
/// can be named `replacement.md` or `origin` — so it lives a level below the transaction
/// directory's fixed top-level entries instead of beside them. See #31.
const CLAIMED_DIR: &str = "claimed";

/// The manifest whose presence is what authorizes replaying a directory move.
pub(crate) const DIRECTORY_MANIFEST: &str = "directory-move.json";

/// Private name used until a directory-move manifest is complete and durable.
const DIRECTORY_MANIFEST_TEMP: &str = "directory-move.json.tmp";

/// How the name of a [`NoteMove`] begins, beside the folders of the directory moves.
const NOTE_MOVE: &str = "note-move-";

/// Written before a moved note gets its name in its new folder, and removed when its old file is
/// gone: a start that finds this and both files, each as they were then, takes the move back.
///
/// Only on this machine, as the manifests are. On another one the old file may be about to go.
#[derive(Serialize, Deserialize)]
struct NoteMove {
    /// The folder of the vault that it is about.
    vault: OsString,
    source: OsString,
    destination: OsString,
    /// The hidden name that the finished copy has until it is published, and while it is taken back.
    staged: OsString,
    /// Where the old file may be put when the copy is published.
    claimed: [OsString; 2],
    source_hash: [u8; 32],
    copy_hash: [u8; 32],
}

#[derive(Clone)]
pub struct DirectoryRewrite {
    pub relative_path: PathBuf,
    pub before: Vec<u8>,
    pub after: Vec<u8>,
}

#[derive(Serialize, Deserialize)]
struct DirectoryMoveManifest {
    /// The folder of the vault that it is about, which earlier versions did not write.
    #[serde(default)]
    vault: Option<OsString>,
    source: PathBuf,
    destination: PathBuf,
    ownership_marker: String,
    ownership_token: String,
    rewrites: Vec<DirectoryMoveManifestRewrite>,
}

#[derive(Serialize, Deserialize)]
struct DirectoryMoveManifestRewrite {
    relative_path: PathBuf,
    before: Vec<u8>,
    after: Vec<u8>,
}

pub struct DirectoryRelocation {
    vault: PathBuf,
    source: PathBuf,
    destination: PathBuf,
    source_identity: Handle,
    rewrites: Vec<DirectoryRewrite>,
    transaction_dir: PathBuf,
    ownership_marker: String,
    ownership_token: String,
    /// Whether the manifest and the marker are still on disk.
    recorded: bool,
}

/// Something that a start could not finish, and left as it was for the next one.
#[derive(Debug)]
pub struct RecoveryFailure {
    pub message: String,
    pub paths: Vec<String>,
}

impl RecoveryFailure {
    fn at(path: &Path, error: impl std::fmt::Display) -> Self {
        Self {
            message: format!("{}: {error}", path.display()),
            paths: vec![path.to_string_lossy().into_owned()],
        }
    }
}

impl DirectoryRelocation {
    /// Drop the record that the next start would finish the move from, and its marker in the
    /// notebook. Nothing is left to finish once every note has its new category, and a note that
    /// changes after that could only make recovery refuse. This process can still roll back.
    pub fn forget_record(&mut self) -> Result<(), String> {
        // In this order: a record whose marker is gone counts as settled, and this one is not until
        // it is gone itself.
        cleanup_directory_manifest(&self.transaction_dir)
            .map_err(|error| format!("Could not finish the notebook move: {error}"))?;
        self.recorded = false;
        if let Err(error) = remove_ownership_marker(
            &self.destination,
            &self.ownership_marker,
            &self.ownership_token,
        ) {
            log::warn!("Could not remove the marker of a finished notebook move: {error}");
        }
        Ok(())
    }

    /// Whether the notebook is still the one this move put there. While `source_identity` is
    /// open, no other directory can have it.
    fn verify_owner(&self) -> Result<(), String> {
        if self.recorded {
            return verify_directory_owner(
                &self.destination,
                &self.source_identity,
                &self.ownership_marker,
                &self.ownership_token,
            );
        }
        match Handle::from_path(&self.destination) {
            Ok(identity) if identity == self.source_identity => Ok(()),
            Ok(_) => Err("directory identity changed".to_string()),
            Err(error) => Err(format!("could not identify directory owner: {error}")),
        }
    }

    pub fn rollback(self) -> Result<(), String> {
        if let Err(error) = self.verify_owner() {
            return Err(format!(
                "Repair required: notebook move rollback preserved an unowned destination: {error}"
            ));
        }
        let mut failures = self.rollback_rewrites();
        if let Err(error) = crate::durable::rename_new(&self.destination, &self.source) {
            failures.push(format!("could not restore notebook directory: {error}"));
        }
        if !failures.is_empty() {
            return Err(format!(
                "Repair required: notebook move rollback incomplete: {}",
                failures.join("; ")
            ));
        }
        if self.recorded {
            // The next start needs both the record and the marker to do anything, so one is enough.
            if let (Err(record), Err(marker)) = (
                cleanup_directory_manifest(&self.transaction_dir),
                remove_ownership_marker(
                    &self.source,
                    &self.ownership_marker,
                    &self.ownership_token,
                ),
            ) {
                return Err(format!(
                    "Repair required: the notebook move was taken back, but not its record: {record}; {marker}"
                ));
            }
        }
        Ok(())
    }

    fn rollback_rewrites(&self) -> Vec<String> {
        let mut failures = Vec::new();
        for rewrite in self.rewrites.iter().rev() {
            if let Err(error) = self.verify_owner() {
                failures.push(format!("destination ownership changed: {error}"));
                break;
            }
            let path = self.destination.join(&rewrite.relative_path);
            if let Err(error) = rewrite_file(&self.vault, &path, |current| {
                if current == rewrite.after {
                    Ok(rewrite.before.clone())
                } else if current == rewrite.before {
                    Ok(current.to_vec())
                } else {
                    Err("note changed during notebook-move rollback; it was preserved".to_string())
                }
            }) {
                failures.push(format!("{}: {error}", path.display()));
            }
        }
        failures
    }
}

/// Move a directory as one recoverable operation and durably rewrite its Markdown files.
///
/// A manifest is synced before the directory changes location. Until `forget_record` succeeds,
/// startup recovery can finish the destination rewrites without guessing which notes were
/// updated. Rollback only touches the directory whose identity was captured here.
pub fn relocate_directory(
    vault_root: &Path,
    source: &Path,
    destination: &Path,
    rewrites: Vec<DirectoryRewrite>,
) -> Result<DirectoryRelocation, String> {
    let vault = canonical_directory(vault_root, "vault path")?;
    let source = canonical_directory(source, "directory relocation source")?;
    if !source.starts_with(&vault) || source == vault {
        return Err("Directory relocation source must stay inside the active vault".to_string());
    }
    let destination_parent = destination
        .parent()
        .ok_or("Directory relocation destination must have a parent")?;
    let destination_parent = canonical_directory(
        destination_parent,
        "directory relocation destination parent",
    )?;
    if !destination_parent.starts_with(&vault) || destination_parent == vault {
        return Err(
            "Directory relocation destination must stay inside the active vault".to_string(),
        );
    }
    let destination_name = destination
        .file_name()
        .ok_or("Directory relocation destination must have a name")?;
    let destination = destination_parent.join(destination_name);
    // The move itself never takes a name that is in use. This only spares it the preparation, and
    // passes a name that is the folder's own in another case.
    if destination.exists() && !same_file::is_same_file(&source, &destination).unwrap_or(false) {
        return Err("Directory relocation destination already exists".to_string());
    }

    for rewrite in &rewrites {
        validate_directory_rewrite(&source, rewrite)?;
    }

    let source_identity = Handle::from_path(&source)
        .map_err(|error| format!("Could not identify directory relocation source: {error}"))?;
    let transaction_dir = create_manifest_dir(&vault)?;
    let ownership_token = transaction_dir
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or("Directory relocation transaction has no identity")?
        .to_string();
    let (before, after) = crate::durable::MOVE_MARKER;
    let ownership_marker = format!("{before}{ownership_token}{after}");
    if let Err(error) = create_ownership_marker(&source, &ownership_marker, &ownership_token) {
        let _ = remove_ownership_marker(&source, &ownership_marker, &ownership_token);
        let _ = fs::remove_dir(&transaction_dir);
        return Err(error);
    }
    let manifest = DirectoryMoveManifest {
        vault: Some(vault.as_os_str().into()),
        source: source
            .strip_prefix(&vault)
            .map_err(|error| error.to_string())?
            .to_path_buf(),
        destination: destination
            .strip_prefix(&vault)
            .map_err(|error| error.to_string())?
            .to_path_buf(),
        ownership_marker: ownership_marker.clone(),
        ownership_token: ownership_token.clone(),
        rewrites: rewrites
            .iter()
            .map(|rewrite| DirectoryMoveManifestRewrite {
                relative_path: rewrite.relative_path.clone(),
                before: rewrite.before.clone(),
                after: rewrite.after.clone(),
            })
            .collect(),
    };
    if let Err(error) = write_directory_manifest(&transaction_dir, &manifest) {
        // Its last step can fail with the manifest in place.
        let _ = cleanup_directory_manifest(&transaction_dir);
        let _ = remove_ownership_marker(&source, &ownership_marker, &ownership_token);
        return Err(error);
    }

    if let Err(error) = crate::durable::rename_new(&source, &destination) {
        let _ = cleanup_directory_manifest(&transaction_dir);
        let _ = remove_ownership_marker(&source, &ownership_marker, &ownership_token);
        return Err(if error.kind() == io::ErrorKind::AlreadyExists {
            "Another file or folder already has the notebook's new name".to_string()
        } else {
            format!(
                "Could not move notebook directory: {}",
                crate::durable::explain_rename(&error)
            )
        });
    }
    let transaction = DirectoryRelocation {
        vault,
        source,
        destination,
        source_identity,
        rewrites,
        transaction_dir,
        ownership_marker,
        ownership_token,
        recorded: true,
    };
    if let Err(error) = transaction.verify_owner() {
        return Err(match transaction.rollback() {
            Ok(()) => format!("Could not verify the moved notebook: {error}"),
            Err(rollback) => {
                format!("Repair required: could not verify the moved notebook: {error}. {rollback}")
            }
        });
    }
    for rewrite in &transaction.rewrites {
        let path = transaction.destination.join(&rewrite.relative_path);
        if let Err(error) = rewrite_file(&transaction.vault, &path, |current| {
            if current == rewrite.before || current == rewrite.after {
                Ok(rewrite.after.clone())
            } else {
                Err("The note changed while its notebook was moving".to_string())
            }
        }) {
            return match transaction.rollback() {
                Ok(()) => Err(format!("Could not rewrite moved notebook metadata: {error}")),
                Err(rollback) => Err(format!(
                    "Repair required: could not rewrite moved notebook metadata: {error}. {rollback}"
                )),
            };
        }
    }
    Ok(transaction)
}

/// Finish or take back what an app that died left half done. Returns how many notes were put back,
/// and what could not be recovered: as long as there is any of it, no note may be filed elsewhere,
/// because it can be one of those that are half moved.
///
/// Only nothing being there means that there is nothing to recover. What cannot be read is a
/// failure, and stays as it is for the next start or retry.
pub fn recover_interrupted(vault_root: &Path) -> (usize, Vec<RecoveryFailure>) {
    let vault = match crate::vault::path::canonicalize(vault_root, "vault path") {
        Ok(vault) => vault,
        Err(error) => return (0, vec![RecoveryFailure::at(vault_root, error)]),
    };
    let mut failures = Vec::new();
    if let Err(error) = crate::machine_local::migrate_relocation(&vault) {
        failures.push(RecoveryFailure::at(&vault, error));
    }
    let (records, unlisted) = recovery_records(&vault);
    let mut settled = unlisted.is_empty();
    failures.extend(unlisted);
    let (note_moves, notebook_moves): (Vec<_>, Vec<_>) = records.into_iter().partition(|record| {
        let name = record.file_name().unwrap_or_default();
        name.to_string_lossy().starts_with(NOTE_MOVE)
    });
    for record in note_moves {
        if let Err(error) = recover_note_move(&vault, &record) {
            settled = false;
            failures.push(RecoveryFailure::at(&record, error));
        }
    }
    let (restored, unswept) = sweep_staging(&vault, settled);
    // A note that is still in staging is missing from the notebook it belongs to.
    let whole = unswept.is_empty();
    failures.extend(unswept);
    for transaction in notebook_moves {
        failures.extend(recover_notebook_move(&vault, &transaction, whole).err());
    }
    (restored, failures)
}

/// Everything in the folder of this machine's records of moves, and what could not be listed.
fn recovery_records(vault: &Path) -> (Vec<PathBuf>, Vec<RecoveryFailure>) {
    let folder = match crate::machine_local::relocation_dir(vault) {
        Ok(folder) => folder,
        Err(error) => return (Vec::new(), vec![RecoveryFailure::at(vault, error)]),
    };
    let unread = |error| {
        let error = format!("could not look for interrupted moves: {error}");
        RecoveryFailure::at(&folder, error)
    };
    let mut records = Vec::new();
    let mut failures = Vec::new();
    match fs::read_dir(&folder) {
        Ok(entries) => {
            for entry in entries {
                match entry {
                    Ok(entry) => records.push(entry.path()),
                    Err(error) => failures.push(unread(error)),
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => failures.push(unread(error)),
    }
    (records, failures)
}

/// Complete a directory move that was interrupted after its durable manifest was written. `whole` is
/// false when a note may be missing from the notebook because it could not be put back from staging.
fn recover_notebook_move(
    vault: &Path,
    transaction_dir: &Path,
    whole: bool,
) -> Result<(), RecoveryFailure> {
    let name = transaction_dir.file_name().unwrap_or_default();
    if crate::durable::is_temporary_name(name) {
        // A copy on its way here from the vault, where the whole of it still is.
        // guard-allow weakened-guard: the attribute gives the reason, and fails once the call is gone
        #[expect(
            clippy::disallowed_methods,
            reason = "an unfinished copy that this app made of a record"
        )]
        let _ = fs::remove_dir_all(transaction_dir);
        return Ok(());
    }
    let manifest_path = transaction_dir.join(DIRECTORY_MANIFEST);
    match fs::metadata(&manifest_path) {
        // Before #61 the final manifest path was created before its bytes were
        // written. A process killed in that window had not started the directory
        // rename, so this zero-byte legacy residue authorizes no recovery work.
        Ok(metadata) if metadata.len() == 0 && metadata.is_file() => {
            let _ = cleanup_directory_manifest(transaction_dir);
            return Ok(());
        }
        Ok(_) => {}
        // Killed after reserving the directory but before the manifest became durable,
        // so no move was ever authorized and there is nothing to replay. Discard it,
        // or these accumulate for the life of the vault. `remove_dir` refuses to touch
        // a non-empty directory, so unknown contents are left for inspection rather
        // than deleted. The known temporary manifest is safe to remove: its private
        // name never authorizes recovery.
        Err(error) if is_absent(&error) => {
            let _ = fs::remove_file(transaction_dir.join(DIRECTORY_MANIFEST_TEMP));
            let _ = fs::remove_dir(transaction_dir);
            return Ok(());
        }
        Err(error) => {
            return Err(RecoveryFailure::at(
                &manifest_path,
                format!("could not look for a move manifest: {error}"),
            ));
        }
    }
    let remove_record = |manifest: &DirectoryMoveManifest| match &manifest.vault {
        Some(recorded) if is_of_another_copy(vault, recorded)? => Ok(()),
        _ => cleanup_directory_manifest(transaction_dir),
    };
    let mut affected_paths = vec![manifest_path.to_string_lossy().to_string()];
    let result = (|| {
        let bytes = fs::read(&manifest_path)
            .map_err(|error| format!("could not read move manifest: {error}"))?;
        let manifest: DirectoryMoveManifest = serde_json::from_slice(&bytes)
            .map_err(|error| format!("could not parse move manifest: {error}"))?;
        validate_relative_path(&manifest.source)?;
        validate_relative_path(&manifest.destination)?;
        let source = vault.join(&manifest.source);
        let destination = vault.join(&manifest.destination);
        affected_paths.push(source.to_string_lossy().to_string());
        affected_paths.push(destination.to_string_lossy().to_string());
        for rewrite in &manifest.rewrites {
            affected_paths.push(
                source
                    .join(&rewrite.relative_path)
                    .to_string_lossy()
                    .to_string(),
            );
            affected_paths.push(
                destination
                    .join(&rewrite.relative_path)
                    .to_string_lossy()
                    .to_string(),
            );
        }
        // Not through a link, which leads to a folder that is not the one that was moved.
        let is_marked = |root: &Path| {
            let marker = root.join(&manifest.ownership_marker);
            recorded_file(vault, &marker)?.map_or(Ok(false), |marker| {
                fs::read_to_string(marker)
                    .map(|token| token == manifest.ownership_token)
                    .map_err(|error| format!("could not read ownership marker: {error}"))
            })
        };
        let (root, use_after) = match (
            is_marked(&manifest.source)?,
            is_marked(&manifest.destination)?,
        ) {
            (true, false) => (source, false),
            (false, true) => (destination, true),
            // The move was finished or taken back, or the user has renamed or deleted the
            // notebook since. A folder that has its name now is another one.
            (false, false) => return remove_record(&manifest),
            // A name that changed only in case, where case makes no difference.
            (true, true) if same_file::is_same_file(&source, &destination).unwrap_or(false) => {
                (destination, true)
            }
            (true, true) => {
                return Err(
                    "source and destination state is ambiguous; both were preserved".to_string(),
                )
            }
        };
        let identity = Handle::from_path(&root)
            .map_err(|error| format!("could not identify recovery directory: {error}"))?;
        verify_directory_owner(
            &root,
            &identity,
            &manifest.ownership_marker,
            &manifest.ownership_token,
        )?;
        for rewrite in &manifest.rewrites {
            verify_directory_owner(
                &root,
                &identity,
                &manifest.ownership_marker,
                &manifest.ownership_token,
            )?;
            let Some(path) = recorded_file(&root, &rewrite.relative_path)? else {
                if whole {
                    // Deleted, renamed or moved away by the user since.
                    continue;
                }
                let path = root.join(&rewrite.relative_path);
                return Err(format!("{} could not be put back yet", path.display()));
            };
            rewrite_file(vault, &path, |current| {
                let target = if use_after {
                    &rewrite.after
                } else {
                    &rewrite.before
                };
                if current == rewrite.before || current == rewrite.after {
                    Ok(target.clone())
                } else if !use_after {
                    // Edited since, where it always was: there is nothing to finish.
                    Ok(current.to_vec())
                } else {
                    Err("note changed after the recorded notebook move".to_string())
                }
            })?;
        }
        // In the order of `forget_record`.
        remove_record(&manifest)?;
        if let Err(error) =
            remove_ownership_marker(&root, &manifest.ownership_marker, &manifest.ownership_token)
        {
            log::warn!("Could not remove the marker of a recovered notebook move: {error}");
        }
        Ok(())
    })();
    result.map_err(|error: String| {
        affected_paths.sort();
        affected_paths.dedup();
        RecoveryFailure {
            message: format!("{}: {error}", manifest_path.display()),
            paths: affected_paths,
        }
    })
}

/// The destructive filesystem seam for moving a Markdown note inside one vault.
///
/// The rewrite is derived from the source snapshot owned by this function. The
/// destination is create-new and synced before the unchanged source is claimed and
/// removed, so a concurrent autosave is never unlinked by path alone.
pub fn relocate_file<F>(
    vault_root: &Path,
    source: &Path,
    destination_dir: &Path,
    preferred_name: &OsStr,
    rewrite: F,
) -> Result<PathBuf, String>
where
    F: FnOnce(&[u8]) -> Result<Vec<u8>, String>,
{
    relocate_file_with_hook(
        vault_root,
        source,
        destination_dir,
        preferred_name,
        rewrite,
        |_| Ok(()),
    )
}

/// Durably rewrite one Markdown file without exposing a truncated or half-written note.
///
/// The replacement is synced before the source is claimed. The original is then kept in
/// the relocation recovery area until the replacement occupies the original path, which
/// also works on Windows where renaming over an existing file is not portable.
pub fn rewrite_file<F>(vault_root: &Path, source: &Path, rewrite: F) -> Result<(), String>
where
    F: FnOnce(&[u8]) -> Result<Vec<u8>, String>,
{
    let vault = canonical_directory(vault_root, "vault path")?;
    let source = validate_source(&vault, source)?;
    let mut source_file =
        File::open(&source).map_err(|error| format!("Could not open rewrite source: {error}"))?;
    let source_identity = Handle::from_file(
        source_file
            .try_clone()
            .map_err(|error| format!("Could not identify rewrite source: {error}"))?,
    )
    .map_err(|error| format!("Could not identify rewrite source: {error}"))?;
    let source_metadata = source_file
        .metadata()
        .map_err(|error| format!("Could not inspect rewrite source: {error}"))?;
    let mut source_bytes = Vec::new();
    source_file
        .read_to_end(&mut source_bytes)
        .map_err(|error| format!("Could not read rewrite source: {error}"))?;
    let source_hash = digest(&source_bytes);
    let output = rewrite(&source_bytes)?;
    let output_hash = digest(&output);

    let transaction_dir = create_staging_dir(&vault)?;
    let replacement = transaction_dir.join(STAGED_REPLACEMENT);
    let mut replacement_file = match crate::durable::create_private(&replacement) {
        Ok(file) => file,
        Err(error) => {
            let _ = fs::remove_dir(&transaction_dir);
            return Err(format!("Could not reserve rewrite replacement: {error}"));
        }
    };
    let replacement_identity = match Handle::from_file(
        replacement_file
            .try_clone()
            .map_err(|error| format!("Could not identify rewrite replacement: {error}"))?,
    ) {
        Ok(identity) => identity,
        Err(error) => {
            drop(replacement_file);
            let _ = fs::remove_file(&replacement);
            let _ = fs::remove_dir(&transaction_dir);
            return Err(format!("Could not identify rewrite replacement: {error}"));
        }
    };
    if let Err(error) = replacement_file
        .write_all(&output)
        .and_then(|_| replacement_file.set_permissions(source_metadata.permissions()))
        .and_then(|_| replacement_file.sync_all())
    {
        drop(replacement_file);
        return cleanup_before_claim_error(
            &replacement,
            &replacement_identity,
            &transaction_dir,
            format!("Could not publish rewritten note: {error}"),
        );
    }
    drop(replacement_file);

    let claimed_dir = transaction_dir.join(CLAIMED_DIR);
    if let Err(error) = fs::create_dir(&claimed_dir) {
        return cleanup_before_claim_error(
            &replacement,
            &replacement_identity,
            &transaction_dir,
            format!("Could not reserve space for the claimed rewrite source: {error}"),
        );
    }
    let recovery_source = claimed_dir.join(
        source
            .file_name()
            .unwrap_or_else(|| OsStr::new("recovery.md")),
    );
    // Record where the original came from *before* claiming it. Between the claim below
    // and the publish further down, these bytes exist nowhere else in the vault; if the
    // process dies in that window, this note is what lets `sweep_staging` put them back
    // rather than discard them.
    if let Err(error) = write_origin_marker(&transaction_dir, &vault, &source) {
        return cleanup_before_claim_error(
            &replacement,
            &replacement_identity,
            &transaction_dir,
            error,
        );
    }
    // guard-allow weakened-guard: the attribute gives the reason, and fails once the call is gone
    #[expect(
        clippy::disallowed_methods,
        reason = "the staging folder is this call's own"
    )]
    let claimed = fs::rename(&source, &recovery_source);
    if is_elsewhere(&claimed) {
        // Neither the claim nor the publication can be one step, so the note is replaced where it
        // is, as when it is saved.
        // guard-allow weakened-guard: the attribute gives the reason, and fails once the call is gone
        #[expect(
            clippy::disallowed_methods,
            reason = "the note is still in its place, so no only copy is in it"
        )]
        let _ = fs::remove_dir_all(&transaction_dir);
        ensure_unchanged(&source, &source_identity, &source_hash).map_err(|error| {
            format!("The note changed during rewrite, or could not be checked: it {error}")
        })?;
        // Windows replaces no file that is open.
        drop((source_file, source_identity));
        return crate::durable::replace(&source, &output, crate::durable::Mode::Shared)
            .map_err(|error| format!("Could not install rewritten note: {error}"));
    }
    if let Err(error) = claimed {
        return cleanup_before_claim_error(
            &replacement,
            &replacement_identity,
            &transaction_dir,
            format!("Could not claim rewrite source: {error}"),
        );
    }
    let put_back = |error: String| {
        let restore = restore_recovery_source(&recovery_source, &source);
        if restore.is_ok() {
            if let Err(error) = remove_owned_file(&replacement, &replacement_identity) {
                log::warn!("Could not remove the staged copy of a note: {error}");
            }
            cleanup_transaction_dir(&transaction_dir);
        }
        // Otherwise all of it stays, and the next start puts the note back.
        Err(format!(
            "{}{error}. Source recovery: {}",
            if restore.is_ok() {
                ""
            } else {
                "Repair required: "
            },
            result_summary(restore)
        ))
    };
    let claimed = source
        .parent()
        .map_or(Ok(()), sync_directory)
        .and_then(|_| sync_directory(&transaction_dir))
        .map_err(|error| format!("Could not sync claimed rewrite source: {error}"));
    if let Err(error) = claimed {
        return put_back(error);
    }
    #[cfg(all(test, unix))]
    tests::pause_if_crash_test_claimed(&vault);

    if let Err(error) = ensure_unchanged(&recovery_source, &source_identity, &source_hash) {
        return put_back(format!(
            "The note changed during rewrite, or could not be checked: it {error}"
        ));
    }
    // guard-allow weakened-guard: the attribute gives the reason, and fails once the call is gone
    #[expect(
        clippy::disallowed_methods,
        reason = "the claim above has freed the name. A note that another program puts there meanwhile is lost: #287"
    )]
    if let Err(error) = fs::rename(&replacement, &source) {
        return put_back(format!("Could not install rewritten note: {error}"));
    }
    let settled = source
        .parent()
        .map_or(Ok(()), sync_directory)
        .and_then(|_| sync_directory(&transaction_dir))
        .map_err(|error| format!("could not sync the rewritten note: {error}"))
        .and_then(|_| {
            ensure_unchanged(&source, &replacement_identity, &output_hash)
                .map_err(|error| format!("the installed rewrite {error}"))
        });
    if let Err(error) = settled {
        // Take the rewrite back, unless another writer already has the note.
        let taken_back =
            ensure_unchanged(&source, &replacement_identity, &output_hash).and_then(|_| {
                // guard-allow weakened-guard: the attribute gives the reason, and fails once the call is gone
                #[expect(
                    clippy::disallowed_methods,
                    reason = "the staging folder is this call's own"
                )]
                fs::rename(&source, &replacement)
                    .map_err(|error| format!("could not be taken back: {error}"))
            });
        return match taken_back {
            Ok(()) => put_back(format!("The note was not rewritten: {error}")),
            Err(rollback) => Err(format!(
                "Repair required: {error}. The rewritten note stays: it {rollback}"
            )),
        };
    }
    // The new text is in place and safe, so what is left of the old one is litter, which the next
    // start sweeps away when it cannot be removed here.
    if let Err(error) = remove_redundant_file(&recovery_source) {
        log::warn!("Could not remove the old copy of a rewritten note: {error}");
    }
    cleanup_transaction_dir(&transaction_dir);
    Ok(())
}

fn relocate_file_with_hook<F, H>(
    vault_root: &Path,
    source: &Path,
    destination_dir: &Path,
    preferred_name: &OsStr,
    rewrite: F,
    before_source_claim: H,
) -> Result<PathBuf, String>
where
    F: FnOnce(&[u8]) -> Result<Vec<u8>, String>,
    H: FnOnce(&Path) -> Result<(), String>,
{
    let vault = canonical_directory(vault_root, "vault path")?;
    let source = validate_source(&vault, source)?;
    let destination_dir = validate_destination(&vault, destination_dir)?;
    validate_preferred_name(preferred_name)?;

    let mut source_file = File::open(&source)
        .map_err(|error| format!("Could not open relocation source: {error}"))?;
    let source_identity = Handle::from_file(
        source_file
            .try_clone()
            .map_err(|error| format!("Could not identify relocation source: {error}"))?,
    )
    .map_err(|error| format!("Could not identify relocation source: {error}"))?;
    let source_metadata = source_file
        .metadata()
        .map_err(|error| format!("Could not inspect relocation source: {error}"))?;
    let mut source_bytes = Vec::new();
    source_file
        .read_to_end(&mut source_bytes)
        .map_err(|error| format!("Could not read relocation source: {error}"))?;
    let source_hash = digest(&source_bytes);
    let output = rewrite(&source_bytes)?;

    // Written in full before it gets its name: a note under its own name is never half written,
    // whatever stops the app.
    let transaction_dir = create_staging_dir(&vault)?;
    let claimed = [
        transaction_dir.join(
            source
                .file_name()
                .unwrap_or_else(|| OsStr::new("recovery.md")),
        ),
        // For a folder on another filesystem than the staging area.
        source.with_file_name(crate::durable::temporary_name()),
    ];
    let record = crate::machine_local::relocation_dir(&vault)
        .map(|folder| folder.join(format!("{NOTE_MOVE}{}.json", uuid::Uuid::new_v4())));
    let published = record.and_then(|record| {
        let (staged, identity) =
            write_beside(&destination_dir, &output, source_metadata.permissions())
                .map_err(|error| format!("Could not publish relocated note: {error}"))?;
        let copy_hash = digest(&output);
        let destination =
            publish_under_free_name(&staged, &destination_dir, preferred_name, |destination| {
                let relative =
                    |path: &Path| path.strip_prefix(&vault).unwrap_or(path).as_os_str().into();
                write_note_move(
                    &record,
                    &NoteMove {
                        vault: vault.as_os_str().into(),
                        source: relative(&source),
                        destination: relative(destination),
                        staged: relative(&staged),
                        claimed: claimed.each_ref().map(|path| relative(path)),
                        source_hash,
                        copy_hash,
                    },
                )
            })
            .map_err(|error| {
                // In the order of `recover_note_move`.
                if matches!(fs::remove_file(&record), Err(error) if !is_absent(&error)) {
                    log::warn!("Could not remove the record of a note move that failed");
                } else {
                    let _ = fs::remove_file(&staged);
                }
                format!("Could not reserve relocation destination: {error}")
            })?;
        Ok((destination, identity, copy_hash, staged, record))
    });
    let (destination, destination_identity, copy_hash, staged, record) = match published {
        Ok(published) => published,
        Err(error) => {
            let _ = fs::remove_dir(&transaction_dir);
            return Err(error);
        }
    };
    // The next start needs the record as long as the copy is there beside the source, under either
    // of its names.
    let forget_if_taken_back = || {
        if [&destination, &staged].map(|path| path.try_exists().ok()) == [Some(false); 2] {
            let _ = fs::remove_file(&record);
        }
    };
    let remove_copy = || {
        crate::durable::remove_through(&destination, &staged, |copy| {
            ensure_unchanged(copy, &destination_identity, &copy_hash).map_err(io::Error::other)?;
            Ok(true)
        })
        .map_err(|error| error.to_string())
    };
    let take_back = |error| {
        let result = match remove_copy() {
            Ok(_) => error,
            Err(cleanup) => format!(
                "{error}; a recovery copy remains at {} because cleanup failed: {cleanup}",
                destination.display()
            ),
        };
        forget_if_taken_back();
        let _ = fs::remove_dir(&transaction_dir);
        Err(result)
    };
    if let Err(error) = sync_directory(&destination_dir) {
        return take_back(format!("Could not sync relocation destination: {error}"));
    }

    if let Err(error) = before_source_claim(&source) {
        return take_back(error);
    }

    let [mut recovery_source, beside] = claimed;
    // guard-allow weakened-guard: the attribute gives the reason, and fails once the call is gone
    #[expect(
        clippy::disallowed_methods,
        reason = "the staging folder is this call's own"
    )]
    let mut claimed = fs::rename(&source, &recovery_source);
    if is_elsewhere(&claimed) {
        recovery_source = beside;
        // guard-allow weakened-guard: the attribute gives the reason, and fails once the call is gone
        #[expect(clippy::disallowed_methods, reason = "the temporary name is new")]
        let aside = fs::rename(&source, &recovery_source);
        claimed = aside;
    }
    if let Err(error) = claimed {
        return take_back(format!("Could not claim relocation source: {error}"));
    }
    let verified = source
        .parent()
        .map_or(Ok(()), sync_directory)
        .map_err(|error| format!("Could not sync claimed source location: {error}"))
        .and_then(|_| {
            ensure_unchanged(&recovery_source, &source_identity, &source_hash).map_err(|error| {
                format!("The note changed during relocation, or could not be checked: it {error}")
            })
        });
    if let Err(error) = verified {
        let restore = restore_recovery_source(&recovery_source, &source);
        // Never both: without the source, the next start needs the record and the destination.
        let cleanup = match &restore {
            Ok(()) => remove_copy().map(drop),
            Err(_) => Err("skipped, because the source was not recovered".to_string()),
        };
        forget_if_taken_back();
        let _ = fs::remove_dir(&transaction_dir);
        return match (restore, cleanup) {
            (Ok(()), Ok(())) => Err(format!("{error}; the current source was preserved")),
            (restore, cleanup) => Err(format!(
                "Repair required: {error}. Source recovery: {}. Destination cleanup: {}. Recovery artifact: {}",
                result_summary(restore),
                result_summary(cleanup),
                recovery_source.display()
            )),
        };
    }

    // The note is safe at its new place, so the claimed source is litter, which the next start
    // removes by the record when it cannot be removed here.
    if let Err(error) = remove_redundant_file(&recovery_source) {
        log::warn!("Could not remove the old copy of a relocated note: {error}");
    } else if let Err(error) = fs::remove_file(&record) {
        log::warn!("Could not remove the record of a finished note move: {error}");
    }
    let _ = fs::remove_dir(&transaction_dir);
    Ok(destination)
}

/// Check that a file is still the one this process put there or took, with the same bytes.
fn ensure_unchanged(path: &Path, identity: &Handle, hash: &[u8; 32]) -> Result<(), String> {
    let mut bytes = Vec::new();
    let current = File::open(path)
        .and_then(|mut file| {
            file.read_to_end(&mut bytes)?;
            Handle::from_file(file)
        })
        .map_err(|error| format!("could not be verified: {error}"))?;
    if &current != identity || &digest(&bytes) != hash {
        return Err("was replaced or changed by another writer".to_string());
    }
    Ok(())
}

fn canonical_directory(path: &Path, label: &str) -> Result<PathBuf, String> {
    let metadata =
        fs::symlink_metadata(path).map_err(|error| format!("Invalid {label}: {error}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(format!("{label} must be a real directory"));
    }
    crate::vault::path::canonicalize(path, label)
}

fn validate_source(vault: &Path, source: &Path) -> Result<PathBuf, String> {
    let metadata = fs::symlink_metadata(source)
        .map_err(|error| format!("Invalid relocation source: {error}"))?;
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || source.extension().and_then(OsStr::to_str) != Some("md")
    {
        return Err("Relocation source must be a real Markdown file".to_string());
    }
    let source = crate::vault::path::canonicalize(source, "relocation source")?;
    if !source.starts_with(vault) || source == vault {
        return Err("Relocation source must stay inside the active vault".to_string());
    }
    Ok(source)
}

fn validate_destination(vault: &Path, destination: &Path) -> Result<PathBuf, String> {
    let destination = canonical_directory(destination, "relocation destination")?;
    let relative = destination
        .strip_prefix(vault)
        .map_err(|_| "Relocation destination must stay inside the active vault".to_string())?;
    let first = relative.components().next();
    let category = match first {
        Some(Component::Normal(name)) => crate::vault::para::ParaCategory::ALL
            .into_iter()
            .any(|candidate| name == OsStr::new(candidate.folder_name())),
        _ => false,
    };
    let holding = relative == Path::new(".helixnotes").join(crate::vault::para::UNFILED_DIR);
    let trash = relative == Path::new(".helixnotes").join("trash");
    if !category && !holding && !trash {
        return Err(
            "Relocation destination must be inside a PARA category, the Holding Area, or Trash"
                .to_string(),
        );
    }
    Ok(destination)
}

fn validate_preferred_name(name: &OsStr) -> Result<(), String> {
    let mut components = Path::new(name).components();
    if !matches!(components.next(), Some(Component::Normal(_)))
        || components.next().is_some()
        || Path::new(name).extension().and_then(OsStr::to_str) != Some("md")
    {
        return Err("Relocation filename must be a single Markdown filename".to_string());
    }
    Ok(())
}

/// Whether this transaction directory carries the manifest that authorizes replaying it.
pub(crate) fn is_manifest_transaction(transaction_dir: &Path) -> Result<bool, String> {
    match fs::metadata(transaction_dir.join(DIRECTORY_MANIFEST)) {
        Ok(_) => Ok(true),
        Err(error) if is_absent(&error) => Ok(false),
        Err(error) => Err(format!("could not look for a move manifest: {error}")),
    }
}

/// Whether a rename failed because the two folders are on different filesystems: a mounted one or
/// another drive can be anywhere in a vault, and also hold only the app's own folder.
fn is_elsewhere(renamed: &io::Result<()>) -> bool {
    matches!(renamed, Err(error) if error.kind() == io::ErrorKind::CrossesDevices)
}

/// Write a whole file under a temporary name into the folder where it is to get its own, because
/// no other folder is sure to be on the same filesystem.
fn write_beside(
    destination_dir: &Path,
    bytes: &[u8],
    permissions: fs::Permissions,
) -> io::Result<(PathBuf, Handle)> {
    let path = destination_dir.join(crate::durable::temporary_name());
    let written = crate::durable::create_private(&path).and_then(|mut file| {
        file.write_all(bytes)?;
        file.set_permissions(permissions)?;
        file.sync_all()?;
        Handle::from_file(file)
    });
    match written {
        Ok(identity) => Ok((path, identity)),
        Err(error) => {
            let _ = fs::remove_file(&path);
            Err(error)
        }
    }
}

/// Move a whole file into a directory on the same filesystem, under its preferred name or the first
/// numbered one that is free. `before` is told each name before it is tried.
fn publish_under_free_name(
    source: &Path,
    destination_dir: &Path,
    preferred_name: &OsStr,
    mut before: impl FnMut(&Path) -> io::Result<()>,
) -> io::Result<PathBuf> {
    let preferred = Path::new(preferred_name);
    let stem = preferred.file_stem().unwrap_or_else(|| OsStr::new("note"));
    let extension = preferred.extension();
    for suffix in 0usize.. {
        let filename = if suffix == 0 {
            preferred_name.to_owned()
        } else {
            let mut value = OsString::from(stem);
            value.push(format!(" {suffix}"));
            if let Some(extension) = extension {
                value.push(".");
                value.push(extension);
            }
            value
        };
        let destination = destination_dir.join(filename);
        if destination.try_exists()? {
            continue;
        }
        before(&destination)?;
        match crate::durable::publish_new(source, &destination) {
            Ok(()) => return Ok(destination),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    unreachable!("the filename suffix space is effectively unbounded")
}

/// Whether `publish_under_free_name` can give a file this name.
fn is_name_for(name: &OsStr, preferred_name: &OsStr) -> bool {
    let (name, preferred) = (Path::new(name), Path::new(preferred_name));
    let stem = |path: &Path| {
        path.file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
    };
    let (Some(stem), Some(preferred_stem)) = (stem(name), stem(preferred)) else {
        return false;
    };
    let number = stem.strip_prefix(&preferred_stem);
    name.extension() == preferred.extension()
        && number.is_some_and(|number| {
            let digits = number.strip_prefix(' ');
            number.is_empty()
                || digits.is_some_and(|digits| {
                    !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
                })
        })
}

/// Whether a directory has a file with these bytes under a name that they could have been given.
fn is_published(bytes: &[u8], directory: &Path, preferred_name: &OsStr) -> io::Result<bool> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if is_name_for(&entry.file_name(), preferred_name)
            // Not of what a symlink leads to, which may be the stranded file.
            && entry.file_type()?.is_file()
            && entry.metadata()?.len() == bytes.len() as u64
            && fs::read(entry.path())? == bytes
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Put a note that an interrupted operation left behind into a directory, under its preferred name
/// or the first numbered one that is free.
///
/// An attempt that was cut short may have put it there and not removed it here. Then only that is
/// left to do, because another copy would be a second note with the same id.
pub(crate) fn rescue_note(
    source: &Path,
    destination_dir: &Path,
    preferred_name: &OsStr,
) -> Result<(), String> {
    let bytes =
        fs::read(source).map_err(|error| format!("Could not read a stranded note: {error}"))?;
    if is_published(&bytes, destination_dir, preferred_name)
        .map_err(|error| format!("Could not look for a rescued note: {error}"))?
    {
        return finish_rescue(source, destination_dir);
    }
    let reserve_error = |error| format!("Could not reserve relocation destination: {error}");
    match publish_under_free_name(source, destination_dir, preferred_name, |_| Ok(())) {
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {}
        Err(error) => return Err(reserve_error(error)),
    }
    let (copy, identity) = fs::metadata(source)
        .and_then(|metadata| write_beside(destination_dir, &bytes, metadata.permissions()))
        .map_err(|error| format!("Could not copy a note to its folder: {error}"))?;
    let destination = publish_under_free_name(&copy, destination_dir, preferred_name, |_| Ok(()))
        .map_err(|error| {
        let _ = fs::remove_file(&copy);
        reserve_error(error)
    })?;
    finish_rescue(source, destination_dir).map_err(|error| {
        // Only while the note is still where it came from: its copy may be all there is.
        let taken_back = crate::durable::remove_if(&destination, |copy| {
            ensure_unchanged(copy, &identity, &digest(&bytes)).map_err(io::Error::other)?;
            same_bytes(source, copy).map_err(io::Error::other)
        });
        let cleanup = match taken_back {
            Ok(true) => return error,
            Ok(false) => "the two are not the same".to_string(),
            Err(cleanup) => cleanup.to_string(),
        };
        format!(
            "{error}; its copy remains at {} because it could not be taken back: {cleanup}",
            destination.display()
        )
    })
}

/// Remove a stranded note once its published copy is sure to stay. No other program writes to it: it
/// is in a folder of the app, or has a hidden name that the app gave it.
fn finish_rescue(source: &Path, destination_dir: &Path) -> Result<(), String> {
    sync_directory(destination_dir)
        .map_err(|error| format!("Could not sync relocation destination: {error}"))?;
    remove_redundant_file(source)
        .map_err(|error| format!("Could not remove {}: {error}", source.display()))
}

/// Replace the record, which nothing needs while the note does not have the name in it.
fn write_note_move(path: &Path, record: &NoteMove) -> io::Result<()> {
    if path.try_exists()? {
        fs::remove_file(path)?;
    }
    let mut file = crate::durable::create_private(path)?;
    file.write_all(&serde_json::to_vec(record)?)?;
    file.sync_all()?;
    path.parent().map_or(Ok(()), sync_directory)
}

/// Take back a move that the app died in while the note had both its files. A file that is not as
/// the move left it, or is in a folder that is a link now, is the user's: then both stay.
fn recover_note_move(vault: &Path, record_path: &Path) -> Result<(), String> {
    let bytes = fs::read(record_path).map_err(|error| format!("could not read it: {error}"))?;
    let remove_file =
        || fs::remove_file(record_path).map_err(|error| format!("could not remove it: {error}"));
    let record: NoteMove = match serde_json::from_slice(&bytes) {
        Ok(record) => record,
        // Another version of the app wrote it.
        Err(error) if error.is_data() => return Err(format!("could not understand it: {error}")),
        // It is whole before the note gets its name, so one that is cut short stands for nothing.
        Err(_) => return remove_file(),
    };
    let is_shared = is_of_another_copy(vault, &record.vault)?;
    let remove_record = || if is_shared { Ok(()) } else { remove_file() };
    let source = recorded_file(vault, Path::new(&record.source))?;
    let destination = recorded_file(vault, Path::new(&record.destination))?;
    let staged = recorded_file(vault, Path::new(&record.staged))?;
    let is_same_file = |one: &Path, other: &Path| {
        same_file::is_same_file(one, other)
            .map_err(|error| format!("could not compare its files: {error}"))
    };
    if let Some(staged) = staged {
        let is_copy = is_as_written(&staged, &record.copy_hash)?;
        // Without a rename that never replaces, the copy has both names for a moment.
        let published = match &destination {
            Some(destination) => is_same_file(&staged, destination)?,
            None => false,
        };
        if !published {
            // The app died before the copy got its name, or while it took the copy back. Then the old
            // file can still be where it was claimed.
            for claimed in &record.claimed {
                if let Some(claimed) = recorded_file(vault, Path::new(claimed))? {
                    put_back(vault, &claimed, Path::new(&record.source))?;
                }
            }
            if !is_copy {
                // Another program changed it just before it was taken back, and only it has that text.
                put_back(vault, &staged, Path::new(&record.destination))?;
                return remove_record();
            }
            if is_shared {
                return Ok(());
            }
            // First, because once the staged file is gone, the next start would take whatever has
            // the name of the copy for it.
            remove_record()?;
            return remove_redundant_file(&staged);
        }
        // The file keeps its other name, whatever its text is now.
        remove_redundant_file(&staged)?;
    }
    // Through the name that the record has for it, which is free now.
    let take_back = |destination: &Path| {
        let staged = Path::new(&record.staged).file_name().unwrap_or_default();
        crate::durable::remove_through(destination, &destination.with_file_name(staged), |copy| {
            is_as_written(copy, &record.copy_hash).map_err(io::Error::other)
        })
        .map_err(|error| format!("could not take back the copy: {error}"))
    };
    for claimed in &record.claimed {
        let Some(claimed) = recorded_file(vault, Path::new(claimed))? else {
            continue;
        };
        if is_as_written(&claimed, &record.source_hash)? {
            // It was moved: its text is at the new place, or was, until the user changed that.
            remove_redundant_file(&claimed)?;
            continue;
        }
        // Another program changed it just before it was claimed, and only it has that text. The
        // copy has the text from before.
        if let Some(destination) = &destination {
            if is_as_written(destination, &record.copy_hash)? {
                take_back(destination)?;
            }
        }
        put_back(vault, &claimed, Path::new(&record.source))?;
        return remove_record();
    }
    if let (Some(source), Some(destination)) = (source, destination) {
        // They can be one file, by a hard link or a mounted folder.
        if !is_same_file(&source, &destination)?
            && is_as_written(&source, &record.source_hash)?
            && is_as_written(&destination, &record.copy_hash)?
        {
            take_back(&destination)?;
            destination
                .parent()
                .map_or(Ok(()), sync_directory)
                .map_err(|error| format!("could not sync the folder of its copy: {error}"))?;
        }
    }
    remove_record()
}

/// Whether a record is about another copy of this vault that is still there. A copied folder has the
/// identity of the first one, and so the same place for its records. What is done here for a record
/// has to be done there too, so it stays.
fn is_of_another_copy(vault: &Path, recorded: &OsStr) -> Result<bool, String> {
    let recorded = Path::new(recorded);
    let identity = |vault: &Path| fs::read(vault.join(".helixnotes").join("vault_id"));
    let is_copy = same_file::is_same_file(vault, recorded).and_then(|same| {
        // Not when another vault has taken the place of one that was renamed.
        Ok(!same && identity(vault)? == identity(recorded)?)
    });
    match is_copy {
        Err(error) if is_absent(&error) => Ok(false),
        is_copy => is_copy
            .map_err(|error| format!("could not look at the vault that it is about: {error}")),
    }
}

/// What is at a path that the app recorded in the vault.
enum Recorded {
    Real(PathBuf, fs::Metadata),
    /// It, or a folder on the way, is a link now, wherever that leads.
    Linked,
    Gone,
}

/// Look at a recorded path without following a link: what is behind one is not the app's, and may
/// be outside the vault. Not knowing is an error.
fn find_recorded(vault: &Path, relative: &Path) -> Result<Recorded, String> {
    validate_relative_path(relative)?;
    let mut path = vault.to_path_buf();
    let mut found = None;
    for component in relative.components() {
        path.push(component);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if is_absent(&error) => return Ok(Recorded::Gone),
            Err(error) => return Err(format!("could not look at {}: {error}", path.display())),
        };
        // Also of a junction.
        if metadata.file_type().is_symlink() {
            return Ok(Recorded::Linked);
        }
        found = Some(metadata);
    }
    Ok(found.map_or(Recorded::Gone, |metadata| Recorded::Real(path, metadata)))
}

/// The file at a recorded path, if there is a real one that no link leads to.
fn recorded_file(vault: &Path, relative: &Path) -> Result<Option<PathBuf>, String> {
    Ok(match find_recorded(vault, relative)? {
        Recorded::Real(path, metadata) if metadata.is_file() => Some(path),
        _ => None,
    })
}

/// Whether nothing is there. Any other error means that this is not known.
fn is_absent(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

fn is_as_written(path: &Path, hash: &[u8; 32]) -> Result<bool, String> {
    let bytes =
        fs::read(path).map_err(|error| format!("could not read {}: {error}", path.display()))?;
    Ok(&digest(&bytes) == hash)
}

/// Staging area for note bytes on their way into the vault. Stays *inside* the vault
/// because publishing a rewritten note is `fs::rename(staged, note)`, which requires both
/// paths on one filesystem; a machine-local staging area would fail with `EXDEV` for any
/// vault on a separate partition or mount. A folder inside the vault can be one as well, and a
/// note there is claimed or replaced without this area.
///
/// Leaving these bytes in a synced folder is safe because nothing replays them: recovery
/// acts only on a `directory-move.json` manifest, and those are machine-local. Whatever a
/// crash leaves behind here is inert, and `sweep_staging` clears it on the next open.
fn create_staging_dir(vault: &Path) -> Result<PathBuf, String> {
    let app_data = vault.join(".helixnotes");
    let metadata = fs::symlink_metadata(&app_data)
        .map_err(|error| format!("Invalid vault app-data directory: {error}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("Vault app-data directory must be a real directory".to_string());
    }
    let staging_root = app_data.join(STAGING_DIR);
    fs::create_dir_all(&staging_root)
        .map_err(|error| format!("Could not create note staging directory: {error}"))?;
    let staging_root = canonical_directory(&staging_root, "note staging directory")?;
    if !staging_root.starts_with(vault) {
        return Err("Note staging directory escaped the active vault".to_string());
    }
    reserve_transaction(&staging_root)
}

/// Directory for a single directory-move manifest, on this machine only.
///
/// Manifests are the one piece of relocation state that is ever *replayed*, which is
/// precisely why they must not travel with the vault: replaying another machine's
/// in-flight move is the data loss this machinery exists to prevent.
fn create_manifest_dir(vault: &Path) -> Result<PathBuf, String> {
    reserve_transaction(&crate::machine_local::relocation_dir(vault)?)
}

fn reserve_transaction(root: &Path) -> Result<PathBuf, String> {
    loop {
        let transaction = root.join(uuid::Uuid::new_v4().to_string());
        match fs::create_dir(&transaction) {
            Ok(()) => return Ok(transaction),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!(
                    "Could not reserve relocation recovery path: {error}"
                ))
            }
        }
    }
}

/// Records the claimed note's location *relative to the vault root*.
///
/// Relative, not absolute, because staging sits inside the vault and therefore travels
/// with it: an absolute path recorded on one machine names nothing on another, and
/// restoring to it would write outside that machine's vault entirely.
///
/// It ends in a line break. Without one it is from an app version that could remove
/// [`STAGED_REPLACEMENT`] while the claimed note was still the only copy.
fn write_origin_marker(transaction_dir: &Path, vault: &Path, source: &Path) -> Result<(), String> {
    let relative = source
        .strip_prefix(vault)
        .map_err(|_| "The rewrite source escaped the active vault".to_string())?;
    validate_relative_path(relative)?;
    let path = transaction_dir.join(ORIGIN_MARKER);
    // guard-allow weakened-guard: the attribute gives the reason, and fails once the call is gone
    #[expect(
        clippy::disallowed_methods,
        reason = "the staging folder is this call's own"
    )]
    let mut file = File::create(&path)
        .map_err(|error| format!("Could not record the rewrite source location: {error}"))?;
    let recorded = relative
        .to_str()
        .ok_or("Vault paths must be valid UTF-8 to be recoverable")?
        // Another system may read it.
        .replace(std::path::MAIN_SEPARATOR, "/");
    file.write_all(format!("{recorded}\n").as_bytes())
        .and_then(|_| file.sync_all())
        .map_err(|error| format!("Could not record the rewrite source location: {error}"))?;
    sync_directory(transaction_dir)
        .map_err(|error| format!("Could not sync the rewrite source location: {error}"))
}

/// Clear the staging area left behind by an interrupted note rewrite, restoring any note
/// whose only copy is the staged one.
///
/// Runs before notebook moves are recovered, so that they find a complete tree, and after note
/// moves, which may need a file from here. `settled` is false when one of them was not recovered.
///
/// A staged file is never replayed — only a `directory-move.json` manifest authorizes
/// that, and those are machine-local — but it may still be the sole copy of a note. The
/// `origin` marker says where it came from. It is the only copy when the replacement was not
/// published, also when another note has taken its place since. Otherwise it is a stale
/// duplicate, also when the user has deleted or renamed the note since. One that may be either goes
/// to the trash when its note is elsewhere in the vault.
fn sweep_staging(vault: &Path, settled: bool) -> (usize, Vec<RecoveryFailure>) {
    let mut restored = 0;
    let mut failures = Vec::new();
    let staging = match app_folder(vault, STAGING_DIR) {
        Ok(Some(staging)) => staging,
        Ok(None) => return (0, failures),
        Err(error) => return (0, vec![RecoveryFailure::at(vault, error)]),
    };
    let unread = |error| {
        let error = format!("could not look for notes that wait here: {error}");
        RecoveryFailure::at(&staging, error)
    };
    let entries = match fs::read_dir(&staging) {
        Ok(entries) => entries,
        Err(error) => return (0, vec![unread(error)]),
    };
    for entry in entries {
        let found = entry.and_then(|entry| Ok((entry.file_type()?, entry)));
        let transaction_dir = match found {
            // What has another kind of name is not the app's.
            Ok((kind, entry)) if kind.is_dir() && is_transaction(&entry.file_name()) => {
                entry.path()
            }
            Ok(_) => continue,
            Err(error) => {
                failures.push(unread(error));
                continue;
            }
        };
        match restore_staged_note(vault, &transaction_dir, settled) {
            Ok(true) => restored += 1,
            Ok(false) => {}
            Err(error) => {
                // Leave the whole transaction alone: the bytes may still be the only copy,
                // and deleting them to tidy up is the one unacceptable outcome.
                let error = format!("could not put back the note that waits here: {error}");
                failures.push(RecoveryFailure::at(&transaction_dir, error));
                continue;
            }
        }
        if let Err(error) = discard_transaction(&transaction_dir) {
            let error = format!("could not remove an old copy of a note: {error}");
            failures.push(RecoveryFailure::at(&transaction_dir, error));
        }
    }
    let _ = fs::remove_dir(&staging);
    (restored, failures)
}

/// Remove what is left of a settled transaction, in an order in which no part of it can look like
/// one that still has to be put back.
fn discard_transaction(transaction_dir: &Path) -> Result<(), String> {
    let gone = |removed: io::Result<()>| {
        removed.or_else(|error| {
            if is_absent(&error) {
                Ok(())
            } else {
                Err(error)
            }
        })
    };
    let marked = mark_settled(transaction_dir);
    let withdrawn = gone(fs::remove_file(transaction_dir.join(STAGED_REPLACEMENT)));
    if withdrawn.is_ok() {
        remove_own_files(transaction_dir)?;
    }
    let settled = marked.and(withdrawn.map_err(|error| error.to_string()));
    if settled.is_err() && is_there(transaction_dir)? {
        return settled;
    }
    Ok(())
}

/// Remove a transaction folder with the files that the app put in it, which it knows by name. Another
/// file stays, and the marker with it. What cannot be removed waits for the next start.
fn remove_own_files(transaction_dir: &Path) -> Result<(), String> {
    let marker = transaction_dir.join(ORIGIN_MARKER);
    let recorded = read_marker(&marker)?;
    let note = Path::new(recorded.trim_end_matches('\n')).file_name();
    let claimed = transaction_dir.join(CLAIMED_DIR);
    if let Some(note) = note {
        let _ = fs::remove_file(claimed.join(note));
        if !is_current(&recorded) {
            let _ = fs::remove_file(transaction_dir.join(note));
        }
    }
    let _ = fs::remove_dir(&claimed);
    let unread = |error| format!("could not look at what is left of it: {error}");
    let mut is_empty = true;
    for entry in fs::read_dir(transaction_dir).map_err(unread)? {
        let entry = entry.map_err(unread)?;
        if crate::durable::is_temporary_name(&entry.file_name()) {
            let _ = fs::remove_file(entry.path());
        } else if entry.path() != marker {
            is_empty = false;
        }
    }
    if is_empty {
        let _ = fs::remove_file(marker);
        let _ = fs::remove_dir(transaction_dir);
    }
    Ok(())
}

/// Refuse a transaction with a link or an unknown folder in it. The app makes none there, and a note
/// can lead through one, or it can lead to files outside, so nothing in it is touched.
fn ensure_no_way_out(transaction_dir: &Path) -> Result<(), String> {
    let claimed = transaction_dir.join(CLAIMED_DIR);
    for folder in [transaction_dir, &claimed] {
        let entries = match fs::read_dir(folder) {
            Ok(entries) => entries,
            Err(error) if is_absent(&error) => continue,
            Err(error) => return Err(format!("could not look at what is in it: {error}")),
        };
        for entry in entries {
            let found = entry.and_then(|entry| Ok((entry.file_type()?, entry.path())));
            let (kind, path) =
                found.map_err(|error| format!("could not look at what is in it: {error}"))?;
            if !(kind.is_file() || kind.is_dir() && path == claimed) {
                return Err(format!("the app did not put {} there", path.display()));
            }
        }
    }
    Ok(())
}

/// What the marker says. Nothing is there when the app died before it wrote it.
fn read_marker(marker: &Path) -> Result<String, String> {
    match fs::read_to_string(marker) {
        Ok(recorded) => Ok(recorded),
        Err(error) if is_absent(&error) => Ok(String::new()),
        Err(error) => Err(format!("could not read where it belongs: {error}")),
    }
}

/// Whether a marker is this version's and not an earlier one's, which this version may have settled.
fn is_current(recorded: &str) -> bool {
    recorded.ends_with('\n') && !recorded.ends_with(SETTLED)
}

/// Only the note at its place tells that the transaction of an earlier version is stale, and the
/// user can move that note before the next start. So the marker says it before anything is removed.
fn mark_settled(transaction_dir: &Path) -> Result<(), String> {
    let marker = transaction_dir.join(ORIGIN_MARKER);
    match fs::read_to_string(&marker) {
        Ok(recorded) if !recorded.ends_with('\n') => crate::durable::replace(
            &marker,
            format!("{recorded}{SETTLED}").as_bytes(),
            crate::durable::Mode::Shared,
        ),
        Err(error) if !is_absent(&error) => Err(error.to_string()),
        _ => Ok(()),
    }
}

fn is_transaction(name: &OsStr) -> bool {
    name.to_str()
        .is_some_and(|name| uuid::Uuid::try_parse(name).is_ok())
}

/// Put a staged note back if these bytes are its only copy. Returns whether it restored one.
///
/// The origin is resolved against *this* vault rather than trusted as written, so a
/// transaction that arrived from another machine can only ever write inside this vault.
fn restore_staged_note(
    vault_root: &Path,
    transaction_dir: &Path,
    settled: bool,
) -> Result<bool, String> {
    ensure_no_way_out(transaction_dir)?;
    let recorded = read_marker(&transaction_dir.join(ORIGIN_MARKER))?;
    if recorded.ends_with(SETTLED) {
        return Ok(false);
    }
    let relative = PathBuf::from(recorded.strip_suffix('\n').unwrap_or(&recorded));
    if relative.as_os_str().is_empty() {
        // The app died before it had written the path, and so before it claimed the note. Or this is
        // the old file of a note that was moved, which is safe at its new place.
        ensure_nothing_claimed(transaction_dir)?;
        if !settled {
            return Err("it may be from a move that is not recovered yet".to_string());
        }
        return Ok(false);
    }
    validate_relative_path(&relative)?;
    let Some(name) = relative.file_name() else {
        return Ok(false);
    };
    // An earlier version could leave the only copy without a replacement beside it, so there the
    // note being absent has to do for an answer.
    let earlier_version = !is_current(&recorded);
    let stale = if earlier_version {
        recorded_file(vault_root, &relative)?.is_some()
    } else {
        !is_there(&transaction_dir.join(STAGED_REPLACEMENT))?
    };
    if stale {
        return Ok(false);
    }
    // The claimed original lives under `claimed/` as of #31; a transaction staged by a
    // binary built before that fix used the transaction directory directly. Try the
    // current layout first and fall back to the old one, so a rewrite interrupted just
    // before an upgrade still recovers instead of being silently swept away below.
    let mut staged = recorded_file(transaction_dir, &Path::new(CLAIMED_DIR).join(name))?;
    if staged.is_none() {
        ensure_nothing_claimed(transaction_dir)?;
        if earlier_version {
            staged = recorded_file(transaction_dir, Path::new(name))?;
        }
    }
    let Some(staged) = staged else {
        return Ok(false);
    };
    if let Some(origin) = recorded_file(vault_root, &relative)? {
        if same_bytes(&origin, &staged)? {
            return Ok(false);
        }
    }
    match find_note_of(vault_root, &staged)? {
        Found::No => {}
        Found::InTrash => return Ok(false),
        Found::InVault => {
            set_aside(vault_root, &staged, name)?;
            return Ok(false);
        }
    }
    put_back(vault_root, &staged, &relative)?;
    Ok(true)
}

enum Found {
    No,
    InTrash,
    InVault,
}

/// Where the note of a staged copy is now. When the last start could not remove a copy that was
/// stale, the user can have moved or deleted the note since, so an empty place proves nothing.
///
/// A note in the vault is the same one by its ID, or by its text when it has none. In the trash only
/// the same text counts: an older text with this ID can be there from a sync conflict. It must be in
/// a file and not behind a link, because this is the one answer on which the staged copy is deleted.
fn find_note_of(vault: &Path, staged: &Path) -> Result<Found, String> {
    let read = |path: &Path| {
        fs::read(path).map_err(|error| format!("could not read {}: {error}", path.display()))
    };
    let id_of = |bytes: &[u8]| {
        let text = String::from_utf8_lossy(bytes);
        super::frontmatter::parse_note(&text, "").0.id
    };
    let copy = read(staged)?;
    let id = id_of(&copy);
    let app = vault.join(".helixnotes");
    let staging = crate::vault::path::canonicalize(&app.join(STAGING_DIR), "staging area")?;
    let find = |root: &Path, by_id: bool| {
        let seen = |entry: &walkdir::DirEntry| {
            entry.depth() == 0
                || !by_id
                || !super::operations::is_hidden(entry.path()) && entry.path() != app
        };
        for entry in walkdir::WalkDir::new(root).into_iter().filter_entry(seen) {
            let entry = entry.map_err(|error| format!("could not look for the note: {error}"))?;
            if !super::operations::is_walked_note(&entry)? {
                continue;
            }
            // What a link shows of the staging area is no copy of its own.
            if entry.path_is_symlink()
                && (!by_id
                    || crate::vault::path::canonicalize(entry.path(), "note link")?
                        .starts_with(&staging))
            {
                continue;
            }
            let note = read(entry.path())?;
            if note == copy || by_id && !id.is_empty() && id_of(&note) == id {
                return Ok::<_, String>(true);
            }
        }
        Ok(false)
    };
    if let Some(trash) = app_folder(vault, "trash")? {
        if find(&trash, false)? {
            return Ok(Found::InTrash);
        }
    }
    Ok(if find(vault, true)? {
        Found::InVault
    } else {
        Found::No
    })
}

/// Put a staged copy in the trash, because its note is in the vault: put back, it would be a second
/// note with the same ID, and removed, its text could be lost.
fn set_aside(vault: &Path, staged: &Path, name: &OsStr) -> Result<(), String> {
    let trash = vault.join(".helixnotes").join("trash");
    if app_folder(vault, "trash")?.is_none() {
        fs::create_dir(&trash).map_err(|error| format!("could not make the trash: {error}"))?;
    }
    let mut stem = Path::new(name)
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    // A name can have 255 bytes, and the time, a number and `.md` go around this one.
    while stem.len() > 220 {
        stem.pop();
    }
    let time = chrono::Utc::now().format("%Y%m%d%H%M%S%3f");
    rescue_note(staged, &trash, OsStr::new(&format!("{time}_{stem}.md")))?;
    log::warn!(
        "Put an old copy of {} in the trash: the note is elsewhere in the vault",
        name.to_string_lossy()
    );
    Ok(())
}

/// Put a note back where it was, beside whatever has taken its place since, or into the holding
/// area when its folder is gone.
///
/// Rejecting `..` is not enough. Staging travels with the vault, so the notebook that the origin
/// names may itself be a link pointing out of the vault on this machine, and `join` would follow it.
fn put_back(vault: &Path, note: &Path, origin: &Path) -> Result<(), String> {
    let folder = origin.parent().unwrap_or(Path::new(""));
    let home = if folder.as_os_str().is_empty() {
        vault.to_path_buf()
    } else {
        match find_recorded(vault, folder)? {
            Recorded::Real(folder, metadata) if metadata.is_dir() => folder,
            _ => crate::vault::para::ensure_holding_area(vault)?,
        }
    };
    let name = origin.file_name().ok_or("its name is not known")?;
    rescue_note(note, &home, name)?;
    if let Err(error) = sync_directory(&home) {
        log::warn!("A power cut may undo that a note was put back in {home:?}: {error}");
    }
    Ok(())
}

/// Refuse a transaction with a file in `claimed/` that its marker does not name: the app puts only
/// the note there, and only after the marker, so a part of this was changed or did not arrive.
fn ensure_nothing_claimed(transaction_dir: &Path) -> Result<(), String> {
    let mut claimed = match fs::read_dir(transaction_dir.join(CLAIMED_DIR)) {
        Ok(claimed) => claimed,
        Err(error) if is_absent(&error) => return Ok(()),
        Err(error) => return Err(format!("could not look for it: {error}")),
    };
    match claimed.next() {
        None => Ok(()),
        Some(Ok(entry)) => Err(format!(
            "nothing says where {} belongs",
            entry.path().display()
        )),
        Some(Err(error)) => Err(format!("could not look for it: {error}")),
    }
}

/// A folder of the app in the vault, if it is there. Anything else in its place is an error: what a
/// link leads to is not the app's.
pub(crate) fn app_folder(vault: &Path, name: &str) -> Result<Option<PathBuf>, String> {
    let relative = Path::new(".helixnotes").join(name);
    match find_recorded(vault, &relative)? {
        Recorded::Real(path, metadata) if metadata.is_dir() => Ok(Some(path)),
        Recorded::Gone => Ok(None),
        _ => Err(format!(
            "{} must be a real folder",
            vault.join(relative).display()
        )),
    }
}

/// Whether there is something at a path. Not knowing is an error, because a note is discarded or
/// put back on the answer.
fn is_there(path: &Path) -> Result<bool, String> {
    path.try_exists()
        .map_err(|error| format!("could not look at {}: {error}", path.display()))
}

/// Not all at once in memory: an attachment can be a film.
pub(crate) fn same_bytes(one: &Path, other: &Path) -> Result<bool, String> {
    let have_same_bytes = || {
        let mut files = [File::open(one)?, File::open(other)?].map(io::BufReader::new);
        loop {
            let [one, other] = &mut files;
            let (left, right) = (one.fill_buf()?, other.fill_buf()?);
            let length = left.len().min(right.len());
            if length == 0 || left[..length] != right[..length] {
                return Ok(left.is_empty() && right.is_empty());
            }
            one.consume(length);
            other.consume(length);
        }
    };
    have_same_bytes().map_err(|error: io::Error| {
        let (one, other) = (one.display(), other.display());
        format!("could not compare {one} and {other}: {error}")
    })
}

fn validate_directory_rewrite(source: &Path, rewrite: &DirectoryRewrite) -> Result<(), String> {
    validate_relative_path(&rewrite.relative_path)?;
    if rewrite.relative_path.extension().and_then(OsStr::to_str) != Some("md") {
        return Err("Directory rewrites must target Markdown files".to_string());
    }
    let path = source.join(&rewrite.relative_path);
    let metadata = fs::symlink_metadata(&path)
        .map_err(|error| format!("Invalid directory rewrite source: {error}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err("Directory rewrite source must be a real file".to_string());
    }
    Ok(())
}

fn create_ownership_marker(root: &Path, name: &str, token: &str) -> Result<(), String> {
    let path = root.join(name);
    // guard-allow weakened-guard: the attribute gives the reason, and fails once the call is gone
    #[expect(
        clippy::disallowed_methods,
        reason = "the name has a new id in it, and recovery compares the text with its record"
    )]
    let mut marker = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|error| format!("Could not reserve directory ownership marker: {error}"))?;
    if let Err(error) = marker
        .write_all(token.as_bytes())
        .and_then(|_| marker.sync_all())
    {
        // Cut short, it no longer names its move, so nothing else would take it for the app's.
        drop(marker);
        let _ = fs::remove_file(&path);
        return Err(format!(
            "Could not persist directory ownership marker: {error}"
        ));
    }
    sync_directory(root)
        .map_err(|error| format!("Could not sync directory ownership marker: {error}"))
}

fn verify_directory_owner(
    root: &Path,
    expected_identity: &Handle,
    marker_name: &str,
    token: &str,
) -> Result<(), String> {
    let identity = Handle::from_path(root)
        .map_err(|error| format!("could not identify directory owner: {error}"))?;
    if &identity != expected_identity {
        return Err("directory identity changed".to_string());
    }
    let marker = root.join(marker_name);
    let metadata = fs::symlink_metadata(&marker)
        .map_err(|error| format!("ownership marker is unavailable: {error}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err("ownership marker is not a real file".to_string());
    }
    let stored = fs::read_to_string(&marker)
        .map_err(|error| format!("could not read ownership marker: {error}"))?;
    if stored != token {
        return Err("ownership marker does not match the transaction".to_string());
    }
    Ok(())
}

fn remove_ownership_marker(root: &Path, name: &str, token: &str) -> Result<(), String> {
    let marker = root.join(name);
    let stored = fs::read_to_string(&marker)
        .map_err(|error| format!("could not read ownership marker for cleanup: {error}"))?;
    if stored != token {
        return Err("ownership marker was replaced; it was preserved".to_string());
    }
    remove_redundant_file(&marker)?;
    sync_directory(root).map_err(|error| format!("Could not sync ownership cleanup: {error}"))
}

fn validate_relative_path(path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err("Recovery paths must be relative and traversal-free".to_string());
    }
    Ok(())
}

fn write_directory_manifest(
    transaction_dir: &Path,
    manifest: &DirectoryMoveManifest,
) -> Result<(), String> {
    let path = transaction_dir.join(DIRECTORY_MANIFEST);
    let temporary_path = transaction_dir.join(DIRECTORY_MANIFEST_TEMP);
    let bytes = serde_json::to_vec(manifest).map_err(|error| error.to_string())?;
    // It has the text of every note that changes, which may be private.
    let mut file = crate::durable::create_private(&temporary_path)
        .map_err(|error| format!("Could not reserve directory-move manifest: {error}"))?;
    if let Err(error) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&temporary_path);
        return Err(format!(
            "Could not persist directory-move manifest: {error}"
        ));
    }
    drop(file);
    // guard-allow weakened-guard: the attribute gives the reason, and fails once the call is gone
    #[expect(
        clippy::disallowed_methods,
        reason = "the transaction folder is this call's own"
    )]
    if let Err(error) = fs::rename(&temporary_path, &path) {
        let _ = fs::remove_file(&temporary_path);
        return Err(format!(
            "Could not publish directory-move manifest: {error}"
        ));
    }
    sync_directory(transaction_dir)
        .map_err(|error| format!("Could not sync directory-move manifest: {error}"))
}

fn cleanup_directory_manifest(transaction_dir: &Path) -> Result<(), String> {
    let path = transaction_dir.join(DIRECTORY_MANIFEST);
    match fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("Could not remove directory-move manifest: {error}")),
    }
    // The manifest is what counts: the next start discards a folder without one.
    let _ = fs::remove_dir(transaction_dir);
    let _ = transaction_dir.parent().map(sync_directory);
    Ok(())
}

/// Best-effort teardown of a `rewrite_file` transaction directory, once nothing upstream
/// has reported the claimed original as still needing to be rescued.
///
/// Each removal only succeeds if its target is already empty, so this is always safe to
/// call even when an earlier step is known to have failed: if the claimed original's only
/// surviving copy is still sitting in `claimed/`, that directory is not empty, neither
/// removal below does anything, and the evidence is left in place rather than guessed to
/// be safe to discard. `cleanup_before_claim_error` uses `remove_dir_all` freely at its
/// own, pre-claim, call sites — safe there because the real note is provably still in the
/// vault at that point — but that would be wrong here for exactly the reason above.
fn cleanup_transaction_dir(transaction_dir: &Path) {
    let claimed = fs::remove_dir(transaction_dir.join(CLAIMED_DIR));
    if claimed.is_err_and(|error| error.kind() != io::ErrorKind::NotFound) {
        // The next start may need the origin marker to put the claimed note back.
        return;
    }
    let _ = fs::remove_file(transaction_dir.join(ORIGIN_MARKER));
    let _ = fs::remove_dir(transaction_dir);
}

fn restore_recovery_source(recovery: &Path, source: &Path) -> Result<(), String> {
    crate::durable::publish_new(recovery, source).map_err(|error| {
        format!("could not restore without overwriting another writer ({error})")
    })?;
    if let Some(parent) = source.parent() {
        sync_directory(parent)
            .map_err(|error| format!("Could not sync restored source: {error}"))?;
    }
    Ok(())
}

fn cleanup_destination_error<T>(
    destination: &Path,
    identity: &Handle,
    error: String,
) -> Result<T, String> {
    match remove_owned_file(destination, identity) {
        Ok(()) => Err(error),
        Err(cleanup) => Err(format!(
            "{error}; a recovery copy remains at {} because cleanup failed: {cleanup}",
            destination.display()
        )),
    }
}

/// Every call site fires before the claim rename touches `source`, so the real note is
/// always still safe in the vault at this point — nothing in `transaction_dir` can be the
/// only copy of anything. `remove_dir_all` rather than `remove_dir` because `claimed_dir`
/// (#31) may already exist and empty here, which a non-recursive removal would leave behind.
fn cleanup_before_claim_error<T>(
    destination: &Path,
    identity: &Handle,
    transaction_dir: &Path,
    error: String,
) -> Result<T, String> {
    let result = cleanup_destination_error(destination, identity, error);
    // guard-allow weakened-guard: the attribute gives the reason, and fails once the call is gone
    #[expect(
        clippy::disallowed_methods,
        reason = "the note is still in its place, so no only copy is in it"
    )]
    let _ = fs::remove_dir_all(transaction_dir);
    result
}

/// Only for the app's own staging folders, where no other program changes a file after this check.
fn remove_owned_file(path: &Path, identity: &Handle) -> Result<(), String> {
    let current = Handle::from_path(path)
        .map_err(|error| format!("could not identify cleanup target: {error}"))?;
    if &current != identity {
        return Err("cleanup target was replaced; it was preserved".to_string());
    }
    remove_redundant_file(path)
}

fn remove_redundant_file(path: &Path) -> Result<(), String> {
    crate::durable::remove_even_read_only(path).map_err(|error| error.to_string())
}

fn digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn result_summary(result: Result<(), String>) -> String {
    match result {
        Ok(()) => "completed".to_string(),
        Err(error) => error,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::{Arc, Barrier};

    /// Without looking at its failures.
    fn sweep_staging(vault: &Path) -> usize {
        super::sweep_staging(vault, true).0
    }

    fn recover_directory_relocations(vault: &Path) -> Vec<RecoveryFailure> {
        recover_interrupted(vault).1
    }

    fn vault(label: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("note-relocation-{label}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join(".helixnotes")).unwrap();
        for category in crate::vault::para::ParaCategory::ALL {
            fs::create_dir(root.join(category.folder_name())).unwrap();
        }
        crate::vault::path::canonicalize(&root, "test vault").unwrap()
    }

    fn directory_rewrite(path: &str, before: &str, after: &str) -> DirectoryRewrite {
        DirectoryRewrite {
            relative_path: PathBuf::from(path),
            before: before.as_bytes().to_vec(),
            after: after.as_bytes().to_vec(),
        }
    }

    fn staged_transaction(root: &Path, origin: &str, name: &str, body: &str) -> PathBuf {
        let transaction = root
            .join(".helixnotes")
            .join(STAGING_DIR)
            .join(uuid::Uuid::new_v4().to_string());
        fs::create_dir_all(&transaction).unwrap();
        fs::write(transaction.join(ORIGIN_MARKER), origin).unwrap();
        fs::write(transaction.join(name), body).unwrap();
        transaction
    }

    /// Same as `staged_transaction`, but under the current `claimed/` layout (#31), for
    /// tests that need to construct a transaction the way `rewrite_file` writes one today.
    fn staged_transaction_nested(root: &Path, origin: &str, name: &str, body: &str) -> PathBuf {
        let transaction = root
            .join(".helixnotes")
            .join(STAGING_DIR)
            .join(uuid::Uuid::new_v4().to_string());
        let claimed = transaction.join(CLAIMED_DIR);
        fs::create_dir_all(&claimed).unwrap();
        fs::write(transaction.join(ORIGIN_MARKER), origin).unwrap();
        fs::write(claimed.join(name), body).unwrap();
        transaction
    }

    /// #36: `rewrite_file`'s success path never removed the `origin` marker, so the final
    /// `fs::remove_dir` was silently failing on every successful rewrite — the transaction
    /// directory just accumulated until the vault's next open swept it away.
    /// End to end, through the real function rather than the helper directly: a
    /// successful rewrite must leave nothing behind in `.helixnotes/staging/` at all.
    #[test]
    fn a_successful_rewrite_leaves_no_staging_leftovers() {
        let root = vault("no-leftovers");
        let note = root.join("Projects").join("Plan.md");
        fs::write(&note, "original").unwrap();

        rewrite_file(&root, &note, |_| Ok(b"rewritten".to_vec())).unwrap();

        assert_eq!(fs::read_to_string(&note).unwrap(), "rewritten");
        let staging = root.join(".helixnotes").join(STAGING_DIR);
        assert_eq!(
            fs::read_dir(&staging).unwrap().count(),
            0,
            "a successful rewrite must not leave its transaction directory behind"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cleanup_transaction_dir_removes_a_settled_transaction_completely() {
        let root = vault("cleanup-settled");
        let transaction_dir = root.join(".helixnotes").join(STAGING_DIR).join("txn");
        fs::create_dir_all(transaction_dir.join(CLAIMED_DIR)).unwrap();
        fs::write(transaction_dir.join(ORIGIN_MARKER), "Projects/Plan.md").unwrap();
        // The claimed original's own file is already gone by the time this ever runs in
        // rewrite_file — remove_redundant_file(&recovery_source) always precedes it — so
        // `claimed/` here is empty, matching the only state this is ever called in.

        cleanup_transaction_dir(&transaction_dir);

        assert!(
            !transaction_dir.exists(),
            "the origin marker and the empty claimed/ dir must not survive a settled rewrite"
        );
        fs::remove_dir_all(root).unwrap();
    }

    /// The conservative half of #36's fix: if the claimed original was never actually
    /// retrieved — restore_recovery_source failed, or was never attempted — its bytes must
    /// still be sitting in `claimed/` afterward, not swept away because cleanup ran anyway.
    #[test]
    fn cleanup_transaction_dir_never_touches_an_unretrieved_claimed_original() {
        let root = vault("cleanup-unsettled");
        let transaction_dir =
            staged_transaction_nested(&root, "Projects/Plan.md", "Plan.md", "only surviving copy");
        let claimed_file = transaction_dir.join(CLAIMED_DIR).join("Plan.md");

        cleanup_transaction_dir(&transaction_dir);

        assert_eq!(
            fs::read_to_string(&claimed_file).unwrap(),
            "only surviving copy",
            "a note whose restoration is still unresolved must not be deleted by cleanup"
        );
        assert!(
            transaction_dir.exists(),
            "the transaction must stay visible for recovery"
        );
        fs::remove_dir_all(root).unwrap();
    }

    /// A failure between reserving `claimed/` and completing the claim must not leave
    /// that empty subdirectory behind — `remove_dir` alone would, since it refuses a
    /// non-empty directory, and silently leaking `staging/<uuid>/claimed/` on every such
    /// failure is exactly the kind of leftover this crash-recovery code exists to avoid.
    #[test]
    fn cleanup_before_claim_error_removes_an_already_reserved_claimed_dir() {
        let root = vault("cleanup-claimed-dir");
        let transaction_dir = root.join(".helixnotes").join(STAGING_DIR).join("txn");
        fs::create_dir_all(transaction_dir.join(CLAIMED_DIR)).unwrap();
        let destination = transaction_dir.join(STAGED_REPLACEMENT);
        fs::write(&destination, b"staged").unwrap();
        let identity = Handle::from_path(&destination).unwrap();

        let result: Result<(), String> = cleanup_before_claim_error(
            &destination,
            &identity,
            &transaction_dir,
            "injected failure".to_string(),
        );

        assert!(result.is_err());
        assert!(
            !transaction_dir.exists(),
            "an empty claimed/ must not stop the transaction directory from being cleaned up"
        );
        fs::remove_dir_all(root).unwrap();
    }

    /// #31: a note literally named `replacement.md` is the one filename that used to
    /// collide with `rewrite_file`'s own staging file. The bug was traced first —
    /// `rewrite_file` returned `Err("Repair required: the installed rewrite was replaced
    /// or changed; the original recovery copy was preserved")`, the note's content was
    /// left unrewritten, and the claimed message was false: no recovery copy survived.
    #[test]
    fn rewriting_a_note_named_replacement_md_succeeds() {
        let root = vault("replacement-collision");
        let note = root.join("Projects").join("replacement.md");
        fs::write(&note, "original body").unwrap();

        rewrite_file(&root, &note, |_| Ok(b"rewritten body".to_vec())).unwrap();

        assert_eq!(fs::read_to_string(&note).unwrap(), "rewritten body");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The same filename must not confuse crash recovery either: interrupting a rewrite
    /// of `replacement.md` before publish must still recover the pre-rewrite content, not
    /// leave the staged replacement's bytes mixed up with the claimed original's.
    #[test]
    fn an_interrupted_rewrite_of_replacement_md_recovers_the_original() {
        let root = vault("replacement-collision-crash");
        fs::create_dir_all(root.join(".helixnotes")).unwrap();
        fs::create_dir_all(root.join("Projects")).unwrap();
        // The note is genuinely gone from its real path, matching the moment after
        // rewrite_file's claim rename but before its publish rename — the exact window
        // sweep_staging exists to recover.
        let transaction = staged_transaction_nested(
            &root,
            "Projects/replacement.md",
            "replacement.md",
            "original body",
        );
        fs::write(transaction.join(STAGED_REPLACEMENT), "rewritten body").unwrap();

        assert_eq!(sweep_staging(&root), 1);

        assert_eq!(
            fs::read_to_string(root.join("Projects").join("replacement.md")).unwrap(),
            "original body",
            "recovery restores the pre-rewrite content; a crash abandons the rewrite \
             rather than gambling on completing it"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The app died with the note claimed, and a new note was made in its place before the next
    /// start. The claimed text is nowhere else, so both have to stay.
    #[test]
    fn a_claimed_note_whose_place_was_taken_since_is_kept_beside_it() {
        for (now, kept) in [("another note", Some("only copy")), ("only copy", None)] {
            let root = vault("staging-place-taken");
            let staged =
                staged_transaction_nested(&root, "Projects/Plan.md\n", "Plan.md", "only copy");
            fs::write(staged.join(STAGED_REPLACEMENT), "new").unwrap();
            fs::write(root.join("Projects/Plan.md"), now).unwrap();

            sweep_staging(&root);

            let read = |name: &str| fs::read_to_string(root.join("Projects").join(name)).ok();
            assert_eq!(read("Plan.md").as_deref(), Some(now));
            assert_eq!(read("Plan 1.md").as_deref(), kept);
            assert!(!root.join(".helixnotes").join(STAGING_DIR).exists());
            fs::remove_dir_all(root).unwrap();
        }
    }

    /// The app died before it claimed the note, whose name is that of the staged replacement.
    #[test]
    fn a_replacement_md_that_was_not_claimed_yet_gets_no_twin() {
        let root = vault("replacement-unclaimed");
        let note = root.join("Projects/replacement.md");
        fs::write(&note, "original body").unwrap();
        let origin = "Projects/replacement.md\n";
        staged_transaction(&root, origin, STAGED_REPLACEMENT, "rewritten body");

        assert_eq!(sweep_staging(&root), 0);

        assert_eq!(fs::read_to_string(&note).unwrap(), "original body");
        assert_eq!(fs::read_dir(root.join("Projects")).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    /// A move that dies while the note has both its files, and what the user may do to them before
    /// the next start.
    #[test]
    fn a_note_move_that_dies_is_taken_back_unless_a_file_was_changed_since() {
        type Change = fn(&Path, &Path);
        let cases: [(&str, Change, Option<&str>, Option<&str>); 5] = [
            ("as it was", |_, _| {}, Some("old"), None),
            (
                "the old one edited",
                |old, _| fs::write(old, "mine").unwrap(),
                Some("mine"),
                Some("new"),
            ),
            (
                "the new one edited",
                |_, new| fs::write(new, "mine").unwrap(),
                Some("old"),
                Some("mine"),
            ),
            (
                "the old one deleted",
                |old, _| fs::remove_file(old).unwrap(),
                None,
                Some("new"),
            ),
            (
                "the new one deleted",
                |_, new| fs::remove_file(new).unwrap(),
                Some("old"),
                None,
            ),
        ];
        for (name, change, old_text, new_text) in cases {
            let root = vault("dead-note-move");
            let (projects, areas) = (root.join("Projects"), root.join("Areas"));
            fs::create_dir_all(&projects).unwrap();
            fs::create_dir_all(&areas).unwrap();
            let (old, new) = (projects.join("Plan.md"), areas.join("Plan 1.md"));
            fs::write(&old, "old").unwrap();
            // Its text is that of the copy, but it was there before.
            fs::write(areas.join("Plan.md"), "new").unwrap();
            let died = std::panic::catch_unwind(|| {
                relocate_file_with_hook(
                    &root,
                    &old,
                    &areas,
                    OsStr::new("Plan.md"),
                    |_| Ok(b"new".to_vec()),
                    |_| panic!("the app dies here"),
                )
            });
            assert!(died.is_err());
            assert!(old.is_file() && new.is_file(), "{name}: both are there");
            change(&old, &new);

            for start in ["first", "second"] {
                let failures = recover_directory_relocations(&root);
                assert!(failures.is_empty(), "{name}: {failures:?}");
                let text = |path: &Path| fs::read_to_string(path).ok();
                assert_eq!(text(&old).as_deref(), old_text, "{name}, {start} start");
                assert_eq!(text(&new).as_deref(), new_text, "{name}, {start} start");
                assert_eq!(text(&areas.join("Plan.md")).as_deref(), Some("new"));
            }
            let canonical = canonical_directory(&root, "vault").unwrap();
            let records = crate::machine_local::relocation_dir(&canonical).unwrap();
            assert_eq!(fs::read_dir(records).unwrap().count(), 0, "{name}");
            fs::remove_dir_all(root).unwrap();
        }
    }

    /// The folder of a vault is copied after the app died in a move, and the copy is opened first.
    #[test]
    fn a_copy_of_the_vault_does_not_take_the_records_of_the_first_one() {
        let root = vault("copied");
        let (old, new) = died_in_a_note_move(&root);
        // It died in another one before the copy got its name, which the user's own note has.
        let (path, mut record) = note_record(&root);
        let mine = root.join("Areas/Set/Mine.md");
        fs::write(&mine, "new").unwrap();
        let staged = Path::new("Areas/Set").join(crate::durable::temporary_name());
        fs::write(root.join(&staged), "new").unwrap();
        record.staged = staged.into();
        record.destination = "Areas/Set/Mine.md".into();
        write_note_move(&path.with_file_name(format!("{NOTE_MOVE}2")), &record).unwrap();
        drop(died_after_a_notebook_move(&root));
        let two = root.join("Areas/Kit/Two.md");
        fs::write(&two, "project").unwrap();
        let copy = root.with_extension("copy");
        for entry in walkdir::WalkDir::new(&root) {
            let entry = entry.unwrap();
            let target = copy.join(entry.path().strip_prefix(&root).unwrap());
            if entry.file_type().is_dir() {
                fs::create_dir(target).unwrap();
            } else {
                fs::copy(entry.path(), target).unwrap();
            }
        }

        for (vault, left) in [(&copy, 3), (&copy, 3), (&root, 0)] {
            assert!(recover_interrupted(vault).1.is_empty());
            let here = |path: &Path| vault.join(path.strip_prefix(&root).unwrap());
            assert_eq!(fs::read_to_string(here(&old)).unwrap(), "old");
            assert!(!here(&new).exists() && here(&mine).exists());
            assert_eq!(fs::read_to_string(here(&two)).unwrap(), "area");
            assert_eq!(move_records(&root), left);
        }
        fs::remove_dir_all(copy).unwrap();

        // A vault that was only renamed is the one that its records are about.
        let (old, new) = died_in_a_note_move(&root);
        let renamed = root.with_extension("renamed");
        fs::rename(&root, &renamed).unwrap();
        assert!(recover_interrupted(&renamed).1.is_empty());
        let here = |path: &Path| renamed.join(path.strip_prefix(&root).unwrap());
        assert!(here(&old).exists() && !here(&new).exists());
        assert_eq!(move_records(&renamed), 0);
        fs::remove_dir_all(renamed).unwrap();
    }

    /// Where case makes no difference, as on Windows, the marker is seen under both names.
    #[test]
    fn a_notebook_whose_name_only_changes_in_case_is_recovered() {
        let root = vault("case-recovery");
        let (kit, renamed) = (root.join("Projects/Kit"), root.join("Projects/KIT"));
        fs::create_dir(&kit).unwrap();
        fs::write(kit.join("One.md"), "old").unwrap();
        let rewrites = vec![directory_rewrite("One.md", "old", "new")];
        // It dies before it drops the record, and with the rewrite not done.
        drop(relocate_directory(&root, &kit, &renamed, rewrites).unwrap());
        fs::write(renamed.join("One.md"), "old").unwrap();

        let failures = recover_directory_relocations(&root);

        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!(fs::read_to_string(renamed.join("One.md")).unwrap(), "new");
        assert_eq!(move_records(&root), 0);
        fs::remove_dir_all(root).unwrap();
    }

    /// The app died while it copied a record here from the vault.
    #[test]
    fn an_unfinished_copy_of_a_record_is_not_taken_for_one() {
        let root = vault("unfinished-copy");
        let records = crate::machine_local::relocation_dir(&root).unwrap();
        let copy = records.join(crate::durable::temporary_name());
        fs::create_dir(&copy).unwrap();
        fs::write(copy.join(DIRECTORY_MANIFEST), "{\"sour").unwrap();

        assert!(recover_interrupted(&root).1.is_empty());

        assert_eq!(move_records(&root), 0);
        fs::remove_dir_all(root).unwrap();
    }

    /// Move the folder at `from` to `to`, and put a link to it in its place: a junction on Windows,
    /// where a symlink needs rights that a test may not have.
    pub(crate) fn move_and_link(from: &Path, to: &Path) {
        fs::rename(from, to).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(to, from).unwrap();
        #[cfg(windows)]
        {
            // It takes a slash in a path for the start of an option.
            let plain = |path: &Path| path.to_str().unwrap().replace('/', "\\");
            let made = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J", &plain(from), &plain(to)])
                .output();
            assert!(made.unwrap().status.success());
        }
    }

    fn outside(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!("outside-{label}-{}", uuid::Uuid::new_v4()))
    }

    /// `Projects/Set/Plan.md` with the text "old", moved to `Areas/Set` with the text "new" by an
    /// app that died while both were there.
    fn died_in_a_note_move(root: &Path) -> (PathBuf, PathBuf) {
        let (set, kit) = (root.join("Projects/Set"), root.join("Areas/Set"));
        fs::create_dir_all(&set).unwrap();
        fs::create_dir_all(&kit).unwrap();
        fs::write(set.join("Plan.md"), "old").unwrap();
        let died = std::panic::catch_unwind(|| {
            relocate_file_with_hook(
                root,
                &set.join("Plan.md"),
                &kit,
                OsStr::new("Plan.md"),
                |_| Ok(b"new".to_vec()),
                |_| panic!("the app dies here"),
            )
        });
        assert!(died.is_err());
        (set.join("Plan.md"), kit.join("Plan.md"))
    }

    /// The only record of a note move, and where it is.
    fn note_record(root: &Path) -> (PathBuf, NoteMove) {
        let records = crate::machine_local::relocation_dir(root).unwrap();
        let path = fs::read_dir(records).unwrap().next().unwrap().unwrap();
        let bytes = fs::read(path.path()).unwrap();
        (path.path(), serde_json::from_slice(&bytes).unwrap())
    }

    /// Both hashes match through a link, but the file behind it is not in the vault.
    #[test]
    fn a_note_move_is_not_taken_back_through_a_link() {
        for folder in ["Areas/Set", "Areas", "Projects/Set", "Projects"] {
            for leads_out in [true, false] {
                let root = vault("linked-note-move");
                let (old, new) = died_in_a_note_move(&root);
                let target = if leads_out {
                    outside("note-move")
                } else {
                    root.join("Moved")
                };
                move_and_link(&root.join(folder), &target);

                let failures = recover_directory_relocations(&root);

                assert!(failures.is_empty(), "{folder}: {failures:?}");
                assert_eq!(fs::read_to_string(&old).unwrap(), "old", "{folder}");
                assert_eq!(fs::read_to_string(&new).unwrap(), "new", "{folder}");
                assert_eq!(move_records(&root), 0);
                fs::remove_dir_all(root).unwrap();
                if leads_out {
                    fs::remove_dir_all(target).unwrap();
                }
            }
        }
    }

    #[test]
    fn a_note_move_whose_two_names_are_one_file_now_keeps_it() {
        let root = vault("one-file-note-move");
        let (old, new) = died_in_a_note_move(&root);
        // As with the same text before and after, or a folder that is mounted twice.
        fs::remove_file(&new).unwrap();
        fs::hard_link(&old, &new).unwrap();
        let (path, mut record) = note_record(&root);
        record.copy_hash = record.source_hash;
        write_note_move(&path, &record).unwrap();

        assert!(recover_directory_relocations(&root).is_empty());

        assert!(old.is_file() && new.is_file());
        assert_eq!(move_records(&root), 0);
        fs::remove_dir_all(root).unwrap();
    }

    /// Recovery with every step failing or being the last, and then a whole one. When the app died
    /// before the copy got its name, a note that took the name is not the copy, whatever its text.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn a_note_move_is_taken_back_however_often_that_is_cut_short() {
        use crate::fault_sweep::libc_hooks::{watch, Fault};
        for published in [true, false] {
            for fault in [Fault::Error as fn(usize) -> Fault, Fault::Kill] {
                for step in 1.. {
                    let root = vault("note-move-again");
                    let records = crate::machine_local::relocation_dir(&root).unwrap();
                    let (old, new) = died_in_a_note_move(&root);
                    let staged = root
                        .join("Areas/Set")
                        .join(crate::durable::temporary_name());
                    if !published {
                        fs::write(&staged, "new").unwrap();
                        let (path, mut record) = note_record(&root);
                        record.staged = staged.strip_prefix(&root).unwrap().into();
                        write_note_move(&path, &record).unwrap();
                    }

                    let roots = [root.clone(), records];
                    let run = watch(&roots, fault(step), false, || {
                        recover_directory_relocations(&root)
                    });
                    let failures = recover_directory_relocations(&root);

                    let context = format!("{:?} of {:?}", fault(step), run.steps);
                    assert!(failures.is_empty(), "{failures:?}, {context}");
                    assert_eq!(fs::read_to_string(&old).unwrap(), "old", "{context}");
                    assert_eq!(new.exists(), !published, "{context}");
                    assert_eq!(move_records(&root), 0, "{context}");
                    fs::remove_dir_all(&root).unwrap();
                    if run.steps.len() < step {
                        assert!(!staged.exists());
                        break;
                    }
                }
            }
        }
    }

    /// The name of an interrupted operation, what it leaves, and whether that is recovered.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    type Interrupted = (&'static str, fn(&Path), fn(&Path) -> bool);

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fn interrupted() -> [Interrupted; 7] {
        fn is(root: &Path, path: &str, text: &str) -> bool {
            fs::read_to_string(root.join(path)).is_ok_and(|now| now == text)
        }
        fn died_before_the_last_note(root: &Path) {
            drop(died_after_a_notebook_move(root));
            fs::write(root.join("Areas/Kit/Two.md"), "project").unwrap();
        }
        [
            (
                "a note move",
                |root| drop(died_in_a_note_move(root)),
                |root| {
                    is(root, "Projects/Set/Plan.md", "old")
                        && matches!(root.join("Areas/Set/Plan.md").try_exists(), Ok(false))
                },
            ),
            (
                "a move of a note that another program changed",
                |root| {
                    let (old, _) = died_in_a_note_move(root);
                    fs::write(&old, "mine").unwrap();
                    fs::rename(old, root.join(&note_record(root).1.claimed[0])).unwrap();
                },
                |root| {
                    is(root, "Projects/Set/Plan.md", "mine")
                        && matches!(root.join("Areas/Set/Plan.md").try_exists(), Ok(false))
                },
            ),
            ("a notebook move", died_before_the_last_note, |root| {
                is(root, "Areas/Kit/One.md", "area") && is(root, "Areas/Kit/Two.md", "area")
            }),
            (
                "a rewrite",
                |root| {
                    let origin = "Projects/Plan.md\n";
                    let staged = staged_transaction_nested(root, origin, "Plan.md", "only copy");
                    fs::write(staged.join(STAGED_REPLACEMENT), "new").unwrap();
                },
                |root| is(root, "Projects/Plan.md", "only copy"),
            ),
            (
                "a rewrite in a notebook move",
                |root| {
                    died_before_the_last_note(root);
                    let note = root.join("Areas/Kit/Two.md");
                    fs::remove_file(note).unwrap();
                    let origin = "Areas/Kit/Two.md\n";
                    let staged = staged_transaction_nested(root, origin, "Two.md", "project");
                    fs::write(staged.join(STAGED_REPLACEMENT), "area").unwrap();
                },
                |root| is(root, "Areas/Kit/One.md", "area") && is(root, "Areas/Kit/Two.md", "area"),
            ),
            (
                "a rewrite of an older version",
                |root| {
                    let stranded = root.join(".helixnotes/relocation-recovery/def");
                    fs::create_dir_all(&stranded).unwrap();
                    fs::write(stranded.join("Plan.md"), "only copy").unwrap();
                },
                |root| is(root, ".helixnotes/unfiled/Plan.md", "only copy"),
            ),
            (
                "a notebook move of an older version",
                |root| {
                    died_before_the_last_note(root);
                    let records = crate::machine_local::relocation_dir(root).unwrap();
                    fs::rename(records, root.join(".helixnotes/relocation-recovery")).unwrap();
                },
                |root| is(root, "Areas/Kit/One.md", "area") && is(root, "Areas/Kit/Two.md", "area"),
            ),
        ]
    }

    /// Whatever cannot be read, looked at or written, a start that says nothing has recovered all
    /// of it, and otherwise the next one does.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn a_start_that_cannot_recover_says_so_and_the_next_one_does() {
        use crate::fault_sweep::libc_hooks::{watch, Fault};
        for (name, prepare, is_recovered) in interrupted() {
            for fault in [Fault::Error as fn(usize) -> Fault, Fault::Kill] {
                for step in 1.. {
                    let root = vault("unreadable");
                    let records = crate::machine_local::relocation_dir(&root).unwrap();
                    prepare(&root);
                    assert!(!is_recovered(&root));

                    let roots = [root.clone(), records.parent().unwrap().to_path_buf()];
                    let run = watch(&roots, fault(step), false, || recover_interrupted(&root));

                    let context = format!("{name}, {:?} of {:#?}", fault(step), run.steps);
                    let (_, failures) = run.result;
                    if matches!(fault(step), Fault::Error(_)) && failures.is_empty() {
                        assert!(is_recovered(&root), "it says nothing: {context}");
                    }
                    let (_, failures) = recover_interrupted(&root);
                    assert!(failures.is_empty(), "{failures:?}, {context}");
                    assert!(is_recovered(&root), "{context}");
                    fs::remove_dir_all(&root).unwrap();
                    if run.steps.len() < step {
                        break;
                    }
                }
            }
        }
    }

    /// Something else in the place of a folder that is looked through is not an empty folder.
    #[test]
    fn a_folder_that_cannot_be_listed_is_reported() {
        let root = vault("not-a-folder");
        let staging = root.join(".helixnotes").join(STAGING_DIR);
        fs::write(&staging, "").unwrap();
        assert_eq!(recover_interrupted(&root).1.len(), 1);
        fs::remove_file(&staging).unwrap();

        let manifest = crate::machine_local::relocation_dir(&root)
            .unwrap()
            .join("1")
            .join(DIRECTORY_MANIFEST);
        fs::create_dir_all(&manifest).unwrap();
        assert_eq!(recover_interrupted(&root).1.len(), 1);
        fs::remove_dir(&manifest).unwrap();

        assert!(recover_interrupted(&root).1.is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    /// A record is whole before the copy gets its name, unless another version wrote it.
    #[test]
    fn the_record_of_a_note_move_that_makes_no_sense_deletes_nothing() {
        for (text, understood) in [("", true), ("{\"source\":", true), ("{\"from\":1}", false)] {
            let root = vault("odd-note-record");
            let (old, new) = died_in_a_note_move(&root);
            fs::write(note_record(&root).0, text).unwrap();

            let failures = recover_directory_relocations(&root);

            assert!(old.is_file() && new.is_file());
            assert_eq!(failures.is_empty(), understood, "{text}: {failures:?}");
            assert_eq!(move_records(&root), usize::from(!understood), "{text}");
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn a_rescue_finishes_an_earlier_one_and_takes_no_other_note_for_it() {
        for (there, published) in [
            ("Plan.md", false),
            ("Plan 1.md", false),
            ("Plan 12.md", false),
            ("Planet.md", true),
            ("Plan x.md", true),
            ("Plan .md", true),
            ("Plan 1.txt", true),
        ] {
            let root = vault("rescue-again");
            let folder = root.join("Projects");
            fs::create_dir_all(&folder).unwrap();
            let stranded = root.join(".helixnotes").join("Plan.md");
            fs::write(&stranded, "text").unwrap();
            fs::write(folder.join(there), "text").unwrap();
            fs::write(folder.join("Plan 2.md"), "texT").unwrap();
            rescue_note(&stranded, &folder, OsStr::new("Plan.md")).unwrap();
            assert!(!stranded.exists());
            let count = fs::read_dir(&folder).unwrap().count();
            assert_eq!(count, if published { 3 } else { 2 }, "{there}");
            assert_eq!(fs::read(folder.join("Plan 2.md")).unwrap(), b"texT");
            fs::remove_dir_all(root).unwrap();
        }
    }

    /// A transaction staged by a binary built before #31 has no `claimed/` subdirectory.
    /// `restore_staged_note` must still find and restore it, or upgrading mid-rewrite
    /// would silently discard the note's only copy.
    #[test]
    fn a_transaction_from_before_the_claimed_subdirectory_still_recovers() {
        let root = vault("pre-31-layout");
        fs::create_dir_all(root.join(".helixnotes")).unwrap();
        fs::create_dir_all(root.join("Projects")).unwrap();
        staged_transaction(&root, "Projects/Plan.md", "Plan.md", "only copy");

        assert_eq!(sweep_staging(&root), 1);

        assert_eq!(
            fs::read_to_string(root.join("Projects").join("Plan.md")).unwrap(),
            "only copy"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_staged_note_is_restored_relative_to_this_vault() {
        let root = vault("staging-restore");
        staged_transaction(&root, "Projects/Plan.md", "Plan.md", "only copy");

        assert_eq!(sweep_staging(&root), 1);

        assert_eq!(
            fs::read_to_string(root.join("Projects/Plan.md")).unwrap(),
            "only copy"
        );
        fs::remove_dir_all(root).unwrap();
    }

    /// Staging travels with the vault, so a marker can arrive from another machine. The
    /// origin is resolved against *this* vault and must never escape it.
    #[test]
    fn a_staged_note_from_another_machine_cannot_escape_this_vault() {
        let root = vault("staging-escape");
        let outside = std::env::temp_dir().join(format!("escape-{}.md", uuid::Uuid::new_v4()));
        let traversal = format!("../../../..{}", outside.to_string_lossy());
        staged_transaction(
            &root,
            &traversal,
            outside.file_name().unwrap().to_str().unwrap(),
            "stolen",
        );

        assert_eq!(sweep_staging(&root), 0);

        assert!(!outside.exists(), "the sweep wrote outside the vault");
        fs::remove_dir_all(root).unwrap();
    }

    /// Rejecting `..` is not enough: the notebook the origin names may itself be a link out of the
    /// vault on the machine that receives it. The note is shown in the holding area then, whether
    /// or not the linked folder has a file of its name, as when the notebook is gone.
    #[test]
    fn a_staged_note_whose_notebook_is_gone_or_a_link_goes_to_the_holding_area() {
        for (linked, current, behind) in [
            (true, true, Some("only copy")),
            (true, true, Some("another")),
            (true, true, None),
            (true, false, Some("another")),
            (false, true, None),
            (false, false, None),
        ] {
            let root = vault("staging-no-home");
            let target = outside("staging");
            if linked {
                move_and_link(&root.join("Projects"), &target);
            } else {
                fs::remove_dir(root.join("Projects")).unwrap();
            }
            if let Some(text) = behind {
                fs::write(target.join("Plan.md"), text).unwrap();
            }
            if current {
                let origin = "Projects/Plan.md\n";
                let staged = staged_transaction_nested(&root, origin, "Plan.md", "only copy");
                fs::write(staged.join(STAGED_REPLACEMENT), "new").unwrap();
            } else {
                staged_transaction(&root, "Projects/Plan.md", "Plan.md", "only copy");
            }

            assert_eq!(sweep_staging(&root), 1);

            let held = root.join(".helixnotes/unfiled/Plan.md");
            assert_eq!(fs::read_to_string(held).unwrap(), "only copy");
            assert_eq!(
                fs::read_to_string(target.join("Plan.md")).ok().as_deref(),
                behind
            );
            fs::remove_dir_all(root).unwrap();
            if linked {
                fs::remove_dir_all(target).unwrap();
            }
        }
    }

    /// The app's own folders are never links, and what one leads to is not to be swept.
    #[test]
    fn a_staging_folder_that_is_a_link_is_reported_and_left_alone() {
        for linked in [".helixnotes/staging", ".helixnotes"] {
            let root = vault("linked-staging");
            let staged = staged_transaction_nested(&root, "Projects/Plan.md\n", "Plan.md", "old");
            let target = outside("app-folder");
            move_and_link(&root.join(linked), &target);

            let (restored, failures) = super::sweep_staging(&root, true);

            assert_eq!((restored, failures.len()), (0, 1), "{failures:?}");
            assert!(staged.join(CLAIMED_DIR).join("Plan.md").is_file());
            fs::remove_dir_all(root).unwrap();
            fs::remove_dir_all(target).unwrap();
        }
    }

    /// Only the folders that the app makes there are its own, and it knows what they can have in
    /// them.
    #[test]
    fn the_sweep_removes_nothing_that_the_app_did_not_put_in_staging() {
        let root = vault("staging-foreign");
        let staging = root.join(".helixnotes").join(STAGING_DIR);
        fs::create_dir_all(staging.join("mine")).unwrap();
        fs::write(staging.join("mine/note.md"), "mine").unwrap();
        fs::write(staging.join("note.md"), "mine").unwrap();
        let target = outside("staging-entry");
        fs::create_dir_all(staging.join("0b5a1f0e-8a57-4a52-9a53-0d4f2a1f7c11")).unwrap();
        move_and_link(
            &staging.join("0b5a1f0e-8a57-4a52-9a53-0d4f2a1f7c11"),
            &target,
        );
        fs::write(target.join("note.md"), "mine").unwrap();
        assert!(super::sweep_staging(&root, true).1.is_empty());
        assert!(staging.join("mine/note.md").is_file() && staging.join("note.md").is_file());
        assert!(target.join("note.md").is_file());

        // The marker is gone, or names another note than the one that is there.
        for marker in [None, Some(""), Some("Projects/Other.md\n")] {
            let staged = staged_transaction_nested(&root, "", "Plan.md", "only copy");
            fs::write(staged.join(STAGED_REPLACEMENT), "new").unwrap();
            match marker {
                Some(marker) => fs::write(staged.join(ORIGIN_MARKER), marker).unwrap(),
                None => fs::remove_file(staged.join(ORIGIN_MARKER)).unwrap(),
            }
            let (restored, failures) = super::sweep_staging(&root, true);
            assert_eq!((restored, failures.len()), (0, 1), "{marker:?}");
            assert!(staged.join(CLAIMED_DIR).join("Plan.md").is_file());
            fs::remove_dir_all(staged).unwrap();
        }
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(target).unwrap();
    }

    /// The sweep dies while it removes a transaction, and the user deletes the note before the next
    /// start.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn a_sweep_that_is_cut_short_brings_no_deleted_note_back() {
        use crate::fault_sweep::libc_hooks::{watch, Fault};
        for was_put_back in [false, true] {
            for fault in [Fault::Error as fn(usize) -> Fault, Fault::Kill] {
                for step in 1.. {
                    let root = vault("sweep-again");
                    let note = root.join("Projects/Plan.md");
                    let origin = "Projects/Plan.md\n";
                    let staged = staged_transaction_nested(&root, origin, "Plan.md", "only copy");
                    fs::write(staged.join(STAGED_REPLACEMENT), "new").unwrap();
                    if was_put_back {
                        fs::write(&note, "only copy").unwrap();
                    }

                    let roots = std::slice::from_ref(&root);
                    let run = watch(roots, fault(step), false, || sweep_staging(&root));
                    let context = format!("{:?} of {:#?}", fault(step), run.steps);
                    let is_settled = !staged.join(STAGED_REPLACEMENT).exists();
                    if is_settled {
                        assert!(note.exists(), "{context}");
                        fs::remove_file(&note).unwrap();
                    }
                    let (_, failures) = super::sweep_staging(&root, true);
                    assert!(failures.is_empty(), "{failures:?}, {context}");
                    assert_eq!(note.exists(), !is_settled, "{context}");
                    assert!(!staged.exists(), "{context}");
                    fs::remove_dir_all(&root).unwrap();
                    if run.steps.len() < step {
                        break;
                    }
                }
            }
        }
    }

    /// The same for what an earlier version left, in both of its layouts: the user moves the note
    /// before the next start, and the old copy must not come back beside it.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn a_sweep_of_an_earlier_versions_copy_that_is_cut_short_brings_no_second_note() {
        use crate::fault_sweep::libc_hooks::{watch, Fault};
        for (nested, replacement) in [(false, false), (true, false), (true, true)] {
            for fault in [Fault::Error as fn(usize) -> Fault, Fault::Kill] {
                for step in 1.. {
                    let root = vault("sweep-earlier");
                    let note = root.join("Projects/Plan.md");
                    let origin = "Projects/Plan.md";
                    fs::write(&note, "published").unwrap();
                    let staged = if nested {
                        staged_transaction_nested(&root, origin, "Plan.md", "stale")
                    } else {
                        staged_transaction(&root, origin, "Plan.md", "stale")
                    };
                    if replacement {
                        fs::write(staged.join(STAGED_REPLACEMENT), "published").unwrap();
                    }

                    let roots = std::slice::from_ref(&root);
                    let run = watch(roots, fault(step), false, || {
                        super::sweep_staging(&root, true)
                    });
                    let context = format!("{nested} {:?} of {:#?}", fault(step), run.steps);
                    // Before the marker is written, a dead app has settled nothing, and one that could
                    // not read the folder has reported it.
                    let marker = fs::read_to_string(staged.join(ORIGIN_MARKER));
                    let is_settled = !matches!(marker.as_deref(), Ok("Projects/Plan.md"));
                    let excused = matches!(fault(step), Fault::Kill(_)) || !run.result.1.is_empty();
                    assert!(is_settled || excused, "{context}");
                    let moved = root.join("Areas/Plan.md");
                    if is_settled {
                        fs::rename(&note, &moved).unwrap();
                    }
                    let (restored, failures) = super::sweep_staging(&root, true);
                    assert!(
                        restored == 0 && failures.is_empty(),
                        "{failures:?}, {context}"
                    );
                    assert_eq!(note.exists(), !is_settled, "{context}");
                    assert!(!staged.exists(), "{context}");
                    fs::remove_dir_all(&root).unwrap();
                    if run.steps.len() < step {
                        break;
                    }
                }
            }
        }
    }

    /// The clean-up of a stale copy cannot write at all, and the user changes, moves or deletes the
    /// note before it can. No second note comes back, and no text is lost.
    #[cfg(unix)]
    #[test]
    fn a_copy_that_could_not_be_removed_brings_no_second_note() {
        use std::os::unix::fs::PermissionsExt;
        const PLAN: &str = "---\nid: one\ntitle: Plan\n---\n\ntext";
        const PLAIN: &str = "just text";
        fn moves(root: &Path) {
            fs::rename(root.join("Projects/Plan.md"), root.join("Areas/Other.md")).unwrap();
        }
        fn changes_and_moves(root: &Path) {
            let edited = PLAN.replace("text", "edited");
            fs::write(root.join("Projects/Plan.md"), edited).unwrap();
            moves(root);
        }
        fn renames_in_the_app(root: &Path) {
            let note = root.join("Projects/Plan.md");
            let (root, note) = (root.to_str().unwrap(), note.to_str().unwrap());
            crate::vault::operations::rename_note(note, "Other", root).unwrap();
        }
        fn deletes(root: &Path) {
            let trash = root.join(".helixnotes/trash");
            fs::create_dir_all(&trash).unwrap();
            let trashed = trash.join("20260101000000000_Plan.md");
            fs::rename(root.join("Projects/Plan.md"), trashed).unwrap();
        }
        fn leaves_a_link(root: &Path) {
            let outside = root.with_extension("outside.md");
            fs::rename(root.join("Projects/Plan.md"), &outside).unwrap();
            std::os::unix::fs::symlink(outside, root.join("Areas/Link.md")).unwrap();
        }
        type Act = fn(&Path);
        // Whether the note is in the vault after it.
        let acts: [(Act, bool); 5] = [
            (moves, true),
            (changes_and_moves, true),
            (renames_in_the_app, true),
            (deletes, false),
            (leaves_a_link, true),
        ];
        // Both layouts of earlier versions, and this version's of a note that was put back.
        let layouts = [
            (false, "Projects/Plan.md"),
            (true, "Projects/Plan.md"),
            (true, "Projects/Plan.md\n"),
        ];
        for (index, (act, in_vault)) in acts.into_iter().enumerate() {
            for (nested, origin) in layouts {
                for text in [PLAN, PLAIN] {
                    if text == PLAIN && [1, 2].contains(&index) {
                        // Nothing tells that a changed text without an ID was this one.
                        continue;
                    }
                    let context = format!("{index} {nested} {origin:?} {text:?}");
                    let root = vault("earlier-locked");
                    let note = root.join("Projects/Plan.md");
                    fs::write(&note, text).unwrap();
                    // A note that has nothing to do with it.
                    fs::write(root.join("Areas/Two.md"), PLAN.replace("one", "two")).unwrap();
                    let staged = if nested {
                        staged_transaction_nested(&root, origin, "Plan.md", text)
                    } else {
                        staged_transaction(&root, origin, "Plan.md", text)
                    };
                    if origin.ends_with('\n') {
                        fs::write(staged.join(STAGED_REPLACEMENT), "new").unwrap();
                    }
                    let allow = |mode| {
                        let mode = fs::Permissions::from_mode(mode);
                        if nested {
                            fs::set_permissions(staged.join(CLAIMED_DIR), mode.clone()).unwrap();
                        }
                        fs::set_permissions(&staged, mode).unwrap();
                    };
                    allow(0o500);
                    if fs::write(staged.join("probe"), "").is_ok() {
                        eprintln!("skipped: this user can write in a read-only folder");
                        return;
                    }
                    let (restored, failures) = super::sweep_staging(&root, true);
                    assert_eq!(restored, 0, "{context}");
                    assert_eq!(failures.len(), 1, "{failures:?}, {context}");

                    act(&root);
                    allow(0o700);
                    let (restored, failures) = super::sweep_staging(&root, true);
                    assert!(
                        restored == 0 && failures.is_empty(),
                        "{failures:?}, {context}"
                    );
                    assert!(!note.exists() && !staged.exists(), "{context}");
                    // The two texts are there: one in the vault, and the old one in the trash.
                    let trashed = texts_in(&root.join(".helixnotes/trash"));
                    assert_eq!(trashed, [text], "{context}");
                    let notes = texts_in(&root.join("Areas")).len()
                        + texts_in(&root.join("Projects")).len();
                    assert_eq!(notes, 1 + usize::from(in_vault), "{context}");
                    let _ = fs::remove_file(root.with_extension("outside.md"));
                    fs::remove_dir_all(root).unwrap();
                }
            }
        }
    }

    #[cfg(unix)]
    fn texts_in(folder: &Path) -> Vec<String> {
        let entries = fs::read_dir(folder).unwrap();
        let paths = entries.map(|entry| entry.unwrap().path());
        let notes = paths.filter(|path| path.extension() == Some("md".as_ref()));
        notes
            .map(|path| fs::read_to_string(path).unwrap())
            .collect()
    }

    /// What the trash has of a note is not the note when its text is another: the only copy of the
    /// text comes back. The longest name fits in the trash too.
    #[test]
    fn an_older_text_in_the_trash_does_not_keep_the_only_copy_away() {
        let root = vault("older-in-trash");
        let trash = root.join(".helixnotes/trash");
        fs::create_dir_all(&trash).unwrap();
        let text = "---\nid: one\n---\n\ntext";
        fs::write(
            trash.join("20260101000000000_Plan.md"),
            text.replace("text", "older"),
        )
        .unwrap();
        let name = format!("{}.md", "é".repeat(126));
        let origin = format!("Projects/{name}");
        staged_transaction_nested(&root, &origin, &name, text);
        assert_eq!(sweep_staging(&root), 1);
        let note = root.join(&origin);
        assert_eq!(fs::read_to_string(&note).unwrap(), text);

        // The note elsewhere, with another text.
        fs::write(root.join("Areas/Plan.md"), text.replace("text", "newer")).unwrap();
        fs::remove_file(&note).unwrap();
        staged_transaction_nested(&root, &origin, &name, text);
        let (restored, failures) = super::sweep_staging(&root, true);
        assert!(restored == 0 && failures.is_empty(), "{failures:?}");
        assert!(!note.exists());
        assert_eq!(fs::read_dir(&trash).unwrap().count(), 2);
        fs::remove_dir_all(root).unwrap();
    }

    /// A link to the staged copy shows its text, and is no other copy of it.
    #[cfg(unix)]
    #[test]
    fn a_link_to_the_only_copy_does_not_count_as_another() {
        let text = "---\nid: one\n---\n\ntext";
        for folder in [".helixnotes/trash", "Areas"] {
            for (nested, origin) in [
                (false, "Projects/Plan.md"),
                (true, "Projects/Plan.md"),
                (true, "Projects/Plan.md\n"),
            ] {
                let root = vault("link-to-staged");
                let (staged, copy) = if nested {
                    let staged = staged_transaction_nested(&root, origin, "Plan.md", text);
                    fs::write(staged.join(STAGED_REPLACEMENT), "new").unwrap();
                    let copy = staged.join(CLAIMED_DIR).join("Plan.md");
                    (staged, copy)
                } else {
                    let staged = staged_transaction(&root, origin, "Plan.md", text);
                    let copy = staged.join("Plan.md");
                    (staged, copy)
                };
                fs::create_dir_all(root.join(folder)).unwrap();
                let link = std::os::unix::fs::symlink::<&Path, PathBuf>;
                link(&copy, root.join(folder).join("Link.md")).unwrap();
                assert_eq!(sweep_staging(&root), 1, "{folder} {nested} {origin:?}");
                let note = fs::read_to_string(root.join("Projects/Plan.md")).unwrap();
                assert_eq!(note, text);
                assert!(!staged.exists());
                fs::remove_dir_all(root).unwrap();
            }
        }
    }

    /// The app puts no link in a transaction. A note can lead through one, and it can lead to files
    /// outside, so nothing in such a folder is touched, and that is reported.
    #[cfg(unix)]
    #[test]
    fn a_transaction_with_a_link_in_it_is_not_touched() {
        let text = "---\nid: one\n---\n\ntext";
        let newer = text.replace("text", "newer");
        let origins = [
            "Projects/Plan.md",
            "Projects/Plan.md\n",
            "Projects/Plan.md\n\n",
        ];
        for origin in origins {
            // The names are the app's own, too.
            for name in [
                "bridge",
                "claimed/bridge",
                "claimed",
                STAGED_REPLACEMENT,
                ORIGIN_MARKER,
                "Plan.md",
                "claimed/Plan.md",
            ] {
                for to_folder in [true, false] {
                    let root = vault("link-in-staged");
                    let staged = staged_transaction_nested(&root, origin, "Plan.md", text);
                    fs::write(staged.join(STAGED_REPLACEMENT), "new").unwrap();
                    let outside = root.with_extension("outside");
                    fs::create_dir_all(&outside).unwrap();
                    fs::write(outside.join("Plan.md"), &newer).unwrap();
                    fs::write(outside.join("origin"), origin).unwrap();
                    let link = staged.join(name);
                    let _ = fs::remove_file(&link).or_else(|_| fs::remove_dir_all(&link));
                    let (target, way) = match (to_folder, name) {
                        (true, _) => (outside.clone(), link.join("Plan.md")),
                        (false, ORIGIN_MARKER) => (outside.join("origin"), outside.join("Plan.md")),
                        (false, _) => (outside.join("Plan.md"), link.clone()),
                    };
                    std::os::unix::fs::symlink(target, &link).unwrap();
                    std::os::unix::fs::symlink(way, root.join("Areas/Link.md")).unwrap();

                    let context = format!("{origin:?} {name} {to_folder}");
                    let before = tree_of(&staged);
                    let (restored, failures) = super::sweep_staging(&root, true);
                    assert_eq!((restored, failures.len()), (0, 1), "{context}");
                    assert!(failures[0].message.contains(name), "{context}");
                    assert_eq!(tree_of(&staged), before, "{context}");
                    assert!(outside.join("Plan.md").exists(), "{context}");
                    let note = fs::read_to_string(root.join("Areas/Link.md")).unwrap();
                    assert_eq!(note, newer, "{context}");
                    fs::remove_dir_all(outside).unwrap();
                    fs::remove_dir_all(root).unwrap();
                }
            }
        }
    }

    /// A step that fails while a stale copy is removed gives no leave to remove another file.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn a_sweep_that_cannot_read_removes_no_other_file() {
        use crate::fault_sweep::libc_hooks::{watch, Fault};
        for origin in ["Projects/Plan.md", "Projects/Plan.md\n"] {
            for step in 1.. {
                let root = vault("unread-staged");
                fs::write(root.join("Projects/Plan.md"), "text").unwrap();
                let staged = staged_transaction_nested(&root, origin, "Plan.md", "text");
                fs::write(staged.join("Mine.md"), "mine").unwrap();
                let roots = std::slice::from_ref(&root);
                let run = watch(roots, Fault::Error(step), false, || {
                    super::sweep_staging(&root, true)
                });
                let context = format!("{origin:?} step {step} of {:#?}", run.steps);
                assert!(staged.join("Mine.md").exists(), "{context}");
                let (restored, failures) = super::sweep_staging(&root, true);
                assert!(
                    restored == 0 && failures.is_empty(),
                    "{failures:?} {context}"
                );
                assert!(!staged.join(CLAIMED_DIR).exists(), "{context}");
                assert!(staged.join("Mine.md").exists(), "{context}");
                fs::remove_dir_all(&root).unwrap();
                if run.steps.len() < step {
                    break;
                }
            }
        }
    }

    #[cfg(unix)]
    fn tree_of(folder: &Path) -> Vec<PathBuf> {
        let entries = walkdir::WalkDir::new(folder).sort_by_file_name();
        entries
            .into_iter()
            .map(|entry| entry.unwrap().into_path())
            .collect()
    }

    /// Another file in a transaction is not the app's either. It stays, and is not worth a report:
    /// a sync program can have left it.
    #[test]
    fn a_sweep_removes_only_what_the_app_staged() {
        let text = "---\nid: one\n---\n\ntext";
        for (origin, theirs) in [
            ("Projects/Plan.md", &["Mine.md"][..]),
            ("Projects/Plan.md\n", &["Mine.md", "Plan.md"]),
            ("", &["Mine.md"]),
        ] {
            let root = vault("foreign-in-staged");
            let staged = staged_transaction_nested(&root, origin, "Plan.md", text);
            if origin.is_empty() {
                fs::remove_file(staged.join(CLAIMED_DIR).join("Plan.md")).unwrap();
            }
            fs::write(staged.join(STAGED_REPLACEMENT), "new").unwrap();
            fs::write(staged.join(crate::durable::temporary_name()), "cut").unwrap();
            for name in theirs {
                fs::write(staged.join(name), "mine").unwrap();
            }
            for start in 0..2 {
                let (restored, failures) = super::sweep_staging(&root, true);
                assert!(failures.is_empty(), "{origin:?} {failures:?}");
                assert_eq!(restored, usize::from(start == 0 && !origin.is_empty()));
                let mut left: Vec<_> = fs::read_dir(&staged)
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                    .filter(|name| name != ORIGIN_MARKER)
                    .collect();
                left.sort();
                assert_eq!(left, theirs, "{origin:?}");
            }
            fs::remove_dir_all(root).unwrap();
        }
    }

    /// Another program changes the note after it was read, and then a step fails or the app dies:
    /// the changed text is where it was after the next start.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn a_note_that_changes_while_it_moves_is_never_lost() {
        use crate::fault_sweep::libc_hooks::{apart, watch, Fault};
        for elsewhere in ["no such folder", "Projects"] {
            for fault in [Fault::Error as fn(usize) -> Fault, Fault::Kill] {
                for step in 1.. {
                    let root = vault("changed-in-move");
                    let old = root.join("Projects/Plan.md");
                    fs::write(&old, "old").unwrap();
                    let roots = [
                        root.clone(),
                        crate::machine_local::relocation_dir(&root).unwrap(),
                    ];
                    let mut changed = false;
                    let run = watch(&roots, fault(step), false, || {
                        apart(elsewhere, || {
                            relocate_file_with_hook(
                                &root,
                                &old,
                                &root.join("Areas"),
                                OsStr::new("Plan.md"),
                                |_| Ok(b"new".to_vec()),
                                |_| {
                                    // Not a step of the app.
                                    let old = old.clone();
                                    let written = std::thread::spawn(|| fs::write(old, "mine"));
                                    changed = written.join().unwrap().is_ok();
                                    Ok(())
                                },
                            )
                        })
                    });
                    assert!(run.result.is_err());
                    let (_, failures) = recover_interrupted(&root);

                    let context = format!("{:?} of {:#?}", fault(step), run.steps);
                    assert!(failures.is_empty(), "{failures:?}, {context}");
                    let text = if changed { "mine" } else { "old" };
                    assert_eq!(fs::read_to_string(&old).unwrap(), text, "{context}");
                    assert_eq!(move_records(&root), 0, "{context}");
                    fs::remove_dir_all(&root).unwrap();
                    if run.steps.len() < step {
                        break;
                    }
                }
            }
        }
    }

    #[test]
    fn a_staged_note_whose_original_is_back_in_place_is_discarded_not_restored() {
        let root = vault("staging-stale");
        fs::write(root.join("Projects/Plan.md"), "published").unwrap();
        staged_transaction(&root, "Projects/Plan.md", "Plan.md", "stale copy");

        assert_eq!(sweep_staging(&root), 0);

        assert_eq!(
            fs::read_to_string(root.join("Projects/Plan.md")).unwrap(),
            "published"
        );
        assert!(!root.join(".helixnotes").join(STAGING_DIR).exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    const CRASH_VAULT_VAR: &str = "HELIXNOTES_CRASH_TEST_VAULT";
    /// Set in the crash test's child to park it right after it claims the Nth note.
    #[cfg(unix)]
    const PAUSE_AT_CLAIM_VAR: &str = "HELIXNOTES_CRASH_TEST_PAUSE_AT_CLAIM";
    #[cfg(unix)]
    const CRASH_NOTES: usize = 400;

    #[cfg(unix)]
    fn crash_note_body(index: usize, moved: bool) -> String {
        format!("{} note {index}", if moved { "archive" } else { "project" })
    }

    /// Called by `rewrite_file` between claiming a note's only copy and publishing its
    /// replacement. In the crash test's child it signals the parent and parks, so the
    /// kill lands in that window every time instead of whenever the scheduler allows.
    #[cfg(unix)]
    pub(super) fn pause_if_crash_test_claimed(vault: &Path) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static CLAIMS: AtomicUsize = AtomicUsize::new(0);
        let Some(target) = std::env::var(PAUSE_AT_CLAIM_VAR)
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
        else {
            return;
        };
        if CLAIMS.fetch_add(1, Ordering::SeqCst) + 1 == target {
            fs::write(vault.join("child-claimed"), b"claimed").unwrap();
            loop {
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
        }
    }

    /// When the parent kills the crash test's child.
    #[cfg(unix)]
    #[derive(Clone, Copy, Debug)]
    enum CrashKill {
        /// This long after the child reaches the move.
        AfterDelay(u64),
        /// While the child is parked right after claiming this note, counting from 1.
        AtClaim(usize),
    }

    /// Interrupt a real notebook move with a real process kill, then recover.
    ///
    /// A unit test cannot produce the state this exercises: unwinding a `DirectoryRelocation`
    /// runs its cleanup, so the crash-recovery path only ever sees a simulation. Here a child
    /// process performs the move against a real vault and the parent SIGKILLs it partway
    /// through, leaving whatever the kernel happened to have written. The parent then runs
    /// startup recovery — reading manifests from the machine-local directory they now live in.
    ///
    /// One kill is pinned to the narrowest and most dangerous window: a note claimed into
    /// staging whose replacement is not yet published. The rest are timed and deliberately
    /// not controlled, so the assertions are the invariants that must hold at *every*
    /// interruption point rather than one expected outcome: every note survives exactly
    /// once, all of them on the same side of the move, and recovery leaves no manifest
    /// behind for a later open to replay.
    #[cfg(unix)]
    #[test]
    fn killing_the_app_mid_notebook_move_still_recovers() {
        if let Ok(vault) = std::env::var(CRASH_VAULT_VAR) {
            perform_crash_test_move(Path::new(&vault));
            unreachable!("the child is killed or exits inside the move");
        }

        // A timed kill cannot promise to land in this window under load (#178), so this
        // one waits for the child to announce it is there.
        let (interrupted, restored) = run_crash_test_move(CrashKill::AtClaim(CRASH_NOTES / 2));
        assert!(interrupted, "the paused move left no manifest to recover");
        assert_eq!(
            restored, 1,
            "the note claimed into staging was not restored by `sweep_staging`"
        );

        // Escalating delays walk the kill across the operation: the early ones land during
        // the rename and manifest write, the later ones during the per-note rewrites.
        for delay_ms in (0..40).map(|step| step * 2) {
            run_crash_test_move(CrashKill::AfterDelay(delay_ms));
        }
    }

    /// Run one killed move in a fresh vault, recover it, and check the invariants.
    /// Returns whether a move was in flight at the kill and how many staged notes
    /// `sweep_staging` restored.
    #[cfg(unix)]
    fn run_crash_test_move(kill: CrashKill) -> (bool, usize) {
        // The child must resolve machine-local state to the same place this process does,
        // or the parent recovers against an empty directory and the test proves nothing.
        let machine_root = crate::machine_local::test_root();
        let root = vault("directory-crash-kill");
        let source = root.join("Projects/Launch");
        fs::create_dir(&source).unwrap();
        for index in 0..CRASH_NOTES {
            fs::write(
                source.join(format!("Note{index}.md")),
                crash_note_body(index, false),
            )
            .unwrap();
        }

        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "vault::relocation::tests::killing_the_app_mid_notebook_move_still_recovers",
                "--exact",
            ])
            .env(CRASH_VAULT_VAR, &root)
            .env(crate::machine_local::TEST_ROOT_VAR, &machine_root)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        if let CrashKill::AtClaim(note) = kill {
            command.env(PAUSE_AT_CLAIM_VAR, note.to_string());
        }
        let mut child = command.spawn().unwrap();
        // Wait for the child to reach the move before timing the kill. Sleeping from
        // process spawn instead would measure test-binary startup, and every kill
        // would land before the operation began.
        let signal = root.join(match kill {
            CrashKill::AfterDelay(_) => "child-ready",
            CrashKill::AtClaim(_) => "child-claimed",
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !signal.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let reached = signal.exists();
        if let CrashKill::AfterDelay(delay_ms) = kill {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        }
        let _ = child.kill();
        let _ = child.wait();
        // Checked only after the kill, so a failure never leaves a parked child behind.
        assert!(reached, "{kill:?}: the child never signalled {signal:?}");
        let _ = fs::remove_file(root.join("child-ready"));
        let _ = fs::remove_file(root.join("child-claimed"));

        let manifests = crate::machine_local::relocation_dir(&root).unwrap();
        let interrupted = fs::read_dir(&manifests).unwrap().next().is_some();
        let (restored, failures) = recover_interrupted(&root);
        assert!(failures.is_empty(), "{kill:?}: {failures:?}");

        assert_crash_test_vault_is_whole(&root, kill);

        assert!(
            fs::read_dir(&manifests).unwrap().next().is_none(),
            "{kill:?}: a manifest survived recovery and would replay on the next open"
        );
        fs::remove_dir_all(root).unwrap();
        (interrupted, restored)
    }

    #[cfg(unix)]
    fn perform_crash_test_move(root: &Path) {
        let rewrites = (0..CRASH_NOTES)
            .map(|index| DirectoryRewrite {
                relative_path: PathBuf::from(format!("Note{index}.md")),
                before: crash_note_body(index, false).into_bytes(),
                after: crash_note_body(index, true).into_bytes(),
            })
            .collect();
        fs::write(root.join("child-ready"), b"go").unwrap();
        let transaction = relocate_directory(
            root,
            &root.join("Projects/Launch"),
            &root.join("Archives/Launch"),
            rewrites,
        )
        .expect("the move should start cleanly");
        // Nothing commits: if the kill has not landed yet, wait for it rather than tidying
        // up, so the parent always inspects an interrupted transaction.
        std::mem::forget(transaction);
        std::thread::sleep(std::time::Duration::from_secs(30));
        std::process::exit(0);
    }

    /// Every note is present exactly once, and the notebook is wholly on one side of the
    /// move. A note that exists in neither place, in both, or with torn content is data loss.
    #[cfg(unix)]
    fn assert_crash_test_vault_is_whole(root: &Path, kill: CrashKill) {
        let source = root.join("Projects/Launch");
        let destination = root.join("Archives/Launch");
        let moved = destination.is_dir();
        assert!(
            moved != source.is_dir(),
            "{kill:?}: the notebook is in both places or neither"
        );
        let home = if moved { &destination } else { &source };
        for index in 0..CRASH_NOTES {
            let note = home.join(format!("Note{index}.md"));
            let body = fs::read_to_string(&note)
                .unwrap_or_else(|error| panic!("{kill:?}: lost {note:?}: {error}"));
            assert_eq!(
                body,
                crash_note_body(index, moved),
                "{kill:?}: {note:?} was left half-written"
            );
        }
    }

    #[test]
    fn directory_move_rollback_never_rewrites_a_recreated_source_file() {
        let root = vault("directory-rollback-ownership");
        let source = root.join("Projects/Launch");
        let destination = root.join("Archives/Launch");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("Plan.md"), "project").unwrap();

        let transaction = relocate_directory(
            &root,
            &source,
            &destination,
            vec![directory_rewrite("Plan.md", "project", "archive")],
        )
        .unwrap();
        fs::create_dir(&source).unwrap();
        fs::write(source.join("Plan.md"), "unowned replacement").unwrap();

        let result = transaction.rollback();

        assert!(result.is_err());
        assert_eq!(
            fs::read_to_string(source.join("Plan.md")).unwrap(),
            "unowned replacement"
        );
        assert_eq!(
            fs::read_to_string(destination.join("Plan.md")).unwrap(),
            "project"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn directory_move_rollback_never_rewrites_a_replacement_destination() {
        let root = vault("directory-rollback-destination-ownership");
        let source = root.join("Projects/Launch");
        let destination = root.join("Archives/Launch");
        let displaced = root.join("Archives/MovedByAnotherWriter");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("Plan.md"), "project").unwrap();
        let transaction = relocate_directory(
            &root,
            &source,
            &destination,
            vec![directory_rewrite("Plan.md", "project", "archive")],
        )
        .unwrap();
        fs::rename(&destination, &displaced).unwrap();
        fs::create_dir(&destination).unwrap();
        fs::write(destination.join("Plan.md"), "archive").unwrap();

        let result = transaction.rollback();

        assert!(result.is_err());
        assert_eq!(
            fs::read_to_string(destination.join("Plan.md")).unwrap(),
            "archive"
        );
        assert_eq!(
            fs::read_to_string(displaced.join("Plan.md")).unwrap(),
            "archive"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn directory_move_preserves_a_note_changed_after_preflight() {
        let root = vault("directory-concurrent-edit");
        let source = root.join("Projects/Launch");
        let destination = root.join("Archives/Launch");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("Plan.md"), "project").unwrap();
        let rewrites = vec![directory_rewrite("Plan.md", "project", "archive")];
        fs::write(source.join("Plan.md"), "concurrent edit").unwrap();

        let result = relocate_directory(&root, &source, &destination, rewrites);

        assert!(result.is_err());
        assert_eq!(
            fs::read_to_string(source.join("Plan.md")).unwrap(),
            "concurrent edit"
        );
        assert!(!destination.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn startup_recovery_completes_every_rewrite_in_an_interrupted_directory_move() {
        let root = vault("directory-crash-recovery");
        let source = root.join("Projects/Launch");
        let destination = root.join("Archives/Launch");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("Plan.md"), "project plan").unwrap();
        fs::write(source.join("Draft.md"), "project draft").unwrap();
        let transaction = relocate_directory(
            &root,
            &source,
            &destination,
            vec![
                directory_rewrite("Plan.md", "project plan", "archive plan"),
                directory_rewrite("Draft.md", "project draft", "archive draft"),
            ],
        )
        .unwrap();
        fs::write(destination.join("Draft.md"), "project draft").unwrap();
        drop(transaction);

        let failures = recover_directory_relocations(&root);

        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!(
            fs::read_to_string(destination.join("Plan.md")).unwrap(),
            "archive plan"
        );
        assert_eq!(
            fs::read_to_string(destination.join("Draft.md")).unwrap(),
            "archive draft"
        );
        let manifests = crate::machine_local::relocation_dir(&root).unwrap();
        assert!(fs::read_dir(manifests).unwrap().next().is_none());
        fs::remove_dir_all(root).unwrap();
    }

    /// The notebook `Projects/Kit` with two notes, moved to `Areas/Kit` by an app that died before
    /// it dropped the record.
    fn died_after_a_notebook_move(root: &Path) -> DirectoryRelocation {
        fs::create_dir(root.join("Projects/Kit")).unwrap();
        fs::write(root.join("Projects/Kit/One.md"), "project").unwrap();
        fs::write(root.join("Projects/Kit/Two.md"), "project").unwrap();
        relocate_directory(
            root,
            &root.join("Projects/Kit"),
            &root.join("Areas/Kit"),
            vec![
                directory_rewrite("One.md", "project", "area"),
                directory_rewrite("Two.md", "project", "area"),
            ],
        )
        .unwrap()
    }

    fn move_records(root: &Path) -> usize {
        let records = crate::machine_local::relocation_dir(root).unwrap();
        fs::read_dir(records).unwrap().count()
    }

    #[test]
    fn a_note_deleted_after_a_killed_notebook_move_does_not_stop_recovery() {
        let root = vault("directory-deleted-note");
        drop(died_after_a_notebook_move(&root));
        fs::remove_file(root.join("Areas/Kit/One.md")).unwrap();
        fs::write(root.join("Areas/Kit/Two.md"), "project").unwrap();

        let failures = recover_directory_relocations(&root);

        assert!(failures.is_empty(), "{failures:?}");
        assert!(!root.join("Areas/Kit/One.md").exists());
        assert_eq!(
            fs::read_to_string(root.join("Areas/Kit/Two.md")).unwrap(),
            "area"
        );
        assert_eq!(move_records(&root), 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_notebook_renamed_or_deleted_after_a_killed_move_is_left_alone() {
        for deleted in [true, false] {
            let root = vault("directory-gone");
            drop(died_after_a_notebook_move(&root));
            if deleted {
                fs::remove_dir_all(root.join("Areas/Kit")).unwrap();
            } else {
                fs::rename(root.join("Areas/Kit"), root.join("Areas/New")).unwrap();
                // A new notebook under either name is not the one that was moved.
                fs::create_dir(root.join("Projects/Kit")).unwrap();
                fs::write(root.join("Projects/Kit/One.md"), "area").unwrap();
            }

            let failures = recover_directory_relocations(&root);

            assert!(failures.is_empty(), "{failures:?}");
            assert_eq!(root.join("Areas/New/One.md").exists(), !deleted);
            assert_eq!(move_records(&root), 0);
            if !deleted {
                let new = fs::read_to_string(root.join("Projects/Kit/One.md")).unwrap();
                assert_eq!(new, "area");
            }
            fs::remove_dir_all(root).unwrap();
        }
    }

    /// A notebook, or a folder in it, that the user has moved away and linked to since is not the
    /// app's to change, in the vault or outside it.
    #[test]
    fn a_notebook_move_is_not_finished_through_a_link() {
        for folder in ["Areas/Kit/Sub", "Areas/Kit", "Areas"] {
            for leads_out in [true, false] {
                let root = vault("linked-notebook-move");
                fs::create_dir_all(root.join("Projects/Kit/Sub")).unwrap();
                fs::write(root.join("Projects/Kit/Sub/One.md"), "project").unwrap();
                fs::write(root.join("Projects/Kit/Two.md"), "project").unwrap();
                let moved = relocate_directory(
                    &root,
                    &root.join("Projects/Kit"),
                    &root.join("Areas/Kit"),
                    vec![
                        directory_rewrite("Sub/One.md", "project", "area"),
                        directory_rewrite("Two.md", "project", "area"),
                    ],
                );
                drop(moved.unwrap());
                let (one, two) = (
                    root.join("Areas/Kit/Sub/One.md"),
                    root.join("Areas/Kit/Two.md"),
                );
                fs::write(&one, "project").unwrap();
                fs::write(&two, "project").unwrap();
                let target = if leads_out {
                    outside("notebook-move")
                } else {
                    root.join("Moved")
                };
                move_and_link(&root.join(folder), &target);

                let failures = recover_directory_relocations(&root);

                assert!(failures.is_empty(), "{folder}: {failures:?}");
                assert_eq!(fs::read_to_string(&one).unwrap(), "project", "{folder}");
                // This one is in the notebook still, when only the folder in it was moved.
                let expected = if folder == "Areas/Kit/Sub" {
                    "area"
                } else {
                    "project"
                };
                assert_eq!(fs::read_to_string(&two).unwrap(), expected, "{folder}");
                assert_eq!(move_records(&root), 0);
                fs::remove_dir_all(root).unwrap();
                if leads_out {
                    fs::remove_dir_all(target).unwrap();
                }
            }
        }
    }

    /// The record of a move that was taken back must not come into force again, whichever of its
    /// two files cannot be removed.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn a_notebook_move_that_was_taken_back_is_never_replayed() {
        use crate::fault_sweep::libc_hooks::{watch, Fault};
        let mut step = 1;
        loop {
            let root = vault("directory-rollback");
            let transaction = died_after_a_notebook_move(&root);
            let roots = [
                root.clone(),
                crate::machine_local::relocation_dir(&root).unwrap(),
            ];
            let run = watch(&roots, Fault::Error(step), false, || transaction.rollback());
            let failed = run.steps.get(step - 1).map_or("", String::as_str);
            if failed.starts_with("remove ") && failed.contains("directory-move") {
                assert!(run.result.is_ok(), "{failed}: {:?}", run.result);
            }
            if run.result.is_ok() {
                // The user works on, and then moves the notebook for good.
                fs::write(root.join("Projects/Kit/One.md"), "edited").unwrap();
                fs::rename(root.join("Projects/Kit"), root.join("Areas/Kit")).unwrap();

                let failures = recover_directory_relocations(&root);

                assert!(
                    failures.is_empty(),
                    "{failures:?}, {step} of {:?}",
                    run.steps
                );
                let kept = |name: &str| fs::read_to_string(root.join("Areas/Kit").join(name));
                assert_eq!(kept("One.md").unwrap(), "edited");
                assert_eq!(kept("Two.md").unwrap(), "project");
                assert_eq!(move_records(&root), 0);
            }
            fs::remove_dir_all(root).unwrap();
            if run.steps.len() < step {
                assert!(run.result.is_ok());
                break;
            }
            step += 1;
        }
    }

    /// Fail every step of a rewrite in turn. When it says that it worked, the user deletes or
    /// renames the note, and the old text must not come back at the next start.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn a_rewritten_note_that_was_deleted_never_comes_back() {
        use crate::fault_sweep::libc_hooks::{watch, Fault};
        let mut step = 1;
        let mut failed_cleanups = 0;
        loop {
            let root = vault("rewrite-deleted");
            let note = root.join("Projects/Plan.md");
            fs::write(&note, "old").unwrap();
            let run = watch(
                std::slice::from_ref(&root),
                Fault::Error(step),
                false,
                || rewrite_file(&root, &note, |_| Ok(b"new".to_vec())),
            );
            if run.result.is_ok() {
                assert_eq!(fs::read_to_string(&note).unwrap(), "new");
                fs::rename(&note, root.join("Projects/Renamed.md")).unwrap();
                failed_cleanups += usize::from(root.join(".helixnotes/staging").exists());
            } else {
                assert_eq!(fs::read_to_string(&note).unwrap(), "old");
                fs::remove_file(&note).unwrap();
            }

            assert_eq!(sweep_staging(&root), 0, "{step} of {:?}", run.steps);

            assert!(!note.exists(), "{step} of {:?}", run.steps);
            fs::remove_dir_all(root).unwrap();
            if run.steps.len() < step {
                break;
            }
            step += 1;
        }
        assert!(failed_cleanups > 1, "no step of the cleanup failed");
    }

    /// A start that cannot read what it finds must not take the only copy for litter.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn a_start_that_cannot_look_keeps_the_only_copy() {
        use crate::fault_sweep::libc_hooks::{watch, Fault};
        let mut step = 1;
        loop {
            let root = vault("sweep-unreadable");
            let staged =
                staged_transaction_nested(&root, "Projects/Plan.md", "Plan.md", "only copy");
            fs::write(staged.join(STAGED_REPLACEMENT), "new").unwrap();

            let run = watch(
                std::slice::from_ref(&root),
                Fault::Error(step),
                false,
                || sweep_staging(&root),
            );
            sweep_staging(&root);

            assert_eq!(
                fs::read_to_string(root.join("Projects/Plan.md"))
                    .ok()
                    .as_deref(),
                Some("only copy"),
                "{step} of {:?}",
                run.steps
            );
            fs::remove_dir_all(root).unwrap();
            if run.steps.len() < step {
                break;
            }
            step += 1;
        }
    }

    /// #61: binaries built before manifests were published atomically could be killed
    /// after creating the final filename but before writing its first byte. The directory
    /// move had not started, so startup must discard that inert transaction instead of
    /// leaving the vault permanently blocked on an EOF parse error.
    #[test]
    fn startup_recovery_discards_a_legacy_empty_directory_manifest() {
        let root = vault("empty-directory-manifest");
        let recovery_root = crate::machine_local::relocation_dir(&root).unwrap();
        let transaction_dir = recovery_root.join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&transaction_dir).unwrap();
        fs::write(transaction_dir.join(DIRECTORY_MANIFEST), []).unwrap();

        let failures = recover_directory_relocations(&root);

        assert!(failures.is_empty(), "{failures:?}");
        assert!(
            !transaction_dir.exists(),
            "an empty pre-#61 manifest never authorized a directory move"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn startup_recovery_preserves_a_nonempty_corrupt_directory_manifest() {
        let root = vault("corrupt-directory-manifest");
        let recovery_root = crate::machine_local::relocation_dir(&root).unwrap();
        let transaction_dir = recovery_root.join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&transaction_dir).unwrap();
        let manifest_path = transaction_dir.join(DIRECTORY_MANIFEST);
        fs::write(&manifest_path, b"{").unwrap();

        let failures = recover_directory_relocations(&root);

        assert_eq!(failures.len(), 1);
        assert!(
            failures[0]
                .message
                .contains("could not parse move manifest"),
            "{:?}",
            failures[0]
        );
        assert_eq!(fs::read(&manifest_path).unwrap(), b"{");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_startup_recovery_reports_every_path_and_preserves_the_notebook_tree() {
        let root = vault("directory-recovery-report");
        // Built component by component rather than from a "Projects/Launch" literal: the
        // reported paths are compared as strings, and `join` keeps a forward slash
        // verbatim on Windows while the recovery code produces backslashes.
        let source = root.join("Projects").join("Launch");
        let destination = root.join("Archives").join("Launch");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("Plan.md"), "project").unwrap();
        let transaction = relocate_directory(
            &root,
            &source,
            &destination,
            vec![directory_rewrite("Plan.md", "project", "archive")],
        )
        .unwrap();
        fs::write(destination.join("Plan.md"), "concurrent edit").unwrap();
        drop(transaction);

        let failures = recover_directory_relocations(&root);

        assert_eq!(failures.len(), 1);
        let paths = &failures[0].paths;
        for expected in [
            source.clone(),
            destination.clone(),
            source.join("Plan.md"),
            destination.join("Plan.md"),
        ] {
            assert!(paths.contains(&expected.to_string_lossy().to_string()));
        }
        assert!(!source.exists());
        assert_eq!(
            fs::read_to_string(destination.join("Plan.md")).unwrap(),
            "concurrent edit"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn concurrent_relocations_never_overwrite_each_other() {
        let root = vault("race");
        let destination = root.join("Resources");
        let barrier = Arc::new(Barrier::new(9));
        let handles: Vec<_> = (0..8)
            .map(|index| {
                let source_dir = root.join("Projects").join(format!("source-{index}"));
                fs::create_dir(&source_dir).unwrap();
                let source = source_dir.join("Plan.md");
                fs::write(&source, format!("note-{index}")).unwrap();
                let root = root.clone();
                let destination = destination.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    relocate_file(&root, &source, &destination, OsStr::new("Plan.md"), |raw| {
                        Ok(raw.to_vec())
                    })
                    .unwrap()
                })
            })
            .collect();
        barrier.wait();
        let relocated: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        let mut contents: Vec<_> = relocated
            .iter()
            .map(|path| fs::read_to_string(path).unwrap())
            .collect();
        contents.sort();
        let expected: Vec<_> = (0..8).map(|index| format!("note-{index}")).collect();

        assert_eq!(relocated.iter().collect::<HashSet<_>>().len(), 8);
        assert_eq!(contents, expected);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn source_replacement_is_preserved_instead_of_unlinked() {
        let root = vault("replacement");
        let source = root.join("Projects/Plan.md");
        let displaced = root.join("Projects/original.md");
        fs::write(&source, "original").unwrap();

        let result = relocate_file_with_hook(
            &root,
            &source,
            &root.join("Resources"),
            OsStr::new("Plan.md"),
            |raw| Ok(raw.to_vec()),
            |path| {
                fs::rename(path, &displaced).map_err(|error| error.to_string())?;
                fs::write(path, "autosave replacement").map_err(|error| error.to_string())
            },
        );

        assert!(result.is_err());
        assert_eq!(fs::read_to_string(&source).unwrap(), "autosave replacement");
        assert_eq!(fs::read_to_string(&displaced).unwrap(), "original");
        assert!(!root.join("Resources/Plan.md").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn source_modification_is_preserved_instead_of_unlinked() {
        let root = vault("modified");
        let source = root.join("Projects/Plan.md");
        fs::write(&source, "original").unwrap();
        let result = relocate_file_with_hook(
            &root,
            &source,
            &root.join("Resources"),
            OsStr::new("Plan.md"),
            |raw| Ok(raw.to_vec()),
            |path| fs::write(path, "new autosave").map_err(|error| error.to_string()),
        );

        assert!(result.is_err());
        assert_eq!(fs::read_to_string(&source).unwrap(), "new autosave");
        assert!(!root.join("Resources/Plan.md").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn injected_failure_before_claim_leaves_source_unchanged() {
        let root = vault("fault");
        let source = root.join("Projects/Plan.md");
        fs::write(&source, "precious").unwrap();
        let result = relocate_file_with_hook(
            &root,
            &source,
            &root.join("Resources"),
            OsStr::new("Plan.md"),
            |raw| Ok(raw.to_vec()),
            |_| Err("injected failure".to_string()),
        );

        assert!(result.is_err());
        assert_eq!(fs::read_to_string(&source).unwrap(), "precious");
        assert!(!root.join("Resources/Plan.md").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn files_are_the_same_only_with_every_byte() {
        let root = vault("same-bytes");
        let (one, other) = (root.join("one"), root.join("other"));
        let whole = vec![7; 20_000];
        let mut last_differs = whole.clone();
        last_differs[19_999] = 8;
        for (left, right, same) in [
            (&whole[..], &whole[..], true),
            (&whole, &last_differs, false),
            (&whole, &whole[..19_999], false),
            (&[], &whole, false),
            (&[], &[], true),
        ] {
            fs::write(&one, left).unwrap();
            fs::write(&other, right).unwrap();
            assert_eq!(same_bytes(&one, &other), Ok(same));
        }
        assert!(same_bytes(&one, &root.join("none")).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    /// As in a step of [`crate::fault_sweep::libc_hooks`] before a file goes, in one step or in two.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fn before_it_goes<'a>(step: &'a str, end: &str) -> Option<&'a Path> {
        let (_, path) = step.split_once(' ')?;
        let path = path.split(" -> ").next()?;
        let goes = step.starts_with("remove ") || step.starts_with("rename ");
        (goes && path.ends_with(end)).then_some(Path::new(path))
    }

    /// Another program changes the copy right before it goes, by an edit or by saving it anew.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    const CHANGES_OF_THE_COPY: [fn(&str); 2] = [
        |step| {
            if let Some(copy) = before_it_goes(step, "/Areas/Set/Plan.md") {
                fs::write(copy, "theirs").unwrap();
            }
        },
        |step| {
            if let Some(copy) = before_it_goes(step, "/Areas/Set/Plan.md") {
                fs::remove_file(copy).unwrap();
                fs::write(copy, "theirs").unwrap();
            }
        },
    ];

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn a_copy_that_changes_while_its_move_is_taken_back_stays() {
        use crate::fault_sweep::libc_hooks::{watch, Fault};
        for change in CHANGES_OF_THE_COPY {
            for source_text in ["old", "new autosave"] {
                let root = vault("copy-changes");
                let (source, copy) = (root.join("Plan.md"), root.join("Areas/Set/Plan.md"));
                fs::create_dir_all(root.join("Areas/Set")).unwrap();
                fs::write(&source, "old").unwrap();
                let roots = std::slice::from_ref(&root);
                let run = watch(roots, Fault::Meanwhile(change), false, || {
                    relocate_file_with_hook(
                        &root,
                        &source,
                        &root.join("Areas/Set"),
                        OsStr::new("Plan.md"),
                        |_| Ok(b"new".to_vec()),
                        |path| {
                            if source_text == "old" {
                                return Err("injected failure".to_string());
                            }
                            fs::write(path, source_text).map_err(|error| error.to_string())
                        },
                    )
                });

                let error = run.result.unwrap_err();
                assert_eq!(fs::read_to_string(&source).unwrap(), source_text);
                let left = fs::read_to_string(&copy).ok();
                assert_eq!(left.as_deref(), Some("theirs"));
                assert!(error.contains("changed by another writer"), "{error}");
                assert_eq!(fs::read_dir(root.join("Areas/Set")).unwrap().count(), 1);
                fs::remove_dir_all(root).unwrap();
            }
        }
    }

    /// The two places where recovery takes a copy back.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn a_copy_that_changes_while_recovery_takes_it_back_stays() {
        use crate::fault_sweep::libc_hooks::{watch, Fault};
        for change in CHANGES_OF_THE_COPY {
            for source_text in ["old", "mine"] {
                let root = vault("copy-changes-again");
                let (old, new) = died_in_a_note_move(&root);
                if source_text == "mine" {
                    fs::write(&old, "mine").unwrap();
                    fs::rename(&old, root.join(&note_record(&root).1.claimed[0])).unwrap();
                }
                let roots = std::slice::from_ref(&root);
                let run = watch(roots, Fault::Meanwhile(change), false, || {
                    recover_directory_relocations(&root)
                });

                assert!(run.result.is_empty(), "{:?}", run.result);
                assert_eq!(fs::read_to_string(&old).unwrap(), source_text);
                let left = fs::read_to_string(&new).ok();
                assert_eq!(left.as_deref(), Some("theirs"));
                assert_eq!(fs::read_dir(root.join("Areas/Set")).unwrap().count(), 1);
                assert_eq!(move_records(&root), 0);
                fs::remove_dir_all(root).unwrap();
            }
        }
    }

    /// From another filesystem, where the note cannot be removed.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn a_rescued_copy_that_changes_before_it_is_taken_back_stays() {
        use crate::fault_sweep::libc_hooks::{apart, watch, Act, Fault};
        fn stranded_stays(step: &str) -> bool {
            step.starts_with("remove ") && step.ends_with("/Stranded/Plan.md")
        }
        let cases: [(Act, _); 3] = [
            (stranded_stays, None),
            (
                |step| {
                    CHANGES_OF_THE_COPY[0](step);
                    stranded_stays(step)
                },
                Some("theirs"),
            ),
            (
                |step| {
                    CHANGES_OF_THE_COPY[1](step);
                    stranded_stays(step)
                },
                Some("theirs"),
            ),
        ];
        for (act, left) in cases {
            let root = vault("rescued-copy-changes");
            let (folder, stranded) = (root.join("Areas/Set"), root.join("Stranded/Plan.md"));
            fs::create_dir_all(&folder).unwrap();
            fs::create_dir(root.join("Stranded")).unwrap();
            fs::write(&stranded, "old").unwrap();
            let roots = std::slice::from_ref(&root);
            let run = watch(roots, Fault::MeanwhileFailing(act), false, || {
                apart("Stranded", || {
                    rescue_note(&stranded, &folder, OsStr::new("Plan.md"))
                })
            });

            assert!(run.result.is_err());
            assert_eq!(fs::read_to_string(&stranded).unwrap(), "old");
            let copy = fs::read_to_string(folder.join("Plan.md")).ok();
            assert_eq!(copy.as_deref(), left);
            let count = fs::read_dir(&folder).unwrap().count();
            assert_eq!(count, usize::from(left.is_some()));
            fs::remove_dir_all(root).unwrap();
        }
    }

    /// The app dies in each step of a move that fails, also after the copy has lost its name again.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn a_failed_move_that_is_cut_short_leaves_one_note() {
        use crate::fault_sweep::libc_hooks::{watch, Fault};
        for source_text in ["old", "mine"] {
            for step in 1.. {
                let root = vault("dead-taking-back");
                let records = crate::machine_local::relocation_dir(&root).unwrap();
                let (source, folder) = (root.join("Plan.md"), root.join("Areas/Set"));
                fs::create_dir_all(&folder).unwrap();
                fs::write(&source, "old").unwrap();
                let run = watch(&[root.clone(), records], Fault::Kill(step), false, || {
                    relocate_file_with_hook(
                        &root,
                        &source,
                        &folder,
                        OsStr::new("Plan.md"),
                        |_| Ok(b"new".to_vec()),
                        |path| {
                            if source_text == "old" {
                                return Err("injected failure".to_string());
                            }
                            // On another thread, because it is no step of the app.
                            std::thread::scope(|scope| {
                                scope.spawn(|| fs::write(path, "mine").unwrap());
                            });
                            Ok(())
                        },
                    )
                });
                let failures = recover_directory_relocations(&root);
                sweep_staging(&root);

                // Before that the copy is litter, as other files that a crash leaves.
                let recorded = run.steps[..step.min(run.steps.len()) - 1]
                    .iter()
                    .any(|step| step.starts_with("publish "));
                let context = format!("kill in {step} of {:?}", run.steps);
                assert!(failures.is_empty(), "{failures:?}, {context}");
                let text = fs::read_to_string(&source).unwrap();
                // Where the note and its copy are both there, a changed one is the user's.
                assert!(text == "old" || text == source_text, "{text}, {context}");
                assert!(
                    text == "mine" || !folder.join("Plan.md").exists(),
                    "{context}"
                );
                let is_hidden = |entry: &fs::DirEntry| entry.file_name() != "Plan.md";
                let mut left = fs::read_dir(&folder).unwrap().flatten();
                assert!(
                    !recorded || !left.any(|entry| is_hidden(&entry)),
                    "{context}"
                );
                assert_eq!(move_records(&root), 0, "{context}");
                fs::remove_dir_all(&root).unwrap();
                if run.steps.len() < step {
                    break;
                }
            }
        }
    }

    /// It lost its name to be taken back, and the app died before it was checked.
    #[test]
    fn a_changed_copy_under_its_hidden_name_gets_its_name_again() {
        for (claimed, copy, left) in [
            (false, "new", None),
            (false, "theirs", Some("theirs")),
            (true, "new", None),
            (true, "theirs", Some("theirs")),
        ] {
            let root = vault("hidden-copy");
            let (old, new) = died_in_a_note_move(&root);
            let (_, record) = note_record(&root);
            fs::write(&new, copy).unwrap();
            fs::rename(&new, root.join(&record.staged)).unwrap();
            if claimed {
                fs::write(&old, "mine").unwrap();
                fs::rename(&old, root.join(&record.claimed[0])).unwrap();
            }

            assert!(recover_directory_relocations(&root).is_empty());

            let expected = if claimed { "mine" } else { "old" };
            assert_eq!(fs::read_to_string(&old).unwrap(), expected);
            assert_eq!(fs::read_to_string(&new).ok().as_deref(), left);
            assert!(!root.join(&record.staged).exists());
            assert_eq!(move_records(&root), 0);
            fs::remove_dir_all(root).unwrap();
        }
    }

    /// While the note has both its files, and also when the source changes, which ends the move later.
    #[test]
    fn a_copy_that_was_edited_stays_when_its_move_fails() {
        for source_text in ["original", "new autosave"] {
            let root = vault("copy-edited");
            let source = root.join("Projects/Plan.md");
            let copy = root.join("Resources/Plan.md");
            fs::write(&source, "original").unwrap();
            let result = relocate_file_with_hook(
                &root,
                &source,
                &root.join("Resources"),
                OsStr::new("Plan.md"),
                |raw| Ok(raw.to_vec()),
                |path| {
                    fs::write(&copy, "edited there").unwrap();
                    if source_text == "original" {
                        return Err("injected failure".to_string());
                    }
                    fs::write(path, source_text).map_err(|error| error.to_string())
                },
            );

            let error = result.unwrap_err();
            assert_eq!(fs::read_to_string(&source).unwrap(), source_text);
            let edited = fs::read_to_string(&copy).ok();
            assert_eq!(edited.as_deref(), Some("edited there"));
            assert!(error.contains("changed by another writer"), "{error}");
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn outside_destination_is_rejected_without_writes() {
        let root = vault("outside");
        let outside = std::env::temp_dir().join(format!("outside-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&outside).unwrap();
        let source = root.join("Projects/Plan.md");
        fs::write(&source, "precious").unwrap();
        let result = relocate_file(&root, &source, &outside, OsStr::new("Plan.md"), |raw| {
            Ok(raw.to_vec())
        });

        assert!(result.is_err());
        assert_eq!(fs::read_to_string(source).unwrap(), "precious");
        assert!(fs::read_dir(&outside).unwrap().next().is_none());
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_destination_escape_is_rejected_without_writes() {
        use std::os::unix::fs::symlink;
        let root = vault("symlink");
        let outside = std::env::temp_dir().join(format!("outside-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&outside).unwrap();
        let linked = root.join("Resources/linked");
        symlink(&outside, &linked).unwrap();
        let source = root.join("Projects/Plan.md");
        fs::write(&source, "precious").unwrap();
        let result = relocate_file(&root, &source, &linked, OsStr::new("Plan.md"), |raw| {
            Ok(raw.to_vec())
        });

        assert!(result.is_err());
        assert_eq!(fs::read_to_string(source).unwrap(), "precious");
        assert!(fs::read_dir(&outside).unwrap().next().is_none());
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn invalid_recovery_directory_leaves_no_published_duplicate() {
        use std::os::unix::fs::symlink;
        let root = vault("recovery-symlink");
        let outside = std::env::temp_dir().join(format!("outside-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&outside).unwrap();
        symlink(&outside, root.join(".helixnotes/staging")).unwrap();
        let source = root.join("Projects/Plan.md");
        let destination = root.join("Resources/Plan.md");
        fs::write(&source, "precious").unwrap();

        let result = relocate_file(
            &root,
            &source,
            &root.join("Resources"),
            OsStr::new("Plan.md"),
            |raw| Ok(raw.to_vec()),
        );

        assert!(result.is_err());
        assert_eq!(fs::read_to_string(source).unwrap(), "precious");
        assert!(!destination.exists());
        assert!(fs::read_dir(&outside).unwrap().next().is_none());
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }
}
