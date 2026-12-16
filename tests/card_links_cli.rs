//! Integration tests for the `board` CLI card-link commands.
//!
//! Contract under test (`tools/board`, Python stdlib only, on top of the
//! card-links backend in `tests/card_links.rs`):
//! - `board links <card-id>` GETs `/api/cards/<card-id>/links` and prints
//!   the JSON response (link list with directions and linked-card status).
//! - `board link <card-id> <target> --relation <relation>` POSTs
//!   `{relation, target}` to `/api/cards/<card-id>/links`, accepting the
//!   target as a card id or a ticket key, and prints the JSON response.
//! - `board unlink <card-id> <link-id>` DELETEs
//!   `/api/cards/<card-id>/links/<link-id>` and prints the JSON response.
//! - Parser help (`board --help`, subcommand help) and the module usage
//!   docstring list all three commands; `board link` requires a non-empty
//!   `--relation`.
//! - Works with `BOARD_TOKEN`/`BOARD_URL` (and `--token`/`--url`) like the
//!   other CLI commands, never prints the token, and exits nonzero with a
//!   stderr message on HTTP errors (unknown card / unknown link).
//!
//! Harness mirrors `tests/board_cli.rs`: an in-process Axum app from
//! `Config::for_test(<temp sqlite>)` + `build_app`, served on a loopback
//! port so the real `python3 tools/board` subprocess can drive it with a
//! project-scoped Bearer token inserted into `api_tokens`. Fresh temp
//! DB/dir per test; no external network; no OpenCode dispatch is involved
//! in card/link CRUD.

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
// Temp dirs / DB
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-card-links-cli-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-card-links-cli-root-{}",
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
// App helpers (oneshot, for setup only — the CLI talks over real HTTP)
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

async fn patch_json(
    app: Router,
    uri: &str,
    payload: &Value,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "PATCH", uri, cookie, Some(payload)).await
}

struct Setup {
    app: Router,
    cookie: String,
    db_url: String,
    board_url: String,
}

async fn setup_spawned() -> Setup {
    let root = temp_project_root();
    let dir = project_dir(&root, "alpha");
    let db_url = temp_database_url();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("board listener should bind");
    let board_url = format!(
        "http://127.0.0.1:{}",
        listener.local_addr().expect("listener addr").port()
    );

    let mut config = Config::for_test(&db_url);
    config.project_roots = vec![root.clone()];
    let app = build_app(config).await.expect("build_app should succeed");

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

    Setup {
        app,
        cookie,
        db_url,
        board_url,
    }
}

fn sha256_hex(text: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Insert a project-scoped Bearer API token directly into `api_tokens`
/// (pattern from `tests/board_cli.rs`): card_id NULL, hashed at rest.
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

fn id_of(value: &Value, what: &str) -> String {
    value["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{what} should have a string id, got: {value}"))
        .to_owned()
}

async fn create_card_ok(s: &Setup, project_id: &str, title: &str) -> Value {
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/cards",
        &json!({ "project_id": project_id, "title": title }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create card {title}: {body}");
    body
}

async fn move_card_to_kind(s: &Setup, project_id: &str, card_id: &str, kind: &str) {
    let (status, _h, board) = get_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/board"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "get board: {board}");
    let list_id = board["lists"]
        .as_array()
        .unwrap_or_else(|| panic!("board.lists should be an array, got: {board}"))
        .iter()
        .find(|list| list["kind"].as_str() == Some(kind))
        .unwrap_or_else(|| panic!("board should have a {kind} list, got: {board}"))["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{kind} list should have a string id, got: {board}"))
        .to_owned();
    let (status, _h, body) = patch_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "list_id": list_id }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "move card to {kind}: {body}");
}

// ---------------------------------------------------------------------------
// CLI runner
// ---------------------------------------------------------------------------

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

async fn run_cli_with_flags(args: &[&str], token: &str, board_url: &str) -> (i32, String, String) {
    let output = tokio::process::Command::new("python3")
        .arg(board_script())
        .arg("--token")
        .arg(token)
        .arg("--url")
        .arg(board_url)
        .args(args)
        .env_remove("BOARD_TOKEN")
        .env_remove("BOARD_URL")
        .env_remove("BOARD_PROJECT_ID")
        .output()
        .await
        .expect("board CLI (--token/--url flags) should run");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn cli_json_stdout(stdout: &str) -> Value {
    serde_json::from_str(stdout)
        .unwrap_or_else(|err| panic!("CLI stdout should be JSON ({err}), got: {stdout}"))
}

fn links_of(body: &Value, what: &str) -> Vec<Value> {
    body["links"]
        .as_array()
        .unwrap_or_else(|| panic!("{what} should carry a links array, got: {body}"))
        .clone()
}

/// One comprehensive end-to-end pass over the new CLI surface: link by
/// ticket key, both directions, flags, arbitrary relations, unlink,
/// parser help/docstring, missing/empty relation, and HTTP errors.
#[tokio::test]
async fn cli_links_link_unlink_end_to_end_and_parser_surface() {
    let s = setup_spawned().await;
    let board_url = s.board_url.clone();
    assert!(!board_url.is_empty(), "spawned board url should be set");

    // Project id: re-fetch via the cookie (setup already created Alpha).
    let (status, _h, projects) = get_json(s.app.clone(), "/api/projects", Some(&s.cookie)).await;
    assert_eq!(status, StatusCode::OK, "list projects: {projects}");
    let project_id = projects
        .as_array()
        .unwrap_or_else(|| panic!("projects should be an array, got: {projects}"))
        .iter()
        .find(|p| p["name"] == json!("Alpha"))
        .unwrap_or_else(|| panic!("Alpha project should exist, got: {projects}"))["id"]
        .as_str()
        .expect("project id")
        .to_owned();

    let token = format!("card-links-cli-token-{}", Uuid::new_v4());
    insert_api_token(&s.db_url, &token, &project_id).await;

    let card_a = create_card_ok(&s, &project_id, "CLI link source").await;
    let card_a_id = id_of(&card_a, "card A");
    let card_a_key = card_a["ticket_key"]
        .as_str()
        .unwrap_or_else(|| panic!("card A should have a ticket_key, got: {card_a}"))
        .to_owned();

    let card_b = create_card_ok(&s, &project_id, "CLI link target").await;
    let card_b_id = id_of(&card_b, "card B");
    let card_b_key = card_b["ticket_key"]
        .as_str()
        .unwrap_or_else(|| panic!("card B should have a ticket_key, got: {card_b}"))
        .to_owned();
    // B in Ready so its status/list_kind differ from A's backlog.
    move_card_to_kind(&s, &project_id, &card_b_id, "ready").await;

    let card_c = create_card_ok(&s, &project_id, "CLI link third").await;
    let card_c_id = id_of(&card_c, "card C");

    // -- `board link A <B ticket_key> --relation blocks` --------------------
    let (code, stdout, stderr) = run_cli(
        &["link", &card_a_id, &card_b_key, "--relation", "blocks"],
        &token,
        &board_url,
    )
    .await;
    assert_eq!(
        code, 0,
        "board link by ticket key should succeed, stderr: {stderr}"
    );
    assert!(
        !stdout.contains(&token) && !stderr.contains(&token),
        "CLI must not print the token"
    );
    let created = cli_json_stdout(&stdout);
    let link = &created["link"];
    assert!(
        link["id"].as_str().is_some_and(|id| !id.is_empty()),
        "created link should have an id, got: {created}"
    );
    let blocks_link_id = link["id"].as_str().expect("link id").to_owned();
    assert_eq!(link["relation"], json!("blocks"), "link: {created}");
    assert_eq!(link["direction"], json!("outgoing"), "link: {created}");
    assert_eq!(link["card_id"], json!(card_b_id), "link: {created}");
    assert_eq!(link["ticket_key"], json!(card_b_key), "link: {created}");
    assert_eq!(link["title"], json!("CLI link target"), "link: {created}");
    assert_eq!(link["list_kind"], json!("ready"), "link: {created}");
    assert_eq!(link["status"], json!("ready"), "link: {created}");
    assert_eq!(link["missing"], json!(false), "link: {created}");
    assert_eq!(link["source_card_id"], json!(card_a_id), "link: {created}");
    assert_eq!(link["target_card_id"], json!(card_b_id), "link: {created}");
    assert_eq!(
        links_of(&created, "link response").len(),
        1,
        "body: {created}"
    );

    // -- `board links A`: outgoing, describing B ---------------------------
    let (code, stdout, stderr) = run_cli(&["links", &card_a_id], &token, &board_url).await;
    assert_eq!(code, 0, "board links A should succeed, stderr: {stderr}");
    assert!(
        !stdout.contains(&token) && !stderr.contains(&token),
        "CLI must not print the token"
    );
    let listing = cli_json_stdout(&stdout);
    assert_eq!(listing["card_id"], json!(card_a_id), "listing: {listing}");
    let a_links = links_of(&listing, "board links A");
    assert_eq!(
        a_links.len(),
        1,
        "A should have exactly the blocks link: {listing}"
    );
    assert_eq!(
        a_links[0]["id"],
        json!(blocks_link_id),
        "link: {}",
        a_links[0]
    );
    assert_eq!(
        a_links[0]["relation"],
        json!("blocks"),
        "link: {}",
        a_links[0]
    );
    assert_eq!(
        a_links[0]["direction"],
        json!("outgoing"),
        "link: {}",
        a_links[0]
    );
    assert_eq!(
        a_links[0]["card_id"],
        json!(card_b_id),
        "link: {}",
        a_links[0]
    );
    assert_eq!(a_links[0]["status"], json!("ready"), "link: {}", a_links[0]);
    assert_eq!(
        a_links[0]["list_kind"],
        json!("ready"),
        "link: {}",
        a_links[0]
    );

    // -- `board links B`: incoming, describing A (also via --token/--url) --
    let (code, stdout, stderr) =
        run_cli_with_flags(&["links", &card_b_id], &token, &board_url).await;
    assert_eq!(
        code, 0,
        "board links B via --token/--url flags should succeed, stderr: {stderr}"
    );
    assert!(
        !stdout.contains(&token) && !stderr.contains(&token),
        "CLI must not print the token"
    );
    let listing_b = cli_json_stdout(&stdout);
    assert_eq!(
        listing_b["card_id"],
        json!(card_b_id),
        "listing: {listing_b}"
    );
    let b_links = links_of(&listing_b, "board links B");
    assert_eq!(
        b_links.len(),
        1,
        "B should have exactly the incoming link: {listing_b}"
    );
    assert_eq!(
        b_links[0]["id"],
        json!(blocks_link_id),
        "link: {}",
        b_links[0]
    );
    assert_eq!(
        b_links[0]["relation"],
        json!("blocks"),
        "link: {}",
        b_links[0]
    );
    assert_eq!(
        b_links[0]["direction"],
        json!("incoming"),
        "link: {}",
        b_links[0]
    );
    assert_eq!(
        b_links[0]["card_id"],
        json!(card_a_id),
        "link: {}",
        b_links[0]
    );
    assert_eq!(
        b_links[0]["ticket_key"],
        json!(card_a_key),
        "link: {}",
        b_links[0]
    );
    assert_eq!(
        b_links[0]["title"],
        json!("CLI link source"),
        "link: {}",
        b_links[0]
    );
    assert_eq!(
        b_links[0]["status"],
        json!("backlog"),
        "link: {}",
        b_links[0]
    );
    assert_eq!(
        b_links[0]["list_kind"],
        json!("backlog"),
        "link: {}",
        b_links[0]
    );

    // -- `board unlink A <link_id>` removes it ------------------------------
    let (code, stdout, stderr) =
        run_cli(&["unlink", &card_a_id, &blocks_link_id], &token, &board_url).await;
    assert_eq!(code, 0, "board unlink should succeed, stderr: {stderr}");
    assert!(
        !stdout.contains(&token) && !stderr.contains(&token),
        "CLI must not print the token"
    );
    let deleted = cli_json_stdout(&stdout);
    assert_eq!(
        deleted["deleted"],
        json!(true),
        "unlink response: {deleted}"
    );
    assert_eq!(
        links_of(&deleted, "unlink response"),
        Vec::<Value>::new(),
        "unlink response links should be empty: {deleted}"
    );

    let (code, stdout, stderr) = run_cli(&["links", &card_a_id], &token, &board_url).await;
    assert_eq!(
        code, 0,
        "board links A after unlink should succeed, stderr: {stderr}"
    );
    let after = cli_json_stdout(&stdout);
    assert_eq!(
        links_of(&after, "links after unlink"),
        Vec::<Value>::new(),
        "body: {after}"
    );

    let (code, stdout, stderr) = run_cli(&["links", &card_b_id], &token, &board_url).await;
    assert_eq!(
        code, 0,
        "board links B after unlink should succeed, stderr: {stderr}"
    );
    let after_b = cli_json_stdout(&stdout);
    assert_eq!(
        links_of(&after_b, "B links after unlink"),
        Vec::<Value>::new(),
        "body: {after_b}"
    );

    // -- Arbitrary relation labels, target by card id ----------------------
    let mut extra_link_ids: Vec<String> = Vec::new();
    for relation in ["superseded-by", "depends on"] {
        let (code, stdout, stderr) = run_cli(
            &["link", &card_a_id, &card_c_id, "--relation", relation],
            &token,
            &board_url,
        )
        .await;
        assert_eq!(
            code, 0,
            "board link with relation {relation:?} should succeed, stderr: {stderr}"
        );
        let created = cli_json_stdout(&stdout);
        assert_eq!(
            created["link"]["relation"],
            json!(relation),
            "body: {created}"
        );
        assert_eq!(
            created["link"]["target_card_id"],
            json!(card_c_id),
            "body: {created}"
        );
        extra_link_ids.push(
            created["link"]["id"]
                .as_str()
                .unwrap_or_else(|| panic!("created link should have an id, got: {created}"))
                .to_owned(),
        );
    }

    let (code, stdout, stderr) = run_cli(&["links", &card_a_id], &token, &board_url).await;
    assert_eq!(code, 0, "board links A with arbitrary relations: {stderr}");
    let listing = cli_json_stdout(&stdout);
    let a_links = links_of(&listing, "links with arbitrary relations");
    assert_eq!(
        a_links.len(),
        2,
        "A should have both arbitrary-relation links: {listing}"
    );
    for relation in ["superseded-by", "depends on"] {
        assert!(
            a_links
                .iter()
                .any(|entry| entry["relation"] == json!(relation)),
            "links should include relation {relation:?}: {a_links:?}"
        );
    }

    for link_id in &extra_link_ids {
        let (code, _stdout, stderr) =
            run_cli(&["unlink", &card_a_id, link_id], &token, &board_url).await;
        assert_eq!(
            code, 0,
            "cleanup unlink {link_id} should succeed, stderr: {stderr}"
        );
    }
    let (code, stdout, stderr) = run_cli(&["links", &card_a_id], &token, &board_url).await;
    assert_eq!(code, 0, "board links A after cleanup unlink: {stderr}");
    assert_eq!(
        links_of(&cli_json_stdout(&stdout), "links after cleanup"),
        Vec::<Value>::new(),
        "stdout: {stdout}"
    );

    // -- `board link` requires a non-empty --relation ------------------------
    let (code, _stdout, stderr) =
        run_cli(&["link", &card_a_id, &card_b_id], &token, &board_url).await;
    assert_ne!(code, 0, "board link without --relation should fail");
    assert!(
        stderr.to_lowercase().contains("relation"),
        "missing-relation stderr should mention --relation: {stderr}"
    );

    let (code, _stdout, stderr) = run_cli(
        &["link", &card_a_id, &card_b_id, "--relation", ""],
        &token,
        &board_url,
    )
    .await;
    assert_ne!(code, 0, "board link with an empty --relation should fail");
    assert!(
        stderr.to_lowercase().contains("relation"),
        "empty-relation stderr should mention relation: {stderr}"
    );

    // Neither rejected attempt may have persisted a link.
    let (code, stdout, stderr) = run_cli(&["links", &card_a_id], &token, &board_url).await;
    assert_eq!(code, 0, "board links A after rejected links: {stderr}");
    assert_eq!(
        links_of(
            &cli_json_stdout(&stdout),
            "links after rejected link attempts"
        ),
        Vec::<Value>::new(),
        "stdout: {stdout}"
    );

    // -- HTTP errors: unknown card / unknown unlink -> nonzero + stderr -----
    let unknown_card = Uuid::new_v4().to_string();
    let (code, _stdout, stderr) = run_cli(&["links", &unknown_card], &token, &board_url).await;
    assert_ne!(code, 0, "board links for an unknown card should fail");
    assert!(
        stderr.contains("404"),
        "unknown-card stderr should mention 404: {stderr}"
    );
    assert!(!stderr.contains(&token), "CLI must not print the token");

    let unknown_link = Uuid::new_v4().to_string();
    let (code, _stdout, stderr) =
        run_cli(&["unlink", &card_a_id, &unknown_link], &token, &board_url).await;
    assert_ne!(code, 0, "board unlink of an unknown link should fail");
    assert!(
        stderr.contains("404"),
        "unknown-link stderr should mention 404: {stderr}"
    );

    // -- Parser help + usage docstring list the three commands --------------
    let (code, stdout, stderr) = run_cli(&["--help"], "", "").await;
    assert_eq!(code, 0, "board --help should succeed, stderr: {stderr}");
    for needle in ["links", "link", "unlink"] {
        assert!(
            stdout.contains(needle),
            "board --help should list {needle:?}, got:\n{stdout}"
        );
    }

    for subcommand in ["links", "link", "unlink"] {
        let (code, stdout, stderr) = run_cli(&[subcommand, "--help"], "", "").await;
        assert_eq!(
            code, 0,
            "board {subcommand} --help should succeed, stderr: {stderr}"
        );
        assert!(
            stdout.contains(subcommand),
            "board {subcommand} --help should be about {subcommand:?}, got:\n{stdout}"
        );
    }
    let (code, stdout, stderr) = run_cli(&["link", "--help"], "", "").await;
    assert_eq!(
        code, 0,
        "board link --help should succeed, stderr: {stderr}"
    );
    assert!(
        stdout.contains("--relation"),
        "board link --help should document --relation, got:\n{stdout}"
    );

    let script = std::fs::read_to_string(board_script()).expect("tools/board should be readable");
    for needle in [
        "board links <card-id>",
        "board link <card-id>",
        "board unlink <card-id>",
    ] {
        assert!(
            script.contains(needle),
            "tools/board usage docstring should mention {needle:?}"
        );
    }
}
