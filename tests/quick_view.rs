//! Quick view ("Now" strip) data contract.
//!
//! The quick view above the board needs richer live agent activity without
//! breaking existing card JSON. Contract:
//!
//! - Every card keeps its existing fields (including
//!   `live_child_session_ids` as an array of strings) and gains additive
//!   `live_session_tree` (flat nodes) and `quick_view` objects.
//! - `quick_view.ticket_key` mirrors the card's ticket key/slug.
//! - `quick_view.implementer` describes the implementing session/agent/model
//!   and whether it is running right now.
//! - `quick_view.reviewer` describes the AI reviewer session/agent/model,
//!   review status/verdict/round and whether the review is running; it is
//!   `null` when no review session/agent/status exists.
//! - `quick_view.tree` is the implementer node with nested subagent children
//!   (parent -> child -> grandchild) carrying ids, parent links,
//!   agent/model identity and a `running` flag.
//! - `quick_view.running` is true when the implementer, the reviewer or any
//!   subagent node is running on an In Progress card. Stored liveness data
//!   on a card that has left In Progress is stale and must not be surfaced
//!   as running (no live child ids/tree, no reviewer/implementer glow).
//!
//! Static UI contract: `static/app.js` renders the ticket key, the
//! agent/subagent tree with model logos (and an initials fallback), distinct
//! Implementer/Reviewer role labels and a running glow that respects
//! `prefers-reduced-motion`; `static/style.css` carries the glow animation
//! and the reduced-motion fallback.

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use tower::ServiceExt;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-quick-view-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root =
        std::env::temp_dir().join(format!("opencode-board-quick-view-root-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&root).expect("project root should be creatable");
    std::fs::canonicalize(&root).expect("project root should canonicalize")
}

fn project_dir(root: &Path, name: &str) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).expect("project dir should be creatable");
    std::fs::canonicalize(&dir).expect("project dir should canonicalize")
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
        Some(payload) => Body::from(serde_json::to_string(payload).expect("payload serializes")),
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

async fn get_text(app: Router, uri: &str) -> (StatusCode, String) {
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("request should build");
    let (status, _headers, bytes) = send(app, request).await;
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

struct Setup {
    app: Router,
    cookie: String,
    db_url: String,
    project_id: String,
    card_id: String,
}

async fn setup() -> Setup {
    let root = temp_project_root();
    let db_url = temp_database_url();
    let config = Config::for_test(&db_url);
    let app = build_app(config).await.expect("build_app should succeed");
    let (status, headers, _body) = post_json(
        app.clone(),
        "/api/auth/bootstrap",
        &json!({ "email": EMAIL, "name": NAME, "password": PASSWORD }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "bootstrap should succeed");
    let cookie = session_cookie_pair(&headers);
    let dir = project_dir(&root, "quick-view-project");
    let (status, _h, project) = post_json(
        app.clone(),
        "/api/projects",
        &json!({ "name": "Quick View", "directory": dir.display().to_string() }),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "project: {project}");
    let project_id = project["id"].as_str().expect("project id").to_owned();
    let (status, _h, card) = post_json(
        app.clone(),
        "/api/cards",
        &json!({ "project_id": project_id, "title": "Quick view card" }),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "card: {card}");
    let card_id = card["id"].as_str().expect("card id").to_owned();
    Setup {
        app,
        cookie,
        db_url,
        project_id,
        card_id,
    }
}

async fn db_pool(s: &Setup) -> sqlx::SqlitePool {
    sqlx::SqlitePool::connect(&s.db_url)
        .await
        .expect("test database should connect")
}

async fn fetch_card(s: &Setup) -> Value {
    let (status, _h, card) = get_json(
        s.app.clone(),
        &format!("/api/cards/{}", s.card_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "card fetch: {card}");
    card
}

async fn move_card_to(s: &Setup, kind: &str) {
    let pool = db_pool(s).await;
    let list_id: String =
        sqlx::query_scalar("SELECT id FROM lists WHERE project_id = ? AND kind = ?")
            .bind(&s.project_id)
            .bind(kind)
            .fetch_one(&pool)
            .await
            .expect("list for kind should exist");
    sqlx::query("UPDATE cards SET list_id = ? WHERE id = ?")
        .bind(&list_id)
        .bind(&s.card_id)
        .execute(&pool)
        .await
        .expect("card should move");
    pool.close().await;
}

#[tokio::test]
async fn quick_view_exposes_implementer_reviewer_and_nested_subagents() {
    let s = setup().await;
    let pool = db_pool(&s).await;
    sqlx::query(
        "UPDATE cards SET session_id = ?, agent_slug = ?, \
         model_provider_id = ?, model_id = ?, model_variant = ?, \
         review_session_id = ?, review_agent = ?, review_provider_id = ?, \
         review_model = ?, review_variant = ?, review_rounds = ?, \
         review_status = ?, review_verdict = ?, \
         ticket_key = ?, ticket_seq = ?, \
         live_child_sessions = ? WHERE id = ?",
    )
    .bind("ses_impl")
    .bind("build")
    .bind("anthropic")
    .bind("claude-sonnet-4")
    .bind(Option::<String>::None)
    .bind("ses_review")
    .bind("tdd-reviewer")
    .bind("openai")
    .bind("gpt-5")
    .bind(Option::<String>::None)
    .bind(2_i64)
    .bind("reviewing")
    .bind(Option::<String>::None)
    .bind("OPENCO-156")
    .bind(156_i64)
    .bind(
        json!([
            { "id": "ses_child", "parent_id": "ses_impl", "agent": "tdd-tester",
              "provider_id": "deepseek", "model_id": "deepseek-v4", "running": true },
            { "id": "ses_grand", "parent_id": "ses_child", "agent": "free-flint",
              "provider_id": "qwen", "model_id": "qwen3", "running": true }
        ])
        .to_string(),
    )
    .bind(&s.card_id)
    .execute(&pool)
    .await
    .expect("card metadata should update");
    pool.close().await;

    let card = fetch_card(&s).await;
    // This card is not In Progress, so the stored rich child nodes are stale
    // liveness data: they must not be surfaced as live or running. The
    // additive reviewer/implementer metadata is still preserved verbatim.
    assert_eq!(card["title"], json!("Quick view card"));
    assert_eq!(card["session_running"], json!(false), "card: {card}");
    assert_eq!(
        card["live_child_session_ids"],
        json!([]),
        "stale children must not be surfaced on a non-In Progress card: {card}"
    );
    assert_eq!(card["live_session_tree"], json!([]), "card: {card}");
    let qv = &card["quick_view"];
    assert_eq!(qv["ticket_key"], json!("OPENCO-156"), "card: {card}");
    let impl_role = &qv["implementer"];
    assert_eq!(impl_role["role"], json!("implementer"), "card: {card}");
    assert_eq!(impl_role["session_id"], json!("ses_impl"));
    assert_eq!(impl_role["agent"], json!("build"));
    assert_eq!(impl_role["provider_id"], json!("anthropic"));
    assert_eq!(impl_role["model_id"], json!("claude-sonnet-4"));
    let reviewer = &qv["reviewer"];
    assert_eq!(reviewer["role"], json!("reviewer"), "card: {card}");
    assert_eq!(reviewer["session_id"], json!("ses_review"));
    assert_eq!(reviewer["agent"], json!("tdd-reviewer"));
    assert_eq!(reviewer["provider_id"], json!("openai"));
    assert_eq!(reviewer["model_id"], json!("gpt-5"));
    assert_eq!(reviewer["round"], json!(2));
    assert_eq!(reviewer["status"], json!("reviewing"));
    assert_eq!(reviewer["verdict"], Value::Null);
    assert_eq!(
        reviewer["running"],
        json!(false),
        "stale reviewing status on a non-In Progress card must not report running: {card}"
    );
    let tree = qv["tree"].as_array().expect("tree array");
    assert_eq!(tree.len(), 1, "one implementer root: {card}");
    assert_eq!(tree[0]["id"], json!("ses_impl"));
    assert_eq!(tree[0]["role"], json!("implementer"));
    assert_eq!(
        tree[0]["children"],
        json!([]),
        "stale subagents must not appear in the quick-view tree: {card}"
    );
    assert_eq!(
        qv["running"],
        json!(false),
        "stale children/review status must not make a non-In Progress card run: {card}"
    );
}

#[tokio::test]
async fn quick_view_handles_legacy_string_children_and_no_reviewer() {
    let s = setup().await;
    move_card_to(&s, "in_progress").await;
    let pool = db_pool(&s).await;
    sqlx::query("UPDATE cards SET session_id = ?, live_child_sessions = ? WHERE id = ?")
        .bind("ses_impl")
        .bind(json!(["ses_a", "ses_b"]).to_string())
        .bind(&s.card_id)
        .execute(&pool)
        .await
        .expect("card metadata should update");
    pool.close().await;

    let card = fetch_card(&s).await;
    assert_eq!(card["live_child_session_ids"], json!(["ses_a", "ses_b"]));
    let qv = &card["quick_view"];
    assert_eq!(qv["implementer"]["running"], json!(true), "card: {card}");
    assert_eq!(qv["running"], json!(true), "card: {card}");
    assert_eq!(qv["reviewer"], Value::Null, "card: {card}");
    let tree = qv["tree"].as_array().expect("tree array");
    assert_eq!(tree.len(), 1);
    let children = tree[0]["children"].as_array().expect("children");
    let ids: Vec<&str> = children.iter().filter_map(|n| n["id"].as_str()).collect();
    assert_eq!(ids, vec!["ses_a", "ses_b"], "card: {card}");
    for child in children {
        assert_eq!(child["running"], json!(true));
        assert_eq!(child["role"], json!("subagent"));
        assert_eq!(child["agent"], Value::Null);
    }
}

#[tokio::test]
async fn quick_view_idle_when_card_is_not_in_progress() {
    let s = setup().await;
    let pool = db_pool(&s).await;
    sqlx::query("UPDATE cards SET session_id = ? WHERE id = ?")
        .bind("ses_impl")
        .bind(&s.card_id)
        .execute(&pool)
        .await
        .expect("card metadata should update");
    pool.close().await;

    let card = fetch_card(&s).await;
    let qv = &card["quick_view"];
    assert_eq!(qv["implementer"]["running"], json!(false), "card: {card}");
    assert_eq!(qv["running"], json!(false), "card: {card}");
}

/// OPENCO-165: a card in Review can retain stale `live_child_sessions` and a
/// stale `review_status='reviewing'` after the implementer/reviewer went idle
/// and landing failed. The read path must not report that state as running.
#[tokio::test]
async fn quick_view_review_card_ignores_stale_liveness() {
    let s = setup().await;
    move_card_to(&s, "review").await;
    let pool = db_pool(&s).await;
    sqlx::query(
        "UPDATE cards SET session_id = ?, agent_slug = ?, \
         model_provider_id = ?, model_id = ?, \
         review_session_id = ?, review_agent = ?, review_provider_id = ?, \
         review_model = ?, review_rounds = ?, review_status = ?, \
         review_owner = ?, review_lease_expires_at = ?, \
         landing_status = ?, ticket_key = ?, ticket_seq = ?, \
         live_child_sessions = ? WHERE id = ?",
    )
    .bind("ses_impl")
    .bind("build")
    .bind("anthropic")
    .bind("claude-sonnet-4")
    .bind("ses_review")
    .bind("tdd-reviewer")
    .bind("openai")
    .bind("gpt-5")
    .bind(3_i64)
    .bind("reviewing")
    .bind(Option::<String>::None)
    .bind(Option::<String>::None)
    .bind("failed")
    .bind("OPENCO-150")
    .bind(150_i64)
    .bind(
        json!([
            { "id": "ses_child", "parent_id": "ses_impl", "role": "subagent",
              "agent": "tdd-tester", "provider_id": "deepseek",
              "model_id": "deepseek-v4", "running": true }
        ])
        .to_string(),
    )
    .bind(&s.card_id)
    .execute(&pool)
    .await
    .expect("card metadata should update");
    pool.close().await;

    let card = fetch_card(&s).await;
    assert_eq!(card["list_kind"], json!("review"), "card: {card}");
    assert_eq!(card["session_running"], json!(false), "card: {card}");
    assert_eq!(card["landing_status"], json!("failed"), "card: {card}");
    assert_eq!(
        card["live_child_session_ids"],
        json!([]),
        "stale child must not be surfaced on a Review card: {card}"
    );
    assert_eq!(card["live_session_tree"], json!([]), "card: {card}");
    assert_eq!(card["review"]["stale"], json!(true), "card: {card}");

    let qv = &card["quick_view"];
    assert_eq!(qv["ticket_key"], json!("OPENCO-150"), "card: {card}");
    assert_eq!(qv["implementer"]["role"], json!("implementer"));
    assert_eq!(qv["implementer"]["session_id"], json!("ses_impl"));
    assert_eq!(qv["implementer"]["agent"], json!("build"));
    assert_eq!(qv["implementer"]["running"], json!(false), "card: {card}");
    // The additive reviewer/audit shape stays intact even though the run is
    // idle: only the running flag is derived from stale review status.
    let reviewer = &qv["reviewer"];
    assert!(reviewer.is_object(), "reviewer node missing: {card}");
    assert_eq!(reviewer["role"], json!("reviewer"));
    assert_eq!(reviewer["session_id"], json!("ses_review"));
    assert_eq!(reviewer["agent"], json!("tdd-reviewer"));
    assert_eq!(reviewer["provider_id"], json!("openai"));
    assert_eq!(reviewer["model_id"], json!("gpt-5"));
    assert_eq!(reviewer["round"], json!(3));
    assert_eq!(reviewer["status"], json!("reviewing"), "card: {card}");
    assert_eq!(reviewer["verdict"], Value::Null, "card: {card}");
    assert_eq!(
        reviewer["running"],
        json!(false),
        "stale reviewing status must not glow: {card}"
    );
    let tree = qv["tree"].as_array().expect("tree array");
    assert_eq!(tree.len(), 1, "card: {card}");
    assert_eq!(tree[0]["id"], json!("ses_impl"));
    assert_eq!(
        tree[0]["children"],
        json!([]),
        "stale child must not be nested on a Review card: {card}"
    );
    assert_eq!(qv["running"], json!(false), "card: {card}");
}

/// OPENCO-165 cycle 3b regression: a Review card whose landing has ended
/// (`failed`, `landing`, `landed` or `needs-input`) must not glow even when its
/// review marker still has a non-empty owner and a future lease, i.e. when
/// `review.stale` is false. This pins the case the sibling
/// `quick_view_review_card_ignores_stale_liveness` test does not: it nulls the
/// owner/lease, so it passes via the pre-existing stale flag alone.
#[tokio::test]
async fn quick_view_landing_failed_review_does_not_glow_with_valid_lease() {
    let s = setup().await;
    move_card_to(&s, "review").await;
    let pool = db_pool(&s).await;
    sqlx::query(
        "UPDATE cards SET session_id = ?, agent_slug = ?, \
         model_provider_id = ?, model_id = ?, \
         review_session_id = ?, review_agent = ?, review_provider_id = ?, \
         review_model = ?, review_rounds = ?, review_status = ?, \
         review_owner = ?, review_lease_expires_at = ?, \
         landing_status = ?, ticket_key = ?, ticket_seq = ? WHERE id = ?",
    )
    .bind("ses_impl")
    .bind("build")
    .bind("anthropic")
    .bind("claude-sonnet-4")
    .bind("ses_review")
    .bind("tdd-reviewer")
    .bind("openai")
    .bind("gpt-5")
    .bind(3_i64)
    .bind("reviewing")
    .bind("board")
    .bind("2999-01-01T00:00:00Z")
    .bind("failed")
    .bind("OPENCO-150")
    .bind(150_i64)
    .bind(&s.card_id)
    .execute(&pool)
    .await
    .expect("card metadata should update");
    pool.close().await;

    for landing_status in ["failed", "landing", "landed", "needs-input"] {
        let pool = db_pool(&s).await;
        sqlx::query("UPDATE cards SET landing_status = ? WHERE id = ?")
            .bind(landing_status)
            .bind(&s.card_id)
            .execute(&pool)
            .await
            .expect("landing status should update");
        pool.close().await;

        let card = fetch_card(&s).await;
        assert_eq!(card["list_kind"], json!("review"), "card: {card}");
        assert_eq!(
            card["landing_status"],
            json!(landing_status),
            "card: {card}"
        );
        assert_eq!(
            card["review"]["stale"],
            json!(false),
            "a valid owner + future lease must not be reported stale: {card}"
        );
        assert_eq!(card["review"]["owner"], json!("board"), "card: {card}");

        let qv = &card["quick_view"];
        assert_eq!(qv["ticket_key"], json!("OPENCO-150"), "card: {card}");
        assert_eq!(qv["implementer"]["running"], json!(false), "card: {card}");
        // Raw card fields stay additive/unchanged on a read-only path; only
        // the derived liveness flags may reflect the ended landing.
        let reviewer = &qv["reviewer"];
        assert!(reviewer.is_object(), "reviewer node missing: {card}");
        assert_eq!(reviewer["role"], json!("reviewer"), "card: {card}");
        assert_eq!(reviewer["session_id"], json!("ses_review"));
        assert_eq!(reviewer["agent"], json!("tdd-reviewer"));
        assert_eq!(reviewer["provider_id"], json!("openai"));
        assert_eq!(reviewer["model_id"], json!("gpt-5"));
        assert_eq!(reviewer["round"], json!(3));
        assert_eq!(reviewer["status"], json!("reviewing"), "card: {card}");
        assert_eq!(reviewer["verdict"], Value::Null, "card: {card}");
        assert_eq!(
            reviewer["running"],
            json!(false),
            "landing_status={landing_status} with a valid lease must not glow: {card}"
        );
        assert_eq!(
            qv["running"],
            json!(false),
            "landing_status={landing_status} with a valid lease must not glow: {card}"
        );
    }
}

/// Control: a healthy in-flight review (card in Review, owner set, unexpired
/// lease) still reports the reviewer as running, so the stale guard does not
/// hide genuine work.
#[tokio::test]
async fn quick_view_healthy_review_reports_reviewer_running() {
    let s = setup().await;
    move_card_to(&s, "review").await;
    let pool = db_pool(&s).await;
    sqlx::query(
        "UPDATE cards SET session_id = ?, review_session_id = ?, review_agent = ?, \
         review_status = ?, review_owner = ?, review_lease_expires_at = ? WHERE id = ?",
    )
    .bind("ses_impl")
    .bind("ses_review")
    .bind("tdd-reviewer")
    .bind("reviewing")
    .bind("board")
    .bind("2999-01-01T00:00:00Z")
    .bind(&s.card_id)
    .execute(&pool)
    .await
    .expect("card metadata should update");
    pool.close().await;

    let card = fetch_card(&s).await;
    assert_eq!(card["list_kind"], json!("review"), "card: {card}");
    assert_eq!(card["review"]["stale"], json!(false), "card: {card}");
    let qv = &card["quick_view"];
    let reviewer = &qv["reviewer"];
    assert_eq!(reviewer["role"], json!("reviewer"), "card: {card}");
    assert_eq!(reviewer["session_id"], json!("ses_review"));
    assert_eq!(reviewer["status"], json!("reviewing"), "card: {card}");
    assert_eq!(
        reviewer["running"],
        json!(true),
        "healthy reviewing run must report running: {card}"
    );
    assert_eq!(qv["running"], json!(true), "card: {card}");
}

/// Control: rich live child nodes on an In Progress card are still surfaced
/// and reported as running; the stale-data guard must not hide genuine work.
#[tokio::test]
async fn quick_view_in_progress_surfaces_rich_live_children() {
    let s = setup().await;
    move_card_to(&s, "in_progress").await;
    let pool = db_pool(&s).await;
    sqlx::query("UPDATE cards SET session_id = ?, live_child_sessions = ? WHERE id = ?")
        .bind("ses_impl")
        .bind(
            json!([
                { "id": "ses_child", "parent_id": "ses_impl", "role": "subagent",
                  "agent": "tdd-tester", "provider_id": "deepseek",
                  "model_id": "deepseek-v4", "running": true },
                { "id": "ses_grand", "parent_id": "ses_child", "role": "subagent",
                  "agent": "free-flint", "provider_id": "qwen",
                  "model_id": "qwen3", "running": true }
            ])
            .to_string(),
        )
        .bind(&s.card_id)
        .execute(&pool)
        .await
        .expect("card metadata should update");
    pool.close().await;

    let card = fetch_card(&s).await;
    assert_eq!(card["list_kind"], json!("in_progress"), "card: {card}");
    assert_eq!(card["session_running"], json!(true), "card: {card}");
    assert_eq!(
        card["live_child_session_ids"],
        json!(["ses_child", "ses_grand"]),
        "card: {card}"
    );
    let qv = &card["quick_view"];
    assert_eq!(qv["implementer"]["running"], json!(true), "card: {card}");
    let tree = qv["tree"].as_array().expect("tree array");
    let child = &tree[0]["children"][0];
    assert_eq!(child["id"], json!("ses_child"), "card: {card}");
    assert_eq!(child["parent_id"], json!("ses_impl"));
    assert_eq!(child["agent"], json!("tdd-tester"));
    assert_eq!(child["provider_id"], json!("deepseek"));
    assert_eq!(child["model_id"], json!("deepseek-v4"));
    assert_eq!(child["running"], json!(true), "card: {card}");
    let grand = &child["children"][0];
    assert_eq!(grand["id"], json!("ses_grand"), "card: {card}");
    assert_eq!(grand["parent_id"], json!("ses_child"));
    assert_eq!(grand["agent"], json!("free-flint"));
    assert_eq!(grand["running"], json!(true), "card: {card}");
    assert_eq!(qv["running"], json!(true), "card: {card}");
}

#[tokio::test]
async fn board_endpoint_includes_quick_view() {
    let s = setup().await;
    let (status, _h, board) = get_json(s.app.clone(), "/api/board", Some(&s.cookie)).await;
    assert_eq!(status, StatusCode::OK, "board: {board}");
    let card = board["lists"]
        .as_array()
        .expect("lists")
        .iter()
        .flat_map(|list| list["cards"].as_array().cloned().unwrap_or_default())
        .find(|card| card["id"] == json!(s.card_id))
        .unwrap_or_else(|| panic!("card should be on the board: {board}"));
    assert!(card["quick_view"].is_object(), "card: {card}");
}

#[tokio::test]
async fn ui_exposes_quick_view_richness() {
    let s = setup().await;
    let (status, body) = get_text(s.app.clone(), "/app.js").await;
    assert_eq!(status, StatusCode::OK);
    for needle in [
        "quickViewTicketKey",
        "quickViewTree",
        "modelLogoInfo",
        "quickViewRoleLabel",
        "quickViewMotionClass",
        "card-agent-tree",
        "card-agent-node",
        "card-agent-running-dot",
        "data-role",
        "data-session-id",
        "running-badge",
        "child-session-badge",
        "cardIsInProgress",
        "model-logo",
        "Implementer",
        "Reviewer",
        "Subagent",
        "prefers-reduced-motion",
    ] {
        assert!(
            body.contains(needle),
            "GET /app.js should contain {needle:?}"
        );
    }
    for stale in [
        "renderBoardNowStrip",
        "board-now-strip",
        "now-chip",
        "now-agent-node",
    ] {
        assert!(
            !body.contains(stale),
            "GET /app.js should no longer contain {stale:?}"
        );
    }
    let (status, css) = get_text(s.app, "/style.css").await;
    assert_eq!(status, StatusCode::OK);
    for needle in [
        ".card-agent-tree",
        ".card-agent-node",
        ".card-agent-running-dot",
        ".model-logo",
        "prefers-reduced-motion",
        "@keyframes card-agent-",
    ] {
        assert!(
            css.contains(needle),
            "GET /style.css should contain {needle:?}"
        );
    }
    assert!(
        !css.contains(".now-agent-node"),
        "GET /style.css should no longer contain .now-agent-node"
    );
}
