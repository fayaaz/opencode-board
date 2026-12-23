//! RED-phase tests for automatic landing after approval.
//!
//! Contract under test (future implementation):
//! - Migration: `cards` gains `landing_status TEXT NULL`,
//!   `landing_branch TEXT NULL`, `landing_commit TEXT NULL`. Card JSON
//!   always carries these three fields (null by default).
//! - Config: `pub landing_test_command: String`
//!   (`for_test` default `"true"`; main env `LANDING_TEST_COMMAND`
//!   default `"cargo test"`) is now only a *fallback* gate, used
//!   when the discovered landing plan lists no test-command.
//!   Landing behaviour comes from the discovery precedence in §9
//!   (local `.opencode/landing.md` in main, then structured AGENTS.md
//!   `## Landing` section, then inference, then asking the user) with
//!   the main checkout authoritative — see §8/§9 at the end of this
//!   file. The fixtures below therefore commit a default AGENTS.md
//!   landing section (`DEFAULT_AGENTS_MD`) into each temp repo.
//! - `POST /api/cards/{id}/approve`:
//!   * card not in review -> 400 (existing).
//!   * card in review WITHOUT a worktree (or project not git) -> move to
//!     Done immediately, 200 card JSON (existing behavior).
//!   * card in review WITH `worktree_dir` (git project): start an async
//!     landing job (serialized globally), respond 202
//!     `{"status":"landing","card_id":...}`; card STAYS in review while
//!     landing, `landing_status="landing"`. Approving again while
//!     landing -> 409.
//! - Landing job (server-side, steps) — AGENTS.md-driven, in an
//!   isolated landing worktree (main may routinely be dirty with
//!   UNRELATED uncommitted work, which must NOT block landing). Every
//!   outcome comment lists the AGENTS.md steps followed and commands
//!   run; every failure names the failing step and remedy:
//!   0. Discover the plan (§9 precedence): local `.opencode/landing.md`
//!   in main, structured AGENTS.md `## Landing` section (main copy
//!   authoritative, ticket-worktree copy only as fallback), inferred
//!   plan, or ask (`landing_status="needs-input"`, card comment,
//!   `POST /api/cards/{id}/landing-choice`): parse strategy
//!   (merge|squash|rebase-ff|mark-done-only), repeatable
//!   test-command(s), conflict-policy. Unconfident discovery asks
//!   rather than hard-failing or guessing.
//!   1. Preflight: ticket worktree clean (`git status --porcelain`
//!      empty, else fail naming files + "commit" remedy); ticket
//!      branch = worktree branch or force-created
//!      `board/<cardid8>` when detached, stored as `landing_branch`;
//!      branch ahead of its merge-base with main (else fail
//!      "no commits ahead"); main checkout on a branch, record its
//!      HEAD. `mark-done-only` skips merge/tests entirely (its
//!      `landing_commit` is the ticket HEAD).
//!   2. Create an isolated landing worktree, sibling of the main
//!      checkout: `<parent_of_project>/.board-landings/<project_basename>-<cardid8>`
//!      via `git -C <main> worktree add --detach <landing_dir> <mainHEAD>`
//!      (clean up a stale landing dir/worktree first if present).
//!   3. In the landing worktree: `git merge --no-ff --no-commit <branch>`
//!      (or `--squash` for the squash strategy). Exit != 0 (conflict)
//!      -> record conflicted files (`diff --name-only --diff-filter=U`),
//!      quote the AGENTS.md conflict-policy, abort, remove landing
//!      worktree, fail comment containing "conflict", card stays
//!      Review, main HEAD/worktree untouched.
//!   4. Run each AGENTS.md test-command via `sh -c` in the LANDING
//!      worktree (fallback: `landing_test_command` when none listed).
//!      Exit != 0 -> abort/remove landing worktree, fail comment
//!      containing "test", card stays Review, main untouched.
//!   5. Pass -> commit in the landing worktree (`git commit -m
//!      "merge: land ticket <cardid8> '...'"` completing the
//!      --no-commit merge, or the squash equivalent); that commit is
//!      `landing_commit`. Fast-forward main:
//!      `git -C <main> merge --ff-only <landing_commit>`. If main
//!      HEAD moved since landing started OR the FF is refused due to
//!      dirty overlapping files -> cleanup, fail comment (mentioning
//!      "dirty" when the refusal is dirty-related / main moved), card
//!      stays Review, main HEAD/worktree unchanged by landing.
//!      UNRELATED dirty tracked files in main do NOT block: landing
//!      succeeds and they remain present+uncommitted afterwards.
//!   6. Success -> `landing_status="landed"`, `landing_commit` = the
//!      merge/squash commit (new main HEAD); move card to Done;
//!      outcome comment containing "Landed", the branch name, the
//!      short hash, and the AGENTS.md steps block; landing worktree
//!      removed afterwards (dir gone / not in `git worktree list`).
//!      All failures: `landing_status="failed"`, card remains in
//!      review, WS board_changed published, landing worktree removed,
//!      and landing is safely retryable.
//! - Dispatch prompt: the initial work prompt must instruct committing
//!   work on branch `board/<cardid8>` in the worktree and never
//!   committing/merging into the main checkout (landing is automatic
//!   after approval).
//!
//! Test harness: real temp git repos via `std::process::Command` git
//! (`init -b master`, config user, commit base). Fake OpenCode (real
//! shapes, merged from tests/worktree_agents.rs + outcome_comments.rs):
//! `POST /api/worktree` returns `{"directory": state.worktree_dir}`
//! PRE-CREATED via `git worktree add --detach <wt>` from the main repo
//! in setup; session activates on create; active map; messages
//! assistant text. Drive: dispatch tick -> accept tick -> remove
//! active -> tick -> review. Then the test commits a change in the
//! WORKTREE (detached HEAD commit) simulating agent work — done AFTER
//! review is reached, BEFORE approve.
//!
//! No custom agent is created for the git projects: the builtin
//! fallback candidate dispatches with slug "build" and writes no agent
//! files into the main checkout, so `git status --porcelain` in main
//! is genuinely empty (no untracked `.opencode/agents/*.md` noise).

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use sqlx::Row;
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
// base64("opencode:testpw") == "b3BlbmNvZGU6dGVzdHB3"
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";
const SUMMARY: &str = "Refactored the parser; tests pass";

// ---------------------------------------------------------------------------
// Temp dirs / DB
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path =
        std::env::temp_dir().join(format!("opencode-board-landing-{}.sqlite", Uuid::new_v4()));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!("opencode-board-landing-root-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&root).expect("project root should be creatable");
    std::fs::canonicalize(&root).expect("project root should canonicalize")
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

/// Expected isolated landing worktree dir under the new protocol:
/// `<parent_of_project>/.board-landings/<project_basename>-<cardid8>`.
fn landing_dir_for(main_dir: &Path, card_id: &str) -> PathBuf {
    let parent = main_dir
        .parent()
        .unwrap_or_else(|| panic!("main dir {} should have a parent", main_dir.display()));
    let basename = main_dir
        .file_name()
        .unwrap_or_else(|| panic!("main dir {} should have a basename", main_dir.display()))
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
        "landing worktree {} should not appear in `git worktree list` after landing, got: {list:?}",
        dir.display()
    );
}

fn write_and_commit(dir: &Path, file: &str, content: &str, message: &str) {
    std::fs::write(dir.join(file), content)
        .unwrap_or_else(|err| panic!("should write {file} in {}: {err}", dir.display()));
    git_ok(dir, &["add", file]);
    git_ok(dir, &["commit", "-m", message]);
}

/// Default AGENTS.md committed into the landing-test fixture repos: a
/// valid `## Landing` section for the merge strategy with a passing
/// test gate (mirrors the old `Config::for_test` `"true"` default, now
/// expressed per-project in AGENTS.md rather than board-side config).
const DEFAULT_AGENTS_MD: &str = "# Test project\n\n## Landing\n\
- strategy: merge\n\
- test-command: true\n\
- conflict-policy: union for additive changes; keep both sides when safe\n";

/// Build an AGENTS.md with a `## Landing` section from its parts.
fn agents_md_with(strategy: &str, test_command: &str, conflict_policy: &str) -> String {
    format!(
        "# Test project\n\n## Landing\n- strategy: {strategy}\n\
- test-command: {test_command}\n- conflict-policy: {conflict_policy}\n"
    )
}

/// Real main repo: `git init -b master`, user config, base commit with
/// `base.txt` = "original line". When `agents_md` is `Some`, that
/// content is committed as `AGENTS.md`; `None` leaves the repo without
/// one. Returns the canonicalized dir.
fn init_main_repo_with_agents(dir: &Path, agents_md: Option<&str>) -> PathBuf {
    std::fs::create_dir_all(dir).expect("main repo dir should be creatable");
    git_ok(dir, &["init", "-b", "master"]);
    git_ok(dir, &["config", "user.email", "test@example.com"]);
    git_ok(dir, &["config", "user.name", "Test User"]);
    write_and_commit(dir, "base.txt", "original line\n", "base");
    if let Some(content) = agents_md {
        write_and_commit(dir, "AGENTS.md", content, "add AGENTS.md landing section");
    }
    std::fs::canonicalize(dir).expect("main repo dir should canonicalize")
}

/// Pre-create the worktree the fake reports, detached, from main.
fn create_worktree(main_dir: &Path, wt: &Path) {
    if let Some(parent) = wt.parent() {
        std::fs::create_dir_all(parent).expect("worktree parent should be creatable");
    }
    git_ok(
        main_dir,
        &["worktree", "add", "--detach", &wt.display().to_string()],
    );
    assert!(
        wt.join(".git").exists(),
        "pre-created worktree should have a .git entry at {}",
        wt.display()
    );
}

// ---------------------------------------------------------------------------
// Fake OpenCode server (real shapes; worktree pre-created)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct HostFileRead {
    location_dir: String,
    path: String,
}

#[derive(Clone, Debug)]
struct HostFileWrite {
    location_dir: String,
    path: String,
    content: String,
    /// Whether the target file's parent directory existed before the host
    /// API created it (the real `/api/experimental/fs/write` creates
    /// missing parent directories). Used to prove the board relies on the
    /// host write API rather than pre-creating `.opencode/` container-side.
    parent_existed_before: bool,
}

impl FakeState {
    /// Test-only: override what the host file API returns for a
    /// (location directory, relative path) pair.
    fn set_host_file_override(&mut self, location_dir: &str, path: &str, content: &str) {
        self.host_file_overrides.insert(
            (
                location_dir.to_owned(),
                path.trim_start_matches('/').to_owned(),
            ),
            content.to_owned(),
        );
    }
}

struct FakeState {
    calls: Vec<String>,
    agent_bodies: Vec<String>,
    model_bodies: Vec<String>,
    prompt_bodies: Vec<String>,
    session_directories: Vec<String>,
    active: HashSet<String>,
    session_counter: u32,
    /// Default true: newly created sessions are immediately active.
    activate_on_create: bool,
    worktree_calls: usize,
    worktree_dir: String,
    project_list: Value,
    assistant_texts: Vec<String>,
    fail_messages: bool,
    /// Test-only: when set, prompting this exact session fails with a
    /// 500 (simulating an ended/unresumable implementation session for
    /// the post-landing agent follow-up failure case).
    fail_prompt_session: Option<String>,
    shell_counter: usize,
    session_dirs: HashMap<String, String>,
    shells: HashMap<String, FakeShellRecord>,
    shell_order: Vec<String>,
    /// Test-only host file API state: overrides keyed by
    /// (location directory, relative path); host reads and writes.
    host_file_overrides: HashMap<(String, String), String>,
    host_file_reads: Vec<HostFileRead>,
    host_file_writes: Vec<HostFileWrite>,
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

fn session_directory(st: &mut FakeState, id: &str) -> String {
    if let Some(directory) = st.session_dirs.get(id) {
        return directory.clone();
    }
    let directory = st.worktree_dir.clone();
    st.session_dirs.insert(id.to_owned(), directory.clone());
    directory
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
        st.worktree_dir.clone()
    };
    // Pre-created by setup via `git worktree add --detach`; do NOT mkdir.
    assert!(
        Path::new(&worktree_dir).exists(),
        "fake worktree dir should be pre-created by setup: {worktree_dir}"
    );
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

/// Simulate the host OpenCode agent executing a workflow command prompt:
/// run the shell command on the host side (test process) and report the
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
    st.calls.push(format!("POST /api/session/{id}/move {raw}"));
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
    let fail_prompt = {
        let mut st = state.lock().expect("fake state lock");
        st.calls
            .push(format!("POST /api/session/{id}/prompt {raw}"));
        st.prompt_bodies.push(raw.clone());
        st.fail_prompt_session.as_deref() == Some(id.as_str())
    };
    if fail_prompt {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("session {id} has ended and cannot be resumed") })),
        ));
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

/// Transcript endpoint: assistant texts from `state.assistant_texts`
/// (normal = [SUMMARY]); 500 when `fail_messages` is set.
async fn fake_session_messages(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let (fail, texts, shell_messages) = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!("GET /api/session/{id}/message "));
        let shells: Vec<Value> = st
            .shell_order
            .iter()
            .filter_map(|shell_id| st.shells.get(shell_id))
            .filter(|record| record.session_id == id)
            .map(shell_message_json)
            .collect();
        (st.fail_messages, st.assistant_texts.clone(), shells)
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
    if params.contains_key("type") {
        return Ok(Json(json!({ "data": [] })));
    }
    let mut data = vec![json!({
        "role": "user",
        "content": [{ "type": "text", "text": "work on it" }]
    })];
    for text in texts {
        data.push(json!({
            "role": "assistant",
            "content": [{ "type": "text", "text": text }]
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

fn query_location_directory(query: &HashMap<String, String>, headers: &HeaderMap) -> String {
    query
        .get("location[directory]")
        .cloned()
        .or_else(|| {
            headers
                .get("x-opencode-directory")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        })
        .unwrap_or_default()
}

/// Host OpenCode V2 file read API: raw text 200 or 404, served from a
/// test-only override map when present, otherwise from the real test
/// filesystem under the requested location directory.
async fn fake_fs_read(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(path): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if let Err(err) = require_auth(&headers) {
        return err.into_response();
    }
    let rel = path.trim_start_matches('/').to_owned();
    let location_dir = query_location_directory(&query, &headers);
    let override_content = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!(
            "GET /api/fs/read/{rel}?location[directory]={location_dir}"
        ));
        st.host_file_reads.push(HostFileRead {
            location_dir: location_dir.clone(),
            path: rel.clone(),
        });
        st.host_file_overrides
            .get(&(location_dir.clone(), rel.clone()))
            .cloned()
    };
    if let Some(content) = override_content {
        return (StatusCode::OK, content).into_response();
    }
    let full = Path::new(&location_dir).join(&rel);
    match std::fs::read_to_string(&full) {
        Ok(content) => (StatusCode::OK, content).into_response(),
        Err(_) => (StatusCode::NOT_FOUND, "file not found").into_response(),
    }
}

/// Host OpenCode V2 file write API: writes raw bytes under the requested
/// location directory (creating parents so existing filesystem-assert
/// tests stay green) and records the write for host-file-API tests.
async fn fake_fs_write(
    State(state): State<Arc<Mutex<FakeState>>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(err) = require_auth(&headers) {
        return err.into_response();
    }
    let location_dir = query_location_directory(&query, &headers);
    let rel = query
        .get("path")
        .cloned()
        .unwrap_or_default()
        .trim_start_matches('/')
        .to_owned();
    if location_dir.is_empty() || rel.is_empty() {
        return invalid_request().into_response();
    }
    let content = body_text(&body);
    let full = Path::new(&location_dir).join(&rel);
    let parent_existed_before = full.parent().is_some_and(|parent| parent.exists());
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!(
            "POST /api/experimental/fs/write location={location_dir} path={rel}"
        ));
        st.host_file_writes.push(HostFileWrite {
            location_dir: location_dir.clone(),
            path: rel.clone(),
            content: content.clone(),
            parent_existed_before,
        });
    }
    if let Some(parent) = full.parent() {
        if let Err(err) = std::fs::create_dir_all(parent) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("could not create {}: {err}", parent.display()),
            )
                .into_response();
        }
    }
    if let Err(err) = std::fs::write(&full, content.as_bytes()) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("could not write {}: {err}", full.display()),
        )
            .into_response();
    }
    Json(json!({
        "location": { "directory": location_dir },
        "data": { "path": rel }
    }))
    .into_response()
}

async fn spawn_fake_opencode(worktree_dir: &str) -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        calls: Vec::new(),
        agent_bodies: Vec::new(),
        model_bodies: Vec::new(),
        prompt_bodies: Vec::new(),
        session_directories: Vec::new(),
        active: HashSet::new(),
        session_counter: 0,
        shell_counter: 0,
        session_dirs: HashMap::new(),
        shells: HashMap::new(),
        shell_order: Vec::new(),
        activate_on_create: true,
        worktree_calls: 0,
        worktree_dir: worktree_dir.to_owned(),
        project_list: json!([]),
        assistant_texts: vec![SUMMARY.to_owned()],
        fail_messages: false,
        fail_prompt_session: None,
        host_file_overrides: HashMap::new(),
        host_file_reads: Vec::new(),
        host_file_writes: Vec::new(),
    }));
    let app = Router::new()
        .route("/api/worktree", post(fake_worktree))
        .route("/api/session", post(fake_create_session))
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
        .route("/api/fs/read/{*path}", get(fake_fs_read))
        .route("/api/experimental/fs/write", post(fake_fs_write))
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
// App helpers (mirroring tests/worktree_agents.rs / outcome_comments.rs)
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
    fake: Arc<Mutex<FakeState>>,
    db_url: String,
}

/// Spawn the fake, build the app (optionally overriding the landing
/// test command), and bootstrap the admin user.
async fn bootstrap(
    _root: PathBuf,
    worktree_dir: String,
    landing_test_command: Option<&str>,
) -> Setup {
    let (fake_url, fake) = spawn_fake_opencode(&worktree_dir).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("board test listener should bind");
    let board_addr = listener.local_addr().expect("board test listener address");

    let db_url = temp_database_url();
    let mut config = Config::for_test(&db_url);
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    config.board_url = Some(format!("http://127.0.0.1:{}", board_addr.port()));
    if let Some(command) = landing_test_command {
        config.landing_test_command = command.to_owned();
    }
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
        fake,
        db_url,
    }
}

// ---------------------------------------------------------------------------
// Project / board / card helpers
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

/// Sync the fake OpenCode project list so `dir` (a real git repo)
/// gains an `opencode_project_id`; returns the board project id.
async fn setup_synced_project(s: &Setup, dir: &Path, opencode_id: &str) -> String {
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
    let entry = find_project_by_directory(&projects, dir);
    assert_eq!(
        entry["opencode_project_id"],
        json!(opencode_id),
        "synced project should carry opencode_project_id, entry: {entry}"
    );
    project_id_of(&entry)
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

fn card_id8(card_id: &str) -> String {
    card_id.chars().take(8).collect()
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
        "moving card to {kind} should succeed, got: {body}"
    );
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
// Comment / fake-state / drive helpers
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

/// All Coordinator comment bodies joined — landing outcome comments are
/// attributed to "Coordinator", and the AGENTS.md-driven landing
/// contract is asserted against their full text.
fn coordinator_comment_bodies(comments: &[Value]) -> String {
    coordinator_comments(comments)
        .iter()
        .map(|c| c["body"].as_str().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n---\n")
}

fn prompt_bodies(fake: &Arc<Mutex<FakeState>>) -> Vec<String> {
    fake.lock().expect("fake state lock").prompt_bodies.clone()
}

/// Tick 1: dispatch (card Ready-pending, session active in fake).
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

/// Tick 3: remove the session from the fake active map, then tick ->
/// review (normal transcript mode: one assistant SUMMARY text).
async fn finish_to_review(s: &Setup, project_id: &str, card_id: &str, session_id: &str) {
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.active.remove(session_id);
    }
    let tick3 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick3["completed"], json!(1), "tick3: {tick3}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, project_id, card_id).await,
        "review",
        "card should be in Review after tick3"
    );
}

/// Git commit with a per-invocation identity (child-process env only,
/// never persisted), so the no-configured-identity test still works.
fn git_commit_with_identity(dir: &Path, args: &[&str]) {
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
}

/// Drive a fresh Ready card all the way to Review.
///
/// Since OPENCO-68 the reconcile finish loop gates Review on git
/// evidence, so — like a real agent following the dispatch prompt —
/// this simulates the agent committing its work on the ticket branch
/// (`board/<cardid8>`) in the ticket worktree before finishing.
/// Landing tests then add their scenario-specific commits on top.
async fn drive_to_review(s: &Setup, project_id: &str, card_id: &str) {
    let session_id = dispatch_pending(s, project_id, card_id).await;
    accept_pending(s, project_id, card_id).await;
    let card = fetch_card_ok(s.app.clone(), &s.cookie, card_id).await;
    if let Some(worktree) = card["worktree_dir"].as_str() {
        let worktree = PathBuf::from(worktree);
        if worktree.join(".git").exists() {
            let branch = format!("board/{}", card_id8(card_id));
            git_ok(&worktree, &["checkout", "-b", &branch]);
            std::fs::write(worktree.join("agent-work.txt"), "agent work\n")
                .expect("agent-work.txt should be writable");
            git_commit_with_identity(&worktree, &["add", "agent-work.txt"]);
            git_commit_with_identity(&worktree, &["commit", "-m", "agent work"]);
        }
    }
    finish_to_review(s, project_id, card_id, &session_id).await;
}

/// Drive a card to Review by manual PATCH, bypassing the reconcile
/// finish loop. For landing-preflight tests whose precondition (e.g.
/// a ticket branch with no new commits) the git-evidence gate now
/// keeps out of Review via the coordinator.
async fn drive_to_review_manually(s: &Setup, project_id: &str, card_id: &str) {
    let _session_id = dispatch_pending(s, project_id, card_id).await;
    accept_pending(s, project_id, card_id).await;
    let board = get_board_ok(s.app.clone(), &s.cookie, project_id).await;
    let review_id = list_id_by_kind(&board, "review");
    let (status, _h, body) = patch_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "list_id": review_id }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "manual move to Review should succeed, got: {body}"
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, project_id, card_id).await,
        "review",
        "card should be in Review after manual move"
    );
}

// ---------------------------------------------------------------------------
// Landing helpers
// ---------------------------------------------------------------------------

async fn approve_card(s: &Setup, card_id: &str) -> (StatusCode, Value) {
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/approve"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    (status, body)
}

fn assert_landing_started(status: StatusCode, body: &Value, card_id: &str) {
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "approve of a worktree card in review should start landing and respond 202, got status {status} body: {body}"
    );
    assert_eq!(body["status"], json!("landing"), "202 body: {body}");
    assert_eq!(body["card_id"], json!(card_id), "202 body: {body}");
}

/// Poll GET card every 200ms up to 10s until `landing_status == want`.
async fn poll_landing_status(s: &Setup, card_id: &str, want: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let card = fetch_card_ok(s.app.clone(), &s.cookie, card_id).await;
        if card["landing_status"].as_str() == Some(want) {
            return card;
        }
        // Fail fast (clear RED) instead of burning the full timeout when
        // the opposite terminal state is reached.
        if want == "landed" && card["landing_status"].as_str() == Some("failed") {
            panic!(
                "landing failed while polling for landing_status=\"landed\" on card {card_id}, card: {card}"
            );
        }
        if want == "failed" && card["landing_status"].as_str() == Some("landed") {
            panic!(
                "landing landed while polling for landing_status=\"failed\" on card {card_id}, card: {card}"
            );
        }
        assert!(
            Instant::now() < deadline,
            "timed out after 10s polling for landing_status={want:?} on card {card_id}, last card: {card}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

// ---------------------------------------------------------------------------
// Git-project setup
// ---------------------------------------------------------------------------

struct GitEnv {
    s: Setup,
    main_dir: PathBuf,
    worktree: PathBuf,
    project_id: String,
}

/// Real main repo (`master` + base commit) + pre-created detached
/// worktree, synced as an OpenCode project so dispatch takes the
/// worktree path and the card gains a `worktree_dir`.
async fn setup_git(landing_test_command: Option<&str>) -> GitEnv {
    setup_git_with_agents(landing_test_command, Some(DEFAULT_AGENTS_MD)).await
}

/// Like [`setup_git`], but the main repo's initial `AGENTS.md` content
/// is caller-chosen (`None` = no AGENTS.md at all, for the
/// missing-instructions case).
async fn setup_git_with_agents(
    landing_test_command: Option<&str>,
    agents_md: Option<&str>,
) -> GitEnv {
    let root = temp_project_root();
    let main_dir = init_main_repo_with_agents(&root.join("repo"), agents_md);
    let worktree = root.join("wt").join("task-work");
    create_worktree(&main_dir, &worktree);
    let worktree_dir = worktree.display().to_string();

    let s = bootstrap(root, worktree_dir, landing_test_command).await;
    let project_id = setup_synced_project(&s, &main_dir, "oc-repo").await;

    GitEnv {
        s,
        main_dir,
        worktree,
        project_id,
    }
}

// ---------------------------------------------------------------------------
// 1. Landing succeeds on a clean main
// ---------------------------------------------------------------------------

#[tokio::test]
async fn landing_succeeds_clean_main() {
    let env = setup_git(None).await;
    let s = &env.s;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Landing happy path",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;

    // Card should carry a worktree_dir from dispatch.
    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert_eq!(
        card["worktree_dir"],
        json!(env.worktree.display().to_string()),
        "dispatched git card should record the worktree_dir, got: {card}"
    );

    // Simulate agent work: commit feature.txt in the WORKTREE
    // (detached HEAD) after review, before approve.
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);

    let landed = poll_landing_status(s, &card_id, "landed").await;
    let id8 = card_id8(&card_id);
    let branch = format!("board/{id8}");

    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "done",
        "landed card should be in Done"
    );
    assert_eq!(
        landed["landing_status"],
        json!("landed"),
        "landed card: {landed}"
    );
    assert_eq!(
        landed["landing_branch"],
        json!(branch),
        "landed card should record landing_branch=board/{id8}, got: {landed}"
    );
    let commit = landed["landing_commit"]
        .as_str()
        .unwrap_or_else(|| panic!("landed card should have a landing_commit string, got: {landed}"))
        .to_owned();
    assert!(
        commit.len() >= 40,
        "landing_commit should be a full hash (>=40 chars), got: {commit:?} (card: {landed})"
    );
    assert_eq!(
        commit,
        git_head(&env.main_dir),
        "landing_commit should be the new main HEAD"
    );

    let feature = env.main_dir.join("feature.txt");
    let content = std::fs::read_to_string(&feature).unwrap_or_else(|err| {
        panic!("main repo should contain feature.txt after landing, got error: {err}")
    });
    assert!(
        content.contains("hello"),
        "main feature.txt should contain the worktree content, got: {content:?}"
    );

    let merges = git_ok(&env.main_dir, &["log", "--merges", "--format=%s"]);
    let subjects = git_ok(&env.main_dir, &["log", "--format=%s", "-n", "5"]);
    assert!(
        merges.contains(&format!("merge: land ticket {id8}")) || subjects.contains(&format!("merge: land ticket {id8}")),
        "git log in main should have the merge commit \"merge: land ticket {id8}\", merges: {merges:?} recent subjects: {subjects:?}"
    );

    let comments = list_comments_ok(s, &card_id).await;
    let short_hash = &commit[..7];
    let _comment = find_coordinator_comment(&comments, &["Landed", &branch, short_hash])
        .unwrap_or_else(|| panic!(
            "expected a Coordinator comment containing \"Landed\", branch {branch:?} and short hash {short_hash:?} (full {commit}), got: {comments:?}"
        ));

    assert_landing_dir_removed(&env.main_dir, &card_id);
}

// ---------------------------------------------------------------------------
// 2. Dirty OVERLAPPING main file aborts the fast-forward, untouched
//
// New protocol: the merge+tests happen in an isolated landing worktree
// at main HEAD, where they succeed (main HEAD has not moved). The final
// `git -C <main> merge --ff-only <merge_commit>` must then refuse because
// main's working tree has an uncommitted modification to the SAME file
// (base.txt) that the merge commit changes -> fail comment containing
// "dirty", card stays Review, main HEAD unchanged, main's uncommitted
// change still present, landing worktree removed.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dirty_overlapping_main_aborts() {
    let env = setup_git(None).await;
    let s = &env.s;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Dirty overlapping main work",
        "Changes base.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;

    // Ticket commit modifies base.txt (committed in the worktree).
    write_and_commit(
        &env.worktree,
        "base.txt",
        "ticket version\n",
        "ticket change",
    );

    // Main working tree modifies the SAME file differently, UNCOMMITTED
    // (main HEAD does not move, so the landing-worktree merge+tests
    // succeed; only the final FF into main must refuse).
    std::fs::write(env.main_dir.join("base.txt"), "main dirty change\n")
        .expect("dirtying main base.txt should succeed");
    let head_before = git_head(&env.main_dir);

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);

    let failed = poll_landing_status(s, &card_id, "failed").await;
    assert_eq!(failed["landing_status"], json!("failed"), "card: {failed}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "review",
        "dirty-overlapping landing failure should leave the card in Review"
    );

    let comments = list_comments_ok(s, &card_id).await;
    let _comment = find_coordinator_comment(&comments, &["dirty"]).unwrap_or_else(|| {
        panic!("expected a Coordinator comment containing \"dirty\", got: {comments:?}")
    });

    assert_eq!(
        git_head(&env.main_dir),
        head_before,
        "main HEAD should be unchanged after a dirty-overlapping abort"
    );
    // Main's uncommitted change must still be present afterwards.
    let main_base = std::fs::read_to_string(env.main_dir.join("base.txt"))
        .expect("main base.txt should still exist after dirty-overlapping abort");
    assert_eq!(
        main_base, "main dirty change\n",
        "main's uncommitted base.txt change should still be present after the abort"
    );
    let porcelain = git_ok(&env.main_dir, &["status", "--porcelain"]);
    assert!(
        porcelain.contains("base.txt"),
        "git status in main should still show base.txt modified after the abort, got: {porcelain:?}"
    );
    assert_landing_dir_removed(&env.main_dir, &card_id);
}

// ---------------------------------------------------------------------------
// 2b. Dirty UNRELATED main file does NOT block landing
//
// New protocol: unrelated uncommitted work in main (other agents /
// editors) must not cause false landing failures. The landing runs in
// an isolated worktree and fast-forwards main; the unrelated dirty
// tracked file is untouched by the merge commit, so the FF succeeds
// and the dirty change remains present+uncommitted afterwards.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dirty_unrelated_main_still_lands() {
    let env = setup_git(None).await;
    let s = &env.s;

    // unrelated.txt must be TRACKED in main (committed) before it can be
    // dirtied. Commit it in main now (the ticket worktree is detached at
    // the earlier HEAD, exactly like a main advance in the conflict test).
    write_and_commit(
        &env.main_dir,
        "unrelated.txt",
        "original unrelated\n",
        "add unrelated",
    );

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Dirty unrelated main work",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;

    // Ticket adds feature.txt (does not touch unrelated.txt).
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");

    // Dirty main with an unrelated tracked file, uncommitted.
    std::fs::write(
        env.main_dir.join("unrelated.txt"),
        "unrelated dirty change\n",
    )
    .expect("dirtying main unrelated.txt should succeed");
    let head_before = git_head(&env.main_dir);

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);

    let landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(
        landed["landing_status"],
        json!("landed"),
        "unrelated-dirty landing should succeed, card: {landed}"
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "done",
        "card should be in Done after landing despite unrelated dirty main"
    );
    let commit = landed["landing_commit"]
        .as_str()
        .unwrap_or_else(|| panic!("landed card should have a landing_commit string, got: {landed}"))
        .to_owned();
    assert!(
        commit.len() >= 40,
        "landing_commit should be a full hash (>=40 chars), got: {commit:?} (card: {landed})"
    );
    assert_ne!(
        commit, head_before,
        "landing should have advanced main HEAD past {head_before}"
    );
    assert_eq!(
        commit,
        git_head(&env.main_dir),
        "landing_commit should be the new main HEAD"
    );

    // Main contains the ticket file, committed via the merge.
    let feature = std::fs::read_to_string(env.main_dir.join("feature.txt"))
        .expect("main repo should contain feature.txt after landing");
    assert!(
        feature.contains("hello"),
        "main feature.txt should contain the worktree content, got: {feature:?}"
    );
    let id8 = card_id8(&card_id);
    let merges = git_ok(&env.main_dir, &["log", "--merges", "--format=%s"]);
    let subjects = git_ok(&env.main_dir, &["log", "--format=%s", "-n", "5"]);
    assert!(
        merges.contains(&format!("merge: land ticket {id8}"))
            || subjects.contains(&format!("merge: land ticket {id8}")),
        "git log in main should have the merge commit \"merge: land ticket {id8}\", merges: {merges:?} recent subjects: {subjects:?}"
    );

    // The unrelated dirty change is STILL present + uncommitted afterwards.
    let unrelated = std::fs::read_to_string(env.main_dir.join("unrelated.txt"))
        .expect("main unrelated.txt should still exist after landing");
    assert_eq!(
        unrelated, "unrelated dirty change\n",
        "unrelated.txt dirty content should be preserved verbatim in main after landing"
    );
    let porcelain = git_ok(&env.main_dir, &["status", "--porcelain"]);
    assert!(
        porcelain.contains("unrelated.txt"),
        "git status in main should still show unrelated.txt modified vs new HEAD after landing, got: {porcelain:?}"
    );

    assert_landing_dir_removed(&env.main_dir, &card_id);
}

// ---------------------------------------------------------------------------
// 3. Conflict aborts cleanly
// ---------------------------------------------------------------------------

#[tokio::test]
async fn conflict_aborts_cleanly() {
    let env = setup_git(None).await;
    let s = &env.s;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Conflicting work",
        "Changes base.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;

    // Main advances the same line (committed)...
    write_and_commit(&env.main_dir, "base.txt", "main version\n", "main advance");
    // ...and the worktree commit changes the same line differently.
    write_and_commit(
        &env.worktree,
        "base.txt",
        "ticket version\n",
        "ticket change",
    );

    let head_before = git_head(&env.main_dir);

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);

    let failed = poll_landing_status(s, &card_id, "failed").await;
    assert_eq!(failed["landing_status"], json!("failed"), "card: {failed}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "review",
        "conflicting landing failure should leave the card in Review"
    );

    let comments = list_comments_ok(s, &card_id).await;
    let _comment = find_coordinator_comment(&comments, &["conflict"]).unwrap_or_else(|| {
        panic!("expected a Coordinator comment containing \"conflict\", got: {comments:?}")
    });

    assert_eq!(
        git_head(&env.main_dir),
        head_before,
        "main HEAD should be unchanged after a conflict abort"
    );
    let porcelain = git_ok(&env.main_dir, &["status", "--porcelain"]);
    assert!(
        porcelain.is_empty(),
        "main working tree should be clean after conflict abort (no merge state), git status --porcelain: {porcelain:?}"
    );
    assert!(
        !env.main_dir.join(".git").join("MERGE_HEAD").exists(),
        "no merge state (.git/MERGE_HEAD) should remain after conflict abort"
    );
    assert_landing_dir_removed(&env.main_dir, &card_id);
}

// ---------------------------------------------------------------------------
// 4. Landing test-command failure aborts
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_failure_aborts() {
    // The failing gate now comes from the project's AGENTS.md
    // (`test-command: exit 7`), while the board-side default would
    // pass ("true"): AGENTS.md is the source of truth for landing.
    let agents = agents_md_with("merge", "exit 7", "union for additive changes");
    let env = setup_git_with_agents(Some("true"), Some(&agents)).await;
    let s = &env.s;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Failing landing tests",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;

    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");

    let head_before = git_head(&env.main_dir);

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);

    let failed = poll_landing_status(s, &card_id, "failed").await;
    assert_eq!(failed["landing_status"], json!("failed"), "card: {failed}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "review",
        "test-failure landing abort should leave the card in Review"
    );

    let comments = list_comments_ok(s, &card_id).await;
    let _comment = find_coordinator_comment(&comments, &["test"]).unwrap_or_else(|| {
        panic!("expected a Coordinator comment containing \"test\", got: {comments:?}")
    });

    assert_eq!(
        git_head(&env.main_dir),
        head_before,
        "main HEAD should be unchanged after a test-failure abort"
    );
    let porcelain = git_ok(&env.main_dir, &["status", "--porcelain"]);
    assert!(
        porcelain.is_empty(),
        "main working tree should be clean after test-failure abort, git status --porcelain: {porcelain:?}"
    );
    assert!(
        !env.main_dir.join("feature.txt").exists(),
        "feature.txt must NOT appear in main after a test-failure abort"
    );
    assert_landing_dir_removed(&env.main_dir, &card_id);
}

// ---------------------------------------------------------------------------
// 5. Approve without a worktree goes straight to Done (existing behavior)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn approve_without_worktree_done_immediately() {
    let root = temp_project_root();
    let dir = root.join("manual");
    std::fs::create_dir_all(&dir).expect("manual project dir should be creatable");
    let dir = std::fs::canonicalize(&dir).expect("manual project dir should canonicalize");
    assert!(
        !dir.join(".git").exists(),
        "precondition: manual project must not be a git repo"
    );
    let worktree_dir = root.join("wt").join("task-work").display().to_string();
    let s = bootstrap(root, worktree_dir, None).await;

    // Manual project (no sync / no OpenCode worktree dispatch path).
    let (status, _h, project) = post_json(
        s.app.clone(),
        "/api/projects",
        &json!({ "name": "Manual", "directory": dir.display().to_string() }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create manual project should succeed, got: {project}"
    );
    let project_id = project_id_of(&project);

    let card = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &project_id,
        "No worktree work",
        "Approved without any worktree",
    )
    .await;
    let card_id = id_of(&card, "card");

    // Move straight to Review via PATCH (no dispatch, no worktree_dir).
    move_card_to_kind(&s, &project_id, &card_id, "review").await;
    let before = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert!(
        before["worktree_dir"].is_null(),
        "precondition: card should have no worktree_dir, got: {before}"
    );

    let (status, body) = approve_card(&s, &card_id).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "approve without a worktree should immediately succeed with 200 card JSON, got status {status} body: {body}"
    );
    assert_eq!(body["id"], json!(card_id), "approve body: {body}");
    // Landing fields are present always, null by default.
    assert!(
        body.get("landing_status") == Some(&Value::Null),
        "approve-without-worktree card should carry landing_status=null (present, null), got: {body}"
    );
    assert!(
        body.get("landing_branch") == Some(&Value::Null),
        "card should carry landing_branch=null, got: {body}"
    );
    assert!(
        body.get("landing_commit") == Some(&Value::Null),
        "card should carry landing_commit=null, got: {body}"
    );

    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await,
        "done",
        "approve without a worktree should move the card to Done immediately"
    );
    let done = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert!(
        done.get("landing_status") == Some(&Value::Null),
        "done card landing_status should stay null (no landing ran), got: {done}"
    );
}

// ---------------------------------------------------------------------------
// 6. Dispatch prompt carries landing instructions
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dispatch_prompt_has_landing_instructions() {
    let env = setup_git(None).await;
    let s = &env.s;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Prompted landing work",
        "Default permissive project",
    )
    .await;

    let _session_id = dispatch_pending(s, &env.project_id, &card_id).await;

    let bodies = prompt_bodies(&s.fake);
    assert!(
        !bodies.is_empty(),
        "dispatch should have recorded at least one prompt body"
    );
    let joined = bodies.join("\n");
    let branch = format!("board/{}", card_id8(&card_id));
    assert!(
        joined.contains("Landing is automatic after approval"),
        "dispatch prompt should still describe automatic landing, got prompts: {bodies:?}"
    );
    assert!(
        joined.contains("main checkout"),
        "dispatch prompt should instruct never committing/merging into the \"main checkout\", got prompts: {bodies:?}"
    );
    assert!(
        !joined.contains(&branch),
        "default permissive project must not get hardcoded branch/commit instructions for {branch:?}, got prompts: {bodies:?}"
    );
}

#[tokio::test]
async fn dispatch_prompt_has_configured_commit_instructions() {
    let env = setup_git(None).await;
    let s = &env.s;
    let _ = put_project_settings(
        s,
        &env.project_id,
        &json!({
            "ticket_start": {
                "branch": "ticket",
                "branch_template": "board/{card_id8}",
                "prompt": "commit",
                "auto_finalize": "commit"
            }
        }),
    )
    .await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Prompted configured work",
        "Prompt must mention the configured ticket branch",
    )
    .await;

    let _session_id = dispatch_pending(s, &env.project_id, &card_id).await;

    let bodies = prompt_bodies(&s.fake);
    let joined = bodies.join("\n");
    let branch = format!("board/{}", card_id8(&card_id));
    assert!(
        joined.contains(&branch),
        "configured dispatch prompt should instruct committing on branch {branch:?}, got prompts: {bodies:?}"
    );
    assert!(
        joined.contains("already on") && joined.contains("commit"),
        "configured dispatch prompt should say the worktree is already on the branch and must commit, got prompts: {bodies:?}"
    );
    assert!(
        joined.contains("main checkout"),
        "dispatch prompt should instruct never committing/merging into the \"main checkout\", got prompts: {bodies:?}"
    );
    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert_eq!(
        card["branch"],
        json!(branch),
        "configured dispatch should record the checked-out ticket branch, got: {card}"
    );
    assert_eq!(
        git_ok(&env.worktree, &["rev-parse", "--abbrev-ref", "HEAD"]),
        branch,
        "configured dispatch should check out the ticket branch in the worktree"
    );
}

#[tokio::test]
async fn landing_works_without_configured_git_identity() {
    let prior_home = std::env::var_os("HOME");
    let prior_nosystem = std::env::var_os("GIT_CONFIG_NOSYSTEM");
    let prior_author_name = std::env::var_os("GIT_AUTHOR_NAME");
    let prior_author_email = std::env::var_os("GIT_AUTHOR_EMAIL");
    let prior_committer_name = std::env::var_os("GIT_COMMITTER_NAME");
    let prior_committer_email = std::env::var_os("GIT_COMMITTER_EMAIL");

    let empty_home = std::env::temp_dir().join(format!(
        "opencode-board-landing-empty-home-{}",
        Uuid::new_v4()
    ));
    std::fs::create_dir_all(&empty_home).expect("empty HOME dir should be creatable");
    std::env::set_var("HOME", &empty_home);
    std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
    std::env::remove_var("GIT_AUTHOR_NAME");
    std::env::remove_var("GIT_AUTHOR_EMAIL");
    std::env::remove_var("GIT_COMMITTER_NAME");
    std::env::remove_var("GIT_COMMITTER_EMAIL");

    // Setup-only git: identity supplied per-invocation via `-c`, never
    // persisted into repo-local (or any) config.
    let git_setup = |dir: &Path, args: &[&str]| -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .arg("-c")
            .arg("user.name=Test User")
            .arg("-c")
            .arg("user.email=test@example.com")
            .args(args)
            .output()
            .unwrap_or_else(|err| {
                panic!("setup git {args:?} in {} should run: {err}", dir.display())
            });
        assert!(
            output.status.success(),
            "setup git {args:?} in {} should succeed, got status {} stdout: {} stderr: {}",
            dir.display(),
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    };

    // Main repo + detached worktree, with NO configured identity anywhere.
    let root = temp_project_root();
    let main_raw = root.join("repo");
    std::fs::create_dir_all(&main_raw).expect("main repo dir should be creatable");
    git_ok(&main_raw, &["init", "-b", "master"]);
    std::fs::write(main_raw.join("base.txt"), "original line\n")
        .expect("base.txt should be writable");
    std::fs::write(main_raw.join("AGENTS.md"), DEFAULT_AGENTS_MD)
        .expect("AGENTS.md should be writable");
    git_setup(&main_raw, &["add", "base.txt"]);
    git_setup(&main_raw, &["add", "AGENTS.md"]);
    git_setup(&main_raw, &["commit", "-m", "base"]);
    let main_dir = std::fs::canonicalize(&main_raw).expect("main repo dir should canonicalize");
    let has_local_identity = Command::new("git")
        .arg("-C")
        .arg(&main_dir)
        .args(["config", "user.email"])
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false);
    let worktree = root.join("wt").join("task-work");
    create_worktree(&main_dir, &worktree);

    // build_app happens AFTER the env poison above (emulates the container).
    let s = bootstrap(root, worktree.display().to_string(), None).await;
    let project_id = setup_synced_project(&s, &main_dir, "oc-repo").await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &project_id,
        "Landing without git identity",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(&s, &project_id, &card_id).await;

    // Simulate agent work: setup commit in the WORKTREE via `-c` flags.
    std::fs::write(worktree.join("feature.txt"), "hello\n")
        .expect("worktree feature.txt should be writable");
    git_setup(&worktree, &["add", "feature.txt"]);
    git_setup(&worktree, &["commit", "-m", "add feature"]);

    let (approve_status, approve_body) = approve_card(&s, &card_id).await;

    // Poll without panicking on the terminal failure state: collect the
    // outcome so env can be restored before any assertion fires.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut landed_card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    loop {
        let status = landed_card["landing_status"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        if status == "landed" || status == "failed" || Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        landed_card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    }
    let comments = list_comments_ok(&s, &card_id).await;
    let kind_after = card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await;
    let head_after = git_head(&main_dir);
    let author_email = git_ok(&main_dir, &["log", "-1", "--format=%ae"]);
    let head_subject = git_ok(&main_dir, &["log", "-1", "--format=%s"]);

    // Restore env BEFORE asserts (they may panic, e.g. on RED).
    match &prior_home {
        Some(value) => std::env::set_var("HOME", value),
        None => std::env::remove_var("HOME"),
    }
    match &prior_nosystem {
        Some(value) => std::env::set_var("GIT_CONFIG_NOSYSTEM", value),
        None => std::env::remove_var("GIT_CONFIG_NOSYSTEM"),
    }
    match &prior_author_name {
        Some(value) => std::env::set_var("GIT_AUTHOR_NAME", value),
        None => std::env::remove_var("GIT_AUTHOR_NAME"),
    }
    match &prior_author_email {
        Some(value) => std::env::set_var("GIT_AUTHOR_EMAIL", value),
        None => std::env::remove_var("GIT_AUTHOR_EMAIL"),
    }
    match &prior_committer_name {
        Some(value) => std::env::set_var("GIT_COMMITTER_NAME", value),
        None => std::env::remove_var("GIT_COMMITTER_NAME"),
    }
    match &prior_committer_email {
        Some(value) => std::env::set_var("GIT_COMMITTER_EMAIL", value),
        None => std::env::remove_var("GIT_COMMITTER_EMAIL"),
    }

    assert!(
        !has_local_identity,
        "precondition: temp repo must have no repo-local user.email (identity must come from nowhere)"
    );
    assert_eq!(
        approve_status,
        StatusCode::ACCEPTED,
        "approve of a worktree card in review should start landing and respond 202, got status {approve_status} body: {approve_body} card: {landed_card} comments: {comments:?}"
    );
    assert_eq!(
        landed_card["landing_status"],
        json!("landed"),
        "landing should succeed with no git identity anywhere (empty HOME, GIT_CONFIG_NOSYSTEM=1, no repo-local/env identity), got landing_status={:?} card: {landed_card} comments: {comments:?}",
        landed_card["landing_status"]
    );
    assert_eq!(
        kind_after, "done",
        "landed card should be in Done, card: {landed_card} comments: {comments:?}"
    );
    let commit = landed_card["landing_commit"]
        .as_str()
        .unwrap_or_else(|| {
            panic!(
                "landed card should have a landing_commit string, got: {landed_card} comments: {comments:?}"
            )
        })
        .to_owned();
    assert_eq!(
        commit, head_after,
        "landing_commit should be the new main HEAD (merge commit should exist), card: {landed_card}"
    );
    assert!(
        !author_email.is_empty() && author_email.contains('@'),
        "merge commit author email should be non-empty and contain \"@\", got: {author_email:?} (subject: {head_subject:?})"
    );
    assert!(
        head_subject.contains(&format!("merge: land ticket {}", card_id8(&card_id))),
        "main HEAD should be the landing merge commit, got subject: {head_subject:?}"
    );
}

// ---------------------------------------------------------------------------
// 8. AGENTS.md-driven landing (this ticket)
//
// Contract under test: on Approve of a worktree card, landing reads
// the `## Landing` section of the project's AGENTS.md (main-checkout
// copy authoritative) — `strategy:` (merge|squash|mark-done-only),
// repeatable `test-command:` lines, `conflict-policy:` — and follows
// it with zero board-side per-project configuration. Two projects
// with different AGENTS.md instructions therefore land differently
// under the identical board config (for_test default "true").
// Missing/ambiguous instructions fail at the
// `discover-landing-instructions` step with an actionable message.
// Preflight failures (dirty/staged ticket worktree — OPENCO-31, no
// commits ahead of merge-base, conflicts — OPENCO-33) name the
// failing step, the files involved, and the remedy. Every landing
// outcome comment lists the AGENTS.md steps followed and commands
// run. (Catalogue of the original failures: OPENCO-31 work staged
// but uncommitted in the ticket worktree; OPENCO-26 clean work
// blocked by a transient precondition on a stale base; OPENCO-33
// trivial additive-CSS conflict needing a union policy.)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn agents_md_squash_strategy_lands_without_merge_commit() {
    let agents = agents_md_with("squash", "true", "union for additive changes");
    let env = setup_git_with_agents(None, Some(&agents)).await;
    let s = &env.s;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Squash landing work",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);

    let landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "done",
        "squash-landed card should be in Done"
    );
    let commit = landed["landing_commit"]
        .as_str()
        .unwrap_or_else(|| panic!("squash landing should record landing_commit, got: {landed}"))
        .to_owned();
    assert_eq!(
        commit,
        git_head(&env.main_dir),
        "landing_commit is new main HEAD"
    );

    let feature = std::fs::read_to_string(env.main_dir.join("feature.txt"))
        .expect("main should contain feature.txt after squash landing");
    assert!(feature.contains("hello"), "feature content: {feature:?}");

    // Squash = exactly one parent (the previous main HEAD), NOT a
    // two-parent merge commit: `rev-list --parents` prints the
    // commit itself followed by its parent(s).
    let parents = git_ok(&env.main_dir, &["rev-list", "--parents", "-n", "1", "HEAD"]);
    assert_eq!(
        parents.split_whitespace().count(),
        2,
        "squash landing commit should have exactly one parent (not a merge), rev-list --parents: {parents:?}"
    );
    let merges = git_ok(&env.main_dir, &["log", "--merges", "--format=%s"]);
    assert!(
        !merges.contains("land ticket"),
        "squash landing must not create a merge commit, merges: {merges:?}"
    );
    let subject = git_ok(&env.main_dir, &["log", "-1", "--format=%s"]);
    assert!(
        subject.contains(&format!("land ticket {}", card_id8(&card_id))),
        "squash commit subject should name the ticket, got: {subject:?}"
    );

    let bodies = coordinator_comment_bodies(&list_comments_ok(s, &card_id).await);
    assert!(
        bodies.contains("squash") && bodies.contains("AGENTS.md") && bodies.contains("true"),
        "squash outcome comment should list the AGENTS.md steps, strategy and test command run, got: {bodies}"
    );
    assert_landing_dir_removed(&env.main_dir, &card_id);
}

#[tokio::test]
async fn agents_md_mark_done_only_skips_merge_and_tests() {
    // test-command would fail if run: mark-done-only must not run it.
    let agents = agents_md_with("mark-done-only", "exit 7", "union for additive changes");
    let env = setup_git_with_agents(None, Some(&agents)).await;
    let s = &env.s;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Mark done only work",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");
    let ticket_head = git_head(&env.worktree);
    let main_head_before = git_head(&env.main_dir);

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);

    let landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "done",
        "mark-done-only card should be in Done"
    );
    assert_eq!(
        landed["landing_commit"],
        json!(ticket_head),
        "mark-done-only should record the ticket branch HEAD as landing_commit, got: {landed}"
    );
    assert_eq!(
        git_head(&env.main_dir),
        main_head_before,
        "mark-done-only must not move main HEAD"
    );
    assert!(
        !env.main_dir.join("feature.txt").exists(),
        "mark-done-only must not merge the ticket work into main"
    );
    let bodies = coordinator_comment_bodies(&list_comments_ok(s, &card_id).await);
    assert!(
        bodies.contains("mark-done-only"),
        "outcome comment should name the mark-done-only strategy, got: {bodies}"
    );
}

#[tokio::test]
async fn missing_agents_md_asks_user_with_actionable_message() {
    // Updated contract: with no local `.opencode/landing.md`, no
    // structured AGENTS.md section and nothing to infer from, approval
    // no longer hard-fails — it asks (landing_status="needs-input"),
    // leaving the card in Review and main untouched.
    let env = setup_git_with_agents(None, None).await;
    let s = &env.s;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "No AGENTS.md work",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");
    let main_head_before = git_head(&env.main_dir);

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);

    let _needs = poll_landing_status(s, &card_id, "needs-input").await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "review",
        "missing-AGENTS.md needs-input should leave the card in Review"
    );
    assert_eq!(git_head(&env.main_dir), main_head_before, "main untouched");
    assert!(!env.main_dir.join("feature.txt").exists(), "nothing merged");

    let bodies = coordinator_comment_bodies(&list_comments_ok(s, &card_id).await);
    for needle in [
        "AGENTS.md",
        "Landing",
        "strategy:",
        "test-command:",
        ".opencode/landing.md",
        "landing-choice",
        "mark-done-only",
    ] {
        assert!(
            bodies.contains(needle),
            "missing-AGENTS.md needs-input comment should be actionable and contain {needle:?}, got: {bodies}"
        );
    }
    assert_landing_dir_removed(&env.main_dir, &card_id);
}

#[tokio::test]
async fn ambiguous_agents_md_landing_asks_rather_than_guesses() {
    // Updated contract: a genuinely conflicting structured section is
    // surfaced as needs-input (ask the user), never silently guessed.
    let agents = "# Test project\n\n## Landing\n- strategy: merge\n- strategy: squash\n\
- test-command: true\n";
    let env = setup_git_with_agents(None, Some(agents)).await;
    let s = &env.s;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Ambiguous AGENTS.md work",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");
    let main_head_before = git_head(&env.main_dir);

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);

    let _needs = poll_landing_status(s, &card_id, "needs-input").await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "review",
        "ambiguous-AGENTS.md needs-input should leave the card in Review"
    );
    assert_eq!(git_head(&env.main_dir), main_head_before, "main untouched");

    let bodies = coordinator_comment_bodies(&list_comments_ok(s, &card_id).await);
    assert!(
        bodies.contains("ambiguous") && bodies.contains("landing-choice"),
        "ambiguous needs-input comment should say the section is ambiguous and how to answer, got: {bodies}"
    );
}

#[tokio::test]
async fn dirty_staged_ticket_worktree_fails_naming_step_files_and_remedy() {
    // OPENCO-31 shape: work staged but uncommitted in the ticket
    // worktree, branch HEAD still at the merge-base.
    let env = setup_git(None).await;
    let s = &env.s;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Staged but uncommitted work",
        "Adds feature.txt in the worktree without committing",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;

    std::fs::write(env.worktree.join("feature.txt"), "hello\n").expect("write feature.txt");
    git_ok(&env.worktree, &["add", "feature.txt"]);
    let main_head_before = git_head(&env.main_dir);

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);

    let _failed = poll_landing_status(s, &card_id, "failed").await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "review",
        "dirty-worktree landing failure should leave the card in Review"
    );
    assert_eq!(git_head(&env.main_dir), main_head_before, "main untouched");
    assert!(!env.main_dir.join("feature.txt").exists(), "nothing merged");

    let bodies = coordinator_comment_bodies(&list_comments_ok(s, &card_id).await);
    assert!(
        bodies.contains("dirty") && bodies.contains("feature.txt"),
        "failure comment should name the dirty ticket worktree and the staged file, got: {bodies}"
    );
    assert!(
        bodies.contains("commit"),
        "failure comment should give the remedy (commit in the ticket worktree), got: {bodies}"
    );
    // The staged work is still there afterwards (landing must not eat it).
    let porcelain = git_ok(&env.worktree, &["status", "--porcelain"]);
    assert!(
        porcelain.contains("feature.txt"),
        "staged worktree change should survive the failed landing, got: {porcelain:?}"
    );
    assert_landing_dir_removed(&env.main_dir, &card_id);
}

#[tokio::test]
async fn clean_ticket_branch_with_no_new_commits_fails_clearly() {
    let env = setup_git(None).await;
    let s = &env.s;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "No commits work",
        "Forgets to commit anything in the worktree",
    )
    .await;
    // The reconcile gate keeps zero-commit work out of Review, so
    // reach Review manually to exercise landing's own preflight.
    drive_to_review_manually(s, &env.project_id, &card_id).await;
    let main_head_before = git_head(&env.main_dir);

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);

    let _failed = poll_landing_status(s, &card_id, "failed").await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "review",
        "no-commits landing failure should leave the card in Review"
    );
    assert_eq!(git_head(&env.main_dir), main_head_before, "main untouched");

    let bodies = coordinator_comment_bodies(&list_comments_ok(s, &card_id).await);
    assert!(
        bodies.contains("no commits ahead") && bodies.contains("merge-base"),
        "failure comment should explain the branch has no commits ahead of its merge-base, got: {bodies}"
    );
}

#[tokio::test]
async fn conflict_failure_lists_files_and_agents_policy() {
    // OPENCO-33 shape: a real but trivial content conflict; the
    // AGENTS.md conflict-policy text must surface in the failure
    // comment alongside the conflicted file list.
    let policy = "union-additive keep both sides additions";
    let agents = agents_md_with("merge", "true", policy);
    let env = setup_git_with_agents(None, Some(&agents)).await;
    let s = &env.s;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Conflicting CSS work",
        "Changes base.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;

    write_and_commit(&env.main_dir, "base.txt", "main version\n", "main advance");
    write_and_commit(
        &env.worktree,
        "base.txt",
        "ticket version\n",
        "ticket change",
    );
    let main_head_before = git_head(&env.main_dir);

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);

    let _failed = poll_landing_status(s, &card_id, "failed").await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "review",
        "conflict landing failure should leave the card in Review"
    );
    assert_eq!(git_head(&env.main_dir), main_head_before, "main untouched");

    let bodies = coordinator_comment_bodies(&list_comments_ok(s, &card_id).await);
    assert!(
        bodies.contains("conflict") && bodies.contains("base.txt"),
        "failure comment should name the conflict and the conflicted file, got: {bodies}"
    );
    assert!(
        bodies.contains(policy),
        "failure comment should quote the AGENTS.md conflict-policy {policy:?}, got: {bodies}"
    );
    assert_landing_dir_removed(&env.main_dir, &card_id);
}

#[tokio::test]
async fn main_agents_md_is_authoritative_over_ticket_worktree_copy() {
    // Main says the gate is `exit 7`; the ticket branch tries to
    // relax its own gate to `true`. Main's copy must win: a ticket
    // cannot rewrite the rules for landing itself.
    let agents = agents_md_with("merge", "exit 7", "union for additive changes");
    let env = setup_git_with_agents(Some("true"), Some(&agents)).await;
    let s = &env.s;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Self-relaxing gate work",
        "Adds feature.txt and edits AGENTS.md in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;

    std::fs::write(env.worktree.join("feature.txt"), "hello\n").expect("write feature.txt");
    std::fs::write(
        env.worktree.join("AGENTS.md"),
        agents_md_with("merge", "true", "union for additive changes"),
    )
    .expect("rewrite worktree AGENTS.md");
    git_ok(&env.worktree, &["add", "feature.txt"]);
    git_ok(&env.worktree, &["add", "AGENTS.md"]);
    git_ok(
        &env.worktree,
        &["commit", "-m", "feature plus relaxed gate"],
    );
    let main_head_before = git_head(&env.main_dir);

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);

    let _failed = poll_landing_status(s, &card_id, "failed").await;
    assert_eq!(git_head(&env.main_dir), main_head_before, "main untouched");

    let bodies = coordinator_comment_bodies(&list_comments_ok(s, &card_id).await);
    assert!(
        bodies.contains("exit 7"),
        "landing must follow the MAIN checkout's AGENTS.md test-command (exit 7), got: {bodies}"
    );
    let main_agents = env.main_dir.join("AGENTS.md");
    assert!(
        bodies.contains(&main_agents.display().to_string()),
        "outcome comment should name the authoritative main-checkout AGENTS.md path {}, got: {bodies}",
        main_agents.display()
    );
}

// ---------------------------------------------------------------------------
// 9. Local `.opencode/landing.md` + inference + ask-the-user (this ticket)
//
// Contract under test: discovery precedence is
//   1. local `.opencode/landing.md` in the MAIN checkout only,
//   2. structured AGENTS.md `## Landing` section (unchanged),
//   3. inferred plan from the whole AGENTS.md when confident,
//   4. ask the user (landing_status="needs-input" + card comment +
//      `POST /api/cards/{id}/landing-choice`) when not confident.
// Inferred/user-chosen plans are persisted to the main checkout's
// `.opencode/landing.md` only — never the ticket worktree, never
// committed as part of the landed branch.
// ---------------------------------------------------------------------------

async fn landing_choice(s: &Setup, card_id: &str, payload: &Value) -> (StatusCode, Value) {
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/landing-choice"),
        payload,
        Some(&s.cookie),
    )
    .await;
    (status, body)
}

fn write_file(dir: &Path, rel: &str, content: &str) {
    let path = dir.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("parent dir should be creatable");
    }
    std::fs::write(&path, content)
        .unwrap_or_else(|err| panic!("should write {rel} in {}: {err}", dir.display()));
}

fn local_landing_path(main_dir: &Path) -> PathBuf {
    main_dir.join(".opencode").join("landing.md")
}

#[tokio::test]
async fn modv_style_agents_without_landing_heading_infers_rebase_ff_and_persists_local() {
    // RED reproducer for the motivating modV case: clear Commands /
    // releasing guidance, no `## Landing` heading at all. Approval
    // used to fail at discover-landing-instructions; it must now
    // infer rebase+ff (not a naive merge default) + the test gate,
    // land linearly, and persist the plan locally in main only.
    let agents = "# modV-like project\n\n## Commands\n\
        - Run `make engine-test` before landing.\n\n\
        ## Releasing\n\
        Land by rebase and fast-forward, never a merge commit.\n";
    let env = setup_git_with_agents(None, Some(agents)).await;
    let s = &env.s;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "modV style work",
        "Adds feature.txt and a Makefile in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");
    write_and_commit(
        &env.worktree,
        "Makefile",
        "engine-test:\n\t@true\n",
        "add Makefile",
    );
    let main_head_before = git_head(&env.main_dir);

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);

    let landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "done",
        "inferred rebase-ff card should be in Done"
    );
    assert_ne!(
        git_head(&env.main_dir),
        main_head_before,
        "main should have moved (rebased commits fast-forwarded)"
    );
    assert_eq!(
        landed["landing_commit"],
        json!(git_head(&env.main_dir)),
        "landing_commit should be the new main HEAD, got: {landed}"
    );
    let merges = git_ok(&env.main_dir, &["log", "--merges", "--format=%s"]);
    assert!(
        !merges.contains("land ticket"),
        "rebase-ff landing must not create a merge commit, merges: {merges:?}"
    );
    let parents = git_ok(&env.main_dir, &["rev-list", "--parents", "-n", "1", "HEAD"]);
    assert_eq!(
        parents.split_whitespace().count(),
        2,
        "rebased HEAD should have exactly one parent (linear history), got: {parents:?}"
    );
    assert!(
        env.main_dir.join("feature.txt").exists(),
        "main should contain the landed feature.txt"
    );

    // Persisted locally in main only, not committed, not in the ticket.
    let local = local_landing_path(&env.main_dir);
    let content = std::fs::read_to_string(&local).unwrap_or_else(|err| {
        panic!(
            "main local landing file should exist at {}: {err}",
            local.display()
        )
    });
    assert!(
        content.contains("strategy: rebase-ff") && content.contains("make engine-test"),
        "persisted local landing should record the inferred plan, got: {content:?}"
    );
    assert!(
        !env.worktree.join(".opencode").join("landing.md").exists(),
        "local landing file must not be written in the ticket worktree"
    );
    let tracked = git_ok(&env.main_dir, &["ls-files", ".opencode/landing.md"]);
    assert!(
        tracked.is_empty(),
        "local landing file must not be committed/tracked, ls-files: {tracked:?}"
    );
    let porcelain = git_ok(&env.main_dir, &["status", "--porcelain"]);
    assert!(
        porcelain.contains(".opencode/"),
        "local landing file should be uncommitted local state in main, got: {porcelain:?}"
    );

    let bodies = coordinator_comment_bodies(&list_comments_ok(s, &card_id).await);
    assert!(
        bodies.contains("inferr")
            && bodies.contains("make engine-test")
            && bodies.contains("rebase"),
        "outcome comment should log the inference, its evidence and commands, got: {bodies}"
    );
    assert_landing_dir_removed(&env.main_dir, &card_id);
}

#[tokio::test]
async fn prose_only_landing_section_infers_merge_plan_and_persists_local() {
    // A prose-only `## Landing` section (no structured keys) with a
    // clear merge + test story elsewhere in AGENTS.md must infer
    // confidently instead of hard-failing.
    let agents = "# Test project\n\n## Landing\nLanding is automatic after approval.\n\n\
        ## Commands\n- Run `make test` before landing.\n\n\
        ## Workflow\nLand with a merge commit after the tests pass.\n";
    let env = setup_git_with_agents(None, Some(agents)).await;
    let s = &env.s;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Prose landing work",
        "Adds feature.txt and a Makefile in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");
    write_and_commit(
        &env.worktree,
        "Makefile",
        "test:\n\t@true\n",
        "add Makefile",
    );

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let _landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "done"
    );
    let merges = git_ok(&env.main_dir, &["log", "--merges", "--format=%s"]);
    assert!(
        merges.contains("land ticket"),
        "inferred merge landing should create the merge commit, merges: {merges:?}"
    );
    let content = std::fs::read_to_string(local_landing_path(&env.main_dir))
        .expect("inferred merge plan should persist a local landing file in main");
    assert!(
        content.contains("strategy: merge") && content.contains("make test"),
        "persisted local landing should record merge + make test, got: {content:?}"
    );
    assert!(
        !env.worktree.join(".opencode").join("landing.md").exists(),
        "local landing file must not be written in the ticket worktree"
    );
    let bodies = coordinator_comment_bodies(&list_comments_ok(s, &card_id).await);
    assert!(
        bodies.contains("inferr") && bodies.contains("make test"),
        "outcome comment should log the inferred plan, got: {bodies}"
    );
}

#[tokio::test]
async fn persist_inferred_landing_uses_host_file_write_api_main_only() {
    // Inference is confident (prose `make test` + explicit `merge commit`);
    // persisting the inferred plan must go through the host OpenCode
    // write API to main's `.opencode/landing.md` only — never the ticket
    // worktree and never the container filesystem directly.
    let agents = "# Test project\n\n## Landing\nLanding is automatic after approval.\n\n\
        ## Commands\n- Run `make test` before landing.\n\n\
        ## Workflow\nLand with a merge commit after the tests pass.\n";
    let env = setup_git_with_agents(None, Some(agents)).await;
    let s = &env.s;
    let main_dir_str = env.main_dir.display().to_string();
    let worktree_str = env.worktree.display().to_string();
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.host_file_reads.clear();
        st.host_file_writes.clear();
    }

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Host write inferred landing",
        "Adds feature.txt and Makefile in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");
    write_and_commit(
        &env.worktree,
        "Makefile",
        "test:\n\t@true\n",
        "add Makefile",
    );

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let _landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "done",
        "inferred merge landing should land into Done"
    );

    let writes = s
        .fake
        .lock()
        .expect("fake state lock")
        .host_file_writes
        .clone();
    let main_writes: Vec<&HostFileWrite> = writes
        .iter()
        .filter(|w| {
            w.location_dir == main_dir_str
                && w.path.trim_start_matches('/') == ".opencode/landing.md"
        })
        .collect();
    assert!(
        !main_writes.is_empty(),
        "inferred plan should be persisted through POST /api/experimental/fs/write to main's .opencode/landing.md (location {main_dir_str}); recorded host writes: {writes:?}"
    );
    let content = &main_writes[0].content;
    assert!(
        content.contains("strategy: merge") && content.contains("make test"),
        "host-written local landing file should record the inferred strategy and test command, got: {content:?}"
    );
    assert!(
        writes.iter().all(|w| w.location_dir != worktree_str),
        "no host file write may target the ticket worktree {worktree_str}, got: {writes:?}"
    );
}

#[tokio::test]
async fn local_opencode_landing_takes_precedence_over_agents_md() {
    // Main AGENTS.md would fail the gate (exit 7); the main checkout's
    // local `.opencode/landing.md` says `true` and must win.
    let agents = agents_md_with("merge", "exit 7", "union for additive changes");
    let env = setup_git_with_agents(None, Some(&agents)).await;
    let s = &env.s;
    write_file(
        &env.main_dir,
        ".opencode/landing.md",
        "# Landing\n- strategy: merge\n- test-command: true\n\
         - conflict-policy: union for additive changes\n",
    );

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Local landing precedence work",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let _landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "done",
        "local-config landing should succeed in Done"
    );
    let bodies = coordinator_comment_bodies(&list_comments_ok(s, &card_id).await);
    assert!(
        bodies.contains(".opencode/landing.md"),
        "outcome comment should name the local landing source, got: {bodies}"
    );
}

#[tokio::test]
async fn ticket_worktree_local_landing_cannot_override_main_config() {
    // The ticket branch commits its own `.opencode/landing.md`
    // (exit 9) trying to be the gate; main AGENTS.md (`true`) stays
    // authoritative because no main local file exists — the
    // worktree copy is never consulted for discovery.
    let agents = agents_md_with("merge", "true", "union for additive changes");
    let env = setup_git_with_agents(None, Some(&agents)).await;
    let s = &env.s;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Worktree local override attempt",
        "Adds feature.txt and its own local landing file in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");
    write_file(
        &env.worktree,
        ".opencode/landing.md",
        "- strategy: merge\n- test-command: exit 9\n",
    );
    git_ok(&env.worktree, &["add", ".opencode/landing.md"]);
    git_ok(&env.worktree, &["commit", "-m", "ticket local landing"]);

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let _landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "done",
        "main AGENTS.md gate (`true`) must win over the ticket-worktree local file (exit 9)"
    );
}

#[tokio::test]
async fn project_landing_settings_override_file_guidance_and_persist() {
    // AGENTS.md says merge with failing test `exit 7`; per-project board
    // settings say squash with `true` and must take precedence.
    let agents = agents_md_with("merge", "exit 7", "union for additive changes");
    let env = setup_git_with_agents(None, Some(&agents)).await;
    let s = &env.s;
    let saved = put_project_settings(
        s,
        &env.project_id,
        &json!({
            "landing": {
                "strategy": "squash",
                "test_commands": ["true"],
                "conflict_policy": "union for additive changes"
            }
        }),
    )
    .await;
    assert_eq!(saved["landing"]["strategy"], json!("squash"));

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Project-configured landing work",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let _landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "done",
        "project-settings landing should succeed"
    );
    let parents = git_ok(&env.main_dir, &["rev-list", "--parents", "-n", "1", "HEAD"]);
    assert_eq!(
        parents.split_whitespace().count(),
        2,
        "project landing settings squash should produce a single-parent commit, got: {parents:?}"
    );
    let merges = git_ok(&env.main_dir, &["log", "--merges", "--format=%s"]);
    assert!(
        !merges.contains("land ticket"),
        "squash configured in board settings must override AGENTS.md merge: {merges:?}"
    );
    let bodies = coordinator_comment_bodies(&list_comments_ok(s, &card_id).await);
    assert!(
        bodies.contains("project landing settings"),
        "outcome comment should name the project landing settings source, got: {bodies}"
    );
    let (status, _h, persisted) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/settings", env.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(persisted["landing"]["strategy"], json!("squash"));
}

#[tokio::test]
async fn project_landing_settings_can_allow_dirty_worktree() {
    let env = setup_git(None).await;
    let s = &env.s;
    let _ = put_project_settings(
        s,
        &env.project_id,
        &json!({
            "landing": {
                "strategy": "merge",
                "test_commands": ["true"],
                "require_clean_worktree": false
            }
        }),
    )
    .await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Dirty allowed landing work",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");
    std::fs::write(env.worktree.join("scratch.txt"), "uncommitted scratch\n")
        .expect("scratch.txt should be writable");

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let _landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "done",
        "require_clean_worktree=false should let landing proceed despite a dirty worktree"
    );
    assert!(env.main_dir.join("feature.txt").exists());
    assert!(
        !env.main_dir.join("scratch.txt").exists(),
        "uncommitted scratch file must not be merged into main"
    );
}

#[tokio::test]
async fn pre_landing_command_settings_defaults_patch_reset_and_validation() {
    let env = setup_git(None).await;
    let s = &env.s;
    let uri = format!("/api/projects/{}/settings", env.project_id);

    let (status, _h, defaults) = get_json(s.app.clone(), &uri, Some(&s.cookie)).await;
    assert_eq!(status, StatusCode::OK, "GET settings: {defaults}");
    assert_eq!(
        defaults["landing"]["pre_landing_command"],
        json!(""),
        "pre_landing_command should default to empty (no commands run), got: {defaults}"
    );

    let hook = "git pull --ff-only\necho prep-done";
    let saved = put_project_settings(
        s,
        &env.project_id,
        &json!({"landing": {"pre_landing_command": hook}}),
    )
    .await;
    assert_eq!(saved["landing"]["pre_landing_command"], json!(hook));

    // Partial PATCH of an unrelated landing field preserves the hook.
    let (status, _h, patched) = patch_json(
        s.app.clone(),
        &uri,
        &json!({"landing": {"test_commands": ["true"]}}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "PATCH settings: {patched}");
    assert_eq!(patched["landing"]["pre_landing_command"], json!(hook));
    assert_eq!(patched["landing"]["test_commands"], json!(["true"]));

    // Non-string values are rejected.
    let (status, _h, bad) = patch_json(
        s.app.clone(),
        &uri,
        &json!({"landing": {"pre_landing_command": 123}}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "numeric pre_landing_command should be rejected, got: {bad}"
    );

    // Empty string clears the hook.
    let (status, _h, cleared) = patch_json(
        s.app.clone(),
        &uri,
        &json!({"landing": {"pre_landing_command": ""}}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "PATCH clear hook: {cleared}");
    assert_eq!(cleared["landing"]["pre_landing_command"], json!(""));

    // Resetting the landing section clears the hook too.
    let _ = put_project_settings(
        s,
        &env.project_id,
        &json!({"landing": {"pre_landing_command": hook}}),
    )
    .await;
    let (status, _h, reset) = patch_json(
        s.app.clone(),
        &uri,
        &json!({"reset": ["landing"]}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "PATCH reset landing: {reset}");
    assert_eq!(reset["landing"]["pre_landing_command"], json!(""));
}

#[tokio::test]
async fn pre_landing_command_pulls_main_before_landing_uses_updated_head() {
    let env = setup_git(None).await;
    let s = &env.s;
    let root = env
        .main_dir
        .parent()
        .expect("main dir should have a parent")
        .to_path_buf();
    let bare = root.join("remote.git");
    git_ok(
        &env.main_dir,
        &["init", "--bare", &bare.display().to_string()],
    );
    git_ok(
        &env.main_dir,
        &["remote", "add", "origin", &bare.display().to_string()],
    );
    git_ok(&env.main_dir, &["push", "origin", "master"]);
    git_ok(
        &env.main_dir,
        &["branch", "--set-upstream-to=origin/master", "master"],
    );

    // A second clone advances upstream master beyond the main checkout.
    let publisher = root.join("publisher");
    git_ok(
        &env.main_dir,
        &[
            "clone",
            &bare.display().to_string(),
            &publisher.display().to_string(),
        ],
    );
    git_ok(&publisher, &["config", "user.email", "test@example.com"]);
    git_ok(&publisher, &["config", "user.name", "Test User"]);
    write_and_commit(
        &publisher,
        "upstream.txt",
        "from upstream\n",
        "upstream work",
    );
    git_ok(&publisher, &["push", "origin", "master"]);
    let upstream_head = git_head(&publisher);
    assert_ne!(
        upstream_head,
        git_head(&env.main_dir),
        "precondition: main checkout should be behind upstream"
    );

    let saved = put_project_settings(
        s,
        &env.project_id,
        &json!({"landing": {"pre_landing_command": "git pull --ff-only"}}),
    )
    .await;
    assert_eq!(
        saved["landing"]["pre_landing_command"],
        json!("git pull --ff-only")
    );

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Hook pulls main first",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let _landed = poll_landing_status(s, &card_id, "landed").await;

    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "done",
        "landing with a pulling pre-landing hook should succeed"
    );
    assert!(
        env.main_dir.join("upstream.txt").exists(),
        "hook should have pulled the upstream commit into the main checkout"
    );
    assert!(
        env.main_dir.join("feature.txt").exists(),
        "ticket work should land on top of the pulled main HEAD"
    );
    git_ok(
        &env.main_dir,
        &["merge-base", "--is-ancestor", &upstream_head, "HEAD"],
    );
    let bodies = coordinator_comment_bodies(&list_comments_ok(s, &card_id).await);
    assert!(
        bodies.contains("pre-landing-command") && bodies.contains("git pull --ff-only"),
        "outcome comment should record the pre-landing hook step and command, got: {bodies}"
    );
}

#[tokio::test]
async fn pre_landing_command_failure_aborts_landing_and_leaves_main_unchanged() {
    let env = setup_git(None).await;
    let s = &env.s;
    let head_before = git_head(&env.main_dir);
    let failing = "echo hook-stdout-marker; echo hook-stderr-marker >&2; exit 3";
    let _ = put_project_settings(
        s,
        &env.project_id,
        &json!({"landing": {"pre_landing_command": failing}}),
    )
    .await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Hook failure blocks landing",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let failed = poll_landing_status(s, &card_id, "failed").await;
    assert_eq!(
        failed["landing_status"],
        json!("failed"),
        "hook failure should leave the failed pill, got: {failed}"
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "review",
        "hook failure should leave the card in Review"
    );
    assert_eq!(
        git_head(&env.main_dir),
        head_before,
        "hook failure must abort before landing touches main HEAD"
    );
    assert!(
        !env.main_dir.join("feature.txt").exists(),
        "ticket work must not be merged when the hook fails"
    );
    let bodies = coordinator_comment_bodies(&list_comments_ok(s, &card_id).await);
    assert!(
        bodies.contains("pre-landing-command"),
        "failure comment should name the failing step, got: {bodies}"
    );
    assert!(
        bodies.contains(failing),
        "failure comment should name the hook command, got: {bodies}"
    );
    assert!(
        bodies.contains("exit") && bodies.contains('3'),
        "failure comment should name the exit status, got: {bodies}"
    );
    assert!(
        bodies.contains("hook-stderr-marker"),
        "failure comment should include the truncated output tail, got: {bodies}"
    );
}

#[tokio::test]
async fn pre_landing_command_runs_for_mark_done_only() {
    let env = setup_git(None).await;
    let s = &env.s;
    let head_before = git_head(&env.main_dir);
    let _ = put_project_settings(
        s,
        &env.project_id,
        &json!({
            "landing": {
                "strategy": "mark-done-only",
                "test_commands": ["true"],
                "pre_landing_command": "printf pre-landing-ran > pre-landing-marker.txt"
            }
        }),
    )
    .await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Hook runs before mark-done-only",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let _landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "done",
        "mark-done-only approval should complete"
    );
    assert_eq!(
        std::fs::read_to_string(env.main_dir.join("pre-landing-marker.txt"))
            .expect("hook marker should exist in the main checkout"),
        "pre-landing-ran",
        "the hook runs in the main checkout even for mark-done-only"
    );
    assert_eq!(
        git_head(&env.main_dir),
        head_before,
        "mark-done-only must not move main HEAD (the hook made no commit)"
    );
    let bodies = coordinator_comment_bodies(&list_comments_ok(s, &card_id).await);
    assert!(
        bodies.contains("pre-landing-command") && bodies.contains("mark-done-only"),
        "outcome comment should record both the hook and mark-done-only, got: {bodies}"
    );
}

#[tokio::test]
async fn pre_landing_command_is_skipped_without_worktree() {
    // Defined behavior: no worktree -> no landing job -> the hook does
    // not run; approval keeps its immediate Done behavior.
    let root = temp_project_root();
    let dir = root.join("manual");
    std::fs::create_dir_all(&dir).expect("manual project dir should be creatable");
    let dir = std::fs::canonicalize(&dir).expect("manual project dir should canonicalize");
    let worktree_dir = root.join("wt").join("task-work").display().to_string();
    let s = bootstrap(root, worktree_dir, None).await;
    let (status, _h, project) = post_json(
        s.app.clone(),
        "/api/projects",
        &json!({ "name": "Manual", "directory": dir.display().to_string() }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create manual project: {project}"
    );
    let project_id = project_id_of(&project);
    let _ = put_project_settings(
        &s,
        &project_id,
        &json!({"landing": {"pre_landing_command": "printf ran > hook-marker.txt"}}),
    )
    .await;

    let card = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &project_id,
        "No worktree hook work",
        "Approved without any worktree",
    )
    .await;
    let card_id = id_of(&card, "card");
    move_card_to_kind(&s, &project_id, &card_id, "review").await;

    let (status, _body) = approve_card(&s, &card_id).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "approve without a worktree should immediately succeed with 200"
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &project_id, &card_id).await,
        "done",
        "no-worktree approval should move straight to Done"
    );
    assert!(
        !dir.join("hook-marker.txt").exists(),
        "the pre-landing hook must not run when no landing job runs (no worktree)"
    );
}

#[tokio::test]
async fn structured_agents_landing_unchanged_and_writes_no_local_file() {
    // Precedence step 2 unchanged: with no local file, the structured
    // AGENTS.md section drives landing and nothing is persisted.
    let env = setup_git(None).await;
    let s = &env.s;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Structured landing work",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let _landed = poll_landing_status(s, &card_id, "landed").await;
    assert!(
        !local_landing_path(&env.main_dir).exists(),
        "structured AGENTS.md landing must not write a local landing file"
    );
}

#[tokio::test]
async fn conflicting_inferred_strategies_ask_user_and_choice_persists_locally() {
    let agents = "# Test project\n\n## Commands\n\
        - Run `make test` before landing.\n\n\
        ## Workflow\nLand with a merge commit after the tests pass.\n\
        Some teams prefer it when approval lands with a squash.\n";
    let env = setup_git_with_agents(None, Some(agents)).await;
    let s = &env.s;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Conflicting strategy work",
        "Adds feature.txt and a Makefile in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");
    write_and_commit(
        &env.worktree,
        "Makefile",
        "test:\n\t@true\n",
        "add Makefile",
    );
    let main_head_before = git_head(&env.main_dir);

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let _needs = poll_landing_status(s, &card_id, "needs-input").await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "review",
        "conflicting strategies must ask, leaving the card in Review"
    );
    assert_eq!(git_head(&env.main_dir), main_head_before, "main untouched");
    let bodies = coordinator_comment_bodies(&list_comments_ok(s, &card_id).await);
    assert!(
        bodies.contains("needs your decision") && bodies.contains("landing-choice"),
        "needs-input comment should ask and name the answer endpoint, got: {bodies}"
    );

    // The user answers: squash with `make test`.
    let (status, body) = landing_choice(
        s,
        &card_id,
        &json!({ "strategy": "squash", "test_commands": ["make test"] }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "landing-choice should start landing (202), got {status} body: {body}"
    );
    let _landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "done"
    );
    let parents = git_ok(&env.main_dir, &["rev-list", "--parents", "-n", "1", "HEAD"]);
    assert_eq!(
        parents.split_whitespace().count(),
        2,
        "user-chosen squash should have exactly one parent, got: {parents:?}"
    );
    let content = std::fs::read_to_string(local_landing_path(&env.main_dir))
        .expect("user choice should persist a local landing file in main");
    assert!(
        content.contains("strategy: squash") && content.contains("make test"),
        "persisted local landing should record the user's plan, got: {content:?}"
    );
    assert!(
        !env.worktree.join(".opencode").join("landing.md").exists(),
        "user-chosen local landing must not be written in the ticket worktree"
    );
}

#[tokio::test]
async fn repeated_approve_with_unchanged_needs_input_posts_once_and_is_not_sent_to_agent() {
    // MODV-4 regression: with unchanged (unconfident) guidance, every
    // Approve used to re-post the identical needs-input outcome
    // comment, marked sent_to_agent. The identical comment must be
    // posted once, and a landing outcome comment must not be marked
    // sent to the agent (it is a human decision prompt, not an agent
    // prompt — waking the session makes it promise a hand-landing
    // that Approve, which starts the board landing job, cannot trigger).
    let env = setup_git_with_agents(None, None).await;
    let s = &env.s;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Repeated needs-input work",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");
    let main_head_before = git_head(&env.main_dir);

    fn needs_input_comments(comments: &[Value]) -> Vec<&Value> {
        coordinator_comments(comments)
            .into_iter()
            .filter(|c| {
                c["body"]
                    .as_str()
                    .unwrap_or("")
                    .contains("Landing needs your decision")
            })
            .collect()
    }

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let _needs = poll_landing_status(s, &card_id, "needs-input").await;
    let comments1 = list_comments_ok(s, &card_id).await;
    let first = needs_input_comments(&comments1);
    assert_eq!(first.len(), 1, "first needs-input comment: {first:?}");
    assert_eq!(
        first[0]["sent_to_agent"],
        json!(false),
        "landing needs-input comment must not be sent_to_agent, got: {}",
        first[0]
    );
    assert!(
        first[0]["sent_at"].is_null(),
        "landing needs-input comment should have sent_at null, got: {}",
        first[0]
    );

    // Second Approve with unchanged evidence: still needs-input, but
    // no duplicate outcome comment.
    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let _needs = poll_landing_status(s, &card_id, "needs-input").await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "review",
        "repeated needs-input should leave the card in Review"
    );
    assert_eq!(git_head(&env.main_dir), main_head_before, "main untouched");
    let comments2 = list_comments_ok(s, &card_id).await;
    let second = needs_input_comments(&comments2);
    assert_eq!(
        second.len(),
        1,
        "identical needs-input evidence must post the outcome comment once, got: {second:?}"
    );
    assert_eq!(
        second[0]["sent_to_agent"],
        json!(false),
        "comment: {}",
        second[0]
    );
}

#[tokio::test]
async fn landing_choice_cancel_clears_needs_input_and_choice_requires_needs_input() {
    let env = setup_git_with_agents(None, None).await;
    let s = &env.s;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Cancel landing choice work",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");

    // A choice with nothing pending is a conflict.
    let (status, body) = landing_choice(
        s,
        &card_id,
        &json!({ "strategy": "merge", "test_commands": ["true"] }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "choice before needs-input should 409, got {status} body: {body}"
    );

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let _needs = poll_landing_status(s, &card_id, "needs-input").await;

    let (status, body) = landing_choice(s, &card_id, &json!({ "cancel": true })).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "cancel should succeed, got {status} body: {body}"
    );
    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert!(
        card["landing_status"].is_null(),
        "cancel should clear landing_status, got: {card}"
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "review",
        "cancelled card stays in Review"
    );
    assert!(
        !local_landing_path(&env.main_dir).exists(),
        "cancel must not persist a local landing file"
    );
}

// ---------------------------------------------------------------------------
// 10. First-run landing setup prompt (OPENCO-94)
// ---------------------------------------------------------------------------

const INFERRED_AGENTS_MD: &str = "# Test project\n\n\
Run `make test` before landing. Land with a squash merge.\n";

/// Unconfigured project whose landing plan is only inferable from prose
/// guidance (no structured AGENTS.md ## Landing section and no saved
/// settings/local landing file), with a real passing `make test` gate.
async fn setup_git_inferred() -> GitEnv {
    let env = setup_git_with_agents(None, Some(INFERRED_AGENTS_MD)).await;
    std::fs::write(env.main_dir.join("Makefile"), "test:\n\t@true\n").expect("write Makefile");
    git_commit_with_identity(&env.main_dir, &["add", "Makefile"]);
    git_commit_with_identity(&env.main_dir, &["commit", "-m", "add test target"]);
    env
}

async fn get_landing_setup(s: &Setup, project_id: &str) -> Value {
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/landing-setup"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET landing-setup should succeed, got status {status} body: {body}"
    );
    body
}

fn landing_setup_prompt_comments(comments: &[Value]) -> Vec<&Value> {
    coordinator_comments(comments)
        .into_iter()
        .filter(|c| {
            c["body"]
                .as_str()
                .unwrap_or("")
                .contains("Landing setup for this project (first approval)")
        })
        .collect()
}

#[tokio::test]
async fn first_approval_unconfigured_prompts_once_and_persists_acknowledgement() {
    let env = setup_git_inferred().await;
    let s = &env.s;

    // Unconfigured project (no saved settings, no local landing file,
    // no structured AGENTS.md ## Landing section) with inferred
    // discovered defaults.
    let setup = get_landing_setup(s, &env.project_id).await;
    assert_eq!(
        setup["landing_setup"]["prompt_required"],
        json!(true),
        "first approval should need the landing setup prompt: {setup}"
    );
    assert_eq!(
        setup["landing_setup"]["configured"],
        json!(false),
        "inferred plan is not explicit configuration: {setup}"
    );
    assert_eq!(
        setup["landing_setup"]["discovered"]["available"],
        json!(true),
        "inferred defaults should be discovered: {setup}"
    );
    assert_eq!(
        setup["landing_setup"]["discovered"]["strategy"],
        json!("squash"),
        "discovered strategy: {setup}"
    );

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "First-run landing prompt",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(landed["landing_status"], json!("landed"), "card: {landed}");

    // The first approval surfaced the setup prompt once, with the
    // discovered defaults and both options (configure settings or
    // proceed with discovered defaults), never sent to the agent.
    let comments = list_comments_ok(s, &card_id).await;
    let prompts = landing_setup_prompt_comments(&comments);
    assert_eq!(
        prompts.len(),
        1,
        "first approval should post exactly one landing setup prompt, got: {prompts:?}"
    );
    let prompt = prompts[0]["body"].as_str().unwrap_or("");
    for needle in [
        "merge|squash|rebase-ff|mark-done-only",
        "test_commands",
        "conflict_policy",
        "require_clean_worktree",
        "squash",
        "make test",
        "use_defaults",
        "/settings",
    ] {
        assert!(
            prompt.contains(needle),
            "landing setup prompt should contain {needle:?}, got:\n{prompt}"
        );
    }
    assert_eq!(
        prompts[0]["sent_to_agent"],
        json!(false),
        "setup prompt must not wake the ticket agent: {}",
        prompts[0]
    );

    // The acknowledgement is persisted; later approvals do not prompt.
    let after = get_landing_setup(s, &env.project_id).await;
    assert_eq!(
        after["landing_setup"]["acknowledged"],
        json!(true),
        "acknowledgement should persist after first approval: {after}"
    );
    assert_eq!(
        after["landing_setup"]["prompt_required"],
        json!(false),
        "no prompt should be required after acknowledgement: {after}"
    );

    // Remove the inferred local landing file written after the first
    // successful landing so the second approval can only rely on the
    // persisted acknowledgement (not the file).
    let local = local_landing_path(&env.main_dir);
    if local.exists() {
        std::fs::remove_file(&local).expect("remove local landing file");
    }

    let second_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Second landing after acknowledgement",
        "Adds second.txt in the worktree",
    )
    .await;
    // The test fake reuses one worktree path across cards, so reset it
    // onto a fresh ticket branch at the current main HEAD before
    // committing the second card's work.
    drive_to_review_manually(s, &env.project_id, &second_id).await;
    let second_branch = format!("board/{}", card_id8(&second_id));
    let main_head = git_head(&env.main_dir);
    git_ok(
        &env.worktree,
        &["checkout", "-B", &second_branch, &main_head],
    );
    write_and_commit(&env.worktree, "second.txt", "world\n", "add second");
    let (status, body) = approve_card(s, &second_id).await;
    assert_landing_started(status, &body, &second_id);
    let second_landed = poll_landing_status(s, &second_id, "landed").await;
    assert_eq!(
        second_landed["landing_status"],
        json!("landed"),
        "second card should land normally: {second_landed}"
    );
    let second_comments = list_comments_ok(s, &second_id).await;
    let second_prompts = landing_setup_prompt_comments(&second_comments);
    assert!(
        second_prompts.is_empty(),
        "later approvals must not re-prompt, got: {second_prompts:?}"
    );
}

#[tokio::test]
async fn configured_project_is_not_prompted_and_uses_saved_settings() {
    let env = setup_git_with_agents(None, None).await;
    let s = &env.s;

    let before = get_landing_setup(s, &env.project_id).await;
    assert_eq!(
        before["landing_setup"]["prompt_required"],
        json!(true),
        "unconfigured project starts needing setup: {before}"
    );

    // Save explicit landing settings via the project settings surface.
    let (status, _h, saved) = patch_json(
        s.app.clone(),
        &format!("/api/projects/{}/settings", env.project_id),
        &json!({
            "landing": {
                "strategy": "squash",
                "test_commands": ["true"],
                "conflict_policy": "additive changes resolve as a union",
                "require_clean_worktree": true,
                "require_commits_ahead": true
            }
        }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "saving project landing settings should succeed, got: {saved}"
    );
    assert_eq!(saved["landing"]["strategy"], json!("squash"), "{saved}");
    assert_eq!(saved["landing"]["configured"], json!(true), "{saved}");
    assert_eq!(
        saved["landing_setup"]["acknowledged"],
        json!(true),
        "{saved}"
    );
    assert_eq!(
        saved["landing_setup"]["prompt_required"],
        json!(false),
        "{saved}"
    );

    let after = get_landing_setup(s, &env.project_id).await;
    assert_eq!(
        after["landing_setup"]["prompt_required"],
        json!(false),
        "configured project must not be prompted: {after}"
    );
    assert_eq!(
        after["landing_setup"]["configured"],
        json!(true),
        "configured project: {after}"
    );

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Configured project landing",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");
    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(landed["landing_status"], json!("landed"), "card: {landed}");
    assert!(
        landed["landing_commit"]
            .as_str()
            .is_some_and(|c| c.len() >= 40),
        "landed card should record landing_commit: {landed}"
    );

    let comments = list_comments_ok(s, &card_id).await;
    assert!(
        landing_setup_prompt_comments(&comments).is_empty(),
        "already-configured project must not be prompted: {:?}",
        landing_setup_prompt_comments(&comments)
    );
    let bodies = coordinator_comment_bodies(&comments);
    assert!(
        bodies.contains("project landing settings") && bodies.contains("squash"),
        "landing should use saved project settings, got:\n{bodies}"
    );
}

#[tokio::test]
async fn use_discovered_defaults_persists_and_allows_landing_without_reprompt() {
    let env = setup_git_inferred().await;
    let s = &env.s;

    let (status, _h, acked) = post_json(
        s.app.clone(),
        &format!("/api/projects/{}/landing-setup", env.project_id),
        &json!({ "use_defaults": true }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "use_defaults acknowledgement should succeed, got: {acked}"
    );
    assert_eq!(
        acked["landing_setup"]["acknowledged"],
        json!(true),
        "use_defaults should persist acknowledgement: {acked}"
    );
    assert_eq!(
        acked["landing_setup"]["prompt_required"],
        json!(false),
        "no prompt after use_defaults: {acked}"
    );
    assert_eq!(
        acked["landing"]["configured"],
        json!(false),
        "use_defaults leaves plan discovery-driven: {acked}"
    );

    let status = get_landing_setup(s, &env.project_id).await;
    assert_eq!(
        status["landing_setup"]["prompt_required"],
        json!(false),
        "persisted use_defaults should not prompt: {status}"
    );

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Landing with acknowledged defaults",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");
    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(
        landed["landing_status"],
        json!("landed"),
        "acknowledged project should land with discovered defaults: {landed}"
    );
    let comments = list_comments_ok(s, &card_id).await;
    assert!(
        landing_setup_prompt_comments(&comments).is_empty(),
        "acknowledged project must not be prompted again: {:?}",
        landing_setup_prompt_comments(&comments)
    );
}

#[tokio::test]
async fn explicit_structured_landing_config_is_already_configured() {
    let env = setup_git(None).await;
    let s = &env.s;
    let setup = get_landing_setup(s, &env.project_id).await;
    assert_eq!(
        setup["landing_setup"]["configured"],
        json!(true),
        "structured AGENTS.md ## Landing is explicit configuration: {setup}"
    );
    assert_eq!(
        setup["landing_setup"]["prompt_required"],
        json!(false),
        "structured AGENTS.md landing plan must not be prompted: {setup}"
    );
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Structured configured project",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");
    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(landed["landing_status"], json!("landed"), "card: {landed}");
    let comments = list_comments_ok(s, &card_id).await;
    assert!(
        landing_setup_prompt_comments(&comments).is_empty(),
        "structured configured project must not be prompted: {:?}",
        landing_setup_prompt_comments(&comments)
    );
}

// ---------------------------------------------------------------------------
// 11. First-run workflow setup prompt when the first ticket goes Ready (OPENCO-93)
// ---------------------------------------------------------------------------

async fn get_workflow_setup(s: &Setup, project_id: &str) -> Value {
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/workflow-setup"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET workflow-setup should succeed, got status {status} body: {body}"
    );
    body
}

fn workflow_setup_prompt_comments(comments: &[Value]) -> Vec<&Value> {
    coordinator_comments(comments)
        .into_iter()
        .filter(|c| {
            c["body"]
                .as_str()
                .unwrap_or("")
                .contains("ticket workflow isn't configured yet")
        })
        .collect()
}

#[tokio::test]
async fn first_ready_unconfigured_prompts_once_and_use_defaults_persists() {
    let env = setup_git_with_agents(None, None).await;
    let s = &env.s;

    let setup = get_workflow_setup(s, &env.project_id).await;
    assert_eq!(
        setup["workflow_setup"]["prompt_required"],
        json!(true),
        "unconfigured project should need the workflow setup prompt: {setup}"
    );
    assert_eq!(
        setup["workflow_setup"]["configured"],
        json!(false),
        "unconfigured project must not be configured: {setup}"
    );

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "First workflow prompt",
        "First ready card in an unconfigured project",
    )
    .await;

    let comments = list_comments_ok(s, &card_id).await;
    let prompts = workflow_setup_prompt_comments(&comments);
    assert_eq!(
        prompts.len(),
        1,
        "first Ready card should post exactly one workflow setup prompt, got: {prompts:?}"
    );
    let body = prompts[0]["body"].as_str().unwrap_or("");
    for needle in [
        "ticket workflow isn't configured yet",
        "worktree",
        "branch",
        "commit",
        "landing",
        "strategy",
        "test command",
        "conflict policy",
        "use_defaults",
        "/settings",
        "pre_worktree_command",
    ] {
        assert!(
            body.contains(needle),
            "workflow setup prompt should contain {needle:?}, got:\n{body}"
        );
    }
    assert_eq!(
        prompts[0]["sent_to_agent"],
        json!(false),
        "workflow setup prompt must be human-facing: {}",
        prompts[0]
    );

    // Explicit "Use defaults" persists the acknowledgement and clears the prompt.
    let (status, _h, acked) = post_json(
        s.app.clone(),
        &format!("/api/projects/{}/workflow-setup", env.project_id),
        &json!({ "use_defaults": true }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "use_defaults acknowledgement should succeed, got: {acked}"
    );
    assert_eq!(
        acked["workflow_setup"]["acknowledged"],
        json!(true),
        "use_defaults should persist workflow acknowledgement: {acked}"
    );
    assert_eq!(
        acked["workflow_setup"]["prompt_required"],
        json!(false),
        "no prompt after use_defaults: {acked}"
    );

    // Dispatch proceeds normally after acknowledging defaults, and the
    // human-facing setup prompt is not folded into the agent prompt.
    let session_id = dispatch_pending(s, &env.project_id, &card_id).await;
    accept_pending(s, &env.project_id, &card_id).await;
    assert!(!session_id.is_empty());
    for body in prompt_bodies(&s.fake) {
        assert!(
            !body.contains("ticket workflow isn't configured yet"),
            "workflow setup prompt must not be sent to the ticket agent: {body}"
        );
    }

    // A subsequent Ready ticket in the same project does not re-prompt.
    let second_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Second workflow card",
        "Must not re-prompt",
    )
    .await;
    let second_comments = list_comments_ok(s, &second_id).await;
    assert!(
        workflow_setup_prompt_comments(&second_comments).is_empty(),
        "subsequent Ready cards must not re-prompt, got: {:?}",
        workflow_setup_prompt_comments(&second_comments)
    );
}

#[tokio::test]
async fn workflow_setup_configured_or_default_acknowledged_projects_not_prompted() {
    // Explicitly configured via project settings.
    let env = setup_git_with_agents(None, None).await;
    let s = &env.s;
    let saved = put_project_settings(
        s,
        &env.project_id,
        &json!({
            "ticket_start": {
                "worktree": "opencode",
                "branch": "ticket",
                "branch_template": "feature/{card_id8}",
                "prompt": "commit",
                "auto_finalize": "none"
            },
            "landing": {
                "strategy": "squash",
                "test_commands": ["true"],
                "conflict_policy": "additive changes resolve as a union"
            }
        }),
    )
    .await;
    assert_eq!(
        saved["workflow_setup"]["prompt_required"],
        json!(false),
        "configured project must not need workflow setup: {saved}"
    );
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Configured workflow card",
        "Settings already saved",
    )
    .await;
    assert!(
        workflow_setup_prompt_comments(&list_comments_ok(s, &card_id).await).is_empty(),
        "configured project must not be prompted"
    );

    // Explicitly default-acknowledged via the existing landing-setup surface.
    let ack_env = setup_git_with_agents(None, None).await;
    let (status, _h, body) = post_json(
        ack_env.s.app.clone(),
        &format!("/api/projects/{}/landing-setup", ack_env.project_id),
        &json!({ "use_defaults": true }),
        Some(&ack_env.s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "landing-setup defaults: {body}");
    let ack_card = create_ready_card(
        ack_env.s.app.clone(),
        &ack_env.s.cookie,
        &ack_env.project_id,
        "Acknowledged workflow card",
        "Defaults already acknowledged",
    )
    .await;
    let ack_comments = list_comments_ok(&ack_env.s, &ack_card).await;
    assert!(
        workflow_setup_prompt_comments(&ack_comments).is_empty(),
        "default-acknowledged project must not be prompted, got: {:?}",
        workflow_setup_prompt_comments(&ack_comments)
    );
}

// ---------------------------------------------------------------------------
// 12. Review workflow in first-run onboarding
// ---------------------------------------------------------------------------

fn review_setup_prompt_comments(comments: &[Value]) -> Vec<&Value> {
    coordinator_comments(comments)
        .into_iter()
        .filter(|c| {
            c["body"]
                .as_str()
                .unwrap_or("")
                .contains("review policy isn't configured yet")
        })
        .collect()
}

#[tokio::test]
async fn workflow_setup_includes_review_mode_and_defaults_record_human_review() {
    let env = setup_git_with_agents(None, None).await;
    let s = &env.s;

    let setup = get_workflow_setup(s, &env.project_id).await;
    assert_eq!(
        setup["workflow_setup"]["review"]["mode"],
        json!("human"),
        "default review mode should be human: {setup}"
    );
    assert_eq!(
        setup["workflow_setup"]["review_configured"],
        json!(false),
        "review should be unconfigured by default: {setup}"
    );
    assert_eq!(
        setup["workflow_setup"]["review_prompt_required"],
        json!(true),
        "unconfigured review should need its setup prompt: {setup}"
    );
    assert_eq!(
        setup["review_setup"]["prompt_required"],
        json!(true),
        "review_setup should report prompt_required: {setup}"
    );

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Review onboarding card",
        "First ready card should also surface review choices",
    )
    .await;
    let ready_comments = list_comments_ok(s, &card_id).await;
    let prompts = workflow_setup_prompt_comments(&ready_comments);
    assert_eq!(
        prompts.len(),
        1,
        "one workflow prompt expected: {prompts:?}"
    );
    let body = prompts[0]["body"].as_str().unwrap_or("");
    for needle in [
        "review",
        "human review",
        "AI review",
        "hybrid",
        "reviewer agent",
        "Use defaults (human review)",
    ] {
        assert!(
            body.contains(needle),
            "workflow setup prompt should contain {needle:?}, got:\n{body}"
        );
    }

    // Choosing defaults records human review as the acknowledged default.
    let (status, _h, acked) = post_json(
        s.app.clone(),
        &format!("/api/projects/{}/workflow-setup", env.project_id),
        &json!({ "use_defaults": true }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "use_defaults should succeed: {acked}"
    );
    assert_eq!(
        acked["workflow_setup"]["review"]["mode"],
        json!("human"),
        "defaults keep human review: {acked}"
    );
    assert_eq!(
        acked["workflow_setup"]["review_acknowledged"],
        json!(true),
        "defaults should acknowledge human review: {acked}"
    );
    assert_eq!(
        acked["workflow_setup"]["review_prompt_required"],
        json!(false),
        "no review prompt after defaults: {acked}"
    );
    let persisted = get_workflow_setup(s, &env.project_id).await;
    assert_eq!(
        persisted["workflow_setup"]["review_acknowledged"],
        json!(true),
        "review acknowledgement must persist: {persisted}"
    );

    // Choosing AI review via workflow-setup configures the review settings.
    let ai_env = setup_git_with_agents(None, None).await;
    let (status, _h, saved) = post_json(
        ai_env.s.app.clone(),
        &format!("/api/projects/{}/workflow-setup", ai_env.project_id),
        &json!({
            "review": {
                "mode": "ai",
                "reviewer_agent_slug": "reviewer",
                "reviewer_model": "provider/model",
                "request_changes": "agent",
                "auto_approve": true,
                "human_final_gate": false
            }
        }),
        Some(&ai_env.s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "AI review setup should succeed: {saved}"
    );
    assert_eq!(
        saved["review"]["mode"],
        json!("ai"),
        "AI review mode: {saved}"
    );
    assert_eq!(
        saved["review"]["reviewer_agent_slug"],
        json!("reviewer"),
        "reviewer agent slug: {saved}"
    );
    assert_eq!(
        saved["review"]["reviewer_model"],
        json!("provider/model"),
        "reviewer model: {saved}"
    );
    assert_eq!(
        saved["review_setup"]["configured"],
        json!(true),
        "AI review should count as configured: {saved}"
    );
    let persisted_ai = get_workflow_setup(&ai_env.s, &ai_env.project_id).await;
    assert_eq!(
        persisted_ai["review"]["mode"],
        json!("ai"),
        "AI review mode must persist: {persisted_ai}"
    );
    assert_eq!(
        persisted_ai["workflow_setup"]["review_prompt_required"],
        json!(false),
        "configured AI review must not prompt: {persisted_ai}"
    );
}

#[tokio::test]
async fn first_review_surfaces_review_setup_prompt_once() {
    let env = setup_git_with_agents(None, None).await;
    let s = &env.s;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "First review handoff",
        "Delivers work to Review for the first time",
    )
    .await;
    let session_id = dispatch_pending(s, &env.project_id, &card_id).await;
    accept_pending(s, &env.project_id, &card_id).await;
    finish_to_review(s, &env.project_id, &card_id, &session_id).await;

    let comments = list_comments_ok(s, &card_id).await;
    let prompts = review_setup_prompt_comments(&comments);
    assert_eq!(
        prompts.len(),
        1,
        "first Review handoff should post exactly one review setup prompt, got: {prompts:?}"
    );
    assert_eq!(
        prompts[0]["sent_to_agent"],
        json!(false),
        "review setup prompt must be human-facing, not sent to the agent: {}",
        prompts[0]
    );
    let body = prompts[0]["body"].as_str().unwrap_or("");
    for needle in [
        "human review",
        "AI review",
        "hybrid",
        "reviewer agent",
        "request-changes",
        "auto-approve",
        "human final gate",
        "Use defaults (human review)",
        "use_defaults",
    ] {
        assert!(
            body.contains(needle),
            "review setup prompt should contain {needle:?}, got:\n{body}"
        );
    }
    for prompt_body in prompt_bodies(&s.fake) {
        assert!(
            !prompt_body.contains("review policy isn't configured yet"),
            "review setup prompt must not be sent to the ticket agent: {prompt_body}"
        );
    }

    // A second card reaching Review in the same project never re-prompts.
    let second_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Second review handoff",
        "Must not re-prompt for review setup",
    )
    .await;
    move_card_to_kind(s, &env.project_id, &second_id, "review").await;
    assert!(
        review_setup_prompt_comments(&list_comments_ok(s, &second_id).await).is_empty(),
        "review setup must prompt only once per project"
    );

    // Explicit defaults persist the review acknowledgement.
    let (status, _h, acked) = post_json(
        s.app.clone(),
        &format!("/api/projects/{}/workflow-setup", env.project_id),
        &json!({ "use_defaults": true }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "review defaults should succeed: {acked}"
    );
    assert_eq!(
        acked["review_setup"]["acknowledged"],
        json!(true),
        "use defaults should acknowledge human review: {acked}"
    );
    let persisted = get_workflow_setup(s, &env.project_id).await;
    assert_eq!(
        persisted["review_setup"]["prompt_required"],
        json!(false),
        "acknowledged review must not prompt again: {persisted}"
    );
}

#[tokio::test]
async fn landing_agents_md_alone_does_not_skip_review_or_start_onboarding() {
    // DEFAULT_AGENTS_MD carries a structured ## Landing section, but the
    // project has no stored ticket-start or review policy: onboarding for
    // those sections must still prompt.
    let env = setup_git(None).await;
    let s = &env.s;

    let setup = get_workflow_setup(s, &env.project_id).await;
    assert_eq!(
        setup["workflow_setup"]["landing_configured"],
        json!(true),
        "AGENTS.md landing section should count as landing configured: {setup}"
    );
    assert_eq!(
        setup["workflow_setup"]["ticket_start_configured"],
        json!(false),
        "ticket-start should remain unconfigured: {setup}"
    );
    assert_eq!(
        setup["workflow_setup"]["review_configured"],
        json!(false),
        "review should remain unconfigured: {setup}"
    );
    assert_eq!(
        setup["workflow_setup"]["prompt_required"],
        json!(true),
        "landing config alone must not skip workflow onboarding: {setup}"
    );

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Landing-only configured card",
        "Should still get the first-run workflow prompt",
    )
    .await;
    assert_eq!(
        workflow_setup_prompt_comments(&list_comments_ok(s, &card_id).await).len(),
        1,
        "first Ready card should prompt despite AGENTS.md landing config"
    );
}

#[tokio::test]
async fn configured_ai_review_projects_not_prompted_at_first_review() {
    let env = setup_git_with_agents(None, None).await;
    let s = &env.s;

    let saved = put_project_settings(
        s,
        &env.project_id,
        &json!({
            "review": {
                "mode": "hybrid",
                "reviewer_agent_slug": "reviewer",
                "human_final_gate": true
            }
        }),
    )
    .await;
    assert_eq!(
        saved["review"]["mode"],
        json!("hybrid"),
        "hybrid review: {saved}"
    );
    assert_eq!(
        saved["review_setup"]["configured"],
        json!(true),
        "hybrid review should count as configured: {saved}"
    );
    assert_eq!(
        saved["review_setup"]["prompt_required"],
        json!(false),
        "configured review must not need a prompt: {saved}"
    );

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Configured review card",
        "Reaches Review with AI/hybrid review already configured",
    )
    .await;
    let session_id = dispatch_pending(s, &env.project_id, &card_id).await;
    accept_pending(s, &env.project_id, &card_id).await;
    finish_to_review(s, &env.project_id, &card_id, &session_id).await;
    assert!(
        review_setup_prompt_comments(&list_comments_ok(s, &card_id).await).is_empty(),
        "configured AI/hybrid review projects must not be prompted at first Review"
    );
}

// ---------------------------------------------------------------------------
// Landing/approval follow-ups: preview, post-landing hook, check working
// directory, PR-only/custom strategy, dirty-main tolerance options.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn landing_preview_describes_resolved_plan_without_side_effects() {
    let env = setup_git(None).await;
    let s = &env.s;
    let hook_pre = "printf pre > preview-pre-marker.txt";
    let hook_post = "printf post > preview-post-marker.txt";
    let _ = put_project_settings(
        s,
        &env.project_id,
        &json!({
            "landing": {
                "strategy": "squash",
                "test_commands": ["echo preview-test-command"],
                "conflict_policy": "union for additive changes",
                "require_clean_worktree": true,
                "require_commits_ahead": true,
                "pre_landing_command": hook_pre,
                "post_landing_command": hook_post,
                "test_working_directory": "checks",
                "dirty_main_policy": "stash"
            }
        }),
    )
    .await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Preview landing plan",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");
    let head_before = git_head(&env.main_dir);

    let (status, _h, preview) = get_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/landing-preview"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET landing preview should succeed, got: {preview}"
    );
    assert_eq!(preview["available"], json!(true), "preview: {preview}");
    assert_eq!(preview["strategy"], json!("squash"), "preview: {preview}");
    assert_eq!(
        preview["branch"],
        json!(format!("board/{}", card_id8(&card_id))),
        "preview should resolve the ticket branch, got: {preview}"
    );
    assert_eq!(preview["require_clean_worktree"], json!(true));
    assert_eq!(preview["require_commits_ahead"], json!(true));
    assert_eq!(preview["pre_landing_command"], json!(hook_pre));
    assert_eq!(preview["post_landing_command"], json!(hook_post));
    assert_eq!(
        preview["test_commands"],
        json!(["echo preview-test-command"])
    );
    assert_eq!(
        preview["effective_test_commands"],
        json!(["echo preview-test-command"])
    );
    assert_eq!(preview["test_working_directory"], json!("checks"));
    assert!(
        preview["test_working_directory_resolved"]
            .as_str()
            .is_some_and(|p| p.ends_with("/checks")),
        "preview should resolve relative test working directory against main, got: {preview}"
    );
    assert_eq!(preview["dirty_main_policy"], json!("stash"));
    assert_eq!(
        preview["conflict_policy"],
        json!("union for additive changes")
    );
    let steps = preview["steps"].as_array().expect("preview.steps array");
    assert!(
        steps.iter().any(|step| step
            .as_str()
            .is_some_and(|s| s.contains("pre-landing-command"))),
        "preview steps should include the pre-landing hook, got: {steps:?}"
    );
    assert!(
        steps
            .iter()
            .any(|step| step.as_str().is_some_and(|s| s.contains("test:"))),
        "preview steps should include the test gate, got: {steps:?}"
    );
    assert!(
        steps.iter().any(|step| step
            .as_str()
            .is_some_and(|s| s.contains("post-landing-command"))),
        "preview steps should include the post-landing hook, got: {steps:?}"
    );
    let commands = preview["commands"]
        .as_array()
        .expect("preview.commands array");
    assert!(
        commands.contains(&json!(hook_pre)),
        "preview commands: {commands:?}"
    );
    assert!(
        commands.contains(&json!("echo preview-test-command")),
        "preview commands: {commands:?}"
    );
    assert!(
        commands.contains(&json!(hook_post)),
        "preview commands: {commands:?}"
    );

    // Embedded preview in the card JSON is additive but deliberately null:
    // card/list serialization must not compute the preview inline (preview
    // host operations are only allowed via the explicit landing-preview
    // endpoint).
    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert!(
        card["landing_preview"].is_null(),
        "embedded card landing_preview must be null; card/list serialization must not \
         compute the landing preview inline (explicit GET preview is the lazy endpoint): {card}"
    );

    // Read-only preview: no side effects, no hooks, no landing started,
    // no local landing file written, main HEAD unchanged.
    assert_eq!(git_head(&env.main_dir), head_before);
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "review"
    );
    assert!(fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await["landing_status"].is_null());
    assert!(!env.main_dir.join("preview-pre-marker.txt").exists());
    assert!(!env.main_dir.join("preview-post-marker.txt").exists());
    assert!(!env.main_dir.join(".opencode").join("landing.md").exists());
}

/// Find one card's JSON object in a per-project board response
/// (`lists[].cards[]`) or an all-projects board response (`cards[]`).
fn serialized_card_in_board(board: &Value, card_id: &str) -> Value {
    if let Some(cards) = board["cards"].as_array() {
        if let Some(card) = cards
            .iter()
            .find(|card| card["id"].as_str() == Some(card_id))
        {
            return card.clone();
        }
    }
    for list in board["lists"].as_array().into_iter().flatten() {
        if let Some(cards) = list["cards"].as_array() {
            if let Some(card) = cards
                .iter()
                .find(|card| card["id"].as_str() == Some(card_id))
            {
                return card.clone();
            }
        }
    }
    panic!("card {card_id} should be present in board response: {board}");
}

#[tokio::test]
async fn card_serialization_does_not_run_landing_preview_and_preview_is_bounded_ephemeral() {
    // Card/list serialization is a hot path and must never trigger landing
    // preview host operations: `landing_preview` is additive but null there.
    // The explicit GET landing-preview endpoint computes it lazily using a
    // dedicated short-lived host session (never the card's implementer
    // session), with a short bounded host-operation timeout and cleanup.
    let env = setup_git(None).await;
    let s = &env.s;
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Lazy bounded preview work",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    let card_before = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    let implementer_session = card_before["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("dispatched card should have a session_id, got: {card_before}"))
        .to_owned();
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");
    let main_head_before = git_head(&env.main_dir);

    let prompts_before = prompt_targets(&s.fake).len();

    // 1. GET /api/cards/{id} must serialize landing_preview as null without
    // prompting any host session.
    let card_serialized = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert!(
        card_serialized["landing_preview"].is_null(),
        "GET card must serialize landing_preview as null (no inline preview host ops): \
         {card_serialized}"
    );
    assert_eq!(
        prompt_targets(&s.fake).len(),
        prompts_before,
        "GET card serialization must not prompt a host session for landing preview; new \
         prompts: {:?}",
        prompt_targets(&s.fake)
            .into_iter()
            .skip(prompts_before)
            .collect::<Vec<_>>()
    );

    // 2. Per-project board serialization must also leave landing_preview null.
    let board = get_board_ok(s.app.clone(), &s.cookie, &env.project_id).await;
    let board_card = serialized_card_in_board(&board, &card_id);
    assert!(
        board_card["landing_preview"].is_null(),
        "project board card serialization must leave landing_preview null: {board_card}"
    );
    assert_eq!(
        prompt_targets(&s.fake).len(),
        prompts_before,
        "GET project board must not prompt a host session for landing preview; new prompts: \
         {:?}",
        prompt_targets(&s.fake)
            .into_iter()
            .skip(prompts_before)
            .collect::<Vec<_>>()
    );

    // 3. All-projects board serialization is lazy too.
    let (status, _h, all_board) = get_json(s.app.clone(), "/api/board", Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET all-projects board should succeed, got: {all_board}"
    );
    let all_card = serialized_card_in_board(&all_board, &card_id);
    assert!(
        all_card["landing_preview"].is_null(),
        "all-projects board card serialization must leave landing_preview null: {all_card}"
    );
    assert_eq!(
        prompt_targets(&s.fake).len(),
        prompts_before,
        "GET all-projects board must not prompt a host session for landing preview; new \
         prompts: {:?}",
        prompt_targets(&s.fake)
            .into_iter()
            .skip(prompts_before)
            .collect::<Vec<_>>()
    );

    // 4. Explicit GET landing-preview computes lazily and uses a bounded,
    // dedicated short-lived host session instead of the implementer session.
    let sessions_before = fake_session_counter(&s.fake);
    let prompts_before_preview = prompt_targets(&s.fake).len();
    let host_op_shells_before = host_op_shell_targets(&s.fake).len();
    let (status, _h, preview) = get_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/landing-preview"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET landing preview should succeed, got: {preview}"
    );
    assert_eq!(
        preview["available"],
        json!(true),
        "preview should resolve the AGENTS.md landing plan, got: {preview}"
    );
    assert_eq!(
        preview["strategy"],
        json!("merge"),
        "preview should resolve the DEFAULT_AGENTS_MD merge strategy, got: {preview}"
    );

    let new_prompts: Vec<(String, String)> = prompt_targets(&s.fake)
        .into_iter()
        .skip(prompts_before_preview)
        .collect();
    assert!(
        new_prompts
            .iter()
            .all(|(_, text)| !text.contains("```board-host-operation")),
        "landing preview host operations must use the session shell API, not prompts: {new_prompts:?}"
    );
    let new_host_op_shells: Vec<(String, String)> = host_op_shell_targets(&s.fake)
        .into_iter()
        .skip(host_op_shells_before)
        .collect();
    assert!(
        !new_host_op_shells.is_empty(),
        "landing preview should execute its reads/facts through host-op shell commands"
    );
    for (session_id, command) in &new_host_op_shells {
        assert_ne!(
            session_id, &implementer_session,
            "landing preview host operations must never use the card's implementer session \
             ({implementer_session}); command: {command}"
        );
    }

    let sessions_after = fake_session_counter(&s.fake);
    assert!(
        sessions_after <= sessions_before + 1,
        "landing preview should create at most one dedicated short-lived host session (before \
         {sessions_before}, after {sessions_after})"
    );
    if sessions_after > sessions_before {
        let active = s.fake.lock().expect("fake state lock").active.clone();
        for n in (sessions_before + 1)..=sessions_after {
            let created = format!("ses_{n}");
            assert!(
                !active.contains(&created),
                "short-lived preview session {created} must be cleaned up after preview; active \
                 sessions: {active:?}"
            );
        }
    }
    assert_eq!(
        git_head(&env.main_dir),
        main_head_before,
        "landing preview must not mutate main HEAD"
    );

    // 5. Fetching the card after the lazy preview still serializes null and
    // does not add host-operation prompts.
    let prompts_before_refetch = prompt_targets(&s.fake).len();
    let card_after = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert!(
        card_after["landing_preview"].is_null(),
        "card landing_preview must stay null even after the lazy preview endpoint ran: \
         {card_after}"
    );
    assert_eq!(
        prompt_targets(&s.fake).len(),
        prompts_before_refetch,
        "refetching the card must not recompute the preview or prompt a host session; new \
         prompts: {:?}",
        prompt_targets(&s.fake)
            .into_iter()
            .skip(prompts_before_refetch)
            .collect::<Vec<_>>()
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "review",
        "preview must not change the card list"
    );
    assert!(fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await["landing_status"].is_null());
}

#[tokio::test]
async fn landing_preview_reads_agents_md_via_host_file_api_not_container_fs() {
    // The main checkout has an on-disk decoy AGENTS.md (merge / exit 7),
    // while the host OpenCode file API serves the authoritative
    // rebase-ff / true plan. Preview must read via the host API, never
    // the board container's filesystem, and must stay side-effect free.
    let decoy = agents_md_with("merge", "exit 7", "union for additive changes");
    let env = setup_git_with_agents(None, Some(&decoy)).await;
    let s = &env.s;
    let main_dir_str = env.main_dir.display().to_string();
    let host_agents = "# Test project\n\n## Landing\n\
        - strategy: rebase-ff\n\
        - test-command: true\n\
        - conflict-policy: union for additive changes\n";
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.host_file_overrides.clear();
        st.host_file_reads.clear();
        st.host_file_writes.clear();
        st.set_host_file_override(&main_dir_str, "AGENTS.md", host_agents);
    }

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Host file API preview",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;

    let (status, _h, preview) = get_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/landing-preview"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET landing preview should succeed, got: {preview}"
    );
    assert_eq!(
        preview["strategy"],
        json!("rebase-ff"),
        "preview should read the host-served AGENTS.md plan (rebase-ff), not the container-fs decoy (merge): {preview}"
    );
    assert_eq!(
        preview["effective_test_commands"],
        json!(["true"]),
        "preview should use the host-served AGENTS.md test-command (true), not the container-fs decoy (exit 7): {preview}"
    );

    let (reads, writes) = {
        let st = s.fake.lock().expect("fake state lock");
        (st.host_file_reads.clone(), st.host_file_writes.clone())
    };
    assert!(
        reads
            .iter()
            .any(|read| read.location_dir == main_dir_str && read.path == "AGENTS.md"),
        "preview should read AGENTS.md through GET /api/fs/read with the main directory {main_dir_str}; recorded host reads: {reads:?}"
    );
    assert!(
        writes.is_empty(),
        "preview must be side-effect free and perform no host file writes, got: {writes:?}"
    );
}

#[tokio::test]
async fn post_landing_command_settings_validation_and_landing_success() {
    let env = setup_git(None).await;
    let s = &env.s;
    let uri = format!("/api/projects/{}/settings", env.project_id);

    let (status, _h, defaults) = get_json(s.app.clone(), &uri, Some(&s.cookie)).await;
    assert_eq!(status, StatusCode::OK, "GET settings: {defaults}");
    assert_eq!(defaults["landing"]["post_landing_command"], json!(""));
    assert_eq!(defaults["landing"]["test_working_directory"], json!(""));
    assert_eq!(defaults["landing"]["dirty_main_policy"], json!("block"));
    assert_eq!(defaults["landing"]["auto_stash_dirty_main"], json!(false));
    assert_eq!(defaults["landing"]["auto_clean_dirty_main"], json!(false));

    let hook =
        "echo post-stdout-marker\necho post-stderr-marker >&2\nprintf post > post-marker.txt";
    let saved = put_project_settings(
        s,
        &env.project_id,
        &json!({"landing": {"post_landing_command": hook}}),
    )
    .await;
    assert_eq!(saved["landing"]["post_landing_command"], json!(hook));

    let (status, _h, patched) = patch_json(
        s.app.clone(),
        &uri,
        &json!({"landing": {"test_commands": ["true"]}}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "PATCH settings: {patched}");
    assert_eq!(patched["landing"]["post_landing_command"], json!(hook));

    let (status, _h, bad) = patch_json(
        s.app.clone(),
        &uri,
        &json!({"landing": {"post_landing_command": 123}}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "numeric post hook: {bad}");

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Post landing hook work",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let _landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "done"
    );
    assert!(
        env.main_dir.join("feature.txt").exists(),
        "ticket work should land in main"
    );
    assert_eq!(
        std::fs::read_to_string(env.main_dir.join("post-marker.txt"))
            .expect("post hook marker should exist in main"),
        "post"
    );
    let bodies = coordinator_comment_bodies(&list_comments_ok(s, &card_id).await);
    assert!(
        bodies.contains("post-landing-command")
            && bodies.contains("post-stdout-marker")
            && bodies.contains("post-stderr-marker"),
        "outcome comment should record the post hook and output tail, got: {bodies}"
    );

    // Clear and reset behavior.
    let (status, _h, cleared) = patch_json(
        s.app.clone(),
        &uri,
        &json!({"landing": {"post_landing_command": ""}}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "clear post hook: {cleared}");
    assert_eq!(cleared["landing"]["post_landing_command"], json!(""));
    let _ = put_project_settings(
        s,
        &env.project_id,
        &json!({"landing": {"post_landing_command": hook}}),
    )
    .await;
    let (status, _h, reset) = patch_json(
        s.app.clone(),
        &uri,
        &json!({"reset": ["landing"]}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "reset landing: {reset}");
    assert_eq!(reset["landing"]["post_landing_command"], json!(""));
}

#[tokio::test]
async fn post_landing_command_failure_is_logged_but_landing_stays_landed() {
    let env = setup_git(None).await;
    let s = &env.s;
    let failing = "echo post-failure-marker >&2; exit 6";
    let _ = put_project_settings(
        s,
        &env.project_id,
        &json!({"landing": {"post_landing_command": failing}}),
    )
    .await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Post hook failure work",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(landed["landing_status"], json!("landed"));
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "done"
    );
    assert!(env.main_dir.join("feature.txt").exists());
    let bodies = coordinator_comment_bodies(&list_comments_ok(s, &card_id).await);
    assert!(
        bodies.contains("post-landing-command")
            && bodies.contains("post-failure-marker")
            && bodies.contains("6"),
        "failure should be logged with command output and exit status, got: {bodies}"
    );
    assert!(
        bodies.contains("Landing") || bodies.contains("Landed"),
        "landing outcome comment should still report the landing, got: {bodies}"
    );
}

#[tokio::test]
async fn test_working_directory_runs_checks_outside_landing_worktree() {
    let env = setup_git(None).await;
    let s = &env.s;
    std::fs::create_dir_all(env.main_dir.join("checks")).expect("checks dir");
    let _ = put_project_settings(
        s,
        &env.project_id,
        &json!({
            "landing": {
                "strategy": "merge",
                "test_commands": ["printf ran > ran-in-working-dir.txt"],
                "test_working_directory": "checks"
            }
        }),
    )
    .await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Custom working dir landing",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let _landed = poll_landing_status(s, &card_id, "landed").await;
    let marker = env.main_dir.join("checks").join("ran-in-working-dir.txt");
    assert_eq!(
        std::fs::read_to_string(&marker).unwrap_or_default(),
        "ran",
        "test command should run in the configured relative working directory under main"
    );
    assert!(
        env.main_dir.join("feature.txt").exists(),
        "ticket work should still land after the test passes"
    );
    let bodies = coordinator_comment_bodies(&list_comments_ok(s, &card_id).await);
    assert!(
        bodies.contains("test_working_directory") || bodies.contains("checks"),
        "outcome comment should log the configured working directory, got: {bodies}"
    );
}

#[tokio::test]
async fn dirty_main_policy_stash_lands_and_preserves_overlapping_work_in_stash() {
    let env = setup_git(None).await;
    let s = &env.s;
    write_and_commit(
        &env.main_dir,
        "unrelated.txt",
        "original unrelated\n",
        "add unrelated",
    );
    let _ = put_project_settings(
        s,
        &env.project_id,
        &json!({
            "landing": {
                "strategy": "merge",
                "test_commands": ["true"],
                "dirty_main_policy": "stash"
            }
        }),
    )
    .await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Dirty main stash landing",
        "Changes base.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(
        &env.worktree,
        "base.txt",
        "ticket version\n",
        "ticket change",
    );
    std::fs::write(env.main_dir.join("base.txt"), "main dirty overlap\n").expect("dirty base");
    std::fs::write(env.main_dir.join("unrelated.txt"), "main dirty unrelated\n")
        .expect("dirty unrelated");

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let _landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "done"
    );
    assert_eq!(
        std::fs::read_to_string(env.main_dir.join("base.txt")).expect("base.txt"),
        "ticket version\n",
        "ticket version should be landed in main after stashing the overlapping dirty file"
    );
    assert_eq!(
        std::fs::read_to_string(env.main_dir.join("unrelated.txt")).expect("unrelated.txt"),
        "main dirty unrelated\n",
        "unrelated dirty file must remain untouched"
    );
    let stashes = git_ok(&env.main_dir, &["stash", "list"]);
    assert!(
        stashes.contains("board landing auto-stash") && stashes.contains(&card_id8(&card_id)),
        "overlapping dirty work should be preserved in an auto-stash, got: {stashes:?}"
    );
    let stashed_files = git_ok(
        &env.main_dir,
        &["stash", "show", "--name-only", "stash@{0}"],
    );
    assert!(
        stashed_files.contains("base.txt"),
        "stash should contain base.txt: {stashed_files:?}"
    );
    assert!(
        !stashed_files.contains("unrelated.txt"),
        "unrelated dirty file should not be stashed: {stashed_files:?}"
    );
    let bodies = coordinator_comment_bodies(&list_comments_ok(s, &card_id).await);
    assert!(
        bodies.contains("auto-stash") || bodies.contains("dirty-main"),
        "outcome comment should record the dirty-main stash step, got: {bodies}"
    );
}

#[tokio::test]
async fn dirty_main_policy_clean_discards_only_overlapping_dirty_files() {
    let env = setup_git(None).await;
    let s = &env.s;
    write_and_commit(
        &env.main_dir,
        "unrelated.txt",
        "original unrelated\n",
        "add unrelated",
    );
    let _ = put_project_settings(
        s,
        &env.project_id,
        &json!({
            "landing": {
                "strategy": "merge",
                "test_commands": ["true"],
                "dirty_main_policy": "clean"
            }
        }),
    )
    .await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Dirty main clean landing",
        "Changes base.txt and adds feature.txt",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(
        &env.worktree,
        "base.txt",
        "ticket base\n",
        "ticket base change",
    );
    write_and_commit(
        &env.worktree,
        "feature.txt",
        "ticket feature\n",
        "add feature",
    );
    std::fs::write(env.main_dir.join("base.txt"), "discard me\n").expect("dirty base");
    std::fs::write(env.main_dir.join("feature.txt"), "discard me too\n")
        .expect("untracked feature");
    std::fs::write(env.main_dir.join("unrelated.txt"), "keep me\n").expect("dirty unrelated");

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let _landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "done"
    );
    assert_eq!(
        std::fs::read_to_string(env.main_dir.join("base.txt")).expect("base.txt"),
        "ticket base\n"
    );
    assert_eq!(
        std::fs::read_to_string(env.main_dir.join("feature.txt")).expect("feature.txt"),
        "ticket feature\n"
    );
    assert_eq!(
        std::fs::read_to_string(env.main_dir.join("unrelated.txt")).expect("unrelated.txt"),
        "keep me\n",
        "unrelated dirty file must survive auto-clean"
    );
    let bodies = coordinator_comment_bodies(&list_comments_ok(s, &card_id).await);
    assert!(
        bodies.contains("dirty-main") || bodies.contains("auto-clean"),
        "outcome comment should record the dirty-main clean step, got: {bodies}"
    );
}

#[tokio::test]
async fn custom_strategy_runs_command_sequence_without_merging_and_supports_post_hook() {
    let env = setup_git(None).await;
    let s = &env.s;
    let head_before = git_head(&env.main_dir);
    let _ = put_project_settings(
        s,
        &env.project_id,
        &json!({
            "landing": {
                "strategy": "custom",
                "test_commands": ["exit 9"],
                "custom_command": "printf '%s:%s\\n' \"$BOARD_CARD_ID\" \"$BOARD_LANDING_BRANCH\" >> custom-events.txt\necho custom-output-marker",
                "post_landing_command": "echo post >> custom-events.txt"
            }
        }),
    )
    .await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Custom strategy landing",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(
        landed["landing_branch"],
        json!(format!("board/{}", card_id8(&card_id)))
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "done"
    );
    assert_eq!(
        git_head(&env.main_dir),
        head_before,
        "custom strategy must not merge into main"
    );
    assert!(!env.main_dir.join("feature.txt").exists());
    let events = std::fs::read_to_string(env.main_dir.join("custom-events.txt"))
        .expect("custom and post commands should write events");
    assert_eq!(
        events,
        format!("{}:board/{}\npost\n", card_id, card_id8(&card_id)),
        "custom command should receive card env vars and run before the post hook"
    );
    let bodies = coordinator_comment_bodies(&list_comments_ok(s, &card_id).await);
    assert!(
        bodies.contains("custom-output-marker"),
        "custom output should be logged: {bodies}"
    );
    assert!(
        bodies.contains("custom") && bodies.contains("exit 9"),
        "built-in test command should be reported as skipped for custom strategy: {bodies}"
    );
}

#[tokio::test]
async fn custom_strategy_failure_is_reported_and_safely_retryable() {
    let env = setup_git(None).await;
    let s = &env.s;
    let head_before = git_head(&env.main_dir);
    let _ = put_project_settings(
        s,
        &env.project_id,
        &json!({
            "landing": {
                "strategy": "custom",
                "custom_command": "if [ ! -f allow-custom.txt ]; then echo custom-failure-marker >&2; exit 5; fi\necho custom-ran >> custom-log.txt"
            }
        }),
    )
    .await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Custom strategy retry",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let failed = poll_landing_status(s, &card_id, "failed").await;
    assert_eq!(failed["landing_status"], json!("failed"));
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "review"
    );
    assert_eq!(git_head(&env.main_dir), head_before);
    let bodies = coordinator_comment_bodies(&list_comments_ok(s, &card_id).await);
    assert!(
        bodies.contains("custom-landing") || bodies.contains("custom-command"),
        "failure should name the custom landing step: {bodies}"
    );
    assert!(
        bodies.contains("custom-failure-marker") && bodies.contains("5"),
        "failure should include output tail and exit status: {bodies}"
    );

    // Fix the precondition and retry: succeeds once, no duplicate side effect.
    std::fs::write(env.main_dir.join("allow-custom.txt"), "ok\n").expect("allow file");
    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let _landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "done"
    );
    assert_eq!(
        std::fs::read_to_string(env.main_dir.join("custom-log.txt")).unwrap_or_default(),
        "custom-ran\n"
    );
}

#[tokio::test]
async fn pr_only_strategy_runs_configured_pr_command() {
    let env = setup_git(None).await;
    let s = &env.s;
    let head_before = git_head(&env.main_dir);
    let _ = put_project_settings(
        s,
        &env.project_id,
        &json!({
            "landing": {
                "strategy": "pr-only",
                "pr_command": "printf 'pr:%s\\n' \"$BOARD_LANDING_BRANCH\" > pr-marker.txt\necho pr-output-marker"
            }
        }),
    )
    .await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "PR-only landing",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let _landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "done"
    );
    assert_eq!(
        git_head(&env.main_dir),
        head_before,
        "pr-only must not merge main"
    );
    assert_eq!(
        std::fs::read_to_string(env.main_dir.join("pr-marker.txt")).unwrap_or_default(),
        format!("pr:board/{}\n", card_id8(&card_id))
    );
    let bodies = coordinator_comment_bodies(&list_comments_ok(s, &card_id).await);
    assert!(
        bodies.contains("pr-only") && bodies.contains("pr-output-marker"),
        "outcome should name the strategy and log PR command output: {bodies}"
    );
    let preview = {
        let (status, _h, body) = get_json(
            s.app.clone(),
            &format!("/api/cards/{card_id}/landing-preview"),
            Some(&s.cookie),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        body
    };
    assert_eq!(preview["strategy"], json!("pr-only"));
    assert!(preview["effective_custom_command"]
        .as_str()
        .is_some_and(|s| s.contains("pr-marker.txt")));
}

#[tokio::test]
async fn dirty_main_policy_settings_aliases_and_validation() {
    let env = setup_git(None).await;
    let s = &env.s;
    let uri = format!("/api/projects/{}/settings", env.project_id);

    let saved = put_project_settings(
        s,
        &env.project_id,
        &json!({"landing": {"auto_stash_dirty_main": true}}),
    )
    .await;
    assert_eq!(saved["landing"]["dirty_main_policy"], json!("stash"));
    assert_eq!(saved["landing"]["auto_stash_dirty_main"], json!(true));

    let saved = put_project_settings(
        s,
        &env.project_id,
        &json!({"landing": {"auto_clean_dirty_main": true}}),
    )
    .await;
    assert_eq!(saved["landing"]["dirty_main_policy"], json!("clean"));
    assert_eq!(saved["landing"]["auto_clean_dirty_main"], json!(true));

    let (status, _h, bad) = patch_json(
        s.app.clone(),
        &uri,
        &json!({"landing": {"dirty_main_policy": "explode"}}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "unknown policy should be rejected: {bad}"
    );

    let (status, _h, cleared) = patch_json(
        s.app.clone(),
        &uri,
        &json!({"landing": {"dirty_main_policy": "block", "test_working_directory": "main"}}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "set block/main: {cleared}");
    assert_eq!(cleared["landing"]["dirty_main_policy"], json!("block"));
    assert_eq!(cleared["landing"]["test_working_directory"], json!("main"));
}

// ---------------------------------------------------------------------------
// Landing context env vars for shell hooks: BOARD_LANDING_COMMIT and
// BOARD_LANDING_STRATEGY must be exposed to the post-landing hook and to
// the custom / pr-only landing commands, in addition to the existing
// BOARD_CARD_ID / BOARD_LANDING_BRANCH / BOARD_MAIN_DIR / ... vars.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn post_landing_env_exposes_landing_commit_and_strategy() {
    // Default fixture AGENTS.md resolves to the `merge` strategy; only the
    // post-landing hook is configured via project settings, so the hook
    // must see the *resolved* strategy (`merge`) and the landed commit
    // (the new main HEAD after the merge fast-forward).
    let env = setup_git(None).await;
    let s = &env.s;
    let _ = put_project_settings(
        s,
        &env.project_id,
        &json!({"landing": {"post_landing_command": "printf '%s|%s' \"$BOARD_LANDING_STRATEGY\" \"$BOARD_LANDING_COMMIT\" > post-env.txt"}}),
    )
    .await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Post landing env work",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "done",
        "merge landing should complete"
    );

    let landed_commit = git_head(&env.main_dir);
    assert_eq!(
        landed["landing_commit"],
        json!(landed_commit),
        "merge landing_commit should be the new main HEAD, got: {landed}"
    );
    let marker = std::fs::read_to_string(env.main_dir.join("post-env.txt"))
        .expect("post-landing hook should write its env marker in main");
    assert_eq!(
        marker,
        format!("merge|{landed_commit}"),
        "post-landing hook env should expose BOARD_LANDING_STRATEGY=merge and \
         BOARD_LANDING_COMMIT=<landed commit>"
    );
}

#[tokio::test]
async fn mark_done_only_post_landing_env_exposes_strategy_and_ticket_commit() {
    // mark-done-only is resolved from AGENTS.md (not project landing
    // settings): the post hook must still see strategy `mark-done-only`
    // and BOARD_LANDING_COMMIT = the ticket HEAD (the recorded
    // landing_commit), with main HEAD unchanged.
    let agents = agents_md_with("mark-done-only", "true", "union for additive changes");
    let env = setup_git_with_agents(None, Some(&agents)).await;
    let s = &env.s;
    let _ = put_project_settings(
        s,
        &env.project_id,
        &json!({"landing": {"post_landing_command": "printf '%s|%s' \"$BOARD_LANDING_STRATEGY\" \"$BOARD_LANDING_COMMIT\" > post-env.txt"}}),
    )
    .await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Mark done only post env work",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");
    let ticket_head = git_head(&env.worktree);
    let main_head_before = git_head(&env.main_dir);

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "done",
        "mark-done-only landing should complete"
    );
    assert_eq!(
        landed["landing_commit"],
        json!(ticket_head),
        "mark-done-only landing_commit should be the ticket HEAD, got: {landed}"
    );
    assert_eq!(
        git_head(&env.main_dir),
        main_head_before,
        "mark-done-only must not move main HEAD"
    );
    let marker = std::fs::read_to_string(env.main_dir.join("post-env.txt"))
        .expect("post-landing hook should write its env marker in main");
    assert_eq!(
        marker,
        format!("mark-done-only|{ticket_head}"),
        "post-landing hook env should expose BOARD_LANDING_STRATEGY=mark-done-only \
         and BOARD_LANDING_COMMIT=<ticket HEAD>"
    );
}

#[tokio::test]
async fn custom_landing_command_env_exposes_strategy_and_commit() {
    // The custom landing command itself (not just the post hook) must
    // receive BOARD_LANDING_STRATEGY=custom and BOARD_LANDING_COMMIT =
    // the ticket HEAD / recorded landing commit.
    let env = setup_git(None).await;
    let s = &env.s;
    let _ = put_project_settings(
        s,
        &env.project_id,
        &json!({
            "landing": {
                "strategy": "custom",
                "custom_command": "printf '%s|%s' \"$BOARD_LANDING_STRATEGY\" \"$BOARD_LANDING_COMMIT\" > custom-env.txt"
            }
        }),
    )
    .await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Custom landing env work",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");
    let ticket_head = git_head(&env.worktree);
    let main_head_before = git_head(&env.main_dir);

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "done",
        "custom landing should complete"
    );
    assert_eq!(
        landed["landing_commit"],
        json!(ticket_head),
        "custom landing_commit should be the ticket HEAD, got: {landed}"
    );
    assert_eq!(
        git_head(&env.main_dir),
        main_head_before,
        "custom strategy must not merge into main"
    );
    let marker = std::fs::read_to_string(env.main_dir.join("custom-env.txt"))
        .expect("custom landing command should write its env marker in main");
    assert_eq!(
        marker,
        format!("custom|{ticket_head}"),
        "custom landing command env should expose BOARD_LANDING_STRATEGY=custom \
         and BOARD_LANDING_COMMIT=<ticket HEAD>"
    );
}

#[tokio::test]
async fn pr_only_landing_command_env_exposes_strategy_and_commit() {
    // Same contract as the custom command, via `pr_command`/`pr-only`:
    // BOARD_LANDING_STRATEGY=pr-only and BOARD_LANDING_COMMIT = ticket HEAD.
    let env = setup_git(None).await;
    let s = &env.s;
    let _ = put_project_settings(
        s,
        &env.project_id,
        &json!({
            "landing": {
                "strategy": "pr-only",
                "pr_command": "printf '%s|%s' \"$BOARD_LANDING_STRATEGY\" \"$BOARD_LANDING_COMMIT\" > pr-env.txt"
            }
        }),
    )
    .await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "PR-only landing env work",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");
    let ticket_head = git_head(&env.worktree);
    let main_head_before = git_head(&env.main_dir);

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "done",
        "pr-only landing should complete"
    );
    assert_eq!(
        landed["landing_commit"],
        json!(ticket_head),
        "pr-only landing_commit should be the ticket HEAD, got: {landed}"
    );
    assert_eq!(
        git_head(&env.main_dir),
        main_head_before,
        "pr-only must not merge into main"
    );
    let marker = std::fs::read_to_string(env.main_dir.join("pr-env.txt"))
        .expect("pr-only landing command should write its env marker in main");
    assert_eq!(
        marker,
        format!("pr-only|{ticket_head}"),
        "pr-only landing command env should expose BOARD_LANDING_STRATEGY=pr-only \
         and BOARD_LANDING_COMMIT=<ticket HEAD>"
    );
}

// ---------------------------------------------------------------------------
// Post-landing OpenCode agent follow-up (`landing.post_landing_prompt` /
// `landing.post_landing_session`): after a successful landing (and after
// `post_landing_command`), an opt-in prompt is sent via the host OpenCode
// service — by default continuing the card's existing implementation
// session, or, with explicit `post_landing_session: "fresh"`, via a new
// session. The prompt carries the card + landing context and a fresh
// card-scoped board token minted after the Done-time revocation. Failure
// is non-fatal (the landing stays landed/Done) and never silently falls
// back to a new session when `existing` is configured.
// ---------------------------------------------------------------------------

const POST_LANDING_FOLLOW_UP: &str = "Push the landed main branch to origin and \
watch the GitHub Actions release run to completion; comment the outcome on this card.";

fn fake_session_counter(fake: &Arc<Mutex<FakeState>>) -> u32 {
    fake.lock().expect("fake state lock").session_counter
}

/// `(session_id, prompt_text)` for every prompt the board posted to the
/// fake OpenCode, parsed from the recorded `POST /api/session/{id}/prompt`
/// calls.
fn prompt_targets(fake: &Arc<Mutex<FakeState>>) -> Vec<(String, String)> {
    let calls = fake.lock().expect("fake state lock").calls.clone();
    let mut out = Vec::new();
    for call in &calls {
        let Some(rest) = call.strip_prefix("POST /api/session/") else {
            continue;
        };
        let Some((session_id, raw)) = rest.split_once("/prompt ") else {
            continue;
        };
        let text = serde_json::from_str::<Value>(raw.trim())
            .ok()
            .and_then(|value| value.get("text").and_then(Value::as_str).map(str::to_owned))
            .unwrap_or_default();
        out.push((session_id.to_owned(), text));
    }
    out
}

/// `(session_id, command)` for every host-operation shell call issued
/// through the OpenCode session shell API (`board host-op ...`).
fn host_op_shell_targets(fake: &Arc<Mutex<FakeState>>) -> Vec<(String, String)> {
    let st = fake.lock().expect("fake state lock");
    st.shell_order
        .iter()
        .filter_map(|shell_id| st.shells.get(shell_id))
        .filter(|record| host_ops::parse_host_op_command(&record.command).is_some())
        .map(|record| (record.session_id.clone(), record.command.clone()))
        .collect()
}

/// Prompt targets excluding host workflow-command prompts (the landing
/// test gate / command hooks also prompt a host session).
fn non_workflow_prompt_targets(fake: &Arc<Mutex<FakeState>>) -> Vec<(String, String)> {
    prompt_targets(fake)
        .into_iter()
        .filter(|(_session_id, text)| !text.contains("```board-workflow"))
        .collect()
}

fn prompts_containing(fake: &Arc<Mutex<FakeState>>, needle: &str) -> Vec<(String, String)> {
    prompt_targets(fake)
        .into_iter()
        .filter(|(_session_id, text)| text.contains(needle))
        .collect()
}

/// Parse the fenced ```board-context JSON block from a prompt.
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

async fn request_bearer_json(
    app: Router,
    method: &str,
    uri: &str,
    token: &str,
    payload: Option<&Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"));
    if payload.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    let body = match payload {
        Some(payload) => {
            Body::from(serde_json::to_string(payload).expect("payload should serialize"))
        }
        None => Body::empty(),
    };
    let request = builder.body(body).expect("request should build");
    let (status, _headers, bytes) = send(app, request).await;
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

/// Assert the follow-up prompt carries every required context element and
/// return the board token from its board-context block.
#[allow(clippy::too_many_arguments)]
fn assert_post_landing_prompt_context(
    text: &str,
    card_id: &str,
    title: &str,
    project_id: &str,
    branch: &str,
    landing_commit: &str,
    strategy: &str,
    main_dir: &Path,
    follow_up: &str,
) -> String {
    for (label, needle) in [
        ("card id", card_id),
        ("card title", title),
        ("project id", project_id),
        ("ticket/landing branch", branch),
        ("full landing commit", landing_commit),
        ("landing strategy", strategy),
        ("configured follow-up prompt", follow_up),
    ] {
        assert!(
            text.contains(needle),
            "post-landing prompt should contain {label} {needle:?}, got:\n{text}"
        );
    }
    let main_dir_text = main_dir.display().to_string();
    assert!(
        text.contains(&main_dir_text),
        "post-landing prompt should contain the main checkout path {main_dir_text:?}, got:\n{text}"
    );
    let context = extract_board_context(text);
    assert_eq!(
        context["card_id"],
        json!(card_id),
        "board-context card_id: {context}"
    );
    assert_eq!(
        context["project_id"],
        json!(project_id),
        "board-context project_id: {context}"
    );
    let token = context["token"]
        .as_str()
        .unwrap_or_else(|| panic!("board-context should carry a token string, got: {context}"))
        .to_owned();
    assert!(
        !token.is_empty(),
        "board-context token should be non-empty: {context}"
    );
    token
}

/// The follow-up token must work for allowed card routes but must not
/// grant human-only approve.
async fn assert_follow_up_token_scoped(s: &Setup, card_id: &str, token: &str) {
    let (status, body) = request_bearer_json(
        s.app.clone(),
        "GET",
        &format!("/api/cards/{card_id}"),
        token,
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "follow-up token should be usable for GET card, got {status}: {body}"
    );
    let (status, body) = request_bearer_json(
        s.app.clone(),
        "POST",
        &format!("/api/cards/{card_id}/approve"),
        token,
        Some(&json!({})),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "follow-up token must not grant human-only approve, got {status}: {body}"
    );
}

async fn clear_card_session_id(s: &Setup, card_id: &str) {
    let pool = sqlx::SqlitePool::connect(&s.db_url)
        .await
        .expect("test pool should connect to the board db");
    sqlx::query("UPDATE cards SET session_id = NULL WHERE id = ?")
        .bind(card_id)
        .execute(&pool)
        .await
        .expect("clearing cards.session_id should succeed");
    pool.close().await;
}

#[tokio::test]
async fn post_landing_agent_settings_defaults_validation_and_reset() {
    let env = setup_git(None).await;
    let s = &env.s;
    let uri = format!("/api/projects/{}/settings", env.project_id);

    let (status, _h, defaults) = get_json(s.app.clone(), &uri, Some(&s.cookie)).await;
    assert_eq!(status, StatusCode::OK, "GET settings: {defaults}");
    assert_eq!(
        defaults["landing"]["post_landing_prompt"],
        json!(""),
        "post_landing_prompt should default to empty, got: {defaults}"
    );
    assert_eq!(
        defaults["landing"]["post_landing_session"],
        json!("existing"),
        "post_landing_session should default to \"existing\", got: {defaults}"
    );

    let saved = put_project_settings(
        s,
        &env.project_id,
        &json!({"landing": {
            "post_landing_prompt": POST_LANDING_FOLLOW_UP,
            "post_landing_session": "fresh"
        }}),
    )
    .await;
    assert_eq!(
        saved["landing"]["post_landing_prompt"],
        json!(POST_LANDING_FOLLOW_UP),
        "PUT should persist post_landing_prompt, got: {saved}"
    );
    assert_eq!(
        saved["landing"]["post_landing_session"],
        json!("fresh"),
        "PUT should persist post_landing_session=fresh, got: {saved}"
    );

    let (status, _h, patched) = patch_json(
        s.app.clone(),
        &uri,
        &json!({"landing": {"post_landing_session": "existing"}}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "PATCH settings: {patched}");
    assert_eq!(
        patched["landing"]["post_landing_prompt"],
        json!(POST_LANDING_FOLLOW_UP),
        "PATCH of post_landing_session must preserve post_landing_prompt, got: {patched}"
    );
    assert_eq!(
        patched["landing"]["post_landing_session"],
        json!("existing"),
        "PATCH should set post_landing_session=existing, got: {patched}"
    );

    let (status, _h, bad) = patch_json(
        s.app.clone(),
        &uri,
        &json!({"landing": {"post_landing_prompt": 123}}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "numeric post_landing_prompt should be rejected, got: {bad}"
    );

    let (status, _h, bad) = patch_json(
        s.app.clone(),
        &uri,
        &json!({"landing": {"post_landing_session": "banana"}}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "invalid post_landing_session value should be rejected, got: {bad}"
    );

    // Null / empty reset post_landing_session back to the default.
    let _ = put_project_settings(
        s,
        &env.project_id,
        &json!({"landing": {"post_landing_session": "fresh"}}),
    )
    .await;
    let (status, _h, nulled) = patch_json(
        s.app.clone(),
        &uri,
        &json!({"landing": {"post_landing_session": null}}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "null post_landing_session: {nulled}"
    );
    assert_eq!(
        nulled["landing"]["post_landing_session"],
        json!("existing"),
        "null post_landing_session should reset to existing, got: {nulled}"
    );
    let _ = put_project_settings(
        s,
        &env.project_id,
        &json!({"landing": {"post_landing_session": "fresh"}}),
    )
    .await;
    let (status, _h, emptied) = patch_json(
        s.app.clone(),
        &uri,
        &json!({"landing": {"post_landing_session": ""}}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "empty post_landing_session: {emptied}"
    );
    assert_eq!(
        emptied["landing"]["post_landing_session"],
        json!("existing"),
        "empty post_landing_session should reset to existing, got: {emptied}"
    );

    // Resetting the whole landing section restores both defaults.
    let _ = put_project_settings(
        s,
        &env.project_id,
        &json!({"landing": {
            "post_landing_prompt": POST_LANDING_FOLLOW_UP,
            "post_landing_session": "fresh"
        }}),
    )
    .await;
    let (status, _h, reset) = patch_json(
        s.app.clone(),
        &uri,
        &json!({"reset": ["landing"]}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "reset landing: {reset}");
    assert_eq!(
        reset["landing"]["post_landing_prompt"],
        json!(""),
        "reset landing should restore post_landing_prompt default, got: {reset}"
    );
    assert_eq!(
        reset["landing"]["post_landing_session"],
        json!("existing"),
        "reset landing should restore post_landing_session default, got: {reset}"
    );
}

#[tokio::test]
async fn post_landing_agent_preview_exposes_prompt_session_and_step() {
    let env = setup_git(None).await;
    let s = &env.s;
    let _ = put_project_settings(
        s,
        &env.project_id,
        &json!({"landing": {
            "post_landing_prompt": POST_LANDING_FOLLOW_UP,
            "post_landing_session": "fresh"
        }}),
    )
    .await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Post landing agent preview work",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    let card_before = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    let implementer_session = card_before["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("dispatched card should have a session_id, got: {card_before}"))
        .to_owned();
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");
    let head_before = git_head(&env.main_dir);
    let sessions_before = fake_session_counter(&s.fake);
    let prompts_before_preview = prompt_targets(&s.fake).len();
    let host_op_shells_before = host_op_shell_targets(&s.fake).len();

    let (status, _h, preview) = get_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/landing-preview"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET landing preview should succeed, got: {preview}"
    );
    assert_eq!(
        preview["post_landing_prompt"],
        json!(POST_LANDING_FOLLOW_UP),
        "preview should expose post_landing_prompt, got: {preview}"
    );
    assert_eq!(
        preview["post_landing_session"],
        json!("fresh"),
        "preview should expose post_landing_session, got: {preview}"
    );
    let steps = preview["steps"]
        .as_array()
        .unwrap_or_else(|| panic!("preview.steps should be an array, got: {preview}"));
    assert!(
        steps.iter().any(|step| step
            .as_str()
            .is_some_and(|text| text.contains("post-landing-agent"))),
        "preview steps should include a post-landing-agent step when configured, got: {steps:?}"
    );

    // Embedded preview in the card JSON is additive but must remain null;
    // card/list serialization never computes the preview inline.
    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert!(
        card["landing_preview"].is_null(),
        "embedded card landing_preview must be null (no inline preview host ops): {card}"
    );

    // Read-only preview: no landing started, main untouched, and the card's
    // implementer session is never targeted by preview host operations.
    // A single dedicated short-lived session may be created and must be
    // cleaned up afterwards.
    let new_prompts: Vec<(String, String)> = prompt_targets(&s.fake)
        .into_iter()
        .skip(prompts_before_preview)
        .collect();
    assert!(
        new_prompts
            .iter()
            .all(|(_, text)| !text.contains("```board-host-operation")),
        "landing preview host operations must use the session shell API, not prompts: {new_prompts:?}"
    );
    for (session_id, command) in host_op_shell_targets(&s.fake)
        .into_iter()
        .skip(host_op_shells_before)
    {
        assert_ne!(
            &session_id, &implementer_session,
            "landing preview host-op shell commands must never target the card's \
             implementer session ({implementer_session}); command: {command}"
        );
    }
    let sessions_after = fake_session_counter(&s.fake);
    assert!(
        sessions_after <= sessions_before + 1,
        "preview may create at most one dedicated short-lived host session (before \
         {sessions_before}, after {sessions_after})"
    );
    if sessions_after > sessions_before {
        let active = s.fake.lock().expect("fake state lock").active.clone();
        for n in (sessions_before + 1)..=sessions_after {
            let created = format!("ses_{n}");
            assert!(
                !active.contains(&created),
                "short-lived preview session {created} must be cleaned up after preview; active \
                 sessions: {active:?}"
            );
        }
    }
    assert_eq!(git_head(&env.main_dir), head_before);
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "review"
    );
    assert!(fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await["landing_status"].is_null());
}

#[tokio::test]
async fn post_landing_agent_existing_session_prompts_original_session_after_landing() {
    // Only post_landing_prompt is configured: the default target must be
    // the card's existing implementation session, never a new chat.
    let env = setup_git(None).await;
    let s = &env.s;
    let _ = put_project_settings(
        s,
        &env.project_id,
        &json!({"landing": {"post_landing_prompt": POST_LANDING_FOLLOW_UP}}),
    )
    .await;

    let title = "Post landing existing session work";
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        title,
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    let card_before = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    let original_session = card_before["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("dispatched card should have a session_id, got: {card_before}"))
        .to_owned();
    let sessions_before = fake_session_counter(&s.fake);
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "done",
        "landed card should be in Done"
    );
    let landing_commit = git_head(&env.main_dir);
    assert_eq!(
        landed["landing_commit"],
        json!(landing_commit),
        "landing_commit should be the new main HEAD, got: {landed}"
    );

    assert_eq!(
        fake_session_counter(&s.fake),
        sessions_before,
        "existing-session follow-up must not create a new OpenCode session"
    );
    let follow_ups = prompts_containing(&s.fake, POST_LANDING_FOLLOW_UP);
    assert_eq!(
        follow_ups.len(),
        1,
        "exactly one post-landing follow-up prompt should be sent, got: {follow_ups:?}"
    );
    assert_eq!(
        follow_ups[0].0, original_session,
        "follow-up prompt must go to the card's existing implementation session"
    );
    let token = assert_post_landing_prompt_context(
        &follow_ups[0].1,
        &card_id,
        title,
        &env.project_id,
        &format!("board/{}", card_id8(&card_id)),
        &landing_commit,
        "merge",
        &env.main_dir,
        POST_LANDING_FOLLOW_UP,
    );
    assert_follow_up_token_scoped(s, &card_id, &token).await;

    let bodies = coordinator_comment_bodies(&list_comments_ok(s, &card_id).await);
    assert!(
        bodies.contains("post-landing-agent") && bodies.contains(&original_session),
        "outcome comment should contain a post-landing-agent step naming the existing session {original_session}, got: {bodies}"
    );
    assert!(
        bodies.to_lowercase().contains("existing"),
        "outcome comment should say the existing session was continued, got: {bodies}"
    );
}

#[tokio::test]
async fn post_landing_agent_fresh_session_opt_in_creates_new_session_and_prompts_it() {
    let env = setup_git(None).await;
    let s = &env.s;
    let _ = put_project_settings(
        s,
        &env.project_id,
        &json!({"landing": {
            "post_landing_prompt": POST_LANDING_FOLLOW_UP,
            "post_landing_session": "fresh"
        }}),
    )
    .await;

    let title = "Post landing fresh session work";
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        title,
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    let card_before = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    let original_session = card_before["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("dispatched card should have a session_id, got: {card_before}"))
        .to_owned();
    let sessions_before = fake_session_counter(&s.fake);
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "done",
        "landed card should be in Done"
    );
    let landing_commit = git_head(&env.main_dir);
    assert_eq!(
        landed["landing_commit"],
        json!(landing_commit),
        "landing_commit should be the new main HEAD, got: {landed}"
    );

    let sessions_after = fake_session_counter(&s.fake);
    assert_eq!(
        sessions_after,
        sessions_before + 1,
        "fresh-session opt-in should create exactly one new OpenCode session"
    );
    let fresh_session = format!("ses_{sessions_after}");
    assert_ne!(
        fresh_session, original_session,
        "fresh session must differ from the card's implementation session"
    );

    // The new session gets the card's agent (builtin build fallback here).
    let calls = s.fake.lock().expect("fake state lock").calls.clone();
    let agent_prefix = format!("POST /api/session/{fresh_session}/agent ");
    let agent_body = calls
        .iter()
        .find(|call| call.starts_with(&agent_prefix))
        .unwrap_or_else(|| {
            panic!("fresh session {fresh_session} should receive an /agent call, calls: {calls:?}")
        });
    let agent_body = agent_body.strip_prefix(&agent_prefix).unwrap_or_default();
    let agent_value: Value = serde_json::from_str(agent_body).unwrap_or_else(|err| {
        panic!("agent call body should be JSON ({err}), got: {agent_body:?}")
    });
    assert_eq!(
        agent_value["agent"],
        json!("build"),
        "fresh session should be assigned the card's agent (build fallback), got: {agent_value}"
    );

    let follow_ups = prompts_containing(&s.fake, POST_LANDING_FOLLOW_UP);
    assert_eq!(
        follow_ups.len(),
        1,
        "exactly one post-landing follow-up prompt should be sent, got: {follow_ups:?}"
    );
    assert_eq!(
        follow_ups[0].0, fresh_session,
        "follow-up prompt must go to the fresh session, not the card's implementation session"
    );
    let token = assert_post_landing_prompt_context(
        &follow_ups[0].1,
        &card_id,
        title,
        &env.project_id,
        &format!("board/{}", card_id8(&card_id)),
        &landing_commit,
        "merge",
        &env.main_dir,
        POST_LANDING_FOLLOW_UP,
    );
    assert_follow_up_token_scoped(s, &card_id, &token).await;

    let bodies = coordinator_comment_bodies(&list_comments_ok(s, &card_id).await);
    assert!(
        bodies.contains("post-landing-agent") && bodies.contains(&fresh_session),
        "outcome comment should contain a post-landing-agent step naming the fresh session {fresh_session}, got: {bodies}"
    );
    assert!(
        bodies.to_lowercase().contains("fresh"),
        "outcome comment should say a fresh session was used, got: {bodies}"
    );
}

#[tokio::test]
async fn post_landing_agent_existing_session_prompt_failure_is_nonfatal_and_never_fresh() {
    // The existing implementation session has ended: prompting it fails.
    // The landing must still succeed, no new session may be created, and
    // the outcome comment must log the failure with the remedy.
    let env = setup_git(None).await;
    let s = &env.s;
    let _ = put_project_settings(
        s,
        &env.project_id,
        &json!({"landing": {"post_landing_prompt": POST_LANDING_FOLLOW_UP}}),
    )
    .await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Post landing ended session work",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    let card_before = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    let original_session = card_before["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("dispatched card should have a session_id, got: {card_before}"))
        .to_owned();
    let sessions_before = fake_session_counter(&s.fake);
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.fail_prompt_session = Some(original_session.clone());
    }
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(landed["landing_status"], json!("landed"), "card: {landed}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "done",
        "prompt failure must not undo the completed landing"
    );
    let follow_ups = prompts_containing(&s.fake, POST_LANDING_FOLLOW_UP);
    assert!(
        follow_ups
            .iter()
            .all(|(session_id, _)| session_id == &original_session),
        "a failed existing-session prompt must never silently send the follow-up to a fresh session, got: {follow_ups:?}"
    );
    assert!(
        fake_session_counter(&s.fake) <= sessions_before + 1,
        "at most the host workflow fallback session may be created; a failed existing-session prompt must never silently create a fresh post-landing session"
    );

    let bodies = coordinator_comment_bodies(&list_comments_ok(s, &card_id).await);
    assert!(
        bodies.contains("post-landing-agent"),
        "outcome comment should log the post-landing-agent failure step, got: {bodies}"
    );
    assert!(
        bodies.contains(&original_session),
        "failure step should mention the session that could not be prompted ({original_session}), got: {bodies}"
    );
    let lowered = bodies.to_lowercase();
    assert!(
        lowered.contains("fresh") && bodies.contains("post_landing_session"),
        "failure step should name the remedy (`landing.post_landing_session` = `fresh`), got: {bodies}"
    );
}

#[tokio::test]
async fn post_landing_agent_missing_existing_session_is_nonfatal_and_never_fresh() {
    // The card has no implementation session at all (session_id cleared):
    // again the landing succeeds, no prompt is sent anywhere, no new
    // session is created, and the failure is logged with its remedy.
    let env = setup_git(None).await;
    let s = &env.s;
    let _ = put_project_settings(
        s,
        &env.project_id,
        &json!({"landing": {"post_landing_prompt": POST_LANDING_FOLLOW_UP}}),
    )
    .await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Post landing missing session work",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    let sessions_before = fake_session_counter(&s.fake);
    clear_card_session_id(s, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(landed["landing_status"], json!("landed"), "card: {landed}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "done",
        "missing session must not undo the completed landing"
    );
    assert!(
        fake_session_counter(&s.fake) <= sessions_before + 1,
        "at most the host workflow fallback session may be created; a missing existing session must never silently create a fresh post-landing session"
    );
    assert!(
        prompts_containing(&s.fake, POST_LANDING_FOLLOW_UP).is_empty(),
        "no follow-up prompt should be sent when the existing session is missing"
    );

    let bodies = coordinator_comment_bodies(&list_comments_ok(s, &card_id).await);
    assert!(
        bodies.contains("post-landing-agent"),
        "outcome comment should log the post-landing-agent failure step, got: {bodies}"
    );
    let lowered = bodies.to_lowercase();
    assert!(
        lowered.contains("missing")
            || lowered.contains("no session")
            || lowered.contains("session_id"),
        "failure step should explain the existing session is missing, got: {bodies}"
    );
    assert!(
        lowered.contains("fresh") && bodies.contains("post_landing_session"),
        "failure step should name the remedy (`landing.post_landing_session` = `fresh`), got: {bodies}"
    );
}

#[tokio::test]
async fn post_landing_agent_empty_prompt_leaves_default_behaviour_unchanged() {
    // No post_landing_prompt configured (the default): no agent
    // follow-up, no new session, no extra prompt, no step in the
    // outcome comment.
    let env = setup_git(None).await;
    let s = &env.s;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Post landing default behaviour work",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    let sessions_before = fake_session_counter(&s.fake);
    let prompts_before = non_workflow_prompt_targets(&s.fake).len();
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let _landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "done",
        "landed card should be in Done"
    );
    assert_eq!(
        fake_session_counter(&s.fake),
        sessions_before,
        "default behaviour must not create an OpenCode session after landing"
    );
    assert_eq!(
        non_workflow_prompt_targets(&s.fake).len(),
        prompts_before,
        "default behaviour must not send any post-landing agent prompt after landing"
    );
    let bodies = coordinator_comment_bodies(&list_comments_ok(s, &card_id).await);
    assert!(
        !bodies.contains("post-landing-agent"),
        "default outcome comment must not contain a post-landing-agent step, got: {bodies}"
    );
}

// ---------------------------------------------------------------------------
// 21. Legacy local `.opencode/landing.md` one-time import + host write parent
//     directory creation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn legacy_local_landing_plan_is_imported_once_and_becomes_canonical() {
    let env = setup_git(None).await;
    let s = &env.s;

    // No saved landing settings yet: discovery starts from the main
    // checkout's local `.opencode/landing.md`.
    let (status, _h, before) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/settings", env.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET settings before import: {before}"
    );
    assert_eq!(
        before["landing"]["configured"],
        json!(false),
        "project should start with no saved landing plan: {before}"
    );

    write_file(
        &env.main_dir,
        ".opencode/landing.md",
        "# Landing\n- strategy: squash\n- test-command: true\n- conflict-policy: legacy-union\n",
    );

    let card1 = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Legacy local landing import",
        "Adds feature1.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card1).await;
    write_and_commit(&env.worktree, "feature1.txt", "one\n", "add feature1");

    let (status, body) = approve_card(s, &card1).await;
    assert_landing_started(status, &body, &card1);
    let landed = poll_landing_status(s, &card1, "landed").await;
    assert_eq!(
        landed["landing_status"],
        json!("landed"),
        "card1 should land using the local plan: {landed}"
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card1).await,
        "done",
        "card1 should reach Done after landing"
    );

    // The legacy local plan is imported once into board project settings.
    let (status, _h, imported) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/settings", env.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET settings after import: {imported}"
    );
    assert_eq!(
        imported["landing"]["strategy"],
        json!("squash"),
        "legacy local landing strategy should be imported into project settings: {imported}"
    );
    assert_eq!(
        imported["landing"]["test_commands"],
        json!(["true"]),
        "legacy local landing test-command should be imported into project settings: {imported}"
    );
    assert_eq!(
        imported["landing"]["conflict_policy"],
        json!("legacy-union"),
        "legacy local landing conflict-policy should be imported into project settings: {imported}"
    );

    // The import must be observable in the outcome comment as a landing
    // step naming the local file and the destination project settings.
    let bodies1 = coordinator_comment_bodies(&list_comments_ok(s, &card1).await);
    assert!(
        bodies1.contains("import-local-landing")
            && bodies1.contains(".opencode/landing.md")
            && bodies1.contains("project landing settings"),
        "card1 outcome comment should log the one-time legacy import step (`import-local-landing`, `.opencode/landing.md`, `project landing settings`), got:\n{bodies1}"
    );

    // Change the local file to a plan that would fail (exit 9) and use a
    // merge strategy if the saved project settings were not canonical.
    write_file(
        &env.main_dir,
        ".opencode/landing.md",
        "# Landing\n- strategy: merge\n- test-command: exit 9\n- conflict-policy: changed-after-import\n",
    );

    let card2 = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Canonical imported landing settings",
        "Adds feature2.txt in the worktree",
    )
    .await;
    // The fake reuses one worktree path across cards, so reset it onto a
    // fresh ticket branch at the current main HEAD before committing.
    drive_to_review_manually(s, &env.project_id, &card2).await;
    let card2_branch = format!("board/{}", card_id8(&card2));
    let main_head = git_head(&env.main_dir);
    git_ok(
        &env.worktree,
        &["checkout", "-B", &card2_branch, &main_head],
    );
    write_and_commit(&env.worktree, "feature2.txt", "two\n", "add feature2");

    let (status, body) = approve_card(s, &card2).await;
    assert_landing_started(status, &body, &card2);
    let landed2 = poll_landing_status(s, &card2, "landed").await;
    assert_eq!(
        landed2["landing_status"],
        json!("landed"),
        "card2 should land via canonical saved project settings: {landed2}"
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card2).await,
        "done",
        "card2 should reach Done using the saved squash plan"
    );

    // Saved squash strategy still wins: single-parent commit, no merge.
    let parents = git_ok(&env.main_dir, &["rev-list", "--parents", "-n", "1", "HEAD"]);
    assert_eq!(
        parents.split_whitespace().count(),
        2,
        "saved squash setting should produce a single-parent commit for card2, got: {parents:?}"
    );
    let merges = git_ok(&env.main_dir, &["log", "--merges", "--format=%s"]);
    assert!(
        !merges.contains("land ticket"),
        "saved squash setting must not create a merge commit for card2, merges: {merges:?}"
    );

    let bodies2 = coordinator_comment_bodies(&list_comments_ok(s, &card2).await);
    assert!(
        !bodies2.contains("import-local-landing"),
        "one-time legacy import must not run again on card2, got:\n{bodies2}"
    );
    assert!(
        bodies2.contains("project landing settings"),
        "card2 outcome comment should name the canonical saved project landing settings source, got:\n{bodies2}"
    );

    for feature in ["feature1.txt", "feature2.txt"] {
        assert!(
            env.main_dir.join(feature).exists(),
            "main checkout should contain {feature} after both landings"
        );
    }

    let (status, _h, after) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/settings", env.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "GET settings after card2: {after}");
    assert_eq!(
        after["landing"]["strategy"],
        json!("squash"),
        "saved imported strategy should remain canonical: {after}"
    );
    assert_eq!(
        after["landing"]["test_commands"],
        json!(["true"]),
        "saved imported test_commands should remain canonical: {after}"
    );
    assert_eq!(
        after["landing"]["conflict_policy"],
        json!("legacy-union"),
        "saved imported conflict_policy should remain canonical: {after}"
    );
    assert_landing_dir_removed(&env.main_dir, &card1);
    assert_landing_dir_removed(&env.main_dir, &card2);
}

#[tokio::test]
async fn persist_local_landing_via_host_api_creates_missing_opencode_directory() {
    let env = setup_git_inferred().await;
    let s = &env.s;
    let main_dir_str = env.main_dir.display().to_string();
    let worktree_str = env.worktree.display().to_string();
    assert!(
        !env.main_dir.join(".opencode").exists(),
        "fixture must start without a main-checkout .opencode directory at {}",
        env.main_dir.display()
    );
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.host_file_reads.clear();
        st.host_file_writes.clear();
    }

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Host write creates missing .opencode",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let _landed = poll_landing_status(s, &card_id, "landed").await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "done",
        "inferred plan landing should reach Done"
    );

    // The host write API created the missing `.opencode` directory and the
    // inferred local landing file inside it.
    let local = local_landing_path(&env.main_dir);
    let content = std::fs::read_to_string(&local)
        .unwrap_or_else(|err| panic!("host write should create {}: {err}", local.display()));
    assert!(
        content.contains("strategy: squash") && content.contains("make test"),
        "host-written local landing file should record the inferred strategy and test command, got: {content:?}"
    );

    let writes = s
        .fake
        .lock()
        .expect("fake state lock")
        .host_file_writes
        .clone();
    let main_writes: Vec<&HostFileWrite> = writes
        .iter()
        .filter(|w| {
            w.location_dir == main_dir_str
                && w.path.trim_start_matches('/') == ".opencode/landing.md"
        })
        .collect();
    assert!(
        !main_writes.is_empty(),
        "inferred plan should be persisted through POST /api/experimental/fs/write to main's .opencode/landing.md (location {main_dir_str}); recorded host writes: {writes:?}"
    );
    assert!(
        !main_writes[0].parent_existed_before,
        "host write handler must observe that main's .opencode directory did not exist before the write (board must not pre-create it container-side); recorded write: {:?}",
        main_writes[0]
    );
    assert!(
        writes.iter().all(|w| w.location_dir != worktree_str),
        "no host file write may target the ticket worktree {worktree_str}, got: {writes:?}"
    );
}

// ---------------------------------------------------------------------------
// landing.send_to_agent_on_failure (card 45dac2f5)
//
// Default-off contract: a failing landing leaves an UNSENT human-facing
// comment and the card in Review with landing_status="failed". Opting in
// must deliver that failure to the card's existing implementer session with
// the same mechanics as the manual "Send to agent" path (fresh card-scoped
// token, board CLI section, comment marked sent, Review -> In Progress with
// review state cleared), while never auto-sending needs-input / success /
// non-fatal post-landing outcomes and never losing the comment when the card
// has no usable session.
// ---------------------------------------------------------------------------

fn landing_failure_comments(comments: &[Value]) -> Vec<&Value> {
    coordinator_comments(comments)
        .into_iter()
        .filter(|c| {
            c["body"]
                .as_str()
                .unwrap_or("")
                .contains("Landing failed at step")
        })
        .collect()
}

fn landing_needs_input_comments(comments: &[Value]) -> Vec<&Value> {
    coordinator_comments(comments)
        .into_iter()
        .filter(|c| {
            c["body"]
                .as_str()
                .unwrap_or("")
                .contains("Landing needs your decision")
        })
        .collect()
}

/// Find a boolean object field anywhere in a JSON value (the landing
// preview exposes landing settings both as a dedicated `landing_settings`
// object and, potentially, additively at the top level).
fn json_find_bool(value: &Value, key: &str) -> Option<bool> {
    match value {
        Value::Object(map) => {
            if let Some(found) = map.get(key).and_then(Value::as_bool) {
                return Some(found);
            }
            map.values().find_map(|nested| json_find_bool(nested, key))
        }
        Value::Array(items) => items.iter().find_map(|nested| json_find_bool(nested, key)),
        _ => None,
    }
}

/// Seed non-null review state so the auto-send path has something to clear.
async fn seed_card_review_state(s: &Setup, card_id: &str) {
    let pool = sqlx::SqlitePool::connect(&s.db_url)
        .await
        .expect("test pool should connect to the board db");
    sqlx::query(
        "UPDATE cards SET session_seen_active = 1, review_status = 'reviewing', \
         review_verdict = 'approve', review_feedback = 'earlier feedback', \
         review_error = 'earlier error' WHERE id = ?",
    )
    .bind(card_id)
    .execute(&pool)
    .await
    .expect("seeding review state should succeed");
    pool.close().await;
}

async fn card_review_fields(s: &Setup, card_id: &str) -> Value {
    let pool = sqlx::SqlitePool::connect(&s.db_url)
        .await
        .expect("test pool should connect to the board db");
    let row = sqlx::query(
        "SELECT session_seen_active, review_status, review_verdict, review_feedback, \
         review_error FROM cards WHERE id = ?",
    )
    .bind(card_id)
    .fetch_one(&pool)
    .await
    .expect("card row should exist");
    let fields = json!({
        "session_seen_active": row.get::<Option<i64>, _>("session_seen_active").unwrap_or(0),
        "review_status": row.get::<Option<String>, _>("review_status"),
        "review_verdict": row.get::<Option<String>, _>("review_verdict"),
        "review_feedback": row.get::<Option<String>, _>("review_feedback"),
        "review_error": row.get::<Option<String>, _>("review_error"),
    });
    pool.close().await;
    fields
}

/// Wait (briefly) for the card's list kind so a delayed auto-send does not
/// race the assertion; returns the last observed kind on timeout so the
/// caller's assertion reports the missing behaviour clearly.
async fn wait_for_card_kind(s: &Setup, project_id: &str, card_id: &str, want: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let kind = card_kind(s.app.clone(), &s.cookie, project_id, card_id).await;
        if kind == want || Instant::now() >= deadline {
            return kind;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
async fn landing_send_to_agent_on_failure_defaults_off() {
    let env = setup_git(None).await;
    let s = &env.s;
    let uri = format!("/api/projects/{}/settings", env.project_id);

    let (status, _h, settings) = get_json(s.app.clone(), &uri, Some(&s.cookie)).await;
    assert_eq!(status, StatusCode::OK, "GET settings: {settings}");
    assert_eq!(
        settings["landing"]["send_to_agent_on_failure"],
        json!(false),
        "landing.send_to_agent_on_failure must default to false so landing \
         failures stay human-facing; got landing: {}",
        settings["landing"]
    );
}

#[tokio::test]
async fn landing_send_to_agent_on_failure_settings_round_trip_and_aliases() {
    let env = setup_git(None).await;
    let s = &env.s;
    let uri = format!("/api/projects/{}/settings", env.project_id);

    let saved = put_project_settings(
        s,
        &env.project_id,
        &json!({"landing": {"send_to_agent_on_failure": true}}),
    )
    .await;
    assert_eq!(
        saved["landing"]["send_to_agent_on_failure"],
        json!(true),
        "PUT should persist send_to_agent_on_failure=true, got landing: {}",
        saved["landing"]
    );

    let (status, _h, fetched) = get_json(s.app.clone(), &uri, Some(&s.cookie)).await;
    assert_eq!(status, StatusCode::OK, "GET settings: {fetched}");
    assert_eq!(
        fetched["landing"]["send_to_agent_on_failure"],
        json!(true),
        "GET settings should round-trip the setting, got landing: {}",
        fetched["landing"]
    );

    // Kebab-case alias is accepted (same convention as the other landing
    // fields) and resets the canonical value to false.
    let (status, _h, aliased) = patch_json(
        s.app.clone(),
        &uri,
        &json!({"landing": {"send-to-agent-on-failure": false}}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "PATCH kebab-case alias: {aliased}");
    assert_eq!(
        aliased["landing"]["send_to_agent_on_failure"],
        json!(false),
        "KEBAB-CASE alias send-to-agent-on-failure should set the canonical \
         field to false, got landing: {}",
        aliased["landing"]
    );

    // Patching an unrelated landing field must preserve the value.
    let (status, _h, preserved) = patch_json(
        s.app.clone(),
        &uri,
        &json!({"landing": {"conflict_policy": "union for additive changes"}}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "PATCH unrelated landing field: {preserved}"
    );
    assert_eq!(
        preserved["landing"]["send_to_agent_on_failure"],
        json!(false),
        "PATCH of an unrelated landing field must preserve the setting, got landing: {}",
        preserved["landing"]
    );

    let _ = patch_json(
        s.app.clone(),
        &uri,
        &json!({"landing": {"send_to_agent_on_failure": true}}),
        Some(&s.cookie),
    )
    .await;

    // Landing setup JSON exposes the setting additively alongside the
    // discovered plan.
    let setup = get_landing_setup(s, &env.project_id).await;
    assert_eq!(
        setup["landing_setup"]["discovered"]["send_to_agent_on_failure"],
        json!(true),
        "landing setup JSON should expose send_to_agent_on_failure additively, \
         got: {setup}"
    );

    // Landing preview exposes it too (top-level or in landing_settings).
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Preview auto-send setting",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");
    let (status, _h, preview) = get_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/landing-preview"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "GET landing preview: {preview}");
    assert_eq!(
        json_find_bool(&preview, "send_to_agent_on_failure"),
        Some(true),
        "landing preview should expose send_to_agent_on_failure additively, got: {preview}"
    );
}

#[tokio::test]
async fn landing_send_to_agent_on_failure_default_off_keeps_failure_comment_unsent() {
    // With the default (off), a failing test gate must keep today's exact
    // behaviour: UNSENT human-facing comment, card left in Review with
    // landing_status="failed", and no prompt to the implementer session.
    let agents = agents_md_with("merge", "exit 7", "union for additive changes");
    let env = setup_git_with_agents(Some("true"), Some(&agents)).await;
    let s = &env.s;

    let (status, _h, settings) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/settings", env.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "GET settings: {settings}");
    assert_eq!(
        settings["landing"]["send_to_agent_on_failure"],
        json!(false),
        "the default must keep landing failures human-facing, got landing: {}",
        settings["landing"]
    );

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Failure stays human-facing",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let failed = poll_landing_status(s, &card_id, "failed").await;
    assert_eq!(failed["landing_status"], json!("failed"), "card: {failed}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "review",
        "a default (auto-send off) landing failure must leave the card in Review"
    );

    let comments = list_comments_ok(s, &card_id).await;
    let failures = landing_failure_comments(&comments);
    assert_eq!(
        failures.len(),
        1,
        "one human-facing failure comment, got: {failures:?}"
    );
    assert_eq!(
        failures[0]["sent_to_agent"],
        json!(false),
        "default-off failure comment must be unsent, got: {}",
        failures[0]
    );
    assert!(
        failures[0]["sent_at"].is_null(),
        "default-off failure comment must have sent_at null, got: {}",
        failures[0]
    );
    assert!(
        prompts_containing(&s.fake, "Landing failed at step").is_empty(),
        "default-off must not deliver the failure to any session, got: {:?}",
        prompts_containing(&s.fake, "Landing failed at step")
    );
}

#[tokio::test]
async fn landing_send_to_agent_on_failure_enabled_sends_failure_to_card_session() {
    let env = setup_git(None).await;
    let s = &env.s;

    // Force a deterministic test-gate failure through per-project settings
    // (which take precedence over the fixture AGENTS.md passing gate).
    let saved = put_project_settings(
        s,
        &env.project_id,
        &json!({
            "landing": {
                "send_to_agent_on_failure": true,
                "strategy": "merge",
                "test_commands": ["false"],
                "conflict_policy": "union for additive changes"
            }
        }),
    )
    .await;
    assert_eq!(
        saved["landing"]["send_to_agent_on_failure"],
        json!(true),
        "project setting should be enabled, got landing: {}",
        saved["landing"]
    );

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Auto-send failure to agent",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    let session_id = card["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("dispatched card should have a session_id, got: {card}"))
        .to_owned();
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");

    // Give the Review card non-null review state; the auto-send path must
    // clear it when moving the card back to In Progress.
    seed_card_review_state(s, &card_id).await;

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let failed = poll_landing_status(s, &card_id, "failed").await;
    assert_eq!(failed["landing_status"], json!("failed"), "card: {failed}");

    // The failure explanation must be delivered to the card's EXISTING
    // implementer session, in exactly one prompt, with a fresh board CLI
    // section (same mechanics as the manual "Send to agent" path).
    let sends = prompts_containing(&s.fake, "Landing failed at step");
    assert_eq!(
        sends.len(),
        1,
        "enabled auto-send should deliver exactly one failure prompt to the card session, got: {sends:?}"
    );
    assert_eq!(
        sends[0].0, session_id,
        "the failure prompt must go to the card's existing implementer session {session_id}, got: {}",
        sends[0].0
    );
    assert!(
        sends[0].1.contains("Remedy:"),
        "the failure prompt must include the step/remedy explanation, got:\n{}",
        sends[0].1
    );
    assert!(
        sends[0]
            .1
            .contains("You can also manage this board yourself with the `board` CLI"),
        "the failure prompt must include a fresh board CLI section, got:\n{}",
        sends[0].1
    );
    let context = extract_board_context(&sends[0].1);
    let token = context["token"].as_str().unwrap_or_else(|| {
        panic!("failure prompt should mint a card-scoped token, got: {context}")
    });
    assert!(
        !token.is_empty(),
        "minted board CLI token must be non-empty"
    );

    // Exactly one failure comment, now marked as delivered.
    let comments = list_comments_ok(s, &card_id).await;
    let failures = landing_failure_comments(&comments);
    assert_eq!(
        failures.len(),
        1,
        "auto-send must not duplicate the failure comment, got: {failures:?}"
    );
    assert_eq!(
        failures[0]["sent_to_agent"],
        json!(true),
        "auto-sent failure comment must be marked sent_to_agent, got: {}",
        failures[0]
    );
    assert!(
        failures[0]["sent_at"]
            .as_str()
            .is_some_and(|at| !at.is_empty()),
        "auto-sent failure comment must carry sent_at, got: {}",
        failures[0]
    );

    // Review card goes back to In Progress with review state cleared.
    assert_eq!(
        wait_for_card_kind(s, &env.project_id, &card_id, "in_progress").await,
        "in_progress",
        "auto-sent failure should move the Review card back to In Progress"
    );
    let after = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    for field in [
        "review_status",
        "review_verdict",
        "review_feedback",
        "review_error",
    ] {
        assert!(
            after[field].is_null(),
            "auto-sent failure should clear {field}, got: {after}"
        );
    }
    let review_fields = card_review_fields(s, &card_id).await;
    assert_eq!(
        review_fields["session_seen_active"],
        json!(0),
        "auto-sent failure should reset session_seen_active, got: {review_fields}"
    );
}

#[tokio::test]
async fn landing_send_to_agent_on_failure_enabled_without_session_stays_review_failed() {
    let env = setup_git(None).await;
    let s = &env.s;
    let _ = put_project_settings(
        s,
        &env.project_id,
        &json!({
            "landing": {
                "send_to_agent_on_failure": true,
                "strategy": "merge",
                "test_commands": ["false"],
                "conflict_policy": "union for additive changes"
            }
        }),
    )
    .await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Auto-send failure without session",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    clear_card_session_id(s, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let failed = poll_landing_status(s, &card_id, "failed").await;
    assert_eq!(failed["landing_status"], json!("failed"), "card: {failed}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "review",
        "without a usable session the card must stay in Review (no half-move)"
    );

    let comments = list_comments_ok(s, &card_id).await;
    let failures = landing_failure_comments(&comments);
    assert_eq!(
        failures.len(),
        1,
        "a missing session must never lose the failure comment, got: {failures:?}"
    );
    assert_eq!(
        failures[0]["sent_to_agent"],
        json!(false),
        "without a session the failure comment stays unsent, got: {}",
        failures[0]
    );
    // The generic failure comment mentions the *host* session that ran the
    // test gate, so require an actionable note that explicitly ties the
    // missing card session to the skipped auto-send (rather than matching
    // incidental "session" text in the steps block / review setup prompt).
    let actionable = coordinator_comments(&comments).into_iter().find(|comment| {
        let body = comment["body"].as_str().unwrap_or("").to_lowercase();
        body.contains("landing")
            && body.contains("session")
            && [
                "no session",
                "no usable session",
                "missing",
                "cannot",
                "could not",
                "unable",
                "unsent",
                "not sent",
                "not delivered",
                "skipped",
                "manual",
            ]
            .iter()
            .any(|phrase| body.contains(phrase))
    });
    assert!(
        actionable.is_some(),
        "there must be an actionable note explaining the missing card session \
         prevented auto-send (failure comment stays unsent), got: {}",
        coordinator_comment_bodies(&comments)
    );
    assert!(
        prompts_containing(&s.fake, "Landing failed at step").is_empty(),
        "no prompt can be delivered without a session, got: {:?}",
        prompts_containing(&s.fake, "Landing failed at step")
    );
}

#[tokio::test]
async fn landing_send_to_agent_on_failure_enabled_does_not_send_for_needs_input() {
    // No landing plan (no AGENTS.md) => needs-input, which must never be
    // auto-sent even when the setting is enabled.
    let env = setup_git_with_agents(None, None).await;
    let s = &env.s;
    let saved = put_project_settings(
        s,
        &env.project_id,
        &json!({"landing": {"send_to_agent_on_failure": true}}),
    )
    .await;
    assert_eq!(
        saved["landing"]["send_to_agent_on_failure"],
        json!(true),
        "the setting must be persisted for this test to be meaningful, got landing: {}",
        saved["landing"]
    );

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &env.project_id,
        "Needs-input is human-facing",
        "Adds feature.txt in the worktree",
    )
    .await;
    drive_to_review(s, &env.project_id, &card_id).await;
    write_and_commit(&env.worktree, "feature.txt", "hello\n", "add feature");

    let (status, body) = approve_card(s, &card_id).await;
    assert_landing_started(status, &body, &card_id);
    let needs = poll_landing_status(s, &card_id, "needs-input").await;
    assert_eq!(
        needs["landing_status"],
        json!("needs-input"),
        "card: {needs}"
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &env.project_id, &card_id).await,
        "review",
        "needs-input must leave the card in Review"
    );
    assert!(
        prompts_containing(&s.fake, "Landing needs your decision").is_empty(),
        "needs-input is a human decision prompt and must never be auto-sent, got: {:?}",
        prompts_containing(&s.fake, "Landing needs your decision")
    );
    let comments = list_comments_ok(s, &card_id).await;
    let needs_comments = landing_needs_input_comments(&comments);
    assert!(
        !needs_comments.is_empty(),
        "a needs-input comment should be posted, got: {comments:?}"
    );
    assert!(
        needs_comments
            .iter()
            .all(|comment| comment["sent_to_agent"] == json!(false)),
        "needs-input comments must stay unsent even when auto-send is enabled, got: {needs_comments:?}"
    );
}
