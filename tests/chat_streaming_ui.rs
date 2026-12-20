//! RED-phase static-contract tests for incremental, live chat transcripts.
//!
//! Feature: "Chat parity 3/6 — live streaming transcript updates without
//! full re-renders or scroll theft". The transcript/coordinator chat must
//! patch existing DOM nodes instead of replacing `innerHTML`, so scroll
//! position, open `<details>` and text selection survive a refresh.
//!
//! These tests pin only the frontend contract in the static assets
//! (`/`, `/app.js`, `/style.css`), fetched unauthenticated via oneshot —
//! the `tests/session_viewer.rs` / `tests/comments_ui.rs` pattern.
//!
//! Implementer-facing names pinned here:
//! - JS: `sessionTranscriptState`, `sessionMessageHtml`,
//!   `sessionMessageSignature`, `captureOpenDetails`, `restoreOpenDetails`,
//!   `coordinatorChatState`; nodes carry `data-session-key` /
//!   `data-coordinator-chat-key`.
//! - Affordances: `id="session-jump-latest"`,
//!   `id="coordinator-chat-jump-latest"`,
//!   `id="session-chat-activity"`.
//! - CSS: `.chat-jump-latest`, `.chat-activity-indicator`.
//!
//! The old renderer assigned `el.innerHTML = html;` on every poll, which
//! is exactly the full re-render this feature removes.

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-chat-streaming-ui-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

async fn test_app() -> Router {
    let config = Config::for_test(&temp_database_url());
    build_app(config).await.expect("build_app should succeed")
}

/// GET without any auth cookie.
async fn get_text(app: Router, uri: &str) -> (StatusCode, HeaderMap, String) {
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("request should build");
    let response = app.oneshot(request).await.expect("service should respond");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body should be readable")
        .to_bytes()
        .to_vec();
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

async fn get_ok_text(app: Router, uri: &str) -> String {
    let (status, _headers, body) = get_text(app, uri).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET {uri} should be 200 unauthenticated, got status {status}, body: {body}"
    );
    body
}

/// Assert `body` contains every needle, reporting all missing ones at once
/// (so a RED failure lists exactly which substrings are absent today).
fn assert_contains_all(body: &str, uri: &str, needles: &[&str]) {
    let missing: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| !body.contains(needle))
        .collect();
    assert!(
        missing.is_empty(),
        "{uri} should contain all of {needles:?}; missing: {missing:?} \
         (body is {} chars)",
        body.chars().count()
    );
}

// ---------------------------------------------------------------------------
// 1. Index HTML has the jump-to-latest + live streaming affordances
// ---------------------------------------------------------------------------

#[tokio::test]
async fn index_html_has_live_chat_affordances() {
    let app = test_app().await;
    let body = get_ok_text(app, "/").await;
    assert_contains_all(
        &body,
        "GET / (index.html)",
        &[
            r#"id="session-jump-latest""#,
            r#"id="coordinator-chat-jump-latest""#,
            r#"id="session-chat-activity""#,
        ],
    );
}

// Regression guard: the session modal ("Jump into session") must render
// exactly one status/activity row. The legacy uppercase
// #session-streaming-indicator banner and the #session-chat-typing row must
// not come back alongside #session-chat-activity.
#[tokio::test]
async fn index_html_session_viewer_has_single_status_row() {
    let app = test_app().await;
    let body = get_ok_text(app, "/").await;
    assert!(
        !body.contains("session-streaming-indicator"),
        "index.html must not contain the legacy #session-streaming-indicator banner"
    );
    assert!(
        !body.contains("session-chat-typing"),
        "index.html must not contain the legacy #session-chat-typing row"
    );
    assert_eq!(
        body.matches(r#"id="session-chat-activity""#).count(),
        1,
        "the session viewer must expose exactly one session status row (#session-chat-activity)"
    );
    assert!(
        !body.contains(".session-streaming-indicator"),
        "index.html must not reference the removed banner class"
    );
}

// ---------------------------------------------------------------------------
// 2. app.js patches transcripts incrementally and preserves details state
// ---------------------------------------------------------------------------

#[tokio::test]
async fn app_js_incremental_session_transcript() {
    let app = test_app().await;
    let body = get_ok_text(app, "/app.js").await;
    assert_contains_all(
        &body,
        "GET /app.js",
        &[
            "sessionTranscriptState",
            "sessionMessageHtml",
            "sessionMessageSignature",
            "captureOpenDetails",
            "restoreOpenDetails",
            "data-session-key",
            "session-jump-latest",
            "session-chat-activity",
        ],
    );
    // The previous implementation rewrote the whole transcript on every
    // poll; that exact statement must be gone.
    assert!(
        !body.contains("el.innerHTML = html;"),
        "renderSessionTranscript must patch nodes incrementally, not assign \
         el.innerHTML = html; (full re-render still present in /app.js)"
    );
}

// ---------------------------------------------------------------------------
// 3. app.js patches coordinator chat incrementally (optimistic reconciliation)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn app_js_incremental_coordinator_chat() {
    let app = test_app().await;
    let body = get_ok_text(app, "/app.js").await;
    assert_contains_all(
        &body,
        "GET /app.js",
        &[
            "coordinatorChatState",
            "data-coordinator-chat-key",
            "coordinator-chat-jump-latest",
        ],
    );
}

// ---------------------------------------------------------------------------
// 4. CSS styles for the live chat affordances
// ---------------------------------------------------------------------------

#[tokio::test]
async fn css_live_chat_affordances() {
    let app = test_app().await;
    let body = get_ok_text(app, "/style.css").await;
    assert_contains_all(
        &body,
        "GET /style.css",
        &[".chat-jump-latest", ".chat-activity-indicator"],
    );
}
