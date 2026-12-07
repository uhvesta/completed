--- Multi-file propagation plan quickfix sync and floating diff preview for Tabd.
local protocol = require("tabd.protocol")
local render = require("tabd.render")

local M = {}

---@type table|nil
local active_plan = nil

---@type vim.lsp.Client|nil
local active_client = nil

---@param uri string
---@return string
local function display_path(uri)
  if type(uri) ~= "string" or uri == "" then
    return "<unknown>"
  end
  local ok, fname = pcall(vim.uri_to_fname, uri)
  if not ok or not fname then
    return uri
  end
  return vim.fn.fnamemodify(fname, ":.")
end

---@param status? string
---@return boolean
local function is_remaining_status(status)
  return status == nil or status == "Pending" or status == "Active"
end

---@param step table
---@return integer line1
---@return integer col1
local function step_location(step)
  local anchor = step.anchor or {}
  local sug = step.suggestion or {}
  local line0 = anchor.approx_line or 0
  local col0 = 0
  if sug.cursor_target then
    line0 = sug.cursor_target.line or line0
    col0 = sug.cursor_target.col or sug.cursor_target.character or 0
  elseif sug.patches and sug.patches[1] and sug.patches[1].range then
    local r = sug.patches[1].range
    local s = r.start or r[1]
    if s then
      line0 = s.line or line0
      col0 = s.col or s.character or 0
    end
  end
  return math.max(1, line0 + 1), math.max(1, col0 + 1)
end

---@param step table
---@return string
local function summarize_step(step)
  local sug = step.suggestion or {}
  local patches = sug.patches or {}
  local first_new = patches[1] and patches[1].new_text or ""
  first_new = first_new:gsub("\n", "\\n")
  if #first_new > 60 then
    first_new = first_new:sub(1, 57) .. "..."
  end
  local badges = render.safety_badge_texts(sug.safety_flags)
  local badge_str = #badges > 0 and (" " .. table.concat(badges, " ")) or ""
  local status = step.status or "Pending"
  return string.format("[%s] %s%s", status, first_new ~= "" and first_new or "(edit)", badge_str)
end

---@return table|nil
function M.get_active_plan()
  return active_plan
end

---@return integer done
---@return integer total
function M.get_progress()
  if not active_plan or type(active_plan.steps) ~= "table" then
    return 0, 0
  end
  local total = #active_plan.steps
  local done = 0
  for _, step in ipairs(active_plan.steps) do
    if step.status == "Accepted" then
      done = done + 1
    end
  end
  return done, total
end

---@return table[]
function M.remaining_steps()
  local out = {}
  if not active_plan or type(active_plan.steps) ~= "table" then
    return out
  end
  for _, step in ipairs(active_plan.steps) do
    if is_remaining_status(step.status) then
      table.insert(out, step)
    end
  end
  return out
end

---@return table|nil
function M.current_step()
  if not active_plan or type(active_plan.steps) ~= "table" or #active_plan.steps == 0 then
    return nil
  end
  local idx = (active_plan.cursor_idx or 0) + 1
  local cand = active_plan.steps[idx]
  if cand and is_remaining_status(cand.status) then
    return cand
  end
  for _, step in ipairs(active_plan.steps) do
    if is_remaining_status(step.status) then
      return step
    end
  end
  return nil
end

---@param plan_obj? table
---@param open_qf? boolean
function M.sync_quickfix(plan_obj, open_qf)
  local target = plan_obj or active_plan
  if not target or type(target.steps) ~= "table" or #target.steps == 0 then
    vim.fn.setqflist({}, "r", { title = "Tabd Plan", items = {} })
    return
  end

  local items = {}
  for idx, step in ipairs(target.steps) do
    local uri = protocol.unwrap_uri(step.uri) or (step.suggestion and protocol.unwrap_uri(step.suggestion.uri))
    local fname = uri and vim.uri_to_fname(uri) or ""
    local lnum, col = step_location(step)
    table.insert(items, {
      filename = fname,
      lnum = lnum,
      col = col,
      text = string.format("#%d %s", idx, summarize_step(step)),
    })
  end

  local plan_id = protocol.unwrap_id(target.id) or "?"
  vim.fn.setqflist({}, "r", {
    title = string.format("Tabd Plan #%s", tostring(plan_id)),
    items = items,
  })

  if open_qf then
    vim.cmd("botright copen")
  end
end

---@param wire_plan table
---@param client? vim.lsp.Client
function M.on_plan(wire_plan, client)
  active_plan = wire_plan
  if client then
    active_client = client
  end
  M.sync_quickfix(wire_plan, false)

  local step = M.current_step()
  if step and step.suggestion then
    local uri = protocol.unwrap_uri(step.uri) or protocol.unwrap_uri(step.suggestion.uri)
    local bufnr = uri and protocol.find_buf_by_uri(uri) or nil
    if bufnr and vim.api.nvim_buf_is_valid(bufnr) then
      render.on_suggestion(bufnr, step.suggestion, active_client)
    end
  end
end

---@param step table
---@param total? integer
---@return string[]
function M.build_step_diff_lines(step, total)
  local lines = {}
  local uri = protocol.unwrap_uri(step.uri) or (step.suggestion and protocol.unwrap_uri(step.suggestion.uri)) or ""
  local path = display_path(uri)
  local lnum = step_location(step)
  local idx = (step.step_index or 0) + 1
  local header = total and string.format("Step %d/%d: %s:%d [%s]", idx, total, path, lnum, step.status or "Pending")
    or string.format("Step %d: %s:%d [%s]", idx, path, lnum, step.status or "Pending")
  table.insert(lines, header)

  local sug = step.suggestion or {}
  local badges = render.safety_badge_texts(sug.safety_flags)
  if #badges > 0 then
    table.insert(lines, "WARNING Safety flags: " .. table.concat(badges, " "))
  end

  local patches = sug.patches or {}
  for _, patch in ipairs(patches) do
    local old_text = patch.old_text or ""
    local new_text = patch.new_text or ""
    if old_text ~= "" then
      for _, l in ipairs(vim.split(old_text, "\n", { plain = true })) do
        table.insert(lines, "- " .. l)
      end
    end
    if new_text ~= "" then
      for _, l in ipairs(vim.split(new_text, "\n", { plain = true })) do
        table.insert(lines, "+ " .. l)
      end
    end
  end
  return lines
end

---@param step table
function M.preview_step(step)
  if type(step) ~= "table" then
    return
  end
  local total = active_plan and active_plan.steps and #active_plan.steps or nil
  local lines = M.build_step_diff_lines(step, total)
  render.show_preview_float({
    title = "Tabd Cross-File Step Preview",
    lines = lines,
    filetype = "diff",
    enter = false,
  })
end

---@param on_confirm fun(steps: table[])
---@return boolean opened
function M.preview_all_remaining(on_confirm)
  local remaining = M.remaining_steps()
  if #remaining == 0 then
    vim.notify("Tabd: no remaining plan steps to accept", vim.log.levels.INFO)
    return false
  end

  local total = active_plan and active_plan.steps and #active_plan.steps or #remaining
  local lines = {
    string.format("Tabd Plan Bulk Accept Preview (%d remaining steps)", #remaining),
    string.rep("=", 60),
    "",
  }

  for _, step in ipairs(remaining) do
    for _, l in ipairs(M.build_step_diff_lines(step, total)) do
      table.insert(lines, l)
    end
    table.insert(lines, "")
  end

  table.insert(lines, string.rep("-", 60))
  table.insert(lines, "[Enter / y] Confirm bulk accept all steps   [q / Esc] Cancel")

  render.show_preview_float({
    title = "Tabd Plan Bulk Accept",
    lines = lines,
    filetype = "diff",
    enter = true,
    on_confirm = function()
      if on_confirm then
        on_confirm(remaining)
      end
    end,
  })
  return true
end

---@param step table
---@return integer|nil bufnr
function M.jump_to_step(step)
  if type(step) ~= "table" then
    return nil
  end
  local uri = protocol.unwrap_uri(step.uri) or (step.suggestion and protocol.unwrap_uri(step.suggestion.uri))
  if not uri then
    return nil
  end
  local cur_uri = protocol.buf_uri(vim.api.nvim_get_current_buf())
  local cross_file = (uri ~= cur_uri)

  local bufnr = vim.uri_to_bufnr(uri)
  if not vim.api.nvim_buf_is_loaded(bufnr) then
    vim.fn.bufload(bufnr)
  end
  if vim.api.nvim_get_current_buf() ~= bufnr then
    vim.api.nvim_set_current_buf(bufnr)
  end

  local lnum, col = step_location(step)
  local max_line = math.max(1, vim.api.nvim_buf_line_count(bufnr))
  local target_line = math.max(1, math.min(lnum, max_line))
  pcall(vim.api.nvim_win_set_cursor, 0, { target_line, math.max(0, col - 1) })

  if step.suggestion then
    step.suggestion._jumped = true
    if step.suggestion.presentation == "Jump" then
      step.suggestion.presentation = "InlineDiff"
    end
    render.on_suggestion(bufnr, step.suggestion, active_client)
  end

  if cross_file or (step.suggestion and step.suggestion.safety_flags and #step.suggestion.safety_flags > 0) then
    M.preview_step(step)
  end
  return bufnr
end

---@param step_index integer
---@param status "Accepted"|"Rejected"
function M.mark_step_status(step_index, status)
  if not active_plan or type(active_plan.steps) ~= "table" then
    return
  end
  for i, step in ipairs(active_plan.steps) do
    if step.step_index == step_index or (i - 1) == step_index then
      step.status = status
      if status == "Accepted" then
        active_plan.cursor_idx = i
      elseif status == "Rejected" then
        active_plan.consecutive_rejects = (active_plan.consecutive_rejects or 0) + 1
        active_plan.cursor_idx = i
      end
      break
    end
  end
  M.sync_quickfix(active_plan, false)
end

---@param remaining table[]
---@param client? vim.lsp.Client
function M.apply_all_confirmed(remaining, client)
  client = client or active_client
  for _, step in ipairs(remaining) do
    local uri = protocol.unwrap_uri(step.uri) or (step.suggestion and protocol.unwrap_uri(step.suggestion.uri))
    if uri and step.suggestion then
      local bufnr = vim.uri_to_bufnr(uri)
      if not vim.api.nvim_buf_is_loaded(bufnr) then
        vim.fn.bufload(bufnr)
      end
      local applied = render.apply_suggestion(bufnr, step.suggestion, client)
      if applied then
        step.status = "Accepted"
        if step.suggestion.id ~= nil and client then
          protocol.report_outcome(client, "Accepted", step.suggestion.id)
        end
      end
    end
  end

  if active_plan and active_plan.id ~= nil and client then
    protocol.notify_plan_action(client, protocol.unwrap_id(active_plan.id), "acceptAll")
  end
  M.sync_quickfix(active_plan, false)
end

function M.clear()
  active_plan = nil
  render.close_preview_float()
  M.sync_quickfix(nil, false)
end

---@param subcmd? string
---@param client? vim.lsp.Client
function M.handle_command(subcmd, client)
  if client then
    active_client = client
  end
  local cmd = vim.trim(subcmd or "")
  if cmd == "" or cmd == "show" or cmd == "qflist" then
    if not active_plan and active_client then
      protocol.request_plan(active_client, {}, vim.api.nvim_get_current_buf(), function(err, result)
        vim.schedule(function()
          if not err and type(result) == "table" then
            M.on_plan(result, active_client)
          end
          M.sync_quickfix(active_plan, true)
          local step = M.current_step()
          if step then
            M.preview_step(step)
          end
        end)
      end)
      return
    end
    M.sync_quickfix(active_plan, true)
    local step = M.current_step()
    if step then
      M.preview_step(step)
    end
  elseif cmd == "next" then
    local step = M.current_step()
    if step then
      M.jump_to_step(step)
    else
      vim.notify("Tabd: no remaining plan step", vim.log.levels.INFO)
    end
  elseif cmd == "prev" then
    if active_plan and type(active_plan.steps) == "table" then
      local idx = math.max(1, (active_plan.cursor_idx or 1))
      local step = active_plan.steps[idx]
      if step then
        M.jump_to_step(step)
      end
    end
  elseif cmd == "accept" then
    M.preview_all_remaining(function(remaining)
      M.apply_all_confirmed(remaining, active_client)
    end)
  elseif cmd == "reject" then
    local step = M.current_step()
    if step then
      M.mark_step_status(step.step_index or 0, "Rejected")
      if active_plan and active_plan.id ~= nil and active_client then
        protocol.notify_plan_action(active_client, protocol.unwrap_id(active_plan.id), "rejectStep")
      end
    end
  elseif cmd == "clear" then
    if active_plan and active_plan.id ~= nil and active_client then
      protocol.notify_plan_action(active_client, protocol.unwrap_id(active_plan.id), "cancel")
    end
    M.clear()
  else
    vim.notify("TabdPlan: unknown subcommand '" .. cmd .. "' (expected: show|qflist|next|prev|accept|reject|clear)", vim.log.levels.WARN)
  end
end

return M
