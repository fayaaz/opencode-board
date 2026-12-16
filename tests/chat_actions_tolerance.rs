//! RED-phase tests: coordinator chat must tolerate BARE JSON actions.
//!
//! Live bug: the coordinator emitted bare JSON
//! `{"actions":[...]}` without the ```board-actions fence, so
//! `parse_reply_actions` (fenced-only) ignored it — the intended
//! `add_comment` + `move_card` actions were never applied.
//!
//! Contract under test (future implementation):
//! - `parse_reply_actions` additionally accepts a BARE JSON object
//!   containing `"actions"` anywhere in the reply: scan for `{`
//!   positions, extract (via `serde_json` StreamDeserializer or a
//!   balanced-brace scan) the first complete JSON value that is an
//!   object with an `"actions"` array (or a bare array of actions),
//!   and strip that JSON span from the reply text (trimmed).
//! - A `"{"`-starting fragment containing `"actions"` that fails to
//!   parse as complete JSON -> `parse_block` error entry (existing
//!   malformed semantics).
//! - Plain replies without actions JSON -> `actions_applied: []`,
//!   unchanged (the `coordinator_chat` suite must stay green).
//!
//! Fake OpenCode mirrors `tests/coordinator_chat.rs`:
//! - `POST /api/session {location:{directory}}` ->
//!   `{"data":{"id":"chat_ses_N"}}` (counter).
//! - `POST /api/session/{id}/agent` -> records body; 200 `{}`.
//! - `POST /api/session/{id}/prompt {text}` -> appends user msg and
//!   pops a queued reply as the assistant msg; 200 `{"data":{}}`.
//! - `GET /api/session/{id}/message` ->
//!   `{"data":[{role, content:[{type:"text",text}]}]}`.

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
use std::time::{Duration, Instant};
use tower::ServiceExt;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
// base64("opencode:testpw") == "b3BlbmNvZGU6dGVzdHB3"
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";

// ---------------------------------------------------------------------------
// Temp dirs / DB (mirroring tests/coordinator_chat.rs)
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-chat-actions-tolerance-{}.sqlite",
        uuid::Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-chat-actions-tolerance-root-{}",
        uuid::Uuid::new_v4()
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
// FAKE OpenCode server (mirroring tests/coordinator_chat.rs)
// ---------------------------------------------------------------------------

struct FakeState {
    /// Queued assistant replies, popped front on each successful prompt.
    replies: VecDeque<String>,
    /// (role, text) messages in the fake session, in order.
    messages: Vec<(String, String)>,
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
    st.messages.push(("user".to_owned(), text));
    if let Some(reply) = st.replies.pop_front() {
        st.messages.push(("assistant".to_owned(), reply));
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
    let data: Vec<Value> = st
        .messages
        .iter()
        .map(|(role, text)| {
            json!({
                "role": role,
                "content": [{ "type": "text", "text": text }],
            })
        })
        .collect();
    Ok(Json(json!({ "data": data })))
}

async fn spawn_fake_opencode() -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        replies: VecDeque::new(),
        messages: Vec::new(),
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
    config.chat_reply_timeout_secs = 60;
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
        project_id,
        fake,
    }
}

// ---------------------------------------------------------------------------
// Board / card / comment helpers (mirroring tests/coordinator_chat.rs)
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

fn actions_applied(body: &Value) -> &Vec<Value> {
    body["actions_applied"]
        .as_array()
        .unwrap_or_else(|| panic!("actions_applied should be an array, got: {body}"))
}

fn reply_of(body: &Value) -> &str {
    body["reply"]
        .as_str()
        .unwrap_or_else(|| panic!("response should have a string reply, got: {body}"))
}

/// Compact bare-JSON actions object, exactly as a model that forgot the
/// fence would emit it: `{"actions":[...]}`.
fn bare_actions_json(actions: Value) -> String {
    json!({ "actions": actions }).to_string()
}

// ---------------------------------------------------------------------------
// 1. bare_json_actions_applied_and_stripped
// ---------------------------------------------------------------------------

#[tokio::test]
async fn bare_json_actions_applied_and_stripped() {
    let s = setup().await;
    let card = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Mark me done",
        "seed card",
    )
    .await;
    let card_id = id_of(&card, "seed card");

    let reply = format!(
        "Done — marking it complete.\n{}",
        bare_actions_json(json!([
            { "op": "add_comment", "card_id": card_id, "body": "marked done" },
            { "op": "move_card", "card_id": card_id, "to": "done" },
        ]))
    );
    queue_replies(&s.fake, vec![reply]);

    let (status, body) = post_chat(&s, &s.project_id, "Mark the card done please").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should succeed, got status {status} body: {body}"
    );

    let reply = reply_of(&body);
    assert!(
        reply.contains("Done — marking"),
        "reply should contain the prose lead, got: {reply}"
    );
    assert!(
        !reply.contains("\"actions\""),
        "reply must have the bare JSON stripped, got: {reply}"
    );

    let applied = actions_applied(&body);
    assert_eq!(applied.len(), 2, "actions_applied: {applied:?}");
    assert_eq!(applied[0]["op"], json!("add_comment"), "body: {body}");
    assert_eq!(applied[0]["status"], json!("ok"), "body: {body}");
    assert_eq!(applied[1]["op"], json!("move_card"), "body: {body}");
    assert_eq!(applied[1]["status"], json!("ok"), "body: {body}");

    // Board: the card is in done.
    let board = get_board_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    assert!(
        find_card_in_kind(&board, "done", &card_id).is_some(),
        "card should be in done list, board: {board}"
    );

    // Comment exists on the card.
    let comments = list_comments_ok(&s, &card_id).await;
    assert!(
        comments
            .iter()
            .any(|c| c["body"].as_str() == Some("marked done")),
        "card should have the 'marked done' comment, got: {comments:?}"
    );
}

// ---------------------------------------------------------------------------
// 2. json_fenced_actions_still_applied (guard)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn json_fenced_actions_still_applied() {
    let s = setup().await;
    let card = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Fenced card",
        "seed card",
    )
    .await;
    let card_id = id_of(&card, "seed card");

    let block = bare_actions_json(json!([
        { "op": "move_card", "card_id": card_id, "to": "ready" },
    ]));
    let reply = format!("Done — moving it.\n```json\n{block}\n```");
    queue_replies(&s.fake, vec![reply]);

    let (status, body) = post_chat(&s, &s.project_id, "Move the card to ready please").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should succeed, got status {status} body: {body}"
    );

    let reply = reply_of(&body);
    assert!(
        reply.contains("Done — moving"),
        "reply should contain the prose lead, got: {reply}"
    );
    assert!(
        !reply.contains("\"actions\""),
        "reply must have the fenced JSON stripped, got: {reply}"
    );

    let applied = actions_applied(&body);
    assert_eq!(applied.len(), 1, "actions_applied: {applied:?}");
    assert_eq!(applied[0]["op"], json!("move_card"), "body: {body}");
    assert_eq!(applied[0]["status"], json!("ok"), "body: {body}");

    let board = get_board_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    assert!(
        find_card_in_kind(&board, "ready", &card_id).is_some(),
        "card should be in ready list, board: {board}"
    );
}

// ---------------------------------------------------------------------------
// 3. bare_json_with_surrounding_prose
// ---------------------------------------------------------------------------

#[tokio::test]
async fn bare_json_with_surrounding_prose() {
    let s = setup().await;
    let card = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Surrounded card",
        "seed card",
    )
    .await;
    let card_id = id_of(&card, "seed card");

    let reply = format!(
        "Sure thing.\n{}\nLet me know if you need anything else.",
        bare_actions_json(json!([
            { "op": "move_card", "card_id": card_id, "to": "ready" },
        ]))
    );
    queue_replies(&s.fake, vec![reply]);

    let (status, body) = post_chat(&s, &s.project_id, "Move the card to ready please").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should succeed, got status {status} body: {body}"
    );

    let reply = reply_of(&body);
    assert!(
        reply.contains("Sure thing."),
        "reply should contain the leading prose, got: {reply}"
    );
    assert!(
        reply.contains("Let me know if you need anything else."),
        "reply should contain the trailing prose, got: {reply}"
    );
    assert!(
        !reply.contains("\"actions\""),
        "reply must have the bare JSON stripped, got: {reply}"
    );

    let applied = actions_applied(&body);
    assert_eq!(applied.len(), 1, "actions_applied: {applied:?}");
    assert_eq!(applied[0]["op"], json!("move_card"), "body: {body}");
    assert_eq!(applied[0]["status"], json!("ok"), "body: {body}");

    let board = get_board_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    assert!(
        find_card_in_kind(&board, "ready", &card_id).is_some(),
        "card should be in ready list, board: {board}"
    );
}

// ---------------------------------------------------------------------------
// 4. plain_reply_with_braces_no_actions
// ---------------------------------------------------------------------------

#[tokio::test]
async fn plain_reply_with_braces_no_actions() {
    let s = setup().await;

    queue_replies(
        &s.fake,
        vec!["I think {maybe} later, no actions here.".to_owned()],
    );

    let (status, body) = post_chat(&s, &s.project_id, "What do you think?").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should succeed, got status {status} body: {body}"
    );

    let reply = reply_of(&body);
    assert!(
        reply.contains("{maybe}"),
        "plain reply should be unchanged and contain {{maybe}}, got: {reply}"
    );

    let applied = actions_applied(&body);
    assert!(
        applied.is_empty(),
        "actions_applied should be empty for a plain reply, got: {applied:?}"
    );
}

// ---------------------------------------------------------------------------
// 5. nested_fence_in_string_value_applies_actions (2026-12-13 recurrence)
// ---------------------------------------------------------------------------

/// RED: a string value inside the board-actions JSON itself contains a
/// triple-backtick sequence. The naive first-``` fence search truncates
/// the JSON mid-string ("EOF while parsing a string"), salvage finds no
/// complete action, and EVERY action is dropped behind a parse_block
/// chip. The parser must find the real closing fence (the nested ```
/// is inside a JSON string) and apply the action.
#[tokio::test]
async fn nested_fence_in_string_value_applies_actions() {
    let s = setup().await;

    let block = json!({
        "actions": [{
            "op": "create_card",
            "title": "Nested fence card",
            "list_kind": "ready",
            "description": "evidence:\n```\ninner fence\n```\nend of evidence",
        }]
    })
    .to_string();
    let reply = format!("Creating it.\n```board-actions\n{block}\n```");
    queue_replies(&s.fake, vec![reply]);

    let (status, body) = post_chat(&s, &s.project_id, "create the nested fence card").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should succeed, got status {status} body: {body}"
    );

    let applied = actions_applied(&body);
    assert!(
        !applied.iter().any(|a| a["op"] == json!("parse_block")),
        "a nested fence inside a JSON string must not produce a parse_block error, got: {applied:?} body: {body}"
    );
    assert_eq!(
        applied
            .iter()
            .filter(|a| a["op"] == json!("create_card") && a["status"] == json!("ok"))
            .count(),
        1,
        "the action after the nested fence must be applied exactly once, got: {applied:?} body: {body}"
    );

    let board = get_board_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    let ready = cards_in_kind(&board, "ready");
    let card = ready
        .iter()
        .find(|c| c["title"].as_str() == Some("Nested fence card"))
        .unwrap_or_else(|| {
            panic!("ready list should contain the nested fence card, got: {ready:?}")
        });
    let description = card["description"].as_str().unwrap_or_default();
    assert!(
        description.contains("```") && description.contains("inner fence"),
        "the created card must keep the fence-bearing description verbatim, got: {description:?}"
    );
}

// ---------------------------------------------------------------------------
// 6. truncated_block_surfaces_actionable_parse_error_and_next_turn_note
// ---------------------------------------------------------------------------

fn fake_user_prompts(fake: &Arc<Mutex<FakeState>>) -> Vec<String> {
    fake.lock()
        .expect("fake state lock")
        .messages
        .iter()
        .filter(|(role, _)| role == "user")
        .map(|(_, text)| text.clone())
        .collect()
}

/// Wait until the automatic retry prompt for the malformed reply has been
/// sent upstream. The retry runs asynchronously after the turn finalizes;
/// queueing the next turn's reply before it is sent would let the retry
/// consume it (the fake upstream pops queued replies FIFO per prompt), so the
/// next human turn would time out without a reply of its own.
async fn wait_for_auto_retry_prompt(fake: &Arc<Mutex<FakeState>>) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !fake_user_prompts(fake)
        .iter()
        .any(|text| text.contains("Automatic retry"))
    {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for the automatic retry prompt, prompts: {:?}",
            fake_user_prompts(fake)
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// RED: a board-actions block truncated mid-string (no complete action
/// to salvage) must not end the turn quietly. The parse_block chip must
/// be actionable (say re-emit), and the NEXT coordinator turn's prompt
/// must surface that the previous block failed so the coordinator can
/// re-emit instead of assuming success.
#[tokio::test]
async fn truncated_block_surfaces_actionable_parse_error_and_next_turn_note() {
    let s = setup().await;

    let truncated = "Creating it.\n```board-actions\n{\"actions\":[{\"op\":\"create_card\",\"title\":\"Truncated card\",\"list_kind\":\"ready\",\"description\":\"cut off mid-string";
    queue_replies(&s.fake, vec![truncated.to_owned()]);

    let (status, body) = post_chat(&s, &s.project_id, "create the truncated card").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should succeed, got status {status} body: {body}"
    );
    let applied = actions_applied(&body);
    let parse = applied
        .iter()
        .find(|a| a["op"] == json!("parse_block") && a["status"] == json!("error"))
        .unwrap_or_else(|| panic!("a truncated block must surface a parse_block error chip, got: {applied:?}"));
    let error = parse["error"]
        .as_str()
        .unwrap_or_else(|| panic!("parse_block entry should carry an error string, got: {parse:?}"));
    assert!(
        error.to_ascii_lowercase().contains("re-emit") || error.contains("re-emit"),
        "the parse_block error must be actionable (tell the coordinator to re-emit), got: {error:?}"
    );

    // Next turn: the prompt sent upstream must surface the failure. Wait for
    // the malformed reply's automatic retry prompt first so it cannot consume
    // the next turn's queued reply.
    wait_for_auto_retry_prompt(&s.fake).await;
    queue_replies(
        &s.fake,
        vec!["Understood — the previous block failed. Re-emitting is noted.".to_owned()],
    );
    let (status, body) = post_chat(&s, &s.project_id, "please retry").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "second coordinator-chat should succeed, got status {status} body: {body}"
    );
    let prompts = fake_user_prompts(&s.fake);
    let last_prompt = prompts.last().expect("a second prompt should have been sent upstream");
    assert!(
        last_prompt.contains("parse_block") || last_prompt.contains("failed to parse"),
        "the next turn's prompt must surface the previous parse failure, got:\n{last_prompt}"
    );
    assert!(
        last_prompt.contains("re-emit"),
        "the next turn's prompt must tell the coordinator to re-emit, got:\n{last_prompt}"
    );
}

// ---------------------------------------------------------------------------
// 7. priming_tells_coordinator_not_to_duplicate_via_cli_mid_turn
// ---------------------------------------------------------------------------

/// RED (3d secondary duplication): the priming prompt invited direct
/// board-CLI card management mid-turn, so the coordinator created +
/// commented via the CLI and then repeated the outcome in its final
/// board-actions block (near-duplicate comments). Priming must steer
/// mutations to the single end-of-turn board-actions block only.
#[tokio::test]
async fn priming_tells_coordinator_not_to_duplicate_via_cli_mid_turn() {
    let s = setup().await;
    queue_replies(&s.fake, vec!["Hello.".to_owned()]);

    let (status, _body) = post_chat(&s, &s.project_id, "hello").await;
    assert_eq!(status, StatusCode::OK);

    let prompts = fake_user_prompts(&s.fake);
    let priming = prompts.first().expect("the priming prompt should be sent upstream");
    assert!(
        !priming.contains("You can also manage cards directly with the board CLI"),
        "priming must not invite direct CLI card mutation mid-turn, got:\n{priming}"
    );
    assert!(
        priming.contains("Do not use the board CLI") && priming.contains("mid-turn"),
        "priming must forbid mid-turn board-CLI mutations, got:\n{priming}"
    );
    assert!(
        priming.contains("exactly once") && priming.contains("board-actions"),
        "priming must require each mutation exactly once via board-actions, got:\n{priming}"
    );
}

// ---------------------------------------------------------------------------
// 8. nested_action_shape_creates_card_exactly_once (2026-12-14 recurrence)
// ---------------------------------------------------------------------------

/// RED: the modV coordinator emitted the operation name as the object key
/// instead of a flat `"op"` field:
/// `{"actions":[{"create_card":{"title":...,"list_kind":"backlog",...}}]}`.
/// The parser accepted the block but `action_op` defaulted to `unknown`, so
/// the card was never created and the turn showed only an opaque
/// `unknown op` chip. A single-key nested action must normalize to the flat
/// form and apply exactly once.
#[tokio::test]
async fn nested_action_shape_creates_card_exactly_once() {
    let s = setup().await;

    let block = json!({
        "actions": [
            {
                "create_card": {
                    "title": "DJSET1 standalone-scene weighting bug",
                    "list_kind": "backlog",
                    "description": "DJSET1 weighting drops when no scene is attached"
                }
            }
        ]
    })
    .to_string();
    let reply = format!("I've filed a ticket.\n```board-actions\n{block}\n```");
    queue_replies(&s.fake, vec![reply]);

    let (status, body) = post_chat(&s, &s.project_id, "file the DJSET1 ticket").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should succeed, got status {status} body: {body}"
    );

    let applied = actions_applied(&body);
    assert!(
        !applied.iter().any(|a| a["status"] == json!("error")),
        "the nested create_card shape must not surface an error chip, got: {applied:?} body: {body}"
    );
    assert_eq!(
        applied
            .iter()
            .filter(|a| a["op"] == json!("create_card") && a["status"] == json!("ok"))
            .count(),
        1,
        "the nested create_card must normalize and apply exactly once, got: {applied:?} body: {body}"
    );

    let board = get_board_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    let backlog = cards_in_kind(&board, "backlog");
    let created: Vec<&Value> = backlog
        .iter()
        .filter(|c| c["title"].as_str() == Some("DJSET1 standalone-scene weighting bug"))
        .collect();
    assert_eq!(
        created.len(),
        1,
        "the ticket must be created exactly once in backlog, got: {backlog:?}"
    );
    assert_eq!(
        created[0]["description"],
        json!("DJSET1 weighting drops when no scene is attached"),
        "the nested action's fields must survive normalization"
    );
}

// ---------------------------------------------------------------------------
// 9. unknown_op_error_is_actionable_and_surfaced_next_turn
// ---------------------------------------------------------------------------

/// RED: an unknown op was accepted by the parser and rejected as a bare
/// `unknown op` chip; the next turn only surfaced parse_block errors, so the
/// model repeated the same bad shape. Unknown ops must carry an actionable
/// error and any non-ok action result must be surfaced on the next turn so
/// the coordinator can re-emit a corrected block (exactly once).
#[tokio::test]
async fn unknown_op_error_is_actionable_and_surfaced_next_turn() {
    let s = setup().await;

    let bad_reply = "Trying an op.\n```board-actions\n{\
        \"actions\":[{\"op\":\"frobnicate\",\"card_id\":\"x\"}]}\n```";
    queue_replies(&s.fake, vec![bad_reply.to_owned()]);

    let (status, body) = post_chat(&s, &s.project_id, "do the thing").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should succeed, got status {status} body: {body}"
    );
    let applied = actions_applied(&body);
    let err = applied
        .iter()
        .find(|a| a["op"] == json!("frobnicate") && a["status"] == json!("error"))
        .unwrap_or_else(|| panic!("unknown op should produce an error chip, got: {applied:?}"));
    let message = err["error"]
        .as_str()
        .unwrap_or_else(|| panic!("error chip should carry an error string, got: {err:?}"));
    assert!(
        message.contains("unknown op") && message.contains("frobnicate"),
        "unknown-op error must name the op and say it is unknown, got: {message:?}"
    );
    assert!(
        message.contains("re-emit") || message.contains("flat"),
        "unknown-op error must be actionable (flat shape / re-emit), got: {message:?}"
    );

    // Chat transcript persists the error action for the UI chip.
    let (status, _h, messages) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/coordinator-chat/messages", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let coordinator_msg = messages["messages"]
        .as_array()
        .expect("messages should be an array")
        .iter()
        .rev()
        .find(|m| m["role"] == json!("coordinator"))
        .expect("a coordinator message should be stored");
    assert!(
        coordinator_msg["actions"]
            .as_array()
            .expect("actions should be an array")
            .iter()
            .any(|a| a["op"] == json!("frobnicate") && a["status"] == json!("error")),
        "the error action must be persisted on the chat message, got: {coordinator_msg}"
    );

    // Next turn: the model corrects itself. The prompt must surface the
    // previous failed action, and the corrected create applies exactly once.
    queue_replies(
        &s.fake,
        vec![
            "Corrected.\n```board-actions\n{\"actions\":[{\"op\":\"create_card\",\
             \"title\":\"Corrected card\",\"list_kind\":\"backlog\"}]}\n```"
                .to_owned(),
        ],
    );
    let (status, body) = post_chat(&s, &s.project_id, "please correct it").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "second coordinator-chat should succeed, got status {status} body: {body}"
    );
    let prompts = fake_user_prompts(&s.fake);
    let last_prompt = prompts
        .last()
        .expect("a second prompt should have been sent upstream");
    assert!(
        last_prompt.contains("frobnicate") && last_prompt.contains("unknown op"),
        "the next turn's prompt must surface the previous unknown-op failure, got:\n{last_prompt}"
    );
    assert!(
        last_prompt.contains("re-emit"),
        "the next turn's prompt must tell the coordinator to re-emit a corrected block, got:\n{last_prompt}"
    );

    let board = get_board_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    let backlog = cards_in_kind(&board, "backlog");
    assert_eq!(
        backlog
            .iter()
            .filter(|c| c["title"].as_str() == Some("Corrected card"))
            .count(),
        1,
        "the corrected card must be created exactly once, got: {backlog:?}"
    );
}

// ---------------------------------------------------------------------------
// 10. priming_includes_concrete_valid_actions_json_example
// ---------------------------------------------------------------------------

/// RED: the priming prompt documented ops only in prose, inviting shape drift
/// (the 2026-12-14 nested-shape recurrence). It must include a concrete valid
/// flat JSON example with `"actions"` and `"op":"create_card"`.
#[tokio::test]
async fn priming_includes_concrete_valid_actions_json_example() {
    let s = setup().await;
    queue_replies(&s.fake, vec!["Hello.".to_owned()]);

    let (status, _body) = post_chat(&s, &s.project_id, "hello").await;
    assert_eq!(status, StatusCode::OK);

    let prompts = fake_user_prompts(&s.fake);
    let priming = prompts
        .first()
        .expect("the priming prompt should be sent upstream");
    assert!(
        priming.contains("```board-actions") && priming.contains("\"actions\""),
        "priming must show a concrete fenced board-actions JSON example, got:\n{priming}"
    );
    assert!(
        priming.contains("\"op\":\"create_card\"") || priming.contains("\"op\": \"create_card\""),
        "priming example must use the flat \"op\":\"create_card\" shape, got:\n{priming}"
    );
    assert!(
        priming.to_ascii_lowercase().contains("nested"),
        "priming must warn against the nested operation-key shape, got:\n{priming}"
    );
}
