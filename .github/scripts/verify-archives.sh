#!/usr/bin/env bash
# Checks the minisign signature of every release archive of <tag> in <folder> against
# every public key (*.pub) in <keys>. These are the keys a build of this commit trusts.
#
# An archive passes when:
#   - exactly one key accepts <archive>.minisig, and
#   - the signed comment is "infinidysk <tag> <asset>" (see sign-archives.sh).
#
# No key means the wrong secret key signed. Two keys mean one key is in <keys> twice.
# Prints the key that signed each archive, so a key rotation needs no change here.

set -euo pipefail

usage="usage: verify-archives.sh <tag> <folder> <keys>"
tag="${1:?$usage}"
dir="${2:?$usage}"
keys="${3:?$usage}"

fail() {
  echo "::error::$1" >&2
  exit 1
}

shopt -s nullglob
pubs=("$keys"/*.pub)
(( ${#pubs[@]} > 0 )) || fail "no public key (*.pub) in $keys"
archives=("$dir"/infinidysk-"$tag"-linux-*.tar.gz)
(( ${#archives[@]} > 0 )) || fail "no archive of $tag in $dir"

for archive in "${archives[@]}"; do
  asset=$(basename "$archive")
  [[ -f "$archive.minisig" ]] || fail "$asset has no signature ($asset.minisig)"
  accepted=()
  signed=""
  for pub in "${pubs[@]}"; do
    # -Q prints the signed comment and nothing else.
    if comment=$(minisign -V -Q -p "$pub" -m "$archive" -x "$archive.minisig" 2> /dev/null); then
      accepted+=("$(basename "$pub")")
      signed=$comment
    fi
  done
  case "${#accepted[@]}" in
    1) ;;
    0) fail "no key in $keys accepts the signature of $asset" ;;
    *) fail "more than one key in $keys accepts the signature of $asset: ${accepted[*]}" ;;
  esac
  expected="infinidysk $tag $asset"
  [[ "$signed" == "$expected" ]] \
    || fail "the signature of $asset is for \"$signed\", not for \"$expected\""
  echo "$asset: signed by ${accepted[0]}"
done
