//! Guard test for `.opencode/` being ignored by git.
//!
//! `.opencode/` holds local-only board/agent state (a local `landing.md`,
//! copied agent definitions, …). If it is tracked or shows up as dirty in
//! the checkout, landing refuses to run because the main checkout is not
//! clean. The contract is therefore:
//!
//! 1. `.gitignore` contains an active rule ignoring `.opencode/` (a later
//!    `!` negation must not re-include it), and
//! 2. real git agrees: `git check-ignore` matches paths under it,
//!    `git status --porcelain -- .opencode` is empty and no file under
//!    `.opencode/` is tracked.
//!
//! Like `tests/makefile.rs` / `tests/agents_md.rs` this is a guard test: it
//! only reads files and runs read-only git queries, no network or services.

use std::path::Path;
use std::process::Command;

fn manifest_dir() -> &'static str {
    env!("CARGO_MANIFEST_DIR")
}

fn gitignore() -> String {
    let path = Path::new(manifest_dir()).join(".gitignore");
    let content = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!(".gitignore must exist at {}: {e}", path.display()));
    assert!(!content.trim().is_empty(), ".gitignore must not be empty");
    content
}

fn command_line(args: &[&str]) -> String {
    format!("git -C {} {}", manifest_dir(), args.join(" "))
}

/// Run `git -C <manifest> <args>` and return the output, panicking (with the
/// command and stderr) if git cannot be run at all.
fn git(args: &[&str]) -> std::process::Output {
    Command::new("git")
        .arg("-C")
        .arg(manifest_dir())
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("failed to run `{}`: {e}", command_line(args)))
}

fn stdout(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_string()
}

fn stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr)
        .trim_end()
        .to_string()
}

/// Classify the `.opencode`-related rules in `.gitignore` in order, applying
/// the last one wins: `Ok` means the final matching rule ignores `.opencode/`,
/// `Err` describes why not.
fn opencode_ignore_state(gitignore: &str) -> Result<(), String> {
    // `Some(true)` = ignored, `Some(false)` = re-included by a negation.
    let mut state: Option<(usize, bool, String)> = None;
    for (index, raw) in gitignore.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (negated, pattern) = match line.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, line),
        };
        if pattern.starts_with('\\') {
            continue;
        }
        let normalized = pattern.trim_start_matches('/').trim_end_matches('/');
        if normalized == ".opencode" || normalized.starts_with(".opencode/") {
            state = Some((index + 1, !negated, line.to_string()));
        }
    }
    match state {
        Some((_, true, _)) => Ok(()),
        Some((line_no, false, rule)) => Err(format!(
            ".gitignore line {line_no} (`{rule}`) re-includes .opencode/ after it was ignored; \
             .opencode/ must stay ignored"
        )),
        None => Err(
            ".gitignore has no active rule ignoring .opencode/ (expected a `.opencode/` or \
             `.opencode` line)"
                .to_string(),
        ),
    }
}

#[test]
fn gitignore_has_active_opencode_pattern() {
    let content = gitignore();
    if let Err(reason) = opencode_ignore_state(&content) {
        panic!(".gitignore must ignore .opencode/: {reason}\n\n.gitignore was:\n{content}");
    }
}

#[test]
fn opencode_dir_is_gitignored() {
    let check = git(&["check-ignore", "-q", ".opencode/landing.md"]);
    if !check.status.success() {
        let verbose = git(&["check-ignore", "-v", ".opencode/landing.md"]);
        panic!(
            "`{}` must succeed (exit 0) so .opencode/ is ignored; got exit {:?}\n\
             stdout: {}\nstderr: {}\n\n`{}` output:\n{}{}",
            command_line(&["check-ignore", "-q", ".opencode/landing.md"]),
            check.status.code(),
            stdout(&check),
            stderr(&check),
            command_line(&["check-ignore", "-v", ".opencode/landing.md"]),
            stdout(&verbose),
            stderr(&verbose),
        );
    }

    let status = git(&["status", "--porcelain", "--", ".opencode"]);
    assert!(
        status.status.success(),
        "`{}` must succeed; stderr: {}",
        command_line(&["status", "--porcelain", "--", ".opencode"]),
        stderr(&status),
    );
    let status_out = stdout(&status);
    assert!(
        status_out.is_empty(),
        "`{}` must print nothing once .opencode/ is ignored, but printed:\n{}",
        command_line(&["status", "--porcelain", "--", ".opencode"]),
        status_out,
    );
}

#[test]
fn opencode_dir_has_no_tracked_files() {
    let output = git(&["ls-files", ".opencode"]);
    assert!(
        output.status.success(),
        "`{}` must succeed; stderr: {}",
        command_line(&["ls-files", ".opencode"]),
        stderr(&output),
    );
    let tracked = stdout(&output);
    assert!(
        tracked.is_empty(),
        "`{}` must print nothing (.opencode/ is local-only state), but these files are tracked:\n{}",
        command_line(&["ls-files", ".opencode"]),
        tracked,
    );
}
