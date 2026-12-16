# syntax=docker/dockerfile:1

# ---------------------------------------------------------------------------
# Builder
# ---------------------------------------------------------------------------
FROM rust:1-bookworm AS builder

# build-essential provides cc (needed for the bundled libsqlite3-sys build);
# pkg-config is a belt-and-braces dependency for native build scripts.
RUN apt-get update \
    && apt-get install -y --no-install-recommends build-essential pkg-config \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app

COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY static ./static
COPY migrations ./migrations

RUN cargo build --release --locked

# ---------------------------------------------------------------------------
# Runtime
# ---------------------------------------------------------------------------
# Slim runtime only: no compiler, package manager, or VCS toolchains. Project
# files/worktrees, SSH agents, git and toolchains stay on the host OpenCode side.
FROM debian:bookworm-slim

# curl: HEALTHCHECK (and debugging). ca-certificates: TLS roots.
# gosu: entrypoint starts as root only to fix /data ownership, then drops
# privileges to appuser before exec'ing the board.
# The runtime is a control plane: project files, worktrees, SSH agents and
# developer toolchains stay on the host and are reached through the host
# OpenCode service + plugin. Only the /data volume is persisted here.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl gosu \
    && rm -rf /var/lib/apt/lists/*

# The non-root user only owns the /data volume (SQLite + WAL). Override with
# --build-arg APP_UID=... / APP_GID=... (docker compose passes them through,
# defaulting to 1002).
ARG APP_UID=1002
ARG APP_GID=1002
RUN groupadd --gid "${APP_GID}" appgroup \
    && useradd --uid "${APP_UID}" --gid appgroup --create-home appuser

COPY --from=builder /app/target/release/opencode-board /usr/local/bin/opencode-board

# Entrypoint: ensure /data (the board-data volume mount) is writable by
# appuser, then drop root via gosu. The image intentionally has no USER
# directive: the process runs as root only inside this shell wrapper, and
# `exec gosu appuser "$@"` replaces it with the unprivileged user.
RUN printf '%s\n' \
        '#!/bin/sh' \
        'set -e' \
        'mkdir -p /data' \
        'chown -R appuser:appgroup /data' \
        'exec gosu appuser "$@"' \
        > /usr/local/bin/docker-entrypoint.sh \
    && chmod +x /usr/local/bin/docker-entrypoint.sh

EXPOSE 8787

HEALTHCHECK --interval=15s --timeout=5s --retries=5 \
    CMD curl -fs http://127.0.0.1:8787/healthz || exit 1

ENTRYPOINT ["/usr/local/bin/docker-entrypoint.sh"]
CMD ["opencode-board"]
