# Coordinator chat parity audit vs OpenCode v2 desktop chat

Ticket: **OPENCO-107** · Scope: Coordinator Chat and the shared card-session
chat shell (`static/index.html`, `static/app.js`, `static/style.css`, the
coordinator/session transcript proxies in `src/lib.rs`).

This is a living audit, not a one-off bugfix list. Every parity area below is
mapped to either an existing automated test or a prioritized follow-up ticket
so the next regression is caught by a test or closed in a tracked change
instead of being fixed symptom by symptom.

## Method and comparison basis

- OpenCode v2 wire shapes come from the repo's captured real-shape tests:
  `tests/session_viewer.rs`, `tests/real_api_shapes.rs`,
  `tests/chat_real_shapes.rs`, `tests/session_part_types.rs`,
  `tests/chat_notice_rendering.rs`, `tests/session_stream_v2.rs`,
  `tests/session_stream.rs`, `tests/transcript_pagination.rs`.
- Desktop/WebUI composer conventions already mirrored by the board were
  checked against the shared-shell tests (`tests/chat_parity*.rs`,
  `tests/composer_parity.rs`, `tests/composer_webui_parity.rs`,
  `tests/chat_management_ui.rs`).
- Shared fixtures now pin the same OpenCode v2 shapes for both transcript and
  streaming checks:
  - `tests/fixtures/opencode_v2_chat_transcript.json` — real v2 message/part
    taxonomy (user/assistant, text/reasoning/tool/file/step, subtask/todo,
    retry, synthetic/system/shell/skill/location notices, compaction/switch
    markers, markdown, attachment, cursor metadata).
  - `tests/fixtures/opencode_v2_event_stream.json` — real v2 SSE envelopes
    (`{id,type,created,data}`), including reasoning/text/tool lifecycle
    events, duplicate full-part suppression, permission/inbox events,
    execution end states, and a second session for isolation checks.
- `tests/chat_parity_audit.rs` guards this document (all 11 required areas and
  test/ticket mappings), validates both fixtures, renders the transcript
  fixture through the shipped shared renderer, and relays the event stream
  through the real board server (fake OpenCode SSE → `/api/ws`
  `session_event`) into the shipped pure reducer.

Run the audit guards and related suites:

```sh
cargo test --test chat_parity_audit
cargo test --test js_syntax
cargo test --test chat_terminal_ui_parity
cargo test --test chat_parity --test chat_parity_shell --test chat_parity_coordinator_surface
cargo test --test stream_logic --test stream_logic_v2 --test session_stream_v2
cargo test --test chat_pagination_ui --test transcript_pagination --test chat_reload_race
cargo test --test message_actions --test message_actions_ui
```

## Priority legend

- **P1** — user-visible parity gap that can lose, duplicate, or misrepresent a
  turn; fix before the next chat feature.
- **P2** — visible state/accessibility/queue scoping gap; fix in the next
  parity pass.
- **P3** — polish/edge-case gap; track and batch with related renderer work.

## Coverage matrix (required audit areas)

| Required area | Existing automated coverage | Verdict |
| --- | --- | --- |
| Live streaming / thinking / tool status | `tests/stream_logic.rs`, `tests/stream_logic_v2.rs`, `tests/session_stream.rs`, `tests/session_stream_v2.rs`, `tests/chat_stream_wiring.rs`, `tests/chat_streaming_ui.rs`, `tests/coordinator_parts.rs`, `tests/chat_running_tool_pending_ui.rs`, `tests/chat_real_multistep.rs`, `tests/chat_multistep.rs`, `tests/chat_parity_session_stream.rs`, `tests/chat_failed_step.rs` | Covered (live activity indicator + labels, viewed child/standalone session stream matching, failed-step error semantics and coordinator partial labels; OPENCO-110 and OPENCO-114 landed). |
| Message identity / no disappearance / flash | `tests/chat_duplicate_render.rs`, `tests/chat_optimistic_transcript_preserve.rs`, `tests/chat_ordering.rs`, `tests/coordinator_chat_pending_restore.rs`, `tests/coordinator_chat_project_switch.rs`, `tests/coordinator_chat_live_flash.rs`, `tests/chat_parity_card_session_optimistic.rs` | Covered (coordinator plus card-session optimistic reconcile and inline failed/retry state; OPENCO-109 landed). |
| Transcript sync / dedup / pagination | `tests/transcript_pagination.rs`, `tests/chat_pagination_ui.rs`, `tests/chat_reload_race.rs`, `tests/coordinator_session_stream_switch.rs`, `tests/chat_stream_wiring.rs` | Covered, including shared fixture replay. |
| Pending / queued messages | `tests/coordinator_chat_inbox.rs`, `tests/coordinator_chat_pending_restore.rs`, `tests/composer_webui_parity.rs`, `tests/coordinator_chat_live.rs`, `tests/chat_queue_scoping.rs` | Covered (server-backed pending, scoped coordinator queue and persisted card-session queue; OPENCO-112 landed). |
| Retry / error / reconnect states | `tests/chat_late_reply.rs`, `tests/coordinator_chat_pending_restore.rs`, `tests/chat_stream_wiring.rs`, `tests/session_part_types.rs` (retry rendering), `tests/chat_rich_transcript.rs` (waiting/error states), `tests/chat_parity_errors.rs` | Covered (upstream error/retry rendering, inline error/failed-send retry and reconnect state; OPENCO-111 landed). |
| Session switching / history | `tests/coordinator_chat_sessions.rs`, `tests/coordinator_session_stream_switch.rs`, `tests/coordinator_chat_clear.rs`, `tests/session_views.rs`, `tests/coordinator_subagent_jump.rs`, `tests/chat_management_ui.rs`, `tests/session_management.rs`, `tests/session_management_ui.rs`, `tests/chat_parity_session_stream.rs` | Covered (coordinator history including session rename/archive/search and session-info views, child/standalone live stream and stream-state reset; OPENCO-110 landed). |
| Markdown / code rendering | `tests/chat_markdown.rs`, `tests/chat_transcript_perf.rs`, `tests/chat_rich_transcript.rs`, `tests/chat_collapsed_blocks.rs`, `tests/session_part_types.rs`, `tests/chat_notice_rendering.rs`, `tests/chat_parity_markdown_polish.rs` | Covered (escaped HTML, tables, code highlight/copy, links, markdown images/autolinks and single copy affordance; OPENCO-115 landed). |
| Attachments | `tests/composer_parity.rs`, `tests/composer_webui_parity.rs`, `tests/coordinator_webui.rs` (forwarding/validation), `tests/chat_rich_transcript.rs` (inline rendering), `tests/coordinator_chat.rs` (prompt file context), `tests/chat_parity_markdown_polish.rs` | Covered (composer/transcript plus coordinator stored-history fallback attachments; OPENCO-115 landed). |
| Copy / actions | `tests/chat_management_ui.rs`, `tests/composer_webui_parity.rs`, `tests/open_in_opencode_ui.rs`, `tests/coordinator_system_context.rs`, `tests/message_actions.rs`, `tests/message_actions_ui.rs`, `tests/chat_parity_markdown_polish.rs` | Covered (message/code/Open-in-OpenCode/edit/retry, per-message fork/revert confirmation-guarded with 501 when upstream lacks the capability, and a single per-code-block copy affordance; OPENCO-115 landed). |
| Scroll / open-state preservation | `tests/chat_streaming_ui.rs`, `tests/chat_collapsed_blocks.rs`, `tests/chat_pagination_ui.rs`, `tests/chat_transcript_perf.rs`, `tests/session_part_types.rs` | Covered for live patching, scroll anchor and `<details>` capture/restore. |
| Accessibility | `tests/chat_transcript_perf.rs`, `tests/chat_parity.rs`, `tests/coordinator_chat_layout.rs`, `tests/chat_management_ui.rs`, `tests/chat_parity_a11y.rs`, `tests/chat_parity_errors.rs` | Covered (transcript log/jump/find/keyboard, unique live ids, status roles/aria-busy, tablist/tabpanel semantics and composer combobox/listbox; OPENCO-113 landed). |

Terminal parity follow-up: `tests/chat_terminal_ui_parity.rs` pins the deeper
OpenCode terminal UI parity work on top of OPENCO-177's tabbed chat frame:
live inline slash-command output elements in both composer forms, the shared
slash palette and keyboard contract, per-tab command target routing and
tab-isolation clearing, and the CSS hooks for role glyphs, tool status icons,
code blocks, slash menus, command output and caret/working animations.

## Prioritized checklist

Rows are ordered highest priority first. Every **Gap**/ **Partial** row has a
tracking ticket; every **Covered** row points at the test(s) that guard it.

| Priority | Area | Status | Reproducible check / evidence | Tracking |
| --- | --- | --- | --- | --- |
| P1 | Message identity / card-session optimistic reconcile + failed-send state | Covered | `appendOptimisticSessionMessage` mints one stable optimistic key and reconciles with the server echo without a duplicate bubble; a rejected send removes the phantom bubble and shows an inline failed-send retry state. | OPENCO-109 (landed); tests/chat_parity_card_session_optimistic.rs |
| P1 | Live streaming / child + standalone session views and stream cache reset | Covered | `handleSessionStreamEvent` matches events against `currentSessionViewId()`/`viewedSessionId` as well as the card session, and stream state is reset/rekeyed on card/session switch so child and standalone views receive live per-part updates. | OPENCO-110 (landed); tests/chat_parity_session_stream.rs |
| P1 | Retry / error / reconnect states on live chat surfaces | Covered | Both live chat surfaces carry `#coordinator-chat-error` (role=alert) plus inline failed-send/retry state; idle reconnect mirrors into the accessible `#live-indicator` and resyncs hooks are covered. | OPENCO-111 (landed); tests/chat_parity_errors.rs |
| P2 | Pending / queued messages scoping + card-session persistence | Covered | `renderCoordinatorChatQueue` filters entries by captured project/session; `sessionChatQueue` persists under `opencode-board-session-queues` and restores keyed by card. | OPENCO-112 (landed); tests/chat_queue_scoping.rs |
| P2 | Accessibility: unique ids, modal inert, live status roles | Covered | Live DOM has no duplicate ids (jump controls unique and labelled); `#session-viewer-status` and `#live-indicator` carry `role="status"`/`aria-live="polite"` with `aria-busy`; chats use non-modal tablist/tab/tabpanel semantics and composer combobox/listbox pairs. | OPENCO-113 (landed); tests/chat_parity_a11y.rs |
| P2 | Live streaming / failed-step status semantics | Covered | `status_of_event` in `src/lib.rs` maps `session.step.failed`/`error` to `step-error`, and the reducer labels the failed step as an explicit error that settles to an idle state. | OPENCO-114 (landed); tests/chat_failed_step.rs |
| P2 | Copy / actions: one copy affordance per code block | Covered | `decorateCodeBlocks` no longer appends a second copy button when `.sv-code-copy` is already present, leaving one copy affordance per fenced block. | OPENCO-115 (landed); tests/chat_parity_markdown_polish.rs |
| P2 | Markdown / code rendering + attachments fallback | Covered | Core markdown/code/links/tables/escaping plus `markdownLite` images/autolinks covered; coordinator stored-history fallback renders stored attachments when the upstream transcript fetch fails. | OPENCO-115 (landed); tests/chat_parity_markdown_polish.rs |
| P2 | Transcript sync / dedup / pagination | Covered | Shared fixtures replay through real board relay + reducer (`tests/chat_parity_audit.rs`); pagination/dedup/sort/scroll anchor and reload race covered by `tests/transcript_pagination.rs`, `tests/chat_pagination_ui.rs`, `tests/chat_reload_race.rs`, `tests/coordinator_session_stream_switch.rs`. | tests/chat_parity_audit.rs; tests/chat_pagination_ui.rs; tests/transcript_pagination.rs; tests/chat_reload_race.rs |
| P2 | Session switching / coordinator history | Covered | Session selector/activate/new-session/preserved history and stream-state rekey covered; child/standalone streaming covered (OPENCO-110 landed). | OPENCO-110 (landed); tests/coordinator_chat_sessions.rs; tests/coordinator_session_stream_switch.rs; tests/coordinator_chat_clear.rs |
| P2 | Pending / queued coordinator server-backed turns | Covered | Durable turn admission ids, pending bubble restore, inbox proxy/cancel and queue mode covered; scoping/persistence covered (OPENCO-112 landed). | OPENCO-112 (landed); tests/coordinator_chat_inbox.rs; tests/coordinator_chat_pending_restore.rs; tests/composer_webui_parity.rs |
| P2 | Scroll / open-state preservation | Covered | Incremental patch decisions, near-bottom auto-scroll, jump-to-latest, scroll-anchor prepend and `<details>` capture/restore are covered by tests. | tests/chat_streaming_ui.rs; tests/chat_collapsed_blocks.rs; tests/chat_pagination_ui.rs; tests/chat_transcript_perf.rs |
| P3 | Live streaming / thinking / tool status (core) | Covered | v2 SSE normalization/status mapping, pure reducer, coordinator partial tool history, running-tool pending state, activity labels and multi-step capture are covered; fixture replay added. | tests/chat_parity_audit.rs; tests/stream_logic_v2.rs; tests/session_stream_v2.rs; tests/coordinator_parts.rs; tests/chat_running_tool_pending_ui.rs |
| P3 | Retry / error / reconnect (upstream rendering + resync hooks) | Covered | Upstream retry parts/messages, late reply durability, reconnect resync hooks and waiting states are covered; inline send UX covered (OPENCO-111 landed). | OPENCO-111 (landed); tests/session_part_types.rs; tests/chat_late_reply.rs; tests/chat_stream_wiring.rs; tests/chat_rich_transcript.rs |
| P3 | Message identity / coordinator duplicate render | Covered | Optimistic append preserves rendered transcript, full transcript supersedes live holders/optimistic nodes, pending restore keys by durable turn id, ordering is newest-last. | tests/chat_duplicate_render.rs; tests/chat_optimistic_transcript_preserve.rs; tests/coordinator_chat_pending_restore.rs; tests/chat_ordering.rs |
| P3 | Markdown / code rendering (core) | Covered | Escaped markdown common blocks/tables/checklists/code highlighting/copy, safe links and linear scaling covered; fixture render verifies XSS escaping. | tests/chat_parity_audit.rs; tests/chat_markdown.rs; tests/chat_transcript_perf.rs; tests/chat_rich_transcript.rs |
| P3 | Attachments (composer + transcript) | Covered | Both composers forward validated inline files; transcript renders image thumbnails/file chips; coordinator WebUI forwards file parts. | tests/composer_parity.rs; tests/composer_webui_parity.rs; tests/coordinator_webui.rs; tests/chat_rich_transcript.rs |
| P3 | Accessibility (transcript mechanics) | Covered | Transcript `role=log`/`aria-live`, keyboard End/Home, find bar, jump-to-latest accessible names and reduced-motion handling are covered; structural accessibility covered (OPENCO-113 landed). | OPENCO-113 (landed); tests/chat_transcript_perf.rs; tests/chat_parity.rs; tests/chat_management_ui.rs |
| P3 | Copy / actions (message + Open in OpenCode) | Covered | Per-message copy, code copy hooks, edit/retry, per-message fork/revert (confirm-guarded; unsupported upstream explained as 501, never faked) and Open in Desktop / Copy CLI / session id with feedback are covered; single code-copy affordance covered (OPENCO-115 landed). | OPENCO-115 (landed); tests/chat_management_ui.rs; tests/open_in_opencode_ui.rs; tests/composer_webui_parity.rs; tests/message_actions.rs; tests/message_actions_ui.rs |

## Reproducible gap details

The following checks were the static/behavioural repros used to file the
follow-up tickets; all seven have since landed and are now guarded by the
tests named on each item (original repro text kept for history).

1. **OPENCO-109 (card-session optimistic identity/failure).** Send a message
   in the card-session modal and watch `#session-viewer-body`: the optimistic
   node key is `optimistic-<timestamp>` while the reloaded server message uses
   `s:<message-id>`; `renderSessionTranscript` passes
   `keepOptimistic: sessionChatSendInFlight || coordinatorChatSendInFlight`
   during `sendSessionChatWith`, so both nodes remain until the next 30s
   poll. Reject `POST /api/cards/{id}/session-prompt` and the optimistic node
   remains alongside the restored draft with only global `#app-message` text.
   **Landed:** the composer mints one stable optimistic key and reconciles it
   with the server echo without a duplicate bubble; a rejected send removes
   the phantom bubble and shows an inline failed-send/retry state
   (`tests/chat_parity_card_session_optimistic.rs`).
2. **OPENCO-110 (child/standalone streaming).** Open a `task`/`subtask`
   “Jump into session” child or a coordinator subagent viewer and inspect
   `#session-viewer-session-id`; emit an upstream SSE event for that child
   session id. `handleSessionStreamEvent` compares against
   `currentCard.session_id` (parent card) only, so the reducer is not fed and
   the view waits for the slow poll. Switching cards also leaves
   `sessionStreamState` carrying the previous session's seq/epoch.
   **Landed:** `handleSessionStreamEvent` matches
   `viewedSessionId`/`currentSessionViewId()` as well as the card session, and
   switching cards resets/rekeys `sessionStreamState`
   (`tests/chat_parity_session_stream.rs`).
3. **OPENCO-111 (inline errors/retry/reconnect).** Grep the live
   `#coordinator-chat-section` in `static/index.html`: there is no
   `#coordinator-chat-error`; the only element with that id lives inside the
   detached `#chat-shell-template` clone. Both `sendCoordinatorChatMessage`
   and `sendSessionChatWith` catch blocks call `setMessage(...)` only. There
   is no failed-message row/Retry button. Reconnect relabels a busy activity
   indicator (`setChatConnectionActivity`) but idle reconnect state is just
   the global `#live-indicator` (no live-region semantics).
   **Landed:** both live chat surfaces carry `#coordinator-chat-error`
   (`role="alert"`), failed-send rows with inline Retry, and an accessible
   `#live-indicator` reconnect state that mirrors idle/busy and resyncs
   (`tests/chat_parity_errors.rs`).
4. **OPENCO-112 (queue scope/persistence).** Queue a coordinator message while
   busy, then switch to another project: `renderCoordinatorChatQueue` maps
   every `coordinatorChatQueue` entry regardless of its captured target. Queue
   a card-session message and reload: `sessionChatQueue` is an in-memory array
   with no storage key (coordinator has `opencode-board-coordinator-queues`).
   **Landed:** `renderCoordinatorChatQueue` filters entries by captured
   project/session, and `sessionChatQueue` persists under
   `opencode-board-session-queues` and restores keyed by card
   (`tests/chat_queue_scoping.rs`).
5. **OPENCO-113 (accessibility structure).** Search `static/index.html` for
   `id="session-jump-latest"` and `id="session-viewer-jump-latest"` (both
   duplicated); `#session-viewer-status` and `#live-indicator` have no
   `role="status"`/`aria-live` (unlike the live coordinator status/activity
   regions); open the modal and confirm the background is neither `inert` nor
   `aria-hidden`.
   **Landed:** live DOM ids are unique
   (`session-jump-latest`/`session-viewer-jump-latest` each appear once and
   are labelled); `#session-viewer-status` and `#live-indicator` are
   `role="status"` live regions with `aria-busy`, and chats use non-modal
   tablist/tabpanel semantics (`tests/chat_parity_a11y.rs`).
6. **OPENCO-114 (failed-step semantics).** In `src/lib.rs`
   `status_of_event`, `session.step.failed` is grouped with
   `session.step.started`/`ended` returning `running`; a failed step has no
   explicit error transition or label until a later execution/idle event.
   **Landed:** `status_of_event` in `src/lib.rs` maps
   `session.step.failed`/`error` to `step-error`, and the reducer labels the
   failed step as an explicit error that settles idle
   (`tests/chat_failed_step.rs`).
7. **OPENCO-115 (renderer/copy/fallback polish).** Run
   `markdownLite("![alt](https://example.com/a.png)")` in a JS harness: it is
   not turned into an image. Render any fenced block through
   `sessionMessageHtml`: both `.sv-code-copy` (block header) and
   `.sv-code-copy-btn` (`decorateCodeBlocks` appended inside `pre.sv-code`)
   exist. Force `/coordinator-chat/transcript` to fail after sending a file;
   `renderCoordinatorChatMessage` renders the body but not `files`.
   **Landed:** `markdownLite("![alt](https://example.com/a.png)")` renders an
   image and bare autolinks become links; `decorateCodeBlocks` adds no second
   copy button; the coordinator stored-history fallback renders stored user
   attachments when `/coordinator-chat/transcript` fails
   (`tests/chat_parity_markdown_polish.rs`).

## OpenCode terminal UI parity (OpenCode v2.4.5 TUI audit)

This section records a surface-by-surface audit of the live OpenCode v2.4.5
terminal UI (TUI) against the board chat (coordinator chat and the shared
card-session shell). It complements the desktop/WebUI parity audit above and
does not replace it. Each observed TUI surface lists a board status (`Covered`,
`Partial`, `Gap`, or `Intentionally unsupported`), the existing tests that
guard landed behaviour, and the linked follow-up ticket. Implementation
follow-ups carry the `opencode-parity` label; cards still in flight are marked
**in progress** / **in review** and are not claimed as landed here.

### 1. Slash command catalog and `/help` modal

- **Observed TUI surface:** typing `/` opens the slash-command catalog and
  `/help` opens a modal explaining every command and alias.
- **Board status:** Partial. The composer implements a slash command menu with
  built-ins `/compact`, `/undo`, `/redo` and `/help`, merged with custom
  OpenCode commands read from upstream `GET /api/command` (the board exposes
  them through `GET /api/opencode/commands`). `/help` renders the explanation
  in the board message banner (`#app-message`), not as a modal, and full
  catalog/alias parity is still in flight.
- **Guarding tests:** `tests/composer_webui_parity.rs`
  (`commands_endpoint_merges_builtins_with_upstream`,
  `session_command_builtins_compact_undo_redo_help`,
  `session_command_unknown_is_explained_not_sent`,
  `coordinator_command_forwards_and_validates`).
- **Follow-up:** OPENCO-184 (**in progress**) — full TUI slash-command catalog,
  aliases and `/help` modal.

### 2. Ctrl+P command palette, Shift+Tab agent switch and prompt history

- **Observed TUI surface:** `Ctrl+P` opens a command palette, `Shift+Tab`
  cycles the active agent, and Up/Down navigates prompt history.
- **Board status:** Gap. The web chat does not implement a `Ctrl+P` command
  palette, `Shift+Tab` agent switching (agents are selected from the
  composer/header selector instead) or prompt history recall.
- **Guarding tests:** existing composer conventions (slash/@ menus,
  drag-and-drop, queue-while-busy, edit/retry) are covered by
  `tests/composer_webui_parity.rs`; the TUI palette/history itself has no
  board coverage yet.
- **Follow-up:** OPENCO-179 (**in progress**) — command palette (`Ctrl+P`),
  Shift+Tab agent cycle and prompt history.

### 3. @-mention skills, agents and files (type tags and groups)

- **Observed TUI surface:** `@` opens a mention picker with skills, agents and
  files, organised with type tags and groups.
- **Board status:** Partial. The `@-mention` picker offers project agents and
  project files found through the upstream find proxy, but TUI-style skill
  mentions, type tags and group headings are not present yet.
- **Guarding tests:** `tests/composer_webui_parity.rs`
  (`project_files_endpoint_proxies_upstream_find`,
  `frontend_composer_parity_hooks`) and `tests/chat_parity_a11y.rs`
  (`composer_slash_at_menu_combobox_listbox_semantics_and_pure_aria_state`).
- **Follow-up:** OPENCO-183 (**in review**) — @-mention picker includes skills,
  TUI type tags and ordering.

### 4. Grouped tool runs

- **Observed TUI surface:** consecutive tool calls collapse into a single
  summary row such as `+ N commands, M reads, K tools` that expands to the full
  call list.
- **Board status:** Gap. The board renders every tool part individually
  (`sv-tool`, with status/output/diff); it does not collapse a consecutive
  tool run into a grouped summary row.
- **Guarding tests:** `tests/chat_parity_audit.rs` renders tool parts from the
  shared transcript fixture; `tests/session_part_types.rs` and
  `tests/chat_rich_transcript.rs` cover individual tool rendering.
- **Follow-up:** OPENCO-180 (**in review**) — collapse consecutive tool runs
  into OpenCode TUI-style grouped summaries.

### 5. Session insights sidebar (context %, token table, TPS/TTFT/runtime)

- **Observed TUI surface:** a session insights sidebar shows context usage
  percentage, a token table (input/output/reasoning/cache), and throughput
  metrics: TPS (tokens per second), TTFT (time to first token) and total
  runtime.
- **Board status:** Partial. The board summarises token usage and per-message
  usage (tokens, cost, duration), but has no session insights sidebar, no
  context % meter, no aggregate token table and no TPS, TTFT or runtime
  metrics.
- **Guarding tests:** `tests/chat_parity_audit.rs` (fixture usage/tokens
  render) and `tests/chat_rich_transcript.rs`.
- **Follow-up:** OPENCO-181 (**in review**) — session insights sidebar, context
  usage, composer model line and per-turn footer stats.

### 6. Per-turn assistant footer

- **Observed TUI surface:** each assistant turn ends with a compact footer of
  turn statistics (model, duration, tokens).
- **Board status:** Partial. Assistant messages render an inline metadata line
  (`sv-meta-agent`, `sv-meta-model`, `sv-meta-time`, `sv-meta-usage`) from the
  upstream message metadata, which is a per-message meta row rather than the
  dedicated TUI per-turn footer.
- **Guarding tests:** `tests/chat_parity_audit.rs` (`sv-meta-usage` on the
  final assistant fixture message) and `tests/chat_rich_transcript.rs`.
- **Follow-up:** OPENCO-181 (**in review**).

### 7. Composer model/status line

- **Observed TUI surface:** the composer carries a single model/status line
  showing the active model and session status.
- **Board status:** Partial. The shared chat shell provides a model selector
  (`#chat-model-select`) and a status span in the shell header/composer area,
  not the TUI's single combined composer model/status line.
- **Guarding tests:** `tests/chat_parity_shell.rs` (shared shell header
  controls), `tests/chat_parity_coordinator_surface.rs` and
  `tests/coordinator_chat_model.rs` (model selector), and
  `tests/chat_parity_a11y.rs` (status region roles).
- **Follow-up:** OPENCO-181 (**in review**).

### 8. Shell mode (`!command`)

- **Observed TUI surface:** typing `!` switches the composer into Shell mode,
  runs the command and shows the inline shell output in the transcript.
- **Board status:** Partial. Shell message parts already render as `sv-shell`
  with command and output (`tests/chat_parity_audit.rs`, fixture `msg_shell`),
  but the composer has no `!` Shell mode input to run commands.
- **Follow-up:** OPENCO-182 (**in review**) — TUI shell mode (`!command`) and
  inline shell output in chat.

### 9. Streaming, tabs and persistence regressions

- **Board status:** Covered. Live streaming/reasoning/tool status is guarded by
  `tests/stream_logic.rs`, `tests/stream_logic_v2.rs`,
  `tests/session_stream.rs`, `tests/session_stream_v2.rs` and
  `tests/chat_parity_audit.rs`; the single-page tabbed chat frame, per-tab
  state isolation, session persistence/history and composer parity are guarded
  by `tests/chat_parity_shell.rs`, `tests/chat_tabs_layout.rs`,
  `tests/chat_tabs_state_isolation.rs`, `tests/coordinator_chat_sessions.rs`
  and `tests/composer_webui_parity.rs`.
- These suites must stay green while the opencode-parity follow-ups
  (OPENCO-178 through OPENCO-184) are implemented; none of the TUI follow-ups
  above should regress streaming, tabs or persistence.

### Intentionally unsupported TUI-only behaviour

- Terminal-local TUI mechanics are intentionally **unsupported** in the web
  chat and will not be replicated: terminal-specific commands such as
  `/exit`/`/quit` (TUI process lifecycle), `/theme` (terminal appearance) and
  `/editor` (spawning an external terminal editor), plus raw terminal key
  chords, alternate-screen rendering and terminal scrollback behaviour.
- Why: the board chat is a browser surface, not a terminal process — those
  commands only control the TUI host or terminal look/feel and have no
  browser counterpart. The board keeps accessible web equivalents
  (tablist/tabs, composer menus, buttons) instead of emulating TUI key chords,
  while genuine chat capabilities (slash commands, @-mentions, grouped tool
  runs, turn stats, shell mode) remain tracked above rather than dismissed as
  unsupported.
