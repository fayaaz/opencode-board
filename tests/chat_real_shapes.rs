//! RED-phase tests: real OpenCode message shapes use `type`, not `role`.
//!
//! Live bug: coordinator chat echoes its own prompt as the reply because
//! real OpenCode messages carry `type` ("user"/"assistant") rather than
//! `role`, and `extract_assistant_texts` (src/lib.rs ~3508) only filters
//! by `role` — user messages with a top-level `text` field pass through
//! as if they were assistant texts.
//!
//! Contract under test (future fix, dual-shape tolerant):
//! - `extract_assistant_texts` must filter by `type` when `type` is
//!   present ("user" excluded, "assistant" included) AND keep accepting
//!   the legacy `role`-based shapes used by tests/coordinator_chat.rs
//!   and tests/outcome_comments.rs, which must keep passing unchanged.
//! - POST /api/projects/{id}/coordinator-chat {message} -> 200
//!   {reply, actions_applied, session_id} where `reply` is the assistant
//!   text only (never the echoed prompt), board-actions are applied.
//! - Coordinator "finished" outcome comment summary is the last
//!   assistant text only (never the user prompt text).
//!
//! Fake OpenCode (REAL shapes, cf. tests/coordinator_chat.rs):
//! - `POST /api/session {location:{directory}}` ->
//!   `{"data":{"id":"chat_ses_1"}}` (counter); records create count+directory;
//!   newly created sessions are inserted into the active map.
//! - `POST /api/session/{id}/agent` -> records body; 200 `{}`.
//! - `POST /api/session/{id}/prompt {text}` -> records prompt, appends a
//!   user item (text = received prompt), pops a queued reply as an
//!   assistant item; 200 `{"data":{}}`.
//! - `GET /api/session/{id}/message` -> `{"data":[...]}` where
//!   user items = `{"id":"msg_u<N>","type":"user","time":{"created":123},
//!   "text":"<full prompt text>"}` and
//!   assistant items = `{"id":"msg_a<N>","type":"assistant","agent":"build",
//!   "model":{"id":"muse-ember-1.1-free","providerID":"opencode",
//!   "variant":"high"},"time":{"created":124},
//!   "content":[{"type":"text","text":"<reply>"}]}`.
//! - `GET /api/session/active` -> `{"data":{<id>:{"type":"running"}}}` map,
//!   plus worktree/model/interrupt routes for the worker-dispatch drive
//!   (mirroring tests/outcome_comments.rs).

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
// base64("opencode:testpw") == "b3BlbmNvZGU6dGVzdHB3"
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";
const SUMMARY: &str = "Refactored the parser; tests pass";
const UNIQUE_PROMPT_MARKER: &str = "UNIQUEPROMPTMARKER do the task";

// ---------------------------------------------------------------------------
// Temp dirs / DB
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-chat-real-shapes-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-chat-real-shapes-root-{}",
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
// FAKE OpenCode server (real shapes: `type`, not `role`)
// ---------------------------------------------------------------------------

struct FakeState {
    /// Queued assistant replies, popped front on each successful prompt.
    replies: VecDeque<String>,
    /// (kind, text) messages in the fake session, in order.
    /// kind is "user" or "assistant"; serialized as `type` (never `role`).
    messages: Vec<(String, String)>,
    active: HashSet<String>,
    session_create_count: usize,
    session_counter: usize,
    /// `location.directory` recorded per session-create call.
    create_directories: Vec<String>,
    prompt_texts: Vec<String>,
    agent_bodies: Vec<String>,
    worktree_dir: String,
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

fn parse_body(raw: &str) -> Option<Value> {
    serde_json::from_str(raw).ok()
}

async fn fake_worktree(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    _body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let worktree_dir = state.lock().expect("fake state lock").worktree_dir.clone();
    Ok(Json(json!({ "directory": worktree_dir })))
}

async fn fake_create_session(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    let directory = parse_body(&raw)
        .and_then(|v| {
            v.get("location")
                .and_then(|loc| loc.get("directory"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let mut st = state.lock().expect("fake state lock");
    st.session_create_count += 1;
    st.session_counter += 1;
    let n = st.session_counter;
    let id = format!("chat_ses_{n}");
    st.create_directories.push(directory);
    // Newly created sessions are immediately active (worker-dispatch drive).
    st.active.insert(id.clone());
    Ok(Json(json!({ "data": { "id": id } })))
}

async fn fake_session_agent(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    {
        let mut st = state.lock().expect("fake state lock");
        st.agent_bodies.push(raw);
    }
    Ok(Json(json!({})))
}

async fn fake_session_model(
    State(_state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
    _body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!({ "data": {} })))
}

async fn fake_session_prompt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    let text = parse_body(&raw)
        .and_then(|v| v.get("text").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default();
    let mut st = state.lock().expect("fake state lock");
    st.prompt_texts.push(text.clone());
    // Real shape: the full prompt lands as a user item with a `text` field.
    st.messages.push(("user".to_owned(), text));
    if let Some(reply) = st.replies.pop_front() {
        st.messages.push(("assistant".to_owned(), reply));
    }
    Ok(Json(json!({ "data": {} })))
}

async fn fake_session_interrupt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    _body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    {
        let mut st = state.lock().expect("fake state lock");
        st.active.remove(&id);
    }
    Ok(Json(json!({ "data": {} })))
}

async fn fake_session_active(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let ids = {
        let st = state.lock().expect("fake state lock");
        let mut ids: Vec<String> = st.active.iter().cloned().collect();
        ids.sort();
        ids
    };
    let mut map = serde_json::Map::new();
    for id in ids {
        map.insert(id, json!({ "type": "running" }));
    }
    Ok(Json(json!({ "data": Value::Object(map) })))
}

async fn fake_session_messages(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let st = state.lock().expect("fake state lock");
    let mut user_n = 0usize;
    let mut assistant_n = 0usize;
    let data: Vec<Value> = st
        .messages
        .iter()
        .map(|(kind, text)| {
            if kind == "assistant" {
                assistant_n += 1;
                json!({
                    "id": format!("msg_a{assistant_n}"),
                    "type": "assistant",
                    "agent": "build",
                    "model": {
                        "id": "muse-ember-1.1-free",
                        "providerID": "opencode",
                        "variant": "high",
                    },
                    "time": { "created": 124 },
                    "content": [{ "type": "text", "text": text }],
                })
            } else {
                user_n += 1;
                json!({
                    "id": format!("msg_u{user_n}"),
                    "type": "user",
                    "time": { "created": 123 },
                    "text": text,
                })
            }
        })
        .collect();
    Ok(Json(json!({ "data": data })))
}

async fn fake_info(
    State(_state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!({ "version": "2.4.5" })))
}

async fn fake_project(
    State(_state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!([])))
}

async fn spawn_fake_opencode(worktree_dir: &str) -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        replies: VecDeque::new(),
        messages: Vec::new(),
        active: HashSet::new(),
        session_create_count: 0,
        session_counter: 0,
        create_directories: Vec::new(),
        prompt_texts: Vec::new(),
        agent_bodies: Vec::new(),
        worktree_dir: worktree_dir.to_owned(),
    }));
    let app = Router::new()
        .route("/api/worktree", post(fake_worktree))
        .route("/api/session", post(fake_create_session))
        .route("/api/session/active", get(fake_session_active))
        .route("/api/session/{id}/agent", post(fake_session_agent))
        .route("/api/session/{id}/model", post(fake_session_model))
        .route("/api/session/{id}/prompt", post(fake_session_prompt))
        .route("/api/session/{id}/interrupt", post(fake_session_interrupt))
        .route("/api/session/{id}/message", get(fake_session_messages))
        .route("/api/info", get(fake_info))
        .route("/api/project", get(fake_project))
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

fn queue_replies(fake: &Arc<Mutex<FakeState>>, replies: Vec<String>) {
    let mut st = fake.lock().expect("fake state lock");
    st.replies.extend(replies);
}

/// Replace the fake transcript (type-based shapes on serialization).
/// Used by the outcome-summary test, mirroring the fixed transcript in
/// tests/outcome_comments.rs but with a distinctive user prompt text.
fn set_transcript(fake: &Arc<Mutex<FakeState>>, messages: Vec<(String, String)>) {
    let mut st = fake.lock().expect("fake state lock");
    st.messages = messages;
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

struct Setup {
    app: Router,
    cookie: String,
    root: PathBuf,
    dir: PathBuf,
    project_id: String,
    fake: Arc<Mutex<FakeState>>,
    worktree_dir: String,
}

async fn setup() -> Setup {
    let root = temp_project_root();
    let dir = project_dir(&root, "alpha");
    let worktree_dir = root.join("worktree-task-x").display().to_string();
    let (fake_url, fake) = spawn_fake_opencode(&worktree_dir).await;

    let mut config = Config::for_test(&temp_database_url());
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    // chat_reply_timeout_secs / acceptance_timeout_secs keep for_test defaults.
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
        worktree_dir,
    }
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

/// Card objects in the list of the given kind.
fn cards_in_kind(board: &Value, kind: &str) -> Vec<Value> {
    list_by_kind(board, kind)["cards"]
        .as_array()
        .expect("list.cards should be an array")
        .clone()
}

fn card_ids_in_kind(board: &Value, kind: &str) -> Vec<String> {
    cards_in_kind(board, kind)
        .iter()
        .map(|card| {
            card.as_str()
                .map(str::to_owned)
                .or_else(|| card["id"].as_str().map(str::to_owned))
                .unwrap_or_else(|| panic!("board card should have an id, got: {card}"))
        })
        .collect()
}

fn find_card_in_kind(board: &Value, kind: &str, card_id: &str) -> Option<Value> {
    cards_in_kind(board, kind)
        .into_iter()
        .find(|card| card["id"].as_str() == Some(card_id))
}

async fn card_kind(app: Router, cookie: &str, project_id: &str, card_id: &str) -> String {
    let board = get_board_ok(app, cookie, project_id).await;
    for list in lists(&board) {
        let kind = list["kind"]
            .as_str()
            .unwrap_or_else(|| panic!("list should have kind, got: {list}"))
            .to_owned();
        if card_ids_in_kind(&board, &kind).contains(&card_id.to_owned()) {
            return kind;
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

fn id_of(value: &Value, what: &str) -> String {
    value["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{what} should have a string id, got: {value}"))
        .to_owned()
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
    let card_id = id_of(&card, "card");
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

async fn create_fast_coder(s: &Setup) -> String {
    let agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &json!({
            "slug": "fast-coder",
            "description": "Fast coder",
            "provider_id": "opencode-go",
            "model_id": "deepseek-v4.1-flash",
            "variant": "high",
            "max_concurrent": 2,
        }),
    )
    .await;
    let (status, _h, body) = request_json(
        s.app.clone(),
        "PUT",
        &format!("/api/projects/{}/settings", s.project_id),
        Some(&s.cookie),
        Some(&json!({"ticket_start": {"default_agent": "fast-coder"}})),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "setting the project default agent should succeed, got: {body}"
    );
    id_of(&agent, "agent")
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

// ---------------------------------------------------------------------------
// Comment helpers + worker drive helpers (mirroring tests/outcome_comments.rs)
// ---------------------------------------------------------------------------

async fn list_comments_ok(s: &Setup, card_id: &str) -> Vec<Value> {
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/comments"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "list comments should succeed, got status {status} body: {body}"
    );
    body.as_array()
        .unwrap_or_else(|| panic!("list comments should return an array, got: {body}"))
        .clone()
}

fn coordinator_comments(comments: &[Value]) -> Vec<&Value> {
    comments
        .iter()
        .filter(|c| c["author_name"].as_str() == Some("Coordinator"))
        .collect()
}

fn find_coordinator_comment<'a>(comments: &'a [Value], needles: &[&str]) -> Option<&'a Value> {
    coordinator_comments(comments).into_iter().find(|c| {
        let body = c["body"].as_str().unwrap_or("");
        needles.iter().all(|n| body.contains(n))
    })
}

/// Tick 1: dispatch (card Ready-pending, session active in fake).
/// Returns the session id recorded on the card.
async fn dispatch_pending(s: &Setup, card_id: &str) -> String {
    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        body["dispatched"],
        json!(1),
        "tick1 should dispatch 1: {body}"
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, card_id).await,
        "ready",
        "card should be Ready-pending after tick1 dispatch"
    );
    let card = fetch_card_ok(s.app.clone(), &s.cookie, card_id).await;
    card["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("dispatched card should have a session_id, got: {card}"))
        .to_owned()
}

/// Tick 2: session still active -> accepted into in_progress.
async fn accept_pending(s: &Setup, card_id: &str, session_id: &str) {
    let tick2 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick2["completed"], json!(0), "tick2: {tick2}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, card_id).await,
        "in_progress",
        "card should be in_progress after tick2 acceptance"
    );
    let _ = session_id;
}

/// Tick 3: remove session from fake active map -> review.
async fn finish_to_review(s: &Setup, card_id: &str, session_id: &str) {
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.active.remove(session_id);
    }
    let tick3 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick3["completed"], json!(1), "tick3: {tick3}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, card_id).await,
        "review",
        "card should be in Review after tick3"
    );
}

// ---------------------------------------------------------------------------
// Coordinator-chat helper
// ---------------------------------------------------------------------------

async fn post_chat(s: &Setup, project_id: &str, message: &str) -> (StatusCode, Value) {
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/coordinator-chat"),
        &json!({ "message": message }),
        Some(&s.cookie),
    )
    .await;
    (status, body)
}

fn actions_applied(body: &Value) -> &Vec<Value> {
    body["actions_applied"]
        .as_array()
        .unwrap_or_else(|| panic!("actions_applied should be an array, got: {body}"))
}

// ---------------------------------------------------------------------------
// 1. chat_reply_is_assistant_text_not_prompt_echo
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_reply_is_assistant_text_not_prompt_echo() {
    let s = setup().await;

    // Seed a backlog card; the queued assistant reply moves it to ready.
    let card = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Move me please",
        "seed card in backlog",
    )
    .await;
    let card_id = id_of(&card, "seed card");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "backlog",
        "seed card should start in backlog"
    );

    let reply = format!(
        "Done — moved it to Ready.\n```board-actions\n{{\"actions\":[{{\"op\":\"move_card\",\"card_id\":\"{card_id}\",\"to\":\"ready\"}}]}}\n```"
    );
    queue_replies(&s.fake, vec![reply]);

    let (status, body) = post_chat(&s, &s.project_id, "move the ticket to ready").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should succeed, got status {status} body: {body}"
    );

    let reply = body["reply"]
        .as_str()
        .unwrap_or_else(|| panic!("response should have a string reply, got: {body}"))
        .to_owned();
    assert!(
        reply.contains("Done — moved it"),
        "reply should contain the assistant text \"Done — moved it\", got: {reply}"
    );
    assert!(
        !reply.contains("You are the board coordinator"),
        "reply must NOT echo the coordinator prompt, got: {reply}"
    );
    assert!(
        !reply.contains("User message:"),
        "reply must NOT echo the prompt's \"User message:\" section, got: {reply}"
    );

    let applied = actions_applied(&body);
    assert_eq!(
        applied.len(),
        1,
        "actions_applied should have exactly the move_card entry (no parse_block echo error), got: {applied:?} body: {body}"
    );
    assert_eq!(applied[0]["op"], json!("move_card"), "body: {body}");
    assert_eq!(applied[0]["status"], json!("ok"), "body: {body}");

    // Card now in ready list.
    let board = get_board_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    let _moved = find_card_in_kind(&board, "ready", &card_id).unwrap_or_else(|| {
        panic!("card {card_id} should be in ready list after chat move, board: {board}")
    });

    let _ = (&s.root, &s.dir, &s.worktree_dir);
}

// ---------------------------------------------------------------------------
// 2. chat_plain_reply_no_echo
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_plain_reply_no_echo() {
    let s = setup().await;
    queue_replies(&s.fake, vec!["All set, boards look healthy.".to_owned()]);

    let (status, body) = post_chat(&s, &s.project_id, "how are the boards?").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should succeed, got status {status} body: {body}"
    );

    let reply = body["reply"]
        .as_str()
        .unwrap_or_else(|| panic!("response should have a string reply, got: {body}"))
        .to_owned();
    assert!(
        reply.contains("All set"),
        "reply should contain the assistant text \"All set\", got: {reply}"
    );
    assert!(
        !reply.contains("board coordinator"),
        "reply must NOT echo the coordinator prompt, got: {reply}"
    );

    let applied = actions_applied(&body);
    assert!(
        applied.is_empty(),
        "plain reply should apply no actions (no parse_block echo error), got: {applied:?} body: {body}"
    );

    let _ = (&s.root, &s.dir, &s.worktree_dir);
}

// ---------------------------------------------------------------------------
// 3. outcome_summary_uses_real_shapes
// ---------------------------------------------------------------------------

#[tokio::test]
async fn outcome_summary_uses_real_shapes() {
    let s = setup().await;
    let _agent_id = create_fast_coder(&s).await;
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Finish me with real shapes",
        "Should produce a finished comment with the assistant summary only",
    )
    .await;

    // Drive: dispatch tick, accept tick (session in fake active map).
    let session_id = dispatch_pending(&s, &card_id).await;
    accept_pending(&s, &card_id, &session_id).await;

    // Type-based transcript (user prompt first, assistant final text last),
    // mirroring outcome_comments.rs's fixed transcript but in REAL shapes
    // and with a distinctive user prompt text.
    set_transcript(
        &s.fake,
        vec![
            ("user".to_owned(), UNIQUE_PROMPT_MARKER.to_owned()),
            ("assistant".to_owned(), SUMMARY.to_owned()),
        ],
    );

    // Remove from active map, tick -> review + finished outcome comment.
    finish_to_review(&s, &card_id, &session_id).await;

    let comments = list_comments_ok(&s, &card_id).await;
    let comment = find_coordinator_comment(&comments, &["finished", "fast-coder", SUMMARY])
        .unwrap_or_else(|| panic!(
            "expected a Coordinator comment containing \"finished\", \"fast-coder\" and summary {SUMMARY:?}, got: {comments:?}"
        ));
    let body_text = comment["body"]
        .as_str()
        .unwrap_or_else(|| panic!("finished comment should have a string body, got: {comment}"));
    assert!(
        body_text.contains(SUMMARY),
        "finished comment should contain the assistant summary {SUMMARY:?}, got: {body_text}"
    );
    assert!(
        !body_text.contains(UNIQUE_PROMPT_MARKER),
        "finished comment must NOT contain the user prompt text {UNIQUE_PROMPT_MARKER:?}, got: {body_text}"
    );
    assert!(
        !body_text.contains("UNIQUEPROMPTMARKER"),
        "finished comment must NOT contain the user prompt marker, got: {body_text}"
    );
    assert_eq!(comment["sent_to_agent"], json!(true), "comment: {comment}");

    let _ = (&s.root, &s.dir, &s.worktree_dir);
}
