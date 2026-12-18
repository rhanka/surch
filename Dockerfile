# Surch — multi-stage Dockerfile.
# Stage 1 (builder): pin a slim Rust toolchain and produce release binaries.
# Stage 2 (bench-driver): shell-capable CI/K8s benchmark tools.
# Stage 3 (runtime): the owner's hardened ghcr.io/rhanka/base/cc image
# (apko + Wolfi, glibc track): no shell, no package manager, CA certificates,
# non-root uid/gid 65532, and a small base image.
#
# The runtime ships on the owner's hardened base images
# (https://github.com/rhanka/base-images), always pinned by digest: the
# authoritative value is `current.<image>.digest` in rollout.json, the moving
# tag (`glibc`) is for humans only. The bench-driver stage cannot move there
# yet (see its TODO). The builder stage is build-only and never shipped, so it
# keeps the official Rust image. Bump and verify procedure:
# docs/ops/base-images.md. No stage installs or relies on a Python interpreter.
#
# Build:
#   docker build -t ghcr.io/rhanka/surch:dev .
# Run:
#   docker run --rm -p 7700:7700 ghcr.io/rhanka/surch:dev

# Keep this at or above the Cargo.lock MSRV floor. The AWS SDK family
# currently requires rustc 1.91.1.
FROM rust:1.91.1-slim-bookworm@sha256:8514999d4786ef12efe89239e86b3d0a021b94b9d35108c8efe6c79ca7dc1a65 AS builder
WORKDIR /usr/src/surch

# Install minimal build deps. `pkg-config` and `libssl-dev` are needed by
# transitive crates that may link against system OpenSSL during dependency
# resolution; if Surch eventually switches every dep to rustls we can
# drop these. `build-essential` provides `make` + `gcc` required by
# `tikv-jemalloc-sys` to compile the bundled jemalloc C sources for
# Track A wp-a-perf-followups.md Lot 1.7.
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      build-essential \
      pkg-config \
      libssl-dev \
      ca-certificates \
 && rm -rf /var/lib/apt/lists/*

# Copy the workspace manifests first so dependency resolution is cached.
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY tests ./tests

# Build release binaries; LTO + strip are already configured in the
# workspace Cargo.toml. The runtime stage only copies `surch-api`, while
# the K8s benchmark driver copies the reporting binaries below.
RUN cargo build --release --locked -p surch-api -p surch-demo --bins

# Bench driver stage: used only by K8s Jobs that need `/bin/sh`, curl,
# jq, awk, tar, and the benchmark/reporting tools. No shell code here
# calls `wget` any more: readiness probes use `curl`, so a busybox with
# no `wget` applet (the `base/toolbox-bash` target below) is enough.
# Keeping it separate preserves the small runtime image for the actual
# API server.
#
# TODO(base-images): this stage is still on debian:bookworm-slim. The four
# bench scripts shipped here are now busybox-safe: no GNU coreutils, no
# procps and no gawk (POSIX awk only, `$EPOCHREALTIME` instead of
# `date +%s.%N`, VmRSS from /proc/<pid>/status instead of `ps -p`, the NDCG
# discount table instead of awk `log()`/`^`). The owner's
# ghcr.io/rhanka/base/toolbox:1 (busybox, curl, jq, s5cmd,
# postgresql-18-client, ca-certificates-bundle, tzdata) covers curl, jq, the
# CA bundle and every applet used here, but ships no bash, and every script
# in scripts/bench/ is `#!/usr/bin/env bash` and uses bash syntax (`<<<`
# here-strings, `set -o pipefail`, `local`, `$EPOCHREALTIME`). That makes
# bash the only missing piece: this stage needs bash plus busybox, curl, jq
# and CA certificates, nothing else. Switch to
# ghcr.io/rhanka/base/toolbox-bash:1@sha256:<digest> once that variant is
# published (pin the digest from base-images rollout.json, as for `cc`), and
# drop the apt list below with the old base. See docs/ops/base-images.md.
FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e AS bench-driver

RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      bash \
      ca-certificates \
      curl \
      gawk \
      jq \
      libssl3 \
      tar \
      wget \
 && rm -rf /var/lib/apt/lists/*

COPY --from=builder /usr/src/surch/target/release/artillery_bench /usr/local/bin/artillery_bench
COPY --from=builder /usr/src/surch/target/release/bench_report /usr/local/bin/bench_report
COPY --from=builder /usr/src/surch/target/release/b1_oracle /usr/local/bin/b1_oracle
COPY scripts/bench/rss-sample.sh /usr/local/bin/rss-sample.sh
COPY scripts/bench/scifact-ndcg.sh /usr/local/bin/scifact-ndcg.sh
COPY scripts/bench/trec-covid-ndcg.sh /usr/local/bin/trec-covid-ndcg.sh
COPY scripts/bench/beir-ndcg.sh /usr/local/bin/beir-ndcg.sh

# INSEE 10k fixture (mapping + gzipped NDJSON bulk payload). Shipped
# inside the bench-driver image so insee-bench K8s Jobs can bootstrap
# the `deces` index on both engines before driving artillery_bench.
COPY tests/matchid_compat/deces/mapping.json /usr/local/share/deces/mapping.json
COPY tests/matchid_compat/deces/slice-10000.ndjson.gz /usr/local/share/deces/slice-10000.ndjson.gz
# matchID v1 replay fixture used by the Elasticsearch 8.6.1 b1_oracle
# gate.
COPY tests/matchid_compat/replays/deces_v1.json /usr/local/share/deces/replays/deces_v1.json
# matchID v2 fixtures (multi-field + edge_ngram autocomplete) used by the
# Elasticsearch 8.6.1 b2_oracle gate.
COPY tests/matchid_compat/deces/mapping_v2.json /usr/local/share/deces/mapping_v2.json
COPY tests/matchid_compat/replays/deces_v2.json /usr/local/share/deces/replays/deces_v2.json

RUN chmod 0755 \
      /usr/local/bin/artillery_bench \
      /usr/local/bin/bench_report \
      /usr/local/bin/b1_oracle \
      /usr/local/bin/rss-sample.sh \
      /usr/local/bin/scifact-ndcg.sh \
      /usr/local/bin/trec-covid-ndcg.sh \
      /usr/local/bin/beir-ndcg.sh \
 && chmod 0644 \
      /usr/local/share/deces/mapping.json \
      /usr/local/share/deces/mapping_v2.json \
      /usr/local/share/deces/slice-10000.ndjson.gz \
      /usr/local/share/deces/replays/deces_v1.json \
      /usr/local/share/deces/replays/deces_v2.json

USER 65532:65532
WORKDIR /work

# Runtime stage: the owner's hardened base image for compiled binaries
# (apko + Wolfi, `glibc` track). It plays the same role as the previous
# distroless cc image: glibc, libgcc, libstdc++, libatomic, /etc/passwd with
# uid 65532, and no shell, no package manager, no attack surface. Pinned by
# digest: `current.cc.digest` in rhanka/base-images rollout.json.
#
# CA certificates: base/cc ships ca-certificates-bundle and sets
# SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt, so outbound TLS (S3
# snapshots, remote clusters) keeps a trust store. Surch links no OpenSSL
# (reqwest/aws-sdk use rustls), and rustls-native-certs honours SSL_CERT_FILE;
# the image does not ship the per-hash /etc/ssl/certs/<hash>.0 symlinks that
# only OpenSSL-based clients read.
FROM ghcr.io/rhanka/base/cc:glibc@sha256:f09262d6b8dfaa7b232b47ad2b1e32d87da25dd11eea4a72b7c55141fee66842 AS runtime

# OCI image labels per https://github.com/opencontainers/image-spec/blob/main/annotations.md
LABEL org.opencontainers.image.title="surch" \
      org.opencontainers.image.description="OpenSearch-compatible Rust search engine" \
      org.opencontainers.image.source="https://github.com/rhanka/surch" \
      org.opencontainers.image.licenses="Apache-2.0" \
      org.opencontainers.image.documentation="https://github.com/rhanka/surch/blob/main/README.md"

COPY --from=builder /usr/src/surch/target/release/surch-api /usr/local/bin/surch-api

# Numeric uid/gid on purpose: never depend on a `nonroot` name resolving in
# /etc/passwd, whatever the base image ships.
USER 65532:65532
EXPOSE 7700
# `MALLOC_CONF` is read by the jemalloc global allocator wired in
# `crates/surch-api/src/main.rs` (Track A wp-a-perf-followups.md
# Lot 1.7): `background_thread:true` enables the async purge thread;
# `dirty_decay_ms:0` and `muzzy_decay_ms:0` release freed pages to
# the OS immediately instead of holding them in the heap arenas.
# Together they let the post-`_refresh` `finalize_postings()` drop
# show up in RSS within seconds, recovering the ~700 MiB that the
# glibc default left mapped on the BEIR TREC-COVID 171 k workload.
ENV SURCH_HOST=0.0.0.0 SURCH_PORT=7700 RUST_LOG=warn \
    MALLOC_CONF=background_thread:true,dirty_decay_ms:0,muzzy_decay_ms:0

ENTRYPOINT ["/usr/local/bin/surch-api"]
