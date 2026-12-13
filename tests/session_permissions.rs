//! RED-phase tests for per-session permission requests with REAL OpenCode
//! shapes (OpenAPI verified), modelled on `tests/session_views.rs`.
//!
//! Real shapes:
//! - `Permission.Request {id, sessionID, action, resources:[string], save?,
//!   metadata?, source?, message?}`
//! - `GET /api/permission/request` ->
//!   `{"location":{},"data":[Permission.Request...]}`
//! - Reply: `POST /api/session/{sid}/permission/{rid}/reply` body REQUIRES
//!   `{"decision":"once"|"always"|"reject", "message"?:string|null}`.
//!   (Today's proxy forwards `{"reply":...}` -> real OpenCode 400s.)
//!
//! Contract pinned here (future impl):
//! - Fix proxy `POST /api/opencode/permissions/{sessionID}/{requestID}/reply`:
//!   accept `{reply}` OR `{decision}` input (validate enum, invalid ->400
//!   before upstream), forward upstream `{"decision": value}`.
//! - NEW `GET /api/cards/{id}/session-permissions` (auth): unknown card 404;
//!   `session_id` null ->400 `{"error": contains "no session"}`; fetch upstream
//!   `/api/permission/request` (tolerate `{data:[...]}` or bare array), filter
//!   `sessionID == card.session_id` (accept `sessionId`/`session_id` too),
//!   return `{"data":[...filtered verbatim items]}`; upstream fail ->502.
//! - Frontend: `index.html` contains `id="session-permissions"`; `app.js`
//!   contains `"session-permissions"`, `"renderSessionPermissions"`,
//!   `"Waiting for permission"`; viewer buttons call the existing proxy reply
//!   endpoint.
//!
//! Note on the pre-existing test in `tests/session_views.rs`
//! (`permissions_list_and_reply`): it asserts the recorded upstream body
//! contains `"\"once\""` — forwarding `{"decision":"once"}` still satisfies
//! that substring, so it should keep passing after the fix.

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
use tower::ServiceExt;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
// base64("opencode:testpw") == "b3BlbmNvZGU6dGVzdHB3"
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";

// ---------------------------------------------------------------------------
// Temp dirs / DB (mirroring tests/session_views.rs)
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-session-permissions-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-session-permissions-root-{}",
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
// STRICT fake OpenCode server with REAL permission shapes
// ---------------------------------------------------------------------------

struct FakeState {
    calls: Vec<String>,
    active: HashSet<String>,
    session_counter: u32,
    fail_permissions: bool,
    reply_bodies: Vec<Value>,
}

fn set_fail_permissions(fake: &Arc<Mutex<FakeState>>, fail: bool) {
    fake.lock().expect("fake state lock").fail_permissions = fail;
}

fn reply_bodies(fake: &Arc<Mutex<FakeState>>) -> Vec<Value> {
    fake.lock().expect("fake state lock").reply_bodies.clone()
}

fn reply_count(fake: &Arc<Mutex<FakeState>>) -> usize {
    reply_bodies(fake).len()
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

/// REAL shape: `{"location":{},"data":[Permission.Request...]}`.
async fn fake_permission_request(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let fail = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push("GET /api/permission/request ".to_owned());
        st.fail_permissions
    };
    if fail {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "fake permission request failure" })),
        ));
    }
    Ok(Json(json!({
        "location": {},
        "data": [
            {
                "id": "perm1",
                "sessionID": "ses_1",
                "action": "shell",
                "resources": ["git push *", "git commit *"],
                "message": "needs approval"
            },
            {
                "id": "perm2",
                "sessionID": "ses_other",
                "action": "edit",
                "resources": ["src/x.rs"]
            }
        ]
    })))
}

/// STRICT real reply endpoint: body.decision must be once/always/reject
/// else 400. Records every parsed body that reaches upstream.
async fn fake_permission_reply(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath((sid, rid)): AxumPath<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let parsed: Value = serde_json::from_slice(&body)
        .unwrap_or_else(|_| json!({ "unparsed": body_text(&body) }));
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!(
            "POST /api/session/{sid}/permission/{rid}/reply {}",
            body_text(&body)
        ));
        st.reply_bodies.push(parsed.clone());
    }
    let decision = parsed.get("decision").and_then(Value::as_str);
    match decision {
        Some("once") | Some("always") | Some("reject") => Ok(Json(json!({}))),
        _ => Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "decision must be once, always or reject" })),
        )),
    }
}

async fn spawn_fake_opencode() -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        calls: Vec::new(),
        active: HashSet::new(),
        session_counter: 0,
        fail_permissions: false,
        reply_bodies: Vec::new(),
    }));
    let app = Router::new()
        .route("/api/session", post(fake_create_session))
        .route("/api/session/active", get(fake_session_active))
        .route("/api/session/{id}/agent", post(fake_session_agent))
        .route("/api/session/{id}/model", post(fake_session_model))
        .route("/api/session/{id}/prompt", post(fake_session_prompt))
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
// App helpers (mirroring tests/session_views.rs)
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

/// GET without auth cookie, returning raw text (for `/` and `/app.js`).
async fn get_text_no_auth(app: Router, uri: &str) -> (StatusCode, HeaderMap, String) {
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("request should build");
    let (status, headers, bytes) = send(app, request).await;
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

fn assert_contains_all(body: &str, uri: &str, needles: &[&str]) {
    let missing: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| !body.contains(needle))
        .collect();
    assert!(
        missing.is_empty(),
        "{uri} should contain all of {needles:?}; missing: {missing:?} \
         (body is {} chars)",
        body.chars().count()
    );
}

struct Setup {
    app: Router,
    cookie: String,
    #[allow(dead_code)]
    root: PathBuf,
    #[allow(dead_code)]
    dir: PathBuf,
    project_id: String,
    fake: Arc<Mutex<FakeState>>,
}

async fn setup() -> Setup {
    let root = temp_project_root();
    let dir = project_dir(&root, "alpha");
    let (fake_url, fake) = spawn_fake_opencode().await;

    let mut config = Config::for_test(&temp_database_url());
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    config.project_roots = vec![root.clone()];
    config.coordinator_enabled = false;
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

// ---------------------------------------------------------------------------
// Board / card / agent helpers (mirroring tests/session_views.rs)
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

fn list_id_by_kind(board: &Value, kind: &str) -> String {
    board["lists"]
        .as_array()
        .expect("board.lists should be an array")
        .iter()
        .find(|list| list["kind"].as_str() == Some(kind))
        .unwrap_or_else(|| panic!("board should have a {kind} list, got: {board}"))["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{kind} list should have a string id, got: {board}"))
        .to_owned()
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
    let (status, _h, body) = request_json(
        app,
        "PATCH",
        &format!("/api/cards/{card_id}"),
        Some(cookie),
        Some(&json!({ "list_id": ready_id })),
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

/// Dispatch one Ready card via a manual tick; returns (card_id, session_id).
/// The fake's first created session is `ses_1`.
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
// 1. Session permissions filtered to the card's session (+ guards)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn session_permissions_filtered() {
    let s = setup().await;
    let (card_id, session_id) = dispatch_one(&s, "Permission card", "show my permissions").await;
    assert_eq!(
        session_id, "ses_1",
        "fake's first dispatched session should be ses_1 (matches perm1.sessionID)"
    );

    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/session-permissions"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "session-permissions should succeed for a dispatched card, got body: {body}"
    );
    let text = body.to_string();
    assert!(
        text.contains("perm1"),
        "session-permissions body should contain perm1 (ses_1), got: {body}"
    );
    assert!(
        text.contains("git push"),
        "session-permissions body should contain perm1 resources verbatim (\"git push *\"), got: {body}"
    );
    assert!(
        !text.contains("perm2"),
        "session-permissions body must NOT contain perm2 (ses_other must be filtered out), got: {body}"
    );
    // Contract shape: {"data":[...filtered verbatim items]}
    let data = body["data"]
        .as_array()
        .unwrap_or_else(|| panic!("session-permissions body should have a data array, got: {body}"));
    assert_eq!(
        data.len(),
        1,
        "session-permissions should return exactly the ses_1 item, got: {body}"
    );

    // Unauthenticated -> 401.
    let (status, _h, _body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/session-permissions"),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unauthenticated session-permissions should be 401"
    );

    // Unknown card -> 404.
    let unknown_id = Uuid::new_v4().to_string();
    let (status, _h, _body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{unknown_id}/session-permissions"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "session-permissions for unknown card should be 404"
    );

    // Fresh backlog card (no session) -> 400, error contains "no session".
    let fresh = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Fresh backlog card",
        "no session yet",
    )
    .await;
    let fresh_id = fresh["id"]
        .as_str()
        .unwrap_or_else(|| panic!("fresh card should have a string id, got: {fresh}"))
        .to_owned();
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{fresh_id}/session-permissions"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "session-permissions for card without session should be 400, got body: {body}"
    );
    let error = body["error"]
        .as_str()
        .unwrap_or_else(|| panic!("400 body should have an error string, got: {body}"));
    assert!(
        error.contains("no session"),
        "error should contain \"no session\", got: {error}"
    );
}

// ---------------------------------------------------------------------------
// 2. Reply proxy forwards {"decision": ...} upstream (strict fake)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn reply_proxy_sends_decision_field() {
    let s = setup().await;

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
        "valid permission reply {{reply:\"once\"}} should succeed against the strict \
         fake (proxy must forward {{\"decision\":\"once\"}}), got body: {body}"
    );

    let recorded = reply_bodies(&s.fake);
    let last = recorded
        .last()
        .unwrap_or_else(|| panic!("fake should have recorded a reply body, calls bodies: {recorded:?}"));
    assert_eq!(
        last.get("decision").and_then(Value::as_str),
        Some("once"),
        "fake recorded reply body should have \"decision\"==\"once\", got: {last} \
         (all recorded: {recorded:?})"
    );
}

// ---------------------------------------------------------------------------
// 3. Reply proxy accepts {decision} input; invalid input never reaches upstream
// ---------------------------------------------------------------------------

#[tokio::test]
async fn reply_accepts_decision_input() {
    let s = setup().await;

    // {decision:"reject"} input -> 200, fake decision == "reject".
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/opencode/permissions/ses_1/perm1/reply",
        &json!({ "decision": "reject" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "permission reply {{decision:\"reject\"}} should succeed, got body: {body}"
    );
    let recorded = reply_bodies(&s.fake);
    let last = recorded
        .last()
        .unwrap_or_else(|| panic!("fake should have recorded a reply body, bodies: {recorded:?}"));
    assert_eq!(
        last.get("decision").and_then(Value::as_str),
        Some("reject"),
        "fake recorded reply body should have \"decision\"==\"reject\", got: {last}"
    );

    // Invalid {reply:"maybe"} -> 400 and NO new upstream reply call.
    let count_before = reply_count(&s.fake);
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
        reply_count(&s.fake),
        count_before,
        "invalid reply must not reach upstream, recorded bodies: {:?}",
        reply_bodies(&s.fake)
    );
}

// ---------------------------------------------------------------------------
// 4. Session permissions upstream failure -> 502
// ---------------------------------------------------------------------------

#[tokio::test]
async fn session_permissions_upstream_502() {
    let s = setup().await;
    let (card_id, _session_id) =
        dispatch_one(&s, "Permission 502 card", "upstream will fail").await;

    set_fail_permissions(&s.fake, true);

    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/session-permissions"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_GATEWAY,
        "session-permissions should be 502 when upstream /api/permission/request fails, \
         got body: {body}"
    );
}

// ---------------------------------------------------------------------------
// 5. Frontend hooks
// ---------------------------------------------------------------------------

#[tokio::test]
async fn frontend_hooks() {
    let s = setup().await;

    let (status, _h, index) = get_text_no_auth(s.app.clone(), "/").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET / should be 200, got status {status}"
    );
    assert_contains_all(
        &index,
        "GET / (index.html)",
        &[r#"id="session-permissions""#],
    );

    let (status, _h, app_js) = get_text_no_auth(s.app.clone(), "/app.js").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET /app.js should be 200, got status {status}"
    );
    assert_contains_all(
        &app_js,
        "GET /app.js",
        &[
            "session-permissions",
            "renderSessionPermissions",
            "Waiting for permission",
        ],
    );
}
