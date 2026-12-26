//! Performing what [`super::plan`] decides.
//!
//! This module holds no judgement about what should happen to a note — that is the
//! planner's job, and it is pure so it can be tested without a Notion account. What lives
//! here is the order of API calls, when the map is written relative to them, and what a
//! failure does to the rest of the run.
//!
//! ## Write the map before the call, not after
//!
//! A page is created in two steps that cannot be atomic: Notion creates it, and we record
//! that it exists. A process killed between them leaves a page nothing knows about, and the
//! next run creates a second one. So the map is written *first*, in
//! [`EntryState::Creating`], and the next run treats that state as "ask Notion whether this
//! page exists" rather than "create". The cost is one extra file write per new note; the
//! alternative is silent duplication that only shows up as two copies of everything.
//!
//! ## A move is always two calls
//!
//! `POST /v1/pages/{id}/move` preserves the page, its content, and its text properties, but
//! drops `multi_select` values — their options are registered on the data source that owns
//! them, and the target has never seen them. So a move is always followed by a property
//! rewrite, *even when the note itself has not changed*. Verified against the live API; see
//! `docs/reports/spike-notion-move-2026-09-10.md`.
//!
//! ## One bad note does not stop the run
//!
//! A note Notion refuses is recorded against its own map entry and the run continues. The
//! opposite — halting — is the failure most likely to go unnoticed for weeks, because a
//! publisher that stops publishing looks exactly like one with nothing to do. Only a
//! rejected token ends a run, because retrying it cannot succeed and spends a budget shared
//! with everything else in the user's workspace.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;

use super::blocks;
use super::client::{NotionClient, NotionError, LOST_CONNECTION_LOOKUPS, LOST_CONNECTION_SETTLE};
use super::config::DatabaseRegistry;
use super::map::{self, EntryState, MapEntry};
use super::plan::{self, Action, InspectedNote, NoteSnapshot, SkipReason};
use super::properties;
use crate::types::NoteMeta;
use crate::vault::para::ParaCategory;

/// What a run did, for the Settings panel.
///
/// Deserialized as well as serialized: the last run is written to a machine-local file so
/// the panel can report it after a restart, and so the background process #57 introduces
/// and the app agree on what happened without talking to each other.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub created: u32,
    pub updated: u32,
    pub moved: u32,
    pub trashed: u32,
    pub up_to_date: u32,
    pub failed: u32,
    /// Counted by reason, because "3 notes not published" with no reason is not an answer.
    pub skipped: BTreeMap<String, u32>,
}

impl Summary {
    fn skip(&mut self, reason: SkipReason) {
        let key = serde_json::to_value(reason)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(|| "unknown".into());
        *self.skipped.entry(key).or_insert(0) += 1;
    }

    pub fn total_skipped(&self) -> u32 {
        self.skipped.values().sum()
    }
}

/// How far a run has got, for a first sync that may take minutes.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Progress {
    pub done: usize,
    pub total: usize,
}

/// A note the publisher is about to consider.
///
/// Carries the parsed frontmatter and the body separately, because the two become different
/// parts of a Notion page: properties and blocks.
pub struct NoteSource {
    pub snapshot: NoteSnapshot,
    pub meta: NoteMeta,
    pub body: String,
}

/// The enumerated notes plus the two deferred filesystem reads the publisher needs.
///
/// Keeping these together makes the hot path's contract explicit: a prepared note is read
/// once for planning, then its live source is checked again immediately before side effects.
pub(crate) struct RunSources<Read, SourceIsCurrent> {
    pub snapshots: Vec<NoteSnapshot>,
    pub read: Read,
    pub source_is_current: SourceIsCurrent,
}

pub fn content_hash(raw: &str) -> String {
    let digest = Sha256::digest(raw.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Read one note from disk into the shape the publisher wants.
pub fn read_note(
    vault_path: &Path,
    relative_path: &str,
) -> Result<(NoteMeta, String, String), String> {
    let full = vault_path.join(relative_path);
    let raw = std::fs::read_to_string(&full).map_err(|error| error.to_string())?;
    let filename = Path::new(relative_path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(relative_path);
    let (meta, body) = crate::vault::frontmatter::parse_note(&raw, filename);
    Ok((meta, body, content_hash(&raw)))
}

/// Publish every changed note, and clear anything the last run left outstanding.
///
/// `report` is called as work completes so a first sync — which can be thousands of notes —
/// is visible rather than looking like a hang. It is a callback rather than a Tauri event so
/// this runs unchanged inside the background process #57 introduces, which has no window to
/// emit to.
/// `read` is called only for notes that survive the modification-time gate, which is the
/// point of taking an enumeration rather than the notes themselves: a caller that had to
/// read every note to call this would have paid the cost the gate exists to avoid.
/// Local lifecycle commands share `deletion_guard` with each Notion side effect. A short
/// per-note critical section rechecks the source and map state immediately before it writes
/// remote or durable state, so a delete cannot race stale create/update work without making a
/// long initial sync block the rest of the note UI.
pub async fn run<Read, SourceIsCurrent>(
    vault_path: &Path,
    client: &NotionClient,
    registry: &DatabaseRegistry,
    deletion_guard: &tokio::sync::Mutex<()>,
    mut sources: RunSources<Read, SourceIsCurrent>,
    mut report: impl FnMut(Progress),
) -> Result<Summary, NotionError>
where
    Read: for<'a> FnMut(&'a NoteSnapshot) -> Result<NoteSource, String>,
    SourceIsCurrent: for<'a> FnMut(&'a NoteSource) -> bool,
{
    let mut summary = Summary::default();

    // Deletions first. Read the map only after taking the guard: a restore may have cleared
    // a tombstone while this run was waiting, and a stale pre-lock snapshot could trash it.
    let tombstone_guard = deletion_guard.lock().await;
    let outstanding = map::all(vault_path);
    let tombstones = plan::tombstone_actions(&outstanding);
    let total = tombstones.len() + sources.snapshots.len();
    let mut done = 0;
    for action in tombstones {
        if let Action::Trash { note_id, page_id } = action {
            let mut trashed = client.trash_page(&page_id).await;
            if let Err(NotionError::Network(detail)) = &trashed {
                // Trashing twice is harmless, and a page already gone reads as done below.
                log::warn!(
                    "Lost the Notion connection trashing {note_id} ({detail}); retrying once"
                );
                tokio::time::sleep(LOST_CONNECTION_SETTLE).await;
                trashed = client.trash_page(&page_id).await;
            }
            match trashed {
                Ok(()) => {
                    let _ = map::remove(vault_path, &note_id);
                    summary.trashed += 1;
                }
                // Already gone in Notion — trashed by hand, or a retry of a call that did
                // land. The tombstone has done its job either way.
                Err(NotionError::NotFound(_)) => {
                    let _ = map::remove(vault_path, &note_id);
                    summary.trashed += 1;
                }
                Err(error) if error.is_fatal() => {
                    log::warn!("Could not trash the Notion page for {note_id}: {error}");
                    return Err(error);
                }
                Err(error) => {
                    log::warn!("Could not trash the Notion page for {note_id}: {error}");
                    summary.failed += 1;
                }
            }
        }
        done += 1;
        report(Progress { done, total });
    }
    drop(tombstone_guard);
    // First pass: decide everything, executing nothing. Deciding first is what lets a run
    // check its creates against Notion in one sweep before any of them happen.
    let mut planned: Vec<(Action, NoteSource)> = Vec::new();
    for snapshot in sources.snapshots {
        let note_id = snapshot.note_id.clone();
        let entry = map::load(vault_path, &note_id);

        // The cheap gate: an unchanged modification time means the file is not read at all.
        if !plan::needs_inspection(entry.as_ref(), snapshot.mtime) {
            summary.up_to_date += 1;
            done += 1;
            report(Progress { done, total });
            continue;
        }

        let note = match (sources.read)(&snapshot) {
            Ok(note) => note,
            Err(error) => {
                // A note that cannot be read is this note's problem, not the run's — it may
                // be mid-write by the editor, or arriving from the other machine.
                log::warn!("Skipping {note_id}, which could not be read: {error}");
                summary.failed += 1;
                done += 1;
                report(Progress { done, total });
                continue;
            }
        };

        let inspected = InspectedNote {
            snapshot: note.snapshot.clone(),
            content_hash: content_hash_of(&note),
        };
        let action = plan::decide(&inspected, entry.as_ref(), registry);
        planned.push((action, note));
    }

    // A note with no map entry may be new, or its entry may have been lost. Only Notion can
    // say which, so any run about to create asks it once, up front, rather than per note.
    // Runs with nothing to create — every idle poll — skip this and still cost nothing.
    if planned
        .iter()
        .any(|(action, _)| matches!(action, Action::Create { .. }))
    {
        let existing = existing_pages(client, registry).await?;
        let mut adopted = 0;
        planned = planned
            .into_iter()
            .map(|(action, note)| {
                let found = existing.get(&note.snapshot.note_id);
                let action = plan::adopt_existing(action, found);
                if found.is_some() && !matches!(action, Action::Create { .. }) {
                    adopted += 1;
                }
                (action, note)
            })
            .collect();
        if adopted > 0 {
            log::warn!(
                "Adopted {adopted} Notion pages that already existed for notes with no map entry — \
                 the map had been lost or damaged, and these would otherwise have been duplicated"
            );
        }
    }

    for (action, note) in planned {
        let note_id = note.snapshot.note_id.clone();
        let lifecycle_guard = deletion_guard.lock().await;
        if !is_still_publishable(vault_path, &note, (sources.source_is_current)(&note)) {
            // A delete, restore, or move won the interval since enumeration. Do not let this
            // stale prepared note recreate a page or overwrite a deletion marker; the next
            // poll will enumerate its current state.
            drop(lifecycle_guard);
            done += 1;
            report(Progress { done, total });
            continue;
        }
        let mut outcome = execute(vault_path, client, registry, &action, &note).await;
        if let Err(NotionError::Network(detail)) = &outcome {
            // The call may have landed. One resolve now, instead of leaving the note failed
            // until the next poll (#186); a second lost connection fails it as before.
            log::warn!(
                "Lost the Notion connection publishing {note_id} ({detail}); resolving it once"
            );
            let retry = action.after_lost_connection();
            outcome = match &retry {
                // What the wait found is used as it is, so no later query can miss a page the
                // wait saw and create a second one.
                //
                // A page that never shows up is not created again in this run: it may still land
                // late, and Notion offers no way to make a second create safe. The note fails
                // and keeps its create intent, and the next run resolves it once the page has
                // had time to show (#186).
                Action::ResolveInterrupted { data_source_id, .. } => {
                    match wait_until_visible(client, registry, &note_id, data_source_id).await {
                        Ok(Some(found)) => {
                            resolve(vault_path, client, &retry, &note, data_source_id, Some(found))
                                .await
                        }
                        Ok(None) => Err(NotionError::Network(format!(
                            "{detail}; the page could not be confirmed, so the next publish resolves it"
                        ))),
                        Err(error) => Err(error),
                    }
                }
                _ => {
                    tokio::time::sleep(LOST_CONNECTION_SETTLE).await;
                    execute(vault_path, client, registry, &retry, &note).await
                }
            };
        }
        if let Err(error) = &outcome {
            // Every failure, the fatal ones too, so the note it happened on is in the log (#185).
            log::warn!("Could not publish {note_id} to Notion: {}", error.message());
        }
        match outcome {
            Ok(()) => tally(&mut summary, &action),
            Err(error) if error.is_fatal() => return Err(error),
            Err(error) => {
                record_failure(vault_path, &note_id, &error);
                summary.failed += 1;
            }
        }
        drop(lifecycle_guard);

        done += 1;
        report(Progress { done, total });
    }

    log::info!(
        "Notion: {} created, {} updated, {} moved, {} trashed, {} unchanged, {} skipped, {} failed ({} requests)",
        summary.created,
        summary.updated,
        summary.moved,
        summary.trashed,
        summary.up_to_date,
        summary.total_skipped(),
        summary.failed,
        client.requests_sent(),
    );
    Ok(summary)
}

/// Return false when an app lifecycle operation has invalidated a prepared snapshot.
///
/// This runs while the shared guard is held. The path-and-id check catches a deleted or moved
/// file even when it never had a map entry; the map check catches a published note whose
/// deletion left a tombstone while the publisher was preparing older work.
fn is_still_publishable(vault_path: &Path, note: &NoteSource, source_is_current: bool) -> bool {
    source_is_current
        && !matches!(
            map::load(vault_path, &note.snapshot.note_id),
            Some(MapEntry {
                state: EntryState::Deleted,
                ..
            })
        )
}

/// Every page this app has published, by note id, as `(page id, data source id)`.
///
/// All four data sources, not just the note's own: a note recategorised while its map
/// entry was missing has its page in the old category's database, and only a full sweep
/// finds it there.
async fn existing_pages(
    client: &NotionClient,
    registry: &DatabaseRegistry,
) -> Result<std::collections::HashMap<String, (String, String)>, NotionError> {
    let mut existing = std::collections::HashMap::new();
    for category in ParaCategory::ALL {
        let Some(link) = registry.link(category) else {
            continue;
        };
        for (page_id, note_id) in client.list_note_pages(&link.data_source_id).await? {
            existing.insert(note_id, (page_id, link.data_source_id.clone()));
        }
    }
    Ok(existing)
}

fn content_hash_of(note: &NoteSource) -> String {
    // The hash covers the whole file, frontmatter included: a tag change alters no body
    // text but does change what the page should say.
    content_hash(&format!(
        "{}\u{0}{}\u{0}{}",
        note.meta.title,
        note.meta.tags.join(","),
        note.body
    ))
}

fn tally(summary: &mut Summary, action: &Action) {
    match action {
        Action::Create { .. } | Action::ResolveInterrupted { .. } => summary.created += 1,
        Action::UpdateContent { .. } => summary.updated += 1,
        Action::Move { .. } => summary.moved += 1,
        Action::Trash { .. } => summary.trashed += 1,
        Action::UpToDate { .. } => summary.up_to_date += 1,
        Action::Skip { reason, .. } => summary.skip(*reason),
    }
}

fn record_failure(vault_path: &Path, note_id: &str, error: &NotionError) {
    // Recorded against the note rather than only logged, so Settings can say which notes
    // are failing and why. A silent skip is how one unpublishable note goes unnoticed.
    let mut entry = map::load(vault_path, note_id).unwrap_or_else(MapEntry::creating);
    entry.last_error = Some(error.message());
    if let Err(problem) = map::save(vault_path, note_id, &entry) {
        log::warn!("Could not record a Notion failure for {note_id}: {problem}");
    }
}

async fn execute(
    vault_path: &Path,
    client: &NotionClient,
    registry: &DatabaseRegistry,
    action: &Action,
    note: &NoteSource,
) -> Result<(), NotionError> {
    // Nothing that does not call Notion needs an executor arm.
    if !action.is_work() {
        return Ok(());
    }

    match action {
        Action::UpToDate { .. } | Action::Skip { .. } => Ok(()),

        Action::Create {
            data_source_id,
            note_id,
            ..
        } => {
            // Written before the call, so an interrupted create leaves a trace.
            map::save(vault_path, note_id, &MapEntry::creating()).map_err(|error| {
                NotionError::Local(format!(
                    "could not record the create intent for {note_id}: {error}"
                ))
            })?;
            let page_id = create_page(client, data_source_id, note).await?;
            publish_entry(vault_path, action, &page_id);
            Ok(())
        }

        Action::ResolveInterrupted {
            note_id,
            data_source_id,
            ..
        } => {
            // Ask Notion before creating anything. The page may exist from the interrupted
            // run; creating blind is how a vault ends up with two pages per note.
            let found = find_existing(client, registry, note_id, data_source_id).await?;
            resolve(vault_path, client, action, note, data_source_id, found).await
        }

        Action::UpdateContent { page_id, .. } => {
            replace_content(client, page_id, note).await?;
            client
                .update_properties(page_id, properties::for_note(&note.meta))
                .await?;
            publish_entry(vault_path, action, page_id);
            Ok(())
        }

        Action::Move {
            page_id,
            data_source_id,
            also_update_content,
            ..
        } => {
            client.move_page(page_id, data_source_id).await?;

            // Unconditional, and not an oversight when the note is unchanged: the move
            // itself drops multi_select values, so the rewrite is what puts the tags back.
            client
                .update_properties(page_id, properties::for_note(&note.meta))
                .await?;

            if *also_update_content {
                replace_content(client, page_id, note).await?;
            }
            publish_entry(vault_path, action, page_id);
            Ok(())
        }

        Action::Trash { note_id, page_id } => {
            client.trash_page(page_id).await?;
            let _ = map::remove(vault_path, note_id);
            Ok(())
        }
    }
}

async fn create_page(
    client: &NotionClient,
    data_source_id: &str,
    note: &NoteSource,
) -> Result<String, NotionError> {
    let mut batches = blocks::batches(blocks::to_blocks(&note.body)).into_iter();
    let first = batches.next().unwrap_or_default();

    let page_id = client
        .create_page(data_source_id, properties::for_note(&note.meta), first)
        .await?;

    // Notion takes 100 blocks per request, so a long note arrives in instalments.
    for batch in batches {
        client.append_blocks(&page_id, batch).await?;
    }
    Ok(page_id)
}

/// Replace a page's content wholesale.
///
/// One erase then one append per hundred blocks, rather than deleting blocks individually:
/// a 200-block note would otherwise cost 200 requests, over a minute at three per second.
/// This does destroy Notion comments anchored to the replaced blocks, which is accepted for
/// a read-only view and recorded on the ticket rather than discovered later.
async fn replace_content(
    client: &NotionClient,
    page_id: &str,
    note: &NoteSource,
) -> Result<(), NotionError> {
    client.erase_content(page_id).await?;
    for batch in blocks::batches(blocks::to_blocks(&note.body)) {
        client.append_blocks(page_id, batch).await?;
    }
    Ok(())
}

/// Finish an unresolved create with what Notion holds for it: adopt the page if one was
/// found, and create one only if none was.
async fn resolve(
    vault_path: &Path,
    client: &NotionClient,
    action: &Action,
    note: &NoteSource,
    data_source_id: &str,
    found: Option<(String, String)>,
) -> Result<(), NotionError> {
    match found {
        Some((page_id, found_in)) => {
            if found_in != data_source_id {
                client.move_page(&page_id, data_source_id).await?;
            }
            replace_content(client, &page_id, note).await?;
            client
                .update_properties(&page_id, properties::for_note(&note.meta))
                .await?;
            publish_entry(vault_path, action, &page_id);
            Ok(())
        }
        None => {
            let page_id = create_page(client, data_source_id, note).await?;
            publish_entry(vault_path, action, &page_id);
            Ok(())
        }
    }
}

/// Look for a page whose create lost its connection, giving it time to show up in a query
/// (#186). Looks up to `LOST_CONNECTION_LOOKUPS` times; `None` means it never appeared. A
/// failed look is returned as the error, never read as "not there": the note then fails and
/// its create intent is resolved by a later run instead of risking a second page.
async fn wait_until_visible(
    client: &NotionClient,
    registry: &DatabaseRegistry,
    note_id: &str,
    data_source_id: &str,
) -> Result<Option<(String, String)>, NotionError> {
    for _ in 0..LOST_CONNECTION_LOOKUPS {
        tokio::time::sleep(LOST_CONNECTION_SETTLE).await;
        if let Some(found) = find_existing(client, registry, note_id, data_source_id).await? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

/// Look for a page carrying this note's id, starting where it should be.
///
/// The other three data sources are searched too, because a note's category can change
/// while an interrupted run is outstanding — the page would then exist somewhere other than
/// where the map expects. Four queries is a poor trade in general and a good one here: this
/// runs only for a note whose state is already known to be unresolved.
async fn find_existing(
    client: &NotionClient,
    registry: &DatabaseRegistry,
    note_id: &str,
    preferred: &str,
) -> Result<Option<(String, String)>, NotionError> {
    if let Some(page_id) = client.find_page_by_note_id(preferred, note_id).await? {
        return Ok(Some((page_id, preferred.to_string())));
    }

    for category in ParaCategory::ALL {
        let Some(link) = registry.link(category) else {
            continue;
        };
        if link.data_source_id == preferred {
            continue;
        }
        if let Some(page_id) = client
            .find_page_by_note_id(&link.data_source_id, note_id)
            .await?
        {
            return Ok(Some((page_id, link.data_source_id.clone())));
        }
    }
    Ok(None)
}

fn publish_entry(vault_path: &Path, action: &Action, page_id: &str) {
    let Some(record) = action.publish_record() else {
        log::error!("Tried to record a non-publishing Notion action as published");
        return;
    };
    let entry = MapEntry {
        state: EntryState::Published,
        page_id: Some(page_id.to_string()),
        data_source_id: Some(record.data_source_id.to_string()),
        content_hash: Some(record.content_hash.to_string()),
        source_mtime: Some(record.mtime),
        relative_path: Some(record.relative_path.to_string()),
        last_error: None,
    };
    if let Err(error) = map::save(vault_path, record.note_id, &entry) {
        // The page exists; only the record of it failed. The next run finds a `Creating`
        // entry or none, asks Notion, and adopts the page rather than duplicating it.
        log::error!(
            "Published {} to Notion but could not record it: {error}",
            record.note_id
        );
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::notion::config::DatabaseLink;
    use chrono::{TimeZone, Utc};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc::{self, Receiver};
    use std::time::Duration;

    pub(crate) fn scripted_server(responses: Vec<(&str, &str)>) -> (String, Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let address = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        let responses: Vec<(String, String)> = responses
            .into_iter()
            .map(|(s, b)| (s.to_string(), b.to_string()))
            .collect();

        std::thread::spawn(move || {
            for (status, body) in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut request = Vec::new();
                let mut buffer = [0_u8; 4096];
                loop {
                    let read = stream.read(&mut buffer).unwrap_or(0);
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..read]);
                    let text = String::from_utf8_lossy(&request);
                    if let Some(index) = text.find("\r\n\r\n") {
                        let declared = text
                            .to_ascii_lowercase()
                            .split("content-length:")
                            .nth(1)
                            .and_then(|rest| {
                                rest.split("\r\n").next()?.trim().parse::<usize>().ok()
                            })
                            .unwrap_or(0);
                        if request.len() >= index + 4 + declared {
                            break;
                        }
                    }
                }
                let _ = tx.send(String::from_utf8_lossy(&request).into_owned());
                // Hang up without answering: the request arrived, and its response is lost.
                if status == "DROP" {
                    continue;
                }
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });

        (format!("http://{address}"), rx)
    }

    /// Drive [`run`] from whole notes, the way every test but the gate test wants to.
    ///
    /// `run` takes an enumeration plus a reader rather than the notes themselves, because a
    /// caller that read every note up front would have paid exactly the cost the
    /// modification-time gate exists to avoid.
    async fn run_notes(
        vault_path: &std::path::Path,
        client: &NotionClient,
        registry: &DatabaseRegistry,
        notes: Vec<NoteSource>,
        report: impl FnMut(Progress),
    ) -> Result<Summary, NotionError> {
        let snapshots: Vec<NoteSnapshot> = notes.iter().map(|n| n.snapshot.clone()).collect();
        let mut by_id: std::collections::HashMap<String, NoteSource> = notes
            .into_iter()
            .map(|n| (n.snapshot.note_id.clone(), n))
            .collect();
        run(
            vault_path,
            client,
            registry,
            &tokio::sync::Mutex::new(()),
            RunSources {
                snapshots,
                read: move |snapshot: &NoteSnapshot| {
                    by_id
                        .remove(&snapshot.note_id)
                        .ok_or_else(|| "no such note".to_string())
                },
                source_is_current: |_: &NoteSource| true,
            },
            report,
        )
        .await
    }

    /// A server for a run that creates: it first answers the sweep of all four databases
    /// that checks whether the pages already exist, then the given responses.
    fn creating_server(responses: Vec<(&str, &str)>) -> (String, Receiver<String>) {
        let mut all = vec![("200 OK", r#"{"results":[],"has_more":false}"#); 4];
        all.extend(responses);
        scripted_server(all)
    }

    fn client(base: &str) -> NotionClient {
        crate::tls::install_crypto_provider();
        NotionClient::with_base("t", base, Duration::from_millis(1)).expect("build the test client")
    }

    fn registry() -> DatabaseRegistry {
        let mut registry = DatabaseRegistry {
            parent_page_id: Some("parent".into()),
            ..Default::default()
        };
        for category in ParaCategory::ALL {
            registry.set_link(
                category,
                DatabaseLink {
                    database_id: format!("db-{}", category.folder_name()),
                    data_source_id: format!("ds-{}", category.folder_name()),
                },
            );
        }
        registry
    }

    fn vault() -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("notion-publish-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn note(id: &str, category: ParaCategory, body: &str) -> NoteSource {
        NoteSource {
            snapshot: NoteSnapshot {
                note_id: id.into(),
                relative_path: format!("{}/{id}.md", category.folder_name()),
                category: Some(category),
                mtime: 100,
            },
            meta: NoteMeta {
                id: id.into(),
                title: "A note".into(),
                tags: vec!["spike".into()],
                pinned: false,
                created: Utc.with_ymd_and_hms(2026, 9, 1, 0, 0, 0).unwrap(),
                modified: Utc.with_ymd_and_hms(2026, 9, 2, 0, 0, 0).unwrap(),
                category: Some(category),
                source_url: None,
            },
            body: body.into(),
        }
    }

    #[tokio::test]
    async fn a_new_note_is_created_and_recorded() {
        let vault = vault();
        let (base, requests) = creating_server(vec![("200 OK", r#"{"id":"page-1"}"#)]);

        let summary = run_notes(
            &vault,
            &client(&base),
            &registry(),
            vec![note("note-1", ParaCategory::Projects, "# Hello")],
            |_| {},
        )
        .await
        .unwrap();

        assert_eq!(summary.created, 1);
        let request = {
            for _ in 0..4 {
                requests.recv().unwrap();
            }
            requests.recv().unwrap()
        };
        assert!(
            request.contains("ds-Projects"),
            "into its category's database"
        );
        assert!(request.contains("note-1"), "carrying its note id");

        let entry = map::load(&vault, "note-1").expect("the mapping must be recorded");
        assert_eq!(entry.state, EntryState::Published);
        assert_eq!(entry.page_id.as_deref(), Some("page-1"));
    }

    #[tokio::test]
    async fn a_page_is_not_created_when_its_intent_cannot_be_persisted() {
        let vault = vault();
        let state_parent = vault.join(".helixnotes");
        std::fs::create_dir_all(&state_parent).unwrap();
        std::fs::write(state_parent.join("notion"), "blocks the state directory").unwrap();
        let (base, requests) = creating_server(vec![]);
        let notion = client(&base);

        let summary = run_notes(
            &vault,
            &notion,
            &registry(),
            vec![note("note-1", ParaCategory::Projects, "# Hello")],
            |_| {},
        )
        .await
        .unwrap();

        assert_eq!(summary.failed, 1);
        assert_eq!(notion.requests_sent(), 4, "only the recovery sweep may run");
        let sent: Vec<String> = requests.try_iter().collect();
        assert!(
            sent.iter()
                .all(|request| !request.starts_with("POST /pages ")),
            "creating without a durable intent can duplicate the page after a crash"
        );
    }

    #[tokio::test]
    async fn a_second_run_over_unchanged_notes_calls_notion_not_at_all() {
        // The whole point of the hash and the mtime: a poll every five minutes must not
        // re-upload the vault.
        let vault = vault();
        let (base, _r) = creating_server(vec![("200 OK", r#"{"id":"page-1"}"#)]);
        let notes = || vec![note("note-1", ParaCategory::Projects, "# Hello")];

        run_notes(&vault, &client(&base), &registry(), notes(), |_| {})
            .await
            .unwrap();

        // A fresh client, so its request count covers the second run alone.
        let second = client(&base);
        let summary = run_notes(&vault, &second, &registry(), notes(), |_| {})
            .await
            .unwrap();

        assert_eq!(
            second.requests_sent(),
            0,
            "an unchanged vault must cost no API calls at all"
        );

        assert_eq!(summary.up_to_date, 1);
        assert_eq!(summary.created, 0);
        assert_eq!(summary.updated, 0);
    }

    #[tokio::test]
    async fn a_recategorised_note_moves_and_always_rewrites_its_properties() {
        // The move drops multi_select values, so the rewrite is not optional even though
        // the note itself did not change.
        let vault = vault();
        map::save(
            &vault,
            "note-1",
            &MapEntry {
                state: EntryState::Published,
                page_id: Some("page-1".into()),
                data_source_id: Some("ds-Projects".into()),
                content_hash: Some(content_hash_of(&note(
                    "note-1",
                    ParaCategory::Areas,
                    "body",
                ))),
                source_mtime: Some(1),
                relative_path: Some("Projects/note-1.md".into()),
                last_error: None,
            },
        )
        .unwrap();

        let (base, requests) = scripted_server(vec![
            ("200 OK", r#"{"id":"page-1"}"#),
            ("200 OK", r#"{"id":"page-1"}"#),
        ]);

        let summary = run_notes(
            &vault,
            &client(&base),
            &registry(),
            vec![note("note-1", ParaCategory::Areas, "body")],
            |_| {},
        )
        .await
        .unwrap();

        assert_eq!(summary.moved, 1);

        let move_request = requests.recv().unwrap();
        assert!(move_request.contains("/pages/page-1/move"));
        assert!(move_request.contains("ds-Areas"));

        let rewrite = requests.recv().unwrap();
        assert!(
            rewrite.contains("multi_select") && rewrite.contains("spike"),
            "the tags dropped by the move must be written back: {rewrite}"
        );

        let entry = map::load(&vault, "note-1").unwrap();
        assert_eq!(entry.data_source_id.as_deref(), Some("ds-Areas"));
        assert_eq!(
            entry.page_id.as_deref(),
            Some("page-1"),
            "identity preserved"
        );
    }

    #[tokio::test]
    async fn an_interrupted_creation_adopts_the_existing_page_instead_of_duplicating() {
        let vault = vault();
        map::save(&vault, "note-1", &MapEntry::creating()).unwrap();

        let (base, requests) = scripted_server(vec![
            // The query that finds the page the interrupted run created.
            ("200 OK", r#"{"results":[{"id":"page-orphan"}]}"#),
            ("200 OK", r#"{"id":"page-orphan"}"#), // erase
            ("200 OK", r#"{"id":"page-orphan"}"#), // append
            ("200 OK", r#"{"id":"page-orphan"}"#), // properties
        ]);

        let summary = run_notes(
            &vault,
            &client(&base),
            &registry(),
            vec![note("note-1", ParaCategory::Projects, "body")],
            |_| {},
        )
        .await
        .unwrap();

        assert_eq!(summary.created, 1);
        let query = requests.recv().unwrap();
        assert!(query.contains("/data_sources/ds-Projects/query"));

        let entry = map::load(&vault, "note-1").unwrap();
        assert_eq!(
            entry.page_id.as_deref(),
            Some("page-orphan"),
            "the orphaned page must be adopted, not left behind with a duplicate beside it"
        );
    }

    const NO_PAGE: &str = r#"{"results":[],"has_more":false}"#;
    const FOUND: &str = r#"{"results":[{"id":"page-landed"}]}"#;

    fn page_posts(requests: &Receiver<String>) -> usize {
        requests
            .try_iter()
            .filter(|request| request.starts_with("POST /pages "))
            .count()
    }

    /// One look for the page across all four data sources, finding nothing.
    fn missed_look() -> Vec<(&'static str, &'static str)> {
        vec![("200 OK", NO_PAGE); 4]
    }

    async fn publish_one(base: &str, vault: &std::path::Path) -> Summary {
        run_notes(
            vault,
            &client(base),
            &registry(),
            vec![note("note-1", ParaCategory::Projects, "body")],
            |_| {},
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_page_created_on_a_lost_connection_is_adopted_in_the_same_run() {
        let vault = vault();
        let (base, requests) = creating_server(vec![
            ("DROP", ""),
            ("200 OK", FOUND),                     // the wait finds it
            ("200 OK", r#"{"id":"page-landed"}"#), // erase
            ("200 OK", r#"{"id":"page-landed"}"#), // append
            ("200 OK", r#"{"id":"page-landed"}"#), // properties
        ]);

        let summary = publish_one(&base, &vault).await;

        assert_eq!((summary.created, summary.failed), (1, 0));
        assert_eq!(
            page_posts(&requests),
            1,
            "the page that landed must not be created again"
        );
        let entry = map::load(&vault, "note-1").unwrap();
        assert_eq!(entry.page_id.as_deref(), Some("page-landed"));
        assert_eq!(entry.last_error, None);
    }

    #[tokio::test]
    async fn a_page_that_shows_up_late_is_still_adopted_not_duplicated() {
        let vault = vault();
        let mut responses = vec![("DROP", "")];
        responses.extend(missed_look()); // not visible yet
        responses.extend(missed_look()); // still not
        responses.extend([
            ("200 OK", FOUND),                     // the wait's third look finds it
            ("200 OK", r#"{"id":"page-landed"}"#), // erase
            ("200 OK", r#"{"id":"page-landed"}"#), // append
            ("200 OK", r#"{"id":"page-landed"}"#), // properties
        ]);
        let (base, requests) = creating_server(responses);

        let summary = publish_one(&base, &vault).await;

        assert_eq!((summary.created, summary.failed), (1, 0));
        assert_eq!(page_posts(&requests), 1);
    }

    /// A first run whose create lost its connection and whose every look found nothing.
    async fn unconfirmed_first_run(vault: &std::path::Path) {
        let mut responses = vec![("DROP", "")];
        for _ in 0..LOST_CONNECTION_LOOKUPS {
            responses.extend(missed_look());
        }
        // Notion would accept a second create: sending it is exactly the duplicate.
        responses.push(("200 OK", r#"{"id":"page-second"}"#));
        let (base, requests) = creating_server(responses);

        let summary = publish_one(&base, vault).await;

        assert_eq!((summary.created, summary.failed), (0, 1));
        assert_eq!(
            page_posts(&requests),
            1,
            "an unconfirmed create is never sent twice in a run"
        );
        let entry = map::load(vault, "note-1").unwrap();
        assert_eq!(
            entry.state,
            EntryState::Creating,
            "the intent survives for the next run"
        );
    }

    #[tokio::test]
    async fn a_page_that_shows_up_after_the_last_look_is_adopted_by_the_next_run() {
        let vault = vault();
        unconfirmed_first_run(&vault).await;

        // By the next run the page that did land is visible.
        let (base, requests) = scripted_server(vec![
            ("200 OK", FOUND),
            ("200 OK", r#"{"id":"page-landed"}"#), // erase
            ("200 OK", r#"{"id":"page-landed"}"#), // append
            ("200 OK", r#"{"id":"page-landed"}"#), // properties
        ]);
        let summary = publish_one(&base, &vault).await;

        assert_eq!((summary.created, summary.failed), (1, 0));
        assert_eq!(
            page_posts(&requests),
            0,
            "exactly one page: the one that landed"
        );
        let entry = map::load(&vault, "note-1").unwrap();
        assert_eq!(entry.page_id.as_deref(), Some("page-landed"));
    }

    #[tokio::test]
    async fn a_page_that_never_landed_is_created_once_by_the_next_run() {
        let vault = vault();
        unconfirmed_first_run(&vault).await;

        let mut responses = missed_look();
        responses.push(("200 OK", r#"{"id":"page-2"}"#));
        let (base, requests) = scripted_server(responses);
        let summary = publish_one(&base, &vault).await;

        assert_eq!((summary.created, summary.failed), (1, 0));
        assert_eq!(page_posts(&requests), 1);
        let entry = map::load(&vault, "note-1").unwrap();
        assert_eq!(entry.page_id.as_deref(), Some("page-2"));
    }

    #[tokio::test]
    async fn a_failed_look_fails_the_note_instead_of_creating_again() {
        // Read as "not there", the failed look would let a second page be created beside one
        // that landed. The note fails and keeps its intent for a later run to resolve.
        let vault = vault();
        // After the failed look, Notion would answer "not there" and accept a create: taking
        // that path is exactly the duplicate.
        let mut responses = vec![("DROP", ""), ("DROP", "")];
        responses.extend(missed_look());
        responses.push(("200 OK", r#"{"id":"page-second"}"#));
        let (base, requests) = creating_server(responses);

        let summary = publish_one(&base, &vault).await;

        assert_eq!((summary.created, summary.failed), (0, 1));
        assert_eq!(page_posts(&requests), 1);
        let entry = map::load(&vault, "note-1").unwrap();
        assert_eq!(
            entry.state,
            EntryState::Creating,
            "the intent survives for the next run"
        );
    }

    #[tokio::test]
    async fn a_lost_map_adopts_existing_pages_instead_of_duplicating_them() {
        // The acceptance criterion: the mapping can be rebuilt if lost. No map entry exists,
        // so the note looks new — but Notion already has its page, carrying its note id.
        let vault = vault();
        let page = r#"{"results":[{"id":"page-kept","properties":{"Note ID":{"rich_text":[{"plain_text":"note-1"}]}}}],"has_more":false}"#;
        let empty = r#"{"results":[],"has_more":false}"#;
        let (base, requests) = scripted_server(vec![
            ("200 OK", page), // Projects: the page is found here
            ("200 OK", empty),
            ("200 OK", empty),
            ("200 OK", empty),
            ("200 OK", r#"{"id":"page-kept"}"#), // erase
            ("200 OK", r#"{"id":"page-kept"}"#), // append
            ("200 OK", r#"{"id":"page-kept"}"#), // properties
        ]);

        let summary = run_notes(
            &vault,
            &client(&base),
            &registry(),
            vec![note("note-1", ParaCategory::Projects, "body")],
            |_| {},
        )
        .await
        .unwrap();

        assert_eq!(summary.created, 0, "creating here is exactly the duplicate");
        assert_eq!(summary.updated, 1);

        let sent: Vec<String> = (0..7).map(|_| requests.recv().unwrap()).collect();
        assert!(
            !sent.iter().any(|r| r.starts_with("POST /pages ")),
            "no page may be created for a note Notion already holds"
        );

        let entry = map::load(&vault, "note-1").expect("the map entry is rebuilt");
        assert_eq!(entry.page_id.as_deref(), Some("page-kept"));
    }

    #[tokio::test]
    async fn a_page_without_a_note_id_is_never_adopted() {
        // Someone added a page to the database by hand. It carries no note id, so it is not
        // ours: it must not be claimed, and the note still gets its own page.
        let vault = vault();
        let stranger = r#"{"results":[{"id":"page-by-hand","properties":{"Note ID":{"rich_text":[]}}}],"has_more":false}"#;
        let empty = r#"{"results":[],"has_more":false}"#;
        let (base, _r) = scripted_server(vec![
            ("200 OK", stranger),
            ("200 OK", empty),
            ("200 OK", empty),
            ("200 OK", empty),
            ("200 OK", r#"{"id":"page-new"}"#),
        ]);

        let summary = run_notes(
            &vault,
            &client(&base),
            &registry(),
            vec![note("note-1", ParaCategory::Projects, "body")],
            |_| {},
        )
        .await
        .unwrap();

        assert_eq!(summary.created, 1);
        assert_eq!(
            map::load(&vault, "note-1").unwrap().page_id.as_deref(),
            Some("page-new")
        );
    }

    #[tokio::test]
    async fn a_tombstoned_page_is_trashed_and_its_entry_removed() {
        let vault = vault();
        map::save(
            &vault,
            "gone",
            &MapEntry {
                state: EntryState::Deleted,
                page_id: Some("page-9".into()),
                data_source_id: Some("ds-Projects".into()),
                content_hash: Some("h".into()),
                source_mtime: Some(1),
                relative_path: Some("Projects/note-1.md".into()),
                last_error: None,
            },
        )
        .unwrap();

        let (base, requests) = scripted_server(vec![("200 OK", r#"{"id":"page-9"}"#)]);

        let summary = run_notes(&vault, &client(&base), &registry(), vec![], |_| {})
            .await
            .unwrap();

        assert_eq!(summary.trashed, 1);
        assert!(requests.recv().unwrap().contains("in_trash"));
        assert!(
            map::load(&vault, "gone").is_none(),
            "the tombstone should be cleared once the page is gone"
        );
    }

    #[tokio::test]
    async fn a_restore_waiting_ahead_of_the_publisher_cancels_the_tombstone() {
        let vault = vault();
        map::save(
            &vault,
            "kept",
            &MapEntry {
                state: EntryState::Deleted,
                page_id: Some("page-9".into()),
                data_source_id: Some("ds-Projects".into()),
                content_hash: Some("h".into()),
                source_mtime: Some(1),
                relative_path: Some("Projects/kept.md".into()),
                last_error: None,
            },
        )
        .unwrap();
        let deletion_guard = tokio::sync::Mutex::new(());
        let local_transaction = deletion_guard.lock().await;
        let (base, requests) = scripted_server(vec![("200 OK", r#"{"id":"page-9"}"#)]);
        let notion = client(&base);
        let databases = registry();
        let future = run(
            &vault,
            &notion,
            &databases,
            &deletion_guard,
            RunSources {
                snapshots: vec![],
                read: |_: &NoteSnapshot| Err("no note should be read".to_string()),
                source_is_current: |_: &NoteSource| true,
            },
            |_| {},
        );
        tokio::pin!(future);

        assert!(
            tokio::time::timeout(Duration::from_millis(20), future.as_mut())
                .await
                .is_err(),
            "the publisher must wait while a local lifecycle transaction owns the guard"
        );
        map::restore(&vault, "kept").unwrap();
        drop(local_transaction);

        let summary = future.await.unwrap();
        assert_eq!(summary.trashed, 0);
        assert_eq!(notion.requests_sent(), 0);
        assert!(requests.try_iter().next().is_none());
        assert_eq!(
            map::load(&vault, "kept").unwrap().state,
            EntryState::Published
        );
    }

    #[tokio::test]
    async fn the_publisher_keeps_the_lifecycle_guard_until_mapping_is_final() {
        let vault = vault();
        let deletion_guard = tokio::sync::Mutex::new(());
        let (base, _requests) = creating_server(vec![("200 OK", r#"{"id":"page-1"}"#)]);
        let notion = client(&base);
        let databases = registry();
        let published = note("note-1", ParaCategory::Projects, "body");
        let snapshot = published.snapshot.clone();
        let mut published = Some(published);

        let summary = run(
            &vault,
            &notion,
            &databases,
            &deletion_guard,
            RunSources {
                snapshots: vec![snapshot],
                read: |_: &NoteSnapshot| published.take().ok_or_else(|| "already read".to_string()),
                source_is_current: |_: &NoteSource| {
                    assert!(
                        deletion_guard.try_lock().is_err(),
                        "a delete must not start while stale publish work can still finalize map state"
                    );
                    true
                },
            },
            |_| {
                assert!(
                    deletion_guard.try_lock().is_ok(),
                    "the lifecycle guard must be released once this mapping is final"
                );
            },
        )
        .await
        .unwrap();

        assert_eq!(summary.created, 1);
        assert!(
            deletion_guard.try_lock().is_ok(),
            "the lifecycle guard must be released when publishing finishes"
        );
    }

    #[tokio::test]
    async fn a_deleted_snapshot_never_creates_an_orphan_page() {
        // The source-check closure models a deletion that landed after enumeration and
        // planning but before this note's per-note lifecycle transaction began.
        let vault = vault();
        let deletion_guard = tokio::sync::Mutex::new(());
        let (base, requests) = creating_server(vec![]);
        let notion = client(&base);
        let databases = registry();
        let published = note("note-1", ParaCategory::Projects, "body");
        let snapshot = published.snapshot.clone();
        let mut published = Some(published);

        let summary = run(
            &vault,
            &notion,
            &databases,
            &deletion_guard,
            RunSources {
                snapshots: vec![snapshot],
                read: |_: &NoteSnapshot| published.take().ok_or_else(|| "already read".to_string()),
                source_is_current: |_: &NoteSource| false,
            },
            |_| {},
        )
        .await
        .unwrap();

        assert_eq!(summary.created, 0);
        let sent: Vec<String> = requests.try_iter().collect();
        assert!(
            sent.iter()
                .all(|request| !request.starts_with("POST /pages ")),
            "a deleted local note must not leave an unreachable Notion page behind"
        );
    }

    #[tokio::test]
    async fn a_page_already_gone_from_notion_clears_its_tombstone_rather_than_retrying_forever() {
        let vault = vault();
        map::save(
            &vault,
            "gone",
            &MapEntry {
                state: EntryState::Deleted,
                page_id: Some("page-9".into()),
                data_source_id: None,
                content_hash: None,
                source_mtime: None,
                relative_path: None,
                last_error: None,
            },
        )
        .unwrap();

        let (base, _r) = scripted_server(vec![("404 Not Found", r#"{"message":"gone"}"#)]);

        let summary = run_notes(&vault, &client(&base), &registry(), vec![], |_| {})
            .await
            .unwrap();

        assert_eq!(summary.trashed, 1);
        assert!(map::load(&vault, "gone").is_none());
    }

    #[tokio::test]
    async fn one_rejected_note_does_not_stop_the_others() {
        // A publisher that stops publishing looks exactly like one with nothing to do,
        // which is why this must not halt.
        let vault = vault();
        let (base, _r) = creating_server(vec![
            (
                "400 Bad Request",
                r#"{"message":"body.children[0] invalid"}"#,
            ),
            ("200 OK", r#"{"id":"page-2"}"#),
        ]);

        let summary = run_notes(
            &vault,
            &client(&base),
            &registry(),
            vec![
                note("bad", ParaCategory::Projects, "body"),
                note("good", ParaCategory::Projects, "body"),
            ],
            |_| {},
        )
        .await
        .unwrap();

        assert_eq!(summary.failed, 1);
        assert_eq!(summary.created, 1);

        let failed = map::load(&vault, "bad").expect("the failure must be recorded");
        assert!(
            failed.last_error.is_some(),
            "a silent skip is how one unpublishable note goes unnoticed for weeks"
        );
    }

    #[tokio::test]
    async fn a_rejected_token_stops_the_run_immediately() {
        let vault = vault();
        let (base, _r) = scripted_server(vec![
            ("401 Unauthorized", r#"{"message":"API token is invalid."}"#),
            ("200 OK", r#"{"id":"page-2"}"#),
        ]);

        let error = run_notes(
            &vault,
            &client(&base),
            &registry(),
            vec![
                note("one", ParaCategory::Projects, "body"),
                note("two", ParaCategory::Projects, "body"),
            ],
            |_| {},
        )
        .await
        .unwrap_err();

        assert!(error.is_fatal());
        assert!(
            map::load(&vault, "two").is_none(),
            "the second note should never have been attempted"
        );
    }

    #[tokio::test]
    async fn a_conflict_copy_is_skipped_and_counted() {
        let vault = vault();
        let (base, _r) = scripted_server(vec![]);
        let mut copy = note("note-1", ParaCategory::Projects, "body");
        copy.snapshot.relative_path =
            "Projects/Note.sync-conflict-20260903-141500-ABCDEF.md".into();

        let summary = run_notes(&vault, &client(&base), &registry(), vec![copy], |_| {})
            .await
            .unwrap();

        assert_eq!(summary.total_skipped(), 1);
        assert_eq!(summary.skipped.get("conflict_copy"), Some(&1));
        assert_eq!(summary.created, 0);
    }

    #[tokio::test]
    async fn an_uncategorised_note_is_skipped_with_a_reason_the_panel_can_show() {
        let vault = vault();
        let (base, _r) = scripted_server(vec![]);
        let mut orphan = note("note-1", ParaCategory::Projects, "body");
        orphan.snapshot.category = None;

        let summary = run_notes(&vault, &client(&base), &registry(), vec![orphan], |_| {})
            .await
            .unwrap();

        assert_eq!(summary.skipped.get("uncategorised"), Some(&1));
    }

    #[tokio::test]
    async fn a_long_note_is_sent_in_batches_of_a_hundred_blocks() {
        let vault = vault();
        let body = (0..250)
            .map(|n| format!("Paragraph {n}."))
            .collect::<Vec<_>>()
            .join("\n\n");

        let (base, requests) = creating_server(vec![
            ("200 OK", r#"{"id":"page-1"}"#),
            ("200 OK", r#"{"id":"page-1"}"#),
            ("200 OK", r#"{"id":"page-1"}"#),
        ]);

        let summary = run_notes(
            &vault,
            &client(&base),
            &registry(),
            vec![note("long", ParaCategory::Projects, &body)],
            |_| {},
        )
        .await
        .unwrap();

        assert_eq!(summary.created, 1);
        let create = {
            for _ in 0..4 {
                requests.recv().unwrap();
            }
            requests.recv().unwrap()
        };
        assert!(create.contains("POST /pages"));
        // Two appends follow the create: 250 blocks is 100 + 100 + 50.
        assert!(requests.recv().unwrap().contains("/blocks/page-1/children"));
        assert!(requests.recv().unwrap().contains("/blocks/page-1/children"));
    }

    #[tokio::test]
    async fn progress_is_reported_for_every_note_so_a_first_sync_is_not_a_hang() {
        let vault = vault();
        let (base, _r) = creating_server(vec![
            ("200 OK", r#"{"id":"p1"}"#),
            ("200 OK", r#"{"id":"p2"}"#),
        ]);

        let mut seen = Vec::new();
        run_notes(
            &vault,
            &client(&base),
            &registry(),
            vec![
                note("one", ParaCategory::Projects, "a"),
                note("two", ParaCategory::Areas, "b"),
            ],
            |progress| seen.push((progress.done, progress.total)),
        )
        .await
        .unwrap();

        assert_eq!(seen, vec![(1, 2), (2, 2)]);
    }

    #[tokio::test]
    async fn an_unchanged_note_is_never_even_read_from_disk() {
        // The reason `run` takes an enumeration and a reader rather than the notes: at
        // twelve polls an hour, re-reading the whole vault to learn nothing is the cost
        // this exists to avoid.
        let vault = vault();
        map::save(
            &vault,
            "note-1",
            &MapEntry {
                state: EntryState::Published,
                page_id: Some("page-1".into()),
                data_source_id: Some("ds-Projects".into()),
                content_hash: Some("whatever".into()),
                source_mtime: Some(100),
                relative_path: Some("Projects/note-1.md".into()),
                last_error: None,
            },
        )
        .unwrap();

        let (base, _r) = scripted_server(vec![]);
        let snapshot = note("note-1", ParaCategory::Projects, "body").snapshot;
        let mut reads = 0;

        let summary = run(
            &vault,
            &client(&base),
            &registry(),
            &tokio::sync::Mutex::new(()),
            RunSources {
                snapshots: vec![snapshot],
                read: |_: &NoteSnapshot| {
                    reads += 1;
                    Err("the file should never have been opened".to_string())
                },
                source_is_current: |_: &NoteSource| true,
            },
            |_| {},
        )
        .await
        .unwrap();

        assert_eq!(reads, 0, "an unchanged mtime must not cost a file read");
        assert_eq!(summary.up_to_date, 1);
    }

    #[tokio::test]
    async fn a_note_that_cannot_be_read_is_skipped_without_stopping_the_run() {
        // Mid-write by the editor, or still arriving from the other machine.
        let vault = vault();
        let (base, _r) = creating_server(vec![("200 OK", r#"{"id":"page-2"}"#)]);
        let unreadable = note("locked", ParaCategory::Projects, "body").snapshot;
        let readable = note("fine", ParaCategory::Projects, "body");
        let readable_snapshot = readable.snapshot.clone();
        let mut readable = Some(readable);

        let summary = run(
            &vault,
            &client(&base),
            &registry(),
            &tokio::sync::Mutex::new(()),
            RunSources {
                snapshots: vec![unreadable, readable_snapshot],
                read: |snapshot: &NoteSnapshot| {
                    if snapshot.note_id == "fine" {
                        readable.take().ok_or_else(|| "already taken".to_string())
                    } else {
                        Err("permission denied".to_string())
                    }
                },
                source_is_current: |_: &NoteSource| true,
            },
            |_| {},
        )
        .await
        .unwrap();

        assert_eq!(summary.failed, 1);
        assert_eq!(summary.created, 1, "the readable note still publishes");
    }

    #[test]
    fn a_tag_change_alone_counts_as_a_change() {
        // The body is untouched, but the page would show the wrong tags.
        let mut tagged = note("note-1", ParaCategory::Projects, "same body");
        let before = content_hash_of(&tagged);
        tagged.meta.tags = vec!["different".into()];
        assert_ne!(before, content_hash_of(&tagged));
    }

    #[test]
    fn a_title_change_alone_counts_as_a_change() {
        let mut renamed = note("note-1", ParaCategory::Projects, "same body");
        let before = content_hash_of(&renamed);
        renamed.meta.title = "Renamed".into();
        assert_ne!(before, content_hash_of(&renamed));
    }
}
