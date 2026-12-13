//! RED-phase static-contract test for the "running tool looks stopped/idle"
//! recurrence (2026-12-13).
//!
//! Symptom: a coordinator chat turn starts a tool/command (often tool-only,
//! or text followed by a long silent tool). The backend emits a
//! `chat_partial` carrying the running tool parts and the frontend renders
//! them into the live transcript — but when the POST `/api/projects/{id}/
//! coordinator-chat` returns `202 pending` (capture timed out while the tool
//! was still in flight, no reply text finalized), the send handler treats the
//! response as a completed success: it clears the provisional/live transcript
//! (wiping the running tool block AND any preceding blocks) and marks the
//! composer/status idle. The turn is actually still running upstream, so the
//! transcript sits blank/frozen until reconciliation eventually completes.
//!
//! Contract under test (minimal fix): when the chat POST resolves with a
//! pending/still-running turn (e.g. `status === "pending"` / no finalized
//! reply), the frontend must keep the live transcript and busy/running state
//! intact (do NOT clear the provisional/live nodes, do NOT mark the status
//! idle). Only a genuinely completed reply may clear provisional state and
//! reconcile history.
//!
//! Only the frontend contract in `/app.js` is pinned, fetched unauthenticated
//! via oneshot (`tests/chat_stream_wiring.rs` pattern) — no real network, no
//! real OpenCode.

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-chat-running-tool-pending-ui-{}.sqlite",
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

/// The body of a top-level `function <name>(` declaration, up to the next
/// top-level function declaration (`function` or `async function`).
fn function_region<'a>(src: &'a str, name: &str) -> &'a str {
    let needle = format!("function {name}(");
    let start = src
        .find(&needle)
        .unwrap_or_else(|| panic!("app.js should define `{needle}`"));
    let rest = &src[start + needle.len()..];
    let mut end = rest.len();
    for boundary in ["\nfunction ", "\nasync function "] {
        if let Some(index) = rest.find(boundary) {
            end = end.min(index);
        }
    }
    &rest[..end]
}

/// Assert `region` contains every needle, reporting all missing ones at
/// once (so a RED failure lists exactly which substrings are absent today).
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

/// The coordinator chat POST can return 202 pending (turn still running
/// upstream, no finalized reply). The send handler must NOT treat that as a
/// completed turn: it must keep the live transcript and running/busy state so
/// the in-progress tool/command block and any preceding blocks remain visible
/// until the turn actually completes.
#[tokio::test]
async fn send_keeps_live_running_state_when_chat_post_returns_pending() {
    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;
    let region = function_region(&js, "sendCoordinatorChatMessage");

    // The handler must capture the POST result and detect a pending/still-running
    // turn (202 pending, no finalized reply) instead of assuming success means
    // "both messages persisted and turn done".
    assert_contains_all(
        region,
        "sendCoordinatorChatMessage must detect a pending (still-running) chat POST result",
        &["status", "pending"],
    );

    // When the turn is still pending/running, the live transcript (which holds
    // the running tool/command block and any preceding blocks streamed via
    // chat_partial) must NOT be cleared away and the composer must NOT be marked
    // idle. The provisional/live nodes are only cleared once a finalized reply
    // is actually persisted.
    //
    // We pin that the pending case gates the clear/reconcile path. The exact
    // variable name is not prescribed, but the function must branch on the
    // pending state before clearing provisional UI.
    let gates_clear_on_pending = (region.contains("!chatPending")
        || region.contains("!pending")
        || region.contains("pending === false")
        || region.contains("chatPending === false")
        || region.contains("isPending")
        || region.contains("turnPending"))
        && region.contains("clearCoordinatorChatProvisional");
    assert!(
        gates_clear_on_pending,
        "sendCoordinatorChatMessage must gate clearCoordinatorChatProvisional() on \
         the turn NOT being pending/running (keep the live running-tool transcript \
         visible until the turn actually completes). Function region:\n{region}"
    );
}
