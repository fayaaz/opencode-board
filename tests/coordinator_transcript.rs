//! RED-phase tests: coordinator chat must return the FULL multi-step reply,
//! and the chat panel must be able to render the full session transcript.
//!
//! Bug under test: `post_coordinator_chat` polling breaks on the FIRST
//! completed/stable assistant text, so a multi-step reply (status text ->
//! tool call -> follow-up text) is truncated to its first step and any
//! ```board-actions block in a later step is lost. Separately, the chat UI
//! only renders the stored reply text, not the full session transcript
//! (tool calls / reasoning) like "Jump into session" does.
//!
//! Contract under test (future implementation):
//! - Poll loop: keep polling until the chat session is NOT in
//!   `GET /api/session/active` (checked each poll; if that fetch fails, fall
//!   back to the existing completed/stable criteria so legacy fakes keep
//!   working) AND at least one new assistant text exists. The final reply is
//!   ALL new assistant texts since the pre-prompt baseline joined with "\n";
//!   board-actions are parsed from the JOINED text (the block may be in any
//!   step). Deadline semantics unchanged: deadline hit -> 504 as today.
//! - NEW `GET /api/projects/{id}/coordinator-chat/transcript` (auth):
//!   unknown project 404; no stored coordinator session 400
//!   `{"error": ...}` containing "no session"; otherwise passthrough of
//!   upstream `GET /api/session/{sid}/message` verbatim with 200; upstream
//!   failure -> 502.
//! - Frontend: `/app.js` contains "/coordinator-chat/transcript" (the
//!   single coordinator chat surface renders the full transcript via the
//!   shared `renderSessionTranscript`; the formerly duplicated
//!   `#coordinator-chat-transcript` section was removed in chat parity 6/6).
//!
//! Fake OpenCode (multi-step extension of tests/coordinator_chat_live.rs,
//! real v2 shapes, ascending `time.created`):
//! - `POST /api/session {location:{directory}}` ->
//!   `{"data":{"id":"chat_ses_N"}}`; the new session joins the active map.
//! - `POST /api/session/{id}/agent` / `.../model` -> 200 `{}`.
//! - `POST /api/session/{id}/prompt {text}` -> records the user message and
//!   flips the fake to "prompted"; 200 `{"data":{}}`. No assistant items yet.
//! - `GET /api/session/{id}/message` is driven by the POST-PROMPT poll count
//!   (the pre-prompt baseline fetch returns `[]` and is not counted):
//!   poll 1 -> + assistant1 `{type:"assistant", content:[{type:"text",
//!   text:"Checking the board."}], time:{created, completed}}`;
//!   poll 2 -> + assistant2 whose content is a completed `shell` tool part
//!   (`state:{status:"completed", input:{command:"board move <CARD> ready"}}`)
//!   plus an empty text part; poll >= 3 -> + assistant3
//!   `{type:"text", text:"Moved it to Ready.\n```board-actions\n
//!   {\"actions\":[{\"op\":\"move_card\",\"card_id\":\"<CARD>\",\"to\":\"ready\"}]}\n```"}`.
//!   When the post-prompt poll count reaches 3 the session is removed from
//!   the fake's active set (it has finished its final step).
//! - `GET /api/session/active` -> `{"data":{<sid>:{"type":"running"}}}` while
//!   the session is in the active set, `{}`-ish (empty data map) afterwards.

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

const FIRST_TEXT: &str = "Checking the board.";
const LAST_TEXT: &str = "Moved it to Ready.";

// ---------------------------------------------------------------------------
// Temp dirs / DB (mirroring tests/coordinator_chat.rs)
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-transcript-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-transcript-root-{}",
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
// FAKE OpenCode server (multi-step coordinator-chat reply, real shapes)
// ---------------------------------------------------------------------------

struct FakeState {
    /// User prompt texts appended by `POST .../prompt`, in order.
    user_messages: Vec<String>,
    /// False until the first prompt lands. The pre-prompt baseline fetch
    /// (not prompted yet) returns `[]` and does not count as a poll.
    prompted: bool,
    /// Number of `GET /api/session/{id}/message` calls AFTER the prompt.
    /// Poll 1 -> assistant1 only; poll 2 -> + assistant2 (tool call);
    /// poll >= 3 -> + assistant3 (final text + board-actions), and the
    /// session leaves the active set.
    post_prompt_polls: usize,
    /// Session ids currently reported by `GET /api/session/active`.
    active: HashSet<String>,
    session_counter: usize,
    /// Card id interpolated into the fake tool command and the
    /// board-actions block of assistant3; set by the test after seeding.
    card_id: String,
    /// When true, `GET .../message` fails with 500 (transcript 502 check).
    fail_messages: bool,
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
    _body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mut st = state.lock().expect("fake state lock");
    st.session_counter += 1;
    let id = format!("chat_ses_{}", st.session_counter);
    st.active.insert(id.clone());
    Ok(Json(json!({ "data": { "id": id } })))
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

async fn fake_session_model(
    State(_state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
    _body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!({ "data": {} })))
}

/// Appends only the user message and flips the fake to "prompted"; the
/// assistant steps are synthesized by the messages endpoint based on the
/// post-prompt poll count (multi-step fake).
async fn fake_session_prompt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    let text = serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|v| v.get("text").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default();
    let mut st = state.lock().expect("fake state lock");
    st.user_messages.push(text);
    st.prompted = true;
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

/// Multi-step transcript driven by the post-prompt poll count (see the
/// module doc). Items use real v2 shapes with `time.created` ascending.
/// The pre-prompt baseline fetch returns `[]` and is not counted.
async fn fake_session_messages(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mut st = state.lock().expect("fake state lock");
    if st.fail_messages {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "message fetch failed" })),
        ));
    }
    if !st.prompted {
        // Pre-prompt baseline fetch.
        return Ok(Json(json!({ "data": [] })));
    }
    st.post_prompt_polls += 1;
    let poll = st.post_prompt_polls;
    if poll >= 3 {
        // Final step reached: the session finishes and leaves the
        // active set.
        st.active.remove(&id);
    }

    let mut data: Vec<Value> = Vec::new();
    for (idx, user_text) in st.user_messages.iter().enumerate() {
        data.push(json!({
            "id": format!("msg_u{}", idx + 1),
            "type": "user",
            "time": { "created": 1_700_000_000_000_i64 + (idx as i64) * 1_000 },
            "text": user_text,
        }));
    }

    // Step 1 (poll >= 1): status text, already `time.completed` — this is
    // what today's poll loop breaks on, truncating the reply.
    data.push(json!({
        "id": "msg_a1",
        "type": "assistant",
        "agent": "build",
        "model": {
            "id": "muse-ember-1.1-free",
            "providerID": "opencode",
            "variant": "high",
        },
        "time": {
            "created": 1_700_000_001_000_i64,
            "completed": 1_700_000_001_500_i64,
        },
        "content": [{ "type": "text", "text": FIRST_TEXT }],
    }));

    // Step 2 (poll >= 2): a completed `shell` tool call plus an empty
    // text part (no new assistant TEXT yet).
    if poll >= 2 {
        data.push(json!({
            "id": "msg_a2",
            "type": "assistant",
            "agent": "build",
            "model": {
                "id": "muse-ember-1.1-free",
                "providerID": "opencode",
                "variant": "high",
            },
            "time": {
                "created": 1_700_000_002_000_i64,
                "completed": 1_700_000_002_500_i64,
            },
            "content": [
                {
                    "type": "tool",
                    "id": "tool_1",
                    "name": "shell",
                    "state": {
                        "status": "completed",
                        "input": { "command": format!("board move {} ready", st.card_id) },
                        "content": [{ "type": "text", "text": "moved" }],
                    },
                    "time": { "created": 1_700_000_002_100_i64 },
                },
                { "type": "text", "text": "" },
            ],
        }));
    }

    // Step 3 (poll >= 3): final text carrying the board-actions block.
    if poll >= 3 {
        let actions_block = format!(
            "```board-actions\n{{\"actions\":[{{\"op\":\"move_card\",\"card_id\":\"{}\",\"to\":\"ready\"}}]}}\n```",
            st.card_id
        );
        data.push(json!({
            "id": "msg_a3",
            "type": "assistant",
            "agent": "build",
            "model": {
                "id": "muse-ember-1.1-free",
                "providerID": "opencode",
                "variant": "high",
            },
            "time": {
                "created": 1_700_000_003_000_i64,
                "completed": 1_700_000_003_500_i64,
            },
            "content": [{ "type": "text", "text": format!("{LAST_TEXT}\n{actions_block}") }],
        }));
    }

    Ok(Json(json!({ "data": data })))
}

async fn spawn_fake_opencode() -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        user_messages: Vec::new(),
        prompted: false,
        post_prompt_polls: 0,
        active: HashSet::new(),
        session_counter: 0,
        card_id: String::new(),
        fail_messages: false,
    }));
    let app = Router::new()
        .route("/api/session", post(fake_create_session))
        .route("/api/session/active", get(fake_session_active))
        .route("/api/session/{id}/agent", post(fake_session_agent))
        .route("/api/session/{id}/model", post(fake_session_model))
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

fn set_fake_card_id(fake: &Arc<Mutex<FakeState>>, card_id: &str) {
    fake.lock().expect("fake state lock").card_id = card_id.to_owned();
}

/// Advance the fake to its final step (session finished, out of the active
/// set) regardless of how many polls the chat loop consumed. Models
/// "transcript viewed after the session finished".
fn complete_fake_reply(fake: &Arc<Mutex<FakeState>>) {
    let mut st = fake.lock().expect("fake state lock");
    if st.post_prompt_polls < 3 {
        st.post_prompt_polls = 3;
    }
    st.active.clear();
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

async fn get_text(
    app: Router,
    uri: &str,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, String) {
    let mut builder = Request::builder().method("GET").uri(uri);
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    let request = builder.body(Body::empty()).expect("request should build");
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
    project_id: String,
    fake: Arc<Mutex<FakeState>>,
}

async fn setup_with_chat_timeout(chat_reply_timeout_secs: u64) -> Setup {
    let root = temp_project_root();
    let dir = project_dir(&root, "alpha");
    let (fake_url, fake) = spawn_fake_opencode().await;

    let mut config = Config::for_test(&temp_database_url());
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    config.project_roots = vec![root.clone()];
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

    let project_id = create_project_ok(&app, &cookie, &dir, "Alpha").await;

    Setup {
        app,
        cookie,
        root,
        project_id,
        fake,
    }
}

async fn setup() -> Setup {
    setup_with_chat_timeout(10).await
}

async fn create_project_ok(app: &Router, cookie: &str, dir: &Path, name: &str) -> String {
    let (status, _h, project) = post_json(
        app.clone(),
        "/api/projects",
        &json!({ "name": name, "directory": dir.display().to_string() }),
        Some(cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create project should succeed, got: {project}"
    );
    project["id"]
        .as_str()
        .unwrap_or_else(|| panic!("project should have a string id, got: {project}"))
        .to_owned()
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

fn list_by_kind<'a>(board: &'a Value, kind: &str) -> &'a Value {
    board["lists"]
        .as_array()
        .expect("board.lists should be an array")
        .iter()
        .find(|list| list["kind"].as_str() == Some(kind))
        .unwrap_or_else(|| panic!("board should have a {kind} list, got: {board}"))
}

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

// ---------------------------------------------------------------------------
// Coordinator-chat helpers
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

fn actions_applied(body: &Value) -> &Vec<Value> {
    body["actions_applied"]
        .as_array()
        .unwrap_or_else(|| panic!("actions_applied should be an array, got: {body}"))
}

/// Seed a backlog card, point the fake's tool command / actions block at
/// it, and drive one multi-step coordinator chat ("move it"). Returns the
/// seeded card id and the chat response body (status asserted 200 here is
/// deliberately NOT done: callers assert what they need).
async fn seed_card_and_chat(s: &Setup) -> (String, StatusCode, Value) {
    let card = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Move me please",
        "seeded in backlog for the multi-step chat",
    )
    .await;
    let card_id = id_of(&card, "seed card");
    set_fake_card_id(&s.fake, &card_id);

    let (status, body) = post_chat(s, &s.project_id, "move it").await;
    (card_id, status, body)
}

// ---------------------------------------------------------------------------
// 1. multi_step_reply_includes_all_steps
// ---------------------------------------------------------------------------

#[tokio::test]
async fn multi_step_reply_includes_all_steps() {
    let s = setup().await;
    let (card_id, status, body) = seed_card_and_chat(&s).await;

    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should succeed, got status {status} body: {body}"
    );

    // The reply must join ALL new assistant texts since the baseline:
    // step 1 ("Checking the board.") AND step 3 ("Moved it to Ready.").
    // Today the poll loop breaks on step 1's `time.completed`, so the
    // reply is only "Checking the board.".
    let reply = body["reply"]
        .as_str()
        .unwrap_or_else(|| panic!("response should have a string reply, got: {body}"));
    assert!(
        reply.contains("Checking the board"),
        "reply should contain the first step \"Checking the board\", got: {reply} (body: {body})"
    );
    assert!(
        reply.contains("Moved it to Ready"),
        "reply should contain the final step \"Moved it to Ready\" from the \
         multi-step reply, got: {reply} (body: {body})"
    );
    assert!(
        !reply.contains("board-actions"),
        "reply must have the board-actions block stripped, got: {reply}"
    );

    // The board-actions block lives in step 3: parsing the JOINED reply
    // must find it, apply the move, and report it ok.
    let applied = actions_applied(&body);
    assert_eq!(applied.len(), 1, "actions_applied: {applied:?} body: {body}");
    assert_eq!(applied[0]["op"], json!("move_card"), "body: {body}");
    assert_eq!(applied[0]["status"], json!("ok"), "body: {body}");

    // Board: the seeded backlog card is now in ready (and left backlog).
    let board = get_board_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    assert!(
        find_card_in_kind(&board, "ready", &card_id).is_some(),
        "seeded card {card_id} should be in ready after the multi-step chat, board: {board}"
    );
    assert!(
        find_card_in_kind(&board, "backlog", &card_id).is_none(),
        "seeded card {card_id} should have left backlog, board: {board}"
    );
}

// ---------------------------------------------------------------------------
// 2. transcript_endpoint_passthrough
// ---------------------------------------------------------------------------

#[tokio::test]
async fn transcript_endpoint_passthrough() {
    let s = setup().await;

    // Fresh project (no chat yet, hence no stored coordinator session)
    // -> 400 with "no session" in the error.
    let beta_dir = project_dir(&s.root, "beta");
    let beta_id = create_project_ok(&s.app, &s.cookie, &beta_dir, "Beta").await;
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/projects/{beta_id}/coordinator-chat/transcript"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "transcript for a project with no coordinator session should be 400, \
         got status {status} body: {body}"
    );
    let error = body["error"]
        .as_str()
        .unwrap_or_else(|| panic!("400 body should carry a string error, got: {body}"));
    assert!(
        error.contains("no session"),
        "400 error should contain \"no session\", got: {error} (body: {body})"
    );

    // Unknown project -> 404 (checked before any session lookup).
    let unknown_id = Uuid::new_v4().to_string();
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/projects/{unknown_id}/coordinator-chat/transcript"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "transcript for an unknown project should be 404, got status {status} body: {body}"
    );

    // Unauthenticated -> 401 (route is auth-gated like the other chat routes).
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/coordinator-chat/transcript", s.project_id),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unauth transcript should be 401, got status {status} body: {body}"
    );

    // Drive a test1-style multi-step chat so a coordinator session exists,
    // then view the transcript after the session has finished.
    let (_card_id, chat_status, chat_body) = seed_card_and_chat(&s).await;
    assert_eq!(
        chat_status,
        StatusCode::OK,
        "coordinator-chat should succeed, got status {chat_status} body: {chat_body}"
    );
    complete_fake_reply(&s.fake);

    // Passthrough: the raw upstream transcript verbatim — first step text,
    // the `shell` tool call, and the final step text must all be present.
    let (status, _h, raw) = get_text(
        s.app.clone(),
        &format!("/api/projects/{}/coordinator-chat/transcript", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "transcript should succeed with 200, got status {status} body: {raw}"
    );
    for needle in ["Checking the board", "shell", "Moved it"] {
        assert!(
            raw.contains(needle),
            "transcript body should contain {needle:?} (full session \
             transcript passthrough, incl. tool calls), got: {raw}"
        );
    }

    // Upstream failure -> 502.
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.fail_messages = true;
    }
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/coordinator-chat/transcript", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_GATEWAY,
        "transcript with a failing upstream should be 502, got status {status} body: {body}"
    );
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.fail_messages = false;
    }
}

// ---------------------------------------------------------------------------
// 3. frontend_hooks
// ---------------------------------------------------------------------------

#[tokio::test]
async fn frontend_hooks() {
    let s = setup().await;

    let (status, _headers, html) = get_text(s.app.clone(), "/", None).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET / should succeed, got status {status}"
    );
    // Chat parity 6/6: the duplicated "Session transcript" section was
    // removed — coordinator chat is a single conversation rendered into
    // #coordinator-chat-messages through the shared transcript renderer.
    assert!(
        !html.contains("id=\"coordinator-chat-transcript\""),
        "index.html should NOT contain id=\"coordinator-chat-transcript\" \
         (duplicated transcript section removed in chat parity 6/6)"
    );
    assert!(
        html.contains("id=\"coordinator-chat-messages\""),
        "index.html should contain the single coordinator chat list"
    );

    let (status, _headers, js) = get_text(s.app.clone(), "/app.js", None).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET /app.js should succeed, got status {status}"
    );
    assert!(
        js.contains("/coordinator-chat/transcript"),
        "app.js should reference \"/coordinator-chat/transcript\" \
         (single coordinator surface fetching the transcript for renderSessionTranscript)"
    );
    assert!(
        !js.contains("coordinator-chat-transcript"),
        "app.js should not reference the removed duplicated transcript container"
    );
}
