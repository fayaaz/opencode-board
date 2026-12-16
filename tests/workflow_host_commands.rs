//! Host-side workflow command execution through the real OpenCode v2.4.5
//! session shell API.
//!
//! Board workflow shell commands (`pre_worktree_command`,
//! `pre_landing_command`, landing `test_commands`, `custom_command` /
//! `pr_command`, `post_landing_command`) are executed via
//! `POST /api/session/{id}/shell` with body `{id?, command}` only (runs in
//! the session working directory, returns 204 No Content). The outcome is
//! read from the session shell message / `GET /api/shell/{id}` +
//! `/api/shell/{id}/output`; never by the board container's `sh -c`.

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tower::ServiceExt;
use uuid::Uuid;

#[path = "support/host_ops.rs"]
mod host_ops;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-workflow-host-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-workflow-host-root-{}",
        Uuid::new_v4()
    ));
    std::fs::create_dir_all(&root).expect("temp root");
    std::fs::canonicalize(&root).expect("canonicalize root")
}

fn git_ok(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Test User")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test User")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?} in {} failed: {}\n{}",
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn write_commit(dir: &Path, file: &str, content: &str, message: &str) {
    std::fs::write(dir.join(file), content).expect("write file");
    git_ok(dir, &["add", file]);
    git_ok(dir, &["commit", "-m", message]);
}

#[derive(Clone, Debug)]
struct ShellCall {
    session_id: String,
    shell_id: String,
    command: String,
    /// Effective working directory of the target session when the shell ran.
    cwd: String,
    raw: String,
    accepted_body: bool,
}

#[derive(Clone, Debug)]
struct FakeShellRecord {
    id: String,
    message_id: String,
    session_id: String,
    command: String,
    cwd: String,
    status: String,
    exit: Option<i64>,
    output: String,
    started_ms: i64,
}

#[derive(Default)]
struct FakeState {
    prompts: Vec<(String, String)>,
    shell_calls: Vec<ShellCall>,
    shell_counter: usize,
    shells: HashMap<String, FakeShellRecord>,
    shell_order: Vec<String>,
    sessions: usize,
    session_dirs: HashMap<String, String>,
    active: HashSet<String>,
    worktree_dir: String,
    project_list: Value,
    session_list: Value,
    created_session_directories: Vec<String>,
    /// When true, the fake shell stays `running` forever (the board-side
    /// configured timeout must fire; simulates a hung host command).
    manual_workflow: bool,
    /// When true, report a real `timeout` shell status.
    shell_timed_out: bool,
    /// When true, the fake shell endpoint returns 404 (older OpenCode without
    /// the session shell API).
    shell_route_missing: bool,
    /// When true, report a successful result without running the shell command
    /// (proves the board process itself never executes it).
    skip_workflow_shell: bool,
    interrupted: Vec<String>,
    deleted: Vec<String>,
    moved_sessions: Vec<(String, String)>,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn session_directory(st: &mut FakeState, id: &str) -> String {
    if let Some(directory) = st.session_dirs.get(id) {
        return directory.clone();
    }
    let directory = st.worktree_dir.clone();
    st.session_dirs.insert(id.to_owned(), directory.clone());
    directory
}

fn shell_message_json(record: &FakeShellRecord) -> Value {
    let output_len = record.output.len();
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
            "cursor": output_len,
            "size": output_len,
            "truncated": false,
        }
    })
}

fn shell_info_json(record: &FakeShellRecord) -> Value {
    let mut info = json!({
        "id": record.id,
        "status": record.status,
        "command": record.command,
        "cwd": record.cwd,
        "shell": "bash",
        "file": format!("/tmp/{}.out", record.id),
        "metadata": {},
        "time": { "started": record.started_ms as f64 },
    });
    if let Some(exit) = record.exit {
        info["exit"] = json!(exit);
    }
    info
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

async fn fake_create_session(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    let directory = serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|value| {
            value
                .get("location")
                .and_then(|loc| loc.get("directory"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let mut st = state.lock().expect("fake lock");
    st.sessions += 1;
    st.created_session_directories.push(directory.clone());
    let id = format!("wf_ses_{}", st.sessions);
    st.session_dirs.insert(id.clone(), directory);
    st.active.insert(id.clone());
    Ok(Json(json!({ "data": { "id": id, "projectID": "oc-1" } })))
}

async fn fake_session_agent(
    State(_state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
    _body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!({ "data": {} })))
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
    let mut body_error = None;
    match value.as_object() {
        None => body_error = Some("request body must be a JSON object".to_owned()),
        Some(obj) => {
            if let Some(extra) = obj
                .keys()
                .find(|key| !matches!(key.as_str(), "id" | "command"))
            {
                body_error = Some(format!(
                    "InvalidRequestError: unexpected property `{extra}` (additionalProperties: false)"
                ));
            } else if obj
                .get("command")
                .and_then(Value::as_str)
                .map_or(true, str::is_empty)
            {
                body_error =
                    Some("InvalidRequestError: required property `command` is missing".to_owned());
            }
        }
    }

    let is_host_operation = host_ops::parse_host_op_command(&command).is_some();
    let (route_missing, session_cwd, manual, timed_out_override, skip_shell) = {
        let mut st = state.lock().expect("fake lock");
        let session_cwd = session_directory(&mut st, &id);
        if !is_host_operation {
            st.shell_counter += 1;
            let shell_counter = st.shell_counter;
            let shell_id = format!("sh_{shell_counter}");
            st.shell_calls.push(ShellCall {
                session_id: id.clone(),
                shell_id: shell_id.clone(),
                command: command.clone(),
                cwd: session_cwd.clone(),
                raw: raw.clone(),
                accepted_body: body_error.is_none(),
            });
        }
        let route_missing = st.shell_route_missing;
        let manual = !is_host_operation && st.manual_workflow;
        let timed_out_override = !is_host_operation && st.shell_timed_out;
        let skip_shell = !is_host_operation && st.skip_workflow_shell;
        if route_missing {
            return Err((
                StatusCode::NOT_FOUND,
                Json(json!({ "_tag": "NotFound", "message": "shell endpoint not found" })),
            ));
        }
        if let Some(message) = body_error {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({ "_tag": "InvalidRequestError", "message": message })),
            ));
        }
        (
            route_missing,
            session_cwd,
            manual,
            timed_out_override,
            skip_shell,
        )
    };
    let _ = route_missing;

    let started_ms = now_ms();
    let (status, exit, output) = if manual {
        ("running".to_owned(), None, String::new())
    } else if timed_out_override {
        ("timeout".to_owned(), None, String::new())
    } else if skip_shell {
        (
            "exited".to_owned(),
            Some(0),
            "simulated host result".to_owned(),
        )
    } else {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c")
            .arg(&command)
            .current_dir(&session_cwd)
            .env("PATH", host_ops::shell_path_with_board_cli())
            .kill_on_drop(true);
        match tokio::time::timeout(Duration::from_secs(30), cmd.output()).await {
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
        }
    };

    let mut st = state.lock().expect("fake lock");
    let (shell_id, message_id) = if is_host_operation {
        let counter = st.shells.len() + 1;
        (format!("hostsh_{counter}"), format!("msg_hostsh_{counter}"))
    } else {
        let shell_counter = st.shell_counter;
        (
            format!("sh_{shell_counter}"),
            format!("msg_shell_{shell_counter}"),
        )
    };
    let record = FakeShellRecord {
        id: shell_id.clone(),
        message_id,
        session_id: id,
        command,
        cwd: session_cwd,
        status,
        exit,
        output,
        started_ms,
    };
    st.shell_order.push(shell_id.clone());
    st.shells.insert(shell_id, record);
    Ok(StatusCode::NO_CONTENT)
}

async fn fake_shell_get(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(shell_id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let st = state.lock().expect("fake lock");
    let Some(record) = st.shells.get(&shell_id) else {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({
                "_tag": "ShellNotFoundError",
                "id": shell_id,
                "message": "shell not found",
            })),
        ));
    };
    let directory = record.cwd.clone();
    Ok(Json(json!({
        "location": { "directory": directory },
        "data": shell_info_json(record),
    })))
}

async fn fake_shell_output(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(shell_id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let st = state.lock().expect("fake lock");
    let Some(record) = st.shells.get(&shell_id) else {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({
                "_tag": "ShellNotFoundError",
                "id": shell_id,
                "message": "shell not found",
            })),
        ));
    };
    let size = record.output.len();
    Ok(Json(json!({
        "location": { "directory": record.cwd },
        "data": {
            "output": record.output,
            "cursor": size,
            "size": size,
            "truncated": false,
        }
    })))
}

async fn fake_session_messages(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let st = state.lock().expect("fake lock");
    if params.get("type").is_some_and(|kind| kind != "shell") {
        return Ok(Json(json!({
            "data": [],
            "cursor": { "previous": null, "next": null }
        })));
    }
    let mut messages: Vec<Value> = st
        .shell_order
        .iter()
        .filter_map(|shell_id| st.shells.get(shell_id))
        .filter(|record| record.session_id == id)
        .map(shell_message_json)
        .collect();
    if params.get("order").map(String::as_str) == Some("desc") {
        messages.reverse();
    }
    Ok(Json(json!({
        "data": messages,
        "cursor": { "previous": null, "next": null }
    })))
}

fn parse_workflow_block(text: &str) -> Option<Value> {
    let marker = "```board-workflow";
    let start = text.find(marker)? + marker.len();
    let rest = &text[start..];
    let rest = rest
        .strip_prefix('\n')
        .or_else(|| rest.strip_prefix("\r\n"))
        .unwrap_or(rest);
    let end = rest.find("```")?;
    serde_json::from_str(rest[..end].trim()).ok()
}

async fn fake_session_prompt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    let text = serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|v| v.get("text").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default();
    let block = parse_workflow_block(&text);
    let is_host_operation = block
        .as_ref()
        .and_then(|b| b.get("kind"))
        .and_then(Value::as_str)
        == Some("host-operation");
    {
        let mut st = state.lock().expect("fake lock");
        st.prompts.push((id, text));
        if let Some(block) = block {
            if is_host_operation {
                tokio::spawn(async move {
                    host_ops::spawn_fake_host_operation(block).await;
                });
            }
        }
    }
    Ok(Json(json!({ "data": {} })))
}

async fn fake_session_move(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    let directory = serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|value| {
            value
                .get("directory")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let mut st = state.lock().expect("fake lock");
    st.moved_sessions.push((id.clone(), directory.clone()));
    st.session_dirs.insert(id, directory);
    Ok(Json(json!({ "data": {} })))
}

async fn fake_session_interrupt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mut st = state.lock().expect("fake lock");
    st.active.remove(&id);
    st.interrupted.push(id);
    Ok(Json(json!({ "data": {} })))
}

async fn fake_delete_session(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<StatusCode, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mut st = state.lock().expect("fake lock");
    st.active.remove(&id);
    st.deleted.push(id);
    Ok(StatusCode::NO_CONTENT)
}

async fn fake_worktree(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let dir = state.lock().expect("fake lock").worktree_dir.clone();
    Ok(Json(json!({ "directory": dir })))
}

async fn fake_active(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let st = state.lock().expect("fake lock");
    let mut map = serde_json::Map::new();
    for id in &st.active {
        map.insert(id.clone(), json!({ "type": "running" }));
    }
    Ok(Json(json!({ "data": Value::Object(map) })))
}

async fn fake_empty(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(state.lock().expect("fake lock").session_list.clone()))
}

async fn fake_project(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(state.lock().expect("fake lock").project_list.clone()))
}

async fn spawn_fake_opencode(worktree_dir: &str) -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        worktree_dir: worktree_dir.to_owned(),
        project_list: json!([]),
        session_list: json!({ "data": [] }),
        ..Default::default()
    }));
    let app = Router::new()
        .route("/api/worktree", post(fake_worktree))
        .route("/api/session", post(fake_create_session))
        .route("/api/session", get(fake_empty))
        .route("/api/session/active", get(fake_active))
        .route(
            "/api/session/{id}",
            axum::routing::delete(fake_delete_session),
        )
        .route("/api/session/{id}/agent", post(fake_session_agent))
        .route("/api/session/{id}/move", post(fake_session_move))
        .route("/api/session/{id}/prompt", post(fake_session_prompt))
        .route("/api/session/{id}/shell", post(fake_session_shell))
        .route("/api/session/{id}/message", get(fake_session_messages))
        .route("/api/session/{id}/interrupt", post(fake_session_interrupt))
        .route("/api/shell/{id}", get(fake_shell_get))
        .route("/api/shell/{id}/output", get(fake_shell_output))
        .route("/api/project", get(fake_project))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://127.0.0.1:{}", addr.port()), state)
}

struct Setup {
    app: Router,
    cookie: String,
    fake: Arc<Mutex<FakeState>>,
    db_url: String,
}

async fn bootstrap(root: PathBuf, worktree_dir: String, edit: impl FnOnce(&mut Config)) -> Setup {
    let (fake_url, fake) = spawn_fake_opencode(&worktree_dir).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind board");
    let board_addr = listener.local_addr().expect("board addr");
    let db_url = temp_database_url();
    let mut config = Config::for_test(&db_url);
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    config.project_roots = vec![root.clone()];
    config.board_url = Some(format!("http://127.0.0.1:{}", board_addr.port()));
    edit(&mut config);
    let app = build_app(config).await.expect("build app");
    let serve_app = app.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, serve_app).await;
    });
    let (status, headers, body) = post_json(
        app.clone(),
        "/api/auth/bootstrap",
        &json!({ "email": EMAIL, "name": NAME, "password": PASSWORD }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "bootstrap: {body}");
    let cookie = session_cookie_pair(&headers);
    Setup {
        app,
        cookie,
        fake,
        db_url,
    }
}

async fn send(app: Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = app.oneshot(request).await.expect("response");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes()
        .to_vec();
    (status, headers, bytes)
}

fn session_cookie_pair(headers: &HeaderMap) -> String {
    let raw = headers
        .get(header::SET_COOKIE)
        .expect("cookie")
        .to_str()
        .expect("utf8");
    raw.split(';')
        .map(str::trim)
        .find(|p| p.starts_with("session="))
        .expect("session cookie")
        .to_owned()
}

async fn request_json(
    app: Router,
    method: &str,
    uri: &str,
    cookie: Option<&str>,
    payload: Option<&Value>,
) -> (StatusCode, HeaderMap, Value) {
    let mut b = Request::builder().method(method).uri(uri);
    if payload.is_some() {
        b = b.header(header::CONTENT_TYPE, "application/json");
    }
    if let Some(c) = cookie {
        b = b.header(header::COOKIE, c);
    }
    let body = match payload {
        Some(p) => Body::from(serde_json::to_string(p).expect("json")),
        None => Body::empty(),
    };
    let (status, headers, bytes) = send(app, b.body(body).expect("request")).await;
    let v = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, v)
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

async fn create_synced_project(s: &Setup, dir: &Path) -> String {
    {
        let mut st = s.fake.lock().expect("fake lock");
        st.project_list = json!([{ "id": "oc-wf", "canonical": dir.display().to_string() }]);
    }
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/projects/sync",
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "sync: {body}");
    let (status, _h, projects) = get_json(s.app.clone(), "/api/projects", Some(&s.cookie)).await;
    assert_eq!(status, StatusCode::OK);
    projects
        .as_array()
        .expect("projects")
        .iter()
        .find(|p| p["directory"].as_str() == Some(dir.display().to_string().as_str()))
        .unwrap_or_else(|| panic!("project missing: {projects}"))["id"]
        .as_str()
        .expect("project id")
        .to_owned()
}

async fn create_ready_card(s: &Setup, project_id: &str, title: &str) -> String {
    let (status, _h, card) = post_json(
        s.app.clone(),
        "/api/cards",
        &json!({ "project_id": project_id, "title": title, "description": "test" }),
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
    assert_eq!(status, StatusCode::OK, "move ready: {body}");
    card_id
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

async fn comments_text(s: &Setup, card_id: &str) -> String {
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/comments"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    body.as_array()
        .expect("comments")
        .iter()
        .filter_map(|c| c["body"].as_str())
        .collect::<Vec<_>>()
        .join("\n---\n")
}

fn shell_calls(fake: &Arc<Mutex<FakeState>>) -> Vec<ShellCall> {
    fake.lock().expect("fake lock").shell_calls.clone()
}

fn assert_real_session_shell_body(call: &ShellCall) {
    let value: Value = serde_json::from_str(&call.raw)
        .unwrap_or_else(|err| panic!("shell request body must be JSON ({err}): {}", call.raw));
    let obj = value
        .as_object()
        .unwrap_or_else(|| panic!("shell request body must be an object: {}", call.raw));
    for key in obj.keys() {
        assert!(
            key == "command" || key == "id",
            "POST /api/session/{{sessionID}}/shell body must contain only `command` and \
             optional `id` (additionalProperties:false); got `{key}` in body {}",
            call.raw
        );
    }
    assert!(
        obj.get("command")
            .and_then(Value::as_str)
            .is_some_and(|command| !command.is_empty()),
        "session shell request must carry a non-empty command: {}",
        call.raw
    );
    assert!(
        call.accepted_body,
        "session shell request body was rejected by the real v2.4.5 fake: {}",
        call.raw
    );
}

fn assert_command_carries_env(call: &ShellCall, key: &str, value: &str, original: &str) {
    assert!(
        call.command.contains(key),
        "command must propagate `{key}` for session shell execution: {}",
        call.command
    );
    assert!(
        call.command.contains(value),
        "command must carry `{key}` value `{value}`: {}",
        call.command
    );
    assert!(
        call.command.contains(original),
        "original command `{original}` must remain intact: {}",
        call.command
    );
}

#[tokio::test]
async fn pre_worktree_command_is_sent_to_host_session_not_container_shell() {
    let root = temp_root();
    let main = root.join("repo");
    std::fs::create_dir_all(&main).expect("repo dir");
    git_ok(&main, &["init", "-b", "master"]);
    git_ok(&main, &["config", "user.email", "test@example.com"]);
    git_ok(&main, &["config", "user.name", "Test User"]);
    write_commit(&main, "base.txt", "base\n", "base");
    let main = std::fs::canonicalize(&main).expect("canonicalize");
    let worktree = root.join("wt").join("task-work");
    std::fs::create_dir_all(worktree.parent().unwrap()).expect("wt parent");
    git_ok(
        &main,
        &[
            "worktree",
            "add",
            "--detach",
            &worktree.display().to_string(),
        ],
    );

    let s = bootstrap(root.clone(), worktree.display().to_string(), |_| {}).await;
    s.fake.lock().expect("fake lock").skip_workflow_shell = true;
    let project_id = create_synced_project(&s, &main).await;
    let command = "printf host > pre-worktree-marker.txt";
    let (status, _h, body) = put_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        &json!({ "ticket_start": { "worktree": "none", "pre_worktree_command": command } }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "settings: {body}");
    let card_id = create_ready_card(&s, &project_id, "Pre worktree host command").await;

    let tick_body = tick(&s).await;
    assert_eq!(tick_body["dispatched"], json!(1), "tick: {tick_body}");
    let calls = shell_calls(&s.fake);
    assert_eq!(calls.len(), 1, "expected one session shell call: {calls:?}");
    let p = &calls[0];
    assert_real_session_shell_body(p);
    assert_command_carries_env(p, "BOARD_CARD_ID", &card_id, command);
    assert_command_carries_env(p, "BOARD_MAIN_DIR", &main.display().to_string(), command);
    assert_eq!(
        p.cwd,
        main.display().to_string(),
        "pre_worktree command must run in a session whose working directory is the main checkout"
    );
    assert!(
        !main.join("pre-worktree-marker.txt").exists(),
        "marker must not be created by the board process itself"
    );
    let comments = comments_text(&s, &card_id).await;
    assert!(
        comments.contains("Pre-worktree command succeeded"),
        "{comments}"
    );
    assert!(
        comments.contains(&format!("host session {}", p.session_id)),
        "pre-worktree comment should log the dedicated setup session: {comments}"
    );
    assert!(
        comments.contains(&p.shell_id),
        "shell id should be logged: {comments}"
    );
    let card = fetch_card(&s, &card_id).await;
    let implementer_session = card["session_id"].as_str().expect("implementer session id");
    assert_eq!(
        implementer_session, p.session_id,
        "the pre_worktree card-start session must turn into the implementer session (same id, no second session)"
    );
    {
        let st = s.fake.lock().expect("fake lock");
        assert_eq!(
            st.sessions, 1,
            "only one session should be created for card start with pre_worktree"
        );
    }
    assert_eq!(tick_body["dispatched"], json!(1), "tick: {tick_body}");
}

#[tokio::test]
async fn pre_worktree_failure_blocks_dispatch_with_structured_exit_and_tail() {
    let root = temp_root();
    let main = root.join("repo");
    std::fs::create_dir_all(&main).expect("repo dir");
    git_ok(&main, &["init", "-b", "master"]);
    git_ok(&main, &["config", "user.email", "test@example.com"]);
    git_ok(&main, &["config", "user.name", "Test User"]);
    write_commit(&main, "base.txt", "base\n", "base");
    let main = std::fs::canonicalize(&main).expect("canonicalize");
    let worktree = root.join("wt").join("task-work");
    std::fs::create_dir_all(worktree.parent().unwrap()).expect("wt parent");

    let s = bootstrap(root.clone(), worktree.display().to_string(), |_| {}).await;
    let project_id = create_synced_project(&s, &main).await;
    let command = "python3 -c \"print('P'*5000)\"; printf 'tail-marker\\n'; exit 7";
    let _ = put_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        &json!({ "ticket_start": { "worktree": "none", "pre_worktree_command": command } }),
        Some(&s.cookie),
    )
    .await;
    let card_id = create_ready_card(&s, &project_id, "Pre worktree failure").await;
    let body = tick(&s).await;
    assert_eq!(body["failed"], json!(1), "tick: {body}");
    assert_eq!(
        shell_calls(&s.fake).len(),
        1,
        "the command must go through the OpenCode session shell API"
    );
    let card = fetch_card(&s, &card_id).await;
    assert_eq!(card["list_kind"], json!("blocked"), "card: {card}");
    let err = card["last_error"].as_str().unwrap_or("").to_owned();
    assert!(err.contains("pre-worktree"), "{err}");
    assert!(
        err.contains("exit status: 7"),
        "structured exit status missing: {err}"
    );
    assert!(err.contains("tail-marker"), "tail marker missing: {err}");
    assert!(err.len() < 4000, "error should be bounded: {}", err.len());
}

#[tokio::test]
async fn shell_result_output_tail_is_truncated_and_keeps_card_start_session() {
    let root = temp_root();
    let main = root.join("repo");
    std::fs::create_dir_all(&main).expect("repo dir");
    git_ok(&main, &["init", "-b", "master"]);
    git_ok(&main, &["config", "user.email", "test@example.com"]);
    git_ok(&main, &["config", "user.name", "Test User"]);
    write_commit(&main, "base.txt", "base\n", "base");
    let main = std::fs::canonicalize(&main).expect("canonicalize");
    let worktree = root.join("wt").join("task-work");

    let s = bootstrap(root.clone(), worktree.display().to_string(), |_| {}).await;
    let project_id = create_synced_project(&s, &main).await;
    let command = "python3 -c \"print('a'*10000 + 'tail-marker')\"; printf 'err-marker\\n' >&2";
    let _ = put_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        &json!({ "ticket_start": { "worktree": "none", "pre_worktree_command": command } }),
        Some(&s.cookie),
    )
    .await;
    let card_id = create_ready_card(&s, &project_id, "Shell result tail").await;

    let tick_body = tick(&s).await;
    assert_eq!(tick_body["dispatched"], json!(1), "tick: {tick_body}");
    let calls = shell_calls(&s.fake);
    assert_eq!(calls.len(), 1, "expected one shell call: {calls:?}");
    let p = &calls[0];
    assert!(
        p.command.ends_with(command),
        "original command `{command}` must remain intact at the end of the shell command: {}",
        p.command
    );
    let comments = comments_text(&s, &card_id).await;
    assert!(
        comments.contains("tail-marker"),
        "tail marker should survive: {comments}"
    );
    assert!(
        comments.contains("err-marker"),
        "stderr should be included in the tail: {comments}"
    );
    assert!(
        comments.matches('a').count() <= 2100,
        "output tail must be truncated (~2000 chars): {} chars",
        comments.matches('a').count()
    );
    let card = fetch_card(&s, &card_id).await;
    assert_eq!(
        card["session_id"],
        json!(p.session_id),
        "successful card-start pre_worktree session must become the implementer session"
    );
    let st = s.fake.lock().expect("fake lock");
    assert!(
        !st.deleted.contains(&p.session_id) && !st.interrupted.contains(&p.session_id),
        "kept card-start/implementer session must not be cleaned up: deleted={:?} interrupted={:?}",
        st.deleted,
        st.interrupted
    );
}

#[tokio::test]
async fn pre_worktree_shell_timeout_blocks_dispatch_and_cleans_up_session() {
    let root = temp_root();
    let main = root.join("repo");
    std::fs::create_dir_all(&main).expect("repo dir");
    git_ok(&main, &["init", "-b", "master"]);
    git_ok(&main, &["config", "user.email", "test@example.com"]);
    git_ok(&main, &["config", "user.name", "Test User"]);
    write_commit(&main, "base.txt", "base\n", "base");
    let main = std::fs::canonicalize(&main).expect("canonicalize");
    let worktree = root.join("wt").join("task-work");

    let s = bootstrap(root.clone(), worktree.display().to_string(), |config| {
        config.pre_worktree_command_timeout_secs = 1;
    })
    .await;
    s.fake.lock().expect("fake lock").shell_timed_out = true;
    let project_id = create_synced_project(&s, &main).await;
    let _ = put_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        &json!({ "ticket_start": { "worktree": "none", "pre_worktree_command": "echo expired" } }),
        Some(&s.cookie),
    )
    .await;
    let card_id = create_ready_card(&s, &project_id, "Timed out shell").await;

    let tick_body = tick(&s).await;
    assert_eq!(tick_body["failed"], json!(1), "tick: {tick_body}");
    let calls = shell_calls(&s.fake);
    assert_eq!(calls.len(), 1, "expected one shell call: {calls:?}");
    assert_real_session_shell_body(&calls[0]);
    let card = fetch_card(&s, &card_id).await;
    assert_eq!(card["list_kind"], json!("blocked"), "card: {card}");
    let err = card["last_error"].as_str().unwrap_or("");
    assert!(
        err.contains("timed out"),
        "shell timeout should surface: {err}"
    );
    let st = s.fake.lock().expect("fake lock");
    assert!(
        st.deleted.contains(&calls[0].session_id) || st.interrupted.contains(&calls[0].session_id),
        "timed-out card-start session must be cleaned up: deleted={:?} interrupted={:?}",
        st.deleted,
        st.interrupted
    );
}

#[tokio::test]
async fn workflow_shell_api_missing_fails_closed_with_actionable_shell_api_error() {
    let root = temp_root();
    let main = root.join("repo");
    std::fs::create_dir_all(&main).expect("repo dir");
    git_ok(&main, &["init", "-b", "master"]);
    git_ok(&main, &["config", "user.email", "test@example.com"]);
    git_ok(&main, &["config", "user.name", "Test User"]);
    write_commit(&main, "base.txt", "base\n", "base");
    let main = std::fs::canonicalize(&main).expect("canonicalize");
    let worktree = root.join("wt").join("task-work");

    let s = bootstrap(root.clone(), worktree.display().to_string(), |_| {}).await;
    s.fake.lock().expect("fake lock").shell_route_missing = true;
    let project_id = create_synced_project(&s, &main).await;
    let _ = put_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        &json!({ "ticket_start": { "worktree": "none", "pre_worktree_command": "echo hi" } }),
        Some(&s.cookie),
    )
    .await;
    let card_id = create_ready_card(&s, &project_id, "Shell API missing").await;
    let body = tick(&s).await;
    assert_eq!(body["failed"], json!(1), "tick: {body}");
    let calls = shell_calls(&s.fake);
    assert_eq!(calls.len(), 1, "expected one shell call: {calls:?}");
    assert_real_session_shell_body(&calls[0]);
    let card = fetch_card(&s, &card_id).await;
    assert_eq!(card["list_kind"], json!("blocked"), "card: {card}");
    let err = card["last_error"].as_str().unwrap_or("");
    let lower = err.to_ascii_lowercase();
    assert!(
        lower.contains("shell") && (lower.contains("api") || lower.contains("/shell")),
        "error must be actionable about the OpenCode shell API: {err}"
    );
    assert!(
        lower.contains("version") || lower.contains("opencode"),
        "error must mention OpenCode/version: {err}"
    );
    assert!(!lower.contains("board_run_workflow_command"));
    assert!(!lower.contains("board_report_workflow_command"));
    assert!(!main.join("hi").exists());
}

#[tokio::test]
async fn landing_timeout_fails_closed_releases_lock_and_test_commands_run_in_order_with_env_and_cwd(
) {
    let root = temp_root();
    let main = root.join("repo");
    std::fs::create_dir_all(&main).expect("repo dir");
    git_ok(&main, &["init", "-b", "master"]);
    git_ok(&main, &["config", "user.email", "test@example.com"]);
    git_ok(&main, &["config", "user.name", "Test User"]);
    write_commit(&main, "base.txt", "base\n", "base");
    let main = std::fs::canonicalize(&main).expect("canonicalize");
    let worktree = root.join("wt").join("task-work");
    std::fs::create_dir_all(worktree.parent().unwrap()).expect("wt parent");
    git_ok(
        &main,
        &[
            "worktree",
            "add",
            "--detach",
            &worktree.display().to_string(),
        ],
    );

    let s = bootstrap(root.clone(), worktree.display().to_string(), |config| {
        config.landing_test_command_timeout_secs = 1;
        config.pre_landing_command_timeout_secs = 1;
    })
    .await;
    let project_id = create_synced_project(&s, &main).await;
    let (status, _h, card) = post_json(
        s.app.clone(),
        "/api/cards",
        &json!({ "project_id": project_id, "title": "Landing host commands", "description": "x" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "card: {card}");
    let card_id = card["id"].as_str().expect("card id").to_owned();
    // Commit work on the ticket branch in the worktree, record the worktree on
    // the card, and move the card to Review.
    git_ok(
        &worktree,
        &["checkout", "-b", &format!("board/{}", &card_id[..8])],
    );
    write_commit(&worktree, "feature.txt", "feature\n", "feature");
    {
        let pool = sqlx::SqlitePool::connect(&s.db_url)
            .await
            .expect("db connect");
        sqlx::query("UPDATE cards SET worktree_dir = ? WHERE id = ?")
            .bind(worktree.display().to_string())
            .bind(&card_id)
            .execute(&pool)
            .await
            .expect("set worktree");
        pool.close().await;
    }
    let _ = patch_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "list_kind": "review" }),
        Some(&s.cookie),
    )
    .await;

    // Manual host (never replies) -> test gate must time out, fail landing and
    // release the serialized landing lock.
    s.fake.lock().expect("fake lock").manual_workflow = true;
    let _ = put_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        &json!({
            "landing": {
                "strategy": "merge",
                "test_commands": ["true"]
            }
        }),
        Some(&s.cookie),
    )
    .await;
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/approve"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "approve: {body}");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        let card = fetch_card(&s, &card_id).await;
        if card["landing_status"].as_str() == Some("failed") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "landing did not time out: {card}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let comments = comments_text(&s, &card_id).await;
    assert!(
        comments.contains("timed out") || comments.contains("pre-landing-command"),
        "{comments}"
    );
    {
        let st = s.fake.lock().expect("fake lock");
        assert!(
            !st.interrupted.is_empty() || !st.deleted.is_empty(),
            "timed-out host workflow session must be interrupted/removed"
        );
    }

    // Now let the fake host execute: retry must succeed, proving the lock was
    // released, and commands must run in order with cwd/env preserved.
    s.fake.lock().expect("fake lock").manual_workflow = false;
    std::fs::create_dir_all(main.join("checks")).expect("checks dir");
    let _ = put_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        &json!({
            "landing": {
                "strategy": "merge",
                "test_commands": [
                    "printf '%s\\n' first >> order.txt",
                    "printf '%s\\n' second >> order.txt",
                    "printf '%s:%s\\n' \"$BOARD_CARD_ID\" \"$BOARD_MAIN_DIR\" > env-cwd.txt"
                ],
                "test_working_directory": "checks"
            }
        }),
        Some(&s.cookie),
    )
    .await;
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/approve"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "retry approve: {body}");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let card = fetch_card(&s, &card_id).await;
        if card["landing_status"].as_str() == Some("landed") {
            break;
        }
        if card["landing_status"].as_str() == Some("failed") {
            panic!(
                "retry landing failed: {card} comments: {}",
                comments_text(&s, &card_id).await
            );
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "landing did not finish: {card}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        std::fs::read_to_string(main.join("checks").join("order.txt")).unwrap_or_default(),
        "first\nsecond\n",
        "multiple test_commands must run in order in the configured cwd"
    );
    let env_text =
        std::fs::read_to_string(main.join("checks").join("env-cwd.txt")).unwrap_or_default();
    assert!(
        env_text.contains(&card_id),
        "BOARD_CARD_ID env missing: {env_text}"
    );
    assert!(
        env_text.contains(&main.display().to_string()),
        "BOARD_MAIN_DIR env missing: {env_text}"
    );
    let calls = shell_calls(&s.fake);
    assert!(calls.iter().any(|p| p.command.contains("first")));
    assert!(calls.iter().any(|p| p.command.contains("second")));
}

#[tokio::test]
async fn mark_done_only_runs_pre_and_post_hooks_host_side_in_order_and_skips_tests() {
    let root = temp_root();
    let main = root.join("repo");
    std::fs::create_dir_all(&main).expect("repo dir");
    git_ok(&main, &["init", "-b", "master"]);
    git_ok(&main, &["config", "user.email", "test@example.com"]);
    git_ok(&main, &["config", "user.name", "Test User"]);
    write_commit(&main, "base.txt", "base\n", "base");
    let main = std::fs::canonicalize(&main).expect("canonicalize");
    let worktree = root.join("wt").join("task-work");
    std::fs::create_dir_all(worktree.parent().unwrap()).expect("wt parent");
    git_ok(
        &main,
        &[
            "worktree",
            "add",
            "--detach",
            &worktree.display().to_string(),
        ],
    );

    let s = bootstrap(root.clone(), worktree.display().to_string(), |_| {}).await;
    let project_id = create_synced_project(&s, &main).await;
    let (status, _h, card) = post_json(
        s.app.clone(),
        "/api/cards",
        &json!({ "project_id": project_id, "title": "Mark done hooks", "description": "x" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "card: {card}");
    let card_id = card["id"].as_str().expect("card id").to_owned();
    {
        let pool = sqlx::SqlitePool::connect(&s.db_url)
            .await
            .expect("db connect");
        sqlx::query("UPDATE cards SET worktree_dir = ? WHERE id = ?")
            .bind(worktree.display().to_string())
            .bind(&card_id)
            .execute(&pool)
            .await
            .expect("set worktree");
        pool.close().await;
    }
    let _ = patch_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "list_kind": "review" }),
        Some(&s.cookie),
    )
    .await;
    let _ = put_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        &json!({
            "landing": {
                "strategy": "mark-done-only",
                "test_commands": ["printf bad > test-should-not-run.txt"],
                "pre_landing_command": "printf pre >> hooks.txt",
                "post_landing_command": "printf post >> hooks.txt"
            }
        }),
        Some(&s.cookie),
    )
    .await;
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/approve"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "approve: {body}");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        let card = fetch_card(&s, &card_id).await;
        if card["landing_status"].as_str() == Some("landed") {
            break;
        }
        if card["landing_status"].as_str() == Some("failed") {
            panic!(
                "mark-done-only failed: {card} {}",
                comments_text(&s, &card_id).await
            );
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "mark-done-only did not complete: {card}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        std::fs::read_to_string(main.join("hooks.txt")).unwrap_or_default(),
        "prepost",
        "pre and post landing hooks must run in order in the main checkout"
    );
    assert!(
        !main.join("test-should-not-run.txt").exists(),
        "mark-done-only must skip test commands"
    );
    let calls = shell_calls(&s.fake);
    assert_eq!(
        calls.len(),
        2,
        "expected pre + post host shell calls: {calls:?}"
    );
    assert_real_session_shell_body(&calls[0]);
    assert_real_session_shell_body(&calls[1]);
    assert_command_carries_env(
        &calls[0],
        "BOARD_CARD_ID",
        &card_id,
        "printf pre >> hooks.txt",
    );
    assert_eq!(calls[0].cwd, main.display().to_string());
    assert_command_carries_env(
        &calls[1],
        "BOARD_CARD_ID",
        &card_id,
        "printf post >> hooks.txt",
    );
    assert_command_carries_env(
        &calls[1],
        "BOARD_TICKET_WORKTREE",
        &worktree.display().to_string(),
        "printf post >> hooks.txt",
    );
    assert_eq!(calls[1].cwd, main.display().to_string());
}

#[test]
fn board_source_has_no_container_shell_for_workflow_commands() {
    let source = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lib.rs"))
        .expect("src/lib.rs readable");
    assert!(
        !source.contains("Command::new(\"sh\")"),
        "workflow commands must not be executed with sh -c in the board process"
    );
}

async fn prepare_landing_card(
    label: &str,
    card_session: Option<&str>,
    session_list: Value,
    settings: Value,
) -> (Setup, PathBuf, PathBuf, String, String) {
    let root = temp_root();
    let main = root.join("repo");
    std::fs::create_dir_all(&main).expect("repo dir");
    git_ok(&main, &["init", "-b", "master"]);
    git_ok(&main, &["config", "user.email", "test@example.com"]);
    git_ok(&main, &["config", "user.name", "Test User"]);
    write_commit(&main, "base.txt", "base\n", "base");
    let main = std::fs::canonicalize(&main).expect("canonicalize");
    let worktree = root.join("wt").join(format!("task-{label}"));
    std::fs::create_dir_all(worktree.parent().unwrap()).expect("wt parent");
    git_ok(
        &main,
        &[
            "worktree",
            "add",
            "--detach",
            &worktree.display().to_string(),
        ],
    );
    let s = bootstrap(root, worktree.display().to_string(), |_| {}).await;
    {
        let mut st = s.fake.lock().expect("fake lock");
        st.session_list = session_list;
    }
    let project_id = create_synced_project(&s, &main).await;
    let (status, _h, card) = post_json(
        s.app.clone(),
        "/api/cards",
        &json!({ "project_id": project_id, "title": label, "description": "x" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "card: {card}");
    let card_id = card["id"].as_str().expect("card id").to_owned();
    git_ok(
        &worktree,
        &["checkout", "-b", &format!("board/{}", &card_id[..8])],
    );
    write_commit(&worktree, "feature.txt", "feature\n", "feature");
    {
        let pool = sqlx::SqlitePool::connect(&s.db_url)
            .await
            .expect("db connect");
        sqlx::query("UPDATE cards SET worktree_dir = ?, session_id = ? WHERE id = ?")
            .bind(worktree.display().to_string())
            .bind(card_session)
            .bind(&card_id)
            .execute(&pool)
            .await
            .expect("set card session/worktree");
        pool.close().await;
    }
    let (status, _h, body) = patch_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "list_kind": "review" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "move review: {body}");
    let (status, _h, body) = put_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        &settings,
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "settings: {body}");
    (s, main, worktree, project_id, card_id)
}

async fn approve_and_wait_landed(s: &Setup, card_id: &str) -> Value {
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/approve"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "approve: {body}");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
    loop {
        let card = fetch_card(s, card_id).await;
        if card["landing_status"].as_str() == Some("landed") {
            return card;
        }
        if card["landing_status"].as_str() == Some("failed") {
            panic!(
                "landing failed: {card}\ncomments: {}",
                comments_text(s, card_id).await
            );
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "landing did not complete: {card}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn landing_reuses_usable_implementer_session_for_pre_tests_post_and_logs_it() {
    let existing = "implementer_ses_1";
    let (s, main, _worktree, _project_id, card_id) = prepare_landing_card(
        "reuse-session",
        Some(existing),
        json!({ "data": [{ "id": existing, "title": "Implementer", "archived": false }] }),
        json!({
            "landing": {
                "strategy": "merge",
                "test_commands": ["printf test > test-marker.txt"],
                "pre_landing_command": "printf pre >> hooks.txt",
                "post_landing_command": "printf post >> hooks.txt"
            }
        }),
    )
    .await;

    let landed = approve_and_wait_landed(&s, &card_id).await;
    assert_eq!(landed["list_kind"], json!("done"), "card: {landed}");
    assert_eq!(
        landed["session_id"],
        json!(existing),
        "implementer card session must remain recorded"
    );
    assert_eq!(
        std::fs::read_to_string(main.join("hooks.txt")).unwrap_or_default(),
        "prepost",
        "pre and post hooks run in order host-side"
    );
    assert!(
        main.join("feature.txt").exists(),
        "ticket work should land after host test passes"
    );
    let calls = shell_calls(&s.fake);
    assert_eq!(
        calls.len(),
        3,
        "expected pre/test/post shell calls: {calls:?}"
    );
    for p in &calls {
        assert_real_session_shell_body(p);
        assert_eq!(
            p.session_id, existing,
            "all landing commands should reuse the usable implementer session: {p:?}"
        );
    }
    // The real session shell has no cwd field: command cwd is reconciled by
    // moving the reused session to the required working directory.
    assert_eq!(calls[0].cwd, main.display().to_string());
    assert!(
        calls[1].cwd.contains(".board-landings"),
        "test command should run in a session whose working directory is the isolated landing \
         worktree: {}",
        calls[1].cwd
    );
    assert_eq!(calls[2].cwd, main.display().to_string());
    assert_command_carries_env(
        &calls[0],
        "BOARD_CARD_ID",
        &card_id,
        "printf pre >> hooks.txt",
    );
    assert_command_carries_env(
        &calls[1],
        "BOARD_CARD_ID",
        &card_id,
        "printf test > test-marker.txt",
    );
    assert_command_carries_env(
        &calls[2],
        "BOARD_CARD_ID",
        &card_id,
        "printf post >> hooks.txt",
    );
    let comments = comments_text(&s, &card_id).await;
    assert!(
        comments.contains(&format!("host session {existing} (implementer session)")),
        "landing steps should log the implementer session that executed each command: {comments}"
    );
    let st = s.fake.lock().expect("fake lock");
    assert_eq!(
        st.sessions, 0,
        "no short-lived session should be created when reusing"
    );
    assert!(
        !st.deleted.contains(&existing.to_string())
            && !st.interrupted.contains(&existing.to_string()),
        "reused implementer session must not be cleaned up: deleted={:?} interrupted={:?}",
        st.deleted,
        st.interrupted
    );
}

async fn run_fallback_scenario(kind: &str) -> (Vec<ShellCall>, Vec<String>, Vec<String>, String) {
    let (list, active) = match kind {
        "archived" => (
            json!({ "data": [{ "id": "impl_arch", "archived": true }] }),
            false,
        ),
        "deleted" => (json!({ "data": [] }), false),
        "busy" => (
            json!({ "data": [{ "id": "impl_busy", "archived": false }] }),
            true,
        ),
        other => panic!("unknown scenario {other}"),
    };
    let card_session = match kind {
        "archived" => "impl_arch",
        "deleted" => "impl_deleted",
        "busy" => "impl_busy",
        _ => unreachable!(),
    };
    let (s, main, _worktree, _project_id, card_id) = prepare_landing_card(
        &format!("fallback-{kind}"),
        Some(card_session),
        list,
        json!({
            "landing": {
                "strategy": "merge",
                "test_commands": ["printf ok > fallback-marker.txt"],
                "post_landing_command": "true"
            }
        }),
    )
    .await;
    if active {
        s.fake
            .lock()
            .expect("fake lock")
            .active
            .insert(card_session.to_owned());
    }
    let _landed = approve_and_wait_landed(&s, &card_id).await;
    let prompts = shell_calls(&s.fake);
    let comments = comments_text(&s, &card_id).await;
    let st = s.fake.lock().expect("fake lock");
    let created_sessions = st.sessions as usize;
    let deleted = st.deleted.clone();
    let interrupted = st.interrupted.clone();
    assert!(
        created_sessions >= 1,
        "{kind}: should create a short-lived host session"
    );
    assert!(
        prompts.iter().all(|p| p.session_id != card_session),
        "{kind}: must not reuse the unusable implementer session: {prompts:?}"
    );
    assert!(
        prompts
            .iter()
            .all(|p| deleted.contains(&p.session_id) || interrupted.contains(&p.session_id)),
        "{kind}: short-lived sessions should be cleaned up: prompts={prompts:?} deleted={deleted:?} interrupted={interrupted:?}"
    );
    assert!(
        comments.contains(&format!(
            "host session {} (short-lived session",
            prompts[0].session_id
        )),
        "{kind}: landing comment should log the short-lived fallback host session: {comments}"
    );
    let expected_reason = match kind {
        "busy" => "busy",
        "archived" => "archived",
        "deleted" => "missing or archived",
        _ => "",
    };
    assert!(
        comments.contains(expected_reason),
        "{kind}: landing comment should log the fallback reason ({expected_reason}): {comments}"
    );
    assert!(
        st.created_session_directories
            .iter()
            .all(|dir| dir == &main.display().to_string() || dir.contains(".board-landings")),
        "{kind}: short-lived fallback sessions should be created in main or the landing \
         worktree (matching the command cwd): {:?}",
        st.created_session_directories
    );
    assert!(
        prompts
            .iter()
            .all(|p| p.cwd == main.display().to_string() || p.cwd.contains(".board-landings")),
        "{kind}: every shell command must run in a session whose working directory matches the \
         requested cwd: {:?}",
        prompts
    );
    assert!(
        prompts
            .iter()
            .any(|p| p.command.contains("BOARD_CARD_ID") && p.cwd.contains(".board-landings")),
        "{kind}: landing test command must run in the landing-worktree session cwd with env \
         propagated via the command: {:?}",
        prompts
    );
    (prompts, deleted, interrupted, comments)
}

#[tokio::test]
async fn landing_falls_back_to_short_lived_session_when_implementer_archived_deleted_or_busy() {
    for kind in ["archived", "deleted", "busy"] {
        let (prompts, _deleted, _interrupted, _comments) = run_fallback_scenario(kind).await;
        assert!(!prompts.is_empty(), "{kind}: expected workflow prompts");
    }
}

#[tokio::test]
async fn pre_worktree_session_is_repointed_to_ticket_worktree_and_same_session_runs_implementer() {
    let root = temp_root();
    let main = root.join("repo");
    std::fs::create_dir_all(&main).expect("repo dir");
    git_ok(&main, &["init", "-b", "master"]);
    git_ok(&main, &["config", "user.email", "test@example.com"]);
    git_ok(&main, &["config", "user.name", "Test User"]);
    write_commit(&main, "base.txt", "base\n", "base");
    let main = std::fs::canonicalize(&main).expect("canonicalize");
    let worktree = root.join("wt").join("task-work");
    std::fs::create_dir_all(&worktree).expect("worktree dir");
    let worktree_str = worktree.display().to_string();

    let s = bootstrap(root.clone(), worktree_str.clone(), |_| {}).await;
    // Fake response shape from /api/worktree: board trusts the fake's directory.
    let project_id = {
        {
            let mut st = s.fake.lock().expect("fake lock");
            st.project_list = json!([{ "id": "oc-wf", "canonical": main.display().to_string() }]);
        }
        let (status, _h, body) = post_json(
            s.app.clone(),
            "/api/projects/sync",
            &json!({}),
            Some(&s.cookie),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "sync: {body}");
        let (status, _h, projects) =
            get_json(s.app.clone(), "/api/projects", Some(&s.cookie)).await;
        assert_eq!(status, StatusCode::OK);
        projects
            .as_array()
            .expect("projects")
            .iter()
            .find(|p| p["directory"].as_str() == Some(main.display().to_string().as_str()))
            .expect("project")["id"]
            .as_str()
            .expect("project id")
            .to_owned()
    };
    let _ = put_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        &json!({ "ticket_start": { "worktree": "opencode", "pre_worktree_command": "printf pre > marker.txt" } }),
        Some(&s.cookie),
    )
    .await;
    let card_id = create_ready_card(&s, &project_id, "Pre worktree moves session").await;
    let tick_body = tick(&s).await;
    assert_eq!(tick_body["dispatched"], json!(1), "tick: {tick_body}");
    let calls = shell_calls(&s.fake);
    assert_eq!(
        calls.len(),
        1,
        "expected one pre-worktree shell call: {calls:?}"
    );
    assert_real_session_shell_body(&calls[0]);
    assert_command_carries_env(
        &calls[0],
        "BOARD_CARD_ID",
        &card_id,
        "printf pre > marker.txt",
    );
    assert_eq!(calls[0].cwd, main.display().to_string());
    let setup_session = calls[0].session_id.clone();
    let card = fetch_card(&s, &card_id).await;
    assert_eq!(
        card["session_id"],
        json!(setup_session),
        "card.session_id must be the same card-start session"
    );
    assert_eq!(card["worktree_dir"], json!(worktree_str));
    let st = s.fake.lock().expect("fake lock");
    assert_eq!(
        st.sessions, 1,
        "no second implementer session should be created"
    );
    assert_eq!(
        st.created_session_directories,
        vec![main.display().to_string()],
        "card-start session should be created in the project main checkout"
    );
    assert_eq!(
        st.moved_sessions,
        vec![(setup_session.clone(), worktree_str.clone())],
        "the card-start session must be repointed to the ticket worktree"
    );
    assert_eq!(
        st.prompts.len(),
        1,
        "only the implementer task prompt may be sent after the shell hook: {:?}",
        st.prompts
    );
    assert_eq!(
        st.prompts[0].0, setup_session,
        "the same card-start session should receive the implementer task prompt after the hook"
    );
    assert!(
        st.prompts[0].1.contains("Pre worktree moves session"),
        "implementer prompt should be the card task: {:?}",
        st.prompts[0].1
    );
    assert!(
        !st.prompts[0].1.contains("```board-workflow"),
        "implementer prompt must not carry legacy workflow blocks: {:?}",
        st.prompts[0].1
    );
    assert_eq!(
        std::fs::read_to_string(main.join("marker.txt")).unwrap_or_default(),
        "pre"
    );
}
