//! Session management: coordinator session rename/archive/search and
//! session-info views (generic + per-card).
//!
//! Contract under test:
//! - Coordinator session objects in
//!   `GET /api/projects/{id}/coordinator-chat/sessions` keep all existing
//!   fields (`id`, `session_id`, `title`, `label`, `is_active`,
//!   `message_count`, `preview`, `created_at`, `updated_at`) and ADD
//!   `archived` (bool) + `archived_at` (string|null). Default list omits
//!   archived sessions; `?include_archived=1` includes them.
//!   `?q=<term>` filters case-insensitively by title/label/preview.
//! - `PATCH .../coordinator-chat/sessions/{local}` renames locally
//!   (trimmed non-empty; blank -> 400), returns 200 with
//!   `status:"renamed"`, `coordinator_session_id`, `title`,
//!   `upstream_synced` (bool) and `session`. With an upstream id the board
//!   calls legacy `PATCH /session/{upstream}` `{"title": ...}`; on
//!   upstream 404/405 the local rename still succeeds with
//!   `upstream_synced:false` + an explanatory note. Unknown/cross-project
//!   -> 404, unauth -> 401.
//! - `DELETE .../coordinator-chat/sessions/{local}` archives
//!   (soft-deletes): hidden from the default list, `activate` -> 409,
//!   visible with `?include_archived=1`. Response 200 includes
//!   `status:"archived"`, `coordinator_session_id`, `archived:true`,
//!   `upstream_synced`, `active_coordinator_session_id`. With an upstream
//!   id the board attempts legacy `PATCH /session/{upstream}` with
//!   `{"time":{"archived":<epoch millis>}}`; upstream 404/405 still
//!   archives locally with `upstream_synced:false`. Archiving the active
//!   session activates another non-archived session, else creates a
//!   fresh empty active one. Unknown/cross-project -> 404, unauth -> 401.
//!   Starting a new session must not delete upstream sessions.
//! - `GET /api/sessions/{sessionID}/info` proxies upstream V2
//!   `GET /api/session/{sessionID}` and returns normalized JSON (`id`,
//!   `title`, `agent`, `model`, `provider_id`, `model_id`, `variant`,
//!   `cost`, `tokens`, raw `time`, RFC3339 `created_at`/`updated_at`/
//!   `archived_at` converted from millisecond `time.*`, `archived` bool).
//!   Upstream 404/405 -> 501 explaining session info is unsupported
//!   upstream (never fake data). Unauth -> 401.
//! - `GET /api/cards/{id}/session-info` does the same using the card's
//!   `session_id` (or `?session_id=` override); no session -> 400,
//!   unknown card -> 404, unauth -> 401.

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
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
        "opencode-board-session-management-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-session-management-root-{}",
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

#[derive(Default)]
struct FakeState {
    replies: VecDeque<String>,
    messages_by_session: HashMap<String, Vec<(String, String)>>,
    session_counter: usize,
    active: HashSet<String>,
    calls: Vec<String>,
    /// (upstream session id, raw body) for legacy `PATCH /session/{id}`.
    legacy_patch_calls: Vec<(String, String)>,
    /// Session ids requested via V2 `GET /api/session/{id}`.
    session_get_calls: Vec<String>,
    /// Upstream ids seen on DELETE (must stay empty in these flows).
    deleted_sessions: Vec<String>,
    legacy_patch_unsupported: bool,
    session_get_unsupported: bool,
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
            Json(json!({"error": "unauthorized"})),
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
    Ok(Json(
        json!({ "directory": worktree_dir, "data": { "directory": worktree_dir } }),
    ))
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
        st.active.insert(id.clone());
        st.messages_by_session.insert(id.clone(), Vec::new());
        id
    };
    Ok(Json(json!({ "data": { "id": id, "projectID": "oc-1" } })))
}

async fn fake_ok_path(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!("{} {}", body_text(&body), id));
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
    let text = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|v| v.get("text").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| body_text(&body));
    let mut st = state.lock().expect("fake state lock");
    st.calls
        .push(format!("POST /api/session/{id}/prompt {text}"));
    let reply = st.replies.pop_front();
    let msgs = st.messages_by_session.entry(id).or_default();
    msgs.push(("user".to_owned(), text));
    if let Some(reply) = reply {
        msgs.push(("assistant".to_owned(), reply));
    }
    Ok(Json(json!({ "data": {} })))
}

async fn fake_session_messages(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let data: Vec<Value> = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!("GET /api/session/{id}/message "));
        st.messages_by_session
            .get(&id)
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|(role, text)| json!({"role": role, "content": [{"type": "text", "text": text}]}))
            .collect()
    };
    Ok(Json(json!({ "data": data })))
}

async fn fake_session_active(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mut ids: Vec<String> = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push("GET /api/session/active ".to_owned());
        st.active.iter().cloned().collect()
    };
    ids.sort();
    let data: Vec<Value> = ids.iter().map(|id| json!({ "id": id })).collect();
    Ok(Json(json!({ "data": data })))
}

/// V2 `GET /api/session/{id}` — rich SessionV2Info-shaped payload.
/// `time.created` = 1700000000000 (2023-11-14T22:13:20Z),
/// `time.updated` = 1700000060000 (2023-11-14T22:14:20Z).
async fn fake_session_get(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let unsupported = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!("GET /api/session/{id} "));
        st.session_get_calls.push(id.clone());
        st.session_get_unsupported
    };
    if unsupported {
        return Err((
            StatusCode::METHOD_NOT_ALLOWED,
            Json(json!({ "error": "method not allowed" })),
        ));
    }
    Ok(Json(json!({
        "data": {
            "id": id,
            "title": "Upstream Session Title",
            "agent": "build",
            "model": { "id": "muse-ember-1.1-free", "providerID": "opencode-go", "variant": "high" },
            "cost": 0.0123,
            "tokens": { "input": 100, "output": 50, "total": 150 },
            "time": { "created": 1700000000000_i64, "updated": 1700000060000_i64 }
        }
    })))
}

/// Legacy `PATCH /session/{id}` — records raw body + session id.
async fn fake_legacy_patch(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    let unsupported = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!("PATCH /session/{id} {raw}"));
        st.legacy_patch_calls.push((id.clone(), raw.clone()));
        st.legacy_patch_unsupported
    };
    if unsupported {
        return Err((
            StatusCode::METHOD_NOT_ALLOWED,
            Json(json!({ "error": "method not allowed" })),
        ));
    }
    let parsed: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    let mut session = json!({ "id": id });
    if let Some(title) = parsed.get("title") {
        session["title"] = title.clone();
    }
    if let Some(time) = parsed.get("time") {
        session["time"] = time.clone();
    }
    Ok(Json(session))
}

async fn fake_delete_session(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<StatusCode, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    state
        .lock()
        .expect("fake state lock")
        .deleted_sessions
        .push(id);
    Ok(StatusCode::NO_CONTENT)
}

async fn fake_info(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    state
        .lock()
        .expect("fake state lock")
        .calls
        .push("GET /api/info ".to_owned());
    Ok(Json(json!({ "version": "2.4.5" })))
}

async fn spawn_fake_opencode(worktree_dir: &str) -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        worktree_dir: worktree_dir.to_owned(),
        ..FakeState::default()
    }));
    let app = Router::new()
        .route("/api/worktree", post(fake_worktree))
        .route("/api/session", post(fake_create_session))
        .route("/api/session/active", get(fake_session_active))
        .route("/api/info", get(fake_info))
        .route(
            "/api/session/{id}",
            get(fake_session_get).delete(fake_delete_session),
        )
        .route(
            "/session/{id}",
            patch(fake_legacy_patch).delete(fake_delete_session),
        )
        .route("/api/session/{id}/agent", post(fake_ok_path))
        .route("/api/session/{id}/model", post(fake_ok_path))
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
    fake.lock()
        .expect("fake state lock")
        .replies
        .extend(replies);
}
fn set_legacy_patch_unsupported(fake: &Arc<Mutex<FakeState>>, unsupported: bool) {
    fake.lock()
        .expect("fake state lock")
        .legacy_patch_unsupported = unsupported;
}
fn set_session_get_unsupported(fake: &Arc<Mutex<FakeState>>, unsupported: bool) {
    fake.lock()
        .expect("fake state lock")
        .session_get_unsupported = unsupported;
}
fn legacy_patch_bodies_for(fake: &Arc<Mutex<FakeState>>, upstream_id: &str) -> Vec<Value> {
    fake.lock()
        .expect("fake state lock")
        .legacy_patch_calls
        .iter()
        .filter(|(id, _)| id == upstream_id)
        .map(|(_, raw)| serde_json::from_str(raw).unwrap_or(Value::Null))
        .collect()
}
fn session_get_calls(fake: &Arc<Mutex<FakeState>>) -> Vec<String> {
    fake.lock()
        .expect("fake state lock")
        .session_get_calls
        .clone()
}
fn fake_deleted(fake: &Arc<Mutex<FakeState>>) -> Vec<String> {
    fake.lock()
        .expect("fake state lock")
        .deleted_sessions
        .clone()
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
        Some(p) => Body::from(serde_json::to_string(p).expect("payload should serialize")),
        None => Body::empty(),
    };
    let (status, headers, bytes) =
        send(app, builder.body(body).expect("request should build")).await;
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
async fn delete_json(
    app: Router,
    uri: &str,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "DELETE", uri, cookie, None).await
}

struct Setup {
    app: Router,
    cookie: String,
    root: PathBuf,
    project_id: String,
    fake: Arc<Mutex<FakeState>>,
}

async fn create_project_ok(
    s_cookie: &str,
    app: Router,
    root: &Path,
    dir_name: &str,
    name: &str,
) -> String {
    let dir = project_dir(root, dir_name);
    let (status, _h, project) = post_json(
        app,
        "/api/projects",
        &json!({ "name": name, "directory": dir.display().to_string() }),
        Some(s_cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create project should succeed, got: {project}"
    );
    project["id"]
        .as_str()
        .expect("project id should be a string")
        .to_owned()
}

async fn setup() -> Setup {
    let root = temp_project_root();
    let dir = project_dir(&root, "alpha");
    let worktree_dir = root.join("worktree-task-x");
    std::fs::create_dir_all(&worktree_dir).expect("worktree dir should be creatable");
    let (fake_url, fake) = spawn_fake_opencode(&worktree_dir.display().to_string()).await;
    let mut config = Config::for_test(&temp_database_url());
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    config.project_roots = vec![root.clone()];
    config.coordinator_enabled = false;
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
        .expect("project should have a string id")
        .to_owned();

    Setup {
        app,
        cookie,
        root,
        project_id,
        fake,
    }
}

// ---------------------------------------------------------------------------
// Coordinator-chat helpers
// ---------------------------------------------------------------------------

async fn post_chat_ok(s: &Setup, project_id: &str, message: &str) -> Value {
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/coordinator-chat"),
        &json!({ "message": message }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should succeed, got {status} body: {body}"
    );
    body
}

async fn get_sessions_uri(s: &Setup, uri: &str, cookie: Option<&str>) -> (StatusCode, Value) {
    let (status, _h, body) = get_json(s.app.clone(), uri, cookie).await;
    (status, body)
}

async fn get_sessions_ok(s: &Setup, project_id: &str) -> Value {
    let (status, body) = get_sessions_uri(
        s,
        &format!("/api/projects/{project_id}/coordinator-chat/sessions"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "get sessions should succeed, got {status} body: {body}"
    );
    body
}

async fn new_session_ok(s: &Setup, project_id: &str) -> Value {
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/coordinator-chat/sessions"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert!(
        status == StatusCode::OK || status == StatusCode::CREATED,
        "new session should succeed, got {status} body: {body}"
    );
    body
}

async fn activate(
    s: &Setup,
    project_id: &str,
    local_id: &str,
    cookie: Option<&str>,
) -> (StatusCode, Value) {
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/coordinator-chat/sessions/{local_id}/activate"),
        &json!({}),
        cookie,
    )
    .await;
    (status, body)
}

async fn rename_session(
    s: &Setup,
    project_id: &str,
    local_id: &str,
    title: &str,
    cookie: Option<&str>,
) -> (StatusCode, Value) {
    let (status, _h, body) = patch_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/coordinator-chat/sessions/{local_id}"),
        &json!({ "title": title }),
        cookie,
    )
    .await;
    (status, body)
}

async fn archive_session(
    s: &Setup,
    project_id: &str,
    local_id: &str,
    cookie: Option<&str>,
) -> (StatusCode, Value) {
    let (status, _h, body) = delete_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/coordinator-chat/sessions/{local_id}"),
        cookie,
    )
    .await;
    (status, body)
}

fn str_field(body: &Value, key: &str, what: &str) -> String {
    body[key]
        .as_str()
        .unwrap_or_else(|| panic!("{what} should have a string {key}, got: {body}"))
        .to_owned()
}

fn sessions_of(body: &Value) -> Vec<Value> {
    body["sessions"]
        .as_array()
        .cloned()
        .unwrap_or_else(|| panic!("response should have a sessions array, got: {body}"))
}

fn find_session<'a>(sessions: &'a [Value], local_id: &str) -> &'a Value {
    sessions
        .iter()
        .find(|s| s["id"].as_str() == Some(local_id))
        .unwrap_or_else(|| panic!("sessions should contain local id {local_id}, got: {sessions:?}"))
}

fn error_text(body: &Value) -> String {
    ["error", "message", "upstream_note", "upstream_message"]
        .iter()
        .filter_map(|key| body.get(*key).and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join(" ")
}

fn assert_explains_unsupported(body: &Value, what: &str) {
    let text = error_text(body);
    let lower = text.to_lowercase();
    assert!(
        lower.contains("does not support")
            || lower.contains("unsupported")
            || lower.contains("not synced")
            || lower.contains("could not sync")
            || lower.contains("failed to sync")
            || lower.contains("did not sync")
            || lower.contains("no upstream"),
        "{what} should explain the upstream limitation (unsupported / not synced), got text {text:?} body: {body}"
    );
}

// ---------------------------------------------------------------------------
// Board / card helpers (for card session-info)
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

fn list_id_by_kind(board: &Value, kind: &str) -> String {
    board["lists"]
        .as_array()
        .expect("board.lists should be an array")
        .iter()
        .find(|list| list["kind"].as_str() == Some(kind))
        .unwrap_or_else(|| panic!("board should have a {kind} list, got: {board}"))["id"]
        .as_str()
        .expect("list id should be a string")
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
        &json!({ "project_id": project_id, "title": title, "description": description }),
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
        .expect("card should have a string id")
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

async fn create_agent_ok(app: Router, cookie: &str, project_id: &str) -> Value {
    // Agents are file-defined: write .opencode/agents/fast-coder.md, then
    // list agents (which syncs files into the read-model).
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
    let md = "---\n\
              description: Fast coder\n\
              model: opencode-go/deepseek-v4.1-flash#high\n\
              max_concurrent: 2\n\
              ---\n";
    let agents_dir = Path::new(&directory).join(".opencode").join("agents");
    std::fs::create_dir_all(&agents_dir).expect("agents dir should be creatable");
    std::fs::write(agents_dir.join("fast-coder.md"), md).expect("agent file should be writable");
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
        .find(|a| a["slug"].as_str() == Some("fast-coder"))
        .cloned()
        .unwrap_or_else(|| panic!("file-defined agent fast-coder should be listed, got: {body}"))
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

/// Dispatch one Ready card via a manual tick; returns (card_id, session_id).
async fn dispatch_one(s: &Setup, title: &str, description: &str) -> (String, String) {
    let _agent = create_agent_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    let card_id =
        create_ready_card(s.app.clone(), &s.cookie, &s.project_id, title, description).await;
    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(body["dispatched"], json!(1), "tick body: {body}");
    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    let session_id = card["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("dispatched card should have a session_id, got: {card}"))
        .to_owned();
    (card_id, session_id)
}

/// Assert the normalized session-info shape against the fake's V2 payload
/// (created 1700000000000ms = 2023-11-14T22:13:20Z, updated +60s).
fn assert_normalized_session_info(body: &Value, expected_id: &str) {
    assert_eq!(body["id"], json!(expected_id), "session-info id: {body}");
    assert_eq!(
        body["title"],
        json!("Upstream Session Title"),
        "session-info title: {body}"
    );
    assert_eq!(body["agent"], json!("build"), "session-info agent: {body}");
    let model = &body["model"];
    assert!(
        model.is_object(),
        "session-info model should be an object, got: {body}"
    );
    assert_eq!(
        model["id"],
        json!("muse-ember-1.1-free"),
        "model id: {body}"
    );
    let model_provider = model
        .get("providerID")
        .or_else(|| model.get("provider_id"))
        .cloned();
    assert_eq!(
        model_provider,
        Some(json!("opencode-go")),
        "model provider: {body}"
    );
    assert_eq!(model["variant"], json!("high"), "model variant: {body}");
    assert_eq!(
        body["provider_id"],
        json!("opencode-go"),
        "provider_id: {body}"
    );
    assert_eq!(
        body["model_id"],
        json!("muse-ember-1.1-free"),
        "model_id: {body}"
    );
    assert_eq!(body["variant"], json!("high"), "variant: {body}");
    assert_eq!(body["cost"], json!(0.0123), "cost: {body}");
    assert_eq!(body["tokens"]["input"], json!(100), "tokens.input: {body}");
    assert_eq!(body["tokens"]["output"], json!(50), "tokens.output: {body}");
    assert_eq!(body["tokens"]["total"], json!(150), "tokens.total: {body}");
    assert_eq!(
        body["time"]["created"],
        json!(1700000000000_i64),
        "raw time.created: {body}"
    );
    assert_eq!(
        body["time"]["updated"],
        json!(1700000060000_i64),
        "raw time.updated: {body}"
    );
    let created_at = body["created_at"]
        .as_str()
        .unwrap_or_else(|| panic!("created_at should be an RFC3339 string, got: {body}"));
    assert!(
        created_at.starts_with("2023-11-14T22:13:20"),
        "created_at should convert 1700000000000ms, got: {created_at}"
    );
    let updated_at = body["updated_at"]
        .as_str()
        .unwrap_or_else(|| panic!("updated_at should be an RFC3339 string, got: {body}"));
    assert!(
        updated_at.starts_with("2023-11-14T22:14:20"),
        "updated_at should convert 1700000060000ms, got: {updated_at}"
    );
    assert_eq!(
        body["archived"],
        json!(false),
        "archived should be false: {body}"
    );
    assert!(
        body.get("archived_at").is_some_and(Value::is_null),
        "archived_at should be present and null for a live session: {body}"
    );
}

// ---------------------------------------------------------------------------
// 1. coordinator_session_rename_updates_local_and_upstream
// ---------------------------------------------------------------------------

#[tokio::test]
async fn coordinator_session_rename_updates_local_and_upstream() {
    let s = setup().await;
    let other_project = create_project_ok(&s.cookie, s.app.clone(), &s.root, "beta", "Beta").await;

    queue_replies(&s.fake, vec!["hello reply".to_owned()]);
    let first = post_chat_ok(&s, &s.project_id, "hello coordinator").await;
    let local_id = str_field(&first, "coordinator_session_id", "chat response");
    let upstream_id = str_field(&first, "session_id", "chat response");

    // Rename -> 200, upstream legacy PATCH, local title updated.
    let (status, body) =
        rename_session(&s, &s.project_id, &local_id, "New title", Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "rename should succeed, got {status} body: {body}"
    );
    assert_eq!(body["status"], json!("renamed"), "rename status: {body}");
    assert_eq!(
        body["coordinator_session_id"],
        json!(local_id),
        "rename local id: {body}"
    );
    assert_eq!(body["title"], json!("New title"), "rename title: {body}");
    assert_eq!(
        body["upstream_synced"],
        json!(true),
        "rename should report upstream_synced:true, got: {body}"
    );
    assert_eq!(
        body["session"]["id"],
        json!(local_id),
        "rename session.id: {body}"
    );
    assert_eq!(
        body["session"]["title"],
        json!("New title"),
        "rename session.title: {body}"
    );
    assert_eq!(
        body["session"]["archived"],
        json!(false),
        "session should carry archived:false: {body}"
    );
    assert!(
        body["session"]
            .get("archived_at")
            .is_some_and(Value::is_null),
        "session.archived_at should be present and null: {body}"
    );
    assert!(
        body["session"]["updated_at"]
            .as_str()
            .is_some_and(|v| !v.is_empty()),
        "session.updated_at should be a non-empty string: {body}"
    );

    let patches = legacy_patch_bodies_for(&s.fake, &upstream_id);
    assert!(
        patches.iter().any(|p| p["title"] == json!("New title")),
        "board should call legacy PATCH /session/{upstream_id} with the new title, got patches: {patches:?}"
    );

    // Local list reflects the rename and still carries all prior fields.
    let listed = get_sessions_ok(&s, &s.project_id).await;
    let session = find_session(&sessions_of(&listed), &local_id).clone();
    assert_eq!(
        session["title"],
        json!("New title"),
        "listed title after rename: {session}"
    );
    assert_eq!(
        session["session_id"],
        json!(upstream_id),
        "listed upstream id: {session}"
    );
    assert_eq!(
        session["archived"],
        json!(false),
        "listed archived:false: {session}"
    );
    assert!(
        session.get("archived_at").is_some_and(Value::is_null),
        "listed archived_at should be present and null: {session}"
    );

    // Blank title -> 400.
    let (status, body) = rename_session(&s, &s.project_id, &local_id, "   ", Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "blank rename should be 400, got {status} body: {body}"
    );

    // Unknown session -> 404; unknown project -> 404; cross-project -> 404.
    let (status, body) = rename_session(
        &s,
        &s.project_id,
        &Uuid::new_v4().to_string(),
        "Nope",
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "rename unknown session should be 404, got {status} body: {body}"
    );
    let (status, body) = rename_session(
        &s,
        &Uuid::new_v4().to_string(),
        &local_id,
        "Nope",
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "rename under unknown project should be 404, got {status} body: {body}"
    );
    let (status, body) =
        rename_session(&s, &other_project, &local_id, "Nope", Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "rename another project's session should be 404, got {status} body: {body}"
    );

    // Unauth -> 401.
    let (status, body) = rename_session(&s, &s.project_id, &local_id, "Nope", None).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unauth rename should be 401, got {status} body: {body}"
    );
    let _ = &s.root;
}

// ---------------------------------------------------------------------------
// 2. coordinator_session_rename_explains_unsupported_upstream
// ---------------------------------------------------------------------------

#[tokio::test]
async fn coordinator_session_rename_explains_unsupported_upstream() {
    let s = setup().await;
    queue_replies(&s.fake, vec!["hello reply".to_owned()]);
    let first = post_chat_ok(&s, &s.project_id, "hello coordinator").await;
    let local_id = str_field(&first, "coordinator_session_id", "chat response");
    let upstream_id = str_field(&first, "session_id", "chat response");

    // Upstream lacks legacy PATCH (405): local rename still succeeds.
    set_legacy_patch_unsupported(&s.fake, true);
    let (status, body) = rename_session(
        &s,
        &s.project_id,
        &local_id,
        "Local only title",
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "rename with unsupported upstream should still succeed locally, got {status} body: {body}"
    );
    assert_eq!(body["status"], json!("renamed"), "rename status: {body}");
    assert_eq!(
        body["coordinator_session_id"],
        json!(local_id),
        "rename local id: {body}"
    );
    assert_eq!(
        body["title"],
        json!("Local only title"),
        "rename title: {body}"
    );
    assert_eq!(
        body["upstream_synced"],
        json!(false),
        "must never claim synced when upstream refused, got: {body}"
    );
    assert_explains_unsupported(&body, "rename response");

    // The board attempted the upstream PATCH for this session.
    assert!(
        !legacy_patch_bodies_for(&s.fake, &upstream_id).is_empty(),
        "board should have attempted legacy PATCH /session/{upstream_id}"
    );

    // Local rename persisted.
    let listed = get_sessions_ok(&s, &s.project_id).await;
    let session = find_session(&sessions_of(&listed), &local_id).clone();
    assert_eq!(
        session["title"],
        json!("Local only title"),
        "local title after unsupported upstream: {session}"
    );
}

// ---------------------------------------------------------------------------
// 3. coordinator_session_archive_hides_switches_and_searches
// ---------------------------------------------------------------------------

#[tokio::test]
async fn coordinator_session_archive_hides_switches_and_searches() {
    let s = setup().await;
    let other_project = create_project_ok(&s.cookie, s.app.clone(), &s.root, "beta", "Beta").await;

    queue_replies(&s.fake, vec!["alpha reply".to_owned()]);
    let first = post_chat_ok(&s, &s.project_id, "alpha unique zebra topic").await;
    let a_local = str_field(&first, "coordinator_session_id", "first chat response");
    let a_upstream = str_field(&first, "session_id", "first chat response");

    let _ = new_session_ok(&s, &s.project_id).await;
    queue_replies(&s.fake, vec!["beta reply".to_owned()]);
    let second = post_chat_ok(&s, &s.project_id, "beta moon topic").await;
    let b_local = str_field(&second, "coordinator_session_id", "second chat response");
    assert_ne!(b_local, a_local);

    // Search filters case-insensitively by title/label/preview.
    let (status, body) = get_sessions_uri(
        &s,
        &format!(
            "/api/projects/{}/coordinator-chat/sessions?q=ALPHA",
            s.project_id
        ),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "search should succeed, got {status} body: {body}"
    );
    let hits = sessions_of(&body);
    assert_eq!(
        hits.len(),
        1,
        "q=ALPHA (case-insensitive) should match only session A, got: {hits:?}"
    );
    assert_eq!(
        hits[0]["id"],
        json!(a_local),
        "q=ALPHA hit should be A: {hits:?}"
    );

    let (status, body) = get_sessions_uri(
        &s,
        &format!(
            "/api/projects/{}/coordinator-chat/sessions?q=beta",
            s.project_id
        ),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "search should succeed, got {status} body: {body}"
    );
    let hits = sessions_of(&body);
    assert_eq!(
        hits.len(),
        1,
        "q=beta should match only session B, got: {hits:?}"
    );
    assert_eq!(
        hits[0]["id"],
        json!(b_local),
        "q=beta hit should be B: {hits:?}"
    );

    // Every listed session carries archived:false / archived_at:null.
    let listed = get_sessions_ok(&s, &s.project_id).await;
    for session in sessions_of(&listed) {
        assert_eq!(
            session["archived"],
            json!(false),
            "live session archived:false: {session}"
        );
        assert!(
            session.get("archived_at").is_some_and(Value::is_null),
            "live session archived_at present+null: {session}"
        );
    }

    // Archive the non-active session A (B is active).
    let (status, body) = archive_session(&s, &s.project_id, &a_local, Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "archive should succeed, got {status} body: {body}"
    );
    assert_eq!(body["status"], json!("archived"), "archive status: {body}");
    assert_eq!(
        body["coordinator_session_id"],
        json!(a_local),
        "archive local id: {body}"
    );
    assert_eq!(
        body["archived"],
        json!(true),
        "archive response archived:true: {body}"
    );
    assert_eq!(
        body["upstream_synced"],
        json!(true),
        "archive should report upstream_synced:true, got: {body}"
    );
    assert_eq!(
        body["active_coordinator_session_id"],
        json!(b_local),
        "active should stay B: {body}"
    );

    // Upstream archive PATCH carries an epoch-millis archived timestamp.
    let patches = legacy_patch_bodies_for(&s.fake, &a_upstream);
    let archived_ms = patches
        .iter()
        .filter_map(|p| p["time"]["archived"].as_i64())
        .next()
        .unwrap_or_else(|| panic!("board should PATCH /session/{a_upstream} with time.archived millis, got patches: {patches:?}"));
    assert!(
        archived_ms > 0,
        "upstream archived timestamp should be positive epoch millis, got: {archived_ms}"
    );

    // Default list hides A; include_archived=1 shows it archived.
    let listed = get_sessions_ok(&s, &s.project_id).await;
    let default_sessions = sessions_of(&listed);
    assert!(
        !default_sessions.iter().any(|x| x["id"] == json!(a_local)),
        "default list should omit archived A, got: {default_sessions:?}"
    );
    assert!(
        default_sessions.iter().any(|x| x["id"] == json!(b_local)),
        "default list should still contain B, got: {default_sessions:?}"
    );

    let (status, body) = get_sessions_uri(
        &s,
        &format!(
            "/api/projects/{}/coordinator-chat/sessions?include_archived=1",
            s.project_id
        ),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "include_archived list should succeed, got {status} body: {body}"
    );
    let all = sessions_of(&body);
    let a = find_session(&all, &a_local).clone();
    assert_eq!(
        a["archived"],
        json!(true),
        "archived A in include_archived list: {a}"
    );
    assert!(
        a["archived_at"].as_str().is_some_and(|v| !v.is_empty()),
        "archived A should have a non-null archived_at string: {a}"
    );
    let b = find_session(&all, &b_local).clone();
    assert_eq!(
        b["archived"],
        json!(false),
        "live B in include_archived list: {b}"
    );

    // Search respects archived visibility.
    let (status, body) = get_sessions_uri(
        &s,
        &format!(
            "/api/projects/{}/coordinator-chat/sessions?q=ALPHA",
            s.project_id
        ),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "search should succeed, got {status} body: {body}"
    );
    assert!(
        sessions_of(&body).is_empty(),
        "default search should omit archived A even when it matches, got: {:?}",
        sessions_of(&body)
    );
    let (status, body) = get_sessions_uri(
        &s,
        &format!(
            "/api/projects/{}/coordinator-chat/sessions?q=ALPHA&include_archived=1",
            s.project_id
        ),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "search+include_archived should succeed, got {status} body: {body}"
    );
    let hits = sessions_of(&body);
    assert_eq!(
        hits.len(),
        1,
        "search+include_archived should find archived A, got: {hits:?}"
    );
    assert_eq!(hits[0]["id"], json!(a_local), "hit should be A: {hits:?}");

    // Archived session cannot be activated.
    let (status, body) = activate(&s, &s.project_id, &a_local, Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "activating an archived session should be 409, got {status} body: {body}"
    );

    // Archive the active session B: no non-archived session remains, so a
    // fresh empty active session is created.
    let (status, body) = archive_session(&s, &s.project_id, &b_local, Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "archive active should succeed, got {status} body: {body}"
    );
    assert_eq!(body["status"], json!("archived"), "archive status: {body}");
    assert_eq!(
        body["archived"],
        json!(true),
        "archive archived:true: {body}"
    );
    let c_local = str_field(
        &body,
        "active_coordinator_session_id",
        "archive-active response",
    );
    assert_ne!(
        c_local, a_local,
        "fresh active session must not be archived A: {body}"
    );
    assert_ne!(
        c_local, b_local,
        "fresh active session must not be archived B: {body}"
    );

    let listed = get_sessions_ok(&s, &s.project_id).await;
    let default_sessions = sessions_of(&listed);
    assert_eq!(
        default_sessions.len(),
        1,
        "default list should contain only the fresh session C, got: {default_sessions:?}"
    );
    assert_eq!(
        default_sessions[0]["id"],
        json!(c_local),
        "C should be listed: {default_sessions:?}"
    );
    assert_eq!(
        default_sessions[0]["is_active"],
        json!(true),
        "C should be active: {default_sessions:?}"
    );
    assert_eq!(
        default_sessions[0]["archived"],
        json!(false),
        "C should not be archived: {default_sessions:?}"
    );

    // Errors: unknown -> 404, cross-project -> 404, unauth -> 401.
    let (status, body) = archive_session(
        &s,
        &s.project_id,
        &Uuid::new_v4().to_string(),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "archive unknown session should be 404, got {status} body: {body}"
    );
    let (status, body) = archive_session(&s, &other_project, &a_local, Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "archive another project's session should be 404, got {status} body: {body}"
    );
    let (status, body) = archive_session(&s, &s.project_id, &c_local, None).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unauth archive should be 401, got {status} body: {body}"
    );

    // No upstream session was ever deleted (new session / archive paths).
    assert!(
        fake_deleted(&s.fake).is_empty(),
        "session management must not delete upstream sessions: {:?}",
        fake_deleted(&s.fake)
    );
    let _ = &other_project;
}

// ---------------------------------------------------------------------------
// 4. session_info_normalizes_upstream_and_explains_unsupported
// ---------------------------------------------------------------------------

#[tokio::test]
async fn session_info_normalizes_upstream_and_explains_unsupported() {
    let s = setup().await;

    // Generic route: proxies V2 GET /api/session/{id} and normalizes.
    let (status, _h, body) = get_json(
        s.app.clone(),
        "/api/sessions/ses_info_1/info",
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "session-info should succeed, got {status} body: {body}"
    );
    assert_normalized_session_info(&body, "ses_info_1");
    assert!(
        session_get_calls(&s.fake)
            .iter()
            .any(|id| id == "ses_info_1"),
        "board should call upstream GET /api/session/ses_info_1, got calls: {:?}",
        session_get_calls(&s.fake)
    );

    // Unauth -> 401.
    let (status, _h, body) = get_json(s.app.clone(), "/api/sessions/ses_info_1/info", None).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unauth session-info should be 401, got {status} body: {body}"
    );

    // Upstream capability missing (405) -> 501 explaining unsupported.
    set_session_get_unsupported(&s.fake, true);
    let (status, _h, body) = get_json(
        s.app.clone(),
        "/api/sessions/ses_info_1/info",
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_IMPLEMENTED,
        "session-info with unsupported upstream should be 501, got {status} body: {body}"
    );
    assert_explains_unsupported(&body, "session-info 501 response");
}

// ---------------------------------------------------------------------------
// 5. card_session_info_uses_card_session
// ---------------------------------------------------------------------------

#[tokio::test]
async fn card_session_info_uses_card_session() {
    let s = setup().await;
    let (card_id, session_id) = dispatch_one(&s, "Info card", "show my session info").await;

    // Uses the card's session_id.
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/session-info"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "card session-info should succeed, got {status} body: {body}"
    );
    assert_normalized_session_info(&body, &session_id);
    assert!(
        session_get_calls(&s.fake)
            .iter()
            .any(|id| id == &session_id),
        "board should call upstream GET /api/session/{session_id}, got calls: {:?}",
        session_get_calls(&s.fake)
    );

    // ?session_id= override (child/viewed sessions).
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/session-info?session_id=ses_override_9"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "card session-info override should succeed, got {status} body: {body}"
    );
    assert_normalized_session_info(&body, "ses_override_9");

    // Card with no session -> 400.
    let fresh = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Fresh card",
        "no session yet",
    )
    .await;
    let fresh_id = fresh["id"]
        .as_str()
        .expect("fresh card should have a string id")
        .to_owned();
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{fresh_id}/session-info"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "session-info for card without session should be 400, got {status} body: {body}"
    );

    // Unknown card -> 404.
    let unknown_id = Uuid::new_v4().to_string();
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{unknown_id}/session-info"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "session-info for unknown card should be 404, got {status} body: {body}"
    );

    // Unauth -> 401.
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/session-info"),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unauth card session-info should be 401, got {status} body: {body}"
    );
}
