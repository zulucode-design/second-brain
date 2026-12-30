//! The swept commands. A command that is not here is in the lists of `registry.rs`.

use super::sweep::{sweep, Known, Vault};
use crate::commands;
use crate::vault::operations;

const TWICE: Known = Known {
    fault: "kill: after the next start Plan is there twice",
    why: "#285: the move has made the new file and not yet taken the old one",
};
const HALF_DONE: Known = Known {
    fault: "kill: after the next start the operation is half done",
    why: "no issue yet: nothing records that a note or notebook is on its way, so links, Quick \
          Access, icons and the Notion entry that were not yet changed stay as they were. Every \
          file is whole",
};
const LITTER: Known = Known {
    fault: "kill: after the next start a temporary file of the app is left behind",
    why: "no issue yet: no start looks for the hidden temporaries of `durable::replace` in the \
          folders of notes. Sync ignores them",
};

#[test]
fn rename_note() {
    sweep(
        "rename_note",
        |_| {},
        |vault| {
            commands::rename_note(vault.state(), vault.at("Projects/Plan.md"), "Scheme".into())
                .map(|_| ())
        },
        &[TWICE, HALF_DONE, LITTER],
    );
}

/// A new title that gives the same file name rewrites the note where it is.
#[test]
fn rename_note_in_place() {
    sweep(
        "rename_note_in_place",
        |_| {},
        |vault| {
            commands::rename_note(vault.state(), vault.at("Projects/Plan.md"), "Plan ".into())
                .map(|_| ())
        },
        &[HALF_DONE, LITTER],
    );
}

#[test]
fn move_note() {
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
        &[TWICE, HALF_DONE, LITTER],
    );
}

#[test]
fn rename_notebook() {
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
        &[],
    );
}

#[test]
fn move_notebook() {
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
            HALF_DONE,
            LITTER,
            Known {
                fault: "kill: after a start with every note Edited there is a warning: machine/relocation/<id>/directory-move.json: note changed after the recorded notebook move",
                why: "no issue yet: a start does not give an edited note the category of its new \
                      place. Nothing is lost, but it warns and files no notes at every start from \
                      then on",
            },
            Known {
                fault: "kill: after the next start Projects/Kit/.helixnotes-directory-move-<id> is left behind",
                why: "no issue yet: the marker is written before the record that names it",
            },
            Known {
                fault: "kill: after the next start Areas/Kit/.helixnotes-directory-move-<id> is left behind",
                why: "no issue yet: the marker outlives the record that names it by one step",
            },
        ],
    );
}

#[test]
fn delete_note() {
    sweep(
        "delete_note",
        |_| {},
        |vault| commands::delete_note(vault.state(), vault.at("Projects/Plan.md")),
        &[TWICE, HALF_DONE, LITTER],
    );
}

const TRASHED: &str = ".helixnotes/trash/20260101000000000_Plan.md";

/// Move the plan to the trash, under a name that the operation can be given without looking.
fn trash_the_plan(vault: &Vault) {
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
    sweep(
        "restore_note",
        trash_the_plan,
        |vault| commands::restore_note(vault.state(), vault.at(TRASHED)).map(|_| ()),
        &[TWICE, HALF_DONE, LITTER],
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

fn sweep_save(name: &str, preserve: bool) {
    let revision = std::cell::OnceCell::new();
    sweep(
        name,
        |vault| {
            let text = std::fs::read(vault.at("Areas/One.md")).unwrap();
            revision.get_or_init(|| operations::content_sha256(&text));
        },
        |vault| save(vault, revision.get().unwrap(), preserve),
        &[LITTER],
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
        &[LITTER],
    );
}

/// The sweep has to notice what it is for: a note written in place, by a command that takes a
/// failed read for an empty note.
#[test]
fn a_note_written_in_place_is_found_out() {
    let careless = |vault: &Vault| {
        let path = vault.at("Areas/One.md");
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        std::fs::write(&path, text.replace("[[Plan]]", "[[Scheme]]"))
            .map_err(|error| error.to_string())
    };
    let report = std::panic::catch_unwind(|| sweep("careless", |_| {}, careless, &[]))
        .unwrap_err()
        .downcast::<String>()
        .unwrap();
    for fault in [
        "error: Areas/One.md is cut short",
        "error: One is lost",
        "error: it said that it worked, but Areas/One.md changed",
        "kill: Areas/One.md is cut short",
    ] {
        assert!(report.contains(fault), "{fault} is not in {report}");
    }
}

/// The next start clears away the record beside it, which must not pass for the old state.
#[test]
fn a_failure_that_changed_everything_is_found_out() {
    let dishonest = |vault: &Vault| {
        let staging = ".helixnotes/staging/6f2c1a52-0d0c-4b52-8a51-3f2f0f7b7c11";
        let text = |error: std::io::Error| error.to_string();
        let one = vault.at("Areas/One.md");
        let old = std::fs::read_to_string(&one).map_err(text)?;
        std::fs::write(&one, old.replace("[[Plan]]", "[[Scheme]]")).map_err(text)?;
        // The step to fail: nothing is reported when it works.
        std::fs::metadata(vault.at("Areas/One.md"))
            .map(drop)
            .map_err(|error| {
                vault.write(&format!("{staging}/origin"), "Areas/One.md");
                vault.write(&format!("{staging}/claimed/One.md"), &old);
                error.to_string()
            })
    };
    let report = std::panic::catch_unwind(|| sweep("dishonest", |_| {}, dishonest, &[]))
        .unwrap_err()
        .downcast::<String>()
        .unwrap();
    // Once for the write that was cut short, and once for the step after it.
    for fault in [
        "error: it said that it failed, but Areas/One.md changed\n    at 2 steps",
        "error: after the next start it said that it failed, but Areas/One.md changed\n    at 1 steps",
    ] {
        assert!(report.contains(fault), "{fault} is not in {report}");
    }
}
