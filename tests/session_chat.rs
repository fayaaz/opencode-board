//! RED-phase tests for session chat: prompting a card's existing session.
//!
//! Contract under test (future implementation):
//! - `POST /api/cards/{id}/session-prompt {text}` (auth):
//!   - unknown card -> 404; unauth -> 401; empty/whitespace text -> 400.
//!   - `session_id` null -> 400 `{"error": contains "no session"}`.
//!   - list kind `done` or `blocked` -> 400 `{"error": contains "closed"}`.
//!   - prompt upstream `{"text": <user text verbatim>}` to the card's session
//!     (manual session-chat messages carry no board-context/board-CLI wrapper
//!     and do not rotate the dispatch token); upstream fail -> 502
//!     `{"error": ...}`, card unchanged.
//!   - success -> 200 `{"status":"ok", ...}`; if the card was in `review` it
//!     moves to `in_progress` with `session_seen_active=0`;
//!     `ready`/`in_progress` unchanged.
//! - Frontend: drawer button renamed "View Session" -> "Jump into session"
//!   (app.js + index.html must NOT contain "View Session"); session viewer
//!   composer: app.js contains "session-chat-input" and "/session-prompt".
//!
//! Fake (from tests/real_api_shapes.rs + tests/acceptance.rs via
//! tests/outcome_comments.rs): real shapes; session create
//! `{"data":{"id":"ses_N"}}`; `activate_on_create` (default true) inserts
//! into the active map; prompt records bodies + `fail_prompt` flag returns
//! 500 `{"error":"boom"}`; GET /api/session/active is a map;
//! GET /api/session/{id}/message returns a user+assistant transcript
//! (assistant text "working on it").

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";

// ---------------------------------------------------------------------------
// Temp dirs / DB
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-session-chat-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-session-chat-root-{}",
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
// Fake OpenCode server (real shapes)
// ---------------------------------------------------------------------------

struct FakeState {
    calls: Vec<String>,
    agent_bodies: Vec<String>,
    model_bodies: Vec<String>,
    prompt_bodies: Vec<String>,
    session_bodies: Vec<String>,
    active: HashSet<String>,
    fail_prompt: bool,
    session_counter: u32,
    /// Default true: newly created sessions are immediately active.
    activate_on_create: bool,
    worktree_dir: String,
    project_list: Value,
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

fn invalid_request() -> (StatusCode, Json<Value>) {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "_tag": "InvalidRequestError" })),
    )
}

fn body_text(body: &Bytes) -> String {
    String::from_utf8_lossy(body).into_owned()
}

fn parse_body(raw: &str) -> Option<Value> {
    serde_json::from_str(raw).ok()
}

/// Real agent endpoint: body MUST be exactly `{"agent": "<Agent.ID>"}`.
fn is_valid_agent_body(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    obj.len() == 1
        && obj
            .get("agent")
            .and_then(Value::as_str)
            .is_some_and(|agent| !agent.is_empty())
}

/// Real model endpoint: body MUST be
/// `{"model": {"id": ..., "providerID": ..., "variant": ...?}}`.
fn is_valid_model_body(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    if obj.len() != 1 {
        return false;
    }
    let Some(model) = obj.get("model").and_then(Value::as_object) else {
        return false;
    };
    let allowed: HashSet<&str> = ["id", "providerID", "variant"].into_iter().collect();
    if !model.keys().all(|key| allowed.contains(key.as_str())) {
        return false;
    }
    let id_ok = model
        .get("id")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.is_empty());
    let provider_ok = model
        .get("providerID")
        .and_then(Value::as_str)
        .is_some_and(|provider| !provider.is_empty());
    let variant_ok = model
        .get("variant")
        .map(|variant| variant.as_str().is_some_and(|v| !v.is_empty()))
        .unwrap_or(true);
    id_ok && provider_ok && variant_ok
}

async fn fake_worktree(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let worktree_dir = {
        let mut st = state.lock().expect("fake state lock");
        st.calls
            .push(format!("POST /api/worktree {}", body_text(&body)));
        st.worktree_dir.clone()
    };
    Ok(Json(json!({ "directory": worktree_dir })))
}

async fn fake_create_session(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    let id = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!("POST /api/session {raw}"));
        st.session_bodies.push(raw);
        st.session_counter += 1;
        let id = format!("ses_{}", st.session_counter);
        if st.activate_on_create {
            st.active.insert(id.clone());
        }
        id
    };
    Ok(Json(json!({
        "data": { "id": id, "projectID": "oc-1" }
    })))
}

async fn fake_session_agent(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!("POST /api/session/{id}/agent {raw}"));
        st.agent_bodies.push(raw.clone());
    }
    match parse_body(&raw) {
        Some(value) if is_valid_agent_body(&value) => Ok(Json(json!({ "data": {} }))),
        _ => Err(invalid_request()),
    }
}

async fn fake_session_model(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!("POST /api/session/{id}/model {raw}"));
        st.model_bodies.push(raw.clone());
    }
    match parse_body(&raw) {
        Some(value) if is_valid_model_body(&value) => Ok(Json(json!({ "data": {} }))),
        _ => Err(invalid_request()),
    }
}

async fn fake_session_prompt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    let fail = {
        let mut st = state.lock().expect("fake state lock");
        st.calls
            .push(format!("POST /api/session/{id}/prompt {raw}"));
        st.prompt_bodies.push(raw.clone());
        st.fail_prompt
    };
    if fail {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "boom" })),
        ));
    }
    match parse_body(&raw) {
        Some(value)
            if value
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.is_empty())
                || value
                    .get("files")
                    .and_then(Value::as_array)
                    .is_some_and(|files| !files.is_empty()) =>
        {
            Ok(Json(json!({ "data": {} })))
        }
        _ => Err(invalid_request()),
    }
}

async fn fake_session_interrupt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!(
            "POST /api/session/{id}/interrupt {}",
            body_text(&body)
        ));
        st.active.remove(&id);
    }
    Ok(Json(json!({ "data": {} })))
}

async fn fake_session_active(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let ids = {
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
    Ok(Json(json!({
        "data": [
            { "role": "user", "content": [{ "type": "text", "text": "work on it" }] },
            { "role": "assistant", "content": [{ "type": "text", "text": "working on it" }] }
        ]
    })))
}

async fn fake_info(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push("GET /api/info ".to_owned());
    }
    Ok(Json(json!({ "version": "2.4.5" })))
}

async fn fake_project(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let list = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push("GET /api/project ".to_owned());
        st.project_list.clone()
    };
    Ok(Json(list))
}

async fn spawn_fake_opencode(worktree_dir: &str) -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        calls: Vec::new(),
        agent_bodies: Vec::new(),
        model_bodies: Vec::new(),
        prompt_bodies: Vec::new(),
        session_bodies: Vec::new(),
        active: HashSet::new(),
        fail_prompt: false,
        session_counter: 0,
        activate_on_create: true,
        worktree_dir: worktree_dir.to_owned(),
        project_list: json!([]),
    }));
    let app = Router::new()
        .route("/api/worktree", post(fake_worktree))
        .route("/api/session", post(fake_create_session))
        .route("/api/session/active", get(fake_session_active))
        .route("/api/session/{id}/agent", post(fake_session_agent))
        .route("/api/session/{id}/model", post(fake_session_model))
        .route("/api/session/{id}/prompt", post(fake_session_prompt))
        .route("/api/session/{id}/interrupt", post(fake_session_interrupt))
        .route("/api/session/{id}/message", get(fake_session_messages))
        .route("/api/info", get(fake_info))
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

async fn get_json(app: Router, uri: &str, cookie: Option<&str>) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "GET", uri, cookie, None).await
}

async fn patch_json(
    app: Router,
    uri: &str,
    payload: &Value,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "PATCH", uri, cookie, Some(payload)).await
}

/// GET without any auth cookie, returning raw text (for /app.js and /).
async fn get_text_no_auth(app: Router, uri: &str) -> (StatusCode, HeaderMap, String) {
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
    worktree_dir: String,
}

async fn setup() -> Setup {
    let root = temp_project_root();
    let dir = project_dir(&root, "alpha");
    let worktree_dir = root.join("worktree-task-x").display().to_string();
    let (fake_url, fake) = spawn_fake_opencode(&worktree_dir).await;

    let mut config = Config::for_test(&temp_database_url());
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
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
        worktree_dir,
    }
}

// ---------------------------------------------------------------------------
// Board / card / agent helpers
// ---------------------------------------------------------------------------

async fn get_board_ok(app: Router, cookie: &str, project_id: &str) -> Value {
    let (status, _h, body) = get_json(
        app,
        &format!("/api/projects/{project_id}/board"),
        Some(cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "get board should succeed, got body: {body}"
    );
    body
}

fn lists(board: &Value) -> &Vec<Value> {
    board["lists"]
        .as_array()
        .expect("board.lists should be an array")
}

fn list_by_kind<'a>(board: &'a Value, kind: &str) -> &'a Value {
    lists(board)
        .iter()
        .find(|list| list["kind"].as_str() == Some(kind))
        .unwrap_or_else(|| panic!("board should have a {kind} list, got: {board}"))
}

fn list_id_by_kind(board: &Value, kind: &str) -> String {
    list_by_kind(board, kind)["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{kind} list should have a string id, got: {board}"))
        .to_owned()
}

fn card_ids_in_kind(board: &Value, kind: &str) -> Vec<String> {
    let list = list_by_kind(board, kind);
    list["cards"]
        .as_array()
        .expect("list.cards should be an array")
        .iter()
        .map(|card| {
            card.as_str()
                .map(str::to_owned)
                .or_else(|| card["id"].as_str().map(str::to_owned))
                .unwrap_or_else(|| panic!("board card should have an id, got: {card}"))
        })
        .collect()
}

async fn card_kind(app: Router, cookie: &str, project_id: &str, card_id: &str) -> String {
    let board = get_board_ok(app, cookie, project_id).await;
    for list in lists(&board) {
        let kind = list["kind"]
            .as_str()
            .unwrap_or_else(|| panic!("list should have kind, got: {list}"))
            .to_owned();
        if card_ids_in_kind(&board, &kind).contains(&card_id.to_owned()) {
            return kind;
        }
    }
    panic!("card {card_id} not found on board: {board}");
}

async fn fetch_card_ok(app: Router, cookie: &str, card_id: &str) -> Value {
    let (status, _h, body) = get_json(app, &format!("/api/cards/{card_id}"), Some(cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "get card should succeed, got body: {body}"
    );
    body
}

fn id_of(value: &Value, what: &str) -> String {
    value["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{what} should have a string id, got: {value}"))
        .to_owned()
}

async fn create_card_ok(
    app: Router,
    cookie: &str,
    project_id: &str,
    title: &str,
    description: &str,
) -> Value {
    let (status, _h, body) = post_json(
        app,
        "/api/cards",
        &json!({
            "project_id": project_id,
            "title": title,
            "description": description,
        }),
        Some(cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create card should succeed, got: {body}"
    );
    body
}

/// Create a card and PATCH it into the Ready list; returns the card id.
async fn create_ready_card(
    app: Router,
    cookie: &str,
    project_id: &str,
    title: &str,
    description: &str,
) -> String {
    let card = create_card_ok(app.clone(), cookie, project_id, title, description).await;
    let card_id = id_of(&card, "card");
    let board = get_board_ok(app.clone(), cookie, project_id).await;
    let ready_id = list_id_by_kind(&board, "ready");
    let (status, _h, body) = patch_json(
        app,
        &format!("/api/cards/{card_id}"),
        &json!({ "list_id": ready_id }),
        Some(cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "moving card to Ready should succeed, got: {body}"
    );
    card_id
}

async fn create_agent_ok(app: Router, cookie: &str, project_id: &str, payload: &Value) -> Value {
    // Agents are file-defined: write .opencode/agents/<slug>.md from the
    // payload, then list agents (which syncs files into the read-model).
    let (status, _h, projects) = get_json(app.clone(), "/api/projects", Some(cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "list projects should succeed, got: {projects}"
    );
    let directory = projects
        .as_array()
        .expect("projects array")
        .iter()
        .find(|p| p["id"].as_str() == Some(project_id))
        .and_then(|p| p["directory"].as_str())
        .expect("project directory")
        .to_owned();
    let slug = payload["slug"]
        .as_str()
        .expect("agent payload slug")
        .to_owned();
    let mut md = String::from("---\n");
    if let Some(v) = payload.get("description").and_then(Value::as_str) {
        md.push_str(&format!("description: {v}\n"));
    }
    if let Some(v) = payload.get("mode").and_then(Value::as_str) {
        md.push_str(&format!("mode: {v}\n"));
    }
    match (
        payload.get("provider_id").and_then(Value::as_str),
        payload.get("model_id").and_then(Value::as_str),
    ) {
        (Some(provider), Some(model)) => {
            let variant = payload.get("variant").and_then(Value::as_str).unwrap_or("");
            if variant.is_empty() {
                md.push_str(&format!("model: {provider}/{model}\n"));
            } else {
                md.push_str(&format!("model: {provider}/{model}#{variant}\n"));
            }
        }
        (None, Some(model)) => md.push_str(&format!("model: {model}\n")),
        _ => {}
    }
    if payload.get("enabled") == Some(&Value::Bool(false)) {
        md.push_str("disable: true\n");
    }
    if let Some(v) = payload.get("max_concurrent").and_then(Value::as_i64) {
        md.push_str(&format!("max_concurrent: {v}\n"));
    }
    if let Some(v) = payload.get("color").and_then(Value::as_str) {
        md.push_str(&format!("color: {v}\n"));
    }
    if let Some(v) = payload.get("steps").and_then(Value::as_i64) {
        md.push_str(&format!("steps: {v}\n"));
    }
    md.push_str("---\n\n");
    if let Some(system) = payload.get("system").and_then(Value::as_str) {
        md.push_str(system);
        md.push('\n');
    }
    let agents_dir = std::path::Path::new(&directory)
        .join(".opencode")
        .join("agents");
    std::fs::create_dir_all(&agents_dir).expect("agents dir should be creatable");
    std::fs::write(agents_dir.join(format!("{slug}.md")), md)
        .expect("agent file should be writable");
    let (status, _h, body) = get_json(
        app,
        &format!("/api/projects/{project_id}/agents"),
        Some(cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "list agents should succeed, got: {body}"
    );
    body["agents"]
        .as_array()
        .expect("agents array")
        .iter()
        .find(|a| a["slug"].as_str() == Some(slug.as_str()))
        .cloned()
        .unwrap_or_else(|| panic!("file-defined agent {slug} should be listed, got: {body}"))
}

async fn create_fast_coder(s: &Setup) -> String {
    let agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &json!({
            "slug": "fast-coder",
            "description": "Fast coder",
            "provider_id": "opencode-go",
            "model_id": "deepseek-v4.1-flash",
            "variant": "high",
            "max_concurrent": 2,
        }),
    )
    .await;
    id_of(&agent, "agent")
}

async fn tick_ok(app: Router, cookie: &str) -> Value {
    let (status, _h, body) =
        post_json(app, "/api/coordinator/tick", &json!({}), Some(cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "tick should succeed, got status {status} body: {body}"
    );
    body
}

// ---------------------------------------------------------------------------
// Prompt / drive helpers
// ---------------------------------------------------------------------------

fn prompt_bodies(fake: &Arc<Mutex<FakeState>>) -> Vec<String> {
    fake.lock().expect("fake state lock").prompt_bodies.clone()
}

fn any_prompt_contains(fake: &Arc<Mutex<FakeState>>, needle: &str) -> bool {
    prompt_bodies(fake).iter().any(|b| b.contains(needle))
}

/// Tick 1: dispatch (card Ready-pending, session active in fake by default).
/// Returns the session id.
async fn dispatch_pending(s: &Setup, card_id: &str) -> String {
    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        body["dispatched"],
        json!(1),
        "tick1 should dispatch 1: {body}"
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, card_id).await,
        "ready",
        "card should be Ready-pending after tick1 dispatch"
    );
    let card = fetch_card_ok(s.app.clone(), &s.cookie, card_id).await;
    card["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("dispatched card should have a session_id, got: {card}"))
        .to_owned()
}

/// Tick 2: session still active -> accepted into in_progress.
async fn accept_pending(s: &Setup, card_id: &str, session_id: &str) -> String {
    let tick2 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick2["completed"], json!(0), "tick2: {tick2}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, card_id).await,
        "in_progress",
        "card should be in_progress after tick2 acceptance"
    );
    session_id.to_owned()
}

/// Tick 3: remove session from fake active map -> review.
async fn finish_to_review(s: &Setup, card_id: &str, session_id: &str) {
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.active.remove(session_id);
    }
    let tick3 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick3["completed"], json!(1), "tick3: {tick3}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, card_id).await,
        "review",
        "card should be in Review after tick3"
    );
}

/// Drive a fresh Ready card to in_progress; returns (card_id, session_id).
async fn drive_to_in_progress(s: &Setup, title: &str, description: &str) -> (String, String) {
    let _agent_id = create_fast_coder(s).await;
    let card_id =
        create_ready_card(s.app.clone(), &s.cookie, &s.project_id, title, description).await;
    let session_id = dispatch_pending(s, &card_id).await;
    let session_id = accept_pending(s, &card_id, &session_id).await;
    (card_id, session_id)
}

/// Drive a fresh Ready card all the way to Review; returns (card_id, session_id).
async fn drive_to_review(s: &Setup, title: &str, description: &str) -> (String, String) {
    let (card_id, session_id) = drive_to_in_progress(s, title, description).await;
    finish_to_review(s, &card_id, &session_id).await;
    (card_id, session_id)
}

// ---------------------------------------------------------------------------
// 1. Prompt while in_progress
// ---------------------------------------------------------------------------

#[tokio::test]
async fn prompt_in_progress() {
    let s = setup().await;
    let (card_id, _session_id) =
        drive_to_in_progress(&s, "Prompt in progress", "accept then prompt").await;

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/session-prompt"),
        &json!({ "text": "please also handle edge case X" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "session-prompt on in_progress card should succeed, got status {status} body: {body}"
    );
    assert!(
        body.to_string().contains("\"ok\""),
        "session-prompt success body should contain \"\\\"ok\\\"\" (status ok), got: {body}"
    );
    assert!(
        any_prompt_contains(&s.fake, "please also handle edge case X"),
        "fake prompt bodies should contain the verbatim user text, got: {:?}",
        prompt_bodies(&s.fake)
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "in_progress",
        "card should still be in_progress after prompting"
    );
}

// ---------------------------------------------------------------------------
// 1b. Manual session prompt is sent verbatim (no board context wrapper)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn manual_session_prompt_sent_verbatim_without_board_context() {
    let s = setup().await;
    let (card_id, _session_id) =
        drive_to_in_progress(&s, "Verbatim prompt", "manual chat has no wrapper").await;

    // The token the agent received at dispatch (non-manual prompt keeps it).
    let dispatch_bodies = prompt_bodies(&s.fake);
    let dispatch_text: String = dispatch_bodies
        .iter()
        .map(|raw| {
            serde_json::from_str::<Value>(raw)
                .ok()
                .and_then(|v| v["text"].as_str().map(str::to_owned))
                .unwrap_or_default()
        })
        .find(|text| text.contains("BOARD_TOKEN="))
        .unwrap_or_else(|| {
            panic!("dispatch prompt should carry BOARD_TOKEN=, got: {dispatch_bodies:?}")
        });
    let dispatch_token = dispatch_text
        .split("BOARD_TOKEN=")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or_else(|| panic!("dispatch token should parse, got:\n{dispatch_text}"))
        .to_owned();
    assert!(
        dispatch_text.contains("board-context"),
        "dispatch (non-manual) prompt should still carry board context, got:\n{dispatch_text}"
    );

    let typed = "please also handle edge case X exactly as typed";
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/session-prompt"),
        &json!({ "text": typed }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "manual session-prompt should succeed, got status {status} body: {body}"
    );

    let bodies = prompt_bodies(&s.fake);
    let last: Value =
        serde_json::from_str(bodies.last().expect("manual prompt should reach upstream"))
            .expect("upstream prompt body should be JSON");
    assert_eq!(
        last["text"].as_str(),
        Some(typed),
        "manual session prompt must be sent verbatim with no board context appended, got: {last}"
    );

    // No silent token rotation: the dispatch token the agent already
    // knows must still work (a rotation that is never delivered would
    // leave the agent holding a revoked token).
    let request = Request::builder()
        .method("GET")
        .uri(format!("/api/cards/{card_id}"))
        .header(header::AUTHORIZATION, format!("Bearer {dispatch_token}"))
        .body(Body::empty())
        .expect("request should build");
    let (status, _headers, _bytes) = send(s.app.clone(), request).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "dispatch token should still be valid after a manual session prompt (no silent rotation)"
    );
}

// ---------------------------------------------------------------------------
// 2. Prompt from review reactivates
// ---------------------------------------------------------------------------

#[tokio::test]
async fn prompt_from_review_reactivates() {
    let s = setup().await;
    let (card_id, _session_id) =
        drive_to_review(&s, "Prompt from review", "reactivate on follow-up").await;

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/session-prompt"),
        &json!({ "text": "follow up: fix Y" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "session-prompt on review card should succeed, got status {status} body: {body}"
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "in_progress",
        "card in review should move back to in_progress after session-prompt"
    );
    assert!(
        any_prompt_contains(&s.fake, "follow up: fix Y"),
        "fake prompt bodies should contain the verbatim user text, got: {:?}",
        prompt_bodies(&s.fake)
    );
}

// ---------------------------------------------------------------------------
// 3. Prompt guards: no session / empty text / unknown card / unauth
// ---------------------------------------------------------------------------

#[tokio::test]
async fn prompt_guards() {
    let s = setup().await;
    let _agent_id = create_fast_coder(&s).await;

    // Backlog card (no session) -> 400, error contains "no session".
    let fresh = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Backlog prompt",
        "no session yet",
    )
    .await;
    let backlog_id = id_of(&fresh, "card");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &backlog_id).await,
        "backlog",
        "fresh card should start in backlog"
    );
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{backlog_id}/session-prompt"),
        &json!({ "text": "hello?" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "session-prompt on card without session should be 400, got status {status} body: {body}"
    );
    let error = body["error"]
        .as_str()
        .unwrap_or_else(|| panic!("400 body should have an error string, got: {body}"));
    assert!(
        error.contains("no session"),
        "error should contain \"no session\", got: {error}"
    );

    // Dispatched card (has a session) with empty text -> 400.
    let dispatched_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Dispatched prompt",
        "dispatch me then prompt with empty text",
    )
    .await;
    let _session_id = dispatch_pending(&s, &dispatched_id).await;
    for text in ["", "   "] {
        let (status, _h, body) = post_json(
            s.app.clone(),
            &format!("/api/cards/{dispatched_id}/session-prompt"),
            &json!({ "text": text }),
            Some(&s.cookie),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "session-prompt with empty/whitespace text {text:?} should be 400, got status {status} body: {body}"
        );
    }

    // Unknown card -> 404.
    let unknown_id = Uuid::new_v4().to_string();
    let (status, _h, _body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{unknown_id}/session-prompt"),
        &json!({ "text": "anyone there?" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "session-prompt on unknown card should be 404"
    );

    // Unauthenticated -> 401.
    let (status, _h, _body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{dispatched_id}/session-prompt"),
        &json!({ "text": "anyone there?" }),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unauthenticated session-prompt should be 401"
    );
}

// ---------------------------------------------------------------------------
// 4. Prompt on a done card is closed
// ---------------------------------------------------------------------------

#[tokio::test]
async fn prompt_done_card_closed() {
    let s = setup().await;
    let (card_id, _session_id) = drive_to_review(
        &s,
        "Prompt done card",
        "approve then prompt should be closed",
    )
    .await;

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/approve"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "approve from review should succeed, got status {status} body: {body}"
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "done",
        "card should be done after approve"
    );

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/session-prompt"),
        &json!({ "text": "too late?" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "session-prompt on done card should be 400, got status {status} body: {body}"
    );
    let error = body["error"]
        .as_str()
        .unwrap_or_else(|| panic!("400 body should have an error string, got: {body}"));
    assert!(
        error.contains("closed"),
        "error should contain \"closed\", got: {error}"
    );
}

// ---------------------------------------------------------------------------
// 5. Upstream prompt failure -> 502, card unchanged
// ---------------------------------------------------------------------------

#[tokio::test]
async fn prompt_upstream_failure_502() {
    let s = setup().await;
    let (card_id, _session_id) =
        drive_to_in_progress(&s, "Prompt upstream failure", "upstream will boom").await;

    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.fail_prompt = true;
    }
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/session-prompt"),
        &json!({ "text": "this will fail upstream" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_GATEWAY,
        "session-prompt with failing upstream should be 502, got status {status} body: {body}"
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "in_progress",
        "card should still be in_progress after upstream prompt failure"
    );
}

// ---------------------------------------------------------------------------
// 6. Frontend: drawer rename + session viewer composer
// ---------------------------------------------------------------------------

#[tokio::test]
async fn frontend_rename_and_composer() {
    let s = setup().await;

    let (status, _headers, app_js) = get_text_no_auth(s.app.clone(), "/app.js").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET /app.js should be 200, got status {status}"
    );
    assert!(
        app_js.contains("Jump into session"),
        "app.js should contain \"Jump into session\", got {} chars",
        app_js.chars().count()
    );
    assert!(
        app_js.contains("session-chat-input"),
        "app.js should contain \"session-chat-input\" (session viewer composer), got {} chars",
        app_js.chars().count()
    );
    assert!(
        app_js.contains("/session-prompt"),
        "app.js should contain \"/session-prompt\" (session viewer composer endpoint), got {} chars",
        app_js.chars().count()
    );
    assert!(
        !app_js.contains("View Session"),
        "app.js must NOT contain \"View Session\" (renamed to \"Jump into session\")"
    );

    let (status, _headers, index) = get_text_no_auth(s.app.clone(), "/").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET / should be 200, got status {status}"
    );
    assert!(
        index.contains("Jump into session"),
        "GET / (index.html) should contain \"Jump into session\", got {} chars",
        index.chars().count()
    );
    assert!(
        !index.contains("View Session"),
        "GET / (index.html) must NOT contain \"View Session\" (renamed to \"Jump into session\")"
    );

    let _ = (&s.root, &s.dir, &s.worktree_dir);
}

// ---------------------------------------------------------------------------
// 7. Composer parity: session-prompt forwards attachments (parity 5/6)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn prompt_with_files_forwards_attachments() {
    let s = setup().await;
    let (card_id, _session_id) =
        drive_to_in_progress(&s, "Prompt with files", "files reach the prompt").await;

    // Text + attachment.
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/session-prompt"),
        &json!({
            "text": "see attached",
            "files": [{ "name": "shot.png", "mime": "image/png", "data_base64": "aGVsbG8=" }],
        }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "session-prompt with files should succeed, got status {status} body: {body}"
    );
    assert!(
        any_prompt_contains(&s.fake, "aGVsbG8="),
        "upstream prompt should carry the attachment data, got: {:?}",
        prompt_bodies(&s.fake)
    );
    assert!(
        any_prompt_contains(&s.fake, "shot.png"),
        "upstream prompt should carry the attachment name, got: {:?}",
        prompt_bodies(&s.fake)
    );

    // Files-only (empty text) is allowed when files are present.
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/session-prompt"),
        &json!({
            "text": "",
            "files": [{ "name": "only.png", "mime": "image/png", "data_base64": "aGVsbG8=" }],
        }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "files-only session-prompt should succeed, got status {status} body: {body}"
    );
}

#[tokio::test]
async fn prompt_with_invalid_file_rejected() {
    let s = setup().await;
    let (card_id, _session_id) =
        drive_to_in_progress(&s, "Prompt bad file", "invalid attachment").await;
    let before = prompt_bodies(&s.fake).len();

    let (status, _h, _body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/session-prompt"),
        &json!({
            "text": "see attached",
            "files": [{ "name": "x.png", "mime": "image/png", "data_base64": "!!not-base64!!" }],
        }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "session-prompt with invalid base64 should be 400"
    );
    assert_eq!(
        prompt_bodies(&s.fake).len(),
        before,
        "no upstream prompt should be sent for an invalid attachment"
    );
}

// ---------------------------------------------------------------------------
// 8. Composer parity: Stop interrupts the session without closing the card
// ---------------------------------------------------------------------------

#[tokio::test]
async fn session_interrupt_stops_without_closing_card() {
    let s = setup().await;
    let (card_id, session_id) =
        drive_to_in_progress(&s, "Stop session", "stop but keep card").await;

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/session-interrupt"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "session-interrupt should succeed, got status {status} body: {body}"
    );
    assert_eq!(body["status"], json!("interrupted"), "body: {body}");

    let calls = s.fake.lock().expect("fake state lock").calls.clone();
    assert!(
        calls
            .iter()
            .any(|c| c.contains(&format!("/api/session/{session_id}/interrupt"))),
        "upstream interrupt should have been called, calls: {calls:?}"
    );

    // Unlike drawer Interrupt, Stop keeps the card (and its session) put.
    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert_eq!(
        card["session_id"],
        json!(session_id),
        "card should keep its session after Stop, card: {card}"
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "in_progress",
        "card should stay in_progress after Stop"
    );
}

#[tokio::test]
async fn session_interrupt_guards() {
    let s = setup().await;
    let _agent_id = create_fast_coder(&s).await;

    // Backlog card (no session) -> 400.
    let fresh = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Backlog stop",
        "no session yet",
    )
    .await;
    let backlog_id = id_of(&fresh, "card");
    let (status, _h, _body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{backlog_id}/session-interrupt"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "session-interrupt without a session should be 400"
    );

    // Unknown card -> 404.
    let unknown_id = Uuid::new_v4().to_string();
    let (status, _h, _body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{unknown_id}/session-interrupt"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "unknown card should be 404");
}
