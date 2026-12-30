//! The commands on filesystems without a rename that never replaces, such as NFS and many FUSE
//! mounts. A hard link gives a file its new name there.

#![cfg(test)]

use super::cases::{self, half_done, twice};
use super::libc_hooks::without;
use super::sweep::Known;

/// `more` is what else the case leaves behind, because a file has both its names for a moment.
fn by_link(case: fn(&[Known]), more: &[Known]) {
    without(&["publish"], || case(more));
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
    by_link(cases::create_note_with, &first_name_in("Areas"));
}

#[test]
fn duplicate_note() {
    by_link(cases::duplicate_note_with, &first_name_in("Areas"));
}

#[test]
fn save_attachment() {
    let first_name = first_name_in(".helixnotes/attachments");
    by_link(cases::save_attachment_with, &first_name);
}

#[test]
fn save_image() {
    let first_name = first_name_in(".helixnotes/attachments");
    by_link(cases::save_image_with, &first_name);
}

#[test]
fn resolve_sync_conflict_with_the_copy() {
    let archived = ".helixnotes/trash/<id>_One.md is new";
    let both = [
        twice("One", archived),
        twice("One", &format!("{archived}, Areas/One.md is new")),
    ];
    by_link(
        cases::resolve_sync_conflict_with_the_copy_with,
        &both.concat(),
    );
}

#[test]
fn resolve_sync_conflict_with_the_original() {
    let archived = ".helixnotes/trash/<id>_One.sync-conflict-20260101-000000-ABCDEFG.md is new";
    by_link(
        cases::resolve_sync_conflict_with_the_original_with,
        &twice("One", archived),
    );
}

#[test]
fn trash_orphaned_attachments() {
    let both = half_done(&[".helixnotes/trash/<id>_0_attachment_orphan.png is new"]);
    by_link(cases::trash_orphaned_attachments_with, &both);
}
