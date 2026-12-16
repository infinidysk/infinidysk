# Decypharr fixtures

Two Decypharr data directories written by Decypharr's own storage and `.meta` writers
(MIT license), so the importer's Rust decoders cannot share a bug with an encoder of ours:

- `v25/`: generated from upstream tag `v2.5` (`0dd1cbbd`), where `FileProto` predates
  field 10 (`id`).
- `v272/`: generated from upstream tag `v2.7.2` (`d6f8df09`), where `Storage.AddOrUpdate`
  populates stable file IDs (`FileProto.id`).

Both directories use `appendstore` v0.6.0 (`HYBR` v5) for `db/{entries,items,queue}.db`
and codec v2 (`0xB1`) for `usenet/meta/*.meta`.

Every name is numeric and every secret is a placeholder. Message IDs follow
`infinidysk_testkit::post(prefix, …)` with 4096-byte articles:

| Job | Folder / File | Shape |
|---|---|---|
| `nzo-1` | `100/1.mkv`, `100/deleted.mkv` | Plain uniform media (`IsStored=false`); `deleted.mkv` marked deleted in `entries.db`/`items.db` while left in `.meta` |
| `nzo-2` | `101/sub\2.mkv` | Multi-volume stored RAR over two volumes with clipped heads/tails and literal backslash filename |
| `nzo-3` | `102/3.mkv` | Estimated non-uniform plain media marked `Bad` / `IsBad` |
| `nzo-4` | `103/4.mkv` | Stored RAR with repeated `MessageID` (needs probe) |
| `nzo-5` | `104/5.mkv`, `104/6.mkv` | Compressed 7z (`IsStored=false`) and encrypted RAR (`IsEncrypted=true`) |
| `nzo-6` + `deb-1` | `105/8.mkv`, `105/7.mkv`, `105/shared.mkv` | Mixed folder where debrid entry `deb-1` wins `shared.mkv` and `7.mkv` while NZB `nzo-6` wins `8.mkv` |
| `nzo-7` | `106/9.mkv` | Local download action (`action=download`) |
| `nzo-8` | `107/10.mkv` | Incomplete `.meta` (`status=downloading`) with active row in `queue.db` |
| `nzo-deleted` | `108/11.mkv` | Tombstoned in `entries.db`, leaving an unmatched `.meta` file on disk |
| `nzo-queued.queued` | `usenet/nzbs/` | Staged queued NZB file |

## Stored ZIP playback in `playback/`

`1.zip` contains one stored numeric member with 653 bytes, byte `i` equal to
`i % 251`. Go's `archive/zip` wrote it. Decypharr v2.7.2 (`d6f8df09`)
`ZIPParser.Process` read it from 256-byte articles with one-based segment
numbers and IDs `zip-0@loopback` through `zip-3@loopback`. Its
`encodeNZBV2` wrote the resulting file map to `12.meta`. The payload starts
35 bytes into the first article and ends within the third.

## Stored RAR and 7z playback

The files in `playback/` use the same upstream tag and article size as the ZIP
case. The queue tests' `rar4_set`, `rar5_set` and `sevenzip` helpers wrote a
1,310-byte numeric member with byte `i` equal to `i % 251`. Each RAR set has
two volumes of 655 payload bytes. Decypharr's `RARParser.Process` and
`SevenZParser.Process` read these volumes. Its `encodeNZBV2` wrote the maps
in `4.meta`, `5.meta` and `7.meta`. The article ID prefixes are the map number
followed by the zero-based volume index.

For `8.meta` the two RAR5 volumes were stored together in a 7z file.
The upstream parser reported the full member length but mapped only the
first 655 bytes. This is a negative fixture. The importer must reject the
incomplete map before probing. The two valid windows of a shared article
are exercised separately by `nzo-4.meta`.

## Encrypted stored RAR5 playback

The two volumes for `13.meta` use the same numeric payload and article size.
The RAR5 extra record uses KDF exponent 10, salt bytes 1 through 16 and IV
bytes 17 through 32. The test writer used Decypharr v2.7.2's
`parseRAR5Extra` with the synthetic password `1234`, padded the 1,310 bytes
with two zero bytes and encrypted one AES-256-CBC chain. It split the result
at byte 640. The article ID prefixes are `130` and `131`.

`RARParser.Process` and `encodeNZBV2` produced the file map. The first
volume skips 75 header bytes and the second skips 76. The same version's
`Storage.AddOrUpdate` wrote `13.entries.db` and `13.items.db` for the single
completed NZB, with job and folder `13` and a 1,310-byte file.
