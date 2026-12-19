//! Host bridge, remote mode: the board container is a pure control plane.
//!
//! In `HostBridgeMode::Opencode` the board must never touch project/worktree
//! files itself: project discovery/validation, agent-file sync and (in
//! `tests/landing.rs`) landing configuration/persistence all dispatch fixed
//! deterministic host operations to a host OpenCode session through the
//! session shell API as `board host-op <operation> --args-json <json>` and
//! parse the structured JSON result. No model prompt or callback is involved.
//! `HostBridgeMode::Local` (used by `Config::for_test`) keeps the direct local
//! behavior for the existing suite.
//!
//! The fake OpenCode server below plays the host: it serves `/api/session/{id}/shell`
//! for the board's `board host-op` commands and records any model prompts so
//! tests can assert none are sent for host operations.

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config, HostBridgeMode};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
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

const HOST_PROJECT_ROOT: &str = "/host-node-a/projects";
const HOST_PROJECT_DIR: &str = "/host-node-a/projects/demo";
const HOST_ANYWHERE_DIR: &str = "/mnt/DATA1/DJSETS";
const HOST_AGENT_FILE: &str = "/host-node-a/projects/demo/.opencode/agents/remote-helper.md";
const HOST_AGENT_CONTENT: &str = "---\ndescription: Remote helper\nmode: primary\nmodel: opencode/test-model\n---\n\nYou are remote.";

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-host-bridge-remote-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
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

// ---------------------------------------------------------------------------
// Fake host OpenCode server: serves board host-op via the session shell API.
// ---------------------------------------------------------------------------

struct FakeState {
    host_operations: Vec<Value>,
    /// Every `POST /api/session/{id}/prompt` body text. Deterministic host
    /// operations must never add an entry here (no model turn).
    prompt_calls: Vec<String>,
    /// Every `POST /api/session/{id}/shell` command text.
    shell_commands: Vec<String>,
    active: HashSet<String>,
    session_counter: u32,
    shell_counter: u32,
    shell_messages: HashMap<String, Vec<Value>>,
    project_list: Value,
    /// Test knob: emit this text instead of the structured host-op envelope.
    shell_output_override: Option<String>,
    /// Test knob: make the shell route unavailable (404) like an old OpenCode.
    shell_route_missing: bool,
}

fn require_auth(headers: &HeaderMap) -> Result<(), (StatusCode, Json<Value>)> {
    let got = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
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

fn param_str<'a>(params: &'a Value, keys: &[&str]) -> &'a str {
    keys.iter()
        .find_map(|key| params.get(*key).and_then(Value::as_str))
        .unwrap_or("")
}

/// Execute one host operation the way the host plugin would (the test process
/// plays the host, so real temp paths are used where they exist and the
/// synthetic `/host-node-a` project is served from the configured fixture).
fn execute_host_operation(operation: &str, params: &Value) -> (bool, Value, Option<String>) {
    match operation {
        "project.probe" => {
            let path = param_str(params, &["path", "directory", "project_dir"]);
            if params.get("roots").is_some() || params.get("project_roots").is_some() {
                return (
                    false,
                    Value::Null,
                    Some("project.probe must not receive roots/allowlist args".to_owned()),
                );
            }
            let local = Path::new(path);
            let synthetic =
                path.starts_with(HOST_PROJECT_ROOT) || path.trim_end_matches('/') == HOST_ANYWHERE_DIR;
            let exists = local.exists() || synthetic;
            let is_dir = local.is_dir() || synthetic;
            let is_git = local.join(".git").exists() || synthetic;
            let canonical = std::fs::canonicalize(path)
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| path.to_owned());
            (
                true,
                json!({
                    "ok": exists && is_dir && is_git,
                    "path": path,
                    "exists": exists,
                    "is_dir": is_dir,
                    "is_git": is_git,
                    "canonical": canonical,
                }),
                None,
            )
        }
        "agents.list" => {
            let project_dir = param_str(params, &["project_dir", "directory", "path"]);
            let agents = if project_dir.trim_end_matches('/') == HOST_PROJECT_DIR {
                vec![json!({
                    "name": "remote-helper",
                    "slug": "remote-helper",
                    "file": HOST_AGENT_FILE,
                    "content": HOST_AGENT_CONTENT,
                    "size": HOST_AGENT_CONTENT.len(),
                })]
            } else {
                Vec::new()
            };
            (
                true,
                json!({ "ok": true, "project_dir": project_dir, "agents": agents }),
                None,
            )
        }
        "fs.exists" | "fs.is_file" | "fs.is_dir" => {
            let path = param_str(params, &["path"]);
            let local = Path::new(path);
            let synthetic = path.starts_with(HOST_PROJECT_DIR);
            let exists = local.exists() || synthetic;
            let is_file = local.is_file() || path == HOST_AGENT_FILE;
            let is_dir = local.is_dir() || (synthetic && path == HOST_PROJECT_DIR);
            (
                true,
                json!({
                    "ok": true,
                    "path": path,
                    "exists": exists,
                    "is_file": is_file,
                    "is_dir": is_dir,
                }),
                None,
            )
        }
        "fs.read_file" => {
            let path = param_str(params, &["path"]);
            let local = std::fs::read_to_string(path);
            let content = local.ok().or_else(|| {
                if path == HOST_AGENT_FILE {
                    Some(HOST_AGENT_CONTENT.to_owned())
                } else {
                    None
                }
            });
            match content {
                Some(content) => (
                    true,
                    json!({ "ok": true, "path": path, "content": content, "text": content }),
                    None,
                ),
                None => (
                    false,
                    Value::Null,
                    Some(format!("host file not found: {path}")),
                ),
            }
        }
        "fs.canonicalize" => {
            let path = param_str(params, &["path"]);
            let canonical = std::fs::canonicalize(path)
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| path.to_owned());
            (
                true,
                json!({ "ok": true, "path": path, "canonical": canonical }),
                None,
            )
        }
        "fs.list_dir" => {
            let path = param_str(params, &["path"]);
            match std::fs::read_dir(path) {
                Ok(entries) => {
                    let names: Vec<String> = entries
                        .flatten()
                        .map(|entry| entry.file_name().to_string_lossy().into_owned())
                        .collect();
                    (
                        true,
                        json!({ "ok": true, "path": path, "entries": names }),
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
            let path = param_str(params, &["path"]);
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
            let path = param_str(params, &["path"]);
            let content = param_str(params, &["content", "text"]);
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
            let path = param_str(params, &["path"]);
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
        "git" => {
            let dir = param_str(params, &["dir", "cwd"]);
            let args: Vec<String> = params
                .get("args")
                .and_then(Value::as_array)
                .map(|args| {
                    args.iter()
                        .filter_map(|arg| arg.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let mut command = std::process::Command::new("git");
            command.arg("-C").arg(dir).args(&args);
            for (key, value) in [
                ("GIT_AUTHOR_NAME", "opencode-board"),
                ("GIT_COMMITTER_NAME", "opencode-board"),
                ("GIT_AUTHOR_EMAIL", "board@local"),
                ("GIT_COMMITTER_EMAIL", "board@local"),
            ] {
                if std::env::var_os(key).is_none() {
                    command.env(key, value);
                }
            }
            match command.output() {
                Ok(output) => {
                    let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    if !stderr.is_empty() {
                        if !combined.is_empty() && !combined.ends_with('\n') {
                            combined.push('\n');
                        }
                        combined.push_str(&stderr);
                    }
                    (
                        true,
                        json!({
                            "success": output.status.success(),
                            "output": combined,
                        }),
                        None,
                    )
                }
                Err(err) => (
                    false,
                    Value::Null,
                    Some(format!("failed to run git: {err}")),
                ),
            }
        }
        other => (
            false,
            Value::Null,
            Some(format!("unsupported host operation: {other}")),
        ),
    }
}

async fn fake_create_session(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let id = {
        let mut st = state.lock().expect("fake state lock");
        st.session_counter += 1;
        let id = format!("ses_{}", st.session_counter);
        st.active.insert(id.clone());
        id
    };
    Ok(Json(json!({ "data": { "id": id, "projectID": "oc-1" } })))
}

async fn fake_session_agent(
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let value: Value = serde_json::from_str(&body_text(&body)).unwrap_or(Value::Null);
    if value.get("agent").and_then(Value::as_str).is_some() {
        Ok(Json(json!({ "data": {} })))
    } else {
        Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "_tag": "InvalidRequestError" })),
        ))
    }
}

async fn fake_session_prompt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    let value: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    let Some(text) = value.get("text").and_then(Value::as_str) else {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "_tag": "InvalidRequestError" })),
        ));
    };
    state
        .lock()
        .expect("fake state lock")
        .prompt_calls
        .push(text.to_owned());
    Ok(Json(json!({ "data": {} })))
}

async fn fake_session_interrupt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    state.lock().expect("fake state lock").active.remove(&id);
    Ok(Json(json!({ "data": {} })))
}

async fn fake_session_delete(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    state.lock().expect("fake state lock").active.remove(&id);
    Ok(Json(json!({ "data": {} })))
}

async fn fake_session_active(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mut map = serde_json::Map::new();
    for id in state.lock().expect("fake state lock").active.iter() {
        map.insert(id.clone(), json!({ "type": "running" }));
    }
    Ok(Json(json!({ "data": Value::Object(map) })))
}

async fn fake_agent_catalog(headers: HeaderMap) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!([])))
}

async fn fake_project(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(
        state.lock().expect("fake state lock").project_list.clone(),
    ))
}

async fn fake_info(headers: HeaderMap) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!({ "version": "2.4.5" })))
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
    {
        let mut st = state.lock().expect("fake state lock");
        st.shell_commands.push(command.clone());
        if st.shell_route_missing {
            return Err((
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "session shell API is unavailable" })),
            ));
        }
    }
    let Some((operation, params)) = host_ops::parse_host_op_command(&command) else {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("unexpected shell command: {command}") })),
        ));
    };
    let (ok, result, error) = execute_host_operation(&operation, &params);
    let output = state
        .lock()
        .expect("fake state lock")
        .shell_output_override
        .clone()
        .unwrap_or_else(|| {
            if ok {
                json!({ "ok": true, "result": result }).to_string()
            } else {
                json!({ "ok": false, "error": error.unwrap_or_else(|| "host operation failed".to_owned()) })
                    .to_string()
            }
        });
    let mut st = state.lock().expect("fake state lock");
    st.host_operations
        .push(json!({ "operation": operation, "params": params }));
    st.shell_counter += 1;
    let counter = st.shell_counter;
    let message = json!({
        "id": format!("msg_hostop_{counter}"),
        "time": { "created": 1.0 },
        "type": "shell",
        "shellID": format!("hostsh_{counter}"),
        "command": command,
        "status": "exited",
        "exit": 0,
        "output": {
            "output": output,
            "cursor": output.len(),
            "size": output.len(),
            "truncated": false,
        }
    });
    st.shell_messages.entry(id).or_default().push(message);
    Ok(StatusCode::NO_CONTENT)
}

async fn fake_session_messages(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mut messages = state
        .lock()
        .expect("fake state lock")
        .shell_messages
        .get(&id)
        .cloned()
        .unwrap_or_default();
    if params.get("order").map(String::as_str) == Some("desc") {
        messages.reverse();
    }
    Ok(Json(json!({ "data": messages })))
}

async fn spawn_fake_opencode() -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        host_operations: Vec::new(),
        prompt_calls: Vec::new(),
        shell_commands: Vec::new(),
        active: HashSet::new(),
        session_counter: 0,
        shell_counter: 0,
        shell_messages: HashMap::new(),
        project_list: json!([]),
        shell_output_override: None,
        shell_route_missing: false,
    }));
    let app = Router::new()
        .route("/api/session", post(fake_create_session))
        .route("/api/session/active", get(fake_session_active))
        .route("/api/session/{id}/agent", post(fake_session_agent))
        .route("/api/session/{id}/prompt", post(fake_session_prompt))
        .route("/api/session/{id}/interrupt", post(fake_session_interrupt))
        .route("/api/session/{id}/shell", post(fake_session_shell))
        .route("/api/session/{id}/message", get(fake_session_messages))
        .route("/api/session/{id}", delete(fake_session_delete))
        .route("/session/{id}", patch(fake_session_delete))
        .route("/api/agent", get(fake_agent_catalog))
        .route("/api/project", get(fake_project))
        .route("/api/info", get(fake_info))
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

fn recorded_operations(fake: &Arc<Mutex<FakeState>>) -> Vec<Value> {
    fake.lock()
        .expect("fake state lock")
        .host_operations
        .clone()
}

// ---------------------------------------------------------------------------
// 1. Source boundary: src/lib.rs must not touch the local filesystem.
// ---------------------------------------------------------------------------

#[test]
fn board_source_has_no_direct_project_filesystem_access() {
    let manifest_dir = env!("CARGO_MANIFEST_DIR");
    let lib_source =
        std::fs::read_to_string(format!("{manifest_dir}/src/lib.rs")).expect("read src/lib.rs");

    assert!(
        Path::new(&format!("{manifest_dir}/src/host_bridge.rs")).exists(),
        "src/host_bridge.rs must exist and be the only owner of host-side filesystem/git access"
    );

    for forbidden in [
        "std::fs::",
        ".canonicalize(",
        ".is_file()",
        ".is_dir()",
        "create_dir_all",
        "remove_dir_all",
        "Path::new(&directory",
    ] {
        assert!(
            !lib_source.contains(forbidden),
            "src/lib.rs must route host filesystem access through the host bridge, \
             but still contains `{forbidden}`"
        );
    }
}

// ---------------------------------------------------------------------------
// 2. Remote project probe + agent sync.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn remote_host_bridge_project_probe_and_agent_sync_use_host_operations() {
    let (fake_url, fake) = spawn_fake_opencode().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("board test listener should bind");
    let board_addr = listener.local_addr().expect("board test listener address");

    let mut config = Config::for_test(&temp_database_url());
    config.host_bridge = HostBridgeMode::Opencode;
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    // A host-local opaque root: it does NOT exist in the container/test fs.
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

    // The project directory only exists on the host: creation must trust the
    // host `project.probe` result, not stat the container filesystem.
    let (status, _h, project) = post_json(
        app.clone(),
        "/api/projects",
        &json!({ "name": "Demo", "directory": HOST_PROJECT_DIR }),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "creating a host-local project in Opencode mode should succeed via project.probe, got: {project}"
    );
    assert_eq!(
        project["directory"],
        json!(HOST_PROJECT_DIR),
        "project must store the canonical host handle, got: {project}"
    );
    assert_eq!(
        project["is_git"],
        json!(true),
        "project.probe reported a git project, so project JSON must say is_git=true, got: {project}"
    );
    let project_id = project["id"]
        .as_str()
        .expect("created project should have an id")
        .to_owned();

    // Any host path is allowed: no project-roots allowlist is sent or checked.
    let (status, _h, anywhere) = post_json(
        app.clone(),
        "/api/projects",
        &json!({ "name": "DJSETS", "directory": HOST_ANYWHERE_DIR }),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "creating a project anywhere on the host must succeed, got: {anywhere}"
    );
    assert_eq!(
        anywhere["directory"],
        json!(HOST_ANYWHERE_DIR),
        "the host probe canonical path should be stored, got: {anywhere}"
    );

    let ops = recorded_operations(&fake);
    let probe = ops
        .iter()
        .find(|op| op["operation"].as_str() == Some("project.probe"))
        .unwrap_or_else(|| {
            panic!(
                "creating a remote project must dispatch a host `project.probe` operation, recorded: {ops:?}"
            )
        });
    assert!(
        probe["params"].get("roots").is_none() && probe["params"].get("project_roots").is_none(),
        "project.probe must not send project roots, got params: {}",
        probe["params"]
    );

    // Agent files also live only on the host: sync must consume `agents.list`
    // instead of reading the container's (missing) `.opencode/agents` dir.
    let (status, _h, sync_report) = post_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents/sync"),
        &json!({}),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "agent sync in Opencode mode should succeed via agents.list, got: {sync_report}"
    );
    assert_eq!(
        sync_report["created"],
        json!(1),
        "agents.list reported one host agent file, so sync should create one agent, got: {sync_report}"
    );

    let ops_before_agent_list = recorded_operations(&fake).len();
    let (status, _h, agents) = get_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents"),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "listing agents should succeed, got: {agents}"
    );
    assert_eq!(
        recorded_operations(&fake).len(),
        ops_before_agent_list,
        "GET /agents must not dispatch host file operations (agents.list/fs.exists) \
         on the implicit listing path"
    );
    let remote = agents["agents"]
        .as_array()
        .expect("agents list should be an array")
        .iter()
        .find(|agent| agent["slug"] == json!("remote-helper"))
        .unwrap_or_else(|| {
            panic!("agents list should contain the host-synced remote-helper, got: {agents}")
        })
        .clone();
    assert_eq!(
        remote["description"],
        json!("Remote helper"),
        "remote agent description should be parsed from host content, got: {remote}"
    );
    assert_eq!(
        remote["mode"],
        json!("primary"),
        "remote agent mode should be parsed from host content, got: {remote}"
    );
    assert_eq!(
        remote["provider_id"],
        json!("opencode"),
        "remote agent provider should be parsed from its model, got: {remote}"
    );
    assert_eq!(
        remote["model_id"],
        json!("test-model"),
        "remote agent model should be parsed from its model, got: {remote}"
    );
    assert_eq!(
        remote["file_path"],
        json!(HOST_AGENT_FILE),
        "remote agent should keep the host file handle, got: {remote}"
    );
    assert_eq!(
        remote["orphaned"],
        json!(false),
        "the host says the agent file exists, so it is not orphaned, got: {remote}"
    );

    let ops = recorded_operations(&fake);
    assert!(
        ops.iter()
            .any(|op| op["operation"].as_str() == Some("agents.list")),
        "agent sync must dispatch a host `agents.list` operation, recorded: {ops:?}"
    );
}

#[tokio::test]
async fn project_list_and_sync_do_not_dispatch_host_probe_operations() {
    let (fake_url, fake) = spawn_fake_opencode().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("board test listener should bind");
    let board_addr = listener.local_addr().expect("board test listener address");

    let mut config = Config::for_test(&temp_database_url());
    config.host_bridge = HostBridgeMode::Opencode;
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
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

    // Creating a remote project probes it once and persists git-ness.
    let (status, _h, project) = post_json(
        app.clone(),
        "/api/projects",
        &json!({ "name": "Demo", "directory": HOST_PROJECT_DIR }),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "creating a host-local project should succeed, got: {project}"
    );
    assert_eq!(project["is_git"], json!(true));
    let ops_after_create = recorded_operations(&fake).len();

    // Listing projects must not spawn a host OpenCode session/probe per row.
    let (status, _h, projects) = get_json(app.clone(), "/api/projects", Some(&cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "listing projects should succeed, got: {projects}"
    );
    let listed = projects
        .as_array()
        .expect("projects list should be an array")
        .iter()
        .find(|entry| entry["directory"] == json!(HOST_PROJECT_DIR))
        .unwrap_or_else(|| panic!("project should be listed, got: {projects}"));
    assert_eq!(
        listed["is_git"],
        json!(true),
        "persisted is_git should survive project listing, got: {listed}"
    );
    assert_eq!(
        recorded_operations(&fake).len(),
        ops_after_create,
        "GET /api/projects must not dispatch host project.probe operations"
    );

    // Sync reads git-ness from OpenCode's authoritative project metadata
    // (`vcs: "git"`), without host probes either.
    {
        let mut st = fake.lock().expect("fake state lock");
        st.project_list = json!([
            { "id": "oc-demo", "canonical": HOST_PROJECT_DIR, "vcs": "git" },
            { "id": "oc-plain", "canonical": "/host-node-a/projects/plain" }
        ]);
    }
    let (status, _h, sync_body) =
        post_json(app.clone(), "/api/projects/sync", &json!({}), Some(&cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "syncing projects should succeed, got: {sync_body}"
    );
    assert_eq!(
        recorded_operations(&fake).len(),
        ops_after_create,
        "POST /api/projects/sync must not dispatch host project.probe operations"
    );

    let (status, _h, projects) = get_json(app.clone(), "/api/projects", Some(&cookie)).await;
    assert_eq!(status, StatusCode::OK, "listing projects should succeed");
    let entries = projects.as_array().expect("projects array");
    let demo = entries
        .iter()
        .find(|entry| entry["directory"] == json!(HOST_PROJECT_DIR))
        .unwrap_or_else(|| panic!("synced git project should be listed, got: {projects}"));
    assert_eq!(
        demo["is_git"],
        json!(true),
        "vcs git => is_git=true: {demo}"
    );
    let plain = entries
        .iter()
        .find(|entry| entry["directory"] == json!("/host-node-a/projects/plain"))
        .unwrap_or_else(|| panic!("synced non-git project should be listed, got: {projects}"));
    assert_eq!(
        plain["is_git"],
        json!(false),
        "missing vcs => is_git=false: {plain}"
    );
    assert_eq!(
        recorded_operations(&fake).len(),
        ops_after_create,
        "GET /api/projects after sync must not dispatch host project.probe operations"
    );
}

/// Board app wired to the fake host OpenCode server in remote bridge mode.
async fn spawn_remote_board_app(fake_url: &str) -> (axum::Router, String) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("board test listener should bind");
    let board_addr = listener.local_addr().expect("board test listener address");
    let mut config = Config::for_test(&temp_database_url());
    config.host_bridge = HostBridgeMode::Opencode;
    config.opencode_url = fake_url.to_owned();
    config.opencode_password = Some("testpw".to_owned());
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
    assert_eq!(status, StatusCode::CREATED, "bootstrap: {body}");
    let cookie = session_cookie_pair(&headers);
    (app, cookie)
}

#[tokio::test]
async fn host_operations_execute_via_session_shell_without_model_prompt() {
    let (fake_url, fake) = spawn_fake_opencode().await;
    let (app, cookie) = spawn_remote_board_app(&fake_url).await;

    let (status, _h, project) = post_json(
        app.clone(),
        "/api/projects",
        &json!({ "name": "Demo", "directory": HOST_PROJECT_DIR }),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "project.probe host operation should succeed via session shell: {project}"
    );
    assert_eq!(project["is_git"], json!(true), "project JSON: {project}");

    let st = fake.lock().expect("fake state lock");
    assert!(
        st.prompt_calls.is_empty(),
        "deterministic host operations must never send a model prompt (POST /api/session/{{id}}/prompt), got: {:?}",
        st.prompt_calls
    );
    let host_op_command = st
        .shell_commands
        .iter()
        .find(|command| {
            host_ops::parse_host_op_command(command)
                .map(|(operation, _)| operation == "project.probe")
                .unwrap_or(false)
        })
        .unwrap_or_else(|| {
            panic!(
                "expected a `board host-op project.probe` shell command, got: {:?}",
                st.shell_commands
            )
        });
    assert!(
        host_op_command.trim_start().starts_with("board host-op"),
        "host operation must be dispatched as a `board host-op ...` shell command: {host_op_command}"
    );
    assert!(
        host_op_command.contains("--args-json"),
        "host-op shell command must pass the fixed args JSON: {host_op_command}"
    );
    for stale in ["board-host-operation", "callback_url", "Bearer ", "```"] {
        assert!(
            !host_op_command.contains(stale),
            "host-op shell command must not carry a prompt block/callback token (`{stale}`): {host_op_command}"
        );
    }
    assert!(
        st.host_operations
            .iter()
            .any(|op| op["operation"] == json!("project.probe")),
        "the fake host should have executed the fixed project.probe operation"
    );
}

#[tokio::test]
async fn host_operation_non_structured_shell_output_fails_closed() {
    let (fake_url, fake) = spawn_fake_opencode().await;
    {
        let mut st = fake.lock().expect("fake state lock");
        st.shell_output_override = Some("model chatter without a JSON envelope".to_owned());
    }
    let (app, cookie) = spawn_remote_board_app(&fake_url).await;

    let (status, _h, body) = post_json(
        app.clone(),
        "/api/projects",
        &json!({ "name": "Demo", "directory": HOST_PROJECT_DIR }),
        Some(&cookie),
    )
    .await;
    assert_ne!(
        status,
        StatusCode::CREATED,
        "a non-JSON shell result must not be treated as a successful host operation: {body}"
    );
    let message = body.to_string();
    assert!(
        message.contains("JSON") || message.contains("structured"),
        "the error must name the missing structured envelope: {body}"
    );
    let st = fake.lock().expect("fake state lock");
    assert!(
        st.prompt_calls.is_empty(),
        "fail-closed must not fall back to prompting a model: {:?}",
        st.prompt_calls
    );
}

#[tokio::test]
async fn host_operation_missing_session_shell_api_fails_closed() {
    let (fake_url, fake) = spawn_fake_opencode().await;
    {
        let mut st = fake.lock().expect("fake state lock");
        st.shell_route_missing = true;
    }
    let (app, cookie) = spawn_remote_board_app(&fake_url).await;

    let (status, _h, body) = post_json(
        app.clone(),
        "/api/projects",
        &json!({ "name": "Demo", "directory": HOST_PROJECT_DIR }),
        Some(&cookie),
    )
    .await;
    assert_ne!(
        status,
        StatusCode::CREATED,
        "a missing session shell API must fail closed: {body}"
    );
    let message = body.to_string().to_ascii_lowercase();
    assert!(
        message.contains("shell") && (message.contains("api") || message.contains("version")),
        "the error must name the missing session shell API / required OpenCode version: {body}"
    );
    let st = fake.lock().expect("fake state lock");
    assert!(
        st.prompt_calls.is_empty(),
        "no container/model fallback when the shell API is missing: {:?}",
        st.prompt_calls
    );
}
