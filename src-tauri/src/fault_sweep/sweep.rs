//! Run a command once for every file step it takes, with that step failing or the process dying
//! in it, and check what is left in the vault each time.

use super::libc_hooks::{changes_files, watch, Fault};
use crate::state::AppState;
use crate::types::AppConfig;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use tauri::Manager;

/// A fault the sweep is known to find: the test fails when it no longer does, or finds another.
pub struct Known {
    /// The line the sweep reports.
    pub fault: &'static str,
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
/// that differ from run to run replaced. A folder has no text.
pub type Tree = BTreeMap<String, Option<String>>;

const MACHINE: &str = "machine/";
/// When every note of the vault was made.
const MADE: &str = "2026-01-01T00:00:00Z";
const STAGING: &str = ".helixnotes/staging/";
const RELOCATION: &str = "machine/relocation/";
/// Written by opening a vault, or telling the user what happened. No operation answers for them.
const NOT_COMPARED: [&str; 4] = [
    ".helixnotes/.gitignore",
    ".helixnotes/settings.json",
    ".helixnotes/vault_id",
    "machine/repair_issues.json",
];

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

const NOT_THE_APPS: &str = "not the app's";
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
                &format!("---\nid: id-{title}\ntitle: {title}\ncategory: {category}\ncreated: {MADE}\nmodified: {MADE}\n---\n{body}\n\nThe end.\n"),
            );
        }
        for (path, text) in STATE {
            vault.write(path, text);
        }
        for path in FOREIGN {
            vault.write(path, NOT_THE_APPS);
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

    fn roots(&self) -> [PathBuf; 2] {
        [self.root.clone(), self.machine.clone()]
    }

    fn tree(&self) -> Tree {
        super::libc_hooks::files(&self.roots())
            .into_iter()
            .map(|(path, bytes)| {
                let text = bytes.map(|bytes| {
                    // The app may write the same JSON with other spacing.
                    if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                        return json.to_string();
                    }
                    // A new note has a new id.
                    without_ids(&String::from_utf8_lossy(&bytes))
                        .lines()
                        .filter(|line| !line.starts_with("modified:"))
                        // Only a new note was made at another time than the vault's.
                        .filter(|line| !line.starts_with("created:") || line.contains(MADE))
                        .collect::<Vec<_>>()
                        .join("\n")
                });
                (self.name(&path), text)
            })
            .filter(|(path, text)| {
                !NOT_COMPARED.contains(&path.as_str())
                    // The app makes and drops its own folders as it needs them.
                    && (text.is_some() || !path.starts_with('.') && !path.starts_with("machine"))
            })
            .collect()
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
    fn start(&self) -> Vec<String> {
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

fn without_ids(text: &str) -> String {
    use std::sync::LazyLock;
    static ID: LazyLock<regex::Regex> = LazyLock::new(|| {
        let uuid = "[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}";
        let snapshot = r"\d{4}-\d\d-\d\dT\d\d-\d\d-\d\d";
        regex::Regex::new(&format!(
            r"{uuid}|{snapshot}|\d{{17}}|\d{{14}}|\d{{8}}-\d{{6}}-[0-9A-F]{{7}}"
        ))
        .unwrap()
    });
    if text.len() < 14 {
        return text.to_string();
    }
    ID.replace_all(text, "<id>").into_owned()
}

fn is_note(path: &str) -> bool {
    path.ends_with(".md") && !path.starts_with(STAGING)
}

/// Every note here starts and ends like this, whatever happened to its links and title.
fn is_whole(text: &str) -> bool {
    text.starts_with("---\nid: ") && text.ends_with("\nThe end.")
}

fn is_recovery(path: &str) -> bool {
    path.starts_with(STAGING) || path.starts_with(RELOCATION)
}

/// The tree without what waits for the next start.
fn settled(tree: &Tree) -> Tree {
    let mut tree = tree.clone();
    tree.retain(|path, _| !is_recovery(path) || FOREIGN.contains(&path.as_str()));
    // A notebook being moved carries a marker that names its recovery record.
    tree.retain(|path, _| !path.contains("/.helixnotes-directory-move-"));
    tree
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

/// What must hold after any fault, before the next start as well as after it.
fn damage(now: &Tree, before: &Tree, after: &Tree) -> Vec<String> {
    let mut found = Vec::new();
    for (path, text) in now.iter().filter(|(path, _)| is_note(path)) {
        // A new one is whole when it is what the operation makes of it.
        let made = after.get(path) == Some(text);
        if text.as_ref().is_some_and(|text| !made && !is_whole(text)) {
            found.push(format!("{path} is cut short"));
        }
    }
    for (path, _) in NOTES {
        let title = Path::new(path).file_stem().unwrap().to_str().unwrap();
        let id = format!("id: id-{title}\n");
        // A copy in staging counts until the next start has put it back or swept it away.
        let kept = now
            .iter()
            .filter(|(path, _)| path.ends_with(".md"))
            .filter_map(|(_, text)| text.as_ref())
            .any(|text| text.contains(&id) && is_whole(text));
        if !kept {
            found.push(format!("{title} is lost"));
        }
    }
    for path in FOREIGN {
        if now.get(path) != before.get(path) {
            // A notebook takes the files in it along.
            let moved = after.get(path) != before.get(path)
                && now.iter().any(|(at, text)| {
                    at.rsplit('/').next() == path.rsplit('/').next()
                        && text.as_deref() == Some(NOT_THE_APPS)
                });
            if !moved {
                found.push(format!("{path}, which is not the app's, did not survive"));
            }
        }
    }
    for (path, _) in STATE {
        let now = now.get(path);
        if now != before.get(path) && now != after.get(path) {
            found.push(format!("{path} is neither the old nor the new one"));
        }
    }
    found
}

/// How the files differ from both the old and the new state, once the next start is done with
/// them. That some are old and others new is one finding, whichever they are.
fn unfinished(now: &Tree, before: &Tree, after: &Tree) -> Vec<String> {
    let mut found = Vec::new();
    for (path, _) in NOTES {
        let title = Path::new(path).file_stem().unwrap().to_str().unwrap();
        let id = format!("id: id-{title}\n");
        let copies = |tree: &Tree| {
            tree.iter()
                .filter(|(path, _)| is_note(path))
                .filter(|(_, text)| text.as_ref().is_some_and(|text| text.contains(&id)))
                .count()
        };
        if copies(now) > copies(before).max(copies(after)) {
            found.push(format!("{title} is there twice"));
        }
    }
    let mut known = now.clone();
    known.retain(|path, _| before.contains_key(path) || after.contains_key(path));
    for path in now.keys().filter(|path| !known.contains_key(*path)) {
        found.push(if path.ends_with(".<id>.tmp") {
            "a temporary file of the app is left behind".to_string()
        } else {
            format!("{path} is left behind")
        });
    }
    if found.is_empty() && known != *before && known != *after {
        found.push("the operation is half done".to_string());
    }
    found
}

/// Everything wrong with the vault after a run, or nothing.
fn check(
    vault: &Vault,
    fault: Fault,
    failed: bool,
    before: &Tree,
    after: &Tree,
    settled_before: &mut Settled,
) -> Vec<String> {
    let now = vault.tree();
    let mut found = damage(&now, before, after);
    let killed = matches!(fault, Fault::Kill(_));
    let recorded = now
        .keys()
        .any(|path| is_recovery(path) && !FOREIGN.contains(&path.as_str()));
    if !killed {
        let (said, expected) = if failed {
            ("it said that it failed", before)
        } else {
            ("it said that it worked", after)
        };
        let settled = settled(&now);
        // A failure may leave its recovery record, as long as the next start then settles it.
        if settled != self::settled(expected) && !(recorded && failed) {
            found.push(format!("{said}, but {}", difference(&settled, expected)));
        }
        if !recorded {
            return found;
        }
    }
    // Most steps only read, so that many runs end with the same files.
    let later = settled_before
        .entry((killed || failed, now))
        .or_insert_with(|| {
            let warnings = vault.start();
            let now = vault.tree();
            let mut later = damage(&now, before, after);
            later.extend(unfinished(&now, before, after));
            if !killed && !failed && later.is_empty() && now != *after {
                later.push("what it did is undone".to_string());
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

/// What the next start makes of files that a run left, by whether the run may have done nothing.
type Settled = BTreeMap<(bool, Tree), Vec<String>>;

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

/// Sweep `operation`, after `prepare` has set the vault up for it, and hold what it finds against
/// `known`. Returns the vault as it is when no step fails. Set `SWEEP_PRINT` to see every case.
pub fn sweep(
    name: &str,
    prepare: impl Fn(&Vault),
    operation: impl Fn(&Vault) -> Result<(), String>,
    known: &[Known],
) -> Tree {
    let app = Rc::new(tauri::test::mock_app());
    app.manage(AppState::new(AppConfig::default()));
    let vault = Vault::new(name, &app);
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
    assert_eq!(damage(&after, &before, &after), [""; 0]);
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
    for (step, at) in steps.iter().zip(1..) {
        for (mode, fault) in [("error", Fault::Error(at)), ("kill", Fault::Kill(at))] {
            if mode == "kill" && !changes_files(step) {
                continue;
            }
            let vault = Vault::new(name, &app);
            prepare(&vault);
            let run = watch(&vault.roots(), fault, false, || operation(&vault));
            let failed = run.result.is_err();
            for line in check(&vault, fault, failed, &before, &after, &mut settled) {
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
        .filter(|(fault, _)| !known.iter().any(|known| known.fault == *fault))
        .map(report)
        .collect();
    assert!(
        new.is_empty(),
        "{name} leaves damage behind:\n{}",
        new.join("\n")
    );
    for known in known {
        assert!(
            found.contains_key(known.fault),
            "{name} no longer has this fault, so take it off the list: {} ({})",
            known.fault,
            known.why,
        );
    }
    after
}
