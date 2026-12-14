//! RED-phase static-contract tests: coordinator chat must not show
//! duplicated messages (2026-12-14).
//!
//! Symptom: the coordinator chat showed duplicated bubbles even though
//! the stored/upstream messages are unique — a frontend-only rendering
//! duplication with two mechanisms in `static/app.js`:
//!
//! 1. `handleCoordinatorChatPartial` renders streamed assistant items
//!    into a `.coordinator-chat-live-transcript` holder marked
//!    `data-chat-preserve`. The patcher never removes preserve nodes,
//!    so when the full coordinator transcript renders into the main
//!    list (stream apply in `handleSessionStreamEvent`, or the
//!    reload/resync in `loadCoordinatorChat`), the holder's items sit
//!    alongside the transcript's own copies of the same messages.
//! 2. The optimistic user bubble (`data-chat-preserve` +
//!    `data-chat-optimistic`, `__optimistic__` key) survives next to
//!    the transcript's own user node while a pending turn keeps
//!    `coordinatorChatSendInFlight` true.
//!
//! Contract under test (minimal fix): rendering the *full* coordinator
//! transcript into the main list supersedes provisional UI — it clears
//! the live holder and drops the optimistic node once a transcript
//! user node represents its text. This must NOT regress the
//! pending-turn live visibility pinned by
//! `tests/chat_running_tool_pending_ui.rs` (1df1ad5): clearing happens
//! in the transcript render, never merely because the chat POST
//! returned 202 pending.
//!
//! Only the frontend contract in `/app.js` is pinned, fetched
//! unauthenticated via oneshot (`tests/chat_stream_wiring.rs` pattern)
//! — no real network, no real OpenCode.

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-chat-duplicate-render-{}.sqlite",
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

// ---------------------------------------------------------------------------
// 1. Rendering the full coordinator transcript clears the live holder and
//    the represented optimistic node (central renderer, main list only)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn full_coordinator_transcript_render_clears_live_holder_and_represented_optimistic() {
    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;
    let region = function_region(&js, "renderSessionTranscript");
    assert_contains_all(
        region,
        "renderSessionTranscript (full transcript into the main coordinator \
         list must supersede the live holder + represented optimistic node)",
        &[
            "!isLiveCoordinatorHolder",
            "clearCoordinatorChatLiveHolders",
            "dropCoordinatorChatOptimisticIfRepresented",
        ],
    );
}

// ---------------------------------------------------------------------------
// 2. The supersede helpers target the live holder / optimistic node and
//    match the optimistic bubble against transcript user text
// ---------------------------------------------------------------------------

#[tokio::test]
async fn supersede_helpers_clear_live_holder_and_match_optimistic_by_user_text() {
    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;

    let holder_region = function_region(&js, "clearCoordinatorChatLiveHolders");
    assert_contains_all(
        holder_region,
        "clearCoordinatorChatLiveHolders",
        &["coordinator-chat-live-transcript"],
    );

    let optimistic_region = function_region(&js, "dropCoordinatorChatOptimisticIfRepresented");
    assert_contains_all(
        optimistic_region,
        "dropCoordinatorChatOptimisticIfRepresented (drop the optimistic \
         bubble only once a transcript user node represents its text)",
        &[
            "coordinator-chat-optimistic",
            "coordinator-chat-body",
            "includes",
        ],
    );
}

// ---------------------------------------------------------------------------
// 3. Every full-transcript render path funnels through the superseding
//    renderer: stream apply and reload/resync, plus the stored-message
//    fallback in loadCoordinatorChat (a chat_partial arriving during the
//    transcript await can recreate the holder after the pre-fetch clear)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stream_apply_and_reload_paths_render_full_transcript_and_fallback_clears_holder() {
    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;

    let stream_region = function_region(&js, "handleSessionStreamEvent");
    assert_contains_all(
        stream_region,
        "handleSessionStreamEvent coordinator stream-apply path",
        &["coordinatorTranscriptMessages", "renderSessionTranscript"],
    );

    let load_region = function_region(&js, "loadCoordinatorChat");
    assert_contains_all(
        load_region,
        "loadCoordinatorChat (reload/resync renders the full transcript and \
         its stored-message fallback must also supersede a holder recreated \
         during the await)",
        &[
            "renderSessionTranscript",
            "clearCoordinatorChatLiveHolders",
            "dropCoordinatorChatOptimisticIfRepresented",
        ],
    );
}

// ---------------------------------------------------------------------------
// 4. Pending-turn live visibility is NOT regressed: the send handler must
//    not clear the live holder merely because the POST returned 202
//    pending (that clearing belongs to the transcript render only)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn send_handler_does_not_clear_live_holder_on_pending() {
    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;
    let region = function_region(&js, "sendCoordinatorChatMessage");
    assert!(
        !region.contains("clearCoordinatorChatLiveHolders")
            && !region.contains("dropCoordinatorChatOptimisticIfRepresented"),
        "sendCoordinatorChatMessage must not supersede live/optimistic UI \
         directly (a 202 pending turn must keep its live transcript until \
         the full transcript render supersedes it). Function region:\n{region}"
    );
    assert_contains_all(
        region,
        "sendCoordinatorChatMessage pending gate (existing 1df1ad5 contract)",
        &["chatPending", "clearCoordinatorChatProvisional"],
    );
}
