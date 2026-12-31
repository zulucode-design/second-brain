//! The commands on filesystems without a rename that never replaces, such as NFS and many FUSE
//! mounts. A hard link gives a file its new name there, or a plain rename where there are none.
//! Shared folders of virtual machines have no flush of a folder either.

#![cfg(test)]

use super::cases::{self, also_in_trash, half_done, litter, CONFLICT};
use super::libc_hooks::{watch, without, Fault};
use super::sweep::{vaults, Known};

/// `by_link` is what else the case leaves behind where a file has both its names for a moment.
fn on_each(case: fn(&[Known]), by_link: &[Known]) {
    without(&["publish"], || case(by_link));
    without(&["publish", "link"], || case(&[]));
    without(&["flush folder"], || case(&[]));
}

/// The new file is there, and its hidden first name could not be removed.
fn first_name_in(folder: &str) -> [Known; 1] {
    [Known {
        fault: format!("error: it said that it worked, but {folder}/.<id>.tmp is there"),
        why: "#302: as the other temporary files, which no start looks for",
    }]
}

#[test]
fn create_note() {
    on_each(cases::create_note_with, &first_name_in("Areas"));
}

#[test]
fn create_web_clipping() {
    on_each(cases::create_web_clipping_with, &first_name_in("Areas"));
}

#[test]
fn duplicate_note() {
    on_each(cases::duplicate_note_with, &first_name_in("Areas"));
}

#[test]
fn save_attachment() {
    let first_name = first_name_in(".helixnotes/attachments");
    on_each(cases::save_attachment_with, &first_name);
}

#[test]
fn save_image() {
    let first_name = first_name_in(".helixnotes/attachments");
    on_each(cases::save_image_with, &first_name);
}

#[test]
fn resolve_sync_conflict_with_the_copy() {
    let archived = ".helixnotes/trash/<id>_One.md is new";
    let chosen = Known {
        fault: format!(
            "kill: after the next start One is there twice: {archived}, Areas/One.md is new"
        ),
        why:
            "the note has the chosen text, and the conflict copy it came from is still beside it, \
              as before the command. Choosing again removes it",
    };
    let both = [
        also_in_trash("One", archived),
        vec![chosen],
        litter(&["Areas"]),
    ];
    on_each(
        cases::resolve_sync_conflict_with_the_copy_with,
        &both.concat(),
    );
}

/// Whichever version the user then chooses: both have the chosen text.
#[test]
fn a_conflict_copy_that_a_crash_left_beside_the_note_goes_when_the_user_chooses_again() {
    let vaults = vaults("choose_again");
    let chosen = |fault| {
        let vault = vaults();
        cases::make_a_conflict(&vault);
        let text = std::fs::read_to_string(vault.at(CONFLICT)).unwrap();
        let steps = without(&["publish"], || {
            watch(&vault.roots(), fault, false, || {
                cases::choose(&vault, "conflict")
            })
        })
        .steps;
        (vault, text, steps.len())
    };
    let mut both = 0;
    for at in 1..=chosen(Fault::None).2 {
        for choice in ["conflict", "original"] {
            let (vault, text, _) = chosen(Fault::Kill(at));
            assert_eq!(vault.start(), [""; 0]);
            let note = || std::fs::read_to_string(vault.at("Areas/One.md"));
            let copy = std::path::PathBuf::from(vault.at(CONFLICT));
            if note().is_ok_and(|note| note == text) && copy.exists() {
                both += 1;
                without(&["publish"], || cases::choose(&vault, choice)).unwrap();
                assert!(!copy.exists(), "{choice}");
                assert_eq!(note().unwrap(), text, "{choice}");
                assert_eq!(vault.start(), [""; 0]);
            }
        }
    }
    assert!(both >= 2, "the sweep above knows this state");
}

#[test]
fn resolve_sync_conflict_with_the_original() {
    let archived = ".helixnotes/trash/<id>_One.sync-conflict-20260101-000000-ABCDEFG.md is new";
    on_each(
        cases::resolve_sync_conflict_with_the_original_with,
        &[also_in_trash("One", archived), litter(&["Areas"])].concat(),
    );
}

/// A move flushes the folders itself, and every sweep opens its vault first.
#[test]
fn a_note_moves_where_folders_have_no_flush() {
    without(&["flush folder"], || {
        cases::move_note_with(&[]);
        cases::rename_note_in_place_with(&[]);
        cases::rename_notebook_with(&[]);
        cases::delete_notebook();
        cases::create_version();
    });
}

#[test]
fn trash_orphaned_attachments() {
    let both = [
        half_done(&[".helixnotes/trash/<id>_0_attachment_orphan.png is new"]),
        litter(&[".helixnotes/attachments"]),
    ];
    on_each(cases::trash_orphaned_attachments_with, &both.concat());
}
