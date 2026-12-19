//! WebUI composer parity: slash commands, @-mentions, drag-drop, queue
//! while busy, edit/retry — on both composers (coordinator + card session).
//!
//! Server contract under test:
//! - `GET /api/opencode/commands` merges the built-ins the board executes
//!   itself (`compact`, `undo`, `redo`, `help`) with the custom commands
//!   upstream lists at `GET /api/command`.
//! - `POST /api/cards/{id}/session-command {name,text}` forwards custom
//!   commands to upstream `POST /api/session/{id}/command`, runs built-ins
//!   (`compact` → upstream compact, `undo` → revert stage+commit of the
//!   last user message, `redo` → clear revert, `help` → explanation with
//!   no upstream call), and rejects unknown names with 400 *before* any
//!   upstream command is sent.
//! - `POST /api/projects/{id}/coordinator-command` is the coordinator-chat
//!   twin of the session command endpoint.
//! - `session-prompt` / coordinator chat accept `delivery:"queue"|"steer"`
//!   and forward it upstream; anything else is a 400 before prompting.
//! - `GET /api/projects/{id}/opencode/files?q=` proxies upstream
//!   `/api/fs/find` for @-mention suggestions.
//! - Non-image inline attachments are forwarded like images.
//!
//! Frontend contract (static): both composers get a keyboard-navigable
//! slash menu, an @-mention menu, drag-drop attachment, a visible
//! removable queued-message list, and Edit/Retry on user messages.

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";

fn temp_database_url() -> (String, PathBuf) {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-composer-webui-parity-{}.sqlite",
        Uuid::new_v4()
    ));
    (format!("sqlite://{}?mode=rwc", path.display()), path)
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-composer-webui-root-{}",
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

#[derive(Default)]
struct FakeState {
    prompts: Vec<Value>,
    commands: Vec<Value>,
    compacts: usize,
    revert_stages: Vec<Value>,
    revert_commits: usize,
    revert_clears: usize,
    find_queries: Vec<String>,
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

async fn fake_prompt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    state.lock().expect("fake state lock").prompts.push(value);
    Ok(Json(json!({ "data": {} })))
}

async fn fake_session_command(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    state.lock().expect("fake state lock").commands.push(value);
    Ok(Json(json!({ "data": {} })))
}

async fn fake_compact(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
    _body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    state.lock().expect("fake state lock").compacts += 1;
    Ok(Json(json!({ "data": {} })))
}

async fn fake_messages(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let _ = state;
    Ok(Json(json!({
        "data": [
            { "id": "msg_first", "type": "user" },
            { "id": "msg_reply", "type": "assistant" },
            { "id": "msg_last_user", "type": "user" }
        ]
    })))
}

async fn fake_revert_stage(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    state
        .lock()
        .expect("fake state lock")
        .revert_stages
        .push(value);
    Ok(Json(json!({ "data": {} })))
}

async fn fake_revert_commit(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
    _body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    state.lock().expect("fake state lock").revert_commits += 1;
    Ok(Json(json!({ "data": {} })))
}

async fn fake_revert_clear(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    state.lock().expect("fake state lock").revert_clears += 1;
    Ok(Json(json!({ "data": {} })))
}

async fn fake_command_list(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let _ = state;
    Ok(Json(json!({
        "data": [
            { "name": "tddfree", "description": "Strict TDD loop" },
            { "name": "review", "description": "review changes" }
        ]
    })))
}

async fn fake_fs_find(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    state
        .lock()
        .expect("fake state lock")
        .find_queries
        .push(params.get("query").cloned().unwrap_or_default());
    Ok(Json(json!({
        "data": [
            { "path": "src/lib.rs", "type": "file" },
            { "path": "src/main.rs", "type": "file" }
        ]
    })))
}

async fn fake_create_session(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    _body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let _ = state;
    Ok(Json(json!({ "data": { "id": "ses_coord_fake" } })))
}

async fn fake_ok(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    _body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let _ = state;
    Ok(Json(json!({ "data": {} })))
}

async fn spawn_fake_opencode() -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState::default()));
    let app = Router::new()
        .route("/api/session/{id}/prompt", post(fake_prompt))
        .route("/api/session/{id}/command", post(fake_session_command))
        .route("/api/session/{id}/compact", post(fake_compact))
        .route("/api/session/{id}/message", get(fake_messages))
        .route("/api/session/{id}/revert/stage", post(fake_revert_stage))
        .route("/api/session/{id}/revert/commit", post(fake_revert_commit))
        .route("/api/session/{id}/revert", delete(fake_revert_clear))
        .route("/api/command", get(fake_command_list))
        .route("/api/fs/find", get(fake_fs_find))
        .route("/api/session", post(fake_create_session))
        .route("/api/session/{id}/agent", post(fake_ok))
        .route("/api/session/{id}/model", post(fake_ok))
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

async fn get_text_no_auth(app: Router, uri: &str) -> (StatusCode, String) {
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("request should build");
    let (status, _headers, bytes) = send(app, request).await;
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

struct Setup {
    app: Router,
    cookie: String,
    project_id: String,
    card_id: String,
    fake: Arc<Mutex<FakeState>>,
    _db_url: String,
    _root: PathBuf,
    _dir: PathBuf,
    _db_path: PathBuf,
}

async fn setup() -> Setup {
    let root = temp_project_root();
    let dir = project_dir(&root, "alpha");
    let (db_url, db_path) = temp_database_url();
    let (fake_url, fake) = spawn_fake_opencode().await;

    let mut config = Config::for_test(&db_url);
    config.opencode_url = fake_url;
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
    let project_id = project["id"].as_str().expect("project id").to_owned();

    let (status, _h, board) = get_json(
        app.clone(),
        &format!("/api/projects/{project_id}/board"),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "board should load, got: {board}");
    let in_progress_list = board["lists"]
        .as_array()
        .expect("board.lists should be an array")
        .iter()
        .find(|list| list["kind"].as_str() == Some("in_progress"))
        .and_then(|list| list["id"].as_str())
        .expect("board should have an in_progress list")
        .to_owned();

    let (status, _h, card) = post_json(
        app.clone(),
        "/api/cards",
        &json!({ "project_id": project_id, "title": "WebUI parity card", "description": "drive the composer" }),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create card: {card}");
    let card_id = card["id"].as_str().expect("card id").to_owned();

    let (status, _h, moved) = request_json(
        app.clone(),
        "PATCH",
        &format!("/api/cards/{card_id}"),
        Some(&cookie),
        Some(&json!({ "list_id": in_progress_list })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "move card to in_progress: {moved}");

    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&db_url)
        .await
        .expect("test should connect to the board database");
    sqlx::query("UPDATE cards SET session_id = ? WHERE id = ?")
        .bind("ses_webui_parity")
        .bind(&card_id)
        .execute(&pool)
        .await
        .expect("test should attach a session id");
    pool.close().await;

    Setup {
        app,
        cookie,
        project_id,
        card_id,
        fake,
        _db_url: db_url,
        _root: root,
        _dir: dir,
        _db_path: db_path,
    }
}

fn fake_snapshot(fake: &Arc<Mutex<FakeState>>) -> FakeState {
    let s = fake.lock().expect("fake state lock");
    FakeState {
        prompts: s.prompts.clone(),
        commands: s.commands.clone(),
        compacts: s.compacts,
        revert_stages: s.revert_stages.clone(),
        revert_commits: s.revert_commits,
        revert_clears: s.revert_clears,
        find_queries: s.find_queries.clone(),
    }
}

#[tokio::test]
async fn commands_endpoint_merges_builtins_with_upstream() {
    let s = setup().await;
    let (status, _h, body) =
        get_json(s.app.clone(), "/api/opencode/commands", Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET /api/opencode/commands should be 200, got {status}: {body}"
    );
    let names: Vec<String> = body["commands"]
        .as_array()
        .unwrap_or_else(|| panic!("response should carry a commands array, got: {body}"))
        .iter()
        .filter_map(|c| c["name"].as_str().map(str::to_owned))
        .collect();
    for expected in ["compact", "undo", "redo", "help", "tddfree", "review"] {
        assert!(
            names.iter().any(|n| n == expected),
            "commands should include {expected}, got: {names:?}"
        );
    }
}

#[tokio::test]
async fn session_command_forwards_custom_command_upstream() {
    let s = setup().await;
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{}/session-command", s.card_id),
        &json!({ "name": "tddfree", "text": "fix the flaky test" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "custom slash command should succeed, got {status}: {body}"
    );
    let snap = fake_snapshot(&s.fake);
    assert_eq!(
        snap.commands.len(),
        1,
        "exactly one upstream command expected: {:?}",
        snap.commands
    );
    assert_eq!(
        snap.commands[0]["name"],
        json!("tddfree"),
        "upstream command name: {:?}",
        snap.commands
    );
    assert_eq!(
        snap.commands[0]["text"],
        json!("fix the flaky test"),
        "upstream command text: {:?}",
        snap.commands
    );
    assert!(
        snap.prompts.is_empty(),
        "a command must not also be sent as a plain prompt: {:?}",
        snap.prompts
    );
}

#[tokio::test]
async fn session_command_unknown_is_explained_not_sent() {
    let s = setup().await;
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{}/session-command", s.card_id),
        &json!({ "name": "definitely-not-a-command", "text": "" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "unknown slash command should be 400, got {status}: {body}"
    );
    let err = body["error"].as_str().unwrap_or_default();
    assert!(
        err.contains("definitely-not-a-command"),
        "error should name the unknown command, got: {err}"
    );
    assert!(
        err.contains("compact") || err.contains("tddfree"),
        "error should list available commands, got: {err}"
    );
    let snap = fake_snapshot(&s.fake);
    assert!(
        snap.commands.is_empty(),
        "unknown command must not reach upstream: {:?}",
        snap.commands
    );
    assert!(
        snap.prompts.is_empty(),
        "unknown command must not be sent as a prompt: {:?}",
        snap.prompts
    );
}

#[tokio::test]
async fn session_command_builtins_compact_undo_redo_help() {
    let s = setup().await;
    // /compact
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{}/session-command", s.card_id),
        &json!({ "name": "compact" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "/compact should succeed, got {status}: {body}"
    );
    assert_eq!(
        fake_snapshot(&s.fake).compacts,
        1,
        "/compact should call upstream compact once"
    );

    // /undo reverts the last user message (stage + commit).
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{}/session-command", s.card_id),
        &json!({ "name": "undo" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "/undo should succeed, got {status}: {body}"
    );
    let snap = fake_snapshot(&s.fake);
    assert_eq!(
        snap.revert_stages.len(),
        1,
        "/undo should stage one revert: {:?}",
        snap.revert_stages
    );
    assert_eq!(
        snap.revert_stages[0]["messageID"],
        json!("msg_last_user"),
        "undo should target the last user message: {:?}",
        snap.revert_stages
    );
    assert_eq!(
        snap.revert_commits, 1,
        "/undo should commit the staged revert"
    );

    // /redo clears the staged revert upstream.
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{}/session-command", s.card_id),
        &json!({ "name": "redo" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "/redo should succeed, got {status}: {body}"
    );
    assert_eq!(
        fake_snapshot(&s.fake).revert_clears,
        1,
        "/redo should clear the upstream revert"
    );

    // /help explains locally without touching upstream.
    let before = fake_snapshot(&s.fake);
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{}/session-command", s.card_id),
        &json!({ "name": "help" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "/help should succeed, got {status}: {body}"
    );
    let help = body["help"].as_str().unwrap_or_default();
    assert!(
        help.contains("/compact"),
        "/help should explain the built-ins, got: {help}"
    );
    let after = fake_snapshot(&s.fake);
    assert_eq!(
        after.commands.len(),
        before.commands.len(),
        "/help must not send an upstream command"
    );
    assert_eq!(
        after.prompts.len(),
        before.prompts.len(),
        "/help must not send an upstream prompt"
    );
    assert_eq!(after.compacts, before.compacts, "/help must not compact");
}

#[tokio::test]
async fn coordinator_command_forwards_and_validates() {
    let s = setup().await;
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/projects/{}/coordinator-command", s.project_id),
        &json!({ "name": "review", "text": "branch" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator slash command should succeed, got {status}: {body}"
    );
    let snap = fake_snapshot(&s.fake);
    assert_eq!(
        snap.commands.len(),
        1,
        "one upstream command expected: {:?}",
        snap.commands
    );
    assert_eq!(
        snap.commands[0]["name"],
        json!("review"),
        "upstream command name: {:?}",
        snap.commands
    );

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/projects/{}/coordinator-command", s.project_id),
        &json!({ "name": "nope-not-real" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "unknown coordinator command should be 400, got {status}: {body}"
    );
    assert_eq!(
        fake_snapshot(&s.fake).commands.len(),
        1,
        "unknown command must not reach upstream"
    );
}

#[tokio::test]
async fn session_prompt_forwards_queue_delivery_and_rejects_bogus() {
    let s = setup().await;
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{}/session-prompt", s.card_id),
        &json!({ "text": "queued follow-up", "delivery": "queue" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "queued prompt should succeed, got {status}: {body}"
    );
    let snap = fake_snapshot(&s.fake);
    assert_eq!(
        snap.prompts.len(),
        1,
        "one upstream prompt expected: {:?}",
        snap.prompts
    );
    assert_eq!(
        snap.prompts[0]["delivery"],
        json!("queue"),
        "delivery should be forwarded upstream: {:?}",
        snap.prompts
    );

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{}/session-prompt", s.card_id),
        &json!({ "text": "must not be sent", "delivery": "whenever" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "bogus delivery should be 400, got {status}: {body}"
    );
    assert_eq!(
        fake_snapshot(&s.fake).prompts.len(),
        1,
        "bogus delivery must not prompt upstream"
    );
}

#[tokio::test]
async fn session_prompt_forwards_non_image_attachments() {
    let s = setup().await;
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{}/session-prompt", s.card_id),
        &json!({
            "text": "see attached log",
            "files": [{ "name": "build.log", "mime": "text/plain", "data_base64": "aGVsbG8=" }],
        }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "non-image attachment prompt should succeed, got {status}: {body}"
    );
    let snap = fake_snapshot(&s.fake);
    assert_eq!(
        snap.prompts.len(),
        1,
        "one upstream prompt expected: {:?}",
        snap.prompts
    );
    let files = snap.prompts[0]["files"]
        .as_array()
        .expect("upstream prompt should carry files");
    assert_eq!(files.len(), 1, "one file part expected: {files:?}");
    assert_eq!(files[0]["name"], json!("build.log"), "file name: {files:?}");
    assert_eq!(
        files[0]["uri"],
        json!("data:text/plain;base64,aGVsbG8="),
        "file uri should be a data URL: {files:?}"
    );
    assert!(
        files[0].get("data").is_none(),
        "file must not carry data key: {files:?}"
    );
    assert!(
        files[0].get("mime").is_none(),
        "file must not carry mime key: {files:?}"
    );
}

#[tokio::test]
async fn project_files_endpoint_proxies_upstream_find() {
    let s = setup().await;
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/opencode/files?q=lib", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "files proxy should succeed, got {status}: {body}"
    );
    assert!(
        body.to_string().contains("src/lib.rs"),
        "files proxy should return upstream hits, got: {body}"
    );
    assert_eq!(
        fake_snapshot(&s.fake).find_queries,
        vec!["lib".to_owned()],
        "the mention query should reach upstream /api/fs/find"
    );
}

#[tokio::test]
async fn frontend_composer_parity_hooks() {
    let s = setup().await;

    let (status, index) = get_text_no_auth(s.app.clone(), "/").await;
    assert_eq!(status, StatusCode::OK, "GET / should be 200");
    for needle in [
        "id=\"coordinator-chat-queue\"",
        "id=\"session-chat-queue\"",
        "id=\"coordinator-chat-composer-menu\"",
        "id=\"session-chat-composer-menu\"",
        "chat-shell-composer-menu",
        "chat-shell-queue",
    ] {
        assert!(
            index.contains(needle),
            "index.html should contain {needle}, got {} chars",
            index.chars().count()
        );
    }

    let (status, js) = get_text_no_auth(s.app.clone(), "/app.js").await;
    assert_eq!(status, StatusCode::OK, "GET /app.js should be 200");
    for needle in [
        // Slash menu + command routing on both surfaces.
        "CHAT_BUILTIN_SLASH_COMMANDS",
        "chatSlashCommands",
        "updateChatComposerMenu",
        "session-command",
        "coordinator-command",
        "/api/opencode/commands",
        // @-mention menu backed by the files proxy.
        "updateChatMentionMenu",
        "opencode/files?q=",
        // Drag-and-drop onto both composers.
        "bindChatComposerDrop",
        "chat-composer-drop-ready",
        // Queue-while-busy: visible, removable, flushed in order.
        "sessionChatQueue",
        "renderSessionChatQueue",
        "renderCoordinatorChatQueue",
        "flushSessionChatQueue",
        "delivery",
        // Edit / retry of the last user message on both surfaces.
        "session-chat-edit-btn",
        "session-chat-retry-btn",
        "coordinator-chat-edit-btn",
        "editChatMessage",
        "retrySessionChatMessage",
    ] {
        assert!(
            js.contains(needle),
            "app.js should contain {needle}, got {} chars",
            js.chars().count()
        );
    }

    let (status, css) = get_text_no_auth(s.app.clone(), "/style.css").await;
    assert_eq!(status, StatusCode::OK, "GET /style.css should be 200");
    for needle in [
        ".chat-composer-menu",
        ".chat-composer-menu-item",
        ".chat-queued-list",
        ".chat-queued-chip",
        ".chat-composer-drop-ready",
    ] {
        assert!(
            css.contains(needle),
            "style.css should contain {needle}, got {} chars",
            css.chars().count()
        );
    }
}
