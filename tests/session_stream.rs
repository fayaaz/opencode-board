//! RED-phase tests for normalized per-part session events on the board WS.
//!
//! Contract under test (future implementation of
//! `relay_opencode_events` in `src/lib.rs`):
//! - For every upstream SSE `data:` JSON event that carries a session id,
//!   in addition to the existing legacy
//!   `{"type":"session_update","session_id":...}` message, the board WS
//!   publishes a normalized
//!   `{"type":"session_event","epoch":...,"seq":...,"session_id":...,
//!     "event_type":...,"message_id":...,"part_id":...,"part_type":...,
//!     "version":...,"part":...,"delta":...,"status":...}` message.
//! - `epoch` is non-empty and identical for all events of one upstream SSE
//!   connection; `seq` is 1-based, contiguous and per session (filtered
//!   duplicate/stale events do not consume a seq).
//! - Part identity is (session_id, message_id, part_id); a part update whose
//!   version (time.updated, else state.time.end/start, else serialized part
//!   content) is equal to or older than the last emitted version is dropped.
//! - Derived status: tool states -> tool-pending/tool-running/tool-completed/
//!   tool-error, permission.asked -> waiting-permission, question events ->
//!   waiting-answer, session.idle -> idle, busy session.status -> running,
//!   reasoning -> thinking, text -> responding.
//! - Tolerant parsing: payload under `properties` or `data`, part under
//!   `part` / `data.part` / `properties.part`.
//!
//! Harness: a REAL board server bound to a socket, reqwest REST calls,
//! bootstrap cookie, raw tungstenite WS, and a fake OpenCode on loopback
//! serving a scripted SSE `/api/event` stream (Basic auth enforced).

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
use tokio_tungstenite::tungstenite::protocol::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
// base64("opencode:testpw") == "b3BlbmNvZGU6dGVzdHB3"
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";

const SES_1: &str = "ses_stream_1";
const SES_2: &str = "ses_stream_2";

/// Scripted upstream SSE sequence (one `data:` JSON payload per entry),
/// emitted in order after the first ~800ms delay. Kept as raw JSON strings
/// so the test pins the exact real-world payload shapes.
const SSE_EVENTS: [&str; 11] = [
    // 1. text part, version updated=1 -> emitted
    r#"{"type":"message.part.updated","properties":{"part":{"id":"prt_text","messageID":"msg_1","sessionID":"ses_stream_1","type":"text","text":"Hello","time":{"updated":1}}}}"#,
    // 2. exact duplicate -> suppressed
    r#"{"type":"message.part.updated","properties":{"part":{"id":"prt_text","messageID":"msg_1","sessionID":"ses_stream_1","type":"text","text":"Hello","time":{"updated":1}}}}"#,
    // 3. older version updated=0 -> suppressed
    r#"{"type":"message.part.updated","properties":{"part":{"id":"prt_text","messageID":"msg_1","sessionID":"ses_stream_1","type":"text","text":"Hel","time":{"updated":0}}}}"#,
    // 4. newer version updated=2 -> emitted
    r#"{"type":"message.part.updated","properties":{"part":{"id":"prt_text","messageID":"msg_1","sessionID":"ses_stream_1","type":"text","text":"Hello world","time":{"updated":2}}}}"#,
    // 5. tool pending (no timestamps: version from serialized content) -> emitted
    r#"{"type":"message.part.updated","properties":{"part":{"id":"prt_tool","messageID":"msg_1","sessionID":"ses_stream_1","type":"tool","tool":"bash","state":{"status":"pending","input":{}}}}}"#,
    // 6. tool running (state.time.start=3) -> emitted
    r#"{"type":"message.part.updated","properties":{"part":{"id":"prt_tool","messageID":"msg_1","sessionID":"ses_stream_1","type":"tool","tool":"bash","state":{"status":"running","input":{},"time":{"start":3}}}}}"#,
    // 7. tool completed (state.time.end=4) -> emitted
    r#"{"type":"message.part.updated","properties":{"part":{"id":"prt_tool","messageID":"msg_1","sessionID":"ses_stream_1","type":"tool","tool":"bash","state":{"status":"completed","input":{},"output":"ok","time":{"start":3,"end":4}}}}}"#,
    // 8. permission prompt -> waiting-permission
    r#"{"type":"permission.asked","properties":{"id":"per_1","sessionID":"ses_stream_1","permission":"bash","patterns":["ls"]}}"#,
    // 9. second session: independent sequence starting at 1
    r#"{"type":"message.part.updated","properties":{"part":{"id":"prt_other","messageID":"msg_other","sessionID":"ses_stream_2","type":"text","text":"other","time":{"updated":1}}}}"#,
    // 10. delta-style part event (no full part) -> carries delta, no part
    r#"{"type":"message.part.delta","properties":{"sessionID":"ses_stream_1","messageID":"msg_1","partID":"prt_text","field":"text","delta":"!"}}"#,
    // 11. idle session -> status idle
    r#"{"type":"session.idle","properties":{"sessionID":"ses_stream_1"}}"#,
];

/// Expected number of emitted `session_event`s per session after filtering
/// duplicates/stale versions: events 1,4,5,6,7,8,10,11 for ses_stream_1 and
/// event 9 for ses_stream_2.
const EXPECTED_SES_1_EVENTS: usize = 8;
const EXPECTED_SES_2_EVENTS: usize = 1;

const COLLECT_TIMEOUT: Duration = Duration::from_secs(8);
/// Grace window after every expected event arrived, so a late duplicate
/// would still be collected and fail the exact-count assertions.
const SETTLE_AFTER_COMPLETE: Duration = Duration::from_millis(500);

type WsStream = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

// ---------------------------------------------------------------------------
// Temp DB
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-session-stream-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

// ---------------------------------------------------------------------------
// Fake OpenCode: scripted SSE /api/event with Basic auth
// ---------------------------------------------------------------------------

struct FakeSeen {
    /// Authorization header of every `/api/event` request, in order.
    auth_headers: Vec<String>,
    /// Flipped to true by the test once its WS client is connected, so the
    /// scripted SSE lines cannot race ahead of the WS subscriber (the board
    /// relay connects at `build_app` time, before the test's WS client).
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

fn authorization_header(headers: &HeaderMap) -> String {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned()
}

async fn fake_event(State(seen): State<SharedSeen>, headers: HeaderMap) -> Response {
    let got = authorization_header(&headers);
    let ws_ready = {
        let mut seen = seen.lock().expect("fake seen state lock");
        seen.auth_headers.push(got.clone());
        seen.ws_ready.subscribe()
    };
    if got != EXPECTED_AUTH {
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"error":"unauthorized"}"#))
            .expect("401 response should build");
    }

    let stream = futures_util::stream::unfold(0usize, move |n| {
        let mut ws_ready = ws_ready.clone();
        async move {
            if n == 0 {
                // Hold the scripted sequence until the test's WS client is
                // subscribed; otherwise early events are published to nobody.
                while !*ws_ready.borrow() {
                    if ws_ready.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
            }
            if n >= SSE_EVENTS.len() {
                // Keep the SSE connection open forever after the scripted
                // sequence, exactly like the real OpenCode event stream.
                std::future::pending::<()>().await;
                unreachable!("the SSE stream is kept open forever");
            }
            // First line only after a short delay (the gate above already
            // guarantees the WS client is connected); then a fast cadence.
            let delay = if n == 0 {
                Duration::from_millis(800)
            } else {
                Duration::from_millis(40)
            };
            tokio::time::sleep(delay).await;
            let line = format!("data: {}\n\n", SSE_EVENTS[n]);
            Some((Ok::<Bytes, Infallible>(Bytes::from(line)), n + 1))
        }
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(stream))
        .expect("SSE response should build")
}

async fn spawn_fake_opencode() -> (String, SharedSeen) {
    let seen: SharedSeen = Arc::new(Mutex::new(FakeSeen::default()));
    let app = Router::new()
        .route("/api/event", get(fake_event))
        .with_state(seen.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fake opencode should bind");
    let addr = listener
        .local_addr()
        .expect("fake opencode should have a local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://127.0.0.1:{}", addr.port()), seen)
}

// ---------------------------------------------------------------------------
// Real-server harness (reqwest REST + raw WS over a bound socket)
// ---------------------------------------------------------------------------

struct Harness {
    ws_url: String,
    cookie: String,
    fake_seen: SharedSeen,
}

/// Spawn the real board server on an ephemeral port pointed at the fake
/// OpenCode (password `testpw`), bootstrap the first admin via reqwest and
/// capture the `session=...` cookie pair.
async fn spawn_harness() -> Harness {
    let (fake_url, fake_seen) = spawn_fake_opencode().await;

    let mut config = Config::for_test(&temp_database_url());
    config.coordinator_enabled = false;
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());

    let app = build_app(config).await.expect("build_app should succeed");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("board server should bind");
    let addr = listener
        .local_addr()
        .expect("board server should have a local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let base_url = format!("http://127.0.0.1:{}", addr.port());
    let ws_url = format!("ws://127.0.0.1:{}/api/ws", addr.port());
    let client = reqwest::Client::new();

    let response = client
        .post(format!("{base_url}/api/auth/bootstrap"))
        .json(&json!({ "email": EMAIL, "name": NAME, "password": PASSWORD }))
        .send()
        .await
        .expect("bootstrap request should be sent");
    let status = response.status();
    let set_cookie = response
        .headers()
        .get("set-cookie")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_else(|| panic!("bootstrap response should have Set-Cookie, status: {status}"))
        .to_owned();
    let body_text = response.text().await.unwrap_or_default();
    assert_eq!(
        status.as_u16(),
        201,
        "bootstrap should succeed (201), got status {status} body: {body_text}"
    );
    let cookie = set_cookie
        .split(';')
        .map(str::trim)
        .find(|part| part.starts_with("session="))
        .unwrap_or_else(|| panic!("Set-Cookie should contain session=..., got: {set_cookie}"))
        .to_owned();

    Harness {
        ws_url,
        cookie,
        fake_seen,
    }
}

// ---------------------------------------------------------------------------
// WS helpers (same pattern as tests/session_live.rs)
// ---------------------------------------------------------------------------

async fn connect_ws_ok(ws_url: &str, cookie: &str, context: &str) -> WsStream {
    // A manually built tungstenite client request must carry the standard
    // upgrade headers (Host/Connection/Upgrade/Version/Key); without
    // Sec-WebSocket-Key the handshake fails locally before reaching the
    // server.
    let host = ws_url
        .strip_prefix("ws://")
        .and_then(|rest| rest.split('/').next())
        .unwrap_or("127.0.0.1")
        .to_owned();
    let request = tokio_tungstenite::tungstenite::http::Request::builder()
        .uri(ws_url)
        .header("Host", host)
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("Cookie", cookie)
        .body(())
        .unwrap_or_else(|err| panic!("WS handshake request for {ws_url} should build: {err}"));
    match connect_async(request).await {
        Ok((stream, _response)) => stream,
        Err(err) => panic!(
            "{context}: authenticated WS connect to {ws_url} should succeed, \
             got handshake error: {err:?}"
        ),
    }
}

struct Collected {
    session_events: Vec<Value>,
    legacy_updates: Vec<Value>,
    raw: Vec<String>,
}

fn count_for_session(events: &[Value], session_id: &str) -> usize {
    events
        .iter()
        .filter(|event| event["session_id"].as_str() == Some(session_id))
        .count()
}

fn expected_counts_reached(events: &[Value]) -> bool {
    count_for_session(events, SES_1) >= EXPECTED_SES_1_EVENTS
        && count_for_session(events, SES_2) >= EXPECTED_SES_2_EVENTS
}

/// Read WS messages until every expected event arrived (plus a short settle
/// window) or `COLLECT_TIMEOUT` elapses. Non-text frames (ping/pong) are
/// skipped; every text frame is kept raw and JSON-parsed messages are split
/// into `session_event`s and legacy `session_update`s.
async fn collect_ws_messages(ws: &mut WsStream) -> Collected {
    let hard_deadline = Instant::now() + COLLECT_TIMEOUT;
    let mut settle_deadline: Option<Instant> = None;
    let mut collected = Collected {
        session_events: Vec::new(),
        legacy_updates: Vec::new(),
        raw: Vec::new(),
    };

    loop {
        let deadline = settle_deadline
            .map(|settle| settle.min(hard_deadline))
            .unwrap_or(hard_deadline);
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }

        let next = match tokio::time::timeout(remaining, ws.next()).await {
            Err(_) => break,
            Ok(None) => break,
            Ok(Some(Err(_))) => break,
            Ok(Some(Ok(message))) => message,
        };

        let text = match next {
            Message::Text(text) => text.as_str().to_owned(),
            Message::Binary(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => continue,
            Message::Close(_) => break,
        };

        if let Ok(value) = serde_json::from_str::<Value>(&text) {
            match value.get("type").and_then(Value::as_str) {
                Some("session_event") => collected.session_events.push(value),
                Some("session_update") => collected.legacy_updates.push(value),
                _ => {}
            }
        }
        collected.raw.push(text);

        if settle_deadline.is_none() && expected_counts_reached(&collected.session_events) {
            settle_deadline = Some(Instant::now() + SETTLE_AFTER_COMPLETE);
        }
    }

    collected
}

// ---------------------------------------------------------------------------
// The test
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ws_relays_normalized_session_events_from_upstream_sse() {
    let h = spawn_harness().await;
    let mut ws = connect_ws_ok(
        &h.ws_url,
        &h.cookie,
        "ws_relays_normalized_session_events_from_upstream_sse",
    )
    .await;
    // The WS subscriber exists now: let the fake SSE stream run. (Ignoring
    // the send result is fine: the watch value also reaches any later
    // subscriber.)
    let _ = h
        .fake_seen
        .lock()
        .expect("fake seen state lock")
        .ws_ready
        .send(true);

    let collected = collect_ws_messages(&mut ws).await;

    // Harness precondition: the relay really talked to the fake with the
    // configured Basic auth credentials.
    let auth_headers: Vec<String> = h
        .fake_seen
        .lock()
        .expect("fake seen state lock")
        .auth_headers
        .clone();
    assert!(
        auth_header_ok(&auth_headers),
        "fake OpenCode should receive GET /api/event with Authorization \
         {EXPECTED_AUTH:?} (opencode:testpw); recorded headers: {auth_headers:?}"
    );

    // --- Exact part versions: duplicate and older versions are suppressed.
    let text_updates: Vec<&Value> = collected
        .session_events
        .iter()
        .filter(|event| event["part_id"].as_str() == Some("prt_text"))
        .filter(|event| event.get("part").is_some())
        .collect();
    assert_eq!(
        text_updates.len(),
        2,
        "prt_text should emit exactly 2 full-part session_events (time.updated=1 \
         and =2): the exact duplicate and the older updated=0 event must be \
         suppressed. Got {} prt_text events with a part: {:?}. All session_events: {:?}. \
         Legacy session_update count: {} ({:?}). Raw WS messages: {:?}.",
        text_updates.len(),
        text_updates,
        collected.session_events,
        collected.legacy_updates.len(),
        collected.legacy_updates,
        collected.raw,
    );
    let texts: Vec<&str> = text_updates
        .iter()
        .map(|event| event["part"]["text"].as_str().unwrap_or("<missing text>"))
        .collect();
    assert_eq!(
        texts,
        vec!["Hello", "Hello world"],
        "prt_text session_events should arrive in version order with the \
         updated text only (duplicate and older version absent), got: {texts:?}"
    );

    // --- Tool progression: pending -> running -> completed.
    let tool_statuses: Vec<&str> = collected
        .session_events
        .iter()
        .filter(|event| event["part_id"].as_str() == Some("prt_tool"))
        .map(|event| event["status"].as_str().unwrap_or("<missing status>"))
        .collect();
    assert_eq!(
        tool_statuses,
        vec!["tool-pending", "tool-running", "tool-completed"],
        "prt_tool should emit 3 session_events with derived statuses \
         tool-pending, tool-running, tool-completed (state.status pending/\
         running/completed), in order; got: {tool_statuses:?}. All session_events: {:?}",
        collected.session_events,
    );

    // --- Permission prompt -> waiting-permission.
    let permission = collected
        .session_events
        .iter()
        .find(|event| event["status"].as_str() == Some("waiting-permission"))
        .unwrap_or_else(|| {
            panic!(
                "permission.asked should emit a session_event with status \
                 \"waiting-permission\"; all session_events: {:?}",
                collected.session_events
            )
        });
    assert_eq!(
        permission["session_id"].as_str(),
        Some(SES_1),
        "the waiting-permission session_event should name session_id {SES_1:?}, \
         got: {permission}"
    );

    // --- Delta event: part_id + delta, no full part.
    let delta = collected
        .session_events
        .iter()
        .find(|event| event["delta"].as_str() == Some("!"))
        .unwrap_or_else(|| {
            panic!(
                "message.part.delta should emit a session_event carrying \
                 delta \"!\"; all session_events: {:?}",
                collected.session_events
            )
        });
    assert_eq!(
        delta["part_id"].as_str(),
        Some("prt_text"),
        "the delta session_event should carry part_id \"prt_text\" (upstream \
         partID), got: {delta}"
    );
    assert!(
        delta.get("part").is_none(),
        "a delta-style session_event (no full upstream part) must not carry a \
         `part` field, got: {delta}"
    );

    // --- Idle session -> status idle.
    let idle = collected
        .session_events
        .iter()
        .find(|event| event["status"].as_str() == Some("idle"))
        .unwrap_or_else(|| {
            panic!(
                "session.idle should emit a session_event with status \"idle\"; \
                 all session_events: {:?}",
                collected.session_events
            )
        });
    assert_eq!(
        idle["session_id"].as_str(),
        Some(SES_1),
        "the idle session_event should name session_id {SES_1:?}, got: {idle}"
    );

    // --- Per-session contiguous seq, in arrival order.
    let seqs_1: Vec<u64> = collected
        .session_events
        .iter()
        .filter(|event| event["session_id"].as_str() == Some(SES_1))
        .map(|event| {
            event["seq"].as_u64().unwrap_or_else(|| {
                panic!(
                    "every session_event for {SES_1} should carry a 1-based \
                     integer seq, got: {event}"
                )
            })
        })
        .collect();
    assert_eq!(
        seqs_1,
        (1..=EXPECTED_SES_1_EVENTS as u64).collect::<Vec<u64>>(),
        "{SES_1} seq values should be exactly 1..=N in arrival order \
         (filtered duplicate/stale events must not consume a seq), got: {seqs_1:?}"
    );
    let seqs_2: Vec<u64> = collected
        .session_events
        .iter()
        .filter(|event| event["session_id"].as_str() == Some(SES_2))
        .map(|event| {
            event["seq"].as_u64().unwrap_or_else(|| {
                panic!(
                    "every session_event for {SES_2} should carry a 1-based \
                     integer seq, got: {event}"
                )
            })
        })
        .collect();
    assert_eq!(
        seqs_2,
        vec![1],
        "{SES_2} has its own sequence starting at 1 (independent of {SES_1}), \
         got: {seqs_2:?}"
    );

    // --- One non-empty epoch shared by all events of the connection.
    let epochs: Vec<&str> = collected
        .session_events
        .iter()
        .map(|event| event["epoch"].as_str().unwrap_or(""))
        .collect();
    let first_epoch = epochs.first().copied().unwrap_or("");
    assert!(
        !first_epoch.is_empty(),
        "every session_event should carry a non-empty epoch, got: {epochs:?}"
    );
    assert!(
        epochs.iter().all(|epoch| *epoch == first_epoch),
        "all session_events of one upstream SSE connection should share the \
         same epoch {first_epoch:?}, got: {epochs:?}"
    );

    // --- Legacy session_update still published.
    assert!(
        collected
            .legacy_updates
            .iter()
            .any(|update| update["session_id"].as_str() == Some(SES_1)),
        "the legacy {{\"type\":\"session_update\",\"session_id\":...}} message \
         must still be published for session-ish upstream lines (tests/\
         session_live.rs depends on it); got {} legacy updates: {:?}",
        collected.legacy_updates.len(),
        collected.legacy_updates,
    );
}

/// True when at least one recorded Authorization header matched the expected
/// Basic credentials.
fn auth_header_ok(headers: &[String]) -> bool {
    headers.iter().any(|header| header == EXPECTED_AUTH)
}
