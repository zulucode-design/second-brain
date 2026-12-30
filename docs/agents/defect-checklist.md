# Defect guide

The kinds of all 1,559 past faults, worst first. Read this before you write code; the reviewer uses it too.
Follow each changed function to its callers and what it calls. Apply every line:

- **race**: What can change between check and act: vault switch, rename, second window, cancel, newer request? Recheck after each wait, drop stale results. Replace the open note through `runActiveDocumentMutation`.
- **half-applied**: Fail each step by error, kill, full disk. Journal multi-file changes (`vault/relocation.rs`), write with `durable::replace`, run every cleanup step through `everyStep`, continue past a bad item.
- **error-as-answer**: Keep "could not read" apart from absent, empty and done (`search::is_absent`). After an incomplete walk, delete nothing. Report the first real error.
- **platform**: Windows differs in separators, case, non-UTF-8 names, links, junctions, open files and process trees. Use `vault/path.rs` and `utils/paths.ts`.
- **deadlock**: Release one `AppState` lock before taking the next. Hold none across slow work. Give external calls a timeout.
- **library-assumption**: Check a call in the installed version's source. Open data an older version wrote. Build HTTP clients in `tls.rs`.
- **input-validation**: Read front matter with `parse_frontmatter`; never default an unread field. Name files with `sanitize_filename`.
- **security**: Check every path from the UI, a server or a journal with `ensure_scoped_path`. Fetch note URLs through `safe_fetch`. Log no note text or secret.
- **bypassed-guard**: Guard the action, so shortcut, palette, timer, import, bulk operation, startup and the other platform meet it. Delete only what this run made.
- **contract**: Markdown must survive two save-load cycles, and the last release's settings must load. Decide who owns a value: vault, machine or provider.
- **lifecycle**: Give each process, listener and timer an owner that ends it. Any window may be gone. Keep one `Editor` across layouts.
- **spec-miss**: Follow the feature to a control users reach at every size. Enforce a rule where all callers pass. Give each refusal a way out.
- **two-decoders**: Decode, compare and locate in one place: `is_ignored_by_index` for notes, `canonicalize` for paths, `ConfiguredAiProvider` for providers. Never reopen a file from lossy text.
- **growth**: Does work now grow with vault size? Scan nothing per item, keystroke or own write (`OwnWrites`). Pause retries.
- **ui-state**: Refresh every view of a change, the open note too. Reread a note before a row action. Place popups with `clampMenuPosition`.
- **agent-process**: Stop processes only by a PID you started. Look inside a path before deleting it. Prove the cause before fixing.
- **build-packaging**: Use `pnpm verify` and `pnpm test:rust`. After a rename, search for the old name; after a dependency change, diff the lockfiles.
- **test-isolation**: Give the app under test its own profile, keyring names and Ollama port. Restore what else you change, even after a crash.
- **duplicate-logic**: Search for a helper before writing one. All windows and layouts share one.
- **weak-test**: Run the production sequence, not a fake without the risky step. Remove the fix: the test must fail. Wait for conditions, not time.
- **false-claim**: State only what you ran or traced on this commit; else write "unproven". Correct comments you outdated.
- **ai-output**: Measure score cutoffs with the shipped model.
- **accessibility**: Use native controls. Name icon buttons.

## Rules for your files

Before you write, run `pnpm guard --guide <paths>` with the files you will change, and follow each
rule it prints from `docs/agents/defects/forms.json`. Before each commit run `pnpm guard`. It catches only
what a script can see.

## Sweep the class

A confirmed defect is a class until a search says otherwise. Before anyone edits:

1. Name the class in one sentence, by what goes wrong, not where.
2. Read the whole path the defect sits on, on both platforms, into every function it calls and down to
   the last step. List every other site as `path:line` with the sequence that fails.
3. Drop a site with no such sequence. Fix the rest together, in the shared helper if there is one.

Sweep in a read of its own, apart from review and fix. In #252 that found three of five later defects; a
review told to sweep found none.

This list is a starting point, not a limit.
