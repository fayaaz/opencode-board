//! Pure optimistic-move helpers in `static/app.js`.
//!
//! Dragging a card between columns must render the move immediately instead of
//! waiting for the PATCH round trip plus a full board reload. The DOM-free
//! data helpers live between two marker comments in `static/app.js`:
//!
//! ```text
//! // BEGIN board-optimistic-move-pure
//! ...pure functions...
//! // END board-optimistic-move-pure
//! ```
//!
//! This test extracts that block, appends assertions and executes the result
//! with `node` (falling back to `gjs` like `tests/js_syntax.rs`). It fails
//! loudly when the block is missing.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const BEGIN_MARKER: &str = "// BEGIN board-optimistic-move-pure";
const END_MARKER: &str = "// END board-optimistic-move-pure";

fn app_js_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("static/app.js")
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn extract_pure_block(source: &str) -> String {
    let begin = source.find(BEGIN_MARKER).unwrap_or_else(|| {
        panic!(
            "static/app.js is missing the `{BEGIN_MARKER}` marker: the pure optimistic-move \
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
        "opencode_board_optimistic_move_pure_{}_{}.js",
        std::process::id(),
        nanos
    ))
}

#[test]
fn board_optimistic_move_helpers_contract() {
    let path = app_js_path();
    assert!(
        path.is_file(),
        "static/app.js not found at {}",
        path.display()
    );
    let source = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));

    let block = extract_pure_block(&source);

    // The helpers must be wired into the drag/drop path, not just defined:
    // definition + at least one call site each.
    for name in ["boardOptimisticMoveCard(", "boardOptimisticMoveRestore("] {
        let count = source.matches(name).count();
        assert!(
            count >= 2,
            "static/app.js must call {name} from the column drop handler \
             (definition + call site), found {count} occurrence(s)"
        );
    }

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
                        "skipping board_optimistic_move_helpers_contract: neither `node` nor \
                     `gjs` found in PATH"
                    );
                    let _ = std::fs::remove_file(&harness_path);
                    return;
                }
                Err(e) => panic!("failed to spawn `gjs` for the optimistic-move harness: {e}"),
            }
        }
        Err(e) => panic!("failed to spawn `node` for the optimistic-move harness: {e}"),
    };

    let stdout = lossy(&output.stdout);
    let stderr = lossy(&output.stderr);
    if !output.status.success() || !stdout.contains("OPTIMISTIC_MOVE_PURE_OK") {
        panic!(
            "optimistic-move harness failed (status: {}):\nharness: {}\nstdout:\n{}\nstderr:\n{}",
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
  function ids(cards) {
    return (cards || []).map(function (card) { return card.id; });
  }

  var board = {
    lists: [
      {
        id: "backlog", kind: "backlog", name: "Backlog",
        cards: [
          { id: "a", list_id: "backlog", list_kind: "backlog", kind: "backlog", list_name: "Backlog", position: 0 },
          { id: "b", list_id: "backlog", list_kind: "backlog", kind: "backlog", list_name: "Backlog", position: 1 }
        ]
      },
      { id: "ready", kind: "ready", name: "Ready", cards: [] }
    ]
  };

  // --- move applies immediately ---------------------------------------
  var move = boardOptimisticMoveCard(board, "b", "ready");
  assertTrue(move, "move should return a restore token");
  assertEq(ids(board.lists[0].cards), ["a"], "source list keeps the other card");
  assertEq(ids(board.lists[1].cards), ["b"], "target list receives the card");
  assertEq(board.lists[1].cards[0].list_id, "ready", "card list_id follows the move");
  assertEq(board.lists[1].cards[0].list_kind, "ready", "card list_kind follows the move");
  assertEq(board.lists[1].cards[0].kind, "ready", "card kind alias follows the move");
  assertEq(board.lists[1].cards[0].list_name, "Ready", "card list_name follows the move");

  // --- restore on a failed PATCH --------------------------------------
  assertTrue(boardOptimisticMoveRestore(board, move), "restore should apply");
  assertEq(ids(board.lists[0].cards), ["a", "b"], "restore puts the card back at its index");
  assertEq(board.lists[1].cards.length, 0, "restore empties the optimistic target");
  assertEq(board.lists[0].cards[1].list_kind, "backlog", "restore brings back list_kind");
  assertEq(board.lists[0].cards[1].position, 1, "restore brings back position");

  // --- no-ops ----------------------------------------------------------
  assertEq(boardOptimisticMoveCard(board, "missing", "ready"), null, "unknown card is a no-op");
  assertEq(boardOptimisticMoveCard(board, "a", "missing"), null, "unknown list is no-op");
  assertEq(boardOptimisticMoveCard(null, "a", "ready"), null, "null board is no-op");
  assertEq(boardOptimisticMoveCard(board, "", "ready"), null, "empty card id is no-op");
  assertEq(boardOptimisticMoveRestore(board, null), false, "null token is no-op");
  assertEq(ids(board.lists[0].cards), ["a", "b"], "no-ops leave the board untouched");

  // --- supports the `data.lists` snapshot shape ------------------------
  var wrapped = { data: { lists: [{ id: "l1", kind: "backlog", cards: [{ id: "c" }] }, { id: "l2", kind: "ready", cards: [] }] } };
  assertTrue(boardOptimisticMoveCard(wrapped, "c", "l2"), "wrapped shape move");
  assertEq(ids(wrapped.data.lists[1].cards), ["c"], "wrapped target receives the card");

  if (typeof print === "function") {
    print("OPTIMISTIC_MOVE_PURE_OK");
  } else {
    console.log("OPTIMISTIC_MOVE_PURE_OK");
  }
})();
"#;
