//! RED: coordinator chat must surface subagent (Task/subtask) runs with a
//! "Jump into session" action that opens the subagent session in the shared
//! chat shell/modal, preserving coordinator-chat state.
//!
//! Existing coverage: `session_part_types.rs` proves task/subtask parts render a
//! child-session link (`Open child session`) and that the card-session viewer
//! has child-navigation hooks. This file pins the missing coordinator-chat
//! parity: the action label matches the card-session "Jump into session"
//! affordance, the coordinator transcript delegates child-session clicks (so the
//! link works from coordinator chat, not only the card session modal), and there
//! is a generic session-open path that does not require a card context (a
//! coordinator subagent has no board card).

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-coord-subagent-jump-{}.sqlite",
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
    assert_eq!(response.status(), StatusCode::OK, "GET {uri} should be 200");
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
        "{uri} should contain {needles:?}; missing: {missing:?} (body is {} chars)",
        body.chars().count()
    );
}

// ---------------------------------------------------------------------------
// JS harness: render a Task-tool subagent part through the shipped renderers
// ---------------------------------------------------------------------------

const HARNESS_STUB: &str = r##"
globalThis.localStorage = { getItem: () => null, setItem: () => {}, removeItem: () => {} };
function makeEl() {
  const el = { dataset: {}, children: [], className: "", _html: "", hidden: false, value: "",
    textContent: "", checked: false, disabled: false, scrollTop: 0, scrollHeight: 0, clientHeight: 0,
    options: [], selectedIndex: -1, offsetParent: null,
    style: { setProperty: () => {}, getPropertyValue: () => "", removeProperty: () => {} },
    classList: { add: () => {}, remove: () => {}, toggle: () => {}, contains: () => false } };
  Object.defineProperty(el, "innerHTML", { get() { return this._html; }, set(v) { this._html = String(v); } });
  Object.defineProperty(el, "outerHTML", { get() { return this._html; } });
  Object.defineProperty(el, "firstElementChild", { get() {
    const c = makeEl(); c._html = el._html;
    const m = el._html.match(/class="([^"]*)"/); c.className = m ? m[1] : "";
    return c;
  }});
  Object.defineProperty(el, "files", { get() { return []; }, set(_) {} });
  el.addEventListener = () => {}; el.querySelectorAll = () => []; el.querySelector = () => null;
  el.appendChild = () => {}; el.setAttribute = () => {}; el.getAttribute = () => null;
  el.hasAttribute = () => false; el.focus = () => {}; el.click = () => {}; el.remove = () => {};
  el.prepend = () => {}; el.replaceChildren = () => {}; el.insertBefore = () => {};
  el.closest = () => null; el.scrollTo = () => {};
  return el;
}
globalThis.document = {
  createElement: () => makeEl(),
  getElementById: () => makeEl(),
  querySelector: () => null,
  querySelectorAll: () => [],
  addEventListener: () => {},
  body: { classList: { add: () => {}, remove: () => {} }, appendChild: () => {} },
  activeElement: null,
};
try { globalThis.window = globalThis; } catch (e) { /* gjs module scope */ }
globalThis.fetch = async () => { throw new Error("no fetch in harness"); };
globalThis.WebSocket = function () {};
globalThis.getComputedStyle = () => ({ getPropertyValue: () => "" });
globalThis.requestAnimationFrame = (fn) => { try { fn(); } catch(e) {} return 1; };
globalThis.matchMedia = () => ({ matches: false, addEventListener: () => {}, removeEventListener: () => {} });
globalThis.ResizeObserver = function() { return { observe: () => {}, disconnect: () => {} }; };
globalThis.IntersectionObserver = function() { return { observe: () => {}, disconnect: () => {} }; };
"##;

const HARNESS_DRIVER: &str = r##"
function __show(label, html) {
  console.log("===SECTION:" + label + "===");
  console.log(html == null ? "" : String(html));
  console.log("===END:" + label + "===");
}
function __try(label, fn) {
  try { __show(label, fn()); } catch (e) { __show(label, "__ERROR__ " + (e && e.message)); }
}

// A Task tool part as OpenCode emits it for a spawned subagent: the child
// session id lives in state.metadata.sessionId (task.ts) and status reflects
// the run lifecycle.
__try("TASK_RUNNING", () => sessionToolHtml({
  type: "tool",
  id: "prt_task_run",
  sessionID: "ses_parent",
  messageID: "msg_1",
  tool: "task",
  state: {
    status: "running",
    input: { description: "Explore codebase", subagent_type: "explore" },
    metadata: { sessionId: "ses_child_subagent" },
    time: { start: 1700000000000 }
  }
}));

__try("TASK_COMPLETED", () => sessionToolHtml({
  type: "tool",
  id: "prt_task_done",
  sessionID: "ses_parent",
  messageID: "msg_2",
  tool: "task",
  state: {
    status: "completed",
    input: { description: "Explore codebase", subagent_type: "explore" },
    output: "done",
    metadata: { sessionId: "ses_child_subagent_done" },
    time: { start: 1700000000000, end: 1700000005000 }
  }
}));

__try("TASK_ERROR", () => sessionToolHtml({
  type: "tool",
  id: "prt_task_err",
  sessionID: "ses_parent",
  messageID: "msg_3",
  tool: "task",
  state: {
    status: "error",
    input: { description: "Explore codebase", subagent_type: "explore" },
    error: "subagent failed",
    metadata: { sessionId: "ses_child_subagent_err" },
    time: { start: 1700000000000, end: 1700000005000 }
  }
}));
"##;

fn run_js(script: &str) -> Option<String> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let _guard = LOCK.get_or_init(|| Mutex::new(())).lock().unwrap();
    let dir = std::env::temp_dir();
    let path = dir.join(format!("ocb-subagent-harness-{}.js", Uuid::new_v4()));
    std::fs::write(&path, script).expect("write harness script");

    let run = |program: &str| -> Result<std::process::Output, std::io::Error> {
        Command::new(program).arg(&path).output()
    };
    let result = match run("node") {
        Ok(output) => Some(output),
        Err(e) if e.kind() == ErrorKind::NotFound => match run("gjs") {
            Ok(output) => Some(output),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                eprintln!("skipping JS harness: neither `node` nor `gjs` found in PATH");
                None
            }
            Err(e) => panic!("failed to spawn `gjs` for the harness: {e}"),
        },
        Err(e) => panic!("failed to spawn `node` for the harness: {e}"),
    };
    let _ = std::fs::remove_file(&path);
    let output = result?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if !output.status.success() {
        panic!("js harness failed:\nstdout:\n{stdout}\nstderr:\n{stderr}");
    }
    Some(format!("{stdout}\n{stderr}"))
}

fn harness_output() -> Option<String> {
    let app_js = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("static/app.js");
    let script = format!("{HARNESS_STUB}\n{}\n{HARNESS_DRIVER}", read_file(&app_js));
    run_js(&script)
}

fn read_file(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

fn harness_section(output: &str, name: &str) -> Option<String> {
    let start_marker = format!("===SECTION:{name}===");
    let start = output.find(&start_marker)? + start_marker.len();
    let rest = &output[start..];
    let end = rest.find("===END:").unwrap_or(rest.len());
    Some(rest[..end].trim().to_owned())
}

fn assert_segment_contains(segment: &str, label: &str, needles: &[&str]) {
    let missing: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|n| !segment.contains(n))
        .collect();
    assert!(
        missing.is_empty(),
        "{label} missing {missing:?}\n--- segment ---\n{segment}\n---------------"
    );
}

#[test]
fn subagent_task_entries_offer_jump_into_session_action_and_show_status() {
    let Some(output) = harness_output() else {
        eprintln!("skipping: neither gjs nor node available");
        return;
    };
    let running = harness_section(&output, "TASK_RUNNING").expect("TASK_RUNNING section");
    assert_segment_contains(
        &running,
        "running subagent task",
        &[
            "data-child-session-id=\"ses_child_subagent\"",
            // Parity with card-session jump action (issue requires "Jump into session").
            "Jump into session",
            // Live status visible.
            "running",
        ],
    );

    let completed = harness_section(&output, "TASK_COMPLETED").expect("TASK_COMPLETED section");
    assert_segment_contains(
        &completed,
        "completed subagent task",
        &[
            "data-child-session-id=\"ses_child_subagent_done\"",
            "Jump into session",
            "completed",
        ],
    );

    let errored = harness_section(&output, "TASK_ERROR").expect("TASK_ERROR section");
    assert_segment_contains(
        &errored,
        "errored subagent task",
        &[
            "data-child-session-id=\"ses_child_subagent_err\"",
            "Jump into session",
            "error",
        ],
    );
}

#[tokio::test]
async fn coordinator_transcript_binds_subagent_jump_links() {
    // Coordinator chat renders the same transcript/message parts; a subagent
    // child-session link clicked inside the coordinator transcript must open the
    // session chat (same as the card session viewer). Today only
    // #session-viewer-body delegates [data-child-session-id] clicks.
    let app = test_app().await;
    let js = get_text(app, "/app.js").await;

    // The coordinator chat transcript container must also handle subagent jump
    // links (delegated click on [data-child-session-id]).
    assert_contains_all(
        &js,
        "GET /app.js (coordinator subagent jump wiring)",
        &[
            "coordinator-chat-messages",
            "data-child-session-id",
            // The coordinator transcript must not be a dead-end: its container
            // needs the same child-session click delegation as the session viewer.
            "coordinatorChatMessagesEl.addEventListener(\"click\"",
        ],
    );
}

#[tokio::test]
async fn open_subagent_session_works_without_card_context_via_shared_modal() {
    // A coordinator-spawned subagent is not a board card. Jumping into it must
    // open the shared session chat shell/modal by session id alone (no
    // currentCard requirement) and must not clobber coordinator-chat state.
    let app = test_app().await;
    let js = get_text(app, "/app.js").await;

    assert_contains_all(
        &js,
        "GET /app.js (standalone subagent session open)",
        &[
            // A generic session-id opener exists (not only card-bound openChildSession).
            "function openSessionById",
            // It opens the shared session chat modal/shell.
            "session-viewer",
            // It can fetch messages by session id without a card (standalone route).
            "/api/session/",
        ],
    );

    // Opening a subagent session must not clear coordinator chat transcript state.
    // (The function should not reset coordinatorChatState / coordinator messages.)
    // Presence of a dedicated opener is the contract; absence of coordinator-state
    // reset is validated by the fact it targets the session viewer only.
    let opener_start = js
        .find("function openSessionById")
        .expect("openSessionById function should exist");
    let opener_window = &js[opener_start..js.len().min(opener_start + 1200)];
    assert!(
        !opener_window.contains("coordinatorChatState.signatures = new Map()")
            && !opener_window.contains("resetCoordinatorChat"),
        "openSessionById must not reset coordinator chat state; window:\n{opener_window}"
    );
}
