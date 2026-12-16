//! Deterministic host-operation bridge callback contract.
//!
//! Landing git/filesystem plumbing runs on the host through OpenCode plugin
//! tools and reports structured results through the same authenticated
//! per-run callback table/route as workflow shell commands. The table gains
//! `kind`, `operation`, `args_json` and `result_json` columns; host-operation
//! callbacks must validate scope, operation, args and the result object while
//! legacy shell workflow callbacks keep working unchanged.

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
async fn host_operation_bridge_callback_contract_and_legacy_shell_regression() {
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

    let base = json!({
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
    let path = format!("/api/workflow-commands/{run_id}/complete");

    // Missing / wrong per-run token is unauthenticated.
    let (status, body) = callback_post(app.clone(), &path, None, &base).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "missing token: {body}");
    let (status, body) = callback_post(app.clone(), &path, Some(&"0".repeat(64)), &base).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "wrong token: {body}");

    // Scope validation covers card, project, operation and args.
    let mut wrong_card = base.clone();
    wrong_card["card_id"] = json!("some-other-card");
    let (status, body) = callback_post(app.clone(), &path, Some(&token), &wrong_card).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "wrong card must be forbidden: {body}"
    );

    let mut wrong_project = base.clone();
    wrong_project["project_id"] = json!("some-other-project");
    let (status, body) = callback_post(app.clone(), &path, Some(&token), &wrong_project).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "wrong project must be forbidden: {body}"
    );

    let mut wrong_operation = base.clone();
    wrong_operation["operation"] = json!("fs_write_text");
    let (status, body) = callback_post(app.clone(), &path, Some(&token), &wrong_operation).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "mismatched operation must be forbidden: {body}"
    );

    let mut wrong_args = base.clone();
    wrong_args["args"] = json!({ "path": "/tmp/other" });
    let (status, body) = callback_post(app.clone(), &path, Some(&token), &wrong_args).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "mismatched args must be forbidden: {body}"
    );

    // Host-operation callbacks require a JSON object `result`.
    let mut missing_result = base.clone();
    if let Some(object) = missing_result.as_object_mut() {
        object.remove("result");
    }
    let (status, body) = callback_post(app.clone(), &path, Some(&token), &missing_result).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "missing result object must be rejected: {body}"
    );

    let mut non_object_result = base.clone();
    non_object_result["result"] = json!("not an object");
    let (status, body) = callback_post(app.clone(), &path, Some(&token), &non_object_result).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "non-object result must be rejected: {body}"
    );

    // Valid callback accepted, structured result persisted, duplicate rejected.
    let (status, body) = callback_post(app.clone(), &path, Some(&token), &base).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "valid host-operation callback: {body}"
    );
    assert_eq!(body["ok"], json!(true), "callback body: {body}");
    assert_eq!(body["status"], json!("completed"), "callback body: {body}");
    assert_eq!(body["run_id"], json!(run_id), "callback body: {body}");

    let stored_result_json: String =
        sqlx::query_scalar("SELECT result_json FROM workflow_command_runs WHERE id = ?")
            .bind(&run_id)
            .fetch_one(&pool)
            .await
            .expect("stored result_json readable");
    let stored_result: Value =
        serde_json::from_str(&stored_result_json).expect("stored result_json is valid json");
    assert_eq!(
        stored_result, base["result"],
        "host-operation result_json must persist the callback result object"
    );
    let stored_status: String =
        sqlx::query_scalar("SELECT status FROM workflow_command_runs WHERE id = ?")
            .bind(&run_id)
            .fetch_one(&pool)
            .await
            .expect("stored status readable");
    assert_eq!(stored_status, "completed");

    let (status, body) = callback_post(app.clone(), &path, Some(&token), &base).await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "duplicate host-operation callback: {body}"
    );

    // The `/api/workflow-runs/...` alias accepts host-operation callbacks too.
    let alias_run_id = format!("host-op-alias-{}", Uuid::new_v4());
    let alias_token = "b".repeat(64);
    let alias_args = json!({ "main_dir": "/tmp/repo", "worktree": "", "id8": "abcd1234" });
    insert_host_operation_run(
        &pool,
        &alias_run_id,
        &alias_token,
        card_id,
        project_id,
        "landing_layout",
        &alias_args.to_string(),
    )
    .await;
    let alias_result = json!({
        "ok": true,
        "landing_dir": "/tmp/.board-landings/repo-abcd1234",
        "local_landing": "/tmp/repo/.opencode/landing.md",
        "main_agents": "/tmp/repo/AGENTS.md",
        "worktree_agents": "",
        "releasing_docs": "/tmp/repo/docs/releasing.md",
        "memory": "/tmp/repo/.opencode/memory.md",
    });
    let alias_body = json!({
        "run_id": alias_run_id,
        "card_id": card_id,
        "project_id": project_id,
        "operation": "landing_layout",
        "args": alias_args,
        "result": alias_result,
        "exit_code": 0,
        "stdout": "",
        "stderr": "",
        "duration_ms": 1,
        "timed_out": false,
    });
    let alias_path = format!("/api/workflow-runs/{alias_run_id}/complete");
    let (status, body) =
        callback_post(app.clone(), &alias_path, Some(&alias_token), &alias_body).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "alias host-operation callback: {body}"
    );
    assert_eq!(body["ok"], json!(true), "alias callback body: {body}");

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
    let (status, body) =
        callback_post(app.clone(), &shell_path, Some(&shell_token), &shell_body).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "legacy shell workflow callback: {body}"
    );
    assert_eq!(
        body["ok"],
        json!(true),
        "legacy shell callback body: {body}"
    );
    assert_eq!(
        body["status"],
        json!("completed"),
        "legacy shell callback body: {body}"
    );

    pool.close().await;
}
