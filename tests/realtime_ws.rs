//! RED-phase tests for the realtime WebSocket feature.
//!
//! Contract under test (future implementation):
//! - `GET /api/ws`: session-authenticated WebSocket upgrade.
//!   Unauthenticated handshake -> HTTP 401.
//! - Server publishes JSON text events
//!   `{"type":"board_changed","project_id":"...","card_id":"..."|null}`
//!   on board mutations (card create/patch/delete, comment
//!   create/delete/send, agent create/patch/delete/import, project
//!   create/sync), coordinator tick transitions (at least once per
//!   affected project per tick when dispatched/accepted/completed/
//!   failed > 0), chat action application, and
//!   approve/retry/interrupt/request-changes.
//! - Frontend `app.js` contains "WebSocket", "/api/ws", "board_changed".
//! - Slow/dead clients must not block mutations (broadcast lag is OK).
//!
//! Harness: a REAL server (`TcpListener` + `axum::serve`) so the WS
//! upgrade goes over a socket; REST calls via reqwest; auth via the
//! real bootstrap endpoint's `session=` cookie.

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::StreamExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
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
const FAKE_SESSION_ID: &str = "ses_1";

const WS_TIMEOUT: Duration = Duration::from_secs(5);
const WS_DRAIN_QUIET: Duration = Duration::from_millis(400);

type WsStream = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

// ---------------------------------------------------------------------------
// Temp dirs / DB
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-realtime-ws-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-realtime-ws-root-{}",
        Uuid::new_v4()
    ));
    std::fs::create_dir_all(&root).expect("project root should be creatable");
    std::fs::canonicalize(&root).expect("project root should canonicalize")
}

fn project_dir(root: &Path, name: &str) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).expect("project dir should be creatable");
    std::fs::canonicalize(&dir).expect("project dir should canonicalize")
}

// ---------------------------------------------------------------------------
// Minimal fake OpenCode (real v2 shapes, lenient 200s that just record)
// ---------------------------------------------------------------------------

#[allow(dead_code)]
struct FakeState {
    calls: Vec<String>,
    active: HashSet<String>,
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

/// Real shape: `POST /api/session` -> `{"data": {"id": "ses_1"}}`, and the
/// new session becomes active.
async fn fake_create_session(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls
            .push(format!("POST /api/session {}", body_text(&body)));
        st.active.insert(FAKE_SESSION_ID.to_owned());
    }
    Ok(Json(json!({ "data": { "id": FAKE_SESSION_ID } })))
}

async fn fake_session_agent(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!(
            "POST /api/session/{id}/agent {}",
            body_text(&body)
        ));
    }
    Ok(Json(json!({ "data": {} })))
}

async fn fake_session_model(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!(
            "POST /api/session/{id}/model {}",
            body_text(&body)
        ));
    }
    Ok(Json(json!({ "data": {} })))
}

async fn fake_session_prompt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!(
            "POST /api/session/{id}/prompt {}",
            body_text(&body)
        ));
    }
    Ok(Json(json!({ "data": {} })))
}

/// Real shape: `GET /api/session/active` ->
/// `{"data": {"ses_1": {"type": "running"}}}` for active sessions.
async fn fake_session_active(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let ids: Vec<String> = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push("GET /api/session/active ".to_owned());
        let mut ids: Vec<String> = st.active.iter().cloned().collect();
        ids.sort();
        ids
    };
    let mut map = serde_json::Map::new();
    for id in ids {
        map.insert(id, json!({ "type": "running" }));
    }
    Ok(Json(json!({ "data": Value::Object(map) })))
}

async fn fake_project(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push("GET /api/project ".to_owned());
    }
    Ok(Json(json!([])))
}

async fn fake_worktree(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls
            .push(format!("POST /api/worktree {}", body_text(&body)));
    }
    Ok(Json(json!({ "directory": "/tmp/opencode-board-realtime-ws-worktree" })))
}

async fn spawn_fake_opencode() -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        calls: Vec::new(),
        active: HashSet::new(),
    }));
    let app = Router::new()
        .route("/api/session", post(fake_create_session))
        .route("/api/session/active", get(fake_session_active))
        .route("/api/session/{id}/agent", post(fake_session_agent))
        .route("/api/session/{id}/model", post(fake_session_model))
        .route("/api/session/{id}/prompt", post(fake_session_prompt))
        .route("/api/worktree", post(fake_worktree))
        .route("/api/project", get(fake_project))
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

#[allow(dead_code)]
struct Harness {
    base_url: String,
    ws_url: String,
    client: reqwest::Client,
    cookie: String,
    root: PathBuf,
    dir: PathBuf,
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

async fn post_json_ok(
    h: &Harness,
    uri: &str,
    payload: &Value,
    expected: u16,
    what: &str,
) -> Value {
    let (status, body) = rest_json(
        h,
        reqwest::Method::POST,
        uri,
        Some(&h.cookie),
        Some(payload),
    )
    .await;
    assert_eq!(
        status, expected,
        "{what} should succeed with {expected}, got status {status} body: {body}"
    );
    body
}

async fn create_project_ok(h: &Harness) -> String {
    let project = post_json_ok(
        h,
        "/api/projects",
        &json!({ "name": "Alpha", "directory": h.dir.display().to_string() }),
        201,
        "create project",
    )
    .await;
    project["id"]
        .as_str()
        .unwrap_or_else(|| panic!("project should have a string id, got: {project}"))
        .to_owned()
}

async fn create_card_ok(h: &Harness, project_id: &str, title: &str) -> String {
    let card = post_json_ok(
        h,
        "/api/cards",
        &json!({
            "project_id": project_id,
            "title": title,
            "description": format!("{title} description"),
        }),
        201,
        "create card",
    )
    .await;
    card["id"]
        .as_str()
        .unwrap_or_else(|| panic!("card should have a string id, got: {card}"))
        .to_owned()
}

async fn get_board_ok(h: &Harness, project_id: &str) -> Value {
    let (status, body) = rest_json(
        h,
        reqwest::Method::GET,
        &format!("/api/projects/{project_id}/board"),
        Some(&h.cookie),
        None,
    )
    .await;
    assert_eq!(
        status, 200,
        "get board should succeed (200), got status {status} body: {body}"
    );
    body
}

fn list_id_by_kind(board: &Value, kind: &str) -> String {
    let lists = board["lists"]
        .as_array()
        .unwrap_or_else(|| panic!("board.lists should be an array, got: {board}"));
    lists
        .iter()
        .find(|list| list["kind"].as_str() == Some(kind))
        .unwrap_or_else(|| panic!("board should have a {kind} list, got: {board}"))["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{kind} list should have a string id, got: {board}"))
        .to_owned()
}

/// Create a card and PATCH it into the Ready list; returns the card id.
async fn create_ready_card_ok(h: &Harness, project_id: &str, title: &str) -> String {
    let card_id = create_card_ok(h, project_id, title).await;
    let ready_id = list_id_by_kind(&get_board_ok(h, project_id).await, "ready");
    let (status, body) = rest_json(
        h,
        reqwest::Method::PATCH,
        &format!("/api/cards/{card_id}"),
        Some(&h.cookie),
        Some(&json!({ "list_id": ready_id })),
    )
    .await;
    assert_eq!(
        status, 200,
        "moving card to Ready should succeed (200), got status {status} body: {body}"
    );
    card_id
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

/// Read WS text messages until one contains "board_changed" and every
/// string in `must_contain`; fails after a single 5s deadline. Non-text
/// frames (ping/pong) are skipped. Panic messages carry the context and
/// every message seen so far.
async fn wait_for_board_changed(
    ws: &mut WsStream,
    must_contain: &[&str],
    context: &str,
) -> String {
    let deadline = Instant::now() + WS_TIMEOUT;
    let mut seen: Vec<String> = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            panic!(
                "{context}: timed out after {WS_TIMEOUT:?} waiting for a WS \
                 board_changed message containing {must_contain:?}; seen: {seen:?}"
            );
        }
        let next = tokio::time::timeout(remaining, ws.next())
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "{context}: timed out after {WS_TIMEOUT:?} waiting for a WS \
                     board_changed message containing {must_contain:?}; seen: {seen:?}"
                )
            });

        let text = match next {
            None => panic!(
                "{context}: WS stream ended while waiting for board_changed \
                 containing {must_contain:?}; seen: {seen:?}"
            ),
            Some(Err(err)) => panic!(
                "{context}: WS stream error while waiting for board_changed \
                 containing {must_contain:?}: {err:?}; seen: {seen:?}"
            ),
            Some(Ok(Message::Text(text))) => text.as_str().to_owned(),
            Some(Ok(Message::Binary(bytes))) => String::from_utf8_lossy(&bytes).into_owned(),
            Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => {
                continue;
            }
            Some(Ok(Message::Close(frame))) => panic!(
                "{context}: WS closed while waiting for board_changed containing \
                 {must_contain:?}: {frame:?}; seen: {seen:?}"
            ),
        };

        let is_match = text.contains("board_changed")
            && must_contain.iter().all(|needle| text.contains(needle));
        seen.push(text.clone());
        if is_match {
            return text;
        }
    }
}

/// Discard whatever is already queued on the socket: keep reading until
/// no message arrives for a short quiet window.
async fn drain_ws(ws: &mut WsStream) {
    loop {
        match tokio::time::timeout(WS_DRAIN_QUIET, ws.next()).await {
            Ok(Some(Ok(_))) => continue,
            Ok(_) => break,
            Err(_) => break,
        }
    }
}

// ---------------------------------------------------------------------------
// 1. Unauthenticated handshake -> HTTP 401
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unauthenticated_ws_rejected_401() {
    let h = spawn_harness(false).await;

    match connect_ws_raw(&h.ws_url, None).await {
        Ok(_) => panic!(
            "unauthenticated WS handshake to {} should be rejected with HTTP 401, \
             but it succeeded",
            h.ws_url
        ),
        Err(err) => {
            let status = match &err {
                WsError::Http(response) => Some(response.status()),
                _ => None,
            };
            assert_eq!(
                status.map(|s| s.as_u16()),
                Some(401),
                "unauthenticated WS handshake should fail with HTTP 401, \
                 got error: {err:?} with HTTP status: {status:?}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// 2. board_changed on card create
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ws_receives_board_changed_on_card_create() {
    let h = spawn_harness(false).await;

    // Connect FIRST so the publish on create lands on this socket.
    let mut ws = connect_ws_ok(
        &h.ws_url,
        &h.cookie,
        "ws_receives_board_changed_on_card_create",
    )
    .await;

    let project_id = create_project_ok(&h).await;
    let _card_id = create_card_ok(&h, &project_id, "Realtime card").await;

    let message = wait_for_board_changed(
        &mut ws,
        &[project_id.as_str()],
        "ws_receives_board_changed_on_card_create: after card create",
    )
    .await;
    assert!(
        message.contains("board_changed"),
        "WS message after card create should contain \"board_changed\", got: {message}"
    );
    assert!(
        message.contains(&project_id),
        "WS message after card create should contain project_id {project_id:?}, got: {message}"
    );
}

// ---------------------------------------------------------------------------
// 3. board_changed on card move (PATCH list_id)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ws_receives_board_changed_on_card_move() {
    let h = spawn_harness(false).await;

    let mut ws = connect_ws_ok(
        &h.ws_url,
        &h.cookie,
        "ws_receives_board_changed_on_card_move",
    )
    .await;

    let project_id = create_project_ok(&h).await;
    let card_id = create_card_ok(&h, &project_id, "Movable card").await;
    let ready_id = list_id_by_kind(&get_board_ok(&h, &project_id).await, "ready");

    // Drain the project/card-create events so the next matching message
    // is the move's.
    drain_ws(&mut ws).await;

    let (status, body) = rest_json(
        &h,
        reqwest::Method::PATCH,
        &format!("/api/cards/{card_id}"),
        Some(&h.cookie),
        Some(&json!({ "list_id": ready_id })),
    )
    .await;
    assert_eq!(
        status, 200,
        "PATCH card into Ready should succeed (200), got status {status} body: {body}"
    );

    let message = wait_for_board_changed(
        &mut ws,
        &[card_id.as_str()],
        "ws_receives_board_changed_on_card_move: after PATCH move to Ready",
    )
    .await;
    assert!(
        message.contains("board_changed"),
        "WS message after card move should contain \"board_changed\", got: {message}"
    );
    assert!(
        message.contains(&card_id),
        "WS message after card move should contain card_id {card_id:?}, got: {message}"
    );
}

// ---------------------------------------------------------------------------
// 4. board_changed on coordinator tick (dispatch against the fake)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ws_receives_event_on_coordinator_tick() {
    let h = spawn_harness(true).await;

    let project_id = create_project_ok(&h).await;

    let _agent = post_json_ok(
        &h,
        &format!("/api/projects/{project_id}/agents"),
        &json!({
            "slug": "fast-coder",
            "description": "Fast coder",
            "provider_id": "opencode-go",
            "model_id": "deepseek-v4.1-flash",
            "variant": "high",
            "max_concurrent": 2,
        }),
        201,
        "create agent",
    )
    .await;

    // Ready card BEFORE connecting, so only the tick can publish now.
    let _card_id = create_ready_card_ok(&h, &project_id, "Tick me").await;

    let mut ws = connect_ws_ok(
        &h.ws_url,
        &h.cookie,
        "ws_receives_event_on_coordinator_tick",
    )
    .await;

    let (_status, tick_body) = rest_json(
        &h,
        reqwest::Method::POST,
        "/api/coordinator/tick",
        Some(&h.cookie),
        Some(&json!({})),
    )
    .await;
    assert_eq!(
        _status, 200,
        "coordinator tick should succeed (200), got status {_status} body: {tick_body}"
    );

    // Any board_changed naming this project within 5s satisfies the
    // contract (the tick dispatches the Ready card via the fake).
    let message = wait_for_board_changed(
        &mut ws,
        &[project_id.as_str()],
        "ws_receives_event_on_coordinator_tick: after POST /api/coordinator/tick",
    )
    .await;
    assert!(
        message.contains("board_changed"),
        "WS message after coordinator tick should contain \"board_changed\", got: {message}"
    );
    assert!(
        message.contains(&project_id),
        "WS message after coordinator tick should contain project_id {project_id:?}, got: {message}"
    );
}

// ---------------------------------------------------------------------------
// 5. Frontend hooks in app.js (no auth needed)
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

    for token in ["WebSocket", "/api/ws", "board_changed"] {
        assert!(
            text.contains(token),
            "app.js should contain {token:?} (frontend realtime WS hook); \
             first 500 chars: {}",
            text.chars().take(500).collect::<String>()
        );
    }
}
