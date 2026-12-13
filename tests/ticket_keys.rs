//! RED-phase tests for per-project ticket keys.
//!
//! Contract under test (future implementation):
//! - Project JSON gains `"prefix"`: derived at creation from the project
//!   name — uppercase, strip non-alphanumeric, truncate to 6 chars,
//!   fallback `"PRJ"` if empty. (modV -> MODV; support -> SUPPOR;
//!   opencode-board -> OPENCO.) Sync/manual creation both assign it.
//! - Cards gain `"ticket_key"` (e.g. `"MODV-1"`) and `"ticket_seq"`
//!   (int, per-project incremental starting at 1, assigned atomically at
//!   creation on ALL creation paths: `POST /api/cards`, coordinator-chat
//!   `create_card` action, create-from-session). Existing cards are
//!   backfilled in creation order per project by the migration.
//! - `GET`/`PATCH`/etc `/api/cards/{id}` resolves `ticket_key`
//!   case-insensitively too (`"modv-2"` works). Unknown key/id -> 404.
//! - Coordinator chat: prompt card lines include the `ticket_key`; chat
//!   actions (move_card/update_card/assign_agent/add_comment/delete_card)
//!   accept a `ticket_key` in the `card_id` field.
//! - Frontend: `app.js` contains `"ticket_key"` (card face/drawer display).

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
// Temp dirs / DB (mirroring tests/board.rs)
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-ticket-keys-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-ticket-keys-root-{}",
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
    replies: VecDeque<String>,
    messages: Vec<(String, String)>,
    last_prompt_text: String,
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

async fn fake_create_session(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    _body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let _st = state.lock().expect("fake state lock");
    Ok(Json(json!({ "data": { "id": "chat_ses_1" } })))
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
    let raw = String::from_utf8_lossy(&body).into_owned();
    let text = serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|v| v.get("text").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default();
    let mut st = state.lock().expect("fake state lock");
    st.last_prompt_text = text.clone();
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
        last_prompt_text: String::new(),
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
    fake.lock().expect("fake state lock").last_prompt_text.clone()
}

// ---------------------------------------------------------------------------
// App helpers (mirroring tests/board.rs + tests/coordinator_chat.rs)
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
        Some(payload) => Body::from(
            serde_json::to_string(payload).expect("payload should serialize"),
        ),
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

async fn patch_json(
    app: Router,
    uri: &str,
    payload: &Value,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "PATCH", uri, cookie, Some(payload)).await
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
    fake: Arc<Mutex<FakeState>>,
}

async fn setup() -> Setup {
    let root = temp_project_root();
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

    Setup {
        app,
        cookie,
        root,
        fake,
    }
}

fn id_of(value: &Value, what: &str) -> String {
    value["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{what} should have a string id, got: {value}"))
        .to_owned()
}

async fn create_project_ok(s: &Setup, name: &str, dir_name: &str) -> Value {
    let dir = project_dir(&s.root, dir_name);
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/projects",
        &json!({ "name": name, "directory": dir.display().to_string() }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create project {name} should succeed, got body: {body}"
    );
    body
}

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
) -> Value {
    let (status, _h, body) = post_json(
        app,
        "/api/cards",
        &json!({ "project_id": project_id, "title": title }),
        Some(cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create card should succeed, got body: {body}"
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

// ---------------------------------------------------------------------------
// Coordinator-chat helpers (mirroring tests/coordinator_chat.rs)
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
// 1. sequential_keys_per_project
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sequential_keys_per_project() {
    let s = setup().await;
    let project = create_project_ok(&s, "modV", "modv").await;
    assert_eq!(
        project["prefix"],
        json!("MODV"),
        "project JSON should gain prefix MODV for \"modV\", got: {project}"
    );
    let project_id = id_of(&project, "project");

    let card1 = create_card_ok(s.app.clone(), &s.cookie, &project_id, "First").await;
    let card2 = create_card_ok(s.app.clone(), &s.cookie, &project_id, "Second").await;
    let card3 = create_card_ok(s.app.clone(), &s.cookie, &project_id, "Third").await;

    assert_eq!(card1["ticket_key"], json!("MODV-1"), "card1: {card1}");
    assert_eq!(card1["ticket_seq"], json!(1), "card1: {card1}");
    assert_eq!(card2["ticket_key"], json!("MODV-2"), "card2: {card2}");
    assert_eq!(card2["ticket_seq"], json!(2), "card2: {card2}");
    assert_eq!(card3["ticket_key"], json!("MODV-3"), "card3: {card3}");
    assert_eq!(card3["ticket_seq"], json!(3), "card3: {card3}");

    // Distinct cards, keys in creation order.
    let ids = [
        id_of(&card1, "card1"),
        id_of(&card2, "card2"),
        id_of(&card3, "card3"),
    ];
    assert_ne!(ids[0], ids[1], "cards should be distinct: {ids:?}");
    assert_ne!(ids[1], ids[2], "cards should be distinct: {ids:?}");
}

// ---------------------------------------------------------------------------
// 2. prefix_derivation_and_independent_sequence
// ---------------------------------------------------------------------------

#[tokio::test]
async fn prefix_derivation_and_independent_sequence() {
    let s = setup().await;

    let support = create_project_ok(&s, "support", "support").await;
    assert_eq!(
        support["prefix"],
        json!("SUPPOR"),
        "support should derive prefix SUPPOR (upper, alnum, truncate 6), got: {support}"
    );
    let support_id = id_of(&support, "support project");
    let support_card =
        create_card_ok(s.app.clone(), &s.cookie, &support_id, "Support card").await;
    assert_eq!(
        support_card["ticket_key"],
        json!("SUPPOR-1"),
        "support first card: {support_card}"
    );
    assert_eq!(support_card["ticket_seq"], json!(1), "support card: {support_card}");

    let ocb = create_project_ok(&s, "opencode-board", "opencode-board").await;
    assert_eq!(
        ocb["prefix"],
        json!("OPENCO"),
        "opencode-board should derive prefix OPENCO, got: {ocb}"
    );
    let ocb_id = id_of(&ocb, "opencode-board project");
    let ocb_card =
        create_card_ok(s.app.clone(), &s.cookie, &ocb_id, "OpenCode card").await;
    assert_eq!(
        ocb_card["ticket_key"],
        json!("OPENCO-1"),
        "opencode-board first card must start its own sequence at 1, got: {ocb_card}"
    );
    assert_eq!(ocb_card["ticket_seq"], json!(1), "ocb card: {ocb_card}");
}

// ---------------------------------------------------------------------------
// 3. get_by_key_case_insensitive
// ---------------------------------------------------------------------------

#[tokio::test]
async fn get_by_key_case_insensitive() {
    let s = setup().await;
    let project = create_project_ok(&s, "modV", "modv").await;
    let project_id = id_of(&project, "project");
    let _card1 = create_card_ok(s.app.clone(), &s.cookie, &project_id, "First").await;
    let card2 = create_card_ok(s.app.clone(), &s.cookie, &project_id, "Second").await;
    let card2_id = id_of(&card2, "card2");

    let (status, _h, body) =
        get_json(s.app.clone(), "/api/cards/MODV-2", Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET /api/cards/MODV-2 should resolve by ticket_key, got status {status} body: {body}"
    );
    assert_eq!(body["id"], json!(card2_id), "body: {body}");
    assert_eq!(body["ticket_key"], json!("MODV-2"), "body: {body}");

    let (status, _h, body) =
        get_json(s.app.clone(), "/api/cards/modv-2", Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET /api/cards/modv-2 should resolve case-insensitively, got status {status} body: {body}"
    );
    assert_eq!(body["id"], json!(card2_id), "body: {body}");

    let (status, _h, _body) =
        get_json(s.app.clone(), "/api/cards/MODV-999", Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "GET /api/cards/MODV-999 should be 404"
    );
}

// ---------------------------------------------------------------------------
// 4. patch_by_key_moves_card
// ---------------------------------------------------------------------------

#[tokio::test]
async fn patch_by_key_moves_card() {
    let s = setup().await;
    let project = create_project_ok(&s, "modV", "modv").await;
    let project_id = id_of(&project, "project");
    let board = get_board_ok(s.app.clone(), &s.cookie, &project_id).await;
    let ready_id = list_id_by_kind(&board, "ready");

    let card = create_card_ok(s.app.clone(), &s.cookie, &project_id, "Move me").await;
    let card_id = id_of(&card, "card");
    assert_eq!(card["ticket_key"], json!("MODV-1"), "card: {card}");
    assert_ne!(
        card["list_id"],
        json!(ready_id),
        "card should not start in Ready, got: {card}"
    );

    let (status, _h, body) = patch_json(
        s.app.clone(),
        "/api/cards/MODV-1",
        &json!({ "list_id": ready_id }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "PATCH /api/cards/MODV-1 should resolve by ticket_key, got status {status} body: {body}"
    );
    assert_eq!(body["id"], json!(card_id), "body: {body}");
    assert_eq!(body["list_id"], json!(ready_id), "body: {body}");

    let fetched = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert_eq!(
        fetched["list_id"],
        json!(ready_id),
        "card fetched by id should show the move, got: {fetched}"
    );
}

// ---------------------------------------------------------------------------
// 5. chat_context_and_actions_use_keys
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_context_and_actions_use_keys() {
    let s = setup().await;
    let project = create_project_ok(&s, "modV", "modv").await;
    let project_id = id_of(&project, "project");

    let _card1 = create_card_ok(s.app.clone(), &s.cookie, &project_id, "First seeded").await;
    let card2 = create_card_ok(s.app.clone(), &s.cookie, &project_id, "Second seeded").await;
    let card2_id = id_of(&card2, "card2");

    let reply = reply_with_actions(
        "Done.",
        json!([{ "op": "move_card", "card_id": "MODV-2", "to": "ready" }]),
    );
    queue_replies(&s.fake, vec![reply]);

    // User message deliberately contains no ticket key, so any keys in the
    // recorded prompt must come from the board context lines.
    let (status, body) = post_chat(&s, &project_id, "Move the second card to ready please").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should succeed, got status {status} body: {body}"
    );
    let applied = actions_applied(&body);
    assert_eq!(applied.len(), 1, "actions_applied: {applied:?} body: {body}");
    assert_eq!(applied[0]["op"], json!("move_card"), "body: {body}");
    assert_eq!(
        applied[0]["status"],
        json!("ok"),
        "move_card with card_id MODV-2 should be applied ok (ticket_key accepted), entry: {} body: {body}",
        applied[0]
    );

    let board = get_board_ok(s.app.clone(), &s.cookie, &project_id).await;
    let moved = find_card_in_kind(&board, "ready", &card2_id)
        .unwrap_or_else(|| panic!("card2 should be in ready after move by key, board: {board}"));
    assert_eq!(moved["id"], json!(card2_id), "moved: {moved}");

    let prompt_text = fake_last_prompt_text(&s.fake);
    assert!(
        prompt_text.contains("MODV-1"),
        "chat prompt card lines should include ticket_key MODV-1, got: {prompt_text}"
    );
    assert!(
        prompt_text.contains("MODV-2"),
        "chat prompt card lines should include ticket_key MODV-2, got: {prompt_text}"
    );
}

// ---------------------------------------------------------------------------
// 6. create_via_chat_gets_next_key
// ---------------------------------------------------------------------------

#[tokio::test]
async fn create_via_chat_gets_next_key() {
    let s = setup().await;
    let project = create_project_ok(&s, "modV", "modv").await;
    let project_id = id_of(&project, "project");

    let _card1 = create_card_ok(s.app.clone(), &s.cookie, &project_id, "First seeded").await;
    let _card2 = create_card_ok(s.app.clone(), &s.cookie, &project_id, "Second seeded").await;

    let reply = reply_with_actions(
        "Done.",
        json!([{ "op": "create_card", "title": "Via chat card", "list_kind": "backlog" }]),
    );
    queue_replies(&s.fake, vec![reply]);

    let (status, body) = post_chat(&s, &project_id, "Create a new card please").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should succeed, got status {status} body: {body}"
    );
    let applied = actions_applied(&body);
    assert_eq!(applied.len(), 1, "actions_applied: {applied:?} body: {body}");
    assert_eq!(applied[0]["op"], json!("create_card"), "body: {body}");
    assert_eq!(
        applied[0]["status"],
        json!("ok"),
        "create_card should be applied ok, entry: {} body: {body}",
        applied[0]
    );
    let created_card_id = applied[0]["card_id"]
        .as_str()
        .unwrap_or_else(|| panic!("create entry should have a card_id, got: {}", applied[0]))
        .to_owned();
    assert!(
        !created_card_id.is_empty(),
        "created card_id should be non-empty, got: {}",
        applied[0]
    );

    let created = fetch_card_ok(s.app.clone(), &s.cookie, &created_card_id).await;
    assert_eq!(
        created["ticket_key"],
        json!("MODV-3"),
        "card created via chat should get next key MODV-3 after 2 seeded, got: {created}"
    );
    assert_eq!(created["ticket_seq"], json!(3), "created: {created}");

    let (status, _h, by_key) =
        get_json(s.app.clone(), "/api/cards/MODV-3", Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET /api/cards/MODV-3 should resolve the chat-created card, got status {status} body: {by_key}"
    );
    assert_eq!(by_key["id"], json!(created_card_id), "body: {by_key}");
}

// ---------------------------------------------------------------------------
// 7. frontend_hooks
// ---------------------------------------------------------------------------

#[tokio::test]
async fn frontend_hooks() {
    let s = setup().await;
    let (status, _headers, body) = get_text(s.app.clone(), "/app.js").await;
    assert_eq!(status, StatusCode::OK, "GET /app.js should succeed");
    assert!(
        body.contains("ticket_key"),
        "app.js should contain \"ticket_key\" (card face/drawer display)"
    );
    let _ = (&s.root, NAME);
}
