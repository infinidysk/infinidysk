<p align="center">
  <img src="ui/public/logo.svg" width="128" alt="infinidysk logo" />
</p>

<h1 align="center">infinidysk</h1>

<p align="center"><strong>Your media library, streamed from Usenet.</strong></p>

<p align="center">
  <a href="https://github.com/infinidysk/infinidysk/releases"><img alt="Latest 2.x release" src="https://img.shields.io/github/v/release/infinidysk/infinidysk?include_prereleases&filter=v2.*&label=2.x" /></a>
  <a href="https://github.com/infinidysk/infinidysk/pkgs/container/infinidysk-next"><img alt="Docker image" src="https://img.shields.io/badge/ghcr.io-infinidysk%2Finfinidysk--next-blue?logo=docker&logoColor=white" /></a>
  <a href="https://github.com/infinidysk/infinidysk/actions/workflows/ci.yml"><img alt="CI status" src="https://img.shields.io/github/actions/workflow/status/infinidysk/infinidysk/ci.yml?branch=main&label=CI" /></a>
  <a href="LICENSE"><img alt="License" src="https://img.shields.io/github/license/infinidysk/infinidysk" /></a>
  <a href="https://discord.gg/DAya7W6QMa"><img alt="Discord" src="https://img.shields.io/badge/Discord-chat-5865F2?logo=discord&logoColor=white" /></a>
</p>

<p align="center">
  <a href="https://www.infinidysk.com/">Docs</a> ·
  <a href="#quick-start">Quick start</a> ·
  <a href="https://www.infinidysk.com/v2/upgrade/">Upgrade from 1.x</a> ·
  <a href="https://discord.gg/DAya7W6QMa">Discord</a> ·
  <a href="https://github.com/infinidysk/infinidysk/issues">Issues</a>
</p>

infinidysk is a Usenet-backed virtual filesystem. Sonarr, Radarr and other Arr apps add it as a SABnzbd download client. It never downloads the release: your media server reads the files over a native FUSE mount or WebDAV, and infinidysk streams them from your Usenet providers on demand.

This is infinidysk **2.x**, rewritten in Rust. On 1.x? See [Looking for 1.x?](#looking-for-1x)

> [!WARNING]
> **Moving from 1.x to 2.x is a breaking change.** Changing the image name alone is not an upgrade. Follow [Upgrade from 1.x](https://www.infinidysk.com/v2/upgrade/), and check [what is not in 2.x yet](https://www.infinidysk.com/v2/whats-new/#feature-comparison).

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/assets/overview-dark.png" />
  <img src=".github/assets/overview-light.png" alt="The infinidysk Overview page: files being read right now, download activity for the last 24 hours, and summary tiles for reads, stalls, provider misses, imports, health checks and cache" />
</picture>

## Why infinidysk

- **No download.** The library streams straight from your Usenet providers, so it takes no disk space.
- **One container.** A single Rust binary with a built-in FUSE mount. There is no rclone sidecar.
- **Drop-in SABnzbd replacement.** Arr apps add it as a SABnzbd download client. No plugin is needed.
- **Files stay playable.** Health checks and PAR2 repair find and fix damaged files over time.
- **Playback first.** Throughput and prefetch have priority over memory usage.
- **Problems you can fix from the UI.** A failure shows one clear reason and a next step, and a read trace shows where playback stalled.

## Quick start

A new install. Coming from 1.x? Follow [Upgrade from 1.x](https://www.infinidysk.com/v2/upgrade/) instead, so your library and history carry over.

```yaml
services:
  infinidysk:
    image: ghcr.io/infinidysk/infinidysk-next:latest
    container_name: infinidysk
    restart: unless-stopped
    environment:
      PUID: 1000
      PGID: 1000
      TZ: Etc/UTC # your time zone, e.g. Europe/Oslo; the maintenance window follows it
    ports:
      - "3000:3000"
    volumes:
      - ./config:/config
      - /mnt:/mnt:rshared
      - /sys/devices/virtual/bdi:/sys/devices/virtual/bdi:rw
    devices:
      - /dev/fuse:/dev/fuse
    cap_add:
      - SYS_ADMIN
    security_opt:
      - apparmor:unconfined
```

Open `http://<host>:3000`, create the admin account, then add your providers. Do this before exposing the port to an untrusted network: until an admin exists, anyone who reaches the page can create one.

For headless installs, every setting can be configured with environment variables or secret files; see [Unattended deployment](https://www.infinidysk.com/v2/install/unattended/) and [Environment variables](https://www.infinidysk.com/v2/reference/environment/). Scripts can also use the [admin API](https://www.infinidysk.com/v2/reference/api/) (`/api/v1/openapi.json`, or set `INFINIDYSK_API_DOCS=true` for an API browser at `/api/v1/docs`).

If you set notification destinations through the environment, use HTTPS for Gotify and authenticated ntfy. Plain HTTP requires private addresses and sends tokens in clear text. Anyone on the network path can read and reuse them.

Before rolling back to a version without notifications, remove `INFINIDYSK__NOTIFICATION_DESTINATIONS` or its `_FILE` override from the deployment and restart with the older version. The older version rejects unknown settings at startup. Restoring a database backup leaves environment overrides in place.

| | |
|---|---|
| **Port** | `3000`, shared by the UI, the SABnzbd API and WebDAV |
| **Mount** | The library is mounted at `/mnt/infinidysk` |
| **Image** | `ghcr.io/infinidysk/infinidysk-next`, for Linux x64 and arm64 |
| **Tags** | `latest` and `v2` follow the newest stable 2.x release, `v2.x.y` pins one release, `edge` carries pre-release test builds, and `nightly` builds daily from `main`. See [Image tags](https://www.infinidysk.com/v2/#image). |

Automatic cleanup of a disconnected FUSE mount needs Linux 3.15 or later. On older kernels, the mount owner must detach the old mount before infinidysk can mount again.

Next steps in the docs:

1. [Run with Docker](https://www.infinidysk.com/v2/install/docker/) or [on Kubernetes with Helm](charts/infinidysk/README.md)
2. [Providers](https://www.infinidysk.com/v2/install/providers/)
3. [Connect your Arr apps](https://www.infinidysk.com/v2/install/connect-arr/)
4. [Settings](https://www.infinidysk.com/v2/reference/settings/)

## Status

2.x is a from-scratch rewrite, so it does not have every 1.x feature yet.

**In 2.x now**

- Streaming over the built-in FUSE mount and WebDAV, with one memory and disk segment cache shared by both
- SABnzbd API for Sonarr, Radarr, Lidarr, Whisparr, Sportarr and Chaptarr
- Symlink or STRM import: symlinks for Plex and other apps on the mount host, STRM files for Emby, Jellyfin and Kodi without the mount
- NZBs with plain files, multipart files and stored RAR4, RAR5 and 7z members, including encrypted members when the NZB name or metadata carries the password
- Providers picked from a built-in catalog with backbones, priority levels, a download speed limit and per-provider quotas, optionally all through one SOCKS5 proxy
- Health checks with media analysis, replacement through the Arr, and [PAR2 repair](https://www.infinidysk.com/v2/how-it-works/health/#par2-repair) as an experiment
- Arr queue management, webhooks and a daily library reconciliation
- [Notifications](#notifications) for imports, file health and provider outages
- SQLite and PostgreSQL, with a move from SQLite to PostgreSQL in the UI
- Accounts, single sign-on (OIDC) and optional sign-in bypass for local networks
- Backup and restore for SQLite, [scheduled maintenance jobs](https://www.infinidysk.com/v2/operate/maintenance/) (including unread download cleanup) and Prometheus metrics
- Read traces and support packs for playback problems
- Updates from the System page for installs that run the release archive: a signed download, and the previous version comes back when the new one does not start
- One-time imports from 1.x, altmount (SQLite or PostgreSQL) and [Decypharr Usenet libraries](#migrate-a-decypharr-usenet-library) with symlinks or signed STRM files

**Not in 2.x yet**

Addon routes, search, indexers, Prowlarr, Watchtower, Preflight and Warden are not in 2.x yet. The [feature comparison](https://www.infinidysk.com/v2/whats-new/#feature-comparison) has the full list.

Compressed archives cannot be streamed. infinidysk detects them and fails the import with a clear reason.

## Notifications

Open **Settings → Automation → Notifications** to add Discord, Slack, Telegram, Gotify, ntfy, Pushover or a JSON webhook. Each destination has its own event list. **Send test message** sends one test using the current form, even if the destination is disabled. A successful result means the service accepted the message. If the service answers but its reply cannot be read, the result says the message may have been delivered, and it is not sent again.

New destinations report failed imports, files that need action and provider outages and recoveries. Failed imports are grouped for 30 seconds. Consecutive file alerts, file recoveries or completed imports of the same kind already in the queue are sent together. An outage must last five minutes. A stored connection error alone cannot trigger an alert. The provider must still be blocked or a new connection attempt must fail. Import completion and file recovery are opt-in. A recovery requires a scheduled check to move the file directly from *Needs action* to healthy or degraded. Messages omit media names, paths and raw errors.

Use HTTPS. For a self-hosted Gotify, ntfy or webhook endpoint, **Allow private addresses** also permits LAN and loopback addresses. Plain HTTP works only on those addresses and sends the request in clear text, including a Gotify or ntfy token. Anyone on that network path can read and reuse the token, so use HTTPS on any network you do not fully trust. Redirects are refused.

Delivery is best effort. You can configure up to 32 destinations. Each active destination can queue 256 events. Settings shows the last result and counts dropped notifications. Editing, disabling or removing a destination discards queued work and stops retries. A message already being sent may still arrive. An edited destination keeps its dropped count. Changing the service, address or credentials clears the previous delivery result. Renaming a destination keeps its pending work. Restarting clears all queues and results.

Tests and queued messages share service limits. Telegram topics in one chat share a limit for the same bot. Discord threads on one webhook also share a limit. A Pushover quota pause applies to all destinations with the same application token. Separate tokens can belong to the same account, so each token may have to reach the limit before it pauses.

Settings shows **Paused** and a reason when Discord or Pushover rejects credentials, a Discord webhook is gone or a Pushover quota runs out. Events received during a pause count as dropped. Update invalid credentials or replace a deleted webhook to resume delivery. If you fixed access in Pushover, a successful test with the same keys also resumes delivery. A service wait longer than five minutes pauses delivery and discards pending events. Quota and other timed pauses end automatically. Renaming or toggling a destination keeps its service limits.

### Webhook receivers

The request is a JSON POST (`Content-Type: application/json`) with `version` (`1`), `id` (UUIDv7), `timestamp` (RFC 3339 UTC ending in `Z`, with 0–9 fractional digits, set when the notification is built), `event`, `severity` (`info`, `success`, `warning` or `error`), `title`, `message` and `data.count` (`1`, or the number of events grouped together, up to 256). Events are `queue.import.failed`, `queue.import.completed`, `health.action_needed`, `health.recovered`, `provider.unavailable`, `provider.recovered` and `notification.test`. Check `version` and ignore unknown fields or events.

`X-Notification-Id` and `X-Notification-Timestamp` are always sent and match the body `id` and `timestamp`. With a signing secret, verify `X-Notification-Signature` against `sha256=` followed by the lowercase hex HMAC-SHA256 of the exact `X-Notification-Timestamp` header value, a literal dot and the raw request body bytes (do not re-serialize parsed JSON). Use the configured secret's exact UTF-8 bytes as the key (no base64 decoding; whitespace is preserved). Compare in constant time and reject stale timestamps.

Return any 2xx response within the timeout (5 s to connect, 10 s total; response bodies over 64 KB are ignored). Temporary failures can trigger up to two retries. The first waits about two seconds and the second waits another minute. A service can require a longer wait. Retries stop five minutes after the notification was built. Retries keep the original body, `id` and `timestamp`, so accept timestamps at least five minutes old (plus clock skew) and deduplicate on the verified body `id` rather than trusting `X-Notification-Id` alone.

## Migrate a Decypharr Usenet library

Use a stopped Decypharr 2.5–2.7.2 data directory or a consistent snapshot. Keep a backup of the directory and your library symlinks. Leave Decypharr’s folder naming unchanged.

1. Pause Arr automation and automatic trash removal. Drain the queue and stop Decypharr. Mount the source read-only at `/source` and give infinidysk a fresh `/config`.
2. Run `infinidysk import-report --from decypharr /source --library-dir /library`. Repeat `--library-dir` for other roots. This reads the source without contacting providers. Check skipped files, the old mount path, Arr matches and provider credentials. Environment-only Decypharr settings are absent from the snapshot.
3. Set `INFINIDYSK_IMPORT_FROM=decypharr:/source` and start infinidysk. A Usenet-only install can reuse the old mount so existing `__all__` links work during migration. **For a mixed debrid and Usenet library, use a separate mount**, for example `INFINIDYSK__MOUNT__DIR=/mnt/infinidysk`. Keep Decypharr stopped until the rewrite finishes. The old mount stays reserved for debrid on later starts, including after rollback support expires.
4. If a provider is unavailable, correct the connection settings and retry with the same snapshot. A restart resumes committed work. A changed source requires the original snapshot or a fresh destination.
5. Create the admin account. Check the report on **System** and configure the library folders under **Settings → Imports**. Give infinidysk write access to these folders. Update the SAB URL and key in each Arr. Check the new WebDAV credentials and any previous URL prefix.
6. Verify playback, an archive seek, an existing Arr item and a new grab. Wait for the library scan to rewrite matching symlinks to `.ids`. Remove the import variable and read-only source mount after success. On mixed installs, restart Decypharr for debrid only and verify its links before resuming automation and trash removal.

Only completed Usenet files with usable metadata migrate. Encrypted stored RAR5 members can migrate when Decypharr saved the derived key, IV and complete encrypted byte ranges. Direct mount mode, local downloads, other encrypted formats, compressed archive members, pending jobs and SAB history do not migrate. Imported files lack original NZBs for export, reprocessing and PAR2 repair. The importer may fetch up to 64 articles per file to verify sizes. The destination can use SQLite or PostgreSQL.

The scan accepts old `nzbs/` links only under the Decypharr mount. The new mount keeps its own `/nzbs`. Rollback is available until a complete clean scan and seven days without legacy playback, or until you choose **Stop accepting now**. To revert, stop infinidysk and run `infinidysk import-rollback --to decypharr --dry-run` with the same config and library mounts. Check the counts, then repeat without `--dry-run` and restart Decypharr. This restores matching symlinks as absolute `<old mount>/__all__/<folder>/<file>` links, including links that used relative paths or `nzbs/`. Keep your backup for exact restoration.

### Signed Decypharr STRM files

For exports with stable file IDs, keep the original `strm.secret`, `strm.path`, `strm.enabled`, `app_url` and `url_base` in the stopped snapshot. Check the signed identity count in the startup report. The database stores a verifier for each imported file. The signing secret stays in the source.

1. Mount the original export read-only at the exact `strm.path` Decypharr used. For example, if that path was `/export`, add `/host/path/export:/export:ro` to the infinidysk volumes. In containers, both rewrite and rollback require a read-only mount at that path. Mounting only its parent directory will block both operations. Use a separate writable copy as the library folder. A second bind mount of the same files is unsafe.
2. Route the old `/stream/` URLs to infinidysk, preserving any URL base and query string. In a mixed library, keep debrid playback on Decypharr. If both use the same URL, keep the old service reachable until the copied Usenet links have been rewritten.
3. Set **Network → Public URL** and add the copy under **Settings → Imports**. The scan rewrites matching signed URLs to native per-item links. Other files stay unchanged. Verify playback and seeking from the copy. Signed links have their own use count and seven-day retirement period, independent of symlinks.
4. To roll back before retirement, stop infinidysk and run `infinidysk import-rollback --to decypharr --decypharr-dir /source --decypharr-url https://old.example --dry-run`. Supply the old origin without a path. The command reads the URL base and signing secret from the backup. Check the counts and repeat without `--dry-run`. As with symlinks, keep a backup for exact restoration.

## Reporting problems

See [Reporting a bug](https://www.infinidysk.com/v2/help/reporting/): the image tag, a support pack from the System page, and for playback problems a read trace. Never post provider passwords or API keys. Release names are not needed; describe the file instead (for example "stored RAR5 episode").

## Contributing

infinidysk does not accept direct pull requests. We gladly welcome bug reports and feature requests — see [CONTRIBUTING.md](CONTRIBUTING.md).

## Development

1.x bug fixes go to the `v1` branch; everything else targets `main`. Read [AGENTS.md](AGENTS.md) for the project rules and [DESIGN.md](DESIGN.md) before changing the UI.

Requires [rustup](https://rustup.rs); the toolchain is pinned in `rust-toolchain.toml`.

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

The workspace is a set of crates under [`crates/`](crates/). The product binary is [`crates/infinidysk`](crates/infinidysk); it embeds the web UI from `ui/dist`. The other crates are libraries (NNTP, streaming, archives, PAR2, queue, health, Arr client, VFS, FUSE, WebDAV, database, importer), and dependencies point downward only.

To work on the UI, run the backend and the Vite dev server side by side. Vite proxies API calls to `http://127.0.0.1:3000`; set `BACKEND_URL` to point it elsewhere.

```sh
INFINIDYSK_CONFIG_DIR="$PWD/scrap/config" cargo run -p infinidysk
cd ui && npm ci && npm run dev
```

## Looking for 1.x?

1.x (the C# version) lives on the [`v1`](https://github.com/infinidysk/infinidysk/tree/v1) branch and keeps the `ghcr.io/infinidysk/infinidysk` image. It gets bug fixes only. Its docs are at [infinidysk.com/v1](https://www.infinidysk.com/v1/).

<details>
<summary>My fork tracks 1.x. How do I move it to <code>v1</code>?</summary>

```sh
git fetch upstream
git push origin upstream/v1:refs/heads/v1
```

Then set your fork's default branch to `v1` and sync that branch from now on. A fork with its own commits merges `upstream/v1` instead of `upstream/main`; it is the same history, so there are no new conflicts.

</details>

## License

MIT
