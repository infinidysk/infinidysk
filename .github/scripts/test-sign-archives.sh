#!/usr/bin/env bash
# Tests sign-archives.sh and verify-archives.sh with keys it makes itself. Needs minisign.

set -euo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
SIGN="$ROOT/.github/scripts/sign-archives.sh"
VERIFY="$ROOT/.github/scripts/verify-archives.sh"
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

TAG=v9.8.7
X64="infinidysk-$TAG-linux-x64.tar.gz"
ARM64="infinidysk-$TAG-linux-arm64.tar.gz"
PASSWORD="a test password"

failed() {
  echo "FAIL: $1" >&2
  [[ ! -s "$TMP/output" ]] || sed 's/^/    /' "$TMP/output" >&2
  exit 1
}

# Runs a command that must fail and must say <text>.
refuses() {
  local text=$1
  shift
  if "$@" > "$TMP/output" 2>&1; then
    failed "this passed, but \"$text\" was expected: $*"
  fi
  grep -qF -- "$text" "$TMP/output" || failed "\"$text\" is not in the output of: $*"
}

# A folder with the two archives of a release, not signed.
release() {
  rm -rf "$TMP/release"
  mkdir "$TMP/release"
  printf 'the x64 archive\n' > "$TMP/release/$X64"
  printf 'the arm64 archive\n' > "$TMP/release/$ARM64"
}

# The keys: `ci` has a password, `backup` has none, `other` is not trusted.
mkdir "$TMP/secret" "$TMP/keys" "$TMP/empty" "$TMP/twice" "$TMP/tmp"
printf '%s\n%s\n' "$PASSWORD" "$PASSWORD" \
  | minisign -G -p "$TMP/keys/ci.pub" -s "$TMP/secret/ci.key" > /dev/null
minisign -G -W -p "$TMP/keys/backup.pub" -s "$TMP/secret/backup.key" > /dev/null
minisign -G -W -p "$TMP/secret/other.pub" -s "$TMP/secret/other.key" > /dev/null
cp "$TMP/keys/ci.pub" "$TMP/twice/ci.pub"
cp "$TMP/keys/ci.pub" "$TMP/twice/copy.pub"

sign_with() {
  local name=$1 password=$2
  shift 2
  TMPDIR="$TMP/tmp" MINISIGN_SECRET_KEY="$(cat "$TMP/secret/$name.key")" MINISIGN_PASSWORD="$password" \
    bash "$SIGN" "$@"
}

# The key with a password signs both archives, and only that key is named.
release
sign_with ci "$PASSWORD" "$TAG" "$TMP/release" > "$TMP/signing" 2>&1 \
  || { cp "$TMP/signing" "$TMP/output"; failed "signing with a password"; }
bash "$VERIFY" "$TAG" "$TMP/release" "$TMP/keys" > "$TMP/output" 2>&1 || failed "a good release did not pass"
grep -qx "$X64: signed by ci.pub" "$TMP/output" || failed "the x64 archive does not name its key"
grep -qx "$ARM64: signed by ci.pub" "$TMP/output" || failed "the arm64 archive does not name its key"
grep -qx "trusted comment: infinidysk $TAG $X64" "$TMP/release/$X64.minisig" \
  || failed "the signed comment is not the text the in-app update needs"
[[ -z "$(ls -A "$TMP/tmp")" ]] || failed "the secret key file was left behind"
if grep -rqF -- "$PASSWORD" "$TMP/signing" "$TMP/output" "$TMP/release"; then
  failed "the password was written"
fi

# Signing again replaces the signatures. A release signed twice still passes.
sign_with ci "$PASSWORD" "$TAG" "$TMP/release" > "$TMP/output" 2>&1 || failed "signing a second time"
bash "$VERIFY" "$TAG" "$TMP/release" "$TMP/keys" > "$TMP/output" 2>&1 || failed "a release signed twice did not pass"

# The key with no password signs too: the offline key, or a rotation.
release
sign_with backup "" "$TAG" "$TMP/release" > "$TMP/output" 2>&1 || failed "signing with no password"
bash "$VERIFY" "$TAG" "$TMP/release" "$TMP/keys" > "$TMP/output" 2>&1 || failed "the second key did not pass"
grep -qx "$X64: signed by backup.pub" "$TMP/output" || failed "the second key is not named"

# A signature is for one tag and one archive.
LATER="infinidysk-v9.9.9-linux-arm64.tar.gz"
mkdir "$TMP/moved"
cp "$TMP/release/$ARM64" "$TMP/moved/$LATER"
cp "$TMP/release/$ARM64.minisig" "$TMP/moved/$LATER.minisig"
refuses "not for \"infinidysk v9.9.9 $LATER\"" bash "$VERIFY" v9.9.9 "$TMP/moved" "$TMP/keys"

# A changed archive, a missing signature and a key that is not trusted do not pass.
printf 'one more byte\n' >> "$TMP/release/$X64"
refuses "no key in $TMP/keys accepts the signature of $X64" bash "$VERIFY" "$TAG" "$TMP/release" "$TMP/keys"
release
sign_with backup "" "$TAG" "$TMP/release" > /dev/null 2>&1
rm "$TMP/release/$ARM64.minisig"
refuses "$ARM64 has no signature" bash "$VERIFY" "$TAG" "$TMP/release" "$TMP/keys"
release
sign_with other "" "$TAG" "$TMP/release" > /dev/null 2>&1
refuses "no key in $TMP/keys accepts the signature of" bash "$VERIFY" "$TAG" "$TMP/release" "$TMP/keys"

# A legacy signature (not prehashed) does not pass: the in-app update refuses it.
release
for archive in "$TMP/release"/*.tar.gz; do
  minisign -S -l -s "$TMP/secret/backup.key" -m "$archive" \
    -t "infinidysk $TAG $(basename "$archive")" > /dev/null
done
refuses "no key in $TMP/keys accepts the signature of" bash "$VERIFY" "$TAG" "$TMP/release" "$TMP/keys"

# A file minisign cannot read stops the check with its own message, not as a wrong key.
release
sign_with backup "" "$TAG" "$TMP/release" > /dev/null 2>&1
mkdir "$TMP/damaged"
cp "$TMP/keys/backup.pub" "$TMP/damaged/backup.pub"
printf 'not a key\n' > "$TMP/damaged/bad.pub"
refuses "minisign cannot check" bash "$VERIFY" "$TAG" "$TMP/release" "$TMP/damaged"
printf 'not a signature\n' > "$TMP/release/$X64.minisig"
refuses "minisign cannot check $X64" bash "$VERIFY" "$TAG" "$TMP/release" "$TMP/keys"

# The key folder must hold each key once, and at least one.
release
sign_with ci "$PASSWORD" "$TAG" "$TMP/release" > /dev/null 2>&1
refuses "more than one key" bash "$VERIFY" "$TAG" "$TMP/release" "$TMP/twice"
refuses "no public key" bash "$VERIFY" "$TAG" "$TMP/release" "$TMP/empty"
refuses "no archive of v1.0.0" bash "$VERIFY" v1.0.0 "$TMP/release" "$TMP/keys"

# Signing stops with one line when it cannot sign, and leaves no signature and no key file.
release
refuses "could not sign" sign_with ci "not the password" "$TAG" "$TMP/release"
refuses "could not sign" env TMPDIR="$TMP/tmp" MINISIGN_SECRET_KEY="not a key" bash "$SIGN" "$TAG" "$TMP/release"
refuses "MINISIGN_SECRET_KEY is not set" env -u MINISIGN_SECRET_KEY bash "$SIGN" "$TAG" "$TMP/release"
refuses "MINISIGN_SECRET_KEY is not set" env MINISIGN_SECRET_KEY= bash "$SIGN" "$TAG" "$TMP/release"
refuses "no archive of v1.0.0" sign_with backup "" v1.0.0 "$TMP/release"
[[ -z "$(ls -A "$TMP/tmp")" ]] || failed "a failed signing left the secret key file behind"
[[ -z "$(find "$TMP/release" -name '*.minisig')" ]] || failed "a failed signing left a signature behind"

echo "PASS"
