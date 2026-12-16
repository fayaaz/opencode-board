// The embedded `opencode-board` skill, registered via `ctx.skill.transform` (autoinvoke).
//
// The skill teaches dispatched agents the board lifecycle and when to
// prefer the board_* tools over the CLI. Wording here is workflow
// content: changing it is a plugin minor, not a major.

export const BOARD_SKILL_ID = "opencode-board";
export const BOARD_SKILL_NAME = "OpenCode Board";
export const BOARD_SKILL_DESCRIPTION =
  "Manage OpenCode Board cards with the board_* tools (comment-before-Done, the Review gate, CLI fallback).";

export const BOARD_SKILL_CONTENT = `# OpenCode Board workflow

You are working in a session dispatched from the OpenCode Board. Manage
cards with the \`board_*\` tools first; they reuse the per-card dispatch
token automatically. Image attachments and waiting are native tools too.
The \`board\` CLI (prefix every call with
\`BOARD_TOKEN=... BOARD_URL=...\`) remains the fallback for every
operation.

## Card lifecycle

Lists, in order: \`backlog -> ready -> in_progress -> review -> done\`,
plus \`blocked\`.

- **backlog -> ready** is a human move (drag or \`board move\`).
- **ready** cards are dispatched by the coordinator: a worktree and this
  session are created, and the card moves to \`in_progress\`.
- **in_progress**: do the work, then report. Tools: \`board_list_cards\`,
  \`board_get_card\`, \`board_create_card\`, \`board_update_card\`,
  \`board_move_card\`, \`board_comment_card\`, \`board_assign_card\`,
  \`board_list_links\`, \`board_create_link\`, \`board_delete_link\`,
  \`board_list_attachments\`, \`board_upload_attachment\`,
  \`board_download_attachment\`, \`board_wait\`, \`board_review_verdict\`,
  \`board_status\`.
- **review** is a human gate: nothing merges or completes automatically.
  On approval the board's landing job merges and tests before Done; the
  human may instead request changes (feedback arrives as a new prompt in
  this session) or interrupt (card back to ready). Move your card to
  \`review\` when the work is ready for that gate — do not try to land,
  merge, or mark it done yourself unless told to.
- **blocked** means a human or agent question is pending (or dispatch
  failed). Answer via the board UI / CLI; Retry returns the card to ready.

## Reviewer sessions (AI review)

When this session is a reviewer for a card in \`review\`, submit the
structured verdict with \`board_review_verdict\` (\`card_id\`, \`verdict\` =
\`approve|request_changes|needs_human\`, \`feedback\`), or from the shell:

    BOARD_TOKEN=... BOARD_URL=... board review-verdict <card-id> \\
      --verdict approve|request_changes|needs_human --feedback "..."

The session carries a short-lived **review-scoped** token that only
authorizes \`POST /api/cards/{id}/review-verdict\` for its own card/round.
It cannot edit cards, comment, land, or call human-only actions.

## The comment-before-Done rule

**Comment your outcome before moving a card to \`done\` or \`blocked\`.**
The per-card token is revoked the moment the card reaches those lists,
so a comment written afterwards is impossible. Use
\`board_comment_card\` (or \`board comment\`) first, then move.

## Tokens and errors

- Never print, log, or echo the BOARD_TOKEN. The plugin reads it from the
  dispatch prompt; the CLI reads it from the environment prefix.
- A 401 from any tool means the token expired or was revoked (revocation
  also happens at done/blocked for the token's own card). The plugin
  clears its cache and reports this; fall back to telling the user rather
  than retrying. \`board_status\` shows health + token validity.
- The token is scoped to one project and allows no card delete
  operations; the only delete route is removing a card link with
  \`board_delete_link\` (unlink), never deleting a card. Project resolution
  uses \`GET /api/projects\` and errors when zero or more than one project
  is visible.

## Card links

- \`board_list_links\` returns every link involving a card in both
  directions, including the other card's details.
- \`board_create_link\` links a card to another card (a card id or
  case-insensitive ticket key) with a relation label such as \`blocks\` or
  \`depends on\`.
- \`board_delete_link\` removes a link by id from either the source or
  target card; it deletes only the link, never a card.

## Attachments and waiting

- \`board_upload_attachment\` and \`board_download_attachment\` take a
  local \`path\`. Relative paths resolve against **this session's working
  directory** (the card worktree), never the OpenCode server process
  cwd; absolute paths are used as-is. \`~\` is not expanded.
- Only PNG, JPEG, GIF and WebP images are accepted, up to 10 MiB.
  Uploads are sniffed by magic bytes before the board sees them; downloads
  create parent directories as needed.
- \`board_wait\` polls a card until it reaches \`review\`, \`done\` or
  \`blocked\`, or the bounded timeout expires (default 600 s, max
  3600 s). It respects cancellation and returns a structured result:
  outcome plus the \`board wait\` exit code — review 0, done 2, blocked 3,
  timeout 124. A 401 still means the token expired or was revoked.

## Host workflow commands

OpenCode Board executes project workflow shell commands (pre-worktree,
landing hooks/tests/custom/PR, post-landing) directly through OpenCode's
own session shell API inside host sessions. There is no workflow prompt
block, callback, or board tool for you to call or report: just continue the
card task normally. OpenCode v2.4.5's session shell API executes the command
directly and does not enforce agent-file permission entries, so workflow
commands need no additional agent configuration; any non-2xx shell API
response fails closed with an actionable board error naming the command and
status.

The board may also dispatch a fenced \`board-host-operation\` context block
(host git or filesystem work the board container cannot do itself). Call
\`board_run_host_operation\` with the \`run_id\`; it executes exactly that
operation on the host without a shell and reports the structured result.
Never modify the operation or its parameters.

## CLI fallback

When a tool is unavailable, use:

    BOARD_TOKEN=... BOARD_URL=... board list
    BOARD_TOKEN=... BOARD_URL=... board get <card-id>
    BOARD_TOKEN=... BOARD_URL=... board comment <card-id> "Outcome: ..."
    BOARD_TOKEN=... BOARD_URL=... board move <card-id> review
    BOARD_TOKEN=... BOARD_URL=... board upload <card-id> screenshot.png
    BOARD_TOKEN=... BOARD_URL=... board attachments <card-id>
    BOARD_TOKEN=... BOARD_URL=... board download <card-id> <attachment-id> screenshot.png
    BOARD_TOKEN=... BOARD_URL=... board links <card-id>
    BOARD_TOKEN=... BOARD_URL=... board link <card-id> <target> --relation blocks
    BOARD_TOKEN=... BOARD_URL=... board unlink <card-id> <link-id>
    BOARD_TOKEN=... BOARD_URL=... board review-verdict <card-id> --verdict approve --feedback "..."
    BOARD_TOKEN=... BOARD_URL=... board wait <other-card-id> --timeout 600

\`board wait\` exit codes: 0 = review, 2 = done, 3 = blocked,
124 = timeout, 1 = error (including an expired or revoked token).
`;

export interface BoardSkillFactories {
  id?: (value: string) => unknown;
  name?: (value: string) => unknown;
  path?: (value: string) => unknown;
}

export interface BoardSkillInfo {
  id: unknown;
  name: unknown;
  description: string;
  autoinvoke: boolean;
  path: unknown;
  content: string;
}

/**
 * Build the embedded skill definition. `factories` are the branding
 * helpers from `@opencode/plugin` (`Skill.ID.make`, …) when available;
 * the plain strings are the same values at runtime.
 */
export function createBoardSkill(locationDirectory?: string, factories: BoardSkillFactories = {}): BoardSkillInfo {
  const base = (locationDirectory ?? "").replace(/\/+$/, "");
  const path = `${base}/.opencode/skills/${BOARD_SKILL_ID}/SKILL.md`;
  return {
    id: factories.id ? factories.id(BOARD_SKILL_ID) : BOARD_SKILL_ID,
    name: factories.name ? factories.name(BOARD_SKILL_NAME) : BOARD_SKILL_NAME,
    description: BOARD_SKILL_DESCRIPTION,
    autoinvoke: true,
    path: factories.path ? factories.path(path) : path,
    content: BOARD_SKILL_CONTENT,
  };
}

/** The slice of the V2 skill editor this plugin uses. */
export interface SkillEditorLike {
  add: (skill: BoardSkillInfo) => void;
}

export function addBoardSkill(editor: SkillEditorLike, skill: BoardSkillInfo): void {
  editor.add(skill);
}
