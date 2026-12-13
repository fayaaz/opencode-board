//! Tests for clearing the project coordinator chat.
//!
//! UPDATED CONTRACT (multiple coordinator sessions): "Clear chat" no
//! longer deletes history — it starts a NEW coordinator session.
//! - `DELETE /api/projects/{id}/coordinator-chat` (auth): unknown project
//!   404; unauth 401. Archives the current session (messages preserved,
//!   switchable via `.../coordinator-chat/sessions`) and activates a new
//!   empty one (provider/model/variant PRESERVED). Must NOT delete the
//!   upstream OpenCode session — it stays in OpenCode untouched (no
//!   `DELETE /api/session/{id}` call). The next chat creates a fresh
//!   upstream session in the new local session.
//!   200 `{"status":"new_session","messages_deleted":0,...}`. Idempotent
//!   on an already-empty session: clearing with no history (or a second
//!   consecutive clear) -> 200 `messages_deleted:0` reusing the empty
//!   session. Publishes WS `chat_message`/`board_changed`.
//! - `GET .../coordinator-chat/messages` after clear (active = new):
//!   `{"session_id":null,"messages":[]}` with the archived session still
//!   present in the `sessions` list.
//! - Next `POST .../coordinator-chat` creates a FRESH upstream session.
//! - Frontend: `index.html` has button
//!   `id="coordinator-chat-clear-btn"` relabelled "New session" plus the
//!   `#coordinator-chat-session-select` switcher; `app.js` contains
//!   `"coordinator-chat-clear-btn"` and calls the sessions endpoints
//!   then reloads chat history.
//!   (Session listing/switching itself is covered in
//!   `tests/coordinator_chat_sessions.rs`.)
//!
//! Fake OpenCode (extended from `tests/coordinator_chat.rs`):
//! - `POST /api/session` -> `{"data":{"id":"chat_ses_N"}}` (counter).
//! - `POST /api/session/{id}/agent` -> records body; 200 `{}`.
//! - `POST /api/session/{id}/model` -> records body; 200 `{}`.
//! - `POST /api/session/{id}/prompt {text}` -> records prompt, appends user
//!   msg, pops a queued reply as assistant msg; 200 `{"data":{}}`.
//! - `GET /api/session/{id}/message` -> `{"data":[{role,content:[...]}]}`.
//! - `DELETE /api/session/{id}` -> 204; records deleted session ids.

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
// base64("opencode:testpw") == "b3BlbmNvZGU6dGVzdHB3"
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";

// ---------------------------------------------------------------------------
// Temp dirs / DB (mirroring tests/coordinator_chat.rs)
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-chat-clear-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-chat-clear-root-{}",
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
// FAKE OpenCode server
// ---------------------------------------------------------------------------

struct FakeState {
    /// Queued assistant replies, popped front on each successful prompt.
    replies: VecDeque<String>,
    /// (role, text) messages in the fake session, in order.
    messages: Vec<(String, String)>,
    session_create_count: usize,
    session_counter: usize,
    /// `location.directory` recorded per session-create call.
    create_directories: Vec<String>,
    last_prompt_text: String,
    prompt_texts: Vec<String>,
    agent_bodies: Vec<String>,
    model_bodies: Vec<String>,
    /// Session ids passed to `DELETE /api/session/{id}`, in order.
    deleted_sessions: Vec<String>,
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

fn parse_body(raw: &str) -> Option<Value> {
    serde_json::from_str(raw).ok()
}

async fn fake_create_session(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    let directory = parse_body(&raw)
        .and_then(|v| {
            v.get("location")
                .and_then(|loc| loc.get("directory"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let mut st = state.lock().expect("fake state lock");
    st.session_create_count += 1;
    st.session_counter += 1;
    let n = st.session_counter;
    st.create_directories.push(directory);
    Ok(Json(json!({ "data": { "id": format!("chat_ses_{n}") } })))
}

async fn fake_session_agent(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    let mut st = state.lock().expect("fake state lock");
    st.agent_bodies.push(raw);
    Ok(Json(json!({})))
}

async fn fake_session_model(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    let mut st = state.lock().expect("fake state lock");
    st.model_bodies.push(raw);
    Ok(Json(json!({})))
}

async fn fake_session_prompt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    let text = parse_body(&raw)
        .and_then(|v| v.get("text").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default();
    let mut st = state.lock().expect("fake state lock");
    st.last_prompt_text = text.clone();
    st.prompt_texts.push(text.clone());
    st.messages.push(("user".to_owned(), text));
    if let Some(reply) = st.replies.pop_front() {
        st.messages.push(("assistant".to_owned(), reply));
    }
    Ok(Json(json!({ "data": {} })))
}

async fn fake_session_messages(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let st = state.lock().expect("fake state lock");
    let data: Vec<Value> = st
        .messages
        .iter()
        .map(|(role, text)| {
            json!({
                "role": role,
                "content": [{ "type": "text", "text": text }],
            })
        })
        .collect();
    Ok(Json(json!({ "data": data })))
}

async fn fake_delete_session(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<StatusCode, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mut st = state.lock().expect("fake state lock");
    st.deleted_sessions.push(id);
    Ok(StatusCode::NO_CONTENT)
}

async fn spawn_fake_opencode() -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        replies: VecDeque::new(),
        messages: Vec::new(),
        session_create_count: 0,
        session_counter: 0,
        create_directories: Vec::new(),
        last_prompt_text: String::new(),
        prompt_texts: Vec::new(),
        agent_bodies: Vec::new(),
        model_bodies: Vec::new(),
        deleted_sessions: Vec::new(),
    }));
    let app = Router::new()
        .route("/api/session", post(fake_create_session))
        .route("/api/session/{id}", delete(fake_delete_session))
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

fn queue_replies(fake: &Arc<Mutex<FakeState>>, replies: Vec<String>) {
    let mut st = fake.lock().expect("fake state lock");
    st.replies.extend(replies);
}

fn fake_session_create_count(fake: &Arc<Mutex<FakeState>>) -> usize {
    fake.lock().expect("fake state lock").session_create_count
}

fn fake_deleted_sessions(fake: &Arc<Mutex<FakeState>>) -> Vec<String> {
    fake.lock().expect("fake state lock").deleted_sessions.clone()
}

// ---------------------------------------------------------------------------
// App helpers (mirroring tests/coordinator_chat.rs)
// ---------------------------------------------------------------------------

async fn send(app: Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = app
        .oneshot(request)
        .await
        .expect("service should respond");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body should be readable")
        .to_bytes()
        .to_vec();
    (status, headers, bytes)
}

fn session_cookie_pair(headers: &HeaderMap) -> String {
    let raw = headers
        .get(header::SET_COOKIE)
        .expect("response should have a Set-Cookie header")
        .to_str()
        .expect("Set-Cookie should be valid UTF-8");
    raw.split(';')
        .map(str::trim)
        .find(|part| part.starts_with("session="))
        .expect("Set-Cookie should contain a session= cookie")
        .to_owned()
}

async fn request_json(
    app: Router,
    method: &str,
    uri: &str,
    cookie: Option<&str>,
    payload: Option<&Value>,
) -> (StatusCode, HeaderMap, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if payload.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    let body = match payload {
        Some(payload) => {
            Body::from(serde_json::to_string(payload).expect("payload should serialize"))
        }
        None => Body::empty(),
    };
    let request = builder.body(body).expect("request should build");
    let (status, headers, bytes) = send(app, request).await;
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, value)
}

async fn post_json(
    app: Router,
    uri: &str,
    payload: &Value,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "POST", uri, cookie, Some(payload)).await
}

async fn put_json(
    app: Router,
    uri: &str,
    payload: &Value,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "PUT", uri, cookie, Some(payload)).await
}

async fn delete_json(
    app: Router,
    uri: &str,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "DELETE", uri, cookie, None).await
}

async fn get_json(
    app: Router,
    uri: &str,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "GET", uri, cookie, None).await
}

async fn get_text(app: Router, uri: &str) -> (StatusCode, HeaderMap, String) {
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("request should build");
    let (status, headers, bytes) = send(app, request).await;
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

struct Setup {
    app: Router,
    cookie: String,
    root: PathBuf,
    dir: PathBuf,
    project_id: String,
    fake: Arc<Mutex<FakeState>>,
}

async fn setup() -> Setup {
    let root = temp_project_root();
    let dir = project_dir(&root, "alpha");
    let (fake_url, fake) = spawn_fake_opencode().await;

    let mut config = Config::for_test(&temp_database_url());
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    config.project_roots = vec![root.clone()];
    config.chat_reply_timeout_secs = 60;
    let app = build_app(config).await.expect("build_app should succeed");

    let (status, headers, body) = post_json(
        app.clone(),
        "/api/auth/bootstrap",
        &json!({ "email": EMAIL, "name": NAME, "password": PASSWORD }),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "bootstrap should succeed, got: {body}"
    );
    let cookie = session_cookie_pair(&headers);

    let (status, _h, project) = post_json(
        app.clone(),
        "/api/projects",
        &json!({ "name": "Alpha", "directory": dir.display().to_string() }),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create project should succeed, got: {project}"
    );
    let project_id = project["id"]
        .as_str()
        .unwrap_or_else(|| panic!("project should have a string id, got: {project}"))
        .to_owned();

    Setup {
        app,
        cookie,
        root,
        dir,
        project_id,
        fake,
    }
}

// ---------------------------------------------------------------------------
// Coordinator-chat helpers
// ---------------------------------------------------------------------------

async fn post_chat(s: &Setup, project_id: &str, message: &str) -> (StatusCode, Value) {
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/coordinator-chat"),
        &json!({ "message": message }),
        Some(&s.cookie),
    )
    .await;
    (status, body)
}

async fn post_chat_ok(s: &Setup, project_id: &str, message: &str) -> Value {
    let (status, body) = post_chat(s, project_id, message).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should succeed, got status {status} body: {body}"
    );
    body
}

async fn get_chat_messages_ok(s: &Setup, project_id: &str) -> Value {
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/coordinator-chat/messages"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "get coordinator-chat messages should succeed, got status {status} body: {body}"
    );
    body
}

async fn clear_chat(
    s: &Setup,
    project_id: &str,
    cookie: Option<&str>,
) -> (StatusCode, Value) {
    let (status, _h, body) = delete_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/coordinator-chat"),
        cookie,
    )
    .await;
    (status, body)
}

async fn clear_chat_ok(s: &Setup, project_id: &str) -> Value {
    let (status, body) = clear_chat(s, project_id, Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "DELETE coordinator-chat (clear) should succeed, got status {status} body: {body}"
    );
    assert_eq!(
        body["status"],
        json!("new_session"),
        "clear response should carry status \"new_session\" (clear now starts a new session), got: {body}"
    );
    body
}

fn session_id_of(body: &Value, what: &str) -> String {
    body["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{what} should have a string session_id, got: {body}"))
        .to_owned()
}

async fn put_settings_ok(s: &Setup, project_id: &str, payload: &Value) -> Value {
    let (status, _h, body) = put_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/coordinator-chat/settings"),
        payload,
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "PUT coordinator-chat settings should succeed, got status {status} body: {body}"
    );
    body
}

async fn get_settings_ok(s: &Setup, project_id: &str) -> Value {
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/coordinator-chat/settings"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET coordinator-chat settings should succeed, got status {status} body: {body}"
    );
    body
}

// ---------------------------------------------------------------------------
// 1. clear_empties_history_and_keeps_upstream_session
// ---------------------------------------------------------------------------

#[tokio::test]
async fn clear_empties_history_and_keeps_upstream_session() {
    let s = setup().await;
    queue_replies(&s.fake, vec!["hello reply".to_owned()]);

    let body = post_chat_ok(&s, &s.project_id, "hello coordinator").await;
    let chat_session_id = session_id_of(&body, "chat response");

    let cleared = clear_chat_ok(&s, &s.project_id).await;
    let deleted = cleared["messages_deleted"]
        .as_i64()
        .unwrap_or_else(|| panic!("clear response should have integer messages_deleted, got: {cleared}"));
    assert_eq!(
        deleted, 0,
        "clear-as-new-session must not delete any messages, got: {cleared}"
    );
    assert_eq!(
        cleared["previous_session_id"],
        json!(chat_session_id),
        "clear response should identify the archived upstream session, got: {cleared}"
    );

    let history = get_chat_messages_ok(&s, &s.project_id).await;
    assert_eq!(
        history["messages"],
        json!([]),
        "active (new) session messages should be empty after clear, got: {history}"
    );
    assert_eq!(
        history["session_id"],
        Value::Null,
        "session_id should be null after clear (new session has no upstream yet), got: {history}"
    );
    // ...but the archived session and its history are preserved.
    let archived = history["sessions"]
        .as_array()
        .expect("messages response should carry a sessions array")
        .iter()
        .find(|session| session["session_id"] == json!(chat_session_id))
        .unwrap_or_else(|| panic!("archived session {chat_session_id} should be listed after clear, got: {history}"));
    assert_eq!(
        archived["message_count"],
        json!(2),
        "archived session should keep its 2 messages, got: {archived}"
    );
    assert_eq!(
        archived["is_active"],
        json!(false),
        "archived session should no longer be active, got: {archived}"
    );

    // Amended contract: clear must NOT delete the upstream OpenCode
    // session — it stays in OpenCode untouched. Only the stored
    // reference is cleared (session_id null above), so the fake must
    // have recorded ZERO `DELETE /api/session/{id}` calls, in
    // particular none for the chat session {chat_session_id}.
    let deleted_sessions = fake_deleted_sessions(&s.fake);
    assert!(
        deleted_sessions.is_empty(),
        "clear must not DELETE any upstream session (chat session was {chat_session_id}), got deleted: {deleted_sessions:?}"
    );
}

// ---------------------------------------------------------------------------
// 2. next_chat_creates_fresh_session
// ---------------------------------------------------------------------------

#[tokio::test]
async fn next_chat_creates_fresh_session() {
    let s = setup().await;
    queue_replies(&s.fake, vec!["hello reply".to_owned()]);

    let first = post_chat_ok(&s, &s.project_id, "hello coordinator").await;
    let cleared_session_id = session_id_of(&first, "first chat response");
    let create_count_before_clear = fake_session_create_count(&s.fake);

    let _cleared = clear_chat_ok(&s, &s.project_id).await;

    queue_replies(&s.fake, vec!["fresh start".to_owned()]);
    let (status, body) = post_chat(&s, &s.project_id, "start over please").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "chat after clear should succeed, got status {status} body: {body}"
    );
    let reply = body["reply"]
        .as_str()
        .unwrap_or_else(|| panic!("response should have a string reply, got: {body}"));
    assert!(
        reply.contains("fresh start"),
        "reply should contain \"fresh start\", got: {reply}"
    );

    let fresh_session_id = session_id_of(&body, "chat-after-clear response");
    assert_ne!(
        fresh_session_id, cleared_session_id,
        "chat after clear should use a fresh session, not cleared session {cleared_session_id}"
    );
    assert!(
        fake_session_create_count(&s.fake) > create_count_before_clear,
        "session create count should increment after clear (before={create_count_before_clear}, now={})",
        fake_session_create_count(&s.fake)
    );
}

// ---------------------------------------------------------------------------
// 3. clear_preserves_model_settings
// ---------------------------------------------------------------------------

#[tokio::test]
async fn clear_preserves_model_settings() {
    let s = setup().await;

    let _settings = put_settings_ok(
        &s,
        &s.project_id,
        &json!({
            "provider_id": "anthropic",
            "model_id": "claude-sonnet-5",
            "variant": "high",
        }),
    )
    .await;

    queue_replies(&s.fake, vec!["hello reply".to_owned()]);
    let _chat = post_chat_ok(&s, &s.project_id, "hello coordinator").await;

    let _cleared = clear_chat_ok(&s, &s.project_id).await;

    let settings = get_settings_ok(&s, &s.project_id).await;
    assert_eq!(
        settings["provider_id"],
        json!("anthropic"),
        "provider_id should be preserved across clear, got: {settings}"
    );
    assert_eq!(
        settings["model_id"],
        json!("claude-sonnet-5"),
        "model_id should be preserved across clear, got: {settings}"
    );
    assert_eq!(
        settings["variant"],
        json!("high"),
        "variant should be preserved across clear, got: {settings}"
    );
}

// ---------------------------------------------------------------------------
// 4. clear_validation_and_idempotent
// ---------------------------------------------------------------------------

#[tokio::test]
async fn clear_validation_and_idempotent() {
    let s = setup().await;

    // Unknown project -> 404.
    let unknown_id = Uuid::new_v4().to_string();
    let (status, body) = clear_chat(&s, &unknown_id, Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "clear on unknown project should be 404, got status {status} body: {body}"
    );

    // Unauth -> 401.
    let (status, body) = clear_chat(&s, &s.project_id, None).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unauth clear should be 401, got status {status} body: {body}"
    );

    // Fresh project (no chat) -> 200 messages_deleted == 0.
    let fresh = clear_chat_ok(&s, &s.project_id).await;
    assert_eq!(
        fresh["messages_deleted"],
        json!(0),
        "clearing a fresh project should report messages_deleted 0, got: {fresh}"
    );

    // Second consecutive clear -> 200 (idempotent).
    let second = clear_chat_ok(&s, &s.project_id).await;
    assert_eq!(
        second["messages_deleted"],
        json!(0),
        "second consecutive clear should report messages_deleted 0, got: {second}"
    );
}

// ---------------------------------------------------------------------------
// 5. frontend_hooks
// ---------------------------------------------------------------------------

#[tokio::test]
async fn frontend_hooks() {
    let s = setup().await;

    let (status, _headers, html) = get_text(s.app.clone(), "/").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET / should succeed, got status {status}"
    );
    assert!(
        html.contains("id=\"coordinator-chat-clear-btn\""),
        "index.html should contain id=\"coordinator-chat-clear-btn\""
    );

    let (status, _headers, js) = get_text(s.app.clone(), "/app.js").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET /app.js should succeed, got status {status}"
    );
    assert!(
        js.contains("coordinator-chat-clear-btn"),
        "app.js should contain \"coordinator-chat-clear-btn\""
    );
    assert!(
        html.contains("id=\"coordinator-chat-session-select\""),
        "index.html should contain the session switcher #coordinator-chat-session-select"
    );
    assert!(
        html.contains(">New session<"),
        "the former Clear chat button should be relabelled \"New session\""
    );
    assert!(
        js.contains("/coordinator-chat/sessions"),
        "app.js should call the coordinator-chat sessions endpoints to start/switch sessions"
    );
    let _ = (&s.root, &s.dir);
}
