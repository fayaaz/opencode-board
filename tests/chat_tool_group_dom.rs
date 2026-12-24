//! Executable DOM-harness tests for cycle 2 of the chat-parity tool-grouping
//! card: transcript renderer + CSS integration.
//!
//! Loads the REAL `static/app.js` (with the boot/wiring calls stripped) in a
//! stubbed DOM that actually parses emitted HTML into an element tree
//! (`tests/fixtures/chat_tool_group_dom_stub.js`), against the real v2
//! transcript fixture (`tests/fixtures/opencode_v2_chat_transcript.json`), and
//! drives the real `sessionMessageElement`, `sessionToolGroupHtml`,
//! `captureOpenDetails`, `restoreOpenDetails`, `patchChatMessageList` and
//! `rebindChatCopy` under `gjs` (preferred) or `node`.
//!
//! See `tests/fixtures/chat_tool_group_dom_checks.js` for the full pinned
//! renderer contract (group `<details class="sv-tool-group">`,
//! `<summary class="sv-tool-group-header" role="button" aria-label="...">`,
//! `chatToolGroupSummary` TUI text, running/error indicators, `data-group-sig`,
//! rich per-part bodies, streaming TOCTOU, nested open-state preservation, no
//! scroll theft, copy/child-session hooks and long-transcript performance).
//!
//! Missing renderer behaviour is reported by the harness as an explicit
//! `MISSING_BEHAVIOUR` / `ASSERTION FAILED` error in the section output, so
//! these tests fail on the missing feature rather than on a harness bug.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

fn repo_file(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{} should be readable: {e}", path.display()))
}

fn harness_program() -> String {
    let app_js = repo_file("static/app.js")
        .replace("\nmountChatShells();\n", "\n")
        .replace("\nsetupOpenInOpenCodeMenus();\n", "\n")
        .replace("\nwireEvents();\n", "\n")
        .replace("\nboot();\n", "\n");
    let fixture = repo_file("tests/fixtures/opencode_v2_chat_transcript.json");
    let stub = repo_file("tests/fixtures/chat_tool_group_dom_stub.js");
    let checks = repo_file("tests/fixtures/chat_tool_group_dom_checks.js");
    format!(
        "var GLOBAL_SECTION = \"all\";\nconst FIXTURE = {fixture};\n{stub}\n{app_js}\n{checks}\n"
    )
}

fn run_harness_once() -> String {
    let path: PathBuf = std::env::temp_dir().join(format!(
        "opencode-chat-tool-group-dom-{}.js",
        uuid::Uuid::new_v4()
    ));
    std::fs::write(&path, harness_program()).expect("harness program should be writable");
    let mut last_err = String::new();
    let mut output = None;
    for runtime in ["gjs", "node"] {
        match Command::new(runtime).arg(&path).output() {
            Ok(result) => {
                let stdout = String::from_utf8_lossy(&result.stdout).into_owned();
                let stderr = String::from_utf8_lossy(&result.stderr).into_owned();
                output = Some((result.status.success(), stdout, stderr));
                break;
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                last_err.push_str(&format!("{runtime}: {e}; "));
                continue;
            }
            Err(e) => panic!("failed to spawn `{runtime}` for the tool-group DOM harness: {e}"),
        }
    }
    let _ = std::fs::remove_file(&path);
    let (success, stdout, stderr) = output.unwrap_or_else(|| {
        panic!(
            "no JS runtime available to run the chat tool-group DOM harness ({last_err}); \
             gjs or node is required"
        )
    });
    assert!(
        success,
        "tool-group DOM harness process failed\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    stdout
}

static HARNESS_OUTPUT: OnceLock<String> = OnceLock::new();

fn section_output(label: &str) -> String {
    let output = HARNESS_OUTPUT.get_or_init(run_harness_once);
    let start_marker = format!("===SECTION:{label}===");
    let start = output
        .find(&start_marker)
        .unwrap_or_else(|| panic!("harness output should contain section {label}, got:\n{output}"));
    let rest = &output[start + start_marker.len()..];
    let end = rest
        .find("===END:")
        .unwrap_or_else(|| panic!("harness output should close section {label}, got:\n{rest}"));
    let body = rest[..end].trim().to_owned();
    assert!(
        !body.contains("__ERROR__"),
        "tool-group DOM section {label} failed for a missing-behaviour or assertion reason:\n{body}"
    );
    body
}

#[test]
fn tool_group_summary_and_status_indicators_render() {
    let body = section_output("summary_and_indicators");
    assert!(
        body.contains("OK: summary text"),
        "summary_and_indicators section did not pass its checks: {body}"
    );
}

#[test]
fn tool_group_body_preserves_rich_tool_rendering_and_copy() {
    let body = section_output("rich_bodies");
    assert!(
        body.contains("OK: diff, input, output"),
        "rich_bodies section did not pass its checks: {body}"
    );
}

#[test]
fn tool_group_streaming_status_updates_signature_and_summary_live() {
    let body = section_output("streaming_toctou");
    assert!(
        body.contains("OK: streaming status change"),
        "streaming_toctou section did not pass its checks: {body}"
    );
}

#[test]
fn assistant_message_groups_across_steps_and_breaks_on_text_reasoning() {
    let body = section_output("grouping_across_steps");
    assert!(
        body.contains("OK: tools group across step boundaries"),
        "grouping_across_steps section did not pass its checks: {body}"
    );
}

#[test]
fn tool_group_preserves_nested_open_details_and_no_scroll_theft() {
    let body = section_output("open_state_no_scroll_theft");
    assert!(
        body.contains("OK: nested details open state"),
        "open_state_no_scroll_theft section did not pass its checks: {body}"
    );
}

#[test]
fn tool_group_a11y_summary_role_and_copy_child_hooks() {
    let body = section_output("a11y_copy_and_child_session_hooks");
    assert!(
        body.contains("OK: role/aria-label"),
        "a11y_copy_and_child_session_hooks section did not pass its checks: {body}"
    );
}

#[test]
fn tool_group_long_tool_run_performance_is_linear() {
    let body = section_output("perf_long_tool_run");
    assert!(
        body.contains("OK: 400 groups"),
        "perf_long_tool_run section did not pass its checks: {body}"
    );
}
