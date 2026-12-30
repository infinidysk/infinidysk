---
name: infinidysk-review-triage
description: How to address CodeRabbit reviews and GitHub Code Quality / code scanning findings on an infinidysk PR, including replying, resolving threads and checking review state. Use when asked to address review comments, bot findings or PR feedback.
---

# Addressing reviews and scanning findings

## CodeRabbit

1. Reply to every comment with what you fixed (with the commit) or why you skipped or declined it.
2. Resolve **every** CodeRabbit thread, including skipped or declined ones, so CodeRabbit can review again.
3. Check that no CodeRabbit thread is still open, e.g. the `reviewThreads { isResolved }` GraphQL query and `resolveReviewThread`.
4. Check the PR review state. Resolving threads does not dismiss a changes-requested review. Incremental reviews are off in this repo, so a push does not review the fixes. The only way to clear the review is `@coderabbitai full review` (CodeRabbit rejects `@coderabbitai review`). A full review reads the whole diff again and often finds new edge cases, so requesting one after every fix never ends.
5. Request a full review only after you have handled every finding of the round, and at most twice per hour, which is CodeRabbit's included limit. If CodeRabbit answers "Review rate limited", wait until the time it names before you ask again. After three fix rounds on a PR, stop and report the open findings and the blocker to an authorized maintainer. Never dismiss a review just to bypass protection.

When findings come back as variants of one bug (for example, several races where a late async result changes newer UI state), stop patching each case. Fix the whole class once, name the class in the commit message and in your replies, and list the cases the fix covers.

## Code Quality and code scanning

In the same pass:

1. Wait for the current commit's quality and security analyses to finish.
2. List open alerts: `gh api --paginate "repos/<owner>/<repo>/code-scanning/alerts?ref=refs/pull/<n>/merge&state=open"`, and read the PR's review threads from the GitHub bots. Use `--jq` to keep only the fields you need.
3. Fix each finding, or dismiss it with a stated reason when it is a false positive or will not be fixed. Resolve its PR thread, when present.
4. After pushing fixes, wait for that commit's analyses and repeat. If analysis cannot finish, report the pass as incomplete.
