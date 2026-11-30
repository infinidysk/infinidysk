# The volunteer yEnc benchmark: rapidyenc against the Rust codec on generated data.
# No network, no provider and no configuration. Build from the repository root:
#   docker build -f tools/yenc-bench/Dockerfile -t yenc-bench .
FROM ubuntu:26.04 AS build
RUN apt-get update \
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
# The same code, linked to load at a fixed address, for the probe.
RUN RUSTFLAGS='-C link-arg=-no-pie' cargo build --release --locked -p infinidysk-yenc \
        --example paired --target-dir target-static \
    && readelf -h target-static/release/examples/paired | grep -q 'Type:.*EXEC' \
    && cp target-static/release/examples/paired /usr/local/bin/paired-static

FROM ubuntu:26.04
# rapidyenc is C++.
RUN apt-get update \
    && apt-get install -y --no-install-recommends libstdc++6 \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /usr/local/bin/paired /usr/local/bin/paired-static /usr/local/bin/
COPY tools/yenc-bench/run.sh /usr/local/bin/yenc-bench
ARG COMMIT=unknown
ENV YENC_BENCH_COMMIT=$COMMIT
ENTRYPOINT ["sh", "/usr/local/bin/yenc-bench"]
