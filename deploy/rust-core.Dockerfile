# syntax=docker/dockerfile:1
#
# The Rust core as a standalone image.
#
# Contract: user 1000:0, data at /var/lib/vogt, entrypoint the lifecycle
# runner, and a `vogt` binary on PATH that answers `init` and `serve`.
#
# Build context is the repository root:
#
#   docker build -t vogt-core:rust -f deploy/rust-core.Dockerfile .
#
# It is the core slot of `deploy/vogt.compose.yml`: the standalone core the
# contributor stack fronts.

ARG RUST_IMAGE=rust:1-bookworm
ARG DEBIAN_IMAGE=debian:bookworm-slim

FROM ${RUST_IMAGE} AS build
WORKDIR /src
# The core crate lives in the engine workspace so `cargo test -p vogt-core`
# works from engine/. This image builds it alone: the workspace also contains
# the engine server, which this image does not ship and should not compile.
COPY engine/core core
# `vogt-core` depends on the contract crate by path (`../contract`). It has to
# sit beside the copied core, or cargo stops at
# `failed to read /src/contract/Cargo.toml`.
COPY engine/contract contract
# A generated workspace, not engine/Cargo.lock: that lock names the engine
# server, which this image does not build, and cargo refuses a lock whose
# members are absent. The rust-version is read from the workspace file so it
# cannot drift from engine/Cargo.toml.
COPY engine/Cargo.toml /tmp/engine-Cargo.toml
RUN ver=$(sed -n 's/^rust-version = "\(.*\)"/\1/p' /tmp/engine-Cargo.toml) \
    && test -n "$ver" \
    && printf '%s\n' \
      '[workspace]' \
      'members = ["core", "contract"]' \
      'resolver = "2"' \
      '' \
      '[workspace.package]' \
      'edition = "2021"' \
      'license = "AGPL-3.0-only"' \
      'repository = "https://github.com/TheDancingDeveloper-org/vogt"' \
      "rust-version = \"$ver\"" \
      > Cargo.toml
WORKDIR /src
RUN cargo build --release -p vogt-core

FROM ${DEBIAN_IMAGE} AS runtime

LABEL org.opencontainers.image.title="vogt" \
      org.opencontainers.image.description="Vogt core, the Rust build" \
      org.opencontainers.image.source="https://github.com/TheDancingDeveloper-org/vogt" \
      org.opencontainers.image.licenses="AGPL-3.0-only"

# wget is the health probe. vogt-lifecycle health GETs
# VOGT_LIFECYCLE_HEALTHCHECK_URL, and the Rust image has no Python (WI-1082,
# WI-2679). A compose healthcheck that exits 127 stays unhealthy forever.
RUN apt-get update \
    && apt-get install -y --no-install-recommends git ca-certificates wget \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 1000 vogt \
    && useradd --uid 1000 --gid 0 --no-create-home --shell /usr/sbin/nologin vogt \
    && mkdir -p /var/lib/vogt \
    && chown root:0 /var/lib/vogt \
    && chmod 0770 /var/lib/vogt

# The binary is installed as `vogt`; `vogt-core` and `vogt-mcp-remote` link to
# it (it picks its mode from argv[0]).
COPY --from=build /src/target/release/vogt-core /usr/local/bin/vogt
RUN ln -s vogt /usr/local/bin/vogt-core \
    && ln -s vogt /usr/local/bin/vogt-mcp-remote
COPY --chmod=755 vogt-lifecycle.sh /usr/local/bin/vogt-lifecycle

ENV VOGT_DATA_DIR=/var/lib/vogt
VOLUME ["/var/lib/vogt"]
USER 1000:0
ENTRYPOINT ["/usr/local/bin/vogt-lifecycle"]
CMD ["--help"]
