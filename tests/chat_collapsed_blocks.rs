//! Collapsed tool/reasoning blocks in the shared chat transcript.
//!
//! Tool calls and thinking/reasoning parts render behind a compact
//! expandable disclosure (like the OpenCode 2 CLI) on every surface that
//! shares the transcript renderer (coordinator chat, card-session modal,
//! subagent session viewer):
//!
//! - a tool part is a `<details>` whose `<summary>` line carries the tool
//!   icon/name/status (running, completed, error) and is closed by
//!   default; expanding reveals the full body (diff, input, output,
//!   todos, child-session link, error text) with no second disclosure
//!   to open for input/output;
//! - a reasoning part is a collapsed `<details>` with a "Reasoning"
//!   summary (plus a status such as "thinking" while it is still
//!   streaming) whose body is the full reasoning text;
//! - the plain sections inside an expanded tool body have labelled,
//!   styled sections (`.sv-tool-section-label`, `.sv-tool-body`).

use std::path::Path;

fn repo_file(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{} should be readable: {e}", path.display()))
}

fn app_js() -> String {
    repo_file("static/app.js")
}

/// The source of one top-level function (from its declaration to the next
/// function declaration at column 0).
fn function_region<'a>(source: &'a str, signature: &str) -> &'a str {
    let start = source
        .find(signature)
        .unwrap_or_else(|| panic!("static/app.js should contain {signature:?}"));
    let rest = &source[start + signature.len()..];
    let end = rest
        .find("\nfunction ")
        .map(|i| start + signature.len() + i)
        .unwrap_or(source.len());
    &source[start..end]
}

#[test]
fn tool_parts_render_as_collapsed_disclosure() {
    let js = app_js();
    let tool_html = function_region(&js, "function sessionToolHtml(part)");

    // The outer tool element is a disclosure, not a plain div: its
    // summary line (tool icon/name/status) comes first and the full
    // body follows inside it.
    let details_at = tool_html
        .find("'<details class=\"' + escapeHtml(toolClass)")
        .expect("sessionToolHtml should open a collapsed <details> from the sv-tool class");
    let summary_at = tool_html
        .find("'<summary class=\"sv-tool-header")
        .expect("sessionToolHtml should use the tool header as the <summary> line");
    let body_at = tool_html
        .find("sv-tool-body")
        .expect("sessionToolHtml should keep an sv-tool-body inside the disclosure");
    assert!(
        details_at < summary_at && summary_at < body_at,
        "tool disclosure should render <details> → <summary> header → body, in that order"
    );

    // Collapsed by default: neither the outer disclosure nor the inner
    // output section carries a hard-coded `open` (errors/running tools
    // are indicated by the summary's status/icon/classes instead).
    assert!(
        !tool_html.contains("openAttr"),
        "sessionToolHtml must not auto-open tool disclosures (no openAttr)"
    );
    assert!(
        tool_html.contains("sv-tool-status"),
        "the collapsed summary must keep showing the tool status"
    );
    assert!(
        tool_html.contains("sessionToolDiffHtml") && tool_html.contains("sessionDiffHtml"),
        "diff rendering must still happen inside the expanded tool body"
    );
}

#[test]
fn tool_input_output_are_plain_sections_inside_the_body() {
    let js = app_js();

    let input_html = function_region(&js, "function sessionToolInputHtml(input)");
    assert!(
        input_html.contains("sv-tool-section-label"),
        "tool input should render as a labelled plain section, not a nested disclosure"
    );
    assert!(
        !input_html.contains("<details"),
        "tool input must not be a nested <details> inside the tool disclosure"
    );
    assert!(
        js.contains("sv-tool-section-label"),
        "static/app.js should label tool body sections"
    );
}

#[test]
fn reasoning_parts_render_as_collapsed_disclosure() {
    let js = app_js();
    let reasoning_html = function_region(&js, "function sessionReasoningHtml(part)");

    assert!(
        reasoning_html.contains("'<details class=\"sv-reasoning\">"),
        "reasoning parts should render as a <details class=\"sv-reasoning\"> disclosure"
    );
    assert!(
        reasoning_html.contains("sv-reasoning-body"),
        "the full reasoning text stays in the disclosure body"
    );
    assert!(
        reasoning_html.contains("sv-reasoning-status"),
        "the reasoning summary should be able to show a live status (e.g. thinking)"
    );
    assert!(
        js.contains("sessionReasoningHtml(part)"),
        "sessionMessageElement should render reasoning parts via sessionReasoningHtml"
    );
}

#[test]
fn collapsed_block_css_is_present() {
    let css = repo_file("static/style.css");
    for needle in [
        ".sv-tool-body",
        ".sv-tool-section-label",
        ".sv-reasoning-status",
        ".sv-tool > summary",
    ] {
        assert!(
            css.contains(needle),
            "static/style.css should style the collapsed blocks ({needle} missing)"
        );
    }
}
