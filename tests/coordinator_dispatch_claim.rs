//! RED-phase integration tests for coordinator duplicate-dispatch prevention:
//! atomic per-card claim + tick singleflight (card aaecb81b).
//!
//! Contract under test:
//! - Overlapping coordinator ticks (background loop + POST /api/coordinator/tick)
//!   must NOT dispatch the same Ready card twice. The dispatch phase must be
//!   serialized/coalesced (singleflight/mutex) AND/OR each Ready card must be
//!   atomically claimed (conditional UPDATE) before any session/worktree is
//!   created, so concurrent ticks honor the claim.
//! - The in-flight dispatch claim is durable (set before pre-worktree/session/
//!   worktree work) and released/cleared reliably on failure, timeout,
//!   cancellation and board restart, so a card can be retried without getting
//!   stuck claimed.
//! - Existing behaviour is preserved: Ready-pending acceptance, per-agent
//!   max_concurrent, project max_in_progress cap, Blocked on dispatch failure,
//!   retry/recovery flows.
//!
//! Harness: in-process Axum app via Config::for_test(<temp sqlite>) + build_app,
//! driven with tower::ServiceExt::oneshot; a fake OpenCode server on loopback
//! that counts POST /api/session and POST /api/worktree calls and can inject
//! delays/failures to widen the race window. Mirrors tests/coordinator.rs and
//! tests/max_in_progress.rs.

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use sqlx::Row;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
// base64("opencode:testpw") == "b3BlbmNvZGU6dGVzdHB3"
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";

// ---------------------------------------------------------------------------
// Temp dirs / DB
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-dispatch-claim-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-dispatch-claim-root-{}",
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

// ---------------------------------------------------------------------------
// Fake OpenCode server with delay/failure injection for race-window widening
// ---------------------------------------------------------------------------

struct FakeState {
    calls: Vec<String>,
    active: HashSet<String>,
    fail_prompt: bool,
    session_counter: u32,
    worktree_counter: u32,
    worktree_dir: String,
    project_list: Value,
    transcript_mode: String,
    /// Delay (ms) before responding to POST /api/session and POST /api/worktree.
    /// Widens the race window so two concurrent ticks both observe the card as
    /// unclaimed (no session_id) before either writes it.
    create_delay_ms: u64,
    /// When > 0, the next N POST /api/session calls fail with 500.
    fail_next_sessions: u32,
    /// When > 0, the next N POST /api/worktree calls fail with 500.
    fail_next_worktrees: u32,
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

async fn fake_worktree(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let (worktree_dir, delay_ms, should_fail) = {
        let mut st = state.lock().expect("fake state lock");
        st.calls
            .push(format!("POST /api/worktree {}", body_text(&body)));
        st.worktree_counter += 1;
        let should_fail = st.fail_next_worktrees > 0;
        if should_fail {
            st.fail_next_worktrees -= 1;
        }
        (st.worktree_dir.clone(), st.create_delay_ms, should_fail)
    };
    if delay_ms > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
    }
    if should_fail {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "worktree boom" })),
        ));
    }
    Ok(Json(json!({ "directory": worktree_dir, "name": "task-x" })))
}

async fn fake_create_session(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let (id, delay_ms, should_fail) = {
        let mut st = state.lock().expect("fake state lock");
        st.calls
            .push(format!("POST /api/session {}", body_text(&body)));
        st.session_counter += 1;
        let id = format!("ses_{}", st.session_counter);
        let should_fail = st.fail_next_sessions > 0;
        if should_fail {
            st.fail_next_sessions -= 1;
        } else {
            st.active.insert(id.clone());
        }
        (id, st.create_delay_ms, should_fail)
    };
    if delay_ms > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
    }
    if should_fail {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "session boom" })),
        ));
    }
    Ok(Json(json!({ "id": id })))
}

async fn fake_session_agent(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls
            .push(format!("POST /api/session/{id}/agent {}", body_text(&body)));
    }
    Ok(Json(json!({})))
}

async fn fake_session_model(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls
            .push(format!("POST /api/session/{id}/model {}", body_text(&body)));
    }
    Ok(Json(json!({})))
}

async fn fake_session_prompt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let fail = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!(
            "POST /api/session/{id}/prompt {}",
            body_text(&body)
        ));
        st.fail_prompt
    };
    if fail {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "boom" })),
        ));
    }
    Ok(Json(json!({})))
}

async fn fake_session_messages(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mode = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!("GET /api/session/{id}/message "));
        st.transcript_mode.clone()
    };
    if mode == "fail" {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "transcript unavailable" })),
        ));
    }
    let user = json!({
        "role": "user",
        "content": [{ "type": "text", "text": "work on it" }]
    });
    if mode == "output" {
        return Ok(Json(json!({
            "data": [
                user,
                {
                    "role": "assistant",
                    "content": [{ "type": "text", "text": "all done" }]
                }
            ]
        })));
    }
    Ok(Json(json!({ "data": [user] })))
}

async fn fake_session_active(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mut ids: Vec<String> = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push("GET /api/session/active ".to_owned());
        st.active.iter().cloned().collect()
    };
    ids.sort();
    let data: Vec<Value> = ids.iter().map(|id| json!({ "id": id })).collect();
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

fn spawn_fake_opencode(worktree_dir: &str) -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        calls: Vec::new(),
        active: HashSet::new(),
        fail_prompt: false,
        session_counter: 0,
        worktree_counter: 0,
        worktree_dir: worktree_dir.to_owned(),
        project_list: json!([]),
        transcript_mode: "fail".to_owned(),
        create_delay_ms: 0,
        fail_next_sessions: 0,
        fail_next_worktrees: 0,
    }));
    let app = Router::new()
        .route("/api/worktree", post(fake_worktree))
        .route("/api/session", post(fake_create_session))
        .route("/api/session/active", get(fake_session_active))
        .route("/api/session/{id}/agent", post(fake_session_agent))
        .route("/api/session/{id}/model", post(fake_session_model))
        .route("/api/session/{id}/prompt", post(fake_session_prompt))
        .route("/api/session/{id}/message", get(fake_session_messages))
        .route("/api/info", get(fake_info))
        .route("/api/project", get(fake_project))
        .with_state(state.clone());

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("fake opencode should bind");
    let addr = listener
        .local_addr()
        .expect("fake opencode should have a local addr");
    listener
        .set_nonblocking(true)
        .expect("fake opencode listener should be nonblocking");
    let listener =
        tokio::net::TcpListener::from_std(listener).expect("fake opencode should convert listener");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://127.0.0.1:{}", addr.port()), state)
}

// ---------------------------------------------------------------------------
// App helpers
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

struct Setup {
    app: Router,
    cookie: String,
    dir: PathBuf,
    project_id: String,
    fake: Arc<Mutex<FakeState>>,
    fake_url: String,
    db_url: String,
}

async fn setup() -> Setup {
    let root = temp_project_root();
    let dir = project_dir(&root, "alpha");
    make_git_dir(&dir);
    let worktree_dir = root.join("worktree-task-x").display().to_string();
    let (fake_url, fake) = spawn_fake_opencode(&worktree_dir);

    let db_url = temp_database_url();
    let mut config = Config::for_test(&db_url);
    config.opencode_url = fake_url.clone();
    config.opencode_password = Some("testpw".to_owned());
    let app = build_app(config).await.expect("build_app should succeed");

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

    let (status, _h, project) = post_json(
        app.clone(),
        "/api/projects",
        &json!({ "name": "Alpha", "directory": dir.display().to_string() }),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create project should succeed, got: {project}"
    );
    let project_id = project["id"]
        .as_str()
        .unwrap_or_else(|| panic!("project should have a string id, got: {project}"))
        .to_owned();

    Setup {
        app,
        cookie,
        dir,
        project_id,
        fake,
        fake_url,
        db_url,
    }
}

/// Sync the project with the fake OpenCode server so the project row gains an
/// opencode_project_id, enabling worktree creation on dispatch.
async fn sync_project_with_opencode_id(s: &Setup, oc_id: &str) {
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.project_list = json!([{ "id": oc_id, "canonical": s.dir.display().to_string() }]);
    }
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/projects/sync",
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "sync should succeed, got: {body}");
}

// ---------------------------------------------------------------------------
// Board / card / agent helpers
// ---------------------------------------------------------------------------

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

async fn card_kind(app: Router, cookie: &str, project_id: &str, card_id: &str) -> String {
    let board = get_board_ok(app, cookie, project_id).await;
    for list in lists(&board) {
        let kind = list["kind"]
            .as_str()
            .unwrap_or_else(|| panic!("list should have kind, got: {list}"))
            .to_owned();
        let cards = list["cards"]
            .as_array()
            .expect("list.cards should be an array");
        for card in cards {
            let id = card
                .as_str()
                .map(str::to_owned)
                .or_else(|| card["id"].as_str().map(str::to_owned))
                .unwrap_or_else(|| panic!("board card should have an id, got: {card}"));
            if id == card_id {
                return kind;
            }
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

async fn create_ready_card(
    app: Router,
    cookie: &str,
    project_id: &str,
    title: &str,
    description: &str,
) -> String {
    let card = create_card_ok(app.clone(), cookie, project_id, title, description).await;
    let card_id = card["id"]
        .as_str()
        .unwrap_or_else(|| panic!("card should have a string id, got: {card}"))
        .to_owned();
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

async fn create_agent_ok(app: Router, cookie: &str, project_id: &str, payload: &Value) -> Value {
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
    let mut md = String::from(
        "---
",
    );
    if let Some(v) = payload.get("description").and_then(Value::as_str) {
        md.push_str(&format!(
            "description: {v}
"
        ));
    }
    if let Some(v) = payload.get("mode").and_then(Value::as_str) {
        md.push_str(&format!(
            "mode: {v}
"
        ));
    }
    match (
        payload.get("provider_id").and_then(Value::as_str),
        payload.get("model_id").and_then(Value::as_str),
    ) {
        (Some(provider), Some(model)) => {
            let variant = payload.get("variant").and_then(Value::as_str).unwrap_or("");
            if variant.is_empty() {
                md.push_str(&format!(
                    "model: {provider}/{model}
"
                ));
            } else {
                md.push_str(&format!(
                    "model: {provider}/{model}#{variant}
"
                ));
            }
        }
        (None, Some(model)) => md.push_str(&format!(
            "model: {model}
"
        )),
        _ => {}
    }
    if payload.get("enabled") == Some(&Value::Bool(false)) {
        md.push_str(
            "disable: true
",
        );
    }
    if let Some(v) = payload.get("max_concurrent").and_then(Value::as_i64) {
        md.push_str(&format!(
            "max_concurrent: {v}
"
        ));
    }
    md.push_str(
        "---

",
    );
    let agents_dir = std::path::Path::new(&directory)
        .join(".opencode")
        .join("agents");
    std::fs::create_dir_all(&agents_dir).expect("agents dir should be creatable");
    std::fs::write(agents_dir.join(format!("{slug}.md")), md)
        .expect("agent file should be writable");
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
        "max_concurrent": max_concurrent,
    })
}

async fn put_project_settings_ok(s: &Setup, payload: &Value) -> Value {
    let (status, _h, body) = put_json(
        s.app.clone(),
        &format!("/api/projects/{}/settings", s.project_id),
        payload,
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "PUT project settings should succeed, got status {status} body: {body}"
    );
    body
}

async fn tick_raw(app: Router, cookie: &str) -> (StatusCode, Value) {
    let (status, _h, body) =
        post_json(app, "/api/coordinator/tick", &json!({}), Some(cookie)).await;
    (status, body)
}

async fn tick_ok(app: Router, cookie: &str) -> Value {
    let (status, body) = tick_raw(app, cookie).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "tick should succeed, got status {status} body: {body}"
    );
    body
}

// ---------------------------------------------------------------------------
// Fake call counting helpers
// ---------------------------------------------------------------------------

fn fake_calls(fake: &Arc<Mutex<FakeState>>) -> Vec<String> {
    fake.lock().expect("fake state lock").calls.clone()
}

fn session_create_count(fake: &Arc<Mutex<FakeState>>) -> usize {
    fake_calls(fake)
        .iter()
        .filter(|c| c.starts_with("POST /api/session "))
        .count()
}

fn worktree_create_count(fake: &Arc<Mutex<FakeState>>) -> usize {
    fake_calls(fake)
        .iter()
        .filter(|c| c.starts_with("POST /api/worktree "))
        .count()
}

// ---------------------------------------------------------------------------
// Direct SQLite helpers
// ---------------------------------------------------------------------------

async fn db_pool(s: &Setup) -> sqlx::SqlitePool {
    sqlx::SqlitePool::connect(&s.db_url)
        .await
        .expect("test should be able to open the temp database")
}

async fn card_session_id(s: &Setup, card_id: &str) -> Option<String> {
    let pool = db_pool(s).await;
    let row = sqlx::query("SELECT session_id FROM cards WHERE id = ?")
        .bind(card_id)
        .fetch_one(&pool)
        .await
        .expect("card row should exist");
    let sid: Option<String> = row.get("session_id");
    pool.close().await;
    sid
}

// ---------------------------------------------------------------------------
// Test (a): Two overlapping ticks dispatch the same Ready card exactly once
// ---------------------------------------------------------------------------

#[tokio::test]
async fn overlapping_ticks_dispatch_same_ready_card_only_once() {
    let s = setup().await;
    sync_project_with_opencode_id(&s, "oc-alpha-1").await;

    let _agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &agent_payload("fast-coder", 4),
    )
    .await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Fix the parser",
        "Handle empty input",
    )
    .await;

    // Widen the race window: delay session/worktree creation so two concurrent
    // ticks both observe the card as unclaimed (no session_id) before either
    // writes it back.
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.create_delay_ms = 300;
    }

    // Fire two overlapping ticks concurrently (simulating the background
    // coordinator loop overlapping with a manual "Tick now").
    let app_a = s.app.clone();
    let app_b = s.app.clone();
    let cookie_a = s.cookie.clone();
    let cookie_b = s.cookie.clone();
    let (res_a, res_b) = tokio::join!(tick_raw(app_a, &cookie_a), tick_raw(app_b, &cookie_b));

    // Both ticks should succeed (200).
    assert_eq!(
        res_a.0,
        StatusCode::OK,
        "tick A should succeed: {:?}",
        res_a.1
    );
    assert_eq!(
        res_b.0,
        StatusCode::OK,
        "tick B should succeed: {:?}",
        res_b.1
    );

    // THE CORE ASSERTION: exactly ONE session and ONE worktree must be created,
    // not two. On current code (no claim/singleflight), both ticks select the
    // same Ready card (neither has written session_id yet) and both dispatch,
    // creating 2 sessions and 2 worktrees.
    let session_count = session_create_count(&s.fake);
    let worktree_count = worktree_create_count(&s.fake);
    assert_eq!(
        session_count, 1,
        "overlapping ticks must create exactly ONE session for the same Ready card,          got {session_count}; calls: {:?}",
        fake_calls(&s.fake)
    );
    assert_eq!(
        worktree_count, 1,
        "overlapping ticks must create exactly ONE worktree for the same Ready card,          got {worktree_count}; calls: {:?}",
        fake_calls(&s.fake)
    );

    // The card must have exactly one session_id and attempts == 1.
    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert!(
        card["session_id"].is_string(),
        "card should have a session_id after dispatch: {card}"
    );
    assert_eq!(
        card["attempts"],
        json!(1),
        "card should have exactly 1 attempt after one effective dispatch: {card}"
    );

    // The combined dispatched count across both ticks must be exactly 1.
    let dispatched_a = res_a.1["dispatched"].as_u64().unwrap_or(0);
    let dispatched_b = res_b.1["dispatched"].as_u64().unwrap_or(0);
    assert_eq!(
        dispatched_a + dispatched_b,
        1,
        "exactly one tick should report a dispatch; A={dispatched_a} B={dispatched_b}          (A body: {:?}, B body: {:?})",
        res_a.1, res_b.1
    );
}

// ---------------------------------------------------------------------------
// Test (b): Concurrent ticks respect the project max_in_progress cap
// ---------------------------------------------------------------------------

#[tokio::test]
async fn concurrent_ticks_respect_max_in_progress_cap() {
    let s = setup().await;
    sync_project_with_opencode_id(&s, "oc-alpha-1").await;

    let _agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &agent_payload("fast-coder", 4),
    )
    .await;

    // Cap the project at 1 active ticket.
    put_project_settings_ok(&s, &json!({"ticket_start": {"max_in_progress": 1}})).await;

    // Two Ready cards.
    let card1 = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Card one",
        "First card",
    )
    .await;
    let card2 = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Card two",
        "Second card",
    )
    .await;

    // Widen the race window.
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.create_delay_ms = 300;
    }

    // Fire two overlapping ticks concurrently.
    let app_a = s.app.clone();
    let app_b = s.app.clone();
    let cookie_a = s.cookie.clone();
    let cookie_b = s.cookie.clone();
    let (res_a, res_b) = tokio::join!(tick_raw(app_a, &cookie_a), tick_raw(app_b, &cookie_b));

    assert_eq!(
        res_a.0,
        StatusCode::OK,
        "tick A should succeed: {:?}",
        res_a.1
    );
    assert_eq!(
        res_b.0,
        StatusCode::OK,
        "tick B should succeed: {:?}",
        res_b.1
    );

    // With max_in_progress=1, AT MOST one card total may be dispatched across
    // both overlapping ticks. On current code, both ticks can observe 0 active
    // cards before either writes session_id, and both dispatch (potentially the
    // same card twice, or both cards), violating the cap.
    let total_sessions = session_create_count(&s.fake);
    assert!(
        total_sessions <= 1,
        "max_in_progress=1 must allow at most 1 session across concurrent ticks,          got {total_sessions}; calls: {:?}",
        fake_calls(&s.fake)
    );

    // At most one of the two cards may have a session_id.
    let sid1 = card_session_id(&s, &card1).await;
    let sid2 = card_session_id(&s, &card2).await;
    let cards_with_session = [sid1.is_some(), sid2.is_some()]
        .iter()
        .filter(|has| **has)
        .count();
    assert!(
        cards_with_session <= 1,
        "max_in_progress=1 must leave at most 1 card with a session, got {cards_with_session}          (card1 session: {sid1:?}, card2 session: {sid2:?})"
    );
}

// ---------------------------------------------------------------------------
// Test (c): A failed dispatch clears the claim so the card can be retried
// ---------------------------------------------------------------------------

#[tokio::test]
async fn failed_dispatch_clears_claim_for_retry() {
    let s = setup().await;
    sync_project_with_opencode_id(&s, "oc-alpha-1").await;

    let _agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &agent_payload("fast-coder", 4),
    )
    .await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Retry me",
        "First attempt fails",
    )
    .await;

    // Make the first session creation fail.
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.fail_next_sessions = 1;
    }

    // First tick: dispatch fails -> card goes to Blocked.
    let first = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(first["failed"], json!(1), "first tick should fail: {first}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "blocked",
        "card should be Blocked after dispatch failure"
    );

    // Move the card back to Ready for retry.
    let board = get_board_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    let ready_id = list_id_by_kind(&board, "ready");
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
        "moving card back to Ready should succeed, got: {body}"
    );

    // Second tick: retry must succeed. If a stale claim were left behind by the
    // failed dispatch, the card would be stuck and no session would be created.
    let sessions_before = session_create_count(&s.fake);
    let second = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        second["dispatched"],
        json!(1),
        "retry tick should dispatch the card: {second}"
    );
    let sessions_after = session_create_count(&s.fake);
    assert!(
        sessions_after > sessions_before,
        "retry must create a new session after the previous dispatch failed;          before={sessions_before} after={sessions_after}; calls: {:?}",
        fake_calls(&s.fake)
    );

    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert!(
        card["session_id"].is_string(),
        "card should have a session_id after successful retry: {card}"
    );
}

// ---------------------------------------------------------------------------
// Test (d): Board restart (fresh build_app over same DB) leaves no stale claim
// ---------------------------------------------------------------------------

#[tokio::test]
async fn board_restart_leaves_no_stale_claim() {
    let s = setup().await;
    sync_project_with_opencode_id(&s, "oc-alpha-1").await;

    let _agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &agent_payload("fast-coder", 4),
    )
    .await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Restart me",
        "Dispatch after restart",
    )
    .await;

    // Seed a durable in-flight dispatch claim left behind by a dead board
    // process (unexpired lease, so only startup reconciliation can clear it).
    let seeded_pool = db_pool(&s).await;
    let stale_lease = (chrono::Utc::now() + chrono::Duration::seconds(600)).to_rfc3339();
    let seeded = sqlx::query(
        "UPDATE cards SET dispatch_claim = ?, dispatch_claim_owner = ?, \
         dispatch_lease_expires_at = ? WHERE id = ?",
    )
    .bind("stale-claim-token")
    .bind("dead-process-owner")
    .bind(&stale_lease)
    .bind(&card_id)
    .execute(&seeded_pool)
    .await
    .expect("seeding stale dispatch claim should succeed");
    assert_eq!(seeded.rows_affected(), 1, "stale claim should be seeded");
    seeded_pool.close().await;

    // Build a FRESH app over the SAME database (simulating a board restart).
    // Any in-memory claim state is gone; the durable DB claim seeded above must
    // be cleared on startup so the card is dispatchable again.
    let mut config = Config::for_test(&s.db_url);
    config.opencode_url = s.fake_url.clone();
    config.opencode_password = Some("testpw".to_owned());
    let app2 = build_app(config)
        .await
        .expect("second build_app should succeed");

    // Log in on the fresh app (the users table persists in the DB).
    let (status, headers, body) = post_json(
        app2.clone(),
        "/api/auth/login",
        &json!({ "email": EMAIL, "password": PASSWORD }),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "login on restarted app should succeed, got: {body}"
    );
    let cookie2 = session_cookie_pair(&headers);

    // Startup reconciliation must have cleared the stale durable claim.
    let after_restart_pool = db_pool(&s).await;
    let claim_row = sqlx::query(
        "SELECT dispatch_claim, dispatch_claim_owner, dispatch_lease_expires_at \
         FROM cards WHERE id = ?",
    )
    .bind(&card_id)
    .fetch_one(&after_restart_pool)
    .await
    .expect("card row should exist after restart");
    let claim: Option<String> = claim_row.get("dispatch_claim");
    let claim_owner: Option<String> = claim_row.get("dispatch_claim_owner");
    let lease: Option<String> = claim_row.get("dispatch_lease_expires_at");
    after_restart_pool.close().await;
    assert!(
        claim.is_none() && claim_owner.is_none() && lease.is_none(),
        "startup must clear stale dispatch claim columns, got claim={claim:?} owner={claim_owner:?} lease={lease:?}"
    );

    // The card should still be Ready with no session_id (dispatch never ran).
    let card = fetch_card_ok(app2.clone(), &cookie2, &card_id).await;
    assert!(
        card["session_id"].is_null(),
        "precondition: card should have no session_id before dispatch: {card}"
    );

    // Tick on the restarted app: the card must be dispatchable (no stale claim
    // blocking it). Without startup clearing, the unexpired seeded claim would
    // keep the card stuck claimed and this assertion would fail.
    let sessions_before = session_create_count(&s.fake);
    let tick = tick_ok(app2.clone(), &cookie2).await;
    assert_eq!(
        tick["dispatched"],
        json!(1),
        "card must be dispatchable after board restart (no stale claim): {tick}"
    );
    let sessions_after = session_create_count(&s.fake);
    assert!(
        sessions_after > sessions_before,
        "restart tick must create a session; before={sessions_before} after={sessions_after}"
    );

    let card = fetch_card_ok(app2.clone(), &cookie2, &card_id).await;
    assert!(
        card["session_id"].is_string(),
        "card should have a session_id after post-restart dispatch: {card}"
    );
}
