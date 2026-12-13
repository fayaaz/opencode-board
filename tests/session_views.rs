use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tower::ServiceExt;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
// base64("opencode:testpw") == "b3BlbmNvZGU6dGVzdHB3"
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";

// ---------------------------------------------------------------------------
// Temp dirs / DB (mirroring tests/coordinator.rs)
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-session-views-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-session-views-root-{}",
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

// ---------------------------------------------------------------------------
// Fake OpenCode server (extended coordinator fake pattern)
// ---------------------------------------------------------------------------

struct FakeState {
    calls: Vec<String>,
    active: HashSet<String>,
    session_counter: u32,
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
    let id = {
        let mut st = state.lock().expect("fake state lock");
        st.calls
            .push(format!("POST /api/session {}", body_text(&body)));
        st.session_counter += 1;
        let id = format!("ses_{}", st.session_counter);
        st.active.insert(id.clone());
        id
    };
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
        st.calls.push(format!(
            "POST /api/session/{id}/agent {}",
            body_text(&body)
        ));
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
        st.calls.push(format!(
            "POST /api/session/{id}/model {}",
            body_text(&body)
        ));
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
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!(
            "POST /api/session/{id}/prompt {}",
            body_text(&body)
        ));
    }
    Ok(Json(json!({})))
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

async fn fake_session_message(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls
            .push(format!("GET /api/session/{id}/message "));
    }
    Ok(Json(json!([
        { "id": "m1", "role": "assistant", "content": "hello from session" }
    ])))
}

async fn fake_session_diff(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls
            .push(format!("GET /api/session/{id}/diff "));
    }
    Ok(Json(json!([
        { "file": "src/a.rs", "additions": 3 }
    ])))
}

async fn fake_permission_request(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push("GET /api/permission/request ".to_owned());
    }
    Ok(Json(json!([
        { "id": "perm1", "sessionID": "ses_1", "action": "shell" }
    ])))
}

async fn fake_permission_reply(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath((sid, rid)): AxumPath<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!(
            "POST /api/session/{sid}/permission/{rid}/reply {}",
            body_text(&body)
        ));
    }
    Ok(Json(json!({})))
}

async fn spawn_fake_opencode() -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        calls: Vec::new(),
        active: HashSet::new(),
        session_counter: 0,
    }));
    let app = Router::new()
        .route("/api/session", post(fake_create_session))
        .route("/api/session/active", get(fake_session_active))
        .route("/api/session/{id}/agent", post(fake_session_agent))
        .route("/api/session/{id}/model", post(fake_session_model))
        .route("/api/session/{id}/prompt", post(fake_session_prompt))
        .route("/api/session/{id}/message", get(fake_session_message))
        .route("/api/session/{id}/diff", get(fake_session_diff))
        .route("/api/permission/request", get(fake_permission_request))
        .route(
            "/api/session/{sid}/permission/{rid}/reply",
            post(fake_permission_reply),
        )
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
// App helpers (mirroring tests/coordinator.rs)
// ---------------------------------------------------------------------------

async fn send(app: Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = app
        .oneshot(request)
        .await
        .expect("service should respond");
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

async fn get_json(
    app: Router,
    uri: &str,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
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

struct Setup {
    app: Router,
    cookie: String,
    root: PathBuf,
    dir: PathBuf,
    project_id: String,
    fake: Arc<Mutex<FakeState>>,
}

async fn setup_with_coordinator(
    coordinator_enabled: bool,
    coordinator_interval_secs: u64,
) -> Setup {
    let root = temp_project_root();
    let dir = project_dir(&root, "alpha");
    let (fake_url, fake) = spawn_fake_opencode().await;

    let mut config = Config::for_test(&temp_database_url());
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    config.project_roots = vec![root.clone()];
    config.coordinator_enabled = coordinator_enabled;
    config.coordinator_interval_secs = coordinator_interval_secs;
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
        root,
        dir,
        project_id,
        fake,
    }
}

async fn setup() -> Setup {
    setup_with_coordinator(false, 30).await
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

fn board_kind_of(board: &Value, card_id: &str) -> Option<String> {
    for list in lists(board) {
        let kind = list["kind"].as_str()?;
        let ids = list["cards"]
            .as_array()?
            .iter()
            .filter_map(|card| {
                card.as_str()
                    .map(str::to_owned)
                    .or_else(|| card["id"].as_str().map(str::to_owned))
            })
            .collect::<Vec<String>>();
        if ids.iter().any(|id| id == card_id) {
            return Some(kind.to_owned());
        }
    }
    None
}

async fn card_kind(app: Router, cookie: &str, project_id: &str, card_id: &str) -> String {
    let board = get_board_ok(app, cookie, project_id).await;
    board_kind_of(&board, card_id)
        .unwrap_or_else(|| panic!("card {card_id} not found on board: {board}"))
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

/// Create a card and PATCH it into the Ready list; returns the card id.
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
    // Agents are file-defined: write .opencode/agents/<slug>.md from the
    // payload, then list agents (which syncs files into the read-model).
    let (status, _h, projects) = get_json(app.clone(), "/api/projects", Some(cookie)).await;
    assert_eq!(status, StatusCode::OK, "list projects should succeed, got: {projects}");
    let directory = projects
        .as_array()
        .expect("projects array")
        .iter()
        .find(|p| p["id"].as_str() == Some(project_id))
        .and_then(|p| p["directory"].as_str())
        .expect("project directory")
        .to_owned();
    let slug = payload["slug"].as_str().expect("agent payload slug").to_owned();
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
    let agents_dir = std::path::Path::new(&directory).join(".opencode").join("agents");
    std::fs::create_dir_all(&agents_dir).expect("agents dir should be creatable");
    std::fs::write(agents_dir.join(format!("{slug}.md")), md).expect("agent file should be writable");
    let (status, _h, body) = get_json(
        app,
        &format!("/api/projects/{project_id}/agents"),
        Some(cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "list agents should succeed, got: {body}");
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

fn fake_calls(fake: &Arc<Mutex<FakeState>>) -> Vec<String> {
    fake.lock().expect("fake state lock").calls.clone()
}

fn any_call_contains(fake: &Arc<Mutex<FakeState>>, needles: &[&str]) -> bool {
    fake_calls(fake)
        .iter()
        .any(|call| needles.iter().all(|n| call.contains(n)))
}

fn permission_reply_count(fake: &Arc<Mutex<FakeState>>) -> usize {
    fake_calls(fake)
        .iter()
        .filter(|c| c.contains("/permission/") && c.contains("/reply"))
        .count()
}

/// Dispatch one Ready card via a manual tick; returns (card_id, session_id).
async fn dispatch_one(s: &Setup, title: &str, description: &str) -> (String, String) {
    let _agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &agent_payload("fast-coder", 2),
    )
    .await;
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        title,
        description,
    )
    .await;
    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(body["dispatched"], json!(1), "tick body: {body}");
    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    let session_id = card["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("dispatched card should have a session_id, got: {card}"))
        .to_owned();
    (card_id, session_id)
}

// ---------------------------------------------------------------------------
// 1. Coordinator status counts + auth
// ---------------------------------------------------------------------------

#[tokio::test]
async fn status_counts_and_auth() {
    let s = setup().await;
    // setup() is coordinator_enabled=false (for_test default 30s interval).

    // Unauthenticated -> 401.
    let (status, _h, _body) = get_json(s.app.clone(), "/api/coordinator/status", None).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unauthenticated coordinator status should be 401"
    );

    // Authenticated, no cards yet -> all counts 0, enabled false.
    let (status, _h, body) = get_json(s.app.clone(), "/api/coordinator/status", Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "authenticated coordinator status should succeed, got body: {body}"
    );
    assert_eq!(body["enabled"], json!(false), "status body: {body}");
    assert_eq!(body["interval_secs"], json!(30), "status body: {body}");
    assert_eq!(body["ready"], json!(0), "status body: {body}");
    assert_eq!(body["in_progress"], json!(0), "status body: {body}");
    assert_eq!(body["blocked"], json!(0), "status body: {body}");

    // Create a Ready card -> ready == 1.
    let _card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Ready for status",
        "counted as ready",
    )
    .await;

    let (status, _h, body) = get_json(s.app.clone(), "/api/coordinator/status", Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator status after Ready card should succeed, got body: {body}"
    );
    assert_eq!(body["enabled"], json!(false), "status body: {body}");
    assert_eq!(body["interval_secs"], json!(30), "status body: {body}");
    assert_eq!(body["ready"], json!(1), "status body: {body}");
    assert_eq!(body["in_progress"], json!(0), "status body: {body}");
    assert_eq!(body["blocked"], json!(0), "status body: {body}");
}

// ---------------------------------------------------------------------------
// 2. Background loop dispatches without a manual tick
// ---------------------------------------------------------------------------

#[tokio::test]
async fn background_loop_dispatches_without_manual_tick() {
    let s = setup_with_coordinator(true, 1).await;

    let _agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &agent_payload("fast-coder", 2),
    )
    .await;
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Background dispatched",
        "dispatch me without a manual tick",
    )
    .await;

    // Deliberately do NOT call POST /api/coordinator/tick. Poll the board
    // every 250ms for up to 10s until the background loop dispatches.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut last_kind: Option<String>;
    loop {
        let board = get_board_ok(s.app.clone(), &s.cookie, &s.project_id).await;
        last_kind = board_kind_of(&board, &card_id);
        if last_kind.as_deref() == Some("in_progress") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "card should eventually be dispatched by the background loop \
             within 10s (last kind: {last_kind:?}, board: {board})"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    assert_eq!(
        last_kind.as_deref(),
        Some("in_progress"),
        "card should be in_progress after background dispatch"
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "in_progress",
        "card should be in_progress after background dispatch"
    );

    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    let session_id = card["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("background-dispatched card should have a session_id, got: {card}"));
    assert!(
        !session_id.is_empty(),
        "session_id should be set after background dispatch, got: {card}"
    );
    assert!(
        any_call_contains(&s.fake, &["POST /api/session "]),
        "fake should have seen a session creation from the background loop, calls: {:?}",
        fake_calls(&s.fake)
    );
}

// ---------------------------------------------------------------------------
// 3. Card messages passthrough after dispatch (+ guards)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn messages_passthrough_after_dispatch() {
    let s = setup().await;
    let (card_id, session_id) = dispatch_one(&s, "Message card", "show my messages").await;

    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/messages"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "card messages should succeed after dispatch, got body: {body}"
    );
    assert!(
        body.to_string().contains("hello from session"),
        "messages body should contain fake message content, got: {body}"
    );
    assert!(
        any_call_contains(
            &s.fake,
            &["GET", &format!("/api/session/{session_id}/message")]
        ),
        "fake should have seen GET /api/session/{session_id}/message, calls: {:?}",
        fake_calls(&s.fake)
    );

    // Card without a session (fresh card) -> 400, error contains "no session".
    let fresh = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Fresh card",
        "no session yet",
    )
    .await;
    let fresh_id = fresh["id"]
        .as_str()
        .unwrap_or_else(|| panic!("fresh card should have a string id, got: {fresh}"))
        .to_owned();
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{fresh_id}/messages"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "messages for card without session should be 400, got body: {body}"
    );
    let error = body["error"]
        .as_str()
        .unwrap_or_else(|| panic!("400 body should have an error string, got: {body}"));
    assert!(
        error.contains("no session"),
        "error should contain \"no session\", got: {error}"
    );

    // Unknown card -> 404.
    let unknown_id = Uuid::new_v4().to_string();
    let (status, _h, _body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{unknown_id}/messages"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "unknown card messages should be 404");
}

// ---------------------------------------------------------------------------
// 4. Session diff passthrough
// ---------------------------------------------------------------------------

#[tokio::test]
async fn session_diff_passthrough() {
    let s = setup().await;
    let (card_id, session_id) = dispatch_one(&s, "Diff card", "show my diff").await;

    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/session-diff"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "session-diff should succeed after dispatch, got body: {body}"
    );
    assert!(
        body.to_string().contains("src/a.rs"),
        "session-diff body should contain fake diff file, got: {body}"
    );
    assert!(
        any_call_contains(&s.fake, &["GET", &format!("/api/session/{session_id}/diff")]),
        "fake should have seen GET /api/session/{session_id}/diff, calls: {:?}",
        fake_calls(&s.fake)
    );
}

// ---------------------------------------------------------------------------
// 5. Permissions list + reply (incl. invalid reply validation)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn permissions_list_and_reply() {
    let s = setup().await;

    let (status, _h, body) = get_json(s.app.clone(), "/api/opencode/permissions", Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "permissions list should succeed, got body: {body}"
    );
    assert!(
        body.to_string().contains("perm1"),
        "permissions body should contain fake permission id, got: {body}"
    );
    assert!(
        any_call_contains(&s.fake, &["GET /api/permission/request"]),
        "fake should have seen GET /api/permission/request, calls: {:?}",
        fake_calls(&s.fake)
    );

    // Valid reply -> 200, fake records body containing "\"once\"".
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/opencode/permissions/ses_1/perm1/reply",
        &json!({ "reply": "once" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "valid permission reply should succeed, got body: {body}"
    );
    assert_eq!(
        permission_reply_count(&s.fake),
        1,
        "fake should have recorded exactly one permission reply, calls: {:?}",
        fake_calls(&s.fake)
    );
    assert!(
        any_call_contains(
            &s.fake,
            &["POST /api/session/ses_1/permission/perm1/reply", "\"once\""]
        ),
        "fake should have recorded reply body containing \"once\", calls: {:?}",
        fake_calls(&s.fake)
    );

    // Invalid reply -> 400 and NO upstream call.
    let count_before = permission_reply_count(&s.fake);
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/opencode/permissions/ses_1/perm1/reply",
        &json!({ "reply": "maybe" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "invalid permission reply \"maybe\" should be 400, got body: {body}"
    );
    assert_eq!(
        permission_reply_count(&s.fake),
        count_before,
        "invalid reply must not reach upstream, calls: {:?}",
        fake_calls(&s.fake)
    );
}

// ---------------------------------------------------------------------------
// 6. Unauthenticated card messages -> 401
// ---------------------------------------------------------------------------

#[tokio::test]
async fn messages_unauthenticated_401() {
    let s = setup().await;
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Unauth messages",
        "should require auth",
    )
    .await;

    let (status, _h, _body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/messages"),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unauthenticated card messages should be 401"
    );
}
