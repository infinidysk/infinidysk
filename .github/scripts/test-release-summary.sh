#!/usr/bin/env bash
# Deterministic tests for release summaries and Discord build notes.

set -euo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
BODY_SCRIPT="$ROOT/.github/scripts/release-body-summary.sh"
SUMMARIZE_SCRIPT="$ROOT/.github/scripts/summarize-release-notes.sh"
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

failed() {
  echo "FAIL: $1" >&2
  exit 1
}

assert_eq() {
  local name=$1 expected=$2 actual=$3
  if [[ "$expected" != "$actual" ]]; then
    printf 'FAIL: %s\n--- expected ---\n%s\n--- actual ---\n%s\n' "$name" "$expected" "$actual" >&2
    exit 1
  fi
}

# --- release-body-summary.sh tests ---

CHANGELOG=$(cat <<'EOF'
## [2.1.0](https://github.com/infinidysk/infinidysk/compare/v2.0.0...v2.1.0) (2026-12-06)


### Features

* **api:** add something useful ([#100](https://github.com/infinidysk/infinidysk/issues/100)) ([abcdef1](https://github.com/infinidysk/infinidysk/commit/abcdef1))
EOF
)

SUMMARY_1=$(cat <<'EOF'
**New**
- Added something useful.
EOF
)

SUMMARY_2=$(cat <<'EOF'
**New**
- Added an updated summary.
EOF
)

printf '%s\n' "$SUMMARY_1" > "$TMP/summary1.md"
printf '%s\n' "$SUMMARY_2" > "$TMP/summary2.md"
: > "$TMP/empty.md"
printf '<!-- release-summary:end -->\n' > "$TMP/comment.md"

EXPECTED_1=$(cat <<EOF
<!-- release-summary:start -->

$SUMMARY_1

---

<!-- release-summary:end -->

$CHANGELOG
EOF
)

# 1. Initial prepend on standard release-please body.
ACTUAL_1=$(printf '%s\n' "$CHANGELOG" | bash "$BODY_SCRIPT" apply "$TMP/summary1.md")
assert_eq "initial prepend" "$EXPECTED_1" "$ACTUAL_1"

# 2. CRLF input normalizes cleanly to the same output.
ACTUAL_CRLF=$(printf '%s\n' "$CHANGELOG" | perl -pe 's/\n/\r\n/' | bash "$BODY_SCRIPT" apply "$TMP/summary1.md")
assert_eq "CRLF prepend" "$EXPECTED_1" "$ACTUAL_CRLF"

# 3. Unlinked version heading and ### patch heading also match.
UNLINKED=$(printf '## 2.0.0-alpha.17 (2026-11-02)\n\n### Bug Fixes\n\n* fix a bug\n')
PATCH_H3=$(printf '### [2.1.1](https://github.com/infinidysk/infinidysk/compare/v2.1.0...v2.1.1) (2026-12-07)\n\n### Bug Fixes\n\n* fix a bug\n')
printf '%s\n' "$UNLINKED" | bash "$BODY_SCRIPT" apply "$TMP/summary1.md" > /dev/null || failed "unlinked heading should apply"
printf '%s\n' "$PATCH_H3" | bash "$BODY_SCRIPT" apply "$TMP/summary1.md" > /dev/null || failed "h3 patch heading should apply"

# 4. Retry idempotency: strip recovers original body, re-applying same summary is byte-for-byte identical,
#    and applying a new summary replaces the prior block without duplicating markers or dividers.
STRIPPED=$(printf '%s\n' "$ACTUAL_1" | bash "$BODY_SCRIPT" strip)
assert_eq "strip recovers original changelog" "$CHANGELOG" "$STRIPPED"

ACTUAL_1_AGAIN=$(printf '%s\n' "$ACTUAL_1" | bash "$BODY_SCRIPT" apply "$TMP/summary1.md")
assert_eq "re-applying same summary is identical" "$ACTUAL_1" "$ACTUAL_1_AGAIN"

EXPECTED_2=$(cat <<EOF
<!-- release-summary:start -->

$SUMMARY_2

---

<!-- release-summary:end -->

$CHANGELOG
EOF
)
ACTUAL_2=$(printf '%s\n' "$ACTUAL_1" | bash "$BODY_SCRIPT" apply "$TMP/summary2.md")
assert_eq "applying new summary replaces existing block" "$EXPECTED_2" "$ACTUAL_2"

# 5. Hand-written body and manual intro above changelog are left untouched (exit 2).
HAND_WRITTEN=$(cat <<'EOF'
infinidysk 2.0 is a from-scratch rewrite in Rust.

## What's new

Everything is faster.
EOF
)

MANUAL_INTRO=$(cat <<EOF
> [!WARNING]
> Back up your config before upgrading.

$CHANGELOG
EOF
)

for case_name in "hand-written body" "manual intro"; do
  if [[ "$case_name" == "hand-written body" ]]; then
    input="$HAND_WRITTEN"
  else
    input="$MANUAL_INTRO"
  fi
  rc=0
  out=$(printf '%s\n' "$input" | bash "$BODY_SCRIPT" apply "$TMP/summary1.md" 2>"$TMP/err") || rc=$?
  assert_eq "$case_name exit code" "2" "$rc"
  assert_eq "$case_name stdout" "" "$out"
done

# 6. Empty summary leaves body untouched (exit 2); summary with HTML comments is rejected (exit 1).
rc=0
out=$(printf '%s\n' "$CHANGELOG" | bash "$BODY_SCRIPT" apply "$TMP/empty.md" 2>"$TMP/err") || rc=$?
assert_eq "empty summary exit code" "2" "$rc"
assert_eq "empty summary stdout" "" "$out"

rc=0
out=$(printf '%s\n' "$CHANGELOG" | bash "$BODY_SCRIPT" apply "$TMP/comment.md" 2>"$TMP/err") || rc=$?
assert_eq "comment in summary exit code" "1" "$rc"
assert_eq "comment in summary stdout" "" "$out"

# 7. Unclosed start marker fails open (exit 1, warning on stderr, no stdout).
UNCLOSED=$(printf '<!-- release-summary:start -->\n\nStale summary\n\n%s\n' "$CHANGELOG")
for subcmd in "strip" "apply"; do
  rc=0
  if [[ "$subcmd" == "strip" ]]; then
    out=$(printf '%s\n' "$UNCLOSED" | bash "$BODY_SCRIPT" strip 2>"$TMP/err") || rc=$?
  else
    out=$(printf '%s\n' "$UNCLOSED" | bash "$BODY_SCRIPT" apply "$TMP/summary1.md" 2>"$TMP/err") || rc=$?
  fi
  assert_eq "unclosed marker ($subcmd) exit code" "1" "$rc"
  assert_eq "unclosed marker ($subcmd) stdout" "" "$out"
  grep -qF "without matching <!-- release-summary:end -->" "$TMP/err" || failed "unclosed marker ($subcmd) missing warning"
done

# --- summarize-release-notes.sh tests (stubbed curl) ---

mkdir "$TMP/bin"
cat > "$TMP/bin/curl" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail

out=""
data=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    -o) out=$2; shift 2; continue ;;
    -d) data=$2; shift 2; continue ;;
  esac
  shift
done

if [[ -n "${TEST_REQUEST_LOG:-}" ]]; then
  printf '%s' "$data" > "$TEST_REQUEST_LOG"
fi

if [[ "${TEST_CURL_FAIL:-false}" == "true" ]]; then
  printf '%s' '{"error":"upstream failure"}' > "$out"
  exit 22
fi

printf '%s' "${TEST_CURL_RESPONSE:-}" > "$out"
EOF
chmod +x "$TMP/bin/curl"

run_summarize() {
  local response=$1
  local fail_curl=${2:-false}
  PATH="$TMP/bin:$PATH" \
    OPENAI_API_KEY="test-key" \
    TEST_CURL_RESPONSE="$response" \
    TEST_CURL_FAIL="$fail_curl" \
    TEST_REQUEST_LOG="$TMP/request.json" \
    bash "$SUMMARIZE_SCRIPT" --type stable --version v2.1.0
}

# 8. Missing OPENAI_API_KEY and blank stdin fail open (exit 1, empty stdout).
rc=0
out=$(printf '%s\n' "$CHANGELOG" | env -u OPENAI_API_KEY bash "$SUMMARIZE_SCRIPT" --type stable --version v2.1.0 2>"$TMP/err") || rc=$?
assert_eq "missing key exit code" "1" "$rc"
assert_eq "missing key stdout" "" "$out"

rc=0
out=$(printf '   \n\t\n' | run_summarize '{"choices":[{"message":{"content":"ok"}}]}' 2>"$TMP/err") || rc=$?
assert_eq "blank stdin exit code" "1" "$rc"
assert_eq "blank stdin stdout" "" "$out"

# 9. Stubbed curl failure and empty content fail open (exit 1, empty stdout).
rc=0
out=$(printf '%s\n' "$CHANGELOG" | run_summarize '' true 2>"$TMP/err") || rc=$?
assert_eq "curl failure exit code" "1" "$rc"
assert_eq "curl failure stdout" "" "$out"

rc=0
out=$(printf '%s\n' "$CHANGELOG" | run_summarize '{"choices":[{"message":{"content":""}}]}' 2>"$TMP/err") || rc=$?
assert_eq "empty content exit code" "1" "$rc"
assert_eq "empty content stdout" "" "$out"

# 10. Valid response (with wrapping code fences and an image@sha256 digest) passes and prompt is updated.
VALID_JSON=$(jq -n --arg content $'```markdown\n**New**\n- Added `ghcr.io/infinidysk/infinidysk-next@sha256:abc123` support.\n```' \
  '{choices:[{message:{content:$content}}]}')
out=$(printf '%s\n' "$CHANGELOG" | run_summarize "$VALID_JSON")
assert_eq "valid summary" $'**New**\n- Added `ghcr.io/infinidysk/infinidysk-next@sha256:abc123` support.' "$out"

PROMPT=$(jq -r '.messages[0].content' "$TMP/request.json")
[[ "$PROMPT" == *"GitHub Releases and Discord"* ]] || failed "prompt should mention GitHub Releases and Discord"
[[ "$PROMPT" != *"__underline__"* ]] || failed "prompt should not allow __underline__"
[[ "$PROMPT" != *"Readers run the Docker image"* ]] || failed "prompt should not assume Docker-only readers"

# 11. Output guardrails reject @handles, HTML comments, markdown links, and raw URLs.
for bad in \
  $'**New**\n- Added feature by @alice.' \
  $'**New**\n- <!-- release-summary:end -->' \
  $'**New**\n- See [the docs](https://example.com) for details.' \
  $'**New**\n- Visit https://example.com for details.'; do
  BAD_JSON=$(jq -n --arg content "$bad" '{choices:[{message:{content:$content}}]}')
  rc=0
  out=$(printf '%s\n' "$CHANGELOG" | run_summarize "$BAD_JSON" 2>"$TMP/err") || rc=$?
  assert_eq "rejected summary exit code ($bad)" "1" "$rc"
  assert_eq "rejected summary stdout ($bad)" "" "$out"
done

# 12. Only commits since the previous nightly, even across a release.
(
  cd "$TMP"
  git init -q
  git config user.name Test
  git config user.email test@example.invalid
  git config commit.gpgSign false
  git commit -qm 'feat(api): already shipped' --allow-empty
  previous=$(git rev-parse HEAD)
  git commit -qm 'fix(api): handle empty responses (#123)' --allow-empty
  git tag v2.1.0
  git commit -qm 'chore(ci): run checks' --allow-empty
  GITHUB_SHA=$(git rev-parse HEAD)
  git commit -qm 'feat(api): after the build' --allow-empty
  later=$(git rev-parse HEAD)

  export GITHUB_SHA GITHUB_REPOSITORY=infinidysk/infinidysk LABEL=nightly-20261228.0400
  unset OPENAI_API_KEY
  nightly_notes() {
    bash "$ROOT/.github/scripts/dev-build-notes.sh" "$1" "the last nightly build"
  }

  repo="https://github.com/$GITHUB_REPOSITORY"
  assert_eq "nightly range without a summary" "**Changes since the last nightly build**
- fix(api): handle empty responses

All changes: $repo/compare/${previous:0:12}...${GITHUB_SHA:0:12}" "$(nightly_notes "$previous")"
  assert_eq "rebuild" "Rebuilt the same commit as the last nightly build.

Commit: $repo/commit/$GITHUB_SHA" "$(nightly_notes "$GITHUB_SHA")"
  for base in "" "$later"; do
    assert_eq "missing or non-ancestor nightly" "Could not compare this build with the last nightly build.

Commit: $repo/commit/$GITHUB_SHA" "$(nightly_notes "$base")"
  done

  assert_eq "edge after a release with only chores" "No user-facing changes since v2.1.0.

All changes: $repo/compare/v2.1.0...${GITHUB_SHA:0:12}" "$(bash "$ROOT/.github/scripts/dev-build-notes.sh" v2.1.0 v2.1.0)"
)

echo "PASS"
