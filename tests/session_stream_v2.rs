//! OpenCode v2 SSE events normalized onto the board WS.
//!
//! Real OpenCode 2.4.5 events are enveloped `{id,type,created,data}` frames
//! (`session.step.started`, `session.reasoning.delta`, `session.tool.called`,
//! `session.execution.succeeded`, ...) with no legacy `part` object: text and
//! reasoning parts are keyed by `assistantMessageID` + kind/`ordinal`, tool
//! parts by the tool `id` inside `data`. The board normalizer must turn them
//! into `session_event`s carrying stable `message_id`/`part_id`/`part_type`,
//! legacy-shaped `part` snapshots for lifecycle events, `delta` for stream
//! fragments, and derived statuses (idle on v2 execution end).

use axum::body::{Body, Bytes};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::get;
use axum::{extract::State, Router};
use futures_util::StreamExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::protocol::Message;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";
const SES: &str = "ses_v2";

fn frame(id: &str, ty: &str, data: &str) -> String {
    format!(r#"{{"id":"{id}","type":"{ty}","created":1,"data":{data}}}"#)
}

fn sse_events() -> Vec<String> {
    vec![
        frame(
            "evt_1",
            "session.step.started",
            r#"{"sessionID":"ses_v2","assistantMessageID":"msg_v2","agent":"build","model":{"providerID":"p","modelID":"m"},"started":1}"#,
        ),
        frame(
            "evt_2",
            "session.reasoning.started",
            r#"{"sessionID":"ses_v2","assistantMessageID":"msg_v2","ordinal":0}"#,
        ),
        frame(
            "evt_3",
            "session.reasoning.delta",
            r#"{"sessionID":"ses_v2","assistantMessageID":"msg_v2","ordinal":0,"delta":"think "}"#,
        ),
        frame(
            "evt_4",
            "session.reasoning.delta",
            r#"{"sessionID":"ses_v2","assistantMessageID":"msg_v2","ordinal":0,"delta":"more"}"#,
        ),
        frame(
            "evt_5",
            "session.reasoning.ended",
            r#"{"sessionID":"ses_v2","assistantMessageID":"msg_v2","ordinal":0,"text":"think more"}"#,
        ),
        frame(
            "evt_6",
            "session.text.started",
            r#"{"sessionID":"ses_v2","assistantMessageID":"msg_v2","ordinal":0}"#,
        ),
        frame(
            "evt_7",
            "session.text.delta",
            r#"{"sessionID":"ses_v2","assistantMessageID":"msg_v2","ordinal":0,"delta":"Hel"}"#,
        ),
        frame(
            "evt_8",
            "session.text.delta",
            r#"{"sessionID":"ses_v2","assistantMessageID":"msg_v2","ordinal":0,"delta":"lo"}"#,
        ),
        frame(
            "evt_9",
            "session.text.ended",
            r#"{"sessionID":"ses_v2","assistantMessageID":"msg_v2","ordinal":0,"text":"Hello"}"#,
        ),
        frame(
            "evt_10",
            "session.tool.input.started",
            r#"{"sessionID":"ses_v2","assistantMessageID":"msg_v2","id":"tool_v2","name":"bash"}"#,
        ),
        frame(
            "evt_11",
            "session.tool.input.delta",
            r#"{"sessionID":"ses_v2","assistantMessageID":"msg_v2","id":"tool_v2","delta":"{\"command\":\"ls\"}"}"#,
        ),
        frame(
            "evt_12",
            "session.tool.input.ended",
            r#"{"sessionID":"ses_v2","assistantMessageID":"msg_v2","id":"tool_v2","text":"{\"command\":\"ls\"}"}"#,
        ),
        frame(
            "evt_13",
            "session.tool.called",
            r#"{"sessionID":"ses_v2","assistantMessageID":"msg_v2","id":"tool_v2","input":{"command":"ls"},"executed":true}"#,
        ),
        frame(
            "evt_14",
            "session.tool.progress",
            r#"{"sessionID":"ses_v2","assistantMessageID":"msg_v2","id":"tool_v2","metadata":{"title":"ls"}}"#,
        ),
        frame(
            "evt_15",
            "session.tool.success",
            r#"{"sessionID":"ses_v2","assistantMessageID":"msg_v2","id":"tool_v2","content":[{"type":"text","text":"ok"}],"executed":true}"#,
        ),
        frame(
            "evt_16",
            "session.step.ended",
            r#"{"sessionID":"ses_v2","assistantMessageID":"msg_v2","finish":"stop","cost":0,"tokens":{"total":1}}"#,
        ),
        frame(
            "evt_17",
            "session.execution.succeeded",
            r#"{"sessionID":"ses_v2"}"#,
        ),
    ]
}

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-session-stream-v2-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

struct FakeSeen {
    auth_headers: Vec<String>,
    ws_ready: tokio::sync::watch::Sender<bool>,
}

impl Default for FakeSeen {
    fn default() -> Self {
        let (ws_ready, _rx) = tokio::sync::watch::channel(false);
        Self {
            auth_headers: Vec::new(),
            ws_ready,
        }
    }
}

type SharedSeen = Arc<Mutex<FakeSeen>>;

async fn fake_event(State(seen): State<SharedSeen>, headers: HeaderMap) -> Response {
    let got = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let ws_ready = {
        let mut seen = seen.lock().expect("fake seen state lock");
        seen.auth_headers.push(got.clone());
        seen.ws_ready.subscribe()
    };
    if got != EXPECTED_AUTH {
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .body(Body::from(r#"{"error":"unauthorized"}"#))
            .expect("401 response should build");
    }
    let events = sse_events();
    let stream = futures_util::stream::unfold(0usize, move |n| {
        let mut ws_ready = ws_ready.clone();
        let events = events.clone();
        async move {
            if n == 0 {
                while !*ws_ready.borrow() {
                    if ws_ready.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
            }
            if n >= events.len() {
                std::future::pending::<()>().await;
                unreachable!("the SSE stream is kept open forever");
            }
            tokio::time::sleep(if n == 0 {
                Duration::from_millis(300)
            } else {
                Duration::from_millis(30)
            })
            .await;
            Some((
                Ok::<Bytes, Infallible>(Bytes::from(format!("data: {}\n\n", events[n]))),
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

#[tokio::test]
async fn ws_relays_normalized_v2_session_events() {
    let seen: SharedSeen = Arc::new(Mutex::new(FakeSeen::default()));
    let fake_app = Router::new()
        .route("/api/event", get(fake_event))
        .with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fake opencode should bind");
    let fake_addr = listener.local_addr().expect("fake addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, fake_app).await;
    });

    let mut config = Config::for_test(&temp_database_url());
    config.coordinator_enabled = false;
    config.opencode_url = format!("http://127.0.0.1:{}", fake_addr.port());
    config.opencode_password = Some("testpw".to_owned());
    let app = build_app(config).await.expect("build_app should succeed");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("board server should bind");
    let addr = listener.local_addr().expect("board addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let base_url = format!("http://127.0.0.1:{}", addr.port());
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{base_url}/api/auth/bootstrap"))
        .json(&json!({ "email": EMAIL, "name": NAME, "password": PASSWORD }))
        .send()
        .await
        .expect("bootstrap request should be sent");
    let set_cookie = response
        .headers()
        .get("set-cookie")
        .and_then(|value| value.to_str().ok())
        .expect("bootstrap response should have Set-Cookie")
        .to_owned();
    let cookie = set_cookie
        .split(';')
        .find(|part| part.starts_with("session="))
        .expect("session cookie")
        .to_owned();

    let ws_url = format!("ws://127.0.0.1:{}/api/ws", addr.port());
    let host = format!("127.0.0.1:{}", addr.port());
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
    let _ = seen
        .lock()
        .expect("fake seen state lock")
        .ws_ready
        .send(true);

    let mut events: Vec<Value> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remaining, ws.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                if let Ok(value) = serde_json::from_str::<Value>(&text) {
                    if value.get("type").and_then(Value::as_str) == Some("session_event") {
                        let done = value["status"].as_str() == Some("idle");
                        events.push(value);
                        if done {
                            break;
                        }
                    }
                }
            }
            Ok(Some(Ok(_))) => continue,
            _ => break,
        }
    }

    let by_type = |ty: &str| -> Vec<&Value> {
        events
            .iter()
            .filter(|event| event["event_type"].as_str() == Some(ty))
            .collect()
    };

    // Step started: running, keyed to the assistant message.
    let step = by_type("session.step.started");
    assert_eq!(step.len(), 1, "one step.started event: {events:?}");
    assert_eq!(step[0]["status"], "running", "step.started: {events:?}");
    assert_eq!(step[0]["message_id"], "msg_v2", "step.started: {events:?}");

    // Reasoning: delta fragments carry stable ids, ended carries full part.
    let deltas: Vec<&Value> = by_type("session.reasoning.delta");
    assert_eq!(deltas.len(), 2, "reasoning deltas: {events:?}");
    for delta in &deltas {
        assert_eq!(delta["message_id"], "msg_v2", "reasoning delta: {delta}");
        assert_eq!(delta["part_id"], "reasoning-0", "reasoning delta: {delta}");
        assert_eq!(delta["part_type"], "reasoning", "reasoning delta: {delta}");
        assert_eq!(delta["status"], "thinking", "reasoning delta: {delta}");
    }
    let reasoning_ended = by_type("session.reasoning.ended");
    assert_eq!(reasoning_ended.len(), 1, "reasoning.ended: {events:?}");
    assert_eq!(
        reasoning_ended[0]["part"]["text"], "think more",
        "reasoning.ended part: {events:?}"
    );

    // Text: same keying by kind + ordinal.
    let text_deltas: Vec<&Value> = by_type("session.text.delta");
    assert_eq!(text_deltas.len(), 2, "text deltas: {events:?}");
    for delta in &text_deltas {
        assert_eq!(delta["part_id"], "text-0", "text delta: {delta}");
        assert_eq!(delta["status"], "responding", "text delta: {delta}");
    }
    assert_eq!(
        by_type("session.text.ended")[0]["part"]["text"],
        "Hello",
        "text.ended part: {events:?}"
    );

    // Tool: keyed by tool id, pending -> running -> completed, output joined.
    let tool_statuses: Vec<&str> = events
        .iter()
        .filter(|event| {
            event["event_type"]
                .as_str()
                .is_some_and(|ty| ty.starts_with("session.tool."))
        })
        .map(|event| event["status"].as_str().unwrap_or("<missing>"))
        .collect();
    assert_eq!(
        tool_statuses,
        vec![
            "tool-pending",
            "tool-pending",
            "tool-pending",
            "tool-running",
            "tool-running",
            "tool-completed"
        ],
        "tool statuses: {events:?}"
    );
    let called = by_type("session.tool.called");
    assert_eq!(called[0]["part_id"], "tool_v2", "tool.called: {events:?}");
    assert_eq!(called[0]["part"]["tool"], "bash", "tool.called: {events:?}");
    assert_eq!(
        called[0]["part"]["state"]["input"]["command"], "ls",
        "tool.called input: {events:?}"
    );
    let success = by_type("session.tool.success");
    assert_eq!(
        success[0]["part"]["state"]["output"], "ok",
        "tool.success output: {events:?}"
    );
    assert_eq!(
        success[0]["part"]["state"]["status"], "completed",
        "tool.success state: {events:?}"
    );

    // Execution end: idle.
    let idle = by_type("session.execution.succeeded");
    assert_eq!(idle.len(), 1, "execution.succeeded: {events:?}");
    assert_eq!(idle[0]["status"], "idle", "execution end: {events:?}");
    assert_eq!(idle[0]["session_id"], SES, "execution end: {events:?}");
}
