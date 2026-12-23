//! RED-phase static-contract tests for chat parity 2/6: one shared chat shell.
//!
//! Feature: coordinator chat and card-session chat are two instances of the
//! same `<template id="chat-shell-template">` markup, driven by shared
//! render/composer helpers (`mountChatShell`, `renderChatMessages`). The
//! card-session surface is a tab panel in the top `#chat-frame` (also
//! reachable from the card face) and the agent/model/variant controls live
//! in its compact header.
//!
//! These tests only pin the static frontend contract; backend behaviour is
//! covered by the existing coordinator/session suites.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-chat-parity-shell-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

async fn test_app() -> Router {
    let config = Config::for_test(&temp_database_url());
    build_app(config).await.expect("build_app should succeed")
}

async fn get_ok_text(app: Router, uri: &str) -> String {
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
        "{uri} should contain all of {needles:?}; missing: {missing:?} \
         (body is {} chars)",
        body.chars().count()
    );
}

#[tokio::test]
async fn index_html_has_one_shared_chat_shell_template() {
    let app = test_app().await;
    let body = get_ok_text(app, "/").await;
    assert_contains_all(
        &body,
        "GET / (index.html)",
        &[
            r#"<template id="chat-shell-template">"#,
            r#"class="chat-shell""#,
            r#"class="chat-shell-header""#,
            r#"class="chat-shell-controls""#,
            r#"class="chat-shell-transcript"#,
            r#"class="chat-shell-composer""#,
            r#"class="chat-shell-input""#,
            r#"class="chat-shell-send""#,
            r#"class="chat-shell-stop""#,
            r#"class="chat-shell-file""#,
            // The single-page top chat frame hosts tabbed coordinator and
            // session surfaces, not a separate session-chat modal.
            r#"id="chat-frame""#,
            r#"id="chat-tabs""#,
            r#"id="session-viewer""#,
        ],
    );
    for stale in [
        r#"id="session-chat-modal""#,
        r#"id="session-chat-backdrop""#,
        r#"id="board-now-strip""#,
    ] {
        assert!(
            !body.contains(stale),
            "index.html should no longer contain {stale}"
        );
    }
    // The old permanent model form row above coordinator chat is gone; the
    // controls now live in the shared compact header.
    assert!(
        !body.contains("coordinator-chat-model-controls"),
        "index.html should no longer contain the permanent \
         coordinator-chat-model-controls form row"
    );
}

#[tokio::test]
async fn app_js_exposes_shared_shell_render_and_composer_helpers() {
    let app = test_app().await;
    let body = get_ok_text(app, "/app.js").await;
    assert_contains_all(
        &body,
        "GET /app.js",
        &[
            "mountChatShell",
            "renderChatMessages",
            "normalizeChatMessage",
            "chat-shell-header",
            "chat-shell-controls",
            "chat-shell-transcript",
            "chat-shell-composer",
            // Both surfaces mount the same shell.
            "coordinatorChatShell",
            "sessionChatShell",
            "mountChatShell(coordinatorChatHost",
            "mountChatShell(sessionViewerHost",
            // Legacy entry points stay as thin wrappers over the shared
            // renderer so existing behaviour is not regressed.
            "renderCoordinatorChatMessage",
            "renderSessionTranscript",
            // Card-face entry point into the session modal.
            "card-chat-btn",
            "openCardSessionChat",
        ],
    );
}

#[tokio::test]
async fn css_styles_shared_shell_and_keeps_legacy_surface_styles() {
    let app = test_app().await;
    let body = get_ok_text(app, "/style.css").await;
    assert_contains_all(
        &body,
        "GET /style.css",
        &[
            ".chat-shell",
            ".chat-shell-header",
            ".chat-shell-controls",
            ".chat-shell-transcript",
            ".chat-shell-composer",
            ".chat-shell-stop",
            ".chat-frame",
            ".chat-tab-panel[hidden]",
            ".session-viewer[hidden]",
            ".coordinator-chat-message",
            ".sv-tool",
            ".sv-reasoning",
        ],
    );
}

#[tokio::test]
async fn card_face_chat_entry_point_without_opening_the_drawer() {
    let app = test_app().await;
    let body = get_ok_text(app, "/app.js").await;
    // The card-face button stops the card's click-to-drawer handler and opens
    // / focuses a session tab in the top chat frame.
    assert_contains_all(
        &body,
        "GET /app.js",
        &[
            "card-chat-btn",
            "openCardSessionChat",
            "stopPropagation",
            "renderChatTabs",
        ],
    );
    assert!(
        body.contains("openChatTab") || body.contains("openSessionTab"),
        "GET /app.js should open/focus a session tab from openCardSessionChat"
    );
}
