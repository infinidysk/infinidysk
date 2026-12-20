# The web UI; only its static build reaches the image.
FROM node:26-trixie-slim AS ui
WORKDIR /ui
COPY ui/package.json ui/package-lock.json ./
RUN --mount=type=cache,target=/root/.npm npm ci
COPY ui/ ./
RUN npm run build

# Native glibc build on the runtime's Ubuntu release.
FROM ubuntu:26.04 AS rust
RUN apt-get update \
    && apt-get install -y --no-install-recommends build-essential ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*
ENV RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo PATH=/usr/local/cargo/bin:$PATH
WORKDIR /src
COPY rust-toolchain.toml ./
# cargo-chef is pinned for reproducibility; Dependabot does not track `cargo install`,
# so bump this version manually when updating the Rust toolchain.
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
        | sh -s -- -y --profile minimal --default-toolchain none \
    && rustup toolchain install \
    && cargo install cargo-chef --version 0.1.78 --locked

FROM rust AS plan
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

# Dependencies build in their own layer, reused until Cargo.lock, a manifest or a vendored
# crate changes. The recipe keeps the `[patch]` paths into vendor/ but not the crates there.
FROM rust AS build
# Set to 1 (`--build-arg TOKIO_CONSOLE=1`) for the developer diagnostics build: the `tokio-console`
# feature, which needs the `tokio_unstable` cfg. Release, nightly and edge builds leave it empty.
ARG TOKIO_CONSOLE=""
# The steps below test for a non-empty value, so `0` or `false` would build the diagnostics build.
RUN case "$TOKIO_CONSOLE" in ""|1) ;; *) echo "TOKIO_CONSOLE must be empty or 1, not '$TOKIO_CONSOLE'" >&2; exit 1 ;; esac
COPY --from=plan /src/recipe.json ./
COPY vendor/ vendor/
RUN if [ -n "$TOKIO_CONSOLE" ]; then export RUSTFLAGS="--cfg tokio_unstable"; fi \
    && cargo chef cook --release --locked -p infinidysk ${TOKIO_CONSOLE:+--features tokio-console} \
        --recipe-path recipe.json
COPY . .
COPY --from=ui /ui/dist ui/dist
# The full commit hash, so the server can tell when `main` has moved on.
ARG COMMIT=""
# The name of an unreleased build (`edge-<YYYYMMDD>.<HHMM>`), shown in the UI; empty for a release.
ARG BUILD=""
RUN if [ -n "$TOKIO_CONSOLE" ]; then export RUSTFLAGS="--cfg tokio_unstable"; fi \
    && INFINIDYSK_COMMIT="$COMMIT" INFINIDYSK_BUILD="$BUILD" cargo build --release --locked -p infinidysk \
        ${TOKIO_CONSOLE:+--features tokio-console} \
    && cp target/release/infinidysk /usr/local/bin/infinidysk \
    && rm -rf target

# Only the binary, for the release archives (`--target binary --output type=local,dest=<dir>`).
FROM scratch AS binary
COPY --from=build /usr/local/bin/infinidysk /infinidysk

FROM ubuntu:26.04
# `upgrade` installs the Ubuntu security updates published since the base image was built.
# A build reuses this layer from the cache, so the packages are as old as that layer. Move
# the date to make every later build install them again; the image scan
# (.github/workflows/image-scan.yml) says when that is needed.
# /usr/bin/pebble is the base image's own service manager. This image never runs it, and no
# package owns it, so `upgrade` cannot update it.
ARG PACKAGES_REFRESHED=2026-12-20
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get upgrade -y \
    && apt-get install -y --no-install-recommends ca-certificates ffmpeg fuse3 \
    && rm -rf /var/lib/apt/lists/* /usr/bin/pebble
COPY --from=build /usr/local/bin/infinidysk /usr/local/bin/infinidysk
# Declared after the layers above so a new commit does not rebuild them.
ARG COMMIT=""
ARG VERSION=""
LABEL org.opencontainers.image.title="infinidysk" \
      org.opencontainers.image.description="Usenet-backed virtual filesystem with a SABnzbd-compatible API, FUSE and WebDAV" \
      org.opencontainers.image.source="https://github.com/infinidysk/infinidysk" \
      org.opencontainers.image.url="https://www.infinidysk.com/" \
      org.opencontainers.image.documentation="https://www.infinidysk.com/v2/" \
      org.opencontainers.image.licenses="MIT" \
      org.opencontainers.image.revision="$COMMIT" \
      org.opencontainers.image.version="$VERSION"
# Tells infinidysk it runs from this image, so it never offers to replace its own binary.
ENV INFINIDYSK_CONTAINER=1
VOLUME /config
EXPOSE 3000
# Healthy once the database, the FUSE mount (when /dev/fuse is there) and the import worker
# answer. The start period covers a first start that imports a 1.x install; a normal start
# turns healthy within seconds.
HEALTHCHECK --interval=30s --timeout=10s --start-period=10m --start-interval=5s --retries=3 \
    CMD ["/usr/local/bin/infinidysk", "healthcheck"]
ENTRYPOINT ["/usr/local/bin/infinidysk"]
