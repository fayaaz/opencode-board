//! Guard test for the optional V2 OpenCode plugin package under `plugin/`.
//!
//! The plugin is not part of the Rust board: it must stay a standalone,
//! installable package (no Cargo workspace membership, no build step) whose
//! `package.json` matches the OPENCO-26 decisions — name
//! `@fayaaz/opencode-board`, version `0.1.0`, `type: "module"`, exports
//! `"."` at `./src/index.ts`, `files: ["src"]`, and a single runtime
//! dependency on `@opencode/plugin` — and whose entrypoint default-exports
//! `Plugin.define` with id `opencode-board`. Behaviour (tools, prompt
//! parsing, auth) is covered by the Bun tests in `plugin/tests/`; this
//! guard only pins the package shape so a fresh `opencode plugin add`
//! from a clone keeps loading.

use std::path::{Path, PathBuf};

use serde_json::Value;

fn plugin_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin")
}

fn read_plugin_file(name: &str) -> String {
    let path = plugin_dir().join(name);
    let content = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{name} must exist at {}: {e}", path.display()));
    assert!(!content.trim().is_empty(), "{name} must not be empty");
    content
}

fn package_json() -> Value {
    let raw = read_plugin_file("package.json");
    serde_json::from_str(&raw).expect("plugin/package.json must be valid JSON")
}

#[test]
fn plugin_package_json_matches_the_decided_shape() {
    let pkg = package_json();

    assert_eq!(
        pkg.get("name").and_then(Value::as_str),
        Some("@fayaaz/opencode-board"),
        "package name must be @fayaaz/opencode-board"
    );
    assert_eq!(
        pkg.get("version").and_then(Value::as_str),
        Some("0.1.0"),
        "plugin semver starts at 0.1.0 (independent of the Rust crate)"
    );
    assert_eq!(
        pkg.get("type").and_then(Value::as_str),
        Some("module"),
        "package must be type: module (no build step; OpenCode transpiles TS)"
    );

    // exports "." -> ./src/index.ts, either as a plain string or an object.
    let dot = pkg
        .get("exports")
        .and_then(|exports| exports.get("."))
        .unwrap_or_else(|| panic!("package.json exports must define \".\": {pkg}"));
    let target = match dot {
        Value::String(s) => s.as_str(),
        Value::Object(map) => map
            .get("import")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("exports[\".\"] must point at the server entrypoint: {dot}")),
        other => panic!("exports[\".\"] must be a string or object, got {other}"),
    };
    assert_eq!(target, "./src/index.ts");

    let files: Vec<&str> = pkg
        .get("files")
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("package.json must declare files: {pkg}"))
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        files.contains(&"src"),
        "files must ship the TypeScript sources, got {files:?}"
    );

    let deps = pkg
        .get("dependencies")
        .and_then(Value::as_object)
        .unwrap_or_else(|| panic!("package.json must declare dependencies: {pkg}"));
    assert_eq!(
        deps.get("@opencode/plugin").and_then(Value::as_str),
        Some("^2.5.1"),
        "the only runtime dependency must be @opencode/plugin ^2.5.1"
    );

    // No token/password/cookie plugin option may be introduced: auth reuses
    // the per-card dispatch token only. The entrypoint must therefore not
    // read anything but the optional url from ctx.options.
    assert!(
        !pkg.to_string().contains("BOARD_TOKEN"),
        "package.json must not carry a board token"
    );
}

#[test]
fn plugin_entrypoint_default_exports_plugin_define() {
    let index = read_plugin_file("src/index.ts");
    assert!(
        index.contains("Plugin.define"),
        "src/index.ts must use Plugin.define (V2-only; V1 returned-object plugins do not run in V2)"
    );
    assert!(
        index.contains("export default"),
        "src/index.ts must default-export the plugin definition"
    );
    assert!(
        index.contains("\"opencode-board\"") || index.contains("'opencode-board'"),
        "plugin id must be opencode-board"
    );
    for needle in [
        "ctx.session.hook",
        "ctx.tool.transform",
        "ctx.command.transform",
        "ctx.skill.transform",
    ] {
        assert!(
            index.contains(needle),
            "setup must register everything via ctx ({needle} missing from src/index.ts)"
        );
    }
}

#[test]
fn plugin_layout_is_complete_and_not_a_cargo_member() {
    for name in [
        "tsconfig.json",
        "README.md",
        "src/index.ts",
        "src/prompt.ts",
        "src/board-client.ts",
        "src/tools.ts",
        "src/commands.ts",
        "src/skill.ts",
    ] {
        let path = plugin_dir().join(name);
        assert!(path.is_file(), "plugin/{name} must exist");
    }

    // The plugin README is only a short pointer at the design doc.
    let readme = read_plugin_file("README.md");
    assert!(
        readme.contains("docs/opencode-plugin.md"),
        "plugin/README.md must point at docs/opencode-plugin.md"
    );
    assert!(
        readme.contains("github:fayaaz/opencode-board#main::path:plugin"),
        "plugin/README.md must document the install spec"
    );

    // The Rust board must not grow a Cargo workspace around the plugin:
    // plugin/ is a standalone package installed by OpenCode, not cargo.
    let cargo_toml =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"))
            .expect("Cargo.toml must be readable");
    assert!(
        !cargo_toml.contains("[workspace]"),
        "plugin/ must not be a Cargo workspace member"
    );
    assert!(
        !cargo_toml.contains("plugin"),
        "Cargo.toml must not reference the plugin package"
    );
}
