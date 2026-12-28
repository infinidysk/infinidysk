#!/usr/bin/env bash
# Print the Discord notes below the edge or nightly build heading.
# Usage: dev-build-notes.sh <previous commit or tag> <description of previous build>

set -euo pipefail

FROM=$1
SINCE=$2
REPO="https://github.com/$GITHUB_REPOSITORY"

# A missing or unrelated previous image must never turn into a full history or release diff.
if [[ -z "$FROM" ]] || ! git merge-base --is-ancestor "$FROM" "$GITHUB_SHA" 2>/dev/null; then
  printf 'Could not compare this build with %s.\n\nCommit: %s/commit/%s\n' "$SINCE" "$REPO" "$GITHUB_SHA"
  exit 0
fi
if [[ "$FROM" == "$GITHUB_SHA" ]]; then
  printf 'Rebuilt the same commit as %s.\n\nCommit: %s/commit/%s\n' "$SINCE" "$REPO" "$GITHUB_SHA"
  exit 0
fi

# Keep the same commit types as release-please. Merged branches list their own commits.
CHANGES=$(git log --no-merges --reverse --format=%s "$FROM..$GITHUB_SHA" \
  | { grep -E '^(feat|fix|perf|refactor|revert|build)(\([^)]*\))?!?: |^[a-z]+(\([^)]*\))?!: ' || true; } \
  | sed -E -e 's/ \(#[0-9]+\)$//' -e 's/^/- /')

FROM_REF=$FROM
if [[ "$FROM" =~ ^[0-9a-f]{40}$ ]]; then
  FROM_REF=${FROM:0:12}
fi
COMPARE="$REPO/compare/$FROM_REF...${GITHUB_SHA:0:12}"
if [[ -z "$CHANGES" ]]; then
  printf 'No user-facing changes since %s.\n\nAll changes: %s\n' "$SINCE" "$COMPARE"
elif SUMMARY=$(printf '%s\n' "$CHANGES" | bash "$(dirname "$0")/summarize-release-notes.sh" --type dev --version "$LABEL"); then
  printf '%s\n\nAll changes since %s: %s\n' "$SUMMARY" "$SINCE" "$COMPARE"
else
  printf '**Changes since %s**\n%s\n\nAll changes: %s\n' "$SINCE" "$CHANGES" "$COMPARE"
fi
