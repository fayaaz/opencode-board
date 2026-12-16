//! Host bridge: the single place the board touches host-side git, project,
//! agent-file and landing configuration state.
//!
//! The board container is a pure control plane: it never reads or writes
//! host project/worktree files itself. `HostBridgeMode::Local` keeps direct
//! process execution for unit/integration tests and local development (the
//! board and the projects share a filesystem there). `HostBridgeMode::Opencode`
//! dispatches a structured operation to a host OpenCode session through the
//! `opencode-board` plugin and waits for the authenticated one-shot callback
//! (`POST /api/host-operations/{run_id}/complete`), reusing the workflow
//! command callback pattern (one-time per-run bearer token, expiry, duplicate
//! rejection, timeout cleanup).
//!
//! Filesystem, project probe, agent discovery/copy and landing configuration
//! reads/writes run through the same runner (`fs.*`, `project.probe`,
//! `agents.*`), so `src/lib.rs` never touches project/worktree files itself.

use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use serde_json::{json, Value};
use sqlx::Row;

use crate::{AppState, HostBridgeMode};

/// Default timeout for one host operation round trip (dispatch + callback).
pub const HOST_OPERATION_TIMEOUT_SECS: u64 = 300;
/// Upper bound for the structured result accepted from the host callback.
pub const HOST_OPERATION_MAX_RESULT_BYTES: usize = 2 * 1024 * 1024;

/// Scope and session information carried by one host operation.
#[derive(Clone, Debug)]
pub struct HostOperationContext {
    /// Board project id; empty only when no project context exists yet.
    pub project_id: String,
    pub card_id: Option<String>,
    /// Implementer card session to reuse when usable.
    pub session_id: Option<String>,
    /// Directory for a short-lived host session when no card session is usable.
    pub session_directory: String,
    pub timeout_secs: u64,
}

impl HostOperationContext {
    pub fn scoped(
        project_id: &str,
        card_id: Option<&str>,
        session_id: Option<&str>,
        session_directory: &str,
    ) -> Self {
        Self {
            project_id: project_id.to_owned(),
            card_id: card_id.map(str::to_owned),
            session_id: session_id.map(str::to_owned),
            session_directory: session_directory.to_owned(),
            timeout_secs: HOST_OPERATION_TIMEOUT_SECS,
        }
    }

    pub fn for_project(project_id: &str, session_directory: &str) -> Self {
        Self::scoped(project_id, None, None, session_directory)
    }

    pub fn for_card(
        project_id: &str,
        card_id: &str,
        session_id: Option<&str>,
        session_directory: &str,
    ) -> Self {
        Self::scoped(project_id, Some(card_id), session_id, session_directory)
    }

    pub fn with_timeout_secs(mut self, timeout_secs: u64) -> Self {
        self.timeout_secs = timeout_secs.max(1);
        self
    }
}

/// Run a git command on the host through the configured bridge.
///
/// Returns `(success, combined stdout+stderr)` exactly like the former
/// in-process `run_git`: stdout first, stderr appended (with a separating
/// newline when needed), lossy UTF-8.
pub async fn run_git(
    state: &AppState,
    ctx: &HostOperationContext,
    dir: &str,
    args: &[&str],
) -> (bool, String) {
    match state.host_bridge {
        HostBridgeMode::Local => local_run_git(dir, args).await,
        HostBridgeMode::Opencode => {
            let params = json!({ "dir": dir, "args": args });
            match run_host_operation(state, ctx, "git", params).await {
                Ok(result) => {
                    let success = result
                        .get("success")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let output = result
                        .get("output")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    (success, output)
                }
                Err(err) => (false, err),
            }
        }
    }
}

/// Direct git execution for local mode. This preserves the previous
/// `run_git` behaviour byte for byte: `git -C <dir> <args>`, default commit
/// identity only when the environment has none, stdout+stderr combined.
async fn local_run_git(dir: &str, args: &[&str]) -> (bool, String) {
    let mut command = tokio::process::Command::new("git");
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
    match command.output().await {
        Ok(output) => {
            let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&output.stderr);
            if !stderr.is_empty() {
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str(&stderr);
            }
            (output.status.success(), combined)
        }
        Err(err) => (false, format!("failed to run git: {err}")),
    }
}

/// Lexically normalise a path (resolve `.`/`..`, make it absolute) without
/// touching the filesystem. Used as the fallback when canonicalization fails
/// (a path that does not exist yet) so both bridge modes agree.
pub fn normalize_absolute_path(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::RootDir => out.push("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push("/");
    }
    out
}

/// `realpath` when it exists, else the lexical normalization (the former
/// `canonicalize_or_normalize` behaviour).
fn local_canonicalize_or_normalize(path: &Path) -> String {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| normalize_absolute_path(path))
        .display()
        .to_string()
}

/// The host's view of a project directory (see `project.probe`).
#[derive(Clone, Debug, Default)]
pub struct HostProjectProbe {
    /// Real path when it exists, otherwise the lexically normalized path.
    pub canonical: String,
    pub under_root: bool,
    /// Part of the probe protocol; callers currently only need git-ness.
    #[allow(dead_code)]
    pub exists: bool,
    #[allow(dead_code)]
    pub is_dir: bool,
    pub is_git: bool,
}

/// One directory entry returned by `fs.list_dir`.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct HostDirEntry {
    pub name: String,
    pub is_file: bool,
    pub is_dir: bool,
}

/// One `.md` agent file returned by `agents.list` (content read host-side).
#[derive(Clone, Debug)]
pub struct HostAgentFile {
    pub slug: String,
    pub file: String,
    pub content: Option<String>,
    pub error: Option<String>,
}

/// A host operation whose `result` carries a structured `ok:false` (the plugin
/// reports filesystem failures that way) is an error for the caller too.
fn host_result_ok(result: &Value) -> Result<(), String> {
    if result.get("ok").and_then(Value::as_bool) == Some(false) {
        return Err(result
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("host operation reported a failure")
            .to_owned());
    }
    Ok(())
}

fn result_string(result: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| result.get(*key).and_then(Value::as_str))
        .map(str::to_owned)
}

fn result_bool(result: &Value, key: &str) -> Option<bool> {
    result.get(key).and_then(Value::as_bool)
}

/// Read a host file. Missing files are errors (see `fs_read_file_optional`).
pub async fn fs_read_file(
    state: &AppState,
    ctx: &HostOperationContext,
    path: &str,
) -> Result<String, String> {
    match state.host_bridge {
        HostBridgeMode::Local => tokio::fs::read_to_string(path)
            .await
            .map_err(|err| err.to_string()),
        HostBridgeMode::Opencode => {
            let result =
                run_host_operation(state, ctx, "fs.read_file", json!({ "path": path })).await?;
            host_result_ok(&result)?;
            result_string(&result, &["content", "text"])
                .ok_or_else(|| format!("host fs.read_file returned no content for {path}"))
        }
    }
}

/// Read a host file, returning `None` when it does not exist.
#[allow(dead_code)]
pub async fn fs_read_file_optional(
    state: &AppState,
    ctx: &HostOperationContext,
    path: &str,
) -> Result<Option<String>, String> {
    match state.host_bridge {
        HostBridgeMode::Local => match tokio::fs::read_to_string(path).await {
            Ok(content) => Ok(Some(content)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.to_string()),
        },
        HostBridgeMode::Opencode => {
            if !fs_exists(state, ctx, path).await {
                return Ok(None);
            }
            fs_read_file(state, ctx, path).await.map(Some)
        }
    }
}

pub async fn fs_exists(state: &AppState, ctx: &HostOperationContext, path: &str) -> bool {
    match state.host_bridge {
        HostBridgeMode::Local => Path::new(path).exists(),
        HostBridgeMode::Opencode => {
            match run_host_operation(state, ctx, "fs.exists", json!({ "path": path })).await {
                Ok(result) => result_bool(&result, "exists").unwrap_or(false),
                Err(err) => {
                    tracing::warn!("host fs.exists failed for {path}: {err}");
                    false
                }
            }
        }
    }
}

#[allow(dead_code)]
pub async fn fs_is_file(state: &AppState, ctx: &HostOperationContext, path: &str) -> bool {
    match state.host_bridge {
        HostBridgeMode::Local => Path::new(path).is_file(),
        HostBridgeMode::Opencode => {
            match run_host_operation(state, ctx, "fs.is_file", json!({ "path": path })).await {
                Ok(result) => result_bool(&result, "is_file").unwrap_or(false),
                Err(err) => {
                    tracing::warn!("host fs.is_file failed for {path}: {err}");
                    false
                }
            }
        }
    }
}

pub async fn fs_is_dir(state: &AppState, ctx: &HostOperationContext, path: &str) -> bool {
    match state.host_bridge {
        HostBridgeMode::Local => Path::new(path).is_dir(),
        HostBridgeMode::Opencode => {
            match run_host_operation(state, ctx, "fs.is_dir", json!({ "path": path })).await {
                Ok(result) => result_bool(&result, "is_dir").unwrap_or(false),
                Err(err) => {
                    tracing::warn!("host fs.is_dir failed for {path}: {err}");
                    false
                }
            }
        }
    }
}

/// Canonicalize a host path, falling back to the lexical normalization when it
/// does not exist (never failing, mirroring the former local helper).
#[allow(dead_code)]
pub async fn fs_canonicalize(state: &AppState, ctx: &HostOperationContext, path: &str) -> String {
    match state.host_bridge {
        HostBridgeMode::Local => local_canonicalize_or_normalize(Path::new(path)),
        HostBridgeMode::Opencode => {
            match run_host_operation(state, ctx, "fs.canonicalize", json!({ "path": path })).await {
                Ok(result) => {
                    result_string(&result, &["canonical"]).unwrap_or_else(|| path.to_owned())
                }
                Err(err) => {
                    tracing::warn!("host fs.canonicalize failed for {path}: {err}");
                    path.to_owned()
                }
            }
        }
    }
}

#[allow(dead_code)]
pub async fn fs_list_dir(
    state: &AppState,
    ctx: &HostOperationContext,
    path: &str,
) -> Result<Vec<HostDirEntry>, String> {
    match state.host_bridge {
        HostBridgeMode::Local => {
            let mut entries = Vec::new();
            let mut dir = tokio::fs::read_dir(path)
                .await
                .map_err(|err| err.to_string())?;
            while let Some(entry) = dir.next_entry().await.map_err(|err| err.to_string())? {
                let file_type = entry.file_type().await.map_err(|err| err.to_string())?;
                entries.push(HostDirEntry {
                    name: entry.file_name().to_string_lossy().into_owned(),
                    is_file: file_type.is_file(),
                    is_dir: file_type.is_dir(),
                });
            }
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(entries)
        }
        HostBridgeMode::Opencode => {
            let result =
                run_host_operation(state, ctx, "fs.list_dir", json!({ "path": path })).await?;
            host_result_ok(&result)?;
            let mut entries = Vec::new();
            if let Some(items) = result.get("entries").and_then(Value::as_array) {
                for item in items {
                    if let Some(name) = item.as_str() {
                        entries.push(HostDirEntry {
                            name: name.to_owned(),
                            is_file: false,
                            is_dir: false,
                        });
                    } else if let Some(name) = item.get("name").and_then(Value::as_str) {
                        entries.push(HostDirEntry {
                            name: name.to_owned(),
                            is_file: item
                                .get("is_file")
                                .and_then(Value::as_bool)
                                .or_else(|| {
                                    (item.get("type").and_then(Value::as_str) == Some("file"))
                                        .then_some(true)
                                })
                                .unwrap_or(false),
                            is_dir: item
                                .get("is_dir")
                                .and_then(Value::as_bool)
                                .or_else(|| {
                                    (item.get("type").and_then(Value::as_str) == Some("dir"))
                                        .then_some(true)
                                })
                                .unwrap_or(false),
                        });
                    }
                }
            }
            Ok(entries)
        }
    }
}

#[allow(dead_code)]
pub async fn fs_write_file(
    state: &AppState,
    ctx: &HostOperationContext,
    path: &str,
    content: &str,
) -> Result<(), String> {
    match state.host_bridge {
        HostBridgeMode::Local => tokio::fs::write(path, content)
            .await
            .map_err(|err| err.to_string()),
        HostBridgeMode::Opencode => {
            let result = run_host_operation(
                state,
                ctx,
                "fs.write_file",
                json!({ "path": path, "content": content }),
            )
            .await?;
            host_result_ok(&result)
        }
    }
}

#[allow(dead_code)]
pub async fn fs_make_dirs(
    state: &AppState,
    ctx: &HostOperationContext,
    path: &str,
) -> Result<(), String> {
    match state.host_bridge {
        HostBridgeMode::Local => tokio::fs::create_dir_all(path)
            .await
            .map_err(|err| err.to_string()),
        HostBridgeMode::Opencode => {
            let result =
                run_host_operation(state, ctx, "fs.create_dir_all", json!({ "path": path }))
                    .await?;
            host_result_ok(&result)
        }
    }
}

#[allow(dead_code)]
pub async fn fs_remove_path(
    state: &AppState,
    ctx: &HostOperationContext,
    path: &str,
    recursive: bool,
) -> Result<(), String> {
    match state.host_bridge {
        HostBridgeMode::Local => {
            let target = Path::new(path);
            if target.is_dir() {
                if recursive {
                    tokio::fs::remove_dir_all(path)
                        .await
                        .map_err(|err| err.to_string())
                } else {
                    tokio::fs::remove_dir(path)
                        .await
                        .map_err(|err| err.to_string())
                }
            } else if target.exists() {
                tokio::fs::remove_file(path)
                    .await
                    .map_err(|err| err.to_string())
            } else {
                Ok(())
            }
        }
        HostBridgeMode::Opencode => {
            let result = run_host_operation(
                state,
                ctx,
                "fs.remove_path",
                json!({ "path": path, "recursive": recursive }),
            )
            .await?;
            host_result_ok(&result)
        }
    }
}

/// Probe a project directory on the host: canonical path, whether it is under
/// one of `roots`, existence, directory-ness and git-ness.
pub async fn project_probe(
    state: &AppState,
    ctx: &HostOperationContext,
    path: &str,
    roots: &[String],
) -> Result<HostProjectProbe, String> {
    match state.host_bridge {
        HostBridgeMode::Local => {
            let canonical = local_canonicalize_or_normalize(Path::new(path));
            let canonical_path = PathBuf::from(&canonical);
            let under_root = roots.iter().any(|root| {
                let root_path = std::fs::canonicalize(root)
                    .unwrap_or_else(|_| normalize_absolute_path(Path::new(root)));
                canonical_path.starts_with(&root_path)
            });
            let dir = Path::new(path);
            Ok(HostProjectProbe {
                canonical,
                under_root,
                exists: dir.exists(),
                is_dir: dir.is_dir(),
                is_git: dir.join(".git").exists(),
            })
        }
        HostBridgeMode::Opencode => {
            let result = run_host_operation(
                state,
                ctx,
                "project.probe",
                json!({ "path": path, "roots": roots }),
            )
            .await?;
            host_result_ok(&result)?;
            let canonical = result_string(&result, &["canonical"])
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| path.to_owned());
            // Mirror the local check exactly: no configured roots means no
            // directory is allowed, never "allow everything", and the
            // comparison is component-wise (not a string prefix).
            let under_root = result_bool(&result, "under_root").unwrap_or_else(|| {
                let canonical_path = Path::new(&canonical);
                roots
                    .iter()
                    .any(|root| canonical_path.starts_with(Path::new(root)))
            });
            Ok(HostProjectProbe {
                canonical,
                under_root,
                exists: result_bool(&result, "exists").unwrap_or(false),
                is_dir: result_bool(&result, "is_dir").unwrap_or(false),
                is_git: result_bool(&result, "is_git").unwrap_or(false),
            })
        }
    }
}

/// List the project's `.opencode/agents/*.md` files with their host contents.
pub async fn agents_list(
    state: &AppState,
    ctx: &HostOperationContext,
    project_dir: &str,
) -> Result<Vec<HostAgentFile>, String> {
    match state.host_bridge {
        HostBridgeMode::Local => {
            let agents_dir = Path::new(project_dir).join(".opencode").join("agents");
            let mut files: Vec<HostAgentFile> = Vec::new();
            if let Ok(entries) = std::fs::read_dir(&agents_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().map(|ext| ext == "md").unwrap_or(false) {
                        let slug = path
                            .file_stem()
                            .map(|stem| stem.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        let file = path.display().to_string();
                        match std::fs::read_to_string(&path) {
                            Ok(content) => files.push(HostAgentFile {
                                slug,
                                file,
                                content: Some(content),
                                error: None,
                            }),
                            Err(err) => files.push(HostAgentFile {
                                slug,
                                file,
                                content: None,
                                error: Some(err.to_string()),
                            }),
                        }
                    }
                }
            }
            files.sort_by(|a, b| a.file.cmp(&b.file));
            Ok(files)
        }
        HostBridgeMode::Opencode => {
            let result = run_host_operation(
                state,
                ctx,
                "agents.list",
                json!({ "project_dir": project_dir }),
            )
            .await?;
            host_result_ok(&result)?;
            let mut files = Vec::new();
            if let Some(items) = result.get("agents").and_then(Value::as_array) {
                for item in items {
                    let file = result_string(item, &["file", "path"]).unwrap_or_default();
                    if file.is_empty() {
                        continue;
                    }
                    let slug = result_string(item, &["slug", "name"]).unwrap_or_else(|| {
                        Path::new(&file)
                            .file_stem()
                            .map(|stem| stem.to_string_lossy().into_owned())
                            .unwrap_or_default()
                    });
                    let content = result_string(item, &["content", "text"]);
                    let (content, error) = match content {
                        Some(content) => (Some(content), None),
                        None => match fs_read_file(state, ctx, &file).await {
                            Ok(content) => (Some(content), None),
                            Err(err) => (None, Some(err)),
                        },
                    };
                    files.push(HostAgentFile {
                        slug,
                        file,
                        content,
                        error,
                    });
                }
            }
            files.sort_by(|a, b| a.file.cmp(&b.file));
            Ok(files)
        }
    }
}

/// Copy the project's agent definition files into a worktree, validating that
/// the assigned agent's file exists first (same semantics as the former
/// local-only helper).
pub async fn agents_copy(
    state: &AppState,
    ctx: &HostOperationContext,
    project_dir: &str,
    worktree_dir: &str,
    assigned_source: Option<&str>,
) -> Result<(), String> {
    match state.host_bridge {
        HostBridgeMode::Local => local_agents_copy(project_dir, worktree_dir, assigned_source),
        HostBridgeMode::Opencode => {
            let assigned = assigned_source
                .map(str::trim)
                .filter(|source| !source.is_empty());
            let mut params = json!({
                "project_dir": project_dir,
                "worktree_dir": worktree_dir,
            });
            if let Some(assigned) = assigned {
                params["assigned_source"] = json!(assigned);
            }
            let result = run_host_operation(state, ctx, "agents.copy", params).await?;
            host_result_ok(&result)
        }
    }
}

fn local_agents_copy(
    project_directory: &str,
    worktree_directory: &str,
    assigned_agent_file_path: Option<&str>,
) -> Result<(), String> {
    if let Some(source) = assigned_agent_file_path
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !Path::new(source).exists() {
            return Err(format!("agent file missing: {source}"));
        }
    }
    let src_dir = Path::new(project_directory)
        .join(".opencode")
        .join("agents");
    if !src_dir.exists() {
        return Ok(());
    }
    let mut files: Vec<PathBuf> = Vec::new();
    let entries = std::fs::read_dir(&src_dir)
        .map_err(|e| format!("failed to copy agent file from {}: {e}", src_dir.display()))?;
    for entry in entries {
        let entry = entry
            .map_err(|e| format!("failed to copy agent file from {}: {e}", src_dir.display()))?;
        let path = entry.path();
        let is_md = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext == "md");
        if is_md && path.is_file() {
            files.push(path);
        }
    }
    if files.is_empty() {
        return Ok(());
    }
    let dest_dir = Path::new(worktree_directory)
        .join(".opencode")
        .join("agents");
    std::fs::create_dir_all(&dest_dir)
        .map_err(|e| format!("failed to copy agent file into {}: {e}", dest_dir.display()))?;
    for src in &files {
        let Some(file_name) = src.file_name() else {
            continue;
        };
        let dest = dest_dir.join(file_name);
        std::fs::copy(src, &dest)
            .map_err(|e| format!("failed to copy agent file {}: {e}", src.display()))?;
    }
    Ok(())
}

/// Dispatch one structured operation to the host and wait for its
/// authenticated callback, returning the operation's `result` JSON.
///
/// The board generates a run id and a one-time 32-byte token (only its
/// SHA-256 hash is stored), resolves a host session (the usable implementer
/// card session, else a short-lived one), sends the `board-host-operation`
/// prompt block, and waits up to the context timeout. A timeout invalidates
/// the run and interrupts/removes the session so waiters are always released.
pub async fn run_host_operation(
    state: &AppState,
    ctx: &HostOperationContext,
    operation: &str,
    params: Value,
) -> Result<Value, String> {
    let timeout_secs = ctx.timeout_secs.max(1);
    let run_id = uuid::Uuid::new_v4().to_string();
    let token = crate::hex_encode(&crate::random_bytes::<32>());
    let token_hash = crate::sha256_hex(token.as_bytes());
    let now_dt = chrono::Utc::now();
    let now = now_dt.to_rfc3339();
    let expires_at = (now_dt + chrono::Duration::seconds(timeout_secs as i64 + 60)).to_rfc3339();
    let request_json = json!({
        "operation": operation,
        "params": params,
        "card_id": ctx.card_id,
        "project_id": ctx.project_id,
    })
    .to_string();
    sqlx::query(
        "INSERT INTO host_operation_runs \
         (id, token_hash, card_id, project_id, operation, request_json, timeout_secs, \
          status, created_at, expires_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, 'pending', ?, ?)",
    )
    .bind(&run_id)
    .bind(&token_hash)
    .bind(ctx.card_id.as_deref())
    .bind(&ctx.project_id)
    .bind(operation)
    .bind(&request_json)
    .bind(timeout_secs as i64)
    .bind(&now)
    .bind(&expires_at)
    .execute(&state.pool)
    .await
    .map_err(|err| format!("could not record host operation run: {err}"))?;

    let resolved = match resolve_host_session(state, ctx).await {
        Ok(resolved) => resolved,
        Err(err) => {
            invalidate_host_operation_run(&state.pool, &run_id, "failed").await;
            return Err(err);
        }
    };
    let session_id = resolved.session_id;
    let ephemeral_session = resolved.ephemeral;
    let _ = sqlx::query("UPDATE host_operation_runs SET session_id = ? WHERE id = ?")
        .bind(&session_id)
        .bind(&run_id)
        .execute(&state.pool)
        .await;

    // Register the waiter before prompting so an immediate callback cannot
    // race ahead of the wait loop.
    let (tx, mut rx) = tokio::sync::watch::channel(());
    {
        let mut waiters = state.host_operation_waiters.lock().await;
        waiters.insert(run_id.clone(), tx);
    }

    let board_url = state.board_url.trim_end_matches('/');
    let callback_url = format!("{board_url}/api/host-operations/{run_id}/complete");
    let prompt = host_operation_prompt(
        &run_id,
        &token,
        board_url,
        &callback_url,
        ctx,
        operation,
        &params,
    );
    if let Err(err) = state
        .oc_post(
            &format!("/api/session/{session_id}/prompt"),
            &json!({ "text": prompt }),
        )
        .await
    {
        let mut waiters = state.host_operation_waiters.lock().await;
        waiters.remove(&run_id);
        drop(waiters);
        invalidate_host_operation_run(&state.pool, &run_id, "failed").await;
        if ephemeral_session {
            crate::cleanup_workflow_session(state, &session_id).await;
        }
        return Err(format!(
            "could not send host operation {operation} to host OpenCode session {session_id}: \
             {err} (ensure the opencode-board plugin with host bridge support is installed \
             and active in the host OpenCode service)"
        ));
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
    let mut timed_out = false;
    let mut final_row: Option<(String, Option<String>, Option<String>)> = None;
    loop {
        match sqlx::query(
            "SELECT status, response_json, error FROM host_operation_runs WHERE id = ?",
        )
        .bind(&run_id)
        .fetch_optional(&state.pool)
        .await
        {
            Ok(Some(row)) => {
                let status: String = row.get("status");
                if status != "pending" {
                    let response_json: Option<String> = row.try_get("response_json").ok().flatten();
                    let error: Option<String> = row.try_get("error").ok().flatten();
                    final_row = Some((status, response_json, error));
                    break;
                }
            }
            Ok(None) => {
                final_row = Some(("missing".to_owned(), None, None));
                break;
            }
            Err(err) => {
                tracing::error!("host operation run {run_id}: status query failed: {err}");
            }
        }
        let now_instant = tokio::time::Instant::now();
        if now_instant >= deadline {
            timed_out = true;
            break;
        }
        let remaining = deadline.saturating_duration_since(now_instant);
        let sleep_for = remaining.min(Duration::from_millis(100));
        tokio::select! {
            _ = tokio::time::sleep(sleep_for) => {}
            _ = rx.changed() => {}
        }
    }
    {
        let mut waiters = state.host_operation_waiters.lock().await;
        waiters.remove(&run_id);
    }

    if timed_out {
        invalidate_host_operation_run(&state.pool, &run_id, "timed_out").await;
        if ephemeral_session {
            crate::cleanup_workflow_session(state, &session_id).await;
        } else {
            let _ = state
                .oc_post(&format!("/api/session/{session_id}/interrupt"), &json!({}))
                .await;
        }
        return Err(format!(
            "host operation {operation} timed out after {timeout_secs} second(s) \
             (run {run_id}); the operation was not completed by the host bridge"
        ));
    }

    if ephemeral_session {
        crate::cleanup_workflow_session(state, &session_id).await;
    }

    let Some((status, response_json, error)) = final_row else {
        return Err(format!(
            "host operation run {run_id} ended without a result; ensure the opencode-board \
             plugin with host bridge support is installed and can reach the board callback \
             URL {callback_url}"
        ));
    };
    match status.as_str() {
        "completed" => {
            let payload: Value = response_json
                .as_deref()
                .and_then(|raw| serde_json::from_str(raw).ok())
                .unwrap_or(Value::Null);
            let ok = payload.get("ok").and_then(Value::as_bool).unwrap_or(false);
            if ok {
                Ok(payload.get("result").cloned().unwrap_or(Value::Null))
            } else {
                let message = payload
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or(error)
                    .unwrap_or_else(|| "host operation failed".to_owned());
                Err(format!("host operation {operation} failed: {message}"))
            }
        }
        "timed_out" => Err(format!(
            "host operation {operation} timed out after {timeout_secs} second(s) (run {run_id})"
        )),
        other => Err(format!(
            "host operation run {run_id} did not complete ({other}); ensure the \
             opencode-board plugin with host bridge support is installed and can reach \
             the board callback URL {callback_url}"
        )),
    }
}

struct ResolvedHostSession {
    session_id: String,
    ephemeral: bool,
}

/// Reuse the implementer card session when usable (waiting briefly while it is
/// busy), otherwise create a short-lived host session in the requested
/// directory. Mirrors the workflow-command session policy.
async fn resolve_host_session(
    state: &AppState,
    ctx: &HostOperationContext,
) -> Result<ResolvedHostSession, String> {
    if let Some(reusable) = ctx
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|session_id| !session_id.is_empty())
    {
        match crate::await_workflow_session_availability(state, reusable).await {
            crate::WorkflowSessionAvailability::Usable
            | crate::WorkflowSessionAvailability::Unknown => {
                return Ok(ResolvedHostSession {
                    session_id: reusable.to_owned(),
                    ephemeral: false,
                });
            }
            crate::WorkflowSessionAvailability::Busy => {
                tracing::info!(
                    session_id = reusable,
                    "implementer card session is busy; falling back to a short-lived host session for a host operation"
                );
            }
            crate::WorkflowSessionAvailability::MissingOrArchived => {
                tracing::info!(
                    session_id = reusable,
                    "implementer card session is missing or archived; starting a short-lived host session for a host operation"
                );
            }
        }
    }
    let session_id = crate::create_workflow_host_session(state, &ctx.session_directory).await?;
    Ok(ResolvedHostSession {
        session_id,
        ephemeral: true,
    })
}

/// Invalidate a still-pending host operation run (failure, timeout, expiry) so
/// a late callback is rejected instead of hanging its waiter.
async fn invalidate_host_operation_run(pool: &sqlx::SqlitePool, run_id: &str, status: &str) {
    let now = chrono::Utc::now().to_rfc3339();
    let _ = sqlx::query(
        "UPDATE host_operation_runs SET status = ?, timed_out = 1, \
         consumed_at = ? WHERE id = ? AND status = 'pending' AND consumed_at IS NULL",
    )
    .bind(status)
    .bind(&now)
    .bind(run_id)
    .execute(pool)
    .await;
}

fn host_operation_prompt(
    run_id: &str,
    token: &str,
    board_url: &str,
    callback_url: &str,
    ctx: &HostOperationContext,
    operation: &str,
    params: &Value,
) -> String {
    let block = json!({
        "kind": "board-host-operation",
        "run_id": run_id,
        "token": token,
        "url": board_url,
        "callback_url": callback_url,
        "card_id": ctx.card_id,
        "project_id": ctx.project_id,
        "operation": operation,
        "params": params,
        "timeout_seconds": ctx.timeout_secs,
    });
    // The block is fenced with backticks; file contents, commit messages and
    // conflict-policy prose can themselves contain ``` and would terminate
    // the fence early. `\u0060` is a valid JSON string escape, so consumers
    // still decode the exact same value.
    let block = block.to_string().replace('`', "\\u0060");
    format!(
        "OpenCode Board host operation (run {run_id}, operation: {operation}).\n\n\
         The board container is a pure control plane and cannot read or write host project \
         files directly. Call the native `board_run_host_operation` tool with \
         {{\"run_id\":\"{run_id}\"}}; it executes exactly this operation on the host and \
         reports the structured result to the authenticated callback. Do not modify the \
         operation or its parameters and do not do other work before reporting the result.\n\n\
         ```board-host-operation\n{block}\n```\n"
    )
}

/// Authenticated per-run callback:
/// `POST /api/host-operations/{run_id}/complete`.
///
/// Authorization is the one-time run token from the `board-host-operation`
/// prompt block. The body carries `{run_id, card_id, project_id, operation,
/// ok, result, error, duration_ms, timed_out}`; echoed scope fields must match
/// the stored run. The token is never echoed in an error.
pub(crate) async fn host_operation_callback(
    State(state): State<AppState>,
    AxumPath(run_id): AxumPath<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let Some(raw_token) = crate::bearer_token_from_headers(&headers).filter(|t| !t.is_empty())
    else {
        return Err(crate::unauthorized());
    };
    let row = sqlx::query(
        "SELECT token_hash, card_id, project_id, operation, timeout_secs, status, \
         consumed_at, expires_at FROM host_operation_runs WHERE id = ?",
    )
    .bind(&run_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(crate::internal_error)?
    .ok_or_else(|| {
        (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "host operation run not found" })),
        )
    })?;
    let expected_hash: String = row.get("token_hash");
    let actual_hash = crate::sha256_hex(raw_token.as_bytes());
    if actual_hash != expected_hash {
        return Err(crate::unauthorized());
    }

    let status: String = row.get("status");
    let consumed_at: Option<String> = row.try_get("consumed_at").ok().flatten();
    if status != "pending" || consumed_at.is_some() {
        let message = match status.as_str() {
            "completed" => "duplicate callback: host operation result already received",
            "timed_out" => "host operation run already timed out",
            "expired" => "host operation run expired",
            "abandoned" => "host operation run was abandoned by a board restart",
            "failed" => "host operation run already failed",
            _ => "host operation run is no longer pending",
        };
        let code = if status == "expired" {
            StatusCode::GONE
        } else {
            StatusCode::CONFLICT
        };
        return Err((code, Json(json!({ "error": message }))));
    }
    let now = chrono::Utc::now().to_rfc3339();
    let expires_at: String = row.get("expires_at");
    if expires_at <= now {
        invalidate_host_operation_run(&state.pool, &run_id, "expired").await;
        return Err((
            StatusCode::GONE,
            Json(json!({ "error": "host operation run expired" })),
        ));
    }

    let row_card_id: Option<String> = row.try_get("card_id").ok().flatten();
    let row_project_id: String = row.get("project_id");
    let row_operation: String = row.get("operation");
    let timeout_secs: i64 = row.get("timeout_secs");
    if let Some(field) = crate::callback_scope_mismatch(
        &body,
        &[
            ("run_id", Some(run_id.as_str())),
            ("card_id", row_card_id.as_deref()),
            ("project_id", Some(row_project_id.as_str())),
            ("operation", Some(row_operation.as_str())),
        ],
    ) {
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": format!("callback {field} does not match the host operation run scope")
            })),
        ));
    }

    let ok = match body.get("ok") {
        Some(Value::Bool(flag)) => *flag,
        _ => return Err(crate::bad_request("ok must be a boolean")),
    };
    let timed_out = match body.get("timed_out") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err(crate::bad_request("timed_out must be a boolean")),
    };
    let duration_ms: Option<i64> = match body.get("duration_ms") {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_i64() {
            Some(ms) if ms >= 0 => Some(ms),
            _ => {
                return Err(crate::bad_request(
                    "duration_ms must be a non-negative integer",
                ))
            }
        },
    };
    let error = match body.get("error") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => return Err(crate::bad_request("error must be a string")),
    };
    let result = body.get("result").cloned().unwrap_or(Value::Null);
    if !ok && error.as_deref().unwrap_or("").trim().is_empty() {
        return Err(crate::bad_request("error is required when ok is false"));
    }
    let response_json = json!({
        "ok": ok,
        "result": result,
        "error": error,
        "duration_ms": duration_ms,
        "timed_out": timed_out,
    });
    let serialized = response_json.to_string();
    if serialized.len() > HOST_OPERATION_MAX_RESULT_BYTES {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({ "error": "host operation result exceeds the size limit" })),
        ));
    }

    let completed_at = chrono::Utc::now().to_rfc3339();
    let update = sqlx::query(
        "UPDATE host_operation_runs SET status = 'completed', response_json = ?, \
         error = ?, timed_out = ?, duration_ms = ?, completed_at = ?, consumed_at = ? \
         WHERE id = ? AND status = 'pending' AND consumed_at IS NULL",
    )
    .bind(&serialized)
    .bind(error.as_deref())
    .bind(if timed_out { 1_i64 } else { 0_i64 })
    .bind(duration_ms)
    .bind(&completed_at)
    .bind(&completed_at)
    .bind(&run_id)
    .execute(&state.pool)
    .await
    .map_err(crate::internal_error)?;
    if update.rows_affected() == 0 {
        let current: Option<String> =
            sqlx::query_scalar("SELECT status FROM host_operation_runs WHERE id = ?")
                .bind(&run_id)
                .fetch_optional(&state.pool)
                .await
                .ok()
                .flatten();
        let message = match current.as_deref() {
            Some("completed") => "duplicate callback: host operation result already received",
            Some("timed_out") => "host operation run already timed out",
            Some("expired") => "host operation run expired",
            Some("abandoned") => "host operation run was abandoned by a board restart",
            _ => "host operation run is no longer pending",
        };
        return Err((StatusCode::CONFLICT, Json(json!({ "error": message }))));
    }
    if let Some(tx) = state.host_operation_waiters.lock().await.get(&run_id) {
        let _ = tx.send(());
    }
    Ok(Json(json!({
        "ok": true,
        "run_id": run_id,
        "status": "completed",
        "operation": row_operation,
        "timed_out": timed_out,
        "timeout_seconds": timeout_secs,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_scope_and_timeout_are_explicit() {
        let ctx = HostOperationContext::for_card("proj-1", "card-1", Some("ses-1"), "/work")
            .with_timeout_secs(0);
        assert_eq!(ctx.project_id, "proj-1");
        assert_eq!(ctx.card_id.as_deref(), Some("card-1"));
        assert_eq!(ctx.session_id.as_deref(), Some("ses-1"));
        assert_eq!(ctx.timeout_secs, 1);
    }

    #[test]
    fn prompt_block_cannot_be_closed_by_operation_content() {
        let ctx = HostOperationContext::for_project("proj-1", "/work");
        let params = json!({
            "path": "/work/.opencode/landing.md",
            "content": "# Landing\n\n```sh\ncargo test\n```\n",
        });
        let prompt = host_operation_prompt(
            "run-1",
            "token",
            "http://board",
            "http://board/api/host-operations/run-1/complete",
            &ctx,
            "fs.write_file",
            &params,
        );
        let marker = "```board-host-operation\n";
        let start = prompt.find(marker).expect("prompt carries the block") + marker.len();
        let rest = &prompt[start..];
        let end = rest.find("```").expect("block is fenced");
        let parsed: Value =
            serde_json::from_str(rest[..end].trim()).expect("block stays valid JSON");
        assert_eq!(
            parsed["params"], params,
            "escaping the fence must not change the decoded params"
        );
    }
}
