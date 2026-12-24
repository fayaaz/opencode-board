//! RED-phase contract for OpenCode v2.4.5 API workflow shell execution.
//!
//! Board workflow shell commands (`ticket_start.pre_worktree_command`,
//! `landing.pre_landing_command`, landing `test_commands`,
//! `landing.custom_command`/`pr_command`, `landing.post_landing_command`) must
//! be executed through the real host OpenCode chat/session shell API:
//!
//!   POST /api/session/{sessionID}/shell
//!   { "id"?: "msg_...", "command": "<shell command>" }
//!
//! The request body is `additionalProperties: false`: the session shell takes
//! no `cwd`, `env`, or `timeout_seconds`; it runs in the session's working
//! directory and returns `204 No Content` with an empty body. The result is
//! read from the session shell message (`type: "shell"`, `shellID`, `status`
//! `running|exited|timeout|killed`, `exit`, merged `output`) and/or the shell
//! endpoints (`GET /api/shell/{id}`, `GET /api/shell/{id}/output`). Explicit
//! command cwd is reconciled by creating/moving the target session into that
//! working directory, and `BOARD_*` environment variables are propagated via
//! the command text rather than a forbidden request-body field.
//!
//! The shell call is made with the board's OpenCode Basic-auth credentials
//! inside the selected OpenCode session. OpenCode v2.4.5's session shell API
//! does not enforce the session agent's shell-permission rules, so board
//! workflow execution must not require agent file permission allow rules or
//! emit agent shell-permission guidance. Any non-2xx response from the shell
//! endpoint (including HTTP 403) fails closed as a generic shell API error
//! naming the command and HTTP status, without telling the user to change
//! agent shell permissions (never bypassed via a subagent, Code Mode, plugin
//! host shell, or model-workaround prompt). The board container must never
//! run `sh -c` for workflow commands, and the normal path must not depend on
//! the legacy `board-workflow` LLM prompt or plugin workflow tools/callback
//! tokens.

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
        "opencode-board-shell-workflow-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-shell-workflow-root-{}",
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
    agent: String,
    command: String,
    /// Effective working directory of the target session when the shell ran
    /// (the real session shell has no per-request `cwd` field).
    cwd: String,
    raw: String,
    accepted_body: bool,
}

#[derive(Clone, Debug, Default)]
struct FakeSession {
    directory: String,
    agent: String,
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
    completed_ms: Option<i64>,
    complete_after: Option<std::time::Instant>,
    completed_output: String,
}

#[derive(Default)]
struct FakeState {
    calls: Vec<String>,
    prompts: Vec<(String, String)>,
    shell_calls: Vec<ShellCall>,
    sessions: HashMap<String, FakeSession>,
    session_counter: usize,
    shell_counter: usize,
    shells: HashMap<String, FakeShellRecord>,
    shell_order: Vec<String>,
    active: HashSet<String>,
    created_session_directories: Vec<String>,
    worktree_dir: String,
    worktree_calls: usize,
    project_list: Value,
    session_list: Value,
    moved_sessions: Vec<(String, String)>,
    interrupted: Vec<String>,
    deleted: Vec<String>,
    /// Simulate an older host OpenCode that lacks the session shell endpoint.
    shell_route_missing: bool,
    /// Inject a generic shell endpoint HTTP error response: `(status, message)`.
    /// Used to verify non-2xx shell API failures (including HTTP 403) fail
    /// closed as generic shell API errors rather than agent-permission denials.
    shell_http_error: Option<(u16, String)>,
    /// `(command substring, exit_code, stdout, stderr)` overrides.
    exit_overrides: Vec<(String, i64, String, String)>,
    /// `(command substring, status, exit, output)` overrides for real shell
    /// states such as `timeout` and `killed`.
    status_overrides: Vec<(String, String, Option<i64>, String)>,
    /// Keep matching commands in the `running` state for the given duration
    /// before reporting `exited` with output `long-running shell completed`.
    long_running_command: Option<(String, Duration)>,
    /// When false (default) successful commands return a canned result without
    /// executing a real shell; when true the fake executes the command in the
    /// session working directory.
    execute_shell_commands: bool,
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
    let value: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    let directory = value
        .get("location")
        .and_then(|loc| loc.get("directory"))
        .and_then(Value::as_str)
        .or_else(|| value.get("directory").and_then(Value::as_str))
        .unwrap_or_default()
        .to_owned();
    let mut st = state.lock().expect("fake lock");
    st.calls.push(format!("POST /api/session {raw}"));
    st.session_counter += 1;
    let id = format!("wf_ses_{}", st.session_counter);
    st.created_session_directories.push(directory.clone());
    st.sessions.insert(
        id.clone(),
        FakeSession {
            directory,
            agent: String::new(),
        },
    );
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
    let value: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    let agent = value
        .get("agent")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let mut st = state.lock().expect("fake lock");
    st.calls.push(format!("POST /api/session/{id}/agent {raw}"));
    if !agent.is_empty() {
        let default_directory = st.worktree_dir.clone();
        st.sessions
            .entry(id)
            .or_insert_with(|| FakeSession {
                directory: default_directory,
                agent: String::new(),
            })
            .agent = agent;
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
    let raw = body_text(&body);
    state
        .lock()
        .expect("fake lock")
        .calls
        .push(format!("POST /api/session/{id}/model {raw}"));
    Ok(Json(json!({ "data": {} })))
}

fn session_directory(st: &mut FakeState, id: &str) -> String {
    if let Some(session) = st.sessions.get(id) {
        return session.directory.clone();
    }
    let directory = st.worktree_dir.clone();
    st.sessions.insert(
        id.to_owned(),
        FakeSession {
            directory: directory.clone(),
            agent: String::new(),
        },
    );
    directory
}

fn refresh_shell(record: &mut FakeShellRecord) {
    if record.status == "running"
        && record
            .complete_after
            .is_some_and(|deadline| std::time::Instant::now() >= deadline)
    {
        record.status = "exited".to_owned();
        record.exit = Some(0);
        record.output = record.completed_output.clone();
        record.completed_ms = Some(now_ms());
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn shell_message_json(record: &FakeShellRecord) -> Value {
    let output_len = record.output.len();
    json!({
        "id": record.message_id,
        "time": {
            "created": record.started_ms as f64,
            "completed": record.completed_ms.map(|v| v as f64),
        },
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
        "time": {
            "started": record.started_ms as f64,
            "completed": record.completed_ms.map(|v| v as f64),
        }
    });
    if let Some(exit) = record.exit {
        info["exit"] = json!(exit);
    }
    info
}

/// Real OpenCode v2.4.5 session shell endpoint:
/// `POST /api/session/{sessionID}/shell` accepts `{id?, command}` ONLY
/// (`additionalProperties: false`), runs in the session's own working
/// directory, and returns `204 No Content` with an empty body.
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
                .is_none_or(str::is_empty)
            {
                body_error =
                    Some("InvalidRequestError: required property `command` is missing".to_owned());
            } else if let Some(id_value) = obj.get("id") {
                if !id_value.is_null()
                    && !id_value.as_str().is_some_and(|id| id.starts_with("msg_"))
                {
                    body_error = Some(
                        "InvalidRequestError: property `id` must be a Session.Message.ID (`msg_...`) or null"
                            .to_owned(),
                    );
                }
            }
        }
    }

    let is_host_operation = host_ops::parse_host_op_command(&command).is_some();
    let (
        route_missing,
        shell_http_error,
        session_cwd,
        long_running,
        status_override,
        exit_override,
        execute_shell_commands,
    ) = {
        let mut st = state.lock().expect("fake lock");
        let session_cwd = session_directory(&mut st, &id);
        let agent = st
            .sessions
            .get(&id)
            .map(|session| session.agent.clone())
            .unwrap_or_default();
        if !is_host_operation {
            st.calls.push(format!("POST /api/session/{id}/shell {raw}"));
            st.shell_calls.push(ShellCall {
                session_id: id.clone(),
                agent: agent.clone(),
                command: command.clone(),
                cwd: session_cwd.clone(),
                raw: raw.clone(),
                accepted_body: body_error.is_none(),
            });
        }
        let route_missing = st.shell_route_missing;
        let shell_http_error = st.shell_http_error.clone();
        let long_running = st
            .long_running_command
            .as_ref()
            .filter(|(needle, _)| !is_host_operation && command.contains(needle))
            .map(|(_, duration)| *duration);
        let status_override = st
            .status_overrides
            .iter()
            .find(|(needle, _, _, _)| !is_host_operation && command.contains(needle))
            .cloned();
        let exit_override = st
            .exit_overrides
            .iter()
            .find(|(needle, _, _, _)| !is_host_operation && command.contains(needle))
            .cloned();
        let execute_shell_commands = st.execute_shell_commands || is_host_operation;
        (
            route_missing,
            shell_http_error,
            session_cwd,
            long_running,
            status_override,
            exit_override,
            execute_shell_commands,
        )
    };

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
    if let Some((status, message)) = shell_http_error {
        let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        return Err((status, Json(json!({ "_tag": "Error", "message": message }))));
    }

    let started_ms = now_ms();
    let (status, exit, output, complete_after, completed_output) =
        if let Some(duration) = long_running {
            (
                "running".to_owned(),
                None,
                String::new(),
                Some(std::time::Instant::now() + duration),
                "long-running shell completed".to_owned(),
            )
        } else if let Some((_, status, exit, output)) = status_override {
            (status, exit, output, None, String::new())
        } else if let Some((_, code, out, err)) = exit_override {
            let mut combined = out;
            if !err.is_empty() {
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str(&err);
            }
            (
                "exited".to_owned(),
                Some(code),
                combined,
                None,
                String::new(),
            )
        } else if execute_shell_commands {
            let mut cmd = tokio::process::Command::new("sh");
            cmd.arg("-c")
                .arg(&command)
                .current_dir(&session_cwd)
                .env("PATH", host_ops::shell_path_with_board_cli())
                .kill_on_drop(true);
            match cmd.output().await {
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
                        None,
                        String::new(),
                    )
                }
                Err(err) => (
                    "exited".to_owned(),
                    Some(1),
                    err.to_string(),
                    None,
                    String::new(),
                ),
            }
        } else {
            (
                "exited".to_owned(),
                Some(0),
                "shell command succeeded".to_owned(),
                None,
                String::new(),
            )
        };

    let mut st = state.lock().expect("fake lock");
    let (shell_id, message_id) = if is_host_operation {
        let counter = st.shells.len() + 1;
        (format!("hostsh_{counter}"), format!("msg_hostsh_{counter}"))
    } else {
        st.shell_counter += 1;
        let counter = st.shell_counter;
        (format!("sh_{counter}"), format!("msg_shell_{counter}"))
    };
    let completed_ms = if status == "running" {
        None
    } else {
        Some(now_ms())
    };
    let record = FakeShellRecord {
        id: shell_id.clone(),
        message_id,
        session_id: id,
        command,
        cwd: session_cwd,
        status,
        exit,
        output: output.clone(),
        started_ms,
        completed_ms,
        complete_after,
        completed_output,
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
    let mut st = state.lock().expect("fake lock");
    let Some(record) = st.shells.get_mut(&shell_id) else {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({
                "_tag": "ShellNotFoundError",
                "id": shell_id,
                "message": "shell not found",
            })),
        ));
    };
    refresh_shell(record);
    let directory = record.cwd.clone();
    let info = shell_info_json(record);
    Ok(Json(json!({
        "location": { "directory": directory },
        "data": info,
    })))
}

async fn fake_shell_output(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(shell_id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mut st = state.lock().expect("fake lock");
    let Some(record) = st.shells.get_mut(&shell_id) else {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({
                "_tag": "ShellNotFoundError",
                "id": shell_id,
                "message": "shell not found",
            })),
        ));
    };
    refresh_shell(record);
    let directory = record.cwd.clone();
    let output = record.output.clone();
    let size = output.len();
    Ok(Json(json!({
        "location": { "directory": directory },
        "data": {
            "output": output,
            "cursor": size,
            "size": size,
            "truncated": false,
        }
    })))
}

async fn fake_shell_list(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mut st = state.lock().expect("fake lock");
    let mut data = Vec::new();
    for shell_id in st.shell_order.clone() {
        if let Some(record) = st.shells.get_mut(&shell_id) {
            refresh_shell(record);
            if record.status == "running" {
                data.push(shell_info_json(record));
            }
        }
    }
    Ok(Json(json!({
        "location": { "directory": st.worktree_dir },
        "data": data,
    })))
}

/// Real session message endpoint: includes `Session.Message.Shell` messages
/// (`type: "shell"`, `shellID`, `status`, `exit`, merged `output` object).
async fn fake_session_messages(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mut st = state.lock().expect("fake lock");
    if params.get("type").is_some_and(|kind| kind != "shell") {
        return Ok(Json(json!({
            "data": [],
            "cursor": { "previous": null, "next": null }
        })));
    }
    let mut messages = Vec::new();
    for shell_id in st.shell_order.clone() {
        if let Some(record) = st.shells.get_mut(&shell_id) {
            refresh_shell(record);
            if record.session_id == id {
                messages.push(shell_message_json(record));
            }
        }
    }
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

fn is_legacy_workflow_prompt(text: &str) -> bool {
    if let Some(block) = parse_workflow_block(text) {
        return block.get("kind").and_then(Value::as_str) != Some("host-operation");
    }
    text.contains("```board-workflow")
        || text.contains("board_run_workflow_command")
        || text.contains("board_report_workflow_command")
}

fn non_host_operation_prompts(prompts: &[(String, String)]) -> Vec<(String, String)> {
    prompts
        .iter()
        .filter(|(_, text)| is_legacy_workflow_prompt(text))
        .cloned()
        .collect()
}

async fn fake_session_prompt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    let value: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    let text = value
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let block = parse_workflow_block(&text);
    {
        let mut st = state.lock().expect("fake lock");
        st.calls
            .push(format!("POST /api/session/{id}/prompt {raw}"));
        st.prompts.push((id, text));
        if let Some(block) = block {
            if block.get("kind").and_then(Value::as_str) == Some("host-operation") {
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
    st.calls.push(format!("POST /api/session/{id}/move {raw}"));
    st.moved_sessions.push((id.clone(), directory.clone()));
    let default_directory = st.worktree_dir.clone();
    st.sessions
        .entry(id)
        .or_insert_with(|| FakeSession {
            directory: default_directory,
            agent: String::new(),
        })
        .directory = directory;
    Ok(Json(json!({ "data": {} })))
}

async fn fake_session_interrupt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mut st = state.lock().expect("fake lock");
    st.calls.push(format!("POST /api/session/{id}/interrupt"));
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
    st.calls.push(format!("DELETE /api/session/{id}"));
    st.active.remove(&id);
    st.deleted.push(id);
    Ok(StatusCode::NO_CONTENT)
}

async fn fake_worktree(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mut st = state.lock().expect("fake lock");
    st.calls.push("POST /api/worktree".to_owned());
    st.worktree_calls += 1;
    let dir = st.worktree_dir.clone();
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

async fn fake_session_list(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let st = state.lock().expect("fake lock");
    Ok(Json(st.session_list.clone()))
}

async fn fake_project(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let st = state.lock().expect("fake lock");
    Ok(Json(st.project_list.clone()))
}

async fn fake_empty_data(
    State(_state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!({ "data": {} })))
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
        .route("/api/session", get(fake_session_list))
        .route("/api/session/active", get(fake_active))
        .route(
            "/api/session/{id}",
            axum::routing::delete(fake_delete_session),
        )
        .route("/api/session/{id}/agent", post(fake_session_agent))
        .route("/api/session/{id}/model", post(fake_session_model))
        .route("/api/session/{id}/move", post(fake_session_move))
        .route("/api/session/{id}/prompt", post(fake_session_prompt))
        .route("/api/session/{id}/shell", post(fake_session_shell))
        .route("/api/session/{id}/message", get(fake_session_messages))
        .route("/api/session/{id}/interrupt", post(fake_session_interrupt))
        .route("/api/session/{id}/form", get(fake_empty_data))
        .route("/api/session/{id}/permission", get(fake_empty_data))
        .route("/api/shell", get(fake_shell_list))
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
}

async fn bootstrap(_root: PathBuf, worktree_dir: String, edit: impl FnOnce(&mut Config)) -> Setup {
    let (fake_url, fake) = spawn_fake_opencode(&worktree_dir).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind board");
    let board_addr = listener.local_addr().expect("board addr");
    let db_url = temp_database_url();
    let mut config = Config::for_test(&db_url);
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    config.board_url = Some(format!("http://127.0.0.1:{}", board_addr.port()));
    // Keep legacy-prompt waits short so RED failures surface immediately
    // instead of hanging on an old callback that never arrives.
    config.pre_worktree_command_timeout_secs = 1;
    config.pre_landing_command_timeout_secs = 1;
    config.post_landing_command_timeout_secs = 1;
    config.custom_landing_command_timeout_secs = 1;
    config.landing_test_command_timeout_secs = 1;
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
    Setup { app, cookie, fake }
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

async fn create_card(s: &Setup, project_id: &str, title: &str) -> String {
    let (status, _h, card) = post_json(
        s.app.clone(),
        "/api/cards",
        &json!({ "project_id": project_id, "title": title, "description": "test" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create card: {card}");
    card["id"].as_str().expect("card id").to_owned()
}

async fn move_card_ready(s: &Setup, card_id: &str) {
    let (status, _h, body) = patch_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "list_kind": "ready" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "move ready: {body}");
}

async fn pin_card(s: &Setup, card_id: &str, agent_id: &str) {
    let (status, _h, body) = patch_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "pinned_agent_id": agent_id }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "pin card: {body}");
}

/// Write a file-defined project agent and sync it via the agents list,
/// returning its stable board id.
async fn create_project_agent(
    s: &Setup,
    project_dir: &Path,
    project_id: &str,
    slug: &str,
) -> String {
    let agents_dir = project_dir.join(".opencode").join("agents");
    std::fs::create_dir_all(&agents_dir).expect("agents dir");
    let md = format!(
        "---\n\
         description: {slug} workflow shell test agent\n\
         mode: primary\n\
         model: opencode-go/deepseek-v4.1-flash\n\
         ---\n\n\
         Workflow shell test agent for {slug}.\n"
    );
    std::fs::write(agents_dir.join(format!("{slug}.md")), md).expect("write agent file");
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/agents"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "list agents: {body}");
    body["agents"]
        .as_array()
        .expect("agents array")
        .iter()
        .find(|a| a["slug"].as_str() == Some(slug))
        .unwrap_or_else(|| panic!("agent {slug} missing: {body}"))["id"]
        .as_str()
        .expect("agent id")
        .to_owned()
}

async fn put_project_settings(s: &Setup, project_id: &str, payload: &Value) {
    let (status, _h, body) = put_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        payload,
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "settings: {body}");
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

/// Start timestamp of the first recorded fake shell whose command contains
/// `needle`, in execution order.
fn shell_started_ms(fake: &Arc<Mutex<FakeState>>, needle: &str) -> Option<i64> {
    let st = fake.lock().expect("fake lock");
    for shell_id in &st.shell_order {
        if let Some(record) = st.shells.get(shell_id) {
            if record.command.contains(needle) {
                return Some(record.started_ms);
            }
        }
    }
    None
}

fn file_lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// Assert the board called the real OpenCode v2.4.5 session shell endpoint:
/// POST body contains only optional `id` + required `command`
/// (`additionalProperties: false`), never the invented `cwd`/`env`/
/// `timeout_seconds` fields, and was accepted with HTTP 204.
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
    for forbidden in ["cwd", "env", "timeout_seconds", "timeout"] {
        assert!(
            !obj.contains_key(forbidden),
            "session shell request must not send `{forbidden}` (real v2.4.5 shape has \
             additionalProperties:false): {}",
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

/// Assert `BOARD_*` environment variables are propagated through the command
/// text (the session shell accepts no `env` field) while preserving the
/// original configured command.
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

fn prompts(fake: &Arc<Mutex<FakeState>>) -> Vec<(String, String)> {
    fake.lock().expect("fake lock").prompts.clone()
}

async fn approve_card(s: &Setup, card_id: &str) {
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/approve"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "approve: {body}");
}

async fn wait_landing_terminal(s: &Setup, card_id: &str) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let card = fetch_card(s, card_id).await;
        match card["landing_status"].as_str() {
            Some("landed") | Some("failed") | Some("needs-input") => return card,
            _ => {}
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "landing did not reach a terminal status: {card}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn prepare_landing_card_with_db(
    label: &str,
    card_session: Option<&str>,
    session_list: Value,
    settings: Value,
    landing_test_timeout_secs: u64,
) -> (Setup, PathBuf, PathBuf, String, String, String) {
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

    let (fake_url, fake) = spawn_fake_opencode(&worktree.display().to_string()).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind board");
    let board_addr = listener.local_addr().expect("board addr");
    let db_url = temp_database_url();
    let mut config = Config::for_test(&db_url);
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    config.board_url = Some(format!("http://127.0.0.1:{}", board_addr.port()));
    config.pre_worktree_command_timeout_secs = 1;
    config.pre_landing_command_timeout_secs = 1;
    config.post_landing_command_timeout_secs = 1;
    config.custom_landing_command_timeout_secs = 1;
    config.landing_test_command_timeout_secs = landing_test_timeout_secs;
    let app = build_app(config).await.expect("build app");
    let serve_app = app.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, serve_app).await;
    });
    {
        let mut st = fake.lock().expect("fake lock");
        st.session_list = session_list;
    }
    let (status, headers, body) = post_json(
        app.clone(),
        "/api/auth/bootstrap",
        &json!({ "email": EMAIL, "name": NAME, "password": PASSWORD }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "bootstrap: {body}");
    let cookie = session_cookie_pair(&headers);
    let s = Setup { app, cookie, fake };
    let project_id = create_synced_project(&s, &main).await;
    let card_id = create_card(&s, &project_id, label).await;
    git_ok(
        &worktree,
        &["checkout", "-b", &format!("board/{}", &card_id[..8])],
    );
    write_commit(&worktree, "feature.txt", "feature\n", "feature");
    {
        let pool = sqlx::SqlitePool::connect(&db_url)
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
    put_project_settings(&s, &project_id, &settings).await;
    (s, main, worktree, project_id, card_id, db_url)
}

#[tokio::test]
async fn pre_worktree_command_uses_opencode_session_shell_api_and_reuses_same_session() {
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
    let worktree_str = worktree.display().to_string();

    let s = bootstrap(root.clone(), worktree_str.clone(), |_| {}).await;
    let project_id = create_synced_project(&s, &main).await;
    let agent_id = create_project_agent(&s, &main, &project_id, "workflow-shell-ok").await;
    let card_id = create_card(&s, &project_id, "Pre worktree shell API").await;
    pin_card(&s, &card_id, &agent_id).await;
    move_card_ready(&s, &card_id).await;
    put_project_settings(
        &s,
        &project_id,
        &json!({
            "ticket_start": {
                "worktree": "opencode",
                "pre_worktree_command": "git pull --ff-only"
            }
        }),
    )
    .await;

    let tick_body = tick(&s).await;
    let calls = shell_calls(&s.fake);
    assert_eq!(
        calls.len(),
        1,
        "pre_worktree_command must be dispatched through the OpenCode session shell API \
         (POST /api/session/{{id}}/shell), not a legacy board-workflow prompt; \
         tick={tick_body} prompts={:?}",
        prompts(&s.fake)
    );
    let call = &calls[0];
    assert_real_session_shell_body(call);
    assert_command_carries_env(call, "BOARD_CARD_ID", &card_id, "git pull --ff-only");
    assert_command_carries_env(
        call,
        "BOARD_MAIN_DIR",
        &main.display().to_string(),
        "git pull --ff-only",
    );
    assert_eq!(
        call.cwd,
        main.display().to_string(),
        "the card-start session whose shell is invoked must have working directory == the \
         project main checkout (the session shell takes no cwd field)"
    );
    assert_eq!(
        call.agent, "workflow-shell-ok",
        "shell call must run on the card-start session's selected implementer agent"
    );
    assert_eq!(tick_body["dispatched"], json!(1), "tick: {tick_body}");

    let card = fetch_card(&s, &card_id).await;
    let session_id = card["session_id"].as_str().expect("card session id");
    assert_eq!(
        session_id, call.session_id,
        "the pre-worktree shell must run on the card-start session that becomes card.session_id"
    );
    {
        let st = s.fake.lock().expect("fake lock");
        assert_eq!(
            st.session_counter, 1,
            "only one card-start/implementer session may be created"
        );
        assert_eq!(
            st.created_session_directories,
            vec![main.display().to_string()],
            "card-start session must be created in the project main checkout"
        );
        assert_eq!(
        st.moved_sessions,
        vec![(session_id.to_owned(), worktree_str.clone())],
        "the same card-start session must be moved to the ticket worktree after the shell succeeds"
    );
        assert_eq!(
            st.prompts.len(),
            1,
            "only the implementer task prompt may be sent after the shell succeeds; got {:?}",
            st.prompts
        );
        assert_eq!(
            st.prompts[0].0, session_id,
            "implementer prompt must go to the same session"
        );
        assert!(
            st.prompts[0].1.contains("Pre worktree shell API"),
            "implementer prompt should carry the card task"
        );
        for banned in [
            "board-workflow",
            "board_run_workflow_command",
            "board_report_workflow_command",
            "workflow-command",
        ] {
            assert!(
            !st.prompts[0].1.contains(banned),
            "implementer prompt must not carry legacy workflow tool/callback instructions ({banned}): {}",
            st.prompts[0].1
        );
        }
        let shell_pos = st
            .calls
            .iter()
            .position(|c| c.starts_with(&format!("POST /api/session/{session_id}/shell")))
            .expect("shell call recorded");
        let worktree_pos = st
            .calls
            .iter()
            .position(|c| c.starts_with("POST /api/worktree"))
            .expect("worktree call recorded");
        let move_pos = st
            .calls
            .iter()
            .position(|c| c.contains(&format!("/api/session/{session_id}/move")))
            .expect("move call recorded");
        let prompt_pos = st
            .calls
            .iter()
            .position(|c| c.starts_with(&format!("POST /api/session/{session_id}/prompt")))
            .expect("prompt call recorded");
        assert!(
            shell_pos < worktree_pos,
            "pre_worktree shell must run before worktree creation: {:?}",
            st.calls
        );
        assert!(
            worktree_pos < move_pos,
            "worktree must be created before moving session: {:?}",
            st.calls
        );
        assert!(
            move_pos < prompt_pos,
            "session must be moved before implementer prompt: {:?}",
            st.calls
        );
    }

    let comments = comments_text(&s, &card_id).await;
    assert!(
        comments.contains("Pre-worktree command succeeded"),
        "{comments}"
    );
    assert!(
        comments.contains(&format!("host session {session_id}")),
        "pre-worktree log should name the card-start/implementer session: {comments}"
    );
    assert!(
        comments.contains("sh_1"),
        "pre-worktree log should name the OpenCode session shell id: {comments}"
    );
    assert!(
        comments.contains("shell command succeeded"),
        "pre-worktree log should surface the structured shell output: {comments}"
    );
}

#[tokio::test]
async fn shell_api_http_403_fails_closed_as_generic_shell_api_error_without_permission_guidance() {
    let root = temp_root();
    let main = root.join("repo");
    std::fs::create_dir_all(&main).expect("repo dir");
    git_ok(&main, &["init", "-b", "master"]);
    git_ok(&main, &["config", "user.email", "test@example.com"]);
    git_ok(&main, &["config", "user.name", "Test User"]);
    write_commit(&main, "base.txt", "base\n", "base");
    let main = std::fs::canonicalize(&main).expect("canonicalize");
    let worktree = root.join("wt").join("task-http-403");
    let worktree_str = worktree.display().to_string();

    let s = bootstrap(root.clone(), worktree_str.clone(), |_| {}).await;
    s.fake.lock().expect("fake lock").shell_http_error = Some((
        403,
        "Forbidden: shell endpoint rejected the request".to_owned(),
    ));
    let project_id = create_synced_project(&s, &main).await;
    let agent_id = create_project_agent(&s, &main, &project_id, "workflow-shell-403").await;
    let card_id = create_card(&s, &project_id, "Shell API HTTP 403 failure").await;
    pin_card(&s, &card_id, &agent_id).await;
    move_card_ready(&s, &card_id).await;
    put_project_settings(
        &s,
        &project_id,
        &json!({
            "ticket_start": {
                "worktree": "opencode",
                "pre_worktree_command": "git pull --ff-only"
            }
        }),
    )
    .await;

    let tick_body = tick(&s).await;
    let calls = shell_calls(&s.fake);
    assert_eq!(
        calls.len(),
        1,
        "pre_worktree_command must be attempted via the OpenCode session shell API and fail \
         closed on a generic HTTP 403 response (never bypassed through subagents, Code Mode, \
         plugin host shells or a model workaround prompt); tick={tick_body} prompts={:?}",
        prompts(&s.fake)
    );
    assert_real_session_shell_body(&calls[0]);
    assert_command_carries_env(&calls[0], "BOARD_CARD_ID", &card_id, "git pull --ff-only");
    assert_eq!(calls[0].agent, "workflow-shell-403");
    assert_eq!(calls[0].cwd, main.display().to_string());
    assert_eq!(tick_body["failed"], json!(1), "tick: {tick_body}");
    assert_eq!(tick_body["dispatched"], json!(0), "tick: {tick_body}");

    let card = fetch_card(&s, &card_id).await;
    assert_eq!(card["list_kind"], json!("blocked"), "card: {card}");
    assert_eq!(
        card["attempts"],
        json!(0),
        "HTTP 403 shell API setup failure must not count an attempt: {card}"
    );
    assert!(
        card["session_id"].is_null(),
        "failed card-start must not record a session: {card}"
    );
    let err = card["last_error"].as_str().unwrap_or("").to_owned();
    let err_lower = err.to_lowercase();
    assert!(
        err.contains("git pull --ff-only"),
        "shell API error must name the command: {err}"
    );
    assert!(
        err_lower.contains("shell api")
            || err_lower.contains("/shell")
            || (err_lower.contains("opencode") && err_lower.contains("shell")),
        "HTTP 403 shell endpoint failure must be reported as a shell API error: {err}"
    );
    assert!(
        err_lower.contains("403"),
        "generic shell API error must include the HTTP status: {err}"
    );
    for forbidden in [
        "permission",
        "action: shell",
        "effect: allow",
        "allow rule",
        "permission setting",
    ] {
        assert!(
            !err_lower.contains(forbidden),
            "HTTP 403 shell API failure must NOT be reported as an agent shell-permission denial \
             or instruct adding agent permission allow rules (`{forbidden}`): {err}"
        );
    }
    assert!(
        !err_lower.contains("board_run_workflow_command")
            && !err_lower.contains("board_report_workflow_command")
            && !err_lower.contains("opencode-board plugin"),
        "HTTP 403 shell API error must not blame or ask for plugin workflow tools: {err}"
    );

    let st = s.fake.lock().expect("fake lock");
    assert_eq!(
        st.session_counter, 1,
        "shell API 403 must not spawn a general subagent or second session to bypass the failure"
    );
    assert!(
        non_host_operation_prompts(&st.prompts).is_empty(),
        "no implementer prompt and no model-workaround/plugin workflow prompt may be sent on \
         shell API 403; got {:?}",
        st.prompts
    );
    assert_eq!(
        st.worktree_calls, 0,
        "worktree must not be created after a pre-worktree shell API 403"
    );
    assert!(
        st.deleted.contains(&calls[0].session_id) || st.interrupted.contains(&calls[0].session_id),
        "the card-start session must be cleaned up/abandoned on shell API 403: deleted={:?} \
         interrupted={:?}",
        st.deleted,
        st.interrupted
    );
}

#[tokio::test]
async fn landing_commands_use_opencode_session_shell_api_reconciles_cwd_and_command_env() {
    let existing = "implementer_shell_reuse";
    let (s, main, worktree, _project_id, card_id, _db) = prepare_landing_card_with_db(
        "reuse-shell",
        Some(existing),
        json!({ "data": [{ "id": existing, "title": "Implementer", "archived": false }] }),
        json!({
            "landing": {
                "strategy": "merge",
                "test_commands": ["printf test"],
                "pre_landing_command": "printf pre",
                "post_landing_command": "printf post"
            }
        }),
        1,
    )
    .await;

    approve_card(&s, &card_id).await;
    let card = wait_landing_terminal(&s, &card_id).await;
    let calls = shell_calls(&s.fake);
    assert_eq!(
        calls.len(),
        3,
        "expected pre_landing_command, landing test command and post_landing_command via \
         POST /api/session/{{id}}/shell; card={card} comments={}",
        comments_text(&s, &card_id).await
    );
    assert_eq!(card["landing_status"], json!("landed"), "card: {card}");
    assert_eq!(card["list_kind"], json!("done"), "card: {card}");

    for (index, expected_command) in ["printf pre", "printf test", "printf post"]
        .iter()
        .enumerate()
    {
        let call = &calls[index];
        assert_real_session_shell_body(call);
        assert!(
            call.command.contains(expected_command),
            "call {index} must run command `{expected_command}` intact: {}",
            call.command
        );
        assert_eq!(
            call.session_id, existing,
            "landing commands must reuse the usable implementer session (call {index})"
        );
        assert_command_carries_env(call, "BOARD_CARD_ID", &card_id, expected_command);
        assert_command_carries_env(
            call,
            "BOARD_MAIN_DIR",
            &main.display().to_string(),
            expected_command,
        );
    }
    assert_eq!(
        calls[0].cwd,
        main.display().to_string(),
        "pre_landing_command must execute in a session whose working directory is the project \
         main checkout (the session shell takes no cwd field)"
    );
    assert!(
        calls[1].cwd.contains(".board-landings"),
        "landing test command must execute in a session whose working directory is the isolated \
         landing worktree: {}",
        calls[1].cwd
    );
    assert_eq!(
        calls[2].cwd,
        main.display().to_string(),
        "post_landing_command must execute in a session whose working directory is the project \
         main checkout"
    );
    assert!(
        calls[0].command.contains("BOARD_TICKET_WORKTREE")
            && calls[0].command.contains(&worktree.display().to_string()),
        "pre_landing_command command text must carry BOARD_TICKET_WORKTREE: {}",
        calls[0].command
    );
    assert!(
        calls[2].command.contains("BOARD_LANDING_STRATEGY") && calls[2].command.contains("merge"),
        "post_landing_command command text must carry BOARD_LANDING_STRATEGY=merge: {}",
        calls[2].command
    );
    assert!(
        calls[2].command.contains("BOARD_LANDING_COMMIT"),
        "post_landing_command command text must carry BOARD_LANDING_COMMIT: {}",
        calls[2].command
    );
    {
        let st = s.fake.lock().expect("fake lock");
        assert!(
            st.moved_sessions
                .iter()
                .any(|(session_id, directory)| session_id == existing
                    && directory == &main.display().to_string()),
            "reusing the implementer session must repoint/move it to the command working \
             directory (main): {:?}",
            st.moved_sessions
        );
        assert!(
            st.moved_sessions
                .iter()
                .any(|(session_id, directory)| session_id == existing
                    && directory.contains(".board-landings")),
            "reusing the implementer session must move it to the isolated landing worktree for \
             landing test commands: {:?}",
            st.moved_sessions
        );
    }

    {
        let st = s.fake.lock().expect("fake lock");
        assert!(
            non_host_operation_prompts(&st.prompts).is_empty(),
            "no legacy board-workflow/LLM workflow prompts may be sent for landing commands: {:?}",
            st.prompts
        );
        assert_eq!(
            st.session_counter, 0,
            "no short-lived session should be created when reusing the implementer session"
        );
        assert!(
            !st.deleted.contains(&existing.to_string())
                && !st.interrupted.contains(&existing.to_string()),
            "reused implementer session must not be cleaned up: deleted={:?} interrupted={:?}",
            st.deleted,
            st.interrupted
        );
    }

    let comments = comments_text(&s, &card_id).await;
    for shell_id in ["sh_1", "sh_2", "sh_3"] {
        assert!(
            comments.contains(shell_id),
            "landing outcome comment must log each OpenCode session shell id ({shell_id}): {comments}"
        );
    }
    assert!(
        comments.contains(&format!("host session {existing} (implementer session)")),
        "landing outcome comment must log the implementer session and kind: {comments}"
    );
}

#[tokio::test]
async fn landing_shell_failure_uses_short_lived_fallback_cleans_up_and_reports_structured_exit() {
    let (s, main, _worktree, _project_id, card_id, _db) = prepare_landing_card_with_db(
        "fallback-shell",
        Some("impl_gone"),
        json!({ "data": [] }),
        json!({
            "landing": {
                "strategy": "merge",
                "test_commands": ["failing landing test"]
            }
        }),
        1,
    )
    .await;
    s.fake.lock().expect("fake lock").exit_overrides.push((
        "failing landing test".to_owned(),
        7,
        "test-output-marker".to_owned(),
        String::new(),
    ));

    approve_card(&s, &card_id).await;
    let card = wait_landing_terminal(&s, &card_id).await;
    let calls = shell_calls(&s.fake);
    assert_eq!(
        calls.len(),
        1,
        "landing test command must run through the OpenCode session shell API; card={card} \
         comments={}",
        comments_text(&s, &card_id).await
    );
    let call = &calls[0];
    assert_ne!(
        call.session_id, "impl_gone",
        "unusable implementer session must not be reused"
    );
    assert_eq!(
        call.agent, "build",
        "a short-lived fallback session must be assigned the configured shell-capable agent"
    );
    assert_real_session_shell_body(call);
    assert_command_carries_env(call, "BOARD_CARD_ID", &card_id, "failing landing test");
    assert!(
        call.cwd.contains(".board-landings"),
        "the fallback session's working directory for the landing test command must be the \
         isolated landing worktree (created there or moved there): {}",
        call.cwd
    );
    assert_eq!(card["list_kind"], json!("review"), "card: {card}");
    assert_eq!(card["landing_status"], json!("failed"), "card: {card}");

    let comments = comments_text(&s, &card_id).await;
    assert!(
        comments.contains("exit status: 7"),
        "structured shell exit code must be honored in the landing failure: {comments}"
    );
    assert!(
        comments.contains("test-output-marker"),
        "structured shell output must appear in the landing failure tail: {comments}"
    );
    assert!(
        comments.contains(&call.session_id),
        "landing failure comment must log the executing host session id {}: {comments}",
        call.session_id
    );
    assert!(
        comments.contains("short-lived session"),
        "landing comment must say the command ran on a short-lived fallback session: {comments}"
    );
    assert!(
        comments.contains("sh_1"),
        "landing failure comment must log the OpenCode shell id: {comments}"
    );

    let st = s.fake.lock().expect("fake lock");
    assert_eq!(
        st.session_counter, 1,
        "expected one short-lived fallback session"
    );
    assert!(
        st.deleted.contains(&call.session_id) || st.interrupted.contains(&call.session_id),
        "short-lived fallback session must be cleaned up: deleted={:?} interrupted={:?}",
        st.deleted,
        st.interrupted
    );
    assert!(
        non_host_operation_prompts(&st.prompts).is_empty(),
        "no legacy workflow prompt may be sent when using the shell API: {:?}",
        st.prompts
    );
    assert!(
        st.created_session_directories
            .iter()
            .any(|dir| dir.contains(".board-landings"))
            || st
                .moved_sessions
                .iter()
                .any(|(session_id, dir)| session_id == &call.session_id
                    && dir.contains(".board-landings")),
        "short-lived fallback session must be created in or moved to the required command \
         working directory (isolated landing worktree): created={:?} moved={:?}",
        st.created_session_directories,
        st.moved_sessions
    );
    let _ = main;
}

#[tokio::test]
async fn post_landing_command_failure_via_shell_api_is_non_fatal() {
    let existing = "implementer_post";
    let (s, main, _worktree, _project_id, card_id, _db) = prepare_landing_card_with_db(
        "post-shell",
        Some(existing),
        json!({ "data": [{ "id": existing, "title": "Implementer", "archived": false }] }),
        json!({
            "landing": {
                "strategy": "mark-done-only",
                "post_landing_command": "post-fail-cmd"
            }
        }),
        1,
    )
    .await;
    s.fake.lock().expect("fake lock").exit_overrides.push((
        "post-fail-cmd".to_owned(),
        5,
        "post-output-marker".to_owned(),
        "post-stderr-marker".to_owned(),
    ));

    approve_card(&s, &card_id).await;
    let card = wait_landing_terminal(&s, &card_id).await;
    let calls = shell_calls(&s.fake);
    assert_eq!(
        calls.len(),
        1,
        "post_landing_command must run through the OpenCode session shell API; card={card} \
         comments={}",
        comments_text(&s, &card_id).await
    );
    let call = &calls[0];
    assert_real_session_shell_body(call);
    assert_command_carries_env(call, "BOARD_CARD_ID", &card_id, "post-fail-cmd");
    assert_command_carries_env(
        call,
        "BOARD_LANDING_STRATEGY",
        "mark-done-only",
        "post-fail-cmd",
    );
    assert_eq!(call.session_id, existing);
    assert_eq!(call.cwd, main.display().to_string());
    {
        let st = s.fake.lock().expect("fake lock");
        assert!(
            st.moved_sessions
                .iter()
                .any(|(session_id, directory)| session_id == existing
                    && directory == &main.display().to_string()),
            "reused implementer session must be moved to the post_landing_command working \
             directory (main): {:?}",
            st.moved_sessions
        );
    }
    assert_eq!(
        card["list_kind"],
        json!("done"),
        "post-landing failure must be non-fatal and keep the card landed: {card}"
    );
    assert_eq!(card["landing_status"], json!("landed"), "card: {card}");

    let comments = comments_text(&s, &card_id).await;
    assert!(
        comments.contains("post-landing-command"),
        "post failure must be logged as a post-landing-command step: {comments}"
    );
    assert!(
        comments.contains("exit status: 5"),
        "post failure must log the structured shell exit code: {comments}"
    );
    assert!(
        comments.contains("post-output-marker") || comments.contains("post-stderr-marker"),
        "post failure must log the structured shell output tail: {comments}"
    );
    assert!(
        comments.contains(existing),
        "post-landing log must name the executing session: {comments}"
    );
    assert!(
        comments.contains("sh_1"),
        "post-landing log must name the OpenCode shell id: {comments}"
    );
    let st = s.fake.lock().expect("fake lock");
    assert!(
        non_host_operation_prompts(&st.prompts).is_empty(),
        "no legacy workflow prompt may be sent for post_landing_command: {:?}",
        st.prompts
    );
}

#[tokio::test]
async fn missing_opencode_shell_api_fails_closed_with_actionable_shell_api_version_error() {
    for missing_status in [404u16, 405u16] {
        let root = temp_root();
        let main = root.join("repo");
        std::fs::create_dir_all(&main).expect("repo dir");
        git_ok(&main, &["init", "-b", "master"]);
        git_ok(&main, &["config", "user.email", "test@example.com"]);
        git_ok(&main, &["config", "user.name", "Test User"]);
        write_commit(&main, "base.txt", "base\n", "base");
        let main = std::fs::canonicalize(&main).expect("canonicalize");

        let s = bootstrap(root.clone(), main.display().to_string(), |_| {}).await;
        {
            let mut st = s.fake.lock().expect("fake lock");
            if missing_status == 404 {
                st.shell_route_missing = true;
            } else {
                st.shell_http_error = Some((missing_status, "Method Not Allowed".to_owned()));
            }
        }
        let project_id = create_synced_project(&s, &main).await;
        let card_id = create_card(&s, &project_id, "Missing shell API").await;
        move_card_ready(&s, &card_id).await;
        put_project_settings(
            &s,
            &project_id,
            &json!({
                "ticket_start": {
                    "worktree": "none",
                    "pre_worktree_command": "git pull --ff-only"
                }
            }),
        )
        .await;

        let tick_body = tick(&s).await;
        let calls = shell_calls(&s.fake);
        assert_eq!(
            calls.len(),
            1,
            "{missing_status}: the board must call the OpenCode session shell API even when it \
             is missing, and fail closed if the endpoint is unavailable; tick={tick_body} \
             prompts={:?}",
            prompts(&s.fake)
        );
        assert_real_session_shell_body(&calls[0]);
        assert_eq!(
            tick_body["failed"],
            json!(1),
            "{missing_status}: tick: {tick_body}"
        );
        let card = fetch_card(&s, &card_id).await;
        assert_eq!(
            card["list_kind"],
            json!("blocked"),
            "{missing_status}: card: {card}"
        );
        assert_eq!(
            card["attempts"],
            json!(0),
            "{missing_status}: missing-API setup failure must not count an attempt: {card}"
        );
        let err = card["last_error"].as_str().unwrap_or("").to_owned();
        let err_lower = err.to_lowercase();
        assert!(
            err.contains("git pull --ff-only"),
            "{missing_status}: error must name the command: {err}"
        );
        assert!(
            err_lower.contains("shell api")
                || err_lower.contains("/shell")
                || (err_lower.contains("opencode") && err_lower.contains("shell")),
            "{missing_status}: missing-API error must name the OpenCode shell API: {err}"
        );
        assert!(
            err_lower.contains(&missing_status.to_string()),
            "{missing_status}: missing-API error must include the HTTP status: {err}"
        );
        assert!(
            err_lower.contains("version") || err_lower.contains("opencode"),
            "{missing_status}: missing-API error must be actionable about the OpenCode \
             version/shell API capability: {err}"
        );
        assert!(
            !err_lower.contains("board_run_workflow_command")
                && !err_lower.contains("board_report_workflow_command"),
            "{missing_status}: missing shell API error must not ask for plugin workflow tools: {err}"
        );
        let st = s.fake.lock().expect("fake lock");
        assert_eq!(
            st.worktree_calls, 0,
            "{missing_status}: no worktree may be created after shell API failure"
        );
        assert!(
            non_host_operation_prompts(&st.prompts).is_empty(),
            "{missing_status}: no model workaround prompt or legacy workflow prompt may be sent: {:?}",
            st.prompts
        );
    }
}

#[tokio::test]
async fn pre_worktree_shell_timeout_and_killed_statuses_block_cleanly() {
    for (status, expected_error_fragment) in [("timeout", "timed out"), ("killed", "killed")] {
        let root = temp_root();
        let main = root.join("repo");
        std::fs::create_dir_all(&main).expect("repo dir");
        git_ok(&main, &["init", "-b", "master"]);
        git_ok(&main, &["config", "user.email", "test@example.com"]);
        git_ok(&main, &["config", "user.name", "Test User"]);
        write_commit(&main, "base.txt", "base\n", "base");
        let main = std::fs::canonicalize(&main).expect("canonicalize");
        let worktree = root.join("wt").join(format!("task-{status}"));
        let worktree_str = worktree.display().to_string();

        let s = bootstrap(root.clone(), worktree_str, |_| {}).await;
        s.fake.lock().expect("fake lock").status_overrides.push((
            "git pull --ff-only".to_owned(),
            status.to_owned(),
            None,
            format!("{status}-output-marker"),
        ));
        let project_id = create_synced_project(&s, &main).await;
        let agent_id =
            create_project_agent(&s, &main, &project_id, &format!("workflow-shell-{status}")).await;
        let card_id = create_card(&s, &project_id, &format!("Pre worktree shell {status}")).await;
        pin_card(&s, &card_id, &agent_id).await;
        move_card_ready(&s, &card_id).await;
        put_project_settings(
            &s,
            &project_id,
            &json!({
                "ticket_start": {
                    "worktree": "opencode",
                    "pre_worktree_command": "git pull --ff-only"
                }
            }),
        )
        .await;

        let tick_body = tick(&s).await;
        let calls = shell_calls(&s.fake);
        assert_eq!(
            calls.len(),
            1,
            "{status}: expected one shell call: {tick_body}"
        );
        assert_real_session_shell_body(&calls[0]);
        assert_eq!(tick_body["failed"], json!(1), "{status}: tick={tick_body}");
        let card = fetch_card(&s, &card_id).await;
        assert_eq!(card["list_kind"], json!("blocked"), "{status}: card={card}");
        assert_eq!(
            card["attempts"],
            json!(0),
            "{status}: timeout/killed setup failure must not count an attempt: {card}"
        );
        let err = card["last_error"].as_str().unwrap_or("").to_lowercase();
        assert!(
            err.contains(expected_error_fragment),
            "{status}: error must surface the real shell status (`{expected_error_fragment}`): {err}"
        );
        let st = s.fake.lock().expect("fake lock");
        assert_eq!(
            st.worktree_calls, 0,
            "{status}: no worktree may be created after shell failure"
        );
        assert!(
            non_host_operation_prompts(&st.prompts).is_empty(),
            "{status}: no implementer prompt may be sent: {:?}",
            st.prompts
        );
        assert!(
            st.deleted.contains(&calls[0].session_id)
                || st.interrupted.contains(&calls[0].session_id),
            "{status}: card-start session must be cleaned up: deleted={:?} interrupted={:?}",
            st.deleted,
            st.interrupted
        );
    }
}

#[tokio::test]
async fn long_running_landing_shell_exceeding_shared_15s_client_timeout_still_succeeds() {
    let existing = "implementer_long";
    let (s, _main, _worktree, _project_id, card_id, _db) = prepare_landing_card_with_db(
        "long-shell",
        Some(existing),
        json!({ "data": [{ "id": existing, "title": "Implementer", "archived": false }] }),
        json!({
            "landing": {
                "strategy": "merge",
                "test_commands": ["cargo-long-test"]
            }
        }),
        30,
    )
    .await;
    s.fake.lock().expect("fake lock").long_running_command =
        Some(("cargo-long-test".to_owned(), Duration::from_secs(16)));

    approve_card(&s, &card_id).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(35);
    let card = loop {
        let card = fetch_card(&s, &card_id).await;
        match card["landing_status"].as_str() {
            Some("landed") => break card,
            Some("failed") => panic!(
                "long-running landing shell was killed before the configured 30s timeout: \
                 {card}\ncomments: {}",
                comments_text(&s, &card_id).await
            ),
            Some("needs-input") => panic!("unexpected needs-input: {card}"),
            _ => {}
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "long-running landing shell did not finish: {card}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(card["list_kind"], json!("done"), "card: {card}");
    let calls = shell_calls(&s.fake);
    assert_eq!(calls.len(), 1, "expected one landing shell call: {calls:?}");
    assert_real_session_shell_body(&calls[0]);
    assert!(
        calls[0].command.contains("cargo-long-test"),
        "command preserved: {}",
        calls[0].command
    );
    let comments = comments_text(&s, &card_id).await;
    assert!(
        comments.contains("long-running shell completed"),
        "long-running output should be reported after completion: {comments}"
    );
}

#[test]
fn board_source_uses_opencode_shell_api_not_legacy_workflow_prompts_or_plugin_tools() {
    let source = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lib.rs"))
        .expect("src/lib.rs readable");
    assert!(
        source.contains("/shell"),
        "workflow command execution must call the OpenCode session shell API in src/lib.rs"
    );
    for stale in [
        "board_run_workflow_command",
        "board_report_workflow_command",
        "fn workflow_command_prompt",
    ] {
        assert!(
            !source.contains(stale),
            "board workflow shell path must not depend on legacy workflow prompt/plugin tool marker `{stale}`"
        );
    }
    // Deterministic host operations execute through the same OpenCode session
    // shell API using the host `board host-op` CLI, not a model prompt or
    // plugin callback tool.
    assert!(
        source.contains("fn host_operation_shell_command")
            && source.contains("board host-op {}")
            && source.contains("fn parse_host_operation_shell_envelope")
            && source.contains("run_host_operation_via_shell"),
        "board must execute deterministic host operations via session shell `board host-op`"
    );
    for stale in [
        "board_run_host_operation",
        "board-host-operation",
        "run_host_operation_command",
        "host_operation_waiters",
    ] {
        assert!(
            !source.contains(stale),
            "board must not retain legacy host-operation prompt/callback marker `{stale}`"
        );
    }
    assert!(
        !source.contains("Command::new(\"sh\")"),
        "workflow commands must never be executed with sh -c in the board container"
    );
    // Real v2.4.5 session shell request body is `{id?, command}` only
    // (`additionalProperties: false`); never send the invented cwd/env/
    // timeout_seconds fields.
    let shell_request_region = source
        .split_once("async fn run_host_workflow_command")
        .and_then(|(_, rest)| rest.split_once("async fn run_host_operation_via_shell"))
        .map(|(region, _)| region)
        .expect("src/lib.rs must define the shell workflow executor");
    for stale_body_field in [
        "\"cwd\": req.cwd",
        "\"env\": Value::Object(env_obj)",
        "\"timeout_seconds\": timeout_secs",
    ] {
        assert!(
            !shell_request_region.contains(stale_body_field),
            "session shell request must not send invented field `{stale_body_field}`"
        );
    }
    // POST /shell returns 204 with no body; the result must be obtained from
    // the session shell message and/or the real GET /api/shell endpoints.
    assert!(
        source.contains("/api/shell/") || source.contains("\"shellID\""),
        "board must read the shell result via the session shell message (shellID) or \
         GET /api/shell/{{id}} + /output rather than a synchronous POST JSON body"
    );
    // OpenCode v2.4.5's session shell API does not enforce the session agent's
    // file permissions: no dedicated agent shell-permission denial path/message
    // or agent permission allow-rule guidance may remain in the workflow path.
    for stale_permission in [
        "shell_permission_denied_error",
        "session shell permission denied",
        "permission setting to allow",
        "agent's shell permissions allow it",
        "agent's shell permission setting",
        "permitted to run workflow shell commands",
        "action: shell",
        "effect: allow",
    ] {
        assert!(
            !source.contains(stale_permission),
            "board workflow path must not contain agent shell-permission denial/requirement marker \
             `{stale_permission}` (the v2.4.5 session shell API does not enforce agent permissions)"
        );
    }
    // Generic shell API failure handling (including the missing-API version
    // guidance) must still exist; 403 is just a non-2xx shell API failure.
    assert!(
        source.contains("shell_api_unavailable_error")
            && source.contains("OpenCode session shell API"),
        "board must retain generic session shell API failure handling/version guidance"
    );
}

#[test]
fn workflow_shell_execution_uses_dedicated_or_per_request_timeout_not_shared_15s_oc_client() {
    let source = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lib.rs"))
        .expect("src/lib.rs readable");
    // The shared oc_client has a hard 15s total timeout; workflow shell
    // execution must use a dedicated client or a per-request timeout bounded
    // by the configured workflow timeout (up to 1800s for landing tests).
    let client_builders = source.matches("reqwest::Client::builder()").count();
    let timeout_calls = source.matches(".timeout(").count();
    assert!(
        client_builders >= 3 || timeout_calls >= 2,
        "workflow shell execution must use a dedicated reqwest client or a per-request \
         timeout instead of relying on the shared 15s oc_client \
         (client_builders={client_builders}, timeout_calls={timeout_calls})"
    );
    // ...and the dedicated client itself must carry no total request timeout,
    // and must be the client the workflow shell executor actually uses.
    let workflow_client = source
        .split_once("let oc_workflow_client = reqwest::Client::builder()")
        .and_then(|(_, rest)| rest.split_once(".build()?"))
        .map(|(block, _)| block)
        .expect("src/lib.rs must build a dedicated oc_workflow_client");
    assert!(
        !workflow_client.contains(".timeout("),
        "the dedicated workflow client must not set a total request timeout (landing tests \
         can run up to 1800s): {workflow_client}"
    );
    let workflow_executor = source
        .split_once("async fn run_host_workflow_command")
        .and_then(|(_, rest)| rest.split_once("async fn move_workflow_session_to_directory"))
        .map(|(region, _)| region)
        .expect("src/lib.rs must define run_host_workflow_command");
    assert!(
        workflow_executor.contains("oc_workflow_client"),
        "run_host_workflow_command must execute/poll through the dedicated oc_workflow_client"
    );
}

#[test]
fn plugin_skill_no_longer_instructs_legacy_workflow_tools() {
    let skill = read_repo_file("plugin/src/skill.ts");
    for stale in [
        "board_run_workflow_command",
        "board_report_workflow_command",
        "board-workflow",
    ] {
        assert!(
            !skill.contains(stale),
            "plugin/src/skill.ts must not instruct agents to rely on retired workflow \
             prompt/callback tool `{stale}` (workflow commands use the host OpenCode session \
             shell API)"
        );
    }
}

fn read_repo_file(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(name);
    let content = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{name} must exist at {}: {e}", path.display()));
    assert!(!content.trim().is_empty(), "{name} must not be empty");
    content
}

fn normalized_lower(content: &str) -> String {
    content
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

#[test]
fn docs_document_opencode_shell_api_requirement() {
    for doc in [
        "README.md",
        "AGENTS.md",
        "docs/opencode-plugin.md",
        "docs/opencode-plugin-install.md",
    ] {
        let content = read_repo_file(doc);
        let lower = normalized_lower(&content);
        assert!(
            lower.contains("/shell")
                || lower.contains("shell api")
                || (lower.contains("/api/session") && lower.contains("shell")),
            "{doc} must document workflow command execution through the OpenCode session/shell API"
        );
        assert!(
            lower.contains("version") || lower.contains("v2"),
            "{doc} must document the OpenCode version/API requirement for session shell execution"
        );
    }

    let readme = normalized_lower(&read_repo_file("README.md"));
    for stale in [
        "require this plugin (with workflow-command support)",
        "waits for the plugin/agent's authenticated structured callback",
    ] {
        assert!(
            !readme.contains(stale),
            "README.md must not claim workflow commands require the plugin/authenticated callback: {stale}"
        );
    }

    let install = normalized_lower(&read_repo_file("docs/opencode-plugin-install.md"));
    for stale in [
        "host workflow tools are required for project workflow shell commands",
        "update/reinstall the `opencode-board` plugin so it includes `board_run_workflow_command`",
    ] {
        assert!(
            !install.contains(stale),
            "docs/opencode-plugin-install.md must not require plugin workflow tools: {stale}"
        );
    }

    let plugin_note = normalized_lower(&read_repo_file("docs/opencode-plugin.md"));
    for stale in [
        "the agent either calls `board_run_workflow_command`",
        "project workflow shell commands now require the plugin's host workflow tools",
    ] {
        assert!(
            !plugin_note.contains(stale),
            "docs/opencode-plugin.md must not require plugin workflow tools/callback flow: {stale}"
        );
    }
}

#[test]
fn docs_and_plugin_skill_do_not_require_agent_shell_permissions_for_workflow_commands() {
    for file in [
        "README.md",
        "AGENTS.md",
        "docs/opencode-plugin.md",
        "docs/opencode-plugin-install.md",
        "plugin/src/skill.ts",
    ] {
        let content = read_repo_file(file);
        let lower = normalized_lower(&content);
        for stale in [
            "shell permission",
            "permission denied",
            "permission denial",
            "permission-denied",
            "permission error",
            "permission setting",
            "agent permission setting",
            "agent's file permissions",
            "action: shell",
            "resource: \"git pull --ff-only\"",
            "effect: allow",
            "effect allow",
            "permission rule",
            "allow rule",
            "must allow the configured workflow commands",
            "must allow configured workflow shell commands",
            "allow configured workflow shell commands",
            "allow the configured workflow commands",
            "commands in their file permissions",
        ] {
            assert!(
                !lower.contains(stale),
                "{file} must not claim workflow commands are subject to/enforced by the session \
                 agent's shell permissions or require agent permission allow rules (`{stale}`): \
                 the OpenCode v2.4.5 session shell API does not enforce agent file permissions"
            );
        }
    }
}

#[test]
fn docs_document_real_v2_4_5_session_shell_contract() {
    for doc in [
        "README.md",
        "AGENTS.md",
        "docs/opencode-plugin.md",
        "docs/opencode-plugin-install.md",
    ] {
        let content = read_repo_file(doc);
        let lower = normalized_lower(&content);
        assert!(
            lower.contains("204"),
            "{doc} must document that POST /api/session/{{sessionID}}/shell returns 204 No Content"
        );
        assert!(
            lower.contains("working directory") && lower.contains("session"),
            "{doc} must document that the session shell runs in the session's working directory"
        );
        assert!(
            lower.contains("/api/shell")
                || lower.contains("shell message")
                || lower.contains("shell.ended")
                || lower.contains("session.message.shell"),
            "{doc} must document obtaining the result from the session shell message or \
             GET /api/shell/{{id}} + /api/shell/{{id}}/output"
        );
        assert!(
            lower.contains("board_card_id"),
            "{doc} must document BOARD_* environment propagation for workflow commands"
        );
        assert!(
            lower.contains("propagat")
                || lower.contains("export")
                || lower.contains("assignment")
                || lower.contains("prefix")
                || lower.contains("command text")
                || lower.contains("in the command"),
            "{doc} must explain how BOARD_* env vars are propagated (via the shell command \
             text, since the session shell accepts no env field)"
        );
        assert!(
            lower.contains("id") && (lower.contains("command")),
            "{doc} must document the session shell request body contract"
        );
        for stale in [
            "explicit cwd/env/timeout",
            "explicit per-command `cwd`",
            "\"timeout_seconds\": 1800",
            "\"cwd\": \"<explicit working directory>\"",
            "opencode returns the structured shell result",
            "`data.id`, `status`, `exit_code`, `output`, `stderr`, `timed_out`, `duration_ms`",
        ] {
            assert!(
                !lower.contains(stale),
                "{doc} must not document the invented synchronous shell request/response \
                 shape/stale explicit-cwd contract: {stale}"
            );
        }
    }
    for doc in ["README.md", "AGENTS.md", "docs/opencode-plugin.md"] {
        let lower = normalized_lower(&read_repo_file(doc));
        assert!(
            lower.contains("1800") || lower.contains("long-running"),
            "{doc} must document long-running workflow timeouts (e.g. 1800s landing tests)"
        );
        assert!(
            lower.contains("timeout") || lower.contains("long-running"),
            "{doc} must document workflow command timeout behavior"
        );
    }
}

#[tokio::test]
async fn concurrent_dispatch_pre_worktree_commands_are_serialized_per_project() {
    let root = temp_root();
    let main = root.join("repo");
    std::fs::create_dir_all(&main).expect("repo dir");
    git_ok(&main, &["init", "-b", "master"]);
    git_ok(&main, &["config", "user.email", "test@example.com"]);
    git_ok(&main, &["config", "user.name", "Test User"]);
    write_commit(&main, "base.txt", "base\n", "base");
    let main = std::fs::canonicalize(&main).expect("canonicalize");
    let worktree = root.join("wt");

    let s = bootstrap(root.clone(), worktree.display().to_string(), |config| {
        config.pre_worktree_command_timeout_secs = 5;
    })
    .await;
    s.fake.lock().expect("fake lock").execute_shell_commands = true;
    let project_id = create_synced_project(&s, &main).await;
    let script = "\
if ! mkdir .pre-worktree-serial-lock 2>/dev/null; then
  echo overlap >> .pre-worktree-overlap
  exit 9
fi
echo start $BOARD_CARD_ID >> .pre-worktree-events
sleep 0.4
echo end $BOARD_CARD_ID >> .pre-worktree-events
rmdir .pre-worktree-serial-lock
";
    put_project_settings(
        &s,
        &project_id,
        &json!({
            "ticket_start": {
                "worktree": "none",
                "pre_worktree_command": script
            }
        }),
    )
    .await;
    let first = create_card(&s, &project_id, "Serial dispatch A").await;
    let second = create_card(&s, &project_id, "Serial dispatch B").await;
    move_card_ready(&s, &first).await;
    move_card_ready(&s, &second).await;

    let (t1, t2) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(tick(&s), tick(&s))
    })
    .await
    .expect("concurrent ticks must complete without deadlock");

    assert!(
        !main.join(".pre-worktree-overlap").exists(),
        "concurrent dispatch pre_worktree_command invocations overlapped in the main checkout: \
         events={:?}, ticks=({t1}, {t2})",
        file_lines(&main.join(".pre-worktree-events"))
    );
    let prewt_calls = shell_calls(&s.fake)
        .iter()
        .filter(|call| call.command.contains("mkdir .pre-worktree-serial-lock"))
        .count();
    assert!(
        prewt_calls >= 2,
        "expected at least 2 pre_worktree_command shell calls, got {prewt_calls}: ({t1}, {t2})"
    );
    let total_failed = t1["failed"].as_u64().unwrap_or(0) + t2["failed"].as_u64().unwrap_or(0);
    let total_dispatched =
        t1["dispatched"].as_u64().unwrap_or(0) + t2["dispatched"].as_u64().unwrap_or(0);
    assert_eq!(total_failed, 0, "no dispatch should fail: ({t1}, {t2})");
    assert!(
        total_dispatched >= 2,
        "both dispatches should succeed: ({t1}, {t2})"
    );
    let events = file_lines(&main.join(".pre-worktree-events"));
    assert!(
        events.len() >= 4,
        "expected start/end events for both pre-worktree commands: {events:?}"
    );
    assert_eq!(
        events.len() % 2,
        0,
        "every start must have a matching end: {events:?}"
    );
    for pair in events.chunks(2) {
        assert!(
            pair[0].starts_with("start ") && pair[1].starts_with("end "),
            "pre-worktree commands must not interleave: {events:?}"
        );
        assert_eq!(
            &pair[0]["start ".len()..],
            &pair[1]["end ".len()..],
            "each start must be followed by its own end before the next start: {events:?}"
        );
    }
}

#[tokio::test]
async fn landing_pre_landing_and_dispatch_pre_worktree_main_operations_do_not_overlap() {
    let landing_script = "\
if ! mkdir .main-serial-lock 2>/dev/null; then
  echo landing-overlap >> .main-overlap
  exit 9
fi
echo pre-start >> .main-events
sleep 0.5
echo pre-end >> .main-events
rmdir .main-serial-lock
";
    let dispatch_script = "\
if ! mkdir .main-serial-lock 2>/dev/null; then
  echo dispatch-overlap >> .main-overlap
  exit 9
fi
echo prewt-start >> .main-events
sleep 0.5
echo prewt-end >> .main-events
rmdir .main-serial-lock
";
    let (s, main, _worktree, project_id, landing_card_id, _db) = prepare_landing_card_with_db(
        "main-lock-landing",
        None,
        json!({ "data": [] }),
        json!({
            "landing": {
                "strategy": "merge",
                "test_commands": ["true"],
                "pre_landing_command": landing_script
            },
            "ticket_start": {
                "worktree": "none",
                "pre_worktree_command": dispatch_script
            }
        }),
        5,
    )
    .await;
    s.fake.lock().expect("fake lock").execute_shell_commands = true;

    approve_card(&s, &landing_card_id).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if file_lines(&main.join(".main-events"))
            .iter()
            .any(|line| line == "pre-start")
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "pre_landing_command never started in the main checkout: {:?}",
            file_lines(&main.join(".main-events"))
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let dispatched_card_id = create_card(&s, &project_id, "Serial dispatch during landing").await;
    move_card_ready(&s, &dispatched_card_id).await;
    let tick_body = tokio::time::timeout(Duration::from_secs(10), tick(&s))
        .await
        .expect("dispatch tick must not deadlock while landing holds the main checkout lock");

    let landed_card = wait_landing_terminal(&s, &landing_card_id).await;
    assert_eq!(
        landed_card["landing_status"],
        json!("landed"),
        "landing should complete: {landed_card}\ncomments: {}",
        comments_text(&s, &landing_card_id).await
    );
    assert_eq!(landed_card["list_kind"], json!("done"), "{landed_card}");
    assert!(
        !main.join(".main-overlap").exists(),
        "landing pre_landing_command and dispatch pre_worktree_command overlapped in main: {:?}",
        file_lines(&main.join(".main-overlap"))
    );
    let dispatched_card = fetch_card(&s, &dispatched_card_id).await;
    assert!(
        dispatched_card["session_id"].as_str().is_some(),
        "dispatch should have succeeded while landing ran: tick={tick_body}, card={dispatched_card}"
    );
    assert_eq!(
        file_lines(&main.join(".main-events")),
        vec!["pre-start", "pre-end", "prewt-start", "prewt-end"],
        "main-checkout commands must run strictly in order (landing pre-landing then dispatch \
         pre-worktree, with no interleaving)"
    );
}

#[tokio::test]
async fn pre_worktree_error_releases_main_checkout_lock() {
    let root = temp_root();
    let main = root.join("repo");
    std::fs::create_dir_all(&main).expect("repo dir");
    git_ok(&main, &["init", "-b", "master"]);
    git_ok(&main, &["config", "user.email", "test@example.com"]);
    git_ok(&main, &["config", "user.name", "Test User"]);
    write_commit(&main, "base.txt", "base\n", "base");
    let main = std::fs::canonicalize(&main).expect("canonicalize");
    let worktree = root.join("wt");

    let s = bootstrap(root.clone(), worktree.display().to_string(), |config| {
        config.pre_worktree_command_timeout_secs = 5;
    })
    .await;
    s.fake.lock().expect("fake lock").execute_shell_commands = true;
    let project_id = create_synced_project(&s, &main).await;
    let script = "\
if ! mkdir .pre-worktree-lock 2>/dev/null; then
  echo overlap >> .pre-worktree-overlap
  exit 9
fi
sleep 0.4
rmdir .pre-worktree-lock
if mkdir .pre-worktree-first 2>/dev/null; then
  echo first-failure >> .pre-worktree-events
  echo first-run-failure
  exit 7
fi
echo second-success >> .pre-worktree-events
echo second-run-ok
";
    put_project_settings(
        &s,
        &project_id,
        &json!({
            "ticket_start": {
                "worktree": "none",
                "pre_worktree_command": script
            }
        }),
    )
    .await;
    let first = create_card(&s, &project_id, "Error release A").await;
    let second = create_card(&s, &project_id, "Error release B").await;
    move_card_ready(&s, &first).await;
    move_card_ready(&s, &second).await;

    let (t1, t2) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(tick(&s), tick(&s))
    })
    .await
    .expect("a failing pre_worktree_command must not leave the main checkout lock held");

    assert!(
        !main.join(".pre-worktree-overlap").exists(),
        "pre_worktree_command invocations overlapped in the main checkout: {:?}, ticks=({t1}, {t2})",
        file_lines(&main.join(".pre-worktree-events"))
    );
    let total_failed = t1["failed"].as_u64().unwrap_or(0) + t2["failed"].as_u64().unwrap_or(0);
    let total_dispatched =
        t1["dispatched"].as_u64().unwrap_or(0) + t2["dispatched"].as_u64().unwrap_or(0);
    assert_eq!(
        total_failed, 1,
        "exactly one pre_worktree_command should fail with exit 7: ({t1}, {t2})"
    );
    assert!(
        total_dispatched >= 1,
        "the serialized retry must dispatch after the error releases the lock: ({t1}, {t2})"
    );
    let events = file_lines(&main.join(".pre-worktree-events"));
    assert_eq!(
        events.first().map(String::as_str),
        Some("first-failure"),
        "first run should fail: {events:?}"
    );
    assert!(
        events.iter().skip(1).any(|line| line == "second-success"),
        "the lock must be released on error so the second run succeeds: {events:?}"
    );
}

#[tokio::test]
async fn landing_pre_landing_timeout_releases_main_checkout_lock() {
    let (s, _main, _worktree, project_id, landing_card_id, _db) = prepare_landing_card_with_db(
        "main-lock-timeout",
        None,
        json!({ "data": [] }),
        json!({
            "landing": {
                "strategy": "merge",
                "test_commands": ["true"],
                "pre_landing_command": "echo PRELANDING_TIMEOUT_MARKER"
            },
            "ticket_start": {
                "worktree": "none",
                "pre_worktree_command": "echo PREWT_AFTER_LANDING_TIMEOUT"
            }
        }),
        5,
    )
    .await;
    {
        let mut st = s.fake.lock().expect("fake lock");
        st.execute_shell_commands = true;
        st.long_running_command = Some((
            "PRELANDING_TIMEOUT_MARKER".to_owned(),
            Duration::from_secs(60),
        ));
    }

    approve_card(&s, &landing_card_id).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let pre_landing_started = loop {
        if let Some(started) = shell_started_ms(&s.fake, "PRELANDING_TIMEOUT_MARKER") {
            break started;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "pre_landing_command shell never started"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };

    let dispatched_card_id = create_card(&s, &project_id, "Dispatch after landing timeout").await;
    move_card_ready(&s, &dispatched_card_id).await;
    let tick_body = tokio::time::timeout(Duration::from_secs(10), tick(&s))
        .await
        .expect("dispatch tick must not deadlock while pre_landing_command is timing out");

    let prewt_started = shell_started_ms(&s.fake, "PREWT_AFTER_LANDING_TIMEOUT")
        .expect("pre_worktree_command shell should run");
    assert!(
        prewt_started - pre_landing_started >= 700,
        "dispatch pre_worktree_command must wait for the ~1s pre_landing_command timeout \
         to release the main-checkout lock (delta={}ms, tick={tick_body})",
        prewt_started - pre_landing_started
    );

    let landing_card = wait_landing_terminal(&s, &landing_card_id).await;
    assert_eq!(
        landing_card["landing_status"],
        json!("failed"),
        "timed-out pre_landing_command must fail the landing: {landing_card}"
    );
    let comments = comments_text(&s, &landing_card_id).await;
    assert!(
        comments.contains("pre-landing-command"),
        "failure must name the pre-landing-command step: {comments}"
    );
    assert!(
        tick_body["dispatched"].as_u64().unwrap_or(0) >= 1,
        "dispatch should succeed after the main-checkout lock is released: {tick_body}"
    );
    let dispatched_card = fetch_card(&s, &dispatched_card_id).await;
    assert!(
        dispatched_card["session_id"].as_str().is_some(),
        "dispatched card should have a session: {dispatched_card}"
    );
}

#[test]
fn main_checkout_lock_serialization_is_documented() {
    for doc in ["README.md", "AGENTS.md"] {
        let lower = normalized_lower(&read_repo_file(doc));
        for phrase in [
            "per-project main-checkout lock",
            "landing_lock",
            "pre_worktree_command",
            "pre_landing_command",
            "lock order",
        ] {
            assert!(
                lower.contains(phrase),
                "{doc} must document `{phrase}` so the main-checkout lock ordering is clear"
            );
        }
    }
}
