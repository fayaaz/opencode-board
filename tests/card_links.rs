//! Integration tests for card links.
//!
//! Contract (migration `migrations/0033_card_links.sql` + backend
//! handlers):
//! - Cards can be linked to other cards in the same project with an
//!   arbitrary non-empty relation label (e.g. `"blocks"`).
//! - `POST /api/cards/{id}/links` `{relation, target}` where `target` is a
//!   card id OR a (case-insensitive) ticket key in the source card's
//!   project -> 200/201 `{link, links}`; `link` carries `id, project_id,
//!   source_card_id, target_card_id, relation, created_by, created_at`
//!   plus, from the path card's perspective, `direction`
//!   (`outgoing`/`incoming`), `card_id` (the OTHER card), `ticket_key`,
//!   `title`, `list_kind`, `list_name`, `status` (== `list_kind`) and
//!   `missing:false`.
//! - `GET /api/cards/{id}/links` -> `{card_id, links}` with every link
//!   involving the card in either direction, perspective-flipped.
//! - `DELETE /api/cards/{id}/links/{link_id}` for an involved card in the
//!   link's project -> 200 `{deleted:true, links}`; unknown/uninvolved
//!   link -> 404.
//! - Validation: empty/whitespace relation -> 400; unknown target -> 404;
//!   cross-project target -> 400/404 (never success); self-link -> 400;
//!   exact duplicate (source, target, relation) -> 409.
//! - Additive JSON: `GET /api/cards/{id}` and board JSON
//!   (`/api/projects/{id}/board`, `/api/board`) cards gain `links`.
//! - Auth: human cookie and project-scoped Bearer (`board` CLI) tokens can
//!   GET/POST/DELETE links; a token for another project gets 403/404.
//! - Persistence across an app restart on the same SQLite file, and a
//!   link whose other card is missing renders `missing:true` with
//!   null/absent card fields instead of breaking the responses.
//!
//! Harness mirrors tests/board.rs / tests/ticket_keys.rs /
//! tests/comments.rs: `Config::for_test(<temp sqlite>)` + `build_app`
//! driven with `tower::ServiceExt::oneshot`, user bootstrap through the
//! real auth endpoints, fresh temp DB/dir per test. No OpenCode calls are
//! involved in card/link CRUD, so no fake upstream is needed.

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

// ---------------------------------------------------------------------------
// Temp dirs / DB (mirroring tests/board.rs)
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-card-links-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root =
        std::env::temp_dir().join(format!("opencode-board-card-links-root-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&root).expect("project root should be creatable");
    std::fs::canonicalize(&root).expect("project root should canonicalize")
}

fn project_dir(root: &Path, name: &str) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).expect("project dir should be creatable");
    std::fs::canonicalize(&dir).expect("project dir should canonicalize")
}

// ---------------------------------------------------------------------------
// App helpers (mirroring tests/board.rs, plus Bearer auth)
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

#[derive(Clone)]
enum Auth {
    Cookie(String),
    Bearer(String),
    None,
}

async fn request_json_auth(
    app: Router,
    method: &str,
    uri: &str,
    auth: &Auth,
    payload: Option<&Value>,
) -> (StatusCode, HeaderMap, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if payload.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    match auth {
        Auth::Cookie(cookie) => {
            builder = builder.header(header::COOKIE, cookie);
        }
        Auth::Bearer(token) => {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        Auth::None => {}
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
    let auth = match cookie {
        Some(cookie) => Auth::Cookie(cookie.to_owned()),
        None => Auth::None,
    };
    request_json_auth(app, "POST", uri, &auth, Some(payload)).await
}

async fn get_json(app: Router, uri: &str, cookie: Option<&str>) -> (StatusCode, HeaderMap, Value) {
    let auth = match cookie {
        Some(cookie) => Auth::Cookie(cookie.to_owned()),
        None => Auth::None,
    };
    request_json_auth(app, "GET", uri, &auth, None).await
}

async fn delete_json(
    app: Router,
    uri: &str,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
    let auth = match cookie {
        Some(cookie) => Auth::Cookie(cookie.to_owned()),
        None => Auth::None,
    };
    request_json_auth(app, "DELETE", uri, &auth, None).await
}

async fn patch_json(
    app: Router,
    uri: &str,
    payload: &Value,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
    let auth = match cookie {
        Some(cookie) => Auth::Cookie(cookie.to_owned()),
        None => Auth::None,
    };
    request_json_auth(app, "PATCH", uri, &auth, Some(payload)).await
}

async fn bearer_json(
    app: Router,
    method: &str,
    uri: &str,
    token: &str,
    payload: Option<&Value>,
) -> (StatusCode, Value) {
    let (status, _h, body) =
        request_json_auth(app, method, uri, &Auth::Bearer(token.to_owned()), payload).await;
    (status, body)
}

struct Setup {
    app: Router,
    cookie: String,
    user_id: String,
    root: PathBuf,
    db_url: String,
}

async fn setup() -> Setup {
    let root = temp_project_root();
    let db_url = temp_database_url();

    let mut config = Config::for_test(&db_url);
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
    let user_id = body["id"]
        .as_str()
        .unwrap_or_else(|| panic!("bootstrap user should have a string id, got: {body}"))
        .to_owned();

    Setup {
        app,
        cookie,
        user_id,
        root,
        db_url,
    }
}

async fn login_cookie(app: Router) -> String {
    let (status, headers, body) = post_json(
        app,
        "/api/auth/login",
        &json!({ "email": EMAIL, "password": PASSWORD }),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "login should succeed, got status {status} body: {body}"
    );
    session_cookie_pair(&headers)
}

async fn rebuild_app(s: &Setup) -> Router {
    let mut config = Config::for_test(&s.db_url);
    config.project_roots = vec![s.root.clone()];
    build_app(config)
        .await
        .expect("second build_app on the same DB should succeed")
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

async fn create_card_ok(app: Router, cookie: &str, project_id: &str, title: &str) -> Value {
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
        "create card {title} should succeed, got body: {body}"
    );
    body
}

fn ticket_key_of(card: &Value) -> String {
    card["ticket_key"]
        .as_str()
        .unwrap_or_else(|| panic!("card should have a string ticket_key, got: {card}"))
        .to_owned()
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

fn list_id_by_kind(board: &Value, kind: &str) -> String {
    board["lists"]
        .as_array()
        .expect("board.lists should be an array")
        .iter()
        .find(|list| list["kind"].as_str() == Some(kind))
        .unwrap_or_else(|| panic!("board should have a {kind} list, got: {board}"))["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{kind} list should have a string id, got: {board}"))
        .to_owned()
}

async fn move_card_to_kind(s: &Setup, project_id: &str, card_id: &str, kind: &str) {
    let board = get_board_ok(s.app.clone(), &s.cookie, project_id).await;
    let list_id = list_id_by_kind(&board, kind);
    let (status, _h, body) = patch_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "list_id": list_id }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "moving card to {kind} should succeed, got body: {body}"
    );
}

fn find_card_on_board(board: &Value, card_id: &str) -> Value {
    let lists = board["lists"]
        .as_array()
        .unwrap_or_else(|| panic!("board.lists should be an array, got: {board}"));
    for list in lists {
        if let Some(cards) = list["cards"].as_array() {
            for card in cards {
                if card["id"].as_str() == Some(card_id) {
                    return card.clone();
                }
            }
        }
    }
    panic!("card {card_id} should appear on the board, got: {board}")
}

// ---------------------------------------------------------------------------
// Link helpers / assertions
// ---------------------------------------------------------------------------

fn links_array(container: &Value, what: &str) -> Vec<Value> {
    container["links"]
        .as_array()
        .unwrap_or_else(|| panic!("{what} should have a links array, got: {container}"))
        .clone()
}

fn assert_created_status(status: StatusCode, body: &Value) {
    assert!(
        status == StatusCode::CREATED || status == StatusCode::OK,
        "create link should be 201 (or 200), got status {status} body: {body}"
    );
}

/// Assert every contract field of one link object, from `perspective`'s
/// point of view (the OTHER card is the one described by
/// `other_*` fields).
#[allow(clippy::too_many_arguments)]
fn assert_link_shape(
    link: &Value,
    project_id: &str,
    source_card_id: &str,
    target_card_id: &str,
    relation: &str,
    direction: &str,
    other_card_id: &str,
    other_ticket_key: &str,
    other_title: &str,
    other_list_kind: &str,
    other_list_name: &str,
) {
    assert!(
        link["id"].as_str().is_some_and(|id| !id.is_empty()),
        "link should have a non-empty string id, got: {link}"
    );
    assert_eq!(link["project_id"], json!(project_id), "link: {link}");
    assert_eq!(
        link["source_card_id"],
        json!(source_card_id),
        "link: {link}"
    );
    assert_eq!(
        link["target_card_id"],
        json!(target_card_id),
        "link: {link}"
    );
    assert_eq!(link["relation"], json!(relation), "link: {link}");
    assert!(
        link["created_by"].as_str().is_some_and(|v| !v.is_empty()),
        "link should have a non-empty string created_by, got: {link}"
    );
    assert!(
        link["created_at"].as_str().is_some_and(|v| !v.is_empty()),
        "link should have a non-empty string created_at, got: {link}"
    );
    assert_eq!(link["direction"], json!(direction), "link: {link}");
    assert_eq!(link["card_id"], json!(other_card_id), "link: {link}");
    assert_eq!(link["ticket_key"], json!(other_ticket_key), "link: {link}");
    assert_eq!(link["title"], json!(other_title), "link: {link}");
    assert_eq!(link["list_kind"], json!(other_list_kind), "link: {link}");
    assert_eq!(link["list_name"], json!(other_list_name), "link: {link}");
    assert_eq!(link["status"], json!(other_list_kind), "link: {link}");
    assert_eq!(link["missing"], json!(false), "link: {link}");
}

async fn create_link_ok(
    app: Router,
    auth: &Auth,
    source_card_id: &str,
    relation: &str,
    target: &str,
) -> (Value, Value) {
    let payload = json!({ "relation": relation, "target": target });
    let (status, _h, body) = request_json_auth(
        app,
        "POST",
        &format!("/api/cards/{source_card_id}/links"),
        auth,
        Some(&payload),
    )
    .await;
    assert_created_status(status, &body);
    let link = body["link"]
        .as_object()
        .unwrap_or_else(|| panic!("create link response should contain a link object, got: {body}"))
        .clone();
    let link = Value::Object(link);
    let links = links_array(&body, "create link response");
    assert!(
        links.iter().any(|entry| entry["id"] == link["id"]),
        "create link response links should contain the new link, got body: {body}"
    );
    (link, body)
}

async fn list_links_ok(app: Router, cookie: &str, card_id: &str) -> (Value, Vec<Value>) {
    let (status, _h, body) =
        get_json(app, &format!("/api/cards/{card_id}/links"), Some(cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "list links should succeed, got status {status} body: {body}"
    );
    assert_eq!(
        body["card_id"],
        json!(card_id),
        "list links response should carry the path card id, got: {body}"
    );
    let links = links_array(&body, "list links response");
    (body, links)
}

fn sha256_hex(text: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Insert a project-scoped Bearer API token directly into `api_tokens`
/// (pattern from tests/board_cli.rs `insert_api_token`): `card_id NULL`,
/// hashed at rest, expiring in an hour.
async fn insert_api_token(db_url: &str, token: &str, project_id: &str) {
    let pool = sqlx::SqlitePool::connect(db_url)
        .await
        .expect("test pool should connect to the board db");
    let now = chrono::Utc::now();
    sqlx::query(
        "INSERT INTO api_tokens \
         (id, token_hash, project_id, card_id, session_id, agent_slug, created_at, expires_at, revoked_at) \
         VALUES (?, ?, ?, NULL, NULL, NULL, ?, ?, NULL)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(sha256_hex(token))
    .bind(project_id)
    .bind(now.to_rfc3339())
    .bind((now + chrono::Duration::hours(1)).to_rfc3339())
    .execute(&pool)
    .await
    .expect("inserting an api token should succeed");
    pool.close().await;
}

/// Delete a card row directly, bypassing FK actions, so a link row can be
/// left pointing at a missing card (the `missing:true` contract case).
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
    assert_eq!(
        result.rows_affected(),
        1,
        "exactly the target card row should be deleted"
    );
    conn.close()
        .await
        .expect("test connection should close cleanly");
}

// ---------------------------------------------------------------------------
// 1. Create by id and by (case-insensitive) ticket key; both directions
// ---------------------------------------------------------------------------

#[tokio::test]
async fn create_link_by_id_and_ticket_key_shows_both_directions() {
    let s = setup().await;
    let project = create_project_ok(&s, "Alpha", "alpha").await;
    let project_id = id_of(&project, "project");

    let source = create_card_ok(s.app.clone(), &s.cookie, &project_id, "Source card").await;
    let source_id = id_of(&source, "source card");
    let source_key = ticket_key_of(&source);

    let target = create_card_ok(s.app.clone(), &s.cookie, &project_id, "Target card").await;
    let target_id = id_of(&target, "target card");
    let target_key = ticket_key_of(&target);
    // Put the target in Ready so list_kind/list_name assertions prove the
    // link payload reads the other card's live list, not a constant.
    move_card_to_kind(&s, &project_id, &target_id, "ready").await;

    // No links yet: GET returns an empty array, and the card itself is
    // untouched apart from the additive field.
    let (_body, links) = list_links_ok(s.app.clone(), &s.cookie, &source_id).await;
    assert_eq!(links, Vec::<Value>::new(), "new card should have no links");

    // Unauthenticated access is rejected.
    let (status, _h, _body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{source_id}/links"),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unauthenticated list links should be 401"
    );

    // Unknown path card -> 404.
    let unknown_id = Uuid::new_v4().to_string();
    let (status, _h, _body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{unknown_id}/links"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "unknown card links should be 404"
    );

    let cookie_auth = Auth::Cookie(s.cookie.clone());

    // Create by target card id.
    let (link, body) = create_link_ok(
        s.app.clone(),
        &cookie_auth,
        &source_id,
        "blocks",
        &target_id,
    )
    .await;
    assert_link_shape(
        &link,
        &project_id,
        &source_id,
        &target_id,
        "blocks",
        "outgoing",
        &target_id,
        &target_key,
        "Target card",
        "ready",
        "Ready",
    );
    assert_eq!(
        links_array(&body, "create response").len(),
        1,
        "body: {body}"
    );
    assert_eq!(
        link["created_by"],
        json!(s.user_id),
        "cookie-created link should record the bootstrap user's id, got: {link}"
    );

    // Create a second, differently-labelled link by lowercase ticket key.
    let (link2, body2) = create_link_ok(
        s.app.clone(),
        &cookie_auth,
        &source_id,
        "depends on",
        &target_key.to_lowercase(),
    )
    .await;
    assert_link_shape(
        &link2,
        &project_id,
        &source_id,
        &target_id,
        "depends on",
        "outgoing",
        &target_id,
        &target_key,
        "Target card",
        "ready",
        "Ready",
    );
    assert_eq!(
        links_array(&body2, "second create response").len(),
        2,
        "create response should carry the card's full links array, body: {body2}"
    );
    assert_ne!(link["id"], link2["id"], "links should have distinct ids");

    // From the source: both outgoing, describing the target.
    let (_body, outgoing) = list_links_ok(s.app.clone(), &s.cookie, &source_id).await;
    assert_eq!(outgoing.len(), 2, "source links: {outgoing:?}");
    for entry in &outgoing {
        assert_eq!(entry["direction"], json!("outgoing"), "entry: {entry}");
        assert_eq!(entry["card_id"], json!(target_id), "entry: {entry}");
        assert_eq!(entry["ticket_key"], json!(target_key), "entry: {entry}");
        assert_eq!(entry["title"], json!("Target card"), "entry: {entry}");
        assert_eq!(entry["list_kind"], json!("ready"), "entry: {entry}");
        assert_eq!(entry["status"], json!("ready"), "entry: {entry}");
        assert_eq!(entry["missing"], json!(false), "entry: {entry}");
    }
    assert!(
        outgoing.iter().any(|e| e["relation"] == json!("blocks")),
        "source links should include the blocks relation: {outgoing:?}"
    );
    assert!(
        outgoing
            .iter()
            .any(|e| e["relation"] == json!("depends on")),
        "source links should include the depends-on relation: {outgoing:?}"
    );
    let _ = source_key;

    // From the target: both incoming, describing the source.
    let (_body, incoming) = list_links_ok(s.app.clone(), &s.cookie, &target_id).await;
    assert_eq!(incoming.len(), 2, "target links: {incoming:?}");
    for entry in &incoming {
        assert_link_shape(
            entry,
            &project_id,
            &source_id,
            &target_id,
            entry["relation"]
                .as_str()
                .unwrap_or_else(|| panic!("link relation should be a string, got: {entry}")),
            "incoming",
            &source_id,
            &source_key,
            "Source card",
            "backlog",
            "Backlog",
        );
    }
}

// ---------------------------------------------------------------------------
// 2. Validation: relation / target / self / cross-project / duplicate
// ---------------------------------------------------------------------------

#[tokio::test]
async fn validation_rejects_bad_relation_target_self_cross_project_and_duplicate() {
    let s = setup().await;
    let alpha = create_project_ok(&s, "Alpha", "alpha").await;
    let alpha_id = id_of(&alpha, "alpha project");
    let beta = create_project_ok(&s, "Beta", "beta").await;
    let beta_id = id_of(&beta, "beta project");

    let a1 = create_card_ok(s.app.clone(), &s.cookie, &alpha_id, "Alpha one").await;
    let a1_id = id_of(&a1, "alpha one");
    let a1_key = ticket_key_of(&a1);
    let a2 = create_card_ok(s.app.clone(), &s.cookie, &alpha_id, "Alpha two").await;
    let a2_id = id_of(&a2, "alpha two");
    let a2_key = ticket_key_of(&a2);
    let b1 = create_card_ok(s.app.clone(), &s.cookie, &beta_id, "Beta one").await;
    let b1_id = id_of(&b1, "beta one");
    let b1_key = ticket_key_of(&b1);

    let post_link = |payload: Value| {
        let app = s.app.clone();
        let cookie = s.cookie.clone();
        let uri = format!("/api/cards/{a1_id}/links");
        async move { post_json(app, &uri, &payload, Some(&cookie)).await }
    };

    // Empty / whitespace-only relation -> 400.
    for bad_relation in ["", "   "] {
        let (status, _h, body) =
            post_link(json!({ "relation": bad_relation, "target": a2_id })).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "empty/whitespace relation {bad_relation:?} should be 400, got body: {body}"
        );
    }

    // Missing target field -> rejected (400 for a missing field, 404 if the
    // handler treats it as not found); never a success.
    let (status, _h, body) = post_link(json!({ "relation": "blocks" })).await;
    assert!(
        status == StatusCode::BAD_REQUEST || status == StatusCode::NOT_FOUND,
        "missing target should be rejected with 400/404, got status {status} body: {body}"
    );

    // Unknown target id -> 404; unknown ticket key -> 404.
    let unknown_id = Uuid::new_v4().to_string();
    let (status, _h, body) = post_link(json!({ "relation": "blocks", "target": unknown_id })).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "unknown target id should be 404, got body: {body}"
    );
    // A key-shaped string that matches no card in this project.
    let unknown_key = format!("{}-999", a1_key.rsplit('-').next().unwrap_or("ALPHA"));
    let (status, _h, body) =
        post_link(json!({ "relation": "blocks", "target": unknown_key })).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "unknown target ticket key should be 404, got body: {body}"
    );

    // Self-link -> 400, by id and by (its own, lowercase) ticket key.
    let (status, _h, body) = post_link(json!({ "relation": "blocks", "target": a1_id })).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "self-link by id should be 400, got body: {body}"
    );
    let (status, _h, body) =
        post_link(json!({ "relation": "blocks", "target": a1_key.to_lowercase() })).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "self-link by ticket key should be 400, got body: {body}"
    );

    // Cross-project target -> rejected with 400 (repo convention for a
    // foreign reference, cf. "list does not belong to project") or 404 (if
    // the lookup is project-scoped); never a success. The source card's
    // project is Alpha, the target lives in Beta.
    for (label, target) in [("by id", b1_id.clone()), ("by ticket key", b1_key.clone())] {
        let (status, _h, body) = post_link(json!({ "relation": "blocks", "target": target })).await;
        assert!(
            status == StatusCode::BAD_REQUEST || status == StatusCode::NOT_FOUND,
            "cross-project target {label} should be rejected with 400/404, got status {status} body: {body}"
        );
    }

    // Nothing above may have created a link.
    let (_body, links) = list_links_ok(s.app.clone(), &s.cookie, &a1_id).await;
    assert_eq!(
        links,
        Vec::<Value>::new(),
        "rejected creates must not persist links: {links:?}"
    );

    // One valid link, then exact duplicates -> 409 (by id and by ticket key).
    let cookie_auth = Auth::Cookie(s.cookie.clone());
    let (_link, _body) =
        create_link_ok(s.app.clone(), &cookie_auth, &a1_id, "blocks", &a2_id).await;

    let (status, _h, body) = post_link(json!({ "relation": "blocks", "target": a2_id })).await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "exact duplicate link should be 409, got body: {body}"
    );
    let (status, _h, body) = post_link(json!({ "relation": "blocks", "target": a2_key })).await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "exact duplicate via ticket key should be 409, got body: {body}"
    );

    // Same pair with a different relation is NOT an exact duplicate.
    let (_link2, _body2) =
        create_link_ok(s.app.clone(), &cookie_auth, &a1_id, "related to", &a2_id).await;

    let (_body, links) = list_links_ok(s.app.clone(), &s.cookie, &a1_id).await;
    assert_eq!(
        links.len(),
        2,
        "only the two valid links should exist: {links:?}"
    );

    // Unknown source card -> 404.
    let (status, _h, _body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{}/links", Uuid::new_v4()),
        &json!({ "relation": "blocks", "target": a2_id }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "unknown source card should be 404"
    );
}

// ---------------------------------------------------------------------------
// 3. DELETE: involved cards only, updated links, 404s
// ---------------------------------------------------------------------------

#[tokio::test]
async fn delete_link_only_for_involved_card_and_404_otherwise() {
    let s = setup().await;
    let alpha = create_project_ok(&s, "Alpha", "alpha").await;
    let alpha_id = id_of(&alpha, "alpha project");
    let beta = create_project_ok(&s, "Beta", "beta").await;
    let beta_id = id_of(&beta, "beta project");

    let a = create_card_ok(s.app.clone(), &s.cookie, &alpha_id, "Card A").await;
    let a_id = id_of(&a, "card a");
    let b = create_card_ok(s.app.clone(), &s.cookie, &alpha_id, "Card B").await;
    let b_id = id_of(&b, "card b");
    let c = create_card_ok(s.app.clone(), &s.cookie, &alpha_id, "Card C").await;
    let c_id = id_of(&c, "card c");

    let cookie_auth = Auth::Cookie(s.cookie.clone());
    let (link_ab, _body) =
        create_link_ok(s.app.clone(), &cookie_auth, &a_id, "blocks", &b_id).await;
    let link_ab_id = id_of(&link_ab, "link a->b");
    let (link_ac, _body) =
        create_link_ok(s.app.clone(), &cookie_auth, &a_id, "relates to", &c_id).await;
    let link_ac_id = id_of(&link_ac, "link a->c");

    // A link in another project, to prove cross-project deletes 404.
    let b1 = create_card_ok(s.app.clone(), &s.cookie, &beta_id, "Beta one").await;
    let b1_id = id_of(&b1, "beta one");
    let b2 = create_card_ok(s.app.clone(), &s.cookie, &beta_id, "Beta two").await;
    let b2_id = id_of(&b2, "beta two");
    let (link_beta, _body) =
        create_link_ok(s.app.clone(), &cookie_auth, &b1_id, "blocks", &b2_id).await;
    let link_beta_id = id_of(&link_beta, "beta link");

    // Unknown link id -> 404.
    let (status, _h, _body) = delete_json(
        s.app.clone(),
        &format!("/api/cards/{a_id}/links/{}", Uuid::new_v4()),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "deleting unknown link should be 404"
    );

    // A card that is not involved in the link -> 404, and the link survives.
    let (status, _h, _body) = delete_json(
        s.app.clone(),
        &format!("/api/cards/{c_id}/links/{link_ab_id}"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "deleting a link via an uninvolved card should be 404"
    );
    // A card in another project -> 404 as well.
    let (status, _h, _body) = delete_json(
        s.app.clone(),
        &format!("/api/cards/{a_id}/links/{link_beta_id}"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "deleting another project's link via this card should be 404"
    );
    let (_body, links) = list_links_ok(s.app.clone(), &s.cookie, &a_id).await;
    assert_eq!(
        links.len(),
        2,
        "failed deletes must not remove links: {links:?}"
    );

    // Delete via the TARGET card (involved, incoming side) -> 200
    // {deleted:true, links} from that card's perspective.
    let (status, _h, body) = delete_json(
        s.app.clone(),
        &format!("/api/cards/{b_id}/links/{link_ab_id}"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "deleting via the involved target card should succeed, got body: {body}"
    );
    assert_eq!(body["deleted"], json!(true), "delete body: {body}");
    assert_eq!(
        links_array(&body, "delete response"),
        Vec::<Value>::new(),
        "target card should have no links left after the delete, body: {body}"
    );

    // GET and card JSON no longer include it; the other link remains.
    let (_body, links) = list_links_ok(s.app.clone(), &s.cookie, &a_id).await;
    assert_eq!(links.len(), 1, "source links after delete: {links:?}");
    assert_eq!(links[0]["id"], json!(link_ac_id), "links: {links:?}");
    let card_a = fetch_card_ok(s.app.clone(), &s.cookie, &a_id).await;
    let card_links = links_array(&card_a, "card A JSON");
    assert_eq!(card_links.len(), 1, "card JSON links: {card_a}");
    assert_eq!(
        card_links[0]["id"],
        json!(link_ac_id),
        "card links: {card_a}"
    );

    // Delete the remaining link via the SOURCE card.
    let (status, _h, body) = delete_json(
        s.app.clone(),
        &format!("/api/cards/{a_id}/links/{link_ac_id}"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "delete body: {body}");
    assert_eq!(body["deleted"], json!(true), "delete body: {body}");
    assert_eq!(
        links_array(&body, "delete response"),
        Vec::<Value>::new(),
        "delete body: {body}"
    );

    let (_body, links) = list_links_ok(s.app.clone(), &s.cookie, &c_id).await;
    assert_eq!(
        links,
        Vec::<Value>::new(),
        "card C links should be empty now"
    );

    // Deleting again -> 404.
    let (status, _h, _body) = delete_json(
        s.app.clone(),
        &format!("/api/cards/{a_id}/links/{link_ac_id}"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "re-deleting a link should be 404"
    );
}

// ---------------------------------------------------------------------------
// 4. Additive card/board JSON
// ---------------------------------------------------------------------------

#[tokio::test]
async fn card_and_board_json_include_links_additively() {
    let s = setup().await;
    let project = create_project_ok(&s, "Alpha", "alpha").await;
    let project_id = id_of(&project, "project");

    let a = create_card_ok(s.app.clone(), &s.cookie, &project_id, "Linked A").await;
    let a_id = id_of(&a, "card a");
    let b = create_card_ok(s.app.clone(), &s.cookie, &project_id, "Linked B").await;
    let b_id = id_of(&b, "card b");

    // Even with no links, card JSON and board cards carry an empty array,
    // with existing fields intact.
    let fetched = fetch_card_ok(s.app.clone(), &s.cookie, &a_id).await;
    assert_eq!(
        links_array(&fetched, "card JSON before linking"),
        Vec::<Value>::new(),
        "card JSON should carry links: [] before any link, got: {fetched}"
    );
    assert_eq!(fetched["id"], json!(a_id), "card: {fetched}");
    assert_eq!(fetched["project_id"], json!(project_id), "card: {fetched}");
    assert_eq!(fetched["title"], json!("Linked A"), "card: {fetched}");

    let board = get_board_ok(s.app.clone(), &s.cookie, &project_id).await;
    let board_a = find_card_on_board(&board, &a_id);
    assert_eq!(
        links_array(&board_a, "project-board card before linking"),
        Vec::<Value>::new(),
        "board card should carry links: [] before any link, got: {board_a}"
    );

    let cookie_auth = Auth::Cookie(s.cookie.clone());
    let (link, _body) = create_link_ok(s.app.clone(), &cookie_auth, &a_id, "blocks", &b_id).await;
    let link_id = id_of(&link, "link");

    // GET /api/cards/{id}: outgoing for A, incoming for B, fields intact.
    let fetched_a = fetch_card_ok(s.app.clone(), &s.cookie, &a_id).await;
    let a_links = links_array(&fetched_a, "card A JSON");
    assert_eq!(a_links.len(), 1, "card A links: {a_links:?}");
    assert_eq!(
        a_links[0]["id"],
        json!(link_id),
        "card A links: {a_links:?}"
    );
    assert_eq!(
        a_links[0]["direction"],
        json!("outgoing"),
        "link: {}",
        a_links[0]
    );
    assert_eq!(fetched_a["title"], json!("Linked A"), "card: {fetched_a}");
    assert_eq!(
        fetched_a["ticket_key"], a["ticket_key"],
        "existing ticket_key field must be intact, got: {fetched_a}"
    );

    let fetched_b = fetch_card_ok(s.app.clone(), &s.cookie, &b_id).await;
    let b_links = links_array(&fetched_b, "card B JSON");
    assert_eq!(b_links.len(), 1, "card B links: {b_links:?}");
    assert_eq!(
        b_links[0]["id"],
        json!(link_id),
        "card B links: {b_links:?}"
    );
    assert_eq!(
        b_links[0]["direction"],
        json!("incoming"),
        "link: {}",
        b_links[0]
    );

    // Project board: same per-card links.
    let board = get_board_ok(s.app.clone(), &s.cookie, &project_id).await;
    let board_a = find_card_on_board(&board, &a_id);
    let board_a_links = links_array(&board_a, "project-board card A");
    assert_eq!(board_a_links.len(), 1, "board A links: {board_a_links:?}");
    assert_eq!(
        board_a_links[0]["direction"],
        json!("outgoing"),
        "board A: {board_a}"
    );
    assert_eq!(board_a["title"], json!("Linked A"), "board A: {board_a}");
    let board_b = find_card_on_board(&board, &b_id);
    let board_b_links = links_array(&board_b, "project-board card B");
    assert_eq!(board_b_links.len(), 1, "board B links: {board_b_links:?}");
    assert_eq!(
        board_b_links[0]["direction"],
        json!("incoming"),
        "board B: {board_b}"
    );

    // Aggregated board (/api/board) cards carry the same additive field.
    let (status, _h, all_board) = get_json(s.app.clone(), "/api/board", Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET /api/board should succeed, got: {all_board}"
    );
    let all_a = find_card_on_board(&all_board, &a_id);
    let all_a_links = links_array(&all_a, "/api/board card A");
    assert_eq!(all_a_links.len(), 1, "/api/board A links: {all_a_links:?}");
    assert_eq!(
        all_a_links[0]["id"],
        json!(link_id),
        "/api/board A links: {all_a_links:?}"
    );
}

// ---------------------------------------------------------------------------
// 5. Bearer tokens: project token manages links; foreign token rejected
// ---------------------------------------------------------------------------

#[tokio::test]
async fn bearer_token_manages_links_and_cross_project_token_is_rejected() {
    let s = setup().await;
    let alpha = create_project_ok(&s, "Alpha", "alpha").await;
    let alpha_id = id_of(&alpha, "alpha project");
    let beta = create_project_ok(&s, "Beta", "beta").await;
    let beta_id = id_of(&beta, "beta project");

    let a1 = create_card_ok(s.app.clone(), &s.cookie, &alpha_id, "Alpha one").await;
    let a1_id = id_of(&a1, "alpha one");
    let a2 = create_card_ok(s.app.clone(), &s.cookie, &alpha_id, "Alpha two").await;
    let a2_id = id_of(&a2, "alpha two");
    let b1 = create_card_ok(s.app.clone(), &s.cookie, &beta_id, "Beta one").await;
    let b1_id = id_of(&b1, "beta one");

    let alpha_token = format!("test-alpha-token-{}", Uuid::new_v4());
    let beta_token = format!("test-beta-token-{}", Uuid::new_v4());
    insert_api_token(&s.db_url, &alpha_token, &alpha_id).await;
    insert_api_token(&s.db_url, &beta_token, &beta_id).await;

    // Project-scoped Bearer token: GET (empty), POST, GET, DELETE all work.
    let (status, body) = bearer_json(
        s.app.clone(),
        "GET",
        &format!("/api/cards/{a1_id}/links"),
        &alpha_token,
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "bearer GET links should succeed, got body: {body}"
    );
    assert_eq!(
        links_array(&body, "bearer list response"),
        Vec::<Value>::new(),
        "body: {body}"
    );

    let payload = json!({ "relation": "blocks", "target": a2_id });
    let (status, body) = bearer_json(
        s.app.clone(),
        "POST",
        &format!("/api/cards/{a1_id}/links"),
        &alpha_token,
        Some(&payload),
    )
    .await;
    assert_created_status(status, &body);
    let link_id = id_of(&body["link"], "bearer-created link");
    assert_eq!(body["link"]["direction"], json!("outgoing"), "body: {body}");

    let (status, body) = bearer_json(
        s.app.clone(),
        "GET",
        &format!("/api/cards/{a1_id}/links"),
        &alpha_token,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "bearer GET after create: {body}");
    assert_eq!(
        links_array(&body, "bearer list after create").len(),
        1,
        "body: {body}"
    );

    // The token can also read the card itself, links included (additive).
    let (status, body) = bearer_json(
        s.app.clone(),
        "GET",
        &format!("/api/cards/{a1_id}"),
        &alpha_token,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "bearer GET card: {body}");
    assert_eq!(
        links_array(&body, "bearer card JSON").len(),
        1,
        "body: {body}"
    );

    let (status, body) = bearer_json(
        s.app.clone(),
        "DELETE",
        &format!("/api/cards/{a2_id}/links/{link_id}"),
        &alpha_token,
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "bearer DELETE of an involved link should succeed, got body: {body}"
    );
    assert_eq!(body["deleted"], json!(true), "body: {body}");

    // Recreate (by cookie) so the cross-project attempts below have a live
    // link to protect.
    let cookie_auth = Auth::Cookie(s.cookie.clone());
    let (link, _body) = create_link_ok(s.app.clone(), &cookie_auth, &a1_id, "blocks", &a2_id).await;
    let link_id = id_of(&link, "recreated link");

    // A token minted for Beta must not read or mutate Alpha's links:
    // 403 (the require_project_scope convention) or 404, never success.
    let (status, body) = bearer_json(
        s.app.clone(),
        "GET",
        &format!("/api/cards/{a1_id}/links"),
        &beta_token,
        None,
    )
    .await;
    assert!(
        status == StatusCode::FORBIDDEN || status == StatusCode::NOT_FOUND,
        "foreign bearer GET links should be 403/404, got status {status} body: {body}"
    );

    let payload = json!({ "relation": "relates to", "target": a2_id });
    let (status, body) = bearer_json(
        s.app.clone(),
        "POST",
        &format!("/api/cards/{a1_id}/links"),
        &beta_token,
        Some(&payload),
    )
    .await;
    assert!(
        status == StatusCode::FORBIDDEN || status == StatusCode::NOT_FOUND,
        "foreign bearer POST link should be 403/404, got status {status} body: {body}"
    );

    let (status, body) = bearer_json(
        s.app.clone(),
        "DELETE",
        &format!("/api/cards/{a1_id}/links/{link_id}"),
        &beta_token,
        None,
    )
    .await;
    assert!(
        status == StatusCode::FORBIDDEN || status == StatusCode::NOT_FOUND,
        "foreign bearer DELETE link should be 403/404, got status {status} body: {body}"
    );

    // And the Alpha token must not touch Beta cards either.
    let (status, body) = bearer_json(
        s.app.clone(),
        "GET",
        &format!("/api/cards/{b1_id}/links"),
        &alpha_token,
        None,
    )
    .await;
    assert!(
        status == StatusCode::FORBIDDEN || status == StatusCode::NOT_FOUND,
        "alpha bearer GET of a beta card's links should be 403/404, got status {status} body: {body}"
    );

    // The link survived every foreign attempt.
    let (_body, links) = list_links_ok(s.app.clone(), &s.cookie, &a1_id).await;
    assert_eq!(
        links.len(),
        1,
        "link should survive foreign attempts: {links:?}"
    );
    assert_eq!(links[0]["id"], json!(link_id), "links: {links:?}");
}

// ---------------------------------------------------------------------------
// 6. Persistence across an app restart + migration file
// ---------------------------------------------------------------------------

#[tokio::test]
async fn links_persist_across_app_restart() {
    let s = setup().await;
    let project = create_project_ok(&s, "Alpha", "alpha").await;
    let project_id = id_of(&project, "project");

    let a = create_card_ok(s.app.clone(), &s.cookie, &project_id, "Persist A").await;
    let a_id = id_of(&a, "card a");
    let b = create_card_ok(s.app.clone(), &s.cookie, &project_id, "Persist B").await;
    let b_id = id_of(&b, "card b");

    let cookie_auth = Auth::Cookie(s.cookie.clone());
    let (link, _body) = create_link_ok(s.app.clone(), &cookie_auth, &a_id, "blocks", &b_id).await;
    let link_id = id_of(&link, "link");

    // Fresh app over the same SQLite file (board restart), fresh login.
    let app2 = rebuild_app(&s).await;
    let cookie2 = login_cookie(app2.clone()).await;

    let (_body, links) = list_links_ok(app2.clone(), &cookie2, &a_id).await;
    assert_eq!(
        links.len(),
        1,
        "link should persist across restart: {links:?}"
    );
    assert_eq!(links[0]["id"], json!(link_id), "links: {links:?}");
    assert_eq!(links[0]["relation"], json!("blocks"), "links: {links:?}");
    assert_eq!(links[0]["direction"], json!("outgoing"), "links: {links:?}");

    let fetched = fetch_card_ok(app2.clone(), &cookie2, &a_id).await;
    assert_eq!(
        links_array(&fetched, "restarted card JSON").len(),
        1,
        "card JSON after restart: {fetched}"
    );

    let (_body, incoming) = list_links_ok(app2, &cookie2, &b_id).await;
    assert_eq!(incoming.len(), 1, "incoming after restart: {incoming:?}");
    assert_eq!(
        incoming[0]["direction"],
        json!("incoming"),
        "incoming: {incoming:?}"
    );
}

#[test]
fn migration_0033_card_links_exists() {
    let manifest_dir =
        std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR should be set by cargo");
    let path = Path::new(&manifest_dir)
        .join("migrations")
        .join("0033_card_links.sql");
    let content = std::fs::read_to_string(&path).unwrap_or_else(|err| {
        panic!(
            "migrations/0033_card_links.sql should exist (new numbered migration, \
             existing migrations untouched): {err}"
        )
    });
    assert!(
        !content.trim().is_empty(),
        "migrations/0033_card_links.sql should not be empty"
    );
    assert!(
        content.to_lowercase().contains("link"),
        "migration should create the card-links storage, got: {content}"
    );
}

// ---------------------------------------------------------------------------
// 7. Missing linked card renders missing:true instead of breaking
// ---------------------------------------------------------------------------

#[tokio::test]
async fn missing_linked_card_renders_missing_true() {
    let s = setup().await;
    let project = create_project_ok(&s, "Alpha", "alpha").await;
    let project_id = id_of(&project, "project");

    let a = create_card_ok(s.app.clone(), &s.cookie, &project_id, "Survivor card").await;
    let a_id = id_of(&a, "card a");
    let b = create_card_ok(s.app.clone(), &s.cookie, &project_id, "Doomed card").await;
    let b_id = id_of(&b, "card b");

    let cookie_auth = Auth::Cookie(s.cookie.clone());
    let (link, _body) = create_link_ok(s.app.clone(), &cookie_auth, &a_id, "blocks", &b_id).await;
    let link_id = id_of(&link, "link");

    // Remove the target card row directly (FK actions bypassed) so the
    // link row is left pointing at a missing card.
    delete_card_row_bypassing_fks(&s.db_url, &b_id).await;

    // GET links still succeeds and reports the orphan entry.
    let (_body, links) = list_links_ok(s.app.clone(), &s.cookie, &a_id).await;
    assert_eq!(
        links.len(),
        1,
        "orphaned link should still be listed: {links:?}"
    );
    let entry = &links[0];
    assert_eq!(entry["id"], json!(link_id), "entry: {entry}");
    assert_eq!(entry["relation"], json!("blocks"), "entry: {entry}");
    assert_eq!(entry["direction"], json!("outgoing"), "entry: {entry}");
    assert_eq!(entry["missing"], json!(true), "entry: {entry}");
    for field in ["ticket_key", "title", "list_kind", "list_name", "status"] {
        let value = entry.get(field);
        assert!(
            value.is_none() || value == Some(&Value::Null),
            "missing-card field {field} should be null/absent, got entry: {entry}"
        );
    }

    // Card JSON likewise does not break.
    let fetched = fetch_card_ok(s.app.clone(), &s.cookie, &a_id).await;
    let card_links = links_array(&fetched, "card JSON with orphaned link");
    assert_eq!(card_links.len(), 1, "card links: {card_links:?}");
    assert_eq!(
        card_links[0]["missing"],
        json!(true),
        "card links: {card_links:?}"
    );
}
