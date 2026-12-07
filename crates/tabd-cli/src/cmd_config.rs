//! `tabd config`: configuration generation and inspection commands.

use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};
use tabd_core::{BackendPreset, Config, TriggerPreset};

use crate::common::{preferred_user_config_path, CliError};

#[derive(Debug, Args)]
pub struct ConfigCmd {
    #[command(subcommand)]
    pub action: ConfigSubcommand,
}

#[derive(Debug, Subcommand)]
pub enum ConfigSubcommand {
    /// Generate a ready-to-use `tabd.toml` configuration file.
    Init(ConfigInitArgs),
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum BackendPresetArg {
    #[value(name = "local-small")]
    LocalSmall,
    #[value(name = "hosted-fast")]
    HostedFast,
    #[value(name = "quality")]
    Quality,
}

impl From<BackendPresetArg> for BackendPreset {
    fn from(value: BackendPresetArg) -> Self {
        match value {
            BackendPresetArg::LocalSmall => Self::LocalSmall,
            BackendPresetArg::HostedFast => Self::HostedFast,
            BackendPresetArg::Quality => Self::Quality,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum TriggerPresetArg {
    #[value(name = "eager")]
    Eager,
    #[value(name = "balanced")]
    Balanced,
    #[value(name = "frugal")]
    Frugal,
}

impl From<TriggerPresetArg> for TriggerPreset {
    fn from(value: TriggerPresetArg) -> Self {
        match value {
            TriggerPresetArg::Eager => Self::Eager,
            TriggerPresetArg::Balanced => Self::Balanced,
            TriggerPresetArg::Frugal => Self::Frugal,
        }
    }
}

#[derive(Debug, Args)]
pub struct ConfigInitArgs {
    /// Backend tier preset (`local-small`, `hosted-fast`, or `quality`).
    #[arg(long, value_enum, default_value_t = BackendPresetArg::LocalSmall)]
    pub preset: BackendPresetArg,

    /// Trigger cadence preset (`eager`, `balanced`, or `frugal`).
    #[arg(long, value_enum, default_value_t = TriggerPresetArg::Balanced)]
    pub trigger: TriggerPresetArg,

    /// Output path for the generated TOML config (defaults to user config path).
    #[arg(long)]
    pub out: Option<PathBuf>,

    /// Overwrite an existing file at `--out`.
    #[arg(long)]
    pub force: bool,
}

pub fn run(cmd: ConfigCmd) -> Result<i32, CliError> {
    match cmd.action {
        ConfigSubcommand::Init(args) => run_init(args),
    }
}

fn run_init(args: ConfigInitArgs) -> Result<i32, CliError> {
    let out_path = args.out.unwrap_or_else(preferred_user_config_path);
    if out_path.exists() && !args.force {
        return Err(CliError::Usage(format!(
            "config file already exists at {} (pass --force to overwrite)",
            out_path.display()
        )));
    }

    let backend_preset: BackendPreset = args.preset.into();
    let trigger_preset: TriggerPreset = args.trigger.into();
    let cfg = Config::from_presets(backend_preset, trigger_preset);
    cfg.save_toml(&out_path)?;

    println!("wrote tabd config to {}", out_path.display());
    println!("  backend_preset: {:?}", cfg.backend_preset);
    println!("  trigger_preset: {:?}", cfg.trigger_preset);
    println!("  local_only:     {}", cfg.local_only);
    if let Some(fast) = &cfg.fast {
        println!(
            "  fast:           adapter={} model={} format={:?}",
            fast.adapter, fast.model, fast.format
        );
    }
    if let Some(deep) = &cfg.deep {
        println!(
            "  deep:           adapter={} model={} format={:?}",
            deep.adapter, deep.model, deep.format
        );
    }

    Ok(0)
}
