//! Regression test: `static/app.js` must parse as valid JavaScript.
//!
//! A syntax error (e.g. an extra closing brace left by a merge resolution)
//! kills the whole frontend in the browser, including login, even though
//! the Rust backend still builds and serves the file fine.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;

fn app_js_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("static/app.js")
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn app_js_parses() {
    let path = app_js_path();
    assert!(
        path.is_file(),
        "static/app.js not found at {}",
        path.display()
    );

    // Preferred: `node --check <path>`.
    match Command::new("node").arg("--check").arg(&path).output() {
        Ok(output) => {
            let stdout = lossy(&output.stdout);
            let stderr = lossy(&output.stderr);
            assert!(
                output.status.success(),
                "static/app.js failed `node --check` (status: {}):\nstdout:\n{}\nstderr:\n{}",
                output.status,
                stdout,
                stderr
            );
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            // Fall back to gjs: read the file with GLib.file_get_contents
            // and parse it via `new Function(src)` (parse-only; the code
            // is never executed).
            let script = r#"
const GLib = imports.gi.GLib;
const ByteArray = imports.byteArray;
try {
  const [ok, bytes] = GLib.file_get_contents(ARGV[0]);
  if (!ok) {
    throw new Error("could not read " + ARGV[0]);
  }
  const src = ByteArray.toString(bytes);
  new Function(src);
  print("PARSE_OK");
} catch (e) {
  printerr("PARSE_FAIL: " + e);
  throw e;
}
"#;
            match Command::new("gjs")
                .arg("-c")
                .arg(script)
                .arg(&path)
                .output()
            {
                Ok(output) => {
                    let stdout = lossy(&output.stdout);
                    let stderr = lossy(&output.stderr);
                    assert!(
                        output.status.success() && stdout.contains("PARSE_OK"),
                        "static/app.js failed to parse via gjs `new Function(src)` \
                         (status: {}):\nstdout:\n{}\nstderr:\n{}",
                        output.status,
                        stdout,
                        stderr
                    );
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    eprintln!(
                        "skipping app_js_parses: neither `node` nor `gjs` found \
                         in PATH, so static/app.js cannot be parse-checked"
                    );
                }
                Err(e) => {
                    panic!("failed to spawn `gjs` to parse-check static/app.js: {e}");
                }
            }
        }
        Err(e) => {
            panic!("failed to spawn `node --check` for static/app.js: {e}");
        }
    }
}
