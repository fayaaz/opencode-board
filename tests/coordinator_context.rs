//! Coordinator-chat context freshness: follow-up turns must receive a
//! compact delta of board changes made since the coordinator's last
//! turn (created/moved/completed cards, landing changes, agent
//! changes), without re-sending the full system prompt; an expired
//! board CLI token must be re-primed explicitly; and upstream
//! compaction (transcript priming lost) must trigger a full re-prime
//! that says what was retained vs lost. A no-change follow-up must
//! stay compact (token-budget regression guard).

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
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-context-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-context-root-{}",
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

#[derive(Default)]
struct FakeState {
    replies: VecDeque<String>,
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
    State(state): State<Arc<Mutex<FakeState>>>,
    _id: AxumPath<String>,
    headers: HeaderMap,
    _body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    drop(state.lock().expect("fake state lock"));
    Ok(Json(json!({})))
}

async fn fake_session_prompt(
    State(state): State<Arc<Mutex<FakeState>>>,
    _id: AxumPath<String>,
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
    st.prompt_texts.push(text.clone());
    st.messages.push(("user".to_owned(), text));
    if let Some(reply) = st.replies.pop_front() {
        st.messages.push(("assistant".to_owned(), reply));
    }
    Ok(Json(json!({ "data": {} })))
}

async fn fake_session_messages(
    State(state): State<Arc<Mutex<FakeState>>>,
    _id: AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let st = state.lock().expect("fake state lock");
    let total = st.messages.len();
    let data: Vec<Value> = st
        .messages
        .iter()
        .enumerate()
        .rev()
        .map(|(index, (role, text))| {
            let mut item = json!({
                "id": format!("msg_{index}"),
                "role": role,
                "content": [{ "type": "text", "text": text }],
                "time": { "created": 1000.0 + index as f64 },
            });
            if role == "assistant" {
                item["finish"] = json!(if index + 1 == total { "stop" } else { "tool-calls" });
            }
            item
        })
        .collect();
    Ok(Json(json!({ "data": data })))
}

async fn spawn_fake_opencode() -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState::default()));
    let app = Router::new()
        .route("/api/session", post(fake_create_session))
        .route("/api/session/{id}/agent", post(fake_session_agent))
        .route("/api/session/{id}/prompt", post(fake_session_prompt))
        .route("/api/session/{id}/message", get(fake_session_messages))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fake opencode should bind");
    let addr = listener.local_addr().expect("fake opencode local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://127.0.0.1:{}", addr.port()), state)
}

fn queue_replies(fake: &Arc<Mutex<FakeState>>, replies: Vec<String>) {
    fake.lock().expect("fake lock").replies.extend(replies);
}

fn fake_prompt_texts(fake: &Arc<Mutex<FakeState>>) -> Vec<String> {
    fake.lock().expect("fake lock").prompt_texts.clone()
}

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
        Some(payload) => Body::from(serde_json::to_string(payload).expect("payload serializes")),
        None => Body::empty(),
    };
    let (status, headers, bytes) = send(app, builder.body(body).expect("request builds")).await;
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

fn session_cookie_pair(headers: &HeaderMap) -> String {
    let raw = headers
        .get(header::SET_COOKIE)
        .expect("Set-Cookie header")
        .to_str()
        .expect("Set-Cookie UTF-8");
    raw.split(';')
        .map(str::trim)
        .find(|part| part.starts_with("session="))
        .expect("session cookie")
        .to_owned()
}

struct Setup {
    app: Router,
    cookie: String,
    project_id: String,
    db_url: String,
    fake: Arc<Mutex<FakeState>>,
}

async fn setup() -> Setup {
    let root = temp_project_root();
    let dir = project_dir(&root, "alpha");
    let (fake_url, fake) = spawn_fake_opencode().await;
    let db_url = temp_database_url();
    let mut config = Config::for_test(&db_url);
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    config.project_roots = vec![root];
    let app = build_app(config).await.expect("build_app should succeed");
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
    Setup {
        app,
        cookie,
        project_id: project["id"].as_str().expect("project id").to_owned(),
        db_url,
        fake,
    }
}

async fn create_card_ok(s: &Setup, title: &str) -> Value {
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/cards",
        &json!({ "project_id": s.project_id, "title": title, "description": title }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create card {title}: {body}");
    body
}

fn id_of(value: &Value) -> String {
    value["id"].as_str().expect("string id").to_owned()
}

async fn patch_card_ok(s: &Setup, card_id: &str, payload: &Value) {
    let (status, _h, body) = request_json(
        s.app.clone(),
        "PATCH",
        &format!("/api/cards/{card_id}"),
        Some(&s.cookie),
        Some(payload),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "patch card {card_id}: {body}");
}

async fn post_chat(s: &Setup, message: &str) -> (StatusCode, Value) {
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/projects/{}/coordinator-chat", s.project_id),
        &json!({ "message": message }),
        Some(&s.cookie),
    )
    .await;
    (status, body)
}

fn extract_board_token(prompt: &str) -> Option<String> {
    prompt.split("BOARD_TOKEN=").nth(1).map(|rest| {
        rest.chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
    })
}

#[tokio::test]
async fn external_changes_visible_on_followup_as_compact_delta() {
    let s = setup().await;
    let moving = create_card_ok(&s, "Moving card").await;
    let moving_id = id_of(&moving);
    let untouched = create_card_ok(&s, "Untouched seed card").await;
    let untouched_id = id_of(&untouched);
    let landing = create_card_ok(&s, "Landing card").await;
    let landing_id = id_of(&landing);

    queue_replies(&s.fake, vec!["first reply".to_owned(), "second reply".to_owned()]);
    let (status, body) = post_chat(&s, "first turn").await;
    assert_eq!(status, StatusCode::OK, "first turn: {body}");

    // External changes between turns (user / other agents, via the API).
    let external = create_card_ok(&s, "External new card").await;
    let external_id = id_of(&external);
    patch_card_ok(&s, &moving_id, &json!({ "list_kind": "ready" })).await;
    patch_card_ok(
        &s,
        &landing_id,
        &json!({ "landing_status": "failed", "landing_commit": "abc123" }),
    )
    .await;
    let (status, _h, agent) = post_json(
        s.app.clone(),
        &format!("/api/projects/{}/agents", s.project_id),
        &json!({
            "slug": "brand-new-agent",
            "description": "New",
            "provider_id": "opencode-go",
            "model_id": "deepseek-v4.1-flash",
            "max_concurrent": 1,
        }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create agent: {agent}");

    let (status, body) = post_chat(&s, "what changed?").await;
    assert_eq!(status, StatusCode::OK, "second turn: {body}");

    let prompts = fake_prompt_texts(&s.fake);
    assert_eq!(prompts.len(), 2, "prompts: {prompts:?}");
    let turn2 = &prompts[1];
    let lower = turn2.to_lowercase();
    assert!(
        lower.contains("delta") || lower.contains("since your last turn"),
        "turn 2 should be framed as a delta since the last turn, got:\n{turn2}"
    );
    assert!(turn2.contains("External new card"), "turn 2 should name the externally created card, got:\n{turn2}");
    assert!(turn2.contains(&external_id), "turn 2 should carry the new card id, got:\n{turn2}");
    assert!(turn2.contains(&moving_id), "turn 2 should carry the moved card id, got:\n{turn2}");
    assert!(lower.contains("moved") || turn2.contains("ready"), "turn 2 should say the card moved / is ready, got:\n{turn2}");
    assert!(turn2.contains(&landing_id), "turn 2 should carry the landing-changed card, got:\n{turn2}");
    assert!(lower.contains("landing"), "turn 2 should mention the landing change, got:\n{turn2}");
    assert!(turn2.contains("brand-new-agent"), "turn 2 should name the new agent, got:\n{turn2}");
    assert!(turn2.contains("what changed?"), "turn 2 carries the user message, got:\n{turn2}");
    // Compact: no full system prompt resend, no unchanged seed card.
    assert!(
        !turn2.contains("You are the board coordinator"),
        "turn 2 must not resend the full system prompt, got:\n{turn2}"
    );
    assert!(
        !turn2.contains("Untouched seed card") && !turn2.contains(&untouched_id),
        "turn 2 delta must omit unchanged cards, got:\n{turn2}"
    );
    assert!(
        turn2.len() < prompts[0].len(),
        "turn 2 delta ({} chars) should be smaller than the full first prompt ({} chars):\n{turn2}",
        turn2.len(),
        prompts[0].len()
    );
}

#[tokio::test]
async fn expired_token_reprimes_credentials_on_followup() {
    let s = setup().await;
    queue_replies(&s.fake, vec!["first reply".to_owned(), "second reply".to_owned()]);
    let (status, body) = post_chat(&s, "first turn").await;
    assert_eq!(status, StatusCode::OK, "first turn: {body}");

    let prompts1 = fake_prompt_texts(&s.fake);
    let first_token = extract_board_token(&prompts1[0]).expect("first prompt carries a token");

    // Expire every coordinator token (simulates the 24h TTL passing).
    let pool = sqlx::SqlitePool::connect(&s.db_url)
        .await
        .expect("test pool connects");
    sqlx::query("UPDATE api_tokens SET expires_at = '2000-01-01T00:00:00+00:00'")
        .execute(&pool)
        .await
        .expect("expiring tokens succeeds");
    pool.close().await;

    let (status, body) = post_chat(&s, "second turn").await;
    assert_eq!(status, StatusCode::OK, "second turn: {body}");

    let prompts = fake_prompt_texts(&s.fake);
    let turn2 = &prompts[1];
    let lower = turn2.to_lowercase();
    assert!(
        lower.contains("expired") || lower.contains("rotat") || lower.contains("no longer"),
        "turn 2 should tell the coordinator its token expired/rotated, got:\n{turn2}"
    );
    let second_token = extract_board_token(turn2)
        .unwrap_or_else(|| panic!("turn 2 after expiry should carry a fresh BOARD_TOKEN=, got:\n{turn2}"));
    assert_ne!(second_token, first_token, "turn 2 token must be freshly minted, got:\n{turn2}");
    assert!(
        !turn2.contains("You are the board coordinator"),
        "token re-prime must not resend the full system prompt, got:\n{turn2}"
    );
}

#[tokio::test]
async fn upstream_compaction_triggers_full_reprime_with_retained_lost() {
    let s = setup().await;
    let card = create_card_ok(&s, "Surviving card").await;
    let card_id = id_of(&card);
    queue_replies(&s.fake, vec!["first reply".to_owned(), "second reply".to_owned()]);
    let (status, body) = post_chat(&s, "first turn").await;
    assert_eq!(status, StatusCode::OK, "first turn: {body}");

    // Simulate upstream compaction/reset: the upstream transcript loses
    // the priming turn (and everything else) between turns.
    s.fake.lock().expect("fake lock").messages.clear();

    let (status, body) = post_chat(&s, "second turn").await;
    assert_eq!(status, StatusCode::OK, "second turn: {body}");

    let prompts = fake_prompt_texts(&s.fake);
    let turn2 = &prompts[1];
    let lower = turn2.to_lowercase();
    assert!(
        turn2.contains("You are the board coordinator"),
        "after compaction the coordinator must be re-primed with instructions, got:\n{turn2}"
    );
    assert!(turn2.contains(&card_id), "re-prime carries current board state, got:\n{turn2}");
    assert!(
        lower.contains("retain") && lower.contains("lost"),
        "re-prime should say what was retained vs lost, got:\n{turn2}"
    );
    assert!(turn2.contains("BOARD_TOKEN="), "re-prime carries fresh credentials, got:\n{turn2}");
}

#[tokio::test]
async fn no_change_followup_stays_compact_token_budget() {
    let s = setup().await;
    let mut titles = Vec::new();
    for i in 0..30 {
        let title = format!("Seed card number {i} with a reasonably long title");
        create_card_ok(&s, &title).await;
        titles.push(title);
    }
    queue_replies(&s.fake, vec!["first reply".to_owned(), "second reply".to_owned()]);
    let (status, body) = post_chat(&s, "first turn").await;
    assert_eq!(status, StatusCode::OK, "first turn: {body}");
    let (status, body) = post_chat(&s, "second turn").await;
    assert_eq!(status, StatusCode::OK, "second turn: {body}");

    let prompts = fake_prompt_texts(&s.fake);
    assert_eq!(prompts.len(), 2, "prompts: {prompts:?}");
    let turn2 = &prompts[1];
    assert!(
        !turn2.contains("You are the board coordinator"),
        "no-change follow-up must not resend the system prompt, got:\n{turn2}"
    );
    assert!(
        !turn2.contains("BOARD_TOKEN="),
        "no-change follow-up with a valid token must not churn credentials, got:\n{turn2}"
    );
    for title in &titles {
        assert!(
            !turn2.contains(title.as_str()),
            "no-change follow-up must not resend unchanged card {title:?}, got:\n{turn2}"
        );
    }
    assert!(
        turn2.len() + 200 < prompts[0].len(),
        "no-change follow-up ({} chars) must stay well under the full first prompt ({} chars):\n{turn2}",
        turn2.len(),
        prompts[0].len()
    );
}

#[tokio::test]
async fn primed_snapshot_omits_done_cards_and_reports_omitted_done_count() {
    let s = setup().await;
    let active = create_card_ok(&s, "Active backlog card").await;
    let active_id = id_of(&active);
    let done1 = create_card_ok(&s, "Finished card one").await;
    let done1_id = id_of(&done1);
    let done2 = create_card_ok(&s, "Finished card two").await;
    let done2_id = id_of(&done2);

    // Move two cards to Done before the first priming turn.
    patch_card_ok(&s, &done1_id, &json!({ "list_kind": "done" })).await;
    patch_card_ok(&s, &done2_id, &json!({ "list_kind": "done" })).await;

    queue_replies(&s.fake, vec!["ack".to_owned()]);
    let (status, body) = post_chat(&s, "first turn").await;
    assert_eq!(status, StatusCode::OK, "first turn: {body}");

    let prompts = fake_prompt_texts(&s.fake);
    assert_eq!(prompts.len(), 1, "prompts: {prompts:?}");
    let turn1 = &prompts[0];

    // Non-done cards remain present (snapshot line shape preserved).
    assert!(
        turn1.contains(&active_id) && turn1.contains("Active backlog card"),
        "active backlog card must remain in snapshot, got:\n{turn1}"
    );
    // Line should still be the normal card-line shape for a backlog card.
    assert!(
        turn1.contains("- [backlog]")
            && turn1.contains(&format!("{active_id} \"Active backlog card\"")),
        "active card line should keep its normal shape, got:\n{turn1}"
    );

    // Done cards are omitted entirely from the snapshot (no per-Done lines).
    assert!(
        !turn1.contains(&done1_id),
        "done card 1 id must be omitted from the coordinator snapshot, got:\n{turn1}"
    );
    assert!(
        !turn1.contains(&done2_id),
        "done card 2 id must be omitted from the coordinator snapshot, got:\n{turn1}"
    );
    assert!(
        !turn1.contains("Finished card one") && !turn1.contains("Finished card two"),
        "done card titles must be omitted from the coordinator snapshot, got:\n{turn1}"
    );
    assert!(
        !turn1.contains("- [done]"),
        "snapshot must not emit per-card [done] lines, got:\n{turn1}"
    );

    // A single summary count replaces the omitted Done cards.
    let lower = turn1.to_lowercase();
    assert!(
        lower.contains("omitted") && lower.contains("2") && lower.contains("done"),
        "snapshot should include a done-omission summary count (e.g. '+2 done, omitted'), got:\n{turn1}"
    );
}

#[tokio::test]
async fn done_transition_drops_from_snapshot_without_full_reprime_and_reprime_does_not_resurrect_done(
) {
    let s = setup().await;
    let moving = create_card_ok(&s, "Card moving to done").await;
    let moving_id = id_of(&moving);
    let anchor = create_card_ok(&s, "Anchor backlog card").await;
    let anchor_id = id_of(&anchor);

    queue_replies(
        &s.fake,
        vec![
            "first reply".to_owned(),
            "second reply".to_owned(),
            "third reply".to_owned(),
        ],
    );
    let (status, body) = post_chat(&s, "first turn").await;
    assert_eq!(status, StatusCode::OK, "first turn: {body}");

    // Move the card to Done between turns (external/user action).
    patch_card_ok(&s, &moving_id, &json!({ "list_kind": "done" })).await;

    let (status, body) = post_chat(&s, "what changed?").await;
    assert_eq!(status, StatusCode::OK, "second turn: {body}");

    let prompts = fake_prompt_texts(&s.fake);
    assert_eq!(prompts.len(), 2, "prompts after 2 turns: {prompts:?}");
    let turn2 = &prompts[1];
    let lower2 = turn2.to_lowercase();
    // The transition turn must not trigger a spurious full re-prime.
    assert!(
        !turn2.contains("You are the board coordinator"),
        "move-to-done follow-up must stay a delta (no full re-prime), got:\n{turn2}"
    );
    assert!(
        lower2.contains("delta") || lower2.contains("since your last turn"),
        "move-to-done follow-up should be framed as a delta, got:\n{turn2}"
    );
    // The delta should report completion/move-to-done, not a spurious deletion.
    assert!(
        !lower2.contains("deleted"),
        "move-to-done must not be reported as a deletion, got:\n{turn2}"
    );
    assert!(
        (lower2.contains("moved") && lower2.contains("done")) || lower2.contains("completed"),
        "delta should report the card moved to done/completed, got:\n{turn2}"
    );

    // Force a full re-prime (simulates upstream compaction/reset).
    s.fake.lock().expect("fake lock").messages.clear();
    let (status, body) = post_chat(&s, "after compaction").await;
    assert_eq!(status, StatusCode::OK, "third turn: {body}");

    let prompts = fake_prompt_texts(&s.fake);
    assert_eq!(prompts.len(), 3, "prompts after 3 turns: {prompts:?}");
    let turn3 = &prompts[2];
    let lower3 = turn3.to_lowercase();
    assert!(
        turn3.contains("You are the board coordinator"),
        "after compaction the coordinator must be re-primed, got:\n{turn3}"
    );
    // Re-priming must not resurrect Done entries as active snapshot cards.
    assert!(
        !turn3.contains(&moving_id),
        "re-prime must not resurrect the done card id, got:\n{turn3}"
    );
    assert!(
        !turn3.contains("Card moving to done"),
        "re-prime must not resurrect the done card title, got:\n{turn3}"
    );
    assert!(
        !turn3.contains("- [done]"),
        "re-prime must not emit per-card [done] lines, got:\n{turn3}"
    );
    // The done omission summary count should still be present.
    assert!(
        lower3.contains("omitted") && lower3.contains("1") && lower3.contains("done"),
        "re-prime should include a done-omission summary count, got:\n{turn3}"
    );
    // Non-done cards remain present.
    assert!(
        turn3.contains(&anchor_id) && turn3.contains("Anchor backlog card"),
        "active backlog card must remain present after re-prime, got:\n{turn3}"
    );
}
