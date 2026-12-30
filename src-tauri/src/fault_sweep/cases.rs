//! The swept commands.

use super::sweep::{sweep, Vault};
use crate::commands;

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
