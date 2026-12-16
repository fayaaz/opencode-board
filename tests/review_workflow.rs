//! Project-configurable review workflows: human (default), AI and hybrid.
//! Covers settings persistence/patch/reset, AI approve/request-changes/
//! needs-human, hybrid mode, bounded review loops, landing integration and
//! reviewer failure/timeout handling.

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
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
        "opencode-board-review-workflow-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-review-root-{}",
        Uuid::new_v4()
    ));
    std::fs::create_dir_all(&root).expect("temp root creatable");
    std::fs::canonicalize(&root).expect("temp root canonicalizes")
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum ReviewerScript {
    #[default]
    None,
    ProgressThenTerminal {
        terminal_after_ms: u64,
    },
    ProgressThenFrozen {
        progress_ms: u64,
    },
    ContinuousProgress,
}

#[derive(Default)]
struct FakeState {
    session_counter: usize,
    messages: HashMap<String, Vec<(String, String)>>,
    prompts: Vec<(String, String)>,
    agent_bodies: Vec<String>,
    model_bodies: Vec<String>,
    interrupts: Vec<String>,
    replies: VecDeque<String>,
    card_messages: Vec<String>,
    diff: Value,
    fail_prompt: bool,
    fail_create_session: bool,
    reviewer_active: bool,
    reviewer_script: ReviewerScript,
    reviewer_prompt_at: Option<std::time::Instant>,
    reviewer_fetch_counter: u64,
}

fn reviewer_progress_item(counter: u64) -> Value {
    json!({
        "id": "msg_rev_progress",
        "role": "assistant",
        "finish": "tool-calls",
        "time": { "created": 1000.0 },
        "content": [
            { "type": "text", "text": format!("still reviewing progress {counter}") },
            {
                "type": "tool",
                "name": "shell",
                "state": { "status": "running", "input": { "command": format!("step {counter}") } }
            }
        ],
    })
}

fn reviewer_frozen_item() -> Value {
    json!({
        "id": "msg_rev_progress",
        "role": "assistant",
        "finish": "tool-calls",
        "time": { "created": 1000.0 },
        "content": [
            { "type": "text", "text": "still reviewing progress frozen" },
            {
                "type": "tool",
                "name": "shell",
                "state": { "status": "running", "input": { "command": "step frozen" } }
            }
        ],
    })
}

fn reviewer_terminal_item() -> Value {
    json!({
        "id": "msg_rev_terminal",
        "role": "assistant",
        "finish": "stop",
        "time": { "created": 2000.0, "completed": 2001.0 },
        "content": [{
            "type": "text",
            "text": "REVIEW_VERDICT: approve\nREVIEW_FEEDBACK: Progressed past the idle window and finished correctly."
        }],
    })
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
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mut st = state.lock().expect("fake state lock");
    if st.fail_create_session {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "session create failed" })),
        ));
    }
    st.session_counter += 1;
    let id = format!("rev_ses_{}", st.session_counter);
    st.messages.entry(id.clone()).or_default();
    Ok(Json(json!({ "data": { "id": id } })))
}

async fn fake_session_agent(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    let mut st = state.lock().expect("fake state lock");
    st.agent_bodies.push(format!("{id}:{raw}"));
    Ok(Json(json!({ "data": {} })))
}

async fn fake_session_model(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    let mut st = state.lock().expect("fake state lock");
    st.model_bodies.push(format!("{id}:{raw}"));
    Ok(Json(json!({ "data": {} })))
}

fn parse_workflow_block(text: &str) -> Option<Value> {
    let marker = "```board-workflow";
    let start = text.find(marker)? + marker.len();
    let rest = &text[start..];
    let rest = rest.strip_prefix('\n').or_else(|| rest.strip_prefix("\r\n")).unwrap_or(rest);
    let end = rest.find("```")?;
    serde_json::from_str(rest[..end].trim()).ok()
}

fn spawn_fake_host_workflow(block: Value) {
    tokio::spawn(async move {
        let run_id = block["run_id"].as_str().unwrap_or("").to_owned();
        let token = block["token"].as_str().unwrap_or("").to_owned();
        let command = block["command"].as_str().unwrap_or("").to_owned();
        let cwd = block["cwd"].as_str().unwrap_or("").to_owned();
        let callback_url = block["callback_url"].as_str().unwrap_or("").to_owned();
        let timeout_secs = block["timeout_seconds"].as_u64().unwrap_or(300).max(1);
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c").arg(&command).current_dir(&cwd).kill_on_drop(true);
        if let Some(env) = block.get("env").and_then(Value::as_object) {
            for (key, value) in env {
                if let Some(value) = value.as_str() {
                    cmd.env(key, value);
                }
            }
        }
        let started = std::time::Instant::now();
        let (exit_code, stdout, stderr, timed_out) = match tokio::time::timeout(
            std::time::Duration::from_secs(timeout_secs),
            cmd.output(),
        )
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
    let workflow_block = parse_workflow_block(&text);
    let mut st = state.lock().expect("fake state lock");
    if st.fail_prompt {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "prompt failed" })),
        ));
    }
    st.prompts.push((id.clone(), text.clone()));
    if workflow_block.is_none() && id != "card_ses_1" {
        if st.reviewer_script != ReviewerScript::None {
            st.reviewer_prompt_at = Some(std::time::Instant::now());
            st.reviewer_fetch_counter = 0;
        }
        if let Some(reply) = st.replies.pop_front() {
            st.messages
                .entry(id)
                .or_default()
                .push(("assistant".to_owned(), reply));
        }
    }
    drop(st);
    if let Some(block) = workflow_block {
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

async fn fake_session_messages(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mut st = state.lock().expect("fake state lock");
    if id != "card_ses_1" && st.reviewer_script != ReviewerScript::None {
        st.reviewer_fetch_counter += 1;
        let counter = st.reviewer_fetch_counter;
        let elapsed_ms = st
            .reviewer_prompt_at
            .map(|started| started.elapsed().as_millis() as u64)
            .unwrap_or(0);
        let item = match &st.reviewer_script {
            ReviewerScript::ProgressThenTerminal { terminal_after_ms }
                if elapsed_ms >= *terminal_after_ms =>
            {
                reviewer_terminal_item()
            }
            ReviewerScript::ProgressThenFrozen { progress_ms } if elapsed_ms >= *progress_ms => {
                reviewer_frozen_item()
            }
            _ => reviewer_progress_item(counter),
        };
        return Ok(Json(json!({ "data": [item] })));
    }
    let entries: Vec<(String, String)> = if id == "card_ses_1" {
        st.card_messages
            .iter()
            .map(|text| ("assistant".to_owned(), text.clone()))
            .collect()
    } else {
        st.messages.get(&id).cloned().unwrap_or_default()
    };
    let total = entries.len();
    let data: Vec<Value> = entries
        .iter()
        .enumerate()
        .map(|(index, (role, text))| {
            let mut item = json!({
                "id": format!("msg_{index}"),
                "role": role,
                "content": [{ "type": "text", "text": text }],
                "time": { "created": 1000.0 + index as f64 },
            });
            if role == "assistant" {
                item["finish"] = json!(if index + 1 == total { "stop" } else { "tool-calls" });
            }
            item
        })
        .collect();
    Ok(Json(json!({ "data": data })))
}

async fn fake_session_diff(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let st = state.lock().expect("fake state lock");
    Ok(Json(st.diff.clone()))
}

async fn fake_interrupt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    state.lock().expect("fake state lock").interrupts.push(id);
    Ok(Json(json!({ "data": {} })))
}

async fn fake_active(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let st = state.lock().expect("fake state lock");
    if !st.reviewer_active {
        return Ok(Json(json!({ "data": {} })));
    }
    let mut data = serde_json::Map::new();
    for index in 1..=st.session_counter {
        data.insert(format!("rev_ses_{index}"), json!({}));
    }
    Ok(Json(json!({ "data": data })))
}

async fn fake_session_list(headers: HeaderMap) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!({ "data": [] })))
}

async fn spawn_fake_opencode() -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState::default()));
    let app = Router::new()
        .route("/api/session", post(fake_create_session).get(fake_session_list))
        .route("/api/session/active", get(fake_active))
        .route("/api/session/{id}/agent", post(fake_session_agent))
        .route("/api/session/{id}/model", post(fake_session_model))
        .route("/api/session/{id}/prompt", post(fake_session_prompt))
        .route("/api/session/{id}/message", get(fake_session_messages))
        .route("/api/session/{id}/diff", get(fake_session_diff))
        .route("/api/session/{id}/interrupt", post(fake_interrupt))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fake opencode binds");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://127.0.0.1:{}", addr.port()), state)
}

async fn send(app: Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = app.oneshot(request).await.expect("service responds");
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
        .expect("Set-Cookie header")
        .to_str()
        .expect("valid utf8");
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
    let mut builder = Request::builder().method(method).uri(uri);
    if payload.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    let body = match payload {
        Some(payload) => Body::from(serde_json::to_string(payload).expect("serialize")),
        None => Body::empty(),
    };
    let request = builder.body(body).expect("request builds");
    let (status, headers, bytes) = send(app, request).await;
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, value)
}

async fn get_json(app: Router, uri: &str, cookie: &str) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "GET", uri, Some(cookie), None).await
}

async fn post_json(app: Router, uri: &str, payload: &Value, cookie: &str) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "POST", uri, Some(cookie), Some(payload)).await
}

async fn put_json(app: Router, uri: &str, payload: &Value, cookie: &str) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "PUT", uri, Some(cookie), Some(payload)).await
}

async fn patch_json(app: Router, uri: &str, payload: &Value, cookie: &str) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "PATCH", uri, Some(cookie), Some(payload)).await
}

struct Setup {
    app: Router,
    cookie: String,
    fake: Arc<Mutex<FakeState>>,
    db_url: String,
    root: PathBuf,
}

async fn bootstrap_with_config(
    root: PathBuf,
    config_edit: impl FnOnce(&mut Config),
) -> Setup {
    let db_url = temp_database_url();
    let (fake_url, fake) = spawn_fake_opencode().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("board test listener binds");
    let board_addr = listener.local_addr().expect("board test listener addr");
    let mut config = Config::for_test(&db_url);
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    config.project_roots = vec![root.clone()];
    config.review_timeout_secs = 5;
    config.review_poll_interval_ms = 10;
    config.board_url = Some(format!("http://127.0.0.1:{}", board_addr.port()));
    config_edit(&mut config);
    let app = build_app(config).await.expect("build_app succeeds");
    let serve_app = app.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, serve_app).await;
    });
    let (status, headers, body) = request_json(
        app.clone(),
        "POST",
        "/api/auth/bootstrap",
        None,
        Some(&json!({ "email": EMAIL, "name": NAME, "password": PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "bootstrap: {body}");
    let cookie = session_cookie_pair(&headers);
    Setup {
        app,
        cookie,
        fake,
        db_url,
        root,
    }
}

async fn setup() -> Setup {
    bootstrap_with_config(temp_root(), |_| {}).await
}

async fn create_project(s: &Setup, name: &str, dir: &Path) -> String {
    std::fs::create_dir_all(dir).expect("project dir");
    let canonical = std::fs::canonicalize(dir).expect("canonicalize project dir");
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/projects",
        &json!({ "name": name, "directory": canonical.display().to_string() }),
        &s.cookie,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create project: {body}");
    body["id"].as_str().expect("project id").to_owned()
}

async fn put_settings(s: &Setup, project_id: &str, payload: &Value) -> Value {
    let (status, _h, body) = put_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        payload,
        &s.cookie,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "PUT settings: {body}");
    body
}

async fn create_review_card(s: &Setup, project_id: &str, title: &str) -> String {
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/cards",
        &json!({
            "project_id": project_id,
            "title": title,
            "description": "Implement the requested change and tests.",
        }),
        &s.cookie,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create card: {body}");
    let card_id = body["id"].as_str().expect("card id").to_owned();
    let (status, _h, body) = patch_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "list_kind": "review" }),
        &s.cookie,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "move to review: {body}");
    card_id
}

async fn tick(s: &Setup) {
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/coordinator/tick",
        &json!({}),
        &s.cookie,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "tick: {body}");
}

async fn fetch_card(s: &Setup, card_id: &str) -> Value {
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &s.cookie,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "get card: {body}");
    body
}

async fn list_comments(s: &Setup, card_id: &str) -> Vec<Value> {
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/comments"),
        &s.cookie,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "comments: {body}");
    body.as_array().cloned().unwrap_or_default()
}

async fn wait_for_card<F>(s: &Setup, card_id: &str, mut pred: F, what: &str) -> Value
where
    F: FnMut(&Value) -> bool,
{
    for _ in 0..200 {
        let card = fetch_card(s, card_id).await;
        if pred(&card) {
            return card;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let card = fetch_card(s, card_id).await;
    panic!("timed out waiting for {what}; last card: {card}");
}

async fn wait_for_card_within<F>(
    s: &Setup,
    card_id: &str,
    mut pred: F,
    what: &str,
    timeout: std::time::Duration,
) -> Value
where
    F: FnMut(&Value) -> bool,
{
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let card = fetch_card(s, card_id).await;
        if pred(&card) {
            return card;
        }
        if std::time::Instant::now() >= deadline {
            panic!("timed out waiting for {what} within {timeout:?}; last card: {card}");
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

fn configure_reviewer_script(s: &Setup, script: ReviewerScript) {
    let mut st = s.fake.lock().expect("fake lock");
    st.reviewer_active = true;
    st.reviewer_script = script;
}

async fn set_card_session(s: &Setup, card_id: &str, session_id: &str, worktree: Option<&str>) {
    let pool = sqlx::SqlitePool::connect(&s.db_url)
        .await
        .expect("db connects");
    sqlx::query("UPDATE cards SET session_id = ?, worktree_dir = ? WHERE id = ?")
        .bind(session_id)
        .bind(worktree)
        .bind(card_id)
        .execute(&pool)
        .await
        .expect("card session update");
    pool.close().await;
}

fn queue_replies(s: &Setup, replies: Vec<&str>) {
    s.fake
        .lock()
        .expect("fake lock")
        .replies
        .extend(replies.into_iter().map(str::to_owned));
}

fn prompts_to(s: &Setup, session_id: &str) -> Vec<String> {
    s.fake
        .lock()
        .expect("fake lock")
        .prompts
        .iter()
        .filter(|(id, _)| id == session_id)
        .map(|(_, text)| text.clone())
        .collect()
}

fn git_ok(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {:?} in {} failed: {}\n{}",
        args,
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

struct GitEnv {
    main_dir: PathBuf,
    worktree: PathBuf,
}

fn init_git_env(root: &Path) -> GitEnv {
    let main_dir = root.join("repo");
    std::fs::create_dir_all(&main_dir).expect("repo dir");
    git_ok(&main_dir, &["init", "-b", "main"]);
    git_ok(&main_dir, &["config", "user.email", "test@example.com"]);
    git_ok(&main_dir, &["config", "user.name", "Test User"]);
    std::fs::write(main_dir.join("README.md"), "initial\n").expect("write readme");
    git_ok(&main_dir, &["add", "README.md"]);
    git_ok(&main_dir, &["commit", "-m", "initial"]);
    let worktree = root.join("wt").join("task-review");
    git_ok(
        &main_dir,
        &[
            "worktree",
            "add",
            "--detach",
            worktree.to_str().expect("worktree utf8"),
            "HEAD",
        ],
    );
    // Commit a ticket change in the detached worktree.
    std::fs::write(worktree.join("feature.txt"), "hello\n").expect("write feature");
    git_ok(&worktree, &["add", "feature.txt"]);
    git_ok(&worktree, &["commit", "-m", "add feature"]);
    GitEnv {
        main_dir,
        worktree,
    }
}

// ---------------------------------------------------------------------------
// Settings persistence / patch / reset
// ---------------------------------------------------------------------------

#[tokio::test]
async fn review_settings_persist_patch_and_reset() {
    let s = setup().await;
    let project_id = create_project(&s, "Review Settings", &s.root.join("review-settings")).await;

    let (status, _h, defaults) = get_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        &s.cookie,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "defaults: {defaults}");
    assert_eq!(defaults["review"]["mode"], json!("human"));
    assert_eq!(defaults["review"]["context"], json!("transcript"));
    assert_eq!(defaults["review"]["on_request_changes"], json!("auto"));
    assert_eq!(defaults["review"]["max_rounds"], json!(3));
    assert_eq!(defaults["review"]["auto_approve"], json!(true));
    assert_eq!(defaults["settings"]["review"]["mode"], json!("human"));

    let saved = put_settings(
        &s,
        &project_id,
        &json!({
            "review": {
                "mode": "ai",
                "reviewer_agent": "reviewer",
                "reviewer_provider_id": "anthropic",
                "reviewer_model": "claude-sonnet-5",
                "reviewer_variant": "high",
                "context": "fresh",
                "prompt": "Review {{title}} carefully.",
                "on_request_changes": "human",
                "max_rounds": 2,
                "auto_approve": false
            }
        }),
    )
    .await;
    assert_eq!(saved["review"]["mode"], json!("ai"));
    assert_eq!(saved["review"]["reviewer_agent"], json!("reviewer"));
    assert_eq!(saved["review"]["reviewer_provider_id"], json!("anthropic"));
    assert_eq!(saved["review"]["reviewer_model"], json!("claude-sonnet-5"));
    assert_eq!(saved["review"]["reviewer_variant"], json!("high"));
    assert_eq!(saved["review"]["context"], json!("fresh"));
    assert_eq!(
        saved["review"]["prompt"],
        json!("Review {{title}} carefully.")
    );
    assert_eq!(saved["review"]["on_request_changes"], json!("human"));
    assert_eq!(saved["review"]["max_rounds"], json!(2));
    assert_eq!(saved["review"]["auto_approve"], json!(false));

    // Partial patch preserves untouched fields.
    let (status, _h, patched) = patch_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        &json!({ "review": { "mode": "hybrid", "max_rounds": 4 } }),
        &s.cookie,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "PATCH review: {patched}");
    assert_eq!(patched["review"]["mode"], json!("hybrid"));
    assert_eq!(patched["review"]["max_rounds"], json!(4));
    assert_eq!(patched["review"]["reviewer_agent"], json!("reviewer"));
    assert_eq!(patched["review"]["context"], json!("fresh"));
    assert_eq!(patched["review"]["on_request_changes"], json!("human"));

    // Reset array resets the review section to its defaults.
    let (status, _h, reset) = put_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        &json!({ "reset": ["review"] }),
        &s.cookie,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "reset review: {reset}");
    assert_eq!(reset["review"]["mode"], json!("human"));
    assert_eq!(reset["review"]["reviewer_agent"], json!(Value::Null));
    assert_eq!(reset["review"]["context"], json!("transcript"));
    assert_eq!(reset["review"]["on_request_changes"], json!("auto"));
    assert_eq!(reset["review"]["max_rounds"], json!(3));
    assert_eq!(reset["review"]["auto_approve"], json!(true));

    // Null section resets too.
    let _ = put_settings(&s, &project_id, &json!({ "review": { "mode": "ai" } })).await;
    let (status, _h, reset_null) = put_settings_allow_error(
        &s,
        &project_id,
        &json!({ "review": null }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "null reset review: {reset_null}");
    assert_eq!(reset_null["review"]["mode"], json!("human"));

    // Invalid values are rejected (and leave settings intact).
    let (status, _h, bad) = put_settings_allow_error(
        &s,
        &project_id,
        &json!({ "review": { "mode": "bogus" } }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "bad mode: {bad}");
    let (status, _h, persisted) = get_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        &s.cookie,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(persisted["review"]["mode"], json!("human"));
}

async fn put_settings_allow_error(s: &Setup, project_id: &str, payload: &Value) -> (StatusCode, HeaderMap, Value) {
    put_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        payload,
        &s.cookie,
    )
    .await
}

// ---------------------------------------------------------------------------
// Human default unchanged
// ---------------------------------------------------------------------------

#[tokio::test]
async fn default_human_mode_leaves_review_untouched() {
    let s = setup().await;
    let project_id = create_project(&s, "Human Default", &s.root.join("human")).await;
    let card_id = create_review_card(&s, &project_id, "Human review card").await;
    set_card_session(&s, &card_id, "card_ses_1", None).await;
    tick(&s).await;
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let card = fetch_card(&s, &card_id).await;
    assert_eq!(card["list_kind"], json!("review"), "card: {card}");
    assert_eq!(card["review_status"], Value::Null, "card: {card}");
    assert_eq!(card["review_verdict"], Value::Null, "card: {card}");
    assert_eq!(card["review_rounds"], json!(0), "card: {card}");
    let st = s.fake.lock().expect("fake lock");
    assert!(st.session_counter == 0, "no reviewer session in human mode");
    assert!(st.prompts.is_empty(), "no prompts in human mode");
}

// ---------------------------------------------------------------------------
// AI approve -> normal serialized landing job
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ai_review_approve_starts_landing_and_records_audit() {
    let root = temp_root();
    let git = init_git_env(&root);
    let s = bootstrap_with_config(root, |_| {}).await;
    let project_id = create_project(&s, "AI Approve", &git.main_dir).await;
    let _ = put_settings(
        &s,
        &project_id,
        &json!({
            "landing": { "strategy": "merge", "test_commands": ["true"] },
            "review": {
                "mode": "ai",
                "reviewer_agent": "reviewer",
                "reviewer_provider_id": "anthropic",
                "reviewer_model": "claude-sonnet-5",
                "reviewer_variant": "high",
                "auto_approve": true
            }
        }),
    )
    .await;
    let card_id = create_review_card(&s, &project_id, "AI approves and lands").await;
    set_card_session(
        &s,
        &card_id,
        "card_ses_1",
        Some(git.worktree.to_str().expect("worktree utf8")),
    )
    .await;
    {
        let mut st = s.fake.lock().expect("fake lock");
        st.card_messages = vec!["Implemented feature.txt and ran the tests.".to_owned()];
        st.diff = json!([{ "file": "feature.txt", "diff": "+hello" }]);
    }
    queue_replies(&s, vec!["REVIEW_VERDICT: approve\nREVIEW_FEEDBACK: Looks good and tests pass."]);

    tick(&s).await;
    let card = wait_for_card(
        &s,
        &card_id,
        |card| card["landing_status"] == json!("landed"),
        "AI approve landing",
    )
    .await;
    assert_eq!(card["list_kind"], json!("done"), "card: {card}");
    assert_eq!(card["review_verdict"], json!("approve"));
    assert_eq!(card["review_status"], json!("approved"));
    assert_eq!(card["review_agent"], json!("reviewer"));
    assert_eq!(card["review_provider_id"], json!("anthropic"));
    assert_eq!(card["review_model"], json!("claude-sonnet-5"));
    assert_eq!(card["review_variant"], json!("high"));
    assert_eq!(card["review_rounds"], json!(1));
    let review_session_id = card["review_session_id"]
        .as_str()
        .expect("review session id recorded")
        .to_owned();
    assert_eq!(review_session_id, "rev_ses_1");
    assert!(
        git.main_dir.join("feature.txt").exists(),
        "AI approve must run the normal landing merge"
    );
    let comments = list_comments(&s, &card_id).await;
    let bodies: Vec<String> = comments
        .iter()
        .filter_map(|c| c["body"].as_str().map(str::to_owned))
        .collect();
    assert!(
        bodies
            .iter()
            .any(|b| b.contains("AI review verdict: approve")
                && b.contains("Reviewer agent: reviewer")
                && b.contains("rev_ses_1")),
        "expected structured verdict comment, got: {bodies:?}"
    );
    // Reviewer prompt included card context, transcript, diff and test context.
    let reviewer_prompts = prompts_to(&s, &review_session_id);
    assert_eq!(reviewer_prompts.len(), 1, "one reviewer prompt");
    let prompt = &reviewer_prompts[0];
    assert!(prompt.contains("AI approves and lands"), "{prompt}");
    assert!(prompt.contains("Implemented feature.txt"), "{prompt}");
    assert!(prompt.contains("feature.txt"), "{prompt}");
    assert!(prompt.contains("true"), "test context: {prompt}");
    {
        let st = s.fake.lock().expect("fake lock");
        assert_eq!(
            st.agent_bodies
                .iter()
                .filter(|body| body.contains("\"agent\":\"reviewer\""))
                .count(),
            1,
            "reviewer agent assigned: {:?}",
            st.agent_bodies
        );
        let model_body: Value = serde_json::from_str(
            st.model_bodies[0]
                .split_once(':')
                .map(|(_, rest)| rest)
                .unwrap_or(&st.model_bodies[0]),
        )
        .expect("model body json");
        assert_eq!(model_body["model"]["providerID"], json!("anthropic"));
        assert_eq!(model_body["model"]["id"], json!("claude-sonnet-5"));
        assert_eq!(model_body["model"]["variant"], json!("high"));
    }
}

#[tokio::test]
async fn ai_approve_respects_landing_preflight_and_test_gate() {
    let root = temp_root();
    let git = init_git_env(&root);
    let s = bootstrap_with_config(root, |_| {}).await;
    let project_id = create_project(&s, "AI Failing Gate", &git.main_dir).await;
    let _ = put_settings(
        &s,
        &project_id,
        &json!({
            "landing": { "strategy": "merge", "test_commands": ["exit 9"] },
            "review": { "mode": "ai", "reviewer_agent": "reviewer", "auto_approve": true }
        }),
    )
    .await;
    let card_id = create_review_card(&s, &project_id, "AI approve with failing gate").await;
    set_card_session(
        &s,
        &card_id,
        "card_ses_1",
        Some(git.worktree.to_str().expect("worktree utf8")),
    )
    .await;
    queue_replies(&s, vec!["REVIEW_VERDICT: approve\nREVIEW_FEEDBACK: looks fine"]);

    tick(&s).await;
    let card = wait_for_card(
        &s,
        &card_id,
        |card| card["landing_status"] == json!("failed"),
        "landing test gate failure",
    )
    .await;
    assert_eq!(card["list_kind"], json!("review"), "card stays in review: {card}");
    assert_eq!(card["review_verdict"], json!("approve"));
    assert!(
        !git.main_dir.join("feature.txt").exists(),
        "failing landing test gate must abort before main moves"
    );
}

#[tokio::test]
async fn ai_review_approve_without_auto_approve_waits_for_human() {
    let s = setup().await;
    let project_id = create_project(&s, "AI Await Human", &s.root.join("await-human")).await;
    let _ = put_settings(
        &s,
        &project_id,
        &json!({
            "review": {
                "mode": "ai",
                "reviewer_agent": "reviewer",
                "auto_approve": false
            }
        }),
    )
    .await;
    let card_id = create_review_card(&s, &project_id, "AI approve awaiting human").await;
    set_card_session(&s, &card_id, "card_ses_1", None).await;
    queue_replies(&s, vec!["{\"verdict\":\"approve\",\"feedback\":\"Ready to land\"}"]);

    tick(&s).await;
    let card = wait_for_card(
        &s,
        &card_id,
        |card| card["review_status"] == json!("approved"),
        "AI approved pending human",
    )
    .await;
    assert_eq!(card["list_kind"], json!("review"), "card: {card}");
    assert_eq!(card["review_verdict"], json!("approve"));
    assert_eq!(card["landing_status"], Value::Null);
    // Human approval still starts the normal path (non-git here -> Done).
    let (status, _h, approved) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/approve"),
        &json!({}),
        &s.cookie,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "human approve: {approved}");
    assert_eq!(approved["list_kind"], json!("done"), "approved: {approved}");
}

// ---------------------------------------------------------------------------
// Request changes: auto loop with max_rounds, human mode, needs_human
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ai_request_changes_auto_sends_feedback_and_stops_at_max_rounds() {
    let s = setup().await;
    let project_id = create_project(&s, "Auto Loop", &s.root.join("auto-loop")).await;
    let _ = put_settings(
        &s,
        &project_id,
        &json!({
            "review": {
                "mode": "ai",
                "reviewer_agent": "reviewer",
                "on_request_changes": "auto",
                "max_rounds": 1
            }
        }),
    )
    .await;
    let card_id = create_review_card(&s, &project_id, "AI requests changes").await;
    set_card_session(&s, &card_id, "card_ses_1", None).await;
    queue_replies(
        &s,
        vec!["REVIEW_VERDICT: request_changes\nREVIEW_FEEDBACK: Add a regression test."],
    );

    tick(&s).await;
    let card = wait_for_card(
        &s,
        &card_id,
        |card| card["list_kind"] == json!("in_progress"),
        "card returned to in_progress",
    )
    .await;
    assert_eq!(card["review_status"], json!("request_changes"));
    assert_eq!(card["review_verdict"], json!("request_changes"));
    assert_eq!(card["review_rounds"], json!(1));
    let card_prompts = prompts_to(&s, "card_ses_1");
    assert_eq!(card_prompts.len(), 1, "feedback sent to card session");
    assert!(
        card_prompts[0].contains("Add a regression test."),
        "prompt carries reviewer feedback: {card_prompts:?}"
    );
    let comments = list_comments(&s, &card_id).await;
    assert!(
        comments
            .iter()
            .any(|c| c["body"].as_str().unwrap_or("").contains("AI review verdict: request_changes")),
        "verdict comment posted: {comments:?}"
    );

    // The agent finishes and the card reaches Review again; the second
    // request_changes exceeds max_rounds=1 and must stay in Review for a human.
    let (status, _h, body) = patch_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "list_kind": "review" }),
        &s.cookie,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "back to review: {body}");
    queue_replies(
        &s,
        vec!["REVIEW_VERDICT: request_changes\nREVIEW_FEEDBACK: Still missing tests."],
    );
    tick(&s).await;
    let card = wait_for_card(
        &s,
        &card_id,
        |card| card["review_status"] == json!("needs_human"),
        "round limit leaves card for human",
    )
    .await;
    assert_eq!(card["list_kind"], json!("review"), "card: {card}");
    assert_eq!(card["review_verdict"], json!("request_changes"));
    assert_eq!(card["review_rounds"], json!(2));
    assert_eq!(
        prompts_to(&s, "card_ses_1").len(),
        1,
        "round limit must not auto-send another feedback prompt"
    );
    let comments = list_comments(&s, &card_id).await;
    assert!(
        comments.iter().any(|c| c["body"]
            .as_str()
            .unwrap_or("")
            .contains("round limit")),
        "comments should explain the round limit: {comments:?}"
    );
}

#[tokio::test]
async fn ai_request_changes_respects_human_setting() {
    let s = setup().await;
    let project_id = create_project(&s, "Leave Human", &s.root.join("leave-human")).await;
    let _ = put_settings(
        &s,
        &project_id,
        &json!({
            "review": {
                "mode": "ai",
                "reviewer_agent": "reviewer",
                "on_request_changes": "human",
                "max_rounds": 5
            }
        }),
    )
    .await;
    let card_id = create_review_card(&s, &project_id, "AI changes for human").await;
    set_card_session(&s, &card_id, "card_ses_1", None).await;
    queue_replies(
        &s,
        vec!["REVIEW_VERDICT: request_changes\nREVIEW_FEEDBACK: Please fix the edge case."],
    );

    tick(&s).await;
    let card = wait_for_card(
        &s,
        &card_id,
        |card| card["review_status"] == json!("needs_human"),
        "request_changes left for human",
    )
    .await;
    assert_eq!(card["list_kind"], json!("review"), "card: {card}");
    assert_eq!(card["review_verdict"], json!("request_changes"));
    assert!(
        prompts_to(&s, "card_ses_1").is_empty(),
        "on_request_changes=human must not prompt the card session"
    );
}

#[tokio::test]
async fn ai_review_needs_human_leaves_verdict_visible() {
    let s = setup().await;
    let project_id = create_project(&s, "Needs Human", &s.root.join("needs-human")).await;
    let _ = put_settings(
        &s,
        &project_id,
        &json!({
            "review": { "mode": "ai", "reviewer_agent": "reviewer" }
        }),
    )
    .await;
    let card_id = create_review_card(&s, &project_id, "AI needs human decision").await;
    set_card_session(&s, &card_id, "card_ses_1", None).await;
    queue_replies(
        &s,
        vec!["REVIEW_VERDICT: needs_human\nREVIEW_FEEDBACK: Product decision required."],
    );

    tick(&s).await;
    let card = wait_for_card(
        &s,
        &card_id,
        |card| card["review_status"] == json!("needs_human"),
        "AI needs human verdict",
    )
    .await;
    assert_eq!(card["list_kind"], json!("review"), "card: {card}");
    assert_eq!(card["review_verdict"], json!("needs_human"));
    assert_eq!(card["review_feedback"], json!("Product decision required."));
    let comments = list_comments(&s, &card_id).await;
    assert!(
        comments.iter().any(|c| c["body"]
            .as_str()
            .unwrap_or("")
            .contains("Product decision required.")),
        "feedback visible in comment: {comments:?}"
    );
}

// ---------------------------------------------------------------------------
// Hybrid mode: AI advisory, human final approval
// ---------------------------------------------------------------------------

#[tokio::test]
async fn hybrid_mode_never_auto_lands_and_keeps_human_approval() {
    let s = setup().await;
    let project_id = create_project(&s, "Hybrid Mode", &s.root.join("hybrid")).await;
    let _ = put_settings(
        &s,
        &project_id,
        &json!({
            "review": {
                "mode": "hybrid",
                "reviewer_agent": "reviewer",
                "auto_approve": true
            }
        }),
    )
    .await;
    let card_id = create_review_card(&s, &project_id, "Hybrid review card").await;
    set_card_session(&s, &card_id, "card_ses_1", None).await;
    queue_replies(&s, vec!["REVIEW_VERDICT: approve\nREVIEW_FEEDBACK: Advisory approval."]);

    tick(&s).await;
    let card = wait_for_card(
        &s,
        &card_id,
        |card| card["review_status"] == json!("approved"),
        "hybrid advisory approval",
    )
    .await;
    assert_eq!(card["list_kind"], json!("review"), "card stays for human: {card}");
    assert_eq!(card["review_verdict"], json!("approve"));
    assert_eq!(card["landing_status"], Value::Null, "hybrid must not auto-land");
    let comments = list_comments(&s, &card_id).await;
    assert!(
        comments.iter().any(|c| c["body"]
            .as_str()
            .unwrap_or("")
            .to_ascii_lowercase()
            .contains("hybrid")),
        "comment explains hybrid advisory verdict: {comments:?}"
    );
    // Human can still request changes / approve. Approve proceeds normally.
    let (status, _h, approved) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/approve"),
        &json!({}),
        &s.cookie,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "human approve in hybrid: {approved}");
    assert_eq!(approved["list_kind"], json!("done"));
}

// ---------------------------------------------------------------------------
// Reviewer failure / timeout handling
// ---------------------------------------------------------------------------

#[tokio::test]
async fn reviewer_timeout_marks_failed_needs_human_and_leaves_review() {
    let s = bootstrap_with_config(temp_root(), |config| {
        config.review_timeout_secs = 1;
        config.review_poll_interval_ms = 10;
    })
    .await;
    let project_id = create_project(&s, "Timeout Review", &s.root.join("timeout")).await;
    let _ = put_settings(
        &s,
        &project_id,
        &json!({
            "review": { "mode": "ai", "reviewer_agent": "reviewer" }
        }),
    )
    .await;
    let card_id = create_review_card(&s, &project_id, "Reviewer times out").await;
    set_card_session(&s, &card_id, "card_ses_1", None).await;
    // No reply queued -> reviewer session never produces a reply and times out.

    tick(&s).await;
    let card = wait_for_card(
        &s,
        &card_id,
        |card| card["review_status"] == json!("failed"),
        "reviewer timeout failure",
    )
    .await;
    assert_eq!(card["list_kind"], json!("review"), "card stays in review: {card}");
    assert_eq!(card["review_verdict"], json!("needs_human"));
    assert!(
        card["review_error"]
            .as_str()
            .unwrap_or("")
            .contains("timed out"),
        "review_error names timeout: {card}"
    );
    assert_eq!(card["review_agent"], json!("reviewer"));
    assert!(
        s.fake
            .lock()
            .expect("fake lock")
            .interrupts
            .iter()
            .any(|id| id == "rev_ses_1"),
        "timed-out reviewer session is interrupted"
    );
    let comments = list_comments(&s, &card_id).await;
    assert!(
        comments.iter().any(|c| c["body"]
            .as_str()
            .unwrap_or("")
            .contains("AI review failed")
            && c["body"].as_str().unwrap_or("").contains("needs_human")),
        "failure comment explains needs_human: {comments:?}"
    );
}

#[tokio::test]
async fn reviewer_prompt_failure_marks_failed_needs_human() {
    let s = setup().await;
    let project_id = create_project(&s, "Prompt Failure", &s.root.join("prompt-failure")).await;
    let _ = put_settings(
        &s,
        &project_id,
        &json!({
            "review": { "mode": "ai", "reviewer_agent": "reviewer" }
        }),
    )
    .await;
    let card_id = create_review_card(&s, &project_id, "Reviewer prompt fails").await;
    s.fake.lock().expect("fake lock").fail_prompt = true;

    tick(&s).await;
    let card = wait_for_card(
        &s,
        &card_id,
        |card| card["review_status"] == json!("failed"),
        "reviewer prompt failure",
    )
    .await;
    assert_eq!(card["list_kind"], json!("review"), "card: {card}");
    assert_eq!(card["review_verdict"], json!("needs_human"));
    assert!(
        card["review_error"]
            .as_str()
            .unwrap_or("")
            .contains("prompt"),
        "review_error names prompt failure: {card}"
    );
}

// ---------------------------------------------------------------------------
// Reviewer timeout is an idle/no-progress timeout (reset by progress),
// bounded by an overall 10x cap — not a fixed wall-clock deadline
// ---------------------------------------------------------------------------

#[tokio::test]
async fn reviewer_progress_past_idle_timeout_is_not_interrupted() {
    let s = bootstrap_with_config(temp_root(), |config| {
        config.review_timeout_secs = 1;
        config.review_poll_interval_ms = 10;
    })
    .await;
    let project_id =
        create_project(&s, "Progress Past Idle", &s.root.join("progress-past-idle")).await;
    let _ = put_settings(
        &s,
        &project_id,
        &json!({
            "review": {
                "mode": "ai",
                "reviewer_agent": "reviewer",
                "auto_approve": false
            }
        }),
    )
    .await;
    let card_id = create_review_card(&s, &project_id, "Reviewer progresses past idle window").await;
    set_card_session(&s, &card_id, "card_ses_1", None).await;
    // Session stays active and its transcript keeps changing (new text +
    // running tool part on every poll) for ~1.6s, then returns a terminal
    // approve reply. With a 1s idle timeout this must not be interrupted.
    configure_reviewer_script(
        &s,
        ReviewerScript::ProgressThenTerminal {
            terminal_after_ms: 1600,
        },
    );

    let started = std::time::Instant::now();
    tick(&s).await;
    let card = wait_for_card_within(
        &s,
        &card_id,
        |card| {
            card["review_status"] == json!("approved") || card["review_status"] == json!("failed")
        },
        "reviewer progress past idle outcome",
        std::time::Duration::from_secs(6),
    )
    .await;
    let elapsed = started.elapsed();
    assert_eq!(
        card["review_status"],
        json!("approved"),
        "actively progressing reviewer must not be interrupted at the fixed 1s deadline; elapsed {elapsed:?} card: {card}"
    );
    assert_eq!(card["review_verdict"], json!("approve"), "card: {card}");
    assert!(
        elapsed >= std::time::Duration::from_millis(1400),
        "reviewer should run past the 1s idle window while progressing; elapsed {elapsed:?} card: {card}"
    );
    let review_error = card["review_error"].as_str().unwrap_or("");
    assert!(
        !review_error.contains("timed out"),
        "progressing reviewer must not record a timeout; card: {card}"
    );
    {
        let st = s.fake.lock().expect("fake lock");
        assert!(
            !st.interrupts.iter().any(|id| id == "rev_ses_1"),
            "progressing reviewer session must not be interrupted; interrupts: {:?}",
            st.interrupts
        );
    }
}

#[tokio::test]
async fn reviewer_idle_timeout_fires_after_progress_stops() {
    let s = bootstrap_with_config(temp_root(), |config| {
        config.review_timeout_secs = 1;
        config.review_poll_interval_ms = 10;
    })
    .await;
    let project_id = create_project(
        &s,
        "Idle After Progress",
        &s.root.join("idle-after-progress"),
    )
    .await;
    let _ = put_settings(
        &s,
        &project_id,
        &json!({
            "review": {
                "mode": "ai",
                "reviewer_agent": "reviewer",
                "auto_approve": false
            }
        }),
    )
    .await;
    let card_id = create_review_card(&s, &project_id, "Reviewer goes idle after progress").await;
    set_card_session(&s, &card_id, "card_ses_1", None).await;
    // Session stays active, progresses for ~600ms, then its transcript
    // freezes (still active, running tool part, no terminal reply). The
    // idle timeout should fire ~1s after that last progress (~1.6s after
    // the prompt), not at the fixed 1s wall-clock mark from the start.
    configure_reviewer_script(&s, ReviewerScript::ProgressThenFrozen { progress_ms: 600 });

    let started = std::time::Instant::now();
    tick(&s).await;
    let card = wait_for_card_within(
        &s,
        &card_id,
        |card| card["review_status"] == json!("failed"),
        "reviewer idle timeout after progress stops",
        std::time::Duration::from_secs(6),
    )
    .await;
    let elapsed = started.elapsed();
    assert_eq!(
        card["list_kind"],
        json!("review"),
        "card stays in review: {card}"
    );
    assert_eq!(card["review_verdict"], json!("needs_human"), "card: {card}");
    assert!(
        card["review_error"]
            .as_str()
            .unwrap_or("")
            .contains("timed out"),
        "review_error names timeout: {card}"
    );
    assert!(
        s.fake
            .lock()
            .expect("fake lock")
            .interrupts
            .iter()
            .any(|id| id == "rev_ses_1"),
        "idle-timed-out reviewer session is interrupted"
    );
    assert!(
        elapsed >= std::time::Duration::from_millis(1400),
        "idle timeout must be measured from last progress (~600ms of progress + 1s idle), not the fixed wall-clock deadline from the start; elapsed {elapsed:?} card: {card}"
    );
}

#[tokio::test]
async fn reviewer_overall_cap_bounds_continuous_progress() {
    let s = bootstrap_with_config(temp_root(), |config| {
        config.review_timeout_secs = 1;
        config.review_poll_interval_ms = 10;
    })
    .await;
    let project_id = create_project(&s, "Overall Cap", &s.root.join("overall-cap")).await;
    let _ = put_settings(
        &s,
        &project_id,
        &json!({
            "review": {
                "mode": "ai",
                "reviewer_agent": "reviewer",
                "auto_approve": false
            }
        }),
    )
    .await;
    let card_id = create_review_card(&s, &project_id, "Reviewer never stops progressing").await;
    set_card_session(&s, &card_id, "card_ses_1", None).await;
    // Session stays active and keeps changing its transcript on every
    // poll forever. The 1s idle timeout must keep resetting, but the
    // overall cap (10x = 10s) must eventually interrupt it.
    configure_reviewer_script(&s, ReviewerScript::ContinuousProgress);

    let started = std::time::Instant::now();
    tick(&s).await;
    let card = wait_for_card_within(
        &s,
        &card_id,
        |card| card["review_status"] == json!("failed"),
        "reviewer overall cap bounds continuous progress",
        std::time::Duration::from_secs(25),
    )
    .await;
    let elapsed = started.elapsed();
    assert_eq!(
        card["list_kind"],
        json!("review"),
        "card stays in review: {card}"
    );
    assert_eq!(card["review_verdict"], json!("needs_human"), "card: {card}");
    assert!(
        card["review_error"]
            .as_str()
            .unwrap_or("")
            .contains("timed out"),
        "review_error names timeout at overall cap: {card}"
    );
    assert!(
        s.fake
            .lock()
            .expect("fake lock")
            .interrupts
            .iter()
            .any(|id| id == "rev_ses_1"),
        "capped reviewer session is interrupted"
    );
    assert!(
        elapsed >= std::time::Duration::from_secs(5),
        "continuously progressing reviewer must run past the 1s idle window up to the overall cap; elapsed {elapsed:?} card: {card}"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(20),
        "overall cap (10x the 1s idle timeout) must bound total wait near 10s; elapsed {elapsed:?} card: {card}"
    );
}

#[test]
fn review_timeout_docs_describe_idle_timeout() {
    let readme = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("README.md"))
        .expect("README.md readable");
    let line = readme
        .lines()
        .find(|line| line.contains("REVIEW_TIMEOUT_SECS"))
        .expect("README documents REVIEW_TIMEOUT_SECS");
    let lower = line.to_ascii_lowercase();
    assert!(
        lower.contains("idle"),
        "REVIEW_TIMEOUT_SECS documentation must describe an idle/no-progress timeout reset by progress; line: {line}"
    );
    assert!(
        lower.contains("10×")
            || lower.contains("10x")
            || lower.contains("10 ×")
            || lower.contains("10 *")
            || lower.contains("10 times"),
        "REVIEW_TIMEOUT_SECS documentation must describe the overall cap of 10x; line: {line}"
    );
}
