//! `tabd lsp`: stdio LSP 3.18 + Tabd daemon with Unix socket IPC and optional HTTP proxy.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};

use clap::Args;
use tabd_backends::{build_adapter, BackendAdapter};
use tabd_core::{
    Clock, Config, IgnorePolicy, QuotaLimits, QuotaTracker, SystemClock,
};
use tabd_engine::{Bm25Index, TabdEngine};
use tabd_eval::JsonlTraceLog;
use tabd_protocol::{HttpProxyServer, LspServer};
#[cfg(unix)]
use tabd_protocol::IpcServer;
use tokio::io::BufReader;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

use crate::common::{
    enforce_local_only, load_lsp_config, resolve_workspace_root, CliError,
};

#[derive(Debug, Args)]
pub struct LspArgs {
    /// Path to configuration TOML file (overridden by workspace `.tabd.toml` if present).
    #[arg(long)]
    pub config: Option<PathBuf>,

    /// Workspace root directory (defaults to current working directory).
    #[arg(long)]
    pub workspace: Option<PathBuf>,

    /// Enable the hardened loopback-only OpenAI-compatible HTTP proxy.
    #[arg(long)]
    pub http_proxy: bool,

    /// Write daemon logs to this file instead of stderr (never stdout).
    #[arg(long)]
    pub log_file: Option<PathBuf>,

    /// Compatibility flag passed by LSP clients such as vscode-languageclient (stdio is always used).
    #[arg(long, hide = true)]
    pub stdio: bool,
}

pub async fn run(args: LspArgs) -> Result<i32, CliError> {
    init_tracing(args.log_file.as_deref())?;

    let workspace_root = resolve_workspace_root(args.workspace.as_deref());
    let (mut config, config_source) =
        load_lsp_config(workspace_root.as_deref(), args.config.as_deref())?;
    if config.security.consent_store_path.is_none() {
        config.security.consent_store_path =
            dirs::data_local_dir().map(|d| d.join("tabd").join("consent.json"));
    }
    config.validate()?;

    tracing::info!(
        config_source = ?config_source,
        workspace = ?workspace_root,
        local_only = config.local_only,
        "starting tabd lsp daemon"
    );

    let clock: Arc<dyn Clock> = Arc::new(SystemClock::new());

    let mut named_models = HashMap::new();
    for (name, model_cfg) in &config.models {
        let adapter = build_adapter(model_cfg, clock.clone())?;
        enforce_local_only(&config, &format!("models.{name}"), adapter.as_ref())?;
        named_models.insert(name.clone(), adapter);
    }
    let fast_backend = if let Some(name) = config.routing.fast.as_deref() {
        named_models.get(name).cloned()
    } else {
        build_tier_adapter(&config, "fast", config.fast.as_ref(), &clock)?
    };
    let deep_backend = if let Some(name) = config
        .routing
        .deep
        .as_deref()
        .or(config.routing.on_demand.as_deref())
        .or(config.routing.plan.as_deref())
    {
        named_models.get(name).cloned()
    } else {
        build_tier_adapter(&config, "deep", config.deep.as_ref(), &clock)?
    };

    let trace_log = Arc::new(JsonlTraceLog::from_config(
        &config,
        workspace_root.as_deref(),
    )?);
    if config.trace.enabled {
        match trace_log.purge_expired(config.trace.retention_days) {
            Ok(report) if report.files_deleted > 0 => {
                tracing::info!(
                    files_deleted = report.files_deleted,
                    bytes_freed = report.bytes_freed,
                    retention_days = config.trace.retention_days,
                    "purged expired trace files on startup"
                );
            }
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(error = %err, "failed to purge expired traces on startup");
            }
        }
    }

    let engine = TabdEngine::new(
        config.clone(),
        clock.clone(),
        fast_backend.clone(),
        deep_backend.clone(),
        trace_log,
        workspace_root.as_deref(),
    )?
    .with_named_models(named_models.clone());

    let engine = Arc::new(Mutex::new(engine));

    if config.context.workspace_index_enabled {
        if let Some(ws) = workspace_root.clone().filter(|p| p.is_dir()) {
            let is_root_or_home =
                ws.parent().is_none() || dirs::home_dir().as_deref() == Some(ws.as_path());
            if !is_root_or_home {
                let extra_globs = config.security.extra_ignore_globs.clone();
                let max_bytes = config.security.max_file_bytes;
                let engine_for_idx = engine.clone();
                tokio::spawn(async move {
                    let built = tokio::task::spawn_blocking(move || {
                        let ignore = IgnorePolicy::new(Some(&ws), &extra_globs, max_bytes).ok()?;
                        Some(Bm25Index::build_from_workspace(&ws, &ignore))
                    })
                    .await
                    .ok()
                    .flatten();
                    if let Some(index) = built {
                        tracing::debug!(
                            chunks = index.chunk_count(),
                            "built workspace BM25 index in background"
                        );
                        let mut guard = engine_for_idx.lock().await;
                        guard.set_workspace_index(index);
                    }
                });
            }
        }
    }

    #[cfg(unix)]
    let ipc_cancel = CancellationToken::new();
    #[cfg(unix)]
    let ipc_handle = match IpcServer::bind(engine.clone(), workspace_root.as_deref()).await {
        Ok(server) => {
            tracing::info!(socket = %server.socket_path().display(), "status IPC socket ready");
            Some(server.spawn(ipc_cancel.clone()))
        }
        Err(err) => {
            tracing::warn!(error = %err, "failed to bind status IPC socket; continuing without IPC");
            None
        }
    };

    let proxy_cancel = CancellationToken::new();
    let proxy_handle = if args.http_proxy || config.http_proxy.enabled {
        let proxy_backend = fast_backend
            .clone()
            .or_else(|| {
                config
                    .routing
                    .fast
                    .as_deref()
                    .and_then(|name| named_models.get(name).cloned())
            })
            .or_else(|| deep_backend.clone())
            .or_else(|| {
                config
                    .routing
                    .deep
                    .as_deref()
                    .and_then(|name| named_models.get(name).cloned())
            })
            .ok_or_else(|| {
                CliError::Usage(
                    "cannot start --http-proxy without a configured [fast], [deep], or [routing] backend"
                        .to_owned(),
                )
            })?;

        let mut proxy_cfg = config.http_proxy.clone();
        proxy_cfg.enabled = true;

        let proxy_quota = Arc::new(QuotaTracker::new(clock.clone()));
        configure_proxy_quota(
            &proxy_quota,
            &config,
            fast_backend.as_deref(),
            deep_backend.as_deref(),
            &named_models,
        );

        let proxy = HttpProxyServer::bind(
            &proxy_cfg,
            proxy_backend,
            proxy_quota,
            None,
            Some(clock.clone()),
            None,
        )
        .await?;

        eprintln!(
            "tabd http-proxy listening at http://{} (bearer token: {})",
            proxy.local_addr(),
            proxy.bearer_token()
        );
        tracing::info!(addr = %proxy.local_addr(), "HTTP proxy listening on loopback");
        Some(proxy.spawn(proxy_cancel.clone()))
    } else {
        None
    };

    let server = LspServer::new(engine, &config).with_clock(clock);
    let stdin = BufReader::new(tokio::io::stdin());
    let stdout = tokio::io::stdout();
    let lsp_result = server.run(stdin, stdout).await;

    proxy_cancel.cancel();
    if let Some(handle) = proxy_handle {
        let _ = handle.await;
    }

    #[cfg(unix)]
    {
        ipc_cancel.cancel();
        if let Some(handle) = ipc_handle {
            let _ = handle.await;
        }
    }

    Ok(lsp_result?)
}

fn build_tier_adapter(
    config: &Config,
    tier: &str,
    tier_cfg: Option<&tabd_core::BackendConfig>,
    clock: &Arc<dyn Clock>,
) -> Result<Option<Arc<dyn BackendAdapter>>, CliError> {
    let Some(cfg) = tier_cfg else {
        return Ok(None);
    };
    let adapter = build_adapter(cfg, clock.clone())?;
    enforce_local_only(config, tier, adapter.as_ref())?;
    Ok(Some(adapter))
}

fn configure_proxy_quota(
    quota: &QuotaTracker,
    config: &Config,
    fast_backend: Option<&dyn BackendAdapter>,
    deep_backend: Option<&dyn BackendAdapter>,
    named_models: &HashMap<String, Arc<dyn BackendAdapter>>,
) {
    for (adapter_opt, cfg_opt) in [(fast_backend, &config.fast), (deep_backend, &config.deep)] {
        if let (Some(adapter), Some(cfg)) = (adapter_opt, cfg_opt) {
            quota.configure_backend(
                adapter.id(),
                QuotaLimits {
                    requests_per_hour: cfg
                        .requests_per_hour
                        .or(config.security.default_requests_per_hour),
                    tokens_per_day: cfg
                        .tokens_per_day
                        .or(config.security.default_tokens_per_day),
                },
            );
        }
    }
    for (name, adapter) in named_models {
        if let Some(cfg) = config.models.get(name) {
            quota.configure_backend(
                adapter.id(),
                QuotaLimits {
                    requests_per_hour: cfg
                        .requests_per_hour
                        .or(config.security.default_requests_per_hour),
                    tokens_per_day: cfg
                        .tokens_per_day
                        .or(config.security.default_tokens_per_day),
                },
            );
        }
    }
}

fn init_tracing(log_file: Option<&Path>) -> Result<(), CliError> {
    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));

    match log_file {
        Some(path) => {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)
                        .map_err(|err| CliError::io(parent.display().to_string(), err))?;
                }
            }
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .map_err(|err| CliError::io(path.display().to_string(), err))?;
            let _ = tracing_subscriber::fmt()
                .with_env_filter(env_filter)
                .with_writer(StdMutex::new(file))
                .with_ansi(false)
                .try_init();
        }
        None => {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(env_filter)
                .with_writer(std::io::stderr)
                .with_ansi(false)
                .try_init();
        }
    }

    Ok(())
}
