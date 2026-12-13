#!/bin/sh
# AppImage entry point for the OpenCode board.
#
# The bare binary's defaults point at the Docker deployment
# (sqlite:/data/board.db, http://host.docker.internal:49374), neither of
# which works in a plain desktop/host run. Override any of them in the
# environment; otherwise fall back to host-local defaults: a per-user
# data directory, OpenCode on its usual loopback port, and projects
# under ~/Documents (the same roots README.md documents for `cargo run`).
set -eu

HERE="$(dirname "$(readlink -f "$0")")"

DATA_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/opencode-board"
mkdir -p "$DATA_DIR"

export DATABASE_URL="${DATABASE_URL:-sqlite:$DATA_DIR/board.db?mode=rwc}"
export OPENCODE_URL="${OPENCODE_URL:-http://127.0.0.1:49374}"
export BOARD_PROJECT_ROOTS="${BOARD_PROJECT_ROOTS:-$HOME/Documents}"

exec "$HERE/opencode-board" "$@"
