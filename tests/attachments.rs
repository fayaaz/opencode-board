//! Tests for rich (image) uploads to cards.
//!
//! Contract under test:
//! - `POST /api/cards/{id}/attachments {filename, content_type, data_base64}`
//!   (cookie or project-scoped Bearer token): 201 attachment metadata
//!   `{id,card_id,filename,content_type,size_bytes,uploaded_by,uploader_name,
//!   created_at,url,sent_to_agent}`. A raw-body variant
//!   (`?filename=...` + image `Content-Type` header) is also accepted.
//!   Only PNG/JPEG/GIF/WebP magic-verified images up to 10 MiB are stored;
//!   empty/invalid-base64/wrong-type/spoofed uploads -> 400, oversized -> 413,
//!   unknown card -> 404, unauthenticated -> 401, cross-project token -> 403.
//!   Filenames are reduced to their basename (no path traversal).
//! - `GET /api/cards/{id}/attachments`: metadata array, oldest first.
//! - `GET /api/cards/{id}/attachments/{attachmentId}`: the stored bytes with
//!   the stored content type, `Content-Disposition: attachment`, nosniff and
//!   a sandboxing CSP; unknown attachment -> 404.
//! - `DELETE /api/cards/{id}/attachments/{attachmentId}`: cookie users only
//!   (Bearer tokens get 403); card JSON carries `attachments` metadata plus
//!   `attachment_count`.
//! - Dispatch / request-changes prompts mention unsent user attachments
//!   (filename, id, `board download` instructions) and mark them
//!   `sent_to_agent` on success; agent uploads are born sent. Manual
//!   session-chat prompts are sent verbatim instead: they do not mention
//!   pending card attachments (which stay unsent for the next non-manual
//!   follow-up) — composer `files` still forward as attachments.
//! - `tools/board upload|attachments|download` round-trips a file.
//! - The drawer UI wires the attachments endpoint (app.js/index.html).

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
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";

/// PNG signature + payload (server sniffs magic bytes).
const PNG_BYTES: &[u8] = b"\x89PNG\r\n\x1a\nfake-png-payload";
const PNG_B64: &str = "iVBORw0KGgpmYWtlLXBuZy1wYXlsb2Fk";
const GIF_B64: &str = "R0lGODlhZmFrZS1naWYtcGF5bG9hZA==";
const WEBP_B64: &str = "UklGRhQAAABXRUJQZmFrZQ==";

// ---------------------------------------------------------------------------
// Temp dirs / DB
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-attachments-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-attachments-root-{}",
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
// Fake OpenCode server (minimal, prompts recorded)
// ---------------------------------------------------------------------------

struct FakeState {
    prompt_bodies: Vec<String>,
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
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let id = {
        let mut st = state.lock().expect("fake state lock");
        st.session_counter += 1;
        let id = format!("ses_att_{}", st.session_counter);
        st.active.insert(id.clone());
        id
    };
    Ok(Json(json!({ "id": id })))
}

async fn fake_ok(
    State(_state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    _body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!({})))
}

async fn fake_interrupt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    _body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    state.lock().expect("fake state lock").active.remove(&id);
    Ok(Json(json!({})))
}

async fn fake_prompt(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    state
        .lock()
        .expect("fake state lock")
        .prompt_bodies
        .push(body_text(&body));
    Ok(Json(json!({})))
}

async fn fake_active(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mut ids: Vec<String> = state
        .lock()
        .expect("fake state lock")
        .active
        .iter()
        .cloned()
        .collect();
    ids.sort();
    let data: Vec<Value> = ids.iter().map(|id| json!({ "id": id })).collect();
    Ok(Json(json!({ "data": data })))
}

async fn fake_messages(
    State(_state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!([
        { "role": "assistant", "content": [{ "type": "text", "text": "finished" }] }
    ])))
}

async fn fake_list(
    State(_state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!([])))
}

async fn spawn_fake_opencode() -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        prompt_bodies: Vec::new(),
        active: HashSet::new(),
        session_counter: 0,
    }));
    let app = Router::new()
        .route("/api/session", post(fake_create_session))
        .route("/api/session/active", get(fake_active))
        .route("/api/session/{id}/agent", post(fake_ok))
        .route("/api/session/{id}/model", post(fake_ok))
        .route("/api/session/{id}/prompt", post(fake_prompt))
        .route("/api/session/{id}/interrupt", post(fake_interrupt))
        .route("/api/session/{id}/message", get(fake_messages))
        .route("/api/agent", get(fake_list))
        .route("/api/project", get(fake_list))
        .route("/api/info", get(fake_list))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fake opencode should bind");
    let addr = listener
        .local_addr()
        .expect("fake should have a local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://127.0.0.1:{}", addr.port()), state)
}

fn prompt_texts(fake: &Arc<Mutex<FakeState>>) -> Vec<String> {
    fake.lock()
        .expect("fake state lock")
        .prompt_bodies
        .iter()
        .map(|raw| {
            let parsed: Value = serde_json::from_str(raw).expect("prompt body should be JSON");
            parsed["text"]
                .as_str()
                .unwrap_or_else(|| panic!("prompt should have text, got: {parsed}"))
                .to_owned()
        })
        .collect()
}

fn last_prompt_text(fake: &Arc<Mutex<FakeState>>) -> String {
    prompt_texts(fake)
        .last()
        .expect("expected at least one prompt")
        .clone()
}

fn extract_token(prompt: &str) -> String {
    let marker = "BOARD_TOKEN=";
    let start = prompt
        .find(marker)
        .unwrap_or_else(|| panic!("prompt should contain BOARD_TOKEN=, got: {prompt}"));
    let rest = &prompt[start + marker.len()..];
    rest.split_whitespace()
        .next()
        .expect("token first word")
        .to_owned()
}

fn token_for_card(fake: &Arc<Mutex<FakeState>>, card_id: &str) -> String {
    let needle = format!("board get {card_id}");
    for prompt in prompt_texts(fake) {
        if prompt.contains(&needle) {
            return extract_token(&prompt);
        }
    }
    panic!(
        "no prompt mentioning card {card_id}; prompts: {:?}",
        prompt_texts(fake)
    );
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

#[allow(clippy::too_many_arguments)]
async fn request_bytes(
    app: Router,
    method: &str,
    uri: &str,
    cookie: Option<&str>,
    bearer: Option<&str>,
    content_type: Option<&str>,
    body: Vec<u8>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(ct) = content_type {
        builder = builder.header(header::CONTENT_TYPE, ct);
    }
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    if let Some(token) = bearer {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let request = builder
        .body(Body::from(body))
        .expect("request should build");
    send(app, request).await
}

async fn request_json(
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
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    if let Some(token) = bearer {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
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
    request_json(app, "POST", uri, cookie, None, Some(payload)).await
}
async fn get_json(app: Router, uri: &str, cookie: Option<&str>) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "GET", uri, cookie, None, None).await
}
async fn patch_json(
    app: Router,
    uri: &str,
    payload: &Value,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "PATCH", uri, cookie, None, Some(payload)).await
}
async fn delete_json(
    app: Router,
    uri: &str,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "DELETE", uri, cookie, None, None).await
}
async fn get_text(app: Router, uri: &str) -> (StatusCode, HeaderMap, String) {
    let (status, headers, bytes) = send(
        app,
        Request::builder()
            .method("GET")
            .uri(uri)
            .body(Body::empty())
            .expect("request builds"),
    )
    .await;
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}
async fn post_token(app: Router, uri: &str, token: &str, payload: &Value) -> (StatusCode, Value) {
    let (status, _h, body) = request_json(app, "POST", uri, None, Some(token), Some(payload)).await;
    (status, body)
}
async fn get_token_json(app: Router, uri: &str, token: &str) -> (StatusCode, Value) {
    let (status, _h, body) = request_json(app, "GET", uri, None, Some(token), None).await;
    (status, body)
}

struct Setup {
    app: Router,
    cookie: String,
    user_id: String,
    root: PathBuf,
    #[allow(dead_code)]
    dir: PathBuf,
    project_id: String,
    #[allow(dead_code)]
    agent_id: String,
    fake: Arc<Mutex<FakeState>>,
    board_url: String,
}

async fn setup_internal(listener: Option<tokio::net::TcpListener>) -> Setup {
    let root = temp_project_root();
    let dir = project_dir(&root, "alpha");
    let (fake_url, fake) = spawn_fake_opencode().await;

    let board_url = match &listener {
        Some(listener) => {
            let url = format!(
                "http://127.0.0.1:{}",
                listener.local_addr().expect("listener addr").port()
            );
            std::env::set_var("BOARD_URL", &url);
            url
        }
        None => String::new(),
    };

    let mut config = Config::for_test(&temp_database_url());
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    let app = build_app(config).await.expect("build_app should succeed");

    if let Some(listener) = listener {
        let serve_app = app.clone();
        tokio::spawn(async move {
            let _ = axum::serve(listener, serve_app).await;
        });
    }

    let (status, headers, body) = post_json(
        app.clone(),
        "/api/auth/bootstrap",
        &json!({ "email": EMAIL, "name": NAME, "password": PASSWORD }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "bootstrap: {body}");
    let user_id = body["id"].as_str().expect("user id").to_owned();
    let cookie = session_cookie_pair(&headers);

    let (status, _h, project) = post_json(
        app.clone(),
        "/api/projects",
        &json!({ "name": "Alpha", "directory": dir.display().to_string() }),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create project: {project}");
    let project_id = project["id"].as_str().expect("project id").to_owned();

    let agents_dir = dir.join(".opencode").join("agents");
    std::fs::create_dir_all(&agents_dir).expect("agents dir");
    std::fs::write(agents_dir.join("fast-coder.md"), "---\ndescription: Fast coder\nmodel: opencode-go/deepseek-v4.1-flash#high\nmax_concurrent: 4\n---\n\nShip fast.\n").expect("agent file");
    let (status, _h, listed) = get_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents"),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "list agents: {listed}");
    let agent_id = listed["agents"][0]["id"]
        .as_str()
        .expect("agent id")
        .to_owned();
    let (status, _h, body) = request_json(
        app.clone(),
        "PUT",
        &format!("/api/projects/{project_id}/settings"),
        Some(&cookie),
        None,
        Some(&json!({"ticket_start": {"default_agent": "fast-coder"}})),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "setting the project default agent should succeed, got: {body}"
    );

    Setup {
        app,
        cookie,
        user_id,
        root,
        dir,
        project_id,
        agent_id,
        fake,
        board_url,
    }
}

async fn setup() -> Setup {
    setup_internal(None).await
}

async fn setup_spawned() -> Setup {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("board listener should bind");
    setup_internal(Some(listener)).await
}

async fn get_board_ok(app: Router, cookie: &str, project_id: &str) -> Value {
    let (status, _h, body) = get_json(
        app,
        &format!("/api/projects/{project_id}/board"),
        Some(cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "get board: {body}");
    body
}

fn list_id_by_kind(board: &Value, kind: &str) -> String {
    board["lists"]
        .as_array()
        .expect("lists array")
        .iter()
        .find(|list| list["kind"].as_str() == Some(kind))
        .unwrap_or_else(|| panic!("board should have a {kind} list: {board}"))["id"]
        .as_str()
        .expect("list id")
        .to_owned()
}

async fn create_card_ok(s: &Setup, title: &str) -> Value {
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/cards",
        &json!({ "project_id": s.project_id, "title": title, "description": "with images" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create card: {body}");
    body
}

fn id_of(value: &Value, what: &str) -> String {
    value["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{what} should have a string id, got: {value}"))
        .to_owned()
}

async fn fetch_card_ok(s: &Setup, card_id: &str) -> Value {
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "get card: {body}");
    body
}

async fn move_to_ready(s: &Setup, card_id: &str) {
    let board = get_board_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    let ready_id = list_id_by_kind(&board, "ready");
    let (status, _h, body) = patch_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "list_id": ready_id }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "move to ready: {body}");
}

async fn tick_ok(s: &Setup) -> Value {
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/coordinator/tick",
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "tick: {body}");
    body
}

/// Create a Ready card, dispatch it, return (card_id, board token).
async fn dispatch_one(s: &Setup, title: &str) -> (String, String) {
    let card = create_card_ok(s, title).await;
    let card_id = id_of(&card, "card");
    move_to_ready(s, &card_id).await;
    let body = tick_ok(s).await;
    assert_eq!(
        body["dispatched"],
        json!(1),
        "tick should dispatch 1: {body}"
    );
    let token = token_for_card(&s.fake, &card_id);
    (card_id, token)
}

async fn drive_to_review(s: &Setup, card_id: &str) {
    tick_ok(s).await; // accept (session active)
    {
        let mut st = s.fake.lock().expect("fake lock");
        st.active.clear();
    }
    tick_ok(s).await; // session gone -> review
    let card = fetch_card_ok(s, card_id).await;
    assert_eq!(
        card["list_kind"],
        json!("review"),
        "card should be in review: {card}"
    );
}

async fn upload_ok_cookie(
    s: &Setup,
    card_id: &str,
    filename: &str,
    content_type: &str,
    b64: &str,
) -> Value {
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/attachments"),
        &json!({ "filename": filename, "content_type": content_type, "data_base64": b64 }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "upload should succeed, got status {status} body: {body}"
    );
    body
}

async fn list_attachments_ok(s: &Setup, card_id: &str) -> Vec<Value> {
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/attachments"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "list attachments: {body}");
    body.as_array()
        .unwrap_or_else(|| panic!("attachments should be an array, got: {body}"))
        .clone()
}

// ---------------------------------------------------------------------------
// 1. Upload / list / download / delete + validation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn upload_list_download_delete_and_validation() {
    let s = setup().await;
    let card = create_card_ok(&s, "Image card").await;
    let card_id = id_of(&card, "card");
    assert_eq!(
        card["attachment_count"],
        json!(0),
        "new card has no attachments: {card}"
    );
    assert_eq!(
        card["attachments"],
        json!([]),
        "new card attachments empty: {card}"
    );

    // Unauthenticated -> 401.
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/attachments"),
        &json!({ "filename": "x.png", "content_type": "image/png", "data_base64": PNG_B64 }),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unauth upload should be 401: {body}"
    );

    // Unknown card -> 404.
    let unknown = Uuid::new_v4().to_string();
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{unknown}/attachments"),
        &json!({ "filename": "x.png", "content_type": "image/png", "data_base64": PNG_B64 }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "unknown card upload should be 404: {body}"
    );

    // Validation failures -> 400.
    let bad_cases: Vec<Value> = vec![
        json!({ "filename": "x.png", "content_type": "image/png", "data_base64": "" }),
        json!({ "filename": "x.png", "content_type": "image/png", "data_base64": "not!base64!" }),
        json!({ "filename": "x.txt", "content_type": "text/plain", "data_base64": GIF_B64 }),
        json!({ "filename": "x.png", "content_type": "image/png", "data_base64": GIF_B64 }),
        json!({ "filename": "x.svg", "content_type": "image/svg+xml", "data_base64": GIF_B64 }),
        json!({ "content_type": "image/png", "data_base64": PNG_B64 }),
        json!({ "filename": "   ", "content_type": "image/png", "data_base64": PNG_B64 }),
    ];
    for payload in &bad_cases {
        let (status, _h, body) = post_json(
            s.app.clone(),
            &format!("/api/cards/{card_id}/attachments"),
            payload,
            Some(&s.cookie),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "payload {payload} should be 400, got {status}: {body}"
        );
    }

    // Oversized raw upload -> 413.
    let big = vec![0u8; 10 * 1024 * 1024 + 1];
    let (status, _h, bytes) = request_bytes(
        s.app.clone(),
        "POST",
        &format!("/api/cards/{card_id}/attachments?filename=big.png"),
        Some(&s.cookie),
        None,
        Some("image/png"),
        big,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::PAYLOAD_TOO_LARGE,
        "oversized upload should be 413, got body: {}",
        String::from_utf8_lossy(&bytes)
    );

    // Valid JSON base64 upload (path-y filename is reduced to its basename).
    let att = upload_ok_cookie(&s, &card_id, "../evil/screenshot.png", "image/png", PNG_B64).await;
    let att_id = id_of(&att, "attachment");
    assert_eq!(
        att["filename"],
        json!("screenshot.png"),
        "filename should be basename: {att}"
    );
    assert_eq!(att["card_id"], json!(card_id), "attachment: {att}");
    assert_eq!(att["content_type"], json!("image/png"), "attachment: {att}");
    assert_eq!(
        att["size_bytes"],
        json!(PNG_BYTES.len()),
        "attachment: {att}"
    );
    assert_eq!(att["uploaded_by"], json!(s.user_id), "attachment: {att}");
    assert_eq!(att["uploader_name"], json!(NAME), "attachment: {att}");
    assert_eq!(
        att["sent_to_agent"],
        json!(false),
        "user upload starts unsent: {att}"
    );
    assert_eq!(
        att["url"],
        json!(format!("/api/cards/{card_id}/attachments/{att_id}")),
        "attachment: {att}"
    );
    assert!(
        att["created_at"].as_str().is_some_and(|t| !t.is_empty()),
        "attachment: {att}"
    );
    assert!(
        att.get("data").is_none(),
        "metadata must not embed bytes: {att}"
    );
    assert!(
        att.get("data_base64").is_none(),
        "metadata must not embed bytes: {att}"
    );

    // Raw-body upload also works.
    let (status, _h, bytes) = request_bytes(
        s.app.clone(),
        "POST",
        &format!("/api/cards/{card_id}/attachments?filename=raw.gif"),
        Some(&s.cookie),
        None,
        Some("image/gif"),
        b"GIF89afake-gif-payload".to_vec(),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "raw upload: {}",
        String::from_utf8_lossy(&bytes)
    );
    let raw_att: Value = serde_json::from_slice(&bytes).expect("raw upload JSON");

    // List: oldest first, both present.
    let listed = list_attachments_ok(&s, &card_id).await;
    assert_eq!(listed.len(), 2, "listed: {listed:?}");
    assert_eq!(listed[0]["id"], json!(att_id));
    assert_eq!(listed[1]["id"], raw_att["id"]);

    // Card JSON carries attachments + count; board cards too.
    let fetched = fetch_card_ok(&s, &card_id).await;
    assert_eq!(fetched["attachment_count"], json!(2), "fetched: {fetched}");
    assert_eq!(
        fetched["attachments"]
            .as_array()
            .expect("attachments array")
            .len(),
        2,
        "fetched: {fetched}"
    );
    let board = get_board_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    let board_card = board["lists"]
        .as_array()
        .expect("lists")
        .iter()
        .flat_map(|list| list["cards"].as_array().cloned().unwrap_or_default())
        .find(|c| c["id"] == json!(card_id))
        .expect("card on board");
    assert_eq!(
        board_card["attachment_count"],
        json!(2),
        "board card: {board_card}"
    );

    // Download: bytes + safe headers.
    let (status, headers, bytes) = request_bytes(
        s.app.clone(),
        "GET",
        &format!("/api/cards/{card_id}/attachments/{att_id}"),
        Some(&s.cookie),
        None,
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "download should succeed");
    assert_eq!(bytes, PNG_BYTES, "downloaded bytes should round-trip");
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert_eq!(ct, "image/png", "download content-type");
    let disp = headers
        .get(header::CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        disp.contains("screenshot.png"),
        "disposition should carry filename, got: {disp}"
    );
    let nosniff = headers
        .get("x-content-type-options")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert_eq!(nosniff, "nosniff");
    let csp = headers
        .get(header::CONTENT_SECURITY_POLICY)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        csp.contains("sandbox"),
        "CSP should sandbox downloads, got: {csp}"
    );

    // Unknown attachment download -> 404.
    let (status, _h, _b) = request_bytes(
        s.app.clone(),
        "GET",
        &format!("/api/cards/{card_id}/attachments/{}", Uuid::new_v4()),
        Some(&s.cookie),
        None,
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "unknown attachment should be 404"
    );

    // Delete: cookie user -> 200; then download -> 404 and count drops.
    let (status, _h, body) = delete_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/attachments/{att_id}"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "delete should succeed: {body}");
    let (status, _h, _b) = request_bytes(
        s.app.clone(),
        "GET",
        &format!("/api/cards/{card_id}/attachments/{att_id}"),
        Some(&s.cookie),
        None,
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "deleted attachment should be 404"
    );
    let fetched = fetch_card_ok(&s, &card_id).await;
    assert_eq!(
        fetched["attachment_count"],
        json!(1),
        "after delete: {fetched}"
    );

    // Deleting again -> 404.
    let (status, _h, _body) = delete_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/attachments/{att_id}"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "re-delete should be 404");
}

// ---------------------------------------------------------------------------
// 2. Agent token: upload/list/download own project; no delete; no cross-project
// ---------------------------------------------------------------------------

#[tokio::test]
async fn agent_token_uploads_but_cannot_delete_or_cross_projects() {
    let s = setup().await;
    let (card_id, token) = dispatch_one(&s, "Agent image card").await;

    // The dispatch prompt advertises the upload/download CLI.
    let prompt = last_prompt_text(&s.fake);
    for needle in ["board upload", "board download", "board attachments"] {
        assert!(
            prompt.contains(needle),
            "dispatch prompt should mention {needle:?}:\n{prompt}"
        );
    }

    // Token upload -> 201, attributed to the agent, born sent (the agent
    // already has the bytes; it must not be re-delivered to itself).
    let (status, body) = post_token(
        s.app.clone(),
        &format!("/api/cards/{card_id}/attachments"),
        &token,
        &json!({ "filename": "agent-shot.png", "content_type": "image/png", "data_base64": PNG_B64 }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "token upload: {body}");
    let att_id = id_of(&body, "attachment");
    assert!(
        body["uploaded_by"].is_null(),
        "agent upload has no user id: {body}"
    );
    assert_eq!(
        body["uploader_name"],
        json!("fast-coder"),
        "agent upload: {body}"
    );
    assert_eq!(
        body["sent_to_agent"],
        json!(true),
        "agent upload born sent: {body}"
    );

    // Token can list and download its own project's attachments.
    let (status, body) = get_token_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/attachments"),
        &token,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "token list: {body}");
    assert_eq!(
        body.as_array().expect("array").len(),
        1,
        "token list: {body}"
    );
    let (status, _h, bytes) = request_bytes(
        s.app.clone(),
        "GET",
        &format!("/api/cards/{card_id}/attachments/{att_id}"),
        None,
        Some(&token),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "token download should succeed");
    assert_eq!(bytes, PNG_BYTES);

    // Token cannot delete attachments.
    let (status, _h, body) = request_json(
        s.app.clone(),
        "DELETE",
        &format!("/api/cards/{card_id}/attachments/{att_id}"),
        None,
        Some(&token),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "token delete should be 403: {body}"
    );

    // Second project + card + cookie upload there.
    let dir_b = project_dir(&s.root, "beta");
    let (status, _h, project_b) = post_json(
        s.app.clone(),
        "/api/projects",
        &json!({ "name": "Beta", "directory": dir_b.display().to_string() }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create beta: {project_b}");
    let project_b_id = project_b["id"].as_str().expect("beta id").to_owned();
    let (status, _h, card_b) = post_json(
        s.app.clone(),
        "/api/cards",
        &json!({ "project_id": project_b_id, "title": "Beta card" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create beta card: {card_b}");
    let card_b_id = id_of(&card_b, "card b");
    let (status, _h, att_b) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_b_id}/attachments"),
        &json!({ "filename": "beta.png", "content_type": "image/png", "data_base64": PNG_B64 }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "beta upload: {att_b}");
    let att_b_id = id_of(&att_b, "attachment b");

    // Cross-project token use -> 403 everywhere.
    let (status, body) = post_token(
        s.app.clone(),
        &format!("/api/cards/{card_b_id}/attachments"),
        &token,
        &json!({ "filename": "hijack.png", "content_type": "image/png", "data_base64": PNG_B64 }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "cross-project upload should be 403: {body}"
    );
    let (status, body) = get_token_json(
        s.app.clone(),
        &format!("/api/cards/{card_b_id}/attachments"),
        &token,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "cross-project list should be 403: {body}"
    );
    let (status, body) = get_token_json(
        s.app.clone(),
        &format!("/api/cards/{card_b_id}/attachments/{att_b_id}"),
        &token,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "cross-project download should be 403: {body}"
    );
}

// ---------------------------------------------------------------------------
// 3. User images reach the agent: dispatch + request-changes mark them sent
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dispatch_and_request_changes_include_user_images() {
    let s = setup().await;

    // Backlog card with a user-attached screenshot, then Ready + dispatch.
    let card = create_card_ok(&s, "Screenshot task").await;
    let card_id = id_of(&card, "card");
    let att = upload_ok_cookie(&s, &card_id, "screenshot.png", "image/png", PNG_B64).await;
    let att_id = id_of(&att, "attachment");
    assert_eq!(att["sent_to_agent"], json!(false), "starts unsent: {att}");

    move_to_ready(&s, &card_id).await;
    let body = tick_ok(&s).await;
    assert_eq!(body["dispatched"], json!(1), "dispatch: {body}");

    let prompt = last_prompt_text(&s.fake);
    assert!(
        prompt.contains("screenshot.png"),
        "dispatch prompt should name the image:\n{prompt}"
    );
    assert!(
        prompt.contains(&att_id),
        "dispatch prompt should carry the attachment id:\n{prompt}"
    );
    assert!(
        prompt.contains("board download"),
        "dispatch prompt should tell the agent how to download:\n{prompt}"
    );

    let listed = list_attachments_ok(&s, &card_id).await;
    assert_eq!(
        listed[0]["sent_to_agent"],
        json!(true),
        "marked sent after dispatch: {listed:?}"
    );

    // Drive to review, attach a new image, request changes -> new image is
    // included (and marked sent), feedback still present.
    drive_to_review(&s, &card_id).await;
    let att2 = upload_ok_cookie(&s, &card_id, "after.png", "image/webp", WEBP_B64).await;
    assert_eq!(
        att2["sent_to_agent"],
        json!(false),
        "new upload unsent: {att2}"
    );

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/request-changes"),
        &json!({ "feedback": "fix the layout in after.png" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "request-changes: {body}");

    let prompt = last_prompt_text(&s.fake);
    assert!(
        prompt.contains("fix the layout"),
        "prompt should carry feedback:\n{prompt}"
    );
    assert!(
        prompt.contains("after.png"),
        "prompt should name the new image:\n{prompt}"
    );
    assert!(
        prompt.contains("board download"),
        "prompt should carry download instructions:\n{prompt}"
    );

    let listed = list_attachments_ok(&s, &card_id).await;
    for item in &listed {
        assert_eq!(
            item["sent_to_agent"],
            json!(true),
            "all sent after follow-up: {listed:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// 4. Manual session prompt is verbatim; pending images ride the next
//    non-manual follow-up (request-changes)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn session_prompt_sends_verbatim_and_defers_pending_user_image() {
    let s = setup().await;
    let (card_id, _token) = dispatch_one(&s, "Chatty card").await;

    let att = upload_ok_cookie(&s, &card_id, "chat-shot.gif", "image/gif", GIF_B64).await;
    let att_id = id_of(&att, "attachment");

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/session-prompt"),
        &json!({ "text": "look at this screenshot" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "session prompt: {body}");

    // Manual chat contains only what the user typed: no attachment
    // mention, no board download instructions, no board context.
    let prompt = last_prompt_text(&s.fake);
    assert_eq!(
        prompt, "look at this screenshot",
        "manual prompt must be verbatim:\n{prompt}"
    );

    // The pending card attachment is deferred, not lost: still unsent.
    let listed = list_attachments_ok(&s, &card_id).await;
    assert_eq!(
        listed[0]["sent_to_agent"],
        json!(false),
        "still unsent after manual prompt: {listed:?}"
    );

    // The next non-manual follow-up (request-changes) carries it and
    // marks it sent, exactly as before.
    drive_to_review(&s, &card_id).await;
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/request-changes"),
        &json!({ "feedback": "please use the screenshot" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "request-changes: {body}");

    let prompt = last_prompt_text(&s.fake);
    assert!(
        prompt.contains("chat-shot.gif"),
        "request-changes should name the image:\n{prompt}"
    );
    assert!(
        prompt.contains(&att_id),
        "request-changes should carry the attachment id:\n{prompt}"
    );
    assert!(
        prompt.contains("board download"),
        "request-changes should carry download instructions:\n{prompt}"
    );

    let listed = list_attachments_ok(&s, &card_id).await;
    assert_eq!(
        listed[0]["sent_to_agent"],
        json!(true),
        "marked sent after request-changes: {listed:?}"
    );
}

// ---------------------------------------------------------------------------
// 5. board CLI against a spawned server
// ---------------------------------------------------------------------------

fn board_script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tools")
        .join("board")
}

async fn run_cli(args: &[&str], token: &str, board_url: &str) -> (i32, String, String) {
    let output = tokio::process::Command::new("python3")
        .arg(board_script())
        .args(args)
        .env("BOARD_TOKEN", token)
        .env("BOARD_URL", board_url)
        .env_remove("BOARD_PROJECT_ID")
        .output()
        .await
        .expect("board CLI should run");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[tokio::test]
async fn cli_upload_attachments_download() {
    let s = setup_spawned().await;
    let board_url = s.board_url.clone();
    assert!(!board_url.is_empty(), "spawned board url should be set");
    let (card_id, token) = dispatch_one(&s, "CLI image card").await;

    // Upload a real file from disk.
    let img_path = std::env::temp_dir().join(format!("board-cli-shot-{}.png", Uuid::new_v4()));
    std::fs::write(&img_path, PNG_BYTES).expect("write png fixture");
    let img_arg = img_path.display().to_string();
    let (code, stdout, stderr) = run_cli(&["upload", &card_id, &img_arg], &token, &board_url).await;
    assert_eq!(code, 0, "board upload should succeed, stderr: {stderr}");
    let att: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("upload stdout should be JSON ({e}): {stdout}"));
    let expected_name = img_path
        .file_name()
        .expect("fixture file name")
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        att["filename"],
        json!(expected_name),
        "filename defaults to the file basename: {att}"
    );
    let att_id = att["id"].as_str().expect("attachment id").to_owned();

    let (code, stdout, stderr) = run_cli(&["attachments", &card_id], &token, &board_url).await;
    assert_eq!(
        code, 0,
        "board attachments should succeed, stderr: {stderr}"
    );
    let listed: Value = serde_json::from_str(&stdout).expect("attachments stdout should be JSON");
    assert_eq!(
        listed.as_array().expect("array").len(),
        1,
        "listed: {listed}"
    );

    // Download round-trips the exact bytes.
    let out_path = std::env::temp_dir().join(format!("board-cli-dl-{}.png", Uuid::new_v4()));
    let out_arg = out_path.display().to_string();
    let (code, _stdout, stderr) = run_cli(
        &["download", &card_id, &att_id, &out_arg],
        &token,
        &board_url,
    )
    .await;
    assert_eq!(code, 0, "board download should succeed, stderr: {stderr}");
    let downloaded = std::fs::read(&out_path).expect("downloaded file should exist");
    assert_eq!(
        downloaded, PNG_BYTES,
        "downloaded bytes should match the upload"
    );

    // Missing file -> clean exit 1, no traceback.
    let missing = std::env::temp_dir().join(format!("board-cli-missing-{}.png", Uuid::new_v4()));
    let missing_arg = missing.display().to_string();
    let (code, _stdout, stderr) =
        run_cli(&["upload", &card_id, &missing_arg], &token, &board_url).await;
    assert_eq!(
        code, 1,
        "upload of a missing file should exit 1, stderr: {stderr}"
    );
    assert!(
        !stderr.contains("Traceback"),
        "CLI should not dump a traceback: {stderr}"
    );

    let _ = std::fs::remove_file(&img_path);
    let _ = std::fs::remove_file(&out_path);
}

// ---------------------------------------------------------------------------
// 6. Frontend hooks
// ---------------------------------------------------------------------------

#[tokio::test]
async fn frontend_attachment_hooks() {
    let s = setup().await;
    let (status, _h, js) = get_text(s.app.clone(), "/app.js").await;
    assert_eq!(status, StatusCode::OK, "GET /app.js should be 200");
    for needle in ["/attachments", "drawer-attachment-file", "loadAttachments"] {
        assert!(js.contains(needle), "app.js should contain {needle:?}");
    }
    let (status, _h, html) = get_text(s.app.clone(), "/").await;
    assert_eq!(status, StatusCode::OK, "GET / should be 200");
    for needle in [
        "drawer-attachment-file",
        "drawer-attachments-list",
        "Attachments",
    ] {
        assert!(
            html.contains(needle),
            "index.html should contain {needle:?}"
        );
    }
}
