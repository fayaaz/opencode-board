//! RED-phase tests for coordinator web UI enhancements.
//!
//! Contract under test (future implementation):
//! - A) `coordinator_sessions` gains `agent_slug` (migration). GET settings
//!   gains `"agent_slug": string|null` (default null). PUT settings accepts
//!   optional `agent_slug` (empty -> null, independent of provider/model
//!   pair validation). POST chat: agent switch uses stored slug if set,
//!   else `"build"`; applied at session creation AND, when a slug is
//!   present, on an existing session at each chat (like the model switch).
//! - B) `POST /api/projects/{id}/coordinator-chat/interrupt` (auth):
//!   unknown project 404; no stored session -> 400 `{"error": ...}` with
//!   error containing `"no session"`; otherwise POST upstream
//!   `/api/session/{sid}/interrupt` -> 200 `{"status":"interrupted"}`;
//!   upstream fail -> 502.
//! - C) POST chat accepts optional
//!   `files:[{name,mime,data_base64}]`. Validate each: `data_base64`
//!   non-empty, base64 charset only (allow `=` padding), decoded size
//!   <= 2MB, else 400 (no prompt sent). Forward in upstream prompt body
//!   as `files:[{"data":<data_base64 raw>,"mime":<mime>,"name":<name>,
//!   "source":{"type":"inline"}}]` alongside text.
//! - D) Frontend: `index.html` contains `id="coordinator-chat-interrupt-btn"`
//!   and `id="chat-attach-input"`; `app.js` contains `"queueChatMessage"`,
//!   `"resendChatMessage"`, `"nearBottom"`, `"data_base64"`.
//!
//! Fake OpenCode (merged from tests/coordinator_chat.rs +
//! tests/coordinator_chat_model.rs, real shapes):
//! - `POST /api/session {location:{directory}}` ->
//!   `{"data":{"id":"chat_ses_N"}}` (counter).
//! - `POST /api/session/{id}/agent` -> records raw body; 200 `{}`.
//! - `POST /api/session/{id}/model` -> records raw body; 200 `{}`.
//! - `POST /api/session/{id}/prompt {text,...}` -> records full prompt
//!   body, appends user msg, pops queued reply as assistant msg;
//!   200 `{"data":{}}`. Replies are immediate (single-step pattern).
//! - `POST /api/session/{id}/interrupt` -> records session id;
//!   500 if `fail_interrupt`, else 200 `{}`.
//! - `GET /api/session/{id}/message` ->
//!   `{"data":[{role, content:[{type:"text",text}]}]}` from fake messages.

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::{get, post};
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
        "opencode-board-coordinator-webui-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-webui-root-{}",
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
    session_counter: usize,
    /// Raw bodies of `POST /api/session/{id}/agent`, in order.
    agent_bodies: Vec<String>,
    /// Raw bodies of `POST /api/session/{id}/model`, in order.
    model_bodies: Vec<String>,
    /// Raw (full JSON) bodies of `POST /api/session/{id}/prompt`, in order.
    prompt_bodies: Vec<String>,
    /// Session ids passed to `POST /api/session/{id}/interrupt`, in order.
    interrupt_ids: Vec<String>,
    fail_interrupt: bool,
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

fn parse_body(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or(Value::Null)
}

async fn fake_create_session(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    _body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mut st = state.lock().expect("fake state lock");
    st.session_counter += 1;
    let n = st.session_counter;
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
        .get("text")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_default();
    let mut st = state.lock().expect("fake state lock");
    st.prompt_bodies.push(raw);
    st.messages.push(("user".to_owned(), text));
    if let Some(reply) = st.replies.pop_front() {
        st.messages.push(("assistant".to_owned(), reply));
    }
    Ok(Json(json!({ "data": {} })))
}

async fn fake_session_interrupt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    _body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mut st = state.lock().expect("fake state lock");
    st.interrupt_ids.push(id);
    if st.fail_interrupt {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "interrupt failed" })),
        ));
    }
    Ok(Json(json!({})))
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

async fn spawn_fake_opencode() -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        replies: VecDeque::new(),
        messages: Vec::new(),
        session_counter: 0,
        agent_bodies: Vec::new(),
        model_bodies: Vec::new(),
        prompt_bodies: Vec::new(),
        interrupt_ids: Vec::new(),
        fail_interrupt: false,
    }));
    let app = Router::new()
        .route("/api/session", post(fake_create_session))
        .route("/api/session/{id}/agent", post(fake_session_agent))
        .route("/api/session/{id}/model", post(fake_session_model))
        .route("/api/session/{id}/prompt", post(fake_session_prompt))
        .route("/api/session/{id}/interrupt", post(fake_session_interrupt))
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

fn fake_agent_bodies(fake: &Arc<Mutex<FakeState>>) -> Vec<Value> {
    let st = fake.lock().expect("fake state lock");
    st.agent_bodies
        .iter()
        .map(|raw| {
            serde_json::from_str(raw).unwrap_or_else(|err| {
                panic!("recorded agent body should be JSON ({err}), got: {raw}")
            })
        })
        .collect()
}

fn fake_last_agent_body(fake: &Arc<Mutex<FakeState>>) -> Value {
    let bodies = fake_agent_bodies(fake);
    bodies
        .last()
        .cloned()
        .unwrap_or_else(|| panic!("at least one agent switch should be recorded, got: {bodies:?}"))
}

fn fake_prompt_bodies(fake: &Arc<Mutex<FakeState>>) -> Vec<Value> {
    let st = fake.lock().expect("fake state lock");
    st.prompt_bodies
        .iter()
        .map(|raw| {
            serde_json::from_str(raw).unwrap_or_else(|err| {
                panic!("recorded prompt body should be JSON ({err}), got: {raw}")
            })
        })
        .collect()
}

fn fake_prompt_count(fake: &Arc<Mutex<FakeState>>) -> usize {
    fake.lock().expect("fake state lock").prompt_bodies.len()
}

fn fake_last_prompt_body(fake: &Arc<Mutex<FakeState>>) -> Value {
    let bodies = fake_prompt_bodies(fake);
    bodies
        .last()
        .cloned()
        .unwrap_or_else(|| panic!("at least one prompt should be recorded, got: {bodies:?}"))
}

fn fake_interrupt_ids(fake: &Arc<Mutex<FakeState>>) -> Vec<String> {
    fake.lock().expect("fake state lock").interrupt_ids.clone()
}

// ---------------------------------------------------------------------------
// App helpers (mirroring tests/coordinator_chat.rs / coordinator_chat_model.rs)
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
// Coordinator-chat settings / chat / interrupt helpers
// ---------------------------------------------------------------------------

fn settings_uri(project_id: &str) -> String {
    format!("/api/projects/{project_id}/coordinator-chat/settings")
}

fn chat_uri(project_id: &str) -> String {
    format!("/api/projects/{project_id}/coordinator-chat")
}

async fn get_settings(s: &Setup, project_id: &str) -> (StatusCode, Value) {
    let (status, _h, body) =
        get_json(s.app.clone(), &settings_uri(project_id), Some(&s.cookie)).await;
    (status, body)
}

async fn put_settings(s: &Setup, project_id: &str, payload: &Value) -> (StatusCode, Value) {
    let (status, _h, body) = put_json(
        s.app.clone(),
        &settings_uri(project_id),
        payload,
        Some(&s.cookie),
    )
    .await;
    (status, body)
}

async fn put_settings_ok(s: &Setup, project_id: &str, payload: &Value) -> Value {
    let (status, body) = put_settings(s, project_id, payload).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "PUT coordinator-chat settings {payload} should succeed, got status {status} body: {body}"
    );
    body
}

async fn post_chat_payload(s: &Setup, project_id: &str, payload: &Value) -> (StatusCode, Value) {
    let (status, _h, body) = post_json(
        s.app.clone(),
        &chat_uri(project_id),
        payload,
        Some(&s.cookie),
    )
    .await;
    (status, body)
}

async fn post_chat_ok(s: &Setup, project_id: &str, message: &str) -> Value {
    let (status, body) = post_chat_payload(s, project_id, &json!({ "message": message })).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should succeed, got status {status} body: {body}"
    );
    body
}

async fn post_interrupt(s: &Setup, project_id: &str, cookie: Option<&str>) -> (StatusCode, Value) {
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("{}/interrupt", chat_uri(project_id)),
        &json!({}),
        cookie,
    )
    .await;
    (status, body)
}

// ---------------------------------------------------------------------------
// 1. agent_slug_setting_and_switch
// ---------------------------------------------------------------------------

#[tokio::test]
async fn agent_slug_setting_and_switch() {
    let s = setup().await;

    // GET settings: agent_slug key present, default null.
    let (status, body) = get_settings(&s, &s.project_id).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET settings should succeed, got status {status} body: {body}"
    );
    assert_eq!(
        body.get("agent_slug"),
        Some(&Value::Null),
        "GET settings should contain agent_slug=null by default, got: {body}"
    );

    // PUT {agent_slug:"plan"} -> 200 echoes plan (independent of the
    // provider/model pair: no provider/model given at all here).
    let echoed = put_settings_ok(&s, &s.project_id, &json!({ "agent_slug": "plan" })).await;
    assert_eq!(
        echoed.get("agent_slug"),
        Some(&json!("plan")),
        "PUT agent_slug=plan should echo \"plan\", got: {echoed}"
    );

    // Chat: session created, agent switch uses the stored slug (last switch).
    queue_replies(&s.fake, vec!["ok plan".to_owned()]);
    let _ = post_chat_ok(&s, &s.project_id, "Say ok with plan").await;
    let bodies = fake_agent_bodies(&s.fake);
    let last = fake_last_agent_body(&s.fake);
    assert_eq!(
        last["agent"],
        json!("plan"),
        "last agent switch should be {{\"agent\":\"plan\"}}, bodies: {bodies:?}"
    );
    assert!(
        bodies.iter().any(|b| b["agent"] == json!("plan")),
        "an agent-switch to plan should be recorded, got: {bodies:?}"
    );

    // PUT {agent_slug:""} -> 200 echoes null (empty clears), GET confirms.
    let echoed = put_settings_ok(&s, &s.project_id, &json!({ "agent_slug": "" })).await;
    assert_eq!(
        echoed.get("agent_slug"),
        Some(&Value::Null),
        "PUT agent_slug=\"\" should echo null, got: {echoed}"
    );
    let (status, body) = get_settings(&s, &s.project_id).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET settings after clearing agent_slug should succeed, got status {status} body: {body}"
    );
    assert_eq!(
        body.get("agent_slug"),
        Some(&Value::Null),
        "GET settings after PUT agent_slug=\"\" should be null, got: {body}"
    );

    // Chat again (existing session): switch falls back to build.
    queue_replies(&s.fake, vec!["ok build".to_owned()]);
    let _ = post_chat_ok(&s, &s.project_id, "Say ok with build").await;
    let bodies = fake_agent_bodies(&s.fake);
    let last = fake_last_agent_body(&s.fake);
    assert_eq!(
        last["agent"],
        json!("build"),
        "last agent switch after clearing should be {{\"agent\":\"build\"}}, bodies: {bodies:?}"
    );
}

// ---------------------------------------------------------------------------
// 2. interrupt_endpoint
// ---------------------------------------------------------------------------

#[tokio::test]
async fn interrupt_endpoint() {
    let s = setup().await;

    // No stored session yet -> 400, error contains "no session".
    let (status, body) = post_interrupt(&s, &s.project_id, Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "interrupt with no session should be 400, got status {status} body: {body}"
    );
    let err = body["error"]
        .as_str()
        .unwrap_or_else(|| panic!("400 body should carry a string error, got: {body}"));
    assert!(
        err.contains("no session"),
        "error should contain \"no session\", got: {err}"
    );
    assert!(
        fake_interrupt_ids(&s.fake).is_empty(),
        "no upstream interrupt should be recorded before a session exists, got: {:?}",
        fake_interrupt_ids(&s.fake)
    );

    // Chat once so a session exists.
    queue_replies(&s.fake, vec!["hello".to_owned()]);
    let chat_body = post_chat_ok(&s, &s.project_id, "Hello coordinator").await;
    let session_id = chat_body["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("chat response should have a session_id, got: {chat_body}"))
        .to_owned();

    // Interrupt -> 200 {"status":"interrupted"}, upstream recorded for chat session.
    let (status, body) = post_interrupt(&s, &s.project_id, Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "interrupt with a session should succeed, got status {status} body: {body}"
    );
    assert_eq!(
        body["status"],
        json!("interrupted"),
        "interrupt response should be {{\"status\":\"interrupted\"}}, got: {body}"
    );
    assert_eq!(
        fake_interrupt_ids(&s.fake),
        vec![session_id.clone()],
        "fake should record exactly one interrupt for the chat session {session_id}"
    );

    // Unknown project -> 404.
    let unknown_id = Uuid::new_v4().to_string();
    let (status, body) = post_interrupt(&s, &unknown_id, Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "interrupt on unknown project should be 404, got status {status} body: {body}"
    );

    // Unauth -> 401.
    let (status, body) = post_interrupt(&s, &s.project_id, None).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unauth interrupt should be 401, got status {status} body: {body}"
    );

    // Upstream fail -> 502.
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.fail_interrupt = true;
    }
    let (status, body) = post_interrupt(&s, &s.project_id, Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::BAD_GATEWAY,
        "upstream interrupt failure should be 502, got status {status} body: {body}"
    );
}

// ---------------------------------------------------------------------------
// 3. attachments_forwarded_as_file_parts
// ---------------------------------------------------------------------------

#[tokio::test]
async fn attachments_forwarded_as_file_parts() {
    let s = setup().await;
    queue_replies(&s.fake, vec!["looked".to_owned()]);

    let payload = json!({
        "message": "look",
        "files": [{
            "name": "notes.txt",
            "mime": "text/plain",
            "data_base64": "aGVsbG8=",
        }],
    });
    let (status, body) = post_chat_payload(&s, &s.project_id, &payload).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "chat with a valid attachment should succeed, got status {status} body: {body}"
    );

    let last = fake_last_prompt_body(&s.fake);
    let files = last["files"]
        .as_array()
        .unwrap_or_else(|| panic!("upstream prompt body should carry a files array, got: {last}"));
    assert_eq!(
        files.len(),
        1,
        "exactly one file part expected, got: {files:?}"
    );
    assert_eq!(
        files[0]["uri"],
        json!("data:text/plain;base64,aGVsbG8="),
        "file part uri should be a data URL carrying mime + data_base64, got: {}",
        files[0]
    );
    assert!(
        files[0].get("data").is_none(),
        "file part must not carry a data key (upstream V2 requires uri, additionalProperties=false), got: {}",
        files[0]
    );
    assert!(
        files[0].get("mime").is_none(),
        "file part must not carry a mime key (upstream V2 requires uri, additionalProperties=false), got: {}",
        files[0]
    );
    assert_eq!(
        files[0]["name"],
        json!("notes.txt"),
        "file part name mismatch, got: {}",
        files[0]
    );
    assert_eq!(
        files[0]["source"]["type"],
        json!("inline"),
        "file part source.type should be \"inline\", got: {}",
        files[0]
    );
    assert!(
        last["text"].as_str().is_some_and(|t| t.contains("look")),
        "upstream prompt should still carry the text alongside files, got: {last}"
    );

    // The stored user message keeps metadata-only file parts so the
    // coordinator stored-history fallback can still show the attachment
    // when the upstream transcript fetch is unavailable.
    let (status, _h, history) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/coordinator-chat/messages", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "get chat history should succeed, got status {status} body: {history}"
    );
    let user_message = history["messages"]
        .as_array()
        .and_then(|messages| {
            messages
                .iter()
                .find(|m| m["role"] == json!("user") && m["body"] == json!("look"))
        })
        .unwrap_or_else(|| {
            panic!("history should contain the stored user message, got: {history}")
        });
    let parts = user_message["parts"]
        .as_array()
        .unwrap_or_else(|| panic!("stored user message should carry parts, got: {user_message}"));
    let file_part = parts
        .iter()
        .find(|p| p["type"] == json!("file"))
        .unwrap_or_else(|| panic!("stored user parts should include a file part, got: {parts:?}"));
    assert_eq!(
        file_part["filename"],
        json!("notes.txt"),
        "file part: {file_part}"
    );
    assert_eq!(
        file_part["mime"],
        json!("text/plain"),
        "file part: {file_part}"
    );
    assert!(
        !user_message.to_string().contains("aGVsbG8="),
        "stored attachment metadata must not embed the bytes, got: {user_message}"
    );
}

// ---------------------------------------------------------------------------
// 4. invalid_attachment_rejected
// ---------------------------------------------------------------------------

#[tokio::test]
async fn invalid_attachment_rejected() {
    let s = setup().await;

    // Baseline: one successful prompt.
    queue_replies(&s.fake, vec!["first".to_owned()]);
    let _ = post_chat_ok(&s, &s.project_id, "First message").await;
    let count_before = fake_prompt_count(&s.fake);
    assert_eq!(count_before, 1, "baseline prompt count should be 1");

    // Invalid base64 charset -> 400, no prompt sent. Queue a sacrificial
    // reply so an ungated implementation fails fast on the prompt-count /
    // status assertions instead of polling to the reply timeout.
    queue_replies(&s.fake, vec!["should not be replied to".to_owned()]);
    let payload = json!({
        "message": "look",
        "files": [{
            "name": "notes.txt",
            "mime": "text/plain",
            "data_base64": "!!!not-base64!!!",
        }],
    });
    let (status, body) = post_chat_payload(&s, &s.project_id, &payload).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "invalid data_base64 should be 400, got status {status} body: {body}"
    );
    assert_eq!(
        fake_prompt_count(&s.fake),
        count_before,
        "fake prompt count should be unchanged after rejecting the attachment, bodies: {:?}",
        fake_prompt_bodies(&s.fake)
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
        html.contains("id=\"coordinator-chat-interrupt-btn\""),
        "index.html should contain id=\"coordinator-chat-interrupt-btn\""
    );
    assert!(
        html.contains("id=\"chat-attach-input\""),
        "index.html should contain id=\"chat-attach-input\""
    );

    let (status, _headers, js) = get_text(s.app.clone(), "/app.js").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET /app.js should succeed, got status {status}"
    );
    for needle in [
        "queueChatMessage",
        "resendChatMessage",
        "nearBottom",
        "data_base64",
    ] {
        assert!(js.contains(needle), "app.js should contain \"{needle}\"");
    }
    let _ = (&s.root, &s.dir);
}
