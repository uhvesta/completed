--- Buffer attachment, cursor/menu/visible-range sync, undo/redo, autopair, formatter, and diagnostics hooks for Tabd.
local protocol = require("tabd.protocol")

local M = {}

local AUTOPAIRS = {
  ["("] = ")",
  ["["] = "]",
  ["{"] = "}",
  ['"'] = '"',
  ["'"] = "'",
  ["`"] = "`",
}

---@class TabdBufSyncState
---@field client vim.lsp.Client|nil
---@field attached boolean
---@field internal_edit boolean
---@field last_undo_seq integer
---@field seen_seqs table<integer, boolean>
---@field pending_char { char: string, row: integer, col: integer, ts_ms: integer }|nil
---@field pre_write_tick integer|nil
---@field write_ts_ms integer|nil
---@field last_ctx_key string|nil
---@field focused boolean

---@type table<integer, TabdBufSyncState>
local buf_states = {}

local focused_global = true

---@return boolean
function M.is_completion_menu_open()
  if vim.fn.pumvisible() == 1 then
    return true
  end
  local ok_cmp, cmp = pcall(require, "cmp")
  if ok_cmp and type(cmp.visible) == "function" then
    local ok_vis, vis = pcall(cmp.visible)
    if ok_vis and vis then
      return true
    end
  end
  local ok_blink, blink = pcall(require, "blink.cmp")
  if ok_blink then
    if type(blink.is_visible) == "function" then
      local ok_vis, vis = pcall(blink.is_visible)
      if ok_vis and vis then
        return true
      end
    elseif type(blink.is_menu_visible) == "function" then
      local ok_vis, vis = pcall(blink.is_menu_visible)
      if ok_vis and vis then
        return true
      end
    end
  end
  return false
end

---@return integer
local function detect_multi_cursor_count()
  -- Support common Neovim multicursor plugins if installed; otherwise 1.
  local ok_mc, mc = pcall(require, "multicursor-nvim")
  if ok_mc and type(mc.hasCursors) == "function" then
    local ok_has, has = pcall(mc.hasCursors)
    if ok_has and has and type(mc.numCursors) == "function" then
      local ok_num, num = pcall(mc.numCursors)
      if ok_num and type(num) == "number" and num > 0 then
        return num
      end
    end
  end
  if vim.b.VM_Selection and type(vim.b.VM_Selection) == "table" and vim.b.VM_Selection.Regions then
    local count = #vim.b.VM_Selection.Regions
    if count > 1 then
      return count
    end
  end
  return 1
end

---@param bufnr integer
---@return TabdBufSyncState|nil
local function get_state(bufnr)
  return buf_states[bufnr]
end

---@param bufnr integer
---@param fn function
function M.with_internal_edit(bufnr, fn)
  local st = buf_states[bufnr]
  if st then
    st.internal_edit = true
  end
  local ok, err = pcall(fn)
  if st then
    st.internal_edit = false
    if vim.api.nvim_buf_is_valid(bufnr) then
      local ut = vim.fn.undotree(bufnr)
      st.last_undo_seq = ut.seq_cur or st.last_undo_seq
      st.seen_seqs[st.last_undo_seq] = true
    end
  end
  if not ok then
    error(err)
  end
end

---@param bufnr integer
---@param force? boolean
function M.send_context(bufnr, force)
  if not vim.api.nvim_buf_is_valid(bufnr) then
    return
  end
  local st = buf_states[bufnr]
  if not st or not st.client then
    return
  end

  local encoding = protocol.get_encoding(st.client)
  local win = vim.api.nvim_get_current_buf() == bufnr and vim.api.nvim_get_current_win() or nil
  local cursor = win and protocol.cursor_line_col(bufnr, win, encoding) or nil
  local selection = win and protocol.visual_selection(bufnr, encoding) or nil
  local visible_range = win and protocol.visible_range(win, bufnr, encoding) or nil
  local menu_open = M.is_completion_menu_open()
  local mode = vim.api.nvim_get_mode().mode
  local multi_cursor_count = detect_multi_cursor_count()

  local payload = {
    type = "contextUpdate",
    uri = protocol.buf_uri(bufnr),
    cursor = cursor,
    selection = selection,
    visible_range = visible_range,
    multi_cursor_count = multi_cursor_count,
    completion_menu_open = menu_open,
    focused = focused_global,
    mode = mode,
  }

  local key = table.concat({
    cursor and (cursor.line .. ":" .. cursor.col) or "-",
    selection and (selection[1].line .. ":" .. selection[1].col .. "-" .. selection[2].line .. ":" .. selection[2].col) or "-",
    visible_range and (visible_range[1].line .. "-" .. visible_range[2].line) or "-",
    tostring(multi_cursor_count),
    tostring(menu_open),
    tostring(focused_global),
    tostring(mode),
  }, "|")

  if not force and st.last_ctx_key == key then
    return
  end
  st.last_ctx_key = key
  protocol.notify_context(st.client, payload)
end

---@param bufnr integer
---@param source "undo"|"redo"|"external"
function M.send_edit_classification(bufnr, source)
  local st = get_state(bufnr)
  if not st or not st.client or not vim.api.nvim_buf_is_valid(bufnr) then
    return
  end
  protocol.notify_context(st.client, {
    type = "editClassification",
    uri = protocol.buf_uri(bufnr),
    version = protocol.buf_version(bufnr),
    source = source,
  })
end

---@param bufnr integer
---@param range table
---@param text string
---@param cursor_after { line: integer, col: integer }
function M.notify_editor_inserted_text(bufnr, range, text, cursor_after)
  local st = get_state(bufnr)
  if not st or not st.client or not vim.api.nvim_buf_is_valid(bufnr) then
    return
  end
  protocol.notify_context(st.client, {
    type = "editorInsertedText",
    uri = protocol.buf_uri(bufnr),
    version = protocol.buf_version(bufnr),
    range = range,
    text = text,
    cursor_after = cursor_after,
  })
end

---@param bufnr integer
function M.forward_diagnostics(bufnr)
  local st = get_state(bufnr)
  if not st or not st.client or not vim.api.nvim_buf_is_valid(bufnr) then
    return
  end
  local encoding = protocol.get_encoding(st.client)
  local raw_diags = vim.diagnostic.get(bufnr)
  local items = {}
  for _, d in ipairs(raw_diags) do
    local s = protocol.to_line_col(bufnr, d.lnum or 0, d.col or 0, encoding)
    local e = protocol.to_line_col(bufnr, d.end_lnum or d.lnum or 0, d.end_col or d.col or 0, encoding)
    table.insert(items, {
      range = { s, e },
      severity = d.severity,
      message = d.message,
      source = d.source,
      code = d.code,
    })
  end
  protocol.notify_context(st.client, {
    type = "diagnostics",
    uri = protocol.buf_uri(bufnr),
    version = protocol.buf_version(bufnr),
    diagnostics = items,
  })
end

---@param bufnr integer
---@param pending { char: string, row: integer, col: integer, ts_ms: integer }
---@param start_row integer
---@param new_end_row integer
---@param new_end_col integer
local function check_autopair_after_change(bufnr, pending, start_row, new_end_row, new_end_col)
  local closing = AUTOPAIRS[pending.char]
  if not closing then
    return
  end
  if (protocol.now_ms() - pending.ts_ms) > 100 then
    return
  end
  if new_end_row ~= 0 or new_end_col < (#pending.char + #closing) then
    return
  end

  vim.schedule(function()
    local st = get_state(bufnr)
    if not st or not st.client or not vim.api.nvim_buf_is_valid(bufnr) then
      return
    end
    if vim.api.nvim_get_current_buf() ~= bufnr then
      return
    end
    local pos = vim.api.nvim_win_get_cursor(0)
    local row0 = pos[1] - 1
    local col_byte = pos[2]
    if row0 ~= start_row then
      return
    end
    local line = protocol.get_line(bufnr, row0)
    local char_before = col_byte >= #pending.char and line:sub(col_byte - #pending.char + 1, col_byte) or ""
    local char_after = line:sub(col_byte + 1, col_byte + #closing)
    if char_before == pending.char and char_after == closing then
      local encoding = protocol.get_encoding(st.client)
      local cursor_after = protocol.to_line_col(bufnr, row0, col_byte, encoding)
      local end_pos = protocol.to_line_col(bufnr, row0, col_byte + #closing, encoding)
      M.notify_editor_inserted_text(bufnr, { cursor_after, end_pos }, closing, cursor_after)
    end
  end)
end

---@param bufnr integer
function M.on_insert_char_pre(bufnr)
  local st = get_state(bufnr)
  if not st or not vim.api.nvim_buf_is_valid(bufnr) then
    return
  end
  local ch = vim.v.char
  if type(ch) ~= "string" or ch == "" then
    return
  end
  if AUTOPAIRS[ch] then
    local pos = vim.api.nvim_win_get_cursor(0)
    st.pending_char = {
      char = ch,
      row = pos[1] - 1,
      col = pos[2],
      ts_ms = protocol.now_ms(),
    }
  else
    st.pending_char = nil
  end
end

---@param bufnr integer
function M.on_buf_write_pre(bufnr)
  local st = get_state(bufnr)
  if not st or not vim.api.nvim_buf_is_valid(bufnr) then
    return
  end
  st.pre_write_tick = vim.api.nvim_buf_get_changedtick(bufnr)
  st.write_ts_ms = protocol.now_ms()
end

---@param bufnr integer
function M.on_buf_write_post(bufnr)
  local st = get_state(bufnr)
  if not st or not vim.api.nvim_buf_is_valid(bufnr) then
    return
  end
  local saved_tick = st.pre_write_tick
  if not saved_tick then
    return
  end
  local function check_modified()
    local cur = get_state(bufnr)
    if not cur or cur.internal_edit or not vim.api.nvim_buf_is_valid(bufnr) then
      return
    end
    local now_tick = vim.api.nvim_buf_get_changedtick(bufnr)
    if cur.pre_write_tick == saved_tick and now_tick ~= saved_tick then
      cur.pre_write_tick = now_tick
      M.send_edit_classification(bufnr, "external")
    end
  end
  -- Check immediately (sync BufWritePost formatters) and after schedule (async LSP/conform formatters).
  check_modified()
  vim.schedule(function()
    local cur = get_state(bufnr)
    if cur and cur.write_ts_ms and (protocol.now_ms() - cur.write_ts_ms) <= 2000 then
      check_modified()
    end
  end)
end

---@param focused boolean
function M.on_focus_change(focused)
  focused_global = focused
  local bufnr = vim.api.nvim_get_current_buf()
  if buf_states[bufnr] then
    M.send_context(bufnr, true)
  end
end

---@param bufnr integer
---@param client vim.lsp.Client
function M.attach(bufnr, client)
  if not vim.api.nvim_buf_is_valid(bufnr) then
    return
  end
  local ut = vim.fn.undotree(bufnr)
  local cur_seq = ut and ut.seq_cur or 0
  local st = buf_states[bufnr] or {
    client = client,
    attached = false,
    internal_edit = false,
    last_undo_seq = cur_seq,
    seen_seqs = { [cur_seq] = true },
    pending_char = nil,
    pre_write_tick = nil,
    write_ts_ms = nil,
    last_ctx_key = nil,
    focused = focused_global,
  }
  st.client = client
  st.last_undo_seq = cur_seq
  st.seen_seqs[cur_seq] = true
  buf_states[bufnr] = st

  if not st.attached then
    st.attached = true
    vim.api.nvim_buf_attach(bufnr, false, {
      on_bytes = function(_, buf, _changedtick, start_row, _start_col, _byte_offset, _old_end_row, _old_end_col, _old_end_byte, new_end_row, new_end_col, _new_end_byte)
        local cur = buf_states[buf]
        if not cur then
          return true -- detach
        end
        if not vim.api.nvim_buf_is_valid(buf) then
          return true
        end

        if cur.internal_edit then
          return
        end

        local tree = vim.fn.undotree(buf)
        local seq = tree and tree.seq_cur or cur.last_undo_seq
        if seq < cur.last_undo_seq then
          cur.last_undo_seq = seq
          cur.seen_seqs[seq] = true
          vim.schedule(function()
            M.send_edit_classification(buf, "undo")
          end)
        elseif seq > cur.last_undo_seq and cur.seen_seqs[seq] then
          cur.last_undo_seq = seq
          vim.schedule(function()
            M.send_edit_classification(buf, "redo")
          end)
        else
          cur.last_undo_seq = seq
          cur.seen_seqs[seq] = true
        end

        if cur.pending_char then
          local pending = cur.pending_char
          cur.pending_char = nil
          check_autopair_after_change(buf, pending, start_row, new_end_row, new_end_col)
        end
      end,
      on_detach = function(_, buf)
        buf_states[buf] = nil
      end,
    })
  end

  vim.schedule(function()
    M.send_context(bufnr, true)
    M.forward_diagnostics(bufnr)
  end)
end

---@param bufnr integer
function M.detach(bufnr)
  buf_states[bufnr] = nil
  local ok_render, render = pcall(require, "tabd.render")
  if ok_render and render.drop_buffer then
    render.drop_buffer(bufnr)
  end
end

---@param augroup integer
function M.register_autocmds(augroup)
  vim.api.nvim_create_autocmd({ "CursorMoved", "CursorMovedI", "WinScrolled" }, {
    group = augroup,
    callback = function(ev)
      if buf_states[ev.buf] then
        M.send_context(ev.buf, false)
      end
    end,
  })

  vim.api.nvim_create_autocmd({ "InsertEnter", "InsertLeave" }, {
    group = augroup,
    callback = function(ev)
      local st = buf_states[ev.buf]
      if st then
        st.pending_char = nil
        local ut = vim.fn.undotree(ev.buf)
        if ut and ut.seq_cur then
          st.last_undo_seq = ut.seq_cur
          st.seen_seqs[ut.seq_cur] = true
        end
        M.send_context(ev.buf, true)
      end
    end,
  })

  vim.api.nvim_create_autocmd({ "CompleteChanged", "CompleteDone" }, {
    group = augroup,
    callback = function(ev)
      if buf_states[ev.buf] then
        M.send_context(ev.buf, true)
      end
    end,
  })

  vim.api.nvim_create_autocmd("InsertCharPre", {
    group = augroup,
    callback = function(ev)
      if buf_states[ev.buf] then
        M.on_insert_char_pre(ev.buf)
      end
    end,
  })

  vim.api.nvim_create_autocmd("BufWritePre", {
    group = augroup,
    callback = function(ev)
      if buf_states[ev.buf] then
        M.on_buf_write_pre(ev.buf)
      end
    end,
  })

  vim.api.nvim_create_autocmd("BufWritePost", {
    group = augroup,
    callback = function(ev)
      if buf_states[ev.buf] then
        M.on_buf_write_post(ev.buf)
      end
    end,
  })

  vim.api.nvim_create_autocmd("FileChangedShellPost", {
    group = augroup,
    callback = function(ev)
      if buf_states[ev.buf] then
        M.send_edit_classification(ev.buf, "external")
      end
    end,
  })

  vim.api.nvim_create_autocmd("DiagnosticChanged", {
    group = augroup,
    callback = function(ev)
      if buf_states[ev.buf] then
        M.forward_diagnostics(ev.buf)
      end
    end,
  })

  vim.api.nvim_create_autocmd({ "FocusGained", "FocusLost" }, {
    group = augroup,
    callback = function(ev)
      M.on_focus_change(ev.event == "FocusGained")
    end,
  })
end

return M
