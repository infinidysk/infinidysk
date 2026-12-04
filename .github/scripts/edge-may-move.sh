#!/usr/bin/env bash
# Tells whether the `edge` image tag may move to $GITHUB_SHA.
#
# Prints the commit `edge` points at now (empty when the registry has no `edge`).
# Exit codes:
#   0  `edge` may move: it does not exist, or it is at $GITHUB_SHA or an ancestor of it.
#   1  `edge` stays: it is at a newer or unrelated commit.
#   2  the registry or GitHub could not answer; retry later. Never treated as a yes,
#      so an outage cannot let an older build overwrite `edge`.
#
# Required env: IMAGE, GITHUB_SHA, GITHUB_REPOSITORY, GH_TOKEN

set -euo pipefail

: "${IMAGE:?IMAGE is not set}"
: "${GITHUB_SHA:?GITHUB_SHA is not set}"
: "${GITHUB_REPOSITORY:?GITHUB_REPOSITORY is not set}"

errors=$(mktemp)
trap 'rm -f "$errors"' EXIT

if ! index=$(docker buildx imagetools inspect --raw "$IMAGE:edge" 2> "$errors"); then
  if grep -q 'not found' "$errors"; then
    printf '\n'
    echo "edge does not exist yet; it may move to $GITHUB_SHA" >&2
    exit 0
  fi
  echo "::error::cannot read $IMAGE:edge: $(head -c 500 "$errors")" >&2
  exit 2
fi
current=$(jq -r '.annotations["org.opencontainers.image.revision"] // empty' <<< "$index")
printf '%s\n' "$current"
if [[ -z "$current" ]]; then
  echo "::error::$IMAGE:edge has no revision annotation; cannot tell whether $GITHUB_SHA is newer" >&2
  exit 2
fi

# `compare/A...B` reports how B relates to A.
if ! status=$(gh api "repos/$GITHUB_REPOSITORY/compare/$current...$GITHUB_SHA" --jq .status); then
  echo "::error::cannot compare edge ($current) with $GITHUB_SHA" >&2
  exit 2
fi
case "$status" in
  ahead | identical)
    echo "edge is at $current; $GITHUB_SHA is $status" >&2
    exit 0
    ;;
  *)
    echo "edge is at $current; $GITHUB_SHA is $status, so edge stays" >&2
    exit 1
    ;;
esac
