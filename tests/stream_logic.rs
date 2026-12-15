//! Regression test: the pure chat-stream reducer in `static/app.js`.
//!
//! Live chat streaming (the coordinator chat and the card session viewer)
//! is driven by a DOM-free reducer so the decision logic ("apply this
//! event", "duplicate", "gap", "epoch changed") can be tested without a
//! browser. The reducer lives in `static/app.js` between two marker
//! comments:
//!
//! ```text
//! // BEGIN chat-stream-pure
//! ...pure functions...
//! // END chat-stream-pure
//! ```
//!
//! This test extracts that block, appends assertions for the reducer
//! contract and executes the result with `node` (or `gjs`, following the
//! same fallback pattern as `tests/js_syntax.rs`). It fails loudly when
//! the block is missing.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const BEGIN_MARKER: &str = "// BEGIN chat-stream-pure";
const END_MARKER: &str = "// END chat-stream-pure";

fn app_js_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("static/app.js")
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Extract the text between the `chat-stream-pure` marker comments.
fn extract_pure_block(source: &str) -> String {
    let begin = source.find(BEGIN_MARKER).unwrap_or_else(|| {
        panic!(
            "static/app.js is missing the `{BEGIN_MARKER}` marker: the pure chat-stream \
             reducer block must exist in app.js, delimited by `{BEGIN_MARKER}` and \
             `{END_MARKER}`"
        )
    });
    let body_start = begin + BEGIN_MARKER.len();
    let end = source[body_start..].find(END_MARKER).unwrap_or_else(|| {
        panic!(
            "static/app.js has `{BEGIN_MARKER}` but is missing the closing `{END_MARKER}` \
             marker: the pure chat-stream reducer block must exist in app.js, delimited by \
             `{BEGIN_MARKER}` and `{END_MARKER}`"
        )
    });
    source[body_start..body_start + end].to_string()
}

/// A unique harness path under the system temp directory.
fn unique_harness_path() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is before the unix epoch")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "opencode_board_stream_logic_{}_{}.js",
        std::process::id(),
        nanos
    ))
}

#[test]
fn chat_stream_pure_reducer_contract() {
    let path = app_js_path();
    assert!(
        path.is_file(),
        "static/app.js not found at {}",
        path.display()
    );
    let source = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));

    let block = extract_pure_block(&source);
    let harness = format!("{block}\n{HARNESS_JS}\n");
    let harness_path = unique_harness_path();
    std::fs::write(&harness_path, &harness)
        .unwrap_or_else(|e| panic!("failed to write harness {}: {e}", harness_path.display()));

    // Preferred: `node <file>`, like `tests/js_syntax.rs`. Fall back to
    // `gjs <file>` when node is not installed.
    let output = match Command::new("node").arg(&harness_path).output() {
        Ok(output) => output,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            match Command::new("gjs").arg(&harness_path).output() {
                Ok(output) => output,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    eprintln!(
                        "skipping chat_stream_pure_reducer_contract: neither `node` nor `gjs` \
                         found in PATH, so the chat-stream reducer harness cannot be executed"
                    );
                    let _ = std::fs::remove_file(&harness_path);
                    return;
                }
                Err(e) => panic!("failed to spawn `gjs` for the chat-stream reducer harness: {e}"),
            }
        }
        Err(e) => panic!("failed to spawn `node` for the chat-stream reducer harness: {e}"),
    };

    let stdout = lossy(&output.stdout);
    let stderr = lossy(&output.stderr);
    if !output.status.success() || !stdout.contains("STREAM_LOGIC_OK") {
        panic!(
            "chat-stream reducer harness failed (status: {}):\nharness: {}\nstdout:\n{}\nstderr:\n{}",
            output.status,
            harness_path.display(),
            stdout,
            stderr
        );
    }

    let _ = std::fs::remove_file(&harness_path);
}

/// Assertions for the pure reducer contract, appended to the extracted
/// block. Kept DOM-free and compatible with both node and gjs.
const HARNESS_JS: &str = r#"
(function () {
  function assertTrue(value, label) {
    if (!value) {
      throw new Error(label + " expected truthy got " + JSON.stringify(value));
    }
  }

  function assertEq(actual, expected, label) {
    var a = JSON.stringify(actual);
    var e = JSON.stringify(expected);
    if (a !== e) {
      throw new Error(label + " expected " + e + " got " + a);
    }
  }

  function observe(state, event) {
    var result = chatStreamStateObserve(state, event);
    assertTrue(result && typeof result === "object", "observe returns a result object");
    assertTrue(result.state && typeof result.state === "object", "observe returns a state");
    return result;
  }

  // -- init -------------------------------------------------------------
  var state = chatStreamStateInit("e1");
  assertEq(state.epoch, "e1", "init epoch");
  assertEq(state.lastSeq, 0, "init lastSeq");
  assertEq(state.maxSeq, 0, "init maxSeq");
  assertEq(state.versions, {}, "init versions");

  // -- observe: apply / duplicate / gap / resync -------------------------
  var r = observe(state, { epoch: "e1", seq: 1 });
  assertEq(r.kind, "apply", "seq 1 applies");
  assertEq(r.state.lastSeq, 1, "seq 1 advances lastSeq");
  state = r.state;

  r = observe(state, { epoch: "e1", seq: 2 });
  assertEq(r.kind, "apply", "seq 2 applies");
  state = r.state;

  r = observe(state, { epoch: "e1", seq: 2 });
  assertEq(r.kind, "duplicate", "replayed seq 2 is a duplicate");
  state = r.state;

  r = observe(state, { epoch: "e1", seq: 1 });
  assertEq(r.kind, "duplicate", "stale seq 1 is a duplicate");
  state = r.state;

  r = observe(state, { epoch: "e1", seq: 4 });
  assertEq(r.kind, "gap", "seq 4 is a gap");
  assertEq(r.state.lastSeq, 2, "gap does not advance lastSeq");
  state = r.state;

  state = chatStreamStateResync(state, 4);
  assertEq(state.lastSeq, 4, "resync advances lastSeq to maxSeq");

  r = observe(state, { epoch: "e1", seq: 5 });
  assertEq(r.kind, "apply", "seq 5 applies after resync");
  state = r.state;

  // -- out-of-order delivery converges without duplicated parts ---------
  // Mimics the wiring: only "apply" events merge; a gap is left for the
  // resync fetch, and a late event that fills the gap still applies.
  var convState = chatStreamStateInit("e1");
  var convMessages = [];
  function feed(event) {
    var result = chatStreamStateObserve(convState, event);
    convState = result.state;
    if (result.kind === "apply") {
      chatStreamMergePart(convMessages, event, convState);
    }
    return result.kind;
  }
  assertEq(feed({ epoch: "e1", seq: 1, message_id: "m1", part_id: "p1", delta: "a" }), "apply", "out-of-order: seq 1 applies");
  assertEq(feed({ epoch: "e1", seq: 2, message_id: "m1", part_id: "p1", delta: "b" }), "apply", "out-of-order: seq 2 applies");
  assertEq(feed({ epoch: "e1", seq: 4, message_id: "m1", part_id: "p1", delta: "d" }), "gap", "out-of-order: seq 4 arrives before 3 and is a gap");
  assertEq(feed({ epoch: "e1", seq: 3, message_id: "m1", part_id: "p1", delta: "c" }), "apply", "out-of-order: late seq 3 fills the gap and applies");
  assertEq(feed({ epoch: "e1", seq: 4, message_id: "m1", part_id: "p1", delta: "d" }), "apply", "out-of-order: re-delivered seq 4 now applies");
  assertEq(feed({ epoch: "e1", seq: 2, message_id: "m1", part_id: "p1", delta: "b" }), "duplicate", "out-of-order: an old replay is a duplicate");
  assertEq(convMessages.length, 1, "out-of-order delivery creates no duplicate message");
  assertEq(convMessages[0].content.length, 1, "out-of-order delivery creates no duplicate part");
  assertEq(convMessages[0].content[0].text, "abcd", "out-of-order delivery converges to the full text exactly once");

  // -- per-session scoping keeps a new session's seq space fresh ---------
  // The normalizer numbers seq per upstream session, so a new session on
  // the same relay epoch restarts at 1. An unscoped reducer state would
  // classify it as a stale duplicate; scoping by session id applies it.
  var stale = chatStreamStateInit("e1");
  stale = observe(stale, { epoch: "e1", session_id: "s1", seq: 1 }).state;
  stale = observe(stale, { epoch: "e1", session_id: "s1", seq: 2 }).state;
  assertEq(
    observe(stale, { epoch: "e1", session_id: "s2", seq: 1 }).kind,
    "duplicate",
    "an unscoped reducer state treats a new session's seq 1 as a stale duplicate"
  );
  var fresh = chatStreamStateForSession(stale, "s2");
  assertEq(fresh.sessionId, "s2", "the reducer state is scoped to the new session");
  assertEq(
    observe(fresh, { epoch: "e1", session_id: "s2", seq: 1 }).kind,
    "apply",
    "a session-scoped state applies the new session's seq 1"
  );

  // Events without a usable seq are ignored without touching the state.
  var before = JSON.stringify(state);
  r = observe(state, { epoch: "e1" });
  assertEq(r.kind, "ignore", "missing seq is ignored");
  assertEq(JSON.stringify(r.state), before, "ignore leaves state unchanged");
  r = observe(state, { epoch: "e1", seq: 0 });
  assertEq(r.kind, "ignore", "seq 0 is ignored");

  // -- observe: empty epoch adopts the event epoch ----------------------
  var adopted = observe(chatStreamStateInit(""), { epoch: "e9", seq: 3 });
  assertEq(adopted.kind, "apply", "empty epoch adopts the event epoch");
  assertEq(adopted.state.epoch, "e9", "adopted epoch");
  assertEq(adopted.state.lastSeq, 3, "adopted lastSeq");

  // -- observe: epoch switch resets the state ---------------------------
  var epochState = chatStreamStateInit("e1");
  epochState = observe(epochState, { epoch: "e1", seq: 1 }).state;
  epochState = observe(epochState, { epoch: "e1", seq: 2 }).state;
  assertEq(epochState.lastSeq, 2, "epoch switch precondition lastSeq");
  var switched = observe(epochState, { epoch: "e2", seq: 1 });
  assertEq(switched.kind, "epoch", "new epoch is reported as an epoch switch");
  assertEq(switched.state.epoch, "e2", "epoch switch adopts the new epoch");
  assertEq(switched.state.lastSeq, 0, "epoch switch resets lastSeq");

  // -- version comparison ----------------------------------------------
  assertEq(chatStreamCompareVersion("1", "2"), -1, "version 1 < 2");
  assertEq(chatStreamCompareVersion("2", "2"), 0, "version 2 == 2");
  assertEq(chatStreamCompareVersion("x", "x"), 0, "identical non-numeric versions are equal");
  assertEq(chatStreamCompareVersion("x", "y"), null, "incomparable versions are null");

  // -- merge parts ------------------------------------------------------
  var messages = [];
  var mergeState = chatStreamStateInit("e1");

  var changed = chatStreamMergePart(messages, {
    message_id: "m1", part_id: "p1", version: "1",
    part: { id: "p1", type: "text", text: "a" }
  }, mergeState);
  assertTrue(changed, "first text part changes the transcript");
  assertEq(messages.length, 1, "one message");
  assertEq(messages[0].id, "m1", "message id");
  assertEq(messages[0].content.length, 1, "one part");
  assertEq(messages[0].content[0].text, "a", "part text");

  changed = chatStreamMergePart(messages, {
    message_id: "m1", part_id: "p1", version: "1",
    part: { id: "p1", type: "text", text: "ignored" }
  }, mergeState);
  assertEq(changed, false, "same version is rejected");
  assertEq(messages[0].content[0].text, "a", "same version leaves the text unchanged");

  changed = chatStreamMergePart(messages, {
    message_id: "m1", part_id: "p1", version: "0",
    part: { id: "p1", type: "text", text: "older" }
  }, mergeState);
  assertEq(changed, false, "older version is rejected");
  assertEq(messages[0].content[0].text, "a", "older version leaves the text unchanged");

  changed = chatStreamMergePart(messages, {
    message_id: "m1", part_id: "p1", version: "2",
    part: { id: "p1", type: "text", text: "ab" }
  }, mergeState);
  assertTrue(changed, "newer version applies");
  assertEq(messages[0].content[0].text, "ab", "newer version replaces the text");

  changed = chatStreamMergePart(messages, {
    message_id: "m1", part_id: "p2",
    part: { id: "p2", type: "text", text: "b" }
  }, mergeState);
  assertTrue(changed, "second part is appended");
  assertEq(messages[0].content.length, 2, "two parts");

  changed = chatStreamMergePart(messages, {
    message_id: "m1", part_id: "p1", delta: "!"
  }, mergeState);
  assertTrue(changed, "delta applies");
  assertEq(messages[0].content[0].text, "ab!", "delta is appended to the existing text");

  changed = chatStreamMergePart(messages, {
    message_id: "m1", part_id: "p3", delta: "?"
  }, mergeState);
  assertTrue(changed, "delta for an unknown part creates it");
  var p3 = messages[0].content.filter(function (p) { return String(p.id) === "p3"; })[0];
  assertTrue(!!p3, "unknown delta part exists");
  assertEq(p3.text, "?", "unknown delta part text");

  changed = chatStreamMergePart(messages, {
    message_id: "m1", part_id: "p4",
    part: { id: "p4", type: "tool", tool: "bash", state: { status: "running" } }
  }, mergeState);
  assertTrue(changed, "tool part applies");
  var p4 = messages[0].content.filter(function (p) { return String(p.id) === "p4"; })[0];
  assertEq(p4.state.status, "running", "tool part state is kept");

  // -- step labels ------------------------------------------------------
  assertEq(chatStreamStepLabel({ status: "thinking" }), "Thinking…", "thinking label");
  assertEq(chatStreamStepLabel({ status: "responding" }), "Responding…", "responding label");
  assertEq(chatStreamStepLabel({ status: "tool-running", part: { tool: "bash" } }), "Running bash…", "tool running label");
  assertEq(chatStreamStepLabel({ status: "tool-pending", part: { tool: "bash" } }), "Preparing bash…", "tool pending label");
  assertEq(chatStreamStepLabel({ status: "tool-completed", part: { tool: "bash" } }), "bash finished", "tool completed label");
  assertEq(chatStreamStepLabel({ status: "tool-error", part: { name: "bash" } }), "bash failed", "tool error label falls back to name");
  assertEq(chatStreamStepLabel({ status: "waiting-permission" }), "Waiting for permission", "waiting permission label");
  assertEq(chatStreamStepLabel({ status: "waiting-answer" }), "Waiting for your answer", "waiting answer label");
  assertEq(chatStreamStepLabel({ status: "running" }), "Working…", "running label");
  assertEq(chatStreamStepLabel({ status: "idle" }), "", "idle label is empty");
  assertEq(chatStreamStepLabel({ status: "something-else" }), "", "unknown label is empty");

  // -- session matching -------------------------------------------------
  assertTrue(chatStreamMatchesSession({ session_id: "s1" }, "s1"), "matching session id");
  assertTrue(!chatStreamMatchesSession({ session_id: "s1" }, "s2"), "different session id does not match");
  assertTrue(!chatStreamMatchesSession({ session_id: "s1" }, ""), "empty session id does not match");

  // -- stop button ------------------------------------------------------
  assertEq(chatStreamStopDisabled({ sendInFlight: true, running: true }), false, "Stop stays usable while a tool call is running");
  assertEq(chatStreamStopDisabled({ sendInFlight: true, running: false }), true, "Stop is disabled without a running session");
  assertEq(chatStreamStopDisabled({ sendInFlight: false, running: false }), false, "Stop is enabled when idle");

  // -- fallback polling -------------------------------------------------
  var delay = chatStreamFallbackDelayMs();
  assertTrue(typeof delay === "number" && delay >= 20000, "fallback polling delay is at least 20s");

  // -- resync kinds -----------------------------------------------------
  assertTrue(chatStreamResyncKind("gap"), "gap needs a resync");
  assertTrue(chatStreamResyncKind("epoch"), "epoch needs a resync");
  assertEq(chatStreamResyncKind("apply"), false, "apply needs no resync");

  if (typeof print === "function") {
    print("STREAM_LOGIC_OK");
  } else {
    console.log("STREAM_LOGIC_OK");
  }
})();
"#;
