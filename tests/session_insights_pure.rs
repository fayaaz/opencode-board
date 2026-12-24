//! Session insights pure helpers in `static/app.js`.
//!
//! The board chat UI (coordinator chat + card-session tabs sharing
//! `#chat-shell-template`) gains OpenCode-TUI-style session insights:
//! context usage (used / limit (%) only when model-limit data exists,
//! otherwise tokens used without fabricating a limit) and a token breakdown
//! (Steps, Input, Output, Reasoning, Cache Read, Cache Rate, Total,
//! Est. Cost, TPS, TTFT, Run Time) computed from upstream session-info
//! tokens/cost/time and transcript message stats where available.
//!
//! The DOM-free decision helpers live between two marker comments in
//! `static/app.js`:
//!
//! ```text
//! // BEGIN session-insights-pure
//! ...pure functions...
//! // END session-insights-pure
//! ```
//!
//! This test extracts that block, appends assertions and executes the result
//! with `node` (falling back to `gjs` like `tests/js_syntax.rs`). It fails
//! loudly when the block is missing.
//!
//! Data-input audit (read-only, no backend change needed):
//! - Session-info cost/tokens/time/model passthrough:
//!   `normalize_session_info` (src/lib.rs:30493) passes `cost` (30563),
//!   `tokens` (30564), `time` (30565) and `model`/`provider_id`/`model_id`
//!   (30518-30562) through additively. Routes:
//!   `GET /api/sessions/{sessionID}/info` and `GET /api/cards/{id}/session-info`
//!   (src/lib.rs:33244-33245).
//! - Per-message tokens/cost/time: transcript messages are proxied unchanged
//!   (`child_session_transcript` src/lib.rs:16649, `card_session_passthrough`
//!   src/lib.rs:16621). The frontend already reads `msg.tokens`, `msg.cost`,
//!   `msg.time.created/completed` in `sessionUsageLabel` (static/app.js:11089)
//!   and `sessionTokenUsageLabel` (static/app.js:11493).
//! - Model context limit: `GET /api/projects/{id}/opencode/models` is a pure
//!   passthrough of upstream `GET /api/model` (src/lib.rs:8603) and
//!   `GET /api/projects/{id}/opencode/providers` of `GET /api/provider`
//!   (src/lib.rs:8611). Raw arrays are stored in `allModels`/`allProviders`
//!   (static/app.js:14180) with no field stripping; upstream V2 models carry
//!   `limit.context`, matchable client-side via session-info
//!   `provider_id`/`model_id`. No genuine gap.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const BEGIN_MARKER: &str = "// BEGIN session-insights-pure";
const END_MARKER: &str = "// END session-insights-pure";

fn app_js_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("static/app.js")
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn extract_pure_block(source: &str) -> String {
    let begin = source.find(BEGIN_MARKER).unwrap_or_else(|| {
        panic!(
            "static/app.js is missing the `{BEGIN_MARKER}` marker: the pure session-insights \
             block must exist in app.js, delimited by `{BEGIN_MARKER}` and `{END_MARKER}`"
        )
    });
    let body_start = begin + BEGIN_MARKER.len();
    let end = source[body_start..].find(END_MARKER).unwrap_or_else(|| {
        panic!(
            "static/app.js has `{BEGIN_MARKER}` but is missing the closing `{END_MARKER}` \
             marker"
        )
    });
    source[body_start..body_start + end].to_string()
}

fn unique_harness_path() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is before the unix epoch")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "opencode_board_session_insights_pure_{}_{}.js",
        std::process::id(),
        nanos
    ))
}

#[test]
fn session_insights_pure_helpers_contract() {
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

    let output = match Command::new("node").arg(&harness_path).output() {
        Ok(output) => output,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            match Command::new("gjs").arg(&harness_path).output() {
                Ok(output) => output,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    eprintln!(
                        "skipping session_insights_pure_helpers_contract: neither `node` nor `gjs` \
                         found in PATH"
                    );
                    let _ = std::fs::remove_file(&harness_path);
                    return;
                }
                Err(e) => panic!("failed to spawn `gjs` for the session-insights harness: {e}"),
            }
        }
        Err(e) => panic!("failed to spawn `node` for the session-insights harness: {e}"),
    };

    let stdout = lossy(&output.stdout);
    let stderr = lossy(&output.stderr);
    if !output.status.success() || !stdout.contains("SESSION_INSIGHTS_PURE_OK") {
        panic!(
            "session-insights harness failed (status: {}):\nharness: {}\nstdout:\n{}\nstderr:\n{}",
            output.status,
            harness_path.display(),
            stdout,
            stderr
        );
    }
    let _ = std::fs::remove_file(&harness_path);
}

const HARNESS_JS: &str = r#"
(function () {
  function assertEq(actual, expected, label) {
    var a = JSON.stringify(actual);
    var e = JSON.stringify(expected);
    if (a !== e) throw new Error(label + " expected " + e + " got " + a);
  }
  function assertTrue(value, label) {
    if (!value) throw new Error(label + " expected truthy got " + JSON.stringify(value));
  }
  function assertNoBadNumbers(value, label) {
    var s = JSON.stringify(value);
    if (s.indexOf("NaN") !== -1 || s.indexOf("Infinity") !== -1 || s.indexOf("undefined") !== -1) {
      throw new Error(label + " contains NaN/Infinity/undefined: " + s);
    }
  }
  function rowMap(rows) {
    var m = {};
    for (var i = 0; i < rows.length; i++) m[rows[i].label] = rows[i].value;
    return m;
  }

  // --- formatting helpers ------------------------------------------------
  assertEq(sessionInsightsCount(62400), "62.4k", "count 62400");
  assertEq(sessionInsightsCount(1500000), "1.5M", "count 1.5M");
  assertEq(sessionInsightsCount(999), "999", "count 999");
  assertEq(sessionInsightsCount(1000), "1k", "count 1000");
  assertEq(sessionInsightsCount(0), "0", "count 0");
  assertEq(sessionInsightsCount(null), "", "count null");
  assertEq(sessionInsightsCount(undefined), "", "count undefined");
  assertEq(sessionInsightsCount(NaN), "", "count NaN");

  assertEq(sessionInsightsCurrency(0.42), "$0.42", "currency 0.42");
  assertEq(sessionInsightsCurrency(0), "$0", "currency 0");
  assertEq(sessionInsightsCurrency(12.5), "$12.50", "currency 12.5");
  assertEq(sessionInsightsCurrency(0.00423), "$0.0042", "currency 0.00423");
  assertEq(sessionInsightsCurrency(null), "", "currency null");
  assertEq(sessionInsightsCurrency(NaN), "", "currency NaN");

  assertEq(sessionInsightsDuration(191), "3m 11s", "duration 191s");
  assertEq(sessionInsightsDuration(59), "59s", "duration 59s");
  assertEq(sessionInsightsDuration(60), "1m 0s", "duration 60s");
  assertEq(sessionInsightsDuration(3600), "1h 0m 0s", "duration 3600s");
  assertEq(sessionInsightsDuration(0), "0s", "duration 0s");
  assertEq(sessionInsightsDuration(null), "", "duration null");
  assertEq(sessionInsightsDuration(NaN), "", "duration NaN");

  assertEq(sessionInsightsRate(62.4), "62.4 tok/s", "rate 62.4");
  assertEq(sessionInsightsRate(0), "0 tok/s", "rate 0");
  assertEq(sessionInsightsRate(200), "200 tok/s", "rate 200");
  assertEq(sessionInsightsRate(null), "", "rate null");
  assertEq(sessionInsightsRate(NaN), "", "rate NaN");

  assertEq(sessionInsightsPercent(0.624), "62.4%", "percent 0.624");
  assertEq(sessionInsightsPercent(1), "100%", "percent 1");
  assertEq(sessionInsightsPercent(0), "0%", "percent 0");
  assertEq(sessionInsightsPercent(null), "", "percent null");
  assertEq(sessionInsightsPercent(NaN), "", "percent NaN");

  // --- sessionInsightsModel: (a) full token/cost/time variant -------------
  var fullInfo = {
    id: "ses_1",
    title: "Fix the thing",
    agent: "build",
    model: { id: "claude-sonnet-4", providerID: "anthropic", variant: "high" },
    provider_id: "anthropic",
    model_id: "claude-sonnet-4",
    cost: 0.42,
    tokens: {
      input: 62400,
      output: 12800,
      reasoning: 3200,
      cache: { read: 48000, write: 6000 },
      total: 132400
    },
    time: { created: 1700000000000, completed: 1700000191000 }
  };
  var fullMessages = [
    { role: "user", time: { created: 1700000000000 } },
    {
      role: "assistant",
      tokens: { input: 30000, output: 6000, reasoning: 1500, cache: { read: 20000, write: 3000 } },
      cost: 0.21,
      time: { created: 1700000001000, completed: 1700000095000 }
    },
    {
      role: "assistant",
      tokens: { input: 32400, output: 6800, reasoning: 1700, cache: { read: 28000, write: 3000 } },
      cost: 0.21,
      time: { created: 1700000096000, completed: 1700000191000 }
    }
  ];
  var full = sessionInsightsModel(fullInfo, fullMessages, 200000);
  assertTrue(full && typeof full === "object", "full result is object");
  assertTrue(typeof full.title === "string" && full.title.length > 0, "full title non-empty");
  assertTrue(full.context && typeof full.context === "object", "full context object");
  assertEq(full.context.used, 132400, "full context used");
  assertEq(full.context.limit, 200000, "full context limit");
  assertTrue(typeof full.context.percent === "number", "full context percent is number");
  assertTrue(full.context.percent > 66 && full.context.percent < 67, "full context percent ~66.2");
  assertTrue(Array.isArray(full.rows), "full rows is array");
  var fullRows = rowMap(full.rows);
  assertTrue("Steps" in fullRows, "full has Steps row");
  assertTrue("Input" in fullRows, "full has Input row");
  assertTrue("Output" in fullRows, "full has Output row");
  assertTrue("Reasoning" in fullRows, "full has Reasoning row");
  assertTrue("Cache Read" in fullRows, "full has Cache Read row");
  assertTrue("Cache Rate" in fullRows, "full has Cache Rate row");
  assertTrue("Total" in fullRows, "full has Total row");
  assertTrue("Est. Cost" in fullRows, "full has Est. Cost row");
  assertTrue("TPS" in fullRows, "full has TPS row");
  assertTrue("TTFT" in fullRows, "full has TTFT row");
  assertTrue("Run Time" in fullRows, "full has Run Time row");
  assertEq(fullRows["Input"], "62.4k", "full Input formatted");
  assertEq(fullRows["Output"], "12.8k", "full Output formatted");
  assertEq(fullRows["Est. Cost"], "$0.42", "full Est. Cost formatted");
  assertEq(fullRows["Run Time"], "3m 11s", "full Run Time formatted");
  assertNoBadNumbers(full, "full result");

  // --- (b) partial data: some fields missing -> rows omitted, no NaN ------
  var partialInfo = {
    id: "ses_2",
    title: "Partial",
    cost: 0.1,
    tokens: { input: 5000, output: 1000 },
    time: { created: 1700000000000, completed: 1700000060000 }
  };
  var partial = sessionInsightsModel(partialInfo, [], 200000);
  assertTrue(partial && typeof partial === "object", "partial result is object");
  var partialRows = rowMap(partial.rows);
  assertTrue("Input" in partialRows, "partial has Input row");
  assertTrue("Output" in partialRows, "partial has Output row");
  assertTrue(!("Reasoning" in partialRows), "partial omits Reasoning row");
  assertTrue(!("Cache Read" in partialRows), "partial omits Cache Read row");
  assertTrue(!("Cache Rate" in partialRows), "partial omits Cache Rate row");
  assertTrue("Est. Cost" in partialRows, "partial has Est. Cost row");
  assertTrue("Run Time" in partialRows, "partial has Run Time row");
  assertTrue(!("TTFT" in partialRows), "partial omits TTFT row (no per-message data)");
  assertNoBadNumbers(partial, "partial result");

  // --- (c) empty messages array -------------------------------------------
  var emptyMsgs = sessionInsightsModel(fullInfo, [], 200000);
  assertTrue(emptyMsgs && typeof emptyMsgs === "object", "empty-msgs result is object");
  assertTrue(Array.isArray(emptyMsgs.rows), "empty-msgs rows is array");
  assertNoBadNumbers(emptyMsgs, "empty-msgs result");

  // --- (d) missing model limit -> context shows used, no limit/percent ----
  var noLimit = sessionInsightsModel(fullInfo, fullMessages, null);
  assertTrue(noLimit.context && typeof noLimit.context === "object", "no-limit context object");
  assertEq(noLimit.context.used, 132400, "no-limit context used");
  assertTrue(
    noLimit.context.limit === null || noLimit.context.limit === undefined,
    "no-limit context limit is null/undefined"
  );
  assertTrue(
    noLimit.context.percent === null || noLimit.context.percent === undefined,
    "no-limit context percent is null/undefined"
  );
  assertNoBadNumbers(noLimit, "no-limit result");

  var noLimitEither = sessionInsightsModel(fullInfo, fullMessages, undefined);
  assertTrue(
    noLimitEither.context.limit === null || noLimitEither.context.limit === undefined,
    "undefined-limit context limit is null/undefined"
  );
  assertNoBadNumbers(noLimitEither, "undefined-limit result");

  // --- (e) cache read/write variants incl. cache rate ----------------------
  var cacheInfo = {
    id: "ses_3",
    tokens: { input: 10000, output: 2000, cache: { read: 8000, write: 1000 } },
    cost: 0.05,
    time: { created: 1700000000000, completed: 1700000030000 }
  };
  var cacheFull = sessionInsightsModel(cacheInfo, [], 100000);
  var cacheFullRows = rowMap(cacheFull.rows);
  assertTrue("Cache Read" in cacheFullRows, "cache: has Cache Read row");
  assertTrue("Cache Rate" in cacheFullRows, "cache: has Cache Rate row");
  assertNoBadNumbers(cacheFull, "cache full result");

  // cache read only, no write
  var cacheReadOnly = sessionInsightsModel(
    { id: "ses_4", tokens: { input: 10000, output: 2000, cache: { read: 8000 } }, cost: 0.05 },
    [],
    100000
  );
  var cacheReadOnlyRows = rowMap(cacheReadOnly.rows);
  assertTrue("Cache Read" in cacheReadOnlyRows, "cache-read-only: has Cache Read row");
  assertNoBadNumbers(cacheReadOnly, "cache-read-only result");

  // no cache at all
  var noCache = sessionInsightsModel(
    { id: "ses_5", tokens: { input: 10000, output: 2000 }, cost: 0.05 },
    [],
    100000
  );
  var noCacheRows = rowMap(noCache.rows);
  assertTrue(!("Cache Read" in noCacheRows), "no-cache: omits Cache Read row");
  assertTrue(!("Cache Rate" in noCacheRows), "no-cache: omits Cache Rate row");
  assertNoBadNumbers(noCache, "no-cache result");

  // --- turnFooterParts: (f) interrupted and errored turns ------------------
  var normalTurn = turnFooterParts({
    role: "assistant",
    agent: "build",
    model: { id: "claude-sonnet-4", providerID: "anthropic" },
    tokens: { input: 30000, output: 6000 },
    cost: 0.21,
    time: { created: 1700000001000, completed: 1700000095000 }
  });
  assertTrue(normalTurn && typeof normalTurn === "object", "normal turn result object");
  assertNoBadNumbers(normalTurn, "normal turn");

  var interruptedTurn = turnFooterParts({
    role: "assistant",
    agent: "build",
    interrupted: true,
    tokens: { input: 30000, output: 6000 },
    time: { created: 1700000001000, completed: 1700000095000 }
  });
  assertTrue(interruptedTurn && typeof interruptedTurn === "object", "interrupted turn object");
  var interruptedStr = JSON.stringify(interruptedTurn);
  assertTrue(
    interruptedStr.toLowerCase().indexOf("interrupt") !== -1,
    "interrupted turn mentions interrupt: " + interruptedStr
  );
  assertNoBadNumbers(interruptedTurn, "interrupted turn");

  var erroredTurn = turnFooterParts({
    role: "assistant",
    agent: "build",
    error: { name: "APIError", message: "rate limited" },
    tokens: { input: 30000, output: 0 },
    time: { created: 1700000001000, completed: 1700000095000 }
  });
  assertTrue(erroredTurn && typeof erroredTurn === "object", "errored turn object");
  var erroredStr = JSON.stringify(erroredTurn);
  assertTrue(
    erroredStr.toLowerCase().indexOf("error") !== -1 ||
    erroredStr.toLowerCase().indexOf("fail") !== -1,
    "errored turn mentions error/fail: " + erroredStr
  );
  assertNoBadNumbers(erroredTurn, "errored turn");

  var finishErrorTurn = turnFooterParts({
    role: "assistant",
    agent: "build",
    finish: "error",
    tokens: { input: 1000, output: 0 },
    time: { created: 1700000001000, completed: 1700000006000 }
  });
  assertTrue(
    JSON.stringify(finishErrorTurn).toLowerCase().indexOf("error") !== -1,
    "finish:error turn mentions error: " + JSON.stringify(finishErrorTurn)
  );
  assertNoBadNumbers(finishErrorTurn, "finish:error turn");

  var finishInterruptedTurn = turnFooterParts({
    role: "assistant",
    agent: "build",
    finish: "interrupted",
    tokens: { input: 1000, output: 0 },
    time: { created: 1700000001000, completed: 1700000006000 }
  });
  assertTrue(
    JSON.stringify(finishInterruptedTurn).toLowerCase().indexOf("interrupt") !== -1,
    "finish:interrupted turn mentions interrupt: " + JSON.stringify(finishInterruptedTurn)
  );
  assertNoBadNumbers(finishInterruptedTurn, "finish:interrupted turn");

  // --- (g) a turn with only some fields -> footer omits the rest ----------
  var sparseTurn = turnFooterParts({
    role: "assistant",
    tokens: { input: 1000, output: 500 }
  });
  assertTrue(sparseTurn && typeof sparseTurn === "object", "sparse turn object");
  assertNoBadNumbers(sparseTurn, "sparse turn");

  var emptyTurn = turnFooterParts({ role: "assistant" });
  assertTrue(emptyTurn && typeof emptyTurn === "object", "empty turn object");
  assertNoBadNumbers(emptyTurn, "empty turn");

  var nullTurn = turnFooterParts(null);
  assertTrue(nullTurn && typeof nullTurn === "object", "null turn object");
  assertNoBadNumbers(nullTurn, "null turn");

  if (typeof print === "function") {
    print("SESSION_INSIGHTS_PURE_OK");
  } else {
    console.log("SESSION_INSIGHTS_PURE_OK");
  }
})();
"#;
