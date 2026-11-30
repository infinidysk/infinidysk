# The volunteer yEnc benchmark: rapidyenc against the Rust codec on generated data.
# No network, no provider and no configuration. Build from the repository root:
#   docker build -f tools/yenc-bench/Dockerfile -t yenc-bench .
FROM ubuntu:26.04 AS build
# archive.ubuntu.com did not answer on 2026-11-30; this mirror did. arm64 uses another host.
RUN sed -i -E 's#http://(archive|security)\.ubuntu\.com#http://azure.archive.ubuntu.com#' /etc/apt/sources.list.d/ubuntu.sources \
    && apt-get update \
    && apt-get install -y --no-install-recommends build-essential ca-certificates cmake curl \
    && rm -rf /var/lib/apt/lists/*
ENV RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo PATH=/usr/local/cargo/bin:$PATH
WORKDIR /src
COPY rust-toolchain.toml ./
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
        | sh -s -- -y --profile minimal --default-toolchain none \
    && rustup toolchain install
COPY . .
# Lets the benchmark lower rapidyenc's decode tier, to compare the tiers of both codecs.
RUN patch -p0 -d crates/yenc/rapidyenc < tools/yenc-bench/rapidyenc-decode-isa.patch
RUN cargo build --release --locked -p infinidysk-yenc --example paired \
    && cp target/release/examples/paired /usr/local/bin/paired
# The same benchmark with every jump kept inside a 32-byte block of code. Intel CPUs from
# Skylake to Cascade Lake cannot keep a jump that crosses such a boundary in their cache of
# decoded instructions (the fix for their JCC erratum), and where a jump lands in a build
# is luck. The run script times the product kernel in both binaries.
RUN if [ "$(uname -m)" = x86_64 ]; then \
        RUSTFLAGS='-C llvm-args=-x86-branches-within-32B-boundaries' \
            cargo build --release --locked -p infinidysk-yenc --example paired --target-dir target-b32 \
        && cp target-b32/release/examples/paired /usr/local/bin/paired-b32; \
    else \
        cp /usr/local/bin/paired /usr/local/bin/paired-b32; \
    fi

FROM ubuntu:26.04
# rapidyenc is C++. `perf` is for the optional mode that counts CPU events.
RUN sed -i -E 's#http://(archive|security)\.ubuntu\.com#http://azure.archive.ubuntu.com#' /etc/apt/sources.list.d/ubuntu.sources \
    && apt-get update \
    && apt-get install -y --no-install-recommends libstdc++6 linux-perf \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /usr/local/bin/paired /usr/local/bin/paired
COPY --from=build /usr/local/bin/paired-b32 /usr/local/bin/paired-b32
COPY tools/yenc-bench/run.sh /usr/local/bin/yenc-bench
ARG COMMIT=unknown
ENV YENC_BENCH_COMMIT=$COMMIT
ENTRYPOINT ["sh", "/usr/local/bin/yenc-bench"]
