//! RED-phase tests: paginated chat transcripts in `static/app.js`.
//!
//! OpenCode returns transcripts newest-first in pages of 50. The chat UI
//! (coordinator chat and the card session viewer) must therefore remember the
//! upstream `cursor.next`, load older pages when the user scrolls near the
//! top, prepend them without jumping the scroll position, and merge them with
//! the live stream / gap reloads without duplicates.
//!
//! Pinned implementer-facing contract:
//! - a pure block delimited by `// BEGIN chat-pagination-pure` and
//!   `// END chat-pagination-pure` defining `chatPageNextCursor(payload)`,
//!   `mergeOlderTranscriptMessages(existing, older)` and
//!   `prependScrollTop(prevTop, prevHeight, nextHeight)`;
//! - wiring in `static/app.js`: both load paths use `chatPageNextCursor(`,
//!   the next cursors live in `coordinatorChatNextCursor` /
//!   `sessionChatNextCursor`, `bindLoadOlderOnScroll(` is called for both the
//!   coordinator messages list and the session viewer body, the older-page
//!   merge uses `mergeOlderTranscriptMessages(` + `prependScrollTop(`, and
//!   the load-older fetch URL carries both `limit=` and `cursor=`.
//!
//! The pure block is extracted and executed with `node` (fallback `gjs`,
//! skipping only when neither exists), following tests/stream_logic.rs.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const BEGIN_MARKER: &str = "// BEGIN chat-pagination-pure";
const END_MARKER: &str = "// END chat-pagination-pure";

fn app_js_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("static/app.js")
}

fn app_js() -> String {
    let path = app_js_path();
    assert!(
        path.is_file(),
        "static/app.js not found at {}",
        path.display()
    );
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()))
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Extract the text between the `chat-pagination-pure` marker comments.
fn extract_pure_block(source: &str) -> String {
    let begin = source.find(BEGIN_MARKER).unwrap_or_else(|| {
        panic!(
            "static/app.js is missing the `{BEGIN_MARKER}` marker: the pure chat-pagination \
             helpers (chatPageNextCursor / mergeOlderTranscriptMessages / prependScrollTop) \
             must exist in app.js between `{BEGIN_MARKER}` and `{END_MARKER}`"
        )
    });
    let body_start = begin + BEGIN_MARKER.len();
    let end = source[body_start..].find(END_MARKER).unwrap_or_else(|| {
        panic!(
            "static/app.js has `{BEGIN_MARKER}` but is missing the closing `{END_MARKER}` \
             marker: the pure chat-pagination block must be delimited by both markers"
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
        "opencode_board_chat_pagination_{}_{}.js",
        std::process::id(),
        nanos
    ))
}

/// Balanced-paren snippets for every `call(` occurrence in `source`, so a
/// static assertion can look at the arguments of each call site.
fn call_snippets(source: &str, call: &str) -> Vec<String> {
    let mut snippets = Vec::new();
    let mut from = 0;
    while let Some(rel) = source[from..].find(call) {
        let start = from + rel;
        let mut depth = 0_i32;
        let mut end = source.len();
        for (offset, ch) in source[start..].char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = start + offset + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        snippets.push(source[start..end].to_owned());
        from = end.max(start + call.len());
    }
    snippets
}

#[test]
fn chat_pagination_pure_helpers_contract() {
    let source = app_js();
    let block = extract_pure_block(&source);
    let harness = format!("{block}\n{HARNESS_JS}\n");
    let harness_path = unique_harness_path();
    std::fs::write(&harness_path, &harness)
        .unwrap_or_else(|e| panic!("failed to write harness {}: {e}", harness_path.display()));

    // Preferred: `node <file>`; fall back to `gjs <file>`.
    let output = match Command::new("node").arg(&harness_path).output() {
        Ok(output) => output,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            match Command::new("gjs").arg(&harness_path).output() {
                Ok(output) => output,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    eprintln!(
                        "skipping chat_pagination_pure_helpers_contract: neither `node` nor \
                         `gjs` found in PATH, so the chat-pagination harness cannot be executed"
                    );
                    let _ = std::fs::remove_file(&harness_path);
                    return;
                }
                Err(e) => panic!("failed to spawn `gjs` for the chat-pagination harness: {e}"),
            }
        }
        Err(e) => panic!("failed to spawn `node` for the chat-pagination harness: {e}"),
    };

    let stdout = lossy(&output.stdout);
    let stderr = lossy(&output.stderr);
    if !output.status.success() || !stdout.contains("CHAT_PAGINATION_OK") {
        panic!(
            "chat-pagination harness failed (status: {}):\nharness: {}\nstdout:\n{}\nstderr:\n{}",
            output.status,
            harness_path.display(),
            stdout,
            stderr
        );
    }

    let _ = std::fs::remove_file(&harness_path);
}

#[test]
fn chat_pagination_wiring_contract() {
    let js = app_js();

    // Per-surface next-cursor state and the pure helper call sites.
    for needle in [
        "coordinatorChatNextCursor",
        "sessionChatNextCursor",
        "mergeOlderTranscriptMessages(",
        "prependScrollTop(",
    ] {
        assert!(
            js.contains(needle),
            "static/app.js should contain {needle:?} (paginated transcript wiring)"
        );
    }
    assert!(
        js.matches("chatPageNextCursor(").count() >= 2,
        "static/app.js should use chatPageNextCursor( in BOTH load paths \
         (coordinator chat and session messages), found {} occurrence(s)",
        js.matches("chatPageNextCursor(").count()
    );

    // Older pages load on scroll for both surfaces.
    let bind_snippets = call_snippets(&js, "bindLoadOlderOnScroll(");
    assert!(
        bind_snippets.len() >= 2,
        "static/app.js should call bindLoadOlderOnScroll( at least twice \
         (coordinator messages list + session viewer body), found {}",
        bind_snippets.len()
    );
    assert!(
        bind_snippets
            .iter()
            .any(|snippet| snippet.to_lowercase().contains("coordinator")),
        "one bindLoadOlderOnScroll( call should target the coordinator messages list, calls: \
         {bind_snippets:?}"
    );
    assert!(
        bind_snippets
            .iter()
            .any(|snippet| snippet.to_lowercase().contains("session")),
        "one bindLoadOlderOnScroll( call should target the session viewer body, calls: \
         {bind_snippets:?}"
    );

    // The load-older fetch URL carries both pagination params.
    assert!(
        js.lines()
            .any(|line| line.contains("limit=") && line.contains("cursor=")),
        "static/app.js should build a load-older fetch URL containing both `limit=` and \
         `cursor=`"
    );

    // The existing load paths stay in place.
    for needle in [
        "function loadCoordinatorChat",
        "function loadSessionMessages",
    ] {
        assert!(
            js.contains(needle),
            "static/app.js should still contain {needle:?}"
        );
    }
}

/// Assertions for the pure pagination helpers, appended to the extracted
/// block. Kept DOM-free and compatible with both node and gjs.
const HARNESS_JS: &str = r#"
(function () {
  function assertEq(actual, expected, label) {
    var a = JSON.stringify(actual);
    var e = JSON.stringify(expected);
    if (a !== e) {
      throw new Error(label + " expected " + e + " got " + a);
    }
  }

  // -- chatPageNextCursor: upstream cursor.next of a transcript payload ----
  assertEq(chatPageNextCursor({ data: [], cursor: { next: "c2", previous: null } }), "c2",
    "cursor.next is the next page cursor");
  assertEq(chatPageNextCursor({ cursor: { next: null } }), null,
    "null cursor.next has no next page");
  assertEq(chatPageNextCursor([]), null,
    "a bare array (legacy upstream shape) has no next page");
  assertEq(chatPageNextCursor({}), null,
    "a payload without a cursor has no next page");

  // -- mergeOlderTranscriptMessages: chronological, deduped ----------------
  var merged = mergeOlderTranscriptMessages(
    [{ id: "m3", time: { created: 3 } }, { id: "m4", time: { created: 4 } }],
    [{ id: "m2", time: { created: 2 } }, { id: "m1", time: { created: 1 } },
     { id: "m3", time: { created: 3 } }]
  );
  assertEq(
    merged.map(function (m) { return m.id; }),
    ["m1", "m2", "m3", "m4"],
    "older messages are prepended chronologically and deduped by id"
  );

  // -- prependScrollTop: keep the visible anchor when content grows --------
  assertEq(prependScrollTop(0, 1000, 1400), 400,
    "at the top, growing content by 400 keeps the anchor at 400");
  assertEq(prependScrollTop(120, 1000, 1400), 520,
    "scrolled position shifts by the grown height");
  assertEq(prependScrollTop(50, 1000, 900), 0,
    "shrinking content never yields a negative scroll top");

  if (typeof print === "function") {
    print("CHAT_PAGINATION_OK");
  } else {
    console.log("CHAT_PAGINATION_OK");
  }
})();
"#;
