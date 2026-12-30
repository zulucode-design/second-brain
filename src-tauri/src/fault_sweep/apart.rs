//! The commands in a vault with a folder on another filesystem, from which and to which nothing can
//! be renamed or linked: a mounted folder, or on Windows another drive.

#![cfg(test)]

use super::cases::{self, litter};
use super::libc_hooks::apart;
use super::sweep::{refused, Known, Vault};
use crate::commands;

const APP: &str = ".helixnotes";
const ATTACHMENTS: &str = ".helixnotes/attachments";
const TRASH: &str = ".helixnotes/trash";
const REFUSED: &str = "a notebook cannot be moved to another drive or mounted folder";

/// What a note that is moved away from here can leave: its new copy as with every command, and its
/// old one, which is not in the staging area, so that no start removes it.
fn left_in(folder: &str) -> Vec<Known> {
    let mut known = litter(&[folder]);
    known.push(old_copy(folder));
    known
}

fn old_copy(folder: &str) -> Known {
    Known {
        fault: format!("error: it said that it worked, but {folder}/.<id>.tmp is there"),
        why: "#302: as the other temporary files, which no start looks for",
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
    apart("Projects", || cases::move_note_with(&left_in("Projects")));
}

#[test]
fn delete_note_to_another_filesystem() {
    apart(TRASH, || cases::delete_note_with(&[]));
}

#[test]
fn delete_note_from_another_filesystem() {
    apart("Projects", || cases::delete_note_with(&left_in("Projects")));
}

#[test]
fn restore_note_to_another_filesystem() {
    apart("Projects", || cases::restore_note_with(&[]));
}

#[test]
fn restore_note_from_another_filesystem() {
    apart(TRASH, || cases::restore_note_with(&left_in(TRASH)));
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
