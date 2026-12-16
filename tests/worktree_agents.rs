//! RED-phase tests for worktree agent-file copying + no-output completion.
//!
//! Background bug: a project agent file (`.opencode/agents/agent-ember.md`)
//! is gitignored in the live project, so OpenCode's git worktree lacks it,
//! the session dies with AgentNotFound, and the board falsely marks the
//! card Review.
//!
//! Contract under test (future implementation):
//! - After successful worktree creation during dispatch, copy ALL `*.md`
//!   files from `<project.directory>/.opencode/agents/` (if the dir exists)
//!   into `<worktree>/.opencode/agents/` (mkdir).
//! - If the assigned custom agent has a project file (`agents.file_path`
//!   non-null) but its source file is missing/unreadable at dispatch,
//!   dispatch fails: card Blocked, `last_error` contains "agent".
//! - Imported/global agents (`file_path` null): no copy required.
//! - Completion reconcile: fetch transcript best-effort (existing outcome
//!   logic). If the fetch SUCCEEDS but yields zero assistant texts, move
//!   the card to Blocked (NOT review), `last_error` contains "no output",
//!   outcome comment contains "no output". If the fetch FAILS (500/network),
//!   existing behavior (Review) — subject to the git-evidence gate below.
//! - Git-evidence gate (OPENCO-68): for a card with a ticket worktree in
//!   a real git project, Review additionally requires HEAD on the ticket
//!   branch (not detached), a clean worktree, and >=1 commit ahead of
//!   the merge-base with the project base branch; any failure -> Blocked
//!   naming the gate/remedy (fetch failure does not bypass it). A
//!   corroborated still-running tool part in the transcript skips the
//!   finish entirely (stage-0 liveness): async subagent parts stay
//!   `running` forever once their child completes (OPENCO-70), so they
//!   block only while the linked child session is active, descendant
//!   sessions (session-list `parentID` chain) block while busy and count
//!   toward seen-active, and a never-seen parent finishes when known
//!   descendants are idle + output exists + real git evidence passes.
//!   `session_seen_active` resets on entering/leaving In Progress.
//!   Non-git projects keep legacy Review.
//! - `docker-compose.yml` is a mountless control plane: no host project,
//!   worktree or service.json bind mounts; only the board-data volume plus
//!   host networking (host paths are opaque handles for the host bridge).
//!
//! Fake OpenCode merges `tests/non_git.rs` (worktree fake, `.git` fixtures)
//! and `tests/outcome_comments.rs` (acceptance/completion drives, transcript
//! fake), plus the `GET /api/agent` global catalog from
//! `tests/global_agents.rs`:
//! - `GET /api/project` settable via `project_list`.
//! - `POST /api/worktree` mkdirs + returns
//!   `{"directory": "<ROOT>/wt/task-work"}`, counts calls.
//! - Session create records the location directory + activates (toggleable
//!   via `activate_on_create`); agent/model/prompt record bodies.
//! - `GET /api/session/active` is a map keyed by session id.
//! - `GET /api/session/{id}/message` -> `state.assistant_texts`
//!   (normal = [summary text], no_output = [], fail = 500).

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config, HostBridgeMode};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;
use uuid::Uuid;

#[path = "support/host_ops.rs"]
mod host_ops;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
// base64("opencode:testpw") == "b3BlbmNvZGU6dGVzdHB3"
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";
const SUMMARY: &str = "Refactored the parser; tests pass";

// ---------------------------------------------------------------------------
// Temp dirs / DB (mirroring tests/non_git.rs)
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-worktree-agents-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-worktree-agents-root-{}",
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

fn make_git_dir(dir: &Path) {
    std::fs::create_dir_all(dir.join(".git")).expect(".git dir should be creatable");
}

/// Run a real git command in `dir`, asserting success.
fn git_ok(dir: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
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

/// Initialise a real main repo (`master` + one base commit) at `dir`.
fn init_real_repo(dir: &Path) {
    std::fs::create_dir_all(dir).expect("repo dir should be creatable");
    git_ok(dir, &["init", "-b", "master"]);
    git_ok(dir, &["config", "user.email", "test@example.com"]);
    git_ok(dir, &["config", "user.name", "Test User"]);
    std::fs::write(dir.join("base.txt"), "original line\n").expect("base.txt should be writable");
    // Board-copied agent files under .opencode/ are local state, not
    // agent work (as in the live project, where they are gitignored).
    std::fs::write(dir.join(".gitignore"), ".opencode/\n").expect(".gitignore should be writable");
    git_ok(dir, &["add", "base.txt", ".gitignore"]);
    git_ok(dir, &["commit", "-m", "base"]);
}

/// Ticket branch name the board prompt instructs agents to commit on.
fn ticket_branch(card_id: &str) -> String {
    format!("board/{}", &card_id[..8.min(card_id.len())])
}

/// Switch the ticket worktree onto its ticket branch (idempotent when
/// the board already checked the branch out at dispatch).
fn checkout_ticket_branch(worktree: &Path, card_id: &str) {
    let branch = ticket_branch(card_id);
    let current = git_ok(worktree, &["rev-parse", "--abbrev-ref", "HEAD"]);
    if current == branch {
        return;
    }
    let exists = std::process::Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args([
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ])
        .status()
        .map(|status| status.success())
        .unwrap_or(false);
    if exists {
        git_ok(worktree, &["checkout", &branch]);
    } else {
        git_ok(worktree, &["checkout", "-b", &branch]);
    }
}

/// Write + commit a file in the ticket worktree (simulated agent work).
fn commit_worktree_file(worktree: &Path, name: &str, content: &str, message: &str) {
    std::fs::write(worktree.join(name), content)
        .unwrap_or_else(|err| panic!("should write {name} in {}: {err}", worktree.display()));
    git_ok(worktree, &["add", name]);
    git_ok(worktree, &["commit", "-m", message]);
}

/// Real-git project: main repo at `<root>/repo` with a real (detached)
/// worktree pre-created at the fake's worktree dir, synced as an
/// OpenCode project so dispatch records `worktree_dir`.
async fn setup_real_git_project(s: &Setup) -> (PathBuf, String) {
    let main_dir = s.root.join("repo");
    init_real_repo(&main_dir);
    let worktree = PathBuf::from(&s.worktree_dir);
    if let Some(parent) = worktree.parent() {
        std::fs::create_dir_all(parent).expect("worktree parent should be creatable");
    }
    git_ok(
        &main_dir,
        &[
            "worktree",
            "add",
            "--detach",
            &worktree.display().to_string(),
        ],
    );
    let (_dir, project_id) = setup_synced_project(s, "repo", true, "oc-repo").await;
    (main_dir, project_id)
}

// ---------------------------------------------------------------------------
// Fake OpenCode server (merged real shapes)
// ---------------------------------------------------------------------------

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

fn session_directory(st: &mut FakeState, id: &str) -> String {
    if let Some(directory) = st.session_dirs.get(id) {
        return directory.clone();
    }
    let directory = st.worktree_dir.clone();
    st.session_dirs.insert(id.to_owned(), directory.clone());
    directory
}

struct FakeState {
    calls: Vec<String>,
    agent_bodies: Vec<String>,
    model_bodies: Vec<String>,
    prompt_bodies: Vec<String>,
    /// Directories recorded from session-create request bodies, in order.
    session_directories: Vec<String>,
    /// `(session_id, directory)` pairs recorded from session move calls.
    session_directory_moves: Vec<(String, String)>,
    active: HashSet<String>,
    session_counter: u32,
    shell_counter: u32,
    session_dirs: HashMap<String, String>,
    shells: HashMap<String, FakeShellRecord>,
    shell_order: Vec<String>,
    /// Default true: newly created sessions are immediately active.
    activate_on_create: bool,
    worktree_calls: usize,
    worktree_dir: String,
    /// When set, `POST /api/worktree` records the HEAD of this git dir at call time.
    worktree_head_probe_dir: Option<PathBuf>,
    /// HEAD observed in `worktree_head_probe_dir` at the time of the (last) /api/worktree call.
    worktree_head_at_call: Option<String>,
    project_list: Value,
    /// Root reported as `location.directory` by `GET /api/agent`.
    agent_location_dir: String,
    /// Transcript assistant texts for `GET /api/session/{id}/message`:
    /// normal = [SUMMARY], no_output = [].
    assistant_texts: Vec<String>,
    /// When true, `GET /api/session/{id}/message` returns 500.
    fail_messages: bool,
    /// When true, the transcript carries a still-running tool part
    /// (stage-0 liveness: the agent is still working).
    running_tool: bool,
    /// Payload for `GET /api/session` (the session list): real shape
    /// `{"data": [{id, parentID?, ...}]}`.
    session_list: Value,
    /// When true, `GET /api/session` returns 500.
    fail_session_list: bool,
    /// When set, assistant items carry an async `task` tool part that is
    /// permanently `running` ("working in the background…") and links to
    /// this child session via `state.metadata.sessionId` (the real
    /// task.ts shape) — completion arrives as a separate message and
    /// never mutates the original part (OPENCO-70).
    task_child_session_id: Option<String>,
    /// Structured host operations dispatched through `board-host-operation`
    /// prompt blocks (recorded as `{operation, params}`), in order.
    host_operations: Vec<Value>,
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

fn invalid_request() -> (StatusCode, Json<Value>) {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "_tag": "InvalidRequestError" })),
    )
}

fn body_text(body: &Bytes) -> String {
    String::from_utf8_lossy(body).into_owned()
}

fn parse_body(raw: &str) -> Option<Value> {
    serde_json::from_str(raw).ok()
}

/// Real agent endpoint: body MUST be exactly `{"agent": "<Agent.ID>"}`.
fn is_valid_agent_body(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    obj.len() == 1
        && obj
            .get("agent")
            .and_then(Value::as_str)
            .is_some_and(|agent| !agent.is_empty())
}

/// Real model endpoint: body MUST be
/// `{"model": {"id": ..., "providerID": ..., "variant": ...?}}`.
fn is_valid_model_body(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    if obj.len() != 1 {
        return false;
    }
    let Some(model) = obj.get("model").and_then(Value::as_object) else {
        return false;
    };
    let allowed: HashSet<&str> = ["id", "providerID", "variant"].into_iter().collect();
    if !model.keys().all(|key| allowed.contains(key.as_str())) {
        return false;
    }
    let id_ok = model
        .get("id")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.is_empty());
    let provider_ok = model
        .get("providerID")
        .and_then(Value::as_str)
        .is_some_and(|provider| !provider.is_empty());
    let variant_ok = model
        .get("variant")
        .map(|variant| variant.as_str().is_some_and(|v| !v.is_empty()))
        .unwrap_or(true);
    id_ok && provider_ok && variant_ok
}

fn session_directory_from_body(raw: &str) -> String {
    let value: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
    value
        .get("location")
        .and_then(|loc| loc.get("directory"))
        .and_then(Value::as_str)
        .or_else(|| value.get("directory").and_then(Value::as_str))
        .unwrap_or_default()
        .to_owned()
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
        st.worktree_calls += 1;
        let head = st.worktree_head_probe_dir.as_ref().map(|dir| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["rev-parse", "HEAD"])
                .output()
                .expect("probe git rev-parse should run");
            assert!(
                out.status.success(),
                "probe git rev-parse should succeed, stderr: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        });
        if head.is_some() {
            st.worktree_head_at_call = head;
        }
        st.worktree_dir.clone()
    };
    // The fake "creates" the worktree dir, like real OpenCode would.
    std::fs::create_dir_all(&worktree_dir).expect("fake worktree dir should be creatable");
    // Real shape: `{"directory": "..."}`.
    Ok(Json(json!({ "directory": worktree_dir })))
}

async fn fake_create_session(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    let id = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!("POST /api/session {raw}"));
        let directory = session_directory_from_body(&raw);
        st.session_directories.push(directory.clone());
        st.session_counter += 1;
        let id = format!("ses_{}", st.session_counter);
        st.session_dirs.insert(id.clone(), directory);
        if st.activate_on_create {
            st.active.insert(id.clone());
        }
        id
    };
    // Real shape: the session is wrapped in `data`.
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
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!("POST /api/session/{id}/agent {raw}"));
        st.agent_bodies.push(raw.clone());
    }
    match parse_body(&raw) {
        Some(value) if is_valid_agent_body(&value) => Ok(Json(json!({ "data": {} }))),
        _ => Err(invalid_request()),
    }
}

async fn fake_session_model(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!("POST /api/session/{id}/model {raw}"));
        st.model_bodies.push(raw.clone());
    }
    match parse_body(&raw) {
        Some(value) if is_valid_model_body(&value) => Ok(Json(json!({ "data": {} }))),
        _ => Err(invalid_request()),
    }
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

/// Parse the `board-host-operation` fenced JSON block from a dispatch prompt.
fn parse_host_operation_block(text: &str) -> Option<Value> {
    let marker = "```board-host-operation";
    let start = text.find(marker)? + marker.len();
    let rest = &text[start..];
    let rest = rest
        .strip_prefix('\n')
        .or_else(|| rest.strip_prefix("\r\n"))
        .unwrap_or(rest);
    let end = rest.find("```")?;
    serde_json::from_str(rest[..end].trim()).ok()
}

fn host_op_param<'a>(params: &'a Value, keys: &[&str]) -> &'a str {
    keys.iter()
        .find_map(|key| params.get(*key).and_then(Value::as_str))
        .unwrap_or("")
}

/// Execute one structured host operation the way the host-side
/// `board_run_host_operation` plugin tool would, against the real host
/// filesystem/git of this test process (temp paths double as host handles).
fn execute_fake_host_operation(operation: &str, params: &Value) -> (bool, Value, Option<String>) {
    match operation {
        "git" => {
            let dir = host_op_param(params, &["dir", "cwd"]);
            let args: Vec<String> = params
                .get("args")
                .and_then(Value::as_array)
                .map(|args| {
                    args.iter()
                        .filter_map(|arg| arg.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            match std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(&args)
                .output()
            {
                Ok(output) => (
                    true,
                    json!({
                        "success": output.status.success(),
                        "output": String::from_utf8_lossy(&output.stdout).into_owned()
                            + &String::from_utf8_lossy(&output.stderr),
                    }),
                    None,
                ),
                Err(err) => (
                    false,
                    Value::Null,
                    Some(format!("failed to run git: {err}")),
                ),
            }
        }
        "project.probe" => {
            let path = host_op_param(params, &["path", "directory", "project_dir"]);
            let roots: Vec<String> = params
                .get("roots")
                .or_else(|| params.get("project_roots"))
                .and_then(Value::as_array)
                .map(|roots| {
                    roots
                        .iter()
                        .filter_map(|root| root.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let local = Path::new(path);
            let exists = local.exists();
            let is_dir = local.is_dir();
            let is_git = local.join(".git").exists();
            let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(path));
            let under_root = roots.is_empty()
                || roots.iter().any(|root| {
                    let root = std::fs::canonicalize(root).unwrap_or_else(|_| PathBuf::from(root));
                    canonical.starts_with(&root)
                });
            (
                true,
                json!({
                    "ok": exists && is_dir && under_root,
                    "path": path,
                    "exists": exists,
                    "is_dir": is_dir,
                    "is_git": is_git,
                    "canonical": canonical.display().to_string(),
                    "under_root": under_root,
                }),
                None,
            )
        }
        "agents.list" => {
            let project_dir = host_op_param(params, &["project_dir", "directory", "path"]);
            let agents_dir = Path::new(project_dir).join(".opencode").join("agents");
            let mut agents = Vec::new();
            if let Ok(entries) = std::fs::read_dir(&agents_dir) {
                let mut paths: Vec<PathBuf> = entries
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| path.extension().map(|ext| ext == "md").unwrap_or(false))
                    .collect();
                paths.sort();
                for path in paths {
                    if let Ok(content) = std::fs::read_to_string(&path) {
                        let slug = path
                            .file_stem()
                            .map(|stem| stem.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        agents.push(json!({
                            "name": slug,
                            "slug": slug,
                            "file": path.display().to_string(),
                            "content": content,
                            "size": content.len(),
                        }));
                    }
                }
            }
            (
                true,
                json!({ "ok": true, "project_dir": project_dir, "agents": agents }),
                None,
            )
        }
        "agents.copy" => {
            let from_dir = host_op_param(params, &["from_dir", "source_dir"]);
            let to_dir = host_op_param(params, &["to_dir", "dest_dir", "destination_dir"]);
            let project_dir = host_op_param(params, &["project_dir"]);
            let worktree_dir = host_op_param(params, &["worktree_dir"]);
            let assigned_source = host_op_param(params, &["assigned_source"]);
            let source = if !from_dir.is_empty() {
                PathBuf::from(from_dir)
            } else if !project_dir.is_empty() {
                Path::new(project_dir).join(".opencode").join("agents")
            } else {
                PathBuf::new()
            };
            let dest = if !to_dir.is_empty() {
                PathBuf::from(to_dir)
            } else if !worktree_dir.is_empty() {
                Path::new(worktree_dir).join(".opencode").join("agents")
            } else {
                PathBuf::new()
            };
            let mut copied: Vec<String> = Vec::new();
            if !assigned_source.is_empty() {
                let source_file = Path::new(assigned_source);
                if source_file.is_file() {
                    let _ = std::fs::create_dir_all(&dest);
                    let target = dest.join(
                        source_file
                            .file_name()
                            .unwrap_or_else(|| std::ffi::OsStr::new("agent.md")),
                    );
                    if std::fs::copy(source_file, &target).is_ok() {
                        copied.push(target.display().to_string());
                    }
                }
            } else if source.is_dir() {
                let _ = std::fs::create_dir_all(&dest);
                if let Ok(entries) = std::fs::read_dir(&source) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if path.extension().map(|ext| ext == "md").unwrap_or(false) {
                            let target = dest.join(
                                path.file_name()
                                    .unwrap_or_else(|| std::ffi::OsStr::new("agent.md")),
                            );
                            if std::fs::copy(&path, &target).is_ok() {
                                copied.push(target.display().to_string());
                            }
                        }
                    }
                }
            }
            (
                true,
                json!({ "ok": true, "copied": copied, "to_dir": dest.display().to_string() }),
                None,
            )
        }
        "fs.read_file" => {
            let path = host_op_param(params, &["path", "file"]);
            match std::fs::read_to_string(path) {
                Ok(content) => (
                    true,
                    json!({ "ok": true, "path": path, "content": content, "text": content }),
                    None,
                ),
                Err(err) => (
                    false,
                    Value::Null,
                    Some(format!("could not read {path}: {err}")),
                ),
            }
        }
        "fs.exists" | "fs.is_file" | "fs.is_dir" => {
            let path = host_op_param(params, &["path"]);
            let local = Path::new(path);
            (
                true,
                json!({
                    "ok": true,
                    "path": path,
                    "exists": local.exists(),
                    "is_file": local.is_file(),
                    "is_dir": local.is_dir(),
                }),
                None,
            )
        }
        "fs.canonicalize" => {
            let path = host_op_param(params, &["path"]);
            let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(path));
            (
                true,
                json!({
                    "ok": true,
                    "path": path,
                    "canonical": canonical.display().to_string(),
                }),
                None,
            )
        }
        "fs.list_dir" => {
            let path = host_op_param(params, &["path"]);
            match std::fs::read_dir(path) {
                Ok(entries) => {
                    let names: Vec<String> = entries
                        .flatten()
                        .map(|entry| entry.file_name().to_string_lossy().into_owned())
                        .collect();
                    (
                        true,
                        json!({ "ok": true, "path": path, "entries": names, "names": names }),
                        None,
                    )
                }
                Err(err) => (
                    false,
                    Value::Null,
                    Some(format!("could not list {path}: {err}")),
                ),
            }
        }
        "fs.create_dir_all" => {
            let path = host_op_param(params, &["path"]);
            match std::fs::create_dir_all(path) {
                Ok(()) => (true, json!({ "ok": true, "path": path }), None),
                Err(err) => (
                    false,
                    Value::Null,
                    Some(format!("could not create {path}: {err}")),
                ),
            }
        }
        "fs.write_file" => {
            let path = host_op_param(params, &["path", "file"]);
            let content = ["content", "text", "contents", "data"]
                .iter()
                .find_map(|key| params.get(*key).and_then(Value::as_str))
                .unwrap_or("");
            match std::fs::write(path, content) {
                Ok(()) => (
                    true,
                    json!({ "ok": true, "path": path, "bytes": content.len() }),
                    None,
                ),
                Err(err) => (
                    false,
                    Value::Null,
                    Some(format!("could not write {path}: {err}")),
                ),
            }
        }
        "fs.remove_path" => {
            let path = host_op_param(params, &["path", "target"]);
            let local = Path::new(path);
            let removed = if local.is_dir() {
                std::fs::remove_dir_all(path).is_ok()
            } else if local.exists() {
                std::fs::remove_file(path).is_ok()
            } else {
                true
            };
            (
                true,
                json!({ "ok": true, "path": path, "removed": removed }),
                None,
            )
        }
        other => (
            false,
            Value::Null,
            Some(format!("unsupported host operation: {other}")),
        ),
    }
}

/// Simulate the host agent executing a `board-host-operation` prompt: run the
/// operation host-side and report the structured result to the authenticated
/// callback URL from the block (the board test server is really listening).
fn spawn_fake_host_operation(block: Value) {
    tokio::spawn(async move {
        let run_id = block["run_id"].as_str().unwrap_or("").to_owned();
        let token = block["token"].as_str().unwrap_or("").to_owned();
        let callback_url = block["callback_url"].as_str().unwrap_or("").to_owned();
        let operation = block["operation"].as_str().unwrap_or("").to_owned();
        let params = block.get("params").cloned().unwrap_or(Value::Null);
        let started = std::time::Instant::now();
        let (ok, result, error) = execute_fake_host_operation(&operation, &params);
        let duration_ms = started.elapsed().as_millis() as u64;
        let client = reqwest::Client::new();
        let _ = client
            .post(&callback_url)
            .bearer_auth(&token)
            .json(&json!({
                "run_id": run_id,
                "card_id": block.get("card_id").cloned().unwrap_or(Value::Null),
                "project_id": block.get("project_id").cloned().unwrap_or(Value::Null),
                "operation": operation,
                "ok": ok,
                "result": result,
                "error": error,
                "duration_ms": duration_ms,
                "timed_out": false,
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
                .map_or(true, str::is_empty)
            {
                body_error =
                    Some("InvalidRequestError: required property `command` is missing".to_owned());
            }
        }
    }
    let session_cwd = {
        let mut st = state.lock().expect("fake state lock");
        let cwd = session_directory(&mut st, &id);
        st.calls.push(format!("POST /api/session/{id}/shell {raw}"));
        st.shell_counter += 1;
        if let Some(message) = body_error {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({ "_tag": "InvalidRequestError", "message": message })),
            ));
        }
        cwd
    };
    if let Some((operation, params)) = host_ops::parse_host_op_command(&command) {
        state
            .lock()
            .expect("fake state lock")
            .host_operations
            .push(json!({ "operation": operation, "params": params }));
    }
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

async fn fake_session_prompt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls
            .push(format!("POST /api/session/{id}/prompt {raw}"));
        st.prompt_bodies.push(raw.clone());
    }
    let parsed = parse_body(&raw);
    let text = parsed
        .as_ref()
        .and_then(|value| value.get("text").and_then(Value::as_str))
        .map(str::to_owned);
    let Some(text) = text.filter(|text| !text.is_empty()) else {
        return Err(invalid_request());
    };
    if let Some(block) = parse_workflow_block(&text) {
        if block.get("kind").and_then(Value::as_str) == Some("host-operation") {
            tokio::spawn(async move {
                host_ops::spawn_fake_host_operation(block).await;
            });
        } else {
            spawn_fake_host_workflow(block);
        }
    }
    if let Some(block) = parse_host_operation_block(&text) {
        {
            let mut st = state.lock().expect("fake state lock");
            st.host_operations.push(json!({
                "operation": block["operation"].clone(),
                "params": block.get("params").cloned().unwrap_or(Value::Null),
            }));
        }
        spawn_fake_host_operation(block);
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
    st.session_directory_moves
        .push((id.clone(), directory.clone()));
    st.session_dirs.insert(id, directory);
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
    // Real shape: `data` is an object keyed by session ID, NOT an array.
    let mut map = serde_json::Map::new();
    for id in ids {
        map.insert(id, json!({ "type": "running" }));
    }
    Ok(Json(json!({ "data": Value::Object(map) })))
}

/// Session list endpoint (`GET /api/session`): real shape is
/// `{"data": [{id, parentID?, ...}]}`; descendants hang off `parentID`.
async fn fake_session_list(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let (fail, list) = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push("GET /api/session ".to_owned());
        (st.fail_session_list, st.session_list.clone())
    };
    if fail {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "boom" })),
        ));
    }
    Ok(Json(list))
}

/// Transcript endpoint driven by `state.assistant_texts` / `fail_messages`:
/// normal = one assistant SUMMARY text, no_output = zero assistant texts
/// (still a successful fetch), fail = 500.
async fn fake_session_messages(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let (fail, texts, running_tool, task_child, shell_messages) = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!("GET /api/session/{id}/message "));
        let shells: Vec<Value> = st
            .shell_order
            .iter()
            .filter_map(|shell_id| st.shells.get(shell_id))
            .filter(|record| record.session_id == id)
            .map(shell_message_json)
            .collect();
        (
            st.fail_messages,
            st.assistant_texts.clone(),
            st.running_tool,
            st.task_child_session_id.clone(),
            shells,
        )
    };
    if fail {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "boom" })),
        ));
    }
    if params.get("type").map(String::as_str) == Some("shell") {
        let mut shell_messages = shell_messages;
        if params.get("order").map(String::as_str) == Some("desc") {
            shell_messages.reverse();
        }
        return Ok(Json(json!({ "data": shell_messages })));
    }
    if params.get("type").is_some() {
        return Ok(Json(json!({ "data": [] })));
    }
    let mut data = vec![json!({
        "role": "user",
        "content": [{ "type": "text", "text": "work on it" }]
    })];
    for text in texts {
        let mut content = vec![json!({ "type": "text", "text": text })];
        if running_tool {
            content.push(json!({
                "type": "tool",
                "tool": "task",
                "state": { "status": "running", "input": {} }
            }));
        }
        if let Some(child) = &task_child {
            // Async subagent spawn (OPENCO-70): the part stays `running`
            // forever; the child's completion is a separate message.
            content.push(json!({
                "type": "tool",
                "tool": "task",
                "name": "task",
                "callID": "call_task_child",
                "state": {
                    "status": "running",
                    "input": { "description": "background work", "subagent_type": "explore" },
                    "output": "working in the background, you will receive a background-result when it goes idle",
                    "metadata": { "sessionId": child }
                }
            }));
        }
        data.push(json!({
            "role": "assistant",
            "content": content
        }));
    }
    data.extend(shell_messages);
    if params.get("order").map(String::as_str) == Some("desc") {
        data.reverse();
    }
    Ok(Json(json!({ "data": data })))
}

async fn fake_info(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push("GET /api/info ".to_owned());
    }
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

async fn fake_default_model(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push("GET /api/model/default ".to_owned());
    }
    Ok(Json(json!({
        "id": "muse-ember-1.1-free",
        "providerID": "opencode",
        "modelID": "muse-ember-1.1-free",
        "name": "Muse Ember 1.1 Free"
    })))
}

/// Global agent catalog (mirrors tests/global_agents.rs) for the import test.
async fn fake_agent_catalog(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let location_dir = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push("GET /api/agent ".to_owned());
        st.agent_location_dir.clone()
    };
    Ok(Json(json!({
        "location": { "directory": location_dir },
        "data": [
            { "id": "build", "name": "Build", "mode": "primary",
              "description": "default" },
            { "id": "deep-reviewer", "name": "Deep Reviewer", "mode": "all",
              "description": "Thorough reviewer",
              "model": { "id": "claude-sonnet-5",
                         "providerID": "anthropic", "variant": "high" },
              "system": "Review deeply.", "color": "#3366ff" },
            { "id": "fast-explore", "name": "Fast Explore", "mode": "subagent",
              "description": "Quick lookup",
              "model": "opencode-go/deepseek-v4.1-flash" }
        ]
    })))
}

async fn spawn_fake_opencode(root: &Path, worktree_dir: &str) -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        calls: Vec::new(),
        agent_bodies: Vec::new(),
        model_bodies: Vec::new(),
        prompt_bodies: Vec::new(),
        session_directories: Vec::new(),
        session_directory_moves: Vec::new(),
        active: HashSet::new(),
        session_counter: 0,
        shell_counter: 0,
        session_dirs: HashMap::new(),
        shells: HashMap::new(),
        shell_order: Vec::new(),
        activate_on_create: true,
        worktree_calls: 0,
        worktree_dir: worktree_dir.to_owned(),
        worktree_head_probe_dir: None,
        worktree_head_at_call: None,
        project_list: json!([]),
        agent_location_dir: root.display().to_string(),
        assistant_texts: vec![SUMMARY.to_owned()],
        fail_messages: false,
        running_tool: false,
        session_list: json!({ "data": [] }),
        fail_session_list: false,
        task_child_session_id: None,
        host_operations: Vec::new(),
    }));
    let app = Router::new()
        .route("/api/worktree", post(fake_worktree))
        .route("/api/session", post(fake_create_session))
        .route("/api/session", get(fake_session_list))
        .route("/api/session/active", get(fake_session_active))
        .route("/api/session/{id}/agent", post(fake_session_agent))
        .route("/api/session/{id}/model", post(fake_session_model))
        .route("/api/session/{id}/move", post(fake_session_move))
        .route("/api/session/{id}/prompt", post(fake_session_prompt))
        .route("/api/session/{id}/shell", post(fake_session_shell))
        .route("/api/session/{id}/interrupt", post(fake_session_interrupt))
        .route("/api/session/{id}/message", get(fake_session_messages))
        .route("/api/shell/{id}", get(fake_shell_get))
        .route("/api/shell/{id}/output", get(fake_shell_output))
        .route("/api/info", get(fake_info))
        .route("/api/project", get(fake_project))
        .route("/api/model/default", get(fake_default_model))
        .route("/api/agent", get(fake_agent_catalog))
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
// App helpers (mirroring tests/non_git.rs / tests/outcome_comments.rs)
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

async fn put_json(
    app: Router,
    uri: &str,
    payload: &Value,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "PUT", uri, cookie, Some(payload)).await
}

async fn put_project_settings(s: &Setup, project_id: &str, payload: &Value) -> Value {
    let (status, _h, body) = put_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        payload,
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "PUT project settings should succeed, got: {body}"
    );
    body
}

struct Setup {
    app: Router,
    cookie: String,
    root: PathBuf,
    fake: Arc<Mutex<FakeState>>,
    worktree_dir: String,
}

/// Bootstrap only — no project is created; each test creates the synced
/// project shape it needs under `s.root`. The fake worktree dir is
/// `<ROOT>/wt/task-work`. Uses the default local host bridge.
async fn setup() -> Setup {
    setup_with_bridge(HostBridgeMode::Local).await
}

/// Like [`setup`], but the board runs with `host_bridge`: in
/// `HostBridgeMode::Opencode` every host git/filesystem access must round-trip
/// through `board-host-operation` prompts served by the fake.
async fn setup_with_bridge(host_bridge: HostBridgeMode) -> Setup {
    let root = temp_project_root();
    let worktree_dir = root.join("wt").join("task-work").display().to_string();
    let (fake_url, fake) = spawn_fake_opencode(&root, &worktree_dir).await;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("board test listener should bind");
    let board_addr = listener.local_addr().expect("board test listener address");
    let mut config = Config::for_test(&temp_database_url());
    config.host_bridge = host_bridge;
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    config.project_roots = vec![root.clone()];
    config.board_url = Some(format!("http://127.0.0.1:{}", board_addr.port()));
    let app = build_app(config).await.expect("build_app should succeed");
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
    assert_eq!(
        status,
        StatusCode::CREATED,
        "bootstrap should succeed, got: {body}"
    );
    let cookie = session_cookie_pair(&headers);

    Setup {
        app,
        cookie,
        root,
        fake,
        worktree_dir,
    }
}

// ---------------------------------------------------------------------------
// Project / board / card / agent helpers
// ---------------------------------------------------------------------------

fn project_id_of(project: &Value) -> String {
    project["id"]
        .as_str()
        .unwrap_or_else(|| panic!("project should have a string id, got: {project}"))
        .to_owned()
}

async fn list_projects_ok(s: &Setup) -> Vec<Value> {
    let (status, _h, body) = get_json(s.app.clone(), "/api/projects", Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "list projects should succeed, got: {body}"
    );
    body.as_array()
        .unwrap_or_else(|| panic!("GET /api/projects should be an array, got: {body}"))
        .clone()
}

fn find_project_by_directory(projects: &[Value], directory: &Path) -> Value {
    let want = directory.display().to_string();
    projects
        .iter()
        .find(|p| p["directory"].as_str() == Some(want.as_str()))
        .unwrap_or_else(|| panic!("projects list should contain {want}, got: {projects:?}"))
        .clone()
}

/// Set the fake's project list, sync, and return (dir, board project id)
/// for the synced project, asserting it gained the fake opencode id.
async fn setup_synced_project(
    s: &Setup,
    dir_name: &str,
    is_git: bool,
    opencode_id: &str,
) -> (PathBuf, String) {
    let dir = project_dir(&s.root, dir_name);
    if is_git {
        make_git_dir(&dir);
    }
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.project_list = json!([
            { "id": opencode_id, "canonical": dir.display().to_string() }
        ]);
    }
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/projects/sync",
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "sync should succeed, got: {body}");

    let projects = list_projects_ok(s).await;
    let entry = find_project_by_directory(&projects, &dir);
    assert_eq!(
        entry["opencode_project_id"],
        json!(opencode_id),
        "synced project should carry opencode_project_id, entry: {entry}"
    );
    (dir, project_id_of(&entry))
}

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

fn lists(board: &Value) -> &Vec<Value> {
    board["lists"]
        .as_array()
        .expect("board.lists should be an array")
}

fn list_by_kind<'a>(board: &'a Value, kind: &str) -> &'a Value {
    lists(board)
        .iter()
        .find(|list| list["kind"].as_str() == Some(kind))
        .unwrap_or_else(|| panic!("board should have a {kind} list, got: {board}"))
}

fn list_id_by_kind(board: &Value, kind: &str) -> String {
    list_by_kind(board, kind)["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{kind} list should have a string id, got: {board}"))
        .to_owned()
}

fn card_ids_in_kind(board: &Value, kind: &str) -> Vec<String> {
    let list = list_by_kind(board, kind);
    list["cards"]
        .as_array()
        .expect("list.cards should be an array")
        .iter()
        .map(|card| {
            card.as_str()
                .map(str::to_owned)
                .or_else(|| card["id"].as_str().map(str::to_owned))
                .unwrap_or_else(|| panic!("board card should have an id, got: {card}"))
        })
        .collect()
}

async fn card_kind(app: Router, cookie: &str, project_id: &str, card_id: &str) -> String {
    let board = get_board_ok(app, cookie, project_id).await;
    for list in lists(&board) {
        let kind = list["kind"]
            .as_str()
            .unwrap_or_else(|| panic!("list should have kind, got: {list}"))
            .to_owned();
        if card_ids_in_kind(&board, &kind).contains(&card_id.to_owned()) {
            return kind;
        }
    }
    panic!("card {card_id} not found on board: {board}");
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

fn id_of(value: &Value, what: &str) -> String {
    value["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{what} should have a string id, got: {value}"))
        .to_owned()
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
        &json!({
            "project_id": project_id,
            "title": title,
            "description": description,
        }),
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

/// Create a card and PATCH it into the Ready list; returns the card id.
async fn create_ready_card(
    app: Router,
    cookie: &str,
    project_id: &str,
    title: &str,
    description: &str,
) -> String {
    let card = create_card_ok(app.clone(), cookie, project_id, title, description).await;
    let card_id = id_of(&card, "card");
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

async fn pin_card_ok(app: Router, cookie: &str, card_id: &str, agent_id: &str) {
    let (status, _h, body) = patch_json(
        app,
        &format!("/api/cards/{card_id}"),
        &json!({ "pinned_agent_id": agent_id }),
        Some(cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "pinning card to agent {agent_id} should succeed, got: {body}"
    );
}

async fn create_agent_ok(app: Router, cookie: &str, project_id: &str, payload: &Value) -> Value {
    // Agents are file-defined: write .opencode/agents/<slug>.md from the
    // payload, then list agents (which syncs files into the read-model).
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
    let slug = payload["slug"]
        .as_str()
        .expect("agent payload slug")
        .to_owned();
    let mut md = String::from("---\n");
    if let Some(v) = payload.get("description").and_then(Value::as_str) {
        md.push_str(&format!("description: {v}\n"));
    }
    if let Some(v) = payload.get("mode").and_then(Value::as_str) {
        md.push_str(&format!("mode: {v}\n"));
    }
    match (
        payload.get("provider_id").and_then(Value::as_str),
        payload.get("model_id").and_then(Value::as_str),
    ) {
        (Some(provider), Some(model)) => {
            let variant = payload.get("variant").and_then(Value::as_str).unwrap_or("");
            if variant.is_empty() {
                md.push_str(&format!("model: {provider}/{model}\n"));
            } else {
                md.push_str(&format!("model: {provider}/{model}#{variant}\n"));
            }
        }
        (None, Some(model)) => md.push_str(&format!("model: {model}\n")),
        _ => {}
    }
    if payload.get("enabled") == Some(&Value::Bool(false)) {
        md.push_str("disable: true\n");
    }
    if let Some(v) = payload.get("max_concurrent").and_then(Value::as_i64) {
        md.push_str(&format!("max_concurrent: {v}\n"));
    }
    if let Some(v) = payload.get("color").and_then(Value::as_str) {
        md.push_str(&format!("color: {v}\n"));
    }
    if let Some(v) = payload.get("steps").and_then(Value::as_i64) {
        md.push_str(&format!("steps: {v}\n"));
    }
    md.push_str("---\n\n");
    if let Some(system) = payload.get("system").and_then(Value::as_str) {
        md.push_str(system);
        md.push('\n');
    }
    let agents_dir = std::path::Path::new(&directory)
        .join(".opencode")
        .join("agents");
    std::fs::create_dir_all(&agents_dir).expect("agents dir should be creatable");
    std::fs::write(agents_dir.join(format!("{slug}.md")), md)
        .expect("agent file should be writable");
    // In Opencode bridge mode the implicit GET listing never dispatches host
    // file operations; the explicit sync endpoint reconciles file-defined
    // agents before we list them.
    let (status, _h, sync_body) = post_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents/sync"),
        &json!({}),
        Some(cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "agent sync should succeed, got: {sync_body}"
    );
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
        .find(|a| a["slug"].as_str() == Some(slug.as_str()))
        .cloned()
        .unwrap_or_else(|| panic!("file-defined agent {slug} should be listed, got: {body}"))
}

fn agent_payload(slug: &str, max_concurrent: i64) -> Value {
    json!({
        "slug": slug,
        "description": format!("{slug} description"),
        "provider_id": "opencode-go",
        "model_id": "deepseek-v4.1-flash",
        "variant": "high",
        "permission_preset": "edit",
        "max_concurrent": max_concurrent,
    })
}

async fn import_ok(s: &Setup, project_id: &str, slug: &str) -> Value {
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/agents/from-opencode"),
        &json!({ "slug": slug }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "import of {slug:?} should be 201, got status {status} body: {body}"
    );
    body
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

// ---------------------------------------------------------------------------
// Comment / fake-state / drive helpers (mirroring tests/outcome_comments.rs)
// ---------------------------------------------------------------------------

async fn list_comments_ok(s: &Setup, card_id: &str) -> Vec<Value> {
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/comments"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "list comments should succeed, got status {status} body: {body}"
    );
    body.as_array()
        .unwrap_or_else(|| panic!("list comments should return an array, got: {body}"))
        .clone()
}

fn coordinator_comments(comments: &[Value]) -> Vec<&Value> {
    comments
        .iter()
        .filter(|c| c["author_name"].as_str() == Some("Coordinator"))
        .collect()
}

fn find_coordinator_comment<'a>(comments: &'a [Value], needles: &[&str]) -> Option<&'a Value> {
    coordinator_comments(comments).into_iter().find(|c| {
        let body = c["body"].as_str().unwrap_or("");
        needles.iter().all(|n| body.contains(n))
    })
}

fn worktree_calls(fake: &Arc<Mutex<FakeState>>) -> usize {
    fake.lock().expect("fake state lock").worktree_calls
}

fn set_worktree_head_probe(fake: &Arc<Mutex<FakeState>>, dir: &Path) {
    fake.lock()
        .expect("fake state lock")
        .worktree_head_probe_dir = Some(dir.to_path_buf());
}

fn worktree_head_at_call(fake: &Arc<Mutex<FakeState>>) -> Option<String> {
    fake.lock()
        .expect("fake state lock")
        .worktree_head_at_call
        .clone()
}

fn session_directories(fake: &Arc<Mutex<FakeState>>) -> Vec<String> {
    fake.lock()
        .expect("fake state lock")
        .session_directories
        .clone()
}

fn last_session_directory(fake: &Arc<Mutex<FakeState>>) -> String {
    session_directories(fake)
        .last()
        .cloned()
        .unwrap_or_else(|| panic!("expected at least one recorded session-create call"))
}

/// Transcript modes: normal = [SUMMARY], no_output = [], fail = 500.
fn set_message_mode_normal(fake: &Arc<Mutex<FakeState>>) {
    let mut st = fake.lock().expect("fake state lock");
    st.assistant_texts = vec![SUMMARY.to_owned()];
    st.fail_messages = false;
}

fn set_message_mode_no_output(fake: &Arc<Mutex<FakeState>>) {
    let mut st = fake.lock().expect("fake state lock");
    st.assistant_texts = Vec::new();
    st.fail_messages = false;
}

fn set_message_mode_fail(fake: &Arc<Mutex<FakeState>>) {
    let mut st = fake.lock().expect("fake state lock");
    st.fail_messages = true;
}

fn set_running_tool(fake: &Arc<Mutex<FakeState>>, running: bool) {
    fake.lock().expect("fake state lock").running_tool = running;
}

fn set_session_active(fake: &Arc<Mutex<FakeState>>, session_id: &str, active: bool) {
    let mut st = fake.lock().expect("fake state lock");
    if active {
        st.active.insert(session_id.to_owned());
    } else {
        st.active.remove(session_id);
    }
}

/// Link an async `task` tool part (permanently `running`) to a child
/// session id in the fake transcript.
fn set_task_child(fake: &Arc<Mutex<FakeState>>, child: Option<&str>) {
    fake.lock().expect("fake state lock").task_child_session_id = child.map(str::to_owned);
}

/// Session-list shape with `children` hanging off `parent` via `parentID`.
fn set_session_list(fake: &Arc<Mutex<FakeState>>, parent: &str, children: &[&str]) {
    let mut data = vec![json!({ "id": parent, "projectID": "oc-1" })];
    for child in children {
        data.push(json!({ "id": child, "projectID": "oc-1", "parentID": parent }));
    }
    fake.lock().expect("fake state lock").session_list = json!({ "data": data });
}

/// Manually PATCH a card into the named list kind (human drag / move).
async fn move_card_to_kind(s: &Setup, project_id: &str, card_id: &str, kind: &str) {
    let board = get_board_ok(s.app.clone(), &s.cookie, project_id).await;
    let list_id = list_id_by_kind(&board, kind);
    let (status, _h, body) = patch_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "list_id": list_id }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "manual move of card to {kind} should succeed, got: {body}"
    );
}

/// Tick 1: dispatch (card Ready-pending, session active in fake by default).
/// Returns the session id.
async fn dispatch_pending(s: &Setup, project_id: &str, card_id: &str) -> String {
    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        body["dispatched"],
        json!(1),
        "tick1 should dispatch 1: {body}"
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, project_id, card_id).await,
        "ready",
        "card should be Ready-pending after tick1 dispatch"
    );
    let card = fetch_card_ok(s.app.clone(), &s.cookie, card_id).await;
    card["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("dispatched card should have a session_id, got: {card}"))
        .to_owned()
}

/// Tick 2: session still active -> accepted into in_progress.
async fn accept_pending(s: &Setup, project_id: &str, card_id: &str) {
    let tick2 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick2["completed"], json!(0), "tick2: {tick2}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, project_id, card_id).await,
        "in_progress",
        "card should be in_progress after tick2 acceptance"
    );
}

/// Tick 3 (final): remove the session from the fake active map, then tick.
/// Returns the tick body; the resulting list depends on the transcript mode
/// set beforehand (review vs blocked), so callers assert the kind.
async fn finish_tick(s: &Setup, session_id: &str) -> Value {
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.active.remove(session_id);
    }
    tick_ok(s.app.clone(), &s.cookie).await
}

// ---------------------------------------------------------------------------
// 1. Agent file copied into the worktree on dispatch
// ---------------------------------------------------------------------------

#[tokio::test]
async fn agent_file_copied_into_worktree() {
    let s = setup().await;
    let (_repo_dir, project_id) = setup_synced_project(&s, "repo", true, "oc-repo").await;

    let agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &project_id,
        &agent_payload("fast-coder", 2),
    )
    .await;
    let slug = agent["slug"]
        .as_str()
        .unwrap_or_else(|| panic!("agent should have a slug, got: {agent}"))
        .to_owned();

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &project_id,
        "Worktree agent work",
        "Agent .md must be copied into the worktree",
    )
    .await;

    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(body["dispatched"], json!(1), "tick body: {body}");
    assert_eq!(body["failed"], json!(0), "tick body: {body}");

    let wt = PathBuf::from(&s.worktree_dir);
    // The spec's `<ROOT>/wt/task-work`.
    assert_eq!(
        wt,
        s.root.join("wt").join("task-work"),
        "worktree dir should be <ROOT>/wt/task-work"
    );
    let copied = wt
        .join(".opencode")
        .join("agents")
        .join(format!("{slug}.md"));
    let content = std::fs::read_to_string(&copied).unwrap_or_else(|err| {
        panic!(
            "agent file should be copied into the worktree at {}, got error: {err}",
            copied.display()
        )
    });
    assert!(
        content.contains("model:"),
        "copied agent file should contain \"model:\", got: {content:?} (path: {})",
        copied.display()
    );

    assert_eq!(
        last_session_directory(&s.fake),
        s.worktree_dir,
        "fake session location dir should be the worktree"
    );
}

// ---------------------------------------------------------------------------
// 1b. Remote host bridge: dispatch copies agent files via host operations
// ---------------------------------------------------------------------------

#[tokio::test]
async fn remote_host_bridge_dispatch_copies_agents_via_host_operation() {
    let s = setup_with_bridge(HostBridgeMode::Opencode).await;
    let (_repo_dir, project_id) = setup_synced_project(&s, "repo", true, "oc-repo").await;

    let agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &project_id,
        &agent_payload("fast-coder", 2),
    )
    .await;
    let slug = agent["slug"]
        .as_str()
        .unwrap_or_else(|| panic!("agent should have a slug, got: {agent}"))
        .to_owned();

    let _card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &project_id,
        "Remote worktree agent work",
        "Agent .md must be copied into the worktree via the host bridge",
    )
    .await;

    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(body["dispatched"], json!(1), "tick body: {body}");
    assert_eq!(body["failed"], json!(0), "tick body: {body}");

    let wt = PathBuf::from(&s.worktree_dir);
    let copied = wt
        .join(".opencode")
        .join("agents")
        .join(format!("{slug}.md"));
    let content = std::fs::read_to_string(&copied).unwrap_or_else(|err| {
        panic!(
            "agent file should be copied into the worktree at {}, got error: {err}",
            copied.display()
        )
    });
    assert!(
        content.contains("model:"),
        "copied agent file should contain \"model:\", got: {content:?} (path: {})",
        copied.display()
    );

    let recorded = {
        let st = s.fake.lock().expect("fake state lock");
        st.host_operations.clone()
    };
    let agent_ops: Vec<&Value> = recorded
        .iter()
        .filter(|op| {
            op["operation"].as_str().is_some_and(|operation| {
                operation.starts_with("agents.") || operation.starts_with("fs.")
            })
        })
        .collect();
    assert!(
        !agent_ops.is_empty(),
        "dispatch in Opencode mode must copy agent files through host operations \
         (agents.copy/fs.*), recorded operations: {recorded:?}"
    );
}

// ---------------------------------------------------------------------------
// 1c. Remote host bridge: an acknowledged workflow adds no host round trips
// ---------------------------------------------------------------------------

/// Regression (Backlog -> Ready lag): once first-run workflow setup has been
/// acknowledged/prompted, moving a card to Ready must not re-run onboarding
/// discovery through the host bridge. In `HostBridgeMode::Opencode` every
/// host check is a `board-host-operation` prompt + plugin callback round trip
/// (a model turn), so a plain move would otherwise stall behind several of
/// them even though the project already said "use defaults".
#[tokio::test]
async fn move_to_ready_with_acknowledged_workflow_skips_host_operations() {
    let s = setup_with_bridge(HostBridgeMode::Opencode).await;
    let (_repo_dir, project_id) = setup_synced_project(&s, "repo", true, "oc-repo").await;

    // The first-run setup was already acknowledged (what the project settings
    // UI / use_defaults records).
    put_project_settings(
        &s,
        &project_id,
        &json!({ "workflow_acknowledged": true, "workflow_prompted": true }),
    )
    .await;

    let card = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &project_id,
        "Move me to Ready",
        "An acknowledged workflow must not dispatch host operations",
    )
    .await;
    let card_id = id_of(&card, "card");
    let board = get_board_ok(s.app.clone(), &s.cookie, &project_id).await;
    let ready_id = list_id_by_kind(&board, "ready");

    let operations_before = {
        let st = s.fake.lock().expect("fake state lock");
        st.host_operations.len()
    };
    let (status, _h, body) = patch_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "list_id": ready_id }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "moving the card to Ready should succeed, got: {body}"
    );

    let dispatched_operations: Vec<Value> = {
        let st = s.fake.lock().expect("fake state lock");
        st.host_operations[operations_before..].to_vec()
    };
    assert!(
        dispatched_operations.is_empty(),
        "moving a card to Ready in an acknowledged project must not dispatch host \
         operations (each one is a model-turn round trip), got: {dispatched_operations:?}"
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await,
        "ready",
        "the card must still end up in Ready"
    );
}

// ---------------------------------------------------------------------------
// 2. Missing agent source file blocks dispatch
// ---------------------------------------------------------------------------

#[tokio::test]
async fn missing_agent_source_file_blocks() {
    let s = setup().await;
    let (repo_dir, project_id) = setup_synced_project(&s, "repo", true, "oc-repo").await;

    let agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &project_id,
        &agent_payload("fast-coder", 2),
    )
    .await;
    // The agent has a project file (file_path non-null), written by the API.
    let file_path = agent["file_path"]
        .as_str()
        .unwrap_or_else(|| panic!("created agent should carry a file_path, got: {agent}"))
        .to_owned();
    let expected_source = repo_dir
        .join(".opencode")
        .join("agents")
        .join("fast-coder.md");
    assert_eq!(
        file_path,
        expected_source.display().to_string(),
        "agent file_path should point at the project agent file, got: {agent}"
    );
    assert!(
        Path::new(&file_path).exists(),
        "precondition: agent source file should exist before deletion: {file_path}"
    );
    std::fs::remove_file(&file_path).expect("agent source file should be deletable");

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &project_id,
        "Doomed agent work",
        "Assigned agent source file is missing at dispatch",
    )
    .await;
    pin_card_ok(s.app.clone(), &s.cookie, &card_id, &id_of(&agent, "agent")).await;

    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(body["failed"], json!(1), "tick body: {body}");
    assert_eq!(body["dispatched"], json!(0), "tick body: {body}");

    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await,
        "blocked",
        "card should be Blocked when the assigned agent source file is missing"
    );

    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    let last_error = card["last_error"]
        .as_str()
        .unwrap_or_else(|| panic!("blocked card should have last_error, got: {card}"));
    assert!(
        last_error.contains("agent"),
        "last_error should contain \"agent\", got: {last_error:?} (card: {card})"
    );
}

// ---------------------------------------------------------------------------
// 3. Imported/global agent needs no copy (file_path null)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn imported_global_agent_needs_no_copy() {
    let s = setup().await;
    let (repo_dir, project_id) = setup_synced_project(&s, "repo", true, "oc-repo").await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &project_id,
        "Global reviewer work",
        "Dispatch to the global agent in a worktree",
    )
    .await;

    // Assign the OpenCode global agent by slug: this materialises only
    // the board read-model row (file_path null) - no .md is written or
    // copied into the project/worktree.
    let (status, _h, body) = patch_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "pinned_agent_slug": "deep-reviewer" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "pinning global slug should succeed, got: {body}"
    );
    assert!(
        !repo_dir
            .join(".opencode")
            .join("agents")
            .join("deep-reviewer.md")
            .exists(),
        "global agent must not be copied verbatim into the project"
    );

    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(body["dispatched"], json!(1), "tick body: {body}");
    assert_eq!(body["failed"], json!(0), "tick body: {body}");
    assert!(
        !repo_dir
            .join(".opencode")
            .join("agents")
            .join("deep-reviewer.md")
            .exists(),
        "dispatch must not copy a global agent into the project"
    );
}

// ---------------------------------------------------------------------------
// 4. Completion with no output blocks instead of review
// ---------------------------------------------------------------------------

#[tokio::test]
async fn no_output_completion_blocks_instead_of_review() {
    let s = setup().await;
    let (_repo_dir, project_id) = setup_synced_project(&s, "repo", true, "oc-repo").await;

    let _agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &project_id,
        &agent_payload("fast-coder", 2),
    )
    .await;
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &project_id,
        "Silent work",
        "Session ends without any assistant output",
    )
    .await;

    // Normal drive: tick1 dispatch, tick2 accept.
    let session_id = dispatch_pending(&s, &project_id, &card_id).await;
    accept_pending(&s, &project_id, &card_id).await;

    // Transcript fetch will succeed but yield zero assistant texts.
    set_message_mode_no_output(&s.fake);
    let _tick3 = finish_tick(&s, &session_id).await;

    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await,
        "blocked",
        "card with a successful-but-empty transcript should be Blocked, NOT review"
    );

    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    let last_error = card["last_error"]
        .as_str()
        .unwrap_or_else(|| panic!("blocked no-output card should have last_error, got: {card}"));
    assert!(
        last_error.contains("no output"),
        "last_error should contain \"no output\", got: {last_error:?} (card: {card})"
    );

    let comments = list_comments_ok(&s, &card_id).await;
    let _comment = find_coordinator_comment(&comments, &["no output"]).unwrap_or_else(|| {
        panic!("expected a Coordinator comment containing \"no output\", got: {comments:?}")
    });
}

// ---------------------------------------------------------------------------
// 5. Completion with output still goes to review (guard)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn completion_with_output_still_review() {
    let s = setup().await;
    let (_main_dir, project_id) = setup_real_git_project(&s).await;

    let _agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &project_id,
        &agent_payload("fast-coder", 2),
    )
    .await;
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &project_id,
        "Productive work",
        "Session ends with a summary in the transcript",
    )
    .await;

    let session_id = dispatch_pending(&s, &project_id, &card_id).await;
    accept_pending(&s, &project_id, &card_id).await;

    // Simulated agent work: committed on the ticket branch, clean tree.
    let worktree = PathBuf::from(&s.worktree_dir);
    checkout_ticket_branch(&worktree, &card_id);
    commit_worktree_file(&worktree, "feature.txt", "hello\n", "add feature");

    set_message_mode_normal(&s.fake);
    let tick3 = finish_tick(&s, &session_id).await;
    assert_eq!(tick3["completed"], json!(1), "tick3: {tick3}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await,
        "review",
        "card with assistant output should be in Review after completion"
    );
}

// ---------------------------------------------------------------------------
// 6. Transcript fetch failure still goes to review (guard)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn transcript_fetch_failure_still_review() {
    let s = setup().await;
    let (_main_dir, project_id) = setup_real_git_project(&s).await;

    let _agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &project_id,
        &agent_payload("fast-coder", 2),
    )
    .await;
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &project_id,
        "Unfetchable transcript work",
        "Transcript fetch will 500; card should still move to Review",
    )
    .await;

    let session_id = dispatch_pending(&s, &project_id, &card_id).await;
    accept_pending(&s, &project_id, &card_id).await;

    // Clean + ahead on the ticket branch: a transcript fetch failure
    // must not block the earned Review.
    let worktree = PathBuf::from(&s.worktree_dir);
    checkout_ticket_branch(&worktree, &card_id);
    commit_worktree_file(&worktree, "feature.txt", "hello\n", "add feature");

    set_message_mode_fail(&s.fake);
    let tick3 = finish_tick(&s, &session_id).await;
    assert_eq!(tick3["completed"], json!(1), "tick3: {tick3}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await,
        "review",
        "card should be in Review when the transcript fetch fails (existing behavior)"
    );
}

// ---------------------------------------------------------------------------
// 7. docker-compose.yml is a mountless control plane (no host project,
//    worktree or service.json bind mounts) and keeps the board-data volume
// ---------------------------------------------------------------------------

#[test]
fn compose_mounts_worktree_dir() {
    // Historical name kept so the guard is easy to find: the board container
    // no longer mounts the host worktree dir. Host project/worktree/agent
    // access goes through the host bridge (OpenCode plugin), so compose must
    // stay mountless: only the board-data SQLite volume plus host networking.
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("docker-compose.yml");
    let content = std::fs::read_to_string(&path).unwrap_or_else(|err| {
        panic!(
            "docker-compose.yml should be readable at {}: {err}",
            path.display()
        )
    });
    let lower = content.to_ascii_lowercase();

    for forbidden in [
        "projects_dir",
        "opencode_worktree_dir",
        ".local/share/opencode/worktree",
        "service.json",
        "/run/opencode/service.json",
        "opencode_password_file",
        "${projects_dir",
    ] {
        assert!(
            !lower.contains(forbidden),
            "docker-compose.yml must not contain `{forbidden}`: the board container is a \
             mountless control plane (host paths are opaque handles for the host bridge). \
             Content:\n{content}"
        );
    }

    assert!(
        content.contains("board-data:/data"),
        "docker-compose.yml must keep the board-data SQLite volume at /data:\n{content}"
    );
    assert!(
        content.contains("network_mode: host"),
        "docker-compose.yml must keep host networking to reach the loopback-bound OpenCode service:\n{content}"
    );
    assert!(
        content.contains("OPENCODE_PASSWORD"),
        "OpenCode auth must be wired via the OPENCODE_PASSWORD secret env var (not a \
         service.json bind mount):\n{content}"
    );
}

// ---------------------------------------------------------------------------
// 8. Non-git in-place dispatch unchanged (guard)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn non_git_in_place_unchanged() {
    let s = setup().await;
    // Synced project WITHOUT .git.
    let (support_dir, project_id) = setup_synced_project(&s, "support", false, "oc-sup").await;

    let _agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &project_id,
        &agent_payload("fast-coder", 2),
    )
    .await;
    let _card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &project_id,
        "Support work",
        "Runs in the project directory",
    )
    .await;

    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(body["dispatched"], json!(1), "tick body: {body}");
    assert_eq!(body["failed"], json!(0), "tick body: {body}");

    assert_eq!(
        last_session_directory(&s.fake),
        support_dir.display().to_string(),
        "session should be created in the project directory itself"
    );
    assert_eq!(
        worktree_calls(&s.fake),
        0,
        "non-git project must not attempt a worktree; session directories: {:?}",
        session_directories(&s.fake)
    );
}

// ---------------------------------------------------------------------------
// 9. Git-evidence gate: Review is earned by committed, clean worktree
//    evidence, not by idle + any assistant text (OPENCO-68).
// ---------------------------------------------------------------------------

/// Drive a real-git card to in_progress; returns (project_id, card_id,
/// session_id, worktree). The worktree starts detached at the base
/// commit, clean, with zero commits ahead.
async fn drive_real_git_to_in_progress(
    s: &Setup,
    title: &str,
) -> (String, String, String, PathBuf) {
    drive_real_git_to_in_progress_with_settings(s, title, None).await
}

async fn drive_real_git_to_in_progress_with_settings(
    s: &Setup,
    title: &str,
    settings: Option<Value>,
) -> (String, String, String, PathBuf) {
    let (_main_dir, project_id) = setup_real_git_project(s).await;
    if let Some(settings) = settings {
        let _ = put_project_settings(s, &project_id, &settings).await;
    }
    let _agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &project_id,
        &agent_payload("fast-coder", 2),
    )
    .await;
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &project_id,
        title,
        "Real git-evidence work",
    )
    .await;
    let session_id = dispatch_pending(s, &project_id, &card_id).await;
    accept_pending(s, &project_id, &card_id).await;
    let worktree = PathBuf::from(&s.worktree_dir);
    (project_id, card_id, session_id, worktree)
}

async fn assert_blocked_with(
    s: &Setup,
    project_id: &str,
    card_id: &str,
    needles: &[&str],
) -> String {
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, project_id, card_id).await,
        "blocked",
        "card should be Blocked (not Review) when a git-evidence gate fails"
    );
    let card = fetch_card_ok(s.app.clone(), &s.cookie, card_id).await;
    let last_error = card["last_error"]
        .as_str()
        .unwrap_or_else(|| panic!("blocked card should have last_error, got: {card}"))
        .to_owned();
    for needle in needles {
        assert!(
            last_error.contains(needle),
            "last_error should contain {needle:?}, got: {last_error:?} (card: {card})"
        );
    }
    let comments = list_comments_ok(s, card_id).await;
    let _comment = find_coordinator_comment(&comments, needles).unwrap_or_else(|| {
        panic!("expected a Coordinator comment containing {needles:?}, got: {comments:?}")
    });
    last_error
}

#[tokio::test]
async fn project_settings_api_defaults_persist_and_patch() {
    let s = setup().await;
    let (_main_dir, project_id) = setup_real_git_project(&s).await;

    let (status, _h, defaults) = get_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET settings should succeed: {defaults}"
    );
    assert_eq!(defaults["ticket_start"]["worktree"], json!("opencode"));
    assert_eq!(defaults["ticket_start"]["branch"], json!("none"));
    assert_eq!(defaults["ticket_start"]["prompt"], json!("none"));
    assert_eq!(defaults["ticket_start"]["auto_finalize"], json!("none"));
    assert!(defaults["landing"]["strategy"].is_null());
    assert_eq!(defaults["landing"]["configured"], json!(false));

    let updated = put_project_settings(
        &s,
        &project_id,
        &json!({
            "ticket_start": {
                "branch": "ticket",
                "branch_template": "feature/{card_id8}",
                "prompt_commit": true,
                "auto_finalize": "commit"
            },
            "landing": {
                "strategy": "squash",
                "test_commands": ["make test"],
                "conflict_policy": "union for additive changes"
            }
        }),
    )
    .await;
    assert_eq!(updated["ticket_start"]["branch"], json!("ticket"));
    assert_eq!(updated["ticket_start"]["prompt"], json!("commit"));
    assert_eq!(updated["ticket_start"]["auto_finalize"], json!("commit"));
    assert_eq!(updated["landing"]["strategy"], json!("squash"));
    assert_eq!(updated["landing"]["test_commands"], json!(["make test"]));

    let (status, _h, persisted) = get_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(persisted["ticket_start"], updated["ticket_start"]);
    assert_eq!(persisted["landing"], updated["landing"]);

    let projects = list_projects_ok(&s).await;
    let project = find_project_by_directory(&projects, &s.root.join("repo"));
    assert_eq!(
        project["settings"]["ticket_start"]["branch"],
        json!("ticket")
    );
    assert_eq!(project["settings"]["landing"]["strategy"], json!("squash"));

    let (status, _h, patched) = patch_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        &json!({"landing": {"test_commands": ["cargo test"]}}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "PATCH settings: {patched}");
    assert_eq!(patched["landing"]["strategy"], json!("squash"));
    assert_eq!(patched["landing"]["test_commands"], json!(["cargo test"]));
    assert_eq!(patched["ticket_start"]["branch"], json!("ticket"));

    let (status, _h, bad) = put_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        &json!({"landing": {"strategy": "bogus"}}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "invalid strategy: {bad}");
}

#[tokio::test]
async fn project_settings_pre_worktree_command_round_trips_and_validates() {
    let s = setup().await;
    let (_main_dir, project_id) = setup_real_git_project(&s).await;

    let (status, _h, defaults) = get_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET settings should succeed: {defaults}"
    );
    assert_eq!(
        defaults["ticket_start"]["pre_worktree_command"],
        json!(null),
        "default ticket_start.pre_worktree_command must be null: {defaults}"
    );
    assert_eq!(
        defaults["settings"]["ticket_start"]["pre_worktree_command"],
        json!(null),
        "nested settings.ticket_start.pre_worktree_command must be null: {defaults}"
    );

    let updated = put_project_settings(
        &s,
        &project_id,
        &json!({
            "ticket_start": {
                "pre_worktree_command": "  echo prep\nnpm ci  "
            }
        }),
    )
    .await;
    assert_eq!(
        updated["ticket_start"]["pre_worktree_command"],
        json!("echo prep\nnpm ci"),
        "PUT should store trimmed multiline pre_worktree_command: {updated}"
    );
    assert_eq!(
        updated["ticket_start"]["branch"],
        json!("none"),
        "other ticket_start fields preserved: {updated}"
    );

    let (status, _h, persisted) = get_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET persisted settings: {persisted}"
    );
    assert_eq!(
        persisted["ticket_start"]["pre_worktree_command"],
        json!("echo prep\nnpm ci"),
        "GET should persist pre_worktree_command: {persisted}"
    );
    assert_eq!(
        persisted["settings"]["ticket_start"]["pre_worktree_command"],
        json!("echo prep\nnpm ci"),
        "nested settings shape should persist pre_worktree_command: {persisted}"
    );

    let projects = list_projects_ok(&s).await;
    let project = find_project_by_directory(&projects, &_main_dir);
    assert_eq!(
        project["settings"]["ticket_start"]["pre_worktree_command"],
        json!("echo prep\nnpm ci"),
        "GET /api/projects should carry ticket_start.pre_worktree_command: {project}"
    );

    let (status, _h, patched) = patch_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        &json!({"ticket_start": {"branch": "ticket"}}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "PATCH should succeed: {patched}");
    assert_eq!(
        patched["ticket_start"]["pre_worktree_command"],
        json!("echo prep\nnpm ci"),
        "partial patch must preserve pre_worktree_command: {patched}"
    );
    assert_eq!(patched["ticket_start"]["branch"], json!("ticket"));

    let (status, _h, cleared) = patch_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        &json!({"ticket_start": {"pre_worktree_command": "   "}}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "whitespace clear should succeed: {cleared}"
    );
    assert_eq!(
        cleared["ticket_start"]["pre_worktree_command"],
        json!(null),
        "whitespace-only should clear: {cleared}"
    );

    let (status, _h, reset_only) = patch_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        &json!({"reset": ["ticket_start"]}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "reset-only should succeed: {reset_only}"
    );
    assert_eq!(
        reset_only["ticket_start"]["pre_worktree_command"],
        json!(null),
        "reset [ticket_start] must clear pre_worktree_command: {reset_only}"
    );

    // Also cover ticket_start: null reset shape.
    let _ = put_project_settings(
        &s,
        &project_id,
        &json!({"ticket_start": {"pre_worktree_command": "echo to-null"}}),
    )
    .await;
    let (status, _h, nulled) = patch_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        &json!({"ticket_start": null}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "ticket_start null reset should succeed: {nulled}"
    );
    assert_eq!(
        nulled["ticket_start"]["pre_worktree_command"],
        json!(null),
        "ticket_start null must clear pre_worktree_command: {nulled}"
    );

    let (status, _h, bad) = put_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        &json!({"ticket_start": {"pre_worktree_command": 42}}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "non-string pre_worktree_command must be rejected: {bad}"
    );
    let msg = bad.to_string().to_lowercase();
    assert!(
        msg.contains("pre_worktree_command"),
        "400 body should mention pre_worktree_command: {bad}"
    );
}

#[tokio::test]
async fn configured_ticket_start_checks_out_branch_and_prompt_instructs_commit() {
    let s = setup().await;
    let (project_id, card_id, _session_id, worktree) = drive_real_git_to_in_progress_with_settings(
        &s,
        "Configured dispatch work",
        Some(json!({
            "ticket_start": {
                "worktree": "opencode",
                "branch": "ticket",
                "branch_template": "feature/{card_id8}",
                "prompt": "commit",
                "auto_finalize": "commit"
            }
        })),
    )
    .await;

    let branch = format!("feature/{}", &card_id[..8]);
    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert_eq!(
        card["branch"],
        json!(branch),
        "configured dispatch should record the configured branch on the card, got: {card}"
    );
    assert_eq!(
        git_ok(&worktree, &["rev-parse", "--abbrev-ref", "HEAD"]),
        branch,
        "dispatch should check out the configured ticket branch in the worktree"
    );
    let prompts = s
        .fake
        .lock()
        .expect("fake state lock")
        .prompt_bodies
        .join("\n");
    assert!(
        prompts.contains(&branch) && prompts.contains("already on"),
        "configured dispatch prompt should tell the agent the worktree is already on {branch}: {prompts}"
    );
    assert!(
        prompts.contains("commit"),
        "configured dispatch prompt should instruct committing work: {prompts}"
    );
    assert!(
        !prompts.contains(&format!("board/{}", &card_id[..8])),
        "custom branch template should not hardcode the board/<id8> branch: {prompts}"
    );
    let _ = project_id;
}

#[tokio::test]
async fn configured_worktree_none_runs_in_project_directory_without_worktree() {
    let s = setup().await;
    let (_main_dir, project_id) = setup_real_git_project(&s).await;
    let _ = put_project_settings(
        &s,
        &project_id,
        &json!({"ticket_start": {"worktree": "none", "branch": "none"}}),
    )
    .await;
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &project_id,
        "No worktree configured",
        "Run in project directory",
    )
    .await;

    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(body["dispatched"], json!(1), "tick body: {body}");
    assert_eq!(body["failed"], json!(0), "tick body: {body}");
    assert_eq!(
        worktree_calls(&s.fake),
        0,
        "worktree=none must not call POST /api/worktree"
    );
    let expected_dir = std::fs::canonicalize(s.root.join("repo"))
        .unwrap_or_else(|_| s.root.join("repo"))
        .display()
        .to_string();
    assert_eq!(
        last_session_directory(&s.fake),
        expected_dir,
        "session should run in the project directory"
    );
    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert!(
        card["worktree_dir"].is_null(),
        "card should have no worktree: {card}"
    );
}

#[tokio::test]
async fn default_permissive_dirty_detached_zero_commit_reaches_review_without_git_side_effects() {
    let s = setup().await;
    let (project_id, card_id, session_id, worktree) =
        drive_real_git_to_in_progress(&s, "Permissive worktree work").await;

    assert_eq!(
        git_ok(&worktree, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "HEAD",
        "default project dispatch must not create or check out a ticket branch"
    );
    std::fs::write(worktree.join("dirty.txt"), "uncommitted\n")
        .expect("dirty.txt should be writable");

    set_message_mode_normal(&s.fake);
    let tick3 = finish_tick(&s, &session_id).await;
    assert_eq!(tick3["completed"], json!(1), "tick3: {tick3}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await,
        "review",
        "default project must not block Review on dirty/detached/no-commit worktree"
    );
    assert_eq!(
        git_ok(&worktree, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "HEAD",
        "default project reconcile must not mutate git state"
    );
    let porcelain = git_ok(&worktree, &["status", "--porcelain"]);
    assert!(
        porcelain.contains("dirty.txt"),
        "default project must leave uncommitted work untouched, got: {porcelain:?}"
    );
    let comments = list_comments_ok(&s, &card_id).await;
    let joined = coordinator_comments(&comments)
        .iter()
        .filter_map(|c| c["body"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !joined.to_ascii_lowercase().contains("auto-commit"),
        "default project must not post auto-commit comments, got: {joined}"
    );
}

#[tokio::test]
async fn configured_none_settings_are_permissive() {
    let s = setup().await;
    let (project_id, card_id, session_id, worktree) = drive_real_git_to_in_progress_with_settings(
        &s,
        "Explicit permissive worktree work",
        Some(json!({
            "ticket_start": {
                "worktree": "opencode",
                "branch": "none",
                "prompt": "none",
                "auto_finalize": "none"
            }
        })),
    )
    .await;

    assert_eq!(
        git_ok(&worktree, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "HEAD",
        "permissive settings must not check out a ticket branch"
    );
    commit_worktree_file(&worktree, "feature.txt", "hello\n", "detached work");
    std::fs::write(worktree.join("dirty.txt"), "uncommitted\n")
        .expect("dirty.txt should be writable");

    set_message_mode_normal(&s.fake);
    let tick3 = finish_tick(&s, &session_id).await;
    assert_eq!(tick3["completed"], json!(1), "tick3: {tick3}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await,
        "review",
        "permissive settings must keep output-based Review"
    );
}

#[tokio::test]
async fn zero_commits_reaches_review_without_git_evidence_gate() {
    let s = setup().await;
    let (project_id, card_id, session_id, worktree) =
        drive_real_git_to_in_progress_with_settings(
            &s,
            "No commits work",
            Some(json!({
                "ticket_start": {"branch": "ticket", "branch_template": "board/{card_id8}", "auto_finalize": "none"}
            })),
        )
        .await;

    checkout_ticket_branch(&worktree, &card_id);
    set_message_mode_normal(&s.fake);
    let tick3 = finish_tick(&s, &session_id).await;
    assert_eq!(tick3["completed"], json!(1), "tick3: {tick3}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await,
        "review",
        "reconcile must no longer block Review on zero commits"
    );
}

#[tokio::test]
async fn configured_dirty_worktree_auto_committed_and_reaches_review() {
    let s = setup().await;
    let (project_id, card_id, session_id, worktree) = drive_real_git_to_in_progress_with_settings(
        &s,
        "Dirty worktree work",
        Some(json!({
            "ticket_start": {
                "branch": "ticket",
                "branch_template": "board/{card_id8}",
                "prompt": "commit",
                "auto_finalize": "commit"
            }
        })),
    )
    .await;

    std::fs::write(worktree.join("dirty.txt"), "uncommitted\n")
        .expect("dirty.txt should be writable");

    set_message_mode_normal(&s.fake);
    let tick3 = finish_tick(&s, &session_id).await;
    assert_eq!(tick3["completed"], json!(1), "tick3: {tick3}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await,
        "review",
        "configured dirty worktree should be auto-committed and reach Review"
    );
    let branch = ticket_branch(&card_id);
    assert_eq!(
        git_ok(&worktree, &["rev-parse", "--abbrev-ref", "HEAD"]),
        branch
    );
    assert_eq!(
        git_ok(&worktree, &["status", "--porcelain"]),
        "",
        "auto-finalized worktree should be clean"
    );
    let ahead: i64 = git_ok(&worktree, &["rev-list", "--count", "HEAD", "^master"])
        .parse()
        .unwrap_or(0);
    assert!(
        ahead >= 1,
        "auto-commit should be ahead of base, got {ahead}"
    );
    let comments = list_comments_ok(&s, &card_id).await;
    let _c = find_coordinator_comment(
        &comments,
        &["auto-commit", "dirty.txt", &session_id],
    )
    .unwrap_or_else(|| {
        panic!(
            "expected a Coordinator comment recording the auto-commit, file and session id, got: {comments:?}"
        )
    });
}

#[tokio::test]
async fn configured_detached_worktree_reattached_to_ticket_branch_and_reaches_review() {
    let s = setup().await;
    let (project_id, card_id, session_id, worktree) = drive_real_git_to_in_progress_with_settings(
        &s,
        "Detached head work",
        Some(json!({
            "ticket_start": {
                "branch": "ticket",
                "branch_template": "board/{card_id8}",
                "prompt": "commit",
                "auto_finalize": "commit"
            }
        })),
    )
    .await;

    git_ok(&worktree, &["checkout", "--detach", "HEAD"]);
    commit_worktree_file(&worktree, "feature.txt", "hello\n", "add feature");

    set_message_mode_normal(&s.fake);
    let tick3 = finish_tick(&s, &session_id).await;
    assert_eq!(tick3["completed"], json!(1), "tick3: {tick3}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await,
        "review",
        "configured detached worktree should be reattached and reach Review"
    );
    let branch = ticket_branch(&card_id);
    assert_eq!(
        git_ok(&worktree, &["rev-parse", "--abbrev-ref", "HEAD"]),
        branch,
        "detached HEAD should be reattached to {branch}"
    );
    assert_eq!(git_ok(&worktree, &["status", "--porcelain"]), "");
    let ahead: i64 = git_ok(&worktree, &["rev-list", "--count", "HEAD", "^master"])
        .parse()
        .unwrap_or(0);
    assert!(
        ahead >= 1,
        "detached commit should be preserved on {branch}, ahead={ahead}"
    );
    let comments = list_comments_ok(&s, &card_id).await;
    let _c = find_coordinator_comment(&comments, &[&branch, &session_id])
        .unwrap_or_else(|| {
            panic!(
                "expected a Coordinator comment recording the branch attach and session id, got: {comments:?}"
            )
        });
}

#[tokio::test]
async fn transcript_fetch_failure_with_zero_commits_reaches_review() {
    let s = setup().await;
    let (project_id, card_id, session_id, worktree) = drive_real_git_to_in_progress_with_settings(
        &s,
        "Unfetchable zero-commit work",
        Some(json!({"ticket_start": {"branch": "ticket", "auto_finalize": "none"}})),
    )
    .await;

    checkout_ticket_branch(&worktree, &card_id);
    set_message_mode_fail(&s.fake);
    let tick3 = finish_tick(&s, &session_id).await;
    assert_eq!(tick3["completed"], json!(1), "tick3: {tick3}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await,
        "review",
        "failed transcript fetch must still reach Review (no git gate)"
    );
}

#[tokio::test]
async fn non_git_project_keeps_legacy_output_review() {
    let s = setup().await;
    let (_support_dir, project_id) = setup_synced_project(&s, "support", false, "oc-sup").await;

    let _agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &project_id,
        &agent_payload("fast-coder", 2),
    )
    .await;
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &project_id,
        "Non-git support work",
        "Runs in the project directory with no worktree",
    )
    .await;

    let session_id = dispatch_pending(&s, &project_id, &card_id).await;
    accept_pending(&s, &project_id, &card_id).await;

    set_message_mode_normal(&s.fake);
    let tick3 = finish_tick(&s, &session_id).await;
    assert_eq!(tick3["completed"], json!(1), "tick3: {tick3}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await,
        "review",
        "non-git project with no worktree keeps the legacy output-based Review"
    );
}

#[tokio::test]
async fn running_tool_in_transcript_skips_finish_until_idle() {
    let s = setup().await;
    let (project_id, card_id, session_id, worktree) =
        drive_real_git_to_in_progress(&s, "Still-working work").await;

    // Earned evidence (on branch, committed, clean) — but the
    // transcript shows a tool/subagent call still running (stage-0
    // liveness): the finish transition must be skipped entirely.
    checkout_ticket_branch(&worktree, &card_id);
    commit_worktree_file(&worktree, "feature.txt", "hello\n", "add feature");

    set_message_mode_normal(&s.fake);
    set_running_tool(&s.fake, true);
    set_session_active(&s.fake, &session_id, false);
    let tick3 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick3["completed"], json!(0), "tick3: {tick3}");
    assert_eq!(tick3["failed"], json!(0), "tick3: {tick3}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await,
        "in_progress",
        "card with a running tool in its transcript must stay in_progress"
    );

    // Once the tool finishes, the same evidence earns Review.
    set_running_tool(&s.fake, false);
    let tick4 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick4["completed"], json!(1), "tick4: {tick4}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await,
        "review",
        "card should move to Review once no tool is running and git evidence passes"
    );
}

#[tokio::test]
async fn manual_move_back_to_in_progress_stays_until_seen_active() {
    let s = setup().await;
    let (_repo_dir, project_id) = setup_synced_project(&s, "repo", true, "oc-repo").await;

    let _agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &project_id,
        &agent_payload("fast-coder", 2),
    )
    .await;
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &project_id,
        "Flip-flop work",
        "Manually moved back to in_progress with an idle prior session",
    )
    .await;

    let session_id = dispatch_pending(&s, &project_id, &card_id).await;
    accept_pending(&s, &project_id, &card_id).await;
    set_message_mode_normal(&s.fake);
    let _tick3 = finish_tick(&s, &session_id).await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await,
        "review",
        "precondition: card should be in Review after completion"
    );

    // Human moves it back to in_progress while its prior session is
    // idle: entry must reset seen-active, so ticks while idle must
    // NOT flip it straight back to Review.
    move_card_to_kind(&s, &project_id, &card_id, "in_progress").await;
    for _ in 0..2 {
        let tick = tick_ok(s.app.clone(), &s.cookie).await;
        assert_eq!(tick["completed"], json!(0), "idle re-entry tick: {tick}");
        assert_eq!(
            card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await,
            "in_progress",
            "manually re-entered card must stay in_progress until its session is seen active again"
        );
    }

    // Seen active again in this residency, then idle: finish applies.
    set_session_active(&s.fake, &session_id, true);
    let _tick_active = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await,
        "in_progress",
        "card should stay in_progress while its session is active"
    );
    set_session_active(&s.fake, &session_id, false);
    let tick_done = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick_done["completed"], json!(1), "tick_done: {tick_done}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await,
        "review",
        "card should finish to Review after being seen active again in this residency"
    );
}

// ---------------------------------------------------------------------------
// 10. Stale async subagent parts must not wedge the finish loop
//     (OPENCO-70): a `task` tool part stays `running` forever after its
//     child session completes. Running signals are corroborated against
//     live session state (the active set + the session list's parent
//     chain): an idle/gone child makes the part stale, a busy child
//     keeps the card In Progress, and descendant activity counts toward
//     residency seen-active.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stale_running_subagent_part_with_idle_descendant_finishes_to_review() {
    let s = setup().await;
    let (project_id, card_id, session_id, worktree) =
        drive_real_git_to_in_progress(&s, "Stale subagent part work").await;

    // Earned evidence: on the ticket branch, committed, clean.
    checkout_ticket_branch(&worktree, &card_id);
    commit_worktree_file(&worktree, "feature.txt", "hello\n", "add feature");

    // Parent idle; its transcript carries the permanently-running async
    // task part linked to a child that is idle in the session list.
    set_message_mode_normal(&s.fake);
    set_task_child(&s.fake, Some("ses_child_idle"));
    set_session_list(&s.fake, &session_id, &["ses_child_idle"]);
    set_session_active(&s.fake, &session_id, false);

    let tick = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick["completed"], json!(1), "tick: {tick}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await,
        "review",
        "stale running subagent part with an idle descendant must not block Review"
    );
}

#[tokio::test]
async fn descendant_busy_in_session_list_stays_then_finishes_when_idle() {
    let s = setup().await;
    let (project_id, card_id, session_id, worktree) =
        drive_real_git_to_in_progress(&s, "Busy descendant work").await;

    checkout_ticket_branch(&worktree, &card_id);
    commit_worktree_file(&worktree, "feature.txt", "hello\n", "add feature");

    // Parent idle and transcript clean, but a descendant session is
    // still busy upstream (session list parent chain + active set).
    set_message_mode_normal(&s.fake);
    set_session_list(&s.fake, &session_id, &["ses_child_busy"]);
    set_session_active(&s.fake, &session_id, false);
    set_session_active(&s.fake, "ses_child_busy", true);

    let tick = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick["completed"], json!(0), "tick: {tick}");
    assert_eq!(tick["failed"], json!(0), "tick: {tick}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await,
        "in_progress",
        "card with a busy descendant session must stay in_progress"
    );

    // Once the descendant goes idle, the same evidence earns Review.
    set_session_active(&s.fake, "ses_child_busy", false);
    let tick2 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick2["completed"], json!(1), "tick2: {tick2}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await,
        "review",
        "card should move to Review once every descendant is idle"
    );
}

#[tokio::test]
async fn parent_never_seen_active_descendants_completed_finishes() {
    let s = setup().await;
    let (project_id, card_id, session_id, worktree) =
        drive_real_git_to_in_progress(&s, "Missed final turn work").await;

    checkout_ticket_branch(&worktree, &card_id);
    commit_worktree_file(&worktree, "feature.txt", "hello\n", "add feature");

    // First residency finishes normally to Review.
    set_message_mode_normal(&s.fake);
    let _tick = finish_tick(&s, &session_id).await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await,
        "review",
        "precondition: card should be in Review after first completion"
    );

    // Manual move back into In Progress starts a new residency whose
    // parent session is never seen active (a short final parent turn
    // between ticks is missed; only its descendants ran). The
    // descendants have since completed (idle in the session list),
    // the stale async task part still reads `running`, and the
    // worktree holds clean/ahead evidence — the backstop must finish
    // the card instead of wedging it in_progress forever. (Contrast
    // `manual_move_back_to_in_progress_stays_until_seen_active`: no
    // known descendants and no real git evidence there.)
    move_card_to_kind(&s, &project_id, &card_id, "in_progress").await;
    set_task_child(&s.fake, Some("ses_child_done"));
    set_session_list(&s.fake, &session_id, &["ses_child_done"]);
    set_session_active(&s.fake, &session_id, false);

    let tick = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick["completed"], json!(1), "tick: {tick}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await,
        "review",
        "clean/ahead card with all sessions idle must finish even when the parent was never seen active this residency"
    );
}

#[tokio::test]
async fn descendant_activity_counts_toward_seen_active() {
    let s = setup().await;
    let (project_id, card_id, session_id, worktree) =
        drive_real_git_to_in_progress(&s, "Descendant-seen residency work").await;

    checkout_ticket_branch(&worktree, &card_id);
    commit_worktree_file(&worktree, "feature.txt", "hello\n", "add feature");

    set_message_mode_normal(&s.fake);
    let _tick = finish_tick(&s, &session_id).await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await,
        "review",
        "precondition: card should be in Review after first completion"
    );

    // New residency: the parent session is never seen active (its short
    // final turn falls between ticks), but a descendant session is
    // observed busy — that activity alone must prime the finish
    // transition, and the card finishes when the descendant goes idle.
    move_card_to_kind(&s, &project_id, &card_id, "in_progress").await;
    set_session_list(&s.fake, &session_id, &["ses_child_seen"]);
    set_session_active(&s.fake, &session_id, false);
    set_session_active(&s.fake, "ses_child_seen", true);

    let tick = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick["completed"], json!(0), "tick: {tick}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await,
        "in_progress",
        "card must stay in_progress while its descendant is busy"
    );

    set_session_active(&s.fake, "ses_child_seen", false);
    let tick2 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick2["completed"], json!(1), "tick2: {tick2}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await,
        "review",
        "descendant activity must count toward seen-active so the card finishes when the descendant goes idle"
    );
}

#[tokio::test]
async fn running_task_part_corroborated_by_active_child_stays_in_progress() {
    let s = setup().await;
    let (project_id, card_id, session_id, worktree) =
        drive_real_git_to_in_progress(&s, "Corroborated running task work").await;

    checkout_ticket_branch(&worktree, &card_id);
    commit_worktree_file(&worktree, "feature.txt", "hello\n", "add feature");

    // The running task part is corroborated by live state: its child
    // session is in the active set. That — not the stale part alone —
    // is what keeps the card in_progress.
    set_message_mode_normal(&s.fake);
    set_task_child(&s.fake, Some("ses_child_live"));
    set_session_list(&s.fake, &session_id, &["ses_child_live"]);
    set_session_active(&s.fake, &session_id, false);
    set_session_active(&s.fake, "ses_child_live", true);

    let tick = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick["completed"], json!(0), "tick: {tick}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await,
        "in_progress",
        "running task part corroborated by an active child must stay in_progress"
    );

    // Child idle + part gone: the earned Review now applies.
    set_session_active(&s.fake, "ses_child_live", false);
    set_task_child(&s.fake, None);
    let tick2 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick2["completed"], json!(1), "tick2: {tick2}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await,
        "review",
        "card should move to Review once the corroborating child goes idle"
    );
}

#[tokio::test]
async fn pre_worktree_command_runs_before_worktree_and_records_success_comment() {
    let s = setup().await;
    let (main_dir, project_id) = setup_real_git_project(&s).await;

    // Build an upstream that is one commit ahead of main, without pulling.
    let upstream = s.root.join("upstream.git");
    git_ok(
        &s.root,
        &[
            "clone",
            "--bare",
            &main_dir.display().to_string(),
            &upstream.display().to_string(),
        ],
    );
    git_ok(
        &main_dir,
        &["remote", "add", "origin", &upstream.display().to_string()],
    );
    git_ok(&main_dir, &["fetch", "origin"]);
    git_ok(
        &main_dir,
        &["branch", "--set-upstream-to=origin/master", "master"],
    );

    let producer = s.root.join("producer");
    git_ok(
        &s.root,
        &[
            "clone",
            &upstream.display().to_string(),
            &producer.display().to_string(),
        ],
    );
    git_ok(&producer, &["config", "user.email", "test@example.com"]);
    git_ok(&producer, &["config", "user.name", "Test User"]);
    std::fs::write(producer.join("upstream.txt"), "from upstream\n")
        .expect("producer file should be writable");
    git_ok(&producer, &["add", "upstream.txt"]);
    git_ok(&producer, &["commit", "-m", "upstream commit"]);
    git_ok(&producer, &["push", "origin", "master"]);
    let upstream_head = git_ok(&producer, &["rev-parse", "HEAD"]);
    let main_before = git_ok(&main_dir, &["rev-parse", "HEAD"]);
    assert_ne!(
        main_before, upstream_head,
        "main should be behind upstream before dispatch"
    );

    // The fake records the main checkout HEAD at /api/worktree time.
    set_worktree_head_probe(&s.fake, &main_dir);
    put_project_settings(
        &s,
        &project_id,
        &json!({
            "ticket_start": { "pre_worktree_command": "git pull --ff-only" }
        }),
    )
    .await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &project_id,
        "Hook order",
        "pull before worktree",
    )
    .await;
    let _session = dispatch_pending(&s, &project_id, &card_id).await;

    assert_eq!(
        worktree_calls(&s.fake),
        1,
        "dispatch should create exactly one worktree"
    );
    let observed = worktree_head_at_call(&s.fake);
    assert_eq!(
        observed.as_deref(),
        Some(upstream_head.as_str()),
        "pre_worktree_command should have fast-forwarded main BEFORE /api/worktree was called (hook must run before worktree creation)"
    );
    let main_after = git_ok(&main_dir, &["rev-parse", "HEAD"]);
    assert_eq!(
        main_after, upstream_head,
        "main checkout should be at upstream HEAD after hook"
    );

    let comments = list_comments_ok(&s, &card_id).await;
    let success_comment = coordinator_comments(&comments).into_iter().find(|c| {
        let body = c["body"].as_str().unwrap_or("");
        body.contains("git pull --ff-only")
            && (body.to_lowercase().contains("succeed") || body.to_lowercase().contains("success"))
    });
    assert!(
        success_comment.is_some(),
        "Coordinator should record a success comment containing the command and a success marker, got: {comments:?}"
    );
}

#[tokio::test]
async fn pre_worktree_command_failure_blocks_dispatch_with_actionable_error_and_is_retryable() {
    let s = setup().await;
    let (main_dir, project_id) = setup_real_git_project(&s).await;

    // Large output to exercise truncation; tail marker must survive.
    let cmd = "python3 -c \"print('P'*30000)\"; printf 'tail-marker\\n'; exit 7";
    put_project_settings(
        &s,
        &project_id,
        &json!({
            "ticket_start": {
                "pre_worktree_command": cmd
            }
        }),
    )
    .await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &project_id,
        "Hook fails",
        "should block before worktree",
    )
    .await;

    let tick = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        tick["failed"],
        json!(1),
        "tick should report a dispatch failure: {tick}"
    );
    assert_eq!(
        worktree_calls(&s.fake),
        0,
        "pre-worktree hook failure must prevent POST /api/worktree"
    );
    assert_eq!(
        session_directories(&s.fake),
        vec![main_dir.display().to_string()],
        "only the card-start session (in the main checkout, cleaned up after failure) should be created when the pre-worktree hook fails; no implementer session: {:?}",
        session_directories(&s.fake)
    );

    let kind = card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await;
    assert_eq!(kind, "blocked", "card should be Blocked after hook failure");

    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert_eq!(
        card["worktree_dir"],
        Value::Null,
        "worktree_dir must remain null when hook fails before worktree creation: {card}"
    );
    let last_error = card["last_error"]
        .as_str()
        .unwrap_or_else(|| panic!("blocked hook-failure card should have last_error: {card}"));
    let lower = last_error.to_lowercase();
    assert!(
        last_error.contains("python3 -c") || last_error.contains("tail-marker"),
        "last_error should contain the command text (or a distinctive substring): {last_error}"
    );
    assert!(
        last_error.contains('7'),
        "last_error should contain the exit status/code: {last_error}"
    );
    assert!(
        last_error.contains("tail-marker"),
        "last_error should contain the output tail marker: {last_error}"
    );
    assert!(
        lower.contains("pre-worktree") || lower.contains("pre worktree"),
        "last_error should mention the pre-worktree hook: {last_error}"
    );
    assert!(
        last_error.len() < 10_000,
        "last_error should be bounded/truncated (len={}): {last_error}",
        last_error.len()
    );

    // Retryable: clear the command, move back to Ready, dispatch should succeed.
    put_project_settings(
        &s,
        &project_id,
        &json!({ "ticket_start": { "pre_worktree_command": null } }),
    )
    .await;
    move_card_to_kind(&s, &project_id, &card_id, "ready").await;
    let tick2 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        tick2["dispatched"],
        json!(1),
        "after clearing the hook and moving back to Ready, dispatch should succeed: {tick2}"
    );
    assert_eq!(
        worktree_calls(&s.fake),
        1,
        "worktree should be created on the successful retry"
    );
    let retried = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert!(
        retried["session_id"].as_str().is_some(),
        "retried dispatch should create a session: {retried}"
    );
}

#[tokio::test]
async fn pre_worktree_command_runs_in_worktree_none_mode_in_project_directory() {
    let s = setup().await;
    let (main_dir, project_id) = setup_real_git_project(&s).await;
    let marker = main_dir.join("pre-hook-marker.txt");
    let _ = std::fs::remove_file(&marker);

    put_project_settings(
        &s,
        &project_id,
        &json!({
            "ticket_start": {
                "worktree": "none",
                "pre_worktree_command": "echo ran > pre-hook-marker.txt"
            }
        }),
    )
    .await;

    let _card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &project_id,
        "Hook in none mode",
        "no worktree but hook must run",
    )
    .await;

    let tick = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        tick["dispatched"],
        json!(1),
        "dispatch should succeed in worktree=none mode: {tick}"
    );
    assert_eq!(
        worktree_calls(&s.fake),
        0,
        "worktree=none must not create a worktree"
    );
    assert_eq!(
        last_session_directory(&s.fake),
        main_dir.display().to_string(),
        "session should run in the project directory when worktree=none"
    );
    assert!(
        marker.exists(),
        "pre_worktree_command should run in the project main checkout even when worktree=none (expected marker at {})",
        marker.display()
    );
}

// ---------------------------------------------------------------------------
// Per-project default agent settings (slice 1: settings API + validation)
// ---------------------------------------------------------------------------

async fn get_project_settings_ok(s: &Setup, project_id: &str) -> Value {
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET project settings should succeed, got: {body}"
    );
    body
}

#[tokio::test]
async fn project_default_agent_settings_defaults_to_build_and_persists_and_resets() {
    let s = setup().await;
    let (_main_dir, project_id) = setup_real_git_project(&s).await;

    // Default/unset resolves to the built-in `build` agent.
    let defaults = get_project_settings_ok(&s, &project_id).await;
    assert_eq!(
        defaults["ticket_start"]["default_agent"],
        json!("build"),
        "unset default_agent should resolve to built-in build, got: {defaults}"
    );

    // GET /api/projects exposes the same default under settings.
    let projects = list_projects_ok(&s).await;
    let project = find_project_by_directory(&projects, &s.root.join("repo"));
    assert_eq!(
        project["settings"]["ticket_start"]["default_agent"],
        json!("build"),
        "projects list should expose settings.ticket_start.default_agent=build by default, got: {project}"
    );

    let agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &project_id,
        &agent_payload("fast-coder", 2),
    )
    .await;
    let agent_id = agent["id"]
        .as_str()
        .unwrap_or_else(|| panic!("agent should have a string id, got: {agent}"))
        .to_owned();
    assert_eq!(agent["slug"], json!("fast-coder"), "agent: {agent}");

    // Persist by slug.
    let updated = put_project_settings(
        &s,
        &project_id,
        &json!({"ticket_start": {"default_agent": "fast-coder"}}),
    )
    .await;
    assert_eq!(
        updated["ticket_start"]["default_agent"],
        json!("fast-coder"),
        "PUT response should return the persisted default_agent slug, got: {updated}"
    );
    let persisted = get_project_settings_ok(&s, &project_id).await;
    assert_eq!(
        persisted["ticket_start"]["default_agent"],
        json!("fast-coder"),
        "GET should return the persisted default_agent slug, got: {persisted}"
    );
    let projects = list_projects_ok(&s).await;
    let project = find_project_by_directory(&projects, &s.root.join("repo"));
    assert_eq!(
        project["settings"]["ticket_start"]["default_agent"],
        json!("fast-coder"),
        "projects list should expose the persisted default_agent, got: {project}"
    );

    // A partial update of other fields must preserve default_agent.
    let (status, _h, patched) = patch_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        &json!({"ticket_start": {"branch": "ticket"}}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "PATCH other field: {patched}");
    assert_eq!(
        patched["ticket_start"]["default_agent"],
        json!("fast-coder"),
        "partial PATCH must preserve default_agent, got: {patched}"
    );
    assert_eq!(patched["ticket_start"]["branch"], json!("ticket"));

    // Accept the agent id as well as the slug. The stored/returned
    // value may be normalized to the slug or kept as the supplied id.
    let by_id = put_project_settings(
        &s,
        &project_id,
        &json!({"ticket_start": {"default_agent": agent_id}}),
    )
    .await;
    let returned_by_id = by_id["ticket_start"]["default_agent"].clone();
    assert!(
        returned_by_id == json!("fast-coder") || returned_by_id == json!(agent_id),
        "PUT by agent id should persist the slug or the id, got: {by_id}"
    );
    let persisted = get_project_settings_ok(&s, &project_id).await;
    let persisted_by_id = persisted["ticket_start"]["default_agent"].clone();
    assert!(
        persisted_by_id == json!("fast-coder") || persisted_by_id == json!(agent_id),
        "GET after PUT by agent id should return the slug or the id, got: {persisted}"
    );

    // Flat top-level alias; the built-in `build` is always accepted.
    let (status, _h, patched) = patch_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        &json!({"default_agent": "build"}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "PATCH flat default_agent=build should be accepted, got: {patched}"
    );
    assert_eq!(
        patched["ticket_start"]["default_agent"],
        json!("build"),
        "flat alias should set ticket_start.default_agent=build, got: {patched}"
    );

    // Flat alias with a custom slug.
    let (status, _h, patched) = patch_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        &json!({"default_agent": "fast-coder"}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "PATCH flat alias slug: {patched}");
    assert_eq!(
        get_project_settings_ok(&s, &project_id).await["ticket_start"]["default_agent"],
        json!("fast-coder"),
        "flat alias slug should persist"
    );

    // null resets to build.
    let nulled = put_project_settings(
        &s,
        &project_id,
        &json!({"ticket_start": {"default_agent": null}}),
    )
    .await;
    assert_eq!(
        nulled["ticket_start"]["default_agent"],
        json!("build"),
        "null default_agent should reset to build, got: {nulled}"
    );

    // Empty string resets to build.
    let _ = put_project_settings(
        &s,
        &project_id,
        &json!({"ticket_start": {"default_agent": "fast-coder"}}),
    )
    .await;
    let emptied = put_project_settings(
        &s,
        &project_id,
        &json!({"ticket_start": {"default_agent": ""}}),
    )
    .await;
    assert_eq!(
        emptied["ticket_start"]["default_agent"],
        json!("build"),
        "empty default_agent should reset to build, got: {emptied}"
    );

    // {"reset":["ticket_start"]} resets to build.
    let _ = put_project_settings(
        &s,
        &project_id,
        &json!({"ticket_start": {"default_agent": "fast-coder"}}),
    )
    .await;
    let (status, _h, reset) = patch_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        &json!({"reset": ["ticket_start"]}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "PATCH reset ticket_start: {reset}");
    assert_eq!(
        reset["ticket_start"]["default_agent"],
        json!("build"),
        "reset of ticket_start should reset default_agent to build, got: {reset}"
    );
    assert_eq!(
        get_project_settings_ok(&s, &project_id).await["ticket_start"]["default_agent"],
        json!("build"),
        "reset default_agent=build should persist"
    );
}

#[tokio::test]
async fn project_default_agent_settings_rejects_unknown_slug_and_id() {
    let s = setup().await;
    let (_main_dir, project_id) = setup_real_git_project(&s).await;
    let _agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &project_id,
        &agent_payload("fast-coder", 2),
    )
    .await;

    for payload in [
        json!({"ticket_start": {"default_agent": "no-such-agent"}}),
        json!({"ticket_start": {"default_agent": "00000000-0000-0000-0000-000000000000"}}),
        json!({"default_agent": "no-such-agent"}),
    ] {
        let (status, _h, body) = put_json(
            s.app.clone(),
            &format!("/api/projects/{project_id}/settings"),
            &payload,
            Some(&s.cookie),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "unknown default_agent should be rejected with 400, payload {payload} got status {status} body: {body}"
        );
        let lower = body.to_string().to_ascii_lowercase();
        assert!(
            lower.contains("unknown"),
            "error for unknown default_agent should mention unknown, payload {payload} body: {body}"
        );
        assert!(
            lower.contains("agent"),
            "error for unknown default_agent should mention the agent, payload {payload} body: {body}"
        );
    }

    // Rejected values must not persist; the default remains build.
    let settings = get_project_settings_ok(&s, &project_id).await;
    assert_eq!(
        settings["ticket_start"]["default_agent"],
        json!("build"),
        "rejected unknown default_agent must not persist, got: {settings}"
    );
}

#[tokio::test]
async fn project_default_agent_settings_rejects_disabled_agent() {
    let s = setup().await;
    let (main_dir, project_id) = setup_real_git_project(&s).await;
    let agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &project_id,
        &agent_payload("sleepy-coder", 2),
    )
    .await;
    let agent_id = agent["id"]
        .as_str()
        .unwrap_or_else(|| panic!("agent should have a string id, got: {agent}"))
        .to_owned();

    // Disable via the agent file (agents are file-defined), then
    // resync through the agents list — mirroring
    // `pinning_disabled_agent_is_rejected` in tests/coordinator.rs.
    let agent_path = main_dir
        .join(".opencode")
        .join("agents")
        .join("sleepy-coder.md");
    let content = std::fs::read_to_string(&agent_path).expect("agent file should be readable");
    let edited = content.replace(
        "description: sleepy-coder description",
        "description: sleepy-coder description\ndisable: true",
    );
    assert_ne!(
        edited, content,
        "agent file should contain the description line: {content}"
    );
    std::fs::write(&agent_path, edited).expect("agent file should be writable");
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/agents"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "listing agents should succeed, got: {body}"
    );
    let disabled = body["agents"]
        .as_array()
        .expect("agents array")
        .iter()
        .find(|a| a["id"].as_str() == Some(agent_id.as_str()))
        .cloned()
        .expect("agent listed after resync");
    assert_eq!(
        disabled["enabled"],
        json!(false),
        "precondition: agent should be disabled via file, got: {body}"
    );

    for payload in [
        json!({"ticket_start": {"default_agent": "sleepy-coder"}}),
        json!({"ticket_start": {"default_agent": agent_id}}),
    ] {
        let (status, _h, body) = put_json(
            s.app.clone(),
            &format!("/api/projects/{project_id}/settings"),
            &payload,
            Some(&s.cookie),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "disabled default_agent should be rejected with 400, payload {payload} got status {status} body: {body}"
        );
        let lower = body.to_string().to_ascii_lowercase();
        assert!(
            lower.contains("disabled"),
            "error for disabled default_agent should mention disabled, payload {payload} body: {body}"
        );
    }

    let settings = get_project_settings_ok(&s, &project_id).await;
    assert_eq!(
        settings["ticket_start"]["default_agent"],
        json!("build"),
        "rejected disabled default_agent must not persist, got: {settings}"
    );
}

// ---------------------------------------------------------------------------
// Per-project default agent on card creation (slice 2: POST /api/cards)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn create_card_applies_project_default_agent_and_respects_explicit_pin() {
    let s = setup().await;
    let (_main_dir, project_id) = setup_real_git_project(&s).await;
    let fast = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &project_id,
        &agent_payload("fast-coder", 2),
    )
    .await;
    let fast_id = fast["id"]
        .as_str()
        .unwrap_or_else(|| panic!("fast-coder should have a string id, got: {fast}"))
        .to_owned();
    let other = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &project_id,
        &agent_payload("other-coder", 2),
    )
    .await;
    let other_id = other["id"]
        .as_str()
        .unwrap_or_else(|| panic!("other-coder should have a string id, got: {other}"))
        .to_owned();

    // No project default override and no pinned agent supplied: the
    // built-in `build` sentinel is stored as the pinned agent.
    let card = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &project_id,
        "Default build card",
        "created without a pinned agent and without a project default",
    )
    .await;
    assert_eq!(
        card["pinned_agent_id"],
        json!("build"),
        "card created with no pinned agent and no project default should pin built-in build, got: {card}"
    );
    let fetched = fetch_card_ok(s.app.clone(), &s.cookie, &id_of(&card, "card")).await;
    assert_eq!(
        fetched["pinned_agent_id"],
        json!("build"),
        "fetched default card should pin built-in build, got: {fetched}"
    );

    // With a project default (by slug), an unpinned creation resolves it
    // to that custom agent's DB id.
    let _ = put_project_settings(
        &s,
        &project_id,
        &json!({"ticket_start": {"default_agent": "fast-coder"}}),
    )
    .await;
    let card = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &project_id,
        "Project default card",
        "created without a pinned agent with fast-coder configured as default",
    )
    .await;
    assert_eq!(
        card["pinned_agent_id"],
        json!(fast_id),
        "card created without a pinned agent should pin the project default agent id, got: {card}"
    );

    // An explicit pinned custom agent overrides the project default.
    let (status, _h, card) = post_json(
        s.app.clone(),
        "/api/cards",
        &json!({
            "project_id": project_id,
            "title": "Explicit other card",
            "description": "explicitly pinned to other-coder",
            "pinned_agent_id": other_id,
        }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "explicit pin create: {card}");
    assert_eq!(
        card["pinned_agent_id"],
        json!(other_id),
        "explicit pinned_agent_id should override the project default, got: {card}"
    );

    // An explicit built-in `build` pin overrides the project default.
    let (status, _h, card) = post_json(
        s.app.clone(),
        "/api/cards",
        &json!({
            "project_id": project_id,
            "title": "Explicit build card",
            "description": "explicitly pinned to the built-in build agent",
            "pinned_agent_id": "build",
        }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "explicit build create: {card}");
    assert_eq!(
        card["pinned_agent_id"],
        json!("build"),
        "explicit pinned_agent_id=build should be stored as the build sentinel, got: {card}"
    );

    // Explicit null and explicit empty string are deliberate unassigned
    // overrides: they must not fall back to the project default.
    for (title, pinned) in [
        ("Explicit null card", json!(null)),
        ("Explicit empty card", json!("")),
    ] {
        let (status, _h, card) = post_json(
            s.app.clone(),
            "/api/cards",
            &json!({
                "project_id": project_id,
                "title": title,
                "description": "explicitly unassigned",
                "pinned_agent_id": pinned,
            }),
            Some(&s.cookie),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "explicit unassigned create: {card}"
        );
        assert!(
            card["pinned_agent_id"].is_null(),
            "explicit pinned_agent_id {pinned} should leave the card unassigned (null), got: {card}"
        );
        let fetched = fetch_card_ok(s.app.clone(), &s.cookie, &id_of(&card, "card")).await;
        assert!(
            fetched["pinned_agent_id"].is_null(),
            "fetched card with explicit pinned_agent_id {pinned} should stay unassigned, got: {fetched}"
        );
    }

    // Unknown explicit pinned agents are still rejected.
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/cards",
        &json!({
            "project_id": project_id,
            "title": "Unknown agent card",
            "description": "pinned to a nonexistent agent",
            "pinned_agent_id": "00000000-0000-0000-0000-000000000000",
        }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "unknown explicit pinned agent should be rejected with 400, got status {status} body: {body}"
    );

    // PATCH accepts the built-in `build` sentinel as a pin.
    let card = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &project_id,
        "Patch to build card",
        "will be pinned to build via PATCH",
    )
    .await;
    let card_id = id_of(&card, "card");
    let (status, _h, body) = patch_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "pinned_agent_id": "build" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "PATCH pinned_agent_id=build should succeed, got status {status} body: {body}"
    );
    assert_eq!(
        body["pinned_agent_id"],
        json!("build"),
        "PATCH response should store the build sentinel, got: {body}"
    );
    let fetched = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert_eq!(
        fetched["pinned_agent_id"],
        json!("build"),
        "fetched card after PATCH to build should pin build, got: {fetched}"
    );
}
