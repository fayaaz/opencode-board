//! RED-phase tests: transcript proxies must forward OpenCode pagination.
//!
//! OpenCode 2.4.5 `GET /api/session/:id/message` returns the NEWEST page by
//! default (`limit=50`, newest first) with a `cursor: {next, previous}` body,
//! and accepts `limit` (1..=200), `order` (`asc`|`desc`) and `cursor` query
//! params. The board proxies that endpoint from several places; today none of
//! them forward the query string, so a session/coordinator chat with more
//! than 50 messages silently loses its oldest history on reload (the opening
//! user prompt included).
//!
//! Contract pinned here:
//! - the coordinator transcript, card session messages and the child /
//!   standalone session message routes forward validated `limit`, `order`
//!   and `cursor` params (URL-encoded) and return the upstream JSON verbatim,
//!   cursor included;
//! - walking `cursor.next` reaches every message, the opening prompt
//!   exactly once;
//! - invalid params (`limit` outside 1..=200 or not a number, unknown
//!   `order`, a cursor longer than 1024 chars) are rejected with 400 and a
//!   JSON error naming the offending parameter, and never reach upstream.

use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
// base64("opencode:testpw") == "b3BlbmNvZGU6dGVzdHB3"
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";

/// The fake serves 57 messages: one more than the upstream default page
/// size (50), so the oldest 7 (the opening prompt among them) only exist on
/// the second page.
const MESSAGE_COUNT: usize = 57;
const DEFAULT_LIMIT: usize = 50;
const OLDEST_USER_ID: &str = "msg_oldest_user";

const COORDINATOR_UPSTREAM_SESSION: &str = "ses_coordinator_pagination";
const CARD_UPSTREAM_SESSION: &str = "ses_card_pagination";
const CHILD_UPSTREAM_SESSION: &str = "ses_child1";
const INVALID_UPSTREAM_SESSION: &str = "ses_invalid_params";

// ---------------------------------------------------------------------------
// Temp dirs / DB (mirroring tests/session_views.rs)
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-transcript-pagination-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-transcript-pagination-root-{}",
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
// Fake OpenCode server: a really paginating `GET /api/session/{id}/message`
// ---------------------------------------------------------------------------

/// One recorded upstream transcript request: session id + decoded params.
#[derive(Clone, Debug)]
struct MessageCall {
    session_id: String,
    params: BTreeMap<String, String>,
}

struct FakeState {
    message_calls: Vec<MessageCall>,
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

/// 57 real-v2-shaped messages with ascending `time.created`; the OLDEST is
/// the opening user prompt.
fn fake_messages() -> Vec<Value> {
    (0..MESSAGE_COUNT)
        .map(|i| {
            let created = 1_700_000_000_000_i64 + (i as i64) * 1_000;
            if i == 0 {
                json!({
                    "id": OLDEST_USER_ID,
                    "type": "user",
                    "time": { "created": created },
                    "text": "opening prompt",
                })
            } else if i % 2 == 0 {
                json!({
                    "id": format!("msg_{i:02}"),
                    "type": "user",
                    "time": { "created": created },
                    "text": format!("user message {i}"),
                })
            } else {
                json!({
                    "id": format!("msg_{i:02}"),
                    "type": "assistant",
                    "agent": "build",
                    "model": {
                        "id": "muse-ember-1.1-free",
                        "providerID": "opencode",
                    },
                    "time": { "created": created, "completed": created + 500 },
                    "content": [{ "type": "text", "text": format!("reply {i}") }],
                })
            }
        })
        .collect()
}

/// Upstream pagination: `order` (default desc = newest first), `limit`
/// (default 50, clamped to 1..=200) and an opaque `idx_<n>` cursor where
/// `<n>` is the underlying ascending index of the last returned item.
/// Unknown cursors are opaque: the fake starts from the beginning.
fn paginate(messages: &[Value], params: &BTreeMap<String, String>) -> Value {
    let limit: usize = params
        .get("limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(DEFAULT_LIMIT)
        .clamp(1, 200);
    let desc = params.get("order").map(String::as_str) != Some("asc");
    let mut indices: Vec<usize> = (0..messages.len()).collect();
    if desc {
        indices.reverse();
    }
    let start = match params.get("cursor").filter(|c| !c.is_empty()) {
        Some(cursor) => cursor
            .strip_prefix("idx_")
            .and_then(|n| n.parse::<usize>().ok())
            .and_then(|idx| indices.iter().position(|&i| i == idx).map(|p| p + 1))
            .unwrap_or(0),
        None => 0,
    };
    let page: Vec<usize> = indices[start.min(indices.len())..]
        .iter()
        .take(limit)
        .cloned()
        .collect();
    let next_pos = start + page.len();
    let next = if next_pos < indices.len() {
        page.last().map(|i| format!("idx_{i}"))
    } else {
        None
    };
    let previous = start
        .checked_sub(1)
        .and_then(|p| indices.get(p))
        .map(|i| format!("idx_{i}"));
    json!({
        "data": page.iter().map(|&i| messages[i].clone()).collect::<Vec<_>>(),
        "cursor": { "next": next, "previous": previous },
    })
}

async fn fake_session_message(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let params: BTreeMap<String, String> = params.into_iter().collect();
    let page = paginate(&fake_messages(), &params);
    let mut st = state.lock().expect("fake state lock");
    st.message_calls.push(MessageCall {
        session_id: id,
        params,
    });
    Ok(Json(page))
}

async fn spawn_fake_opencode() -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        message_calls: Vec::new(),
    }));
    let app = Router::new()
        .route("/api/session/{id}/message", get(fake_session_message))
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

// ---------------------------------------------------------------------------
// App helpers (mirroring tests/session_views.rs)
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

async fn get_json(app: Router, uri: &str, cookie: Option<&str>) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "GET", uri, cookie, None).await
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
    let db_url = temp_database_url();
    let (fake_url, fake) = spawn_fake_opencode().await;

    let mut config = Config::for_test(&db_url);
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    config.project_roots = vec![root.clone()];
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
        db_url,
        fake,
    }
}

async fn db_pool(s: &Setup) -> sqlx::SqlitePool {
    sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&s.db_url)
        .await
        .expect("test should connect to the board database")
}

/// Seed an active local coordinator chat session whose upstream session id
/// is known, so the transcript route proxies a deterministic session.
async fn seed_coordinator_session(s: &Setup, upstream_session_id: &str) {
    let pool = db_pool(s).await;
    sqlx::query(
        "INSERT INTO coordinator_chat_sessions \
         (id, project_id, session_id, title, is_active, created_at, updated_at) \
         VALUES (?, ?, ?, ?, 1, ?, ?)",
    )
    .bind("local_coord_pagination")
    .bind(&s.project_id)
    .bind(upstream_session_id)
    .bind("Pagination")
    .bind("2026-01-01T00:00:00+00:00")
    .bind("2026-01-01T00:00:00+00:00")
    .execute(&pool)
    .await
    .expect("test should seed a coordinator chat session");
    pool.close().await;
}

async fn create_card_ok(s: &Setup, title: &str) -> String {
    let (status, _h, card) = post_json(
        s.app.clone(),
        "/api/cards",
        &json!({
            "project_id": s.project_id,
            "title": title,
            "description": "transcript pagination",
        }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create card should succeed, got: {card}"
    );
    card["id"]
        .as_str()
        .unwrap_or_else(|| panic!("card should have a string id, got: {card}"))
        .to_owned()
}

/// Attach an upstream session id to a card without driving the coordinator.
async fn seed_card_session(s: &Setup, card_id: &str, session_id: &str) {
    let pool = db_pool(s).await;
    sqlx::query("UPDATE cards SET session_id = ? WHERE id = ?")
        .bind(session_id)
        .bind(card_id)
        .execute(&pool)
        .await
        .expect("test should attach a session id to the card");
    pool.close().await;
}

// ---------------------------------------------------------------------------
// Recorded-call assertions
// ---------------------------------------------------------------------------

fn message_calls_for(fake: &Arc<Mutex<FakeState>>, session_id: &str) -> Vec<MessageCall> {
    fake.lock()
        .expect("fake state lock")
        .message_calls
        .iter()
        .filter(|call| call.session_id == session_id)
        .cloned()
        .collect()
}

fn all_message_calls(fake: &Arc<Mutex<FakeState>>) -> Vec<MessageCall> {
    fake.lock().expect("fake state lock").message_calls.clone()
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

fn last_call(fake: &Arc<Mutex<FakeState>>, session_id: &str) -> MessageCall {
    message_calls_for(fake, session_id)
        .pop()
        .unwrap_or_else(|| {
            panic!(
                "fake should have received GET /api/session/{session_id}/message, recorded calls: {:?}",
                all_message_calls(fake)
            )
        })
}

/// The board must return the upstream JSON verbatim, cursor object included.
fn assert_upstream_cursor_preserved(body: &Value) {
    assert!(
        body.get("cursor")
            .and_then(|cursor| cursor.get("next"))
            .is_some(),
        "board response must preserve the upstream cursor object ({{next, previous}}), got: {body}"
    );
}

// ---------------------------------------------------------------------------
// 1. Coordinator transcript forwards validated pagination params
// ---------------------------------------------------------------------------

#[tokio::test]
async fn coordinator_transcript_forwards_pagination() {
    let s = setup().await;
    seed_coordinator_session(&s, COORDINATOR_UPSTREAM_SESSION).await;

    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!(
            "/api/projects/{}/coordinator-chat/transcript?limit=200&order=asc&cursor=cur%2F%2B",
            s.project_id
        ),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator transcript should succeed, got: {body}"
    );

    let call = last_call(&s.fake, COORDINATOR_UPSTREAM_SESSION);
    assert_eq!(
        call.params,
        // `cur%2F%2B` is exactly one URL-decode away from `cur/+` (no
        // ambiguous trailing `=`), so this proves the params are forwarded
        // encoded and decoded exactly once.
        params(&[("limit", "200"), ("order", "asc"), ("cursor", "cur/+")]),
        "the coordinator transcript must forward limit/order/cursor to upstream \
         (URL-decoded exactly once), recorded call: {call:?}"
    );

    assert_upstream_cursor_preserved(&body);
}

// ---------------------------------------------------------------------------
// 2. Walking cursor.next keeps the full history, opening prompt included
// ---------------------------------------------------------------------------

#[tokio::test]
async fn coordinator_transcript_pagination_walk_keeps_oldest() {
    let s = setup().await;
    seed_coordinator_session(&s, COORDINATOR_UPSTREAM_SESSION).await;

    let (status, _h, first) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/coordinator-chat/transcript", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator transcript should succeed, got: {first}"
    );
    let first_items = first["data"].as_array().unwrap_or_else(|| {
        panic!("default transcript page should have a data array, got: {first}")
    });
    assert_eq!(
        first_items.len(),
        DEFAULT_LIMIT,
        "the default upstream page is the newest {DEFAULT_LIMIT} messages, got: {first}"
    );
    let next = first["cursor"]["next"]
        .as_str()
        .unwrap_or_else(|| {
            panic!("the first page must expose cursor.next for the older page, got: {first}")
        })
        .to_owned();
    assert!(
        !first_items
            .iter()
            .any(|item| item["id"].as_str() == Some(OLDEST_USER_ID)),
        "the opening prompt is older than the first page and must not be on it, got: {first}"
    );

    let (status, _h, second) = get_json(
        s.app.clone(),
        &format!(
            "/api/projects/{}/coordinator-chat/transcript?cursor={next}",
            s.project_id
        ),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "second transcript page should succeed, got: {second}"
    );
    let second_items = second["data"].as_array().unwrap_or_else(|| {
        panic!("second transcript page should have a data array, got: {second}")
    });
    assert_eq!(
        second_items.len(),
        MESSAGE_COUNT - DEFAULT_LIMIT,
        "the second page (fetched with the first page's cursor.next) holds the remaining \
         {} messages",
        MESSAGE_COUNT - DEFAULT_LIMIT
    );

    let ids: Vec<String> = first_items
        .iter()
        .chain(second_items.iter())
        .map(|item| {
            item["id"]
                .as_str()
                .unwrap_or_else(|| panic!("message should have a string id, got: {item}"))
                .to_owned()
        })
        .collect();
    let oldest_count = ids.iter().filter(|id| *id == OLDEST_USER_ID).count();
    assert_eq!(
        oldest_count, 1,
        "walking cursor.next must reach the opening prompt exactly once, ids: {ids:?}"
    );
    let unique: std::collections::BTreeSet<&String> = ids.iter().collect();
    assert_eq!(
        unique.len(),
        MESSAGE_COUNT,
        "the union of both pages must hold all {MESSAGE_COUNT} messages, ids: {ids:?}"
    );
}

// ---------------------------------------------------------------------------
// 3. Card session messages forward validated pagination params
// ---------------------------------------------------------------------------

#[tokio::test]
async fn card_session_messages_forwards_pagination() {
    let s = setup().await;
    let card_id = create_card_ok(&s, "Paginated session card").await;
    seed_card_session(&s, &card_id, CARD_UPSTREAM_SESSION).await;

    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/messages?limit=10&cursor=idx_10&order=desc"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "card messages should succeed, got: {body}"
    );

    let call = last_call(&s.fake, CARD_UPSTREAM_SESSION);
    assert_eq!(
        call.params,
        params(&[("limit", "10"), ("cursor", "idx_10"), ("order", "desc")]),
        "card session messages must forward limit/cursor/order to upstream, recorded call: {call:?}"
    );

    assert_upstream_cursor_preserved(&body);
}

// ---------------------------------------------------------------------------
// 4. Child + standalone session messages forward validated pagination params
// ---------------------------------------------------------------------------

#[tokio::test]
async fn child_and_standalone_session_messages_forward_pagination() {
    let s = setup().await;
    let card_id = create_card_ok(&s, "Child session card").await;

    let (status, _h, card_body) = get_json(
        s.app.clone(),
        &format!(
            "/api/cards/{card_id}/sessions/{CHILD_UPSTREAM_SESSION}/messages?limit=5&cursor=idx_5"
        ),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "card child-session messages should succeed, got: {card_body}"
    );

    let (status, _h, standalone_body) = get_json(
        s.app.clone(),
        &format!("/api/session/{CHILD_UPSTREAM_SESSION}/messages?limit=5&cursor=idx_5"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "standalone session messages should succeed, got: {standalone_body}"
    );

    let calls = message_calls_for(&s.fake, CHILD_UPSTREAM_SESSION);
    assert_eq!(
        calls.len(),
        2,
        "both the card-scoped and the standalone route should reach upstream once, calls: {calls:?}"
    );
    let expected = params(&[("limit", "5"), ("cursor", "idx_5")]);
    assert_eq!(
        calls[0].params, expected,
        "card child-session messages must forward limit/cursor, recorded call: {:?}",
        calls[0]
    );
    assert_eq!(
        calls[1].params, expected,
        "standalone session messages must forward limit/cursor, recorded call: {:?}",
        calls[1]
    );

    assert_upstream_cursor_preserved(&card_body);
    assert_upstream_cursor_preserved(&standalone_body);
}

// ---------------------------------------------------------------------------
// 5. Invalid pagination params are rejected before any upstream call
// ---------------------------------------------------------------------------

async fn assert_rejected(s: &Setup, url: &str, param: &str, fake_session: &str) {
    let before = message_calls_for(&s.fake, fake_session).len();
    let (status, _h, body) = get_json(s.app.clone(), url, Some(&s.cookie)).await;
    let preview: String = body.to_string().chars().take(200).collect();
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "invalid {param} should be 400, got status {status} body (truncated): {preview} \
         (url: {url})"
    );
    let error = body["error"]
        .as_str()
        .unwrap_or_else(|| panic!("400 body should carry a string error, got: {body}"));
    assert!(
        error.contains(param),
        "400 error should name the offending parameter {param:?}, got: {error}"
    );
    let after = message_calls_for(&s.fake, fake_session).len();
    assert_eq!(
        after,
        before,
        "an invalid {param} must never reach upstream, recorded calls: {:?}",
        all_message_calls(&s.fake)
    );
}

#[tokio::test]
async fn invalid_pagination_params_are_rejected() {
    let s = setup().await;
    seed_coordinator_session(&s, COORDINATOR_UPSTREAM_SESSION).await;
    let card_id = create_card_ok(&s, "Invalid params card").await;
    seed_card_session(&s, &card_id, INVALID_UPSTREAM_SESSION).await;

    let long_cursor = format!("cursor={}", "x".repeat(1025));
    let invalid = [
        ("limit=0", "limit"),
        ("limit=201", "limit"),
        ("limit=abc", "limit"),
        ("order=sideways", "order"),
        (long_cursor.as_str(), "cursor"),
    ];

    let coordinator = format!("/api/projects/{}/coordinator-chat/transcript", s.project_id);
    let card = format!("/api/cards/{card_id}/messages");
    for (query, param) in invalid {
        assert_rejected(
            &s,
            &format!("{coordinator}?{query}"),
            param,
            COORDINATOR_UPSTREAM_SESSION,
        )
        .await;
        assert_rejected(
            &s,
            &format!("{card}?{query}"),
            param,
            INVALID_UPSTREAM_SESSION,
        )
        .await;
    }
}
