//! Board card sorting by field (feature request: allow sorting by columns).
//!
//! Contract pinned by these tests:
//! - Static UI (`/`, `/app.js`, `/style.css`) exposes sort controls: a
//!   field `<select id="board-sort-field">`, a direction toggle, a clear-sort
//!   button and a status indicator showing the active sort; column headers
//!   carry a sort indicator. The JS wiring must keep the existing
//!   drag/filter safety (`announceAndClearFiltersBeforeDrag`,
//!   `filterBoardCards`) intact.
//! - The DOM-free sorting logic lives in `static/app.js` between
//!   `// BEGIN board-sort-pure` and `// END board-sort-pure` and is tested by
//!   extracting that block and running assertions under `node`/`gjs`
//!   (following `tests/stream_logic.rs`), with `globalThis.localStorage`
//!   stubbed by an in-memory map. Sort fields: manual (`""`), `priority`,
//!   `title`, `ticket_key`, `created_at`, `updated_at`, `agent`, `model`,
//!   `position`. Missing/empty values always sort last in both directions;
//!   ties are stable; the default (manual) order is unchanged.

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};
use tower::ServiceExt;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// In-process app harness (mirroring tests/board_now_strip.rs)
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-board-sorting-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

async fn test_app() -> Router {
    let config = Config::for_test(&temp_database_url());
    build_app(config).await.expect("build_app should succeed")
}

/// GET without any auth cookie.
async fn get_text(app: Router, uri: &str) -> (StatusCode, HeaderMap, String) {
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("request should build");
    let response = app.oneshot(request).await.expect("service should respond");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body should be readable")
        .to_bytes()
        .to_vec();
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

fn assert_contains_all(context: &str, body: &str, needles: &[&str]) {
    let missing: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| !body.contains(needle))
        .collect();
    assert!(
        missing.is_empty(),
        "{context} should contain all substrings; missing: {missing:?}"
    );
}

// ---------------------------------------------------------------------------
// Static UI contract
// ---------------------------------------------------------------------------

#[tokio::test]
async fn index_html_has_board_sort_controls() {
    let app = test_app().await;
    let (status, _headers, body) = get_text(app, "/").await;
    assert_eq!(status, StatusCode::OK, "GET / body: {body}");
    assert_contains_all(
        "GET /",
        &body,
        &[
            // Field select with its accessible label.
            "id=\"board-sort-field\"",
            "aria-label=\"Sort board cards by field\"",
            // Option values: manual/default plus every sortable field.
            "value=\"\"",
            "value=\"priority\"",
            "value=\"title\"",
            "value=\"ticket_key\"",
            "value=\"created_at\"",
            "value=\"updated_at\"",
            "value=\"agent\"",
            "value=\"model\"",
            "value=\"position\"",
            // Direction toggle, clear-sort button, active-sort indicator.
            "id=\"board-sort-direction-btn\"",
            "id=\"board-sort-reset-btn\"",
            "id=\"board-sort-status\"",
            "role=\"status\"",
        ],
    );
}

#[tokio::test]
async fn app_js_has_board_sort_wiring() {
    let app = test_app().await;
    let (status, _headers, body) = get_text(app, "/app.js").await;
    assert_eq!(status, StatusCode::OK, "GET /app.js body: {body}");
    assert_contains_all(
        "GET /app.js",
        &body,
        &[
            // Pure-logic block markers.
            "// BEGIN board-sort-pure",
            "// END board-sort-pure",
            // Persistence storage key.
            "BOARD_SORT_STORAGE_KEY",
            "\"opencode-board-board-sort\"",
            // Pure helpers.
            "normalizeBoardSortSelection",
            "boardSortPreferenceKey",
            "loadBoardSortPreference",
            "saveBoardSortPreference",
            "clearBoardSortPreference",
            "sortBoardCards",
            "compareBoardCards",
            // DOM wiring.
            "applyCardSort",
            "renderBoardSortControls",
            "setBoardSort",
            "clearBoardSort",
            "localStorage",
            // Column-header sort indication.
            "column-sort-indicator",
            "data-sort-field",
            "data-sort-direction",
            // Control ids looked up from JS.
            "\"board-sort-field\"",
            "\"board-sort-direction-btn\"",
            "\"board-sort-reset-btn\"",
            // Existing drag/filter safety must remain present.
            "announceAndClearFiltersBeforeDrag",
            "filterBoardCards",
        ],
    );
    // Definition plus a call site in the board render path => at least twice.
    let count = body.matches("applyCardSort(").count();
    assert!(
        count >= 2,
        "GET /app.js should contain \"applyCardSort(\" at least twice \
         (definition + call site in renderBoard); found {count} occurrence(s)"
    );
}

#[tokio::test]
async fn css_has_board_sort_styles() {
    let app = test_app().await;
    let (status, _headers, body) = get_text(app, "/style.css").await;
    assert_eq!(status, StatusCode::OK, "GET /style.css body: {body}");
    assert_contains_all(
        "GET /style.css",
        &body,
        &[
            "#board-sort-field",
            ".board-sort-direction-btn",
            "#board-sort-status",
            ".column-sort-indicator",
        ],
    );
}

// ---------------------------------------------------------------------------
// Behavioral contract for the pure board-sort block (tests/stream_logic.rs
// pattern: extract the marked block, append a DOM-free harness, run it with
// node, falling back to gjs; only skip when neither is available).
// ---------------------------------------------------------------------------

const BEGIN_MARKER: &str = "// BEGIN board-sort-pure";
const END_MARKER: &str = "// END board-sort-pure";

fn app_js_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("static/app.js")
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Extract the text between the `board-sort-pure` marker comments.
fn extract_pure_block(source: &str) -> String {
    let begin = source.find(BEGIN_MARKER).unwrap_or_else(|| {
        panic!(
            "static/app.js is missing the `{BEGIN_MARKER}` marker: the pure board-sort \
             logic block must exist in app.js, delimited by `{BEGIN_MARKER}` and \
             `{END_MARKER}`"
        )
    });
    let body_start = begin + BEGIN_MARKER.len();
    let end = source[body_start..].find(END_MARKER).unwrap_or_else(|| {
        panic!(
            "static/app.js has `{BEGIN_MARKER}` but is missing the closing `{END_MARKER}` \
             marker: the pure board-sort logic block must exist in app.js, delimited by \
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
        "opencode_board_board_sorting_{}_{}.js",
        std::process::id(),
        nanos
    ))
}

#[test]
fn board_sort_pure_logic_contract() {
    let path = app_js_path();
    assert!(
        path.is_file(),
        "static/app.js not found at {}",
        path.display()
    );
    let source = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));

    let block = extract_pure_block(&source);
    let harness = format!("{LOCALSTORAGE_STUB_JS}\n{block}\n{HARNESS_JS}\n");
    let harness_path = unique_harness_path();
    std::fs::write(&harness_path, &harness)
        .unwrap_or_else(|e| panic!("failed to write harness {}: {e}", harness_path.display()));

    // Preferred: `node <file>`, like `tests/stream_logic.rs`. Fall back to
    // `gjs <file>` when node is not installed.
    let output = match Command::new("node").arg(&harness_path).output() {
        Ok(output) => output,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            match Command::new("gjs").arg(&harness_path).output() {
                Ok(output) => output,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    eprintln!(
                        "skipping board_sort_pure_logic_contract: neither `node` nor `gjs` \
                         found in PATH, so the board-sort logic harness cannot be executed"
                    );
                    let _ = std::fs::remove_file(&harness_path);
                    return;
                }
                Err(e) => panic!("failed to spawn `gjs` for the board-sort logic harness: {e}"),
            }
        }
        Err(e) => panic!("failed to spawn `node` for the board-sort logic harness: {e}"),
    };

    let stdout = lossy(&output.stdout);
    let stderr = lossy(&output.stderr);
    if !output.status.success() || !stdout.contains("BOARD_SORT_LOGIC_OK") {
        panic!(
            "board-sort logic harness failed (status: {}):\nharness: {}\nstdout:\n{}\nstderr:\n{}",
            output.status,
            harness_path.display(),
            stdout,
            stderr
        );
    }

    let _ = std::fs::remove_file(&harness_path);
}

/// In-memory `globalThis.localStorage` stub, installed before the pure block
/// so the block (and the harness) can use it under node and gjs alike.
const LOCALSTORAGE_STUB_JS: &str = r#"
var __boardSortLocalStorageStore = {};
globalThis.localStorage = {
  getItem: function (key) {
    var k = String(key);
    return Object.prototype.hasOwnProperty.call(__boardSortLocalStorageStore, k)
      ? __boardSortLocalStorageStore[k] : null;
  },
  setItem: function (key, value) {
    __boardSortLocalStorageStore[String(key)] = String(value);
  },
  removeItem: function (key) {
    delete __boardSortLocalStorageStore[String(key)];
  },
  clear: function () {
    for (var k in __boardSortLocalStorageStore) {
      delete __boardSortLocalStorageStore[k];
    }
  }
};
"#;

/// Assertions for the pure board-sort contract, appended to the extracted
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

  function assertSelection(actual, field, direction, label) {
    assertTrue(actual && typeof actual === "object", label + " returns an object");
    assertEq(actual.field, field, label + " field");
    assertEq(actual.direction, direction, label + " direction");
  }

  function ids(cards) {
    return cards.map(function (card) { return card.id; });
  }

  function assertIds(actual, expected, label) {
    assertEq(ids(actual), expected, label);
  }

  // -- presence ------------------------------------------------------------
  assertTrue(typeof normalizeBoardSortSelection === "function", "normalizeBoardSortSelection is a function");
  assertTrue(typeof boardSortPreferenceKey === "function", "boardSortPreferenceKey is a function");
  assertTrue(typeof loadBoardSortPreference === "function", "loadBoardSortPreference is a function");
  assertTrue(typeof saveBoardSortPreference === "function", "saveBoardSortPreference is a function");
  assertTrue(typeof clearBoardSortPreference === "function", "clearBoardSortPreference is a function");
  assertTrue(typeof sortBoardCards === "function", "sortBoardCards is a function");
  assertTrue(typeof compareBoardCards === "function", "compareBoardCards is a function");
  assertEq(BOARD_SORT_STORAGE_KEY, "opencode-board-board-sort", "BOARD_SORT_STORAGE_KEY literal");

  // -- normalizeBoardSortSelection -----------------------------------------
  assertSelection(normalizeBoardSortSelection("", "asc"), "", "", "empty field normalizes to manual");
  assertSelection(normalizeBoardSortSelection("", "desc"), "", "", "empty field ignores direction");
  assertSelection(normalizeBoardSortSelection(null, "asc"), "", "", "null field normalizes to manual");
  assertSelection(normalizeBoardSortSelection(undefined, undefined), "", "", "missing field/direction normalizes to manual");
  assertSelection(normalizeBoardSortSelection("bogus", "asc"), "", "", "unknown field normalizes to manual");
  assertSelection(normalizeBoardSortSelection("manual", "asc"), "", "", "manual alias normalizes to manual");
  assertSelection(normalizeBoardSortSelection("manual", "desc"), "", "", "manual alias ignores direction");

  var validDefaults = [
    ["priority", "desc"],
    ["title", "asc"],
    ["ticket_key", "asc"],
    ["created_at", "asc"],
    ["updated_at", "asc"],
    ["agent", "asc"],
    ["model", "asc"],
    ["position", "asc"]
  ];
  for (var vi = 0; vi < validDefaults.length; vi++) {
    var f = validDefaults[vi][0];
    var def = validDefaults[vi][1];
    assertSelection(normalizeBoardSortSelection(f, ""), f, def, f + " empty direction defaults");
    assertSelection(normalizeBoardSortSelection(f, "bogus"), f, def, f + " invalid direction defaults");
    assertSelection(normalizeBoardSortSelection(f, null), f, def, f + " null direction defaults");
    assertSelection(normalizeBoardSortSelection(f, "asc"), f, "asc", f + " asc preserved");
    assertSelection(normalizeBoardSortSelection(f, "desc"), f, "desc", f + " desc preserved");
  }

  assertSelection(normalizeBoardSortSelection("created", ""), "created_at", "asc", "created alias with default direction");
  assertSelection(normalizeBoardSortSelection("created", "desc"), "created_at", "desc", "created alias preserves desc");
  assertSelection(normalizeBoardSortSelection("updated", ""), "updated_at", "asc", "updated alias with default direction");
  assertSelection(normalizeBoardSortSelection("updated", "desc"), "updated_at", "desc", "updated alias preserves desc");

  // -- boardSortPreferenceKey ------------------------------------------------
  var userA = "user-alpha-1";
  var userB = "user-beta-9";
  var project1 = "project-one-2";
  var project2 = "project-two-3";

  var keyA1 = boardSortPreferenceKey(userA, project1);
  assertTrue(typeof keyA1 === "string" && keyA1.length > 0, "preference key is a non-empty string");
  assertTrue(keyA1.indexOf(userA) >= 0, "preference key contains the user id");
  assertTrue(keyA1.indexOf(project1) >= 0, "preference key contains the scope id");
  assertEq(boardSortPreferenceKey(userA, project1), keyA1, "preference key is deterministic");
  assertTrue(keyA1 !== boardSortPreferenceKey(userA, project2), "preference key differs by project scope");
  assertTrue(keyA1 !== boardSortPreferenceKey(userB, project1), "preference key differs by user");

  // -- save / load / clear in localStorage -----------------------------------
  globalThis.localStorage.removeItem("opencode-board-board-sort");
  assertSelection(loadBoardSortPreference(userA, project1), "", "", "load with no stored preference");

  saveBoardSortPreference(userA, project1, "priority", "asc");
  assertSelection(loadBoardSortPreference(userA, project1), "priority", "asc", "save then load priority asc");

  saveBoardSortPreference(userA, project1, "priority", "");
  assertSelection(loadBoardSortPreference(userA, project1), "priority", "desc", "save priority with empty direction defaults to desc on load");

  saveBoardSortPreference(userA, project1, "title", "desc");
  assertSelection(loadBoardSortPreference(userA, project1), "title", "desc", "save overwrites the same scope");

  assertSelection(loadBoardSortPreference(userA, project2), "", "", "other project scope unaffected by save");
  assertSelection(loadBoardSortPreference(userB, project1), "", "", "other user scope unaffected by save");

  saveBoardSortPreference(userA, project2, "created_at", "asc");
  saveBoardSortPreference(userB, project1, "agent", "desc");
  assertSelection(loadBoardSortPreference(userA, project1), "title", "desc", "first scope unchanged by other-scope saves");
  assertSelection(loadBoardSortPreference(userA, project2), "created_at", "asc", "second scope loads its own preference");
  assertSelection(loadBoardSortPreference(userB, project1), "agent", "desc", "other user loads its own preference");

  // Persisted under the literal storage key as a JSON map keyed by the
  // deterministic preference key.
  var rawStored = globalThis.localStorage.getItem("opencode-board-board-sort");
  assertTrue(typeof rawStored === "string" && rawStored.length > 0, "raw preference stored under opencode-board-board-sort");
  var parsedStored = JSON.parse(rawStored);
  assertTrue(parsedStored && typeof parsedStored === "object" && !Array.isArray(parsedStored), "stored preference is a JSON map object");
  assertSelection(parsedStored[keyA1], "title", "desc", "stored JSON map entry for the preference key");

  clearBoardSortPreference(userA, project1);
  assertSelection(loadBoardSortPreference(userA, project1), "", "", "clear resets that scope to manual");
  assertSelection(loadBoardSortPreference(userA, project2), "created_at", "asc", "clear leaves other scopes intact");
  clearBoardSortPreference("user-none", "project-none");
  assertSelection(loadBoardSortPreference("user-none", "project-none"), "", "", "clearing an unknown scope stays manual");

  // Corrupt stored JSON falls back to the manual default without throwing.
  globalThis.localStorage.setItem("opencode-board-board-sort", "{not-valid-json");
  assertSelection(loadBoardSortPreference(userA, project2), "", "", "corrupt JSON falls back to manual");
  globalThis.localStorage.removeItem("opencode-board-board-sort");

  // -- sortBoardCards: manual / non-mutation ---------------------------------
  var manualInput = [{ id: "m2", title: "B" }, { id: "m1", title: "A" }];
  var manualOut = sortBoardCards(manualInput, "", "asc");
  assertTrue(manualOut !== manualInput, "sortBoardCards returns a new array (manual)");
  assertIds(manualOut, ["m2", "m1"], "empty field returns the original order unchanged");
  assertIds(sortBoardCards(manualInput, "manual", "desc"), ["m2", "m1"], "manual alias returns the original order unchanged");
  assertIds(sortBoardCards(manualInput, "bogus", "asc"), ["m2", "m1"], "unknown field returns the original order unchanged");

  var mutateInput = [{ id: "n2", title: "b" }, { id: "n1", title: "a" }];
  var sortedMutate = sortBoardCards(mutateInput, "title", "asc");
  assertTrue(sortedMutate !== mutateInput, "sortBoardCards returns a new array (title)");
  assertIds(mutateInput, ["n2", "n1"], "sortBoardCards does not mutate its input");
  assertIds(sortedMutate, ["n1", "n2"], "title asc orders the returned copy");

  // -- sortBoardCards: priority ------------------------------------------------
  var priorityCards = [
    { id: "p-low", priority: "low" },
    { id: "p-missing" },
    { id: "p-urgent", priority: "urgent" },
    { id: "p-unknown", priority: "bogus" },
    { id: "p-high", priority: "high" },
    { id: "p-medium", priority: "medium" },
    { id: "p-empty", priority: "" }
  ];
  assertIds(
    sortBoardCards(priorityCards, "priority", "desc"),
    ["p-urgent", "p-high", "p-medium", "p-low", "p-missing", "p-unknown", "p-empty"],
    "priority desc puts urgent first and missing/unknown last"
  );
  assertIds(
    sortBoardCards(priorityCards, "priority", "asc"),
    ["p-low", "p-medium", "p-high", "p-urgent", "p-missing", "p-unknown", "p-empty"],
    "priority asc puts low first and missing/unknown last"
  );
  assertIds(
    sortBoardCards(priorityCards, "priority", "bogus"),
    ["p-urgent", "p-high", "p-medium", "p-low", "p-missing", "p-unknown", "p-empty"],
    "priority with an invalid direction defaults to desc"
  );

  // -- sortBoardCards: title (case-insensitive) --------------------------------
  var titleCards = [
    { id: "t-banana", title: "banana" },
    { id: "t-missing" },
    { id: "t-apple", title: "Apple" },
    { id: "t-cherry", title: "cherry" },
    { id: "t-empty", title: "" }
  ];
  assertIds(
    sortBoardCards(titleCards, "title", "asc"),
    ["t-apple", "t-banana", "t-cherry", "t-missing", "t-empty"],
    "title asc is case-insensitive with missing last"
  );
  assertIds(
    sortBoardCards(titleCards, "title", "desc"),
    ["t-cherry", "t-banana", "t-apple", "t-missing", "t-empty"],
    "title desc is case-insensitive with missing last"
  );

  // -- sortBoardCards: ticket_key (natural numeric suffix) ---------------------
  var ticketCards = [
    { id: "k10", ticket_key: "ABC-10" },
    { id: "k2", ticket_key: "ABC-2" },
    { id: "k-missing" },
    { id: "k1", ticket_key: "ABC-1" },
    { id: "k-empty", ticket_key: "" }
  ];
  assertIds(
    sortBoardCards(ticketCards, "ticket_key", "asc"),
    ["k1", "k2", "k10", "k-missing", "k-empty"],
    "ticket_key asc compares the numeric suffix numerically with missing last"
  );
  assertIds(
    sortBoardCards(ticketCards, "ticket_key", "desc"),
    ["k10", "k2", "k1", "k-missing", "k-empty"],
    "ticket_key desc compares the numeric suffix numerically with missing last"
  );

  // -- sortBoardCards: created_at / updated_at ---------------------------------
  function timedCards() {
    return [
      { id: "tc-a", created_at: "2024-01-03T00:00:00.000Z", updated_at: "2024-01-01T00:00:00.000Z" },
      { id: "tc-b", created_at: "2024-01-01T00:00:00.000Z", updated_at: "2024-01-03T00:00:00.000Z" },
      { id: "tc-missing" },
      { id: "tc-c", created_at: "2024-01-02T00:00:00.000Z", updated_at: "2024-01-02T00:00:00.000Z" },
      { id: "tc-empty", created_at: "", updated_at: "" }
    ];
  }
  assertIds(
    sortBoardCards(timedCards(), "created_at", "asc"),
    ["tc-b", "tc-c", "tc-a", "tc-missing", "tc-empty"],
    "created_at asc orders ISO timestamps with missing last"
  );
  assertIds(
    sortBoardCards(timedCards(), "created_at", "desc"),
    ["tc-a", "tc-c", "tc-b", "tc-missing", "tc-empty"],
    "created_at desc orders ISO timestamps with missing last"
  );
  assertIds(
    sortBoardCards(timedCards(), "updated_at", "asc"),
    ["tc-a", "tc-c", "tc-b", "tc-missing", "tc-empty"],
    "updated_at asc orders ISO timestamps with missing last"
  );
  assertIds(
    sortBoardCards(timedCards(), "updated_at", "desc"),
    ["tc-b", "tc-c", "tc-a", "tc-missing", "tc-empty"],
    "updated_at desc orders ISO timestamps with missing last"
  );

  // -- sortBoardCards: agent (agent_slug || agent_id || pinned_agent_id) -------
  var agentCards = [
    { id: "ag-slug", agent_slug: "gamma-slug", agent_id: "aaa-id-should-not-win", pinned_agent_id: "aaa-pinned-should-not-win" },
    { id: "ag-missing" },
    { id: "ag-pinned", pinned_agent_id: "alpha-pinned" },
    { id: "ag-empty", agent_slug: "", agent_id: "", pinned_agent_id: "" },
    { id: "ag-id", agent_id: "beta-id", pinned_agent_id: "aaa-pinned-should-not-win" }
  ];
  assertIds(
    sortBoardCards(agentCards, "agent", "asc"),
    ["ag-pinned", "ag-id", "ag-slug", "ag-missing", "ag-empty"],
    "agent asc uses agent_slug || agent_id || pinned_agent_id with missing last"
  );
  assertIds(
    sortBoardCards(agentCards, "agent", "desc"),
    ["ag-slug", "ag-id", "ag-pinned", "ag-missing", "ag-empty"],
    "agent desc uses agent_slug || agent_id || pinned_agent_id with missing last"
  );

  // -- sortBoardCards: model (model_id || pinned_model_id) ---------------------
  var modelCards = [
    { id: "mo-gamma", model_id: "gamma-model" },
    { id: "mo-missing" },
    { id: "mo-pinned", pinned_model_id: "alpha-model" },
    { id: "mo-empty", model_id: "", pinned_model_id: "" },
    { id: "mo-beta", model_id: "beta-model", pinned_model_id: "aaa-pinned-should-not-win" }
  ];
  assertIds(
    sortBoardCards(modelCards, "model", "asc"),
    ["mo-pinned", "mo-beta", "mo-gamma", "mo-missing", "mo-empty"],
    "model asc uses model_id || pinned_model_id with missing last"
  );
  assertIds(
    sortBoardCards(modelCards, "model", "desc"),
    ["mo-gamma", "mo-beta", "mo-pinned", "mo-missing", "mo-empty"],
    "model desc uses model_id || pinned_model_id with missing last"
  );

  // -- sortBoardCards: position (numeric; 0 is a real position) ----------------
  var positionCards = [
    { id: "pos-10", position: 10 },
    { id: "pos-missing" },
    { id: "pos-2", position: 2 },
    { id: "pos-0", position: 0 },
    { id: "pos-empty", position: "" },
    { id: "pos-1", position: 1 }
  ];
  assertIds(
    sortBoardCards(positionCards, "position", "asc"),
    ["pos-0", "pos-1", "pos-2", "pos-10", "pos-missing", "pos-empty"],
    "position asc is numeric (0 first) with missing last"
  );
  assertIds(
    sortBoardCards(positionCards, "position", "desc"),
    ["pos-10", "pos-2", "pos-1", "pos-0", "pos-missing", "pos-empty"],
    "position desc is numeric with missing last"
  );

  // -- stable ties ---------------------------------------------------------------
  var tieCards = [
    { id: "tie-3", priority: "high", title: "Same" },
    { id: "tie-1", priority: "high", title: "same" },
    { id: "tie-2", priority: "high", title: "SAME" }
  ];
  assertIds(
    sortBoardCards(tieCards, "priority", "desc"),
    ["tie-3", "tie-1", "tie-2"],
    "priority ties preserve the original relative order (desc)"
  );
  assertIds(
    sortBoardCards(tieCards, "priority", "asc"),
    ["tie-3", "tie-1", "tie-2"],
    "priority ties preserve the original relative order (asc)"
  );
  assertIds(
    sortBoardCards(tieCards, "title", "asc"),
    ["tie-3", "tie-1", "tie-2"],
    "case-insensitive title ties preserve the original relative order"
  );

  if (typeof print === "function") {
    print("BOARD_SORT_LOGIC_OK");
  } else {
    console.log("BOARD_SORT_LOGIC_OK");
  }
})();
"#;
