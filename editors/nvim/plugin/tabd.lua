--- User commands and double-load guard for Tabd Neovim plugin.
if vim.g.loaded_tabd then
  return
end
vim.g.loaded_tabd = 1

vim.api.nvim_create_user_command("TabdStatus", function()
  require("tabd").cmd_status()
end, {
  desc = "Show Tabd daemon tier, latency, cache, quota, and plan status",
})

vim.api.nvim_create_user_command("TabdPlan", function(opts)
  require("tabd").cmd_plan(opts.args)
end, {
  nargs = "?",
  complete = function()
    return { "show", "qflist", "next", "prev", "accept", "reject", "clear" }
  end,
  desc = "Inspect, navigate, or bulk-accept the active Tabd propagation plan",
})

vim.api.nvim_create_user_command("TabdConsent", function(opts)
  require("tabd").cmd_consent(opts.args)
end, {
  nargs = "*",
  complete = function()
    return { "approve", "deny" }
  end,
  desc = "Approve or deny hosted backend egress consent for the workspace",
})

vim.api.nvim_create_user_command("TabdToggle", function()
  require("tabd").toggle()
end, {
  desc = "Toggle Tabd suggestions on or off",
})

vim.api.nvim_create_user_command("TabdPurgeTrace", function(opts)
  require("tabd").cmd_purge_trace({ bang = opts.bang, args = opts.args })
end, {
  bang = true,
  nargs = "?",
  complete = function()
    return { "all", "7", "30" }
  end,
  desc = "Purge local Tabd trace logs (--older-than <days> or ! for --all)",
})
