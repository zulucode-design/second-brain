//! The commands on filesystems without a rename that never replaces, such as NFS and many FUSE
//! mounts. A hard link gives a file its new name there, or a plain rename where there are none.

#![cfg(test)]

use super::cases::{self, also_in_trash, half_done};
use super::libc_hooks::without;
use super::sweep::Known;

/// `by_link` is what else the case leaves behind where a file has both its names for a moment.
fn on_each(case: fn(&[Known]), by_link: &[Known]) {
    without(&["publish"], || case(by_link));
    without(&["publish", "link"], || case(&[]));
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
    let both = [also_in_trash("One", archived), vec![chosen]];
    on_each(
        cases::resolve_sync_conflict_with_the_copy_with,
        &both.concat(),
    );
}

#[test]
fn resolve_sync_conflict_with_the_original() {
    let archived = ".helixnotes/trash/<id>_One.sync-conflict-20260101-000000-ABCDEFG.md is new";
    on_each(
        cases::resolve_sync_conflict_with_the_original_with,
        &also_in_trash("One", archived),
    );
}

#[test]
fn trash_orphaned_attachments() {
    let both = half_done(&[".helixnotes/trash/<id>_0_attachment_orphan.png is new"]);
    on_each(cases::trash_orphaned_attachments_with, &both);
}
