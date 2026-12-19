//! Tests for the agent `board` CLI and its Bearer API tokens.
//!
//! Contract under test:
//! - Dispatch (and follow-up) prompts carry a fenced ```board-context
//!   JSON block (token, url, card/project ids) plus the `BOARD_TOKEN=...` /
//!   `BOARD_URL=...` CLI prefix and `board` CLI instructions; tokens are minted
//!   per session, hashed at rest in `api_tokens`, scoped to the card's
//!   project, and revoked when the card reaches Done/Blocked (or when a
//!   follow-up rotates them).
//! - Bearer auth works on the card/board/comment endpoints the CLI uses;
//!   cross-project use is 403, expired/revoked/unknown tokens are 401,
//!   and tokens get no delete / privileged surfaces.
//! - `tools/board` (Python stdlib only) works against a spawned server
//!   with only BOARD_TOKEN/BOARD_URL set: list/get/create/update/move/
//!   assign/comment, and `wait` exit codes 0=review, 2=done, 3=blocked,
//!   124=timeout, 1=error.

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

// ---------------------------------------------------------------------------
// Temp dirs / DB
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-board-cli-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root =
        std::env::temp_dir().join(format!("opencode-board-board-cli-root-{}", Uuid::new_v4()));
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
        let id = format!("ses_cli_{}", st.session_counter);
        st.active.insert(id.clone());
        id
    };
    Ok(Json(json!({ "id": id })))
}

async fn fake_ok(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    {
        let mut st = state.lock().expect("fake state lock");
        // Interrupt-style calls carry no text; drop the session.
        if id.starts_with("ses_") && raw.trim() == "{}" {
            st.active.remove(&id);
        }
    }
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
    AxumPath(_id): AxumPath<String>,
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

/// Upstream OpenCode agent list: one global agent the board can import
/// (`POST /api/projects/{id}/agents/from-opencode`).
async fn fake_agent_list(
    State(_state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!([{
        "id": "upstream-helper",
        "name": "Upstream Helper",
        "description": "A global OpenCode agent",
        "mode": "subagent",
        "model": { "providerID": "opencode-go", "id": "deepseek-v4.1-flash" }
    }])))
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
        .route("/api/session/{id}/interrupt", post(fake_ok))
        .route("/api/session/{id}/message", get(fake_messages))
        .route("/api/agent", get(fake_agent_list))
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

/// Parse the fenced ```board-context JSON block from a prompt.
fn extract_board_context(prompt: &str) -> Value {
    let fence = "```board-context";
    let start = prompt
        .find(fence)
        .unwrap_or_else(|| panic!("prompt should contain a board-context block, got:\n{prompt}"));
    let rest = &prompt[start + fence.len()..];
    let rest = rest.strip_prefix('\n').unwrap_or(rest);
    let end = rest
        .find("```")
        .unwrap_or_else(|| panic!("board-context block should be fenced closed, got:\n{prompt}"));
    serde_json::from_str(rest[..end].trim()).unwrap_or_else(|err| {
        panic!("board-context block should be valid JSON ({err}), got:\n{prompt}")
    })
}

fn extract_url(prompt: &str) -> String {
    let marker = "BOARD_URL=";
    let start = prompt
        .find(marker)
        .unwrap_or_else(|| panic!("prompt should contain BOARD_URL=, got: {prompt}"));
    let rest = &prompt[start + marker.len()..];
    rest.split_whitespace()
        .next()
        .expect("url first word")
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
async fn get_token(app: Router, uri: &str, token: &str) -> (StatusCode, Value) {
    let (status, _h, body) = request_json(app, "GET", uri, None, Some(token), None).await;
    (status, body)
}
async fn patch_token(app: Router, uri: &str, token: &str, payload: &Value) -> (StatusCode, Value) {
    let (status, _h, body) =
        request_json(app, "PATCH", uri, None, Some(token), Some(payload)).await;
    (status, body)
}
async fn post_token(app: Router, uri: &str, token: &str, payload: &Value) -> (StatusCode, Value) {
    let (status, _h, body) = request_json(app, "POST", uri, None, Some(token), Some(payload)).await;
    (status, body)
}

struct Setup {
    app: Router,
    cookie: String,
    root: PathBuf,
    dir: PathBuf,
    project_id: String,
    agent_id: String,
    fake: Arc<Mutex<FakeState>>,
    db_url: String,
    board_url: String,
}

async fn setup_internal(listener: Option<tokio::net::TcpListener>) -> Setup {
    let root = temp_project_root();
    let dir = project_dir(&root, "alpha");
    let (fake_url, fake) = spawn_fake_opencode().await;
    let db_url = temp_database_url();

    let board_url = match &listener {
        Some(listener) => {
            let url = format!(
                "http://127.0.0.1:{}",
                listener.local_addr().expect("listener addr").port()
            );
            // Advertised to agents in dispatch prompts (build_app reads it).
            std::env::set_var("BOARD_URL", &url);
            url
        }
        None => String::new(),
    };

    let mut config = Config::for_test(&db_url);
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
        root,
        dir,
        project_id,
        agent_id,
        fake,
        db_url,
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

fn sha256_hex(text: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Insert a Bearer API token directly into `api_tokens` (the coordinator
/// session's token is project-scoped with `card_id NULL` + a session id;
/// card-scoped tokens are obtained through dispatch elsewhere in this file).
async fn insert_api_token(s: &Setup, token: &str, card_id: Option<&str>, session_id: Option<&str>) {
    let pool = sqlx::SqlitePool::connect(&s.db_url)
        .await
        .expect("test pool should connect to the board db");
    let now = chrono::Utc::now();
    sqlx::query(
        "INSERT INTO api_tokens \
         (id, token_hash, project_id, card_id, session_id, agent_slug, created_at, expires_at, revoked_at) \
         VALUES (?, ?, ?, ?, ?, NULL, ?, ?, NULL)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(sha256_hex(token))
    .bind(&s.project_id)
    .bind(card_id)
    .bind(session_id)
    .bind(now.to_rfc3339())
    .bind((now + chrono::Duration::hours(1)).to_rfc3339())
    .execute(&pool)
    .await
    .expect("inserting an api token should succeed");
    pool.close().await;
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

async fn create_card_ok(app: Router, cookie: &str, project_id: &str, title: &str) -> Value {
    let (status, _h, body) = post_json(
        app,
        "/api/cards",
        &json!({ "project_id": project_id, "title": title }),
        Some(cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create card: {body}");
    body
}

async fn fetch_card_ok(app: Router, cookie: &str, card_id: &str) -> Value {
    let (status, _h, body) = get_json(app, &format!("/api/cards/{card_id}"), Some(cookie)).await;
    assert_eq!(status, StatusCode::OK, "get card: {body}");
    body
}

async fn create_ready_card(s: &Setup, title: &str) -> String {
    let card = create_card_ok(s.app.clone(), &s.cookie, &s.project_id, title).await;
    let card_id = card["id"].as_str().expect("card id").to_owned();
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
    card_id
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

/// Dispatch one Ready card and return (card_id, token-from-prompt).
async fn dispatch_one(s: &Setup, title: &str) -> (String, String) {
    let card_id = create_ready_card(s, title).await;
    let body = tick_ok(s).await;
    assert_eq!(
        body["dispatched"],
        json!(1),
        "tick should dispatch 1: {body}"
    );
    let token = token_for_card(&s.fake, &card_id);
    (card_id, token)
}

/// Drive a dispatched card to Review via coordinator ticks.
async fn drive_to_review(s: &Setup, card_id: &str) {
    let board = get_board_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    let _ = board;
    tick_ok(s).await; // accept into in_progress (session still active)
    {
        let mut st = s.fake.lock().expect("fake lock");
        st.active.clear();
    }
    tick_ok(s).await; // session gone -> Review
    let card = fetch_card_ok(s.app.clone(), &s.cookie, card_id).await;
    assert_eq!(
        card["list_kind"],
        json!("review"),
        "card should be in review: {card}"
    );
}

async fn move_card_to_kind_cookie(s: &Setup, project_id: &str, card_id: &str, kind: &str) {
    let board = get_board_ok(s.app.clone(), &s.cookie, project_id).await;
    let list_id = list_id_by_kind(&board, kind);
    let (status, _h, body) = patch_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "list_id": list_id }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "cookie move to {kind}: {body}");
}

// ---------------------------------------------------------------------------
// API token tests (in-process router)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dispatch_prompt_carries_token_and_instructions_and_token_works() {
    let s = setup().await;
    let (card_id, token) = dispatch_one(&s, "Token work").await;

    let prompt = last_prompt_text(&s.fake);
    for needle in [
        "BOARD_TOKEN=",
        "BOARD_URL=",
        "~/.local/bin/board",
        "board list",
        "board get",
        "board create",
        "board update",
        "board assign",
        "board comment",
        "board move",
        "board wait",
        &card_id,
    ] {
        assert!(
            prompt.contains(needle),
            "dispatch prompt should contain {needle:?}, got:\n{prompt}"
        );
    }
    assert!(!token.is_empty());
    assert_eq!(extract_token(&prompt), token);

    // The fenced JSON board-context block carries the same credentials
    // (plus card/project ids) for the plugin, alongside the CLI prefix.
    let context = extract_board_context(&prompt);
    assert_eq!(
        context["token"],
        json!(token),
        "board-context token: {context}"
    );
    assert_eq!(
        context["url"],
        json!(extract_url(&prompt)),
        "board-context url: {context}"
    );
    assert_eq!(
        context["card_id"],
        json!(card_id),
        "board-context card_id: {context}"
    );
    assert_eq!(
        context["project_id"],
        json!(s.project_id),
        "board-context project_id: {context}"
    );

    // Token works on its own project's card/board endpoints.
    let (status, body) = get_token(s.app.clone(), &format!("/api/cards/{card_id}"), &token).await;
    assert_eq!(status, StatusCode::OK, "token get own card: {body}");
    assert_eq!(body["id"], json!(card_id));
    assert_eq!(body["list_kind"], json!("ready"));

    let (status, body) = get_token(
        s.app.clone(),
        &format!("/api/projects/{}/board", s.project_id),
        &token,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "token get own board: {body}");

    // Projects list is filtered to the token's project (CLI discovery).
    let (status, body) = get_token(s.app.clone(), "/api/projects", &token).await;
    assert_eq!(status, StatusCode::OK, "token list projects: {body}");
    let projects = body.as_array().expect("projects array");
    assert_eq!(
        projects.len(),
        1,
        "token should see exactly its project: {body}"
    );
    assert_eq!(projects[0]["id"], json!(s.project_id));

    // Comment as the agent: attributed to the agent slug, no user id.
    let (status, body) = post_token(
        s.app.clone(),
        &format!("/api/cards/{card_id}/comments"),
        &token,
        &json!({ "body": "agent outcome note" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "token comment: {body}");
    assert_eq!(body["body"], json!("agent outcome note"));
    assert_eq!(body["author_name"], json!("fast-coder"));
    assert!(
        body["author_id"].is_null(),
        "token comment author_id should be null: {body}"
    );

    // Move to review by kind via the token; token stays usable in review.
    let (status, body) = patch_token(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &token,
        &json!({ "list_kind": "review" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "token move by kind: {body}");
    assert_eq!(body["list_kind"], json!("review"));
    let (status, _body) = get_token(s.app.clone(), &format!("/api/cards/{card_id}"), &token).await;
    assert_eq!(status, StatusCode::OK, "token should still work in review");
}

#[tokio::test]
async fn cross_project_token_use_is_403() {
    let s = setup().await;
    let (card_a, token_a) = dispatch_one(&s, "Alpha card").await;

    // Second project + card (cookie-managed).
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
    let card_b = create_card_ok(s.app.clone(), &s.cookie, &project_b_id, "Beta card").await;
    let card_b_id = card_b["id"].as_str().expect("beta card id").to_owned();

    let cases: Vec<(StatusCode, Value)> = vec![
        get_token(
            s.app.clone(),
            &format!("/api/projects/{project_b_id}/board"),
            &token_a,
        )
        .await,
        get_token(s.app.clone(), &format!("/api/cards/{card_b_id}"), &token_a).await,
        patch_token(
            s.app.clone(),
            &format!("/api/cards/{card_b_id}"),
            &token_a,
            &json!({ "title": "hijack" }),
        )
        .await,
        post_token(
            s.app.clone(),
            &format!("/api/cards/{card_b_id}/comments"),
            &token_a,
            &json!({ "body": "hijack" }),
        )
        .await,
        get_token(
            s.app.clone(),
            &format!("/api/cards/{card_b_id}/comments"),
            &token_a,
        )
        .await,
        post_token(
            s.app.clone(),
            "/api/cards",
            &token_a,
            &json!({ "project_id": project_b_id, "title": "hijack" }),
        )
        .await,
        get_token(
            s.app.clone(),
            &format!("/api/projects/{project_b_id}/agents"),
            &token_a,
        )
        .await,
    ];
    for (status, body) in cases {
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "cross-project token use should be 403, got body: {body}"
        );
    }

    // Beta card untouched.
    let fetched_b = fetch_card_ok(s.app.clone(), &s.cookie, &card_b_id).await;
    assert_eq!(fetched_b["title"], json!("Beta card"));

    // Omitting project_id creates in the token's own project.
    let (status, body) = post_token(
        s.app.clone(),
        "/api/cards",
        &token_a,
        &json!({ "title": "Token child" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "token create without project: {body}"
    );
    assert_eq!(body["project_id"], json!(s.project_id));

    // Hat tip: token still fine on its own card.
    let (status, _body) = get_token(s.app.clone(), &format!("/api/cards/{card_a}"), &token_a).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn token_revoked_on_done_and_blocked_and_bad_tokens_401() {
    let s = setup().await;

    // Card A -> review -> approve (Done) revokes its token.
    let (card_a, token_a) = dispatch_one(&s, "Done card").await;
    let (_card_b, token_b) = {
        let id = create_ready_card(&s, "Blocked card").await;
        let body = tick_ok(&s).await;
        assert_eq!(body["dispatched"], json!(1), "second dispatch: {body}");
        (id.clone(), token_for_card(&s.fake, &id))
    };
    let card_b = _card_b.clone();

    // Unknown/garbage token and no auth -> 401 on board endpoints.
    let (status, _body) = get_token(
        s.app.clone(),
        &format!("/api/cards/{card_a}"),
        "deadbeef-not-a-token",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "garbage token should be 401"
    );
    let (status, _h, _body) = get_json(s.app.clone(), &format!("/api/cards/{card_a}"), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "no auth should be 401");

    move_card_to_kind_cookie(&s, &s.project_id, &card_a, "review").await;
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_a}/approve"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "approve: {body}");
    let (status, _body) = get_token(s.app.clone(), &format!("/api/cards/{card_a}"), &token_a).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "token revoked on Done should be 401"
    );

    // Card B: token itself moves it to blocked, then its token is dead.
    let (status, body) = patch_token(
        s.app.clone(),
        &format!("/api/cards/{card_b}"),
        &token_b,
        &json!({ "list_kind": "blocked" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "token move to blocked: {body}");
    assert_eq!(body["list_kind"], json!("blocked"));
    let (status, _body) = get_token(s.app.clone(), &format!("/api/cards/{card_b}"), &token_b).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "token revoked on Blocked should be 401"
    );
}

#[tokio::test]
async fn expired_token_is_401() {
    let s = setup().await;
    let (card_id, token) = dispatch_one(&s, "Expiry card").await;
    let (status, _body) = get_token(s.app.clone(), &format!("/api/cards/{card_id}"), &token).await;
    assert_eq!(status, StatusCode::OK, "fresh token should work");

    let pool = sqlx::SqlitePool::connect(&s.db_url)
        .await
        .expect("test pool should connect to the board db");
    sqlx::query("UPDATE api_tokens SET expires_at = '2000-01-01T00:00:00+00:00'")
        .execute(&pool)
        .await
        .expect("expiring tokens in db should succeed");
    pool.close().await;

    let (status, _body) = get_token(s.app.clone(), &format!("/api/cards/{card_id}"), &token).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "expired token should be 401"
    );
}

#[tokio::test]
async fn token_has_no_delete_or_privileged_surfaces() {
    let s = setup().await;
    let (card_id, token) = dispatch_one(&s, "Guarded card").await;

    let (status, _h, _body) = request_json(
        s.app.clone(),
        "DELETE",
        &format!("/api/cards/{card_id}"),
        None,
        Some(&token),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "token DELETE card should be 403"
    );

    let (status, body) = post_token(
        s.app.clone(),
        "/api/projects",
        &token,
        &json!({ "name": "Nope", "directory": s.dir.display().to_string() }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "token create project should be 403: {body}"
    );

    let (status, _h, body) = request_json(
        s.app.clone(),
        "PUT",
        &format!("/api/projects/{}/settings", s.project_id),
        None,
        Some(&token),
        Some(&json!({"ticket_start": {"pre_worktree_command": "echo hi"}})),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "token PUT project settings should be 403: {body}"
    );

    let (status, body) =
        post_token(s.app.clone(), "/api/coordinator/tick", &token, &json!({})).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "token coordinator tick should be 403: {body}"
    );

    let (status, _body) = get_token(
        s.app.clone(),
        &format!("/api/cards/{card_id}/messages"),
        &token,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "token session messages should be 403"
    );

    let (status, _body) = get_token(s.app.clone(), "/api/users", &token).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "token users list should be 403"
    );

    // Card still there for the cookie user.
    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert_eq!(card["id"], json!(card_id));
}

#[tokio::test]
async fn follow_up_reuses_valid_token() {
    let s = setup().await;
    let (card_id, old_token) = dispatch_one(&s, "Follow-up card").await;
    drive_to_review(&s, &card_id).await;

    let prompts_before = prompt_texts(&s.fake).len();
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/request-changes"),
        &json!({ "feedback": "please fix the edge case" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "request-changes: {body}");

    let prompts = prompt_texts(&s.fake);
    assert!(
        prompts.len() > prompts_before,
        "a follow-up prompt should have been sent"
    );
    let follow_prompt = prompts.last().expect("follow-up prompt").clone();
    assert!(
        follow_prompt.contains("please fix the edge case"),
        "follow-up prompt should carry feedback: {follow_prompt}"
    );
    assert!(
        !follow_prompt.contains("BOARD_TOKEN="),
        "follow-up prompt must not re-issue BOARD_TOKEN when a valid token exists: {follow_prompt}"
    );
    assert!(
        !follow_prompt.contains("```board-context"),
        "follow-up prompt must not include board-context block when a valid token exists: {follow_prompt}"
    );

    let (status, body) =
        get_token(s.app.clone(), &format!("/api/cards/{card_id}"), &old_token).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "existing valid token should still authorize the card: {body}"
    );
}

// ---------------------------------------------------------------------------
// CLI integration against a spawned server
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

async fn run_cli_direct(args: &[&str], token: &str, board_url: &str) -> (i32, String, String) {
    let output = tokio::process::Command::new(board_script())
        .args(args)
        .env("BOARD_TOKEN", token)
        .env("BOARD_URL", board_url)
        .env_remove("BOARD_PROJECT_ID")
        .output()
        .await
        .expect("board CLI (direct exec) should run");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn cli_json_stdout(stdout: &str) -> Value {
    serde_json::from_str(stdout)
        .unwrap_or_else(|err| panic!("CLI stdout should be JSON ({err}), got: {stdout}"))
}

#[tokio::test]
async fn cli_against_spawned_server() {
    let s = setup_spawned().await;
    let board_url = s.board_url.clone();
    assert!(!board_url.is_empty(), "spawned board url should be set");

    let (card_id, token) = dispatch_one(&s, "CLI main card").await;

    // The dispatch prompt advertises the spawned server's real URL.
    let prompt = last_prompt_text(&s.fake);
    assert_eq!(
        extract_url(&prompt),
        board_url,
        "prompt BOARD_URL should be the spawned server: {prompt}"
    );

    // get (via the installed-script shebang/direct exec once).
    let (code, stdout, stderr) = run_cli_direct(&["get", &card_id], &token, &board_url).await;
    assert_eq!(code, 0, "board get should succeed, stderr: {stderr}");
    let card = cli_json_stdout(&stdout);
    assert_eq!(card["id"], json!(card_id));
    assert_eq!(card["title"], json!("CLI main card"));

    // list, unfiltered + filtered by kind.
    let (code, stdout, stderr) = run_cli(&["list"], &token, &board_url).await;
    assert_eq!(code, 0, "board list: {stderr}");
    let cards = cli_json_stdout(&stdout);
    assert!(
        cards
            .as_array()
            .expect("list array")
            .iter()
            .any(|c| c["id"] == json!(card_id)),
        "list should contain the dispatched card: {stdout}"
    );
    let (code, stdout, stderr) =
        run_cli(&["list", "--list-kind", "backlog"], &token, &board_url).await;
    assert_eq!(code, 0, "board list --list-kind: {stderr}");
    let backlog = cli_json_stdout(&stdout);
    assert!(
        !backlog
            .as_array()
            .expect("list array")
            .iter()
            .any(|c| c["id"] == json!(card_id)),
        "backlog filter should exclude the ready card: {stdout}"
    );

    // create with kind/priority/labels/description.
    let (code, stdout, stderr) = run_cli(
        &[
            "create",
            "--title",
            "Subtask",
            "--list-kind",
            "backlog",
            "--priority",
            "high",
            "--labels",
            "cli",
            "agents",
            "--description",
            "child card",
        ],
        &token,
        &board_url,
    )
    .await;
    assert_eq!(code, 0, "board create: {stderr}");
    let created = cli_json_stdout(&stdout);
    let created_id = created["id"].as_str().expect("created id").to_owned();
    assert_eq!(created["title"], json!("Subtask"));
    assert_eq!(created["priority"], json!("high"));
    assert_eq!(created["labels"], json!(["cli", "agents"]));
    assert_eq!(created["description"], json!("child card"));
    assert_eq!(created["list_kind"], json!("backlog"));

    // update.
    let (code, stdout, stderr) = run_cli(
        &[
            "update",
            &created_id,
            "--title",
            "Subtask v2",
            "--priority",
            "low",
        ],
        &token,
        &board_url,
    )
    .await;
    assert_eq!(code, 0, "board update: {stderr}");
    let updated = cli_json_stdout(&stdout);
    assert_eq!(updated["title"], json!("Subtask v2"));
    assert_eq!(updated["priority"], json!("low"));

    // assign by slug.
    let (code, stdout, stderr) =
        run_cli(&["assign", &created_id, "fast-coder"], &token, &board_url).await;
    assert_eq!(code, 0, "board assign: {stderr}");
    let assigned = cli_json_stdout(&stdout);
    assert_eq!(
        assigned["pinned_agent_id"],
        json!(s.agent_id),
        "assign should pin fast-coder: {stdout}"
    );

    // comment.
    let (code, stdout, stderr) =
        run_cli(&["comment", &card_id, "working on it"], &token, &board_url).await;
    assert_eq!(code, 0, "board comment: {stderr}");
    let comment = cli_json_stdout(&stdout);
    assert_eq!(comment["body"], json!("working on it"));
    assert_eq!(comment["author_name"], json!("fast-coder"));

    // wait: timeout on the backlog subtask -> 124.
    let (code, _stdout, stderr) = run_cli(
        &["wait", &created_id, "--timeout", "0.3", "--interval", "0.1"],
        &token,
        &board_url,
    )
    .await;
    assert_eq!(code, 124, "wait timeout should exit 124, stderr: {stderr}");

    // wait: card moved to done by a human while waiting -> 2.
    let (code, stdout, stderr) = {
        let child = tokio::process::Command::new("python3")
            .arg(board_script())
            .args(["wait", &created_id, "--timeout", "10", "--interval", "0.1"])
            .env("BOARD_TOKEN", &token)
            .env("BOARD_URL", &board_url)
            .env_remove("BOARD_PROJECT_ID")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("wait child should spawn");
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        move_card_to_kind_cookie(&s, &s.project_id, &created_id, "done").await;
        let output = child
            .wait_with_output()
            .await
            .expect("wait child should finish");
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };
    assert_eq!(code, 2, "wait done should exit 2, stderr: {stderr}");
    assert_eq!(cli_json_stdout(&stdout)["list_kind"], json!("done"));

    // wait: blocked -> 3 (fresh backlog dependency card).
    let (code, stdout, stderr) = run_cli(
        &["create", "--title", "Dep blocked", "--list-kind", "backlog"],
        &token,
        &board_url,
    )
    .await;
    assert_eq!(code, 0, "create dep: {stderr}");
    let dep2_id = cli_json_stdout(&stdout)["id"]
        .as_str()
        .expect("dep2 id")
        .to_owned();
    let (code, stdout, stderr) = {
        let child = tokio::process::Command::new("python3")
            .arg(board_script())
            .args(["wait", &dep2_id, "--timeout", "10", "--interval", "0.1"])
            .env("BOARD_TOKEN", &token)
            .env("BOARD_URL", &board_url)
            .env_remove("BOARD_PROJECT_ID")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("wait child should spawn");
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        move_card_to_kind_cookie(&s, &s.project_id, &dep2_id, "blocked").await;
        let output = child
            .wait_with_output()
            .await
            .expect("wait child should finish");
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };
    assert_eq!(code, 3, "wait blocked should exit 3, stderr: {stderr}");
    assert_eq!(cli_json_stdout(&stdout)["list_kind"], json!("blocked"));

    // move own card to review, then wait -> 0.
    let (code, stdout, stderr) = run_cli(&["move", &card_id, "review"], &token, &board_url).await;
    assert_eq!(code, 0, "board move: {stderr}");
    assert_eq!(cli_json_stdout(&stdout)["list_kind"], json!("review"));
    let (code, stdout, stderr) =
        run_cli(&["wait", &card_id, "--timeout", "5"], &token, &board_url).await;
    assert_eq!(code, 0, "wait review should exit 0, stderr: {stderr}");
    assert_eq!(cli_json_stdout(&stdout)["list_kind"], json!("review"));

    // Cross-project CLI use is rejected (403) and delete does not exist.
    let dir_b = project_dir(&s.root, "beta-cli");
    let (status, _h, project_b) = post_json(
        s.app.clone(),
        "/api/projects",
        &json!({ "name": "Beta", "directory": dir_b.display().to_string() }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create beta: {project_b}");
    let project_b_id = project_b["id"].as_str().expect("beta id").to_owned();
    let card_b = create_card_ok(s.app.clone(), &s.cookie, &project_b_id, "Beta card").await;
    let card_b_id = card_b["id"].as_str().expect("beta card id").to_owned();

    let (code, _stdout, stderr) = run_cli(&["get", &card_b_id], &token, &board_url).await;
    assert_eq!(code, 1, "cross-project get should fail");
    assert!(
        stderr.contains("403"),
        "cross-project get stderr should mention 403: {stderr}"
    );

    let (code, _stdout, stderr) = run_cli(
        &["create", "--title", "Nope", "--project", &project_b_id],
        &token,
        &board_url,
    )
    .await;
    assert_eq!(code, 1, "cross-project create should fail");
    assert!(
        stderr.contains("403"),
        "cross-project create stderr should mention 403: {stderr}"
    );

    let (code, _stdout, _stderr) = run_cli(&["delete", &card_id], &token, &board_url).await;
    assert_ne!(code, 0, "board delete should not exist in v1");

    // Approving (Done) revokes the token: subsequent CLI use is 401.
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/approve"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "approve main card: {body}");
    let (code, _stdout, stderr) = run_cli(&["get", &card_id], &token, &board_url).await;
    assert_eq!(code, 1, "revoked token CLI use should fail");
    assert!(
        stderr.contains("401"),
        "revoked token stderr should mention 401: {stderr}"
    );

    let _ = &s.dir;

    // -----------------------------------------------------------------
    // Agent management: coordinator-session tokens only, never card tokens
    // -----------------------------------------------------------------
    let coordinator_token = "coordinator-cli-agent-token";
    insert_api_token(&s, coordinator_token, None, Some("ses_coordinator")).await;

    // list sees the project's existing agents and the upstream ones.
    let (code, stdout, stderr) = run_cli(&["agent", "list"], coordinator_token, &board_url).await;
    assert_eq!(code, 0, "board agent list: {stderr}");
    let listing = cli_json_stdout(&stdout);
    assert!(
        listing["agents"]
            .as_array()
            .expect("agents array")
            .iter()
            .any(|agent| agent["slug"] == json!("fast-coder")),
        "agent list should include fast-coder: {stdout}"
    );
    assert!(
        listing["opencode_agents"]
            .as_array()
            .expect("opencode_agents array")
            .iter()
            .any(|agent| agent["id"] == json!("upstream-helper")),
        "agent list should include the upstream agent: {stdout}"
    );

    // Agent creation via the CLI is removed: the board never writes
    // agent definition files. The create stub fails before any API call.
    let agent_file = s.dir.join(".opencode").join("agents").join("cli-coder.md");
    let (code, _stdout, stderr) = run_cli(
        &[
            "agent",
            "create",
            "cli-coder",
            "--description",
            "From the CLI",
            "--model",
            "opencode-go/deepseek-v4.1-flash#high",
            "--system",
            "Be brief.",
        ],
        coordinator_token,
        &board_url,
    )
    .await;
    assert_eq!(code, 2, "board agent create should be refused: {stderr}");
    assert!(
        stderr.contains(".opencode/agents"),
        "create refusal should point at the agent files: {stderr}"
    );
    assert!(
        !agent_file.exists(),
        "CLI create stub must not write an agent file"
    );

    // JSON-definition sync and --from-opencode import are removed too.
    let defs = s.root.join("agent-definitions.json");
    std::fs::write(
        &defs,
        json!([{ "slug": "synced-one", "description": "one" }]).to_string(),
    )
    .expect("definitions file should be writable");
    for args in [
        vec!["agent", "sync", defs.to_str().expect("defs path")],
        vec!["agent", "sync", "--from-opencode"],
    ] {
        let (code, _stdout, stderr) = run_cli(&args, coordinator_token, &board_url).await;
        assert_eq!(
            code, 2,
            "board agent sync {args:?} should be refused: {stderr}"
        );
        assert!(
            stderr.contains(".opencode/agents"),
            "sync refusal: {stderr}"
        );
    }
    assert!(
        !s.dir
            .join(".opencode")
            .join("agents")
            .join("synced-one.md")
            .exists(),
        "refused sync must not write agent files"
    );

    // Defining the agent as a file (the user's editor/OpenCode) then
    // running the read-only ingestion sync surfaces it in the list.
    std::fs::create_dir_all(agent_file.parent().expect("agents dir")).expect("agents dir");
    std::fs::write(
        &agent_file,
        "---\ndescription: From the CLI\nmodel: opencode-go/deepseek-v4.1-flash#high\n---\n\nBe brief.\n",
    )
    .expect("agent file written by the user, not the board");
    let before = std::fs::read_to_string(&agent_file).expect("agent file");
    let (code, stdout, stderr) = run_cli(&["agent", "sync"], coordinator_token, &board_url).await;
    assert_eq!(code, 0, "board agent sync (ingestion): {stderr}");
    let report = cli_json_stdout(&stdout);
    assert!(
        report["created"].as_i64().unwrap_or(0) >= 1,
        "sync report: {stdout}"
    );
    assert_eq!(
        std::fs::read_to_string(&agent_file).expect("agent file"),
        before,
        "ingestion sync must never rewrite the agent file"
    );
    let (code, stdout, stderr) = run_cli(&["agent", "list"], coordinator_token, &board_url).await;
    assert_eq!(code, 0, "board agent list after sync: {stderr}");
    let listing = cli_json_stdout(&stdout);
    assert!(
        listing["agents"]
            .as_array()
            .expect("agents array")
            .iter()
            .any(|a| a["slug"] == json!("cli-coder")),
        "file-defined cli-coder should be listed after sync: {stdout}"
    );

    // A card-scoped token cannot use the agent management commands.
    let (_card_id, card_token) = dispatch_one(&s, "CLI agent guard").await;
    let (code, _stdout, stderr) =
        run_cli(&["agent", "create", "nope"], &card_token, &board_url).await;
    assert_eq!(
        code, 2,
        "card token agent create should be refused: {stderr}"
    );
    assert!(
        stderr.contains(".opencode/agents"),
        "card token agent create stderr should explain the removal: {stderr}"
    );
}

// ---------------------------------------------------------------------------
// Agent management: coordinator-session tokens only, never card tokens
// ---------------------------------------------------------------------------

#[tokio::test]
async fn agent_writes_are_forbidden_for_tokens_and_gone_for_humans() {
    let s = setup().await;
    let (_card_id, card_token) = dispatch_one(&s, "Agent guard card").await;
    let coordinator_token = "coordinator-agent-token";
    insert_api_token(&s, coordinator_token, None, Some("ses_coordinator")).await;

    let create_uri = format!("/api/projects/{}/agents", s.project_id);
    let import_uri = format!("/api/projects/{}/agents/from-opencode", s.project_id);

    // No API token may mutate agents: agent write routes are not on the
    // token allowlist at all, for card-scoped and coordinator tokens alike.
    for token in [card_token.as_str(), coordinator_token] {
        for uri in [&create_uri, &import_uri] {
            let (status, body) = post_token(
                s.app.clone(),
                uri,
                token,
                &json!({ "slug": "token-made-agent" }),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "token POST {uri} should be 403: {body}"
            );
        }
    }

    // Humans get the explicit 410 stub instead.
    for uri in [&create_uri, &import_uri] {
        let (status, _h, body) = post_json(
            s.app.clone(),
            uri,
            &json!({ "slug": "human-made" }),
            Some(&s.cookie),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::GONE,
            "human POST {uri} should be 410: {body}"
        );
    }
    assert!(
        !s.dir
            .join(".opencode")
            .join("agents")
            .join("human-made.md")
            .exists(),
        "410 stub must not write agent files"
    );
    assert!(
        !s.dir
            .join(".opencode")
            .join("agents")
            .join("token-made-agent.md")
            .exists(),
        "forbidden token writes must not write agent files"
    );

    // Cross-project token use stays 403.
    let other_dir = project_dir(&s.root, "beta-agent-guard");
    let (status, _h, other) = post_json(
        s.app.clone(),
        "/api/projects",
        &json!({ "name": "Beta", "directory": other_dir.display().to_string() }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create beta project: {other}");
    let other_id = other["id"].as_str().expect("beta project id").to_owned();
    let (status, body) = post_token(
        s.app.clone(),
        &format!("/api/projects/{other_id}/agents"),
        coordinator_token,
        &json!({ "slug": "cross-project" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "cross-project coordinator create: {body}"
    );

    // Deletion: tokens 403 (never allowlisted), humans 410 (removed).
    let agent_id = s.agent_id.clone();
    let delete_uri = format!("/api/projects/{}/agents/{agent_id}", s.project_id);
    let (status, _h, body) = request_json(
        s.app.clone(),
        "DELETE",
        &delete_uri,
        None,
        Some(coordinator_token),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "coordinator token delete agent should be 403: {body}"
    );

    let (status, _h, body) = request_json(
        s.app.clone(),
        "DELETE",
        &delete_uri,
        Some(&s.cookie),
        None,
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::GONE,
        "human delete agent should be 410: {body}"
    );
    assert!(
        s.dir
            .join(".opencode")
            .join("agents")
            .join("fast-coder.md")
            .exists(),
        "410 delete stub must not remove the agent file"
    );
}
