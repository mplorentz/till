# syntax=docker/dockerfile:1
#
# Multi-stage build for the till broker sidecar (bead till-8).
#
# Two runtime targets come out of one builder so the compose stack compiles the
# workspace once:
#
#   * `broker`        — `till-bot` (agent HTTP API + Discord gateway in one
#                       process, ADR 0006) and `till-card` (card registration,
#                       ADR 0007), which the operator reaches with
#                       `docker exec -it till till-card add`.
#   * `mock-checkout` — the 4-mode mock checkout site with its `/stats`
#                       submission counter (SPEC §9).
#
# Secrets are never baked in. The images carry no Discord token, agent key or
# age material; everything arrives at run time from the compose env file
# (`docker/env.example` → `docker/.env`, gitignored).

FROM rust:1-bookworm AS build
WORKDIR /src

# Manifests first: a source-only edit must not re-resolve the dependency graph.
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates ./crates

# `--locked` keeps the image pinned to the committed Cargo.lock.
RUN cargo build --release --locked \
      --bin till-bot --bin till-card --bin mock-checkout

# ---------------------------------------------------------------------------
# The broker sidecar
# ---------------------------------------------------------------------------
FROM debian:bookworm-slim AS broker

# `ca-certificates` is the only runtime system dependency: the Discord gateway
# speaks TLS (serenity/rustls). `rusqlite` is built with `bundled`, so there is
# no system libsqlite to install (ADR 0001).
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --create-home --uid 10001 till \
 && install -d -o till -g till /data

COPY --from=build /src/target/release/till-bot /usr/local/bin/till-bot
COPY --from=build /src/target/release/till-card /usr/local/bin/till-card

# The database, the age identity and the masked screenshots all live on the
# volume: the identity must survive a container replacement or every stored
# card becomes undecryptable (ADR 0002 as amended 2026-11-21), and the gateway
# reads captures from the same directory (ADR 0008).
ENV TILL_DB=/data/till.db \
    TILL_ARTIFACTS_DIR=/data/artifacts \
    TILL_BIND_ADDR=0.0.0.0:8080

VOLUME ["/data"]
USER till
EXPOSE 8080
ENTRYPOINT ["till-bot"]

# ---------------------------------------------------------------------------
# The mock checkout site
# ---------------------------------------------------------------------------
FROM debian:bookworm-slim AS mock-checkout

RUN useradd --create-home --uid 10002 mock \
 && install -d -o mock -g mock /data

COPY --from=build /src/target/release/mock-checkout /usr/local/bin/mock-checkout

# The counter file is on the volume so it survives a restart — that is what
# makes "exactly one submit per payment across restarts" assertable (SPEC §9).
# `MOCK_CHECKOUT_PROVIDER_BIND` is set by the compose file: it serves the same
# state on a second origin for the provider-iframe fixture (ADR 0010).
ENV MOCK_CHECKOUT_BIND=0.0.0.0:9390 \
    MOCK_CHECKOUT_STATS_FILE=/data/mock-checkout-stats.jsonl

VOLUME ["/data"]
USER mock
EXPOSE 9390 9391
ENTRYPOINT ["mock-checkout"]
