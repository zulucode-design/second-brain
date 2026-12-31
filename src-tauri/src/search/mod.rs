pub mod catch_up;
pub mod external;

use crate::types::SearchResult;
use crate::vault::frontmatter;
use crate::vault::operations::helixnotes_dir;
use crate::vault::para::ParaCategory;
use rayon::iter::Either;
use rayon::prelude::*;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
#[cfg(any(windows, test))]
use std::time::Duration;
use tantivy::collector::TopDocs;
use tantivy::directory::MmapDirectory;
#[cfg(test)]
use tantivy::directory::RamDirectory;
use tantivy::query::{BooleanQuery, FuzzyTermQuery, Occur, PhrasePrefixQuery, Query, TermQuery};
use tantivy::schema::*;
use tantivy::tokenizer::{LowerCaser, TextAnalyzer, Token, TokenStream, Tokenizer};
use tantivy::{Index, IndexWriter, TantivyDocument, Term};
use walkdir::WalkDir;

/// Bumped whenever the index schema or tokenizer changes, so the on-disk index is
/// wiped and rebuilt once on the next vault open (the index is derived from the
/// notes, so this never loses data).
///
/// The move from tantivy 0.22 to 0.27 left it unchanged: 0.27 opens the format-6 index
/// that 0.22 wrote and keeps it, and an index it cannot open is wiped and recreated
/// below in `SearchIndex::new`.
const INDEX_SCHEMA_VERSION: &str = "3-reconciliation-fingerprint";

/// Tantivy publishes a commit by atomically replacing its metadata file. Windows can
/// briefly refuse that replacement while another handle is releasing the old file, so
/// retry only that transient condition and keep every other commit failure visible.
#[cfg(any(windows, test))]
const INDEX_COMMIT_ATTEMPTS: usize = 5;
#[cfg(any(windows, test))]
const INDEX_COMMIT_RETRY_WAIT: Duration = Duration::from_millis(25);

#[cfg(any(windows, test))]
fn commit_with_permission_retry(
    mut commit: impl FnMut() -> tantivy::Result<()>,
    mut wait: impl FnMut(Duration),
) -> tantivy::Result<()> {
    for attempt in 1..=INDEX_COMMIT_ATTEMPTS {
        match commit() {
            Ok(()) => return Ok(()),
            Err(tantivy::TantivyError::IoError(error))
                if error.kind() == std::io::ErrorKind::PermissionDenied
                    && attempt < INDEX_COMMIT_ATTEMPTS =>
            {
                wait(INDEX_COMMIT_RETRY_WAIT);
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("the final commit attempt always returns")
}

fn commit_index(writer: &mut IndexWriter) -> Result<(), String> {
    #[cfg(windows)]
    return commit_with_permission_retry(|| writer.commit().map(|_| ()), std::thread::sleep)
        .map_err(|error| error.to_string());

    #[cfg(not(windows))]
    writer
        .commit()
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// The pre-vault-id index location: keyed by a hash of the vault's path, so it was
/// orphaned whenever the vault folder moved. Only used to clean up the stale copy.
fn legacy_path_keyed_index(vault_path: &str) -> Option<std::path::PathBuf> {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(vault_path.as_bytes());
    let key: String = hasher.finalize()[..8]
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect();
    crate::app_dirs::machine_root()
        .ok()
        .map(|d| d.join("search").join(key))
}

/// True for characters in the CJK / Japanese / Korean blocks, which are written
/// without spaces between words. These get uni/bi-gram tokenized so substring
/// search works; everything else keeps the default word-splitting behaviour.
fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x3400..=0x4DBF   // CJK Unified Ideographs Extension A
        | 0x4E00..=0x9FFF // CJK Unified Ideographs (Han)
        | 0x3040..=0x309F // Hiragana
        | 0x30A0..=0x30FF // Katakana
        | 0xAC00..=0xD7AF // Hangul Syllables
        | 0xF900..=0xFAFF // CJK Compatibility Ideographs
        | 0xFF00..=0xFFEF // Halfwidth and Fullwidth Forms
    )
}

/// Tokenize `text` so that CJK runs become overlapping unigrams + bigrams (recall
/// over precision: a query for any substring of a CJK run will match), while runs
/// of other alphanumeric characters become a single word token (same as tantivy's
/// SimpleTokenizer, so Latin/English indexing is unchanged). Lowercasing is applied
/// by a LowerCaser filter in the analyzer, not here.
fn cjk_tokens(text: &str) -> Vec<Token> {
    let mut tokens: Vec<Token> = Vec::new();
    let mut position: usize = 0;
    let mut cjk_run: Vec<(usize, char)> = Vec::new();
    let mut word = String::new();
    let mut word_start: usize = 0;

    macro_rules! flush_word {
        () => {{
            if !word.is_empty() {
                let len = word.len();
                tokens.push(Token {
                    offset_from: word_start,
                    offset_to: word_start + len,
                    position,
                    text: std::mem::take(&mut word),
                    position_length: 1,
                });
                position += 1;
            }
        }};
    }
    macro_rules! flush_cjk {
        () => {{
            let n = cjk_run.len();
            for i in 0..n {
                let (off, ch) = cjk_run[i];
                tokens.push(Token {
                    offset_from: off,
                    offset_to: off + ch.len_utf8(),
                    position,
                    text: ch.to_string(),
                    position_length: 1,
                });
                position += 1;
            }
            for i in 0..n.saturating_sub(1) {
                let (off1, c1) = cjk_run[i];
                let (off2, c2) = cjk_run[i + 1];
                let mut s = String::with_capacity(c1.len_utf8() + c2.len_utf8());
                s.push(c1);
                s.push(c2);
                tokens.push(Token {
                    offset_from: off1,
                    offset_to: off2 + c2.len_utf8(),
                    position,
                    text: s,
                    position_length: 1,
                });
                position += 1;
            }
            cjk_run.clear();
        }};
    }

    for (offset, c) in text.char_indices() {
        if is_cjk(c) {
            flush_word!();
            cjk_run.push((offset, c));
        } else if c.is_alphanumeric() {
            flush_cjk!();
            if word.is_empty() {
                word_start = offset;
            }
            word.push(c);
        } else {
            flush_cjk!();
            flush_word!();
        }
    }
    flush_cjk!();
    flush_word!();
    let _ = position; // the final flush increments position but nothing reads it after
    tokens
}

/// A pre-computed token stream (all tokens collected up front by `cjk_tokens`).
struct PreTokenizedStream {
    tokens: Vec<Token>,
    idx: usize,
}

impl TokenStream for PreTokenizedStream {
    fn advance(&mut self) -> bool {
        if self.idx < self.tokens.len() {
            self.idx += 1;
            true
        } else {
            false
        }
    }
    fn token(&self) -> &Token {
        &self.tokens[self.idx - 1]
    }
    fn token_mut(&mut self) -> &mut Token {
        &mut self.tokens[self.idx - 1]
    }
}

#[derive(Clone)]
struct CjkTokenizer;

impl Tokenizer for CjkTokenizer {
    type TokenStream<'a> = PreTokenizedStream;
    fn token_stream<'a>(&'a mut self, text: &'a str) -> PreTokenizedStream {
        PreTokenizedStream {
            tokens: cjk_tokens(text),
            idx: 0,
        }
    }
}

pub struct SearchIndex {
    index: Index,
    writer: Mutex<Option<IndexWriter>>,
    /// Rebuilds begun so far. One that failed may have emptied the index, so whoever is
    /// filling it must start over.
    rebuilds: AtomicUsize,
    /// How often bringing the whole index up to date failed or left notes out.
    pub(crate) incomplete_runs: AtomicUsize,
    #[allow(dead_code)]
    schema: Schema,
    path_field: Field,
    title_field: Field,
    body_field: Field,
    tags_field: Field,
    fingerprint_field: Field,
}

/// A note read for indexing, with the fingerprint its file had just before the read.
struct ReadNote {
    path: String,
    category: Option<ParaCategory>,
    fingerprint: String,
    document: TantivyDocument,
}

/// A note that is on disk but could not be read.
struct UnreadableNote {
    path: String,
    error: String,
}

/// A note whose indexed entry is missing or no longer matches the file.
#[derive(Clone)]
struct StaleNote {
    path: String,
    len: u64,
}

/// What separates the index from the vault.
#[derive(Default)]
struct Changes {
    removals: Vec<String>,
    upserts: Vec<StaleNote>,
}

/// Most notes, and most bytes, read into memory before they are handed to the index.
const BATCH_NOTES: usize = 256;
const BATCH_BYTES: u64 = 16 * 1024 * 1024;

pub(crate) fn is_missing(error: &walkdir::Error) -> bool {
    error
        .io_error()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

/// Whether nothing is at `path`, as opposed to something that cannot be looked at now.
fn is_gone(path: &str) -> bool {
    fs::metadata(path).is_err_and(|error| is_absent(&error))
}

/// Whether `error`, from reaching a path, says nothing is there: the entry is missing, or what
/// is above it is no longer a folder. One test, so all who ask agree on what is gone.
pub(crate) fn is_absent(error: &std::io::Error) -> bool {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    matches!(error.kind(), NotFound | NotADirectory)
}

/// Split `notes` so that one batch never holds more than [`BATCH_NOTES`] or, unless a single
/// note is larger, [`BATCH_BYTES`].
fn batches(notes: &[StaleNote]) -> Vec<&[StaleNote]> {
    let mut batches = Vec::new();
    let mut start = 0;
    let mut bytes = 0;
    for (index, note) in notes.iter().enumerate() {
        if index > start && (index - start == BATCH_NOTES || bytes + note.len > BATCH_BYTES) {
            batches.push(&notes[start..index]);
            start = index;
            bytes = 0;
        }
        bytes += note.len;
    }
    if start < notes.len() {
        batches.push(&notes[start..]);
    }
    batches
}

struct SearchSchema {
    schema: Schema,
    path_field: Field,
    title_field: Field,
    body_field: Field,
    tags_field: Field,
    fingerprint_field: Field,
}

/// A cheap, comparable stand-in for a note's content: its size and modification time,
/// encoded so two notes that changed can never collide with one that didn't. Reconciling
/// the index against the vault compares this instead of re-reading and re-parsing every
/// file, which is the whole saving — see `SearchIndex::reconcile`.
///
/// Stored as a string on the document rather than as separate numeric fields: it is never
/// queried or sorted on, only compared for equality against a freshly computed one, so a
/// single opaque field is simpler than two and just as sufficient.
fn content_fingerprint(metadata: &std::fs::Metadata) -> String {
    let nanos = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    format!("{}:{nanos}", metadata.len())
}

/// Whether walking the vault now would find `path` as a note, spelled exactly like this: on
/// Windows a note renamed only in case still answers to its old name.
fn is_note_now(path: &str, vault_root: &Path) -> std::io::Result<bool> {
    let path = Path::new(path);
    let relative = match path.strip_prefix(vault_root) {
        Ok(relative)
            if path.extension().and_then(|x| x.to_str()) == Some("md")
                && !is_ignored_by_index(path, vault_root) =>
        {
            relative
        }
        _ => return Ok(false),
    };
    let walked = || {
        Ok(fs::symlink_metadata(path)?.is_file()
            && fs::canonicalize(path)? == fs::canonicalize(vault_root)?.join(relative))
    };
    walked().or_else(|error| {
        if is_absent(&error) {
            Ok(false)
        } else {
            Err(error)
        }
    })
}

/// Whether `path` sits in a part of the vault the index ignores.
///
/// Hidden entries are not notes: `.helixnotes` is machine-local state, and a dot-prefixed
/// name is a scratch file, an editor lock, or a folder the user hid on purpose. Both the
/// full rebuild and the watcher consult this, because if they disagreed a note indexed
/// live would silently vanish at the next open — the index would depend on which route
/// last touched it. The folders above the vault say nothing about its notes.
pub(crate) fn is_ignored_by_index(path: &Path, vault_path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(vault_path) else {
        // Outside the vault entirely; nothing in the index can describe it.
        return true;
    };
    relative.components().any(|component| {
        matches!(component, std::path::Component::Normal(name)
            if crate::vault::operations::is_hidden(Path::new(&*name.to_string_lossy())))
    })
}

fn build_search_schema() -> SearchSchema {
    let mut schema_builder = Schema::builder();
    let path_field = schema_builder.add_text_field("path", STRING | STORED);
    let cjk_indexing = TextFieldIndexing::default()
        .set_tokenizer("cjk")
        .set_index_option(IndexRecordOption::WithFreqsAndPositions);
    let cjk_text = TextOptions::default().set_indexing_options(cjk_indexing.clone());
    let cjk_text_stored = cjk_text.clone().set_stored();
    let title_field = schema_builder.add_text_field("title", cjk_text_stored.clone());
    let body_field = schema_builder.add_text_field("body", cjk_text);
    let tags_field = schema_builder.add_text_field("tags", cjk_text_stored);
    let fingerprint_field = schema_builder.add_text_field("fingerprint", STRING | STORED);

    SearchSchema {
        schema: schema_builder.build(),
        path_field,
        title_field,
        body_field,
        tags_field,
        fingerprint_field,
    }
}

/// Delete the folder of a search index, if it is there.
fn drop_index(folder: &Path) {
    // guard-allow weakened-guard: the attribute gives the reason, and fails once the call is gone
    #[expect(
        clippy::disallowed_methods,
        reason = "an index is made from the notes and rebuilt"
    )]
    let _ = fs::remove_dir_all(folder);
}

impl SearchIndex {
    pub fn new(vault_path: &str) -> Result<Self, String> {
        let fields = build_search_schema();
        let schema = fields.schema.clone();

        let index = {
            // No in-vault fallback: an index inside a synced vault is the situation this
            // whole layout exists to prevent, so a machine with nowhere to put it fails
            // loudly instead.
            let base = crate::machine_local::search_dir(std::path::Path::new(vault_path))?;
            let index_dir = base.join("index");
            let version_path = base.join("version");

            // Drop indexes left at the two earlier locations. The index is derived from
            // the notes, so discarding it costs one rebuild and nothing else.
            let hn = helixnotes_dir(vault_path);
            drop_index(&hn.join("search_index"));
            let _ = fs::remove_file(hn.join("search_index.version"));
            if let Some(legacy) = legacy_path_keyed_index(vault_path) {
                drop_index(&legacy);
            }

            // One-time wipe when the schema/tokenizer version changes; rebuild() repopulates.
            let version_ok = fs::read_to_string(&version_path)
                .map(|v| v.trim() == INDEX_SCHEMA_VERSION)
                .unwrap_or(false);
            if !version_ok {
                drop_index(&index_dir);
            }
            fs::create_dir_all(&index_dir).map_err(|e| e.to_string())?;
            let dir = MmapDirectory::open(&index_dir).map_err(|e| e.to_string())?;
            let idx = match Index::open_or_create(dir, schema.clone()) {
                Ok(idx) => idx,
                Err(_) => {
                    // Schema mismatch (older index) or corruption: wipe and recreate.
                    drop_index(&index_dir);
                    fs::create_dir_all(&index_dir).map_err(|e| e.to_string())?;
                    let dir = MmapDirectory::open(&index_dir).map_err(|e| e.to_string())?;
                    Index::open_or_create(dir, schema.clone()).map_err(|e| e.to_string())?
                }
            };
            let _ = crate::durable::replace(
                &version_path,
                INDEX_SCHEMA_VERSION.as_bytes(),
                crate::durable::Mode::Shared,
            );
            idx
        };

        Self::from_index(index, fields)
    }

    fn from_index(index: Index, fields: SearchSchema) -> Result<Self, String> {
        index.tokenizers().register(
            "cjk",
            TextAnalyzer::builder(CjkTokenizer)
                .filter(LowerCaser)
                .build(),
        );

        let heap_size = 50_000_000;

        let writer = index.writer(heap_size).map_err(|e| e.to_string())?;

        Ok(Self {
            index,
            writer: Mutex::new(Some(writer)),
            rebuilds: AtomicUsize::new(0),
            incomplete_runs: AtomicUsize::new(0),
            schema: fields.schema,
            path_field: fields.path_field,
            title_field: fields.title_field,
            body_field: fields.body_field,
            tags_field: fields.tags_field,
            fingerprint_field: fields.fingerprint_field,
        })
    }

    #[cfg(test)]
    pub(crate) fn new_in_memory() -> Result<Self, String> {
        let fields = build_search_schema();
        let index = Index::open_or_create(RamDirectory::create(), fields.schema.clone())
            .map_err(|error| error.to_string())?;
        Self::from_index(index, fields)
    }

    /// One that fails every change.
    #[cfg(test)]
    pub(crate) fn without_writer() -> Self {
        let search = Self::new_in_memory().unwrap();
        *search.writer.lock().unwrap() = None;
        search
    }

    /// Read `path` and build its document. Every write path goes through here, so the
    /// fingerprint that makes reconciliation possible is never something a caller could
    /// forget to set.
    fn read(&self, path: &str) -> Result<ReadNote, String> {
        // Metadata read before content, not after: if the file changes in the gap between
        // the two calls, this ordering records a fingerprint for bytes at least as old as
        // what gets indexed, so the mismatch is self-correcting on the next reconcile. The
        // other order could record a fingerprint newer than what was actually read, which
        // would look settled forever even though the index holds stale content.
        let metadata = fs::metadata(path).map_err(|error| error.to_string())?;
        let fingerprint = content_fingerprint(&metadata);
        let raw = fs::read_to_string(path).map_err(|error| error.to_string())?;
        let filename = Path::new(path)
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        let (meta, content) = frontmatter::parse_note(&raw, &filename);

        let mut document = TantivyDocument::new();
        document.add_text(self.path_field, path);
        document.add_text(self.title_field, &meta.title);
        document.add_text(self.body_field, &content);
        document.add_text(self.tags_field, meta.tags.join(" "));
        document.add_text(self.fingerprint_field, &fingerprint);
        Ok(ReadNote {
            path: path.to_string(),
            category: meta.category,
            fingerprint,
            document,
        })
    }

    /// Replace the entry for a note that was read before the writer lock was taken.
    ///
    /// Another writer may have held the lock since, so the file is checked again under it:
    /// an older read must not replace a newer entry, and a note deleted in between must not
    /// come back. False when the note changed and cannot be read now; its entry is kept.
    fn put(&self, writer: &IndexWriter, note: ReadNote) -> Result<bool, String> {
        let term = Term::from_field_text(self.path_field, &note.path);
        let current = match fs::metadata(&note.path) {
            Ok(metadata) if content_fingerprint(&metadata) == note.fingerprint => Some(note),
            _ => match self.read(&note.path) {
                Ok(newer) => Some(newer),
                Err(_) if is_gone(&note.path) => None,
                Err(_) => return Ok(false),
            },
        };
        writer.delete_term(term);
        if let Some(note) = current {
            writer
                .add_document(note.document)
                .map_err(|error| error.to_string())?;
        }
        Ok(true)
    }

    /// Hand notes to the index without publishing them; [`Self::commit`] does that. Returns
    /// the notes that changed since and could not be read again.
    ///
    /// A removal is checked again too: a note that is back since may have a newer entry. It
    /// keeps that entry and is returned, as is a path that cannot be checked.
    fn stage(
        &self,
        vault_path: &str,
        removals: &[String],
        notes: Vec<ReadNote>,
    ) -> Result<Vec<String>, String> {
        let guard = self.writer.lock().map_err(|error| error.to_string())?;
        let writer = guard.as_ref().ok_or("Writer not available")?;
        let mut left_out = Vec::new();
        for path in removals {
            match is_note_now(path, Path::new(vault_path)) {
                Ok(false) => {
                    writer.delete_term(Term::from_field_text(self.path_field, path));
                }
                Ok(true) | Err(_) => left_out.push(path.clone()),
            }
        }
        for note in notes {
            let path = note.path.clone();
            if !self.put(writer, note)? {
                left_out.push(path);
            }
        }
        Ok(left_out)
    }

    fn commit(&self) -> Result<(), String> {
        let mut guard = self.writer.lock().map_err(|error| error.to_string())?;
        commit_index(guard.as_mut().ok_or("Writer not available")?)
    }

    /// Read a batch in parallel, keeping the notes that could not be read apart: one bad file
    /// must not keep every other note out of search.
    fn read_batch(&self, batch: &[StaleNote]) -> (Vec<ReadNote>, Vec<UnreadableNote>) {
        batch
            .par_iter()
            .map(|note| {
                self.read(&note.path).map_err(|error| {
                    log::warn!("A note could not be read for the search index: {error}");
                    UnreadableNote {
                        path: note.path.clone(),
                        error,
                    }
                })
            })
            .partition_map(|read| match read {
                Ok(note) => Either::Left(note),
                Err(unreadable) => Either::Right(unreadable),
            })
    }

    /// Index `notes` without publishing them, and return those that could not be read.
    fn index_all(&self, vault_path: &str, notes: &[StaleNote]) -> Result<Vec<String>, String> {
        let mut left_out = Vec::new();
        for batch in batches(notes) {
            let (read, unreadable) = self.read_batch(batch);
            let (gone, unreadable): (Vec<String>, Vec<String>) = unreadable
                .into_iter()
                .map(|note| note.path)
                .partition(|path| is_gone(path));
            left_out.extend(self.stage(vault_path, &gone, read)?);
            left_out.extend(unreadable);
        }
        Ok(left_out)
    }

    /// Make a background pass that is still running compare the whole vault again.
    pub(crate) fn compare_again(&self) {
        self.rebuilds.fetch_add(1, Ordering::SeqCst);
    }

    /// Index every note anew. Returns the notes, and the folders, that could not be read, which
    /// search leaves out. A vault that cannot be listed at all keeps its index.
    pub fn rebuild(&self, vault_path: &str) -> Result<Vec<String>, String> {
        self.count_incomplete(self.index_anew(vault_path))
    }

    fn count_incomplete(
        &self,
        outcome: Result<Vec<String>, String>,
    ) -> Result<Vec<String>, String> {
        if !matches!(&outcome, Ok(left_out) if left_out.is_empty()) {
            self.incomplete_runs.fetch_add(1, Ordering::SeqCst);
        }
        outcome
    }

    fn index_anew(&self, vault_path: &str) -> Result<Vec<String>, String> {
        let mut writer_guard = self.writer.lock().map_err(|e| e.to_string())?;
        let writer = writer_guard.as_mut().ok_or("Writer not available")?;

        fs::read_dir(vault_path).map_err(|error| error.to_string())?;
        self.compare_again();
        // Notes handed over but not committed yet would outlive the deletion and show twice.
        commit_index(writer)?;
        writer.delete_all_documents().map_err(|e| e.to_string())?;
        let mut left_out = Vec::new();

        let vault_root = Path::new(vault_path);

        for entry in WalkDir::new(vault_path)
            .into_iter()
            .filter_entry(|e| !is_ignored_by_index(e.path(), vault_root))
        {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) if is_missing(&error) => continue,
                Err(error) => {
                    let folder = error.path().unwrap_or(vault_root);
                    left_out.push(folder.to_string_lossy().to_string());
                    continue;
                }
            };
            if !entry.file_type().is_file()
                || entry.path().extension().and_then(|x| x.to_str()) != Some("md")
            {
                continue;
            }
            let path_str = entry.path().to_string_lossy().to_string();
            match self.read(&path_str) {
                Ok(note) => {
                    let _ = writer.add_document(note.document);
                }
                Err(_) if is_gone(&path_str) => {}
                Err(_) => left_out.push(path_str),
            }
        }

        commit_index(writer)?;
        Ok(left_out)
    }

    pub fn index_note(&self, path: &str) -> Result<(), String> {
        let note = self.read(path)?;

        let mut writer_guard = self.writer.lock().map_err(|e| e.to_string())?;
        let writer = writer_guard.as_mut().ok_or("Writer not available")?;

        if !self.put(writer, note)? {
            return Err("The note changed and could not be read again".to_string());
        }

        commit_index(writer)?;
        Ok(())
    }

    pub fn remove_note(&self, path: &str) -> Result<(), String> {
        let mut writer_guard = self.writer.lock().map_err(|e| e.to_string())?;
        let writer = writer_guard.as_mut().ok_or("Writer not available")?;
        let term = tantivy::Term::from_field_text(self.path_field, path);
        writer.delete_term(term);
        commit_index(writer)?;
        Ok(())
    }

    /// Apply a complete path mutation in one Tantivy commit.
    ///
    /// Upserts are read before the writer is touched, so a filesystem/read error leaves
    /// the existing index unchanged. Each upsert path is deleted before its replacement
    /// document is added, and all removals/additions become visible together.
    pub fn apply_note_changes(
        &self,
        remove_paths: &[String],
        upsert_paths: &[String],
    ) -> Result<(), String> {
        let mut notes = Vec::with_capacity(upsert_paths.len());
        for path in upsert_paths {
            notes.push(self.read(path)?);
        }

        let mut writer_guard = self.writer.lock().map_err(|error| error.to_string())?;
        let writer = writer_guard.as_mut().ok_or("Writer not available")?;
        for path in remove_paths {
            writer.delete_term(Term::from_field_text(self.path_field, path));
        }
        for note in notes {
            if !self.put(writer, note)? {
                return Err("A note changed and could not be read again".to_string());
            }
        }
        commit_index(writer)
    }

    /// Every indexed path that sits inside any of `directories`.
    ///
    /// `path` is a `STRING` field, so there is no prefix term to delete by and the stored
    /// values are scanned instead. Every directory in a batch is matched in that single
    /// pass: a sync burst can delete thousands of paths at once, and scanning the index
    /// once per path would turn one flush into thousands of full scans.
    pub fn indexed_paths_under_any(&self, directories: &[String]) -> Result<Vec<String>, String> {
        if directories.is_empty() {
            return Ok(Vec::new());
        }
        let prefixes: Vec<String> = directories
            .iter()
            .map(|directory| {
                let mut prefix = directory.clone();
                if !prefix.ends_with(std::path::MAIN_SEPARATOR) {
                    prefix.push(std::path::MAIN_SEPARATOR);
                }
                prefix
            })
            .collect();
        let mut paths = Vec::new();
        self.for_each_indexed_document(|document| {
            if let Some(value) = document
                .get_first(self.path_field)
                .and_then(|value| value.as_str())
            {
                if prefixes.iter().any(|prefix| value.starts_with(prefix)) {
                    paths.push(value.to_string());
                }
            }
        })?;
        Ok(paths)
    }

    /// Visit every live document in the index once, in one pass over each segment's store.
    ///
    /// The three callers below each want a different projection of the same documents —
    /// paths under a prefix, paths missing on disk, path-to-fingerprint pairs — so the
    /// walk itself lives here once rather than three times.
    fn for_each_indexed_document(
        &self,
        mut visit: impl FnMut(&TantivyDocument),
    ) -> Result<(), String> {
        let reader = self.index.reader().map_err(|error| error.to_string())?;
        let searcher = reader.searcher();
        for segment in searcher.segment_readers() {
            // One cached block: this walks each document once in order, so a larger
            // cache would hold blocks that are never read again.
            let store = segment
                .get_store_reader(1)
                .map_err(|error| error.to_string())?;
            for doc_id in segment.doc_ids_alive() {
                let document: TantivyDocument =
                    store.get(doc_id).map_err(|error| error.to_string())?;
                visit(&document);
            }
        }
        Ok(())
    }

    /// Every indexed path whose file is no longer on disk.
    ///
    /// The watcher normally learns of a removal from the event that reports it, but a
    /// folder renamed on Windows arrives as the new path only — the old one is never
    /// reported, so nothing would otherwise retire those entries and search would return
    /// two hits per note, one pointing at a file that no longer exists. Scanning for
    /// entries the filesystem no longer backs repairs that without needing the old path.
    pub fn indexed_paths_missing_on_disk(&self) -> Result<Vec<String>, String> {
        let mut missing = Vec::new();
        self.for_each_indexed_document(|document| {
            if let Some(value) = document
                .get_first(self.path_field)
                .and_then(|value| value.as_str())
            {
                if is_gone(value) {
                    missing.push(value.to_string());
                }
            }
        })?;
        Ok(missing)
    }

    /// Every indexed path with its stored fingerprint, read back in one pass. The
    /// counterpart `reconcile` compares against, rather than re-deriving from a search.
    fn indexed_fingerprints(&self) -> Result<std::collections::HashMap<String, String>, String> {
        let mut fingerprints = std::collections::HashMap::new();
        self.for_each_indexed_document(|document| {
            let path = document
                .get_first(self.path_field)
                .and_then(|value| value.as_str());
            let fingerprint = document
                .get_first(self.fingerprint_field)
                .and_then(|value| value.as_str());
            if let (Some(path), Some(fingerprint)) = (path, fingerprint) {
                fingerprints.insert(path.to_string(), fingerprint.to_string());
            }
        })?;
        Ok(fingerprints)
    }

    /// Bring the index up to date with the vault by comparing what's already indexed
    /// against what's on disk, touching only what differs.
    ///
    /// `rebuild` re-reads and re-parses every note in the vault, which is the correct
    /// thing to do when the index cannot be trusted (schema changes, corruption) but is
    /// wasted work on an ordinary open, where the overwhelming majority of notes are
    /// exactly as they were last time. Reconciling instead means: read metadata for every
    /// on-disk note (cheap — no file content is touched), read every stored fingerprint
    /// back out of the index (one pass over the store, also no content), and only for a
    /// path whose fingerprint differs — new, edited, or absent from one side — do the
    /// actual read-and-parse that `read` requires.
    ///
    /// A document with no fingerprint at all (written by a binary built before this
    /// existed) compares unequal to anything and so is always treated as changed; the
    /// schema-version bump that shipped alongside this forces exactly one such index-wide
    /// mismatch, which is indistinguishable in cost from — and produces the identical
    /// result as — the `rebuild` this replaces, without needing a special first-run case.
    ///
    /// Fails safe: any error scanning the vault or the index falls back to a full
    /// `rebuild`, the same way the incremental write paths already do.
    ///
    /// Returns the notes that could not be read. They keep the entry they had, if any.
    pub fn reconcile(&self, vault_path: &str) -> Result<Vec<String>, String> {
        match self.try_reconcile(vault_path) {
            Ok(left_out) => self.count_incomplete(Ok(left_out)),
            Err(error) => {
                log::warn!("Index reconciliation failed ({error}); falling back to a full rebuild");
                self.rebuild(vault_path)
            }
        }
    }

    fn try_reconcile(&self, vault_path: &str) -> Result<Vec<String>, String> {
        let changes = self.changes(vault_path)?;
        if changes.upserts.is_empty() && changes.removals.is_empty() {
            return Ok(Vec::new());
        }
        let mut left_out = self.stage(vault_path, &changes.removals, Vec::new())?;
        left_out.extend(self.index_all(vault_path, &changes.upserts)?);
        if !left_out.is_empty() {
            // Another program may only have held them for a moment.
            let mut again = changes.upserts;
            let kept = changes.removals.into_iter();
            again.extend(kept.map(|path| StaleNote { path, len: 0 }));
            again.retain(|note| left_out.contains(&note.path));
            left_out = self.index_all(vault_path, &again)?;
        }
        self.commit()?;
        Ok(left_out)
    }

    /// Compare the vault with the index, reading only metadata. The index is read first: a note
    /// moved in between would otherwise look deleted.
    fn changes(&self, vault_path: &str) -> Result<Changes, String> {
        let indexed = self.indexed_fingerprints()?;
        let vault_root = Path::new(vault_path);
        let mut walked = Vec::with_capacity(indexed.len());
        for entry in WalkDir::new(vault_path)
            .into_iter()
            .filter_entry(|e| !is_ignored_by_index(e.path(), vault_root))
        {
            let entry = match entry {
                Ok(entry) => entry,
                // Deleted or moved while the walk was on its way there.
                Err(error) if error.depth() > 0 && is_missing(&error) => continue,
                Err(error) => return Err(error.to_string()),
            };
            if entry.file_type().is_file()
                && entry.path().extension().and_then(|x| x.to_str()) == Some("md")
            {
                walked.push(entry);
            }
        }
        let on_disk = walked
            .into_par_iter()
            .filter_map(|entry| match entry.metadata() {
                Ok(metadata) => Some(Ok((
                    entry.path().to_string_lossy().to_string(),
                    metadata.len(),
                    content_fingerprint(&metadata),
                ))),
                Err(error) if is_missing(&error) => None,
                Err(error) => Some(Err(error.to_string())),
            })
            .collect::<Result<Vec<_>, String>>()?;

        let mut seen = HashSet::with_capacity(on_disk.len());
        let mut upserts = Vec::new();
        for (path, len, fingerprint) in on_disk {
            seen.insert(path.clone());
            if indexed.get(&path) != Some(&fingerprint) {
                upserts.push(StaleNote { path, len });
            }
        }

        let removals: Vec<String> = indexed
            .into_keys()
            .filter(|path| !seen.contains(path))
            .collect();
        Ok(Changes { removals, upserts })
    }

    pub fn search(&self, query_str: &str, limit: usize) -> Result<Vec<SearchResult>, String> {
        let reader = self.index.reader().map_err(|e| e.to_string())?;
        let searcher = reader.searcher();

        let fields = [self.title_field, self.body_field, self.tags_field];
        // Tokenize the query with the SAME CJK-aware analyzer used for indexing, so a
        // Chinese/Japanese/Korean query becomes the same uni/bigram tokens as the docs.
        // (For pure-ASCII queries this yields the same lowercased word tokens as before.)
        let mut analyzer = self
            .index
            .tokenizers()
            .get("cjk")
            .ok_or("cjk tokenizer not registered")?;
        let terms: Vec<String> = {
            let mut out = Vec::new();
            let mut stream = analyzer.token_stream(query_str);
            while stream.advance() {
                out.push(stream.token().text.clone());
            }
            out
        };

        // For each term, OR queries across all fields, then AND all terms together.
        // CJK tokens (uni/bigrams) already encode segmentation -> exact term match.
        // Latin tokens keep prefix + fuzzy matching (unchanged English behaviour).
        let term_queries: Vec<(Occur, Box<dyn Query>)> = terms
            .iter()
            .map(|term| {
                let is_cjk_term = term.chars().any(is_cjk);
                let field_queries: Vec<(Occur, Box<dyn Query>)> = fields
                    .iter()
                    .flat_map(|&field| {
                        if is_cjk_term {
                            let exact: Box<dyn Query> = Box::new(TermQuery::new(
                                Term::from_field_text(field, term),
                                IndexRecordOption::WithFreqs,
                            ));
                            vec![(Occur::Should, exact)]
                        } else {
                            let prefix: Box<dyn Query> =
                                Box::new(PhrasePrefixQuery::new(vec![Term::from_field_text(
                                    field, term,
                                )]));
                            let fuzzy: Box<dyn Query> = Box::new(FuzzyTermQuery::new(
                                Term::from_field_text(field, term),
                                1,
                                true,
                            ));
                            vec![(Occur::Should, prefix), (Occur::Should, fuzzy)]
                        }
                    })
                    .collect();
                let combined: Box<dyn Query> = Box::new(BooleanQuery::new(field_queries));
                (Occur::Must, combined)
            })
            .collect();

        let query = BooleanQuery::new(term_queries);

        // `TopDocs::with_limit` only holds the top-N settings; `order_by_score` makes it the
        // collector that keeps the `limit` best-scoring notes, best first.
        let top_docs = searcher
            .search(&query, &TopDocs::with_limit(limit).order_by_score())
            .map_err(|e| e.to_string())?;

        let mut results = Vec::new();
        for (score, doc_address) in top_docs {
            let doc: TantivyDocument = searcher.doc(doc_address).map_err(|e| e.to_string())?;

            let path = doc
                .get_first(self.path_field)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            let title = doc
                .get_first(self.title_field)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            results.push(SearchResult {
                path,
                title,
                snippet: String::new(),
                score,
            });
        }

        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn commit_error(kind: std::io::ErrorKind) -> tantivy::TantivyError {
        std::io::Error::from(kind).into()
    }

    fn stale(len: u64) -> StaleNote {
        StaleNote {
            path: String::new(),
            len,
        }
    }

    #[test]
    fn a_batch_is_bounded_in_notes_and_in_bytes() {
        let sizes = |lens: &[u64]| -> Vec<usize> {
            let notes: Vec<_> = lens.iter().map(|len| stale(*len)).collect();
            batches(&notes).iter().map(|batch| batch.len()).collect()
        };
        assert!(sizes(&[]).is_empty());
        assert_eq!(sizes(&[1; BATCH_NOTES + 1]), [BATCH_NOTES, 1]);
        assert_eq!(sizes(&[BATCH_BYTES, 1]), [1, 1]);
        assert_eq!(sizes(&[1, BATCH_BYTES * 2, 1]), [1, 1, 1]);
    }

    #[test]
    fn a_note_that_is_back_since_the_comparison_keeps_its_entry() {
        let root = std::env::temp_dir().join(format!("search-back-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let vault = root.to_str().unwrap();
        let (back, gone) = (root.join("back.md"), root.join("gone.md"));
        std::fs::write(&back, "marmalade").unwrap();
        std::fs::write(&gone, "marmalade").unwrap();
        let index = SearchIndex::new_in_memory().unwrap();
        index.rebuild(vault).unwrap();
        std::fs::remove_file(&back).unwrap();
        std::fs::remove_file(&gone).unwrap();
        let removals = index.changes(vault).unwrap().removals;
        assert_eq!(removals.len(), 2);

        std::fs::write(&back, "marmalade again").unwrap();
        index.index_note(back.to_str().unwrap()).unwrap();
        index.stage(vault, &removals, Vec::new()).unwrap();
        index.commit().unwrap();

        let hits = index.search("marmalade", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, back.to_str().unwrap());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_rebuild_keeps_the_index_of_a_vault_it_cannot_list() {
        let root = std::env::temp_dir().join(format!("search-unlisted-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("note.md"), "marmalade").unwrap();
        let index = SearchIndex::new_in_memory().unwrap();
        index.rebuild(root.to_str().unwrap()).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        assert!(index.rebuild(root.to_str().unwrap()).is_err());
        assert_eq!(index.search("marmalade", 10).unwrap().len(), 1);
    }

    #[test]
    fn a_rebuild_replaces_notes_that_were_not_committed_yet() {
        let root = std::env::temp_dir().join(format!("search-staged-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let note = root.join("note.md");
        std::fs::write(&note, "marmalade").unwrap();
        let vault = root.to_str().unwrap();
        let index = SearchIndex::new_in_memory().unwrap();
        let read = index.read(note.to_str().unwrap()).unwrap();
        index.stage(vault, &[], vec![read]).unwrap();

        index.rebuild(vault).unwrap();

        assert_eq!(index.search("marmalade", 10).unwrap().len(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_rebuild_names_a_folder_it_cannot_list() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("search-denied-{}", Uuid::new_v4()));
        let denied = root.join("Denied");
        std::fs::create_dir_all(&denied).unwrap();
        std::fs::write(root.join("note.md"), "marmalade").unwrap();
        let mode = |mode| std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(&denied, mode(0o000)).unwrap();
        // Root lists it anyway, so there is nothing to test then.
        let denied_here = std::fs::read_dir(&denied).is_err();
        let index = SearchIndex::new_in_memory().unwrap();
        let left_out = index.rebuild(root.to_str().unwrap()).unwrap();
        std::fs::set_permissions(&denied, mode(0o755)).unwrap();
        if denied_here {
            assert_eq!(left_out, [denied.to_str().unwrap()]);
        }
        assert_eq!(index.search("marmalade", 10).unwrap().len(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_removal_that_cannot_be_checked_keeps_its_entry_and_is_reported() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("search-unchecked-{}", Uuid::new_v4()));
        let folder = root.join("Projects");
        std::fs::create_dir_all(&folder).unwrap();
        let note = folder.join("note.md");
        std::fs::write(&note, "marmalade").unwrap();
        let path = note.to_str().unwrap();
        let index = SearchIndex::new_in_memory().unwrap();
        index.rebuild(root.to_str().unwrap()).unwrap();

        let mode = |mode| std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(&folder, mode(0o000)).unwrap();
        // Root reaches it anyway, so there is nothing to test then.
        let denied = std::fs::metadata(&note).is_err();
        let kept = index.stage(root.to_str().unwrap(), &[path.to_string()], Vec::new());
        std::fs::set_permissions(&folder, mode(0o755)).unwrap();
        index.commit().unwrap();

        if denied {
            assert_eq!(kept.unwrap(), [path]);
        }
        assert_eq!(index.search("marmalade", 10).unwrap().len(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_note_that_cannot_be_read_again_keeps_its_newer_entry_and_is_reported() {
        let root = std::env::temp_dir().join(format!("search-unreadable-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let index = SearchIndex::new_in_memory().unwrap();
        let note = root.join("note.md");
        let path = note.to_str().unwrap();
        std::fs::write(&note, "first version").unwrap();
        let older = index.read(path).unwrap();
        std::fs::write(&note, "second and longer version").unwrap();
        index.index_note(path).unwrap();
        std::fs::write(&note, b"\xff\xfe not text").unwrap();

        assert_eq!(
            index
                .stage(root.to_str().unwrap(), &[], vec![older])
                .unwrap(),
            [path]
        );
        index.commit().unwrap();
        assert_eq!(index.search("second", 10).unwrap().len(), 1);
        let vault = root.to_str().unwrap();
        assert_eq!(index.reconcile(vault).unwrap(), [path]);
        assert_eq!(index.search("second", 10).unwrap().len(), 1);
        assert_eq!(index.rebuild(vault).unwrap(), [path]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_older_read_neither_replaces_newer_text_nor_brings_back_a_deleted_note() {
        let root = std::env::temp_dir().join(format!("search-older-read-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let index = SearchIndex::new_in_memory().unwrap();
        let (edited, deleted) = (root.join("edited.md"), root.join("deleted.md"));
        std::fs::write(&edited, "first version").unwrap();
        std::fs::write(&deleted, "deleted text").unwrap();
        let read = |path: &Path| index.read(path.to_str().unwrap()).unwrap();
        let older = vec![read(&edited), read(&deleted)];

        std::fs::write(&edited, "second and longer version").unwrap();
        index.index_note(edited.to_str().unwrap()).unwrap();
        std::fs::remove_file(&deleted).unwrap();
        index.remove_note(deleted.to_str().unwrap()).unwrap();
        index.stage(root.to_str().unwrap(), &[], older).unwrap();
        index.commit().unwrap();

        assert_eq!(index.search("second", 10).unwrap().len(), 1);
        assert!(index.search("first", 10).unwrap().is_empty());
        assert!(index.search("deleted", 10).unwrap().is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_temporarily_denied_commit_is_retried() {
        let mut commits = 0;
        let mut waits = Vec::new();

        commit_with_permission_retry(
            || {
                commits += 1;
                if commits == 1 {
                    Err(commit_error(std::io::ErrorKind::PermissionDenied))
                } else {
                    Ok(())
                }
            },
            |duration| waits.push(duration),
        )
        .unwrap();

        assert_eq!(commits, 2);
        assert_eq!(waits, vec![INDEX_COMMIT_RETRY_WAIT]);
    }

    #[test]
    fn an_unrelated_commit_error_is_not_retried() {
        let mut commits = 0;
        let mut waits = Vec::new();

        let error = commit_with_permission_retry(
            || {
                commits += 1;
                Err(commit_error(std::io::ErrorKind::InvalidData))
            },
            |duration| waits.push(duration),
        )
        .unwrap_err();

        assert!(matches!(error, tantivy::TantivyError::IoError(error)
            if error.kind() == std::io::ErrorKind::InvalidData));
        assert_eq!(commits, 1);
        assert!(waits.is_empty());
    }

    #[test]
    fn a_persistently_denied_commit_stops_after_the_retry_budget() {
        let mut commits = 0;
        let mut waits = Vec::new();

        let error = commit_with_permission_retry(
            || {
                commits += 1;
                Err(commit_error(std::io::ErrorKind::PermissionDenied))
            },
            |duration| waits.push(duration),
        )
        .unwrap_err();

        assert!(matches!(error, tantivy::TantivyError::IoError(error)
            if error.kind() == std::io::ErrorKind::PermissionDenied));
        assert_eq!(commits, INDEX_COMMIT_ATTEMPTS);
        assert_eq!(
            waits,
            vec![INDEX_COMMIT_RETRY_WAIT; INDEX_COMMIT_ATTEMPTS - 1]
        );
    }

    #[test]
    fn a_path_change_is_visible_as_one_index_batch() {
        let root = std::env::temp_dir().join(format!("search-move-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let old_path = root.join("Old.md");
        let new_path = root.join("New.md");
        fs::write(&old_path, "---\ntitle: Target\n---\nunique-search-token\n").unwrap();
        let index = SearchIndex::new_in_memory().unwrap();
        index.index_note(&old_path.to_string_lossy()).unwrap();
        fs::rename(&old_path, &new_path).unwrap();

        index
            .apply_note_changes(
                &[old_path.to_string_lossy().to_string()],
                &[new_path.to_string_lossy().to_string()],
            )
            .unwrap();
        let results = index.search("unique-search-token", 10).unwrap();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].path, new_path.to_string_lossy());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_unreadable_upsert_leaves_the_existing_index_unchanged() {
        let root = std::env::temp_dir().join(format!("search-preflight-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let existing = root.join("Existing.md");
        let missing = root.join("Missing.md");
        fs::write(&existing, "---\ntitle: Existing\n---\nstable-index-token\n").unwrap();
        let index = SearchIndex::new_in_memory().unwrap();
        index.index_note(&existing.to_string_lossy()).unwrap();

        let result = index.apply_note_changes(
            &[existing.to_string_lossy().to_string()],
            &[missing.to_string_lossy().to_string()],
        );

        assert!(result.is_err());
        let results = index.search("stable-index-token", 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].path, existing.to_string_lossy());
        fs::remove_dir_all(root).unwrap();
    }

    fn reconcile_vault(label: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("reconcile-{label}-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn write_note(dir: &Path, name: &str, body: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        fs::write(&path, format!("---\ntitle: {name}\n---\n{body}\n")).unwrap();
        path
    }

    #[test]
    fn reconcile_adds_a_note_created_outside_the_index() {
        let root = reconcile_vault("added");
        write_note(&root, "New.md", "zylophonic body");
        let index = SearchIndex::new_in_memory().unwrap();

        index.reconcile(&root.to_string_lossy()).unwrap();

        assert_eq!(index.search("zylophonic", 10).unwrap().len(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reconcile_updates_a_note_edited_outside_the_index() {
        let root = reconcile_vault("edited");
        let note = write_note(&root, "Edit.md", "original quixotrope");
        let index = SearchIndex::new_in_memory().unwrap();
        index.reconcile(&root.to_string_lossy()).unwrap();
        assert_eq!(index.search("quixotrope", 10).unwrap().len(), 1);

        // A distinct mtime is what reconcile actually keys on; sleeping guarantees one
        // rather than relying on two writes landing in different filesystem-clock ticks.
        std::thread::sleep(std::time::Duration::from_millis(10));
        fs::write(&note, "---\ntitle: Edit.md\n---\nzylophonic replacement\n").unwrap();

        index.reconcile(&root.to_string_lossy()).unwrap();

        assert_eq!(index.search("zylophonic", 10).unwrap().len(), 1);
        assert_eq!(
            index.search("quixotrope", 10).unwrap().len(),
            0,
            "the old content must not still match after reconciling the edit"
        );
        fs::remove_dir_all(root).unwrap();
    }

    /// `fs::rename` changes neither mtime nor size, so the moved note's fingerprint is
    /// identical at its new path to what was stored for its old one — the case the diff
    /// algorithm must get right without help from the fingerprint comparison, since path
    /// presence/absence is what does the work here, not content equality.
    #[test]
    fn reconcile_moves_a_note_whose_fingerprint_is_unchanged_by_the_move() {
        let root = reconcile_vault("moved");
        fs::create_dir_all(root.join("Archives")).unwrap();
        let old_path = write_note(&root, "Old.md", "zylophonic mover");
        let index = SearchIndex::new_in_memory().unwrap();
        index.reconcile(&root.to_string_lossy()).unwrap();
        assert_eq!(index.search("zylophonic", 10).unwrap().len(), 1);

        let new_path = root.join("Archives").join("New.md");
        fs::rename(&old_path, &new_path).unwrap();

        index.reconcile(&root.to_string_lossy()).unwrap();

        let results = index.search("zylophonic", 10).unwrap();
        assert_eq!(
            results.len(),
            1,
            "the note must appear once after the move, not zero and not twice"
        );
        assert_eq!(results[0].path, new_path.to_string_lossy());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reconcile_removes_a_note_deleted_outside_the_index() {
        let root = reconcile_vault("deleted");
        let note = write_note(&root, "Gone.md", "zylophonic doomed");
        let index = SearchIndex::new_in_memory().unwrap();
        index.reconcile(&root.to_string_lossy()).unwrap();
        assert_eq!(index.search("zylophonic", 10).unwrap().len(), 1);

        fs::remove_file(&note).unwrap();
        index.reconcile(&root.to_string_lossy()).unwrap();

        assert_eq!(index.search("zylophonic", 10).unwrap().len(), 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reconcile_is_a_no_op_on_an_unchanged_vault() {
        let root = reconcile_vault("unchanged");
        write_note(&root, "Stable.md", "zylophonic stable");
        let index = SearchIndex::new_in_memory().unwrap();
        index.reconcile(&root.to_string_lossy()).unwrap();

        index.reconcile(&root.to_string_lossy()).unwrap();

        let results = index.search("zylophonic", 10).unwrap();
        assert_eq!(
            results.len(),
            1,
            "reconciling twice must not duplicate the entry"
        );
        fs::remove_dir_all(root).unwrap();
    }

    /// The actual performance claim, proven rather than timed: an unchanged note's bytes
    /// are never read. `try_reconcile` (not the public `reconcile`, which would silently
    /// mask this by falling back to a full rebuild) must succeed even though this file
    /// cannot be opened — the only way that happens is if its fingerprint matched and the
    /// read was never attempted.
    #[cfg(unix)]
    #[test]
    fn reconcile_never_reads_a_note_whose_fingerprint_is_unchanged() {
        use std::os::unix::fs::PermissionsExt;

        let root = reconcile_vault("unread");
        let note = write_note(&root, "Untouched.md", "zylophonic untouched");
        let index = SearchIndex::new_in_memory().unwrap();
        index.reconcile(&root.to_string_lossy()).unwrap();

        let mut permissions = fs::metadata(&note).unwrap().permissions();
        permissions.set_mode(0o000);
        fs::set_permissions(&note, permissions.clone()).unwrap();

        let result = index.try_reconcile(&root.to_string_lossy());

        permissions.set_mode(0o644);
        fs::set_permissions(&note, permissions).unwrap();
        result.unwrap();
        assert_eq!(index.search("zylophonic", 10).unwrap().len(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    /// A vault reconciliation cannot walk must still leave search correct, by falling
    /// back to the full rebuild that tolerates what reconcile does not.
    #[cfg(unix)]
    #[test]
    fn a_failed_reconciliation_falls_back_to_a_full_rebuild() {
        use std::os::unix::fs::PermissionsExt;

        let root = reconcile_vault("fallback");
        write_note(&root, "Readable.md", "zylophonic readable");
        let forbidden = root.join("Forbidden");
        fs::create_dir(&forbidden).unwrap();
        write_note(&forbidden, "Locked.md", "unreachable content");
        let mut permissions = fs::metadata(&forbidden).unwrap().permissions();
        permissions.set_mode(0o000);
        fs::set_permissions(&forbidden, permissions.clone()).unwrap();

        let index = SearchIndex::new_in_memory().unwrap();
        let result = index.reconcile(&root.to_string_lossy());

        permissions.set_mode(0o755);
        fs::set_permissions(&forbidden, permissions).unwrap();
        result.unwrap();
        assert_eq!(
            index.search("zylophonic", 10).unwrap().len(),
            1,
            "the fallback rebuild must still find what it could read"
        );
        fs::remove_dir_all(root).unwrap();
    }

    /// A vault with a note reconcile has never seen, brought up to date, from a fresh
    /// (freshly opened, empty) index — the exact shape of the one-time post-upgrade case,
    /// with no special-cased code path to verify separately.
    #[test]
    fn reconcile_against_an_empty_index_behaves_like_a_rebuild() {
        let root = reconcile_vault("cold-start");
        write_note(&root, "First.md", "zylophonic first open");
        let index = SearchIndex::new_in_memory().unwrap();

        index.reconcile(&root.to_string_lossy()).unwrap();

        assert_eq!(index.search("zylophonic", 10).unwrap().len(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn conflict_copies_never_enter_keyword_search() {
        let root = reconcile_vault("conflict");
        write_note(&root, "Plan.md", "canonical words");
        write_note(
            &root,
            "Plan.sync-conflict-20260913-142233-ABCDEF.md",
            "conflict-only-secret",
        );
        let index = SearchIndex::new_in_memory().unwrap();
        index.reconcile(&root.to_string_lossy()).unwrap();
        assert!(index.search("conflict-only-secret", 10).unwrap().is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    // The tests below open the index the way the app does, on disk in the vault's
    // machine-local search folder, so they also cover what a restart reads back.

    fn on_disk_vault(label: &str) -> std::path::PathBuf {
        let vault = std::env::temp_dir().join(format!("search-disk-{label}-{}", Uuid::new_v4()));
        fs::create_dir_all(vault.join(".helixnotes")).unwrap();
        vault
    }

    fn open_on_disk(vault: &Path) -> SearchIndex {
        SearchIndex::new(vault.to_str().unwrap()).unwrap()
    }

    fn write_full_note(
        dir: &Path,
        name: &str,
        title: &str,
        tags: &[&str],
        body: &str,
    ) -> std::path::PathBuf {
        let path = dir.join(name);
        let note = format!(
            "---\ntitle: {title}\ntags: [{}]\n---\n{body}\n",
            tags.join(", ")
        );
        fs::write(&path, note).unwrap();
        path
    }

    fn hit_paths(index: &SearchIndex, query: &str, limit: usize) -> Vec<String> {
        index
            .search(query, limit)
            .unwrap()
            .into_iter()
            .map(|result| result.path)
            .collect()
    }

    fn path_text(path: &Path) -> String {
        path.to_string_lossy().to_string()
    }

    /// Three notes holding `zylophonic` in one, two and all three of body, title and tags.
    /// Every note has the same field lengths, so only the number of matching fields tells
    /// them apart. Returned best match first.
    fn ranked_vault(label: &str) -> (std::path::PathBuf, [String; 3]) {
        let vault = on_disk_vault(label);
        let three = write_full_note(
            &vault,
            "Three.md",
            "Zylophonic notes",
            &["zylophonic", "notes"],
            "zylophonic harbor survey notes",
        );
        let two = write_full_note(
            &vault,
            "Two.md",
            "Zylophonic notes",
            &["harbor", "notes"],
            "zylophonic harbor survey notes",
        );
        let one = write_full_note(
            &vault,
            "One.md",
            "Harbor notes",
            &["harbor", "notes"],
            "zylophonic harbor survey notes",
        );
        (vault, [path_text(&three), path_text(&two), path_text(&one)])
    }

    #[test]
    fn keyword_results_come_back_best_match_first() {
        let (vault, [three, two, one]) = ranked_vault("ranking");
        let index = open_on_disk(&vault);
        index.reconcile(vault.to_str().unwrap()).unwrap();

        let results = index.search("zylophonic", 10).unwrap();

        let paths: Vec<&str> = results.iter().map(|result| result.path.as_str()).collect();
        assert_eq!(paths, vec![three.as_str(), two.as_str(), one.as_str()]);
        assert!(
            results
                .windows(2)
                .all(|pair| pair[0].score >= pair[1].score),
            "scores must never increase down the list: {results:?}"
        );
        let titles: Vec<&str> = results.iter().map(|result| result.title.as_str()).collect();
        assert_eq!(
            titles,
            vec!["Zylophonic notes", "Zylophonic notes", "Harbor notes"]
        );
        assert!(results.iter().all(|result| result.snippet.is_empty()));
        drop(index);
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn keyword_search_returns_at_most_limit_results_best_first() {
        let (vault, [three, two, one]) = ranked_vault("limit");
        let index = open_on_disk(&vault);
        index.reconcile(vault.to_str().unwrap()).unwrap();

        assert_eq!(hit_paths(&index, "zylophonic", 1), vec![three.clone()]);
        assert_eq!(hit_paths(&index, "zylophonic", 2), vec![three.clone(), two]);
        for limit in 1..=4 {
            let results = index.search("zylophonic", limit).unwrap();
            assert!(
                results.len() <= limit,
                "limit {limit} returned {}",
                results.len()
            );
        }
        assert_eq!(hit_paths(&index, "zylophonic", 3).len(), 3);
        assert!(hit_paths(&index, "zylophonic", 3).contains(&one));
        drop(index);
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn a_word_in_any_one_field_finds_its_note() {
        let vault = on_disk_vault("fields");
        let in_title = write_full_note(
            &vault,
            "Title.md",
            "Vantorhide plan",
            &["plain"],
            "Nothing else here.",
        );
        let in_body = write_full_note(
            &vault,
            "Body.md",
            "Body note",
            &["plain"],
            "Glimmerfen appears only here.",
        );
        let in_tags = write_full_note(
            &vault,
            "Tags.md",
            "Tag note",
            &["obsidrake"],
            "Nothing else here.",
        );
        let index = open_on_disk(&vault);
        index.reconcile(vault.to_str().unwrap()).unwrap();

        assert_eq!(
            hit_paths(&index, "vantorhide", 10),
            vec![path_text(&in_title)]
        );
        assert_eq!(
            hit_paths(&index, "glimmerfen", 10),
            vec![path_text(&in_body)]
        );
        assert_eq!(
            hit_paths(&index, "obsidrake", 10),
            vec![path_text(&in_tags)]
        );
        drop(index);
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn a_prefix_or_a_one_letter_typo_finds_the_note() {
        let vault = on_disk_vault("prefix-typo");
        let note = write_full_note(&vault, "Melody.md", "Melody", &[], "A zylophonic melody.");
        write_full_note(&vault, "Other.md", "Other", &[], "Harbor survey notes.");
        let index = open_on_disk(&vault);
        index.reconcile(vault.to_str().unwrap()).unwrap();

        // `zylop` is a prefix; `zylophnoic` swaps two neighbouring letters.
        for query in ["zylop", "zylophnoic"] {
            assert_eq!(
                hit_paths(&index, query, 10),
                vec![path_text(&note)],
                "query {query:?}"
            );
        }
        drop(index);
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn cjk_runs_are_found_by_a_pair_or_a_single_character() {
        let vault = on_disk_vault("cjk");
        let note = write_full_note(&vault, "Reading.md", "Reading", &[], "知识管理的笔记");
        write_full_note(&vault, "Weather.md", "Weather", &[], "天气预报");
        let index = open_on_disk(&vault);
        index.reconcile(vault.to_str().unwrap()).unwrap();

        assert_eq!(hit_paths(&index, "知识", 10), vec![path_text(&note)]);
        assert_eq!(hit_paths(&index, "管", 10), vec![path_text(&note)]);
        // Both characters are in the note, but never side by side in this order.
        assert!(hit_paths(&index, "理知", 10).is_empty());
        drop(index);
        fs::remove_dir_all(vault).unwrap();
    }

    // `test-fixtures/deps-tantivy027/search` is a machine-local search folder whose index
    // tantivy 0.22.1 wrote with this schema and tokenizer (index format 6). Its first
    // segment holds Harbor, Reading list and the first Recipes; Recipes was then edited
    // (delete by path, add again), so that segment carries a delete file, and the second
    // segment holds the edited Recipes and Old trip. Every note is tagged `fixture`.
    const FIXTURE_HARBOR: &str = "/fixture-vault/Projects/Harbor survey.md";
    const FIXTURE_READING: &str = "/fixture-vault/Areas/Reading list.md";
    const FIXTURE_RECIPES: &str = "/fixture-vault/Resources/Recipes.md";
    const FIXTURE_TRIP: &str = "/fixture-vault/Archives/Old trip.md";

    fn copy_dir(from: &Path, to: &Path) {
        fs::create_dir_all(to).unwrap();
        for entry in fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_dir(&entry.path(), &target);
            } else {
                fs::copy(entry.path(), target).unwrap();
            }
        }
    }

    /// Put the tantivy 0.22.1 fixture where `SearchIndex::new` looks for `vault`'s index,
    /// and return the names of the index files it copied.
    fn install_tantivy_022_fixture(vault: &Path) -> Vec<std::ffi::OsString> {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("test-fixtures")
            .join("deps-tantivy027")
            .join("search");
        copy_dir(&fixture, &crate::machine_local::search_dir(vault).unwrap());
        fs::read_dir(fixture.join("index"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect()
    }

    fn version_marker(vault: &Path) -> String {
        let search = crate::machine_local::search_dir(vault).unwrap();
        fs::read_to_string(search.join("version")).unwrap()
    }

    fn sorted(mut paths: Vec<String>) -> Vec<String> {
        paths.sort();
        paths
    }

    #[test]
    fn an_index_written_by_tantivy_0_22_is_opened_and_kept() {
        let vault = on_disk_vault("tantivy-022");
        let fixture_files = install_tantivy_022_fixture(&vault);

        let index = open_on_disk(&vault);

        let index_dir = crate::machine_local::search_dir(&vault)
            .unwrap()
            .join("index");
        for name in &fixture_files {
            assert!(
                index_dir.join(name).exists(),
                "opening must keep the existing index, but {name:?} is gone"
            );
        }
        assert_eq!(
            version_marker(&vault).trim(),
            "3-reconciliation-fingerprint"
        );
        assert_eq!(
            sorted(hit_paths(&index, "fixture", 10)),
            sorted(vec![
                FIXTURE_HARBOR.to_string(),
                FIXTURE_READING.to_string(),
                FIXTURE_RECIPES.to_string(),
                FIXTURE_TRIP.to_string(),
            ])
        );
        assert_eq!(hit_paths(&index, "ferrolume", 10), vec![FIXTURE_HARBOR]);
        assert_eq!(hit_paths(&index, "ferolume", 10), vec![FIXTURE_HARBOR]);
        assert_eq!(hit_paths(&index, "知识", 10), vec![FIXTURE_READING]);
        assert_eq!(hit_paths(&index, "quenterine", 10), vec![FIXTURE_RECIPES]);
        assert!(
            hit_paths(&index, "brindlewood", 10).is_empty(),
            "the text the 0.22 index recorded as deleted must stay deleted"
        );
        drop(index);
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn a_tantivy_0_22_index_follows_the_vault_across_a_restart() {
        let vault = on_disk_vault("tantivy-022-restart");
        install_tantivy_022_fixture(&vault);
        let fresh = path_text(&write_full_note(
            &vault,
            "Fresh.md",
            "Fresh",
            &["fixture"],
            "Written after the upgrade.",
        ));
        let index = open_on_disk(&vault);

        index.reconcile(vault.to_str().unwrap()).unwrap();
        assert_eq!(hit_paths(&index, "fixture", 10), vec![fresh.clone()]);
        drop(index);
        let index = open_on_disk(&vault);

        assert_eq!(
            version_marker(&vault).trim(),
            "3-reconciliation-fingerprint"
        );
        assert_eq!(hit_paths(&index, "fixture", 10), vec![fresh.clone()]);
        assert_eq!(hit_paths(&index, "upgrade", 10), vec![fresh]);
        for removed in ["ferrolume", "知识", "quenterine"] {
            assert!(
                hit_paths(&index, removed, 10).is_empty(),
                "{removed:?} belonged only to notes the vault no longer has"
            );
        }
        drop(index);
        fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn an_index_that_cannot_be_opened_is_recreated_and_filled_by_reconcile() {
        let vault = on_disk_vault("unopenable");
        let note = write_full_note(&vault, "Kept.md", "Kept", &[], "zylophonic survivor");
        let search = crate::machine_local::search_dir(&vault).unwrap();
        fs::create_dir_all(search.join("index")).unwrap();
        fs::write(search.join("index").join("meta.json"), "this is not JSON").unwrap();
        fs::write(search.join("version"), INDEX_SCHEMA_VERSION).unwrap();

        let index = SearchIndex::new(vault.to_str().unwrap())
            .expect("an index that cannot be opened is recreated, not an error");
        assert!(hit_paths(&index, "zylophonic", 10).is_empty());
        index.reconcile(vault.to_str().unwrap()).unwrap();

        assert_eq!(hit_paths(&index, "zylophonic", 10), vec![path_text(&note)]);
        drop(index);
        fs::remove_dir_all(vault).unwrap();
    }
}
