--- Protocol helpers, UTF-16 position conversion, and LSP method dispatchers for Tabd.
local M = {}

---@class TabdMethods
---@field suggest string
---@field context string
---@field plan string
---@field outcome string
---@field status string
---@field consent string
---@field notification_suggestion string
---@field notification_clear_suggestion string
---@field notification_plan string
---@field notification_consent_required string
---@field notification_status_update string

M.DEFAULT_METHODS = {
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
}

---@param overrides? table<string, string>
---@return TabdMethods
function M.resolve_methods(overrides)
  local merged = vim.tbl_extend("force", {}, M.DEFAULT_METHODS)
  if type(overrides) ~= "table" then
    return merged
  end
  local alias_map = {
    suggestion = "notification_suggestion",
    clearSuggestion = "notification_clear_suggestion",
    clear_suggestion = "notification_clear_suggestion",
    planUpdate = "notification_plan",
    plan_update = "notification_plan",
    consentRequired = "notification_consent_required",
    consent_required = "notification_consent_required",
    statusUpdate = "notification_status_update",
    status_update = "notification_status_update",
  }
  for k, v in pairs(overrides) do
    if type(v) == "string" and v ~= "" then
      local target = alias_map[k] or k
      if merged[target] ~= nil then
        merged[target] = v
      end
    end
  end
  return merged
end

---@return integer
function M.now_ms()
  local uv = vim.uv or vim.loop
  return math.floor(uv.hrtime() / 1e6)
end

---@param client? vim.lsp.Client
---@return "utf-8"|"utf-16"|"utf-32"
function M.get_encoding(client)
  local enc = client and client.offset_encoding or "utf-16"
  if enc == "utf-8" or enc == "utf-16" or enc == "utf-32" then
    return enc
  end
  return "utf-16"
end

---@param line string
---@param byte_col integer 0-based UTF-8 byte offset
---@param encoding? "utf-8"|"utf-16"|"utf-32"
---@return integer
function M.utf8_col_to_encoding(line, byte_col, encoding)
  encoding = encoding or "utf-16"
  local clamped = math.max(0, math.min(byte_col or 0, #line))
  if encoding == "utf-8" then
    return clamped
  end
  local ok, idx = pcall(vim.str_utfindex, line, encoding, clamped)
  if ok and type(idx) == "number" then
    return idx
  end
  return clamped
end

---@param line string
---@param col integer 0-based encoded column
---@param encoding? "utf-8"|"utf-16"|"utf-32"
---@return integer 0-based UTF-8 byte offset
function M.encoding_col_to_utf8(line, col, encoding)
  encoding = encoding or "utf-16"
  if encoding == "utf-8" then
    return math.max(0, math.min(col or 0, #line))
  end
  local target = math.max(0, col or 0)
  local ok_max, max_idx = pcall(vim.str_utfindex, line, encoding, #line)
  if ok_max and type(max_idx) == "number" then
    target = math.min(target, max_idx)
  end
  local ok, byte_idx = pcall(vim.str_byteindex, line, encoding, target)
  if ok and type(byte_idx) == "number" then
    return byte_idx
  end
  return math.max(0, math.min(target, #line))
end

---@param line string
---@param byte_col integer
---@return integer
function M.utf8_col_to_utf16(line, byte_col)
  return M.utf8_col_to_encoding(line, byte_col, "utf-16")
end

---@param line string
---@param utf16_col integer
---@return integer
function M.utf16_col_to_utf8(line, utf16_col)
  return M.encoding_col_to_utf8(line, utf16_col, "utf-16")
end

---@param bufnr integer
---@param row0 integer
---@return string
function M.get_line(bufnr, row0)
  if not vim.api.nvim_buf_is_valid(bufnr) or row0 < 0 then
    return ""
  end
  local lines = vim.api.nvim_buf_get_lines(bufnr, row0, row0 + 1, false)
  return lines[1] or ""
end

---@param bufnr integer
---@param row0 integer 0-based line
---@param byte_col integer 0-based byte offset
---@param encoding? "utf-8"|"utf-16"|"utf-32"
---@return { line: integer, col: integer }
function M.to_line_col(bufnr, row0, byte_col, encoding)
  local line = M.get_line(bufnr, row0)
  return {
    line = math.max(0, row0),
    col = M.utf8_col_to_encoding(line, byte_col, encoding),
  }
end

---@param bufnr integer
---@param row0 integer
---@param byte_col integer
---@param encoding? "utf-8"|"utf-16"|"utf-32"
---@return { line: integer, character: integer }
function M.to_lsp_position(bufnr, row0, byte_col, encoding)
  local line = M.get_line(bufnr, row0)
  return {
    line = math.max(0, row0),
    character = M.utf8_col_to_encoding(line, byte_col, encoding),
  }
end

---@param bufnr integer
---@param pos? table
---@param encoding? "utf-8"|"utf-16"|"utf-32"
---@return integer row0
---@return integer byte_col
function M.from_line_col(bufnr, pos, encoding)
  if type(pos) ~= "table" then
    return 0, 0
  end
  local line_count = vim.api.nvim_buf_is_valid(bufnr) and vim.api.nvim_buf_line_count(bufnr) or 1
  local row0 = math.max(0, math.min(pos.line or 0, math.max(0, line_count - 1)))
  local encoded_col = pos.col ~= nil and pos.col or (pos.character or 0)
  local line = M.get_line(bufnr, row0)
  return row0, M.encoding_col_to_utf8(line, encoded_col, encoding)
end

---@param bufnr integer
---@param range? table
---@param encoding? "utf-8"|"utf-16"|"utf-32"
---@return integer start_row0
---@return integer start_byte_col
---@return integer end_row0
---@return integer end_byte_col
function M.normalize_range(bufnr, range, encoding)
  if type(range) ~= "table" then
    return 0, 0, 0, 0
  end
  local s_pos = range.start or range[1]
  local e_pos = range["end"] or range[2]
  if s_pos and e_pos then
    local sr, sc = M.from_line_col(bufnr, s_pos, encoding)
    local er, ec = M.from_line_col(bufnr, e_pos, encoding)
    return sr, sc, er, ec
  end
  if range.start_line ~= nil then
    local sr, sc = M.from_line_col(bufnr, { line = range.start_line, col = range.start_col or 0 }, encoding)
    local er, ec = M.from_line_col(bufnr, { line = range.end_line or range.start_line, col = range.end_col or 0 }, encoding)
    return sr, sc, er, ec
  end
  return 0, 0, 0, 0
end

---@param bufnr integer
---@return string
function M.buf_uri(bufnr)
  return vim.uri_from_bufnr(bufnr)
end

---@param bufnr integer
---@return integer
function M.buf_version(bufnr)
  local lsp_ver = vim.lsp.util and vim.lsp.util.buf_versions and vim.lsp.util.buf_versions[bufnr]
  if type(lsp_ver) == "number" then
    return lsp_ver
  end
  if vim.api.nvim_buf_is_valid(bufnr) then
    return vim.api.nvim_buf_get_changedtick(bufnr)
  end
  return 0
end

---@param uri_or_obj string|table|nil
---@return string|nil
function M.unwrap_uri(uri_or_obj)
  if type(uri_or_obj) == "string" then
    return uri_or_obj
  elseif type(uri_or_obj) == "table" and type(uri_or_obj[1]) == "string" then
    return uri_or_obj[1]
  elseif type(uri_or_obj) == "table" and type(uri_or_obj.uri) == "string" then
    return uri_or_obj.uri
  end
  return nil
end

---@param id_or_obj number|string|table|nil
---@return number|string|nil
function M.unwrap_id(id_or_obj)
  if type(id_or_obj) == "number" or type(id_or_obj) == "string" then
    return id_or_obj
  elseif type(id_or_obj) == "table" then
    return id_or_obj[1] or id_or_obj.id
  end
  return nil
end

---@param bufnr integer
---@param win? integer
---@param encoding? "utf-8"|"utf-16"|"utf-32"
---@return { line: integer, col: integer }
function M.cursor_line_col(bufnr, win, encoding)
  win = (win and vim.api.nvim_win_is_valid(win)) and win or vim.api.nvim_get_current_win()
  if not vim.api.nvim_win_is_valid(win) then
    return { line = 0, col = 0 }
  end
  local pos = vim.api.nvim_win_get_cursor(win)
  return M.to_line_col(bufnr, pos[1] - 1, pos[2], encoding)
end

---@param win? integer
---@param bufnr integer
---@param encoding? "utf-8"|"utf-16"|"utf-32"
---@return table|nil
function M.visible_range(win, bufnr, encoding)
  win = (win and vim.api.nvim_win_is_valid(win)) and win or vim.api.nvim_get_current_win()
  if not vim.api.nvim_win_is_valid(win) or not vim.api.nvim_buf_is_valid(bufnr) then
    return nil
  end
  local first_line = math.max(0, vim.fn.line("w0", win) - 1)
  local last_line = math.max(first_line, vim.fn.line("w$", win) - 1)
  local last_text = M.get_line(bufnr, last_line)
  return {
    { line = first_line, col = 0 },
    { line = last_line, col = M.utf8_col_to_encoding(last_text, #last_text, encoding) },
  }
end

---@param bufnr integer
---@param encoding? "utf-8"|"utf-16"|"utf-32"
---@return table|nil
function M.visual_selection(bufnr, encoding)
  local mode = vim.api.nvim_get_mode().mode
  if not mode:match("^[vV\22]") then
    return nil
  end
  local v_pos = vim.fn.getpos("v")
  local c_pos = vim.fn.getpos(".")
  local r1, c1 = math.max(0, v_pos[2] - 1), math.max(0, v_pos[3] - 1)
  local r2, c2 = math.max(0, c_pos[2] - 1), math.max(0, c_pos[3] - 1)
  if r1 > r2 or (r1 == r2 and c1 > c2) then
    r1, r2 = r2, r1
    c1, c2 = c2, c1
  end
  return {
    M.to_line_col(bufnr, r1, c1, encoding),
    M.to_line_col(bufnr, r2, c2, encoding),
  }
end

---@return TabdMethods
local function active_methods()
  local ok, tabd = pcall(require, "tabd")
  if ok and tabd.get_config then
    local cfg = tabd.get_config()
    if cfg and cfg.methods then
      return cfg.methods
    end
  end
  return M.DEFAULT_METHODS
end

---@param client? vim.lsp.Client
---@param method string
---@param params table
---@param bufnr? integer
---@param cb? fun(err: any, result: any, ctx: table)
---@return boolean ok
function M.request(client, method, params, bufnr, cb)
  if not client then
    return false
  end
  local ok, req_ok = pcall(function()
    return client:request(method, params, cb or function() end, bufnr)
  end)
  return ok and (req_ok ~= false)
end

---@param client? vim.lsp.Client
---@param method string
---@param params table
---@return boolean ok
function M.notify(client, method, params)
  if not client then
    return false
  end
  local ok, notify_ok = pcall(function()
    return client:notify(method, params)
  end)
  return ok and (notify_ok ~= false)
end

---@param client? vim.lsp.Client
---@param params table
---@param bufnr? integer
---@param cb? fun(err: any, result: any, ctx: table)
---@return boolean
function M.request_suggest(client, params, bufnr, cb)
  local methods = active_methods()
  return M.request(client, methods.suggest, params, bufnr, cb)
end

---@param client? vim.lsp.Client
---@param signal table LspClientSignal payload
---@return boolean
function M.notify_context(client, signal)
  local methods = active_methods()
  return M.notify(client, methods.context, signal)
end

---@param client? vim.lsp.Client
---@param params table
---@param bufnr? integer
---@param cb? fun(err: any, result: any, ctx: table)
---@return boolean
function M.request_plan(client, params, bufnr, cb)
  local methods = active_methods()
  return M.request(client, methods.plan, params, bufnr, cb)
end

---@param client? vim.lsp.Client
---@param plan_id number|string
---@param action string|table
---@return boolean
function M.notify_plan_action(client, plan_id, action)
  local methods = active_methods()
  return M.notify(client, methods.context, {
    type = "planAction",
    plan_id = plan_id,
    action = action,
  })
end

---@param client? vim.lsp.Client
---@param outcome table
---@return boolean
function M.notify_outcome(client, outcome)
  local methods = active_methods()
  return M.notify(client, methods.outcome, outcome)
end

---@param client? vim.lsp.Client
---@param kind "Shown"|"Accepted"|"PartiallyAccepted"|"Rejected"|"Ignored"|"UndoneAfterAccept"
---@param suggestion_id number|string
---@param extra? table
---@return boolean
function M.report_outcome(client, kind, suggestion_id, extra)
  if not client or suggestion_id == nil then
    return false
  end
  local payload = vim.tbl_extend("force", {
    type = kind,
    suggestion_id = M.unwrap_id(suggestion_id),
    ts_ms = M.now_ms(),
  }, extra or {})
  return M.notify_outcome(client, payload)
end

---@param client? vim.lsp.Client
---@param params? table
---@param cb? fun(err: any, result: any, ctx: table)
---@return boolean
function M.request_status(client, params, cb)
  local methods = active_methods()
  return M.request(client, methods.status, params or {}, nil, cb)
end

---@param client? vim.lsp.Client
---@param params table
---@param cb? fun(err: any, result: any, ctx: table)
---@return boolean
function M.request_consent(client, params, cb)
  local methods = active_methods()
  return M.request(client, methods.consent, params, nil, cb)
end

---@param uri string
---@return integer|nil
function M.find_buf_by_uri(uri)
  if type(uri) ~= "string" or uri == "" then
    return nil
  end
  for _, bufnr in ipairs(vim.api.nvim_list_bufs()) do
    if vim.api.nvim_buf_is_loaded(bufnr) and vim.uri_from_bufnr(bufnr) == uri then
      return bufnr
    end
  end
  return nil
end

---@param params table
---@param client? vim.lsp.Client
local function handle_consent_required(params, client)
  local backend_id = params.backend_id or "unknown"
  local endpoint = params.endpoint or ""
  local summary = params.summary or ""
  local prompt = string.format(
    "Tabd hosted backend consent required for '%s' (%s)%s:",
    backend_id,
    endpoint,
    summary ~= "" and ("\n" .. summary) or ""
  )
  vim.ui.select({ "Approve", "Deny" }, { prompt = prompt }, function(choice)
    local approved = (choice == "Approve")
    if client then
      M.request_consent(client, {
        backend_id = backend_id,
        endpoint = endpoint,
        approved = approved,
      }, function(err)
        if err then
          vim.notify("Tabd consent error: " .. tostring(err.message or err), vim.log.levels.ERROR)
        else
          vim.notify(
            string.format("Tabd: backend '%s' %s", backend_id, approved and "approved" or "denied"),
            approved and vim.log.levels.INFO or vim.log.levels.WARN
          )
        end
      end)
    end
  end)
end

---@param methods TabdMethods
---@return table<string, function>
function M.build_handlers(methods)
  methods = M.resolve_methods(methods)
  local handlers = {}

  handlers[methods.notification_suggestion] = function(_, result, ctx)
    if type(result) ~= "table" then
      return
    end
    vim.schedule(function()
      local client = ctx and ctx.client_id and vim.lsp.get_client_by_id(ctx.client_id) or nil
      local uri = M.unwrap_uri(result.uri)
      local bufnr = uri and M.find_buf_by_uri(uri) or vim.api.nvim_get_current_buf()
      if not bufnr or not vim.api.nvim_buf_is_valid(bufnr) then
        return
      end
      local render = require("tabd.render")
      render.on_suggestion(bufnr, result, client)
    end)
  end

  handlers[methods.notification_clear_suggestion] = function(_, result, _)
    vim.schedule(function()
      local render = require("tabd.render")
      local uri = type(result) == "table" and M.unwrap_uri(result.uri) or nil
      local reason = type(result) == "table" and result.reason or nil
      if uri then
        render.clear_for_uri(uri, reason)
      else
        render.clear_all(reason)
      end
    end)
  end

  handlers[methods.notification_plan] = function(_, result, ctx)
    if type(result) ~= "table" then
      return
    end
    vim.schedule(function()
      local client = ctx and ctx.client_id and vim.lsp.get_client_by_id(ctx.client_id) or nil
      require("tabd.plan").on_plan(result, client)
    end)
  end

  handlers[methods.notification_consent_required] = function(_, result, ctx)
    if type(result) ~= "table" then
      return
    end
    vim.schedule(function()
      local client = ctx and ctx.client_id and vim.lsp.get_client_by_id(ctx.client_id) or nil
      handle_consent_required(result, client)
    end)
  end

  handlers[methods.notification_status_update] = function(_, result, _)
    if type(result) ~= "table" then
      return
    end
    vim.schedule(function()
      require("tabd.status").on_status_update(result)
    end)
  end

  return handlers
end

return M
