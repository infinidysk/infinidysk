#!/usr/bin/env bash
# Packs the folder <dir> as <dir>.tar.gz beside it: one top folder with the release files.
# The release workflow and the in-app update tests both call this, so the archive that
# infinidysk reads in a test is the archive users download.
set -euo pipefail

dir="${1:?usage: pack-archive.sh <folder>}"
# Root-owned entries, so extracting as root does not hand the files to the runner's uid.
# ustar has no extension records, which infinidysk refuses; a name too long for it fails here.
tar -czf "$dir.tar.gz" -C "$(dirname "$dir")" --format=ustar --owner=0 --group=0 --numeric-owner "$(basename "$dir")"
