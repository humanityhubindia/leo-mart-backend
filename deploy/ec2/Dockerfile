# syntax=docker/dockerfile:1
# Wedding game API image (zhi-wedding-server). Built by docker-compose.yml with the repo root as the
# context; the root .dockerignore lets in only backend/game, backend/data and backend/server.

# ---- build: compile the server (bundled SQLite needs a C compiler) ----
FROM rust:1.97-slim-bookworm AS build
RUN apt-get update \
 && apt-get install -y --no-install-recommends build-essential pkg-config \
 && rm -rf /var/lib/apt/lists/*

WORKDIR /src
COPY backend/game backend/game
COPY backend/data backend/data
COPY backend/server backend/server

WORKDIR /src/backend/server
# The registry and target/ are BuildKit cache mounts, so a redeploy recompiles only what changed. A cache
# mount isn't part of the image, so the binary is copied out of it in the same step.
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,target=/src/backend/server/target,sharing=locked \
    cargo build --release --locked \
 && install -D -m 0755 target/release/zhi-wedding-server /out/zhi-wedding-server

# ---- runtime: same Debian release as the builder, so the glibc matches ----
FROM debian:bookworm-slim
# sqlite3: organisers query the database and the backup service runs .backup with it.
# curl: the health check.
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates sqlite3 curl \
 && rm -rf /var/lib/apt/lists/* \
 && groupadd --system --gid 10001 zhi \
 && useradd --system --uid 10001 --gid 10001 --home-dir /data --no-create-home --shell /usr/sbin/nologin zhi \
 && mkdir -p /data \
 && chown 10001:10001 /data \
 && chmod 0750 /data

COPY --from=build /out/zhi-wedding-server /usr/local/bin/zhi-wedding-server

# BIND and DB_PATH belong to this image (the compose file and Caddy depend on them): don't override them.
ENV BIND=0.0.0.0:8080 \
    DB_PATH=/data/wedding.db \
    RUST_LOG=info

USER 10001:10001
WORKDIR /data
EXPOSE 8080
STOPSIGNAL SIGTERM
HEALTHCHECK --interval=10s --timeout=3s --start-period=20s --retries=3 \
  CMD curl -fsS http://127.0.0.1:8080/api/wedding/health || exit 1
ENTRYPOINT ["/usr/local/bin/zhi-wedding-server"]
