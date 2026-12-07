//! `tabd usage`: granular token, prompt-cache, billing, and dollar-cost report over local traces.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{Args, ValueEnum};
use tabd_eval::{aggregate_usage, default_trace_dir, read_traces, UsageBucket, UsageReport};

use crate::common::CliError;

const ONE_HOUR_MS: u64 = 3_600_000;
const ONE_DAY_MS: u64 = 86_400_000;

#[derive(Debug, Clone, Copy, Default, ValueEnum)]
pub enum SinceWindowArg {
    #[value(name = "24h")]
    Hours24,
    #[value(name = "7d")]
    Days7,
    #[value(name = "30d")]
    Days30,
    #[default]
    #[value(name = "all")]
    All,
}

impl SinceWindowArg {
    fn to_since_ts_ms(self, now_ms: u64) -> Option<u64> {
        match self {
            Self::Hours24 => Some(now_ms.saturating_sub(24 * ONE_HOUR_MS)),
            Self::Days7 => Some(now_ms.saturating_sub(7 * ONE_DAY_MS)),
            Self::Days30 => Some(now_ms.saturating_sub(30 * ONE_DAY_MS)),
            Self::All => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Hours24 => "24h",
            Self::Days7 => "7d",
            Self::Days30 => "30d",
            Self::All => "all",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, ValueEnum)]
pub enum UsageDimensionArg {
    #[default]
    #[value(name = "all")]
    All,
    #[value(name = "model")]
    Model,
    #[value(name = "role")]
    Role,
    #[value(name = "language")]
    Language,
    #[value(name = "day")]
    Day,
}

#[derive(Debug, Args)]
pub struct UsageArgs {
    /// Input trace file or directory (defaults to `$XDG_DATA_HOME/tabd/traces`).
    #[arg(long)]
    pub traces: Option<PathBuf>,

    /// Time window filter (`24h`, `7d`, `30d`, `all`).
    #[arg(long, value_enum, default_value_t = SinceWindowArg::All)]
    pub since: SinceWindowArg,

    /// Breakdown dimension (`all`, `model`, `role`, `language`, `day`).
    #[arg(long, value_enum, default_value_t = UsageDimensionArg::All)]
    pub by: UsageDimensionArg,

    /// Emit raw JSON `UsageReport`.
    #[arg(long)]
    pub json: bool,
}

pub fn run(args: UsageArgs) -> Result<i32, CliError> {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let since_ts_ms = args.since.to_since_ts_ms(now_ms);

    let records = match &args.traces {
        Some(path) => read_traces(path)?,
        None => {
            let dir = default_trace_dir();
            if dir.exists() {
                read_traces(&dir)?
            } else {
                Vec::new()
            }
        }
    };

    let report = aggregate_usage(&records, since_ts_ms);

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(0);
    }

    print_human_report(&report, args.since, args.by);
    Ok(0)
}

fn print_human_report(report: &UsageReport, since: SinceWindowArg, by: UsageDimensionArg) {
    let t = &report.totals;
    println!("tabd usage (window: {})", since.label());
    println!(
        "  requests:        {}  (billing units: {:.2})",
        t.requests, t.billing_units
    );
    println!(
        "  tokens:          {} input ({} cached, {} cache_write, {:.1}% cache hit) / {} output",
        t.input_tokens,
        t.cached_input_tokens,
        t.cache_write_tokens,
        t.cache_hit_ratio * 100.0,
        t.output_tokens
    );
    println!(
        "  spend:           ${:.4}  (cache savings: ${:.4})",
        t.cost_usd, t.cache_savings_usd
    );
    println!(
        "  retention:       {} accepted, {} retained (${:.4}/1k retained ch, {:.2} tok/retained ch)",
        t.accepted_chars,
        t.retained_chars,
        t.usd_per_1k_retained_chars,
        t.tokens_per_retained_char
    );

    match by {
        UsageDimensionArg::All => {
            print_dimension("By Model", &report.by_model);
            print_dimension("By Role", &report.by_role);
            print_dimension("By Language", &report.by_language);
            print_dimension("By Day (UTC)", &report.by_day);
        }
        UsageDimensionArg::Model => print_dimension("By Model", &report.by_model),
        UsageDimensionArg::Role => print_dimension("By Role", &report.by_role),
        UsageDimensionArg::Language => print_dimension("By Language", &report.by_language),
        UsageDimensionArg::Day => print_dimension("By Day (UTC)", &report.by_day),
    }
}

fn print_dimension(title: &str, buckets: &[UsageBucket]) {
    println!("\n{title}:");
    if buckets.is_empty() {
        println!("  <no records>");
        return;
    }
    println!(
        "  {:<24} {:>6} {:>10} {:>10} {:>8} {:>9} {:>7} {:>10} {:>10} {:>8} {:>9}",
        "key",
        "reqs",
        "in_tok",
        "cached",
        "c_write",
        "out_tok",
        "hit%",
        "cost_usd",
        "saved_usd",
        "ret_ch",
        "$/1k_ret"
    );
    for b in buckets {
        println!(
            "  {:<24} {:>6} {:>10} {:>10} {:>8} {:>9} {:>6.1}% {:>9.4} {:>9.4} {:>8} {:>9.4}",
            b.key,
            b.requests,
            b.input_tokens,
            b.cached_input_tokens,
            b.cache_write_tokens,
            b.output_tokens,
            b.cache_hit_ratio * 100.0,
            b.cost_usd,
            b.cache_savings_usd,
            b.retained_chars,
            b.usd_per_1k_retained_chars
        );
    }
}
