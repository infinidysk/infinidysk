#!/usr/bin/env bash
# Prints the user-facing changes between two commits as a Markdown bullet list,
# one per commit subject, the same commit types release-please lists.
# Prints nothing when the range has no user-facing commits.
#
# Usage: edge-changes.sh <from> <to>

set -euo pipefail

if [[ $# -ne 2 ]]; then
  echo "Usage: $0 <from> <to>" >&2
  exit 1
fi

# --no-merges: a merged branch lists its own commits, as in release-please notes.
git log --no-merges --reverse --format=%s "$1..$2" \
  | { grep -E '^(feat|fix|perf|refactor|revert|build)(\([^)]*\))?!?: |^[a-z]+(\([^)]*\))?!: ' || true; } \
  | sed -E -e 's/ \(#[0-9]+\)$//' -e 's/^/- /'
