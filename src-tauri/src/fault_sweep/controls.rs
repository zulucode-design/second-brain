//! The sweep has to notice what it is for: operations that do each kind of damage once.

#![cfg(test)]

use super::cases::{trash_the_plan, TRASHED};
use super::sweep::{set_mode, sweep, Known, NewText, Vault};

const SCHEME: &[NewText] = &[("One", &[("[[Plan]]", "[[Scheme]]")])];

/// A note written in place, by a command that takes a failed read for an empty note.
#[test]
fn a_note_written_in_place_is_found_out() {
    let careless = |vault: &Vault| {
        let path = vault.at("Areas/One.md");
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        std::fs::write(&path, text.replace("[[Plan]]", "[[Scheme]]"))
            .map_err(|error| error.to_string())
    };
    let report = std::panic::catch_unwind(|| sweep("careless", |_| {}, careless, SCHEME, &[]))
        .unwrap_err()
        .downcast::<String>()
        .unwrap();
    for fault in [
        "error: Areas/One.md has neither its old nor its new text",
        "error: One is lost",
        "error: it said that it worked, but Areas/One.md changed",
        "kill: Areas/One.md has neither its old nor its new text",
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
    let report = std::panic::catch_unwind(|| sweep("dishonest", |_| {}, dishonest, SCHEME, &[]))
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

/// What is done to a file: its new text by its old one, which is empty if there is no file, or
/// nothing to delete it.
type Damage = (&'static str, fn(&str) -> Option<String>);

/// What the sweep finds when an operation does `damage`, makes a folder and then repairs all of it,
/// so that only a fault in between shows.
fn report_of(prepare: fn(&Vault), damage: &[Damage]) -> String {
    let operation = |vault: &Vault| {
        let text = |error: std::io::Error| error.to_string();
        let mut old_texts = Vec::new();
        for (path, change) in damage {
            let path = vault.at(path);
            let old = match std::fs::read_to_string(&path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
                old => old.map_err(text)?,
            };
            let mode = crate::durable::permissions_of(path.as_ref()).map_err(text)?;
            match change(&old) {
                Some(new) => std::fs::write(&path, new).map_err(text)?,
                None => std::fs::remove_file(&path).map_err(text)?,
            }
            old_texts.push((path, old, mode));
        }
        std::fs::create_dir(vault.at("Archives/Done")).map_err(text)?;
        for (path, old, mode) in old_texts {
            if old.is_empty() {
                std::fs::remove_file(path).map_err(text)?;
            } else {
                std::fs::write(&path, old).map_err(text)?;
                std::fs::set_permissions(path, mode.unwrap()).map_err(text)?;
            }
        }
        Ok(())
    };
    *std::panic::catch_unwind(|| sweep("damage", prepare, operation, &[], &[]))
        .unwrap_err()
        .downcast::<String>()
        .unwrap()
}

/// Asserts that the sweep finds `fault` when the step that makes the folder fails or is the last.
fn is_found_out(prepare: fn(&Vault), damage: &[Damage], fault: &str) {
    let report = report_of(prepare, damage);
    let mut lines = report.lines();
    assert!(
        lines.any(|line| line == fault)
            && lines
                .next()
                .is_some_and(|steps| steps.contains("Archives/Done")),
        "{fault} is not in {report}"
    );
}

#[test]
fn a_changed_note_is_found_out() {
    let one = "kill: Areas/One.md has neither its old nor its new text";
    let changes: [fn(&str) -> Option<String>; 6] = [
        // Without its middle: the header, the id and the last line are there.
        |text| {
            let (header, body) = text.split_once("Links ").unwrap();
            Some(format!(
                "{header}{}",
                &body[body.find("The end.").unwrap()..]
            ))
        },
        |text| Some(text.replace("[[Plan]]", "[[Free]]")),
        |text| Some(text.replace("modified: 2026", "modified: soon, 2026")),
        |text| Some(text.replace("The end.", "modified: 2026-01-01T00:00:00Z\nThe end.")),
        |text| Some(text.replace('\n', "\r\n")),
        |text| Some(format!("{text}\n")),
    ];
    for change in changes {
        is_found_out(|_| {}, &[("Areas/One.md", change)], one);
    }
}

#[test]
fn a_damaged_or_missing_file_is_found_out() {
    const MANIFEST: &str = ".helixnotes/trash/20260101000000000_Plan.md.restore.json";
    assert_eq!(MANIFEST, format!("{TRASHED}.restore.json"));
    for (path, name) in [
        (MANIFEST, ".helixnotes/trash/<id>_Plan.md.restore.json"),
        (".helixnotes/settings.json", ".helixnotes/settings.json"),
        (".helixnotes/vault_id", ".helixnotes/vault_id"),
        (
            ".helixnotes/quick_access.json",
            ".helixnotes/quick_access.json",
        ),
        ("machine/state.json", "machine/state.json"),
        ("Projects/Kit/picture.png", "Projects/Kit/picture.png"),
    ] {
        let damaged = format!("kill: {name} is neither the old nor the new one");
        is_found_out(trash_the_plan, &[(path, |_| Some("[".into()))], &damaged);
        let lost = format!("kill: {name} is lost");
        is_found_out(trash_the_plan, &[(path, |_| None)], &lost);
    }
}

/// Every file too many is named, and one does not hide another.
#[test]
fn a_file_too_many_is_found_out() {
    fn new(_: &str) -> Option<String> {
        Some("6f2c1a52-0d0c-4b52-8a51-3f2f0f7b7c11".into())
    }
    const ONE: Damage = ("Areas/.6f2c1a52-0d0c-4b52-8a51-3f2f0f7b7c11.tmp", new);
    const TWO: Damage = ("Areas/.6f2c1a52-0d0c-4b52-8a51-3f2f0f7b7c12.tmp", new);
    const MARKER: Damage = (
        "Projects/Kit/.helixnotes-directory-move-6f2c1a52-0d0c-4b52-8a51-3f2f0f7b7c11",
        new,
    );
    let marker = "Projects/Kit/.helixnotes-directory-move-<id>";
    for (damage, fault) in [
        (
            &[ONE][..],
            "kill: after the next start Areas/.<id>.tmp is left behind".into(),
        ),
        (
            &[ONE, TWO],
            "kill: after the next start Areas/another .<id>.tmp is left behind".into(),
        ),
        (
            &[MARKER],
            format!("kill: after the next start {marker} is left behind"),
        ),
        (
            &[MARKER],
            format!("error: after the next start it said that it failed, but {marker} is there"),
        ),
    ] {
        is_found_out(|_| {}, damage, &fault);
    }
}

/// The text of a private note, for others to read, in each place it can be.
#[test]
fn wider_permissions_are_found_out() {
    let copy: fn(&str) -> Option<String> = |_| Some("---\nid: id-One\ntitle: One\n".into());
    let record: fn(&str) -> Option<String> = |_| {
        let bytes = b"---\nid: id-One\n";
        Some(serde_json::json!({ "before": bytes }).to_string())
    };
    for (path, name, change) in [
        (
            "Areas/.6f2c1a52-0d0c-4b52-8a51-3f2f0f7b7c11.tmp",
            "Areas/.<id>.tmp",
            copy,
        ),
        (
            "machine/relocation/new.json",
            "machine/relocation/new.json",
            record,
        ),
    ] {
        let fault = format!("kill: {name} can be read by more people than the note in it: One");
        is_found_out(|_| {}, &[(path, change)], &fault);
    }

    for (path, wide) in [
        ("Areas/One.md", 0o644),
        ("Areas/Two.md", 0o600),
        (".helixnotes/quick_access.json", 0o644),
        ("Projects/Kit/picture.png", 0o640),
    ] {
        let operation = |vault: &Vault| {
            set_mode(vault.at(path).as_ref(), wide);
            Ok(())
        };
        // The operation does it when no step fails, too.
        let report = std::panic::catch_unwind(|| sweep("wide", |_| {}, operation, &[], &[]))
            .unwrap_err()
            .downcast::<String>()
            .unwrap();
        let fault = format!("{path} does not have its old permissions");
        assert!(report.contains(&fault), "{fault} is not in {report}");
    }
}

#[test]
#[should_panic(expected = "nothing excuses damage")]
fn no_known_fault_can_be_a_damaged_note() {
    let known = Known {
        fault: "kill: Areas/One.md has neither its old nor its new text".into(),
        why: "never",
    };
    let damage = |vault: &Vault| {
        std::fs::create_dir(vault.at("Archives/Done")).map_err(|error| error.to_string())
    };
    sweep("excused", |_| {}, damage, &[], &[known]);
}
