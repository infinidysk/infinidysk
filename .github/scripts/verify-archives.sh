#!/usr/bin/env bash
# Checks the minisign signature of every release archive of <tag> in <folder> against
# every public key (*.pub) in <keys>. These are the keys a build of this commit trusts.
#
# An archive passes when:
#   - exactly one key accepts <archive>.minisig, and
#   - the signed comment is "infinidysk <tag> <asset>" (see sign-archives.sh).
#
# No key means the wrong secret key signed. Two keys mean one key is in <keys> twice.
# Prints the key that signed each archive.
#
# <keys> are the keys of the commit being released. Installs in the field trust the keys of
# the release they run, so a key change needs the steps in release-keys/README.md.

set -euo pipefail

usage="usage: verify-archives.sh <tag> <folder> <keys>"
tag="${1:?$usage}"
dir="${2:?$usage}"
keys="${3:?$usage}"

fail() {
  echo "::error::$1" >&2
  exit 1
}

command -v minisign > /dev/null || fail "minisign is not installed"

shopt -s nullglob
pubs=("$keys"/*.pub)
(( ${#pubs[@]} > 0 )) || fail "no public key (*.pub) in $keys"
archives=("$dir"/infinidysk-"$tag"-linux-*.tar.gz)
(( ${#archives[@]} > 0 )) || fail "no archive of $tag in $dir"

errors=$(mktemp)
trap 'rm -f "$errors"' EXIT

for archive in "${archives[@]}"; do
  asset=$(basename "$archive")
  [[ -f "$archive.minisig" ]] || fail "$asset has no signature ($asset.minisig)"
  accepted=()
  signed=""
  for pub in "${pubs[@]}"; do
    # -Q prints the signed comment and nothing else. -H refuses the legacy format, which the
    # in-app update refuses too (minisign before 0.10, or `minisign -S -l`).
    if comment=$(minisign -V -H -Q -p "$pub" -m "$archive" -x "$archive.minisig" 2> "$errors"); then
      accepted+=("$(basename "$pub")")
      signed=$comment
    else
      # 1: this key does not accept the signature. Anything else: a file minisign cannot read.
      rc=$?
      (( rc == 1 )) || fail "minisign cannot check $asset with $(basename "$pub") (exit $rc): $(head -c 300 "$errors")"
    fi
  done
  case "${#accepted[@]}" in
    1) ;;
    0) fail "no key in $keys accepts the signature of $asset (a wrong key, a changed archive, or the legacy format)" ;;
    *) fail "more than one key in $keys accepts the signature of $asset: ${accepted[*]}" ;;
  esac
  expected="infinidysk $tag $asset"
  [[ "$signed" == "$expected" ]] \
    || fail "the signature of $asset is for \"$signed\", not for \"$expected\""
  echo "$asset: signed by ${accepted[0]}"
done
