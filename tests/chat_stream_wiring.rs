//! RED-phase static-contract tests wiring live per-part chat streaming into
//! both chat surfaces.
//!
//! The pure reducer block already exists in `static/app.js`
//! (`// BEGIN chat-stream-pure` … `// END chat-stream-pure`:
//! `chatStreamStateInit`, `chatStreamStateObserve`, `chatStreamStateResync`,
//! `chatStreamCompareVersion`, `chatStreamAcceptPart`, `chatStreamMergePart`,
//! `chatStreamStepLabel`, `chatStreamMatchesSession`,
//! `chatStreamStopDisabled`, `chatStreamFallbackDelayMs`,
//! `chatStreamResyncKind`). This file pins the *wiring* around it:
//!
//! - `connectLive` dispatches WS `session_event` / `stream_reset` messages
//!   and resyncs open chat surfaces on (re)connect.
//! - `handleSessionStreamEvent` observes/merges parts into both transcripts
//!   without a full refetch, handles gap/epoch resync, matches the card and
//!   coordinator sessions, and refreshes gates (permissions/questions).
//! - The 5s polling interval becomes the slow
//!   `chatStreamFallbackDelayMs()` fallback; `session_update` reloads are
//!   throttled by the same delay.
//! - The composer's Stop button stays usable mid-tool-call
//!   (`chatStreamStopDisabled`), and status pills render the real step label
//!   (`chatStreamStepLabel`, `opts.step`) for both the card session and the
//!   coordinator chat (`setCoordinatorChatStatus(label)`).
//! - Stream caches are cleared on project switch and modal close
//!   (`resetChatStreamCaches`), and the transcript loaders read/write the
//!   shared cache arrays (`sessionTranscriptMessages`,
//!   `coordinatorTranscriptMessages`) plus the coordinator upstream session id.
//!
//! Only the frontend contract in `/app.js` is pinned, fetched unauthenticated
//! via oneshot (`tests/chat_streaming_ui.rs` pattern) — no real network, no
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
        "opencode-board-chat-stream-wiring-{}.sqlite",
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
// 1. connectLive dispatches session stream events and resyncs on reconnect
// ---------------------------------------------------------------------------

#[tokio::test]
async fn connect_live_dispatches_session_stream_events() {
    let app = test_app().await;
    let body = get_ok_text(app, "/app.js").await;
    let region = function_region(&body, "connectLive");
    assert_contains_all(
        region,
        "connectLive",
        &[
            "session_event",
            "stream_reset",
            "onopen",
            "resyncOpenChatSurfaces",
        ],
    );
}

// ---------------------------------------------------------------------------
// 2. handleSessionStreamEvent exists
// ---------------------------------------------------------------------------

#[tokio::test]
async fn app_js_defines_handle_session_stream_event() {
    let app = test_app().await;
    let body = get_ok_text(app, "/app.js").await;
    assert!(
        body.contains("function handleSessionStreamEvent"),
        "app.js should define `function handleSessionStreamEvent` to route live \
         session stream events into both chat surfaces"
    );
}

// ---------------------------------------------------------------------------
// 3. handleSessionStreamEvent wires reducer, transcripts, resync and gates
// ---------------------------------------------------------------------------

#[tokio::test]
async fn handle_session_stream_event_wires_reducer_and_refreshes_gates() {
    let app = test_app().await;
    let body = get_ok_text(app, "/app.js").await;
    let region = function_region(&body, "handleSessionStreamEvent");
    assert_contains_all(
        region,
        "handleSessionStreamEvent",
        &[
            "chatStreamStateObserve",
            "chatStreamMergePart",
            "renderSessionTranscript",
            "chatStreamResyncKind",
            "chatStreamMatchesSession",
            "coordinatorUpstreamSessionId",
            "scheduleSessionGatesRefresh",
            "loadPermissions",
            "loadQuestions",
        ],
    );
}

// ---------------------------------------------------------------------------
// 4. Session viewer polling uses the slow stream fallback delay, not 5000ms
// ---------------------------------------------------------------------------

#[tokio::test]
async fn session_auto_refresh_uses_stream_fallback_delay() {
    let app = test_app().await;
    let body = get_ok_text(app, "/app.js").await;
    let region = function_region(&body, "startSessionViewerAutoRefresh");
    assert_contains_all(
        region,
        "startSessionViewerAutoRefresh",
        &["chatStreamFallbackDelayMs()"],
    );
    assert!(
        !region.contains("5000"),
        "startSessionViewerAutoRefresh should poll on the slow \
         chatStreamFallbackDelayMs() fallback cadence instead of the hard-coded \
         5000ms interval"
    );
}

// ---------------------------------------------------------------------------
// 5. session_update reloads are throttled by the stream fallback delay
// ---------------------------------------------------------------------------

#[tokio::test]
async fn handle_session_update_uses_stream_fallback_delay_and_reloads() {
    let app = test_app().await;
    let body = get_ok_text(app, "/app.js").await;
    let region = function_region(&body, "handleSessionUpdate");
    assert_contains_all(
        region,
        "handleSessionUpdate",
        &["chatStreamFallbackDelayMs()", "loadSessionMessages"],
    );
}

// ---------------------------------------------------------------------------
// 6. Stop stays usable mid-tool-call via the shared reducer helper
// ---------------------------------------------------------------------------

#[tokio::test]
async fn session_composer_stop_uses_stream_stop_disabled() {
    let app = test_app().await;
    let body = get_ok_text(app, "/app.js").await;
    let region = function_region(&body, "updateSessionComposerState");
    assert_contains_all(
        region,
        "updateSessionComposerState",
        &["chatStreamStopDisabled"],
    );
}

// ---------------------------------------------------------------------------
// 7. Session status pill renders the real step label
// ---------------------------------------------------------------------------

#[tokio::test]
async fn session_chat_status_renders_stream_step_label() {
    let app = test_app().await;
    let body = get_ok_text(app, "/app.js").await;
    let region = function_region(&body, "updateSessionChatStatus");
    assert_contains_all(
        region,
        "updateSessionChatStatus",
        &["opts.step", "chatStreamStepLabel"],
    );
}

// ---------------------------------------------------------------------------
// 8. Coordinator status pill takes a label (same step-label contract)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn coordinator_chat_status_accepts_label() {
    let app = test_app().await;
    let body = get_ok_text(app, "/app.js").await;
    let region = function_region(&body, "setCoordinatorChatStatus");
    assert_contains_all(region, "setCoordinatorChatStatus", &["label"]);
}

// ---------------------------------------------------------------------------
// 9. Switching projects clears stream caches
// ---------------------------------------------------------------------------

#[tokio::test]
async fn coordinator_project_switch_resets_stream_caches() {
    let app = test_app().await;
    let body = get_ok_text(app, "/app.js").await;
    let region = function_region(&body, "beginCoordinatorChatProjectSwitch");
    assert_contains_all(
        region,
        "beginCoordinatorChatProjectSwitch",
        &["resetChatStreamCaches"],
    );
}

// ---------------------------------------------------------------------------
// 10. Closing a session chat tab clears stream caches
// ---------------------------------------------------------------------------

#[tokio::test]
async fn close_session_tab_resets_stream_caches() {
    let app = test_app().await;
    let body = get_ok_text(app, "/app.js").await;
    let (name, region) = if body.contains("function closeChatTab(") {
        ("closeChatTab", function_region(&body, "closeChatTab"))
    } else {
        (
            "closeSessionViewer",
            function_region(&body, "closeSessionViewer"),
        )
    };
    assert_contains_all(region, name, &["resetChatStreamCaches"]);
}

// ---------------------------------------------------------------------------
// 11. resetChatStreamCaches clears both surfaces and the upstream session id
// ---------------------------------------------------------------------------

#[tokio::test]
async fn reset_chat_stream_caches_clears_both_surfaces() {
    let app = test_app().await;
    let body = get_ok_text(app, "/app.js").await;
    let region = function_region(&body, "resetChatStreamCaches");
    assert_contains_all(
        region,
        "resetChatStreamCaches",
        &[
            "sessionTranscriptMessages",
            "coordinatorTranscriptMessages",
            "sessionStreamState",
            "coordinatorStreamState",
            "coordinatorUpstreamSessionId",
        ],
    );
}

// ---------------------------------------------------------------------------
// 12. Session transcript loader reads/writes the shared cache array
// ---------------------------------------------------------------------------

#[tokio::test]
async fn load_session_messages_uses_session_transcript_cache() {
    let app = test_app().await;
    let body = get_ok_text(app, "/app.js").await;
    let region = function_region(&body, "loadSessionMessages");
    assert_contains_all(
        region,
        "loadSessionMessages",
        &["sessionTranscriptMessages"],
    );
}

// ---------------------------------------------------------------------------
// 13. Coordinator chat loader uses its transcript cache + upstream session id
// ---------------------------------------------------------------------------

#[tokio::test]
async fn load_coordinator_chat_uses_coordinator_transcript_cache() {
    let app = test_app().await;
    let body = get_ok_text(app, "/app.js").await;
    let region = function_region(&body, "loadCoordinatorChat");
    assert_contains_all(
        region,
        "loadCoordinatorChat",
        &[
            "coordinatorTranscriptMessages",
            "coordinatorUpstreamSessionId",
        ],
    );
}

// ---------------------------------------------------------------------------
// 14. The session surface scopes its reducer state to the session on screen
// ---------------------------------------------------------------------------

#[tokio::test]
async fn session_surface_scopes_stream_state_to_viewed_session() {
    let app = test_app().await;
    let body = get_ok_text(app, "/app.js").await;
    let region = function_region(&body, "handleSessionStreamEvent");
    assert_contains_all(
        region,
        "handleSessionStreamEvent",
        &[
            // A new session restarts its seq space at 1; an unscoped state
            // would drop it as a stale duplicate.
            "sessionStreamState = chatStreamStateForSession",
            // Child/subagent views must stream the child session, not the
            // card's parent session.
            "viewedSessionId",
        ],
    );
}
