//! Host bridge: the single place the board touches host-side git, project,
//! agent-file and landing configuration state.
//!
//! The board container is a pure control plane: it never reads or writes
//! host project/worktree files itself. `HostBridgeMode::Local` keeps direct
//! process execution for unit/integration tests and local development (the
//! board and the projects share a filesystem there). `HostBridgeMode::Opencode`
//! executes fixed deterministic operations through the host OpenCode session
//! shell API (`POST /api/session/{id}/shell`) by running the host `board
//! host-op` command, which prints structured JSON; no model prompt or plugin
//! callback token is involved.
//!
//! Filesystem, project probe, agent discovery/copy and landing configuration
//! reads/writes run through the same runner (`fs.*`, `project.probe`,
//! `agents.*`), so `src/lib.rs` never touches project/worktree files itself.

use std::path::{Component, Path, PathBuf};

use serde_json::{json, Value};

use crate::{AppState, HostBridgeMode};

/// Default timeout for one host operation round trip (session shell execution).
pub const HOST_OPERATION_TIMEOUT_SECS: u64 = 300;
/// Upper bound for the structured result accepted from the host operation output.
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

/// A host operation whose `result` carries a structured `ok:false` (the host
/// `board host-op` CLI reports filesystem failures that way) is an error for
/// the caller too.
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

/// Dispatch one fixed deterministic host operation through the OpenCode
/// session shell API (`board host-op <operation> --args-json ...`) and return
/// the structured JSON result. No model prompt or plugin callback token is
/// involved.
pub async fn run_host_operation(
    state: &AppState,
    ctx: &HostOperationContext,
    operation: &str,
    params: Value,
) -> Result<Value, String> {
    crate::run_host_operation_via_shell(state, ctx, operation, params).await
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
    fn host_operation_timeout_and_scope_are_explicit() {
        let ctx = HostOperationContext::for_card("proj-1", "card-1", Some("ses-1"), "/work")
            .with_timeout_secs(7);
        assert_eq!(ctx.timeout_secs, 7);
        assert_eq!(ctx.session_directory, "/work");
    }
}
