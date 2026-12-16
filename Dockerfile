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
FROM rust:1-bookworm

# curl: HEALTHCHECK (and debugging). ca-certificates: TLS roots.
# gosu: entrypoint starts as root only to fix /data ownership, then drops
# privileges to appuser before exec'ing the board.
# git + cargo: the landing job merges ticket branches and runs the
# test-command(s) from each project's AGENTS.md `## Landing` section
# (`LANDING_TEST_COMMAND`, default `cargo test`, is only the fallback
# when a project lists none) in an isolated landing worktree.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl git gosu \
    && rm -rf /var/lib/apt/lists/*

# Cargo cache on the persistent volume (writable by appuser via entrypoint chown).
ENV CARGO_HOME=/data/cargo

# The container user must match the host uid/gid that owns the bind-mounted
# project directories: the board writes .opencode/agents/*.md (and worktrees
# live under the project tree) there, and root-owned files on the host would
# be a mess. Override with --build-arg APP_UID=... / APP_GID=... (docker
# compose passes them through, defaulting to 1002).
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
