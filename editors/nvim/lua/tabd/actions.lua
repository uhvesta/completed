--- User interaction actions (Tab, word-accept, Esc reject, demand key, plan accept) for Tabd.
local plan = require("tabd.plan")
local protocol = require("tabd.protocol")
local render = require("tabd.render")
local sync = require("tabd.sync")

local M = {}

---@type integer|nil
local last_demand_ms = nil

local DEMAND_WIDEN_WINDOW_MS = 600

---@return vim.lsp.Client|nil
local function get_client(bufnr)
  local ok, tabd = pcall(require, "tabd")
  if ok and tabd.get_client then
    return tabd.get_client(bufnr)
  end
  return nil
end

---@return boolean
local function use_builtin_inline()
  local ok, tabd = pcall(require, "tabd")
  if ok and tabd.get_config then
    local cfg = tabd.get_config()
    return cfg and cfg.use_builtin_inline_completion == true
  end
  return false
end

---@param bufnr? integer
---@return boolean
function M.has_active_suggestion(bufnr)
  local _, sug = render.get_active(bufnr)
  if sug then
    return true
  end
  local any_buf, any_sug = render.get_any_active()
  if any_buf and any_sug and (any_sug.presentation == "Jump" or any_sug.kind == "Jump") then
    return true
  end
  return false
end

---@param bufnr integer
---@param suggestion table
---@return boolean
local function needs_jump(bufnr, suggestion)
  if suggestion._jumped then
    return false
  end
  local cur_uri = protocol.buf_uri(bufnr)
  local sug_uri = protocol.unwrap_uri(suggestion.uri)
  if sug_uri and sug_uri ~= cur_uri then
    return true
  end
  if suggestion.presentation == "Jump" or suggestion.kind == "Jump" then
    return true
  end
  return false
end

---@param bufnr integer
---@param suggestion table
---@param client? vim.lsp.Client
local function perform_jump(bufnr, suggestion, client)
  local sug_uri = protocol.unwrap_uri(suggestion.uri)
  local target_buf = bufnr
  local cross_file = false

  if sug_uri and sug_uri ~= protocol.buf_uri(bufnr) then
    cross_file = true
    target_buf = vim.uri_to_bufnr(sug_uri)
    if not vim.api.nvim_buf_is_loaded(target_buf) then
      vim.fn.bufload(target_buf)
    end
    if vim.api.nvim_get_current_buf() ~= target_buf then
      vim.api.nvim_set_current_buf(target_buf)
    end
  end

  local encoding = protocol.get_encoding(client)
  local target_row, target_col = 0, 0
  if suggestion.cursor_target then
    target_row, target_col = protocol.from_line_col(target_buf, suggestion.cursor_target, encoding)
  elseif suggestion.patches and suggestion.patches[1] and suggestion.patches[1].range then
    target_row, target_col = protocol.normalize_range(target_buf, suggestion.patches[1].range, encoding)
  end

  local line_count = math.max(1, vim.api.nvim_buf_line_count(target_buf))
  local line1 = math.max(1, math.min(target_row + 1, line_count))
  pcall(vim.api.nvim_win_set_cursor, 0, { line1, math.max(0, target_col) })

  -- Clear Jump state on original buffer if cross-file, and mark jumped on target.
  if cross_file then
    render.clear(bufnr, "jumped")
  end
  suggestion._jumped = true
  if suggestion.presentation == "Jump" then
    suggestion.presentation = "InlineDiff"
  end
  render.on_suggestion(target_buf, suggestion, client)

  if cross_file or (suggestion.safety_flags and #suggestion.safety_flags > 0) then
    local step = plan.current_step()
    if step and step.suggestion and protocol.unwrap_id(step.suggestion.id) == protocol.unwrap_id(suggestion.id) then
      plan.preview_step(step)
    else
      local lines = plan.build_step_diff_lines({
        step_index = 0,
        uri = sug_uri or protocol.buf_uri(target_buf),
        suggestion = suggestion,
        status = "Pending",
      })
      render.show_preview_float({
        title = "Tabd Jump Target Preview",
        lines = lines,
        filetype = "diff",
        enter = false,
      })
    end
  end
end

function M.accept()
  if sync.is_completion_menu_open() then
    return
  end

  local cur_buf = vim.api.nvim_get_current_buf()
  local sug_buf, suggestion, client = cur_buf, nil, nil
  suggestion, client = render.get_active(cur_buf)
  if not suggestion then
    sug_buf, suggestion, client = render.get_any_active()
  end

  if not suggestion then
    if use_builtin_inline() and vim.lsp.inline_completion and type(vim.lsp.inline_completion.get) == "function" then
      pcall(vim.lsp.inline_completion.get)
    end
    return
  end

  client = client or get_client(sug_buf or cur_buf)

  -- 2-step jump: 1st Tab jumps to site, 2nd Tab applies.
  if needs_jump(cur_buf, suggestion) then
    perform_jump(sug_buf or cur_buf, suggestion, client)
    return
  end

  local target_buf = sug_buf or cur_buf
  local applied = render.apply_suggestion(target_buf, suggestion, client)
  if applied then
    if suggestion.id ~= nil and client then
      protocol.report_outcome(client, "Accepted", suggestion.id)
    end
    if type(suggestion.plan_ref) == "table" then
      local plan_id = protocol.unwrap_id(suggestion.plan_ref[1] or suggestion.plan_ref.plan_id)
      local step_idx = suggestion.plan_ref[2] or suggestion.plan_ref.step_index or 0
      plan.mark_step_status(step_idx, "Accepted")
      if plan_id ~= nil and client then
        protocol.notify_plan_action(client, plan_id, "acceptStep")
      end
    end
  end
end

function M.accept_word()
  local bufnr = vim.api.nvim_get_current_buf()
  local suggestion, client = render.get_active(bufnr)
  if not suggestion then
    return
  end
  client = client or get_client(bufnr)

  if needs_jump(bufnr, suggestion) then
    perform_jump(bufnr, suggestion, client)
    return
  end

  local accepted_chars, completed = render.apply_word(bufnr, suggestion, client)
  if accepted_chars > 0 and suggestion.id ~= nil and client then
    if completed then
      protocol.report_outcome(client, "Accepted", suggestion.id)
      if type(suggestion.plan_ref) == "table" then
        local plan_id = protocol.unwrap_id(suggestion.plan_ref[1] or suggestion.plan_ref.plan_id)
        local step_idx = suggestion.plan_ref[2] or suggestion.plan_ref.step_index or 0
        plan.mark_step_status(step_idx, "Accepted")
        if plan_id ~= nil then
          protocol.notify_plan_action(client, plan_id, "acceptStep")
        end
      end
    else
      protocol.report_outcome(client, "PartiallyAccepted", suggestion.id, {
        accepted_chars = accepted_chars,
      })
    end
  end
end

function M.reject()
  local cur_buf = vim.api.nvim_get_current_buf()
  local sug_buf, suggestion, client = cur_buf, nil, nil
  suggestion, client = render.get_active(cur_buf)
  if not suggestion then
    sug_buf, suggestion, client = render.get_any_active()
  end
  if not suggestion then
    return
  end

  client = client or get_client(sug_buf or cur_buf)
  render.clear(sug_buf or cur_buf, "rejected")

  if suggestion.id ~= nil and client then
    protocol.report_outcome(client, "Rejected", suggestion.id)
  end
  if type(suggestion.plan_ref) == "table" then
    local plan_id = protocol.unwrap_id(suggestion.plan_ref[1] or suggestion.plan_ref.plan_id)
    local step_idx = suggestion.plan_ref[2] or suggestion.plan_ref.step_index or 0
    plan.mark_step_status(step_idx, "Rejected")
    if plan_id ~= nil and client then
      protocol.notify_plan_action(client, plan_id, "rejectStep")
    end
  end
end

---@return "manual"|"demandWiden"
function M.next_demand_reason()
  local now_ms = protocol.now_ms()
  if last_demand_ms and (now_ms - last_demand_ms) <= DEMAND_WIDEN_WINDOW_MS then
    last_demand_ms = nil
    return "demandWiden"
  end
  last_demand_ms = now_ms
  return "manual"
end

function M.trigger_manual()
  local bufnr = vim.api.nvim_get_current_buf()
  local client = get_client(bufnr)
  if not client then
    vim.notify("Tabd: LSP client not attached to current buffer", vim.log.levels.WARN)
    return
  end

  local reason = M.next_demand_reason()
  local encoding = protocol.get_encoding(client)
  local pos = protocol.cursor_line_col(bufnr, 0, encoding)
  local selection = protocol.visual_selection(bufnr, encoding)

  protocol.request_suggest(client, {
    textDocument = {
      uri = protocol.buf_uri(bufnr),
      version = protocol.buf_version(bufnr),
    },
    position = { line = pos.line, character = pos.col, col = pos.col },
    selection = selection,
    reason = reason,
  }, bufnr, function(err, result)
    vim.schedule(function()
      if err then
        vim.notify("Tabd suggest error: " .. tostring(err.message or err), vim.log.levels.ERROR)
        return
      end
      if type(result) == "table" then
        if result.no_edit or result.NoEdit or (result.patches and #result.patches == 0 and not result.steps) then
          vim.notify("Tabd: no edit suggested (" .. reason .. ")", vim.log.levels.INFO)
          return
        end
        if result.steps then
          plan.on_plan(result, client)
          return
        end
        if result.patches or result.cursor_target then
          render.on_suggestion(bufnr, result, client)
        end
      elseif reason == "manual" or reason == "demandWiden" then
        vim.notify("Tabd: no edit suggested (" .. reason .. ")", vim.log.levels.INFO)
      end
    end)
  end)
end

function M.accept_plan()
  local bufnr = vim.api.nvim_get_current_buf()
  local client = get_client(bufnr)
  plan.preview_all_remaining(function(remaining)
    plan.apply_all_confirmed(remaining, client)
  end)
end

---@return string
function M._expr_accept()
  if sync.is_completion_menu_open() then
    return vim.keycode("<Tab>")
  end
  if M.has_active_suggestion(vim.api.nvim_get_current_buf()) then
    return vim.keycode("<Cmd>lua require('tabd.actions').accept()<CR>")
  end
  if use_builtin_inline() and vim.lsp.inline_completion and type(vim.lsp.inline_completion.get) == "function" then
    local ok, accepted = pcall(vim.lsp.inline_completion.get)
    if ok and accepted then
      return ""
    end
  end
  return vim.keycode("<Tab>")
end

---@param lhs string
---@return string
function M._expr_accept_word(lhs)
  if M.has_active_suggestion(vim.api.nvim_get_current_buf()) then
    return vim.keycode("<Cmd>lua require('tabd.actions').accept_word()<CR>")
  end
  return vim.keycode(lhs)
end

---@return string
function M._expr_reject()
  if not sync.is_completion_menu_open() and M.has_active_suggestion(vim.api.nvim_get_current_buf()) then
    return vim.keycode("<Cmd>lua require('tabd.actions').reject()<CR>")
  end
  return vim.keycode("<Esc>")
end

---@param bufnr integer
---@param keymaps table<string, string|false|nil>
function M.setup_keymaps(bufnr, keymaps)
  if type(keymaps) ~= "table" or not vim.api.nvim_buf_is_valid(bufnr) then
    return
  end

  if keymaps.accept and keymaps.accept ~= "" then
    vim.keymap.set({ "i", "n" }, keymaps.accept, M._expr_accept, {
      buffer = bufnr,
      expr = true,
      silent = true,
      replace_keycodes = false,
      desc = "Tabd: Accept suggestion or jump to next step",
    })
  end

  if keymaps.accept_word and keymaps.accept_word ~= "" then
    local lhs = keymaps.accept_word
    vim.keymap.set("i", lhs, function()
      return M._expr_accept_word(lhs)
    end, {
      buffer = bufnr,
      expr = true,
      silent = true,
      replace_keycodes = false,
      desc = "Tabd: Accept next word",
    })
  end

  if keymaps.reject and keymaps.reject ~= "" then
    vim.keymap.set("i", keymaps.reject, M._expr_reject, {
      buffer = bufnr,
      expr = true,
      silent = true,
      replace_keycodes = false,
      desc = "Tabd: Reject suggestion",
    })
  end

  if keymaps.demand and keymaps.demand ~= "" then
    vim.keymap.set({ "i", "n", "x" }, keymaps.demand, M.trigger_manual, {
      buffer = bufnr,
      silent = true,
      desc = "Tabd: Manual suggest (2x within 600ms widens to file)",
    })
  end

  if keymaps.accept_plan and keymaps.accept_plan ~= "" then
    vim.keymap.set({ "i", "n" }, keymaps.accept_plan, M.accept_plan, {
      buffer = bufnr,
      silent = true,
      desc = "Tabd: Preview and bulk-accept remaining plan steps",
    })
  end
end

return M
