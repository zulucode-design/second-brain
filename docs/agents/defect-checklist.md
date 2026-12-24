# Defect checklist

The defect classes that keep reaching review in this repo, most frequent first. The author answers
every item against the diff before asking for review. The reviewer then hunts them again.

For each changed function, follow its callers and what it calls, and ask:

1. **Races and ordering.** What can change between the check and the act: a vault switch, a rename, a
   second window, a cancel, a newer request? Can a stale result still be applied? Is a lock held
   across slow work, or are two locks taken in opposite orders?
2. **Half-applied state.** Make each step fail in turn, by an error, a kill or a full disk. What is
   left behind? Do the later, independent cleanup and restore steps still run? Does one bad item stop
   the batch?
3. **Errors read as an answer.** Is "could not read" kept apart from "absent", "empty" and "done"? Is
   the first real error the one reported?
4. **Bypassed guards.** Which other paths reach the same state: shortcut, palette, timer, import, bulk
   operation, startup, the other platform's code? Does each one have the guard?
5. **Two decoders.** Do two code paths decode, compare or locate the same thing differently, such as
   lossy against strict text, or a raw path against a resolved one?
6. **Windows against Linux.** Separators, case, non-UTF-8 names, links and junctions, sharing
   violations, process and task handling.
7. **Libraries.** Does the changed call do what the code assumes, checked in the installed version's
   source? What happens to data an older version wrote?
8. **Tests.** Would the test fail with the fix removed? Does it run the production sequence, or a fake
   that skips the step at risk? Does it depend on timing?
9. **Growth.** Does work now grow with vault size where it did not before?

## Sweep the class

A confirmed defect is a class until a search says otherwise. Before anyone edits:

1. Name the class in one sentence, by what goes wrong rather than where.
2. Read the whole path the defect sits on, on both platforms, into the body of every function it calls
   and down to the last step each one runs. List every other site as `path:line` with the sequence that
   fails.
3. Drop a site with no concrete sequence. Handle the rest together, inside the shared helper when there
   is one.

Make the sweep its own read, apart from the review and from the fix. In #252, "a failed step skips the
independent steps after it" came back at new sites in review rounds 3, 4 and 5. Rerun on the round 3
commit, a review told to sweep as it went found none of the later rounds' sites. A separate sweep found
three of the five defects that rounds 4 to 6 went on to report, in under three minutes.
