//! Machine-local semantic retrieval derived from the Markdown vault.

use crate::types::{NoteMeta, SearchResult};
use crate::vault::para::ParaCategory;
use rusqlite::{params, Connection, ErrorCode};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use walkdir::WalkDir;

const EMBEDDING_PROFILE: &str = "ollama:embeddinggemma:chunks-v2";
/// The layout of this machine-local projection, recorded in the file's `user_version`.
///
/// Bump this whenever the tables, columns, or constraints below change. `CREATE TABLE IF NOT
/// EXISTS` alone silently adopts whatever tables it finds, so an older file would keep its
/// old columns and only fail later, at a query, as if the data were wrong. The version makes
/// that mismatch explicit at open. It is a separate contract from `EMBEDDING_PROFILE`: this
/// one describes the shape of the store, that one describes what the vectors in it mean.
const SEMANTIC_SCHEMA_VERSION: i64 = 1;
/// `notes`, `chunks`, and `pending_notes` — a file carrying only some of them is unusable.
const SEMANTIC_TABLES: [&str; 3] = ["notes", "chunks", "pending_notes"];
const CHUNK_CHARACTERS: usize = 1_500;
const CHUNK_OVERLAP: usize = 200;
// Do not present a note merely because it is the least unrelated result in a small vault.
// Calibrated for the chunks-v2 prompts against live embeddinggemma (#130): 24 paraphrased
// queries over 24 notes scored their right note at 0.258 or above, and 8 queries with no
// matching note topped out at 0.192.
const MIN_SEMANTIC_SCORE: f32 = 0.22;
/// EmbeddingGemma's retrieval prompts. Without them a paraphrase and an unrelated note
/// scored within 0.02 of each other, so no cutoff could keep one and hide the other (#130).
/// Changing either prompt changes what stored vectors mean, so it requires a new profile.
const QUERY_PROMPT: &str = "task: search result | query: ";
/// How long a search waits for the vector cache to finish loading before it reports the index
/// as still loading. Waiting forever would leave the search spinner up if loading stalls.
const CACHE_READY_DEADLINE: Duration = if cfg!(test) {
    Duration::from_millis(300)
} else {
    Duration::from_secs(5)
};

fn query_input(query: &str) -> String {
    format!("{QUERY_PROMPT}{query}")
}

fn document_input(title: &str, text: &str) -> String {
    let title = if title.trim().is_empty() {
        "none"
    } else {
        title
    };
    format!("title: {title} | text: {text}")
}

/// The external inference boundary. Production talks to Ollama; tests substitute a
/// deterministic implementation while retaining the real SQLite store.
pub trait EmbeddingBackend: Send + Sync {
    fn embed(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>, String>;
}

pub struct OllamaEmbeddingBackend {
    endpoint: String,
    bearer_token: Option<String>,
    /// Built on first use, never in `new`.
    ///
    /// A blocking client must not be built on the async runtime: reqwest's debug builds
    /// panic when they do, and release builds block a runtime worker instead. `new` runs
    /// inside `open_vault`, an async command, so building here left every `tauri dev`
    /// launch on a permanent spinner (#64). `embed` only ever runs off the runtime — on the
    /// background worker, or through `spawn_blocking` — so building where it is used keeps
    /// construction off the runtime whoever opens the index. Dropping one on the runtime is
    /// safe: its `Drop` only signals and joins its own thread.
    client: OnceLock<reqwest::blocking::Client>,
}

impl OllamaEmbeddingBackend {
    pub fn new(base_url: &str, bearer_token: Option<String>) -> Result<Self, String> {
        let base_url = base_url.trim().trim_end_matches('/');
        if base_url.is_empty() {
            return Err("No Ollama address is configured for semantic search".to_string());
        }
        Ok(Self {
            endpoint: format!("{base_url}/api/embed"),
            bearer_token: bearer_token.filter(|token| !token.trim().is_empty()),
            client: OnceLock::new(),
        })
    }

    fn client(&self) -> Result<&reqwest::blocking::Client, String> {
        if let Some(client) = self.client.get() {
            return Ok(client);
        }
        let client = crate::tls::blocking_client_builder()
            .connect_timeout(crate::ai_health::REQUEST_CONNECT_TIMEOUT)
            .timeout(crate::ai_health::REQUEST_STALL_TIMEOUT)
            .build()
            .map_err(|error| {
                format!(
                    "Could not start the embedding client: {}",
                    crate::tls::build_failure(&error)
                )
            })?;
        // Two workers racing here each build one; the loser's is dropped, off the runtime.
        Ok(self.client.get_or_init(|| client))
    }
}

impl EmbeddingBackend for OllamaEmbeddingBackend {
    fn embed(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>, String> {
        #[derive(serde::Serialize)]
        struct Request<'a> {
            model: &'static str,
            input: &'a [String],
            truncate: bool,
        }
        #[derive(serde::Deserialize)]
        struct Response {
            embeddings: Vec<Vec<f32>>,
        }

        let mut request = self.client()?.post(&self.endpoint).json(&Request {
            model: "embeddinggemma",
            input: inputs,
            // Chunking owns the size boundary. Silent server-side truncation would make
            // the stored vector describe less text than its matching snippet claims.
            truncate: false,
        });
        if let Some(token) = self.bearer_token.as_deref() {
            request = request.bearer_auth(token);
        }
        let response =
            request
                .send()
                .map_err(|error| match crate::tls::untrusted_certificate(&error) {
                    Some(reason) => format!(
                    "The embedding backend's certificate is not trusted by this computer ({reason})"
                ),
                    None => format!("Could not reach the embedding backend: {error}"),
                })?;
        let status = response.status();
        if !status.is_success() {
            let detail = response.text().unwrap_or_default();
            return Err(if detail.trim().is_empty() {
                format!("The embedding backend returned HTTP {status}")
            } else {
                format!("The embedding backend returned HTTP {status}: {detail}")
            });
        }
        response
            .json::<Response>()
            .map(|response| response.embeddings)
            .map_err(|error| format!("The embedding backend returned invalid JSON: {error}"))
    }
}

/// One indexed note's vectors, decoded, so a search ranks without reading any blob (#159).
/// Reading every chunk row per search cost about 46 MB of I/O on the 10,000-note fixture, and
/// on Windows a scan that met startup I/O took over a second.
struct CachedNote {
    path: String,
    /// Breaks score ties, so ranking needs no lookup however many notes tie.
    title: String,
    profile: String,
    category: Option<String>,
    /// `(ordinal, vector)`, in ordinal order.
    chunks: Vec<(i64, Vec<f32>)>,
}

/// ponytail: every vector stays in memory, so memory grows linearly with chunk count: about
/// 3 KB per 768-dimension chunk plus metadata, or roughly 31 MB for the 10,000-note fixture.
/// Storing f16 or quantized vectors is the upgrade, and it needs its own ranking validation.
enum CacheState {
    /// Not loaded yet; the first search loads it inline.
    NotLoaded,
    /// A background load is running; searches wait for it, up to `CACHE_READY_DEADLINE`.
    Loading,
    Ready(HashMap<String, CachedNote>),
    /// Loading failed; searches use the SQL scan for the rest of this session.
    Failed,
}

/// Kept equal to the committed `notes` and `chunks` tables. Every change is published while
/// the database mutex is still held, after its commit, and always taken in that order:
/// database, then cache.
struct VectorCache {
    state: Mutex<CacheState>,
    ready: Condvar,
}

pub struct SemanticIndex {
    database: Mutex<Connection>,
    cache: VectorCache,
    /// Set when a newer index on the same database replaces this one. A retired index writes
    /// nothing, so a commit cannot land behind the new index's cache snapshot; the new index
    /// reconciles from the vault and picks up anything this one dropped.
    retired: AtomicBool,
    /// How many searches ranked with the SQL scan, so tests can tell the two paths apart.
    #[cfg(test)]
    sql_scans: AtomicUsize,
    /// Reports where a search is, so tests can order a race without sleeping.
    #[cfg(test)]
    search_events: Mutex<Option<Sender<&'static str>>>,
    backend: Arc<dyn EmbeddingBackend>,
    wake_worker: OnceLock<Sender<()>>,
    embedding_outage_reported: AtomicBool,
    last_reported_unreadable: AtomicUsize,
    /// The last recorded indexing pass, shown in Settings. Never persisted (#158).
    last_pass: Mutex<Option<IndexingPass>>,
    /// Called after a pass that shows the backend back with the queue indexed (#216).
    caught_up_hook: OnceLock<Box<dyn Fn() + Send + Sync>>,
    /// Set when a pass embeds notes, cleared when the hook runs: notes queued mid-pass can
    /// leave the hook owed to a later pass (#216).
    caught_up_owed: AtomicBool,
    /// Rebuilds and reconciles still filling the queue, plus one for a started index's first:
    /// while any runs, an empty queue can still be missing notes (#216).
    fills_running: AtomicUsize,
    /// Set when the index starts, cleared when its first rebuild or reconcile ends.
    first_fill_owed: AtomicBool,
    /// Rebuilds and reconciles ever started.
    fills_started: AtomicUsize,
    /// `fills_started` when the caught-up hook last ran, so a rerun can tell one started since.
    caught_up_at: AtomicUsize,
    /// Notes queued so far, so a rerun can tell a note was saved during a check, even one
    /// embedded before the check ended.
    notes_queued: AtomicUsize,
    /// A rebuild or reconcile that stopped part way or overlapped another, by its vault and the
    /// last fill started when it ended, until a fill started after that completes alone: notes
    /// can be neither queued nor indexed meanwhile.
    failed_fill: Mutex<Option<(std::path::PathBuf, usize)>>,
    profile: String,
}

/// Held while a rebuild or reconcile fills the queue; the caught-up hook waits for the last one
/// to end (#216). One dropped without [`Filling::finish`] stopped part way.
struct Filling<'a> {
    index: &'a SemanticIndex,
    vault: &'a Path,
    started: usize,
    finished: bool,
}

impl Filling<'_> {
    /// Every note in the vault is now queued or indexed.
    fn finish(mut self) {
        self.finished = true;
    }
}

impl Drop for Filling<'_> {
    fn drop(&mut self) {
        let index = self.index;
        if let Ok(mut failed) = index.failed_fill.lock() {
            let latest = index.fills_started.load(Ordering::SeqCst);
            // One started meanwhile may have read the index before this one wrote to it, while
            // this one walked the vault before it: neither result stands.
            if !self.finished || latest != self.started {
                *failed = Some((self.vault.to_path_buf(), latest));
            } else if failed.as_ref().is_some_and(|(_, at)| *at < self.started) {
                *failed = None;
            }
        }
        // A started index's first fill also ends its own share: it finds the notes changed
        // while the app was closed.
        let ended = 1 + usize::from(index.first_fill_owed.swap(false, Ordering::SeqCst));
        if index.fills_running.fetch_sub(ended, Ordering::SeqCst) == ended {
            index.run_caught_up_hook_if_due(index.fills_quiet());
        }
    }
}

struct PreparedNote {
    path: String,
    key: String,
    hash: String,
    meta: NoteMeta,
    body: String,
}

impl PreparedNote {
    fn from_text(path: &Path, raw: &str) -> Self {
        let filename = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        let (meta, body) = crate::vault::frontmatter::parse_note(raw, filename);
        let path = path.to_string_lossy().to_string();
        let key = if meta.id.trim().is_empty() {
            format!("path:{path}")
        } else {
            format!("id:{}", meta.id)
        };
        Self {
            path,
            key,
            hash: content_hash(raw),
            meta,
            body,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SemanticStatus {
    pub indexed_notes: usize,
    pub queued_notes: usize,
    pub model: String,
    /// The last recorded indexing pass since this index opened. `None` until there is one.
    pub last_pass: Option<IndexingPass>,
}

/// One finished indexing pass: a call to `retry_pending` that sent at least one note to the
/// embedding backend (#158). It exists to show where indexing time goes, so it lives in memory
/// only and is lost on restart.
///
/// Times are whole milliseconds. The four stage times cover separate spans of the pass, so
/// they never add up to more than `total_ms`. The rest is mostly listing the queue, dropping
/// vanished notes and updating the in-memory vector cache.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexingPass {
    /// Notes the backend returned usable vectors for.
    pub notes: usize,
    /// Chunks embedded for those notes.
    pub chunks: usize,
    /// Wall-clock time of the whole pass.
    pub total_ms: u64,
    /// Reading note files.
    pub read_ms: u64,
    /// Turning notes into embedding inputs: parsing them and cutting them into chunks.
    pub chunk_ms: u64,
    /// The embedding backend calls.
    pub embed_ms: u64,
    /// SQLite work refreshing pending rows and committing vectors, lock waits included.
    pub database_ms: u64,
    /// The pass ended because the backend was unavailable or returned unusable vectors.
    pub stopped: bool,
}

/// What a pass has measured so far. Kept as `Duration`s and converted once, in `finish`, so
/// rounding each stage cannot push their sum past the total.
#[derive(Default)]
struct PassTiming {
    backend_called: bool,
    notes: usize,
    chunks: usize,
    read: Duration,
    chunk: Duration,
    embed: Duration,
    database: Duration,
}

impl PassTiming {
    /// The record of a pass that took `total`, or `None` when it sent nothing to the backend.
    fn finish(self, total: Duration, stopped: bool) -> Option<IndexingPass> {
        self.backend_called.then(|| IndexingPass {
            notes: self.notes,
            chunks: self.chunks,
            total_ms: whole_ms(total),
            read_ms: whole_ms(self.read),
            chunk_ms: whole_ms(self.chunk),
            embed_ms: whole_ms(self.embed),
            database_ms: whole_ms(self.database),
            stopped,
        })
    }
}

/// Truncates rather than rounds: truncated parts never add up to more than the truncated
/// whole they came from.
fn whole_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// While Ollama is down the worker retries every 20 s, and each retry is a pass that embeds
/// nothing. Only the first of those in an outage is logged; Settings still shows the latest.
fn worth_logging(pass: &IndexingPass, outage_already_reported: bool) -> bool {
    !(pass.stopped && pass.notes == 0 && outage_already_reported)
}

enum RetryOutcome {
    QueueProcessed,
    BackendUnavailable,
}

impl SemanticIndex {
    pub fn open(
        vault: &Path,
        base_url: &str,
        bearer_token: Option<String>,
    ) -> Result<Self, String> {
        let database = crate::machine_local::semantic_database_path(vault)?;
        Self::open_at(
            &database,
            Arc::new(OllamaEmbeddingBackend::new(base_url, bearer_token)?),
        )
    }

    pub fn open_at(database: &Path, backend: Arc<dyn EmbeddingBackend>) -> Result<Self, String> {
        Self::open_at_with_profile(database, backend, EMBEDDING_PROFILE)
    }

    fn open_at_with_profile(
        database: &Path,
        backend: Arc<dyn EmbeddingBackend>,
        profile: &str,
    ) -> Result<Self, String> {
        if let Some(parent) = database.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        let connection = open_derived_database(database)?;
        Ok(Self {
            database: Mutex::new(connection),
            cache: VectorCache {
                state: Mutex::new(CacheState::NotLoaded),
                ready: Condvar::new(),
            },
            retired: AtomicBool::new(false),
            #[cfg(test)]
            sql_scans: AtomicUsize::new(0),
            #[cfg(test)]
            search_events: Mutex::new(None),
            backend,
            wake_worker: OnceLock::new(),
            embedding_outage_reported: AtomicBool::new(false),
            last_reported_unreadable: AtomicUsize::new(0),
            last_pass: Mutex::new(None),
            caught_up_hook: OnceLock::new(),
            caught_up_owed: AtomicBool::new(false),
            fills_running: AtomicUsize::new(0),
            first_fill_owed: AtomicBool::new(false),
            fills_started: AtomicUsize::new(0),
            caught_up_at: AtomicUsize::new(0),
            notes_queued: AtomicUsize::new(0),
            failed_fill: Mutex::new(None),
            profile: profile.to_string(),
        })
    }
}

/// What opening the derived database found.
enum Prepared {
    /// Usable as-is: the schema version and tables are the ones this build wrote.
    Ready(Connection),
    /// Present but not interpretable by this build, with the reason to log.
    Incompatible(String),
}

/// Open the semantic projection, replacing it whenever its contents cannot be trusted.
///
/// Every branch here is safe because this database holds no source of truth. The Markdown
/// vault does, and `reconcile_from_notes` — which every caller runs after opening — requeues
/// whatever the replacement is missing. Reusing a file this build cannot interpret is the
/// only unsafe option, because the damage would surface later as wrong answers.
fn open_derived_database(database: &Path) -> Result<Connection, String> {
    let reason = match prepare_database(database) {
        Ok(Prepared::Ready(connection)) => return Ok(connection),
        Ok(Prepared::Incompatible(reason)) => reason,
        Err(error) if is_corrupt_database(&error) => {
            "the file is not a readable SQLite database".to_string()
        }
        Err(error) => return Err(error.to_string()),
    };

    log::info!("Recreating the semantic index from Markdown because {reason}.");
    remove_derived_database(database)?;
    match prepare_database(database).map_err(|error| error.to_string())? {
        Prepared::Ready(connection) => Ok(connection),
        // The replacement is a file this build just created, so this cannot normally happen.
        Prepared::Incompatible(reason) => Err(format!(
            "The semantic index could not be recreated: {reason}"
        )),
    }
}

fn prepare_database(database: &Path) -> rusqlite::Result<Prepared> {
    let connection = Connection::open(database)?;
    connection.execute_batch("PRAGMA foreign_keys = ON;")?;
    // Reads the file header, so a file that is not a database is rejected here.
    let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    let tables = derived_table_count(&connection)?;

    if tables == 0 {
        // A new file, or one just replaced: stamp the version together with the tables so the
        // two can never disagree.
        create_schema(&connection)?;
        return Ok(Prepared::Ready(connection));
    }
    if tables != SEMANTIC_TABLES.len() {
        return Ok(Prepared::Incompatible(format!(
            "it has {tables} of the {} expected tables",
            SEMANTIC_TABLES.len()
        )));
    }
    if version != SEMANTIC_SCHEMA_VERSION {
        return Ok(Prepared::Incompatible(if version == 0 {
            "it predates semantic schema versioning".to_string()
        } else {
            format!(
                "it declares semantic schema version {version} and this build writes \
                 {SEMANTIC_SCHEMA_VERSION}"
            )
        }));
    }
    Ok(Prepared::Ready(connection))
}

/// How many of the expected tables this file actually has.
///
/// Driven by `SEMANTIC_TABLES` rather than a literal name list, so adding a table to the
/// schema cannot leave the completeness check silently looking for the old set.
fn derived_table_count(connection: &Connection) -> rusqlite::Result<usize> {
    let mut statement = connection
        .prepare("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1")?;
    let mut present = 0;
    for table in SEMANTIC_TABLES {
        present += statement.query_row([table], read_count)?;
    }
    Ok(present)
}

/// Reads the `COUNT(*)` in a row's first column. SQLite returns it as an `i64`, and one that does
/// not fit a `usize` is an error rather than a wrapped or zeroed count.
fn read_count(row: &rusqlite::Row<'_>) -> rusqlite::Result<usize> {
    let count: i64 = row.get(0)?;
    usize::try_from(count).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, count))
}

fn create_schema(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS notes (
                    note_key TEXT PRIMARY KEY,
                    path TEXT NOT NULL UNIQUE,
                    title TEXT NOT NULL,
                    category TEXT,
                    content_hash TEXT NOT NULL,
                    profile TEXT NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS chunks (
                    note_key TEXT NOT NULL REFERENCES notes(note_key) ON DELETE CASCADE,
                    ordinal INTEGER NOT NULL,
                    text TEXT NOT NULL,
                    embedding BLOB NOT NULL,
                    PRIMARY KEY (note_key, ordinal)
                 );
                 CREATE TABLE IF NOT EXISTS pending_notes (
                    note_key TEXT PRIMARY KEY,
                    path TEXT NOT NULL UNIQUE,
                    content_hash TEXT NOT NULL,
                    profile TEXT NOT NULL
                 );",
    )?;
    connection.pragma_update(None, "user_version", SEMANTIC_SCHEMA_VERSION)?;
    Ok(())
}

fn is_corrupt_database(error: &rusqlite::Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
    )
}

fn remove_derived_database(database: &Path) -> Result<(), String> {
    for path in [
        database.to_path_buf(),
        path_with_suffix(database, "-wal"),
        path_with_suffix(database, "-shm"),
    ] {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "Could not replace the corrupt semantic index at {}: {error}",
                    path.display()
                ))
            }
        }
    }
    Ok(())
}

fn path_with_suffix(path: &Path, suffix: &str) -> std::path::PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    value.into()
}

impl SemanticIndex {
    pub fn note_changed(&self, path: &Path) -> Result<(), String> {
        let raw = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
        self.queue_text(path, &raw)
    }

    /// Queue a note from text already read, and wake the worker to embed it.
    fn queue_text(&self, path: &Path, raw: &str) -> Result<(), String> {
        self.notes_queued.fetch_add(1, Ordering::SeqCst);
        self.refresh_pending_text(&PreparedNote::from_text(path, raw))?;
        if let Some(wake) = self.wake_worker.get() {
            let _ = wake.send(());
        }
        Ok(())
    }

    /// Refresh one durable pending row, without waking the background worker.
    fn refresh_pending_text(&self, note: &PreparedNote) -> Result<(), String> {
        let database = self.database.lock().map_err(|error| error.to_string())?;
        if self.retired.load(Ordering::SeqCst) {
            return Ok(());
        }
        database
            .execute(
                "DELETE FROM pending_notes WHERE note_key = ?1 OR path = ?2",
                params![note.key, note.path],
            )
            .map_err(|error| error.to_string())?;
        // A change event does not mean the content changed: reindexing and file watchers
        // report notes whose embedding is already current. Queueing those re-embedded the
        // vault and left "waiting" counts above the note count (#129).
        let already_indexed = database
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM notes
                    WHERE note_key = ?1 AND path = ?2 AND content_hash = ?3 AND profile = ?4
                 )",
                params![note.key, note.path, note.hash, self.profile.as_str()],
                |row| row.get::<_, bool>(0),
            )
            .map_err(|error| error.to_string())?;
        if already_indexed {
            return Ok(());
        }
        database
            .execute(
                "INSERT INTO pending_notes (note_key, path, content_hash, profile)
                 VALUES (?1, ?2, ?3, ?4)",
                params![note.key, note.path, note.hash, self.profile.as_str()],
            )
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    /// Embed one queued note from its text. `Ok(false)` means inference is unavailable and
    /// the item was deliberately left in the durable queue; local storage failures remain real
    /// errors. Adds its chunking, backend and database time to `timing`.
    fn embed_pending_text(
        &self,
        note: &PreparedNote,
        timing: &mut PassTiming,
    ) -> Result<bool, String> {
        let chunking = Instant::now();
        let chunks = chunks_for(&note.meta.title, &note.body);
        let inputs: Vec<String> = chunks.iter().map(|chunk| chunk.input.clone()).collect();
        timing.chunk += chunking.elapsed();
        timing.backend_called = true;
        let embedding = Instant::now();
        let embedded = self.backend.embed(&inputs);
        timing.embed += embedding.elapsed();
        let embeddings = match embedded {
            Ok(embeddings) => embeddings,
            Err(error) => {
                if !self.embedding_outage_reported.swap(true, Ordering::SeqCst) {
                    log::info!("Semantic embedding remains queued: {error}");
                }
                return Ok(false);
            }
        };
        if embeddings.len() != chunks.len() || embeddings.iter().any(Vec::is_empty) {
            if !self.embedding_outage_reported.swap(true, Ordering::SeqCst) {
                log::warn!("Semantic embedding remains queued: backend returned an unexpected number of vectors");
            }
            return Ok(false);
        }
        let dimensions = embeddings[0].len();
        if embeddings
            .iter()
            .any(|embedding| embedding.len() != dimensions)
        {
            if !self.embedding_outage_reported.swap(true, Ordering::SeqCst) {
                log::warn!("Semantic embedding remains queued: backend returned inconsistent vector dimensions");
            }
            return Ok(false);
        }
        self.embedding_outage_reported
            .store(false, Ordering::SeqCst);
        timing.notes += 1;
        timing.chunks += embeddings.len();

        let committing = Instant::now();
        let mut database = self.database.lock().map_err(|error| error.to_string())?;
        let committed = self.commit_embeddings(&mut database, note, &chunks, &embeddings)?;
        timing.database += committing.elapsed();
        if committed {
            // The DELETE in the commit displaced the note under this key and any note at this
            // path.
            self.publish(|notes| {
                notes.retain(|key, cached| key != &note.key && cached.path != note.path);
                notes.insert(
                    note.key.clone(),
                    CachedNote {
                        path: note.path.clone(),
                        title: note.meta.title.clone(),
                        profile: self.profile.clone(),
                        category: note
                            .meta
                            .category
                            .map(|category| category.folder_name().to_string()),
                        chunks: (0_i64..).zip(embeddings).collect(),
                    },
                );
            });
        }
        drop(database);
        Ok(true)
    }

    /// Replace one note's stored vectors in a single transaction, under the database lock the
    /// caller holds. Returns `false`, writing nothing, when this index is retired or the queued
    /// revision is no longer the one that was embedded.
    fn commit_embeddings(
        &self,
        database: &mut Connection,
        note: &PreparedNote,
        chunks: &[NoteChunk],
        embeddings: &[Vec<f32>],
    ) -> Result<bool, String> {
        if self.retired.load(Ordering::SeqCst) {
            return Ok(false);
        }
        let transaction = database.transaction().map_err(|error| error.to_string())?;
        let still_current = transaction
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM pending_notes
                    WHERE note_key = ?1 AND path = ?2 AND content_hash = ?3 AND profile = ?4
                 )",
                params![note.key, note.path, note.hash, self.profile.as_str()],
                |row| row.get::<_, bool>(0),
            )
            .map_err(|error| error.to_string())?;
        if !still_current {
            return Ok(false);
        }
        transaction
            .execute(
                "DELETE FROM notes WHERE note_key = ?1 OR path = ?2",
                params![note.key, note.path],
            )
            .map_err(|error| error.to_string())?;
        transaction
            .execute(
                "INSERT INTO notes (note_key, path, title, category, content_hash, profile)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    note.key,
                    note.path,
                    note.meta.title,
                    note.meta.category.map(|category| category.folder_name()),
                    note.hash,
                    self.profile.as_str(),
                ],
            )
            .map_err(|error| error.to_string())?;
        for (ordinal, (chunk, embedding)) in chunks.iter().zip(embeddings).enumerate() {
            transaction
                .execute(
                    "INSERT INTO chunks (note_key, ordinal, text, embedding)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![note.key, ordinal as i64, chunk.snippet, encode(embedding)],
                )
                .map_err(|error| error.to_string())?;
        }
        transaction
            .execute(
                "DELETE FROM pending_notes WHERE note_key = ?1",
                params![note.key],
            )
            .map_err(|error| error.to_string())?;
        transaction.commit().map_err(|error| error.to_string())?;
        Ok(true)
    }

    pub fn note_removed(&self, path: &Path) -> Result<(), String> {
        let mut database = self.database.lock().map_err(|error| error.to_string())?;
        if self.retired.load(Ordering::SeqCst) {
            return Ok(());
        }
        let transaction = database.transaction().map_err(|error| error.to_string())?;
        let path = path.to_string_lossy();
        transaction
            .execute("DELETE FROM notes WHERE path = ?1", [path.as_ref()])
            .map_err(|error| error.to_string())?;
        transaction
            .execute("DELETE FROM pending_notes WHERE path = ?1", [path.as_ref()])
            .map_err(|error| error.to_string())?;
        transaction.commit().map_err(|error| error.to_string())?;
        self.publish(|notes| notes.retain(|_, cached| cached.path != path.as_ref()));
        drop(database);
        Ok(())
    }

    pub fn search(
        &self,
        query: &str,
        category: Option<ParaCategory>,
        limit: usize,
    ) -> Result<Vec<SearchResult>, String> {
        let scored = self.score(query_input(query), category)?;
        let results = best_per_note(&scored.database, &scored.chunks, limit)?;
        crate::perf_probe::record(serde_json::json!({
            "kind": "semantic-backend",
            "embedMs": scored.embed_ms,
            "exactScanMs": scored.scan_started.elapsed().as_secs_f64() * 1000.0,
            "lockWaitMs": scored.lock_wait_ms,
            "results": results.len(),
        }));
        Ok(results)
    }

    /// Every chunk at or above the cutoff, best first, with text for as many as fit in
    /// `max_characters`. `cost` prices a chunk as the prompt will spell it out: its title,
    /// its text, and whether it is the first read from its note. Ask reads these; a note none
    /// of whose chunks fit is reported unread.
    pub fn retrieve(
        &self,
        query: &str,
        category: Option<ParaCategory>,
        max_characters: usize,
        cost: impl Fn(&str, &str, bool) -> usize,
    ) -> Result<Retrieval, String> {
        let mut scored = self.score(query_input(query), category)?;
        scored.chunks.sort_by(|left, right| {
            right
                .score
                .total_cmp(&left.score)
                .then_with(|| left.title.cmp(&right.title))
                .then_with(|| left.ordinal.cmp(&right.ordinal))
        });
        let mut retrieval = Retrieval::default();
        let mut used = 0;
        let mut read: HashMap<&str, usize> = HashMap::new();
        for chunk in &scored.chunks {
            let text = chunk_text(&scored.database, chunk)?;
            let length = cost(&chunk.title, &text, !read.contains_key(chunk.key.as_str()));
            // Chunks are at most CHUNK_CHARACTERS long, so stopping at the first one that does
            // not fit costs little and keeps what was read a clean best-first slice.
            if used + length > max_characters {
                break;
            }
            used += length;
            *read.entry(chunk.key.as_str()).or_default() += 1;
            retrieval.chunks.push(RetrievedChunk {
                path: chunk.path.clone(),
                note_id: note_id(&chunk.key),
                title: chunk.title.clone(),
                ordinal: chunk.ordinal,
                text,
            });
        }
        let mut related: HashMap<&str, usize> = HashMap::new();
        for chunk in &scored.chunks {
            *related.entry(chunk.key.as_str()).or_default() += 1;
        }
        retrieval.partly_read = read
            .iter()
            .filter(|(key, count)| related.get(*key).is_some_and(|total| total > *count))
            .count();
        let mut listed = HashSet::new();
        for chunk in &scored.chunks {
            if listed.insert(chunk.key.as_str()) && !read.contains_key(chunk.key.as_str()) {
                retrieval.unread.push(UnreadNote {
                    path: chunk.path.clone(),
                    note_id: note_id(&chunk.key),
                    title: chunk.title.clone(),
                });
            }
        }
        retrieval.related_notes = listed.len();
        Ok(retrieval)
    }

    /// Every note scoring at least `min_score` against a just-written note (#9), best first.
    /// `exclude_id` is the written note's own id.
    ///
    /// The note is embedded the way notes are indexed, as a document, not as a search query, so
    /// a near-copy of an indexed chunk scores close to 1. Only its first chunk's worth is used,
    /// the same length every stored vector covers.
    pub fn similar(
        &self,
        title: &str,
        text: &str,
        exclude_id: &str,
        min_score: f32,
    ) -> Result<Vec<SimilarNote>, String> {
        let text: String = text.chars().take(CHUNK_CHARACTERS).collect();
        let Scored {
            database, chunks, ..
        } = self.score(document_input(title, &text), None)?;
        let exclude = format!("id:{exclude_id}");
        let chunks: Vec<ScoredChunk> = chunks
            .into_iter()
            .filter(|chunk| chunk.key != exclude && chunk.score >= min_score)
            .collect();
        best_per_note(&database, &chunks, usize::MAX)?
            .into_iter()
            .map(|found| {
                let indexed_revision = database
                    .query_row(
                        "SELECT content_hash FROM notes WHERE path = ?1 AND profile = ?2",
                        params![found.path, self.profile.as_str()],
                        |row| row.get(0),
                    )
                    .map_err(|error| error.to_string())?;
                Ok(SimilarNote {
                    found,
                    indexed_revision,
                })
            })
            .collect()
    }

    /// Where the index has the note whose frontmatter id is `id`: its queued path first, the
    /// newer one when a move is not embedded yet, then its indexed path. Empty when the index
    /// holds no such note (#216).
    pub fn paths_of_note(&self, id: &str) -> Result<Vec<String>, String> {
        let key = format!("id:{id}");
        let database = self.database.lock().map_err(|error| error.to_string())?;
        let mut statement = database
            .prepare(
                "SELECT path, 0 FROM pending_notes WHERE note_key = ?1
                 UNION ALL
                 SELECT path, 1 FROM notes WHERE note_key = ?1
                 ORDER BY 2",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([key], |row| row.get::<_, String>(0))
            .map_err(|error| error.to_string())?;
        let mut paths = rows
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?;
        paths.dedup();
        Ok(paths)
    }

    /// Scores every chunk at or above the cutoff, in note-then-ordinal order, and keeps the
    /// database locked so the caller can read the winners' text from the same snapshot.
    fn score(&self, input: String, category: Option<ParaCategory>) -> Result<Scored<'_>, String> {
        let embed_started = Instant::now();
        let mut query_embeddings = self.backend.embed(&[input])?;
        let embed_ms = embed_started.elapsed().as_secs_f64() * 1000.0;
        // Everything after the embedding counts as the scan, waits included, so a slow load or
        // a held lock shows up in exactScanMs instead of being hidden (#159).
        let scan_started = Instant::now();
        let query_embedding = query_embeddings
            .pop()
            .filter(|embedding| !embedding.is_empty())
            .ok_or("The embedding backend returned no query vector")?;
        let deadline = Instant::now() + CACHE_READY_DEADLINE;
        loop {
            self.wait_for_cache(deadline)?;
            self.search_event("waited");
            let lock_started = Instant::now();
            let database = self.database.lock().map_err(|error| error.to_string())?;
            let lock_wait_ms = lock_started.elapsed().as_secs_f64() * 1000.0;
            // A newer index replaced this one while the query was embedding. Its cache is frozen
            // while the shared database moves on, so it must not rank or hydrate (#159).
            if self.retired.load(Ordering::SeqCst) {
                return Err(
                    "Semantic search restarted with new settings. Search again.".to_string()
                );
            }
            let mut state = self.cache.state.lock().map_err(|error| error.to_string())?;
            if matches!(*state, CacheState::NotLoaded) {
                *state = loaded_state(load_vectors(&database));
            }
            let chunks = match &*state {
                CacheState::Ready(notes) => self.score_cached(notes, &query_embedding, category),
                // A background load began after the wait above: wait for it, never scan SQLite
                // meanwhile.
                CacheState::Loading => {
                    self.search_event("saw-loading");
                    continue;
                }
                CacheState::NotLoaded | CacheState::Failed => {
                    drop(state);
                    self.score_sql(&database, &query_embedding, category)?
                }
            };
            return Ok(Scored {
                database,
                chunks,
                embed_ms,
                lock_wait_ms,
                scan_started,
            });
        }
    }

    /// Scores from the vector cache, without reading any blob (#159).
    fn score_cached(
        &self,
        notes: &HashMap<String, CachedNote>,
        query_embedding: &[f32],
        category: Option<ParaCategory>,
    ) -> Vec<ScoredChunk> {
        let category_name = category.map(|value| value.folder_name());
        let mut scored = Vec::new();
        for (key, note) in notes {
            if note.profile != self.profile
                || category_name.is_some_and(|wanted| note.category.as_deref() != Some(wanted))
            {
                continue;
            }
            for (ordinal, embedding) in &note.chunks {
                let Some(score) = cosine_similarity(query_embedding, embedding) else {
                    continue;
                };
                if score >= MIN_SEMANTIC_SCORE {
                    scored.push(ScoredChunk {
                        key: key.clone(),
                        path: note.path.clone(),
                        title: note.title.clone(),
                        ordinal: *ordinal,
                        score,
                    });
                }
            }
        }
        scored
    }

    /// The scan used when the cache could not load: every chunk row, read from SQLite.
    fn score_sql(
        &self,
        database: &Connection,
        query_embedding: &[f32],
        category: Option<ParaCategory>,
    ) -> Result<Vec<ScoredChunk>, String> {
        #[cfg(test)]
        self.sql_scans.fetch_add(1, Ordering::SeqCst);
        let mut statement = database
            .prepare(
                "SELECT n.note_key, n.path, n.title, c.ordinal, c.embedding
                 FROM notes n JOIN chunks c ON c.note_key = n.note_key
                 WHERE n.profile = ?1 AND (?2 IS NULL OR n.category = ?2)
                 ORDER BY n.note_key, c.ordinal",
            )
            .map_err(|error| error.to_string())?;
        let category_name = category.map(|value| value.folder_name());
        let rows = statement
            .query_map(params![self.profile.as_str(), category_name], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, Vec<u8>>(4)?,
                ))
            })
            .map_err(|error| error.to_string())?;
        let mut scored = Vec::new();
        for row in rows {
            let (key, path, title, ordinal, bytes) = row.map_err(|error| error.to_string())?;
            let embedding = decode(&bytes)?;
            let Some(score) = cosine_similarity(query_embedding, &embedding) else {
                continue;
            };
            if score >= MIN_SEMANTIC_SCORE {
                scored.push(ScoredChunk {
                    key,
                    path,
                    title,
                    ordinal,
                    score,
                });
            }
        }
        Ok(scored)
    }
    #[cfg(test)]
    fn search_event(&self, event: &'static str) {
        if let Some(events) = self.search_events.lock().unwrap().as_ref() {
            let _ = events.send(event);
        }
    }

    #[cfg(not(test))]
    fn search_event(&self, _event: &'static str) {}

    /// Applies a committed change to the cache. Callers still hold the database mutex.
    fn publish(&self, change: impl FnOnce(&mut HashMap<String, CachedNote>)) {
        if let Ok(mut state) = self.cache.state.lock() {
            if let CacheState::Ready(notes) = &mut *state {
                change(notes);
            }
        }
    }

    /// Waits, outside the database mutex, while a background load runs.
    fn wait_for_cache(&self, deadline: Instant) -> Result<(), String> {
        let mut state = self.cache.state.lock().map_err(|error| error.to_string())?;
        while matches!(*state, CacheState::Loading) {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(
                    "Semantic search is still loading its index. Try again in a moment."
                        .to_string(),
                );
            };
            state = self
                .cache
                .ready
                .wait_timeout(state, remaining)
                .map_err(|error| error.to_string())?
                .0;
        }
        Ok(())
    }

    /// Starts loading the cache off the calling thread. A search that arrives meanwhile waits.
    fn start_cache_load(self: &Arc<Self>) {
        {
            let Ok(mut state) = self.cache.state.lock() else {
                return;
            };
            if !matches!(*state, CacheState::NotLoaded) {
                return;
            }
            *state = CacheState::Loading;
        }
        let index = Arc::downgrade(self);
        let spawned = std::thread::Builder::new()
            .name("semantic-cache".to_string())
            .spawn(move || {
                if let Some(index) = index.upgrade() {
                    index.load_cache_now();
                }
            });
        if let Err(error) = spawned {
            log::warn!(
                "Semantic search uses the slower scan: its cache could not start loading: {error}"
            );
            self.finish_loading(CacheState::Failed);
        }
    }

    fn load_cache_now(&self) {
        // Whatever happens below, waiters must not sleep out their deadline on a dead load.
        struct WakeOnExit<'a>(&'a SemanticIndex);
        impl Drop for WakeOnExit<'_> {
            fn drop(&mut self) {
                self.0.finish_loading(CacheState::Failed);
            }
        }
        let _wake = WakeOnExit(self);
        let Ok(database) = self.database.lock() else {
            return;
        };
        // Published while the database mutex is still held, so no write lands between the
        // snapshot and the cache it becomes.
        let next = loaded_state(load_vectors(&database));
        self.finish_loading(next);
        drop(database);
    }

    /// Ends a load: sets `next` unless another outcome already landed, and wakes every waiter.
    fn finish_loading(&self, next: CacheState) {
        if let Ok(mut state) = self.cache.state.lock() {
            if matches!(*state, CacheState::Loading) {
                *state = next;
            }
        }
        self.cache.ready.notify_all();
    }

    /// Stops this index writing, because a newer index on the same database replaces it.
    /// Taking the database mutex first lets a write already in progress finish.
    pub fn is_retired(&self) -> bool {
        self.retired.load(Ordering::SeqCst)
    }

    pub fn retire(&self) {
        let _database = self.database.lock();
        self.retired.store(true, Ordering::SeqCst);
    }

    /// Puts `next` in the app's slot and starts it. Whatever it displaces is retired first,
    /// whichever database it uses: after a switch away and back, the old instance of the same
    /// vault could otherwise still commit behind the new one's cache snapshot (#159).
    pub fn replace_in(slot: &mut Option<Arc<SemanticIndex>>, next: Arc<SemanticIndex>) {
        if let Some(old) = slot.take() {
            old.retire();
        }
        *slot = Some(next.clone());
        next.start_background();
    }

    pub fn rebuild_from_notes(&self, vault: &Path) -> Result<(), String> {
        let filling = self.begin_fill(vault);
        let paths = note_paths(vault);
        {
            let mut database = self.database.lock().map_err(|error| error.to_string())?;
            if self.retired.load(Ordering::SeqCst) {
                return Ok(());
            }
            let transaction = database.transaction().map_err(|error| error.to_string())?;
            transaction
                .execute("DELETE FROM notes", [])
                .map_err(|error| error.to_string())?;
            transaction
                .execute("DELETE FROM pending_notes", [])
                .map_err(|error| error.to_string())?;
            transaction.commit().map_err(|error| error.to_string())?;
            // Ready and empty: the embeddings that follow refill it, so nothing reloads.
            self.publish(HashMap::clear);
        }
        let mut unreadable = 0;
        for path in paths {
            match std::fs::read_to_string(&path) {
                Ok(raw) => self.queue_text(&path, &raw)?,
                Err(_) => unreadable += 1,
            }
        }
        if unreadable > 0 {
            log::warn!("Semantic rebuild skipped unreadable notes: {unreadable}");
        }
        filling.finish();
        Ok(())
    }

    pub fn reconcile_from_notes(&self, vault: &Path) -> Result<(), String> {
        // Before the walk: an empty queue proves nothing until the reconcile has queued what
        // changed.
        let filling = self.begin_fill(vault);
        // Collected before any per-note work: a lazy walk keeps its directory handles open
        // for the whole pass, and on Windows an open handle under a folder stops a restore
        // from moving that folder (#144).
        self.reconcile_paths(&note_paths(vault))?;
        filling.finish();
        Ok(())
    }

    fn reconcile_paths(&self, paths: &[std::path::PathBuf]) -> Result<(), String> {
        let recorded: HashMap<String, (String, String)> = {
            let database = self.database.lock().map_err(|error| error.to_string())?;
            let mut statement = database
                .prepare(
                    "SELECT path, content_hash, profile FROM notes
                     UNION ALL
                     SELECT path, content_hash, profile FROM pending_notes",
                )
                .map_err(|error| error.to_string())?;
            let rows = statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })
                .map_err(|error| error.to_string())?;
            let mut recorded = HashMap::new();
            for row in rows {
                let (path, hash, profile) = row.map_err(|error| error.to_string())?;
                recorded.insert(path, (hash, profile));
            }
            recorded
        };

        let mut seen = std::collections::HashSet::new();
        let mut unreadable = 0;
        for path in paths {
            let path_text = path.to_string_lossy().to_string();
            let raw = match std::fs::read_to_string(path) {
                Ok(raw) => raw,
                // Moved away since the walk (a restore in progress), locked, or not UTF-8: keep
                // what the index has for it, since a restore that rolls back puts it back, and
                // let the rest of the pass run. A later reconcile drops a note that is really
                // gone; one that stays unreadable keeps its old entry until it can be read.
                Err(_) => {
                    unreadable += 1;
                    seen.insert(path_text);
                    continue;
                }
            };
            let current = content_hash(&raw);
            seen.insert(path_text.clone());
            if recorded.get(&path_text) != Some(&(current, self.profile.clone())) {
                // Reuse the text read above; a second read fails if the note vanished between.
                self.queue_text(path, &raw)?;
            }
        }
        for path in recorded.keys().filter(|path| !seen.contains(*path)) {
            self.note_removed(Path::new(path))?;
        }
        if unreadable > 0 {
            log::warn!("Semantic reconcile skipped unreadable notes: {unreadable}");
        }
        Ok(())
    }

    pub fn status(&self) -> Result<SemanticStatus, String> {
        // Copied out before the database lock, so the two locks are never held together.
        let last_pass = self
            .last_pass
            .lock()
            .map_err(|error| error.to_string())?
            .clone();
        let database = self.database.lock().map_err(|error| error.to_string())?;
        let indexed_notes = database
            .query_row("SELECT COUNT(*) FROM notes", [], read_count)
            .map_err(|error| error.to_string())?;
        let queued_notes = database
            .query_row("SELECT COUNT(*) FROM pending_notes", [], read_count)
            .map_err(|error| error.to_string())?;
        Ok(SemanticStatus {
            indexed_notes,
            queued_notes,
            model: "embeddinggemma".to_string(),
            last_pass,
        })
    }

    /// One pass over the durable queue. A pass that reaches the backend is measured and
    /// recorded when it returns `Ok`; an `Err` records nothing. A pass that leaves only
    /// unreadable notes queued, after this pass or an earlier one embedded notes, then calls the
    /// caught-up hook (#216).
    fn retry_pending(&self) -> Result<RetryOutcome, String> {
        let started = Instant::now();
        let mut timing = PassTiming::default();
        let outage_already_reported = self.embedding_outage_reported.load(Ordering::SeqCst);
        // Before the queue is read: a fill during the pass can change what is queued behind it.
        let quiet_since = self.fills_quiet();
        let paths = {
            let database = self.database.lock().map_err(|error| error.to_string())?;
            let mut statement = database
                .prepare("SELECT path FROM pending_notes ORDER BY rowid")
                .map_err(|error| error.to_string())?;
            let rows = statement
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|error| error.to_string())?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string())?
        };
        let mut unreadable = 0;
        for path in paths {
            let path = std::path::PathBuf::from(path);
            // One read serves both steps, so a note removed mid-retry is caught here instead of
            // failing a later read (#144).
            let reading = Instant::now();
            let read = std::fs::read_to_string(&path);
            timing.read += reading.elapsed();
            let raw = match read {
                Ok(raw) => raw,
                // Gone, or no longer a file: dropped from the queue and the index. If it comes
                // back (a restore that rolled back), the next reconcile queues it again.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound || !path.is_file() => {
                    self.note_removed(&path)?;
                    continue;
                }
                // Still a file but unreadable: it stays queued for the next retry instead of
                // holding up every note queued behind it.
                Err(_) => {
                    unreadable += 1;
                    continue;
                }
            };
            let chunking = Instant::now();
            let note = PreparedNote::from_text(&path, &raw);
            timing.chunk += chunking.elapsed();
            let refreshing = Instant::now();
            self.refresh_pending_text(&note)?;
            timing.database += refreshing.elapsed();
            if !self.embed_pending_text(&note, &mut timing)? {
                self.record_pass(timing, started.elapsed(), true, outage_already_reported);
                return Ok(RetryOutcome::BackendUnavailable);
            }
        }
        // The worker retries every 20 s; the count is reported when it changes, not on every
        // tick.
        if self
            .last_reported_unreadable
            .swap(unreadable, Ordering::SeqCst)
            != unreadable
            && unreadable > 0
        {
            log::warn!("Semantic retry left unreadable notes queued: {unreadable}");
        }
        if timing.notes > 0 {
            self.caught_up_owed.store(true, Ordering::SeqCst);
        }
        self.record_pass(timing, started.elapsed(), false, outage_already_reported);
        // The backend answered. A pass embeds only the queue it started with, so notes queued
        // since, by a save or a rebuild, keep the hook owed to the pass that embeds them. A pass
        // that stopped returned above.
        self.run_caught_up_hook_if_due(quiet_since);
        Ok(RetryOutcome::QueueProcessed)
    }

    /// Runs the caught-up hook when it is owed, the queue holds nothing that could still be
    /// embedded, and no rebuild or reconcile is still filling it: notes saved without the
    /// backend are indexed (#216). A retired index's commits were refused, so its queue says
    /// nothing about the index that replaced it. `quiet_since` is [`Self::fills_quiet`] from
    /// before the caller read the queue: a fill since then can have changed it, so the hook
    /// stays owed to a later pass.
    fn run_caught_up_hook_if_due(&self, quiet_since: Option<usize>) {
        let Some(since) = quiet_since else {
            return;
        };
        if !self.retired.load(Ordering::SeqCst)
            && self.fills_quiet() == Some(since)
            && self.only_unreadable_queued()
            && self.caught_up_owed.swap(false, Ordering::SeqCst)
        {
            self.caught_up_at.store(since, Ordering::SeqCst);
            if let Some(hook) = self.caught_up_hook.get() {
                hook();
            }
        }
    }

    /// Every started index is reconciled once; until then the queue can be missing notes.
    /// Owed once, however often the index is started before that reconcile ends.
    fn owe_first_fill(&self) {
        if !self.first_fill_owed.swap(true, Ordering::SeqCst) {
            self.fills_running.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn begin_fill<'a>(&'a self, vault: &'a Path) -> Filling<'a> {
        self.fills_running.fetch_add(1, Ordering::SeqCst);
        Filling {
            index: self,
            vault,
            started: self.fills_started.fetch_add(1, Ordering::SeqCst) + 1,
            finished: false,
        }
    }

    /// Reconciles again after a rebuild or reconcile that stopped part way or overlapped another,
    /// until one completes alone. The worker calls it before a pass, once an interval at most.
    /// False when no fill had stopped.
    fn retry_failed_fill(&self) -> bool {
        let failed = self
            .failed_fill
            .lock()
            .ok()
            .and_then(|failed| failed.clone());
        let Some((vault, _)) = failed else {
            return false;
        };
        if let Err(error) = self.reconcile_from_notes(&vault) {
            log::error!("Could not reconcile the semantic index again: {error}");
        }
        true
    }

    /// A mark while no rebuild or reconcile has started since the caught-up hook last ran and
    /// nothing queued could be embedded, so the index it found caught up still stands; `None`
    /// otherwise (#216). The hook's rerun runs later, on another thread, behind other checks, so
    /// it takes the mark before each check and requires the same one after: a later hook gives a
    /// new mark, which hides no fill from it, and a note queued meanwhile changes it. Always
    /// `None` once retired: notes saved since queue through the replacement, uncounted here.
    pub(crate) fn caught_up_mark(&self) -> Option<(usize, usize)> {
        let queued = self.notes_queued.load(Ordering::SeqCst);
        self.fills_quiet()
            .filter(|started| *started == self.caught_up_at.load(Ordering::SeqCst))
            .filter(|_| self.only_unreadable_queued())
            .filter(|_| !self.retired.load(Ordering::SeqCst))
            .map(|started| (started, queued))
    }

    /// The rebuilds and reconciles started so far, while none is running and none stopped part
    /// way; `None` otherwise.
    fn fills_quiet(&self) -> Option<usize> {
        // Started before running: `begin_fill` counts them the other way round, so a fill that
        // starts meanwhile shows in one or the other.
        let started = self.fills_started.load(Ordering::SeqCst);
        let failed = self
            .failed_fill
            .lock()
            .map_or(true, |failed| failed.is_some());
        (self.fills_running.load(Ordering::SeqCst) == 0 && !failed).then_some(started)
    }

    /// Owes the caught-up hook again, to the next pass or fill that leaves the queue through.
    pub(crate) fn owe_caught_up(&self) {
        self.caught_up_owed.store(true, Ordering::SeqCst);
    }

    /// Every note still queued is a file that cannot be read now, so nothing queued could be
    /// embedded. Read again rather than counted: a note queued in place of an unreadable one,
    /// or one that has become readable, leaves the count the same. False when the queue cannot
    /// be read.
    fn only_unreadable_queued(&self) -> bool {
        let paths = self.database.lock().ok().and_then(|database| {
            let mut statement = database.prepare("SELECT path FROM pending_notes").ok()?;
            let rows = statement
                .query_map([], |row| row.get::<_, String>(0))
                .ok()?;
            rows.collect::<Result<Vec<_>, _>>().ok()
        });
        paths.is_some_and(|paths| {
            paths.iter().all(|path| {
                let path = Path::new(path);
                path.is_file() && std::fs::read_to_string(path).is_err()
            })
        })
    }

    /// Logs a finished pass and keeps it as the last one, unless it never reached the backend:
    /// then the earlier record stays. Counts and times only, never a path or note text.
    fn record_pass(
        &self,
        timing: PassTiming,
        total: Duration,
        stopped: bool,
        outage_already_reported: bool,
    ) {
        let Some(pass) = timing.finish(total, stopped) else {
            return;
        };
        if worth_logging(&pass, outage_already_reported) {
            log::info!(
                "Semantic indexing pass: notes={} chunks={} total_ms={} read_ms={} chunk_ms={} \
                 embed_ms={} database_ms={} stopped={}",
                pass.notes,
                pass.chunks,
                pass.total_ms,
                pass.read_ms,
                pass.chunk_ms,
                pass.embed_ms,
                pass.database_ms,
                pass.stopped,
            );
        }
        if let Ok(mut last_pass) = self.last_pass.lock() {
            *last_pass = Some(pass);
        }
    }

    /// Calls `hook` after a pass, or the end of the last rebuild or reconcile, that leaves only
    /// unreadable notes queued, while the hook is owed: notes have been embedded since it last
    /// ran, or a rerun it started stopped short and owes it again. A pass counts only if no
    /// rebuild or reconcile filled the queue since it began. Then the embedding backend is back,
    /// and the notes saved while it was away are indexed (#216).
    /// It runs on the worker's thread, or on the one whose rebuild or reconcile ended, so slow
    /// work belongs elsewhere. Set it before the worker starts; only the first hook set is kept.
    pub fn on_caught_up(&self, hook: impl Fn() + Send + Sync + 'static) {
        let _ = self.caught_up_hook.set(Box::new(hook));
    }

    pub fn start_background(self: &Arc<Self>) {
        self.owe_first_fill();
        self.start_cache_load();
        self.start_background_with_interval(Duration::from_secs(20));
    }

    fn start_background_with_interval(self: &Arc<Self>, interval: Duration) {
        self.start_background_worker(interval, || {});
    }

    fn start_background_worker(
        self: &Arc<Self>,
        interval: Duration,
        mut offline_interval_elapsed: impl FnMut() + Send + 'static,
    ) {
        let (sender, receiver) = mpsc::channel();
        if self.wake_worker.set(sender).is_err() {
            return;
        }
        let index = Arc::downgrade(self);
        std::thread::spawn(move || {
            let mut offline_until: Option<std::time::Instant> = None;
            let mut fill_retried: Option<std::time::Instant> = None;
            loop {
                if let Some(deadline) = offline_until {
                    // Notes are already durable. Coalesce every wake received during an
                    // outage so reconciliation cannot turn a large vault into a retry burst.
                    while let Some(remaining) =
                        deadline.checked_duration_since(std::time::Instant::now())
                    {
                        match receiver.recv_timeout(remaining) {
                            Ok(()) => continue,
                            Err(mpsc::RecvTimeoutError::Timeout) => break,
                            Err(mpsc::RecvTimeoutError::Disconnected) => return,
                        }
                    }
                    if std::time::Instant::now() >= deadline {
                        offline_interval_elapsed();
                    }
                } else {
                    match receiver.recv_timeout(interval) {
                        Ok(()) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    }
                }
                let Some(index) = index.upgrade() else {
                    break;
                };
                if index.retired.load(Ordering::SeqCst) {
                    break;
                }
                // Every note a failed fill queued also woke the worker, and each retry walks the
                // whole vault.
                if fill_retried.is_none_or(|at| at.elapsed() >= interval)
                    && index.retry_failed_fill()
                {
                    fill_retried = Some(std::time::Instant::now());
                }
                match index.retry_pending() {
                    Ok(RetryOutcome::QueueProcessed) => offline_until = None,
                    Ok(RetryOutcome::BackendUnavailable) => {
                        offline_until = Some(std::time::Instant::now() + interval)
                    }
                    Err(error) => {
                        offline_until = None;
                        log::warn!("Could not process the semantic embedding queue: {error}");
                    }
                }
            }
        });
    }
}

/// One chunk at or above the cutoff, before its text is read.
struct ScoredChunk {
    key: String,
    path: String,
    title: String,
    ordinal: i64,
    score: f32,
}

struct Scored<'a> {
    database: std::sync::MutexGuard<'a, Connection>,
    chunks: Vec<ScoredChunk>,
    embed_ms: f64,
    lock_wait_ms: f64,
    scan_started: Instant,
}

/// The best chunk of each note, best notes first. The first chunk wins a tie, as both scans
/// list a note's chunks in ordinal order.
fn best_per_note(
    database: &Connection,
    chunks: &[ScoredChunk],
    limit: usize,
) -> Result<Vec<SearchResult>, String> {
    let mut best: HashMap<&str, &ScoredChunk> = HashMap::new();
    for chunk in chunks {
        match best.get(chunk.key.as_str()) {
            Some(current) if current.score >= chunk.score => {}
            _ => {
                best.insert(chunk.key.as_str(), chunk);
            }
        }
    }
    let mut ranked: Vec<&ScoredChunk> = best.into_values().collect();
    ranked.sort_by(|left, right| {
        right
            .score
            .total_cmp(&left.score)
            .then_with(|| left.title.cmp(&right.title))
    });
    ranked.truncate(limit);
    ranked
        .into_iter()
        .map(|chunk| {
            Ok(SearchResult {
                path: chunk.path.clone(),
                title: chunk.title.clone(),
                snippet: chunk_text(database, chunk)?,
                score: chunk.score,
            })
        })
        .collect()
}

/// The frontmatter id inside a note key, which is `id:<id>` for notes that have one.
fn note_id(key: &str) -> Option<String> {
    key.strip_prefix("id:").map(str::to_string)
}

fn chunk_text(database: &Connection, chunk: &ScoredChunk) -> Result<String, String> {
    database
        .prepare_cached("SELECT text FROM chunks WHERE note_key = ?1 AND ordinal = ?2")
        .and_then(|mut statement| {
            statement.query_row(params![chunk.key, chunk.ordinal], |row| row.get(0))
        })
        .map_err(|error| error.to_string())
}

/// One note [`SemanticIndex::similar`] found.
#[derive(Debug)]
pub struct SimilarNote {
    pub found: SearchResult,
    /// The note's revision when it was indexed. A different revision on disk means the passage
    /// in `found` may be out of date.
    pub indexed_revision: String,
}

/// What Ask reads for one question.
#[derive(Debug, Default)]
pub struct Retrieval {
    /// Best first.
    pub chunks: Vec<RetrievedChunk>,
    /// Notes with a chunk at or above the cutoff, read or not.
    pub related_notes: usize,
    /// Related notes none of whose chunks fit the budget, best first.
    pub unread: Vec<UnreadNote>,
    /// Read notes with at least one related chunk that did not fit.
    pub partly_read: usize,
}

#[derive(Debug)]
pub struct RetrievedChunk {
    pub path: String,
    /// The note's frontmatter id, when it has one, so a citation can tell its note from a
    /// later note at the same path.
    pub note_id: Option<String>,
    pub title: String,
    pub ordinal: i64,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct UnreadNote {
    pub path: String,
    pub note_id: Option<String>,
    pub title: String,
}

/// Every indexed chunk's vector, decoded, grouped by note in ordinal order.
fn load_vectors(database: &Connection) -> Result<HashMap<String, CachedNote>, String> {
    let mut statement = database
        .prepare(
            "SELECT n.note_key, n.path, n.profile, n.category, c.ordinal, c.embedding, n.title
             FROM notes n JOIN chunks c ON c.note_key = n.note_key
             ORDER BY n.note_key, c.ordinal",
        )
        .map_err(|error| error.to_string())?;
    let mut rows = statement.query([]).map_err(|error| error.to_string())?;
    let mut notes: HashMap<String, CachedNote> = HashMap::new();
    while let Some(row) = rows.next().map_err(|error| error.to_string())? {
        let key: String = row.get(0).map_err(|error| error.to_string())?;
        let ordinal: i64 = row.get(4).map_err(|error| error.to_string())?;
        let bytes: Vec<u8> = row.get(5).map_err(|error| error.to_string())?;
        let embedding = decode(&bytes)?;
        if let Some(note) = notes.get_mut(&key) {
            note.chunks.push((ordinal, embedding));
            continue;
        }
        let note = CachedNote {
            path: row.get(1).map_err(|error| error.to_string())?,
            title: row.get(6).map_err(|error| error.to_string())?,
            profile: row.get(2).map_err(|error| error.to_string())?,
            category: row.get(3).map_err(|error| error.to_string())?,
            chunks: vec![(ordinal, embedding)],
        };
        notes.insert(key, note);
    }
    Ok(notes)
}

fn loaded_state(loaded: Result<HashMap<String, CachedNote>, String>) -> CacheState {
    match loaded {
        Ok(notes) => CacheState::Ready(notes),
        Err(error) => {
            log::warn!("Semantic search uses the slower scan: its cache could not load: {error}");
            CacheState::Failed
        }
    }
}

struct NoteChunk {
    input: String,
    snippet: String,
}

fn chunks_for(title: &str, body: &str) -> Vec<NoteChunk> {
    let characters: Vec<char> = body.chars().collect();
    if characters.is_empty() {
        return vec![NoteChunk {
            input: document_input(title, ""),
            snippet: String::new(),
        }];
    }
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < characters.len() {
        let end = (start + CHUNK_CHARACTERS).min(characters.len());
        let snippet: String = characters[start..end].iter().collect();
        chunks.push(NoteChunk {
            input: document_input(title, &snippet),
            snippet,
        });
        if end == characters.len() {
            break;
        }
        start = end - CHUNK_OVERLAP;
    }
    chunks
}

/// Every note the semantic index covers, collected eagerly so no directory handle outlives
/// the walk.
fn note_paths(vault: &Path) -> Vec<std::path::PathBuf> {
    WalkDir::new(vault)
        .into_iter()
        .filter_entry(|entry| !crate::search::is_ignored_by_index(entry.path(), vault))
        .filter_map(Result::ok)
        .filter(|entry| {
            entry.file_type().is_file()
                && entry.path().extension().and_then(|value| value.to_str()) == Some("md")
        })
        .map(|entry| entry.into_path())
        .collect()
}

/// The revision text stored as each note's `content_hash`. `reconcile_paths` requeues every note
/// whose stored text differs, so this stays the text earlier builds wrote: the vault's one
/// SHA-256 revision text, shared with the save and Trash guards.
fn content_hash(raw: &str) -> String {
    crate::vault::operations::content_sha256(raw.as_bytes())
}

fn encode(embedding: &[f32]) -> Vec<u8> {
    embedding
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

fn decode(bytes: &[u8]) -> Result<Vec<f32>, String> {
    if !bytes.len().is_multiple_of(std::mem::size_of::<f32>()) {
        return Err("Stored embedding is corrupt".to_string());
    }
    Ok((0..bytes.len())
        .step_by(std::mem::size_of::<f32>())
        .map(|start| {
            f32::from_le_bytes([
                bytes[start],
                bytes[start + 1],
                bytes[start + 2],
                bytes[start + 3],
            ])
        })
        .collect())
}

fn cosine_similarity(left: &[f32], right: &[f32]) -> Option<f32> {
    if left.is_empty() || left.len() != right.len() {
        return None;
    }
    let dot: f32 = left.iter().zip(right).map(|(a, b)| a * b).sum();
    let left_norm: f32 = left.iter().map(|value| value * value).sum::<f32>().sqrt();
    let right_norm: f32 = right.iter().map(|value| value * value).sum::<f32>().sqrt();
    (left_norm > 0.0 && right_norm > 0.0).then_some(dot / (left_norm * right_norm))
}

#[cfg(test)]
mod tests {
    #[test]
    fn opening_and_replacing_the_index_inside_async_code_does_not_panic() {
        // `open_vault` is an async command, and it builds the index. A blocking HTTP client
        // must never be built on the async runtime: reqwest's debug builds panic there, which
        // left every `tauri dev` launch on a permanent spinner (#64). Dropping one there — a
        // vault switch replacing the old index — has to stay safe too.
        let vault = std::env::temp_dir().join(format!("semantic-async-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&vault).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let first = SemanticIndex::open(&vault, "http://127.0.0.1:9", None).unwrap();
            let replacement = SemanticIndex::open(&vault, "http://127.0.0.1:9", None).unwrap();
            drop(first);
            drop(replacement);
        });
    }

    use super::{
        CacheState, EmbeddingBackend, OllamaEmbeddingBackend, PassTiming, PreparedNote,
        SemanticIndex, UnreadNote, CHUNK_CHARACTERS,
    };
    use crate::similar_notes::{check_now, rerun_deferred_checks, DeferredChecks, SimilarityCheck};
    use crate::state::AppState;
    use crate::types::{AppConfig, SearchResult};
    use crate::vault::para::ParaCategory;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc::{self, Sender};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    struct MeaningBackend;

    struct UnavailableBackend;

    #[derive(Debug, PartialEq)]
    enum OfflineWorkerEvent {
        BackendCallStarted,
        RetryIntervalElapsed,
    }

    struct ObservedUnavailableBackend {
        events: std::sync::mpsc::Sender<OfflineWorkerEvent>,
        release_first_call: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }

    struct RecoveringBackend {
        available: Arc<AtomicBool>,
    }

    /// Embeds like `RecoveringBackend`, and runs `during_embed` once, inside the next call: a
    /// note saved while a pass is embedding.
    struct MidPassBackend {
        available: AtomicBool,
        during_embed: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    struct ObservedRecoveringBackend {
        available: Arc<AtomicBool>,
        first_call: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    }

    struct CountingBackend {
        calls: Arc<AtomicUsize>,
    }

    struct FixedSizeBackend {
        dimensions: usize,
    }

    struct ThresholdBackend;

    impl EmbeddingBackend for MeaningBackend {
        fn embed(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>, String> {
            Ok(inputs
                .iter()
                .map(|input| {
                    if input.contains("coffee") || input.contains("mornings") {
                        vec![1.0, 0.0]
                    } else {
                        vec![0.0, 1.0]
                    }
                })
                .collect())
        }
    }

    impl EmbeddingBackend for UnavailableBackend {
        fn embed(&self, _inputs: &[String]) -> Result<Vec<Vec<f32>>, String> {
            Err("desktop is asleep".to_string())
        }
    }

    impl EmbeddingBackend for ObservedUnavailableBackend {
        fn embed(&self, _inputs: &[String]) -> Result<Vec<Vec<f32>>, String> {
            let _ = self.events.send(OfflineWorkerEvent::BackendCallStarted);
            if let Some(release) = self.release_first_call.lock().unwrap().take() {
                release
                    .recv()
                    .expect("the test should release the first backend call");
            }
            Err("desktop is asleep".to_string())
        }
    }

    impl EmbeddingBackend for RecoveringBackend {
        fn embed(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>, String> {
            if !self.available.load(Ordering::SeqCst) {
                return Err("desktop is asleep".to_string());
            }
            MeaningBackend.embed(inputs)
        }
    }

    impl EmbeddingBackend for MidPassBackend {
        fn embed(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>, String> {
            if !self.available.load(Ordering::SeqCst) {
                return Err("desktop is asleep".to_string());
            }
            // Taken out first, so an embed it makes does not wait on this lock.
            let during_embed = self.during_embed.lock().unwrap().take();
            if let Some(during_embed) = during_embed {
                during_embed();
            }
            MeaningBackend.embed(inputs)
        }
    }

    impl EmbeddingBackend for ObservedRecoveringBackend {
        fn embed(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>, String> {
            if !self.available.load(Ordering::SeqCst) {
                if let Some(first_call) = self.first_call.lock().unwrap().take() {
                    let _ = first_call.send(());
                }
                return Err("desktop is asleep".to_string());
            }
            MeaningBackend.embed(inputs)
        }
    }

    impl EmbeddingBackend for CountingBackend {
        fn embed(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            MeaningBackend.embed(inputs)
        }
    }

    impl EmbeddingBackend for FixedSizeBackend {
        fn embed(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>, String> {
            Ok(inputs
                .iter()
                .map(|_| {
                    let mut embedding = vec![0.0; self.dimensions];
                    embedding[0] = 1.0;
                    embedding
                })
                .collect())
        }
    }

    impl EmbeddingBackend for ThresholdBackend {
        fn embed(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>, String> {
            Ok(inputs
                .iter()
                .map(|input| {
                    if input.contains("target") {
                        vec![1.0, 0.0]
                    } else if input.contains("moderate") {
                        // cosine 0.30 with the query: a weak but real chunks-v2 match
                        vec![0.3, 0.9539392]
                    } else if input.contains("weak") {
                        // cosine 0.19: the best score a query with no matching note reached
                        vec![0.19, 0.9817841]
                    } else {
                        vec![0.0, 1.0]
                    }
                })
                .collect())
        }
    }

    fn scratch(label: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("semantic-search-{label}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_note(path: &Path, id: &str, title: &str, category: &str, body: &str) {
        // Quoted, so a title holding `: ` stays a title (a JSON string is valid YAML).
        let title = serde_json::to_string(title).unwrap();
        let raw = format!(
            "---\nid: {id}\ntitle: {title}\ntags: []\npinned: false\ncreated: 2026-09-10T00:00:00Z\nmodified: 2026-09-10T00:00:00Z\ncategory: {category}\n---\n\n{body}\n"
        );
        std::fs::write(path, raw).unwrap();
    }

    // Windows cannot remove a directory while SQLite still has an open handle.
    // Keep cleanup explicit in tests so the suite behaves consistently across platforms.
    fn cleanup(root: std::path::PathBuf) {
        for attempt in 0..20 {
            match std::fs::remove_dir_all(&root) {
                Ok(()) => return,
                Err(error)
                    if attempt < 19 && error.kind() == std::io::ErrorKind::PermissionDenied =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => panic!("could not clean up semantic test directory: {error}"),
            }
        }
    }

    #[test]
    fn a_persisted_embedding_finds_meaning_that_keyword_search_would_miss() {
        let root = scratch("meaning");
        let note = root.join("Routine.md");
        let database = root.join("semantic.sqlite3");
        write_note(
            &note,
            "routine-id",
            "Daily routine",
            "Areas",
            "I prepare coffee, stretch, and review my priorities before work.",
        );

        let index = SemanticIndex::open_at(&database, Arc::new(MeaningBackend)).unwrap();
        index.note_changed(&note).unwrap();
        index.retry_pending().unwrap();
        drop(index);

        let reopened = SemanticIndex::open_at(&database, Arc::new(MeaningBackend)).unwrap();
        let results = reopened
            .search("how I structure my mornings", None, 10)
            .unwrap();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "Daily routine");
        assert_eq!(results[0].path, note.to_string_lossy());

        drop(reopened);
        cleanup(root);
    }

    fn text_only(_title: &str, text: &str, _first: bool) -> usize {
        text.chars().count()
    }

    #[test]
    fn retrieval_reads_every_related_chunk_best_first_within_the_budget() {
        let root = scratch("retrieve-budget");
        let long = root.join("Long.md");
        let short = root.join("Short.md");
        let unrelated = root.join("Unrelated.md");
        // Three chunks, each about coffee; the budget below fits two of them.
        let long_body = format!(
            "{}{}",
            "coffee ".repeat(CHUNK_CHARACTERS / 7),
            "coffee ".repeat(CHUNK_CHARACTERS / 7 + 100)
        );
        write_note(&long, "long-id", "Long coffee log", "Areas", &long_body);
        write_note(&short, "short-id", "Short coffee", "Areas", "coffee");
        write_note(
            &unrelated,
            "other-id",
            "Other",
            "Areas",
            "Quantum mechanics.",
        );
        let index =
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), Arc::new(MeaningBackend))
                .unwrap();
        for note in [&long, &short, &unrelated] {
            index.note_changed(note).unwrap();
        }
        index.retry_pending().unwrap();
        let everything = index
            .retrieve("mornings", None, usize::MAX, text_only)
            .unwrap();
        assert_eq!(everything.related_notes, 2);
        assert_eq!(everything.chunks.len(), 4);
        assert!(everything.unread.is_empty());

        // Ties on score order by title, then ordinal: the long note's chunks come first.
        let budget: usize = everything.chunks[..2]
            .iter()
            .map(|chunk| chunk.text.chars().count())
            .sum();
        let partial = index.retrieve("mornings", None, budget, text_only).unwrap();
        let read: Vec<(&str, i64)> = partial
            .chunks
            .iter()
            .map(|chunk| (chunk.title.as_str(), chunk.ordinal))
            .collect();
        assert_eq!(read, vec![("Long coffee log", 0), ("Long coffee log", 1)]);
        assert_eq!(partial.related_notes, 2);
        assert_eq!(
            partial.partly_read, 1,
            "the long note's third chunk did not fit"
        );
        assert_eq!(everything.partly_read, 0);
        assert_eq!(
            partial.unread,
            vec![UnreadNote {
                path: short.to_string_lossy().to_string(),
                note_id: Some("short-id".to_string()),
                title: "Short coffee".to_string(),
            }]
        );
        drop(index);
        cleanup(root);
    }

    #[test]
    fn similar_notes_skip_the_new_note_itself_and_carry_the_indexed_revision() {
        let root = scratch("similar");
        let capture = root.join("Capture.md");
        let first = root.join("First.md");
        let second = root.join("Second.md");
        let unrelated = root.join("Unrelated.md");
        write_note(&capture, "capture-id", "Capture", "Areas", "coffee beans");
        write_note(&first, "first-id", "First", "Areas", "coffee ratio");
        write_note(&second, "second-id", "Second", "Projects", "coffee grinder");
        write_note(
            &unrelated,
            "other-id",
            "Other",
            "Areas",
            "Quantum mechanics.",
        );
        let index =
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), Arc::new(MeaningBackend))
                .unwrap();
        for note in [&capture, &first, &second, &unrelated] {
            index.note_changed(note).unwrap();
        }
        index.retry_pending().unwrap();

        let found = index
            .similar("Capture", "coffee beans", "capture-id", 0.9)
            .unwrap();
        let titles: Vec<&str> = found.iter().map(|note| note.found.title.as_str()).collect();
        assert_eq!(
            titles,
            ["First", "Second"],
            "both coffee notes pass, across categories, ties ordered by title"
        );
        assert_eq!(
            found[0].indexed_revision,
            crate::vault::operations::read_note(root.to_str().unwrap(), first.to_str().unwrap())
                .unwrap()
                .revision,
            "the indexed revision is the one on disk"
        );
        drop(index);
        cleanup(root);
    }

    #[test]
    fn the_similarity_check_skips_short_notes_drops_gone_or_changed_matches_and_caps_the_card() {
        let root = scratch("similarity-check");
        let vault = root.to_str().unwrap();
        let capture = root.join("Capture.md");
        let short = root.join("Short.md");
        let kept = root.join("Kept.md");
        let gone = root.join("Gone.md");
        write_note(
            &capture,
            "capture-id",
            "Capture",
            "Areas",
            "coffee beans today",
        );
        write_note(&short, "short-id", "Short", "Areas", "coffee");
        write_note(&kept, "kept-id", "Kept", "Areas", "coffee ratio");
        write_note(&gone, "gone-id", "Gone", "Areas", "coffee grinder");
        let changed = root.join("Changed.md");
        write_note(&changed, "changed-id", "Changed", "Areas", "coffee kettle");
        let extra = root.join("Extra.md");
        write_note(&extra, "extra-id", "Extra", "Areas", "coffee filter");
        let more = root.join("More.md");
        write_note(&more, "more-id", "More", "Areas", "coffee scale");
        let index =
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), Arc::new(MeaningBackend))
                .unwrap();
        for note in [&capture, &short, &kept, &gone, &changed, &extra, &more] {
            index.note_changed(note).unwrap();
        }
        index.retry_pending().unwrap();
        std::fs::remove_file(&gone).unwrap();
        // Edited after indexing, its re-embedding not done yet: the indexed passage is stale.
        write_note(
            &changed,
            "changed-id",
            "Changed",
            "Areas",
            "tea, not coffee, from now on",
        );

        let check = |note: &Path| {
            crate::similar_notes::check(&index, vault, note.to_str().unwrap(), "").unwrap()
        };
        assert!(check(&short).is_none(), "two words are too few to judge");
        let found = check(&capture).expect("the coffee notes are similar");
        let titles: Vec<&str> = found
            .matches
            .iter()
            .map(|found| found.note.title.as_str())
            .collect();
        assert_eq!(
            titles,
            ["Extra", "Kept", "More"],
            "a deleted or changed note is left out, and the card shows three"
        );
        assert_eq!(
            found.total, 4,
            "the coverage line counts only notes the card could show"
        );
        assert_eq!(found.vault, vault);
        drop(index);
        cleanup(root);
    }

    /// An app whose open vault is `vault` and whose semantic index is `index`, with the vault's
    /// deferred similarity checks read the way opening it reads them (#216).
    fn open_app(vault: &str, index: &Arc<SemanticIndex>) -> Arc<AppState> {
        let app = Arc::new(AppState::new(AppConfig {
            active_vault: Some(vault.to_string()),
            ..Default::default()
        }));
        *app.semantic_index.lock().unwrap() = Some(index.clone());
        *app.deferred_checks.lock().unwrap() = DeferredChecks::load(vault);
        app
    }

    /// The app's open vault, where the tests save their notes.
    fn vault_of(app: &AppState) -> String {
        app.config.lock().unwrap().active_vault.clone().unwrap()
    }

    /// [`check_now`] for `note`, saved in the app's open vault with the id `id`.
    fn check_saved(app: &AppState, note: &Path, id: &str) -> Option<SimilarityCheck> {
        check_now(app, &vault_of(app), note.to_str().unwrap(), id)
    }

    /// Reruns the deferred checks after each pass that shows the backend back, as the app does,
    /// and collects the cards they deliver. Holds the app weakly: the app holds the index, and a
    /// cycle would keep the database open past cleanup.
    fn cards_from_reruns(
        index: &SemanticIndex,
        app: &Arc<AppState>,
    ) -> Arc<Mutex<Vec<SimilarityCheck>>> {
        let cards = Arc::new(Mutex::new(Vec::new()));
        let (app, delivered) = (Arc::downgrade(app), cards.clone());
        index.on_caught_up(move || {
            if let Some(app) = app.upgrade() {
                rerun_deferred_checks(&app, |card| delivered.lock().unwrap().push(card));
            }
        });
        cards
    }

    /// Deferred checks as `(id, path)`.
    fn listed(checks: &DeferredChecks) -> Vec<(String, String)> {
        checks
            .checks()
            .iter()
            .map(|check| (check.id.clone(), check.path.clone()))
            .collect()
    }

    fn waiting(app: &AppState) -> Vec<(String, String)> {
        listed(&app.deferred_checks.lock().unwrap())
    }

    fn path_text(path: &Path) -> String {
        path.to_string_lossy().to_string()
    }

    /// Each card as its capture's title and its matches' titles.
    fn shown(cards: &Mutex<Vec<SimilarityCheck>>) -> Vec<(String, Vec<String>)> {
        cards
            .lock()
            .unwrap()
            .iter()
            .map(|card| {
                (
                    card.capture.title.clone(),
                    card.matches
                        .iter()
                        .map(|found| found.note.title.clone())
                        .collect(),
                )
            })
            .collect()
    }

    /// An index at `root` whose backend answers while `available` holds.
    fn recovering_index(root: &Path) -> (Arc<AtomicBool>, Arc<SemanticIndex>) {
        let available = Arc::new(AtomicBool::new(true));
        let backend = Arc::new(RecoveringBackend {
            available: available.clone(),
        });
        let index = SemanticIndex::open_at(&root.join("semantic.sqlite3"), backend).unwrap();
        (available, Arc::new(index))
    }

    /// The capture's check fails while the backend is away, with `Kept` already indexed.
    fn deferred_capture(
        name: &str,
        backend: Arc<MidPassBackend>,
    ) -> (std::path::PathBuf, Arc<SemanticIndex>, Arc<AppState>) {
        let root = scratch(name);
        let kept = root.join("Kept.md");
        let capture = root.join("Capture.md");
        write_note(&kept, "kept-id", "Kept", "Areas", "coffee ratio");
        write_note(
            &capture,
            "capture-id",
            "Capture",
            "Areas",
            "coffee beans today",
        );
        let index = Arc::new(
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), backend.clone()).unwrap(),
        );
        let app = open_app(root.to_str().unwrap(), &index);
        index.note_changed(&kept).unwrap();
        index.retry_pending().unwrap();
        backend.available.store(false, Ordering::SeqCst);
        assert!(check_saved(&app, &capture, "capture-id").is_none());
        backend.available.store(true, Ordering::SeqCst);
        (root, index, app)
    }

    fn mid_pass_backend() -> Arc<MidPassBackend> {
        Arc::new(MidPassBackend {
            available: AtomicBool::new(true),
            during_embed: Mutex::new(None),
        })
    }

    #[test]
    fn a_failed_similarity_check_is_recorded_and_survives_reloading_its_file() {
        let root = scratch("deferred-recorded");
        let vault = root.to_str().unwrap();
        let capture = root.join("Capture.md");
        let short = root.join("Short.md");
        let unrelated = root.join("Unrelated.md");
        write_note(
            &capture,
            "capture-id",
            "Capture",
            "Areas",
            "coffee beans today",
        );
        write_note(&short, "short-id", "Short", "Areas", "coffee");
        write_note(
            &unrelated,
            "unrelated-id",
            "Unrelated",
            "Areas",
            "quantum mechanics lecture notes",
        );
        let (available, index) = recovering_index(&root);
        let app = open_app(vault, &index);

        assert!(check_saved(&app, &unrelated, "unrelated-id").is_none());
        available.store(false, Ordering::SeqCst);
        assert!(check_saved(&app, &short, "short-id").is_none());
        assert!(
            waiting(&app).is_empty(),
            "nothing similar, or too short to judge, is a check that ran"
        );

        assert!(check_saved(&app, &capture, "capture-id").is_none());
        let recorded = vec![("capture-id".to_string(), path_text(&capture))];
        assert_eq!(waiting(&app), recorded, "recorded by its id, with its path");

        // A restart: opening the vault again reads what the file kept.
        drop(app);
        drop(index);
        assert_eq!(listed(&DeferredChecks::load(vault)), recorded);
        cleanup(root);
    }

    #[test]
    fn a_deferred_check_runs_after_the_backend_returns_and_its_card_is_delivered() {
        let root = scratch("deferred-rerun");
        let vault = root.to_str().unwrap();
        let kept = root.join("Kept.md");
        write_note(&kept, "kept-id", "Kept", "Areas", "coffee ratio");
        let (available, index) = recovering_index(&root);
        let app = open_app(vault, &index);
        let cards = cards_from_reruns(&index, &app);
        index.note_changed(&kept).unwrap();
        index.retry_pending().unwrap();

        // Offline: two captures that say the same thing and an unrelated one, saved and queued,
        // each check failing.
        available.store(false, Ordering::SeqCst);
        let first = root.join("First capture.md");
        let second = root.join("Second capture.md");
        let unrelated = root.join("Unrelated.md");
        write_note(
            &first,
            "first-id",
            "First capture",
            "Areas",
            "coffee beans today",
        );
        write_note(
            &second,
            "second-id",
            "Second capture",
            "Areas",
            "more coffee beans",
        );
        write_note(
            &unrelated,
            "unrelated-id",
            "Unrelated",
            "Areas",
            "quantum mechanics lecture notes",
        );
        for (note, id) in [
            (&first, "first-id"),
            (&second, "second-id"),
            (&unrelated, "unrelated-id"),
        ] {
            index.note_changed(note).unwrap();
            assert!(check_saved(&app, note, id).is_none());
        }
        assert_eq!(waiting(&app).len(), 3);
        assert!(shown(&cards).is_empty());

        available.store(true, Ordering::SeqCst);
        assert!(matches!(
            index.retry_pending().unwrap(),
            super::RetryOutcome::QueueProcessed
        ));

        assert_eq!(
            shown(&cards),
            [
                (
                    "First capture".to_string(),
                    vec!["Kept".to_string(), "Second capture".to_string()]
                ),
                (
                    "Second capture".to_string(),
                    vec!["First capture".to_string(), "Kept".to_string()]
                ),
            ],
            "oldest first, so the newest card lands on top; notes saved offline match each other"
        );
        assert!(
            waiting(&app).is_empty(),
            "a check that ran leaves the list, whether it found matches or not"
        );
        assert!(DeferredChecks::load(vault).checks().is_empty());
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_moved_note_still_gets_its_deferred_check_and_a_deleted_one_is_dropped() {
        let root = scratch("deferred-moved");
        let vault = root.to_str().unwrap();
        std::fs::create_dir_all(root.join("Projects")).unwrap();
        let kept = root.join("Kept.md");
        write_note(&kept, "kept-id", "Kept", "Areas", "coffee ratio");
        let (available, index) = recovering_index(&root);
        let app = open_app(vault, &index);
        let cards = cards_from_reruns(&index, &app);
        index.note_changed(&kept).unwrap();
        index.retry_pending().unwrap();

        available.store(false, Ordering::SeqCst);
        let moving = root.join("Moving.md");
        let deleted = root.join("Deleted.md");
        write_note(
            &moving,
            "moving-id",
            "Moving",
            "Areas",
            "coffee beans today",
        );
        write_note(
            &deleted,
            "deleted-id",
            "Deleted",
            "Areas",
            "coffee beans again",
        );
        let wandering = root.join("Wandering.md");
        write_note(
            &wandering,
            "wandering-id",
            "Wandering",
            "Areas",
            "coffee mornings again",
        );
        for (note, id) in [
            (&moving, "moving-id"),
            (&deleted, "deleted-id"),
            (&wandering, "wandering-id"),
        ] {
            index.note_changed(note).unwrap();
            assert!(check_saved(&app, note, id).is_none());
        }
        // Renamed and moved the way the app moves a note: the old path leaves the index and the
        // new one is queued. The other is deleted.
        let moved = root.join("Projects").join("Moved.md");
        std::fs::rename(&moving, &moved).unwrap();
        index.note_removed(&moving).unwrap();
        index.note_changed(&moved).unwrap();
        std::fs::remove_file(&deleted).unwrap();
        index.note_removed(&deleted).unwrap();
        // Moved while the app was closed: the pass drops the old path from the queue, so only
        // the vault knows where the note went.
        let wandered = root.join("Projects").join("Wandered.md");
        std::fs::rename(&wandering, &wandered).unwrap();

        available.store(true, Ordering::SeqCst);
        index.retry_pending().unwrap();

        assert_eq!(
            shown(&cards)[0],
            ("Moving".to_string(), vec!["Kept".to_string()])
        );
        let found: Vec<(String, String)> = cards
            .lock()
            .unwrap()
            .iter()
            .map(|card| (card.capture.title.clone(), card.capture.path.clone()))
            .collect();
        assert_eq!(
            found,
            [
                ("Moving".to_string(), path_text(&moved)),
                ("Wandering".to_string(), path_text(&wandered)),
            ],
            "each check found its note where it is now"
        );
        assert!(
            waiting(&app).is_empty(),
            "the moved notes' checks ran, and the deleted note's was dropped"
        );
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_deferred_check_that_fails_again_stays_recorded() {
        let root = scratch("deferred-fails-again");
        let vault = root.to_str().unwrap();
        let kept = root.join("Kept.md");
        let capture = root.join("Capture.md");
        write_note(&kept, "kept-id", "Kept", "Areas", "coffee ratio");
        write_note(
            &capture,
            "capture-id",
            "Capture",
            "Areas",
            "coffee beans today",
        );
        let (available, index) = recovering_index(&root);
        let app = open_app(vault, &index);
        index.note_changed(&kept).unwrap();
        index.retry_pending().unwrap();
        // The backend drops again, once, between the pass and the rerun.
        let cards = Arc::new(Mutex::new(Vec::new()));
        let drop_once = Arc::new(AtomicBool::new(true));
        let (app_ref, delivered, backend) =
            (Arc::downgrade(&app), cards.clone(), available.clone());
        index.on_caught_up(move || {
            if drop_once.swap(false, Ordering::SeqCst) {
                backend.store(false, Ordering::SeqCst);
            }
            if let Some(app) = app_ref.upgrade() {
                rerun_deferred_checks(&app, |card| delivered.lock().unwrap().push(card));
            }
        });

        available.store(false, Ordering::SeqCst);
        index.note_changed(&capture).unwrap();
        assert!(check_saved(&app, &capture, "capture-id").is_none());
        available.store(true, Ordering::SeqCst);
        index.retry_pending().unwrap();

        assert!(shown(&cards).is_empty());
        let recorded = vec![("capture-id".to_string(), path_text(&capture))];
        assert_eq!(waiting(&app), recorded, "a check that failed again stays");
        assert_eq!(listed(&DeferredChecks::load(vault)), recorded);

        // The next pass that reaches the backend runs it.
        available.store(true, Ordering::SeqCst);
        let later = root.join("Later.md");
        write_note(&later, "later-id", "Later", "Areas", "quantum mechanics");
        index.note_changed(&later).unwrap();
        index.retry_pending().unwrap();
        assert_eq!(
            shown(&cards),
            [("Capture".to_string(), vec!["Kept".to_string()])]
        );
        assert!(waiting(&app).is_empty());
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_pass_that_stopped_or_found_the_queue_empty_reruns_nothing() {
        let root = scratch("deferred-no-rerun");
        let vault = root.to_str().unwrap();
        let kept = root.join("Kept.md");
        let capture = root.join("Capture.md");
        write_note(&kept, "kept-id", "Kept", "Areas", "coffee ratio");
        write_note(
            &capture,
            "capture-id",
            "Capture",
            "Areas",
            "coffee beans today",
        );
        let (available, index) = recovering_index(&root);
        let app = open_app(vault, &index);
        let cards = cards_from_reruns(&index, &app);
        for note in [&kept, &capture] {
            index.note_changed(note).unwrap();
        }
        index.retry_pending().unwrap();
        // Both notes are indexed; the capture's check fails all the same.
        available.store(false, Ordering::SeqCst);
        assert!(check_saved(&app, &capture, "capture-id").is_none());
        assert_eq!(waiting(&app).len(), 1);

        available.store(true, Ordering::SeqCst);
        assert!(matches!(
            index.retry_pending().unwrap(),
            super::RetryOutcome::QueueProcessed
        ));
        assert!(
            shown(&cards).is_empty(),
            "an empty queue never reached the backend"
        );
        assert_eq!(waiting(&app).len(), 1);

        available.store(false, Ordering::SeqCst);
        let later = root.join("Later.md");
        write_note(&later, "later-id", "Later", "Areas", "quantum mechanics");
        index.note_changed(&later).unwrap();
        assert!(matches!(
            index.retry_pending().unwrap(),
            super::RetryOutcome::BackendUnavailable
        ));
        assert!(shown(&cards).is_empty(), "a pass that stopped");
        assert_eq!(waiting(&app).len(), 1);

        // The pass that embeds the queued note does rerun it.
        available.store(true, Ordering::SeqCst);
        index.retry_pending().unwrap();
        assert_eq!(
            shown(&cards),
            [("Capture".to_string(), vec!["Kept".to_string()])]
        );
        assert!(waiting(&app).is_empty());
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_pass_that_leaves_notes_queued_reruns_nothing_until_the_queue_is_through() {
        let root = scratch("deferred-mid-pass");
        let vault = root.to_str().unwrap();
        let kept = root.join("Kept.md");
        let capture = root.join("Capture.md");
        write_note(&kept, "kept-id", "Kept", "Areas", "coffee ratio");
        write_note(
            &capture,
            "capture-id",
            "Capture",
            "Areas",
            "coffee beans today",
        );
        let backend = mid_pass_backend();
        let index = Arc::new(
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), backend.clone()).unwrap(),
        );
        let app = open_app(vault, &index);
        let cards = cards_from_reruns(&index, &app);
        for note in [&kept, &capture] {
            index.note_changed(note).unwrap();
        }
        index.retry_pending().unwrap();
        backend.available.store(false, Ordering::SeqCst);
        assert!(check_saved(&app, &capture, "capture-id").is_none());
        assert_eq!(waiting(&app).len(), 1);

        // Back: one note is queued, and another is saved while the pass embeds the first.
        backend.available.store(true, Ordering::SeqCst);
        let first = root.join("First.md");
        let second = root.join("Second.md");
        write_note(&first, "first-id", "First", "Areas", "quantum mechanics");
        write_note(&second, "second-id", "Second", "Areas", "quantum fields");
        index.note_changed(&first).unwrap();
        let (saving, saved) = (Arc::downgrade(&index), second.clone());
        *backend.during_embed.lock().unwrap() = Some(Box::new(move || {
            saving.upgrade().unwrap().note_changed(&saved).unwrap();
        }));
        index.retry_pending().unwrap();
        assert!(shown(&cards).is_empty(), "the pass left a note queued");
        assert_eq!(waiting(&app).len(), 1);

        // The next pass finds that note gone and embeds nothing. Only an unreadable note stays
        // queued, so the queue is through and the rerun the earlier pass owed runs now.
        std::fs::remove_file(&second).unwrap();
        let broken = root.join("Broken.md");
        write_note(&broken, "broken-id", "Broken", "Areas", "taxes");
        index.note_changed(&broken).unwrap();
        std::fs::write(&broken, [0xff, 0xfe, 0xfd]).unwrap();
        index.retry_pending().unwrap();
        assert_eq!(
            shown(&cards),
            [("Capture".to_string(), vec!["Kept".to_string()])]
        );
        assert!(waiting(&app).is_empty());
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_check_is_kept_while_it_runs_and_leaves_the_list_when_it_succeeds() {
        let root = scratch("deferred-while-running");
        let vault = root.to_str().unwrap();
        let kept = root.join("Kept.md");
        let capture = root.join("Capture.md");
        write_note(&kept, "kept-id", "Kept", "Areas", "coffee ratio");
        write_note(
            &capture,
            "capture-id",
            "Capture",
            "Areas",
            "coffee beans today",
        );
        let backend = mid_pass_backend();
        let index = Arc::new(
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), backend.clone()).unwrap(),
        );
        let app = open_app(vault, &index);
        for note in [&kept, &capture] {
            index.note_changed(note).unwrap();
        }
        index.retry_pending().unwrap();

        // What the file holds while the check waits on the backend: a quit then keeps it.
        let during = Arc::new(Mutex::new(Vec::new()));
        let (seen, reading) = (during.clone(), vault.to_string());
        *backend.during_embed.lock().unwrap() = Some(Box::new(move || {
            *seen.lock().unwrap() = listed(&DeferredChecks::load(&reading));
        }));
        let found = check_saved(&app, &capture, "capture-id").unwrap();
        assert_eq!(found.matches[0].note.title, "Kept");
        assert_eq!(
            *during.lock().unwrap(),
            [("capture-id".to_string(), path_text(&capture))]
        );
        assert!(waiting(&app).is_empty());
        assert!(DeferredChecks::load(vault).checks().is_empty());
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_check_waiting_behind_another_is_kept_while_it_waits() {
        let root = scratch("deferred-queued");
        let vault = root.to_str().unwrap();
        let kept = root.join("Kept.md");
        let first = root.join("First.md");
        let second = root.join("Second.md");
        write_note(&kept, "kept-id", "Kept", "Areas", "coffee ratio");
        write_note(&first, "first-id", "First", "Areas", "coffee beans today");
        write_note(
            &second,
            "second-id",
            "Second",
            "Areas",
            "coffee grinder setting",
        );
        let backend = mid_pass_backend();
        let index = Arc::new(
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), backend.clone()).unwrap(),
        );
        let app = open_app(vault, &index);
        for note in [&kept, &first, &second] {
            index.note_changed(note).unwrap();
        }
        index.retry_pending().unwrap();

        // While the first check waits on the backend, a second capture's check starts behind it.
        let kept_while_waiting = Arc::new(AtomicBool::new(false));
        let second_check = Arc::new(Mutex::new(None));
        let (waiter, queued, seen, handle) = (
            app.clone(),
            path_text(&second),
            kept_while_waiting.clone(),
            second_check.clone(),
        );
        *backend.during_embed.lock().unwrap() = Some(Box::new(move || {
            let checking = waiter.clone();
            *handle.lock().unwrap() = Some(std::thread::spawn(move || {
                check_now(&checking, &vault_of(&checking), &queued, "second-id")
            }));
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                if waiting(&waiter).iter().any(|(id, _)| id == "second-id") {
                    seen.store(true, Ordering::SeqCst);
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }));
        let found = check_saved(&app, &first, "first-id").unwrap();
        let queued_found = second_check
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .join()
            .unwrap()
            .unwrap();
        assert!(
            kept_while_waiting.load(Ordering::SeqCst),
            "a quit while it waited would have lost it"
        );
        assert_eq!(found.matches[0].note.title, "Kept");
        assert_eq!(queued_found.capture.title, "Second");
        assert!(waiting(&app).is_empty());
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_rerun_leaves_a_kept_check_to_its_first_attempt() {
        let root = scratch("deferred-first-attempt");
        let vault = root.to_str().unwrap();
        let kept = root.join("Kept.md");
        let capture = root.join("Capture.md");
        write_note(&kept, "kept-id", "Kept", "Areas", "coffee ratio");
        write_note(
            &capture,
            "capture-id",
            "Capture",
            "Areas",
            "coffee beans today",
        );
        let (_available, index) = recovering_index(&root);
        let app = open_app(vault, &index);
        let cards = cards_from_reruns(&index, &app);
        index.note_changed(&kept).unwrap();
        index.retry_pending().unwrap();

        // Kept, the capture's check waits its turn while the capture's own embedding catches the
        // index up, and the rerun that follows has the turn first.
        let (embedding, saved) = (Arc::downgrade(&index), capture.clone());
        crate::similar_notes::BEFORE_TURN.set(Some(Box::new(move || {
            let index = embedding.upgrade().unwrap();
            index.note_changed(&saved).unwrap();
            index.retry_pending().unwrap();
        })));
        let found = check_saved(&app, &capture, "capture-id");
        crate::similar_notes::BEFORE_TURN.set(None);
        assert!(shown(&cards).is_empty(), "a rerun's card never notifies");
        assert_eq!(found.unwrap().matches[0].note.title, "Kept");
        assert!(waiting(&app).is_empty());
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_capture_renamed_before_its_check_starts_is_kept_by_its_id() {
        let root = scratch("deferred-renamed-first");
        let vault = root.to_str().unwrap();
        let kept = root.join("Kept.md");
        let capture = root.join("Capture.md");
        write_note(&kept, "kept-id", "Kept", "Areas", "coffee ratio");
        write_note(
            &capture,
            "capture-id",
            "Capture",
            "Areas",
            "coffee beans today",
        );
        let (_available, index) = recovering_index(&root);
        let app = open_app(vault, &index);
        let cards = cards_from_reruns(&index, &app);
        index.note_changed(&kept).unwrap();
        index.retry_pending().unwrap();

        // Renamed before its check reads it: the check fails, and is kept by the id it was saved
        // with.
        let renamed = root.join("Renamed.md");
        std::fs::rename(&capture, &renamed).unwrap();
        assert!(check_saved(&app, &capture, "capture-id").is_none());
        assert_eq!(
            waiting(&app),
            [("capture-id".to_string(), path_text(&capture))]
        );

        // The rename is indexed, and the rerun finds the note by its id.
        index.note_changed(&renamed).unwrap();
        index.retry_pending().unwrap();
        assert_eq!(
            shown(&cards),
            [("Capture".to_string(), vec!["Kept".to_string()])]
        );
        assert!(waiting(&app).is_empty());
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_note_written_at_a_renamed_captures_old_path_never_takes_its_check() {
        let root = scratch("deferred-renamed-path-reused");
        let vault = root.to_str().unwrap();
        let kept = root.join("Kept.md");
        let capture = root.join("Capture.md");
        write_note(&kept, "kept-id", "Kept", "Areas", "coffee ratio");
        write_note(
            &capture,
            "capture-id",
            "Capture",
            "Areas",
            "coffee beans today",
        );
        let (_available, index) = recovering_index(&root);
        let app = open_app(vault, &index);
        let cards = cards_from_reruns(&index, &app);
        index.note_changed(&kept).unwrap();
        index.retry_pending().unwrap();

        // Renamed before its check reads it, and another note, one the check would find similar,
        // written at its old path: the check judges neither, and stays kept by the capture's id.
        let renamed = root.join("Renamed.md");
        std::fs::rename(&capture, &renamed).unwrap();
        write_note(
            &capture,
            "other-id",
            "Other",
            "Areas",
            "coffee grinder setting",
        );
        assert!(
            check_saved(&app, &capture, "capture-id").is_none(),
            "no card for the note now at its path"
        );
        assert_eq!(
            waiting(&app),
            [("capture-id".to_string(), path_text(&capture))]
        );

        // The rename is indexed, and the rerun finds the capture by its id.
        index.note_changed(&renamed).unwrap();
        index.retry_pending().unwrap();
        assert_eq!(
            shown(&cards),
            [("Capture".to_string(), vec!["Kept".to_string()])]
        );
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_note_written_at_a_captures_path_after_a_rerun_found_it_there_never_takes_its_check() {
        let root = scratch("deferred-path-taken-mid-rerun");
        let vault = root.to_str().unwrap();
        let kept = root.join("Kept.md");
        let (first, second) = (root.join("First.md"), root.join("Second.md"));
        write_note(&kept, "kept-id", "Kept", "Areas", "coffee ratio");
        write_note(&first, "first-id", "First", "Areas", "coffee beans today");
        write_note(
            &second,
            "second-id",
            "Second",
            "Areas",
            "coffee grinder setting",
        );
        let (available, index) = recovering_index(&root);
        let app = open_app(vault, &index);
        index.note_changed(&kept).unwrap();
        index.retry_pending().unwrap();
        available.store(false, Ordering::SeqCst);
        for (note, id) in [(&first, "first-id"), (&second, "second-id")] {
            assert!(check_saved(&app, note, id).is_none());
        }
        available.store(true, Ordering::SeqCst);

        // Once the rerun has found the first capture at its path, and before its check reads it,
        // it is renamed from outside the app, and another note, one the check would find
        // similar, is written at that path.
        let renamed = root.join("Renamed.md");
        let mut taking = Some((first.clone(), renamed.clone()));
        crate::similar_notes::AFTER_LOCATING.set(Some(Box::new(move || {
            if let Some((path, renamed)) = taking.take() {
                std::fs::rename(&path, &renamed).unwrap();
                write_note(&path, "other-id", "Other", "Areas", "coffee filter");
            }
        })));
        let cards = Mutex::new(Vec::new());
        rerun_deferred_checks(&app, |card| cards.lock().unwrap().push(card));
        crate::similar_notes::AFTER_LOCATING.set(None);
        assert_eq!(
            shown(&cards),
            [("Second".to_string(), vec!["Kept".to_string()])],
            "no card for the note now at its path, and the next check still runs"
        );
        assert_eq!(
            waiting(&app),
            [("first-id".to_string(), path_text(&first))],
            "the first capture's check stays kept"
        );

        // The rename is indexed, and a rerun finds the first capture by its id.
        index.note_changed(&renamed).unwrap();
        index.retry_pending().unwrap();
        rerun_deferred_checks(&app, |card| cards.lock().unwrap().push(card));
        assert_eq!(
            shown(&cards),
            [
                ("Second".to_string(), vec!["Kept".to_string()]),
                ("First".to_string(), vec!["Kept".to_string()]),
            ]
        );
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_started_index_reruns_nothing_before_its_first_reconcile() {
        let root = scratch("deferred-first-reconcile");
        let vault = root.to_str().unwrap();
        let kept = root.join("Kept.md");
        let capture = root.join("Capture.md");
        let first = root.join("First.md");
        write_note(&kept, "kept-id", "Kept", "Areas", "coffee ratio");
        write_note(
            &capture,
            "capture-id",
            "Capture",
            "Areas",
            "coffee beans today",
        );
        write_note(&first, "first-id", "First", "Areas", "quantum mechanics");
        let (available, index) = recovering_index(&root);
        let app = open_app(vault, &index);
        let cards = cards_from_reruns(&index, &app);
        for note in [&kept, &capture] {
            index.note_changed(note).unwrap();
        }
        index.retry_pending().unwrap();
        available.store(false, Ordering::SeqCst);
        assert!(check_saved(&app, &capture, "capture-id").is_none());
        available.store(true, Ordering::SeqCst);
        // Queued before the worker starts, so nothing wakes it: its first tick is 20 s away.
        index.note_changed(&first).unwrap();
        index.start_background();

        // A pass that embeds notes and leaves the queue empty still waits for the reconcile that
        // finds notes changed while the app was closed.
        index.retry_pending().unwrap();
        assert!(shown(&cards).is_empty(), "the first reconcile has not run");
        index.reconcile_from_notes(&root).unwrap();
        assert_eq!(
            shown(&cards),
            [("Capture".to_string(), vec!["Kept".to_string()])]
        );
        assert!(waiting(&app).is_empty());
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_rerun_waits_until_no_rebuild_or_reconcile_is_filling_the_queue() {
        let root = scratch("deferred-filling");
        let vault = root.to_str().unwrap();
        let kept = root.join("Kept.md");
        let capture = root.join("Capture.md");
        write_note(&kept, "kept-id", "Kept", "Areas", "coffee ratio");
        write_note(
            &capture,
            "capture-id",
            "Capture",
            "Areas",
            "coffee beans today",
        );
        let (available, index) = recovering_index(&root);
        let app = open_app(vault, &index);
        let cards = cards_from_reruns(&index, &app);
        for note in [&kept, &capture] {
            index.note_changed(note).unwrap();
        }
        index.retry_pending().unwrap();
        available.store(false, Ordering::SeqCst);
        assert!(check_saved(&app, &capture, "capture-id").is_none());
        available.store(true, Ordering::SeqCst);

        // A fill still running when a pass ends holds the rerun, and the notes it queued hold it
        // until the pass that embeds them.
        let filling = index.begin_fill(&root);
        let second = root.join("Second.md");
        let third = root.join("Third.md");
        write_note(&second, "second-id", "Second", "Areas", "quantum fields");
        write_note(&third, "third-id", "Third", "Areas", "quantum gravity");
        index.note_changed(&second).unwrap();
        index.retry_pending().unwrap();
        index.note_changed(&third).unwrap();
        filling.finish();
        assert!(shown(&cards).is_empty(), "the fill left a note queued");
        index.retry_pending().unwrap();
        assert_eq!(
            shown(&cards),
            [("Capture".to_string(), vec!["Kept".to_string()])]
        );
        assert!(waiting(&app).is_empty());
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn the_end_of_a_rebuild_runs_the_caught_up_hook_it_held() {
        let root = scratch("caught-up-rebuild");
        let empty_vault = root.join("vault");
        std::fs::create_dir_all(&empty_vault).unwrap();
        let index =
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), Arc::new(MeaningBackend))
                .unwrap();
        let runs = Arc::new(AtomicUsize::new(0));
        let counted = runs.clone();
        index.on_caught_up(move || {
            counted.fetch_add(1, Ordering::SeqCst);
        });
        // As a pass that embedded notes and ended while the rebuild ran leaves it.
        index.caught_up_owed.store(true, Ordering::SeqCst);
        index.rebuild_from_notes(&empty_vault).unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn the_end_of_a_rebuild_leaves_the_notes_it_queued_to_the_next_pass() {
        let root = scratch("caught-up-rebuild-queued");
        let vault = root.join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        write_note(
            &vault.join("One.md"),
            "one-id",
            "One",
            "Areas",
            "coffee ratio",
        );
        write_note(
            &vault.join("Two.md"),
            "two-id",
            "Two",
            "Areas",
            "quantum fields",
        );
        let index =
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), Arc::new(MeaningBackend))
                .unwrap();
        let runs = Arc::new(AtomicUsize::new(0));
        let counted = runs.clone();
        index.on_caught_up(move || {
            counted.fetch_add(1, Ordering::SeqCst);
        });
        // As a pass that embedded notes leaves it. The rebuild queues two readable notes.
        index.caught_up_owed.store(true, Ordering::SeqCst);
        index.rebuild_from_notes(&vault).unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 0, "neither note is embedded");
        index.retry_pending().unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_rebuild_or_reconcile_started_since_the_index_caught_up_stops_the_rerun() {
        let root = scratch("deferred-fill-since");
        let vault = root.to_str().unwrap();
        let kept = root.join("Kept.md");
        let capture = root.join("Capture.md");
        write_note(&kept, "kept-id", "Kept", "Areas", "coffee ratio");
        write_note(
            &capture,
            "capture-id",
            "Capture",
            "Areas",
            "coffee beans today",
        );
        let backend = mid_pass_backend();
        let index = Arc::new(
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), backend.clone()).unwrap(),
        );
        let app = open_app(vault, &index);
        // Weak both: the index holds the hook, and a cycle would keep the database open.
        let fill_first = Arc::new(AtomicBool::new(false));
        let hold_next = Arc::new(AtomicBool::new(false));
        let cards = Arc::new(Mutex::new(Vec::new()));
        let (filling, holding, app_ref, index_ref, delivered, filled) = (
            fill_first.clone(),
            hold_next.clone(),
            Arc::downgrade(&app),
            Arc::downgrade(&index),
            cards.clone(),
            root.clone(),
        );
        index.on_caught_up(move || {
            let (Some(app), Some(index)) = (app_ref.upgrade(), index_ref.upgrade()) else {
                return;
            };
            // As a later hook's rerun, which waits its turn behind the one running.
            if holding.swap(false, Ordering::SeqCst) {
                return;
            }
            if filling.swap(false, Ordering::SeqCst) {
                index.begin_fill(&filled).finish();
            }
            rerun_deferred_checks(&app, |card| delivered.lock().unwrap().push(card));
        });
        for note in [&kept, &capture] {
            index.note_changed(note).unwrap();
        }
        index.retry_pending().unwrap();
        backend.available.store(false, Ordering::SeqCst);
        assert!(check_saved(&app, &capture, "capture-id").is_none());
        backend.available.store(true, Ordering::SeqCst);
        let recorded = vec![("capture-id".to_string(), path_text(&capture))];

        // A fill starts after the pass found the index caught up, before the rerun runs.
        fill_first.store(true, Ordering::SeqCst);
        index.owe_caught_up();
        index.retry_pending().unwrap();
        assert!(shown(&cards).is_empty());
        assert_eq!(
            waiting(&app),
            recorded,
            "a rebuild may have emptied the index"
        );

        // A fill starts while the rerun's check runs, and a pass after it finds the index caught
        // up again before the check returns.
        let (started, hold, filled) = (Arc::downgrade(&index), hold_next.clone(), root.clone());
        *backend.during_embed.lock().unwrap() = Some(Box::new(move || {
            let index = started.upgrade().unwrap();
            index.begin_fill(&filled).finish();
            hold.store(true, Ordering::SeqCst);
            index.owe_caught_up();
            index.retry_pending().unwrap();
            assert!(!hold.load(Ordering::SeqCst), "the pass ran the hook");
        }));
        index.retry_pending().unwrap();
        assert!(shown(&cards).is_empty());
        assert_eq!(waiting(&app), recorded, "the check may have missed notes");

        // The next pass reruns it.
        index.retry_pending().unwrap();
        assert_eq!(
            shown(&cards),
            [("Capture".to_string(), vec!["Kept".to_string()])]
        );
        assert!(waiting(&app).is_empty());
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_rebuild_during_a_pass_leaves_the_rerun_to_the_pass_that_embeds_what_it_queued() {
        let root = scratch("deferred-rebuild-mid-pass");
        let vault = root.to_str().unwrap();
        let capture = root.join("Capture.md");
        let broken = root.join("Broken.md");
        write_note(
            &capture,
            "capture-id",
            "Capture",
            "Areas",
            "coffee beans today",
        );
        write_note(&broken, "broken-id", "Broken", "Areas", "taxes");
        let backend = Arc::new(MidPassBackend {
            available: AtomicBool::new(false),
            during_embed: Mutex::new(None),
        });
        let index = Arc::new(
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), backend.clone()).unwrap(),
        );
        let app = open_app(vault, &index);
        let cards = cards_from_reruns(&index, &app);
        for note in [&capture, &broken] {
            index.note_changed(note).unwrap();
        }
        std::fs::write(&broken, [0xff, 0xfe, 0xfd]).unwrap();
        assert!(check_saved(&app, &capture, "capture-id").is_none());
        backend.available.store(true, Ordering::SeqCst);

        // While the pass embeds the capture, a matching note arrives and a rebuild runs. The
        // rebuild skips the unreadable note and queues the new one behind the pass.
        let (rebuilding, vault_dir) = (Arc::downgrade(&index), root.clone());
        *backend.during_embed.lock().unwrap() = Some(Box::new(move || {
            write_note(
                &vault_dir.join("Match.md"),
                "match-id",
                "Match",
                "Areas",
                "coffee ratio",
            );
            let index = rebuilding.upgrade().unwrap();
            index.rebuild_from_notes(&vault_dir).unwrap();
        }));
        index.retry_pending().unwrap();
        assert!(shown(&cards).is_empty(), "the new note is not embedded yet");
        assert_eq!(waiting(&app).len(), 1);
        index.retry_pending().unwrap();
        assert_eq!(
            shown(&cards),
            [("Capture".to_string(), vec!["Match".to_string()])]
        );
        assert!(waiting(&app).is_empty());
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[cfg(unix)]
    #[test]
    fn a_deferred_note_moved_where_it_cannot_be_opened_is_not_taken_for_deleted() {
        use std::os::unix::fs::PermissionsExt;
        let (root, index, app) = deferred_capture("deferred-unopenable-move", mid_pass_backend());
        let capture = root.join("Capture.md");
        let recorded = vec![("capture-id".to_string(), path_text(&capture))];

        // Moved while the app was closed, to where it cannot be opened just now.
        let moved = root.join("Moved.md");
        std::fs::rename(&capture, &moved).unwrap();
        let mode = |bits| std::fs::Permissions::from_mode(bits);
        std::fs::set_permissions(&moved, mode(0o000)).unwrap();
        let cards = Mutex::new(Vec::new());
        // Root opens it anyway, and then there is nothing to prove.
        let enforced = std::fs::File::open(&moved).is_err();
        if enforced {
            rerun_deferred_checks(&app, |card| cards.lock().unwrap().push(card));
            assert!(shown(&cards).is_empty());
            assert_eq!(
                waiting(&app),
                recorded,
                "the note it cannot open may be this one"
            );
        }
        std::fs::set_permissions(&moved, mode(0o644)).unwrap();

        // Then into a folder that cannot be listed.
        let locked = root.join("Locked");
        std::fs::create_dir(&locked).unwrap();
        let hidden = locked.join("Moved.md");
        std::fs::rename(&moved, &hidden).unwrap();
        std::fs::set_permissions(&locked, mode(0o000)).unwrap();
        if enforced {
            rerun_deferred_checks(&app, |card| cards.lock().unwrap().push(card));
            assert!(shown(&cards).is_empty());
            assert_eq!(
                waiting(&app),
                recorded,
                "the folder it cannot list may hold it"
            );
        }
        std::fs::set_permissions(&locked, mode(0o755)).unwrap();
        rerun_deferred_checks(&app, |card| cards.lock().unwrap().push(card));
        assert_eq!(
            shown(&cards),
            [("Capture".to_string(), vec!["Kept".to_string()])]
        );
        assert!(waiting(&app).is_empty());
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_deferred_note_moved_with_bytes_that_are_not_utf8_stays_kept_and_the_next_check_runs() {
        let root = scratch("deferred-not-utf8-move");
        let vault = root.to_str().unwrap();
        let kept = root.join("Kept.md");
        write_note(&kept, "kept-id", "Kept", "Areas", "coffee ratio");
        let (available, index) = recovering_index(&root);
        let app = open_app(vault, &index);
        let cards = cards_from_reruns(&index, &app);
        index.note_changed(&kept).unwrap();
        index.retry_pending().unwrap();

        // Two captures saved offline, each check failing: the first is kept ahead of the second.
        available.store(false, Ordering::SeqCst);
        let first = root.join("First capture.md");
        let second = root.join("Second capture.md");
        write_note(
            &first,
            "first-id",
            "First capture",
            "Areas",
            "coffee beans today",
        );
        write_note(
            &second,
            "second-id",
            "Second capture",
            "Areas",
            "more coffee beans",
        );
        for (note, id) in [(&first, "first-id"), (&second, "second-id")] {
            index.note_changed(note).unwrap();
            assert!(check_saved(&app, note, id).is_none());
        }

        // The first is moved while the app is closed, and its body gains bytes that are not
        // UTF-8, its frontmatter id still readable. The reconcile on reopening cannot read it,
        // so the index has it nowhere and only the vault scan can come across it.
        let moved = root.join("Moved.md");
        std::fs::rename(&first, &moved).unwrap();
        let mut raw = std::fs::read(&moved).unwrap();
        raw.extend_from_slice(&[0xff, 0xfe, 0xfd]);
        std::fs::write(&moved, raw).unwrap();
        available.store(true, Ordering::SeqCst);
        index.reconcile_from_notes(&root).unwrap();

        // The pass that embeds the second capture shows the backend back and reruns both.
        index.retry_pending().unwrap();
        assert_eq!(
            shown(&cards),
            [("Second capture".to_string(), vec!["Kept".to_string()])],
            "the note no check can read does not stop the checks behind it"
        );
        assert_eq!(
            waiting(&app),
            [("first-id".to_string(), path_text(&first))],
            "the note the scan cannot read may be this one"
        );
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_deferred_note_moved_to_a_name_that_is_not_unicode_stays_kept_and_the_next_check_runs() {
        // A file name no `String` holds, so the app cannot name the note by its path.
        #[cfg(unix)]
        let name = {
            use std::os::unix::ffi::OsStrExt;
            std::ffi::OsStr::from_bytes(b"Moved-\xff.md").to_os_string()
        };
        #[cfg(windows)]
        let name = {
            use std::os::windows::ffi::OsStringExt;
            let wide: Vec<u16> = "Moved-"
                .encode_utf16()
                .chain([0xD800])
                .chain(".md".encode_utf16())
                .collect();
            std::ffi::OsString::from_wide(&wide)
        };
        let root = scratch("deferred-not-unicode-move");
        let vault = root.to_str().unwrap();
        let kept = root.join("Kept.md");
        write_note(&kept, "kept-id", "Kept", "Areas", "coffee ratio");
        let (available, index) = recovering_index(&root);
        let app = open_app(vault, &index);
        let cards = cards_from_reruns(&index, &app);
        index.note_changed(&kept).unwrap();
        index.retry_pending().unwrap();

        // Two captures saved offline, each check failing: the first is kept ahead of the second.
        available.store(false, Ordering::SeqCst);
        let first = root.join("First capture.md");
        let second = root.join("Second capture.md");
        write_note(
            &first,
            "first-id",
            "First capture",
            "Areas",
            "coffee beans today",
        );
        write_note(
            &second,
            "second-id",
            "Second capture",
            "Areas",
            "more coffee beans",
        );
        for (note, id) in [(&first, "first-id"), (&second, "second-id")] {
            index.note_changed(note).unwrap();
            assert!(check_saved(&app, note, id).is_none());
        }

        // The first is moved while the app is closed to a name that is not valid Unicode, its
        // text and id unchanged. The reconcile on reopening can only queue it under a lossy
        // path, which no file has, so the index loses it and only the vault scan can come
        // across it.
        let moved = root.join(&name);
        assert!(moved.to_str().is_none());
        std::fs::rename(&first, &moved).unwrap();
        available.store(true, Ordering::SeqCst);
        index.reconcile_from_notes(&root).unwrap();

        // The pass that embeds the second capture shows the backend back and reruns both.
        index.retry_pending().unwrap();
        assert_eq!(
            shown(&cards),
            [("Second capture".to_string(), vec!["Kept".to_string()])],
            "the note no check can name does not stop the checks behind it"
        );
        assert_eq!(
            waiting(&app),
            [("first-id".to_string(), path_text(&first))],
            "the note the scan cannot list may be this one"
        );
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[cfg(unix)]
    #[test]
    fn a_deferred_note_without_an_id_behind_a_folder_that_cannot_be_read_is_not_taken_for_deleted()
    {
        use std::os::unix::fs::PermissionsExt;
        let root = scratch("deferred-no-id-locked");
        let vault = root.to_str().unwrap();
        let kept = root.join("Kept.md");
        let folder = root.join("Areas");
        let capture = folder.join("Capture.md");
        std::fs::create_dir(&folder).unwrap();
        write_note(&kept, "kept-id", "Kept", "Areas", "coffee ratio");
        // No id: the check is kept by its path alone.
        std::fs::write(
            &capture,
            "---\ntitle: Capture\ncategory: Areas\n---\n\ncoffee beans today\n",
        )
        .unwrap();
        let (available, index) = recovering_index(&root);
        let app = open_app(vault, &index);
        index.note_changed(&kept).unwrap();
        index.retry_pending().unwrap();
        available.store(false, Ordering::SeqCst);
        assert!(check_saved(&app, &capture, "").is_none());
        available.store(true, Ordering::SeqCst);
        assert_eq!(waiting(&app), [(String::new(), path_text(&capture))]);

        let mode = |bits| std::fs::Permissions::from_mode(bits);
        std::fs::set_permissions(&folder, mode(0o000)).unwrap();
        let cards = Mutex::new(Vec::new());
        // Root reads it anyway, and then there is nothing to prove.
        if std::fs::metadata(&capture).is_err() {
            rerun_deferred_checks(&app, |card| cards.lock().unwrap().push(card));
            assert!(shown(&cards).is_empty());
            assert_eq!(
                waiting(&app).len(),
                1,
                "the folder it cannot read may hold it"
            );
        }
        std::fs::set_permissions(&folder, mode(0o755)).unwrap();
        rerun_deferred_checks(&app, |card| cards.lock().unwrap().push(card));
        assert_eq!(
            shown(&cards),
            [("Capture".to_string(), vec!["Kept".to_string()])]
        );
        assert!(waiting(&app).is_empty());
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_note_without_an_id_never_matches_itself() {
        let root = scratch("similar-no-id");
        let vault = root.to_str().unwrap();
        let kept = root.join("Kept.md");
        let capture = root.join("Capture.md");
        write_note(&kept, "kept-id", "Kept", "Areas", "coffee ratio");
        // No id: the index keys it by its path.
        std::fs::write(
            &capture,
            "---\ntitle: Capture\ncategory: Areas\n---\n\ncoffee beans today\n",
        )
        .unwrap();
        let index =
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), Arc::new(MeaningBackend))
                .unwrap();
        for note in [&kept, &capture] {
            index.note_changed(note).unwrap();
        }
        index.retry_pending().unwrap();
        let found = crate::similar_notes::check(&index, vault, capture.to_str().unwrap(), "")
            .unwrap()
            .unwrap();
        let titles: Vec<_> = found
            .matches
            .iter()
            .map(|m| m.note.title.as_str())
            .collect();
        assert_eq!(titles, ["Kept"]);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_deferred_note_moved_with_a_long_frontmatter_is_still_found() {
        let root = scratch("deferred-long-frontmatter");
        let vault = root.to_str().unwrap();
        let kept = root.join("Kept.md");
        let capture = root.join("Capture.md");
        write_note(&kept, "kept-id", "Kept", "Areas", "coffee ratio");
        // Past the first 2 KiB, where the note list's scan stops reading.
        let tags = (0..400)
            .map(|number| format!("tag{number}"))
            .collect::<Vec<_>>()
            .join(", ");
        std::fs::write(
            &capture,
            format!(
                "---\nid: capture-id\ntitle: Capture\ntags: [{tags}]\ncategory: Areas\n---\n\ncoffee beans today\n"
            ),
        )
        .unwrap();
        let (available, index) = recovering_index(&root);
        let app = open_app(vault, &index);
        index.note_changed(&kept).unwrap();
        index.retry_pending().unwrap();
        available.store(false, Ordering::SeqCst);
        assert!(check_saved(&app, &capture, "capture-id").is_none());
        available.store(true, Ordering::SeqCst);

        // Moved while the app was closed, so only the vault scan can find it.
        std::fs::rename(&capture, root.join("Moved.md")).unwrap();
        let cards = Mutex::new(Vec::new());
        rerun_deferred_checks(&app, |card| cards.lock().unwrap().push(card));
        assert_eq!(
            shown(&cards),
            [("Capture".to_string(), vec!["Kept".to_string()])]
        );
        assert!(waiting(&app).is_empty());
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_note_queued_in_place_of_an_unreadable_one_holds_the_rerun() {
        let backend = mid_pass_backend();
        let (root, index, app) = deferred_capture("deferred-replaced-unreadable", backend.clone());
        let cards = cards_from_reruns(&index, &app);
        let broken = root.join("Broken.md");
        let other = root.join("Other.md");
        write_note(&broken, "broken-id", "Broken", "Areas", "taxes");
        write_note(&other, "other-id", "Other", "Areas", "quantum mechanics");
        // Queued first, so the pass counts it unreadable before it embeds the other note.
        index.note_changed(&broken).unwrap();
        std::fs::write(&broken, [0xff, 0xfe, 0xfd]).unwrap();
        index.note_changed(&other).unwrap();

        // Meanwhile the unreadable note is deleted and a readable one that matches the capture
        // is queued: one note is still queued, but this one can be embedded.
        let (saving, vault_dir) = (Arc::downgrade(&index), root.clone());
        *backend.during_embed.lock().unwrap() = Some(Box::new(move || {
            let index = saving.upgrade().unwrap();
            let broken = vault_dir.join("Broken.md");
            std::fs::remove_file(&broken).unwrap();
            index.note_removed(&broken).unwrap();
            let matching = vault_dir.join("Match.md");
            write_note(&matching, "match-id", "Match", "Areas", "coffee ratio");
            index.note_changed(&matching).unwrap();
        }));
        index.retry_pending().unwrap();
        assert!(
            shown(&cards).is_empty(),
            "the matching note is not embedded yet"
        );
        assert_eq!(waiting(&app).len(), 1);
        index.retry_pending().unwrap();
        let delivered = shown(&cards);
        assert_eq!(delivered.len(), 1);
        assert!(delivered[0].1.contains(&"Match".to_string()));
        assert!(waiting(&app).is_empty());
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_fill_that_stops_part_way_holds_the_rerun_until_a_reconcile_completes() {
        let (root, index, app) = deferred_capture("deferred-failed-fill", mid_pass_backend());
        let cards = cards_from_reruns(&index, &app);
        // As a reconcile that hits a database error: notes can be neither queued nor indexed.
        drop(index.begin_fill(&root));
        index.owe_caught_up();
        index.retry_pending().unwrap();
        assert!(shown(&cards).is_empty(), "the index may be missing notes");
        assert_eq!(waiting(&app).len(), 1);
        // What the worker does at its next tick: reconcile again, then the pass.
        index.retry_failed_fill();
        index.retry_pending().unwrap();
        assert_eq!(
            shown(&cards),
            [("Capture".to_string(), vec!["Kept".to_string()])]
        );
        assert!(waiting(&app).is_empty());
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_rerun_waits_while_a_bulk_change_holds_the_note_lock() {
        let backend = mid_pass_backend();
        let (root, index, app) = deferred_capture("deferred-bulk-change", backend.clone());
        let cards = Mutex::new(Vec::new());
        // A restore holds the note lock while it moves notes, and has moved the capture aside.
        let capture = root.join("Capture.md");
        let aside = root.join("Capture.restoring");
        {
            let _bulk = app.note_mutation.lock().unwrap();
            std::fs::rename(&capture, &aside).unwrap();
            rerun_deferred_checks(&app, |card| cards.lock().unwrap().push(card));
            std::fs::rename(&aside, &capture).unwrap();
        }
        assert!(shown(&cards).is_empty());
        assert_eq!(waiting(&app).len(), 1, "the note is only moved aside");

        // One that starts while the check runs, and is still moving notes when it returns.
        let (held, holding) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let bulk = Arc::new(Mutex::new(None));
        let (state, handle) = (Arc::downgrade(&app), bulk.clone());
        *backend.during_embed.lock().unwrap() = Some(Box::new(move || {
            *handle.lock().unwrap() = Some(std::thread::spawn(move || {
                let state = state.upgrade().unwrap();
                let _bulk = state.note_mutation.lock().unwrap();
                held.send(()).unwrap();
                released.recv().unwrap();
            }));
            holding.recv().unwrap();
        }));
        rerun_deferred_checks(&app, |card| cards.lock().unwrap().push(card));
        assert!(shown(&cards).is_empty(), "the check may have missed notes");
        assert_eq!(waiting(&app).len(), 1);
        release.send(()).unwrap();
        bulk.lock().unwrap().take().unwrap().join().unwrap();

        rerun_deferred_checks(&app, |card| cards.lock().unwrap().push(card));
        assert_eq!(
            shown(&cards),
            [("Capture".to_string(), vec!["Kept".to_string()])]
        );
        assert!(waiting(&app).is_empty());
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_rerun_scans_the_vault_without_the_note_lock_and_a_bulk_change_meanwhile_keeps_the_check() {
        let (root, index, app) = deferred_capture("deferred-unlocked-scan", mid_pass_backend());
        // Deleted, so only the vault scan can tell.
        std::fs::remove_file(root.join("Capture.md")).unwrap();
        let state = Arc::downgrade(&app);
        crate::similar_notes::DURING_SCAN.set(Some(Box::new(move || {
            let state = state.upgrade().unwrap();
            assert!(
                state.note_mutation.try_lock().is_ok(),
                "a save would wait for the scan"
            );
            // A restore that starts and ends while the scan runs.
            drop(
                state
                    .bulk_mutation
                    .acquire(&state.note_mutation, &state.vault_activity)
                    .unwrap(),
            );
        })));
        rerun_deferred_checks(&app, |_| {});
        assert_eq!(
            waiting(&app).len(),
            1,
            "the restore may have hidden the note from the scan"
        );
        crate::similar_notes::DURING_SCAN.set(None);
        rerun_deferred_checks(&app, |_| {});
        assert!(waiting(&app).is_empty(), "the note is deleted");
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_bulk_change_that_comes_and_goes_during_a_check_stops_the_rerun() {
        let backend = mid_pass_backend();
        let (root, index, app) = deferred_capture("deferred-bulk-during-check", backend.clone());
        let cards = Mutex::new(Vec::new());
        // A restore that moves notes aside, reconciles and ends while the check runs: the check
        // may have missed the notes it moved.
        let state = Arc::downgrade(&app);
        *backend.during_embed.lock().unwrap() = Some(Box::new(move || {
            let state = state.upgrade().unwrap();
            drop(
                state
                    .bulk_mutation
                    .acquire(&state.note_mutation, &state.vault_activity)
                    .unwrap(),
            );
        }));
        rerun_deferred_checks(&app, |card| cards.lock().unwrap().push(card));
        assert!(shown(&cards).is_empty(), "the check may have missed notes");
        assert_eq!(waiting(&app).len(), 1);

        rerun_deferred_checks(&app, |card| cards.lock().unwrap().push(card));
        assert_eq!(
            shown(&cards),
            [("Capture".to_string(), vec!["Kept".to_string()])]
        );
        assert!(waiting(&app).is_empty());
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_bulk_change_reconciles_the_semantic_index_even_when_an_earlier_step_fails() {
        let root = scratch("bulk-reconcile-semantic");
        let vault = root.to_str().unwrap();
        let index = Arc::new(
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), Arc::new(MeaningBackend))
                .unwrap(),
        );
        let app = open_app(vault, &index);
        // As a restore leaves it: a note the index has not seen, and shared settings it cannot
        // read.
        write_note(
            &root.join("Restored.md"),
            "restored-id",
            "Restored",
            "Areas",
            "coffee ratio",
        );
        std::fs::create_dir_all(root.join(".helixnotes")).unwrap();
        std::fs::write(root.join(".helixnotes").join("settings.json"), "not json").unwrap();
        assert!(crate::commands::reconcile_bulk_projections(&app, vault).is_err());
        assert_eq!(index.paths_of_note("restored-id").unwrap().len(), 1);
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_resolved_conflict_is_not_called_failed_when_it_cannot_be_indexed() {
        use tauri::Manager;
        let root = scratch("conflict-index-fails");
        let index = Arc::new(
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), Arc::new(MeaningBackend))
                .unwrap(),
        );
        index
            .database
            .lock()
            .unwrap()
            .execute_batch("DROP TABLE notes")
            .unwrap();
        assert!(index.reconcile_from_notes(&root).is_err());
        let state = AppState::new(AppConfig {
            active_vault: Some(root.to_string_lossy().into_owned()),
            ..Default::default()
        });
        *state.semantic_index.lock().unwrap() = Some(index.clone());
        let app = tauri::test::mock_app();
        app.manage(state);
        let conflict = root.join("Plan.sync-conflict-20260913-142233-ABCDEF.md");
        std::fs::write(root.join("Plan.md"), "current").unwrap();
        std::fs::write(&conflict, "conflict").unwrap();

        let said = crate::sync_conflicts::resolve_sync_conflict(
            app.state(),
            conflict.to_string_lossy().into_owned(),
            "conflict".into(),
        );

        assert_eq!(said, Ok(()));
        let plan = std::fs::read_to_string(root.join("Plan.md")).unwrap();
        assert_eq!(plan, "conflict");
        // The app keeps its state when it is dropped.
        *app.state::<AppState>().semantic_index.lock().unwrap() = None;
        drop(index);
        cleanup(root);
    }

    #[test]
    fn overlapping_fills_hold_the_rerun_until_one_completes_alone() {
        let root = scratch("caught-up-overlapping-fills");
        let index =
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), Arc::new(MeaningBackend))
                .unwrap();
        for first_ends_first in [false, true] {
            let first = index.begin_fill(&root);
            let second = index.begin_fill(&root);
            if first_ends_first {
                first.finish();
                second.finish();
            } else {
                second.finish();
                first.finish();
            }
            assert_eq!(
                index.fills_quiet(),
                None,
                "the second may have read the index before the first wrote to it"
            );
            assert!(index.retry_failed_fill());
            assert!(index.fills_quiet().is_some());
        }
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_restore_that_rolls_back_reconciles_what_a_reconcile_meanwhile_dropped() {
        let (root, index, app) =
            deferred_capture("deferred-rolled-back-restore", mid_pass_backend());
        let cards = cards_from_reruns(&index, &app);
        let terminal = crate::commands::restore_and_reconcile(&app, root.to_str().unwrap(), || {
            // The restore moves the matching note aside, and the worker's retry reconciles
            // meanwhile, without the note lock.
            let (kept, aside) = (root.join("Kept.md"), root.join("Kept.restoring"));
            std::fs::rename(&kept, &aside).unwrap();
            index.reconcile_from_notes(&root).unwrap();
            std::fs::rename(&aside, &kept).unwrap();
            Err("Restore failed and was rolled back".into())
        });
        assert!(!terminal.success);
        index.retry_pending().unwrap();
        assert_eq!(
            shown(&cards),
            [("Capture".to_string(), vec!["Kept".to_string()])]
        );
        assert!(waiting(&app).is_empty());
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_check_that_starts_after_a_vault_switch_is_kept_for_its_own_vault() {
        let root = scratch("deferred-switched-before-check");
        let (saved_in, opened) = (root.join("Saved"), root.join("Opened"));
        std::fs::create_dir_all(&saved_in).unwrap();
        std::fs::create_dir_all(&opened).unwrap();
        let capture = saved_in.join("Capture.md");
        write_note(
            &capture,
            "capture-id",
            "Capture",
            "Areas",
            "coffee beans today",
        );
        let index = Arc::new(
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), Arc::new(MeaningBackend))
                .unwrap(),
        );
        // Another vault opened before the capture's check started.
        let app = open_app(opened.to_str().unwrap(), &index);
        let saved_in = saved_in.to_str().unwrap();
        assert!(check_now(&app, saved_in, capture.to_str().unwrap(), "capture-id").is_none());
        assert!(
            waiting(&app).is_empty(),
            "nothing is kept for the open vault"
        );
        assert_eq!(
            listed(&DeferredChecks::load(saved_in)),
            [("capture-id".to_string(), path_text(&capture))]
        );
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_rerun_leaves_its_checks_to_the_pass_that_embeds_notes_saved_since_the_index_caught_up() {
        let backend = mid_pass_backend();
        let (root, index, app) = deferred_capture("deferred-saved-since", backend.clone());
        let cards = cards_from_reruns(&index, &app);
        // Two alike captures saved while the backend is away again.
        backend.available.store(false, Ordering::SeqCst);
        let (first, second) = (root.join("First.md"), root.join("Second.md"));
        for (note, id, title) in [
            (&first, "first-id", "First"),
            (&second, "second-id", "Second"),
        ] {
            write_note(note, id, title, "Areas", "sourdough starter feeding");
            index.note_changed(note).unwrap();
            assert!(check_saved(&app, note, id).is_none());
        }
        backend.available.store(true, Ordering::SeqCst);

        // A rerun that waited its turn runs now, before the pass that embeds them.
        rerun_deferred_checks(&app, |card| cards.lock().unwrap().push(card));
        assert!(shown(&cards).is_empty(), "neither capture is indexed yet");
        assert_eq!(waiting(&app).len(), 3);
        index.retry_pending().unwrap();
        let delivered = shown(&cards);
        assert!(delivered.contains(&("First".to_string(), vec!["Second".to_string()])));
        assert!(delivered.contains(&("Second".to_string(), vec!["First".to_string()])));
        assert!(waiting(&app).is_empty());
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[cfg(unix)]
    #[test]
    fn a_note_without_an_id_never_matches_itself_through_a_vault_link() {
        let root = scratch("similar-no-id-link");
        let (vault, link) = (root.join("Vault"), root.join("Link"));
        std::fs::create_dir_all(&vault).unwrap();
        std::os::unix::fs::symlink(&vault, &link).unwrap();
        std::fs::write(
            vault.join("Capture.md"),
            "---\ntitle: Capture\ncategory: Areas\n---\n\ncoffee beans today\n",
        )
        .unwrap();
        let index =
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), Arc::new(MeaningBackend))
                .unwrap();
        // Indexed through the link, as a reconcile of the vault opened through it lists it, and
        // checked at its resolved path.
        index.note_changed(&link.join("Capture.md")).unwrap();
        index.retry_pending().unwrap();
        let found = crate::similar_notes::check(
            &index,
            vault.to_str().unwrap(),
            vault.join("Capture.md").to_str().unwrap(),
            "",
        )
        .unwrap();
        assert!(found.is_none(), "the note is its own only match");
        drop(index);
        cleanup(root);
    }

    #[cfg(unix)]
    #[test]
    fn a_check_kept_under_another_path_to_the_open_vault_joins_its_list() {
        let root = scratch("deferred-vault-link");
        let (vault, link) = (root.join("Vault"), root.join("Link"));
        std::fs::create_dir_all(&vault).unwrap();
        std::os::unix::fs::symlink(&vault, &link).unwrap();
        let (first, second) = (vault.join("First.md"), vault.join("Second.md"));
        write_note(&first, "first-id", "First", "Areas", "coffee beans today");
        write_note(
            &second,
            "second-id",
            "Second",
            "Areas",
            "coffee ratio notes",
        );
        let index = Arc::new(
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), Arc::new(UnavailableBackend))
                .unwrap(),
        );
        // Saved in the vault at its target, then reopened through the link before the check ran.
        let (vault_text, link_text) = (vault.to_str().unwrap(), link.to_str().unwrap());
        let app = open_app(link_text, &index);
        assert!(check_now(&app, vault_text, first.to_str().unwrap(), "first-id").is_none());
        assert_eq!(waiting(&app).len(), 1, "kept in the open list");
        assert!(check_now(&app, link_text, second.to_str().unwrap(), "second-id").is_none());
        assert_eq!(
            listed(&DeferredChecks::load(vault_text)).len(),
            2,
            "the file keeps both"
        );
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_save_embedded_while_a_check_runs_stops_the_rerun() {
        let backend = mid_pass_backend();
        let (root, index, app) = deferred_capture("deferred-saved-during-check", backend.clone());
        let cards = Mutex::new(Vec::new());
        // While the capture's check embeds, the capture is saved again and the save embedded: the
        // check judged text that is gone, and the queue is empty again when it ends.
        let (saving, capture) = (Arc::downgrade(&index), root.join("Capture.md"));
        *backend.during_embed.lock().unwrap() = Some(Box::new(move || {
            let index = saving.upgrade().unwrap();
            write_note(
                &capture,
                "capture-id",
                "Capture",
                "Areas",
                "coffee beans tomorrow",
            );
            index.note_changed(&capture).unwrap();
            index.retry_pending().unwrap();
        }));
        rerun_deferred_checks(&app, |card| cards.lock().unwrap().push(card));
        assert!(shown(&cards).is_empty(), "the check judged replaced text");
        assert_eq!(waiting(&app).len(), 1);

        rerun_deferred_checks(&app, |card| cards.lock().unwrap().push(card));
        assert_eq!(
            shown(&cards),
            [("Capture".to_string(), vec!["Kept".to_string()])]
        );
        assert!(waiting(&app).is_empty());
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn an_index_replaced_after_a_check_scored_stops_the_rerun() {
        let backend = mid_pass_backend();
        let (root, index, app) = deferred_capture("deferred-replaced-index", backend.clone());
        let cards = Mutex::new(Vec::new());
        // Once the check has scored, settings replace the index, and the capture is saved again
        // and embedded through the replacement: the queue is empty again, and the replaced index
        // never counted the save.
        let (replacing, capture) = (Arc::downgrade(&app), root.join("Capture.md"));
        let database = root.join("semantic.sqlite3");
        crate::similar_notes::AFTER_SCORING.set(Some(Box::new(move || {
            let app = replacing.upgrade().unwrap();
            let next = Arc::new(SemanticIndex::open_at(&database, backend.clone()).unwrap());
            {
                let mut slot = app.semantic_index.lock().unwrap();
                slot.take().unwrap().retire();
                *slot = Some(next.clone());
            }
            write_note(
                &capture,
                "capture-id",
                "Capture",
                "Areas",
                "coffee beans tomorrow",
            );
            next.note_changed(&capture).unwrap();
            next.retry_pending().unwrap();
        })));
        rerun_deferred_checks(&app, |card| cards.lock().unwrap().push(card));
        crate::similar_notes::AFTER_SCORING.set(None);
        assert!(shown(&cards).is_empty(), "the check judged replaced text");
        assert_eq!(waiting(&app).len(), 1);
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn the_worker_retries_a_failed_fill_once_an_interval_until_it_completes() {
        let (root, index, app) =
            deferred_capture("deferred-worker-failed-fill", mid_pass_backend());
        let cards = cards_from_reruns(&index, &app);
        let rename = |from: &str, to: &str| {
            let database = index.database.lock().unwrap();
            database
                .execute(&format!("ALTER TABLE {from} RENAME TO {to}"), [])
                .unwrap();
        };
        // A database error stops a rebuild or reconcile part way.
        rename("notes", "notes_aside");
        assert!(index.rebuild_from_notes(&root).is_err());
        assert_eq!(index.fills_quiet(), None, "the index may be missing notes");
        assert!(index.reconcile_from_notes(&root).is_err());
        assert_eq!(index.fills_quiet(), None, "the index may be missing notes");
        index.owe_caught_up();

        let interval = Duration::from_secs(2);
        index.start_background_with_interval(interval);
        let failed = index.fills_started.load(Ordering::SeqCst);
        for _ in 0..20 {
            index.wake_worker.get().unwrap().send(()).unwrap();
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while index.fills_started.load(Ordering::SeqCst) == failed
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        // Time for the worker to take the other wakes. A slow worker can only make this pass
        // without proving anything, never fail.
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            index.fills_started.load(Ordering::SeqCst),
            failed + 1,
            "one retry for twenty wakes"
        );
        assert!(shown(&cards).is_empty());

        // The retry an interval later completes, and the pass after it reruns the check.
        rename("notes_aside", "notes");
        // The card is delivered before the check leaves the list.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while (shown(&cards).is_empty() || !waiting(&app).is_empty())
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            shown(&cards),
            [("Capture".to_string(), vec!["Kept".to_string()])]
        );
        assert!(waiting(&app).is_empty());
        drop(app);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_rerun_never_holds_the_index_slot_while_it_waits_for_the_config() {
        let root = scratch("deferred-lock-order");
        let vault = root.to_str().unwrap();
        let index = Arc::new(
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), Arc::new(MeaningBackend))
                .unwrap(),
        );
        let app = open_app(vault, &index);
        // As renaming a notebook does: it holds the config while it takes the index slot.
        let config = app.config.lock().unwrap();
        let rerunning = app.clone();
        let rerun = std::thread::spawn(move || rerun_deferred_checks(&rerunning, |_| {}));
        // Time for the rerun to reach the config. A late start can only make this pass without
        // proving anything, never fail.
        std::thread::sleep(Duration::from_millis(200));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut slot_free = false;
        while !slot_free && std::time::Instant::now() < deadline {
            slot_free = app.semantic_index.try_lock().is_ok();
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(config);
        rerun.join().unwrap();
        assert!(slot_free, "the rename would wait for the slot forever");
        drop(app);
        drop(index);
        cleanup(root);
    }

    /// Scores every fixture capture against every fixture note with live embeddinggemma, the
    /// numbers the capture-similarity bar (`similar_notes::SIMILAR_SCORE`) is set from (#9). Run:
    /// `SB_OLLAMA_URL=http://127.0.0.1:11434 pnpm test:rust similarity_calibration -- --ignored --nocapture`
    #[test]
    #[ignore = "needs embeddinggemma on Ollama at SB_OLLAMA_URL; prints the similarity scores"]
    fn similarity_calibration() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../scripts/similarity-fixture.json")).unwrap();
        let url =
            std::env::var("SB_OLLAMA_URL").unwrap_or_else(|_| "http://127.0.0.1:11434".to_string());
        let root = scratch("similarity-calibration");
        let index = SemanticIndex::open_at(
            &root.join("semantic.sqlite3"),
            Arc::new(super::OllamaEmbeddingBackend::new(&url, None).unwrap()),
        )
        .unwrap();
        for (number, note) in fixture["notes"].as_array().unwrap().iter().enumerate() {
            let path = root.join(format!("{number}.md"));
            write_note(
                &path,
                &format!("note-{number}"),
                note["title"].as_str().unwrap(),
                note["category"].as_str().unwrap(),
                note["body"].as_str().unwrap(),
            );
            index.note_changed(&path).unwrap();
        }
        index.retry_pending().unwrap();

        let (mut lowest_duplicate, mut highest_other) = (f32::MAX, f32::MIN);
        for capture in fixture["captures"].as_array().unwrap() {
            // Filed the way the overlay files it: a title field and a body field.
            let filed = crate::hotkey::capture::validate(
                capture["title"].as_str().unwrap(),
                capture["body"].as_str().unwrap(),
            )
            .unwrap();
            let found = index
                .similar(&filed.title, &filed.body, "capture", f32::MIN)
                .unwrap();
            let found: Vec<SearchResult> = found.into_iter().map(|note| note.found).collect();
            let duplicate = capture["duplicateOf"].as_str();
            for note in &found {
                if Some(note.title.as_str()) == duplicate {
                    lowest_duplicate = lowest_duplicate.min(note.score);
                } else {
                    highest_other = highest_other.max(note.score);
                }
            }
            let scores: Vec<String> = found
                .iter()
                .map(|note| format!("{:.3} {}", note.score, note.title))
                .collect();
            println!(
                "{}\n  duplicate of: {}\n  {}",
                filed.title,
                duplicate.unwrap_or("-"),
                scores.join("\n  ")
            );
        }
        println!(
            "lowest duplicate score {lowest_duplicate:.3}; highest score of any other note {highest_other:.3}"
        );
        drop(index);
        cleanup(root);
    }

    #[test]
    fn retrieval_charges_each_note_its_overhead_so_tiny_notes_cannot_overflow_the_prompt() {
        let root = scratch("retrieve-overhead");
        let notes: Vec<_> = (0..4)
            .map(|index| {
                let path = root.join(format!("Tiny {index}.md"));
                write_note(
                    &path,
                    &format!("tiny-{index}"),
                    &format!("Tiny {index}"),
                    "Areas",
                    "coffee",
                );
                path
            })
            .collect();
        let index =
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), Arc::new(MeaningBackend))
                .unwrap();
        for note in &notes {
            index.note_changed(note).unwrap();
        }
        index.retry_pending().unwrap();
        // Each note's first chunk costs 100 on top of its six characters of text.
        let with_overhead =
            |_: &str, text: &str, first: bool| text.chars().count() + if first { 100 } else { 0 };

        let retrieval = index
            .retrieve("mornings", None, 250, with_overhead)
            .unwrap();

        assert_eq!(retrieval.chunks.len(), 2);
        assert_eq!(retrieval.unread.len(), 2);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_replaced_index_refuses_to_retrieve() {
        let root = scratch("retrieve-retired");
        let note = root.join("Coffee.md");
        write_note(&note, "coffee-id", "Coffee", "Areas", "coffee");
        let index =
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), Arc::new(MeaningBackend))
                .unwrap();
        index.note_changed(&note).unwrap();
        index.retry_pending().unwrap();

        // A vault switch retires the old index; a question started before it must not read
        // whatever the shared database holds next.
        index.retire();

        assert!(index.is_retired());
        assert!(index
            .retrieve("mornings", None, usize::MAX, text_only)
            .is_err());
        drop(index);
        cleanup(root);
    }

    #[test]
    fn retrieval_respects_the_category_filter() {
        let root = scratch("retrieve-category");
        let area = root.join("Area.md");
        let project = root.join("Project.md");
        write_note(&area, "area-id", "Area coffee", "Areas", "coffee");
        write_note(
            &project,
            "project-id",
            "Project coffee",
            "Projects",
            "coffee",
        );
        let index =
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), Arc::new(MeaningBackend))
                .unwrap();
        index.note_changed(&area).unwrap();
        index.note_changed(&project).unwrap();
        index.retry_pending().unwrap();

        let retrieval = index
            .retrieve(
                "mornings",
                Some(ParaCategory::Projects),
                usize::MAX,
                text_only,
            )
            .unwrap();

        assert_eq!(retrieval.related_notes, 1);
        assert_eq!(retrieval.chunks[0].title, "Project coffee");
        drop(index);
        cleanup(root);
    }

    #[test]
    fn semantic_search_hides_notes_below_the_confidence_cutoff() {
        let root = scratch("confidence-cutoff");
        let routine = root.join("Routine.md");
        let unrelated = root.join("Unrelated.md");
        write_note(
            &routine,
            "routine-cutoff-id",
            "Daily routine",
            "Areas",
            "I prepare coffee before work.",
        );
        write_note(
            &unrelated,
            "unrelated-cutoff-id",
            "Unrelated note",
            "Areas",
            "Quantum mechanics and particle wave functions.",
        );
        let index =
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), Arc::new(MeaningBackend))
                .unwrap();
        index.note_changed(&routine).unwrap();
        index.note_changed(&unrelated).unwrap();
        index.retry_pending().unwrap();

        let results = index
            .search("how I structure my mornings", None, 10)
            .unwrap();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "Daily routine");
        drop(index);
        cleanup(root);
    }

    #[test]
    fn semantic_search_keeps_relevant_matches_on_embeddinggemmas_score_scale() {
        let root = scratch("model-score-scale");
        let moderate = root.join("Moderate.md");
        let weak = root.join("Weak.md");
        write_note(
            &moderate,
            "moderate-id",
            "Moderate",
            "Areas",
            "moderate concept",
        );
        write_note(&weak, "weak-id", "Weak", "Areas", "weak concept");

        let index =
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), Arc::new(ThresholdBackend))
                .unwrap();
        index.note_changed(&moderate).unwrap();
        index.note_changed(&weak).unwrap();
        index.retry_pending().unwrap();

        let results = index.search("target", None, 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "Moderate");
        drop(index);
        cleanup(root);
    }

    struct RecordingBackend(Mutex<Vec<String>>);

    impl EmbeddingBackend for RecordingBackend {
        fn embed(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>, String> {
            self.0.lock().unwrap().extend(inputs.iter().cloned());
            Ok(inputs.iter().map(|_| vec![1.0, 0.0]).collect())
        }
    }

    #[test]
    fn queries_and_notes_use_embeddinggemmas_retrieval_prompts() {
        let root = scratch("retrieval-prompts");
        let note = root.join("Bread.md");
        write_note(
            &note,
            "bread-id",
            "Sourdough",
            "Resources",
            "A long cold proof.",
        );
        let untitled = root.join("Untitled.md");
        write_note(&untitled, "untitled-id", "", "Resources", "");
        let backend = Arc::new(RecordingBackend(Mutex::new(Vec::new())));
        let index =
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), backend.clone()).unwrap();
        index.note_changed(&note).unwrap();
        index.note_changed(&untitled).unwrap();
        index.retry_pending().unwrap();
        index.search("how to bake bread", None, 10).unwrap();

        let inputs = backend.0.lock().unwrap().clone();
        assert!(inputs.contains(&"title: Sourdough | text: A long cold proof.".to_string()));
        assert!(inputs
            .iter()
            .any(|input| input.starts_with("title: ") && input.ends_with("| text: ")));
        assert_eq!(
            inputs.last().unwrap(),
            "task: search result | query: how to bake bread"
        );
        drop(index);
        cleanup(root);
    }

    #[test]
    fn semantic_search_keeps_title_only_notes_searchable() {
        let root = scratch("title-only");
        let note = root.join("Moderate.md");
        write_note(&note, "title-only-id", "moderate", "Areas", "");

        let index =
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), Arc::new(ThresholdBackend))
                .unwrap();
        index.note_changed(&note).unwrap();
        index.retry_pending().unwrap();

        let results = index.search("target", None, 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "moderate");
        assert!(results[0].snippet.is_empty());
        drop(index);
        cleanup(root);
    }

    #[test]
    fn an_unchanged_indexed_note_is_not_queued_again() {
        let root = scratch("unchanged-requeue");
        let note = root.join("Settled.md");
        write_note(
            &note,
            "settled-id",
            "Settled",
            "Areas",
            "Already embedded text.",
        );
        let database = root.join("semantic.sqlite3");
        let index = SemanticIndex::open_at(&database, Arc::new(ThresholdBackend)).unwrap();
        index.note_changed(&note).unwrap();
        index.retry_pending().unwrap();
        assert_eq!(index.status().unwrap().queued_notes, 0);
        drop(index);

        // Offline now, so anything queued would stay queued and show as waiting.
        let offline = SemanticIndex::open_at(&database, Arc::new(UnavailableBackend)).unwrap();
        offline.note_changed(&note).unwrap();
        let status = offline.status().unwrap();
        assert_eq!((status.indexed_notes, status.queued_notes), (1, 0));

        write_note(&note, "settled-id", "Settled", "Areas", "Edited text.");
        offline.note_changed(&note).unwrap();
        assert_eq!(
            offline.status().unwrap().queued_notes,
            1,
            "a real edit is still queued"
        );
        drop(offline);
        cleanup(root);
    }

    #[test]
    fn an_unavailable_backend_queues_the_note_without_failing_its_change() {
        let root = scratch("offline-queue");
        let note = root.join("Offline.md");
        write_note(
            &note,
            "offline-id",
            "Offline thought",
            "Projects",
            "A thought saved while the desktop is asleep.",
        );
        let index =
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), Arc::new(UnavailableBackend))
                .unwrap();

        assert!(index.note_changed(&note).is_ok());
        assert_eq!(index.status().unwrap().queued_notes, 1);

        drop(index);
        cleanup(root);
    }

    #[test]
    fn queued_work_survives_restart_and_is_embedded_after_recovery() {
        let root = scratch("recovery");
        let note = root.join("Routine.md");
        let database = root.join("semantic.sqlite3");
        write_note(
            &note,
            "recovery-id",
            "Recovered routine",
            "Areas",
            "coffee and stretching happen before I begin work.",
        );
        let available = Arc::new(AtomicBool::new(false));
        let offline = SemanticIndex::open_at(
            &database,
            Arc::new(RecoveringBackend {
                available: available.clone(),
            }),
        )
        .unwrap();
        offline.note_changed(&note).unwrap();
        drop(offline);

        available.store(true, Ordering::SeqCst);
        let recovered =
            SemanticIndex::open_at(&database, Arc::new(RecoveringBackend { available })).unwrap();
        recovered.retry_pending().unwrap();

        assert_eq!(recovered.status().unwrap().queued_notes, 0);
        assert_eq!(
            recovered
                .search("how I structure my mornings", None, 10)
                .unwrap()[0]
                .title,
            "Recovered routine"
        );

        drop(recovered);
        cleanup(root);
    }

    #[test]
    fn the_background_worker_processes_queued_notes_when_the_backend_returns() {
        let root = scratch("background-recovery");
        let note = root.join("Routine.md");
        write_note(
            &note,
            "background-id",
            "Background routine",
            "Areas",
            "coffee before work",
        );
        let available = Arc::new(AtomicBool::new(false));
        let (first_call, first_call_received) = std::sync::mpsc::channel();
        let index = Arc::new(
            SemanticIndex::open_at(
                &root.join("semantic.sqlite3"),
                Arc::new(ObservedRecoveringBackend {
                    available: available.clone(),
                    first_call: Mutex::new(Some(first_call)),
                }),
            )
            .unwrap(),
        );
        let retry_interval = std::time::Duration::from_millis(50);
        index.start_background_with_interval(retry_interval);
        index.note_changed(&note).unwrap();
        first_call_received
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the worker should attempt the queued note while offline");
        available.store(true, Ordering::SeqCst);

        // The next scheduled retry should process the durable queue after recovery. Windows
        // can be heavily loaded, so retain a bounded but generous scheduling window.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while index.status().unwrap().queued_notes != 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        assert_eq!(index.status().unwrap().queued_notes, 0);
        assert_eq!(index.status().unwrap().indexed_notes, 1);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn an_unavailable_backend_is_retried_only_at_the_worker_interval() {
        let root = scratch("background-offline-interval");
        let note = root.join("Offline.md");
        write_note(
            &note,
            "offline-background-id",
            "Offline thought",
            "Projects",
            "A thought saved while the desktop is asleep.",
        );
        let (events, observed_events) = std::sync::mpsc::channel();
        let (release_first_call, first_call_release) = std::sync::mpsc::channel();
        let index = Arc::new(
            SemanticIndex::open_at(
                &root.join("semantic.sqlite3"),
                Arc::new(ObservedUnavailableBackend {
                    events: events.clone(),
                    release_first_call: Mutex::new(Some(first_call_release)),
                }),
            )
            .unwrap(),
        );
        let retry_interval = std::time::Duration::from_millis(200);
        index.start_background_worker(retry_interval, move || {
            let _ = events.send(OfflineWorkerEvent::RetryIntervalElapsed);
        });
        index.note_changed(&note).unwrap();

        // Hold the first attempt inside the backend while the extra wakes are queued. That
        // fixes their ordering without asking the test thread to finish inside a wall-clock
        // window: however slowly the runner schedules this code, all wakes precede the outage.
        assert_eq!(
            observed_events
                .recv_timeout(std::time::Duration::from_secs(30))
                .expect("the external change should wake the semantic worker"),
            OfflineWorkerEvent::BackendCallStarted
        );
        for _ in 0..5 {
            index.note_changed(&note).unwrap();
        }
        release_first_call.send(()).unwrap();

        assert_eq!(
            observed_events
                .recv_timeout(std::time::Duration::from_secs(30))
                .expect("the retry interval should elapse"),
            OfflineWorkerEvent::RetryIntervalElapsed,
            "queued wakes bypassed the retry interval"
        );
        assert_eq!(
            observed_events
                .recv_timeout(std::time::Duration::from_secs(30))
                .expect("the worker should retry when the interval elapses"),
            OfflineWorkerEvent::BackendCallStarted
        );

        drop(index);
        cleanup(root);
    }

    /// Holds every embedding call for `delay`, so a pass has backend time worth measuring.
    struct SlowBackend {
        delay: Duration,
    }

    impl EmbeddingBackend for SlowBackend {
        fn embed(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>, String> {
            std::thread::sleep(self.delay);
            MeaningBackend.embed(inputs)
        }
    }

    /// Reachable, but answers with no vectors at all.
    struct NoVectorsBackend;

    impl EmbeddingBackend for NoVectorsBackend {
        fn embed(&self, _inputs: &[String]) -> Result<Vec<Vec<f32>>, String> {
            Ok(Vec::new())
        }
    }

    fn stage_sum(pass: &super::IndexingPass) -> u64 {
        pass.read_ms + pass.chunk_ms + pass.embed_ms + pass.database_ms
    }

    #[test]
    fn a_pass_records_its_counts_and_stage_times_in_memory_only() {
        let root = scratch("pass-timing");
        let database = root.join("semantic.sqlite3");
        let notes = [
            root.join("Short.md"),
            root.join("Other.md"),
            root.join("Long.md"),
        ];
        write_note(
            &notes[0],
            "short-id",
            "Short",
            "Areas",
            "coffee before work",
        );
        write_note(
            &notes[1],
            "other-id",
            "Other",
            "Projects",
            "a plan for the garden",
        );
        // Longer than one chunk and well short of three, so it is embedded as two.
        let long_body = "x".repeat(CHUNK_CHARACTERS + 500);
        write_note(&notes[2], "long-id", "Long", "Resources", &long_body);
        let delay = Duration::from_millis(10);
        let index = SemanticIndex::open_at(&database, Arc::new(SlowBackend { delay })).unwrap();
        assert_eq!(
            index.status().unwrap().last_pass,
            None,
            "nothing recorded yet"
        );
        for note in &notes {
            index.note_changed(note).unwrap();
        }

        assert!(matches!(
            index.retry_pending().unwrap(),
            super::RetryOutcome::QueueProcessed
        ));

        let status = index.status().unwrap();
        assert_eq!((status.indexed_notes, status.queued_notes), (3, 0));
        let pass = status
            .last_pass
            .expect("a pass that embedded notes is recorded");
        assert_eq!((pass.notes, pass.chunks, pass.stopped), (3, 4, false));
        assert!(
            u128::from(pass.embed_ms) >= 3 * delay.as_millis(),
            "three backend calls, each held for the delay, belong to the Ollama stage: {pass:?}"
        );
        assert!(stage_sum(&pass) <= pass.total_ms, "{pass:?}");
        drop(index);

        let reopened = SemanticIndex::open_at(&database, Arc::new(MeaningBackend)).unwrap();
        assert_eq!(
            reopened.status().unwrap().last_pass,
            None,
            "the record lives in memory, not in the database"
        );
        drop(reopened);
        cleanup(root);
    }

    #[test]
    fn a_pass_that_cannot_use_the_backend_records_that_it_stopped() {
        let backends: [(&str, Arc<dyn EmbeddingBackend>); 2] = [
            ("unavailable", Arc::new(UnavailableBackend)),
            ("no vectors", Arc::new(NoVectorsBackend)),
        ];
        for (label, backend) in backends {
            let root = scratch("pass-stopped");
            let note = root.join("Offline.md");
            write_note(
                &note,
                "offline-id",
                "Offline thought",
                "Projects",
                "A thought saved while the desktop is asleep.",
            );
            let index = SemanticIndex::open_at(&root.join("semantic.sqlite3"), backend).unwrap();
            index.note_changed(&note).unwrap();

            assert!(
                matches!(
                    index.retry_pending().unwrap(),
                    super::RetryOutcome::BackendUnavailable
                ),
                "{label}"
            );

            let status = index.status().unwrap();
            assert_eq!(status.queued_notes, 1, "{label}: the note stays queued");
            let pass = status
                .last_pass
                .unwrap_or_else(|| panic!("{label}: a pass that reached the backend is recorded"));
            assert!(pass.stopped, "{label}: {pass:?}");
            assert_eq!((pass.notes, pass.chunks), (0, 0), "{label}");
            assert!(stage_sum(&pass) <= pass.total_ms, "{label}: {pass:?}");
            assert!(
                index.embedding_outage_reported.load(Ordering::SeqCst),
                "{label}: the next pass of this outage is not logged again"
            );
            drop(index);
            cleanup(root);
        }
    }

    #[test]
    fn only_the_first_empty_pass_of_an_outage_is_logged() {
        let pass = |notes, stopped| super::IndexingPass {
            notes,
            chunks: notes,
            total_ms: 0,
            read_ms: 0,
            chunk_ms: 0,
            embed_ms: 0,
            database_ms: 0,
            stopped,
        };
        assert!(
            super::worth_logging(&pass(0, true), false),
            "the outage's first pass"
        );
        assert!(
            !super::worth_logging(&pass(0, true), true),
            "a repeat while it lasts"
        );
        assert!(
            super::worth_logging(&pass(2, true), true),
            "notes embedded before it stopped"
        );
        assert!(
            super::worth_logging(&pass(2, false), true),
            "a pass through the whole queue"
        );
    }

    #[test]
    fn a_pass_that_sends_nothing_to_the_backend_keeps_the_earlier_record() {
        let root = scratch("pass-nothing-sent");
        let kept = root.join("Kept.md");
        let vanishing = root.join("Vanishing.md");
        write_note(&kept, "kept-id", "Kept", "Areas", "coffee before work");
        write_note(
            &vanishing,
            "vanishing-id",
            "Vanishing",
            "Areas",
            "soon gone",
        );
        let index =
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), Arc::new(MeaningBackend))
                .unwrap();
        index.note_changed(&kept).unwrap();
        index.retry_pending().unwrap();
        let recorded = index
            .status()
            .unwrap()
            .last_pass
            .expect("the first pass is recorded");
        assert_eq!((recorded.notes, recorded.stopped), (1, false));

        // An empty queue.
        assert!(matches!(
            index.retry_pending().unwrap(),
            super::RetryOutcome::QueueProcessed
        ));
        assert_eq!(index.status().unwrap().last_pass.as_ref(), Some(&recorded));

        // A queue whose only note is gone before the pass reads it.
        index.note_changed(&vanishing).unwrap();
        std::fs::remove_file(&vanishing).unwrap();
        index.retry_pending().unwrap();
        let status = index.status().unwrap();
        assert_eq!(status.queued_notes, 0);
        assert_eq!(status.last_pass, Some(recorded));
        drop(index);
        cleanup(root);
    }

    #[test]
    fn the_status_carries_the_last_pass_in_the_shape_settings_reads() {
        let status = |last_pass| super::SemanticStatus {
            indexed_notes: 2,
            queued_notes: 1,
            model: "embeddinggemma".to_string(),
            last_pass,
        };
        let pass = super::IndexingPass {
            notes: 2,
            chunks: 3,
            total_ms: 900,
            read_ms: 10,
            chunk_ms: 20,
            embed_ms: 800,
            database_ms: 60,
            stopped: true,
        };
        assert_eq!(
            serde_json::to_value(status(Some(pass))).unwrap(),
            serde_json::json!({
                "indexedNotes": 2,
                "queuedNotes": 1,
                "model": "embeddinggemma",
                "lastPass": {
                    "notes": 2,
                    "chunks": 3,
                    "totalMs": 900,
                    "readMs": 10,
                    "chunkMs": 20,
                    "embedMs": 800,
                    "databaseMs": 60,
                    "stopped": true,
                },
            })
        );
        assert_eq!(
            serde_json::to_value(status(None)).unwrap()["lastPass"],
            serde_json::Value::Null
        );
    }

    #[test]
    fn rebuilding_uses_markdown_as_truth_and_discards_stale_entries() {
        let root = scratch("rebuild");
        let projects = root.join("Projects");
        let areas = root.join("Areas");
        std::fs::create_dir_all(&projects).unwrap();
        std::fs::create_dir_all(&areas).unwrap();
        let stale = projects.join("Stale.md");
        let current = areas.join("Current.md");
        write_note(&stale, "stale-id", "Stale", "Projects", "old taxes");
        let index =
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), Arc::new(MeaningBackend))
                .unwrap();
        index.note_changed(&stale).unwrap();
        index.retry_pending().unwrap();
        std::fs::remove_file(&stale).unwrap();
        write_note(
            &current,
            "current-id",
            "Current routine",
            "Areas",
            "coffee before work",
        );
        let markdown_before_rebuild = std::fs::read(&current).unwrap();

        index.rebuild_from_notes(&root).unwrap();
        index.retry_pending().unwrap();

        assert_eq!(std::fs::read(&current).unwrap(), markdown_before_rebuild);
        let status = index.status().unwrap();
        assert_eq!(status.indexed_notes, 1);
        assert_eq!(status.queued_notes, 0);
        let results = index
            .search("how I structure my mornings", None, 10)
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "Current routine");

        drop(index);
        cleanup(root);
    }

    #[test]
    fn semantic_results_can_be_scoped_to_one_para_category() {
        let root = scratch("category");
        let projects = root.join("Projects");
        let areas = root.join("Areas");
        std::fs::create_dir_all(&projects).unwrap();
        std::fs::create_dir_all(&areas).unwrap();
        let project = projects.join("Launch.md");
        let area = areas.join("Routine.md");
        write_note(&project, "project-id", "Launch", "Projects", "coffee plan");
        write_note(&area, "area-id", "Routine", "Areas", "coffee ritual");
        let index =
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), Arc::new(MeaningBackend))
                .unwrap();
        index.note_changed(&project).unwrap();
        index.note_changed(&area).unwrap();
        index.retry_pending().unwrap();

        let results = index
            .search(
                "how I structure my mornings",
                Some(crate::vault::para::ParaCategory::Projects),
                10,
            )
            .unwrap();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "Launch");
        drop(index);
        cleanup(root);
    }

    #[test]
    fn editing_replaces_the_old_embedding_instead_of_duplicating_the_note() {
        let root = scratch("edit");
        let note = root.join("Changing.md");
        write_note(&note, "changing-id", "Changing", "Areas", "quarterly taxes");
        let index =
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), Arc::new(MeaningBackend))
                .unwrap();
        index.note_changed(&note).unwrap();
        index.retry_pending().unwrap();
        write_note(
            &note,
            "changing-id",
            "Changing",
            "Areas",
            "coffee before work",
        );
        index.note_changed(&note).unwrap();
        index.retry_pending().unwrap();

        let results = index
            .search("how I structure my mornings", None, 10)
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].score, 1.0);
        assert_eq!(index.status().unwrap().indexed_notes, 1);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn deleting_a_note_removes_its_embeddings_and_pending_work() {
        let root = scratch("delete");
        let note = root.join("Gone.md");
        write_note(&note, "gone-id", "Gone", "Areas", "coffee before work");
        let index =
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), Arc::new(MeaningBackend))
                .unwrap();
        index.note_changed(&note).unwrap();
        index.retry_pending().unwrap();
        index.note_removed(&note).unwrap();

        let status = index.status().unwrap();
        assert_eq!(
            status,
            super::SemanticStatus {
                indexed_notes: 0,
                queued_notes: 0,
                model: "embeddinggemma".to_string(),
                // Timing is not what this test is about; the pass tests below cover it.
                last_pass: status.last_pass.clone(),
            }
        );
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_long_note_can_match_content_beyond_its_first_embedding_chunk() {
        let root = scratch("chunks");
        let note = root.join("Long.md");
        let body = format!("{} coffee before work", "x".repeat(2_000));
        write_note(&note, "long-id", "Long", "Areas", &body);
        let index =
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), Arc::new(MeaningBackend))
                .unwrap();
        index.note_changed(&note).unwrap();
        index.retry_pending().unwrap();

        let results = index
            .search("how I structure my mornings", None, 10)
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].score, 1.0);
        assert!(results[0].snippet.contains("coffee"));
        drop(index);
        cleanup(root);
    }

    #[test]
    fn the_ollama_adapter_batches_inputs_through_the_embedding_endpoint() {
        crate::tls::install_crypto_provider();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 4096];
            let read = stream.read(&mut request).unwrap();
            let request = String::from_utf8_lossy(&request[..read]).to_string();
            let body = r#"{"model":"embeddinggemma","embeddings":[[1.0,0.0],[0.0,1.0]]}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
            request
        });
        let backend = OllamaEmbeddingBackend::new(&format!("http://{address}"), None).unwrap();

        let embeddings = backend
            .embed(&["first".to_string(), "second".to_string()])
            .unwrap();
        let request = server.join().unwrap();

        assert_eq!(embeddings, vec![vec![1.0, 0.0], vec![0.0, 1.0]]);
        assert!(request.starts_with("POST /api/embed "));
        assert!(request.contains("\"model\":\"embeddinggemma\""));
        assert!(request.contains("\"input\":[\"first\",\"second\"]"));
    }

    #[test]
    fn an_embedding_backend_whose_certificate_is_refused_says_so() {
        crate::tls::install_crypto_provider();
        let (server, received) = crate::tls::test_support::self_signed_server();
        let backend =
            OllamaEmbeddingBackend::new(&crate::tls::test_support::localhost_url(server), None)
                .unwrap();

        let error = backend.embed(&["first".to_string()]).unwrap_err();

        assert!(
            error.contains("certificate is not trusted by this computer"),
            "{error}"
        );
        assert!(!error.starts_with("Could not reach"), "{error}");
        assert!(
            !received.try_iter().any(|answered| answered),
            "no text may reach a server whose certificate was refused"
        );
    }

    /// Only Linux can be made to have no system certificates.
    #[cfg(target_os = "linux")]
    #[test]
    fn with_no_system_certificates_embedding_fails_with_the_reason() {
        const TEST: &str =
            "semantic_search::tests::with_no_system_certificates_embedding_fails_with_the_reason";
        if !crate::tls::test_support::in_fresh_process(TEST) {
            crate::tls::test_support::run_without_system_certificates(TEST);
            return;
        }
        crate::tls::install_crypto_provider();
        let backend = OllamaEmbeddingBackend::new("https://localhost:9", None).unwrap();

        let error = backend.embed(&["first".to_string()]).unwrap_err();

        assert!(
            error.starts_with("Could not start the embedding client: "),
            "{error}"
        );
        assert!(!error.contains("builder error"), "{error}");
    }

    #[test]
    fn reconciliation_queues_only_notes_that_changed_while_the_app_was_closed() {
        let root = scratch("reconcile");
        let areas = root.join("Areas");
        std::fs::create_dir_all(&areas).unwrap();
        let unchanged = areas.join("Unchanged.md");
        let changed = areas.join("Changed.md");
        write_note(&unchanged, "unchanged-id", "Unchanged", "Areas", "taxes");
        write_note(&changed, "changed-id", "Changed", "Areas", "taxes");
        let calls = Arc::new(AtomicUsize::new(0));
        let index = SemanticIndex::open_at(
            &root.join("semantic.sqlite3"),
            Arc::new(CountingBackend {
                calls: calls.clone(),
            }),
        )
        .unwrap();
        index.note_changed(&unchanged).unwrap();
        index.note_changed(&changed).unwrap();
        index.retry_pending().unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        write_note(
            &changed,
            "changed-id",
            "Changed",
            "Areas",
            "coffee before work",
        );
        index.reconcile_from_notes(&root).unwrap();

        assert_eq!(index.status().unwrap().queued_notes, 1);
        index.retry_pending().unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(index.status().unwrap().indexed_notes, 2);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_note_that_vanishes_mid_pass_keeps_its_entry_until_the_next_reconcile() {
        let root = scratch("reconcile-vanished");
        let areas = root.join("Areas");
        std::fs::create_dir_all(&areas).unwrap();
        let kept = areas.join("Kept.md");
        let moved = areas.join("Moved.md");
        write_note(&kept, "kept-id", "Kept", "Areas", "taxes");
        write_note(&moved, "moved-id", "Moved", "Areas", "taxes");
        let calls = Arc::new(AtomicUsize::new(0));
        let index = SemanticIndex::open_at(
            &root.join("semantic.sqlite3"),
            Arc::new(CountingBackend {
                calls: calls.clone(),
            }),
        )
        .unwrap();
        index.note_changed(&kept).unwrap();
        index.note_changed(&moved).unwrap();
        index.retry_pending().unwrap();

        // A restore moves the note away after the walk listed it (#144). The restore may
        // still roll back, so this pass keeps the entry; the next one, which walks again,
        // drops it.
        let paths = super::note_paths(&root);
        std::fs::remove_file(&moved).unwrap();
        index.reconcile_paths(&paths).unwrap();
        assert_eq!(index.status().unwrap().indexed_notes, 2);

        index.reconcile_from_notes(&root).unwrap();
        assert_eq!(index.status().unwrap().indexed_notes, 1);
        assert_eq!(index.status().unwrap().queued_notes, 0);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn an_unreadable_note_neither_stops_reconciliation_nor_leaves_the_index() {
        let root = scratch("reconcile-unreadable");
        let areas = root.join("Areas");
        std::fs::create_dir_all(&areas).unwrap();
        let broken = areas.join("Broken.md");
        let later = areas.join("Later.md");
        write_note(&broken, "broken-id", "Broken", "Areas", "taxes");
        let calls = Arc::new(AtomicUsize::new(0));
        let index = SemanticIndex::open_at(
            &root.join("semantic.sqlite3"),
            Arc::new(CountingBackend {
                calls: calls.clone(),
            }),
        )
        .unwrap();
        index.note_changed(&broken).unwrap();
        index.retry_pending().unwrap();

        std::fs::write(&broken, [0xff, 0xfe, 0xfd]).unwrap();
        write_note(&later, "later-id", "Later", "Areas", "coffee");
        index.reconcile_from_notes(&root).unwrap();

        // The unreadable note keeps its entry, and the note after it is still queued.
        assert_eq!(index.status().unwrap().indexed_notes, 1);
        assert_eq!(index.status().unwrap().queued_notes, 1);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn an_unreadable_queued_note_does_not_hold_up_the_rest_of_the_queue() {
        let root = scratch("retry-unreadable");
        let areas = root.join("Areas");
        std::fs::create_dir_all(&areas).unwrap();
        let broken = areas.join("Broken.md");
        let behind = areas.join("Behind.md");
        write_note(&broken, "broken-id", "Broken", "Areas", "taxes");
        write_note(&behind, "behind-id", "Behind", "Areas", "coffee");
        let calls = Arc::new(AtomicUsize::new(0));
        let index = SemanticIndex::open_at(
            &root.join("semantic.sqlite3"),
            Arc::new(CountingBackend {
                calls: calls.clone(),
            }),
        )
        .unwrap();
        index.note_changed(&broken).unwrap();
        index.note_changed(&behind).unwrap();
        std::fs::write(&broken, [0xff, 0xfe, 0xfd]).unwrap();

        index.retry_pending().unwrap();

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(index.status().unwrap().indexed_notes, 1);
        assert_eq!(
            index.status().unwrap().queued_notes,
            1,
            "the unreadable note stays queued"
        );
        drop(index);
        cleanup(root);
    }

    #[test]
    fn rebuild_skips_an_unreadable_note_and_queues_the_notes_after_it() {
        let root = scratch("rebuild-unreadable");
        let areas = root.join("Areas");
        std::fs::create_dir_all(&areas).unwrap();
        let broken = areas.join("Broken.md");
        let later = areas.join("Later.md");
        std::fs::write(&broken, [0xff, 0xfe]).unwrap();
        write_note(&later, "later-id", "Later", "Areas", "coffee");
        let index =
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), Arc::new(MeaningBackend))
                .unwrap();

        index.rebuild_from_notes(&root).unwrap();
        assert_eq!(index.status().unwrap().queued_notes, 1);
        index.retry_pending().unwrap();
        assert_eq!(index.status().unwrap().indexed_notes, 1);

        write_note(&broken, "broken-id", "Broken", "Areas", "taxes");
        index.reconcile_from_notes(&root).unwrap();
        assert_eq!(index.status().unwrap().queued_notes, 1);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn changing_the_embedding_profile_invalidates_incompatible_vectors() {
        let root = scratch("profile-migration");
        let areas = root.join("Areas");
        std::fs::create_dir_all(&areas).unwrap();
        let note = areas.join("Routine.md");
        let database = root.join("semantic.sqlite3");
        write_note(
            &note,
            "profile-id",
            "Routine",
            "Areas",
            "coffee before work",
        );
        let old = SemanticIndex::open_at_with_profile(
            &database,
            Arc::new(MeaningBackend),
            "ollama:retired-model:chunks-v0",
        )
        .unwrap();
        old.note_changed(&note).unwrap();
        old.retry_pending().unwrap();
        drop(old);

        let current = SemanticIndex::open_at(&database, Arc::new(MeaningBackend)).unwrap();
        current.reconcile_from_notes(&root).unwrap();

        assert_eq!(current.status().unwrap().queued_notes, 1);
        assert!(current
            .search("how I structure my mornings", None, 10)
            .unwrap()
            .is_empty());
        current.retry_pending().unwrap();
        assert_eq!(current.status().unwrap().queued_notes, 0);
        assert_eq!(
            current
                .search("how I structure my mornings", None, 10)
                .unwrap()
                .len(),
            1
        );
        drop(current);
        cleanup(root);
    }

    #[test]
    fn a_corrupt_derived_database_is_recreated_from_markdown() {
        let root = scratch("corrupt-database");
        let areas = root.join("Areas");
        std::fs::create_dir_all(&areas).unwrap();
        let note = areas.join("Routine.md");
        let database = root.join("semantic.sqlite3");
        write_note(
            &note,
            "corrupt-id",
            "Routine",
            "Areas",
            "coffee before work",
        );
        std::fs::write(&database, b"this is not a SQLite database").unwrap();

        let index = SemanticIndex::open_at(&database, Arc::new(MeaningBackend)).unwrap();
        index.rebuild_from_notes(&root).unwrap();
        index.retry_pending().unwrap();

        assert_eq!(index.status().unwrap().indexed_notes, 1);
        assert_eq!(
            index
                .search("how I structure my mornings", None, 10)
                .unwrap()[0]
                .title,
            "Routine"
        );
        drop(index);
        cleanup(root);
    }

    fn recorded_schema_version(database: &Path) -> i64 {
        let connection = rusqlite::Connection::open(database).unwrap();
        connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap()
    }

    fn stamp_schema_version(database: &Path, version: i64) {
        let connection = rusqlite::Connection::open(database).unwrap();
        connection
            .pragma_update(None, "user_version", version)
            .unwrap();
    }

    /// Index one note and return the vault root and database path it used.
    fn indexed_vault(label: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let root = scratch(label);
        let areas = root.join("Areas");
        std::fs::create_dir_all(&areas).unwrap();
        let note = areas.join("Routine.md");
        let database = root.join("semantic.sqlite3");
        write_note(&note, "schema-id", "Routine", "Areas", "coffee before work");
        let index = SemanticIndex::open_at(&database, Arc::new(MeaningBackend)).unwrap();
        index.note_changed(&note).unwrap();
        index.retry_pending().unwrap();
        assert_eq!(index.status().unwrap().indexed_notes, 1);
        drop(index);
        (root, database)
    }

    #[test]
    fn a_fresh_database_records_the_schema_version_it_was_created_with() {
        let root = scratch("schema-stamp");
        let database = root.join("semantic.sqlite3");
        let index = SemanticIndex::open_at(&database, Arc::new(MeaningBackend)).unwrap();
        drop(index);

        assert_eq!(
            recorded_schema_version(&database),
            super::SEMANTIC_SCHEMA_VERSION,
            "a database created by this build must declare its own schema version"
        );
        cleanup(root);
    }

    #[test]
    fn a_database_at_the_current_schema_version_is_reopened_with_its_work_intact() {
        let (root, database) = indexed_vault("schema-compatible");

        let reopened = SemanticIndex::open_at(&database, Arc::new(MeaningBackend)).unwrap();

        // Nothing was discarded: reopening a compatible index must not cost the user a rebuild.
        assert_eq!(reopened.status().unwrap().indexed_notes, 1);
        assert_eq!(reopened.status().unwrap().queued_notes, 0);
        assert_eq!(
            reopened
                .search("how I structure my mornings", None, 10)
                .unwrap()
                .len(),
            1
        );
        drop(reopened);
        cleanup(root);
    }

    #[test]
    fn an_unrecognized_schema_version_is_rebuilt_rather_than_reused() {
        let (root, database) = indexed_vault("schema-newer");
        // A newer build wrote this file; its tables may mean something else entirely.
        stamp_schema_version(&database, super::SEMANTIC_SCHEMA_VERSION + 7);

        let reopened = SemanticIndex::open_at(&database, Arc::new(MeaningBackend)).unwrap();

        assert_eq!(
            reopened.status().unwrap().indexed_notes,
            0,
            "derived rows from an unknown schema must not be reused"
        );
        assert_eq!(
            recorded_schema_version(&database),
            super::SEMANTIC_SCHEMA_VERSION,
            "the replacement must declare the version this build actually created"
        );

        // Rebuild recovery: the Markdown is the source of truth, so the index comes back.
        reopened.reconcile_from_notes(&root).unwrap();
        reopened.retry_pending().unwrap();
        assert_eq!(reopened.status().unwrap().indexed_notes, 1);
        assert_eq!(
            reopened
                .search("how I structure my mornings", None, 10)
                .unwrap()
                .len(),
            1
        );
        drop(reopened);
        cleanup(root);
    }

    #[test]
    fn a_database_predating_schema_versioning_is_rebuilt() {
        let (root, database) = indexed_vault("schema-unversioned");
        // Version 0 is what every database written before this contract existed reports.
        stamp_schema_version(&database, 0);

        let reopened = SemanticIndex::open_at(&database, Arc::new(MeaningBackend)).unwrap();

        assert_eq!(reopened.status().unwrap().indexed_notes, 0);
        assert_eq!(
            recorded_schema_version(&database),
            super::SEMANTIC_SCHEMA_VERSION
        );
        reopened.reconcile_from_notes(&root).unwrap();
        reopened.retry_pending().unwrap();
        assert_eq!(reopened.status().unwrap().indexed_notes, 1);
        drop(reopened);
        cleanup(root);
    }

    #[test]
    fn an_incomplete_set_of_derived_tables_is_replaced_not_patched() {
        let (root, database) = indexed_vault("schema-partial");
        {
            // A half-written or half-migrated file: the version says current, the tables do not.
            let connection = rusqlite::Connection::open(&database).unwrap();
            connection.execute_batch("DROP TABLE chunks;").unwrap();
        }

        let reopened = SemanticIndex::open_at(&database, Arc::new(MeaningBackend)).unwrap();

        assert_eq!(reopened.status().unwrap().indexed_notes, 0);
        reopened.reconcile_from_notes(&root).unwrap();
        reopened.retry_pending().unwrap();
        assert_eq!(reopened.status().unwrap().indexed_notes, 1);
        assert_eq!(
            reopened
                .search("how I structure my mornings", None, 10)
                .unwrap()
                .len(),
            1,
            "a replaced database must be able to serve searches again"
        );
        drop(reopened);
        cleanup(root);
    }

    #[test]
    fn a_rebuilt_database_keeps_the_embedding_profile_contract() {
        // Schema version and embedding profile are separate contracts: replacing the file for
        // a schema reason must still record vectors under the profile this build compares.
        let (root, database) = indexed_vault("schema-profile");
        stamp_schema_version(&database, super::SEMANTIC_SCHEMA_VERSION + 1);

        let reopened = SemanticIndex::open_at(&database, Arc::new(MeaningBackend)).unwrap();
        reopened.reconcile_from_notes(&root).unwrap();
        reopened.retry_pending().unwrap();

        drop(reopened);
        // Scoped: Windows refuses to delete a database file while any handle is still open,
        // so the connection has to be gone before `cleanup` removes the directory.
        let profiles: Vec<String> = {
            let connection = rusqlite::Connection::open(&database).unwrap();
            let mut statement = connection
                .prepare("SELECT DISTINCT profile FROM notes")
                .unwrap();
            let profiles = statement
                .query_map([], |row| row.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            profiles
        };
        assert_eq!(profiles, vec![super::EMBEDDING_PROFILE.to_string()]);
        cleanup(root);
    }

    #[test]
    fn a_count_reads_as_a_usize_only_when_it_fits() {
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        let count = |sql: &str| connection.query_row(sql, [], super::read_count);

        assert_eq!(count("SELECT 0").unwrap(), 0);
        assert_eq!(count("SELECT 3").unwrap(), 3);
        // A negative count is an error carrying the value read, never a wrapped huge count.
        assert!(matches!(
            count("SELECT -1"),
            Err(rusqlite::Error::IntegralValueOutOfRange(0, -1))
        ));
    }

    #[test]
    fn content_hashes_keep_the_text_existing_indexes_store() {
        // sha2 0.10's `{:x}` text for each input, as indexes already hold it. `s` hashes to a
        // leading `0` digit and `note-577` to a leading `00` byte, where a lost pad would show.
        for (raw, expected) in [
            (
                "",
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            ),
            (
                "abc",
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            ),
            (
                "s",
                "043a718774c572bd8a25adbeb1bfcd5c0256ae11cecf9f9c3f925d0e52beaf89",
            ),
            (
                "note-577",
                "00511c426017213585bacdb6ebf70bf85a19a39b992d2b7109cd4f3fb7a97aec",
            ),
        ] {
            let hash = super::content_hash(raw);
            assert_eq!(hash, expected, "content_hash({raw:?})");
            assert_eq!(hash.len(), 64);
            assert!(hash
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')));
        }
    }

    // The notes `test-fixtures/deps-semantic040/semantic.sqlite3` was written from, byte for
    // byte, since it stores each one's hash. Spelled with `\n` escapes so a checkout's line
    // endings cannot change them.
    const FIXTURE_COFFEE: &str = "---\nid: fixture-coffee\ntitle: \"Morning coffee\"\ntags: []\npinned: false\ncreated: 2026-10-01T00:00:00Z\nmodified: 2026-10-01T00:00:00Z\ncategory: Areas\n---\n\nI grind the coffee beans before work.\n";
    const FIXTURE_GARDEN: &str = "---\nid: fixture-garden\ntitle: \"Garden plan\"\ntags: []\npinned: false\ncreated: 2026-10-01T00:00:00Z\nmodified: 2026-10-01T00:00:00Z\ncategory: Projects\n---\n\nTomatoes go in the raised bed this spring.\n";
    const FIXTURE_WALK: &str = "---\nid: fixture-walk\ntitle: \"Evening walk\"\ntags: []\npinned: false\ncreated: 2026-10-01T00:00:00Z\nmodified: 2026-10-01T00:00:00Z\ncategory: Areas\n---\n\nA slow walk after dinner clears my head.\n";

    #[test]
    fn an_index_written_before_the_sqlite_update_reopens_with_its_work() {
        let root = scratch("deps-semantic040");
        let areas = root.join("Areas");
        let projects = root.join("Projects");
        std::fs::create_dir_all(&areas).unwrap();
        std::fs::create_dir_all(&projects).unwrap();
        let coffee = areas.join("Coffee.md");
        let garden = projects.join("Garden.md");
        let walk = areas.join("Walk.md");
        std::fs::write(&coffee, FIXTURE_COFFEE).unwrap();
        std::fs::write(&garden, FIXTURE_GARDEN).unwrap();
        std::fs::write(&walk, FIXTURE_WALK).unwrap();

        // Written by rusqlite 0.32.1 and SQLite 3.46.0, with the coffee and garden notes indexed
        // and the walk note queued. Its paths are placeholders, pointed here at this vault.
        let database = root.join("semantic.sqlite3");
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("test-fixtures/deps-semantic040/semantic.sqlite3"),
            &database,
        )
        .unwrap();
        {
            let connection = rusqlite::Connection::open(&database).unwrap();
            for (table, key, path) in [
                ("notes", "id:fixture-coffee", &coffee),
                ("notes", "id:fixture-garden", &garden),
                ("pending_notes", "id:fixture-walk", &walk),
            ] {
                let path = path.to_string_lossy().to_string();
                let updated = connection
                    .execute(
                        &format!("UPDATE {table} SET path = ?1 WHERE note_key = ?2"),
                        rusqlite::params![path, key],
                    )
                    .unwrap();
                assert_eq!(updated, 1, "the fixture's {table} should hold {key}");
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let index = SemanticIndex::open_at(
            &database,
            Arc::new(CountingBackend {
                calls: calls.clone(),
            }),
        )
        .unwrap();
        let status = index.status().unwrap();
        assert_eq!(
            (status.indexed_notes, status.queued_notes),
            (2, 1),
            "the index must be reopened, not rebuilt"
        );

        // Every stored hash still matches its note, so nothing is queued again.
        index.reconcile_from_notes(&root).unwrap();
        assert_eq!(index.notes_queued.load(Ordering::SeqCst), 0);
        let status = index.status().unwrap();
        assert_eq!((status.indexed_notes, status.queued_notes), (2, 1));
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        index.retry_pending().unwrap();
        // Counted before the search, which embeds its query too: only the queued note was sent.
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let status = index.status().unwrap();
        assert_eq!((status.indexed_notes, status.queued_notes), (3, 0));
        // The coffee note's vector is the one the fixture stored.
        let results = index
            .search("how I structure my mornings", None, 10)
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "Morning coffee");
        assert_eq!(results[0].path, coffee.to_string_lossy());
        drop(index);

        assert_eq!(recorded_schema_version(&database), 1);
        cleanup(root);
    }

    #[test]
    #[ignore = "representative-vault latency measurement; run explicitly"]
    fn brute_force_search_latency_for_ten_thousand_notes() {
        const NOTES: usize = 10_000;
        const DIMENSIONS: usize = 768;
        let root = scratch("latency");
        let index = SemanticIndex::open_at(
            &root.join("semantic.sqlite3"),
            Arc::new(FixedSizeBackend {
                dimensions: DIMENSIONS,
            }),
        )
        .unwrap();
        let embedding = super::encode(&{
            let mut value = vec![0.0; DIMENSIONS];
            value[0] = 1.0;
            value
        });
        {
            let mut database = index.database.lock().unwrap();
            let transaction = database.transaction().unwrap();
            for ordinal in 0..NOTES {
                let key = format!("id:benchmark-{ordinal}");
                transaction
                    .execute(
                        "INSERT INTO notes (note_key, path, title, category, content_hash, profile)
                         VALUES (?1, ?2, ?3, 'Resources', 'benchmark', ?4)",
                        rusqlite::params![
                            key,
                            format!("/representative/Resources/Note {ordinal}.md"),
                            format!("Note {ordinal}"),
                            super::EMBEDDING_PROFILE,
                        ],
                    )
                    .unwrap();
                transaction
                    .execute(
                        "INSERT INTO chunks (note_key, ordinal, text, embedding)
                         VALUES (?1, 0, 'representative note', ?2)",
                        rusqlite::params![key, embedding],
                    )
                    .unwrap();
            }
            transaction.commit().unwrap();
        }

        drop(index);
        // Seeded first, then reopened, so the timed searches use the cache an opened vault has.
        let index = Arc::new(
            SemanticIndex::open_at(
                &root.join("semantic.sqlite3"),
                Arc::new(FixedSizeBackend {
                    dimensions: DIMENSIONS,
                }),
            )
            .unwrap(),
        );
        index.start_background();
        let mut timings = Vec::new();
        for _ in 0..5 {
            let started = std::time::Instant::now();
            let results = index.search("representative query", None, 20).unwrap();
            timings.push(started.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(results.len(), 20);
        }
        println!(
            "semantic brute-force benchmark: {NOTES} notes, {DIMENSIONS} dimensions, ms per search {timings:.1?}"
        );
        drop(index);
        cleanup(root);
    }
    // ── #159: the vector cache ranks exactly as the SQL scan, and stays equal to SQLite ──

    /// `(key, path, title, category, chunks)` for one cached note.
    type CacheRow = (String, String, String, Option<String>, Vec<(i64, Vec<f32>)>);

    /// Words map to fixed axes and the title is ignored, so notes with the same body tie
    /// exactly and only their titles order them.
    struct WordAxesBackend;

    impl EmbeddingBackend for WordAxesBackend {
        fn embed(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>, String> {
            const AXES: [&str; 6] = ["coffee", "garden", "budget", "jazz", "river", "chess"];
            Ok(inputs
                .iter()
                .map(|input| {
                    let text = input
                        .split(" | text: ")
                        .last()
                        .unwrap_or(input)
                        .to_lowercase();
                    let mut vector: Vec<f32> = AXES
                        .iter()
                        .map(|axis| text.matches(axis).count() as f32)
                        .collect();
                    vector.push(0.05);
                    vector
                })
                .collect())
        }
    }

    fn cached_snapshot(index: &SemanticIndex) -> Vec<CacheRow> {
        let state = index.cache.state.lock().unwrap();
        let CacheState::Ready(notes) = &*state else {
            panic!("the cache is not ready");
        };
        let mut rows: Vec<_> = notes
            .iter()
            .map(|(key, note)| {
                (
                    key.clone(),
                    note.path.clone(),
                    note.title.clone(),
                    note.category.clone(),
                    note.chunks.clone(),
                )
            })
            .collect();
        rows.sort_by(|left, right| left.0.cmp(&right.0));
        rows
    }

    fn sqlite_snapshot(index: &SemanticIndex) -> Vec<CacheRow> {
        let database = index.database.lock().unwrap();
        let mut rows: Vec<_> = super::load_vectors(&database)
            .unwrap()
            .into_iter()
            .map(|(key, note)| (key, note.path, note.title, note.category, note.chunks))
            .collect();
        rows.sort_by(|left, right| left.0.cmp(&right.0));
        rows
    }

    fn sql_results(
        index: &SemanticIndex,
        query: &str,
        category: Option<ParaCategory>,
        limit: usize,
    ) -> Vec<SearchResult> {
        let query_embedding = index
            .backend
            .embed(&[format!("{}{query}", super::QUERY_PROMPT)])
            .unwrap()
            .pop()
            .unwrap();
        let database = index.database.lock().unwrap();
        let chunks = index
            .score_sql(&database, &query_embedding, category)
            .unwrap();
        super::best_per_note(&database, &chunks, limit).unwrap()
    }

    fn assert_same_results(left: &[SearchResult], right: &[SearchResult]) {
        let shape = |results: &[SearchResult]| {
            results
                .iter()
                .map(|result| {
                    (
                        result.path.clone(),
                        result.title.clone(),
                        result.snippet.clone(),
                        result.score.to_bits(),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(shape(left), shape(right));
    }

    /// A vault whose ranking exercises every rule: several chunks per note with the best one
    /// winning, score ties broken by title across the limit, a note below the cutoff, and two
    /// categories.
    fn ranking_vault(root: &Path) -> Vec<std::path::PathBuf> {
        let long_body = format!("{} river chess chess chess", "filler ".repeat(400));
        let notes = [
            (
                "a",
                "Alpha tie",
                "Areas",
                "coffee coffee budget".to_string(),
            ),
            ("b", "Beta tie", "Areas", "coffee coffee budget".to_string()),
            (
                "c",
                "Gamma tie",
                "Projects",
                "coffee coffee budget".to_string(),
            ),
            ("d", "Long note", "Resources", long_body),
            ("e", "Jazz only", "Areas", "jazz jazz jazz".to_string()),
            (
                "f",
                "Coffee garden",
                "Projects",
                "coffee garden".to_string(),
            ),
        ];
        notes
            .iter()
            .map(|(id, title, category, body)| {
                let path = root.join(format!("{title}.md"));
                write_note(&path, id, title, category, body);
                path
            })
            .collect()
    }

    #[test]
    fn the_cache_ranks_exactly_as_the_sql_scan() {
        let root = scratch("cache-ranking");
        let paths = ranking_vault(&root);
        let index =
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), Arc::new(WordAxesBackend))
                .unwrap();
        for path in &paths {
            index.note_changed(path).unwrap();
        }
        index.retry_pending().unwrap();

        for (query, category, limit) in [
            ("coffee budget", None, 10),
            ("coffee budget", None, 2),
            ("coffee budget", Some(ParaCategory::Areas), 1),
            ("chess and the river", None, 10),
            ("jazz", Some(ParaCategory::Projects), 10),
            ("coffee", None, 0),
        ] {
            let cached = index.search(query, category, limit).unwrap();
            assert!(matches!(
                *index.cache.state.lock().unwrap(),
                CacheState::Ready(_)
            ));
            assert_same_results(&cached, &sql_results(&index, query, category, limit));
        }
        // The winning chunk's text is the snippet: the long note matched on its last chunk.
        let long = index.search("chess and the river", None, 1).unwrap();
        assert_eq!(long[0].title, "Long note");
        assert!(long[0].snippet.contains("chess"));
        // Ties at the limit are broken by title, not by load order.
        let tied = index.search("coffee budget", None, 2).unwrap();
        assert_eq!(
            tied.iter()
                .map(|result| result.title.as_str())
                .collect::<Vec<_>>(),
            ["Alpha tie", "Beta tie"]
        );

        drop(index);
        cleanup(root);
    }

    #[test]
    fn the_cache_stays_equal_to_sqlite_through_every_write() {
        let root = scratch("cache-writes");
        let paths = ranking_vault(&root);
        let database = root.join("semantic.sqlite3");
        let index = SemanticIndex::open_at(&database, Arc::new(WordAxesBackend)).unwrap();
        index.search("coffee", None, 5).unwrap(); // loads the (empty) cache inline
        for path in &paths {
            index.note_changed(path).unwrap();
        }
        index.retry_pending().unwrap();
        assert_eq!(cached_snapshot(&index), sqlite_snapshot(&index));

        // An edited note replaces its chunks.
        write_note(&paths[0], "a", "Alpha tie", "Areas", "garden garden");
        index.note_changed(&paths[0]).unwrap();
        index.retry_pending().unwrap();
        assert_eq!(cached_snapshot(&index), sqlite_snapshot(&index));

        // Another note now at the same path displaces the old identity.
        write_note(&paths[1], "b-replaced", "Beta tie", "Areas", "chess");
        index.note_changed(&paths[1]).unwrap();
        index.retry_pending().unwrap();
        let snapshot = cached_snapshot(&index);
        assert!(snapshot.iter().all(|row| row.0 != "id:b"));
        assert_eq!(snapshot, sqlite_snapshot(&index));

        index.note_removed(&paths[2]).unwrap();
        assert_eq!(cached_snapshot(&index), sqlite_snapshot(&index));

        // A rebuild empties it, and the embeddings that follow refill it.
        index.rebuild_from_notes(&root).unwrap();
        assert!(cached_snapshot(&index).is_empty());
        index.retry_pending().unwrap();
        assert_eq!(cached_snapshot(&index), sqlite_snapshot(&index));
        let before_restart = cached_snapshot(&index);
        drop(index);

        // A restart loads the same cache from disk.
        let reopened = SemanticIndex::open_at(&database, Arc::new(WordAxesBackend)).unwrap();
        reopened.search("coffee", None, 5).unwrap();
        assert_eq!(cached_snapshot(&reopened), before_restart);
        drop(reopened);
        cleanup(root);
    }

    #[test]
    fn a_search_during_the_cache_load_waits_and_returns_everything() {
        let root = scratch("cache-loading");
        let paths = ranking_vault(&root);
        let database = root.join("semantic.sqlite3");
        let seed = SemanticIndex::open_at(&database, Arc::new(WordAxesBackend)).unwrap();
        for path in &paths {
            seed.note_changed(path).unwrap();
        }
        seed.retry_pending().unwrap();
        let expected = seed.search("coffee budget", None, 10).unwrap();
        drop(seed);

        let index = Arc::new(SemanticIndex::open_at(&database, Arc::new(WordAxesBackend)).unwrap());
        // Holding the database keeps the load waiting, so the search starts mid-load.
        let held = index.database.lock().unwrap();
        index.start_cache_load();
        assert!(matches!(
            *index.cache.state.lock().unwrap(),
            CacheState::Loading
        ));
        let searcher = {
            let index = index.clone();
            std::thread::spawn(move || index.search("coffee budget", None, 10))
        };
        std::thread::sleep(Duration::from_millis(50));
        drop(held);
        let found = searcher.join().unwrap().unwrap();
        assert_same_results(&found, &expected);

        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_stalled_load_times_out_and_a_failed_one_falls_back_to_sql() {
        let root = scratch("cache-failure");
        let paths = ranking_vault(&root);
        let index =
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), Arc::new(WordAxesBackend))
                .unwrap();
        for path in &paths {
            index.note_changed(path).unwrap();
        }
        index.retry_pending().unwrap();

        *index.cache.state.lock().unwrap() = CacheState::Loading;
        let started = Instant::now();
        let error = index.search("coffee", None, 10).unwrap_err();
        assert!(error.contains("still loading"), "{error}");
        assert!(started.elapsed() >= super::CACHE_READY_DEADLINE);

        index.finish_loading(CacheState::Failed);
        let fallback = index.search("coffee budget", None, 10).unwrap();
        assert!(matches!(
            *index.cache.state.lock().unwrap(),
            CacheState::Failed
        ));
        assert_same_results(&fallback, &sql_results(&index, "coffee budget", None, 10));
        assert!(!fallback.is_empty());

        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_retired_index_writes_nothing_behind_its_replacement() {
        let root = scratch("cache-retired");
        let paths = ranking_vault(&root);
        let database = root.join("semantic.sqlite3");
        let old = Arc::new(SemanticIndex::open_at(&database, Arc::new(WordAxesBackend)).unwrap());
        old.note_changed(&paths[0]).unwrap();
        old.retry_pending().unwrap();

        old.retire();
        let replacement =
            Arc::new(SemanticIndex::open_at(&database, Arc::new(WordAxesBackend)).unwrap());
        replacement.search("coffee", None, 5).unwrap(); // its cache snapshot
                                                        // The old index's late writes are dropped: nothing lands behind that snapshot.
        old.note_changed(&paths[1]).unwrap();
        old.note_removed(&paths[0]).unwrap();
        old.rebuild_from_notes(&root).unwrap();
        assert!(old
            .embed_pending_text(
                &PreparedNote::from_text(&paths[1], &std::fs::read_to_string(&paths[1]).unwrap()),
                &mut PassTiming::default()
            )
            .unwrap());
        assert_eq!(cached_snapshot(&replacement), sqlite_snapshot(&replacement));
        assert_eq!(replacement.status().unwrap().indexed_notes, 1);
        assert_eq!(replacement.status().unwrap().queued_notes, 0);

        drop(old);
        drop(replacement);
        cleanup(root);
    }

    #[test]
    fn an_obsolete_revision_commits_nothing_and_the_newer_one_stays_queued() {
        let root = scratch("cache-stale-revision");
        let paths = ranking_vault(&root);
        let index =
            SemanticIndex::open_at(&root.join("semantic.sqlite3"), Arc::new(WordAxesBackend))
                .unwrap();
        for path in &paths {
            index.note_changed(path).unwrap();
        }
        index.retry_pending().unwrap();
        index.search("coffee", None, 5).unwrap();

        // The revision a slow worker read, then a newer one queued while it was embedding.
        write_note(&paths[3], "d", "Long note", "Resources", "river");
        let old_revision =
            PreparedNote::from_text(&paths[3], &std::fs::read_to_string(&paths[3]).unwrap());
        index.note_changed(&paths[3]).unwrap();
        write_note(&paths[3], "d", "Long note", "Resources", "river river jazz");
        let newer =
            PreparedNote::from_text(&paths[3], &std::fs::read_to_string(&paths[3]).unwrap());
        index.note_changed(&paths[3]).unwrap();
        let committed = sqlite_snapshot(&index);
        let cached = cached_snapshot(&index);

        assert!(index
            .embed_pending_text(&old_revision, &mut PassTiming::default())
            .unwrap());
        assert_eq!(sqlite_snapshot(&index), committed);
        assert_eq!(cached_snapshot(&index), cached);
        let pending_hash: String = index
            .database
            .lock()
            .unwrap()
            .query_row(
                "SELECT content_hash FROM pending_notes WHERE note_key = 'id:d'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(pending_hash, newer.hash);

        index.retry_pending().unwrap();
        assert_eq!(cached_snapshot(&index), sqlite_snapshot(&index));
        assert_eq!(index.status().unwrap().queued_notes, 0);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn a_load_that_starts_after_the_wait_is_waited_for_not_scanned_around() {
        let root = scratch("cache-load-race");
        let paths = ranking_vault(&root);
        let database = root.join("semantic.sqlite3");
        let seed = SemanticIndex::open_at(&database, Arc::new(WordAxesBackend)).unwrap();
        for path in &paths {
            seed.note_changed(path).unwrap();
        }
        seed.retry_pending().unwrap();
        let expected = seed.search("coffee budget", None, 10).unwrap();
        drop(seed);

        let index = Arc::new(SemanticIndex::open_at(&database, Arc::new(WordAxesBackend)).unwrap());
        let (events, observed) = std::sync::mpsc::channel();
        *index.search_events.lock().unwrap() = Some(events);
        // The search passes its wait while nothing is loading, then blocks on the database. A
        // load begins before it gets the lock, so it finds `Loading` there, and has to wait.
        let held = index.database.lock().unwrap();
        let searcher = {
            let index = index.clone();
            std::thread::spawn(move || index.search("coffee budget", None, 10))
        };
        let within = Duration::from_secs(5);
        assert_eq!(observed.recv_timeout(within).unwrap(), "waited");
        *index.cache.state.lock().unwrap() = CacheState::Loading;
        drop(held);
        // Fails, rather than passing by luck, when a search scans around the load.
        assert_eq!(observed.recv_timeout(within).unwrap(), "saw-loading");
        let loaded = super::load_vectors(&index.database.lock().unwrap()).unwrap();
        index.finish_loading(CacheState::Ready(loaded));
        let found = searcher.join().unwrap().unwrap();
        assert_same_results(&found, &expected);
        assert_eq!(index.sql_scans.load(Ordering::SeqCst), 0);
        drop(index);
        cleanup(root);
    }

    #[test]
    fn switching_away_and_back_retires_the_first_instance() {
        let root = scratch("cache-switch-back");
        let paths = ranking_vault(&root);
        let other = scratch("cache-switch-other");
        let database = root.join("semantic.sqlite3");
        let mut slot = None;

        let first = Arc::new(SemanticIndex::open_at(&database, Arc::new(WordAxesBackend)).unwrap());
        first.note_changed(&paths[0]).unwrap();
        SemanticIndex::replace_in(&mut slot, first.clone());
        let elsewhere = Arc::new(
            SemanticIndex::open_at(&other.join("semantic.sqlite3"), Arc::new(WordAxesBackend))
                .unwrap(),
        );
        SemanticIndex::replace_in(&mut slot, elsewhere.clone());
        let back = Arc::new(SemanticIndex::open_at(&database, Arc::new(WordAxesBackend)).unwrap());
        SemanticIndex::replace_in(&mut slot, back.clone());
        back.search("coffee", None, 5).unwrap();
        let snapshot = cached_snapshot(&back);

        // The first instance's worker finishes its embedding late: it must commit nothing.
        let late = PreparedNote::from_text(&paths[0], &std::fs::read_to_string(&paths[0]).unwrap());
        assert!(first
            .embed_pending_text(&late, &mut PassTiming::default())
            .unwrap());
        assert_eq!(cached_snapshot(&back), snapshot);
        assert_eq!(cached_snapshot(&back), sqlite_snapshot(&back));
        assert!(first.retired.load(Ordering::SeqCst) && elsewhere.retired.load(Ordering::SeqCst));
        assert!(!back.retired.load(Ordering::SeqCst));

        drop((first, elsewhere, back, slot));
        cleanup(root);
        cleanup(other);
    }

    /// Embeds like WordAxesBackend, but holds a query until the test lets it go.
    struct PausedQueryBackend {
        started: Mutex<Sender<()>>,
        release: Mutex<mpsc::Receiver<()>>,
    }

    impl EmbeddingBackend for PausedQueryBackend {
        fn embed(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>, String> {
            if inputs
                .iter()
                .any(|input| input.starts_with(super::QUERY_PROMPT))
            {
                let _ = self.started.lock().unwrap().send(());
                self.release.lock().unwrap().recv().unwrap();
            }
            WordAxesBackend.embed(inputs)
        }
    }

    #[test]
    fn a_search_that_outlives_its_index_reports_a_restart_instead_of_stale_results() {
        let root = scratch("cache-retired-search");
        let paths = ranking_vault(&root);
        let database = root.join("semantic.sqlite3");
        let seed = SemanticIndex::open_at(&database, Arc::new(WordAxesBackend)).unwrap();
        for path in &paths {
            seed.note_changed(path).unwrap();
        }
        seed.retry_pending().unwrap();
        drop(seed);

        let (started, query_started) = mpsc::channel();
        let (release, held_query) = mpsc::channel();
        let old = Arc::new(
            SemanticIndex::open_at(
                &database,
                Arc::new(PausedQueryBackend {
                    started: Mutex::new(started),
                    release: Mutex::new(held_query),
                }),
            )
            .unwrap(),
        );
        let mut slot = None;
        SemanticIndex::replace_in(&mut slot, old.clone());
        let searcher = {
            let old = old.clone();
            std::thread::spawn(move || old.search("coffee budget", None, 10))
        };
        query_started.recv_timeout(Duration::from_secs(5)).unwrap();

        // Settings change while the query embeds; the new index then changes the database.
        let current =
            Arc::new(SemanticIndex::open_at(&database, Arc::new(WordAxesBackend)).unwrap());
        SemanticIndex::replace_in(&mut slot, current.clone());
        current.note_removed(&paths[0]).unwrap();
        release.send(()).unwrap();

        let error = searcher.join().unwrap().unwrap_err();
        assert!(error.contains("restarted"), "{error}");
        assert!(current
            .search("coffee budget", None, 10)
            .unwrap()
            .iter()
            .all(|result| result.title != "Alpha tie"));

        drop((old, current, slot));
        cleanup(root);
    }
}
