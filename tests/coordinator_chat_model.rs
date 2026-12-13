//! RED-phase tests for coordinator-chat model settings.
//!
//! Contract under test (future implementation):
//! - Migration: `coordinator_sessions` gains `provider_id`/`model_id`/
//!   `variant` (nullable); settings can be stored before any session
//!   exists (row with `session_id` null).
//! - `GET /api/projects/{id}/coordinator-chat/settings` (auth): 200
//!   `{"provider_id":string|null,"model_id":string|null,"variant":
//!   string|null,"session_id":string|null}`; defaults all null. Unknown
//!   project 404. Unauth 401.
//! - `PUT /api/projects/{id}/coordinator-chat/settings
//!   {provider_id,model_id,variant}` (auth): provider+model both set
//!   (non-empty) or both null else 400; variant optional. Stores. If a
//!   chat session already exists AND provider/model non-null:
//!   immediately `POST /api/session/{id}/model` upstream
//!   `{"model":{"id":model_id,"providerID":provider_id,"variant"?}}`;
//!   upstream fail -> 502 (stored setting remains). 200 echoes settings.
//! - `POST` chat: if stored provider/model non-null, apply model switch
//!   upstream BEFORE prompting (every chat message); switch fail -> 502,
//!   nothing persisted (same as prompt fail semantics).
//! - Frontend: app.js contains "/coordinator-chat/settings",
//!   "chat-provider-select", "chat-model-select".
//!
//! Fake OpenCode (real shapes, extended from tests/coordinator_chat.rs):
//! - `POST /api/session {location:{directory}}` ->
//!   `{"data":{"id":"chat_ses_1"}}`.
//! - `POST /api/session/{id}/agent` -> records body; 200 `{}`.
//! - `POST /api/session/{id}/model` -> records body in `model_bodies`,
//!   appends "model" to `events`; 200 `{}`.
//! - `POST /api/session/{id}/prompt {text}` -> records prompt, appends
//!   "prompt" to `events`, appends user msg, pops a queued reply as
//!   assistant msg; 200 `{"data":{}}`.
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

const PROVIDER: &str = "anthropic";
const MODEL: &str = "claude-sonnet-5";
const VARIANT: &str = "high";

// ---------------------------------------------------------------------------
// Temp dirs / DB (mirroring tests/coordinator_chat.rs)
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-chat-model-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-chat-model-root-{}",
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
    /// Raw bodies of `POST /api/session/{id}/model`, in order.
    model_bodies: Vec<String>,
    /// Ordered "model"/"prompt" markers for cross-endpoint ordering.
    events: Vec<String>,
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
    _body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let _st = state.lock().expect("fake state lock");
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
    st.events.push("model".to_owned());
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
    st.events.push("prompt".to_owned());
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

async fn spawn_fake_opencode() -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        replies: VecDeque::new(),
        messages: Vec::new(),
        session_counter: 0,
        model_bodies: Vec::new(),
        events: Vec::new(),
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

fn queue_replies(fake: &Arc<Mutex<FakeState>>, replies: Vec<String>) {
    let mut st = fake.lock().expect("fake state lock");
    st.replies.extend(replies);
}

fn fake_model_bodies(fake: &Arc<Mutex<FakeState>>) -> Vec<String> {
    fake.lock().expect("fake state lock").model_bodies.clone()
}

fn fake_events(fake: &Arc<Mutex<FakeState>>) -> Vec<String> {
    fake.lock().expect("fake state lock").events.clone()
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
// Coordinator-chat settings / chat helpers
// ---------------------------------------------------------------------------

fn settings_uri(project_id: &str) -> String {
    format!("/api/projects/{project_id}/coordinator-chat/settings")
}

fn settings_payload(provider_id: Value, model_id: Value, variant: Value) -> Value {
    json!({
        "provider_id": provider_id,
        "model_id": model_id,
        "variant": variant,
    })
}

async fn get_settings(
    s: &Setup,
    project_id: &str,
    cookie: Option<&str>,
) -> (StatusCode, Value) {
    let (status, _h, body) =
        get_json(s.app.clone(), &settings_uri(project_id), cookie).await;
    (status, body)
}

async fn put_settings(
    s: &Setup,
    project_id: &str,
    payload: &Value,
    cookie: Option<&str>,
) -> (StatusCode, Value) {
    let (status, _h, body) =
        put_json(s.app.clone(), &settings_uri(project_id), payload, cookie).await;
    (status, body)
}

async fn put_settings_ok(s: &Setup, project_id: &str, payload: &Value) -> Value {
    let (status, body) = put_settings(s, project_id, payload, Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "PUT coordinator-chat settings should succeed, got status {status} body: {body}"
    );
    body
}

async fn post_chat(
    s: &Setup,
    project_id: &str,
    message: &str,
) -> (StatusCode, Value) {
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

/// Assert the provider/model/variant keys are present in `body` and equal
/// the expected values (Pass `Value::Null` for expected nulls).
fn assert_settings(body: &Value, provider_id: &Value, model_id: &Value, variant: &Value) {
    let obj = body
        .as_object()
        .unwrap_or_else(|| panic!("settings should be an object, got: {body}"));
    for key in ["provider_id", "model_id", "variant", "session_id"] {
        assert!(
            obj.contains_key(key),
            "settings should contain key {key:?}, got: {body}"
        );
    }
    assert_eq!(
        obj["provider_id"], *provider_id,
        "provider_id mismatch, got: {body}"
    );
    assert_eq!(obj["model_id"], *model_id, "model_id mismatch, got: {body}");
    assert_eq!(obj["variant"], *variant, "variant mismatch, got: {body}");
}

// ---------------------------------------------------------------------------
// 1. settings_defaults_and_put_get
// ---------------------------------------------------------------------------

#[tokio::test]
async fn settings_defaults_and_put_get() {
    let s = setup().await;

    // GET defaults: all null, keys present.
    let (status, body) = get_settings(&s, &s.project_id, Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET settings should succeed, got status {status} body: {body}"
    );
    assert_settings(&body, &Value::Null, &Value::Null, &Value::Null);
    assert_eq!(
        body["session_id"],
        Value::Null,
        "default session_id should be null before any chat, got: {body}"
    );

    // PUT anthropic/claude-sonnet-5/high -> 200 echoes values.
    let payload = settings_payload(json!(PROVIDER), json!(MODEL), json!(VARIANT));
    let echoed = put_settings_ok(&s, &s.project_id, &payload).await;
    assert_settings(&echoed, &json!(PROVIDER), &json!(MODEL), &json!(VARIANT));

    // GET shows them.
    let (status, body) = get_settings(&s, &s.project_id, Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET settings after PUT should succeed, got status {status} body: {body}"
    );
    assert_settings(&body, &json!(PROVIDER), &json!(MODEL), &json!(VARIANT));
}

// ---------------------------------------------------------------------------
// 2. settings_validation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn settings_validation() {
    let s = setup().await;

    // Only provider_id set (model null) -> 400.
    let payload = settings_payload(json!(PROVIDER), Value::Null, Value::Null);
    let (status, body) = put_settings(&s, &s.project_id, &payload, Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "PUT with only provider_id should be 400, got status {status} body: {body}"
    );

    // Only model_id set (provider null) -> 400.
    let payload = settings_payload(Value::Null, json!(MODEL), Value::Null);
    let (status, body) = put_settings(&s, &s.project_id, &payload, Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "PUT with only model_id should be 400, got status {status} body: {body}"
    );

    // Unknown project: GET -> 404, PUT -> 404.
    let unknown_id = Uuid::new_v4().to_string();
    let (status, body) = get_settings(&s, &unknown_id, Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "GET settings on unknown project should be 404, got status {status} body: {body}"
    );
    let payload = settings_payload(json!(PROVIDER), json!(MODEL), json!(VARIANT));
    let (status, body) = put_settings(&s, &unknown_id, &payload, Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "PUT settings on unknown project should be 404, got status {status} body: {body}"
    );

    // Unauth: GET -> 401, PUT -> 401.
    let (status, body) = get_settings(&s, &s.project_id, None).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unauth GET settings should be 401, got status {status} body: {body}"
    );
    let (status, body) = put_settings(&s, &s.project_id, &payload, None).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unauth PUT settings should be 401, got status {status} body: {body}"
    );
}

// ---------------------------------------------------------------------------
// 3. chat_applies_saved_model_before_prompt
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_applies_saved_model_before_prompt() {
    let s = setup().await;

    // PUT settings first (before any session exists).
    let payload = settings_payload(json!(PROVIDER), json!(MODEL), json!(VARIANT));
    let echoed = put_settings_ok(&s, &s.project_id, &payload).await;
    assert_settings(&echoed, &json!(PROVIDER), &json!(MODEL), &json!(VARIANT));
    assert!(
        fake_model_bodies(&s.fake).is_empty(),
        "no model switch should happen before a session exists, got: {:?}",
        fake_model_bodies(&s.fake)
    );

    queue_replies(&s.fake, vec!["ok".to_owned()]);
    let body = post_chat_ok(&s, &s.project_id, "Say ok").await;
    let _ = body;

    let events = fake_events(&s.fake);
    let model_pos = events
        .iter()
        .position(|e| e == "model")
        .unwrap_or_else(|| panic!("a \"model\" event should be recorded, events: {events:?}"));
    let prompt_pos = events
        .iter()
        .position(|e| e == "prompt")
        .unwrap_or_else(|| panic!("a \"prompt\" event should be recorded, events: {events:?}"));
    assert!(
        model_pos < prompt_pos,
        "model switch should occur before prompt, events: {events:?}"
    );

    let bodies = fake_model_bodies(&s.fake);
    assert_eq!(bodies.len(), 1, "exactly one model switch, got: {bodies:?}");
    let raw = &bodies[0];
    assert!(
        raw.contains(PROVIDER),
        "model body should contain provider {PROVIDER}, got: {raw}"
    );
    assert!(
        raw.contains(MODEL),
        "model body should contain model {MODEL}, got: {raw}"
    );
    assert!(
        raw.contains(VARIANT),
        "model body should contain variant {VARIANT}, got: {raw}"
    );
    let parsed: Value = serde_json::from_str(raw)
        .unwrap_or_else(|err| panic!("model body should be JSON ({err}), got: {raw}"));
    assert_eq!(
        parsed["model"]["providerID"],
        json!(PROVIDER),
        "model body providerID mismatch, got: {parsed}"
    );
    assert_eq!(
        parsed["model"]["id"],
        json!(MODEL),
        "model body id mismatch, got: {parsed}"
    );
    assert_eq!(
        parsed["model"]["variant"],
        json!(VARIANT),
        "model body variant mismatch, got: {parsed}"
    );
}

// ---------------------------------------------------------------------------
// 4. put_after_session_switches_immediately
// ---------------------------------------------------------------------------

#[tokio::test]
async fn put_after_session_switches_immediately() {
    let s = setup().await;

    // Chat once with no settings: no model switch.
    queue_replies(&s.fake, vec!["first".to_owned()]);
    let _ = post_chat_ok(&s, &s.project_id, "First message").await;
    assert!(
        fake_model_bodies(&s.fake).is_empty(),
        "no settings stored, model_bodies should be empty, got: {:?}",
        fake_model_bodies(&s.fake)
    );

    // PUT settings now that a session exists: switch immediately.
    let payload = settings_payload(json!(PROVIDER), json!(MODEL), json!(VARIANT));
    let _echoed = put_settings_ok(&s, &s.project_id, &payload).await;
    assert_eq!(
        fake_model_bodies(&s.fake).len(),
        1,
        "PUT after session should switch model immediately, got: {:?}",
        fake_model_bodies(&s.fake)
    );

    // Chat again: stored model applied before prompting again.
    queue_replies(&s.fake, vec!["second".to_owned()]);
    let _ = post_chat_ok(&s, &s.project_id, "Second message").await;
    assert_eq!(
        fake_model_bodies(&s.fake).len(),
        2,
        "second chat should apply the saved model again, got: {:?}",
        fake_model_bodies(&s.fake)
    );
}

// ---------------------------------------------------------------------------
// 5. clear_settings_stops_model_switch
// ---------------------------------------------------------------------------

#[tokio::test]
async fn clear_settings_stops_model_switch() {
    let s = setup().await;

    // PUT settings, then chat (model applied).
    let payload = settings_payload(json!(PROVIDER), json!(MODEL), json!(VARIANT));
    let _echoed = put_settings_ok(&s, &s.project_id, &payload).await;
    queue_replies(&s.fake, vec!["with model".to_owned()]);
    let _ = post_chat_ok(&s, &s.project_id, "Chat with model").await;
    let count_after_first_chat = fake_model_bodies(&s.fake).len();
    assert_eq!(
        count_after_first_chat, 1,
        "first chat should apply the saved model once, got: {:?}",
        fake_model_bodies(&s.fake)
    );

    // PUT all-null clears -> 200 nulls.
    let clear = settings_payload(Value::Null, Value::Null, Value::Null);
    let echoed = put_settings_ok(&s, &s.project_id, &clear).await;
    assert_settings(&echoed, &Value::Null, &Value::Null, &Value::Null);

    // Chat again: no further model switch.
    queue_replies(&s.fake, vec!["cleared".to_owned()]);
    let _ = post_chat_ok(&s, &s.project_id, "Chat after clear").await;
    assert_eq!(
        fake_model_bodies(&s.fake).len(),
        count_after_first_chat,
        "model_bodies count should be unchanged after clearing settings, got: {:?}",
        fake_model_bodies(&s.fake)
    );
}

// ---------------------------------------------------------------------------
// 6. frontend_hooks
// ---------------------------------------------------------------------------

#[tokio::test]
async fn frontend_hooks() {
    let s = setup().await;
    let (status, _headers, body) = get_text(s.app.clone(), "/app.js").await;
    assert_eq!(status, StatusCode::OK, "GET /app.js should succeed");
    assert!(
        body.contains("/coordinator-chat/settings"),
        "app.js should reference /coordinator-chat/settings"
    );
    assert!(
        body.contains("chat-provider-select"),
        "app.js should contain \"chat-provider-select\""
    );
    assert!(
        body.contains("chat-model-select"),
        "app.js should contain \"chat-model-select\""
    );
    let _ = (&s.root, &s.dir);
}
