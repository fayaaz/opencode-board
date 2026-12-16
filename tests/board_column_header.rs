//! Regression test: board column headers must not show the title twice.
//!
//! `renderBoard` in `static/app.js` used to render every column heading as
//! `heading.append(nameSpan, kindBadge, countBadge)` where `nameSpan` is
//! e.g. "Ready" and `kindBadge` is the kind "ready" -- the same title
//! twice. The fixed contract is a DOM-free pure helper in `static/app.js`
//! between two marker comments:
//!
//! ```text
//! // BEGIN board-column-header-pure
//! ...pure functions...
//! // END board-column-header-pure
//! ```
//!
//! `columnHeaderLabels(list)` returns `{ title, kindBadge }`:
//! - `title` = trimmed `list.name` if non-empty, else trimmed `list.kind`,
//!   else `"List"`.
//! - `kindBadge` = trimmed `list.kind` if non-empty AND
//!   normalized(kind) !== normalized(title), else `""`.
//! - normalized(value) = lowercase, replace runs of
//!   whitespace/underscore/hyphen with a single space, trim. So
//!   "In Progress" and "in_progress" count as the same title.
//!
//! `renderBoard` must call `columnHeaderLabels(list)` and append the kind
//! badge element only when `kindBadge` is non-empty.
//!
//! This test extracts that block, appends assertions for the helper
//! contract and executes the result with `node` (or `gjs`, following the
//! same fallback pattern as `tests/js_syntax.rs` / `tests/stream_logic.rs`).
//! It fails loudly when the block is missing.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const BEGIN_MARKER: &str = "// BEGIN board-column-header-pure";
const END_MARKER: &str = "// END board-column-header-pure";

fn app_js_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("static/app.js")
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Extract the text between the `board-column-header-pure` marker comments.
fn extract_pure_block(source: &str) -> String {
    let begin = source.find(BEGIN_MARKER).unwrap_or_else(|| {
        panic!(
            "static/app.js is missing the `{BEGIN_MARKER}` marker: the pure board \
             column-header block must exist in app.js, delimited by `{BEGIN_MARKER}` and \
             `{END_MARKER}`"
        )
    });
    let body_start = begin + BEGIN_MARKER.len();
    let end = source[body_start..].find(END_MARKER).unwrap_or_else(|| {
        panic!(
            "static/app.js has `{BEGIN_MARKER}` but is missing the closing `{END_MARKER}` \
             marker: the pure board column-header block must exist in app.js, delimited by \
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
        "opencode_board_board_column_header_{}_{}.js",
        std::process::id(),
        nanos
    ))
}

#[test]
fn column_header_labels_contract() {
    let path = app_js_path();
    assert!(
        path.is_file(),
        "static/app.js not found at {}",
        path.display()
    );
    let source = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));

    // Panics with a clear message when the marker block is missing.
    let block = extract_pure_block(&source);

    // The helper must be wired into the render path: definition + call
    // site in `renderBoard`.
    let call_count = source.matches("columnHeaderLabels(").count();
    assert!(
        call_count >= 2,
        "static/app.js must call columnHeaderLabels(list) from renderBoard \
         (definition + call site), found {call_count} occurrences of \
         `columnHeaderLabels(`"
    );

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
                        "skipping column_header_labels_contract: neither `node` nor `gjs` \
                         found in PATH, so the board column-header harness cannot be executed"
                    );
                    let _ = std::fs::remove_file(&harness_path);
                    return;
                }
                Err(e) => {
                    panic!("failed to spawn `gjs` for the board column-header harness: {e}")
                }
            }
        }
        Err(e) => panic!("failed to spawn `node` for the board column-header harness: {e}"),
    };

    let stdout = lossy(&output.stdout);
    let stderr = lossy(&output.stderr);
    if !output.status.success() || !stdout.contains("BOARD_COLUMN_HEADER_OK") {
        panic!(
            "board column-header harness failed (status: {}):\nharness: {}\nstdout:\n{}\nstderr:\n{}",
            output.status,
            harness_path.display(),
            stdout,
            stderr
        );
    }

    let _ = std::fs::remove_file(&harness_path);
}

/// Assertions for the pure column-header contract, appended to the
/// extracted block. Kept DOM-free and compatible with both node and gjs.
const HARNESS_JS: &str = r#"
(function () {
  function assertEq(actual, expected, label) {
    var a = JSON.stringify(actual);
    var e = JSON.stringify(expected);
    if (a !== e) {
      throw new Error(label + " expected " + e + " got " + a);
    }
  }

  function check(list, expectedTitle, expectedKindBadge, label) {
    var result = columnHeaderLabels(list);
    if (!result || typeof result !== "object") {
      throw new Error(label + " expected an object got " + JSON.stringify(result));
    }
    assertEq(result.title, expectedTitle, label + " title");
    assertEq(result.kindBadge, expectedKindBadge, label + " kindBadge");
  }

  // Canonical columns: name and kind say the same thing, so the badge
  // would be the title repeated -- it must be suppressed.
  check({ kind: "ready", name: "Ready" }, "Ready", "", "ready/Ready");
  check({ kind: "backlog", name: "Backlog" }, "Backlog", "", "backlog/Backlog");
  check({ kind: "in_progress", name: "In Progress" }, "In Progress", "", "in_progress/In Progress");
  check({ kind: "ready", name: "ready" }, "ready", "", "ready/ready");

  // Separator/case-insensitive equivalence: "In Progress" and
  // "in_progress" (and hyphen / case variants) count as the same title.
  check({ kind: "in_progress", name: "In Progress" }, "In Progress", "", "in_progress/In Progress separator-insensitive");
  check({ kind: "in-progress", name: "In Progress" }, "In Progress", "", "in-progress/In Progress separator-insensitive");
  check({ kind: "in_progress", name: "in-progress" }, "in-progress", "", "in_progress/in-progress separator-insensitive");

  // Renamed column: name differs from kind, so the kind badge adds
  // information and must be shown.
  check({ kind: "ready", name: "Triage" }, "Triage", "ready", "ready/Triage renamed");

  // Fallbacks: empty name falls back to kind; empty kind has no badge.
  check({ kind: "ready", name: "" }, "ready", "", "ready/empty-name");
  check({ kind: "", name: "Custom" }, "Custom", "", "empty-kind/Custom");

  // No list at all: the generic title, no badge.
  check(null, "List", "", "null list");

  if (typeof print === "function") {
    print("BOARD_COLUMN_HEADER_OK");
  } else {
    console.log("BOARD_COLUMN_HEADER_OK");
  }
})();
"#;
