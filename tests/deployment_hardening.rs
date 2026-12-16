//! Deployment hardening guards for the mountless board container.
//!
//! The board container is a control plane: it persists only `/data`
//! (`board-data` volume), reaches the host OpenCode service over host
//! networking, and receives the OpenCode credential through an environment
//! variable or Docker secret. Project trees, worktrees, SSH agents, git and
//! toolchains stay on the host; no host bind mounts belong in compose.
//!
//! These tests pin the compose/Docker wiring, the operator/agent docs, the
//! security-relevant absence of stale absolute host paths, and a source
//! architecture guard that prevents new container-mode filesystem/git work
//! from bypassing the host/OpenCode bridge.

use std::collections::BTreeSet;
use std::path::Path;

fn read_repo_file(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(name);
    let content = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{name} must exist at {}: {e}", path.display()));
    assert!(!content.trim().is_empty(), "{name} must not be empty");
    content
}

fn assert_contains_ci(content: &str, needle: &str, what: &str) {
    assert!(
        content
            .to_ascii_lowercase()
            .contains(&needle.to_ascii_lowercase()),
        "{what} must mention `{needle}`"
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
fn compose_is_mountless_and_wires_credentials_without_service_mount() {
    let compose = read_repo_file("docker-compose.yml");

    // Only the named board-data volume persists board state. There must be no
    // host project, worktree, or service.json bind mounts.
    let volumes = service_volumes(&compose);
    assert_eq!(
        volumes,
        vec!["board-data:/data"],
        "docker-compose.yml must mount only the board-data volume at /data; found: {volumes:?}\n{compose}"
    );
    for forbidden in [
        "OPENCODE_SERVICE_JSON",
        "PROJECTS_DIR",
        "OPENCODE_WORKTREE_DIR",
        "service.json",
        "/run/opencode/service.json",
        ".local/share/opencode/worktree",
        ":ro",
        ":rw",
        "type: bind",
    ] {
        assert!(
            !compose.contains(forbidden),
            "docker-compose.yml must not contain host/service bind wiring `{forbidden}`:\n{compose}"
        );
    }

    // Host networking remains required to reach the loopback-bound host
    // OpenCode service; the database and port stay as before.
    for needle in [
        "network_mode: host",
        "DATABASE_URL: \"sqlite:/data/board.db?mode=rwc\"",
        "PORT: \"${BOARD_PORT:-8787}\"",
        "OPENCODE_URL: \"${OPENCODE_URL:-http://127.0.0.1:49374}\"",
    ] {
        assert!(
            compose.contains(needle),
            "docker-compose.yml must keep `{needle}`:\n{compose}"
        );
    }

    // Credentials: OPENCODE_PASSWORD feeds a Compose secret file at
    // /run/secrets/opencode_password (parsed by OPENCODE_PASSWORD_FILE), with
    // the raw env value as an explicit fallback/override path. No host file
    // is bind-mounted into volumes.
    for needle in [
        "OPENCODE_PASSWORD: \"${OPENCODE_PASSWORD:-}\"",
        "OPENCODE_PASSWORD_FILE: \"/run/secrets/opencode_password\"",
        "secrets:",
        "- source: opencode_password",
        "target: opencode_password",
        "opencode_password:",
        "environment: OPENCODE_PASSWORD",
    ] {
        assert!(
            compose.contains(needle),
            "docker-compose.yml must wire OpenCode credentials with `{needle}`:\n{compose}"
        );
    }
}

#[test]
fn runtime_image_does_not_depend_on_host_toolchains_or_project_paths() {
    let dockerfile = read_repo_file("Dockerfile");
    let last_from = dockerfile
        .rfind("\nFROM ")
        .map(|index| &dockerfile[index..])
        .expect("Dockerfile must have runtime stage");
    let runtime = last_from;
    assert!(
        runtime.contains("FROM debian:bookworm-slim"),
        "runtime stage should use a slim Debian base without Rust/git toolchains:\n{runtime}"
    );

    // The runtime no longer runs git/cargo on host project files: workflow
    // commands and bridge operations execute host-side through OpenCode.
    for forbidden in ["git", "cargo", "CARGO_HOME", "PROJECTS_DIR", "rust"] {
        let lowered = runtime.to_ascii_lowercase();
        assert!(
            !lowered.contains(&forbidden.to_ascii_lowercase()),
            "Dockerfile runtime stage must not depend on `{forbidden}` (toolchains/trees stay on the host):\n{runtime}"
        );
    }
    // The essentials remain: healthcheck, TLS roots, /data ownership drop.
    for needle in ["ca-certificates", "curl", "gosu", "/data", "HEALTHCHECK", "/healthz"] {
        assert!(
            runtime.contains(needle),
            "Dockerfile runtime stage must keep `{needle}`:\n{runtime}"
        );
    }
}

#[test]
fn docs_describe_mountless_deployment_secret_rotation_and_host_plugin() {
    let readme = read_repo_file("README.md");
    for needle in [
        "OPENCODE_PASSWORD",
        "OPENCODE_PASSWORD_FILE",
        "secret",
        "rotat",
        "/run/secrets/opencode_password",
        "no project",
        "no host",
        "bind mount",
        "board-data:/data",
        "plugin",
        "SSH",
        "toolchain",
        "host",
        "troubleshoot",
    ] {
        assert_contains_ci(&readme, needle, "README.md");
    }

    let agents = read_repo_file("AGENTS.md");
    for needle in [
        "mountless",
        "OPENCODE_PASSWORD",
        "rotat",
        "no project",
        "no host",
        "bind mount",
        "plugin",
        "SSH",
        "toolchain",
        "guard",
        "deployment_hardening",
        "host-side",
    ] {
        assert_contains_ci(&agents, needle, "AGENTS.md");
    }

    let install = read_repo_file("docs/opencode-plugin-install.md");
    for needle in [
        "required",
        "plugin-v0.1.0",
        "host workflow",
        "capabilities",
        "security model",
        "SSH",
        "toolchain",
        "host",
        "no project",
        "bind mount",
        "troubleshoot",
    ] {
        assert_contains_ci(&install, needle, "docs/opencode-plugin-install.md");
    }

    let design = read_repo_file("docs/opencode-plugin.md");
    for needle in [
        "required",
        "host workflow",
        "security",
        "SSH",
        "toolchain",
        "no project",
        "no host",
        "bind mount",
        "identity mount",
        "OPENCO-144",
        "one-time",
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

/// Functions that still contain legacy container-side path/git operations.
/// The host-side bridge migration tickets (OPENCO-150/151/152/153) remove
/// these entries; until then the guard prevents *new* functions from adding
/// direct `std::fs`, `Path` existence/canonicalize, or git `Command` work.
const LEGACY_DIRECT_HOST_PATH_FUNCTIONS: &[&str] = &[
    "agent_json",
    "auto_finalize_ticket_worktree",
    "build_landing_preview",
    "canonicalize_or_normalize",
    "cleanup_landing_worktree",
    "coordinator_tick_inner",
    "copy_agent_files",
    "create_project",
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
fn architecture_guard_blocks_new_container_side_fs_and_git_on_project_paths() {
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
        "new container-mode code must use the host/OpenCode API bridge instead of direct host-path \
         filesystem/git operations (std::fs, Path existence/canonicalize, run_git, Command). \
         Offending lines:\n{}",
        unexpected.join("\n")
    );

    // No shell execution in the board process at all (OPENCO-144 safety).
    assert!(
        !production.contains("Command::new(\"sh\")"),
        "container-mode code must never execute workflow commands with sh -c"
    );
}
