//! RED-phase tests: the Coordinator Chat session should also receive a
//! `board` CLI token so it can move/change/update tickets directly via
//! shell (`board move/...`) in addition to the board-actions block.
//!
//! Contract under test (current implementation):
//! - The first `POST /api/projects/{id}/coordinator-chat` for a coordinator
//!   session mints an API token scoped to (project_id, card_id=NULL,
//!   session_id=chat session id) and includes in the prompt text
//!   `BOARD_TOKEN=<token>`, `BOARD_URL=http://127.0.0.1:8787`, and
//!   instructions mentioning `board move` and that the CLI is available.
//! - Follow-up messages reuse that token instead of rotating it: the
//!   follow-up prompt carries only the new user message, so it contains no
//!   `BOARD_TOKEN=`, and the priming token stays valid/not revoked.
//! - Token auth (existing middleware): Bearer token allows card ops
//!   within its project (GET board/card, PATCH move/update, POST
//!   comment), denies other project (403), no token/expired/revoked
//!   -> 401. These tests verify the chat-issued token works end-to-end.
//! - Board-actions block behavior unchanged.
//!
//! Fake OpenCode (mirroring tests/coordinator_chat.rs): queued replies
//! popped per prompt, prompt texts recorded, session messages returned
//! in ASCENDING order with no timestamps (either shape is fine).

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
// Temp dirs / DB
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-cli-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-cli-root-{}",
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
// FAKE OpenCode server (mirroring tests/coordinator_chat.rs)
// ---------------------------------------------------------------------------

struct FakeState {
    /// Queued assistant replies, popped front on each successful prompt.
    replies: VecDeque<String>,
    /// (role, text) messages in the fake session, in ASCENDING order.
    /// No timestamps (either shape is fine as the ordering fix handles both).
    messages: Vec<(String, String)>,
    session_counter: usize,
    prompt_texts: Vec<String>,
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
    st.prompt_texts.push(text.clone());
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
        prompt_texts: Vec::new(),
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

fn fake_prompt_texts(fake: &Arc<Mutex<FakeState>>) -> Vec<String> {
    fake.lock().expect("fake state lock").prompt_texts.clone()
}

fn fake_last_prompt_text(fake: &Arc<Mutex<FakeState>>) -> String {
    fake_prompt_texts(fake)
        .last()
        .expect("fake should have recorded at least one prompt")
        .clone()
}

/// Parse the fenced ```board-context JSON block from a prompt.
fn extract_board_context(prompt: &str) -> serde_json::Value {
    let fence = "```board-context";
    let start = prompt
        .find(fence)
        .unwrap_or_else(|| panic!("prompt should contain a board-context block, got:\n{prompt}"));
    let rest = &prompt[start + fence.len()..];
    let rest = rest.strip_prefix('\n').unwrap_or(rest);
    let end = rest
        .find("```")
        .unwrap_or_else(|| panic!("board-context block should be fenced closed, got:\n{prompt}"));
    serde_json::from_str(rest[..end].trim())
        .unwrap_or_else(|err| panic!("board-context block should be valid JSON ({err}), got:\n{prompt}"))
}

/// Extract the token after the first `BOARD_TOKEN=` in a prompt: split on
/// the marker, then take the contiguous token characters that follow
/// (stopping at whitespace or a quoting/punctuation delimiter). Works for
/// the existing mint output (hex, e.g. 64 chars) regardless of delimiter.
fn extract_token(prompt: &str) -> String {
    let marker = "BOARD_TOKEN=";
    let start = prompt
        .find(marker)
        .unwrap_or_else(|| panic!("prompt should contain BOARD_TOKEN=, got:\n{prompt}"));
    let rest = &prompt[start + marker.len()..];
    let token: String = rest
        .chars()
        .take_while(|c| {
            !c.is_whitespace() && !matches!(c, '`' | '\'' | '"' | ',' | ';' | ')' | ']')
        })
        .collect();
    let token = token.trim_end_matches('.').to_owned();
    assert!(
        !token.is_empty(),
        "BOARD_TOKEN= in prompt should be followed by a non-empty token, got:\n{prompt}"
    );
    token
}

// ---------------------------------------------------------------------------
// App helpers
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

async fn get_json(
    app: Router,
    uri: &str,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "GET", uri, cookie, None, None).await
}

async fn get_token(app: Router, uri: &str, token: &str) -> (StatusCode, Value) {
    let (status, _h, body) = request_json(app, "GET", uri, None, Some(token), None).await;
    (status, body)
}

async fn patch_token(
    app: Router,
    uri: &str,
    token: &str,
    payload: &Value,
) -> (StatusCode, Value) {
    let (status, _h, body) = request_json(app, "PATCH", uri, None, Some(token), Some(payload)).await;
    (status, body)
}

struct Setup {
    app: Router,
    cookie: String,
    root: PathBuf,
    project_id: String,
    fake: Arc<Mutex<FakeState>>,
}

async fn setup() -> Setup {
    // The contract pins BOARD_URL=http://127.0.0.1:8787 in the chat
    // prompt, i.e. build_app's default when no BOARD_URL /
    // BOARD_PUBLIC_URL / PORT override is present in the environment.
    std::env::remove_var("BOARD_URL");
    std::env::remove_var("BOARD_PUBLIC_URL");
    std::env::remove_var("PORT");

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
        root,
        project_id,
        fake,
    }
}

// ---------------------------------------------------------------------------
// Board / card / chat helpers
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

async fn fetch_card_ok(app: Router, cookie: &str, card_id: &str) -> Value {
    let (status, _h, body) = get_json(app, &format!("/api/cards/{card_id}"), Some(cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "get card should succeed, got body: {body}"
    );
    body
}

async fn post_chat_ok(s: &Setup, project_id: &str, message: &str) -> Value {
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/coordinator-chat"),
        &json!({ "message": message }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should succeed, got status {status} body: {body}"
    );
    body
}

// ---------------------------------------------------------------------------
// 1. chat_prompt_contains_board_token_and_url
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_prompt_contains_board_token_and_url() {
    let s = setup().await;
    queue_replies(&s.fake, vec!["ok".to_owned()]);

    let body = post_chat_ok(&s, &s.project_id, "Hello coordinator").await;
    assert_eq!(
        body["reply"],
        json!("ok"),
        "chat should return the queued reply, got: {body}"
    );

    let prompt = fake_last_prompt_text(&s.fake);
    assert!(
        prompt.contains("BOARD_TOKEN="),
        "chat prompt should contain BOARD_TOKEN=, got:\n{prompt}"
    );
    assert!(
        prompt.contains("BOARD_URL=http://127.0.0.1:8787"),
        "chat prompt should contain BOARD_URL=http://127.0.0.1:8787, got:\n{prompt}"
    );
    assert!(
        prompt.contains("board move"),
        "chat prompt should mention `board move` CLI instructions, got:\n{prompt}"
    );

    // The token after BOARD_TOKEN= should be a non-empty current token.
    let token = extract_token(&prompt);
    assert!(
        !token.is_empty(),
        "extracted BOARD_TOKEN should be non-empty, prompt:\n{prompt}"
    );

    // The priming prompt also carries a fenced board-context JSON block
    // with the same credentials and the project id (no card: the
    // coordinator token is project-scoped).
    let context = extract_board_context(&prompt);
    assert_eq!(context["token"], json!(token), "board-context token: {context}");
    assert_eq!(
        context["url"],
        json!("http://127.0.0.1:8787"),
        "board-context url: {context}"
    );
    assert_eq!(context["project_id"], json!(s.project_id), "board-context project_id: {context}");
    assert!(context.get("card_id").is_none(), "coordinator context should have no card_id: {context}");

    let _ = NAME;
}

// ---------------------------------------------------------------------------
// 2. chat_issued_token_works_for_card_ops
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_issued_token_works_for_card_ops() {
    let s = setup().await;

    // Seeded card (cookie-managed) that the chat token should be able to
    // read and move.
    let card = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Seed card",
        "move me via the chat token",
    )
    .await;
    let card_id = id_of(&card, "seed card");

    let board = get_board_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    let ready_list_id = list_id_by_kind(&board, "ready");

    queue_replies(&s.fake, vec!["ok".to_owned()]);
    let _body = post_chat_ok(&s, &s.project_id, "Move the seed card to ready").await;

    let prompt = fake_last_prompt_text(&s.fake);
    let token = extract_token(&prompt);

    // GET card with the chat-issued Bearer token -> 200.
    let (status, body) = get_token(s.app.clone(), &format!("/api/cards/{card_id}"), &token).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "chat token GET card should be 200, got status {status} body: {body}; prompt:\n{prompt}"
    );
    assert_eq!(body["id"], json!(card_id), "GET card body: {body}");

    // PATCH (move) with the chat token -> 200 and the card moves.
    let (status, body) = patch_token(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &token,
        &json!({ "list_id": ready_list_id }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "chat token PATCH card to ready should be 200, got status {status} body: {body}"
    );
    assert_eq!(
        body["list_id"],
        json!(ready_list_id),
        "PATCH response should report the card in the ready list, got: {body}"
    );

    // Verify the move via a cookie GET card (list_id) ...
    let fetched = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert_eq!(
        fetched["list_id"],
        json!(ready_list_id),
        "card should have moved to the ready list (list_id), got: {fetched}"
    );

    // ... and via the board (card present in the ready list).
    let board_after = get_board_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    assert!(
        cards_in_kind(&board_after, "ready")
            .iter()
            .any(|c| c["id"].as_str() == Some(card_id.as_str())),
        "board ready list should contain the moved card {card_id}, board: {board_after}"
    );
}

// ---------------------------------------------------------------------------
// 3. chat_token_scoped_to_project
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_token_scoped_to_project() {
    let s = setup().await;

    // Second project + card there (both cookie-managed).
    let dir_b = project_dir(&s.root, "beta");
    let (status, _h, project_b) = post_json(
        s.app.clone(),
        "/api/projects",
        &json!({ "name": "Beta", "directory": dir_b.display().to_string() }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create second project should succeed, got: {project_b}"
    );
    let project_b_id = id_of(&project_b, "second project");

    let card_b = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &project_b_id,
        "Beta card",
        "must not be touched by alpha chat token",
    )
    .await;
    let card_b_id = id_of(&card_b, "beta card");
    let card_b_list_id = card_b["list_id"]
        .as_str()
        .unwrap_or_else(|| panic!("beta card should have a list_id, got: {card_b}"))
        .to_owned();

    // Chat in the FIRST project: its token is scoped to alpha only.
    queue_replies(&s.fake, vec!["ok".to_owned()]);
    let _body = post_chat_ok(&s, &s.project_id, "Hello coordinator").await;

    let prompt = fake_last_prompt_text(&s.fake);
    let token = extract_token(&prompt);

    // PATCH the other project's card with the chat token -> 403.
    let (status, body) = patch_token(
        s.app.clone(),
        &format!("/api/cards/{card_b_id}"),
        &token,
        &json!({ "title": "hijacked by alpha chat token" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "chat token PATCH on another project's card should be 403, \
         got status {status} body: {body}; prompt:\n{prompt}"
    );

    // Beta card untouched.
    let fetched_b = fetch_card_ok(s.app.clone(), &s.cookie, &card_b_id).await;
    assert_eq!(
        fetched_b["title"],
        json!("Beta card"),
        "beta card title should be unchanged, got: {fetched_b}"
    );
    assert_eq!(
        fetched_b["list_id"],
        json!(card_b_list_id),
        "beta card list should be unchanged, got: {fetched_b}"
    );
}

// ---------------------------------------------------------------------------
// 4. chat_token_persists_across_messages
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_token_persists_across_messages() {
    let s = setup().await;

    // A card in the chat's project to probe tokens against.
    let card = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Token probe card",
        "used to check chat token persistence",
    )
    .await;
    let card_id = id_of(&card, "probe card");

    queue_replies(&s.fake, vec!["ok".to_owned(), "ok again".to_owned()]);

    // First chat message: mints and embeds the session's board token.
    let _body1 = post_chat_ok(&s, &s.project_id, "First message").await;
    let prompts1 = fake_prompt_texts(&s.fake);
    assert_eq!(
        prompts1.len(),
        1,
        "fake should have recorded exactly one prompt after first chat, prompts: {prompts1:?}"
    );
    let token1 = extract_token(&prompts1[0]);

    let (status, body) = get_token(s.app.clone(), &format!("/api/cards/{card_id}"), &token1).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "first chat token should work before the second message, got status {status} body: {body}"
    );

    // Second chat message: reuses the existing token instead of rotating it.
    let _body2 = post_chat_ok(&s, &s.project_id, "Second message").await;
    let prompts2 = fake_prompt_texts(&s.fake);
    assert_eq!(
        prompts2.len(),
        2,
        "fake should have recorded two prompts after second chat, prompts: {prompts2:?}"
    );
    assert!(
        !prompts2[1].contains("BOARD_TOKEN="),
        "follow-up prompt must NOT resend or mint a rotated board token, got:\n{}",
        prompts2[1]
    );

    // The priming token was not revoked and still authorizes card ops.
    let (status, body) = get_token(s.app.clone(), &format!("/api/cards/{card_id}"), &token1).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "priming chat token should remain valid across messages, got status {status} body: {body}"
    );
    assert_eq!(body["id"], json!(card_id), "GET card body: {body}");
}
