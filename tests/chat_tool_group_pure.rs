//! RED-phase tests for the DOM-free chat tool-group pure helper (cycle 1 of
//! the chat-parity tool-grouping card: consecutive tool runs collapse into
//! OpenCode TUI-style grouped summaries).
//!
//! The helper must live in "static/app.js" inside a NEW marked pure region:
//!
//!     // chat-pure:toolgroup:start
//!     ...pure functions...
//!     // chat-pure:toolgroup:end
//!
//! following the existing marker convention ("// chat-pure:patch:start" at
//! static/app.js:650, "// chat-pure:markdown:start" at :10527,
//! "// chat-pure:files:start" at :11273). The region must be self-contained
//! and DOM-free: the harness below extracts ONLY the marked region and runs
//! it under gjs (preferred) or node with no shims, so any reference to
//! document, window or helpers defined outside the region fails there.
//!
//! Pinned contract (stable names for the GREEN phase; the full rule set is
//! documented at the top of tests/fixtures/chat_tool_group_checks.js):
//! - chatToolCategory(name) -> "commands" | "reads" | "edits" | "tools"
//! - chatToolGroupItems(parts) -> ordered items:
//!   {kind:"group", parts:[...]} | {kind:"part", part:<original>}
//! - chatToolGroupSummary(group) -> {counts:{commands,reads,edits,tools},
//!   total, running, errors, completed, text}
//! - chatToolGroupSignature(group) -> stable string for patchChatMessageList
//!
//! These tests are RED today: static/app.js has no chat-pure:toolgroup
//! region yet, so the static test fails on the missing marker and each
//! harness test panics while extracting it. Do not weaken them to pass;
//! the GREEN phase adds the region.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;

const START_MARKER: &str = "// chat-pure:toolgroup:start";
const END_MARKER: &str = "// chat-pure:toolgroup:end";

fn repo_file(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{} should be readable: {e}", path.display()))
}

fn app_js() -> String {
    repo_file("static/app.js")
}

/// Slice out the code between two marker comments (exclusive of the markers),
/// mirroring tests/chat_transcript_perf.rs.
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

fn toolgroup_region() -> String {
    pure_region(&app_js(), START_MARKER, END_MARKER)
}

/// Run the harness under gjs (preferred) or node. Returns None when neither
/// runtime exists, mirroring run_harness in tests/chat_transcript_perf.rs.
fn run_harness(program: &str) -> Option<(bool, String, String)> {
    let path: PathBuf = std::env::temp_dir().join(format!(
        "opencode-chat-toolgroup-{}-{}.js",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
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
            Err(e) => panic!("failed to spawn the JS runtime for the tool-group harness: {e}"),
        }
    }
    let _ = std::fs::remove_file(&path);
    None
}

/// Build the executable program: section selector + the real v2 transcript
/// fixture + the extracted pure region + the checks file.
fn harness_program(section: &str) -> String {
    let region = toolgroup_region();
    let checks = repo_file("tests/fixtures/chat_tool_group_checks.js");
    let fixture = repo_file("tests/fixtures/opencode_v2_chat_transcript.json");
    format!(
        "var GLOBAL_SECTION = {section:?};\nconst FIXTURE = {fixture};\n{region}\n{checks}\n"
    )
}

fn run_section(section: &str, test: &str) {
    let program = harness_program(section);
    let Some((success, stdout, stderr)) = run_harness(&program) else {
        eprintln!("skipping {test}: neither gjs nor node is available to run the JS harness");
        return;
    };
    assert!(
        success && stdout.contains("ALL_OK"),
        "tool-group {section} harness failed\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

#[test]
fn toolgroup_pure_region_exists_and_is_dom_free() {
    let js = app_js();
    assert!(
        js.contains(START_MARKER),
        "static/app.js should contain the marker {START_MARKER:?} (the new pure region for the chat tool-group helper)"
    );
    assert!(
        js.contains(END_MARKER),
        "static/app.js should contain the marker {END_MARKER:?}"
    );
    let region = toolgroup_region();
    assert!(
        !region.trim().is_empty(),
        "the chat-pure:toolgroup region should not be empty"
    );
    for needle in [
        "function chatToolCategory",
        "function chatToolGroupItems",
        "function chatToolGroupSummary",
        "function chatToolGroupSignature",
    ] {
        assert!(
            region.contains(needle),
            "the chat-pure:toolgroup region should define {needle:?} but it is missing; region: {region}"
        );
    }
    for forbidden in [
        "document.",
        "window.",
        "localStorage",
        "escapeHtml(",
        "markdownLite(",
    ] {
        assert!(
            !region.contains(forbidden),
            "the chat-pure:toolgroup region must be DOM-free and self-contained (found {forbidden:?}); region: {region}"
        );
    }
}

#[test]
fn toolgroup_classifier_contract() {
    run_section("classifier", "toolgroup_classifier_contract");
}

#[test]
fn toolgroup_grouping_contract() {
    run_section("grouping", "toolgroup_grouping_contract");
}

#[test]
fn toolgroup_summary_contract() {
    run_section("summary", "toolgroup_summary_contract");
}

#[test]
fn toolgroup_signature_contract() {
    run_section("signature", "toolgroup_signature_contract");
}
