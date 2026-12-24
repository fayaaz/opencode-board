//! RED-phase tests for global (OpenCode) agent visibility + import.
//!
//! Contract under test (future implementation):
//! - `GET /api/projects/{id}/agents` gains `"opencode_agents"`: normalized
//!   passthrough of upstream `GET /api/agent` `data` entries
//!   ({id,name,description,mode,model:{providerID,id,variant}|string|null,...}).
//!   Unknown project 404. Upstream down -> `opencode_agents = []` (still 200
//!   with `agents`/`builtins`).
//! - `POST /api/projects/{id}/agents/from-opencode {slug}` (auth): fetch
//!   upstream `/api/agent`, find entry `id == slug`; not found -> 404
//!   `{"error":...}`; upstream fail -> 502. Existing (project,slug) -> 409.
//!   Creates a profile: slug=id, name=name||slug, description||"", mode||
//!   "primary", provider/model/variant parsed tolerantly from entry.model
//!   (object {id,providerID,variant?} OR string "provider/model[#variant]"
//!   OR absent->nulls), system||"", color if present, steps=null,
//!   permission_preset="edit", tags=[], max_concurrent=3, enabled=true,
//!   file_path=null (no .opencode/agents file written for imports).
//!   201 profile JSON, same shape as create-agent.
//! - Imported profile fully usable: pin via PATCH card, dispatch switches
//!   agent slug + model (provider/model/variant), card enrichment shows
//!   provider/model.
//! - Coordinator chat `assign_agent {card_id, agent_slug}`: slug not in DB
//!   agents for project -> materialize via same import logic, then pin;
//!   unknown slug everywhere -> error entry.
//! - Frontend: `GET /app.js` contains "/from-opencode" and "Global agents".
//!
//! Fake OpenCode merges the strict real-shapes fake
//! (`tests/model_visibility.rs` / `tests/real_api_shapes.rs`: session create
//! activates immediately; agent body exactly `{"agent": ...}`; model body
//! exactly `{"model": {"id","providerID","variant"?}}`) with the
//! coordinator-chat fake (`tests/coordinator_chat.rs`: queued replies,
//! messages list, POST prompt appends user+assistant,
//! `GET /api/session/{id}/message`), plus:
//! - `GET /api/agent` -> `{"location":{"directory":"<ROOT>"},"data":[...]}`.

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::collections::{HashSet, VecDeque};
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
// Temp dirs / DB (mirroring tests/model_visibility.rs)
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-global-agents-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-global-agents-root-{}",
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
// FAKE OpenCode server: strict real shapes + agent catalog + chat messages
// ---------------------------------------------------------------------------

struct FakeState {
    calls: Vec<String>,
    agent_bodies: Vec<String>,
    model_bodies: Vec<String>,
    prompt_bodies: Vec<String>,
    active: HashSet<String>,
    worktree_dir: String,
    project_list: Value,
    /// Root reported as `location.directory` by `GET /api/agent` when the
    /// request carries no `x-opencode-directory` header.
    agent_location_dir: String,
    /// Project-local agents keyed by the directory they belong to. The fake
    /// only returns them when the request's `x-opencode-directory` header
    /// matches, mirroring the real host API.
    project_agents: Vec<(String, Value)>,
    /// When set, only the UNSCOPED `GET /api/agent` call (no
    /// `x-opencode-directory` header) fails with 500, while the scoped call
    /// keeps succeeding. Models a catalog whose global baseline is
    /// unavailable.
    fail_unscoped_agent: bool,
    // chat (coordinator_chat pattern)
    replies: VecDeque<String>,
    messages: Vec<(String, String)>,
    fail_prompt: bool,
    no_reply: bool,
    session_create_count: usize,
    session_counter: usize,
    create_directories: Vec<String>,
    last_prompt_text: String,
    prompt_texts: Vec<String>,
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
    let raw = body_text(&body);
    let directory = parse_body(&raw)
        .and_then(|v| {
            v.get("location")
                .and_then(|loc| loc.get("directory"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let mut st = state.lock().expect("fake state lock");
    st.calls.push(format!("POST /api/session {raw}"));
    st.session_create_count += 1;
    st.session_counter += 1;
    let id = format!("ses_real_{}", st.session_counter);
    st.create_directories.push(directory);
    // Active-on-create: immediate activation (acceptance tick-2 works).
    st.active.insert(id.clone());
    Ok(Json(json!({ "data": { "id": id, "projectID": "oc-1" } })))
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

/// Merged prompt handler: strict real-shapes validation (non-empty `text`)
/// plus the coordinator-chat pattern (record prompt text, append user msg,
/// pop a queued reply as assistant msg unless `no_reply`/`fail_prompt`).
async fn fake_session_prompt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    let text = parse_body(&raw)
        .and_then(|v| v.get("text").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default();
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls
            .push(format!("POST /api/session/{id}/prompt {raw}"));
        st.prompt_bodies.push(raw.clone());
        if st.fail_prompt {
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "prompt failed" })),
            ));
        }
        if text.is_empty() {
            return Err(invalid_request());
        }
        st.last_prompt_text = text.clone();
        st.prompt_texts.push(text.clone());
        st.messages.push(("user".to_owned(), text));
        if !st.no_reply {
            if let Some(reply) = st.replies.pop_front() {
                st.messages.push(("assistant".to_owned(), reply));
            }
        }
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
        "id": "muse-ember-1.1-free",
        "providerID": "opencode",
        "modelID": "muse-ember-1.1-free",
        "name": "Muse Ember 1.1 Free"
    })))
}

/// Global agent catalog. NOTE: `fast-explore` uses the STRING model form
/// `"provider/model"` to exercise parser tolerance on import. Project-local
/// agents are appended only when the request scopes to their directory via
/// `x-opencode-directory` (the real host API's behaviour).
async fn fake_agent_catalog(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let requested_dir = headers
        .get("x-opencode-directory")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let (location_dir, project_agents) = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!(
            "GET /api/agent dir={}",
            requested_dir.as_deref().unwrap_or("")
        ));
        if requested_dir.is_none() && st.fail_unscoped_agent {
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "unscoped agent catalog unavailable" })),
            ));
        }
        let location = requested_dir
            .clone()
            .unwrap_or_else(|| st.agent_location_dir.clone());
        let extra = st
            .project_agents
            .iter()
            .filter(|(dir, _)| requested_dir.as_deref() == Some(dir.as_str()))
            .map(|(_, entry)| entry.clone())
            .collect::<Vec<_>>();
        (location, extra)
    };
    let mut data = vec![
        json!({ "id": "build", "name": "Build", "mode": "primary",
                      "description": "default" }),
        json!({ "id": "deep-reviewer", "name": "Deep Reviewer", "mode": "all",
                      "description": "Thorough reviewer",
                      "model": { "id": "claude-sonnet-5",
                                 "providerID": "anthropic", "variant": "high" },
                      "system": "Review deeply.", "color": "#3366ff" }),
        json!({ "id": "fast-explore", "name": "Fast Explore", "mode": "subagent",
                      "description": "Quick lookup",
                      "model": "opencode-go/deepseek-v4.1-flash" }),
    ];
    data.extend(project_agents);
    Ok(Json(json!({
        "location": { "directory": location_dir },
        "data": data
    })))
}

async fn spawn_fake_opencode(root: &Path, worktree_dir: &str) -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        calls: Vec::new(),
        agent_bodies: Vec::new(),
        model_bodies: Vec::new(),
        prompt_bodies: Vec::new(),
        active: HashSet::new(),
        worktree_dir: worktree_dir.to_owned(),
        project_list: json!([]),
        agent_location_dir: root.display().to_string(),
        project_agents: Vec::new(),
        fail_unscoped_agent: false,
        replies: VecDeque::new(),
        messages: Vec::new(),
        fail_prompt: false,
        no_reply: false,
        session_create_count: 0,
        session_counter: 0,
        create_directories: Vec::new(),
        last_prompt_text: String::new(),
        prompt_texts: Vec::new(),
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
        .route("/api/model/default", get(fake_default_model))
        .route("/api/agent", get(fake_agent_catalog))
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

fn last_parsed_body(bodies: &[String], what: &str) -> Value {
    let raw = bodies
        .last()
        .unwrap_or_else(|| panic!("expected at least one recorded {what} call body"));
    serde_json::from_str(raw)
        .unwrap_or_else(|err| panic!("recorded {what} body should be JSON ({err}), got: {raw}"))
}

fn last_agent_body(fake: &Arc<Mutex<FakeState>>) -> Value {
    let st = fake.lock().expect("fake state lock");
    last_parsed_body(&st.agent_bodies, "agent")
}

fn last_model_body(fake: &Arc<Mutex<FakeState>>) -> Value {
    let st = fake.lock().expect("fake state lock");
    last_parsed_body(&st.model_bodies, "model")
}

// ---------------------------------------------------------------------------
// App helpers (mirroring tests/model_visibility.rs)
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
    root: PathBuf,
    #[allow(dead_code)]
    dir: PathBuf,
    project_id: String,
    db_url: String,
    fake: Arc<Mutex<FakeState>>,
    #[allow(dead_code)]
    worktree_dir: String,
}

async fn create_project_ok(
    app: Router,
    cookie: &str,
    root: &Path,
    dir_name: &str,
    name: &str,
) -> String {
    let dir = project_dir(root, dir_name);
    let (status, _h, project) = post_json(
        app,
        "/api/projects",
        &json!({ "name": name, "directory": dir.display().to_string() }),
        Some(cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create project {name} should succeed, got: {project}"
    );
    project["id"]
        .as_str()
        .unwrap_or_else(|| panic!("project should have a string id, got: {project}"))
        .to_owned()
}

async fn setup() -> Setup {
    let root = temp_project_root();
    let dir = project_dir(&root, "alpha");
    let worktree_dir = root.join("worktree-task-x").display().to_string();
    let (fake_url, fake) = spawn_fake_opencode(&root, &worktree_dir).await;
    {
        let mut st = fake.lock().expect("fake state lock");
        st.project_agents.push((
            dir.display().to_string(),
            json!({
                "id": "project-reviewer",
                "name": "Project Reviewer",
                "mode": "subagent",
                "description": "Project-local reviewer",
                "model": "opencode-go/muse-ember-1.1-free#high"
            }),
        ));
    }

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

/// Fresh app + project rooted at `root` whose project directory is `dir`
/// (created on disk by `project_dir`, or a not-on-disk "ghost" path). Unlike
/// `setup` this registers no project-local agents in the fake catalog, so
/// tests can decide exactly what the scoped listing returns.
async fn setup_project_in(root: PathBuf, dir: PathBuf, name: &str) -> Setup {
    let worktree_dir = root.join("worktree-task-x").display().to_string();
    let (fake_url, fake) = spawn_fake_opencode(&root, &worktree_dir).await;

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
        &json!({ "name": name, "directory": dir.display().to_string() }),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create project {name} should succeed, got: {project}"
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

/// `POST /api/projects/{id}/agents/sync`, returning status + JSON body.
async fn sync_agents(app: Router, cookie: &str, project_id: &str) -> (StatusCode, Value) {
    let (status, _h, body) = request_json(
        app,
        "POST",
        &format!("/api/projects/{project_id}/agents/sync"),
        Some(cookie),
        None,
    )
    .await;
    (status, body)
}

/// The DB-backed agent row for `slug`, if the listing has one.
fn agent_by_slug(listing: &Value, slug: &str) -> Option<Value> {
    listing["agents"]
        .as_array()?
        .iter()
        .find(|agent| agent["slug"] == json!(slug))
        .cloned()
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

fn entry_id(entry: &Value) -> Option<String> {
    if let Some(s) = entry.as_str() {
        return Some(s.to_owned());
    }
    entry["id"]
        .as_str()
        .or_else(|| entry["slug"].as_str())
        .map(str::to_owned)
}

async fn get_agents_ok(app: Router, cookie: &str, project_id: &str) -> Value {
    let (status, _h, body) = get_json(
        app,
        &format!("/api/projects/{project_id}/agents"),
        Some(cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "get agents should succeed, got status {status} body: {body}"
    );
    body
}

async fn import_from_opencode(
    app: Router,
    cookie: Option<&str>,
    project_id: &str,
    slug: &str,
) -> (StatusCode, Value) {
    let (status, _h, body) = post_json(
        app,
        &format!("/api/projects/{project_id}/agents/from-opencode"),
        &json!({ "slug": slug }),
        cookie,
    )
    .await;
    (status, body)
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

// Coordinator-chat helpers (mirroring tests/coordinator_chat.rs)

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

/// Build an assistant reply carrying a ```board-actions block.
fn reply_with_actions(lead: &str, actions: Value) -> String {
    let block = json!({ "actions": actions }).to_string();
    format!("{lead}\n```board-actions\n{block}\n```")
}

fn actions_applied(body: &Value) -> &Vec<Value> {
    body["actions_applied"]
        .as_array()
        .unwrap_or_else(|| panic!("actions_applied should be an array, got: {body}"))
}

// ---------------------------------------------------------------------------
// 1. list_includes_opencode_agents
// ---------------------------------------------------------------------------

#[tokio::test]
async fn list_includes_opencode_agents() {
    let s = setup().await;

    let (status, _h, text) = request_raw(
        s.app.clone(),
        "GET",
        &format!("/api/projects/{}/agents", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET agents should succeed, got status {status} body: {text}"
    );
    assert!(
        text.contains("deep-reviewer"),
        "agents body should mention global agent \"deep-reviewer\", got: {text}"
    );

    let body: Value = serde_json::from_str(&text)
        .unwrap_or_else(|err| panic!("agents body should be JSON ({err}), got: {text}"));
    assert!(
        body.get("agents").is_some_and(|a| a.is_array()),
        "body.agents should be present as an array, got: {body}"
    );
    assert!(
        body.get("builtins").is_some_and(|b| b.is_array()),
        "body.builtins should be present as an array, got: {body}"
    );
    let opencode_agents = body["opencode_agents"]
        .as_array()
        .unwrap_or_else(|| panic!("body.opencode_agents should be an array, got: {body}"));
    assert!(
        opencode_agents
            .iter()
            .any(|a| entry_id(a).as_deref() == Some("deep-reviewer")),
        "opencode_agents should contain id \"deep-reviewer\", got: {opencode_agents:?}"
    );
}

// ---------------------------------------------------------------------------
// 1b. project-local agents: directory scoping, dedupe, materialization
// ---------------------------------------------------------------------------

/// The host `/api/agent` API is directory-scoped through the
/// `x-opencode-directory` header, so the raw passthrough includes the project's
/// own agents. The LISTING is catalog-first (ticket d1089349, increment 4): the
/// scoped catalog's project-local agent is mirrored into the board read model
/// exactly once and de-duplicated out of the `opencode_agents` import list
/// instead of being offered for import a second time.
#[tokio::test]
async fn project_agents_visible_in_import_list_and_passthrough() {
    let s = setup().await;

    let (status, _h, text) = request_raw(
        s.app.clone(),
        "GET",
        &format!("/api/projects/{}/opencode/agents", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "agents passthrough should succeed, got body: {text}"
    );
    assert!(
        text.contains("project-reviewer"),
        "passthrough should include the project-local agent, got: {text}"
    );

    let body = get_agents_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    let agents = body["agents"]
        .as_array()
        .unwrap_or_else(|| panic!("body.agents should be an array, got: {body}"));
    let project_rows: Vec<&Value> = agents
        .iter()
        .filter(|a| a["slug"] == json!("project-reviewer"))
        .collect();
    assert_eq!(
        project_rows.len(),
        1,
        "the scoped catalog's project-local agent must be mirrored into exactly one board \
         row, got: {body}"
    );
    let opencode_agents = body["opencode_agents"]
        .as_array()
        .unwrap_or_else(|| panic!("body.opencode_agents should be an array, got: {body}"));
    assert!(
        !opencode_agents
            .iter()
            .any(|a| entry_id(a).as_deref() == Some("project-reviewer")),
        "the mirrored project-local agent must be de-duplicated out of the import list, \
         got: {opencode_agents:?}"
    );

    // Evidence for HOW the project is scoped: the upstream call must carry the
    // project directory header (the host API has no query-parameter scoping).
    let calls = s.fake.lock().expect("fake state lock").calls.clone();
    let expected = format!("dir={}", s.dir.display());
    assert!(
        calls.iter().any(|call| call.contains(&expected)),
        "GET /api/agent should be directory-scoped with {expected:?}, got calls: {calls:?}"
    );
}

/// The OpenCode catalog is first on the listing path too: when a file-defined
/// agent and a catalog entry share an id, the board shows ONE row whose fields
/// come from the catalog entry (never a duplicate, never the file's fields).
/// A file-defined agent the catalog does not define still appears through the
/// `.opencode/agents` file fallback once the catalog stops defining it.
///
/// UPDATED CONTRACT (ticket d1089349, increment 4): this test previously pinned
/// the old file-first listing contract (the row's fields came from
/// `.opencode/agents/project-reviewer.md` even though the catalog defined the
/// same id). Per AGENTS.md §7 the test is updated together with the behaviour
/// it guards: catalog first unconditionally, file scan only as a fallback.
#[tokio::test]
async fn file_project_agent_appears_in_list_and_dedupes_opencode_list() {
    let s = setup().await;

    // The same id is defined BOTH by a file and by the setup catalog, with
    // deliberately different fields so the assertions can tell which source
    // won. The setup catalog's project-reviewer is
    // {name: "Project Reviewer", description: "Project-local reviewer",
    //  mode: "subagent", model: "opencode-go/muse-ember-1.1-free#high"}.
    let agents_dir = s.dir.join(".opencode").join("agents");
    std::fs::create_dir_all(&agents_dir).expect("agents dir");
    std::fs::write(
        agents_dir.join("project-reviewer.md"),
        "---\ndescription: File-defined reviewer\nmode: primary\nmodel: anthropic/claude-sonnet-5\n---\n\nReview project code from the file.\n",
    )
    .expect("agent file");
    // A second file agent the catalog never defines.
    std::fs::write(
        agents_dir.join("file-only.md"),
        "---\ndescription: File only\nmode: subagent\n---\n\nFile only.\n",
    )
    .expect("agent file");

    let body = get_agents_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    let agents = body["agents"].as_array().expect("agents array");
    let project_rows: Vec<Value> = agents
        .iter()
        .filter(|a| a["slug"] == json!("project-reviewer"))
        .cloned()
        .collect();
    assert_eq!(
        project_rows.len(),
        1,
        "catalog entry + file for the same id must collapse into exactly one row, got: {body}"
    );
    let profile = project_rows[0].clone();
    assert_eq!(
        profile["name"],
        json!("Project Reviewer"),
        "the catalog entry's name must win over the file, profile: {profile}"
    );
    assert_eq!(
        profile["description"],
        json!("Project-local reviewer"),
        "the catalog entry's description must win over the file, profile: {profile}"
    );
    assert_eq!(
        profile["mode"],
        json!("subagent"),
        "the catalog entry's mode must win over the file, profile: {profile}"
    );
    assert_eq!(
        profile["provider_id"],
        json!("opencode-go"),
        "the catalog entry's provider must win over the file, profile: {profile}"
    );
    assert_eq!(
        profile["model_id"],
        json!("muse-ember-1.1-free"),
        "the catalog entry's model must win over the file, profile: {profile}"
    );
    assert_eq!(
        profile["variant"],
        json!("high"),
        "the catalog entry's variant must win over the file, profile: {profile}"
    );
    assert!(
        profile.get("permission_preset").is_none(),
        "profile: {profile}"
    );

    let opencode_agents = body["opencode_agents"]
        .as_array()
        .unwrap_or_else(|| panic!("body.opencode_agents should be an array, got: {body}"));
    assert!(
        !opencode_agents
            .iter()
            .any(|a| entry_id(a).as_deref() == Some("project-reviewer")),
        "the mirrored slug should be de-duplicated out of the opencode list, got: {opencode_agents:?}"
    );
    assert!(
        opencode_agents
            .iter()
            .any(|a| entry_id(a).as_deref() == Some("deep-reviewer")),
        "global agents should remain in the opencode list, got: {opencode_agents:?}"
    );

    // File fallback: once the catalog no longer defines project-reviewer, the
    // `.opencode/agents` scan supplies it (with the file's fields) and the
    // catalog-only-less file-only agent as well.
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.project_agents
            .retain(|(_, entry)| entry["id"] != json!("project-reviewer"));
    }
    let body = get_agents_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    let profile = agent_by_slug(&body, "project-reviewer")
        .unwrap_or_else(|| panic!("project-reviewer should fall back to its file, got: {body}"));
    assert_eq!(
        profile["description"],
        json!("File-defined reviewer"),
        "without a catalog entry the file's description must be used, profile: {profile}"
    );
    assert_eq!(
        profile["mode"],
        json!("primary"),
        "without a catalog entry the file's mode must be used, profile: {profile}"
    );
    assert_eq!(
        profile["provider_id"],
        json!("anthropic"),
        "without a catalog entry the file's provider must be used, profile: {profile}"
    );
    assert_eq!(
        profile["model_id"],
        json!("claude-sonnet-5"),
        "without a catalog entry the file's model must be used, profile: {profile}"
    );
    assert!(
        agent_by_slug(&body, "file-only").is_some(),
        "a file-defined agent the catalog does not define must be listed by the fallback, got: {body}"
    );

    // The former import endpoint is a 410 stub.
    let (status, body) = import_from_opencode(
        s.app.clone(),
        Some(&s.cookie),
        &s.project_id,
        "project-reviewer",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::GONE,
        "import should be 410, got: {body}"
    );
}

/// The LISTING path is catalog-first even when the project directory is
/// visible on disk: GET /agents must sync the directory-scoped catalog's
/// project-local agent. Before ticket d1089349 increment 4 the listing used the
/// file-first precedence, so with a visible `.opencode/agents` directory a
/// catalog-only project agent never reached the board row list.
#[tokio::test]
async fn list_agents_prefers_scoped_catalog_over_visible_agent_files() {
    let root = temp_project_root();
    let dir = project_dir(&root, "delta");
    let s = setup_project_in(root, dir.clone(), "Delta").await;

    // The project directory IS visible, with a file-defined agent...
    let agents_dir = dir.join(".opencode").join("agents");
    std::fs::create_dir_all(&agents_dir).expect("agents dir should be creatable");
    std::fs::write(
        agents_dir.join("file-only.md"),
        "---\ndescription: File only\nmode: subagent\n---\n\nFile only.\n",
    )
    .expect("agent file should be writable");

    // ...and the scoped catalog also returns a project-local agent with no
    // file on disk and no global counterpart.
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.project_agents.push((
            dir.display().to_string(),
            json!({
                "id": "project-only",
                "name": "Project Only",
                "mode": "subagent",
                "description": "Defined only in the scoped catalog",
            }),
        ));
    }

    // Plain listing (not the explicit POST /agents/sync endpoint).
    let listing = get_agents_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    let project_only = agent_by_slug(&listing, "project-only").unwrap_or_else(|| {
        panic!(
            "the scoped catalog's project-local agent must be listed even though the \
             project directory is visible, got: {listing}"
        )
    });
    assert_eq!(
        project_only["name"],
        json!("Project Only"),
        "agent: {project_only}"
    );
    assert_eq!(
        project_only["description"],
        json!("Defined only in the scoped catalog"),
        "agent: {project_only}"
    );

    // Mirroring the catalog entry into a board row also de-duplicates it out
    // of the import list.
    let opencode_agents = listing["opencode_agents"]
        .as_array()
        .unwrap_or_else(|| panic!("body.opencode_agents should be an array, got: {listing}"));
    assert!(
        !opencode_agents
            .iter()
            .any(|a| entry_id(a).as_deref() == Some("project-only")),
        "the mirrored catalog slug should be de-duplicated out of the opencode list, \
         got: {opencode_agents:?}"
    );
}

/// Project-local agents belong to one project only: a second project sees the
/// host-global catalog but not the first project's file-defined agents.
#[tokio::test]
async fn project_agents_scoped_to_their_project() {
    let s = setup().await;
    let second_id = create_project_ok(s.app.clone(), &s.cookie, &s.root, "beta", "Beta").await;

    let body = get_agents_ok(s.app.clone(), &s.cookie, &second_id).await;
    let opencode_agents = body["opencode_agents"]
        .as_array()
        .unwrap_or_else(|| panic!("body.opencode_agents should be an array, got: {body}"));
    assert!(
        !opencode_agents
            .iter()
            .any(|a| entry_id(a).as_deref() == Some("project-reviewer")),
        "another project must not see alpha's project agent, got: {opencode_agents:?}"
    );
    assert!(
        opencode_agents
            .iter()
            .any(|a| entry_id(a).as_deref() == Some("deep-reviewer")),
        "global agents should still be visible in the second project, got: {opencode_agents:?}"
    );
}

/// `.opencode/agents` sync uses OpenCode's agent API as the source of truth
/// instead of scanning project files in the container. The board project
/// directory does not exist on disk at all (there is no `.opencode` tree to
/// scan), yet a directory-scoped upstream agent must still land in the
/// read-model, and must be kept (same DB id) as `orphaned` once it disappears
/// from the upstream catalog.
#[tokio::test]
async fn sync_uses_opencode_agent_api_when_project_dir_missing() {
    let root = temp_project_root();
    // Intentionally NOT created on disk: no `.opencode/agents` directory.
    let ghost_dir = root.join("ghost-project");
    assert!(
        !ghost_dir.exists(),
        "test premise: project directory must not exist on disk, got: {}",
        ghost_dir.display()
    );

    let worktree_dir = root.join("worktree-task-y").display().to_string();
    let (fake_url, fake) = spawn_fake_opencode(&root, &worktree_dir).await;
    {
        let mut st = fake.lock().expect("fake state lock");
        st.project_agents.push((
            ghost_dir.display().to_string(),
            json!({
                "id": "project-only",
                "name": "Project Only",
                "mode": "subagent",
                "description": "Defined only in OpenCode's catalog",
                "model": {
                    "id": "muse-ember-1.1-free",
                    "providerID": "opencode-go",
                    "variant": "high"
                }
            }),
        ));
    }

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
        &json!({ "name": "Ghost", "directory": ghost_dir.display().to_string() }),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create project with a not-on-disk directory should succeed, got: {project}"
    );
    let project_id = project["id"]
        .as_str()
        .unwrap_or_else(|| panic!("project should have a string id, got: {project}"))
        .to_owned();

    // --- first sync: the upstream catalog is the only source of the agent ---
    let (status, _h, sync_body) = request_json(
        app.clone(),
        "POST",
        &format!("/api/projects/{project_id}/agents/sync"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "POST /agents/sync should return 200, got status={status} body={sync_body}"
    );
    assert!(
        sync_body["created"].as_i64().unwrap_or(0) >= 1,
        "sync must create the project-local agent from the OpenCode catalog even though \
         the project directory has no files, got: {sync_body}"
    );
    let agent_files = sync_body["agent_files"]
        .as_array()
        .unwrap_or_else(|| panic!("agent_files should be an array, got: {sync_body}"));
    assert!(
        agent_files
            .iter()
            .any(|f| f["slug"] == json!("project-only") && f["status"] == json!("synced")),
        "project-only should be reported synced from the catalog, got: {sync_body}"
    );
    assert!(
        !agent_files
            .iter()
            .any(|f| f["slug"] == json!("project-only") && f["status"] == json!("error")),
        "project-only should not be an error entry, got: {sync_body}"
    );

    // Evidence for HOW the catalog was read: one directory-scoped and one
    // unscoped `GET /api/agent` call (project-local = scoped minus unscoped).
    let calls = fake.lock().expect("fake state lock").calls.clone();
    let scoped = format!("GET /api/agent dir={}", ghost_dir.display());
    assert!(
        calls.iter().any(|call| call == &scoped),
        "sync should fetch the agent catalog scoped to the project directory ({scoped:?}), \
         got calls: {calls:?}"
    );
    assert!(
        calls.iter().any(|call| call == "GET /api/agent dir="),
        "sync should also fetch the unscoped agent catalog to tell project-local agents \
         apart from builtins/globals, got calls: {calls:?}"
    );

    let (status, _h, listed) = get_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents"),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "list agents after sync should succeed, got: {listed}"
    );
    let agents = listed["agents"].as_array().expect("agents array");
    let profile = agents
        .iter()
        .find(|a| a["slug"] == json!("project-only"))
        .unwrap_or_else(|| {
            panic!("project-only should be in the agents list after sync, got: {listed}")
        })
        .clone();
    assert_eq!(profile["name"], json!("Project Only"), "profile: {profile}");
    assert_eq!(
        profile["description"],
        json!("Defined only in OpenCode's catalog"),
        "profile: {profile}"
    );
    assert_eq!(profile["mode"], json!("subagent"), "profile: {profile}");
    assert_eq!(
        profile["provider_id"],
        json!("opencode-go"),
        "profile: {profile}"
    );
    assert_eq!(
        profile["model_id"],
        json!("muse-ember-1.1-free"),
        "profile: {profile}"
    );
    assert_eq!(profile["variant"], json!("high"), "profile: {profile}");
    let first_id = agent_id_of(&profile);

    // --- second sync: the agent vanished upstream -> kept, reported orphaned ---
    {
        let mut st = fake.lock().expect("fake state lock");
        st.project_agents
            .retain(|(_, entry)| entry["id"] != json!("project-only"));
    }
    let (status, _h, sync_body) = request_json(
        app.clone(),
        "POST",
        &format!("/api/projects/{project_id}/agents/sync"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "second sync should return 200, got status={status} body={sync_body}"
    );
    let orphaned = sync_body["orphaned"]
        .as_array()
        .unwrap_or_else(|| panic!("orphaned should be an array, got: {sync_body}"));
    assert!(
        orphaned.iter().any(|slug| slug == &json!("project-only")),
        "project-only should be reported orphaned after vanishing upstream, got: {sync_body}"
    );

    let (status, _h, listed) = get_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents"),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "list agents should succeed, got: {listed}"
    );
    let agents = listed["agents"].as_array().expect("agents array");
    let kept = agents
        .iter()
        .find(|a| a["slug"] == json!("project-only"))
        .unwrap_or_else(|| panic!("orphaned agent row must be kept, not deleted, got: {listed}"));
    assert_eq!(
        agent_id_of(kept),
        first_id,
        "the kept orphan must keep its DB id, got: {kept}"
    );
}

// ---------------------------------------------------------------------------
// 2. import_global_agent_profile_fields (+409 duplicate, 404 unknown, 401 unauth)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn global_agents_are_listed_but_not_importable() {
    let s = setup().await;

    let body = get_agents_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    let opencode_agents = body["opencode_agents"]
        .as_array()
        .expect("opencode_agents array");
    let deep = opencode_agents
        .iter()
        .find(|a| entry_id(a).as_deref() == Some("deep-reviewer"))
        .unwrap_or_else(|| panic!("global deep-reviewer should be listed, got: {body}"))
        .clone();
    assert_eq!(deep["name"], json!("Deep Reviewer"), "entry: {deep}");
    assert_eq!(
        deep["model"]["providerID"],
        json!("anthropic"),
        "entry: {deep}"
    );
    assert_eq!(
        deep["model"]["id"],
        json!("claude-sonnet-5"),
        "entry: {deep}"
    );

    // No DB profile is created for a global agent until it is assigned
    // to a card (assignment materialises the read-model cache row).
    assert!(
        !body["agents"]
            .as_array()
            .expect("agents array")
            .iter()
            .any(|a| a["slug"] == json!("deep-reviewer")),
        "global agent should not be in board agents before assignment, got: {body}"
    );

    for slug in ["deep-reviewer", "nope"] {
        let (status, import_body) =
            import_from_opencode(s.app.clone(), Some(&s.cookie), &s.project_id, slug).await;
        assert_eq!(
            status,
            StatusCode::GONE,
            "import of {slug} should be a 410 stub, got status {status} body: {import_body}"
        );
    }
    let (status, _body) =
        import_from_opencode(s.app.clone(), None, &s.project_id, "deep-reviewer").await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unauthenticated import should be 401"
    );

    assert!(
        !s.dir
            .join(".opencode")
            .join("agents")
            .join("deep-reviewer.md")
            .exists(),
        "board must never copy a global agent into the project"
    );
}

// ---------------------------------------------------------------------------
// 3. import_string_model_form
// ---------------------------------------------------------------------------

#[tokio::test]
async fn global_agent_string_model_form_stays_listed_verbatim() {
    let s = setup().await;

    let body = get_agents_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    let opencode_agents = body["opencode_agents"]
        .as_array()
        .expect("opencode_agents array");
    let fast = opencode_agents
        .iter()
        .find(|a| entry_id(a).as_deref() == Some("fast-explore"))
        .unwrap_or_else(|| panic!("fast-explore should be listed, got: {body}"))
        .clone();
    assert_eq!(
        fast["model"],
        json!("opencode-go/deepseek-v4.1-flash"),
        "entry: {fast}"
    );
    assert_eq!(fast["mode"], json!("subagent"), "entry: {fast}");
}

// ---------------------------------------------------------------------------
// 4. imported_agent_dispatches_with_model
// ---------------------------------------------------------------------------

#[tokio::test]
async fn global_agent_assigned_by_slug_dispatches_with_model() {
    let s = setup().await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Global reviewer work",
        "Dispatch to the global deep-reviewer",
    )
    .await;

    // Assigning by slug to an OpenCode global agent materialises only
    // the board's read-model cache row; no agent file is written.
    let (status, _h, body) = patch_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "pinned_agent_slug": "deep-reviewer" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "pinning card to a global agent slug should succeed, got: {body}"
    );
    assert!(
        !s.dir
            .join(".opencode")
            .join("agents")
            .join("deep-reviewer.md")
            .exists(),
        "global agents must not be copied verbatim into the project"
    );

    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(body["dispatched"], json!(1), "tick body: {body}");
    assert_eq!(body["failed"], json!(0), "tick body: {body}");

    let agent_body = last_agent_body(&s.fake);
    assert_eq!(
        agent_body,
        json!({ "agent": "deep-reviewer" }),
        "agent call should switch to the global slug, got: {agent_body}"
    );

    let model_body = last_model_body(&s.fake);
    assert_eq!(
        model_body,
        json!({
            "model": {
                "id": "claude-sonnet-5",
                "providerID": "anthropic",
                "variant": "high",
            }
        }),
        "model call should carry the global agent's provider/model/variant, got: {model_body}"
    );

    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert_eq!(
        card["agent_provider_id"],
        json!("anthropic"),
        "card: {card}"
    );
    assert_eq!(
        card["agent_model_id"],
        json!("claude-sonnet-5"),
        "card: {card}"
    );
    assert_eq!(card["agent_variant"], json!("high"), "card: {card}");
}

// ---------------------------------------------------------------------------
// 5. import_available_in_second_project
// ---------------------------------------------------------------------------

#[tokio::test]
async fn global_agent_assignable_in_both_projects() {
    let s = setup().await;

    // Assigning the same global slug in two projects each materialises
    // that project's own read-model row (profiles are per-project).
    for project_id in [
        s.project_id.clone(),
        create_project_ok(s.app.clone(), &s.cookie, &s.root, "beta", "Beta").await,
    ] {
        let card = create_card_ok(
            s.app.clone(),
            &s.cookie,
            &project_id,
            "Needs deep review",
            "Assign the global deep-reviewer",
        )
        .await;
        let card_id = card["id"].as_str().expect("card id").to_owned();
        let (status, _h, body) = patch_json(
            s.app.clone(),
            &format!("/api/cards/{card_id}"),
            &json!({ "pinned_agent_slug": "deep-reviewer" }),
            Some(&s.cookie),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "assign global slug in {project_id}: {body}"
        );
        let listing = get_agents_ok(s.app.clone(), &s.cookie, &project_id).await;
        let agent = listing["agents"]
            .as_array()
            .expect("agents array")
            .iter()
            .find(|a| a["slug"] == json!("deep-reviewer"))
            .cloned();
        let agent = agent
            .unwrap_or_else(|| panic!("deep-reviewer read-model row in {project_id}: {listing}"));
        assert_eq!(agent["provider_id"], json!("anthropic"), "agent: {agent}");
        assert_eq!(
            agent["model_id"],
            json!("claude-sonnet-5"),
            "agent: {agent}"
        );
    }
}

// ---------------------------------------------------------------------------
// 6. chat_assign_global_slug_materializes
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_assign_global_slug_materializes() {
    let s = setup().await;

    // Fresh second project: no import has happened there.
    let project2_id = create_project_ok(s.app.clone(), &s.cookie, &s.root, "beta", "Beta").await;
    let listing = get_agents_ok(s.app.clone(), &s.cookie, &project2_id).await;
    let agents_before = listing["agents"]
        .as_array()
        .unwrap_or_else(|| panic!("body.agents should be an array, got: {listing}"));
    assert!(
        !agents_before
            .iter()
            .any(|a| a["slug"] == json!("deep-reviewer")),
        "fresh project2 should not yet have a deep-reviewer profile, got: {listing}"
    );

    // Card sitting in backlog.
    let card = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &project2_id,
        "Needs deep review",
        "Assign the global deep-reviewer via chat",
    )
    .await;
    let card_id = card["id"]
        .as_str()
        .unwrap_or_else(|| panic!("card should have a string id, got: {card}"))
        .to_owned();

    let reply = reply_with_actions(
        "Assigning the global reviewer.",
        json!([
            { "op": "assign_agent", "card_id": card_id, "agent_slug": "deep-reviewer" },
        ]),
    );
    queue_replies(&s.fake, vec![reply]);

    let (status, body) =
        post_chat(&s, &project2_id, "Assign deep-reviewer to the review card").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should succeed, got status {status} body: {body}"
    );
    let applied = actions_applied(&body);
    assert_eq!(
        applied.len(),
        1,
        "actions_applied: {applied:?}, body: {body}"
    );
    assert_eq!(applied[0]["op"], json!("assign_agent"), "body: {body}");
    assert_eq!(
        applied[0]["status"],
        json!("ok"),
        "assign_agent of a global slug should apply ok (materialize + pin), body: {body}"
    );

    let fetched = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    let pinned = fetched["pinned_agent_id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| panic!("card should be pinned after chat assign, got: {fetched}"))
        .to_owned();

    // The materialized profile now exists in project2's DB agents.
    let listing = get_agents_ok(s.app.clone(), &s.cookie, &project2_id).await;
    let agents = listing["agents"]
        .as_array()
        .unwrap_or_else(|| panic!("body.agents should be an array, got: {listing}"));
    let imported = agents
        .iter()
        .find(|a| a["slug"] == json!("deep-reviewer"))
        .unwrap_or_else(|| panic!("agents list should now contain deep-reviewer, got: {listing}"));
    assert_eq!(
        imported["id"],
        json!(pinned),
        "card pinned_agent_id should be the materialized profile id, got card: {fetched}, agent: {imported}"
    );
    assert_eq!(
        imported["provider_id"],
        json!("anthropic"),
        "materialized profile provider, got: {imported}"
    );
}

// ---------------------------------------------------------------------------
// 7. opencode_down_still_lists_db_agents
// ---------------------------------------------------------------------------

#[tokio::test]
async fn opencode_down_still_lists_db_agents() {
    let s = setup().await;

    // A real host returns file-defined agents in the directory-scoped catalog,
    // and the listing is catalog-first: register fast-coder there so its row is
    // materialized from the catalog (the `.opencode/agents` scan is only a
    // fallback when the catalog is unavailable or lists nothing project-local).
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.project_agents.push((
            s.dir.display().to_string(),
            json!({
                "id": "fast-coder",
                "name": "Fast Coder",
                "mode": "primary",
                "description": "Fast coder",
                "model": {
                    "id": "deepseek-v4.1-flash",
                    "providerID": "opencode-go",
                    "variant": "high"
                }
            }),
        ));
    }

    // A DB profile exists (created locally, no upstream needed).
    let _created = create_agent_ok(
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

    // Second app: same DB, unreachable OpenCode upstream.
    let mut config2 = Config::for_test(&s.db_url);
    config2.opencode_url = "http://127.0.0.1:1".to_owned();
    config2.opencode_password = Some("testpw".to_owned());
    let app2 = build_app(config2)
        .await
        .expect("second build_app should succeed");
    let cookie2 = login_cookie(app2.clone()).await;

    let body = get_agents_ok(app2, &cookie2, &s.project_id).await;
    let agents = body["agents"]
        .as_array()
        .unwrap_or_else(|| panic!("body.agents should be present as an array, got: {body}"));
    assert!(
        agents
            .iter()
            .any(|a| entry_id(a).as_deref() == Some("fast-coder")
                || a["slug"] == json!("fast-coder")),
        "DB agents should still be listed while upstream is down, got: {body}"
    );
    let builtins = body["builtins"]
        .as_array()
        .unwrap_or_else(|| panic!("body.builtins should be present as an array, got: {body}"));
    assert!(
        !builtins.is_empty(),
        "body.builtins should be present (non-empty) while upstream is down, got: {body}"
    );
    let opencode_agents = body["opencode_agents"].as_array().unwrap_or_else(|| {
        panic!("body.opencode_agents should be an array (empty when upstream down), got: {body}")
    });
    assert!(
        opencode_agents.is_empty(),
        "opencode_agents should be empty when upstream is down, got: {opencode_agents:?}"
    );
}

// ---------------------------------------------------------------------------
// 8. frontend_hooks
// ---------------------------------------------------------------------------

#[tokio::test]
async fn frontend_hooks() {
    let s = setup().await;

    let (status, _h, text) = request_raw(s.app, "GET", "/app.js", Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET /app.js should be 200, got body: {text}"
    );
    for needle in ["Global agents", "agent-file-path"] {
        assert!(
            text.contains(needle),
            "app.js should contain {needle:?}, got (truncated): {}",
            &text[..text.len().min(2000)]
        );
    }
    assert!(
        !text.contains("/from-opencode"),
        "app.js must not offer board-side agent import"
    );
}

// ---------------------------------------------------------------------------
// 9. catalog-first sync: visible directory, id-collision overrides,
//    unavailable vs empty catalog
// ---------------------------------------------------------------------------

/// A: the directory-scoped OpenCode catalog wins even when the project
/// directory is visible on disk. The `.opencode/agents` file scan is only a
/// fallback for when the catalog is unavailable or lists no project-local
/// agents, so a catalog-only project agent must be synced while the
/// file-defined agent is not.
#[tokio::test]
async fn sync_prefers_scoped_catalog_over_visible_agent_files() {
    let s = setup().await;

    // The project directory IS visible, with a file-defined agent...
    let agents_dir = s.dir.join(".opencode").join("agents");
    std::fs::create_dir_all(&agents_dir).expect("agents dir should be creatable");
    std::fs::write(
        agents_dir.join("file-only.md"),
        "---\ndescription: File only\nmode: subagent\n---\n\nFile only.\n",
    )
    .expect("agent file should be writable");

    // ...but the scoped catalog also returns a project-local agent that has no
    // file on disk and no global counterpart.
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.project_agents.push((
            s.dir.display().to_string(),
            json!({
                "id": "project-only",
                "name": "Project Only",
                "mode": "subagent",
                "description": "Defined only in the scoped catalog",
            }),
        ));
    }

    let (status, sync_body) = sync_agents(s.app.clone(), &s.cookie, &s.project_id).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "sync should succeed, got: {sync_body}"
    );
    let agent_files = sync_body["agent_files"]
        .as_array()
        .unwrap_or_else(|| panic!("agent_files should be an array, got: {sync_body}"));
    assert!(
        agent_files
            .iter()
            .any(|f| f["slug"] == json!("project-only") && f["status"] == json!("synced")),
        "the catalog project-local agent must be synced even though the project \
         directory is visible, got: {sync_body}"
    );

    let listing = get_agents_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    let project_only = agent_by_slug(&listing, "project-only").unwrap_or_else(|| {
        panic!("project-only should be a board agent after sync, got: {listing}")
    });
    assert_eq!(
        project_only["description"],
        json!("Defined only in the scoped catalog"),
        "agent: {project_only}"
    );

    // Catalog wins: the file scan is only a fallback, so the file-defined
    // agent is never synced when the catalog yields project-local agents.
    assert!(
        agent_by_slug(&listing, "file-only").is_none(),
        "the file scan must not run when the catalog yields project-local agents, got: {listing}"
    );
}

/// B: a scoped entry whose id also exists globally but whose metadata
/// DIFFERS is a project override and counts as project-local; an identical
/// same-id entry stays global.
#[tokio::test]
async fn sync_treats_scoped_id_collision_with_different_metadata_as_project_override() {
    let root = temp_project_root();
    // Not on disk: the catalog is the only sync source under the current
    // implementation, isolating the id-collision rule from behaviour A.
    let dir = root.join("ghost-override");
    let s = setup_project_in(root, dir.clone(), "Override").await;

    {
        let mut st = s.fake.lock().expect("fake state lock");
        // Same id as the global `build`, different metadata -> override.
        st.project_agents.push((
            dir.display().to_string(),
            json!({
                "id": "build",
                "name": "Project Build",
                "mode": "primary",
                "description": "Project-custom build",
                "system": "You are the project build agent.",
                "model": { "id": "muse-ember-1.1-free", "providerID": "opencode-go" }
            }),
        ));
        // Same id AND identical metadata as the global `deep-reviewer` ->
        // still global, never a project row.
        st.project_agents.push((
            dir.display().to_string(),
            json!({
                "id": "deep-reviewer",
                "name": "Deep Reviewer",
                "mode": "all",
                "description": "Thorough reviewer",
                "model": { "id": "claude-sonnet-5",
                           "providerID": "anthropic", "variant": "high" },
                "system": "Review deeply.",
                "color": "#3366ff"
            }),
        ));
    }

    let (status, sync_body) = sync_agents(s.app.clone(), &s.cookie, &s.project_id).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "sync should succeed, got: {sync_body}"
    );

    let listing = get_agents_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    let build = agent_by_slug(&listing, "build").unwrap_or_else(|| {
        panic!("the scoped `build` override should be synced as a project agent, got: {listing}")
    });
    assert_eq!(
        build["name"],
        json!("Project Build"),
        "scoped override name, got: {build}"
    );
    assert_eq!(
        build["description"],
        json!("Project-custom build"),
        "scoped override description, got: {build}"
    );
    assert_eq!(
        build["system"],
        json!("You are the project build agent."),
        "scoped override system, got: {build}"
    );
    assert_eq!(
        build["model_id"],
        json!("muse-ember-1.1-free"),
        "scoped override model, got: {build}"
    );
    assert!(
        agent_by_slug(&listing, "deep-reviewer").is_none(),
        "an identical same-id scoped entry must remain global, got: {listing}"
    );
}

/// C: a scoped listing that succeeds while the UNSCOPED listing fails is an
/// UNAVAILABLE catalog, not an empty global baseline. It must never drive the
/// project-local set / orphan computation (which would mark every scoped
/// builtin project-local) and existing file-backed rows stay untouched.
#[tokio::test]
async fn sync_does_not_orphan_file_agents_when_unscoped_catalog_unavailable() {
    let root = temp_project_root();
    let dir = project_dir(&root, "gamma");
    let s = setup_project_in(root.clone(), dir.clone(), "Gamma").await;

    let agents_dir = dir.join(".opencode").join("agents");
    std::fs::create_dir_all(&agents_dir).expect("agents dir should be creatable");
    std::fs::write(
        agents_dir.join("file-only.md"),
        "---\ndescription: File only\nmode: subagent\n---\n\nFile only.\n",
    )
    .expect("agent file should be writable");

    // First sync: no fake project-local agents, so the file scan creates the
    // file-backed row.
    let (status, sync_body) = sync_agents(s.app.clone(), &s.cookie, &s.project_id).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "first sync should succeed, got: {sync_body}"
    );
    let listing = get_agents_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    let before = agent_by_slug(&listing, "file-only")
        .unwrap_or_else(|| panic!("file-only should sync from its file, got: {listing}"));

    // Make the project directory invisible to the board (a container path
    // mismatch) so the catalog path is consulted...
    let stash = root.join("gamma-stashed");
    std::fs::rename(&dir, &stash).expect("project dir should be movable");
    // ...and make only the UNSCOPED catalog call fail: the scoped listing
    // still succeeds, but without a global baseline it must be treated as
    // UNAVAILABLE, never as "everything scoped is project-local".
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.fail_unscoped_agent = true;
    }

    let (status, sync_body) = sync_agents(s.app.clone(), &s.cookie, &s.project_id).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "sync must stay 200 when the unscoped catalog call fails, got: {sync_body}"
    );
    let orphaned = sync_body["orphaned"]
        .as_array()
        .unwrap_or_else(|| panic!("orphaned should be an array, got: {sync_body}"));
    assert!(
        !orphaned.iter().any(|slug| slug == &json!("file-only")),
        "an unavailable catalog must never orphan existing file-backed rows, got: {sync_body}"
    );

    // Restore the directory: the row is still there, keeps its id, and is not
    // surfaced as orphaned.
    std::fs::rename(&stash, &dir).expect("project dir should be restorable");
    let listing = get_agents_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    let after = agent_by_slug(&listing, "file-only")
        .unwrap_or_else(|| panic!("the file-only row must be kept, got: {listing}"));
    assert_eq!(
        agent_id_of(&after),
        agent_id_of(&before),
        "the kept row must keep its DB id, got: {after}"
    );
    assert_eq!(
        after["orphaned"],
        json!(false),
        "file-only should not be orphaned, got: {after}"
    );
}

// ---------------------------------------------------------------------------
// 17. Catalog-first read-model sync still reads board-local max_concurrent
//     from the agent file (the catalog exposes no max_concurrent field).
// ---------------------------------------------------------------------------

#[tokio::test]
async fn catalog_mirror_reads_board_local_max_concurrent_from_agent_files() {
    let s = setup().await;

    let agents_dir = s.dir.join(".opencode").join("agents");
    std::fs::create_dir_all(&agents_dir).expect("agents dir should be creatable");
    std::fs::write(
        agents_dir.join("project-unlimited.md"),
        "---\ndescription: File description\nmode: primary\nmax_concurrent: unlimited\n---\n\nUnlimited body.\n",
    )
    .expect("unlimited agent file");
    std::fs::write(
        agents_dir.join("project-capped.md"),
        "---\ndescription: Capped file description\nmode: primary\nmax_concurrent: 5\n---\n\nCapped body.\n",
    )
    .expect("capped agent file");

    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.project_agents.push((
            s.dir.display().to_string(),
            json!({
                "id": "project-unlimited",
                "name": "Project Unlimited",
                "mode": "primary",
                "description": "Catalog description",
            }),
        ));
        st.project_agents.push((
            s.dir.display().to_string(),
            json!({
                "id": "project-capped",
                "name": "Project Capped",
                "mode": "primary",
                "description": "Catalog capped description",
            }),
        ));
    }

    let body = get_agents_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    let unlimited = agent_by_slug(&body, "project-unlimited")
        .unwrap_or_else(|| panic!("project-unlimited should be listed, got: {body}"));
    assert_eq!(
        unlimited["description"],
        json!("Catalog description"),
        "the catalog entry still wins for identity fields, got: {unlimited}"
    );
    assert_eq!(
        unlimited["max_concurrent"],
        json!(0),
        "max_concurrent: unlimited in the file must canonicalise to 0 even on the catalog-first path, got: {unlimited}"
    );
    assert_eq!(
        unlimited["max_concurrent_unlimited"],
        json!(true),
        "max_concurrent_unlimited should be true, got: {unlimited}"
    );

    let capped = agent_by_slug(&body, "project-capped")
        .unwrap_or_else(|| panic!("project-capped should be listed, got: {body}"));
    assert_eq!(
        capped["description"],
        json!("Catalog capped description"),
        "catalog description wins, got: {capped}"
    );
    assert_eq!(
        capped["max_concurrent"],
        json!(5),
        "a positive file cap must propagate on the catalog-first path, got: {capped}"
    );
    assert_eq!(
        capped["max_concurrent_unlimited"],
        json!(false),
        "a positive file cap is not unlimited, got: {capped}"
    );

    // project-reviewer has a catalog entry but no file on disk: it keeps the
    // default cap of 3 rather than being dropped.
    let catalog_only = agent_by_slug(&body, "project-reviewer")
        .unwrap_or_else(|| panic!("project-reviewer should be listed, got: {body}"));
    assert_eq!(
        catalog_only["max_concurrent"],
        json!(3),
        "a catalog-only agent with no file keeps the default cap 3, got: {catalog_only}"
    );

    // Editing the file to a finite value updates the mirrored row, and an
    // invalid value is rejected instead of silently applied.
    std::fs::write(
        agents_dir.join("project-unlimited.md"),
        "---\ndescription: File description\nmode: primary\nmax_concurrent: 2\n---\n\nUnlimited body.\n",
    )
    .expect("finite agent file");
    let body = get_agents_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    let updated = agent_by_slug(&body, "project-unlimited")
        .unwrap_or_else(|| panic!("project-unlimited should still be listed, got: {body}"));
    assert_eq!(
        updated["max_concurrent"],
        json!(2),
        "file edit from unlimited to finite must update the catalog-mirrored row, got: {updated}"
    );

    std::fs::write(
        agents_dir.join("project-unlimited.md"),
        "---\ndescription: File description\nmode: primary\nmax_concurrent: -2\n---\n\nUnlimited body.\n",
    )
    .expect("invalid agent file");
    let body = get_agents_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    let agent_files = body["agent_files"]
        .as_array()
        .unwrap_or_else(|| panic!("agent_files should be an array, got: {body}"));
    let entry = agent_files
        .iter()
        .find(|e| e["slug"] == json!("project-unlimited"))
        .unwrap_or_else(|| panic!("project-unlimited should be reported, got: {body}"));
    assert_eq!(
        entry["status"], "error",
        "invalid max_concurrent in a catalog-mirrored file must be reported as an error, got: {body}"
    );
    assert!(
        entry["error"]
            .as_str()
            .unwrap_or_default()
            .contains("max_concurrent"),
        "error should name max_concurrent, got: {body}"
    );
}
