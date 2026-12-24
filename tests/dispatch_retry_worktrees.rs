//! Branch-safe dispatch/retry/recovery across prior attempt worktrees.
//!
//! A retry/redispatch creates a new attempt worktree while the previous
//! attempt's worktree still holds the ticket branch (`board/<id8>`), which
//! made `ensure_ticket_branch` fail with
//! `fatal: 'board/<id8>' is already used by worktree at ...-a0`
//! (OPENCO-181/183/184/185). Dispatch must deterministically detach/remove
//! stale card worktrees (including OpenCode's auto-suffixed `-aN-2` dirs)
//! before creating the next attempt so the ticket branch is checked out in
//! at most one worktree, preserving dirty prior-attempt work and describing
//! it on the card.
//!
//! Harness: real temp git repo + fake OpenCode whose `POST /api/worktree`
//! creates a real detached git worktree named after the requested
//! deterministic attempt name; the board then checks out the configured
//! ticket branch through the host bridge.

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";

// ---------------------------------------------------------------------------
// Temp dirs / DB / git helpers
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-dispatch-retry-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-dispatch-retry-root-{}",
        Uuid::new_v4()
    ));
    std::fs::create_dir_all(&root).expect("project root should be creatable");
    std::fs::canonicalize(&root).expect("project root should canonicalize")
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git should run");
    assert!(
        out.status.success(),
        "git {:?} in {} failed: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn make_git_project(dir: &Path) {
    std::fs::create_dir_all(dir).expect("project dir");
    run_git(dir, &["init", "-q", "-b", "master"]);
    run_git(dir, &["config", "user.email", "test@example.com"]);
    run_git(dir, &["config", "user.name", "Test"]);
    std::fs::write(dir.join("base.txt"), "base\n").expect("base file");
    run_git(dir, &["add", "."]);
    run_git(dir, &["commit", "-qm", "base"]);
}

fn ticket_branch(card_id: &str) -> String {
    format!("board/{}", &card_id[..8.min(card_id.len())])
}

/// `git worktree list --porcelain` entries as (path, branch-or-detached).
fn worktree_entries(main_dir: &Path) -> Vec<(String, String)> {
    let output = run_git(main_dir, &["worktree", "list", "--porcelain"]);
    let mut entries = Vec::new();
    let mut current_path: Option<String> = None;
    let mut current_branch = String::new();
    for line in output.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            if let Some(prev) = current_path.take() {
                entries.push((prev, std::mem::take(&mut current_branch)));
            }
            current_path = Some(path.trim().to_owned());
            current_branch = "detached".to_owned();
        } else if let Some(branch) = line.strip_prefix("branch ") {
            current_branch = branch
                .trim()
                .strip_prefix("refs/heads/")
                .unwrap_or(branch.trim())
                .to_owned();
        }
    }
    if let Some(prev) = current_path {
        entries.push((prev, current_branch));
    }
    entries
}

/// Paths (other than `main_dir`) currently checking out `branch`.
fn worktrees_checking_out(main_dir: &Path, branch: &str) -> Vec<String> {
    worktree_entries(main_dir)
        .into_iter()
        .filter(|(path, head)| head == branch && Path::new(path) != main_dir)
        .map(|(path, _)| path)
        .collect()
}

fn worktree_name_of(path: &str) -> String {
    Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("")
        .to_owned()
}

// ---------------------------------------------------------------------------
// Fake OpenCode server
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct FakeShellRecord {
    id: String,
    message_id: String,
    session_id: String,
    command: String,
    status: String,
    exit: Option<i64>,
    output: String,
    started_ms: i64,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn shell_message_json(record: &FakeShellRecord) -> Value {
    let size = record.output.len();
    json!({
        "id": record.message_id,
        "time": { "created": record.started_ms as f64 },
        "type": "shell",
        "shellID": record.id,
        "command": record.command,
        "status": record.status,
        "exit": record.exit,
        "output": {
            "output": record.output,
            "cursor": size,
            "size": size,
            "truncated": false,
        }
    })
}

struct FakeState {
    calls: Vec<String>,
    active: HashSet<String>,
    session_counter: u32,
    shell_counter: u32,
    session_dirs: HashMap<String, String>,
    shells: Vec<FakeShellRecord>,
    /// (session id, directory) pairs created by the board.
    created_sessions: Vec<(String, String)>,
    fail_prompt: bool,
    project_dir: PathBuf,
    worktree_root: PathBuf,
    project_list: Value,
    messages: HashMap<String, Value>,
    /// Session ids passed to POST /{id}/interrupt, in call order.
    interrupted: Vec<String>,
    /// Session ids passed to DELETE /{id}, in call order.
    deleted: Vec<String>,
}

fn require_auth(headers: &HeaderMap) -> Result<(), (StatusCode, Json<Value>)> {
    let got = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if got == EXPECTED_AUTH {
        Ok(())
    } else {
        Err((StatusCode::UNAUTHORIZED, Json(json!({ "error": "no" }))))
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
    let raw = body_text(&body);
    let (project_dir, worktree_root) = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!("POST /api/worktree {raw}"));
        (st.project_dir.clone(), st.worktree_root.clone())
    };
    let name = serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|v| v.get("name").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| "task-x-a0".to_owned());
    let dest = worktree_root.join(&name);
    std::fs::create_dir_all(&worktree_root).expect("worktree root");
    let out = Command::new("git")
        .args(["worktree", "add", "-q", "--detach"])
        .arg(&dest)
        .current_dir(&project_dir)
        .output()
        .expect("git worktree add should run");
    if !out.status.success() {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "error": format!(
                    "git worktree add failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                )
            })),
        ));
    }
    Ok(Json(json!({ "directory": dest.display().to_string() })))
}

async fn fake_create_session(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    let directory = serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|v| {
            v.get("location")
                .and_then(|loc| loc.get("directory"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let id = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!("POST /api/session {raw}"));
        st.session_counter += 1;
        let id = format!("ses_{}", st.session_counter);
        st.active.insert(id.clone());
        st.session_dirs.insert(id.clone(), directory.clone());
        st.created_sessions.push((id.clone(), directory));
        id
    };
    Ok(Json(json!({ "data": { "id": id, "projectID": "oc-1" } })))
}

async fn fake_session_agent(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    state
        .lock()
        .expect("fake state lock")
        .calls
        .push(format!("POST /api/session/{id}/agent {}", body_text(&body)));
    Ok(Json(json!({ "data": {} })))
}

async fn fake_session_model(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    state
        .lock()
        .expect("fake state lock")
        .calls
        .push(format!("POST /api/session/{id}/model {}", body_text(&body)));
    Ok(Json(json!({ "data": {} })))
}

async fn fake_session_prompt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let fail = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!(
            "POST /api/session/{id}/prompt {}",
            body_text(&body)
        ));
        st.fail_prompt
    };
    if fail {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "prompt boom" })),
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
        st.interrupted.push(id.clone());
        st.active.remove(&id);
    }
    Ok(Json(json!({ "data": {} })))
}

async fn fake_delete_session(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!("DELETE /api/session/{id}"));
        st.deleted.push(id.clone());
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

async fn fake_session_list(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    state
        .lock()
        .expect("fake state lock")
        .calls
        .push("GET /api/session ".to_owned());
    Ok(Json(json!({ "data": [] })))
}

async fn fake_session_messages(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let st = state.lock().expect("fake state lock");
    if params.get("type").map(String::as_str) == Some("shell") {
        let mut shells: Vec<Value> = st
            .shells
            .iter()
            .filter(|record| record.session_id == id)
            .map(shell_message_json)
            .collect();
        if params.get("order").map(String::as_str) == Some("desc") {
            shells.reverse();
        }
        return Ok(Json(json!({ "data": shells })));
    }
    if params.contains_key("type") {
        return Ok(Json(json!({ "data": [] })));
    }
    let items = st.messages.get(&id).cloned().unwrap_or_else(|| {
        json!([
            { "role": "user", "content": [{ "type": "text", "text": "work" }] },
            { "role": "assistant", "content": [{ "type": "text", "text": "All done." }] }
        ])
    });
    Ok(Json(json!({ "data": items })))
}

async fn fake_session_shell(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    let value: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    let command = value
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let (cwd, started_ms) = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!("POST /api/session/{id}/shell {raw}"));
        st.shell_counter += 1;
        (
            st.session_dirs
                .get(&id)
                .cloned()
                .unwrap_or_else(|| st.project_dir.display().to_string()),
            now_ms(),
        )
    };
    let tools = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tools");
    let path = match std::env::var("PATH") {
        Ok(existing) if !existing.is_empty() => format!("{}:{existing}", tools.display()),
        _ => tools.display().to_string(),
    };
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c")
        .arg(&command)
        .current_dir(&cwd)
        .env("PATH", path)
        .kill_on_drop(true);
    let (status, exit, output) =
        match tokio::time::timeout(std::time::Duration::from_secs(30), cmd.output()).await {
            Ok(Ok(out)) => {
                let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
                let stderr = String::from_utf8_lossy(&out.stderr);
                if !stderr.is_empty() {
                    if !combined.is_empty() && !combined.ends_with('\n') {
                        combined.push('\n');
                    }
                    combined.push_str(&stderr);
                }
                (
                    "exited".to_owned(),
                    Some(out.status.code().unwrap_or(1) as i64),
                    combined,
                )
            }
            Ok(Err(err)) => ("exited".to_owned(), Some(1), err.to_string()),
            Err(_) => ("timeout".to_owned(), None, String::new()),
        };
    let mut st = state.lock().expect("fake state lock");
    let shell_counter = st.shell_counter;
    let record = FakeShellRecord {
        id: format!("sh_{shell_counter}"),
        message_id: format!("msg_shell_{shell_counter}"),
        session_id: id,
        command,
        status,
        exit,
        output,
        started_ms,
    };
    st.shells.push(record);
    Ok(StatusCode::NO_CONTENT)
}

async fn fake_empty_data(
    State(_state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!({ "data": [] })))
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

async fn spawn_fake_opencode(
    project_dir: &Path,
    worktree_root: &Path,
) -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        calls: Vec::new(),
        active: HashSet::new(),
        session_counter: 0,
        shell_counter: 0,
        session_dirs: HashMap::new(),
        shells: Vec::new(),
        created_sessions: Vec::new(),
        fail_prompt: false,
        project_dir: project_dir.to_path_buf(),
        worktree_root: worktree_root.to_path_buf(),
        project_list: json!([]),
        messages: HashMap::new(),
        interrupted: Vec::new(),
        deleted: Vec::new(),
    }));
    let app = Router::new()
        .route("/api/worktree", post(fake_worktree))
        .route("/api/session", post(fake_create_session))
        .route("/api/session", get(fake_session_list))
        .route("/api/session/active", get(fake_session_active))
        .route("/api/session/{id}", delete(fake_delete_session))
        .route("/api/session/{id}/agent", post(fake_session_agent))
        .route("/api/session/{id}/model", post(fake_session_model))
        .route("/api/session/{id}/prompt", post(fake_session_prompt))
        .route("/api/session/{id}/shell", post(fake_session_shell))
        .route("/api/session/{id}/interrupt", post(fake_session_interrupt))
        .route("/api/session/{id}/message", get(fake_session_messages))
        .route("/api/session/{id}/form", get(fake_empty_data))
        .route("/api/session/{id}/permission", get(fake_empty_data))
        .route("/api/permission/request", get(fake_empty_data))
        .route("/api/form", get(fake_empty_data))
        .route("/api/question/request", get(fake_empty_data))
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
        Some(payload) => Body::from(serde_json::to_string(payload).expect("payload serializes")),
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

async fn put_json(
    app: Router,
    uri: &str,
    payload: &Value,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "PUT", uri, cookie, Some(payload)).await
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
    db_url: String,
    main_dir: PathBuf,
    project_id: String,
    fake: Arc<Mutex<FakeState>>,
}

async fn setup() -> Setup {
    setup_with_bridge(opencode_board::HostBridgeMode::Local).await
}

async fn setup_with_bridge(host_bridge: opencode_board::HostBridgeMode) -> Setup {
    let root = temp_project_root();
    let db_url = temp_database_url();
    let main_dir = root.join("repo");
    make_git_project(&main_dir);
    let main_dir = std::fs::canonicalize(&main_dir).expect("canonicalize repo");
    let worktree_root = root.join("worktrees");
    let (fake_url, fake) = spawn_fake_opencode(&main_dir, &worktree_root).await;
    {
        let mut st = fake.lock().expect("fake state lock");
        st.project_list = json!([
            { "id": "oc-1", "canonical": main_dir.display().to_string() }
        ]);
    }

    let mut config = Config::for_test(&db_url);
    config.host_bridge = host_bridge;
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
    assert_eq!(status, StatusCode::CREATED, "bootstrap: {body}");
    let cookie = session_cookie_pair(&headers);

    let (status, _h, body) =
        post_json(app.clone(), "/api/projects/sync", &json!({}), Some(&cookie)).await;
    assert_eq!(status, StatusCode::OK, "sync: {body}");

    let (status, _h, projects) = get_json(app.clone(), "/api/projects", Some(&cookie)).await;
    assert_eq!(status, StatusCode::OK, "list projects: {projects}");
    let project_id = projects
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|p| p["directory"].as_str() == Some(main_dir.display().to_string().as_str()))
        })
        .and_then(|p| p["id"].as_str())
        .unwrap_or_else(|| panic!("synced project missing: {projects}"))
        .to_owned();

    let s = Setup {
        app,
        cookie,
        db_url,
        main_dir,
        project_id,
        fake,
    };
    enable_ticket_branch(&s).await;
    s
}

/// Configure the project to check out `board/{card_id8}` on dispatch, the
/// branch template that collided with prior attempt worktrees.
async fn enable_ticket_branch(s: &Setup) {
    let (status, _h, body) = put_json(
        s.app.clone(),
        &format!("/api/projects/{}/settings", s.project_id),
        &json!({
            "ticket_start": {
                "worktree": "opencode",
                "branch": "ticket",
                "branch_template": "board/{card_id8}",
                "prompt": "commit"
            }
        }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "settings: {body}");
}

async fn create_ready_card(s: &Setup, title: &str) -> String {
    let (status, _h, card) = post_json(
        s.app.clone(),
        "/api/cards",
        &json!({ "project_id": s.project_id, "title": title, "description": "do it" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create card: {card}");
    let card_id = card["id"].as_str().expect("card id").to_owned();
    let (status, _h, body) = patch_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "list_kind": "ready" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "move to ready: {body}");
    card_id
}

async fn fetch_card(s: &Setup, card_id: &str) -> Value {
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "get card: {body}");
    body
}

async fn tick(s: &Setup) -> Value {
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/coordinator/tick",
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "tick: {body}");
    body
}

async fn comments_text(s: &Setup, card_id: &str) -> String {
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/comments"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "comments: {body}");
    body.as_array()
        .expect("comments array")
        .iter()
        .filter_map(|c| c["body"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

async fn unrevoked_token_count(s: &Setup, card_id: &str) -> i64 {
    let pool = sqlx::SqlitePool::connect(&s.db_url)
        .await
        .expect("test db should connect");
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM api_tokens WHERE card_id = ? AND revoked_at IS NULL",
    )
    .bind(card_id)
    .fetch_one(&pool)
    .await
    .expect("token count query");
    pool.close().await;
    count
}

fn set_fail_prompt(s: &Setup, fail: bool) {
    s.fake.lock().expect("fake state lock").fail_prompt = fail;
}

async fn interrupt_card(s: &Setup, card_id: &str) {
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/interrupt"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "interrupt: {body}");
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// RED: a failed attempt left `task-<id8>-a0` holding `board/<id8>`.
/// Retrying from Blocked must not fail with
/// `fatal: 'board/<id8>' is already used by worktree at ...-a0`: the stale
/// attempt worktree is detached/removed first, the retry dispatches, and
/// `board/<id8>` is checked out in exactly one worktree (no `-2` suffix).
#[tokio::test]
async fn retry_after_failed_attempt_frees_ticket_branch_from_prior_worktree() {
    let s = setup().await;
    let card_id = create_ready_card(&s, "Retry after failed attempt").await;
    let branch = ticket_branch(&card_id);

    set_fail_prompt(&s, true);
    let tick1 = tick(&s).await;
    assert_eq!(
        tick1["failed"],
        json!(1),
        "first dispatch should fail: {tick1}"
    );
    let blocked = fetch_card(&s, &card_id).await;
    assert_eq!(blocked["list_kind"], json!("blocked"), "card: {blocked}");
    assert_eq!(
        blocked["attempts"],
        json!(0),
        "failed dispatch keeps attempts: {blocked}"
    );
    let first_dir = blocked["worktree_dir"].as_str().map(str::to_owned);
    // The failed attempt may or may not have recorded worktree_dir; find the
    // real attempt-0 worktree from git either way.
    let owners = worktrees_checking_out(&s.main_dir, &branch);
    assert_eq!(
        owners.len(),
        1,
        "precondition: failed attempt holds {branch} in one worktree: {:?} (card {blocked})",
        worktree_entries(&s.main_dir)
    );
    let prior_dir = owners[0].clone();
    assert!(
        worktree_name_of(&prior_dir).starts_with(&format!("task-{}-", &card_id[..8])),
        "prior worktree should be card-named: {prior_dir}"
    );
    if let Some(dir) = &first_dir {
        assert_eq!(
            dir, &prior_dir,
            "card worktree_dir should name the attempt worktree"
        );
    }

    // Failed dispatch must clean up the abandoned session and token.
    let first_session = format!("ses_{}", 1);
    {
        let st = s.fake.lock().expect("fake state lock");
        assert!(
            st.deleted.contains(&first_session) || st.interrupted.contains(&first_session),
            "abandoned dispatch session {first_session} must be cleaned up: interrupted={:?} deleted={:?}",
            st.interrupted,
            st.deleted
        );
    }
    assert_eq!(
        unrevoked_token_count(&s, &card_id).await,
        0,
        "failed dispatch must revoke its minted card token"
    );

    set_fail_prompt(&s, false);
    let (status, _h, retried) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/retry"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "retry: {retried}");

    let tick2 = tick(&s).await;
    assert_eq!(
        tick2["dispatched"],
        json!(1),
        "retry dispatch must be branch-safe and succeed, got tick: {tick2} card: {}",
        fetch_card(&s, &card_id).await
    );
    assert_eq!(tick2["failed"], json!(0), "no dispatch failure: {tick2}");

    let card = fetch_card(&s, &card_id).await;
    assert_eq!(
        card["list_kind"],
        json!("ready"),
        "card pending acceptance: {card}"
    );
    let new_dir = card["worktree_dir"]
        .as_str()
        .expect("new worktree_dir")
        .to_owned();
    assert_ne!(
        new_dir, prior_dir,
        "retry must use a fresh attempt worktree"
    );
    assert_eq!(
        worktree_name_of(&new_dir),
        format!("task-{}-a1", &card_id[..8]),
        "attempt name should be deterministic and claim/attempt-derived"
    );
    let owners = worktrees_checking_out(&s.main_dir, &branch);
    assert_eq!(
        owners,
        vec![new_dir.clone()],
        "ticket branch must be checked out in exactly the new worktree; entries: {:?}",
        worktree_entries(&s.main_dir)
    );
    assert!(
        !worktree_entries(&s.main_dir)
            .iter()
            .any(|(path, _)| worktree_name_of(path).ends_with("-2")),
        "OpenCode must not create a colliding `-2` suffix: {:?}",
        worktree_entries(&s.main_dir)
    );
}

/// RED: a successful attempt-0 worktree is left dirty, then the card is
/// interrupted and redispatched. The dirty worktree must be preserved and
/// described (files + path) on the card, freed from the ticket branch, and
/// the new attempt must successfully check out `board/<id8>`.
#[tokio::test]
async fn dirty_prior_attempt_worktree_is_preserved_detached_and_described() {
    let s = setup().await;
    let card_id = create_ready_card(&s, "Dirty prior worktree").await;
    let branch = ticket_branch(&card_id);

    let tick1 = tick(&s).await;
    assert_eq!(tick1["dispatched"], json!(1), "first dispatch: {tick1}");
    let first = fetch_card(&s, &card_id).await;
    let prior_dir = first["worktree_dir"]
        .as_str()
        .expect("attempt 0 worktree")
        .to_owned();
    assert_eq!(
        run_git(
            Path::new(&prior_dir),
            &["rev-parse", "--abbrev-ref", "HEAD"]
        )
        .trim(),
        branch,
        "attempt 0 should hold the ticket branch"
    );
    std::fs::write(Path::new(&prior_dir).join("orphan.txt"), "uncommitted\n")
        .expect("dirty the prior worktree");

    interrupt_card(&s, &card_id).await;
    let tick2 = tick(&s).await;
    assert_eq!(
        tick2["dispatched"],
        json!(1),
        "redispatch over a dirty prior worktree must succeed, got: {tick2}"
    );

    let card = fetch_card(&s, &card_id).await;
    let new_dir = card["worktree_dir"]
        .as_str()
        .expect("attempt 1 worktree")
        .to_owned();
    assert_ne!(new_dir, prior_dir);

    assert!(
        Path::new(&prior_dir).join("orphan.txt").exists(),
        "dirty prior worktree and its uncommitted file must be preserved"
    );
    let prior_head = run_git(
        Path::new(&prior_dir),
        &["rev-parse", "--abbrev-ref", "HEAD"],
    );
    assert_ne!(
        prior_head.trim(),
        branch,
        "dirty prior worktree must be detached from {branch} so the new attempt can own it"
    );
    assert_eq!(
        worktrees_checking_out(&s.main_dir, &branch),
        vec![new_dir.clone()],
        "ticket branch must be checked out in exactly the new worktree: {:?}",
        worktree_entries(&s.main_dir)
    );

    let comments = comments_text(&s, &card_id).await;
    assert!(
        comments.contains("orphan.txt"),
        "rescue comment must name the dirty file, got:\n{comments}"
    );
    assert!(
        comments.contains(&prior_dir),
        "rescue comment must name the prior worktree path {prior_dir}, got:\n{comments}"
    );
    assert!(
        comments.contains(&branch),
        "rescue comment should name the branch it was detached from, got:\n{comments}"
    );
}

/// RED: Blocked -> Ready recovery when an auto-suffixed duplicate
/// `task-<id8>-a0-2` worktree exists alongside the prior attempt worktree.
/// The clean duplicate is removed, a dirty duplicate is preserved and
/// described, and the next deterministic attempt checks out `board/<id8>`
/// exactly once.
#[tokio::test]
async fn blocked_to_ready_recovery_handles_suffixed_duplicate_worktrees() {
    let s = setup().await;
    let card_id = create_ready_card(&s, "Duplicate suffixed worktree").await;
    let branch = ticket_branch(&card_id);
    let short = &card_id[..8];

    set_fail_prompt(&s, true);
    let tick1 = tick(&s).await;
    assert_eq!(tick1["failed"], json!(1), "first dispatch fails: {tick1}");
    let prior_dir = worktrees_checking_out(&s.main_dir, &branch)[0].clone();

    // Simulate OpenCode's auto-suffixed `-2` duplicate dir. One dirty
    // suffixed duplicate must be preserved, one clean suffixed duplicate
    // must be cleaned up.
    let clean_dup = s
        .main_dir
        .parent()
        .expect("root")
        .join("worktrees")
        .join(format!("task-{short}-a0-2"));
    run_git(
        &s.main_dir,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            &clean_dup.display().to_string(),
        ],
    );
    let dirty_dup = s
        .main_dir
        .parent()
        .expect("root")
        .join("worktrees")
        .join(format!("task-{short}-a0-3"));
    run_git(
        &s.main_dir,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            &dirty_dup.display().to_string(),
        ],
    );
    std::fs::write(dirty_dup.join("duplicate-orphan.txt"), "keep me\n")
        .expect("dirty duplicate worktree");

    // Recover via the manual Blocked -> Ready drag path.
    let (status, _h, moved) = patch_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "list_kind": "ready" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "blocked -> ready: {moved}");

    set_fail_prompt(&s, false);
    let tick2 = tick(&s).await;
    assert_eq!(
        tick2["dispatched"],
        json!(1),
        "Blocked -> Ready recovery must succeed, got tick: {tick2} card: {}",
        fetch_card(&s, &card_id).await
    );

    let card = fetch_card(&s, &card_id).await;
    let new_dir = card["worktree_dir"]
        .as_str()
        .expect("new worktree")
        .to_owned();
    assert_ne!(new_dir, prior_dir);
    assert_eq!(
        worktrees_checking_out(&s.main_dir, &branch),
        vec![new_dir],
        "ticket branch must be checked out once after recovery: {:?}",
        worktree_entries(&s.main_dir)
    );
    assert!(
        !clean_dup.exists(),
        "clean auto-suffixed duplicate worktree must be removed: {}",
        clean_dup.display()
    );
    assert!(
        dirty_dup.join("duplicate-orphan.txt").exists(),
        "dirty suffixed duplicate worktree must be preserved"
    );
    let comments = comments_text(&s, &card_id).await;
    assert!(
        comments.contains("duplicate-orphan.txt")
            && comments.contains(&dirty_dup.display().to_string()),
        "rescue comment must describe the dirty duplicate, got:\n{comments}"
    );
}

/// RED/idempotency: repeated retry cycles keep exactly one worktree on the
/// ticket branch, use monotonically increasing deterministic attempt names,
/// and every failed attempt's session/token is cleaned up.
#[tokio::test]
async fn repeated_retries_keep_single_ticket_branch_owner_and_clean_abandoned_attempts() {
    let s = setup().await;
    let card_id = create_ready_card(&s, "Repeated retries").await;
    let branch = ticket_branch(&card_id);
    let short = &card_id[..8];

    let tick1 = tick(&s).await;
    assert_eq!(tick1["dispatched"], json!(1), "attempt 0: {tick1}");
    interrupt_card(&s, &card_id).await;
    let tick2 = tick(&s).await;
    assert_eq!(tick2["dispatched"], json!(1), "attempt 1: {tick2}");
    assert_eq!(
        worktree_name_of(
            fetch_card(&s, &card_id).await["worktree_dir"]
                .as_str()
                .expect("worktree")
        ),
        format!("task-{short}-a1")
    );
    interrupt_card(&s, &card_id).await;

    // Fail the next dispatch attempt after its worktree/branch were created.
    set_fail_prompt(&s, true);
    let tick3 = tick(&s).await;
    assert_eq!(tick3["failed"], json!(1), "attempt 2 fails: {tick3}");
    assert_eq!(
        worktrees_checking_out(&s.main_dir, &branch).len(),
        1,
        "failed attempt must not duplicate branch checkout: {:?}",
        worktree_entries(&s.main_dir)
    );
    assert_eq!(
        unrevoked_token_count(&s, &card_id).await,
        0,
        "failed attempt token must be revoked"
    );

    set_fail_prompt(&s, false);
    let (status, _h, retried) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/retry"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "retry: {retried}");
    let tick4 = tick(&s).await;
    assert_eq!(tick4["dispatched"], json!(1), "attempt 3: {tick4}");
    let card = fetch_card(&s, &card_id).await;
    let new_dir = card["worktree_dir"].as_str().expect("worktree").to_owned();
    assert_eq!(
        worktree_name_of(&new_dir),
        format!("task-{short}-a3"),
        "attempt index must advance past every existing/failed attempt"
    );
    assert_eq!(
        worktrees_checking_out(&s.main_dir, &branch),
        vec![new_dir],
        "ticket branch checked out exactly once: {:?}",
        worktree_entries(&s.main_dir)
    );
}

/// The branch-safe retry path must also work in the production mountless
/// `HostBridgeMode::Opencode` mode, where worktree inspection/detach/remove
/// go through `board host-op git`.
#[tokio::test]
async fn retry_branch_safety_works_over_opencode_host_bridge() {
    let s = setup_with_bridge(opencode_board::HostBridgeMode::Opencode).await;
    let card_id = create_ready_card(&s, "Retry over opencode bridge").await;
    let branch = ticket_branch(&card_id);
    let short = &card_id[..8];

    let tick1 = tick(&s).await;
    assert_eq!(tick1["dispatched"], json!(1), "attempt 0: {tick1}");
    let prior_dir = worktrees_checking_out(&s.main_dir, &branch)[0].clone();
    std::fs::write(Path::new(&prior_dir).join("bridge-orphan.txt"), "keep\n")
        .expect("dirty prior worktree");

    interrupt_card(&s, &card_id).await;
    let tick2 = tick(&s).await;
    assert_eq!(
        tick2["dispatched"],
        json!(1),
        "branch-safe retry over host bridge must succeed, got: {tick2} card: {}",
        fetch_card(&s, &card_id).await
    );
    let card = fetch_card(&s, &card_id).await;
    let new_dir = card["worktree_dir"].as_str().expect("worktree").to_owned();
    assert_eq!(worktree_name_of(&new_dir), format!("task-{short}-a1"));
    assert_eq!(
        worktrees_checking_out(&s.main_dir, &branch),
        vec![new_dir],
        "ticket branch checked out exactly once: {:?}",
        worktree_entries(&s.main_dir)
    );
    assert!(Path::new(&prior_dir).join("bridge-orphan.txt").exists());
    let comments = comments_text(&s, &card_id).await;
    assert!(
        comments.contains("bridge-orphan.txt"),
        "comments:\n{comments}"
    );
    assert!(comments.contains(&prior_dir), "comments:\n{comments}");
}

/// Docs guard: the operator documentation must describe the branch-safe
/// retry/redispatch contract and deterministic attempt naming.
#[test]
fn readme_documents_branch_safe_dispatch_retry() {
    let readme = include_str!("../README.md");
    for needle in [
        "task-<card_id8>-a<N>",
        "task-<card_id8>-a<N>-2",
        "git worktree list --porcelain",
        "board/<card_id8>",
        "interrupted/deleted",
        "card-scoped token revoked",
    ] {
        assert!(
            readme.contains(needle),
            "README.md must document `{needle}` for branch-safe dispatch retry"
        );
    }
}
