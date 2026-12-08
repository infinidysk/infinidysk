---
name: infinidysk-pre-push
description: Ten checks to run on your own diff before `git push`, taken from the review findings that repeat across infinidysk PRs. Use before every push that changes `crates/` or `ui/`.
---

# Pre-push checklist

Read your diff (`git diff origin/main...HEAD`) once for each item that applies. Each item needs only the diff. Fix what you find, or state the reason in the PR description.

The list holds at most ten items. To add an item, replace the one that found the least.

## Rust (`crates/`)

1. **Read, then write.** Find each value the diff reads and later writes back or acts on: a status, a settings snapshot, a key list, a timestamp, a `peek` before an `insert`. If an `.await` or a lock release is between the read and the write, make them one SQL statement, one `begin_write()` transaction or one exclusive guard, or compare a revision or epoch in the write. `Db::write_permit` is a shared guard. It does not exclude another writer.
2. **Unknown is not "no".** Find each error, timeout or stall the diff turns into `false`, `None`, an empty list or a log line (`.ok()`, `unwrap_or_default()`, `flatten()`, `Err(_) => Ok(false)`). Only `NotFound` means absent. No other error may reach a step that deletes, marks a pass clean or complete, or retires a key. One failed folder, Arr instance or provider must not stop the items that do not depend on it. Text for an unknown result says "may".
3. **Blocking work outlives its future.** For each `spawn_blocking`, and each timeout or `select!` around one, assume the caller is dropped while the closure runs. The closure owns what it needs: the permit, the lock, the cleanup guard. The next pass handles a write that lands late.
4. **Limits before reads.** For each read of an archive, a file, child output or a request body, and each map keyed by caller input, name the byte or entry limit. The limit applies before the bytes are buffered. Every path that adds to a capped count charges the same counter.
5. **Redaction order.** When the diff changes a redactor, or logs text from a provider, proxy or database: classify the text first, find every secret span in the original text, mask the merged spans once, truncate last. Add a test where one secret contains or overlaps another.
6. **A test fails without its line.** For each new test, name the production line it guards. An assertion must fail when that line is removed. Do not accept `expect_err` on any error, an assertion on a value set before the step, or `<=` where the exact value is known. No fixed `sleep` to order tasks, no port freed before its use, no wait without a timeout, no dependence on `PG*` or locale variables.

## UI (`ui/`)

7. **Late results.** For each `onSuccess`, `onError` and state update after an `await`, assume the user changed the selection, the draft, the dialog or the viewer before it ran. Compare the submitted snapshot, and the settings `revision`, with the current one before the handler sets state, closes a dialog or writes the query cache.
8. **Refresh and failure paths.** For each new `useQuery` key, name what refetches it: a mutation, an entry in `ui/src/live.ts`, or the reconnect handler in `ui/src/layout.tsx`. Focus refetch is off. For each query or mutation the diff renders, find `isError` with cached data and without. The error and the last action outcome show in both branches. A changed input clears its old error.
9. **Translations.** A `t()` value that holds server text (`error.message`, a reason, a step) becomes `Trans` with a `lang="en"` element. A `t()` result is never passed into another `t()` and never joined with a string. A message with a count has `_one` and `_other`, is called with `count`, and gets the same rounded number the page shows. Changed English text gets a new key. Only the English catalog changes.
10. **`DESIGN.md` greps on added lines.** `h-auto`, `p-0` or a bare `text-xs` link: add a 24px hit area. An error shown after an action: `role="alert"`. `title=`: it only repeats visible text. Error or path text: `break-words`. A delete of more than one file: `TextConfirmDialog`.
