//! Message-actions UI static-contract tests.
//!
//! Pins the frontend contract for fork/revert from a chat message:
//! - `/app.js` contains `chatMessageActions`, `chat-message-actions`,
//!   `chat-fork-btn`, `chat-revert-btn`, `forkChatMessage` and
//!   `revertChatMessage`.
//! - `sessionMessageElement` calls `chatMessageActions`;
//!   `chatMessageActions` references both buttons and the fork/revert
//!   handlers, guarding child/standalone (`viewedSessionId`) views.
//! - `forkChatMessage` / `revertChatMessage` confirm first (`confirm(`),
//!   send `message_id` to the session-fork/session-revert endpoints
//!   (card) or `/coordinator-chat/sessions/.../fork|revert`, and surface
//!   errors (`setMessage`, `e.message`) — unsupported ops are explained,
//!   never faked.
//! - `/style.css` contains `.chat-message-actions`, `.chat-fork-btn`,
//!   `.chat-revert-btn`.
//!
//! Harness mirrors tests/session_management_ui.rs: in-process app via
//! `Config::for_test`, `oneshot` GETs of the embedded assets, and
//! brace-scoped function-body assertions.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-message-actions-ui-{}.sqlite",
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

async fn assets() -> (String, String, String) {
    let app = test_app().await;
    let index = get_text(app.clone(), "/").await;
    let js = get_text(app.clone(), "/app.js").await;
    let css = get_text(app, "/style.css").await;
    (index, js, css)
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

/// `/app.js` exposes the per-message fork/revert hooks and classes, and
/// `/style.css` styles the action bar and its buttons.
#[tokio::test]
async fn chat_message_action_markers() {
    let (_index, js, css) = assets().await;
    assert_contains_all(
        &js,
        "GET /app.js",
        &[
            "chatMessageActions",
            "chat-message-actions",
            "chat-fork-btn",
            "chat-revert-btn",
            "forkChatMessage",
            "revertChatMessage",
        ],
    );
    assert_contains_all(
        &css,
        "GET /style.css",
        &[
            ".chat-message-actions",
            ".chat-fork-btn",
            ".chat-revert-btn",
        ],
    );
}

/// `sessionMessageElement` renders the per-message actions; the action bar
/// wires both buttons to the handlers and guards child/standalone views
/// (via `viewedSessionId`) rather than showing fork/revert there.
#[tokio::test]
async fn session_message_element_renders_chat_message_actions() {
    let (_index, js, _css) = assets().await;

    let element = js_function_body(&js, "sessionMessageElement");
    assert_contains_all(element, "sessionMessageElement()", &["chatMessageActions"]);

    let actions = js_function_body(&js, "chatMessageActions");
    assert_contains_all(
        actions,
        "chatMessageActions()",
        &[
            "chat-fork-btn",
            "chat-revert-btn",
            "forkChatMessage",
            "revertChatMessage",
            "viewedSessionId",
        ],
    );
}

/// Fork from a message: confirmation-guarded, posts `message_id` to the
/// card `/session-fork` or coordinator `/coordinator-chat/sessions/.../fork`
/// endpoint, and surfaces errors (`setMessage` + `e.message`) — never faked.
#[tokio::test]
async fn fork_chat_message_hook() {
    let (_index, js, _css) = assets().await;
    let fork = js_function_body(&js, "forkChatMessage");
    assert_contains_all(
        fork,
        "forkChatMessage()",
        &[
            "confirm(",
            "message_id",
            "/session-fork",
            "/fork",
            "/coordinator-chat/sessions/",
            "setMessage",
            "e.message",
        ],
    );
}

/// Revert to a message: confirmation-guarded, posts `message_id` to the
/// card `/session-revert` or coordinator
/// `/coordinator-chat/sessions/.../revert` endpoint, and surfaces errors
/// (`setMessage` + `e.message`) — never faked.
#[tokio::test]
async fn revert_chat_message_hook() {
    let (_index, js, _css) = assets().await;
    let revert = js_function_body(&js, "revertChatMessage");
    assert_contains_all(
        revert,
        "revertChatMessage()",
        &[
            "confirm(",
            "message_id",
            "/session-revert",
            "/revert",
            "/coordinator-chat/sessions/",
            "setMessage",
            "e.message",
        ],
    );
}

/// OPENCO-177: the per-message fork/revert hooks remain functional in the
/// single-page top chat frame (coordinator tab + session tabs); no modal
/// backdrop/dialog flow remains to gate access to them.
#[tokio::test]
async fn chat_message_actions_work_in_top_tab_frame() {
    let (index, js, _css) = assets().await;
    assert_contains_all(
        &index,
        "GET / (index.html)",
        &[r#"id="chat-frame""#, r#"id="chat-tabs""#],
    );
    assert_contains_none(
        &index,
        "GET / (index.html)",
        &[
            r#"id="session-chat-modal""#,
            r#"id="session-chat-backdrop""#,
        ],
    );
    assert_contains_none(
        &js,
        "GET /app.js",
        &["session-chat-modal", "session-chat-backdrop"],
    );
    assert_contains_all(
        &js,
        "GET /app.js",
        &[
            "renderChatTabs",
            "activateChatTab",
            "sessionMessageElement",
            "chatMessageActions",
        ],
    );
}
