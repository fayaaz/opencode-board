# OpenCode plugin: packaging and scope

Status: **implemented and verified** (design: research ticket `OPENCO-26`;
implementation: `OPENCO-27`; install docs: `OPENCO-28`; end-to-end
verification and release process: `OPENCO-29`; native attachment tools +
`board_wait` follow-up: `OPENCO-36`). This note is the source of truth for
packaging, install, release, scope, and the attachment working-directory
decision; the agent/human install, verify, update, uninstall, and
troubleshooting procedure lives in
[`docs/opencode-plugin-install.md`](opencode-plugin-install.md). The package
lives in [`plugin/`](../plugin/README.md); the Rust board and `board` CLI are
unchanged when it is absent.Research baseline: OpenCode **v2.4.5** (V2 API), `@opencode/plugin` **2.5.1**
(Dec 2026). Sources are listed at the end.

## 1. Decision summary

- Ship an **optional V2 server plugin** in this repository at `plugin/`, as its
  own npm-style package. The Rust board binary, Docker image, static UI, and
  migrations are unchanged.
- Install straight from GitHub, with no npm publish required:

  ```sh
  opencode plugin add 'github:fayaaz/opencode-board#main::path:plugin'
  ```

  This tracks `main` (OpenCode re-checks branch-based Git plugins on startup
  and every 24 hours). Pin a release when reproducibility matters:

  ```sh
  opencode plugin add 'github:fayaaz/opencode-board#plugin-v0.1.0::path:plugin'
  ```

- The plugin exposes the optional legacy host workflow-command tools
  (`board_run_workflow_command` / `board_report_workflow_command`).
  Deterministic host operations (landing git plumbing, ticket-start branch
  preparation and host project/agent-file access) are not plugin tools: the
  board executes fixed `board host-op <operation> --args-json <json>` commands
  through the OpenCode session shell API using the host `board` CLI
  (`tools/board` on the host PATH), with structured JSON results and no model
  prompt or callback token; landing guidance files use the host OpenCode V2
  file API (with `board host-op` fallback). The board container is a mountless
  control plane: host project/worktree/git access runs host-side, and project
  paths stay opaque host-local handles, so no identity mounts or container
  `git` runtime are needed.
- The plugin is a **thin client/integration**, not a second board server:
  - it **connects** to the already-running board over HTTP;
  - it exposes native `board_*` tools, a read-only `/board` command, and an
    embedded skill for agents;
  - it reuses the existing per-card API token the coordinator already puts in
    the dispatch prompt;
  - it **does not launch** the board, manage Docker, change the coordinator,
    write worktrees, or add board endpoints/tokens.
- Plugin v1 only. No TUI (`./tui`) or GUI (`./gui-experimental`) part, no npm publish.

## 2. What a current (V2) OpenCode plugin actually is

The V2 plugin model (from the official docs):

- **One package, optional parts.** A package exports a **server** part (`"."`
  or `"./server"`), a **TUI** part (`"./tui"`), a **GUI** part
  (`"./gui-experimental"`), and/or an **RPC** contract (`"./rpc"`). We only
  need the server part.
- **`package.json` is the manifest.** There is no separate plugin manifest.
  Required shape for us:

  ```json
  {
    "name": "@fayaaz/opencode-board",
    "version": "0.1.0",
    "type": "module",
    "exports": { ".": "./src/index.ts" },
    "files": ["src"],
    "dependencies": { "@opencode/plugin": "^2.5.1" }
  }
  ```

  TypeScript source can be exported directly; OpenCode resolves/transpiles it
  at runtime. No build step is required for a server-only plugin.
- **Server entrypoint.** Default-export a definition:

  ```ts
  import { Plugin } from "@opencode/plugin"

  export default Plugin.define({
    id: "opencode-board",
    async setup(ctx) {
      // register hooks, transforms, tools, commands, skills
    },
  })
  ```

  The `id` is stable and used for status/diagnostics and plugin-scoped storage.
- **Registration is via the context, not a returned object.** V2 uses
  `ctx.session.hook(...)`, `ctx.tool.transform(...)`,
  `ctx.command.transform(...)`, `ctx.skill.transform(...)`, etc. V1 plugins
  built with `@opencode-ai/plugin` and a returned `{ tool, event, ... }` object
  **do not run** in V2. This package targets V2 only.
- **Config.** Plugins are configured in `opencode.json(c)` under `plugins`.
  Global config is `~/.config/opencode/opencode.json(c)`; project config is
  `opencode.json(c)` or `.opencode/opencode.json(c)`. Local plugins are also
  discovered from `.opencode/plugins/` and `~/.config/opencode/plugins/`.
  `opencode plugin add` writes the spec to the **global** config; a project can
  add the same spec manually.
- **Loading from a directory.** A local plugin directory with `package.json`
  `name` + `exports` loads through them (our layout). A directory without them
  falls back to root file names (`index.ts`, `server.ts`, …). Configured local
  paths must be directories.
- **VCS installs.** `opencode plugin add` accepts npm names with versions,
  tags, ranges, and npm-compatible Git specs, including
  `github:owner/repo#ref::path:subdir`. `::path:` is the repository-subdirectory
  selector. Tarballs and npm aliases are not accepted.

### Install-method comparison

| Method | Spec | Updates | Ship? |
| --- | --- | --- | --- |
| GitHub branch | `github:fayaaz/opencode-board#main::path:plugin` | auto-checks every 24 h | **yes, default** |
| GitHub tag | `github:fayaaz/opencode-board#plugin-v0.1.0::path:plugin` | pinned; `opencode plugin update` | **yes, reproducible** |
| npm | `@fayaaz/opencode-board@0.1.0` | normal npm rules | no (not needed for v1) |
| Local directory | path in `plugins` config to `./plugin` | manual/reload | dev only |

The repo root has no `package.json`; `::path:plugin` is what makes the
GitHub install work from a Rust-first repository.

## 3. Plugin scope (v1)

### What it exposes

Server part only, loaded into OpenCode. It is a thin integration over the
existing board API:

1. **Native `board_*` tools.** The plugin registers nineteen tools with the
   stable `board_` prefix (they are not namespaced dynamically):
   - `board_list_cards` — list cards in the token's project, optional
     `list_kind`.
   - `board_get_card` — one card by ID.
   - `board_create_card` — create a card (title, description, list kind,
     priority, labels, optional model).
   - `board_update_card` — update title/description/priority/labels/model.
   - `board_move_card` — move a card to a list kind
     (`backlog|ready|in_progress|review|done|blocked`).
   - `board_comment_card` — post a comment.
   - `board_assign_card` — pin a custom agent by slug (falls back to the
     server's slug materialisation).
   - `board_list_links` — every relation link involving a card (`card_id`)
     in both directions (`GET /api/cards/{id}/links`), including `direction`
     (`outgoing`/`incoming`) and the linked card's ticket key, title and
     status.
   - `board_create_link` — link a card to another card with an arbitrary
     non-empty `relation` label (`card_id`, `target` as a card id or
     case-insensitive ticket key, `relation`; `POST /api/cards/{id}/links`).
   - `board_delete_link` — remove a link by `card_id` and `link_id`
     (`DELETE /api/cards/{id}/links/{link_id}`, either direction). It removes
     only the link, never a card.
   - `board_list_attachments` — a card's image attachment metadata.
   - `board_upload_attachment` — upload a local PNG/JPEG/GIF/WebP image
     (`POST /api/cards/{id}/attachments`, same JSON payload as the CLI).
   - `board_download_attachment` — save one attachment
     (`GET /api/cards/{id}/attachments/{attachmentId}`) to a local file.
   - `board_wait` — poll until review/done/blocked or a bounded timeout,
     returning the CLI exit-code semantics as structured data.
   - `board_review_verdict` — submit a reviewer session's structured verdict
     (`POST /api/cards/{id}/review-verdict`) with its review-scoped token.
   - `board_status` — board URL, reachability (`GET /healthz`), token validity
     (`GET /api/projects`).
   - `board_run_workflow_command` / `board_report_workflow_command` — optional
     host workflow-command tools retained for compatibility; project workflow
     shell commands no longer require them (the board executes them directly
     through OpenCode's session shell API, `POST /api/session/{sessionID}/shell`,
     see “Host workflow shell commands and deterministic host operations”
     below).
2. **`/board` command (read-only).** Shows a read-only snapshot of the
   token's project as JSON (all cards, or one list kind with
   `/board in-progress`). It never mutates the board; mutations are tools.
3. **Embedded `opencode-board` skill.** Short agent instructions covering the
   card lifecycle, tool names, the "comment before Done/Blocked" rule, the
   Review human gate, landing, and the CLI fallback. Registered with
   `ctx.skill.transform` (`autoinvoke: true` so dispatched card sessions see
   it).
4. **Prompt hook for credentials.** `session.hook("prompt")` recognizes the
   board's dispatch context block (with the dispatch prefix as fallback) and
   remembers the per-card token for that session. It does not parse
   host-operation or workflow-command callback context: workflow shell
   commands and deterministic host operations are executed directly through
   the OpenCode session shell API.

### Authentication: borrow the dispatch token, add no new auth

The coordinator emits a fenced JSON context block in dispatch, follow-up
and coordinator-priming prompts (`board_context_block` /
`board_cli_section` in `src/lib.rs`), alongside the CLI prefix:

````text
```board-context
{"token":"<64-hex>","url":"http://127.0.0.1:8787","card_id":"<card-id>","project_id":"<project-id>"}
```
BOARD_TOKEN=<64-hex> BOARD_URL=http://127.0.0.1:8787
````

The block carries only what the prefix already discloses (token + URL)
plus the card/project ids; it never widens disclosure, and the token is
never logged.

The plugin:

- registers `ctx.session.hook("prompt", ...)` and parses the last valid
  ```board-context` JSON block from the prompt text, preferring it over
  the `BOARD_TOKEN=(\S+) BOARD_URL=(\S+)` prefix, which remains the
  fallback for prompts issued by older board versions (in-flight
  sessions started before the block existed keep working);
- stores `{url, token}` in an in-memory map keyed by `sessionID`;
- on a cache miss (e.g. OpenCode restarted), scans recent messages with
  `ctx.session.context` once, then caches;
- uses the token in `Authorization: Bearer ...` for tool calls, matching the
  `board` CLI and the server's `AuthUser` extractor;
- clears the cached entry on `401` and reports "expired or revoked" instead of
  retrying with another credential;
- never writes the token to logs, disk, plugin storage, or config.

Plugin options are limited to `{ url?: string }` (default
`http://127.0.0.1:8787`); there is deliberately no `token`, `password`, or
cookie option. A board token only ever comes from the dispatch prompt, so no
credential can be left in OpenCode config.

This preserves the existing **per-card, project-scoped, route-allowlisted,
24 h, rotated/revoked** token model. The plugin adds no token-minting path, no
cookie login, and no admin credentials. If a session has no board token, tools
return an actionable error and `/board` explains that native tools only work in
a session dispatched by OpenCode Board; the existing `board` CLI remains
available for token-prefixed shell calls.

### Host workflow shell commands and deterministic host operations

Project workflow shell commands (`ticket_start.pre_worktree_command`,
`landing.pre_landing_command`, `landing.test_commands`,
`landing.custom_command`/`pr_command`, `landing.post_landing_command`) are
never executed by the board container. The board executes each command
through the real OpenCode **v2.4.5** session shell API, inside a host
session (it does not use the `board-workflow` shell prompt/callback flow):

Host-side landing/ticket-start plumbing (preview reads, preflight
status/branch/merge-base/commit counts, isolated worktree lifecycle,
merge/squash/rebase, conflict inspection/abort, commits, dirty-main
stash/clean, fast-forward, local landing file writes/cleanup, and ticket-start
branch preparation via `ensure_ticket_branch`) runs through fixed
deterministic **host operations** rather than container-side git/fs on project
paths. Each host operation uses the **same OpenCode session shell API**: the
board runs `board host-op <operation> --args-json <json>` (the host `board`
CLI from `tools/board`, installed on the host PATH) in a reusable or
short-lived host OpenCode session and parses the structured JSON envelope from
the shell output. No model prompt is sent and no per-run callback token or
plugin tool is involved. The board stores host-returned path strings and
fails closed rather than falling back to container-side `run_git`/`std::fs` on
project paths; if the shell API or the host `board` CLI with `host-op` support
is unavailable (or the output is not the structured JSON envelope) the step
fails closed with an actionable error. Landing setup/onboarding discovery and
guidance file reads/writes
(`discover_landing`/`explicit_landing_plan_present`/`inference_sources`, local
`.opencode/landing.md`) use the host OpenCode V2 **file API** with the host
bridge `board host-op` `fs_read_text`/`fs_write_text` as fallback — never
container-side `std::fs` or `run_git`. Landing preview is computed lazily only
by `GET /api/cards/{id}/landing-preview` (card/list JSON's additive
`landing_preview` field is always null) with a dedicated short-lived bounded
host session, never the card's implementer session, and the ephemeral session
is cleaned up afterwards.
```text
POST /api/session/{sessionID}/shell
{
  "id": "<optional Session.Message.ID (msg_...)>",
  "command": "<exact shell command>"
}
```

The request body accepts only optional `id` and required `command`
(`additionalProperties: false`); there are no `cwd`, `env`, or
`timeout_seconds` fields. The call runs in the target session's working
directory and returns **204 No Content** with an empty body. The board
obtains the structured outcome from the session shell message
(`type: "shell"`, `shellID`, `status` `running`/`exited`/`timeout`/`killed`,
`exit`, merged `output`) and/or `GET /api/shell/{id}` plus
`GET /api/shell/{id}/output`, polling until a terminal status or the
configured workflow timeout. It trusts that structured shell message result
(exit code, timeout/killed status, output), never free-form assistant prose.

Explicit command working directories are reconciled because the session
shell takes no `cwd` field: the board creates a short-lived session in the
required working directory, or moves/repoints the reused session there
before running the shell. `BOARD_*` environment variables (including
`BOARD_CARD_ID`, `BOARD_MAIN_DIR`, `BOARD_TICKET_WORKTREE`,
`BOARD_LANDING_STRATEGY` and `BOARD_LANDING_COMMIT`) are propagated in the
shell command text itself using shell-safe `export` assignments prefixed to
the configured command, preserving the original command intact. Workflow
timeouts are enforced by the board with a dedicated client rather than the
shared 15s request client: landing test commands can be long-running (up to
1800s by default), and timeout/killed statuses fail cleanly.

The call is made with the board's configured OpenCode Basic-auth
credentials, inside the target session, so the command inherits the host
OpenCode process environment (`$HOME`, `SSH_AUTH_SOCK`, git credentials,
`PATH`). The board container never falls back to `sh -c`, never bypasses the
session shell API via subagents/Code Mode/plugin host shells, and does not
require plugin workflow tools or per-run callback tokens. This requires a
host OpenCode **V2** version (v2.4.5+) that exposes the session `/shell`
API; if the endpoint is missing (e.g. an older OpenCode version) the board
fails closed with an actionable shell-API/version error, and any other
non-2xx response (including HTTP 403) fails closed with an actionable shell
API error naming the command and HTTP status (leaving the card safely
retryable); it never asks the model to invent a workaround or submit a
callback manually. OpenCode v2.4.5's session shell API executes the command
directly and does not enforce agent-file permission entries, so no
additional agent configuration is needed. `pre_worktree_command` runs in ONE
new card-start host session created with the card's selected implementer
agent/model in the main checkout; on success the board keeps that same
session id, creates the ticket worktree, moves/repoints the session to the
worktree and sends the implementer task prompt to it (no second implementer
session). On failure, timeout or shell API error the session is cleaned up
and no worktree or implementer prompt is created. Approval/landing commands
(`pre_landing_command`, `test_commands`, `custom_command`/
`pr_command`, `post_landing_command`) reuse the implementer's existing card
session when it still exists and is usable (waiting briefly if busy/running
or waiting on a permission/question, falling back to a new short-lived
session in the required working directory with the `build` agent when
archived/deleted/busy, and logging which session kind ran the step plus any
fallback reason and the OpenCode shell id); post-landing uses the same
routing, preferring the implementer session again if it is usable by then.
Because the session shell runs in the session's working directory, reusing
the implementer session moves it to the command's required working directory
(main or the isolated landing worktree) before each command. Short-lived
sessions are cleaned up, not counted as card attempts, and every landing
step logs the executing session id, session kind and shell id.

The fixed deterministic host-operation set is:
`landing_layout`, `fs_stat`, `fs_read_text`, `fs_write_text`,
`git_is_repo`, `git_head`, `git_branch`, `git_status`,
`git_checkout_branch`, `git_ensure_branch`, `git_merge_base`,
`git_count_commits`,
`git_diff_name_only`, `git_merge_apply`, `git_rebase_branch`,
`git_conflicted_files`, `git_abort`, `git_commit`, `git_stash_paths`,
`git_clean_paths`, `git_merge_ff_only`, `git_worktree_add_detached`,
`git_worktree_remove`, `project.probe`, `agents.list` and `agents.copy`.
Each executes git with argument arrays rather than a shell string and reports
a structured JSON object. The host `board` CLI (`tools/board host-op`) is the
sole executor; it prints a single JSON envelope on stdout
(`{"ok":true,"result":{...}}` on exit 0, or `{"ok":false,"error":"..."}` on
failure) and requires no board token. The board builds the command from the
fixed operation name and exact args (no LLM decision or command rewriting),
runs it in the target session's working directory through the session shell
API, and treats empty/non-JSON/malformed output, a non-zero exit, a missing
shell API or an unavailable `board` CLI as a fail-closed error naming the
operation (no container `sh -c` or container git/fs fallback). The legacy
`migrations/0032_host_operation_runs.sql` columns and
`migrations/0035_host_operation_runs.sql` table remain in the schema history
but are no longer used by the bridge; the `/api/host-operations/{run_id}/complete`
callback route and the `board_run_host_operation` plugin tool are removed.

### Host operations (`board host-op` via session shell API)

**OpenCode API first.** Every host capability the OpenCode API exposes is
used through the API, never duplicated by a host operation: projects
(`/api/project`), agents (`/api/agent`, directory-scoped), sessions,
worktrees, models, diffs, messages, permissions and questions. Host
operations exist only for capabilities the API lacks: host git, filesystem
checks/writes, project probing and agent-file reads.

For those, the board's host bridge (`src/host_bridge.rs`;
`BOARD_HOST_BRIDGE=opencode`, production default) runs one fixed operation per
request through the OpenCode session shell API:

```sh
board host-op <operation> --args-json '<json>'
```

The host `board` CLI (`tools/board`, installed on the host PATH) executes the
operation shell-free: git operations use argument arrays with a strict
subcommand handling, and filesystem/agent/project operations use absolute
host paths. It prints **structured JSON** — `{"ok":true,"result":{...}}` with
exit 0, or `{"ok":false,"error":"..."}` with exit 1 — and requires no board
API token or per-run callback token. The board parses that envelope from the
session shell message (or `GET /api/shell/{id}` + `/output`) and returns the
`result` object to the caller. There is no model prompt, no LLM tool call and
no callback route: deterministic host operations are never sent as prompts
and never consume model tokens. On **timeout** the board interrupts/removes
the ephemeral host session and releases the landing lock, so landing is safely
retryable. A missing or **outdated** host `board` CLI (one without `host-op`
support), a missing OpenCode V2 session shell API, or non-structured/error
output makes the board fail closed with an actionable remedy naming the
operation; there is no container-side `sh -c` or direct host access fallback.

Project, main-checkout and worktree paths in the board database/JSON are
**opaque** host-local handles produced by OpenCode or the host probe: the
container never interprets, canonicalizes or accesses them, and hands them
back verbatim. That is what keeps per-node path mapping (OPENCO-16)
possible for future multi-machine deployments.

### Non-goals (explicit)

- It does **not launch**, stop, restart, or configure the board server. Board
  server lifecycle remains Docker Compose / `cargo run`, where host networking,
  loopback OpenCode access and the `OPENCODE_PASSWORD` credential are operator
  concerns. A plugin that spawned Docker would duplicate those invariants and
  risk breaking them.
- It does not change the coordinator, landing job, worktrees, agent
  definitions, board schema, or web UI.
- It does not replace the `board` CLI. The CLI remains the fallback for every
  operation; image upload/download and wait are also native tools under the
  working-directory decision below.
- No TUI part (no "open board in browser" command) and no GUI part in v1.
- No npm publish in v1.

### Attachment paths and wait semantics (working-directory decision)

This decides the question deferred by OPENCO-26; tools must not guess the
working directory silently.

- Relative `path` values in `board_upload_attachment` and
  `board_download_attachment` resolve against the **session's working
  directory**, read from `ctx.session.get({ sessionID })` →
  `Session.Info.location.directory` (for dispatched card sessions, the card
  worktree). They never resolve against the OpenCode server process cwd, and
  there is deliberately no fallback to `process.cwd()`.
- Absolute paths are used verbatim. `~` is not expanded: pass an absolute path
  or a path relative to the session worktree.
- The session lookup happens lazily, only for relative paths. If it fails, the
  tool returns an actionable error instead of guessing.
- File I/O uses the plugin process's OS permissions, exactly like the CLI;
  paths are not sandboxed to the worktree. Downloads create parent directories
  as needed. Uploads stay images-only (PNG/JPEG/GIF/WebP), are magic-byte
  checked client-side, cap at 10 MiB, and use the CLI's JSON payload.
- `board_wait` is bounded (default 600 s, maximum 3600 s), polls like
  `board wait` (default 1 s), honours the tool `AbortSignal`, and returns
  `review`/`done`/`blocked`/`timeout` with exit codes `0`/`2`/`3`/`124`.
  Transport/auth errors (including a 401 expired or revoked token) surface as
  tool errors, matching the CLI's exit code 1.

## 4. Implementation file layout

```text
plugin/
├── package.json          # manifest + exports "." -> src/index.ts
├── tsconfig.json         # typecheck only (`tsc --noEmit`), no build output
├── src/
│   ├── index.ts          # Plugin.define({ id: "opencode-board", setup })
│   ├── prompt.ts         # parse board-context JSON (prefix fallback), per-session cache
│   ├── board-client.ts   # fetch wrapper, error/401 handling, never logs token
│   ├── tools.ts          # ctx.tool.transform: board_* namespace
│   ├── commands.ts       # ctx.command.transform: /board
│   └── skill.ts          # ctx.skill.transform: embedded instructions
└── README.md             # short pointer to this note
```

Entrypoint shape (illustrative, not the full implementation):

```ts
import { Plugin } from "@opencode/plugin"
import { BoardSessions } from "./prompt"
import { registerTools } from "./tools"
import { registerCommands } from "./commands"
import { registerSkill } from "./skill"

export default Plugin.define({
  id: "opencode-board",
  async setup(ctx) {
    const sessions = new BoardSessions(ctx, {
      defaultUrl: String(ctx.options.url ?? "http://127.0.0.1:8787"),
    })

    await ctx.session.hook("prompt", (event) => {
      sessions.remember(event.sessionID, event.prompt.text)
    })
    await ctx.tool.transform((editor) => registerTools(editor, ctx, sessions))
    await ctx.command.transform((editor) => registerCommands(editor, ctx, sessions))
    await ctx.skill.transform((editor) => registerSkill(editor))
  },
})
```

Behavioral contract for the implementation:

- Tools use JSON Schema inputs, return JSON text as `{ content: string }`, and
  surface board errors as tool errors (HTTP status + server `error` text).
- Resolve the project the same way the CLI does: `GET /api/projects`; error if
  the token sees zero or more than one project.
- `list_kind` normalization matches the server/CLI (`in-progress` →
  `in_progress`).
- `board_move_card` refuses an empty/unknown target before calling the board.
- `board_assign_card` first looks up the card's project, then
  `GET /api/projects/{id}/agents`, and sends `pinned_agent_id` when found,
  otherwise `pinned_agent_slug`.
- Attachment tools resolve relative paths against the session's working
  directory (see §3), validate images before upload, and redact the token from
  every file/HTTP error they surface.
- `board_wait` returns `{ outcome, exit_code, timed_out, last_list_kind, card }`
  so callers can branch exactly like the CLI exit codes, and throws for the
  error cases that map to exit code 1.
- No card delete operations. The API token surface's only delete route is
  `DELETE /api/cards/{id}/links/{link_id}` (removing a card link, never a
  card).

## 5. Versioning

- The plugin has its own semver in `plugin/package.json`, independent of the
  Rust crate version. It starts at `0.1.0`.
- Git tags are the version source of truth: `plugin-vX.Y.Z` (for example
  `plugin-v0.1.0`). The tag must match `plugin/package.json` exactly.
- `main` is the canary/default install; tags are releases. Branch installs
  auto-update; tag installs stay pinned until `opencode plugin update`.
- Semver policy for the plugin:
  - major: removing/renaming tools, commands, options, or changing auth
    behavior;
  - minor: new tools, commands, or skill content that changes workflow;
  - patch: fixes and internal refactors.
- `@opencode/plugin` is pinned to the SDK line tested with the target OpenCode
  release (currently `^2.5.1`). The supported window is the latest tested
  SDK/OpenCode minor only: widen the pinned window only once CI coverage
  exists against the new OpenCode version, in its own deliberate PR that
  exercises the plugin against that version; never float on `latest` in a
  release.

## 6. Deployment invariants (must stay true)

| Invariant | How the plugin preserves it |
| --- | --- |
| **Cargo binary** | `plugin/` is not a Cargo workspace member and does not affect `Cargo.toml`, `src/`, or `cargo build`/`cargo test`. The board binary is unchanged. |
| **Docker / host networking** | The plugin runs in the host OpenCode process, not in the board container. It opens no ports and changes no Compose settings. It talks to the same `BOARD_URL` the dispatch prompt already advertises; host networking remains required exactly as today. |
| **Identity mounts** | The legacy identity-mount deployment (host project/worktree directories at the same path inside the container) is no longer required: the board runs as a mountless control plane and host paths are opaque handles. Card tools still operate on metadata only. The attachment tools read/write local files only when an agent explicitly calls them, resolving relative paths against the session's own worktree (§3) and never inventing a project path. |
| **Embedded static/migrations** | Board changes for host workflow commands and host operations are the additive `migrations/0030_workflow_command_runs.sql`, `migrations/0032_host_operation_runs.sql`, `migrations/0034_card_links.sql` and `migrations/0035_host_operation_runs.sql` migrations plus the legacy per-run `/api/workflow-commands/{run_id}/complete` callback for older shell workflow agents; workflow shell commands and deterministic host operations use the OpenCode session shell API (`POST /api/session/{sessionID}/shell`) directly (`board host-op` for host operations), and card tools still only call existing card-token routes. |
| **Security invariants** | Reuses the existing per-card token from the prompt; deterministic host operations use no model prompt and no board or callback token — the fixed `board host-op` command is built by the board from the operation name and exact args and executes only those fixed operations shell-free on the host; no new board API token minting, no cookie/admin login, no token logging/storage; the only route-allowlist addition is card links (`GET`/`POST /api/cards/{id}/links` and `DELETE /api/cards/{id}/links/{link_id}`); removing a link is the only token-allowed delete and never deletes a card, and there is no other delete surface. |
| **Backward compatibility** | Card tools and the `board` CLI work exactly as before when the plugin is absent; project workflow shell commands and deterministic host operations use OpenCode's V2 session shell API and fail closed with an actionable shell-API/version error if unavailable or returning a non-2xx response, never container `sh -c`. Landing host operations and host git/filesystem access (`BOARD_HOST_BRIDGE=opencode`) require the host `board` CLI with `host-op` support (`tools/board`) on the host PATH and fail closed with an actionable error without it. Installing the plugin is additive. If the board is down, tools return a clear connection error. |
The prompt contract is pinned by tests (`tests/board_cli.rs`,
`tests/coordinator_cli.rs`) — they parse the fenced `board-context` JSON
block and extract the token after `BOARD_TOKEN=` — and by the plugin
prompt tests, which pin preferring the JSON block with the prefix as
fallback. If the prompt format ever changes, those tests and the plugin
parser must change together.

## 7. Test and verification plan

1. **Rust guard:** `tests/plugin_package.rs` and
   `tests/opencode_plugin_docs.rs` assert `plugin/package.json` exists, has
   `type: module`, exports `"."`, depends on `@opencode/plugin`, and that
   `plugin/src/index.ts` default-exports `Plugin.define` with
   `id: "opencode-board"`, plus the install/release docs below.
2. **Behavior:** TypeScript tests with a tiny fake board HTTP server (Bun
   test, matching OpenCode's runtime) covering:
   - prompt parsing and per-session token cache, including rotation;
   - 401 clears the cache and reports revoked/expired;
   - each tool's method/path/payload against the fake server;
   - attachment upload/list/download, including relative-path resolution against
     the session working directory and rejection of non-images/oversized data;
   - `board_wait` outcomes (review/done/blocked/timeout), bounding, AbortSignal
     cancellation, and structured exit codes;
   - no token leakage in errors/logs.
   Run with `bun test plugin`; typecheck with
   `cd plugin && bun install && bun run typecheck`. `cargo test` remains the
   landing gate.
3. **Install verification:** from a clean OpenCode config, install the exact
   GitHub spec above (and a pinned `plugin-vX.Y.Z` tag), confirm
   `opencode plugin list` shows `opencode-board` with no errors, and confirm
   `/api/plugin` reports it `active` with the `board` command and embedded
   skill registered.
4. **Live behavior:** in a board-dispatched session exercise `/board`,
   `board_list_cards`, `board_get_card`, `board_move_card`/
   `board_comment_card`, and `board_status`; confirm a session with no
   dispatch token gets the actionable CLI-fallback error, and a
   revoked/expired token reports "expired or revoked" and clears the cache
   without retrying.
5. **No regressions:** full `cargo test`, Docker Compose build/run, the
   `board` CLI against the running server, and the plugin-absent case (board
   and CLI unchanged).

## 8. Open questions (non-blocking)

- **SDK compatibility window (resolved):** v1 supports the pinned, tested
  `@opencode/plugin` line only (`^2.5.1` with OpenCode v2.4.5, V2 API) — the
  supported window is the latest tested SDK/OpenCode minor only. The
  compatibility note is in `plugin/README.md`. Widen the pinned window only
  once CI coverage exists against the new OpenCode version, in its own
  deliberate PR — never float on `latest` in a release.
- **Attachments/wait as tools (resolved 2026-12-13):** implemented as native
  tools using the working-directory decision in §3. This is no longer an open
  question; the CLI remains the fallback.
- **Explicit machine-readable context (resolved 2026-12-13):** the
  coordinator now emits a fenced ```board-context` JSON block alongside
  the `BOARD_TOKEN=... BOARD_URL=...` prefix, and the plugin parser
  prefers the JSON block, keeping the prefix as a fallback during the
  transition for older in-flight sessions.
- **TUI affordance:** a later `./tui` part could add a footer status or
  "open board" command. Not in v1.
- **npm publication:** only if GitHub installs prove insufficient; the package
  name is reserved for that future.

## 9. Release process (maintainers)

The plugin has its own semver in `plugin/package.json`, **independent of the
Rust crate and of `.github/workflows/release.yml`** (which releases the board
binary from conventional commits on `main`). Plugin releases are git tags;
nothing is published to npm, and installing the plugin does not rebuild or
re-release the board.

Preconditions:

- The plugin change is already merged to `main` (the canary install spec).
- `@opencode/plugin` is pinned to the SDK line tested with the target
  OpenCode release — currently `^2.5.1`, verified against OpenCode v2.4.5.
  Bump it deliberately in a PR that runs the verification below; never change
  it to `latest` as part of a release.
- The full plugin checks are green: `bun test plugin` from the repository
  root, then `cd plugin && bun install && bun run typecheck` (`tsc --noEmit`).

Steps:

1. Bump the `version` in `plugin/package.json` using the semver policy in
   §5: major for removing/renaming tools, commands, options, or auth
   behaviour; minor for new tools/commands/workflow content; patch for fixes
   and internal refactors.
2. Re-run the checks above, plus `cargo test` (the board is unchanged, but
   the landing gate is the Rust suite).
3. Commit the version bump to `main` with a conventional subject, e.g.
   `fix(plugin): release vX.Y.Z`.
4. Create an annotated tag named exactly `plugin-vX.Y.Z`. The tag name
   **must match** the `plugin/package.json` `version` exactly (for example
   `"version": "0.1.0"` ⇒ `plugin-v0.1.0`), and it must point at the commit
   that contains that version. Do not reuse or move a tag.
5. Push the commit and the tag:
   `git push origin main && git push origin plugin-vX.Y.Z`.
6. Verify the release from a clean OpenCode config (fresh project or
   temporary `HOME`/`XDG_CONFIG_HOME`):

   ```sh
   opencode plugin add 'github:fayaaz/opencode-board#plugin-vX.Y.Z::path:plugin'
   opencode plugin list   # opencode-board, no errors
   ```

   Then exercise `/board` and `board_list_cards`, `board_get_card`,
   `board_move_card`/`board_comment_card`, and `board_status` from a
   board-dispatched session. Also confirm the failure modes: no dispatch
   token gives the actionable CLI-fallback error, and a revoked/expired token
   reports "expired or revoked" once and clears the cache (no retry loop).

`main` remains the canary/default install: branch-based installs pick up the
release automatically on OpenCode's next check (startup or every 24 hours).
Tag installs stay pinned until `opencode plugin update` (or a new `plugin
add` with another tag).

**Rollback:** users re-pin to the previous release tag, e.g.

```sh
opencode plugin add 'github:fayaaz/opencode-board#plugin-vPREVIOUS::path:plugin'
```

Tags are immutable, so the previous release stays installable; never delete
or force-move a published tag to undo a release. If a release is defective,
cut a new patch tag with the fix and have users re-pin to it.

## 10. Sources

- OpenCode V2 plugin overview: <https://opencode.ai/docs/build/plugins>
- Server part, hooks, tools, commands, skills:
  <https://opencode.ai/docs/build/plugins/server>
- Configure/install/update plugins: <https://opencode.ai/docs/plugins>
- V1 → V2 plugin migration (why V1 packages do not run):
  <https://opencode.ai/docs/build/plugins/migrate-v1>
- TUI parts (future reference): <https://opencode.ai/docs/build/plugins/cli>
- Local toolchain: `opencode v2.4.5`, `opencode plugin add --help`,
  `@opencode/plugin` 2.5.1 from the npm registry.
