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
