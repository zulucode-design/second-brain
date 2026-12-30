//! Run a command once for every file step it takes, with that step failing or the process dying
//! in it, and check what is left in the vault each time.

#![cfg(test)]

use super::libc_hooks::{changes_files, watch, Fault};
use crate::state::AppState;
use crate::types::AppConfig;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use tauri::Manager;

/// A fault the sweep is known to find: the test fails when it no longer does, or finds another.
#[derive(Clone)]
pub struct Known {
    /// The whole line the sweep reports, which names every file that is not as it should be.
    pub fault: String,
    /// The issue it belongs to, or what happens and why it is still there.
    pub why: &'static str,
}

/// A vault in a folder of its own, and an app that has it open.
pub struct Vault {
    pub root: PathBuf,
    machine: PathBuf,
    app: Rc<App>,
}

pub type App = tauri::App<tauri::test::MockRuntime>;

/// Every file of the vault and of its machine-local state by portable path, with ids and times
/// that differ from run to run replaced. `None` for a folder.
pub type Tree = BTreeMap<String, Option<File>>;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct File {
    pub text: String,
    /// The Unix permissions.
    pub mode: u32,
    /// The ids of the notes whose text is in the file, whole or in part.
    shows: Vec<String>,
}

type Json = serde_json::Value;

const MACHINE: &str = "machine/";
const STAGING: &str = ".helixnotes/staging/";
const TRASH: &str = ".helixnotes/trash/";
const RELOCATION: &str = "machine/relocation/";
const NOT_THE_APPS: &str = "not the app's";
/// What the report says of a note that is cut short or mixed up.
const NO_WHOLE_TEXT: &str = "has neither its old nor its new text";
/// What the report says of a file with other permissions than it had.
const NOT_ITS_MODE: &str = "does not have its old permissions";
/// What the report says of a file that has the text of a note, but not its permissions.
const SHOWS: &str = "can be read by more people than the note in it:";
/// What the report says of a note with more files than the operation is meant to give it.
const TWICE: &str = "is there more than once";
/// What the user was told, which is in no expected state. Only has to be whole.
const TOLD: &str = "machine/repair_issues.json";
/// Differs from vault to vault.
const VAULT_ID: &str = ".helixnotes/vault_id";
/// What a notebook carries while it is moved: it names the recovery record.
const MOVE_MARKER: &str = "/.helixnotes-directory-move-";

const NOTES: [(&str, &str); 7] = [
    ("Projects/Plan.md", "The plan itself. See [[Free]]."),
    (
        "Projects/Kit/Inner.md",
        "Beside [[Projects/Kit/Other]], under [[Plan]].",
    ),
    (
        "Projects/Kit/Other.md",
        "Beside [[Inner]] and [[Projects/Kit/Inner|the inner one]].",
    ),
    (
        "Areas/One.md",
        "Links [[Plan]], [[Projects/Plan]] and [[Projects/Kit/Inner]].",
    ),
    (
        "Areas/Two.md",
        "Links [[Projects/Plan|Plan]] and [[Projects/Kit/Other]].",
    ),
    ("Resources/Free.md", "Links nothing."),
    // Where a moved note would land if its first choice of name were taken.
    ("Resources/Plan 1.md", "Somebody else's note."),
];

/// Files the app did not write, next to where it writes its own and named like them.
const FOREIGN: [&str; 8] = [
    "Projects/.Plan.md.tmp",
    "Projects/Kit/picture.png",
    "Areas/.One.md.0.tmp",
    "Areas/One.md.tmp",
    ".helixnotes/quick_access.json.tmp",
    ".helixnotes/trash/Plan.md.restore.json",
    "machine/relocation/directory-move.json",
    "machine/relocation/other/kept.json",
];

/// Files that only their owner can read. All others can be read by their group too. Neither is what
/// a new file gets.
const PRIVATE: [&str; 7] = [
    "Projects/Plan.md",
    "Projects/Kit/Inner.md",
    "Projects/Kit/picture.png",
    "Areas/One.md",
    ".helixnotes/quick_access.json",
    ".helixnotes/notion/id-Plan.json",
    ".helixnotes/settings.json",
];

const STATE: [(&str, &str); 5] = [
    (
        ".helixnotes/quick_access.json",
        r#"{"version":1,"entries":[{"note_id":"id-Free","relative_path":"Resources/Free.md"},{"note_id":"id-Plan","relative_path":"Projects/Plan.md"},{"note_id":"id-Inner","relative_path":"Projects/Kit/Inner.md"}]}"#,
    ),
    (
        ".helixnotes/notebook_icons.json",
        r#"{"Areas":"star","Projects/Kit":"box","Projects/Kit/Deep":"gem"}"#,
    ),
    (
        ".helixnotes/notion/id-Plan.json",
        r#"{"state":"published","page_id":"page-plan","data_source_id":"source"}"#,
    ),
    (
        ".helixnotes/notion/id-Inner.json",
        r#"{"state":"published","page_id":"page-inner","data_source_id":"source"}"#,
    ),
    ("machine/state.json", "{}"),
];

impl Vault {
    fn new(name: &str, app: &Rc<App>) -> Self {
        // In a folder of its own, because a start looks through the folder the vault is in.
        let folder = std::env::temp_dir().join(format!("sweep-{name}-{}", uuid::Uuid::new_v4()));
        let root = folder.join("vault");
        for folder in ["Areas", "Resources", "Archives", ".helixnotes/trash"] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        let root = crate::vault::path::canonicalize(&root, "test vault").unwrap();
        let machine = crate::machine_local::vault_dir(&root).unwrap();
        app.state::<AppState>().config.lock().unwrap().active_vault =
            Some(root.to_string_lossy().into_owned());
        let app = app.clone();
        let vault = Vault { root, machine, app };
        for (path, body) in NOTES {
            let title = Path::new(path).file_stem().unwrap().to_str().unwrap();
            let category = path.split('/').next().unwrap();
            vault.write(
                path,
                &format!("---\nid: id-{title}\ntitle: {title}\ncategory: {category}\ncreated: 2026-01-01T00:00:00Z\nmodified: 2026-01-01T00:00:00Z\n---\n{body}\n\nThe end.\n"),
            );
        }
        for (path, text) in STATE {
            vault.write(path, text);
        }
        for path in FOREIGN {
            vault.write(path, NOT_THE_APPS);
        }
        // Makes the files that every vault has once it was open.
        assert_eq!(vault.start(), [""; 0]);
        for (path, file) in super::libc_hooks::files(&vault.roots()) {
            if file.is_some() {
                let private = PRIVATE.contains(&vault.name(&path).as_str());
                set_mode(&path, if private { 0o600 } else { 0o640 });
            }
        }
        vault
    }

    pub fn state(&self) -> tauri::State<'_, AppState> {
        self.app.state::<AppState>()
    }

    /// The absolute path of a file named from the vault's root.
    pub fn at(&self, path: &str) -> String {
        self.file(path).to_string_lossy().into_owned()
    }

    fn file(&self, path: &str) -> PathBuf {
        match path.strip_prefix(MACHINE) {
            Some(path) => self.machine.join(path),
            None => self.root.join(path),
        }
    }

    pub fn write(&self, path: &str, text: &str) {
        let path = self.file(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    pub fn roots(&self) -> [PathBuf; 2] {
        [self.root.clone(), self.machine.clone()]
    }

    fn tree(&self) -> Tree {
        let mut files: Vec<_> = super::libc_hooks::files(&self.roots())
            .into_iter()
            .map(|(path, file)| {
                let name = self.name(&path);
                let file = file.map(|(bytes, mode)| File {
                    shows: shown_by(&bytes),
                    text: comparable(&name, bytes),
                    mode,
                });
                (name, file)
            })
            .filter(|(path, file)| match file {
                Some(file) => path != TOLD || serde_json::from_str::<Json>(&file.text).is_err(),
                // The app makes and drops its own folders as it needs them, but not one per run.
                None => {
                    path.contains("<id>") || !path.starts_with('.') && !path.starts_with("machine")
                }
            })
            .collect();
        files.sort();
        let mut tree = Tree::new();
        for (mut path, file) in files {
            // Two files whose names differ in an id only.
            while tree.contains_key(&path) {
                path.insert_str(path.rfind('/').map_or(0, |at| at + 1), "another ");
            }
            tree.insert(path, file);
        }
        tree
    }

    fn name(&self, path: &Path) -> String {
        let name = match path.strip_prefix(&self.machine) {
            Ok(path) => format!("{MACHINE}{}", crate::vault::path::to_portable_string(path)),
            Err(_) => {
                crate::vault::path::to_portable_string(path.strip_prefix(&self.root).unwrap())
            }
        };
        without_ids(&name)
    }

    /// What `open_vault_path` does to the files of a vault before the indexes see them, in its
    /// order. Returns what it would tell the user.
    pub fn start(&self) -> Vec<String> {
        let path = self.root.to_str().unwrap();
        watch(&self.roots(), Fault::None, false, || {
            crate::backup::recover_interrupted_restore(&self.root)?;
            crate::vault::operations::ensure_vault_structure(path)?;
            crate::machine_local::migrate(&self.root)?;
            crate::vault_settings::load_or_create(&self.root, 20)?;
            crate::vault::relocation::sweep_staging(&self.root);
            let failures = crate::vault::relocation::recover_directory_relocations(&self.root);
            if !failures.is_empty() {
                return Ok(failures
                    .into_iter()
                    .map(|failure| failure.message)
                    .collect());
            }
            crate::vault::para::reconcile_vault(path).map(|report| {
                let failures = report.failures.into_iter().map(|failure| failure.message);
                failures.chain(report.unfiled).collect()
            })
        })
        .result
        .unwrap_or_else(|error: String| vec![error])
    }
}

impl Drop for Vault {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.root.parent().unwrap());
        let _ = std::fs::remove_dir_all(&self.machine);
    }
}

const UUID: &str = "[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}";
const TIME: &str = r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?(Z|\+00:00)";

pub fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// The ids of the notes with a part of their text in these bytes: the line with their id, as it is
/// or as the list of numbers that a recovery record has for it, or their old body.
fn shown_by(bytes: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(bytes);
    NOTES
        .iter()
        .filter_map(|(path, body)| {
            let title = Path::new(path).file_stem().unwrap().to_str().unwrap();
            let id = format!("id: id-{title}");
            let line = format!("{id}\n");
            let numbers: Vec<_> = line.bytes().map(|byte| byte.to_string()).collect();
            let shown = text.contains(&line) || text.contains(&numbers.join(","));
            (shown || text.contains(body)).then_some(id)
        })
        .collect()
}

fn without_ids(text: &str) -> String {
    use std::sync::LazyLock;
    static ID: LazyLock<regex::Regex> = LazyLock::new(|| {
        let snapshot = r"\d{4}-\d\d-\d\dT\d\d-\d\d-\d\d";
        regex::Regex::new(&format!(
            r"{UUID}|{snapshot}|\d{{17}}|\d{{14}}|\d{{8}}-\d{{6}}-[0-9A-F]{{7}}"
        ))
        .unwrap()
    });
    if text.len() < 14 {
        return text.to_string();
    }
    ID.replace_all(text, "<id>").into_owned()
}

/// The content of a file, with nothing left out but the spacing of JSON and the time that a note
/// was last changed, as long as that is one. A note with an id of the app's own making was made by
/// the operation, so its id and the time of its making are left out too.
fn comparable(path: &str, bytes: Vec<u8>) -> String {
    use std::sync::LazyLock;
    static MODIFIED: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(&format!(
            r#"\A(---\n([^-\n].*\n)*?modified: )['"]?{TIME}['"]?\n"#
        ))
        .unwrap()
    });
    static MADE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(&format!(
            r#"\A---\nid: (?<quote>"?){UUID}(?<between>"?\n([^-\n].*\n)*?)created: {TIME}\n"#
        ))
        .unwrap()
    });
    let text = String::from_utf8(bytes).unwrap_or_else(|error| format!("not UTF-8: {error:?}"));
    if path == VAULT_ID {
        return without_ids(&text);
    }
    if path.ends_with(".json") {
        return serde_json::from_str::<Json>(&text).map_or(text, |json| json.to_string());
    }
    let text = MADE.replace(&text, "---\nid: $quote<id>${between}created: <time>\n");
    MODIFIED.replace(&text, "$1<time>\n").into_owned()
}

fn is_note(path: &str) -> bool {
    path.ends_with(".md") && !path.starts_with(STAGING)
}

fn is_recovery(path: &str) -> bool {
    !FOREIGN.contains(&path)
        && (path.starts_with(STAGING) || path.starts_with(RELOCATION) || path.contains(MOVE_MARKER))
}

/// Whether an operation left something for the next start.
fn is_recorded(tree: &Tree) -> bool {
    tree.keys().any(|path| is_recovery(path))
}

/// The tree without what waits for the next start.
fn settled(tree: &Tree) -> Tree {
    let mut tree = tree.clone();
    tree.retain(|path, _| !is_recovery(path));
    tree
}

/// The line of a note's text that names it. Every note here has it at the same place.
fn id_of(text: &str) -> &str {
    text.lines().nth(1).unwrap_or_default()
}

/// A text that a note may have besides its old one: the note's title, and what is replaced in the
/// old text by what. An operation that changes a note in two steps gives it two. For a note that the
/// operation makes, a title that no note has, and the whole text in place of nothing.
pub type NewText = (&'static str, &'static [(&'static str, &'static str)]);

/// The states an operation may leave, whatever fault it meets.
struct Expected {
    before: Tree,
    after: Tree,
    /// Every whole text that each note may have. Never taken from what the operation wrote.
    texts: BTreeMap<String, BTreeSet<String>>,
    /// The permissions of each note, whatever happens to it.
    modes: BTreeMap<String, u32>,
}

impl Expected {
    fn new(before: Tree, after: Tree, new_texts: &[NewText]) -> Self {
        let mut texts: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut modes = BTreeMap::new();
        for (id, note) in visible(&before) {
            texts.entry(id.clone()).or_default().insert(note.text);
            let other = modes.insert(id, note.mode);
            assert!(other.is_none_or(|other| other == note.mode));
        }
        for (title, changes) in new_texts {
            let id = format!("id: id-{title}");
            let mut old_texts = before.values().flatten().map(|file| &file.text);
            let old_text = old_texts.find(|text| id_of(text) == id);
            let mut text = old_text.cloned().unwrap_or_default();
            for (old, new) in *changes {
                assert!(text.contains(old), "{title} has no {old}");
                text = text.replace(old, new);
            }
            let of_the_note = texts.entry(id_of(&text).to_string()).or_default();
            assert!(of_the_note.insert(text));
        }
        Self {
            before,
            after,
            texts,
            modes,
        }
    }

    /// The notes that were there before, which must not be lost.
    fn old_notes(&self) -> impl Iterator<Item = (&String, &BTreeSet<String>)> {
        let is_old = |id: &str| {
            self.before
                .values()
                .flatten()
                .any(|file| id_of(&file.text) == id)
        };
        self.texts.iter().filter(move |(id, _)| is_old(id))
    }

    /// Whether a note has a whole text that it may have.
    fn allows(&self, text: &str) -> bool {
        let texts = self.texts.get(id_of(text));
        texts.is_some_and(|texts| texts.contains(text))
    }

    /// Every path that is there before or after, except those of notes and of what waits for the
    /// next start.
    fn other_paths(&self) -> impl Iterator<Item = &String> {
        let new = self
            .after
            .keys()
            .filter(|path| !self.before.contains_key(*path));
        self.before
            .keys()
            .chain(new)
            .filter(|path| !is_note(path) && !is_recovery(path))
    }

    /// What is wrong with the files that are not notes: each has to be what it was before or what
    /// it is after, and one that is taken along to be in one of its two places.
    fn other_damage(&self, now: &Tree) -> Vec<String> {
        let mut found = Vec::new();
        for path in self.other_paths() {
            let (now_there, old, new) =
                (now.get(path), self.before.get(path), self.after.get(path));
            if now_there != old && now_there != new {
                found.push(match now_there {
                    Some(_) => format!("{path} is neither the old nor the new one"),
                    None => format!("{path} is lost"),
                });
            } else if let (None, Some(file)) = (now_there, old) {
                let name = path.rsplit('/').next();
                let moved_to = self.after.iter().find(|(to, moved)| {
                    !self.before.contains_key(*to)
                        && to.rsplit('/').next() == name
                        && moved.as_ref().map(|moved| &moved.text)
                            == file.as_ref().map(|file| &file.text)
                });
                if moved_to.is_some_and(|(to, _)| now.get(to) != Some(file)) {
                    found.push(format!("{path} is lost on its way"));
                }
            }
        }
        found
    }

    /// Every file with other permissions than it had, or than the note has whose text is in it. A
    /// file of the app that is not finished may be less open.
    fn wrong_modes(&self, now: &Tree) -> Vec<String> {
        let mut found = Vec::new();
        for (path, file) in now {
            let Some(file) = file else { continue };
            let old = match self.before.get(path) {
                _ if is_note(path) => self.modes.get(id_of(&file.text)),
                Some(Some(old)) => Some(&old.mode),
                _ => None,
            };
            if old.is_some_and(|old| *old != file.mode) {
                found.push(format!("{path} {NOT_ITS_MODE}"));
            }
            for id in &file.shows {
                if file.mode & !self.modes[id] & 0o077 != 0 {
                    found.push(format!(
                        "{path} {SHOWS} {}",
                        id.trim_start_matches("id: id-")
                    ));
                }
            }
        }
        found
    }

    /// What must hold after any fault, before the next start as well as after it.
    fn damage(&self, now: &Tree) -> Vec<String> {
        let mut found = Vec::new();
        for (path, note) in now.iter().filter(|(path, _)| is_note(path)) {
            if note.as_ref().is_some_and(|note| !self.allows(&note.text)) {
                found.push(format!("{path} {NO_WHOLE_TEXT}"));
            }
        }
        for (id, texts) in self.old_notes() {
            // A copy in staging counts until the next start has put it back or swept it away.
            let mut notes = now.iter().filter(|(path, _)| path.ends_with(".md"));
            if !notes.any(|(_, note)| note.as_ref().is_some_and(|note| texts.contains(&note.text)))
            {
                found.push(format!("{} is lost", id.trim_start_matches("id: id-")));
            }
        }
        found.extend(self.other_damage(now));
        found.extend(self.wrong_modes(now));
        found
    }

    /// How the files differ from both the old and the new state, once the next start is done with
    /// them: every file that is there and in neither, and then every file that is not the old one.
    fn unfinished(&self, now: &Tree) -> Vec<String> {
        let (before, after) = (&self.before, &self.after);
        let is_known = |path: &String| before.contains_key(path) || after.contains_key(path);
        let mut found: Vec<_> = now
            .keys()
            .filter(|path| !is_known(path))
            .map(|path| format!("{path} is left behind"))
            .collect();
        let mut known = now.clone();
        known.retain(|path, _| is_known(path));
        if known == *before || known == *after {
            return found;
        }
        let paths: BTreeSet<_> = before.keys().chain(after.keys()).collect();
        let changed: Vec<_> = paths
            .into_iter()
            .filter(|path| known.get(*path) != before.get(*path))
            .map(|path| match known.get(path) {
                None => format!("{path} is gone"),
                now if now == after.get(path) => format!("{path} is new"),
                Some(_) => format!("{path} is in between"),
            })
            .collect();
        let copies = |tree: &Tree| visible(tree).into_iter().map(|(id, _)| id);
        let twice: Vec<_> = self
            .texts
            .keys()
            .filter(|id| {
                let count = |tree: &Tree| copies(tree).filter(|copy| copy == *id).count();
                count(&known) > count(before).max(count(after))
            })
            .map(|id| id.trim_start_matches("id: id-"))
            .collect();
        found.push(if twice.is_empty() {
            format!("the operation is half done: {}", changed.join(", "))
        } else {
            format!(
                "{} is there twice: {}",
                twice.join(", "),
                changed.join(", ")
            )
        });
        found
    }

    /// Every note with more files than before and after the operation, and than `left`. One in the
    /// trash does not count, because the app does not show it beside the note.
    fn twice(&self, now: &Tree, left: &Tree) -> Vec<String> {
        let count = |tree: &Tree, id: &String| {
            let mut shown = tree.clone();
            shown.retain(|path, _| !path.starts_with(TRASH));
            let notes = visible(&shown);
            notes.iter().filter(|(note, _)| note == id).count()
        };
        let trees = [&self.before, &self.after, left];
        self.texts
            .keys()
            .filter(|id| count(now, id) > trees.iter().map(|tree| count(tree, id)).max().unwrap())
            .map(|id| format!("{} {TWICE}", id.trim_start_matches("id: id-")))
            .collect()
    }
}

/// The first few differences, for a person to read.
fn difference(now: &Tree, expected: &Tree) -> String {
    let paths: BTreeSet<_> = now.keys().chain(expected.keys()).collect();
    let lines: Vec<_> = paths
        .into_iter()
        .filter_map(|path| match (now.get(path), expected.get(path)) {
            (Some(now), Some(then)) => (now != then).then(|| format!("{path} changed")),
            (Some(_), None) => Some(format!("{path} is there")),
            (None, _) => Some(format!("{path} is gone")),
        })
        .collect();
    lines.join(", ")
}

/// Everything wrong with the vault after a run, or nothing.
fn check(
    vault: &Vault,
    fault: Fault,
    failed: bool,
    expected: &Expected,
    settled_before: &mut Settled,
) -> Vec<String> {
    let now = vault.tree();
    let mut found = expected.damage(&now);
    let killed = matches!(fault, Fault::Kill(_));
    let (said, state) = if failed {
        ("it said that it failed", &expected.before)
    } else {
        ("it said that it worked", &expected.after)
    };
    if !killed {
        // Its recovery record may still be there, as long as the next start then clears it away.
        let settled = settled(&now);
        if settled != *state {
            found.push(format!("{said}, but {}", difference(&settled, state)));
        }
    }
    // Without a record the start has nothing to finish, and what is wrong is already in `found`.
    let recorded = killed || is_recorded(&now);
    // Most steps only read, so that many runs end with the same files.
    let later = settled_before
        .entry((killed, failed, now))
        .or_insert_with(|| {
            let warnings = vault.start();
            let now = vault.tree();
            let mut later = expected.damage(&now);
            later.extend(expected.twice(&now, &expected.before));
            if killed {
                later.extend(expected.unfinished(&now));
            } else if recorded && now != *state {
                later.push(format!("{said}, but {}", difference(&now, state)));
            }
            if !warnings.is_empty() {
                later.push(format!("there is a warning: {}", warnings.join("; ")));
            }
            later
        });
    found.extend(
        later
            .iter()
            .map(|line| format!("after the next start {}", without_ids(line))),
    );
    found
}

/// What a user may do to the notes in a file manager, or another program, before the next start.
#[derive(Clone, Copy, Debug)]
enum Meanwhile {
    Deleted,
    Renamed,
    Edited,
}

/// Every note that can be seen, with its id.
fn visible(tree: &Tree) -> Vec<(String, File)> {
    tree.iter()
        .filter(|(path, _)| is_note(path))
        .filter_map(|(_, note)| note.clone())
        .map(|note| (id_of(&note.text).to_string(), note))
        .collect()
}

/// Everything wrong once the vault is opened again after `meanwhile` happened to every note that
/// could be seen: each has to be as the user left it, and none may come back.
fn check_meanwhile(vault: &Vault, meanwhile: Meanwhile, expected: &Expected) -> Vec<String> {
    let seen = visible(&vault.tree());
    for (path, _) in super::libc_hooks::files(&vault.roots()) {
        if !is_note(&vault.name(&path)) || path.is_dir() {
            continue;
        }
        match meanwhile {
            Meanwhile::Deleted => std::fs::remove_file(path).unwrap(),
            Meanwhile::Renamed => {
                let name = path.file_name().unwrap().to_str().unwrap();
                std::fs::rename(&path, path.with_file_name(format!("New {name}"))).unwrap();
            }
            Meanwhile::Edited => {
                let text = std::fs::read_to_string(&path).unwrap();
                std::fs::write(path, format!("{text}\nEdited.\n")).unwrap();
            }
        }
    }
    let left_tree = vault.tree();
    let left = visible(&left_tree);
    let warnings = vault.start();
    let now = vault.tree();
    let mut found = expected.other_damage(&now);
    found.extend(expected.twice(&now, &left_tree));
    found.extend(expected.wrong_modes(&now));
    let mut others = visible(&now);
    for note in left {
        match others.iter().position(|other| *other == note) {
            Some(at) => drop(others.swap_remove(at)),
            None => found.push(format!("{} is not as the user left it", note.0)),
        }
    }
    for (id, note) in others {
        if seen.iter().any(|(seen, _)| *seen == id) {
            found.push(format!("{id} is back"));
        } else if !expected.allows(&note.text) {
            // The only copy waited for the start to put it back.
            found.push(format!("{id} {NO_WHOLE_TEXT}"));
        }
    }
    for (id, _) in expected.old_notes() {
        let is_seen = |notes: &[(String, File)]| notes.iter().any(|(note, _)| note == id);
        if !is_seen(&seen) && !is_seen(&visible(&now)) {
            found.push(format!("{id} is lost"));
        }
    }
    if !warnings.is_empty() {
        found.push(format!("there is a warning: {}", warnings.join("; ")));
    }
    found
        .into_iter()
        .map(|line| {
            let line = line.replace(&format!("{}/", vault.root.display()), "");
            let line = line.replace(&format!("{}/", vault.machine.display()), MACHINE);
            let line = without_ids(&line);
            format!("after a start with every note {meanwhile:?} {line}")
        })
        .collect()
}

/// Makes a new vault at every call.
pub fn vaults(name: &str) -> impl Fn() -> Vault + '_ {
    let app = Rc::new(tauri::test::mock_app());
    app.manage(AppState::new(AppConfig::default()));
    move || Vault::new(name, &app)
}

/// What the next start makes of files that a run left, by whether it was killed and whether it said
/// that it failed.
type Settled = BTreeMap<(bool, bool, Tree), Vec<String>>;

/// Run `operation` in a vault where `meanwhile` acts before each step, and return what the
/// operation says and what is then in the vault.
pub fn run_beside(
    name: &str,
    meanwhile: fn(&str),
    operation: impl Fn(&Vault) -> Result<(), String>,
) -> (Result<(), String>, Tree, Tree) {
    let app = Rc::new(tauri::test::mock_app());
    app.manage(AppState::new(AppConfig::default()));
    let vault = Vault::new(name, &app);
    let before = vault.tree();
    let fault = Fault::Meanwhile(meanwhile);
    let said = watch(&vault.roots(), fault, false, || operation(&vault)).result;
    (said, before, vault.tree())
}

/// Run `operation` in a new folder once for every file step it takes, with that step failing or the
/// process dying in it, and have `check` look at the folder each time. For what is not in a vault.
pub fn interrupt(prepare: impl Fn(&Path), operation: impl Fn(&Path), check: impl Fn(&Path, &str)) {
    let run = |fault| {
        let folder = std::env::temp_dir().join(format!("interrupt-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&folder).unwrap();
        prepare(&folder);
        let roots = [folder.clone()];
        let steps = watch(&roots, fault, false, || operation(&folder)).steps;
        (folder, steps)
    };
    let (folder, steps) = run(Fault::None);
    std::fs::remove_dir_all(folder).unwrap();
    assert!(!steps.is_empty(), "it changes files");
    for (step, at) in steps.iter().zip(1..) {
        for (mode, fault) in [("error", Fault::Error(at)), ("kill", Fault::Kill(at))] {
            let (folder, _) = run(fault);
            check(&folder, &format!("{mode} at {at} {step}"));
            std::fs::remove_dir_all(folder).unwrap();
        }
    }
}

/// Run an `operation` that cannot be done, once as it is and then with each of its steps failing or
/// being the last. It has to say `why`, and to leave the vault as it was. An app that dies may
/// leave files behind, but every note as it was. Returns what is different after a step failed and
/// the next start, for a caller that knows the reason.
pub fn refused(
    name: &str,
    prepare: impl Fn(&Vault),
    operation: impl Fn(&Vault) -> Result<(), String>,
    why: &str,
) -> BTreeSet<String> {
    let vaults = vaults(name);
    let run = |fault| {
        let vault = vaults();
        prepare(&vault);
        let before = vault.tree();
        let run = watch(&vault.roots(), fault, false, || operation(&vault));
        let said = run.result.expect_err("it cannot be done");
        (vault, before, run.steps, said)
    };
    let (vault, before, steps, said) = run(Fault::None);
    assert!(said.contains(why), "{said}");
    assert_eq!(difference(&vault.tree(), &before), "");
    let mut left = BTreeSet::new();
    for (step, at) in steps.iter().zip(1..) {
        for fault in [Fault::Error(at), Fault::Kill(at)] {
            let (vault, before, _, said) = run(fault);
            assert_eq!(vault.start(), [""; 0], "{at} {step}: {said}");
            let now = vault.tree();
            assert_eq!(visible(&now), visible(&before), "{at} {step}: {said}");
            if matches!(fault, Fault::Error(_)) {
                left.insert(difference(&now, &before));
            }
        }
    }
    left.remove("");
    left
}

/// Sweep `operation`, after `prepare` has set the vault up for it, and hold what it finds against
/// `known`. Each note has to keep its permissions and its whole old text, or have a whole one of
/// `new_texts`, and nothing in `known` can excuse it. Returns the vault as it is when no step
/// fails. Set `SWEEP_PRINT` to see every case.
pub fn sweep(
    name: &str,
    prepare: impl Fn(&Vault),
    operation: impl Fn(&Vault) -> Result<(), String>,
    new_texts: &[NewText],
    known: &[Known],
) -> Tree {
    let vaults = vaults(name);
    let vault = vaults();
    prepare(&vault);
    let before = vault.tree();
    let clean = watch(&vault.roots(), Fault::None, true, || operation(&vault));
    clean
        .result
        .expect("the operation works when no step fails");
    assert_eq!(
        clean.unseen, [""; 0],
        "{name} changed files in a way that the sweep does not see"
    );
    let after = vault.tree();
    assert_ne!(before, after, "{name} changes the vault");
    let expected = Expected::new(before, after, new_texts);
    assert_eq!(expected.damage(&expected.before), [""; 0]);
    assert_eq!(expected.damage(&expected.after), [""; 0]);
    let foreign = |tree: &Tree| {
        let files = tree.values().flatten();
        let foreign = files.filter(|file| file.text == NOT_THE_APPS);
        let mut modes: Vec<_> = foreign.map(|file| file.mode).collect();
        modes.sort();
        modes
    };
    assert_eq!(foreign(&expected.before).len(), FOREIGN.len());
    assert_eq!(
        foreign(&expected.after),
        foreign(&expected.before),
        "{name} keeps every file that is not the app's"
    );
    let damage = [NO_WHOLE_TEXT, "is lost", NOT_ITS_MODE, SHOWS, TWICE];
    for known in known {
        assert!(
            !damage.iter().any(|damage| known.fault.contains(damage)),
            "nothing excuses damage"
        );
    }
    let steps: Vec<_> = clean
        .steps
        .iter()
        .map(|step| {
            let step = step.replace(&format!("{}/", vault.machine.display()), MACHINE);
            without_ids(&step.replace(&format!("{}/", vault.root.display()), ""))
        })
        .collect();
    drop(vault);

    // Each finding, with the steps that lead to it.
    let mut found: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut settled = Settled::new();
    let mut meanwhile: BTreeMap<Tree, Vec<String>> = BTreeMap::new();
    for (step, at) in steps.iter().zip(1..) {
        for (mode, fault) in [("error", Fault::Error(at)), ("kill", Fault::Kill(at))] {
            if mode == "kill" && !changes_files(step) {
                continue;
            }
            let run = || {
                let vault = vaults();
                prepare(&vault);
                let run = watch(&vault.roots(), fault, false, || operation(&vault));
                (vault, run.result.is_err())
            };
            let (vault, failed) = run();
            let left = vault.tree();
            let mut lines = check(&vault, fault, failed, &expected, &mut settled);
            // Without a record in it, a start has nothing to do to the notes.
            if is_recorded(&left) {
                let later = meanwhile.entry(left).or_insert_with(|| {
                    [Meanwhile::Deleted, Meanwhile::Renamed, Meanwhile::Edited]
                        .into_iter()
                        .flat_map(|meanwhile| check_meanwhile(&run().0, meanwhile, &expected))
                        .collect()
                });
                lines.extend(later.iter().cloned());
            }
            for line in lines {
                let steps = found.entry(format!("{mode}: {line}")).or_default();
                steps.push(format!("{at} {step}"));
            }
        }
    }
    let report = |(fault, steps): (&String, &Vec<String>)| {
        let first = &steps[..steps.len().min(5)];
        format!(
            "{fault}\n    at {} steps, first: {}",
            steps.len(),
            first.join("; ")
        )
    };
    if std::env::var_os("SWEEP_PRINT").is_some() {
        let lines: Vec<_> = found.iter().map(report).collect();
        println!("{name}: {} steps\n{}", steps.len(), lines.join("\n"));
    }
    let new: Vec<_> = found
        .iter()
        .filter(|(fault, _)| !known.iter().any(|known| known.fault == **fault))
        .map(report)
        .collect();
    assert!(
        new.is_empty(),
        "{name} leaves damage behind:\n{}",
        new.join("\n")
    );
    for known in known {
        assert!(
            found.contains_key(&known.fault),
            "{name} no longer has this fault, so take it off the list: {} ({})",
            known.fault,
            known.why,
        );
    }
    expected.after
}
