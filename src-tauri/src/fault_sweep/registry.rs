//! Every command that changes files in the vault is swept, or says here why it is not.

#![cfg(test)]

use std::collections::BTreeSet;
use std::path::Path;

const NOT_WRITTEN: &str = "no sweep written yet";
const OWN_THREAD: &str = "it works on a thread of its own, and the sweep watches one thread";
const NETWORK: &str = "it needs a server to talk to, and the sweep has none";
const SYNCTHING: &str = "it needs Syncthing or the conflict copies that Syncthing makes";
const WHOLE_VAULT: &str =
    "it repairs the vault; each sweep runs those steps as its next start, but without faults";

/// Commands that change files in the vault and are not swept yet, with the reason.
const PENDING: &[(&str, &str)] = &[
    ("add_quick_access", NOT_WRITTEN),
    ("append_to_similar_note", NOT_WRITTEN),
    ("clip_web_page", NETWORK),
    ("create_note", NOT_WRITTEN),
    ("create_notebook", NOT_WRITTEN),
    ("create_version", NOT_WRITTEN),
    ("delete_notebook", NOT_WRITTEN),
    ("duplicate_note", NOT_WRITTEN),
    ("empty_trash", NOT_WRITTEN),
    ("file_unfiled_note", NOT_WRITTEN),
    ("import_obsidian", OWN_THREAD),
    ("notion_publish_now", NETWORK),
    ("notion_setup", NETWORK),
    ("open_vault", WHOLE_VAULT),
    ("permanent_delete", NOT_WRITTEN),
    ("quick_capture_note", NOT_WRITTEN),
    ("remove_quick_access", NOT_WRITTEN),
    ("reorder_quick_access", NOT_WRITTEN),
    ("resolve_sync_conflict", SYNCTHING),
    ("restore_backup", OWN_THREAD),
    ("restore_notebook", NOT_WRITTEN),
    ("retry_repairs", WHOLE_VAULT),
    ("save_attachment", NOT_WRITTEN),
    ("save_image", NOT_WRITTEN),
    ("set_notebook_icon", NOT_WRITTEN),
    ("set_task_done", NOT_WRITTEN),
    ("set_task_due", NOT_WRITTEN),
    ("set_task_priority", NOT_WRITTEN),
    ("sync_now", SYNCTHING),
    ("sync_pair", SYNCTHING),
    ("sync_set_enabled", SYNCTHING),
    ("trash_orphaned_attachments", NOT_WRITTEN),
];

/// Commands that change no file in the vault: they read, or write outside of it.
const NOT_IN_THE_VAULT: &[&str] = &[
    "acknowledge_save_before_close",
    "ai_ask",
    "ai_cancel",
    "ask_notes",
    "begin_vault_switch",
    "cancel_note_window_reservation",
    "check_similar_notes",
    "copy_file_to",
    "copy_image_to_clipboard",
    "copy_png_to_clipboard",
    "copy_text_to_clipboard",
    "count_root_notes",
    "create_backup",
    "delete_backup",
    "delete_custom_theme",
    "dismiss_restore_notice",
    "end_vault_switch",
    "export_custom_theme",
    "export_diagnostics",
    "find_orphaned_attachments",
    "get_ai_status",
    "get_all_note_titles",
    "get_all_tags",
    "get_app_config",
    "get_catch_up_progress",
    "get_graph_data",
    "get_hotkey_status",
    "get_note_switcher_titles",
    "get_note_version_content",
    "get_note_versions",
    "get_notebook_icons",
    "get_notebooks",
    "get_notes",
    "get_pending_open_file",
    "get_quick_access",
    "get_repair_status",
    "get_semantic_status",
    "get_tasks",
    "get_trash",
    "get_vault_stats",
    "import_custom_themes",
    "list_backups",
    "list_sync_conflicts",
    "list_unfiled_notes",
    "load_vault_state",
    "notion_connect",
    "notion_disconnect",
    "notion_set_enabled",
    "notion_status",
    "notion_visible_pages",
    "open_file",
    "open_hotkey_settings",
    "open_url",
    "perf_probe_enabled",
    "read_clipboard_image",
    "read_external_note",
    "read_note",
    "read_unfiled_note",
    "rebuild_semantic_index",
    "record_perf_sample",
    "refresh_ai_status",
    "register_save_participant",
    "reindex",
    "reserve_note_window",
    "reveal_file",
    "save_custom_theme",
    "save_vault_state",
    "search_notes",
    "semantic_search",
    "set_accent_color",
    "set_ai_settings",
    "set_backup_settings",
    "set_content_width",
    "set_font_family",
    "set_font_size",
    "set_general_settings",
    "set_line_height",
    "set_system_themes",
    "set_theme",
    "set_ui_scale",
    "sync_status",
    "test_ai_connection",
    "write_bytes_to",
];

/// Swept one level below the command, which also starts a thread for the history.
const SWEPT_BELOW: &[(&str, &str)] = &[
    ("save_note", "operations::save_note_if_revision("),
    (
        "save_note_or_preserve",
        "operations::save_note_or_preserve(",
    ),
];

/// The names of the functions marked as commands, in every source file.
fn commands() -> BTreeSet<String> {
    let mut commands = BTreeSet::new();
    let sources = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    for entry in walkdir::WalkDir::new(sources) {
        let path = entry.unwrap().into_path();
        if path.extension().is_none_or(|extension| extension != "rs") {
            continue;
        }
        let source = std::fs::read_to_string(path).unwrap();
        let mut lines = source.lines().map(str::trim_start);
        while lines.any(|line| line.starts_with("#[tauri::command")) {
            let (_, name) = lines.find_map(|line| line.split_once("fn ")).unwrap();
            commands.insert(name.split(['(', '<']).next().unwrap().to_string());
        }
    }
    commands
}

/// The names in the list that the app hands to Tauri.
fn registered() -> BTreeSet<String> {
    let (_, list) = include_str!("../lib.rs")
        .split_once("generate_handler![")
        .unwrap();
    list.split_once(']')
        .unwrap()
        .0
        .split(',')
        .map(|path| path.rsplit("::").next().unwrap().trim().to_string())
        .filter(|name| !name.is_empty())
        .collect()
}

#[test]
fn every_command_that_changes_the_vault_is_swept_or_pending() {
    let commands = commands();
    assert_eq!(
        commands,
        registered(),
        "commands found and commands registered"
    );

    let cases = include_str!("cases.rs");
    let swept = |name: &str| {
        cases.contains(&format!("commands::{name}("))
            || SWEPT_BELOW
                .iter()
                .any(|(command, call)| *command == name && cases.contains(call))
    };
    let pending = |name: &str| PENDING.iter().any(|(command, _)| *command == name);
    let outside = |name: &str| NOT_IN_THE_VAULT.contains(&name);
    for name in &commands {
        let lists = [swept(name), pending(name), outside(name)];
        assert_eq!(
            lists.iter().filter(|listed| **listed).count(),
            1,
            "{name}: sweep it in cases.rs, or put it on PENDING with the reason, or on \
             NOT_IN_THE_VAULT when it changes nothing there; it must be on one of them \
             (swept, pending, not in the vault: {lists:?})"
        );
    }
    let listed = PENDING.iter().map(|(name, _)| *name);
    for name in listed.chain(NOT_IN_THE_VAULT.iter().copied()) {
        assert!(commands.contains(name), "{name} is no command any more");
    }
}
