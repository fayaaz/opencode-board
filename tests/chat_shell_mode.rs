//! RED-phase tests for chat shell mode (!command) backend routes.
//!
//! Contract under test (future implementation — GREEN phase builds to this):
//!
//! - POST /api/cards/{id}/session-shell — human-cookie only; executes a
//!   user shell command in the card active session working directory via
//!   the host OpenCode V2 session shell API.
//! - POST /api/projects/{id}/coordinator-chat/shell — human-cookie only;
//!   executes a user shell command in the project active coordinator
//!   session working directory via the same upstream API.
//!
//! Both routes:
//! - Request body: {"command": "<shell command>"} (required, non-empty).
//! - Proxy to upstream POST /api/session/{id}/shell with body exactly
//!   {"command": "..."} (additionalProperties: false; upstream returns
//!   204 No Content). The board must never run sh -c in the container.
//! - Poll GET /api/shell/{id} + GET /api/shell/{id}/output and/or the
//!   session shell message (GET /api/session/{id}/message?type=shell)
//!   until terminal within a bounded timeout.
//! - Success (exit 0): HTTP 200 with
//!   {status:"ok", shell_id, shell_status, exit_code, output, command,
//!   session_id, error:null}.
//! - Non-zero exit: HTTP 200 with status:"error", exit_code:N, and
//!   error naming the exit code and including an output tail.
//! - Timeout: HTTP 200 with status:"timeout" and an actionable error.
//! - Killed: HTTP 200 with status:"killed" and an actionable error.
//! - Missing shell API (upstream 404 or other non-2xx on the shell
//!   endpoint): HTTP 502 with an error naming the OpenCode V2 session
//!   shell API requirement.
//! - Missing session (card has no session_id, or coordinator session has
//!   no upstream session): HTTP 400 with an actionable error.
//! - Unauthenticated: 401. Bearer card-scoped API token: 403. Bearer
//!   review-scoped token: 403. (The route is human-cookie only and must
//!   not be allowlisted in api_token_route_allowed.)

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-chat-shell-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_root() -> PathBuf {
    let root =
        std::env::temp_dir().join(format!("opencode-board-chat-shell-root-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&root).expect("temp root");
    std::fs::canonicalize(&root).expect("canonicalize root")
}

#[derive(Clone, Debug)]
struct ShellCall {
    session_id: String,
    raw_body: String,
    auth_header: String,
}

#[derive(Clone, Debug)]
struct FakeShellRecord {
    id: String,
    session_id: String,
    command: String,
    status: String,
    exit: Option<i64>,
    output: String,
}

#[derive(Default)]
struct FakeState {
    shell_calls: Vec<ShellCall>,
    shells: HashMap<String, FakeShellRecord>,
    shell_counter: usize,
    shell_route_missing: bool,
    shell_http_error: Option<(u16, String)>,
    status_overrides: Vec<(String, String, Option<i64>, String)>,
    /// `(command substring, number of status polls to report "running")`.
    /// Lets a test prove the board polls a still-running shell until it exits.
    running_polls: Vec<(String, usize)>,
    /// Number of status polls seen per shell id (shared by `/api/shell/{id}`
    /// and `GET /api/session/{id}/message?type=shell`).
    poll_counts: HashMap<String, usize>,
    project_list: Value,
}

/// Return the shell record as seen after `poll_counts[shell_id]` status polls,
/// applying any `running_polls` override to the first N polls for this command.
fn shell_record_for_polls(st: &FakeState, shell_id: &str) -> Option<FakeShellRecord> {
    let mut record = st.shells.get(shell_id)?.clone();
    let polls = st.poll_counts.get(shell_id).copied().unwrap_or(0);
    if let Some((_, running_count)) = st
        .running_polls
        .iter()
        .find(|(needle, _)| record.command.contains(needle))
    {
        if polls <= *running_count {
            record.status = "running".to_owned();
            record.exit = None;
            record.output = "shell still running".to_owned();
        }
    }
    Some(record)
}

/// Advance the status-poll counter and return the record for that poll.
fn effective_shell_record(st: &mut FakeState, shell_id: &str) -> Option<FakeShellRecord> {
    *st.poll_counts.entry(shell_id.to_owned()).or_insert(0) += 1;
    shell_record_for_polls(st, shell_id)
}

fn require_auth(headers: &HeaderMap) -> Result<String, (StatusCode, Json<Value>)> {
    let got = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    if got == EXPECTED_AUTH {
        Ok(got)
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

async fn fake_session_shell(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, (StatusCode, Json<Value>)> {
    let auth = require_auth(&headers)?;
    let raw = body_text(&body);
    let value: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    let command = value
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    if let Some(obj) = value.as_object() {
        if let Some(_extra) = obj.keys().find(|k| !matches!(k.as_str(), "id" | "command")) {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "_tag": "InvalidRequestError",
                    "message": "unexpected property (additionalProperties: false)"
                })),
            ));
        }
    }
    if command.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({
                "_tag": "InvalidRequestError",
                "message": "required property command is missing"
            })),
        ));
    }

    let (route_missing, http_error, override_) = {
        let mut st = state.lock().expect("fake lock");
        st.shell_calls.push(ShellCall {
            session_id: id.clone(),
            raw_body: raw.clone(),
            auth_header: auth,
        });
        let override_ = st
            .status_overrides
            .iter()
            .find(|(needle, _, _, _)| command.contains(needle))
            .cloned();
        (
            st.shell_route_missing,
            st.shell_http_error.clone(),
            override_,
        )
    };

    if route_missing {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({ "_tag": "NotFound", "message": "shell endpoint not found" })),
        ));
    }
    if let Some((status, message)) = http_error {
        let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        return Err((status, Json(json!({ "_tag": "Error", "message": message }))));
    }

    let (status, exit, output) = match override_ {
        Some((_, s, e, o)) => (s, e, o),
        None => (
            "exited".to_owned(),
            Some(0),
            "shell command succeeded".to_owned(),
        ),
    };

    let mut st = state.lock().expect("fake lock");
    st.shell_counter += 1;
    let shell_id = format!("sh_{}", st.shell_counter);
    st.shells.insert(
        shell_id.clone(),
        FakeShellRecord {
            id: shell_id,
            session_id: id,
            command,
            status,
            exit,
            output,
        },
    );
    Ok(StatusCode::NO_CONTENT)
}

async fn fake_shell_get(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(shell_id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let Some(record) = effective_shell_record(&mut state.lock().expect("fake lock"), &shell_id)
    else {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({ "_tag": "ShellNotFoundError", "message": "shell not found" })),
        ));
    };
    let mut info = json!({
        "id": record.id,
        "status": record.status,
        "command": record.command,
        "metadata": {},
    });
    if let Some(exit) = record.exit {
        info["exit"] = json!(exit);
    }
    Ok(Json(json!({ "data": info })))
}

async fn fake_shell_output(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(shell_id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let st = state.lock().expect("fake lock");
    let Some(record) = shell_record_for_polls(&st, &shell_id) else {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({ "_tag": "ShellNotFoundError", "message": "shell not found" })),
        ));
    };
    let size = record.output.len();
    Ok(Json(json!({
        "data": {
            "output": record.output,
            "cursor": size,
            "size": size,
            "truncated": false,
        }
    })))
}

async fn fake_session_messages(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let st = &mut *state.lock().expect("fake lock");
    if params.get("type").is_some_and(|t| t != "shell") {
        return Ok(Json(json!({ "data": [] })));
    }
    let shell_ids: Vec<String> = st
        .shells
        .values()
        .filter(|r| r.session_id == id)
        .map(|r| r.id.clone())
        .collect();
    let messages: Vec<Value> = shell_ids
        .into_iter()
        .filter_map(|shell_id| {
            let r = effective_shell_record(st, &shell_id)?;
            let output_len = r.output.len();
            Some(json!({
                "id": format!("msg_{}", r.id),
                "type": "shell",
                "shellID": r.id,
                "command": r.command,
                "status": r.status,
                "exit": r.exit,
                "output": {
                    "output": r.output,
                    "cursor": output_len,
                    "size": output_len,
                    "truncated": false,
                }
            }))
        })
        .collect();
    Ok(Json(json!({ "data": messages })))
}

async fn fake_project(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let st = state.lock().expect("fake lock");
    Ok(Json(st.project_list.clone()))
}

async fn fake_empty_data(headers: HeaderMap) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!({ "data": {} })))
}

async fn fake_session_list(headers: HeaderMap) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!({ "data": [] })))
}

async fn fake_active(headers: HeaderMap) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!({ "data": {} })))
}

async fn spawn_fake_opencode() -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        project_list: json!([]),
        ..Default::default()
    }));
    let app = Router::new()
        .route("/api/project", get(fake_project))
        .route("/api/session", get(fake_session_list))
        .route("/api/session/active", get(fake_active))
        .route("/api/session/{id}/shell", post(fake_session_shell))
        .route("/api/session/{id}/message", get(fake_session_messages))
        .route("/api/session/{id}/agent", post(fake_empty_data))
        .route("/api/session/{id}/model", post(fake_empty_data))
        .route("/api/session/{id}/prompt", post(fake_empty_data))
        .route("/api/session/{id}/interrupt", post(fake_empty_data))
        .route("/api/session/{id}/form", get(fake_empty_data))
        .route("/api/session/{id}/permission", get(fake_empty_data))
        .route("/api/shell/{id}", get(fake_shell_get))
        .route("/api/shell/{id}/output", get(fake_shell_output))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fake opencode binds");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://127.0.0.1:{}", addr.port()), state)
}

async fn send(app: Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = app.oneshot(request).await.expect("service responds");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body readable")
        .to_bytes()
        .to_vec();
    (status, headers, bytes)
}

fn session_cookie_pair(headers: &HeaderMap) -> String {
    let raw = headers
        .get(header::SET_COOKIE)
        .expect("Set-Cookie header")
        .to_str()
        .expect("valid utf8");
    raw.split(';')
        .map(str::trim)
        .find(|p| p.starts_with("session="))
        .expect("session cookie")
        .to_owned()
}

async fn request_json_auth(
    app: Router,
    method: &str,
    uri: &str,
    cookie: Option<&str>,
    bearer: Option<&str>,
    payload: Option<&Value>,
) -> (StatusCode, HeaderMap, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if payload.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    if let Some(c) = cookie {
        builder = builder.header(header::COOKIE, c);
    }
    if let Some(token) = bearer {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let body = match payload {
        Some(p) => Body::from(serde_json::to_string(p).expect("serialize")),
        None => Body::empty(),
    };
    let request = builder.body(body).expect("request builds");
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
    request_json_auth(app, "POST", uri, cookie, None, Some(payload)).await
}

async fn post_json_bearer(
    app: Router,
    uri: &str,
    payload: &Value,
    bearer: &str,
) -> (StatusCode, HeaderMap, Value) {
    request_json_auth(app, "POST", uri, None, Some(bearer), Some(payload)).await
}

struct Setup {
    app: Router,
    cookie: String,
    fake: Arc<Mutex<FakeState>>,
    db_url: String,
    root: PathBuf,
}

async fn setup() -> Setup {
    let root = temp_root();
    let db_url = temp_database_url();
    let (fake_url, fake) = spawn_fake_opencode().await;
    let mut config = Config::for_test(&db_url);
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    let app = build_app(config).await.expect("build_app succeeds");
    let (status, headers, body) = post_json(
        app.clone(),
        "/api/auth/bootstrap",
        &json!({ "email": EMAIL, "name": NAME, "password": PASSWORD }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "bootstrap: {body}");
    let cookie = session_cookie_pair(&headers);
    Setup {
        app,
        cookie,
        fake,
        db_url,
        root,
    }
}

async fn create_project(s: &Setup, name: &str) -> String {
    let dir = s.root.join(name);
    std::fs::create_dir_all(&dir).expect("project dir");
    let canonical = std::fs::canonicalize(&dir).expect("canonicalize");
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/projects",
        &json!({ "name": name, "directory": canonical.display().to_string() }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create project: {body}");
    body["id"].as_str().expect("project id").to_owned()
}

async fn create_card(s: &Setup, project_id: &str, title: &str) -> String {
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/cards",
        &json!({ "project_id": project_id, "title": title, "description": "test" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create card: {body}");
    body["id"].as_str().expect("card id").to_owned()
}

async fn set_card_session(s: &Setup, card_id: &str, session_id: &str) {
    let pool = sqlx::SqlitePool::connect(&s.db_url)
        .await
        .expect("db connects");
    sqlx::query("UPDATE cards SET session_id = ? WHERE id = ?")
        .bind(session_id)
        .bind(card_id)
        .execute(&pool)
        .await
        .expect("set card session");
    pool.close().await;
}

async fn set_coordinator_session(s: &Setup, project_id: &str, upstream_session_id: &str) {
    let pool = sqlx::SqlitePool::connect(&s.db_url)
        .await
        .expect("db connects");
    let now = chrono::Utc::now().to_rfc3339();
    sqlx::query(
        "INSERT INTO coordinator_chat_sessions \
         (id, project_id, session_id, title, is_active, created_at, updated_at) \
         VALUES (?, ?, ?, NULL, 1, ?, ?)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(project_id)
    .bind(upstream_session_id)
    .bind(&now)
    .bind(&now)
    .execute(&pool)
    .await
    .expect("insert coordinator session");
    pool.close().await;
}

fn sha256_hex(text: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

async fn insert_card_token(s: &Setup, token: &str, project_id: &str, card_id: &str) {
    let pool = sqlx::SqlitePool::connect(&s.db_url)
        .await
        .expect("db connects");
    let now = chrono::Utc::now();
    sqlx::query(
        "INSERT INTO api_tokens \
         (id, token_hash, project_id, card_id, session_id, agent_slug, created_at, expires_at, revoked_at) \
         VALUES (?, ?, ?, ?, ?, NULL, ?, ?, NULL)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(sha256_hex(token))
    .bind(project_id)
    .bind(card_id)
    .bind("card_ses_1")
    .bind(now.to_rfc3339())
    .bind((now + chrono::Duration::hours(1)).to_rfc3339())
    .execute(&pool)
    .await
    .expect("insert card token");
    pool.close().await;
}

async fn insert_review_token(s: &Setup, token: &str, project_id: &str, card_id: &str) {
    let pool = sqlx::SqlitePool::connect(&s.db_url)
        .await
        .expect("db connects");
    let now = chrono::Utc::now();
    sqlx::query(
        "INSERT INTO api_tokens \
         (id, token_hash, project_id, card_id, session_id, agent_slug, token_kind, review_round, created_at, expires_at, revoked_at) \
         VALUES (?, ?, ?, ?, ?, NULL, 'review', 1, ?, ?, NULL)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(sha256_hex(token))
    .bind(project_id)
    .bind(card_id)
    .bind("rev_ses_1")
    .bind(now.to_rfc3339())
    .bind((now + chrono::Duration::hours(1)).to_rfc3339())
    .execute(&pool)
    .await
    .expect("insert review token");
    pool.close().await;
}

fn shell_calls(fake: &Arc<Mutex<FakeState>>) -> Vec<ShellCall> {
    fake.lock().expect("fake lock").shell_calls.clone()
}

#[tokio::test]
async fn card_session_shell_success_exit_zero_returns_structured_outcome() {
    let s = setup().await;
    let project_id = create_project(&s, "proj").await;
    let card_id = create_card(&s, &project_id, "Shell test").await;
    set_card_session(&s, &card_id, "card_ses_1").await;

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/session-shell"),
        &json!({ "command": "echo hello" }),
        Some(&s.cookie),
    )
    .await;

    assert_eq!(
        status,
        StatusCode::OK,
        "card session shell should succeed, got: {body}"
    );
    assert_eq!(body["status"], json!("ok"), "body: {body}");
    assert_eq!(body["exit_code"], json!(0), "body: {body}");
    assert!(
        body["shell_id"].as_str().is_some_and(|id| !id.is_empty()),
        "response must carry a shell_id, got: {body}"
    );
    assert!(
        body["output"].as_str().is_some(),
        "response must carry output, got: {body}"
    );
    assert_eq!(body["session_id"], json!("card_ses_1"), "body: {body}");

    let calls = shell_calls(&s.fake);
    assert_eq!(
        calls.len(),
        1,
        "expected exactly one upstream shell call, got: {calls:?}"
    );
    assert_eq!(calls[0].session_id, "card_ses_1");
}

#[tokio::test]
async fn card_session_shell_upstream_request_shape_command_only_with_basic_auth() {
    let s = setup().await;
    let project_id = create_project(&s, "proj").await;
    let card_id = create_card(&s, &project_id, "Shell shape").await;
    set_card_session(&s, &card_id, "card_ses_1").await;

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/session-shell"),
        &json!({ "command": "ls -la" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "shell should succeed, got: {body}");

    let calls = shell_calls(&s.fake);
    assert_eq!(calls.len(), 1, "expected one upstream call, got: {calls:?}");
    let call = &calls[0];

    assert_eq!(
        call.auth_header, EXPECTED_AUTH,
        "upstream shell call must carry the board OpenCode Basic-auth header"
    );

    let value: Value = serde_json::from_str(&call.raw_body)
        .unwrap_or_else(|e| panic!("shell body must be JSON ({e}): {}", call.raw_body));
    let obj = value
        .as_object()
        .unwrap_or_else(|| panic!("shell body must be an object: {}", call.raw_body));
    assert_eq!(
        obj.len(),
        1,
        "shell request body must contain exactly one key (command), got: {}",
        call.raw_body
    );
    assert_eq!(
        obj.get("command").and_then(Value::as_str),
        Some("ls -la"),
        "shell request body must carry the command verbatim: {}",
        call.raw_body
    );
    for forbidden in [
        "cwd",
        "env",
        "timeout",
        "timeout_seconds",
        "session_id",
        "sessionID",
    ] {
        assert!(
            !obj.contains_key(forbidden),
            "shell request must not send a forbidden field (additionalProperties:false): {}",
            call.raw_body
        );
    }
}

#[tokio::test]
async fn card_session_shell_nonzero_exit_returns_actionable_error_with_exit_code_and_output() {
    let s = setup().await;
    let project_id = create_project(&s, "proj").await;
    let card_id = create_card(&s, &project_id, "Shell fail").await;
    set_card_session(&s, &card_id, "card_ses_1").await;
    {
        let mut st = s.fake.lock().expect("fake lock");
        st.status_overrides.push((
            "fail-command".to_owned(),
            "exited".to_owned(),
            Some(3),
            "error: something went wrong".to_owned(),
        ));
    }

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/session-shell"),
        &json!({ "command": "fail-command" }),
        Some(&s.cookie),
    )
    .await;

    assert_eq!(
        status,
        StatusCode::OK,
        "non-zero exit should still return 200 with structured error, got: {body}"
    );
    assert_eq!(body["status"], json!("error"), "body: {body}");
    assert_eq!(body["exit_code"], json!(3), "body: {body}");
    let error = body["error"].as_str().unwrap_or("");
    assert!(
        error.contains('3'),
        "error must name the exit code 3, got: {error}"
    );
    assert!(
        error.contains("something went wrong"),
        "error must include an output tail, got: {error}"
    );
}

#[tokio::test]
async fn card_session_shell_timeout_returns_actionable_error() {
    let s = setup().await;
    let project_id = create_project(&s, "proj").await;
    let card_id = create_card(&s, &project_id, "Shell timeout").await;
    set_card_session(&s, &card_id, "card_ses_1").await;
    {
        let mut st = s.fake.lock().expect("fake lock");
        st.status_overrides.push((
            "slow-command".to_owned(),
            "timeout".to_owned(),
            None,
            "partial output".to_owned(),
        ));
    }

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/session-shell"),
        &json!({ "command": "slow-command" }),
        Some(&s.cookie),
    )
    .await;

    assert_eq!(
        status,
        StatusCode::OK,
        "timeout should return 200, got: {body}"
    );
    assert_eq!(body["status"], json!("timeout"), "body: {body}");
    let error = body["error"].as_str().unwrap_or("");
    assert!(
        error.to_lowercase().contains("timeout") || error.to_lowercase().contains("timed out"),
        "error must mention timeout, got: {error}"
    );
}

#[tokio::test]
async fn card_session_shell_killed_returns_actionable_error() {
    let s = setup().await;
    let project_id = create_project(&s, "proj").await;
    let card_id = create_card(&s, &project_id, "Shell killed").await;
    set_card_session(&s, &card_id, "card_ses_1").await;
    {
        let mut st = s.fake.lock().expect("fake lock");
        st.status_overrides.push((
            "kill-command".to_owned(),
            "killed".to_owned(),
            None,
            "".to_owned(),
        ));
    }

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/session-shell"),
        &json!({ "command": "kill-command" }),
        Some(&s.cookie),
    )
    .await;

    assert_eq!(
        status,
        StatusCode::OK,
        "killed should return 200, got: {body}"
    );
    assert_eq!(body["status"], json!("killed"), "body: {body}");
    let error = body["error"].as_str().unwrap_or("");
    assert!(
        error.to_lowercase().contains("kill"),
        "error must mention killed, got: {error}"
    );
}

#[tokio::test]
async fn card_session_shell_missing_shell_api_returns_502_naming_requirement() {
    let s = setup().await;
    let project_id = create_project(&s, "proj").await;
    let card_id = create_card(&s, &project_id, "Shell no API").await;
    set_card_session(&s, &card_id, "card_ses_1").await;
    {
        let mut st = s.fake.lock().expect("fake lock");
        st.shell_route_missing = true;
    }

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/session-shell"),
        &json!({ "command": "echo hi" }),
        Some(&s.cookie),
    )
    .await;

    assert_eq!(
        status,
        StatusCode::BAD_GATEWAY,
        "missing shell API should be 502, got: {body}"
    );
    let text = body.to_string();
    assert!(
        text.to_lowercase().contains("shell"),
        "error must name the session shell API requirement, got: {text}"
    );
}

#[tokio::test]
async fn card_session_shell_missing_session_returns_actionable_400() {
    let s = setup().await;
    let project_id = create_project(&s, "proj").await;
    let card_id = create_card(&s, &project_id, "Shell no session").await;

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/session-shell"),
        &json!({ "command": "echo hi" }),
        Some(&s.cookie),
    )
    .await;

    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "missing session should be 400, got: {body}"
    );
    let text = body.to_string();
    assert!(
        text.to_lowercase().contains("session"),
        "error must mention the missing session, got: {text}"
    );
    let calls = shell_calls(&s.fake);
    assert!(
        calls.is_empty(),
        "no upstream shell call should be made when the card has no session, got: {calls:?}"
    );
}

#[tokio::test]
async fn card_session_shell_empty_command_returns_400() {
    let s = setup().await;
    let project_id = create_project(&s, "proj").await;
    let card_id = create_card(&s, &project_id, "Shell empty").await;
    set_card_session(&s, &card_id, "card_ses_1").await;

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/session-shell"),
        &json!({ "command": "   " }),
        Some(&s.cookie),
    )
    .await;

    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "empty command should be 400, got: {body}"
    );
    let calls = shell_calls(&s.fake);
    assert!(
        calls.is_empty(),
        "no upstream call for empty command, got: {calls:?}"
    );
}

#[tokio::test]
async fn card_session_shell_unknown_card_returns_404() {
    let s = setup().await;
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{}/session-shell", Uuid::new_v4()),
        &json!({ "command": "echo hi" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "unknown card should be 404, got: {body}"
    );
}

#[tokio::test]
async fn card_session_shell_unauthenticated_returns_401() {
    let s = setup().await;
    let project_id = create_project(&s, "proj").await;
    let card_id = create_card(&s, &project_id, "Shell auth").await;
    set_card_session(&s, &card_id, "card_ses_1").await;

    let (status, _h, _body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/session-shell"),
        &json!({ "command": "echo hi" }),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unauthenticated request should be 401"
    );
}

#[tokio::test]
async fn card_session_shell_bearer_card_token_returns_403() {
    let s = setup().await;
    let project_id = create_project(&s, "proj").await;
    let card_id = create_card(&s, &project_id, "Shell bearer").await;
    set_card_session(&s, &card_id, "card_ses_1").await;
    let token = "card-token-should-be-forbidden";
    insert_card_token(&s, token, &project_id, &card_id).await;

    let (status, _h, body) = post_json_bearer(
        s.app.clone(),
        &format!("/api/cards/{card_id}/session-shell"),
        &json!({ "command": "echo hi" }),
        token,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "card-scoped Bearer token must get 403 on the human-only shell route, got: {body}"
    );
    let calls = shell_calls(&s.fake);
    assert!(
        calls.is_empty(),
        "no upstream shell call should be made for a forbidden token, got: {calls:?}"
    );
}

#[tokio::test]
async fn card_session_shell_bearer_review_token_returns_403() {
    let s = setup().await;
    let project_id = create_project(&s, "proj").await;
    let card_id = create_card(&s, &project_id, "Shell review token").await;
    set_card_session(&s, &card_id, "card_ses_1").await;
    let token = "review-token-should-be-forbidden";
    insert_review_token(&s, token, &project_id, &card_id).await;

    let (status, _h, body) = post_json_bearer(
        s.app.clone(),
        &format!("/api/cards/{card_id}/session-shell"),
        &json!({ "command": "echo hi" }),
        token,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "review-scoped Bearer token must get 403 on the human-only shell route, got: {body}"
    );
    let calls = shell_calls(&s.fake);
    assert!(
        calls.is_empty(),
        "no upstream shell call should be made for a forbidden review token, got: {calls:?}"
    );
}

#[tokio::test]
async fn coordinator_chat_shell_success_exit_zero_returns_structured_outcome() {
    let s = setup().await;
    let project_id = create_project(&s, "proj").await;
    set_coordinator_session(&s, &project_id, "coord_ses_1").await;

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/coordinator-chat/shell"),
        &json!({ "command": "echo hello" }),
        Some(&s.cookie),
    )
    .await;

    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator shell should succeed, got: {body}"
    );
    assert_eq!(body["status"], json!("ok"), "body: {body}");
    assert_eq!(body["exit_code"], json!(0), "body: {body}");
    assert!(
        body["shell_id"].as_str().is_some_and(|id| !id.is_empty()),
        "response must carry a shell_id, got: {body}"
    );
    assert_eq!(body["session_id"], json!("coord_ses_1"), "body: {body}");

    let calls = shell_calls(&s.fake);
    assert_eq!(
        calls.len(),
        1,
        "expected exactly one upstream shell call, got: {calls:?}"
    );
    assert_eq!(calls[0].session_id, "coord_ses_1");
}

#[tokio::test]
async fn coordinator_chat_shell_upstream_request_shape_command_only() {
    let s = setup().await;
    let project_id = create_project(&s, "proj").await;
    set_coordinator_session(&s, &project_id, "coord_ses_1").await;

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/coordinator-chat/shell"),
        &json!({ "command": "pwd" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "shell should succeed, got: {body}");

    let calls = shell_calls(&s.fake);
    assert_eq!(calls.len(), 1, "expected one upstream call, got: {calls:?}");
    let call = &calls[0];
    assert_eq!(call.auth_header, EXPECTED_AUTH);
    let value: Value = serde_json::from_str(&call.raw_body)
        .unwrap_or_else(|e| panic!("shell body must be JSON ({e}): {}", call.raw_body));
    let obj = value.as_object().expect("shell body must be an object");
    assert_eq!(
        obj.len(),
        1,
        "shell request body must contain exactly command, got: {}",
        call.raw_body
    );
    assert_eq!(
        obj.get("command").and_then(Value::as_str),
        Some("pwd"),
        "command must be passed verbatim: {}",
        call.raw_body
    );
}

#[tokio::test]
async fn coordinator_chat_shell_nonzero_exit_returns_actionable_error() {
    let s = setup().await;
    let project_id = create_project(&s, "proj").await;
    set_coordinator_session(&s, &project_id, "coord_ses_1").await;
    {
        let mut st = s.fake.lock().expect("fake lock");
        st.status_overrides.push((
            "bad-command".to_owned(),
            "exited".to_owned(),
            Some(127),
            "command not found".to_owned(),
        ));
    }

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/coordinator-chat/shell"),
        &json!({ "command": "bad-command" }),
        Some(&s.cookie),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "got: {body}");
    assert_eq!(body["status"], json!("error"), "body: {body}");
    assert_eq!(body["exit_code"], json!(127), "body: {body}");
    let error = body["error"].as_str().unwrap_or("");
    assert!(
        error.contains("127"),
        "error must name exit code 127, got: {error}"
    );
    assert!(
        error.contains("command not found"),
        "error must include output tail, got: {error}"
    );
}

#[tokio::test]
async fn coordinator_chat_shell_missing_session_returns_actionable_400() {
    let s = setup().await;
    let project_id = create_project(&s, "proj").await;

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/coordinator-chat/shell"),
        &json!({ "command": "echo hi" }),
        Some(&s.cookie),
    )
    .await;

    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "missing coordinator upstream session should be 400, got: {body}"
    );
    let calls = shell_calls(&s.fake);
    assert!(
        calls.is_empty(),
        "no upstream shell call when there is no coordinator session, got: {calls:?}"
    );
}

#[tokio::test]
async fn coordinator_chat_shell_unknown_project_returns_404() {
    let s = setup().await;
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/projects/{}/coordinator-chat/shell", Uuid::new_v4()),
        &json!({ "command": "echo hi" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "unknown project should be 404, got: {body}"
    );
}

#[tokio::test]
async fn coordinator_chat_shell_unauthenticated_returns_401() {
    let s = setup().await;
    let project_id = create_project(&s, "proj").await;
    set_coordinator_session(&s, &project_id, "coord_ses_1").await;

    let (status, _h, _body) = post_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/coordinator-chat/shell"),
        &json!({ "command": "echo hi" }),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unauthenticated should be 401"
    );
}

#[tokio::test]
async fn coordinator_chat_shell_bearer_token_returns_403() {
    let s = setup().await;
    let project_id = create_project(&s, "proj").await;
    let card_id = create_card(&s, &project_id, "dummy").await;
    set_coordinator_session(&s, &project_id, "coord_ses_1").await;
    let token = "coordinator-token-should-be-forbidden";
    insert_card_token(&s, token, &project_id, &card_id).await;

    let (status, _h, body) = post_json_bearer(
        s.app.clone(),
        &format!("/api/projects/{project_id}/coordinator-chat/shell"),
        &json!({ "command": "echo hi" }),
        token,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "Bearer token must get 403 on the human-only coordinator shell route, got: {body}"
    );
    let calls = shell_calls(&s.fake);
    assert!(
        calls.is_empty(),
        "no upstream shell call for a forbidden token, got: {calls:?}"
    );
}

#[tokio::test]
async fn coordinator_chat_shell_missing_shell_api_returns_502() {
    let s = setup().await;
    let project_id = create_project(&s, "proj").await;
    set_coordinator_session(&s, &project_id, "coord_ses_1").await;
    {
        let mut st = s.fake.lock().expect("fake lock");
        st.shell_route_missing = true;
    }

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/coordinator-chat/shell"),
        &json!({ "command": "echo hi" }),
        Some(&s.cookie),
    )
    .await;

    assert_eq!(
        status,
        StatusCode::BAD_GATEWAY,
        "missing shell API should be 502, got: {body}"
    );
}

#[tokio::test]
async fn card_session_shell_polls_while_running_until_shell_exits() {
    let s = setup().await;
    let project_id = create_project(&s, "proj").await;
    let card_id = create_card(&s, &project_id, "Shell polling").await;
    set_card_session(&s, &card_id, "card_ses_1").await;
    {
        let mut st = s.fake.lock().expect("fake lock");
        st.status_overrides.push((
            "poll-command".to_owned(),
            "exited".to_owned(),
            Some(0),
            "poll completed output".to_owned(),
        ));
        // First three status polls report `running` with no exit, then `exited`.
        st.running_polls.push(("poll-command".to_owned(), 3));
    }

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/session-shell"),
        &json!({ "command": "poll-command" }),
        Some(&s.cookie),
    )
    .await;

    assert_eq!(
        status,
        StatusCode::OK,
        "running shell that exits should succeed after polling, got: {body}"
    );
    assert_eq!(body["status"], json!("ok"), "body: {body}");
    assert_eq!(body["exit_code"], json!(0), "body: {body}");
    assert_eq!(
        body["output"],
        json!("poll completed output"),
        "body: {body}"
    );
    let shell_id = body["shell_id"].as_str().expect("shell_id");
    let polls = s
        .fake
        .lock()
        .expect("fake lock")
        .poll_counts
        .get(shell_id)
        .copied()
        .unwrap_or(0);
    assert!(
        polls >= 3,
        "board must poll the running shell until it exits (polls={polls}), body: {body}"
    );
}

#[tokio::test]
async fn card_session_shell_generic_upstream_http_500_returns_502_actionable_error() {
    let s = setup().await;
    let project_id = create_project(&s, "proj").await;
    let card_id = create_card(&s, &project_id, "Shell http 500").await;
    set_card_session(&s, &card_id, "card_ses_1").await;
    {
        let mut st = s.fake.lock().expect("fake lock");
        st.shell_http_error = Some((500, "upstream internal error".to_owned()));
    }

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/session-shell"),
        &json!({ "command": "echo hi" }),
        Some(&s.cookie),
    )
    .await;

    assert_eq!(
        status,
        StatusCode::BAD_GATEWAY,
        "generic upstream shell API 500 should be 502, got: {body}"
    );
    let text = body.to_string().to_lowercase();
    assert!(
        text.contains("shell"),
        "error must name the session shell API requirement, got: {text}"
    );
    assert!(
        text.contains("500"),
        "error must include the upstream HTTP status, got: {text}"
    );
}
