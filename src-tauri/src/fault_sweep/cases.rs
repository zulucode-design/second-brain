//! The swept commands. A command that is not here is in the lists of `registry.rs`.

use super::sweep::{run_beside, sweep, Known, Vault};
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

const LATE_FLUSH: &str = "no issue yet: `durable::replace` reports a failed flush of the folder \
                          although the new text is in place";
const ICONS_FLUSH: Known = Known {
    fault: "error: it said that it failed, but .helixnotes/notebook_icons.json changed",
    why: LATE_FLUSH,
};
const QUICK_ACCESS_FLUSH: Known = Known {
    fault: "error: it said that it failed, but .helixnotes/quick_access.json changed",
    why: LATE_FLUSH,
};

const MARKER_FIRST: &str = "no issue yet: the marker is written before the record that names it";
const MARKER_LAST: &str = "no issue yet: the marker outlives the record that names it by one step";

const ONE_DELETE: &str = "no issue yet: a file made by `durable::create` first has a second \
     name, and a failed delete of that is not worth failing a finished operation";

const IN_AREAS: Known = Known {
    fault: "error: it said that it worked, but Areas/.<id>.tmp is there",
    why: ONE_DELETE,
};
const IN_TRASH: Known = Known {
    fault: "error: it said that it worked, but .helixnotes/trash/.<id>.tmp is there",
    why: ONE_DELETE,
};
const IN_ATTACHMENTS: Known = Known {
    fault: "error: it said that it worked, but .helixnotes/attachments/.<id>.tmp is there",
    why: ONE_DELETE,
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
    let after = sweep(
        "rename_notebook",
        |_| {},
        rename_the_kit,
        &[
            HALF_DONE,
            LITTER,
            Known {
                fault: "kill: after the next start Projects/Kit/.helixnotes-directory-move-<id> is left behind",
                why: MARKER_FIRST,
            },
            Known {
                fault: "kill: after the next start Projects/Set/.helixnotes-directory-move-<id> is left behind",
                why: MARKER_LAST,
            },
        ],
    );
    // What the sweep compares every failure with has to be right itself.
    for (holder, expected) in [
        (".helixnotes/notebook_icons.json", r#""Projects/Set":"box""#),
        (
            ".helixnotes/notebook_icons.json",
            r#""Projects/Set/Deep":"gem""#,
        ),
        (".helixnotes/quick_access.json", "Projects/Set/Inner.md"),
        ("Areas/One.md", "[[Projects/Set/Inner]]"),
        ("Areas/Two.md", "[[Projects/Set/Other]]"),
        ("Projects/Set/Inner.md", "[[Projects/Set/Other]]"),
        (
            "Projects/Set/Other.md",
            "[[Projects/Set/Inner|the inner one]]",
        ),
    ] {
        let text = after[holder].as_ref().unwrap();
        assert!(
            text.contains(expected),
            "{expected} is not in {holder}: {text}"
        );
        assert!(!text.contains("Projects/Kit"), "{holder}: {text}");
    }
}

/// Sync makes a folder of the new name after the app has looked whether there is one.
#[test]
fn rename_notebook_to_a_name_taken_meanwhile() {
    let (said, before, mut after) = run_beside(
        "rename_notebook_taken",
        |step| {
            if let (true, Some((_, to))) = (step.starts_with("rename "), step.split_once(" -> ")) {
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
                fault: "kill: after the next start Projects/Kit/.helixnotes-directory-move-<id> is left behind",
                why: MARKER_FIRST,
            },
            Known {
                fault: "kill: after the next start Areas/Kit/.helixnotes-directory-move-<id> is left behind",
                why: MARKER_LAST,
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
        &[TWICE, HALF_DONE, LITTER, IN_TRASH],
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
        &[LITTER, Known {
            fault: "error: it said that it failed, but Areas/One.md changed",
            why: "no issue yet: `durable::replace` reports a failed flush of the folder although \
                  the new text is in place, and the next save then takes it for a conflict",
        }],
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
        &[LITTER, IN_AREAS],
    );
}

#[test]
fn create_note() {
    sweep(
        "create_note",
        |_| {},
        |vault| {
            commands::create_note(vault.state(), Some("Areas".into()), "One".into()).map(|_| ())
        },
        &[LITTER, IN_AREAS],
    );
}

#[test]
fn duplicate_note() {
    sweep(
        "duplicate_note",
        |_| {},
        |vault| commands::duplicate_note(vault.state(), vault.at("Areas/One.md")).map(|_| ()),
        &[LITTER, IN_AREAS],
    );
}

#[test]
fn create_version() {
    sweep(
        "create_version",
        |_| {},
        |vault| commands::create_version(vault.state(), vault.at("Areas/One.md"), "id-One".into()),
        &[LITTER, Known {
            fault: "error: it said that it worked, but .helixnotes/history/id-One/.<id>.tmp is there",
            why: ONE_DELETE,
        }],
    );
}

#[test]
fn save_attachment() {
    sweep(
        "save_attachment",
        |_| {},
        |vault| {
            commands::save_attachment(vault.state(), "a.txt".into(), b"attached".to_vec())
                .map(|_| ())
        },
        &[LITTER, IN_ATTACHMENTS],
    );
}

#[test]
fn save_image() {
    sweep(
        "save_image",
        |_| {},
        |vault| {
            commands::save_image(vault.state(), "a.png".into(), b"attached".to_vec()).map(|_| ())
        },
        &[LITTER, IN_ATTACHMENTS],
    );
}

#[test]
fn delete_notebook() {
    sweep(
        "delete_notebook",
        |_| {},
        |vault| commands::delete_notebook(vault.state(), vault.at("Projects/Kit")),
        &[HALF_DONE, LITTER, IN_TRASH],
    );
}

const TRASHED_KIT: &str = ".helixnotes/trash/20260101000000000_Kit";

/// Move the kit to the trash, under a name that the operation can be given without looking.
fn trash_the_kit(vault: &Vault) {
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
        &[HALF_DONE, LITTER, Known {
            fault: "error: it said that it worked, but .helixnotes/trash/<id>_Kit.meta is there",
            why: "no issue yet: the notebook is back, and a record without a notebook is not shown",
        }],
    );
}

#[test]
fn set_notebook_icon() {
    sweep(
        "set_notebook_icon",
        |_| {},
        |vault| commands::set_notebook_icon(vault.state(), "Areas".into(), Some("moon".into())),
        &[LITTER, ICONS_FLUSH],
    );
}

#[test]
fn add_quick_access() {
    sweep(
        "add_quick_access",
        |_| {},
        |vault| commands::add_quick_access(vault.state(), "Areas/One.md".into()),
        &[LITTER, QUICK_ACCESS_FLUSH],
    );
}

#[test]
fn remove_quick_access() {
    sweep(
        "remove_quick_access",
        |_| {},
        |vault| commands::remove_quick_access(vault.state(), "Projects/Plan.md".into()),
        &[LITTER, QUICK_ACCESS_FLUSH],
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
        &[LITTER, QUICK_ACCESS_FLUSH],
    );
}

const CONFLICT: &str = "Areas/One.sync-conflict-20260101-000000-ABCDEFG.md";

const AFTERWARDS: &str = "no issue yet: the conflict is resolved, and what failed is reading the \
                          vault's settings again after it, which is reported as the command's failure";

/// Syncthing has kept the text that lost beside the note.
fn make_a_conflict(vault: &Vault) {
    let text = std::fs::read_to_string(vault.at("Areas/One.md")).unwrap();
    vault.write(CONFLICT, &text.replace("Links", "Linked"));
}

fn choose(vault: &Vault, choice: &str) -> Result<(), String> {
    let conflict = vault.at(CONFLICT);
    crate::sync_conflicts::resolve_sync_conflict(vault.state(), conflict, choice.into())
}

#[test]
fn resolve_sync_conflict_with_the_copy() {
    sweep(
        "resolve_conflict",
        make_a_conflict,
        |vault| choose(vault, "conflict"),
        &[HALF_DONE, LITTER, Known {
            fault: "error: it said that it failed, but .helixnotes/trash/<id>_One.md is there, Areas/One.md changed, Areas/One.sync-conflict-20260101-000000-ABCDEFG.md is gone",
            why: AFTERWARDS,
        }],
    );
}

#[test]
fn resolve_sync_conflict_with_the_original() {
    sweep(
        "resolve_original",
        make_a_conflict,
        |vault| choose(vault, "original"),
        &[LITTER, Known {
            fault: "error: it said that it failed, but .helixnotes/trash/<id>_One.sync-conflict-20260101-000000-ABCDEFG.md is there, Areas/One.sync-conflict-20260101-000000-ABCDEFG.md is gone",
            why: AFTERWARDS,
        }],
    );
}

const ORPHAN: &str = "orphan.png";

#[test]
fn trash_orphaned_attachments() {
    sweep(
        "trash_orphans",
        |vault| vault.write(&format!(".helixnotes/attachments/{ORPHAN}"), "a picture"),
        |vault| match commands::trash_orphaned_attachments(vault.state(), vec![ORPHAN.into()])? {
            1 => Ok(()),
            count => Err(format!("{count} moved")),
        },
        &[],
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
