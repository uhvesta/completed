//! `tabd status`: query running daemon status snapshot over Unix socket IPC.

use std::path::PathBuf;

use clap::Args;
use tabd_core::ConsentStore;
use tabd_engine::{BackendStatus, StatusSnapshot};
use tabd_protocol::{ipc_socket_path, query_daemon_status};

use crate::common::{load_lsp_config, resolve_workspace_root, CliError};

#[derive(Debug, Args)]
pub struct StatusArgs {
    /// Workspace root directory used to locate the daemon IPC socket (defaults to CWD).
    #[arg(long)]
    pub workspace: Option<PathBuf>,

    /// Emit raw JSON `StatusSnapshot`.
    #[arg(long)]
    pub json: bool,
}

pub async fn run(args: StatusArgs) -> Result<i32, CliError> {
    let workspace_root = resolve_workspace_root(args.workspace.as_deref());
    let snap = query_daemon_status(workspace_root.as_deref())
        .await
        .map_err(|err| {
            let sock = ipc_socket_path(workspace_root.as_deref());
            CliError::Usage(format!(
                "failed to query daemon status at {}: {err} (is `tabd lsp` running for this workspace?)",
                sock.display()
            ))
        })?;

    if args.json {
        println!("{}", serde_json::to_string_pretty(&snap)?);
        return Ok(0);
    }

    let consent_summary = resolve_consent_summary(&snap, workspace_root.as_deref());
    print_human_status(&snap, &consent_summary);
    Ok(0)
}

fn resolve_consent_summary(
    snap: &StatusSnapshot,
    workspace_root: Option<&std::path::Path>,
) -> String {
    if snap.local_only {
        return "local-only (external egress disabled)".to_owned();
    }

    let hosted_tiers: Vec<&BackendStatus> = [snap.fast_backend.as_ref(), snap.deep_backend.as_ref()]
        .into_iter()
        .flatten()
        .filter(|b| !b.is_local)
        .collect();

    if hosted_tiers.is_empty() {
        return "local backends only (no external egress)".to_owned();
    }

    let consent_store = load_lsp_config(workspace_root, None)
        .ok()
        .and_then(|(cfg, _)| cfg.security.consent_store_path)
        .and_then(|path| ConsentStore::load_or_default(path).ok());

    match consent_store {
        Some(store) => {
            let parts: Vec<String> = hosted_tiers
                .iter()
                .map(|b| {
                    let approved = store.is_approved(&snap.workspace_hash, &b.id, &b.endpoint);
                    format!(
                        "{}: {}",
                        b.id,
                        if approved { "approved" } else { "pending" }
                    )
                })
                .collect();
            parts.join(", ")
        }
        None => {
            let ids: Vec<&str> = hosted_tiers.iter().map(|b| b.id.as_str()).collect();
            format!("in-memory session consent ({})", ids.join(", "))
        }
    }
}

fn print_human_status(snap: &StatusSnapshot, consent_summary: &str) {
    let hit_rate = if snap.total_requests == 0 {
        0.0
    } else {
        (snap.cache_hits as f64 / snap.total_requests as f64) * 100.0
    };

    println!("tabd status");
    println!("  session_id:            {}", snap.session_id);
    println!("  workspace_hash:        {}", snap.workspace_hash);
    println!("  local_only:            {}", snap.local_only);
    println!("  trigger_preset:        {:?}", snap.trigger_preset);
    println!(
        "  active_uri:            {}",
        snap.active_uri
            .as_ref()
            .map(|u| u.as_str())
            .unwrap_or("<none>")
    );
    println!("  has_active_suggestion: {}", snap.has_active_suggestion);
    println!(
        "  active_plan_id:        {}",
        snap.active_plan_id
            .map(|id| id.0.to_string())
            .unwrap_or_else(|| "<none>".to_owned())
    );
    println!(
        "  cache_hit_rate:        {:.1}% ({} / {} requests)",
        hit_rate, snap.cache_hits, snap.total_requests
    );
    println!(
        "  session_tokens:        {} input ({} cached) / {} output",
        snap.total_input_tokens, snap.total_cached_input_tokens, snap.total_output_tokens
    );
    println!(
        "  session_spend:         ${:.4} (cache savings: ${:.4})",
        snap.session_cost_usd, snap.session_cache_savings_usd
    );
    println!("  consent:               {}", consent_summary);

    print_backend_status("fast", snap.fast_backend.as_ref());
    print_backend_status("deep", snap.deep_backend.as_ref());
}

fn print_backend_status(tier: &str, status: Option<&BackendStatus>) {
    match status {
        None => println!("  {tier}_backend:          <disabled>"),
        Some(b) => {
            let req_limit = b
                .quota
                .requests_per_hour_limit
                .map(|v| v.to_string())
                .unwrap_or_else(|| "unlimited".to_owned());
            let tok_limit = b
                .quota
                .tokens_per_day_limit
                .map(|v| v.to_string())
                .unwrap_or_else(|| "unlimited".to_owned());
            println!(
                "  {tier}_backend:          {} ({}) [{}]{}",
                b.id,
                b.endpoint,
                if b.is_local { "local" } else { "hosted" },
                if b.cache_only { " CACHE-ONLY" } else { "" }
            );
            println!(
                "    quota:               {}/{} req/hr, {}/{} tok/day, {:.2} billing units, ${:.4} today (${:.4} session, saved ${:.4})",
                b.quota.requests_last_hour,
                req_limit,
                b.quota.tokens_today,
                tok_limit,
                b.quota.billing_units_today,
                b.quota.daily_cost_usd,
                b.quota.session_cost_usd,
                b.quota.session_cache_savings_usd,
            );
        }
    }
}
