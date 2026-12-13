//! Regression tests for coordinator-chat cross-project pollution on
//! project switch (composer / draft / load / send races in `static/app.js`).
//!
//! Symptom: text typed (or a transcript send queued) for one project
//! could be rendered in — or actually sent to — another project's
//! coordinator chat after switching projects in the UI.
//!
//! Contract under test (all in `static/app.js`):
//! - Switching project (including the All-projects view) *immediately*
//!   stashes the composer draft + attachments under the OLD
//!   project+session and clears composer, attachments and transcript,
//!   before `currentProjectId` is reassigned. `beginCoordinatorChatProjectSwitch`
//!   performs the stash + clear and bumps `coordinatorChatGeneration`;
//!   `selectProject` and `selectAllProjects` both call it first.
//! - `loadCoordinatorChat` captures a generation at entry and re-checks
//!   `coordinatorChatIsCurrent(pid, generation)` after *every* await
//!   (messages, transcript, settings): a late response for project A
//!   never renders into, or populates globals
//!   (`coordinatorChatSessions` / `activeCoordinatorSessionId` / session
//!   select) for, project B. `loadCoordinatorChatSettings` applies the
//!   same guard after its awaits.
//! - Queued and in-flight sends capture
//!   `{projectId, coordinatorSessionId}` at submit time
//!   (`captureCoordinatorChatTarget`, threaded through
//!   `queueChatMessage` / `sendCoordinatorChatMessage`) and post to the
//!   captured project — never to whatever `currentProjectId` happens to
//!   be at flush/completion time. A failed send only restores its text
//!   into the composer when that project is still selected.
//! - `coordinatorDraftKey(projectId, coordinatorSessionId)` never mixes
//!   a new project id with the previous project's active session id.
//!
//! Following the `chat_parity_*` pattern, these are static-contract
//! tests (the repo has no DOM harness); `tests/js_syntax.rs` guards
//! parseability after the `app.js` edits.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-chat-project-switch-{}.sqlite",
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
    let response = app
        .oneshot(request)
        .await
        .expect("service should respond");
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

/// Extract a top-level function body (from its signature up to the next
/// top-level `function` / `async function` declaration).
fn function_body<'a>(js: &'a str, sig: &str) -> &'a str {
    let start = js
        .find(sig)
        .unwrap_or_else(|| panic!("app.js should contain {sig:?}"));
    let after = &js[start + sig.len()..];
    let end = ["\nasync function ", "\nfunction "]
        .iter()
        .filter_map(|needle| after.find(needle))
        .min();
    match end {
        Some(off) => &js[start..start + sig.len() + off],
        None => &js[start..],
    }
}

fn assert_before(body: &str, first: &str, second: &str, what: &str) {
    let first_at = body
        .find(first)
        .unwrap_or_else(|| panic!("{what}: body should contain {first:?}; body:\n{body}"));
    let second_at = body
        .find(second)
        .unwrap_or_else(|| panic!("{what}: body should contain {second:?}; body:\n{body}"));
    assert!(
        first_at < second_at,
        "{what}: {first:?} (at {first_at}) must come before {second:?} (at {second_at}); body:\n{body}"
    );
}

// ---------------------------------------------------------------------------
// 1. Switching project stashes + clears before reassigning the project
// ---------------------------------------------------------------------------

#[tokio::test]
async fn project_switch_stashes_draft_and_clears_before_reassigning() {
    let js = app_js().await;

    let select = function_body(&js, "async function selectProject(projectId)");
    assert_before(
        select,
        "beginCoordinatorChatProjectSwitch()",
        "currentProjectId = projectId",
        "selectProject must stash/clear the old project's composer BEFORE \
         reassigning currentProjectId (otherwise the draft is saved under \
         the new project / a stale session id)",
    );

    let all = function_body(&js, "async function selectAllProjects()");
    assert_before(
        all,
        "beginCoordinatorChatProjectSwitch()",
        "isAllProjectsView = true",
        "selectAllProjects must stash/clear the old project's composer \
         BEFORE entering the All-projects view",
    );

    // The shared switch helper: invalidates in-flight loads, stashes the
    // draft under the old project+session, and clears composer,
    // attachments and transcript.
    let begin = function_body(&js, "function beginCoordinatorChatProjectSwitch()");
    for needle in [
        "coordinatorChatGeneration",
        "stashCoordinatorDraftAndClearComposer()",
        "pendingChatAttachments = []",
        "activeCoordinatorSessionId = null",
        "coordinatorChatSessions = []",
    ] {
        assert!(
            begin.contains(needle),
            "beginCoordinatorChatProjectSwitch should contain {needle:?}; body:\n{begin}"
        );
    }
    assert!(
        begin.contains("coordinator-chat-messages") && begin.contains("innerHTML"),
        "beginCoordinatorChatProjectSwitch should clear the old transcript \
         ($(\"coordinator-chat-messages\") innerHTML); body:\n{begin}"
    );
    assert!(
        begin.contains("coordinator-chat-input"),
        "beginCoordinatorChatProjectSwitch should clear the composer input; body:\n{begin}"
    );
}

// ---------------------------------------------------------------------------
// 2. loadCoordinatorChat drops stale results after every await
// ---------------------------------------------------------------------------

#[tokio::test]
async fn load_coordinator_chat_drops_stale_results_after_every_await() {
    let js = app_js().await;

    let load = function_body(&js, "async function loadCoordinatorChat(projectId)");
    assert!(
        load.contains("++coordinatorChatGeneration"),
        "loadCoordinatorChat should capture a fresh generation at entry; body:\n{load}"
    );
    assert!(
        load.contains("coordinatorChatIsCurrent(pid, generation)"),
        "loadCoordinatorChat should re-check pid+generation via \
         coordinatorChatIsCurrent(pid, generation) after its awaits; body:\n{load}"
    );
    // Guarded at minimum: after messages, after transcript, before
    // settings/restore. Count the `if (!isCurrent()) return;` early-outs.
    let guards = load.matches("if (!isCurrent()) return;").count();
    assert!(
        guards >= 3,
        "loadCoordinatorChat should drop stale results after every await \
         (messages, transcript, settings) — expected >= 3 early-out guards, \
         found {guards}; body:\n{load}"
    );
    // Globals/session select may only be populated under the guard: the
    // assignments must appear after the first guard.
    assert_before(
        load,
        "if (!isCurrent()) return;",
        "activeCoordinatorSessionId =",
        "loadCoordinatorChat must not populate activeCoordinatorSessionId \
         from a stale messages response",
    );
    assert_before(
        load,
        "if (!isCurrent()) return;",
        "coordinatorChatSessions =",
        "loadCoordinatorChat must not populate coordinatorChatSessions \
         from a stale messages response",
    );

    // Settings loading gets the same pid+generation guard after its awaits.
    let settings = function_body(&js, "async function loadCoordinatorChatSettings(");
    let settings_guards = settings.matches("coordinatorChatIsCurrent(pid, generation)").count();
    assert!(
        settings_guards >= 2,
        "loadCoordinatorChatSettings should re-check currency after the \
         settings fetch and after loadProvidersAndModels — expected >= 2 \
         guards, found {settings_guards}; body:\n{settings}"
    );
}

// ---------------------------------------------------------------------------
// 3. Queued / in-flight sends capture their target at submit time
// ---------------------------------------------------------------------------

#[tokio::test]
async fn queued_and_inflight_sends_capture_target_at_submit() {
    let js = app_js().await;

    let queue = function_body(&js, "function queueChatMessage(");
    assert!(
        queue.contains("captureCoordinatorChatTarget()"),
        "queueChatMessage should capture the target at submit time; body:\n{queue}"
    );
    for needle in ["projectId", "coordinatorSessionId"] {
        assert!(
            queue.contains(needle),
            "queued messages should store {needle:?} captured at submit time; body:\n{queue}"
        );
    }

    let send = function_body(&js, "async function sendCoordinatorChatMessage(");
    assert!(
        send.contains("captureCoordinatorChatTarget()"),
        "sendCoordinatorChatMessage should capture the target at submit time; body:\n{send}"
    );
    assert!(
        send.contains("captured.projectId") && send.contains("captured.coordinatorSessionId"),
        "sendCoordinatorChatMessage should post to (and clear the draft of) \
         the CAPTURED target, not currentProjectId; body:\n{send}"
    );
    assert!(
        !send.contains("/api/projects/${currentProjectId}/coordinator-chat"),
        "sendCoordinatorChatMessage must never post to whatever \
         currentProjectId is current at send/flush time; body:\n{send}"
    );
    assert!(
        send.contains("sendCoordinatorChatMessage(next.message, next.files, next)"),
        "the queue flush should pass the captured target (`next`) through; body:\n{send}"
    );

    // A failed send must not resurrect project A's text into project B's
    // composer: the restore in submitCoordinatorChatForm is guarded by
    // the captured target still being the selected project.
    let submit = function_body(&js, "async function submitCoordinatorChatForm()");
    assert!(
        submit.contains("captureCoordinatorChatTarget()"),
        "submitCoordinatorChatForm should capture the target up front; body:\n{submit}"
    );
    let fail_at = submit
        .find("if (!ok &&")
        .unwrap_or_else(|| panic!("submitCoordinatorChatForm should handle !ok; body:\n{submit}"));
    let fail_block = &submit[fail_at..];
    let fail_block = &fail_block[..fail_block.len().min(600)];
    assert!(
        fail_block.contains("target.projectId") && fail_block.contains("currentProjectId"),
        "failed-send restore should only happen when the captured project \
         is still selected; block:\n{fail_block}"
    );
}

// ---------------------------------------------------------------------------
// 4. Draft keys never mix a new project with the old session
// ---------------------------------------------------------------------------

#[tokio::test]
async fn coordinator_draft_key_never_mixes_project_and_stale_session() {
    let js = app_js().await;

    let key_fn = function_body(&js, "function coordinatorDraftKey(");
    assert!(
        key_fn.starts_with("function coordinatorDraftKey(projectId, coordinatorSessionId)"),
        "coordinatorDraftKey should take an explicit coordinatorSessionId; body:\n{key_fn}"
    );
    assert!(
        key_fn.contains("coordinatorSessionId !== undefined"),
        "an explicitly captured session id should win over the live global; body:\n{key_fn}"
    );
    assert!(
        key_fn.contains("String(id) === String(currentProjectId"),
        "the live activeCoordinatorSessionId fallback should only apply to \
         the currently selected project, never mixed with another \
         project's id; body:\n{key_fn}"
    );
}

// ---------------------------------------------------------------------------
// 5. Abandoning a pending turn on project switch must not strand the new
//    project's coordinator surface (in-flight stuck true)
// ---------------------------------------------------------------------------

/// RED: when a coordinator chat turn is pending (POST returned 202,
/// `coordinatorChatPendingTurn` is true and `coordinatorChatSendInFlight` was
/// deliberately kept true by the send finally), switching projects must abandon
/// that old-surface busy state completely. `beginCoordinatorChatProjectSwitch`
/// already clears `coordinatorChatPendingTurn` but currently forgets to clear
/// `coordinatorChatSendInFlight`, so the new project's surface is stuck: the
/// send button shows "Queue", messages queue but never flush, session
/// switch/new-session are refused, and the interrupt button is hidden (recovery
/// only by reload). Worse, switching back makes the finalized chat_message
/// handler ignore the completion because it sees inFlight && !pendingTurn.
///
/// The clear MUST be gated on the pending turn: a normal in-flight POST
/// (pendingTurn false, the fetch is still awaiting) owns inFlight and its
/// finally will settle it; clearing inFlight unconditionally would let a new
/// project's send race the old POST and let the old finally clobber the new
/// send's inFlight/queue state.
#[tokio::test]
async fn project_switch_clears_inflight_when_abandoning_pending_turn() {
    let js = app_js().await;
    let begin = function_body(&js, "function beginCoordinatorChatProjectSwitch()");

    // Sanity: this function is the one that already owns the pending-turn
    // abandonment (it clears the pending flag and hides interrupt/status).
    assert!(
        begin.contains("coordinatorChatPendingTurn"),
        "beginCoordinatorChatProjectSwitch should reference coordinatorChatPendingTurn; body:\n{begin}"
    );

    // RED (current bug): abandoning a pending turn must also clear the busy
    // in-flight flag so the new project's composer/session controls are usable.
    assert!(
        begin.contains("coordinatorChatSendInFlight = false"),
        "beginCoordinatorChatProjectSwitch must clear coordinatorChatSendInFlight \
         when abandoning a pending turn, otherwise the new project surface is stuck \
         (send shows 'Queue', messages never flush, session switch/new-session \
         refused, interrupt hidden). Function body:\n{begin}"
    );

    // The inFlight clear must be conditional on a pending turn being abandoned.
    // Unconditionally clearing inFlight would break a normal (non-pending)
    // in-flight POST: its finally still needs to own/settle inFlight and flush
    // the captured-target queue, and clearing early would let a new project's
    // send run concurrently and be clobbered by the old finally.
    let guarded_on_pending = begin.contains("if (coordinatorChatPendingTurn)")
        || begin.contains("if(coordinatorChatPendingTurn)")
        || begin.contains("if (abandoningPendingTurn)")
        || begin.contains("if(abandoningPendingTurn)")
        || begin.contains("if (wasPendingTurn)")
        || begin.contains("if(wasPendingTurn)")
        || begin.contains("if (wasPending)")
        || begin.contains("if(wasPending");
    assert!(
        guarded_on_pending,
        "beginCoordinatorChatProjectSwitch must gate coordinatorChatSendInFlight = false \
         on the pending turn (only clear when abandoning a pending turn). \
         A normal in-flight POST's finally owns inFlight; unconditional clearing would \
         race a concurrent new-project send and let the old finally clobber it. \
         Function body:\n{begin}"
    );
}
