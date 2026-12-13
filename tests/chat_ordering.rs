//! RED-phase tests: coordinator-chat replies when OpenCode returns
//! messages NEWEST-FIRST.
//!
//! Live bug: real OpenCode `GET /api/session/{id}/message` returns
//! messages sorted DESCENDING by `time.created` (newest first).
//! `post_coordinator_chat` polls `extract_assistant_texts` and takes
//! `texts[baseline..]` assuming chronological (ascending) order, so
//! every reply after prior history is the OLDEST assistant text —
//! the user sees identical stale "Board status..." replies.
//!
//! Contract under test (future fix):
//! - `extract_assistant_texts` sorts items by `time.created` ascending
//!   when timestamps are present (keeping the original order when
//!   absent, for legacy fakes without timestamps), so `texts[baseline..]`
//!   yields the newly appended reply.
//! - POST /api/projects/{id}/coordinator-chat {message} -> 200
//!   {reply, actions_applied, session_id} where `reply` is the NEWEST
//!   assistant text, board-actions in it are applied.
//!
//! Fake OpenCode (coordinator_chat pattern, REAL shapes, DESCENDING
//! order — cf. tests/chat_real_shapes.rs):
//! - `POST /api/session {location:{directory}}` ->
//!   `{"data":{"id":"chat_ses_N"}}` (counter).
//! - `POST /api/session/{id}/agent` -> 200 `{}`.
//! - `POST /api/session/{id}/prompt {text}` -> records prompt, appends
//!   a user item at the next timestamp (t=3000, 5000, ...) and pops a
//!   queued reply as an assistant item at the following timestamp
//!   (t=4000, 6000, ...); 200 `{"data":{}}`.
//! - `GET /api/session/{id}/message` -> `{"data":[...]}` sorted
//!   DESCENDING by `time.created` (newest first), where
//!   user items = `{"type":"user","time":{"created":N},"text":"..."}`
//!   and assistant items = `{"type":"assistant","time":{"created":N},
//!   "agent":"build","model":{...},
//!   "content":[{"type":"text","text":"..."}]}`.
//! - The session is pre-populated BEFORE the test chat with a prior
//!   exchange: user at t=1000, assistant ("Board status ...") at t=2000.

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
const PRIOR_USER_TEXT: &str = "what is the board status?";
const PRIOR_ASSISTANT_TEXT: &str = "Board status — 8 cards total\n- **Backlog:** 1";

// ---------------------------------------------------------------------------
// Temp dirs / DB (mirroring tests/coordinator_chat.rs)
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-chat-ordering-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-chat-ordering-root-{}",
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
// FAKE OpenCode server (real shapes, NEWEST-FIRST message listing)
// ---------------------------------------------------------------------------

struct FakeState {
    /// Queued assistant replies, popped front on each successful prompt.
    replies: VecDeque<String>,
    /// (kind, time.created, text) messages in the fake session.
    /// kind is "user" or "assistant"; serialized as `type` (never `role`).
    /// Stored in append (chronological) order; GET serializes DESCENDING.
    messages: Vec<(String, i64, String)>,
    /// Timestamp assigned to the next appended message, +1000 per append.
    /// After seeding the prior exchange (t=1000/2000) this is 3000, so
    /// a prompt appends user t=3000 + assistant reply t=4000.
    next_created: i64,
    session_counter: usize,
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
    _body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mut st = state.lock().expect("fake state lock");
    st.session_counter += 1;
    let n = st.session_counter;
    Ok(Json(json!({ "data": { "id": format!("chat_ses_{n}") } })))
}

async fn fake_session_agent(
    State(_state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
    _body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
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
    let user_created = st.next_created;
    st.next_created += 1000;
    st.messages.push(("user".to_owned(), user_created, text));
    if let Some(reply) = st.replies.pop_front() {
        let assistant_created = st.next_created;
        st.next_created += 1000;
        st.messages
            .push(("assistant".to_owned(), assistant_created, reply));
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
    // Real OpenCode lists messages NEWEST-FIRST (descending time.created).
    let mut items: Vec<&(String, i64, String)> = st.messages.iter().collect();
    items.sort_by(|a, b| b.1.cmp(&a.1));
    let data: Vec<Value> = items
        .iter()
        .map(|(kind, created, text)| {
            if kind == "assistant" {
                json!({
                    "id": format!("msg_a{created}"),
                    "type": "assistant",
                    "agent": "build",
                    "model": {
                        "id": "muse-ember-1.1-free",
                        "providerID": "opencode",
                        "variant": "high",
                    },
                    "time": { "created": created },
                    "content": [{ "type": "text", "text": text }],
                })
            } else {
                json!({
                    "id": format!("msg_u{created}"),
                    "type": "user",
                    "time": { "created": created },
                    "text": text,
                })
            }
        })
        .collect();
    Ok(Json(json!({ "data": data })))
}

async fn spawn_fake_opencode() -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        replies: VecDeque::new(),
        messages: Vec::new(),
        next_created: 3000,
        session_counter: 0,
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

/// Pre-populate the fake session with a prior exchange BEFORE the test
/// chat: user at t=1000, assistant "Board status ..." at t=2000.
fn seed_prior_exchange(fake: &Arc<Mutex<FakeState>>) {
    let mut st = fake.lock().expect("fake state lock");
    st.messages = vec![
        ("user".to_owned(), 1000, PRIOR_USER_TEXT.to_owned()),
        (
            "assistant".to_owned(),
            2000,
            PRIOR_ASSISTANT_TEXT.to_owned(),
        ),
    ];
    st.next_created = 3000;
}

// ---------------------------------------------------------------------------
// App helpers (mirroring tests/coordinator_chat.rs)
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

struct Setup {
    app: Router,
    cookie: String,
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
    // chat_reply_timeout_secs keeps the for_test default (60s); the fake
    // answers immediately, so no polling wait is expected.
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

    let _ = (&root, &dir);
    Setup {
        app,
        cookie,
        project_id,
        fake,
    }
}

// ---------------------------------------------------------------------------
// Board / card helpers (mirroring tests/coordinator_chat.rs)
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

fn find_card_in_kind(board: &Value, kind: &str, card_id: &str) -> Option<Value> {
    cards_in_kind(board, kind)
        .into_iter()
        .find(|card| card["id"].as_str() == Some(card_id))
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

// ---------------------------------------------------------------------------
// Coordinator-chat helper
// ---------------------------------------------------------------------------

async fn post_chat(
    s: &Setup,
    project_id: &str,
    message: &str,
) -> (StatusCode, Value) {
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/coordinator-chat"),
        &json!({ "message": message }),
        Some(&s.cookie),
    )
    .await;
    (status, body)
}

fn reply_of(body: &Value) -> String {
    body["reply"]
        .as_str()
        .unwrap_or_else(|| panic!("response should have a string reply, got: {body}"))
        .to_owned()
}

fn actions_applied(body: &Value) -> &Vec<Value> {
    body["actions_applied"]
        .as_array()
        .unwrap_or_else(|| panic!("actions_applied should be an array, got: {body}"))
}

// ---------------------------------------------------------------------------
// 1. chat_reply_is_newest_not_oldest
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_reply_is_newest_not_oldest() {
    let s = setup().await;

    // Seed a backlog card for the queued reply to move.
    let card = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Move me please",
        "seed card in backlog",
    )
    .await;
    let card_id = id_of(&card, "seed card");
    let board = get_board_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    let _seeded = find_card_in_kind(&board, "backlog", &card_id)
        .unwrap_or_else(|| panic!("seed card should start in backlog, board: {board}"));

    // Prior exchange already in the (upstream) session before this chat:
    // user t=1000, assistant "Board status ..." t=2000. The prompt will
    // append user t=3000 + the queued reply t=4000, listed newest-first.
    seed_prior_exchange(&s.fake);

    let reply = format!(
        "Moved it to Ready.\n```board-actions\n{{\"actions\":[{{\"op\":\"move_card\",\"card_id\":\"{card_id}\",\"to\":\"ready\"}}]}}\n```"
    );
    queue_replies(&s.fake, vec![reply]);

    let (status, body) = post_chat(&s, &s.project_id, "move the ticket to ready").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should succeed, got status {status} body: {body}"
    );

    let reply = reply_of(&body);
    assert!(
        reply.contains("Moved it to Ready"),
        "reply should be the NEWEST assistant text containing \"Moved it to Ready\", got: {reply} (body: {body})"
    );
    assert!(
        !reply.contains("Board status"),
        "reply must NOT be the OLDEST (stale prior) assistant text, got: {reply} (body: {body})"
    );

    let applied = actions_applied(&body);
    assert_eq!(
        applied.len(),
        1,
        "actions_applied should have exactly the move_card entry, got: {applied:?} body: {body}"
    );
    assert_eq!(applied[0]["op"], json!("move_card"), "body: {body}");
    assert_eq!(applied[0]["status"], json!("ok"), "body: {body}");

    // Card now in ready list.
    let board = get_board_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    let _moved = find_card_in_kind(&board, "ready", &card_id).unwrap_or_else(|| {
        panic!("card {card_id} should be in ready list after chat move, board: {board}")
    });
}

// ---------------------------------------------------------------------------
// 2. chat_second_reply_also_newest
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_second_reply_also_newest() {
    let s = setup().await;

    // Prior exchange in the upstream session before either chat
    // (user t=1000, assistant "Board status ..." t=2000).
    seed_prior_exchange(&s.fake);
    queue_replies(
        &s.fake,
        vec!["first reply".to_owned(), "second reply".to_owned()],
    );

    let (status1, body1) = post_chat(&s, &s.project_id, "first question").await;
    assert_eq!(
        status1,
        StatusCode::OK,
        "first coordinator-chat should succeed, got status {status1} body: {body1}"
    );

    let (status2, body2) = post_chat(&s, &s.project_id, "second question").await;
    assert_eq!(
        status2,
        StatusCode::OK,
        "second coordinator-chat should succeed, got status {status2} body: {body2}"
    );

    let reply2 = reply_of(&body2);
    assert!(
        reply2.contains("second reply"),
        "second reply should be the NEWEST assistant text containing \"second reply\", got: {reply2} (body: {body2})"
    );
    assert_ne!(
        reply2.trim(),
        "first reply",
        "second reply must NOT be the previous assistant text, got: {reply2} (body: {body2})"
    );
    assert!(
        !reply2.trim_start().starts_with("Board status"),
        "second reply must NOT be the stale prior \"Board status...\" text, got: {reply2} (body: {body2})"
    );
    assert_eq!(
        reply2.trim(),
        "second reply",
        "second reply should be exactly the newest assistant text, got: {reply2} (body: {body2})"
    );
}
