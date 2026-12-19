//! RED-phase tests for Coordinator "outcome" comments.
//!
//! Contract under test (future implementation):
//! - Coordinator creates system comments (author_name="Coordinator",
//!   author_id NULL, sent_to_agent=true, sent_at set) on transitions:
//!   accept (Ready-pending->in_progress): body contains "accepted", agent
//!   slug, session id.
//!   finish (in_progress->review): body contains "finished", slug, and appended
//!   final assistant summary text from transcript (best-effort: fetch fail ->
//!   still move + comment without summary).
//!   dispatch failure (->blocked): body contains "failed" and underlying error.
//!   never-started timeout (->blocked): body contains "never started".
//!   interrupt (user): body contains "Interrupted" and interrupting user's name.
//! - Outcome comments appear in GET /api/cards/{id}/comments like normal
//!   comments. They are sent_to_agent=1 so prompt-inclusion
//!   (dispatch/request-changes include_comments) must exclude them.
//! - User drag moves (PATCH list) create NO comment.
//! - Frontend: app.js contains "Coordinator" and "outcome".
//!
//! NOTE: migrations/0005_comments.sql declares `author_id TEXT NOT NULL`,
//! so author_id NULL for system comments will require a migration (or the
//! implementation must otherwise make the column nullable for these rows).
//!
//! Fake merges tests/real_api_shapes.rs + tests/acceptance.rs:
//! session create `{"data":{"id":"ses_N"}}` (records body incl. directory),
//! `activate_on_create` flag (default true) controls active-map insertion,
//! strict agent/model bodies, prompt records bodies + `fail_prompt` flag
//! returns 500 `{"error":"boom"}`, GET /api/session/active is a map,
//! GET /api/session/{id}/message returns a fixed transcript (or 500 when
//! `fail_messages` is set).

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
const SUMMARY: &str = "Refactored the parser; tests pass";

// ---------------------------------------------------------------------------
// Temp dirs / DB
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-outcome-comments-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-outcome-comments-root-{}",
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
    fail_messages: bool,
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
        // Record the create body verbatim (incl. any `directory` field).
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
                .is_some_and(|text| !text.is_empty()) =>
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
    let fail = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!("GET /api/session/{id}/message "));
        st.fail_messages
    };
    if fail {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "boom" })),
        ));
    }
    Ok(Json(json!({
        "data": [
            { "role": "user", "content": [{ "type": "text", "text": "work on it" }] },
            { "role": "assistant", "content": [{ "type": "text", "text": SUMMARY }] }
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
        fail_messages: false,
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

/// GET without any auth cookie, returning raw text (for /app.js).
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

async fn setup_with_timeout(acceptance_timeout_secs: u64) -> Setup {
    let root = temp_project_root();
    let dir = project_dir(&root, "alpha");
    let worktree_dir = root.join("worktree-task-x").display().to_string();
    let (fake_url, fake) = spawn_fake_opencode(&worktree_dir).await;

    let mut config = Config::for_test(&temp_database_url());
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    config.acceptance_timeout_secs = acceptance_timeout_secs;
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

async fn setup() -> Setup {
    setup_with_timeout(900).await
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
    let (status, _h, body) = request_json(
        s.app.clone(),
        "PUT",
        &format!("/api/projects/{}/settings", s.project_id),
        Some(&s.cookie),
        Some(&json!({"ticket_start": {"default_agent": "fast-coder"}})),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "setting the project default agent should succeed, got: {body}"
    );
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
// Comment / prompt helpers + drive helpers
// ---------------------------------------------------------------------------

async fn list_comments_ok(s: &Setup, card_id: &str) -> Vec<Value> {
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/comments"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "list comments should succeed, got status {status} body: {body}"
    );
    body.as_array()
        .unwrap_or_else(|| panic!("list comments should return an array, got: {body}"))
        .clone()
}

fn coordinator_comments(comments: &[Value]) -> Vec<&Value> {
    comments
        .iter()
        .filter(|c| c["author_name"].as_str() == Some("Coordinator"))
        .collect()
}

fn find_coordinator_comment<'a>(comments: &'a [Value], needles: &[&str]) -> Option<&'a Value> {
    coordinator_comments(comments).into_iter().find(|c| {
        let body = c["body"].as_str().unwrap_or("");
        needles.iter().all(|n| body.contains(n))
    })
}

fn last_prompt_text(fake: &Arc<Mutex<FakeState>>) -> String {
    let bodies = fake.lock().expect("fake state lock").prompt_bodies.clone();
    let raw = bodies
        .last()
        .expect("expected at least one recorded prompt body");
    let parsed: Value = serde_json::from_str(raw)
        .unwrap_or_else(|err| panic!("recorded prompt body should be JSON ({err}), got: {raw}"));
    parsed["text"]
        .as_str()
        .unwrap_or_else(|| panic!("prompt body should have text, got: {parsed}"))
        .to_owned()
}

/// Tick 1: dispatch (card Ready-pending, session active in fake by default).
/// Returns (card_id, session_id).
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

/// Drive a fresh Ready card all the way to Review; returns (card_id, session_id).
async fn drive_to_review(s: &Setup, card_id: &str) -> String {
    let session_id = dispatch_pending(s, card_id).await;
    let session_id = accept_pending(s, card_id, &session_id).await;
    finish_to_review(s, card_id, &session_id).await;
    session_id
}

// ---------------------------------------------------------------------------
// 1. Acceptance comment
// ---------------------------------------------------------------------------

#[tokio::test]
async fn acceptance_comment() {
    let s = setup().await;
    let _agent_id = create_fast_coder(&s).await;
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Accept me",
        "Should produce an accepted comment",
    )
    .await;

    let session_id = dispatch_pending(&s, &card_id).await;
    let _ = accept_pending(&s, &card_id, &session_id).await;

    let comments = list_comments_ok(&s, &card_id).await;
    let coords = coordinator_comments(&comments);
    assert!(
        !coords.is_empty(),
        "expected >=1 Coordinator comment after acceptance, got comments: {comments:?}"
    );
    let comment = find_coordinator_comment(&comments, &["accepted", "fast-coder", &session_id])
        .unwrap_or_else(|| panic!(
            "expected a Coordinator comment containing \"accepted\", \"fast-coder\" and session id {session_id}, got: {comments:?}"
        ));
    assert_eq!(
        comment["sent_to_agent"],
        json!(true),
        "outcome comment should be sent_to_agent:true, got: {comment}"
    );
    assert!(
        comment["author_id"].is_null(),
        "outcome comment author_id should be NULL (system comment), got: {comment}"
    );
    let sent_at = comment["sent_at"]
        .as_str()
        .unwrap_or_else(|| panic!("outcome comment should have a string sent_at, got: {comment}"));
    assert!(
        !sent_at.is_empty(),
        "sent_at should be non-empty, got: {comment}"
    );
}

// ---------------------------------------------------------------------------
// 2. Completion comment with summary
// ---------------------------------------------------------------------------

#[tokio::test]
async fn completion_comment_with_summary() {
    let s = setup().await;
    let _agent_id = create_fast_coder(&s).await;
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Finish me",
        "Should produce a finished comment with summary",
    )
    .await;

    let _session_id = drive_to_review(&s, &card_id).await;

    let comments = list_comments_ok(&s, &card_id).await;
    let comment = find_coordinator_comment(&comments, &["finished", "fast-coder", SUMMARY])
        .unwrap_or_else(|| panic!(
            "expected a Coordinator comment containing \"finished\", \"fast-coder\" and summary {SUMMARY:?}, got: {comments:?}"
        ));
    assert_eq!(comment["sent_to_agent"], json!(true), "comment: {comment}");
}

// ---------------------------------------------------------------------------
// 3. Completion comment when transcript fetch fails (best-effort)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn completion_comment_when_transcript_fails() {
    let s = setup().await;
    let _agent_id = create_fast_coder(&s).await;
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Finish despite transcript failure",
        "Summary fetch will fail; card should still move",
    )
    .await;

    let session_id = dispatch_pending(&s, &card_id).await;
    let session_id = accept_pending(&s, &card_id, &session_id).await;
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.fail_messages = true;
    }
    finish_to_review(&s, &card_id, &session_id).await;

    let comments = list_comments_ok(&s, &card_id).await;
    let comment = find_coordinator_comment(&comments, &["finished", "fast-coder"])
        .unwrap_or_else(|| panic!(
            "expected a Coordinator \"finished\" comment even when transcript fetch fails, got: {comments:?}"
        ));
    assert_eq!(comment["sent_to_agent"], json!(true), "comment: {comment}");
}

// ---------------------------------------------------------------------------
// 4. Dispatch failure comment
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dispatch_failure_comment() {
    let s = setup().await;
    let _agent_id = create_fast_coder(&s).await;
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Fail to dispatch",
        "Prompt will boom",
    )
    .await;

    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.fail_prompt = true;
    }
    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(body["failed"], json!(1), "tick: {body}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "blocked",
        "card should be blocked after dispatch failure"
    );

    let comments = list_comments_ok(&s, &card_id).await;
    let comment = find_coordinator_comment(&comments, &["failed", "boom"])
        .unwrap_or_else(|| panic!(
            "expected a Coordinator comment containing \"failed\" and underlying error \"boom\", got: {comments:?}"
        ));
    assert_eq!(comment["sent_to_agent"], json!(true), "comment: {comment}");
}

// ---------------------------------------------------------------------------
// 5. Never-started timeout comment
// ---------------------------------------------------------------------------

#[tokio::test]
async fn never_started_comment() {
    let s = setup_with_timeout(0).await;
    let _agent_id = create_fast_coder(&s).await;
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.activate_on_create = false;
    }
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Never starts",
        "Session will never activate",
    )
    .await;

    let _session_id = dispatch_pending(&s, &card_id).await;

    let tick2 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick2["failed"], json!(1), "tick2: {tick2}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "blocked",
        "never-started card should be blocked after timeout"
    );

    let comments = list_comments_ok(&s, &card_id).await;
    let comment = find_coordinator_comment(&comments, &["never started"]).unwrap_or_else(|| {
        panic!("expected a Coordinator comment containing \"never started\", got: {comments:?}")
    });
    assert_eq!(comment["sent_to_agent"], json!(true), "comment: {comment}");
}

// ---------------------------------------------------------------------------
// 6. Interrupt comment
// ---------------------------------------------------------------------------

#[tokio::test]
async fn interrupt_comment() {
    let s = setup().await;
    let _agent_id = create_fast_coder(&s).await;
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Interrupt me",
        "User will interrupt the accepted card",
    )
    .await;

    let session_id = dispatch_pending(&s, &card_id).await;
    let _ = accept_pending(&s, &card_id, &session_id).await;

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/interrupt"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "interrupt should succeed, got status {status} body: {body}"
    );

    let comments = list_comments_ok(&s, &card_id).await;
    let comment = find_coordinator_comment(&comments, &["Interrupted", NAME])
        .unwrap_or_else(|| panic!(
            "expected a Coordinator comment containing \"Interrupted\" and interrupting user {NAME:?}, got: {comments:?}"
        ));
    assert_eq!(comment["sent_to_agent"], json!(true), "comment: {comment}");
}

// ---------------------------------------------------------------------------
// 7. Outcome comments excluded from follow-up prompt
// ---------------------------------------------------------------------------

#[tokio::test]
async fn outcome_comments_excluded_from_followup_prompt() {
    let s = setup().await;
    let _agent_id = create_fast_coder(&s).await;
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Follow-up work",
        "Outcome comment must not leak into the next prompt",
    )
    .await;

    let _session_id = drive_to_review(&s, &card_id).await;

    // Precondition (makes this test RED today): the finished outcome comment
    // carrying the summary exists on the card.
    let before = list_comments_ok(&s, &card_id).await;
    assert!(
        find_coordinator_comment(&before, &["finished", SUMMARY]).is_some(),
        "precondition: finished outcome comment with summary should exist, got: {before:?}"
    );

    // User adds a normal (unsent) comment.
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/comments"),
        &json!({ "body": "please also update docs" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "user comment should be created, got status {status} body: {body}"
    );

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/request-changes"),
        &json!({ "feedback": "one more thing", "include_comments": true }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "request-changes should succeed, got status {status} body: {body}"
    );

    let last_text = last_prompt_text(&s.fake);
    assert!(
        last_text.contains("please also update docs"),
        "follow-up prompt should contain the unsent user comment, got: {last_text}"
    );
    assert!(
        !last_text.contains("Refactored the parser"),
        "follow-up prompt must NOT contain the outcome-comment summary, got: {last_text}"
    );
}

// ---------------------------------------------------------------------------
// 8. User drag move creates no outcome comment
// ---------------------------------------------------------------------------

#[tokio::test]
async fn user_drag_move_no_outcome_comment() {
    let s = setup().await;

    let card = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Dragged card",
        "Moved by user only",
    )
    .await;
    let card_id = id_of(&card, "card");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "backlog",
        "new card should start in backlog"
    );

    let board = get_board_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    let ready_id = list_id_by_kind(&board, "ready");
    let (status, _h, body) = patch_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "list_id": ready_id }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "drag move to Ready via PATCH should succeed, got: {body}"
    );

    let comments = list_comments_ok(&s, &card_id).await;
    assert!(
        comments.is_empty(),
        "user drag move (PATCH list) must create NO comment, got: {comments:?}"
    );
}

// ---------------------------------------------------------------------------
// 9. Frontend hooks
// ---------------------------------------------------------------------------

#[tokio::test]
async fn frontend_hooks() {
    let s = setup().await;

    let (status, _headers, body) = get_text_no_auth(s.app.clone(), "/app.js").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET /app.js should be 200, body: {body}"
    );
    assert!(
        body.contains("Coordinator"),
        "app.js should contain \"Coordinator\" (outcome comments UI), got {} chars",
        body.chars().count()
    );
    assert!(
        body.contains("outcome"),
        "app.js should contain \"outcome\" (outcome comments UI), got {} chars",
        body.chars().count()
    );

    let _ = (&s.root, &s.dir, &s.worktree_dir);
}
