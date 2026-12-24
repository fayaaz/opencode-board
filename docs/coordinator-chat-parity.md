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
| Live streaming / thinking / tool status | `tests/stream_logic.rs`, `tests/stream_logic_v2.rs`, `tests/session_stream.rs`, `tests/session_stream_v2.rs`, `tests/chat_stream_wiring.rs`, `tests/chat_streaming_ui.rs`, `tests/chat_live.rs`, `tests/coordinator_parts.rs`, `tests/chat_running_tool_pending_ui.rs`, `tests/chat_real_multistep.rs`, `tests/chat_multistep.rs` | Core covered (live activity indicator + labels on current main); session-view matching and failed-step semantics gaps remain (OPENCO-110, OPENCO-114). |
| Message identity / no disappearance / flash | `tests/chat_duplicate_render.rs`, `tests/chat_optimistic_transcript_preserve.rs`, `tests/chat_ordering.rs`, `tests/coordinator_chat_pending_restore.rs`, `tests/coordinator_chat_project_switch.rs`, `tests/coordinator_chat_live_flash.rs` | Coordinator covered; card-session optimistic reconcile/failure gap (OPENCO-109). |
| Transcript sync / dedup / pagination | `tests/transcript_pagination.rs`, `tests/chat_pagination_ui.rs`, `tests/chat_reload_race.rs`, `tests/coordinator_session_stream_switch.rs`, `tests/chat_stream_wiring.rs` | Covered, including shared fixture replay. |
| Pending / queued messages | `tests/coordinator_chat_inbox.rs`, `tests/coordinator_chat_pending_restore.rs`, `tests/composer_webui_parity.rs`, `tests/coordinator_chat_live.rs` | Coordinator server-backed pending covered; queue scoping/persistence gap (OPENCO-112). |
| Retry / error / reconnect states | `tests/chat_late_reply.rs`, `tests/coordinator_chat_pending_restore.rs`, `tests/chat_stream_wiring.rs`, `tests/session_part_types.rs` (retry rendering), `tests/chat_rich_transcript.rs` (waiting/error states) | Upstream error/retry rendering and resync hooks covered; inline send errors/retry/reconnect UX gap (OPENCO-111). |
| Session switching / history | `tests/coordinator_chat_sessions.rs`, `tests/coordinator_session_stream_switch.rs`, `tests/coordinator_chat_clear.rs`, `tests/session_views.rs`, `tests/coordinator_subagent_jump.rs`, `tests/chat_management_ui.rs`, `tests/session_management.rs`, `tests/session_management_ui.rs` | Coordinator history covered, including session rename/archive/search and session-info views; child/standalone live stream + session cache reset gap (OPENCO-110). |
| Markdown / code rendering | `tests/chat_markdown.rs`, `tests/chat_transcript_perf.rs`, `tests/chat_rich_transcript.rs`, `tests/chat_collapsed_blocks.rs`, `tests/session_part_types.rs`, `tests/chat_notice_rendering.rs` | Core covered (escaped HTML, tables, code highlight/copy, links); images/autolinks and duplicate code-copy polish gap (OPENCO-115). |
| Attachments | `tests/composer_parity.rs`, `tests/composer_webui_parity.rs`, `tests/coordinator_webui.rs` (forwarding/validation), `tests/chat_rich_transcript.rs` (inline rendering), `tests/coordinator_chat.rs` (prompt file context) | Composer/transcript covered; coordinator stored-history fallback omits attachment metadata (OPENCO-115). |
| Copy / actions | `tests/chat_management_ui.rs`, `tests/composer_webui_parity.rs`, `tests/open_in_opencode_ui.rs`, `tests/coordinator_system_context.rs`, `tests/message_actions.rs`, `tests/message_actions_ui.rs` | Message/code/Open-in-OpenCode/edit/retry and per-message fork/revert (confirmation-guarded, 501 when upstream lacks the capability) covered; duplicate per-code-block copy button gap (OPENCO-115). |
| Scroll / open-state preservation | `tests/chat_streaming_ui.rs`, `tests/chat_collapsed_blocks.rs`, `tests/chat_pagination_ui.rs`, `tests/chat_transcript_perf.rs`, `tests/session_part_types.rs` | Covered for live patching, scroll anchor and `<details>` capture/restore. |
| Accessibility | `tests/chat_transcript_perf.rs`, `tests/chat_parity.rs`, `tests/coordinator_chat_layout.rs`, `tests/chat_management_ui.rs` | Transcript log/jump/find/keyboard covered; duplicate ids, modal inert and live status roles gap (OPENCO-113). |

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
| P1 | Message identity / card-session optimistic reconcile + failed-send state | Gap | `appendOptimisticSessionMessage` uses a fresh `optimistic-<Date.now()>` key; `sendSessionChatWith` calls `loadSessionMessages` while `sessionChatSendInFlight` is true and `renderSessionTranscript` passes `keepOptimistic: true`, so `patchChatMessageList` keeps the optimistic node beside the server echo until the next poll; a rejected send leaves the optimistic bubble as a phantom user message (no inline failed/retry state). | OPENCO-109 |
| P1 | Live streaming / child + standalone session views and stream cache reset | Gap | `handleSessionStreamEvent` matches card events only against `currentCard.session_id`, never `viewedSessionId`/`currentSessionViewId()`; child/standalone viewer gets no live per-part text/reasoning/tool updates. `loadSessionMessages` does not rekey/reset `sessionStreamState` when the card/session changes, unlike `chatStreamStateForSession` on the coordinator side. | OPENCO-110 |
| P1 | Retry / error / reconnect states on live chat surfaces | Gap | Live `#coordinator-chat-section` has no `#coordinator-chat-error` (only the detached `#chat-shell-template` clone does); send failures on both surfaces only write global `#app-message`; no failed-send row/inline Retry. Busy chats relabel their activity indicator on reconnect, but idle reconnect state is only the non-live `#live-indicator` and there is no durable offline/queued-send state. | OPENCO-111 |
| P2 | Pending / queued messages scoping + card-session persistence | Gap | `renderCoordinatorChatQueue` renders all `coordinatorChatQueue` entries without filtering by captured `projectId`/`coordinatorSessionId`, so project A's queued chips appear in project B's composer; `sessionChatQueue` is in-memory only (lost on reload), unlike the persisted coordinator queue. | OPENCO-112 |
| P2 | Accessibility: unique ids, modal inert, live status roles | Gap | `static/index.html` still has duplicate `id="session-jump-latest"` spans and duplicate `id="session-viewer-jump-latest"` buttons; `#session-viewer-status` and `#live-indicator` lack `role=status`/`aria-live` (the live coordinator status/activity regions have them), and `#session-viewer` does not make the background inert/`aria-hidden` while `aria-modal=true`; composer option buttons use `role=option` without a listbox parent. | OPENCO-113 |
| P2 | Live streaming / failed-step status semantics | Gap | `status_of_event` in `src/lib.rs` maps `session.step.failed` to `running` (grouped with `session.step.started`/`ended`), so a failed step can keep the running/activity state until `execution.failed`/idle and has no explicit error transition or label. | OPENCO-114 |
| P2 | Copy / actions: one copy affordance per code block | Partial | `markdownCodeBlockHtml` emits `.sv-code-copy` in the block header while `decorateCodeBlocks` also appends `.sv-code-copy-btn` to every `pre.sv-code` (its guard only looks inside `<pre>`), producing two copy buttons per fenced block. | OPENCO-115 |
| P2 | Markdown / code rendering + attachments fallback | Partial | Core markdown/code/links/tables/escaping covered; `markdownLite` leaves `![alt](url)` images and bare autolinks literal; coordinator stored-history fallback (`renderCoordinatorChatMessage`) omits user attachments if the upstream transcript fetch fails. | OPENCO-115 |
| P2 | Transcript sync / dedup / pagination | Covered | Shared fixtures replay through real board relay + reducer (`tests/chat_parity_audit.rs`); pagination/dedup/sort/scroll anchor and reload race covered by `tests/transcript_pagination.rs`, `tests/chat_pagination_ui.rs`, `tests/chat_reload_race.rs`, `tests/coordinator_session_stream_switch.rs`. | tests/chat_parity_audit.rs; tests/chat_pagination_ui.rs; tests/transcript_pagination.rs; tests/chat_reload_race.rs |
| P2 | Session switching / coordinator history | Covered | Session selector/activate/new-session/preserved history and stream-state rekey covered; child/standalone streaming gap tracked above. | OPENCO-110; tests/coordinator_chat_sessions.rs; tests/coordinator_session_stream_switch.rs; tests/coordinator_chat_clear.rs |
| P2 | Pending / queued coordinator server-backed turns | Covered | Durable turn admission ids, pending bubble restore, inbox proxy/cancel and queue mode covered; scoping/persistence gap tracked above. | OPENCO-112; tests/coordinator_chat_inbox.rs; tests/coordinator_chat_pending_restore.rs; tests/composer_webui_parity.rs |
| P2 | Scroll / open-state preservation | Covered | Incremental patch decisions, near-bottom auto-scroll, jump-to-latest, scroll-anchor prepend and `<details>` capture/restore are covered by tests. | tests/chat_streaming_ui.rs; tests/chat_collapsed_blocks.rs; tests/chat_pagination_ui.rs; tests/chat_transcript_perf.rs |
| P3 | Live streaming / thinking / tool status (core) | Covered | v2 SSE normalization/status mapping, pure reducer, coordinator partial tool history, running-tool pending state, activity labels and multi-step capture are covered; fixture replay added. | tests/chat_parity_audit.rs; tests/stream_logic_v2.rs; tests/session_stream_v2.rs; tests/coordinator_parts.rs; tests/chat_running_tool_pending_ui.rs |
| P3 | Retry / error / reconnect (upstream rendering + resync hooks) | Covered | Upstream retry parts/messages, late reply durability, reconnect resync hooks and waiting states are covered; inline send UX gap tracked above. | OPENCO-111; tests/session_part_types.rs; tests/chat_late_reply.rs; tests/chat_stream_wiring.rs; tests/chat_rich_transcript.rs |
| P3 | Message identity / coordinator duplicate render | Covered | Optimistic append preserves rendered transcript, full transcript supersedes live holders/optimistic nodes, pending restore keys by durable turn id, ordering is newest-last. | tests/chat_duplicate_render.rs; tests/chat_optimistic_transcript_preserve.rs; tests/coordinator_chat_pending_restore.rs; tests/chat_ordering.rs |
| P3 | Markdown / code rendering (core) | Covered | Escaped markdown common blocks/tables/checklists/code highlighting/copy, safe links and linear scaling covered; fixture render verifies XSS escaping. | tests/chat_parity_audit.rs; tests/chat_markdown.rs; tests/chat_transcript_perf.rs; tests/chat_rich_transcript.rs |
| P3 | Attachments (composer + transcript) | Covered | Both composers forward validated inline files; transcript renders image thumbnails/file chips; coordinator WebUI forwards file parts. | tests/composer_parity.rs; tests/composer_webui_parity.rs; tests/coordinator_webui.rs; tests/chat_rich_transcript.rs |
| P3 | Accessibility (transcript mechanics) | Covered | Transcript `role=log`/`aria-live`, keyboard End/Home, find bar, jump-to-latest accessible names and reduced-motion handling are covered; structural gaps tracked above. | OPENCO-113; tests/chat_transcript_perf.rs; tests/chat_parity.rs; tests/chat_management_ui.rs |
| P3 | Copy / actions (message + Open in OpenCode) | Covered | Per-message copy, code copy hooks, edit/retry, per-message fork/revert (confirm-guarded; unsupported upstream explained as 501, never faked) and Open in Desktop / Copy CLI / session id with feedback are covered; duplicate code-copy button tracked above. | OPENCO-115; tests/chat_management_ui.rs; tests/open_in_opencode_ui.rs; tests/composer_webui_parity.rs; tests/message_actions.rs; tests/message_actions_ui.rs |

## Reproducible gap details

The following checks are static/behavioural repros used to file the follow-up
tickets; they intentionally do not fail the suite while tracked.

1. **OPENCO-109 (card-session optimistic identity/failure).** Send a message
   in the card-session modal and watch `#session-viewer-body`: the optimistic
   node key is `optimistic-<timestamp>` while the reloaded server message uses
   `s:<message-id>`; `renderSessionTranscript` passes
   `keepOptimistic: sessionChatSendInFlight || coordinatorChatSendInFlight`
   during `sendSessionChatWith`, so both nodes remain until the next 30s
   poll. Reject `POST /api/cards/{id}/session-prompt` and the optimistic node
   remains alongside the restored draft with only global `#app-message` text.
2. **OPENCO-110 (child/standalone streaming).** Open a `task`/`subtask`
   “Jump into session” child or a coordinator subagent viewer and inspect
   `#session-viewer-session-id`; emit an upstream SSE event for that child
   session id. `handleSessionStreamEvent` compares against
   `currentCard.session_id` (parent card) only, so the reducer is not fed and
   the view waits for the slow poll. Switching cards also leaves
   `sessionStreamState` carrying the previous session's seq/epoch.
3. **OPENCO-111 (inline errors/retry/reconnect).** Grep the live
   `#coordinator-chat-section` in `static/index.html`: there is no
   `#coordinator-chat-error`; the only element with that id lives inside the
   detached `#chat-shell-template` clone. Both `sendCoordinatorChatMessage`
   and `sendSessionChatWith` catch blocks call `setMessage(...)` only. There
   is no failed-message row/Retry button. Reconnect relabels a busy activity
   indicator (`setChatConnectionActivity`) but idle reconnect state is just
   the global `#live-indicator` (no live-region semantics).
4. **OPENCO-112 (queue scope/persistence).** Queue a coordinator message while
   busy, then switch to another project: `renderCoordinatorChatQueue` maps
   every `coordinatorChatQueue` entry regardless of its captured target. Queue
   a card-session message and reload: `sessionChatQueue` is an in-memory array
   with no storage key (coordinator has `opencode-board-coordinator-queues`).
5. **OPENCO-113 (accessibility structure).** Search `static/index.html` for
   `id="session-jump-latest"` and `id="session-viewer-jump-latest"` (both
   duplicated); `#session-viewer-status` and `#live-indicator` have no
   `role="status"`/`aria-live` (unlike the live coordinator status/activity
   regions); open the modal and confirm the background is neither `inert` nor
   `aria-hidden`.
6. **OPENCO-114 (failed-step semantics).** In `src/lib.rs`
   `status_of_event`, `session.step.failed` is grouped with
   `session.step.started`/`ended` returning `running`; a failed step has no
   explicit error transition or label until a later execution/idle event.
7. **OPENCO-115 (renderer/copy/fallback polish).** Run
   `markdownLite("![alt](https://example.com/a.png)")` in a JS harness: it is
   not turned into an image. Render any fenced block through
   `sessionMessageHtml`: both `.sv-code-copy` (block header) and
   `.sv-code-copy-btn` (`decorateCodeBlocks` appended inside `pre.sv-code`)
   exist. Force `/coordinator-chat/transcript` to fail after sending a file;
   `renderCoordinatorChatMessage` renders the body but not `files`.
