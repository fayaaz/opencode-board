//! Regression coverage for cold-start request fan-out.
//!
//! The project list is a hot path: it must use the metadata already stored in
//! SQLite and leave host-file workflow/landing discovery to the explicit
//! settings/setup endpoints. The frontend startup path must also reuse the
//! project payload it just fetched instead of requesting it a second time.

use axum::body::Body;
use axum::extract::Path as AxumPath;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::get;
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tower::ServiceExt;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-startup-performance-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-startup-performance-root-{}",
        Uuid::new_v4()
    ));
    std::fs::create_dir_all(&root).expect("project root should be creatable");
    std::fs::canonicalize(&root).expect("project root should canonicalize")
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
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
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

async fn put_json(
    app: Router,
    uri: &str,
    payload: &Value,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "PUT", uri, cookie, Some(payload)).await
}

async fn get_json(app: Router, uri: &str, cookie: Option<&str>) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "GET", uri, cookie, None).await
}

#[derive(Clone)]
struct FakeOpenCode {
    file_reads: Arc<AtomicUsize>,
}

async fn fake_file_read(
    State(state): State<FakeOpenCode>,
    AxumPath(_path): AxumPath<String>,
) -> StatusCode {
    state.file_reads.fetch_add(1, Ordering::SeqCst);
    StatusCode::NOT_FOUND
}

// Keep the import local to the fake server's state extractor.
use axum::extract::State;

async fn spawn_fake_opencode() -> (String, Arc<AtomicUsize>) {
    let file_reads = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route("/api/fs/read/{*path}", get(fake_file_read))
        .with_state(FakeOpenCode {
            file_reads: file_reads.clone(),
        });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fake OpenCode should bind");
    let addr = listener.local_addr().expect("fake OpenCode address");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://127.0.0.1:{}", addr.port()), file_reads)
}

#[tokio::test]
async fn project_list_uses_stored_settings_without_host_file_reads() {
    let root = temp_project_root();
    let (fake_url, file_reads) = spawn_fake_opencode().await;
    let mut config = Config::for_test(&temp_database_url());
    config.opencode_url = fake_url;
    let app = build_app(config).await.expect("build_app should succeed");

    let (status, headers, body) = post_json(
        app.clone(),
        "/api/auth/bootstrap",
        &json!({ "email": EMAIL, "name": NAME, "password": PASSWORD }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "bootstrap: {body}");
    let cookie = session_cookie_pair(&headers);

    // Several projects make an accidental per-project discovery fan-out
    // visible even if a future implementation happens to special-case one row.
    let mut unconfigured_project_id = None;
    for (index, name) in ["alpha", "beta", "gamma", "delta"].into_iter().enumerate() {
        let directory = root.join(name);
        std::fs::create_dir_all(&directory).expect("project directory should be creatable");
        let directory = std::fs::canonicalize(directory).expect("project directory canonicalizes");
        let (status, _headers, project) = post_json(
            app.clone(),
            "/api/projects",
            &json!({ "name": name, "directory": directory.display().to_string() }),
            Some(&cookie),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "create {name}: {project}");
        let project_id = project["id"].as_str().expect("project id").to_owned();
        if index == 3 {
            // An unconfigured project must not take a different discovery path.
            unconfigured_project_id = Some(project_id);
            continue;
        }
        let (status, _headers, settings) = put_json(
            app.clone(),
            &format!("/api/projects/{project_id}/settings"),
            &json!({
                "landing": {
                    "strategy": "merge",
                    "test_commands": ["true"],
                    "conflict_policy": "manual"
                }
            }),
            Some(&cookie),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "save {name} settings: {settings}");
    }

    file_reads.store(0, Ordering::SeqCst);
    let (status, _headers, projects) = get_json(app.clone(), "/api/projects", Some(&cookie)).await;
    assert_eq!(status, StatusCode::OK, "project list: {projects}");
    assert_eq!(projects.as_array().map(Vec::len), Some(4));
    assert_eq!(
        file_reads.load(Ordering::SeqCst),
        0,
        "GET /api/projects must not perform host-file discovery; reads: {}",
        file_reads.load(Ordering::SeqCst)
    );
    assert!(
        projects
            .as_array()
            .expect("projects array")
            .iter()
            .take(3)
            .all(|project| { project["landing_settings"]["strategy"] == json!("merge") }),
        "stored landing metadata must remain available: {projects}"
    );

    // Discovery remains available on the explicit, lazy settings endpoint.
    let unconfigured_project_id = unconfigured_project_id.expect("unconfigured project id");
    let stored_project = projects
        .as_array()
        .expect("projects array")
        .iter()
        .find(|project| project["id"].as_str() == Some(unconfigured_project_id.as_str()))
        .expect("unconfigured project should be listed");
    let stored_setup = &stored_project["workflow_setup"];
    assert_eq!(stored_setup["discovery_pending"], json!(true));
    for field in [
        "configured",
        "landing_configured",
        "needs_setup",
        "prompt_required",
    ] {
        assert!(
            stored_setup[field].is_boolean(),
            "existing boolean field {field} must retain its type: {stored_setup}"
        );
        let unknown_field = format!("{field}_unknown");
        assert_eq!(
            stored_setup[unknown_field.as_str()],
            json!(true),
            "file-dependent field {field} must be explicitly marked unknown: {stored_setup}"
        );
    }
    assert!(stored_setup["review_prompt_required"].is_boolean());

    let (status, _headers, settings) = get_json(
        app,
        &format!("/api/projects/{unconfigured_project_id}/settings"),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "lazy settings: {settings}");
    assert!(settings.get("workflow_setup").is_some());
    assert!(settings.get("landing_setup").is_some());
    let lazy_reads = file_reads.load(Ordering::SeqCst);
    assert!(
        lazy_reads > 0,
        "explicit settings discovery should still be able to read host guidance"
    );
    assert!(
        lazy_reads <= 7,
        "explicit settings should share one bounded discovery pass, not repeat it for each section; reads: {lazy_reads}"
    );
}

fn repo_file(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()))
}

#[test]
fn readme_documents_lazy_project_discovery() {
    let readme = repo_file("README.md");
    assert!(
        readme.contains("discovery_pending"),
        "README should explain that project-list workflow discovery is deferred"
    );
    assert!(
        readme.contains("provider/model"),
        "README should document shared frontend provider/model loading"
    );
    assert!(
        readme.contains("`configured_unknown`, `landing_configured_unknown`, `needs_setup_unknown`, and `prompt_required_unknown` are true"),
        "README should explain that deferred discovery fields are explicitly unknown"
    );
}

fn function_body<'a>(js: &'a str, signature: &str) -> &'a str {
    let start = js
        .find(signature)
        .unwrap_or_else(|| panic!("app.js should contain {signature:?}"));
    let after = &js[start + signature.len()..];
    let end = ["\nasync function ", "\nfunction "]
        .iter()
        .filter_map(|needle| after.find(needle))
        .min();
    match end {
        Some(offset) => &js[start..start + signature.len() + offset],
        None => &js[start..],
    }
}

#[test]
fn frontend_startup_reuses_project_payload_and_parallelizes_independent_loads() {
    let js = repo_file("static/app.js");
    let init = function_body(&js, "async function init()");
    assert!(
        init.contains("Promise.all"),
        "independent startup loaders should run concurrently; init:\n{init}"
    );

    let select = function_body(&js, "async function selectProject(projectId)");
    assert!(
        !select.contains("fetchJson(\"/api/projects\")")
            && !select.contains("fetchJson('/api/projects')"),
        "selectProject must reuse the project payload loaded by loadProjects instead of fetching it again; selectProject:\n{select}"
    );
    assert!(
        select.contains("Promise.all"),
        "independent project-selection loaders should run concurrently; selectProject:\n{select}"
    );
    assert!(
        select.contains("storedOnly: true"),
        "initial project selection must use stored settings rather than eagerly running host discovery; selectProject:\n{select}"
    );
    assert!(
        select.contains("loadCoordinatorChat(projectId, providersModelsPromise)"),
        "initial selection must pass its provider/model promise to coordinator chat; selectProject:\n{select}"
    );

    let open_settings = function_body(&js, "async function openProjectSettingsModal(");
    assert!(
        open_settings.contains("loadProjectSettings(pid, { force: true })"),
        "opening project settings is the explicit lazy-discovery boundary; modal:\n{open_settings}"
    );
    assert!(
        open_settings.contains("loadProjectSettings(pid);"),
        "normal settings must retain the project-switch race guard; modal:\n{open_settings}"
    );
}

#[test]
fn frontend_provider_and_model_requests_are_shared_and_concurrent() {
    let js = repo_file("static/app.js");
    let load = function_body(&js, "async function loadProvidersAndModels(projectId)");
    assert!(
        load.contains("Promise.all"),
        "provider and model requests are independent and should start together; loader:\n{load}"
    );
    assert!(
        load.contains("providersModelsInFlight") || load.contains("providersModelsCache"),
        "concurrent callers must share one provider/model payload load; loader:\n{load}"
    );
    assert!(
        !load.contains(".catch(() => [])"),
        "failed provider/model requests must not be cached as empty payloads; loader:\n{load}"
    );
    assert!(
        !load.contains("providersModelsCache"),
        "resolved provider/model payloads must not become a stale permanent cache; loader:\n{load}"
    );
    assert!(
        load.contains("Promise.allSettled")
            && load.contains("providersResult")
            && load.contains("modelsResult"),
        "provider and model failures must be handled independently; loader:\n{load}"
    );
    assert!(
        !load.contains("!isAllProjectsView"),
        "card-project provider/model loads must also work in the All-projects drawer; loader:\n{load}"
    );
}

#[test]
fn frontend_project_switches_invalidate_late_board_and_agent_loads() {
    let js = repo_file("static/app.js");
    let select = function_body(&js, "async function selectProject(projectId)");
    assert!(
        select.contains("projectSelectionGeneration"),
        "project selection must have a generation for late loader responses; selectProject:\n{select}"
    );

    let board = function_body(&js, "async function fetchAndRenderBoard(");
    assert!(
        board.contains("projectSelectionGeneration") && board.contains("currentProjectId"),
        "a board response must belong to the currently selected project; fetchAndRenderBoard:\n{board}"
    );

    let agents = function_body(&js, "async function loadAgents(");
    assert!(
        agents.contains("projectSelectionGeneration") && agents.contains("currentProjectId"),
        "an agents response must belong to the currently selected project; loadAgents:\n{agents}"
    );

    let modal = function_body(&js, "async function openProjectSettingsModal(");
    assert!(
        modal.contains("selectionGeneration !== projectSelectionGeneration"),
        "a project switch while settings load must prevent the modal from opening for the old project; modal:\n{modal}"
    );
}

#[test]
fn frontend_review_prompt_is_not_hidden_by_deferred_landing_discovery() {
    let js = repo_file("static/app.js");
    let settings = function_body(&js, "async function loadProjectSettings(");
    assert!(
        settings.contains("workflowSetup.review_prompt_required === true ||"),
        "review-only onboarding must remain visible while landing discovery is deferred; loadProjectSettings:\n{settings}"
    );
}

#[test]
fn frontend_project_mutation_refreshes_do_not_reuse_stale_list_request() {
    let js = repo_file("static/app.js");
    assert_eq!(
        js.matches("loadProjects({ force: true })").count(),
        2,
        "sync and create must both request a fresh project list after mutating"
    );

    let fetch = function_body(&js, "function fetchProjects(");
    assert!(
        fetch.contains("projectsLoadGeneration"),
        "a forced refresh must invalidate older project-list requests; fetchProjects:\n{fetch}"
    );
    let load = function_body(&js, "async function loadProjects(");
    assert!(
        load.contains("projectsLoadGeneration"),
        "a late project-list response must not render over a newer refresh; loadProjects:\n{load}"
    );
    assert!(
        load.contains("} catch (e) {\n    if (generation === projectsLoadGeneration) {"),
        "a superseded project-list failure must not overwrite the current error state; loadProjects:\n{load}"
    );
}

#[test]
fn frontend_all_projects_board_loads_are_generation_scoped() {
    let js = repo_file("static/app.js");
    let load = function_body(&js, "async function loadAllProjectsBoard()");
    assert!(
        load.contains("allProjectsBoardGeneration"),
        "same-view board loads must be generation-scoped so older responses cannot render last; loadAllProjectsBoard:\n{load}"
    );
    assert!(
        load.contains("projectsGeneration === projectsLoadGeneration"),
        "board payload project metadata must not overwrite a newer project-list generation; loadAllProjectsBoard:\n{load}"
    );
}

fn strip_gjs_log_prefix(raw: &str) -> String {
    const PREFIX: &str = "Gjs-Console-Message: ";
    raw.lines()
        .map(|line| {
            let Some(rest) = line.strip_prefix(PREFIX) else {
                return line.to_owned();
            };
            match rest.find(": ") {
                Some(index) => rest[index + 2..].to_owned(),
                None => line.to_owned(),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn frontend_initial_provider_model_load_is_reused_at_runtime() {
    let js = repo_file("static/app.js");
    let loader = function_body(&js, "async function loadProvidersAndModels(projectId)");
    let settings = function_body(&js, "async function loadCoordinatorChatSettings(");
    let harness = format!("{}\n{}\n{}\n{}", PREAMBLE, loader, settings, ASSERTIONS);
    let harness_path = std::env::temp_dir().join(format!(
        "opencode-board-startup-runtime-{}.js",
        Uuid::new_v4()
    ));
    std::fs::write(&harness_path, harness)
        .unwrap_or_else(|e| panic!("failed to write runtime harness: {e}"));

    let output = match Command::new("node").arg(&harness_path).output() {
        Ok(output) => output,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            match Command::new("gjs").arg(&harness_path).output() {
                Ok(output) => output,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    eprintln!(
                        "skipping runtime provider/model regression: neither node nor gjs found"
                    );
                    let _ = std::fs::remove_file(&harness_path);
                    return;
                }
                Err(e) => panic!("failed to spawn gjs runtime harness: {e}"),
            }
        }
        Err(e) => panic!("failed to spawn node runtime harness: {e}"),
    };
    let raw_stdout = String::from_utf8_lossy(&output.stdout);
    let raw_stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = strip_gjs_log_prefix(&raw_stdout);
    let stderr = strip_gjs_log_prefix(&raw_stderr);
    let _ = std::fs::remove_file(&harness_path);
    // gjs writes console.log to stderr with a "Gjs-Console-Message: " prefix,
    // while node writes it to stdout; accept the marker from either stream.
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        output.status.success() && combined.contains("STARTUP_RUNTIME_OK"),
        "runtime provider/model regression failed (status: {}):\nstdout:\n{}\nstderr:\n{}",
        output.status,
        stdout,
        stderr
    );
}

const PREAMBLE: &str = r#"
let currentProjectId = "p";
let projectSelectionGeneration = 1;
let providersModelsGeneration = 0;
const providersModelsInFlight = new Map();
let allProviders = [];
let allModels = [];
let isAllProjectsView = false;
let providerRequests = 0;
let modelRequests = 0;
function asArray(data, key) {
  if (Array.isArray(data)) return data;
  return data && Array.isArray(data[key]) ? data[key] : [];
}
function fetchJson(url) {
  if (url.endsWith("/opencode/providers")) {
    providerRequests += 1;
    return Promise.resolve({ providers: [{ id: "provider" }] });
  }
  if (url.endsWith("/opencode/models")) {
    modelRequests += 1;
    return Promise.resolve({ models: [{ id: "model" }] });
  }
  if (url.endsWith("/coordinator-chat/settings")) {
    return Promise.resolve({ provider_id: "provider", model_id: "model", agent_slug: "build" });
  }
  return Promise.reject(new Error("unexpected URL " + url));
}
function coordinatorChatIsCurrent() { return true; }
function populateChatProviderSelect() {}
function populateChatModelSelect() {}
function populateChatAgentSelect() {}
function $(id) { return null; }
"#;

const ASSERTIONS: &str = r#"
(async function () {
  const initial = loadProvidersAndModels("p");
  await initial;
  await loadCoordinatorChatSettings("p", 1, initial);
  if (providerRequests !== 1 || modelRequests !== 1) {
    throw new Error("initial selection must reuse its provider/model promise; requests=" + providerRequests + "/" + modelRequests);
  }
  await loadProvidersAndModels("p");
  if (providerRequests !== 2 || modelRequests !== 2) {
    throw new Error("a later independent load must fetch fresh data; requests=" + providerRequests + "/" + modelRequests);
  }
  if (typeof print === "function") print("STARTUP_RUNTIME_OK");
  else console.log("STARTUP_RUNTIME_OK");
})().catch(function (error) {
  console.error(error && error.stack ? error.stack : error);
  if (typeof process !== "undefined") process.exitCode = 1;
  else if (typeof quit === "function") quit(1);
});
"#;
