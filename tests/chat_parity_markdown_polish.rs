//! Chat parity polish (OPENCO-107 follow-up): markdown/code/attachment
//! fidelity on the shared chat renderer.
//!
//! Gaps pinned here:
//! - every fenced code block rendered TWO copy buttons: `markdownCodeBlockHtml`
//!   emits `.sv-code-copy` in the block header while `decorateCodeBlocks`
//!   appended `.sv-code-copy-btn` inside `<pre>`, guarding only inside the
//!   `<pre>` instead of the whole `.sv-code-block`;
//! - `markdownLite`/`markdownInline` rendered no Markdown images and no bare
//!   autolinks (and must keep refusing unsafe URLs);
//! - the coordinator stored-history fallback (`renderCoordinatorChatMessage`)
//!   dropped user attachments when the upstream transcript fetch failed.
//!
//! Fixture-driven: `tests/fixtures/opencode_v2_chat_transcript.json` is a
//! real-shaped v2 transcript (text parts with fenced code/images/links, file
//! parts, tool parts). The pure renderer regions are extracted from
//! `static/app.js` between their `chat-pure:` markers and executed under
//! gjs/node, so these assertions exercise behaviour instead of grepping for
//! helper names.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;

fn repo_file(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{} should be readable: {e}", path.display()))
}

fn app_js() -> String {
    repo_file("static/app.js")
}

/// Slice out the code between two marker comments (exclusive of the markers).
fn pure_region(source: &str, start: &str, end: &str) -> String {
    let start_at = source
        .find(start)
        .unwrap_or_else(|| panic!("static/app.js should contain the marker {start:?}"))
        + start.len();
    let end_rel = source[start_at..].find(end).unwrap_or_else(|| {
        panic!("static/app.js should contain the marker {end:?} after {start:?}")
    });
    source[start_at..start_at + end_rel].to_string()
}

/// The body of a named JS function, found by brace matching (same helper as
/// tests/chat_management_ui.rs).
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

const ESCAPE_SHIM: &str = r#"
function escapeHtml(value) {
  return String(value == null ? "" : value)
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");
}
"#;

/// Run a harness under gjs (preferred) or node. Returns `None` when neither
/// runtime exists, mirroring `tests/js_syntax.rs`.
fn run_harness(program: &str) -> Option<(bool, String, String)> {
    let path: PathBuf = std::env::temp_dir().join(format!(
        "opencode-chat-parity-polish-{}.js",
        uuid::Uuid::new_v4()
    ));
    std::fs::write(&path, program).expect("harness should be writable");
    for runtime in ["gjs", "node"] {
        match Command::new(runtime).arg(&path).output() {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
                let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
                let _ = std::fs::remove_file(&path);
                return Some((output.status.success(), stdout, stderr));
            }
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => panic!("failed to spawn `{runtime}` for the chat parity harness: {e}"),
        }
    }
    let _ = std::fs::remove_file(&path);
    None
}

/// Checks shared by the JS harnesses: collect failures and exit non-zero.
const CHECK_PRIMER: &str = r#"
const failures = [];
function check(name, condition, detail) {
  if (!condition) failures.push(name + (detail ? " (" + detail + ")" : ""));
}
function finish() {
  if (failures.length) {
    const report = typeof printerr === "function" ? printerr : (s) => console.error(s);
    report("FAILURES:\n" + failures.join("\n"));
    throw new Error(failures.length + " chat parity polish check(s) failed");
  }
  const ok = typeof print === "function" ? print : (s) => console.log(s);
  ok("ALL_OK");
}
"#;

fn run_checks(name: &str, program: String) {
    let Some((success, stdout, stderr)) = run_harness(&program) else {
        eprintln!("skipping {name}: neither `gjs` nor `node` is available to run the JS harness");
        return;
    };
    assert!(
        success && stdout.contains("ALL_OK"),
        "{name} failed\nstdout:\n{stdout}\nstderr:\n{stderr}\nprogram:\n{program}"
    );
}

/// The v2 transcript fixture drives markdown + file-part rendering:
/// one copy affordance per fenced block, safe images/autolinks, and
/// attachment chips (with escaping) for file parts.
#[test]
fn v2_transcript_fixture_renders_markdown_and_files_safely() {
    let js = app_js();
    let markdown = pure_region(
        &js,
        "// chat-pure:markdown:start",
        "// chat-pure:markdown:end",
    );
    let files = pure_region(&js, "// chat-pure:files:start", "// chat-pure:files:end");
    let fixture = repo_file("tests/fixtures/opencode_v2_chat_transcript.json");
    let checks = r#"
const messages = FIXTURE.messages || [];
const textParts = [];
const fileParts = [];
for (const message of messages) {
  for (const part of message.content || []) {
    if (!part) continue;
    if (part.type === "text") textParts.push(String(part.text || ""));
    if (part.type === "file") fileParts.push(part);
  }
}
check("fixture has text parts", textParts.length >= 2, "got " + textParts.length);
check("fixture has file parts", fileParts.length >= 2, "got " + fileParts.length);

const fixtureText = textParts.join("\n");
const rendered = textParts.map((text) => markdownLite(text)).join("\n");

// 1. Exactly one copy affordance per fenced block in rendered markdown.
const fencePairs = (fixtureText.match(/```/g) || []).length / 2;
const copyButtons = (rendered.match(/class="sv-code-copy"/g) || []).length;
check("one copy button per fenced code block",
  fencePairs >= 2 && copyButtons === fencePairs,
  "fences=" + fencePairs + " copyButtons=" + copyButtons);

// 2. Images: safe URLs render, unsafe schemes stay literal text.
const image = markdownLite("![diagram](https://example.com/a.png)");
check("safe image renders as <img>",
  image.indexOf("<img") !== -1 &&
  image.indexOf('src="https://example.com/a.png"') !== -1 &&
  image.indexOf('alt="diagram"') !== -1,
  image);
const unsafeImage = markdownLite("![x](javascript:alert(1))");
check("javascript: image stays literal",
  unsafeImage.indexOf("<img") === -1 && unsafeImage.indexOf("javascript:alert(1)") !== -1,
  unsafeImage);
const dataImage = markdownLite("![x](data:text/html;base64,PHNjcmlwdD4=)");
check("data: image stays literal", dataImage.indexOf("<img") === -1, dataImage);

// 3. Autolinks: bare URLs link, existing links are not double-linked,
//    code spans and non-http text never link.
const auto = markdownLite("See https://example.com/path?a=1&b=2 for details.");
check("bare URL autolinks",
  auto.indexOf('<a class="sv-link') !== -1 &&
  auto.indexOf('href="https://example.com/path?a=1&amp;b=2"') !== -1,
  auto);
const trailing = markdownLite("Read https://example.com/docs.");
check("trailing punctuation is not swallowed by the autolink",
  trailing.indexOf("https://example.com/docs</a>.") !== -1, trailing);
const linked = markdownLite("[docs](https://example.com/docs)");
check("markdown link is not double-linked",
  (linked.match(/<a /g) || []).length === 1, linked);
const codeSpan = markdownLite("`https://example.com`");
check("code spans are not autolinked",
  codeSpan.indexOf("<a ") === -1 && codeSpan.indexOf("<code>https://example.com</code>") !== -1,
  codeSpan);
const notHttp = markdownLite("javascript:alert(1)");
check("non-http text is not autolinked", notHttp.indexOf("<a ") === -1, notHttp);

// 4. Fixture text is escaped end to end (no live markup from the transcript).
check("fixture text never becomes live HTML",
  rendered.indexOf("<script>") === -1 && rendered.indexOf("<img src=x") === -1);

// 5. File parts render as attachment chips, escaped, and metadata-only
//    stored parts (no bytes) still render a readable chip.
const filesHtml = sessionFilesHtml(fileParts);
check("file parts render attachment names",
  filesHtml.indexOf("sv-attachment-name") !== -1, filesHtml);
for (const part of fileParts) {
  const name = part.filename || part.name || "";
  check("attachment " + name + " is named", name && filesHtml.indexOf(name) !== -1, filesHtml);
}
const escaped = sessionFilesHtml([{ type: "file", filename: "<img onerror=x>", mime: "text/plain" }]);
check("attachment names are escaped",
  escaped.indexOf("<img onerror") === -1 && escaped.indexOf("&lt;img onerror=x&gt;") !== -1,
  escaped);
const metadataOnly = sessionFilesHtml([
  { type: "file", filename: "notes.txt", mime: "text/plain", source: { type: "inline" } },
]);
check("metadata-only stored attachment still renders",
  metadataOnly.indexOf("notes.txt") !== -1 && metadataOnly.indexOf("sv-attachment-name") !== -1,
  metadataOnly);
const storedMessageFiles = sessionFileParts({
  parts: [{ type: "file", filename: "notes.txt", mime: "text/plain" }],
});
check("stored message parts are scanned for files",
  storedMessageFiles.length === 1 && storedMessageFiles[0].filename === "notes.txt",
  JSON.stringify(storedMessageFiles));

finish();
"#;
    let program = format!(
        "const FIXTURE = {fixture};\n{ESCAPE_SHIM}\n{markdown}\n{files}\n{CHECK_PRIMER}\n{checks}"
    );
    run_checks(
        "v2_transcript_fixture_renders_markdown_and_files_safely",
        program,
    );
}

/// `decorateCodeBlocks` must not add a second copy button when the markdown
/// header already rendered one, while a bare `pre.sv-code` keeps its fallback.
/// Runs the real function body against a tiny fake DOM.
#[test]
fn decorate_code_blocks_adds_no_second_copy_affordance() {
    let js = app_js();
    let decorate = js_function_body(&js, "decorateCodeBlocks");
    // The delegated click wiring for the header button stays in place.
    assert!(
        js.contains(r#"target.closest(".sv-code-copy")"#),
        "the delegated .sv-code-copy click handler should stay wired"
    );
    let checks = format!(
        r#"
function bindChatCopyButton(btn) {{ btn.bound = true; }}
function fakeButton() {{
  return {{
    tagName: "BUTTON",
    className: "",
    textContent: "",
    dataset: {{}},
    setAttribute(name, value) {{ this[name] = value; }},
  }};
}}
function fakePre(headerCopy) {{
  const pre = {{
    appended: [],
    textContent: "code",
    querySelector() {{ return null; }},
    appendChild(child) {{ this.appended.push(child); }},
  }};
  const block = {{
    querySelector(selector) {{
      return selector.indexOf(".sv-code-copy") !== -1 ? headerCopy : null;
    }},
  }};
  pre.closest = (selector) => (selector === ".sv-code-block" ? block : null);
  return pre;
}}
const document = {{ createElement: () => fakeButton() }};
const withHeader = fakePre(fakeButton());
const bare = fakePre(null);
function decorateCodeBlocks(root) {decorate}
decorateCodeBlocks({{ querySelectorAll: () => [withHeader, bare] }});
check("a header copy button is not duplicated inside <pre>", withHeader.appended.length === 0,
  "appended=" + withHeader.appended.length);
check("a bare code block still gets its fallback copy button", bare.appended.length === 1,
  "appended=" + bare.appended.length);
finish();
"#,
    );
    let program = format!("{CHECK_PRIMER}\n{checks}");
    run_checks(
        "decorate_code_blocks_adds_no_second_copy_affordance",
        program,
    );
}

/// The stored-history fallback keeps user attachments visible: it renders
/// file parts from the stored message through the shared file helpers.
#[test]
fn coordinator_fallback_renders_stored_attachments() {
    let js = app_js();
    let body = js_function_body(&js, "renderCoordinatorChatMessage");
    assert!(
        body.contains("sessionFileParts") && body.contains("sessionFilesHtml"),
        "renderCoordinatorChatMessage should render stored file parts, body:\n{body}"
    );
}
