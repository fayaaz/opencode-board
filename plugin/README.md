# @fayaaz/opencode-board

Optional **V2 server plugin** for OpenCode: a thin client for the
[OpenCode Board](https://github.com/fayaaz/opencode-board) — `board_*`
tools, a read-only `/board` command, and an embedded `opencode-board`
skill. It reuses the per-card dispatch token; it does not launch, stop,
or configure the board server, and the `board` CLI remains the fallback
for every operation.

Native tools cover the full agent workflow, including image attachments
(`board_list_attachments`, `board_upload_attachment`,
`board_download_attachment`) and polling (`board_wait`, the equivalent of
`board wait`). Attachment tools accept PNG/JPEG/GIF/WebP images up to
10 MiB. **Relative attachment paths resolve against the session's working
directory** (the dispatched card's worktree), not the OpenCode server
process cwd; absolute paths are used as-is.

Install (auto-updated canary from `main`):

```sh
opencode plugin add 'github:fayaaz/opencode-board#main::path:plugin'
```

Pinned release:

```sh
opencode plugin add 'github:fayaaz/opencode-board#plugin-v0.1.0::path:plugin'
```

Design, versioning (`plugin-vX.Y.Z` tags), and scope, and the
working-directory decision: see
[`docs/opencode-plugin.md`](../docs/opencode-plugin.md) in the repository
root. Agent/human install, verify, update, uninstall, and troubleshooting
instructions (prerequisites, global vs project config, restart, the two
modes, and a copy-paste AGENTS.md snippet): see
[`docs/opencode-plugin-install.md`](../docs/opencode-plugin-install.md).
There is no build step — OpenCode transpiles the TypeScript at runtime.
Tests: `bun test plugin` from the repository root.