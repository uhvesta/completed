--- Tabd Neovim 0.12+ thin LSP client setup, lifecycle, and commands.
local actions = require("tabd.actions")
local plan = require("tabd.plan")
local protocol = require("tabd.protocol")
local render = require("tabd.render")
local status = require("tabd.status")
local sync = require("tabd.sync")

local M = {}

---@class TabdConfig
---@field cmd string[]
---@field filetypes? string[]
---@field root_markers string[]
---@field position_encoding "utf-16"|"utf-8"|"utf-32"
---@field use_builtin_inline_completion boolean
---@field enabled boolean
---@field methods TabdMethods|table<string, string>
---@field keymaps table<string, string|false|nil>

local DEFAULT_CONFIG = {
  cmd = { "tabd", "lsp" }, 
  filetypes = nil, -- nil attaches to any normal file buffer
  root_markers = { ".git", ".tabd.toml", "Cargo.toml", "package.json", "pyproject.toml", "go.mod" },
  position_encoding = "utf-16",
  use_builtin_inline_completion = false,
  enabled = true,
  methods = vim.tbl_extend("force", {}, protocol.DEFAULT_METHODS),
  keymaps = {
    accept = "<Tab>",
    accept_word = "<C-Right>",
    reject = "<Esc>",
    demand = "<M-\\>",
    accept_plan = "<M-a>",
  },
}

---@type TabdConfig
local config = vim.deepcopy(DEFAULT_CONFIG)
config.methods = protocol.resolve_methods(config.methods)

local augroup_id = nil
local is_setup = false

---@return TabdConfig
function M.get_config()
  return config
end

---@return boolean
function M.is_enabled()
  return config.enabled == true
end

---@return boolean enabled
function M.toggle()
  config.enabled = not config.enabled
  if not config.enabled then
    render.clear_all("disabled")
  end
  for _, bufnr in ipairs(vim.api.nvim_list_bufs()) do
    if vim.api.nvim_buf_is_loaded(bufnr) and M.get_client(bufnr) then
      render.configure_builtin_inline_completion(bufnr, config.enabled and config.use_builtin_inline_completion)
    end
  end
  vim.notify("Tabd: " .. (config.enabled and "enabled" or "paused"), vim.log.levels.INFO)
  return config.enabled
end

---@param bufnr? integer
---@return vim.lsp.Client|nil
function M.get_client(bufnr)
  bufnr = bufnr or vim.api.nvim_get_current_buf()
  local clients = vim.lsp.get_clients({ name = "tabd", bufnr = bufnr })
  if clients and clients[1] then
    return clients[1]
  end
  return nil
end

---@param bufnr integer
---@return boolean
local function should_attach_buffer(bufnr)
  if not vim.api.nvim_buf_is_valid(bufnr) or not vim.api.nvim_buf_is_loaded(bufnr) then
    return false
  end
  if vim.bo[bufnr].buftype ~= "" then
    return false
  end
  local name = vim.api.nvim_buf_get_name(bufnr)
  if name == "" then
    return false
  end
  if type(config.filetypes) == "table" and #config.filetypes > 0 then
    local ft = vim.bo[bufnr].filetype
    for _, allowed in ipairs(config.filetypes) do
      if ft == allowed then
        return true
      end
    end
    return false
  end
  return true
end

---@param bufnr integer
---@return string
local function resolve_root_dir(bufnr)
  local ok, root = pcall(vim.fs.root, bufnr, config.root_markers)
  if ok and type(root) == "string" and root ~= "" then
    return root
  end
  return vim.fn.getcwd()
end

---@return table
local function build_capabilities()
  local caps = vim.lsp.protocol.make_client_capabilities()
  caps.general = caps.general or {}
  caps.general.positionEncodings = { config.position_encoding or "utf-16" }
  caps.textDocument = caps.textDocument or {}
  caps.textDocument.inlineCompletion = { dynamicRegistration = false }
  return caps
end

---@param bufnr integer
---@return integer|nil client_id
function M.attach_buffer(bufnr)
  if not should_attach_buffer(bufnr) then
    return nil
  end
  if vim.fn.executable(config.cmd[1]) ~= 1 then
    return nil
  end

  local root_dir = resolve_root_dir(bufnr)
  local client_id = vim.lsp.start({
    name = "tabd",
    cmd = config.cmd,
    root_dir = root_dir,
    capabilities = build_capabilities(),
    handlers = protocol.build_handlers(config.methods),
    on_attach = function(client, buf)
      sync.attach(buf, client)
      actions.setup_keymaps(buf, config.keymaps)
      render.configure_builtin_inline_completion(buf, config.enabled and config.use_builtin_inline_completion)
    end,
  }, {
    bufnr = bufnr,
  })

  return client_id
end

---@param opts? table
function M.setup(opts)
  opts = opts or {}
  local merged = vim.tbl_deep_extend("force", vim.deepcopy(DEFAULT_CONFIG), opts)
  merged.methods = protocol.resolve_methods(opts.methods or merged.methods)
  -- Allow explicit false/nil disabling of individual keymaps.
  if type(opts.keymaps) == "table" then
    for k, v in pairs(opts.keymaps) do
      merged.keymaps[k] = v
    end
  end
  config = merged

  render.ensure_highlights()

  augroup_id = vim.api.nvim_create_augroup("TabdClient", { clear = true })
  sync.register_autocmds(augroup_id)

  vim.api.nvim_create_autocmd({ "BufReadPost", "BufNewFile", "FileType" }, {
    group = augroup_id,
    callback = function(ev)
      M.attach_buffer(ev.buf)
    end,
  })

  vim.api.nvim_create_autocmd("LspDetach", {
    group = augroup_id,
    callback = function(ev)
      local client = ev.data and ev.data.client_id and vim.lsp.get_client_by_id(ev.data.client_id)
      if client and client.name == "tabd" then
        sync.detach(ev.buf)
      end
    end,
  })

  vim.api.nvim_create_autocmd({ "BufWipeout", "BufDelete" }, {
    group = augroup_id,
    callback = function(ev)
      sync.detach(ev.buf)
    end,
  })

  is_setup = true

  -- Attach to currently open file buffers immediately.
  for _, bufnr in ipairs(vim.api.nvim_list_bufs()) do
    if should_attach_buffer(bufnr) then
      M.attach_buffer(bufnr)
    end
  end
end

function M.cmd_status()
  status.show_status(M.get_client())
end

---@param arg_str? string
function M.cmd_plan(arg_str)
  plan.handle_command(arg_str, M.get_client())
end

---@param arg_str? string
function M.cmd_consent(arg_str)
  local client = M.get_client()
  if not client then
    vim.notify("Tabd: LSP client not attached to current buffer", vim.log.levels.WARN)
    return
  end

  local parts = vim.split(vim.trim(arg_str or ""), "%s+", { trimempty = true })
  local decision = parts[1] and parts[1]:lower() or nil
  local backend_id = parts[2] or (status.get_parts().backend or "default")

  local function send(approved)
    protocol.request_consent(client, {
      backend_id = backend_id,
      approved = approved,
    }, function(err, res)
      vim.schedule(function()
        if err then
          vim.notify("Tabd consent error: " .. tostring(err.message or err), vim.log.levels.ERROR)
          return
        end
        if type(res) == "table" and res.consent_state then
          status.on_status_update({ consent_state = res.consent_state })
        end
        vim.notify(
          string.format("Tabd: consent %s for backend '%s'", approved and "approved" or "denied", backend_id),
          approved and vim.log.levels.INFO or vim.log.levels.WARN
        )
      end)
    end)
  end

  if decision == "approve" or decision == "yes" then
    send(true)
  elseif decision == "deny" or decision == "no" then
    send(false)
  else
    vim.ui.select({ "Approve", "Deny" }, {
      prompt = string.format("Tabd hosted backend consent (%s):", backend_id),
    }, function(choice)
      if choice == "Approve" then
        send(true)
      elseif choice == "Deny" then
        send(false)
      end
    end)
  end
end

---@param opts { bang?: boolean, args?: string }
function M.cmd_purge_trace(opts)
  opts = opts or {}
  local bin = (config.cmd and config.cmd[1]) or "tabd"
  local cmd = { bin, "trace", "purge" }
  local arg = vim.trim(opts.args or "")

  if opts.bang or arg == "all" or arg == "--all" then
    table.insert(cmd, "--all")
    table.insert(cmd, "--yes")
  elseif arg:match("^%d+$") then
    table.insert(cmd, "--older-than")
    table.insert(cmd, arg)
    table.insert(cmd, "--yes")
  else
    table.insert(cmd, "--older-than")
    table.insert(cmd, "30")
    table.insert(cmd, "--yes")
  end

  if vim.fn.executable(bin) ~= 1 then
    vim.notify("Tabd: binary '" .. bin .. "' not found on PATH", vim.log.levels.ERROR)
    return
  end

  vim.system(cmd, { text = true }, function(res)
    vim.schedule(function()
      if res.code == 0 then
        local out = vim.trim(res.stdout or "")
        vim.notify(out ~= "" and out or "Tabd: trace purge complete", vim.log.levels.INFO)
      else
        local err = vim.trim(res.stderr or res.stdout or "")
        vim.notify("Tabd trace purge failed: " .. err, vim.log.levels.ERROR)
      end
    end)
  end)
end

---@return boolean
function M.is_setup()
  return is_setup
end

return M
