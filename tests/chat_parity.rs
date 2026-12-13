//! Chat-parity static-contract tests (OPENCO-18 parent, children 1-6).
//!
//! Pins the frontend contract for bringing every board chat to parity with
//! the OpenCode webui chat:
//! 1/6 "Jump into session" opens a focused modal (backdrop + dialog panel,
//!     Esc/backdrop close, focus management) instead of scrolling to an
//!     inline viewer at the bottom of the drawer.
//! 2/6 One shared chat shell/composer/transcript for coordinator chat and
//!     card sessions (`.chat-shell`, `.chat-composer`, shared JS helpers).
//! 3/6 Transcripts patch incrementally (`patchChatMessageList`) instead of
//!     full innerHTML re-renders, preserving scroll + open <details>, with
//!     a jump-to-latest affordance (`chat-jump-latest`).
//! 4/6 Rich transcript fidelity (`.sv-diff`, inline permissions/questions).
//! 5/6 Composer parity: Stop while running, attachments, per-card drafts.
//! 6/6 The duplicated coordinator "Session transcript" section is gone
//!     (no `#coordinator-chat-transcript`); coordinator chat is a single
//!     conversation rendered through the shared transcript renderer.
//!
//! Backend behaviours (session-prompt files, session-interrupt Stop) are
//! covered in tests/session_chat.rs.

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-chat-parity-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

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
    let response = app
        .oneshot(request)
        .await
        .expect("service should respond");
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "GET {uri} should be 200 unauthenticated"
    );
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
        "{uri} should contain all of {needles:?}; missing: {missing:?}"
    );
}

fn assert_contains_none(body: &str, uri: &str, needles: &[&str]) {
    let present: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| body.contains(needle))
        .collect();
    assert!(
        present.is_empty(),
        "{uri} should NOT contain any of {needles:?}; present: {present:?}"
    );
}

async fn assets() -> (String, String, String) {
    let app = test_app().await;
    let index = get_text(app.clone(), "/").await;
    let js = get_text(app.clone(), "/app.js").await;
    let css = get_text(app, "/style.css").await;
    (index, js, css)
}

/// 1/6: the focused chat modal markup + shell classes.
#[tokio::test]
async fn modal_and_shared_shell_markup() {
    let (index, _js, _css) = assets().await;
    assert_contains_all(
        &index,
        "GET / (index.html)",
        &[
            r#"id="session-viewer""#,
            r#"id="session-chat-backdrop""#,
            r#"role="dialog""#,
            r#"aria-modal="true""#,
            r#"id="session-viewer-status""#,
            r#"id="session-viewer-jump-latest""#,
            r#"id="coordinator-chat-jump-latest""#,
            // Shared shell on both surfaces.
            "chat-shell",
            "chat-shell-header",
            "chat-shell-transcript",
            "chat-composer",
            "chat-composer-hint",
            // Coordinator chat is compact/openable like a chat.
            r#"id="coordinator-chat-toggle-btn""#,
            // Existing entry points / ids are preserved.
            "Jump into session",
            r#"id="coordinator-chat-messages""#,
            r#"id="coordinator-chat-interrupt-btn""#,
        ],
    );
}

/// 1/6 + 2/6 + 3/6: modal open/close behaviour and incremental patching.
#[tokio::test]
async fn modal_behaviour_and_incremental_patch_hooks() {
    let (_index, js, _css) = assets().await;
    assert_contains_all(
        &js,
        "GET /app.js",
        &[
            "openSessionViewer",
            "closeSessionViewer",
            "session-chat-backdrop",
            // Esc / focus handling for the modal.
            "Escape",
            "sessionModalReturnFocusEl",
            // Incremental transcript patching (no full re-renders).
            "patchChatMessageList",
            "chatShellNearBottom",
            "data-chat-preserve",
            "chat-jump-latest",
        ],
    );
    // "Jump into session" no longer scrolls the inline drawer viewer.
    assert_contains_none(&js, "GET /app.js", &["viewer.scrollIntoView"]);
}

/// 4/6: rich transcript fidelity hooks.
#[tokio::test]
async fn rich_transcript_hooks() {
    let (_index, js, _css) = assets().await;
    assert_contains_all(
        &js,
        "GET /app.js",
        &[
            "sessionDiffHtml",
            "sv-diff",
            "stripBoardActionsBlocks",
            "chat-inline-permission",
            "chat-inline-question",
        ],
    );
}

/// 5/6: composer parity hooks (Stop, attachments, drafts, shared keys).
#[tokio::test]
async fn composer_parity_hooks() {
    let (index, js, _css) = assets().await;
    assert_contains_all(
        &index,
        "GET / (index.html)",
        &[
            r#"id="session-chat-stop-btn""#,
            r#"id="session-chat-attach-input""#,
            r#"id="session-chat-attach-chips""#,
        ],
    );
    assert_contains_all(
        &js,
        "GET /app.js",
        &[
            "/session-interrupt",
            "session-chat-stop-btn",
            "sessionChatDrafts",
            "saveChatDraft",
            "loadChatDraft",
            "renderChatAttachmentChips",
            "bindChatComposerKeys",
        ],
    );
}

/// 2/6: card-face entry point into the session chat.
#[tokio::test]
async fn card_face_session_entry_point() {
    let (_index, js, _css) = assets().await;
    assert_contains_all(&js, "GET /app.js", &["card-session-jump-btn"]);
}

/// 6/6: the duplicated coordinator transcript section is removed; the
/// single coordinator conversation instead renders through the shared
/// transcript endpoint into the one chat list.
#[tokio::test]
async fn duplicated_coordinator_transcript_removed() {
    let (index, js, _css) = assets().await;
    assert_contains_none(
        &index,
        "GET / (index.html)",
        &[
            r#"id="coordinator-chat-transcript""#,
            "<h3>Session transcript</h3>",
        ],
    );
    assert_contains_none(&js, "GET /app.js", &["coordinator-chat-transcript"]);
    // The single surface still renders the full OpenCode transcript.
    assert_contains_all(&js, "GET /app.js", &["/coordinator-chat/transcript"]);
}

/// CSS: modal, shared shell, jump-to-latest, diffs, inline prompts.
#[tokio::test]
async fn parity_css() {
    let (_index, _js, css) = assets().await;
    assert_contains_all(
        &css,
        "GET /style.css",
        &[
            ".session-chat-backdrop",
            ".session-chat-modal",
            ".chat-shell",
            ".chat-jump-latest",
            ".sv-diff",
            ".diff-add",
            ".diff-del",
            ".chat-inline-permission",
            ".chat-inline-question",
            ".card-session-jump-btn",
            ".chat-composer-hint",
        ],
    );
    let _headers: HeaderMap = HeaderMap::new();
}
