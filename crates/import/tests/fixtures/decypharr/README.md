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
