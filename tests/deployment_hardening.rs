//! Deployment hardening guards for the mountless board control plane.
//!
//! The board container is a **control plane**: the only mount is the
//! `board-data` volume at `/data`, host project/worktree/credential access
//! goes through the host bridge (`src/host_bridge.rs` → the host
//! `board host-op` CLI executed through the OpenCode session shell API), and
//! OpenCode API calls are used first wherever the API exposes a capability. These tests
//! pin the compose/Docker wiring, the operator/plugin docs, and the source
//! architecture guard so a future change cannot silently drift back to
//! bind-mounting host trees or performing host-path git/fs work in the board
//! process.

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
fn compose_is_a_mountless_control_plane() {
    let compose = read_repo_file("docker-compose.yml");
    let volumes = service_volumes(&compose);

    // The board database is the only persistent state; host project trees,
    // OpenCode worktrees and the OpenCode credential are never bind-mounted.
    assert_eq!(
        volumes,
        vec!["board-data:/data"],
        "docker-compose.yml must mount only the board-data volume; found: {volumes:?}\n{compose}"
    );

    for forbidden in [
        "PROJECTS_DIR",
        "OPENCODE_WORKTREE_DIR",
        "service.json",
        "OPENCODE_PASSWORD_FILE",
        "/run/secrets/opencode_password",
        "host.docker.internal",
    ] {
        assert!(
            !compose.contains(forbidden),
            "docker-compose.yml must not reference `{forbidden}` after becoming a mountless \
             control plane:\n{compose}"
        );
    }

    // Host networking reaches the loopback-bound OpenCode service; auth comes
    // from the environment, and the host bridge is the production default.
    for needle in [
        "network_mode: host",
        "DATABASE_URL: \"sqlite:/data/board.db?mode=rwc\"",
        "PORT: \"${BOARD_PORT:-8787}\"",
        "OPENCODE_URL: \"${OPENCODE_URL:-http://127.0.0.1:49374}\"",
        "OPENCODE_PASSWORD",
        "BOARD_HOST_BRIDGE: \"${BOARD_HOST_BRIDGE:-opencode}\"",
    ] {
        assert!(
            compose.contains(needle),
            "docker-compose.yml must keep `{needle}`:\n{compose}"
        );
    }
}

#[test]
fn project_roots_allowlist_is_removed_end_to_end() {
    for name in ["README.md", "AGENTS.md", "Makefile", "docker-compose.yml"] {
        let content = read_repo_file(name);
        assert!(
            !content.contains("BOARD_PROJECT_ROOTS"),
            "{name} must not document/configure the removed BOARD_PROJECT_ROOTS allowlist"
        );
    }
    for name in [
        "src/main.rs",
        "src/lib.rs",
        "src/host_bridge.rs",
        "tools/board",
    ] {
        let content = read_repo_file(name);
        for forbidden in [
            "BOARD_PROJECT_ROOTS",
            "project_roots",
            "normalize_under_project_roots",
            "under_root",
            "_host_is_under_root",
        ] {
            assert!(
                !content.contains(forbidden),
                "{name} must not contain the removed project-roots allowlist symbol `{forbidden}`"
            );
        }
    }
    let cli = read_repo_file("tools/board");
    assert!(
        !cli.contains("args.get(\"roots\")"),
        "tools/board project.probe must not read a roots argument"
    );
}

#[test]
fn runtime_image_is_a_mountless_control_plane() {
    let dockerfile = read_repo_file("Dockerfile");
    let last_from = dockerfile
        .rfind("\nFROM ")
        .map(|index| &dockerfile[index..])
        .expect("Dockerfile must have runtime stage");
    let runtime = last_from;
    assert!(
        runtime.contains("FROM debian:bookworm-slim"),
        "runtime stage must be the slim control-plane image:\n{runtime}"
    );
    assert!(
        !runtime.contains("rust:1-bookworm"),
        "runtime stage must not be the Rust build image:\n{runtime}"
    );

    // git/cargo belong to the host OpenCode sessions, not this container.
    if let Some(pos) = runtime.find("apt-get install") {
        let tail = &runtime[pos + "apt-get install".len()..];
        let block = tail.split("&&").next().unwrap_or(tail);
        for token in block.split_whitespace() {
            let package = token.trim_end_matches('\\').trim();
            assert_ne!(
                package, "git",
                "the runtime stage must not install git (host bridge runs git host-side):\n{runtime}"
            );
        }
    }
    assert!(
        !runtime.contains("CARGO_HOME"),
        "runtime stage must not keep the Rust toolchain (`CARGO_HOME`):\n{runtime}"
    );

    for needle in [
        "ca-certificates",
        "curl",
        "gosu",
        "appuser",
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
fn docs_describe_mountless_deployment_and_plugin_capabilities() {
    let readme = read_repo_file("README.md");
    let agents = read_repo_file("AGENTS.md");
    let install = read_repo_file("docs/opencode-plugin-install.md");
    let design = read_repo_file("docs/opencode-plugin.md");

    for (name, content) in [
        ("README.md", &readme),
        ("AGENTS.md", &agents),
        ("docs/opencode-plugin-install.md", &install),
        ("docs/opencode-plugin.md", &design),
    ] {
        assert_contains_ci(content, "mountless control plane", name);
        assert_contains_ci(content, "host bridge", name);
    }

    // README: the operator-facing deployment story is mountless and
    // API-first, with host paths as opaque handles and credentials in the env.
    for needle in [
        "host bridge",
        "board host-op",
        "session shell API",
        "host operation",
        "opaque host-local handles",
        "OPENCO-16",
        "OpenCode API",
        "OPENCODE_PASSWORD",
        "rotate",
    ] {
        assert_contains_ci(&readme, needle, "README.md");
    }

    // AGENTS.md: the repo instructions describe the same invariants.
    for needle in [
        "host bridge",
        "board host-op",
        "session shell API",
        "opaque host-local handles",
        "OPENCO-16",
        "OPENCODE_PASSWORD",
        "rotate",
    ] {
        assert_contains_ci(&agents, needle, "AGENTS.md");
    }

    // Install/troubleshooting docs cover the shell host-op path and the
    // fail-closed remedy for a missing/outdated host CLI.
    for needle in [
        "board host-op",
        "host operation",
        "fails closed",
        "outdated",
    ] {
        assert_contains_ci(&install, needle, "docs/opencode-plugin-install.md");
    }

    // Design note: host-operation shell execution and the workflow tools.
    for needle in [
        "board_run_workflow_command",
        "board_report_workflow_command",
        "board host-op",
        "host operation",
        "board_review_verdict",
    ] {
        assert_contains_ci(&design, needle, "docs/opencode-plugin.md");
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

/// Functions allowed to perform direct host-path filesystem/git operations in
/// the board process. The list is intentionally empty: the mountless control
/// plane routes all host project/worktree access through
/// `src/host_bridge.rs`. The guard is a ratchet: new direct host-path
/// operations must not be added without an explicit, reviewed entry here.
const LEGACY_DIRECT_HOST_PATH_FUNCTIONS: &[&str] = &[];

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
        ("canonicalize_or_normalize(", "canonicalize_or_normalize"),
        (".exists()", "Path::exists"),
        (".is_dir()", "Path::is_dir"),
        (".canonicalize(", "Path::canonicalize"),
    ] {
        if line.contains(needle) {
            return Some(label);
        }
    }
    // `host_bridge::run_git` is the reviewed host-routing helper; a bare
    // `run_git(` call would be direct in-process git access.
    if line.contains("run_git(") && !line.contains("host_bridge::run_git(") {
        return Some("run_git");
    }
    None
}

#[test]
fn architecture_guard_blocks_direct_host_path_work_and_sh_c() {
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
                    "src/lib.rs:{} in fn {}: {} ({label})",
                    index + 1,
                    current_fn,
                    line.trim()
                ));
            }
        }
    }
    assert!(
        unexpected.is_empty(),
        "host project/worktree filesystem/git access must go through src/host_bridge.rs; \
         the direct-operation allowlist is empty. Offending lines:\n{}",
        unexpected.join("\n")
    );

    // The host bridge is where host-side git lives, and deterministic host
    // operations execute through the session shell API via `board host-op`.
    let bridge = read_repo_file("src/host_bridge.rs");
    assert!(bridge.contains("Command::new(\"git\")"));
    assert!(bridge.contains("run_host_operation_via_shell"));
    assert!(bridge.contains("board host-op"));

    // No shell execution in the board process at all (OPENCO-144 safety).
    assert!(
        !production.contains("Command::new(\"sh\")"),
        "container-mode code must never execute workflow commands with sh -c"
    );
}
