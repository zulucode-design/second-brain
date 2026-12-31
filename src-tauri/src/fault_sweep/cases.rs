//! The swept commands. A command that is not here is in the lists of `registry.rs`.

#![cfg(test)]

use super::sweep::{run_beside, set_mode, sweep, Known, NewText, Vault};
use crate::commands;
use crate::vault::operations;

const MARKER_FIRST: &str = "no issue yet: the marker is written before the record that names it";
const MARKER_LAST: &str = "no issue yet: the marker outlives the record that names it by one step";
const MARKER_KEPT: &str = "no issue yet: the marker of a finished move that cannot be removed is \
                           logged and then forgotten";

/// What a note's header becomes when the app writes all of it anew, and the end of its text.
const CREATED: (&str, &str) = (
    "created: 2026-01-01T00:00:00Z",
    "created: 2026-01-01T00:00:00+00:00",
);
const FLAGS: (&str, &str) = (
    "modified: <time>\n",
    "modified: <time>\ntags: []\npinned: false\n",
);
const END: (&str, &str) = ("The end.\n", "The end.");

/// The faults of one kind, each with every file that it is seen in.
fn after_a_kill<T: AsRef<str>>(kind: &str, files: &[T], why: &'static str) -> Vec<Known> {
    let fault = |files: &T| format!("kill: after the next start {kind}{}", files.as_ref());
    files
        .iter()
        .map(|files| Known {
            fault: fault(files),
            why,
        })
        .collect()
}

/// A note that also has a whole copy in the trash.
pub fn also_in_trash(title: &str, changed: &str) -> Vec<Known> {
    after_a_kill(
        &format!("{title} is there twice: "),
        &[changed],
        "a filesystem without a rename that never replaces: the copy in the trash is made, and the \
         file not yet taken from its place. Nothing is lost, and the command can be repeated",
    )
}

pub fn half_done<T: AsRef<str>>(changed: &[T]) -> Vec<Known> {
    after_a_kill(
        "the operation is half done: ",
        changed,
        "#302: nothing records that a note or notebook is on its way, so links, Quick Access, \
         icons and the Notion entry that were not yet changed stay as they were",
    )
}

/// The hidden temporaries of `durable::replace` and `publish_new`, by the folder they are in.
pub fn litter(folders: &[&str]) -> Vec<Known> {
    let files: Vec<_> = folders
        .iter()
        .map(|folder| format!("{folder}/.<id>.tmp is left behind"))
        .collect();
    after_a_kill(
        "",
        &files,
        "no issue yet: no start looks for them in the folders of notes. Sync ignores them",
    )
}

#[test]
fn rename_note() {
    rename_note_with(&[]);
}

/// `more` is what else it leaves behind where a rename to another folder can fail.
pub fn rename_note_with(more: &[Known]) {
    sweep(
        "rename_note",
        |_| {},
        |vault| {
            commands::rename_note(vault.state(), vault.at("Projects/Plan.md"), "Scheme".into())
                .map(|_| ())
        },
        &[
            ("Plan", &[("title: Plan", "title: Scheme"), CREATED, FLAGS, END]),
            ("Inner", &[("[[Plan]]", "[[Scheme]]")]),
            ("One", &[("[[Plan]]", "[[Scheme]]"), ("[[Projects/Plan]]", "[[Projects/Scheme]]")]),
            ("Two", &[("[[Projects/Plan|Plan]]", "[[Projects/Scheme|Scheme]]")]),
        ],
        &[
            half_done(&[
                "Projects/Plan.md is gone, Projects/Scheme.md is new",
                "Areas/One.md is new, Projects/Plan.md is gone, Projects/Scheme.md is new",
                "Areas/One.md is new, Areas/Two.md is new, Projects/Plan.md is gone, Projects/Scheme.md is new",
            ]),
            litter(&["Areas", "Projects", "Projects/Kit"]),
            more.to_vec(),
        ]
        .concat(),
    );
}

/// A new title that gives the same file name rewrites the note where it is.
#[test]
fn rename_note_in_place() {
    rename_note_in_place_with(&[]);
}

/// `more` is what else it leaves behind where a rename to another folder can fail.
pub fn rename_note_in_place_with(more: &[Known]) {
    sweep(
        "rename_note_in_place",
        |_| {},
        |vault| {
            commands::rename_note(vault.state(), vault.at("Projects/Plan.md"), "Plan ".into())
                .map(|_| ())
        },
        &[
            (
                "Plan",
                &[("title: Plan", "title: 'Plan '"), CREATED, FLAGS, END],
            ),
            ("Inner", &[("[[Plan]]", "[[Plan ]]")]),
            ("One", &[("[[Plan]]", "[[Plan ]]")]),
            (
                "Two",
                &[("[[Projects/Plan|Plan]]", "[[Projects/Plan|Plan ]]")],
            ),
        ],
        &[
            half_done(&[
                "Projects/Plan.md is new",
                "Areas/One.md is new, Projects/Plan.md is new",
                "Areas/One.md is new, Areas/Two.md is new, Projects/Plan.md is new",
            ]),
            litter(&["Areas", "Projects/Kit"]),
            more.to_vec(),
        ]
        .concat(),
    );
}

#[test]
fn move_note() {
    move_note_with(&[]);
}

/// Without a rename that never replaces, the note has both its names for a moment.
#[test]
fn move_note_by_link() {
    let first_name = Known {
        fault: "error: it said that it worked, but Resources/.<id>.tmp is there".into(),
        why: "#302: the note is published, and its hidden first name could not be removed",
    };
    super::libc_hooks::without(&["publish"], || move_note_with(&[first_name]));
}

/// On a mount with neither that rename nor hard links.
#[test]
fn notes_move_where_the_filesystem_cannot_promise_to_replace_nothing() {
    super::libc_hooks::without(&["publish", "link"], || {
        move_note();
        rename_note();
        delete_note();
        restore_note();
    });
}

/// `more` is what else it leaves behind where a rename to another folder can fail.
pub fn move_note_with(more: &[Known]) {
    sweep(
        "move_note",
        |_| {},
        |vault| {
            commands::move_note(
                vault.state(),
                vault.at("Projects/Plan.md"),
                vault.at("Resources"),
            )
            .map(|_| ())
        },
        &[
            ("Plan", &[("category: Projects", "category: Resources"), END]),
            ("One", &[("[[Projects/Plan]]", "[[Resources/Plan]]")]),
            ("Two", &[("[[Projects/Plan|Plan]]", "[[Resources/Plan|Plan]]")]),
        ],
        &[
            half_done(&[
                "Projects/Plan.md is gone, Resources/Plan.md is new",
                "Areas/One.md is new, Projects/Plan.md is gone, Resources/Plan.md is new",
                "Areas/One.md is new, Areas/Two.md is new, Projects/Plan.md is gone, Resources/Plan.md is new",
            ]),
            litter(&[".helixnotes", "Areas", "Resources"]),
            more.to_vec(),
        ]
        .concat(),
    );
}

fn rename_the_kit(vault: &Vault) -> Result<(), String> {
    commands::rename_notebook(
        vault.state(),
        vault.at("Projects/Kit"),
        "Set".into(),
        Some(vault.at("Projects/Kit/Inner.md")),
    )
    .map(|_| ())
}

#[test]
fn rename_notebook() {
    rename_notebook_with(&[]);
}

/// `more` is what else it leaves behind where a rename to another folder can fail.
pub fn rename_notebook_with(more: &[Known]) {
    // As in `move_notebook`.
    let moved = |inner: &str, other: &str, one_and_two: &str| {
        format!(
            "{one_and_two}Projects/Kit is gone, Projects/Kit/Inner.md is gone, \
             Projects/Kit/Other.md is gone, Projects/Kit/picture.png is gone, \
             Projects/Set is new, Projects/Set/Inner.md is {inner}, \
             Projects/Set/Other.md is {other}, Projects/Set/picture.png is new"
        )
    };
    let (one, two) = ("Areas/One.md is new, ", "Areas/Two.md is new, ");
    let all_notes = moved("new", "new", &format!("{one}{two}"));
    let after = sweep(
        "rename_notebook",
        |_| {},
        rename_the_kit,
        &[
            (
                "Inner",
                &[("[[Projects/Kit/Other]]", "[[Projects/Set/Other]]")],
            ),
            (
                "Other",
                &[("[[Projects/Kit/Inner|", "[[Projects/Set/Inner|")],
            ),
            (
                "One",
                &[("[[Projects/Kit/Inner]]", "[[Projects/Set/Inner]]")],
            ),
            (
                "Two",
                &[("[[Projects/Kit/Other]]", "[[Projects/Set/Other]]")],
            ),
        ],
        &[
            half_done(&[
                moved("in between", "in between", ""),
                moved("in between", "in between", one),
                moved("in between", "in between", &format!("{one}{two}")),
                moved("new", "in between", &format!("{one}{two}")),
                all_notes.clone(),
                format!(".helixnotes/quick_access.json is new, {all_notes}"),
            ]),
            litter(&[".helixnotes", "Areas", "Projects/Set"]),
            after_a_kill(
                "",
                &["Projects/Kit/.helixnotes-directory-move-<id> is left behind"],
                MARKER_FIRST,
            ),
            after_a_kill(
                "",
                &["Projects/Set/.helixnotes-directory-move-<id> is left behind"],
                MARKER_LAST,
            ),
            vec![Known {
                fault: "error: after the next start it said that it worked, but Projects/Set/.helixnotes-directory-move-<id> is there".into(),
                why: MARKER_KEPT,
            }],
            more.to_vec(),
        ]
        .concat(),
    );
    // What the sweep compares every failure with has to be right itself.
    for (holder, expected) in [
        ("notebook_icons", r#""Projects/Set":"box""#),
        ("notebook_icons", r#""Projects/Set/Deep":"gem""#),
        ("quick_access", "Projects/Set/Inner.md"),
    ] {
        let file = after[&format!(".helixnotes/{holder}.json")].as_ref();
        let text = &file.unwrap().text;
        assert!(text.contains(expected), "{expected} is not in {text}");
        assert!(!text.contains("Projects/Kit"), "{text}");
    }
}

/// Sync makes a folder of the new name after the app has looked whether there is one.
#[test]
fn rename_notebook_to_a_name_taken_meanwhile() {
    let (said, before, mut after) = run_beside(
        "rename_notebook_taken",
        |step| {
            if let (true, Some((_, to))) = (step.starts_with("publish "), step.split_once(" -> ")) {
                if to.ends_with("Projects/Set") {
                    std::fs::create_dir(to).unwrap();
                }
            }
        },
        rename_the_kit,
    );
    assert!(said.is_err(), "the other folder was replaced");
    assert_eq!(after.remove("Projects/Set"), Some(None));
    assert_eq!(after, before);
}

#[test]
fn move_notebook() {
    move_notebook_with(&[]);
}

/// `more` is what else it leaves behind where a rename to another folder can fail.
pub fn move_notebook_with(more: &[Known]) {
    // Every state has the notebook in its new place, with some of the links to it changed.
    let moved = |inner: &str, other: &str, one_and_two: &str| {
        format!(
            "Areas/Kit is new, Areas/Kit/Inner.md is {inner}, Areas/Kit/Other.md is {other}, \
             Areas/Kit/picture.png is new, {one_and_two}Projects/Kit is gone, \
             Projects/Kit/Inner.md is gone, Projects/Kit/Other.md is gone, \
             Projects/Kit/picture.png is gone"
        )
    };
    let (one, two) = ("Areas/One.md is new, ", "Areas/Two.md is new, ");
    let all_notes = moved("new", "new", &format!("{one}{two}"));
    sweep(
        "move_notebook",
        |_| {},
        |vault| {
            commands::move_notebook(
                vault.state(),
                vault.at("Projects/Kit"),
                vault.at("Areas"),
                Some(vault.at("Projects/Kit/Inner.md")),
            )
            .map(|_| ())
        },
        &[
            ("Inner", &[("category: Projects", "category: Areas"), END]),
            ("Other", &[("category: Projects", "category: Areas"), END]),
            ("Inner", &[("category: Projects", "category: Areas"), END, ("[[Projects/Kit/Other]]", "[[Areas/Kit/Other]]")]),
            ("Other", &[("category: Projects", "category: Areas"), END, ("[[Projects/Kit/Inner|", "[[Areas/Kit/Inner|")]),
            ("One", &[("[[Projects/Kit/Inner]]", "[[Areas/Kit/Inner]]")]),
            ("Two", &[("[[Projects/Kit/Other]]", "[[Areas/Kit/Other]]")]),
        ],
        &[
            half_done(&[
                moved("in between", "in between", ""),
                moved("new", "in between", ""),
                moved("new", "new", ""),
                moved("new", "new", one),
                all_notes.clone(),
                format!(".helixnotes/quick_access.json is new, {all_notes}"),
            ]),
            litter(&[".helixnotes", "Areas", "Areas/Kit"]),
            vec![Known {
                fault: "kill: after a start with every note Edited there is a warning: machine/relocation/<id>/directory-move.json: note changed after the recorded notebook move".into(),
                why: "#310: a start does not give an edited note the category of its new place. \
                      Nothing is lost, but it warns and files no notes at every start from then on",
            }],
            after_a_kill(
                "",
                &["Projects/Kit/.helixnotes-directory-move-<id> is left behind"],
                MARKER_FIRST,
            ),
            after_a_kill(
                "",
                &["Areas/Kit/.helixnotes-directory-move-<id> is left behind"],
                MARKER_LAST,
            ),
            vec![Known {
                fault: "error: after the next start it said that it worked, but Areas/Kit/.helixnotes-directory-move-<id> is there".into(),
                why: MARKER_KEPT,
            }],
            more.to_vec(),
        ]
        .concat(),
    );
}

#[test]
fn delete_note() {
    delete_note_with(&[]);
}

/// `more` is what else it leaves behind where a rename to another folder can fail.
pub fn delete_note_with(more: &[Known]) {
    sweep(
        "delete_note",
        |_| {},
        |vault| commands::delete_note(vault.state(), vault.at("Projects/Plan.md")),
        &[],
        &[
            half_done(&[
                ".helixnotes/notion/id-Plan.json is new",
                ".helixnotes/notion/id-Plan.json is new, .helixnotes/quick_access.json is new",
                ".helixnotes/notion/id-Plan.json is new, .helixnotes/quick_access.json is new, .helixnotes/trash/<id>_Plan.md is new, Projects/Plan.md is gone",
            ]),
            litter(&[".helixnotes", ".helixnotes/notion", ".helixnotes/trash"]),
            more.to_vec(),
        ]
        .concat(),
    );
}

pub const TRASHED: &str = ".helixnotes/trash/20260101000000000_Plan.md";

/// Move the plan to the trash, under a name that the operation can be given without looking.
pub fn trash_the_plan(vault: &Vault) {
    commands::delete_note(vault.state(), vault.at("Projects/Plan.md")).unwrap();
    for entry in std::fs::read_dir(vault.at(".helixnotes/trash")).unwrap() {
        let path = entry.unwrap().path().to_string_lossy().into_owned();
        // The note and its restore metadata: anything else here is not the app's.
        if let Some((_, rest)) = path.split_once("_Plan.md") {
            std::fs::rename(&path, vault.at(TRASHED) + rest).unwrap();
        }
    }
}

#[test]
fn restore_note() {
    restore_note_with(&[]);
}

/// `more` is what else it leaves behind where a rename to another folder can fail.
pub fn restore_note_with(more: &[Known]) {
    sweep(
        "restore_note",
        trash_the_plan,
        |vault| commands::restore_note(vault.state(), vault.at(TRASHED)).map(|_| ()),
        &[],
        &[
            half_done(&[
                ".helixnotes/notion/id-Plan.json is new",
                ".helixnotes/notion/id-Plan.json is new, .helixnotes/trash/<id>_Plan.md is gone, Projects/Plan.md is new",
                ".helixnotes/notion/id-Plan.json is new, .helixnotes/quick_access.json is new, .helixnotes/trash/<id>_Plan.md is gone, Projects/Plan.md is new",
            ]),
            litter(&[".helixnotes", ".helixnotes/notion", "Projects"]),
            more.to_vec(),
        ]
        .concat(),
    );
}

/// Save a new body over the text with this revision, by one of the two calls that do so.
fn save(vault: &Vault, revision: &str, preserve: bool) -> Result<(), String> {
    let root = vault.root.to_str().unwrap();
    let text = "---\nid: id-One\ntitle: One\ncategory: Areas\ncreated: 2026-01-01T00:00:00Z\n---\n";
    let meta = &crate::vault::frontmatter::parse_note(text, "One.md").0;
    let path = &vault.at("Areas/One.md");
    let body = "A new body.\n\nThe end.";
    if preserve {
        operations::save_note_or_preserve(root, path, meta, body, revision, None, |_, _| {})
            .map(drop)
    } else {
        operations::save_note_if_revision(root, path, meta, body, revision, |_, _| {}).map(drop)
    }
}

/// What [`save`] makes of the note.
const SAVED: NewText = (
    "One",
    &[
        (
            "Links [[Plan]], [[Projects/Plan]] and [[Projects/Kit/Inner]].",
            "A new body.",
        ),
        CREATED,
        FLAGS,
        END,
    ],
);

fn sweep_save(name: &str, preserve: bool) {
    let revision = std::cell::OnceCell::new();
    sweep(
        name,
        |vault| {
            let text = std::fs::read(vault.at("Areas/One.md")).unwrap();
            revision.get_or_init(|| operations::content_sha256(&text));
        },
        |vault| save(vault, revision.get().unwrap(), preserve),
        &[SAVED],
        &litter(&["Areas"]),
    );
}

#[test]
fn save_note() {
    sweep_save("save_note", false);
}

#[test]
fn save_note_or_preserve() {
    sweep_save("save_note_or_preserve", true);
}

/// The note changed on disk since the editor read it, so the draft goes to a copy beside it.
#[test]
fn save_note_in_conflict() {
    sweep(
        "save_note_in_conflict",
        |_| {},
        |vault| save(vault, "an older one", true),
        &[SAVED],
        &litter(&["Areas"]),
    );
}

#[test]
pub fn create_note() {
    create_note_with(&[]);
}

/// `more` is what else it leaves behind on another kind of filesystem.
pub fn create_note_with(more: &[Known]) {
    sweep(
        "create_note",
        |_| {},
        |vault| {
            commands::create_note(vault.state(), Some("Areas".into()), "One".into()).map(|_| ())
        },
        &[(
            "One 1",
            &[(
                "",
                "---\nid: \"<id>\"\ntitle: \"One\"\ntags: []\npinned: false\ncreated: <time>\nmodified: <time>\ncategory: Areas\n---\n\n",
            )],
        )],
        &[litter(&["Areas"]), more.to_vec()].concat(),
    );
}

/// What comes from the network is given to it here.
#[test]
fn create_web_clipping() {
    create_web_clipping_with(&[]);
}

/// `more` is what else it leaves behind on another kind of filesystem.
pub fn create_web_clipping_with(more: &[Known]) {
    sweep(
        "create_web_clipping",
        |_| {},
        |vault| {
            let vault = vault.root.to_str().unwrap();
            let url = "https://example.com/one";
            operations::create_web_clipping(vault, "Areas", "One", "The page.", url).map(|_| ())
        },
        &[(
            "One 1",
            &[(
                "",
                "---\nid: \"<id>\"\ntitle: \"One\"\ntags: []\npinned: false\ncreated: <time>\nmodified: <time>\ncategory: Areas\nsource_url: \"https://example.com/one\"\n---\nThe page.",
            )],
        )],
        &[litter(&["Areas"]), more.to_vec()].concat(),
    );
}

#[test]
pub fn duplicate_note() {
    duplicate_note_with(&[]);
}

/// `more` is what else it leaves behind on another kind of filesystem.
pub fn duplicate_note_with(more: &[Known]) {
    let after = sweep(
        "duplicate_note",
        |_| {},
        |vault| commands::duplicate_note(vault.state(), vault.at("Areas/One.md")).map(|_| ()),
        &[(
            "One copy",
            &[(
                "",
                "---\nid: <id>\ntitle: One copy\ncategory: Areas\ncreated: <time>\nmodified: <time>\ntags: []\npinned: false\n---\nLinks [[Plan]], [[Projects/Plan]] and [[Projects/Kit/Inner]].\n\nThe end.",
            )],
        )],
        &[litter(&["Areas"]), more.to_vec()].concat(),
    );
    let copy = after["Areas/One copy.md"].as_ref().unwrap();
    assert_eq!(copy.mode, 0o600, "the copy of a private note is private");
}

#[test]
pub fn create_version() {
    sweep(
        "create_version",
        |_| {},
        |vault| commands::create_version(vault.state(), vault.at("Areas/One.md"), "id-One".into()),
        &[],
        &litter(&[".helixnotes/history/id-One"]),
    );
}

#[test]
pub fn save_attachment() {
    save_attachment_with(&[]);
}

/// `more` is what else it leaves behind on another kind of filesystem.
pub fn save_attachment_with(more: &[Known]) {
    sweep(
        "save_attachment",
        |_| {},
        |vault| {
            commands::save_attachment(vault.state(), "a.txt".into(), b"attached".to_vec())
                .map(|_| ())
        },
        &[],
        &[litter(&[".helixnotes/attachments"]), more.to_vec()].concat(),
    );
}

#[test]
pub fn save_image() {
    save_image_with(&[]);
}

/// `more` is what else it leaves behind on another kind of filesystem.
pub fn save_image_with(more: &[Known]) {
    sweep(
        "save_image",
        |_| {},
        |vault| {
            commands::save_image(vault.state(), "a.png".into(), b"attached".to_vec()).map(|_| ())
        },
        &[],
        &[litter(&[".helixnotes/attachments"]), more.to_vec()].concat(),
    );
}

#[test]
pub fn delete_notebook() {
    sweep(
        "delete_notebook",
        |_| {},
        |vault| commands::delete_notebook(vault.state(), vault.at("Projects/Kit")),
        &[],
        &[
            half_done(&[
                ".helixnotes/notion/id-Inner.json is new",
                ".helixnotes/notion/id-Inner.json is new, .helixnotes/trash/<id>_Kit.meta is new",
            ]),
            litter(&[".helixnotes/notion", ".helixnotes/trash"]),
        ]
        .concat(),
    );
}

pub const TRASHED_KIT: &str = ".helixnotes/trash/20260101000000000_Kit";

/// Move the kit to the trash, under a name that the operation can be given without looking.
pub fn trash_the_kit(vault: &Vault) {
    commands::delete_notebook(vault.state(), vault.at("Projects/Kit")).unwrap();
    for entry in std::fs::read_dir(vault.at(".helixnotes/trash")).unwrap() {
        let path = entry.unwrap().path().to_string_lossy().into_owned();
        if let Some((_, rest)) = path.split_once("_Kit") {
            std::fs::rename(&path, vault.at(TRASHED_KIT) + rest).unwrap();
        }
    }
}

#[test]
fn restore_notebook() {
    sweep(
        "restore_notebook",
        trash_the_kit,
        |vault| commands::restore_notebook(vault.state(), vault.at(TRASHED_KIT)).map(|_| ()),
        &[],
        &[
            half_done(&[
                ".helixnotes/notion/id-Inner.json is new",
                ".helixnotes/notion/id-Inner.json is new, .helixnotes/trash/<id>_Kit is gone, .helixnotes/trash/<id>_Kit/Inner.md is gone, .helixnotes/trash/<id>_Kit/Other.md is gone, .helixnotes/trash/<id>_Kit/picture.png is gone, Projects/Kit is new, Projects/Kit/Inner.md is new, Projects/Kit/Other.md is new, Projects/Kit/picture.png is new",
            ]),
            litter(&[".helixnotes/notion"]),
            vec![Known {
                fault: "error: it said that it worked, but .helixnotes/trash/<id>_Kit.meta is there".into(),
                why: "no issue yet: the notebook is back, and a record without a notebook is not shown",
            }],
        ]
        .concat(),
    );
}

#[test]
fn set_notebook_icon() {
    sweep(
        "set_notebook_icon",
        |_| {},
        |vault| commands::set_notebook_icon(vault.state(), "Areas".into(), Some("moon".into())),
        &[],
        &litter(&[".helixnotes"]),
    );
}

#[test]
fn add_quick_access() {
    sweep(
        "add_quick_access",
        |_| {},
        |vault| commands::add_quick_access(vault.state(), "Areas/One.md".into()),
        &[],
        &litter(&[".helixnotes"]),
    );
}

#[test]
fn remove_quick_access() {
    sweep(
        "remove_quick_access",
        |_| {},
        |vault| commands::remove_quick_access(vault.state(), "Projects/Plan.md".into()),
        &[],
        &litter(&[".helixnotes"]),
    );
}

#[test]
fn reorder_quick_access() {
    sweep(
        "reorder_quick_access",
        |_| {},
        |vault| {
            let order = [
                "Projects/Plan.md",
                "Projects/Kit/Inner.md",
                "Resources/Free.md",
            ];
            commands::reorder_quick_access(vault.state(), order.map(String::from).to_vec())
        },
        &[],
        &litter(&[".helixnotes"]),
    );
}

pub const CONFLICT: &str = "Areas/One.sync-conflict-20260101-000000-ABCDEFG.md";

/// Syncthing has kept the text that lost beside the note.
pub fn make_a_conflict(vault: &Vault) {
    let text = std::fs::read_to_string(vault.at("Areas/One.md")).unwrap();
    vault.write(CONFLICT, &text.replace("Links", "Linked"));
    set_mode(vault.at(CONFLICT).as_ref(), 0o600);
}

pub fn choose(vault: &Vault, choice: &str) -> Result<(), String> {
    let conflict = vault.at(CONFLICT);
    crate::sync_conflicts::resolve_sync_conflict(vault.state(), conflict, choice.into())
}

#[test]
fn resolve_sync_conflict_with_the_copy() {
    resolve_sync_conflict_with_the_copy_with(&[]);
}

/// `more` is what else it leaves behind on another kind of filesystem.
pub fn resolve_sync_conflict_with_the_copy_with(more: &[Known]) {
    sweep(
        "resolve_conflict",
        make_a_conflict,
        |vault| choose(vault, "conflict"),
        &[],
        &[
            half_done(&[".helixnotes/trash/<id>_One.md is new, Areas/One.md is gone"]),
            more.to_vec(),
        ]
        .concat(),
    );
}

#[test]
fn resolve_sync_conflict_with_the_original() {
    resolve_sync_conflict_with_the_original_with(&[]);
}

/// `more` is what else it leaves behind on another kind of filesystem.
pub fn resolve_sync_conflict_with_the_original_with(more: &[Known]) {
    sweep(
        "resolve_original",
        make_a_conflict,
        |vault| choose(vault, "original"),
        &[],
        more,
    );
}

const ORPHAN: &str = "orphan.png";

pub fn write_an_orphan(vault: &Vault) {
    vault.write(&format!(".helixnotes/attachments/{ORPHAN}"), "a picture");
}

pub fn trash_the_orphan(vault: &Vault) -> Result<(), String> {
    match commands::trash_orphaned_attachments(vault.state(), vec![ORPHAN.into()])? {
        1 => Ok(()),
        count => Err(format!("{count} moved")),
    }
}

#[test]
fn trash_orphaned_attachments() {
    trash_orphaned_attachments_with(&[]);
}

/// `more` is what else it leaves behind on another kind of filesystem.
pub fn trash_orphaned_attachments_with(more: &[Known]) {
    sweep(
        "trash_orphans",
        write_an_orphan,
        trash_the_orphan,
        &[],
        more,
    );
}
