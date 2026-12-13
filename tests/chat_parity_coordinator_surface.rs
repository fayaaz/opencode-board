//! Chat parity 6/6: the coordinator chat is ONE OpenCode-style conversation.
//!
//! Bug under test: the coordinator panel rendered the stored chat messages in
//! `#coordinator-chat-messages` *and* the full OpenCode session transcript a
//! second time in a separate "Session transcript" section
//! (`#coordinator-chat-transcript`). That duplicated one conversation in two
//! diverging views below the board.
//!
//! Contract under test:
//! - `GET /` no longer contains `#coordinator-chat-transcript` or a
//!   "Session transcript" heading; it contains a single
//!   `#coordinator-chat-messages` transcript.
//! - The chat shell is compact/openable: a `#coordinator-chat-toggle-btn`
//!   collapses the `#coordinator-chat-body-wrap`.
//! - The existing controls stay: clear chat, model/agent controls,
//!   attachments, Stop and the board-action chip container.
//! - `/app.js` renders the fetched transcript into `#coordinator-chat-messages`
//!   through the shared `renderSessionTranscript` and appends stored
//!   board-action chips; it no longer references the removed container.
//! - `/style.css` carries no rule for the removed `#coordinator-chat-transcript`
//!   element.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-chat-parity-coordinator-{}.sqlite",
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
    let response = app.oneshot(request).await.expect("service should respond");
    assert_eq!(response.status(), StatusCode::OK, "GET {uri}");
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body should be readable")
        .to_bytes();
    String::from_utf8_lossy(&bytes).into_owned()
}

#[tokio::test]
async fn coordinator_chat_is_a_single_transcript_surface() {
    let app = test_app().await;
    let html = get_text(app.clone(), "/").await;

    // The duplicated "Session transcript" section is gone.
    assert!(
        !html.contains("coordinator-chat-transcript"),
        "index.html must not contain the removed #coordinator-chat-transcript container"
    );
    assert!(
        !html.contains("Session transcript"),
        "index.html must not contain the duplicated \"Session transcript\" heading"
    );

    // One conversation list, rendered as a chat shell.
    assert!(
        html.contains("id=\"coordinator-chat-messages\""),
        "index.html should keep the single coordinator chat transcript list"
    );
    assert!(
        html.contains("id=\"coordinator-chat-toggle-btn\""),
        "coordinator chat should have a compact/openable toggle button"
    );
    assert!(
        html.contains("id=\"coordinator-chat-body-wrap\""),
        "coordinator chat body should be wrapped so the shell can collapse"
    );

    // Existing chat controls must survive the restructure.
    for id in [
        "coordinator-chat-clear-btn",
        "chat-provider-select",
        "chat-model-select",
        "chat-variant-input",
        "chat-agent-select",
        "chat-model-save-btn",
        "chat-attach-input",
        "chat-attach-chips",
        "coordinator-chat-send-btn",
        "coordinator-chat-interrupt-btn",
    ] {
        assert!(
            html.contains(&format!("id=\"{id}\"")),
            "index.html should keep the coordinator chat control #{id}"
        );
    }

    let js = get_text(app.clone(), "/app.js").await;
    assert!(
        !js.contains("coordinator-chat-transcript"),
        "app.js must not reference the removed duplicated transcript container"
    );
    assert!(
        js.contains("/coordinator-chat/transcript"),
        "app.js should still fetch the full coordinator transcript for the single surface"
    );
    assert!(
        js.contains("renderSessionTranscript(transcriptMessages"),
        "app.js should render the transcript into the single coordinator chat list"
    );
    assert!(
        js.contains("appendCoordinatorActionChips"),
        "app.js should keep rendering stored board-action chips on the single surface"
    );
    assert!(
        js.contains("coordinator-chat-toggle-btn") && js.contains("coordinator-chat-body-wrap"),
        "app.js should wire the compact/openable coordinator chat toggle"
    );

    let css = get_text(app, "/style.css").await;
    assert!(
        !css.contains("coordinator-chat-transcript"),
        "style.css must not keep dead rules for the removed transcript section"
    );
}
