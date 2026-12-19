//! Deterministic host operations no longer use a per-run callback.
//!
//! Landing git/filesystem plumbing, ticket-start branch preparation and
//! fs/project/agent operations execute through the OpenCode session shell API
//! as `board host-op <operation> --args-json <json>` and return a structured
//! JSON envelope from the shell message. There is no callback token and the
//! legacy `/api/workflow-commands/{run_id}/complete` route (kept for older
//! dispatched agents' shell commands) explicitly rejects host-operation rows.
//! This file pins that contract while keeping the legacy shell callback
//! regression coverage intact.

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path =
        std::env::temp_dir().join(format!("opencode-board-host-ops-{}.sqlite", Uuid::new_v4()));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn sha256_hex(input: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

async fn send(app: Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = app.oneshot(request).await.expect("response");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes()
        .to_vec();
    (status, headers, bytes)
}

async fn callback_post(
    app: Router,
    uri: &str,
    token: Option<&str>,
    body: &Value,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let request = builder
        .body(Body::from(serde_json::to_string(body).expect("json")))
        .expect("request");
    let (status, _headers, bytes) = send(app, request).await;
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

async fn build_test_app() -> (Router, String) {
    let db_url = temp_database_url();
    let config = Config::for_test(&db_url);
    let app = build_app(config).await.expect("build app");
    let request = Request::builder()
        .method("POST")
        .uri("/api/auth/bootstrap")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "email": "admin@example.com",
                "name": "Admin User",
                "password": "correct-horse-battery",
            })
            .to_string(),
        ))
        .expect("bootstrap request");
    let (status, _headers, bytes) = send(app.clone(), request).await;
    let body = String::from_utf8_lossy(&bytes);
    assert_eq!(status, StatusCode::CREATED, "bootstrap: {body}");
    (app, db_url)
}

async fn insert_host_operation_run(
    pool: &SqlitePool,
    run_id: &str,
    token: &str,
    card_id: &str,
    project_id: &str,
    operation: &str,
    args_json: &str,
) {
    let token_hash = sha256_hex(token.as_bytes());
    sqlx::query(
        "INSERT INTO workflow_command_runs \
         (id, token_hash, card_id, project_id, purpose, command, cwd, env_json, \
          timeout_secs, status, created_at, expires_at, kind, operation, args_json, \
          result_json) \
         VALUES (?, ?, ?, ?, 'host-operation-test', ?, '', '{}', 5, 'pending', \
                 '2026-01-01T00:00:00+00:00', '2099-01-01T00:00:00+00:00', \
                 'host-operation', ?, ?, '{}')",
    )
    .bind(run_id)
    .bind(&token_hash)
    .bind(card_id)
    .bind(project_id)
    .bind(operation)
    .bind(operation)
    .bind(args_json)
    .execute(pool)
    .await
    .expect(
        "insert host-operation run row (migration adding kind/operation/args_json/result_json missing?)",
    );
}

async fn insert_shell_workflow_run(
    pool: &SqlitePool,
    run_id: &str,
    token: &str,
    card_id: &str,
    project_id: &str,
    command: &str,
    cwd: &str,
) {
    let token_hash = sha256_hex(token.as_bytes());
    sqlx::query(
        "INSERT INTO workflow_command_runs \
         (id, token_hash, card_id, project_id, purpose, command, cwd, env_json, \
          timeout_secs, status, created_at, expires_at) \
         VALUES (?, ?, ?, ?, 'pre-worktree', ?, ?, '{}', 5, 'pending', \
                 '2026-01-01T00:00:00+00:00', '2099-01-01T00:00:00+00:00')",
    )
    .bind(run_id)
    .bind(&token_hash)
    .bind(card_id)
    .bind(project_id)
    .bind(command)
    .bind(cwd)
    .execute(pool)
    .await
    .expect("insert legacy shell workflow run row");
}

#[tokio::test]
async fn host_operation_callback_rows_are_rejected_but_legacy_shell_callbacks_still_work() {
    let (app, db_url) = build_test_app().await;
    let pool = SqlitePool::connect(&db_url).await.expect("db connect");

    let card_id = "card-host-op";
    let project_id = "proj-host-op";
    let run_id = format!("host-op-{}", Uuid::new_v4());
    let token = "a".repeat(64);
    let operation = "fs_stat";
    let args = json!({ "path": "/tmp/x" });
    insert_host_operation_run(
        &pool,
        &run_id,
        &token,
        card_id,
        project_id,
        operation,
        &args.to_string(),
    )
    .await;

    let body = json!({
        "run_id": run_id,
        "card_id": card_id,
        "project_id": project_id,
        "operation": operation,
        "args": args,
        "result": { "ok": true, "exists": true, "is_dir": true, "is_file": false },
        "exit_code": 0,
        "stdout": "",
        "stderr": "",
        "duration_ms": 3,
        "timed_out": false,
    });

    // The retained legacy callback route must refuse host-operation rows: they
    // have no callback token any more because the operation ran in the session
    // shell. The error points at the replacement mechanism.
    for uri in [
        format!("/api/workflow-commands/{run_id}/complete"),
        format!("/api/workflow-runs/{run_id}/complete"),
    ] {
        let (status, response) = callback_post(app.clone(), &uri, Some(&token), &body).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "host-operation callback row must be rejected on {uri}: {response}"
        );
        let text = response.to_string();
        assert!(
            text.contains("board host-op") && text.contains("session shell"),
            "rejection must point at the session-shell `board host-op` mechanism: {response}"
        );
    }

    // Nothing was persisted: a callback can no longer fake a host-operation
    // result.
    let stored_result: Option<String> =
        sqlx::query_scalar("SELECT result_json FROM workflow_command_runs WHERE id = ?")
            .bind(&run_id)
            .fetch_one(&pool)
            .await
            .expect("stored result_json readable");
    assert_eq!(
        stored_result.as_deref(),
        Some("{}"),
        "rejected host-operation callback must not persist a result"
    );
    let stored_status: String =
        sqlx::query_scalar("SELECT status FROM workflow_command_runs WHERE id = ?")
            .bind(&run_id)
            .fetch_one(&pool)
            .await
            .expect("stored status readable");
    assert_eq!(
        stored_status, "pending",
        "rejected host-operation callback must not complete the run"
    );

    // Existing shell workflow rows keep the legacy callback body contract.
    let shell_run_id = format!("shell-run-{}", Uuid::new_v4());
    let shell_token = "c".repeat(64);
    let shell_command = "echo host-command";
    let shell_cwd = "/tmp/project";
    insert_shell_workflow_run(
        &pool,
        &shell_run_id,
        &shell_token,
        card_id,
        project_id,
        shell_command,
        shell_cwd,
    )
    .await;
    let shell_body = json!({
        "run_id": shell_run_id,
        "card_id": card_id,
        "project_id": project_id,
        "command": shell_command,
        "cwd": shell_cwd,
        "exit_code": 0,
        "stdout": "host-command\n",
        "stderr": "",
        "duration_ms": 4,
        "timed_out": false,
    });
    let shell_path = format!("/api/workflow-commands/{shell_run_id}/complete");
    let (status, response) =
        callback_post(app.clone(), &shell_path, Some(&shell_token), &shell_body).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "legacy shell workflow callback: {response}"
    );
    assert_eq!(
        response["ok"],
        json!(true),
        "legacy shell callback body: {response}"
    );
    assert_eq!(
        response["status"],
        json!("completed"),
        "legacy shell callback body: {response}"
    );

    pool.close().await;
}
