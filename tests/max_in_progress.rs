//! RED-phase integration tests for the per-project `ticket_start.max_in_progress`
//! dispatch cap.
//!
//! Contract under test:
//! - `ticket_start.max_in_progress` defaults to unset/null (unlimited, so
//!   existing behaviour is unchanged) and is accepted via PUT/PATCH settings
//!   (nested under `ticket_start` or as a flat top-level alias), partial
//!   patches preserve it, `null` / `reset: ["ticket_start"]` / `reset: true`
//!   clear it, and invalid values (0, negatives, non-integers, non-numbers)
//!   are rejected with 400.
//! - When set to a positive integer N, `POST /api/coordinator/tick` must not
//!   dispatch another Ready card for that project while N cards are already
//!   `in_progress` OR `ready` with a non-null `session_id` (pending
//!   acceptance). The cap is project-wide across ALL agents (pinned custom
//!   agents, project default custom agent and built-in `build`), and applies
//!   per project independently. Ready cards without sessions remain queued.
//! - A cap of 1 dispatches the next ticket only after the active ticket
//!   leaves `in_progress` / pending acceptance.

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
        "opencode-board-max-in-progress-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-max-in-progress-root-{}",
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
// Fake OpenCode server (real shapes; mirrors tests/acceptance.rs)
// ---------------------------------------------------------------------------

struct FakeState {
    calls: Vec<String>,
    prompt_bodies: Vec<String>,
    active: HashSet<String>,
    session_counter: u32,
    activate_on_create: bool,
    worktree_dir: String,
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
    let id = {
        let mut st = state.lock().expect("fake state lock");
        st.calls
            .push(format!("POST /api/session {}", body_text(&body)));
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
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls
            .push(format!("POST /api/session/{id}/agent {}", body_text(&body)));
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
        st.calls
            .push(format!("POST /api/session/{id}/model {}", body_text(&body)));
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
    let raw = body_text(&body);
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls
            .push(format!("POST /api/session/{id}/prompt {raw}"));
        st.prompt_bodies.push(raw);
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
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push("GET /api/project ".to_owned());
    }
    Ok(Json(json!([])))
}

async fn spawn_fake_opencode(worktree_dir: &str) -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        calls: Vec::new(),
        prompt_bodies: Vec::new(),
        active: HashSet::new(),
        session_counter: 0,
        activate_on_create: false,
        worktree_dir: worktree_dir.to_owned(),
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

struct Setup {
    app: Router,
    cookie: String,
    project_id: String,
    root: PathBuf,
    fake: Arc<Mutex<FakeState>>,
    activate_on_create: Arc<Mutex<bool>>,
}

/// Toggle `activate_on_create` on the running fake server.
async fn set_activate_on_create(s: &Setup, value: bool) {
    *s.activate_on_create.lock().expect("activate lock") = value;
    s.fake.lock().expect("fake state lock").activate_on_create = value;
}

async fn setup() -> Setup {
    let root = temp_project_root();
    let dir = project_dir(&root, "alpha");
    let worktree_dir = root.join("worktree-task-x").display().to_string();
    let (fake_url, fake) = spawn_fake_opencode(&worktree_dir).await;

    let mut config = Config::for_test(&temp_database_url());
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    config.acceptance_timeout_secs = 900;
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
        project_id,
        root,
        fake,
        activate_on_create: Arc::new(Mutex::new(false)),
    }
}

async fn create_second_project(s: &Setup, name: &str) -> String {
    let dir = project_dir(&s.root, name.to_lowercase().as_str());
    let (status, _h, project) = post_json(
        s.app.clone(),
        "/api/projects",
        &json!({ "name": name, "directory": dir.display().to_string() }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create second project should succeed, got: {project}"
    );
    project["id"]
        .as_str()
        .unwrap_or_else(|| panic!("project should have a string id, got: {project}"))
        .to_owned()
}

// ---------------------------------------------------------------------------
// Settings / board / card / agent helpers
// ---------------------------------------------------------------------------

async fn get_settings_ok(app: Router, cookie: &str, project_id: &str) -> Value {
    let (status, _h, body) = get_json(
        app,
        &format!("/api/projects/{project_id}/settings"),
        Some(cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET project settings should succeed, got: {body}"
    );
    body
}

async fn put_settings_ok(app: Router, cookie: &str, project_id: &str, payload: &Value) -> Value {
    let (status, _h, body) = request_json(
        app,
        "PUT",
        &format!("/api/projects/{project_id}/settings"),
        Some(cookie),
        Some(payload),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "PUT project settings should succeed, payload {payload}, got: {body}"
    );
    body
}

async fn patch_settings_ok(app: Router, cookie: &str, project_id: &str, payload: &Value) -> Value {
    let (status, _h, body) = patch_json(
        app,
        &format!("/api/projects/{project_id}/settings"),
        payload,
        Some(cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "PATCH project settings should succeed, payload {payload}, got: {body}"
    );
    body
}

fn ticket_start(settings: &Value) -> &Value {
    settings
        .get("ticket_start")
        .or_else(|| settings.get("settings").and_then(|s| s.get("ticket_start")))
        .unwrap_or(&Value::Null)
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
        "get board should succeed, got: {body}"
    );
    body
}

fn list_id_by_kind(board: &Value, kind: &str) -> String {
    board["lists"]
        .as_array()
        .expect("board.lists should be an array")
        .iter()
        .find(|list| list["kind"].as_str() == Some(kind))
        .unwrap_or_else(|| panic!("board should have a {kind} list, got: {board}"))["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{kind} list should have a string id, got: {board}"))
        .to_owned()
}

async fn card_kind(app: Router, cookie: &str, project_id: &str, card_id: &str) -> String {
    let board = get_board_ok(app, cookie, project_id).await;
    for list in board["lists"]
        .as_array()
        .expect("board.lists should be an array")
    {
        let kind = list["kind"]
            .as_str()
            .unwrap_or_else(|| panic!("list should have kind, got: {list}"))
            .to_owned();
        let cards = list["cards"]
            .as_array()
            .expect("list.cards should be an array");
        if cards
            .iter()
            .any(|card| card.as_str() == Some(card_id) || card["id"].as_str() == Some(card_id))
        {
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
        "get card should succeed, got: {body}"
    );
    body
}

async fn create_ready_card(
    app: Router,
    cookie: &str,
    project_id: &str,
    title: &str,
    pinned_agent_id: Option<&str>,
) -> String {
    let mut payload = json!({
        "project_id": project_id,
        "title": title,
        "description": format!("description for {title}"),
    });
    if let Some(agent_id) = pinned_agent_id {
        payload["pinned_agent_id"] = json!(agent_id);
    }
    let (status, _h, card) = post_json(app.clone(), "/api/cards", &payload, Some(cookie)).await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create card should succeed, got: {card}"
    );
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

async fn move_card_to_kind(app: Router, cookie: &str, project_id: &str, card_id: &str, kind: &str) {
    let board = get_board_ok(app.clone(), cookie, project_id).await;
    let list_id = list_id_by_kind(&board, kind);
    let (status, _h, body) = patch_json(
        app,
        &format!("/api/cards/{card_id}"),
        &json!({ "list_id": list_id }),
        Some(cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "moving card {card_id} to {kind} should succeed, got: {body}"
    );
}

async fn create_agent_ok(
    app: Router,
    cookie: &str,
    project_id: &str,
    slug: &str,
    max_concurrent: i64,
) -> Value {
    create_agent_with_max_concurrent_value_ok(
        app,
        cookie,
        project_id,
        slug,
        &max_concurrent.to_string(),
    )
    .await
}

async fn create_agent_with_max_concurrent_value_ok(
    app: Router,
    cookie: &str,
    project_id: &str,
    slug: &str,
    max_concurrent: &str,
) -> Value {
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
    let md = format!(
        "---\ndescription: {slug} description\nprovider_id: opencode-go\nmodel_id: deepseek-v4.1-flash\nmax_concurrent: {max_concurrent}\n---\n\n{slug} system prompt\n"
    );
    let agents_dir = Path::new(&directory).join(".opencode").join("agents");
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
        .find(|a| a["slug"].as_str() == Some(slug))
        .cloned()
        .unwrap_or_else(|| panic!("file-defined agent {slug} should be listed, got: {body}"))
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

fn fake_activate(fake: &Arc<Mutex<FakeState>>, session_id: &str) {
    fake.lock()
        .expect("fake state lock")
        .active
        .insert(session_id.to_owned());
}

fn prompt_count(fake: &Arc<Mutex<FakeState>>) -> usize {
    fake.lock().expect("fake state lock").prompt_bodies.len()
}

// ---------------------------------------------------------------------------
// 1. Settings: default unlimited, persistence, partial patch, alias, resets
// ---------------------------------------------------------------------------

#[tokio::test]
async fn settings_max_in_progress_defaults_to_unlimited_and_persists_patches_and_resets() {
    let s = setup().await;

    // Default is unlimited (null/unset); key should be present in ticket_start.
    let defaults = get_settings_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    assert!(
        ticket_start(&defaults).get("max_in_progress").is_some(),
        "default ticket_start settings should expose max_in_progress key, got: {defaults}"
    );
    assert!(
        ticket_start(&defaults)["max_in_progress"].is_null(),
        "default max_in_progress should be null (unlimited), got: {defaults}"
    );

    // PUT nested setting and read back via settings API + projects list.
    let updated = put_settings_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &json!({"ticket_start": {"max_in_progress": 3}}),
    )
    .await;
    assert_eq!(
        ticket_start(&updated)["max_in_progress"],
        json!(3),
        "PUT should return persisted max_in_progress=3, got: {updated}"
    );
    let persisted = get_settings_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    assert_eq!(
        ticket_start(&persisted)["max_in_progress"],
        json!(3),
        "GET should return persisted max_in_progress=3, got: {persisted}"
    );
    let (status, _h, projects) = get_json(s.app.clone(), "/api/projects", Some(&s.cookie)).await;
    assert_eq!(status, StatusCode::OK, "list projects: {projects}");
    let project = projects
        .as_array()
        .expect("projects array")
        .iter()
        .find(|p| p["id"].as_str() == Some(s.project_id.as_str()))
        .expect("created project in list");
    assert_eq!(
        project["settings"]["ticket_start"]["max_in_progress"],
        json!(3),
        "projects list should expose settings.ticket_start.max_in_progress=3, got: {project}"
    );

    // A partial patch of another field must preserve max_in_progress.
    let patched = patch_settings_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &json!({"ticket_start": {"branch": "ticket"}}),
    )
    .await;
    assert_eq!(
        ticket_start(&patched)["max_in_progress"],
        json!(3),
        "partial PATCH must preserve max_in_progress=3, got: {patched}"
    );

    // Flat top-level alias.
    let patched = patch_settings_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &json!({"max_in_progress": 2}),
    )
    .await;
    assert_eq!(
        ticket_start(&patched)["max_in_progress"],
        json!(2),
        "flat max_in_progress alias should set ticket_start.max_in_progress=2, got: {patched}"
    );

    // Explicit null resets to unlimited.
    let nulled = put_settings_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &json!({"ticket_start": {"max_in_progress": null}}),
    )
    .await;
    assert!(
        ticket_start(&nulled)["max_in_progress"].is_null(),
        "null max_in_progress should reset to unlimited, got: {nulled}"
    );

    // {"reset":["ticket_start"]} clears it.
    let _ = put_settings_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &json!({"ticket_start": {"max_in_progress": 4}}),
    )
    .await;
    let reset = patch_settings_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &json!({"reset": ["ticket_start"]}),
    )
    .await;
    assert!(
        ticket_start(&reset)["max_in_progress"].is_null(),
        "reset [ticket_start] should clear max_in_progress, got: {reset}"
    );

    // {"reset":true} clears it.
    let _ = put_settings_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &json!({"ticket_start": {"max_in_progress": 5}}),
    )
    .await;
    let reset_all = patch_settings_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &json!({"reset": true}),
    )
    .await;
    assert!(
        ticket_start(&reset_all)["max_in_progress"].is_null(),
        "reset true should clear max_in_progress, got: {reset_all}"
    );
}

// ---------------------------------------------------------------------------
// 2. Settings: invalid values rejected with 400
// ---------------------------------------------------------------------------

#[tokio::test]
async fn settings_max_in_progress_rejects_invalid_values() {
    let s = setup().await;
    let url = format!("/api/projects/{}/settings", s.project_id);

    for bad in [
        json!(0),
        json!(-1),
        json!(-100),
        json!(1.5),
        json!("2"),
        json!(true),
    ] {
        let payload = json!({"ticket_start": {"max_in_progress": bad}});
        let (status, _h, body) =
            request_json(s.app.clone(), "PUT", &url, Some(&s.cookie), Some(&payload)).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "invalid max_in_progress {bad} should be rejected with 400, got {status} body: {body}"
        );

        let flat = json!({"max_in_progress": bad});
        let (status, _h, body) = patch_json(s.app.clone(), &url, &flat, Some(&s.cookie)).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "invalid flat max_in_progress {bad} should be rejected with 400, got {status} body: {body}"
        );
    }

    let settings = get_settings_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    assert!(
        ticket_start(&settings)["max_in_progress"].is_null(),
        "rejected values must not persist, got: {settings}"
    );
}

// ---------------------------------------------------------------------------
// 3. Cap N=2 across built-in build and custom agents; extra Ready stays queued
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dispatch_max_in_progress_two_caps_all_agents_and_queues_ready() {
    let s = setup().await;
    set_activate_on_create(&s, true).await;
    // Custom agent cap is higher than the project cap so the per-agent cap
    // is not what blocks dispatch.
    let custom = create_agent_ok(s.app.clone(), &s.cookie, &s.project_id, "fast-coder", 5).await;
    let custom_id = custom["id"].as_str().expect("agent id").to_owned();

    let _ = put_settings_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &json!({"ticket_start": {"max_in_progress": 2}}),
    )
    .await;

    let card1 = create_ready_card(s.app.clone(), &s.cookie, &s.project_id, "Build one", None).await;
    let card2 = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Pinned custom one",
        Some(&custom_id),
    )
    .await;
    let card3 = create_ready_card(s.app.clone(), &s.cookie, &s.project_id, "Build two", None).await;
    let card4 = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Pinned custom two",
        Some(&custom_id),
    )
    .await;

    let tick1 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        tick1["dispatched"],
        json!(2),
        "with max_in_progress=2, tick should dispatch at most 2 cards across all agents, got: {tick1}"
    );
    assert_eq!(
        prompt_count(&s.fake),
        2,
        "fake OpenCode should have received exactly 2 prompts at the cap"
    );
    let c1 = fetch_card_ok(s.app.clone(), &s.cookie, &card1).await;
    let c2 = fetch_card_ok(s.app.clone(), &s.cookie, &card2).await;
    assert!(
        c1["session_id"].is_string(),
        "card1 should be dispatched: {c1}"
    );
    assert!(
        c2["session_id"].is_string(),
        "card2 should be dispatched: {c2}"
    );

    // Reconcile accepts the two active sessions; no further dispatch.
    let tick2 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        tick2["accepted"],
        json!(2),
        "tick2 should accept both: {tick2}"
    );
    assert_eq!(
        tick2["dispatched"],
        json!(0),
        "tick2 must stay at cap: {tick2}"
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card1).await,
        "in_progress"
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card2).await,
        "in_progress"
    );
    for (queued, label) in [(&card3, "card3"), (&card4, "card4")] {
        assert_eq!(
            card_kind(s.app.clone(), &s.cookie, &s.project_id, queued).await,
            "ready",
            "{label} should remain Ready while at cap"
        );
        let card = fetch_card_ok(s.app.clone(), &s.cookie, queued).await;
        assert!(
            card["session_id"].is_null(),
            "{label} should have no session_id (never dispatched), got: {card}"
        );
    }

    // Completing one active ticket frees exactly one slot.
    move_card_to_kind(s.app.clone(), &s.cookie, &s.project_id, &card1, "review").await;
    let tick3 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        tick3["dispatched"],
        json!(1),
        "after one active ticket finishes, exactly one queued card should dispatch, got: {tick3}"
    );
    let tick4 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        tick4["dispatched"],
        json!(0),
        "cap of 2 must still block the last queued card, got: {tick4}"
    );
}

// ---------------------------------------------------------------------------
// 4. Cap N=1 is strictly serial and dispatches the next ticket on completion
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dispatch_max_in_progress_one_is_strictly_serial() {
    let s = setup().await;
    set_activate_on_create(&s, true).await;
    let _ = put_settings_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &json!({"ticket_start": {"max_in_progress": 1}}),
    )
    .await;

    let first =
        create_ready_card(s.app.clone(), &s.cookie, &s.project_id, "Serial one", None).await;
    let second =
        create_ready_card(s.app.clone(), &s.cookie, &s.project_id, "Serial two", None).await;
    let third = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Serial three",
        None,
    )
    .await;

    let tick1 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        tick1["dispatched"],
        json!(1),
        "with max_in_progress=1, only one ticket should dispatch, got: {tick1}"
    );
    let first_card = fetch_card_ok(s.app.clone(), &s.cookie, &first).await;
    assert_eq!(
        first_card["session_id"],
        json!("ses_1"),
        "first card: {first_card}"
    );

    let tick2 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick2["accepted"], json!(1), "tick2: {tick2}");
    assert_eq!(
        tick2["dispatched"],
        json!(0),
        "cap=1 blocks second dispatch: {tick2}"
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &first).await,
        "in_progress"
    );
    for queued in [&second, &third] {
        assert_eq!(
            card_kind(s.app.clone(), &s.cookie, &s.project_id, queued).await,
            "ready",
            "queued card should remain Ready at cap=1"
        );
        let card = fetch_card_ok(s.app.clone(), &s.cookie, queued).await;
        assert!(
            card["session_id"].is_null(),
            "queued card must have no session_id, got: {card}"
        );
    }
    assert_eq!(prompt_count(&s.fake), 1, "only one prompt should be sent");

    // First completes -> Review; next ticket dispatches on a later tick.
    move_card_to_kind(s.app.clone(), &s.cookie, &s.project_id, &first, "review").await;
    let tick3 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        tick3["dispatched"],
        json!(1),
        "after active ticket leaves In Progress, exactly one next ticket should dispatch, got: {tick3}"
    );
    let second_card = fetch_card_ok(s.app.clone(), &s.cookie, &second).await;
    assert_eq!(
        second_card["session_id"],
        json!("ses_2"),
        "second card: {second_card}"
    );

    let tick4 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick4["accepted"], json!(1), "tick4: {tick4}");
    assert_eq!(
        tick4["dispatched"],
        json!(0),
        "third card must stay queued: {tick4}"
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &third).await,
        "ready"
    );
}

// ---------------------------------------------------------------------------
// 5. Ready-with-session (pending acceptance) counts toward the cap
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dispatch_max_in_progress_counts_pending_acceptance() {
    let s = setup().await;
    // activate_on_create stays false: dispatched cards are Ready-pending.
    let _ = put_settings_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &json!({"ticket_start": {"max_in_progress": 1}}),
    )
    .await;

    let first =
        create_ready_card(s.app.clone(), &s.cookie, &s.project_id, "Pending one", None).await;
    let second =
        create_ready_card(s.app.clone(), &s.cookie, &s.project_id, "Pending two", None).await;

    let tick1 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick1["dispatched"], json!(1), "tick1: {tick1}");
    let first_card = fetch_card_ok(s.app.clone(), &s.cookie, &first).await;
    assert_eq!(
        first_card["session_id"],
        json!("ses_1"),
        "first card should be dispatched, pending acceptance: {first_card}"
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &first).await,
        "ready",
        "first card stays Ready until its session is active"
    );

    // Tick 2: first is Ready-with-session (pending acceptance), so it counts
    // against max_in_progress=1 even though it is not in_progress yet.
    let tick2 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        tick2["dispatched"],
        json!(0),
        "pending-acceptance card must count toward max_in_progress=1, got: {tick2}"
    );
    let second_card = fetch_card_ok(s.app.clone(), &s.cookie, &second).await;
    assert!(
        second_card["session_id"].is_null(),
        "second card must remain queued while first is pending acceptance, got: {second_card}"
    );

    // Once accepted, it still occupies the single slot.
    fake_activate(&s.fake, "ses_1");
    let tick3 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick3["accepted"], json!(1), "tick3: {tick3}");
    assert_eq!(
        tick3["dispatched"],
        json!(0),
        "tick3 must stay at cap: {tick3}"
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &first).await,
        "in_progress"
    );

    // Leaving In Progress releases the slot.
    move_card_to_kind(s.app.clone(), &s.cookie, &s.project_id, &first, "review").await;
    let tick4 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        tick4["dispatched"],
        json!(1),
        "second card should dispatch after first completes, got: {tick4}"
    );
    let second_card = fetch_card_ok(s.app.clone(), &s.cookie, &second).await;
    assert_eq!(
        second_card["session_id"],
        json!("ses_2"),
        "second card: {second_card}"
    );
}

// ---------------------------------------------------------------------------
// 6. Cap spans pinned custom + built-in build, including project default agent
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dispatch_max_in_progress_applies_to_pinned_and_builtin_build_and_releases_on_completion() {
    let s = setup().await;
    set_activate_on_create(&s, true).await;
    let custom = create_agent_ok(s.app.clone(), &s.cookie, &s.project_id, "solo-coder", 5).await;
    let custom_id = custom["id"].as_str().expect("agent id").to_owned();

    let _ = put_settings_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &json!({"ticket_start": {"max_in_progress": 1, "default_agent": "solo-coder"}}),
    )
    .await;

    // First card explicitly pinned to the custom agent.
    let pinned = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Pinned custom",
        Some(&custom_id),
    )
    .await;
    // Second card explicitly pinned to built-in build.
    let builtin = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Built-in build",
        Some("build"),
    )
    .await;
    // Third card inherits the project default custom agent.
    let defaulted = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Default agent",
        None,
    )
    .await;

    let tick1 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        tick1["dispatched"],
        json!(1),
        "cap=1 must block both the built-in build pin and the project default custom agent, got: {tick1}"
    );
    let pinned_card = fetch_card_ok(s.app.clone(), &s.cookie, &pinned).await;
    assert_eq!(
        pinned_card["session_id"],
        json!("ses_1"),
        "pinned card: {pinned_card}"
    );
    assert_eq!(
        pinned_card["agent_id"],
        json!(custom_id),
        "pinned card should dispatch to the custom agent: {pinned_card}"
    );

    let tick2 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick2["accepted"], json!(1), "tick2: {tick2}");
    assert_eq!(
        tick2["dispatched"],
        json!(0),
        "tick2 must stay at cap: {tick2}"
    );
    for queued in [&builtin, &defaulted] {
        assert_eq!(
            card_kind(s.app.clone(), &s.cookie, &s.project_id, queued).await,
            "ready"
        );
        let card = fetch_card_ok(s.app.clone(), &s.cookie, queued).await;
        assert!(
            card["session_id"].is_null(),
            "queued card must have no session_id, got: {card}"
        );
    }

    // Complete the custom-agent card; built-in build pin must be allowed next.
    move_card_to_kind(s.app.clone(), &s.cookie, &s.project_id, &pinned, "review").await;
    let tick3 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        tick3["dispatched"],
        json!(1),
        "built-in build card should dispatch once the cap is free, got: {tick3}"
    );
    let builtin_card = fetch_card_ok(s.app.clone(), &s.cookie, &builtin).await;
    assert_eq!(
        builtin_card["session_id"],
        json!("ses_2"),
        "built-in build card should now dispatch: {builtin_card}"
    );

    let tick4 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick4["accepted"], json!(1), "tick4: {tick4}");
    assert_eq!(
        tick4["dispatched"],
        json!(0),
        "default-agent card must stay queued: {tick4}"
    );
    let defaulted_card = fetch_card_ok(s.app.clone(), &s.cookie, &defaulted).await;
    assert!(
        defaulted_card["session_id"].is_null(),
        "default-agent card should still be queued, got: {defaulted_card}"
    );

    // Complete the built-in build card; the project-default custom agent card goes next.
    move_card_to_kind(s.app.clone(), &s.cookie, &s.project_id, &builtin, "review").await;
    let tick5 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        tick5["dispatched"],
        json!(1),
        "project-default agent card should dispatch once cap is free, got: {tick5}"
    );
    let defaulted_card = fetch_card_ok(s.app.clone(), &s.cookie, &defaulted).await;
    assert_eq!(
        defaulted_card["session_id"],
        json!("ses_3"),
        "project-default card should dispatch after cap release: {defaulted_card}"
    );
}

// ---------------------------------------------------------------------------
// 7. Reset to unlimited restores unrestricted dispatch
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dispatch_max_in_progress_reset_to_unlimited_dispatches_all_ready() {
    let s = setup().await;
    set_activate_on_create(&s, true).await;
    let _ = put_settings_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &json!({"ticket_start": {"max_in_progress": 1}}),
    )
    .await;

    let first = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Before reset",
        None,
    )
    .await;
    let queued = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Waiting for reset",
        None,
    )
    .await;

    let tick1 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        tick1["dispatched"],
        json!(1),
        "cap=1 should dispatch only one card before reset, got: {tick1}"
    );
    let _ = tick_ok(s.app.clone(), &s.cookie).await; // accepts first

    // Explicit null clears the cap.
    let cleared = patch_settings_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &json!({"ticket_start": {"max_in_progress": null}}),
    )
    .await;
    assert!(
        ticket_start(&cleared)["max_in_progress"].is_null(),
        "null should clear max_in_progress, got: {cleared}"
    );

    let extra1 = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "After reset 1",
        None,
    )
    .await;
    let extra2 = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "After reset 2",
        None,
    )
    .await;
    let tick2 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        tick2["dispatched"],
        json!(3),
        "unlimited dispatch should pick up all 3 queued cards, got: {tick2}"
    );
    for card in [&queued, &extra1, &extra2] {
        let fetched = fetch_card_ok(s.app.clone(), &s.cookie, card).await;
        assert!(
            fetched["session_id"].is_string(),
            "card should be dispatched after reset to unlimited, got: {fetched}"
        );
    }
    let _ = first;
}

// ---------------------------------------------------------------------------
// 8. Cap applies per project independently
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dispatch_max_in_progress_is_per_project() {
    let s = setup().await;
    set_activate_on_create(&s, true).await;
    let other_project = create_second_project(&s, "Beta").await;

    let _ = put_settings_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &json!({"ticket_start": {"max_in_progress": 1}}),
    )
    .await;
    // Beta has no cap (unlimited).
    let beta_defaults = get_settings_ok(s.app.clone(), &s.cookie, &other_project).await;
    assert!(
        ticket_start(&beta_defaults)["max_in_progress"].is_null(),
        "Beta should default to unlimited, got: {beta_defaults}"
    );

    let a1 = create_ready_card(s.app.clone(), &s.cookie, &s.project_id, "Alpha 1", None).await;
    let a2 = create_ready_card(s.app.clone(), &s.cookie, &s.project_id, "Alpha 2", None).await;
    let b1 = create_ready_card(s.app.clone(), &s.cookie, &other_project, "Beta 1", None).await;
    let b2 = create_ready_card(s.app.clone(), &s.cookie, &other_project, "Beta 2", None).await;

    let tick1 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        tick1["dispatched"],
        json!(3),
        "Alpha should dispatch 1 (cap=1) and Beta should dispatch 2 (unlimited), got: {tick1}"
    );
    let tick2 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick2["accepted"], json!(3), "tick2: {tick2}");
    assert_eq!(
        tick2["dispatched"],
        json!(0),
        "Alpha 2 must remain queued while Alpha 1 is active, got: {tick2}"
    );
    let a2_card = fetch_card_ok(s.app.clone(), &s.cookie, &a2).await;
    assert!(
        a2_card["session_id"].is_null(),
        "Alpha 2 should have no session_id, got: {a2_card}"
    );
    for b in [&b1, &b2] {
        let card = fetch_card_ok(s.app.clone(), &s.cookie, b).await;
        assert!(
            card["session_id"].is_string(),
            "Beta card should dispatch: {card}"
        );
    }
    let _ = a1;
}

// ---------------------------------------------------------------------------
// 9. Per-agent max_concurrent: unlimited sentinel skips the agent cap while
//    finite caps keep capping and the project-wide cap still applies.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dispatch_unlimited_agent_max_concurrent_dispatches_all_ready_when_project_cap_null() {
    let s = setup().await;
    set_activate_on_create(&s, true).await;
    // Project cap stays at its default null (unlimited).
    let orchestrator = create_agent_with_max_concurrent_value_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "tdd-mistral-orchestrator",
        "unlimited",
    )
    .await;
    assert_eq!(
        orchestrator["max_concurrent"],
        json!(0),
        "unlimited agent should serialize max_concurrent=0, got: {orchestrator}"
    );
    assert_eq!(
        orchestrator["max_concurrent_unlimited"],
        json!(true),
        "unlimited agent should serialize max_concurrent_unlimited=true, got: {orchestrator}"
    );
    let agent_id = orchestrator["id"].as_str().expect("agent id").to_owned();

    let mut cards = Vec::new();
    for index in 1..=6 {
        cards.push(
            create_ready_card(
                s.app.clone(),
                &s.cookie,
                &s.project_id,
                &format!("Orchestrated card {index}"),
                Some(&agent_id),
            )
            .await,
        );
    }

    let tick1 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        tick1["dispatched"],
        json!(6),
        "an unlimited agent with project cap null must dispatch all 6 Ready cards, got: {tick1}"
    );
    assert_eq!(
        prompt_count(&s.fake),
        6,
        "fake OpenCode should receive 6 prompts"
    );
    for (index, card) in cards.iter().enumerate() {
        let fetched = fetch_card_ok(s.app.clone(), &s.cookie, card).await;
        assert!(
            fetched["session_id"].is_string(),
            "card {} should be dispatched, got: {fetched}",
            index + 1
        );
    }
    let tick2 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        tick2["accepted"],
        json!(6),
        "tick2 should accept all 6 active sessions, got: {tick2}"
    );
    assert_eq!(
        tick2["dispatched"],
        json!(0),
        "tick2 should have nothing left to dispatch, got: {tick2}"
    );
}

#[tokio::test]
async fn dispatch_finite_agent_max_concurrent_still_caps_ready_cards() {
    let s = setup().await;
    set_activate_on_create(&s, true).await;
    let agent = create_agent_ok(s.app.clone(), &s.cookie, &s.project_id, "capped", 2).await;
    assert_eq!(
        agent["max_concurrent"],
        json!(2),
        "finite agent cap should be preserved, got: {agent}"
    );
    assert_eq!(
        agent["max_concurrent_unlimited"],
        json!(false),
        "finite agent must not be reported unlimited, got: {agent}"
    );
    let agent_id = agent["id"].as_str().expect("agent id").to_owned();

    let mut cards = Vec::new();
    for index in 1..=5 {
        cards.push(
            create_ready_card(
                s.app.clone(),
                &s.cookie,
                &s.project_id,
                &format!("Capped card {index}"),
                Some(&agent_id),
            )
            .await,
        );
    }

    let tick1 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        tick1["dispatched"],
        json!(2),
        "a finite agent cap of 2 must dispatch only 2 of 5 Ready cards, got: {tick1}"
    );
    let tick2 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick2["accepted"], json!(2), "tick2: {tick2}");
    assert_eq!(
        tick2["dispatched"],
        json!(0),
        "the finite agent cap must keep the remaining cards queued, got: {tick2}"
    );
    for (index, card) in cards.iter().enumerate().skip(2) {
        let fetched = fetch_card_ok(s.app.clone(), &s.cookie, card).await;
        assert!(
            fetched["session_id"].is_null(),
            "card {} should stay undispatched at the agent cap, got: {fetched}",
            index + 1
        );
    }

    // Completing one active ticket frees exactly one slot.
    move_card_to_kind(s.app.clone(), &s.cookie, &s.project_id, &cards[0], "review").await;
    let tick3 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        tick3["dispatched"],
        json!(1),
        "one completed card should free exactly one slot, got: {tick3}"
    );
    let tick4 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        tick4["dispatched"],
        json!(0),
        "the agent cap of 2 must still hold after refilling one slot, got: {tick4}"
    );
}

#[tokio::test]
async fn dispatch_unlimited_agent_still_respects_project_max_in_progress() {
    let s = setup().await;
    set_activate_on_create(&s, true).await;
    let agent = create_agent_with_max_concurrent_value_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "unlimited-but-proj-capped",
        "0",
    )
    .await;
    assert_eq!(
        agent["max_concurrent_unlimited"],
        json!(true),
        "0 sentinel should serialize as unlimited, got: {agent}"
    );
    let agent_id = agent["id"].as_str().expect("agent id").to_owned();
    let _ = put_settings_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &json!({"ticket_start": {"max_in_progress": 2}}),
    )
    .await;

    let mut cards = Vec::new();
    for index in 1..=5 {
        cards.push(
            create_ready_card(
                s.app.clone(),
                &s.cookie,
                &s.project_id,
                &format!("Project capped card {index}"),
                Some(&agent_id),
            )
            .await,
        );
    }

    let tick1 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        tick1["dispatched"],
        json!(2),
        "project max_in_progress=2 must still cap an unlimited agent, got: {tick1}"
    );
    let tick2 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick2["accepted"], json!(2), "tick2: {tick2}");
    assert_eq!(
        tick2["dispatched"],
        json!(0),
        "project cap must keep the remaining cards queued, got: {tick2}"
    );
    for (index, card) in cards.iter().enumerate().skip(2) {
        let fetched = fetch_card_ok(s.app.clone(), &s.cookie, card).await;
        assert!(
            fetched["session_id"].is_null(),
            "card {} should stay undispatched under the project cap, got: {fetched}",
            index + 1
        );
    }

    // Clearing the project cap lets the remaining cards dispatch.
    let _ = patch_settings_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &json!({"ticket_start": {"max_in_progress": null}}),
    )
    .await;
    let tick3 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        tick3["dispatched"],
        json!(3),
        "clearing the project cap must dispatch the remaining 3 cards on the unlimited agent, got: {tick3}"
    );
}
