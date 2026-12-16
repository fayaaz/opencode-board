//! Host operation callback protocol.
//!
//! The board dispatches a `board-host-operation` prompt block with a
//! one-time per-run token and accepts exactly one authenticated structured
//! result at `POST /api/host-operations/{run_id}/complete`. This exercises
//! the token/scope/expiry/duplicate rules against the real route.

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-host-op-callback-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn token_hash(token: &str) -> String {
    format!("{:x}", Sha256::digest(token.as_bytes()))
}

async fn send(app: axum::Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app.oneshot(request).await.expect("response");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

fn callback_request(run_id: &str, token: Option<&str>, body: Value) -> Request<Body> {
    let mut builder = Request::builder()
        .method("POST")
        .uri(format!("/api/host-operations/{run_id}/complete"))
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    builder.body(Body::from(body.to_string())).expect("request")
}

#[tokio::test]
async fn host_operation_callback_enforces_token_scope_expiry_and_duplicates() {
    let db_url = temp_database_url();
    let app = build_app(Config::for_test(&db_url))
        .await
        .expect("build app");
    let pool = sqlx::SqlitePool::connect(&db_url)
        .await
        .expect("test should connect to sqlite");

    let token = "b".repeat(64);
    let now = "2026-01-01T00:00:00+00:00";
    let expires_at = "2999-01-01T00:00:00+00:00";
    for run_id in ["run-ok", "run-expired"] {
        let expiry = if run_id == "run-expired" {
            now
        } else {
            expires_at
        };
        sqlx::query(
            "INSERT INTO host_operation_runs \
             (id, token_hash, card_id, project_id, operation, request_json, timeout_secs, \
              status, created_at, expires_at) \
             VALUES (?, ?, 'card-1', 'proj-1', 'git', '{}', 30, 'pending', ?, ?)",
        )
        .bind(run_id)
        .bind(token_hash(&token))
        .bind(now)
        .bind(expiry)
        .execute(&pool)
        .await
        .expect("insert run");
    }

    // Wrong bearer token: 401, and the reason never echoes the token.
    let (status, body) = send(
        app.clone(),
        callback_request(
            "run-ok",
            Some(&"c".repeat(64)),
            json!({ "run_id": "run-ok", "ok": true, "result": { "success": true } }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(!body.to_string().contains(&token), "token leaked: {body}");

    // Echoed scope that does not match the stored run: 403.
    let (status, body) = send(
        app.clone(),
        callback_request(
            "run-ok",
            Some(&token),
            json!({
                "run_id": "run-ok",
                "project_id": "other-project",
                "ok": true,
                "result": { "success": true },
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // Valid callback: 200 and the structured result is stored.
    let (status, body) = send(
        app.clone(),
        callback_request(
            "run-ok",
            Some(&token),
            json!({
                "run_id": "run-ok",
                "card_id": "card-1",
                "project_id": "proj-1",
                "operation": "git",
                "ok": true,
                "result": { "success": true, "output": "clean" },
                "duration_ms": 12,
                "timed_out": false,
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stored: Option<String> =
        sqlx::query_scalar("SELECT response_json FROM host_operation_runs WHERE id = 'run-ok'")
            .fetch_optional(&pool)
            .await
            .expect("query stored result");
    let stored: Value = serde_json::from_str(stored.as_deref().expect("stored")).expect("json");
    assert_eq!(stored["ok"], json!(true));
    assert_eq!(stored["result"]["output"], json!("clean"));

    // A second callback for the same run is rejected as a duplicate.
    let (status, body) = send(
        app.clone(),
        callback_request(
            "run-ok",
            Some(&token),
            json!({ "run_id": "run-ok", "ok": true, "result": {} }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // An expired run is 410 and is marked expired.
    let (status, body) = send(
        app,
        callback_request(
            "run-expired",
            Some(&token),
            json!({ "run_id": "run-expired", "ok": true, "result": {} }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::GONE, "{body}");
    let status: String =
        sqlx::query_scalar("SELECT status FROM host_operation_runs WHERE id = 'run-expired'")
            .fetch_one(&pool)
            .await
            .expect("query status");
    assert_eq!(status, "expired");
    pool.close().await;
}
