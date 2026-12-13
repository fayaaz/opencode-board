//! RED-phase tests for non-git projects.
//!
//! Contract under test:
//! - `is_git(project) := Path::new(directory).join(".git").exists()` (file or dir).
//! - Project JSON gains `"is_git": bool` everywhere projects serialize
//!   (POST create 201, GET /api/projects list, board.project).
//! - Dispatch attempts a worktree ONLY if `opencode_project_id` is non-null
//!   AND the project is a git repo; otherwise the session runs in
//!   `project.directory` directly.
//! - Non-git skip (synced or manual): dispatch proceeds and
//!   `card.dispatch_warning` is set (JSON field `"warning"`) to text
//!   containing "git".
//! - Git+synced success: warning null. Git+synced worktree upstream
//!   failure: card Blocked as today, warning null.
//! - Card JSON gains `"warning": string|null` (present always).
//! - Retry clears warning; interrupt clears warning.
//! - Frontend: app.js contains "is_git" and "warning".
//!
//! The fake OpenCode server uses the real shapes from
//! `tests/real_api_shapes.rs`: session create returns
//! `{"data": {"id": "ses_N"}}`, `GET /api/session/active` returns a map
//! keyed by session ID, and sessions activate on create.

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

// ---------------------------------------------------------------------------
// Temp dirs / DB (mirroring tests/coordinator.rs)
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-non-git-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-non-git-root-{}",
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

fn make_git_dir(dir: &Path) {
    std::fs::create_dir_all(dir.join(".git")).expect(".git dir should be creatable");
}

// ---------------------------------------------------------------------------
// Fake OpenCode server (real shapes; worktree counting + failure switch)
// ---------------------------------------------------------------------------

struct FakeState {
    calls: Vec<String>,
    active: HashSet<String>,
    session_counter: u32,
    /// Directories recorded from session-create request bodies, in order.
    session_directories: Vec<String>,
    worktree_calls: usize,
    worktree_fail: bool,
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

fn body_text(body: &Bytes) -> String {
    String::from_utf8_lossy(body).into_owned()
}

fn session_directory_from_body(raw: &str) -> String {
    let value: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
    value
        .get("location")
        .and_then(|loc| loc.get("directory"))
        .and_then(Value::as_str)
        .or_else(|| value.get("directory").and_then(Value::as_str))
        .unwrap_or_default()
        .to_owned()
}

async fn fake_worktree(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let (fail, worktree_dir) = {
        let mut st = state.lock().expect("fake state lock");
        st.calls
            .push(format!("POST /api/worktree {}", body_text(&body)));
        st.worktree_calls += 1;
        (st.worktree_fail, st.worktree_dir.clone())
    };
    if fail {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({
                "_tag": "WorktreeError",
                "data": {
                    "message": "Cannot create a worktree ... not a git repository"
                }
            })),
        ));
    }
    // Real shape: `{"directory": "..."}`.
    Ok(Json(json!({ "directory": worktree_dir })))
}

async fn fake_create_session(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let id = {
        let mut st = state.lock().expect("fake state lock");
        let raw = body_text(&body);
        st.calls.push(format!("POST /api/session {raw}"));
        st.session_directories
            .push(session_directory_from_body(&raw));
        st.session_counter += 1;
        let id = format!("ses_{}", st.session_counter);
        st.active.insert(id.clone());
        id
    };
    // Real shape: the session is wrapped in `data`.
    Ok(Json(json!({ "data": { "id": id } })))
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

async fn spawn_fake_opencode(worktree_dir: &str) -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        calls: Vec::new(),
        active: HashSet::new(),
        session_counter: 0,
        session_directories: Vec::new(),
        worktree_calls: 0,
        worktree_fail: false,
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
// App helpers (mirroring tests/coordinator.rs)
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

async fn get_json(
    app: Router,
    uri: &str,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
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
    fake: Arc<Mutex<FakeState>>,
    worktree_dir: String,
}

/// Bootstrap only — no project is created; each test creates the synced or
/// manual project shape it needs under `s.root`.
async fn setup() -> Setup {
    let root = temp_project_root();
    let worktree_dir = root.join("wt").join("task-x").display().to_string();
    let (fake_url, fake) = spawn_fake_opencode(&worktree_dir).await;

    let mut config = Config::for_test(&temp_database_url());
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    config.project_roots = vec![root.clone()];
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

    Setup {
        app,
        cookie,
        root,
        fake,
        worktree_dir,
    }
}

// ---------------------------------------------------------------------------
// Project / board / card / agent helpers
// ---------------------------------------------------------------------------

async fn create_project_ok(s: &Setup, name: &str, directory: &Path) -> Value {
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/projects",
        &json!({ "name": name, "directory": directory.display().to_string() }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create project should succeed, got: {body}"
    );
    body
}

fn project_id_of(project: &Value) -> String {
    project["id"]
        .as_str()
        .unwrap_or_else(|| panic!("project should have a string id, got: {project}"))
        .to_owned()
}

async fn list_projects_ok(s: &Setup) -> Vec<Value> {
    let (status, _h, body) = get_json(s.app.clone(), "/api/projects", Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "list projects should succeed, got: {body}"
    );
    body.as_array()
        .unwrap_or_else(|| panic!("GET /api/projects should be an array, got: {body}"))
        .clone()
}

fn find_project_by_directory(projects: &[Value], directory: &Path) -> Value {
    let want = directory.display().to_string();
    projects
        .iter()
        .find(|p| p["directory"].as_str() == Some(want.as_str()))
        .unwrap_or_else(|| panic!("projects list should contain {want}, got: {projects:?}"))
        .clone()
}

/// Set the fake's project list, sync, and return (dir, board project id)
/// for the synced project, asserting it gained the fake opencode id.
async fn setup_synced_project(
    s: &Setup,
    dir_name: &str,
    is_git: bool,
    opencode_id: &str,
) -> (PathBuf, String) {
    let dir = project_dir(&s.root, dir_name);
    if is_git {
        make_git_dir(&dir);
    }
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.project_list = json!([
            { "id": opencode_id, "canonical": dir.display().to_string() }
        ]);
    }
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/projects/sync",
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "sync should succeed, got: {body}");

    let projects = list_projects_ok(s).await;
    let entry = find_project_by_directory(&projects, &dir);
    assert_eq!(
        entry["opencode_project_id"],
        json!(opencode_id),
        "synced project should carry opencode_project_id, entry: {entry}"
    );
    (dir, project_id_of(&entry))
}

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
    assert_eq!(status, StatusCode::OK, "list projects should succeed, got: {projects}");
    let directory = projects
        .as_array()
        .expect("projects array")
        .iter()
        .find(|p| p["id"].as_str() == Some(project_id))
        .and_then(|p| p["directory"].as_str())
        .expect("project directory")
        .to_owned();
    let slug = payload["slug"].as_str().expect("agent payload slug").to_owned();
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
    let agents_dir = std::path::Path::new(&directory).join(".opencode").join("agents");
    std::fs::create_dir_all(&agents_dir).expect("agents dir should be creatable");
    std::fs::write(agents_dir.join(format!("{slug}.md")), md).expect("agent file should be writable");
    let (status, _h, body) = get_json(
        app,
        &format!("/api/projects/{project_id}/agents"),
        Some(cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "list agents should succeed, got: {body}");
    body["agents"]
        .as_array()
        .expect("agents array")
        .iter()
        .find(|a| a["slug"].as_str() == Some(slug.as_str()))
        .cloned()
        .unwrap_or_else(|| panic!("file-defined agent {slug} should be listed, got: {body}"))
}

fn agent_payload(slug: &str, max_concurrent: i64) -> Value {
    json!({
        "slug": slug,
        "description": format!("{slug} description"),
        "provider_id": "opencode-go",
        "model_id": "deepseek-v4.1-flash",
        "variant": "high",
        "permission_preset": "edit",
        "max_concurrent": max_concurrent,
    })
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
// Fake-state / warning assertion helpers
// ---------------------------------------------------------------------------

fn worktree_calls(fake: &Arc<Mutex<FakeState>>) -> usize {
    fake.lock().expect("fake state lock").worktree_calls
}

fn session_directories(fake: &Arc<Mutex<FakeState>>) -> Vec<String> {
    fake.lock().expect("fake state lock").session_directories.clone()
}

fn last_session_directory(fake: &Arc<Mutex<FakeState>>) -> String {
    session_directories(fake)
        .last()
        .cloned()
        .unwrap_or_else(|| panic!("expected at least one recorded session-create call"))
}

/// `warning` must be present and null (not merely absent).
fn assert_warning_null(card: &Value, what: &str) {
    let present = card
        .as_object()
        .map(|obj| obj.contains_key("warning"))
        .unwrap_or(false);
    assert!(
        present,
        "{what}: card JSON should always carry a \"warning\" field, got: {card}"
    );
    assert!(
        card["warning"].is_null(),
        "{what}: card warning should be null, got: {}",
        card["warning"]
    );
}

/// `warning` must be present, a string, and contain "git".
fn assert_warning_contains_git(card: &Value, what: &str) {
    let present = card
        .as_object()
        .map(|obj| obj.contains_key("warning"))
        .unwrap_or(false);
    assert!(
        present,
        "{what}: card JSON should always carry a \"warning\" field, got: {card}"
    );
    let warning = card["warning"]
        .as_str()
        .unwrap_or_else(|| panic!("{what}: card warning should be a string, got: {card}"));
    assert!(
        warning.contains("git"),
        "{what}: card warning should contain \"git\", got: {warning:?} (card: {card})"
    );
}

// ---------------------------------------------------------------------------
// 1. Synced non-git project dispatches in place with a warning
// ---------------------------------------------------------------------------

#[tokio::test]
async fn synced_non_git_dispatches_in_place_with_warning() {
    let s = setup().await;
    // ROOT/support with no .git, synced with opencode id "oc-sup".
    let (support_dir, project_id) =
        setup_synced_project(&s, "support", false, "oc-sup").await;

    let _agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &project_id,
        &agent_payload("fast-coder", 2),
    )
    .await;
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &project_id,
        "Support work",
        "Runs in the project directory",
    )
    .await;

    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(body["dispatched"], json!(1), "tick body: {body}");
    assert_eq!(body["failed"], json!(0), "tick body: {body}");

    assert_eq!(
        worktree_calls(&s.fake),
        0,
        "non-git project must not attempt a worktree; session directories: {:?}",
        session_directories(&s.fake)
    );
    assert_eq!(
        last_session_directory(&s.fake),
        support_dir.display().to_string(),
        "session should be created in the project directory itself"
    );

    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert_warning_contains_git(&card, "synced non-git dispatch");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await,
        "ready",
        "card should be Ready-pending after dispatch"
    );

    let projects = list_projects_ok(&s).await;
    let entry = find_project_by_directory(&projects, &support_dir);
    assert_eq!(
        entry["is_git"],
        json!(false),
        "synced non-git project should serialize is_git=false, entry: {entry}"
    );
}

// ---------------------------------------------------------------------------
// 2. Synced git project uses a worktree and carries no warning
// ---------------------------------------------------------------------------

#[tokio::test]
async fn synced_git_uses_worktree_no_warning() {
    let s = setup().await;
    // ROOT/repo with a .git directory, synced.
    let (repo_dir, project_id) = setup_synced_project(&s, "repo", true, "oc-repo").await;

    let _agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &project_id,
        &agent_payload("fast-coder", 2),
    )
    .await;
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &project_id,
        "Repo work",
        "Runs in a worktree",
    )
    .await;

    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(body["dispatched"], json!(1), "tick body: {body}");
    assert_eq!(body["failed"], json!(0), "tick body: {body}");

    assert_eq!(
        worktree_calls(&s.fake),
        1,
        "git+synced project should attempt exactly one worktree"
    );
    assert_eq!(
        last_session_directory(&s.fake),
        s.worktree_dir,
        "session should be created in the fake worktree directory"
    );

    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert_warning_null(&card, "git+synced dispatch");

    let projects = list_projects_ok(&s).await;
    let entry = find_project_by_directory(&projects, &repo_dir);
    assert_eq!(
        entry["is_git"],
        json!(true),
        "synced git project should serialize is_git=true, entry: {entry}"
    );
}

// ---------------------------------------------------------------------------
// 3. Manual project creation reports is_git everywhere projects serialize
// ---------------------------------------------------------------------------

#[tokio::test]
async fn manual_project_is_git_flags() {
    let s = setup().await;

    let plain_dir = project_dir(&s.root, "plain");
    let plain = create_project_ok(&s, "Plain", &plain_dir).await;
    assert_eq!(
        plain["is_git"],
        json!(false),
        "manual non-git project create (201) should carry is_git=false, got: {plain}"
    );
    let plain_id = project_id_of(&plain);

    let git_dir = project_dir(&s.root, "repo");
    make_git_dir(&git_dir);
    let repo = create_project_ok(&s, "Repo", &git_dir).await;
    assert_eq!(
        repo["is_git"],
        json!(true),
        "manual git project create (201) should carry is_git=true, got: {repo}"
    );

    let projects = list_projects_ok(&s).await;
    let plain_entry = find_project_by_directory(&projects, &plain_dir);
    assert_eq!(
        plain_entry["is_git"],
        json!(false),
        "GET /api/projects should carry is_git=false for the non-git project, entry: {plain_entry}"
    );
    let repo_entry = find_project_by_directory(&projects, &git_dir);
    assert_eq!(
        repo_entry["is_git"],
        json!(true),
        "GET /api/projects should carry is_git=true for the git project, entry: {repo_entry}"
    );

    let board = get_board_ok(s.app.clone(), &s.cookie, &plain_id).await;
    assert_eq!(
        board["project"]["is_git"],
        json!(false),
        "board.project should carry is_git=false for the non-git project, project: {}",
        board["project"]
    );
}

// ---------------------------------------------------------------------------
// 4. Manual non-git project dispatch warns (no opencode id, no .git)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn manual_non_git_dispatch_warns() {
    let s = setup().await;

    let dir = project_dir(&s.root, "manual-support");
    let project = create_project_ok(&s, "Manual Support", &dir).await;
    let project_id = project_id_of(&project);

    let _agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &project_id,
        &agent_payload("fast-coder", 2),
    )
    .await;
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &project_id,
        "Manual work",
        "No git, no opencode id",
    )
    .await;

    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(body["dispatched"], json!(1), "tick body: {body}");
    assert_eq!(body["failed"], json!(0), "tick body: {body}");

    assert_eq!(
        worktree_calls(&s.fake),
        0,
        "manual project (no opencode id) must not attempt a worktree"
    );
    assert_eq!(
        last_session_directory(&s.fake),
        dir.display().to_string(),
        "session should be created in the project directory itself"
    );

    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert_warning_contains_git(&card, "manual non-git dispatch");
}

// ---------------------------------------------------------------------------
// 5. Git+synced worktree upstream failure still blocks (no warning)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn git_worktree_failure_still_blocks() {
    let s = setup().await;
    let (_repo_dir, project_id) = setup_synced_project(&s, "repo", true, "oc-repo").await;

    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.worktree_fail = true;
    }

    let _agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &project_id,
        &agent_payload("fast-coder", 2),
    )
    .await;
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &project_id,
        "Doomed worktree",
        "Worktree creation will fail upstream",
    )
    .await;

    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(body["failed"], json!(1), "tick body: {body}");
    assert_eq!(body["dispatched"], json!(0), "tick body: {body}");

    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await,
        "blocked",
        "card should be Blocked after a worktree upstream failure"
    );

    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    let last_error = card["last_error"]
        .as_str()
        .unwrap_or_else(|| panic!("blocked card should have last_error, got: {card}"));
    assert!(
        last_error.contains("WorktreeError") || last_error.contains("400"),
        "last_error should mention WorktreeError/400, got: {last_error}"
    );
    assert_warning_null(&card, "git worktree failure");
}

// ---------------------------------------------------------------------------
// 6. Interrupt clears the non-git dispatch warning
// ---------------------------------------------------------------------------

#[tokio::test]
async fn interrupt_clears_warning() {
    let s = setup().await;
    // Synced non-git project: dispatch sets the warning.
    let (_support_dir, project_id) =
        setup_synced_project(&s, "support", false, "oc-sup").await;

    let _agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &project_id,
        &agent_payload("fast-coder", 2),
    )
    .await;
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &project_id,
        "Interrupt me",
        "Stop the session and clear the warning",
    )
    .await;

    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(body["dispatched"], json!(1), "tick body: {body}");

    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert_warning_contains_git(&card, "non-git dispatch before interrupt");

    // Card is Ready-pending (session set); interrupt is allowed from there.
    let (status, _h, _body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/interrupt"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "interrupt should succeed, got status {status}"
    );

    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert_warning_null(&card, "after interrupt");
}

// ---------------------------------------------------------------------------
// 7. Frontend hooks in /app.js
// ---------------------------------------------------------------------------

#[tokio::test]
async fn frontend_hooks() {
    let s = setup().await;

    let (status, _headers, body) = get_text_no_auth(s.app.clone(), "/app.js").await;
    assert_eq!(status, StatusCode::OK, "GET /app.js should be 200, body: {body}");
    assert!(
        body.contains("is_git"),
        "app.js should contain \"is_git\" (project git badge/flag), got {} chars",
        body.len()
    );
    assert!(
        body.contains("warning"),
        "app.js should contain \"warning\" (card dispatch warning UI), got {} chars",
        body.len()
    );
}
