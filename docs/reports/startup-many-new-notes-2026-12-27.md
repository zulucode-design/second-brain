# Startup with many notes the search index does not have

Date: 2026-12-28. Base: `681da5d` (main). Candidate, and the commit every final timing was taken on:
`10ea36c` on `fix/startup-indexing`. The commits after it change only this report. Written and
measured by Claude. Sol, who did not write the change, reviewed it and repeated the Windows timings
on an earlier commit (see Verification).

## Result

The goal was a start at least 10 times faster when a vault has 10,000 or more notes to index.

- **Windows: reached** when the notes are new to the computer, for example after a sync or an
  import. That is the case that took over 20 seconds.
- **Windows, only the index missing:** when the antivirus already knows every file, 10,000 notes
  start about 5 times faster and 30,000 notes about 10 times. The new start takes about as long as
  it takes the window to appear, which leaves little to remove.
- **Fedora: not reached, and not reachable.** Starting with 10,000 notes that are already indexed
  takes most of the time a start with unindexed notes takes on main, so the whole of the work this
  change can remove is a fraction of a second. What remains is starting the web view and drawing
  the window.

Median milliseconds from launch:

| Machine | Notes | State before each launch | Usable, main | Usable, candidate | Ratio | Search complete, main | Search complete, candidate |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Windows | 10,000 | Newly copied notes, not indexed | 24,811 | 829 | 29.9 | 23,537 | 21,763 |
| Windows | 30,000 | Newly copied notes, not indexed | 81,992 | 1,249 | 65.6 | 78,387 | 73,121 |
| Windows | 10,000 | Notes already read once, not indexed | 4,479 | 827 | 5.4 | 3,277 | 2,364 |
| Windows | 30,000 | Notes already read once, not indexed | 12,319 | 1,213 | 10.2 | 8,745 | 5,748 |
| Windows | 10,000 | Already indexed | 2,640 | 1,337 | 2.0 | at launch | at launch |
| Windows | 30,000 | Already indexed | 6,619 | 2,745 | 2.4 | at launch | at launch |
| Fedora | 10,000 | Not indexed | 1,462 | 1,253 | 1.2 | 853 | 713 |
| Fedora | 30,000 | Not indexed | 2,590 | 1,726 | 1.5 | 1,596 | 1,425 |
| Fedora | 10,000 | Already indexed | 1,192 | 1,155 | 1.0 | at launch | at launch |
| Fedora | 30,000 | Already indexed | 1,790 | 1,739 | 1.0 | at launch | at launch |

"Usable" is the `startup-ready` sample of the app's own performance probe: the note list is drawn and
the last note is open in an editable editor. "Search complete" is the first moment the published
index holds every note. In the indexed state it holds them before the launch.

## Cause

On Windows with 10,000 newly copied notes, main spent about 21 of its 24 seconds on the first read
of each file. The antivirus checks a new file when it is first opened, about 2 ms a file, and more
threads did not make that faster beyond two. Indexing itself took under 2 seconds. That reading time
cannot be removed, so it had to stop blocking the window. It is also why search on Windows cannot be
complete much sooner than before.

## Change

- A vault that opens with more than 200 new or changed notes lists them by name and file time and
  reads them in a background pass, which files each note under its category and then indexes it.
- Search and the note list say how many notes are read. Search runs again when the pass ends.
- Until then, renaming and moving notes, pinning a note not read yet, restoring a backup, sync and
  the Notion push are refused with a message. Backup, import, repair and rebuilding search wait.
  Writing, creating and deleting notes works.
- Listing a note no longer opens its file a second time for its dates. This is what makes an
  already indexed start on Windows faster.

`docs/SPEC.md` describes the behaviour.

## Notes in the wrong folder

Notes whose category calls for another folder are moved when a vault opens. On main that also kept
the window closed. Fedora, 10,000 notes of which 9,999 are in the wrong folder, a fresh copy and no
index for each launch, three launches of each build in alternation, no warm-up launch:

| Build | Usable (ms) | Search complete (ms) |
| --- | --- | --- |
| main | 27,559, 28,194, 30,319 | 26,907, 27,556, 29,652 |
| candidate | 1,108, 1,090, 1,179 | 29,671, 30,749, 31,118 |

By the medians the window is usable 25 times sooner, and search is complete 3.2 seconds, or 11.6%,
later: 27,556 to 30,749 ms. An earlier run on `dc8b9c6` had it 4.6% later. The pass gives way to
saves between moves and indexes the moved notes in a second round (#288). After every
launch all 10,000 notes were there once, each in its category's folder. This was not measured on
Windows.

## Conditions

- **Windows:** Windows 11 Pro (10.0.26200), Ryzen 7 5700X, 32 GB, Microsoft Defender real-time
  protection on. Interactive desktop session. A series started only after five minutes
  without input. The launches ran in two sessions within 50 minutes. The program that ran the series
  was on the same computer, and the user's programs stayed open. No build, test or review ran during
  them. The alpha harness redirected the app's profile and restored it after each session.
- **Fedora:** Fedora 45, Core i5-9300H, 16 GB, NVMe disk. Headless compositor, private D-Bus,
  isolated profile. The desktop's own file indexer (localsearch) was busy during the whole run and
  used about one core, also after a wait of five minutes. The two builds alternate, so both had it.
  The charger stayed connected and the computer did not sleep. This was the only attempt on this
  commit. An earlier complete run on `dc8b9c6`, with the same indexer busy, gave these medians, main to
  candidate: 10,000 not indexed 1,570 to 1,429 ms and search 887 to 809 ms; 30,000 not indexed 2,717
  to 1,868 ms and search 1,734 to 1,599 ms; already indexed 1,236 to 1,237 ms and 1,816 to 1,769 ms;
  notes in the wrong folder 29,745 to 1,135 ms and search 29,085 to 30,433 ms.
- **Builds:** release builds of both commits, made on each machine with the same commands.
- **Fixture:** synthetic notes in the four category folders, all correctly filed, plus one note of
  5,000 words that the session reopens. The same files for both builds.
- **Order:** the two builds alternate. One launch of each build before each series is not counted,
  because the antivirus also checks a new program file: the first launch of any build is about a
  second slower.
- **Reset:** "newly copied" copies every note anew and deletes the search index before each launch.
  "Already read once" and Fedora's "not indexed" only delete the index, so the file cache is warm.
  "Already indexed" deletes nothing. Each is the same for both builds.
- Ollama was unreachable in every run, so semantic search did no work.

## Every sample

| State | Usable, main | Usable, candidate | Search complete, main | Search complete, candidate |
| --- | --- | --- | --- | --- |
| Windows, 10,000, newly copied notes, not indexed | 24952 24811 24973 24726 24007 | 864 811 805 832 829 | 23737 23537 23701 23438 22763 | 23035 21660 21668 21793 21763 |
| Windows, 30,000, newly copied notes, not indexed | 85679 81992 82012 81793 81980 | 1247 1238 1255 1317 1249 | 81979 78362 78387 78383 78391 | 73505 73364 72425 72972 73121 |
| Windows, 10,000, notes already read once, not indexed | 4479 4510 4453 4456 4557 | 843 824 827 826 831 | 3276 3297 3246 3277 3313 | 2406 2369 2364 2343 2340 |
| Windows, 30,000, notes already read once, not indexed | 12319 12336 12011 12160 12506 | 1165 1217 1178 1220 1213 | 8805 8830 8534 8630 8745 | 5705 5748 5876 5838 5709 |
| Windows, 10,000, already indexed | 2622 2640 2606 2715 2705 | 1336 1325 1365 1348 1337 | | |
| Windows, 30,000, already indexed | 6536 6929 6619 6896 6514 | 2738 2785 2747 2676 2745 | | |
| Fedora, 10,000, not indexed | 1450 1455 1462 1493 1478 | 1253 1248 1248 1267 1264 | 815 853 854 883 846 | 741 713 709 759 711 |
| Fedora, 30,000, not indexed | 2639 2580 2590 2549 2607 | 1766 1745 1726 1710 1725 | 1652 1627 1581 1596 1585 | 1465 1422 1425 1401 1439 |
| Fedora, 10,000, already indexed | 1183 1214 1186 1159 1205 1209 1192 | 1155 1147 1178 1211 1193 1143 1143 | | |
| Fedora, 30,000, already indexed | 1789 1761 1782 1790 1822 1798 1825 | 1884 1695 1708 1991 1779 1739 1732 | | |

**Set aside:** one uncounted warm-up pair on Windows, because someone used the computer while it ran.
No counted launch had input.

**An earlier complete run** of the same series on Windows, on `dc8b9c6`, before the faults that the
closing reviews found were fixed, gave these medians, main to candidate, usable: newly copied 24,544
to 829 ms and 81,366 to 1,256 ms; already read once 4,489 to 821 ms and 12,323 to 1,205 ms; already
indexed 2,572 to 1,301 ms and 6,582 to 2,838 ms, for 10,000 and 30,000 notes.

Every counted launch on both machines reported a start with an editable editor.

The same samples as JSON: [evidence](evidence/startup-many-new-notes-2026-12-27.json).

## Verification

- **Review:** Sol reviewed the whole branch at the candidate and closed the review as clean. Faults
  that stay open have an issue each: #287, #288, #290 and #291. Main has all of them but #288. The
  pull request names the commit of the final review.
- **Windows checks on the candidate:** types, 373 frontend tests (6 skipped), 820 Rust tests
  (9 ignored), formatting and clippy passed on Windows 11.
- **`pnpm verify` on the candidate:** passed on Fedora with 378 frontend and 862 Rust tests (10 ignored).
- **Tests that raced a thread:** CI on Windows once failed on
  `a_note_edited_to_the_end_of_the_pass_is_reported`, which passed only if a second thread ran often
  enough. It and four more tests now make their change at a fixed step of the pass (`a842a46`). With 24
  copies running at once at low priority, the old test failed in 8 of 24 runs, and each of the five
  new ones passed in 48 of 48.
- **Timings repeated by Sol**, who did not write the change, on `a262d0c`, an earlier commit of this
  branch, with separate runs. Windows, 10,000 notes, five launches of each build, medians: newly
  copied 24,955 to 921 ms, only the index missing 4,514 to 831 ms, already indexed 2,597 to 1,268 ms.
  With 30,000 newly copied notes only one pair was run: 81,146 to 1,791 ms. Fedora, 10,000 notes:
  not indexed 1,620 to 1,455 ms, already indexed 1,368 to 1,233 ms. Sol did not time the candidate.
- **Attempts to break it** by Claude Sonnet, on `a262d0c`, Fedora, release build, synthetic vaults:
  outside edits, renames, deletes and new files during the pass; unreadable and invalid files; 640
  saves, deletes, restores and outside changes racing the moves; five kills; twelve vault switches;
  a folder made unreadable during the pass. No note was lost and none came back after a delete. A
  kill, and at that commit also an ordinary quit, in the middle of a move left the note in both
  folders.
- **Quit in the middle of a move**, fixed after that: on the candidate, on Fedora, the window was
  closed 16 times while notes were moved, with no note left twice. A kill can still
  leave one twice, as on main (#285).
- **Kill during the pass:** on the candidate, on Fedora, 4 of 4 times the next launch indexed all
  30,000 notes.
- **Not exercised in the app while a pass runs:** sync, the Notion push, import and restoring a
  backup. A unit test covers that a restore is refused. For the others, that they are refused or wait
  was checked only by reading the code.
