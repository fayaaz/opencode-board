//! Project-configurable review workflows: human (default), AI and hybrid.
//! Covers settings persistence/patch/reset, AI approve/request-changes/
//! needs-human, hybrid mode, bounded review loops, landing integration and
//! reviewer failure/timeout handling.

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, Query, State};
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
    let root = std::env::temp_dir().join(format!("opencode-board-review-root-{}", Uuid::new_v4()));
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
    StreamingPartialThenTerminal {
        terminal_after_ms: u64,
    },
    StreamingPartialStalled,
    LegacyTimestamplessStable,
    TerminalNoVerdict,
    /// Keeps streaming progress items until the test flips
    /// `FakeState::reviewer_terminal`, then returns a terminal approve
    /// verdict. Used by restart tests where the reviewer was already running
    /// before the restart (no prompt to anchor elapsed time to).
    ProgressThenTerminalOnFlag,
    /// OPENCO-70 shape: the only in-flight part is an async subagent `task`
    /// tool part whose child is already idle. It must not keep a dead reviewer
    /// "running" forever.
    StuckAsyncToolPart,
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
    shell_counter: usize,
    session_dirs: HashMap<String, String>,
    shells: HashMap<String, FakeShellRecord>,
    shell_order: Vec<String>,
    reviewer_terminal: bool,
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

/// A real-shaped in-flight streaming assistant item: `time.created` is
/// present, but there is no `time.completed` and no `finish` yet, and it
/// carries only plain text (no tool part). The text is deliberately
/// identical on every fetch, modelling a pause between stream chunks.
fn reviewer_streaming_partial_item() -> Value {
    json!({
        "id": "msg_rev_streaming",
        "role": "assistant",
        "time": { "created": 3000.0 },
        "content": [{
            "type": "text",
            "text": "Review complete. I"
        }],
    })
}

fn reviewer_streaming_terminal_item() -> Value {
    json!({
        "id": "msg_rev_streaming",
        "role": "assistant",
        "finish": "stop",
        "time": { "created": 3000.0, "completed": 3001.0 },
        "content": [{
            "type": "text",
            "text": "Review complete. I verified the work.\nREVIEW_VERDICT: approve\nREVIEW_FEEDBACK: Looks good."
        }],
    })
}

/// A genuinely terminal assistant item (`finish: "stop"` +
/// `time.completed`) whose text carries no verdict at all.
fn reviewer_terminal_no_verdict_item() -> Value {
    json!({
        "id": "msg_rev_terminal_no_verdict",
        "role": "assistant",
        "finish": "stop",
        "time": { "created": 4000.0, "completed": 4001.0 },
        "content": [{
            "type": "text",
            "text": "Review complete. No verdict here."
        }],
    })
}

/// A terminal reviewer reply whose transcript only shows a permanently
/// `running` async subagent tool part (`metadata.sessionId` points at a child
/// that is no longer active). Real transcripts keep this part `running` after
/// the child finished, so liveness must be corroborated against the child.
fn reviewer_stuck_async_tool_item() -> Value {
    json!({
        "id": "msg_rev_stuck_task",
        "role": "assistant",
        "finish": "tool-calls",
        "time": { "created": 5000.0 },
        "content": [
            { "type": "text", "text": "Delegated a final check to a subagent." },
            {
                "type": "tool",
                "name": "task",
                "state": {
                    "status": "running",
                    "metadata": { "sessionId": "ses_child" }
                }
            }
        ],
    })
}

/// A legacy timestamp-less assistant item: no `finish`, no `time` at all,
/// plain text only. These fakes have no in-flight signals, so the
/// stable-text fallback is expected to keep finalizing them.
fn reviewer_legacy_timestampless_item() -> Value {
    json!({
        "id": "msg_rev_legacy",
        "role": "assistant",
        "content": [{
            "type": "text",
            "text": "REVIEW_VERDICT: approve\nREVIEW_FEEDBACK: Legacy stable text."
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
    st.session_dirs.insert(id.clone(), directory);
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
    let rest = rest
        .strip_prefix('\n')
        .or_else(|| rest.strip_prefix("\r\n"))
        .unwrap_or(rest);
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
            }
        }
    }
    let session_cwd = {
        let mut st = state.lock().expect("fake state lock");
        let cwd = st.session_dirs.get(&id).cloned().unwrap_or_default();
        st.session_dirs.insert(id.clone(), cwd.clone());
        st.shell_counter += 1;
        if let Some(message) = body_error {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({ "_tag": "InvalidRequestError", "message": message })),
            ));
        }
        cwd
    };
    let started_ms = now_ms();
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c")
        .arg(&command)
        .current_dir(&session_cwd)
        .env("PATH", host_ops::shell_path_with_board_cli())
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
    let shell_id = format!("sh_{shell_counter}");
    let record = FakeShellRecord {
        id: shell_id.clone(),
        message_id: format!("msg_shell_{shell_counter}"),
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
    let st = state.lock().expect("fake state lock");
    let Some(record) = st.shells.get(&shell_id) else {
        return Err((
            StatusCode::NOT_FOUND,
            Json(
                json!({ "_tag": "ShellNotFoundError", "id": shell_id, "message": "shell not found" }),
            ),
        ));
    };
    Ok(Json(json!({
        "location": { "directory": record.cwd },
        "data": shell_info_json(record),
    })))
}

async fn fake_shell_output(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(shell_id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let st = state.lock().expect("fake state lock");
    let Some(record) = st.shells.get(&shell_id) else {
        return Err((
            StatusCode::NOT_FOUND,
            Json(
                json!({ "_tag": "ShellNotFoundError", "id": shell_id, "message": "shell not found" }),
            ),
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
    let mut st = state.lock().expect("fake state lock");
    st.session_dirs.insert(id, directory);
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
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mut st = state.lock().expect("fake state lock");
    let shell_messages: Vec<Value> = st
        .shell_order
        .iter()
        .filter_map(|shell_id| st.shells.get(shell_id))
        .filter(|record| record.session_id == id)
        .map(shell_message_json)
        .collect();
    if params.get("type").map(String::as_str) == Some("shell") {
        let mut shell_messages = shell_messages;
        if params.get("order").map(String::as_str) == Some("desc") {
            shell_messages.reverse();
        }
        return Ok(Json(json!({ "data": shell_messages })));
    }
    if params.contains_key("type") {
        return Ok(Json(json!({ "data": [] })));
    }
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
            ReviewerScript::StreamingPartialThenTerminal { terminal_after_ms }
                if elapsed_ms >= *terminal_after_ms =>
            {
                reviewer_streaming_terminal_item()
            }
            ReviewerScript::StreamingPartialThenTerminal { .. }
            | ReviewerScript::StreamingPartialStalled => reviewer_streaming_partial_item(),
            ReviewerScript::LegacyTimestamplessStable => reviewer_legacy_timestampless_item(),
            ReviewerScript::TerminalNoVerdict => reviewer_terminal_no_verdict_item(),
            ReviewerScript::ProgressThenTerminalOnFlag => {
                if st.reviewer_terminal {
                    reviewer_terminal_item()
                } else {
                    reviewer_progress_item(counter)
                }
            }
            ReviewerScript::StuckAsyncToolPart => reviewer_stuck_async_tool_item(),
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
                item["finish"] = json!(if index + 1 == total {
                    "stop"
                } else {
                    "tool-calls"
                });
            }
            item
        })
        .collect();
    let mut data = data;
    data.extend(shell_messages);
    if params.get("order").map(String::as_str) == Some("desc") {
        data.reverse();
    }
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
        .route(
            "/api/session",
            post(fake_create_session).get(fake_session_list),
        )
        .route("/api/session/active", get(fake_active))
        .route("/api/session/{id}/agent", post(fake_session_agent))
        .route("/api/session/{id}/model", post(fake_session_model))
        .route("/api/session/{id}/move", post(fake_session_move))
        .route("/api/session/{id}/prompt", post(fake_session_prompt))
        .route("/api/session/{id}/shell", post(fake_session_shell))
        .route("/api/session/{id}/message", get(fake_session_messages))
        .route("/api/shell/{id}", get(fake_shell_get))
        .route("/api/shell/{id}/output", get(fake_shell_output))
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

async fn post_json(
    app: Router,
    uri: &str,
    payload: &Value,
    cookie: &str,
) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "POST", uri, Some(cookie), Some(payload)).await
}

async fn put_json(
    app: Router,
    uri: &str,
    payload: &Value,
    cookie: &str,
) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "PUT", uri, Some(cookie), Some(payload)).await
}

async fn patch_json(
    app: Router,
    uri: &str,
    payload: &Value,
    cookie: &str,
) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "PATCH", uri, Some(cookie), Some(payload)).await
}

struct Setup {
    app: Router,
    cookie: String,
    fake: Arc<Mutex<FakeState>>,
    fake_url: String,
    db_url: String,
    root: PathBuf,
}

async fn bootstrap_with_config(root: PathBuf, config_edit: impl FnOnce(&mut Config)) -> Setup {
    let db_url = temp_database_url();
    let (fake_url, fake) = spawn_fake_opencode().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("board test listener binds");
    let board_addr = listener.local_addr().expect("board test listener addr");
    let mut config = Config::for_test(&db_url);
    config.opencode_url = fake_url.clone();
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
        fake_url,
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
    let (status, _h, body) =
        get_json(s.app.clone(), &format!("/api/cards/{card_id}"), &s.cookie).await;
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

// ---------------------------------------------------------------------------
// Reviewer tool-verdict helpers: scoped review token prompt parsing, Bearer
// requests without a session cookie, and direct DB state/token seeding for
// deterministic rejection tests.
// ---------------------------------------------------------------------------

fn sha256_hex(text: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn is_64_hex(text: &str) -> bool {
    text.len() == 64 && text.chars().all(|c| c.is_ascii_hexdigit())
}

/// Parse the fenced ```board-context JSON block from a prompt (mirrors
/// tests/board_cli.rs).
fn extract_board_context(prompt: &str) -> Value {
    let fence = "```board-context";
    let start = prompt
        .find(fence)
        .unwrap_or_else(|| panic!("prompt should contain a board-context block, got:\n{prompt}"));
    let rest = &prompt[start + fence.len()..];
    let rest = rest.strip_prefix('\n').unwrap_or(rest);
    let end = rest
        .find("```")
        .unwrap_or_else(|| panic!("board-context block should be fenced closed, got:\n{prompt}"));
    serde_json::from_str(rest[..end].trim()).unwrap_or_else(|err| {
        panic!("board-context block should be valid JSON ({err}), got:\n{prompt}")
    })
}

fn board_token_from_prompt(prompt: &str) -> String {
    let marker = "BOARD_TOKEN=";
    let start = prompt
        .find(marker)
        .unwrap_or_else(|| panic!("prompt should contain BOARD_TOKEN=, got:\n{prompt}"));
    let rest = &prompt[start + marker.len()..];
    rest.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .next()
        .expect("BOARD_TOKEN= should be followed by a token")
        .to_owned()
}

async fn wait_for_reviewer_prompt(s: &Setup, session_id: &str) -> String {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let prompts = prompts_to(s, session_id);
        if let Some(prompt) = prompts.into_iter().next() {
            return prompt;
        }
        if std::time::Instant::now() >= deadline {
            let all = s
                .fake
                .lock()
                .expect("fake lock")
                .prompts
                .iter()
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>();
            panic!(
                "timed out waiting for reviewer prompt to {session_id}; prompt session ids so far: {all:?}"
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// Assert the reviewer prompt carries the scoped tool-submission instructions
/// and return the review token (board-context token == BOARD_TOKEN prefix).
fn scoped_review_token_from_prompt(prompt: &str, card_id: &str, project_id: &str) -> String {
    assert!(
        prompt.contains("board_review_verdict"),
        "reviewer prompt must instruct submitting via board_review_verdict, got:\n{prompt}"
    );
    assert!(
        prompt.contains("review-verdict"),
        "reviewer prompt must mention the review-verdict CLI/endpoint, got:\n{prompt}"
    );
    assert!(
        prompt.contains("```board-context"),
        "reviewer prompt must carry a fenced board-context block, got:\n{prompt}"
    );
    assert!(
        prompt.contains("BOARD_TOKEN="),
        "reviewer prompt must carry a BOARD_TOKEN= prefix, got:\n{prompt}"
    );
    let inline_token = board_token_from_prompt(prompt);
    assert!(
        is_64_hex(&inline_token),
        "BOARD_TOKEN= should be a 64-hex token, got: {inline_token:?} in:\n{prompt}"
    );
    let context = extract_board_context(prompt);
    assert_eq!(
        context["card_id"],
        json!(card_id),
        "board-context card_id should match the card; context: {context} prompt:\n{prompt}"
    );
    assert_eq!(
        context["project_id"],
        json!(project_id),
        "board-context project_id should match the project; context: {context} prompt:\n{prompt}"
    );
    let context_token = context["token"]
        .as_str()
        .or_else(|| context["board_token"].as_str())
        .unwrap_or_else(|| {
            panic!("board-context block should contain a token, got: {context} in:\n{prompt}")
        });
    assert!(
        is_64_hex(context_token),
        "board-context token should be 64-hex, got: {context_token:?} in:\n{prompt}"
    );
    assert_eq!(
        context_token, inline_token,
        "board-context token must match the BOARD_TOKEN= prefix token; context: {context} prompt:\n{prompt}"
    );
    context_token.to_owned()
}

/// Bearer-token request without any session cookie (mirrors tests/board_cli.rs).
async fn bearer_request_json(
    app: Router,
    method: &str,
    uri: &str,
    bearer: Option<&str>,
    payload: Option<&Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if payload.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    if let Some(token) = bearer {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let body = match payload {
        Some(payload) => Body::from(serde_json::to_string(payload).expect("serialize")),
        None => Body::empty(),
    };
    let request = builder.body(body).expect("request builds");
    let (status, _headers, bytes) = send(app, request).await;
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

async fn get_with_bearer(app: Router, uri: &str, token: &str) -> (StatusCode, Value) {
    bearer_request_json(app, "GET", uri, Some(token), None).await
}

async fn patch_with_bearer(
    app: Router,
    uri: &str,
    token: &str,
    payload: &Value,
) -> (StatusCode, Value) {
    bearer_request_json(app, "PATCH", uri, Some(token), Some(payload)).await
}

async fn post_with_bearer(
    app: Router,
    uri: &str,
    token: &str,
    payload: &Value,
) -> (StatusCode, Value) {
    bearer_request_json(app, "POST", uri, Some(token), Some(payload)).await
}

async fn post_review_verdict(
    s: &Setup,
    card_id: &str,
    token: &str,
    verdict: &str,
    feedback: &str,
) -> (StatusCode, Value) {
    post_with_bearer(
        s.app.clone(),
        &format!("/api/cards/{card_id}/review-verdict"),
        token,
        &json!({ "verdict": verdict, "feedback": feedback }),
    )
    .await
}

/// Set a card's AI-review state directly (deterministic rejection tests).
async fn set_card_review_state(
    s: &Setup,
    card_id: &str,
    review_status: &str,
    review_rounds: i64,
    review_session_id: &str,
) {
    let pool = sqlx::SqlitePool::connect(&s.db_url)
        .await
        .expect("db connects");
    sqlx::query(
        "UPDATE cards SET review_status = ?, review_rounds = ?, review_session_id = ? WHERE id = ?",
    )
    .bind(review_status)
    .bind(review_rounds)
    .bind(review_session_id)
    .bind(card_id)
    .execute(&pool)
    .await
    .expect("card review state update");
    pool.close().await;
}

fn future_expiry() -> String {
    (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339()
}

/// Column values of a token row seeded directly into `api_tokens`.
struct ApiTokenSeed<'a> {
    session_id: &'a str,
    token_kind: &'a str,
    review_round: Option<i64>,
    token: &'a str,
    expires_at: &'a str,
}

/// Insert a token row directly into `api_tokens`. When the review-token
/// columns (`token_kind`/`review_round`) exist (post-migration) they are set;
/// on a pre-migration DB the plain insert keeps the first RED failure at the
/// HTTP/prompt assertion rather than a missing-column SQL error.
async fn insert_api_token_row(s: &Setup, project_id: &str, card_id: &str, seed: ApiTokenSeed<'_>) {
    let ApiTokenSeed {
        session_id,
        token_kind,
        review_round,
        token,
        expires_at,
    } = seed;
    let pool = sqlx::SqlitePool::connect(&s.db_url)
        .await
        .expect("test pool should connect to the board db");
    let columns: Vec<String> =
        sqlx::query_scalar::<_, String>("SELECT name FROM pragma_table_info('api_tokens')")
            .fetch_all(&pool)
            .await
            .expect("pragma_table_info should succeed");
    let has_review_columns =
        columns.iter().any(|c| c == "token_kind") && columns.iter().any(|c| c == "review_round");
    let now = chrono::Utc::now().to_rfc3339();
    if has_review_columns {
        sqlx::query(
            "INSERT INTO api_tokens \
             (id, token_hash, project_id, card_id, session_id, agent_slug, token_kind, review_round, created_at, expires_at, revoked_at) \
             VALUES (?, ?, ?, ?, ?, NULL, ?, ?, ?, ?, NULL)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(sha256_hex(token))
        .bind(project_id)
        .bind(card_id)
        .bind(session_id)
        .bind(token_kind)
        .bind(review_round)
        .bind(now)
        .bind(expires_at)
        .execute(&pool)
        .await
        .expect("inserting a review-scoped api token should succeed");
    } else {
        sqlx::query(
            "INSERT INTO api_tokens \
             (id, token_hash, project_id, card_id, session_id, agent_slug, created_at, expires_at, revoked_at) \
             VALUES (?, ?, ?, ?, ?, NULL, ?, ?, NULL)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(sha256_hex(token))
        .bind(project_id)
        .bind(card_id)
        .bind(session_id)
        .bind(now)
        .bind(expires_at)
        .execute(&pool)
        .await
        .expect("inserting an api token should succeed");
    }
    pool.close().await;
}

async fn insert_review_token(
    s: &Setup,
    project_id: &str,
    card_id: &str,
    session_id: &str,
    review_round: i64,
    token: &str,
    expires_at: &str,
) {
    insert_api_token_row(
        s,
        project_id,
        card_id,
        ApiTokenSeed {
            session_id,
            token_kind: "review",
            review_round: Some(review_round),
            token,
            expires_at,
        },
    )
    .await
}

async fn insert_agent_token(
    s: &Setup,
    project_id: &str,
    card_id: &str,
    session_id: &str,
    token: &str,
    expires_at: &str,
) {
    insert_api_token_row(
        s,
        project_id,
        card_id,
        ApiTokenSeed {
            session_id,
            token_kind: "agent",
            review_round: None,
            token,
            expires_at,
        },
    )
    .await
}

/// Fetch the stored api_tokens row for a plaintext token as JSON (asserts the
/// agreed review-token columns after the migration lands).
async fn fetch_token_row(s: &Setup, token: &str) -> Value {
    use sqlx::Row as _;
    let pool = sqlx::SqlitePool::connect(&s.db_url)
        .await
        .expect("test pool should connect to the board db");
    let row = sqlx::query(
        "SELECT token_kind, review_round, session_id, card_id, project_id \
         FROM api_tokens WHERE token_hash = ?",
    )
    .bind(sha256_hex(token))
    .fetch_optional(&pool)
    .await
    .expect("token row query should succeed")
    .unwrap_or_else(|| panic!("api_tokens row for the review token should exist"));
    let value = json!({
        "token_kind": row.get::<String, _>("token_kind"),
        "review_round": row.get::<i64, _>("review_round"),
        "session_id": row.get::<String, _>("session_id"),
        "card_id": row.get::<String, _>("card_id"),
        "project_id": row.get::<String, _>("project_id"),
    });
    pool.close().await;
    value
}

/// Fresh AI-review setup for the tool-verdict tests: 2s reviewer (idle)
/// timeout, 10ms polls, card in Review with a card session, reviewer scripted
/// to stream identical partial prose with no verdict.
async fn setup_review_tool_case(
    name: &str,
    dir_name: &str,
    review_settings: Value,
) -> (Setup, String, String) {
    let s = bootstrap_with_config(temp_root(), |config| {
        config.review_timeout_secs = 2;
        config.review_poll_interval_ms = 10;
    })
    .await;
    let project_id = create_project(&s, name, &s.root.join(dir_name)).await;
    let _ = put_settings(&s, &project_id, &json!({ "review": review_settings })).await;
    let card_id = create_review_card(&s, &project_id, name).await;
    set_card_session(&s, &card_id, "card_ses_1", None).await;
    configure_reviewer_script(&s, ReviewerScript::StreamingPartialStalled);
    (s, project_id, card_id)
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
    GitEnv { main_dir, worktree }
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
    let (status, _h, reset_null) =
        put_settings_allow_error(&s, &project_id, &json!({ "review": null })).await;
    assert_eq!(status, StatusCode::OK, "null reset review: {reset_null}");
    assert_eq!(reset_null["review"]["mode"], json!("human"));

    // Invalid values are rejected (and leave settings intact).
    let (status, _h, bad) =
        put_settings_allow_error(&s, &project_id, &json!({ "review": { "mode": "bogus" } })).await;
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

async fn put_settings_allow_error(
    s: &Setup,
    project_id: &str,
    payload: &Value,
) -> (StatusCode, HeaderMap, Value) {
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
    queue_replies(
        &s,
        vec!["REVIEW_VERDICT: approve\nREVIEW_FEEDBACK: Looks good and tests pass."],
    );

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
    queue_replies(
        &s,
        vec!["REVIEW_VERDICT: approve\nREVIEW_FEEDBACK: looks fine"],
    );

    tick(&s).await;
    let card = wait_for_card(
        &s,
        &card_id,
        |card| card["landing_status"] == json!("failed"),
        "landing test gate failure",
    )
    .await;
    assert_eq!(
        card["list_kind"],
        json!("review"),
        "card stays in review: {card}"
    );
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
    queue_replies(
        &s,
        vec!["{\"verdict\":\"approve\",\"feedback\":\"Ready to land\"}"],
    );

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
        comments.iter().any(|c| c["body"]
            .as_str()
            .unwrap_or("")
            .contains("AI review verdict: request_changes")),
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
        comments
            .iter()
            .any(|c| c["body"].as_str().unwrap_or("").contains("round limit")),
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
    queue_replies(
        &s,
        vec!["REVIEW_VERDICT: approve\nREVIEW_FEEDBACK: Advisory approval."],
    );

    tick(&s).await;
    let card = wait_for_card(
        &s,
        &card_id,
        |card| card["review_status"] == json!("approved"),
        "hybrid advisory approval",
    )
    .await;
    assert_eq!(
        card["list_kind"],
        json!("review"),
        "card stays for human: {card}"
    );
    assert_eq!(card["review_verdict"], json!("approve"));
    assert_eq!(
        card["landing_status"],
        Value::Null,
        "hybrid must not auto-land"
    );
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
    assert_eq!(
        status,
        StatusCode::OK,
        "human approve in hybrid: {approved}"
    );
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
    assert_eq!(
        card["list_kind"],
        json!("review"),
        "card stays in review: {card}"
    );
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

#[tokio::test]
async fn reviewer_streaming_partial_text_waits_for_terminal_verdict() {
    let s = bootstrap_with_config(temp_root(), |config| {
        config.review_timeout_secs = 5;
        config.review_poll_interval_ms = 10;
    })
    .await;
    let project_id = create_project(
        &s,
        "Streaming Partial Verdict",
        &s.root.join("streaming-partial-verdict"),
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
    let card_id = create_review_card(
        &s,
        &project_id,
        "Reviewer streams partial text then verdict",
    )
    .await;
    set_card_session(&s, &card_id, "card_ses_1", None).await;
    // Session stays active and returns the identical partial streaming
    // item (time.created, no time.completed, no finish, verdict missing)
    // for ~500ms, then completes with a terminal approve verdict. The
    // identical polls must not be mistaken for a finished reply.
    configure_reviewer_script(
        &s,
        ReviewerScript::StreamingPartialThenTerminal {
            terminal_after_ms: 500,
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
        "streaming partial reviewer outcome",
        std::time::Duration::from_secs(6),
    )
    .await;
    let elapsed = started.elapsed();
    assert_eq!(
        card["review_status"],
        json!("approved"),
        "reviewer must wait for the terminal verdict instead of finalizing the repeated partial streaming text; elapsed {elapsed:?} card: {card}"
    );
    assert_eq!(card["review_verdict"], json!("approve"), "card: {card}");
    assert!(
        card["review_error"].is_null() || card["review_error"].as_str().unwrap_or("").is_empty(),
        "approved review must not record an error: {card}"
    );
    assert!(
        elapsed >= std::time::Duration::from_millis(400),
        "review must actually wait for the terminal message (~500ms), not finalize from partial text after a couple of polls; elapsed {elapsed:?} card: {card}"
    );
}

#[tokio::test]
async fn reviewer_streaming_partial_text_stalled_times_out_not_verdict_failure() {
    let s = bootstrap_with_config(temp_root(), |config| {
        config.review_timeout_secs = 1;
        config.review_poll_interval_ms = 10;
    })
    .await;
    let project_id = create_project(
        &s,
        "Streaming Partial Stalled",
        &s.root.join("streaming-partial-stalled"),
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
    let card_id =
        create_review_card(&s, &project_id, "Reviewer stalls on partial streaming text").await;
    set_card_session(&s, &card_id, "card_ses_1", None).await;
    // Session stays active forever returning the identical partial
    // streaming item. That is a stalled stream, so the idle timeout must
    // fire — not an early stable-snapshot "no recognised verdict" failure.
    configure_reviewer_script(&s, ReviewerScript::StreamingPartialStalled);

    let started = std::time::Instant::now();
    tick(&s).await;
    let card = wait_for_card_within(
        &s,
        &card_id,
        |card| card["review_status"] == json!("failed"),
        "stalled streaming reviewer timeout",
        std::time::Duration::from_secs(6),
    )
    .await;
    let elapsed = started.elapsed();
    assert_eq!(card["review_status"], json!("failed"), "card: {card}");
    let review_error = card["review_error"].as_str().unwrap_or("");
    assert!(
        review_error.contains("timed out"),
        "stalled streaming reviewer must fail with an idle timeout, not a verdict-parse failure; elapsed {elapsed:?} card: {card}"
    );
    assert!(
        !review_error.contains("no recognised verdict"),
        "stalled streaming reviewer must not be finalized from partial text as a missing verdict; elapsed {elapsed:?} card: {card}"
    );
    assert_eq!(card["review_verdict"], json!("needs_human"), "card: {card}");
    assert!(
        s.fake
            .lock()
            .expect("fake lock")
            .interrupts
            .iter()
            .any(|id| id == "rev_ses_1"),
        "timed-out streaming reviewer session is interrupted"
    );
    assert!(
        elapsed >= std::time::Duration::from_millis(800),
        "timeout must not fire early on stable partial text; elapsed {elapsed:?} card: {card}"
    );
}

#[tokio::test]
async fn reviewer_legacy_timestampless_stable_text_still_finalizes() {
    let s = setup().await;
    let project_id = create_project(
        &s,
        "Legacy Timestampless Stable",
        &s.root.join("legacy-timestampless-stable"),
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
    let card_id = create_review_card(&s, &project_id, "Legacy timestampless reviewer reply").await;
    set_card_session(&s, &card_id, "card_ses_1", None).await;
    // Identical legacy items with no finish and no time at all on every
    // fetch: no in-flight signals, so the stable-text fallback must keep
    // finalizing these (guard against over-blocking the fallback).
    configure_reviewer_script(&s, ReviewerScript::LegacyTimestamplessStable);

    tick(&s).await;
    let card = wait_for_card_within(
        &s,
        &card_id,
        |card| {
            card["review_status"] == json!("approved") || card["review_status"] == json!("failed")
        },
        "legacy timestampless reviewer outcome",
        std::time::Duration::from_secs(6),
    )
    .await;
    assert_eq!(
        card["review_status"],
        json!("approved"),
        "legacy timestampless stable text must still finalize via the stability fallback; card: {card}"
    );
    assert_eq!(card["review_verdict"], json!("approve"), "card: {card}");
    assert!(
        card["review_error"].is_null() || card["review_error"].as_str().unwrap_or("").is_empty(),
        "approved review must not record an error: {card}"
    );
}

// ---------------------------------------------------------------------------
// Reviewer submits its verdict via the authenticated board tool (scoped
// review token), not fragile streamed-text parsing
// ---------------------------------------------------------------------------

#[tokio::test]
async fn review_tool_verdict_approve_drives_outcome_and_scoped_prompt() {
    let (s, project_id, card_id) = setup_review_tool_case(
        "Tool Approve Scoped Prompt",
        "tool-approve-scoped",
        json!({
            "mode": "ai",
            "reviewer_agent": "reviewer",
            "auto_approve": false
        }),
    )
    .await;

    tick(&s).await;
    let prompt = wait_for_reviewer_prompt(&s, "rev_ses_1").await;
    let token = scoped_review_token_from_prompt(&prompt, &card_id, &project_id);
    let token_row = fetch_token_row(&s, &token).await;
    assert_eq!(
        token_row["token_kind"],
        json!("review"),
        "token row: {token_row}"
    );
    assert_eq!(
        token_row["review_round"],
        json!(1),
        "token row: {token_row}"
    );
    assert_eq!(
        token_row["session_id"],
        json!("rev_ses_1"),
        "token row: {token_row}"
    );
    assert_eq!(
        token_row["card_id"],
        json!(card_id),
        "token row: {token_row}"
    );
    assert_eq!(
        token_row["project_id"],
        json!(project_id),
        "token row: {token_row}"
    );

    let (status, body) =
        post_review_verdict(&s, &card_id, &token, "approve", "Tool approval feedback.").await;
    assert_eq!(status, StatusCode::CREATED, "tool verdict POST: {body}");

    let card = wait_for_card_within(
        &s,
        &card_id,
        |card| card["review_status"] == json!("approved"),
        "tool-submitted approve outcome",
        std::time::Duration::from_secs(4),
    )
    .await;
    assert_eq!(card["review_verdict"], json!("approve"), "card: {card}");
    assert_eq!(
        card["review_feedback"],
        json!("Tool approval feedback."),
        "card: {card}"
    );
    assert!(
        card["review_error"].is_null() || card["review_error"].as_str().unwrap_or("").is_empty(),
        "tool-approved review must not record an error: {card}"
    );
    assert_eq!(
        card["list_kind"],
        json!("review"),
        "auto_approve=false keeps card in review: {card}"
    );
    let comments = list_comments(&s, &card_id).await;
    assert!(
        comments.iter().any(|c| {
            let body = c["body"].as_str().unwrap_or("");
            body.contains("AI review verdict: approve") && body.contains("Tool approval feedback.")
        }),
        "expected structured tool verdict comment, got: {comments:?}"
    );
}

#[tokio::test]
async fn review_tool_verdict_request_changes_and_needs_human_drive_same_outcomes() {
    // (a) request_changes with on_request_changes=auto returns the card to the
    // implementer session with the submitted feedback.
    {
        let (s, project_id, card_id) = setup_review_tool_case(
            "Tool Request Changes",
            "tool-request-changes",
            json!({
                "mode": "ai",
                "reviewer_agent": "reviewer",
                "on_request_changes": "auto",
                "max_rounds": 1,
                "auto_approve": false
            }),
        )
        .await;
        tick(&s).await;
        let prompt = wait_for_reviewer_prompt(&s, "rev_ses_1").await;
        let token = scoped_review_token_from_prompt(&prompt, &card_id, &project_id);
        let (status, body) = post_review_verdict(
            &s,
            &card_id,
            &token,
            "request_changes",
            "Tool-requested changes: add a regression test.",
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "tool verdict POST: {body}");

        let card = wait_for_card_within(
            &s,
            &card_id,
            |card| card["list_kind"] == json!("in_progress"),
            "tool-submitted request_changes returns card to in_progress",
            std::time::Duration::from_secs(4),
        )
        .await;
        assert_eq!(
            card["review_status"],
            json!("request_changes"),
            "card: {card}"
        );
        assert_eq!(
            card["review_verdict"],
            json!("request_changes"),
            "card: {card}"
        );
        assert_eq!(
            card["review_feedback"],
            json!("Tool-requested changes: add a regression test."),
            "card: {card}"
        );
        let card_prompts = prompts_to(&s, "card_ses_1");
        assert!(
            card_prompts
                .iter()
                .any(|p| p.contains("Tool-requested changes: add a regression test.")),
            "card session should be prompted with the tool feedback: {card_prompts:?}"
        );
    }

    // (b) needs_human stays in Review with the verdict/feedback visible.
    {
        let (s, project_id, card_id) = setup_review_tool_case(
            "Tool Needs Human",
            "tool-needs-human",
            json!({
                "mode": "ai",
                "reviewer_agent": "reviewer",
                "auto_approve": false
            }),
        )
        .await;
        tick(&s).await;
        let prompt = wait_for_reviewer_prompt(&s, "rev_ses_1").await;
        let token = scoped_review_token_from_prompt(&prompt, &card_id, &project_id);
        let (status, body) = post_review_verdict(
            &s,
            &card_id,
            &token,
            "needs_human",
            "Tool needs a product decision.",
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "tool verdict POST: {body}");

        let card = wait_for_card_within(
            &s,
            &card_id,
            |card| card["review_status"] == json!("needs_human"),
            "tool-submitted needs_human outcome",
            std::time::Duration::from_secs(4),
        )
        .await;
        assert_eq!(card["list_kind"], json!("review"), "card: {card}");
        assert_eq!(card["review_verdict"], json!("needs_human"), "card: {card}");
        assert_eq!(
            card["review_feedback"],
            json!("Tool needs a product decision."),
            "card: {card}"
        );
        let comments = list_comments(&s, &card_id).await;
        assert!(
            comments.iter().any(|c| c["body"]
                .as_str()
                .unwrap_or("")
                .contains("Tool needs a product decision.")),
            "feedback should be visible in a comment: {comments:?}"
        );
    }
}

#[tokio::test]
async fn review_tool_verdict_works_while_partial_streamed_text_has_no_verdict() {
    let (s, project_id, card_id) = setup_review_tool_case(
        "Tool Verdict Over Partial Stream",
        "tool-verdict-partial-stream",
        json!({
            "mode": "ai",
            "reviewer_agent": "reviewer",
            "auto_approve": false
        }),
    )
    .await;

    tick(&s).await;
    let prompt = wait_for_reviewer_prompt(&s, "rev_ses_1").await;
    let token = scoped_review_token_from_prompt(&prompt, &card_id, &project_id);
    // Let many polls stream the identical partial prose ("Review complete. I")
    // with no verdict and no terminal/completed signal before submitting.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    let (status, body) = post_review_verdict(
        &s,
        &card_id,
        &token,
        "approve",
        "Tool approval over a partial stream.",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "tool verdict POST: {body}");

    let card = wait_for_card_within(
        &s,
        &card_id,
        |card| card["review_status"] == json!("approved"),
        "tool approve over partial streamed text",
        std::time::Duration::from_secs(4),
    )
    .await;
    assert_eq!(card["review_verdict"], json!("approve"), "card: {card}");
    assert_eq!(
        card["review_feedback"],
        json!("Tool approval over a partial stream."),
        "card: {card}"
    );
    assert!(
        card["review_error"].is_null() || card["review_error"].as_str().unwrap_or("").is_empty(),
        "tool verdict over partial text must not record a failure: {card}"
    );
    let comments = list_comments(&s, &card_id).await;
    assert!(
        !comments.iter().any(|c| c["body"]
            .as_str()
            .unwrap_or("")
            .contains("did not contain a recognised verdict")),
        "partial streamed text must not produce a no-recognised-verdict failure comment: {comments:?}"
    );
}

#[tokio::test]
async fn review_token_is_scoped_to_verdict_endpoint_only() {
    let s = setup().await;
    let project_id =
        create_project(&s, "Review Token Scope", &s.root.join("review-token-scope")).await;
    let card_id = create_review_card(&s, &project_id, "Scoped review token card").await;
    let other_card_id = create_review_card(&s, &project_id, "Other review card").await;
    set_card_review_state(&s, &card_id, "reviewing", 1, "rev_ses_scope").await;
    let token = "a".repeat(64);
    insert_review_token(
        &s,
        &project_id,
        &card_id,
        "rev_ses_scope",
        1,
        &token,
        &future_expiry(),
    )
    .await;

    let (status, body) =
        get_with_bearer(s.app.clone(), &format!("/api/cards/{card_id}"), &token).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "GET card with review token: {body}"
    );
    let (status, body) = patch_with_bearer(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &token,
        &json!({ "title": "hijacked by review token" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "PATCH card with review token: {body}"
    );
    let (status, body) = post_with_bearer(
        s.app.clone(),
        &format!("/api/cards/{card_id}/approve"),
        &token,
        &json!({}),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "approve with review token: {body}"
    );
    let (status, body) = post_with_bearer(
        s.app.clone(),
        &format!("/api/cards/{card_id}/comments"),
        &token,
        &json!({ "body": "hijacked by review token" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "comment with review token: {body}"
    );
    let (status, body) = get_with_bearer(s.app.clone(), "/api/projects", &token).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "list projects with review token: {body}"
    );
    let (status, body) =
        post_review_verdict(&s, &other_card_id, &token, "approve", "wrong card").await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "verdict for wrong card with review token: {body}"
    );

    // A normal card/agent token and cookie auth must not submit a verdict.
    let agent_token = "b".repeat(64);
    insert_agent_token(
        &s,
        &project_id,
        &card_id,
        "card_ses_1",
        &agent_token,
        &future_expiry(),
    )
    .await;
    let (status, body) =
        post_review_verdict(&s, &card_id, &agent_token, "approve", "agent token verdict").await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "verdict with normal agent token: {body}"
    );
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/review-verdict"),
        &json!({ "verdict": "approve", "feedback": "cookie verdict" }),
        &s.cookie,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "verdict with cookie auth: {body}"
    );

    // The one allowed route succeeds and only records the submission: with no
    // poll loop running the card verdict state is untouched, no landing.
    let (status, body) =
        post_review_verdict(&s, &card_id, &token, "approve", "Scoped tool approval.").await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "verdict with review token: {body}"
    );
    let card = fetch_card(&s, &card_id).await;
    assert_eq!(
        card["list_kind"],
        json!("review"),
        "card after recorded verdict: {card}"
    );
    assert_eq!(
        card["review_status"],
        json!("reviewing"),
        "endpoint alone must not apply the verdict: {card}"
    );
    assert_eq!(
        card["review_verdict"],
        Value::Null,
        "card after recorded verdict: {card}"
    );
    assert_eq!(
        card["landing_status"],
        Value::Null,
        "review token must not approve landing: {card}"
    );
}

#[tokio::test]
async fn review_verdict_rejects_stale_wrong_round_wrong_session_expired_and_duplicate() {
    let s = setup().await;
    let project_id = create_project(
        &s,
        "Review Verdict Rejections",
        &s.root.join("review-verdict-rejections"),
    )
    .await;
    let card_id = create_review_card(&s, &project_id, "Verdict rejection card").await;
    set_card_review_state(&s, &card_id, "reviewing", 2, "rev_ses_a").await;

    let valid_token = "a".repeat(64);
    insert_review_token(
        &s,
        &project_id,
        &card_id,
        "rev_ses_a",
        2,
        &valid_token,
        &future_expiry(),
    )
    .await;
    let (status, body) =
        post_review_verdict(&s, &card_id, &valid_token, "approve", "first verdict").await;
    assert_eq!(status, StatusCode::CREATED, "first verdict POST: {body}");
    let (status, body) =
        post_review_verdict(&s, &card_id, &valid_token, "approve", "duplicate verdict").await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "duplicate verdict POST: {body}"
    );

    let wrong_round_token = "b".repeat(64);
    insert_review_token(
        &s,
        &project_id,
        &card_id,
        "rev_ses_a",
        1,
        &wrong_round_token,
        &future_expiry(),
    )
    .await;
    let (status, body) = post_review_verdict(
        &s,
        &card_id,
        &wrong_round_token,
        "approve",
        "stale round verdict",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "wrong-round verdict POST: {body}"
    );

    let wrong_session_token = "c".repeat(64);
    insert_review_token(
        &s,
        &project_id,
        &card_id,
        "rev_ses_other",
        2,
        &wrong_session_token,
        &future_expiry(),
    )
    .await;
    let (status, body) = post_review_verdict(
        &s,
        &card_id,
        &wrong_session_token,
        "approve",
        "wrong session verdict",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "wrong-session verdict POST: {body}"
    );

    // Card no longer reviewing: a fresh matching token still conflicts.
    set_card_review_state(&s, &card_id, "approved", 2, "rev_ses_a").await;
    let not_reviewing_token = "d".repeat(64);
    insert_review_token(
        &s,
        &project_id,
        &card_id,
        "rev_ses_a",
        2,
        &not_reviewing_token,
        &future_expiry(),
    )
    .await;
    let (status, body) = post_review_verdict(
        &s,
        &card_id,
        &not_reviewing_token,
        "approve",
        "not reviewing verdict",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "not-reviewing verdict POST: {body}"
    );

    // Expired token (card back in reviewing so only expiry can reject it).
    set_card_review_state(&s, &card_id, "reviewing", 2, "rev_ses_a").await;
    let expired_token = "e".repeat(64);
    insert_review_token(
        &s,
        &project_id,
        &card_id,
        "rev_ses_a",
        2,
        &expired_token,
        "2000-01-01T00:00:00+00:00",
    )
    .await;
    let (status, body) =
        post_review_verdict(&s, &card_id, &expired_token, "approve", "expired verdict").await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "expired verdict POST: {body}"
    );
}

#[tokio::test]
async fn terminal_text_without_verdict_fails_with_actionable_tool_message() {
    let s = bootstrap_with_config(temp_root(), |config| {
        config.review_timeout_secs = 2;
        config.review_poll_interval_ms = 10;
    })
    .await;
    let project_id = create_project(
        &s,
        "Terminal No Verdict",
        &s.root.join("terminal-no-verdict"),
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
    let card_id =
        create_review_card(&s, &project_id, "Terminal reviewer text has no verdict").await;
    set_card_session(&s, &card_id, "card_ses_1", None).await;
    // Genuinely terminal reviewer item (finish stop + time.completed) with
    // text but no verdict and no tool submission.
    configure_reviewer_script(&s, ReviewerScript::TerminalNoVerdict);

    tick(&s).await;
    let card = wait_for_card_within(
        &s,
        &card_id,
        |card| card["review_status"] == json!("failed"),
        "terminal text without verdict failure",
        std::time::Duration::from_secs(6),
    )
    .await;
    assert_eq!(card["list_kind"], json!("review"), "card: {card}");
    assert_eq!(card["review_verdict"], json!("needs_human"), "card: {card}");
    let review_error = card["review_error"]
        .as_str()
        .unwrap_or("")
        .to_ascii_lowercase();
    assert!(
        review_error.contains("recognised verdict") || review_error.contains("recognized verdict"),
        "review_error must keep naming the missing recognised verdict; card: {card}"
    );
    assert!(
        review_error.contains("board_review_verdict") || review_error.contains("review-verdict"),
        "review_error must tell the reviewer to submit via board_review_verdict / review-verdict; card: {card}"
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

// ---------------------------------------------------------------------------
// Restart recovery (OPENCO-154): a 'reviewing' marker persisted by a dead
// board process is reconciled on startup / coordinator tick (re-attach the
// existing reviewer session and process its verdict, re-queue, or finalize
// with an actionable reason) instead of sticking forever. A "restart" is a
// SECOND app/router over the same SQLite DB and fake OpenCode server: the old
// in-memory reviewer task is gone and the cookie stays valid (sessions are in
// the DB).
// ---------------------------------------------------------------------------

fn stale_review_timestamp() -> String {
    (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339()
}

struct ReviewStateSeed<'a> {
    review_status: &'a str,
    review_rounds: i64,
    review_session_id: Option<&'a str>,
    review_updated_at: Option<&'a str>,
    landing_status: Option<&'a str>,
}

async fn seed_card_review_state(s: &Setup, card_id: &str, seed: ReviewStateSeed<'_>) {
    let pool = sqlx::SqlitePool::connect(&s.db_url)
        .await
        .expect("db connects");
    sqlx::query(
        "UPDATE cards SET review_status = ?, review_rounds = ?, review_session_id = ?, \
         review_updated_at = ?, landing_status = ? WHERE id = ?",
    )
    .bind(seed.review_status)
    .bind(seed.review_rounds)
    .bind(seed.review_session_id)
    .bind(seed.review_updated_at)
    .bind(seed.landing_status)
    .bind(card_id)
    .execute(&pool)
    .await
    .expect("card review seed update");
    pool.close().await;
}

/// Seed the state a board process leaves behind when it dies mid-review:
/// `review_status='reviewing'` with an old heartbeat and the reviewer
/// session recorded.
async fn seed_stale_reviewing(s: &Setup, card_id: &str, session_id: &str, round: i64) {
    let old = stale_review_timestamp();
    seed_card_review_state(
        s,
        card_id,
        ReviewStateSeed {
            review_status: "reviewing",
            review_rounds: round,
            review_session_id: Some(session_id),
            review_updated_at: Some(&old),
            landing_status: None,
        },
    )
    .await;
}

/// Give a seeded `reviewing` marker a healthy-looking owner and future lease
/// so the existing expired-lease/missing-owner guard cannot explain a fix:
/// `review.stale` must be false for these tests.
async fn set_review_owner_and_lease(s: &Setup, card_id: &str, owner: &str, lease: &str) {
    let pool = sqlx::SqlitePool::connect(&s.db_url)
        .await
        .expect("db connects");
    sqlx::query("UPDATE cards SET review_owner = ?, review_lease_expires_at = ? WHERE id = ?")
        .bind(owner)
        .bind(lease)
        .bind(card_id)
        .execute(&pool)
        .await
        .expect("seed review owner and lease");
    pool.close().await;
}

async fn insert_review_verdict_submission(
    s: &Setup,
    project_id: &str,
    card_id: &str,
    review_round: i64,
    session_id: &str,
    verdict: &str,
    feedback: &str,
) {
    let pool = sqlx::SqlitePool::connect(&s.db_url)
        .await
        .expect("db connects");
    sqlx::query(
        "INSERT INTO review_verdict_submissions \
         (id, card_id, project_id, review_round, session_id, verdict, feedback, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(card_id)
    .bind(project_id)
    .bind(review_round)
    .bind(session_id)
    .bind(verdict)
    .bind(feedback)
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(&pool)
    .await
    .expect("inserting a review verdict submission");
    pool.close().await;
}

/// Simulate a board restart: build a SECOND app over the same SQLite database
/// and the same fake OpenCode server, reusing the original session cookie.
async fn restart(s: &Setup, config_edit: impl FnOnce(&mut Config)) -> Setup {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("restart listener binds");
    let board_addr = listener.local_addr().expect("restart listener addr");
    let mut config = Config::for_test(&s.db_url);
    config.opencode_url = s.fake_url.clone();
    config.opencode_password = Some("testpw".to_owned());
    config.project_roots = vec![s.root.clone()];
    config.review_timeout_secs = 2;
    config.review_poll_interval_ms = 10;
    config.board_url = Some(format!("http://127.0.0.1:{}", board_addr.port()));
    config_edit(&mut config);
    let app = build_app(config).await.expect("restart build_app succeeds");
    let serve_app = app.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, serve_app).await;
    });
    Setup {
        app,
        cookie: s.cookie.clone(),
        fake: s.fake.clone(),
        fake_url: s.fake_url.clone(),
        db_url: s.db_url.clone(),
        root: s.root.clone(),
    }
}

/// Project with AI review configured (auto_approve off so recovered verdicts
/// stay in Review for inspection) plus a card already in Review.
async fn setup_restart_review_case(name: &str, dir_name: &str) -> (Setup, String, String) {
    let s = bootstrap_with_config(temp_root(), |_| {}).await;
    let project_id = create_project(&s, name, &s.root.join(dir_name)).await;
    let _ = put_settings(
        &s,
        &project_id,
        &json!({
            "review": { "mode": "ai", "reviewer_agent": "reviewer", "auto_approve": false }
        }),
    )
    .await;
    let card_id = create_review_card(&s, &project_id, name).await;
    (s, project_id, card_id)
}

fn ai_review_comment_bodies(comments: &[Value]) -> Vec<String> {
    comments
        .iter()
        .filter_map(|c| c["body"].as_str())
        .filter(|body| body.contains("AI review verdict") || body.contains("AI review failed"))
        .map(str::to_owned)
        .collect()
}

fn ai_review_comment_posted(comments: &[Value]) -> bool {
    comments.iter().any(|c| {
        c["body"]
            .as_str()
            .unwrap_or("")
            .contains("AI review verdict")
    })
}

/// Bounded wait with a compact failure message (unlike `wait_for_card_within`,
/// which dumps the whole card JSON): on timeout it panics with just the review
/// and landing state, which is what a RED test is asserting about.
async fn wait_for_card_summary<F>(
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
            let summary = json!({
                "list_kind": card["list_kind"],
                "review_status": card["review_status"],
                "review_verdict": card["review_verdict"],
                "review_error": card["review_error"],
                "landing_status": card["landing_status"],
            });
            panic!("timed out waiting for {what}; card state: {summary}");
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn restart_after_reviewer_finished_recovers_text_verdict() {
    let (s, _project_id, card_id) =
        setup_restart_review_case("Restart Text Verdict", "restart-text-verdict").await;
    seed_stale_reviewing(&s, &card_id, "rev_ses_1", 1).await;
    // The reviewer finished before the board came back: its transcript has a
    // terminal verdict and the session is no longer active.
    configure_reviewer_script(&s, ReviewerScript::LegacyTimestamplessStable);
    s.fake.lock().expect("fake lock").reviewer_active = false;

    let restarted = restart(&s, |_| {}).await;
    tick(&restarted).await;
    let card = wait_for_card_summary(
        &restarted,
        &card_id,
        |card| card["review_status"] != json!("reviewing"),
        "restart clears the stale reviewing marker (reviewer already finished)",
        std::time::Duration::from_secs(3),
    )
    .await;
    assert_eq!(
        card["review_status"],
        json!("approved"),
        "the finished reviewer's terminal text verdict must be applied after a restart; card: {card}"
    );
    assert_eq!(
        card["review_verdict"],
        json!("approve"),
        "recovered text verdict must be recorded; card: {card}"
    );
    let comments = list_comments(&restarted, &card_id).await;
    assert!(
        ai_review_comment_posted(&comments),
        "restart recovery must post the AI review outcome comment, got: {comments:?}"
    );
}

#[tokio::test]
async fn restart_recovers_structured_verdict_submission() {
    let (s, project_id, card_id) =
        setup_restart_review_case("Restart Submission", "restart-submission").await;
    seed_stale_reviewing(&s, &card_id, "rev_ses_1", 1).await;
    insert_review_verdict_submission(
        &s,
        &project_id,
        &card_id,
        1,
        "rev_ses_1",
        "approve",
        "Submitted before the restart.",
    )
    .await;
    // The reviewer session is gone and its transcript is empty: the
    // persisted submission is the only surviving verdict.

    let restarted = restart(&s, |_| {}).await;
    tick(&restarted).await;
    let card = wait_for_card_summary(
        &restarted,
        &card_id,
        |card| card["review_status"] != json!("reviewing"),
        "restart recovers the persisted structured verdict submission",
        std::time::Duration::from_secs(3),
    )
    .await;
    assert_eq!(
        card["review_status"],
        json!("approved"),
        "the recorded structured verdict must be applied after a restart; card: {card}"
    );
    assert_eq!(
        card["review_verdict"],
        json!("approve"),
        "recovered structured verdict must be recorded; card: {card}"
    );
    assert_eq!(
        card["review_feedback"],
        json!("Submitted before the restart."),
        "the submission's feedback must be carried onto the card; card: {card}"
    );
    let comments = list_comments(&restarted, &card_id).await;
    assert!(
        ai_review_comment_posted(&comments),
        "restart recovery must post the AI review outcome comment, got: {comments:?}"
    );
}

#[tokio::test]
async fn restart_while_reviewer_running_reattaches_and_processes_later_verdict() {
    let (s, _project_id, card_id) =
        setup_restart_review_case("Restart Reattach", "restart-reattach").await;
    seed_stale_reviewing(&s, &card_id, "rev_ses_1", 1).await;
    // The reviewer session is still live and streaming progress at restart.
    configure_reviewer_script(&s, ReviewerScript::ProgressThenTerminalOnFlag);

    let restarted = restart(&s, |_| {}).await;
    tick(&restarted).await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let card = fetch_card(&restarted, &card_id).await;
    assert!(
        card["review_status"] != json!("failed") && card["review_status"] != json!("needs_human"),
        "a restart must not fail a review whose reviewer session is still live; card: {card}"
    );
    assert!(
        card["review_verdict"].is_null(),
        "no verdict may be recorded while the reviewer is still running; card: {card}"
    );

    // The reviewer finishes later; the re-attached poller must process it
    // without another coordinator tick.
    s.fake.lock().expect("fake lock").reviewer_terminal = true;
    let card = wait_for_card_summary(
        &restarted,
        &card_id,
        |card| {
            card["review_status"] == json!("approved") || card["review_status"] == json!("failed")
        },
        "re-attached poller processes the later terminal verdict without another tick",
        std::time::Duration::from_secs(3),
    )
    .await;
    assert_eq!(
        card["review_status"],
        json!("approved"),
        "the re-attached poller must process the reviewer's later terminal verdict; card: {card}"
    );
    assert_eq!(
        card["review_verdict"],
        json!("approve"),
        "the later terminal verdict must be recorded; card: {card}"
    );
}

#[tokio::test]
async fn restart_with_missing_reviewer_session_clears_stuck_reviewing() {
    let (s, _project_id, card_id) =
        setup_restart_review_case("Restart Missing Session", "restart-missing-session").await;
    seed_stale_reviewing(&s, &card_id, "rev_missing", 1).await;
    // The fake OpenCode knows no such session: no messages and not active.

    let restarted = restart(&s, |_| {}).await;
    tick(&restarted).await;
    let card = wait_for_card_summary(
        &restarted,
        &card_id,
        |card| {
            card["review_status"] == json!("needs_human")
                || card["review_status"] == json!("failed")
        },
        "restart clears an unrecoverable reviewing marker",
        std::time::Duration::from_secs(3),
    )
    .await;
    let error = card["review_error"].as_str().unwrap_or("");
    assert!(
        !error.trim().is_empty(),
        "review_error must explain why the review could not be recovered; card: {card}"
    );
    let lower = error.to_ascii_lowercase();
    assert!(
        lower.contains("rev_missing")
            || lower.contains("missing")
            || lower.contains("not found")
            || lower.contains("no longer")
            || lower.contains("unavailable"),
        "review_error must mention the missing reviewer session; card: {card}"
    );
    let comments = list_comments(&restarted, &card_id).await;
    let bodies = ai_review_comment_bodies(&comments);
    assert!(
        !bodies.is_empty(),
        "an AI review outcome comment must be posted, got: {comments:?}"
    );
    let combined = format!("{error}\n{}", bodies.join("\n")).to_ascii_lowercase();
    assert!(
        ["retry", "approve", "request", "human", "remedy", "re-run", "rerun", "configure"]
            .iter()
            .any(|hint| combined.contains(hint)),
        "review_error/comment must include an actionable remedy; card: {card} comments: {comments:?}"
    );
}

#[tokio::test]
async fn restart_reconcile_does_not_overwrite_human_action() {
    // The human approved while AI review was still marked reviewing, so
    // landing is in progress. The stale reviewer result must never overwrite
    // that, and the stale reviewing marker must still be reconciled away.
    let (s, _project_id, card_id) =
        setup_restart_review_case("Restart Landing Guard", "restart-landing-guard").await;
    let old = stale_review_timestamp();
    seed_card_review_state(
        &s,
        &card_id,
        ReviewStateSeed {
            review_status: "reviewing",
            review_rounds: 1,
            review_session_id: Some("rev_ses_1"),
            review_updated_at: Some(&old),
            landing_status: Some("landing"),
        },
    )
    .await;
    configure_reviewer_script(&s, ReviewerScript::LegacyTimestamplessStable);
    s.fake.lock().expect("fake lock").reviewer_active = false;

    let restarted = restart(&s, |_| {}).await;
    tick(&restarted).await;
    let card = wait_for_card_summary(
        &restarted,
        &card_id,
        |card| card["review_status"] != json!("reviewing"),
        "stale reviewing marker is reconciled while landing is in progress",
        std::time::Duration::from_secs(3),
    )
    .await;
    assert_eq!(
        card["landing_status"],
        json!("landing"),
        "a stale reviewer result must not start or finish landing over the human approval; card: {card}"
    );
    assert_eq!(
        card["list_kind"],
        json!("review"),
        "the card must stay in Review while its human-approved landing is in progress; card: {card}"
    );
    assert!(
        card["review_verdict"].is_null(),
        "the stale reviewer verdict must not be recorded over the human approval; card: {card}"
    );
    let comments = list_comments(&restarted, &card_id).await;
    assert!(
        ai_review_comment_bodies(&comments).is_empty(),
        "no AI review outcome comment may be posted for the superseded review, got: {comments:?}"
    );
}

/// OPENCO-165 cycle 3b: `fail_landing` records `landing_status='failed'` but
/// leaves the `reviewing` marker intact. Seed a non-empty owner and a future
/// lease so the marker looks healthy (review.stale == false), then prove a
/// restart reconciles it away instead of replaying a stale reviewer verdict
/// over the failed landing.
#[tokio::test]
async fn restart_reconcile_clears_stale_review_after_failed_landing() {
    let (s, _project_id, card_id) =
        setup_restart_review_case("Restart Failed Landing", "restart-failed-landing").await;
    let stale_at = stale_review_timestamp();
    seed_card_review_state(
        &s,
        &card_id,
        ReviewStateSeed {
            review_status: "reviewing",
            review_rounds: 1,
            review_session_id: Some("rev_ses_1"),
            review_updated_at: Some(&stale_at),
            landing_status: Some("failed"),
        },
    )
    .await;
    set_review_owner_and_lease(&s, &card_id, "board", "2999-01-01T00:00:00Z").await;
    // The reviewer left a terminal text verdict before the board died; that
    // verdict belongs to a generation whose landing already failed.
    configure_reviewer_script(&s, ReviewerScript::LegacyTimestamplessStable);
    s.fake.lock().expect("fake lock").reviewer_active = false;

    let restarted = restart(&s, |_| {}).await;
    let before = fetch_card(&restarted, &card_id).await;
    assert_eq!(
        before["review"]["stale"],
        json!(false),
        "this test must pin a valid-lease marker, not the stale path: {before}"
    );
    assert_eq!(before["landing_status"], json!("failed"), "card: {before}");

    tick(&restarted).await;
    let card = wait_for_card_summary(
        &restarted,
        &card_id,
        |card| {
            matches!(
                card["review_status"].as_str(),
                None | Some("failed" | "needs_human")
            )
        },
        "restart clears the stale reviewing marker after landing failed",
        std::time::Duration::from_secs(3),
    )
    .await;
    assert_eq!(card["landing_status"], json!("failed"), "card: {card}");
    assert_eq!(card["list_kind"], json!("review"), "card: {card}");
    // The review may be cleared outright or finalized as failed/needs_human,
    // but an `approved` verdict from the dead generation is never acceptable
    // (the wait predicate above excludes it). Its owner/lease must not linger.
    assert!(
        card["review"]["owner"].is_null(),
        "the orphaned review owner must be cleared: {card}"
    );
    assert!(
        card["review"]["lease_expires_at"].is_null(),
        "the orphaned review lease must be cleared: {card}"
    );
    assert_eq!(card["review"]["stale"], json!(false), "card: {card}");
    assert_eq!(
        card["quick_view"]["reviewer"]["running"],
        json!(false),
        "card: {card}"
    );
    assert_eq!(card["quick_view"]["running"], json!(false), "card: {card}");
}

/// Control: a genuine in-flight review (Review list, `reviewing`, valid owner
/// and future lease, no landing status, live reviewer session) must survive
/// reconciliation untouched, so the fix cannot blindly clear every marker.
#[tokio::test]
async fn restart_reconcile_keeps_healthy_in_flight_review_with_valid_lease() {
    let (s, _project_id, card_id) =
        setup_restart_review_case("Restart Healthy Lease", "restart-healthy-lease").await;
    let fresh = chrono::Utc::now().to_rfc3339();
    seed_card_review_state(
        &s,
        &card_id,
        ReviewStateSeed {
            review_status: "reviewing",
            review_rounds: 1,
            review_session_id: Some("rev_ses_1"),
            review_updated_at: Some(&fresh),
            landing_status: None,
        },
    )
    .await;
    set_review_owner_and_lease(&s, &card_id, "board", "2999-01-01T00:00:00Z").await;
    // The reviewer session really is live and keeps producing progress.
    configure_reviewer_script(&s, ReviewerScript::ProgressThenTerminalOnFlag);
    {
        let mut st = s.fake.lock().expect("fake lock");
        st.session_counter = 1;
    }

    let restarted = restart(&s, |_| {}).await;
    let before = fetch_card(&restarted, &card_id).await;
    assert_eq!(
        before["review"]["stale"],
        json!(false),
        "control must pin a valid-lease marker: {before}"
    );

    tick(&restarted).await;
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let card = fetch_card(&restarted, &card_id).await;
    assert_eq!(
        card["review_status"],
        json!("reviewing"),
        "a healthy in-flight review must not be cleared: {card}"
    );
    assert_eq!(card["list_kind"], json!("review"), "card: {card}");
    assert!(card["landing_status"].is_null(), "card: {card}");
    assert_eq!(card["review"]["stale"], json!(false), "card: {card}");
    assert_eq!(
        card["quick_view"]["reviewer"]["running"],
        json!(true),
        "card: {card}"
    );
    assert_eq!(card["quick_view"]["running"], json!(true), "card: {card}");
}

/// OPENCO-70-shaped reconciliation case: the reviewer session is gone and its
/// only in-flight part is an async subagent tool part whose child is idle.
/// The transcript alone must not keep the marker alive (with a valid lease and
/// a long idle window so a timeout cannot mask the gap).
#[tokio::test]
async fn restart_reconcile_finalizes_idle_reviewer_with_stuck_async_tool_part() {
    let (s, _project_id, card_id) =
        setup_restart_review_case("Restart Stuck Tool", "restart-stuck-tool").await;
    let stale_at = stale_review_timestamp();
    seed_card_review_state(
        &s,
        &card_id,
        ReviewStateSeed {
            review_status: "reviewing",
            review_rounds: 1,
            review_session_id: Some("rev_ses_1"),
            review_updated_at: Some(&stale_at),
            landing_status: None,
        },
    )
    .await;
    set_review_owner_and_lease(&s, &card_id, "board", "2999-01-01T00:00:00Z").await;
    configure_reviewer_script(&s, ReviewerScript::StuckAsyncToolPart);
    // Neither the reviewer nor its `ses_child` subagent is in the active set.
    s.fake.lock().expect("fake lock").reviewer_active = false;

    let restarted = restart(&s, |config| {
        config.review_timeout_secs = 60;
    })
    .await;
    let before = fetch_card(&restarted, &card_id).await;
    assert_eq!(
        before["review"]["stale"],
        json!(false),
        "this test must pin a valid-lease marker: {before}"
    );

    tick(&restarted).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let card = fetch_card(&restarted, &card_id).await;
    assert!(
        !matches!(card["review_status"].as_str(), Some("reviewing")),
        "an idle reviewer with only a stuck async subagent tool part must not keep the review marker alive: {card}"
    );
    assert_eq!(card["review"]["stale"], json!(false), "card: {card}");
    assert_eq!(
        card["quick_view"]["reviewer"]["running"],
        json!(false),
        "card: {card}"
    );
    assert_eq!(card["quick_view"]["running"], json!(false), "card: {card}");
}

#[tokio::test]
async fn restart_reconcile_clears_review_after_leaving_review() {
    // The card was moved out of Review while still marked reviewing: the
    // marker is cleared and no AI verdict is posted.
    let (s, _project_id, card_id) =
        setup_restart_review_case("Restart Left Review", "restart-left-review").await;
    let (status, _h, body) = patch_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "list_kind": "in_progress" }),
        &s.cookie,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "move to in_progress: {body}");
    seed_stale_reviewing(&s, &card_id, "rev_ses_1", 1).await;
    configure_reviewer_script(&s, ReviewerScript::LegacyTimestamplessStable);
    s.fake.lock().expect("fake lock").reviewer_active = false;

    let restarted = restart(&s, |_| {}).await;
    tick(&restarted).await;
    let card = wait_for_card_summary(
        &restarted,
        &card_id,
        |card| card["review_status"] != json!("reviewing"),
        "stale reviewing marker is cleared after the card left Review",
        std::time::Duration::from_secs(3),
    )
    .await;
    assert_eq!(
        card["list_kind"],
        json!("in_progress"),
        "reconciliation must not move a card that already left Review; card: {card}"
    );
    let comments = list_comments(&restarted, &card_id).await;
    assert!(
        ai_review_comment_bodies(&comments).is_empty(),
        "no AI verdict may be posted for a card that left Review, got: {comments:?}"
    );
}

#[tokio::test]
async fn human_approve_while_reviewing_clears_reviewing_marker() {
    let s = setup().await;
    let project_id = create_project(
        &s,
        "Human Approve Clears Review",
        &s.root.join("human-approve-clears"),
    )
    .await;
    let _ = put_settings(
        &s,
        &project_id,
        &json!({
            "review": { "mode": "ai", "reviewer_agent": "reviewer", "auto_approve": false }
        }),
    )
    .await;
    let card_id = create_review_card(&s, &project_id, "Human approves mid AI review").await;
    seed_stale_reviewing(&s, &card_id, "rev_ses_1", 1).await;
    configure_reviewer_script(&s, ReviewerScript::LegacyTimestamplessStable);
    s.fake.lock().expect("fake lock").reviewer_active = false;

    let (status, _h, approved) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/approve"),
        &json!({}),
        &s.cookie,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "approve: {approved}");
    let approved_summary = json!({
        "list_kind": approved["list_kind"],
        "review_status": approved["review_status"],
        "review_verdict": approved["review_verdict"],
    });
    assert_eq!(
        approved_summary["list_kind"],
        json!("done"),
        "approve in a non-git project moves the card to Done; approved card: {approved_summary}"
    );
    assert_ne!(
        approved_summary["review_status"],
        json!("reviewing"),
        "human approve must clear/finalize the stale reviewing marker; approved card: {approved_summary}"
    );

    // A late terminal reviewer result must not overwrite the human action.
    tick(&s).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let card = fetch_card(&s, &card_id).await;
    let late_summary = json!({
        "list_kind": card["list_kind"],
        "review_status": card["review_status"],
        "review_verdict": card["review_verdict"],
    });
    assert_eq!(
        late_summary["list_kind"],
        json!("done"),
        "the human-approved card stays Done; card: {late_summary}"
    );
    assert!(
        late_summary["review_verdict"].is_null(),
        "a late reviewer verdict must not be recorded after human approval; card: {late_summary}"
    );
    let comments = list_comments(&s, &card_id).await;
    assert!(
        ai_review_comment_bodies(&comments).is_empty(),
        "a late reviewer result must not post an AI review comment after human approval, got: {comments:?}"
    );
}

#[tokio::test]
async fn live_review_not_double_started_by_reconcile() {
    let s = bootstrap_with_config(temp_root(), |config| {
        config.review_timeout_secs = 5;
        config.review_poll_interval_ms = 10;
    })
    .await;
    let project_id = create_project(
        &s,
        "Live Review No Double",
        &s.root.join("live-review-no-double"),
    )
    .await;
    let _ = put_settings(
        &s,
        &project_id,
        &json!({
            "review": { "mode": "ai", "reviewer_agent": "reviewer", "auto_approve": false }
        }),
    )
    .await;
    let card_id = create_review_card(&s, &project_id, "One live review only").await;
    set_card_session(&s, &card_id, "card_ses_1", None).await;
    configure_reviewer_script(&s, ReviewerScript::StreamingPartialStalled);

    tick(&s).await;
    let _prompt = wait_for_reviewer_prompt(&s, "rev_ses_1").await;
    // Tick again while the first reviewer is still running: reconciliation
    // must not start a second reviewer for a row owned by this live process.
    tick(&s).await;
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    {
        let st = s.fake.lock().expect("fake lock");
        assert_eq!(
            st.session_counter, 1,
            "only one reviewer session may be created for one live review, got sessions: {}",
            st.session_counter
        );
        assert_eq!(
            st.prompts
                .iter()
                .filter(|(id, _)| id == "rev_ses_1")
                .count(),
            1,
            "the live reviewer session must be prompted exactly once, prompts: {:?}",
            st.prompts
                .iter()
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>()
        );
    }
    let card = fetch_card(&s, &card_id).await;
    assert_eq!(
        card["review_status"],
        json!("reviewing"),
        "the live review keeps running (not failed or duplicated); card: {card}"
    );
}

#[tokio::test]
async fn startup_reconciles_stale_review_without_manual_tick() {
    let (s, _project_id, card_id) =
        setup_restart_review_case("Startup Reconcile", "startup-reconcile").await;
    seed_stale_reviewing(&s, &card_id, "rev_ses_1", 1).await;
    configure_reviewer_script(&s, ReviewerScript::LegacyTimestamplessStable);
    s.fake.lock().expect("fake lock").reviewer_active = false;

    // Coordinator enabled: the background loop must reconcile the stale row on
    // its own. The test never calls /api/coordinator/tick.
    let restarted = restart(&s, |config| {
        config.coordinator_enabled = true;
        config.coordinator_interval_secs = 1;
    })
    .await;
    let card = wait_for_card_summary(
        &restarted,
        &card_id,
        |card| {
            card["review_status"] == json!("approved") && card["review_verdict"] == json!("approve")
        },
        "startup coordinator loop reconciles the stale review without a manual tick",
        std::time::Duration::from_secs(4),
    )
    .await;
    assert_ne!(
        card["review_status"],
        json!("reviewing"),
        "the startup reconciliation must finalize the stale review; card: {card}"
    );
    let comments = list_comments(&restarted, &card_id).await;
    assert!(
        ai_review_comment_posted(&comments),
        "startup recovery must post the AI review outcome comment, got: {comments:?}"
    );
}

// ---------------------------------------------------------------------------
// Stuck-review surfacing (OPENCO-154, cycle 2): the additive nested `review`
// object on card JSON always carries the run owner/lease/age plus a computed
// `stale` flag, so the API and UI can tell an abandoned 'reviewing' run (dead
// board process, expired lease) from a healthy one. Read-only surfacing: no
// coordinator tick is involved.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn card_json_review_surfaces_run_owner_lease_age_and_stale() {
    let s = setup().await;
    let project_id = create_project(
        &s,
        "Stuck Review Surface",
        &s.root.join("stuck-review-surface"),
    )
    .await;

    // A card a dead board process left mid-review: its owner instance is
    // gone, the lease expired an hour ago and the last heartbeat is an hour
    // old.
    let card_id = create_review_card(&s, &project_id, "Abandoned review run").await;
    let stale_at = stale_review_timestamp();
    let dead_owner = "dead-process-instance";
    let pool = sqlx::SqlitePool::connect(&s.db_url)
        .await
        .expect("db connects");
    sqlx::query(
        "UPDATE cards SET review_status = 'reviewing', review_owner = ?, \
         review_lease_expires_at = ?, review_updated_at = ? WHERE id = ?",
    )
    .bind(dead_owner)
    .bind(&stale_at)
    .bind(&stale_at)
    .bind(&card_id)
    .execute(&pool)
    .await
    .expect("seed abandoned review run");
    pool.close().await;

    let card = fetch_card(&s, &card_id).await;
    let review = &card["review"];
    assert_eq!(
        review["stale"],
        json!(true),
        "an expired-lease 'reviewing' run owned by a dead process must be surfaced as stale; card: {card}"
    );
    assert_eq!(
        review["owner"],
        json!(dead_owner),
        "the nested review object must expose the run owner; card: {card}"
    );
    assert_eq!(
        review["lease_expires_at"],
        json!(stale_at),
        "the nested review object must expose the lease expiry; card: {card}"
    );
    assert!(
        review["age_secs"]
            .as_i64()
            .map(|age| age >= 3600)
            .unwrap_or(false),
        "age_secs must count seconds since the last review heartbeat (>= 3600), got: {}; card: {card}",
        review["age_secs"]
    );

    // The fields are additive and always present: a card with no review run
    // reports a non-stale, owner-less, age-less review object.
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/cards",
        &json!({
            "project_id": project_id,
            "title": "No review run",
            "description": "Plain card.",
        }),
        &s.cookie,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create plain card: {body}");
    let plain_id = body["id"].as_str().expect("plain card id").to_owned();
    let plain = fetch_card(&s, &plain_id).await;
    let plain_review = &plain["review"];
    assert_eq!(
        plain_review["stale"],
        json!(false),
        "a card with no review run is never stale; card: {plain}"
    );
    assert_eq!(
        plain_review["owner"],
        Value::Null,
        "owner is always present and null without a review run; card: {plain}"
    );
    assert_eq!(
        plain_review["age_secs"],
        Value::Null,
        "age_secs is always present and null without a review_status; card: {plain}"
    );
    assert_eq!(
        plain_review["lease_expires_at"],
        Value::Null,
        "lease_expires_at is always present and null without a review run; card: {plain}"
    );
}
