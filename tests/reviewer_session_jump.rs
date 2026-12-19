//! RED: a Review card's AI reviewer session must be jumpable from the drawer.
//!
//! Covers the planned behaviour:
//! - `card_json` exposes an additive top-level `review_session` object
//!   (identity/status/audit) alongside the existing review fields/aliases.
//! - Human transcript routes for a reviewer session work for successful and
//!   failed/timed-out reviews, and an upstream 404 (session expired/missing)
//!   maps to HTTP 404 `{expired:true}` instead of 502.
//! - Card-scoped Bearer tokens still get 403 on human-only approve /
//!   landing-choice / reviewer-transcript routes.
//! - The drawer review row shows a "Jump into reviewer session" button
//!   whenever a reviewer session id is present (reviewing/failed/
//!   needs_human/approved), and `openReviewerSessionChat` opens that session
//!   in the shared `#session-viewer` chat modal with reviewer title/meta,
//!   handling an expired fetch gracefully.

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-reviewer-session-jump-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-reviewer-jump-root-{}",
        Uuid::new_v4()
    ));
    std::fs::create_dir_all(&root).expect("temp root creatable");
    std::fs::canonicalize(&root).expect("temp root canonicalizes")
}

// ---------------------------------------------------------------------------
// Fake OpenCode server (adapted from tests/review_workflow.rs)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum ReviewerScript {
    #[default]
    None,
    ProgressThenFrozen {
        progress_ms: u64,
    },
}

#[derive(Default)]
struct FakeState {
    session_counter: usize,
    messages: HashMap<String, Vec<(String, String)>>,
    prompts: Vec<(String, String)>,
    replies: VecDeque<String>,
    card_messages: Vec<String>,
    reviewer_active: bool,
    reviewer_script: ReviewerScript,
    reviewer_prompt_at: Option<std::time::Instant>,
    reviewer_fetch_counter: u64,
}

fn reviewer_frozen_item() -> Value {
    json!({
        "id": "msg_rev_progress",
        "role": "assistant",
        "finish": "tool-calls",
        "time": { "created": 1000.0 },
        "content": [
            { "type": "text", "text": "still reviewing progress frozen" },
            {
                "type": "tool",
                "name": "shell",
                "state": { "status": "running", "input": { "command": "step frozen" } }
            }
        ],
    })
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
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mut st = state.lock().expect("fake state lock");
    st.session_counter += 1;
    let id = format!("rev_ses_{}", st.session_counter);
    st.messages.entry(id.clone()).or_default();
    Ok(Json(json!({ "data": { "id": id } })))
}

async fn fake_ok(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let _ = body_text(&body);
    let _ = state;
    Ok(Json(json!({ "data": {} })))
}

async fn fake_session_prompt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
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
    st.prompts.push((id.clone(), text));
    if id != "card_ses_1" {
        if st.reviewer_script != ReviewerScript::None {
            st.reviewer_prompt_at = Some(std::time::Instant::now());
            st.reviewer_fetch_counter = 0;
        }
        if let Some(reply) = st.replies.pop_front() {
            st.messages
                .entry(id)
                .or_default()
                .push(("assistant".to_owned(), reply));
        }
    }
    Ok(Json(json!({ "data": {} })))
}

async fn fake_session_messages(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    // Expired/missing reviewer session: upstream OpenCode answers 404, which
    // the board must surface (planned) as a friendly 404, not 502.
    if id == "rev_expired" {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "session not found" })),
        ));
    }
    let mut st = state.lock().expect("fake state lock");
    if id != "card_ses_1" && st.reviewer_script != ReviewerScript::None {
        st.reviewer_fetch_counter += 1;
        let elapsed_ms = st
            .reviewer_prompt_at
            .map(|started| started.elapsed().as_millis() as u64)
            .unwrap_or(0);
        let item = match &st.reviewer_script {
            ReviewerScript::ProgressThenFrozen { progress_ms } if elapsed_ms >= *progress_ms => {
                reviewer_frozen_item()
            }
            _ => reviewer_frozen_item(),
        };
        return Ok(Json(json!({ "data": [item] })));
    }
    let entries: Vec<(String, String)> = if id == "card_ses_1" {
        st.card_messages
            .iter()
            .map(|text| ("assistant".to_owned(), text.clone()))
            .collect()
    } else {
        st.messages.get(&id).cloned().unwrap_or_default()
    };
    let total = entries.len();
    let data: Vec<Value> = entries
        .iter()
        .enumerate()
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

async fn fake_active(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let st = state.lock().expect("fake state lock");
    if !st.reviewer_active {
        return Ok(Json(json!({ "data": {} })));
    }
    let mut data = serde_json::Map::new();
    for index in 1..=st.session_counter {
        data.insert(format!("rev_ses_{index}"), json!({}));
    }
    Ok(Json(json!({ "data": data })))
}

async fn fake_session_list(headers: HeaderMap) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!({ "data": [] })))
}

async fn spawn_fake_opencode() -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState::default()));
    let app = Router::new()
        .route(
            "/api/session",
            post(fake_create_session).get(fake_session_list),
        )
        .route("/api/session/active", get(fake_active))
        .route("/api/session/{id}/agent", post(fake_ok))
        .route("/api/session/{id}/model", post(fake_ok))
        .route("/api/session/{id}/prompt", post(fake_session_prompt))
        .route("/api/session/{id}/message", get(fake_session_messages))
        .route("/api/session/{id}/interrupt", post(fake_ok))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fake opencode binds");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://127.0.0.1:{}", addr.port()), state)
}

// ---------------------------------------------------------------------------
// App harness (Config::for_test + build_app + oneshot)
// ---------------------------------------------------------------------------

async fn send(app: Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = app.oneshot(request).await.expect("service responds");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body readable")
        .to_bytes()
        .to_vec();
    (status, headers, bytes)
}

fn session_cookie_pair(headers: &HeaderMap) -> String {
    let raw = headers
        .get(header::SET_COOKIE)
        .expect("Set-Cookie header")
        .to_str()
        .expect("valid utf8");
    raw.split(';')
        .map(str::trim)
        .find(|p| p.starts_with("session="))
        .expect("session cookie")
        .to_owned()
}

async fn request_json_auth(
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
    let request = builder.body(body).expect("request builds");
    let (status, headers, bytes) = send(app, request).await;
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, value)
}

async fn request_json(
    app: Router,
    method: &str,
    uri: &str,
    cookie: Option<&str>,
    payload: Option<&Value>,
) -> (StatusCode, HeaderMap, Value) {
    request_json_auth(app, method, uri, cookie, None, payload).await
}

async fn get_json(app: Router, uri: &str, cookie: &str) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "GET", uri, Some(cookie), None).await
}

async fn post_json(
    app: Router,
    uri: &str,
    payload: &Value,
    cookie: &str,
) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "POST", uri, Some(cookie), Some(payload)).await
}

async fn put_json(
    app: Router,
    uri: &str,
    payload: &Value,
    cookie: &str,
) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "PUT", uri, Some(cookie), Some(payload)).await
}

async fn patch_json(
    app: Router,
    uri: &str,
    payload: &Value,
    cookie: &str,
) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "PATCH", uri, Some(cookie), Some(payload)).await
}

struct Setup {
    app: Router,
    cookie: String,
    fake: Arc<Mutex<FakeState>>,
    db_url: String,
    root: PathBuf,
}

async fn bootstrap_with_config(root: PathBuf, config_edit: impl FnOnce(&mut Config)) -> Setup {
    let db_url = temp_database_url();
    let (fake_url, fake) = spawn_fake_opencode().await;
    let mut config = Config::for_test(&db_url);
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    config.review_timeout_secs = 5;
    config.review_poll_interval_ms = 10;
    config_edit(&mut config);
    let app = build_app(config).await.expect("build_app succeeds");
    let (status, headers, body) = request_json(
        app.clone(),
        "POST",
        "/api/auth/bootstrap",
        None,
        Some(&json!({ "email": EMAIL, "name": NAME, "password": PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "bootstrap: {body}");
    let cookie = session_cookie_pair(&headers);
    Setup {
        app,
        cookie,
        fake,
        db_url,
        root,
    }
}

async fn setup() -> Setup {
    bootstrap_with_config(temp_root(), |_| {}).await
}

async fn create_project(s: &Setup, name: &str, dir: &Path) -> String {
    std::fs::create_dir_all(dir).expect("project dir");
    let canonical = std::fs::canonicalize(dir).expect("canonicalize project dir");
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/projects",
        &json!({ "name": name, "directory": canonical.display().to_string() }),
        &s.cookie,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create project: {body}");
    body["id"].as_str().expect("project id").to_owned()
}

async fn put_settings(s: &Setup, project_id: &str, payload: &Value) -> Value {
    let (status, _h, body) = put_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        payload,
        &s.cookie,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "PUT settings: {body}");
    body
}

async fn create_review_card(s: &Setup, project_id: &str, title: &str) -> String {
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/cards",
        &json!({
            "project_id": project_id,
            "title": title,
            "description": "Implement the requested change and tests.",
        }),
        &s.cookie,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create card: {body}");
    let card_id = body["id"].as_str().expect("card id").to_owned();
    let (status, _h, body) = patch_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "list_kind": "review" }),
        &s.cookie,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "move to review: {body}");
    card_id
}

async fn tick(s: &Setup) {
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/coordinator/tick",
        &json!({}),
        &s.cookie,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "tick: {body}");
}

async fn fetch_card(s: &Setup, card_id: &str) -> Value {
    let (status, _h, body) =
        get_json(s.app.clone(), &format!("/api/cards/{card_id}"), &s.cookie).await;
    assert_eq!(status, StatusCode::OK, "get card: {body}");
    body
}

async fn wait_for_card<F>(s: &Setup, card_id: &str, mut pred: F, what: &str) -> Value
where
    F: FnMut(&Value) -> bool,
{
    for _ in 0..200 {
        let card = fetch_card(s, card_id).await;
        if pred(&card) {
            return card;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let card = fetch_card(s, card_id).await;
    panic!("timed out waiting for {what}; last card: {card}");
}

async fn set_card_session(s: &Setup, card_id: &str, session_id: &str, worktree: Option<&str>) {
    let pool = sqlx::SqlitePool::connect(&s.db_url)
        .await
        .expect("db connects");
    sqlx::query("UPDATE cards SET session_id = ?, worktree_dir = ? WHERE id = ?")
        .bind(session_id)
        .bind(worktree)
        .bind(card_id)
        .execute(&pool)
        .await
        .expect("card session update");
    pool.close().await;
}

fn queue_replies(s: &Setup, replies: Vec<&str>) {
    s.fake
        .lock()
        .expect("fake lock")
        .replies
        .extend(replies.into_iter().map(str::to_owned));
}

fn sha256_hex(text: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Insert a card-scoped Bearer API token directly (pattern from
/// tests/board_cli.rs `insert_api_token`).
async fn insert_card_token(s: &Setup, token: &str, project_id: &str, card_id: &str) {
    let pool = sqlx::SqlitePool::connect(&s.db_url)
        .await
        .expect("test pool should connect to the board db");
    let now = chrono::Utc::now();
    sqlx::query(
        "INSERT INTO api_tokens \
         (id, token_hash, project_id, card_id, session_id, agent_slug, created_at, expires_at, revoked_at) \
         VALUES (?, ?, ?, ?, ?, NULL, ?, ?, NULL)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(sha256_hex(token))
    .bind(project_id)
    .bind(card_id)
    .bind("card_ses_1")
    .bind(now.to_rfc3339())
    .bind((now + chrono::Duration::hours(1)).to_rfc3339())
    .execute(&pool)
    .await
    .expect("inserting an api token should succeed");
    pool.close().await;
}

// ---------------------------------------------------------------------------
// A. Backend API
// ---------------------------------------------------------------------------

#[tokio::test]
async fn successful_ai_review_exposes_review_session_object() {
    let s = setup().await;
    let project_id = create_project(&s, "Reviewer Jump Success", &s.root.join("success")).await;
    let _ = put_settings(
        &s,
        &project_id,
        &json!({
            "review": {
                "mode": "ai",
                "reviewer_agent": "reviewer",
                "reviewer_provider_id": "anthropic",
                "reviewer_model": "claude-sonnet-5",
                "reviewer_variant": "high",
                "auto_approve": false
            }
        }),
    )
    .await;
    let card_id = create_review_card(&s, &project_id, "Reviewer session is jumpable").await;
    set_card_session(&s, &card_id, "card_ses_1", None).await;
    {
        let mut st = s.fake.lock().expect("fake lock");
        st.card_messages = vec!["Implemented the feature.".to_owned()];
    }
    queue_replies(
        &s,
        vec!["REVIEW_VERDICT: approve\nREVIEW_FEEDBACK: Looks good and tests pass."],
    );

    tick(&s).await;
    let card = wait_for_card(
        &s,
        &card_id,
        |card| card["review_status"] == json!("approved"),
        "AI review approved",
    )
    .await;

    // Existing top-level + alias + nested fields (already present).
    assert_eq!(
        card["review_session_id"],
        json!("rev_ses_1"),
        "card: {card}"
    );
    assert_eq!(
        card["reviewer_session_id"],
        json!("rev_ses_1"),
        "card: {card}"
    );
    assert_eq!(card["review_rounds"], json!(1), "card: {card}");
    assert_eq!(card["review_agent"], json!("reviewer"), "card: {card}");
    assert_eq!(
        card["review_provider_id"],
        json!("anthropic"),
        "card: {card}"
    );
    assert_eq!(
        card["review_model"],
        json!("claude-sonnet-5"),
        "card: {card}"
    );
    assert_eq!(card["review_variant"], json!("high"), "card: {card}");
    assert_eq!(
        card["review"]["session_id"],
        json!("rev_ses_1"),
        "card: {card}"
    );
    assert_eq!(card["review"]["status"], json!("approved"), "card: {card}");

    // NEW additive top-level `review_session` object.
    let rs = &card["review_session"];
    assert!(
        rs.is_object(),
        "card JSON must expose a review_session object; card: {card}"
    );
    assert_eq!(rs["session_id"], json!("rev_ses_1"), "review_session: {rs}");
    assert_eq!(rs["id"], json!("rev_ses_1"), "review_session: {rs}");
    assert_eq!(rs["status"], json!("approved"), "review_session: {rs}");
    assert_eq!(rs["verdict"], json!("approve"), "review_session: {rs}");
    assert!(
        rs["feedback"]
            .as_str()
            .unwrap_or_default()
            .contains("Looks good"),
        "review_session.feedback should carry the reviewer feedback; review_session: {rs}"
    );
    assert_eq!(rs["agent"], json!("reviewer"), "review_session: {rs}");
    assert_eq!(
        rs["provider_id"],
        json!("anthropic"),
        "review_session: {rs}"
    );
    assert_eq!(
        rs["model"],
        json!("claude-sonnet-5"),
        "review_session: {rs}"
    );
    assert_eq!(rs["variant"], json!("high"), "review_session: {rs}");
    assert_eq!(rs["round"], json!(1), "review_session: {rs}");
    assert_eq!(rs["rounds"], json!(1), "review_session: {rs}");
    assert_eq!(rs["error"], Value::Null, "review_session: {rs}");
    assert!(
        !rs["updated_at"].is_null(),
        "review_session.updated_at must be non-null after a review; review_session: {rs}"
    );
}

#[tokio::test]
async fn failed_timed_out_ai_review_exposes_reviewer_session_and_transcript() {
    let s = bootstrap_with_config(temp_root(), |config| {
        config.review_timeout_secs = 1;
        config.review_poll_interval_ms = 10;
    })
    .await;
    let project_id = create_project(&s, "Reviewer Jump Timeout", &s.root.join("timeout")).await;
    let _ = put_settings(
        &s,
        &project_id,
        &json!({
            "review": {
                "mode": "ai",
                "reviewer_agent": "reviewer",
                "reviewer_provider_id": "anthropic",
                "reviewer_model": "claude-sonnet-5",
                "reviewer_variant": "high",
                "auto_approve": false
            }
        }),
    )
    .await;
    let card_id = create_review_card(&s, &project_id, "Reviewer times out").await;
    set_card_session(&s, &card_id, "card_ses_1", None).await;
    // No queued reply; the reviewer transcript only ever shows progress and
    // then freezes, so the idle timeout fires.
    configure_frozen_reviewer(&s);
    // No reply queued -> reviewer session never terminates and times out.

    tick(&s).await;
    let card = wait_for_card(
        &s,
        &card_id,
        |card| card["review_status"] == json!("failed"),
        "reviewer timeout failure",
    )
    .await;

    assert_eq!(
        card["review_session_id"],
        json!("rev_ses_1"),
        "card: {card}"
    );
    assert_eq!(card["review_verdict"], json!("needs_human"), "card: {card}");
    let rs = &card["review_session"];
    assert!(
        rs.is_object(),
        "card JSON must expose a review_session object even on failure; card: {card}"
    );
    assert_eq!(rs["session_id"], json!("rev_ses_1"), "review_session: {rs}");
    assert_eq!(rs["status"], json!("failed"), "review_session: {rs}");
    assert_eq!(rs["verdict"], json!("needs_human"), "review_session: {rs}");
    assert!(
        rs["error"]
            .as_str()
            .unwrap_or_default()
            .contains("timed out"),
        "review_session.error should name the timeout; review_session: {rs}"
    );

    // The reviewer transcript stays fetchable by a human (both routes) so
    // the user can inspect what the reviewer was doing before it timed out.
    for uri in [
        "/api/session/rev_ses_1/messages".to_owned(),
        format!("/api/cards/{card_id}/sessions/rev_ses_1/messages"),
    ] {
        let (status, _h, body) = get_json(s.app.clone(), &uri, &s.cookie).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "GET {uri} should be 200; body: {body}"
        );
        let rendered = serde_json::to_string(&body).expect("body serializes");
        assert!(
            rendered.contains("still reviewing progress"),
            "GET {uri} should contain the reviewer transcript progress; body: {body}"
        );
    }
}

fn configure_frozen_reviewer(s: &Setup) {
    let mut st = s.fake.lock().expect("fake lock");
    st.reviewer_active = true;
    st.reviewer_script = ReviewerScript::ProgressThenFrozen { progress_ms: 0 };
}

#[tokio::test]
async fn expired_reviewer_session_maps_upstream_404_to_friendly_404() {
    let s = setup().await;
    let project_id = create_project(&s, "Reviewer Expired", &s.root.join("expired")).await;
    let card_id = create_review_card(&s, &project_id, "Expired reviewer session").await;

    for uri in [
        "/api/session/rev_expired/messages".to_owned(),
        format!("/api/cards/{card_id}/sessions/rev_expired/messages"),
    ] {
        let (status, _h, body) = get_json(s.app.clone(), &uri, &s.cookie).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "GET {uri} for an expired/missing reviewer session must be 404 (not 502); body: {body}"
        );
        assert_eq!(
            body["expired"],
            json!(true),
            "GET {uri} must set expired:true; body: {body}"
        );
        let error = body["error"]
            .as_str()
            .unwrap_or_default()
            .to_ascii_lowercase();
        assert!(
            error.contains("not found") || error.contains("expired"),
            "GET {uri} error must mention not found/expired; body: {body}"
        );
    }
}

#[tokio::test]
async fn card_scoped_token_stays_forbidden_on_human_only_reviewer_routes() {
    let s = setup().await;
    let project_id = create_project(&s, "Reviewer Security", &s.root.join("security")).await;
    let _ = put_settings(
        &s,
        &project_id,
        &json!({
            "review": { "mode": "ai", "reviewer_agent": "reviewer", "auto_approve": false }
        }),
    )
    .await;
    let card_id = create_review_card(&s, &project_id, "Token must not approve").await;
    set_card_session(&s, &card_id, "card_ses_1", None).await;
    {
        let mut st = s.fake.lock().expect("fake lock");
        st.messages.insert(
            "rev_ses_1".to_owned(),
            vec![(
                "assistant".to_owned(),
                "reviewer transcript for security test".to_owned(),
            )],
        );
    }
    let token = "card-token-reviewer-jump-test";
    insert_card_token(&s, token, &project_id, &card_id).await;

    let forbidden: Vec<(&str, String, Option<Value>)> = vec![
        (
            "POST",
            format!("/api/cards/{card_id}/approve"),
            Some(json!({})),
        ),
        (
            "POST",
            format!("/api/cards/{card_id}/landing-choice"),
            Some(json!({ "strategy": "merge" })),
        ),
        ("GET", "/api/session/rev_ses_1/messages".to_owned(), None),
        (
            "GET",
            format!("/api/cards/{card_id}/sessions/rev_ses_1/messages"),
            None,
        ),
    ];
    for (method, uri, payload) in &forbidden {
        let (status, _h, body) = request_json_auth(
            s.app.clone(),
            method,
            uri,
            None,
            Some(token),
            payload.as_ref(),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "card-scoped token must get 403 on human-only {method} {uri}; body: {body}"
        );
    }

    // The human cookie can still read the reviewer transcript on both routes.
    for uri in [
        "/api/session/rev_ses_1/messages".to_owned(),
        format!("/api/cards/{card_id}/sessions/rev_ses_1/messages"),
    ] {
        let (status, _h, body) = get_json(s.app.clone(), &uri, &s.cookie).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "human GET {uri} should be 200; body: {body}"
        );
        let rendered = serde_json::to_string(&body).expect("body serializes");
        assert!(
            rendered.contains("reviewer transcript for security test"),
            "human GET {uri} should contain reviewer transcript; body: {body}"
        );
    }
}

// ---------------------------------------------------------------------------
// B. Frontend static wiring
// ---------------------------------------------------------------------------

async fn test_app() -> Router {
    let config = Config::for_test(&temp_database_url());
    build_app(config).await.expect("build_app should succeed")
}

async fn get_text(app: Router, uri: &str) -> String {
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("request should build");
    let response = app.oneshot(request).await.expect("service should respond");
    assert_eq!(response.status(), StatusCode::OK, "GET {uri} should be 200");
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body should be readable")
        .to_bytes()
        .to_vec();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn assert_contains_all(body: &str, uri: &str, needles: &[&str]) {
    let missing: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| !body.contains(needle))
        .collect();
    assert!(
        missing.is_empty(),
        "{uri} should contain {needles:?}; missing: {missing:?} (body is {} chars)",
        body.chars().count()
    );
}

fn function_region<'a>(src: &'a str, name: &str) -> &'a str {
    let plain = format!("function {name}(");
    let async_needle = format!("async function {name}(");
    let (needle, start) = src
        .find(&async_needle)
        .map(|at| (async_needle.as_str(), at))
        .or_else(|| src.find(&plain).map(|at| (plain.as_str(), at)))
        .unwrap_or_else(|| panic!("app.js should define `{name}`"));
    let rest = &src[start + needle.len()..];
    let mut end = rest.len();
    for boundary in ["\nfunction ", "\nasync function "] {
        if let Some(index) = rest.find(boundary) {
            end = end.min(index);
        }
    }
    &rest[..end]
}

#[tokio::test]
async fn served_ui_wires_reviewer_session_jump_into_shared_session_viewer() {
    let app = test_app().await;
    let index = get_text(app.clone(), "/").await;
    let js = get_text(app, "/app.js").await;

    assert_contains_all(
        &index,
        "GET / (reviewer session jump button)",
        &[
            "id=\"drawer-review-row\"",
            "id=\"drawer-review-session-btn\"",
            "Jump into reviewer session",
        ],
    );

    assert_contains_all(
        &js,
        "GET /app.js (reviewer session jump wiring)",
        &[
            "review_session_id",
            "Jump into reviewer session",
            "openReviewerSessionChat",
            "openSessionById",
            "reviewerSessionId",
            "drawer-review-session-btn",
            // Friendly expired/unavailable path for a missing reviewer session.
            "reviewer session not found or expired",
        ],
    );

    // Existing card-session jump / shared viewer wiring must be preserved.
    assert_contains_all(
        &js,
        "GET /app.js (existing session viewer preserved)",
        &[
            "Jump into session",
            "function openSessionById",
            "session-viewer",
        ],
    );

    // Live updates: when the open drawer card changes, the review row (and
    // thus the reviewer jump button) must refresh.
    let handler = function_region(&js, "handleBoardChanged");
    assert!(
        handler.contains("updateDrawerReviewRow"),
        "handleBoardChanged must refresh the drawer review row for the open card; body:\n{handler}"
    );
}

// ---------------------------------------------------------------------------
// B. Frontend JS harness (node/gjs): updateDrawerReviewRow + open flow
// ---------------------------------------------------------------------------

fn repo_file(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{} should be readable: {e}", path.display()))
}

fn app_js_stripped() -> String {
    repo_file("static/app.js")
        .replace("\nmountChatShells();\n", "\n")
        .replace("\nwireEvents();\n", "\n")
        .replace("\nboot();\n", "\n")
}

const HARNESS_STUB: &str = r##"
globalThis.localStorage = { getItem: () => null, setItem: () => {}, removeItem: () => {} };
function makeEl(id) {
  const el = {
    id: id || "",
    dataset: {},
    children: [],
    className: "",
    _html: "",
    hidden: false,
    value: "",
    textContent: "",
    style: {},
    scrollTop: 0,
    scrollHeight: 0,
    clientHeight: 0,
    offsetParent: null,
    options: [],
    selectedIndex: -1,
    checked: false,
    disabled: false,
    classList: {
      _s: new Set(),
      add: function (...a) { a.forEach((x) => this._s.add(x)); },
      remove: function (...a) { a.forEach((x) => this._s.delete(x)); },
      toggle: function (x, force) {
        if (force === undefined) {
          if (this._s.has(x)) this._s.delete(x); else this._s.add(x);
        } else if (force) this._s.add(x); else this._s.delete(x);
      },
      contains: function (x) { return this._s.has(x); },
    },
  };
  Object.defineProperty(el, "innerHTML", {
    get() { return this._html; },
    set(v) { this._html = String(v); if (this._html === "") this.children = []; },
  });
  Object.defineProperty(el, "outerHTML", { get() { return this._html; } });
  el.appendChild = function (c) { this.children.push(c); return c; };
  el.prepend = function (c) { this.children.unshift(c); return c; };
  el.removeChild = function (c) { this.children = this.children.filter((x) => x !== c); return c; };
  el.insertBefore = function (c) { this.children.push(c); return c; };
  el.replaceChildren = function () { this.children = []; };
  el.querySelectorAll = function () { return []; };
  el.querySelector = function () { return null; };
  el.addEventListener = function () {};
  el.setAttribute = function () {};
  el.getAttribute = function () { return null; };
  el.hasAttribute = function () { return false; };
  el.focus = function () {};
  el.blur = function () {};
  el.click = function () {};
  el.remove = function () {};
  el.closest = function () { return null; };
  el.scrollTo = function () {};
  return el;
}
const __elements = new Map();
function __getEl(id) {
  if (!__elements.has(id)) __elements.set(id, makeEl(id));
  return __elements.get(id);
}
globalThis.document = {
  getElementById: (id) => __getEl(id),
  createElement: (tag) => makeEl(tag),
  querySelector: () => null,
  querySelectorAll: () => [],
  addEventListener: () => {},
  body: { classList: { add() {}, remove() {} }, appendChild() {} },
  activeElement: null,
};
globalThis.window = globalThis;
globalThis.WebSocket = function () { this.readyState = 0; this.close = () => {}; };
globalThis.fetch = async () => { throw new Error("unexpected real fetch in harness"); };
globalThis.setTimeout = () => 1;
globalThis.clearTimeout = () => {};
globalThis.setInterval = () => 1;
globalThis.clearInterval = () => {};
globalThis.requestAnimationFrame = (fn) => { if (typeof fn === "function") fn(); return 1; };
globalThis.cancelAnimationFrame = () => {};
globalThis.getComputedStyle = () => ({ getPropertyValue: () => "" });
globalThis.matchMedia = () => ({ matches: false, addEventListener: () => {}, removeEventListener: () => {} });
globalThis.ResizeObserver = function () { return { observe: () => {}, disconnect: () => {} }; };
globalThis.IntersectionObserver = function () { return { observe: () => {}, disconnect: () => {} }; };
globalThis.marked = undefined;
"##;

const HARNESS_DRIVER: &str = r##"
(function () {
  function assert(cond, label) {
    if (!cond) throw new Error(label);
  }
  function elText(node) {
    if (!node) return "";
    var out = "";
    try { if (node.textContent) out += String(node.textContent) + "\n"; } catch (e) {}
    try { if (node._html) out += String(node._html) + "\n"; } catch (e) {}
    if (Array.isArray(node.children)) {
      for (var i = 0; i < node.children.length; i += 1) out += elText(node.children[i]);
    }
    return out;
  }
  function $(id) { return document.getElementById(id); }

  var setMessages = [];
  var renderCalls = [];
  var requestedUrls = [];
  var fetchHandler = async function () { return null; };

  // DOM-heavy sinks only; the real drawer/openSessionById logic runs.
  renderSessionTranscript = function (messages) {
    renderCalls.push(JSON.parse(JSON.stringify(Array.isArray(messages) ? messages : [])));
  };
  globalThis.renderSessionTranscript = renderSessionTranscript;
  setMessage = function () {
    setMessages.push(Array.prototype.slice.call(arguments).join(" "));
  };
  globalThis.setMessage = setMessage;
  updateChatActivity = function () {};
  globalThis.updateChatActivity = updateChatActivity;
  updateSessionComposerState = function () {};
  globalThis.updateSessionComposerState = updateSessionComposerState;
  updateSessionChatStatus = function () {};
  globalThis.updateSessionChatStatus = updateSessionChatStatus;
  showChatLoadError = function () {
    setMessages.push(Array.prototype.slice.call(arguments).join(" "));
  };
  globalThis.showChatLoadError = showChatLoadError;

  fetchJson = async function (url) {
    requestedUrls.push(String(url));
    return fetchHandler(String(url));
  };
  globalThis.fetchJson = fetchJson;

  function resetDom() {
    var btn = $("drawer-review-session-btn");
    btn.hidden = true;
    btn.textContent = "";
    $("drawer-review-text").textContent = "";
    $("drawer-review-row").hidden = true;
  }
  function baseCard(overrides) {
    var card = {
      id: "card_rev",
      review_status: "approved",
      review_verdict: "approve",
      review_session_id: "rev_ses_1",
      review_agent: "reviewer",
      review_provider_id: "anthropic",
      review_model: "claude-sonnet-5",
      review_variant: "high",
      review_rounds: 1,
    };
    if (overrides) {
      for (var k in overrides) {
        if (Object.prototype.hasOwnProperty.call(overrides, k)) card[k] = overrides[k];
      }
    }
    return card;
  }
  function assertButtonVisible(label) {
    var btn = $("drawer-review-session-btn");
    assert(btn.hidden === false, label + ": #drawer-review-session-btn should be visible (hidden === false) when a reviewer session exists");
    assert(String(btn.textContent || "").indexOf("Jump into reviewer session") !== -1,
      label + ": reviewer button text should include 'Jump into reviewer session', got: " + btn.textContent);
  }
  function assertReviewText(label, card) {
    var text = String($("drawer-review-text").textContent || "");
    assert(text.indexOf("reviewer") !== -1, label + ": drawer review text should name the reviewer, got: " + text);
    assert(text.indexOf(String(card.review_model)) !== -1, label + ": drawer review text should include the reviewer model, got: " + text);
    assert(text.indexOf("round") !== -1 && text.indexOf(String(card.review_rounds)) !== -1,
      label + ": drawer review text should include the reviewer round, got: " + text);
  }

  try {
    return (async function () {
      // --- 1. reviewer button visible across review statuses ---
      var statuses = [
        { review_status: "reviewing", review_verdict: null },
        { review_status: "failed", review_verdict: "needs_human", review_error: "reviewer session timed out after 1s" },
        { review_status: "needs_human", review_verdict: "needs_human" },
        { review_status: "approved", review_verdict: "approve" },
      ];
      for (var si = 0; si < statuses.length; si += 1) {
        var scard = baseCard(statuses[si]);
        resetDom();
        updateDrawerReviewRow(scard);
        assertButtonVisible("status " + scard.review_status);
        assertReviewText("status " + scard.review_status, scard);
      }

      // --- 2. model shown even when provider is missing ---
      var noProvider = baseCard({ review_provider_id: null, review_rounds: 2 });
      resetDom();
      updateDrawerReviewRow(noProvider);
      assertButtonVisible("model without provider");
      assertReviewText("model without provider", noProvider);

      // --- 3. id aliases resolve to the reviewer session ---
      var aliasCards = [
        baseCard({ review_session_id: null, reviewer_session_id: "rev_ses_1" }),
        baseCard({ review_session_id: null, review: { session_id: "rev_ses_1", status: "approved" } }),
        baseCard({ review_session_id: null, review_session: { session_id: "rev_ses_1", status: "approved" } }),
      ];
      for (var ai = 0; ai < aliasCards.length; ai += 1) {
        resetDom();
        updateDrawerReviewRow(aliasCards[ai]);
        assertButtonVisible("reviewer session id alias " + ai);
      }

      // --- 4. no reviewer session -> button hidden ---
      var noneCard = baseCard({ review_session_id: null });
      resetDom();
      $("drawer-review-session-btn").hidden = false;
      updateDrawerReviewRow(noneCard);
      assert($("drawer-review-session-btn").hidden === true,
        "without a reviewer session id the reviewer button must be hidden");

      // --- 5. openReviewerSessionChat opens the shared viewer ---
      assert(typeof openReviewerSessionChat === "function",
        "openReviewerSessionChat should be defined in app.js");
      assert(typeof reviewerSessionId === "function",
        "reviewerSessionId helper should be defined in app.js");

      var freshCard = baseCard({});
      var staleCard = { id: "card_rev", review_status: "approved", review_session_id: null };
      currentCard = staleCard;
      viewedSessionId = null;
      viewedSessionCardId = null;
      lastSessionCardId = null;
      requestedUrls = [];
      renderCalls = [];
      setMessages = [];
      $("session-viewer").hidden = true;
      $("session-viewer-session-id").textContent = "";
      $("session-viewer-title").textContent = "";
      $("session-viewer-agent-model").textContent = "";
      $("session-viewer-body").innerHTML = "";
      $("session-viewer-body").children = [];
      fetchHandler = async function (url) {
        if (url === "/api/cards/card_rev") return freshCard;
        if (url === "/api/session/rev_ses_1/messages") {
          return [{
            id: "msg_rev_1",
            role: "assistant",
            finish: "stop",
            time: { created: 1000.0, completed: 1001.0 },
            content: [{ type: "text", text: "reviewer transcript progress" }],
          }];
        }
        throw new Error("unexpected fetch url in harness: " + url);
      };
      await openReviewerSessionChat(staleCard);
      assert($("session-viewer").hidden === false, "shared #session-viewer should be open for the reviewer session");
      assert(String($("session-viewer-session-id").textContent || "") === "rev_ses_1",
        "viewer header session id should be the reviewer session id, got: " + $("session-viewer-session-id").textContent);
      assert(String($("session-viewer-title").textContent || "").indexOf("Reviewer") !== -1,
        "viewer title should name the reviewer, got: " + $("session-viewer-title").textContent);
      var meta = String($("session-viewer-agent-model").textContent || "");
      assert(meta.indexOf("reviewer") !== -1, "viewer agent/model meta should include the reviewer agent, got: " + meta);
      assert(meta.indexOf("claude-sonnet-5") !== -1, "viewer meta should include the reviewer model, got: " + meta);
      assert(meta.indexOf("round") !== -1, "viewer meta should include the reviewer round, got: " + meta);
      assert(requestedUrls.indexOf("/api/cards/card_rev") !== -1,
        "openReviewerSessionChat should refresh the card first; urls: " + requestedUrls.join(","));
      assert(requestedUrls.indexOf("/api/session/rev_ses_1/messages") !== -1,
        "reviewer transcript must load from the standalone session endpoint; urls: " + requestedUrls.join(","));
      assert(renderCalls.length > 0, "reviewer transcript should be rendered in the shared viewer");
      assert(JSON.stringify(renderCalls).indexOf("reviewer transcript progress") !== -1,
        "rendered reviewer transcript should contain the reviewer text; calls: " + JSON.stringify(renderCalls));

      // --- 6. expired reviewer session renders a friendly message ---
      requestedUrls = [];
      renderCalls = [];
      setMessages = [];
      $("session-viewer").hidden = true;
      $("session-viewer-body").innerHTML = "";
      $("session-viewer-body").children = [];
      $("session-viewer-body").textContent = "";
      $("session-chat-error").textContent = "";
      fetchHandler = async function (url) {
        if (url === "/api/cards/card_rev") return freshCard;
        if (url === "/api/session/rev_ses_1/messages") {
          throw new Error("reviewer session not found or expired");
        }
        throw new Error("unexpected fetch url in harness: " + url);
      };
      var threw = null;
      try {
        await openReviewerSessionChat(staleCard);
      } catch (e) {
        threw = e;
      }
      assert(!threw, "expired reviewer session fetch must be handled gracefully, not thrown: " + threw);
      assert($("session-viewer").hidden === false, "viewer should stay open to show the unavailable reviewer message");
      var visible = (
        elText($("session-viewer-body")) + "\n" +
        elText($("session-chat-error")) + "\n" +
        elText($("session-viewer-status")) + "\n" +
        setMessages.join("\n")
      ).toLowerCase();
      assert(visible.indexOf("reviewer") !== -1,
        "expired reviewer message should mention the reviewer session; visible: " + visible);
      assert(visible.indexOf("expired") !== -1 || visible.indexOf("not found") !== -1 || visible.indexOf("unavailable") !== -1,
        "expired reviewer message should explain the session is unavailable/expired; visible: " + visible);

      // --- 7. missing reviewer id shows a friendly message, no throw ---
      setMessages = [];
      $("session-viewer-body").innerHTML = "";
      $("session-viewer-body").children = [];
      $("session-viewer-body").textContent = "";
      $("session-chat-error").textContent = "";
      fetchHandler = async function (url) {
        if (url === "/api/cards/card_no_rev") return { id: "card_no_rev", review_status: "approved" };
        throw new Error("unexpected fetch url in harness: " + url);
      };
      threw = null;
      try {
        await openReviewerSessionChat({ id: "card_no_rev" });
      } catch (e) {
        threw = e;
      }
      assert(!threw, "missing reviewer session id must be handled gracefully, not thrown: " + threw);
      var missingVisible = (
        elText($("session-viewer-body")) + "\n" +
        elText($("session-chat-error")) + "\n" +
        elText($("session-viewer-status")) + "\n" +
        setMessages.join("\n")
      ).toLowerCase();
      assert(missingVisible.indexOf("reviewer") !== -1,
        "missing reviewer session message should mention the reviewer session; visible: " + missingVisible);

      if (typeof print === "function") print("REVIEWER_SESSION_JUMP_OK");
      else console.log("REVIEWER_SESSION_JUMP_OK");
    })().catch(function (e) {
      var failed = "REVIEWER_SESSION_JUMP_FAILED: " + ((e && e.message) || e) + " | " + ((e && e.stack) || e);
      console.log(failed);
      if (typeof print === "function") print(failed);
      throw e;
    });
  } catch (e) {
    console.log("REVIEWER_SESSION_JUMP_FAILED: " + ((e && e.message) || e) + " | " + ((e && e.stack) || e));
    throw e;
  }
})();
"##;

fn run_js_script(prefix: &str, script: &str, expected_marker: &str) -> bool {
    let path: PathBuf = std::env::temp_dir().join(format!("{prefix}-{}.js", Uuid::new_v4()));
    std::fs::write(&path, script).expect("harness script should be writable");
    for runtime in ["node", "gjs"] {
        match Command::new(runtime).arg(&path).output() {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
                let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
                let _ = std::fs::remove_file(&path);
                assert!(
                    output.status.success() && stdout.contains(expected_marker),
                    "JS harness ({runtime}) failed (status: {}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
                    output.status
                );
                return true;
            }
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => panic!("failed to spawn `{runtime}`: {e}"),
        }
    }
    let _ = std::fs::remove_file(&path);
    eprintln!("skipping JS harness: neither node nor gjs found in PATH");
    false
}

#[test]
fn drawer_reviewer_session_button_and_open_flow_in_shared_viewer() {
    let script = format!("{HARNESS_STUB}\n{}\n{HARNESS_DRIVER}\n", app_js_stripped());
    if !run_js_script(
        "opencode-board-reviewer-session-jump",
        &script,
        "REVIEWER_SESSION_JUMP_OK",
    ) {
        eprintln!("skipping reviewer session jump JS harness: no JS runtime found");
    }
}
