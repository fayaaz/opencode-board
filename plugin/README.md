# @fayaaz/opencode-board

Optional **V2 server plugin** for OpenCode: a thin client for the
[OpenCode Board](https://github.com/fayaaz/opencode-board) — `board_*`
tools, a read-only `/board` command, and an embedded `opencode-board`
skill. It reuses the per-card dispatch token; it does not launch, stop,
or configure the board server, and the `board` CLI remains the fallback
for every operation.

Native tools cover the full agent workflow, including image attachments
(`board_list_attachments`, `board_upload_attachment`,
`board_download_attachment`), polling (`board_wait`, the equivalent of
`board wait`) and reviewer verdict submission (`board_review_verdict`). The
host bridge tool `board_run_host_operation` executes the board's pending host
git/filesystem/agent/project operation (from a `board-host-operation` prompt
block) without a shell and reports the structured result to the board
callback, so the containerised board needs no project bind mounts. If the
plugin is missing or outdated the board fails closed with an actionable error
instead of touching the host directly. Attachment tools accept PNG/JPEG/GIF/WebP images up to
10 MiB. **Relative attachment paths resolve against the session's working
directory** (the dispatched card's worktree), not the OpenCode server
process cwd; absolute paths are used as-is.

There is no build step — OpenCode transpiles the TypeScript at runtime —
and nothing is published to npm.

## Install

Auto-updated canary from `main`:

```sh
opencode plugin add 'github:fayaaz/opencode-board#main::path:plugin'
```

Pinned release (recommended when reproducibility matters):

```sh
opencode plugin add 'github:fayaaz/opencode-board#plugin-v0.1.0::path:plugin'
```

`opencode plugin list` should then show `opencode-board` with no errors.
Pinned installs stay on their tag until `opencode plugin update` (or a new
`opencode plugin add` with another tag); `main` installs re-check on startup
and every 24 hours.

Configuration is the optional `url` (default `http://127.0.0.1:8787`). The
board token is **not** configurable: it comes only from the board dispatch
prompt (`BOARD_TOKEN=... BOARD_URL=...`), so no credential can be left in
OpenCode config. A session that was not dispatched by the board gets an
actionable error and should use the `board` CLI fallback.

## SDK compatibility

The package targets the OpenCode **V2** plugin API only (V1 packages do not
run in V2). It is pinned to `@opencode/plugin ^2.5.1` and verified against
OpenCode **v2.4.5**. The supported window is the latest tested SDK/OpenCode
minor only: widening the window requires CI coverage against the new
OpenCode version first, in its own deliberate PR — never float on `latest`
in a release.

## Tests

From the repository root:

```sh
bun test plugin
```

Typecheck (installs the dev dependency and the SDK types first):

```sh
cd plugin && bun install && bun run typecheck   # tsc --noEmit
```

The Bun tests use a fake board HTTP server and need no running board.

## Releases and rollback

The plugin has its own semver (`plugin/package.json`) and `plugin-vX.Y.Z`
git tags, independent of the Rust crate and `.github/workflows/release.yml`.
The maintainer release process (bump, tag, SDK pin, verification) is in
[`docs/opencode-plugin.md`](../docs/opencode-plugin.md), §9.

To roll back a release, **re-pin** to the previous tag:

```sh
opencode plugin add 'github:fayaaz/opencode-board#plugin-vPREVIOUS::path:plugin'
```

Published tags are immutable; cut a new patch release instead of moving a tag.

Design, versioning (`plugin-vX.Y.Z` tags), scope, and the
working-directory decision: see[`docs/opencode-plugin.md`](../docs/opencode-plugin.md) in the repository
root. Agent/human install, verify, update, uninstall, and troubleshooting
instructions (prerequisites, global vs project config, restart, the two
modes, and a copy-paste AGENTS.md snippet): see
[`docs/opencode-plugin-install.md`](../docs/opencode-plugin-install.md).
There is no build step — OpenCode transpiles the TypeScript at runtime.
Tests: `bun test plugin` from the repository root.