//! Deployment guards for the mountless control-plane container.
//!
//! The board container must not see host project trees, OpenCode worktrees
//! or the OpenCode service password file through bind mounts. Host git /
//! filesystem / project / agent access goes through the host bridge
//! (`src/host_bridge.rs` -> the host `board host-op` command run through the
//! OpenCode session shell API), and paths are opaque host-local handles the
//! board never interprets.
//! These are static content guards (like `tests/agents_md.rs` and
//! `tests/opencode_plugin_docs.rs`), not runtime tests: the deployment and
//! docs are part of the deliverable.

use std::path::PathBuf;

fn repo_file(relative: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(relative);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("{relative} should be readable at {}: {err}", path.display()))
}

fn assert_contains(haystack: &str, needle: &str) {
    assert!(
        haystack.contains(needle),
        "expected to find `{needle}` in:\n{haystack}"
    );
}

fn assert_contains_ci(haystack: &str, needle: &str) {
    assert!(
        haystack
            .to_ascii_lowercase()
            .contains(&needle.to_ascii_lowercase()),
        "expected to find `{needle}` (case-insensitive) in:\n{haystack}"
    );
}

fn assert_contains_any_ci(haystack: &str, needles: &[&str]) {
    let lower = haystack.to_ascii_lowercase();
    assert!(
        needles
            .iter()
            .any(|needle| lower.contains(&needle.to_ascii_lowercase())),
        "expected to find one of {needles:?} (case-insensitive) in:\n{haystack}"
    );
}

fn assert_not_contains(haystack: &str, needle: &str) {
    assert!(
        !haystack.contains(needle),
        "did not expect `{needle}` in:\n{haystack}"
    );
}

fn assert_not_contains_ci(haystack: &str, needle: &str) {
    assert!(
        !haystack
            .to_ascii_lowercase()
            .contains(&needle.to_ascii_lowercase()),
        "did not expect `{needle}` (case-insensitive) in:\n{haystack}"
    );
}

// ---------------------------------------------------------------------------
// docker-compose.yml: no host bind mounts at all
// ---------------------------------------------------------------------------

#[test]
fn compose_has_no_host_project_worktree_or_service_mounts() {
    let content = repo_file("docker-compose.yml");
    let lower = content.to_ascii_lowercase();

    assert!(
        content.contains("board-data:/data"),
        "compose must keep the board-data volume mounted at /data:\n{content}"
    );
    assert!(
        content.contains("network_mode: host"),
        "compose must keep host networking (OpenCode binds loopback only):\n{content}"
    );

    for forbidden in [
        "PROJECTS_DIR",
        "OPENCODE_WORKTREE_DIR",
        ".local/share/opencode/worktree",
        "service.json",
        "/run/opencode/service.json",
        "OPENCODE_PASSWORD_FILE",
    ] {
        assert!(
            !lower.contains(&forbidden.to_ascii_lowercase()),
            "docker-compose.yml must not contain `{forbidden}` after dropping the project/\
             worktree/service.json mounts:\n{content}"
        );
    }

    // No Documents volume mapping: host projects are reached through the host
    // bridge, never mounted into the container. (`BOARD_PROJECT_ROOTS` may
    // still name a host path as an allowlist value; that is not a mount.)
    for line in content.lines() {
        if line.trim_start().starts_with("- ") {
            assert!(
                !line.contains("Documents"),
                "docker-compose.yml must not map a host project directory:\n{line}\n\n{content}"
            );
        }
    }

    // OpenCode auth comes from a secret env var, not a mounted file.
    assert_contains(&content, "OPENCODE_PASSWORD");

    // Only the board-data volume remains (comments and the root volume
    // declaration are fine; every list entry must be board-data).
    let volume_entries: Vec<&str> = content
        .lines()
        .filter(|line| line.trim_start().starts_with("- "))
        .collect();
    assert!(
        !volume_entries.is_empty(),
        "compose should still declare the board-data volume:\n{content}"
    );
    for entry in volume_entries {
        assert!(
            entry.contains("board-data"),
            "only the board-data volume may remain in docker-compose.yml, found:\n{entry}\n\n{content}"
        );
    }
}

// ---------------------------------------------------------------------------
// Dockerfile: runtime stage is a mountless control plane, not a build host
// ---------------------------------------------------------------------------

#[test]
fn dockerfile_runtime_is_mountless_control_plane() {
    let dockerfile = repo_file("Dockerfile");
    let runtime = dockerfile
        .rsplit("FROM ")
        .next()
        .expect("Dockerfile should have a runtime stage");

    // Runtime tooling: ca-certificates, curl, gosu. No git: the landing job's
    // git/test commands run in host OpenCode sessions, not in this container.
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
    } else {
        panic!("runtime stage should install its runtime packages:\n{runtime}");
    }
    for package in ["ca-certificates", "curl", "gosu"] {
        assert_contains(runtime, package);
    }

    // No Cargo cache in the control plane: tests run host-side.
    assert_not_contains(runtime, "CARGO_HOME");

    // Comments/instructions must not claim the container writes into
    // bind-mounted project dirs (there are none).
    assert_not_contains_ci(runtime, "bind-mounted");
    assert_not_contains_ci(runtime, "project/worktree");
}

// ---------------------------------------------------------------------------
// Container-mode code: no direct host project fs/process access
// ---------------------------------------------------------------------------

#[test]
fn container_code_has_no_direct_host_project_fs_or_process() {
    let lib = repo_file("src/lib.rs");
    for forbidden in [
        "std::fs",
        "tokio::fs",
        "std::process::Command",
        "tokio::process::Command",
        "create_dir_all",
        "remove_dir_all",
        "canonicalize_or_normalize",
        "is_git_dir",
        ".canonicalize(",
        ".is_file()",
        ".is_dir()",
        ".exists()",
    ] {
        assert!(
            !lib.contains(forbidden),
            "src/lib.rs must not contain `{forbidden}`: host project/worktree access belongs \
             in src/host_bridge.rs"
        );
    }

    // main.rs wires the production host bridge and only reads the OpenCode
    // password/secret env or file; it never touches project paths.
    let main = repo_file("src/main.rs");
    assert_contains(&main, "HostBridgeMode::Opencode");
    assert_contains(&main, "OPENCODE_PASSWORD");
    assert_contains(&main, "OPENCODE_PASSWORD_FILE");
    for forbidden in [
        "PROJECTS_DIR",
        "OPENCODE_WORKTREE_DIR",
        "/home/fayaaz/Documents",
        "canonicalize",
        "std::fs::create_dir",
        "std::fs::remove_dir",
    ] {
        assert!(
            !main.contains(forbidden),
            "src/main.rs must not touch host project paths (`{forbidden}`)"
        );
    }

    // The host bridge is the single place host-side git/fs access lives; in
    // Opencode mode it runs fixed operations via the session shell API and the
    // host `board host-op` CLI.
    let bridge = repo_file("src/host_bridge.rs");
    assert_contains(&bridge, "Command::new(\"git\")");
    assert_contains(&bridge, "run_host_operation_via_shell");
    assert_contains(&bridge, "board host-op");

    let lib = repo_file("src/lib.rs");
    assert_contains(&lib, "fn host_operation_shell_command");
    assert_contains(&lib, "board host-op {}");
    assert_contains(&lib, "fn parse_host_operation_shell_envelope");
    assert_contains(&lib, "run_host_operation_via_shell");

    // The plugin no longer owns a host-operation callback tool or prompt block.
    let tools = repo_file("plugin/src/tools.ts");
    let prompt = repo_file("plugin/src/prompt.ts");
    for (name, source) in [("plugin/src/tools.ts", &tools), ("plugin/src/prompt.ts", &prompt)] {
        assert_not_contains(source, "board_run_host_operation");
        assert_not_contains(source, "board-host-operation");
    }
    assert!(
        !PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("plugin/src/host-operations.ts")
            .exists(),
        "the removed plugin host-operations.ts module must not return"
    );
}

// ---------------------------------------------------------------------------
// Docs: mountless control plane + opaque host-local paths
// ---------------------------------------------------------------------------

#[test]
fn docs_document_mountless_control_plane_and_opaque_host_paths() {
    let readme = repo_file("README.md");
    let agents = repo_file("AGENTS.md");
    let plugin_doc = repo_file("docs/opencode-plugin.md");
    let install_doc = repo_file("docs/opencode-plugin-install.md");
    let all = format!("{readme}\n{agents}\n{plugin_doc}\n{install_doc}");

    // Control plane, host bridge and its shell-based deterministic execution.
    for needle in [
        "control plane",
        "host bridge",
        "board host-op",
        "session shell API",
        "timeout",
        "structured JSON",
    ] {
        assert_contains_ci(&all, needle);
    }

    // OpenCode API first where it exists; host operations only for missing
    // capabilities.
    assert!(
        all.to_ascii_lowercase().contains("api first")
            || all.to_ascii_lowercase().contains("api-first"),
        "docs must state the OpenCode API is used first (API first / API-first) where available:\n{all}"
    );

    // Auth via the OPENCODE_PASSWORD env var (no service.json mount), with
    // rotation guidance.
    assert_contains_ci(&all, "OPENCODE_PASSWORD");
    assert_contains_ci(&all, "rotate");

    // Opaque host-local handles compatible with OPENCO-16 per-node mapping.
    for needle in ["opaque", "OPENCO-16", "path mapping", "host-local handle"] {
        assert_contains_ci(&all, needle);
    }

    // README: only the /data volume + host networking; drop stale mount docs.
    assert_contains_ci(&readme, "board-data:/data");
    assert_contains_ci(&readme, "host networking");
    for stale in [
        "PROJECTS_DIR",
        "OPENCODE_WORKTREE_DIR",
        "OPENCODE_SERVICE_JSON",
        "/run/opencode/service.json",
        "identity-mount requirement",
        "bind-mounted read-write",
    ] {
        assert_not_contains_ci(&readme, stale);
    }

    // AGENTS.md: deployment invariants describe the mountless control plane.
    assert_contains_ci(&agents, "control plane");
    assert_not_contains_ci(&agents, "bind-mounted");
    assert_not_contains_ci(&agents, "mounted read-only");

    // Plugin design doc covers the host bridge/operation path.
    assert_contains_any_ci(&plugin_doc, &["board host-op", "host operation"]);

    // Install/troubleshooting docs: missing/outdated host CLI fails closed.
    assert_contains_ci(&install_doc, "fails closed");
    assert_contains_ci(&install_doc, "outdated");
    assert_contains_any_ci(
        &install_doc,
        &["board host-op", "host operation"],
    );
}

// ---------------------------------------------------------------------------
// OpenCode API remains the first choice for supported capabilities
// ---------------------------------------------------------------------------

#[test]
fn opencode_api_first_sources_remain() {
    let lib = repo_file("src/lib.rs");

    let sync_start = lib
        .find("async fn sync_projects")
        .expect("sync_projects should exist in src/lib.rs");
    let sync_body = &lib[sync_start..(sync_start + 4000).min(lib.len())];
    assert_contains(sync_body, "\"/api/project\"");

    assert_contains(&lib, "oc_get_value_in_directory(\"/api/agent\"");

    let bridge = repo_file("src/host_bridge.rs");
    assert_contains(&bridge, "run_host_operation_via_shell");

    // The docs keep advertising the OpenCode API as the primary integration.
    let readme = repo_file("README.md");
    assert_contains_ci(&readme, "OpenCode API");
}
