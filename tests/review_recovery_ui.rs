//! RED-phase static-contract test for stuck AI review recovery in the UI.
//!
//! The nested `review` object on card JSON exposes a computed `stale` flag for
//! an abandoned 'reviewing' run (dead board process / expired lease). The
//! review badge must distinguish that state from a healthy run: show a
//! recovery hint instead of the plain "AI reviewing…", while a healthy
//! reviewing run keeps the plain text.
//!
//! Pins the frontend contract in the embedded static asset (`/app.js`),
//! fetched unauthenticated via oneshot (the `tests/landing_ui.rs` pattern).
//! No production code is changed by this file; the implementation must make
//! it pass.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-review-recovery-ui-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

async fn test_app() -> Router {
    let config = Config::for_test(&temp_database_url());
    build_app(config).await.expect("build_app should succeed")
}

/// GET without any auth cookie.
async fn get_text(app: Router, uri: &str) -> (StatusCode, String) {
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("request should build");
    let response = app.oneshot(request).await.expect("service should respond");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body should be readable")
        .to_bytes()
        .to_vec();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn get_ok_text(app: Router, uri: &str) -> String {
    let (status, body) = get_text(app, uri).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET {uri} should be 200 unauthenticated, got status {status}, body: {body}"
    );
    body
}

/// Slice one top-level JS function out of `static/app.js`: from its
/// `function <name>(` declaration up to the next top-level `function`.
fn slice_function<'a>(source: &'a str, name: &str) -> &'a str {
    let marker = format!("function {name}(");
    let start = source
        .find(&marker)
        .unwrap_or_else(|| panic!("static/app.js must define `{name}`"));
    let rest = &source[start..];
    let end = rest[1..]
        .find("\nfunction ")
        .map(|offset| 1 + offset)
        .unwrap_or(rest.len());
    &rest[..end]
}

#[tokio::test]
async fn review_badge_distinguishes_stale_ai_reviews() {
    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;
    let badge = slice_function(&js, "reviewBadgeText");
    let lower = badge.to_ascii_lowercase();

    assert!(
        lower.contains("stale"),
        "reviewBadgeText must distinguish an abandoned (stale) reviewing run, got:\n{badge}"
    );
    assert!(
        badge.contains(".stale")
            || badge.contains("[\"stale\"]")
            || badge.contains("['stale']"),
        "reviewBadgeText must read the nested review `stale` flag exposed by card JSON, got:\n{badge}"
    );
    assert!(
        ["recover", "stuck", "lease", "expired"]
            .iter()
            .any(|hint| lower.contains(hint)),
        "the stale reviewing badge must hint at recovery (recover/stuck/lease/expired), got:\n{badge}"
    );
    assert!(
        badge.contains("AI reviewing…"),
        "a healthy reviewing run keeps the plain `AI reviewing…` badge, got:\n{badge}"
    );
}
