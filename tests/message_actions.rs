//! Message actions: fork / revert from a chat message, guarded by
//! confirmation in the UI; unsupported upstream operations are explained
//! (501), never faked.
//!
//! Contract under test:
//! - `POST /api/projects/{id}/coordinator-chat/sessions/{local}/revert`
//!   `{"message_id": ...}` validates project/session (404 unknown /
//!   cross-project), upstream session present (400 if empty), non-empty
//!   message id (400 missing/blank), unauth 401. Calls upstream V2
//!   `POST /api/session/{upstream}/revert/stage` `{"messageID": ...}` then
//!   `.../revert/commit`; success 200
//!   `{"status":"reverted","coordinator_session_id":local,"session_id":upstream,"message_id":...}`.
//!   Stage 404/405 -> 501 explanation and commit NOT called; commit
//!   404/405 after stage -> 501 explanation; other upstream error -> 502.
//! - `POST .../coordinator-chat/sessions/{local}/fork` same validations.
//!   Calls legacy `POST /session/{upstream}/fork` `{"messageID": ...}`.
//!   Success 201 with `status:"forked"`, `session_id:"ses_fork_1"`, a NEW
//!   local `coordinator_session_id` (`created:true`), and `session`
//!   (title "Forked session", is_active true, session_id ses_fork_1). The
//!   new local session is active; the original remains listed (now
//!   inactive, upstream/messages preserved). Upstream 404/405 -> 501 and
//!   NO new local session; missing session id upstream -> 502; unauth 401.
//! - `POST /api/cards/{id}/session-revert` `{"message_id": ...}`: 404
//!   unknown card, 400 card without session, 400 missing/blank message
//!   id, unauth 401. Same V2 stage+commit on the card's session; success
//!   200 `{"status":"reverted","card_id":id,"session_id":...,"message_id":...}`.
//!   Upstream 404/405 -> 501 (no commit when stage unsupported).
//! - `POST /api/cards/{id}/session-fork` same validations. Legacy fork on
//!   the card's session; success 200
//!   `{"status":"forked","card_id":id,"session_id":"ses_fork_1","previous_session_id":<old>,"title":"Forked session"}`
//!   and updates the card's `session_id`. Upstream 404/405 -> 501 and the
//!   card's session_id unchanged; unauth 401.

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
    /// (upstream session id, raw body) for legacy `POST /session/{id}/fork`.
    fork_calls: Vec<(String, String)>,
    fork_unsupported: bool,
    fork_missing_id: bool,
    /// ("stage"|"commit", upstream session id, raw body), in call order.
    revert_calls: Vec<(String, String, String)>,
    revert_stage_unsupported: bool,
    revert_commit_unsupported: bool,
    revert_stage_error: bool,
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

/// Legacy `POST /session/{id}/fork` — records (id, raw body); returns a
/// Session object for the fork ("ses_fork_1") unless toggled unsupported
/// (405) or id-less (missing-id toggle, to pin the board's 502).
async fn fake_fork_session(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    let (unsupported, missing_id) = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!("POST /session/{id}/fork {raw}"));
        st.fork_calls.push((id.clone(), raw.clone()));
        (st.fork_unsupported, st.fork_missing_id)
    };
    if unsupported {
        return Err((
            StatusCode::METHOD_NOT_ALLOWED,
            Json(json!({ "error": "unsupported" })),
        ));
    }
    if missing_id {
        return Ok(Json(json!({ "title": "Forked session" })));
    }
    {
        let mut st = state.lock().expect("fake state lock");
        st.active.insert("ses_fork_1".to_owned());
        st.messages_by_session
            .entry("ses_fork_1".to_owned())
            .or_default();
    }
    Ok(Json(
        json!({ "id": "ses_fork_1", "title": "Forked session" }),
    ))
}

/// V2 `POST /api/session/{id}/revert/stage` — records ("stage", id, raw).
async fn fake_revert_stage(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    let (unsupported, error) = {
        let mut st = state.lock().expect("fake state lock");
        st.calls
            .push(format!("POST /api/session/{id}/revert/stage {raw}"));
        st.revert_calls
            .push(("stage".to_owned(), id.clone(), raw.clone()));
        (st.revert_stage_unsupported, st.revert_stage_error)
    };
    if unsupported {
        return Err((
            StatusCode::METHOD_NOT_ALLOWED,
            Json(json!({ "error": "unsupported" })),
        ));
    }
    if error {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "boom" })),
        ));
    }
    Ok(Json(json!({ "data": {} })))
}

/// V2 `POST /api/session/{id}/revert/commit` — records ("commit", id, raw).
async fn fake_revert_commit(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    let unsupported = {
        let mut st = state.lock().expect("fake state lock");
        st.calls
            .push(format!("POST /api/session/{id}/revert/commit {raw}"));
        st.revert_calls
            .push(("commit".to_owned(), id.clone(), raw.clone()));
        st.revert_commit_unsupported
    };
    if unsupported {
        return Err((
            StatusCode::METHOD_NOT_ALLOWED,
            Json(json!({ "error": "unsupported" })),
        ));
    }
    Ok(Json(json!({ "data": {} })))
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
        .route("/session/{id}/fork", post(fake_fork_session))
        .route("/api/session/{id}/revert/stage", post(fake_revert_stage))
        .route("/api/session/{id}/revert/commit", post(fake_revert_commit))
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
fn set_fork_unsupported(fake: &Arc<Mutex<FakeState>>, unsupported: bool) {
    fake.lock().expect("fake state lock").fork_unsupported = unsupported;
}
fn set_fork_missing_id(fake: &Arc<Mutex<FakeState>>, missing: bool) {
    fake.lock().expect("fake state lock").fork_missing_id = missing;
}
fn set_revert_stage_unsupported(fake: &Arc<Mutex<FakeState>>, unsupported: bool) {
    fake.lock()
        .expect("fake state lock")
        .revert_stage_unsupported = unsupported;
}
fn set_revert_commit_unsupported(fake: &Arc<Mutex<FakeState>>, unsupported: bool) {
    fake.lock()
        .expect("fake state lock")
        .revert_commit_unsupported = unsupported;
}
fn set_revert_stage_error(fake: &Arc<Mutex<FakeState>>, error: bool) {
    fake.lock().expect("fake state lock").revert_stage_error = error;
}
fn fork_calls_for(fake: &Arc<Mutex<FakeState>>, upstream_id: &str) -> Vec<Value> {
    fake.lock()
        .expect("fake state lock")
        .fork_calls
        .iter()
        .filter(|(id, _)| id == upstream_id)
        .map(|(_, raw)| serde_json::from_str(raw).unwrap_or(Value::Null))
        .collect()
}
/// (kind, raw body) revert calls for one upstream session, in call order.
fn revert_calls_for(fake: &Arc<Mutex<FakeState>>, upstream_id: &str) -> Vec<(String, String)> {
    fake.lock()
        .expect("fake state lock")
        .revert_calls
        .iter()
        .filter(|(_, id, _)| id == upstream_id)
        .map(|(kind, _, raw)| (kind.clone(), raw.clone()))
        .collect()
}
fn revert_commit_count(fake: &Arc<Mutex<FakeState>>, upstream_id: &str) -> usize {
    revert_calls_for(fake, upstream_id)
        .iter()
        .filter(|(kind, _)| kind == "commit")
        .count()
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
    // Accept the explanation in any string field of the JSON body, but it
    // must use the contract wording: does not support / unsupported /
    // not available (case-insensitive).
    let haystack = format!("{text} {body}").to_lowercase();
    assert!(
        haystack.contains("does not support")
            || haystack.contains("unsupported")
            || haystack.contains("not available"),
        "{what} should explain the upstream limitation (does not support / unsupported / not available), got text {text:?} body: {body}"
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

// ---------------------------------------------------------------------------
// Message-action helpers
// ---------------------------------------------------------------------------

async fn coordinator_revert(
    s: &Setup,
    project_id: &str,
    local_id: &str,
    payload: &Value,
    cookie: Option<&str>,
) -> (StatusCode, Value) {
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/coordinator-chat/sessions/{local_id}/revert"),
        payload,
        cookie,
    )
    .await;
    (status, body)
}

async fn coordinator_fork(
    s: &Setup,
    project_id: &str,
    local_id: &str,
    payload: &Value,
    cookie: Option<&str>,
) -> (StatusCode, Value) {
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/coordinator-chat/sessions/{local_id}/fork"),
        payload,
        cookie,
    )
    .await;
    (status, body)
}

async fn card_revert(
    s: &Setup,
    card_id: &str,
    payload: &Value,
    cookie: Option<&str>,
) -> (StatusCode, Value) {
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/session-revert"),
        payload,
        cookie,
    )
    .await;
    (status, body)
}

async fn card_fork(
    s: &Setup,
    card_id: &str,
    payload: &Value,
    cookie: Option<&str>,
) -> (StatusCode, Value) {
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/session-fork"),
        payload,
        cookie,
    )
    .await;
    (status, body)
}

fn active_local_id(listed: &Value) -> String {
    sessions_of(listed)
        .iter()
        .find(|session| session["is_active"] == json!(true))
        .and_then(|session| session["id"].as_str())
        .unwrap_or_else(|| panic!("listed sessions should have an active session, got: {listed}"))
        .to_owned()
}

/// Create a fresh, empty (no upstream) coordinator session and return its
/// local id.
async fn empty_coordinator_local_id(s: &Setup, project_id: &str) -> String {
    let body = new_session_ok(s, project_id).await;
    if let Some(id) = body["coordinator_session_id"]
        .as_str()
        .filter(|v| !v.is_empty())
    {
        return id.to_owned();
    }
    if let Some(id) = body["session"]["id"].as_str().filter(|v| !v.is_empty()) {
        return id.to_owned();
    }
    let listed = get_sessions_ok(s, project_id).await;
    active_local_id(&listed)
}

fn assert_commit_body(raw: &str, what: &str) {
    let trimmed = raw.trim();
    assert!(
        trimmed.is_empty()
            || serde_json::from_str::<Value>(trimmed).ok().as_ref() == Some(&json!({})),
        "{what} commit body should be empty or {{}}, got: {raw:?}"
    );
}

fn assert_stage_then_commit(calls: &[(String, String)], upstream_id: &str, message_id: &str) {
    assert_eq!(
        calls.len(),
        2,
        "revert should stage then commit exactly once for {upstream_id}, got: {calls:?}"
    );
    assert_eq!(
        calls[0].0, "stage",
        "first revert call should be stage, got: {calls:?}"
    );
    let stage_body: Value = serde_json::from_str(&calls[0].1)
        .unwrap_or_else(|_| panic!("stage body should be JSON, got: {:?}", calls[0].1));
    assert_eq!(
        stage_body,
        json!({ "messageID": message_id }),
        "stage should target message {message_id} via messageID, got: {calls:?}"
    );
    assert_eq!(
        calls[1].0, "commit",
        "second revert call should be commit, got: {calls:?}"
    );
    assert_commit_body(&calls[1].1, "revert");
}

// ---------------------------------------------------------------------------
// 1. coordinator_revert_stages_and_commits_target_message
// ---------------------------------------------------------------------------

#[tokio::test]
async fn coordinator_revert_stages_and_commits_target_message() {
    let s = setup().await;
    let other_project = create_project_ok(&s.cookie, s.app.clone(), &s.root, "beta", "Beta").await;

    queue_replies(&s.fake, vec!["hello reply".to_owned()]);
    let first = post_chat_ok(&s, &s.project_id, "hello coordinator").await;
    let local_id = str_field(&first, "coordinator_session_id", "chat response");
    let upstream_id = str_field(&first, "session_id", "chat response");

    // Success: V2 stage {"messageID":"msg_9"} then commit.
    let (status, body) = coordinator_revert(
        &s,
        &s.project_id,
        &local_id,
        &json!({ "message_id": "msg_9" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator revert should succeed, got {status} body: {body}"
    );
    assert_eq!(body["status"], json!("reverted"), "revert status: {body}");
    assert_eq!(
        body["coordinator_session_id"],
        json!(local_id),
        "revert local id: {body}"
    );
    assert_eq!(
        body["session_id"],
        json!(upstream_id),
        "revert upstream session id: {body}"
    );
    assert_eq!(
        body["message_id"],
        json!("msg_9"),
        "revert message id: {body}"
    );
    assert_stage_then_commit(
        &revert_calls_for(&s.fake, &upstream_id),
        &upstream_id,
        "msg_9",
    );

    // Validation battery: no further upstream revert calls may be made.
    let calls_before = revert_calls_for(&s.fake, &upstream_id).len();

    let (status, body) =
        coordinator_revert(&s, &s.project_id, &local_id, &json!({}), Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "missing message_id should be 400, got {status} body: {body}"
    );
    let (status, body) = coordinator_revert(
        &s,
        &s.project_id,
        &local_id,
        &json!({ "message_id": "   " }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "blank message_id should be 400, got {status} body: {body}"
    );

    let (status, body) = coordinator_revert(
        &s,
        &s.project_id,
        &Uuid::new_v4().to_string(),
        &json!({ "message_id": "msg_9" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "unknown session should be 404, got {status} body: {body}"
    );
    let (status, body) = coordinator_revert(
        &s,
        &Uuid::new_v4().to_string(),
        &local_id,
        &json!({ "message_id": "msg_9" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "unknown project should be 404, got {status} body: {body}"
    );
    let (status, body) = coordinator_revert(
        &s,
        &other_project,
        &local_id,
        &json!({ "message_id": "msg_9" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "cross-project session should be 404, got {status} body: {body}"
    );

    // Session with no upstream session -> 400.
    let empty_local = empty_coordinator_local_id(&s, &s.project_id).await;
    let (status, body) = coordinator_revert(
        &s,
        &s.project_id,
        &empty_local,
        &json!({ "message_id": "msg_9" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "revert of a session without upstream should be 400, got {status} body: {body}"
    );

    let (status, body) = coordinator_revert(
        &s,
        &s.project_id,
        &local_id,
        &json!({ "message_id": "msg_9" }),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unauth revert should be 401, got {status} body: {body}"
    );

    assert_eq!(
        revert_calls_for(&s.fake, &upstream_id).len(),
        calls_before,
        "validation failures must not call upstream revert, got: {:?}",
        revert_calls_for(&s.fake, &upstream_id)
    );
    let _ = &other_project;
}

// ---------------------------------------------------------------------------
// 2. coordinator_revert_unsupported_is_explained_never_faked
// ---------------------------------------------------------------------------

#[tokio::test]
async fn coordinator_revert_unsupported_is_explained_never_faked() {
    let s = setup().await;
    queue_replies(&s.fake, vec!["hello reply".to_owned()]);
    let first = post_chat_ok(&s, &s.project_id, "hello coordinator").await;
    let local_id = str_field(&first, "coordinator_session_id", "chat response");
    let upstream_id = str_field(&first, "session_id", "chat response");

    // Stage unsupported (405) -> 501 explanation, commit NOT called.
    set_revert_stage_unsupported(&s.fake, true);
    let (status, body) = coordinator_revert(
        &s,
        &s.project_id,
        &local_id,
        &json!({ "message_id": "msg_9" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_IMPLEMENTED,
        "revert with stage-unsupported upstream should be 501, got {status} body: {body}"
    );
    assert_explains_unsupported(&body, "coordinator revert stage-405 response");
    assert_eq!(
        revert_commit_count(&s.fake, &upstream_id),
        0,
        "commit must NOT be called when stage is unsupported, got: {:?}",
        revert_calls_for(&s.fake, &upstream_id)
    );
    assert!(
        revert_calls_for(&s.fake, &upstream_id)
            .iter()
            .any(|(kind, _)| kind == "stage"),
        "board should have attempted upstream stage, got: {:?}",
        revert_calls_for(&s.fake, &upstream_id)
    );

    // Stage succeeds, commit unsupported (405) -> still 501 explanation.
    set_revert_stage_unsupported(&s.fake, false);
    set_revert_commit_unsupported(&s.fake, true);
    let (status, body) = coordinator_revert(
        &s,
        &s.project_id,
        &local_id,
        &json!({ "message_id": "msg_9" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_IMPLEMENTED,
        "revert with commit-unsupported upstream should be 501, got {status} body: {body}"
    );
    assert_explains_unsupported(&body, "coordinator revert commit-405 response");
    assert_eq!(
        revert_commit_count(&s.fake, &upstream_id),
        1,
        "commit should have been attempted after a successful stage, got: {:?}",
        revert_calls_for(&s.fake, &upstream_id)
    );

    // Other upstream error (500 on stage) -> 502, and no commit follows it.
    set_revert_commit_unsupported(&s.fake, false);
    set_revert_stage_error(&s.fake, true);
    let (status, body) = coordinator_revert(
        &s,
        &s.project_id,
        &local_id,
        &json!({ "message_id": "msg_9" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_GATEWAY,
        "revert with a non-capability upstream error should be 502, got {status} body: {body}"
    );
    assert_eq!(
        revert_commit_count(&s.fake, &upstream_id),
        1,
        "commit must NOT be called after a failed stage, got: {:?}",
        revert_calls_for(&s.fake, &upstream_id)
    );
}

// ---------------------------------------------------------------------------
// 3. coordinator_fork_creates_activates_new_local_session
// ---------------------------------------------------------------------------

#[tokio::test]
async fn coordinator_fork_creates_activates_new_local_session() {
    let s = setup().await;
    let other_project = create_project_ok(&s.cookie, s.app.clone(), &s.root, "beta", "Beta").await;

    queue_replies(&s.fake, vec!["hello reply".to_owned()]);
    let first = post_chat_ok(&s, &s.project_id, "hello coordinator").await;
    let local_id = str_field(&first, "coordinator_session_id", "chat response");
    let upstream_id = str_field(&first, "session_id", "chat response");

    let before = get_sessions_ok(&s, &s.project_id).await;
    let before_sessions = sessions_of(&before);
    assert_eq!(
        active_local_id(&before),
        local_id,
        "source should start active: {before}"
    );
    let before_count = find_session(&before_sessions, &local_id)["message_count"].clone();

    // Success: legacy fork, new active local session, 201 created.
    let (status, body) = coordinator_fork(
        &s,
        &s.project_id,
        &local_id,
        &json!({ "message_id": "msg_9" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "coordinator fork should be 201, got {status} body: {body}"
    );
    assert_eq!(body["status"], json!("forked"), "fork status: {body}");
    assert_eq!(
        body["session_id"],
        json!("ses_fork_1"),
        "fork upstream session id: {body}"
    );
    assert_eq!(
        body["created"],
        json!(true),
        "fork should report created:true: {body}"
    );
    let new_local = str_field(&body, "coordinator_session_id", "fork response");
    assert_ne!(
        new_local, local_id,
        "fork must create a NEW local session id: {body}"
    );
    assert_eq!(
        body["session"]["id"],
        json!(new_local),
        "fork session.id should be the new local id: {body}"
    );
    assert_eq!(
        body["session"]["session_id"],
        json!("ses_fork_1"),
        "fork session.session_id: {body}"
    );
    assert_eq!(
        body["session"]["title"],
        json!("Forked session"),
        "fork session.title: {body}"
    );
    assert_eq!(
        body["session"]["is_active"],
        json!(true),
        "fork session should be active: {body}"
    );

    let forks = fork_calls_for(&s.fake, &upstream_id);
    assert!(
        forks.iter().any(|p| *p == json!({ "messageID": "msg_9" })),
        "board should call legacy POST /session/{upstream_id}/fork with messageID msg_9, got: {forks:?}"
    );

    // List: original preserved (now inactive, upstream/messages kept),
    // forked session active.
    let listed = get_sessions_ok(&s, &s.project_id).await;
    let listed_sessions = sessions_of(&listed);
    assert_eq!(
        listed_sessions.len(),
        before_sessions.len() + 1,
        "fork should add exactly one local session: {listed_sessions:?}"
    );
    let original = find_session(&listed_sessions, &local_id);
    assert_eq!(
        original["is_active"],
        json!(false),
        "original should be inactive after fork: {original}"
    );
    assert_eq!(
        original["session_id"],
        json!(upstream_id),
        "original upstream id preserved: {original}"
    );
    assert_eq!(
        original["message_count"], before_count,
        "original message_count preserved: {original}"
    );
    let forked = find_session(&listed_sessions, &new_local);
    assert_eq!(
        forked["is_active"],
        json!(true),
        "forked session should be active in list: {forked}"
    );
    assert_eq!(
        forked["session_id"],
        json!("ses_fork_1"),
        "forked session upstream id: {forked}"
    );
    assert_eq!(
        forked["title"],
        json!("Forked session"),
        "forked session title: {forked}"
    );
    assert_eq!(
        active_local_id(&listed),
        new_local,
        "active session after fork should be the fork: {listed}"
    );

    // Validation battery (against the active forked session, which has an
    // upstream): no further upstream fork calls may be made.
    let forks_before = fork_calls_for(&s.fake, &upstream_id).len();
    let (status, body) =
        coordinator_fork(&s, &s.project_id, &new_local, &json!({}), Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "missing message_id should be 400, got {status} body: {body}"
    );
    let (status, body) = coordinator_fork(
        &s,
        &s.project_id,
        &new_local,
        &json!({ "message_id": "   " }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "blank message_id should be 400, got {status} body: {body}"
    );
    let (status, body) = coordinator_fork(
        &s,
        &s.project_id,
        &Uuid::new_v4().to_string(),
        &json!({ "message_id": "msg_9" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "unknown session should be 404, got {status} body: {body}"
    );
    let (status, body) = coordinator_fork(
        &s,
        &Uuid::new_v4().to_string(),
        &new_local,
        &json!({ "message_id": "msg_9" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "unknown project should be 404, got {status} body: {body}"
    );
    let (status, body) = coordinator_fork(
        &s,
        &other_project,
        &new_local,
        &json!({ "message_id": "msg_9" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "cross-project session should be 404, got {status} body: {body}"
    );

    let empty_local = empty_coordinator_local_id(&s, &s.project_id).await;
    let (status, body) = coordinator_fork(
        &s,
        &s.project_id,
        &empty_local,
        &json!({ "message_id": "msg_9" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "fork of a session without upstream should be 400, got {status} body: {body}"
    );

    let (status, body) = coordinator_fork(
        &s,
        &s.project_id,
        &new_local,
        &json!({ "message_id": "msg_9" }),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unauth fork should be 401, got {status} body: {body}"
    );

    assert_eq!(
        fork_calls_for(&s.fake, &upstream_id).len(),
        forks_before,
        "validation failures must not call upstream fork, got: {:?}",
        fork_calls_for(&s.fake, &upstream_id)
    );
    let _ = &other_project;
}

// ---------------------------------------------------------------------------
// 4. coordinator_fork_unsupported_is_explained_without_creating_session
// ---------------------------------------------------------------------------

#[tokio::test]
async fn coordinator_fork_unsupported_is_explained_without_creating_session() {
    let s = setup().await;
    queue_replies(&s.fake, vec!["hello reply".to_owned()]);
    let first = post_chat_ok(&s, &s.project_id, "hello coordinator").await;
    let local_id = str_field(&first, "coordinator_session_id", "chat response");
    let upstream_id = str_field(&first, "session_id", "chat response");

    let before = get_sessions_ok(&s, &s.project_id).await;
    let before_count = sessions_of(&before).len();
    let before_active = active_local_id(&before);

    // Upstream 405 -> 501 explanation, NO new local session.
    set_fork_unsupported(&s.fake, true);
    let (status, body) = coordinator_fork(
        &s,
        &s.project_id,
        &local_id,
        &json!({ "message_id": "msg_9" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_IMPLEMENTED,
        "fork with unsupported upstream should be 501, got {status} body: {body}"
    );
    assert_explains_unsupported(&body, "coordinator fork 405 response");
    assert!(
        !fork_calls_for(&s.fake, &upstream_id).is_empty(),
        "board should have attempted legacy fork on {upstream_id}"
    );
    let after = get_sessions_ok(&s, &s.project_id).await;
    assert_eq!(
        sessions_of(&after).len(),
        before_count,
        "unsupported fork must not create a local session: {after}"
    );
    assert_eq!(
        active_local_id(&after),
        before_active,
        "active session must be unchanged after unsupported fork: {after}"
    );

    // Upstream response without a session id -> 502, still no new session.
    set_fork_unsupported(&s.fake, false);
    set_fork_missing_id(&s.fake, true);
    let (status, body) = coordinator_fork(
        &s,
        &s.project_id,
        &local_id,
        &json!({ "message_id": "msg_9" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_GATEWAY,
        "fork whose upstream response lacks a session id should be 502, got {status} body: {body}"
    );
    let after = get_sessions_ok(&s, &s.project_id).await;
    assert_eq!(
        sessions_of(&after).len(),
        before_count,
        "id-less fork response must not create a local session: {after}"
    );
    assert_eq!(
        active_local_id(&after),
        before_active,
        "active session must be unchanged after id-less fork: {after}"
    );
}

// ---------------------------------------------------------------------------
// 5. card_session_revert_and_fork
// ---------------------------------------------------------------------------

#[tokio::test]
async fn card_session_revert_and_fork() {
    let s = setup().await;
    let (card_id, session_id) =
        dispatch_one(&s, "Message actions card", "fork and revert me").await;

    // Unauth -> 401 (both endpoints, known card).
    let (status, body) = card_revert(&s, &card_id, &json!({ "message_id": "m_1" }), None).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unauth card revert should be 401, got {status} body: {body}"
    );
    let (status, body) = card_fork(&s, &card_id, &json!({ "message_id": "m_1" }), None).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unauth card fork should be 401, got {status} body: {body}"
    );

    // Unknown card -> 404 (both).
    let unknown_id = Uuid::new_v4().to_string();
    let (status, body) = card_revert(
        &s,
        &unknown_id,
        &json!({ "message_id": "m_1" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "revert of unknown card should be 404, got {status} body: {body}"
    );
    let (status, body) = card_fork(
        &s,
        &unknown_id,
        &json!({ "message_id": "m_1" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "fork of unknown card should be 404, got {status} body: {body}"
    );

    // Card without a session -> 400 (both).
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
    let (status, body) = card_revert(
        &s,
        &fresh_id,
        &json!({ "message_id": "m_1" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "revert of card without session should be 400, got {status} body: {body}"
    );
    let (status, body) = card_fork(
        &s,
        &fresh_id,
        &json!({ "message_id": "m_1" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "fork of card without session should be 400, got {status} body: {body}"
    );

    // Missing / blank message id -> 400 (both, on the dispatched card).
    for payload in [json!({}), json!({ "message_id": "   " })] {
        let (status, body) = card_revert(&s, &card_id, &payload, Some(&s.cookie)).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "revert with payload {payload} should be 400, got {status} body: {body}"
        );
        let (status, body) = card_fork(&s, &card_id, &payload, Some(&s.cookie)).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "fork with payload {payload} should be 400, got {status} body: {body}"
        );
    }
    assert!(
        revert_calls_for(&s.fake, &session_id).is_empty(),
        "validation failures must not call upstream revert"
    );
    assert!(
        fork_calls_for(&s.fake, &session_id).is_empty(),
        "validation failures must not call upstream fork"
    );

    // Revert success: V2 stage+commit on the card's session.
    let (status, body) = card_revert(
        &s,
        &card_id,
        &json!({ "message_id": "m_1" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "card revert should succeed, got {status} body: {body}"
    );
    assert_eq!(
        body["status"],
        json!("reverted"),
        "card revert status: {body}"
    );
    assert_eq!(
        body["card_id"],
        json!(card_id),
        "card revert card_id: {body}"
    );
    assert_eq!(
        body["session_id"],
        json!(session_id),
        "card revert session_id: {body}"
    );
    assert_eq!(
        body["message_id"],
        json!("m_1"),
        "card revert message_id: {body}"
    );
    assert_stage_then_commit(&revert_calls_for(&s.fake, &session_id), &session_id, "m_1");

    // Fork success: legacy fork, card session_id updated, old id echoed.
    let (status, body) = card_fork(
        &s,
        &card_id,
        &json!({ "message_id": "m_1" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "card fork should succeed, got {status} body: {body}"
    );
    assert_eq!(body["status"], json!("forked"), "card fork status: {body}");
    assert_eq!(body["card_id"], json!(card_id), "card fork card_id: {body}");
    assert_eq!(
        body["session_id"],
        json!("ses_fork_1"),
        "card fork session_id: {body}"
    );
    assert_eq!(
        body["previous_session_id"],
        json!(session_id),
        "card fork previous_session_id: {body}"
    );
    assert_eq!(
        body["title"],
        json!("Forked session"),
        "card fork title: {body}"
    );
    let forks = fork_calls_for(&s.fake, &session_id);
    assert!(
        forks.iter().any(|p| *p == json!({ "messageID": "m_1" })),
        "board should call legacy fork on the card session {session_id} with messageID m_1, got: {forks:?}"
    );

    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert_eq!(
        card["session_id"],
        json!("ses_fork_1"),
        "card session_id should be updated to the fork: {card}"
    );
}

// ---------------------------------------------------------------------------
// 6. card_session_fork_and_revert_unsupported_are_explained
// ---------------------------------------------------------------------------

#[tokio::test]
async fn card_session_fork_and_revert_unsupported_are_explained() {
    let s = setup().await;
    let (card_id, session_id) =
        dispatch_one(&s, "Unsupported actions card", "explain, never fake").await;

    // Fork unsupported (405) -> 501 explanation, card session_id unchanged.
    set_fork_unsupported(&s.fake, true);
    let (status, body) = card_fork(
        &s,
        &card_id,
        &json!({ "message_id": "m_1" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_IMPLEMENTED,
        "card fork with unsupported upstream should be 501, got {status} body: {body}"
    );
    assert_explains_unsupported(&body, "card fork 405 response");
    assert!(
        !fork_calls_for(&s.fake, &session_id).is_empty(),
        "board should have attempted legacy fork on the card session {session_id}"
    );
    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert_eq!(
        card["session_id"],
        json!(session_id),
        "card session_id must be unchanged after unsupported fork: {card}"
    );

    // Revert stage unsupported (405) -> 501 explanation, commit NOT called.
    set_revert_stage_unsupported(&s.fake, true);
    let (status, body) = card_revert(
        &s,
        &card_id,
        &json!({ "message_id": "m_1" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_IMPLEMENTED,
        "card revert with stage-unsupported upstream should be 501, got {status} body: {body}"
    );
    assert_explains_unsupported(&body, "card revert stage-405 response");
    assert_eq!(
        revert_commit_count(&s.fake, &session_id),
        0,
        "commit must NOT be called when card revert stage is unsupported, got: {:?}",
        revert_calls_for(&s.fake, &session_id)
    );
    assert!(
        revert_calls_for(&s.fake, &session_id)
            .iter()
            .any(|(kind, _)| kind == "stage"),
        "board should have attempted upstream stage on the card session, got: {:?}",
        revert_calls_for(&s.fake, &session_id)
    );
    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert_eq!(
        card["session_id"],
        json!(session_id),
        "card session_id must be unchanged after unsupported revert: {card}"
    );
}
