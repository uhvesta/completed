//! `tabd`: single static binary wiring `tabd-core`, `tabd-backends`, `tabd-engine`,
//! `tabd-protocol`, and `tabd-eval`.

mod cmd_bench;
mod cmd_config;
mod cmd_filter;
mod cmd_lsp;
mod cmd_replay;
mod cmd_secret;
mod cmd_status;
mod cmd_trace;
mod cmd_usage;
mod common;

use std::process::ExitCode;

use clap::{Parser, Subcommand};

use crate::common::CliError;

#[derive(Debug, Parser)]
#[command(
    name = "tabd",
    version,
    about = "Tabd: editor-agnostic next-edit & inline completion daemon"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run the LSP 3.18 + Tabd stdio daemon (and optional Unix IPC / loopback HTTP proxy).
    Lsp(cmd_lsp::LspArgs),
    /// Query the running daemon's Unix domain socket status snapshot.
    Status(cmd_status::StatusArgs),
    /// Configuration generation and management commands.
    Config(cmd_config::ConfigCmd),
    /// Local JSONL trace log maintenance and dataset export.
    Trace(cmd_trace::TraceCmd),
    /// Replay recorded or synthetic traces under VirtualClock and emit all 8 spec metrics.
    Replay(cmd_replay::ReplayArgs),
    /// Run the 200-case span-output or custom benchmark suite.
    Bench(cmd_bench::BenchArgs),
    /// Train the local GBDT Stage-3 suggestion filter from recorded traces.
    Filter(cmd_filter::FilterCmd),
    /// Manage API secrets in the OS keychain (`set`, `check`, `delete`).
    Secret(cmd_secret::SecretCmd),
    /// Show granular token, prompt-cache, billing, and dollar-cost usage over traces.
    Usage(cmd_usage::UsageArgs),
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match dispatch(cli).await {
        Ok(0) => ExitCode::SUCCESS,
        Ok(code) => ExitCode::from(code.clamp(1, 255) as u8),
        Err(err) => {
            eprintln!("tabd error: {err}");
            ExitCode::FAILURE
        }
    }
}

async fn dispatch(cli: Cli) -> Result<i32, CliError> {
    match cli.command {
        Commands::Lsp(args) => cmd_lsp::run(args).await,
        Commands::Status(args) => cmd_status::run(args).await,
        Commands::Config(cmd) => cmd_config::run(cmd),
        Commands::Trace(cmd) => cmd_trace::run(cmd),
        Commands::Replay(args) => cmd_replay::run(args).await,
        Commands::Bench(args) => cmd_bench::run(args).await,
        Commands::Filter(cmd) => cmd_filter::run(cmd),
        Commands::Secret(cmd) => cmd_secret::run(cmd),
        Commands::Usage(args) => cmd_usage::run(args),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;

    use tabd_backends::build_adapter;
    use tabd_core::{BackendPreset, Config, SystemClock, TriggerPreset};

    use crate::common::{enforce_local_only, load_lsp_config};

    #[test]
    fn lsp_config_precedence_workspace_overrides_cli_and_default() {
        let base = std::env::temp_dir().join(format!("tabd_cli_cfg_prec_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let ws = base.join("ws");
        fs::create_dir_all(&ws).unwrap();

        let cli_cfg_path = base.join("cli.toml");
        let mut cli_cfg = Config::from_presets(BackendPreset::LocalSmall, TriggerPreset::Frugal);
        cli_cfg.fast.as_mut().unwrap().model = "cli-model".into();
        cli_cfg.save_toml(&cli_cfg_path).unwrap();

        // Without workspace .tabd.toml, --config wins
        let (loaded_cli, src_cli) = load_lsp_config(Some(&ws), Some(&cli_cfg_path)).unwrap();
        assert_eq!(src_cli.as_deref(), Some(cli_cfg_path.as_path()));
        assert_eq!(loaded_cli.fast.unwrap().model, "cli-model");

        // With workspace .tabd.toml, workspace overrides --config
        let ws_cfg_path = ws.join(".tabd.toml");
        let mut ws_cfg = Config::from_presets(BackendPreset::LocalSmall, TriggerPreset::Eager);
        ws_cfg.fast.as_mut().unwrap().model = "ws-model".into();
        ws_cfg.save_toml(&ws_cfg_path).unwrap();

        let (loaded_ws, src_ws) = load_lsp_config(Some(&ws), Some(&cli_cfg_path)).unwrap();
        assert_eq!(src_ws.as_deref(), Some(ws_cfg_path.as_path()));
        assert_eq!(loaded_ws.fast.unwrap().model, "ws-model");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn enforce_local_only_blocks_non_local_adapter() {
        let mut cfg = Config::from_presets(BackendPreset::HostedFast, TriggerPreset::Balanced);
        cfg.local_only = true;
        let clock = Arc::new(SystemClock::new());
        let adapter = build_adapter(cfg.fast.as_ref().unwrap(), clock).unwrap();
        assert!(enforce_local_only(&cfg, "fast", adapter.as_ref()).is_err());
    }
}
