//! RED-phase tests: the orchestrator (coordinator chat) can update a
//! card's landing pill when automatic landing failed but the work landed
//! in another commit (merged/cherry-picked manually).
//!
//! Contract under test:
//! - Coordinator-chat actions:
//!   `mark_landed{card_id, landing_commit?, landing_branch?, reason?}`
//!   and `update_landing_status{card_id, landing_status,
//!   landing_commit?, landing_branch?, reason?}` (aliases `commit`,
//!   `commit_hash`, `branch` accepted). `mark_landed` (or
//!   `landing_status:"landed"`) sets `landing_status="landed"`, records
//!   the supplied commit/branch, moves the card to Done, revokes its API
//!   tokens and posts a "Marked landed" outcome comment *before*
//!   flipping the status. `landing_status:"failed"` records the failure
//!   pill without moving the card; `null` clears the status.
//!   `update_card{..., landing_status, landing_commit?, ...}` carries
//!   the same fields. Unknown cards / invalid statuses produce
//!   per-action error entries, not a failed chat.
//! - `PATCH /api/cards/{id}` accepts `landing_status`
//!   (`landed`|`failed`|`null`; `"landing"` and junk are 400),
//!   `landing_commit` and `landing_branch` (string-or-null, else 400).
//!   Setting `landed` moves the card to Done. Landing fields are
//!   refused (403) for card-scoped dispatch API tokens, but allowed for
//!   cookie users and project-scoped coordinator (card_id NULL) tokens.
//! - The coordinator prompt lists the new ops and shows each card's
//!   landing status/commit when set.
//! - `board mark-landed <id> --commit H [--branch B] [--reason T]` and
//!   `board update <id> --landing-status landed|failed|clear
//!   [--landing-commit H] [--landing-branch B]` drive the PATCH fields
//!   (with the coordinator token).
//!
//! Fake OpenCode serves both coordinator chat (queued replies) and
//! dispatch (session/agent/model/prompt, for the card-scoped token
//! test), mirroring tests/coordinator_chat.rs + tests/board_cli.rs.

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
const COMMIT: &str = "abc1234deadbeef00112233445566778899aabb";
const COMMIT2: &str = "feedface9876543210fedcba1234567890abcdef";

// ---------------------------------------------------------------------------
// Temp dirs / DB
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-landing-mark-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-landing-mark-root-{}",
        Uuid::new_v4()
    ));
    std::fs::create_dir_all(&root).expect("project root should be creatable");
    std::fs::canonicalize(&root).expect("project root should canonicalize")
}

fn project_dir(root: &Path, name: &str) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).expect("project dir should be creatable");
    dir
}

// ---------------------------------------------------------------------------
// FAKE OpenCode server (coordinator chat + dispatch shapes)
// ---------------------------------------------------------------------------

struct FakeState {
    replies: VecDeque<String>,
    messages: Vec<(String, String)>,
    prompt_texts: Vec<String>,
    prompt_bodies: Vec<String>,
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

async fn fake_create_session(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    _body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mut st = state.lock().expect("fake state lock");
    st.session_counter += 1;
    let n = st.session_counter;
    Ok(Json(json!({ "id": format!("ses_{n}") })))
}

async fn fake_ok(
    State(_state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    _body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!({})))
}

async fn fake_prompt(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    AxumPath(_id): AxumPath<String>,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = String::from_utf8_lossy(&body).into_owned();
    let text = serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|v| v.get("text").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default();
    let mut st = state.lock().expect("fake state lock");
    st.prompt_bodies.push(raw);
    st.prompt_texts.push(text.clone());
    st.messages.push(("user".to_owned(), text));
    if let Some(reply) = st.replies.pop_front() {
        st.messages.push(("assistant".to_owned(), reply));
    }
    Ok(Json(json!({})))
}

async fn fake_session_messages(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    _id: AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let st = state.lock().expect("fake state lock");
    let data: Vec<Value> = st
        .messages
        .iter()
        .map(|(role, text)| json!({ "role": role, "content": [{ "type": "text", "text": text }] }))
        .collect();
    Ok(Json(json!({ "data": data })))
}

async fn fake_active(
    State(_state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!({ "data": [] })))
}

async fn spawn_fake_opencode() -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        replies: VecDeque::new(),
        messages: Vec::new(),
        prompt_texts: Vec::new(),
        prompt_bodies: Vec::new(),
        session_counter: 0,
    }));
    let app = Router::new()
        .route("/api/session", post(fake_create_session))
        .route("/api/session/active", get(fake_active))
        .route("/api/session/{id}/agent", post(fake_ok))
        .route("/api/session/{id}/model", post(fake_ok))
        .route("/api/session/{id}/prompt", post(fake_prompt))
        .route("/api/session/{id}/interrupt", post(fake_ok))
        .route("/api/session/{id}/message", get(fake_session_messages))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fake opencode should bind");
    let addr = listener.local_addr().expect("fake opencode addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://127.0.0.1:{}", addr.port()), state)
}

fn queue_replies(fake: &Arc<Mutex<FakeState>>, replies: Vec<String>) {
    fake.lock()
        .expect("fake state lock")
        .replies
        .extend(replies);
}

fn last_prompt_text(fake: &Arc<Mutex<FakeState>>) -> String {
    fake.lock()
        .expect("fake state lock")
        .prompt_texts
        .last()
        .cloned()
        .unwrap_or_else(|| panic!("fake should have recorded at least one prompt"))
}

fn extract_token(prompt: &str) -> String {
    let marker = "BOARD_TOKEN=";
    let start = prompt
        .find(marker)
        .unwrap_or_else(|| panic!("prompt should contain BOARD_TOKEN=, got:\n{prompt}"));
    let rest = &prompt[start + marker.len()..];
    rest.split_whitespace()
        .next()
        .expect("token first word")
        .trim_end_matches(['`', '\'', '"', ',', ';', ')', ']', '.'])
        .to_owned()
}

fn token_for_card(fake: &Arc<Mutex<FakeState>>, card_id: &str) -> String {
    let needle = format!("board get {card_id}");
    let st = fake.lock().expect("fake state lock");
    for prompt in &st.prompt_texts {
        if prompt.contains(&needle) {
            return extract_token(prompt);
        }
    }
    panic!("no prompt mentioning card {card_id}");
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
        Some(payload) => Body::from(serde_json::to_string(payload).expect("serialize")),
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

async fn patch_token(app: Router, uri: &str, token: &str, payload: &Value) -> (StatusCode, Value) {
    let (status, _h, body) =
        request_json(app, "PATCH", uri, None, Some(token), Some(payload)).await;
    (status, body)
}

struct Setup {
    app: Router,
    cookie: String,
    project_id: String,
    fake: Arc<Mutex<FakeState>>,
    board_url: String,
}

async fn setup() -> Setup {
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
    config.chat_reply_timeout_secs = 30;
    let app = build_app(config).await.expect("build_app should succeed");

    // Also serve over real TCP so the `board` CLI subprocess can run.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("board listener should bind");
    let board_url = format!(
        "http://127.0.0.1:{}",
        listener.local_addr().expect("board listener addr").port()
    );
    let serve_app = app.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, serve_app).await;
    });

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
    let project_id = project["id"]
        .as_str()
        .unwrap_or_else(|| panic!("project id: {project}"))
        .to_owned();

    Setup {
        app,
        cookie,
        project_id,
        fake,
        board_url,
    }
}

// ---------------------------------------------------------------------------
// Board / card / chat helpers
// ---------------------------------------------------------------------------

fn id_of(value: &Value, what: &str) -> String {
    value["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{what} should have a string id, got: {value}"))
        .to_owned()
}

async fn create_card_ok(s: &Setup, title: &str) -> Value {
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/cards",
        &json!({ "project_id": s.project_id, "title": title }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create card: {body}");
    body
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

async fn patch_card_ok(s: &Setup, card_id: &str, payload: &Value) -> Value {
    let (status, _h, body) = patch_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        payload,
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "PATCH card {payload}: {body}");
    body
}

/// Create a card in Review carrying a failed landing pill, as a failed
/// automatic landing would leave it.
async fn card_in_review_with_failed_landing(s: &Setup, title: &str) -> String {
    let card = create_card_ok(s, title).await;
    let card_id = id_of(&card, "seed card");
    let moved = patch_card_ok(s, &card_id, &json!({ "list_kind": "review" })).await;
    assert_eq!(moved["list_kind"], json!("review"), "seed card: {moved}");
    let seeded = patch_card_ok(
        s,
        &card_id,
        &json!({
            "landing_status": "failed",
            "landing_branch": format!("board/{}", &card_id[..8]),
        }),
    )
    .await;
    assert_eq!(
        seeded["landing_status"],
        json!("failed"),
        "seed should record landing_status=failed (PATCH landing fields), got: {seeded}"
    );
    card_id
}

async fn comment_bodies(s: &Setup, card_id: &str) -> Vec<String> {
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/comments"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "list comments: {body}");
    body.as_array()
        .expect("comments array")
        .iter()
        .map(|c| c["body"].as_str().unwrap_or_default().to_owned())
        .collect()
}

async fn post_chat_reply(s: &Setup, actions_json: &str) -> Value {
    queue_replies(
        &s.fake,
        vec![format!(
            "Done.\n```board-actions\n{{\"actions\":{actions_json}}}\n```"
        )],
    );
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/projects/{}/coordinator-chat", s.project_id),
        &json!({ "message": "handle the landed pill for that card" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should succeed, got {status} body: {body}"
    );
    body
}

async fn post_chat_plain(s: &Setup, message: &str) -> Value {
    queue_replies(&s.fake, vec!["ok".to_owned()]);
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/projects/{}/coordinator-chat", s.project_id),
        &json!({ "message": message }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "coordinator-chat: {body}");
    body
}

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

// ---------------------------------------------------------------------------
// 1. chat mark_landed flips a failed pill, records the other commit,
//    moves to Done and comments (once; re-marking is idempotent).
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_mark_landed_flips_failed_pill_and_moves_to_done() {
    let s = setup().await;
    let card_id = card_in_review_with_failed_landing(&s, "Landed elsewhere").await;
    let ticket_key = fetch_card_ok(&s, &card_id).await["ticket_key"]
        .as_str()
        .expect("ticket key")
        .to_owned();

    let body = post_chat_reply(
        &s,
        &json!([{
            "op": "mark_landed",
            "card_id": ticket_key,
            "landing_commit": COMMIT,
            "landing_branch": format!("board/{}", &card_id[..8]),
            "reason": "cherry-picked into main",
        }])
        .to_string(),
    )
    .await;
    let applied = body["actions_applied"].as_array().expect("actions_applied");
    assert_eq!(applied.len(), 1, "chat body: {body}");
    assert_eq!(
        applied[0]["op"],
        json!("mark_landed"),
        "applied: {applied:?}"
    );
    assert_eq!(applied[0]["status"], json!("ok"), "applied: {applied:?}");
    assert_eq!(
        applied[0]["card_id"],
        json!(card_id),
        "applied: {applied:?}"
    );
    assert_eq!(
        applied[0]["landing_status"],
        json!("landed"),
        "applied: {applied:?}"
    );
    assert_eq!(
        applied[0]["landing_commit"],
        json!(COMMIT),
        "applied: {applied:?}"
    );

    let card = fetch_card_ok(&s, &card_id).await;
    assert_eq!(card["landing_status"], json!("landed"), "card: {card}");
    assert_eq!(card["landing_commit"], json!(COMMIT), "card: {card}");
    assert_eq!(
        card["landing_branch"],
        json!(format!("board/{}", &card_id[..8])),
        "card: {card}"
    );
    assert_eq!(
        card["list_kind"],
        json!("done"),
        "marked-landed card should be Done: {card}"
    );

    let bodies = comment_bodies(&s, &card_id).await;
    let landed_comments: Vec<&String> = bodies
        .iter()
        .filter(|b| b.contains("Marked landed"))
        .collect();
    assert_eq!(
        landed_comments.len(),
        1,
        "exactly one Marked-landed comment expected, comments: {bodies:?}"
    );
    assert!(
        landed_comments[0].contains(COMMIT) && landed_comments[0].contains("cherry-picked"),
        "comment should name the commit and reason, got: {}",
        landed_comments[0]
    );

    // Re-marking with a corrected commit is idempotent: updates the
    // commit, stays Done, and does not spam another outcome comment.
    let body = post_chat_reply(
        &s,
        &json!([{ "op": "mark_landed", "card_id": card_id, "commit": COMMIT2 }]).to_string(),
    )
    .await;
    let applied = body["actions_applied"].as_array().expect("actions_applied");
    assert_eq!(
        applied[0]["status"],
        json!("ok"),
        "re-mark applied: {applied:?}"
    );
    let card = fetch_card_ok(&s, &card_id).await;
    assert_eq!(card["landing_commit"], json!(COMMIT2), "card: {card}");
    assert_eq!(card["list_kind"], json!("done"), "card: {card}");
    let bodies = comment_bodies(&s, &card_id).await;
    assert_eq!(
        bodies
            .iter()
            .filter(|b| b.contains("Marked landed"))
            .count(),
        1,
        "re-mark should not add another comment, comments: {bodies:?}"
    );
}

// ---------------------------------------------------------------------------
// 2. chat update_landing_status: failed stays put, null clears the pill.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_update_landing_status_failed_and_clear() {
    let s = setup().await;
    let card_id = card_in_review_with_failed_landing(&s, "Pill control").await;

    // Clear the pill.
    let body = post_chat_reply(
        &s,
        &json!([{ "op": "update_landing_status", "card_id": card_id, "landing_status": null }])
            .to_string(),
    )
    .await;
    let applied = body["actions_applied"].as_array().expect("actions_applied");
    assert_eq!(
        applied[0]["op"],
        json!("update_landing_status"),
        "applied: {applied:?}"
    );
    assert_eq!(applied[0]["status"], json!("ok"), "applied: {applied:?}");
    let card = fetch_card_ok(&s, &card_id).await;
    assert!(
        card["landing_status"].is_null(),
        "pill should be cleared: {card}"
    );
    assert_eq!(
        card["list_kind"],
        json!("review"),
        "clear must not move the card: {card}"
    );

    // Mark failed again, recording the (other) commit that was tried.
    let body = post_chat_reply(
        &s,
        &json!([{
            "op": "update_landing_status",
            "card_id": card_id,
            "landing_status": "failed",
            "landing_commit": COMMIT,
        }])
        .to_string(),
    )
    .await;
    let applied = body["actions_applied"].as_array().expect("actions_applied");
    assert_eq!(applied[0]["status"], json!("ok"), "applied: {applied:?}");
    let card = fetch_card_ok(&s, &card_id).await;
    assert_eq!(card["landing_status"], json!("failed"), "card: {card}");
    assert_eq!(card["landing_commit"], json!(COMMIT), "card: {card}");
    assert_eq!(
        card["list_kind"],
        json!("review"),
        "failed must not move the card: {card}"
    );
}

// ---------------------------------------------------------------------------
// 3. update_card chat action carries landing fields too.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_update_card_action_accepts_landing_fields() {
    let s = setup().await;
    let card_id = card_in_review_with_failed_landing(&s, "Via update_card").await;

    let body = post_chat_reply(
        &s,
        &json!([{
            "op": "update_card",
            "card_id": card_id,
            "landing_status": "landed",
            "landing_commit": COMMIT,
        }])
        .to_string(),
    )
    .await;
    let applied = body["actions_applied"].as_array().expect("actions_applied");
    assert_eq!(applied[0]["status"], json!("ok"), "applied: {applied:?}");

    let card = fetch_card_ok(&s, &card_id).await;
    assert_eq!(card["landing_status"], json!("landed"), "card: {card}");
    assert_eq!(card["landing_commit"], json!(COMMIT), "card: {card}");
    assert_eq!(
        card["list_kind"],
        json!("done"),
        "update_card landed should move to Done: {card}"
    );
}

// ---------------------------------------------------------------------------
// 4. Bad chat landing actions are per-action errors, chat still succeeds.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_landing_action_errors_are_per_action() {
    let s = setup().await;
    let card_id = card_in_review_with_failed_landing(&s, "Error paths").await;

    let body = post_chat_reply(
        &s,
        &json!([
            { "op": "mark_landed", "card_id": "OPENCO-99999", "landing_commit": COMMIT },
            { "op": "update_landing_status", "card_id": card_id, "landing_status": "bogus" },
            { "op": "mark_landed", "landing_commit": COMMIT },
        ])
        .to_string(),
    )
    .await;
    let applied = body["actions_applied"].as_array().expect("actions_applied");
    assert_eq!(applied.len(), 3, "applied: {applied:?}");
    for entry in applied {
        assert_eq!(
            entry["status"],
            json!("error"),
            "entry should error: {entry}"
        );
    }
    assert!(
        applied[0]["error"]
            .as_str()
            .unwrap_or_default()
            .contains("not found"),
        "unknown card error: {applied:?}"
    );
    assert!(
        applied[1]["error"]
            .as_str()
            .unwrap_or_default()
            .contains("landing_status"),
        "bad status error: {applied:?}"
    );
    assert!(
        applied[2]["error"]
            .as_str()
            .unwrap_or_default()
            .contains("card_id"),
        "missing card_id error: {applied:?}"
    );

    // The seeded card is untouched.
    let card = fetch_card_ok(&s, &card_id).await;
    assert_eq!(card["landing_status"], json!("failed"), "card: {card}");
    assert_eq!(card["list_kind"], json!("review"), "card: {card}");
}

// ---------------------------------------------------------------------------
// 5. PATCH validation + cookie landed/clear semantics.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn patch_landing_fields_validation_and_semantics() {
    let s = setup().await;
    let card = create_card_ok(&s, "Patch landing").await;
    let card_id = id_of(&card, "card");
    patch_card_ok(&s, &card_id, &json!({ "list_kind": "review" })).await;

    for (payload, why) in [
        (
            json!({ "landing_status": "landing" }),
            "landing is job-owned",
        ),
        (json!({ "landing_status": "bogus" }), "unknown status"),
        (json!({ "landing_status": 123 }), "non-string status"),
        (json!({ "landing_commit": 123 }), "non-string commit"),
        (json!({ "landing_branch": true }), "non-string branch"),
    ] {
        let (status, _h, body) = patch_json(
            s.app.clone(),
            &format!("/api/cards/{card_id}"),
            &payload,
            Some(&s.cookie),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "PATCH {payload} ({why}) should be 400, got {status} body: {body}"
        );
    }

    // Landed via PATCH: pill + commit recorded, card moves to Done.
    let landed = patch_card_ok(
        &s,
        &card_id,
        &json!({ "landing_status": "landed", "landing_commit": COMMIT }),
    )
    .await;
    assert_eq!(
        landed["landing_status"],
        json!("landed"),
        "landed: {landed}"
    );
    assert_eq!(landed["landing_commit"], json!(COMMIT), "landed: {landed}");
    assert_eq!(landed["list_kind"], json!("done"), "landed: {landed}");

    // Clearing the status on a second card leaves its list alone.
    let card2 = create_card_ok(&s, "Patch landing clear").await;
    let card2_id = id_of(&card2, "card2");
    patch_card_ok(&s, &card2_id, &json!({ "list_kind": "review" })).await;
    patch_card_ok(
        &s,
        &card2_id,
        &json!({ "landing_status": "failed", "landing_commit": COMMIT }),
    )
    .await;
    let cleared = patch_card_ok(
        &s,
        &card2_id,
        &json!({ "landing_status": null, "landing_commit": null }),
    )
    .await;
    assert!(cleared["landing_status"].is_null(), "cleared: {cleared}");
    assert!(cleared["landing_commit"].is_null(), "cleared: {cleared}");
    assert_eq!(cleared["list_kind"], json!("review"), "cleared: {cleared}");
}

// ---------------------------------------------------------------------------
// 6. Coordinator (project-scoped) token may PATCH landing fields;
//    a card-scoped dispatch token may not.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn patch_landing_fields_token_rules() {
    let s = setup().await;
    let card_id = card_in_review_with_failed_landing(&s, "Token rules").await;

    // Mint the coordinator token via one chat round-trip.
    let _ = post_chat_plain(&s, "hello coordinator").await;
    let coordinator_token = extract_token(&last_prompt_text(&s.fake));

    let (status, body) = patch_token(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &coordinator_token,
        &json!({ "landing_status": "landed", "landing_commit": COMMIT }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator token should be able to mark landed, got {status} body: {body}"
    );
    assert_eq!(body["landing_status"], json!("landed"), "body: {body}");

    // Dispatch a card to obtain a card-scoped token.
    let card2 = create_card_ok(&s, "Dispatch token card").await;
    let card2_id = id_of(&card2, "dispatch card");
    patch_card_ok(&s, &card2_id, &json!({ "list_kind": "ready" })).await;
    let (status, _h, tick) = post_json(
        s.app.clone(),
        "/api/coordinator/tick",
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "tick: {tick}");
    assert_eq!(
        tick["dispatched"],
        json!(1),
        "tick should dispatch 1: {tick}"
    );
    let dispatch_token = token_for_card(&s.fake, &card2_id);

    // Control: the dispatch token still works for ordinary fields.
    let (status, body) = patch_token(
        s.app.clone(),
        &format!("/api/cards/{card2_id}"),
        &dispatch_token,
        &json!({ "title": "renamed by agent" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "dispatch token title PATCH: {body}");

    // But it must not fabricate landing state.
    let (status, body) = patch_token(
        s.app.clone(),
        &format!("/api/cards/{card2_id}"),
        &dispatch_token,
        &json!({ "landing_status": "landed", "landing_commit": COMMIT }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "card-scoped token setting landing fields should be 403, got {status} body: {body}"
    );
    let card2_after = fetch_card_ok(&s, &card2_id).await;
    assert!(
        card2_after["landing_status"].is_null(),
        "dispatch token must not set landing_status: {card2_after}"
    );
}

// ---------------------------------------------------------------------------
// 7. Coordinator prompt advertises the ops and shows landing context.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn coordinator_prompt_lists_landing_ops_and_context() {
    let s = setup().await;
    let _card_id = card_in_review_with_failed_landing(&s, "Prompt context").await;

    let _ = post_chat_plain(&s, "what needs attention?").await;
    let prompt = last_prompt_text(&s.fake);
    assert!(
        prompt.contains("mark_landed"),
        "prompt should list the mark_landed op, got:\n{prompt}"
    );
    assert!(
        prompt.contains("update_landing_status"),
        "prompt should list the update_landing_status op, got:\n{prompt}"
    );
    assert!(
        prompt.contains("landing_status=failed"),
        "prompt card context should show landing_status=failed, got:\n{prompt}"
    );
    assert!(
        prompt.contains("board mark-landed") || prompt.contains("mark-landed <card-id>"),
        "prompt should mention the board mark-landed CLI, got:\n{prompt}"
    );
}

// ---------------------------------------------------------------------------
// 8. board CLI: mark-landed + update --landing-status (coordinator token).
// ---------------------------------------------------------------------------

#[tokio::test]
async fn board_cli_mark_landed_and_update_landing_status() {
    let s = setup().await;
    let card_id = card_in_review_with_failed_landing(&s, "CLI landed").await;

    let _ = post_chat_plain(&s, "hello coordinator").await;
    let token = extract_token(&last_prompt_text(&s.fake));

    let (code, stdout, stderr) = run_cli(
        &[
            "mark-landed",
            &card_id,
            "--commit",
            COMMIT,
            "--branch",
            &format!("board/{}", &card_id[..8]),
            "--reason",
            "merged by hand",
        ],
        &token,
        &s.board_url,
    )
    .await;
    assert_eq!(
        code, 0,
        "board mark-landed should succeed, stderr: {stderr}"
    );
    let marked: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("mark-landed stdout should be JSON ({e}): {stdout}"));
    assert_eq!(
        marked["landing_status"],
        json!("landed"),
        "marked: {marked}"
    );
    assert_eq!(marked["landing_commit"], json!(COMMIT), "marked: {marked}");
    assert_eq!(marked["list_kind"], json!("done"), "marked: {marked}");

    // board update --landing-status failed / clear on a fresh card.
    let card2 = create_card_ok(&s, "CLI pill").await;
    let card2_id = id_of(&card2, "card2");
    let (code, stdout, stderr) = run_cli(
        &[
            "update",
            &card2_id,
            "--landing-status",
            "failed",
            "--landing-commit",
            COMMIT2,
        ],
        &token,
        &s.board_url,
    )
    .await;
    assert_eq!(code, 0, "board update --landing-status failed: {stderr}");
    let updated: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("update stdout should be JSON ({e}): {stdout}"));
    assert_eq!(
        updated["landing_status"],
        json!("failed"),
        "updated: {updated}"
    );
    assert_eq!(
        updated["landing_commit"],
        json!(COMMIT2),
        "updated: {updated}"
    );

    let (code, stdout, stderr) = run_cli(
        &["update", &card2_id, "--landing-status", "clear"],
        &token,
        &s.board_url,
    )
    .await;
    assert_eq!(code, 0, "board update --landing-status clear: {stderr}");
    let cleared: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("update stdout should be JSON ({e}): {stdout}"));
    assert!(cleared["landing_status"].is_null(), "cleared: {cleared}");
}
