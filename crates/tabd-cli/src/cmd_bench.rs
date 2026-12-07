//! `tabd bench`: 200-case span-output & custom benchmark harness.

use std::path::PathBuf;
use std::sync::Arc;

use clap::{Args, ValueEnum};
use tabd_backends::{build_adapter, BackendAdapter, MockBackend, MockProfile};
use tabd_core::{Clock, SystemClock, VirtualClock};
use tabd_eval::{
    generate_span_200_suite, load_bench_dataset, run_bench, script_mock_for_bench_cases,
    BenchReport,
};

use crate::common::{
    enforce_local_only, load_explicit_or_default_config, write_json_file, CliError,
};

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum BenchSuiteArg {
    #[value(name = "span-200")]
    Span200,
    #[value(name = "custom")]
    Custom,
}

#[derive(Debug, Args)]
pub struct BenchArgs {
    /// Benchmark suite to run (`span-200` or `custom`).
    #[arg(long, value_enum, default_value_t = BenchSuiteArg::Span200)]
    pub suite: BenchSuiteArg,

    /// Path to JSONL dataset (required when `--suite custom`).
    #[arg(long)]
    pub dataset: Option<PathBuf>,

    /// Optional configuration TOML file.
    #[arg(long)]
    pub config: Option<PathBuf>,

    /// Backend tier or named `[models.<name>]` profile to benchmark (`fast`, `deep`, `mock`, or profile name).
    #[arg(long, default_value = "mock")]
    pub backend: String,

    /// Deterministic PRNG seed for `span-200` generation and mock responses.
    #[arg(long, default_value_t = 2025)]
    pub seed: u64,

    /// Truncate suite to the first N cases (useful for quick live-model checks).
    #[arg(long)]
    pub limit: Option<usize>,

    /// Optional output path to write the `BenchReport` as JSON.
    #[arg(long)]
    pub out: Option<PathBuf>,

    /// Print the `BenchReport` as JSON to stdout.
    #[arg(long)]
    pub json: bool,
}

pub async fn run(args: BenchArgs) -> Result<i32, CliError> {
    let config = load_explicit_or_default_config(args.config.as_deref())?;

    let mut cases = match args.suite {
        BenchSuiteArg::Span200 => generate_span_200_suite(args.seed),
        BenchSuiteArg::Custom => {
            let dataset_path = args.dataset.as_ref().ok_or_else(|| {
                CliError::Usage("--dataset <path> is required when --suite custom is selected".to_owned())
            })?;
            load_bench_dataset(dataset_path)?
        }
    };

    if let Some(limit) = args.limit {
        cases.truncate(limit);
    }

    let mut bench_cfg = config.clone();
    let (backend, clock): (Arc<dyn BackendAdapter>, Arc<dyn Clock>) = match args.backend.as_str() {
        "mock" => {
            let vclock = Arc::new(VirtualClock::new(10_000));
            let mock = MockBackend::with_virtual_clock(MockProfile::Fast, args.seed, vclock.clone());
            script_mock_for_bench_cases(&cases, &bench_cfg, &mock)?;
            (Arc::new(mock), vclock)
        }
        "fast" => {
            let tier_cfg = config
                .fast
                .as_ref()
                .or_else(|| config.resolve_backend("fast", None, None))
                .ok_or_else(|| {
                    CliError::Usage(
                        "no [fast] or [routing.fast] backend configured for --backend fast"
                            .to_owned(),
                    )
                })?;
            let clk: Arc<dyn Clock> = Arc::new(SystemClock::new());
            let adapter = build_adapter(tier_cfg, clk.clone())?;
            enforce_local_only(&config, "fast", adapter.as_ref())?;
            bench_cfg.fast = Some(tier_cfg.clone());
            (adapter, clk)
        }
        "deep" => {
            let tier_cfg = config
                .deep
                .as_ref()
                .or_else(|| config.resolve_backend("deep", None, None))
                .ok_or_else(|| {
                    CliError::Usage(
                        "no [deep] or [routing.deep] backend configured for --backend deep"
                            .to_owned(),
                    )
                })?;
            let clk: Arc<dyn Clock> = Arc::new(SystemClock::new());
            let adapter = build_adapter(tier_cfg, clk.clone())?;
            enforce_local_only(&config, "deep", adapter.as_ref())?;
            // `run_bench` reads `config.fast`; align it with the selected deep tier.
            bench_cfg.fast = Some(tier_cfg.clone());
            (adapter, clk)
        }
        profile_name => {
            let profile_cfg = config.models.get(profile_name).ok_or_else(|| {
                CliError::Usage(format!(
                    "unknown backend '{profile_name}': expected 'fast', 'deep', 'mock', or a named [models.<name>] profile"
                ))
            })?;
            let clk: Arc<dyn Clock> = Arc::new(SystemClock::new());
            let adapter = build_adapter(profile_cfg, clk.clone())?;
            enforce_local_only(&config, &format!("models.{profile_name}"), adapter.as_ref())?;
            bench_cfg.fast = Some(profile_cfg.clone());
            (adapter, clk)
        }
    };

    let report = run_bench(&cases, &bench_cfg, backend, clock).await?;

    if let Some(out_path) = &args.out {
        write_json_file(out_path, &report)?;
    }

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_human_report(&report, args.suite, &args.backend);
    }

    Ok(0)
}

fn print_human_report(r: &BenchReport, suite: BenchSuiteArg, backend_name: &str) {
    let suite_name = match suite {
        BenchSuiteArg::Span200 => "span-200",
        BenchSuiteArg::Custom => "custom",
    };

    println!("tabd bench report (suite={suite_name}, backend={backend_name})");
    println!(
        "  cases:                   {} (valid_parse: {}/{}, {:.1}%)",
        r.total_cases,
        r.valid_parse_count,
        r.total_cases,
        r.valid_parse_rate * 100.0
    );
    println!(
        "  precision / recall / F1: {:.3} / {:.3} / {:.3} (TP={}, FP={}, TN={}, FN={})",
        r.precision, r.recall, r.f1, r.true_positives, r.false_positives, r.true_negatives, r.false_negatives
    );
    println!(
        "  exact_match_rate:        {:.1}% ({}/{})",
        r.exact_match_rate * 100.0,
        r.exact_match_count,
        r.total_cases
    );
    println!(
        "  lookalike_fpr:           {:.1}% ({}/{} lookalikes)",
        r.false_positive_rate * 100.0,
        r.lookalike_false_positives,
        r.lookalike_negative_count
    );
    println!(
        "  output_tokens:           {} total ({:.1} mean/case, input={})",
        r.total_output_tokens, r.mean_output_tokens, r.total_input_tokens
    );
    println!(
        "  latency:                 p50={:.1} ms, p90={:.1} ms",
        r.latency_p50_ms, r.latency_p90_ms
    );
}
