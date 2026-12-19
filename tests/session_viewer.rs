//! RED-phase static-contract tests for the session transcript viewer.
//!
//! Feature: "View Session" renders a web-UI-like transcript instead of raw
//! JSON. Backend passthrough already exists (`GET /api/cards/{id}/messages`,
//! covered in `tests/session_views.rs`); these tests pin only the frontend
//! contract in the static assets (`/`, `/app.js`, `/style.css`), fetched
//! unauthenticated via oneshot (the `tests/static_files.rs` / frontend-hooks
//! pattern from `tests/comments.rs` / `tests/model_visibility.rs`).
//!
//! Real message shapes (OpenAPI verified):
//! - `GET /api/session/{id}/message` ->
//!   `{"data":[Session.Message.Info...],"cursor":{...}}`
//! - User: `{"id","time":{"created":ms},"type":"user","text":"...","files":[...]?}`
//! - Assistant: `{"id","time":{...},"type":"assistant","agent":"build",
//!   "model":{"id":"gpt-5","providerID":"openai","variant":"high"},
//!   "content":[{"type":"text","text":"..."},
//!   {"type":"reasoning","text":"..."},
//!   {"type":"tool","id":"t1","name":"edit",
//!   "state":{"status":"completed","input":{...},
//!   "content":[{"type":"text","text":"output"}]},"time":{...}}], ...}`
//! - Tool states: `streaming{input}`, `running{input,metadata,data}`,
//!   `completed{input,content,metadata}`, `error{input,error:string,content}`
//!
//! Implementer-facing names pinned here:
//! - JS: `renderSessionTranscript`, `loadSessionMessages`, `escapeHtml`
//! - CSS classes: `.session-viewer`, `.sv-tool`, `.sv-reasoning`, `.sv-user`,
//!   `.sv-assistant`
//! - Container: `id="session-viewer"`

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-session-viewer-{}.sqlite",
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
// 1. Index HTML has the viewer container
// ---------------------------------------------------------------------------

#[tokio::test]
async fn index_html_has_viewer_container() {
    let app = test_app().await;
    let body = get_ok_text(app, "/").await;
    assert_contains_all(&body, "GET / (index.html)", &[r#"id="session-viewer""#]);
}

// ---------------------------------------------------------------------------
// 2. app.js has the transcript renderer and viewer classes
// ---------------------------------------------------------------------------

#[tokio::test]
async fn app_js_transcript_renderer() {
    let app = test_app().await;
    let body = get_ok_text(app, "/app.js").await;
    assert_contains_all(
        &body,
        "GET /app.js",
        &[
            "renderSessionTranscript",
            "session-viewer",
            "sv-tool",
            "sv-reasoning",
            "sv-user",
            "sv-assistant",
        ],
    );
}

// ---------------------------------------------------------------------------
// 3. app.js handles the real message shapes
// ---------------------------------------------------------------------------

#[tokio::test]
async fn app_js_handles_real_shapes() {
    let app = test_app().await;
    let body = get_ok_text(app, "/app.js").await;
    // Reasoning part handling ("reasoning") and tool parts ("tool"), tool
    // state handling ("completed", "error", "sv-tool"), model ref rendering
    // ("providerID"), and content array handling ("Array.isArray").
    assert_contains_all(
        &body,
        "GET /app.js",
        &[
            "reasoning",
            "tool",
            "completed",
            "error",
            "sv-tool",
            "providerID",
            "Array.isArray",
        ],
    );
}

// ---------------------------------------------------------------------------
// 4. Viewer controls: loadSessionMessages hook + "View Session" label
// ---------------------------------------------------------------------------

#[tokio::test]
async fn app_js_viewer_controls() {
    let app = test_app().await;
    let body = get_ok_text(app.clone(), "/app.js").await;
    assert_contains_all(&body, "GET /app.js", &["loadSessionMessages"]);

    // The "Jump into session" button label (in index.html) must be present.
    let index = get_ok_text(app, "/").await;
    assert_contains_all(&index, "GET / (index.html)", &["Jump into session"]);
}

// ---------------------------------------------------------------------------
// 5. CSS viewer styles
// ---------------------------------------------------------------------------

#[tokio::test]
async fn css_viewer_styles() {
    let app = test_app().await;
    let body = get_ok_text(app, "/style.css").await;
    assert_contains_all(
        &body,
        "GET /style.css",
        &[".session-viewer", ".sv-tool", ".sv-reasoning"],
    );
}

// ---------------------------------------------------------------------------
// 6. Viewer uses the card messages endpoint
// ---------------------------------------------------------------------------

#[tokio::test]
async fn viewer_uses_messages_endpoint() {
    let app = test_app().await;
    let body = get_ok_text(app, "/app.js").await;
    // Card messages endpoint: /api/cards/{id}/messages.
    assert_contains_all(&body, "GET /app.js", &["/messages"]);
}

// ---------------------------------------------------------------------------
// 7. Markdown-lite rendering is built on an escaping helper (XSS-safe)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn markdown_lite_and_escaping() {
    let app = test_app().await;
    let body = get_ok_text(app, "/app.js").await;
    assert_contains_all(&body, "GET /app.js", &["escapeHtml"]);
}
