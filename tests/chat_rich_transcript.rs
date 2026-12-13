//! RED-phase static-contract tests for rich chat transcript fidelity.
//!
//! Feature: the session viewer and coordinator transcript must render like the
//! OpenCode web UI instead of raw `<details>/<pre>` dumps:
//!
//! - tool calls show name + status (running/done/error) + structured
//!   inputs/outputs, and `metadata.files[].patch` diffs with +/- lines;
//! - reasoning is collapsible but rendered as readable Markdown;
//! - fenced code keeps its language and Markdown links are safe `<a>` tags;
//! - user attachments render inline as thumbnails/names;
//! - pending permissions and agent questions render inline at the end of the
//!   transcript (the sidebar inboxes keep working), and the session header /
//!   composer make the waiting state obvious.
//!
//! These are frontend-only (`static/`) contracts, fetched unauthenticated via
//! oneshot like `tests/session_viewer.rs` / `tests/inbox_surfacing.rs`, so
//! they pin the exact helper + CSS names the implementation must expose.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-chat-rich-transcript-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

async fn test_app() -> Router {
    let config = Config::for_test(&temp_database_url());
    build_app(config).await.expect("build_app should succeed")
}

async fn get_text(uri: &str) -> String {
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("request should build");
    let response = test_app()
        .await
        .oneshot(request)
        .await
        .expect("service should respond");
    assert_eq!(response.status(), StatusCode::OK, "GET {uri} should be 200");
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body should be readable")
        .to_bytes()
        .to_vec();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn assert_contains_all(body: &str, uri: &str, needles: &[&str]) {
    let missing: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| !body.contains(needle))
        .collect();
    assert!(
        missing.is_empty(),
        "GET {uri} should contain {missing:?} for rich transcript fidelity"
    );
}

#[tokio::test]
async fn session_header_exposes_waiting_status() {
    let html = get_text("/").await;
    assert_contains_all(
        &html,
        "/",
        &[
            "id=\"session-viewer\"",
            "id=\"session-viewer-status\"",
            "id=\"session-viewer-body\"",
            "id=\"session-chat-input\"",
        ],
    );
}

#[tokio::test]
async fn tool_calls_render_status_inputs_outputs_and_diffs() {
    let body = get_text("/app.js").await;
    assert_contains_all(
        &body,
        "/app.js",
        &[
            "function sessionToolHtml",
            "sessionToolIcon",
            "sv-tool-icon",
            "sv-tool-name",
            "sv-tool-status",
            "function sessionToolInputHtml",
            "sv-tool-section",
            "function sessionToolDiffHtml",
            "function sessionDiffLines",
            "metadata.files",
            "sv-diff-file",
            "sv-diff-add",
            "sv-diff-del",
            "sv-diff-hunk",
            "additions",
            "deletions",
        ],
    );
}

#[tokio::test]
async fn reasoning_and_markdown_render_readably() {
    let body = get_text("/app.js").await;
    assert_contains_all(
        &body,
        "/app.js",
        &[
            "sv-reasoning-body",
            "function markdownLiteSafeUrl",
            "sv-link",
            "target=\"_blank\"",
            "data-lang",
            "sv-code",
        ],
    );
}

#[tokio::test]
async fn user_attachments_render_inline() {
    let body = get_text("/app.js").await;
    assert_contains_all(
        &body,
        "/app.js",
        &[
            "function sessionFileParts",
            "function sessionAttachmentHtml",
            "sv-attachment",
            "sv-attachment-thumb",
            "sv-attachment-name",
            "data:",
        ],
    );
}

#[tokio::test]
async fn pending_gates_render_inline_at_transcript_end() {
    let body = get_text("/app.js").await;
    assert_contains_all(
        &body,
        "/app.js",
        &[
            "function renderSessionPermissions",
            "function renderSessionQuestions",
            "function updateSessionWaitingState",
            "sv-inline-permissions",
            "sv-inline-questions",
            "sv-inline-gate",
            "Allow once",
            "Always",
            "Reject",
            "Waiting for permission",
            "Waiting for your answer",
        ],
    );
}

#[tokio::test]
async fn rich_transcript_css_is_present() {
    let css = get_text("/style.css").await;
    assert_contains_all(
        &css,
        "/style.css",
        &[
            ".sv-tool-icon",
            ".sv-tool-title",
            ".sv-tool-section",
            ".sv-diff-file",
            ".sv-diff-add",
            ".sv-diff-del",
            ".sv-diff-hunk",
            ".sv-reasoning-body",
            ".sv-attachment",
            ".sv-attachment-thumb",
            ".sv-inline-gate",
            ".session-viewer.waiting-for-input",
        ],
    );
}
