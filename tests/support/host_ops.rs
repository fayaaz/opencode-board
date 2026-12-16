//! Test-side host operation executor for the deterministic host-operation
//! bridge.
//!
//! This mirrors the host `board host-op` CLI (fixed filesystem and git
//! plumbing operations with structured JSON results) and parses the
//! `board host-op <operation> --args-json <json>` shell command. The legacy
//! prompt-block callback helper is retained only for fake-server fixtures. It
//! is shared test support included by integration tests via `#[path]` and
//! uses only serde_json, reqwest, std and tokio.
//!
//! Each integration-test binary uses a different subset of these helpers, so
//! dead-code analysis per binary would flag the rest; allow it for the module.
#![allow(dead_code)]

use serde_json::{json, Map, Value};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

fn arg_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn arg_strings(args: &Value, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn arg_bool(args: &Value, key: &str) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn combine_outputs(parts: &[String]) -> String {
    parts
        .iter()
        .map(|part| part.trim_end())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

struct GitResult {
    ok: bool,
    stdout: String,
    output: String,
}

fn git_with_env(dir: &str, args: &[&str], envs: &[(&str, &str)]) -> GitResult {
    let mut command = Command::new("git");
    command.arg("-C").arg(dir).args(args);
    for (key, value) in [
        ("GIT_AUTHOR_NAME", "opencode-board"),
        ("GIT_COMMITTER_NAME", "opencode-board"),
        ("GIT_AUTHOR_EMAIL", "board@local"),
        ("GIT_COMMITTER_EMAIL", "board@local"),
    ] {
        if std::env::var_os(key).is_none() {
            command.env(key, value);
        }
    }
    for (key, value) in envs {
        command.env(key, value);
    }
    match command.output() {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
            let output = combine_outputs(&[stdout.clone(), stderr.clone()]);
            GitResult {
                ok: out.status.success(),
                stdout,
                output,
            }
        }
        Err(err) => {
            let message = err.to_string();
            GitResult {
                ok: false,
                stdout: String::new(),
                output: message,
            }
        }
    }
}

fn git(dir: &str, args: &[&str]) -> GitResult {
    git_with_env(dir, args, &[])
}

fn landing_dir_for(main_dir: &str, id8: &str) -> PathBuf {
    let main = Path::new(main_dir);
    let base = main
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let parent = main.parent().unwrap_or_else(|| Path::new(""));
    parent.join(".board-landings").join(format!("{base}-{id8}"))
}

fn parse_status_paths(output: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for line in output.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let rest = line.get(3..).unwrap_or("").trim();
        let rest = match rest.split_once(" -> ") {
            Some((_old, new)) => new.trim(),
            None => rest,
        };
        let cleaned = rest.trim_matches('"');
        if !cleaned.is_empty() && !paths.iter().any(|existing| existing == cleaned) {
            paths.push(cleaned.to_owned());
        }
    }
    paths
}

fn line_paths(output: &str) -> Vec<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

fn fs_stat(args: &Value) -> Value {
    let Some(path) = arg_str(args, "path") else {
        return json!({
            "ok": false,
            "exists": false,
            "is_dir": false,
            "is_file": false,
            "error": "path is required",
        });
    };
    match fs::metadata(path) {
        Ok(meta) => json!({
            "ok": true,
            "exists": true,
            "is_dir": meta.is_dir(),
            "is_file": meta.is_file(),
        }),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => json!({
            "ok": true,
            "exists": false,
            "is_dir": false,
            "is_file": false,
        }),
        Err(err) => json!({
            "ok": false,
            "exists": false,
            "is_dir": false,
            "is_file": false,
            "error": err.to_string(),
        }),
    }
}

fn fs_read_text(args: &Value) -> Value {
    const MAX_READ_BYTES: u64 = 1024 * 1024;
    let Some(path) = arg_str(args, "path") else {
        return json!({
            "ok": false,
            "exists": false,
            "is_file": false,
            "content": "",
            "error": "path is required",
        });
    };
    match fs::metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => json!({
            "ok": true,
            "exists": false,
            "is_file": false,
            "content": "",
        }),
        Err(err) => json!({
            "ok": false,
            "exists": false,
            "is_file": false,
            "content": "",
            "error": err.to_string(),
        }),
        Ok(meta) if !meta.is_file() => json!({
            "ok": true,
            "exists": true,
            "is_file": false,
            "content": "",
        }),
        Ok(_) => match fs::File::open(path) {
            Ok(file) => {
                let mut buffer = Vec::new();
                let mut limited = file.take(MAX_READ_BYTES);
                if let Err(err) = limited.read_to_end(&mut buffer) {
                    return json!({
                        "ok": false,
                        "exists": true,
                        "is_file": true,
                        "content": "",
                        "error": err.to_string(),
                    });
                }
                let content = String::from_utf8_lossy(&buffer).into_owned();
                json!({
                    "ok": true,
                    "exists": true,
                    "is_file": true,
                    "content": content,
                })
            }
            Err(err) => json!({
                "ok": false,
                "exists": true,
                "is_file": true,
                "content": "",
                "error": err.to_string(),
            }),
        },
    }
}

fn fs_write_text(args: &Value) -> Value {
    let Some(path) = arg_str(args, "path") else {
        return json!({ "ok": false, "path": "", "error": "path is required" });
    };
    let content = arg_str(args, "content").unwrap_or("");
    if let Some(parent) = Path::new(path).parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(err) = fs::create_dir_all(parent) {
                return json!({
                    "ok": false,
                    "path": path,
                    "error": err.to_string(),
                });
            }
        }
    }
    match fs::write(path, content) {
        Ok(()) => json!({ "ok": true, "path": path }),
        Err(err) => json!({
            "ok": false,
            "path": path,
            "error": err.to_string(),
        }),
    }
}

fn landing_layout(args: &Value) -> Value {
    let main_dir = arg_str(args, "main_dir").unwrap_or("");
    let worktree = arg_str(args, "worktree").unwrap_or("");
    let id8 = arg_str(args, "id8").unwrap_or("");
    let main = Path::new(main_dir);
    let landing_dir = landing_dir_for(main_dir, id8);
    let worktree_agents = if worktree.trim().is_empty() {
        String::new()
    } else {
        Path::new(worktree).join("AGENTS.md").display().to_string()
    };
    json!({
        "ok": true,
        "landing_dir": landing_dir.display().to_string(),
        "local_landing": main.join(".opencode").join("landing.md").display().to_string(),
        "main_agents": main.join("AGENTS.md").display().to_string(),
        "worktree_agents": worktree_agents,
        "releasing_docs": main.join("docs").join("releasing.md").display().to_string(),
        "memory": main.join(".opencode").join("memory.md").display().to_string(),
    })
}

fn git_is_repo(args: &Value) -> Value {
    let dir = arg_str(args, "dir").unwrap_or("");
    let res = git(dir, &["rev-parse", "--git-dir"]);
    json!({ "ok": res.ok, "output": res.output })
}

fn git_head(args: &Value) -> Value {
    let dir = arg_str(args, "dir").unwrap_or("");
    let res = git(dir, &["rev-parse", "HEAD"]);
    json!({
        "ok": res.ok,
        "commit": res.stdout.trim(),
        "output": res.output,
    })
}

fn git_branch(args: &Value) -> Value {
    let dir = arg_str(args, "dir").unwrap_or("");
    let res = git(dir, &["rev-parse", "--abbrev-ref", "HEAD"]);
    json!({
        "ok": res.ok,
        "branch": res.stdout.trim(),
        "output": res.output,
    })
}

fn git_status(args: &Value) -> Value {
    let dir = arg_str(args, "dir").unwrap_or("");
    let res = git(dir, &["status", "--porcelain"]);
    json!({
        "ok": res.ok,
        "paths": parse_status_paths(&res.stdout),
        "output": res.output,
    })
}

fn git_checkout_branch(args: &Value) -> Value {
    let dir = arg_str(args, "dir").unwrap_or("");
    let branch = arg_str(args, "branch").unwrap_or("");
    let force = arg_bool(args, "force");
    let res = if force {
        git(dir, &["checkout", "-B", branch])
    } else {
        git(dir, &["checkout", branch])
    };
    json!({ "ok": res.ok, "output": res.output })
}

fn git_ensure_branch(args: &Value) -> Value {
    let dir = arg_str(args, "dir").unwrap_or("");
    let branch = arg_str(args, "branch").unwrap_or("");
    let current = git(dir, &["rev-parse", "--abbrev-ref", "HEAD"]);
    if !current.ok {
        return json!({
            "ok": false,
            "branch": branch,
            "output": current.output,
        });
    }
    if current.stdout.trim() == branch {
        return json!({
            "ok": true,
            "branch": branch,
            "output": current.output,
        });
    }
    let ref_name = format!("refs/heads/{branch}");
    let exists = git(dir, &["show-ref", "--verify", "--quiet", &ref_name]);
    let res = if exists.ok {
        git(dir, &["checkout", branch])
    } else {
        git(dir, &["checkout", "-b", branch])
    };
    let output = combine_outputs(&[current.output, res.output]);
    json!({
        "ok": res.ok,
        "branch": branch,
        "output": output,
    })
}

fn git_merge_base(args: &Value) -> Value {
    let dir = arg_str(args, "dir").unwrap_or("");
    let a = arg_str(args, "a").unwrap_or("");
    let b = arg_str(args, "b").unwrap_or("");
    let res = git(dir, &["merge-base", a, b]);
    json!({
        "ok": res.ok,
        "merge_base": res.stdout.trim(),
        "output": res.output,
    })
}

fn git_count_commits(args: &Value) -> Value {
    let dir = arg_str(args, "dir").unwrap_or("");
    let base = arg_str(args, "base").unwrap_or("");
    let tip = arg_str(args, "tip").unwrap_or("");
    let range = format!("{base}..{tip}");
    let res = git(dir, &["rev-list", "--count", &range]);
    let parsed = res.stdout.trim().parse::<i64>();
    let ok = res.ok && parsed.is_ok();
    json!({
        "ok": ok,
        "count": parsed.unwrap_or(0),
        "output": res.output,
    })
}

fn git_diff_name_only(args: &Value) -> Value {
    let dir = arg_str(args, "dir").unwrap_or("");
    let from = arg_str(args, "from").unwrap_or("");
    let to = arg_str(args, "to").unwrap_or("");
    let res = git(dir, &["diff", "--name-only", from, to]);
    json!({
        "ok": res.ok,
        "paths": line_paths(&res.stdout),
        "output": res.output,
    })
}

fn git_merge_apply(args: &Value) -> Value {
    let dir = arg_str(args, "dir").unwrap_or("");
    let branch = arg_str(args, "branch").unwrap_or("");
    let squash = arg_bool(args, "squash");
    let res = if squash {
        git(dir, &["merge", "--squash", branch])
    } else {
        git(dir, &["merge", "--no-ff", "--no-commit", branch])
    };
    json!({ "ok": res.ok, "output": res.output })
}

fn git_rebase_branch(args: &Value) -> Value {
    let dir = arg_str(args, "dir").unwrap_or("");
    let branch = arg_str(args, "branch").unwrap_or("");
    let onto = arg_str(args, "onto").unwrap_or("");
    let checkout = git(dir, &["checkout", "--detach", branch]);
    if !checkout.ok {
        return json!({ "ok": false, "output": checkout.output });
    }
    let rebase = git(dir, &["rebase", onto]);
    let output = combine_outputs(&[checkout.output, rebase.output]);
    json!({ "ok": rebase.ok, "output": output })
}

fn git_conflicted_files(args: &Value) -> Value {
    let dir = arg_str(args, "dir").unwrap_or("");
    let res = git(dir, &["diff", "--name-only", "--diff-filter=U"]);
    json!({
        "ok": res.ok,
        "files": line_paths(&res.stdout),
        "output": res.output,
    })
}

fn git_abort(args: &Value) -> Value {
    let dir = arg_str(args, "dir").unwrap_or("");
    let mode = arg_str(args, "mode").unwrap_or("");
    let res = match mode {
        "merge" => git(dir, &["merge", "--abort"]),
        "rebase" => git(dir, &["rebase", "--abort"]),
        _ => {
            return json!({
                "ok": false,
                "output": "",
                "error": "mode must be merge or rebase",
            })
        }
    };
    json!({ "ok": res.ok, "output": res.output })
}

fn git_commit(args: &Value) -> Value {
    let dir = arg_str(args, "dir").unwrap_or("");
    let message = arg_str(args, "message").unwrap_or("");
    let mut envs: Vec<(&str, &str)> = Vec::new();
    if std::env::var_os("GIT_AUTHOR_NAME").is_none() {
        envs.push(("GIT_AUTHOR_NAME", "opencode-board"));
    }
    if std::env::var_os("GIT_COMMITTER_NAME").is_none() {
        envs.push(("GIT_COMMITTER_NAME", "opencode-board"));
    }
    if std::env::var_os("GIT_AUTHOR_EMAIL").is_none() {
        envs.push(("GIT_AUTHOR_EMAIL", "board@local"));
    }
    if std::env::var_os("GIT_COMMITTER_EMAIL").is_none() {
        envs.push(("GIT_COMMITTER_EMAIL", "board@local"));
    }
    let res = git_with_env(dir, &["commit", "-m", message], &envs);
    json!({ "ok": res.ok, "output": res.output })
}

fn git_stash_paths(args: &Value) -> Value {
    let dir = arg_str(args, "dir").unwrap_or("");
    let message = arg_str(args, "message").unwrap_or("");
    let paths = arg_strings(args, "paths");
    let mut owned: Vec<String> = vec![
        "stash".to_owned(),
        "push".to_owned(),
        "-u".to_owned(),
        "-m".to_owned(),
        message.to_owned(),
        "--".to_owned(),
    ];
    owned.extend(paths);
    let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
    let res = git(dir, &refs);
    json!({ "ok": res.ok, "output": res.output })
}

fn git_clean_paths(args: &Value) -> Value {
    let dir = arg_str(args, "dir").unwrap_or("");
    let paths = arg_strings(args, "paths");
    let mut outputs: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    for path in &paths {
        let tracked = git(dir, &["ls-files", "--error-unmatch", "--", path]);
        if tracked.ok {
            let restore = git(dir, &["restore", "--staged", "--worktree", "--", path]);
            if !restore.output.is_empty() {
                outputs.push(restore.output.clone());
            }
            if !restore.ok {
                errors.push(format!("could not restore tracked path {path}"));
            }
        } else {
            let full = if Path::new(path).is_absolute() {
                PathBuf::from(path)
            } else {
                Path::new(dir).join(path)
            };
            if full.exists() {
                let removed = if full.is_dir() {
                    fs::remove_dir_all(&full)
                } else {
                    fs::remove_file(&full)
                };
                if let Err(err) = removed {
                    errors.push(format!("could not remove untracked path {path}: {err}"));
                }
            }
        }
    }
    let mut object = Map::new();
    object.insert("ok".to_owned(), Value::Bool(errors.is_empty()));
    object.insert(
        "output".to_owned(),
        Value::String(combine_outputs(&outputs)),
    );
    if !errors.is_empty() {
        object.insert("error".to_owned(), Value::String(errors.join("; ")));
    }
    Value::Object(object)
}

fn git_merge_ff_only(args: &Value) -> Value {
    let dir = arg_str(args, "dir").unwrap_or("");
    let commit = arg_str(args, "commit").unwrap_or("");
    let res = git(dir, &["merge", "--ff-only", commit]);
    json!({ "ok": res.ok, "output": res.output })
}

fn git_worktree_add_detached(args: &Value) -> Value {
    let main_dir = arg_str(args, "main_dir").unwrap_or("");
    let id8 = arg_str(args, "id8").unwrap_or("");
    let head = arg_str(args, "head").unwrap_or("");
    let landing_dir = landing_dir_for(main_dir, id8);
    let path = landing_dir.display().to_string();
    if let Some(parent) = landing_dir.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let res = git(main_dir, &["worktree", "add", "--detach", &path, head]);
    json!({
        "ok": res.ok,
        "path": path,
        "output": res.output,
    })
}

fn git_worktree_remove(args: &Value) -> Value {
    let main_dir = arg_str(args, "main_dir").unwrap_or("");
    let landing_dir = arg_str(args, "landing_dir").unwrap_or("");
    let mut outputs: Vec<String> = Vec::new();
    let remove = git(main_dir, &["worktree", "remove", "--force", landing_dir]);
    outputs.push(remove.output);
    let path = Path::new(landing_dir);
    if path.exists() {
        if path.is_dir() {
            let _ = fs::remove_dir_all(path);
        } else {
            let _ = fs::remove_file(path);
        }
    }
    let prune = git(main_dir, &["worktree", "prune"]);
    outputs.push(prune.output);
    json!({
        "ok": true,
        "output": combine_outputs(&outputs),
    })
}

/// Execute one fixed deterministic host operation and return its structured
/// JSON result (the exact shape the host `board host-op` CLI prints as `result`).
pub fn run_host_operation(operation: &str, args: &Value) -> Value {
    match operation {
        "fs_stat" => fs_stat(args),
        "fs_read_text" => fs_read_text(args),
        "fs_write_text" => fs_write_text(args),
        "landing_layout" => landing_layout(args),
        "git_is_repo" => git_is_repo(args),
        "git_head" => git_head(args),
        "git_branch" => git_branch(args),
        "git_status" => git_status(args),
        "git_checkout_branch" => git_checkout_branch(args),
        "git_ensure_branch" => git_ensure_branch(args),
        "git_merge_base" => git_merge_base(args),
        "git_count_commits" => git_count_commits(args),
        "git_diff_name_only" => git_diff_name_only(args),
        "git_merge_apply" => git_merge_apply(args),
        "git_rebase_branch" => git_rebase_branch(args),
        "git_conflicted_files" => git_conflicted_files(args),
        "git_abort" => git_abort(args),
        "git_commit" => git_commit(args),
        "git_stash_paths" => git_stash_paths(args),
        "git_clean_paths" => git_clean_paths(args),
        "git_merge_ff_only" => git_merge_ff_only(args),
        "git_worktree_add_detached" => git_worktree_add_detached(args),
        "git_worktree_remove" => git_worktree_remove(args),
        other => json!({
            "ok": false,
            "error": format!("unknown host operation: {other}"),
        }),
    }
}

/// Legacy fixture: execute the operation described by an old `board-workflow`
/// host-operation block and POST the authenticated structured callback to its
/// `callback_url` (kept for fake-server prompt handlers; production uses the
/// session shell API instead).
pub async fn spawn_fake_host_operation(block: Value) {
    let operation = block
        .get("operation")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let args = block.get("args").cloned().unwrap_or_else(|| json!({}));
    let started = std::time::Instant::now();
    let result = run_host_operation(&operation, &args);
    let duration_ms = started.elapsed().as_millis() as i64;
    let exit_code = if result.get("ok").and_then(Value::as_bool) == Some(false) {
        1
    } else {
        0
    };
    let callback_url = block
        .get("callback_url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if callback_url.is_empty() {
        return;
    }
    let token = block
        .get("token")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let body = json!({
        "run_id": block.get("run_id").cloned().unwrap_or(Value::Null),
        "card_id": block.get("card_id").cloned().unwrap_or(Value::Null),
        "project_id": block.get("project_id").cloned().unwrap_or(Value::Null),
        "operation": operation,
        "args": args,
        "exit_code": exit_code,
        "stdout": "",
        "stderr": "",
        "duration_ms": duration_ms,
        "timed_out": false,
        "result": result,
    });
    let _ = reqwest::Client::new()
        .post(&callback_url)
        .bearer_auth(&token)
        .json(&body)
        .send()
        .await;
}

/// Split a POSIX shell command into simple words, supporting single-quoted
/// segments and the `'\\''` escape used by `shell_quote_assignment`.
fn split_shell_words(input: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut in_single = false;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            continue;
        }
        match ch {
            '\'' => {
                in_single = true;
                in_word = true;
            }
            '\\' => {
                if let Some(next) = chars.next() {
                    current.push(next);
                    in_word = true;
                }
            }
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut current));
                    in_word = false;
                }
            }
            c => {
                current.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        words.push(current);
    }
    words
}

/// Parse a `board host-op <operation> --args-json <json>` shell command issued
/// by the board through the OpenCode session shell API.
pub fn parse_host_op_command(command: &str) -> Option<(String, Value)> {
    let words = split_shell_words(command.trim());
    if words.len() < 5 || words[0] != "board" || words[1] != "host-op" {
        return None;
    }
    let mut operation: Option<String> = None;
    let mut args: Option<Value> = None;
    let mut index = 2;
    while index < words.len() {
        match words[index].as_str() {
            "--args-json" => {
                args = words
                    .get(index + 1)
                    .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
                index += 2;
            }
            other => {
                if operation.is_none() && !other.starts_with('-') {
                    operation = Some(other.to_owned());
                }
                index += 1;
            }
        }
    }
    Some((operation?, args.unwrap_or_else(|| json!({}))))
}

/// Envelope printed by `board host-op` for a structured operation result.
pub fn host_op_result_envelope(result: Value) -> String {
    json!({ "ok": true, "result": result }).to_string()
}

/// PATH with this repository's `tools/` directory prepended so fake OpenCode
/// session shells can run the real `board host-op` CLI.
pub fn shell_path_with_board_cli() -> String {
    let tools = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tools");
    match std::env::var("PATH") {
        Ok(existing) if !existing.is_empty() => {
            format!("{}:{existing}", tools.display())
        }
        _ => tools.display().to_string(),
    }
}
