//! RED-phase tests for card comments.
//!
//! Contract under test (future implementation):
//! - Migration table `card_comments(id, card_id FK CASCADE, author_id FK users,
//!   author_name TEXT, body TEXT, sent_to_agent INTEGER DEFAULT 0,
//!   sent_at TEXT NULL, created_at TEXT)`.
//! - `POST /api/cards/{id}/comments {body}` (auth): 201 comment JSON
//!   `{id,card_id,author_id,author_name,body,sent_to_agent:false,sent_at:null,created_at}`;
//!   empty/whitespace body -> 400; unknown card -> 404; unauth -> 401.
//! - `GET /api/cards/{id}/comments` (auth): 200 array ASC by created_at;
//!   unknown card -> 404.
//! - `DELETE /api/cards/{id}/comments/{commentId}` (auth): author OR admin ->
//!   200 `{"status":"ok"}`; other user -> 403; unknown comment/card -> 404.
//! - `POST /api/cards/{id}/comments/{commentId}/send-to-agent` (auth): card must
//!   have session_id AND list kind in (in_progress, review) OR be
//!   Ready-with-session (pending acceptance; list unchanged) else 400; comment
//!   must exist on card else 404; already sent_to_agent -> 400 error contains
//!   "already sent"; prompts session `{"text": contains comment body}`;
//!   upstream fail -> 502 and NOT marked; success -> 200 comment with
//!   sent_to_agent:true, sent_at set; if card was in review -> moves to
//!   in_progress list.
//! - Dispatch inclusion: when coordinator dispatch prompts a session, prompt
//!   text MUST include all unsent comments on that card; after successful
//!   prompt mark those comments sent_to_agent=true+sent_at. On prompt failure
//!   (card->blocked) comments remain unsent.
//! - `POST /api/cards/{id}/request-changes` extended: optional
//!   `"include_comments": bool` (default false). When true: prompt text =
//!   feedback + all unsent comment bodies; on success mark them sent. When
//!   false/absent: prompt is feedback only, comments untouched. Upstream
//!   fail -> 502, nothing marked (existing semantics).
//! - Frontend: GET /app.js body contains "/comments" and "Send to agent".
//!
//! Fake OpenCode server uses strict-ish real shapes (mirroring
//! `tests/real_api_shapes.rs`): session create
//! `{"data":{"id":"ses_real_1"}}`, agent `{"agent":slug}`, model nested,
//! active `{"data":{"ses_real_1":{"type":"running"}}}` map, prompt records
//! bodies. Worktree not needed — tests use unsynced projects.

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
// base64("opencode:testpw") == "b3BlbmNvZGU6dGVzdHB3"
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";

const REAL_SESSION_ID: &str = "ses_real_1";

// ---------------------------------------------------------------------------
// Temp dirs / DB (mirroring tests/coordinator.rs, tests/real_api_shapes.rs)
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path =
        std::env::temp_dir().join(format!("opencode-board-comments-{}.sqlite", Uuid::new_v4()));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root =
        std::env::temp_dir().join(format!("opencode-board-comments-root-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&root).expect("project root should be creatable");
    std::fs::canonicalize(&root).expect("project root should canonicalize")
}

fn project_dir(root: &Path, name: &str) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).expect("project dir should be creatable");
    std::fs::canonicalize(&dir).expect("project dir should canonicalize")
}

// ---------------------------------------------------------------------------
// Strict-ish fake OpenCode server (real shapes; prompt_bodies recorded,
// active set toggleable, fail_prompt toggleable)
// ---------------------------------------------------------------------------

struct FakeState {
    calls: Vec<String>,
    prompt_bodies: Vec<String>,
    active: HashSet<String>,
    fail_prompt: bool,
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
    let Some(model) = obj.get("model") else {
        return false;
    };
    let Some(model) = model.as_object() else {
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
        st.active.insert(REAL_SESSION_ID.to_owned());
    }
    // Real shape: the session is wrapped in `data`.
    Ok(Json(json!({
        "data": { "id": REAL_SESSION_ID, "projectID": "oc-1" }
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
    // Real shape: `data` is an object keyed by session ID, NOT an array.
    let mut map = serde_json::Map::new();
    for id in ids {
        map.insert(id, json!({ "type": "running" }));
    }
    Ok(Json(json!({ "data": Value::Object(map) })))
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

async fn spawn_fake_opencode() -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        calls: Vec::new(),
        prompt_bodies: Vec::new(),
        active: HashSet::new(),
        fail_prompt: false,
        project_list: json!([]),
    }));
    let app = Router::new()
        .route("/api/session", post(fake_create_session))
        .route("/api/session/active", get(fake_session_active))
        .route("/api/session/{id}/agent", post(fake_session_agent))
        .route("/api/session/{id}/model", post(fake_session_model))
        .route("/api/session/{id}/prompt", post(fake_session_prompt))
        .route("/api/session/{id}/interrupt", post(fake_session_interrupt))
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
// App helpers (mirroring tests/coordinator.rs / real_api_shapes.rs)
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

async fn delete_json(
    app: Router,
    uri: &str,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "DELETE", uri, cookie, None).await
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
    db_url: String,
}

async fn setup() -> Setup {
    let root = temp_project_root();
    let dir = project_dir(&root, "alpha");
    let (fake_url, fake) = spawn_fake_opencode().await;

    let db_url = temp_database_url();
    let mut config = Config::for_test(&db_url);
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
        db_url,
    }
}

// ---------------------------------------------------------------------------
// Board / card / agent helpers (mirroring tests/coordinator.rs)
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

/// Move an existing card into the Ready list.
async fn move_to_ready(s: &Setup, card_id: &str) {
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
        "moving card to Ready should succeed, got: {body}"
    );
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

/// Dispatch a Ready card (asserting exactly 1 dispatched). Under the
/// acceptance gate the card stays Ready-pending (session_id set) until a
/// further tick sees its session active.
async fn dispatch_ok(s: &Setup, card_id: &str) {
    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        body["dispatched"],
        json!(1),
        "tick should dispatch 1: {body}"
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, card_id).await,
        "ready",
        "card should be Ready-pending after dispatch"
    );
    let card = fetch_card_ok(s.app.clone(), &s.cookie, card_id).await;
    assert_eq!(
        card["session_id"],
        json!(REAL_SESSION_ID),
        "dispatched card should have the fake session id, got: {card}"
    );
}

/// Drive a just-dispatched (Ready-pending) card to Review: a tick while its
/// session is still active (accept step -> in_progress, marks seen-active),
/// then clear fake active and tick again.
async fn drive_to_review(s: &Setup, card_id: &str) {
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, card_id).await,
        "ready",
        "card should be Ready-pending before driving to review"
    );
    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        body["completed"],
        json!(0),
        "tick while session active should complete nothing, got: {body}"
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, card_id).await,
        "in_progress",
        "card should be in_progress after acceptance tick"
    );
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.active.clear();
    }
    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        body["completed"],
        json!(1),
        "tick after session disappears should complete 1, got: {body}"
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, card_id).await,
        "review",
        "card should be in Review after seen-active session disappears"
    );
}

fn prompt_bodies(fake: &Arc<Mutex<FakeState>>) -> Vec<String> {
    fake.lock().expect("fake state lock").prompt_bodies.clone()
}

fn joined_prompt_bodies(fake: &Arc<Mutex<FakeState>>) -> String {
    prompt_bodies(fake).join("\n")
}

fn last_prompt_text(fake: &Arc<Mutex<FakeState>>) -> String {
    let bodies = prompt_bodies(fake);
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

fn extract_board_token(prompt: &str) -> Option<String> {
    prompt.split("BOARD_TOKEN=").nth(1).map(|rest| {
        rest.chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
    })
}

async fn get_card_with_bearer(app: Router, card_id: &str, token: &str) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("GET")
        .uri(format!("/api/cards/{card_id}"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("request should build");
    let (status, _headers, bytes) = send(app, request).await;
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

// ---------------------------------------------------------------------------
// Comment helpers
// ---------------------------------------------------------------------------

async fn create_comment_ok(app: Router, cookie: &str, card_id: &str, body_text: &str) -> Value {
    let (status, _h, body) = post_json(
        app,
        &format!("/api/cards/{card_id}/comments"),
        &json!({ "body": body_text }),
        Some(cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create comment should succeed, got status {status} body: {body}"
    );
    body
}

async fn create_comment_ok_setup(s: &Setup, card_id: &str, body_text: &str) -> Value {
    create_comment_ok(s.app.clone(), &s.cookie, card_id, body_text).await
}

async fn list_comments_ok(app: Router, cookie: &str, card_id: &str) -> Vec<Value> {
    let (status, _h, body) =
        get_json(app, &format!("/api/cards/{card_id}/comments"), Some(cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "list comments should succeed, got status {status} body: {body}"
    );
    body.as_array()
        .unwrap_or_else(|| panic!("list comments should return an array, got: {body}"))
        .clone()
}

async fn list_comments_ok_setup(s: &Setup, card_id: &str) -> Vec<Value> {
    list_comments_ok(s.app.clone(), &s.cookie, card_id).await
}

fn assert_comment_unsent(comment: &Value) {
    assert_eq!(
        comment["sent_to_agent"],
        json!(false),
        "comment should be unsent, got: {comment}"
    );
    assert!(
        comment["sent_at"].is_null(),
        "unsent comment should have null sent_at, got: {comment}"
    );
}

fn assert_comment_sent(comment: &Value) {
    assert_eq!(
        comment["sent_to_agent"],
        json!(true),
        "comment should be sent_to_agent:true, got: {comment}"
    );
    let sent_at = comment["sent_at"]
        .as_str()
        .unwrap_or_else(|| panic!("sent comment should have a string sent_at, got: {comment}"));
    assert!(
        !sent_at.is_empty(),
        "sent_at should be non-empty, got: {comment}"
    );
}

// ---------------------------------------------------------------------------
// 1. Create and list comments in order (+ validation / 404 / 401)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn create_and_list_comments_in_order() {
    let s = setup().await;

    let card = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Commented card",
        "Read my comments",
    )
    .await;
    let card_id = id_of(&card, "card");

    // Unauthenticated POST -> 401.
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/comments"),
        &json!({ "body": "should be rejected" }),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unauthenticated create comment should be 401, got body: {body}"
    );

    // Empty / whitespace body -> 400.
    for bad_body in ["", "   "] {
        let (status, _h, body) = post_json(
            s.app.clone(),
            &format!("/api/cards/{card_id}/comments"),
            &json!({ "body": bad_body }),
            Some(&s.cookie),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "empty/whitespace comment body {bad_body:?} should be 400, got body: {body}"
        );
    }

    // Unknown card: POST -> 404 and GET -> 404.
    let unknown_id = Uuid::new_v4().to_string();
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{unknown_id}/comments"),
        &json!({ "body": "anyone home?" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "create comment on unknown card should be 404, got body: {body}"
    );
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{unknown_id}/comments"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "list comments on unknown card should be 404, got body: {body}"
    );

    // Two comments -> 201 with expected fields.
    let first = create_comment_ok_setup(&s, &card_id, "first comment").await;
    let second = create_comment_ok_setup(&s, &card_id, "second comment").await;

    for (comment, expected_body) in [(&first, "first comment"), (&second, "second comment")] {
        assert!(
            comment["id"].as_str().is_some_and(|id| !id.is_empty()),
            "comment should have a non-empty string id, got: {comment}"
        );
        assert_eq!(comment["card_id"], json!(card_id), "comment: {comment}");
        assert!(
            comment["author_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty()),
            "comment should have a non-empty string author_id, got: {comment}"
        );
        assert_eq!(
            comment["author_name"],
            json!(NAME),
            "author_name should equal the bootstrap admin name ({NAME}), got: {comment}"
        );
        assert_eq!(comment["body"], json!(expected_body), "comment: {comment}");
        assert_comment_unsent(comment);
        assert!(
            comment["created_at"]
                .as_str()
                .is_some_and(|ts| !ts.is_empty()),
            "comment should have a non-empty created_at, got: {comment}"
        );
    }
    assert_ne!(
        first["id"], second["id"],
        "comments should have distinct ids: {first} vs {second}"
    );

    // GET list: oldest-first order, still unsent.
    let listed = list_comments_ok_setup(&s, &card_id).await;
    assert_eq!(listed.len(), 2, "listed comments: {listed:?}");
    assert_eq!(listed[0]["id"], first["id"], "listed: {listed:?}");
    assert_eq!(
        listed[0]["body"],
        json!("first comment"),
        "listed: {listed:?}"
    );
    assert_eq!(listed[1]["id"], second["id"], "listed: {listed:?}");
    assert_eq!(
        listed[1]["body"],
        json!("second comment"),
        "listed: {listed:?}"
    );
    for comment in &listed {
        assert_comment_unsent(comment);
    }
}

// ---------------------------------------------------------------------------
// 2. Delete permissions: other user -> 403; admin (author) -> 200; again -> 404
// ---------------------------------------------------------------------------

#[tokio::test]
async fn delete_permissions() {
    let s = setup().await;

    let card = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Deletable comments",
        "Who may delete?",
    )
    .await;
    let card_id = id_of(&card, "card");

    // Comment authored by the bootstrap admin.
    let comment = create_comment_ok_setup(&s, &card_id, "admin's comment").await;
    let comment_id = id_of(&comment, "comment");

    // Create a member user via POST /api/users (as admin), then log in.
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/users",
        &json!({
            "email": "member@example.com",
            "name": "Member User",
            "password": "member-password-123",
        }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "admin creating member user should succeed, got body: {body}"
    );
    let (status, headers, body) = post_json(
        s.app.clone(),
        "/api/auth/login",
        &json!({ "email": "member@example.com", "password": "member-password-123" }),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "member login should succeed, got body: {body}"
    );
    let member_cookie = session_cookie_pair(&headers);

    // Member trying to delete the admin's comment -> 403.
    let (status, _h, body) = delete_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/comments/{comment_id}"),
        Some(&member_cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "member deleting admin's comment should be 403, got body: {body}"
    );

    // Comment still there.
    let listed = list_comments_ok_setup(&s, &card_id).await;
    assert_eq!(
        listed.len(),
        1,
        "comment should survive failed delete: {listed:?}"
    );

    // Admin deletes own comment -> 200 {"status":"ok"}.
    let (status, _h, body) = delete_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/comments/{comment_id}"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "admin deleting own comment should succeed, got body: {body}"
    );
    assert_eq!(body["status"], json!("ok"), "delete body: {body}");

    let listed = list_comments_ok_setup(&s, &card_id).await;
    assert!(
        listed.is_empty(),
        "list should be empty after delete: {listed:?}"
    );

    // Deleting again -> 404.
    let (status, _h, body) = delete_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/comments/{comment_id}"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "deleting an already-deleted comment should be 404, got body: {body}"
    );
}

// ---------------------------------------------------------------------------
// 3. Dispatch includes unsent comments and marks them sent
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dispatch_includes_and_marks_comments() {
    let s = setup().await;

    // Backlog card + comment, then move to Ready, add agent, tick.
    let card = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Style the app",
        "Make it pretty",
    )
    .await;
    let card_id = id_of(&card, "card");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "backlog",
        "new card should start in backlog"
    );
    let comment = create_comment_ok_setup(&s, &card_id, "Prefer dark mode please").await;
    let comment_id = id_of(&comment, "comment");

    move_to_ready(&s, &card_id).await;
    let _agent_id = create_fast_coder(&s).await;

    dispatch_ok(&s, &card_id).await;

    // Fake prompt(s) joined contain the comment body.
    let joined = joined_prompt_bodies(&s.fake);
    assert!(
        joined.contains("Prefer dark mode please"),
        "dispatch prompt should include the unsent comment body, got prompts: {joined}"
    );

    // Comment now marked sent.
    let listed = list_comments_ok_setup(&s, &card_id).await;
    assert_eq!(listed.len(), 1, "listed: {listed:?}");
    assert_eq!(listed[0]["id"], json!(comment_id), "listed: {listed:?}");
    assert_comment_sent(&listed[0]);
}

// ---------------------------------------------------------------------------
// 4. Dispatch prompt failure leaves comments unsent (card -> blocked)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dispatch_prompt_failure_leaves_comments_unsent() {
    let s = setup().await;

    let card = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Will fail",
        "Prompt will boom",
    )
    .await;
    let card_id = id_of(&card, "card");
    let comment = create_comment_ok_setup(&s, &card_id, "note before failure").await;
    let comment_id = id_of(&comment, "comment");

    move_to_ready(&s, &card_id).await;
    let _agent_id = create_fast_coder(&s).await;

    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.fail_prompt = true;
    }
    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(body["dispatched"], json!(0), "tick body: {body}");
    assert_eq!(body["failed"], json!(1), "tick body: {body}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "blocked",
        "card should be blocked after prompt failure"
    );

    // Comment remains unsent. Filter to user comments: the Coordinator
    // "Dispatch failed" outcome comment also appears in the listing.
    let listed_all = list_comments_ok_setup(&s, &card_id).await;
    let listed: Vec<Value> = listed_all
        .into_iter()
        .filter(|c| c["author_name"].as_str() != Some("Coordinator"))
        .collect();
    assert_eq!(listed.len(), 1, "listed: {listed:?}");
    assert_eq!(listed[0]["id"], json!(comment_id), "listed: {listed:?}");
    assert_comment_unsent(&listed[0]);
}

// ---------------------------------------------------------------------------
// 5. Send-to-agent from Ready-pending (just dispatched, not yet accepted);
//    second send -> 400 "already sent"
// ---------------------------------------------------------------------------

#[tokio::test]
async fn send_to_agent_in_progress() {
    let s = setup().await;
    let _agent_id = create_fast_coder(&s).await;

    // Dispatch first (no comments yet) — card is Ready-pending after the
    // dispatch tick — then add a comment.
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Running work",
        "Already going",
    )
    .await;
    dispatch_ok(&s, &card_id).await;

    let comment = create_comment_ok_setup(&s, &card_id, "send this note to the agent").await;
    let comment_id = id_of(&comment, "comment");
    assert_comment_unsent(&comment);

    // Send -> 200, sent_to_agent:true, sent_at set.
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/comments/{comment_id}/send-to-agent"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "send-to-agent from Ready-pending (session set) should succeed, got body: {body}"
    );
    assert_eq!(body["id"], json!(comment_id), "send body: {body}");
    assert_comment_sent(&body);

    // Send from Ready-pending leaves the list unchanged (still Ready).
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "ready",
        "card should remain Ready after send-to-agent from Ready-pending"
    );

    // Fake prompt bodies contain the comment text.
    let joined = joined_prompt_bodies(&s.fake);
    assert!(
        joined.contains("send this note to the agent"),
        "fake prompt bodies should contain the comment text, got: {joined}"
    );

    // Sending again -> 400 containing "already sent".
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/comments/{comment_id}/send-to-agent"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "second send-to-agent should be 400, got body: {body}"
    );
    assert!(
        body.to_string().contains("already sent"),
        "second send error should contain \"already sent\", got body: {body}"
    );
}

// ---------------------------------------------------------------------------
// 6. Send-to-agent from review moves card to in_progress
// ---------------------------------------------------------------------------

#[tokio::test]
async fn send_to_agent_from_review_moves_to_in_progress() {
    let s = setup().await;
    let _agent_id = create_fast_coder(&s).await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Review work",
        "First attempt done",
    )
    .await;
    dispatch_ok(&s, &card_id).await;
    // Tick (active seen); fake removes active; tick -> card review.
    drive_to_review(&s, &card_id).await;

    let comment = create_comment_ok_setup(&s, &card_id, "review note for the agent").await;
    let comment_id = id_of(&comment, "comment");

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/comments/{comment_id}/send-to-agent"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "send-to-agent from review should succeed, got body: {body}"
    );
    assert_eq!(body["id"], json!(comment_id), "send body: {body}");
    assert_comment_sent(&body);

    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "in_progress",
        "card should move back to in_progress after send-to-agent from review"
    );

    let joined = joined_prompt_bodies(&s.fake);
    assert!(
        joined.contains("review note for the agent"),
        "fake prompt bodies should contain the comment text, got: {joined}"
    );
    let last_text = last_prompt_text(&s.fake);
    assert!(
        last_text.contains("review note for the agent"),
        "last prompt should contain the comment text, got: {last_text}"
    );
}

// ---------------------------------------------------------------------------
// 7. Send-to-agent with no session (backlog) -> 400
// ---------------------------------------------------------------------------

#[tokio::test]
async fn send_to_agent_no_session_400() {
    let s = setup().await;

    let card = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Backlog only",
        "No session yet",
    )
    .await;
    let card_id = id_of(&card, "card");
    let fetched = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert!(
        fetched["session_id"].is_null(),
        "backlog card should have no session_id, got: {fetched}"
    );

    let comment = create_comment_ok_setup(&s, &card_id, "too early to send").await;
    let comment_id = id_of(&comment, "comment");

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/comments/{comment_id}/send-to-agent"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "send-to-agent with no session should be 400, got body: {body}"
    );

    // Comment remains unsent.
    let listed = list_comments_ok_setup(&s, &card_id).await;
    assert_eq!(listed.len(), 1, "listed: {listed:?}");
    assert_comment_unsent(&listed[0]);
}

// ---------------------------------------------------------------------------
// 8. request-changes with include_comments:true includes + marks comments
// ---------------------------------------------------------------------------

#[tokio::test]
async fn request_changes_include_comments_true() {
    let s = setup().await;
    let _agent_id = create_fast_coder(&s).await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Changes with comments",
        "First attempt",
    )
    .await;
    dispatch_ok(&s, &card_id).await;
    drive_to_review(&s, &card_id).await;

    let one = create_comment_ok_setup(&s, &card_id, "comment one XYZ").await;
    let two = create_comment_ok_setup(&s, &card_id, "comment two ABC").await;

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/request-changes"),
        &json!({ "feedback": "fix the thing", "include_comments": true }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "request-changes with include_comments:true should succeed, got body: {body}"
    );
    assert_eq!(body["id"], json!(card_id), "request-changes body: {body}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "in_progress",
        "card should be in_progress after request-changes"
    );

    // Last prompt contains feedback + both comment bodies.
    let last_text = last_prompt_text(&s.fake);
    assert!(
        last_text.contains("fix the thing"),
        "last prompt should contain feedback, got: {last_text}"
    );
    assert!(
        last_text.contains("comment one XYZ"),
        "last prompt should contain first comment, got: {last_text}"
    );
    assert!(
        last_text.contains("comment two ABC"),
        "last prompt should contain second comment, got: {last_text}"
    );

    // Both comments now sent. Filter to user comments: Coordinator
    // accept/finish outcome comments also appear in the listing.
    let listed_all = list_comments_ok_setup(&s, &card_id).await;
    let listed: Vec<Value> = listed_all
        .into_iter()
        .filter(|c| c["author_name"].as_str() != Some("Coordinator"))
        .collect();
    assert_eq!(listed.len(), 2, "listed: {listed:?}");
    assert_eq!(listed[0]["id"], one["id"], "listed: {listed:?}");
    assert_eq!(listed[1]["id"], two["id"], "listed: {listed:?}");
    for comment in &listed {
        assert_comment_sent(comment);
    }
}

// ---------------------------------------------------------------------------
// 9. request-changes default (absent include_comments) excludes comments
// ---------------------------------------------------------------------------

#[tokio::test]
async fn request_changes_default_excludes_comments() {
    let s = setup().await;
    let _agent_id = create_fast_coder(&s).await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Changes without comments",
        "First attempt",
    )
    .await;
    dispatch_ok(&s, &card_id).await;
    drive_to_review(&s, &card_id).await;

    let comment = create_comment_ok_setup(&s, &card_id, "secret note QQQ").await;
    let comment_id = id_of(&comment, "comment");

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/request-changes"),
        &json!({ "feedback": "only feedback" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "request-changes without include_comments should succeed, got body: {body}"
    );
    assert_eq!(body["id"], json!(card_id), "request-changes body: {body}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "in_progress",
        "card should be in_progress after request-changes"
    );

    // Last prompt: feedback only, NOT the comment body.
    let last_text = last_prompt_text(&s.fake);
    assert!(
        last_text.contains("only feedback"),
        "last prompt should contain feedback, got: {last_text}"
    );
    assert!(
        !last_text.contains("secret note QQQ"),
        "last prompt must NOT contain the unsent comment by default, got: {last_text}"
    );

    // Comment remains unsent. Filter to user comments: Coordinator
    // accept/finish outcome comments also appear in the listing.
    let listed_all = list_comments_ok_setup(&s, &card_id).await;
    let listed: Vec<Value> = listed_all
        .into_iter()
        .filter(|c| c["author_name"].as_str() != Some("Coordinator"))
        .collect();
    assert_eq!(listed.len(), 1, "listed: {listed:?}");
    assert_eq!(listed[0]["id"], json!(comment_id), "listed: {listed:?}");
    assert_comment_unsent(&listed[0]);
}

// ---------------------------------------------------------------------------
// 10. Frontend drawer hooks in /app.js (no auth)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn frontend_drawer_hooks() {
    let s = setup().await;

    // GET /app.js without any auth cookie (get_text_no_auth sends none).
    let (status, _headers, body) = get_text_no_auth(s.app.clone(), "/app.js").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET /app.js should be 200, body: {body}"
    );
    assert!(
        body.contains("/comments"),
        "app.js should contain \"/comments\" (drawer comments UI fetch), got {} chars",
        body.chars().count()
    );
    assert!(
        body.contains("Send to agent"),
        "app.js should contain \"Send to agent\" (drawer comments UI button), got {} chars",
        body.chars().count()
    );

    let _ = (&s.root, &s.dir);
}

// ---------------------------------------------------------------------------
// RED: send-to-agent / request-changes must reuse a valid card token and must
// NOT repeat the full board CLI/token block on every forwarded comment.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn send_to_agent_reuses_valid_token_without_cli_block() {
    let s = setup().await;
    let _agent_id = create_fast_coder(&s).await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Token reuse on send",
        "Comment forwarding should be short when token is valid",
    )
    .await;
    dispatch_ok(&s, &card_id).await;

    let dispatch_prompt = last_prompt_text(&s.fake);
    let old_token =
        extract_board_token(&dispatch_prompt).expect("dispatch prompt should contain BOARD_TOKEN");

    // The minted dispatch token is valid before the send.
    let (status, _body) = get_card_with_bearer(s.app.clone(), &card_id, &old_token).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "dispatch token should authorize GET /api/cards/{{id}} before send"
    );

    let comment = create_comment_ok_setup(&s, &card_id, "please also handle edge case Z").await;
    let comment_id = id_of(&comment, "comment");

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/comments/{comment_id}/send-to-agent"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "send-to-agent should succeed, got body: {body}"
    );

    let prompt = last_prompt_text(&s.fake);
    assert!(
        prompt.contains("Card comment from"),
        "prompt should identify the comment author, got: {prompt}"
    );
    assert!(
        prompt.contains("please also handle edge case Z"),
        "prompt should contain the comment text, got: {prompt}"
    );
    assert!(
        prompt.contains("Please take this into account."),
        "prompt should keep the short follow-up instruction, got: {prompt}"
    );
    assert!(
        !prompt.contains("You can also manage this board yourself"),
        "valid-token send must NOT repeat the board CLI help block, got: {prompt}"
    );
    assert!(
        !prompt.contains("```board-context"),
        "valid-token send must NOT repeat the board-context JSON block, got: {prompt}"
    );
    assert!(
        !prompt.contains("BOARD_TOKEN="),
        "valid-token send must NOT mint/emit a fresh token, got: {prompt}"
    );

    // The previously issued token must remain valid (no rotation).
    let (status, body) = get_card_with_bearer(s.app.clone(), &card_id, &old_token).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "old dispatch token must still authorize GET /api/cards/{{id}} after send-to-agent (no rotation), got status {status} body: {body}"
    );
}

#[tokio::test]
async fn request_changes_reuses_valid_token_without_cli_block() {
    let s = setup().await;
    let _agent_id = create_fast_coder(&s).await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Token reuse on request-changes",
        "Review feedback should be short when token is valid",
    )
    .await;
    dispatch_ok(&s, &card_id).await;

    let dispatch_prompt = last_prompt_text(&s.fake);
    let old_token =
        extract_board_token(&dispatch_prompt).expect("dispatch prompt should contain BOARD_TOKEN");

    drive_to_review(&s, &card_id).await;

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/request-changes"),
        &json!({ "feedback": "Please tighten the error handling." }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "request-changes should succeed, got body: {body}"
    );

    let prompt = last_prompt_text(&s.fake);
    assert!(
        prompt.contains("Please tighten the error handling."),
        "prompt should contain the feedback, got: {prompt}"
    );
    assert!(
        !prompt.contains("You can also manage this board yourself"),
        "valid-token request-changes must NOT repeat the board CLI help block, got: {prompt}"
    );
    assert!(
        !prompt.contains("```board-context"),
        "valid-token request-changes must NOT repeat the board-context JSON block, got: {prompt}"
    );
    assert!(
        !prompt.contains("BOARD_TOKEN="),
        "valid-token request-changes must NOT mint/emit a fresh token, got: {prompt}"
    );

    // The previously issued token must remain valid (no rotation).
    let (status, body) = get_card_with_bearer(s.app.clone(), &card_id, &old_token).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "old dispatch token must still authorize GET /api/cards/{{id}} after request-changes (no rotation), got status {status} body: {body}"
    );
}

#[tokio::test]
async fn send_to_agent_expired_token_reprimes_credentials() {
    let s = setup().await;
    let _agent_id = create_fast_coder(&s).await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Expired token reprime",
        "Missing/expired token must be re-minted",
    )
    .await;
    dispatch_ok(&s, &card_id).await;

    let dispatch_prompt = last_prompt_text(&s.fake);
    let old_token =
        extract_board_token(&dispatch_prompt).expect("dispatch prompt should contain BOARD_TOKEN");

    // Expire every token so the card has no valid token.
    let pool = sqlx::SqlitePool::connect(&s.db_url)
        .await
        .expect("test should connect to sqlite");
    sqlx::query("UPDATE api_tokens SET expires_at = '2000-01-01T00:00:00+00:00'")
        .execute(&pool)
        .await
        .expect("expiring tokens should succeed");
    pool.close().await;

    let comment = create_comment_ok_setup(&s, &card_id, "note after expiry").await;
    let comment_id = id_of(&comment, "comment");

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/comments/{comment_id}/send-to-agent"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "send-to-agent should succeed even when token was expired, got body: {body}"
    );

    let prompt = last_prompt_text(&s.fake);
    let new_token = extract_board_token(&prompt)
        .expect("expired-token send must mint and include a fresh BOARD_TOKEN");
    assert_ne!(
        new_token, old_token,
        "expired-token send must mint a different token than the old one"
    );
    assert!(
        prompt.contains("note after expiry"),
        "prompt should still contain the comment text, got: {prompt}"
    );

    let (status, body) = get_card_with_bearer(s.app.clone(), &card_id, &new_token).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "newly minted token should authorize GET /api/cards/{{id}}, got status {status} body: {body}"
    );

    let (status, body) = get_card_with_bearer(s.app.clone(), &card_id, &old_token).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "expired old token must NOT authorize after reprime, got status {status} body: {body}"
    );
}
