//! RED-phase tests: linked-card context in agent dispatch prompts and
//! coordinator snapshots, plus coordinator `board-actions` link ops.
//!
//! Contract under test:
//! 1. Dispatch: a dispatched card with links gets a `Card links:` section
//!    in the prompt sent to its host session, one line per link carrying
//!    relation, direction (from the dispatched card's perspective), the
//!    linked card's ticket_key/title and current list kind/status
//!    (including `done`), with a clear `missing` marker for a link whose
//!    other card no longer exists. A linkless card's dispatch prompt has
//!    NO `Card links:` section (unchanged behaviour).
//! 2. Coordinator snapshot: the priming snapshot prompt and the persisted
//!    `primed_snapshot_json` carry compact link context per card
//!    (relation, direction, linked ticket_key/title, list kind/status
//!    incl. `done`); `cards[].links` objects carry at least `relation`,
//!    `direction`, `card_id`, `ticket_key`, `title`, `list_kind`,
//!    `status`, `missing`. Linkless card lines stay byte-compatible. A
//!    link added between turns surfaces on the next turn.
//! 3. Coordinator board-actions: `link_cards` (source via `card_id` or the
//!    `source`/`source_card_id` alias, either as id or ticket_key; target
//!    as id or ticket_key; arbitrary non-empty relation) creates the link
//!    with status ok; `unlink_cards` (`card_id` + `link_id`) removes a
//!    link involving that card. Invalid/unknown/duplicate inputs produce
//!    per-action errors, persist nothing, and never crash the turn.
//!
//! Harness mirrors tests/coordinator_context.rs (fake OpenCode with
//! Basic-auth assertion, replies queue, coordinator-chat capture) extended
//! with the dispatch routes from tests/checklist.rs, and
//! tests/card_links.rs for link CRUD helpers.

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
        "opencode-board-card-links-context-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-card-links-context-root-{}",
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
    let id = format!("ses_{n}");
    // Both the bare and enveloped shapes, so coordinator capture and
    // dispatch session creation both parse the id.
    Ok(Json(json!({ "id": id, "data": { "id": id } })))
}

async fn fake_ok_auth(headers: HeaderMap) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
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
        .and_then(|v| {
            v.get("text")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    v.get("parts")
                        .and_then(Value::as_array)
                        .map(|parts| {
                            parts
                                .iter()
                                .filter_map(|p| p.get("text").and_then(Value::as_str))
                                .collect::<Vec<_>>()
                                .join("")
                        })
                        .filter(|s| !s.is_empty())
                })
        })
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

async fn fake_empty_list(headers: HeaderMap) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!({ "data": [] })))
}

async fn spawn_fake_opencode() -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState::default()));
    let app = Router::new()
        .route(
            "/api/session",
            post(fake_create_session).get(fake_empty_list),
        )
        .route("/api/session/active", get(fake_empty_list))
        .route("/api/session/{id}/agent", post(fake_ok_auth))
        .route("/api/session/{id}/model", post(fake_ok_auth))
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

/// The prompt that carried `needle` (e.g. a dispatch prompt for a titled
/// task), or a panic naming every prompt seen.
fn prompt_containing(fake: &Arc<Mutex<FakeState>>, needle: &str) -> String {
    let prompts = fake_prompt_texts(fake);
    prompts
        .iter()
        .find(|p| p.contains(needle))
        .cloned()
        .unwrap_or_else(|| panic!("no prompt should contain {needle:?}, prompts: {prompts:?}"))
}

/// Assert some single line of `text` carries all of `tokens` — the compact
/// one-line-per-link rendering both prompts are expected to use.
fn assert_line_has_all(text: &str, tokens: &[&str], what: &str) {
    let found = text
        .lines()
        .any(|line| tokens.iter().all(|t| line.contains(t)));
    assert!(
        found,
        "{what}: expected a line containing all of {tokens:?}, got:\n{text}"
    );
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

fn id_of(value: &Value) -> String {
    value["id"].as_str().expect("string id").to_owned()
}

fn ticket_key_of(value: &Value) -> String {
    value["ticket_key"]
        .as_str()
        .unwrap_or_else(|| panic!("card should have a ticket_key, got: {value}"))
        .to_owned()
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

async fn move_to_kind(s: &Setup, card_id: &str, kind: &str) {
    patch_card_ok(s, card_id, &json!({ "list_kind": kind })).await;
}

async fn create_link_ok(s: &Setup, source_id: &str, relation: &str, target: &str) -> Value {
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{source_id}/links"),
        &json!({ "relation": relation, "target": target }),
        Some(&s.cookie),
    )
    .await;
    assert!(
        status == StatusCode::CREATED || status == StatusCode::OK,
        "create link {source_id} -{relation}-> {target}: {status} {body}"
    );
    body["link"].clone()
}

async fn list_links_ok(s: &Setup, card_id: &str) -> Vec<Value> {
    let (status, _h, body) = request_json(
        s.app.clone(),
        "GET",
        &format!("/api/cards/{card_id}/links"),
        Some(&s.cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "list links {card_id}: {body}");
    body["links"]
        .as_array()
        .unwrap_or_else(|| panic!("links should be an array, got: {body}"))
        .clone()
}

/// Delete a card row directly, bypassing FK actions, so a link row is left
/// pointing at a missing card (pattern from tests/card_links.rs).
async fn delete_card_row_bypassing_fks(db_url: &str, card_id: &str) {
    use sqlx::Connection as _;
    let mut conn = sqlx::SqliteConnection::connect(db_url)
        .await
        .expect("test connection should open");
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&mut conn)
        .await
        .expect("disabling foreign keys should succeed");
    let result = sqlx::query("DELETE FROM cards WHERE id = ?")
        .bind(card_id)
        .execute(&mut conn)
        .await
        .expect("deleting the card row should succeed");
    assert_eq!(result.rows_affected(), 1, "exactly one card row deleted");
    conn.close()
        .await
        .expect("test connection should close cleanly");
}

async fn tick_ok(s: &Setup) {
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/coordinator/tick",
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "coordinator tick: {body}");
    assert_eq!(
        body["dispatched"],
        json!(1),
        "tick should dispatch one card: {body}"
    );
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

fn reply_with_actions(lead: &str, actions: Value) -> String {
    let block = json!({ "actions": actions }).to_string();
    format!("{lead}\n```board-actions\n{block}\n```")
}

fn actions_applied(body: &Value) -> Vec<Value> {
    body["actions_applied"]
        .as_array()
        .unwrap_or_else(|| panic!("actions_applied should be an array, got: {body}"))
        .clone()
}

// ---------------------------------------------------------------------------
// 1. Dispatch prompt carries Card links context (incl. done + missing)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dispatch_prompt_includes_card_links_with_done_and_missing_marker() {
    let s = setup().await;
    let subject = create_card_ok(&s, "Dispatch subject card").await;
    let subject_id = id_of(&subject);

    let done_target = create_card_ok(&s, "Finished prerequisite").await;
    let done_id = id_of(&done_target);
    let done_key = ticket_key_of(&done_target);
    move_to_kind(&s, &done_id, "done").await;

    let incoming = create_card_ok(&s, "Incoming caller card").await;
    let incoming_id = id_of(&incoming);
    let incoming_key = ticket_key_of(&incoming);

    let missing = create_card_ok(&s, "Doomed linked card").await;
    let missing_id = id_of(&missing);

    // Outgoing to a done card, incoming from a backlog card, and an
    // outgoing link whose target is about to go missing.
    create_link_ok(&s, &subject_id, "blocks", &done_id).await;
    create_link_ok(&s, &incoming_id, "relates to", &subject_id).await;
    create_link_ok(&s, &subject_id, "ghost-of", &missing_id).await;
    delete_card_row_bypassing_fks(&s.db_url, &missing_id).await;

    move_to_kind(&s, &subject_id, "ready").await;
    tick_ok(&s).await;

    let prompt = prompt_containing(&s.fake, "Please complete the following task");
    assert!(
        prompt.contains("Card links:"),
        "dispatch prompt for a linked card should carry a 'Card links:' section, got:\n{prompt}"
    );
    // Outgoing link to a done card: done status must be visible.
    assert_line_has_all(
        &prompt,
        &[
            "blocks",
            "outgoing",
            &done_key,
            "Finished prerequisite",
            "done",
        ],
        "dispatch prompt outgoing-done link line",
    );
    // Incoming link, from the dispatched card's perspective.
    assert_line_has_all(
        &prompt,
        &[
            "relates to",
            "incoming",
            &incoming_key,
            "Incoming caller card",
            "backlog",
        ],
        "dispatch prompt incoming link line",
    );
    // Missing target: a clear missing marker on its link line.
    assert_line_has_all(
        &prompt,
        &["ghost-of", "missing"],
        "dispatch prompt missing-link line",
    );
}

#[tokio::test]
async fn dispatch_prompt_without_links_has_no_card_links_section() {
    let s = setup().await;
    let plain = create_card_ok(&s, "Plain dispatch card").await;
    let plain_id = id_of(&plain);
    move_to_kind(&s, &plain_id, "ready").await;
    tick_ok(&s).await;

    let prompt = prompt_containing(&s.fake, "Please complete the following task");
    assert!(
        prompt.contains("Plain dispatch card"),
        "sanity: this should be the plain card's dispatch prompt, got:\n{prompt}"
    );
    assert!(
        !prompt.contains("Card links:"),
        "linkless dispatch prompt must not emit an empty/noisy Card links section, got:\n{prompt}"
    );
}

// ---------------------------------------------------------------------------
// 2. Coordinator snapshot context (priming + persisted JSON + delta)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn coordinator_priming_snapshot_includes_linked_done_card_and_persisted_links() {
    let s = setup().await;
    let linked = create_card_ok(&s, "Linked snapshot card").await;
    let linked_id = id_of(&linked);
    let linkless = create_card_ok(&s, "Linkless snapshot card").await;
    let linkless_id = id_of(&linkless);
    let linkless_key = ticket_key_of(&linkless);

    let done_target = create_card_ok(&s, "Snapshot finished dependency").await;
    let done_id = id_of(&done_target);
    let done_key = ticket_key_of(&done_target);
    move_to_kind(&s, &done_id, "done").await;
    create_link_ok(&s, &linked_id, "blocks", &done_id).await;

    queue_replies(&s.fake, vec!["first reply".to_owned()]);
    let (status, body) = post_chat(&s, "first turn").await;
    assert_eq!(status, StatusCode::OK, "first turn: {body}");

    let prompts = fake_prompt_texts(&s.fake);
    let turn1 = &prompts[0];
    // Compact linked-card context in the priming prompt, incl. done —
    // note done cards are otherwise only a "+N done, omitted" summary, so
    // the done token must ride on the linked card's line.
    assert_line_has_all(
        turn1,
        &[
            "blocks",
            "outgoing",
            &done_key,
            "Snapshot finished dependency",
            "done",
        ],
        "priming snapshot linked-done line",
    );
    assert!(
        turn1.contains(&done_id),
        "priming snapshot link context should carry the linked card id, got:\n{turn1}"
    );
    // Linkless card line stays byte-compatible with the established format.
    let expected_linkless_line =
        format!("- [backlog] {linkless_key} {linkless_id} \"Linkless snapshot card\"");
    assert!(
        turn1.lines().any(|line| line == expected_linkless_line),
        "linkless card snapshot line must stay byte-compatible ({expected_linkless_line:?}), got:\n{turn1}"
    );

    // Persisted snapshot JSON: cards[].links compact objects for the
    // linked card (including the done target), additive links data only.
    let snapshots = primed_snapshot_jsons(&s).await;
    assert!(
        !snapshots.is_empty(),
        "a primed snapshot should be persisted"
    );
    let mut found_link: Option<Value> = None;
    for snapshot in &snapshots {
        let parsed: Value = serde_json::from_str(snapshot)
            .unwrap_or_else(|err| panic!("persisted snapshot should parse ({err}): {snapshot}"));
        let Some(cards) = parsed["cards"].as_array() else {
            continue;
        };
        if let Some(card) = cards.iter().find(|c| c["id"] == json!(linked_id)) {
            if let Some(links) = card["links"].as_array() {
                found_link = links
                    .iter()
                    .find(|l| l["card_id"] == json!(done_id))
                    .cloned();
            }
        }
    }
    let link = found_link.unwrap_or_else(|| {
        panic!(
            "persisted primed snapshot should carry cards[].links with the done linked card \
             (card_id={done_id}), snapshots: {snapshots:?}"
        )
    });
    assert_eq!(link["relation"], json!("blocks"), "snapshot link: {link}");
    assert_eq!(
        link["direction"],
        json!("outgoing"),
        "snapshot link: {link}"
    );
    assert_eq!(link["card_id"], json!(done_id), "snapshot link: {link}");
    assert_eq!(link["ticket_key"], json!(done_key), "snapshot link: {link}");
    assert_eq!(
        link["title"],
        json!("Snapshot finished dependency"),
        "snapshot link: {link}"
    );
    assert_eq!(link["list_kind"], json!("done"), "snapshot link: {link}");
    assert_eq!(link["status"], json!("done"), "snapshot link: {link}");
    assert_eq!(link["missing"], json!(false), "snapshot link: {link}");
}

#[tokio::test]
async fn coordinator_followup_surfaces_link_added_between_turns() {
    let s = setup().await;
    let subject = create_card_ok(&s, "Delta subject card").await;
    let subject_id = id_of(&subject);

    let done_target = create_card_ok(&s, "Delta finished dependency").await;
    let done_id = id_of(&done_target);
    let done_key = ticket_key_of(&done_target);
    move_to_kind(&s, &done_id, "done").await;

    queue_replies(
        &s.fake,
        vec!["first reply".to_owned(), "second reply".to_owned()],
    );
    let (status, body) = post_chat(&s, "first turn").await;
    assert_eq!(status, StatusCode::OK, "first turn: {body}");

    // Link added externally between turns; no card field changes.
    create_link_ok(&s, &subject_id, "blocks", &done_id).await;

    let (status, body) = post_chat(&s, "what changed?").await;
    assert_eq!(status, StatusCode::OK, "second turn: {body}");

    let prompts = fake_prompt_texts(&s.fake);
    let turn2 = &prompts[1];
    assert_line_has_all(
        turn2,
        &[
            "blocks",
            "outgoing",
            &done_key,
            "Delta finished dependency",
            "done",
        ],
        "follow-up delta should surface the newly added link with its done target",
    );
}

// ---------------------------------------------------------------------------
// 3. Coordinator board-actions link_cards / unlink_cards
// ---------------------------------------------------------------------------

#[tokio::test]
async fn coordinator_board_actions_link_and_unlink_cards() {
    let s = setup().await;
    let source = create_card_ok(&s, "Action source card").await;
    let source_id = id_of(&source);
    let source_key = ticket_key_of(&source);
    let target = create_card_ok(&s, "Action target card").await;
    let target_id = id_of(&target);
    let target_key = ticket_key_of(&target);

    // Turn 1: link_cards addressed by source ticket_key + target id.
    queue_replies(
        &s.fake,
        vec![reply_with_actions(
            "Linking them.",
            json!([{
                "op": "link_cards",
                "card_id": source_key,
                "target": target_id,
                "relation": "blocks",
            }]),
        )],
    );
    let (status, body) = post_chat(&s, "link the source to the target").await;
    assert_eq!(status, StatusCode::OK, "link turn: {body}");
    let applied = actions_applied(&body);
    assert_eq!(applied.len(), 1, "actions_applied: {applied:?}");
    assert_eq!(
        applied[0]["op"],
        json!("link_cards"),
        "applied: {applied:?}"
    );
    assert_eq!(
        applied[0]["status"],
        json!("ok"),
        "link_cards result should be ok, applied: {applied:?}"
    );

    let links = list_links_ok(&s, &source_id).await;
    assert_eq!(
        links.len(),
        1,
        "link should be visible via GET links: {links:?}"
    );
    assert_eq!(links[0]["relation"], json!("blocks"), "links: {links:?}");
    assert_eq!(links[0]["direction"], json!("outgoing"), "links: {links:?}");
    assert_eq!(links[0]["card_id"], json!(target_id), "links: {links:?}");
    let link_id = links[0]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("link should have an id, got: {}", links[0]))
        .to_owned();

    // Turn 2: unlink_cards by source card id + link id.
    queue_replies(
        &s.fake,
        vec![reply_with_actions(
            "Unlinking.",
            json!([{
                "op": "unlink_cards",
                "card_id": source_id,
                "link_id": link_id,
            }]),
        )],
    );
    let (status, body) = post_chat(&s, "unlink them").await;
    assert_eq!(status, StatusCode::OK, "unlink turn: {body}");
    let applied = actions_applied(&body);
    assert_eq!(applied.len(), 1, "actions_applied: {applied:?}");
    assert_eq!(
        applied[0]["op"],
        json!("unlink_cards"),
        "applied: {applied:?}"
    );
    assert_eq!(
        applied[0]["status"],
        json!("ok"),
        "unlink_cards result should be ok, applied: {applied:?}"
    );

    let links = list_links_ok(&s, &source_id).await;
    assert_eq!(
        links,
        Vec::<Value>::new(),
        "link should be removed: {links:?}"
    );

    // Turn 3: alias addressing (`source` + target ticket_key) works; in the
    // same block, duplicate/unknown/empty/unlink-unknown inputs are errors
    // that persist nothing and do not crash the turn.
    let unknown_id = Uuid::new_v4().to_string();
    queue_replies(
        &s.fake,
        vec![reply_with_actions(
            "Batch.",
            json!([
                {
                    "op": "link_cards",
                    "source": source_key,
                    "target": target_key.to_lowercase(),
                    "relation": "relates to",
                },
                {
                    "op": "link_cards",
                    "source": source_key,
                    "target": target_key.to_lowercase(),
                    "relation": "relates to",
                },
                {
                    "op": "link_cards",
                    "card_id": source_id,
                    "target": unknown_id,
                    "relation": "blocks",
                },
                {
                    "op": "link_cards",
                    "card_id": source_id,
                    "target": target_id,
                    "relation": "   ",
                },
                {
                    "op": "unlink_cards",
                    "card_id": source_id,
                    "link_id": unknown_id,
                },
            ]),
        )],
    );
    let (status, body) = post_chat(&s, "batch link actions").await;
    assert_eq!(status, StatusCode::OK, "batch turn must not crash: {body}");
    let applied = actions_applied(&body);
    assert_eq!(applied.len(), 5, "actions_applied: {applied:?}");
    assert_eq!(
        applied[0]["op"],
        json!("link_cards"),
        "applied: {applied:?}"
    );
    assert_eq!(
        applied[0]["status"],
        json!("ok"),
        "alias-addressed link_cards should succeed, applied: {applied:?}"
    );
    for (index, entry) in applied.iter().enumerate().skip(1) {
        assert_eq!(
            entry["status"],
            json!("error"),
            "action {index} should be an error (duplicate/unknown/empty/unknown-unlink), entry: {entry}"
        );
    }

    let links = list_links_ok(&s, &source_id).await;
    assert_eq!(
        links.len(),
        1,
        "only the one valid alias link should persist: {links:?}"
    );
    assert_eq!(
        links[0]["relation"],
        json!("relates to"),
        "links: {links:?}"
    );
    assert_eq!(links[0]["card_id"], json!(target_id), "links: {links:?}");
}
