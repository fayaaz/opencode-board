//! Regression coverage for the CPU/request spike when the board page is
//! refreshed.
//!
//! A browser refresh must not turn into an unbounded fan-out of upstream
//! OpenCode calls or duplicate API requests:
//! - project list / board serialization use stored SQLite metadata only
//!   (host-file workflow/landing discovery stays on the explicit settings
//!   endpoint and is computed once per request there);
//! - pending-question/permission inbox endpoints only probe card sessions that
//!   can still be live (Done-card history must not grow the fan-out);
//! - the frontend startup path requests `/api/projects` once, runs independent
//!   loaders concurrently, and does not fetch full project settings/discovery
//!   on the initial selection.

use axum::body::Body;
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::get;
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::io::ErrorKind;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-refresh-perf-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-refresh-perf-root-{}",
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

// ---------------------------------------------------------------------------
// 1. Project list / board must not perform host-file discovery
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct FileReadFake {
    reads: Arc<AtomicUsize>,
}

async fn fake_file_read(
    State(state): State<FileReadFake>,
    AxumPath(_path): AxumPath<String>,
) -> StatusCode {
    state.reads.fetch_add(1, Ordering::SeqCst);
    StatusCode::NOT_FOUND
}

async fn spawn_file_read_fake() -> (String, Arc<AtomicUsize>) {
    let reads = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route("/api/fs/read/{*path}", get(fake_file_read))
        .with_state(FileReadFake {
            reads: reads.clone(),
        });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fake OpenCode should bind");
    let addr = listener.local_addr().expect("fake OpenCode address");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://127.0.0.1:{}", addr.port()), reads)
}

#[tokio::test]
async fn project_list_and_board_avoid_host_file_discovery() {
    let root = temp_project_root();
    let (fake_url, file_reads) = spawn_file_read_fake().await;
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

    let mut unconfigured_project_id = None;
    for (index, name) in ["alpha", "beta", "gamma", "delta"].into_iter().enumerate() {
        let directory = root.join(name);
        std::fs::create_dir_all(&directory).expect("project directory should be creatable");
        let directory = std::fs::canonicalize(directory).expect("directory canonicalizes");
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
            .all(|project| project["landing_settings"]["strategy"] == json!("merge")),
        "stored landing metadata must remain available: {projects}"
    );

    let unconfigured_project_id = unconfigured_project_id.expect("unconfigured project id");
    let stored_project = projects
        .as_array()
        .expect("projects array")
        .iter()
        .find(|project| project["id"].as_str() == Some(unconfigured_project_id.as_str()))
        .expect("unconfigured project should be listed");
    let stored_setup = &stored_project["workflow_setup"];
    assert_eq!(
        stored_setup["discovery_pending"],
        json!(true),
        "project-list workflow discovery must be marked deferred: {stored_setup}"
    );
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

    file_reads.store(0, Ordering::SeqCst);
    let (status, _headers, board) = get_json(
        app.clone(),
        &format!("/api/projects/{unconfigured_project_id}/board"),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "board: {board}");
    assert_eq!(
        file_reads.load(Ordering::SeqCst),
        0,
        "GET /api/projects/{{id}}/board must not perform host-file discovery"
    );

    file_reads.store(0, Ordering::SeqCst);
    let (status, _headers, settings) = get_json(
        app.clone(),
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
        "explicit settings discovery should still read host guidance"
    );
    assert!(
        lazy_reads <= 7,
        "explicit settings should share one bounded discovery pass, not repeat it for each section; reads: {lazy_reads}"
    );
}

// ---------------------------------------------------------------------------
// 2. Inbox refresh must not fan out across Done-card session history
// ---------------------------------------------------------------------------

#[derive(Default)]
struct InboxFakeState {
    permission_list_calls: usize,
    location_headers: Vec<String>,
    session_permission_calls: Vec<String>,
    session_form_calls: Vec<String>,
}

#[derive(Clone)]
struct InboxFake {
    state: Arc<Mutex<InboxFakeState>>,
}

async fn fake_permission_list(
    State(fake): State<InboxFake>,
    headers: HeaderMap,
) -> (StatusCode, axum::Json<Value>) {
    let directory = headers
        .get("x-opencode-directory")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let mut st = fake.state.lock().expect("fake state lock");
    st.permission_list_calls += 1;
    st.location_headers.push(directory.clone());
    if directory == "/tmp/opencode-board-refresh-active-wt" {
        return (
            StatusCode::OK,
            axum::Json(json!({
                "data": [{
                    "id": "perm_active",
                    "sessionID": "active_ses",
                    "action": "shell",
                    "resources": ["cargo test"]
                }]
            })),
        );
    }
    (StatusCode::OK, axum::Json(json!({ "data": [] })))
}

async fn fake_session_permission(
    State(fake): State<InboxFake>,
    AxumPath(id): AxumPath<String>,
) -> (StatusCode, axum::Json<Value>) {
    fake.state
        .lock()
        .expect("fake state lock")
        .session_permission_calls
        .push(id);
    (StatusCode::OK, axum::Json(json!({ "data": [] })))
}

async fn fake_session_form(
    State(fake): State<InboxFake>,
    AxumPath(id): AxumPath<String>,
) -> (StatusCode, axum::Json<Value>) {
    fake.state
        .lock()
        .expect("fake state lock")
        .session_form_calls
        .push(id.clone());
    if id == "active_ses" {
        return (
            StatusCode::OK,
            axum::Json(json!({
                "data": [{
                    "id": "frm_active",
                    "sessionID": "active_ses",
                    "title": "Active question",
                    "fields": [{ "key": "q0", "description": "Which branch?" }]
                }]
            })),
        );
    }
    (StatusCode::OK, axum::Json(json!({ "data": [] })))
}

async fn fake_global_empty(State(_fake): State<InboxFake>) -> axum::Json<Value> {
    axum::Json(json!({ "data": [] }))
}

async fn spawn_inbox_fake() -> (String, Arc<Mutex<InboxFakeState>>) {
    let state = Arc::new(Mutex::new(InboxFakeState::default()));
    let app = Router::new()
        .route("/api/permission/request", get(fake_permission_list))
        .route("/api/session/{id}/permission", get(fake_session_permission))
        .route("/api/session/{id}/form", get(fake_session_form))
        .route("/api/form", get(fake_global_empty))
        .route("/api/question/request", get(fake_global_empty))
        .with_state(InboxFake {
            state: state.clone(),
        });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fake OpenCode should bind");
    let addr = listener.local_addr().expect("fake OpenCode address");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://127.0.0.1:{}", addr.port()), state)
}

#[tokio::test]
async fn inbox_refresh_skips_done_card_session_history() {
    let root = temp_project_root();
    let db_url = temp_database_url();
    let (fake_url, fake_state) = spawn_inbox_fake().await;
    let mut config = Config::for_test(&db_url);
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

    let directory = root.join("inbox");
    std::fs::create_dir_all(&directory).expect("project directory should be creatable");
    let directory = std::fs::canonicalize(directory).expect("directory canonicalizes");
    let (status, _headers, project) = post_json(
        app.clone(),
        "/api/projects",
        &json!({ "name": "inbox", "directory": directory.display().to_string() }),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create project: {project}");
    let project_id = project["id"].as_str().expect("project id").to_owned();

    let pool = sqlx::SqlitePool::connect(&db_url)
        .await
        .expect("test database should connect");
    let done_list_id: String =
        sqlx::query_scalar("SELECT id FROM lists WHERE project_id = ? AND kind = 'done'")
            .bind(&project_id)
            .fetch_one(&pool)
            .await
            .expect("done list");
    let in_progress_list_id: String =
        sqlx::query_scalar("SELECT id FROM lists WHERE project_id = ? AND kind = 'in_progress'")
            .bind(&project_id)
            .fetch_one(&pool)
            .await
            .expect("in_progress list");

    // 20 finished cards retain their historical sessions; only the active
    // In-Progress card can still have a pending permission/question.
    for index in 0..20 {
        let (status, _headers, card) = post_json(
            app.clone(),
            "/api/cards",
            &json!({ "project_id": project_id, "title": format!("done {index}") }),
            Some(&cookie),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "create done card: {card}");
        let card_id = card["id"].as_str().expect("card id");
        sqlx::query("UPDATE cards SET list_id = ?, session_id = ?, worktree_dir = ? WHERE id = ?")
            .bind(&done_list_id)
            .bind(format!("done_ses_{index}"))
            .bind(format!("/tmp/opencode-board-refresh-done-wt-{index}"))
            .bind(card_id)
            .execute(&pool)
            .await
            .expect("mark done card with historical session");
    }
    let (status, _headers, active_card) = post_json(
        app.clone(),
        "/api/cards",
        &json!({ "project_id": project_id, "title": "active" }),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create active card: {active_card}"
    );
    let active_card_id = active_card["id"].as_str().expect("active card id");
    sqlx::query("UPDATE cards SET list_id = ?, session_id = ?, worktree_dir = ? WHERE id = ?")
        .bind(&in_progress_list_id)
        .bind("active_ses")
        .bind("/tmp/opencode-board-refresh-active-wt")
        .bind(active_card_id)
        .execute(&pool)
        .await
        .expect("mark active card");
    pool.close().await;

    let (status, _headers, questions) =
        get_json(app.clone(), "/api/opencode/questions", Some(&cookie)).await;
    assert_eq!(status, StatusCode::OK, "questions: {questions}");
    assert!(
        questions.to_string().contains("frm_active"),
        "active card's pending form should still surface: {questions}"
    );
    {
        let st = fake_state.lock().expect("fake state lock");
        assert_eq!(
            st.session_form_calls,
            vec!["active_ses".to_owned()],
            "questions listing must probe only the active session, not Done history"
        );
    }

    let (status, _headers, permissions) =
        get_json(app.clone(), "/api/opencode/permissions", Some(&cookie)).await;
    assert_eq!(status, StatusCode::OK, "permissions: {permissions}");
    assert!(
        permissions.to_string().contains("perm_active"),
        "active card's pending permission should still surface: {permissions}"
    );
    {
        let st = fake_state.lock().expect("fake state lock");
        assert!(
            st.session_permission_calls.is_empty(),
            "a successful location-scoped fetch must not fall back per session: {:?}",
            st.session_permission_calls
        );
        assert!(
            st.permission_list_calls <= 2,
            "permission listing must fetch global + active location only, got {} calls: {:?}",
            st.permission_list_calls,
            st.location_headers
        );
        assert!(
            st.location_headers
                .iter()
                .all(|dir| !dir.contains("done-wt")),
            "permission listing must not fetch Done-card worktree locations: {:?}",
            st.location_headers
        );
    }
}

// ---------------------------------------------------------------------------
// 3. Frontend startup: one /api/projects, parallel loaders, no /settings fetch
// ---------------------------------------------------------------------------

const HARNESS_STUB: &str = r##"
globalThis.localStorage = { getItem: () => null, setItem: () => {}, removeItem: () => {} };
globalThis.navigator = {};
function makeEl(id) {
  const el = {
    id: id || "",
    dataset: {},
    children: [],
    className: "",
    _html: "",
    hidden: false,
    checked: false,
    value: "",
    textContent: "",
    style: {},
    scrollTop: 0,
    scrollHeight: 0,
    clientHeight: 0,
    classList: {
      _s: new Set(),
      add: function (...a) { a.forEach((x) => this._s.add(x)); },
      remove: function (...a) { a.forEach((x) => this._s.delete(x)); },
      toggle: function (x) { if (this._s.has(x)) this._s.delete(x); else this._s.add(x); },
      contains: function (x) { return this._s.has(x); },
    },
  };
  Object.defineProperty(el, "innerHTML", {
    get() { return this._html; },
    set(v) {
      this._html = String(v);
      if (this._html === "") this.children = [];
    },
  });
  el.appendChild = function (c) { this.children.push(c); return c; };
  el.prepend = function (c) { this.children.unshift(c); return c; };
  el.removeChild = function (c) { this.children = this.children.filter((x) => x !== c); return c; };
  el.querySelectorAll = function () { return []; };
  el.querySelector = function () { return null; };
  el.addEventListener = function () {};
  el.setAttribute = function () {};
  el.getAttribute = function () { return null; };
  el.hasAttribute = function () { return false; };
  el.focus = function () {};
  el.blur = function () {};
  el.click = function () {};
  el.remove = function () {};
  el.scrollIntoView = function () {};
  return el;
}
const __elements = new Map();
function __getEl(id) {
  if (!__elements.has(id)) __elements.set(id, makeEl(id));
  return __elements.get(id);
}
globalThis.document = {
  getElementById: (id) => __getEl(id),
  createElement: (tag) => makeEl(tag),
  createTextNode: (text) => ({ textContent: text }),
  querySelector: () => null,
  querySelectorAll: () => [],
  addEventListener: () => {},
  removeEventListener: () => {},
  body: { classList: { add() {}, remove() {} }, appendChild() {} },
  activeElement: null,
  hidden: false,
  visibilityState: "visible",
};
globalThis.window = globalThis;
globalThis.location = { protocol: "http:", host: "127.0.0.1:8787" };
globalThis.window.addEventListener = () => {};
globalThis.window.removeEventListener = () => {};
globalThis.WebSocket = function () {
  this.readyState = 0;
  this.close = () => {};
  this.send = () => {};
};
globalThis.fetch = async () => { throw new Error("unexpected raw fetch in harness"); };
globalThis.setTimeout = () => 1;
globalThis.clearTimeout = () => {};
globalThis.setInterval = () => 1;
globalThis.clearInterval = () => {};
globalThis.requestAnimationFrame = (fn) => { if (typeof fn === "function") fn(); return 1; };
globalThis.cancelAnimationFrame = () => {};
"##;

const HARNESS_DRIVER: &str = r##"
function __show(label, value) {
  const out = typeof value === "string" ? value : JSON.stringify(value);
  const text = "===SECTION:" + label + "===\n" + out + "\n===END:" + label + "===";
  if (typeof print === "function") print(text);
  else console.log(text);
}

globalThis.$ = (id) => document.getElementById(id);
globalThis.setMessage = () => {};
globalThis.renderNotifications = () => {};
globalThis.refreshBoardFilterControls = () => {};
globalThis.renderBoard = () => {};
globalThis.renderBoardNowStrip = () => {};
globalThis.closeDrawer = () => {};
globalThis.closeProjectSettingsModal = () => {};
globalThis.updateDrawerReviewRow = () => {};

async function runStartup() {
  const urls = [];
  const events = [];
  let resolveProjects = null;
  const projectsPromise = new Promise((resolve) => { resolveProjects = resolve; });

  globalThis.fetch = async (url) => {
    const u = String(url);
    urls.push(u);
    if (u === "/api/auth/me") {
      return {
        ok: true,
        json: async () => ({ email: "admin@example.com", name: "Admin", is_admin: false }),
      };
    }
    if (u === "/api/opencode/health") return { ok: true };
    throw new Error("unexpected raw fetch: " + u);
  };
  fetchJson = async (url) => {
    const u = String(url);
    urls.push(u);
    if (u === "/api/projects") return projectsPromise;
    if (u.includes("/coordinator/status")) return { enabled: true, interval_secs: 30 };
    if (u.includes("/opencode/default-model")) return {};
    if (u.includes("/opencode/permissions")) return [];
    if (u.includes("/opencode/questions")) return [];
    if (u.includes("/settings")) return {};
    throw new Error("unexpected fetchJson: " + u);
  };
  globalThis.fetchJson = fetchJson;

  // The independent project-selection loaders are stubbed so this harness
  // only observes the startup request coordination; loadProjectSettings is
  // left real to verify the stored-only initial path.
  loadBoard = async (pid) => { events.push("loadBoard:" + pid); return null; };
  loadAgents = async (pid) => {
    events.push("loadAgents:" + pid);
    agentsByProjectId[String(pid)] = [];
  };
  loadProvidersAndModels = async (pid) => { events.push("payload:" + pid); };
  loadCoordinatorChat = async (pid) => { events.push("chat:" + pid); };

  const initPromise = init();
  await Promise.resolve();
  await Promise.resolve();
  await Promise.resolve();
  await Promise.resolve();
  await Promise.resolve();

  const parallelStarted =
    urls.includes("/api/projects") &&
    urls.some((u) => u.includes("/coordinator/status")) &&
    urls.some((u) => u.includes("/opencode/default-model")) &&
    urls.some((u) => u.includes("/opencode/permissions")) &&
    urls.some((u) => u.includes("/opencode/questions"));

  resolveProjects([
    {
      id: "p1",
      name: "Project One",
      directory: "/tmp/project-one",
      is_git: true,
      settings: { ticket_start: {}, landing: {}, review: {}, workflow_setup: {} },
      ticket_start: {},
      landing_settings: {},
      review: {},
      review_setup: { prompt_required: false },
      workflow_setup: {
        needs_setup: true,
        discovery_pending: true,
        review_prompt_required: false,
      },
    },
  ]);

  await initPromise;
  await Promise.resolve();
  await Promise.resolve();

  return {
    parallelStarted,
    projectListRequests: urls.filter((u) => u === "/api/projects").length,
    settingsRequests: urls.filter((u) => u.includes("/settings")).length,
    urls,
    events,
  };
}

(async () => {
  try {
    const result = await runStartup();
    __show("STARTUP", result);
  } catch (e) {
    __show("STARTUP_ERROR", (e && e.stack) || String(e));
  }
})();
"##;

fn run_startup_harness() -> Option<String> {
    let app_js_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("static/app.js");
    let app_js = std::fs::read_to_string(&app_js_path)
        .unwrap_or_else(|e| panic!("static/app.js should be readable ({e})"));
    let stripped = app_js
        .replace("\nmountChatShells();\n", "\n")
        .replace("\nsetupOpenInOpenCodeMenus();\n", "\n")
        .replace("\nwireEvents();\n", "\n")
        .replace("\nboot();\n", "\n");
    let script = format!("{HARNESS_STUB}\n{stripped}\n{HARNESS_DRIVER}\n");
    let path: PathBuf = std::env::temp_dir().join(format!(
        "opencode-board-refresh-startup-{}.js",
        Uuid::new_v4()
    ));
    std::fs::write(&path, &script).expect("harness script should be writable");

    let run = |program: &str| -> Result<std::process::Output, std::io::Error> {
        Command::new(program).arg(&path).output()
    };
    let result = match run("node") {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            assert!(
                output.status.success(),
                "node harness should run cleanly (status: {}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
                output.status
            );
            Some(format!("{stdout}\n{stderr}"))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => match run("gjs") {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
                let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
                assert!(
                    output.status.success(),
                    "gjs harness should run cleanly (status: {}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
                    output.status
                );
                Some(format!("{stdout}\n{stderr}"))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                eprintln!("skipping JS startup harness: neither `node` nor `gjs` found in PATH");
                None
            }
            Err(e) => panic!("failed to spawn `gjs` for the startup harness: {e}"),
        },
        Err(e) => panic!("failed to spawn `node` for the startup harness: {e}"),
    };
    let _ = std::fs::remove_file(&path);
    result
}

fn harness_section(output: &str, label: &str) -> String {
    let start_marker = format!("===SECTION:{label}===");
    let start = output
        .find(&start_marker)
        .unwrap_or_else(|| panic!("harness output should contain section {label}, got:\n{output}"));
    let rest = &output[start + start_marker.len()..];
    let end = rest.find("===END:").unwrap_or(rest.len());
    rest[..end].trim().to_owned()
}

#[test]
fn frontend_startup_requests_projects_once_and_skips_settings_discovery() {
    let Some(output) = run_startup_harness() else {
        eprintln!("skipping frontend startup harness: no JS runtime");
        return;
    };
    assert!(
        !output.contains("===SECTION:STARTUP_ERROR==="),
        "frontend startup harness errored:\n{output}"
    );
    let section = harness_section(&output, "STARTUP");
    let value: Value =
        serde_json::from_str(&section).unwrap_or_else(|e| panic!("harness JSON ({e}):\n{section}"));
    assert_eq!(
        value["parallelStarted"],
        json!(true),
        "init() should start independent loaders concurrently instead of serializing them: {section}"
    );
    assert_eq!(
        value["projectListRequests"],
        json!(1),
        "initial page load must request GET /api/projects exactly once, got: {section}"
    );
    assert_eq!(
        value["settingsRequests"],
        json!(0),
        "initial project selection must reuse stored project settings, not fetch host-file discovery: {section}"
    );
}
