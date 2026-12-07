//! `tabd trace`: purge and export local JSONL trace logs.

use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};
use tabd_eval::{
    default_trace_dir, export_traces, generate_lora_recipe, purge_traces, read_traces,
    ExportFormat, DEFAULT_TRACE_RETENTION_DAYS,
};

use crate::common::CliError;

#[derive(Debug, Args)]
pub struct TraceCmd {
    #[command(subcommand)]
    pub action: TraceSubcommand,
}

#[derive(Debug, Subcommand)]
pub enum TraceSubcommand {
    /// Purge local JSONL trace logs.
    Purge(TracePurgeArgs),
    /// Export traces to Zeta or Sweep JSONL fine-tuning format.
    Export(TraceExportArgs),
}

#[derive(Debug, Args)]
pub struct TracePurgeArgs {
    /// Delete trace files older than this many days (default: 30).
    #[arg(long, conflicts_with = "all")]
    pub older_than: Option<u32>,

    /// Delete all trace files regardless of age.
    #[arg(long, conflicts_with = "older_than")]
    pub all: bool,

    /// Trace root directory (defaults to `$XDG_DATA_HOME/tabd/traces`).
    #[arg(long)]
    pub dir: Option<PathBuf>,

    /// Skip interactive confirmation prompt.
    #[arg(long, short = 'y')]
    pub yes: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ExportFormatArg {
    #[value(name = "zeta")]
    Zeta,
    #[value(name = "sweep")]
    Sweep,
}

impl From<ExportFormatArg> for ExportFormat {
    fn from(value: ExportFormatArg) -> Self {
        match value {
            ExportFormatArg::Zeta => Self::Zeta,
            ExportFormatArg::Sweep => Self::Sweep,
        }
    }
}

#[derive(Debug, Args)]
pub struct TraceExportArgs {
    /// Output dataset format (`zeta` or `sweep`).
    #[arg(long, value_enum)]
    pub format: ExportFormatArg,

    /// Output JSONL file path.
    #[arg(long)]
    pub out: PathBuf,

    /// Input trace file or directory (defaults to `$XDG_DATA_HOME/tabd/traces`).
    #[arg(long)]
    pub traces: Option<PathBuf>,

    /// Print the reproducible LoRA fine-tuning recipe for the exported dataset.
    #[arg(long)]
    pub recipe: bool,
}

pub fn run(cmd: TraceCmd) -> Result<i32, CliError> {
    match cmd.action {
        TraceSubcommand::Purge(args) => run_purge(args),
        TraceSubcommand::Export(args) => run_export(args),
    }
}

fn run_purge(args: TracePurgeArgs) -> Result<i32, CliError> {
    let trace_dir = args.dir.unwrap_or_else(default_trace_dir);
    let scope_desc = if args.all {
        "ALL trace files".to_owned()
    } else {
        let days = args.older_than.unwrap_or(DEFAULT_TRACE_RETENTION_DAYS);
        format!("trace files older than {days} days")
    };

    if !args.yes {
        if !io::stdin().is_terminal() {
            return Err(CliError::Usage(
                "refusing to purge traces in non-interactive mode without --yes".to_owned(),
            ));
        }
        print!("Purge {scope_desc} in {}? [y/N]: ", trace_dir.display());
        io::stdout()
            .flush()
            .map_err(|e| CliError::io("stdout", e))?;
        let mut answer = String::new();
        io::stdin()
            .read_line(&mut answer)
            .map_err(|e| CliError::io("stdin", e))?;
        let trimmed = answer.trim().to_ascii_lowercase();
        if trimmed != "y" && trimmed != "yes" {
            println!("aborted");
            return Ok(0);
        }
    }

    let report = purge_traces(&trace_dir, args.older_than, args.all)?;
    println!("trace purge complete ({})", trace_dir.display());
    println!("  files_deleted: {}", report.files_deleted);
    println!("  bytes_freed:   {}", report.bytes_freed);
    println!("  dirs_removed:  {}", report.dirs_removed);
    Ok(0)
}

fn run_export(args: TraceExportArgs) -> Result<i32, CliError> {
    let traces_path = args.traces.unwrap_or_else(default_trace_dir);
    let records = read_traces(&traces_path)?;
    let format: ExportFormat = args.format.into();
    let stats = export_traces(&records, format, &args.out)?;

    println!("exported {:?} dataset to {}", stats.format, stats.output_path.display());
    println!("  total_records_read: {}", stats.total_records_read);
    println!("  examples_exported:  {}", stats.examples_exported);
    println!("  positive_examples:  {}", stats.positive_examples);
    println!("  negative_examples:  {}", stats.negative_examples);
    println!("  skipped_records:    {}", stats.skipped_records);

    if args.recipe {
        let recipe = generate_lora_recipe(format, &args.out);
        println!("\n{recipe}");
    }

    Ok(0)
}
