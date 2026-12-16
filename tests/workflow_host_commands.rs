//! Host-side workflow command execution.
//!
//! Board workflow shell commands (`pre_worktree_command`,
//! `pre_landing_command`, landing `test_commands`, `custom_command` /
//! `pr_command`, `post_landing_command`) are dispatched to a host OpenCode
//! session and reported back through an authenticated per-run callback; the
//! board container never runs `sh -c` for them.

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
struct WorkflowPrompt {
    session_id: String,
    run_id: String,
    token: String,
    command: String,
    cwd: String,
    env: Value,
    callback_url: String,
    raw: String,
}

#[derive(Default)]
struct FakeState {
    prompts: Vec<(String, String)>,
    workflow_prompts: Vec<WorkflowPrompt>,
    sessions: usize,
    active: HashSet<String>,
    worktree_dir: String,
    project_list: Value,
    session_list: Value,
    created_session_directories: Vec<String>,
    /// When true, do not auto-execute workflow commands (test drives callback).
    manual_workflow: bool,
    /// When true, report a successful result without running the shell command
    /// (proves the board process itself never executes it).
    skip_workflow_shell: bool,
    /// When true, `POST /api/session/{id}/prompt` fails (simulates no host
    /// workflow capability / plugin missing).
    fail_workflow_prompt: bool,
    interrupted: Vec<String>,
    deleted: Vec<String>,
    moved_sessions: Vec<(String, String)>,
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
    st.created_session_directories.push(directory);
    let id = format!("wf_ses_{}", st.sessions);
    st.active.insert(id.clone());
    Ok(Json(json!({ "data": { "id": id } })))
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
    if state.lock().expect("fake lock").fail_workflow_prompt
        && block.is_some()
        && !is_host_operation
    {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "workflow prompt rejected" })),
        ));
    }
    let (manual, skip_shell) = {
        let mut st = state.lock().expect("fake lock");
        st.prompts.push((id.clone(), text.clone()));
        if let Some(block) = &block {
            if !is_host_operation {
                let wp = WorkflowPrompt {
                    session_id: id.clone(),
                    run_id: block["run_id"].as_str().unwrap_or("").to_owned(),
                    token: block["token"].as_str().unwrap_or("").to_owned(),
                    command: block["command"].as_str().unwrap_or("").to_owned(),
                    cwd: block["cwd"].as_str().unwrap_or("").to_owned(),
                    env: block.get("env").cloned().unwrap_or_else(|| json!({})),
                    callback_url: block["callback_url"].as_str().unwrap_or("").to_owned(),
                    raw: text.clone(),
                };
                st.workflow_prompts.push(wp);
            }
        }
        (st.manual_workflow, st.skip_workflow_shell)
    };
    if is_host_operation {
        if let Some(block) = block {
            tokio::spawn(async move {
                host_ops::spawn_fake_host_operation(block).await;
            });
        }
        return Ok(Json(json!({ "data": {} })));
    }
    if !manual {
        if let Some(block) = block {
            let run_id = block["run_id"].as_str().unwrap_or("").to_owned();
            let token = block["token"].as_str().unwrap_or("").to_owned();
            let command = block["command"].as_str().unwrap_or("").to_owned();
            let cwd = block["cwd"].as_str().unwrap_or("").to_owned();
            let callback_url = block["callback_url"].as_str().unwrap_or("").to_owned();
            let env = block.get("env").cloned().unwrap_or_else(|| json!({}));
            tokio::spawn(async move {
                let (exit_code, stdout, stderr, timed_out) = if skip_shell {
                    (
                        Some(0),
                        "simulated host result".to_owned(),
                        String::new(),
                        false,
                    )
                } else {
                    let mut cmd = tokio::process::Command::new("sh");
                    cmd.arg("-c")
                        .arg(&command)
                        .current_dir(&cwd)
                        .kill_on_drop(true);
                    if let Some(env_map) = env.as_object() {
                        for (k, v) in env_map {
                            if let Some(v) = v.as_str() {
                                cmd.env(k, v);
                            }
                        }
                    }
                    match cmd.output().await {
                        Ok(out) => (
                            out.status.code(),
                            String::from_utf8_lossy(&out.stdout).into_owned(),
                            String::from_utf8_lossy(&out.stderr).into_owned(),
                            false,
                        ),
                        Err(err) => (Some(1), String::new(), err.to_string(), false),
                    }
                };
                let client = reqwest::Client::new();
                let _ = client
                    .post(&callback_url)
                    .bearer_auth(&token)
                    .json(&json!({
                        "run_id": run_id,
                        "command": command,
                        "cwd": cwd,
                        "exit_code": exit_code,
                        "stdout": stdout,
                        "stderr": stderr,
                        "timed_out": timed_out,
                    }))
                    .send()
                    .await;
            });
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
    state
        .lock()
        .expect("fake lock")
        .moved_sessions
        .push((id, directory));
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
        .route("/api/session/{id}/interrupt", post(fake_session_interrupt))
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

fn workflow_prompts(fake: &Arc<Mutex<FakeState>>) -> Vec<WorkflowPrompt> {
    fake.lock().expect("fake lock").workflow_prompts.clone()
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
    let prompts = workflow_prompts(&s.fake);
    assert_eq!(
        prompts.len(),
        1,
        "expected one workflow prompt: {prompts:?}"
    );
    let p = &prompts[0];
    assert_eq!(p.command, command);
    assert_eq!(p.cwd, main.display().to_string());
    assert_eq!(p.env["BOARD_CARD_ID"], json!(card_id));
    assert_eq!(p.env["BOARD_MAIN_DIR"], json!(main.display().to_string()));
    assert!(!p.run_id.is_empty() && p.token.len() == 64);
    assert!(
        p.raw.contains("host shell tool") || p.raw.contains("shell tool"),
        "{}",
        p.raw
    );
    assert!(p.raw.contains("board_report_workflow_command"), "{}", p.raw);
    assert!(p.raw.contains("board_run_workflow_command"), "{}", p.raw);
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

async fn wait_for_workflow_prompt(
    s: &Setup,
    count: usize,
    timeout: Duration,
) -> Vec<WorkflowPrompt> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let prompts = workflow_prompts(&s.fake);
        if prompts.len() >= count {
            return prompts;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("timed out waiting for {count} workflow prompts; got: {prompts:?}");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn callback_post(url: &str, token: Option<&str>, body: &Value) -> (StatusCode, Value) {
    let client = reqwest::Client::new();
    let mut req = client.post(url).json(body);
    if let Some(token) = token {
        req = req.bearer_auth(token);
    }
    let resp = req.send().await.expect("callback request");
    let status = resp.status();
    let value = resp.json().await.unwrap_or(Value::Null);
    (status, value)
}

#[tokio::test]
async fn workflow_callback_requires_per_run_auth_scope_and_rejects_duplicates() {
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
        config.pre_worktree_command_timeout_secs = 5;
    })
    .await;
    s.fake.lock().expect("fake lock").manual_workflow = true;
    let project_id = create_synced_project(&s, &main).await;
    let command = "echo host-command";
    let _ = put_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        &json!({ "ticket_start": { "worktree": "none", "pre_worktree_command": command } }),
        Some(&s.cookie),
    )
    .await;
    let card_id = create_ready_card(&s, &project_id, "Callback auth").await;

    let app = s.app.clone();
    let cookie = s.cookie.clone();
    let tick_task = tokio::spawn(async move {
        let (status, _h, body) =
            post_json(app, "/api/coordinator/tick", &json!({}), Some(&cookie)).await;
        (status, body)
    });
    let prompts = wait_for_workflow_prompt(&s, 1, Duration::from_secs(5)).await;
    let p = prompts[0].clone();
    let base = json!({
        "run_id": p.run_id,
        "card_id": card_id,
        "project_id": project_id,
        "command": command,
        "cwd": main.display().to_string(),
        "exit_code": 0,
        "stdout": "a".repeat(10_000) + "tail-marker",
        "stderr": "err-marker",
        "timed_out": false,
    });

    // Missing / wrong token rejected.
    let (status, _) = callback_post(&p.callback_url, None, &base).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = callback_post(&p.callback_url, Some(&"0".repeat(64)), &base).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Wrong scope (card / command) rejected even with the run token.
    let mut wrong_card = base.clone();
    wrong_card["card_id"] = json!("some-other-card");
    let (status, _) = callback_post(&p.callback_url, Some(&p.token), &wrong_card).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "wrong card must be forbidden"
    );
    let mut wrong_command = base.clone();
    wrong_command["command"] = json!("rm -rf /");
    let (status, _) = callback_post(&p.callback_url, Some(&p.token), &wrong_command).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "wrong command must be forbidden"
    );
    let mut wrong_cwd = base.clone();
    wrong_cwd["cwd"] = json!("/tmp");
    let (status, _) = callback_post(&p.callback_url, Some(&p.token), &wrong_cwd).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "wrong cwd must be forbidden");

    // Valid callback accepted and drives dispatch to completion.
    let (status, body) = callback_post(&p.callback_url, Some(&p.token), &base).await;
    assert_eq!(status, StatusCode::OK, "valid callback: {body}");
    // Duplicate rejected.
    let (status, body) = callback_post(&p.callback_url, Some(&p.token), &base).await;
    assert_eq!(status, StatusCode::CONFLICT, "duplicate callback: {body}");

    let (tick_status, tick_body) = tick_task.await.expect("tick task");
    assert_eq!(tick_status, StatusCode::OK, "tick: {tick_body}");
    assert_eq!(tick_body["dispatched"], json!(1), "tick: {tick_body}");
    let comments = comments_text(&s, &card_id).await;
    assert!(
        comments.contains("tail-marker"),
        "tail marker should survive: {comments}"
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
async fn workflow_callback_expired_and_restart_abandoned_are_rejected() {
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
    s.fake.lock().expect("fake lock").manual_workflow = true;
    let project_id = create_synced_project(&s, &main).await;
    let _ = put_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        &json!({ "ticket_start": { "worktree": "none", "pre_worktree_command": "echo expired" } }),
        Some(&s.cookie),
    )
    .await;
    let _card_id = create_ready_card(&s, &project_id, "Expired callback").await;

    let app = s.app.clone();
    let cookie = s.cookie.clone();
    let tick_task = tokio::spawn(async move {
        let (status, _h, body) =
            post_json(app, "/api/coordinator/tick", &json!({}), Some(&cookie)).await;
        (status, body)
    });
    let prompts = wait_for_workflow_prompt(&s, 1, Duration::from_secs(5)).await;
    let p = prompts[0].clone();
    // Force expiry in the run table.
    let pool = sqlx::SqlitePool::connect(&s.db_url)
        .await
        .expect("db connect");
    sqlx::query("UPDATE workflow_command_runs SET expires_at = ? WHERE id = ?")
        .bind("2000-01-01T00:00:00+00:00")
        .bind(&p.run_id)
        .execute(&pool)
        .await
        .expect("expire run");
    pool.close().await;
    let (status, body) = callback_post(
        &p.callback_url,
        Some(&p.token),
        &json!({ "run_id": p.run_id, "exit_code": 0 }),
    )
    .await;
    assert_eq!(status, StatusCode::GONE, "expired callback: {body}");

    let (tick_status, tick_body) = tick_task.await.expect("tick task");
    assert_eq!(tick_status, StatusCode::OK);
    assert_eq!(tick_body["failed"], json!(1), "tick: {tick_body}");
    let card = fetch_card(&s, &_card_id).await;
    assert_eq!(card["list_kind"], json!("blocked"), "card: {card}");
    let err = card["last_error"].as_str().unwrap_or("");
    assert!(
        err.contains("expired") || err.contains("timed out"),
        "expired callback/timeout should surface: {err}"
    );
}

#[tokio::test]
async fn workflow_prompt_failure_fails_closed_with_actionable_plugin_error() {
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
    s.fake.lock().expect("fake lock").manual_workflow = true;
    s.fake.lock().expect("fake lock").fail_workflow_prompt = true;
    let project_id = create_synced_project(&s, &main).await;
    let _ = put_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        &json!({ "ticket_start": { "worktree": "none", "pre_worktree_command": "echo hi" } }),
        Some(&s.cookie),
    )
    .await;
    let card_id = create_ready_card(&s, &project_id, "Prompt failure").await;
    let body = tick(&s).await;
    assert_eq!(body["failed"], json!(1), "tick: {body}");
    let card = fetch_card(&s, &card_id).await;
    assert_eq!(card["list_kind"], json!("blocked"), "card: {card}");
    let err = card["last_error"].as_str().unwrap_or("");
    assert!(
        err.contains("plugin") || err.contains("workflow command support"),
        "error must be actionable about the host plugin/capability: {err}"
    );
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
    let prompts = workflow_prompts(&s.fake);
    assert!(prompts.iter().any(|p| p.command.contains("first")));
    assert!(prompts.iter().any(|p| p.command.contains("second")));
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
    let prompts = workflow_prompts(&s.fake);
    assert_eq!(
        prompts.len(),
        2,
        "expected pre + post host prompts: {prompts:?}"
    );
    assert_eq!(prompts[0].command, "printf pre >> hooks.txt");
    assert_eq!(prompts[0].cwd, main.display().to_string());
    assert_eq!(prompts[1].command, "printf post >> hooks.txt");
    assert_eq!(prompts[1].cwd, main.display().to_string());
    assert_eq!(prompts[1].env["BOARD_CARD_ID"], json!(card_id));
    assert_eq!(
        prompts[1].env["BOARD_TICKET_WORKTREE"],
        json!(worktree.display().to_string())
    );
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
    let prompts = workflow_prompts(&s.fake);
    assert_eq!(
        prompts.len(),
        3,
        "expected pre/test/post prompts: {prompts:?}"
    );
    for p in &prompts {
        assert_eq!(
            p.session_id, existing,
            "all landing commands should reuse the usable implementer session: {p:?}"
        );
    }
    // Explicit command cwd is preserved even though the implementer session's
    // own cwd is the ticket worktree.
    assert_eq!(prompts[0].cwd, main.display().to_string());
    assert!(
        prompts[1].cwd.contains(".board-landings"),
        "test command should run in the isolated landing worktree: {}",
        prompts[1].cwd
    );
    assert_eq!(prompts[2].cwd, main.display().to_string());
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

async fn run_fallback_scenario(
    kind: &str,
) -> (Vec<WorkflowPrompt>, Vec<String>, Vec<String>, String) {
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
    let prompts = workflow_prompts(&s.fake);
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
        "{kind}: must not prompt the unusable implementer session: {prompts:?}"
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
            .all(|dir| dir == &main.display().to_string()),
        "{kind}: short-lived fallback sessions should be created in the project main checkout: {:?}",
        st.created_session_directories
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
    let prompts = workflow_prompts(&s.fake);
    assert_eq!(
        prompts.len(),
        1,
        "expected one pre-worktree prompt: {prompts:?}"
    );
    let setup_session = prompts[0].session_id.clone();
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
    let implementer_prompts: Vec<&String> = st
        .prompts
        .iter()
        .filter(|(sid, text)| sid == &setup_session && !text.contains("```board-workflow"))
        .map(|(_, text)| text)
        .collect();
    assert_eq!(
        implementer_prompts.len(),
        1,
        "the same session should receive the implementer task prompt after the hook"
    );
    assert!(
        implementer_prompts[0].contains("Pre worktree moves session"),
        "implementer prompt should be the card task: {:?}",
        implementer_prompts[0]
    );
    assert_eq!(
        std::fs::read_to_string(main.join("marker.txt")).unwrap_or_default(),
        "pre"
    );
}
