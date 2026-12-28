# Startup with many notes the search index does not have

Date: 2026-12-27. Base: `681da5d` (main). Candidate, and the commit every
final timing was taken on: `dc8b9c6` on `fix/startup-indexing`. Later commits fix
faults found in review, in shipped code, so these timings are to be repeated on the final commit. Written and measured by Claude.
Sol, who did not write the change, reviewed it and repeated the Windows timings on an earlier commit (see Verification).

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
| Windows | 10,000 | Newly copied notes, not indexed | 24,544 | 829 | 29.6 | 23,261 | 21,238 |
| Windows | 30,000 | Newly copied notes, not indexed | 81,366 | 1,256 | 64.8 | 77,835 | 72,016 |
| Windows | 10,000 | Notes already read once, not indexed | 4,489 | 821 | 5.5 | 3,257 | 2,371 |
| Windows | 30,000 | Notes already read once, not indexed | 12,323 | 1,205 | 10.2 | 8,711 | 5,837 |
| Windows | 10,000 | Already indexed | 2,572 | 1,301 | 2.0 | at launch | at launch |
| Windows | 30,000 | Already indexed | 6,582 | 2,838 | 2.3 | at launch | at launch |
| Fedora | 10,000 | Not indexed | 1,570 | 1,429 | 1.1 | 887 | 809 |
| Fedora | 30,000 | Not indexed | 2,717 | 1,868 | 1.5 | 1,734 | 1,599 |
| Fedora | 10,000 | Already indexed | 1,236 | 1,237 | 1.0 | at launch | at launch |
| Fedora | 30,000 | Already indexed | 1,816 | 1,769 | 1.0 | at launch | at launch |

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
- Until then, renaming and moving notes, pinning a note not read yet, restoring a backup, sync and the Notion push are refused
  with a message. Backup, import, repair and rebuilding search wait. Writing, creating and deleting
  notes works.
- Listing a note no longer opens its file a second time for its dates. This is what makes an
  already indexed start on Windows faster.

`docs/SPEC.md` describes the behaviour.

## Notes in the wrong folder

Notes whose category calls for another folder are moved when a vault opens. On main that also kept
the window closed. Fedora, 10,000 notes of which 9,999 are in the wrong folder, a fresh copy and no
index for each launch, three launches of each build in alternation, no warm-up launch:

| Build | Usable (ms) | Search complete (ms) |
| --- | --- | --- |
| main | 29,745, 29,325, 32,428 | 29,085, 28,675, 31,755 |
| candidate | 1,164, 1,124, 1,135 | 30,099, 30,784, 30,433 |

By the medians the window is usable 26 times sooner, and search is complete 1.3 seconds, or 5%,
later. The pass gives way to saves between moves and indexes the moved notes in a second round. After
every launch all 10,000 notes were there once, each in its category's folder. This was not measured
on Windows.

## Conditions

- **Windows:** Windows 11 Pro (10.0.26200), Ryzen 7 5700X, 32 GB, Microsoft Defender real-time
  protection on. Interactive desktop session. A series started only after five minutes
  without input and stopped when input returned, so the launches are spread over more than
  three hours. The program that ran the series was on the same computer, and the user's programs
  stayed open. No build, test or review ran during a launch; a few small text files were edited during
  the first 10,000-note launches. The alpha harness redirected the app's profile and restored it after each session.
- **Fedora:** Fedora 45, Core i5-9300H, 16 GB, NVMe disk. Headless compositor, private D-Bus,
  isolated profile. The desktop's own file indexer (localsearch) used about one core during the whole
  run, for both builds, and waiting five minutes for it to end did not help. This was the third
  attempt. The charger was unplugged in the middle of the first, and the second was stopped early, so
  both were set aside for those reasons and not for their numbers. The first was complete. Its
  medians, main to candidate: 10,000 not indexed 1,740 to 1,542 ms and search 1,021 to 899 ms; 30,000
  not indexed 2,985 to 2,319 ms and search 1,886 to 1,945 ms; already indexed 1,517 to 1,451 ms and
  2,187 to 2,149 ms; notes in the wrong folder 35,381 to 1,595 ms and search 34,278 to 38,709 ms.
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
| Windows, 10,000, newly copied notes, not indexed | 24502 24683 24242 24544 24614 | 891 866 804 829 797 | 23172 23432 22938 23261 23357 | 22595 21125 21545 20894 21238 |
| Windows, 30,000, newly copied notes, not indexed | 80624 80393 81820 81580 81366 | 1256 1184 1281 1256 1212 | 77125 76944 78277 77900 77835 | 72016 71869 73024 71172 72706 |
| Windows, 10,000, notes already read once, not indexed | 4386 4534 4507 4488 4489 | 821 810 819 833 870 | 3210 3294 3347 3257 3228 | 2315 2374 2286 2371 2374 |
| Windows, 30,000, notes already read once, not indexed | 12350 12017 12230 12334 12323 | 1292 1350 1205 1181 1191 | 8718 8492 8711 8706 8726 | 6213 6094 5715 5837 5714 |
| Windows, 10,000, already indexed | 2572 2622 2528 2608 2541 | 1286 1301 1297 1347 1312 | | |
| Windows, 30,000, already indexed | 6563 6589 6708 6530 6582 | 2775 2636 2838 2843 2899 | | |
| Fedora, 10,000, not indexed | 1538 1608 1643 1522 1570 | 1486 1383 1429 1535 1400 | 880 887 989 864 898 | 861 809 794 907 800 |
| Fedora, 30,000, not indexed | 2717 2693 2732 2679 2812 | 1875 1856 1889 1868 1818 | 1677 1751 1734 1686 1772 | 1599 1588 1728 1659 1506 |
| Fedora, 10,000, already indexed | 1231 1236 1205 1238 1371 1238 1186 | 1417 1250 1237 1216 1273 1234 1199 | | |
| Fedora, 30,000, already indexed | 1845 1818 1817 1810 1799 1816 1783 | 1802 1795 1768 1785 1759 1707 1769 | | |

**Set aside:** three pairs of Windows launches with 30,000 newly copied notes, because someone used the
computer while they ran. The rule was set before their numbers were read, and each pair was run again.
They are not in the medians. Usable and search complete, in ms:

| Pair | Usable, main | Usable, candidate | Search complete, main | Search complete, candidate |
| --- | --- | --- | --- | --- |
| 1 | 68,032 | 1,182 | 64,559 | 71,715 |
| 2 | 94,414 | 3,947 | 89,407 | 73,848 |
| 3 | 82,145 | 1,333 | 78,181 | 74,458 |

Every counted launch on both machines reported a start with an editable editor.

The same samples as JSON: [evidence](evidence/startup-many-new-notes-2026-12-27.json).

## Verification

- **Review:** Sol reviewed the whole branch at the candidate and raised two findings that stay open as
  issues, #287 and #288, then closed the review as clean with them recorded.
  The pull request names the commit of the final review.
- **The test fix after the candidate:** `a842a46` changes five tests and nothing that ships. CI on
  Windows had failed on `a_note_edited_to_the_end_of_the_pass_is_reported`, which edited a note from a
  second thread and passed only if that thread ran often enough. The five tests that raced a thread
  this way now make their change at a fixed step of the pass, through hooks compiled only into tests.
  On Windows with 24 copies running at once at low priority, the old test failed in 8 of 24 runs, and
  each of the five new ones passed in 48 of 48. Four deliberate faults in the pass were each caught by the test that guards them.
  Release builds of `dc8b9c6` and `a842a46` were compared on Windows. They differ only in the commit
  id, the line numbers in log messages, and the stamps and hash order each build writes anew.
- **Windows checks on `a842a46`:** types, 371 frontend tests (6 skipped), 816 Rust tests (9 ignored),
  formatting and clippy passed on Windows 11.
- **Windows checks on the candidate:** types, 371 frontend tests (6 skipped), 816 Rust tests
  (9 ignored), formatting and clippy passed on Windows 11.
- **`pnpm verify` on the candidate:** passed on Fedora with 376 frontend and 859 Rust tests.
- **Timings repeated by Sol**, who did not write the change, on `a262d0c`, an earlier commit of this
  branch, with separate runs. Windows, 10,000 notes, five launches of each build, medians: newly
  copied 24,955 to 921 ms, only the index missing 4,514 to 831 ms, already indexed 2,597 to 1,268 ms.
  With 30,000 newly copied notes only one pair was run: 81,146 to 1,791 ms. Fedora, 10,000 notes:
  not indexed 1,620 to 1,455 ms, already indexed 1,368 to 1,233 ms. She did not time the candidate.
- **Attempts to break it** by Claude Sonnet, on `a262d0c`, Fedora, release build, synthetic vaults:
  outside edits, renames, deletes and new files during the pass; unreadable and invalid files; 640
  saves, deletes, restores and outside changes racing the moves; five kills; twelve vault switches;
  a folder made unreadable during the pass. No note was lost and none came back after a delete. A
  kill, and at that commit also an ordinary quit, in the middle of a move left the note in both
  folders.
- **Quit in the middle of a move**, fixed after that: on `b51f1c1` the window was closed 16 times
  while notes were moved, with no note left twice. A kill can still leave one twice, as on main (#285).
- **Not exercised while a pass runs:** sync, the Notion push, import and restoring a backup. That
  they are refused or wait was checked by reading the code, with no test and no run of the app.
