//! Mounted-deployment and invisible-path contract tests.
//!
//! The board container is a mountless control plane: host project/worktree
//! access goes through the host bridge. `HostBridgeMode::Local` (tests and
//! local dev, where board and projects share a filesystem) still exercises
//! the deployment-critical behaviors:
//! 1. A board that cannot see project paths must fail closed: dispatch blocks
//!    with a host-bridge/mount remedy and approval refuses to mark a review
//!    card Done without merging/testing (never the old no-worktree Done
//!    shortcut).
//! 2. With visible project paths, dispatch creates a real OpenCode worktree
//!    (and copies project agent files into it), and approval runs real
//!    landing (merge + host test command) and cleans up the isolated landing
//!    worktree.

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tower::ServiceExt;
use uuid::Uuid;

#[path = "support/host_ops.rs"]
mod host_ops;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";
const SUMMARY: &str = "Implemented the mountless regression and landing path";
const PNG_BYTES: &[u8] = b"\x89PNG\r\n\x1a\nfake-png-payload";
const PNG_B64: &str = "iVBORw0KGgpmYWtlLXBuZy1wYXlsb2Fk";

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-mountless-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn absent_project_root() -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-mountless-absent-root-{}",
        Uuid::new_v4()
    ));
    let _ = std::fs::remove_dir_all(&path);
    assert!(!path.exists(), "precondition: absent root must not exist");
    path
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-mountless-mounted-root-{}",
        Uuid::new_v4()
    ));
    std::fs::create_dir_all(&root).expect("mounted project root should be creatable");
    std::fs::canonicalize(&root).expect("mounted project root should canonicalize")
}

// ---------------------------------------------------------------------------
// Real git helpers
// ---------------------------------------------------------------------------

fn git_ok(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap_or_else(|err| panic!("git {args:?} in {} should run: {err}", dir.display()));
    assert!(
        output.status.success(),
        "git {args:?} in {} should succeed, got status {} stdout: {} stderr: {}",
        dir.display(),
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn git_head(dir: &Path) -> String {
    git_ok(dir, &["rev-parse", "HEAD"])
}

fn write_and_commit(dir: &Path, file: &str, content: &str, message: &str) {
    let path = dir.join(file);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("parent dir should be creatable");
    }
    std::fs::write(&path, content)
        .unwrap_or_else(|err| panic!("should write {file} in {}: {err}", dir.display()));
    git_ok(dir, &["add", file]);
    git_ok(dir, &["commit", "-m", message]);
}

fn landing_dir_for(main_dir: &Path, card_id: &str) -> PathBuf {
    let parent = main_dir.parent().expect("main dir should have a parent");
    let basename = main_dir
        .file_name()
        .expect("main dir should have a basename")
        .to_string_lossy()
        .into_owned();
    parent
        .join(".board-landings")
        .join(format!("{basename}-{}", card_id8(card_id)))
}

fn assert_landing_dir_removed(main_dir: &Path, card_id: &str) {
    let dir = landing_dir_for(main_dir, card_id);
    assert!(
        !dir.exists(),
        "landing worktree dir {} should be removed after landing, but it still exists",
        dir.display()
    );
    let list = git_ok(main_dir, &["worktree", "list"]);
    assert!(
        !list.contains(&dir.display().to_string()),
        "landing worktree {} should not appear in `git worktree list`, got: {list:?}",
        dir.display()
    );
}

fn card_id8(card_id: &str) -> String {
    card_id.chars().take(8).collect()
}

fn init_main_repo_with_landing(main_dir: &Path, marker: &Path) {
    std::fs::create_dir_all(main_dir).expect("main repo dir should be creatable");
    git_ok(main_dir, &["init", "-b", "master"]);
    git_ok(main_dir, &["config", "user.email", "test@example.com"]);
    git_ok(main_dir, &["config", "user.name", "Test User"]);
    write_and_commit(
        main_dir,
        ".gitignore",
        ".opencode/\n",
        "ignore local opencode state",
    );
    write_and_commit(main_dir, "base.txt", "original line\n", "base");
    let agents = format!(
        "# Test project\n\n## Landing\n\
- strategy: merge\n\
- test-command: test -f feature.txt && echo tested > {}\n\
- conflict-policy: union for additive changes; keep both sides when safe\n",
        marker.display()
    );
    write_and_commit(main_dir, "AGENTS.md", &agents, "add landing plan");
}

fn create_real_worktree(main_dir: &Path, worktree: &Path) {
    if let Some(parent) = worktree.parent() {
        std::fs::create_dir_all(parent).expect("worktree parent should be creatable");
    }
    git_ok(
        main_dir,
        &[
            "worktree",
            "add",
            "--detach",
            &worktree.display().to_string(),
        ],
    );
    assert!(
        worktree.join(".git").exists(),
        "worktree should be a real git worktree"
    );
}

// ---------------------------------------------------------------------------
// Fake OpenCode server (real shapes; optional pre-created worktree)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FakeState {
    project_list: Value,
    session_counter: usize,
    active: HashSet<String>,
    prompts: Vec<(String, String)>,
    messages: HashMap<String, Vec<String>>,
    worktree_calls: usize,
    worktree_dir: String,
    sessions: HashMap<String, String>,
    shell_counter: usize,
    shell_messages: Vec<(String, Value)>,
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
    serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|value| {
            value
                .get("location")
                .and_then(|loc| loc.get("directory"))
                .and_then(Value::as_str)
                .or_else(|| value.get("directory").and_then(Value::as_str))
                .map(str::to_owned)
        })
        .unwrap_or_default()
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

/// Simulate the host OpenCode agent executing a workflow command prompt:
/// run the shell command in the test process (host side) and report the
/// structured result through the authenticated callback URL in the prompt.
fn spawn_fake_host_workflow(block: Value) {
    tokio::spawn(async move {
        let run_id = block["run_id"].as_str().unwrap_or("").to_owned();
        let token = block["token"].as_str().unwrap_or("").to_owned();
        let command = block["command"].as_str().unwrap_or("").to_owned();
        let cwd = block["cwd"].as_str().unwrap_or("").to_owned();
        let callback_url = block["callback_url"].as_str().unwrap_or("").to_owned();
        let timeout_secs = block["timeout_seconds"].as_u64().unwrap_or(300).max(1);
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c")
            .arg(&command)
            .current_dir(&cwd)
            .kill_on_drop(true);
        if let Some(env) = block.get("env").and_then(Value::as_object) {
            for (key, value) in env {
                if let Some(value) = value.as_str() {
                    cmd.env(key, value);
                }
            }
        }
        let started = std::time::Instant::now();
        let (exit_code, stdout, stderr, timed_out) =
            match tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), cmd.output())
                .await
            {
                Ok(Ok(output)) => (
                    output.status.code(),
                    String::from_utf8_lossy(&output.stdout).into_owned(),
                    String::from_utf8_lossy(&output.stderr).into_owned(),
                    false,
                ),
                Ok(Err(err)) => (Some(1), String::new(), err.to_string(), false),
                Err(_) => (None, String::new(), String::new(), true),
            };
        let duration_ms = started.elapsed().as_millis() as u64;
        let client = reqwest::Client::new();
        let _ = client
            .post(&callback_url)
            .bearer_auth(&token)
            .json(&json!({
                "run_id": run_id,
                "card_id": block.get("card_id").cloned().unwrap_or(Value::Null),
                "project_id": block.get("project_id").cloned().unwrap_or(Value::Null),
                "command": command,
                "cwd": cwd,
                "exit_code": exit_code,
                "stdout": stdout,
                "stderr": stderr,
                "duration_ms": duration_ms,
                "timed_out": timed_out,
            }))
            .send()
            .await;
    });
}

fn fake_query_directory(query: &HashMap<String, String>) -> String {
    query
        .get("location[directory]")
        .cloned()
        .unwrap_or_default()
}

async fn fake_fs_read(
    AxumPath(path): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if let Err(err) = require_auth(&headers) {
        return err.into_response();
    }
    let rel = path.trim_start_matches('/');
    let dir = fake_query_directory(&query);
    if dir.is_empty() || rel.is_empty() {
        return (StatusCode::BAD_REQUEST, "missing location/path").into_response();
    }
    match std::fs::read_to_string(Path::new(&dir).join(rel)) {
        Ok(content) => (StatusCode::OK, content).into_response(),
        Err(_) => (StatusCode::NOT_FOUND, "file not found").into_response(),
    }
}

async fn fake_fs_write(
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(err) = require_auth(&headers) {
        return err.into_response();
    }
    let dir = fake_query_directory(&query);
    let rel = query
        .get("path")
        .cloned()
        .unwrap_or_default()
        .trim_start_matches('/')
        .to_owned();
    if dir.is_empty() || rel.is_empty() {
        return (StatusCode::BAD_REQUEST, "missing location/path").into_response();
    }
    let full = Path::new(&dir).join(&rel);
    if let Some(parent) = full.parent() {
        if let Err(err) = std::fs::create_dir_all(parent) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("could not create {}: {err}", parent.display()),
            )
                .into_response();
        }
    }
    if let Err(err) = std::fs::write(&full, body_text(&body).as_bytes()) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("could not write {}: {err}", full.display()),
        )
            .into_response();
    }
    Json(json!({ "data": { "path": rel } })).into_response()
}

async fn fake_info(headers: HeaderMap) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!({ "version": "2.4.5" })))
}

async fn fake_ok(headers: HeaderMap) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!({ "data": {} })))
}

async fn fake_empty_list(headers: HeaderMap) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!({ "data": [] })))
}

async fn fake_project(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(state.lock().expect("fake lock").project_list.clone()))
}

async fn fake_worktree(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let dir = {
        let mut st = state.lock().expect("fake lock");
        st.worktree_calls += 1;
        st.worktree_dir.clone()
    };
    assert!(
        Path::new(&dir).exists(),
        "fake worktree dir should be pre-created by the real mounted repo: {dir}"
    );
    Ok(Json(json!({ "directory": dir })))
}

async fn fake_create_session(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    let mut st = state.lock().expect("fake lock");
    st.session_counter += 1;
    let id = format!("ses_mountless_{}", st.session_counter);
    st.active.insert(id.clone());
    st.messages
        .entry(id.clone())
        .or_default()
        .push(SUMMARY.to_owned());
    let directory = session_directory_from_body(&raw);
    st.sessions.insert(id.clone(), directory.clone());
    st.prompts.push((id.clone(), directory));
    Ok(Json(json!({ "data": { "id": id } })))
}

async fn fake_active(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let st = state.lock().expect("fake lock");
    let mut data = serde_json::Map::new();
    for id in &st.active {
        data.insert(id.clone(), json!({ "type": "running" }));
    }
    Ok(Json(json!({ "data": data })))
}

async fn fake_prompt(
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
    state
        .lock()
        .expect("fake lock")
        .prompts
        .push((id.clone(), text.clone()));
    if let Some(block) = parse_workflow_block(&text) {
        if block.get("kind").and_then(Value::as_str) == Some("host-operation") {
            tokio::spawn(async move {
                host_ops::spawn_fake_host_operation(block).await;
            });
        } else {
            spawn_fake_host_workflow(block);
        }
    }
    Ok(Json(json!({ "data": {} })))
}

async fn fake_messages(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let st = state.lock().expect("fake lock");
    if params.get("type").map(String::as_str) == Some("shell") {
        let mut messages: Vec<Value> = st
            .shell_messages
            .iter()
            .filter(|(session_id, _)| session_id == &id)
            .map(|(_, message)| message.clone())
            .collect();
        if params.get("order").map(String::as_str) == Some("desc") {
            messages.reverse();
        }
        return Ok(Json(json!({ "data": messages })));
    }
    let entries: Vec<Value> = st
        .messages
        .get(&id)
        .map(|messages| {
            messages
                .iter()
                .enumerate()
                .map(|(index, text)| {
                    json!({
                        "id": format!("msg_{index}"),
                        "role": "assistant",
                        "finish": "stop",
                        "time": { "created": 1000.0 + index as f64, "completed": 1001.0 + index as f64 },
                        "content": [{ "type": "text", "text": text }],
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(Json(json!({ "data": entries })))
}

async fn fake_delete(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<StatusCode, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    state.lock().expect("fake lock").active.remove(&id);
    Ok(StatusCode::NO_CONTENT)
}

async fn fake_session_move(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let directory = session_directory_from_body(&body_text(&body));
    state
        .lock()
        .expect("fake lock")
        .sessions
        .insert(id, directory);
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
    let cwd = state
        .lock()
        .expect("fake lock")
        .sessions
        .get(&id)
        .cloned()
        .unwrap_or_default();
    let output = tokio::process::Command::new("sh")
        .arg("-c")
        .arg(&command)
        .current_dir(&cwd)
        .env("PATH", host_ops::shell_path_with_board_cli())
        .kill_on_drop(true)
        .output()
        .await;
    let (status, exit, combined) = match output {
        Ok(out) => {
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
        Err(err) => ("exited".to_owned(), Some(1), err.to_string()),
    };
    let mut st = state.lock().expect("fake lock");
    st.shell_counter += 1;
    let shell_id = format!("sh_{}", st.shell_counter);
    let message = json!({
        "id": format!("msg_shell_{}", st.shell_counter),
        "time": { "created": 1.0 },
        "type": "shell",
        "shellID": shell_id,
        "command": command,
        "status": status,
        "exit": exit,
        "output": {
            "output": combined,
            "cursor": combined.len(),
            "size": combined.len(),
            "truncated": false,
        }
    });
    st.shell_messages.push((id, message));
    Ok(StatusCode::NO_CONTENT)
}

async fn fake_interrupt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    state.lock().expect("fake lock").active.remove(&id);
    Ok(Json(json!({ "data": {} })))
}

async fn spawn_fake_opencode(
    project_list: Value,
    worktree_dir: &str,
) -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        project_list,
        worktree_dir: worktree_dir.to_owned(),
        ..Default::default()
    }));
    let app = Router::new()
        .route("/api/info", get(fake_info))
        .route("/api/fs/read/{*path}", get(fake_fs_read))
        .route("/api/experimental/fs/write", post(fake_fs_write))
        .route("/api/project", get(fake_project))
        .route("/api/agent", get(fake_empty_list))
        .route("/api/worktree", post(fake_worktree))
        .route("/api/session/active", get(fake_active))
        .route(
            "/api/session",
            post(fake_create_session).get(fake_empty_list),
        )
        .route("/api/session/{id}", delete(fake_delete))
        .route("/api/session/{id}/agent", post(fake_ok))
        .route("/api/session/{id}/model", post(fake_ok))
        .route("/api/session/{id}/move", post(fake_session_move))
        .route("/api/session/{id}/shell", post(fake_session_shell))
        .route("/api/session/{id}/prompt", post(fake_prompt))
        .route("/api/session/{id}/interrupt", post(fake_interrupt))
        .route("/api/session/{id}/message", get(fake_messages))
        .route("/api/session/{id}/diff", get(fake_empty_list))
        .route("/api/session/{id}/permission", get(fake_empty_list))
        .route("/api/session/{id}/question", get(fake_empty_list))
        .route("/api/permission/request", get(fake_empty_list))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fake OpenCode binds");
    let addr = listener.local_addr().expect("fake addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://127.0.0.1:{}", addr.port()), state)
}

// ---------------------------------------------------------------------------
// Board app helpers (in-process requests + a listener for workflow callbacks)
// ---------------------------------------------------------------------------

async fn send(app: Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = app.oneshot(request).await.expect("board responds");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body readable")
        .to_bytes()
        .to_vec();
    (status, headers, bytes)
}

fn session_cookie_pair(headers: &HeaderMap) -> String {
    let raw = headers
        .get(header::SET_COOKIE)
        .expect("Set-Cookie")
        .to_str()
        .expect("utf8");
    raw.split(';')
        .map(str::trim)
        .find(|part| part.starts_with("session="))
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
    let mut builder = Request::builder().method(method).uri(uri);
    if payload.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    let body = match payload {
        Some(payload) => Body::from(serde_json::to_string(payload).expect("json")),
        None => Body::empty(),
    };
    let (status, headers, bytes) = send(app, builder.body(body).expect("request")).await;
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, value)
}

async fn bootstrap(app: Router) -> String {
    let (status, headers, body) = request_json(
        app,
        "POST",
        "/api/auth/bootstrap",
        None,
        Some(&json!({ "email": EMAIL, "name": NAME, "password": PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "bootstrap: {body}");
    session_cookie_pair(&headers)
}

async fn get_json(app: Router, uri: &str, cookie: Option<&str>) -> (StatusCode, Value) {
    let (status, _h, body) = request_json(app, "GET", uri, cookie, None).await;
    (status, body)
}

async fn post_json(
    app: Router,
    uri: &str,
    cookie: Option<&str>,
    payload: &Value,
) -> (StatusCode, Value) {
    let (status, _h, body) = request_json(app, "POST", uri, cookie, Some(payload)).await;
    (status, body)
}

async fn patch_json(
    app: Router,
    uri: &str,
    cookie: Option<&str>,
    payload: &Value,
) -> (StatusCode, Value) {
    let (status, _h, body) = request_json(app, "PATCH", uri, cookie, Some(payload)).await;
    (status, body)
}

async fn create_card(app: Router, cookie: &str, project_id: &str, title: &str) -> String {
    let (status, body) = post_json(
        app,
        "/api/cards",
        Some(cookie),
        &json!({ "project_id": project_id, "title": title, "description": "deployment card" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create card: {body}");
    body["id"].as_str().expect("card id").to_owned()
}

async fn move_card_to(app: Router, cookie: &str, project_id: &str, card_id: &str, kind: &str) {
    let (status, board) = get_json(
        app.clone(),
        &format!("/api/projects/{project_id}/board"),
        Some(cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "board: {board}");
    let lists = board["lists"]
        .as_array()
        .unwrap_or_else(|| panic!("lists missing: {board}"));
    let list_id = lists
        .iter()
        .find(|l| l["kind"].as_str() == Some(kind))
        .and_then(|l| l["id"].as_str())
        .unwrap_or_else(|| panic!("no {kind} list in board: {board}"));
    let (status, updated) = patch_json(
        app,
        &format!("/api/cards/{card_id}"),
        Some(cookie),
        &json!({ "list_id": list_id }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "move card to {kind}: {updated}");
}

async fn fetch_card(app: Router, cookie: &str, card_id: &str) -> Value {
    let (status, card) = get_json(app, &format!("/api/cards/{card_id}"), Some(cookie)).await;
    assert_eq!(status, StatusCode::OK, "card: {card}");
    card
}

async fn poll_landing_status(app: Router, cookie: &str, card_id: &str, want: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let card = fetch_card(app.clone(), cookie, card_id).await;
        if card["landing_status"].as_str() == Some(want) {
            return card;
        }
        if want == "landed" && card["landing_status"].as_str() == Some("failed") {
            panic!("landing failed while polling landed: {card}");
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for landing_status={want}, last card: {card}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn sync_project_list(fake: &Arc<Mutex<FakeState>>, project_id: &str, dir: &Path) {
    let mut st = fake.lock().expect("fake lock");
    st.project_list = json!([
        { "id": project_id, "canonical": dir.display().to_string(), "name": "test-project" }
    ]);
}

// ---------------------------------------------------------------------------
// 1. Regression: invisible project path must fail closed, never Done shortcut
// ---------------------------------------------------------------------------

#[tokio::test]
async fn mountless_invisible_project_path_fails_closed_and_cannot_mark_done() {
    let root = absent_project_root();
    let project_dir = root.join("alpha");
    let (fake_url, fake) = spawn_fake_opencode(json!([]), "").await;
    let db_url = temp_database_url();
    let mut config = Config::for_test(&db_url);
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    config.project_roots = vec![root.clone()];
    let app = build_app(config).await.expect("build_app");
    let cookie = bootstrap(app.clone()).await;

    sync_project_list(&fake, "oc-alpha", &project_dir);
    let (status, sync) =
        post_json(app.clone(), "/api/projects/sync", Some(&cookie), &json!({})).await;
    assert_eq!(status, StatusCode::OK, "sync: {sync}");
    let (status, projects) = get_json(app.clone(), "/api/projects", Some(&cookie)).await;
    assert_eq!(status, StatusCode::OK, "projects: {projects}");
    let project_id = projects[0]["id"].as_str().expect("project id").to_owned();

    // DB-only attachments still work even when host project dirs are absent.
    let card_id = create_card(
        app.clone(),
        &cookie,
        &project_id,
        "Invisible project dispatch",
    )
    .await;
    let (status, attachment) = post_json(
        app.clone(),
        &format!("/api/cards/{card_id}/attachments"),
        Some(&cookie),
        &json!({ "filename": "shot.png", "content_type": "image/png", "data_base64": PNG_B64 }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "upload attachment: {attachment}"
    );
    let attachment_id = attachment["id"].as_str().expect("attachment id").to_owned();
    let (status, _headers, bytes) = send(
        app.clone(),
        Request::builder()
            .method("GET")
            .uri(format!("/api/cards/{card_id}/attachments/{attachment_id}"))
            .header(header::COOKIE, cookie.as_str())
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "download attachment");
    assert_eq!(bytes.as_slice(), PNG_BYTES);

    // Dispatch must fail closed with an identity-mount remedy instead of
    // silently skipping worktree creation and running in an invisible path.
    move_card_to(app.clone(), &cookie, &project_id, &card_id, "ready").await;
    let (status, tick) = post_json(
        app.clone(),
        "/api/coordinator/tick",
        Some(&cookie),
        &json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "tick: {tick}");
    assert_eq!(
        tick["dispatched"],
        json!(0),
        "absent project must not dispatch: {tick}"
    );
    assert_eq!(
        tick["failed"],
        json!(1),
        "dispatch failure should be counted: {tick}"
    );
    let blocked = fetch_card(app.clone(), &cookie, &card_id).await;
    assert_eq!(blocked["list_kind"], json!("blocked"), "card: {blocked}");
    let last_error = blocked["last_error"].as_str().unwrap_or("");
    assert!(
        last_error.contains("not accessible")
            && last_error.contains("identity project/worktree bind mounts")
            && last_error.contains("OPENCODE_WORKTREE_DIR"),
        "dispatch error must explain the missing identity mounts, got: {last_error}"
    );
    {
        let st = fake.lock().expect("fake lock");
        assert_eq!(
            st.worktree_calls, 0,
            "must not call /api/worktree for an absent project path"
        );
        assert!(
            st.prompts.is_empty(),
            "must not create/prompt a session in an invisible directory: {:?}",
            st.prompts
        );
    }
    assert!(
        !root.exists(),
        "board must not create host project directories"
    );

    // Approval of a Review card must refuse (not take the no-worktree Done
    // shortcut) when the project/worktree path is invisible to the container.
    let review_card = create_card(
        app.clone(),
        &cookie,
        &project_id,
        "Review card with invisible path",
    )
    .await;
    let pool = sqlx::SqlitePool::connect(&db_url).await.expect("db");
    sqlx::query("UPDATE cards SET worktree_dir = ? WHERE id = ?")
        .bind(
            project_dir
                .join("wt")
                .join("task-invisible")
                .display()
                .to_string(),
        )
        .bind(&review_card)
        .execute(&pool)
        .await
        .expect("set invisible worktree path");
    pool.close().await;
    move_card_to(app.clone(), &cookie, &project_id, &review_card, "review").await;
    let (status, body) = post_json(
        app.clone(),
        &format!("/api/cards/{review_card}/approve"),
        Some(&cookie),
        &json!({}),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "approval with an invisible project path must fail closed, got body: {body}"
    );
    let error = body["error"].as_str().unwrap_or("");
    assert!(
        error.contains("Refusing to mark the card Done without merging or running tests")
            && error.contains("identity project/worktree bind mounts"),
        "approval error must refuse the Done shortcut with a mount remedy, got: {body}"
    );
    let still_review = fetch_card(app.clone(), &cookie, &review_card).await;
    assert_eq!(
        still_review["list_kind"],
        json!("review"),
        "card must stay in Review: {still_review}"
    );
    assert!(
        still_review["landing_status"].is_null(),
        "no landing may be reported landed/done: {still_review}"
    );
    let (status, done_board) = get_json(
        app.clone(),
        &format!("/api/projects/{project_id}/board"),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let done_cards = done_board["lists"]
        .as_array()
        .and_then(|lists| lists.iter().find(|l| l["kind"] == json!("done")))
        .and_then(|l| l["cards"].as_array())
        .cloned()
        .unwrap_or_default();
    assert!(
        done_cards.is_empty(),
        "no card may be marked Done while the project path is invisible: {done_board}"
    );
    assert!(
        !root.exists(),
        "approval/refusal must not create host project directories"
    );
}

// ---------------------------------------------------------------------------
// 2. Mounted deployment: real worktree dispatch + real landing + cleanup
// ---------------------------------------------------------------------------

#[tokio::test]
async fn mounted_project_dispatches_real_worktree_and_landing_merges_tests_cleans_up() {
    let root = temp_project_root();
    let main_dir = root.join("repo");
    let marker = root.join("landing-test-marker.txt");
    init_main_repo_with_landing(&main_dir, &marker);
    let main_dir = std::fs::canonicalize(&main_dir).expect("main dir canonicalizes");

    let worktree = root.join("wt").join("task-work");
    create_real_worktree(&main_dir, &worktree);
    let worktree_dir = std::fs::canonicalize(&worktree)
        .expect("worktree canonicalizes")
        .display()
        .to_string();

    // Project agent file that dispatch must copy into the real worktree.
    let agent_dir = main_dir.join(".opencode").join("agents");
    std::fs::create_dir_all(&agent_dir).expect("agent dir creatable");
    std::fs::write(
        agent_dir.join("smoke.md"),
        "---\ndescription: smoke\n---\nAgent body\n",
    )
    .expect("agent file writable");

    let (fake_url, fake) = spawn_fake_opencode(json!([]), &worktree_dir).await;
    sync_project_list(&fake, "oc-repo", &main_dir);

    let db_url = temp_database_url();
    // Bind the board listener first so workflow-command callbacks in the fake
    // host OpenCode session can reach this in-process board.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("board listener binds");
    let board_addr = listener.local_addr().expect("board listener addr");
    let mut config = Config::for_test(&db_url);
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    config.project_roots = vec![root.clone()];
    config.board_url = Some(format!("http://127.0.0.1:{}", board_addr.port()));
    let app = build_app(config).await.expect("build_app");
    let serve_app = app.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, serve_app).await;
    });
    let cookie = bootstrap(app.clone()).await;

    let (status, sync) =
        post_json(app.clone(), "/api/projects/sync", Some(&cookie), &json!({})).await;
    assert_eq!(status, StatusCode::OK, "sync: {sync}");
    let (status, projects) = get_json(app.clone(), "/api/projects", Some(&cookie)).await;
    assert_eq!(status, StatusCode::OK, "projects: {projects}");
    let project_id = projects[0]["id"].as_str().expect("project id").to_owned();

    let card_id = create_card(app.clone(), &cookie, &project_id, "Real mounted worktree").await;
    move_card_to(app.clone(), &cookie, &project_id, &card_id, "ready").await;
    let head_before = git_head(&main_dir);

    // Dispatch creates the real worktree and copies project agent files.
    let (status, tick) = post_json(
        app.clone(),
        "/api/coordinator/tick",
        Some(&cookie),
        &json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "tick dispatch: {tick}");
    assert_eq!(
        tick["dispatched"],
        json!(1),
        "dispatch should create a worktree: {tick}"
    );
    assert_eq!(tick["failed"], json!(0), "dispatch should succeed: {tick}");
    let dispatched = fetch_card(app.clone(), &cookie, &card_id).await;
    assert_eq!(
        dispatched["worktree_dir"],
        json!(worktree_dir),
        "card should record the real worktree path: {dispatched}"
    );
    assert!(
        worktree.join(".opencode/agents/smoke.md").is_file(),
        "project agent files must be copied into the real worktree"
    );
    {
        let st = fake.lock().expect("fake lock");
        assert_eq!(
            st.worktree_calls, 1,
            "worktree endpoint should be called once"
        );
        assert!(
            st.prompts
                .iter()
                .any(|(_, text)| text.contains("BOARD_TOKEN=")),
            "dispatch prompt should reach the real worktree session: {:?}",
            st.prompts
        );
    }

    // Accept into In Progress.
    let (status, tick) = post_json(
        app.clone(),
        "/api/coordinator/tick",
        Some(&cookie),
        &json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "tick accept: {tick}");
    let in_progress = fetch_card(app.clone(), &cookie, &card_id).await;
    assert_eq!(
        in_progress["list_kind"],
        json!("in_progress"),
        "card: {in_progress}"
    );

    // The implementer commits work on its ticket branch in the real worktree.
    let branch = format!("board/{}", card_id8(&card_id));
    git_ok(&worktree, &["checkout", "-b", &branch]);
    write_and_commit(
        &worktree,
        "feature.txt",
        "hello from mounted landing\n",
        "add feature",
    );
    assert!(
        worktree.join(".opencode/agents/smoke.md").is_file(),
        "copied agent file remains in worktree"
    );

    // Session ends -> coordinator finishes the card to Review.
    let session_id = dispatched["session_id"]
        .as_str()
        .expect("session id")
        .to_owned();
    fake.lock().expect("fake lock").active.remove(&session_id);
    let (status, tick) = post_json(
        app.clone(),
        "/api/coordinator/tick",
        Some(&cookie),
        &json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "tick finish: {tick}");
    let review = fetch_card(app.clone(), &cookie, &card_id).await;
    assert_eq!(
        review["list_kind"],
        json!("review"),
        "card should reach Review: {review}"
    );

    // Approve runs real landing: merge + host test command + cleanup.
    let (status, approved) = post_json(
        app.clone(),
        &format!("/api/cards/{card_id}/approve"),
        Some(&cookie),
        &json!({}),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "approve should start landing: {approved}"
    );
    assert_eq!(
        approved["status"],
        json!("landing"),
        "approve body: {approved}"
    );
    let landed = poll_landing_status(app.clone(), &cookie, &card_id, "landed").await;
    assert_eq!(landed["list_kind"], json!("done"), "landed card: {landed}");
    assert_eq!(landed["landing_status"], json!("landed"), "card: {landed}");
    assert_eq!(
        landed["worktree_dir"],
        json!(worktree_dir),
        "worktree path recorded: {landed}"
    );

    let marker_text = std::fs::read_to_string(&marker).expect(
        "landing test command must have run in the landing worktree and written the marker",
    );
    assert_eq!(marker_text.trim(), "tested");
    let feature = std::fs::read_to_string(main_dir.join("feature.txt"))
        .expect("landing must merge feature.txt into main");
    assert_eq!(feature, "hello from mounted landing\n");
    let head_after = git_head(&main_dir);
    assert_ne!(head_after, head_before, "landing must move main HEAD");
    let subjects = git_ok(&main_dir, &["log", "--format=%s", "-n", "3"]);
    assert!(
        subjects.contains(&format!("merge: land ticket {}", card_id8(&card_id))),
        "main should carry the landing merge commit, subjects: {subjects:?}"
    );
    assert_landing_dir_removed(&main_dir, &card_id);
    assert!(
        worktree.join(".git").exists(),
        "ticket worktree itself should remain; only the isolated landing worktree is cleaned up"
    );
}
