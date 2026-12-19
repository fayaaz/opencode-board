//! Regression tests for coordinator session switch leaving stale stream
//! reducer state (`static/app.js`).
//!
//! Symptom: after switching coordinator chat sessions, the new session's
//! live events (seq restarting at 1 per upstream session) are dropped as
//! `duplicate` because the single global `coordinatorStreamState` still has
//! the old session's `lastSeq` (hundreds) and `versions`; stale upstream id
//! also lets old-session events merge into the new transcript.
//!
//! Contract:
//! - Pure: `chatStreamStateForSession(state, sessionId)` returns the same
//!   state only when the session id is unchanged; otherwise a fresh state
//!   (epoch/lastSeq/maxSeq reset, versions cleared, sessionId recorded), so
//!   seq 1 of the new session applies. Switching back also resets.
//!   Pure observe ignores events whose `session_id` mismatches the state's
//!   session.
//! - Wiring: `activateCoordinatorChatSession` resets coordinator stream
//!   caches + clears provisional/live UI before the activate fetch;
//!   `loadCoordinatorChat` applies `/messages` `session_id` to
//!   `coordinatorUpstreamSessionId` (rekeying via the pure helper and
//!   clearing the transcript cache) BEFORE the transcript fetch, and clears
//!   the upstream id when the messages fetch fails;
//!   `handleSessionStreamEvent` rekeys before observing.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-session-stream-switch-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

async fn app_js() -> String {
    let app = build_app(Config::for_test(&temp_database_url()))
        .await
        .expect("build_app should succeed");
    let req = Request::builder()
        .method("GET")
        .uri("/app.js")
        .body(Body::empty())
        .expect("request should build");
    let resp = app.oneshot(req).await.expect("service should respond");
    assert_eq!(resp.status(), StatusCode::OK, "GET /app.js should be 200");
    let bytes = resp.into_body().collect().await.expect("body").to_bytes();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn function_body<'a>(js: &'a str, sig: &str) -> &'a str {
    let start = js
        .find(sig)
        .unwrap_or_else(|| panic!("app.js should contain {sig:?}"));
    let after = &js[start + sig.len()..];
    let end = ["\nasync function ", "\nfunction "]
        .iter()
        .filter_map(|n| after.find(n))
        .min();
    match end {
        Some(off) => &js[start..start + sig.len() + off],
        None => &js[start..],
    }
}

fn assert_before(body: &str, first: &str, second: &str, what: &str) {
    let f = body
        .find(first)
        .unwrap_or_else(|| panic!("{what}: should contain {first:?}; body:\n{body}"));
    let s = body
        .find(second)
        .unwrap_or_else(|| panic!("{what}: should contain {second:?}; body:\n{body}"));
    assert!(
        f < s,
        "{what}: {first:?} (at {f}) must come before {second:?} (at {s}); body:\n{body}"
    );
}

// ---------------------------------------------------------------------------
// Pure reducer: switching sessions resets seq/versions, old events ignored
// ---------------------------------------------------------------------------

const HARNESS: &str = r#"
(function () {
  function assertTrue(v, l) { if (!v) throw new Error(l + " expected truthy got " + JSON.stringify(v)); }
  function assertEq(a, e, l) { var x=JSON.stringify(a), y=JSON.stringify(e); if (x!==y) throw new Error(l+" expected "+y+" got "+x); }

  assertTrue(typeof chatStreamStateForSession === "function", "chatStreamStateForSession exists");

  // Busy old session: lastSeq in the hundreds, versions populated.
  var state = chatStreamStateInit("e1", "ses_old");
  state = chatStreamStateObserve(state, { epoch: "e1", seq: 1, session_id: "ses_old" }).state;
  state = chatStreamStateResync(state, 250);
  state.versions["m1|p1"] = "7";
  assertEq(state.lastSeq, 250, "precondition busy lastSeq");

  // Same session: state preserved.
  var same = chatStreamStateForSession(state, "ses_old");
  assertEq(same.lastSeq, 250, "same session keeps lastSeq");
  assertTrue(same.versions["m1|p1"] === "7", "same session keeps versions");

  // New session: reset epoch/lastSeq/maxSeq/versions, record session id.
  var fresh = chatStreamStateForSession(state, "ses_new");
  assertEq(fresh.sessionId, "ses_new", "new state records session id");
  assertEq(fresh.lastSeq, 0, "switch resets lastSeq");
  assertEq(fresh.maxSeq, 0, "switch resets maxSeq");
  assertEq(fresh.epoch, "", "switch resets epoch");
  assertEq(fresh.versions, {}, "switch clears versions");

  // New session seq 1..N apply (not duplicates).
  var r = chatStreamStateObserve(fresh, { epoch: "e1", seq: 1, session_id: "ses_new" });
  assertEq(r.kind, "apply", "new session seq 1 applies after switch");
  fresh = r.state;
  r = chatStreamStateObserve(fresh, { epoch: "e1", seq: 2, session_id: "ses_new" });
  assertEq(r.kind, "apply", "new session seq 2 applies");
  fresh = r.state;

  // Old session event does not mutate new state.
  var before = JSON.stringify(fresh);
  r = chatStreamStateObserve(fresh, { epoch: "e1", seq: 3, session_id: "ses_old" });
  assertEq(r.kind, "ignore", "old session event ignored for new state");
  assertEq(JSON.stringify(r.state), before, "old session event leaves state unchanged");
  assertTrue(!chatStreamMatchesSession({ session_id: "ses_old" }, "ses_new"), "matchesSession rejects old");

  // Stale versions do not suppress new session parts with same ids.
  var messages = [];
  var changed = chatStreamMergePart(messages, { message_id: "m1", part_id: "p1", version: "1", part: { id: "p1", type: "text", text: "new" } }, fresh);
  assertTrue(changed, "new session part with reused ids applies after versions cleared");
  assertEq(messages[0].content[0].text, "new", "new session part text");

  // Switching back also resets (seq restarts again).
  var back = chatStreamStateForSession(fresh, "ses_old");
  assertEq(back.lastSeq, 0, "switch back resets lastSeq");
  r = chatStreamStateObserve(back, { epoch: "e1", seq: 1, session_id: "ses_old" });
  assertEq(r.kind, "apply", "switch-back seq 1 applies");

  // Empty -> non-empty session id is a change; empty -> empty is not a crash.
  var emptyFresh = chatStreamStateForSession(chatStreamStateInit(""), "");
  assertTrue(emptyFresh && emptyFresh.lastSeq === 0, "empty to empty safe");

  if (typeof print === "function") print("SESSION_SWITCH_OK"); else console.log("SESSION_SWITCH_OK");
})();
"#;

#[test]
fn pure_reducer_resets_on_upstream_session_switch() {
    let source =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("static/app.js"))
            .expect("read app.js");
    let begin = source
        .find("// BEGIN chat-stream-pure")
        .expect("pure begin marker");
    let start = begin + "// BEGIN chat-stream-pure".len();
    let end = source[start..]
        .find("// END chat-stream-pure")
        .expect("pure end marker");
    let block = &source[start..start + end];
    let harness = format!("{block}\n{HARNESS}\n");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let path: PathBuf = std::env::temp_dir().join(format!(
        "oc_stream_switch_{}_{}.js",
        std::process::id(),
        nanos
    ));
    std::fs::write(&path, &harness).expect("write harness");
    let output = match Command::new("node").arg(&path).output() {
        Ok(o) => o,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            match Command::new("gjs").arg(&path).output() {
                Ok(o) => o,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    eprintln!("skipping: neither node nor gjs found");
                    let _ = std::fs::remove_file(&path);
                    return;
                }
                Err(e) => panic!("spawn gjs: {e}"),
            }
        }
        Err(e) => panic!("spawn node: {e}"),
    };
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let _ = std::fs::remove_file(&path);
    assert!(
        output.status.success() && stdout.contains("SESSION_SWITCH_OK"),
        "pure reducer harness failed (status {}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
}

// ---------------------------------------------------------------------------
// Wiring contracts
// ---------------------------------------------------------------------------

#[tokio::test]
async fn activate_session_resets_stream_state_before_fetch() {
    let js = app_js().await;
    let body = function_body(
        &js,
        "async function activateCoordinatorChatSession(localId)",
    );
    assert_before(
        body,
        "resetChatStreamCaches(\"coordinator\")",
        "/coordinator-chat/sessions/",
        "activateCoordinatorChatSession must reset coordinator stream caches before the activate fetch",
    );
    assert!(
        body.contains("clearCoordinatorChatProvisional") || body.contains("clearCoordinatorChatLiveHolders"),
        "activateCoordinatorChatSession must clear live holder/provisional UI from the old session; body:\n{body}"
    );
    // Reset/clear must precede loading the new session too.
    assert_before(
        body,
        "resetChatStreamCaches(\"coordinator\")",
        "loadCoordinatorChat(pid)",
        "activateCoordinatorChatSession must reset stream state before loadCoordinatorChat",
    );
}

#[tokio::test]
async fn load_coordinator_chat_applies_messages_session_before_transcript() {
    let js = app_js().await;
    let body = function_body(&js, "async function loadCoordinatorChat(projectId)");
    assert_before(
        body,
        "coordinatorUpstreamSessionId = chatSessionId",
        "/coordinator-chat/transcript",
        "loadCoordinatorChat must apply the /messages session_id to coordinatorUpstreamSessionId BEFORE the transcript fetch",
    );
    assert!(
        body.contains("chatStreamStateForSession"),
        "loadCoordinatorChat must rekey/reset stream state when upstream session changes via chatStreamStateForSession; body:\n{body}"
    );
    assert!(
        body.contains("coordinatorTranscriptMessages = []"),
        "loadCoordinatorChat must clear the cached transcript when upstream session changes; body:\n{body}"
    );
    // A failed /messages fetch must not leave the old upstream id in place:
    // the catch for the messages fetch clears it/reset state.
    let catch_at = body
        .find("Failed to load Coordinator Chat")
        .expect("messages catch present");
    let window_start = catch_at.saturating_sub(500);
    let catch_block = &body[window_start..(catch_at + 200).min(body.len())];
    assert!(
        catch_block.contains("coordinatorUpstreamSessionId = \"\"") && catch_block.contains("chatStreamState"),
        "on /messages failure loadCoordinatorChat must clear coordinatorUpstreamSessionId and stream state so old events cannot merge into the fallback; block:\n{catch_block}"
    );
}

#[tokio::test]
async fn stream_event_handler_rekeys_coordinator_state_by_session() {
    let js = app_js().await;
    let body = function_body(&js, "function handleSessionStreamEvent(data)");
    assert!(
        body.contains("chatStreamStateForSession"),
        "handleSessionStreamEvent must rekey coordinatorStreamState by upstream session before observing; body:\n{body}"
    );
    assert_before(
        body,
        "chatStreamStateForSession",
        "chatStreamStateObserve(coordinatorStreamState",
        "rekey must happen before observe for the coordinator surface",
    );
}
