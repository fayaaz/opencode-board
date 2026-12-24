//! RED-phase static-contract tests for cycle 2 of the chat-parity tool-grouping
//! card: transcript renderer + CSS integration.
//!
//! Cycle 1 added the DOM-free pure helper region (`// chat-pure:toolgroup:start`
//! .. `:end`) with `chatToolCategory`, `chatToolGroupItems`,
//! `chatToolGroupSummary`, `chatToolGroupSignature`. This file pins the
//! renderer/CSS contract that Cycle 2 must add to the shipped assets:
//!
//! PINNED RENDERER CONTRACT (stable names for the GREEN implementer):
//! - `function sessionToolGroupHtml(group, context)` returns an HTML string:
//!   `<details class="sv-tool-group" data-group-sig="<chatToolGroupSignature(group)>">`
//!   `<summary class="sv-tool-group-header" role="button" aria-label="...">`
//!   ... `chatToolGroupSummary(group).text` (e.g. `+ 2 commands, 1 read`)
//!   plus `<span class="sv-tool-group-running">` when running > 0 and
//!   `<span class="sv-tool-group-error">` when errors > 0 ...
//!   `</summary>`
//!   `<div class="sv-tool-group-body">` ... every part inside `group.parts`
//!   rendered with the existing per-part renderers (`sessionToolHtml` for
//!   tools, `sessionStepStartHtml`/`sessionStepFinishHtml` for absorbed
//!   step parts) so rich bodies stay intact ...
//!   `</div>`
//!   `</details>`
//!   Collapsed by default (no hard-coded `open`). The explicit a11y contract is
//!   `role="button"` on the group `<summary>` plus an `aria-label` carrying an
//!   accessible name that includes the group summary text.
//! - `sessionMessageElement`'s assistant branch calls `chatToolGroupItems(...)`
//!   on its content-parts list and renders `{kind:"group"}` items with
//!   `sessionToolGroupHtml(...)` (instead of rendering tools one by one).
//! - `sessionMessageSignature` incorporates `chatToolGroupSignature` so a
//!   streaming status change inside a group updates the incremental patch.
//! - `data-group-sig` on the group `<details>` exposes the group signature for
//!   patch/streaming stability.
//! - `captureOpenDetails` / `restoreOpenDetails`, `patchChatMessageList`,
//!   `rebindChatCopy`, copy buttons and child-session navigation hooks stay
//!   wired (nested `<details>` inside an updated group keep their open state).
//!
//! PINNED CSS CONTRACT:
//! - `.sv-tool-group`, `.sv-tool-group-header`, `.sv-tool-group-body`,
//!   `.sv-tool-group-running`, `.sv-tool-group-error` exist in static/style.css
//!   and the group rules sit NEAR the existing `.sv-tool` chat rules (between
//!   `.sv-tool {` and `.sv-diff {` in static/style.css), not appended at EOF.
//!
//! Static assets are fetched unauthenticated via `Config::for_test` +
//! `build_app` + `tower::ServiceExt::oneshot`, mirroring
//! `tests/chat_rich_transcript.rs` and `tests/chat_streaming_ui.rs`.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-chat-tool-group-render-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

async fn test_app() -> Router {
    let config = Config::for_test(&temp_database_url());
    build_app(config).await.expect("build_app should succeed")
}

async fn get_ok_text(uri: &str) -> String {
    let app = test_app().await;
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("request should build");
    let response = app.oneshot(request).await.expect("service should respond");
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "GET {uri} should be 200 unauthenticated"
    );
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body should be readable")
        .to_bytes()
        .to_vec();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Source of one top-level function (from its declaration to the next
/// top-level `function ` declaration), mirroring tests/chat_collapsed_blocks.rs.
fn function_region<'a>(source: &'a str, signature: &str) -> &'a str {
    let start = source
        .find(signature)
        .unwrap_or_else(|| panic!("static/app.js should contain {signature:?}"));
    let rest = &source[start + signature.len()..];
    let end = rest
        .find("\nfunction ")
        .map(|i| start + signature.len() + i)
        .unwrap_or(source.len());
    &source[start..end]
}

fn assert_contains_all(body: &str, label: &str, needles: &[&str]) {
    let missing: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| !body.contains(needle))
        .collect();
    assert!(
        missing.is_empty(),
        "{label} should contain {needles:?}; missing: {missing:?}"
    );
}

#[tokio::test]
async fn tool_group_renderer_emits_collapsible_summary_and_group_signature() {
    let js = get_ok_text("/app.js").await;
    assert_contains_all(
        &js,
        "/app.js",
        &["function sessionToolGroupHtml", "chatToolGroupItems("],
    );
    let group_html = function_region(&js, "function sessionToolGroupHtml");
    assert_contains_all(
        group_html,
        "sessionToolGroupHtml",
        &[
            "<details class=\"sv-tool-group",
            "data-group-sig",
            "chatToolGroupSignature",
            "<summary class=\"sv-tool-group-header",
            "role=\"button\"",
            "aria-label",
            "chatToolGroupSummary",
            "sv-tool-group-summary",
            "sv-tool-group-running",
            "sv-tool-group-error",
            "sv-tool-group-body",
            "sessionToolHtml",
        ],
    );
    // Groups are collapsed by default, like every other transcript disclosure.
    assert!(
        !group_html.contains("openAttr"),
        "sessionToolGroupHtml must not auto-open group disclosures (no openAttr)"
    );
    // Absorbed step parts must still use their existing per-part renderers.
    assert!(
        group_html.contains("sessionStepStartHtml") &&
            group_html.contains("sessionStepFinishHtml"),
        "sessionToolGroupHtml should render absorbed step parts via sessionStepStartHtml/sessionStepFinishHtml"
    );
}

#[tokio::test]
async fn assistant_renderer_and_signature_use_tool_groups() {
    let js = get_ok_text("/app.js").await;
    let msg_el = function_region(&js, "function sessionMessageElement(");
    assert_contains_all(
        msg_el,
        "sessionMessageElement",
        &["chatToolGroupItems(", "sessionToolGroupHtml("],
    );
    let sig = function_region(&js, "function sessionMessageSignature(");
    assert!(
        sig.contains("chatToolGroupSignature(") || sig.contains("chatToolGroupItems("),
        "sessionMessageSignature should incorporate group signatures so streaming tool status changes trigger an incremental patch; body:\n{sig}"
    );
    // OPENCO-178 role glyphs/tool icons and OPENCO-115 renderer polish must not regress.
    assert_contains_all(
        &js,
        "/app.js (existing renderer contracts)",
        &[
            "function sessionToolIcon",
            "function sessionToolHtml",
            "function sessionToolInputHtml",
            "function sessionToolDiffHtml",
            "function sessionReasoningHtml",
            "sv-tool-icon",
            "sv-tool-name",
            "sv-tool-status",
            "sv-tool-body",
            "sv-tool-section-label",
            "sv-diff-file",
            "sv-diff-add",
            "sv-diff-del",
            "sv-diff-hunk",
            "sv-reasoning",
        ],
    );
}

#[tokio::test]
async fn open_details_copy_buttons_and_child_session_hooks_remain_wired() {
    let js = get_ok_text("/app.js").await;
    // captureOpenDetails/restoreOpenDetails walk all nested <details> in a
    // message node, so a group disclosure + inner tool disclosures survive.
    let capture = function_region(&js, "function captureOpenDetails(");
    let restore = function_region(&js, "function restoreOpenDetails(");
    assert!(
        capture.contains("querySelectorAll(\"details\")"),
        "captureOpenDetails should capture every nested <details> (group + inner tools)"
    );
    assert!(
        restore.contains("querySelectorAll(\"details\")"),
        "restoreOpenDetails should restore every nested <details> by key + index"
    );
    let patch = function_region(&js, "function patchChatMessageList(");
    assert!(
        patch.contains("querySelectorAll(\"details\")") && patch.contains("openIndexes"),
        "patchChatMessageList update path should preserve open <details> state"
    );
    assert!(
        patch.contains("wasNearBottom") && patch.contains("chatShellScrollToBottom(container)"),
        "patchChatMessageList should only force scroll when near bottom (no scroll theft)"
    );
    assert_contains_all(
        &js,
        "/app.js (copy + child-session hooks)",
        &[
            "function bindChatCopyButton",
            "function rebindChatCopy",
            "for (const child of patched.changed) rebindChatCopy(child);",
            "function sessionChildSessionLinkHtml",
            "data-child-session-id",
            "function captureOpenDetails",
            "function restoreOpenDetails",
        ],
    );
}

#[tokio::test]
async fn tool_group_css_is_present_near_existing_sv_tool_rules() {
    let css = get_ok_text("/style.css").await;
    assert_contains_all(
        &css,
        "/style.css",
        &[
            ".sv-tool-group",
            ".sv-tool-group-header",
            ".sv-tool-group-body",
            ".sv-tool-group-running",
            ".sv-tool-group-error",
            ".sv-tool",
            ".sv-tool-icon",
            ".sv-tool-name",
            ".sv-tool-status",
            ".sv-tool-body",
            ".sv-diff-add",
            ".sv-diff-del",
            ".sv-reasoning",
        ],
    );
    let lines: Vec<&str> = css.lines().collect();
    let tool_at = lines
        .iter()
        .position(|line| line.trim().starts_with(".sv-tool {"))
        .expect("static/style.css should contain a `.sv-tool {` rule");
    let diff_at = lines
        .iter()
        .position(|line| line.trim().starts_with(".sv-diff {"))
        .expect("static/style.css should contain a `.sv-diff {` rule after the sv-tool rules");
    let group_at = lines
        .iter()
        .position(|line| line.trim().starts_with(".sv-tool-group"))
        .expect("static/style.css should contain `.sv-tool-group` rules");
    assert!(
        tool_at < group_at && group_at < diff_at,
        ".sv-tool-group rules should sit near the existing .sv-tool chat rules \
         (line {group_at}), between `.sv-tool {{` (line {tool_at}) and `.sv-diff {{` (line {diff_at}); \
         do not append them at EOF to reduce rebase conflicts"
    );
    assert!(
        group_at - tool_at <= 80,
        ".sv-tool-group rules (line {group_at}) should be within 80 lines of .sv-tool (line {tool_at})"
    );
}
