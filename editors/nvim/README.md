# tabd.nvim

Thin Neovim 0.12+ Lua client for **Tabd** (`tabd lsp`). All prompt construction, context management, caching, filtering, and propagation planning live in the `tabd` daemon; the plugin strictly handles document/context synchronization, asynchronous extmark rendering, plan quickfix/diff previews, and keymaps.

## Requirements

- Neovim `>= 0.12` (falls back cleanly to `vim.lsp.inline_completion` when enabled; custom extmarks also work on 0.11+)
- `tabd` binary installed and available on `$PATH` (or configured via `cmd`)

## Installation

### [lazy.nvim](https://github.com/folke/lazy.nvim)

```lua
{
  dir = "/path/to/cmpd/editors/nvim", -- or your git repo with `rtp` / `subpath`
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

### [packer.nvim](https://github.com/wbthomason/packer.nvim)

```lua
use {
  "/path/to/cmpd/editors/nvim",
  config = function()
    require("tabd").setup({
      cmd = { "tabd", "lsp" },
    })
  end,
}
```

## Setup Options

```lua
require("tabd").setup({
  -- Command used to launch the Tabd LSP server over stdio.
  cmd = { "tabd", "lsp" },

  -- Optional filetype allowlist (nil attaches to all normal file buffers).
  filetypes = nil,

  -- Root markers for workspace resolution.
  root_markers = { ".git", ".tabd.toml", "Cargo.toml", "package.json", "pyproject.toml", "go.mod" },

  -- Negotiated LSP position encoding ("utf-16" | "utf-8" | "utf-32").
  position_encoding = "utf-16",

  -- When true, delegates GhostText rendering to Neovim 0.12's built-in
  -- `vim.lsp.inline_completion` instead of custom GhostText extmarks.
  use_builtin_inline_completion = false,

  -- Enable or pause Tabd suggestions on startup.
  enabled = true,

  -- Configurable LSP custom methods & server notification names.
  methods = {
    suggest = "tabd/suggest",
    context = "tabd/context",
    plan = "tabd/plan",
    outcome = "tabd/outcome",
    status = "tabd/status",
    consent = "tabd/consent",
    notification_suggestion = "tabd/suggestion",
    notification_clear_suggestion = "tabd/clearSuggestion",
    notification_plan = "tabd/plan",
    notification_consent_required = "tabd/consentRequired",
    notification_status_update = "tabd/statusUpdate",
  },

  -- Buffer-local keymaps set on attach (set any key to false to disable).
  keymaps = {
    accept = "<Tab>",
    accept_word = "<C-Right>",
    reject = "<Esc>",
    demand = "<M-\\>",
    accept_plan = "<M-a>",
  },
})
```

## Keymaps

| Key | Mode | Action |
| --- | --- | --- |
| `<Tab>` | Insert / Normal | Accepts visible suggestion. Yields to completion menu when `vim.fn.pumvisible() == 1`, `nvim-cmp`, or `blink.cmp` is open. For `Jump` / cross-file steps: 1st press jumps to the site (showing target path + diff), 2nd press applies. |
| `<C-Right>` | Insert | Accepts the next word segment and reports `PartiallyAccepted`. |
| `<Esc>` | Insert | Rejects the visible suggestion and reports `Rejected` (passes through as normal `<Esc>` when no suggestion is visible). |
| `<M-\>` | Insert / Normal / Visual | Demand trigger: 1st press triggers `manual` (enclosing function or selection); 2nd press within `600ms` triggers `demandWiden` (file-wide plan). |
| `<M-a>` | Insert / Normal | Opens a floating diff preview of every remaining plan step (including `SafetyFlag` warnings) before confirming bulk accept. |

## Commands

| Command | Description |
| --- | --- |
| `:TabdStatus` | Query and display active tier, backend, latency p50/p90, cache hit rate, quota usage, consent state, and plan progress. |
| `:TabdPlan [show\|qflist\|next\|prev\|accept\|reject\|clear]` | Populate/open quickfix list for multi-file plan steps, jump between steps, preview/bulk-accept remaining steps, or cancel the plan. |
| `:TabdConsent [approve\|deny] [backend_id]` | Approve or deny hosted backend egress consent for the current workspace. |
| `:TabdToggle` | Pause or resume Tabd suggestions and rendering. |
| `:TabdPurgeTrace[!] [days\|all]` | Purge local trace logs via `tabd trace purge` (defaults to `--older-than 30 --yes`; `!` or `all` purges all traces). |

## Statusline Integration

```lua
-- Example with lualine.nvim or custom statusline:
local tabd_status = require("tabd.status").component()
-- Or access structured fields:
local parts = require("tabd.status").get_parts()
-- parts = { attached, enabled, tier, backend, cache_rate, quota, plan_progress, latency_p50_ms, latency_p90_ms, consent_state }
```

## Highlight Groups

All highlight groups are defined with `default = true` and can be overridden by your colorscheme:

- `TabdGhostText` (links to `Comment`)
- `TabdDiffAdd` (links to `DiffAdd`)
- `TabdDiffDelete` (links to `DiffDelete`)
- `TabdJumpHint` (links to `DiagnosticInfo`)
- `TabdSafetyWarning` (links to `DiagnosticWarn`)
- `TabdPreviewBorder` (links to `FloatBorder`)
