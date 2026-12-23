//! RED-phase static-contract tests for the UI theme / message-enter animation.
//!
//! Pins only the frontend contract in the static assets (`/style.css`,
//! `/app.js`), fetched unauthenticated via oneshot (the `tests/session_viewer.rs`
//! pattern). No production code is changed by this file; the implementation
//! must make these pass.
//!
//! Implementer-facing names pinned here:
//! - CSS theme tokens in `:root`: `--bg`, `--panel`, `--border`, `--text`,
//!   `--muted`, `--accent` (each as `--name:`)
//! - CSS animation: `.msg-enter` rule referencing keyframes `msg-fade-in`
//!   (`@keyframes msg-fade-in`), plus `@media (prefers-reduced-motion`
//!   disabling animation. A JS-side `prefers-reduced-motion` guard is
//!   optional and intentionally NOT asserted (CSS media query suffices).
//! - JS: `seenMsgIds` (a Set tracking rendered message ids so only NEW
//!   messages animate) and `msg-enter`, to be referenced by the message
//!   renderers — `renderSessionTranscript` (session transcript) and/or the
//!   coordinator chat message rendering (`coordinator-chat-message` in
//!   app.js). Grounding: `renderSessionTranscript` renders sv-* bubbles,
//!   coordinator chat creates `.coordinator-chat-message` elements, and
//!   `loadComments` renders `.comment-bubble` elements.
//! - Regression guards (existing classes that must be preserved):
//!   `sv-tool`, `comment-bubble` in app.js, plus the OPENCO-177
//!   `card-agent-tree` / `card-agent-node` ticket indicators and
//!   `chat-frame` / `chat-tabs` top chat frame.

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path =
        std::env::temp_dir().join(format!("opencode-board-ui-theme-{}.sqlite", Uuid::new_v4()));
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

fn assert_contains_none(body: &str, uri: &str, needles: &[&str]) {
    let present: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| body.contains(needle))
        .collect();
    assert!(
        present.is_empty(),
        "{uri} should NOT contain any of {needles:?}; present: {present:?}"
    );
}

// ---------------------------------------------------------------------------
// 1. CSS theme tokens in :root
// ---------------------------------------------------------------------------

#[tokio::test]
async fn css_theme_tokens() {
    let app = test_app().await;
    let body = get_ok_text(app, "/style.css").await;
    assert_contains_all(
        &body,
        "GET /style.css",
        &[
            "--bg:",
            "--panel:",
            "--border:",
            "--text:",
            "--muted:",
            "--accent:",
        ],
    );
}

// ---------------------------------------------------------------------------
// 2. CSS .msg-enter animation referencing @keyframes msg-fade-in
// ---------------------------------------------------------------------------

#[tokio::test]
async fn css_msg_enter_animation() {
    let app = test_app().await;
    let body = get_ok_text(app, "/style.css").await;
    assert_contains_all(
        &body,
        "GET /style.css",
        &[".msg-enter", "@keyframes msg-fade-in", "msg-fade-in"],
    );
}

// ---------------------------------------------------------------------------
// 3. CSS reduced-motion media query disabling animation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn css_reduced_motion() {
    let app = test_app().await;
    let body = get_ok_text(app, "/style.css").await;
    assert_contains_all(&body, "GET /style.css", &["@media (prefers-reduced-motion"]);
}

// ---------------------------------------------------------------------------
// 4. app.js seen-message tracking: only NEW messages animate
// ---------------------------------------------------------------------------

#[tokio::test]
async fn app_js_seen_tracking() {
    let app = test_app().await;
    let body = get_ok_text(app, "/app.js").await;
    assert_contains_all(&body, "GET /app.js", &["msg-enter", "seenMsgIds"]);
}

// ---------------------------------------------------------------------------
// 5. Regression guards: existing class contracts preserved in app.js
// ---------------------------------------------------------------------------

#[tokio::test]
async fn regression_guards() {
    let app = test_app().await;
    let body = get_ok_text(app, "/app.js").await;
    assert_contains_all(
        &body,
        "GET /app.js",
        &[
            "sv-tool",
            "comment-bubble",
            "chat-frame",
            "chat-tabs",
            "card-agent-tree",
            "card-agent-node",
            "card-agent-running-dot",
        ],
    );
    assert_contains_none(
        &body,
        "GET /app.js",
        &["board-now-strip", "now-chip", "now-agent-node"],
    );
}
