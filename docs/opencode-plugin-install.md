# Installing the opencode-board OpenCode plugin

The `opencode-board` plugin is an optional **V2 server plugin** for OpenCode
(package `@fayaaz/opencode-board`, source in [`plugin/`](../plugin/README.md)).
It gives agents native `board_*` tools (`board_list_cards`, `board_get_card`,
`board_create_card`, `board_update_card`, `board_move_card`,
`board_comment_card`, `board_assign_card`, `board_list_attachments`,
`board_upload_attachment`, `board_download_attachment`, `board_wait`,
`board_review_verdict`, `board_status`), optional legacy host workflow tools
(`board_run_workflow_command`, `board_report_workflow_command`), a read-only
`/board` command, and an embedded `opencode-board` skill — over the same HTTP
API and per-card token the `board` CLI already uses. The plugin is optional
and is **not** required for project workflow shell commands
(`pre_worktree_command`, `pre_landing_command`, `post_landing_command`,
landing `test_commands`, `custom_command`/`pr_command`): the board executes
those through the real OpenCode v2.4.5 session shell API inside the OpenCode
session.
`POST /api/session/{sessionID}/shell` accepts only optional `id` and
required `command` in its JSON body (`additionalProperties: false`), runs
in the session's working directory, and returns `204 No Content` with no
body; the board reconciles the target session's working directory (creating
or moving the session), propagates `BOARD_*` environment variables such as
`BOARD_CARD_ID` in the shell command text via shell-safe `export`
assignments, and polls the session shell message and/or
`GET /api/shell/{id}` plus `/api/shell/{id}/output` for the structured
result (`status` running/exited/timeout/killed, `exit`, merged `output`)
within the configured timeout (long-running landing tests can take up to
1800s). This requires a host OpenCode V2 (v2.4.5+) version with the session
shell API; a missing shell API or any non-2xx shell API response (including
HTTP 403) fails closed with an actionable shell API error naming the command
and status, never container `sh -c`, and does not require plugin workflow
tools or callbacks. OpenCode v2.4.5's session shell API does not enforce
agent-file permission entries for these commands. Deterministic host
operations (host git plumbing, filesystem/project/agent-file access) are not
plugin tools and do not use a model prompt or callback token: the board runs
`board host-op <operation> --args-json <json>` through the same session shell
API, using the host `board` CLI (`tools/board`, installed on the host PATH
with `host-op` support), which executes the fixed operation shell-free and
prints structured JSON. If the host `board` CLI with `host-op` support is
missing or **outdated**, or the OpenCode V2 session shell API is unavailable,
those operations **fail closed** with an actionable error naming the
operation. Packaging, versioning,
and scope are designed in [`docs/opencode-plugin.md`](opencode-plugin.md);
this page is the install/verify/update/troubleshoot procedure. An agent or
human following only this page should succeed on the first try.

## The two modes (read this first)

There are two modes, and confusing them is the most common failure:

| Mode | What is running | What works |
| --- | --- | --- |
| **Plugin + separately running board server (required)** | The plugin is installed in OpenCode **and** a board server is already running separately (`docker compose up -d` or `cargo run`, see the [Quickstart](../README.md#quickstart)) | In a session dispatched by OpenCode Board: `/board`, `board_status`, and the `board_*` tools work. |
| **Plugin alone** | Only the plugin is installed; no board server is running, or the session was not dispatched by the board | The plugin loads, but tools return an actionable error (`no board credentials for this session …`) and `/board` explains why, until a board-dispatch token exists in that session. The `board` CLI remains the fallback. |

The plugin **does not launch, stop, or manage the board server** — a
separately running board server is always required, and starting/stopping it
stays a Docker Compose / `cargo run` operator task. Without a running server
the tools simply surface the HTTP/connection error (see
[Troubleshooting](#troubleshooting)).

### Why the tools need a dispatched session

Native `board_*` tools only work in sessions dispatched by OpenCode Board,
because the per-card token comes from the dispatch prompt
(`BOARD_TOKEN=... BOARD_URL=...`, the same pair the `board` CLI is invoked
with). The plugin reads that pair from the prompt, caches it in memory for
that session only, and sends it as a Bearer token. There is deliberately
**no token, password, or cookie plugin option** — the only supported plugin
option is an optional fallback `url` — and no credential is ever written to
OpenCode config, disk, or logs. In a session with no dispatch prompt,
`/board` explains that native tools only work in a session dispatched by
OpenCode Board and tools return an actionable error; the `board` CLI stays
the fallback for shell calls.

### Capability boundary (mountless control plane)

The board container is a mountless control plane: the only volume is
`board-data` at `/data`, and there are no host project, worktree or credential
bind mounts. The plugin exposes the native `board_*` tools and the optional
legacy host workflow-command tools (`board_run_workflow_command` /
`board_report_workflow_command`). Deterministic host operations (landing git
plumbing, ticket-start branch preparation, host project/agent-file access) are
not plugin tools: the board's host bridge runs fixed
`board host-op <operation> --args-json <json>` commands through the OpenCode
session shell API using the host `board` CLI (`tools/board`, installed on the
host PATH with `host-op` support), and parses the structured JSON result.
Landing guidance files use the host OpenCode V2 file API with the host bridge
`board host-op` `fs_read_text`/`fs_write_text` as fallback. OpenCode API calls
are used first wherever the API exposes a capability; host operations cover
only what it lacks, running without a shell (argument-array git operations,
absolute-path filesystem operations). Project, main-checkout and worktree
paths are opaque host-local handles, so the board stays compatible with
OPENCO-16 per-node path mapping. If the host `board` CLI with `host-op`
support is missing or **outdated**, or the OpenCode V2 session shell API is
unavailable, the board **fails closed** with an actionable error; there is no
container-side shell or direct host fallback. A missing or outdated plugin
likewise fails closed for the plugin's own native tools.

## Prerequisites

1. **OpenCode V2** (2.x; this plugin targets V2 only). Check with
   `opencode --version`. V1-style packages (`@opencode-ai/plugin` with a
   returned `{ tool, … }` object) do not load in V2 — if `opencode-board`
   never appears in `opencode plugin list`, confirm you are on V2 first.
2. **A board server already running separately** — Docker Compose
   (`docker compose up -d`, per the [Quickstart](../README.md#quickstart)) or
   `cargo run`. The plugin does **not** launch or manage it; install the
   plugin only alongside a running server (mode 1 above).
3. **Network reachability:** the host OpenCode process must be able to reach
   the board at the advertised `BOARD_URL` (default
   `http://127.0.0.1:8787`). With the default Compose setup the board binds
   the host port directly (host networking, no port mapping), so loopback
   works on the host.
4. **Host shell environment for workflow commands:** the OpenCode process
   environment supplies the host user's `$HOME`, `SSH_AUTH_SOCK`, git
   credentials and login-shell `PATH`/toolchains to workflow commands. Make
   sure the OpenCode service is started in an environment where your SSH
   agent and dev toolchains are visible (avoid mounting `~/.ssh` into the
   board container). The board does not run workflow commands itself.
5. **Host `board` CLI with `host-op` support:** deterministic host
   operations (landing git plumbing, ticket-start branch preparation,
   project/agent filesystem access) run through the same session shell API as
   `board host-op <operation> --args-json <json>`, so a current `tools/board`
   CLI must be installed on the host OpenCode process's `PATH` (for example
   `install -m 0755 tools/board ~/.local/bin/board`) and its `board host-op`
   subcommand must work. An older/**outdated** CLI without `host-op` makes
   host operations fail closed with an actionable error. The CLI needs no
   board token for `host-op`.
6. **OpenCode session shell API:** workflow commands and host operations run
   via `POST /api/session/{sessionID}/shell` with a body containing only
   optional `id` and required `command` (`additionalProperties: false`),
   returning `204 No Content` and running in the session's working
   directory, so the host must be an OpenCode V2 version (v2.4.5+) that
   exposes the session shell API. Results are retrieved from the session
   shell message and/or `GET /api/shell/{id}` +
   `/api/shell/{id}/output`; `BOARD_*` vars like `BOARD_CARD_ID` are
   propagated in the command text. OpenCode v2.4.5's session shell API
   executes the command directly and does not enforce agent-file permission
   entries, so no additional agent configuration is needed; any non-2xx
   response (including HTTP 403) fails closed with an actionable shell API
   error naming the command and status. Long-running landing tests (up to
   1800s) are bounded by the configured workflow timeout, not a short shared
   HTTP timeout.

## Install

Default (auto-updating canary tracking `main`):

```sh
opencode plugin add 'github:fayaaz/opencode-board#main::path:plugin'
```

Pinned release (reproducible; stays pinned until you update — see
[Update / uninstall](#update--uninstall) below). Releases use
`plugin-vX.Y.Z` tags matching `plugin/package.json`:

```sh
opencode plugin add 'github:fayaaz/opencode-board#plugin-v0.1.0::path:plugin'
```

Then **restart OpenCode** — quit and relaunch it (restart the host service
too if you run OpenCode via `opencode service`). Plugins load at OpenCode
startup: a session that was already running does not gain the tools until
OpenCode reloads.

### Global vs project config

`opencode plugin add` writes the spec to the **global** config,
`~/.config/opencode/opencode.json(c)`, under the `plugins` array — so the
plugin is available in every project on that host. A project can instead
carry the same spec manually in its own `opencode.json(c)` or
`.opencode/opencode.json(c)` (per-project install only; remove it there to
uninstall for that project):

```jsonc
{
  "plugins": [
    "github:fayaaz/opencode-board#main::path:plugin"
  ]
}
```

Use the pinned spec (`…#plugin-v0.1.0::path:plugin`) instead of `#main` for
a pinned project install. After any manual config edit, restart OpenCode as
above.

**Dev-only:** contributors testing an unmerged checkout may point a config
at a local `./plugin` path instead of a GitHub spec. That path is dev-only —
normal installs use the GitHub specs above, and a local path belongs in no
committed project config.

## Verify

Work through these in order; each step has an expected result.

1. **Plugin loads.** Run:

   ```sh
   opencode plugin list
   ```

   Expected: a row with ID `opencode-board` (package
   `@fayaaz/opencode-board`) appears. If it is absent, the spec is not in
   the config OpenCode loaded (global vs project — see above), OpenCode was
   not restarted after installing, or you are on V1 — see
   [Troubleshooting](#troubleshooting). (Project workflow shell commands
   use OpenCode's own session shell API `/shell`, not plugin tools; check the
   V2 version and shell API availability if those fail.)
2. **Board server is up (separately).** On the host, the board health check
   answers, e.g. `curl -fs http://127.0.0.1:8787/healthz` (use your
   `BOARD_PORT` if you changed it), or `docker compose ps` shows the
   container healthy. The plugin never starts this server for you.
3. **`/board` shows connection/project status.** In a **dispatched session**
   (create a card, move it to **Ready**, let the coordinator dispatch it),
   run `/board` (optionally `/board in-progress` to filter by list kind).
   Expected: a read-only snapshot of the token's project is presented. For
   the explicit connection fields, the `board_status` tool reports `url`,
   `reachable`, `healthStatus`, `tokenValid`, and `projectCount`. In a
   normal (non-dispatched) session, `/board` instead explains that native
   tools only work in a session dispatched by OpenCode Board — that is the
   expected plugin-alone behaviour, not an install failure.
4. **One `board_*` tool succeeds in a dispatched session.** In that same
   dispatched session, ask the agent to call `board_status` (or
   `board_list_cards`). Expected: a JSON tool result — `reachable: true`,
   `tokenValid: true`, and the project's cards — with no error. This is the
   acceptance check: repeat it after any reinstall/update.

## Update / uninstall

- **Branch (canary) installs — `#main`:** OpenCode re-checks branch-based
  Git plugins on startup and every 24 hours (daily auto-check), so new
  commits on `main` are picked up automatically after a restart. To update
  immediately: `opencode plugin update`, then restart OpenCode.
- **Pinned installs — `#plugin-vX.Y.Z`:** stay pinned at that tag until you
  run `opencode plugin update`. `opencode plugin check` reports outdated
  plugins. To move between versions, remove the old spec and add the new
  one (or edit the spec string in config), then restart OpenCode.
- **Uninstall / revert:** remove the spec from config, then restart
  OpenCode:

  ```sh
  opencode plugin remove 'github:fayaaz/opencode-board#main::path:plugin'
  ```

  (Use whichever spec you installed — the `#main` canary or the pinned
  `#plugin-vX.Y.Z` one.) The manual equivalent is deleting that exact
  string from the `plugins` array in `~/.config/opencode/opencode.json(c)`
  (global install) or in the project's `opencode.json(c)` /
  `.opencode/opencode.json(c)` (project install). Uninstalling only removes
  the plugin; the board server and the `board` CLI are unaffected and keep
  working exactly as before.

## Troubleshooting


### Workflow shell commands fail

Workflow commands run through OpenCode's session shell API (`POST
/api/session/{sessionID}/shell`, body `{id?, command}` only, `204 No
Content`, running in the session's working directory) — the `opencode-board`
plugin is not required for them. The board reads the outcome from the
session shell message or `GET /api/shell/{id}` + `/api/shell/{id}/output`,
polling until a terminal `exited`/`timeout`/`killed` status or the
configured timeout.

- **Shell API error (any non-2xx response, including `403`)**: the board
  reports a shell API error naming the command and HTTP status and does not
  treat the command as completed; the action is safely retryable. OpenCode v2.4.5's session
  shell API does not enforce agent-file permission entries; do not work
  around the error with a subagent, Code Mode, plugin host shell, or
  container `sh -c`.
- **Shell API unavailable (`404`/`405` or "shell API is unavailable")**: the
  host OpenCode version does not expose the session shell API. Upgrade to a
  V2 OpenCode version with `/api/session/{sessionID}/shell` support, then
  retry. There is no container `sh -c` fallback; the board fails closed
  rather than running with the wrong environment.
- **Environment/PATH issues**: make sure the OpenCode host service can see
  your SSH agent and toolchains (host networking/credentials); the board
  container never runs these commands.

**Host operation fails ("board host-op" / "host operation ... could not run" / "not structured JSON")**: the board is running with `BOARD_HOST_BRIDGE=opencode` and executes fixed operations as `board host-op <operation> --args-json <json>` through the OpenCode session shell API. An **outdated** or missing host `board` CLI (one without `host-op` support) makes the operation fail closed with no container-side host filesystem/git fallback. Install/update the host CLI from this repository's `tools/board` (ensure it is on the OpenCode process's `PATH`, e.g. `install -m 0755 tools/board ~/.local/bin/board`), confirm the host OpenCode V2 session shell API is available, then retry the card action. No plugin update or board token is needed for `board host-op`. The operation runs host-side with the OpenCode process's permissions, so a git/filesystem error also means checking that host user's access to the project path.

### Plugin not loading

- **V1 vs V2:** the plugin targets OpenCode V2 only; V1-style packages do
  not load. Confirm `opencode --version` reports 2.x, then install with the
  exact command above and restart OpenCode.
- **Not in `opencode plugin list`:** the spec is missing from the config
  OpenCode actually loaded. `opencode plugin add …` writes the **global**
  config (`~/.config/opencode/opencode.json(c)`); a spec you added by hand
  to a project `opencode.json(c)` / `.opencode/opencode.json(c)` only loads
  in that project. Re-run the add command (or fix the config), restart.
- **Stale cache / old version:** branch installs re-check on startup and
  every 24 hours, and pinned installs never move on their own — run
  `opencode plugin update`, restart OpenCode, and re-check with
  `opencode plugin list`. If a stale copy still loads, remove the spec
  (`opencode plugin remove …`), re-add it with `opencode plugin add …` to
  force a fresh fetch, and restart again.
- **Tools missing in an old session:** plugins load at OpenCode startup —
  restart OpenCode; already-open sessions do not gain `board_*` tools
  mid-flight.

### Board server not reachable

Tools surface the failure as a tool error: connection failures read
`could not reach board at <BOARD_URL>: <reason>`, and HTTP failures read
`board request failed (HTTP <status>): <server error>` — the status and
server message are never swallowed. `board_status` reports
`reachable: false` in the same situation. Check, in order:

1. The board server is actually running separately (`docker compose ps`,
   service logs, or `cargo run` still up) and answers at its host port:
   `curl -fs http://127.0.0.1:8787/healthz` (adjust for `BOARD_PORT`).
2. `BOARD_URL` in the dispatch prompt matches where the server listens
   (default `http://127.0.0.1:8787`). A wrong host/port here is the usual
   cause; fix the board's advertised URL (see `BOARD_URL` in the
   [Configuration](../README.md#configuration)) and redispatch.
3. **Host networking:** with the default Compose setup the board shares the
   host network namespace and binds its `PORT` directly on the host, so
   the host OpenCode process reaches it on loopback. If you moved the board
   (different host, container-only name, changed port mapping), make
   `BOARD_URL` a URL the OpenCode host can actually reach, and check the
   board's own [Troubleshooting](../README.md#troubleshooting) section for
   board-vs-OpenCode reachability.

### 401: token expired or revoked

A `401` (`board token expired or revoked (HTTP 401)`) means the session's
cached per-card token was rejected — it expired (24 h TTL), was rotated
when an attachment needed a `board download` command, or was revoked when
its card reached Done/Blocked or its session was interrupted. Normal
follow-ups (Request changes, a sent card comment) keep a still-valid token,
so they are not a way to recover from a 401. On a 401 the plugin's session
cache is cleared and the error is reported; it never retries with another
credential. Remedy: get a **fresh dispatch** — send the card back
(Retry → Ready) to redispatch. In a dispatched session `board_status`
shows this as `tokenValid: false`.

**Never ask the user for a token** (and never paste one into plugin config
or options): tokens only ever arrive via a board dispatch prompt. If you
have no fresh token, fall back to telling the user — or use the `board`
CLI with a `BOARD_TOKEN=... BOARD_URL=...` prefix from a dispatch prompt
when one is available.

### "No board credentials for this session"

This is the expected plugin-alone result in a session that was not
dispatched by OpenCode Board (no `BOARD_TOKEN`/`BOARD_URL` prompt seen):
install succeeded, but native tools need a dispatched session. Verify in a
dispatched session (Verify step 4), or use the `board` CLI fallback with a
dispatch token prefix.

## Copy-paste snippet (AGENTS.md / prompt)

Paste the block below into a project's `AGENTS.md`, or send it verbatim as a
prompt to an agent with no prior knowledge. It is self-contained:

```markdown
## OpenCode Board plugin (opencode-board)

Install and verify the optional OpenCode V2 plugin that gives agents
native `board_*` tools. Full procedure:
https://github.com/fayaaz/opencode-board/blob/main/docs/opencode-plugin-install.md

Two modes: (1) plugin installed in OpenCode + a board server already
running separately (required) — tools work in board-dispatched sessions;
(2) plugin alone — tools error until a board-dispatch token exists in
the session. The plugin never launches the board server.

1. Check prerequisites: `opencode --version` must be V2 (2.x) — V1-style
   packages do not load. A board server must already be running
   separately (Docker Compose per the repo README Quickstart, or
   `cargo run`); check `curl -fs http://127.0.0.1:8787/healthz` (adjust
   for BOARD_PORT). If it is down, tell the user to start it — installing
   the plugin does not start it.
2. Install (default, auto-updating canary from main):
   `opencode plugin add 'github:fayaaz/opencode-board#main::path:plugin'`
   Pinned alternative:
   `opencode plugin add 'github:fayaaz/opencode-board#plugin-v0.1.0::path:plugin'`
   (`plugin-vX.Y.Z` tags; pinned until `opencode plugin update`).
   `opencode plugin add` writes the spec to the global config
   (~/.config/opencode/opencode.json(c), `plugins` array); for a
   per-project install, add the same spec manually to the project's
   opencode.json(c) or .opencode/opencode.json(c) instead.
3. Restart OpenCode (quit and relaunch; restart the host service if used)
   so the plugin loads, then verify loading yourself:
   `opencode plugin list` must show ID `opencode-board`.
4. Verify behaviour only in a session dispatched by OpenCode Board
   (create a card, move it to Ready, let the coordinator dispatch):
   `/board` shows the read-only project snapshot, `board_status` reports
   url/reachable/tokenValid/projectCount, and one `board_list_cards`
   call returns cards as JSON. In any other session a
   "no board credentials" tool error and an explanatory `/board` reply
   are EXPECTED (plugin-alone mode), not an install failure.
5. Rules: the per-card token comes only from the dispatch prompt
   (BOARD_TOKEN=... BOARD_URL=...); there is no token/password config
   option — never ask the user for a token and never put one in config.
   A 401 means expired/revoked: the plugin cache is cleared and a fresh
   dispatch (follow-up prompt / Retry) is needed. Comment the outcome
   before moving a card to done or blocked (token revoked there).
   Updates: `#main` installs auto-check daily (startup + every 24 hours),
   pinned installs need `opencode plugin update`; uninstall with
   `opencode plugin remove '<spec>'` or by deleting the spec from the
   config's `plugins` array, then restart OpenCode. The `board` CLI
   (BOARD_TOKEN=/BOARD_URL= prefixes) remains the fallback.
```

## Notes

- The plugin is a thin client over the existing board HTTP API: it adds no
  endpoints, tokens, or board-server lifecycle management, and the board
  and `board` CLI work unchanged without it. Native attachment tools
  (`board_list_attachments`, `board_upload_attachment`,
  `board_download_attachment`) and `board_wait` are available in the
  plugin; the `board` CLI remains the fallback. Relative attachment paths
  resolve against the session's working directory (the card worktree), not
  the OpenCode server process cwd.
- Design, versioning (`plugin-vX.Y.Z` tags), and scope:
  [`docs/opencode-plugin.md`](opencode-plugin.md). Package README:
  [`plugin/README.md`](../plugin/README.md).
