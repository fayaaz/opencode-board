//! Host-side landing git/filesystem plumbing tests.
//!
//! Landing discovery/preview/execution must not touch project paths with
//! container-side git/fs calls; it asks the host OpenCode plugin through the
//! deterministic host-operation bridge instead (and fails closed when that
//! host bridge is unavailable).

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
use std::time::{Duration, Instant};
use tower::ServiceExt;
use uuid::Uuid;

#[path = "support/host_ops.rs"]
mod host_ops;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";

const DEFAULT_AGENTS_MD: &str = "# Test project\n\n## Landing\n\
- strategy: merge\n\
- test-command: true\n\
- conflict-policy: union for additive changes; keep both sides when safe\n";

// ---------------------------------------------------------------------------
// Source guard: landing functions use no container-side git/fs on project paths
// ---------------------------------------------------------------------------

fn is_ident_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn extract_fn_body(source: &str, name: &str) -> Option<String> {
    let needle = format!("fn {name}(");
    let fn_idx = source.find(&needle)?;
    let bytes = source.as_bytes();
    let mut i = fn_idx + needle.len();
    while i < bytes.len() && bytes[i] != b'{' {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }
    let body_start = i + 1;
    let mut depth = 0usize;
    let mut j = i;
    while j < bytes.len() {
        let b = bytes[j];
        if b == b'/' && j + 1 < bytes.len() && bytes[j + 1] == b'/' {
            j += 2;
            while j < bytes.len() && bytes[j] != b'\n' {
                j += 1;
            }
            continue;
        }
        if b == b'/' && j + 1 < bytes.len() && bytes[j + 1] == b'*' {
            j += 2;
            while j + 1 < bytes.len() && !(bytes[j] == b'*' && bytes[j + 1] == b'/') {
                j += 1;
            }
            j = (j + 2).min(bytes.len());
            continue;
        }
        if b == b'"' {
            let mut hashes = 0usize;
            let mut h = j;
            while h > 0 && bytes[h - 1] == b'#' {
                h -= 1;
                hashes += 1;
            }
            let is_raw = hashes > 0
                && h > 0
                && bytes[h - 1] == b'r'
                && (h == 1 || !is_ident_byte(bytes[h - 2]));
            if is_raw {
                j += 1;
                loop {
                    if j >= bytes.len() {
                        return None;
                    }
                    if bytes[j] == b'"' {
                        let mut close_hashes = 0usize;
                        let mut k = j + 1;
                        while k < bytes.len() && close_hashes < hashes && bytes[k] == b'#' {
                            close_hashes += 1;
                            k += 1;
                        }
                        if close_hashes == hashes {
                            j = k;
                            break;
                        }
                    }
                    j += 1;
                }
                continue;
            }
            j += 1;
            while j < bytes.len() {
                if bytes[j] == b'\\' {
                    j += 2;
                    continue;
                }
                if bytes[j] == b'"' {
                    j += 1;
                    break;
                }
                j += 1;
            }
            continue;
        }
        if b == b'\'' {
            if j + 1 < bytes.len() && bytes[j + 1] == b'\\' {
                j += 2;
                while j < bytes.len() && bytes[j] != b'\'' {
                    j += 1;
                }
                j += 1;
                continue;
            }
            if j + 2 < bytes.len() && bytes[j + 2] == b'\'' {
                j += 3;
                continue;
            }
            j += 1;
            continue;
        }
        if b == b'{' {
            depth += 1;
        } else if b == b'}' {
            depth -= 1;
            if depth == 0 {
                return Some(source[body_start..j].to_owned());
            }
        }
        j += 1;
    }
    None
}

#[test]
fn landing_source_has_no_container_side_git_or_fs_on_project_paths() {
    let source = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lib.rs"))
        .expect("src/lib.rs readable");

    let required = [
        "run_landing",
        "build_landing_preview",
        "cleanup_landing_worktree",
        "dirty_main_paths",
        "landing_commit_changed_paths",
        "prepare_dirty_main_for_fast_forward",
        "persist_inferred_local_landing",
        "needs_input_landing",
        "landing_choice_card",
        "start_landing_for_review_card",
        "ensure_ticket_branch",
    ];
    let forbidden = [
        "run_git(",
        "Command::new(",
        "std::fs",
        "Path::new",
        ".is_dir()",
        ".is_file()",
        ".exists()",
    ];

    let mut violations: Vec<String> = Vec::new();
    let mut checked = 0usize;
    for name in required {
        let body = extract_fn_body(&source, name).unwrap_or_else(|| {
            panic!(
                "required landing function `{name}` not found in src/lib.rs; the host-operation \
                 refactor must keep these function names so the guard can inspect them"
            )
        });
        checked += 1;
        for needle in forbidden {
            if body.contains(needle) {
                violations.push(format!(
                    "function `{name}` still contains container-side `{needle}`"
                ));
            }
        }
    }
    // Optional legacy helper: inspect it if still present.
    if let Some(body) = extract_fn_body(&source, "persist_local_landing") {
        checked += 1;
        for needle in forbidden {
            if body.contains(needle) {
                violations.push(format!(
                    "function `persist_local_landing` still contains container-side `{needle}`"
                ));
            }
        }
    }
    assert!(checked >= required.len());
    assert!(
        violations.is_empty(),
        "landing functions must route project-path git/fs through host operations, not \
         container-side calls; violations:\n{}",
        violations.join("\n")
    );
}

fn normalize_doc(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

#[test]
fn landing_setup_discovery_is_read_only_and_docs_are_scoped() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let source =
        std::fs::read_to_string(manifest_dir.join("src/lib.rs")).expect("src/lib.rs readable");

    // Landing setup/onboarding discovery and landing guidance file
    // reads/writes go through host-side transports (the host OpenCode V2
    // file API with the deterministic host-operation bridge as fallback),
    // never container-side std::fs/git on project paths. Guard those
    // functions against any container-side git or filesystem call.
    let discovery_functions = [
        "discover_landing",
        "explicit_landing_plan_present",
        "inference_sources",
        "discover_landing_via_host",
        "explicit_landing_plan_present_via_host",
        "inference_sources_via_host",
        "read_host_text_via_bridge_or_file_api",
        "landing_setup_discovered_json",
        "landing_setup_info_json",
        "workflow_setup_info_json",
        "workflow_setup_prompt_body",
        "landing_setup_prompt_body",
        "local_landing_display",
    ];
    let forbidden = ["run_git(", "Command::new(", "std::fs::"];
    let mut violations: Vec<String> = Vec::new();
    for name in discovery_functions {
        let body = extract_fn_body(&source, name).unwrap_or_else(|| {
            panic!(
                "required landing discovery/setup function `{name}` not found in src/lib.rs; \
                 keep these function names so the host-side guard can inspect them"
            )
        });
        for needle in forbidden {
            if body.contains(needle) {
                violations.push(format!(
                    "landing setup/discovery function `{name}` contains forbidden `{needle}`; \
                     setup discovery and guidance reads/writes must go through the host file \
                     API / host-operation bridge, never container-side git/fs"
                ));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "landing setup/onboarding discovery functions must use host-side file/git \
         transports (no container-side std::fs/run_git/Command); violations:\n{}",
        violations.join("\n")
    );

    // Docs must not keep stale absolute claims that container-side git/fs is
    // never used anywhere, and must scope setup/discovery plus host-side
    // ticket-start branch preparation and landing execution/preview.
    let stale_claims = [
        "never runs container-side",
        "never calls container-side",
        "never runs git or filesystem operations on project paths",
        "never calls std::fs/path",
    ];
    for (label, file) in [("AGENTS.md", "AGENTS.md"), ("README.md", "README.md")] {
        let raw = std::fs::read_to_string(manifest_dir.join(file))
            .unwrap_or_else(|err| panic!("{file} should be readable: {err}"));
        let doc = normalize_doc(&raw);
        for stale in stale_claims {
            assert!(
                !doc.contains(stale),
                "{label} still contains the stale absolute claim {stale:?}; scope it to \
                 landing execution/preview and ticket-start branch prep, and note that \
                 landing discovery/guidance uses the host file API and host-operation bridge"
            );
        }
        assert!(
            doc.contains("read-only")
                && (doc.contains("setup") || doc.contains("onboarding"))
                && doc.contains("discovery"),
            "{label} should explicitly scope landing setup/onboarding discovery as read-only"
        );
        assert!(
            doc.contains("file api") && doc.contains("host operation"),
            "{label} should mention the host file API and host-operation bridge used for \
             landing discovery/guidance"
        );
        let branch_prep_mentioned = doc.contains("ensure_ticket_branch")
            || doc.contains("ticket-start branch")
            || doc.contains("branch preparation")
            || doc.contains("branch checkout");
        assert!(
            branch_prep_mentioned && doc.contains("host operation"),
            "{label} should state that ticket-start branch preparation (`ensure_ticket_branch`) \
             runs through host operations"
        );
    }
}

// ---------------------------------------------------------------------------
// Host-only landing end-to-end through fake host operations
// ---------------------------------------------------------------------------

fn temp_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-landing-host-git-{}",
        Uuid::new_v4()
    ));
    std::fs::create_dir_all(&root).expect("temp root should be creatable");
    std::fs::canonicalize(&root).expect("temp root should canonicalize")
}

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-landing-host-git-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn git_ok(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Test User")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test User")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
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
    std::fs::write(dir.join(file), content)
        .unwrap_or_else(|err| panic!("should write {file} in {}: {err}", dir.display()));
    git_ok(dir, &["add", file]);
    git_ok(dir, &["commit", "-m", message]);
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

fn translate_value(value: &Value, from: &str, to: &str) -> Value {
    match value {
        Value::String(text) => Value::String(text.replace(from, to)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| translate_value(item, from, to))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| (key.clone(), translate_value(item, from, to)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Execute a host-operation block against the hidden host tree while echoing
/// the original logical arguments in the authenticated callback (so the board
/// validates scope against what it recorded).
async fn spawn_translated_host_operation(block: Value, from: String, to: String) {
    let operation = block
        .get("operation")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let original_args = block.get("args").cloned().unwrap_or_else(|| json!({}));
    let translated_args = translate_value(&original_args, &from, &to);
    let started = Instant::now();
    let result = host_ops::run_host_operation(&operation, &translated_args);
    let exit_code = if result.get("ok").and_then(Value::as_bool) == Some(false) {
        1
    } else {
        0
    };
    let duration_ms = started.elapsed().as_millis() as i64;
    let callback_url = block
        .get("callback_url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if callback_url.is_empty() {
        return;
    }
    let token = block
        .get("token")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let body = json!({
        "run_id": block.get("run_id").cloned().unwrap_or(Value::Null),
        "card_id": block.get("card_id").cloned().unwrap_or(Value::Null),
        "project_id": block.get("project_id").cloned().unwrap_or(Value::Null),
        "operation": operation,
        "args": original_args,
        "exit_code": exit_code,
        "stdout": "",
        "stderr": "",
        "duration_ms": duration_ms,
        "timed_out": false,
        "result": result,
    });
    let _ = reqwest::Client::new()
        .post(&callback_url)
        .bearer_auth(&token)
        .json(&body)
        .send()
        .await;
}

fn spawn_shell_workflow(block: Value) {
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
        let started = Instant::now();
        let (exit_code, stdout, stderr, timed_out) =
            match tokio::time::timeout(Duration::from_secs(timeout_secs), cmd.output()).await {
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
        let _ = reqwest::Client::new()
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
                "duration_ms": duration_ms,
            }))
            .send()
            .await;
    });
}

struct FakeState {
    calls: Vec<String>,
    session_counter: u32,
    project_list: Value,
    from_prefix: String,
    to_prefix: String,
    host_operations: Vec<String>,
    sessions: HashMap<String, String>,
    shell_counter: u32,
    shell_messages: Vec<(String, Value)>,
}

async fn fake_create_session(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    let mut st = state.lock().expect("fake state lock");
    st.calls.push(format!("POST /api/session {raw}"));
    st.session_counter += 1;
    let id = format!("host_ses_{}", st.session_counter);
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
    let directory = if !st.from_prefix.is_empty() {
        directory.replace(&st.from_prefix, &st.to_prefix)
    } else {
        directory
    };
    st.sessions.insert(id.clone(), directory);
    Ok(Json(
        json!({ "data": { "id": id, "projectID": "oc-host" } }),
    ))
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

async fn fake_session_active(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    state
        .lock()
        .expect("fake state lock")
        .calls
        .push("GET /api/session/active ".to_owned());
    Ok(Json(json!({ "data": {} })))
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
    let raw = body_text(&body);
    let text = serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|value| value.get("text").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default();
    if text.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "_tag": "InvalidRequestError" })),
        ));
    }
    let block = parse_workflow_block(&text);
    if let Some(block) = block {
        let kind = block
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if kind == "host-operation" {
            let operation = block
                .get("operation")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let (from, to) = {
                let mut st = state.lock().expect("fake state lock");
                st.calls.push(format!(
                    "POST /api/session/{id}/prompt host-operation {operation}"
                ));
                st.host_operations.push(operation);
                (st.from_prefix.clone(), st.to_prefix.clone())
            };
            tokio::spawn(async move {
                spawn_translated_host_operation(block, from, to).await;
            });
        } else {
            state
                .lock()
                .expect("fake state lock")
                .calls
                .push(format!("POST /api/session/{id}/prompt workflow-command"));
            spawn_shell_workflow(block);
        }
    } else {
        state
            .lock()
            .expect("fake state lock")
            .calls
            .push(format!("POST /api/session/{id}/prompt"));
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
    let mut st = state.lock().expect("fake state lock");
    st.calls.push(format!("POST /api/session/{id}/move {raw}"));
    let directory = if !st.from_prefix.is_empty() {
        directory.replace(&st.from_prefix, &st.to_prefix)
    } else {
        directory
    };
    st.sessions.insert(id, directory);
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
    let (cwd, from_prefix, to_prefix) = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!("POST /api/session/{id}/shell {raw}"));
        (
            st.sessions.get(&id).cloned().unwrap_or_default(),
            st.from_prefix.clone(),
            st.to_prefix.clone(),
        )
    };
    let (status, exit, combined) =
        if let Some((operation, args)) = host_ops::parse_host_op_command(&command) {
            {
                state
                    .lock()
                    .expect("fake state lock")
                    .host_operations
                    .push(operation.clone());
            }
            let translated = if from_prefix.is_empty() {
                args
            } else {
                translate_value(&args, &from_prefix, &to_prefix)
            };
            let result = host_ops::run_host_operation(&operation, &translated);
            (
                "exited".to_owned(),
                Some(0),
                host_ops::host_op_result_envelope(result),
            )
        } else {
            let output = tokio::process::Command::new("sh")
                .arg("-c")
                .arg(&command)
                .current_dir(&cwd)
                .kill_on_drop(true)
                .output()
                .await;
            match output {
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
            }
        };
    let mut st = state.lock().expect("fake state lock");
    st.shell_counter += 1;
    let shell_id = format!("sh_{}", st.shell_counter);
    let message_id = format!("msg_shell_{}", st.shell_counter);
    let size = combined.len();
    let message = json!({
        "id": message_id,
        "time": { "created": 1.0 },
        "type": "shell",
        "shellID": shell_id,
        "command": command,
        "status": status,
        "exit": exit,
        "output": {
            "output": combined,
            "cursor": size,
            "size": size,
            "truncated": false,
        }
    });
    st.shell_messages.push((id, message));
    Ok(StatusCode::NO_CONTENT)
}

async fn fake_session_interrupt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    state
        .lock()
        .expect("fake state lock")
        .calls
        .push(format!("POST /api/session/{id}/interrupt"));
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
        .calls
        .push(format!("DELETE /api/session/{id}"));
    Ok(StatusCode::NO_CONTENT)
}

async fn fake_session_messages(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mut st = state.lock().expect("fake state lock");
    st.calls.push(format!("GET /api/session/{id}/message"));
    let mut messages: Vec<Value> = st
        .shell_messages
        .iter()
        .filter(|(session_id, _)| params.get("type").map(String::as_str) == Some("shell") && session_id == &id)
        .map(|(_, message)| message.clone())
        .collect();
    if params.get("order").map(String::as_str) == Some("desc") {
        messages.reverse();
    }
    Ok(Json(json!({ "data": messages })))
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
    let mut st = state.lock().expect("fake state lock");
    st.calls.push("GET /api/project ".to_owned());
    Ok(Json(st.project_list.clone()))
}

async fn fake_agents(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    state
        .lock()
        .expect("fake state lock")
        .calls
        .push("GET /api/agent ".to_owned());
    Ok(Json(json!({ "data": [] })))
}

async fn fake_default_model(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    state
        .lock()
        .expect("fake state lock")
        .calls
        .push("GET /api/model/default ".to_owned());
    Ok(Json(json!({
        "id": "muse-ember-1.1-free",
        "providerID": "opencode",
        "modelID": "muse-ember-1.1-free",
        "name": "Muse Ember 1.1 Free"
    })))
}

async fn spawn_fake_opencode(
    project_list: Value,
    from_prefix: String,
    to_prefix: String,
) -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        calls: Vec::new(),
        session_counter: 0,
        project_list,
        from_prefix,
        to_prefix,
        host_operations: Vec::new(),
        sessions: HashMap::new(),
        shell_counter: 0,
        shell_messages: Vec::new(),
    }));
    let app = Router::new()
        .route(
            "/api/session",
            post(fake_create_session).get(fake_session_list),
        )
        .route("/api/session/active", get(fake_session_active))
        .route("/api/session/{id}", delete(fake_delete_session))
        .route("/api/session/{id}/agent", post(fake_session_agent))
        .route("/api/session/{id}/model", post(fake_session_model))
        .route("/api/session/{id}/prompt", post(fake_session_prompt))
        .route("/api/session/{id}/move", post(fake_session_move))
        .route("/api/session/{id}/shell", post(fake_session_shell))
        .route("/api/session/{id}/interrupt", post(fake_session_interrupt))
        .route("/api/session/{id}/message", get(fake_session_messages))
        .route("/api/info", get(fake_info))
        .route("/api/project", get(fake_project))
        .route("/api/agent", get(fake_agents))
        .route("/api/model/default", get(fake_default_model))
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

fn transient_operations() -> HashSet<&'static str> {
    [
        "landing_layout",
        "fs_stat",
        "fs_read_text",
        "fs_write_text",
        "git_is_repo",
        "git_head",
        "git_branch",
        "git_status",
        "git_checkout_branch",
        "git_merge_base",
        "git_count_commits",
        "git_diff_name_only",
        "git_merge_apply",
        "git_rebase_branch",
        "git_conflicted_files",
        "git_abort",
        "git_commit",
        "git_stash_paths",
        "git_clean_paths",
        "git_merge_ff_only",
        "git_worktree_add_detached",
        "git_worktree_remove",
    ]
    .into_iter()
    .collect()
}

#[tokio::test]
async fn landing_runs_via_fake_host_operations_without_container_project_mounts() {
    let root = temp_root();
    let host_root = root.join("host");
    let container_root = root.join("container");

    // 1. Real host git repo + detached ticket worktree, hidden from the board.
    let host_main = host_root.join("repo");
    std::fs::create_dir_all(&host_main).expect("host main dir should be creatable");
    git_ok(&host_main, &["init", "-b", "master"]);
    git_ok(&host_main, &["config", "user.email", "test@example.com"]);
    git_ok(&host_main, &["config", "user.name", "Test User"]);
    write_and_commit(&host_main, "base.txt", "original line\n", "base");
    write_and_commit(
        &host_main,
        "AGENTS.md",
        DEFAULT_AGENTS_MD,
        "add AGENTS.md landing section",
    );
    let host_worktree = host_root.join("wt").join("task-work");
    std::fs::create_dir_all(host_worktree.parent().expect("host worktree parent"))
        .expect("host worktree parent should be creatable");
    git_ok(
        &host_main,
        &[
            "worktree",
            "add",
            "--detach",
            &host_worktree.display().to_string(),
        ],
    );

    // 2. Logical (container-visible) paths the board knows about. Only the
    // empty main directory is created for project sync, then removed.
    let logical_main = container_root.join("repo");
    let logical_worktree = container_root.join("wt").join("task-work");
    std::fs::create_dir_all(&logical_main).expect("logical main dir should be creatable");

    // 3. Fake OpenCode that executes host operations against the hidden host
    // tree; every project/worktree path in args is translated, while the
    // callback echoes the original logical args.
    let (fake_url, fake) = spawn_fake_opencode(
        json!([{ "id": "oc-host", "canonical": logical_main.display().to_string() }]),
        container_root.display().to_string(),
        host_root.display().to_string(),
    )
    .await;

    // 4. Board app served on a real listener (host callbacks need HTTP
    // reachability) with the project root allowlist covering the temp root.
    let board_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("board test listener should bind");
    let board_addr = board_listener
        .local_addr()
        .expect("board test listener address");
    let db_url = temp_database_url();
    let mut config = Config::for_test(&db_url);
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    config.project_roots = vec![root.clone()];
    config.board_url = Some(format!("http://127.0.0.1:{}", board_addr.port()));
    let app = build_app(config).await.expect("build_app should succeed");
    let serve_app = app.clone();
    tokio::spawn(async move {
        let _ = axum::serve(board_listener, serve_app).await;
    });

    // 5. Admin bootstrap + sync the logical project path.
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

    let (status, _h, body) =
        post_json(app.clone(), "/api/projects/sync", &json!({}), Some(&cookie)).await;
    assert_eq!(status, StatusCode::OK, "sync should succeed, got: {body}");

    let (status, _h, projects) = get_json(app.clone(), "/api/projects", Some(&cookie)).await;
    assert_eq!(status, StatusCode::OK, "list projects: {projects}");
    let project = projects
        .as_array()
        .expect("projects should be an array")
        .iter()
        .find(|p| p["directory"].as_str() == Some(logical_main.display().to_string().as_str()))
        .unwrap_or_else(|| panic!("synced project missing from list: {projects}"))
        .clone();
    let project_id = project["id"]
        .as_str()
        .unwrap_or_else(|| panic!("project should have a string id: {project}"))
        .to_owned();
    assert_eq!(
        project["opencode_project_id"],
        json!("oc-host"),
        "synced project: {project}"
    );

    // 6. Acknowledge first-run workflow defaults without storing a landing
    // plan: discovery must still read AGENTS.md through host operations.
    let (status, _h, body) = post_json(
        app.clone(),
        &format!("/api/projects/{project_id}/landing-setup"),
        &json!({ "use_defaults": true }),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "landing-setup defaults should succeed, got: {body}"
    );

    // 7. Create the card and put it in Review.
    let (status, _h, card) = post_json(
        app.clone(),
        "/api/cards",
        &json!({
            "project_id": project_id,
            "title": "Host-only landing",
            "description": "Moves landing plumbing host-side",
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create card: {card}");
    let card_id = card["id"]
        .as_str()
        .unwrap_or_else(|| panic!("card should have a string id: {card}"))
        .to_owned();
    let id8: String = card_id.chars().take(8).collect();
    let branch = format!("board/{id8}");

    // Commit the ticket work on the host worktree branch.
    git_ok(&host_worktree, &["checkout", "-b", &branch]);
    write_and_commit(
        &host_worktree,
        "feature.txt",
        "host feature\n",
        "add feature",
    );

    {
        let pool = sqlx::SqlitePool::connect(&db_url)
            .await
            .expect("db connect");
        sqlx::query("UPDATE cards SET worktree_dir = ?, session_id = NULL WHERE id = ?")
            .bind(logical_worktree.display().to_string())
            .bind(&card_id)
            .execute(&pool)
            .await
            .expect("card worktree_dir should update");
        pool.close().await;
    }
    let (status, _h, body) = patch_json(
        app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "list_kind": "review" }),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "move card to review: {body}");

    // 8. Remove the container paths entirely: the board process cannot reach
    // the project or ticket worktree on disk anymore.
    if container_root.exists() {
        std::fs::remove_dir_all(&container_root).expect("remove logical container tree");
    }
    assert!(
        !logical_main.exists(),
        "logical main dir should be absent before preview/approve: {}",
        logical_main.display()
    );
    assert!(
        !logical_worktree.exists(),
        "logical worktree dir should be absent before preview/approve: {}",
        logical_worktree.display()
    );

    // 9. Preview resolves the AGENTS.md landing plan via host operations.
    let (status, _h, preview) = get_json(
        app.clone(),
        &format!("/api/cards/{card_id}/landing-preview"),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "landing preview: {preview}");
    assert_eq!(
        preview["available"],
        json!(true),
        "landing preview must resolve the host AGENTS.md plan even though the \
         container project mount is absent, got: {preview}"
    );
    assert_eq!(
        preview["status"],
        json!("ready"),
        "landing preview status: {preview}"
    );
    assert_eq!(
        preview["strategy"],
        json!("merge"),
        "landing preview strategy: {preview}"
    );

    // 10. Approve and wait for landing to complete through host operations.
    let (status, _h, body) = post_json(
        app.clone(),
        &format!("/api/cards/{card_id}/approve"),
        &json!({}),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "approve of a host-worktree card should start landing (202), got: {body}"
    );
    assert_eq!(body["status"], json!("landing"), "approve body: {body}");
    assert_eq!(body["card_id"], json!(card_id), "approve body: {body}");

    let deadline = Instant::now() + Duration::from_secs(15);
    let landed = loop {
        let (status, _h, card) =
            get_json(app.clone(), &format!("/api/cards/{card_id}"), Some(&cookie)).await;
        assert_eq!(status, StatusCode::OK, "get card: {card}");
        match card["landing_status"].as_str() {
            Some("landed") => break card,
            Some("failed") => {
                let comments = fetch_comments(&app, &cookie, &card_id).await;
                panic!("host-operation landing failed: card={card}\ncomments={comments}");
            }
            _ => {}
        }
        if Instant::now() >= deadline {
            let comments = fetch_comments(&app, &cookie, &card_id).await;
            panic!(
                "timed out waiting for host-operation landing to land; card={card}\ncomments={comments}"
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };

    assert_eq!(
        landed["list_kind"],
        json!("done"),
        "landed card should be Done: {landed}"
    );
    let landing_commit = landed["landing_commit"]
        .as_str()
        .unwrap_or_else(|| panic!("landed card should record landing_commit: {landed}"))
        .to_owned();
    let main_head = git_head(&host_main);
    assert_eq!(
        landing_commit, main_head,
        "landing_commit should equal the host main HEAD"
    );
    let feature_path = host_main.join("feature.txt");
    let feature = std::fs::read_to_string(&feature_path).unwrap_or_else(|err| {
        panic!(
            "host main should contain feature.txt after landing at {}: {err}",
            feature_path.display()
        )
    });
    assert!(
        feature.contains("host feature"),
        "host main feature.txt should contain the ticket content, got: {feature:?}"
    );
    let subjects = git_ok(&host_main, &["log", "--format=%s", "-n", "5"]);
    let merges = git_ok(&host_main, &["log", "--merges", "--format=%s"]);
    assert!(
        subjects.contains(&format!("merge: land ticket {id8}"))
            || merges.contains(&format!("merge: land ticket {id8}")),
        "host main log should contain merge commit \"merge: land ticket {id8}\", \
         subjects: {subjects:?} merges: {merges:?}"
    );

    // Logical container paths were never recreated by the board.
    assert!(
        !logical_main.exists(),
        "board must not recreate/create the logical main dir: {}",
        logical_main.display()
    );
    assert!(
        !logical_worktree.exists(),
        "board must not recreate/create the logical worktree dir: {}",
        logical_worktree.display()
    );

    // Isolated host landing worktree was cleaned up.
    let landing_dir = host_main
        .parent()
        .expect("host main parent")
        .join(".board-landings")
        .join(format!("repo-{id8}"));
    assert!(
        !landing_dir.exists(),
        "host landing worktree dir {} should be removed after landing",
        landing_dir.display()
    );
    let worktree_list = git_ok(&host_main, &["worktree", "list"]);
    assert!(
        !worktree_list.contains(&landing_dir.display().to_string()),
        "host landing worktree {} should not appear in `git worktree list`: {worktree_list:?}",
        landing_dir.display()
    );

    // Outcome comment names the landing and the branch.
    let comments = fetch_comments(&app, &cookie, &card_id).await;
    let bodies: Vec<String> = comments
        .as_array()
        .expect("comments should be an array")
        .iter()
        .filter_map(|comment| comment["body"].as_str().map(str::to_owned))
        .collect();
    let landed_comment = bodies
        .iter()
        .find(|body| body.contains("Landed"))
        .unwrap_or_else(|| {
            panic!("expected a landing outcome comment containing \"Landed\", got: {bodies:?}")
        });
    assert!(
        landed_comment.contains(&branch),
        "landing outcome comment should name the branch {branch:?}, got: {landed_comment}"
    );

    // Host operations were actually used for landing plumbing.
    let operations = fake
        .lock()
        .expect("fake state lock")
        .host_operations
        .clone();
    assert!(
        !operations.is_empty(),
        "landing should be carried out via host operations, but none were requested; \
         calls: {:?}",
        fake.lock().expect("fake state lock").calls
    );
    let known = transient_operations();
    assert!(
        operations.iter().any(|op| known.contains(op.as_str())),
        "expected at least one known landing host operation, got: {operations:?}"
    );
}

async fn fetch_comments(app: &Router, cookie: &str, card_id: &str) -> Value {
    let (status, _h, body) = get_json(
        app.clone(),
        &format!("/api/cards/{card_id}/comments"),
        Some(cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "list comments: {body}");
    body
}
