//! Coordinator chat placement and frame.
//!
//! The coordinator chat used to sit *below* the kanban board and grow with the
//! conversation, pushing the composer and the rest of the page around. This
//! contract pins the layout change:
//!
//! - `GET /` places `#chat-frame` (containing `#chat-tabs` and
//!   `#coordinator-chat-section`) above the board filters and the board
//!   columns (the top of the board area), not below them.
//! - The frame is a fixed/resizable height (`height: var(--chat-frame-height,
//!   420px)`) and the coordinator panel fills it with a scrolling transcript
//!   (`overflow-y: auto`) instead of the page growing with every message.
//! - The collapsible body wrapper still hides correctly when the toggle adds
//!   the `hidden` attribute (an author `display: flex` must not defeat it).

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-chat-layout-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

async fn test_app() -> Router {
    let config = Config::for_test(&temp_database_url());
    build_app(config).await.expect("build_app should succeed")
}

async fn get_ok_text(app: Router, uri: &str) -> String {
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("request should build");
    let response = app.oneshot(request).await.expect("service should respond");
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

/// Return the declarations of the first rule whose selector is exactly
/// `selector`.
fn css_rule<'a>(css: &'a str, selector: &str) -> &'a str {
    let mut search_from = 0;
    while let Some(rel) = css[search_from..].find(selector) {
        let start = search_from + rel;
        let at_rule_start = start == 0
            || css.as_bytes()[start - 1].is_ascii_whitespace()
            || css.as_bytes()[start - 1] == b'}';
        if at_rule_start {
            if let Some(open_rel) = css[start..].find('{') {
                let open = start + open_rel;
                if css[start..open].trim() == selector {
                    if let Some(close_rel) = css[open..].find('}') {
                        return &css[open + 1..open + close_rel];
                    }
                }
            }
        }
        search_from = start + selector.len();
    }
    panic!("missing CSS rule for selector {selector}");
}

fn css_rule_any<'a>(css: &'a str, selectors: &[&str]) -> &'a str {
    let mut search_from = 0;
    while let Some(open_rel) = css[search_from..].find('{') {
        let open = search_from + open_rel;
        // Skip declaration blocks (the selector list is before the brace).
        let block_start = css[..open].rfind('}').map(|p| p + 1).unwrap_or(0);
        let selector_list = css[block_start..open].trim();
        let matched = selector_list
            .split(',')
            .any(|part| selectors.contains(&part.trim()));
        if matched {
            if let Some(close_rel) = css[open..].find('}') {
                return &css[open + 1..open + close_rel];
            }
        }
        search_from = open + 1;
    }
    panic!("missing CSS rule for any of {selectors:?}");
}

fn has_declaration(block: &str, property: &str, value: &str) -> bool {
    block
        .split(';')
        .map(str::trim)
        .any(|decl| decl == format!("{property}: {value}") || decl == format!("{property}:{value}"))
}

#[tokio::test]
async fn coordinator_chat_sits_above_the_board() {
    let app = test_app().await;
    let html = get_ok_text(app, "/").await;

    let frame = html
        .find(r#"id="chat-frame""#)
        .expect("index.html should define #chat-frame at the top of the board area");
    let chat = html
        .find(r#"id="coordinator-chat-section""#)
        .expect("index.html should keep #coordinator-chat-section inside #chat-frame");
    let tabs = html
        .find(r#"id="chat-tabs""#)
        .expect("index.html should define #chat-tabs inside #chat-frame");
    let filters = html
        .find(r#"id="board-filters""#)
        .expect("index.html should keep #board-filters");
    let columns = html
        .find(r#"id="board-columns""#)
        .expect("index.html should keep #board-columns");

    assert!(
        tabs < chat,
        "#chat-tabs should precede the coordinator chat panel inside #chat-frame (tabs at {tabs}, chat at {chat})"
    );
    assert!(
        frame < chat && chat < filters,
        "the top chat frame must sit above the board filters (frame at {frame}, chat at {chat}, filters at {filters})"
    );
    assert!(
        chat < columns,
        "coordinator chat must sit above the board columns (chat at {chat}, columns at {columns})"
    );
    assert_eq!(
        html.matches(r#"id="coordinator-chat-section""#).count(),
        1,
        "there should be exactly one live coordinator chat section"
    );
    assert_eq!(
        html.matches(r#"id="chat-frame""#).count(),
        1,
        "there should be exactly one top chat frame"
    );
}

#[tokio::test]
async fn coordinator_chat_frame_has_fixed_height_and_scrolling_transcript() {
    let app = test_app().await;
    let css = get_ok_text(app, "/style.css").await;

    let frame = css_rule(&css, ".chat-frame");
    let height_line = frame
        .split(';')
        .map(str::trim)
        .find(|decl| decl.starts_with("height:"))
        .unwrap_or_else(|| panic!(".chat-frame must declare a fixed height; rule: {frame}"));
    let height = height_line
        .trim_start_matches("height:")
        .trim()
        .trim_end_matches(';');
    // Resizable top frame (OPENCO-58 / OPENCO-177): height comes from a
    // custom property (set by the drag / keyboard resize handle in app.js),
    // falling back to an explicit px default and clamped between a 200px
    // floor and 85vh so it can never cover the board.
    assert!(
        height.starts_with("var(--") && height.contains("px"),
        "the top chat frame height should be a resizable var with a px fallback, got {height:?}"
    );
    assert!(
        has_declaration(frame, "min-height", "200px"),
        "resizable chat frame needs a minimum height; rule: {frame}"
    );
    assert!(
        has_declaration(frame, "max-height", "85vh"),
        "resizable chat frame needs a viewport-relative maximum height; rule: {frame}"
    );
    assert!(
        has_declaration(frame, "resize", "vertical"),
        "the top chat frame should be vertically resizable; rule: {frame}"
    );
    let handle = css_rule(&css, ".coordinator-chat-resize-handle, .chat-resize-handle");
    assert!(
        has_declaration(handle, "cursor", "ns-resize"),
        "the coordinator chat resize handle should invite vertical resizing; rule: {handle}"
    );

    let body_wrap = css_rule(&css, "#coordinator-chat-section .chat-shell-body-wrap");
    assert!(
        has_declaration(body_wrap, "flex-direction", "column"),
        "chat body wrapper should lay out transcript and composer vertically; rule: {body_wrap}"
    );
    assert!(
        has_declaration(body_wrap, "min-height", "0"),
        "chat body wrapper must allow the transcript to shrink; rule: {body_wrap}"
    );
    assert!(
        css.contains("#coordinator-chat-section .chat-shell-body-wrap[hidden]"),
        "hidden coordinator chat body must still collapse despite the flex display"
    );
    let collapsed = css_rule_any(
        &css,
        &[
            ".chat-frame.chat-collapsed",
            "#coordinator-chat-section.chat-shell.chat-collapsed",
        ],
    );
    assert!(
        has_declaration(collapsed, "height", "auto"),
        "collapsing the chat body should shrink the fixed frame back to its header; rule: {collapsed}"
    );

    let frame_transcript = css_rule(&css, ".chat-frame .chat-shell-transcript");
    assert!(
        has_declaration(frame_transcript, "flex", "1")
            && has_declaration(frame_transcript, "min-height", "0")
            && has_declaration(frame_transcript, "overflow-y", "auto"),
        "the top chat frame transcript should fill the frame and scroll internally; rule: {frame_transcript}"
    );
    let transcript = css_rule(&css, "#coordinator-chat-section .coordinator-chat-messages");
    assert!(
        has_declaration(transcript, "flex", "1"),
        "transcript should fill the fixed frame; rule: {transcript}"
    );
    assert!(
        has_declaration(transcript, "min-height", "0"),
        "transcript must be allowed to shrink inside the frame; rule: {transcript}"
    );
    assert!(
        has_declaration(transcript, "overflow-y", "auto"),
        "transcript should scroll inside the frame; rule: {transcript}"
    );
    assert!(
        has_declaration(transcript, "max-height", "none"),
        "transcript must not keep its old content-driven max-height; rule: {transcript}"
    );
}

#[tokio::test]
async fn chat_toggle_collapses_the_fixed_frame() {
    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;
    assert!(
        js.contains("chat-collapsed"),
        "the coordinator chat toggle should collapse the fixed-height frame, not just hide its body"
    );
    assert!(
        js.contains("coordinator-chat-section"),
        "the toggle should address the fixed-height coordinator chat section"
    );
}
