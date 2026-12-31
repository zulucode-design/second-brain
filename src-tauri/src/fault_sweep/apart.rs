//! The commands in a vault with a folder on another filesystem, from which and to which nothing can
//! be renamed or linked: a mounted folder, or on Windows another drive.

#![cfg(test)]

use super::cases::{self, litter};
use super::libc_hooks::{apart, watch, without, Fault};
use super::sweep::{refused, vaults, Known, Vault};
use crate::commands;
use crate::vault::relocation::recover_interrupted;

const APP: &str = ".helixnotes";
const ATTACHMENTS: &str = ".helixnotes/attachments";
const TRASH: &str = ".helixnotes/trash";
const REFUSED: &str = "a notebook cannot be moved to another drive or mounted folder";

/// The old file of a note that is moved away from here, which is not in the staging area.
fn old_copy(folder: &str) -> Known {
    Known {
        fault: format!("error: it said that it worked, but {folder}/.<id>.tmp is there"),
        why: "the note is at its new place, and the next start removes this by the record of the move",
    }
}

#[test]
fn rename_note() {
    apart(APP, || cases::rename_note_with(&[old_copy("Projects")]));
}

#[test]
fn rename_note_in_place() {
    apart(APP, || {
        cases::rename_note_in_place_with(&litter(&["Projects"]))
    });
}

#[test]
fn move_note_to_another_filesystem() {
    apart("Resources", || cases::move_note_with(&[]));
}

#[test]
fn move_note_from_another_filesystem() {
    apart("Projects", || {
        cases::move_note_with(&[old_copy("Projects")])
    });
}

#[test]
fn delete_note_to_another_filesystem() {
    apart(TRASH, || cases::delete_note_with(&[]));
}

#[test]
fn delete_note_from_another_filesystem() {
    apart("Projects", || {
        cases::delete_note_with(&[old_copy("Projects")])
    });
}

#[test]
fn restore_note_to_another_filesystem() {
    apart("Projects", || cases::restore_note_with(&[]));
}

#[test]
fn restore_note_from_another_filesystem() {
    apart(TRASH, || cases::restore_note_with(&[old_copy(TRASH)]));
}

#[test]
fn rename_notebook() {
    apart("Projects", || cases::rename_notebook_with(&[]));
}

#[test]
fn move_notebook() {
    apart(APP, || cases::move_notebook_with(&[]));
}

fn move_the_kit(vault: &Vault) -> Result<(), String> {
    let (kit, areas) = (vault.at("Projects/Kit"), vault.at("Areas"));
    commands::move_notebook(vault.state(), kit, areas, None).map(drop)
}

fn delete_the_kit(vault: &Vault) -> Result<(), String> {
    commands::delete_notebook(vault.state(), vault.at("Projects/Kit"))
}

fn restore_the_kit(vault: &Vault) -> Result<(), String> {
    commands::restore_notebook(vault.state(), vault.at(cases::TRASHED_KIT)).map(drop)
}

#[test]
fn a_notebook_that_cannot_move_stays_as_it_is() {
    let left = apart("Areas", || {
        refused("move_kit", |_| {}, move_the_kit, REFUSED)
    });
    // Its own removal failed, as in `move_notebook`.
    let marker = "Projects/Kit/.helixnotes-directory-move-<id> is there";
    assert_eq!(Vec::from_iter(left), [marker]);

    // The refusal and the step that takes one of these back failed.
    let marked_as_deleted = ".helixnotes/notion/id-Inner.json changed";
    let place = ".helixnotes/trash/<id>_Kit.meta is there";
    let left = apart(TRASH, || {
        refused("delete_kit", |_| {}, delete_the_kit, REFUSED)
    });
    assert_eq!(Vec::from_iter(left), [marked_as_deleted, place]);

    // Renamed before the trash is apart, and restored after.
    let left = refused(
        "restore_kit",
        cases::trash_the_kit,
        |vault| apart(TRASH, || restore_the_kit(vault)),
        REFUSED,
    );
    assert_eq!(Vec::from_iter(left), [marked_as_deleted]);
}

#[test]
fn create_note() {
    apart("Areas", cases::create_note);
}

#[test]
fn duplicate_note() {
    apart("Areas", cases::duplicate_note);
}

#[test]
fn save_attachment() {
    apart(ATTACHMENTS, cases::save_attachment);
}

#[test]
fn save_image() {
    apart(ATTACHMENTS, cases::save_image);
}

/// Both versions stay when the one that lost cannot go to the trash.
#[test]
fn a_conflict_that_cannot_be_archived_stays_as_it_is() {
    for (choice, why) in [
        ("original", "Could not archive conflict copy"),
        ("conflict", "Could not preserve original"),
    ] {
        let left = apart(TRASH, || {
            refused(
                choice,
                cases::make_a_conflict,
                |vault| cases::choose(vault, choice),
                why,
            )
        });
        assert_eq!(Vec::from_iter(left), [""; 0]);
    }
}

#[test]
fn an_attachment_that_cannot_go_to_the_trash_stays() {
    let left = apart(TRASH, || {
        refused(
            "keep_orphan",
            cases::write_an_orphan,
            cases::trash_the_orphan,
            "0 moved",
        )
    });
    assert_eq!(Vec::from_iter(left), [""; 0]);
}

/// Notes that an earlier run left behind, put back with every step failing or being the last, and
/// then again: each is there once, beside the user's own note of that name. One that is that note,
/// by its ID, is in the trash.
#[test]
fn a_rescue_that_is_tried_again_publishes_nothing_twice() {
    const STRANDED: &str = "---\nid: id-Lost\n---\nThe text.\n";
    const USERS: &str = "---\nid: id-Mine\n---\nThe text.\n";
    const NEWER: &str = "---\nid: id-Lost\n---\nThe texT.\n";
    const CLAIMED: &str =
        ".helixnotes/staging/0b5a1f0e-8a57-4a52-9a53-0d4f2a1f7c11/claimed/Lost.md";
    const STAGING: &str = ".helixnotes/staging/0b5a1f0e-8a57-4a52-9a53-0d4f2a1f7c11";
    type Site = (&'static str, &'static str, fn(&Vault));
    fn interrupted(vault: &Vault) {
        vault.write(&format!("{STAGING}/origin"), "Projects/Lost.md\n");
        vault.write(&format!("{STAGING}/replacement.md"), "not published");
    }
    let sites: [Site; 3] = [
        (
            ".helixnotes/unfiled",
            ".helixnotes/relocation-recovery/def/Lost.md",
            |vault| vault.write(".helixnotes/unfiled/Lost.md", USERS),
        ),
        ("Projects", CLAIMED, |vault| {
            vault.write("Projects/Lost.md", USERS);
            interrupted(vault);
        }),
        (TRASH, CLAIMED, |vault| {
            vault.write("Projects/Lost.md", NEWER);
            interrupted(vault);
        }),
    ];
    let mut said = Vec::new();
    for (folder, stranded, prepare) in sites {
        for (elsewhere, missing) in [
            ("no such folder", &[][..]),
            ("no such folder", &["publish"][..]),
            ("no such folder", &["publish", "link"][..]),
            (folder, &[][..]),
        ] {
            let vaults = vaults("rescue");
            let run = |fault| {
                let vault = vaults();
                vault.write(stranded, STRANDED);
                prepare(&vault);
                let roots = std::slice::from_ref(&vault.root);
                let go = |fault| {
                    watch(roots, fault, false, || {
                        apart(elsewhere, || {
                            without(missing, || recover_interrupted(&vault.root).1)
                        })
                    })
                };
                let first = go(fault);
                let is_there = |name: &str| {
                    std::fs::read_to_string(vault.at(name)).is_ok_and(|text| text == STRANDED)
                };
                let lost = || {
                    let entries = std::fs::read_dir(vault.at(folder)).unwrap();
                    let paths = entries.map(|entry| entry.unwrap().path());
                    let notes = paths.filter(|path| path.to_string_lossy().ends_with(".md"));
                    let mut notes: Vec<_> = notes
                        .filter(|path| path.to_string_lossy().contains("Lost"))
                        .map(|path| std::fs::read_to_string(path).unwrap())
                        .collect();
                    notes.sort();
                    notes
                };
                let published = lost().iter().any(|text| text == STRANDED);
                assert!(
                    published || is_there(stranded),
                    "{folder}: it is lost with {fault:?} of {:?}",
                    first.steps
                );
                // By link, the note is published although its first name could not be removed.
                if matches!(fault, Fault::Error(_)) && missing.len() != 1 {
                    assert!(
                        !published || !is_there(stranded),
                        "{fault:?}: not taken back"
                    );
                }
                assert!(go(Fault::None).result.is_empty());
                let wanted = if folder == TRASH {
                    vec![STRANDED]
                } else {
                    vec![STRANDED, USERS]
                };
                assert_eq!(lost(), wanted, "{fault:?} of {:?}", first.steps);
                assert!(!is_there(stranded));
                (first.steps.len(), first.result)
            };
            for at in 1..=run(Fault::None).0 {
                let _ = run(Fault::Error(at));
                said.extend(run(Fault::Kill(at)).1);
            }
        }
    }
    let both = "its copy remains at";
    assert!(
        said.iter().any(|said| said.message.contains(both)),
        "{said:?}"
    );
}
