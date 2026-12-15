//! RED-phase static-contract tests for durable coordinator-chat turns in
//! the UI (`static/app.js`).
//!
//! Ticket: "Coordinator turns are not durable - polling capture times out,
//! drops late replies/actions, never reconciles." Backend phases 1+2 are
//! done: the messages endpoint returns an additive `turns` array for
//! non-completed turns (`{id, status, upstream_session_id,
//! coordinator_session_id, user_message_id, reply_text, actions, error,
//! created_at, updated_at}`) and
//! `POST /api/projects/{id}/coordinator-chat/turns/{turn_id}/retry` resets
//! and reconciles a failed turn. This file pins the Phase 3 UI contract:
//!
//! - `loadCoordinatorChat` reads the `turns` array from the messages
//!   response and renders one `coordinator-chat-turn` element per turn
//!   (after the transcript/stored messages), carrying `data-turn-status`
//!   from `turn.status`.
//! - pending/partial turns show `turn.reply_text` when present (or a
//!   "Coordinator is working…" fallback), so a reload mid-turn shows
//!   progress instead of a hanging user message.
//! - failed turns show `turn.error` via `textContent` (never innerHTML)
//!   and a retry button with class `coordinator-chat-turn-retry`.
//! - the retry button POSTs to
//!   `/api/projects/{pid}/coordinator-chat/turns/{turn.id}/retry` with
//!   `jsonOptions("POST", {})` and reloads `loadCoordinatorChat(pid)` for
//!   the captured project id.
//!
//! These are static-contract tests (the repo has no DOM harness), reading
//! `static/app.js` directly; `tests/js_syntax.rs` guards parseability.

const APP_JS: &str = include_str!("../static/app.js");

/// Collapse all whitespace so assertions survive formatting changes
/// (multi-line calls, indentation, trailing commas aside).
fn normalized(js: &str) -> String {
    js.split_whitespace().collect::<Vec<_>>().join("")
}

/// Extract a top-level function body (from its signature up to the next
/// top-level `function` / `async function` declaration).
fn function_body<'a>(js: &'a str, sig: &str) -> &'a str {
    let start = js
        .find(sig)
        .unwrap_or_else(|| panic!("app.js should contain {sig:?}"));
    let after = &js[start + sig.len()..];
    let end = ["\nasync function ", "\nfunction "]
        .iter()
        .filter_map(|needle| after.find(needle))
        .min();
    match end {
        Some(off) => &js[start..start + sig.len() + off],
        None => &js[start..],
    }
}

fn chars_before(s: &str, at: usize, n: usize) -> String {
    let mut chars: Vec<char> = s[..at].chars().rev().take(n).collect();
    chars.reverse();
    chars.into_iter().collect()
}

fn chars_after(s: &str, at: usize, n: usize) -> String {
    s[at..].chars().take(n).collect()
}

/// A char-boundary-safe window around the first occurrence of `needle`.
fn window_around(haystack: &str, needle: &str, before: usize, after: usize) -> String {
    let at = haystack
        .find(needle)
        .unwrap_or_else(|| panic!("expected to find {needle:?} in static/app.js"));
    format!(
        "{}{}{}",
        chars_before(haystack, at, before),
        needle,
        chars_after(haystack, at + needle.len(), after)
    )
}

// ---------------------------------------------------------------------------
// 1. A reload shows pending/partial turns progressing
// ---------------------------------------------------------------------------

#[test]
fn renders_pending_and_partial_turns_from_reload() {
    let js = APP_JS;
    let load = function_body(js, "async function loadCoordinatorChat(projectId)");
    let load_norm = normalized(load);

    assert!(
        load_norm.contains("data.turns") || load_norm.contains("asArray(data,[\"turns\"])"),
        "loadCoordinatorChat must read the additive `turns` array from the \
         messages response so reloading mid-turn shows the pending turn; \
         body:\n{load}"
    );

    let norm = normalized(js);
    assert!(
        norm.contains("coordinator-chat-turn"),
        "each turn should render with the stable class `coordinator-chat-turn`"
    );
    let status_window = window_around(&norm, "data-turn-status", 120, 200);
    assert!(
        status_window.contains("turn.status"),
        "the turn element must carry its status attribute from \
         `turn.status` (e.g. el.setAttribute(\"data-turn-status\", \
         turn.status)); window:\n{status_window}"
    );

    assert!(
        norm.contains("turn.reply_text"),
        "pending/partial turns must show `turn.reply_text` when present so \
         a reload shows the coordinator's progress"
    );
    assert!(
        js.contains("Coordinator is working"),
        "pending/partial turns without reply text yet need a \
         \"Coordinator is working…\" fallback instead of a silent gap"
    );
}

// ---------------------------------------------------------------------------
// 2. Failed turns end in a visible error state with retry
// ---------------------------------------------------------------------------

#[test]
fn failed_turn_shows_error_and_retry_button() {
    let js = APP_JS;
    let norm = normalized(js);

    assert!(
        norm.contains("coordinator-chat-turn-retry"),
        "a failed turn must offer a retry control with class \
         `coordinator-chat-turn-retry`"
    );

    // The retry control belongs to the failed branch.
    let retry_window = window_around(&norm, "coordinator-chat-turn-retry", 400, 400);
    assert!(
        retry_window.contains("failed"),
        "the retry control should be rendered for failed turns \
         (turn.status === \"failed\"); window:\n{retry_window}"
    );

    // Error text goes through textContent, never raw innerHTML.
    assert!(
        !norm.contains("innerHTML=turn.error"),
        "turn.error must never be assigned to innerHTML"
    );
    let mut error_occurrences = 0;
    for (at, _) in norm.match_indices("turn.error") {
        error_occurrences += 1;
        let before = chars_before(&norm, at, 60);
        assert!(
            before.contains("textContent"),
            "turn.error must be rendered safely via textContent; context:\n{before}turn.error"
        );
    }
    assert!(
        error_occurrences > 0,
        "failed turns must render `turn.error` (the visible error state)"
    );

    // Retry POSTs through the board API with an empty body.
    assert!(
        norm.contains("api/projects/${pid}/coordinator-chat/turns/"),
        "the retry button must POST to \
         `/api/projects/${{pid}}/coordinator-chat/turns/${{turn.id}}/retry`"
    );
    assert!(
        norm.contains("/retry"),
        "the retry button must call the `/retry` turn endpoint"
    );
    assert!(
        norm.contains("jsonOptions(\"POST\",{})"),
        "the retry POST should use jsonOptions(\"POST\", {{}}) (no body)"
    );
}

// ---------------------------------------------------------------------------
// 3. Retry reloads the chat for the captured project
// ---------------------------------------------------------------------------

#[test]
fn retry_reloads_the_chat_for_the_captured_project() {
    let js = APP_JS;
    let norm = normalized(js);

    let at = norm
        .find("coordinator-chat-turn-retry")
        .unwrap_or_else(|| panic!("app.js should render a `coordinator-chat-turn-retry` control"));
    let region = chars_after(&norm, at, 2000);

    assert!(
        region.contains("loadCoordinatorChat(pid)"),
        "after retrying, the handler must reload the chat for the captured \
         project id: `loadCoordinatorChat(pid)`; region:\n{region}"
    );
    assert!(
        !region.contains("loadCoordinatorChat()"),
        "the retry reload must not fall back to the implicit current \
         project (`loadCoordinatorChat()`); region:\n{region}"
    );
    assert!(
        !region.contains("loadCoordinatorChat(currentProjectId)"),
        "the retry reload must use the captured pid, not the live \
         `currentProjectId`; region:\n{region}"
    );
}
