//! Session management UI static-contract tests.
//!
//! Pins the frontend contract for the session-management acceptance item:
//! - `static/index.html` coordinator header includes controls with ids
//!   `coordinator-chat-session-filter`,
//!   `coordinator-chat-session-rename-btn`,
//!   `coordinator-chat-session-archive-btn`; the session viewer includes
//!   `session-viewer-info-btn` and a hidden panel
//!   `session-viewer-session-info` (with child fields for
//!   title/model/created/updated).
//! - `static/app.js` includes the hooks: `populateCoordinatorChatSessionSelect`
//!   filtering by `coordinatorChatSessionFilter`/title/label;
//!   `renameCoordinatorChatSession` using PATCH
//!   `/coordinator-chat/sessions/`; `archiveCoordinatorChatSession` using
//!   `confirm(` and DELETE `/coordinator-chat/sessions/`; `loadSessionInfo`
//!   fetching `/session-info` and rendering title/model/created/updated
//!   using `formatProviderModel` and `created_at`/`updated_at`, surfacing
//!   error text in the panel (no fake values).
//! - `static/style.css` includes classes for the new controls/panel.
//!
//! The harness mirrors tests/chat_management_ui.rs: in-process Axum app via
//! `Config::for_test`, `oneshot` GETs of the embedded static assets, and
//! substring/region assertions over `/`, `/app.js` and `/style.css`.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-session-management-ui-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

async fn test_app() -> Router {
    let config = Config::for_test(&temp_database_url());
    build_app(config).await.expect("build_app should succeed")
}

async fn get_text(app: Router, uri: &str) -> String {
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

fn assert_contains_all(body: &str, uri: &str, needles: &[&str]) {
    let missing: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| !body.contains(needle))
        .collect();
    assert!(
        missing.is_empty(),
        "{uri} should contain all of {needles:?}; missing: {missing:?}"
    );
}

async fn assets() -> (String, String, String) {
    let app = test_app().await;
    let index = get_text(app.clone(), "/").await;
    let js = get_text(app.clone(), "/app.js").await;
    let css = get_text(app, "/style.css").await;
    (index, js, css)
}

/// Slice `body` from `start` (inclusive) up to `end` (exclusive).
fn region<'a>(body: &'a str, start: &str, end: &str) -> &'a str {
    let start_idx = body
        .find(start)
        .unwrap_or_else(|| panic!("expected marker {start:?} in body"));
    let rest = &body[start_idx..];
    let end_idx = rest
        .find(end)
        .unwrap_or_else(|| panic!("expected marker {end:?} after {start:?}"));
    &rest[..end_idx]
}

/// Extract a JS function body (`function name(...) { ... }`) with brace
/// matching, so assertions are scoped to that function only.
fn js_function_body<'a>(js: &'a str, name: &str) -> &'a str {
    let marker = format!("function {name}(");
    let start = js
        .find(&marker)
        .unwrap_or_else(|| panic!("expected `{marker}` in /app.js"));
    let open = start
        + js[start..]
            .find('{')
            .unwrap_or_else(|| panic!("expected a body for {name}"));
    let mut depth = 0usize;
    for (offset, ch) in js[open..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return &js[open..open + offset + 1];
                }
            }
            _ => {}
        }
    }
    panic!("unterminated body for {name}");
}

/// Coordinator header: filter input + rename/archive buttons live on the
/// live coordinator surface (before the shared chat-shell template).
#[tokio::test]
async fn coordinator_session_controls_markup() {
    let (index, _js, _css) = assets().await;
    let header = region(
        &index,
        r#"id="coordinator-chat-section""#,
        r#"id="chat-shell-template""#,
    );
    assert_contains_all(
        header,
        "GET / (coordinator chat header)",
        &[
            "coordinator-chat-session-select",
            "coordinator-chat-session-filter",
            "coordinator-chat-session-rename-btn",
            "coordinator-chat-session-archive-btn",
        ],
    );
}

/// Session viewer: an Info button plus a hidden info panel with
/// title/model/created/updated fields.
#[tokio::test]
async fn session_viewer_info_markup() {
    let (index, _js, _css) = assets().await;
    let viewer = region(
        &index,
        r#"id="session-viewer""#,
        r#"<script src="/app.js">"#,
    );
    assert_contains_all(
        viewer,
        "GET / (session viewer)",
        &[
            "session-viewer-info-btn",
            "session-viewer-session-info",
            "session-info-title",
            "session-info-model",
            "session-info-created",
            "session-info-updated",
        ],
    );
    // The panel starts hidden (revealed by the Info button / loadSessionInfo).
    let panel_idx = viewer
        .find(r#"id="session-viewer-session-info""#)
        .expect("session viewer should contain #session-viewer-session-info");
    let panel_tag = &viewer[panel_idx..(panel_idx + 300).min(viewer.len())];
    assert!(
        panel_tag.contains("hidden"),
        "#session-viewer-session-info should start hidden, got tag region: {panel_tag:?}"
    );
}

/// Coordinator session hooks: filter-aware select population, rename via
/// PATCH, archive via confirm + DELETE.
#[tokio::test]
async fn coordinator_session_management_hooks() {
    let (_index, js, _css) = assets().await;
    assert_contains_all(
        &js,
        "GET /app.js",
        &[
            "coordinatorChatSessionFilter",
            "renameCoordinatorChatSession",
            "archiveCoordinatorChatSession",
        ],
    );

    let populate = js_function_body(&js, "populateCoordinatorChatSessionSelect");
    assert_contains_all(
        populate,
        "populateCoordinatorChatSessionSelect()",
        &["coordinatorChatSessionFilter", "title", "label"],
    );

    let rename = js_function_body(&js, "renameCoordinatorChatSession");
    assert_contains_all(
        rename,
        "renameCoordinatorChatSession()",
        &["PATCH", "/coordinator-chat/sessions/", "title"],
    );

    let archive = js_function_body(&js, "archiveCoordinatorChatSession");
    assert_contains_all(
        archive,
        "archiveCoordinatorChatSession()",
        &["confirm(", "DELETE", "/coordinator-chat/sessions/"],
    );
}

/// Session-info loader: fetches `/session-info` and renders
/// title/model/created/updated (model via `formatProviderModel`, times via
/// `created_at`/`updated_at`), surfacing errors in the panel.
#[tokio::test]
async fn session_info_loader_hook() {
    let (_index, js, _css) = assets().await;
    assert_contains_all(&js, "GET /app.js", &["loadSessionInfo", "/session-info"]);

    let loader = js_function_body(&js, "loadSessionInfo");
    assert_contains_all(
        loader,
        "loadSessionInfo()",
        &[
            "/session-info",
            "formatProviderModel",
            "created_at",
            "updated_at",
            "session-info-title",
            "session-info-model",
            "session-info-created",
            "session-info-updated",
        ],
    );
    // Errors are surfaced in the panel (textContent in a catch path), never
    // replaced with fabricated values.
    assert!(
        loader.contains("catch") && loader.contains("textContent"),
        "loadSessionInfo() should surface errors via textContent in a catch path, got: {loader}"
    );
}

/// Styles for the new controls and the session-info panel.
#[tokio::test]
async fn session_management_css() {
    let (_index, _js, css) = assets().await;
    assert_contains_all(
        &css,
        "GET /style.css",
        &[
            ".chat-session-filter",
            ".chat-session-management",
            ".sv-session-info",
        ],
    );
}
