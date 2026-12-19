//! Fixture-driven regression tests for card/child/standalone session live
//! streaming parity (OPENCO-110).
//!
//! Bug under test:
//! - `handleSessionStreamEvent` matched card-session events only against
//!   `currentCard.session_id`, so a viewed child session (or a standalone
//!   subagent session opened via `openSessionById`) never received live
//!   per-part text/reasoning/tool updates.
//! - `loadSessionMessages` never rekeyed/reset `sessionStreamState` and the
//!   transcript cache when switching cards or sessions, so the new session's
//!   seq starting at 1 was dropped as a `duplicate` of the old session's seq.
//!
//! Harness:
//! - `tests/fixtures/opencode_v2_event_stream.json` raw OpenCode v2 SSE
//!   envelopes are served by a fake OpenCode `/api/event`, relayed through a
//!   real board server to `/api/ws` `session_event`s, then replayed through
//!   the shipped `static/app.js` functions under node/gjs.
//! - A static wiring guard also pins the rekey/reset before observe/fetch.

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use futures_util::StreamExt;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::convert::Infallible;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::protocol::Message;
use tower::ServiceExt;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
// base64("opencode:testpw") == "b3BlbmNvZGU6dGVzdHB3"
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";
const EVENT_FIXTURE: &str = "tests/fixtures/opencode_v2_event_stream.json";

fn repo_file(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{} should be readable: {e}", path.display()))
}

fn fixture_json() -> Value {
    let raw = repo_file(EVENT_FIXTURE);
    serde_json::from_str(&raw)
        .unwrap_or_else(|e| panic!("{EVENT_FIXTURE} should be valid JSON: {e}"))
}

fn app_js_stripped() -> String {
    repo_file("static/app.js")
        .replace("\nmountChatShells();\n", "\n")
        .replace("\nwireEvents();\n", "\n")
        .replace("\nboot();\n", "\n")
}

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-chat-parity-session-stream-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

// ---------------------------------------------------------------------------
// Fake OpenCode streaming the shared fixture frames over SSE
// ---------------------------------------------------------------------------

struct FakeStreamState {
    frames: Vec<Value>,
    ws_ready: tokio::sync::watch::Sender<bool>,
}

async fn fake_event_stream(
    State(state): State<Arc<FakeStreamState>>,
    headers: HeaderMap,
) -> Response {
    let got = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if got != EXPECTED_AUTH {
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"error":"unauthorized"}"#))
            .expect("401 response should build");
    }
    let frames = state.frames.clone();
    let ready = state.ws_ready.subscribe();
    let stream = futures_util::stream::unfold((0usize, ready), move |(n, mut ready)| {
        let frames = frames.clone();
        async move {
            if n >= frames.len() {
                std::future::pending::<()>().await;
                unreachable!("SSE stream stays open after fixture frames");
            }
            if n == 0 {
                while !*ready.borrow() {
                    if ready.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
            }
            tokio::time::sleep(if n == 0 {
                Duration::from_millis(300)
            } else {
                Duration::from_millis(20)
            })
            .await;
            let line = format!("data: {}\n\n", frames[n]);
            Some((Ok::<Bytes, Infallible>(Bytes::from(line)), (n + 1, ready)))
        }
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(stream))
        .expect("SSE response should build")
}

async fn collect_fixture_events(fixture: &Value) -> Vec<Value> {
    let frames = fixture["frames"]
        .as_array()
        .expect("event fixture frames")
        .clone();
    let frame_count = frames.len();
    let (ws_ready, _rx) = tokio::sync::watch::channel(false);
    let fake_state = Arc::new(FakeStreamState { frames, ws_ready });
    let fake_app = Router::new()
        .route("/api/event", get(fake_event_stream))
        .with_state(fake_state.clone());
    let fake_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fake opencode should bind");
    let fake_addr = fake_listener.local_addr().expect("fake addr");
    tokio::spawn(async move {
        let _ = axum::serve(fake_listener, fake_app).await;
    });

    let mut config = Config::for_test(&temp_database_url());
    config.coordinator_enabled = false;
    config.opencode_url = format!("http://127.0.0.1:{}", fake_addr.port());
    config.opencode_password = Some("testpw".to_owned());
    let app = build_app(config).await.expect("build_app should succeed");
    let board_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("board should bind");
    let board_addr = board_listener.local_addr().expect("board addr");
    tokio::spawn(async move {
        let _ = axum::serve(board_listener, app).await;
    });

    let base_url = format!("http://127.0.0.1:{}", board_addr.port());
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{base_url}/api/auth/bootstrap"))
        .json(&json!({ "email": EMAIL, "name": NAME, "password": PASSWORD }))
        .send()
        .await
        .expect("bootstrap request should be sent");
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "bootstrap should succeed"
    );
    let set_cookie = response
        .headers()
        .get("set-cookie")
        .and_then(|value| value.to_str().ok())
        .expect("bootstrap should set a session cookie")
        .to_owned();
    let cookie = set_cookie
        .split(';')
        .find(|part| part.trim().starts_with("session="))
        .expect("session cookie pair")
        .trim()
        .to_owned();

    let ws_url = format!("ws://127.0.0.1:{}/api/ws", board_addr.port());
    let host = format!("127.0.0.1:{}", board_addr.port());
    let request = tokio_tungstenite::tungstenite::http::Request::builder()
        .uri(&ws_url)
        .header("Host", host)
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("Cookie", cookie)
        .body(())
        .expect("WS handshake request should build");
    let (mut ws, _response) = connect_async(request).await.expect("WS connect");
    let _ = fake_state.ws_ready.send(true);

    // One duplicate full text snapshot is suppressed by the relay; the
    // remaining normalized events are 22 for ses_parity + 2 for the other.
    let expected_events = frame_count - 1;
    let mut events: Vec<Value> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while events.len() < expected_events && Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remaining, ws.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                if let Ok(value) = serde_json::from_str::<Value>(&text) {
                    if value["type"] == "session_event" {
                        events.push(value);
                    }
                }
            }
            Ok(Some(Ok(_))) => continue,
            Ok(Some(Err(e))) => panic!("WS error while collecting fixture events: {e}"),
            Ok(None) => break,
            Err(_) => break,
        }
    }
    assert_eq!(
        events.len(),
        expected_events,
        "expected {expected_events} normalized fixture events, got {}: {events:#?}",
        events.len()
    );
    events
}

// ---------------------------------------------------------------------------
// JS harness: replay the real normalized fixture events through app.js
// ---------------------------------------------------------------------------

const HARNESS_STUB: &str = r##"
globalThis.localStorage = { getItem: () => null, setItem: () => {}, removeItem: () => {} };
function makeEl(id) {
  const el = {
    id: id || "",
    dataset: {},
    children: [],
    className: "",
    _html: "",
    hidden: false,
    value: "",
    textContent: "",
    style: {},
    scrollTop: 0,
    scrollHeight: 0,
    clientHeight: 0,
    offsetParent: null,
    options: [],
    selectedIndex: -1,
    checked: false,
    disabled: false,
    classList: {
      _s: new Set(),
      add: function (...a) { a.forEach((x) => this._s.add(x)); },
      remove: function (...a) { a.forEach((x) => this._s.delete(x)); },
      toggle: function (x, force) {
        if (force === undefined) {
          if (this._s.has(x)) this._s.delete(x); else this._s.add(x);
        } else if (force) this._s.add(x); else this._s.delete(x);
      },
      contains: function (x) { return this._s.has(x); },
    },
  };
  Object.defineProperty(el, "innerHTML", {
    get() { return this._html; },
    set(v) { this._html = String(v); if (this._html === "") this.children = []; },
  });
  Object.defineProperty(el, "outerHTML", { get() { return this._html; } });
  el.appendChild = function (c) { this.children.push(c); return c; };
  el.prepend = function (c) { this.children.unshift(c); return c; };
  el.removeChild = function (c) { this.children = this.children.filter((x) => x !== c); return c; };
  el.insertBefore = function (c) { this.children.push(c); return c; };
  el.replaceChildren = function () { this.children = []; };
  el.querySelectorAll = function () { return []; };
  el.querySelector = function () { return null; };
  el.addEventListener = function () {};
  el.setAttribute = function () {};
  el.getAttribute = function () { return null; };
  el.hasAttribute = function () { return false; };
  el.focus = function () {};
  el.blur = function () {};
  el.click = function () {};
  el.remove = function () {};
  el.closest = function () { return null; };
  el.scrollTo = function () {};
  return el;
}
const __elements = new Map();
function __getEl(id) {
  if (!__elements.has(id)) __elements.set(id, makeEl(id));
  return __elements.get(id);
}
globalThis.document = {
  getElementById: (id) => __getEl(id),
  createElement: (tag) => makeEl(tag),
  querySelector: () => null,
  querySelectorAll: () => [],
  addEventListener: () => {},
  body: { classList: { add() {}, remove() {} }, appendChild() {} },
  activeElement: null,
};
globalThis.window = globalThis;
globalThis.WebSocket = function () { this.readyState = 0; this.close = () => {}; };
globalThis.fetch = async () => { throw new Error("unexpected real fetch in harness"); };
globalThis.setTimeout = () => 1;
globalThis.clearTimeout = () => {};
globalThis.setInterval = () => 1;
globalThis.clearInterval = () => {};
globalThis.requestAnimationFrame = (fn) => { if (typeof fn === "function") fn(); return 1; };
globalThis.cancelAnimationFrame = () => {};
globalThis.getComputedStyle = () => ({ getPropertyValue: () => "" });
globalThis.matchMedia = () => ({ matches: false, addEventListener: () => {}, removeEventListener: () => {} });
globalThis.ResizeObserver = function () { return { observe: () => {}, disconnect: () => {} }; };
globalThis.IntersectionObserver = function () { return { observe: () => {}, disconnect: () => {} }; };
globalThis.marked = undefined;
"##;

const HARNESS_DRIVER: &str = r##"
(function () {
  function assert(cond, label) {
    if (!cond) throw new Error(label);
  }
  function assertEq(actual, expected, label) {
    var a = JSON.stringify(actual), e = JSON.stringify(expected);
    if (a !== e) throw new Error(label + " expected " + e + " got " + a);
  }
  function partById(msg, id) {
    if (!msg || !Array.isArray(msg.content)) return null;
    for (var i = 0; i < msg.content.length; i += 1) {
      if (String(msg.content[i].id) === id) return msg.content[i];
    }
    return null;
  }
  function assistantMessage() {
    for (var i = 0; i < sessionTranscriptMessages.length; i += 1) {
      var m = sessionTranscriptMessages[i];
      if (m && String(m.id) === "msg_a_final") return m;
    }
    return null;
  }
  function feed(events) {
    for (var i = 0; i < events.length; i += 1) {
      handleSessionStreamEvent(events[i]);
    }
  }

  // Override only DOM-heavy sinks; the real reducer, merge, matching and
  // loadSessionMessages/rekey wiring run unchanged.
  var renderCalls = [];
  renderSessionTranscript = function (messages, container, card) {
    renderCalls.push({
      messages: JSON.parse(JSON.stringify(Array.isArray(messages) ? messages : [])),
      sessionId: card && (card.session_id || card.sessionId || ""),
    });
  };
  globalThis.renderSessionTranscript = renderSessionTranscript;
  loadSessionGates = async function () { return { sessionPermissions: [], sessionQuestions: [] }; };
  globalThis.loadSessionGates = loadSessionGates;
  updateSessionChatStatus = function () {};
  globalThis.updateSessionChatStatus = updateSessionChatStatus;
  scheduleSessionGatesRefresh = function () {};
  globalThis.scheduleSessionGatesRefresh = scheduleSessionGatesRefresh;
  handleCoordinatorInboxEvent = function () {};
  globalThis.handleCoordinatorInboxEvent = handleCoordinatorInboxEvent;
  updateChatActivity = function () {};
  globalThis.updateChatActivity = updateChatActivity;
  updateSessionComposerState = function () {};
  globalThis.updateSessionComposerState = updateSessionComposerState;
  setMessage = function () {};
  globalThis.setMessage = setMessage;
  populateCoordinatorChatSessionSelect = function () {};
  globalThis.populateCoordinatorChatSessionSelect = populateCoordinatorChatSessionSelect;
  setCoordinatorChatStatus = function () {};
  globalThis.setCoordinatorChatStatus = setCoordinatorChatStatus;
  loadPermissions = function () {};
  globalThis.loadPermissions = loadPermissions;
  loadQuestions = function () {};
  globalThis.loadQuestions = loadQuestions;

  var fetchHandler = async function () { return []; };
  fetchJson = async function (url, options) {
    return fetchHandler(String(url), options);
  };
  globalThis.fetchJson = fetchJson;

  var viewer = document.getElementById("session-viewer");
  var header = document.getElementById("session-viewer-session-id");
  viewer.hidden = false;

  try {
    // --- 1. Child session view: currentCard is the parent, the viewed
    // session is the child id (here ses_parity).
    currentCard = { id: "card_parent", session_id: "ses_parent", agent_slug: "build" };
    viewedSessionId = SES_PARITY;
    viewedSessionCardId = "card_parent";
    lastSessionCardId = "card_parent";
    header.textContent = SES_PARITY;
    sessionStreamState = chatStreamStateInit("");
    sessionTranscriptMessages = [];
    renderCalls = [];

    feed(PARITY_EVENTS);
    var msg = assistantMessage();
    assert(msg, "child view should receive live assistant message from fixture stream");
    var reasoning = partById(msg, "reasoning-0");
    assert(reasoning && reasoning.text === "think more", "child live reasoning delta/ended should accumulate");
    var text = partById(msg, "text-0");
    assert(text && text.text === "Hello", "child live text delta/ended should settle at Hello");
    var tool = partById(msg, "tool_v2");
    assert(tool && tool.state && tool.state.status === "completed" && tool.state.output === "ok",
      "child live tool lifecycle should merge completed tool output");
    assert(renderCalls.length > 0, "child live updates should render the transcript");
    assertEq(sessionStreamState.lastSeq, PARITY_EVENTS.length,
      "full fixture stream should be sequenced through the child view (including inbox seq)");

    // Another session's events must be ignored while viewing the child.
    var beforeMessages = JSON.stringify(sessionTranscriptMessages);
    var beforeState = JSON.stringify(sessionStreamState);
    feed(OTHER_EVENTS);
    assertEq(JSON.stringify(sessionTranscriptMessages), beforeMessages,
      "other session event must not merge into child view transcript");
    assertEq(JSON.stringify(sessionStreamState), beforeState,
      "other session event must not mutate child view stream state");

    // --- 2. Standalone session opened by id (coordinator subagent):
    // openSessionById resets/rekeys caches and live events match it.
    currentCard = null;
    viewedSessionId = null;
    viewedSessionCardId = null;
    lastSessionCardId = null;
    header.textContent = "";
    fetchHandler = async function (url) {
      assert(url === "/api/session/" + SES_PARITY + "/messages", "standalone fetch url: " + url);
      return [];
    };
    return (async function () {
      await openSessionById(SES_PARITY);
      assert(header.textContent === SES_PARITY, "standalone header shows viewed session id");
      assert(sessionStreamState.sessionId === SES_PARITY, "standalone state rekeyed to viewed session");
      feed(PARITY_EVENTS);
      var standaloneMsg = assistantMessage();
      assert(standaloneMsg, "standalone view should receive live assistant message from fixture stream");
      var standaloneText = partById(standaloneMsg, "text-0");
      assert(standaloneText && standaloneText.text === "Hello",
        "standalone live text should apply for the viewed session id");
      assertEq(sessionStreamState.lastSeq, PARITY_EVENTS.length,
        "full fixture stream should be sequenced through the standalone view");

      // --- 3. Card switch resets seq/state + transcript cache so seq 1 of
      // the new session applies instead of being dropped as duplicate.
      currentCard = { id: "card_a", session_id: SES_PARITY };
      viewedSessionId = null;
      viewedSessionCardId = null;
      lastSessionCardId = null;
      header.textContent = "";
      sessionStreamState = chatStreamStateInit("");
      sessionTranscriptMessages = [];
      fetchHandler = async function () { return []; };
      await loadSessionMessages("card_a");
      feed(PARITY_EVENTS.slice(0, 4));
      assert(sessionStreamState.lastSeq >= 4, "precondition: old session seq advanced");

      currentCard = { id: "card_b", session_id: SES_OTHER };
      fetchHandler = async function (url) {
        assert(url === "/api/cards/card_b/messages", "card B fetch url: " + url);
        return [];
      };
      await loadSessionMessages("card_b");
      assertEq(sessionStreamState.sessionId, SES_OTHER, "card switch rekeys stream state");
      assertEq(sessionStreamState.lastSeq, 0, "card switch resets lastSeq");
      assertEq(sessionStreamState.maxSeq, 0, "card switch resets maxSeq");
      assertEq(sessionStreamState.versions, {}, "card switch clears part versions");
      assertEq(sessionTranscriptMessages, [], "card switch clears transcript cache");
      feed(OTHER_EVENTS);
      assert(sessionStreamState.lastSeq === 2,
        "new card session seq 1..2 should apply after switch, got lastSeq " + sessionStreamState.lastSeq);
      var otherMsg = null;
      for (var oi = 0; oi < sessionTranscriptMessages.length; oi += 1) {
        if (sessionTranscriptMessages[oi] && String(sessionTranscriptMessages[oi].id) === "msg_other") {
          otherMsg = sessionTranscriptMessages[oi];
        }
      }
      assert(otherMsg && partById(otherMsg, "text-0") && partById(otherMsg, "text-0").text === "other",
        "new card session live text should merge at seq 1 after switch");

      // --- 4. Child session switch within one card also resets seq/state.
      currentCard = { id: "card_c", session_id: SES_PARITY };
      viewedSessionId = null;
      viewedSessionCardId = null;
      lastSessionCardId = null;
      header.textContent = "";
      sessionStreamState = chatStreamStateInit("");
      sessionTranscriptMessages = [];
      fetchHandler = async function () { return []; };
      await loadSessionMessages("card_c");
      feed(PARITY_EVENTS.slice(0, 4));
      assert(sessionStreamState.lastSeq >= 4, "precondition: parent session seq advanced");

      fetchHandler = async function (url) {
        assert(url === "/api/cards/card_c/sessions/" + SES_OTHER + "/messages",
          "child session fetch url: " + url);
        return [];
      };
      await openChildSession(SES_OTHER);
      assertEq(sessionStreamState.sessionId, SES_OTHER, "child switch rekeys stream state");
      assertEq(sessionStreamState.lastSeq, 0, "child switch resets lastSeq");
      assertEq(sessionTranscriptMessages, [], "child switch clears transcript cache");
      feed(OTHER_EVENTS);
      assert(sessionStreamState.lastSeq === 2,
        "child session seq 1..2 should apply after switch, got lastSeq " + sessionStreamState.lastSeq);
      var childMsg = null;
      for (var ci = 0; ci < sessionTranscriptMessages.length; ci += 1) {
        if (sessionTranscriptMessages[ci] && String(sessionTranscriptMessages[ci].id) === "msg_other") {
          childMsg = sessionTranscriptMessages[ci];
        }
      }
      assert(childMsg && partById(childMsg, "text-0") && partById(childMsg, "text-0").text === "other",
        "child session live text should merge at seq 1 after switch");

      if (typeof print === "function") print("SESSION_STREAM_PARITY_OK");
      else console.log("SESSION_STREAM_PARITY_OK");
    })();
  } catch (e) {
    console.log("SESSION_STREAM_PARITY_FAILED: " + ((e && e.stack) || e));
    throw e;
  }
})();
"##;

fn run_js_script(prefix: &str, script: &str, expected_marker: &str) -> bool {
    let path: PathBuf = std::env::temp_dir().join(format!("{prefix}-{}.js", Uuid::new_v4()));
    std::fs::write(&path, script).expect("harness script should be writable");
    for runtime in ["node", "gjs"] {
        match Command::new(runtime).arg(&path).output() {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
                let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
                let _ = std::fs::remove_file(&path);
                assert!(
                    output.status.success() && stdout.contains(expected_marker),
                    "JS harness ({runtime}) failed (status: {}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
                    output.status
                );
                return true;
            }
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => panic!("failed to spawn `{runtime}`: {e}"),
        }
    }
    let _ = std::fs::remove_file(&path);
    eprintln!("skipping JS harness: neither node nor gjs found in PATH");
    false
}

#[tokio::test]
async fn fixture_event_stream_drives_child_and_standalone_views_and_seq_reset() {
    let fixture = fixture_json();
    let session_id = fixture["session_id"]
        .as_str()
        .expect("fixture session_id")
        .to_owned();
    let other_session_id = fixture["other_session_id"]
        .as_str()
        .expect("fixture other_session_id")
        .to_owned();
    let events = collect_fixture_events(&fixture).await;
    let parity: Vec<&Value> = events
        .iter()
        .filter(|event| event["session_id"] == session_id.as_str())
        .collect();
    let other: Vec<&Value> = events
        .iter()
        .filter(|event| event["session_id"] == other_session_id.as_str())
        .collect();
    assert_eq!(parity.len(), 22, "fixture parity events");
    assert_eq!(other.len(), 2, "fixture other-session events");
    let parity_seqs: Vec<u64> = parity
        .iter()
        .map(|event| event["seq"].as_u64().expect("parity seq"))
        .collect();
    assert_eq!(
        parity_seqs,
        (1..=22).collect::<Vec<u64>>(),
        "fixture parity events are sequential per session"
    );
    let other_seqs: Vec<u64> = other
        .iter()
        .map(|event| event["seq"].as_u64().expect("other seq"))
        .collect();
    assert_eq!(other_seqs, vec![1, 2], "other session seq restarts at 1");

    let parity_json = serde_json::to_string(&parity).expect("parity events serialize");
    let other_json = serde_json::to_string(&other).expect("other events serialize");
    let script = format!(
        "{HARNESS_STUB}\n{}\nconst SES_PARITY = {};\nconst SES_OTHER = {};\nconst PARITY_EVENTS = {parity_json};\nconst OTHER_EVENTS = {other_json};\n{HARNESS_DRIVER}\n",
        app_js_stripped(),
        serde_json::to_string(&session_id).expect("session id json"),
        serde_json::to_string(&other_session_id).expect("other session id json"),
    );
    if !run_js_script(
        "opencode-board-chat-parity-session-stream",
        &script,
        "SESSION_STREAM_PARITY_OK",
    ) {
        eprintln!("skipping fixture-driven session stream harness: no JS runtime found");
    }
}

// ---------------------------------------------------------------------------
// Static wiring guard: rekey before observe, reset before fetch
// ---------------------------------------------------------------------------

fn function_region<'a>(src: &'a str, name: &str) -> &'a str {
    let plain = format!("function {name}(");
    let async_needle = format!("async function {name}(");
    let (needle, start) = src
        .find(&async_needle)
        .map(|at| (async_needle.as_str(), at))
        .or_else(|| src.find(&plain).map(|at| (plain.as_str(), at)))
        .unwrap_or_else(|| panic!("app.js should define `{name}`"));
    let rest = &src[start + needle.len()..];
    let mut end = rest.len();
    for boundary in ["\nfunction ", "\nasync function "] {
        if let Some(index) = rest.find(boundary) {
            end = end.min(index);
        }
    }
    &rest[..end]
}

fn assert_before(body: &str, first: &str, second: &str, what: &str) {
    let first_at = body
        .find(first)
        .unwrap_or_else(|| panic!("{what}: should contain {first:?}; body:\n{body}"));
    let second_at = body
        .find(second)
        .unwrap_or_else(|| panic!("{what}: should contain {second:?}; body:\n{body}"));
    assert!(
        first_at < second_at,
        "{what}: {first:?} (at {first_at}) must come before {second:?} (at {second_at}); body:\n{body}"
    );
}

#[tokio::test]
async fn session_stream_wiring_matches_viewed_session_and_resets_on_switch() {
    let app = build_app(Config::for_test(&temp_database_url()))
        .await
        .expect("build_app should succeed");
    let request = Request::builder()
        .method("GET")
        .uri("/app.js")
        .body(Body::empty())
        .expect("request should build");
    let response = app.oneshot(request).await.expect("service should respond");
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "GET /app.js should be 200"
    );
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body should be readable")
        .to_bytes();
    let js = String::from_utf8_lossy(&bytes).into_owned();

    let handler = function_region(&js, "handleSessionStreamEvent");
    assert!(
        handler.contains("currentSessionViewId")
            || handler.contains("viewedSessionId")
            || handler.contains("session-viewer-session-id"),
        "handleSessionStreamEvent must match the currently viewed session id (parent card, child view, standalone); body:\n{handler}"
    );
    assert!(
        handler.contains("chatStreamStateForSession"),
        "handleSessionStreamEvent must rekey sessionStreamState for the viewed session; body:\n{handler}"
    );
    assert_before(
        handler,
        "chatStreamStateForSession",
        "chatStreamStateObserve(sessionStreamState",
        "rekey sessionStreamState before observing the event",
    );
    assert!(
        !handler.contains("currentCard ? currentCard.session_id : \"\""),
        "handleSessionStreamEvent must not match only currentCard.session_id; body:\n{handler}"
    );

    let loader = function_region(&js, "loadSessionMessages");
    assert!(
        loader.contains("chatStreamStateForSession"),
        "loadSessionMessages must rekey/reset sessionStreamState when the card/session changes; body:\n{loader}"
    );
    assert!(
        loader.contains("sessionTranscriptMessages = []"),
        "loadSessionMessages must clear the session transcript cache on a card/session switch; body:\n{loader}"
    );
    assert_before(
        loader,
        "chatStreamStateForSession",
        "const streamWatermark = captureChatStreamWatermark",
        "loadSessionMessages must reset/rekey stream state before capturing the reload watermark/fetch",
    );
    assert_before(
        loader,
        "chatStreamStateForSession",
        "await fetchJson(messagesUrl)",
        "loadSessionMessages must reset/rekey stream state before fetching the new transcript",
    );

    let opener = function_region(&js, "openSessionById");
    assert!(
        opener.contains("chatStreamStateForSession"),
        "openSessionById must rekey sessionStreamState for the standalone session; body:\n{opener}"
    );

    let renderer = function_region(&js, "renderSessionTranscript");
    assert!(
        renderer.contains("captureOpenDetails")
            && renderer.contains("restoreOpenDetails")
            && renderer.contains("patchChatMessageList"),
        "live session rendering must keep incremental patching + open <details> preservation"
    );
}
