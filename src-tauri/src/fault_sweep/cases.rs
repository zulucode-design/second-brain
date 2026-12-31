//! The swept commands. A command that is not here is in the lists of `registry.rs`.

#![cfg(test)]

use super::sweep::{sweep, Known, NewText, Vault};
use crate::commands;
use crate::vault::operations;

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

fn half_done<T: AsRef<str>>(changed: &[T]) -> Vec<Known> {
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

#[test]
fn rename_notebook() {
    rename_notebook_with(&[]);
}

/// `more` is what else it leaves behind where a rename to another folder can fail.
pub fn rename_notebook_with(more: &[Known]) {
    sweep(
        "rename_notebook",
        |_| {},
        |vault| {
            commands::rename_notebook(
                vault.state(),
                vault.at("Projects/Kit"),
                "Set".into(),
                Some(vault.at("Projects/Kit/Inner.md")),
            )
            .map(|_| ())
        },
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
        more,
    );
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
                moved("in between", "new", ""),
                moved("in between", "new", one),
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
                "no issue yet: the marker is written before the record that names it",
            ),
            after_a_kill(
                "",
                &["Areas/Kit/.helixnotes-directory-move-<id> is left behind"],
                "no issue yet: the marker outlives the record that names it by one step",
            ),
            vec![Known {
                fault: "error: after the next start it said that it worked, but Areas/Kit/.helixnotes-directory-move-<id> is there".into(),
                why: "no issue yet: the marker of a finished move that cannot be removed is logged \
                      and then forgotten",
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
