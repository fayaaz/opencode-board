# OpenCode Board

A small Kanban board (Rust / Axum / SQLite, embedded static UI) that acts as a
front-end and coordinator for a host-local
[OpenCode](https://opencode.ai) service. You create cards on the board; the
coordinator picks cards in **Ready**, creates a git worktree and an OpenCode
session for each one, assigns an agent, and sends it the task as a prompt.
When the session finishes, the card moves to **Review** and waits for a human
to approve it (→ **Done**) or request changes.

![Example board with sample cards across Backlog, Ready, In Progress, Review, Done and Blocked, showing labels, priorities, a pinned agent and a per-ticket model](docs/screenshot.png)

*An example board at desktop width, populated with sample cards (no real
projects, users or tokens). The same layout serves every project: columns
left to right, project settings in the cog modal, filters above the board.*

## Architecture

```
                                  LAN browser
                                       |
                                       v  http://<host-lan-ip>:8787
+--------------------------------------------------------------------------+
| Host                                                                     |
|                                                                          |
|  docker container: opencode-board   (mountless control plane)            |
|  +------------------------------+       +----------------------------+   |
|  | opencode-board (Axum, :8787) |       | volume board-data:/data    |   |
|  |  - embedded static UI        |------>|  board.db (SQLite + WAL)   |   |
|  |  - coordinator loop          |       +----------------------------+   |
|  |  - landing job               |                                        |
|  +---------------+--------------+                                        |
|                  | HTTP + basic auth (OPENCODE_PASSWORD env)             |
|                  v                                                        |
|        127.0.0.1:<port>  (loopback on host, via host networking)          |
|  +---------------+--------------+                                        |
|  | OpenCode service (host)    |  e.g. http://127.0.0.1:49374              |
|  |  /api/project /api/agent   |                                          |
|  |  /api/session /api/worktree|                                          |
|  +---------------+--------------+                                        |
|                  | host bridge: `board host-op` via session shell API        |
|                  v  (structured JSON, no model prompt/callback token)     |
|  host filesystem / git: project, main and worktree paths are opaque      |
|  host-local handles; the container never sees them as mounts             |
+--------------------------------------------------------------------------+
```

The board never talks to OpenCode models/providers itself — it proxies the
host OpenCode service (`OPENCODE_URL`) for project sync, agent/model/provider
lists, sessions, diffs, permission replies and the host OpenCode V2 **file
API** routes (`GET /api/fs/read/{path}?location[directory]=...` and
`POST /api/experimental/fs/write?location[directory]=...&path=...`) used for
landing guidance, and authenticates with the OpenCode service password
supplied as `OPENCODE_PASSWORD` (or a password file via
`OPENCODE_PASSWORD_FILE` for development). The host OpenCode V2 service must
expose those file API routes for landing discovery, preview and persistence;
landing guidance does not require a project-directory mount in the board
container (project paths and git worktree/landing operations work as before).

**API first.** Every host capability the OpenCode API exposes is used through
that API: projects (`/api/project`), agents (`/api/agent`, directory-scoped),
sessions, worktrees, models, diffs, messages, permissions and questions. The
host bridge (`BOARD_HOST_BRIDGE=opencode`, the production default) only
covers capabilities the API lacks: host git operations, filesystem
checks/reads/writes and agent-file reads. It executes each fixed operation by
running the host `board` CLI (`board host-op <operation> --args-json <json>`,
from `tools/board`) through the OpenCode session shell API
(`POST /api/session/{id}/shell`) in a host OpenCode session; the CLI runs the
operation shell-free (git argument arrays, strict subcommand handling and
absolute-path filesystem operations) and prints structured JSON
(`{"ok":true,"result":{...}}` / `{"ok":false,"error":"..."}`). No model
prompt or per-run callback token is involved. A missing/outdated host `board`
CLI (one without `host-op`), missing OpenCode V2 session shell API, timeout or
malformed output fails closed with an actionable remedy; there is no
container-side `sh -c` or direct host access fallback.

**Opaque host-local handles.** Project, main-checkout and worktree paths in
the board database and JSON are opaque host-local handles produced by
OpenCode or the host probe: the container never interprets, canonicalizes or
accesses them directly, and passes them back to the host bridge verbatim.
That keeps the board compatible with OPENCO-16 per-node path mapping (a
future multi-machine deployment may map the same handle differently on each
node) rather than baking one host layout into the board.

The board container uses **host networking** (`network_mode: host` in
`docker-compose.yml`) so it can reach the host OpenCode service, which binds
to loopback (`127.0.0.1`) only and is therefore unreachable from a container
on a separate network namespace (connections are refused). With host
networking there is no port mapping: the board binds the host port directly
via its `PORT` environment variable (set from `BOARD_PORT`, default `8787`),
and reaches OpenCode at `http://127.0.0.1:<port>`.

## Quickstart

Prerequisites: Docker with Compose v2, and the OpenCode host service running
(`opencode service status` prints its URL, e.g. `http://127.0.0.1:49374` — the
port is dynamic and may change when the service restarts).

```sh
# If the OpenCode port is not the compose default (49374), set it first:
export OPENCODE_URL=http://127.0.0.1:$(opencode service status | sed 's/.*://;s|/||')

docker compose up --build -d
docker compose ps            # wait until the container is healthy
docker compose logs -f board # optional
```

Then:

1. Open `http://<host-lan-ip>:8787` in a browser (use the host's LAN IP from
   another device, or `http://localhost:8787` on the host itself).
   The listen port is controlled by the `PORT` env var (compose sets it from
   `BOARD_PORT`, default `8787`); set `BOARD_PORT` to change it, as there is
   no separate port mapping with host networking.
2. **First-run bootstrap:** with no users in the database, the setup form
   creates the first admin account (name, email, password ≥ 8 characters).
   Do this promptly — anyone who can reach the board on the LAN could do it
   instead.
3. Click **Sync Projects**. This imports every project OpenCode knows about,
   and seeds each board with the lists Backlog → Ready → In Progress →
   Review → Done (+ Blocked). (Projects can also be created manually for any
   absolute host directory.)
4. **Define an agent** for the project by creating
   `.opencode/agents/<slug>.md` in the project directory, then click
   **Sync agents** in the Agents panel (see [Agents](#agents)).
5. **Create a card** and drag it into **Ready** (optionally pin an agent and/or
   pick a model on the card — see
   [Picking a model for a ticket](#picking-a-model-for-a-ticket)). The
   coordinator dispatches it within one interval — see
   [How the coordinator works](#how-the-coordinator-works).
6. When the agent finishes, the card lands in **Review**. Open the card to
   read the session messages/diff, then **Approve** (→ Done) or
   **Request changes** with feedback (sent back to the same session, card
   returns to In Progress).

**Optional — agent plugin:** agents can also use native `board_*` tools via
the optional OpenCode V2 plugin instead of only the `board` CLI. Install it
on the host where OpenCode runs (the board server above must already be
running separately — the plugin does not launch it):

```sh
opencode plugin add 'github:fayaaz/opencode-board#main::path:plugin'
```

then restart OpenCode and verify with `opencode plugin list`. Full
prerequisites, global-vs-project config, verification, update/uninstall, and
troubleshooting: [`docs/opencode-plugin-install.md`](docs/opencode-plugin-install.md).

To stop: `docker compose down` (keeps the `board-data` volume). To wipe all
board state (users, projects, cards): `docker compose down -v`.

## Board search, filters and All projects

The board toolbar filters cards client-side (no reload): a text search over
card titles, descriptions and labels, label filter chips (every selected
label must match), and an assigned-agent filter (assigned/pinned agent, or
**Unassigned**). **Clear filters** resets all three. Because a filtered
board hides cards, starting a drag while filters are active announces and
clears the filters first, so a drop cannot corrupt card ordering.

**Sorting** is also available in the board toolbar: pick a field
(**Priority**, **Title**, **Ticket key**, **Created**, **Updated**,
**Agent**, **Model** or **Position**) to order each column's cards
client-side, toggle ascending/descending with the direction button
(priority defaults to descending, the other fields to ascending), and use
**Clear sort** to return to the default manual/position order. Missing or
empty values always sort last, ties stay stable, and sorting is
display-only — it never changes stored card positions, filtering, or
drag/move behaviour (column left/right reordering is unchanged). The
active sort is shown in the toolbar status and in each column header,
and the field + direction persist per user and per project (or the
All-projects scope) in the browser's `localStorage` under the
`opencode-board-board-sort` key, so they survive reloads. With no sort
selected, the default card order is unchanged.

**All projects** (sidebar) aggregates cards from every project into one
board grouped by list kind, with the project shown on each card. Dragging
is disabled in that view — open a project to move its cards between lists
(the API also only allows moving a card between lists in its own project).
The same aggregation is available as `GET /api/board`, and the board
endpoints accept optional `?q=`, `?label=`/`?labels=` and `?agent_id=`
query filters mirroring the client-side semantics.

## Agent and subagent indicators on cards

In Progress ticket cards show a compact agent tree: the **Implementer** node
(assigned agent + effective model), the **Reviewer** node when an AI review
session exists (reviewer agent/model, review status and round), and any live
**Subagent** child/grandchild sessions nested under the implementer with
their own agent/model identity. A local provider/model logo registry renders
a small mark per node (with initials fallback for unknown providers), and
nodes that are running right now glow and pulse; the glow stops when the
session goes idle and honours `prefers-reduced-motion` with a static ring.
The tree is only shown while the card is In Progress, so stale liveness from
a card that has moved on never surfaces.

The data is additive on card JSON: `quick_view` carries
`ticket_key`, `running`, `implementer`, `reviewer` and a nested `tree`, while
`live_session_tree` exposes the flat live-session nodes for an In Progress card
(the legacy `live_child_session_ids` string list keeps its shape). Stored
liveness data on a card that has left In Progress is stale and serializes as
empty, so `running` only reflects corroborated live state (a stale
`reviewing` status without an owner lease does not glow, and neither does a
review superseded by a landing start or failure, even with a valid lease). It is derived from
board storage only, so the board never makes an extra OpenCode call to render
it, and it updates live over the existing WebSocket refresh.

## Configuration

`docker-compose.yml` interpolates these variables; set them in your shell or
in a `.env` file next to `docker-compose.yml`. The defaults shown are for the
original author's host (uid/gid 1002, OpenCode on port 49374) — override them
on any other host.

| Variable | Default | Description |
| --- | --- | --- |
| `BOARD_PORT` | `8787` | Host port the board listens on. With host networking there is no port mapping: compose passes it to the app as `PORT=${BOARD_PORT:-8787}` and the app binds that host port directly. |
| `OPENCODE_URL` | `http://127.0.0.1:49374` | URL of the host OpenCode service. The port is dynamic: run `opencode service status` on the host (it prints e.g. `http://127.0.0.1:49374`), take that port, and set `OPENCODE_URL=http://127.0.0.1:<port>`. After an OpenCode restart changes the port, update this and recreate the container (`docker compose up -d`). Host networking is required here: OpenCode binds loopback only, so the board must share the host network namespace to reach `127.0.0.1`. |
| `OPENCODE_PASSWORD` | — | OpenCode API password for HTTP basic auth. Compose passes it from your shell/`.env` (`OPENCODE_PASSWORD: "${OPENCODE_PASSWORD:-}"`). On the host, read it from the OpenCode service credentials, e.g. `OPENCODE_PASSWORD="$(jq -r .password ~/.config/opencode/service.json)"` before `docker compose up -d`. No credential file is mounted into the container. **Rotate** by updating the value (and the host file) and recreating the container (`docker compose up -d --force-recreate`); the board reads it once at startup. |
| `COORDINATOR_ENABLED` | `true` | Enables the background coordinator loop that dispatches Ready cards and reconciles In Progress ones. Set `false` to disable (cards can still be triggered manually with "Tick now"). |
| `COORDINATOR_INTERVAL_SECS` | `30` | Coordinator poll interval in seconds (minimum 1). |
| `ACCEPTANCE_TIMEOUT_SECS` | `900` | How long a dispatched session may take to become active before the coordinator treats the dispatch as not accepted (see the acceptance probe in [How the coordinator works](#how-the-coordinator-works)). |
| `ACCEPTANCE_GRACE_SECS` | `60` | Shorter grace period for a *provably dead* dispatch (session never active and no assistant output): surface it as **Blocked** after this many seconds instead of waiting out the full acceptance timeout. |
| `CHAT_REPLY_TIMEOUT_SECS` | `60` | Coordinator-chat reply capture *idle* timeout: it resets whenever the upstream turn makes progress (new steps, completed tool calls, streamed parts), up to an overall cap of 10×, so long tool-using turns are captured whole. |
| `COOKIE_SECURE` | `false` | Sets the `Secure` flag on the session cookie. Set `true` when serving over HTTPS. Not set by the default compose file. |
| `OPENCODE_PASSWORD_FILE` / `OPENCODE_PASSWORD` | — | Development/`cargo run` alternatives to the compose env: a JSON `{"password": …}` file path (wins) or a raw password value, used for HTTP Basic auth to OpenCode. Production Compose passes `OPENCODE_PASSWORD`; no password file is mounted into the container. |
| `APP_UID` / `APP_GID` | `1002` / `1002` | Build args for the container user (`appuser`). The board only writes the `board-data` volume (`/data`), so these should match the owner expected for that volume; host project files are never touched by the container. Changing these requires a rebuild (`docker compose up --build`). |
| `RUST_LOG` | `info` | `tracing` log filter, e.g. `debug`. |
| `LANDING_TEST_COMMAND` | `cargo test` | Fallback landing test gate only, used when the discovered landing plan (saved canonical project landing settings in `projects.settings_json`, local `.opencode/landing.md`, AGENTS.md `## Landing`, or a user choice) lists no `test-command:`. Landing normally follows the discovered plan (see [Landing follows the project's settings and AGENTS.md](#landing-follows-the-projects-settings-and-agentsmd)); landing guidance is read/written through the host OpenCode V2 file API, not container-side file reads. Optional per-project merging settings are editable from project settings via `GET/PUT /api/projects/{id}/settings` or the board's project settings cog (Merging section). Test commands run via a host OpenCode session, not in the board container. |
| `PRE_WORKTREE_COMMAND_TIMEOUT_SECS` / `PRE_LANDING_COMMAND_TIMEOUT_SECS` / `POST_LANDING_COMMAND_TIMEOUT_SECS` / `CUSTOM_LANDING_COMMAND_TIMEOUT_SECS` / `LANDING_TEST_COMMAND_TIMEOUT_SECS` | `300` / `120` / `120` / `300` / `1800` | Per-run shell timeouts (seconds) for workflow commands executed through the host OpenCode session shell API (`POST /api/session/{sessionID}/shell`) (`WORKFLOW_PRE_WORKTREE_TIMEOUT_SECS` etc. are accepted aliases). A timeout cleans up short-lived sessions, interrupts a reused session and releases the landing lock; post-landing timeout is logged but non-fatal. |
| `REVIEW_TIMEOUT_SECS` / `REVIEW_POLL_INTERVAL_MS` | `300` / `200` | AI review reviewer-session idle/no-progress timeout and poll interval: it resets whenever the reviewer transcript makes progress (assistant texts, message parts, tool call status or completion timestamps), up to an overall cap of 10× the idle timeout from prompt start (per-project review workflows; mode `human` never starts a reviewer). |
| `BOARD_HOST_BRIDGE` | `opencode` | Where host git, filesystem, project-probe and agent-file access runs. `opencode` executes fixed deterministic operations through the OpenCode session shell API (`POST /api/session/{id}/shell`) as `board host-op <operation> --args-json <json>` from the host `board` CLI (`tools/board` must be installed with `host-op` support on the host PATH) and parses the structured JSON output; no model prompt or callback token is used. The board container stays a pure control plane with no project bind mounts. `local` runs git in-process for development where the board shares the host filesystem; `Config::for_test` always uses local so the test suite keeps running against real temp directories. |
| `DATABASE_URL` | `sqlite:/data/board.db?mode=rwc` | Fixed in compose; points at the `board-data` volume. Not normally overridden. |
| `BOARD_URL` | `http://127.0.0.1:$PORT` | Public board URL advertised to dispatched agents in their prompt for the `board` CLI (see [Agent `board` CLI](#agent-board-cli)). The binary sets it from `PORT` when unset; set it explicitly (e.g. to the host's LAN URL) if agents cannot reach the board on loopback. `BOARD_PUBLIC_URL` is accepted as an alias. |

## How the coordinator works

Every `COORDINATOR_INTERVAL_SECS` (and on demand via **Tick now** /
`POST /api/coordinator/tick`) one tick does two things:

1. **Reconcile In Progress.** It fetches OpenCode's active sessions
   (`GET /api/session/active`). A card whose session has been seen active in
   this In Progress residency and is now gone is considered finished —
   subject to the finish gates below, in order. (If the active list cannot
   be fetched, reconciliation is skipped for that tick.)
   - **Stage 0, transitive liveness (corroborated):** a card whose session
     went idle upstream while background subagent (child) sessions it
     spawned are still running stays In Progress — the finish transition is
     skipped entirely while any descendant session is active, the card
     session's latest transcript shows a corroborated running tool part or
     an unfinished step, or a `task`/`subagent` tool call is outstanding
     whose child session is active or unknown to the session list. Async
     subagent parts stay `running` in the transcript forever after their
     child completes, so a child-linked part whose child is known from the
     session list and idle is stale and does not block; a synchronous tool
     part with no child link always blocks. Descendant activity also counts
     toward seen-active, and a parent never seen active this residency
     still finishes when every known descendant is idle and the transcript
     has output. Live child session ids of an In Progress card are surfaced
     as `live_child_session_ids`, alongside an additive `live_session_tree`
     with each live child's parent link, role and agent/model identity when
     the OpenCode session list exposes it. Only positive,
     corroborated running signals block finishing — absent/unknown status
     fields and failed discovery fetches never wedge a card on their own.
   - **No git-state gate at Review:** ending a session with assistant output
     always reaches **Review**; detached HEAD, a dirty worktree or zero
     commits are never a Review block. If the project's
     `ticket_start.auto_finalize` setting is `commit`, reconcile first does
     best-effort recovery on the ticket worktree (attach detached HEAD to
     the configured branch template and commit dirty work, posting a card
     comment with the auto-commit and session id); defaults perform no git
     mutations. Landing preflight remains the place that surfaces
     clean/branch/commits-ahead problems and remedies. A transcript with no
     assistant output still moves the card to **Blocked** with `last_error`;
     non-git projects keep the output-based Review once liveness clears.
   Ending a card's work (Interrupt, session Stop, manual move to
   Blocked/Done, session abandonment on retry/redispatch, delete)
   interrupts the whole session tree, descendants first, so no orphaned
   subagent keeps writing into an abandoned worktree. Before a
   retry/redispatch or Blocked → Ready recovery creates the next
   attempt's worktree, the board inspects the repository's worktrees
   (`git worktree list --porcelain`) and deterministically handles every
   existing card worktree (`task-<card_id8>-a<N>`, including OpenCode's
   historical auto-suffixed `task-<card_id8>-a<N>-2` duplicates):
   clean stale card worktrees are removed; dirty prior-attempt worktrees
   are preserved in place, detached from the ticket branch when necessary
   so `board/<card_id8>` is checked out in at most one worktree, and
   named in a card comment (files + path + branch) so their uncommitted
   work can be rescued instead of silently orphaned. If a non-card
   worktree still holds the ticket branch, dispatch fails with an
   actionable error naming that worktree instead of guessing.
2. **Dispatch Ready cards**, in creation order. The dispatch phase is
   singleflighted in-process and each Ready card is durably claimed with an
   atomic conditional UPDATE before any pre-worktree command, session or
   worktree is created, so overlapping ticks (the background loop and
   **Tick now**) cannot dispatch the same card twice or overshoot
   `max_in_progress`. The claim is cleared on dispatch success/failure, when
   a cancelled/errored tick drops its guard, after its lease expires, and for
   all cards when the board restarts, so a card is never stuck claimed and
   retries normally.

**Default agent selection.** For each card the board picks the **Pinned agent**
first (including the built-in `build` sentinel; set in the drawer or via
`board assign <card-id> <agent-slug>`). Without a usable pin it resolves the
project's configured `ticket_start.default_agent` (which defaults to the
built-in `build` agent, not an arbitrary custom agent), preferring that agent
over the least-busy custom agent. Enabled custom agents in the project are
the candidates — excluding `mode: subagent` agents, which are never
auto-dispatched by the board — ordered by fewest In Progress cards.
If the configured default agent is missing, disabled, or subagent-only,
dispatch falls back to the built-in `build` agent. When a card is preferring
a custom candidate (explicit pin or configured default) and all candidates
are at their `max_concurrent` cap, it stays in Ready. If a project has no
custom candidates, the built-in `build` agent is used. Newly created cards
without an explicit pin adopt the project default as their pinned agent
(built-in `build` when unset).

**Per-agent concurrency (`max_concurrent`) and unlimited In Progress.**
Each file-defined agent's `max_concurrent` frontmatter controls how many
tickets that agent can run at once:

- absent: defaults to `3`;
- a positive integer (`1`, `2`, `5`, …): that agent's In Progress cap;
- `unlimited`, `0`, `null` (or an empty value): no per-agent cap — the agent
  can take any number of tickets;
- negative, fractional or non-numeric values are rejected as an agent-file
  error (the file is reported in `agent_files` with
  `status: "error"` and no agent row is created).

The parsed value is stored in the board's agent read-model, exposed on
`GET /api/projects/{id}/agents` as the integer `max_concurrent` (`0` is the
unlimited sentinel) plus the additive boolean `max_concurrent_unlimited`, and
shown in the Agents panel (`max concurrent: unlimited` or the number). The
built-in `build` agent has no per-agent cap.

To enable **truly unlimited In Progress** for a project, combine both
settings:

1. Set the project's `ticket_start.max_in_progress` to `null` (the default;
   no project-wide cap).
2. Set `max_concurrent: unlimited` in the agent file(s) you want uncapped,
   for example `.opencode/agents/tdd-mistral-orchestrator.md`:

   ```markdown
   ---
   description: Strict TDD tech lead
   mode: primary
   model: vibe-agent/mistral-5-0-flash#high
   max_concurrent: unlimited
   ---
   ```

Then click **Sync agents** so the board re-reads the agent files. (Board-local
agent columns such as `max_concurrent` are read from the file on sync; the
OpenCode catalog does not carry them.) With both set, dispatch starts every
Ready card pinned to that agent in the same tick.

**Project-wide In Progress cap.** Independently of per-agent
`max_concurrent`, `ticket_start.max_in_progress` caps how many tickets a
project has active at once across **all** agents (including pinned agents
and the built-in `build`): cards in `in_progress` plus `ready` cards with a
session (pending acceptance). When set to `N` (positive integer >= 1),
dispatch leaves further Ready cards queued with no session while `N` tickets
are active; set it to `1` for strictly serial work. Unset/`null` (the
default) means unlimited and preserves existing behavior. This project cap
still applies to agents whose `max_concurrent` is unlimited. The cap applies
per project independently and is editable via `GET/PUT/PATCH
/api/projects/{id}/settings` (nested under `ticket_start` or flat
`max_in_progress`), the Project settings UI, and the coordinator
`update_project_settings` action.

Dispatch (`dispatch_to_opencode`) then:

- `POST /api/worktree` — creates a deterministic attempt worktree named
  `task-<card_id8>-a<N>` (the attempt/claim-derived `N` also advances past
  any existing card worktree so OpenCode cannot create colliding `-2`
  suffixes; skipped, falling back to the project directory, if the project
  has no OpenCode project id or its `ticket_start.worktree` setting is
  `none`). Existing card worktrees/branches are cleaned or preserved as
  described above before this call.
  Per-project `ticket_start` settings can also have the board check out a
  configured branch template at dispatch (recording the branch on the
  card) and include commit/branch instructions in the prompt. Defaults are
  permissive: no branch handling, no commit prompt, and OpenCode's
  detached worktree untouched;
- `POST /api/session` in that worktree/project directory;
- `POST /api/session/{id}/agent` (and `/model` for the effective
  provider/model — see below);
- `POST /api/session/{id}/prompt` with the card title, description, priority
  and labels.

The card moves to **In Progress** with its session id, agent, worktree and
branch recorded. A dispatch error moves it to **Blocked** with `last_error`
set (Retry sends it back to Ready); the failed attempt's session is
interrupted/deleted and its card-scoped token revoked instead of lingering.

**Agent questions.** When an agent uses the `question` tool, its session
pauses waiting for a human answer (in the v2 API this is a pending form,
`GET /api/session/{id}/form`) and would otherwise sit invisibly in
**In Progress** forever. Each tick therefore also checks Ready/In Progress
cards' sessions for pending questions/forms; a card with one moves to
**Blocked** with the question text in `last_error` (shown as a ❓ badge on
the card face) and in a Coordinator comment. The paused session is kept —
answer from the inline **Agent question** panel at the end of the session
transcript, or from the sidebar's **Agent questions** inbox
(`GET /api/opencode/questions`, `POST /api/opencode/questions/{sessionID}/{requestID}/reply`)
and the card returns to **In Progress** as the session resumes. Both
surfaces use the same reply endpoint and refresh each other, so a request
cannot be answered twice. Retry from
a question-blocked card instead abandons the paused session (cancelling
its pending form upstream) and redispatches fresh. **Review is a human gate:** nothing is
merged or marked done automatically — Approve starts landing, which
discovers the plan from the local `.opencode/landing.md`, the project's
AGENTS.md `## Landing` section, inference, or by asking you (see
[Landing follows the project's settings and AGENTS.md](#landing-follows-the-projects-settings-and-agentsmd))
and moves the card to Done only when that landing succeeds,
Request changes sends your feedback as a new prompt to the same session and
returns the card to In Progress. Interrupt stops the session and returns the
card to Ready.

### Session transcript rendering

The session viewer and Coordinator Chat transcript render the OpenCode
transcript rather than raw JSON: tool calls show their name, running/done/error
status, structured inputs/outputs and file diffs (`+`/`-` lines); consecutive
tool calls in a turn collapse into one collapsible group whose summary shows
TUI-style counts (commands, reads/searches, edits, other tools) plus live
running/error indicators, and expanding reveals each tool's full body (diff,
input, output, todo, child-session link, error) while open groups and inner
tools survive streaming updates; reasoning is collapsible; fenced code keeps
its language with one copy button per block;
Markdown links, bare URLs and images render safely: only http(s)/mailto and
relative `#`/`/` URLs become anchors (bare autolinks are http(s)-only), images
additionally reject `mailto:`, and every attribute is escaped; links open in a
new tab; and user attachments render inline as thumbnails or filenames. When
the upstream transcript cannot be fetched, Coordinator Chat falls back to the
stored conversation, including the metadata (name/mime, never bytes) of files
the user attached.
While a turn is in flight, both chats show a live activity indicator (step
label such as “Thinking…”, “Running <tool>…”, “Waiting for model…”,
“Refreshing transcript…” or “Reconnecting…”, with elapsed time and a
no-activity hint when a wait goes quiet) so streaming reasoning/tool
activity is visible immediately, queued follow-ups are labelled
“Queued”, and completion/error transitions clear it cleanly. A dropped
connection announces “Reconnecting…” on both chats (idle ones settle back
when live again, busy ones move on to “Refreshing transcript…”), and a
failed send or load shows an inline `role=alert` error with **Retry** in
the chat it belongs to — the composer draft is kept and the optimistic
bubble is removed.
Coordinator prompts that prepend board-added context (a board delta, compact
snapshot or system note) before the trailing `User message:` marker render the
human's own text in the user bubble and show the injected context separately
as a muted **System added board context** note attached to that turn; Edit and
Retry operate on the clean user text.
The full OpenCode part taxonomy renders legibly too: `step-start` /
`step-finish` boundaries show compactly with agent/model, duration and
token/cost figures when upstream provides them (including the v2 forms
carried on the assistant message itself); `todowrite` calls and `todo`
parts render as a checklist with status/priority; `compaction`,
`snapshot`/`patch`, `retry`, and agent/model switch markers render as
compact rows; and genuinely unknown part types degrade to a labelled
collapsed block showing only readable fields — never a raw JSON dump.
Subtask delegations (`subtask` parts and the `task` tool, which carries
the child session id in its metadata) render as **Jump into session**
links showing the run's live status (running / completed / error); from
a card session they swap the viewer into the child session's transcript
(`GET /api/cards/{id}/sessions/{sessionID}/messages`, human auth only),
and from coordinator chat they open the same shared session chat tab by
bare session id (`GET /api/session/{sessionID}/messages`, human auth
only) without disturbing coordinator-chat state; when the upstream
session is missing/expired both routes answer HTTP 404 with
`{"error":"session not found or expired","expired":true}` instead of a
502 so the viewer can explain it;
a nav bar at the top of the transcript — **← Back to parent session** —
returns, and the composer is disabled while viewing a child (it posts
to the card's own session). Incremental patching, open-`<details>`
capture/restore and scroll behaviour are unchanged in child views.
Pending permissions appear inline at the end of the transcript with **Allow
once / Always / Reject**, and pending agent questions appear there with their
options plus a free-text answer. While one is pending, the session header and
composer say so (e.g. “Waiting for permission”). The sidebar inboxes remain
available for board-wide monitoring.

Both chat surfaces (Coordinator Chat and card-session tabs) have a collapsible
**Insights** toggle in the header that opens a per-tab Session insights panel:
it shows the session title, context usage (`used / limit (%)` only when a
model context limit is known from the loaded provider/model lists, otherwise
just tokens used) and TUI-style rows (Steps, Input, Output, Reasoning, Cache
Read, Cache Rate, Total, Est. Cost, TPS, TTFT, Run Time) computed from the
existing session-info endpoint and transcript messages, with loading and error
states and a bottom-drawer layout on narrow screens. Each assistant turn also
shows a compact footer (`agent · model · duration · tok/s ·
interrupted/error`) when that data is present, and the composer shows a status
line with the active agent/model/variant plus known context usage. Both
surfaces refresh the panel when the tab or session changes and keep each chat
tab's panel and composer state isolated.

The shared chat header (card session tab, Coordinator Chat and the subagent
session tab) has an **Open in OpenCode** menu: **Open in Desktop** navigates
to `opencode://session/<session-id>` (OpenCode Desktop 2.4.4+ registers the
`opencode` scheme; the desktop app must be connected to the same OpenCode
server as this session, otherwise it reports "session not found"); the menu
shows a status line ("Opening OpenCode Desktop…", then "Opened in OpenCode
Desktop." or a "No response from OpenCode Desktop" hint pointing to **Copy CLI
command** if the handler is unregistered or Desktop is not connected), **Copy CLI
command** copies `opencode --session <session-id> [directory]` for a terminal
(the card's ticket worktree, else its project checkout, is used as the
directory when known), and **Copy session ID** copies the bare id for the
Desktop command palette or TUI session lookup.

The session viewer's **Info** button shows what the upstream session
reports about itself: title, agent, model and created/updated times.
`GET /api/sessions/{sessionID}/info` proxies upstream `GET
/api/session/{sessionID}` and normalizes it (millisecond `time.*` fields
become RFC3339, cost/tokens are passed through), and `GET
/api/cards/{id}/session-info` does the same for a card's session
(`?session_id=` overrides the stored id). Fields the upstream does not
expose stay empty, and an upstream without the endpoint answers with an
explicit "session info is unsupported" explanation instead of
fabricated values.

User and assistant messages in both chat surfaces also offer per-message
**Fork** and **Revert** actions, each guarded by a confirmation:
**Fork** starts a new session from that message while keeping the
original (coordinator chat creates and activates a new local session; a
card session updates the card's session id), and **Revert** rolls the
session back to that message. They post `{"message_id": …}` to
`POST /api/projects/{id}/coordinator-chat/sessions/{sessionId}/fork|revert`
or `POST /api/cards/{id}/session-fork|session-revert`. When the upstream
OpenCode API does not support the operation the board answers with an
explicit `501` explanation and changes nothing — success is never faked
(an upstream error is a `502`, and a rejected revert stage never commits).
Child-session views do not show the actions, since they would target the
card's own session rather than the transcript being viewed.

Chat parity with the OpenCode v2 desktop/WebUI chat is audited in
[`docs/coordinator-chat-parity.md`](docs/coordinator-chat-parity.md):
the prioritized checklist maps every gap to an automated test or follow-up
ticket, and the shared OpenCode v2 transcript/event-stream fixtures are
replayed automatically by `tests/chat_parity_audit.rs` (see
`tests/fixtures/opencode_v2_chat_transcript.json` and
`tests/fixtures/opencode_v2_event_stream.json`). Message fork/revert
actions are covered by `tests/message_actions.rs` and
`tests/message_actions_ui.rs`.

### Chat shell mode (`!command`)

Both the Coordinator Chat and card-session composers support a TUI-style
shell mode. Type a leading `!` to switch the composer into shell mode: a
visible **Shell** label, hint and styling appear, slash/`@` menus and prompt
history are disabled, and Enter runs the command after the `!` (Shift+Enter
still inserts a newline, if the browser supports it). Escape clears the shell
draft and returns to chat; deleting the leading `!` returns to ordinary chat
with the command text preserved. Shell mode is disabled while viewing a
read-only child/reviewer session, and each chat tab keeps its own shell state.

Shell commands run in the active card or coordinator session's working
directory through the host OpenCode V2 session shell API
(`POST /api/session/{id}/shell` with a `{command}` body only) — never in the
board container with `sh -c`. The human-cookie-only routes
`POST /api/cards/{id}/session-shell` and
`POST /api/projects/{id}/coordinator-chat/shell` return the structured result
(`{status, shell_id, shell_status, exit_code, output, command, session_id,
error}`; bounded 120s timeout); card-scoped/API tokens cannot call them. A
successful command refreshes the transcript so the shell message renders
inline; failures, timeouts and kills also render the command, exit status and
output inline. Covered by `tests/chat_shell_mode.rs` and
`tests/chat_shell_mode_ui.rs`.

### Chat keyboard shortcuts

The embedded chat mirrors OpenCode tui terminal conventions wherever the web
UI can support them, and states honestly when a tui shortcut is unavailable.
`ctrl+p` opens the command palette for the active chat tab and `esc` closes
it; shell mode is entered by typing a leading `!` or choosing Shell mode from
the command palette (see "Chat shell mode" above); tui-only actions (such as
tui theme switching) are listed in the command palette with an explicit "not
supported" note instead of being faked.
In Coordinator Chat, `shift+tab` cycles the enabled primary agents (skipping the default placeholder and disabled agents) and persists
the choice through the existing Coordinator Chat model/agent save flow without
sending a message. On a card session tab, `shift+tab` is an honest no-op: it
does not change the Coordinator Chat agent, save settings, or send a message,
because agent switching is not available for card sessions. The prompt history
in both composers is walked with `up` and `down` (scoped per project/coordinator
session or card tab so histories never leak across projects or cards), and
`escape` or `down` past the newest entry restores the draft you were typing;
history navigation never sends a message and is paused while the slash/@
mention menu or command palette is open. The composer footer shows the key
hints: `enter to send`, `shift+enter` for a new line, `shift+tab` to cycle the
Coordinator Chat agent, and `ctrl+p` for the command palette.

### Coordinator chat sessions

Each board (project) can have several coordinator chat sessions. The
**Session** selector in the Coordinator Chat header switches between
them: messages, the OpenCode transcript and new prompts all follow the
active session, and posting after switching back continues in that
session's upstream OpenCode session. The former **Clear chat** button is
now **New session**: it archives the current conversation (nothing is
deleted — it stays in the selector) and starts a fresh, empty one.

The header also has a **Filter sessions** box (matches title, label or
last-message preview case-insensitively), **Rename** and **Archive**
buttons for the active session. Archiving is a soft delete: the
conversation is hidden from the default list but kept, and archiving the
active session switches to another live session (or starts a fresh empty
one). Archived sessions cannot be activated.

Under the hood (`/api/projects/{id}/coordinator-chat/...`): `GET
…/sessions` lists a project's sessions (newest activity first, with
title/label and message counts; `?include_archived=1` also returns
archived ones and `?q=<term>` filters by title/label/preview); `POST
…/sessions` starts a new session (a no-op while the active session is
still empty); `POST …/sessions/{sessionId}/activate` switches the active
session; `PATCH …/sessions/{sessionId}` with `{"title": …}` renames it
(mirroring the title to the upstream OpenCode session when that legacy
endpoint exists, reporting `upstream_synced`/`upstream_note` either way);
`DELETE …/sessions/{sessionId}` archives it (same upstream mirroring for
the archive timestamp); and `DELETE …/coordinator-chat` is kept as an
alias for starting a new session. `GET …/messages` and `GET
…/transcript` accept an optional
`?coordinator_session_id=` to read a non-active session, and `POST
…/coordinator-chat` accepts an optional `coordinator_session_id` in the
body to post into (activating) that session. Model/agent settings remain
project-wide across sessions. Existing single-session histories are
migrated automatically on startup — the old conversation becomes the
first session in the selector.

A coordinator turn's reply is durable. The reply-capture deadline
(60s by default) is an *idle* deadline, not a fixed budget from prompt
start: it resets whenever the upstream turn makes progress (a new step,
a tool call completing, streamed text/parts), up to an overall cap of
10× the idle timeout, so long tool-using turns are captured whole with
their board-actions applied in the same request. If the capture still
times out (no progress for the idle window, or past the overall cap),
the partial text and any board-actions it already contains are
persisted with a `capture_timeout` chip, and the background coordinator
tick later reconciles the same message: late text, tool parts and the
remaining board-actions are applied exactly once instead of being
dropped. The chip clears when the turn completes. A board-actions
block whose string values contain triple backticks is parsed past the
nested fence, and a single-key nested action shape such as
`{"create_card":{...}}` is normalized to the documented flat
`{"op":"create_card",...}` form before applying (the priming prompt also
shows a concrete flat example). A genuinely malformed/truncated block
surfaces a `parse_block` chip, and any non-ok action result (including
an unknown op) surfaces an actionable error chip. When a completed reply
carries a `parse_block` failure the board does not wait for a human: it
records a system retry note in the chat and automatically sends a
correction prompt to the same upstream coordinator session (re-emit only
the failed or missing operations as valid JSON with flat
`{"op":"...",...}` actions, avoiding literal triple backticks inside
string values). That follow-up is a normal durable turn, so its reply is
captured, shown in the transcript, and its corrected actions apply
exactly once. Automatic retries are bounded (two follow-ups); once the
cap is exhausted a persistent system note says so and the failed reply
stays visible. Retries serialize prompt+capture per upstream session
with blocking human turns, yield if a newer human turn or human chat
request appears (so a retry never consumes or attributes a newer
turn's reply), and skip actions already applied ok by the failed reply
or an earlier retry in the chain. Known crash window: if the board dies
after recording the durable retry turn but before sending its
correction prompt, that pending retry is later failed as stale and no
further automatic retry is sent — send a message or use the failed
turn's Retry control. Capture timeouts and upstream errors are never
auto-retried. Other non-ok action error chips are still re-surfaced in
the next coordinator turn's prompt so the coordinator can re-emit a
corrected block without applying anything twice.

The pending turn is also the UI's source of truth across reloads. `POST
…/coordinator-chat` returns the durable `turn_id` (plus the stored
`user_message_id` and, when OpenCode returned one, the upstream prompt
admission id `upstream_message_id`) on both the completed `200` and the
`202 {status:"pending"}` response, and `GET …/messages` includes
non-completed `turns` with those ids and the user message body. The UI
keys its optimistic user bubble by that id (re-keying it from the POST
response, rolling it back on rejection), restores the pending bubble,
running status, **Stop** button and queue mode after a refresh, and keeps
queued composer messages in a local outbox that is restored on reload.
The coordinator tick reconciles turns a timed-out or disconnected capture
left behind (late text, tool parts and board-actions applied exactly
once), re-claims a crashed finalize after its lease expires, and fails a
turn whose upstream session is gone with no progress past a grace window
so it never stays pending silently. Failed turns stay visible with their
error and a **Retry** control backed by
`POST …/coordinator-chat/turns/{turnId}/retry`, which resets the turn and
reconciles it immediately.
When the upstream exposes its inbox, `GET …/coordinator-chat/inbox`
proxies `GET /api/session/{id}/inbox` (normalized to
`{id,message,status,raw}` items, degrading to an empty list on older
OpenCode versions), `POST …/coordinator-chat/inbox/{itemId}/cancel`
proxies the matching upstream delete, and `session.inbox.*` events
refresh the inbox so Send queues/steers instead of appearing idle.

The coordinator does not act on a stale board snapshot from its first
turn: each follow-up prompt carries a compact delta of what changed
since its last turn (created/moved/completed cards, landing-status
changes, agent additions/removals) against the snapshot stored for
that session, without re-sending the full coordinator instructions.
If the primed board-CLI token has expired (24h) it is rotated and the
coordinator is told; if the upstream transcript has lost its priming
turn (compaction/reset or the sliding message window) or disagrees
with the stored board messages, the session is re-primed upstream with
the full coordinator instructions, a fresh snapshot and a note saying
what was retained vs lost (the note is emitted even when the board stores
no messages for the session, e.g. after a session switch or a recovered
turn). The re-prime instructions are internal priming and are not shown
again as a visible system-context note or chat message; the visible note
keeps the snapshot and the retained/lost context note. The same rule
covers stored history: a user message imported from the upstream
transcript keeps only the user's own text, and the stored-history
fallback renders it through the same parser, so the instructions never
reappear in the coordinator chat.

### Picking a model for a ticket

As well as pinning an agent, a ticket can pick its own model. In the card
drawer, **Model provider** / **Model** / **Model variant** choose a
provider/model for that ticket only. The same pick is available on the API
(`POST`/`PATCH /api/cards…` with `model_provider_id` + `model_id` and an
optional `model_variant` — the `provider_id`/`variant` and `pinned_model_*`
spellings are accepted too, as is a combined `"model": "provider/model#variant"`
value) and with the `board` CLI (`board create/update --model …`,
`board assign-model <id> <provider/model>`; `--clear-model` removes the pick).

Semantics mirror the coordinator-chat model settings: provider and model must
be set together (or both be empty, which clears the pick), the variant is
optional, and PATCH merges with the stored pick. At dispatch, the ticket's
model **overrides the chosen agent's model** — and is applied even when the
built-in `build` agent runs — via `POST /api/session/{id}/model`. With no
ticket pick, the agent's own model applies (or OpenCode's default when the
agent has none). Card JSON exposes the raw pick as
`model_provider_id`/`model_id`/`model_variant` (plus aliases) and the resolved
model as `effective_provider_id`/`effective_model_id`/`effective_variant`,
mirrored into `agent_provider_id`/`agent_model_id`/`agent_variant`; the pinned
agent's own model remains under `pinned_agent_*`. Changing a ticket's model
after dispatch takes effect on the next dispatch (Retry / re-dispatch), just
like re-pinning its agent.

### Project settings (ticket start + landing + review)

Ticket start-of-work behavior, landing behavior and review workflow are
per-project configuration stored in the board's `projects.settings_json`
(migrations `0027_project_settings.sql` and `0028_review_workflow.sql`).
They are editable by humans through the project settings API and UI, and
by the coordinator through the `update_project_settings` board action
(aliases `update_landing_settings`, `update_ticket_start`,
`update_review_settings`). Updating one section or field preserves the
others; explicit `null` resets a section/field (and `reset: ["review"]`
or `reset: ["all"]` resets sections).

`GET /api/projects` and the project payloads embedded in board responses use the
persisted `projects.settings_json` metadata without host-file discovery. Their
`workflow_setup.discovery_pending` flag marks file-based workflow/landing
discovery as deferred. The existing boolean fields retain their stored-metadata
values for API compatibility. While it is true,
`configured_unknown`, `landing_configured_unknown`, `needs_setup_unknown`, and `prompt_required_unknown` are true,
marking their file-dependent values as unknown. Review-only prompt fields
remain available.
`GET /api/projects/{id}/settings` (and the workflow/landing setup aliases)
performs that discovery on demand; the Project settings cog is the UI boundary
for it. Initial frontend project selection reuses the project payload, and
provider/model requests are shared in flight and fetched concurrently.

`GET /api/projects/{id}/settings` returns (and `PUT`/`PATCH
/api/projects/{id}/settings` updates) JSON shaped like:

```json
{
  "ticket_start": {
    "worktree": "opencode",
    "branch": "none",
    "branch_template": "board/{card_id8}",
    "prompt": "none",
    "auto_finalize": "none",
    "commit_message": null,
    "pre_worktree_command": null,
    "default_agent": "build",
    "max_in_progress": null
  },
  "landing": {
    "strategy": null,
    "test_commands": [],
    "conflict_policy": null,
    "require_clean_worktree": true,
    "require_commits_ahead": true,
    "pre_landing_command": ""
  },
  "review": {
    "mode": "human",
    "reviewer_agent": null,
    "reviewer_provider_id": null,
    "reviewer_model": null,
    "reviewer_variant": null,
    "prompt": null,
    "context": "transcript",
    "on_request_changes": "auto",
    "max_rounds": 3,
    "auto_approve": true,
    "trigger": "review"
  }
}
```

In the board UI, the **Project settings** cog opens a modal form that edits the same fields and
includes a **Default agent** picker (`build (built-in default)` plus the
project's agents) for `ticket_start.default_agent`. The new-card drawer
preselects that project default as the card's pinned agent (built-in `build`
when unset) and shows the project default/selected agent in a hint below the
pinned-agent picker; `(no pinned agent)` remains selectable to create an
explicitly unpinned card.

These are the defaults: permissive and workflow-agnostic, with no forced
branch/commit workflow and no automatic git mutations. `ticket_start`:

- `worktree`: `opencode` (default; use OpenCode's worktree) or `none`
  (run in the project directory without creating a worktree).
- `branch`: `none` (default) or `ticket` (create/check out the rendered
  `branch_template` in the worktree at dispatch and record it on the
  card). The template supports `{card_id8}`, `{id8}`, `{card_id}` and
  `{id}` placeholders.
- `prompt`: `none` (default) or `commit` (include commit/branch
  instructions in the dispatch prompt). No branch/commit requirement is
  emitted when this is `none`.
- `auto_finalize`: `none` (default) or `commit` (at reconcile, best-effort
  attach detached HEAD to the ticket branch and commit remaining dirty
  work on the board's own worktree, posting a card comment with the
  auto-commit and session id; this never blocks Review).
- `commit_message`: optional template for that auto-finalize commit
  (supports the same `{card_id8}`/`{id8}`/`{card_id}`/`{id}` placeholders
  as the branch template; `null`/empty uses an auto-generated message).
- `pre_worktree_command`: optional freeform multiline string (`null` by
  default, meaning no commands run) naming a command to run in the main
  checkout before dispatch/worktree creation, e.g. `git pull --ff-only`.
  Stored trimmed; whitespace-only or `null` clears it; non-string values
  are rejected. At card start the board first creates ONE new host OpenCode
  session using the card's selected implementer agent/model, runs
  `pre_worktree_command` in that session via the real OpenCode v2.4.5
  session shell API (`POST /api/session/{sessionID}/shell` with a body
  containing only optional `id` and required `command`, `additionalProperties:
  false`; it runs in the session's working directory and returns `204 No
  Content` with no body). The board never uses `sh -c` in its container, and
  the host user's `$HOME`, SSH agent/keys, git credentials and dev toolchain
  apply. The structured outcome is read by polling the session shell message
  (`shellID`, `status`, `exit`, merged `output`) and/or `GET
  /api/shell/{id}` plus `/api/shell/{id}/output` until a terminal status or
  timeout. `BOARD_*` environment variables (including `BOARD_CARD_ID` and
  `BOARD_MAIN_DIR`) are propagated in the command text via shell-safe
  `export` assignments, since the session shell accepts no `env` field. On
  success the board keeps that same session id: it creates the ticket
  worktree, moves/repoints the session to the worktree, sends the implementer
  task prompt to it, and stores its id as `card.session_id` (no second
  implementer session). It runs in both worktree modes, with a 300-second
  timeout; success is recorded as a card comment (logging the session id and
  OpenCode shell id), while a non-zero exit, timeout/killed status or missing
  shell API blocks the card with the command, exit status and output tail in
  `last_error`, cleans up the card-start session, and creates no worktree or
  implementer prompt (setup failure is not counted as a card attempt; fix it
  and move the card back to Ready to retry). The host OpenCode version must
  be a V2 build (v2.4.5+) with the session shell API
  (`/api/session/{sessionID}/shell`); older versions without it fail closed
  with an actionable version/shell-API error. Any non-2xx shell API response
  (including HTTP 403) fails closed naming the command and HTTP status, and
  is never bypassed via a subagent, Code Mode, plugin host shell, or container
  fallback. OpenCode v2.4.5's session shell API runs the command directly and
  does not enforce agent-file permission entries, so workflow commands need
  no additional agent configuration.

- `default_agent`: agent slug or id for newly created cards and unpinned
  cards at dispatch; defaults to the built-in `build` agent. `null`, an
  empty string, and resetting `ticket_start` all resolve back to `build`.
  The built-in `build` is always valid; any other configured agent must
  exist for the project and be enabled (unknown slugs/ids and disabled
  agents are rejected with `400`). Accepts nested
  `ticket_start.default_agent` or the flat top-level `default_agent`
  alias (with the usual camelCase/`_`/`-` variants). When a card is
  created without an explicit agent (API, create-from-session, or
  coordinator `create_card` action), this default is applied as its
  pinned agent; an explicit pinned agent (or explicit null/unassigned)
  overrides it, and dispatch prefers the default agent for unpinned
  cards before least-busy selection, falling back to built-in `build`
  when no override is configured. In the Project settings UI this is the
  **Default agent** select; the new-card drawer preselects it and displays
  the resolved default in the pinned-agent hint.

- `max_in_progress`: optional project-wide dispatch cap (`null`/unset by
  default = unlimited; positive integer >= 1 otherwise). When set to `N`,
  the coordinator does not dispatch another Ready card for that project
  while `N` cards are `in_progress` or `ready` with a non-null `session_id`
  (pending acceptance). The cap spans all agents (pinned custom agents,
  project default custom agent, built-in `build`) and applies per project
  independently; Ready cards without a session remain queued. Set `1` for
  strictly serial work. Accepts nested `ticket_start.max_in_progress` or the
  flat top-level `max_in_progress` alias; `0`, negative, fractional or
  non-numeric values are rejected with `400`. The Project settings UI exposes
  it as a number input in the Ticket start section (blank = unlimited). To
  remove per-agent caps as well, set the agent's own `max_concurrent` to
  `unlimited` (see "Per-agent concurrency (`max_concurrent`) and unlimited In
  Progress" above).

**Pre-dispatch preparation.** At pre-dispatch the board performs the
structured `ticket_start` preparation above — creating the OpenCode
worktree (unless `worktree` is `none`), optionally checking out the ticket
branch, and copying the project's agent files into the worktree — plus
`ticket_start.pre_worktree_command` when configured, before it creates the
session and sends the prompt.

**Main-checkout git serialization.** Dispatch and landing share a single
main checkout per project, so every main-checkout git mutation runs under a
per-project main-checkout lock: `ticket_start.pre_worktree_command` during
dispatch, and `landing.pre_landing_command`, the custom/pr-only landing
command, dirty-main handling, the final main HEAD re-check + fast-forward,
and `landing.post_landing_command` during landing. Concurrent dispatches
therefore never race `git pull`/`FETCH_HEAD` or mutate main at the same
time, and dispatch preparation cannot overlap a landing's main-checkout
mutation; card worktrees, merge/test-gate phases and agent sessions still
run in parallel. Read-only probes (branch/head/merge-base/status reads)
stay unlocked. Lock guards are RAII and release on success, error, timeout
and cancellation. Lock order: the global `landing_lock` is always acquired
before a project's per-project main-checkout lock (never the reverse, and
never acquired while already holding it), while dispatch
(`pre_worktree_command`) acquires only the per-project main-checkout lock
and never `landing_lock`, so the two cannot deadlock.

`review` settings hold the review-workflow policy: `mode` is `human`
(default — a human reviews every finished ticket in Review), `ai`, or
`hybrid`; `reviewer_agent_slug` / `reviewer_model` name the AI/hybrid
reviewer; `request_changes` is `human`, `agent` (the reviewer sends changes
back to the agent), or `comment`; `auto_approve` lets a reviewer approve
without a human; and `human_final_gate` (default `true`) keeps a human
final gate before landing. Saving a `review` section (or choosing workflow
defaults) records the review acknowledgement used by first-review
onboarding below; the settings response also exposes `review_setup`
(`configured`/`acknowledged`/`prompted`/`prompt_required`).

`landing` settings hold `strategy` (`merge`/`squash`/`rebase-ff`/
`mark-done-only`/`custom`/`pr-only`, or `null` to fall back to file
discovery), `test_commands` (array, empty falls back to
`LANDING_TEST_COMMAND`), `conflict_policy`, and optional
`require_clean_worktree` / `require_commits_ahead` booleans (default
`true`, matching landing preflight). `pre_landing_command` (default `""`)
is a freeform shell command (multiline allowed) executed through the
OpenCode session shell API (`POST /api/session/{sessionID}/shell`) in the
**main checkout** when a card is approved and the landing job runs —
after landing-plan discovery and **before** landing preflight/merge, so
prep such as `git pull --ff-only` updates the base main HEAD the landing
then uses. It runs for every executing strategy, including
`mark-done-only`; cards with no worktree never start a landing job
(approval moves them straight to Done) and skip the hook. The command,
its outcome and a truncated output tail are recorded in the card's
landing outcome comment; a non-zero exit or the 120s timeout aborts
landing before anything is merged (`landing_status="failed"`, card stays
in Review, safely retryable). Like the other merging settings it is
trusted local content stored outside ticket worktrees and cannot be set
by card-scoped API tokens.

`post_landing_command` (default `""`) is the symmetric post-landing hook:
a freeform shell command dispatched to a host OpenCode session in the
**main checkout** after a successful landing (after the fast-forward/commit
for merge/squash/rebase-ff, after the custom/PR command for
`custom`/`pr-only`, and after marking done for `mark-done-only`). It uses
the same session routing as approval: prefers the implementer's existing
card session when still usable, otherwise a short-lived host session,
never a permanent dedicated post session. It receives the same `BOARD_*`
env vars as the landing commands, including `BOARD_LANDING_COMMIT` and
`BOARD_LANDING_STRATEGY`, and runs with host `gh`/SSH credentials because
the board container image does not install `gh` and has no host SSH
credentials. Its outcome and truncated output tail are logged as a
`post-landing-command` step in the landing outcome comment. Failure or
timeout (120s) is **non-fatal**: the landing has already completed (main
may have moved), so the card stays landed and
moved to Done, while the comment records the failed hook, exit status,
output tail and a remedy to fix the command and run it manually if
needed. Empty means nothing runs.

`post_landing_prompt` (default `""` = disabled) and `post_landing_session`
(`existing` default, or `fresh`) configure the opt-in **post-landing agent
follow-up**. After a successful landing moves the card to Done and revokes
its old card-scoped tokens, the board sends the prompt to an agent session
**through the host OpenCode service** — the host-side service with host
`gh`/SSH credentials (the board container image does not install `gh` and
has no host SSH credentials). The prompt includes the card id/title,
project id, landing branch, landing commit, landing strategy, main
checkout/worktree paths, and a fresh short-lived card-scoped board CLI
token minted after Done-time revocation so the follow-up can use
allowlisted board routes; the token still cannot approve cards, edit
landing fields, or answer a `landing-choice` (those remain human-only).
With the default `post_landing_session = existing`, the follow-up continues
the card's existing implementation session (`cards.session_id`) so the
agent keeps its full context; the board never silently creates a fresh
chat. If the card has no existing session, or the session is missing,
ended or otherwise unresumable, the outcome comment records a clear
`post-landing-agent` trouble step with the remedy (configure
`post_landing_session = fresh`), while the card remains landed and Done.
Setting `post_landing_session = fresh` is the explicit opt-in that opens a
new OpenCode session in the main checkout (assigning the card's agent/model
when set) for the follow-up. Both success and failure are logged as a
`post-landing-agent` step in the landing outcome comment; failures
(including the host OpenCode service being unavailable) are **non-fatal**
and never roll back or unland an already-completed landing.

`send_to_agent_on_failure` (default `false`) controls what happens when a
landing job fails. By default landing failures stay human-facing: the
failure comment is posted unsent (`sent_to_agent=0`), the card remains in
Review with `landing_status="failed"`, and a human decides what to do next
(the failure is safely retryable). When set to `true`, the board
automatically delivers the failure comment to the card's existing
implementer session using the same mechanics as the manual "Send to agent"
path — a fresh card-scoped board CLI token, pending attachments, the
failure step/remedy/steps/output prompt, the comment marked as sent, and a
Review card moved back to In Progress with review state cleared. It never
auto-sends needs-input prompts, successful landings, or non-fatal
post-landing failures. If the card has no usable session, the failure
comment is never lost and the card is not half-moved: it stays in Review
with `landing_status="failed"` and an actionable note explaining that the
auto-send was skipped.

`test_working_directory` (default `""`) controls where landing test/check
commands run: empty, `landing` or `worktree` runs them in the isolated
landing worktree (existing default); `main`/`main-checkout`/`project`
runs them in the main checkout; any other value is a directory path
(absolute, or relative to the main checkout), with `{main}` /
`{landing_worktree}` placeholders supported. The resolved directory is
logged in the test step and in the plan preview.

`dirty_main_policy` (default `block`) controls dirty files in the main
checkout that overlap the files changed by the landing commit: `block`
keeps the existing behaviour (the fast-forward refuses and landing fails
with a remedy); `stash` runs `git stash push -u` for **only** those
overlapping files before the fast-forward, preserving the user's work in
a stash named `board landing auto-stash for ticket <id8>` (restore with
`git stash pop`); `clean` discards **only** those overlapping dirty
tracked/untracked files before the fast-forward. Unrelated dirty files
in main are never stashed or discarded under any policy. Booleans
`auto_stash_dirty_main` / `auto_clean_dirty_main` are accepted as
aliases for `stash` / `clean`.

`custom_command` / `pr_command` (default `""`) define the explicit
project-defined shell command sequences for the `custom` and `pr-only`
strategies, dispatched to host OpenCode sessions in the main checkout
(300s timeout) instead of a built-in merge. They (and the
`post_landing_command` hook) receive stable env vars `BOARD_CARD_ID`,
`BOARD_CARD_ID8`, `BOARD_LANDING_BRANCH`, `BOARD_TICKET_BRANCH`,
`BOARD_MAIN_DIR`, `BOARD_TICKET_WORKTREE`, `BOARD_LANDING_COMMIT` and
`BOARD_LANDING_STRATEGY`: because the session shell request body accepts no
`env` field, the board propagates them in the shell command text using
shell-safe `export` assignments prefixed to the configured command (where
host `gh`/SSH credentials are available).
Preflight still runs (clean worktree, commits ahead, main on a branch);
no isolated landing worktree is created, the board never merges or
fast-forwards main, built-in test commands are reported as skipped (the
custom command owns its checks), and on success the card moves to Done
with `landing_commit` = the ticket HEAD and the command output tail
logged, followed by `post_landing_command`. Failure/timeout leaves the
card in Review with `landing_status="failed"` and a comment naming the
`custom-landing` step, exit status, output tail and remedy; approving
again retries the command, so external side effects (e.g. PR creation)
should be idempotent. `pr-only` uses `pr_command` when set, else
`custom_command`, else a built-in idempotent sequence that pushes the
ticket branch and creates a PR with `gh` only when one does not already
exist for that head branch. The default `pr-only` command requires `gh`
on the host PATH unless overridden via `pr_command`: the board container
image does not install `gh` nor carry host SSH credentials, so either set
`pr_command` explicitly to a command that works in that environment or use
a `custom` command / `post_landing_prompt` host agent follow-up (which runs
host-side via OpenCode where host `gh`/SSH credentials are available). A
`custom` strategy with no command fails clearly at the `custom-landing`
step.

**Merging plan preview (read-only):** `GET /api/cards/{id}/landing-preview`
(alias `/api/cards/{id}/landing-plan`) lazily resolves the same plan Approve
will execute — strategy, branch, worktree requirements/state, pre/post hooks,
effective test command(s) and working directory, custom/PR command,
dirty-main policy, and expected `steps` / `commands` — with no side effects
(no hooks run, no worktree created, no landing file written, no card/DB
mutation) using a dedicated short-lived bounded host session (never the card's
implementer session, cleaned up afterwards). Card/list JSON carries an
additive `landing_preview` field that is always null and never computes the
preview inline; the card drawer fetches the lazy preview endpoint for Review
cards before Approve. Like the other merging settings these fields are trusted local
content stored outside ticket worktrees and cannot be set by card-scoped
API tokens. The same coordinator action accepts partial updates and common
field aliases, for example:

```json
{"op":"update_project_settings","ticket_start":{"branch":"ticket","prompt":"commit","auto_finalize":"commit"},"landing":{"strategy":"squash","test_commands":["cargo test"]},"review":{"mode":"hybrid","reviewer_agent":"reviewer","max_rounds":2}}
```

`review` configures the per-project review workflow. The default `human`
mode keeps the existing human gate unchanged (no AI review runs). The
other modes run an AI reviewer when a card reaches **Review** (via the
coordinator tick; the card is claimed once so overlapping ticks do not
double-review):

- `human` (default): humans approve, request changes and interrupt; no
  reviewer session is created.
- `ai`: AI review replaces the human approval gate according to policy.
  An `approve` verdict starts the **normal serialized landing job**
  immediately when `auto_approve` is `true` (it still runs landing
  discovery/preflight/conflict policy/test gate — the reviewer never merges
  directly or rewrites the landing gate); with `auto_approve: false` the
  card stays in Review with the AI approval verdict for final human
  approval. A `request_changes` verdict auto-sends the feedback through the
  existing feedback-to-session path and returns the card to **In Progress**
  when `on_request_changes` is `auto` (bounded by `max_rounds` reviews —
  once the limit is reached the card stays in Review for a human). With
  `on_request_changes: "human"` it stays in Review for a human. A
  `needs_human` verdict leaves the card in Review with the verdict visible.
- `hybrid`: AI reviews first, but approval is **advisory**: an AI `approve`
  never starts landing; the card stays in human Review for final approval
  (human Approve/Request changes/Interrupt always remain available).
  `request_changes` follows `on_request_changes`/`max_rounds` exactly like
  `ai` mode.

Reviewer fields: `reviewer_agent` is the agent slug used for a fresh
reviewer session (defaults to the built-in `build` agent when unset), with
optional `reviewer_provider_id` + `reviewer_model` (+ `reviewer_variant`)
overriding the agent's model. `prompt` is an optional review prompt
template supporting `{{card_id}}`, `{{title}}`, `{{description}}`,
`{{transcript}}`, `{{diff}}`, `{{files}}`, `{{test_context}}`,
`{{context}}` and `{{verdict_instructions}}`; a plain template without
placeholders gets the card context and verdict instructions appended.
`context` is `transcript` (default: the reviewer prompt includes card
title/description, the card session transcript summary, changed files/diff
and test context) or `fresh` (fresh reviewer session with only card
title/description and the review prompt). `trigger` is `review` (default:
run automatically on entering Review).

The reviewer submits its structured verdict primarily through the
authenticated board tool: `board_review_verdict` (or the CLI
`board review-verdict <card-id> --verdict approve|request_changes|needs_human --feedback "..."`),
which POSTs `{"verdict": ..., "feedback": ...}` to
`POST /api/cards/{id}/review-verdict`. The reviewer session receives a
short-lived **review-scoped** token (not the implementer/card dispatch
token): it is bound to that card, review round and reviewer session, is
accepted only by `POST /api/cards/{id}/review-verdict` (it cannot edit
cards or comments, land, or call human-only approve/landing-choice
endpoints), and expires with the review timeout / overall cap and is
revoked when the review ends. The endpoint records the one-shot verdict
for the active round; a duplicate, stale/wrong-round, wrong-session or
expired submission is rejected (409/403/401). The reviewer may also
answer in streamed text (`REVIEW_VERDICT:
approve|request_changes|needs_human` plus `REVIEW_FEEDBACK: ...`; a JSON
object `{"verdict": ..., "feedback": ...}` is also accepted) as a
retained fallback, while tool submission is the primary path. The verdict
is posted as a Coordinator comment and audit fields are recorded on the
card (`review_status`, `review_verdict`, `review_feedback`, `review_agent`,
`review_provider_id`, `review_model`, `review_variant`,
`review_session_id`, `review_rounds`, `review_error`, `review_updated_at`,
plus a nested `review` object, an additive `review_session` object
(`id`/`session_id`, `status`, `verdict`, `feedback`, `agent`,
provider/model/variant, `round`/`rounds`, `error`, `updated_at`) and
`reviewer_*` aliases) and shown in the card UI. Card-scoped (implementer)
API tokens still cannot call human-only approve/landing-choice endpoints
or merge directly. Reviewer failure, timeout (`REVIEW_TIMEOUT_SECS`, an
idle/no-progress timeout reset by reviewer progress with an overall cap
of 10× the idle window, default 300) or a terminal review result with no
verdict (neither tool submission nor text fallback) marks the review
failed with `review_verdict: "needs_human"`, leaves the card in Review
and posts an actionable failure comment naming `board_review_verdict` /
`board review-verdict` so a human can take over.

AI review runs persist an owner and lease on the card (`review_owner`,
`review_lease_expires_at`): the nested `review` object exposes `owner`,
`lease_expires_at`, `age_secs` and a computed `stale` flag marking an
abandoned `reviewing` run. The board reconciles stale AI review rows left
by a dead board process on startup and on every coordinator tick: it
re-attaches a poller to a still-live reviewer session (`review_session_id`),
applies a persisted verdict submission or terminal review transcript verdict
after a board restart, or finalizes a missing/unavailable reviewer session as
`needs_human`/failed with an actionable error explaining how to retry.
Reconciliation never overwrites a human action (a review run on a card that
left Review or is landing clears its orphaned marker), and a human Approve
or any move out of Review clears the marker.

The card drawer's **Jump into reviewer session** action is shown whenever
a reviewer session id exists (reviewing, failed, `needs_human` and
approved reviews) with the reviewer agent/model/round in the header and
opens that session's transcript read-only in the shared session chat
viewer, so what the reviewer did, its tool calls and why it timed out or
failed stay inspectable. A missing or expired reviewer session is handled
gracefully: the transcript routes answer HTTP 404 `{expired:true}` (see
above), the viewer explains the session is unavailable, and the card keeps
its verdict and comments.

The coordinator can update review settings with the nested section or the
`update_review_settings` alias, for example:

```json
{"op":"update_review_settings","mode":"ai","reviewer_agent":"reviewer","auto_approve":false,"on_request_changes":"human","max_rounds":2}
```

**First-run landing setup:** the first approval in a project that has no
saved settings, no local `.opencode/landing.md`, no valid structured
AGENTS.md `## Landing` section and no recorded acknowledgement posts a
landing setup prompt once (as a landing outcome comment, never sent to the
agent) showing the discovered defaults/options and proceeding with them so
approval is not stuck. The project settings API also exposes
`GET /api/projects/{id}/landing-setup` (prompt state, acknowledgement and
discovered defaults) and `POST /api/projects/{id}/landing-setup` with
`{"use_defaults":true}` to record "use discovered defaults" directly. The
board UI routes the first Approve into the project settings modal (with a
first-approval note, including the Merging section), where **Save project
settings** approves the card or **Use defaults** proceeds with the
discovered defaults.
Acknowledgement persists once per project; later approvals do not
re-prompt, and settings stay editable from the project settings cog.

**First-run workflow setup (first Ready ticket):** the first time a ticket
in a project goes **Ready** (before dispatch/agent start), if any workflow
section is unconfigured and unacknowledged (no stored ticket-start policy,
no landing plan, or no review policy), the board surfaces a clear workflow
setup prompt once per project: a human-facing comment on that Ready card
("This project's ticket workflow isn't configured yet — choose how tickets
should start … land …, and be reviewed (…)") plus a visible banner in the
board UI. The prompt covers ticket start, landing, and review mode
(`human` by default, with AI/hybrid review options: reviewer agent/model,
request-changes behavior, auto-approve, human final gate). The banner
links to the project settings UI (ticket start + review + merging), and
both the banner and prompt offer an explicit **Use defaults** choice —
choosing defaults records human review as the acknowledged default, while
choosing AI/hybrid review configures the `review` project settings.
Dispatch still proceeds with the permissive defaults so the first ticket
is never blocked indefinitely. The prompt state is persisted
(`workflow_setup.prompted`) so later tickets do not re-prompt; choosing
settings or defaults persists `workflow_setup.acknowledged = true` once
per project. Each section is checked independently: a structured AGENTS.md
`## Landing` section or local landing config alone does **not** skip
onboarding for an unconfigured ticket-start or review policy. Projects
with every section configured (saved settings for each, with a structured
landing file counting only for landing) or explicitly
default-acknowledged are not prompted. The same state is exposed on
`GET /api/projects/{id}/workflow-setup` (aliased to the project settings
response, including `workflow_setup.review`,
`workflow_setup.review_configured` and `review_prompt_required`), and
`POST /api/projects/{id}/workflow-setup` accepts `{"use_defaults":true}`
or ticket-start/landing/review settings fields;
`POST /api/projects/{id}/landing-setup` with `{"use_defaults":true}` also
acknowledges the workflow prompt. Settings remain editable later from
project settings.

**First-review handoff:** when the first card in a project reaches
**Review** (finished-session handoff or a manual move) and no review
policy has been configured or acknowledged, the board posts a one-time,
human-facing setup prompt on that card (never sent to the agent)
explaining the default human review gate and offering AI/hybrid review
configuration (reviewer agent/model, request-changes behavior,
auto-approve/human final gate), with an explicit **Use defaults (human
review)** choice (`POST /api/projects/{id}/workflow-setup` with
`{"use_defaults":true}`, also accepted on the aliased
`POST /api/projects/{id}/review-setup`). The acknowledgement persists once
per project (`review_setup.acknowledged`) and never re-prompts; projects
that already configured AI/hybrid review (or acknowledged human-review
defaults) are not prompted. The card simply waits in Review as usual —
showing the prompt never auto-approves anything.

### Landing follows the project's settings and AGENTS.md

Approving a card with a worktree does not run a hardcoded board recipe.
The serialized landing job first resolves **per-project merging settings in
the board** (`projects.settings_json`, edited via the API/UI or the
coordinator action above) — these are canonical and take precedence over
files, are stored outside the ticket worktree, and cannot be rewritten by a
ticket branch. Otherwise it discovers the landing plan in this precedence
order:

1. **Per-project merging settings in the board** (`projects.settings_json`,
   the canonical config; see above).
2. **Local `.opencode/landing.md` in the main checkout** — landing is a
   local board workflow, so the board keeps it as local state in the
   project directory (same structured keys as below, no heading
   required). It is read via the host OpenCode V2 file API from the main
   checkout only, never from a ticket worktree, and is not committed as
   part of a landed branch (consider gitignoring it). You, the
   coordinator, or the board itself (below) can create/update it. On
   first approval, a legacy main-checkout `.opencode/landing.md` is
   imported one-time into `projects.settings_json` merging settings
   (settings remain canonical; the importing run still executes the
   discovered local plan).
3. **Structured `## Landing` section in AGENTS.md** (behaviour unchanged
   when present and unambiguous).
4. **Inferred plan** from the whole project guidance (authoritative
   AGENTS.md plus main-checkout `docs/releasing.md` /
   `.opencode/memory.md` when present) when exactly one strategy and a
   test gate are discernible — e.g. a project documenting
   `make engine-test` and "land by rebase and fast-forward, never a
   merge commit" lands by `rebase-ff`, not a naive merge default. The
   inference is logged on the card with its evidence and commands —
   never silently — and after a successful landing the agreed plan is
   written via the host write API to the local `.opencode/landing.md` in
   main only, so the next approval is deterministic.
5. **Ask you.** When none of the above is confident (conflicting
   strategies, no discernible test command, nothing to infer from),
   approval posts a "needs your decision" comment, sets
   `landing_status="needs-input"`, and offers merge / squash /
   rebase-ff / mark-done-only / custom / pr-only / cancel in the card
   drawer (or `POST /api/cards/{id}/landing-choice`, which also accepts
   `custom_command` / `pr_command`). Your choice is persisted via the
   host write API to the local file and to board project settings (main
   checkout only for the file) and landing starts with it; cancel clears
   the pill. Genuinely conflicting instructions are surfaced and asked,
   never silently guessed.

**Host file API transport for landing guidance.** Landing guidance files
are read and written through the host OpenCode V2 **file API** —
`GET /api/fs/read/{path}?location[directory]=...` and
`POST /api/experimental/fs/write?location[directory]=...&path=...` — never
with container-side `std::fs`. That covers main-checkout `AGENTS.md`
discovery (the ticket-worktree `AGENTS.md` is read only as a fallback when
main has none), the local `.opencode/landing.md` read/write, and the
main-only inference supplements (`docs/releasing.md` and
`.opencode/memory.md`). The host OpenCode V2 service must expose these file
API routes for landing discovery, preview and persistence (with the host
bridge `board host-op` `fs_read_text`/`fs_write_text` as a fallback);
landing guidance does not depend on a project-directory mount in the board
container.

**First-run landing setup:** the first approval in a project that has no
saved settings, no local `.opencode/landing.md` (read via the host OpenCode
V2 file API), no valid structured AGENTS.md `## Landing` section and no
recorded acknowledgement posts a landing setup prompt once (not sent to the
agent) showing the discovered defaults/options and proceeding with them so
approval is not stuck. The
board UI routes the first Approve into the project settings modal (with a
first-approval note), where "Save project settings" approves the card or
"Use defaults" proceeds with the discovered defaults;
`POST /api/projects/{id}/landing-setup` with `{"use_defaults":true}`
records the acknowledgement directly. The acknowledgement persists once
per project, later approvals do not re-prompt, and settings stay editable
from project settings. The main checkout remains authoritative and a
ticket cannot rewrite its own landing gate.

The structured keys (this repository's own `AGENTS.md` §11 is the
canonical AGENTS.md example):

```markdown
## Landing
- strategy: merge
- test-command: cargo test
- conflict-policy: additive changes resolve as a union, keeping both sides when safe
```

- `strategy:` is `merge` (a `--no-ff` merge commit), `squash` (one
  squashed commit), `rebase-ff` (ticket commits rebased onto main in
  the isolated worktree, tests run, then main fast-forwards — linear
  history), `mark-done-only` (approval alone moves the card to Done: no
  merge and no test commands run, with any listed commands reported as
  skipped), `custom` (run an explicit `custom-command:` sequence instead
  of merging), or `pr-only` (run a PR-creating `pr-command:` sequence
  instead of merging; default pushes the ticket branch and opens a PR
  idempotently). It defaults to `merge` when a plan lists test-command(s)
  but no strategy. `custom-command:` / `pr-command:` may repeat and are
  joined as a multiline shell sequence; project-settings
  `custom_command` / `pr_command` take precedence when saved settings
  configure the plan.
- `test-command:` may repeat; the commands are dispatched in order through
  the real OpenCode **v2.4.5** session shell API
  (`POST /api/session/{sessionID}/shell` with only optional `id` and
  required `command` in the body, `additionalProperties: false`; returns
  `204 No Content`; runs in the target session's working directory) to the
  implementer's existing card session when it still exists and is usable
  (otherwise a short-lived host OpenCode session) in an isolated landing
  worktree (or `test_working_directory`) before the merge/squash commit lands
  (after the rebase, for `rebase-ff`), with the same board env vars as custom
  commands and a bounded timeout. Because the session shell takes no `cwd`
  field, the board creates the short-lived session in the required working
  directory or moves/repoints the reused implementer session there so its
  session working directory equals the command cwd; the structured result is
  read from the session shell message (`shellID`, `status` running/exited/
  timeout/killed, `exit`, merged output) and/or `GET /api/shell/{id}` plus
  `/api/shell/{id}/output`, polled until terminal within the configured
  timeout using a dedicated client (not the shared 15s request client), so
  long-running landing tests up to the 1800s default timeout complete.
  Approval/landing commands (`pre_landing_command`, test commands,
  `custom_command`/`pr_command`, and `post_landing_command`) reuse the usable
  implementer session or fall back to a short-lived session if it is
  archived/deleted or stays busy/running a turn/waiting on a permission or
  question; `post_landing_command` runs in the main checkout with the same
  routing (always preferring the implementer session if it exists by then,
  never a permanent dedicated post session), keeps non-fatal logged-only
  failure/timeout behavior, and works after Done revokes card tokens because
  it uses the host OpenCode service/API rather than a card token. Short-lived
  fallback sessions are created in the required working directory with the
  configured shell-capable agent, cleaned up after the result, and never
  increment card attempts; each step logs the executing OpenCode session id
  and shell id plus whether it was the implementer session or a short-lived
  fallback (with the fallback reason), the command working directory, exit
  status and output tail. A plan listing no test-command falls back to the
  board's `LANDING_TEST_COMMAND` env var (logged as a step on the card). The
  host OpenCode version must support the V2 session shell API
  (`/api/session/{sessionID}/shell`); a missing API or non-2xx shell API
  response fails closed with an actionable shell API error and is never
  bypassed through a subagent, Code Mode `fetch`, plugin host shell, or
  container `sh -c`.
- `conflict-policy:` is free text quoted on the card when a merge
  conflict aborts landing, alongside the conflicted file list.

The scheduler/coordinator surfaces the saved `ticket_start`, `landing` and
`review` settings in its context and onboarding prompt, and can update them
with the `update_project_settings` action (or `update_review_settings` for
review only); no hand-editing of files is required.
Landing preflight itself still runs in the isolated landing worktree with
the discovered/configured test-command(s), and failures are surfaced there.

The **main checkout** is authoritative throughout (the ticket-worktree
AGENTS.md copy is used only when main has none; the local file and
inference supplements are main-only), so a ticket cannot rewrite its
own landing gate. Prose around the keys stays prose for
agents/humans; the board executes only structured plans or explicitly
logged inferences. (A card with no worktree keeps the pre-landing
behaviour: Approve simply moves it to Done.)

Landing then preflights step by step — ticket worktree **clean**
(staged/uncommitted worktree changes are named at the
`preflight-ticket-worktree` step unless the configured
`require_clean_worktree` is false) → ticket branch ahead of its
merge-base (unless configured `require_commits_ahead` is false) → main
checkout on a branch (unrelated dirty
files in main never block; dirty *overlapping* files refuse the final
fast-forward by default, or are handled by `dirty_main_policy=
stash`/`clean`) — merges or squashes `--no-commit` (or rebases detached
for `rebase-ff`) in the isolated landing worktree (stale bases merge
as-is for merge/squash, with no automatic rebase), runs the
test gate (in the isolated worktree or `test_working_directory`),
commits, fast-forwards main if it has not moved, and then runs
`post_landing_command` host-side (non-fatal failure logged with output
tail). Cards
land one at a time in approval order (the same serialized
`landing_lock` as before). Every outcome comment on the card lists the
landing steps followed, the commands run, and the result; any failure
names the failing step and its remedy, leaves the card in Review with
`landing_status="failed"`, leaves main untouched, and is safely
retryable by fixing the named precondition and approving again.
Unconfident discovery is not a failure: it leaves
`landing_status="needs-input"` until you answer (or write the local
file and re-approve).

Security: a project's AGENTS.md and local landing file are already
trusted project/local content that agents follow, and workflow commands
run in the host OpenCode session through the OpenCode session shell API
(`POST /api/session/{sessionID}/shell`, body `{id?, command}` only, `204 No
Content`, running in the session's working directory) in the isolated
landing worktree (or configured working directory) — treat them as trusted
code. The board never runs these
commands with `sh -c` in its container, and reads the structured outcome
from the session shell message or `GET /api/shell/{id}` plus
`/api/shell/{id}/output` (status/exit/output) within the configured timeout
(including long-running 1800s landing tests) rather than trusting free-form
assistant prose; plugin workflow tools and per-run callbacks are not
required. They never bypass board auth, API-token
scopes (card-scoped tokens still cannot approve, set landing fields,
or answer a landing choice — that endpoint is human-only), the
serialized landing lock, or the human Approve click that starts
landing.

### When landing fails but the work landed anyway

Automatic landing can fail (merge conflict, dirty overlapping files in
main, a failing landing test, main moving underneath it) while the work
still ends up in main through another commit — merged or cherry-picked
by hand, or fixed up and landed directly. The card then sits in Review
with a red **Merge failed** pill even though it is done.

The coordinator (orchestrator) chat can correct the pill:
`mark_landed{card_id, landing_commit?, landing_branch?, reason?}` — or
the generic `update_landing_status{card_id, landing_status, ...}` with
`landing_status` `"landed"`, `"failed"` or `null` (clear) — flips the
pill, records the other commit/branch, posts a *Marked landed* outcome
comment, and (for `landed`) moves the card to **Done** and revokes its
API tokens, exactly like a successful automatic landing. The same
fields ride along on `update_card{..., landing_status, landing_commit?,
landing_branch?}`. The coordinator prompt shows each card's
`landing_status`/`landing_commit` when set, so it can see a failed pill
without being told.

Outside chat, `PATCH /api/cards/{id}` accepts `landing_status`
(`landed`|`failed`|`null`; `"landing"` is owned by the running landing
job and is rejected), `landing_commit` and `landing_branch`, and the
CLI exposes it as `board mark-landed <id> --commit <hash> [--branch
<branch>] [--reason <text>]` and `board update <id> --landing-status
landed|failed|clear [--landing-commit <hash>] [--landing-branch
<branch>]`. Manual landing updates are refused while a landing job is
in flight. Because the pill is landing bookkeeping rather than card
content, card-scoped dispatch tokens cannot set these fields (`403`) —
only cookie users and the project-scoped coordinator token can.

### Markdown checklists in card descriptions

Card descriptions support GitHub-style task lists (`- [ ]` / `- [x]`, also
`*`/`+` bullets and indented items; items inside fenced code blocks are
ignored):

- The card drawer description editor has **Write** and **Preview** tabs.
  The preview reuses the session viewer's markdown-lite renderer (which
  escapes HTML first) and renders each task-list item with a **clickable
  checkbox** that persists the change back into the saved Markdown
  description (via `PATCH /api/cards/{id}` with the edited description, or
  `POST /api/cards/{id}/checklist/toggle` with `{index, checked}` when
  there are no unsaved edits).
- The card face shows checklist progress (e.g. `☑ 2/5`) when the
  description contains task-list items. Card JSON also carries
  `checklist_done` / `checklist_total` and a `checklist` object with the
  per-item state.
- The card face shows only a short escaped Markdown preview of the
  description (bounded to about 300 characters / four lines with a clean
  ellipsis; long words and code wrap instead of overflowing). The complete
  saved description is unchanged in storage/API and remains visible and
  editable in the card drawer.
- When a dispatched card's description contains a checklist, the dispatch
  prompt tells the agent to tick each item off (`- [ ]` → `- [x]`) as it
  completes it — via a `board update` CLI if one is available in the
  agent's environment, otherwise by reporting completed items in a
  session prompt follow-up so they can be ticked off on the board.

### Board columns: rename, reorder, collapse

Each column header in a project board has quick controls (hidden in the
All-projects view, whose columns are synthetic):

- **Rename** (✎, or `PATCH /api/lists/{id}` with `{name}`) changes the
  column's display name only. The column's `kind` never changes — any
  `kind` in the payload is ignored — so coordinator semantics keyed on
  kind (dispatch from Ready, review gate, landing, ...) keep working
  whatever a column is called.
- **Reorder** (‹ › buttons, or `PATCH /api/lists/{id}` with `{position}`)
  swaps the column's `position` with its neighbour; board display order
  follows list position. Both fields may be sent together; empty names
  and non-numeric positions are rejected with `400`.
- **Collapse** (▾/▸) folds a column into a narrow vertical rail (name and
  card count only). Collapsed state is a per-browser preference stored in
  `localStorage`, not board data.

A card whose agent session is running — card JSON `session_running: true`,
i.e. a session is assigned and the card is in the In Progress list —
shows an animated accent border (plus a `● running` badge) on the board.
Under `prefers-reduced-motion` the animation is disabled and a static
accent border remains instead.

### Attachments (image uploads)

Cards can carry image attachments, in both directions:

- **Board user → agent.** In the card drawer, the **Attachments** section
  accepts images via the file picker, by dragging & dropping files onto
  the section, or by pasting an image into the comment box. Attach an
  image to a Backlog/Ready card and, when the card is dispatched, the
  prompt lists each unsent attachment (filename, content type, size, id)
  with a `board download <card-id> <attachment-id> <output-path>`
  instruction so the agent can save it into its worktree and read/view
  it. Attachments added later ride along with the next non-manual
  follow-up prompt (Request changes or "Send to agent" on a comment)
  and are marked sent only once that prompt is delivered — a failed
  dispatch leaves them unsent for the retry. Manual session-chat
  messages are sent verbatim (only what the user typed, no board
  context), so they do not mention pending card attachments; attach
  files in the session composer instead if you want them with that
  message, or they will ride the next request-changes / send-to-agent
  prompt. Cards with
  attachments show a 🖼 count badge on the board face.
- **Agent → board.** Agents upload screenshots/results with
  `board upload <card-id> <path>` (see the
  [Agent `board` CLI](#agent-board-cli)); thumbnails then appear in the
  drawer's Attachments section for the human reviewer.

Rules (enforced server-side): PNG, JPEG, GIF and WebP only — the content
type is verified against the file's magic bytes, so a renamed executable
or an SVG is rejected (400) — up to 10 MiB per image (413 beyond that).
Images are stored as BLOBs in the `card_attachments` table (migration
`0016`), keyed to the card (deleted with it). Downloads are served as
attachments with `X-Content-Type-Options: nosniff` and a sandboxing
`Content-Security-Policy`, so stored bytes cannot execute in the board
origin. Agent (`board` CLI) tokens may upload/list/download within
their own project (cross-project is 403) but may not delete attachments.

API: `POST /api/cards/{id}/attachments` (JSON
`{filename, content_type, data_base64}` — a `data:` URL also works — or
a raw image body with `?filename=`), `GET
/api/cards/{id}/attachments` (metadata list),
`GET /api/cards/{id}/attachments/{attachmentId}` (bytes), and
`DELETE /api/cards/{id}/attachments/{attachmentId}` (cookie users).
Card JSON additionally carries `attachments` (metadata, no bytes) and
`attachment_count`.

### Card links

Cards can be linked to other cards in the same project with an arbitrary
non-empty **relation label** — for example `ABC-123 blocks ABC-345` or
`ABC-345 superseded-by ABC-123` (free-form labels such as `blocks`,
`depends on`, `superseded-by` or `related to` are not a fixed enum). A link
is directed from the source card to the target, but it is viewable from
**either side**: opening either card shows the link with its `direction`
(`outgoing` or `incoming`), the linked card's status (title, ticket key,
list kind) and a clickable jump to that card. Self-links and cross-project
targets are rejected (self-link `400`, unknown or cross-project target
`404`), an exact duplicate `(source, target, relation)` is rejected (`409`),
and a link whose other card row is missing is still returned with
`missing: true`.

- **UI:** the card drawer's links section lists a card's links and lets you
  add one (target ticket key or card id + relation) or remove it. Cards with
  links show a links badge (`.card-links-badge`) on the board face.
- **CLI:** `board links <card-id>`,
  `board link <card-id> <target> --relation <relation>`, and
  `board unlink <card-id> <link-id>`.
- **API:** `GET /api/cards/{id}/links` lists a card's links,
  `POST /api/cards/{id}/links` creates one from `{relation, target}` (where
  `target` is a card id or case-insensitive ticket key), and
  `DELETE /api/cards/{id}/links/{link_id}` removes one from either involved
  card. Card JSON and board JSON carry an additive `links` array whose
  entries include `id`, `project_id`, `source_card_id`, `target_card_id`,
  `relation`, `created_by`, `created_at`, `direction`, `card_id` (the other
  card), `ticket_key`, `title`, `list_kind`, `list_name`, `status` and
  `missing`.
- **Agents/coordinator:** dispatch prompts append a `Card links:` section
  with each link's relation, direction and linked card status when the card
  has links; coordinator snapshot cards carry a compact `links` array (so
  linked-card context survives into chats, including Done and missing
  targets); coordinator chat `link_cards` / `unlink_cards` board-actions
  create and remove links; and the optional plugin exposes
  `board_list_links`, `board_create_link` and `board_delete_link` tools
  (with the CLI as fallback).

## Agents

Agents are defined **only** by OpenCode agent files — the board is never
a second source of truth and never creates, edits, renders, or deletes an
agent definition:

```
<project-directory>/.opencode/agents/<slug>.md
```

with front matter for `description`, `mode`, `model`
(`provider/model#variant`), `color`, `steps` and `permission:`/`permissions:`
(the fine-grained permissions live there, in the file — there is no board
permission preset), followed by the system prompt as the body. Slugs are
the file names: lowercase `[a-z0-9_-]` starting with a letter or digit,
unique per project. The board keeps a read-model cache of the files for
the dispatch picker and per-card assignment: listing agents, the Agents
panel's **Sync agents** button, `board agent sync`, and every coordinator
dispatch tick re-ingest the files into that cache (a file edit is
reflected on the next sync with the same agent id; a deleted file keeps
its row as `orphaned: true`; a malformed file is reported in
`agent_files` without breaking the list). Listing/syncing never writes an
agent file. Local-only definitions (e.g. a gitignored `.opencode/`) are
copied into ticket worktrees at dispatch so the dispatched session sees
exactly the agent you defined; OpenCode built-in/global agents are
discovered upstream (never copied verbatim into a project) and can be
assigned to a card by slug like any other agent. OpenCode's built-in
agents (`build`, `plan`, `general`, `explore`) are listed alongside
custom ones. Agents whose front matter sets `mode: subagent` are excluded
from board dispatch candidates (they are not auto-picked or used as a
configured default at dispatch, though they remain listed/assignable).

The Agents panel is a read-only directory (slug, description, mode,
model, source file path, orphaned badge) — there is deliberately no
in-browser file editor and no create/edit/clone/delete forms: edit the
`.md` file in your editor/OpenCode, then Sync. The former board write
paths are permanent `410 Gone` stubs for humans and are not reachable by
API tokens at all (`403`):

| Former path | End state |
| --- | --- |
| `POST /api/projects/{id}/agents` | `410` stub |
| `POST /api/projects/{id}/agents/from-opencode` | `410` stub (globals are discovered, not imported) |
| `POST /api/projects/{id}/agents/{agentId}/clone` | `410` stub |
| `PATCH`/`DELETE /api/projects/{id}/agents/{agentId}` | `410` stub |
| coordinator-chat `create_agent` board-action | per-action error pointing at `.opencode/agents/*.md` |
| `board agent create` | refused locally (exit 2, no API call) |
| `board agent sync <files>` / `--from-opencode` | refused locally; bare `board agent sync` re-ingests the files (`POST /api/projects/{id}/agents/sync`, allowed for API tokens) |

The import/directory list (`opencode_agents` from
`GET /api/projects/{id}/agents`, also served raw by
`GET /api/projects/{id}/opencode/agents`) is scoped to the project
directory: the board sends the host's `x-opencode-directory` header (the
host API has no query-parameter scoping for `/api/agent`), so agents
defined in `<project>/.opencode/agents/*.md` appear next to the
host-global ones, de-duplicated by slug against the project's
file-defined agents. Assigning a global agent to a card by slug
materialises only the board's read-model row for it — no file is created
in the project.

The composer's @-mention picker reads project skills from
`GET /api/projects/{id}/opencode/skills`, which proxies upstream
`GET /api/skill` with the same `x-opencode-directory` header and answers
an empty `{"data":[]}` when the upstream skill API is absent (404 or empty
body). Suggestions are ordered skills → agents → files with a right-aligned
`skill`/`agent`/`file` type tag, and agents are de-duplicated by name.

### Example: configuring TDD agents

TDD agents are ordinary file-defined agents — the board has no special
TDD mode. A common setup is a small trio of subagent files, one per phase
of the red → green → refactor loop (see this repo's `AGENTS.md` §7 for the
workflow the prompts can point at):

- `.opencode/agents/tdd-tester.md` — RED phase: writes exactly one failing
  test that encodes the requested behaviour, runs it, and reports the
  failure. It must not change implementation code.
- `.opencode/agents/tdd-implementer.md` — GREEN phase: writes the minimum
  implementation that turns the failing test (and only it) green.
- `.opencode/agents/tdd-reviewer.md` — REFACTOR phase: cleans up code and
  tests with the suite staying green, and re-runs the full suite.

Each file is just front matter plus a system prompt, e.g.:

```markdown
---
description: RED phase - writes a failing test first and reports the exact failure
mode: subagent
model: provider/model
max_concurrent: 1
---

You are the RED phase of a strict TDD loop. You write tests only.
Add exactly one failing integration test following the project's
harness conventions, run the narrowest test command, confirm it fails
for the right reason (an assertion failure showing the missing
behaviour), and report the test path, command and failure verbatim.
Never weaken, skip, or "fix" a test to make it pass.
```

Create the files in the project (the board never writes them), click
**Sync agents**, and the trio appears in the Agents panel and the card
assignment pickers like any other agent: pin `tdd-tester` (or an
orchestrator agent whose prompt delegates tester → implementer →
reviewer) on a card, or let the coordinator dispatch pick among your
custom agents under the [default-agent rules](#how-the-coordinator-works).
Permissions belong in the file front matter (`permission:`/`permissions:`),
so a RED agent can be given a read/test-only profile there. OpenCode
v2.4.5's session shell API does not enforce those file permission entries
for workflow shell commands (`pre_worktree_command`, landing hooks/tests),
so they execute in the host session directly without extra agent permission
configuration.

## Agent `board` CLI

Agents working on a card can manage the board themselves with a small,
zero-dependency Python CLI (standard library only) instead of needing MCP.
The script lives at `tools/board` in this repository; install it once on
the host where OpenCode runs agents:

```sh
install -m 0755 tools/board ~/.local/bin/board
# make sure ~/.local/bin is on PATH, then check:
board --help
```

### How agents authenticate

When the coordinator dispatches a card it mints an **ephemeral per-session
token** for that card's session and puts it in the dispatch prompt together
with `BOARD_URL` and usage instructions, e.g.:

```
BOARD_TOKEN=<token> BOARD_URL=http://127.0.0.1:8787 board move <card-id> review
```

The token is delivered in the prompt text — not via the session
environment, because OpenCode's session-environment endpoint replaces the
whole shell environment — so every example prefixes the invocation.
Properties of these tokens:

- Stored **hashed** (SHA-256) in the `api_tokens` table; the plaintext only
  ever appears in the prompt sent to the owning session.
- **Scoped to the card's project + session**: a token can only touch its
  own project (cross-project use is `403`), and only on the card/board/
  comment/link endpoints the CLI needs (plus the agent list used for slug
  resolution). The only delete route a token may use is unlinking a card
  link (`DELETE /api/cards/{id}/links/{link_id}`, `board unlink`); tokens
  cannot delete cards/comments/agents or link other projects' cards, and
  cannot use privileged surfaces (user management, coordinator tick,
  session transcripts, …). Agent creation/import is reserved for the
  project-scoped coordinator-session token (`card_id NULL`) and is `403`
  for card-scoped dispatch tokens.
- **Ephemeral**: expires after 24 hours, is **revoked as soon as its card
  reaches Done or Blocked** (and when its session is interrupted), and is
  **reused by non-manual follow-ups** — request-changes and a sent card
  comment keep the still-valid token and do not repeat the CLI/board-context
  block. A fresh token (revoking the old one) is minted only when the token
  expired/was revoked or pending attachments need `board download`
  commands. Manual session-chat prompts are sent verbatim with no
  board context appended (the agent keeps using its current token).
  Expired/revoked/unknown tokens get `401`.

Because the token is project-scoped, the CLI needs only `BOARD_TOKEN` and
`BOARD_URL` — it discovers its project from the server. (`--project <id>` /
`BOARD_PROJECT_ID` are optional overrides.)

### Usage

```sh
export BOARD_TOKEN=...            # per invocation is fine too (see above)
export BOARD_URL=http://127.0.0.1:8787

board list                        # all cards in the token's project (JSON)
board list --list-kind ready      # only cards in one list kind
board get <card-id>
board create --title "Follow-up" --list-kind backlog \
             --priority high --labels cli,agents --description "..." \
             --model anthropic/claude-sonnet-5#high
board update <card-id> --title "..." --description "..." \
             --priority medium --labels cli --model provider/model
board update <card-id> --landing-status landed|failed|clear \
             --landing-commit <hash> --landing-branch <branch>
board mark-landed <card-id> --commit <hash> [--branch <branch>] [--reason <text>]
board review-verdict <card-id> --verdict approve|request_changes|needs_human \
             --feedback "..."    # AI reviewer verdict (review-scoped token; --reason alias)
board move <card-id> review       # backlog|ready|in_progress|review|done|blocked
board assign <card-id> <agent-slug>
board assign-model <card-id> <provider/model[#variant]>
board assign-model <card-id> --clear-model   # back to the agent/default model
board agent list                        # agents + upstream OpenCode agents (JSON)
board agent sync                        # re-read .opencode/agents/*.md into the board
board comment <card-id> "Outcome: ..."
board upload <card-id> screenshot.png   # image attachments (alias: attach)
board attachments <card-id>             # list a card's attachments
board download <card-id> <attachment-id> screenshot.png
board links <card-id>                   # card links (both directions)
board link <card-id> <target> --relation blocks
board unlink <card-id> <link-id>
board wait <other-card-id> --timeout 600
```

All commands except `wait` print the resulting card/comment as JSON and
exit `1` (with the server's `HTTP <status>: <error>` on stderr) on failure.
Comment your outcome *before* moving a card to Done/Blocked — its token is
revoked on arrival there.

`board wait <id>` polls until the card reaches **Review**, **Done**, or
**Blocked**, then exits with a code encoding the outcome, so shell scripts
can branch on it:

| Exit code | Meaning |
| --- | --- |
| `0` | card reached **Review** |
| `2` | card reached **Done** |
| `3` | card reached **Blocked** |
| `124` | `--timeout` elapsed first |
| `1` | error (including `401` expired/revoked token, `403`, network) |

## OpenCode plugin (optional)

An OpenCode V2 plugin exposes native `board_*` tools
(`board_list_cards`, `board_get_card`, `board_create_card`,
`board_update_card`, `board_move_card`, `board_comment_card`,
`board_assign_card`, `board_list_links`, `board_create_link`,
`board_delete_link`, `board_list_attachments`, `board_upload_attachment`,
`board_download_attachment`, `board_wait`, `board_review_verdict`,
`board_status`), the optional legacy host workflow tools
`board_run_workflow_command` / `board_report_workflow_command`, a read-only
`/board` command, and an embedded `opencode-board` skill for cards dispatched
by the board. It is a thin client
for the existing HTTP API (source in `plugin/`): it reuses the per-card token
already in the dispatch prompt — there is deliberately no token/password
config option — and it does **not** launch, stop, or manage the board server.
The board and `board` CLI work unchanged without the plugin, and the CLI
remains the fallback. **Project workflow shell commands**
(`pre_worktree_command`, `pre_landing_command`, `post_landing_command`,
landing `test_commands`, `custom_command` / `pr_command`) do **not** require
the plugin: they execute through the host OpenCode session shell API
(`POST /api/session/{sessionID}/shell` with only optional `id` and required
`command` in the body, returning `204 No Content` and running in the
session's working directory; requires a V2 OpenCode version, v2.4.5+, with
session shell support) inside the session. The board reconciles each
command's working directory by creating/moving the target session there,
propagates `BOARD_*` vars in the command text via `export` assignments, and
polls the session shell message or `GET /api/shell/{id}` +
`/api/shell/{id}/output` for the structured result within the configured
timeout (including long-running 1800s landing tests). The board fails closed
with an actionable shell API/version error if the endpoint is missing or
returns a non-2xx response (including HTTP 403) — there is no container
`sh -c` fallback and no subagent/Code Mode workaround. OpenCode v2.4.5's
session shell API does not enforce agent-file permission entries for these
commands. Host-side landing plumbing (preflight git
queries, isolated worktree add/remove, merge/squash/rebase-ff, conflict
inspection/abort, commit, dirty-main stash/clean, fast-forward, and cleanup)
and ticket-start branch preparation (`ensure_ticket_branch` / ticket-start
branch checkout) run through deterministic host operations executed via the
same OpenCode session shell API (`board host-op <operation> --args-json ...`
from the host `board` CLI): the board uses host-returned path strings and
fails closed with an actionable error if the host OpenCode V2 session shell
API is unavailable or the host `board` CLI with `host-op` support is missing
from the host PATH, with no container git/fs fallback. Landing setup/onboarding
discovery and landing guidance file reads/writes use the host OpenCode V2
**file API** with the host bridge (`board host-op` `fs_read_text` /
`fs_write_text`) as fallback — never container-side `std::fs`. Landing preview is computed lazily only by
`GET /api/cards/{id}/landing-preview` using a dedicated short-lived bounded
host session (never the card's implementer session) and cleaned up
afterwards; card/list JSON's additive `landing_preview` stays null (see
[`docs/opencode-plugin.md`](docs/opencode-plugin.md)). All other board and
`board` CLI features work unchanged without the plugin.
**Host git/filesystem access** uses the host bridge, not a model prompt:
with `BOARD_HOST_BRIDGE=opencode` (the production default) the board never
touches host project/worktree paths itself; it runs fixed deterministic
`board host-op <operation> --args-json <json>` commands through the OpenCode
session shell API in a host OpenCode session (reusing a usable session or
creating a short-lived one). The host `board` CLI executes git via argument
arrays with no shell and deterministic filesystem/agent/project operations on
absolute paths, printing structured JSON. A timeout interrupts/removes the
temporary host session, so landing is safely retryable; there is no plugin
callback tool and no per-run callback token. The host `board` CLI with
`host-op` support (`tools/board`) must be on the host PATH.
Project list/board JSON reads the persisted `projects.is_git` value (set
once on project create and from OpenCode's `vcs` metadata on sync), so
loading projects never dispatches a host probe session per project.
Project list/board serialization is also SQLite-only: host-file
workflow/landing discovery is deferred (`workflow_setup.discovery_pending`
is true with `configured_unknown`, `landing_configured_unknown`,
`needs_setup_unknown`, and `prompt_required_unknown` flags) until the
project settings or workflow-setup endpoint is requested; that explicit
endpoint runs the discovery once and shares it between `landing_setup` and
`workflow_setup`. A browser refresh requests `GET /api/projects` once,
reuses the stored project payload for initial selection/settings, starts
independent startup loaders concurrently, and shares provider/model
loading with coordinator-chat settings. Pending-question and permission
inbox listings only probe non-Done card sessions (plus the permission
per-session fallback when a location-scoped fetch fails), so refresh work
does not scale with completed-card history.
`GET /api/projects/{id}/agents` mirrors OpenCode's agent catalog without
dispatching host file operations either; the explicit `POST …/agents/sync`
path runs the host file fallback and orphan reconciliation.

Two modes: **plugin + a separately running board server** (required — the
server stays a Docker Compose / `cargo run` task, and native tools work in
board-dispatched sessions), versus **plugin alone** (tools return an
actionable “no board credentials” error and `/board` explains why, until a
board-dispatch token exists in that session).

Install (default, auto-updating canary from `main`; restart OpenCode after
installing, then confirm with `opencode plugin list`):
```sh
opencode plugin add 'github:fayaaz/opencode-board#main::path:plugin'
```

Pinned release (`plugin-vX.Y.Z` tags; stays pinned until
`opencode plugin update`):
```sh
opencode plugin add 'github:fayaaz/opencode-board#plugin-v0.1.0::path:plugin'
```

Full procedure — prerequisites (OpenCode V2 only, board server already
running), global vs project config, restart step, verification
(`opencode plugin list` shows `opencode-board`; `/board` and one `board_*`
tool in a dispatched session), update/uninstall, troubleshooting, and a
copy-paste AGENTS.md/prompt snippet for agents:
[`docs/opencode-plugin-install.md`](docs/opencode-plugin-install.md).
Packaging, the exact install/update commands, file layout, versioning, the
maintainer release process, and scope are specified in
[`docs/opencode-plugin.md`](docs/opencode-plugin.md); the package summary is in
[`plugin/README.md`](plugin/README.md). Run the plugin tests with
`bun test plugin` from the repository root, and typecheck with
`cd plugin && bun install && bun run typecheck`.
## Security notes

- **LAN only, plain HTTP.** The board is served over unencrypted HTTP and
  binds on all host interfaces on its listen port (`PORT`, from
  `BOARD_PORT`, default 8787). Anyone on the LAN can
  reach the login/bootstrap page. Do not expose it to the internet; put it
  behind a TLS-terminating proxy/reverse proxy if you need remote access.
  Session cookies are `HttpOnly; SameSite=Lax` (30-day `Max-Age`, tokens
  stored hashed), but are not `Secure` unless the app is run with
  `COOKIE_SECURE=true` (not set by the default compose file).
- **First-user bootstrap is first-come-first-served.** Until an admin exists,
  any unauthenticated visitor can claim the board. Bootstrap right after
  `docker compose up`.
- **OpenCode credentials stay on the host.** The board receives the password
  through `OPENCODE_PASSWORD` (or `OPENCODE_PASSWORD_FILE` for development)
  and never copies the credential file into the image or a container mount.
  Keep the host credential file's permissions tight, rotate the password on
  the host and recreate the container with the new value.
- **Project paths are not restricted by a board allowlist.** Sync imports
  every project OpenCode reports, and manual creation accepts any absolute
  host path (paths are normalized lexically, never resolved against the
  container filesystem; OpenCode's canonical project metadata is authoritative
  for sync). The board container itself has no host project filesystem
  access: reads/writes/agent-file work goes through the host bridge, which
  validates absolute paths and executes only fixed operations. The host
  OpenCode process (not the board) owns the project trees, so its own
  permissions are the real boundary.
- **Host networking trade-off.** The container uses `network_mode: host`, so
  it shares the host network namespace (required to reach the loopback-bound
  OpenCode service at `127.0.0.1`): there is no network isolation between
  container and host, and the board binds its `PORT` directly on the host.
  This is mitigated by the other controls: the container still runs as a
  non-root user, it holds no host project or credential mounts, and the
  OpenCode API/bridge remain the only path to host state.
- **Agent API tokens are short-lived and single-project.** Tokens minted
  at dispatch for the `board` CLI are stored hashed, expire after 24h,
  are reused by follow-ups while still valid (re-minted only when expired,
  revoked, or an attachment needs a `board download` command), are revoked
  on Done/Blocked/interrupt, and are hard-scoped to one project (`403`
  cross-project, `401` expired/revoked). The only delete route these tokens
  may call is removing a card link (never a card, comment or agent). They
  appear in plaintext only in the dispatch/follow-up prompt to their own
  session — treat session transcripts accordingly, and do not hand a token
  to a less-trusted agent than you would the board. **AI reviewer sessions receive a separate
  short-lived review-scoped token** (not the implementer token), bound to
  one card/review round/session, accepted only by
  `POST /api/cards/{id}/review-verdict` (via `board_review_verdict` or
  `board review-verdict`), with no card-edit, comment, landing or
  human-only access; it expires with the review timeout / overall cap and
  is revoked when the review ends.
- **Non-root container user.** The image runs the board as `appuser`
  (uid/gid from `APP_UID`/`APP_GID`, default 1002) via a `gosu` entrypoint —
  root is used only briefly to `chown /data`. The only writable path is the
  `board-data` volume, so set `APP_UID`/`APP_GID` to the owner you want for
  that volume; no host project files are ever written by the container.

## Development

The `Makefile` is a thin wrapper around the commands below — one
spelling per workflow (`make help` lists every target). `make build` is
`cargo build --release`. The board is run via cargo or Docker Compose;
there is no installable-package build.

For the unfiltered suite, `make test` builds once with
`cargo test --no-run` and then runs the **same** Cargo-discovered test
binaries concurrently via `tools/parallel-test` (12 workers by default,
override with `PARALLEL_TEST_JOBS`). Each binary still runs in its own
process with Cargo's `CARGO_MANIFEST_DIR`, so no test, assertion or
isolation is changed — only the waiting between independent binaries is
removed. This is roughly an order of magnitude faster than Cargo's
one-binary-at-a-time execution on this repo's 150+ test targets. When
`ARGS` is set, `make test` delegates to plain `cargo test` as before.
`cargo test` itself remains the canonical gate (landing uses it); it
runs every target sequentially and is always equivalent in coverage.

```sh
make help             # list every target (the default goal)
make test             # full suite, parallel across test binaries
make test ARGS="--test landing"   # narrow it (delegates to cargo test)
PARALLEL_TEST_JOBS=4 make test    # fewer concurrent test binaries
tools/parallel-test --jobs 8      # run the runner directly
cargo test            # canonical gate: same tests, Cargo's serial runner
make run              # local run with the docker-free defaults below
make dev              # alias for `make run`
# …or by hand, overriding the docker-oriented defaults:
DATABASE_URL='sqlite:board.db?mode=rwc' \
OPENCODE_URL='http://127.0.0.1:49374' \
cargo run
make build            # cargo build --release
make check            # cargo check (type-check without building tests)
make lint             # clippy -D warnings on lib/bin (see Makefile NOTE)
make fmt              # cargo fmt --all (formatting is not gated yet)
make docker-build     # docker compose build (image only)
make up               # docker compose up --build -d
make down             # docker compose down (keeps the board-data volume)
make logs             # docker compose logs -f board
make ps               # docker compose ps
make clean            # cargo clean
```

The optional OpenCode plugin has its own checks, run from the repository
root: `bun test plugin`, and `cd plugin && bun install && bun run
typecheck` (see [OpenCode plugin](#opencode-plugin-optional)).

`static/` and `migrations/` are embedded at compile time (`rust-embed` /
`sqlx::migrate!`), which is why the Dockerfile copies them before
`cargo build`. Migrations run automatically on startup.

## Troubleshooting

- **Board looks healthy but OpenCode calls fail (502s).** `/healthz` only
  checks the board itself, not OpenCode. A `502 Bad Gateway` from
  `/api/opencode/health`, **Sync Projects**, or the OpenCode health indicator
  means the board could not reach or authenticate to OpenCode. Check, in
  order:
  1. `opencode service status` on the host — is the service up, and on which
     port? If the port changed (it is dynamic and changes across restarts),
     set `OPENCODE_URL=http://127.0.0.1:<port>` (the port from
     `opencode service status`) and recreate:
     `docker compose up -d`.
  2. `docker compose exec board curl -s http://127.0.0.1:<port>/api/info`
     — a `401`/auth response means OpenCode is reachable but the password is
     wrong/missing; no response means `OPENCODE_URL` is wrong (with host
     networking the board shares the host loopback, so `127.0.0.1` must reach
     the loopback-bound OpenCode service).
  3. `OPENCODE_PASSWORD` matches the current OpenCode service password
     (`{"password": ...}` in the host's service credentials). The board reads
     it once at startup — recreate the container after fixing/rotating it
     (`docker compose up -d --force-recreate`).
  4. `docker compose logs board` for the upstream error text.
- **Coordinator chat shows a reply but its board-actions do not apply.**
  Check the message's action chips first. A `capture_timeout` chip means
  the capture ended before the upstream turn finished (no progress for
  the 60s idle window — progressing turns reset it — or past the 10×
  overall cap): the partial reply and its actions are already persisted
  and the background coordinator tick reconciles the same message when
  the turn completes (nothing needs to be re-sent). A `parse_block`
  chip means the board-actions block was malformed/truncated: any
  complete actions were salvaged, and the board automatically retries
  the coordinator in the same session (a system retry note plus a
  correction prompt, no human message needed, up to two follow-ups) so
  it can re-emit the failed operations. If the retries are exhausted a
  persistent note says so and the failed reply stays visible: send a
  message asking for the corrected block. Any other error chip
  (for example `unknown op` — use the flat `{"op":"create_card",...}`
  shape) is likewise surfaced in the next turn so the coordinator can
  re-emit a corrected block. If NO action chips were persisted, the
  running board may predate the fix: rebuild/restart it from current main
  (`docker compose up --build -d`) and check the logs. Also make sure the
  `board` CLI on PATH is current (`board mark-landed --help` must list the
  subcommand; reinstall with
  `install -m 0755 tools/board ~/.local/bin/board`) so agents and the
  coordinator do not hit `invalid choice: mark-landed`.
- **Container unhealthy / board unreachable.** `docker compose ps` (health
  status), `docker compose logs board`, and from inside:
  `docker compose exec board curl -fs http://127.0.0.1:8787/healthz`
  (use your `BOARD_PORT`/`PORT` value if you changed it from the default 8787).
  If the host port is taken, start with e.g. `BOARD_PORT=8788 docker compose up -d`.
- **Sync Projects imports nothing.** The board imports every project OpenCode
  reports from `/api/project`, so check OpenCode reachability/authentication
  and that its project list is non-empty. Paths are host-local handles
  resolved by the host probe/bridge; the container mounts nothing, so there is
  no container path to match.
- **Host operations fail (agent file / project / git).** With
  `BOARD_HOST_BRIDGE=opencode` the board runs `board host-op` through the
  OpenCode session shell API. Confirm the host `board` CLI is installed and
  current on the OpenCode process's `PATH` (`board host-op --help` works;
  reinstall from `tools/board` if needed), the OpenCode V2 session shell API
  is available, and OpenCode is running on the host. Host-side file ownership
  is the host OpenCode process's concern (`ls -ld <project>` there); the
  container user only needs access to `/data`.
- **Card stuck in Ready.** Coordinator disabled (`COORDINATOR_ENABLED`),
  OpenCode unreachable at dispatch time, or every dispatch candidate the
  card could use is at its `max_concurrent` cap (set the agent file to
  `max_concurrent: unlimited` and the project's `ticket_start.max_in_progress`
  to `null` for truly unlimited In Progress; a card whose explicit pin
  or configured default is busy still tries the other candidates, and only
  waits when all are at cap; with no default override unpinned cards go
  straight to built-in `build`, and a missing/disabled/subagent-only
  default or pin also falls back to `build`), or the project's
  `ticket_start.max_in_progress` cap is reached (N cards already
  `in_progress` or Ready-pending acceptance). Dispatch failures go to
  Blocked, so a card remaining in Ready usually means the coordinator never
  attempted it. Check `GET /api/coordinator/status`, the project's
  `ticket_start.default_agent` and `ticket_start.max_in_progress` settings,
  the logs, and try **Tick now**.
- **Card stuck in In Progress.** Its OpenCode session may still be active, or
  reconciliation was skipped because `/api/session/active` was unreachable.
  Check the session in OpenCode, or Interrupt the card to send it back to Ready.
- **Agent has a question but the card is not Blocked.** The coordinator only
  moves the card (on its next tick) when the session has a *pending*
  question/form; an agent that merely ended its turn with a question in
  prose lands in Review instead — read the session transcript there, then
  Request changes or comment + Retry with your answer. If the session is
  paused on the `question` tool, open the card's session transcript (the
  question is inline at the end) or check the **Agent questions** inbox in the
  sidebar (and run **Tick now**) — the card should appear in Blocked with a
  ❓ badge carrying the question.
- **Reset everything.** `docker compose down -v` deletes the `board-data`
  volume (all users/projects/cards). This is destructive; the next bootstrap
  will create a fresh admin. (Host project files and agent `.md` files are
  not touched.)
