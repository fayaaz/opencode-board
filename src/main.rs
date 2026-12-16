use std::path::PathBuf;

use opencode_board::{build_app, parse_opencode_password, Config, HostBridgeMode};

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_owned())
}

fn truthy(value: Option<String>) -> bool {
    value
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn opencode_password() -> Option<String> {
    if let Ok(file) = std::env::var("OPENCODE_PASSWORD_FILE") {
        if !file.is_empty() {
            match std::fs::read_to_string(&file) {
                Ok(contents) => {
                    if let Some(password) = parse_opencode_password(&contents) {
                        return Some(password);
                    }
                }
                Err(err) => tracing::warn!("failed to read OPENCODE_PASSWORD_FILE {file}: {err}"),
            }
        }
    }
    std::env::var("OPENCODE_PASSWORD")
        .ok()
        .filter(|v| !v.is_empty())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let database_url = env_or("DATABASE_URL", "sqlite:/data/board.db?mode=rwc");
    let opencode_url = env_or("OPENCODE_URL", "http://127.0.0.1:49374");
    let project_roots: Vec<PathBuf> = std::env::var("BOARD_PROJECT_ROOTS")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect();
    let cookie_secure = truthy(std::env::var("COOKIE_SECURE").ok());
    let port: u16 = env_or("PORT", "8787").parse().unwrap_or(8787);
    // Advertise this board's URL to dispatched agents (for the `board`
    // CLI) unless the operator configured an explicit public URL.
    if std::env::var("BOARD_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .is_none()
        && std::env::var("BOARD_PUBLIC_URL")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .is_none()
    {
        std::env::set_var("BOARD_URL", format!("http://127.0.0.1:{port}"));
    }

    let coordinator_enabled = std::env::var("COORDINATOR_ENABLED")
        .map(|v| truthy(Some(v)))
        .unwrap_or(true);
    let coordinator_interval_secs: u64 = env_or("COORDINATOR_INTERVAL_SECS", "30")
        .parse()
        .unwrap_or(30);
    let acceptance_timeout_secs: u64 = env_or("ACCEPTANCE_TIMEOUT_SECS", "900")
        .parse()
        .unwrap_or(900);
    let acceptance_grace_secs: u64 = env_or("ACCEPTANCE_GRACE_SECS", "60").parse().unwrap_or(60);
    let chat_reply_timeout_secs: u64 = env_or("CHAT_REPLY_TIMEOUT_SECS", "60")
        .parse()
        .unwrap_or(60);
    let landing_test_command = env_or("LANDING_TEST_COMMAND", "cargo test");
    let timeout_secs = |names: &[&str], default: u64| -> u64 {
        for name in names {
            if let Ok(raw) = std::env::var(name) {
                if let Ok(parsed) = raw.trim().parse::<u64>() {
                    if parsed > 0 {
                        return parsed;
                    }
                }
            }
        }
        default
    };
    let pre_worktree_command_timeout_secs = timeout_secs(
        &[
            "PRE_WORKTREE_COMMAND_TIMEOUT_SECS",
            "WORKFLOW_PRE_WORKTREE_TIMEOUT_SECS",
        ],
        300,
    );
    let pre_landing_command_timeout_secs = timeout_secs(
        &[
            "PRE_LANDING_COMMAND_TIMEOUT_SECS",
            "WORKFLOW_PRE_LANDING_TIMEOUT_SECS",
        ],
        120,
    );
    let post_landing_command_timeout_secs = timeout_secs(
        &[
            "POST_LANDING_COMMAND_TIMEOUT_SECS",
            "WORKFLOW_POST_LANDING_TIMEOUT_SECS",
        ],
        120,
    );
    let custom_landing_command_timeout_secs = timeout_secs(
        &[
            "CUSTOM_LANDING_COMMAND_TIMEOUT_SECS",
            "WORKFLOW_CUSTOM_LANDING_TIMEOUT_SECS",
        ],
        300,
    );
    let landing_test_command_timeout_secs = timeout_secs(
        &[
            "LANDING_TEST_COMMAND_TIMEOUT_SECS",
            "WORKFLOW_TEST_COMMAND_TIMEOUT_SECS",
        ],
        1800,
    );
    let review_timeout_secs: u64 = env_or("REVIEW_TIMEOUT_SECS", "300").parse().unwrap_or(300);
    let review_poll_interval_ms: u64 = env_or("REVIEW_POLL_INTERVAL_MS", "200")
        .parse()
        .unwrap_or(200);
    // The containerised board is a pure control plane: host git/filesystem
    // access goes through the host OpenCode bridge by default. Local mode
    // remains available for development where the board shares the host
    // filesystem (and is what `Config::for_test` uses).
    let host_bridge = match std::env::var("BOARD_HOST_BRIDGE")
        .ok()
        .map(|value| value.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("local") => HostBridgeMode::Local,
        _ => HostBridgeMode::Opencode,
    };

    let config = Config {
        database_url,
        opencode_url,
        opencode_password: opencode_password(),
        project_roots,
        cookie_secure,
        coordinator_enabled,
        coordinator_interval_secs,
        acceptance_timeout_secs,
        acceptance_grace_secs,
        chat_reply_timeout_secs,
        landing_test_command,
        pre_worktree_command_timeout_secs,
        pre_landing_command_timeout_secs,
        post_landing_command_timeout_secs,
        custom_landing_command_timeout_secs,
        landing_test_command_timeout_secs,
        board_url: None,
        review_timeout_secs,
        review_poll_interval_ms,
        host_bridge,
    };

    let app = build_app(config).await?;
    let addr = std::net::SocketAddr::from(([0, 0, 0, 0], port));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!("listening on {addr}");
    axum::serve(listener, app).await?;
    Ok(())
}
