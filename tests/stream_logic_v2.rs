//! OpenCode v2 events in the pure chat-stream reducer (static/app.js).
//!
//! Normalized v2 `session_event`s key text/reasoning parts by
//! `assistantMessageID` + kind/`ordinal` and tool parts by tool id. The
//! reducer must derive those keys when `message_id`/`part_id` are carried
//! in v2 spelling, append text/reasoning deltas, merge tool lifecycle
//! updates without losing name/input/output, and report running/idle and
//! step labels for v2 execution events.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn app_js_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("static/app.js")
}

fn unique_harness_path() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is before the unix epoch")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "opencode_board_stream_logic_v2_{}_{}.js",
        std::process::id(),
        nanos
    ))
}

#[test]
fn chat_stream_pure_reducer_handles_v2_events() {
    let source = std::fs::read_to_string(app_js_path()).expect("static/app.js should read");
    let begin = source
        .find("// BEGIN chat-stream-pure")
        .expect("app.js should contain the chat-stream-pure begin marker");
    let end = source[begin..]
        .find("// END chat-stream-pure")
        .expect("app.js should contain the chat-stream-pure end marker");
    let block = &source[begin..begin + end];
    let harness = format!("{block}\n{HARNESS_JS}\n");
    let harness_path = unique_harness_path();
    std::fs::write(&harness_path, &harness).expect("harness should be written");

    let output = match Command::new("node").arg(&harness_path).output() {
        Ok(output) => output,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            match Command::new("gjs").arg(&harness_path).output() {
                Ok(output) => output,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    eprintln!("skipping: neither node nor gjs found in PATH");
                    let _ = std::fs::remove_file(&harness_path);
                    return;
                }
                Err(e) => panic!("failed to spawn gjs: {e}"),
            }
        }
        Err(e) => panic!("failed to spawn node: {e}"),
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let _ = std::fs::remove_file(&harness_path);
    assert!(
        output.status.success() && stdout.contains("STREAM_LOGIC_V2_OK"),
        "v2 reducer harness failed (status: {}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
}

const HARNESS_JS: &str = r#"
(function () {
  function assertTrue(value, label) {
    if (!value) throw new Error(label + " expected truthy got " + JSON.stringify(value));
  }
  function assertEq(actual, expected, label) {
    var a = JSON.stringify(actual), e = JSON.stringify(expected);
    if (a !== e) throw new Error(label + " expected " + e + " got " + a);
  }
  function partById(msg, id) {
    return msg.content.filter(function (p) { return String(p.id) === id; })[0];
  }

  var messages = [];
  var state = chatStreamStateInit("e1");

  // Text/reasoning keyed by assistantMessageID + kind/ordinal (no part_id).
  assertTrue(chatStreamMergePart(messages, {
    event_type: "session.reasoning.started", assistantMessageID: "m1", ordinal: 0,
    part_type: "reasoning", status: "thinking",
    part: { id: "reasoning-0", type: "reasoning", text: "" }
  }, state), "reasoning started creates a part");
  assertTrue(chatStreamMergePart(messages, {
    event_type: "session.reasoning.delta", assistantMessageID: "m1", ordinal: 0,
    delta: "think ", status: "thinking"
  }, state), "reasoning delta appends via derived key");
  assertTrue(chatStreamMergePart(messages, {
    event_type: "session.reasoning.delta", assistantMessageID: "m1", ordinal: 0,
    delta: "more", status: "thinking"
  }, state), "second reasoning delta appends");
  assertEq(partById(messages[0], "reasoning-0").text, "think more", "reasoning text accumulates");

  assertTrue(chatStreamMergePart(messages, {
    event_type: "session.text.delta", assistantMessageID: "m1", ordinal: 0,
    delta: "Hel", status: "responding"
  }, state), "text delta creates its part");
  assertTrue(chatStreamMergePart(messages, {
    event_type: "session.text.delta", assistantMessageID: "m1", ordinal: 0,
    delta: "lo", status: "responding"
  }, state), "text delta appends");
  assertEq(partById(messages[0], "text-0").text, "Hello", "text accumulates under kind-ordinal key");
  assertEq(messages.length, 1, "all v2 parts land on one assistant message");
  assertEq(messages[0].id, "m1", "message keyed by assistantMessageID");

  // Tool parts keyed by tool id: input fragments, then lifecycle merges
  // that must preserve name and input.
  assertTrue(chatStreamMergePart(messages, {
    event_type: "session.tool.input.started", assistantMessageID: "m1",
    tool_id: "t1", tool_name: "bash", status: "tool-pending",
    part: { id: "t1", type: "tool", tool: "bash", name: "bash", state: { status: "pending", input: "" } }
  }, state), "tool input started creates the tool part");
  assertTrue(chatStreamMergePart(messages, {
    event_type: "session.tool.input.delta", assistantMessageID: "m1",
    tool_id: "t1", delta: "{\"command\":", status: "tool-pending"
  }, state), "tool input delta appends to the tool part");
  assertEq(partById(messages[0], "t1").state.input, "{\"command\":", "tool input fragment kept");
  assertTrue(chatStreamMergePart(messages, {
    message_id: "m1", part_id: "t1", status: "tool-running",
    part: { id: "t1", type: "tool", state: { status: "running", input: { command: "ls" } } }
  }, state), "tool called snapshot applies");
  assertTrue(chatStreamMergePart(messages, {
    message_id: "m1", part_id: "t1", status: "tool-completed",
    part: { id: "t1", type: "tool", state: { status: "completed", output: "ok" } }
  }, state), "tool success snapshot applies");
  var tool = partById(messages[0], "t1");
  assertEq(tool.state.status, "completed", "tool completed state");
  assertEq(tool.state.output, "ok", "tool output applied");
  assertEq(tool.state.input.command, "ls", "tool input preserved across partial snapshots");
  assertEq(tool.tool, "bash", "tool name preserved across partial snapshots");

  // Status labels and running/idle for v2 execution events.
  assertEq(chatStreamStepLabel({ event_type: "session.tool.called", tool_name: "bash" }),
    "Running bash…", "v2 tool called label");
  assertEq(chatStreamStepLabel({ event_type: "session.tool.success", tool_name: "bash" }),
    "bash finished", "v2 tool success label");
  assertEq(chatStreamStepLabel({ event_type: "session.reasoning.delta" }),
    "Thinking…", "v2 reasoning label");
  assertEq(chatStreamStepLabel({ event_type: "session.text.delta" }),
    "Responding…", "v2 text label");
  assertTrue(chatStreamEventRunning({ event_type: "session.step.started" }), "step started is running");
  assertTrue(chatStreamEventRunning({ event_type: "session.tool.progress", tool_id: "t1" }), "tool progress is running");
  assertEq(chatStreamEventRunning({ event_type: "session.execution.succeeded" }), false, "execution succeeded is idle");
  assertEq(chatStreamEventRunning({ event_type: "session.execution.failed", status: "idle" }), false, "execution failed is idle");
  assertEq(chatStreamEventRunning({ event_type: "session.execution.interrupted" }), false, "execution interrupted is idle");
  assertEq(chatStreamEventRunning({ event_type: "session.unknown" }), false, "unknown event without status is not running");
  assertEq(chatStreamEventRunning({}), false, "empty event is not running");

  if (typeof print === "function") print("STREAM_LOGIC_V2_OK");
  else console.log("STREAM_LOGIC_V2_OK");
})();
"#;
