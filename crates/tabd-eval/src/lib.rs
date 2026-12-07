//! Offline evaluation, trace persistence, deterministic replay, 200-case span
//! benchmark, fine-tuning export, and local GBDT filter trainer for `tabd`.

pub mod bench;
pub mod error;
pub mod export;
pub mod replay;
pub mod trace_log;
pub mod trainer;
pub mod usage;

pub use bench::{
    generate_span_200_suite, load_bench_dataset, run_bench, script_mock_for_bench_cases, BenchCase,
    BenchEditHistoryItem, BenchReport,
};
pub use error::EvalError;
pub use export::{export_traces, generate_lora_recipe, ExportFormat, ExportStats};
pub use replay::{
    generate_synthetic_traces, run_replay, run_replay_with_config, script_mock_for_synthetic_traces,
    synthetic_mock_backend, ReplayConfig, ReplayReport,
};
pub use trace_log::{
    default_trace_dir, purge_traces, read_traces, JsonlTraceLog, PurgeReport,
    DEFAULT_TRACE_RETENTION_DAYS,
};
pub use trainer::{extract_training_examples, FilterTrainer, TrainConfig, TrainReport, TrainingExample};
pub use usage::{aggregate_usage, UsageBucket, UsageReport};
