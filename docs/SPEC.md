# Second Brain — Specification

Status: **v1 implementation in progress**
Last updated: 2026-09-13

A personal knowledge management desktop app implementing Tiago Forte's *Building a Second
Brain* (BASB) methodology. Forked from [HelixNotes](https://gitlab.com/ArkHost/HelixNotes)
(AGPL-3.0-or-later).

---

## 1. Scope

### In scope for v1

The BASB method has four phases: **C**apture, **O**rganize, **D**istill, **E**xpress. v1
implements **Capture and Organize only**.

Distill (highlighting, progressive summarization) and Express (compiling notes into
outputs) are explicitly deferred to a later milestone. They are not v1 features.

### Delivery milestones

[ADR-0010](adr/0010-separate-the-external-alpha-from-v1-feature-completeness.md) separates
the first external test release from v1 feature completeness.

| Milestone | Required product contract |
| --- | --- |
| **External alpha** | Safe Markdown capture/editing; PARA organization; web clipping and file attachments; keyword and semantic search; explicit-link graph; trash, history, backup/transactional restore; bundled sidecar sync; optional read-only Notion publication; graceful operation without AI or network services. |
| **v1 feature-complete beta** | Everything in external alpha plus grounded prompt/Q&A (#8), capture-time similarity (#9), semantic graph edges and user-driven link promotion (#10), and voice memo capture/transcription (#11). |

Semantic search is an external-alpha feature and the public retrieval seam for later AI
features. It includes keyword/semantic mode switching, PARA filtering, durable background
indexing, visible status and rebuild controls, convergence after every supported mutation,
and recorded retrieval-quality and latency measurements. Capture, editing, organization,
and keyword search remain available when the AI backend is unreachable.

### Content types

| Type | v1 handling |
| --- | --- |
| Markdown notes | Primary primitive. Full editor support. |
| Web clippings | Paste a URL; app fetches and stores readable content. No browser extension. |
| Files / PDFs / images | Stored locally, referenced from notes. |
| Audio / voice memos | Recorded/imported, transcribed locally via whisper.cpp. |

Audio and voice memos enter the v1 contract at the feature-complete beta milestone. The
external alpha supports ordinary file attachments but does not claim recording or
transcription.

### Out of scope

- Browser extension for clipping (URL-paste only)
- Mobile apps
- Multi-user / collaboration features
- Hosted web version
- Distill and Express phases

---

## 2. Platforms and hardware

| Machine | Role | Hardware |
| --- | --- | --- |
| Windows desktop | Primary + AI backend host | Ryzen 5700X, RTX 3080, 2TB NVMe |
| Linux laptop | Secondary client | GTX 1050 (2018-era) — too weak for local inference |

Both run the full app natively. The laptop does **not** run its own inference; it calls
the desktop's AI backend over the network (see §6).

### Supported platform contract

External alpha supports **Windows 11 x86-64** and **Fedora 44 Workstation x86-64** only.
A newer Fedora release becomes supported after its package and verification matrix pass.
Linux CI runs inside a pinned Fedora container; its GitHub-hosted Ubuntu host is build
infrastructure, not a supported user platform. macOS, Android, iOS, and Ubuntu are
unsupported, and inherited target-specific paths are removed. Responsive narrow-window
behavior remains as platform-neutral **compact layout**.

Vaults are supported on local filesystems and directly attached drives. A vault inside a
folder managed by another synchronization product is unsupported because Second Brain's
bundled sidecar owns synchronization. Opening a vault inside a detected OneDrive, Dropbox, or
Nextcloud/ownCloud folder is refused; the vault picker asks the user to confirm the folder is
not managed by a product detection cannot see. NAS storage is deferred for post-v1 investigation,
not rejected. External-alpha performance is verified with 10,000 notes; this is a tested
baseline rather than an enforced maximum.

---

## 3. Architecture

### Stack (inherited from HelixNotes)

- **Shell**: Tauri 2 (Rust backend, system WebView — not Electron)
- **Frontend**: SvelteKit + Svelte 5, Tailwind 4
- **Editor**: TipTap 3
- **Full-text search**: Tantivy
- **HTTPS**: reqwest on rustls, which checks every server certificate against the operating
  system's certificate list rather than a list built into the app.
- **Rust MSRV**: 1.90

Tauri was chosen over Electron specifically for its small memory footprint, leaving
headroom for local AI models on the desktop.

### Storage

- **Source of truth**: plain markdown files on disk, one file per note, in PARA folders.
  Human-readable, greppable, portable, no lock-in.
- **Index**: two derived, rebuildable indices —
  - **Tantivy** (inherited, unchanged) for full-text search
  - **SQLite** (new, via `rusqlite`) holding embeddings as blobs plus semantic metadata
- **Metadata**: YAML frontmatter (`vault/frontmatter.rs` already supports this) — the PARA
  category lives here.

**Decided 2026-08-23: keep Tantivy, add SQLite alongside it.** Consolidating everything
onto SQLite (FTS5 + a vector extension) would mean removing working, tested search code and
permanently diverging from upstream, making every future upstream search change a manual
merge conflict. The fork exists to inherit working machinery; search is the most
load-bearing piece we inherited.

Start with **brute-force cosine similarity** over embeddings stored as SQLite blobs. At
personal-vault scale (~1k–10k notes) this is fast enough, and it avoids depending on
`sqlite-vec`, which is still pre-1.0. Add an ANN index (usearch/HNSW, LanceDB) only if
measurement shows it is needed.

Rejected: MySQL / SQL Server / Oracle (available via the Uniandes software catalog). They
are client-server databases requiring a running DB server on every machine, which is wrong
for an embedded desktop app and impossible to ship to other users. Their academic licenses
are also tied to enrollment and incompatible with a public AGPL repo.

### Version history / backup

**Decided 2026-08-23: no git auto-commit.** Verified redundant against three inherited
protections:

1. **Trash on delete** — `vault/operations.rs::delete_note` moves files to
   `.helixnotes/trash/<timestamp>_<name>`; it never hard-deletes.
2. **Per-note version history** — `history.rs` snapshots at ≥5 min intervals into
   `.helixnotes/history/<note-id>/`, pruned to `max_versions`. Survives note deletion,
   since `delete_note` does not remove the history directory.
3. **Automatic whole-vault backups** — `backup.rs` zips the vault (attachments optional)
   on a configurable interval, triggered from `AppLayout.svelte`, with restore and
   max-count pruning.

**Remaining gap to handle.** All three are bounded/pruned, and backup restore is
all-or-nothing — it rolls back good changes along with bad. Vanilla HelixNotes never writes
to many notes at once, but this app adds sync and AI operations that can modify dozens of
notes in a single run.

Mitigation (no new dependencies): **force a vault backup immediately before any bulk AI
operation, and before a machine-to-machine sync applies a batch of incoming changes**,
reusing the existing `create_backup` path.

> Revised by [ADR-0002](adr/0002-machine-to-machine-sync-notion-becomes-read-only.md): this
> previously named the Notion sync run. Notion is now a read-only push and cannot modify
> local notes — the incoming writes come from the other machine instead. Note that
> `history/` is itself synced (§8), so it is no longer an independent local record of what a
> note used to say; the pre-batch backup carries more weight than it did.

---

## 4. PARA model

Four categories, **hardcoded** to the book's terms, not user-renameable:

- **Projects** — short-term efforts with a goal and deadline
- **Areas** — long-term responsibilities to maintain
- **Resources** — topics of ongoing interest
- **Archives** — inactive items from the other three

**Strict single-location filing**: every note lives in exactly one PARA category. No
multi-category tagging. This mirrors the book's original design and keeps the Notion
mapping 1:1.

**Category is chosen at capture time** — there is no unfiled Inbox stage. The user always
files deliberately; the AI never auto-files.

### The note's category is the only source of truth

**Decided 2026-08-23.** A note's own `category` field decides what it is. Folders are
only where an already-categorised note is stored, so a folder never determines, overrides,
or implies a note's category.

When the two disagree — an external program, a file sync, or a file manager put a file
somewhere that contradicts it — **the file moves to match the note**. The note is never
rewritten to match the folder. Reconciliation runs when a vault opens, so no other program
can leave a note stored somewhere its category does not allow.

Reconciliation has to read each note. When a vault opens with more than 200 notes that are
new or changed since it was last open, the window does not wait for them: they are read in
the background, because an antivirus that checks each new file makes 10,000 of them take over
20 seconds.
Until they are read:

- The note list shows them by file name and file date, without tags, pins, or preview, and
  says how many are read. Search says that its results may be incomplete, and keyword
  search runs again when the last note is read. The Tags list counts only notes that are
  read.
- A misplaced note moves to its category's folder when it is read. A note the user has opened
  meanwhile stays where it is until the vault opens again, so it never moves under the editor.
  So does a note another program adds or renames after the vault opened, or gives another
  category after the app has read it.
- Changes other programs make are shown when the last note is read, not one by one. So are
  the moves of misplaced notes: the list can still show a note at its old place. Selecting or
  changing such a note fails, refreshes the list, and says that the note may have moved.
- Pinning a note that is not read yet, renaming or moving notes and notebooks, deleting or
  restoring a notebook, resolving a sync conflict, restoring a backup, sync, and the Notion
  push are refused, with a message that says why. Scheduled sync and the scheduled push
  skip to their next turn. Backup, import, retrying repairs, rebuilding keyword search, and
  the search for unused attachments wait. Writing, creating, and deleting notes works as
  always.

A note that cannot be read is tried again a few times, then named in the repair banner as
missing from search. So is a folder that cannot be listed. A vault with such a folder has
its search index built anew at each open, before the window shows the notes.

Closing the app meanwhile loses nothing: the next open continues with the notes not yet read.

Moving a note between categories *inside the app* is the opposite case: that is the user
saying what the note now is, so the note's category is updated and the file follows.

A note carrying no category cannot be stored anywhere, since every location implies a
category it does not have. Those notes go to a holding area under the app's metadata
folder and are surfaced to the user, who must give each one a category. This covers notes
from a vault predating PARA and any note arriving without one. A missing category is never
guessed.

The holding area is a narrow compatibility boundary, not a fifth category. Its queue can
list and preview regular Markdown files directly inside that directory, but previews are
read-only and holding notes cannot be renamed, dragged, linked from Quick Access, opened in
a second window, edited, or trashed. The only mutating action is filing a note into an
explicitly chosen PARA category.

The four PARA roots are fixed: they cannot be created, renamed, moved, reordered, or
deleted through the app. Folders below them remain ordinary user organisation. Moving a
populated folder within or across categories moves the whole subtree; when the destination
category changes, every descendant note is updated to that category and its identity,
links, Quick Access entry, and search visibility follow the move.

> An earlier draft had this the other way round, with the folder as the source of truth and
> frontmatter as a mirror. That was rejected: it let any program that moved a file silently
> recategorise a note.

### No time-based organisation

Notes are stored by category, never by when they were made. The upstream daily-notes
feature — a `Daily` folder, a calendar view, and a "new daily note" action — is **removed
entirely**, because it filed notes by date and produced the one kind of note with no
category.

---

## 5. Capture UX

A **global system-wide hotkey** opens a quick-capture overlay from anywhere, without
switching focus to the app. This directly serves BASB's emphasis on removing friction at
the moment of capture.

Flow:

1. Hotkey pressed → capture overlay appears
2. User types/pastes a title and a body, both required (#213), and picks a PARA category
3. Note is saved to the correct PARA folder
4. **AI similarity check runs**: if a semantically similar note already exists, the app
   surfaces it and offers to merge into / edit that note instead of leaving a duplicate

Step 4 is required for v1 feature-complete beta, not external alpha. External-alpha capture
ends after the note is safely stored and its semantic indexing work is durably queued.

Requires OS-level global hotkey registration on both Windows and Linux.

### Capture-time similarity (#9)

Decided 2026-10-05 (#9 comment 5998786646). The check exists to stop near-duplicates, and a
prompt that fires on weak matches teaches the user to ignore it, so it surfaces only notes
that say the same thing.

- **When it runs.** After a quick capture is saved, in the background: the overlay closes
  exactly as before and never waits on it. A note created in the app is checked once, the
  first time the user leaves it (switches note or closes it). Web clips are not checked. A
  note under 3 words is too short to judge. A check is kept for the vault in a small
  machine-local file while it waits its turn or runs, and stays kept if it fails, as it does
  while the embedding backend is unreachable, so quitting or restarting keeps it and sync
  never carries it (#216). It runs once the backend is back and the indexing queue is
  through: notes have been embedded, nothing is queued but unreadable notes, and no
  reconcile or rebuild is still filling the queue, including the one that follows opening
  the vault, or stopped part way or overlapped another with none completed alone since. It
  runs at the end of the pass, reconcile or rebuild that makes all three true; a pass that a
  reconcile or rebuild overlapped leaves it to the next pass. A reconcile or rebuild that
  starts before the checks finish stops them, as does a restore, import or sync batch that
  runs before they finish, or a note saved before they finish, and those left run once the
  queue is through again. A check still waiting for its first run is left to that run, so a
  quick capture's notification is never lost to a rerun.
  By then the notes saved offline are indexed too, so two duplicates written in the same
  offline session can match each other.
  A check kept while nothing is left to index, as when the backend comes back during the
  check itself or drops again during a rerun, waits for the next pass that embeds a note.
  It runs on the note's current text, wherever the note was renamed or moved to. It never
  expires: it leaves the list when it runs or when its note is deleted. A note counts as
  deleted only when it is found nowhere, which needs two things: every folder and note in
  the vault could be read (one that cannot may hold the note, moved), and no restore, import
  or sync batch ran while the vault was searched.
  Each result shows as its own ordinary card, newest first, with no cap, no notification
  and no summary.
- **What it compares.** The new note is embedded as a document, the way notes are indexed,
  and compared with every indexed note in all four categories (§12); the note itself is
  excluded. Only its first chunk's worth of text is embedded, the length every stored vector
  covers. A note counts as similar at a cosine score of 0.65 or more: midway between the
  fixture's reworded duplicates (0.769 to 0.850) and every other pair, same-topic notes
  included (0.533 at most), scored with live embeddinggemma (`similarity_calibration`). It is
  recalibrated when the embedding model changes. A note changed since it was indexed is left
  out until it is indexed again, since its stored passage may no longer be in it. Cards show
  the best 3, with "Showing 3 of N similar notes" when more pass.
- **What the user sees.** A card in the main window, bottom right, newest first, that stays
  until handled: the similar note's title, a "Similar" label, its best-matching passage (the
  reason for the match), and Append, Open, and Dismiss. There is one label, not a stronger
  second tier: the duplicates score 0.769 to 0.850 with no clean split among them. Each of the
  three actions ends the card, Open once the note is open. Cards live in memory only, and a
  check that finishes after a vault switch shows nothing. When the
  main window is not focused, and did not have focus when the capture overlay opened, a quick
  capture also raises a desktop notification, "Similar note found for your capture", that
  names no note (it can show on a lock screen); clicking it brings the main window forward.
  Several captures share one notification. A notification that cannot be sent logs one line;
  one the desktop hides under Do Not Disturb is accepted without a sign to the app, so it
  logs nothing.
- **Append.** The new note's text, title line included, goes at the end of the similar note
  under `---` and *Added from capture, <date>:*, and the new note moves to trash; if it cannot,
  or it changed outside the app while the append ran, the card says so and the new note
  stays. The similar note's history makes this undoable. Either note having changed since the
  check refuses the append, so nothing lands in a note the user has not seen as it is. An
  open note in either role is saved and closed first, then reopened once the append is done,
  unless it went to trash. Dismiss changes nothing.
- **Later.** An AI-assisted merge that explains the match and appends only what is new is
  #212.

### Command palette

The command palette is a keyboard shortcut to existing local actions: search; opening All
Notes, Quick Access, Tasks, Unfiled Notes, or Trash; choosing a built-in theme; toggling
source mode; and rebuilding keyword search. It does not add a separate command system,
run arbitrary code, switch vaults, or trigger AI or publishing work. New commands belong
there only when they use the same guarded action as the corresponding visible control.

---

## 6. AI

### Runtime and topology

- **Ollama** provides LLM + embedding inference. Embeddings come from `embeddinggemma`
  through the configured Ollama endpoint. Answers (Ask, the writing tools) come from the
  active AI provider, which today is an Ollama cloud model, so the excerpts an answer reads
  leave the tailnet for ollama.com. At beta, answers and embeddings move off Ollama to
  Anthropic or OpenAI models; that move re-embeds the vault and recalibrates the semantic
  score cutoff, and is tracked separately from #8.
- **whisper.cpp on the Windows desktop** provides audio transcription. (Ollama has no
  native speech-to-text — verified; a separate engine is mandatory.) It runs beside Ollama
  as a second desktop-side service, reached the same way.

  > **Corrected 2026-08-23.** An earlier draft said whisper.cpp was bundled and ran
  > locally on whichever machine recorded. That contradicted this section: it would have
  > run transcription on the GTX 1050 laptop, the exact hardware established as too weak.
  > Transcription now runs on the desktop like every other AI feature. Voice memos
  > recorded while the desktop is unreachable are stored as audio and **queued**, then
  > transcribed automatically on reconnect.
- The Linux laptop reaches the desktop's Ollama over **Tailscale**, a private WireGuard
  network joining only the two machines. Works from home or campus, requires no port
  forwarding, and exposes nothing to the public internet.

> Ollama has **no built-in authentication or rate limiting**. It must never be bound to a
> public interface. Tailscale is the security boundary — this is a hard constraint, not a
> preference.

`src-tauri/src/ai.rs` already supports Ollama alongside OpenAI/Anthropic, including custom
host configuration. Pointing it at a Tailscale address is close to a configuration change.

### Graceful degradation

When the desktop is unreachable (off, asleep, no Tailscale), the laptop must remain fully
usable:

| Works without AI | Requires AI backend |
| --- | --- |
| Capture, organize, browse | Semantic search |
| Keyword/full-text search | AI prompt window / Q&A |
| Editing, linking, graph view (explicit edges) | Related-note suggestions |
| Sync (between machines, and the Notion push) | AI-similarity edges |
| Recording voice memos (queued for later transcription) | Transcribing them |

Failures must degrade quietly, never block the core loop.

### AI scope — deliberately narrow

The AI **never files, tags, or categorizes automatically**. The user keeps full manual
control of organization. AI does exactly three things:

1. **Semantic search + Q&A** via a dedicated prompt/chat window ("what did I write
   about X")
2. **Similarity detection at capture time** (§5)
3. **Suggested links** — semantic similarity surfaces candidate connections which the user
   can promote to explicit links (§7)

External alpha exposes semantic retrieval itself. The Q&A, capture-similarity, and
suggested-link interaction surfaces arrive in v1 feature-complete beta.

### Ask (Q&A)

Ask is a third mode of the search overlay, beside Keyword and Semantic, so Q&A and search by
meaning share one surface. The design was settled with Nicolas on 2026-10-04; the full list
is the decisions comment on #8.

- **One-shot, as an experiment.** Each question runs its own retrieval and gets its own
  answer; there are no follow-ups. Beta ships it this way on purpose, to learn whether
  multi-turn chat is wanted before building it.
- **Reads every related chunk the model can hold.** Every chunk scoring at or above the
  semantic cutoff is read, best first, until the model's context window (less room for the
  answer) is full. For Ollama that is the window the model actually runs with: full capacity
  for cloud models, and for local ones the Modelfile's `num_ctx` or else Ollama's smallest
  default of 4k, since the OpenAI-compatible endpoint cannot ask for more. Other providers, or a failed lookup, get a 32k-token assumption; a failed lookup can hide a smaller local window, which that assumption would overflow. The budget counts UTF-8 bytes as tokens: a token covers at least one byte, so no script, emoji, or code can overflow the window, but ordinary English runs several bytes a token, so Ask reads well under what the window could hold. A model tokenizer is the upgrade; the 256-token allowance for the chat template stays an assumption. This budget is a known ceiling for the test: each answer
  shows "Read N of M related notes" (noting notes read only in part) and lists what it left out, which is the evidence for
  moving to a broader approach if it starts missing notes.
- **Grounded and cited.** With no chunk at or above the cutoff, the window says so and no
  model is called. Otherwise the model answers only from the excerpts, in the question's
  language, citing each statement as `[n]`; a marker naming no source is removed.
- **No exfiltration channel.** Excerpts can carry text written by anyone (a clipped page).
  Answers render as Markdown with no images, no links, and no raw HTML, so injected text
  cannot make the window fetch or offer a URL. Citations are the only clickable elements.
- **Kept in memory only.** The three latest answers stay until the app quits or the vault
  changes. Ask writes nothing: no note is created, modified, filed, or tagged.

---

## 7. Graph / mind-map view

A scrollable, zoomable node graph of the whole vault. `GraphView.svelte` (~1050 lines,
custom canvas renderer, no external graph library) is inherited and extended — we do
**not** swap in react-force-graph or Cytoscape.

Two visually distinct edge types:

| Edge | Meaning | Rendering |
| --- | --- | --- |
| Explicit link | User-created connection (wiki-link etc.) | Solid |
| AI similarity | Embedding-derived semantic relatedness | Dashed / lighter |

AI-similarity edges can be **promoted to explicit links** on user confirmation. Promotion
is always user-driven; the AI proposes, the user disposes.

External alpha renders explicit links only. Similarity edges and promotion are required for
v1 feature-complete beta.

The graph includes search, and shows connections between the currently-viewed note and
related notes.

---

## 8. Sync

> **Revised 2026-09-03 by [ADR-0002](adr/0002-machine-to-machine-sync-notion-becomes-read-only.md)**
> and reaffirmed 2026-09-13 by
> [ADR-0009](adr/0009-reaffirm-bundled-syncthing-sidecar-over-tailscale.md).
> Notion was previously the sync hub (**Desktop ⟷ Notion ⟷ Laptop**). It no longer is.
> That topology made attachments single-machine — Notion is text-only and free-tier caps
> uploads at 5MB — which is the limitation ticket #6 existed to explain to the user.
> Removing the limitation was cheaper than explaining it.

### Topology

**The two machines sync directly to each other: Desktop ⟷ Laptop.** This is the real sync —
full fidelity, including attachments — and it runs over the private Tailscale network the
machines already share. It needs no Notion account, no API token, and no internet.

**Notion is a read-only published view**, kept for the one thing it was actually chosen for:
notes reachable from anywhere, on a phone or in a browser, when neither machine is awake or
to hand.

### The sync engine is bundled, not written here

Sync is provided by **Syncthing bundled as an app-managed sidecar** (Tauri `externalBin`).
The app owns its lifecycle, configuration, and folder scoping. To the user, sync is a toggle
in Settings: nothing to install, no second application.

The sidecar remains paused between app-scheduled or user-requested batches. A batch acquires
the bulk-mutation lease and resumes the paired folder send-only, which receives the peer's
index but writes nothing. The first time anything is incoming, it creates a full-vault safety
backup outside the vault and only then lets the folder receive; a batch with nothing incoming
takes no backup (#14). It waits for convergence, pauses the folder again on every terminal path,
and rebuilds machine-local projections when it took its backup (changes were incoming).
Operational lifecycle, pinning, pairing, and verification details are recorded in
[syncthing-sidecar.md](syncthing-sidecar.md).

Tailscale is a separate, user-installed prerequisite. The app explains how to verify that
the paired machines can reach each other, but does not install, configure, or supervise
Tailscale. The Syncthing sidecar uses app-owned configuration and does not adopt or modify a
separately installed Syncthing instance.

This project does not author the sync engine. Deletion-versus-absence and move detection are
where file syncers go wrong, and this vault relocates notes between category folders as an
ordinary operation (§4 reconciliation) — the case a naive syncer handles worst is the one
this app performs most.

The accepted trade is **conflict semantics inherited rather than chosen**: a conflicting edit
produces a conflict copy on disk. See Conflicts below.

### Pairing

Two devices exchange identities **once, explicitly and in both directions** — each machine
shows its Syncthing identifier and shared vault identifier, and each accepts the other's
device identifier and Tailscale address. Both machines must begin with a copy of the same
vault; a mismatched vault identity is rejected rather than merging unrelated data.
Auto-pairing every device on the Tailnet is rejected: it would make network membership the
only protection on the vault.

### What syncs, and what must not

The boundary is **physical, not a configured ignore list**. Machine-local state lives outside
the vault entirely, so "sync the vault folder" is correct by construction.

| Path | Synced |
| --- | --- |
| Notes tree | yes |
| `.helixnotes/attachments/` | yes — the reason for this revision |
| `.helixnotes/trash/` | yes — a deletion that does not propagate is a resurrected note |
| `.helixnotes/history/` | yes |
| `.helixnotes/staging/` and `.helixnotes/vault_id` | yes |
| `.helixnotes/notion/` identity registry and maps | yes |
| Shared vault settings | yes |
| Search index (Tantivy) | **no** — machine-local, each machine builds its own |
| Semantic index | **no** — machine-local, each machine builds its own |
| Relocation/recovery manifests | **no** — sharing in-flight transaction state is a data-loss bug |
| Per-machine bookkeeping (sync state, repair issues) | **no** |
| Credentials, backups, and logs | **no** |

### Settings: machine-local by default

Settings are **machine-local unless both machines must agree for correctness.** The decisive
case: the AI endpoint differs per machine — the Desktop reaches Ollama at `localhost`, the
Laptop at the Desktop's Tailscale address (§6). Syncing that value would silently cost the
Laptop its AI. Backup paths differ per OS for the same reason.

Shared settings live in an in-vault settings file. The first is snapshot retention, which
must be shared or two machines pruning `history/` to different limits delete each other's
snapshots.

### Notion mapping

**Four separate Notion databases**, one per PARA category. A note moving between categories
means moving between databases — the push layer must handle this.

- **Read-only.** Notes are pushed for reading. Nothing flows back: not edits, not new pages.
- **Polling** for push; Notion's API rate limit is ~3 requests/second, so pushes are queued
  and metered.

**Notion write-back is deferred, not rejected.** A note created in Notion has no PARA
category, and this vault refuses uncategorised notes by construction (§4). Importing one
would mean guessing a category — which §4 forbids — or prompting for content that arrived
while the user was elsewhere. The holding area (§4) is the likely home when this is
revisited.

> **Future milestone**: Notion write-back, and real-time push via webhooks plus a
> tunnel/relay. Neither is v1.

### Offline-first

The app is fully usable with zero internet. Local storage is the working copy; sync between
machines is opportunistic reconciliation when both are reachable, and the Notion push is
opportunistic when online.

### Conflicts

When a note is edited on both machines before either observed the other's change, the app
**surfaces both versions and lets the user choose**. No silent last-write-wins overwrite.

Concretely, the bundled engine writes a conflict copy beside the original
(`note.sync-conflict-YYYYMMDD-HHMMSS-<device>.md`). The app **detects that pattern and pairs the
copy with its original**, presenting the choice above. A conflict copy is never surfaced as
an ordinary note — left alone it would be indexed under a machine-generated title and pollute
search, the graph, and PARA counts.

The app writes the same kind of copy itself when the open note changes or vanishes on disk
while the editor holds unsaved edits (a sync run, a conflict choice, or another app). The
draft goes durably to a copy beside the note, and the editor offers the same choice at once:
keep my edits, take the disk version, or compare. Until the user chooses, saves refresh that
copy and a close is refused rather than discarding the draft (#192).

### Externally-arrived notes

A note arriving from the other machine is, to this app, an external filesystem change. The
vault watcher drives search-index updates for such changes, through the same path the app's
own writes use — otherwise a synced-in note would appear in the tree but be invisible to
search. This also covers editing a note in another editor or restoring one by hand.
Changes made while the app was closed are found when the vault opens (§4).

Sync introduces a state the app has not had before: a file that is **correctly absent and
will arrive later**. This is never presented as broken or missing.

### Attachments

Binary attachments (PDFs, images, audio) sync between the machines like any other file. They
are still **never uploaded to Notion** — Notion receives text content, metadata, and
transcripts only, so a note read in Notion references attachments it cannot display.

> Current Notion plan is **free tier** (5MB/file upload cap). The local-only rule for Notion
> holds regardless of plan.

**Superseded:** attachments previously carried a **device tag** ("stored on: Desktop") because
they could only ever exist on one machine. With direct sync they exist on both, and the tag
answers a question that no longer arises. Ticket #6 is closed as superseded; what survives is
that an attachment which has not yet arrived reads as *not synced yet*, never as broken.

---

## 9. Project conventions

- **Repo**: public on GitHub from day one
- **Product identity**: **Second Brain** is the only user-facing name; executable and
  distributable packages use `second-brain`. The stable application identifier is
  `io.github.zulucodedesign.SecondBrain`.
- **Release line**: independent from HelixNotes, beginning at `0.1.0-alpha.1`. Upstream
  changes are integrated by merit, not by adopting upstream version numbers.
- **Updater**: disabled until Second Brain owns a GitHub release endpoint and signing key
  and signed updates pass on supported Windows 11 and Fedora packages. The inherited
  HelixNotes endpoint and key are never used.
- **License**: AGPL-3.0-or-later, inherited from HelixNotes. Any distributed modified
  version must remain open source. Upstream attribution must be preserved.
- **Upstream**: `upstream` remote points at `https://gitlab.com/ArkHost/HelixNotes.git`;
  upstream improvements can be merged in.
- **Verification**: the inherited `pnpm verify` runs typecheck, JS tests, Rust tests,
  clippy, and build. Keep it green.

HelixNotes is a separate product. Second Brain does not automatically import its
configuration or credentials. Users may explicitly open an existing Markdown vault.
Migration covers only mixed-name development builds already stored under the Second Brain
application identifier; it preserves data and credentials, replaces stale inherited launch
artifacts, and never deletes a vault. See
[ADR-0011](adr/0011-establish-an-independent-second-brain-product-identity.md).

---

## 10. Decisions considered and rejected

| Option | Why rejected |
| --- | --- |
| Electron | Heavier footprint; RAM matters with local AI |
| Native per-OS UIs | Two UIs to maintain solo |
| Green-field build | HelixNotes matches the target architecture closely enough to fork |
| Noteriv as fork base | MIT and on GitHub, but user preferred HelixNotes |
| Logseq / Joplin / AFFiNE | Electron-based, undermining the Tauri rationale |
| SiYuan | Block-database model, not plain-markdown-per-note |
| Foam | VS Code extension, not a standalone app |
| Peer-to-peer CRDT sync | Far larger than the rest of v1 combined. **Still rejected** — file-level sync is not CRDT sync (ADR-0002) |
| ~~External sync tool (Syncthing)~~ | ~~Superseded by the Notion-hub decision~~ — **reversed by ADR-0002.** The rejection was downstream of the Notion-hub choice, not independent of it. A sync engine is now bundled as an app-managed sidecar; the user still installs nothing |
| Writing the sync engine in this project | Tombstones, version vectors, and move detection, against a vault that relocates notes as routine — the reasoning that killed CRDTs (ADR-0002) |
| Notion as a third writer | Reintroduces three-way conflicts; Notion-created notes have no PARA category (ADR-0002) |
| AI auto-filing / auto-tagging | User wants manual control of organization |
| Passive related-notes sidebar | Superseded by prompt window + capture-time check |
| Browser extension for clipping | Doubles packaging/maintenance surface |
| Uploading attachments to Notion | 5MB free-tier cap; local-only is plan-independent |

---

## 11. Open engineering decisions

Carried forward into ticket breakdown — these are unresolved, not settled:

1. ~~**Embedding model**: which model, and how are embeddings invalidated on note edit?~~ —
   **resolved** by [ADR-0007](adr/0007-use-embeddinggemma-with-versioned-local-chunk-embeddings.md):
   fixed Ollama `embeddinggemma`, versioned chunk profiles, and re-embedding from Markdown.
2. ~~**Global hotkey**: Linux support varies across X11/Wayland~~ — **resolved** by
   [ADR-0001](adr/0001-linux-global-shortcuts-via-xdg-portal.md) and ticket #4: Linux
   registers through the XDG GlobalShortcuts portal only, never an X11 grab. X11 is
   untested, not promised.
3. **Notion schema**: exact property mapping between frontmatter and Notion database
   properties, including the identity/mapping table that links a local file to a Notion
   page ID. Narrower since ADR-0002 — the mapping is needed to *update* pushed pages, not
   to reconcile edits made in Notion.
4. ~~**Tailscale**: bundled guidance vs. assumed pre-installed by the user.~~ — **resolved**
   by [ADR-0009](adr/0009-reaffirm-bundled-syncthing-sidecar-over-tailscale.md): Tailscale
   is a user-installed prerequisite; the app provides setup and reachability guidance but
   does not install or manage it. Sync between machines is unavailable without it.
5. ~~**Multi-vault support**: inherited, kept, and unused.~~ — **resolved** by
   [ADR-0012](adr/0012-support-windows-11-and-fedora-with-one-logical-vault.md): each
   installation configures one logical vault; inherited multi-vault surfaces are removed.
6. **Conflict-copy UX**: the bundled engine's conflict semantics are inherited (§8). How the
   paired versions are presented, and whether a merge is ever offered rather than a choice,
   is unresolved.

---

## 12. Vaults, and why they are not categories

A **vault** is the whole second brain: the root folder holding the entire note collection,
plus a `.helixnotes/` folder carrying that collection's trash, attachments, version history,
holding area, and shared settings. The four categories live *inside* one vault. The
hierarchy is **one vault → four categories → notes**.

Since [ADR-0002](adr/0002-machine-to-machine-sync-notion-becomes-read-only.md), `.helixnotes/`
holds **only what is safe to sync**. Machine-local state — the search index, relocation and
recovery manifests, sync bookkeeping, and machine-local settings — lives outside the vault, in
the per-machine config directory. That boundary is what lets the whole vault folder sync
without an ignore list (§8).

Only one vault is open at a time: `active_vault` is a single value, and opening a vault
replaces the active search index.

**Decided 2026-09-13: support one logical vault and remove inherited multi-vault surfaces.**
Each installation configures one vault. The Windows and Fedora machines hold synchronized
replicas of that same vault. If an inherited configuration has several entries, migration
keeps the active entry and drops the other configuration references without modifying or
deleting any referenced directory. See
[ADR-0012](adr/0012-support-windows-11-and-fedora-with-one-logical-vault.md).

**Rejected: making each category its own vault.** It reads naturally — four categories,
four containers — but because only one vault is open at a time it would break features
this project has already committed to:

| Committed feature | What one-vault-per-category would do to it |
| --- | --- |
| Knowledge graph (§7) | Could only ever draw one category, so a Project linked to a Resource becomes unrepresentable — which is the point of the graph |
| Semantic search (§6) | Four separate indices; a question only searches the open category |
| Capture-time similarity | Could only compare against one category |
| Moving between categories | Becomes a cross-vault migration, losing index entry and version history |
| Holding area for uncategorised notes | Has no home, belonging to no category |

**If this is revisited**, the requirement to preserve is that search, the graph, and
similarity all see *every* note at once, regardless of category. Any change that scopes
them to one category at a time is the failure this rejection is about.
