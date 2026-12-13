//! Guard test for the top-level `Makefile`.
//!
//! The Makefile is the entry point for the documented developer/operator
//! workflows (build, test, run, Docker lifecycle, packaging), so it must
//! actually expose those targets with recipes that invoke the underlying
//! tools — a bare or stale stub would mislead every contributor. Like
//! `tests/agents_md.rs`, the assertions are about substantive content
//! (targets and the commands their recipes run), not exact wording, and
//! they only read files: `make` itself may not exist where the landing
//! test command runs.

use std::path::Path;

fn read_repo_file(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(name);
    let content = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{name} must exist at {}: {e}", path.display()));
    assert!(!content.trim().is_empty(), "{name} must not be empty");
    content
}

fn makefile() -> String {
    read_repo_file("Makefile")
}

/// Return the recipe lines (tab-indented) for `target`, up to the next
/// target definition.
fn recipe_for<'a>(content: &'a str, target: &str) -> Vec<&'a str> {
    let header = format!("{target}:");
    let mut in_recipe = false;
    let mut lines = Vec::new();
    for line in content.lines() {
        if !line.starts_with('\t') && line.contains(':') && !line.starts_with('#') {
            let name = line.split(':').next().unwrap_or("").trim();
            if in_recipe && name != target {
                break;
            }
            in_recipe = name == target || line.starts_with(&header);
            continue;
        }
        if in_recipe && line.starts_with('\t') {
            lines.push(line);
        }
    }
    lines
}

fn assert_recipe_contains(content: &str, target: &str, needles: &[&str]) {
    let recipe = recipe_for(content, target);
    assert!(
        !recipe.is_empty(),
        "Makefile target `{target}` must have a recipe"
    );
    let joined = recipe.join("\n");
    for needle in needles {
        assert!(
            joined.contains(needle),
            "Makefile target `{target}` recipe must mention `{needle}`; recipe was:\n{joined}"
        );
    }
}

#[test]
fn makefile_exposes_the_documented_targets() {
    let content = makefile();

    for target in [
        "help",
        "build",
        "release",
        "test",
        "lint",
        "fmt",
        "check",
        "run",
        "docker-build",
        "up",
        "down",
        "logs",
        "ps",
        "clean",
        "dist",
        "deb",
        "appimage",
    ] {
        assert!(
            content.lines().any(|line| {
                line.split(':').next().map(str::trim) == Some(target)
                    && !line.starts_with(|c: char| c.is_whitespace())
            }),
            "Makefile must define a `{target}` target"
        );
        assert!(
            !recipe_for(&content, target).is_empty(),
            "Makefile target `{target}` must have a recipe"
        );
    }

    // `make` with no arguments prints help rather than building anything.
    assert!(
        content.contains(".DEFAULT_GOAL := help"),
        "Makefile default goal must be `help`"
    );

    // Every public target is declared phony, and recipes are tab-indented
    // (spaces would make `make` fail with "missing separator").
    let phony: String = content
        .lines()
        .filter(|line| line.starts_with(".PHONY"))
        .collect::<Vec<_>>()
        .join("\n");
    for target in [
        "build", "release", "test", "run", "dist", "deb", "appimage", "clean",
    ] {
        assert!(
            phony.split_whitespace().any(|word| word == target),
            ".PHONY must declare `{target}`"
        );
    }
    let tab_lines = content.lines().filter(|line| line.starts_with('\t')).count();
    assert!(
        tab_lines >= 10,
        "Makefile recipes must be tab-indented (found {tab_lines} tab-indented lines)"
    );
}

#[test]
fn makefile_recipes_run_the_underlying_tools() {
    let content = makefile();

    // `build` is the release entry point: it packages the .deb and the
    // AppImage into dist/ (the convention from the maintainer's modV
    // Makefile), on top of the plain cargo release build in `release`.
    assert_recipe_contains(&content, "release", &["$(CARGO)", "build --release"]);
    assert_recipe_contains(
        &content,
        "build",
        &["deb", "appimage", "$(DIST_DIR)"],
    );
    assert_recipe_contains(&content, "test", &["$(CARGO)", "test $(ARGS)"]);
    // Lint gates the lib/bin with clippy only for now: the test targets
    // carry pre-existing clippy warnings and the tree is not
    // rustfmt-clean, so `--all-targets` / `fmt --check` gates would
    // fail on a pristine checkout (see the NOTE above `lint`).
    assert_recipe_contains(&content, "lint", &["clippy", "-D warnings"]);
    assert!(
        !recipe_for(&content, "lint")
            .join("\n")
            .contains("--all-targets"),
        "lint must not use --all-targets until the test-tree clippy debt is cleaned up"
    );
    assert_recipe_contains(&content, "fmt", &["fmt --all"]);
    assert_recipe_contains(&content, "check", &["$(CARGO)", "check"]);
    // Local run uses the README's docker-free defaults.
    assert_recipe_contains(
        &content,
        "run",
        &["DATABASE_URL", "OPENCODE_URL", "BOARD_PROJECT_ROOTS", "run"],
    );
    assert_recipe_contains(&content, "docker-build", &["$(DOCKER_COMPOSE)", "build"]);
    assert_recipe_contains(&content, "up", &["$(DOCKER_COMPOSE)", "up --build"]);
    assert_recipe_contains(&content, "down", &["$(DOCKER_COMPOSE)", "down"]);
    assert_recipe_contains(&content, "logs", &["$(DOCKER_COMPOSE)", "logs"]);
    assert_recipe_contains(&content, "clean", &["$(DIST_DIR)"]);

    // Packaging targets produce the .deb and the AppImage under dist/.
    assert_recipe_contains(&content, "deb", &["dpkg-deb", ".deb"]);
    assert_recipe_contains(&content, "appimage", &["appimagetool", ".AppImage"]);
    assert_recipe_contains(&content, "dist", &["deb", "appimage"]);
}

#[test]
fn packaging_templates_exist_and_readme_documents_make() {
    for name in [
        "packaging/opencode-board.desktop",
        "packaging/AppRun.sh",
        "packaging/deb-control",
        "packaging/icon.png",
    ] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(name);
        assert!(path.is_file(), "packaging template `{name}` must exist");
    }

    let readme = read_repo_file("README.md");
    for needle in ["make test", "make build", "make up", "Makefile"] {
        assert!(
            readme.contains(needle),
            "README.md must document `{needle}`"
        );
    }
}
