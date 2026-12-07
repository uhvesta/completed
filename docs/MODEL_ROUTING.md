# Model Roles & Routing Guide

Tabd lets you define any number of named model profiles under `[models.<name>]` in `tabd.toml` and assign them to specific editing roles under `[routing]` (plus per-language or per-path `[[overrides]]`).

You only **need** to configure `fast` (everything else falls back automatically: `speculative` and `fim` fall back to `fast`; `plan` and `on_demand` fall back to `deep`, then `fast`). Splitting roles lets you optimize latency, cost, and reasoning depth independently.

## Role-by-Role Reference

| Role | When It Fires | What Matters Most | Recommended Model Profile |
| --- | --- | --- | --- |
| **`fast`** | Automatic cursor-local suggestions when you pause typing, hit Enter, accept a suggestion, or jump cursor. | **Lowest latency** (sub-300 ms TTFT), cheap per call, strong syntax/edit accuracy, prompt caching. Output capped at ~160 tokens. | **Hosted:** `claude-haiku-5-5` with `reasoning_effort = "low"`, `context_tokens = 100000`, `format = "marker-chat"` (or `gpt-4.1-mini` with `window-rewrite`).<br>**Local:** `zeta-2.1` or `sweep-next-edit` via llama.cpp/Ollama. |
| **`speculative`** | Runs silently in the background *right after* a suggestion is shown, pre-computing the next edit assuming you'll hit `Tab`. | **Ultra-fast & cheap** (speculative calls are discarded if you reject). Must finish within human reaction time (~300 ms). | Same as `fast` (e.g. `claude-haiku-5-5` `low` with prompt caching), or an even cheaper/faster local model (`qwen2.5-coder:1.5b` / `gemma3:4b`) to save API credits. |
| **`fim`** | Pure insert-at-cursor ghost text (single-point completion, no surrounding rewrite). Used when a backend/language prefers Fill-in-the-Middle. | **Tiny, instant, zero-cost** token generation. No reasoning needed. | Local FIM model via Ollama or llama.cpp `/infill` (`qwen2.5-coder:1.5b`, `starcoder2:3b`), Mistral Codestral, or DeepSeek FIM. Leave unset to use `fast`. |
| **`deep`** | Default background "smart" tier used as the fallback for both `plan` and `on_demand` if you don't configure them separately. | **Higher reasoning & larger context** (1–3 s latency budget is fine; never interrupts or replaces an already-visible fast suggestion). | `claude-haiku-5-5` with `reasoning_effort = "medium"` or `"high"` (`context_tokens = 100000`), Claude Sonnet, or a Copilot/Claude Agent SDK model. |
| **`plan`** | Fires automatically after a closed edit (e.g. renaming a symbol or changing a function signature) or on double-pressing the demand key (`Alt+\` twice). Evaluates up to 8 candidate sites across files in one batched prompt. | **High precision on `NO_EDIT` negatives** (so it doesn't spam false edits across files) + large context window. | `claude-haiku-5-5` with `reasoning_effort = "high"`, `context_tokens = 100000`, `format = "marker-chat"` (or Sonnet / stronger reasoning model). |
| **`on_demand`** | Fires when you explicitly press the demand key (`Alt+\` in VS Code / `<M-\>` in Neovim). Bypasses debounce & filter, widens scope to the whole enclosing function or selection, and allows 512+ output tokens. | **Best code quality & multi-line generation** — you explicitly asked for help and are willing to wait 1–3 s. | `claude-haiku-5-5` with `reasoning_effort = "high"` (`context_tokens = 100000`), or a frontier model (Claude Sonnet / Opus / GPT-4.1). |

## Recommended Setups

### 1. Claude Plan Credits (Haiku 5.5 Low + High, 100k Context)
Great default if you have Anthropic Max/Ultra/Team monthly API credits (`ANTHROPIC_API_KEY` from your linked Anthropic Console org):
- **`fast` & `speculative`:** `claude-haiku-5-5` (`reasoning_effort = "low"`, `context_tokens = 100000`) — fast, prompt-cached, low cost.
- **`deep`, `plan`, `on_demand`:** `claude-haiku-5-5` (`reasoning_effort = "high"`, `context_tokens = 100000`) — higher accuracy for multi-file propagation plans and full-function on-demand edits.

See [`examples/tabd.claude-haiku.toml`](../examples/tabd.claude-haiku.toml) for a ready-to-copy config.

### 2. Hybrid: Free Local Fast + Hosted Smart Deep
Best balance of zero-cost typing speed and high-accuracy multi-file edits:
- **`fast`, `speculative`, `fim`:** Local Ollama (`qwen2.5-coder:1.5b` or `gemma3:4b`) or llama.cpp (`zeta-2.1`).
- **`deep`, `plan`, `on_demand`:** `claude-haiku-5-5` (`high`, 100k context) or Copilot SDK (`frugal` trigger preset).

### 3. Per-Language Overrides
Use `[[overrides]]` in `tabd.toml` to swap models by language or path—for example, using a free local model for Markdown/JSON/YAML while reserving Claude Haiku 5.5 for Rust/TypeScript/Python:

```toml
[[overrides]]
language = "markdown"
fast_model = "local_fast"
plan_model = "local_fast"
```
