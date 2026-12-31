//! Every file step of a swept operation, made to fail or to be the last one the process takes.
//!
//! The standard library reaches the disk through libc, and a function defined in the test
//! executable is used in place of the shared library's. So the functions below see each step of
//! the production code (its reads, `exists()` checks and directory walks as much as its writes)
//! while that code keeps its plain `std::fs` calls, which Clippy can still judge. Nothing here is
//! compiled into the app.
//!
//! Only the thread that called [`watch`] is affected, and only for paths under its roots. A change
//! on disk that no step accounts for is reported by [`Watched::unseen`], and
//! `every_file_call_of_std_is_a_step` fails if the standard library starts using another function.

#![cfg(test)]

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::ffi::{c_char, c_int, c_void, CStr, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

const EPERM: c_int = 1;
const EIO: c_int = 5;
const EXDEV: c_int = 18;
const EINVAL: c_int = 22;
const ENOSPC: c_int = 28;
const AT_FDCWD: c_int = -100;

/// What another program does before a step, and whether that step then fails.
pub type Act = fn(&str) -> bool;

#[derive(Clone, Copy, Debug)]
pub enum Fault {
    None,
    /// Step n fails with an I/O error, or for a write with a full disk after half of the bytes.
    Error(usize),
    /// The process dies in step n: that step and all later ones do nothing, except that a write
    /// leaves half of its bytes.
    Kill(usize),
    /// Another program does this right before each step, which it is told of.
    Meanwhile(fn(&str)),
    /// As `Meanwhile`, and a step can also fail with an I/O error.
    MeanwhileFailing(Act),
}

/// The bytes and the permissions of the files under the watched roots: `None` for a directory.
pub type Files = BTreeMap<PathBuf, Option<(Vec<u8>, u32)>>;

pub struct Watched<T> {
    pub result: T,
    /// What each step was, in order.
    pub steps: Vec<String>,
    /// Changes on disk that happened outside of any step.
    pub unseen: Vec<String>,
}

struct Watch {
    roots: Vec<PathBuf>,
    fault: Fault,
    steps: Vec<String>,
    /// The files after the last step, when changes outside of the steps are looked for.
    seen: Option<Files>,
    unseen: Vec<String>,
}

thread_local! {
    static WITHOUT: Cell<&'static [&'static str]> = const { Cell::new(&[]) };
    static APART: Cell<Option<&'static str>> = const { Cell::new(None) };
    static WATCHING: Cell<bool> = const { Cell::new(false) };
    static WATCH: RefCell<Option<Watch>> = const { RefCell::new(None) };
}

/// Run `operation` with `fault`. `compare` also looks for changes that no step accounts for, by
/// reading every file under `roots` before and after each step.
pub fn watch<T>(
    roots: &[PathBuf],
    fault: Fault,
    compare: bool,
    operation: impl FnOnce() -> T,
) -> Watched<T> {
    /// Ends the watch when `operation` panics too, so that the next test on this thread is not
    /// held to it.
    struct End;
    impl Drop for End {
        fn drop(&mut self) {
            WATCHING.set(false);
        }
    }

    WATCH.set(Some(Watch {
        roots: roots.to_vec(),
        fault,
        steps: Vec::new(),
        seen: compare.then(|| files(roots)),
        unseen: Vec::new(),
    }));
    WATCHING.set(true);
    let end = End;
    let result = operation();
    drop(end);
    let mut watch = WATCH.take().expect("the watch lasts until here");
    watch.note_unseen("the end");
    Watched {
        result,
        steps: watch.steps,
        unseen: watch.unseen,
    }
}

/// Run `operation` as if the filesystem did not support such steps, by the word they start with: each
/// fails with what Linux says then.
pub fn without<T>(steps: &'static [&'static str], operation: impl FnOnce() -> T) -> T {
    WITHOUT.set(steps);
    let result = operation();
    WITHOUT.set(&[]);
    result
}

/// Run `operation` as if this folder, named from the watched root it is in, were on a filesystem of
/// its own: nothing can be renamed or linked from it to the rest, or into it.
pub fn apart<T>(folder: &'static str, operation: impl FnOnce() -> T) -> T {
    /// For the next test on this thread, when `operation` panics too.
    struct End;
    impl Drop for End {
        fn drop(&mut self) {
            APART.set(None);
        }
    }
    let _end = End;
    APART.set(Some(folder));
    operation()
}

/// The permissions of a file, or none for a symlink that leads nowhere.
fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).map_or(0, |metadata| metadata.permissions().mode() & 0o7777)
}

pub fn files(roots: &[PathBuf]) -> Files {
    let mut files = Files::new();
    for root in roots {
        for entry in walkdir::WalkDir::new(root) {
            let entry = entry.expect("a watched file can be listed");
            let file = (!entry.file_type().is_dir()).then(|| {
                let bytes = std::fs::read(entry.path()).unwrap_or_default();
                (bytes, mode_of(entry.path()))
            });
            files.insert(entry.into_path(), file);
        }
    }
    files
}

impl Watch {
    fn note_unseen(&mut self, next: &str) {
        let Some(seen) = &self.seen else { return };
        let now = files(&self.roots);
        let gone = seen.keys().filter(|path| !now.contains_key(*path));
        for path in now.keys().chain(gone) {
            if now.get(path) != seen.get(path) {
                self.unseen
                    .push(format!("{} changed before {next}", path.display()));
            }
        }
        self.seen = Some(now);
    }
}

/// Whether a step can change what is on disk. A process that dies in one that cannot leaves the
/// same files as one that dies in the next step that can.
pub fn changes_files(step: &str) -> bool {
    !["open ", "read ", "stat ", "resolve ", "list ", "flush "]
        .iter()
        .any(|read| step.starts_with(read))
}

fn opening(flags: c_int) -> &'static str {
    const O_CREAT: c_int = 0o100;
    const O_TRUNC: c_int = 0o1000;
    if flags & (O_CREAT | O_TRUNC) == 0 {
        "open"
    } else {
        "create"
    }
}

/// What a hooked function has to do.
enum Turn {
    /// Call libc. `true` when the call is a step, which [`done`] must follow.
    Go(bool),
    Fail,
    /// Fail with this error, because the filesystem cannot do it.
    Refuse(c_int),
    /// Write half of the bytes, then fail.
    Half,
}

fn turn(what: &str, paths: &[Option<PathBuf>]) -> Turn {
    // Reads and listings made here are not steps of the operation.
    if !WATCHING.replace(false) {
        return Turn::Go(false);
    }
    let turn = WATCH.with_borrow_mut(|watch| {
        let watch = watch.as_mut().expect("watching");
        let named: Vec<&PathBuf> = paths.iter().flatten().collect();
        if !named
            .iter()
            .any(|path| watch.roots.iter().any(|root| path.starts_with(root)))
        {
            return Turn::Go(false);
        }
        let names: Vec<_> = named
            .iter()
            .map(|path| path.display().to_string())
            .collect();
        let step = format!("{what} {}", names.join(" -> "));
        watch.note_unseen(&step);
        watch.steps.push(step);
        if WITHOUT.get().contains(&what) {
            return Turn::Refuse(if what == "link" { EPERM } else { EINVAL });
        }
        let is_apart = |path: &PathBuf| {
            APART.get().is_some_and(|folder| {
                let mut roots = watch.roots.iter();
                roots.any(|root| path.starts_with(root.join(folder)))
            })
        };
        let apart = ["rename", "publish", "link"].contains(&what)
            && named
                .windows(2)
                .any(|two| is_apart(two[0]) != is_apart(two[1]));
        let half = what == "write";
        match watch.fault {
            Fault::Error(at) if at == watch.steps.len() && half => Turn::Half,
            Fault::Error(at) if at == watch.steps.len() => Turn::Fail,
            Fault::Kill(at) if at == watch.steps.len() && half => Turn::Half,
            Fault::Kill(at) if at <= watch.steps.len() => Turn::Fail,
            Fault::Meanwhile(act) => {
                act(watch.steps.last().expect("just added"));
                if apart {
                    Turn::Refuse(EXDEV)
                } else {
                    Turn::Go(true)
                }
            }
            Fault::MeanwhileFailing(act) if act(watch.steps.last().expect("just added")) => {
                Turn::Fail
            }
            _ if apart => Turn::Refuse(EXDEV),
            _ => Turn::Go(true),
        }
    });
    WATCHING.set(true);
    turn
}

/// Take what a step did to the disk as seen.
fn done(step: bool) {
    if !step || !WATCHING.replace(false) {
        return;
    }
    // The caller of libc reads the error of the step afterwards.
    let error = errno();
    WATCH.with_borrow_mut(|watch| {
        let watch = watch.as_mut().expect("watching");
        if watch.seen.is_some() {
            watch.seen = Some(files(&watch.roots));
        }
    });
    set_errno(error);
    WATCHING.set(true);
}

extern "C" {
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn __errno_location() -> *mut c_int;
    fn dirfd(dir: *mut c_void) -> c_int;
}

fn errno() -> c_int {
    // SAFETY: libc returns this thread's errno, which is always valid.
    unsafe { *__errno_location() }
}

fn set_errno(value: c_int) {
    // SAFETY: as in `errno`.
    unsafe { *__errno_location() = value }
}

fn path_of(path: *const c_char) -> Option<PathBuf> {
    // SAFETY: every caller passes the C string that its own caller passed to libc.
    let bytes = (!path.is_null()).then(|| unsafe { CStr::from_ptr(path) }.to_bytes())?;
    Some(PathBuf::from(OsStr::from_bytes(bytes)))
}

fn path_of_fd(fd: c_int) -> Option<PathBuf> {
    let watching = WATCHING.replace(false);
    let path = std::fs::read_link(format!("/proc/self/fd/{fd}")).ok();
    WATCHING.set(watching);
    path
}

fn path_at(dir: c_int, path: *const c_char) -> Option<PathBuf> {
    let path = path_of(path).unwrap_or_default();
    if path.is_absolute() || dir == AT_FDCWD {
        return Some(path);
    }
    let dir = path_of_fd(dir)?;
    Some(if path == Path::new("") {
        dir
    } else {
        dir.join(path)
    })
}

/// libc's own function of this name.
macro_rules! real {
    ($name:ident: $type:ty) => {{
        static REAL: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        let address = *REAL.get_or_init(|| {
            const RTLD_NEXT: *mut c_void = -1isize as *mut c_void;
            let name = concat!(stringify!($name), "\0");
            // SAFETY: the name ends in a zero byte.
            let address = unsafe { dlsym(RTLD_NEXT, name.as_ptr().cast()) } as usize;
            assert_ne!(address, 0, "libc has no {name}");
            address
        });
        // SAFETY: the address is that of the libc function with this signature.
        unsafe { std::mem::transmute::<usize, $type>(address) }
    }};
}
/// Define `$name` in front of libc's own.
macro_rules! hook {
    ($what:expr, fn $name:ident($($arg:ident: $type:ty),*) -> $ret:ty, $fail:expr, [$($path:expr),*]) => {
        // SAFETY: the signature is libc's, and the arguments are passed on unchanged.
        #[no_mangle]
        unsafe extern "C" fn $name($($arg: $type),*) -> $ret {
            let real = real!($name: unsafe extern "C" fn($($type),*) -> $ret);
            let go = |step| {
                // SAFETY: the caller answers for the arguments, as it would to libc.
                let result = unsafe { real($($arg),*) };
                done(step);
                result
            };
            if !WATCHING.get() {
                return go(false);
            }
            match turn($what, &[$($path),*]) {
                Turn::Go(step) => go(step),
                Turn::Refuse(error) => {
                    set_errno(error);
                    $fail
                }
                Turn::Fail | Turn::Half => {
                    set_errno(EIO);
                    $fail
                }
            }
        }
    };
}

// `open` and `openat` are variadic in C. The mode is passed on as if it always were there, which
// is the same call on x86_64 and aarch64.
hook!(opening(flags), fn open64(path: *const c_char, flags: c_int, mode: u32) -> c_int, -1, [path_of(path)]);
hook!(opening(flags), fn openat64(dir: c_int, path: *const c_char, flags: c_int, mode: u32) -> c_int, -1, [path_at(dir, path)]);
hook!("read", fn read(fd: c_int, buffer: *mut c_void, count: usize) -> isize, -1, [path_of_fd(fd)]);
hook!("stat", fn statx(dir: c_int, path: *const c_char, flags: c_int, mask: u32, out: *mut c_void) -> c_int, -1, [path_at(dir, path)]);
hook!("stat", fn stat64(path: *const c_char, out: *mut c_void) -> c_int, -1, [path_of(path)]);
hook!("stat", fn lstat64(path: *const c_char, out: *mut c_void) -> c_int, -1, [path_of(path)]);
hook!("stat", fn fstat64(fd: c_int, out: *mut c_void) -> c_int, -1, [path_of_fd(fd)]);
hook!("stat", fn fstatat64(dir: c_int, path: *const c_char, out: *mut c_void, flags: c_int) -> c_int, -1, [path_at(dir, path)]);
hook!("resolve", fn realpath(path: *const c_char, out: *mut c_char) -> *mut c_char, std::ptr::null_mut(), [path_of(path)]);
hook!("list", fn opendir(path: *const c_char) -> *mut c_void, std::ptr::null_mut(), [path_of(path)]);
hook!("list", fn fdopendir(fd: c_int) -> *mut c_void, std::ptr::null_mut(), [path_of_fd(fd)]);
hook!("list entry of", fn readdir64(dir: *mut c_void) -> *mut c_void, std::ptr::null_mut(), [path_of_fd(unsafe { dirfd(dir) })]);
hook!("chmod", fn chmod(path: *const c_char, mode: u32) -> c_int, -1, [path_of(path)]);
hook!("chmod", fn fchmod(fd: c_int, mode: u32) -> c_int, -1, [path_of_fd(fd)]);
hook!("resize", fn ftruncate64(fd: c_int, size: i64) -> c_int, -1, [path_of_fd(fd)]);
hook!("rename", fn rename(from: *const c_char, to: *const c_char) -> c_int, -1, [path_of(from), path_of(to)]);
hook!("publish", fn renameat2(from_dir: c_int, from: *const c_char, to_dir: c_int, to: *const c_char, flags: u32) -> c_int, -1, [path_at(from_dir, from), path_at(to_dir, to)]);
hook!("link", fn link(from: *const c_char, to: *const c_char) -> c_int, -1, [path_of(from), path_of(to)]);
hook!("link", fn linkat(from_dir: c_int, from: *const c_char, to_dir: c_int, to: *const c_char, flags: c_int) -> c_int, -1, [path_at(from_dir, from), path_at(to_dir, to)]);
hook!("symlink", fn symlink(target: *const c_char, path: *const c_char) -> c_int, -1, [path_of(path)]);
hook!("remove", fn unlink(path: *const c_char) -> c_int, -1, [path_of(path)]);
hook!("remove", fn unlinkat(dir: c_int, path: *const c_char, flags: c_int) -> c_int, -1, [path_at(dir, path)]);
hook!("remove", fn rmdir(path: *const c_char) -> c_int, -1, [path_of(path)]);
hook!("create", fn mkdir(path: *const c_char, mode: u32) -> c_int, -1, [path_of(path)]);
hook!("copy", fn copy_file_range(from: c_int, from_at: *mut i64, to: c_int, to_at: *mut i64, count: usize, flags: u32) -> isize, -1, [path_of_fd(from), path_of_fd(to)]);
hook!("copy", fn sendfile64(to: c_int, from: c_int, at: *mut i64, count: usize) -> isize, -1, [path_of_fd(from), path_of_fd(to)]);

// SAFETY: the signature is libc's, and no more than the caller's bytes are read.
#[no_mangle]
unsafe extern "C" fn write(fd: c_int, buffer: *const c_void, count: usize) -> isize {
    let real = real!(write: unsafe extern "C" fn(c_int, *const c_void, usize) -> isize);
    // SAFETY: the caller answers for the arguments, and no more than its bytes are read.
    let go = |count| unsafe { real(fd, buffer, count) };
    if !WATCHING.get() {
        return go(count);
    }
    match turn("write", &[path_of_fd(fd)]) {
        Turn::Go(step) => {
            let written = go(count);
            done(step);
            written
        }
        Turn::Half => {
            go(count / 2);
            set_errno(ENOSPC);
            -1
        }
        Turn::Fail | Turn::Refuse(_) => {
            set_errno(EIO);
            -1
        }
    }
}

/// Flushing is a step like the others, but never waits for the disk: a sweep repeats an operation
/// hundreds of times, and what a power cut would lose is not something it can see.
// SAFETY: the signature is libc's.
#[no_mangle]
unsafe extern "C" fn fsync(fd: c_int) -> c_int {
    let real = real!(fsync: unsafe extern "C" fn(c_int) -> c_int);
    let turn = if WATCHING.get() {
        let path = path_of_fd(fd);
        let is_folder = path.as_deref().is_some_and(Path::is_dir);
        turn(if is_folder { "flush folder" } else { "flush" }, &[path])
    } else {
        Turn::Go(false)
    };
    match turn {
        // SAFETY: the caller answers for the argument.
        Turn::Go(false) => unsafe { real(fd) },
        Turn::Go(true) => {
            done(true);
            0
        }
        Turn::Refuse(error) => {
            set_errno(error);
            -1
        }
        Turn::Fail | Turn::Half => {
            set_errno(EIO);
            -1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;

    fn scratch() -> PathBuf {
        let folder = std::env::temp_dir().join(format!("sweep-hooks-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(folder.join("full")).unwrap();
        for file in ["one", "two", "full/three"] {
            fs::write(folder.join(file), "some text").unwrap();
        }
        folder
    }

    /// Each call is seen, and fails when its first step does. A new version of the standard
    /// library that takes another way to the disk turns this red.
    #[test]
    fn every_file_call_of_std_is_a_step() {
        type Call = fn(&Path) -> std::io::Result<()>;
        let calls: [(&str, Call); 24] = [
            ("read", |at| fs::read(at.join("one")).map(drop)),
            ("read_to_string", |at| {
                fs::read_to_string(at.join("one")).map(drop)
            }),
            ("metadata", |at| fs::metadata(at.join("one")).map(drop)),
            ("symlink_metadata", |at| {
                fs::symlink_metadata(at.join("one")).map(drop)
            }),
            ("try_exists", |at| at.join("one").try_exists().map(drop)),
            ("canonicalize", |at| {
                fs::canonicalize(at.join("one")).map(drop)
            }),
            ("same_file", |at| {
                same_file::Handle::from_path(at.join("one")).map(drop)
            }),
            ("read_dir", |at| {
                fs::read_dir(at)?.try_for_each(|entry| entry.map(drop))
            }),
            ("WalkDir", |at| {
                walkdir::WalkDir::new(at)
                    .into_iter()
                    .try_for_each(|entry| entry.map(drop).map_err(Into::into))
            }),
            ("write", |at| fs::write(at.join("one"), "other text")),
            ("create", |at| fs::File::create(at.join("new")).map(drop)),
            ("create_new", |at| {
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(at.join("new"))?
                    .write_all(b"text")
            }),
            ("set_len", |at| {
                fs::OpenOptions::new()
                    .write(true)
                    .open(at.join("one"))?
                    .set_len(2)
            }),
            ("sync_all", |at| fs::File::open(at)?.sync_all()),
            ("set_permissions", |at| {
                let permissions = fs::metadata(at.join("one"))?.permissions();
                fs::set_permissions(at.join("one"), permissions)
            }),
            ("create_dir", |at| fs::create_dir(at.join("new"))),
            ("create_dir_all", |at| fs::create_dir_all(at.join("a/b"))),
            ("copy", |at| {
                fs::copy(at.join("one"), at.join("two")).map(drop)
            }),
            ("rename", |at| fs::rename(at.join("one"), at.join("two"))),
            ("hard_link", |at| {
                fs::hard_link(at.join("one"), at.join("new"))
            }),
            ("symlink", |at| {
                std::os::unix::fs::symlink(at.join("one"), at.join("new"))
            }),
            ("remove_file", |at| fs::remove_file(at.join("one"))),
            ("remove_dir_all", |at| fs::remove_dir_all(at.join("full"))),
            ("durable::replace", |at| {
                crate::durable::replace(&at.join("one"), b"x", crate::durable::Mode::Shared)
                    .map_err(std::io::Error::other)
            }),
        ];
        for (name, call) in calls {
            let folder = scratch();
            let roots = [folder.clone()];
            let clean = watch(&roots, Fault::None, true, || call(&folder));
            clean
                .result
                .unwrap_or_else(|error| panic!("{name}: {error}"));
            assert_eq!(clean.unseen, [""; 0], "{name} changed the disk unseen");
            assert!(!clean.steps.is_empty(), "{name} is not a step");
            fs::remove_dir_all(&folder).unwrap();

            let folder = scratch();
            let roots = [folder.clone()];
            let before = files(&roots);
            let failed = watch(&roots, Fault::Error(1), false, || call(&folder));
            assert!(failed.result.is_err(), "{name} works although it failed");
            let killed = watch(&roots, Fault::Kill(1), false, || call(&folder));
            assert!(killed.result.is_err(), "{name} works although it died");
            assert_eq!(files(&roots), before, "{name} did something all the same");
            fs::remove_dir_all(folder).unwrap();
        }
    }

    #[test]
    fn a_change_outside_of_the_steps_is_reported() {
        let folder = scratch();
        let run = watch(std::slice::from_ref(&folder), Fault::None, true, || {
            let one = folder.join("one");
            std::thread::spawn(|| fs::write(one, "written by another thread"))
                .join()
                .unwrap()
        });
        run.result.unwrap();
        assert_eq!(run.steps, [""; 0]);
        assert_eq!(run.unseen.len(), 1, "{:?}", run.unseen);
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_folder_apart_takes_and_gives_no_file_by_name() {
        let folder = scratch();
        let run = watch(std::slice::from_ref(&folder), Fault::None, false, || {
            apart("full", || {
                let (one, two, three) = (folder.join("one"), folder.join("two"), "full/three");
                let crossing = [
                    fs::rename(&one, folder.join("full/one")),
                    fs::rename(folder.join(three), folder.join("three")),
                    fs::hard_link(&one, folder.join("full/one")),
                    crate::durable::publish_new(&one, &folder.join("full/one")),
                ];
                for result in crossing {
                    let kind = result.unwrap_err().kind();
                    assert_eq!(kind, std::io::ErrorKind::CrossesDevices);
                }
                fs::rename(folder.join(three), folder.join("full/four")).unwrap();
                fs::rename(&one, &two).unwrap();
            });
        });
        assert!(!run.steps.is_empty());
        fs::rename(folder.join("two"), folder.join("full/two")).unwrap();
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_failed_write_leaves_half_of_its_bytes() {
        let folder = scratch();
        let one = folder.join("one");
        let run = watch(
            std::slice::from_ref(&folder),
            Fault::Error(2),
            false,
            || fs::write(&one, "0123456789"),
        );
        assert_eq!(run.result.unwrap_err().raw_os_error(), Some(ENOSPC));
        assert_eq!(fs::read_to_string(&one).unwrap(), "01234");
        fs::remove_dir_all(folder).unwrap();
    }
}
