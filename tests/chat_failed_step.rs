//! Failed/error step events in the OpenCode v2 stream (OPENCO-114).
//!
//! The shared `tests/fixtures/opencode_v2_event_stream.json` fixture is relayed
//! through a fake OpenCode SSE endpoint into the real board server's WS
//! `session_event` relay, then the normalized events are replayed through the
//! shipped pure chat-stream reducer block in `static/app.js`. A failed step
//! must carry an explicit error status/activity kind and settle to a stable
//! "Step failed" label with an idle (non-running) state.

use axum::body::{Body, Bytes};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::get;
use axum::{extract::State, Router};
use futures_util::StreamExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::convert::Infallible;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::protocol::Message;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";
const FIXTURE: &str = "tests/fixtures/opencode_v2_event_stream.json";

fn repo_file(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{} should read: {e}", path.display()))
}

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-chat-failed-step-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn unique_harness_path() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is before the unix epoch")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "opencode_board_chat_failed_step_{}_{}.js",
        std::process::id(),
        nanos
    ))
}

struct FakeStreamState {
    frames: Vec<String>,
    ws_ready: tokio::sync::watch::Sender<bool>,
    auth_headers: Mutex<Vec<String>>,
}

async fn fake_event(State(state): State<Arc<FakeStreamState>>, headers: HeaderMap) -> Response {
    let got = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned();
    if got != EXPECTED_AUTH {
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"error":"unauthorized"}"#))
            .expect("401 response should build");
    }
    state
        .auth_headers
        .lock()
        .expect("fake auth state lock")
        .push(got);
    let ws_ready = state.ws_ready.subscribe();
    let frames = state.frames.clone();
    let stream = futures_util::stream::unfold(0usize, move |n| {
        let mut ws_ready = ws_ready.clone();
        let frames = frames.clone();
        async move {
            if n == 0 {
                while !*ws_ready.borrow() {
                    if ws_ready.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
            }
            if n >= frames.len() {
                std::future::pending::<()>().await;
                unreachable!("the SSE stream is kept open forever");
            }
            tokio::time::sleep(if n == 0 {
                Duration::from_millis(200)
            } else {
                Duration::from_millis(20)
            })
            .await;
            Some((
                Ok::<Bytes, Infallible>(Bytes::from(format!("data: {}\n\n", frames[n]))),
                n + 1,
            ))
        }
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from_stream(stream))
        .expect("SSE response should build")
}

fn run_js_script(label: &str, script: &str, expected_marker: &str) {
    let harness_path = unique_harness_path();
    std::fs::write(&harness_path, script).expect("JS harness should be written");
    let output = match std::process::Command::new("node")
        .arg(&harness_path)
        .output()
    {
        Ok(output) => output,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            match std::process::Command::new("gjs")
                .arg(&harness_path)
                .output()
            {
                Ok(output) => output,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    eprintln!("skipping {label}: neither node nor gjs found in PATH");
                    let _ = std::fs::remove_file(&harness_path);
                    return;
                }
                Err(e) => panic!("failed to spawn gjs for {label}: {e}"),
            }
        }
        Err(e) => panic!("failed to spawn node for {label}: {e}"),
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let _ = std::fs::remove_file(&harness_path);
    assert!(
        output.status.success() && stdout.contains(expected_marker),
        "{label} harness failed (status: {}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
}

#[tokio::test]
async fn fixture_failed_step_event_has_error_transition_label_and_idle_state() {
    let fixture: Value =
        serde_json::from_str(&repo_file(FIXTURE)).expect("event fixture should parse");
    let session_id = fixture["session_id"]
        .as_str()
        .expect("fixture session_id")
        .to_owned();
    let frames: Vec<Value> = fixture["frames"]
        .as_array()
        .expect("fixture frames array")
        .clone();
    assert!(
        frames.iter().any(|frame| {
            frame["type"].as_str() == Some("session.step.failed")
                && frame["data"]["sessionID"].as_str() == Some(session_id.as_str())
        }),
        "fixture should include a session.step.failed envelope for {session_id}"
    );
    let frame_strings: Vec<String> = frames
        .iter()
        .map(|frame| serde_json::to_string(frame).expect("frame serializes"))
        .collect();

    let (ws_ready, _rx) = tokio::sync::watch::channel(false);
    let fake_state = Arc::new(FakeStreamState {
        frames: frame_strings,
        ws_ready,
        auth_headers: Mutex::new(Vec::new()),
    });
    let fake_app = Router::new()
        .route("/api/event", get(fake_event))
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
    assert_eq!(response.status(), StatusCode::CREATED);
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

    let mut events: Vec<Value> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remaining, ws.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                if let Ok(value) = serde_json::from_str::<Value>(&text) {
                    if value["type"] == "session_event" {
                        let done = value["session_id"] == session_id.as_str()
                            && value["event_type"] == "session.execution.succeeded";
                        events.push(value);
                        if done {
                            break;
                        }
                    }
                }
            }
            Ok(Some(Ok(_))) => continue,
            Ok(Some(Err(e))) => panic!("WS error while collecting fixture events: {e}"),
            Ok(None) => break,
            Err(_) => break,
        }
    }

    let by_type = |ty: &str| -> Vec<&Value> {
        events
            .iter()
            .filter(|event| event["event_type"].as_str() == Some(ty))
            .collect()
    };
    let started = by_type("session.step.started");
    assert_eq!(started.len(), 1, "one step.started: {events:#?}");
    assert_eq!(started[0]["status"], "running", "step.started: {started:?}");

    let failed = by_type("session.step.failed");
    assert_eq!(failed.len(), 1, "one step.failed: {events:#?}");
    assert_eq!(
        failed[0]["status"], "step-error",
        "failed step should emit an explicit error status: {failed:?}"
    );
    assert_eq!(failed[0]["session_id"], session_id.as_str());
    assert_eq!(failed[0]["message_id"], "msg_a_final");

    let parity: Vec<&Value> = events
        .iter()
        .filter(|event| event["session_id"].as_str() == Some(session_id.as_str()))
        .collect();
    let parity_json = serde_json::to_string(&parity).expect("normalized events serialize");
    let source = repo_file("static/app.js");
    let begin = source
        .find("// BEGIN chat-stream-pure")
        .expect("app.js should contain the chat-stream-pure begin marker");
    let start = begin + "// BEGIN chat-stream-pure".len();
    let end = source[start..]
        .find("// END chat-stream-pure")
        .expect("app.js should contain the chat-stream-pure end marker");
    let block = &source[start..start + end];
    let script = format!("{block}\nconst EVENTS = {parity_json};\n{HARNESS_JS}\n");
    run_js_script("opencode-board-chat-failed-step", &script, "FAILED_STEP_OK");
}

const HARNESS_JS: &str = r#"
(function () {
  function assertTrue(value, label) {
    if (!value) throw new Error(label + " expected truthy got " + JSON.stringify(value));
  }
  function assertEq(actual, expected, label) {
    var a = JSON.stringify(actual), e = JSON.stringify(expected);
    if (a !== e) throw new Error(label + " expected " + e + " got " + a);
  }

  var messages = [];
  var state = chatStreamStateInit("", "ses_parity");
  var labels = [];
  var failedEvents = [];
  for (var i = 0; i < EVENTS.length; i += 1) {
    var ev = EVENTS[i];
    var observed = chatStreamStateObserve(state, ev);
    assertEq(observed.kind, "apply", "event seq " + ev.seq + " should apply, got " + observed.kind);
    state = observed.state;
    if (String(ev.event_type || "").indexOf("session.inbox.") !== 0) {
      chatStreamMergePart(messages, ev, state);
    }
    labels.push(chatStreamStepLabel(ev));
    if (ev.event_type === "session.step.failed") failedEvents.push(ev);
  }

  assertEq(failedEvents.length, 1, "fixture replay yields one failed step event");
  var failed = failedEvents[0];
  assertEq(failed.status, "step-error", "normalized failed step status");
  assertEq(chatStreamStepLabel(failed), "Step failed", "stable failed-step label");
  assertEq(chatStreamActivityKind(failed), "step-error", "stable failed-step activity kind");
  assertEq(chatStreamEventRunning(failed), false, "failed step transitions to idle");

  assertEq(chatStreamStepLabel({ event_type: "session.step.failed" }), "Step failed", "label from failed event type");
  assertEq(chatStreamActivityKind({ event_type: "session.step.failed" }), "step-error", "activity kind from failed event type");
  assertEq(chatStreamEventRunning({ event_type: "session.step.failed" }), false, "failed event type is idle");
  assertEq(chatStreamStepLabel({ event_type: "session.step.error" }), "Step failed", "label from error event type");
  assertEq(chatStreamActivityKind({ event_type: "session.step.error" }), "step-error", "activity kind from error event type");
  assertEq(chatStreamEventRunning({ event_type: "session.step.error" }), false, "error event type is idle");
  assertEq(chatStreamStepLabel({ status: "step-error" }), "Step failed", "label from step-error status");
  assertEq(chatStreamActivityKind({ status: "step-error" }), "step-error", "activity kind from step-error status");
  assertEq(chatStreamEventRunning({ status: "step-error" }), false, "step-error status is idle");
  assertTrue(chatStreamEventRunning({ event_type: "session.step.started", status: "running" }), "step started still running");

  assertTrue(labels.indexOf("Step failed") !== -1, "replayed labels include Step failed; got " + JSON.stringify(labels));
  assertEq(messages.length, 1, "failed step adds no phantom message");
  var partIds = messages[0].content.map(function (p) { return String(p.id); });
  assertEq(partIds.indexOf("step_failed"), -1, "failed step adds no phantom part");

  if (typeof print === "function") print("FAILED_STEP_OK");
  else console.log("FAILED_STEP_OK");
})();
"#;
