//! Regression tests for the long-lived OpenCode SSE relay in `src/lib.rs`.
//!
//! - The relay must use a client whose total request timeout does not abort
//!   the streaming `/api/event` body after 15s. A healthy stream that stays
//!   open across keepalive heartbeats and emits an event after the 15s mark
//!   stays on ONE upstream connection, keeps the same normalized epoch/seq
//!   space, and delivers the post-15s event over the board WebSocket.
//! - Reconnect backoff resets after a successful (2xx) stream connection:
//!   after several quick failures and then a successful short stream, the
//!   next reconnect happens at the initial ~1s delay, not the capped 5s.
//!
//! Harness: real board server bound to a socket, bootstrap cookie, raw
//! tungstenite WS, and a fake OpenCode on loopback serving `/api/event`.

use axum::body::{Body, Bytes};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::get;
use axum::{extract::State, Router};
use futures_util::StreamExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::protocol::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
// base64("opencode:testpw") == "b3BlbmNvZGU6dGVzdHB3"
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";

const SES_LONG: &str = "ses_relay_long";

type WsStream = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-relay-sse-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn authorization_header(headers: &HeaderMap) -> String {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned()
}

// ---------------------------------------------------------------------------
// Fake OpenCode for the >15s stream test
// ---------------------------------------------------------------------------

struct LongStreamState {
    connections: AtomicUsize,
    ws_ready: watch::Sender<bool>,
}

type LongStreamShared = Arc<LongStreamState>;

async fn fake_event_long(
    State(state): State<LongStreamShared>,
    headers: HeaderMap,
) -> Response {
    state.connections.fetch_add(1, Ordering::SeqCst);
    if authorization_header(&headers) != EXPECTED_AUTH {
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"error":"unauthorized"}"#))
            .expect("401 response should build");
    }

    let rx = state.ws_ready.subscribe();
    let before = format!(
        "data: {}\n\n",
        json!({
            "type": "message.part.updated",
            "properties": { "part": {
                "id": "prt_long",
                "messageID": "msg_long",
                "sessionID": SES_LONG,
                "type": "text",
                "text": "before",
                "time": { "updated": 1 }
            }}
        })
    );
    let after = format!(
        "data: {}\n\n",
        json!({
            "type": "session.idle",
            "properties": { "sessionID": SES_LONG }
        })
    );
    let heartbeat = Bytes::from_static(b": keepalive\n\n");

    let stream = futures_util::stream::unfold((0usize, rx), move |(step, mut rx)| {
        let before = before.clone();
        let after = after.clone();
        let heartbeat = heartbeat.clone();
        async move {
            if step == 0 {
                while !*rx.borrow() {
                    if rx.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
                return Some((Ok::<Bytes, Infallible>(Bytes::from(before)), (1, rx)));
            }
            if (1..=15).contains(&step) {
                // Keepalive comments every second: the stream is healthy and
                // quiet across the 15s boundary.
                tokio::time::sleep(Duration::from_secs(1)).await;
                return Some((Ok::<Bytes, Infallible>(heartbeat), (step + 1, rx)));
            }
            if step == 16 {
                // t=17s from the stream's start: a real event after 15s.
                tokio::time::sleep(Duration::from_secs(1)).await;
                return Some((Ok::<Bytes, Infallible>(Bytes::from(after)), (17, rx)));
            }
            std::future::pending::<()>().await;
            unreachable!("the SSE stream is kept open forever");
        }
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(stream))
        .expect("SSE response should build")
}

// ---------------------------------------------------------------------------
// Fake OpenCode for the backoff-reset test
// ---------------------------------------------------------------------------

struct BackoffState {
    attempts: AtomicUsize,
    starts: Mutex<Vec<(usize, Instant)>>,
    end4: Mutex<Option<Instant>>,
}

type BackoffShared = Arc<BackoffState>;

async fn fake_event_backoff(
    State(state): State<BackoffShared>,
    headers: HeaderMap,
) -> Response {
    let attempt = state.attempts.fetch_add(1, Ordering::SeqCst) + 1;
    state
        .starts
        .lock()
        .expect("starts lock")
        .push((attempt, Instant::now()));

    if authorization_header(&headers) != EXPECTED_AUTH {
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"error":"unauthorized"}"#))
            .expect("401 response should build");
    }

    if attempt <= 3 {
        return Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"error":"temporary failure"}"#))
            .expect("500 response should build");
    }

    if attempt == 4 {
        let state_for_stream = state.clone();
        let event = format!(
            "data: {}\n\n",
            json!({
                "type": "session.idle",
                "properties": { "sessionID": SES_LONG }
            })
        );
        let stream = futures_util::stream::unfold(0usize, move |step| {
            let state = state_for_stream.clone();
            let event = event.clone();
            async move {
                if step == 0 {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    Some((Ok::<Bytes, Infallible>(Bytes::from(event)), 1))
                } else if step == 1 {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    *state.end4.lock().expect("end4 lock") = Some(Instant::now());
                    None
                } else {
                    None
                }
            }
        });
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/event-stream")
            .header(header::CACHE_CONTROL, "no-cache")
            .body(Body::from_stream(stream))
            .expect("SSE response should build");
    }

    // Attempt 5+: healthy long-lived stream, kept open.
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(
            futures_util::stream::pending::<Result<Bytes, Infallible>>(),
        ))
        .expect("SSE response should build")
}

// ---------------------------------------------------------------------------
// Fake OpenCode for the split-UTF-8 chunk test
// ---------------------------------------------------------------------------

struct SplitUtf8State {
    ws_ready: watch::Sender<bool>,
}

type SplitUtf8Shared = Arc<SplitUtf8State>;

async fn fake_event_split_utf8(
    State(state): State<SplitUtf8Shared>,
    headers: HeaderMap,
) -> Response {
    if authorization_header(&headers) != EXPECTED_AUTH {
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"error":"unauthorized"}"#))
            .expect("401 response should build");
    }
    let rx = state.ws_ready.subscribe();
    let frame = format!(
        "data: {}\n\n",
        json!({
            "type": "session.text.ended",
            "properties": {
                "sessionID": "ses_relay_utf8",
                "assistantMessageID": "msg_relay_utf8",
                "ordinal": 0,
                "text": "héllo 🚀",
            }
        })
    );
    let bytes = frame.into_bytes();
    // Split in the middle of the first multibyte character: the first
    // chunk ends with the lead byte of "é", the second starts with its
    // continuation byte. Decoding each chunk independently corrupts it.
    let split = bytes
        .iter()
        .position(|byte| *byte >= 0x80)
        .expect("the frame contains a multibyte character")
        + 1;
    let chunks = vec![
        Bytes::from(bytes[..split].to_vec()),
        Bytes::from(bytes[split..].to_vec()),
    ];
    let stream =
        futures_util::stream::unfold((0usize, rx, chunks), move |(step, mut rx, chunks)| {
            let chunks = chunks.clone();
            async move {
                if step >= chunks.len() {
                    std::future::pending::<()>().await;
                    return None;
                }
                if step == 0 {
                    while !*rx.borrow() {
                        if rx.changed().await.is_err() {
                            std::future::pending::<()>().await;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                let chunk = chunks[step].clone();
                Some((Ok::<Bytes, Infallible>(chunk), (step + 1, rx, chunks)))
            }
        });

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(stream))
        .expect("SSE response should build")
}

// ---------------------------------------------------------------------------
// Fake OpenCode for the relay-reconnect stream_reset test
// ---------------------------------------------------------------------------

struct ReconnectState {
    attempts: AtomicUsize,
    ws_ready: watch::Sender<bool>,
}

type ReconnectShared = Arc<ReconnectState>;

async fn fake_event_reconnect(
    State(state): State<ReconnectShared>,
    headers: HeaderMap,
) -> Response {
    let attempt = state.attempts.fetch_add(1, Ordering::SeqCst) + 1;
    if authorization_header(&headers) != EXPECTED_AUTH {
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"error":"unauthorized"}"#))
            .expect("401 response should build");
    }
    if attempt == 1 {
        // First connection: emit one event, then end the stream so the
        // relay drops the connection and reconnects.
        let rx = state.ws_ready.subscribe();
        let event = format!(
            "data: {}\n\n",
            json!({
                "type": "session.text.started",
                "properties": {
                    "sessionID": SES_LONG,
                    "assistantMessageID": "msg_reconnect",
                    "ordinal": 0,
                }
            })
        );
        let stream = futures_util::stream::unfold((0usize, rx), move |(step, mut rx)| {
            let event = event.clone();
            async move {
                if step == 0 {
                    while !*rx.borrow() {
                        if rx.changed().await.is_err() {
                            std::future::pending::<()>().await;
                        }
                    }
                    return Some((
                        Ok::<Bytes, Infallible>(Bytes::from(event)),
                        (1usize, rx),
                    ));
                }
                None
            }
        });
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/event-stream")
            .header(header::CACHE_CONTROL, "no-cache")
            .body(Body::from_stream(stream))
            .expect("SSE response should build");
    }
    // Reconnected stream: healthy and quiet, kept open.
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(
            futures_util::stream::pending::<Result<Bytes, Infallible>>(),
        ))
        .expect("SSE response should build")
}

// ---------------------------------------------------------------------------
// Real-server harness
// ---------------------------------------------------------------------------

struct Harness {
    ws_url: String,
    cookie: String,
}

async fn spawn_harness_with(fake_url: String) -> Harness {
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

    Harness { ws_url, cookie }
}

async fn spawn_fake(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fake opencode should bind");
    let addr = listener
        .local_addr()
        .expect("fake opencode should have a local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://127.0.0.1:{}", addr.port())
}

async fn connect_ws_ok(ws_url: &str, cookie: &str, context: &str) -> WsStream {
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

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn relay_keeps_one_epoch_across_15s_heartbeats_and_delivers_post_15s_event() {
    let (ws_ready, _rx) = watch::channel(false);
    let state: LongStreamShared = Arc::new(LongStreamState {
        connections: AtomicUsize::new(0),
        ws_ready,
    });
    let app = Router::new()
        .route("/api/event", get(fake_event_long))
        .with_state(state.clone());
    let fake_url = spawn_fake(app).await;
    let h = spawn_harness_with(fake_url).await;
    let mut ws = connect_ws_ok(
        &h.ws_url,
        &h.cookie,
        "relay_keeps_one_epoch_across_15s_heartbeats_and_delivers_post_15s_event",
    )
    .await;
    let _ = state.ws_ready.send(true);

    // Wait long enough for the post-15s event to arrive on a healthy stream.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut session_events: Vec<Value> = Vec::new();
    let mut raw: Vec<String> = Vec::new();
    let mut got_post = false;
    while !got_post {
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
            if value.get("type").and_then(Value::as_str) == Some("session_event") {
                if value.get("event_type").and_then(Value::as_str) == Some("session.idle") {
                    got_post = true;
                }
                session_events.push(value);
            }
        }
        raw.push(text);
    }

    let connections = state.connections.load(Ordering::SeqCst);
    assert_eq!(
        connections, 1,
        "the relay must keep one upstream SSE connection open across the 15s \
         boundary (heartbeats are healthy); it opened {connections} connections. \
         Raw WS messages: {raw:?}"
    );

    let before = session_events
        .iter()
        .find(|event| event.get("part").is_some())
        .unwrap_or_else(|| {
            panic!(
                "expected the pre-15s message.part.updated session_event, got: \
                 {session_events:?} (raw: {raw:?})"
            )
        });
    let post = session_events
        .iter()
        .find(|event| event.get("event_type").and_then(Value::as_str) == Some("session.idle"))
        .unwrap_or_else(|| {
            panic!(
                "expected the post-15s session.idle event to be relayed over the \
                 board WebSocket, got session_events: {session_events:?} (raw: {raw:?})"
            )
        });

    let before_epoch = before.get("epoch").and_then(Value::as_str).unwrap_or("");
    let post_epoch = post.get("epoch").and_then(Value::as_str).unwrap_or("");
    assert!(!before_epoch.is_empty(), "before event should have an epoch: {before}");
    assert_eq!(
        post_epoch, before_epoch,
        "the post-15s event must share the same epoch (no relay reconnect/\
         epoch change); before: {before}, post: {post}"
    );
    assert_eq!(
        before.get("seq").and_then(Value::as_u64),
        Some(1),
        "before event should be seq 1: {before}"
    );
    assert_eq!(
        post.get("seq").and_then(Value::as_u64),
        Some(2),
        "post-15s event should continue the same seq space at 2: {post}"
    );
    assert_eq!(
        post.get("session_id").and_then(Value::as_str),
        Some(SES_LONG),
        "post-15s event should name the session {SES_LONG:?}: {post}"
    );
}

#[tokio::test]
async fn relay_backoff_resets_after_successful_stream_connection() {
    let state: BackoffShared = Arc::new(BackoffState {
        attempts: AtomicUsize::new(0),
        starts: Mutex::new(Vec::new()),
        end4: Mutex::new(None),
    });
    let app = Router::new()
        .route("/api/event", get(fake_event_backoff))
        .with_state(state.clone());
    let fake_url = spawn_fake(app).await;
    let _h = spawn_harness_with(fake_url).await;

    // Three quick 500s drive the old backoff up to its 5s cap; attempt 4 is a
    // successful short stream; attempt 5 is the next reconnect after it ends.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if state.starts.lock().expect("starts lock").len() >= 5 {
            break;
        }
        if Instant::now() >= deadline {
            let starts = state.starts.lock().expect("starts lock").clone();
            panic!(
                "timed out waiting for the 5th /api/event connection; attempts \
                 so far: {} with starts: {:?}",
                starts.len(),
                starts
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let starts = state.starts.lock().expect("starts lock").clone();
    let start4 = starts
        .iter()
        .find(|(attempt, _)| *attempt == 4)
        .map(|(_, at)| *at)
        .expect("attempt 4 start");
    let start5 = starts
        .iter()
        .find(|(attempt, _)| *attempt == 5)
        .map(|(_, at)| *at)
        .expect("attempt 5 start");
    let end4 = state
        .end4
        .lock()
        .expect("end4 lock")
        .expect("attempt 4 stream should have ended");
    assert!(end4 >= start4, "attempt 4 end should follow its start");

    let reconnect_delay = start5.saturating_duration_since(end4);
    assert!(
        reconnect_delay >= Duration::from_millis(500),
        "reconnect after a successful stream should still back off at the \
         initial ~1s delay, not reconnect instantly; got {reconnect_delay:?}"
    );
    assert!(
        reconnect_delay < Duration::from_millis(2500),
        "reconnect backoff must reset after a successful (2xx) SSE connection: \
         after three fast failures + a healthy stream, the next reconnect should \
         wait ~1s (initial backoff), not stay at the 5s cap; got \
         {reconnect_delay:?} (attempt starts: {starts:?}, attempt 4 ended: {end4:?})"
    );
}

// ---------------------------------------------------------------------------
// Chunk boundaries must not corrupt multibyte text
// ---------------------------------------------------------------------------

#[tokio::test]
async fn relay_preserves_multibyte_utf8_split_across_body_chunks() {
    let (ws_ready, _rx) = watch::channel(false);
    let state: SplitUtf8Shared = Arc::new(SplitUtf8State { ws_ready });
    let app = Router::new()
        .route("/api/event", get(fake_event_split_utf8))
        .with_state(state.clone());
    let fake_url = spawn_fake(app).await;
    let h = spawn_harness_with(fake_url).await;
    let mut ws = connect_ws_ok(
        &h.ws_url,
        &h.cookie,
        "relay_preserves_multibyte_utf8_split_across_body_chunks",
    )
    .await;
    let _ = state.ws_ready.send(true);

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut relayed_text: Option<String> = None;
    let mut raw: Vec<String> = Vec::new();
    while Instant::now() < deadline && relayed_text.is_none() {
        let remaining = deadline.saturating_duration_since(Instant::now());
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
            if value.get("event_type").and_then(Value::as_str) == Some("session.text.ended") {
                relayed_text = value
                    .get("part")
                    .and_then(|part| part.get("text"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
        }
        raw.push(text);
    }

    assert_eq!(
        relayed_text.as_deref(),
        Some("héllo 🚀"),
        "the relay must buffer raw bytes until a full SSE line is available: \
         decoding each HTTP chunk independently corrupts a multibyte UTF-8 \
         character split across chunks. Raw WS messages: {raw:?}"
    );
}

// ---------------------------------------------------------------------------
// A relay reconnect must tell clients to resync
// ---------------------------------------------------------------------------

#[tokio::test]
async fn relay_publishes_stream_reset_after_reconnect() {
    let (ws_ready, _rx) = watch::channel(false);
    let state: ReconnectShared = Arc::new(ReconnectState {
        attempts: AtomicUsize::new(0),
        ws_ready,
    });
    let app = Router::new()
        .route("/api/event", get(fake_event_reconnect))
        .with_state(state.clone());
    let fake_url = spawn_fake(app).await;
    let h = spawn_harness_with(fake_url).await;
    let mut ws = connect_ws_ok(
        &h.ws_url,
        &h.cookie,
        "relay_publishes_stream_reset_after_reconnect",
    )
    .await;
    let _ = state.ws_ready.send(true);

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut saw_event = false;
    let mut saw_reset = false;
    let mut raw: Vec<String> = Vec::new();
    while Instant::now() < deadline && !saw_reset {
        let remaining = deadline.saturating_duration_since(Instant::now());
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
                Some("session_event") => saw_event = true,
                Some("stream_reset") => saw_reset = true,
                _ => {}
            }
        }
        raw.push(text);
    }

    assert!(
        saw_event,
        "expected the first relay connection's session_event before the \
         reconnect; raw WS messages: {raw:?}"
    );
    assert!(
        saw_reset,
        "a relay reconnect opens a new epoch, so it must publish stream_reset \
         for clients to resync immediately instead of waiting for the next \
         event or the slow fallback poll; raw WS messages: {raw:?}"
    );
}
