//! Deployment hardening guards for the board container.
//!
//! The container deployment still relies on identity host bind mounts and
//! host-path filesystem/git work in the board process until the host
//! file/git bridge migration (OPENCO-150/151/152/153) lands. The host
//! `opencode-board` plugin currently exposes only host workflow-command
//! tools, not a host file/git bridge. These tests pin the compose/Docker
//! wiring, operator/plugin docs, and the source architecture guard so a
//! future change cannot silently drift back to a mountless/control-plane
//! claim that skips worktree dispatch or landing.

use std::collections::BTreeSet;
use std::path::Path;

fn read_repo_file(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(name);
    let content = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{name} must exist at {}: {e}", path.display()));
    assert!(!content.trim().is_empty(), "{name} must not be empty");
    content
}

fn normalized_lower(content: &str) -> String {
    content
        .replace("**", "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn assert_contains_ci(content: &str, needle: &str, what: &str) {
    let haystack = normalized_lower(content);
    let needle = normalized_lower(needle);
    assert!(
        haystack.contains(&needle),
        "{what} must mention `{needle}`, got:\n{content}"
    );
}

fn service_volumes(compose: &str) -> Vec<String> {
    let mut in_volumes = false;
    let mut volumes = Vec::new();
    for line in compose.lines() {
        let trimmed = line.trim();
        if line.starts_with("    volumes:") {
            in_volumes = true;
            continue;
        }
        if in_volumes {
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if line.starts_with("      - ") {
                volumes.push(
                    trimmed
                        .trim_start_matches("- ")
                        .trim_matches('"')
                        .trim_matches('\'')
                        .to_owned(),
                );
            } else {
                break;
            }
        }
    }
    volumes
}

#[test]
fn compose_keeps_identity_mounts_and_service_password_mount() {
    let compose = read_repo_file("docker-compose.yml");
    let volumes = service_volumes(&compose);

    // The board process still needs the identity host mounts for project
    // agent files, worktree dispatch/cleanup and landing until the host
    // file/git bridge lands. Only the board DB volume plus the two identity
    // mounts and the read-only service password file are mounted.
    assert_eq!(
        volumes.len(),
        4,
        "docker-compose.yml must keep board-data + service.json + project/worktree identity mounts; found: {volumes:?}\n{compose}"
    );
    assert!(
        volumes.iter().any(|v| v == "board-data:/data"),
        "board-data:/data volume missing: {volumes:?}"
    );
    assert!(
        volumes
            .iter()
            .any(|v| v.contains("/run/opencode/service.json:ro")),
        "read-only OpenCode password service.json mount missing: {volumes:?}"
    );
    assert!(
        volumes
            .iter()
            .any(|v| v.contains("${PROJECTS_DIR:-/home/fayaaz/Documents}:${PROJECTS_DIR:-/home/fayaaz/Documents}:rw")),
        "identity PROJECTS_DIR mount missing: {volumes:?}"
    );
    assert!(
        volumes
            .iter()
            .any(|v| v.contains("${OPENCODE_WORKTREE_DIR:-/home/fayaaz/.local/share/opencode/worktree}:/home/fayaaz/.local/share/opencode/worktree:rw")),
        "identity OPENCODE_WORKTREE_DIR mount missing: {volumes:?}"
    );

    // Do not ship the broken mountless/secret wiring: it removes the mounts
    // before the bridge exists and makes `docker compose up` require
    // OPENCODE_PASSWORD even though the service env has an empty fallback.
    for forbidden in [
        "secrets:",
        "secrets.opencode_password",
        "opencode_password:",
        "environment: OPENCODE_PASSWORD",
        "OPENCODE_PASSWORD: \"${OPENCODE_PASSWORD:-}\"",
        "/run/secrets/opencode_password",
    ] {
        assert!(
            !compose.contains(forbidden),
            "docker-compose.yml must not require the mountless secret wiring `{forbidden}`:\n{compose}"
        );
    }

    // Host networking remains required to reach the loopback-bound host
    // OpenCode service; the database and port stay as before.
    for needle in [
        "network_mode: host",
        "DATABASE_URL: \"sqlite:/data/board.db?mode=rwc\"",
        "PORT: \"${BOARD_PORT:-8787}\"",
        "OPENCODE_URL: \"${OPENCODE_URL:-http://127.0.0.1:49374}\"",
        "OPENCODE_PASSWORD_FILE: \"/run/opencode/service.json\"",
        "BOARD_PROJECT_ROOTS: \"${BOARD_PROJECT_ROOTS:-/home/fayaaz/Documents}\"",
    ] {
        assert!(
            compose.contains(needle),
            "docker-compose.yml must keep `{needle}`:\n{compose}"
        );
    }
}

#[test]
fn runtime_image_keeps_git_and_toolchain_until_host_bridge_lands() {
    let dockerfile = read_repo_file("Dockerfile");
    let last_from = dockerfile
        .rfind("\nFROM ")
        .map(|index| &dockerfile[index..])
        .expect("Dockerfile must have runtime stage");
    let runtime = last_from;
    assert!(
        runtime.contains("FROM rust:1-bookworm"),
        "runtime stage must stay on rust:1-bookworm with git/cargo until the host file/git bridge lands:\n{runtime}"
    );
    for forbidden in ["debian:bookworm-slim", "Slim runtime only", "control plane"] {
        assert!(
            !runtime.contains(forbidden),
            "runtime stage must not drop to a mountless/git-less image (`{forbidden}`):\n{runtime}"
        );
    }
    // git + cargo are still required by the direct host-path landing/dispatch
    // work in the board process (run_git, landing worktrees, test gate).
    for needle in [
        "git",
        "cargo",
        "CARGO_HOME=/data/cargo",
        "ca-certificates",
        "curl",
        "gosu",
        "/data",
        "HEALTHCHECK",
        "/healthz",
    ] {
        assert!(
            runtime.contains(needle),
            "runtime stage must keep `{needle}`:\n{runtime}"
        );
    }
}

#[test]
fn docs_describe_mounted_deployment_and_actual_plugin_capabilities() {
    for (name, content) in [
        ("README.md", read_repo_file("README.md")),
        ("AGENTS.md", read_repo_file("AGENTS.md")),
        (
            "docs/opencode-plugin-install.md",
            read_repo_file("docs/opencode-plugin-install.md"),
        ),
        (
            "docs/opencode-plugin.md",
            read_repo_file("docs/opencode-plugin.md"),
        ),
    ] {
        assert_contains_ci(
            &content,
            "host file/git bridge",
            name,
        );
        assert_contains_ci(&content, "not", name);
        assert!(
            normalized_lower(&content).contains("openco-150"),
            "{name} must name the remaining bridge migration (OPENCO-150/...) as not landed"
        );
    }

    let readme = read_repo_file("README.md");
    for needle in [
        "identity project/worktree bind mounts",
        "git",
        "service.json",
        "board_run_workflow_command",
        "board_report_workflow_command",
        "board_run_host_operation",
        "host-operation bridge",
        "host file/git bridge",
        "OPENCODE_PASSWORD_FILE",
        "PROJECTS_DIR",
        "OPENCODE_WORKTREE_DIR",
    ] {
        assert_contains_ci(&readme, needle, "README.md");
    }

    let agents = read_repo_file("AGENTS.md");
    for needle in [
        "identity mounts",
        "still required",
        "host file/git bridge",
        "workflow command tools",
        "tests/deployment_hardening.rs",
        "tests/mountless_deployment.rs",
        "git",
        "service.json",
    ] {
        assert_contains_ci(&agents, needle, "AGENTS.md");
    }

    let install = read_repo_file("docs/opencode-plugin-install.md");
    for needle in [
        "board_run_workflow_command",
        "board_report_workflow_command",
        "board_run_host_operation",
        "host-operation bridge",
        "host file/git bridge",
        "identity",
        "PROJECTS_DIR",
        "OPENCODE_WORKTREE_DIR",
        "OPENCO-150",
        "git",
        "mounted",
        "troubleshoot",
    ] {
        assert_contains_ci(&install, needle, "docs/opencode-plugin-install.md");
    }

    for (name, doc) in [("AGENTS.md", &agents), ("README.md", &readme)] {
        assert!(
            doc.contains("| `OPENCODE_URL` | `http://127.0.0.1:49374` |"),
            "{name} must document the loopback OPENCODE_URL default `http://127.0.0.1:49374` matching src/main.rs and the host-networking invariant"
        );
        assert!(
            !doc.contains("host.docker.internal"),
            "{name} must not document the stale host.docker.internal OpenCode URL"
        );
    }

    let design = read_repo_file("docs/opencode-plugin.md");
    for needle in [
        "board_run_workflow_command",
        "board_report_workflow_command",
        "board_run_host_operation",
        "host-operation bridge",
        "host file/git bridge",
        "identity mounts",
        "git",
        "OPENCO-150",
    ] {
        assert_contains_ci(&design, needle, "docs/opencode-plugin.md");
    }
}

#[test]
fn board_source_has_no_stale_absolute_host_assumptions_in_prompts() {
    for name in ["src/lib.rs", "src/main.rs", "tools/board"] {
        let content = read_repo_file(name);
        for forbidden in [
            "/home/fayaaz/",
            "/Users/",
            "host.docker.internal",
            "service.json",
        ] {
            assert!(
                !content.contains(forbidden),
                "{name} must not contain stale absolute host assumption `{forbidden}`"
            );
        }
    }
    let main = read_repo_file("src/main.rs");
    assert!(
        main.contains("opencode_url = env_or(\"OPENCODE_URL\", \"http://127.0.0.1:49374\")"),
        "src/main.rs default OpenCode URL must match the loopback host service, not a Docker-host alias"
    );
}

/// Functions that still perform direct host-path filesystem/git operations
/// in the board process. These are expected and required while the mounted
/// deployment remains in place (the host file/git bridge migration,
/// OPENCO-150/151/152/153, has not landed). The guard is a ratchet: new
/// functions must not add direct host-path operations unless they are
/// explicitly added here, and workflow commands still must never run via
/// `sh -c` in the board container.
const LEGACY_DIRECT_HOST_PATH_FUNCTIONS: &[&str] = &[
    "agent_json",
    "auto_finalize_ticket_worktree",
    "build_landing_preview",
    "canonicalize_or_normalize",
    "cleanup_landing_worktree",
    "coordinator_tick_inner",
    "copy_agent_files",
    "create_project",
    "directory_is_visible",
    "dirty_main_paths",
    "discover_landing",
    "ensure_ticket_branch",
    "explicit_landing_plan_present",
    "inference_sources",
    "is_git_dir",
    "landing_commit_changed_paths",
    "local_landing_path",
    "persist_local_landing",
    "prepare_dirty_main_for_fast_forward",
    "prepare_dispatch_directory",
    "resolve_test_working_directory",
    "run_ai_review",
    "run_git",
    "run_landing",
    "sync_project_agent_files",
    "sync_projects",
];

fn forbidden_direct_ops(line: &str) -> Option<&'static str> {
    let line = line.trim();
    if line.starts_with("//") || line.starts_with("///") {
        return None;
    }
    for (needle, label) in [
        ("std::fs::", "std::fs"),
        ("std::process::Command", "std::process::Command"),
        ("tokio::process::Command", "tokio::process::Command"),
        ("Command::new(", "Command::new"),
        ("run_git(", "run_git"),
        ("canonicalize_or_normalize(", "canonicalize_or_normalize"),
        (".exists()", "Path::exists"),
        (".is_dir()", "Path::is_dir"),
        (".canonicalize(", "Path::canonicalize"),
        ("Path::new(", "Path::new"),
    ] {
        if line.contains(needle) {
            return Some(label);
        }
    }
    None
}

#[test]
fn architecture_guard_tracks_direct_host_path_functions_and_blocks_sh_c() {
    let source = read_repo_file("src/lib.rs");
    let production = source
        .split("\n#[cfg(test)]\n")
        .next()
        .expect("src/lib.rs must have a production section");

    let allowed: BTreeSet<&str> = LEGACY_DIRECT_HOST_PATH_FUNCTIONS.iter().copied().collect();
    let mut current_fn = "<module>".to_owned();
    let mut unexpected: Vec<String> = Vec::new();
    for (index, line) in production.lines().enumerate() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed
            .strip_prefix("pub async fn ")
            .or_else(|| trimmed.strip_prefix("async fn "))
            .or_else(|| trimmed.strip_prefix("pub fn "))
            .or_else(|| trimmed.strip_prefix("fn "))
        {
            let name = rest
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .next()
                .unwrap_or("");
            if !name.is_empty() {
                current_fn = name.to_owned();
            }
        }
        if let Some(label) = forbidden_direct_ops(line) {
            if !allowed.contains(current_fn.as_str()) {
                unexpected.push(format!(
                    "{}:{} in fn {}: {} ({label})",
                    "src/lib.rs",
                    index + 1,
                    current_fn,
                    line.trim()
                ));
            }
        }
    }
    assert!(
        unexpected.is_empty(),
        "new direct host-path filesystem/git operations must be reviewed (the mounted deployment still \
         performs them, but the host file/git bridge migration will replace them; keep the legacy list \
         accurate). Offending lines:\n{}",
        unexpected.join("\n")
    );

    // No shell execution in the board process at all (OPENCO-144 safety).
    assert!(
        !production.contains("Command::new(\"sh\")"),
        "container-mode code must never execute workflow commands with sh -c"
    );
}
