//! RED-phase rendering tests: OpenCode v2 synthetic/system/shell/skill
//! /location-switched notices must render as compact structured rows,
//! not raw uppercase "SYNTHETIC — <BACKGROUND-RESULT ...>" dumps.
//!
//! Real v2 shapes covered (see issue):
//! - synthetic background-result (shell completion): text carries a
//!   <background-result ...> payload; must render as a compact notice
//!   (kind/state/command/description visible) and MUST NOT expose the
//!   raw <background-result tag as a generic uppercase sv-system row.
//! - synthetic background-result (subagent notice): same shape, subagent
//!   kind; rendered as a compact notice with the agent/result summary.
//! - synthetic with empty description/text: omitted entirely (rows.ts
//!   drops synthetic messages with no description).
//! - system instructions update: compact notice row, not a raw dump.
//! - shell message: command + output rendered as structured rows.
//! - skill message: compact notice row naming the skill.
//! - location-switched: compact notice row showing the location.
//!
//! Behavioural tests execute the real `static/app.js` renderers in
//! node/gjs with a minimal DOM stub (same harness as
//! `tests/session_part_types.rs`; skipped only when neither runner
//! exists) and assert on the HTML `sessionMessageElement` produces.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use uuid::Uuid;

const HARNESS_STUB: &str = r##"
globalThis.localStorage = { getItem: () => null, setItem: () => {}, removeItem: () => {} };
function makeEl() {
  const el = { dataset: {}, children: [], className: "", _html: "", hidden: false, style: {},
    classList: { add: () => {}, remove: () => {}, toggle: () => {}, contains: () => false } };
  Object.defineProperty(el, "innerHTML", { get() { return this._html; }, set(v) { this._html = String(v); } });
  Object.defineProperty(el, "outerHTML", { get() { return this._html; } });
  Object.defineProperty(el, "firstElementChild", { get() {
    const c = makeEl(); c._html = el._html;
    const m = el._html.match(/class="([^"]*)"/); c.className = m ? m[1] : "";
    return c;
  }});
  el.addEventListener = () => {}; el.querySelectorAll = () => []; el.querySelector = () => null;
  el.appendChild = () => {}; el.setAttribute = () => {}; el.getAttribute = () => null;
  el.hasAttribute = () => false; el.focus = () => {}; el.click = () => {}; el.remove = () => {};
  return el;
}
globalThis.document = {
  createElement: () => makeEl(), getElementById: () => null,
  querySelector: () => null, querySelectorAll: () => [], addEventListener: () => {},
  body: { classList: { add: () => {}, remove: () => {} }, appendChild: () => {} },
  activeElement: null,
};
globalThis.window = globalThis;
globalThis.fetch = async () => { throw new Error("no fetch in harness"); };
globalThis.WebSocket = function () {};
"##;

const HARNESS_DRIVER: &str = r##"
function __show(label, html) {
  console.log("===SECTION:" + label + "===");
  console.log(html == null ? "" : String(html));
  console.log("===END:" + label + "===");
}
function __try(label, fn) {
  try { __show(label, fn()); } catch (e) { __show(label, "__ERROR__ " + (e && e.message)); }
}
function __msg(label, msg) {
  __try(label, () => sessionMessageHtml(msg, null));
}

// Synthetic: background shell completion (real v2 shape — notice text is
// the <background-result ...> payload that currently leaks verbatim).
__msg("SYNTHETIC_SHELL_DONE", {
  id: "msg_syn_shell",
  type: "synthetic",
  sessionID: "ses_1",
  time: { created: 1700000000000 },
  text: "<background-result kind=\"shell\" id=\"bg_42\" state=\"completed\" command=\"cargo test --test board\">\nexit code 0\n</background-result>"
});

// Synthetic: subagent background result notice.
__msg("SYNTHETIC_SUBAGENT_DONE", {
  id: "msg_syn_sub",
  type: "synthetic",
  sessionID: "ses_1",
  time: { created: 1700000000001 },
  text: "<background-result kind=\"subagent\" id=\"bg_sub_1\" state=\"completed\" agent=\"explore\" description=\"Find parser\">\nparser lives in src/lib.rs\n</background-result>"
});

// Synthetic with empty description/text — must be omitted (no row).
__try("SYNTHETIC_EMPTY", () => {
  const el = sessionMessageElement({
    id: "msg_syn_empty",
    type: "synthetic",
    sessionID: "ses_1",
    time: { created: 1700000000002 },
    text: ""
  }, null);
  return el ? el.outerHTML : "NULL";
});

// System instructions update notice.
__msg("SYSTEM_NOTICE", {
  id: "msg_sys_1",
  type: "system",
  sessionID: "ses_1",
  time: { created: 1700000000003 },
  text: "System instructions updated"
});

// Shell message (command + output).
__msg("SHELL_MESSAGE", {
  id: "msg_shell_1",
  type: "shell",
  sessionID: "ses_1",
  time: { created: 1700000000004 },
  command: "git status --short",
  output: " M static/app.js\n M static/style.css"
});

// Skill notice.
__msg("SKILL_NOTICE", {
  id: "msg_skill_1",
  type: "skill",
  sessionID: "ses_1",
  time: { created: 1700000000005 },
  name: "browser-harness",
  text: "Loaded skill: browser-harness"
});

// Location-switched notice.
__msg("LOCATION_SWITCHED", {
  id: "msg_loc_1",
  type: "location-switched",
  sessionID: "ses_1",
  time: { created: 1700000000006 },
  directory: "/tmp/other-worktree"
});
"##;

fn run_harness_once() -> Option<String> {
    let app_js_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("static/app.js");
    let app_js = std::fs::read_to_string(&app_js_path)
        .unwrap_or_else(|e| panic!("static/app.js should be readable ({e})"));
    let stripped = app_js
        .replace("\nmountChatShells();\n", "\n")
        .replace("\nwireEvents();\n", "\n")
        .replace("\nboot();\n", "\n");
    let script = format!("{HARNESS_STUB}\n{stripped}\n{HARNESS_DRIVER}\n");
    let path: PathBuf = std::env::temp_dir().join(format!(
        "opencode-board-notice-harness-{}.js",
        Uuid::new_v4()
    ));
    std::fs::write(&path, &script).expect("harness script should be writable");

    let run = |program: &str| -> Result<std::process::Output, std::io::Error> {
        Command::new(program).arg(&path).output()
    };
    let result = match run("node") {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            assert!(
                output.status.success(),
                "node harness should run cleanly (status: {}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
                output.status
            );
            Some(format!("{stdout}\n{stderr}"))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => match run("gjs") {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
                let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
                assert!(
                    output.status.success(),
                    "gjs harness should run cleanly (status: {}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
                    output.status
                );
                Some(format!("{stdout}\n{stderr}"))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                eprintln!(
                    "skipping JS notice-render harness: neither `node` nor `gjs` found in PATH"
                );
                None
            }
            Err(e) => panic!("failed to spawn `gjs` for the notice-render harness: {e}"),
        },
        Err(e) => panic!("failed to spawn `node` for the notice-render harness: {e}"),
    };
    let _ = std::fs::remove_file(&path);
    result
}

fn harness_output() -> Option<&'static String> {
    static OUT: OnceLock<Option<String>> = OnceLock::new();
    OUT.get_or_init(run_harness_once).as_ref()
}

fn strip_console_prefix(line: &str) -> &str {
    // gjs prefixes console.log lines with
    // "Gjs-Console-Message: <timestamp>: "; node prints them verbatim.
    const PREFIX: &str = "Gjs-Console-Message: ";
    if let Some(rest) = line.strip_prefix(PREFIX) {
        if let Some(idx) = rest.find(": ") {
            return &rest[idx + 2..];
        }
    }
    line
}

fn section(out: &str, name: &str) -> String {
    let start = format!("===SECTION:{name}===");
    let end = format!("===END:{name}===");
    let start_idx = out
        .find(&start)
        .unwrap_or_else(|| panic!("missing {start} in harness output:\n{out}"));
    let rest = &out[start_idx + start.len()..];
    let end_idx = rest
        .find(&end)
        .unwrap_or_else(|| panic!("missing {end} in harness output:\n{out}"));
    rest[..end_idx]
        .lines()
        .map(strip_console_prefix)
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

fn must_have(out: &str, label: &str, needle: &str) {
    assert!(
        out.contains(needle),
        "{label} should contain {needle:?}.\nActual:\n{out}"
    );
}

fn must_not_have(out: &str, label: &str, needle: &str) {
    assert!(
        !out.contains(needle),
        "{label} must NOT contain {needle:?}.\nActual:\n{out}"
    );
}

#[test]
fn synthetic_shell_background_result_renders_compact_notice_not_raw_xml() {
    let Some(out) = harness_output() else { return };
    let sec = section(out, "SYNTHETIC_SHELL_DONE");
    assert!(
        !sec.is_empty() && sec != "null",
        "synthetic shell notice should render:\n{sec}"
    );
    // Must not leak the raw background-result payload as a generic uppercase sv-system dump.
    must_not_have(&sec, "SYNTHETIC_SHELL_DONE", "<background-result");
    must_not_have(&sec, "SYNTHETIC_SHELL_DONE", "BACKGROUND-RESULT");
    must_not_have(&sec, "SYNTHETIC_SHELL_DONE", "sv-system");
    // Compact structured notice with the meaningful bits.
    must_have(&sec, "SYNTHETIC_SHELL_DONE", "sv-notice");
    must_have(
        &sec,
        "SYNTHETIC_SHELL_DONE",
        "data-notice-kind=\"synthetic\"",
    );
    must_have(&sec, "SYNTHETIC_SHELL_DONE", "cargo test --test board");
    must_have(&sec, "SYNTHETIC_SHELL_DONE", "exit code 0");
}

#[test]
fn synthetic_subagent_background_result_renders_compact_notice() {
    let Some(out) = harness_output() else { return };
    let sec = section(out, "SYNTHETIC_SUBAGENT_DONE");
    assert!(
        !sec.is_empty() && sec != "null",
        "synthetic subagent notice should render:\n{sec}"
    );
    must_not_have(&sec, "SYNTHETIC_SUBAGENT_DONE", "<background-result");
    must_not_have(&sec, "SYNTHETIC_SUBAGENT_DONE", "BACKGROUND-RESULT");
    must_not_have(&sec, "SYNTHETIC_SUBAGENT_DONE", "sv-system");
    must_have(&sec, "SYNTHETIC_SUBAGENT_DONE", "sv-notice");
    must_have(&sec, "SYNTHETIC_SUBAGENT_DONE", "explore");
    must_have(
        &sec,
        "SYNTHETIC_SUBAGENT_DONE",
        "parser lives in src/lib.rs",
    );
}

#[test]
fn synthetic_empty_description_is_omitted() {
    let Some(out) = harness_output() else { return };
    let sec = section(out, "SYNTHETIC_EMPTY");
    // sessionMessageElement should return null for an empty synthetic.
    assert_eq!(
        sec, "NULL",
        "empty synthetic notice should be omitted (null), got:\n{sec}"
    );
}

#[test]
fn system_notice_renders_compact_row() {
    let Some(out) = harness_output() else { return };
    let sec = section(out, "SYSTEM_NOTICE");
    must_not_have(&sec, "SYSTEM_NOTICE", "sv-system");
    must_have(&sec, "SYSTEM_NOTICE", "sv-notice");
    must_have(&sec, "SYSTEM_NOTICE", "data-notice-kind=\"system\"");
    must_have(&sec, "SYSTEM_NOTICE", "System instructions updated");
}

#[test]
fn shell_message_renders_command_and_output_rows() {
    let Some(out) = harness_output() else { return };
    let sec = section(out, "SHELL_MESSAGE");
    must_not_have(&sec, "SHELL_MESSAGE", "sv-system");
    must_have(&sec, "SHELL_MESSAGE", "sv-shell");
    must_have(&sec, "SHELL_MESSAGE", "git status --short");
    must_have(&sec, "SHELL_MESSAGE", "static/app.js");
}

#[test]
fn skill_notice_renders_compact_row() {
    let Some(out) = harness_output() else { return };
    let sec = section(out, "SKILL_NOTICE");
    must_not_have(&sec, "SKILL_NOTICE", "sv-system");
    must_have(&sec, "SKILL_NOTICE", "sv-notice");
    must_have(&sec, "SKILL_NOTICE", "data-notice-kind=\"skill\"");
    must_have(&sec, "SKILL_NOTICE", "browser-harness");
}

#[test]
fn location_switched_renders_compact_row() {
    let Some(out) = harness_output() else { return };
    let sec = section(out, "LOCATION_SWITCHED");
    must_not_have(&sec, "LOCATION_SWITCHED", "sv-system");
    must_have(&sec, "LOCATION_SWITCHED", "sv-notice");
    must_have(
        &sec,
        "LOCATION_SWITCHED",
        "data-notice-kind=\"location-switched\"",
    );
    must_have(&sec, "LOCATION_SWITCHED", "/tmp/other-worktree");
}
