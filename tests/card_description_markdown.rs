//! Card-face descriptions are rendered as parsed Markdown, not raw text.
//!
//! The board's `renderCard` used to place `card.description` into a
//! paragraph with `textContent`, so Markdown syntax (headings, emphasis,
//! checklists, code spans) showed up literally on the card. Descriptions
//! must go through the shared, HTML-escaping `markdownLite` renderer
//! instead, exactly like the drawer preview and chat transcripts. The
//! card face shows only a short preview
//! (`markdownLite(cardDescriptionPreview(card.description))` — see
//! `tests/card_description_preview.rs`); the full description stays in
//! storage/API and in the drawer.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use std::path::PathBuf;
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-card-description-markdown-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-card-description-markdown-root-{}",
        Uuid::new_v4()
    ));
    std::fs::create_dir_all(&root).expect("project root should be creatable");
    std::fs::canonicalize(&root).expect("project root should canonicalize")
}

async fn get_text_unauthenticated(app: axum::Router, uri: &str) -> String {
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
        .to_bytes()
        .to_vec();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The body of `function renderCard` up to the next top-level function.
fn render_card_source(js: &str) -> &str {
    let start = js
        .find("function renderCard(")
        .expect("app.js should define renderCard");
    let rest = &js[start..];
    let end = rest[1..]
        .find("\nfunction ")
        .map(|offset| offset + 1)
        .unwrap_or(rest.len());
    &rest[..end]
}

#[tokio::test]
async fn card_face_description_is_rendered_markdown() {
    let mut config = Config::for_test(&temp_database_url());
    config.project_roots = vec![temp_project_root()];
    let app = build_app(config).await.expect("build_app should succeed");

    let js = get_text_unauthenticated(app, "/app.js").await;
    let render_card = render_card_source(&js);

    assert!(
        !render_card.contains("textContent = card.description"),
        "renderCard must not show the raw Markdown description as text:\n{render_card}"
    );
    assert!(
        render_card.contains("cardDescriptionPreview(card.description)"),
        "renderCard should render a short preview via cardDescriptionPreview:\n{render_card}"
    );
    assert!(
        render_card.contains("markdownLite("),
        "renderCard should render the preview with markdownLite:\n{render_card}"
    );
    assert!(
        !render_card.contains("markdownLite(card.description)"),
        "renderCard must not render the raw full card.description on the card face:\n{render_card}"
    );
}
