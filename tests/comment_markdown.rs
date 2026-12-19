//! Card comments in the card modal/drawer render as Markdown via the shared
//! HTML-escaping `markdownLite` renderer instead of plain text.
//!
//! Contract:
//! - `loadComments` in `static/app.js` renders each comment body through
//!   `markdownLite(...)` (never raw `textContent`, never unescaped HTML).
//! - The comment body keeps its `.drawer-comment-body` class (plus
//!   `markdown-lite`), while author/timestamp, sent badge, delete and
//!   "Send to agent" actions stay unchanged.
//! - Markdown syntax (emphasis, code spans/blocks, lists, links) renders,
//!   single line breaks are preserved via `<br>`, and hostile HTML/URLs are
//!   escaped/sanitized.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;

fn app_js_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("static/app.js")
}

fn app_js() -> String {
    let path = app_js_path();
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()))
}

/// The body of a named JS function, found by brace matching.
fn js_function_body<'a>(js: &'a str, name: &str) -> &'a str {
    let marker = format!("function {name}(");
    let start = js
        .find(&marker)
        .unwrap_or_else(|| panic!("expected `{marker}` in /app.js"));
    let open = start
        + js[start..]
            .find('{')
            .unwrap_or_else(|| panic!("expected a body for {name}"));
    let mut depth = 0usize;
    for (offset, ch) in js[open..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return &js[open..open + offset + 1];
                }
            }
            _ => {}
        }
    }
    panic!("unterminated body for {name}");
}

fn marked_block(source: &str, start: &str, end: &str) -> String {
    let start_at = source
        .find(start)
        .unwrap_or_else(|| panic!("static/app.js should contain {start:?}"))
        + start.len();
    let end_rel = source[start_at..]
        .find(end)
        .unwrap_or_else(|| panic!("static/app.js should contain {end:?} after {start:?}"));
    source[start_at..start_at + end_rel].to_string()
}

#[test]
fn load_comments_renders_bodies_with_markdown_lite() {
    let js = app_js();
    let load_comments = js_function_body(&js, "loadComments");

    assert!(
        load_comments.contains("markdownLite(") && load_comments.contains("comment.body"),
        "loadComments must render comment bodies via markdownLite:\n{load_comments}"
    );
    assert!(
        load_comments.contains("innerHTML") && load_comments.contains("markdownLite("),
        "loadComments must assign the markdownLite result to innerHTML:\n{load_comments}"
    );
    assert!(
        !load_comments.contains("body.textContent = comment.body"),
        "loadComments must not render comment bodies as plain textContent:\n{load_comments}"
    );
    assert!(
        load_comments.contains("drawer-comment-body"),
        "loadComments must keep the drawer-comment-body class:\n{load_comments}"
    );
    assert!(
        load_comments.contains("markdown-lite"),
        "comment body should opt into markdown-lite styling:\n{load_comments}"
    );
    // Existing comment metadata/actions stay unchanged.
    for needle in [
        "drawer-comment-meta",
        "sent-badge",
        "\"sent to agent\"",
        "\"Delete\"",
        "\"Send to agent\"",
    ] {
        assert!(
            load_comments.contains(needle),
            "comment rendering must preserve {needle:?}:\n{load_comments}"
        );
    }
}

const ESCAPE_HTML_STUB_JS: &str = r#"
function escapeHtml(value) {
  return String(value == null ? "" : value)
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");
}
"#;

const HARNESS_JS: &str = r##"
(function () {
  function assertTrue(value, label) {
    if (!value) throw new Error(label + " expected truthy got " + JSON.stringify(value));
  }
  function assertContains(haystack, needle, label) {
    if (String(haystack).indexOf(needle) === -1) {
      throw new Error(label + " expected " + JSON.stringify(needle) + " in " + JSON.stringify(haystack));
    }
  }
  function assertNotContains(haystack, needle, label) {
    if (String(haystack).indexOf(needle) !== -1) {
      throw new Error(label + " must not contain " + JSON.stringify(needle) + " in " + JSON.stringify(haystack));
    }
  }

  // Markdown syntax: emphasis, inline code, links, lists, fenced code.
  var rich = markdownLite(
    "**bold** and *italic* and `code` and [docs](https://example.com/docs)\n" +
    "- first item\n- second item\n\n" +
    "```js\nconst x = 1;\n```"
  );
  assertContains(rich, "<strong>bold</strong>", "bold emphasis");
  assertContains(rich, "<em>italic</em>", "italic emphasis");
  assertContains(rich, "<code>code</code>", "inline code");
  assertContains(rich, 'href="https://example.com/docs"', "link href");
  assertContains(rich, ">docs</a>", "link label");
  assertContains(rich, "<ul>", "unordered list");
  assertContains(rich, "<li>first item</li>", "list item");
  assertContains(rich, "<pre", "fenced code block");

  // Paragraph line breaks are preserved as <br>.
  var lines = markdownLite("line one\nline two\nline three");
  assertContains(lines, "line one<br>line two<br>line three", "line breaks preserved");

  // Hostile HTML / event handlers / script tags are escaped, never live.
  var escaped = markdownLite("<script>alert(1)</script>\n<img src=x onerror=alert(2)>");
  assertNotContains(escaped, "<script", "script tag escaped");
  assertNotContains(escaped, "<img", "img tag escaped");
  assertNotContains(escaped, "onerror=alert(2)>", "raw event-handler tag absent");
  assertContains(escaped, "&lt;script&gt;", "script escaped as text");

  // Unsafe Markdown link schemes are not turned into anchors.
  var unsafeLink = markdownLite("[click](javascript:alert(1))");
  assertNotContains(unsafeLink, 'href="javascript:', "javascript: href refused");

  if (typeof print === "function") print("COMMENT_MARKDOWN_OK");
  else console.log("COMMENT_MARKDOWN_OK");
})();
"##;

#[test]
fn comment_markdown_rendering_and_sanitization_harness() {
    let source = app_js();
    let markdown_block = marked_block(
        &source,
        "// chat-pure:markdown:start",
        "// chat-pure:markdown:end",
    );
    let harness = format!("{ESCAPE_HTML_STUB_JS}\n{markdown_block}\n{HARNESS_JS}\n");
    let path = std::env::temp_dir().join(format!(
        "opencode-board-comment-markdown-{}.js",
        uuid::Uuid::new_v4()
    ));
    std::fs::write(&path, &harness).expect("harness should be writable");

    let output = match Command::new("node").arg(&path).output() {
        Ok(output) => output,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            match Command::new("gjs").arg(&path).output() {
                Ok(output) => output,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    eprintln!(
                        "skipping comment_markdown_rendering_and_sanitization_harness: no node/gjs"
                    );
                    let _ = std::fs::remove_file(&path);
                    return;
                }
                Err(e) => panic!("failed to spawn gjs: {e}"),
            }
        }
        Err(e) => panic!("failed to spawn node: {e}"),
    };
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let _ = std::fs::remove_file(&path);
    assert!(
        output.status.success() && stdout.contains("COMMENT_MARKDOWN_OK"),
        "comment markdown harness failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}
