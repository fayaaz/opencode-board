//! Static-contract tests for coordinator-chat pending/inbox restoration
//! (`static/app.js`).
//!
//! The symptom: reloading mid-turn lost the pending user bubble, busy
//! state, Stop button and queued messages because all of it lived in
//! in-memory globals and a DOM-only `__optimistic__` node. The contract
//! pinned here:
//! - `loadCoordinatorChat` consumes the durable `turns` returned by the
//!   messages endpoint and restores pending/busy state (Stop + running
//!   status + "Queue" composer) from them;
//! - the optimistic user bubble is keyed by a durable turn id and is
//!   re-keyed from the POST response, so the durable echo reconciles
//!   instead of duplicating;
//! - the client queue persists per project+session and is restored on
//!   reload;
//! - `session.inbox.*` events refresh the proxied upstream inbox and the
//!   inbox items are rendered/cancellable from the same queued list.
//!
//! Following `tests/coordinator_chat_project_switch.rs`, these are
//! static-contract tests (no DOM harness); `tests/js_syntax.rs` guards
//! parseability.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-pending-restore-{}.sqlite",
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

async fn app_js() -> String {
    let app = test_app().await;
    get_ok_text(app, "/app.js").await
}

/// The body of a top-level `function <name>(` / `async function <name>(`
/// declaration, up to the next top-level function declaration.
fn function_region<'a>(src: &'a str, name: &str) -> &'a str {
    let plain = format!("function {name}(");
    let async_needle = format!("async function {name}(");
    let (needle, start) = src
        .find(&async_needle)
        .map(|at| (async_needle.as_str(), at))
        .or_else(|| src.find(&plain).map(|at| (plain.as_str(), at)))
        .unwrap_or_else(|| panic!("app.js should define {name}"));
    let rest = &src[start + needle.len()..];
    let mut end = rest.len();
    for boundary in ["\nfunction ", "\nasync function "] {
        if let Some(index) = rest.find(boundary) {
            end = end.min(index);
        }
    }
    &rest[..end]
}

fn assert_contains_all(region: &str, context: &str, needles: &[&str]) {
    let missing: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| !region.contains(needle))
        .collect();
    assert!(
        missing.is_empty(),
        "{context} should contain all of {needles:?}; missing: {missing:?} \
         (region is {} chars)",
        region.chars().count()
    );
}

// ---------------------------------------------------------------------------
// 1. Reload restores the durable pending turn instead of losing it
// ---------------------------------------------------------------------------

#[tokio::test]
async fn load_restores_pending_turn_state_from_server() {
    let js = app_js().await;
    let load = function_region(&js, "loadCoordinatorChat");
    assert_contains_all(
        load,
        "loadCoordinatorChat must restore the server-backed pending state",
        &["turns", "restoreCoordinatorChatTurnState"],
    );

    let restore = function_region(&js, "restoreCoordinatorChatTurnState");
    assert_contains_all(
        restore,
        "restoreCoordinatorChatTurnState (a reload mid-turn must show the pending bubble, \
         running status and Stop, and keep the composer in queue mode)",
        &[
            "coordinatorChatPendingTurn = true",
            "setCoordinatorChatInterruptVisible(true)",
            "setCoordinatorChatStatus(true)",
            "updateCoordinatorComposerState",
            "user_message_id",
            "appendOptimisticChatMessage",
        ],
    );
}

// ---------------------------------------------------------------------------
// 2. Optimistic message is keyed by a durable id and re-keyed by the POST
// ---------------------------------------------------------------------------

#[tokio::test]
async fn optimistic_message_is_keyed_and_rekeyed_from_turn_id() {
    let js = app_js().await;
    let append = function_region(&js, "appendOptimisticChatMessage");
    assert_contains_all(
        append,
        "appendOptimisticChatMessage must accept and apply a durable chat key",
        &["key", "dataset.chatKey"],
    );
    let send = function_region(&js, "sendCoordinatorChatMessage");
    assert_contains_all(
        send,
        "sendCoordinatorChatMessage must re-key the optimistic bubble from the server turn id",
        &["turn_id", "rekeyCoordinatorChatOptimistic"],
    );
    assert!(
        js.contains("function rekeyCoordinatorChatOptimistic"),
        "app.js should define the optimistic re-key helper"
    );
}

// ---------------------------------------------------------------------------
// 3. The client queue survives a reload
// ---------------------------------------------------------------------------

#[tokio::test]
async fn queued_messages_persist_and_restore() {
    let js = app_js().await;
    assert_contains_all(
        &js,
        "app.js queue persistence",
        &[
            "opencode-board-coordinator-queues",
            "function saveCoordinatorChatQueue",
            "function restoreCoordinatorChatQueue",
        ],
    );
    let queue = function_region(&js, "queueChatMessage");
    assert_contains_all(
        queue,
        "queueChatMessage must persist the queue",
        &["saveCoordinatorChatQueue"],
    );
    let load = function_region(&js, "loadCoordinatorChat");
    assert_contains_all(
        load,
        "loadCoordinatorChat must restore the persisted queue",
        &["restoreCoordinatorChatQueue"],
    );
}

// ---------------------------------------------------------------------------
// 4. Upstream inbox events refresh the proxied inbox
// ---------------------------------------------------------------------------

#[tokio::test]
async fn inbox_events_and_proxy_are_wired() {
    let js = app_js().await;
    let stream = function_region(&js, "handleSessionStreamEvent");
    assert_contains_all(
        stream,
        "handleSessionStreamEvent must react to session.inbox.* events",
        &["session.inbox.", "handleCoordinatorInboxEvent"],
    );
    let inbox = function_region(&js, "refreshCoordinatorChatInbox");
    assert_contains_all(
        inbox,
        "refreshCoordinatorChatInbox must proxy the upstream inbox and reconcile pending state",
        &[
            "coordinator-chat/inbox",
            "coordinatorChatInboxItems",
            "renderCoordinatorChatQueue",
            "coordinatorChatPendingTurn",
        ],
    );
}
