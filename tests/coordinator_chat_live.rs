//! RED-phase tests for coordinator-chat live updates (OpenCode webui style).
//!
//! Contract under test (future implementation):
//! - Backend broadcasts JSON text events over `/api/ws` during
//!   `POST /api/projects/{id}/coordinator-chat` polling:
//!   * `{"type":"chat_partial","project_id":...,"session_id":...,
//!     "text":<current new assistant text>}` — published whenever the
//!     extracted new-assistant-text set/content changes, before the final
//!     reply is returned.
//!   * `{"type":"chat_message","project_id":...,"session_id":...}` —
//!     published when user and/or coordinator chat messages are persisted
//!     (in addition to the existing `board_changed`).
//! - Frontend `app.js`: optimistic append on submit plus a
//!   typing/provisional bubble updated by `chat_partial`, and a history
//!   reload on `chat_message`/`board_changed` for the current project.
//!   Pinned strings: `"chat_partial"`, `"chat_message"`, `"optimistic"`
//!   (a function/variable containing that substring, e.g.
//!   `appendOptimisticChatMessage`).
//!
//! Harness: a REAL server (`TcpListener` + `axum::serve`, mirroring
//! `tests/realtime_ws.rs`) so the WS upgrade goes over a socket; REST
//! calls via reqwest; auth via the real bootstrap endpoint's `session=`
//! cookie.
//!
//! Fake OpenCode (delayed chat reply, cf. `tests/coordinator_chat.rs`):
//! - `POST /api/session {location:{directory}}` ->
//!   `{"data":{"id":"chat_ses_1"}}` (counter).
//! - `POST /api/session/{id}/agent` / `.../model` -> 200 `{}`.
//! - `POST /api/session/{id}/prompt {text}` -> appends the user message;
//!   200 `{"data":{}}`. No assistant message yet.
//! - `GET /api/session/{id}/message` -> increments `poll_count` per GET
//!   from the board backend and returns one assistant item whose text
//!   evolves: poll 1 (the pre-prompt baseline) has no assistant item,
//!   poll 2 returns the PARTIAL text `"Working on it…"`, and poll >= 3
//!   returns the FULL text `"Moved it."`. Items use the real v2 shapes
//!   (`type`, `time.created` ascending, assistant `content` parts).

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::StreamExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::error::Error as WsError;
use tokio_tungstenite::tungstenite::protocol::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
// base64("opencode:testpw") == "b3BlbmNvZGU6dGVzdHB3"
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";

const PARTIAL_TEXT: &str = "Working on it…";
const FULL_TEXT: &str = "Moved it.";
const USER_MESSAGE: &str = "Move the login card to Done please";

const WS_WAIT_TIMEOUT: Duration = Duration::from_secs(10);
const POST_WAIT_TIMEOUT: Duration = Duration::from_secs(15);

type WsStream = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

// ---------------------------------------------------------------------------
// Temp dirs / DB
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-chat-live-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-chat-live-root-{}",
        Uuid::new_v4()
    ));
    std::fs::create_dir_all(&root).expect("project root should be creatable");
    std::fs::canonicalize(&root).expect("project root should canonicalize")
}

fn project_dir(root: &Path, name: &str) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).expect("project dir should be creatable");
    dir
}

// ---------------------------------------------------------------------------
// FAKE OpenCode server (delayed coordinator-chat reply, real shapes)
// ---------------------------------------------------------------------------

struct FakeState {
    /// User prompt texts appended by `POST .../prompt`, in order.
    user_messages: Vec<String>,
    /// Number of `GET /api/session/{id}/message` calls so far. The board
    /// backend's pre-prompt baseline fetch is poll 1; polling-loop fetches
    /// are polls 2, 3, ...
    poll_count: usize,
    session_counter: usize,
}

fn require_auth(headers: &HeaderMap) -> Result<(), (StatusCode, Json<Value>)> {
    let got = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if got == EXPECTED_AUTH {
        Ok(())
    } else {
        Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "unauthorized" })),
        ))
    }
}

fn body_text(body: &Bytes) -> String {
    String::from_utf8_lossy(body).into_owned()
}

async fn fake_create_session(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let _ = body_text(&body);
    let mut st = state.lock().expect("fake state lock");
    st.session_counter += 1;
    let n = st.session_counter;
    Ok(Json(json!({ "data": { "id": format!("chat_ses_{n}") } })))
}

async fn fake_session_agent(
    State(_state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
    _body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!({})))
}

async fn fake_session_model(
    State(_state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
    _body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!({})))
}

/// Appends only the user message; the assistant reply is synthesized by
/// the messages endpoint based on poll count (delayed/streaming fake).
async fn fake_session_prompt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    let text = serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|v| v.get("text").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default();
    let mut st = state.lock().expect("fake state lock");
    st.user_messages.push(text);
    Ok(Json(json!({ "data": {} })))
}

/// Delayed reply: poll 1 (baseline, before prompting) has no assistant
/// item; poll 2 returns the partial text; poll >= 3 returns the full
/// text (one assistant item whose text grows from partial to full).
/// Items use real v2 shapes with `time.created` ascending.
async fn fake_session_messages(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mut st = state.lock().expect("fake state lock");
    st.poll_count += 1;
    let poll = st.poll_count;

    let mut data: Vec<Value> = Vec::new();
    for (idx, user_text) in st.user_messages.iter().enumerate() {
        data.push(json!({
            "id": format!("msg_u{}", idx + 1),
            "type": "user",
            "time": { "created": 1_700_000_000_000_i64 + (idx as i64) * 1_000 },
            "text": user_text,
        }));
    }
    let assistant_text = if poll == 2 {
        Some(PARTIAL_TEXT)
    } else if poll >= 3 {
        Some(FULL_TEXT)
    } else {
        None
    };
    if let Some(text) = assistant_text {
        data.push(json!({
            "id": "msg_a1",
            "type": "assistant",
            "agent": "build",
            "model": {
                "id": "muse-ember-1.1-free",
                "providerID": "opencode",
                "variant": "high",
            },
            "time": { "created": 1_700_000_001_000_i64 },
            "content": [{ "type": "text", "text": text }],
        }));
    }
    Ok(Json(json!({ "data": data })))
}

async fn spawn_fake_opencode() -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        user_messages: Vec::new(),
        poll_count: 0,
        session_counter: 0,
    }));
    let app = Router::new()
        .route("/api/session", post(fake_create_session))
        .route("/api/session/{id}/agent", post(fake_session_agent))
        .route("/api/session/{id}/model", post(fake_session_model))
        .route("/api/session/{id}/prompt", post(fake_session_prompt))
        .route("/api/session/{id}/message", get(fake_session_messages))
        .with_state(state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fake opencode should bind");
    let addr = listener
        .local_addr()
        .expect("fake opencode should have a local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://127.0.0.1:{}", addr.port()), state)
}

// ---------------------------------------------------------------------------
// Real-server harness (reqwest REST + raw WS over a bound socket)
// ---------------------------------------------------------------------------

struct Harness {
    base_url: String,
    ws_url: String,
    client: reqwest::Client,
    cookie: String,
    #[allow(dead_code)]
    root: PathBuf,
    #[allow(dead_code)]
    dir: PathBuf,
    #[allow(dead_code)]
    fake: Option<Arc<Mutex<FakeState>>>,
}

/// Spawn the real board server on an ephemeral port, bootstrap the first
/// admin via reqwest, and capture the `session=...` cookie pair.
async fn spawn_harness(with_fake_opencode: bool) -> Harness {
    let root = temp_project_root();
    let dir = project_dir(&root, "alpha");

    let mut fake: Option<Arc<Mutex<FakeState>>> = None;
    let mut config = Config::for_test(&temp_database_url());
    config.project_roots = vec![root.clone()];
    if with_fake_opencode {
        let (fake_url, fake_state) = spawn_fake_opencode().await;
        config.opencode_url = fake_url;
        config.opencode_password = Some("testpw".to_owned());
        fake = Some(fake_state);
    }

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

    // Bootstrap via real HTTP; capture cookie from Set-Cookie header.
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
        .and_then(|v| v.to_str().ok())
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
        base_url,
        ws_url,
        client,
        cookie,
        root,
        dir,
        fake,
    }
}

// ---------------------------------------------------------------------------
// REST helpers (reqwest, explicit Cookie header)
// ---------------------------------------------------------------------------

async fn rest_json(
    h: &Harness,
    method: reqwest::Method,
    uri: &str,
    cookie: Option<&str>,
    payload: Option<&Value>,
) -> (u16, Value) {
    let mut builder = h.client.request(method, format!("{}{uri}", h.base_url));
    if let Some(cookie) = cookie {
        builder = builder.header("Cookie", cookie);
    }
    if let Some(payload) = payload {
        builder = builder.json(payload);
    }
    let response = builder
        .send()
        .await
        .unwrap_or_else(|err| panic!("{uri} request should be sent: {err}"));
    let status = response.status().as_u16();
    let text = response
        .text()
        .await
        .unwrap_or_else(|err| panic!("{uri} response body should be readable: {err}"));
    let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    (status, value)
}

async fn create_project_ok(h: &Harness) -> String {
    let (status, project) = rest_json(
        h,
        reqwest::Method::POST,
        "/api/projects",
        Some(&h.cookie),
        Some(&json!({ "name": "Alpha", "directory": h.dir.display().to_string() })),
    )
    .await;
    assert_eq!(
        status, 201,
        "create project should succeed with 201, got status {status} body: {project}"
    );
    project["id"]
        .as_str()
        .unwrap_or_else(|| panic!("project should have a string id, got: {project}"))
        .to_owned()
}

// ---------------------------------------------------------------------------
// WS helpers
// ---------------------------------------------------------------------------

async fn connect_ws_raw(ws_url: &str, cookie: Option<&str>) -> Result<WsStream, WsError> {
    // A manually built tungstenite client request must also carry the
    // standard upgrade headers (Host/Connection/Upgrade/Version/Key);
    // without Sec-WebSocket-Key the client handshake fails locally with
    // Protocol(InvalidHeader(..)) before ever reaching the server.
    let host = ws_url
        .strip_prefix("ws://")
        .and_then(|rest| rest.split('/').next())
        .unwrap_or("127.0.0.1")
        .to_owned();
    let mut builder = tokio_tungstenite::tungstenite::http::Request::builder()
        .uri(ws_url)
        .header("Host", host)
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==");
    if let Some(cookie) = cookie {
        builder = builder.header("Cookie", cookie);
    }
    let request = builder
        .body(())
        .unwrap_or_else(|err| panic!("WS handshake request for {ws_url} should build: {err}"));
    let (stream, _response) = connect_async(request).await?;
    Ok(stream)
}

async fn connect_ws_ok(ws_url: &str, cookie: &str, context: &str) -> WsStream {
    match connect_ws_raw(ws_url, Some(cookie)).await {
        Ok(stream) => stream,
        Err(err) => panic!(
            "{context}: authenticated WS connect to {ws_url} should succeed, \
             got handshake error: {err:?}"
        ),
    }
}

/// Extract the text payload of the next WS frame, skipping ping/pong/
/// frame control frames. Returns `None` on stream end; panics on error
/// or close with the caller's context.
async fn next_ws_text(ws: &mut WsStream, context: &str, seen: &[String]) -> Option<String> {
    match ws.next().await {
        None => None,
        Some(Err(err)) => panic!(
            "{context}: WS stream error: {err:?}; seen so far: {seen:?}"
        ),
        Some(Ok(Message::Text(text))) => Some(text.as_str().to_owned()),
        Some(Ok(Message::Binary(bytes))) => {
            Some(String::from_utf8_lossy(&bytes).into_owned())
        }
        Some(Ok(Message::Ping(_)))
        | Some(Ok(Message::Pong(_)))
        | Some(Ok(Message::Frame(_))) => Some(String::new()),
        Some(Ok(Message::Close(frame))) => panic!(
            "{context}: WS closed: {frame:?}; seen so far: {seen:?}"
        ),
    }
}

/// Read WS text messages (each read timeout-guarded by the caller's
/// deadline) until one parses as `{"type": event_type, ...}` and contains
/// every string in `must_contain`. Panics after `timeout` with every
/// message seen. Returns the raw matching message.
async fn wait_for_ws_event(
    ws: &mut WsStream,
    event_type: &str,
    must_contain: &[&str],
    timeout: Duration,
    context: &str,
) -> String {
    let deadline = Instant::now() + timeout;
    let mut seen: Vec<String> = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            panic!(
                "{context}: timed out after {timeout:?} waiting for a WS \
                 {event_type:?} message containing {must_contain:?}; seen: {seen:?}"
            );
        }
        let next = tokio::time::timeout(remaining, next_ws_text(ws, context, &seen)).await;
        let text = match next {
            Err(_) => panic!(
                "{context}: timed out after {timeout:?} waiting for a WS \
                 {event_type:?} message containing {must_contain:?}; seen: {seen:?}"
            ),
            Ok(None) => panic!(
                "{context}: WS stream ended while waiting for {event_type:?} \
                 containing {must_contain:?}; seen: {seen:?}"
            ),
            Ok(Some(text)) => text,
        };
        if text.is_empty() {
            // Skipped control frame.
            continue;
        }
        let is_match = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v.get("type").and_then(Value::as_str).map(str::to_owned))
            .as_deref()
            == Some(event_type)
            && must_contain.iter().all(|needle| text.contains(needle));
        seen.push(text.clone());
        if is_match {
            return text;
        }
    }
}

// ---------------------------------------------------------------------------
// 1. chat_partial arrives before the chat POST completes
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ws_receives_chat_partial_before_reply() {
    let h = spawn_harness(true).await;
    let project_id = create_project_ok(&h).await;

    // Connect FIRST so every broadcast for this chat lands on this socket.
    let mut ws = connect_ws_ok(
        &h.ws_url,
        &h.cookie,
        "ws_receives_chat_partial_before_reply",
    )
    .await;

    // Spawn the chat POST in a background task; record the exact moment
    // its response completes so we can prove the partial arrived first.
    let chat_completed = Arc::new(AtomicBool::new(false));
    let chat_completed_in_task = chat_completed.clone();
    let post_url = format!(
        "{}/api/projects/{project_id}/coordinator-chat",
        h.base_url
    );
    let cookie = h.cookie.clone();
    let chat_handle = tokio::spawn(async move {
        let client = reqwest::Client::new();
        let response = client
            .post(&post_url)
            .header("Cookie", &cookie)
            .json(&json!({ "message": USER_MESSAGE }))
            .send()
            .await
            .expect("coordinator-chat request should be sent");
        let status = response.status().as_u16();
        let text = response
            .text()
            .await
            .expect("coordinator-chat response body should be readable");
        chat_completed_in_task.store(true, Ordering::SeqCst);
        let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        (status, body)
    });

    // Read WS messages (timeout-guarded) until a chat_partial carrying
    // the partial assistant text shows up.
    let context = "ws_receives_chat_partial_before_reply";
    let deadline = Instant::now() + WS_WAIT_TIMEOUT;
    let mut seen: Vec<String> = Vec::new();
    let mut partial_message: Option<String> = None;
    let mut post_completed_at_partial = true;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let next = tokio::time::timeout(
            remaining,
            next_ws_text(&mut ws, context, &seen),
        )
        .await;
        let text = match next {
            Err(_) => break,
            Ok(None) => panic!(
                "{context}: WS stream ended while waiting for chat_partial; seen: {seen:?}"
            ),
            Ok(Some(text)) => text,
        };
        if text.is_empty() {
            continue;
        }
        let parsed: Option<Value> = serde_json::from_str(&text).ok();
        let is_partial = parsed
            .as_ref()
            .and_then(|v| v.get("type").and_then(Value::as_str))
            == Some("chat_partial")
            && text.contains("Working on it");
        seen.push(text.clone());
        if is_partial {
            post_completed_at_partial = chat_completed.load(Ordering::SeqCst);
            partial_message = Some(text);
            break;
        }
        if chat_completed.load(Ordering::SeqCst) && seen.len() > 1 {
            // The POST already finished and we have drained past its
            // completion events; keep waiting until the deadline only if
            // no partial ever arrives (the assert below reports it).
        }
    }

    let partial = partial_message.unwrap_or_else(|| {
        panic!(
            "{context}: timed out after {WS_WAIT_TIMEOUT:?} waiting for a WS \
             chat_partial message containing \"Working on it\" before the \
             coordinator-chat POST completed (post_completed={}); seen: {seen:?}",
            chat_completed.load(Ordering::SeqCst)
        )
    });
    assert!(
        !post_completed_at_partial,
        "{context}: chat_partial containing \"Working on it\" should arrive \
         BEFORE the coordinator-chat POST completes, but the POST had \
         already completed when it was received; partial: {partial}; seen: {seen:?}"
    );

    // Contract shape: project_id, session_id and the current new
    // assistant text.
    let partial_value: Value = serde_json::from_str(&partial)
        .unwrap_or_else(|err| panic!("chat_partial should be JSON ({err}): {partial}"));
    assert_eq!(
        partial_value["type"],
        json!("chat_partial"),
        "event type should be chat_partial, got: {partial}"
    );
    assert_eq!(
        partial_value["project_id"],
        json!(project_id),
        "chat_partial should carry the project_id, got: {partial}"
    );
    assert!(
        partial_value["session_id"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "chat_partial should carry a non-empty session_id, got: {partial}"
    );
    assert!(
        partial_value["text"]
            .as_str()
            .is_some_and(|t| t.contains("Working on it")),
        "chat_partial should carry the current new assistant text \
         containing \"Working on it\" in its \"text\" field, got: {partial}"
    );

    // Then the POST itself completes successfully with the FULL reply
    // (the partial text must not be treated as the final reply).
    let (status, body) = tokio::time::timeout(POST_WAIT_TIMEOUT, chat_handle)
        .await
        .unwrap_or_else(|_| {
            panic!(
                "{context}: coordinator-chat POST should complete within \
                 {POST_WAIT_TIMEOUT:?} after the chat_partial; seen: {seen:?}"
            )
        })
        .expect("coordinator-chat background task should not panic");
    assert_eq!(
        status, 200,
        "{context}: coordinator-chat POST should return 200 after streaming, \
         got status {status} body: {body}"
    );
    assert!(
        body["reply"]
            .as_str()
            .is_some_and(|r| r.contains("Moved it")),
        "{context}: final reply should be the full text containing \
         \"Moved it\", got body: {body}"
    );
}

// ---------------------------------------------------------------------------
// 2. chat_message broadcast when messages are persisted
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ws_receives_chat_message_event() {
    let h = spawn_harness(true).await;
    let project_id = create_project_ok(&h).await;

    // Connect FIRST so the persisted-message events land on this socket.
    let mut ws = connect_ws_ok(
        &h.ws_url,
        &h.cookie,
        "ws_receives_chat_message_event",
    )
    .await;

    let (status, body) = tokio::time::timeout(
        POST_WAIT_TIMEOUT,
        rest_json(
            &h,
            reqwest::Method::POST,
            &format!("/api/projects/{project_id}/coordinator-chat"),
            Some(&h.cookie),
            Some(&json!({ "message": USER_MESSAGE })),
        ),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "ws_receives_chat_message_event: coordinator-chat POST should \
             complete within {POST_WAIT_TIMEOUT:?} against the delayed fake"
        )
    });
    assert_eq!(
        status, 200,
        "coordinator-chat POST should succeed (200), got status {status} body: {body}"
    );
    assert!(
        body["session_id"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "coordinator-chat response should carry a session_id, got: {body}"
    );
    let session_id = body["session_id"]
        .as_str()
        .expect("session_id should be a string")
        .to_owned();

    let message = wait_for_ws_event(
        &mut ws,
        "chat_message",
        &[project_id.as_str()],
        WS_WAIT_TIMEOUT,
        "ws_receives_chat_message_event: after coordinator-chat POST",
    )
    .await;
    let value: Value = serde_json::from_str(&message)
        .unwrap_or_else(|err| panic!("chat_message should be JSON ({err}): {message}"));
    assert_eq!(
        value["type"],
        json!("chat_message"),
        "event type should be chat_message, got: {message}"
    );
    assert_eq!(
        value["project_id"],
        json!(project_id),
        "chat_message should carry the project_id, got: {message}"
    );
    assert_eq!(
        value["session_id"],
        json!(session_id),
        "chat_message should carry the chat session_id {session_id:?}, got: {message}"
    );
}

// ---------------------------------------------------------------------------
// 3. Frontend hooks in app.js (no auth needed for the asset itself)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn frontend_hooks() {
    let h = spawn_harness(false).await;

    let response = h
        .client
        .get(format!("{}/app.js", h.base_url))
        .send()
        .await
        .expect("GET /app.js should be sent");
    let status = response.status();
    let text = response
        .text()
        .await
        .expect("GET /app.js body should be readable");
    assert!(
        status.is_success(),
        "GET /app.js should succeed, got status {status}"
    );

    for token in ["chat_partial", "chat_message", "optimistic"] {
        assert!(
            text.contains(token),
            "app.js should contain {token:?} (coordinator-chat live-update \
             frontend hook: optimistic append + chat_partial/chat_message \
             handling); first 500 chars: {}",
            text.chars().take(500).collect::<String>()
        );
    }
}
