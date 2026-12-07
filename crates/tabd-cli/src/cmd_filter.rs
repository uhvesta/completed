//! `tabd filter`: train and evaluate the local GBDT Stage-3 suggestion filter.

use std::path::PathBuf;

use clap::{Args, Subcommand};
use tabd_eval::{read_traces, FilterTrainer, TrainConfig, TrainReport};

use crate::common::CliError;

#[derive(Debug, Args)]
pub struct FilterCmd {
    #[command(subcommand)]
    pub action: FilterSubcommand,
}

#[derive(Debug, Subcommand)]
pub enum FilterSubcommand {
    /// Train a local `FilterModel` from recorded JSONL traces.
    Train(FilterTrainArgs),
}

#[derive(Debug, Args)]
pub struct FilterTrainArgs {
    /// Path to JSONL trace file or directory.
    #[arg(long)]
    pub traces: PathBuf,

    /// Output path for the trained `FilterModel` JSON.
    #[arg(long)]
    pub out: PathBuf,

    /// Minimum predicted acceptance probability threshold (`[0.0, 1.0]`).
    #[arg(long, default_value_t = 0.25)]
    pub cost_ratio: f32,

    /// Save the trained model even if cross-validation did not beat the baseline.
    #[arg(long)]
    pub force: bool,

    /// Print the `TrainReport` as JSON to stdout.
    #[arg(long)]
    pub json: bool,
}

pub fn run(cmd: FilterCmd) -> Result<i32, CliError> {
    match cmd.action {
        FilterSubcommand::Train(args) => run_train(args),
    }
}

fn run_train(args: FilterTrainArgs) -> Result<i32, CliError> {
    if !(0.0..=1.0).contains(&args.cost_ratio) || args.cost_ratio.is_nan() {
        return Err(CliError::Usage(format!(
            "--cost-ratio ({}) must be within [0.0, 1.0]",
            args.cost_ratio
        )));
    }

    let records = read_traces(&args.traces)?;
    let train_cfg = TrainConfig {
        cost_ratio: args.cost_ratio,
        ..TrainConfig::default()
    };
    let (model, report) = FilterTrainer::train(&records, &train_cfg)?;

    let saved = if report.improved || args.force {
        model.save_json(&args.out)?;
        true
    } else {
        false
    };

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_human_report(&report, &args.out, saved);
    }

    Ok(0)
}

fn print_human_report(r: &TrainReport, out_path: &std::path::Path, saved: bool) {
    println!("tabd filter train report");
    println!(
        "  examples:                    {} (pos={}, neg={})",
        r.total_examples, r.positive_examples, r.negative_examples
    );
    println!("  cost_ratio:                  {:.2}", r.cost_ratio);
    println!("  num_trees:                   {}", r.num_trees);
    println!(
        "  retained_chars_per_shown:    baseline={:.2}, trained={:.2}",
        r.baseline_retained_per_shown, r.trained_retained_per_shown
    );
    println!(
        "  show_rate:                   baseline={:.1}%, trained={:.1}%",
        r.baseline_show_rate * 100.0,
        r.trained_show_rate * 100.0
    );
    println!(
        "  cv_log_loss:                 baseline={:.4}, trained={:.4}",
        r.cv_log_loss_baseline, r.cv_log_loss_trained
    );
    println!("  improved:                    {}", r.improved);
    if saved {
        println!("  model_saved:                 {}", out_path.display());
    } else {
        println!(
            "  model_saved:                 no (did not beat baseline; pass --force to write {})",
            out_path.display()
        );
    }
}
