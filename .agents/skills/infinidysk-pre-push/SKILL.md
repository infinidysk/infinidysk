---
name: infinidysk-pre-push
description: Review your diff before every `git push` that changes `crates/` or `ui/`.
---

# Pre-push checklist

Check `git diff origin/main...HEAD` against the applicable items. Use the diff alone. Fix each finding or explain it in the PR description.

Keep the file under 700 words. Limit the list to ten checks. Replace the least useful check first.

## Rust (`crates/`)

1. **Stale reads.** Trace each decision or write based on an earlier read. Across an `.await` or lock release, check what another writer can change. Use one SQL statement, one `begin_write()` transaction, an exclusive guard or a revision check in the write. `Db::write_permit` allows concurrent writers.
2. **Hidden errors.** Trace timeouts, stalls, `.ok()`, `flatten()`, `unwrap_or_default()` and `Err(_)` to the action they allow. Path checks like `exists()` hide permission errors. Only `NotFound` means a path is absent. An unknown result must never justify deletion, key retirement or marking a pass clean or complete. Keep transient failures retryable. Continue independent folders, Arr instances and providers. Use "may" for uncertain results.
3. **Interrupted writes.** Assume an error, cancellation or restart between dependent writes. Find the transaction that covers both or show how a retry finishes from durable state without duplicating work. A `spawn_blocking` closure can outlive its caller. It must own its permit, lock and cleanup guard. Check how the next pass handles a late write.
4. **Input limits.** Find the byte or entry limit before buffering files, archives, child output or request bodies, or growing maps keyed by caller input. Check sizes and offsets for overflow before allocating or slicing. Bound the expanded total before each clone, repeat or range expansion. Count every path toward the same cap.
5. **Redaction.** For redactors and provider, proxy or database logs, classify the original text. Find all secret spans, merge overlaps, mask once, then truncate. Check for a test with overlapping or nested secrets.
6. **Test evidence.** Which assertion would fail without the guarded line? Check that the fixture reaches the guard. Rule out false passes from cache hits, fallback timeouts or unrelated errors. Assert the exact error or value when known. Bound waits, synchronize tasks without `sleep` or `yield_now`, and keep ports reserved until use. Avoid dependence on ambient `PG*` or locale variables.

## UI (`ui/`)

7. **Late results.** Assume responses arrive out of order. In `onSuccess`, `onError` and after `await`, compare the submitted selection, draft, dialog, viewer or settings `revision` with current state before updating it, closing a dialog or writing the query cache.
8. **Refresh and errors.** Focus refetch is off. For each new `useQuery` key, find the mutation, live event (`ui/src/live.ts`) or reconnect handler (`ui/src/layout.tsx`) that refetches it. Check `isError` with and without cached data. Show the error and last action outcome in both cases. Clear stale errors when inputs change.
9. **Translations.** Use whole messages. Never join fragments or insert translated labels. Mark server text with `lang="en"`. Use `Trans` to include it in a message. Give each independent count its own `_one` and `_other` forms. Pass the displayed rounded value as `count`. Feature PRs edit only the English catalog. Keep keys for wording fixes. Replace them for changed facts, numbers, actions or consequences.
10. **`DESIGN.md` checks.** Check `h-auto`, `p-0` and small links for a 24×24px hit area. If a form or dialog stays open after failure, show the error beside its actions with `role="alert"`. Use `title` only to repeat visible content. Wrap paths and errors with `break-words` or `break-all`. Require `TextConfirmDialog` for bulk deletes.
