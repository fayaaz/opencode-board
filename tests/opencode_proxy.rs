use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use tower::ServiceExt;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
// base64("opencode:testpw") == "b3BlbmNvZGU6dGVzdHB3"
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!("opencode-board-proxy-{}.sqlite", Uuid::new_v4()));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!("opencode-board-proxy-root-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&root).expect("project root should be creatable");
    std::fs::canonicalize(&root).expect("project root should canonicalize")
}

fn project_dir(root: &Path, name: &str) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).expect("project dir should be creatable");
    std::fs::canonicalize(&dir).expect("project dir should canonicalize")
}

// ---------------------------------------------------------------------------
// Fake OpenCode server
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct FakeState {
    root: String,
    expected_auth: String,
    /// Entries returned by `GET /api/project`. Tests that need a custom
    /// project list (e.g. a symlinked project inside the root) spawn the
    /// fake with their own entries.
    projects: Vec<Value>,
}

fn require_auth(headers: &HeaderMap, state: &FakeState) -> Result<(), (StatusCode, Json<Value>)> {
    let got = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if got == state.expected_auth {
        Ok(())
    } else {
        Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "unauthorized" })),
        ))
    }
}

async fn fake_info(
    State(state): State<FakeState>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers, &state)?;
    Ok(Json(json!({ "version": "2.4.5", "pid": 1 })))
}

async fn fake_projects(
    State(state): State<FakeState>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers, &state)?;
    Ok(Json(Value::Array(state.projects.clone())))
}

async fn fake_agent(
    State(state): State<FakeState>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers, &state)?;
    Ok(Json(json!({
        "location": { "directory": state.root },
        "data": [{ "id": "build", "name": "Build", "mode": "primary" }]
    })))
}

async fn fake_model(
    State(state): State<FakeState>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers, &state)?;
    Ok(Json(json!({
        "data": [{ "id": "m1", "providerID": "openai", "modelID": "gpt-5" }]
    })))
}

async fn fake_provider(
    State(state): State<FakeState>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers, &state)?;
    Ok(Json(json!({
        "data": [{ "id": "openai", "name": "OpenAI" }]
    })))
}

async fn spawn_fake_opencode(root: &Path) -> String {
    let root_str = root.display().to_string();
    let trimmed = root_str.trim_end_matches('/');
    spawn_fake_opencode_with_projects(
        root,
        vec![
            json!({ "id": "oc-1", "canonical": format!("{trimmed}/alpha") }),
            json!({ "id": "oc-2", "canonical": format!("{trimmed}/beta") }),
            json!({ "id": "oc-3", "canonical": "/etc/outside" }),
        ],
    )
    .await
}

async fn spawn_fake_opencode_with_projects(root: &Path, projects: Vec<Value>) -> String {
    let state = FakeState {
        root: root.display().to_string(),
        expected_auth: EXPECTED_AUTH.to_owned(),
        projects,
    };
    let app = Router::new()
        .route("/api/info", get(fake_info))
        .route("/api/project", get(fake_projects))
        .route("/api/agent", get(fake_agent))
        .route("/api/model", get(fake_model))
        .route("/api/provider", get(fake_provider))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fake opencode should bind");
    let addr = listener
        .local_addr()
        .expect("fake opencode should have a local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://127.0.0.1:{}", addr.port())
}

// ---------------------------------------------------------------------------
// App helpers (mirroring tests/board.rs)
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

async fn request_raw(
    app: Router,
    method: &str,
    uri: &str,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, String) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    let request = builder.body(Body::empty()).expect("request should build");
    let (status, headers, bytes) = send(app, request).await;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    (status, headers, text)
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

async fn bootstrap_cookie(app: Router) -> String {
    let (status, headers, body) = post_json(
        app,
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
    session_cookie_pair(&headers)
}

async fn login_cookie(app: Router) -> String {
    let (status, headers, body) = post_json(
        app,
        "/api/auth/login",
        &json!({ "email": EMAIL, "password": PASSWORD }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "login should succeed, got: {body}");
    session_cookie_pair(&headers)
}

async fn app_with(
    db_url: &str,
    opencode_url: &str,
    opencode_password: Option<&str>,
    root: &Path,
) -> Router {
    let mut config = Config::for_test(db_url);
    config.opencode_url = opencode_url.to_owned();
    config.opencode_password = opencode_password.map(str::to_owned);
    config.project_roots = vec![root.to_path_buf()];
    build_app(config).await.expect("build_app should succeed")
}

/// Fresh root (with alpha/beta), fake opencode, fresh DB, bootstrapped app.
async fn setup() -> (Router, String, PathBuf, String, String) {
    let root = temp_project_root();
    let _alpha = project_dir(&root, "alpha");
    let _beta = project_dir(&root, "beta");
    let fake_url = spawn_fake_opencode(&root).await;
    let db_url = temp_database_url();
    let app = app_with(&db_url, &fake_url, Some("testpw"), &root).await;
    let cookie = bootstrap_cookie(app.clone()).await;
    (app, cookie, root, fake_url, db_url)
}

async fn sync_ok(app: Router, cookie: &str) -> Value {
    let (status, _h, body) = post_json(app, "/api/projects/sync", &json!({}), Some(cookie)).await;
    assert_eq!(status, StatusCode::OK, "sync should succeed, got: {body}");
    body
}

async fn list_projects(app: Router, cookie: &str) -> Vec<Value> {
    let (status, _h, body) = get_json(app, "/api/projects", Some(cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "list projects should succeed, got: {body}"
    );
    body.as_array()
        .expect("GET /api/projects should return an array")
        .clone()
}

fn directory_of(project: &Value) -> String {
    project["directory"].as_str().unwrap_or_default().to_owned()
}

fn count_by_suffix(projects: &[Value], suffix: &str) -> usize {
    let needle = format!("/{suffix}");
    projects
        .iter()
        .filter(|p| directory_of(p).ends_with(&needle) || directory_of(p) == suffix)
        .count()
}

async fn find_project_by_suffix(app: Router, cookie: &str, suffix: &str) -> Value {
    let projects = list_projects(app, cookie).await;
    let needle = format!("/{suffix}");
    projects
        .into_iter()
        .find(|p| directory_of(p).ends_with(&needle) || directory_of(p) == suffix)
        .unwrap_or_else(|| panic!("projects should contain a {suffix} project"))
}

fn project_id(project: &Value) -> String {
    project["id"]
        .as_str()
        .unwrap_or_else(|| panic!("project should have a string id, got: {project}"))
        .to_owned()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn health_authed_contains_version_and_unauthenticated_401() {
    let (app, cookie, _root, _fake_url, _db_url) = setup().await;

    let (status, _h, text) =
        request_raw(app.clone(), "GET", "/api/opencode/health", Some(&cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "health should succeed, got body: {text}"
    );
    assert!(
        text.contains("2.4.5"),
        "health body should contain version 2.4.5, got: {text}"
    );

    let (status, _h, _body) = get_json(app, "/api/opencode/health", None).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unauthenticated health should be 401"
    );
}

#[tokio::test]
async fn health_wrong_password_returns_502() {
    let (_app, _cookie, root, fake_url, db_url) = setup().await;

    // Second app against the same fake + same DB, but with the wrong password.
    let app2 = app_with(&db_url, &fake_url, Some("wrong"), &root).await;
    let cookie2 = login_cookie(app2.clone()).await;

    let (status, _h, body) = get_json(app2, "/api/opencode/health", Some(&cookie2)).await;
    assert_eq!(
        status,
        StatusCode::BAD_GATEWAY,
        "health with wrong upstream password should be 502, got body: {body}"
    );
}

#[tokio::test]
async fn health_unreachable_returns_502_with_error_json() {
    let root = temp_project_root();
    let _alpha = project_dir(&root, "alpha");
    let _beta = project_dir(&root, "beta");
    let db_url = temp_database_url();
    let app = app_with(&db_url, "http://127.0.0.1:1", Some("testpw"), &root).await;
    let cookie = bootstrap_cookie(app.clone()).await;

    let (status, _h, body) = get_json(app, "/api/opencode/health", Some(&cookie)).await;
    assert_eq!(
        status,
        StatusCode::BAD_GATEWAY,
        "unreachable upstream health should be 502, got body: {body}"
    );
    assert!(
        body.get("error").is_some() || body.to_string().contains("error"),
        "502 body should be JSON containing \"error\", got: {body}"
    );
}

#[tokio::test]
async fn sync_imports_alpha_beta_skips_outside_idempotent_and_seeds_board() {
    let (app, cookie, _root, _fake_url, _db_url) = setup().await;

    let body = sync_ok(app.clone(), &cookie).await;
    assert_eq!(
        body["synced"],
        json!(2),
        "first sync should sync 2, got: {body}"
    );
    assert_eq!(
        body["skipped"],
        json!(1),
        "first sync should skip 1, got: {body}"
    );

    let projects = list_projects(app.clone(), &cookie).await;
    assert_eq!(
        count_by_suffix(&projects, "alpha"),
        1,
        "alpha should be listed once, got: {projects:?}"
    );
    assert_eq!(
        count_by_suffix(&projects, "beta"),
        1,
        "beta should be listed once, got: {projects:?}"
    );
    assert!(
        !projects
            .iter()
            .any(|p| directory_of(p) == "/etc/outside" || directory_of(p).ends_with("/outside")),
        "outside project should not be synced, got: {projects:?}"
    );

    // Second sync must not create duplicates.
    let _second = sync_ok(app.clone(), &cookie).await;
    let projects2 = list_projects(app.clone(), &cookie).await;
    assert_eq!(
        count_by_suffix(&projects2, "alpha"),
        1,
        "alpha must not be duplicated, got: {projects2:?}"
    );
    assert_eq!(
        count_by_suffix(&projects2, "beta"),
        1,
        "beta must not be duplicated, got: {projects2:?}"
    );

    // Synced project has a seeded board with 6 lists.
    let alpha = find_project_by_suffix(app.clone(), &cookie, "alpha").await;
    let alpha_id = project_id(&alpha);
    let (status, _h, board) = get_json(
        app,
        &format!("/api/projects/{alpha_id}/board"),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "synced project board should succeed, got: {board}"
    );
    let lists = board["lists"]
        .as_array()
        .unwrap_or_else(|| panic!("board.lists should be an array, got: {board}"));
    assert_eq!(
        lists.len(),
        6,
        "synced project board should have 6 lists, got: {board}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn sync_trusts_opencode_canonical_for_symlinked_project_inside_root() {
    let root = temp_project_root();

    // A directory OUTSIDE the configured root, and `<root>/linked` pointing
    // at it. OpenCode reports the project as `<root>/linked`, which is what
    // the board must trust instead of resolving the symlink itself.
    let outside =
        std::env::temp_dir().join(format!("opencode-board-proxy-outside-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&outside).expect("outside dir should be creatable");
    let outside = std::fs::canonicalize(&outside).expect("outside dir should canonicalize");
    let linked = root.join("linked");
    std::os::unix::fs::symlink(&outside, &linked).expect("symlink should be creatable");

    let fake_url = spawn_fake_opencode_with_projects(
        &root,
        vec![json!({ "id": "oc-link", "canonical": linked.display().to_string() })],
    )
    .await;
    let db_url = temp_database_url();
    let app = app_with(&db_url, &fake_url, Some("testpw"), &root).await;
    let cookie = bootstrap_cookie(app.clone()).await;

    let body = sync_ok(app.clone(), &cookie).await;
    assert_eq!(
        body["synced"],
        json!(1),
        "OpenCode project at the symlink path inside the root should sync, got: {body}"
    );
    assert_eq!(
        body["skipped"],
        json!(0),
        "OpenCode project at the symlink path inside the root should not be skipped, got: {body}"
    );

    let projects = list_projects(app, &cookie).await;
    assert!(
        projects
            .iter()
            .any(|p| directory_of(p) == linked.display().to_string()),
        "project directory must be exactly {:?} (OpenCode's canonical, not the symlink target {:?}), got: {projects:?}",
        linked.display().to_string(),
        outside.display().to_string()
    );
}

#[tokio::test]
async fn project_opencode_agents_contains_build_and_unknown_project_404() {
    let (app, cookie, _root, _fake_url, _db_url) = setup().await;
    let _ = sync_ok(app.clone(), &cookie).await;
    let alpha = find_project_by_suffix(app.clone(), &cookie, "alpha").await;
    let alpha_id = project_id(&alpha);

    let (status, _h, text) = request_raw(
        app.clone(),
        "GET",
        &format!("/api/projects/{alpha_id}/opencode/agents"),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "agents proxy should succeed, got body: {text}"
    );
    assert!(
        text.contains("\"build\""),
        "agents body should contain \"build\", got: {text}"
    );

    let unknown_id = Uuid::new_v4().to_string();
    let (status, _h, _body) = get_json(
        app,
        &format!("/api/projects/{unknown_id}/opencode/agents"),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "unknown project agents proxy should be 404"
    );
}

#[tokio::test]
async fn project_opencode_models_and_providers_passthrough() {
    let (app, cookie, _root, _fake_url, _db_url) = setup().await;
    let _ = sync_ok(app.clone(), &cookie).await;
    let alpha = find_project_by_suffix(app.clone(), &cookie, "alpha").await;
    let alpha_id = project_id(&alpha);

    let (status, _h, text) = request_raw(
        app.clone(),
        "GET",
        &format!("/api/projects/{alpha_id}/opencode/models"),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "models proxy should succeed, got body: {text}"
    );
    assert!(
        text.contains("gpt-5"),
        "models body should contain gpt-5, got: {text}"
    );

    let (status, _h, text) = request_raw(
        app,
        "GET",
        &format!("/api/projects/{alpha_id}/opencode/providers"),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "providers proxy should succeed, got body: {text}"
    );
    assert!(
        text.contains("OpenAI"),
        "providers body should contain OpenAI, got: {text}"
    );
}
