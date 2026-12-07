//! `tabd replay`: deterministic trace replay harness outputting all 8 spec metrics.

use std::path::PathBuf;
use std::sync::Arc;

use clap::{Args, ValueEnum};
use tabd_backends::{build_adapter, BackendAdapter, MockProfile};
use tabd_core::{Clock, VirtualClock};
use tabd_eval::{
    generate_synthetic_traces, read_traces, run_replay, synthetic_mock_backend, ReplayReport,
};

use crate::common::{
    enforce_local_only, load_explicit_or_default_config, write_json_file, CliError,
};

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum MockProfileArg {
    #[value(name = "fast")]
    Fast,
    #[value(name = "slow")]
    Slow,
}

impl From<MockProfileArg> for MockProfile {
    fn from(value: MockProfileArg) -> Self {
        match value {
            MockProfileArg::Fast => Self::Fast,
            MockProfileArg::Slow => Self::Slow,
        }
    }
}

#[derive(Debug, Args)]
pub struct ReplayArgs {
    /// Path to a JSONL trace file or directory (uses built-in synthetic traces if omitted).
    #[arg(long)]
    pub trace: Option<PathBuf>,

    /// Optional configuration TOML file.
    #[arg(long)]
    pub config: Option<PathBuf>,

    /// Mock latency/throughput profile (`fast` or `slow`).
    #[arg(long, value_enum)]
    pub mock_profile: Option<MockProfileArg>,

    /// Optional output path to write the `ReplayReport` as JSON.
    #[arg(long)]
    pub out: Option<PathBuf>,

    /// Print the `ReplayReport` as JSON to stdout.
    #[arg(long)]
    pub json: bool,
}

pub async fn run(args: ReplayArgs) -> Result<i32, CliError> {
    let config = load_explicit_or_default_config(args.config.as_deref())?;
    let is_synthetic = args.trace.is_none();

    let records = match &args.trace {
        Some(path) => read_traces(path)?,
        None => generate_synthetic_traces(),
    };

    let first_ts = records.first().map(|r| r.ts_ms).unwrap_or(0);
    let clock = Arc::new(VirtualClock::new(first_ts));

    let backend: Arc<dyn BackendAdapter> = if is_synthetic || args.mock_profile.is_some() || args.config.is_none() {
        let profile: MockProfile = args.mock_profile.unwrap_or(MockProfileArg::Fast).into();
        synthetic_mock_backend(profile, 42, clock.clone())
    } else if let Some(fast_cfg) = &config.fast {
        let clk: Arc<dyn Clock> = clock.clone();
        let adapter = build_adapter(fast_cfg, clk)?;
        enforce_local_only(&config, "fast", adapter.as_ref())?;
        adapter
    } else {
        synthetic_mock_backend(MockProfile::Fast, 42, clock.clone())
    };

    let report = run_replay(&records, &config, backend, clock).await?;

    if let Some(out_path) = &args.out {
        write_json_file(out_path, &report)?;
    }

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_human_report(&report, is_synthetic);
    }

    Ok(0)
}

fn print_human_report(r: &ReplayReport, is_synthetic: bool) {
    println!(
        "tabd replay report ({})",
        if is_synthetic {
            "synthetic prototype traces"
        } else {
            "recorded traces"
        }
    );
    println!("  1. retained_chars_per_hour:       {:.1} (retained={}, accepted={})", r.retained_chars_per_hour, r.total_retained_chars, r.total_accepted_chars);
    println!("  2. accept_rate:                   {:.1}% (accepted={}/{})", r.accept_rate * 100.0, r.total_accepted, r.total_shown);
    println!("     explicit_reject_rate:          {:.1}% (rejected={}, undone={})", r.explicit_reject_rate * 100.0, r.total_rejected, r.total_undone);
    println!("  3. suggestions_shown_per_minute:  {:.2} (total_shown={}, duration_ms={})", r.suggestions_shown_per_minute, r.total_shown, r.session_duration_ms);
    println!("  4. perceived_latency_p50_ms:      {:.1} ms  p90: {:.1} ms", r.perceived_latency_p50_ms, r.perceived_latency_p90_ms);
    println!("     cache_hit_p50_ms:              {:.1} ms  p90: {:.1} ms", r.cache_hit_p50_ms, r.cache_hit_p90_ms);
    println!("     fresh_p50_ms:                  {:.1} ms  p90: {:.1} ms  (trigger_wait_p50: {:.1} ms)", r.fresh_p50_ms, r.fresh_p90_ms, r.trigger_wait_p50_ms);
    println!("  5. no_model_share:                {:.1}% (type_through={}, speculative={}, plan_step={}, fresh={})", r.no_model_share * 100.0, r.type_through_shown, r.speculative_shown, r.plan_step_shown, r.fresh_shown);
    println!("  6. plan_completion_rate:          {:.1}% ({}/{})", r.plan_completion_rate * 100.0, r.plan_steps_accepted, r.plan_steps_offered);
    println!("  7. next_location_hit_at_1:        {:.1}%  hit@3: {:.1}% (checks={})", r.next_location_hit_at_1 * 100.0, r.next_location_hit_at_3 * 100.0, r.next_location_checks);
    println!("  8. input_tokens_per_retained_ch:  {:.2}  output_tokens_per_retained_ch: {:.2} (in={}, cached={}, out={})", r.input_tokens_per_retained_char, r.output_tokens_per_retained_char, r.total_input_tokens, r.total_cached_input_tokens, r.total_output_tokens);
}
