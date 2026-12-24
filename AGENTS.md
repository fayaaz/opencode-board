# AGENTS.md — instructions for agents working on this repo

This file is the entry point for any agent (or human) asked to change the
**OpenCode Board** codebase. Read it before writing code. It summarises the
**architecture** (see §1) and — importantly — mandates that all work follows
**TDD** (test-driven development, see §7). User/operator documentation
(quickstart, configuration, troubleshooting) lives in `README.md`; this file
is about how the code fits together and how to change it safely. When the two
disagree about *behaviour*, trust the tests and the code, then fix the docs.

## 1. Architecture

OpenCode Board is a small Kanban board that acts as a front-end and
coordinator for a host-local [OpenCode](https://opencode.ai) service (V2 API).
Humans create cards on the board; a background **coordinator** loop picks up
cards in **Ready**, creates a git worktree and an OpenCode session for each
one, assigns an agent, and sends it the task as a prompt. When the session
finishes the card moves to **Review** — a human gate — and approving it
triggers the **landing** job, which merges the ticket branch into the main
checkout and only moves the card to **Done** if the landing tests pass.

```
LAN browser ──HTTP──▶ opencode-board container (Axum, :8787, host networking)
                        │  ├─ embedded static UI (static/, rust-embed)
                        │  ├─ coordinator loop (background tokio task)
                        │  └─ landing job (serialized, on approval)
                        │◀─────────▶ volume board-data:/data
                        │              └─ board.db (SQLite + WAL, sqlx)
                        │ HTTP + Basic auth (OPENCODE_PASSWORD env; see §5)
                        ▼
                      OpenCode service on the host (loopback only,
                      e.g. http://127.0.0.1:49374 — port is dynamic)
                        │ OpenCode API first for projects/agents/sessions/
                        │ worktrees/models/diffs/messages/permissions/questions
                        │ host bridge only for what the API lacks (host git,
                        ▼ filesystem, project probe, agent files):
                      host filesystem/git ── board host-op via session shell API
                      (paths are opaque host-local handles; the host `board`
                       CLI executes fixed operations, no shell/model prompt)
```

The board container is a **mountless control plane**: the only volume is
`board-data` at `/data`, and host project/worktree paths are opaque
host-local handles exchanged with the OpenCode API and the host bridge.

### Components

| Component | Where | Role |
| --- | --- | --- |
| HTTP server + all API/coordinator/landing logic | `src/lib.rs` | Single-module Axum app (~7.9k lines: routing, handlers, auth, coordinator, landing, OpenCode proxying). Entry point is `pub async fn build_app(Config)` (`src/lib.rs`, near the end). |
| Binary / env parsing | `src/main.rs` | Thin `#[tokio::main]`: reads env vars into `Config`, calls `build_app`, binds `0.0.0.0:$PORT`. Almost no logic lives here. |
| Web UI | `static/index.html`, `static/app.js`, `static/style.css` | Vanilla HTML/CSS/JS single-page app, **embedded at compile time** via `rust-embed` (`Assets` in `src/lib.rs`) and served at `/`, `/app.js`, `/style.css` with `Cache-Control: no-cache`. Talks to the JSON API and subscribes to live updates over WebSocket (`/api/ws`). |
| Database | `migrations/*.sql` + SQLite via `sqlx` | Schema applied automatically on startup by `sqlx::migrate!("./migrations")` inside `build_app` (WAL, foreign keys on). One resource file per schema step, numbered `0001_…` … `0039_…` (`0022` adds `chat_messages.parts_json`; `0024` retires board-managed agents: drops `agents.source`/`permission_preset` so the table is a pure file-sync cache; `0025` adds `cards.live_child_sessions` for transitive subagent liveness; `0027` adds `projects.settings_json` for per-project ticket-start/landing/review settings; `0028` adds per-card AI review status/verdict/audit columns; `0029` adds `coordinator_chat_sessions.archived_at` so coordinator chat sessions are soft-archived instead of deleted; `0030` adds legacy `workflow_command_runs` callback records (workflow shell commands and deterministic host operations now execute via the OpenCode session shell API and no longer use that table for host operations); `0031` adds `api_tokens.token_kind`/`review_round` and the one-shot `review_verdict_submissions` table for review-scoped verdict tokens; `0032` adds legacy host-operation columns — `kind`, `operation`, `args_json`, `result_json` — to `workflow_command_runs` (rejected on the legacy callback route now); `0033` adds `cards.review_owner`/`review_lease_expires_at` for in-flight AI review run ownership and leases; `0034` adds the `card_links` table for arbitrary-labelled card links; `0035` adds the legacy `host_operation_runs` table (removed one-time-token callback flow, no longer used by the host bridge); `0036` adds `projects.is_git`, persisted on create/sync from `project.probe`/OpenCode `vcs` so project list and board JSON never dispatch a host probe per project on every read; `0037` adds `coordinator_turns.retry_count` for the bounded automatic retry of coordinator turns whose board-actions failed to parse; `0038` adds `coordinator_turn_actions.action_json` so retry replies skip actions already applied ok by the failed reply/earlier retry turns; `0039` adds the durable in-flight dispatch claim columns `cards.dispatch_claim`, `cards.dispatch_claim_owner` and `cards.dispatch_lease_expires_at`). |
| Coordinator | `coordinator_tick_inner` / `coordinator_tick` in `src/lib.rs` | Background loop (spawned in `build_app` when `COORDINATOR_ENABLED`) and on-demand via `POST /api/coordinator/tick`. Detects pending agent questions, reconciles sessions, accepts dispatched cards, dispatches Ready cards (`dispatch_to_opencode`), and claims cards entering Review for the project's configured review workflow. The Ready-card dispatch phase is singleflighted in-process (`dispatch_lock`) and each card is durably claimed with an atomic conditional UPDATE (`dispatch_claim`/`dispatch_claim_owner`/`dispatch_lease_expires_at`) before any pre-worktree command/session/worktree work, so overlapping ticks cannot double-dispatch; the claim is cleared in the success/failure card UPDATE, on early cancellation via a drop guard, when expired, and for all cards at board startup. Real dispatch also honors the project `ticket_start.max_in_progress` cap and per-agent `max_concurrent` under the serialized phase (claimed cards count as active). AI review claims (`review.mode`: `human` default unchanged, `ai` and `hybrid` run an AI reviewer via a fresh reviewer session that receives a short-lived review-scoped token and submits its structured `approve`/`request_changes`/`needs_human` verdict via the `board_review_verdict` plugin tool / `board review-verdict` CLI (`POST /api/cards/{id}/review-verdict`), with streamed-text fallback retained, and the coordinator posts a verdict comment with audit fields on the card; AI approve uses the same serialized landing job and test gate as human Approve). Each tick and at startup the coordinator reconciles stale AI review runs left by a dead board process: run ownership is persisted via `review_owner` and `review_lease_expires_at`, and reconciliation re-attaches a live reviewer session, applies a persisted/terminal verdict, or finalizes the run as needs_human/failed with an actionable error without overwriting a human action. The reviewer session id is recorded on the card and exposed as an additive `review_session` object; the drawer can jump into that transcript read-only, and a missing/expired session answers 404 `{expired:true}` instead of 502. Coordinator-chat turns whose board-actions failed to parse are automatically retried without a human message: a bounded chain (cap 2, `coordinator_turns.retry_count`) records a system retry note and sends a correction prompt on the same upstream session, captures/finalizes the retry reply exactly once, and leaves a persistent exhaustion note at the cap; capture timeouts and upstream errors are never auto-retried. Retries serialize prompt+capture per upstream session with blocking human chat turns and yield/cancel when a newer human/non-retry turn or in-flight human chat request exists (so a retry cannot consume or attribute a newer turn's reply), and dedupe re-emitted actions against actions already applied ok by the failed reply/earlier retry turns. Known crash gap: if the board dies between inserting the durable retry turn and sending its correction prompt, that pending retry row has no upstream prompt behind it and is later failed as stale (no further automatic retry is sent). |
| Landing job | `run_landing` / `approve_card` in `src/lib.rs` | Serialized by a global `landing_lock` mutex. On approval of a card that has a worktree, landing **discovers the plan in precedence order** (§11 is this repo's canonical example — per-project landing settings live in board storage and take precedence over the files): (0) per-project landing settings stored in `projects.settings_json` (`GET/PUT/PATCH /api/projects/{id}/settings`, editable via the project settings UI or coordinator `update_project_settings` action; stored outside ticket worktrees so a ticket cannot rewrite its own gate), (1) local `.opencode/landing.md` in the **main checkout only** (local board state, never ticket-worktree, not committed), (2) the structured AGENTS.md `## Landing` section (main checkout authoritative, ticket-worktree copy only a fallback when main has none, so a ticket cannot rewrite its own landing gate), (3) a plan inferred from the whole project guidance when confident — logged with evidence and persisted to the local file after a successful landing — or (4) ask the user (`landing_status="needs-input"` + card comment + drawer/`POST /api/cards/{id}/landing-choice`, whose answer is persisted locally; conflicting instructions are surfaced, never guessed). It resolves any per-project landing configuration saved in `projects.settings_json` (`GET/PUT/PATCH /api/projects/{id}/settings`, editable by the coordinator via `update_project_settings`, plus the project settings UI) first, then falls back to the file-based discovery below; it parses strategy (merge, squash, rebase-ff, mark-done-only, custom or pr-only), test-command(s), conflict-policy and optional worktree requirement toggles, then preflights step by step (ticket worktree clean → ticket branch ahead of its merge-base → main checkout on a branch), merges/squashes --no-commit or rebases detached in an isolated landing worktree (or runs the explicit custom/pr-only command sequence in main without merging), dispatches the plan's test-command(s) to host OpenCode sessions in the isolated worktree or `test_working_directory`, commits (except rebase-ff), fast-forwards main (only if main has not moved; dirty overlapping files block by default or are handled by `dirty_main_policy=stash|clean`; unrelated dirty files in main never block), moves the card to Done and revokes its old card-scoped tokens, then dispatches optional `post_landing_command` to a host session (non-fatal, output logged) and, when `landing.post_landing_prompt` is configured, sends the post-landing agent follow-up via the host OpenCode service as a non-fatal `post-landing-agent` step using a freshly minted card-scoped token — `landing.post_landing_session=existing` (default) continues the card's implementation session, `fresh` explicitly opens a new session. All workflow shell commands (`pre_worktree_command`, `pre_landing_command`, `post_landing_command`, landing `test_commands`, `custom_command`, `pr_command`) are executed through the real OpenCode v2.4.5 session shell API (`POST /api/session/{id}/shell` with a body containing only optional `id` and required `command`, `additionalProperties: false`; runs in the session's working directory; returns `204 No Content` with no body), inside the OpenCode session. Explicit command cwd is reconciled by creating or moving the target session into it, `BOARD_*` env vars (`BOARD_CARD_ID`, etc.) are propagated in the shell command text via shell-safe `export` assignments, and the structured outcome (shell id, `status` running/exited/timeout/killed, `exit`, merged output) is polled from the session shell message and/or `GET /api/shell/{id}` + `/api/shell/{id}/output` until terminal within the configured timeout using a dedicated client (long-running landing tests up to 1800s are not cut off at 15s); the board container never runs `sh -c` for them and fails closed with an actionable shell-API/OpenCode-version error if the endpoint is unavailable or returns a non-2xx response (OpenCode v2.4.5's session shell API does not enforce agent-file permission entries). Landing git/plumbing operations (worktree lifecycle, merge/squash/rebase-ff, commits, preflight git queries, dirty-main handling and fast-forward) run through deterministic host operations executed via the OpenCode session shell API (`board host-op <operation> --args-json <json>` on the host `board` CLI); landing guidance file reads/writes use the host OpenCode V2 file API with the host bridge (`board host-op` `fs_read_text`/`fs_write_text`) as fallback — never container-side project mounts. A read-only landing plan preview is computed lazily only by `GET /api/cards/{id}/landing-preview` using a dedicated short-lived bounded host session (never the card's implementer session, and cleaned up afterwards); card/list JSON carries an additive `landing_preview` field that is always null (and the card drawer fetches the endpoint). Every outcome comment lists the landing steps followed, the commands run, and the result; any failure names the failing step and remedy, leaves the card in Review with `landing_status="failed"`, and is safely retryable. A plan listing no test-command falls back to `LANDING_TEST_COMMAND`. If the work then lands in another commit by hand, the coordinator chat can correct the pill (`mark_landed` / `update_landing_status` actions, also via `PATCH` landing fields and `board mark-landed`): it records the commit, posts a "Marked landed" comment, moves the card to Done and revokes its tokens; manual landing updates are refused while a landing job is in flight and for card-scoped dispatch tokens. |
| OpenCode proxy | `AppState::oc_get` / `oc_get_value` / `oc_post` / `oc_patch` / `oc_delete_value` (shared `oc_request`), plus `oc_read_host_file` / `oc_write_host_file` in `src/lib.rs` | The board never calls models/providers itself; it proxies the host OpenCode V2 service (`OPENCODE_URL`, Basic auth from `OPENCODE_PASSWORD`, or `OPENCODE_PASSWORD_FILE` for development) for projects, agents, models, providers, sessions, diffs, messages, session rename/archive, message fork/revert, permission replies, question replies and the host **file API** routes `GET /api/fs/read/{path}?location[directory]=...` and `POST /api/experimental/fs/write?location[directory]=...&path=...` used for landing guidance. Upstream failures surface as `502` (`bad_gateway`). |
| Agent CLI | `tools/board` | Zero-dependency Python (stdlib only) CLI agents use to manage cards (`list/get/create/update/move/assign/comment/wait`), links (`links/link/unlink`), submit a reviewer verdict (`review-verdict`) and, for coordinator-session tokens, agents (`agent list/create/sync`). Installed to `~/.local/bin/board` on the host where OpenCode runs agents. Agents authenticate with a short-lived, project-scoped API token minted at dispatch; reviewer sessions use a review-scoped token accepted only by `POST /api/cards/{id}/review-verdict` (see §8). |
| OpenCode plugin (host) | `plugin/` | V2 server plugin (`@fayaaz/opencode-board`, id `opencode-board`) loaded into the **host OpenCode process**, not the board container: native `board_*` tools (including `board_list_links`, `board_create_link` and `board_delete_link`), read-only `/board`, embedded skill, and optional legacy host workflow-command tools (`board_run_workflow_command` / `board_report_workflow_command`); a thin client reusing the per-card dispatch token (no token/password config option, never launches the board server). Deterministic host operations are not plugin tools: the board executes the host `board` CLI (`board host-op <operation> --args-json <json>`, from `tools/board` on the host PATH) through the OpenCode session shell API, so the board container needs no host project or credential mounts. Agent-facing install/verify/update/troubleshooting instructions: [`docs/opencode-plugin-install.md`](docs/opencode-plugin-install.md) (design: `docs/opencode-plugin.md`). |
| Deployment | `Dockerfile`, `docker-compose.yml` | Multi-stage Rust build (`rust:1-bookworm` builder → `debian:bookworm-slim` runtime with only `ca-certificates`, `curl` and `gosu`; non-root `appuser` via `gosu` entrypoint). The runtime is a mountless control plane: no `git`/cargo, no host project, worktree or credential bind mounts (the `board-data` volume at `/data` is the only mount). Compose uses **host networking** because OpenCode binds loopback only; there is no port mapping — the app binds `$PORT` (from `BOARD_PORT`, default 8787) directly on the host, and OpenCode auth comes from the `OPENCODE_PASSWORD` environment variable. Guarded by `tests/container_mountless.rs` and `tests/mountless_deployment.rs`. |

**Host-side landing plumbing and ticket-start branch preparation:** landing
execution/plumbing (preflight status/branch/merge-base/commits, isolated
worktree lifecycle, merge/squash/rebase-ff, conflict inspection/abort, commit,
dirty-main stash/clean, ff-only and cleanup) and ticket-start branch
preparation (`ensure_ticket_branch` / ticket-start branch checkout) are
executed as deterministic host operations through the OpenCode session shell
API: the board runs `board host-op <operation> --args-json <json>` (the host
`board` CLI from `tools/board`, installed on the host PATH) in a host OpenCode
session and parses the structured JSON envelope — no model prompt, no plugin
callback tool and no per-run callback token. The board stores/uses
host-returned path strings and fails closed with an actionable error and no
container fallback if host OpenCode or the host `board` CLI with `host-op`
support is unavailable. Landing setup/onboarding discovery and landing
guidance file reads/writes (`discover_landing`, `explicit_landing_plan_present`,
`inference_sources`, local `.opencode/landing.md`) go through the host OpenCode
V2 **file API** (`GET /api/fs/read/{path}?location[directory]=...`,
`POST /api/experimental/fs/write?location[directory]=...&path=...`) with the
host bridge (`board host-op` `fs_read_text` / `fs_write_text`) as fallback —
never container-side `std::fs` or project-mount access. Landing preview is
computed lazily only by `GET /api/cards/{id}/landing-preview` using a dedicated
short-lived bounded host session (never the implementer session); card/list
JSON carries an additive null `landing_preview` and never computes the preview
inline.

### Card lifecycle (the core flow)

List kinds, in display order (`CANONICAL_LIST_KINDS` in `src/lib.rs`):
`backlog → ready → in_progress → review → done`, plus `blocked`.

1. **Backlog → Ready** (human, drag or `board move`).
2. **Dispatch** (coordinator tick): pick an agent (the card's pinned agent,
   else the project's configured `ticket_start.default_agent`, which
   defaults to the built-in `build` agent rather than an arbitrary custom
   agent; enabled custom candidates exclude `mode: subagent` agents, and a
   missing/disabled/subagent-only configured default falls back to built-in
   `build`), then
   `POST /api/worktree` (deterministic attempt name `task-<cardid8>-a<N>`,
   after deterministically detaching/removing stale card worktrees — including
   auto-suffixed `-aN-2` dirs — and preserving/describing dirty prior-attempt
   work so `board/<cardid8>` is checked out in at most one worktree),
   `POST /api/session`,
   `POST /api/session/{id}/agent` (+ `/model` for custom agents), and
   `POST /api/session/{id}/prompt` with the card text, board-CLI instructions
   and a fresh API token, plus checklist/landing/comment prompt sections when
   relevant. Agent definition files (`.opencode/agents/<slug>.md` in the
   project) are copied into the new worktree. Per-project ticket-start
   settings (`projects.settings_json`, edited via
   `GET/PUT/PATCH /api/projects/{id}/settings`, the project settings UI or
   the coordinator `update_project_settings` action) control worktree
   preparation (`opencode`/default vs `none`), whether dispatch creates/
   checks out a configured ticket branch template, whether the dispatch
   prompt asks the agent to commit/leave clean, whether reconcile
   auto-finalizes detached/dirty work, and the per-project default agent
   (`ticket_start.default_agent`, a slug or agent id, default built-in
   `build`, validated as an existing enabled project agent or `build`).
   Newly created cards without an explicit agent (API, create-from-session,
   coordinator `create_card`) adopt that default as their pinned agent;
   an explicit pinned agent or explicit null overrides it. Defaults are
   permissive and workflow-agnostic: OpenCode's detached worktree stays
   untouched, no branch/commit prompt is emitted, no git mutations happen,
   and unpinned dispatch resolves to the configured default agent
   (built-in `build` unless overridden). The Project settings UI edits
   `default_agent` (`build (built-in default)` plus project agents), and the
   new-card drawer preselects and clearly displays the project default pinned
   agent (default built-in `build`). Per-project `ticket_start.max_in_progress`
   (default unset/null = unlimited; positive integer >= 1) caps active
   tickets project-wide across all agents: while N cards are `in_progress`
   or `ready` with a session (pending acceptance), dispatch leaves further
   Ready cards queued without a session; N=1 is strictly serial. The cap is
   checked per Ready card before agent selection, applies per project
   independently, and leaves per-agent `max_concurrent` behavior intact.
   Per-agent `max_concurrent` comes from each `.opencode/agents/<slug>.md`
   frontmatter: absent defaults to 3, a positive integer is that agent's
   cap, and `unlimited` / `0` / `null` means no per-agent cap (stored as 0
   in `agents.max_concurrent`, exposed by the API as integer `max_concurrent`
   plus additive `max_concurrent_unlimited: true`); negative/fractional/
   non-numeric values are rejected as an agent-file error. The catalog-first
   agent sync (`mirror_project_local_agents`) also reads `max_concurrent` from
   the matching agent file when host access is allowed (explicit sync/startup
   and Local mode), because the OpenCode catalog does not expose it. Truly
   unlimited In Progress therefore needs both
   `ticket_start.max_in_progress: null` and `max_concurrent: unlimited` in
   the agent file (e.g. `.opencode/agents/tdd-mistral-orchestrator.md`).
3. **Reconcile** (each tick): a session seen active in this In Progress
   residency and now gone finishes the card → **Review** — but only after
   stage-0 liveness, corroborated against live session state: no
   descendant session (session-list `parentID` chain / task-part metadata
   links, OPENCO-69's enumeration) is still in the active set, and no
   still-running tool part is corroborated — an async subagent part stays
   `running` in the transcript forever after its child completes
   (OPENCO-70), so it blocks only while its linked child is still active,
   while a synchronous tool part with no child link always blocks.
   Reconcile **never blocks Review on git state** (no detached-HEAD,
   dirty-worktree or zero-commit gate): ending a session with output
   reaches Review under the legacy output-based behavior, while landing
   preflight remains the place that verifies clean/branch/commits-ahead
   requirements and surfaces failures there. If the project's
   ticket-start settings opt in to `auto_finalize: "commit"`, reconcile
   first performs deterministic best-effort recovery on the board's own
   ticket worktree — reattach detached HEAD to the configured branch
   template and commit remaining dirty work with a card comment naming
   the auto-commit and session id — then finishes to Review. Projects
   with default settings get no automatic git mutations. A transcript
   with no assistant output still moves the card to **Blocked** with
   `last_error` (including when the transcript fetch yields no output);
   non-git projects with no worktree keep the output-based Review.
   `session_seen_active` resets whenever a card enters or leaves In
   Progress, so a manually moved-back card is not instantly reconciled
   before its session is seen active again — but descendant activity
   counts toward seen-active, and a never-seen parent still finishes via
   a backstop when every known descendant is idle, the transcript has
   output, and real git evidence passes. Child liveness
   (`cards.live_child_sessions`) follows the same residency: it is
   corroborated against the live session list each tick (also while the
   parent is active), cleared whenever the card leaves In Progress, and
   only surfaced for In Progress cards. A card
   with a pending `question` tool call/form →
   **Blocked** with the question in `last_error` (the session is paused, not
   dead; answering from the UI's Agent questions inbox returns it to
   In Progress). Dispatch errors → **Blocked** with `Retry` back to Ready.
4. **Review is a human gate.** Nothing merges or completes automatically:
   **Approve** runs the landing job (§1) and lands in Done on success;
   **Request changes** sends feedback as a new prompt to the same session and
   returns the card to In Progress; **Interrupt** stops the session and
   returns the card to Ready.
5. **Live updates:** mutations call `publish_board_changed`, which broadcasts
   a `board_changed` JSON message on the `/api/ws` WebSocket; the UI refetches.

### Card links

Cards can be linked to other cards in the same project with an arbitrary
non-empty **relation label** (for example `ABC-123 blocks ABC-345` or
`ABC-345 superseded-by ABC-123`). Links persist in the `card_links` table
(migration `0034`): `UNIQUE(source_card_id, target_card_id, relation)` rejects
exact duplicates, foreign keys cascade, self-links and cross-project targets
are rejected, and a link whose other card row is missing is still returned
with `missing: true` and null linked-card fields. Card JSON
(`GET /api/cards/{id}`, create/update) and board JSON carry an additive
`links` array from the path card's perspective: `direction`
(`outgoing`/`incoming`), the other card's `card_id`, `ticket_key`, `title`,
`list_kind`/`status`, `list_name` and `missing`, plus the raw link fields
(`id`, `project_id`, `source_card_id`, `target_card_id`, `relation`,
`created_by`, `created_at`). Routes: `GET /api/cards/{id}/links` (list),
`POST /api/cards/{id}/links` (`{relation, target}`, target is a card id or
case-insensitive ticket key; duplicates `409`) and
`DELETE /api/cards/{id}/links/{link_id}` (unlink from either involved
card). The `board` CLI exposes `board links <card-id>`,
`board link <card-id> <target> --relation <relation>` and
`board unlink <card-id> <link-id>`; the plugin exposes `board_list_links`,
`board_create_link` and `board_delete_link` (unlink removes only the link,
never a card). Coordinator snapshot cards include a compact `links` array
(linked-card context including Done and missing targets), dispatch prompts
append a `Card links:` section when the card has links, and coordinator
board-actions `link_cards` (`card_id`/`source` + `target` + `relation`) and
`unlink_cards` (`card_id` + `link_id`) create/remove links. The drawer links
section (`#drawer-links`) adds/removes links and shows each linked-card
status and clickable linked card; board cards with links show a
`card-links-badge` links badge.

### Deployment invariants (do not break these)

- **Host networking** (`network_mode: host`) is required so the container can
  reach the loopback-bound OpenCode service at `127.0.0.1`. The board binds
  on all interfaces on `$PORT` — LAN-only, plain HTTP (see `README.md`
  "Security notes").
- **Mountless control plane:** the board container has no host project,
  worktree or credential mounts — only the `board-data` volume at `/data`.
  Host git, filesystem, project-probe and agent-file access goes through the
  host bridge (`src/host_bridge.rs` → the host `board host-op` CLI via the
  OpenCode session shell API) when `BOARD_HOST_BRIDGE=opencode` (production
  default); the host `board` CLI with `host-op` support (`tools/board`) must
  be on the host PATH. The container never interprets, canonicalizes or accesses project
  paths: they are opaque host-local handles from OpenCode or the host probe,
  which keeps per-node path mapping (OPENCO-16) possible. There is no
  board-side project-root allowlist: sync imports every project OpenCode
  reports and manual creation accepts any absolute host path.
- **OpenCode credentials** are supplied via `OPENCODE_PASSWORD` (compose) or
  `OPENCODE_PASSWORD_FILE` (development); the board authenticates to OpenCode
  with HTTP Basic auth. No credential file is mounted into the container.
  Rotate the password on the host and recreate the container with the new
  `OPENCODE_PASSWORD` value.
- `static/` and `migrations/` are **embedded at compile time**, which is why
  the `Dockerfile` copies them before `cargo build`. A change to either is
  invisible until the binary is rebuilt.

### Repository map

| Path | What it is |
| --- | --- |
| `src/lib.rs` | The entire backend (see Components). Start here; search it before adding anything. |
| `src/main.rs` | Binary entry point: env → `Config` → `build_app` → serve. |
| `static/` | Embedded frontend (`index.html`, `app.js`, `style.css`). |
| `migrations/` | Numbered SQLite migrations, applied on startup. |
| `tests/` | Integration tests (one file per area, e.g. `board.rs`, `coordinator.rs`, `landing.rs`). |
| `tools/board` | Python `board` CLI for agents. |
| `Dockerfile`, `docker-compose.yml` | Container build and deployment. |
| `Makefile` | Thin wrappers around the documented cargo/Docker commands (`make help` lists targets) for agents/devs; no installable-package packaging (the board runs via cargo/Docker). Guarded by `tests/makefile.rs`. |
| `README.md` | Operator/user docs: quickstart, configuration, coordinator/agent/CLI details, troubleshooting. |

## 2. Backend notes (`src/lib.rs`)

- `build_app(Config)` opens the SQLite pool, runs migrations, builds
  `AppState`, optionally spawns the coordinator loop, and returns the Axum
  `Router`. **All routes are registered there** — grep that function for the
  route table. Several routes have legacy aliases (e.g. multiple
  `…/generate…` paths, `/api/board` ≡ `/api/board/all` ≡ …): preserve them,
  tests and the UI depend on them.
- `Config::for_test(database_url)` gives tests a coordinator-disabled app
  with `landing_test_command = "true"`; integration tests use it with a fresh
  temp SQLite file per test.
- Auth is an Axum extractor, `AuthUser` (`FromRequestParts`), with two modes:
  (a) `Authorization: Bearer <api-token>` for the `board` CLI — SHA-256-hashed
  lookup in `api_tokens`, hard-scoped to one project, restricted to an
  explicit route allowlist (`api_token_route_allowed`), 24 h TTL, revoked on
  Done/Blocked/interrupt; non-manual follow-ups reuse a still-valid token and
  re-mint only if it expired/was revoked or attachments need a
  `board download` command (manual session-chat prompts are sent verbatim
  with no board context and do not rotate it); (b) session-cookie
  auth for humans — hashed token in the `sessions` table, `HttpOnly;
  SameSite=Lax` cookie, passwords hashed with Argon2.
- Data helpers follow a per-area layout (checklists, comments, agents,
  permissions, questions, coordinator chat, landing, card links). JSON
  responses are built with `serde_json::json!` and row→JSON mappers
  (`card_json`, `agent_json`, …); keep new fields additive and always present
  (tests assert complete shapes, e.g. landing fields and `links` on every
  card). Card links are handled by `card_links_json` (perspective-flipped
  `outgoing`/`incoming` with linked-card status), the
  `/api/cards/{id}/links` routes and `card_links_prompt_section`; coordinator
  board-actions `link_cards`/`unlink_cards` operate on the same table with the
  same validation rules.
- Chat message actions (fork/revert from a message) are human-only routes
  (`POST …/coordinator-chat/sessions/{id}/fork|revert`,
  `POST /api/cards/{id}/session-fork|session-revert`) outside the CLI token
  allowlist. They proxy the upstream session API and answer `501` with an
  explanation when upstream lacks the capability — never a faked success.
  `tests/message_actions.rs` covers the API contract and
  `tests/message_actions_ui.rs` the frontend wiring.
- Page refresh is kept cheap (regression coverage: `tests/refresh_performance.rs`):
  `project_json` serializes stored SQLite metadata only (workflow/landing
  file discovery is deferred to `/api/projects/{id}/settings` and
  `/workflow-setup`, which run a single shared discovery pass), pending
  question/permission inbox listings probe only non-Done card sessions (and
  the permission per-session fallback only when a location-scoped fetch
  fails), and the frontend startup path requests `/api/projects` once,
  reuses stored settings for initial selection, parallelizes independent
  loaders, and shares the provider/model request with coordinator-chat
  settings.

## 3. Frontend notes (`static/`)

Vanilla JS, no build step. `app.js` is a single file (~3.7k lines) with small
helpers (`fetchJson`, `escapeHtml`, …) — **escape all user/agent text before
injecting it into the DOM**; live updates arrive over `/api/ws` and trigger
refetches rather than fine-grained DOM patching. A JS syntax error kills the
whole UI while the backend still serves fine, so `tests/js_syntax.rs`
(`node --check`, falling back to `gjs`) guards parseability — run it after
any `app.js` edit.

Chat has one frontend shell: `#chat-shell-template` in `index.html` is cloned
by `mountChatShell()` for both the coordinator chat and card sessions. Both
surfaces live in the always-visible top `#chat-frame` as tabs (`#chat-tabs`,
`role="tablist"`): the coordinator chat is a non-closable tab and every opened
card/session chat is its own closable tab (opened from a card's **Chat**
button or the drawer's **Jump into session**). Each session tab keeps its own
transcript, draft, attachments, scroll position and child-session navigation,
so switching tabs preserves state. Both surfaces share the same
transcript renderer (`renderChatMessages` / `renderChatMessageElement`) and
composer behaviour (Enter/Shift+Enter, attachments, Stop, inline errors,
near-bottom scrolling). Both composers also share a TUI-style shell mode: a
leading `!` toggles shell mode (visible Shell label/hint/styling, slash/`@`
menus and prompt history disabled, Escape/deleting `!` returns to chat,
disabled in read-only child/reviewer views, per-tab isolation) and Enter calls
the human-only `POST /api/cards/{id}/session-shell` or
`POST /api/projects/{id}/coordinator-chat/shell` route (host OpenCode V2
session shell API, `{command}` body only, never container `sh -c`); see
`tests/chat_shell_mode.rs` and `tests/chat_shell_mode_ui.rs`. The session mount
rewrites the template ids via an id map; keep the legacy coordinator ids in
the template so existing tests/CSS keep working. Agent/model/variant controls
live in the compact shell header. `tests/chat_parity_shell.rs` pins this
shared-shell contract and `tests/chat_tabs_layout.rs` the tab frame.

Chat also mirrors the OpenCode terminal UI: `#chat-frame` carries
`chat-terminal`, and `static/style.css` adds terminal role glyphs, tool
status icons, code-block chrome, slash-menu styling, inline command output
and caret/working animations. The composer shares one slash-command palette
(`/`) across the coordinator and every session tab: pure `chatSlash*` helpers
in `app.js` (filter/rank, token parsing, exact-Enter execution, canonical
resolution, per-surface target routing) drive filtering, Tab completion,
Arrow/Home/End/PageUp/PageDown navigation and Escape, while an exact command
executes on Enter. Commands run against the active tab's card
(`activeSessionChatCardId`) or the coordinator project, `/help` and errors
render inline in the live `#coordinator-chat-command-output` /
`#session-chat-command-output` elements instead of as a chat turn, unknown
commands are explained without POSTing and keep the draft, and switching tabs
clears the shared menu/output. `tests/chat_terminal_ui_parity.rs` pins these
terminal-parity hooks and the pure slash contract.

## 4. Data model & migrations

Tables: `users`, `sessions`, `projects`, `lists`, `cards`, `agents`,
`card_comments`, `card_links` (migration `0034`: directed card-to-card links
in one project with an arbitrary non-empty `relation` label; exact duplicates
rejected by `UNIQUE(source_card_id, target_card_id, relation)`; foreign keys
cascade), `coordinator_sessions` (per-project coordinator settings +
legacy pointer to the active upstream session), `coordinator_chat_sessions`
(multiple coordinator chat sessions per project, one active; `archived_at`
soft-archives instead of deleting; `chat_messages` rows carry
`coordinator_session_id`), `chat_messages`, `api_tokens`
(plus later `ALTER TABLE`s adding card columns such as `session_id`,
`worktree_dir`, permission/landing/source-session fields).

- Add schema changes as a **new** numbered migration
  (`migrations/0015_…sql`); never edit or renumber an already-applied one —
  deployed databases have run them. Migrations run automatically at startup.

## 5. Configuration (environment variables)

Parsed in `src/main.rs` into `Config` (plus `RUST_LOG` for `tracing`):

| Variable | Default | Purpose |
| --- | --- | --- |
| `DATABASE_URL` | `sqlite:/data/board.db?mode=rwc` | SQLite database (WAL). |
| `PORT` | `8787` | Listen port (compose: `PORT=${BOARD_PORT:-8787}`). |
| `OPENCODE_URL` | `http://127.0.0.1:49374` | Host OpenCode service URL (host networking; port is dynamic per `opencode service status`). |
| `OPENCODE_PASSWORD_FILE` / `OPENCODE_PASSWORD` | — (file wins) | OpenCode Basic-auth password: JSON `{"password": …}` file or raw/env value (`parse_opencode_password`). |
| `BOARD_URL` / `BOARD_PUBLIC_URL` | `http://127.0.0.1:$PORT` | URL advertised to dispatched agents for the `board` CLI. |
| `COOKIE_SECURE` | `false` | Sets the `Secure` flag on the session cookie. |
| `COORDINATOR_ENABLED` / `COORDINATOR_INTERVAL_SECS` | `true` / `30` | Background coordinator loop. |
| `ACCEPTANCE_TIMEOUT_SECS` / `CHAT_REPLY_TIMEOUT_SECS` | `900` / `60` | Coordinator acceptance probe / coordinator-chat reply capture *idle* timeout (resets on upstream progress — new steps/tool completions/streamed parts — with an overall cap of 10×; `capture_timeout` only when no progress arrives within the window or the cap is hit). |
| `BOARD_HOST_BRIDGE` | `opencode` | Host access mode: `opencode` (production default) executes fixed deterministic host operations through the OpenCode session shell API as `board host-op <operation> --args-json <json>` (the host `board` CLI with `host-op` support, `tools/board`, must be on the host PATH); no model prompt or callback token is used. `local` runs git in-process for development. `Config::for_test` always uses `HostBridgeMode::Local` so the existing suite runs against real temp directories. |
| `LANDING_TEST_COMMAND` | `cargo test` | Fallback landing test gate only (dispatched through the host OpenCode session shell API `POST /api/session/{id}/shell` in the isolated landing worktree; requires a V2 OpenCode version with session shell support), used when the discovered landing plan (local `.opencode/landing.md`, AGENTS.md `## Landing`, or a user choice) lists no test-command. The plan's test-command(s) take precedence; per-project landing settings live in board storage (§11). Timeouts are configurable via `PRE_WORKTREE_COMMAND_TIMEOUT_SECS`, `PRE_LANDING_COMMAND_TIMEOUT_SECS`, `POST_LANDING_COMMAND_TIMEOUT_SECS`, `CUSTOM_LANDING_COMMAND_TIMEOUT_SECS`, `LANDING_TEST_COMMAND_TIMEOUT_SECS`. |

## 6. Commands

```sh
cargo test                        # full suite (unit + integration) — the gate
cargo test --test landing         # one integration-test file
cargo test --test board filters   # filter tests within a file
DATABASE_URL='sqlite:board.db?mode=rwc' \
OPENCODE_URL='http://127.0.0.1:49374' \
cargo run                         # local run (override the docker defaults)
docker compose up --build -d      # containerised run (see README.md)
```

`make` mirrors the same commands (`make test`, `make run`, `make build`,
`make up`/`down`/`logs`/`ps`, `make lint`, `make clean` — run
`make help`). For the unfiltered suite `make test` builds with
`cargo test --no-run` and then runs the same Cargo-discovered test
binaries concurrently through `tools/parallel-test` (`PARALLEL_TEST_JOBS`,
default 12), because Cargo executes the 150+ independent integration-test
binaries one at a time. Each binary keeps its own process and Cargo env, so
no test, assertion or isolation is lost; with `ARGS` set, `make test`
delegates to plain `cargo test`. Landing still gates on plain `cargo test`
(`LANDING_TEST_COMMAND`), so the Makefile must never be required to run
the tests.

## 7. Development workflow: follow TDD (mandatory)

**Every behaviour change in this repo is done test-first (TDD).** Do not
write production code for a feature or bugfix before a failing test proves
the current behaviour is wrong/missing. The cycle is Red → Green → Refactor:

1. **RED — write the failing test first.** Add a test that describes the
   desired behaviour and run it to confirm it fails *for the expected
   reason* (assertion failure showing the missing behaviour — not a typo or
   harness bug):

   ```sh
   cargo test --test <area> <test_name>   # must FAIL before the fix
   ```

   Put the test in the existing integration file for the area under
   `tests/` (`board.rs`, `coordinator.rs`, `landing.rs`, `agents.rs`,
   `checklist.rs`, …) or a new `tests/<area>.rs` for a new area. Follow the
   established harness pattern (copy the nearest file):
   - in-process Axum app via `Config::for_test(<temp sqlite>)` + `build_app`,
     driven with `tower::ServiceExt::oneshot` — no real network, no real
     OpenCode;
   - a **fake OpenCode server** (small Axum router on loopback returning
     *real* upstream JSON shapes, asserting the Basic-auth header) when the
     code under test proxies OpenCode — see `tests/opencode_proxy.rs`,
     `tests/landing.rs`;
   - real temp git repositories via `std::process::Command` for
     worktree/landing behaviour;
   - bootstrap a user through the real auth endpoints wherever auth matters.
   Tests must be independent (fresh temp DB/dir per test) and must not depend
   on test order or on external services.

2. **GREEN — make it pass with the minimum change.** Implement the smallest
   production change that turns the new test (and only it) green. Re-run the
   targeted test, then the surrounding test file:

   ```sh
   cargo test --test <area>
   ```

3. **REFACTOR — clean up with tests green.** Only now rename/restructure/
   deduplicate. If anything breaks, undo the refactor step, not the test.

4. **Verify the whole suite** before considering the work done:

   ```sh
   cargo test
   ```

   A change is not finished while any test is red. Never weaken, delete, or
   `#[ignore]` a failing test to make the suite pass — if a test itself is
   wrong, say so explicitly and update it together with the behaviour it
   guards.

Edge cases:

- **Docs-only changes** (like this file): TDD still applies — write the
  guard test first (see `tests/agents_md.rs`, which asserts this file exists
  and covers the architecture + this TDD section), watch it fail, then write
  the docs. If a prose tweak genuinely has no testable assertion, keep it
  minimal and say so in your summary.
- **Frontend-only changes:** there may be no Rust-side behaviour to test;
  still run `cargo test --test js_syntax` (and the relevant UI test file,
  e.g. `ui_theme.rs`, `comments_ui.rs`) and exercise the change in the UI
  when you can.
- **Bugfixes** start with a RED test that reproduces the bug; include the
  regression case even after the fix is obvious.
- Tick off Markdown checklist items in your card description as you complete
  them, and keep the test you wrote as part of the deliverable.

## 8. Security invariants (do not regress)

- Passwords: Argon2 hashes. Session and API tokens: only SHA-256 hashes are
  stored; plaintext tokens exist only in the dispatch prompt to their own
  session.
- API (`board` CLI) tokens are project-scoped (cross-project = `403`),
  route-allowlisted (`api_token_route_allowed` — card/board/comment/agent-list
  routes plus card links `GET`/`POST /api/cards/{id}/links` and
  `DELETE /api/cards/{id}/links/{link_id}`; card-link unlink is the only
  allowed delete route, there is no other delete and no agent mutation at
  all), and expire after 24 h
  (`API_TOKEN_TTL_SECS`). AI reviewer sessions get a separate short-lived
  review-scoped token (`api_tokens.token_kind='review'` +
  `review_round`) accepted only by `POST /api/cards/{id}/review-verdict`
  for its own card/round/session; it expires with the review timeout /
  overall cap and is revoked with the review, and never grants
  card-edit, comment, landing or human-only access. Only the SHA-256 hash
  is stored; plaintext appears only in the reviewer prompt.
- Project sync/creation treats host paths as opaque handles: manual creation
  requires an absolute path normalized **lexically** (folding
  `.`/`..`/trailing slashes without resolving symlinks or touching the
  container filesystem) and treats OpenCode's canonical project metadata as
  authoritative for sync, because the container cannot resolve host paths;
  there is no board-side project-root allowlist (the host bridge executes
  only fixed absolute-path operations and OpenCode owns host permissions);
  agent slugs are validated and unique per project,
  and agent definitions live **only** in
  `<project>/.opencode/agents/<slug>.md` files (single source of truth;
  there is no `agents.source`/`permission_preset` duality since migration
  `0024` — existing board-sourced rows re-ingest from the file they were
  rendered to, files always win, never clobbered). The board keeps only a
  read-model cache (`agents` rows keyed by slug/file, stable DB id while
  the file exists) synced on agents-list load, via
  `POST /api/projects/{id}/agents/sync` (the one token-allowed agent
  write, and it writes no files), and before coordinator dispatch
  picks an agent. Deletions surface as `orphaned:true` rows kept;
  malformed files are reported in `agent_files` without breaking the
  list. No board code path writes an agent file: the former
  create/patch/clone/delete/import endpoints, the coordinator-chat
  `create_agent` action, and `board agent create` are removed/`410`
  stubs, and the Agents tab is a read-only directory. Permissions live
  in file frontmatter.
- The board is LAN-only plain HTTP by default; do not add unauthenticated
  endpoints. First-user bootstrap is first-come-first-served until an admin
  exists.

## 9. Working conventions & pitfalls

- `src/lib.rs` is one large module: **search for an existing helper before
  writing a new one** (OpenCode access, checklist parsing, comment posting,
  prompt sections, token minting/revoking already exist).
- Real OpenCode payload shapes vary across endpoints: parsers in `src/lib.rs`
  are deliberately tolerant — match that style and test against real shapes
  (`tests/real_api_shapes.rs`, `tests/chat_real_shapes.rs`).
- Preserve route aliases and additive-only JSON fields — the embedded UI, the
  `board` CLI, and tests all consume them.
- `static/` and `migrations/` are embedded in the binary: verify with a
  rebuild/`cargo test`, not by reading the files alone.
- Agents managing a card via the `board` CLI must **comment their outcome
  before** moving the card to Done/Blocked — the card's token is revoked on
  arrival there.

## 10. Definition of done

- [ ] A failing test was written first (RED), then the minimal fix (GREEN),
      then any refactor kept the suite green.
- [ ] `cargo test` passes in full.
- [ ] No route aliases, JSON fields, or security invariants (§8) were removed.
- [ ] Docs (`README.md` and/or this file) updated if behaviour, config, or
      architecture changed.
- [ ] Landing follows §11: this file's `## Landing` section below is present
      and unambiguous, so board approval lands the way it describes.

## 11. Landing (board approval follows AGENTS.md)

On **Approve**, the board's landing job (`run_landing`, serialized by
`landing_lock` — queued cards land one at a time, in approval order) first
resolves per-project landing settings stored in `projects.settings_json`
(canonical board storage: `GET/PUT/PATCH /api/projects/{id}/settings`, the
project settings UI or the coordinator `update_project_settings` action;
stored outside ticket worktrees so a ticket cannot rewrite its own gate).
When no landing plan is saved in settings, it discovers the procedure in
this precedence order, so two projects land differently because their
board settings and local/project files differ: (1) the **local**
`.opencode/landing.md` in the target project's **main checkout** — local
board-workflow state in the same structured keys below, never read from or
written to a ticket worktree, and not committed as part of a landed branch
(consider gitignoring it); (2) a structured `## Landing` section in the
project's `AGENTS.md` (this section is the canonical example other projects
copy; main checkout authoritative, ticket-worktree copy only a fallback
when main has none); (3) a plan **inferred** from the whole project
guidance (the authoritative AGENTS.md, plus main-checkout
`docs/releasing.md` / `.opencode/memory.md` when present) when exactly one
strategy and a test gate are discernible; (4) **ask the user** — the card
stays in Review with `landing_status="needs-input"` and a comment naming
the conflict/evidence and the options. The board executes only structured
plans or explicitly logged inferences — prose elsewhere stays prose for
agents/humans — and logs every step, command and result in the card's
outcome comment, with no silent deviation:

Landing guidance is read and written through the host OpenCode V2 **file
API** — `GET /api/fs/read/{path}?location[directory]=...` for main-checkout
`AGENTS.md` discovery (ticket-worktree `AGENTS.md` only as a fallback when
main has none), local `.opencode/landing.md` reads and the main-only
inference supplements (`docs/releasing.md`, `.opencode/memory.md`), and
`POST /api/experimental/fs/write?location[directory]=...&path=...` for
persisting inferred or user-chosen plans and landing choices (with the host
bridge `board host-op` `fs_read_text`/`fs_write_text` as fallback) — never
container-side `std::fs`. The host OpenCode V2 service exposes these
file API routes for landing discovery, preview and persistence; landing
guidance does not require a project-directory mount in the board container.
`projects.settings_json` landing settings remain canonical and take
precedence; on first approval, a legacy main-checkout
`.opencode/landing.md` is imported one-time into `projects.settings_json`
landing settings while that run still executes the discovered local plan.

- strategy: merge
- test-command: cargo test
- conflict-policy: additive changes (for example CSS additions on both sides) resolve as a union, keeping both sides' additions when safe; anything else is resolved manually on the ticket branch, never by guessing

Per-project main-checkout git mutations are serialized by a per-project
main-checkout lock shared between dispatch and landing: dispatch runs
`ticket_start.pre_worktree_command` under it, and landing runs
`landing.pre_landing_command`, the custom/pr-only landing command,
dirty-main handling, the final main HEAD re-check + fast-forward and
`landing.post_landing_command` under it, so concurrent dispatches never
race `git pull`/`FETCH_HEAD` or mutate main while a landing is operating on
the same main checkout. Read-only probes stay unlocked, and card worktrees,
merge/test-gate phases and agent sessions still run in parallel. Lock
guards are RAII and release on success, error, timeout and cancellation.
Lock order: the global `landing_lock` is always acquired before the
per-project main-checkout lock (never the reverse), and dispatch
(`pre_worktree_command`) acquires only the per-project main-checkout lock
and never `landing_lock`, so the two cannot deadlock; the per-project lock
is never acquired re-entrantly (the custom/pr-only command and the
fast-forward critical section release it before the post-landing hook,
which takes it itself).

Per-project review workflow settings live in the same
`projects.settings_json` `review` section (partial patch / null reset, API
+ project settings UI + coordinator `update_project_settings` or
`update_review_settings`): `mode` `human` (default, unchanged human gate) /
`ai` / `hybrid`, `reviewer_agent` (+ optional provider/model/variant),
optional prompt template, `context` (`transcript` reads title/description,
card transcript summary, diff/changed files and test context; `fresh`),
`on_request_changes` (`auto` sends feedback via the existing
feedback-to-session path and returns to In Progress up to `max_rounds`,
then leaves for human; `human` leaves for human), and `auto_approve`
(`ai` mode only: `true` starts the normal serialized landing job on AI
approve, `false`/hybrid leaves the card in Review for final human
approval). Reviewer sessions receive a short-lived **review-scoped** token
bound to their card/review round/session and submit the structured verdict
via the `board_review_verdict` plugin tool or `board review-verdict` CLI
(`POST /api/cards/{id}/review-verdict`); the streamed `REVIEW_VERDICT`
text/JSON fallback is retained, and a terminal result with no verdict is
an actionable failure naming the tool. Reviewer failure/timeout/no-verdict
leaves the card in Review with `needs_human`. Starting or failing a landing
supersedes an in-flight review: its stale `reviewing` marker (status,
verdict, owner, lease) is cleared without replaying that generation's
verdict, and `quick_view` stops reporting the reviewer running even while
its lease is still valid. Reviewer reconciliation corroborates a
permanently `running` async subagent (`task`) tool part against the active
session set (OPENCO-70): an idle child does not keep the marker alive, a
synchronous unlinked running tool still blocks, and a failed active-set
fetch is fail-safe (keeps waiting). Human
Approve/Request changes/Interrupt always remain possible, and card-scoped
tokens/reviewer review-scoped tokens never gain human-only
approve/landing-choice, card-edit, landing or merge access.

Per-project landing settings stored in the board (`projects.settings_json`,
edited via `GET/PUT/PATCH /api/projects/{id}/settings`, the project settings
UI, or the coordinator `update_project_settings` action) take precedence
over the files above and are never editable from a ticket worktree. They
hold the structured `strategy`, `test_commands`, `conflict_policy` and
optional `require_clean_worktree` / `require_commits_ahead` booleans
(default true, matching landing preflight), plus an optional freeform
`pre_landing_command` (default empty = nothing runs): when a card is
approved and the landing job runs, it is dispatched in the main checkout
to the implementer's existing card session when it still exists and is
usable (otherwise a short-lived host OpenCode session) after plan discovery
and before landing preflight/merge (so
`git pull --ff-only` updates the base main HEAD), for every executing
strategy including `mark-done-only`; no-worktree approvals never start
the landing job and skip it. Its command/outcome and a truncated output
tail are logged as a `pre-landing-command` landing step; a non-zero
exit or the 120s timeout aborts landing before any merge
(`landing_status="failed"`, card stays in Review, safely retryable).
It is trusted local content like the landing test commands, stored in
board settings only, and card-scoped tokens cannot edit it. Three further
optional landing settings live alongside it: `post_landing_command`
(freeform hook dispatched to a host OpenCode session in main after a
successful landing with its output tail logged; uses the same routing as
approval — prefers the implementer card session if still usable, otherwise
a short-lived host session — never a permanent dedicated post session;
receives `BOARD_LANDING_COMMIT` and `BOARD_LANDING_STRATEGY` in addition to
the other `BOARD_*` env vars and runs with host `gh`/SSH credentials because
the board container image does not install `gh` and has no host SSH
credentials; failure/timeout is logged as a `post-landing-command` step but
never rolls back or fails an already-completed landing),
`test_working_directory` (`""`/`landing` = isolated landing worktree
default, `main` = main checkout, or a path relative to main for running
checks outside the worktree), and `dirty_main_policy` (`block` default,
`stash` to `git stash push -u` only overlapping dirty files in main
before fast-forward, or `clean` to discard only those overlapping dirty
files; unrelated dirty files are never touched; `auto_stash_dirty_main` /
`auto_clean_dirty_main` boolean aliases are accepted). `post_landing_prompt`
(default empty = disabled) and `post_landing_session` (`existing` default,
`fresh` explicit opt-in) configure an optional host-side post-landing agent
follow-up sent **via the host OpenCode service** after a successful landing
has moved the card to Done and revoked its old card-scoped tokens. The prompt carries
the card id/title, project id, branch, landing commit, strategy and
main/worktree paths plus a fresh short-lived card-scoped board CLI token
minted after Done-time revocation (still limited to the API-token route
allowlist — no human-only approve or landing-choice access). The default
`existing` continues the card's implementation session (`cards.session_id`)
preserving context and never silently creates a fresh chat; a missing,
ended or unresumable session logs a `post-landing-agent` trouble step with
the remedy to configure `post_landing_session=fresh` while the card stays
landed/Done. `fresh` explicitly opens a new OpenCode session in the main
checkout (assigning the card's agent/model when set). Success/failure is
logged as a `post-landing-agent` landing step and failures are **non-fatal**
(never roll back an already-completed landing). `send_to_agent_on_failure`
(default `false`) keeps landing failures human-facing: by default the
failure comment is posted unsent and the card stays in Review with
`landing_status="failed"`; when set to `true` a landing job failure is
automatically delivered to the card's existing implementer session with
the same mechanics as the manual "Send to agent" path (fresh card-scoped
token, failure step/remedy prompt, comment marked sent, Review moved back
to In Progress with review state cleared), while needs-input, successful
and non-fatal post-landing outcomes are never auto-sent and a missing or
unusable session leaves the failure comment unsent in Review with an
actionable note. `custom_command` and
`pr_command` provide explicit command sequences for the `custom` and
`pr-only` strategies: they are dispatched to host OpenCode sessions in main
(300s timeout) with `BOARD_CARD_ID`, `BOARD_CARD_ID8`,
`BOARD_LANDING_BRANCH`, `BOARD_TICKET_BRANCH`, `BOARD_MAIN_DIR`,
`BOARD_TICKET_WORKTREE`, `BOARD_LANDING_COMMIT` and
`BOARD_LANDING_STRATEGY` propagated in the shell command text via
shell-safe `export` assignments (the session shell accepts no `env` field;
host `gh`/SSH credentials are available), skip the built-in merge/test
gate (reported skipped), log the output tail, move the card to Done with
`landing_commit` = ticket HEAD, and are retried on a later human Approve
after failure (external side effects should be idempotent; `pr-only`
defaults to an idempotent push + `gh pr create` when no PR exists — the
default requires `gh` on the host PATH unless overridden via `pr_command`,
and the board container image does not install `gh` nor carry host SSH
credentials, so use an explicit `pr_command`, a `custom` command, or the
host-side OpenCode agent follow-up where host `gh`/SSH credentials exist).
`GET /api/cards/{id}/landing-preview` (alias
`/landing-plan`) lazily exposes the resolved plan/expected steps/commands
read-only with no side effects using a dedicated short-lived bounded host
session (never the card's implementer session, cleaned up after); card/list
JSON's additive `landing_preview` field stays null and never computes the
preview inline. A
project with no configured plan keeps the local-file -> AGENTS.md ->
inference -> ask-the-user fallback above, and ambiguous/missing
configuration still asks (`needs-input`) rather than guessing. Separate per-project ticket-start settings
(`ticket_start`: `worktree`, `branch`, `branch_template`, `prompt`,
`auto_finalize`, `commit_message`, `pre_worktree_command`, `default_agent`,
`max_in_progress`) control dispatch/reconcile behavior; `max_in_progress`
(positive integer >= 1, or null/unset = unlimited) caps how many tickets a
project has active at once across all agents (in_progress plus ready with a
session / pending acceptance), checked per Ready card before agent selection
so N=1 is strictly serial; invalid values (0, negative, fractional,
non-numeric) are rejected with 400. Independent per-agent
`max_concurrent` (agent-file frontmatter: absent = 3, positive integer =
cap, `unlimited`/`0`/`null` = uncapped, invalid/negative = file error)
still applies on top of it — a truly unlimited In Progress setup sets both
`ticket_start.max_in_progress: null` and the agent file's
`max_concurrent: unlimited`; `pre_worktree_command` is an
optional freeform multiline string (default unset/`null`, no commands run)
stored in `projects.settings_json` and editable via the project settings
API/UI and the coordinator `update_project_settings` action; at card start
the board creates ONE new session using the card's selected implementer
agent/model, runs the command in that session in the project main checkout
through the OpenCode session shell API (`POST /api/session/{id}/shell` with
body `{id?, command}` only, `additionalProperties: false`, returning `204 No
Content` and running in the session's working directory; `BOARD_*` env vars
propagated in the command text; never with `sh -c` in the board container),
then on success creates the ticket worktree, moves/repoints the same session
to the worktree and sends the implementer prompt to it (storing its id as
`card.session_id`; no second implementer session). The structured result is
polled from the session shell message (`shellID`, `status`, `exit`, merged
output) and/or `GET /api/shell/{id}` + `/api/shell/{id}/output`, bounded by
the configured timeout (up to 1800s for long-running landing tests) via a
dedicated client. On a non-zero, timeout, missing-shell-API or other non-2xx
shell API failure the session is cleaned up, no worktree or implementer
prompt is created, and the card is Blocked retryably without counting an
attempt. OpenCode v2.4.5's session shell API executes the command directly
and does not enforce agent-file permission entries, so no extra agent
configuration is needed; any non-2xx response fails closed with an actionable
error naming the command and HTTP status (never bypassed via subagents, Code
Mode, plugin host shell, or container `sh -c`). The host OpenCode version
must expose the V2 session shell API or workflow commands fail closed with an
actionable shell API/version error;
`ticket_start.default_agent` (also accepted as the flat `default_agent`
alias) names the slug or id of the agent applied to newly created cards
without an explicit agent and preferred at dispatch for unpinned cards;
unset/null/empty resolves to the built-in `build` agent, which is always
valid, while any other value must be an existing enabled agent in the
project (unknown or disabled agents are rejected). The defaults
(`worktree: opencode`, `branch: none`, `prompt: none`,
`auto_finalize: none`, `default_agent: build`) are permissive and perform
no forced branch/commit workflow or automatic git mutations. Other
projects need not configure either section. A third settings section,
`review` (`mode` `human` by default, or `ai`/`hybrid` with
`reviewer_agent_slug`, `reviewer_model`, `request_changes`,
`auto_approve`, `human_final_gate`), records the per-project review policy
alongside them in the same `settings_json`. First-run onboarding covers
it: the first-Ready workflow setup (`/api/projects/{id}/workflow-setup`)
includes the review choice (choosing defaults acknowledges human review;
choosing AI/hybrid configures `review`), and the first card reaching
Review surfaces a one-time human-facing review prompt (never sent to the
agent) when no review policy is configured/acknowledged. Sections are
checked independently — a landing file/AGENTS.md landing section alone
never skips ticket-start or review onboarding.

The strategy key accepts `merge` (a `--no-ff` merge commit, this
project's choice), `squash` (one squashed commit), `rebase-ff` (ticket
commits rebased onto main in the isolated worktree, tests run, then main
fast-forwards — linear history, no merge commit), `mark-done-only`
(approval alone marks the card Done; no merge and no test commands run,
with any listed commands reported as skipped), `custom` (run an explicit
`custom-command:` / `landing.custom_command` sequence in main instead of
a built-in merge) or `pr-only` (run a `pr-command:` /
`landing.pr_command` / `custom_command` sequence, defaulting to an
idempotent push + `gh pr create`; no merge). The test-command key may
be repeated; the commands are dispatched in order through the OpenCode
session shell API (`POST /api/session/{id}/shell` with only optional `id`
and required `command` in the body, `additionalProperties: false`; returns
`204 No Content`; runs in the target session's working directory) to the
implementer's existing card session when usable (otherwise a short-lived
host OpenCode session) in the isolated landing worktree (or
`landing.test_working_directory`) before the merge/squash commit is
completed (for rebase-ff, after the rebase), with a bounded timeout
(default 1800s; long-running landing tests are bounded by this per-command
timeout via a dedicated client, not the shared 15s request client) and the
same `BOARD_*` env vars propagated in the command text via shell-safe
`export` assignments. Because
the session shell takes no `cwd` field, the board creates the short-lived
session in the required working directory or moves/repoints the reused
session there; the structured result is polled from the session shell
message (`shellID`, `status` running/exited/timeout/killed, `exit`, merged
output) and/or `GET /api/shell/{id}` + `/api/shell/{id}/output` until
terminal within the timeout. Approval/landing commands
(`pre_landing_command`, test commands, `custom_command`/`pr_command`, and
`post_landing_command`) reuse the usable implementer session or fall back
to a short-lived host session if it is archived/deleted or stays busy
(including waiting on a permission/question); short-lived sessions are
created in the required working directory using the configured/default
shell-capable agent (`build`), cleaned up, never counted as card attempts,
and each landing step logs the executing host session id plus whether it was
the implementer session or a short-lived fallback (and why), the OpenCode
shell id, and the command working directory/exit status/output tail. `post_landing_command`
also reuses the implementer session after Done revokes card tokens because
it runs through the host OpenCode session shell API with the board's own
OpenCode credentials, not a card token; if approval fell back to a
short-lived session, post-landing still prefers the implementer session
when it exists/usable by then (never a permanent dedicated post session).
`pre_worktree_command` runs in the new card-start session (created with the
card's selected implementer agent/model) which on success becomes the
implementer session after being repointed to the ticket worktree, failing
closed with the session cleaned up and no worktree/implementer prompt on
error. A
plan that lists no test-command at all falls back to the board's
`LANDING_TEST_COMMAND` (logged as a step).

When neither the local file nor a structured section yields an
unambiguous plan (missing, prose-only, conflicting or unknown values),
the board tries to **infer** one from the project guidance: exactly one
positive strategy signal plus, for executing strategies, a discernible
test gate. Strategy signals require explicit phrasing — a bare or
generic `merge` verb (such as "merge to main a commit…") never counts
as a Merge signal; only explicit phrasing such as "merge commit"
does. Negated mentions do not count on either side ("never a merge
commit", and trailing negation such as "Merge commits are ignored"
in semver/releasing context). `merge --ff-only` and other
fast-forward merges map to the rebase-ff family, not Merge. A
confident inference lands and is logged on the card with
its evidence lines — what was inferred, from which source text — never
silently, and after a successful landing the serialized landing job
(server-side, not the ticket agent) writes the agreed plan through the host
file API to the main checkout's local `.opencode/landing.md` so the next
approval is deterministic. When inference is **not** confident (conflicting
strategies, no discernible test command or strategy, nothing to infer
from), approval does not guess: it posts a "needs your decision"
comment, sets `landing_status="needs-input"`, and offers the options
(merge / squash / rebase-ff / mark-done-only / cancel) in the card
drawer and via `POST /api/cards/{id}/landing-choice`. Identical
needs-input evidence for the same card/generation posts that comment
once, and landing-job outcome comments are not marked sent to the
agent — Approve starts the board landing job itself, it never
prompts the card agent or coordinator to hand-land; manual
`mark_landed` remains the single human-directed escape hatch. The
user's choice
is persisted via the host write API to the same local file (main checkout
only) and landing starts with it; `cancel` clears the pill and writes
nothing. A human
can also write or edit `.opencode/landing.md` by hand (or ask the
coordinator to) and approve again. A genuinely conflicting instruction
is always surfaced and asked, never resolved by guessing.

How landing runs, step by step (each step named in the outcome comment).
Landing execution/plumbing in these steps (preflight, isolated worktree
lifecycle, merge/squash/rebase, conflicts/abort, commit, dirty-main
stash/clean, ff-only and cleanup) and ticket-start branch preparation
(`ensure_ticket_branch`) are executed as deterministic host operations via the
OpenCode session shell API (`board host-op <operation> --args-json <json>`
from the host `board` CLI); the board uses host-returned path strings and
fails closed with an actionable error if the host OpenCode shell API or the
host `board` CLI with `host-op` support is unavailable (no container git/fs
fallback). Landing setup/onboarding discovery and guidance file reads/writes
(`discover_landing`, `explicit_landing_plan_present`, `inference_sources`,
local `.opencode/landing.md`) go through the host OpenCode V2 file API (with
the host bridge `board host-op` `fs_read_text`/`fs_write_text` as fallback),
never container-side `std::fs`. Landing preview is computed lazily
only by `GET /api/cards/{id}/landing-preview` with a dedicated short-lived
bounded host session (never the implementer session; card/list JSON's additive
`landing_preview` is null):

1. **Discover** the plan in the precedence order above (local
   `.opencode/landing.md` in main, structured AGENTS.md, inference,
   ask). The **main checkout** is authoritative throughout: the
   ticket-worktree copy of AGENTS.md is used only when main has none,
   supplements and the local file are main-only, and a ticket branch
   cannot rewrite the landing gate for its own card. Unconfident
   discovery asks (`needs-input`) instead of failing blindly.
2. **Run the pre-landing hook** (`landing.pre_landing_command`, when
   configured) through the OpenCode session shell API in the main
   checkout; a non-zero exit, timeout, missing shell API or other non-2xx
   shell API failure fails the landing before preflight (step named
   `pre-landing-command`, main not merged, safely retryable).
3. **Preflight the ticket worktree**: it must be clean (no staged or
   uncommitted changes — commit before review, per above), and the
   ticket branch must have commits ahead of its merge-base with main.
4. **Preflight main**: the main checkout must be on a branch. Unrelated
   dirty files in main never block landing; dirty *overlapping* files
   refuse the final fast-forward by default, or are handled by
   `landing.dirty_main_policy` (`stash` preserves only overlapping dirty
   files in a `board landing auto-stash ...` stash; `clean` discards only
   those overlapping dirty files), with the step named.
5. **Merge, squash or rebase** in an isolated landing worktree
   (merge/squash `--no-commit` as-is — no automatic rebase for those
   strategies; predictability comes from this isolated attempt, which
   never touches main. `rebase-ff` rebases the ticket commits detached
   onto main HEAD in the same isolated worktree.) On conflict the
   comment names the conflicted files and quotes the conflict-policy
   above.
6. **Run the test-command(s)** through the OpenCode session shell API in the
   landing worktree (or `landing.test_working_directory`); any failure or
   timeout aborts before main moves.
7. **Commit** the merge/squash in the landing worktree (rebase-ff
   needs no new commit), **fast-forward** main (after the configured
   dirty-main handling) but only if main HEAD has not moved since
   landing started, move the card to Done and revoke its old tokens, then
   run optional `post_landing_command` host-side (failure is logged, never
   rolls back) and optional `post_landing_prompt` (host-side OpenCode
   follow-up, `post_landing_session` `existing` default / `fresh` opt-in,
   logged as a non-fatal `post-landing-agent` step with a fresh
   card-scoped token restricted to the allowlist). Only after a successful inferred-plan landing does the job
   write/update the local `.opencode/landing.md` in main through the host
   write API — after the fast-forward, so the write never blocks it and is
   never committed as part of the landed branch.

Any failure leaves the card in Review with `landing_status="failed"`, a
comment naming the failing step and its remedy, and main untouched —
landing is safely retryable (fix the named precondition, approve
again). When `landing.send_to_agent_on_failure` is enabled (default
`false`, keeping failures human-facing), that same failure comment is also
delivered to the card's existing implementer session and the Review card
moves back to In Progress; a missing/unusable session keeps the comment
unsent in Review with an actionable note. Unconfident *discovery* is not a failure: it leaves the card in
Review with `landing_status="needs-input"` until the user answers (or
writes the local file and re-approves). If the work lands by hand
instead, `mark_landed` / `update_landing_status` (see §1) corrects the
pill. Security: AGENTS.md and the local landing file are already
trusted project/local content that agents follow, and workflow commands
are executed in host OpenCode sessions through the OpenCode session shell
API (`POST /api/session/{id}/shell` with body `{id?, command}` only,
`additionalProperties: false`, returning `204 No Content` and running in the
session's working directory) in the isolated landing worktree or configured
working directory — treat them as trusted code. The board container never
runs them with `sh -c`; the board calls the OpenCode API directly with its
configured auth, reconciles the session working directory, and polls the
session shell message (`shellID`, `status`, `exit`, merged output) and/or
`GET /api/shell/{id}` + `/api/shell/{id}/output` for the structured result
(shell id, exit code, timeout/killed status, output) within the configured
timeout (long-running landing tests can take up to 1800s), not free-form
assistant prose; no plugin workflow tools or per-run callbacks are required.
Any non-2xx shell API response fails closed naming the command and HTTP
status, and a missing shell API fails closed naming the OpenCode V2 (v2.4.5+)
version/shell API requirement. OpenCode v2.4.5's session shell API does not
enforce agent-file permission entries for workflow commands.
`BOARD_CARD_ID`, `BOARD_CARD_ID8`, `BOARD_LANDING_BRANCH`,
`BOARD_TICKET_BRANCH`, `BOARD_MAIN_DIR` and `BOARD_TICKET_WORKTREE` are
propagated in the shell command text via shell-safe `export` assignments
(the session shell accepts no `env` field); the host session inherits the
host OpenCode process environment (`$HOME`, `SSH_AUTH_SOCK`, git credentials,
`PATH`). They never bypass board auth, token scopes
(landing-choice is human-only), the serialized landing lock, or the
human Approve click that starts all of this.
