# OpenCode Board — build entry points.
#
# Each target is a thin wrapper around the command documented in
# README.md / AGENTS.md, so there is exactly one spelling of every
# workflow. The board is run by agents via cargo and Docker Compose;
# there is deliberately no installable-package packaging here.
#
#   make help          list targets (default)
#   make build         cargo build --release
#   make test          cargo test (pass ARGS="..." to narrow, e.g.
#                      ARGS="--test landing" or ARGS="filters")
#   make lint          clippy -D warnings on the lib/bin (test targets
#                      and rustfmt are not gated yet — see NOTE at lint)
#   make fmt           cargo fmt --all
#   make check         cargo check
#   make run           local run with the README's docker-free env
#                      defaults (DATABASE_URL, OPENCODE_URL,
#                      BOARD_PROJECT_ROOTS, PORT — all overridable)
#   make docker-build  docker compose build
#   make up            docker compose up --build -d
#   make down          docker compose down (keeps the board-data volume)
#   make logs          docker compose logs -f board
#   make ps            docker compose ps
#   make clean         cargo clean

CARGO ?= cargo
DOCKER ?= docker
DOCKER_COMPOSE ?= $(DOCKER) compose

# Extra arguments forwarded to cargo, e.g. ARGS="--test board filters".
ARGS ?=

# Number of test binaries the fast full-suite runner executes concurrently.
# Cargo runs test binaries one at a time; the unfiltered `make test` builds
# once with Cargo and runs those same binaries in parallel instead.
PARALLEL_TEST_JOBS ?= 12

# Local-run defaults (README.md "Development"). Environment variables
# and command-line assignments win over these.
DATABASE_URL ?= sqlite:board.db?mode=rwc
OPENCODE_URL ?= http://127.0.0.1:49374
BOARD_PROJECT_ROOTS ?= $(HOME)/Documents
PORT ?= 8787

# Port the containerised board binds on the host (docker-compose.yml).
BOARD_PORT ?= 8787

.DEFAULT_GOAL := help
.PHONY: help build test lint fmt check run dev docker-build up down logs ps clean

help: ## Show this help
	@grep -E '^[a-zA-Z_-]+:.*## ' $(MAKEFILE_LIST) | awk 'BEGIN {FS = ":.*## "}; {printf "  %-15s %s\n", $$1, $$2}'

build: ## Cargo release build
	$(CARGO) build --release $(ARGS)

test: ## Run the full test suite (ARGS="..." to narrow)
	@if [ -z "$(strip $(ARGS))" ]; then \
		python3 tools/parallel-test --jobs $(PARALLEL_TEST_JOBS); \
	else \
		$(CARGO) test $(ARGS); \
	fi

# NOTE: clippy runs on the lib/bin only, with no `cargo fmt --check`
# gate yet. The existing tree is neither rustfmt-clean nor clippy-clean
# in its test targets (a handful of pre-existing warnings there), so
# gating on either would make `make lint` fail on a pristine checkout.
# Production code is gated today; widen this to `--all-targets` (and
# add `fmt --check`) once the test-tree debt is cleaned up as its own
# change. `make fmt` (cargo fmt --all) is there for that cleanup.
lint: ## Clippy with warnings denied (lib/bin)
	$(CARGO) clippy -- -D warnings

fmt: ## Format the code (cargo fmt --all)
	$(CARGO) fmt --all

check: ## Cargo check without building test binaries
	$(CARGO) check $(ARGS)

run: ## Run locally (docker-free env defaults; see README.md)
	DATABASE_URL='$(DATABASE_URL)' OPENCODE_URL='$(OPENCODE_URL)' \
	BOARD_PROJECT_ROOTS='$(BOARD_PROJECT_ROOTS)' PORT='$(PORT)' \
	$(CARGO) run $(ARGS)

dev: run ## Alias for `run`

docker-build: ## Build the board container image
	BOARD_PORT='$(BOARD_PORT)' $(DOCKER_COMPOSE) build

up: ## Start the board via Docker Compose (detached, rebuilds)
	BOARD_PORT='$(BOARD_PORT)' $(DOCKER_COMPOSE) up --build -d

down: ## Stop the board via Docker Compose (keeps the board-data volume)
	BOARD_PORT='$(BOARD_PORT)' $(DOCKER_COMPOSE) down

logs: ## Follow the board container logs
	BOARD_PORT='$(BOARD_PORT)' $(DOCKER_COMPOSE) logs -f board

ps: ## Show the board container status
	BOARD_PORT='$(BOARD_PORT)' $(DOCKER_COMPOSE) ps

clean: ## Cargo clean
	$(CARGO) clean
