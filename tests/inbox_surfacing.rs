//! RED-phase tests for live inbox surfacing (permissions / agent questions).
//!
//! Context: permission/question DETECTION already exists server-side (a
//! tick posts outcome comments and sets `permission_pending`; questions
//! move cards to Blocked; the inboxes load at init and on manual refresh
//! / reply actions). But the WS handler `handleBoardChanged` in
//! `static/app.js` reloads only board/status/comments — it never calls
//! `loadPermissions()` / `loadQuestions()` — and there are no header
//! count badges. So a permission/question that appears while the page is
//! open is invisible until a manual refresh.
//!
//! Contract under test (future implementation):
//! - Frontend `handleBoardChanged` (the debounced WS handler) also calls
//!   `loadPermissions()` and `loadQuestions()`.
//! - Header/sidebar badges: `index.html` contains elements
//!   `id="permissions-count-badge"` and `id="questions-count-badge"`
//!   (hidden when zero); `loadPermissions` / `loadQuestions` update their
//!   `textContent` to the pending count and toggle `hidden`
//!   (hidden iff count == 0).
//! - Backend (verify existing — GUARD, may already pass): a coordinator
//!   tick that transitions a card to `permission_pending` publishes
//!   `board_changed` for that project.
//!
//! Test 1 counting note: the bare substring `loadPermissions()` also
//! matches the definition `async function loadPermissions() {`, so the
//! spec's ">= 3 occurrences (init, WS handler, reply-action reload)" is
//! asserted here as >= 3 CALL sites (total occurrences minus the
//! definition), which is the same threshold without counting the
//! definition as a call. Today there are 2 call sites (init + reply).
//!
//! Test 3 harness: real server (`TcpListener` + `axum::serve`, copied
//! from `tests/realtime_ws.rs`) so the WS upgrade goes over a socket;
//! fake OpenCode merged from `tests/realtime_ws.rs` (lenient
//! session/agent/model/prompt) + `tests/permission_stuck.rs`
//! (`GET /api/permission/request` returning `{"data": [...]}`).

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

const WS_TIMEOUT: Duration = Duration::from_secs(8);
const WS_DRAIN_QUIET: Duration = Duration::from_millis(400);

type WsStream = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

// ---------------------------------------------------------------------------
// Temp dirs / DB
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-inbox-surfacing-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-inbox-surfacing-root-{}",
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
// FAKE OpenCode: realtime_ws lenient session endpoints + permission request
// ---------------------------------------------------------------------------

#[allow(dead_code)]
struct FakeState {
    calls: Vec<String>,
    active: HashSet<String>,
    permissions: Vec<Value>,
    session_counter: u32,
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

/// Real shape: `POST /api/session` -> `{"data": {"id": "ses_N"}}`, and the
/// new session becomes active.
async fn fake_create_session(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let id = {
        let mut st = state.lock().expect("fake state lock");
        st.calls
            .push(format!("POST /api/session {}", body_text(&body)));
        st.session_counter += 1;
        let id = format!("ses_{}", st.session_counter);
        st.active.insert(id.clone());
        id
    };
    Ok(Json(json!({ "data": { "id": id, "projectID": "oc-1" } })))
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

async fn fake_session_messages(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!("GET /api/session/{id}/message "));
    }
    // Empty transcript: no assistant text, so no fast-finish probe fires.
    Ok(Json(json!({ "data": [] })))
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
    Ok(Json(json!({ "directory": "/tmp/opencode-board-inbox-surfacing-worktree" })))
}

/// Real shape (see tests/permission_stuck.rs):
/// `GET /api/permission/request` -> `{"data": [{"id","sessionID","action","resource"}]}`.
async fn fake_permission_request(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let permissions = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push("GET /api/permission/request ".to_owned());
        st.permissions.clone()
    };
    Ok(Json(json!({ "data": permissions })))
}

/// Empty pending-question endpoints, so tick question-detection sees none
/// (failures there are tolerated by the server, but 200-empty is cleaner).
async fn fake_empty_list(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push("GET empty-list ".to_owned());
    }
    Ok(Json(json!({ "data": [] })))
}

async fn spawn_fake_opencode() -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        calls: Vec::new(),
        active: HashSet::new(),
        permissions: Vec::new(),
        session_counter: 0,
    }));
    let app = Router::new()
        .route("/api/session", post(fake_create_session))
        .route("/api/session/active", get(fake_session_active))
        .route("/api/session/{id}/agent", post(fake_session_agent))
        .route("/api/session/{id}/model", post(fake_session_model))
        .route("/api/session/{id}/prompt", post(fake_session_prompt))
        .route("/api/session/{id}/message", get(fake_session_messages))
        .route("/api/session/{id}/form", get(fake_empty_list))
        .route("/api/worktree", post(fake_worktree))
        .route("/api/project", get(fake_project))
        .route("/api/permission/request", get(fake_permission_request))
        .route("/api/form", get(fake_empty_list))
        .route("/api/question/request", get(fake_empty_list))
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

/// Unauthenticated GET returning raw text (for /, /app.js).
async fn get_text(h: &Harness, uri: &str) -> (u16, String) {
    let response = h
        .client
        .get(format!("{}{uri}", h.base_url))
        .send()
        .await
        .unwrap_or_else(|err| panic!("GET {uri} should be sent: {err}"));
    let status = response.status().as_u16();
    let text = response
        .text()
        .await
        .unwrap_or_else(|err| panic!("GET {uri} body should be readable: {err}"));
    (status, text)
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
    let card_id = card["id"]
        .as_str()
        .unwrap_or_else(|| panic!("card should have a string id, got: {card}"))
        .to_owned();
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

async fn get_card_ok(h: &Harness, card_id: &str) -> Value {
    let (status, body) = rest_json(
        h,
        reqwest::Method::GET,
        &format!("/api/cards/{card_id}"),
        Some(&h.cookie),
        None,
    )
    .await;
    assert_eq!(
        status, 200,
        "get card should succeed (200), got status {status} body: {body}"
    );
    body
}

async fn tick_ok(h: &Harness, what: &str) -> Value {
    let (status, body) = rest_json(
        h,
        reqwest::Method::POST,
        "/api/coordinator/tick",
        Some(&h.cookie),
        Some(&json!({})),
    )
    .await;
    assert_eq!(
        status, 200,
        "{what} should succeed (200), got status {status} body: {body}"
    );
    body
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
/// string in `must_contain`; fails after `timeout`. Non-text frames
/// (ping/pong) are skipped. Panic messages carry the context and every
/// message seen so far.
async fn wait_for_board_changed(
    ws: &mut WsStream,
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
                 board_changed message containing {must_contain:?}; seen: {seen:?}"
            );
        }
        let next = tokio::time::timeout(remaining, ws.next())
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "{context}: timed out after {timeout:?} waiting for a WS \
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
// 1. Frontend WS handler reloads the inboxes
// ---------------------------------------------------------------------------

#[tokio::test]
async fn frontend_ws_handler_reloads_inboxes() {
    let h = spawn_harness(false).await;

    let (status, body) = get_text(&h, "/app.js").await;
    assert_eq!(
        status, 200,
        "GET /app.js should succeed (200), got status {status}; first 500 chars: {}",
        body.chars().take(500).collect::<String>()
    );

    // Call sites of loadPermissions(): occurrences of "loadPermissions()"
    // minus the definition "async function loadPermissions() {". Expected
    // >= 3: init, handleBoardChanged (WS handler), reply-action reload.
    // Today only init + reply reload exist (2 call sites) — the WS
    // handler does not reload the inboxes yet.
    let perm_total = body.matches("loadPermissions()").count();
    let perm_defs = body.matches("function loadPermissions()").count();
    let perm_calls = perm_total.saturating_sub(perm_defs);
    assert!(
        perm_calls >= 3,
        "app.js should CALL loadPermissions() at >= 3 sites (init, WS \
         handleBoardChanged handler, reply-action reload); found {perm_calls} \
         call site(s) (total \"loadPermissions()\" occurrences: {perm_total}, \
         definitions: {perm_defs})"
    );

    let ques_total = body.matches("loadQuestions()").count();
    let ques_defs = body.matches("function loadQuestions()").count();
    let ques_calls = ques_total.saturating_sub(ques_defs);
    assert!(
        ques_calls >= 3,
        "app.js should CALL loadQuestions() at >= 3 sites (init, WS \
         handleBoardChanged handler, reply-action reload); found {ques_calls} \
         call site(s) (total \"loadQuestions()\" occurrences: {ques_total}, \
         definitions: {ques_defs})"
    );
}

// ---------------------------------------------------------------------------
// 2. Header/sidebar count badges
// ---------------------------------------------------------------------------

#[tokio::test]
async fn frontend_count_badges() {
    let h = spawn_harness(false).await;

    let (status, index_body) = get_text(&h, "/").await;
    assert_eq!(
        status, 200,
        "GET / should succeed (200), got status {status}; first 500 chars: {}",
        index_body.chars().take(500).collect::<String>()
    );

    let missing_index: Vec<&str> = [
        "id=\"permissions-count-badge\"",
        "id=\"questions-count-badge\"",
    ]
    .iter()
    .copied()
    .filter(|needle| !index_body.contains(needle))
    .collect();
    assert!(
        missing_index.is_empty(),
        "index.html (GET /) should contain header/sidebar count badge elements \
         id=\"permissions-count-badge\" and id=\"questions-count-badge\" \
         (hidden when zero); missing: {missing_index:?}"
    );

    let (status, app_body) = get_text(&h, "/app.js").await;
    assert_eq!(
        status, 200,
        "GET /app.js should succeed (200), got status {status}; first 500 chars: {}",
        app_body.chars().take(500).collect::<String>()
    );

    // loadPermissions/loadQuestions must reference the badge ids so they
    // can update textContent to the pending count and toggle `hidden`
    // (hidden iff count == 0).
    let missing_app: Vec<&str> = ["permissions-count-badge", "questions-count-badge"]
        .iter()
        .copied()
        .filter(|needle| !app_body.contains(needle))
        .collect();
    assert!(
        missing_app.is_empty(),
        "app.js should contain \"permissions-count-badge\" and \
         \"questions-count-badge\" (loadPermissions/loadQuestions update \
         their textContent and hidden state); missing: {missing_app:?}"
    );
}

// ---------------------------------------------------------------------------
// 3. Backend guard: permission-pending tick publishes board_changed
// ---------------------------------------------------------------------------

#[tokio::test]
async fn backend_tick_permission_publishes_board_changed() {
    let ctx = "backend_tick_permission_publishes_board_changed";
    let h = spawn_harness(true).await;
    let fake = h
        .fake
        .clone()
        .unwrap_or_else(|| panic!("{ctx}: harness should have a fake OpenCode"));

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

    // Ready card BEFORE connecting, so only ticks can publish now.
    let card_id = create_ready_card_ok(&h, &project_id, "Permission inbox card").await;

    // Connect WS first (authed), before any tick.
    let mut ws = connect_ws_ok(&h.ws_url, &h.cookie, ctx).await;

    // Tick 1: dispatch the Ready card (session created in the fake).
    let tick1 = tick_ok(&h, "tick1 (dispatch)").await;
    assert_eq!(
        tick1["dispatched"],
        json!(1),
        "{ctx}: tick1 should dispatch 1 card, got: {tick1}"
    );

    let card = get_card_ok(&h, &card_id).await;
    let session_id = card["session_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| panic!("{ctx}: dispatched card should have a session_id, got: {card}"))
        .to_owned();
    assert_eq!(
        card["permission_pending"],
        json!(false),
        "{ctx}: precondition — card should not be permission_pending before \
         the fake reports a permission, got card: {card}"
    );

    // Fake now reports a pending permission for the dispatched session.
    {
        let mut st = fake.lock().expect("fake state lock");
        st.permissions = vec![json!({
            "id": "perm-inbox-1",
            "sessionID": session_id,
            "action": "shell",
            "resource": "git push *",
        })];
    }

    // Discard tick1's dispatch publish so the next matching message is
    // the one from tick2.
    drain_ws(&mut ws).await;

    // Tick 2: accept (session active) + permission detect for the card.
    let _tick2 = tick_ok(&h, "tick2 (accept+permission detect)").await;

    // Precondition for the WS assertion: tick2 actually transitioned the
    // card to permission_pending for this request.
    let card = get_card_ok(&h, &card_id).await;
    assert_eq!(
        card["permission_pending"],
        json!(true),
        "{ctx}: card should be permission_pending after tick2, got card: {card}"
    );
    assert_eq!(
        card["permission_request_id"],
        json!("perm-inbox-1"),
        "{ctx}: card permission_request_id should be \"perm-inbox-1\" after \
         tick2, got card: {card}"
    );

    // The tick that transitioned the card publishes board_changed for
    // this project (within 8s after tick2).
    let message = wait_for_board_changed(
        &mut ws,
        &[project_id.as_str()],
        WS_TIMEOUT,
        &format!("{ctx}: after tick2 (accept+permission detect)"),
    )
    .await;
    assert!(
        message.contains("board_changed"),
        "{ctx}: WS message after tick2 should contain \"board_changed\", got: {message}"
    );
    assert!(
        message.contains(&project_id),
        "{ctx}: WS message after tick2 should contain project_id {project_id:?}, got: {message}"
    );
}
