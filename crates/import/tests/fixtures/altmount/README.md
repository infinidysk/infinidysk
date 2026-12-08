# altmount fixtures

An altmount `/config`, written by altmount's own metadata writer at upstream commit
`5d331d9` (MIT license), so the importer's protobuf structs cannot share a bug with an
encoder of ours.

- `metadata/` holds `.meta` files in both formats (v1 raw protobuf, v3 with its magic
  prefix) and one `.id` sidecar. `.nzbs/` holds their shared zstd store.
- `altmount.sql` is a dump of a database altmount migrated to version 66, plus a few rows.
  Tests load it into `altmount.db`; a binary database would be 600 KB.
- `config.yaml` is written by hand.

Every name is numeric and every secret is a placeholder. Message ids follow
`infinidysk_testkit::post(prefix, …)` with 4096-byte articles, so a loopback server can
serve the bytes the files describe:

| Volume | Prefix | Bytes |
|---|---|---|
| plain | `plain` | 5 × 4096 − 100 |
| vol1 | `vol1` | 3 × 4096 − 10 |
| vol2 | `vol2` | 4 × 4096 − 20 |

A stored member is `vol1[37 .. len − 5]` followed by `vol2[4096 + 5 .. len − 3]`.

| File | Shape |
|---|---|
| `tv/1/1.mkv`, `tv/1/3.mkv` | plain file, v3 and v1 |
| `tv/1/2.mkv`, `tv/1/4.mkv` | stored member over two volumes, v3 and v1 |
| `tv/1/5.mkv`, `tv/1/6.mkv` | plain file with a carried-over id: sidecar (v3); metadata field (v1), which altmount's writer drops |
| `tv/2/7.mkv` … `tv/2/10.mkv` | AES, rclone crypt, multi-clip, nested archive |
| `tv/3/11.mkv` | plain file with raw NZB sizes |
| `tv/3/12.mkv` | plain file with a placeholder for an unlisted article |
| `tv/3/13.mkv` | plain file with a known hole |
| `content/4/14.mkv` | a category folder named like one of infinidysk's root folders |

The generator is kept with the maintainer's migration notes; it runs inside an altmount
checkout because it imports altmount's internal packages.
