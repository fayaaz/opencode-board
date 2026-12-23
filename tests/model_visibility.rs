//! RED-phase tests for model visibility (future implementation contract):
//! - Card JSON gains `agent_provider_id`, `agent_model_id`, `agent_variant`.
//!   Values come from the card's assigned custom agent (`agent_id`), else
//!   from the pinned agent (`pinned_agent_id`), else null. Builtin fallback
//!   (slug `build`, no `agent_id`): all three null. Present in GET card and
//!   board card objects (checked here; PATCH / approve / retry / etc. card
//!   responses share the same JSON shape).
//! - `GET /api/opencode/default-model` (auth): passthrough
//!   `GET {oc}/api/model/default` verbatim JSON 200; unauth 401;
//!   upstream error -> 502 `{"error": ...}`.
//! - Frontend: `GET /app.js` contains "agent_model_id",
//!   "agent_provider_id", "Default model", "Will run".
//!
//! Fake OpenCode reuses the strict real-shapes fake from
//! `tests/real_api_shapes.rs` (session create activates immediately, so
//! the acceptance tick-2 flow works), plus
//! `GET /api/model/default` ->
//! `{"id":"muse-ember-1.1-free","providerID":"opencode",
//!   "modelID":"muse-ember-1.1-free","name":"Muse Ember 1.1 Free"}`.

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
const DEFAULT_MODEL_ID: &str = "muse-ember-1.1-free";

// ---------------------------------------------------------------------------
// Temp dirs / DB (mirroring tests/real_api_shapes.rs)
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-model-visibility-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-model-visibility-root-{}",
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
// Strict fake OpenCode server (real shapes, from tests/real_api_shapes.rs)
// + `GET /api/model/default`; session create activates immediately.
// ---------------------------------------------------------------------------

struct FakeState {
    calls: Vec<String>,
    active: HashSet<String>,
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
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls
            .push(format!("POST /api/session {}", body_text(&body)));
        // Active-on-create: immediate activation (acceptance tick2 works).
        st.active.insert(REAL_SESSION_ID.to_owned());
    }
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
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls
            .push(format!("POST /api/session/{id}/prompt {raw}"));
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

async fn fake_default_model(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push("GET /api/model/default ".to_owned());
    }
    Ok(Json(json!({
        "id": DEFAULT_MODEL_ID,
        "providerID": "opencode",
        "modelID": DEFAULT_MODEL_ID,
        "name": "Muse Ember 1.1 Free"
    })))
}

async fn spawn_fake_opencode(worktree_dir: &str) -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        calls: Vec::new(),
        active: HashSet::new(),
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
        .route("/api/info", get(fake_info))
        .route("/api/project", get(fake_project))
        .route("/api/model/default", get(fake_default_model))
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
// App helpers (mirroring tests/real_api_shapes.rs)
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

async fn request_raw(
    app: Router,
    method: &str,
    uri: &str,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, String) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    let request = builder.body(Body::empty()).expect("request should build");
    let (status, headers, bytes) = send(app, request).await;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    (status, headers, text)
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

async fn login_cookie(app: Router) -> String {
    let (status, headers, body) = post_json(
        app,
        "/api/auth/login",
        &json!({ "email": EMAIL, "password": PASSWORD }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "login should succeed, got: {body}");
    session_cookie_pair(&headers)
}

struct Setup {
    app: Router,
    cookie: String,
    #[allow(dead_code)]
    root: PathBuf,
    #[allow(dead_code)]
    dir: PathBuf,
    project_id: String,
    db_url: String,
    #[allow(dead_code)]
    fake: Arc<Mutex<FakeState>>,
    #[allow(dead_code)]
    worktree_dir: String,
}

async fn setup() -> Setup {
    let root = temp_project_root();
    let dir = project_dir(&root, "alpha");
    let worktree_dir = root.join("worktree-task-x").display().to_string();
    let (fake_url, fake) = spawn_fake_opencode(&worktree_dir).await;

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
        db_url,
        fake,
        worktree_dir,
    }
}

// ---------------------------------------------------------------------------
// Board / card / agent helpers (mirroring tests/real_api_shapes.rs)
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

async fn fetch_card_ok(app: Router, cookie: &str, card_id: &str) -> Value {
    let (status, _h, body) = get_json(app, &format!("/api/cards/{card_id}"), Some(cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "get card should succeed, got body: {body}"
    );
    body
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
    let card_id = card["id"]
        .as_str()
        .unwrap_or_else(|| panic!("card should have a string id, got: {card}"))
        .to_owned();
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

fn agent_id_of(agent: &Value) -> String {
    agent["id"]
        .as_str()
        .unwrap_or_else(|| panic!("agent should have a string id, got: {agent}"))
        .to_owned()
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

/// The custom agent used by tests 3 and 4: provider `opencode-go`, model
/// `deepseek-v4.1-flash`, variant `high` (mirrors real_api_shapes.rs).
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
    agent_id_of(&agent)
}

/// Assert the three model-visibility fields are PRESENT on a card object
/// with exactly the given values (`null` passed as `Value::Null`).
fn assert_model_fields(card: &Value, provider: &Value, model: &Value, variant: &Value) {
    for (field, expected) in [
        ("agent_provider_id", provider),
        ("agent_model_id", model),
        ("agent_variant", variant),
    ] {
        let got = card
            .get(field)
            .unwrap_or_else(|| panic!("card JSON should contain {field:?}, got: {card}"));
        assert_eq!(
            got, expected,
            "card {field} should be {expected}, got: {card}"
        );
    }
}

fn board_card_in_kind<'a>(board: &'a Value, kind: &str, card_id: &str) -> &'a Value {
    let list = list_by_kind(board, kind);
    let cards = list["cards"]
        .as_array()
        .unwrap_or_else(|| panic!("list.cards should be an array, got: {list}"));
    cards
        .iter()
        .find(|card| card["id"].as_str() == Some(card_id))
        .unwrap_or_else(|| {
            panic!("card {card_id} should be an object in the {kind} list, got cards: {cards:?}")
        })
}

// ---------------------------------------------------------------------------
// 1. Default-model proxy passthrough + auth
// ---------------------------------------------------------------------------

#[tokio::test]
async fn default_model_proxy_passthrough_and_auth() {
    let s = setup().await;

    let (status, _h, text) = request_raw(
        s.app.clone(),
        "GET",
        "/api/opencode/default-model",
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "authed GET default-model should be 200 passthrough, got status {status} body: {text}"
    );
    assert!(
        text.contains(DEFAULT_MODEL_ID),
        "default-model body should contain {DEFAULT_MODEL_ID:?} verbatim, got: {text}"
    );
    assert!(
        text.contains("opencode"),
        "default-model body should contain provider \"opencode\", got: {text}"
    );
    // Verbatim passthrough: the upstream JSON shape survives intact.
    let parsed: Value = serde_json::from_str(&text)
        .unwrap_or_else(|err| panic!("default-model body should be JSON ({err}), got: {text}"));
    assert_eq!(
        parsed,
        json!({
            "id": DEFAULT_MODEL_ID,
            "providerID": "opencode",
            "modelID": DEFAULT_MODEL_ID,
            "name": "Muse Ember 1.1 Free"
        }),
        "default-model body should be the upstream JSON verbatim"
    );

    let (status, _h, _body) = get_json(s.app.clone(), "/api/opencode/default-model", None).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unauthenticated default-model should be 401"
    );
}

// ---------------------------------------------------------------------------
// 2. Default-model unreachable upstream -> 502
// ---------------------------------------------------------------------------

#[tokio::test]
async fn default_model_unreachable_502() {
    let s = setup().await;

    // Second app: same DB, unreachable OpenCode URL
    // (pattern from opencode_proxy wrong-password test). Login via its own
    // login cookie against the shared DB.
    let mut config2 = Config::for_test(&s.db_url);
    config2.opencode_url = "http://127.0.0.1:1".to_owned();
    config2.opencode_password = Some("testpw".to_owned());
    let app2 = build_app(config2)
        .await
        .expect("second build_app should succeed");
    let cookie2 = login_cookie(app2.clone()).await;

    let (status, _h, body) = get_json(app2, "/api/opencode/default-model", Some(&cookie2)).await;
    assert_eq!(
        status,
        StatusCode::BAD_GATEWAY,
        "unreachable upstream default-model should be 502, got body: {body}"
    );
    assert!(
        body.get("error").is_some() || body.to_string().contains("error"),
        "502 body should be JSON containing \"error\", got: {body}"
    );
}

// ---------------------------------------------------------------------------
// 3. Card JSON shows assigned (dispatched) agent's provider/model/variant
// ---------------------------------------------------------------------------

#[tokio::test]
async fn card_json_shows_assigned_provider_model() {
    let s = setup().await;
    let agent_id = create_fast_coder(&s).await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Model-visible work",
        "Dispatch to fast-coder and surface its model",
    )
    .await;

    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(body["dispatched"], json!(1), "tick body: {body}");
    assert_eq!(body["failed"], json!(0), "tick body: {body}");

    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert_eq!(card["agent_id"], json!(agent_id), "card: {card}");
    assert_eq!(
        card["agent_slug"],
        json!("fast-coder"),
        "card agent_slug should be fast-coder, got: {card}"
    );
    assert_model_fields(
        &card,
        &json!("opencode-go"),
        &json!("deepseek-v4.1-flash"),
        &json!("high"),
    );

    // Board list card objects carry the same three fields (Ready-pending:
    // dispatch leaves the card in Ready with a session_id).
    let board = get_board_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    let board_card = board_card_in_kind(&board, "ready", &card_id);
    assert_model_fields(
        board_card,
        &json!("opencode-go"),
        &json!("deepseek-v4.1-flash"),
        &json!("high"),
    );
}

// ---------------------------------------------------------------------------
// 4. Pinned agent's provider/model/variant shown before dispatch
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pinned_agent_model_shown_before_dispatch() {
    let s = setup().await;
    let agent_id = create_fast_coder(&s).await;

    let card = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Pinned model work",
        "No dispatch yet; pinned agent model should show",
    )
    .await;
    let card_id = card["id"]
        .as_str()
        .unwrap_or_else(|| panic!("card should have a string id, got: {card}"))
        .to_owned();

    let (status, _h, body) = patch_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "pinned_agent_id": agent_id }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "pinning card should succeed, got: {body}"
    );

    // No tick / no dispatch: fields fall back to the pinned agent.
    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert!(
        card["agent_id"].is_null(),
        "card should have no assigned agent before dispatch, got: {card}"
    );
    assert_eq!(
        card["pinned_agent_id"],
        json!(agent_id),
        "card pinned_agent_id should be the pinned agent, got: {card}"
    );
    assert_model_fields(
        &card,
        &json!("opencode-go"),
        &json!("deepseek-v4.1-flash"),
        &json!("high"),
    );
}

// ---------------------------------------------------------------------------
// 5. Builtin fallback ("build"): model fields present and null
// ---------------------------------------------------------------------------

#[tokio::test]
async fn builtin_fallback_card_model_fields_null() {
    let s = setup().await;
    // Deliberately no custom agents for this project.

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Builtin model work",
        "No custom agents exist",
    )
    .await;

    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(body["dispatched"], json!(1), "tick body: {body}");
    assert_eq!(body["failed"], json!(0), "tick body: {body}");

    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert_eq!(
        card["agent_slug"],
        json!("build"),
        "builtin fallback slug should be \"build\", got: {card}"
    );
    assert!(
        card["agent_id"].is_null(),
        "builtin card agent_id should be null: {card}"
    );
    assert_model_fields(&card, &Value::Null, &Value::Null, &Value::Null);
}

// ---------------------------------------------------------------------------
// 6. Frontend app.js mentions the model fields
// ---------------------------------------------------------------------------

#[tokio::test]
async fn frontend_app_js_mentions_model_fields() {
    let s = setup().await;

    let (status, _h, text) = request_raw(s.app, "GET", "/app.js", Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET /app.js should be 200, got body: {text}"
    );
    for needle in [
        "agent_model_id",
        "agent_provider_id",
        "Default model",
        "Will run",
    ] {
        assert!(
            text.contains(needle),
            "app.js should contain {needle:?}, got (truncated): {}",
            &text[..text.len().min(2000)]
        );
    }
}
