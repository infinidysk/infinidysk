#!/usr/bin/env bash
# Signs every release archive of <tag> in <folder> with minisign. The signature of
# infinidysk-<tag>-linux-<arch>.tar.gz is written beside it as <archive>.minisig.
#
# The signed comment is "infinidysk <tag> <asset>". The in-app update needs exactly this
# text (crates/infinidysk/src/update/stage.rs), so a signature cannot be moved to another
# release or to the archive of another CPU.
#
# Required env: MINISIGN_SECRET_KEY (the content of the secret key file)
# Optional env: MINISIGN_PASSWORD (the password of that key; a key made with -W has none)
#
# This script prints neither value. Do not run it with `bash -x`.

set -euo pipefail

usage="usage: sign-archives.sh <tag> <folder>"
tag="${1:?$usage}"
dir="${2:?$usage}"
if [[ -z "${MINISIGN_SECRET_KEY:-}" ]]; then
  echo "::error::MINISIGN_SECRET_KEY is not set, so the archives of $tag cannot be signed" >&2
  exit 1
fi

shopt -s nullglob
archives=("$dir"/infinidysk-"$tag"-linux-*.tar.gz)
if (( ${#archives[@]} == 0 )); then
  echo "::error::no archive of $tag in $dir" >&2
  exit 1
fi

# mktemp makes the key file readable by this user only. It is gone when the script ends.
key=$(mktemp)
trap 'rm -f "$key"' EXIT
printf '%s\n' "$MINISIGN_SECRET_KEY" > "$key"

for archive in "${archives[@]}"; do
  asset=$(basename "$archive")
  rm -f "$archive.minisig"
  # minisign reads the password from standard input. Its prompt goes to standard output.
  # Not a pipe: minisign never reads a key with no password, and with pipefail the writer's
  # SIGPIPE would then fail a good signing.
  if ! minisign -S -s "$key" -m "$archive" -x "$archive.minisig" -t "infinidysk $tag $asset" \
      < <(printf '%s\n' "${MINISIGN_PASSWORD:-}") > /dev/null; then
    rm -f "$archive.minisig"
    echo "::error::minisign could not sign $asset. Check the key and its password." >&2
    exit 1
  fi
  echo "signed $asset"
done
