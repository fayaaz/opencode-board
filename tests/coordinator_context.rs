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
    dir: PathBuf,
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
        dir,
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

    queue_replies(
        &s.fake,
        vec!["first reply".to_owned(), "second reply".to_owned()],
    );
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
    let agents_dir = s.dir.join(".opencode").join("agents");
    std::fs::create_dir_all(&agents_dir).expect("agents dir");
    std::fs::write(agents_dir.join("brand-new-agent.md"), "---\ndescription: New\nmodel: opencode-go/deepseek-v4.1-flash\nmax_concurrent: 1\n---\n\nNew agent.\n").expect("agent file");
    let (status, _h, sync) = post_json(
        s.app.clone(),
        &format!("/api/projects/{}/agents/sync", s.project_id),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "sync agents: {sync}");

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
    assert!(
        turn2.contains("External new card"),
        "turn 2 should name the externally created card, got:\n{turn2}"
    );
    assert!(
        turn2.contains(&external_id),
        "turn 2 should carry the new card id, got:\n{turn2}"
    );
    assert!(
        turn2.contains(&moving_id),
        "turn 2 should carry the moved card id, got:\n{turn2}"
    );
    assert!(
        lower.contains("moved") || turn2.contains("ready"),
        "turn 2 should say the card moved / is ready, got:\n{turn2}"
    );
    assert!(
        turn2.contains(&landing_id),
        "turn 2 should carry the landing-changed card, got:\n{turn2}"
    );
    assert!(
        lower.contains("landing"),
        "turn 2 should mention the landing change, got:\n{turn2}"
    );
    assert!(
        turn2.contains("brand-new-agent"),
        "turn 2 should name the new agent, got:\n{turn2}"
    );
    assert!(
        turn2.contains("what changed?"),
        "turn 2 carries the user message, got:\n{turn2}"
    );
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
    queue_replies(
        &s.fake,
        vec!["first reply".to_owned(), "second reply".to_owned()],
    );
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
    let second_token = extract_board_token(turn2).unwrap_or_else(|| {
        panic!("turn 2 after expiry should carry a fresh BOARD_TOKEN=, got:\n{turn2}")
    });
    assert_ne!(
        second_token, first_token,
        "turn 2 token must be freshly minted, got:\n{turn2}"
    );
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
    queue_replies(
        &s.fake,
        vec!["first reply".to_owned(), "second reply".to_owned()],
    );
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
    assert!(
        turn2.contains(&card_id),
        "re-prime carries current board state, got:\n{turn2}"
    );
    assert!(
        lower.contains("retain") && lower.contains("lost"),
        "re-prime should say what was retained vs lost, got:\n{turn2}"
    );
    assert!(
        turn2.contains("BOARD_TOKEN="),
        "re-prime carries fresh credentials, got:\n{turn2}"
    );
}

#[tokio::test]
async fn upstream_compaction_reprime_hides_instructions_from_visible_system_context() {
    let s = setup().await;
    let card = create_card_ok(&s, "Surviving card").await;
    let card_id = id_of(&card);
    queue_replies(
        &s.fake,
        vec!["first reply".to_owned(), "second reply".to_owned()],
    );
    let (status, first_body) = post_chat(&s, "first turn").await;
    assert_eq!(status, StatusCode::OK, "first turn: {first_body}");

    // First priming is unchanged: upstream gets the full instructions and
    // the visible system_context still carries them.
    let prompts_after_first = fake_prompt_texts(&s.fake);
    assert_eq!(
        prompts_after_first.len(),
        1,
        "prompts: {prompts_after_first:?}"
    );
    assert!(
        prompts_after_first[0].contains("You are the board coordinator"),
        "first (new-session) priming must send full instructions upstream, got:\n{}",
        prompts_after_first[0]
    );
    let first_context = first_body["system_context"].as_str().unwrap_or_else(|| {
        panic!("first response should include string system_context: {first_body}")
    });
    assert!(
        first_context.contains("You are the board coordinator"),
        "first-turn system_context must still contain the coordinator instructions, got:\n{first_context}"
    );

    // Simulate upstream compaction/reset: the upstream transcript loses
    // the priming turn (and everything else) between turns.
    s.fake.lock().expect("fake lock").messages.clear();

    let (status, body) = post_chat(&s, "second turn").await;
    assert_eq!(status, StatusCode::OK, "second turn: {body}");

    // Upstream continuity is preserved: the re-prime prompt still carries
    // the full instructions, the current board snapshot/card and the
    // retained/lost context note.
    let prompts = fake_prompt_texts(&s.fake);
    assert_eq!(prompts.len(), 2, "prompts: {prompts:?}");
    let turn2 = &prompts[1];
    let lower = turn2.to_lowercase();
    assert!(
        turn2.contains("You are the board coordinator"),
        "after compaction the coordinator must still be re-primed upstream with instructions, got:\n{turn2}"
    );
    assert!(
        turn2.contains(&card_id),
        "re-prime upstream prompt must carry the current card/snapshot, got:\n{turn2}"
    );
    assert!(
        lower.contains("retain") && lower.contains("lost"),
        "re-prime upstream prompt should say what was retained vs lost, got:\n{turn2}"
    );
    assert!(
        turn2.contains("Context note: this coordinator session was re-primed"),
        "re-prime upstream prompt must carry the re-prime context note, got:\n{turn2}"
    );

    // But the visible system_context (optimistic/display note) must omit
    // the internal priming instructions block on a re-prime turn, while
    // keeping the visible re-prime board context.
    let context = body["system_context"]
        .as_str()
        .unwrap_or_else(|| panic!("second response should include string system_context: {body}"));
    assert!(
        !context.contains("You are the board coordinator"),
        "re-prime system_context must NOT contain the coordinator instructions, got:\n{context}"
    );
    assert!(
        !context.contains("Valid list_kind values"),
        "re-prime system_context must NOT contain the instructions tail (Valid list_kind values), got:\n{context}"
    );
    assert!(
        context.contains("Project:"),
        "re-prime system_context should start at the Project: line with visible board context, got:\n{context}"
    );
    assert!(
        context.contains("Context note: this coordinator session was re-primed"),
        "re-prime system_context must keep the visible re-prime context note, got:\n{context}"
    );
    assert!(
        context.contains(&card_id),
        "re-prime system_context must keep the board snapshot card id, got:\n{context}"
    );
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
    queue_replies(
        &s.fake,
        vec!["first reply".to_owned(), "second reply".to_owned()],
    );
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

/// All persisted `primed_snapshot_json` payloads for this project.
async fn primed_snapshot_jsons(s: &Setup) -> Vec<String> {
    use sqlx::Row as _;
    let pool = sqlx::SqlitePool::connect(&s.db_url)
        .await
        .expect("test pool connects");
    let rows = sqlx::query(
        "SELECT primed_snapshot_json FROM coordinator_chat_sessions \
         WHERE project_id = ? AND primed_snapshot_json IS NOT NULL",
    )
    .bind(&s.project_id)
    .fetch_all(&pool)
    .await
    .expect("primed snapshots load");
    pool.close().await;
    rows.iter()
        .map(|row| {
            row.get::<Option<String>, _>("primed_snapshot_json")
                .unwrap_or_default()
        })
        .collect()
}

#[tokio::test]
async fn priming_snapshot_omits_done_cards_with_count_summary() {
    let s = setup().await;
    let actionable = create_card_ok(&s, "Actionable priming card").await;
    let actionable_id = id_of(&actionable);
    let actionable_ticket_key = actionable["ticket_key"]
        .as_str()
        .expect("created card carries a ticket_key")
        .to_owned();
    patch_card_ok(
        &s,
        &actionable_id,
        &json!({ "landing_status": "failed", "landing_commit": "abc123" }),
    )
    .await;
    let done_one = create_card_ok(&s, "First finished priming card").await;
    let done_one_id = id_of(&done_one);
    patch_card_ok(&s, &done_one_id, &json!({ "list_kind": "done" })).await;
    let done_two = create_card_ok(&s, "Second finished priming card").await;
    let done_two_id = id_of(&done_two);
    patch_card_ok(&s, &done_two_id, &json!({ "list_kind": "done" })).await;

    queue_replies(
        &s.fake,
        vec!["first reply".to_owned(), "second reply".to_owned()],
    );
    let (status, body) = post_chat(&s, "first turn").await;
    assert_eq!(status, StatusCode::OK, "first turn: {body}");

    let prompts = fake_prompt_texts(&s.fake);
    let turn1 = &prompts[0];
    // Non-done snapshot lines stay byte-compatible (landing fields intact).
    let expected_line = format!(
        "- [backlog] {} {} \"Actionable priming card\" landing_status=failed landing_commit=abc123",
        actionable_ticket_key, actionable_id
    );
    assert!(
        turn1.contains(&expected_line),
        "priming snapshot should keep the actionable card line byte-compatible, expected {expected_line:?} in:\n{turn1}"
    );
    // Done cards are omitted entirely except for a single count summary.
    for (id, title) in [
        (&done_one_id, "First finished priming card"),
        (&done_two_id, "Second finished priming card"),
    ] {
        assert!(
            !turn1.contains(id.as_str()) && !turn1.contains(title),
            "priming snapshot must omit done card {title} ({id}), got:\n{turn1}"
        );
    }
    assert!(
        turn1.contains("+2 done, omitted"),
        "priming snapshot should carry a single done count summary, got:\n{turn1}"
    );

    // The persisted primed snapshot must not grow with done cards either.
    let snapshots = primed_snapshot_jsons(&s).await;
    assert!(
        !snapshots.is_empty(),
        "a primed snapshot should be persisted"
    );
    for snapshot in &snapshots {
        assert!(
            !snapshot.contains(&done_one_id) && !snapshot.contains("First finished priming card"),
            "persisted primed snapshot must omit done cards, got: {snapshot}"
        );
        assert!(
            !snapshot.contains(&done_two_id) && !snapshot.contains("Second finished priming card"),
            "persisted primed snapshot must omit done cards, got: {snapshot}"
        );
        assert!(
            snapshot.contains(&actionable_id),
            "persisted primed snapshot should keep actionable cards, got: {snapshot}"
        );
    }

    // A no-change follow-up stays a compact (empty) delta: the done count
    // must not churn into a delta line or a spurious full re-prime.
    let (status, body) = post_chat(&s, "second turn").await;
    assert_eq!(status, StatusCode::OK, "second turn: {body}");
    let prompts = fake_prompt_texts(&s.fake);
    let turn2 = &prompts[1];
    assert!(
        !turn2.contains("Lists/cards:") && !turn2.contains("You are the board coordinator"),
        "no-change follow-up must not re-prime, got:\n{turn2}"
    );
    assert!(
        !turn2.contains("+2 done, omitted")
            && !turn2.contains(&done_one_id)
            && !turn2.contains("First finished priming card"),
        "no-change follow-up must not repeat the done count summary or done cards, got:\n{turn2}"
    );
}

#[tokio::test]
async fn moving_card_to_done_drops_from_snapshot_as_completed_delta() {
    let s = setup().await;
    let soon_done = create_card_ok(&s, "Soon done card").await;
    let soon_done_id = id_of(&soon_done);
    let untouched = create_card_ok(&s, "Still actionable card").await;
    let untouched_id = id_of(&untouched);

    queue_replies(
        &s.fake,
        vec![
            "first reply".to_owned(),
            "second reply".to_owned(),
            "third reply".to_owned(),
            "re-primed reply".to_owned(),
        ],
    );
    let (status, body) = post_chat(&s, "first turn").await;
    assert_eq!(status, StatusCode::OK, "first turn: {body}");

    patch_card_ok(
        &s,
        &soon_done_id,
        &json!({
            "list_kind": "done",
            "landing_status": "landed",
            "landing_commit": "def456",
        }),
    )
    .await;

    let (status, body) = post_chat(&s, "what changed?").await;
    assert_eq!(status, StatusCode::OK, "second turn: {body}");
    let prompts = fake_prompt_texts(&s.fake);
    let turn2 = &prompts[1];
    let lower = turn2.to_lowercase();
    assert!(
        lower.contains("delta") || lower.contains("since your last turn"),
        "moving to done should surface as a delta, not a full re-prime, got:\n{turn2}"
    );
    assert!(
        !turn2.contains("Lists/cards:") && !turn2.contains("You are the board coordinator"),
        "moving to done must not trigger a spurious full re-prime, got:\n{turn2}"
    );
    assert!(
        turn2.contains(&soon_done_id) && lower.contains("completed"),
        "delta should report the card as completed into done, got:\n{turn2}"
    );
    assert!(
        !lower.contains("deleted"),
        "a card moving to done must not be reported as deleted, got:\n{turn2}"
    );

    // Next turn: the done card is gone from the snapshot machinery entirely.
    let (status, body) = post_chat(&s, "third turn").await;
    assert_eq!(status, StatusCode::OK, "third turn: {body}");
    let prompts = fake_prompt_texts(&s.fake);
    let turn3 = &prompts[2];
    assert!(
        !turn3.contains(&soon_done_id) && !turn3.contains("Soon done card"),
        "done card must drop out of later turns, got:\n{turn3}"
    );
    assert!(
        !turn3.contains("Lists/cards:"),
        "done card dropping out must not re-prime, got:\n{turn3}"
    );

    // A forced re-prime (upstream compaction) must not resurrect it.
    s.fake.lock().expect("fake lock").messages.clear();
    let (status, body) = post_chat(&s, "after compaction").await;
    assert_eq!(status, StatusCode::OK, "re-primed turn: {body}");
    let prompts = fake_prompt_texts(&s.fake);
    let turn4 = &prompts[3];
    assert!(
        turn4.contains("You are the board coordinator") && turn4.contains("Lists/cards:"),
        "compaction should trigger a full re-prime, got:\n{turn4}"
    );
    assert!(
        !turn4.contains(&soon_done_id) && !turn4.contains("Soon done card"),
        "re-prime must not resurrect done cards, got:\n{turn4}"
    );
    assert!(
        turn4.contains("+1 done, omitted"),
        "re-prime should summarise omitted done cards as a count, got:\n{turn4}"
    );
    assert!(
        turn4.contains(&untouched_id),
        "re-prime should still list actionable cards, got:\n{turn4}"
    );
}

#[tokio::test]
async fn followup_response_exposes_board_context_separately_from_user_message() {
    let s = setup().await;
    let card = create_card_ok(&s, "Context-visible card").await;
    let card_id = id_of(&card);

    queue_replies(
        &s.fake,
        vec!["first reply".to_owned(), "second reply".to_owned()],
    );
    let (status, body) = post_chat(&s, "first turn").await;
    assert_eq!(status, StatusCode::OK, "first turn: {body}");

    // External board change -> second turn carries a delta.
    patch_card_ok(&s, &card_id, &json!({ "list_kind": "ready" })).await;
    let (status, body) = post_chat(&s, "redeploy the app").await;
    assert_eq!(status, StatusCode::OK, "second turn: {body}");

    let context = body["system_context"]
        .as_str()
        .unwrap_or_else(|| panic!("response should include string system_context: {body}"));
    assert!(
        context.contains("Board changes since your last turn (delta):")
            && context.contains(&card_id),
        "system_context should carry the board delta for the optimistic note, got:\n{context}"
    );
    assert!(
        !context.contains("User message:") && !context.contains("redeploy the app"),
        "system_context must not include the user message/marker, got:\n{context}"
    );
}

#[tokio::test]
async fn missing_stored_reply_is_detected_as_divergence_and_reconciled() {
    let s = setup().await;
    let card = create_card_ok(&s, "Divergence-visible card").await;
    let card_id = id_of(&card);

    queue_replies(
        &s.fake,
        vec!["first reply".to_owned(), "second reply".to_owned()],
    );
    let (status, body) = post_chat(&s, "first turn").await;
    assert_eq!(status, StatusCode::OK, "first turn: {body}");

    // Simulate a stored-transcript loss: the upstream session still has
    // the assistant reply, but the board's stored coordinator message is
    // gone (so no coordinator body is stored for this session).
    let pool = sqlx::SqlitePool::connect(&s.db_url)
        .await
        .expect("test pool connects");
    let deleted =
        sqlx::query("DELETE FROM chat_messages WHERE project_id = ? AND role = 'coordinator'")
            .bind(&s.project_id)
            .execute(&pool)
            .await
            .expect("deleting stored coordinator reply succeeds");
    assert!(
        deleted.rows_affected() > 0,
        "a stored coordinator reply existed"
    );
    pool.close().await;

    let (status, body) = post_chat(&s, "second turn").await;
    assert_eq!(status, StatusCode::OK, "second turn: {body}");

    let prompts = fake_prompt_texts(&s.fake);
    let turn2 = &prompts[1];
    let lower = turn2.to_lowercase();
    assert!(
        lower.contains("transcript divergence"),
        "a stored/upstream divergence must be surfaced to the coordinator, got:\n{turn2}"
    );
    assert!(
        turn2.contains("Lists/cards:") && turn2.contains(&card_id),
        "divergence reconciliation should carry a fresh board snapshot with current cards, got:\n{turn2}"
    );
    assert!(
        !turn2.contains("You are the board coordinator"),
        "divergence reconciliation must not resend the full system prompt, got:\n{turn2}"
    );
    assert!(
        turn2.contains("second turn"),
        "turn 2 still carries the user message, got:\n{turn2}"
    );
}

#[tokio::test]
async fn priming_turn_includes_project_settings_without_duplicate_review_settings() {
    let s = setup().await;
    queue_replies(&s.fake, vec!["first reply".to_owned()]);
    let (status, body) = post_chat(&s, "first turn").await;
    assert_eq!(status, StatusCode::OK, "first turn: {body}");

    let prompts = fake_prompt_texts(&s.fake);
    assert_eq!(prompts.len(), 1, "prompts: {prompts:?}");
    let turn1 = &prompts[0];
    assert!(
        turn1.contains("Project settings:"),
        "priming turn should include the full Project settings block, got:\n{turn1}"
    );
    let compact: String = turn1.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(
        compact.contains("\"review\":{") && compact.contains("\"mode\":\"human\""),
        "review settings should be inside the single Project settings block, got:\n{turn1}"
    );
    assert!(
        !turn1.contains("Review workflow settings:"),
        "priming turn must not duplicate review settings under a separate \
         'Review workflow settings:' key (review is already inside Project settings), got:\n{turn1}"
    );
    assert_eq!(
        turn1.matches("\"workflow_prompted\"").count(),
        1,
        "priming turn should carry exactly one full project settings payload, got:\n{turn1}"
    );
}

#[tokio::test]
async fn unchanged_followup_omits_project_settings() {
    let s = setup().await;
    queue_replies(
        &s.fake,
        vec!["first reply".to_owned(), "second reply".to_owned()],
    );
    let (status, body) = post_chat(&s, "first turn").await;
    assert_eq!(status, StatusCode::OK, "first turn: {body}");
    let (status, body) = post_chat(&s, "second turn").await;
    assert_eq!(status, StatusCode::OK, "second turn: {body}");

    let prompts = fake_prompt_texts(&s.fake);
    assert_eq!(prompts.len(), 2, "prompts: {prompts:?}");
    assert!(
        prompts[0].contains("Project settings:"),
        "sanity: priming turn should include Project settings, got:\n{}",
        prompts[0]
    );
    let turn2 = &prompts[1];
    assert!(
        !turn2.contains("Project settings:")
            && !turn2.contains("Project settings changed")
            && !turn2.contains("\"workflow_prompted\""),
        "unchanged follow-up must not resend the full Project settings block \
         (settings were already sent on the priming turn and did not change), got:\n{turn2}"
    );
    assert!(
        !turn2.contains("Review workflow settings:"),
        "unchanged follow-up must not contain a duplicate Review workflow settings block, got:\n{turn2}"
    );
}

#[tokio::test]
async fn changed_settings_followup_surfaces_project_settings_delta() {
    let s = setup().await;
    queue_replies(
        &s.fake,
        vec!["first reply".to_owned(), "second reply".to_owned()],
    );
    let (status, body) = post_chat(&s, "first turn").await;
    assert_eq!(status, StatusCode::OK, "first turn: {body}");

    // External project-settings change between turns (via the settings API).
    let (status, _h, patched) = request_json(
        s.app.clone(),
        "PATCH",
        &format!("/api/projects/{}/settings", s.project_id),
        Some(&s.cookie),
        Some(&json!({
            "review": { "mode": "hybrid", "reviewer_model": "claude-sonnet-5" }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "PATCH project settings: {patched}");
    assert_eq!(
        patched["review"]["mode"],
        json!("hybrid"),
        "patched settings: {patched}"
    );

    let (status, body) = post_chat(&s, "second turn").await;
    assert_eq!(status, StatusCode::OK, "second turn: {body}");

    let prompts = fake_prompt_texts(&s.fake);
    assert_eq!(prompts.len(), 2, "prompts: {prompts:?}");
    let turn2 = &prompts[1];
    let lower = turn2.to_lowercase();
    let compact: String = turn2.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(
        compact.contains("\"mode\":\"hybrid\"")
            || (lower.contains("hybrid")
                && (lower.contains("settings") || lower.contains("review"))),
        "follow-up after a settings change should surface the updated settings \
         (new review mode 'hybrid' visible in a settings/review delta), got:\n{turn2}"
    );
    assert!(
        !turn2.contains("Review workflow settings:"),
        "changed-settings follow-up must not duplicate review settings under a \
         separate 'Review workflow settings:' key, got:\n{turn2}"
    );
    assert!(
        turn2.matches("\"workflow_prompted\"").count() <= 1,
        "changed-settings follow-up should surface the settings delta at most \
         once, not as repeated full Project settings blocks, got:\n{turn2}"
    );
}

#[tokio::test]
async fn upstream_compaction_without_stored_messages_hides_instructions() {
    // Recurrence of OPENCO-143: a coordinator session can point at an
    // upstream session with history while the board stores no chat messages
    // for it (session switch/import, archived transcript, recovered turn).
    // After upstream compaction this is still a re-prime: upstream must
    // receive the full instructions for continuity, but they are internal
    // priming and must never be rendered as visible board context.
    let s = setup().await;
    queue_replies(
        &s.fake,
        vec!["first reply".to_owned(), "second reply".to_owned()],
    );
    let (status, first_body) = post_chat(&s, "first turn").await;
    assert_eq!(status, StatusCode::OK, "first turn: {first_body}");

    let pool = sqlx::SqlitePool::connect(&s.db_url)
        .await
        .expect("test pool connects");
    sqlx::query("DELETE FROM chat_messages")
        .execute(&pool)
        .await
        .expect("clearing stored messages succeeds");
    pool.close().await;

    // Upstream compaction/reset: the transcript loses the priming turn.
    s.fake.lock().expect("fake lock").messages.clear();

    let (status, body) = post_chat(&s, "second turn").await;
    assert_eq!(status, StatusCode::OK, "second turn: {body}");

    let prompts = fake_prompt_texts(&s.fake);
    assert_eq!(prompts.len(), 2, "prompts: {prompts:?}");
    let turn2 = &prompts[1];
    assert!(
        turn2.contains("You are the board coordinator"),
        "the coordinator contract must still be sent upstream after compaction, got:\n{turn2}"
    );
    assert!(
        turn2.contains("Context note: this coordinator session was re-primed"),
        "a re-prime without stored messages must carry the re-prime context note \
         (the visible-transcript anchor), got:\n{turn2}"
    );

    let context = body["system_context"]
        .as_str()
        .unwrap_or_else(|| panic!("second response should include string system_context: {body}"));
    assert!(
        !context.contains("You are the board coordinator"),
        "re-prime system_context must NOT contain the coordinator instructions, got:\n{context}"
    );
    assert!(
        !context.contains("Valid list_kind values"),
        "re-prime system_context must NOT contain the instructions tail (Valid list_kind values), got:\n{context}"
    );
    assert!(
        context.contains("Project:"),
        "re-prime system_context should start at the Project: line with visible board context, got:\n{context}"
    );
    assert!(
        context.contains("Context note: this coordinator session was re-primed"),
        "re-prime system_context must keep the visible re-prime context note, got:\n{context}"
    );
}

#[tokio::test]
async fn first_prime_of_a_new_local_session_keeps_instructions_visible() {
    // Guard for the re-prime rule above: a brand-new local coordinator
    // session (new upstream session) is a first prime, not a re-prime.
    let s = setup().await;
    queue_replies(
        &s.fake,
        vec!["first reply".to_owned(), "second reply".to_owned()],
    );
    let (status, first_body) = post_chat(&s, "first turn").await;
    assert_eq!(status, StatusCode::OK, "first turn: {first_body}");

    let (status, _h, created) = post_json(
        s.app.clone(),
        &format!("/api/projects/{}/coordinator-chat/sessions", s.project_id),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "new coordinator session: {created}"
    );
    let new_local_id = created["id"]
        .as_str()
        .or_else(|| created["session"]["id"].as_str())
        .unwrap_or_else(|| panic!("new session response should name its id: {created}"))
        .to_owned();

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/projects/{}/coordinator-chat", s.project_id),
        &json!({ "message": "hello new session", "coordinator_session_id": new_local_id }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "new-session turn: {body}");

    let prompts = fake_prompt_texts(&s.fake);
    let turn = prompts.last().expect("a prompt was sent");
    assert!(
        turn.contains("You are the board coordinator"),
        "a new upstream session still receives the full priming prompt, got:\n{turn}"
    );
    assert!(
        !turn.contains("Context note: this coordinator session was re-primed"),
        "a genuinely new session is a first prime, not a re-prime, got:\n{turn}"
    );
    let context = body["system_context"]
        .as_str()
        .unwrap_or_else(|| panic!("response should include string system_context: {body}"));
    assert!(
        context.contains("You are the board coordinator"),
        "first-prime system_context keeps the instructions visible (unchanged behaviour), got:\n{context}"
    );
}

#[tokio::test]
async fn session_switch_reprime_hides_instructions_from_visible_system_context() {
    // A session switch activates a local coordinator session that points at
    // an existing upstream session but stores no messages of its own. After
    // compaction, the full instructions still go upstream (continuity) but
    // must not become visible board context (OPENCO-143 recurrence).
    let s = setup().await;
    queue_replies(
        &s.fake,
        vec!["first reply".to_owned(), "second reply".to_owned()],
    );
    let (status, first_body) = post_chat(&s, "first turn").await;
    assert_eq!(status, StatusCode::OK, "first turn: {first_body}");
    let upstream_id = first_body["session_id"]
        .as_str()
        .expect("first response should name the upstream session")
        .to_owned();

    let pool = sqlx::SqlitePool::connect(&s.db_url)
        .await
        .expect("test pool connects");
    sqlx::query(
        "INSERT INTO coordinator_chat_sessions \
         (id, project_id, session_id, title, is_active, created_at, updated_at) \
         VALUES ('switched-session', ?, ?, NULL, 0, ?, ?)",
    )
    .bind(&s.project_id)
    .bind(&upstream_id)
    .bind("2026-01-01T00:00:00+00:00")
    .bind("2026-01-01T00:00:00+00:00")
    .execute(&pool)
    .await
    .expect("seeding a switched coordinator session succeeds");
    pool.close().await;

    // Upstream compaction/reset after the switch.
    s.fake.lock().expect("fake lock").messages.clear();

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/projects/{}/coordinator-chat", s.project_id),
        &json!({ "message": "after switch", "coordinator_session_id": "switched-session" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "switched turn: {body}");

    let prompts = fake_prompt_texts(&s.fake);
    assert_eq!(prompts.len(), 2, "prompts: {prompts:?}");
    let turn2 = &prompts[1];
    assert!(
        turn2.contains("You are the board coordinator"),
        "the switched session must still be re-primed upstream, got:\n{turn2}"
    );
    assert!(
        turn2.contains("Context note: this coordinator session was re-primed"),
        "the switched re-prime must carry the visible-transcript anchor note, got:\n{turn2}"
    );

    let context = body["system_context"].as_str().unwrap_or_else(|| {
        panic!("switched response should include string system_context: {body}")
    });
    assert!(
        !context.contains("You are the board coordinator"),
        "switched re-prime system_context must NOT contain the coordinator instructions, got:\n{context}"
    );
    assert!(
        context.contains("Project:"),
        "switched re-prime system_context should keep the board snapshot, got:\n{context}"
    );
}
