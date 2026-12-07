# Tabd (`tabd`)

Editor-agnostic next-edit, inline diff, type-through suggestion cache, and multi-site propagation daemon in Rust, with thin editor clients for Neovim and VS Code.

## Architecture

Tabd is organized as a 6-crate Cargo workspace producing a single static `tabd` binary:

| Crate | Role |
| --- | --- |
| [`tabd-core`](crates/tabd-core) | Domain types, `ropey` document & UTF-8/16/32 position codec, TOML config/presets/routing, capabilities, virtual/system clock, trace sink, GBDT filter inference, and security boundaries (`IgnorePolicy`, `DefaultSecretGuard`, `QuotaTracker`, `ConsentStore`). |
| [`tabd-backends`](crates/tabd-backends) | `BackendAdapter` trait, SSE/NDJSON parsers, native next-edit (`llama.cpp`, `ollama`, `vllm`, `inception`), native FIM (`llamacpp-infill`, `ollama-fim`, `mistral-fim`, `deepseek-fim`), predicted-output chat (`openai`, `fireworks`, `cerebras`), prompt-cached chat (`anthropic`, `openrouter`, `openai`), kept-alive agent SDK bridges (`copilot-sdk`, `claude-agent-sdk`), and `MockBackend`. |
| [`tabd-engine`](crates/tabd-engine) | Coordinator (`TabdEngine`), edit coalescer, BM25 context engine, `IndentBraceScopeResolver`, cache-stable prompt builder, streaming diff processor, type-through cache, multi-site propagation planner, 3-stage filter, and trigger/cascade policies. |
| [`tabd-protocol`](crates/tabd-protocol) | LSP 3.18 stdio transport + custom `tabd/*` methods, Unix socket IPC for `tabd status`, and optional loopback-only OpenAI-compatible HTTP proxy. |
| [`tabd-eval`](crates/tabd-eval) | Local JSONL trace logging (with redaction & retention), deterministic `VirtualClock` replay harness, 200-case span benchmark suite, dataset exporter, and GBDT filter trainer. |
| [`tabd-cli`](crates/tabd-cli) | Single static binary (`tabd`) exposing all daemon and evaluation subcommands. |

Editor clients live in [`editors/nvim`](editors/nvim) and [`editors/vscode`](editors/vscode). See [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) and [`docs/MODEL_ROUTING.md`](docs/MODEL_ROUTING.md) for deeper design details.

## Quick Start

Build and install the `tabd` binary:

```sh
cargo build --release -p tabd-cli
# Binary at target/release/tabd (or install onto PATH):
cargo install --path crates/tabd-cli
```

Generate a starter configuration (defaults to `$XDG_CONFIG_HOME/tabd/config.toml` or `~/.config/tabd/config.toml`):

```sh
tabd config init --preset local-small --trigger balanced
```

Or copy the multi-model Claude Haiku example config:

```sh
mkdir -p ~/.config/tabd
cp examples/tabd.claude-haiku.toml ~/.config/tabd/config.toml
```

Launch the LSP daemon (normally started automatically by your editor):

```sh
tabd lsp
```

## Credentials & `tabd secret` (Keychain, Credential Helpers, Env Vars)

Tabd resolves hosted backend credentials in priority order without shell interpolation and never logs resolved secret values:

1. **`api_key_command`** (highest priority): executes an external credential helper directly (`std::process::Command`, no `sh -c`) and caches the trimmed token in memory for 60s (refreshing on 401):
   ```toml
   api_key_command = ["ant", "auth", "print-credentials", "--access-token"]
   ```
   (Recommended when logged into `ant auth login`. On Anthropic backends, `api_key_command` defaults to `Authorization: Bearer <token>`; override with `auth_scheme = "bearer"` or `auth_scheme = "x-api-key"`.)
2. **`api_key_keychain`**: reads an account entry from the OS keychain under service `"tabd"` (macOS Keychain via `/usr/bin/security`, Linux via `secret-tool`):
   ```sh
   tabd secret set anthropic    # prompts on TTY with echo disabled, or reads stdin
   tabd secret check anthropic  # verifies presence without printing the secret
   tabd secret delete anthropic # removes the entry from OS keychain
   ```
   ```toml
   api_key_keychain = "anthropic"
   ```
3. **`api_key_env`** (or provider default such as `ANTHROPIC_API_KEY` / `OPENAI_API_KEY`):
   ```sh
   export ANTHROPIC_API_KEY="sk-ant-..."
   ```

If you use Anthropic API credits (including Anthropic Max/Ultra/Team monthly API credits from your linked Anthropic Console org):

1. Configure `api_key_command`, `api_key_keychain`, or export `ANTHROPIC_API_KEY` in the environment where your editor launches `tabd`.
2. Use `[models.*]` with `adapter = "anthropic"`, `format = "marker-chat"`, and `local_only = false` (or start from [`examples/tabd.claude-haiku.toml`](examples/tabd.claude-haiku.toml)).
3. On first hosted request in a workspace, `tabd` emits `tabd/consentRequired` so you explicitly approve sending workspace context to `api.anthropic.com`.

## Multi-Model `[models.*]` & `[routing]` Configuration

Define named model profiles under `[models.<name>]` and route engine roles (`fast`, `speculative`, `deep`, `plan`, `on_demand`, `fim`) under `[routing]`, with optional per-language or per-path `[[overrides]]`:

```toml
local_only = false

[models.haiku_low]
adapter = "anthropic"
model = "claude-haiku-5-5"
format = "marker-chat"
reasoning_effort = "low"
context_tokens = 100000
api_key_env = "ANTHROPIC_API_KEY"

[models.haiku_high]
adapter = "anthropic"
model = "claude-haiku-5-5"
format = "marker-chat"
reasoning_effort = "high"
context_tokens = 100000
api_key_env = "ANTHROPIC_API_KEY"

[models.local_fast]
adapter = "ollama"
model = "qwen2.5-coder:1.5b"
format = "fim"
base_url = "http://127.0.0.1:11434"

[routing]
fast = "haiku_low"
speculative = "haiku_low"
deep = "haiku_high"
plan = "haiku_high"
on_demand = "haiku_high"
fim = "local_fast"

[[overrides]]
language = "markdown"
fast_model = "local_fast"
plan_enabled = false
```

- Existing `[fast]` and `[deep]` TOML configs remain 100% supported.
- Anthropic adapters serialize `reasoning_effort` as `"output_config": { "effort": "low"|"medium"|"high" }`; OpenAI, OpenRouter, and Agent SDK adapters serialize `"reasoning_effort": "low"|"medium"|"high"`.
- Role fallbacks: `speculative` and `fim` fall back to `fast`; `plan` and `on_demand` fall back to `deep`, then `fast`.

## Editor Setup

### Neovim (`>= 0.12`)

Using `lazy.nvim` (see [`editors/nvim/README.md`](editors/nvim/README.md) for full options and keymaps):

```lua
{
  dir = "/path/to/cmpd/editors/nvim",
  name = "tabd.nvim",
  event = { "BufReadPost", "BufNewFile" },
  opts = {
    cmd = { "tabd", "lsp" },
    use_builtin_inline_completion = false,
  },
  config = function(_, opts)
    require("tabd").setup(opts)
  end,
}
```

### VS Code

Build the extension in `editors/vscode` (see [`editors/vscode/README.md`](editors/vscode/README.md)):

```sh
cd editors/vscode
npm install
npm run compile
```

Ensure `tabd` is on `$PATH` (or configure `tabd.binaryPath`) and launch the Extension Development Host (`F5`).

## CLI Subcommands

- `tabd lsp [--config <path>] [--workspace <dir>] [--http-proxy] [--log-file <path>]` — Run the LSP 3.18 + Tabd stdio daemon (plus Unix IPC and optional loopback HTTP proxy).
- `tabd status [--workspace <dir>] [--json]` — Query the running daemon's Unix domain socket status snapshot.
- `tabd config init [--preset local-small|hosted-fast|quality] [--trigger eager|balanced|frugal] [--out <path>] [--force]` — Generate a starter `config.toml`.
- `tabd secret <set|check|delete> <name>` — Store (from stdin/TTY without echo), check, or delete a secret under OS keychain service `"tabd"`.
- `tabd trace list | stats | purge | export` — Inspect, purge, or export local JSONL traces (`zeta` / `sweep` formats).
- `tabd usage [--traces <path>] [--since <24h|7d|30d|all>] [--by <all|model|role|language|day>] [--json]` — Report granular token consumption, prompt-cache hit ratio & savings, billing units, dollar spend, and cost per 1k retained chars across models, roles, languages, and days.
- `tabd replay [--trace <path>] [--mock-profile fast|slow] [--out <path>] [--json]` — Replay traces under `VirtualClock` and emit all 8 evaluation metrics.
- `tabd bench [--suite span-200|custom] [--backend fast|deep|mock|<profile-name>] [--config <path>] [--limit <n>] [--out <path>] [--json]` — Run the 200-case span or custom benchmark suite against `mock`, `fast`, `deep`, or any `[models.<name>]` profile.
- `tabd filter train [--traces <dir>] [--out <path>]` — Train the local GBDT Stage-3 suggestion filter from recorded traces.
