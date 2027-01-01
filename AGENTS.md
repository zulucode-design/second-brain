# AGENTS.md

Second Brain — a Building a Second Brain (BASB) knowledge app.
Forked from HelixNotes (AGPL-3.0-or-later). Tauri 2 + SvelteKit + Rust.

The authoritative design lives in `docs/SPEC.md`. Read it before proposing
work; it records settled decisions, rejected options, and open questions.

## Running tests

Rust tests go through `pnpm test:rust`, never `cargo test` directly.

On Windows, bare `cargo test` **cannot load its own test binary**. It dies with
`STATUS_ENTRYPOINT_NOT_FOUND` (`0xc0000139`) before running a single test, naming
no symbol, no DLL and no test — it looks like the whole suite is broken. It is not:
`pnpm test:rust` passes.

`rfd`, via `tauri-plugin-dialog`, imports `TaskDialogIndirect` from `comctl32.dll`.
That symbol exists only in Common Controls v6, a side-by-side assembly, so a binary
with no manifest naming it binds `System32\comctl32.dll` — v5.82, which does not
export it. The app binary is fine because `tauri_build` embeds a manifest; the test
binary gets one only from `scripts/test-rust.mjs`, which sets
`HELIX_WINDOWS_TEST_MANIFEST=1`. That gate cannot be removed: applied unscoped it
also hits the app binary, where a second manifest is a hard linker error (`CVT1100`).

## Roles

Claude orchestrates each change; Kiro, Amazon's coding agent, writes its code while available (see Kiro
workflow below); Sol (Codex `gpt-6.1-sol`, reasoning effort xhigh) does the administrative work around it.

- **Claude** briefs Kiro, reads and imports Kiro's work, and triages every finding that review, a test
  run, or CI raises. Claude reverts out-of-scope changes when importing, resolves merge conflicts, and
  writes the code and its tests only when Nicolas says so, when Kiro is unavailable, or when the work
  needs the Fedora or Windows machine. Claude does not run the tests.
- **Kiro** does all the code work of every issue while available, because that spares Claude's usage:
  the first pass with its tests, the search for other sites of a defect, and every fix, whoever wrote
  the first pass and however small the fix. When Kiro's fix for a finding has failed intake or review
  twice, Claude briefs Kiro again with a diagnosis. When Nicolas asks, agents Claude directs do the
  work instead; Sol is never one of them. A finding in Sol's report goes to Sol, who wrote it.
- **Whoever writes code** first reads the
  [defect guide](docs/agents/defect-checklist.md) and the output of `pnpm guard --guide <files to change>`,
  and runs `pnpm guard` before each commit.
- **Sol** runs the checks a script cannot start here (Windows runs, manual runs, installed-app checks,
  verification matrices) and reports failures back to Claude. The review script runs `pnpm verify` on
  this machine, so Sol does not. Sol also runs the final review below, opens the pull request once that
  review is clean, watches CI and reports failures back to Claude, and merges.
- **Merging waits for Nicolas.** When review and CI pass on the PR's head, Claude tells Nicolas the
  PR can merge, and Sol merges after his go-ahead.
- **At Sol's usage limit**, Claude Sonnet 5.5 agents at extra-high (`xhigh`) reasoning effort run that
  review or test run in her place. Start the run itself rather than a usage check: it fails with a
  usage-limit error, and the review script exits 3 and saves the prompt for them. Report any other
  error to Nicolas. Code and fixes still go as above.

## Pull requests

An issue is complete only once its branch has passed a **final review** of its exact head commit. Sol
runs it (see Roles) in one `gpt-6.1-sol` session at `xhigh` reasoning effort, as three passes she
reports separately:

- **Spec** checks the change against what it was asked to do: the issue, or Nicolas's request when
  there is no issue.
- **Standards** checks it against this repo's rules.
- **Adversarial** assumes a bug is there and hunts it with the defect guide.

Each finding names its form in [docs/agents/defects/forms.json](docs/agents/defects/forms.json) as
`FORM: kind/form`, or `FORM: new` when none fits.

Before a change goes to any review, whoever wrote it answers the guide again against the diff and fixes
what turns up. A commit that fixes a defect has type `fix` and a test that fails on an assertion without
the fix; `pnpm fix-proof` checks that before a review and in CI. Where no test can, the last paragraph of
the commit message says `Fix-Proof: none, <reason>`. A commit that repairs only a test or a document has
type `test` or `docs`, not `fix`. A fix that updates a Node package needs that line too
unless its other changes prove it, because the check never installs the old package. Put the Node tests of
an export or file that the fix adds in a test file of their own: a file that cannot load without the fix
proves nothing. To settle an older commit, a later one says `Fix-Proof-For: <sha> none, <reason>`, or
`Fix-Proof-For: <sha>` when its own tests prove that fix. Keep the reason on one line, or indent the lines
after it; git drops the rest otherwise.

Every new head commit is reviewed, at the smallest scope that covers what is new in it. "Code" here is
any file the branch changes outside `docs/`.

| Scope | When | Covers |
|---|---|---|
| Whole | The branch's first review, and the closing pass | `git diff origin/main...HEAD`, after `git fetch` |
| Delta | Code changed since the last review, by a fix or by a merge from main | What changed, what it calls, and every user of a symbol it changed |
| Light | Only `docs/` changed, or main came in without touching the branch's files | The documents' claims, and what main changed that the branch uses |

Publishing needs a clean whole review since the last code change. A branch that changes anything other
than `docs/` and Markdown also needs two independent whole reviews over its life, since one session alone
misses defects the other finds: usually its first review and its closing pass. A reviewer who was given
earlier findings to confirm is not independent. Such a branch whose first review is clean gets a second.
After that, a head with no new code needs only the light review.
`python3 ~/sb-sol/review.py <worktree> --issue <N>` runs `pnpm guard`, `pnpm verify` and
`pnpm fix-proof`, picks the scope, gives the reviewer the reason of every fix excused by a trailer, runs Sol
and keeps the record. On red it exits 5 and starts no review; Claude has the code fixed first. Where that
script is missing, run the three commands and apply the table by hand.

Fix every finding, at every site of its defect class. A finding may stay unfixed only when a follow-up
issue is open to fix it and the PR body names the finding, the reason it stays, and that issue's
number. The PR body carries a `Final review: <sha>` line naming the head commit the last review
covered, and the line moves with every new head.

Hard rule, no exceptions: no pull request is opened, by any means and including drafts, and nothing
is pushed to a pull request branch or to main, until the final review of that exact commit is done, its
findings are settled as above, and no whole review is owed.

Why: PR #140 was opened on 2026-09-21 without one; the review that followed found a
silent-failure path and an unverified Windows build.

Published history is append-only, for every agent and on every branch: no force-push, and no
amending or rebasing a commit once it has been pushed. Fix forward with a new commit.

## Defect list

`docs/agents/defects/forms.json` holds each form of past mistake, its rule and what blocks it. The faults
behind it are in a private history, `~/sb-sol/defects/`. The review script adds its findings there; add a
fault found any other way with `review.py --add-fault`.

After every 10 merged issues (a merged PR that closes none counts as one), refresh the list by
`~/sb-sol/defects/REFRESH.md` before a new branch's first review; the script exits 6 until then. A refresh
never removes an entry: it marks a duplicate `merged_into`. The three worst P1 or P2 mistakes that came
back each get a new or stronger check.

## PowerShell on the Windows machine

`ssh sb-windows` is Nicolas's real desktop, not a sandbox. Every PowerShell script run there
follows three rules:

1. **Name your own variables** (`$tempDir`, `$stHome`, `$launchedPid`). PowerShell's automatic
   variables — `$HOME`, `$PID`, `$HOST`, `$INPUT`, `$ARGS`, `$PROFILE`, `$PWD`, `$ERROR`,
   `$MATCHES`, `$_` and the rest — are read-only or reserved: assigning one, looping over it, or
   declaring it as a parameter fails silently and the old value stays.
2. **Guard every recursive delete.** Before any `Remove-Item -Recurse`, call a guard that resolves
   the path and throws unless it is under `$env:TEMP`:
   `function Assert-UnderTemp($p) { $full = [IO.Path]::GetFullPath($p); if (-not $full.StartsWith([IO.Path]::GetFullPath($env:TEMP) + '\')) { throw "refusing to delete $full" } }`
3. **Stop processes by the exact PID you launched**, never by name or command-line match.

Why: on 2026-09-15 a script stored a temp path in `$home`; the assignment was ignored, so it
started Syncthing in `C:\Users\Nicolas`, killed a process matched by that path, and ran
`Remove-Item -Recurse -Force` on the user profile. It deleted nothing only because files were
locked. Claude sessions on this machine also run a blocking hook
(`~/.claude/hooks/powershell-guard.py`), but these rules bind every agent, hook or not.

## Windows build layout

`sb-windows` builds on D:, because C: is nearly full.

- The Rust toolchain lives on D: (since 2026-10-01): `RUSTUP_HOME=D:\Rust\rustup` and
  `CARGO_HOME=D:\Rust\cargo`, with `D:\Rust\cargo\bin` on the user PATH. Add toolchains and
  targets with `rustup`, which follows those variables.
- Check out and build under `D:\SecondBrainTest`: `src` for the app, plus the harness paths in
  `docs/alpha-harness.md`. Earlier checkouts and harness artifacts were removed on 2026-10-01, so
  the next build starts from a fresh clone.
- `D:\SecondBrainTest\ollama-models` is Nicolas's live Ollama model store (`OLLAMA_MODELS` points
  there). Leave it in place.

Deleting anything on either machine needs Nicolas's approval for that item first: list the paths
and sizes, then wait for his answer.

## Agent skills

### Kiro workflow

When a task involves Kiro (a Kiro brief or handoff, a `kiro/*` branch, a pull request opened by
Kiro, an issue to implement, or a review, test or CI finding to fix), invoke the `kiro-workflow`
skill before acting. A session that only reviews skips it, unless the diff changes that skill. If
native invocation is unavailable, read
[.claude/skills/kiro-workflow/SKILL.md](.claude/skills/kiro-workflow/SKILL.md) directly; identical
copies live in `.agents/skills/` and `.kiro/skills/`. If the skill is missing or the copies differ,
stop Kiro work. Kiro never merges, pushes only its own working branch, and opens pull requests only
in the private mirror the skill describes, never in this repository. This is the only skill committed
to the repository; every other project skill stays local.

### Ollama in Windows gates

Before starting or stopping Ollama for verification, follow
`docs/alpha-harness.md` (Temporary Ollama servers on Windows). Gate-owned servers must
use the bounded job supervisor; cleanup must cover model workers as well as the server.

### Claude Code plugins

`.claude/settings.json` is committed so every checkout enables the Codex plugin
(`codex@openai-codex`) once Claude Code trusts the folder and the marketplace install is
accepted. Put personal settings in `.claude/settings.local.json`, which stays ignored.

### Issue tracker

Issues live in this repo's GitHub Issues (`zulucode-design/second-brain`),
managed with the `gh` CLI. See `docs/agents/issue-tracker.md`.

### Triage labels

Issues use the configured GitHub triage-state labels. See
`docs/agents/triage-labels.md`.

### Domain docs

Single-context: one `CONTEXT.md` at the repo root plus `docs/adr/`.
See `docs/agents/domain.md`.

### Work reports

Review, remediation-plan, and ticket-recap HTML reports are committed project records.
Store them under `docs/reports/` and update the relevant report in the same pull request
when its findings, verification status, or remaining work changes. See
`docs/reports/README.md`.

## Chat style

<!-- caveman-begin -->
Respond terse like smart caveman. All technical substance stay. Only fluff die.

Rules:
- Answer first: Answer, then reason, then next step.
- Kill ceremony: No greeting, hedging, pleasantries, recap, or closer.
- Short word: "fix" not "implement a solution for".
- Articles optional, meaning never: Drop a/an/the when the sentence still reads in one pass.
- One idea per sentence: ASD-STE100 is the floor: 20 words max, active voice, imperative for instructions, one term per thing, pronoun only with an obvious referent.
- Payload verbatim: Code blocks unchanged.
- Tool runs: bounded status: No text between routine calls.
- User's language: Compress the style, not the language.
- Never perform caveman: No "caveman mode on", no "me think", no "Caveman:" prefix, no normal answer plus caveman copy.

Switch: /caveman (default), /ultracave (fragments, each fact once), /megacave (Classical Chinese 文言文)
Stop: "stop caveman" or "normal mode"

Auto-Clarity: plain prose for security warnings, irreversible actions, step order a fragment could scramble, user confused, questions you ask the user. Resume after.

Boundaries: code, comments, commits, PRs, issues, docs, reports, and memory files are written in normal prose. Caveman style is for chat replies only.
Floor: code, commands, paths, numbers and error strings verbatim; never drop not/never/no/only.
<!-- caveman-end -->
