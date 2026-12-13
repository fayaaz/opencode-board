# @fayaaz/opencode-board

Optional **V2 server plugin** for OpenCode: a thin client for the
[OpenCode Board](https://github.com/fayaaz/opencode-board) — `board_*`
tools, a read-only `/board` command, and an embedded `opencode-board`
skill. It reuses the per-card dispatch token; it does not launch, stop,
or configure the board server, and the `board` CLI remains the fallback
(and the only v1 path for attachments and `board wait`).

Install (auto-updated canary from `main`):

```sh
opencode plugin add 'github:fayaaz/opencode-board#main::path:plugin'
```

Pinned release:

```sh
opencode plugin add 'github:fayaaz/opencode-board#plugin-v0.1.0::path:plugin'
```

Design, versioning (`plugin-vX.Y.Z` tags), and scope: see
[`docs/opencode-plugin.md`](../docs/opencode-plugin.md) in the repository
root. Agent/human install, verify, update, uninstall, and troubleshooting
instructions (prerequisites, global vs project config, restart, the two
modes, and a copy-paste AGENTS.md snippet): see
[`docs/opencode-plugin-install.md`](../docs/opencode-plugin-install.md).
There is no build step — OpenCode transpiles the TypeScript at runtime.
Tests: `bun test plugin` from the repository root.
