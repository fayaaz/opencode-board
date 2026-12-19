//! Performance + fidelity guards for the shared chat transcript.
//!
//! The card-session chat and the coordinator chat share one transcript
//! renderer (`renderSessionTranscript` -> `patchChatMessageList`) and one
//! Markdown renderer (`markdownLite`). This test drives the *pure* parts of
//! that code (extracted from `static/app.js` between explicit markers) against
//! a multi-hundred-message fixture in a real JS runtime, so it fails if:
//!
//! - an unchanged transcript starts re-rendering/adding messages again
//!   (wholesale renders), instead of reusing them by key + signature;
//! - Markdown loses tables, lists, blockquotes, links, fenced code with a
//!   language label/copy button/lightweight highlighting, or stops escaping;
//! - rendering becomes quadratic: 4x the transcript must take far less than
//!   the ~16x a quadratic renderer would need (measured, median of 5 runs).
//!
//! It also pins the accessibility/large-output contracts in the static files.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;

fn repo_file(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{} should be readable: {e}", path.display()))
}

fn app_js() -> String {
    repo_file("static/app.js")
}

/// Slice out the code between two marker comments (exclusive of the markers).
fn pure_region(source: &str, start: &str, end: &str) -> String {
    let start_at = source
        .find(start)
        .unwrap_or_else(|| panic!("static/app.js should contain the marker {start:?}"))
        + start.len();
    let end_rel = source[start_at..].find(end).unwrap_or_else(|| {
        panic!("static/app.js should contain the marker {end:?} after {start:?}")
    });
    source[start_at..start_at + end_rel].to_string()
}

fn pure_program() -> String {
    let js = app_js();
    let markdown = pure_region(
        &js,
        "// chat-pure:markdown:start",
        "// chat-pure:markdown:end",
    );
    let patch = pure_region(&js, "// chat-pure:patch:start", "// chat-pure:patch:end");
    let checks = repo_file("tests/fixtures/chat_pure_checks.js");
    let fixture = repo_file("tests/fixtures/long_transcript.json");
    format!(
        r#"const FIXTURE = {fixture};
function escapeHtml(value) {{
  return String(value == null ? "" : value)
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");
}}
{markdown}
{patch}
{checks}
"#
    )
}

/// Run the harness under gjs (preferred) or node. Returns `None` when neither
/// runtime exists, mirroring `tests/js_syntax.rs`.
fn run_harness(program: &str) -> Option<(bool, String, String)> {
    let path: PathBuf =
        std::env::temp_dir().join(format!("opencode-chat-pure-{}.js", uuid::Uuid::new_v4()));
    std::fs::write(&path, program).expect("harness should be writable");
    for runtime in ["gjs", "node"] {
        match Command::new(runtime).arg(&path).output() {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
                let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
                let _ = std::fs::remove_file(&path);
                return Some((output.status.success(), stdout, stderr));
            }
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => panic!("failed to spawn `{runtime}` for the chat purity harness: {e}"),
        }
    }
    let _ = std::fs::remove_file(&path);
    None
}

#[test]
fn long_transcript_stays_incremental_and_scales_linearly() {
    let program = pure_program();
    let Some((success, stdout, stderr)) = run_harness(&program) else {
        eprintln!(
            "skipping long_transcript_stays_incremental_and_scales_linearly: \
             neither `gjs` nor `node` is available to run the JS harness"
        );
        return;
    };
    assert!(
        success && stdout.contains("ALL_OK"),
        "chat purity harness failed\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

#[test]
fn long_transcript_fixture_is_multi_hundred_messages() {
    let fixture = repo_file("tests/fixtures/long_transcript.json");
    let parsed: serde_json::Value =
        serde_json::from_str(&fixture).expect("long_transcript.json should be valid JSON");
    let count = parsed["messages"]
        .as_array()
        .expect("fixture should hold a messages array")
        .len();
    assert!(
        count >= 300,
        "fixture should be multi-hundred messages, got {count}"
    );
}

#[test]
fn transcript_regions_and_large_outputs_are_accessible() {
    let html = repo_file("static/index.html");
    let session_region = html
        .lines()
        .find(|line| line.contains("id=\"session-viewer-body\""))
        .expect("index.html should define #session-viewer-body");
    for needle in [
        "role=\"log\"",
        "aria-live=\"polite\"",
        "aria-label=\"Session conversation\"",
        "tabindex=\"0\"",
    ] {
        assert!(
            session_region.contains(needle),
            "#session-viewer-body should be an accessible transcript region ({needle} missing):\n{session_region}"
        );
    }
    let coordinator_region = html
        .lines()
        .find(|line| line.contains("id=\"coordinator-chat-messages\""))
        .expect("index.html should define #coordinator-chat-messages");
    assert!(coordinator_region.contains("aria-label=\"Coordinator transcript\""));
    assert!(coordinator_region.contains("tabindex=\"0\""));
    assert!(
        html.contains("aria-label=\"Jump to latest message\""),
        "jump-to-latest buttons should have an accessible name"
    );

    let js = app_js();
    for needle in [
        "function highlightCode",
        "function markdownTableHtml",
        "function markdownInline",
        "sv-code-copy",
        "aria-label=\"Copy code\"",
        "function bindTranscriptKeyboard",
        "LARGE_TOOL_OUTPUT_CHARS",
        "sv-tool-output-large",
        "sv-diff-details",
        "function chatPatchDecisions",
        "chatNodeReusable",
        "orderedPrefix",
    ] {
        assert!(
            js.contains(needle),
            "static/app.js should contain {needle:?}"
        );
    }

    let css = repo_file("static/style.css");
    for needle in [
        ".sv-code-block",
        ".sv-code-copy",
        ".sv-code-lang",
        ".sv-code-details",
        ".sv-table",
        ".tok-keyword",
        ".tok-string",
        ".tok-comment",
        ".sv-tool-output-large",
        ".sv-diff-details",
    ] {
        assert!(
            css.contains(needle),
            "static/style.css should style {needle}"
        );
    }
}
