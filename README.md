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
  <a href="#streaming-benchmarks">Benchmarks</a> ·
  <a href="#quick-start">Quick start</a> ·
  <a href="https://www.infinidysk.com/v2/upgrade/">Upgrade from 1.x</a> ·
  <a href="https://discord.gg/DAya7W6QMa">Discord</a> ·
  <a href="https://github.com/infinidysk/infinidysk/issues">Issues</a>
</p>

infinidysk is a Usenet-backed virtual filesystem. Sonarr, Radarr and other Arr apps add it as a SABnzbd download client. It never downloads the release: your media server reads the files over a native FUSE mount or WebDAV, and infinidysk streams them from your Usenet providers on demand.

With a TorBox or Real-Debrid account it also plays torrents, with or without Usenet. Sonarr and Radarr send them as if to qBittorrent, and the files stream from your debrid account.

> [!NOTE]
> Torrents and Scryer come with 2.6.0, the next release. 2.5.0 does not have them yet.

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

## Streaming benchmarks

On the five posts all six apps played, the infinidysk nightly had a median **forward seek time of 109.9 ms** and a median **read speed of 128.5 MB/s**. It led the group on forward seeks in all seven rounds and on read speed in six.

<picture>
  <source media="(max-width: 700px) and (prefers-color-scheme: dark)" srcset=".github/assets/benchmark-mobile-dark.png" />
  <source media="(max-width: 700px)" srcset=".github/assets/benchmark-mobile-light.png" />
  <source media="(prefers-color-scheme: dark)" srcset=".github/assets/benchmark-dark.png" />
  <img src=".github/assets/benchmark-light.png" alt="Six apps over seven rounds. The infinidysk nightly led on forward seek (109.9 ms), read speed (128.5 MB/s), CPU time (2.22 s/GB), time to first byte (1.50 ms), app startup (0.27 s) and idle memory (37 MB). Full results follow." />
</picture>

infinidysk played all eight test posts in every round. On both videos with large articles, nzbdav had a higher median read speed and decypharr had a shorter median playback start time.

<details>
<summary>Results, test conditions and trade-offs</summary>

**Streaming.** The timing and speed figures cover the five standard posts. Plays count successful attempts across all eight playable posts.

| App | Forward seek (ms) | Read speed (MB/s) | First byte (ms) | Plays |
|---|---:|---:|---:|---:|
| **infinidysk v2 (rust)** | **109.9** | **128.5** | **1.50** | 56/56 |
| AIOStreams 2.39.3 | 141.7 | 110.1 | 2.59 | 56/56 |
| altmount 0.4.0 | 157.1 | 77.9 | 4.53 | 49/56 |
| decypharr 2.7.2 | 180.6 | 74.6 | 266.92 | 42/56 |
| nzbdav 0.6.4 | 182.9 | 97.6 | 90.50 | 56/56 |
| nzbdavex 1.10.0 | 207.5 | 71.5 | 123.07 | 56/56 |

Time to first byte starts after import. Forward seek measures how long the first byte takes to arrive after jumping ahead. We took the median of five forward seeks per play, then the median across 35 plays per app. Read speed is the median of 512 MB sequential reads.

**App startup and resource use.** CPU time is total app CPU seconds divided by GB delivered on the five standard posts. Startup and idle memory were measured before streaming. The infinidysk nightly used the least memory at idle and had the highest median peak during the full test.

| App | CPU (s/GB) | Startup (s) | Idle memory (MB) | Peak memory (MB) |
|---|---:|---:|---:|---:|
| **infinidysk v2 (rust)** | **2.22** | **0.27** | **37** | 1,130 |
| AIOStreams 2.39.3 | 2.36 | 12.36 | 528 | **593** |
| altmount 0.4.0 | 3.86 | 1.75 | 50 | 740 |
| decypharr 2.7.2 | 3.40 | 1.25 | 59 | 600 |
| nzbdav 0.6.4 | 16.95 | 2.02 | 294 | 707 |
| nzbdavex 1.10.0 | 13.35 | 2.50 | 320 | 986 |

**Large articles.** These are medians for each video. Playback followed seeks, so cached data may have shortened playback starts.

| Large-article video | infinidysk read | nzbdav read | infinidysk start | decypharr start |
|---|---:|---:|---:|---:|
| Standard name | 65.6 MB/s | 132.3 MB/s | 846 ms | 382 ms |
| Scrambled name | 79.3 MB/s | 134.5 MB/s | 884 ms | 404 ms |

**Coverage.** All six apps played the standard RAR4, RAR5, 7z, direct video and large-article video posts. Of the three posts with scrambled names, altmount failed the large-article video and decypharr failed the two RAR posts. Each result applies to that specific post. No app rebuffered across 315 successful plays. The harness checked three byte ranges per post.

**Method.** On December 27, 2026, we tested infinidysk nightly `bb08fad9aec8` and the five other apps on one Linux ThinkPad and one home connection. We used each app's defaults, WebDAV or HTTP delivery and 20 TLS connections to Newshosting. Each app and a raw control took each position once across seven rounds. There was no duplicate build to measure noise. Zurg's Usenet support required a sponsor build, so we left it out.

</details>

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

Open `http://<host>:3000`, create the admin account, then add your Usenet providers or a debrid account. Do this before exposing the port to an untrusted network: until an admin exists, anyone who reaches the page can create one.

For headless installs, every setting can be configured with environment variables or secret files; see [Unattended deployment](https://www.infinidysk.com/v2/install/unattended/) and [Environment variables](https://www.infinidysk.com/v2/reference/environment/). Scripts can also use the [admin API](https://www.infinidysk.com/v2/reference/api/) (`/api/v1/openapi.json`, or set `INFINIDYSK_API_DOCS=true` for an API browser at `/api/v1/docs`).

| | |
|---|---|
| **Port** | `3000`, shared by the UI, the SABnzbd and qBittorrent APIs and WebDAV |
| **Mount** | The library is mounted at `/mnt/infinidysk` |
| **Image** | `ghcr.io/infinidysk/infinidysk-next`, for Linux x64 and arm64 |
| **Tags** | `latest` and `v2` follow the newest stable 2.x release, `v2.x.y` pins one release, `edge` carries pre-release test builds, and `nightly` builds daily from `main`. See [Image tags](https://www.infinidysk.com/v2/#image). |

Next steps in the docs:

1. [Run with Docker](https://www.infinidysk.com/v2/install/docker/) or [on Kubernetes with Helm](charts/infinidysk/README.md)
2. [Usenet providers](https://www.infinidysk.com/v2/install/providers/) or a [debrid account](https://www.infinidysk.com/v2/torrents/debrid-accounts/)
3. [Connect your Arr apps](https://www.infinidysk.com/v2/install/connect-arr/)
4. [Settings](https://www.infinidysk.com/v2/reference/settings/)

## Status

2.x is a from-scratch rewrite, so it does not have every 1.x feature yet.

**In 2.x now**

- Streaming over the built-in FUSE mount and WebDAV, with one memory and disk segment cache shared by both
- Optional [deletion from file managers](https://www.infinidysk.com/v2/operate/webdav/#delete-downloads-from-a-file-manager) in categories no Arr uses
- SABnzbd API for Sonarr, Radarr, Lidarr, Whisparr, Sportarr, Chaptarr, HolyArrs (movies and shows) and Scryer
- Symlink or STRM import: symlinks for Plex and other apps on the mount host, STRM files for Emby, Jellyfin and Kodi without the mount
- [Torrents from a TorBox or Real-Debrid account](https://www.infinidysk.com/v2/torrents/debrid-accounts/), added by Sonarr and Radarr or by hand. infinidysk connects to no peers and does not seed
- NZBs with plain files, multipart files and stored RAR4, RAR5 and 7z members, including encrypted members when the NZB name or metadata carries the password
- Usenet providers picked from a built-in catalog with backbones, priority levels, a download speed limit and per-provider quotas, optionally all through one SOCKS5 proxy
- Health checks with media analysis, replacement through the Arr, and optional [PAR2 repair](https://www.infinidysk.com/v2/how-it-works/health/#par2-repair)
- Optional [private S3-compatible storage for PAR2 repairs](https://www.infinidysk.com/v2/operate/repair-bucket/) as an experiment
- Arr queue management, webhooks and a daily library reconciliation
- [Notifications](https://www.infinidysk.com/v2/operate/notifications/) for imports, file health and provider outages
- SQLite and PostgreSQL, with a move from SQLite to PostgreSQL in the UI
- Accounts, single sign-on (OIDC) and optional sign-in bypass for local networks
- Backup and restore for SQLite, [scheduled maintenance jobs](https://www.infinidysk.com/v2/operate/maintenance/) (including unread download cleanup) and Prometheus metrics
- Read traces and support packs for playback problems
- Updates from the System page for installs that run the release archive: a signed download, and the previous version comes back when the new one does not start
- One-time imports from [1.x](https://www.infinidysk.com/v2/upgrade/), [altmount](https://www.infinidysk.com/v2/upgrade/altmount/) (SQLite or PostgreSQL) and [Decypharr](https://www.infinidysk.com/v2/upgrade/decypharr/) libraries from Usenet, TorBox and Real-Debrid (symlinks and signed STRM files)

**Not in 2.x yet**

Addon routes, search, indexers, Prowlarr, Watchtower, Preflight, Warden, debrid services other than TorBox and Real-Debrid, and a BitTorrent client of our own are not in 2.x yet. The [feature comparison](https://www.infinidysk.com/v2/whats-new/#feature-comparison) has the full list.

Compressed archives cannot be streamed. infinidysk detects them and fails the import with a clear reason. Compressed subtitles beside a stored video are left out.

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

The workspace is a set of crates under [`crates/`](crates/). The product binary is [`crates/infinidysk`](crates/infinidysk); it embeds the web UI from `ui/dist`. The other crates are libraries (NNTP, streaming, archives, PAR2, debrid services, queue, health, Arr client, VFS, FUSE, WebDAV, database, importer), and dependencies point downward only.

To work on the UI, run the backend and the Vite dev server side by side. Vite proxies API calls to `http://127.0.0.1:3000`; set `BACKEND_URL` to point it elsewhere.

```sh
INFINIDYSK_CONFIG_DIR="$PWD/scrap/config" cargo run -p infinidysk
cd ui && npm ci && npm run dev
```

To see what the server's Tokio tasks are doing, build the diagnostics build and attach the [`tokio-console`](https://github.com/tokio-rs/console) CLI (`cargo install --locked tokio-console`). The server serves task data on `127.0.0.1:6669`; set `TOKIO_CONSOLE_BIND` to change it. That port has no authentication. The diagnostics build is slower, so never use it for benchmarks. Release, nightly and edge builds never include it. For a Linux host, the `Diagnostics image` workflow builds an image with it from any branch (`ghcr.io/infinidysk/infinidysk-diagnostics`), and `docker build --build-arg TOKIO_CONSOLE=1 .` does the same locally. In a container, set `TOKIO_CONSOLE_BIND=0.0.0.0:6669` and publish the port to the host's loopback only (`-p 127.0.0.1:6669:6669`). With host networking Docker ignores `-p`, so keep the default bind address there. Other containers on the same Docker network can reach the port too, so share that network with trusted containers only.

```sh
RUSTFLAGS="--cfg tokio_unstable" INFINIDYSK_CONFIG_DIR="$PWD/scrap/config" \
    cargo run -p infinidysk --features tokio-console --target-dir target/console
```

The server stays in the foreground. Start the console in a second terminal:

```sh
tokio-console
```

Resume a paused console before you quit it. While it is paused, the server keeps every task that ends in memory, and it stays paused after the console quits.

The console shows a name for each task started with `infinidysk_nntp::spawn_named`: the background loops (`health`, `queue`, `maintenance` and others), the provider connections (`nntp-connection`) and the segment fetches. A `playback-fetch` is the segment a read waits for, a `prefetch` is read-ahead, and an `analysis-fetch` belongs to a read that checks data instead of playing it. A fetch keeps the name it started with, also when a read later waits for a segment that began as read-ahead. A `hedge-fetch` or `read-ahead-hedge` is a second fetch of a slow segment, and `prewarm` opens provider connections ahead of a read. Start a new background task with `spawn_named`, so it has a name too.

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
