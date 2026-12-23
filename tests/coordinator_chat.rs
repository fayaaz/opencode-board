//! RED-phase tests for the project coordinator chat.
//!
//! Contract under test (future implementation):
//! - `Config` gains `pub chat_reply_timeout_secs: u64` (`for_test` default 60).
//! - `POST /api/projects/{id}/coordinator-chat {message}` (auth): unknown
//!   project 404; empty message 400; unauth 401. Reuses the stored
//!   coordinator session per project (create + agent-switch
//!   `{"agent":"build"}` + store only first time). Prompt text includes the
//!   user's message verbatim, board context (per card: full id + title +
//!   list kind) and available agent slugs. Prompt upstream fail -> 502
//!   `{"error":...}`, nothing persisted. Polls messages until a NEW
//!   assistant text appears beyond the pre-prompt baseline or timeout ->
//!   202 `{status:"pending", turn_id, ...}` (user message IS persisted,
//!   the pending turn is listed under `turns`, and the coordinator tick
//!   reconciles the late reply exactly once). Parses a fenced
//!   ```board-actions block and strips it from
//!   the returned reply; malformed JSON -> a `parse_block` error entry,
//!   still 200. Applies create/update/move/assign/comment/delete actions,
//!   reporting per-action ok/error entries and continuing on errors.
//!   Persists user + coordinator messages; 200
//!   `{reply, actions_applied, session_id}`.
//! - `GET /api/projects/{id}/coordinator-chat/messages` (auth): 200
//!   `{session_id: string|null, messages:[{id,role,body,author_name,
//!   actions,created_at}]}` ASC; unknown project 404.
//! - Frontend: GET /app.js contains "/coordinator-chat" and "Coordinator Chat".
//!
//! Fake OpenCode (real shapes):
//! - `POST /api/session {location:{directory}}` ->
//!   `{"data":{"id":"chat_ses_N"}}` (counter); records create count+directory.
//! - `POST /api/session/{id}/agent` -> records body; 200 `{}`.
//! - `POST /api/session/{id}/prompt {text}` -> fail_prompt ? 500 : record
//!   prompt text, append user msg, and (unless no_reply) pop a queued reply
//!   as assistant msg; 200 `{"data":{}}`.
//! - `GET /api/session/{id}/message` ->
//!   `{"data":[{role, content:[{type:"text",text}]}]}` from fake messages.

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::collections::VecDeque;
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
// Temp dirs / DB (mirroring tests/real_api_shapes.rs)
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-chat-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-chat-root-{}",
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
// FAKE OpenCode server
// ---------------------------------------------------------------------------

struct FakeState {
    /// Queued assistant replies, popped front on each successful prompt.
    replies: VecDeque<String>,
    /// Multi-message assistant turns, popped front on each successful
    /// prompt (used to model a real multi-step turn whose messages make
    /// the upstream newest-window slide during the reply).
    multistep_replies: VecDeque<Vec<String>>,
    /// (role, text) messages in the fake session, in order.
    messages: Vec<(String, String)>,
    /// When set, `/message` returns only the newest N items (the real
    /// OpenCode endpoint paginates with a 50-item default window).
    message_limit: Option<usize>,
    fail_prompt: bool,
    /// When true, prompt appends only the user msg (no reply), even if a
    /// reply were queued.
    no_reply: bool,
    session_create_count: usize,
    session_counter: usize,
    /// `location.directory` recorded per session-create call.
    create_directories: Vec<String>,
    last_prompt_text: String,
    prompt_texts: Vec<String>,
    agent_bodies: Vec<String>,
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
    st.create_directories.push(directory);
    Ok(Json(json!({ "data": { "id": format!("chat_ses_{n}") } })))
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
    if st.fail_prompt {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "prompt failed" })),
        ));
    }
    st.last_prompt_text = text.clone();
    st.prompt_texts.push(text.clone());
    st.messages.push(("user".to_owned(), text));
    if !st.no_reply {
        if let Some(batch) = st.multistep_replies.pop_front() {
            for reply in batch {
                st.messages.push(("assistant".to_owned(), reply));
            }
        } else if let Some(reply) = st.replies.pop_front() {
            st.messages.push(("assistant".to_owned(), reply));
        }
    }
    Ok(Json(json!({ "data": {} })))
}

async fn fake_session_messages(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let st = state.lock().expect("fake state lock");
    // Mirror the real endpoint: newest-first, newest `limit` items only.
    let total = st.messages.len();
    let start = total.saturating_sub(st.message_limit.unwrap_or(total));
    let data: Vec<Value> = st
        .messages
        .iter()
        .enumerate()
        .skip(start)
        .rev()
        .map(|(index, (role, text))| {
            let mut item = json!({
                "id": format!("msg_{index}"),
                "role": role,
                "content": [{ "type": "text", "text": text }],
                "time": { "created": 1000.0 + index as f64 },
            });
            if role == "assistant" {
                item["finish"] = json!(if index + 1 == total {
                    "stop"
                } else {
                    "tool-calls"
                });
            }
            item
        })
        .collect();
    Ok(Json(json!({ "data": data })))
}

async fn spawn_fake_opencode() -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        replies: VecDeque::new(),
        multistep_replies: VecDeque::new(),
        messages: Vec::new(),
        message_limit: None,
        fail_prompt: false,
        no_reply: false,
        session_create_count: 0,
        session_counter: 0,
        create_directories: Vec::new(),
        last_prompt_text: String::new(),
        prompt_texts: Vec::new(),
        agent_bodies: Vec::new(),
    }));
    let app = Router::new()
        .route("/api/session", post(fake_create_session))
        .route("/api/session/{id}/agent", post(fake_session_agent))
        .route("/api/session/{id}/prompt", post(fake_session_prompt))
        .route("/api/session/{id}/message", get(fake_session_messages))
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

fn fake_last_prompt_text(fake: &Arc<Mutex<FakeState>>) -> String {
    fake.lock()
        .expect("fake state lock")
        .last_prompt_text
        .clone()
}

fn fake_prompt_texts(fake: &Arc<Mutex<FakeState>>) -> Vec<String> {
    fake.lock().expect("fake state lock").prompt_texts.clone()
}

fn fake_session_create_count(fake: &Arc<Mutex<FakeState>>) -> usize {
    fake.lock().expect("fake state lock").session_create_count
}

fn fake_create_directories(fake: &Arc<Mutex<FakeState>>) -> Vec<String> {
    fake.lock()
        .expect("fake state lock")
        .create_directories
        .clone()
}

fn fake_agent_bodies_parsed(fake: &Arc<Mutex<FakeState>>) -> Vec<Value> {
    let st = fake.lock().expect("fake state lock");
    st.agent_bodies
        .iter()
        .map(|raw| {
            serde_json::from_str(raw).unwrap_or_else(|err| {
                panic!("recorded agent body should be JSON ({err}), got: {raw}")
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// App helpers (mirroring tests/real_api_shapes.rs)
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

async fn get_text(app: Router, uri: &str) -> (StatusCode, HeaderMap, String) {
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

struct Setup {
    app: Router,
    cookie: String,
    root: PathBuf,
    dir: PathBuf,
    db_url: String,
    project_id: String,
    fake: Arc<Mutex<FakeState>>,
}

async fn setup_with_chat_timeout(chat_reply_timeout_secs: u64) -> Setup {
    let root = temp_project_root();
    let dir = project_dir(&root, "alpha");
    let (fake_url, fake) = spawn_fake_opencode().await;

    let db_url = temp_database_url();
    let mut config = Config::for_test(&db_url);
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    config.chat_reply_timeout_secs = chat_reply_timeout_secs;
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
        db_url,
        project_id,
        fake,
    }
}

async fn setup() -> Setup {
    setup_with_chat_timeout(60).await
}

// ---------------------------------------------------------------------------
// Board / card / agent / comment helpers (mirroring tests/real_api_shapes.rs)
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

/// Card objects in the list of the given kind.
fn cards_in_kind(board: &Value, kind: &str) -> Vec<Value> {
    list_by_kind(board, kind)["cards"]
        .as_array()
        .expect("list.cards should be an array")
        .clone()
}

fn total_card_count(board: &Value) -> usize {
    lists(board)
        .iter()
        .map(|list| {
            list["cards"]
                .as_array()
                .expect("list.cards should be an array")
                .len()
        })
        .sum()
}

fn find_card_in_kind(board: &Value, kind: &str, card_id: &str) -> Option<Value> {
    cards_in_kind(board, kind)
        .into_iter()
        .find(|card| card["id"].as_str() == Some(card_id))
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

fn id_of(value: &Value, what: &str) -> String {
    value["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{what} should have a string id, got: {value}"))
        .to_owned()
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
    id_of(&agent, "agent")
}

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

// ---------------------------------------------------------------------------
// Coordinator-chat helpers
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

async fn get_chat_messages_ok(s: &Setup, project_id: &str) -> Value {
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/coordinator-chat/messages"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "get coordinator-chat messages should succeed, got status {status} body: {body}"
    );
    body
}

fn chat_messages(body: &Value) -> &Vec<Value> {
    body["messages"]
        .as_array()
        .unwrap_or_else(|| panic!("chat messages should be an array, got: {body}"))
}

/// Build an assistant reply carrying a ```board-actions block.
fn reply_with_actions(lead: &str, actions: Value) -> String {
    let block = json!({ "actions": actions }).to_string();
    format!("{lead}\n```board-actions\n{block}\n```")
}

fn actions_applied(body: &Value) -> &Vec<Value> {
    body["actions_applied"]
        .as_array()
        .unwrap_or_else(|| panic!("actions_applied should be an array, got: {body}"))
}

// ---------------------------------------------------------------------------
// 1. chat_creates_card_in_ready
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_creates_card_in_ready() {
    let s = setup().await;
    queue_replies(
        &s.fake,
        vec![
            "Done — created it.\n```board-actions\n{\"actions\":[{\"op\":\"create_card\",\"title\":\"Fix login bug\",\"list_kind\":\"ready\",\"priority\":\"high\"}]}\n```"
                .to_owned(),
        ],
    );

    let user_message = "Create high priority card Fix login bug in Ready";
    let (status, body) = post_chat(&s, &s.project_id, user_message).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should succeed, got status {status} body: {body}"
    );

    let reply = body["reply"]
        .as_str()
        .unwrap_or_else(|| panic!("response should have a string reply, got: {body}"));
    assert!(
        reply.contains("Done"),
        "reply should contain \"Done\", got: {reply}"
    );
    assert!(
        !reply.contains("board-actions"),
        "reply must have the board-actions block stripped, got: {reply}"
    );

    let applied = actions_applied(&body);
    assert_eq!(applied.len(), 1, "actions_applied: {applied:?}");
    assert_eq!(applied[0]["op"], json!("create_card"), "body: {body}");
    assert_eq!(applied[0]["status"], json!("ok"), "body: {body}");
    let created_card_id = applied[0]["card_id"]
        .as_str()
        .unwrap_or_else(|| panic!("create entry should have a card_id, got: {}", applied[0]));
    assert!(
        !created_card_id.is_empty(),
        "create card_id should be non-empty, got: {}",
        applied[0]
    );

    // Board: ready list contains the new card, priority high.
    let board = get_board_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    let created = find_card_in_kind(&board, "ready", created_card_id)
        .unwrap_or_else(|| panic!("created card should be in ready list, board: {board}"));
    assert_eq!(
        created["title"],
        json!("Fix login bug"),
        "created card should be titled Fix login bug, got: {created}"
    );
    assert_eq!(
        created["priority"],
        json!("high"),
        "created card should be high priority, got: {created}"
    );

    // Fake: prompt contains the user's message verbatim.
    let prompt_text = fake_last_prompt_text(&s.fake);
    assert!(
        prompt_text.contains(user_message),
        "fake prompt should contain the user message verbatim, got: {prompt_text}"
    );

    // Fake: session created in the project directory, agent switched to build.
    let directories = fake_create_directories(&s.fake);
    assert_eq!(
        directories.len(),
        1,
        "exactly one session should be created, directories: {directories:?}"
    );
    assert_eq!(
        directories[0],
        s.dir.display().to_string(),
        "session create directory should equal project directory {}",
        s.dir.display()
    );
    let agent_bodies = fake_agent_bodies_parsed(&s.fake);
    assert!(
        agent_bodies.iter().any(|b| b["agent"] == json!("build")),
        "an agent-switch to build should be recorded, got: {agent_bodies:?}"
    );
}

// ---------------------------------------------------------------------------
// 2. chat_reuses_session_and_persists_history
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_reuses_session_and_persists_history() {
    let s = setup().await;
    let first_reply = reply_with_actions(
        "Done.",
        json!([{ "op": "create_card", "title": "First chat card", "list_kind": "backlog" }]),
    );
    queue_replies(&s.fake, vec![first_reply, "All good.".to_owned()]);

    let (status1, body1) = post_chat(&s, &s.project_id, "Create a card please").await;
    assert_eq!(
        status1,
        StatusCode::OK,
        "first chat should succeed, got status {status1} body: {body1}"
    );
    let (status2, body2) = post_chat(&s, &s.project_id, "Anything else?").await;
    assert_eq!(
        status2,
        StatusCode::OK,
        "second chat should succeed, got status {status2} body: {body2}"
    );

    let session1 = body1["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("first response should have a session_id, got: {body1}"))
        .to_owned();
    let session2 = body2["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("second response should have a session_id, got: {body2}"))
        .to_owned();
    assert_eq!(
        session1, session2,
        "both chats should reuse the same session, got {session1} vs {session2}"
    );
    assert_eq!(
        fake_session_create_count(&s.fake),
        1,
        "session should be created only once, directories: {:?}",
        fake_create_directories(&s.fake)
    );

    let history = get_chat_messages_ok(&s, &s.project_id).await;
    assert_eq!(
        history["session_id"],
        json!(session1),
        "history session_id should be the chat session, got: {history}"
    );
    let messages = chat_messages(&history);
    assert_eq!(
        messages.len(),
        4,
        "history should have 4 entries (user, coordinator, user, coordinator), got: {messages:?}"
    );
    let roles: Vec<&str> = messages
        .iter()
        .map(|m| {
            m["role"]
                .as_str()
                .unwrap_or_else(|| panic!("message should have a string role, got: {m}"))
        })
        .collect();
    assert_eq!(
        roles,
        vec!["user", "coordinator", "user", "coordinator"],
        "messages: {messages:?}"
    );

    // coordinator[0].actions has the create entry.
    let first_actions = messages[1]["actions"].as_array().unwrap_or_else(|| {
        panic!(
            "coordinator[0].actions should be an array, got: {}",
            messages[1]
        )
    });
    assert!(
        first_actions
            .iter()
            .any(|a| a["op"] == json!("create_card") && a["status"] == json!("ok")),
        "coordinator[0].actions should contain an ok create_card entry, got: {first_actions:?}"
    );
}

// ---------------------------------------------------------------------------
// 3. chat_update_move_assign_comment_delete
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_update_move_assign_comment_delete() {
    let s = setup().await;
    let agent_id = create_fast_coder(&s).await;

    let card_a = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Old title",
        "card A",
    )
    .await;
    let card_a_id = id_of(&card_a, "card A");
    let card_b = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Delete me",
        "card B",
    )
    .await;
    let card_b_id = id_of(&card_b, "card B");

    let reply = reply_with_actions(
        "Done.",
        json!([
            { "op": "update_card", "card_id": card_a_id, "title": "New title" },
            { "op": "move_card", "card_id": card_a_id, "to": "ready" },
            { "op": "assign_agent", "card_id": card_a_id, "agent_slug": "fast-coder" },
            { "op": "add_comment", "card_id": card_a_id, "body": "Coordinator note" },
            { "op": "delete_card", "card_id": card_b_id },
        ]),
    );
    queue_replies(&s.fake, vec![reply]);

    let (status, body) = post_chat(&s, &s.project_id, "Tidy up the board please").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "chat should succeed, got status {status} body: {body}"
    );
    let applied = actions_applied(&body);
    assert_eq!(applied.len(), 5, "actions_applied: {applied:?}");
    for entry in applied {
        assert_eq!(
            entry["status"],
            json!("ok"),
            "every action should be applied ok, entry: {entry}, body: {body}"
        );
    }

    // Board: A is in ready, titled "New title".
    let board = get_board_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    let moved = find_card_in_kind(&board, "ready", &card_a_id)
        .unwrap_or_else(|| panic!("card A should be in ready list, board: {board}"));
    assert_eq!(
        moved["title"],
        json!("New title"),
        "card A should be retitled, got: {moved}"
    );

    // Card A pinned to the fast-coder agent.
    let fetched = fetch_card_ok(s.app.clone(), &s.cookie, &card_a_id).await;
    assert_eq!(
        fetched["pinned_agent_id"],
        json!(agent_id),
        "card A should be pinned to fast-coder, got: {fetched}"
    );

    // Comment added via the coordinator's board-actions is authored by the
    // Coordinator, not the requesting human user (author_id NULL keeps it
    // out of the human's own-comment/edit/delete identity in the UI/API).
    let comments = list_comments_ok(&s, &card_a_id).await;
    let note = comments
        .iter()
        .find(|c| c["body"].as_str() == Some("Coordinator note"))
        .unwrap_or_else(|| panic!("card A should have the coordinator comment, got: {comments:?}"));
    assert_eq!(
        note["author_name"],
        json!("Coordinator"),
        "coordinator action comment author should be Coordinator, got: {note}"
    );
    assert!(
        note["author_id"].is_null(),
        "coordinator action comment author_id should be NULL, got: {note}"
    );

    // Card B is gone.
    let (status_b, _h, _body_b) = get_json(
        s.app.clone(),
        &format!("/api/cards/{card_b_id}"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status_b,
        StatusCode::NOT_FOUND,
        "deleted card B should return 404"
    );

    // Fake prompt: board context carries card A's full id; slugs listed.
    let prompt_text = fake_last_prompt_text(&s.fake);
    assert!(
        prompt_text.contains(&card_a_id),
        "fake prompt should contain card A's full id {card_a_id}, got: {prompt_text}"
    );
    assert!(
        prompt_text.contains("fast-coder"),
        "fake prompt should contain the fast-coder agent slug, got: {prompt_text}"
    );
}

// ---------------------------------------------------------------------------
// 3b. coordinator add_comment is Coordinator-authored, not member-owned
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_add_comment_not_attributed_to_member_and_not_member_deletable() {
    let s = setup().await;

    // Create a non-admin member and log them in.
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/users",
        &json!({
            "email": "member@example.com",
            "name": "Member User",
            "password": "member-password-123",
        }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "admin creating member user should succeed, got body: {body}"
    );
    let (status, headers, body) = post_json(
        s.app.clone(),
        "/api/auth/login",
        &json!({ "email": "member@example.com", "password": "member-password-123" }),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "member login should succeed, got body: {body}"
    );
    let member_cookie = session_cookie_pair(&headers);

    let card = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Card for member chat",
        "card",
    )
    .await;
    let card_id = id_of(&card, "card");

    let reply = reply_with_actions(
        "Noted.",
        json!([
            { "op": "add_comment", "card_id": card_id, "body": "Coordinator from member chat" },
        ]),
    );
    queue_replies(&s.fake, vec![reply]);

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/projects/{}/coordinator-chat", s.project_id),
        &json!({ "message": "Add a note" }),
        Some(&member_cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "member coordinator-chat should succeed, got status {status} body: {body}"
    );

    let comments = list_comments_ok(&s, &card_id).await;
    let note = comments
        .iter()
        .find(|c| c["body"].as_str() == Some("Coordinator from member chat"))
        .unwrap_or_else(|| panic!("card should have the coordinator comment, got: {comments:?}"));
    assert_eq!(
        note["author_name"],
        json!("Coordinator"),
        "coordinator action comment author should be Coordinator, got: {note}"
    );
    assert!(
        note["author_id"].is_null(),
        "coordinator action comment author_id should be NULL, got: {note}"
    );
    let comment_id = note["id"]
        .as_str()
        .unwrap_or_else(|| panic!("comment should have an id, got: {note}"));

    // The acting member must not be able to delete it as if it were their own.
    let (status, _h, body) = request_json(
        s.app.clone(),
        "DELETE",
        &format!("/api/cards/{card_id}/comments/{comment_id}"),
        Some(&member_cookie),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "member deleting coordinator-authored comment should be 403, got body: {body}"
    );
}

// ---------------------------------------------------------------------------
// 4. invalid_actions_reported
// ---------------------------------------------------------------------------

#[tokio::test]
async fn invalid_actions_reported() {
    let s = setup().await;
    let seed = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Seed card",
        "must survive",
    )
    .await;
    let seed_id = id_of(&seed, "seed card");

    let reply = reply_with_actions(
        "Trying.",
        json!([
            { "op": "move_card", "card_id": "nope", "to": "ready" },
            { "op": "explode" },
            { "op": "create_card", "title": "" },
        ]),
    );
    queue_replies(&s.fake, vec![reply]);

    let (status, body) = post_chat(&s, &s.project_id, "Do some invalid things").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "chat should still succeed, got status {status} body: {body}"
    );
    let applied = actions_applied(&body);
    assert_eq!(applied.len(), 3, "actions_applied: {applied:?}");
    for entry in applied {
        assert_eq!(
            entry["status"],
            json!("error"),
            "every invalid action should be an error entry, got: {entry}"
        );
        assert!(
            entry["error"].as_str().is_some_and(|e| !e.is_empty()),
            "error entry should carry a non-empty error, got: {entry}"
        );
    }

    // Board unchanged: only the seed card remains.
    let board = get_board_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    assert_eq!(
        total_card_count(&board),
        1,
        "board card count should be unchanged (seed only), board: {board}"
    );
    let _ = fetch_card_ok(s.app.clone(), &s.cookie, &seed_id).await;
}

// ---------------------------------------------------------------------------
// 5. malformed_actions_block
// ---------------------------------------------------------------------------

#[tokio::test]
async fn malformed_actions_block() {
    let s = setup().await;
    queue_replies(
        &s.fake,
        vec!["ok\n```board-actions\n{not json\n```".to_owned()],
    );

    let (status, body) = post_chat(&s, &s.project_id, "Say ok").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "chat should still succeed, got status {status} body: {body}"
    );
    let reply = body["reply"]
        .as_str()
        .unwrap_or_else(|| panic!("response should have a string reply, got: {body}"));
    assert!(
        reply.contains("ok"),
        "reply should contain \"ok\", got: {reply}"
    );
    let applied = actions_applied(&body);
    assert!(
        applied
            .iter()
            .any(|a| a["op"] == json!("parse_block") && a["status"] == json!("error")),
        "actions_applied should contain a parse_block error entry, got: {applied:?}"
    );
}

// ---------------------------------------------------------------------------
// 5b. actions-block recovery (live OPENCO-18 failures, 2026-12-13):
// a huge model-generated block missing its final `}` must still apply;
// a block truncated mid-action must apply the complete actions before it.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn actions_block_missing_outer_brace_recovers() {
    let s = setup().await;
    // Exact live shape: valid actions array, outer object never closed.
    let reply = "Done.\n```board-actions\n{\"actions\":[{\"op\":\"create_card\",\"title\":\"Recovered one\",\"list_kind\":\"backlog\"},{\"op\":\"create_card\",\"title\":\"Recovered two\",\"list_kind\":\"ready\"}]\n```";
    queue_replies(&s.fake, vec![reply.to_owned()]);

    let (status, body) = post_chat(&s, &s.project_id, "Create two cards").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "chat should succeed, got status {status} body: {body}"
    );
    let applied = actions_applied(&body);
    assert_eq!(
        applied.len(),
        2,
        "both actions should be recovered and applied, got: {applied:?} body: {body}"
    );
    for entry in applied {
        assert_eq!(entry["op"], json!("create_card"), "body: {body}");
        assert_eq!(entry["status"], json!("ok"), "body: {body}");
    }
    let board = get_board_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    assert_eq!(total_card_count(&board), 2, "board: {board}");
}

#[tokio::test]
async fn actions_block_truncated_mid_action_salvages_complete() {
    let s = setup().await;
    // Second action is cut off mid-string at EOF; the first is complete.
    let reply = "Done.\n```board-actions\n{\"actions\":[{\"op\":\"create_card\",\"title\":\"Complete one\",\"list_kind\":\"backlog\"},{\"op\":\"create_card\",\"title\":\"Cut off her\n```";
    queue_replies(&s.fake, vec![reply.to_owned()]);

    let (status, body) = post_chat(&s, &s.project_id, "Create cards").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "chat should succeed, got status {status} body: {body}"
    );
    let applied = actions_applied(&body);
    assert!(
        applied
            .iter()
            .any(|a| a["op"] == json!("create_card") && a["status"] == json!("ok")),
        "the complete action should be salvaged and applied, got: {applied:?}"
    );
    assert!(
        applied
            .iter()
            .any(|a| a["op"] == json!("parse_block") && a["status"] == json!("error")),
        "the truncation should still be reported, got: {applied:?}"
    );
    let board = get_board_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    assert_eq!(
        total_card_count(&board),
        1,
        "only the complete card should exist, board: {board}"
    );
}

// ---------------------------------------------------------------------------
// 5c. paginated message window (live OPENCO-31 failures, 2026-12-13):
// `/api/session/{id}/message` returns only the newest 50 items. Once a
// session is longer than that, the window slides while a multi-step reply
// streams, so a baseline assistant-text COUNT no longer identifies the new
// turn — the final board-actions block must still be captured and applied.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_actions_apply_through_paginated_message_window() {
    let s = setup_with_chat_timeout(3).await;
    let card = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Window card",
        "must move to ready",
    )
    .await;
    let card_id = id_of(&card, "window card");
    let final_reply = format!(
        "Done — moved it.\n```board-actions\n{{\"actions\":[{{\"op\":\"move_card\",\"card_id\":\"{card_id}\",\"to\":\"ready\"}}]}}\n```"
    );
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.message_limit = Some(50);
        // A full pre-prompt window whose oldest items are assistant texts.
        for i in 0..30 {
            st.messages
                .push(("assistant".to_owned(), format!("old assistant {i}")));
        }
        for i in 0..20 {
            st.messages
                .push(("user".to_owned(), format!("old user {i}")));
        }
        // This turn adds 10 assistant texts: the 11 new items slide out
        // 11 old assistant texts, so the final window has FEWER assistant
        // texts than the baseline (29 vs 30) even though the turn is new.
        let mut batch: Vec<String> = (0..9).map(|i| format!("step {i}")).collect();
        batch.push(final_reply);
        st.multistep_replies.push_back(batch);
    }

    let (status, body) = post_chat(&s, &s.project_id, "move the window card").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "chat should succeed even when the message window slides, got status {status} body: {body}"
    );
    let applied = actions_applied(&body);
    assert!(
        applied
            .iter()
            .any(|a| a["op"] == json!("move_card") && a["status"] == json!("ok")),
        "the final board-actions block must be applied, got: {applied:?} body: {body}"
    );
    let board = get_board_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    assert!(
        find_card_in_kind(&board, "ready", &card_id).is_some(),
        "card should have moved to ready, board: {board}"
    );
}

/// Seed a fake session whose newest-50 window is already full before the
/// prompt, then queue a 10-assistant-text turn ending in `final_reply`.
/// The 11 new items slide out 11 old assistant texts, so the final window
/// holds fewer assistant texts than the baseline even though the turn is
/// new (the live OPENCO-31 failure shape).
fn queue_paginated_turn(fake: &Arc<Mutex<FakeState>>, final_reply: String) {
    let mut st = fake.lock().expect("fake state lock");
    st.message_limit = Some(50);
    for i in 0..30 {
        st.messages
            .push(("assistant".to_owned(), format!("old assistant {i}")));
    }
    for i in 0..20 {
        st.messages
            .push(("user".to_owned(), format!("old user {i}")));
    }
    let mut batch: Vec<String> = (0..9).map(|i| format!("step {i}")).collect();
    batch.push(final_reply);
    st.multistep_replies.push_back(batch);
}

#[tokio::test]
async fn chat_mark_landed_actions_apply_through_paginated_window() {
    let s = setup_with_chat_timeout(3).await;
    let mut card_ids = Vec::new();
    for i in 0..5 {
        let card = create_card_ok(
            s.app.clone(),
            &s.cookie,
            &s.project_id,
            &format!("Merged ticket {i}"),
            "landed in another commit",
        )
        .await;
        card_ids.push(id_of(&card, &format!("merged ticket {i}")));
    }
    let actions: Vec<Value> = card_ids
        .iter()
        .enumerate()
        .map(|(i, card_id)| {
            json!({
                "op": "mark_landed",
                "card_id": card_id,
                "landing_commit": format!("{:040x}", i + 1),
                "landing_branch": "master",
                "reason": "merged by hand",
            })
        })
        .collect();
    let final_reply = reply_with_actions(
        "Marking the five cards landed/done with their merge commits:",
        Value::Array(actions),
    );
    queue_paginated_turn(&s.fake, final_reply);

    let (status, body) = post_chat(&s, &s.project_id, "mark the five merged tickets landed").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "chat should succeed even when the message window slides, got status {status} body: {body}"
    );
    let applied = actions_applied(&body);
    assert_eq!(
        applied.len(),
        5,
        "all five actions must be applied: {applied:?}"
    );
    for (i, entry) in applied.iter().enumerate() {
        assert_eq!(entry["op"], json!("mark_landed"), "entry: {entry}");
        assert_eq!(entry["status"], json!("ok"), "entry: {entry} body: {body}");
        let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_ids[i]).await;
        assert_eq!(
            card["list_kind"],
            json!("done"),
            "card {i} should be Done: {card}"
        );
        assert_eq!(
            card["landing_commit"],
            json!(format!("{:040x}", i + 1)),
            "card {i} should record its merge commit: {card}"
        );
    }
}

// ---------------------------------------------------------------------------
// 6. prompt_failure_502_nothing_persisted
// ---------------------------------------------------------------------------

#[tokio::test]
async fn prompt_failure_502_nothing_persisted() {
    let s = setup().await;
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.fail_prompt = true;
    }

    let (status, body) = post_chat(&s, &s.project_id, "Hello coordinator").await;
    assert_eq!(
        status,
        StatusCode::BAD_GATEWAY,
        "prompt failure should be 502, got status {status} body: {body}"
    );
    assert!(
        body["error"].as_str().is_some_and(|e| !e.is_empty()),
        "502 body should carry an error, got: {body}"
    );

    let history = get_chat_messages_ok(&s, &s.project_id).await;
    assert_eq!(
        chat_messages(&history).len(),
        0,
        "nothing should be persisted on prompt failure, got: {history}"
    );
}

// ---------------------------------------------------------------------------
// 7. reply_timeout_returns_pending_turn_and_persists_user
// ---------------------------------------------------------------------------

#[tokio::test]
async fn reply_timeout_returns_pending_turn_and_persists_user() {
    let s = setup_with_chat_timeout(1).await;
    {
        let mut st = s.fake.lock().expect("fake state lock");
        // Queue empty AND no_reply: prompt appends only the user message.
        st.no_reply = true;
        assert!(st.replies.is_empty(), "replies queue should be empty");
    }

    let user_message = "Ping me when ready";
    let (status, body) = post_chat(&s, &s.project_id, user_message).await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "reply timeout must return 202 pending (the turn is reconciled later), got status {status} body: {body}"
    );
    assert_eq!(
        body["status"],
        json!("pending"),
        "202 body should report the pending turn, got: {body}"
    );
    let turn_id = body["turn_id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| panic!("202 body should carry a non-empty turn_id, got: {body}"));

    let history = get_chat_messages_ok(&s, &s.project_id).await;
    let messages = chat_messages(&history);
    assert_eq!(
        messages.len(),
        1,
        "only the user message should be persisted on timeout, got: {history}"
    );
    assert_eq!(
        messages[0]["role"],
        json!("user"),
        "persisted message should be the user turn, got: {}",
        messages[0]
    );
    assert!(
        messages[0]["body"]
            .as_str()
            .is_some_and(|b| b.contains(user_message)),
        "persisted user body should contain the user message, got: {}",
        messages[0]
    );
    let turns = history["turns"]
        .as_array()
        .unwrap_or_else(|| panic!("messages response should expose pending turns, got: {history}"));
    assert!(
        turns
            .iter()
            .any(|turn| turn["id"] == json!(turn_id) && turn["status"] == json!("pending")),
        "the pending turn {turn_id} should be visible on reload, got turns: {turns:?}"
    );
}

// ---------------------------------------------------------------------------
// 8. validation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn validation() {
    let s = setup().await;

    // Empty message -> 400.
    let (status, body) = post_chat(&s, &s.project_id, "").await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "empty message should be 400, got status {status} body: {body}"
    );

    // Unknown project: POST -> 404, GET messages -> 404.
    let unknown_id = Uuid::new_v4().to_string();
    let (status, body) = post_chat(&s, &unknown_id, "hello").await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "chat on unknown project should be 404, got status {status} body: {body}"
    );
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/projects/{unknown_id}/coordinator-chat/messages"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "chat messages on unknown project should be 404, got status {status} body: {body}"
    );

    // Unauth: POST -> 401, GET messages -> 401.
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/projects/{}/coordinator-chat", s.project_id),
        &json!({ "message": "hello" }),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unauth chat should be 401, got status {status} body: {body}"
    );
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/coordinator-chat/messages", s.project_id),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unauth chat messages should be 401, got status {status} body: {body}"
    );
}

// ---------------------------------------------------------------------------
// 8b. coordinator_prompt_sent_once_per_session
// ---------------------------------------------------------------------------

#[tokio::test]
async fn coordinator_prompt_sent_once_per_session() {
    let s = setup().await;
    // A non-empty board makes the first-turn snapshot meaningful: it must
    // be sent on the first turn and never repeated on follow-ups.
    let card = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Existing card",
        "already on the board",
    )
    .await;
    let card_id = id_of(&card, "existing card");

    queue_replies(
        &s.fake,
        vec![
            "first reply".to_owned(),
            "second reply".to_owned(),
            "fresh session reply".to_owned(),
        ],
    );

    let (status, body) = post_chat(&s, &s.project_id, "first turn").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "first coordinator-chat should succeed, got status {status} body: {body}"
    );
    let (status, body) = post_chat(&s, &s.project_id, "second turn").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "second coordinator-chat should succeed, got status {status} body: {body}"
    );

    let prompts = fake_prompt_texts(&s.fake);
    assert_eq!(
        prompts.len(),
        2,
        "two coordinator chat turns should send exactly two upstream prompts, got: {prompts:?}"
    );

    // First turn: the full coordinator system prompt + board snapshot.
    assert!(
        prompts[0].contains("You are the board coordinator"),
        "first turn should carry the coordinator instructions, got:\n{}",
        prompts[0]
    );
    assert!(
        prompts[0].contains("Lists/cards:"),
        "first turn should carry the board snapshot, got:\n{}",
        prompts[0]
    );
    assert!(
        prompts[0].contains(&card_id),
        "first turn board snapshot should list {card_id}, got:\n{}",
        prompts[0]
    );
    assert!(
        prompts[0].contains("first turn"),
        "first turn should carry its user message, got:\n{}",
        prompts[0]
    );
    assert!(
        prompts[0].contains("BOARD_TOKEN="),
        "first turn should carry the board CLI token, got:\n{}",
        prompts[0]
    );
    assert!(
        prompts[0].contains("link_cards") && prompts[0].contains("unlink_cards"),
        "first turn should document link_cards/unlink_cards board-actions, got:\n{}",
        prompts[0]
    );
    assert!(
        prompts[0].contains("relation"),
        "first turn should document card link relation field, got:\n{}",
        prompts[0]
    );

    // Follow-up: only the new user message, no repeated system prompt and
    // no board-token rotation.
    assert!(
        prompts[1].contains("second turn"),
        "follow-up should carry the new user message, got:\n{}",
        prompts[1]
    );
    assert!(
        !prompts[1].contains("You are the board coordinator"),
        "follow-up must NOT resend the coordinator instructions, got:\n{}",
        prompts[1]
    );
    assert!(
        !prompts[1].contains("Lists/cards:"),
        "follow-up must NOT resend the board snapshot, got:\n{}",
        prompts[1]
    );
    assert!(
        !prompts[1].contains("first turn"),
        "follow-up must NOT resend the previous user message, got:\n{}",
        prompts[1]
    );
    assert!(
        !prompts[1].contains("BOARD_TOKEN="),
        "follow-up must NOT churn/resend the board CLI token, got:\n{}",
        prompts[1]
    );

    // A new coordinator session (fresh upstream session) is primed again,
    // exactly once, before its own follow-ups.
    let (status, _headers, body) = post_json(
        s.app.clone(),
        &format!("/api/projects/{}/coordinator-chat/sessions", s.project_id),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert!(
        status == StatusCode::OK || status == StatusCode::CREATED,
        "starting a new coordinator session should succeed, got status {status} body: {body}"
    );

    let (status, body) = post_chat(&s, &s.project_id, "fresh session turn").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "first turn of the new session should succeed, got status {status} body: {body}"
    );

    let prompts = fake_prompt_texts(&s.fake);
    assert_eq!(
        prompts.len(),
        3,
        "new session first turn should send exactly one more prompt, got: {prompts:?}"
    );
    assert!(
        prompts[2].contains("You are the board coordinator"),
        "a new coordinator session must be primed with the coordinator instructions, got:\n{}",
        prompts[2]
    );
    assert!(
        prompts[2].contains("fresh session turn"),
        "new session first turn should carry its user message, got:\n{}",
        prompts[2]
    );
}

// ---------------------------------------------------------------------------
// 9. frontend_hooks
// ---------------------------------------------------------------------------

#[tokio::test]
async fn frontend_hooks() {
    let s = setup().await;
    let (status, _headers, body) = get_text(s.app.clone(), "/app.js").await;
    assert_eq!(status, StatusCode::OK, "GET /app.js should succeed");
    assert!(
        body.contains("/coordinator-chat"),
        "app.js should reference /coordinator-chat"
    );
    assert!(
        body.contains("Coordinator Chat"),
        "app.js should contain \"Coordinator Chat\""
    );
    let _ = (&s.root, &s.dir);
}

// ---------------------------------------------------------------------------
// 10. create_agent board-action
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_create_agent_action_is_refused_and_writes_no_file() {
    let s = setup().await;
    let agent_file = s.dir.join(".opencode").join("agents").join("chat-coder.md");

    // The create_agent board-action is removed: agents are defined by
    // .opencode/agents/*.md files the board must never write.
    for payload in [
        json!([{
            "op": "create_agent",
            "slug": "chat-coder",
            "description": "first pass",
            "mode": "subagent",
            "model": "opencode-go/deepseek-v4.1-flash#high",
            "system": "Be nice."
        }]),
        json!([{ "op": "create_agent", "slug": "chat-coder", "description": "second pass", "overwrite": true }]),
        json!([{ "op": "create_agent", "slug": "Bad Slug!" }]),
    ] {
        queue_replies(
            &s.fake,
            vec![reply_with_actions("Tried to create an agent.", payload)],
        );
        let (status, body) = post_chat(&s, &s.project_id, "create chat-coder").await;
        assert_eq!(
            status,
            StatusCode::OK,
            "coordinator-chat turn itself should succeed: {body}"
        );
        let applied = actions_applied(&body);
        assert_eq!(applied.len(), 1, "actions_applied: {applied:?}");
        assert_eq!(
            applied[0]["op"],
            json!("create_agent"),
            "applied: {applied:?}"
        );
        assert_eq!(applied[0]["status"], json!("error"), "applied: {applied:?}");
        let error = applied[0]["error"].as_str().unwrap_or_default();
        assert!(
            error.contains(".opencode/agents"),
            "refusal should point at the agent files: {applied:?}"
        );
        assert!(
            !agent_file.exists(),
            "board actions must never write an agent file"
        );
    }

    let (status, _h, listing) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/agents", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "list agents: {listing}");
    assert!(
        listing["agents"]
            .as_array()
            .expect("agents array")
            .is_empty(),
        "refused create_agent must not add agents: {listing}"
    );

    // The coordinator prompt must no longer advertise the create op.
    let prompts = fake_prompt_texts(&s.fake);
    assert!(
        prompts
            .iter()
            .all(|prompt| !prompt.contains("create_agent{")),
        "coordinator prompt must not offer create_agent: {prompts:?}"
    );
}

// ---------------------------------------------------------------------------
// Coordinator add_comment delivery to a live card session
// ---------------------------------------------------------------------------

#[tokio::test]
async fn coordinator_add_comment_delivers_to_in_progress_session() {
    let s = setup().await;
    let card = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Running work",
        "Already going",
    )
    .await;
    let card_id = id_of(&card, "card");

    // Put the card in progress with a live session, as dispatch would.
    let board = get_board_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    let in_progress_id = list_by_kind(&board, "in_progress")["id"]
        .as_str()
        .expect("in_progress list id")
        .to_owned();
    let pool = sqlx::SqlitePool::connect(&s.db_url)
        .await
        .expect("pool should connect");
    sqlx::query("UPDATE cards SET list_id = ?, session_id = 'ses_card_1' WHERE id = ?")
        .bind(&in_progress_id)
        .bind(&card_id)
        .execute(&pool)
        .await
        .expect("card should be placed in progress with a session");
    pool.close().await;

    // No explicit flag: an in-progress card with a session gets the comment.
    // Explicit send_to_agent:true delivers too; explicit false stays unsent.
    let reply = reply_with_actions(
        "Noted.",
        json!([
            { "op": "add_comment", "card_id": card_id, "body": "auto scope update" },
            { "op": "add_comment", "card_id": card_id, "body": "explicit scope update", "send_to_agent": true },
            { "op": "add_comment", "card_id": card_id, "body": "human only note", "send_to_agent": false },
        ]),
    );
    queue_replies(&s.fake, vec![reply]);

    let (status, body) = post_chat(&s, &s.project_id, "Update the running card").await;
    assert_eq!(status, StatusCode::OK, "chat should succeed, body: {body}");
    let applied = actions_applied(&body);
    assert_eq!(applied.len(), 3, "actions_applied: {applied:?}");
    for entry in applied {
        assert_eq!(entry["status"], json!("ok"), "entry: {entry}, body: {body}");
    }
    assert_eq!(
        applied[0]["sent_to_agent"],
        json!(true),
        "auto-sent entry: {applied:?}"
    );
    assert_eq!(
        applied[1]["sent_to_agent"],
        json!(true),
        "explicit entry: {applied:?}"
    );
    assert_eq!(
        applied[2]["sent_to_agent"],
        json!(false),
        "human-only entry: {applied:?}"
    );

    let comments = list_comments_ok(&s, &card_id).await;
    let by_body = |needle: &str| {
        comments
            .iter()
            .find(|c| c["body"].as_str() == Some(needle))
            .unwrap_or_else(|| panic!("comment {needle:?} should exist, got: {comments:?}"))
    };
    for needle in ["auto scope update", "explicit scope update"] {
        let comment = by_body(needle);
        assert_eq!(comment["sent_to_agent"], json!(true), "{needle}: {comment}");
        assert!(
            comment["sent_at"].as_str().is_some_and(|v| !v.is_empty()),
            "{needle} should have sent_at, got: {comment}"
        );
    }
    let human_only = by_body("human only note");
    assert_eq!(human_only["sent_to_agent"], json!(false), "{human_only}");
    assert!(human_only["sent_at"].is_null(), "{human_only}");

    // Both delivered comments reached the card session prompt, with the
    // author attribution and fresh board CLI token context.
    let prompts = fake_prompt_texts(&s.fake);
    for needle in ["auto scope update", "explicit scope update"] {
        let prompt = prompts
            .iter()
            .find(|p| p.contains(needle))
            .unwrap_or_else(|| {
                panic!("card session should have been prompted with {needle:?}, got: {prompts:?}")
            });
        assert!(
            prompt.contains("Card comment from Coordinator:"),
            "prompt should attribute the comment to Coordinator, got: {prompt}"
        );
        assert!(
            prompt.contains("BOARD_TOKEN=") && prompt.contains(&card_id),
            "prompt should carry board CLI context for the card, got: {prompt}"
        );
    }
    assert!(
        !prompts.iter().any(|p| p.contains("human only note")),
        "explicitly unsent comment must not be prompted, got: {prompts:?}"
    );
}

// ---------------------------------------------------------------------------
// 11. update_project_settings board-action
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_updates_project_settings_and_they_persist_in_coordinator_context() {
    let s = setup().await;
    let reply = reply_with_actions(
        "Updated the project settings.",
        json!([{
            "op": "update_project_settings",
            "ticket_start": {
                "worktree": "opencode",
                "branch": "ticket",
                "branch_template": "feature/{card_id8}",
                "prompt": "commit",
                "auto_finalize": "commit",
                "pre_worktree_command": "  echo prep\nnpm ci  "
            },
            "landing": {
                "strategy": "rebase-ff",
                "test_commands": ["cargo test --test landing"],
                "conflict_policy": "union for additive changes",
                "require_clean_worktree": false
            }
        }]),
    );
    queue_replies(&s.fake, vec![reply]);

    let (status, body) = post_chat(&s, &s.project_id, "Configure this project's workflow").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should succeed, got status {status} body: {body}"
    );
    let applied = actions_applied(&body);
    assert_eq!(applied.len(), 1, "actions_applied: {applied:?}");
    assert_eq!(applied[0]["op"], json!("update_project_settings"));
    assert_eq!(applied[0]["status"], json!("ok"), "applied: {applied:?}");
    assert_eq!(
        applied[0]["ticket_start"]["branch"],
        json!("ticket"),
        "action result should expose saved settings: {applied:?}"
    );
    assert_eq!(
        applied[0]["ticket_start"]["pre_worktree_command"],
        json!("echo prep\nnpm ci"),
        "action result should expose saved pre_worktree_command: {applied:?}"
    );

    // Persisted via the project settings API.
    let (status, _h, settings) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/settings", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "GET settings: {settings}");
    assert_eq!(settings["ticket_start"]["branch"], json!("ticket"));
    assert_eq!(
        settings["ticket_start"]["branch_template"],
        json!("feature/{card_id8}")
    );
    assert_eq!(settings["ticket_start"]["prompt"], json!("commit"));
    assert_eq!(settings["ticket_start"]["auto_finalize"], json!("commit"));
    assert_eq!(
        settings["ticket_start"]["pre_worktree_command"],
        json!("echo prep\nnpm ci"),
        "coordinator update_project_settings must persist pre_worktree_command: {settings}"
    );
    assert_eq!(settings["landing"]["strategy"], json!("rebase-ff"));
    assert_eq!(
        settings["landing"]["test_commands"],
        json!(["cargo test --test landing"])
    );
    assert_eq!(settings["landing"]["require_clean_worktree"], json!(false));

    // First-turn priming advertises the op and includes current settings.
    let prompts = fake_prompt_texts(&s.fake);
    let first = prompts.first().cloned().unwrap_or_default();
    assert!(
        first.contains("update_project_settings{"),
        "coordinator prompt should advertise update_project_settings: {first}"
    );
}

#[tokio::test]
async fn coordinator_prompt_advertises_post_landing_agent_settings() {
    let s = setup().await;
    queue_replies(&s.fake, vec!["All set.".to_owned()]);

    let (status, body) = post_chat(&s, &s.project_id, "Show me the settings options").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should succeed, got status {status} body: {body}"
    );

    // Scope the assertion to the update_project_settings schema/description
    // segment of the first-turn priming prompt (from the op advertisement
    // up to the Project: context that follows it). The Project settings
    // snapshot JSON later in the prompt may already carry stored values;
    // what must be advertised there is that the coordinator can *set*
    // `landing.post_landing_prompt` / `landing.post_landing_session` via
    // update_project_settings.
    let prompts = fake_prompt_texts(&s.fake);
    let first = prompts.first().cloned().unwrap_or_default();
    let start = first.find("update_project_settings{").unwrap_or_else(|| {
        panic!("coordinator prompt should advertise update_project_settings: {first}")
    });
    let end = first[start..]
        .find("\nProject:")
        .map(|offset| start + offset)
        .unwrap_or(first.len());
    let schema = &first[start..end];
    let missing: Vec<&str> = ["post_landing_prompt", "post_landing_session"]
        .iter()
        .copied()
        .filter(|needle| !schema.contains(needle))
        .collect();
    assert!(
        missing.is_empty(),
        "coordinator update_project_settings schema should advertise the \
         post-landing agent fields; missing from the schema segment: {missing:?} \
         (schema segment: {schema})"
    );
}

#[tokio::test]
async fn chat_update_landing_settings_alias_persists_without_file_edits() {
    let s = setup().await;
    queue_replies(
        &s.fake,
        vec![
            reply_with_actions(
                "Primed.",
                json!([{ "op": "update_landing_settings", "strategy": "squash", "test_commands": ["true"] }]),
            ),
            "All set.".to_owned(),
        ],
    );
    let (status, body) = post_chat(&s, &s.project_id, "Use squash landing").await;
    assert_eq!(status, StatusCode::OK, "first chat: {body}");
    let applied = actions_applied(&body);
    assert_eq!(applied[0]["status"], json!("ok"), "applied: {applied:?}");
    assert_eq!(applied[0]["landing"]["strategy"], json!("squash"));
    let (status, body2) = post_chat(&s, &s.project_id, "Anything else?").await;
    assert_eq!(status, StatusCode::OK, "second chat: {body2}");

    let (status, _h, settings) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/settings", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "GET settings: {settings}");
    assert_eq!(settings["landing"]["strategy"], json!("squash"));
    assert_eq!(settings["landing"]["test_commands"], json!(["true"]));
    // Existing file-based guidance was not required/edited.
    assert!(
        !s.dir.join(".opencode").join("landing.md").exists(),
        "coordinator settings updates must persist in board storage, not write files"
    );
}

#[tokio::test]
async fn chat_update_review_settings_alias_and_context() {
    let s = setup().await;
    queue_replies(
        &s.fake,
        vec![
            reply_with_actions(
                "Configured review workflow.",
                json!([{
                    "op": "update_review_settings",
                    "mode": "hybrid",
                    "reviewer_agent": "reviewer",
                    "reviewer_provider_id": "anthropic",
                    "reviewer_model": "claude-sonnet-5",
                    "on_request_changes": "human",
                    "max_rounds": 2,
                    "auto_approve": false
                }]),
            ),
            "Noted.".to_owned(),
        ],
    );
    let (status, body) = post_chat(&s, &s.project_id, "Use hybrid review").await;
    assert_eq!(status, StatusCode::OK, "first chat: {body}");
    let applied = actions_applied(&body);
    assert_eq!(applied[0]["status"], json!("ok"), "applied: {applied:?}");
    assert_eq!(applied[0]["review"]["mode"], json!("hybrid"));
    assert_eq!(applied[0]["review"]["reviewer_agent"], json!("reviewer"));
    assert_eq!(applied[0]["review"]["max_rounds"], json!(2));
    assert_eq!(applied[0]["review"]["auto_approve"], json!(false));

    // First-turn priming advertises review settings and the op.
    let prompts = fake_prompt_texts(&s.fake);
    let first = prompts.first().cloned().unwrap_or_default();
    assert!(
        first.contains("update_project_settings{") && first.contains("review?:"),
        "coordinator prompt advertises review settings: {first}"
    );
    let first_compact: String = first.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(
        first.contains("Project settings:")
            && first_compact.contains("\"review\":{")
            && first_compact.contains("\"mode\":\"human\""),
        "coordinator context includes current review settings inside the single \
         Project settings block: {first}"
    );
    assert!(
        !first.contains("Review workflow settings:"),
        "coordinator context must not duplicate review settings under a separate \
         'Review workflow settings:' key: {first}"
    );

    let (status, _h, settings) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/settings", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "GET settings: {settings}");
    assert_eq!(settings["review"]["mode"], json!("hybrid"));
    assert_eq!(settings["review"]["reviewer_agent"], json!("reviewer"));
    assert_eq!(
        settings["review"]["reviewer_provider_id"],
        json!("anthropic")
    );
    assert_eq!(
        settings["review"]["reviewer_model"],
        json!("claude-sonnet-5")
    );
    assert_eq!(settings["review"]["on_request_changes"], json!("human"));
    assert_eq!(settings["review"]["max_rounds"], json!(2));
    assert_eq!(settings["review"]["auto_approve"], json!(false));
}

// ---------------------------------------------------------------------------
// Per-project default agent via coordinator (slice 1: action + context)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn project_default_agent_coordinator_action_persists_and_context_includes_default() {
    let s = setup().await;
    let agent_id = create_fast_coder(&s).await;

    queue_replies(
        &s.fake,
        vec![reply_with_actions(
            "Set the default agent.",
            json!([{
                "op": "update_project_settings",
                "ticket_start": { "default_agent": "fast-coder" }
            }]),
        )],
    );
    let (status, body) = post_chat(
        &s,
        &s.project_id,
        "Make fast-coder the default agent for new cards",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should succeed, got status {status} body: {body}"
    );
    let applied = actions_applied(&body);
    assert_eq!(applied.len(), 1, "actions_applied: {applied:?}");
    assert_eq!(applied[0]["op"], json!("update_project_settings"));
    assert_eq!(
        applied[0]["status"],
        json!("ok"),
        "update_project_settings with a known default_agent should succeed, got: {applied:?} body: {body}"
    );
    assert_eq!(
        applied[0]["ticket_start"]["default_agent"],
        json!("fast-coder"),
        "action result should return the persisted default_agent, got: {applied:?}"
    );

    // Persisted via the project settings API.
    let (status, _h, settings) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/settings", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "GET settings: {settings}");
    assert_eq!(
        settings["ticket_start"]["default_agent"],
        json!("fast-coder"),
        "coordinator-set default_agent should persist, got: {settings}"
    );

    // First-turn priming advertises default_agent in the
    // update_project_settings schema and snapshots the then-current
    // default (build).
    let prompts = fake_prompt_texts(&s.fake);
    let first = prompts.first().cloned().unwrap_or_default();
    assert!(
        first.contains("update_project_settings{"),
        "coordinator prompt should advertise update_project_settings: {first}"
    );
    assert!(
        first.contains("default_agent"),
        "coordinator priming schema should advertise default_agent in update_project_settings: {first}"
    );
    let first_compact: String = first.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(
        first_compact.contains("\"default_agent\":\"build\""),
        "priming snapshot should include current default_agent=build, got: {first}"
    );

    // A later turn's context includes the now-current default_agent.
    queue_replies(&s.fake, vec!["All set.".to_owned()]);
    let (status, body2) = post_chat(&s, &s.project_id, "Thanks").await;
    assert_eq!(status, StatusCode::OK, "second chat: {body2}");
    let prompts = fake_prompt_texts(&s.fake);
    let second = prompts.get(1).cloned().unwrap_or_default();
    let second_compact: String = second.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(
        second_compact.contains("\"default_agent\":\"fast-coder\"")
            || second_compact.contains(&format!("\"default_agent\":\"{agent_id}\"")),
        "coordinator context on a later turn should include current default_agent (fast-coder slug or its id {agent_id}), got: {second}"
    );

    // Flat top-level alias via the coordinator; built-in build accepted.
    queue_replies(
        &s.fake,
        vec![reply_with_actions(
            "Reset the default agent to build.",
            json!([{ "op": "update_project_settings", "default_agent": "build" }]),
        )],
    );
    let (status, body3) =
        post_chat(&s, &s.project_id, "Use the built-in build agent by default").await;
    assert_eq!(status, StatusCode::OK, "third chat: {body3}");
    let applied = actions_applied(&body3);
    assert_eq!(applied.len(), 1, "actions_applied: {applied:?}");
    assert_eq!(
        applied[0]["status"],
        json!("ok"),
        "flat default_agent alias should succeed, got: {applied:?}"
    );
    assert_eq!(
        applied[0]["ticket_start"]["default_agent"],
        json!("build"),
        "flat default_agent alias should persist build in the action result, got: {applied:?}"
    );
    let (status, _h, settings) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/settings", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "GET settings: {settings}");
    assert_eq!(
        settings["ticket_start"]["default_agent"],
        json!("build"),
        "flat default_agent alias should persist build, got: {settings}"
    );
}

#[tokio::test]
async fn project_default_agent_coordinator_action_rejects_unknown_agent() {
    let s = setup().await;
    let _agent_id = create_fast_coder(&s).await;

    queue_replies(
        &s.fake,
        vec![reply_with_actions(
            "Trying.",
            json!([{
                "op": "update_project_settings",
                "ticket_start": { "default_agent": "no-such-agent" }
            }]),
        )],
    );
    let (status, body) = post_chat(&s, &s.project_id, "Make no-such-agent the default agent").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should still succeed, got status {status} body: {body}"
    );
    let applied = actions_applied(&body);
    assert_eq!(applied.len(), 1, "actions_applied: {applied:?}");
    assert_eq!(applied[0]["op"], json!("update_project_settings"));
    assert_eq!(
        applied[0]["status"],
        json!("error"),
        "unknown default_agent via coordinator should be an action error, got: {applied:?} body: {body}"
    );
    let error = applied[0]["error"].as_str().unwrap_or_else(|| {
        panic!(
            "error action should carry a string error, got: {}",
            applied[0]
        )
    });
    let lower = error.to_ascii_lowercase();
    assert!(
        lower.contains("unknown"),
        "coordinator error for unknown default_agent should mention unknown, got: {error:?} applied: {applied:?}"
    );
    assert!(
        lower.contains("agent"),
        "coordinator error for unknown default_agent should mention the agent, got: {error:?} applied: {applied:?}"
    );

    // Flat alias with an unknown agent is likewise an action error.
    queue_replies(
        &s.fake,
        vec![reply_with_actions(
            "Trying the alias.",
            json!([{ "op": "update_project_settings", "default_agent": "missing-agent" }]),
        )],
    );
    let (status, body2) =
        post_chat(&s, &s.project_id, "Make missing-agent the default agent").await;
    assert_eq!(status, StatusCode::OK, "second chat: {body2}");
    let applied = actions_applied(&body2);
    assert_eq!(applied.len(), 1, "actions_applied: {applied:?}");
    assert_eq!(
        applied[0]["status"],
        json!("error"),
        "unknown flat default_agent via coordinator should be an action error, got: {applied:?}"
    );
    let error2 = applied[0]["error"].as_str().unwrap_or_else(|| {
        panic!(
            "error action should carry a string error, got: {}",
            applied[0]
        )
    });
    assert!(
        error2.to_ascii_lowercase().contains("unknown"),
        "coordinator error for unknown flat default_agent should mention unknown, got: {error2:?}"
    );

    // Rejected values must not persist; the default remains build.
    let (status, _h, settings) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/settings", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "GET settings: {settings}");
    assert_eq!(
        settings["ticket_start"]["default_agent"],
        json!("build"),
        "rejected unknown default_agent must not persist, got: {settings}"
    );
}

// ---------------------------------------------------------------------------
// Per-project default agent on coordinator create_card (slice 2)
// ---------------------------------------------------------------------------

async fn coordinator_create_card_and_fetch(s: &Setup, message: &str, action: Value) -> Value {
    queue_replies(
        &s.fake,
        vec![reply_with_actions("Created.", json!([action]))],
    );
    let (status, body) = post_chat(s, &s.project_id, message).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should succeed, got status {status} body: {body}"
    );
    let applied = actions_applied(&body);
    assert_eq!(
        applied.len(),
        1,
        "actions_applied: {applied:?} body: {body}"
    );
    assert_eq!(
        applied[0]["op"],
        json!("create_card"),
        "applied: {applied:?}"
    );
    assert_eq!(
        applied[0]["status"],
        json!("ok"),
        "create_card action should succeed, got: {applied:?} body: {body}"
    );
    let card_id = applied[0]["card_id"].as_str().unwrap_or_else(|| {
        panic!(
            "create_card result should carry a card_id, got: {}",
            applied[0]
        )
    });
    fetch_card_ok(s.app.clone(), &s.cookie, card_id).await
}

#[tokio::test]
async fn create_card_action_applies_default_agent_and_respects_explicit_pin() {
    let s = setup().await;
    let fast_id = create_fast_coder(&s).await;

    // No project default override and no pinned agent in the action:
    // the created card pins the built-in build sentinel.
    let fetched = coordinator_create_card_and_fetch(
        &s,
        "Create a card",
        json!({ "op": "create_card", "title": "Coordinator default build card", "list_kind": "backlog" }),
    )
    .await;
    assert_eq!(
        fetched["pinned_agent_id"],
        json!("build"),
        "coordinator create_card without pinned should pin built-in build when no project default is configured, got: {fetched}"
    );

    // An explicit custom pinned agent id in the action is stored as supplied.
    let fetched = coordinator_create_card_and_fetch(
        &s,
        "Create a pinned card",
        json!({ "op": "create_card", "title": "Coordinator explicit fast card", "list_kind": "backlog", "pinned_agent_id": fast_id }),
    )
    .await;
    assert_eq!(
        fetched["pinned_agent_id"],
        json!(fast_id),
        "coordinator create_card with explicit pinned_agent_id should store that agent id, got: {fetched}"
    );

    // Configure fast-coder as the project default (by slug) via the
    // settings API, then an action without a pin resolves to its DB id.
    let (status, _h, settings) = request_json(
        s.app.clone(),
        "PUT",
        &format!("/api/projects/{}/settings", s.project_id),
        Some(&s.cookie),
        Some(&json!({"ticket_start": {"default_agent": "fast-coder"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "PUT settings: {settings}");
    let fetched = coordinator_create_card_and_fetch(
        &s,
        "Create another card",
        json!({ "op": "create_card", "title": "Coordinator project default card", "list_kind": "backlog" }),
    )
    .await;
    assert_eq!(
        fetched["pinned_agent_id"],
        json!(fast_id),
        "coordinator create_card without pinned should pin the project default agent id, got: {fetched}"
    );

    // Explicit null in the action leaves the card unassigned.
    let fetched = coordinator_create_card_and_fetch(
        &s,
        "Create an unassigned card",
        json!({ "op": "create_card", "title": "Coordinator unassigned card", "list_kind": "backlog", "pinned_agent_id": null }),
    )
    .await;
    assert!(
        fetched["pinned_agent_id"].is_null(),
        "coordinator create_card with explicit pinned_agent_id null should stay unassigned, got: {fetched}"
    );

    // Explicit build in the action overrides the project default.
    let fetched = coordinator_create_card_and_fetch(
        &s,
        "Create a build card",
        json!({ "op": "create_card", "title": "Coordinator build card", "list_kind": "backlog", "pinned_agent_id": "build" }),
    )
    .await;
    assert_eq!(
        fetched["pinned_agent_id"],
        json!("build"),
        "coordinator create_card with explicit pinned_agent_id=build should pin build, got: {fetched}"
    );
}

#[tokio::test]
async fn coordinator_prompt_advertises_send_to_agent_on_failure() {
    let s = setup().await;
    queue_replies(&s.fake, vec!["All set.".to_owned()]);

    let (status, body) = post_chat(&s, &s.project_id, "Show me the settings options").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should succeed, got status {status} body: {body}"
    );

    // Scope to the update_project_settings schema segment so a settings
    // snapshot elsewhere in the prompt cannot satisfy this accidentally.
    let prompts = fake_prompt_texts(&s.fake);
    let first = prompts.first().cloned().unwrap_or_default();
    let start = first.find("update_project_settings{").unwrap_or_else(|| {
        panic!("coordinator prompt should advertise update_project_settings: {first}")
    });
    let end = first[start..]
        .find("\nProject:")
        .map(|offset| start + offset)
        .unwrap_or(first.len());
    let schema = &first[start..end];
    assert!(
        schema.contains("send_to_agent_on_failure"),
        "coordinator update_project_settings schema should advertise \
         landing.send_to_agent_on_failure (auto-send landing failures to the \
         card agent, default off); missing from schema segment: {schema}"
    );
}

#[tokio::test]
async fn chat_update_project_settings_persists_max_in_progress_and_advertises_it() {
    let s = setup().await;
    queue_replies(
        &s.fake,
        vec![
            reply_with_actions(
                "Configured the project-wide In Progress cap.",
                json!([{
                    "op": "update_project_settings",
                    "ticket_start": { "max_in_progress": 1 }
                }]),
            ),
            "Noted.".to_owned(),
        ],
    );

    let (status, body) =
        post_chat(&s, &s.project_id, "Only one ticket in progress at a time").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should succeed: {body}"
    );
    let applied = actions_applied(&body);
    assert_eq!(applied.len(), 1, "actions_applied: {applied:?}");
    assert_eq!(applied[0]["op"], json!("update_project_settings"));
    assert_eq!(applied[0]["status"], json!("ok"), "applied: {applied:?}");
    assert_eq!(
        applied[0]["ticket_start"]["max_in_progress"],
        json!(1),
        "update_project_settings action result should expose max_in_progress: {applied:?}"
    );

    // First-turn priming prompt advertises the new update_project_settings key.
    let prompts = fake_prompt_texts(&s.fake);
    let first = prompts.first().cloned().unwrap_or_default();
    let start = first.find("update_project_settings{").unwrap_or_else(|| {
        panic!("coordinator prompt should advertise update_project_settings: {first}")
    });
    let end = first[start..]
        .find("\nProject:")
        .map(|offset| start + offset)
        .unwrap_or(first.len());
    let schema = &first[start..end];
    assert!(
        schema.contains("max_in_progress"),
        "coordinator update_project_settings schema should advertise \
         ticket_start.max_in_progress (project-wide In Progress dispatch cap); \
         missing from schema segment: {schema}"
    );

    // Persisted via the settings API.
    let (status, _h, settings) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/settings", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "GET settings: {settings}");
    assert_eq!(
        settings["ticket_start"]["max_in_progress"],
        json!(1),
        "coordinator update_project_settings must persist max_in_progress: {settings}"
    );

    // The next coordinator turn's context includes the persisted cap.
    let (status, body2) = post_chat(&s, &s.project_id, "Confirm the cap").await;
    assert_eq!(status, StatusCode::OK, "second chat: {body2}");
    let prompts = fake_prompt_texts(&s.fake);
    let second = prompts.get(1).cloned().unwrap_or_default();
    let second_compact: String = second.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(
        second.contains("Project settings:") && second_compact.contains("\"max_in_progress\":1"),
        "coordinator context should include the persisted max_in_progress cap \
         inside the Project settings block: {second}"
    );
}
