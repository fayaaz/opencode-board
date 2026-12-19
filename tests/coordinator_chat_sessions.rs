//! Tests for multiple coordinator chat sessions per board/project.
//!
//! Contract under test:
//! - A project can have many coordinator chat sessions. Each has a local
//!   `id` (`coordinator_session_id` in API responses) and an upstream
//!   OpenCode `session_id` (null until its first message creates one).
//!   Exactly one is active per project.
//! - `POST /api/projects/{id}/coordinator-chat/sessions` starts a NEW
//!   empty session and makes it active. The previous session and its
//!   messages are preserved (switchable), and no upstream OpenCode
//!   session is deleted. Starting a new session while the active one is
//!   still empty is a no-op returning the active session.
//! - `DELETE /api/projects/{id}/coordinator-chat` ("Clear chat") now
//!   means the same thing — start a new session — instead of deleting
//!   history: 200 `{"status":"new_session","messages_deleted":0,...}`.
//! - `GET /api/projects/{id}/coordinator-chat/sessions` lists sessions
//!   (newest first) with `id`, `session_id`, `is_active`, `title`/`label`,
//!   `message_count`, `created_at`, `updated_at`.
//! - `POST /api/projects/{id}/coordinator-chat/sessions/{sid}/activate`
//!   switches the active session (404 for unknown/other-project ids);
//!   `GET .../coordinator-chat/messages` and `.../transcript` then serve
//!   that session, and posting continues in its upstream session.
//! - `GET .../messages` returns only the active session's messages plus
//!   additive `coordinator_session_id` / `sessions` fields. Coordinator
//!   model/agent settings stay project-wide across sessions.
//! - Frontend: header has `#coordinator-chat-session-select`; the former
//!   Clear button (`#coordinator-chat-clear-btn`) is relabelled
//!   "New session" and `app.js` calls the sessions endpoints.
//!
//! Fake OpenCode keeps messages PER upstream session id so transcript
//! switching is observable.

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-chat-sessions-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-chat-sessions-root-{}",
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
// FAKE OpenCode server (messages keyed by upstream session id)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FakeState {
    replies: VecDeque<String>,
    messages_by_session: HashMap<String, Vec<(String, String)>>,
    session_create_count: usize,
    session_counter: usize,
    model_bodies: Vec<String>,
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
            Json(json!({"error": "unauthorized"})),
        ))
    }
}

async fn fake_create_session(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mut st = state.lock().expect("fake state lock");
    st.session_create_count += 1;
    st.session_counter += 1;
    let id = format!("chat_ses_{}", st.session_counter);
    st.messages_by_session.insert(id.clone(), Vec::new());
    Ok(Json(json!({ "data": { "id": id } })))
}

async fn fake_ok(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let _ = body;
    let _ = &state;
    Ok(Json(json!({})))
}

async fn fake_session_model(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    state
        .lock()
        .expect("fake state lock")
        .model_bodies
        .push(String::from_utf8_lossy(&body).into_owned());
    Ok(Json(json!({})))
}

async fn fake_session_prompt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let text = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|v| v.get("text").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default();
    let mut st = state.lock().expect("fake state lock");
    let reply = st.replies.pop_front();
    let msgs = st.messages_by_session.entry(id).or_default();
    msgs.push(("user".to_owned(), text));
    if let Some(reply) = reply {
        msgs.push(("assistant".to_owned(), reply));
    }
    Ok(Json(json!({ "data": {} })))
}

async fn fake_session_messages(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let st = state.lock().expect("fake state lock");
    let data: Vec<Value> = st
        .messages_by_session
        .get(&id)
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|(role, text)| json!({"role": role, "content": [{"type": "text", "text": text}]}))
        .collect();
    Ok(Json(json!({ "data": data })))
}

async fn fake_delete_session(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<StatusCode, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    state
        .lock()
        .expect("fake state lock")
        .deleted_sessions
        .push(id);
    Ok(StatusCode::NO_CONTENT)
}

async fn spawn_fake_opencode() -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState::default()));
    let app = Router::new()
        .route("/api/session", post(fake_create_session))
        .route("/api/session/{id}", delete(fake_delete_session))
        .route("/api/session/{id}/agent", post(fake_ok))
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
    fake.lock()
        .expect("fake state lock")
        .replies
        .extend(replies);
}
fn fake_create_count(fake: &Arc<Mutex<FakeState>>) -> usize {
    fake.lock().expect("fake state lock").session_create_count
}
fn fake_deleted(fake: &Arc<Mutex<FakeState>>) -> Vec<String> {
    fake.lock()
        .expect("fake state lock")
        .deleted_sessions
        .clone()
}

// ---------------------------------------------------------------------------
// App helpers
// ---------------------------------------------------------------------------

async fn send(app: Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = app.oneshot(request).await.expect("service should respond");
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
        Some(p) => Body::from(serde_json::to_string(p).expect("payload should serialize")),
        None => Body::empty(),
    };
    let (status, headers, bytes) =
        send(app, builder.body(body).expect("request should build")).await;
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
async fn get_json(app: Router, uri: &str, cookie: Option<&str>) -> (StatusCode, HeaderMap, Value) {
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
    project_id: String,
    fake: Arc<Mutex<FakeState>>,
}

async fn create_project_ok(
    s_cookie: &str,
    app: Router,
    root: &Path,
    dir_name: &str,
    name: &str,
) -> String {
    let dir = project_dir(root, dir_name);
    let (status, _h, project) = post_json(
        app,
        "/api/projects",
        &json!({ "name": name, "directory": dir.display().to_string() }),
        Some(s_cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create project should succeed, got: {project}"
    );
    project["id"]
        .as_str()
        .expect("project id should be a string")
        .to_owned()
}

async fn setup() -> Setup {
    let root = temp_project_root();
    let dir = project_dir(&root, "alpha");
    let (fake_url, fake) = spawn_fake_opencode().await;
    let mut config = Config::for_test(&temp_database_url());
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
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
        .expect("project should have a string id")
        .to_owned();

    Setup {
        app,
        cookie,
        root,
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
        "coordinator-chat should succeed, got {status} body: {body}"
    );
    body
}

async fn get_messages_ok(s: &Setup, project_id: &str) -> Value {
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/coordinator-chat/messages"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "get messages should succeed, got {status} body: {body}"
    );
    body
}

async fn get_sessions(s: &Setup, project_id: &str, cookie: Option<&str>) -> (StatusCode, Value) {
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/coordinator-chat/sessions"),
        cookie,
    )
    .await;
    (status, body)
}

async fn get_sessions_ok(s: &Setup, project_id: &str) -> Value {
    let (status, body) = get_sessions(s, project_id, Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "get sessions should succeed, got {status} body: {body}"
    );
    body
}

async fn new_session(s: &Setup, project_id: &str) -> (StatusCode, Value) {
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/coordinator-chat/sessions"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    (status, body)
}

async fn new_session_ok(s: &Setup, project_id: &str) -> Value {
    let (status, body) = new_session(s, project_id).await;
    assert!(
        status == StatusCode::OK || status == StatusCode::CREATED,
        "new session should succeed, got {status} body: {body}"
    );
    body
}

async fn activate(
    s: &Setup,
    project_id: &str,
    local_id: &str,
    cookie: Option<&str>,
) -> (StatusCode, Value) {
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/coordinator-chat/sessions/{local_id}/activate"),
        &json!({}),
        cookie,
    )
    .await;
    (status, body)
}

async fn activate_ok(s: &Setup, project_id: &str, local_id: &str) -> Value {
    let (status, body) = activate(s, project_id, local_id, Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "activate should succeed, got {status} body: {body}"
    );
    body
}

async fn clear_chat(s: &Setup, project_id: &str, cookie: Option<&str>) -> (StatusCode, Value) {
    let (status, _h, body) = request_json(
        s.app.clone(),
        "DELETE",
        &format!("/api/projects/{project_id}/coordinator-chat"),
        cookie,
        None,
    )
    .await;
    (status, body)
}

fn str_field(body: &Value, key: &str, what: &str) -> String {
    body[key]
        .as_str()
        .unwrap_or_else(|| panic!("{what} should have a string {key}, got: {body}"))
        .to_owned()
}

fn sessions_of(body: &Value) -> Vec<Value> {
    body["sessions"]
        .as_array()
        .cloned()
        .unwrap_or_else(|| panic!("response should have a sessions array, got: {body}"))
}

fn find_session<'a>(sessions: &'a [Value], local_id: &str) -> &'a Value {
    sessions
        .iter()
        .find(|s| s["id"].as_str() == Some(local_id))
        .unwrap_or_else(|| panic!("sessions should contain local id {local_id}, got: {sessions:?}"))
}

fn message_bodies(history: &Value) -> Vec<String> {
    history["messages"]
        .as_array()
        .expect("messages should be an array")
        .iter()
        .map(|m| m["body"].as_str().unwrap_or_default().to_owned())
        .collect()
}

// ---------------------------------------------------------------------------
// 1. clear_starts_new_session_and_preserves_history
// ---------------------------------------------------------------------------

#[tokio::test]
async fn clear_starts_new_session_and_preserves_history() {
    let s = setup().await;
    queue_replies(&s.fake, vec!["first reply".to_owned()]);
    let first = post_chat_ok(&s, &s.project_id, "first question").await;
    let first_local = str_field(&first, "coordinator_session_id", "chat response");
    let first_upstream = str_field(&first, "session_id", "chat response");

    // Old "Clear chat" now starts a new session instead of deleting.
    let (status, cleared) = clear_chat(&s, &s.project_id, Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "clear/new-session should succeed, got {status} body: {cleared}"
    );
    assert_eq!(
        cleared["status"],
        json!("new_session"),
        "clear should become new session, got: {cleared}"
    );
    assert_eq!(
        cleared["messages_deleted"],
        json!(0),
        "new session must not delete messages, got: {cleared}"
    );
    let second_local = str_field(&cleared, "coordinator_session_id", "clear response");
    assert_ne!(
        second_local, first_local,
        "clear should activate a different local session"
    );

    // Active (new) session is empty; old history is preserved in the list.
    let history = get_messages_ok(&s, &s.project_id);
    let history = history.await;
    assert_eq!(
        history["messages"],
        json!([]),
        "new session should start empty, got: {history}"
    );
    assert_eq!(
        history["session_id"],
        Value::Null,
        "new session has no upstream session yet, got: {history}"
    );
    assert_eq!(
        history["coordinator_session_id"],
        json!(second_local),
        "active local id should be the new session, got: {history}"
    );

    let listed = get_sessions_ok(&s, &s.project_id).await;
    let sessions = sessions_of(&listed);
    assert_eq!(
        sessions.len(),
        2,
        "both sessions should be listed, got: {sessions:?}"
    );
    let old = find_session(&sessions, &first_local);
    assert_eq!(
        old["is_active"],
        json!(false),
        "old session should no longer be active: {old}"
    );
    assert_eq!(
        old["session_id"],
        json!(first_upstream),
        "old session keeps its upstream id: {old}"
    );
    assert_eq!(
        old["message_count"],
        json!(2),
        "old session keeps its 2 messages: {old}"
    );
    let label = old["label"].as_str().unwrap_or_default();
    assert!(
        label.contains("first question"),
        "old session label should derive from its first message, got label={label:?} session={old}"
    );
    let new = find_session(&sessions, &second_local);
    assert_eq!(
        new["is_active"],
        json!(true),
        "new session should be active: {new}"
    );
    assert_eq!(
        new["message_count"],
        json!(0),
        "new session should have no messages: {new}"
    );

    assert!(
        fake_deleted(&s.fake).is_empty(),
        "starting a new session must not delete upstream sessions: {:?}",
        fake_deleted(&s.fake)
    );
}

// ---------------------------------------------------------------------------
// 2. switch_back_restores_history_transcript_and_continues_upstream
// ---------------------------------------------------------------------------

#[tokio::test]
async fn switch_back_restores_history_transcript_and_continues_upstream() {
    let s = setup().await;
    queue_replies(&s.fake, vec!["first reply".to_owned()]);
    let first = post_chat_ok(&s, &s.project_id, "first question").await;
    let first_local = str_field(&first, "coordinator_session_id", "first response");
    let first_upstream = str_field(&first, "session_id", "first response");

    let _ = new_session_ok(&s, &s.project_id).await;
    queue_replies(&s.fake, vec!["second reply".to_owned()]);
    let second = post_chat_ok(&s, &s.project_id, "second question").await;
    let second_local = str_field(&second, "coordinator_session_id", "second response");
    let second_upstream = str_field(&second, "session_id", "second response");
    assert_ne!(second_local, first_local);
    assert_ne!(
        second_upstream, first_upstream,
        "new session should create a fresh upstream session"
    );
    assert_eq!(fake_create_count(&s.fake), 2);

    // Switch back to the first session.
    let activated = activate_ok(&s, &s.project_id, &first_local).await;
    assert_eq!(
        activated["coordinator_session_id"],
        json!(first_local),
        "activate should echo local id: {activated}"
    );
    assert_eq!(
        activated["session_id"],
        json!(first_upstream),
        "activate should echo upstream id: {activated}"
    );

    let history = get_messages_ok(&s, &s.project_id).await;
    let bodies = message_bodies(&history);
    assert!(
        bodies.iter().any(|b| b.contains("first question")),
        "switched-back history should contain first question: {bodies:?}"
    );
    assert!(
        bodies.iter().any(|b| b.contains("first reply")),
        "switched-back history should contain first reply: {bodies:?}"
    );
    assert!(
        !bodies.iter().any(|b| b.contains("second")),
        "switched-back history must not contain the other session: {bodies:?}"
    );
    assert_eq!(history["coordinator_session_id"], json!(first_local));

    // Transcript follows the active (switched) upstream session.
    let (status, _h, transcript) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/coordinator-chat/transcript", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "transcript should succeed after switch, got {status} body: {transcript}"
    );
    let transcript_text = serde_json::to_string(&transcript).expect("transcript should serialize");
    assert!(
        transcript_text.contains("first reply"),
        "transcript should be the first session's: {transcript_text}"
    );
    assert!(
        !transcript_text.contains("second reply"),
        "transcript must not leak the other session: {transcript_text}"
    );

    // Posting continues in the switched-to upstream session (no new one).
    queue_replies(&s.fake, vec!["follow-up reply".to_owned()]);
    let third = post_chat_ok(&s, &s.project_id, "follow up on first").await;
    assert_eq!(
        str_field(&third, "coordinator_session_id", "third response"),
        first_local
    );
    assert_eq!(
        str_field(&third, "session_id", "third response"),
        first_upstream
    );
    assert_eq!(
        fake_create_count(&s.fake),
        2,
        "posting after switch-back must reuse the old upstream session"
    );

    let listed = get_sessions_ok(&s, &s.project_id).await;
    let sessions = sessions_of(&listed);
    assert_eq!(
        find_session(&sessions, &first_local)["is_active"],
        json!(true),
        "first session active again: {sessions:?}"
    );
    assert_eq!(
        find_session(&sessions, &first_local)["message_count"],
        json!(4),
        "first session should now have 4 messages"
    );
    assert_eq!(
        find_session(&sessions, &second_local)["message_count"],
        json!(2),
        "second session untouched"
    );
    let _ = &s.root;
}

// ---------------------------------------------------------------------------
// 3. validation_and_empty_session_idempotence
// ---------------------------------------------------------------------------

#[tokio::test]
async fn validation_and_empty_session_idempotence() {
    let s = setup().await;
    let other_project = create_project_ok(&s.cookie, s.app.clone(), &s.root, "beta", "Beta").await;

    queue_replies(&s.fake, vec!["hello reply".to_owned()]);
    let first = post_chat_ok(&s, &s.project_id, "hello coordinator").await;
    let first_local = str_field(&first, "coordinator_session_id", "chat response");

    // Unknown project -> 404 on sessions endpoints.
    let unknown = Uuid::new_v4().to_string();
    let (status, body) = get_sessions(&s, &unknown, Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "sessions of unknown project should be 404, got {status} body: {body}"
    );
    let (status, body) = new_session(&s, &unknown).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "new session for unknown project should be 404, got {status} body: {body}"
    );

    // Unknown local session -> 404; valid local id under the wrong project -> 404.
    let (status, body) = activate(
        &s,
        &s.project_id,
        &Uuid::new_v4().to_string(),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "activating unknown session should be 404, got {status} body: {body}"
    );
    let (status, body) = activate(&s, &other_project, &first_local, Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "activating another project's session should be 404, got {status} body: {body}"
    );

    // Unauth -> 401.
    let (status, body) = get_sessions(&s, &s.project_id, None).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unauth sessions should be 401, got {status} body: {body}"
    );
    let (status, body) = activate(&s, &s.project_id, &first_local, None).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unauth activate should be 401, got {status} body: {body}"
    );

    // New session on a non-empty active session creates a fresh empty one;
    // repeating it while empty reuses that same session (no empty spam).
    let created = new_session_ok(&s, &s.project_id).await;
    let empty_local = str_field(&created, "coordinator_session_id", "new-session response");
    assert_ne!(empty_local, first_local);
    let again = new_session_ok(&s, &s.project_id).await;
    assert_eq!(
        str_field(
            &again,
            "coordinator_session_id",
            "second new-session response"
        ),
        empty_local,
        "starting a new session while the active one is empty should be a no-op"
    );
    let listed = get_sessions_ok(&s, &s.project_id).await;
    assert_eq!(
        sessions_of(&listed).len(),
        2,
        "exactly two sessions should exist (history + one empty): {listed}"
    );

    // Clear on the empty active session is likewise a no-op.
    let (status, cleared) = clear_chat(&s, &s.project_id, Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "clear on empty session should succeed, got {status} body: {cleared}"
    );
    assert_eq!(
        str_field(&cleared, "coordinator_session_id", "clear response"),
        empty_local
    );
    let listed = get_sessions_ok(&s, &s.project_id).await;
    assert_eq!(
        sessions_of(&listed).len(),
        2,
        "clearing an empty session must not create more sessions: {listed}"
    );
    let _ = (&s.root, &other_project);
}

// ---------------------------------------------------------------------------
// 4. settings_are_project_wide_across_sessions
// ---------------------------------------------------------------------------

#[tokio::test]
async fn settings_are_project_wide_across_sessions() {
    let s = setup().await;
    let (status, _h, body) = put_json(
        s.app.clone(),
        &format!("/api/projects/{}/coordinator-chat/settings", s.project_id),
        &json!({"provider_id": "anthropic", "model_id": "claude-sonnet-5", "variant": "high"}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "put settings should succeed, got {status} body: {body}"
    );

    queue_replies(&s.fake, vec!["hello reply".to_owned()]);
    let first = post_chat_ok(&s, &s.project_id, "hello coordinator").await;
    let first_local = str_field(&first, "coordinator_session_id", "chat response");
    let _ = new_session_ok(&s, &s.project_id).await;

    let (status, _h, settings) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/coordinator-chat/settings", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "get settings should succeed, got {status} body: {settings}"
    );
    assert_eq!(
        settings["provider_id"],
        json!("anthropic"),
        "provider preserved across new session: {settings}"
    );
    assert_eq!(
        settings["model_id"],
        json!("claude-sonnet-5"),
        "model preserved across new session: {settings}"
    );
    assert_eq!(
        settings["variant"],
        json!("high"),
        "variant preserved across new session: {settings}"
    );

    // Posting in the new session applies the project settings to its
    // fresh upstream session, and switching back keeps them too.
    queue_replies(&s.fake, vec!["fresh reply".to_owned()]);
    let _ = post_chat_ok(&s, &s.project_id, "fresh start").await;
    let models = s.fake.lock().expect("fake state lock").model_bodies.len();
    assert!(
        models >= 2,
        "saved model should be applied in each session, got {models} model calls"
    );

    let _ = activate_ok(&s, &s.project_id, &first_local).await;
    let (status, _h, settings) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/coordinator-chat/settings", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "get settings after switch should succeed: {settings}"
    );
    assert_eq!(
        settings["provider_id"],
        json!("anthropic"),
        "settings preserved across switch: {settings}"
    );
}

// ---------------------------------------------------------------------------
// 5. frontend_hooks
// ---------------------------------------------------------------------------

#[tokio::test]
async fn frontend_hooks() {
    let s = setup().await;
    let (status, _h, html) = get_text(s.app.clone(), "/").await;
    assert_eq!(status, StatusCode::OK, "GET / should succeed");
    assert!(
        html.contains("id=\"coordinator-chat-session-select\""),
        "index.html should contain the session switcher select #coordinator-chat-session-select"
    );
    assert!(
        html.contains("id=\"coordinator-chat-clear-btn\""),
        "index.html should keep #coordinator-chat-clear-btn (the New session button)"
    );
    assert!(
        html.contains(">New session<"),
        "the former Clear chat button should be relabelled \"New session\""
    );

    let (status, _h, js) = get_text(s.app.clone(), "/app.js").await;
    assert_eq!(status, StatusCode::OK, "GET /app.js should succeed");
    assert!(
        js.contains("coordinator-chat-session-select"),
        "app.js should contain \"coordinator-chat-session-select\""
    );
    assert!(
        js.contains("coordinator-chat-clear-btn"),
        "app.js should contain \"coordinator-chat-clear-btn\""
    );
    assert!(
        js.contains("/coordinator-chat/sessions"),
        "app.js should call the coordinator-chat sessions endpoints"
    );
    assert!(
        js.contains("/activate"),
        "app.js should call the session activate endpoint"
    );
    let _ = &s.root;
}
