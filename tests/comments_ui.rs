//! RED-phase static-contract tests for card comment bubbles.
//!
//! Contract (future impl):
//! - Every card comment rendered in the drawer as its own bubble element
//!   with class "comment-bubble" (today `loadComments` in
//!   `static/app.js` renders `div.drawer-comment`).
//! - Own comments (`author_id == current user id`) additionally class
//!   "comment-bubble-own".
//! - Coordinator outcome comments (`author_name === "Coordinator"`)
//!   additionally class "comment-bubble-outcome" (today rendered as
//!   `drawer-comment` + `" outcome"`).
//! - Bubble contains author name + body (+ existing sent badge/actions
//!   preserved, e.g. the "Send to agent" button).
//!
//! These tests pin only the frontend contract in the static assets
//! (`/app.js`, `/style.css`), fetched unauthenticated via oneshot
//! (the `tests/session_viewer.rs` pattern).

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-comments-ui-{}.sqlite",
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
// 1. app.js renders comments as bubbles with own/outcome variants
// ---------------------------------------------------------------------------

#[tokio::test]
async fn app_js_comment_bubble_classes() {
    let app = test_app().await;
    let body = get_ok_text(app, "/app.js").await;
    assert_contains_all(
        &body,
        "GET /app.js",
        &[
            "comment-bubble",
            "comment-bubble-own",
            "comment-bubble-outcome",
        ],
    );
}

// ---------------------------------------------------------------------------
// 2. CSS styles for the bubble classes
// ---------------------------------------------------------------------------

#[tokio::test]
async fn css_comment_bubble_styles() {
    let app = test_app().await;
    let body = get_ok_text(app, "/style.css").await;
    assert_contains_all(
        &body,
        "GET /style.css",
        &[
            ".comment-bubble",
            ".comment-bubble-own",
            ".comment-bubble-outcome",
        ],
    );
}

// ---------------------------------------------------------------------------
// 3. Bubble rendering preserves existing comment actions (no regression)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn app_js_bubble_uses_author() {
    let app = test_app().await;
    let body = get_ok_text(app, "/app.js").await;
    assert_contains_all(&body, "GET /app.js", &["comment-bubble", "Send to agent"]);
}
