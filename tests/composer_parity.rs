//! Chat composer parity (RED-first): the session composer gains Stop while
//! running, inline attachments, per-card drafts, Enter/Shift+Enter and a
//! typing/streaming indicator, matching the coordinator chat surface.
//!
//! Contract under test:
//! - `POST /api/cards/{id}/session-prompt {text, files:[{name,mime,
//!   data_base64}]}` forwards the same inline file parts as coordinator chat:
//!   upstream prompt body carries `files:[{data,mime,name,source:{type:
//!   "inline"}}]` alongside the text.
//! - Invalid `data_base64` is rejected with 400 before any upstream prompt is
//!   sent.
//! - Frontend hooks: session composer exposes stop/attach/chips/hint/typing
//!   controls and draft state; coordinator composer exposes the keyboard hint.

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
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
        "opencode-board-composer-parity-{}.sqlite",
        Uuid::new_v4()
    ));
    (format!("sqlite://{}?mode=rwc", path.display()), path)
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-composer-parity-root-{}",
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

struct FakeState {
    prompt_bodies: Vec<String>,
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
    state
        .lock()
        .expect("fake state lock")
        .prompt_bodies
        .push(String::from_utf8_lossy(&body).into_owned());
    Ok(Json(json!({ "data": {} })))
}

async fn spawn_fake_opencode() -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        prompt_bodies: Vec::new(),
    }));
    let app = Router::new()
        .route("/api/session/{id}/prompt", post(fake_prompt))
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
    let project_id = project["id"]
        .as_str()
        .unwrap_or_else(|| panic!("project should have a string id, got: {project}"))
        .to_owned();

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
        &json!({
            "project_id": project_id,
            "title": "Composer parity card",
            "description": "drive the composer",
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create card: {card}");
    let card_id = card["id"]
        .as_str()
        .unwrap_or_else(|| panic!("card should have a string id, got: {card}"))
        .to_owned();

    let (status, _h, moved) = request_json(
        app.clone(),
        "PATCH",
        &format!("/api/cards/{card_id}"),
        Some(&cookie),
        Some(&json!({ "list_id": in_progress_list })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "move card to in_progress: {moved}");

    // Give the card a live session without driving the whole coordinator:
    // the composer's API contract only depends on the stored session id.
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&db_url)
        .await
        .expect("test should connect to the board database");
    sqlx::query("UPDATE cards SET session_id = ? WHERE id = ?")
        .bind("ses_composer_parity")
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
        _root: root,
        _dir: dir,
        _db_path: db_path,
    }
}

fn prompt_bodies(fake: &Arc<Mutex<FakeState>>) -> Vec<String> {
    fake.lock().expect("fake state lock").prompt_bodies.clone()
}

#[tokio::test]
async fn session_prompt_forwards_inline_attachments() {
    let s = setup().await;

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{}/session-prompt", s.card_id),
        &json!({
            "text": "look at this screenshot",
            "files": [{
                "name": "shot.png",
                "mime": "image/png",
                "data_base64": "aGVsbG8=",
            }],
        }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "session-prompt with an inline attachment should succeed, got status {status} body: {body}"
    );

    let bodies = prompt_bodies(&s.fake);
    assert_eq!(
        bodies.len(),
        1,
        "exactly one upstream prompt expected: {bodies:?}"
    );
    let prompt: Value =
        serde_json::from_str(&bodies[0]).expect("upstream prompt body should be JSON");
    assert!(
        prompt["text"]
            .as_str()
            .is_some_and(|text| text.contains("look at this screenshot")),
        "upstream prompt should carry the user text, got: {prompt}"
    );
    let files = prompt["files"]
        .as_array()
        .unwrap_or_else(|| panic!("upstream prompt should carry files, got: {prompt}"));
    assert_eq!(files.len(), 1, "one file part expected, got: {files:?}");
    assert_eq!(
        files[0]["uri"],
        json!("data:image/png;base64,aGVsbG8="),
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
    assert_eq!(files[0]["name"], json!("shot.png"), "file name: {files:?}");
    assert_eq!(
        files[0]["source"]["type"],
        json!("inline"),
        "file source should be inline: {files:?}"
    );
}

#[tokio::test]
async fn session_prompt_defaults_empty_mime_in_data_uri() {
    let s = setup().await;

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{}/session-prompt", s.card_id),
        &json!({
            "text": "look at this blob",
            "files": [{
                "name": "blob.bin",
                "data_base64": "aGVsbG8=",
            }],
        }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "session-prompt with a mime-less attachment should succeed, got status {status} body: {body}"
    );

    let bodies = prompt_bodies(&s.fake);
    assert_eq!(
        bodies.len(),
        1,
        "exactly one upstream prompt expected: {bodies:?}"
    );
    let prompt: Value =
        serde_json::from_str(&bodies[0]).expect("upstream prompt body should be JSON");
    let files = prompt["files"]
        .as_array()
        .unwrap_or_else(|| panic!("upstream prompt should carry files, got: {prompt}"));
    assert_eq!(files.len(), 1, "one file part expected, got: {files:?}");
    assert_eq!(
        files[0]["uri"],
        json!("data:application/octet-stream;base64,aGVsbG8="),
        "empty mime should default to application/octet-stream in the data URL: {files:?}"
    );
}

#[tokio::test]
async fn session_prompt_rejects_invalid_attachment_before_prompting() {
    let s = setup().await;

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{}/session-prompt", s.card_id),
        &json!({
            "text": "this must not be sent",
            "files": [{
                "name": "bad.png",
                "mime": "image/png",
                "data_base64": "!!!not-base64!!!",
            }],
        }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "invalid data_base64 should be 400, got status {status} body: {body}"
    );
    assert!(
        prompt_bodies(&s.fake).is_empty(),
        "invalid attachments must not reach the prompt: {:?}",
        prompt_bodies(&s.fake)
    );
}

#[tokio::test]
async fn frontend_composer_hooks() {
    let s = setup().await;

    let (status, index) = get_text_no_auth(s.app.clone(), "/").await;
    assert_eq!(status, StatusCode::OK, "GET / should be 200");
    for needle in [
        "id=\"session-chat-input\"",
        "id=\"session-chat-send-btn\"",
        "id=\"session-chat-stop-btn\"",
        "id=\"session-chat-hint\"",
        "id=\"session-attach-input\"",
        "id=\"session-attach-chips\"",
        "id=\"coordinator-chat-hint\"",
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
        "session-chat-stop-btn",
        "session-attach-input",
        "renderSessionAttachmentChips",
        "sessionDrafts",
        "sessionChatSendInFlight",
        "session-chat-activity",
        "Enter to send",
        "/session-prompt",
    ] {
        assert!(
            js.contains(needle),
            "app.js should contain {needle}, got {} chars",
            js.chars().count()
        );
    }

    let _ = &s.project_id;
}
