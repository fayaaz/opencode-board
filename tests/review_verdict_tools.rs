//! Reviewer verdict submission tools (remaining scope): the `board`
//! Python CLI `review-verdict` subcommand, the plugin's native
//! `board_review_verdict` tool / `BoardClient.submitReviewVerdict`, and
//! the README/AGENTS docs for the review-scoped token endpoint.
//!
//! The CLI test boots the real board on a loopback listener (so the
//! Python CLI can reach it), seeds a card in AI review with a
//! review-scoped token row directly in SQL, then drives
//! `tools/board review-verdict ...` with only BOARD_TOKEN/BOARD_URL.
//! The endpoint itself (`POST /api/cards/{id}/review-verdict`) is
//! covered by `tests/review_workflow.rs`; these tests pin the CLI,
//! plugin and docs surface built on top of it.

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use tower::ServiceExt;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
const REVIEW_SESSION: &str = "rev_ses_cli";

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-review-verdict-tools-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-review-verdict-tools-root-{}",
        Uuid::new_v4()
    ));
    std::fs::create_dir_all(&root).expect("temp root creatable");
    std::fs::canonicalize(&root).expect("temp root canonicalizes")
}

async fn send(app: axum::Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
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

async fn request_json(
    app: axum::Router,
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
        Some(payload) => Body::from(serde_json::to_string(payload).expect("serialize")),
        None => Body::empty(),
    };
    let request = builder.body(body).expect("request builds");
    let (status, headers, bytes) = send(app, request).await;
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, value)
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

fn sha256_hex(text: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn board_script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tools")
        .join("board")
}

async fn run_review_verdict_cli(
    card_id: &str,
    board_url: &str,
    token: &str,
) -> (i32, String, String) {
    let output = tokio::process::Command::new("python3")
        .arg(board_script())
        .args([
            "review-verdict",
            card_id,
            "--verdict",
            "approve",
            "--feedback",
            "CLI tool verdict",
        ])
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

/// Seed `review_status='reviewing'`, round 1 and a review-scoped token
/// row for `rev_ses_cli`, then return the (app, db_url, board_url,
/// project_id, card_id, token) the CLI test needs.
#[allow(clippy::type_complexity)]
async fn setup_reviewing_card_spawned() -> (axum::Router, String, String, String, String, String) {
    let root = temp_root();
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

    let dir = root.join("proj");
    std::fs::create_dir_all(&dir).expect("project dir");
    let canonical = std::fs::canonicalize(&dir).expect("canonicalize project dir");
    let (status, _h, project) = request_json(
        app.clone(),
        "POST",
        "/api/projects",
        Some(&cookie),
        Some(&json!({
            "name": "Review Verdict CLI",
            "directory": canonical.display().to_string(),
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create project: {project}");
    let project_id = project["id"].as_str().expect("project id").to_owned();

    let (status, _h, card) = request_json(
        app.clone(),
        "POST",
        "/api/cards",
        Some(&cookie),
        Some(&json!({
            "project_id": project_id,
            "title": "CLI reviewer verdict card",
            "description": "Reviewer submits via the board CLI.",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create card: {card}");
    let card_id = card["id"].as_str().expect("card id").to_owned();

    let (status, _h, body) = request_json(
        app.clone(),
        "PATCH",
        &format!("/api/cards/{card_id}"),
        Some(&cookie),
        Some(&json!({ "list_kind": "review" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "move to review: {body}");

    // Direct SQL: card in AI review (round 1) + review-scoped token
    // bound to that round/session, mirroring cycles 1-2 minting.
    let review_token = "d".repeat(64);
    let now = chrono::Utc::now();
    let pool = sqlx::SqlitePool::connect(&db_url)
        .await
        .expect("db connects");
    sqlx::query(
        "UPDATE cards SET review_status = 'reviewing', review_rounds = 1, \
         review_session_id = ? WHERE id = ?",
    )
    .bind(REVIEW_SESSION)
    .bind(&card_id)
    .execute(&pool)
    .await
    .expect("card review state update");
    sqlx::query(
        "INSERT INTO api_tokens \
         (id, token_hash, project_id, card_id, session_id, agent_slug, token_kind, review_round, created_at, expires_at, revoked_at) \
         VALUES (?, ?, ?, ?, ?, NULL, 'review', 1, ?, ?, NULL)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(sha256_hex(&review_token))
    .bind(&project_id)
    .bind(&card_id)
    .bind(REVIEW_SESSION)
    .bind(now.to_rfc3339())
    .bind((now + chrono::Duration::hours(1)).to_rfc3339())
    .execute(&pool)
    .await
    .expect("inserting a review-scoped api token should succeed");
    pool.close().await;

    (app, db_url, board_url, project_id, card_id, review_token)
}

async fn fetch_submission(db_url: &str, card_id: &str) -> Value {
    use sqlx::Row as _;
    let pool = sqlx::SqlitePool::connect(db_url)
        .await
        .expect("db connects");
    let row = sqlx::query(
        "SELECT verdict, feedback, card_id, review_round, session_id \
         FROM review_verdict_submissions WHERE card_id = ?",
    )
    .bind(card_id)
    .fetch_optional(&pool)
    .await
    .expect("submission query should succeed")
    .unwrap_or_else(|| panic!("review_verdict_submissions row for {card_id} should exist"));
    let value = json!({
        "verdict": row.get::<String, _>("verdict"),
        "feedback": row.get::<String, _>("feedback"),
        "card_id": row.get::<String, _>("card_id"),
        "review_round": row.get::<i64, _>("review_round"),
        "session_id": row.get::<String, _>("session_id"),
    });
    pool.close().await;
    value
}

#[tokio::test]
async fn board_cli_review_verdict_submits_and_rejects_duplicate() {
    let (_app, db_url, board_url, _project_id, card_id, review_token) =
        setup_reviewing_card_spawned().await;

    let (code, stdout, stderr) = run_review_verdict_cli(&card_id, &board_url, &review_token).await;
    assert_eq!(
        code, 0,
        "board review-verdict should succeed via the review-scoped token \
         (no /api/projects call needed), stdout: {stdout} stderr: {stderr}"
    );
    let result: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|err| panic!("CLI stdout should be JSON ({err}), got: {stdout}"));
    assert_eq!(result["verdict"], json!("approve"), "CLI result: {result}");
    assert_eq!(
        result["feedback"],
        json!("CLI tool verdict"),
        "CLI result: {result}"
    );
    assert_eq!(result["card_id"], json!(card_id), "CLI result: {result}");

    let submission = fetch_submission(&db_url, &card_id).await;
    assert_eq!(
        submission["verdict"],
        json!("approve"),
        "submission: {submission}"
    );
    assert_eq!(
        submission["feedback"],
        json!("CLI tool verdict"),
        "submission: {submission}"
    );
    assert_eq!(
        submission["review_round"],
        json!(1),
        "submission: {submission}"
    );
    assert_eq!(
        submission["session_id"],
        json!(REVIEW_SESSION),
        "submission: {submission}"
    );

    // A second submission for the same round is rejected through the CLI.
    let (code2, stdout2, stderr2) =
        run_review_verdict_cli(&card_id, &board_url, &review_token).await;
    assert_ne!(
        code2, 0,
        "duplicate board review-verdict should fail, stdout: {stdout2} stderr: {stderr2}"
    );
    let combined = format!("{stdout2} {stderr2}").to_lowercase();
    assert!(
        combined.contains("409")
            || combined.contains("already")
            || combined.contains("conflict")
            || combined.contains("duplicate"),
        "duplicate verdict failure should mention conflict/already/409, got stdout: {stdout2} stderr: {stderr2}"
    );
}

fn read_repo_file(relative: &str) -> String {
    let path: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("{relative} must exist at {}: {err}", path.display()))
}

#[test]
fn plugin_defines_board_review_verdict_tool_and_client_method() {
    let tools = read_repo_file("plugin/src/tools.ts");
    assert!(
        tools.contains("board_review_verdict"),
        "plugin/src/tools.ts must define a board_review_verdict tool"
    );
    assert!(
        tools.contains("submitReviewVerdict") || tools.contains("/review-verdict"),
        "plugin/src/tools.ts board_review_verdict must submit via submitReviewVerdict / the /review-verdict endpoint"
    );

    let client = read_repo_file("plugin/src/board-client.ts");
    assert!(
        client.contains("submitReviewVerdict"),
        "plugin/src/board-client.ts must define BoardClient.submitReviewVerdict"
    );
    assert!(
        client.contains("/review-verdict"),
        "plugin/src/board-client.ts submitReviewVerdict must POST to the /review-verdict endpoint"
    );
}

#[test]
fn readme_and_agents_document_review_verdict_tool_and_scoped_token() {
    let readme = read_repo_file("README.md");
    // Collapse whitespace so a sentence wrapped across lines still matches.
    let readme_norm = readme.split_whitespace().collect::<Vec<_>>().join(" ");
    let readme_lower = readme_norm.to_lowercase();

    for needle in [
        "board_review_verdict",
        "board review-verdict",
        "POST /api/cards/{id}/review-verdict",
        "/api/cards/{id}/review-verdict",
    ] {
        assert!(
            readme_norm.contains(needle),
            "README.md must document {needle:?} (reviewer verdict tool/CLI/endpoint)"
        );
    }
    assert!(
        readme_lower.contains("review-scoped"),
        "README.md must describe the review-scoped token for reviewer verdict submission"
    );
    assert!(
        !readme_norm.contains("Reviewer sessions never receive board API tokens"),
        "README.md must not claim reviewer sessions never receive board API tokens \
         (they receive a review-scoped token for the verdict endpoint only)"
    );

    let cli = read_repo_file("tools/board");
    assert!(
        cli.contains("review-verdict"),
        "tools/board docstring/help must document the review-verdict subcommand"
    );

    let agents_norm = read_repo_file("AGENTS.md")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    assert!(
        agents_norm.contains("review-verdict"),
        "AGENTS.md must mention the review-verdict tool/endpoint/CLI"
    );
    assert!(
        agents_norm.contains("review-scoped"),
        "AGENTS.md must mention the review-scoped reviewer token"
    );
}
