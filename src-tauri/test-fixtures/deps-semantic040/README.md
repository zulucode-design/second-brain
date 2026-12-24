# deps-semantic040

`semantic.sqlite3` is a semantic index as the build before the rusqlite 0.40 update writes it:
rusqlite 0.32.1 with its bundled SQLite 3.46.0, and sha2 0.10.9. The test
`semantic_search::tests::an_index_written_before_the_sqlite_update_reopens_with_its_work` copies
it, points its paths at a temporary vault and opens it with the current build.

All of it is synthetic. The three notes are the `FIXTURE_COFFEE`, `FIXTURE_GARDEN` and
`FIXTURE_WALK` constants in `semantic_search::tests`, and each stored `content_hash` is sha2
0.10.9's `{:x}` text of that constant's exact bytes.

- `PRAGMA user_version` is 1, and the tables are `create_schema`'s at the base commit.
- `notes`:
  - `id:fixture-coffee`, path `fixture/Areas/Coffee.md`, title `Morning coffee`, category
    `Areas`, hash `cc942fabd97b4e7ab2872d6d9f2232c406b6fb328e30a4cd33ccee3df5eca1f1`.
  - `id:fixture-garden`, path `fixture/Projects/Garden.md`, title `Garden plan`, category
    `Projects`, hash `b41c3cdd04bde46cbc1bb6f89a2d51041d7bb3d19ecec2a5301eb7747f30eb39`.
- `chunks`, one per indexed note, ordinal 0, holding the note body and a 2-dimension vector
  stored as little-endian `f32` bytes: `[1, 0]` for the coffee note and `[0, 1]` for the
  garden note, as the tests' `MeaningBackend` returns them.
- `pending_notes`: `id:fixture-walk`, path `fixture/Areas/Walk.md`, hash
  `31d4b8e4b73fd095ef7bb5d7a294e33d37de009d995dc40c91b70ec662af9761`.
- Every row has the profile `ollama:embeddinggemma:chunks-v2`.

The `fixture/...` paths are placeholders: the test rewrites them with SQL after it copies the
file. Open a copy, never this file, to inspect it, since any write changes its bytes:
`sqlite3 copy.sqlite3 "SELECT * FROM notes; SELECT * FROM pending_notes;"`.

The file's SHA-256 is `c40a95e047b795f6d175e853dac96bf895a04a95087acab2c3a4223878381daa`. It was
written by the program below, a scratch binary crate outside the repository with
`rusqlite = { version = "=0.32.1", features = ["bundled"] }`, `sha2 = "=0.10.9"` and
`gray_matter = "=0.2.9"`, built with Rust 1.90 and run as `cargo run -- semantic.sqlite3`. It
replays the SQL of `prepare_database`, `create_schema`, `refresh_pending_text` and
`commit_embeddings` at the base commit, and two runs wrote identical bytes. It parses the notes with
gray_matter 0.2.9, the version the app used when the file was written; the app has since moved to 0.3.

```rust
use rusqlite::{params, Connection};
use sha2::{Digest, Sha256};

const PROFILE: &str = "ollama:embeddinggemma:chunks-v2";
// FIXTURE_COFFEE, FIXTURE_GARDEN and FIXTURE_WALK in semantic_search::tests.
const COFFEE: &str = "---\nid: fixture-coffee\ntitle: \"Morning coffee\"\ntags: []\npinned: false\ncreated: 2026-10-01T00:00:00Z\nmodified: 2026-10-01T00:00:00Z\ncategory: Areas\n---\n\nI grind the coffee beans before work.\n";
const GARDEN: &str = "---\nid: fixture-garden\ntitle: \"Garden plan\"\ntags: []\npinned: false\ncreated: 2026-10-01T00:00:00Z\nmodified: 2026-10-01T00:00:00Z\ncategory: Projects\n---\n\nTomatoes go in the raised bed this spring.\n";
const WALK: &str = "---\nid: fixture-walk\ntitle: \"Evening walk\"\ntags: []\npinned: false\ncreated: 2026-10-01T00:00:00Z\nmodified: 2026-10-01T00:00:00Z\ncategory: Areas\n---\n\nA slow walk after dinner clears my head.\n";

struct Note {
    key: &'static str,
    path: &'static str,
    hash: String,
    title: String,
    category: String,
    body: String,
}

fn note(key: &'static str, path: &'static str, raw: &str) -> Note {
    // frontmatter::parse_note: gray_matter 0.2 with YAML.
    let parsed = gray_matter::Matter::<gray_matter::engine::YAML>::new().parse(raw);
    let data = parsed.data.unwrap();
    Note {
        key,
        path,
        hash: format!("{:x}", Sha256::digest(raw.as_bytes())),
        title: data["title"].as_string().unwrap(),
        category: data["category"].as_string().unwrap(),
        body: parsed.content,
    }
}

fn queue(db: &Connection, n: &Note) {
    db.execute(
        "DELETE FROM pending_notes WHERE note_key = ?1 OR path = ?2",
        params![n.key, n.path],
    )
    .unwrap();
    db.execute(
        "INSERT INTO pending_notes (note_key, path, content_hash, profile)
                 VALUES (?1, ?2, ?3, ?4)",
        params![n.key, n.path, n.hash, PROFILE],
    )
    .unwrap();
}

fn embed(db: &mut Connection, n: &Note) {
    // MeaningBackend on the one chunk, `title: {title} | text: {body}`.
    let input = format!("title: {} | text: {}", n.title, n.body);
    let vector: [f32; 2] = if input.contains("coffee") { [1.0, 0.0] } else { [0.0, 1.0] };
    let bytes: Vec<u8> = vector.iter().flat_map(|v| v.to_le_bytes()).collect();
    let tx = db.transaction().unwrap();
    tx.execute(
        "DELETE FROM notes WHERE note_key = ?1 OR path = ?2",
        params![n.key, n.path],
    )
    .unwrap();
    tx.execute(
        "INSERT INTO notes (note_key, path, title, category, content_hash, profile)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![n.key, n.path, n.title, n.category, n.hash, PROFILE],
    )
    .unwrap();
    tx.execute(
        "INSERT INTO chunks (note_key, ordinal, text, embedding)
                     VALUES (?1, ?2, ?3, ?4)",
        params![n.key, 0_i64, n.body, bytes],
    )
    .unwrap();
    tx.execute("DELETE FROM pending_notes WHERE note_key = ?1", params![n.key])
        .unwrap();
    tx.commit().unwrap();
}

fn main() {
    let out = std::env::args().nth(1).unwrap();
    let coffee = note("id:fixture-coffee", "fixture/Areas/Coffee.md", COFFEE);
    let garden = note("id:fixture-garden", "fixture/Projects/Garden.md", GARDEN);
    let walk = note("id:fixture-walk", "fixture/Areas/Walk.md", WALK);
    let mut db = Connection::open(&out).unwrap();
    db.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
    db.execute_batch(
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
    )
    .unwrap();
    db.pragma_update(None, "user_version", 1_i64).unwrap();
    // Two notes saved and embedded, then one saved while the backend was off.
    queue(&db, &coffee);
    queue(&db, &garden);
    for n in [&coffee, &garden] {
        queue(&db, n); // retry_pending refreshes the pending row before it embeds
        embed(&mut db, n);
    }
    queue(&db, &walk);
}
```
