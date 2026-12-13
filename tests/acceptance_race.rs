//! RED-phase tests for the fast-finish acceptance race.
//!
//! Bug: a session that starts AND finishes between coordinator ticks (30s
//! apart) is never seen active, so its card sits in Ready-pending until the
//! 15-min never-started timeout.
//!
//! Contract under test (future implementation) for Ready-pending reconcile
//! when the session is NOT in the active set (active check first, unchanged):
//! - Probe transcript via `GET /api/session/{id}/message`:
//!   - fetch succeeds AND contains >=1 assistant message (type/role
//!     assistant, any content incl. empty reasoning/tool parts):
//!     - assistant texts non-empty -> accept: move to in_progress,
//!       session_seen_active=1, accepted++ (existing accept outcome comment).
//!       Next tick (still not active, seen) -> Review via existing finish path.
//!     - assistant texts empty -> move to Blocked, last_error contains
//!       "no output", failed++ (do NOT wait for timeout).
//!   - transcript has NO assistant messages yet (user only) -> leave pending
//!     (timeout fallback unchanged).
//!   - transcript fetch fails -> leave pending.
//!
//! Fake is `tests/acceptance.rs` extended with
//! `GET /api/session/{id}/message` controlled by `state.transcript_mode`:
//! - "output":         user + assistant with text "all done"
//! - "emptyassistant": user + assistant with only empty reasoning part
//!                     {"type":"reasoning","text":""}
//! - "useronly":       only user item
//! - "fail":           500
//! Sessions are never activated in fake (`activate_on_create=false` for all
//! these tests) and `acceptance_timeout_secs` is the default 900 via `setup`,
//! so no transition below may be attributed to the never-started timeout.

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
        "opencode-board-acceptance-race-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-acceptance-race-root-{}",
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
// Fake OpenCode server (acceptance.rs fake + transcript endpoint)
// ---------------------------------------------------------------------------

struct FakeState {
    calls: Vec<String>,
    prompt_bodies: Vec<String>,
    active: HashSet<String>,
    fail_prompt: bool,
    session_counter: u32,
    /// When true, newly created sessions are immediately active.
    /// Default false: tests toggle `active` explicitly.
    activate_on_create: bool,
    worktree_dir: String,
    project_list: Value,
    /// Controls `GET /api/session/{id}/message`:
    /// "output" | "emptyassistant" | "useronly" | "fail".
    transcript_mode: String,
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
    // Real shape: session wrapped in `data`; NOT auto-activated (unless flag).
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
    let raw = body_text(&body);
    let fail = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!(
            "POST /api/session/{id}/prompt {raw}"
        ));
        st.prompt_bodies.push(raw);
        st.fail_prompt
    };
    if fail {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "boom" })),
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
    let mut map = serde_json::Map::new();
    for id in ids {
        map.insert(id, json!({ "type": "running" }));
    }
    Ok(Json(json!({ "data": Value::Object(map) })))
}

/// Transcript endpoint driven by `state.transcript_mode`:
/// - "output":         user + assistant(text "all done")
/// - "emptyassistant": user + assistant with sole empty reasoning part
/// - "useronly":       only the user item (session has not produced output)
/// - "fail":           500
async fn fake_session_messages(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mode = {
        let mut st = state.lock().expect("fake state lock");
        st.calls
            .push(format!("GET /api/session/{id}/message "));
        st.transcript_mode.clone()
    };
    let user = json!({
        "role": "user",
        "content": [{ "type": "text", "text": "work on it" }]
    });
    match mode.as_str() {
        "fail" => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "boom" })),
        )),
        "useronly" => Ok(Json(json!({ "data": [user] }))),
        "emptyassistant" => Ok(Json(json!({
            "data": [
                user,
                {
                    "role": "assistant",
                    "content": [{ "type": "reasoning", "text": "" }]
                }
            ]
        }))),
        // "output" (default)
        _ => Ok(Json(json!({
            "data": [
                user,
                {
                    "role": "assistant",
                    "content": [{ "type": "text", "text": "all done" }]
                }
            ]
        }))),
    }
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
        prompt_bodies: Vec::new(),
        active: HashSet::new(),
        fail_prompt: false,
        session_counter: 0,
        // Fast-finish race tests: session is NEVER in the active set.
        activate_on_create: false,
        worktree_dir: worktree_dir.to_owned(),
        project_list: json!([]),
        transcript_mode: "output".to_owned(),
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
    config.project_roots = vec![root.clone()];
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

/// Default acceptance timeout (900s): no transition in these tests may be
/// attributed to the never-started timeout firing.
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

fn set_transcript_mode(fake: &Arc<Mutex<FakeState>>, mode: &str) {
    fake.lock().expect("fake state lock").transcript_mode = mode.to_owned();
}

/// Project + agent + Ready card, with the fake transcript set to `mode`.
/// Session activation is off (`activate_on_create=false` in the fake), so the
/// dispatched session is never in the active set: it "starts and finishes
/// between ticks" from the coordinator's point of view.
async fn setup_ready_card(s: &Setup, mode: &str, title: &str, description: &str) -> String {
    set_transcript_mode(&s.fake, mode);
    let _agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &agent_payload("fast-coder", 2),
    )
    .await;
    create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        title,
        description,
    )
    .await
}

/// Tick 1: dispatch. Card stays Ready-pending with a session the fake never
/// activates. Returns nothing (asserts dispatch landed).
async fn tick1_dispatch(s: &Setup, card_id: &str) {
    let _ = (&s.root, &s.dir, &s.worktree_dir);
    let tick1 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick1["dispatched"], json!(1), "tick1: {tick1}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, card_id).await,
        "ready",
        "dispatched card should be Ready-pending right after dispatch"
    );
    let card = fetch_card_ok(s.app.clone(), &s.cookie, card_id).await;
    assert_eq!(card["session_id"], json!("ses_1"), "card: {card}");
    assert_eq!(card["attempts"], json!(1), "card: {card}");
}

// ---------------------------------------------------------------------------
// 1. Fast finish with output: transcript probe accepts, next tick reviews
// ---------------------------------------------------------------------------

#[tokio::test]
async fn fast_finish_with_output_accepts_then_reviews() {
    let s = setup().await;
    let card_id = setup_ready_card(&s, "output", "Fast finish", "Starts and finishes between ticks").await;

    // Tick 1: dispatch; session never activated in fake.
    tick1_dispatch(&s, &card_id).await;

    // Tick 2: session still not active, but transcript has assistant output
    // ("all done") -> probe accepts: in_progress, accepted=1.
    let tick2 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick2["accepted"], json!(1), "tick2: {tick2}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "in_progress",
        "card should move to in_progress once transcript probe accepts it"
    );

    // Tick 3: still not active, but now seen-active -> existing finish path
    // moves it to Review.
    let tick3 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick3["completed"], json!(1), "tick3: {tick3}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "review",
        "card accepted via transcript probe should reach Review on the next tick"
    );
}

// ---------------------------------------------------------------------------
// 2. Fast finish with empty assistant output: Blocked without timeout
// ---------------------------------------------------------------------------

#[tokio::test]
async fn fast_finish_empty_blocks_without_timeout() {
    let s = setup().await;
    let card_id = setup_ready_card(
        &s,
        "emptyassistant",
        "Empty finish",
        "Assistant message exists but carries no text",
    )
    .await;

    // Tick 1: dispatch; session never activated in fake.
    tick1_dispatch(&s, &card_id).await;

    // Tick 2: transcript has an assistant message with only empty reasoning
    // -> Blocked with "no output" immediately (default 900s timeout not hit).
    let tick2 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick2["failed"], json!(1), "tick2: {tick2}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "blocked",
        "empty-output fast finish should move to Blocked without waiting for timeout"
    );
    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    let last_error = card["last_error"]
        .as_str()
        .unwrap_or_else(|| panic!("blocked card should have last_error, got: {card}"))
        .to_owned();
    assert!(
        last_error.contains("no output"),
        "last_error should contain \"no output\", got: {last_error}"
    );
}

// ---------------------------------------------------------------------------
// 3. Not started (user-only transcript): stays Ready-pending
// ---------------------------------------------------------------------------

#[tokio::test]
async fn not_started_stays_pending() {
    let s = setup().await;
    let card_id = setup_ready_card(
        &s,
        "useronly",
        "Not started",
        "Transcript has only the user prompt",
    )
    .await;

    // Tick 1: dispatch; session never activated in fake.
    tick1_dispatch(&s, &card_id).await;

    // Tick 2: no assistant messages yet -> leave pending (timeout fallback
    // unchanged; default 900s timeout has not elapsed).
    let tick2 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick2["dispatched"], json!(0), "tick2: {tick2}");
    assert_eq!(tick2["accepted"], json!(0), "tick2: {tick2}");
    assert_eq!(tick2["failed"], json!(0), "tick2: {tick2}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "ready",
        "card with user-only transcript should stay Ready-pending"
    );
    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert_eq!(card["session_id"], json!("ses_1"), "card: {card}");
    assert_eq!(card["attempts"], json!(1), "card: {card}");
}

// ---------------------------------------------------------------------------
// 4. Transcript fetch failure: stays Ready-pending
// ---------------------------------------------------------------------------

#[tokio::test]
async fn transcript_fetch_failure_stays_pending() {
    let s = setup().await;
    let card_id = setup_ready_card(
        &s,
        "fail",
        "Transcript unavailable",
        "Transcript fetch will 500",
    )
    .await;

    // Tick 1: dispatch; session never activated in fake.
    tick1_dispatch(&s, &card_id).await;

    // Tick 2: transcript fetch fails -> leave pending (no accept, no block).
    let tick2 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick2["dispatched"], json!(0), "tick2: {tick2}");
    assert_eq!(tick2["accepted"], json!(0), "tick2: {tick2}");
    assert_eq!(tick2["failed"], json!(0), "tick2: {tick2}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "ready",
        "card whose transcript fetch fails should stay Ready-pending"
    );
    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert_eq!(card["session_id"], json!("ses_1"), "card: {card}");
    assert_eq!(card["attempts"], json!(1), "card: {card}");
}
