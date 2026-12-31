//! Crash-safe whole-file replacement for critical writes (audit D-11).
//!
//! `replace` writes the new bytes to a uniquely named temporary file in the destination's
//! own directory, flushes it with `sync_all`, then atomically replaces the destination:
//!
//! - Unix: `rename(2)` is atomic within one filesystem (hence the same-directory temporary),
//!   and the parent directory is `fsync`ed afterwards so the rename itself survives power loss.
//! - Windows: `MoveFileExW(MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)`, which does
//!   not return until the move is flushed. NTFS has no directory `fsync` to add. Any other
//!   open handle on the destination (Defender, the search indexer, Syncthing hashing, an
//!   external editor) makes the move fail with access denied or a sharing violation, even
//!   with `FILE_SHARE_DELETE`, so it is retried for a short bounded budget first.
//!
//! A reader therefore sees either the complete previous file or the complete new one, never a
//! truncated mix. On any failure the temporary is removed and the destination is untouched.
//! Unix permissions: `Private` files are created `0600`; `Shared` files keep the mode of the
//! file they replace (a new file gets the process umask default). When that mode cannot be read,
//! nothing is written. No temporary is ever more open than the file it is for.

use std::io::Write;
use std::path::Path;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Owner-only on Unix: app config, sync control state, anything holding secrets.
    Private,
    /// Ordinary vault data: notes, Notion maps, shared settings.
    Shared,
}

/// Who can read a new file on Unix. On Windows its folder decides.
pub enum Readers {
    /// Its owner: for the text of a note without a file to go by.
    Owner,
    /// Those of another file.
    Of(std::fs::Permissions),
    /// Those of any new file. Not for the text of a note that is there already.
    Default,
}

impl Readers {
    /// Those of a note, for another file with its text.
    pub fn of(note: &Path) -> std::io::Result<Self> {
        Ok(permissions_of(note)?.map_or(Self::Owner, Self::Of))
    }
}

pub fn replace(path: &Path, data: &[u8], mode: Mode) -> Result<(), String> {
    let readers = match mode {
        Mode::Private => Ok(Readers::Owner),
        Mode::Shared => permissions_of(path).map(|old| old.map_or(Readers::Default, Readers::Of)),
    };
    readers
        .and_then(|readers| {
            stage(path, Name::Any, |temporary| {
                fill(temporary, data, &readers)?;
                #[cfg(test)]
                if tests::FAIL_BEFORE_REPLACE.with(|fail| fail.get()) {
                    return Err(std::io::Error::other("injected failure before replace"));
                }
                Ok(())
            })
        })
        .map_err(|error| error.to_string())
}

/// Create a file that nobody ever sees a part of. Fails with `AlreadyExists` if there is one.
pub fn create(path: &Path, data: &[u8], readers: &Readers) -> std::io::Result<()> {
    stage(path, Name::Free, |temporary| fill(temporary, data, readers))
}

fn fill(temporary: &Path, data: &[u8], readers: &Readers) -> std::io::Result<()> {
    let mut file = match readers {
        // guard-allow weakened-guard: the attribute gives the reason, and fails once the call is gone
        #[expect(clippy::disallowed_methods, reason = "this is the temporary file")]
        Readers::Default => std::fs::File::create_new(temporary)?,
        Readers::Owner | Readers::Of(_) => create_private(temporary)?,
    };
    if let Readers::Of(permissions) = readers {
        file.set_permissions(permissions.clone())?;
    }
    file.write_all(data)?;
    file.sync_all()
}

/// `std::fs::copy`, but nobody ever sees a part of the copy, and a file that was there before stays
/// as it was until the whole copy takes its place.
pub fn copy(source: &Path, destination: &Path) -> std::io::Result<()> {
    stage(destination, Name::Any, |copy| copy_synced(source, copy))
}

/// [`copy`] to a name that must be free: otherwise this fails with `AlreadyExists`.
pub fn copy_new(source: &Path, destination: &Path) -> std::io::Result<()> {
    stage(destination, Name::Free, |copy| copy_synced(source, copy))
}

/// Whether a finished file may take the place of another one.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Name {
    Any,
    Free,
}

/// Let `fill_in` make a whole file beside `path`, and then give it that name.
fn stage(
    path: &Path,
    name: Name,
    fill_in: impl FnOnce(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let temporary = path.with_file_name(temporary_name());
    fill_in(&temporary)
        .and_then(|()| match name {
            Name::Any => atomic_replace(&temporary, path),
            Name::Free => publish_new(&temporary, path),
        })
        .inspect_err(|_| {
            let _ = remove_even_read_only(&temporary);
        })?;
    // The file is there and whole, and the old one is gone, so nothing may be reported as failed.
    if let Err(error) = sync_folder_of(path) {
        log::warn!("A power cut may undo the last change of {path:?}: {error}");
    }
    Ok(())
}

/// Remove a file under a name that other programs can see, but only if `is_ours`. If not, it keeps
/// its name and this is `false`.
///
/// The check is made once the file has a name that nobody else writes to, so what is checked is what
/// goes. Only a program that still has the file open can write into it after that.
pub fn remove_if(
    path: &Path,
    is_ours: impl FnOnce(&Path) -> std::io::Result<bool>,
) -> std::io::Result<bool> {
    remove_through(path, &path.with_file_name(temporary_name()), is_ours)
}

/// [`remove_if`], with a hidden name that a record has, for a start that finds the file under it. The
/// name must be free, and in the same folder.
pub fn remove_through(
    path: &Path,
    hidden: &Path,
    is_ours: impl FnOnce(&Path) -> std::io::Result<bool>,
) -> std::io::Result<bool> {
    atomic_replace(path, hidden)?;
    let removed = is_ours(hidden).and_then(|is_ours| {
        if is_ours {
            remove_even_read_only(hidden)?;
        }
        Ok(is_ours)
    });
    if matches!(removed, Ok(true)) {
        return removed;
    }
    publish_new(hidden, path).map_err(|taken| {
        let why = removed.as_ref().err().map(|error| format!("{error}; "));
        std::io::Error::other(format!(
            "{}{} is now at {}, because it could not get its name back: {taken}",
            why.unwrap_or_default(),
            path.display(),
            hidden.display()
        ))
    })?;
    // Not the kind, which must not look like that of the first step.
    removed.map_err(|error| std::io::Error::other(error.to_string()))
}

// Clearing the read-only attribute is the correct Windows operation. The Clippy lint
// guards against Unix mode-bit widening, but this branch is not compiled on Unix.
#[cfg_attr(windows, allow(clippy::permissions_set_readonly_false))]
pub fn remove_even_read_only(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        let mut permissions = std::fs::metadata(path)?.permissions();
        if permissions.readonly() {
            permissions.set_readonly(false);
            std::fs::set_permissions(path, permissions)?;
        }
    }
    std::fs::remove_file(path)
}

fn copy_synced(source: &Path, copy: &Path) -> std::io::Result<()> {
    // guard-allow weakened-guard: the attribute gives the reason, and fails once the call is gone
    #[expect(clippy::disallowed_methods, reason = "this is the temporary file")]
    std::fs::copy(source, copy)?;
    // Windows flushes only a file that is open for writing, which a read-only one cannot be.
    #[cfg(windows)]
    let copied = std::fs::metadata(copy)?.permissions();
    #[cfg(windows)]
    if copied.readonly() {
        let mut writable = copied.clone();
        #[allow(clippy::permissions_set_readonly_false)]
        writable.set_readonly(false);
        std::fs::set_permissions(copy, writable)?;
    }
    std::fs::OpenOptions::new()
        .read(true)
        .write(cfg!(windows))
        .open(copy)?
        .sync_all()?;
    #[cfg(windows)]
    if copied.readonly() {
        std::fs::set_permissions(copy, copied)?;
    }
    Ok(())
}

/// The file to give [`replace`] or [`copy`] for a path that the user chose: the one a symlink leads
/// to, because they would put a file in the link's place. They would also replace a read-only file,
/// so this refuses one, as writing into it would.
pub fn chosen_target(path: &Path) -> std::io::Result<std::path::PathBuf> {
    let target = if path.is_symlink() {
        match path.canonicalize() {
            // It leads to a file that is not there yet.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let next = std::fs::read_link(path)?;
                return chosen_target(&path.with_file_name("").join(next));
            }
            target => target?,
        }
    } else {
        path.to_path_buf()
    };
    match std::fs::metadata(&target) {
        Ok(metadata) if metadata.permissions().readonly() => Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "the file is read-only",
        )),
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(target),
    }
}

/// Make the names in the folder of `path` last. See [`sync_folder`].
pub fn sync_folder_of(path: &Path) -> std::io::Result<()> {
    let folder = path
        .parent()
        .filter(|folder| !folder.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    sync_folder(folder)
}

/// Make the names in a folder last. Some shared folders of virtual machines have no such flush, and
/// refusing would leave a vault there without new files.
#[cfg(unix)]
pub fn sync_folder(folder: &Path) -> std::io::Result<()> {
    match std::fs::File::open(folder)?.sync_all() {
        Err(error) if has_no_such_call(&error) => Ok(()),
        synced => synced,
    }
}

/// Stable Rust has no flush of a folder on Windows. The files in it are always flushed themselves.
#[cfg(not(unix))]
pub fn sync_folder(_folder: &Path) -> std::io::Result<()> {
    Ok(())
}

/// The permissions that the next version of a file has to get. `None` if there is no file yet, and
/// always on Windows, where a new file gets those of its folder.
pub fn permissions_of(path: &Path) -> std::io::Result<Option<std::fs::Permissions>> {
    if cfg!(windows) {
        return Ok(None);
    }
    match std::fs::metadata(path) {
        Ok(metadata) => Ok(Some(metadata.permissions())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        // Not known to be open to others, so the next version must not be.
        Err(error) => Err(error),
    }
}

/// Create a file that only its owner can read on Unix, for text that is to get the permissions of
/// another file, or that nobody else has to read.
pub fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    // guard-allow weakened-guard: the attribute gives the reason, and fails once the call is gone
    #[expect(
        clippy::disallowed_methods,
        reason = "for the unfinished files of callers that publish them"
    )]
    options.create_new(true).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// Why a folder could not be renamed, in words. Unlike a file it is never copied instead.
pub fn explain_rename(error: &std::io::Error) -> String {
    match error.kind() {
        std::io::ErrorKind::CrossesDevices => {
            "a notebook cannot be moved to another drive or mounted folder".to_string()
        }
        _ => error.to_string(),
    }
}

/// A name for a file that is not finished yet. Sync ignores hidden `.tmp` files. Not made from the
/// name of the finished file, which may be as long as the filesystem allows, or not be UTF-8.
pub fn temporary_name() -> String {
    let (before, after) = TEMPORARY;
    format!("{before}{}{after}", uuid::Uuid::new_v4())
}

/// What stands before and after the id in the names of the app's unfinished files.
type NameParts = (&'static str, &'static str);
const TEMPORARY: NameParts = (".", ".tmp");
/// An archive of the vault that is still being written.
pub const UNFINISHED_BACKUP: NameParts = (".second-brain-backup-", ".tmp");
/// Marks a notebook that is being moved.
pub const MOVE_MARKER: NameParts = (".helixnotes-directory-move-", "");

pub fn is_temporary_name(name: &std::ffi::OsStr) -> bool {
    has_id_between(name, TEMPORARY)
}

/// Whether the app gave this name to a file that it has not finished with, of any kind.
pub fn is_unfinished_name(name: &std::ffi::OsStr) -> bool {
    [TEMPORARY, UNFINISHED_BACKUP, MOVE_MARKER]
        .into_iter()
        .any(|parts| has_id_between(name, parts))
}

/// Whether a name is one that the app made, and not one of a user that looks like it.
pub fn has_id_between(name: &std::ffi::OsStr, (before, after): NameParts) -> bool {
    name.to_str()
        .and_then(|name| name.strip_prefix(before)?.strip_suffix(after))
        .is_some_and(|id| uuid::Uuid::try_parse(id).is_ok_and(|uuid| uuid.to_string() == id))
}

/// Move a finished file to `destination` in one step, so that nobody sees a part of it there, and
/// only if that name is free: otherwise this fails with `AlreadyExists`. After any failure the
/// file is still at `source`.
///
/// The caller syncs the destination's directory.
///
/// Rclone, some other FUSE mounts and shared folders of virtual machines can only do it in the two
/// steps of [`rename_if_free`].
#[cfg(not(windows))]
pub fn publish_new(source: &Path, destination: &Path) -> std::io::Result<()> {
    if name_new(source, destination)? {
        // The file has its name. A second one for it in the caller's scratch folder is litter.
        let _ = std::fs::remove_file(source);
    }
    Ok(())
}

/// Give a file or folder a name that is free. `true` if a file still has its first one too.
#[cfg(not(windows))]
fn name_new(source: &Path, destination: &Path) -> std::io::Result<bool> {
    // Not every filesystem has it: NFS and some FUSE mounts do not.
    match rename_exclusive(source, destination) {
        Err(error) if is_unsupported(&error) => {}
        result => return result.map(|()| false),
    }
    match std::fs::hard_link(source, destination) {
        Ok(()) => Ok(true),
        Err(error)
            if is_unsupported(&error) || error.kind() == std::io::ErrorKind::TooManyLinks =>
        {
            rename_if_free(source, destination).map(|()| false)
        }
        Err(error) => Err(error),
    }
}

/// Whether the filesystem has no such rename or hard link. For a link, also to a folder, Linux says
/// `EPERM`. Any other error is one that another way must not hide.
#[cfg(not(windows))]
fn is_unsupported(error: &std::io::Error) -> bool {
    const EPERM: i32 = 1;
    has_no_such_call(error) || error.raw_os_error() == Some(EPERM)
}

/// Whether the filesystem has no such call. Linux says `EINVAL` for the one-step rename and for the
/// flush of a folder.
#[cfg(not(windows))]
fn has_no_such_call(error: &std::io::Error) -> bool {
    use std::io::ErrorKind::{InvalidInput, Unsupported};
    // What macOS says, which `ErrorKind` does not know.
    const MACOS_ENOTSUP: i32 = 45;
    matches!(error.kind(), InvalidInput | Unsupported)
        || cfg!(target_os = "macos") && error.raw_os_error() == Some(MACOS_ENOTSUP)
}

// shortcut: what another program puts under the name between the two steps is replaced, if it is a
// file or an empty folder. Only where the filesystem has no better way, so there is nothing to
// change to: a vault there would get no new notes if this refused, and an empty file that keeps the
// name would be an empty note after a crash.
#[cfg(not(windows))]
// guard-allow weakened-guard: the attribute gives the reason, and fails once the call is gone
#[expect(
    clippy::disallowed_methods,
    reason = "the name was free one step before"
)]
fn rename_if_free(source: &Path, destination: &Path) -> std::io::Result<()> {
    // Between threads of the app it is one step.
    static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _turn = ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match std::fs::symlink_metadata(destination) {
        Ok(_) => Err(std::io::ErrorKind::AlreadyExists.into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::rename(source, destination)
        }
        Err(error) => Err(error),
    }
}

/// A rename that fails when the new name is taken, which `std::fs` does not have.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn rename_exclusive(source: &Path, destination: &Path) -> std::io::Result<()> {
    use std::ffi::{c_char, c_int, c_uint, CString};
    use std::os::unix::ffi::OsStrExt;

    let source = CString::new(source.as_os_str().as_bytes())?;
    let destination = CString::new(destination.as_os_str().as_bytes())?;
    #[cfg(target_os = "linux")]
    let result = {
        extern "C" {
            fn renameat2(
                from_dir: c_int,
                from: *const c_char,
                to_dir: c_int,
                to: *const c_char,
                flags: c_uint,
            ) -> c_int;
        }
        const AT_FDCWD: c_int = -100;
        const RENAME_NOREPLACE: c_uint = 1;
        // SAFETY: both strings are NUL-terminated and remain alive for the call.
        unsafe {
            renameat2(
                AT_FDCWD,
                source.as_ptr(),
                AT_FDCWD,
                destination.as_ptr(),
                RENAME_NOREPLACE,
            )
        }
    };
    #[cfg(target_os = "macos")]
    let result = {
        extern "C" {
            fn renamex_np(from: *const c_char, to: *const c_char, flags: c_uint) -> c_int;
        }
        const RENAME_EXCL: c_uint = 4;
        // SAFETY: both strings are NUL-terminated and remain alive for the call.
        unsafe { renamex_np(source.as_ptr(), destination.as_ptr(), RENAME_EXCL) }
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn rename_exclusive(_: &Path, _: &Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(windows)]
pub fn publish_new(source: &Path, destination: &Path) -> std::io::Result<()> {
    move_file(source, destination, 0)
}

/// Give a file or folder another name or place, and only if that name is free: otherwise this fails
/// with `AlreadyExists`. `fs::rename` would take the place of a file or of an empty folder.
///
/// After any failure it still has its old name, and the new one only if another program has changed
/// one of the two meanwhile, which the error says. Unlike with [`publish_new`], that is a name people
/// know, so a file that cannot give it up has not moved.
#[cfg(not(windows))]
pub fn rename_new(source: &Path, destination: &Path) -> std::io::Result<()> {
    if !name_new(source, destination)? {
        return Ok(());
    }
    use std::os::unix::fs::MetadataExt;
    let file = |path: &Path| std::fs::symlink_metadata(path).map(|file| (file.dev(), file.ino()));
    // While both are names of one file, nothing goes with either.
    let drop_name = |name, other| remove_if(name, |hidden| Ok(file(other)? == file(hidden)?));
    let changed = "another program changed one of the two";
    let error = match drop_name(source, destination) {
        Ok(true) => return Ok(()),
        // Another program has removed the old name, so the file has moved.
        Err(gone) if gone.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Ok(false) => std::io::Error::other(changed),
        Err(error) => error,
    };
    let stays = match drop_name(destination, source) {
        Ok(true) => return Err(error),
        Err(gone) if gone.kind() == std::io::ErrorKind::NotFound => return Err(error),
        Ok(false) => changed.to_string(),
        Err(why) => why.to_string(),
    };
    Err(std::io::Error::new(
        error.kind(),
        format!("{error}; {} stays: {stays}", destination.display()),
    ))
}

#[cfg(windows)]
pub fn rename_new(source: &Path, destination: &Path) -> std::io::Result<()> {
    publish_new(source, destination)
}

#[cfg(not(windows))]
// guard-allow weakened-guard: the attribute gives the reason, and fails once the call is gone
#[expect(
    clippy::disallowed_methods,
    reason = "taking the place of the old file is the purpose"
)]
fn atomic_replace(source: &Path, destination: &Path) -> std::io::Result<()> {
    std::fs::rename(source, destination)
}

#[cfg(windows)]
fn atomic_replace(source: &Path, destination: &Path) -> std::io::Result<()> {
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    move_file(source, destination, MOVEFILE_REPLACE_EXISTING)
}

#[cfg(windows)]
fn move_file(source: &Path, destination: &Path, flags: u32) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;

    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(existing_filename: *const u16, new_filename: *const u16, flags: u32) -> i32;
    }

    // `std::fs` lifts the 260-character limit by itself, but this call is not made through it. Only
    // the `\\?\` form that `canonicalize` returns is free of the limit.
    const LONG_PATH: usize = 248;
    let wide = |path: &Path| -> Vec<u16> {
        let long = path.as_os_str().encode_wide().count() >= LONG_PATH;
        let folder = path.parent().filter(|_| long);
        let path = match (folder.map(Path::canonicalize), path.file_name()) {
            (Some(Ok(folder)), Some(name)) => folder.join(name),
            _ => path.to_path_buf(),
        };
        path.as_os_str().encode_wide().chain(Some(0)).collect()
    };
    let (source, destination) = (wide(source), wide(destination));
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_SHARING_VIOLATION: i32 = 32;

    for attempt in 1..=REPLACE_ATTEMPTS {
        // SAFETY: both buffers are NUL-terminated and remain alive for the call.
        let replaced = unsafe {
            MoveFileExW(
                source.as_ptr(),
                destination.as_ptr(),
                flags | MOVEFILE_WRITE_THROUGH,
            )
        };
        if replaced != 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        let transient = matches!(
            error.raw_os_error(),
            Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION)
        );
        if !transient || attempt == REPLACE_ATTEMPTS {
            return Err(error);
        }
        std::thread::sleep(REPLACE_RETRY_WAIT);
    }
    unreachable!("the final replace attempt always returns")
}

/// Same shape as the search index's commit retry (PR #74), with a longer budget (~250 ms):
/// a scanner holding a note open is the common case, not an edge case.
#[cfg(windows)]
const REPLACE_ATTEMPTS: usize = 11;
#[cfg(windows)]
const REPLACE_RETRY_WAIT: std::time::Duration = std::time::Duration::from_millis(25);

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        pub(crate) static FAIL_BEFORE_REPLACE: Cell<bool> = const { Cell::new(false) };
    }

    /// Runs `body` with every `replace` on this thread failing after its temporary is
    /// fully written — the moment a crash would leave the most on disk.
    pub(crate) fn with_interrupted_replace<T>(body: impl FnOnce() -> T) -> T {
        FAIL_BEFORE_REPLACE.with(|fail| fail.set(true));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body));
        FAIL_BEFORE_REPLACE.with(|fail| fail.set(false));
        result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    }

    fn scratch() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("sb-durable-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn entries(dir: &Path) -> usize {
        std::fs::read_dir(dir).unwrap().count()
    }

    #[test]
    fn publish_new_moves_a_file_and_refuses_a_name_that_is_taken() {
        let dir = scratch();
        let (source, free, taken) = (dir.join("copy"), dir.join("new.md"), dir.join("old.md"));
        std::fs::write(&source, b"new").unwrap();
        std::fs::write(&taken, b"old").unwrap();

        let error = publish_new(&source, &taken).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&source).unwrap(), b"new");
        assert_eq!(std::fs::read(&taken).unwrap(), b"old");

        publish_new(&source, &free).unwrap();
        assert_eq!(std::fs::read(&free).unwrap(), b"new");
        assert!(!source.exists());
        assert_eq!(entries(&dir), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn publish_new_looks_for_another_way_only_where_the_filesystem_has_none() {
        let unsupported = |code| is_unsupported(&std::io::Error::from_raw_os_error(code));
        // EPERM, EINVAL, ENOSYS, ENOTSUP
        assert_eq!([1, 22, 38, 95].map(unsupported), [true; 4]);
        // EIO, EACCES, EXDEV, ENOSPC, EROFS
        assert_eq!([5, 13, 18, 28, 30].map(unsupported), [false; 5]);
    }

    /// As in a shared folder of a virtual machine.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn a_new_file_stays_where_its_folder_has_no_flush() {
        use crate::fault_sweep::libc_hooks::{watch, without, Fault};
        let dir = scratch();
        let roots = std::slice::from_ref(&dir);
        let make = |name: &str, fault| {
            let path = dir.join(name);
            let run = watch(roots, fault, false, || {
                create(&path, b"new", &Readers::Owner)
            });
            let said = run.result.map_err(|error| error.kind());
            (said, std::fs::read(path).ok(), run.steps)
        };
        let (said, text, steps) = without(&["flush folder"], || make("a.md", Fault::None));
        assert_eq!((said, text.as_deref()), (Ok(()), Some(&b"new"[..])));
        assert!(steps.last().unwrap().starts_with("flush folder "));
        // It is whole and has its name, so an error of the disk does not take it away either.
        let (said, text, _) = make("b.md", Fault::Error(steps.len()));
        assert_eq!((said, text.as_deref()), (Ok(()), Some(&b"new"[..])));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Where a file has both names for a moment, and then cannot give up the first one. Another program
    /// saves one of them before the second one goes.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn rename_new_takes_the_new_name_back_only_while_both_are_of_one_file() {
        use crate::fault_sweep::libc_hooks::{watch, without, Act, Fault};
        const THEIRS: &str = "what another program wrote";
        fn the_old_one_cannot_go(step: &str) -> bool {
            // In two steps, or in one.
            step.starts_with("rename ") && step.contains("/old.md -> ")
                || step.starts_with("remove ") && step.ends_with("/old.md")
        }
        /// The folder, before the new name goes, in one step or in two.
        fn before_the_new_one_goes(step: &str) -> Option<&Path> {
            let (_, path) = step.split_once(' ')?;
            let path = path.split(" -> ").next()?;
            let goes = step.starts_with("remove ") || step.starts_with("rename ");
            (goes && path.ends_with("/new.md")).then(|| Path::new(path).parent().unwrap())
        }
        fn save(note: &Path) {
            std::fs::remove_file(note).unwrap();
            std::fs::write(note, THEIRS).unwrap();
        }
        let edited = |step: &str| {
            if let Some(folder) = before_the_new_one_goes(step) {
                std::fs::write(folder.join("new.md"), THEIRS).unwrap();
            }
            the_old_one_cannot_go(step)
        };
        let new_saved = |step: &str| {
            if let Some(folder) = before_the_new_one_goes(step) {
                save(&folder.join("new.md"));
            }
            the_old_one_cannot_go(step)
        };
        let old_saved = |step: &str| {
            if let Some(folder) = before_the_new_one_goes(step) {
                save(&folder.join("old.md"));
            }
            the_old_one_cannot_go(step)
        };
        let old_saved_before_it_goes = |step: &str| {
            if the_old_one_cannot_go(step) {
                let old = &step["rename ".len()..].split(" -> ").next().unwrap();
                save(Path::new(old));
            }
            false
        };
        let cases: [(Act, _, _); 5] = [
            (the_old_one_cannot_go, "text", None),
            // It is one file, so the edit is there under the old name.
            (edited, THEIRS, None),
            (new_saved, "text", Some(THEIRS)),
            (old_saved, THEIRS, Some("text")),
            (old_saved_before_it_goes, THEIRS, Some("text")),
        ];
        for (act, at_old, at_new) in cases {
            let dir = scratch();
            let (old, new) = (dir.join("old.md"), dir.join("new.md"));
            std::fs::write(&old, "text").unwrap();
            let run = without(&["publish"], || {
                let fault = Fault::MeanwhileFailing(act);
                watch(std::slice::from_ref(&dir), fault, false, || {
                    rename_new(&old, &new)
                })
            });
            let error = run.result.unwrap_err().to_string();
            let read = |path: &Path| std::fs::read_to_string(path).ok();
            assert_eq!(read(&old).as_deref(), Some(at_old));
            assert_eq!(read(&new).as_deref(), at_new);
            let named = format!("{} stays: another program", new.display());
            assert_eq!(error.contains(&named), at_new.is_some(), "{error}");
            assert_eq!(entries(&dir), 1 + usize::from(at_new.is_some()));
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn a_file_goes_only_if_it_is_ours_and_else_keeps_its_name() {
        let dir = scratch();
        let (note, hidden) = (dir.join("note.md"), dir.join("hidden"));
        let read = |path: &Path| std::fs::read_to_string(path).ok();
        let has = |text| move |path: &Path| Ok(std::fs::read(path)? == text);
        std::fs::write(&note, "theirs").unwrap();

        assert!(!remove_if(&note, has(b"ours".as_slice())).unwrap());
        assert_eq!(read(&note).as_deref(), Some("theirs"));
        let unknown = |_: &Path| Err(std::io::ErrorKind::NotFound.into());
        let error = remove_if(&note, unknown).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::Other);
        assert_eq!(read(&note).as_deref(), Some("theirs"));

        // Another one takes the name during the check.
        let error = remove_through(&note, &hidden, |_| {
            std::fs::write(&note, "a new one")?;
            Ok(false)
        })
        .unwrap_err();
        assert!(error.to_string().contains(hidden.to_str().unwrap()));
        assert_eq!(read(&hidden).as_deref(), Some("theirs"));
        assert_eq!(read(&note).as_deref(), Some("a new one"));

        assert!(remove_if(&note, has(b"a new one".as_slice())).unwrap());
        let error = remove_if(&note, |_| Ok(true)).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(entries(&dir), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn publish_new_replaces_nothing_where_the_filesystem_cannot_promise_it() {
        use crate::fault_sweep::libc_hooks::{watch, without, Fault};
        let dir = scratch();
        let (source, file, link) = (dir.join("copy"), dir.join("a.md"), dir.join("b.md"));
        std::fs::write(&source, b"new").unwrap();
        std::fs::write(&file, b"old").unwrap();
        std::os::unix::fs::symlink("nowhere", &link).unwrap();
        for taken in [&file, &link] {
            let run = without(&["publish", "link"], || {
                watch(std::slice::from_ref(&dir), Fault::None, false, || {
                    publish_new(&source, taken)
                })
            });
            let error = run.result.unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
            assert_eq!(std::fs::read(&source).unwrap(), b"new");
        }
        assert_eq!(std::fs::read(&file).unwrap(), b"old");
        assert!(link.is_symlink());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_chosen_symlink_to_a_file_that_is_not_there_yet_gives_that_file() {
        let dir = scratch();
        std::fs::create_dir(dir.join("real")).unwrap();
        for (link, target) in [("a", "b"), ("b", "real/new.txt")] {
            std::os::unix::fs::symlink(target, dir.join(link)).unwrap();
        }
        let target = chosen_target(&dir.join("a")).map_err(|error| error.kind());
        assert_eq!(target, Ok(dir.join("real/new.txt")));
        let around = dir.join("around");
        std::os::unix::fs::symlink(&around, &around).unwrap();
        chosen_target(&around).unwrap_err();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(not(windows))]
    #[test]
    fn rename_if_free_gives_a_name_to_one_thread_only() {
        for _ in 0..50 {
            let dir = scratch();
            let note = dir.join("note.md");
            let start = std::sync::Barrier::new(8);
            let moved = std::thread::scope(|scope| {
                let threads: Vec<_> = (0..8)
                    .map(|index| {
                        let (source, note, start) = (dir.join(index.to_string()), &note, &start);
                        std::fs::write(&source, "text").unwrap();
                        scope.spawn(move || {
                            start.wait();
                            rename_if_free(&source, note).is_ok()
                        })
                    })
                    .collect();
                let moved = threads.into_iter().map(|thread| thread.join().unwrap());
                moved.filter(|moved| *moved).count()
            });
            assert_eq!((moved, entries(&dir)), (1, 8));
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    /// On filesystems with and without a rename that replaces nothing, and with and without hard
    /// links, whatever step the app dies in or sees fail.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn publish_new_never_shows_a_part_of_the_file() {
        use crate::fault_sweep::libc_hooks::{watch, without, Fault};
        for missing in [&[][..], &["publish"], &["link"], &["publish", "link"]] {
            for step in 0..6 {
                for fault in [Fault::None, Fault::Error(step), Fault::Kill(step)] {
                    let dir = scratch();
                    let (source, note) = (dir.join("copy"), dir.join("note.md"));
                    std::fs::write(&source, b"whole").unwrap();
                    let run = without(missing, || {
                        watch(std::slice::from_ref(&dir), fault, false, || {
                            publish_new(&source, &note)
                        })
                    });
                    let read = |path: &Path| std::fs::read(path).ok();
                    let case = format!("{step} of {:?}, without {missing:?}", run.steps);
                    if let Some(bytes) = read(&note) {
                        assert_eq!(bytes, b"whole", "{case}");
                    }
                    // What fails for another reason is tried in no other way.
                    let failed = run.steps.get(step.wrapping_sub(1));
                    if matches!(fault, Fault::Error(_))
                        && failed.is_some_and(|step| {
                            !step.starts_with("remove")
                                && !missing.iter().any(|missing| step.starts_with(missing))
                        })
                    {
                        assert!(run.result.is_err(), "{case}");
                    }
                    if matches!(fault, Fault::None) {
                        assert!(run.result.is_ok(), "{case}");
                    }
                    if run.result.is_err() {
                        assert_eq!(read(&source).as_deref(), Some(&b"whole"[..]), "{case}");
                        assert_eq!(read(&note), None, "{case}");
                    }
                    std::fs::remove_dir_all(dir).unwrap();
                }
            }
        }
    }

    #[test]
    fn replace_takes_every_name_the_filesystem_takes() {
        let dir = scratch();
        #[cfg_attr(any(windows, target_os = "macos"), allow(unused_mut))]
        let mut names = vec![std::ffi::OsString::from("n".repeat(251) + ".md")];
        // macOS refuses such a name itself.
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            use std::os::unix::ffi::OsStrExt;
            names.push(std::ffi::OsStr::from_bytes(b"caf\xe9.md").to_owned());
        }
        for name in names {
            let path = dir.join(name);
            std::fs::write(&path, b"old").unwrap();
            replace(&path, b"new", Mode::Shared).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), b"new");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_copy_of_a_read_only_file_replaces_one_only_where_it_may() {
        let dir = scratch();
        let (source, taken) = (dir.join("source"), dir.join("taken"));
        std::fs::write(&source, b"new").unwrap();
        std::fs::write(&taken, b"old").unwrap();
        let writable = std::fs::metadata(&source).unwrap().permissions();
        let mut read_only = writable.clone();
        read_only.set_readonly(true);
        std::fs::set_permissions(&source, read_only).unwrap();

        let error = copy_new(&source, &taken).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&taken).unwrap(), b"old");
        copy(&source, &taken).unwrap();
        assert_eq!(std::fs::read(&taken).unwrap(), b"new");
        assert!(std::fs::metadata(&taken).unwrap().permissions().readonly());
        assert_eq!(entries(&dir), 2, "no temporary is left behind");

        for path in [&source, &taken] {
            std::fs::set_permissions(path, writable.clone()).unwrap();
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rename_new_moves_a_file_or_a_folder_and_refuses_a_name_that_is_taken() {
        type Rename = fn(&Path, &Path) -> std::io::Result<()>;
        let renames: &[Rename] = &[
            rename_new,
            // Filesystems without the one-step rename, and without hard links either.
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            |source, destination| rename_new_without(&["publish"], source, destination),
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            |source, destination| rename_new_without(&["publish", "link"], source, destination),
        ];
        for rename in renames {
            let dir = scratch();
            let (kit, set) = (dir.join("Kit"), dir.join("Set"));
            for folder in [&kit, &set] {
                std::fs::create_dir(folder).unwrap();
            }
            let (note, taken) = (kit.join("note.md"), kit.join("taken.md"));
            std::fs::write(&note, "text").unwrap();
            std::fs::write(&taken, "other").unwrap();

            // An empty folder, which `fs::rename` replaces on Unix.
            for (source, destination) in [(&kit, &set), (&note, &taken)] {
                let error = rename(source, destination).unwrap_err();
                assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
            }
            assert_eq!(std::fs::read(&note).unwrap(), b"text");
            assert_eq!(std::fs::read(&taken).unwrap(), b"other");

            std::fs::remove_dir(&set).unwrap();
            rename(&note, &kit.join("free.md")).unwrap();
            rename(&kit, &set).unwrap();
            assert_eq!(std::fs::read(set.join("free.md")).unwrap(), b"text");
            assert_eq!((entries(&set), entries(&dir)), (2, 1));
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fn rename_new_without(
        steps: &'static [&'static str],
        source: &Path,
        destination: &Path,
    ) -> std::io::Result<()> {
        use crate::fault_sweep::libc_hooks::{watch, without, Fault};
        let folder = [source.parent().unwrap().to_path_buf()];
        let run = || {
            watch(&folder, Fault::None, false, || {
                rename_new(source, destination)
            })
        };
        without(steps, run).result
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn rename_new_tries_nothing_else_after_an_error() {
        use crate::fault_sweep::libc_hooks::{watch, Fault};
        let dir = scratch();
        let (kit, set) = (dir.join("Kit"), dir.join("Set"));
        std::fs::create_dir(&kit).unwrap();
        let mut refused = false;
        for at in 1.. {
            let run = watch(std::slice::from_ref(&dir), Fault::Error(at), false, || {
                rename_new(&kit, &set)
            });
            if run.steps.len() < at {
                break;
            }
            if run.steps[at - 1].starts_with("publish ") {
                assert!(run.result.is_err(), "{:?}", run.steps);
                assert!(kit.exists() && !set.exists());
                refused = true;
            }
        }
        assert!(refused);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Only the case of a name changes. Where that names the same folder, it is not in its own way.
    #[cfg(windows)]
    #[test]
    fn rename_new_changes_the_case_of_a_name() {
        let dir = scratch();
        std::fs::create_dir(dir.join("notes")).unwrap();
        rename_new(&dir.join("notes"), &dir.join("Notes")).unwrap();
        let name = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap();
        assert_eq!(name.file_name(), "Notes");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_path_over_the_windows_limit_is_no_obstacle() {
        let dir = scratch();
        let deep = dir.join("d".repeat(150)).join("e".repeat(150));
        std::fs::create_dir_all(&deep).unwrap();
        let (copy, note) = (deep.join("copy"), deep.join("note.md"));
        std::fs::write(&copy, b"old").unwrap();

        publish_new(&copy, &note).unwrap();
        assert_eq!(std::fs::read(&note).unwrap(), b"old");
        replace(&note, b"new", Mode::Shared).unwrap();
        assert_eq!(std::fs::read(&note).unwrap(), b"new");
        assert_eq!(entries(&deep), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn replaces_existing_content() {
        let dir = scratch();
        let path = dir.join("note.md");
        std::fs::write(&path, "old").unwrap();
        replace(&path, b"new", Mode::Shared).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(entries(&dir), 1, "no temporary is left behind");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_interrupted_replace_keeps_the_previous_good_content() {
        let dir = scratch();
        let path = dir.join("config.json");
        std::fs::write(&path, "previous good").unwrap();
        let error = with_interrupted_replace(|| replace(&path, b"half", Mode::Private));
        assert!(error.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "previous good");
        assert_eq!(entries(&dir), 1, "the temporary is cleaned up");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failed_temporary_write_leaves_the_destination_untouched() {
        let dir = scratch();
        let path = dir.join("missing-parent").join("file.json");
        assert!(replace(&path, b"data", Mode::Shared).is_err());
        assert!(!path.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_briefly_held_destination_is_replaced_after_it_is_released() {
        let dir = scratch();
        let path = dir.join("note.md");
        std::fs::write(&path, "old").unwrap();
        let holder = std::fs::File::open(&path).unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            drop(holder);
        });
        replace(&path, b"new", Mode::Shared).unwrap();
        release.join().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(entries(&dir), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_destination_held_past_the_retry_budget_fails_with_old_content_intact() {
        let dir = scratch();
        let path = dir.join("note.md");
        std::fs::write(&path, "old").unwrap();
        let holder = std::fs::File::open(&path).unwrap();
        assert!(replace(&path, b"new", Mode::Shared).is_err());
        drop(holder);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
        assert_eq!(entries(&dir), 1, "the temporary is cleaned up");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Whatever step fails, in a lookup too, a private file is never published with the
    /// permissions of a new one.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn a_failed_step_never_opens_a_private_file_to_others() {
        use crate::fault_sweep::libc_hooks::{files, watch, Fault};
        use std::os::unix::fs::PermissionsExt;
        for step in 1.. {
            let dir = scratch();
            let path = dir.join("note.md");
            std::fs::write(&path, "old").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            let roots = std::slice::from_ref(&dir);
            let run = watch(roots, Fault::Error(step), false, || {
                replace(&path, b"new", Mode::Shared)
            });
            let text = if run.result.is_ok() { "new" } else { "old" };
            assert_eq!(
                files(roots).into_values().flatten().collect::<Vec<_>>(),
                [(text.into(), 0o600)],
                "{step} of {:?}",
                run.steps
            );
            std::fs::remove_dir_all(dir).unwrap();
            if step > run.steps.len() {
                break;
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn private_files_are_owner_only_and_shared_files_keep_their_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch();
        let private = dir.join("config.json");
        std::fs::write(&private, "old").unwrap();
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o644)).unwrap();
        replace(&private, b"secret", Mode::Private).unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&private), 0o600);

        let shared = dir.join("note.md");
        std::fs::write(&shared, "old").unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o640)).unwrap();
        replace(&shared, b"new", Mode::Shared).unwrap();
        assert_eq!(mode(&shared), 0o640);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
