--- Async extmark rendering, floating diff preview, and builtin inline_completion fallback for Tabd.
local protocol = require("tabd.protocol")

local M = {}

local NS = vim.api.nvim_create_namespace("tabd_render")

---@class TabdRenderState
---@field suggestion table|nil
---@field client vim.lsp.Client|nil
---@field gen integer

---@type table<integer, TabdRenderState>
local buf_state = {}

---@type { win: integer|nil, buf: integer|nil }
local preview_float = { win = nil, buf = nil }

local highlights_initialized = false

function M.ensure_highlights()
  if highlights_initialized then
    return
  end
  highlights_initialized = true
  vim.api.nvim_set_hl(0, "TabdGhostText", { default = true, link = "Comment" })
  vim.api.nvim_set_hl(0, "TabdDiffAdd", { default = true, link = "DiffAdd" })
  vim.api.nvim_set_hl(0, "TabdDiffDelete", { default = true, link = "DiffDelete" })
  vim.api.nvim_set_hl(0, "TabdJumpHint", { default = true, link = "DiagnosticInfo" })
  vim.api.nvim_set_hl(0, "TabdSafetyWarning", { default = true, link = "DiagnosticWarn" })
  vim.api.nvim_set_hl(0, "TabdPreviewBorder", { default = true, link = "FloatBorder" })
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

---@return boolean
local function is_enabled()
  local ok, tabd = pcall(require, "tabd")
  if ok and tabd.is_enabled then
    return tabd.is_enabled()
  end
  return true
end

---@param bufnr integer
---@return TabdRenderState
local function ensure_state(bufnr)
  local st = buf_state[bufnr]
  if not st then
    st = { suggestion = nil, client = nil, gen = 0 }
    buf_state[bufnr] = st
  end
  return st
end

---@param bufnr integer
---@param enabled boolean
function M.configure_builtin_inline_completion(bufnr, enabled)
  if vim.lsp and vim.lsp.inline_completion and type(vim.lsp.inline_completion.enable) == "function" then
    pcall(vim.lsp.inline_completion.enable, enabled, { bufnr = bufnr })
  end
end

---@param flag any
---@return string label
---@return string detail
function M.format_safety_flag(flag)
  if type(flag) == "string" then
    return flag, ""
  end
  if type(flag) == "table" then
    if flag.AddedUrl then
      return "URL", tostring(flag.AddedUrl)
    elseif flag.ShellCommand then
      return "Shell", tostring(flag.ShellCommand)
    elseif flag.DependencyChange then
      return "Dep", tostring(flag.DependencyChange)
    elseif flag.type then
      return tostring(flag.type), tostring(flag.value or flag.detail or "")
    end
    local k, v = next(flag)
    if k then
      return tostring(k), tostring(v)
    end
  end
  return "Safety", tostring(flag)
end

---@param flags? table[]
---@return string[]
function M.safety_badge_texts(flags)
  if type(flags) ~= "table" or #flags == 0 then
    return {}
  end
  local out = {}
  local seen = {}
  for _, flag in ipairs(flags) do
    local label, detail = M.format_safety_flag(flag)
    local badge = detail ~= "" and string.format("[! %s: %s]", label, detail) or string.format("[! %s]", label)
    if not seen[badge] then
      seen[badge] = true
      table.insert(out, badge)
    end
  end
  return out
end

function M.close_preview_float()
  if preview_float.win and vim.api.nvim_win_is_valid(preview_float.win) then
    pcall(vim.api.nvim_win_close, preview_float.win, true)
  end
  if preview_float.buf and vim.api.nvim_buf_is_valid(preview_float.buf) then
    pcall(vim.api.nvim_buf_delete, preview_float.buf, { force = true })
  end
  preview_float.win = nil
  preview_float.buf = nil
end

---@param opts { title?: string, lines: string[], filetype?: string, enter?: boolean, on_confirm?: function, on_cancel?: function }
---@return integer|nil win
---@return integer|nil buf
function M.show_preview_float(opts)
  M.ensure_highlights()
  M.close_preview_float()

  local lines = opts.lines or {}
  if #lines == 0 then
    return nil, nil
  end

  local buf = vim.api.nvim_create_buf(false, true)
  vim.bo[buf].buftype = "nofile"
  vim.bo[buf].bufhidden = "wipe"
  vim.bo[buf].swapfile = false
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, lines)
  vim.bo[buf].modifiable = false
  if opts.filetype then
    vim.bo[buf].filetype = opts.filetype
  end

  local max_w = 40
  for _, line in ipairs(lines) do
    max_w = math.max(max_w, vim.fn.strdisplaywidth(line))
  end
  local width = math.min(max_w + 4, math.max(40, math.floor(vim.o.columns * 0.8)))
  local height = math.min(#lines, math.max(4, math.floor(vim.o.lines * 0.6)))

  local win_opts = {
    relative = "editor",
    row = math.max(1, math.floor((vim.o.lines - height) / 2) - 1),
    col = math.max(0, math.floor((vim.o.columns - width) / 2)),
    width = width,
    height = height,
    style = "minimal",
    border = "rounded",
    title = opts.title and (" " .. opts.title .. " ") or nil,
    title_pos = opts.title and "center" or nil,
    zindex = 60,
  }

  local enter = opts.enter == true
  local win = vim.api.nvim_open_win(buf, enter, win_opts)
  vim.wo[win].wrap = false
  vim.wo[win].winhl = "FloatBorder:TabdPreviewBorder"

  preview_float.win = win
  preview_float.buf = buf

  if enter then
    local close_only = function()
      M.close_preview_float()
      if opts.on_cancel then
        opts.on_cancel()
      end
    end
    vim.keymap.set("n", "q", close_only, { buffer = buf, nowait = true, silent = true })
    vim.keymap.set("n", "<Esc>", close_only, { buffer = buf, nowait = true, silent = true })
    if opts.on_confirm then
      local confirm = function()
        M.close_preview_float()
        opts.on_confirm()
      end
      vim.keymap.set("n", "<CR>", confirm, { buffer = buf, nowait = true, silent = true })
      vim.keymap.set("n", "y", confirm, { buffer = buf, nowait = true, silent = true })
    end
  end

  return win, buf
end

---@param text string
---@return string[]
local function split_lines(text)
  if text == nil or text == "" then
    return { "" }
  end
  return vim.split(text, "\n", { plain = true })
end

---@param bufnr integer
---@param row0 integer
---@param col0 integer
---@return integer, integer
local function clamp_pos(bufnr, row0, col0)
  local line_count = math.max(1, vim.api.nvim_buf_line_count(bufnr))
  local r = math.max(0, math.min(row0, line_count - 1))
  local line = protocol.get_line(bufnr, r)
  local c = math.max(0, math.min(col0, #line))
  return r, c
end

---@param bufnr integer
---@param patch table
---@param encoding "utf-8"|"utf-16"|"utf-32"
local function render_ghost_patch(bufnr, patch, encoding)
  local sr, sc, er, ec = protocol.normalize_range(bufnr, patch.range, encoding)
  local new_text = patch.new_text or ""
  local old_text = patch.old_text or ""

  -- If the patch replaces prefix == old_text, render only the newly added suffix.
  local display_text = new_text
  local anchor_r, anchor_c = er, ec
  if old_text ~= "" and vim.startswith(new_text, old_text) then
    display_text = new_text:sub(#old_text + 1)
    anchor_r, anchor_c = er, ec
  elseif old_text == "" then
    anchor_r, anchor_c = sr, sc
  end

  if display_text == "" then
    return
  end

  anchor_r, anchor_c = clamp_pos(bufnr, anchor_r, anchor_c)
  local lines = split_lines(display_text)
  local virt_lines = {}
  for i = 2, #lines do
    table.insert(virt_lines, { { lines[i], "TabdGhostText" } })
  end

  vim.api.nvim_buf_set_extmark(bufnr, NS, anchor_r, anchor_c, {
    virt_text = lines[1] ~= "" and { { lines[1], "TabdGhostText" } } or nil,
    virt_text_pos = "inline",
    virt_lines = #virt_lines > 0 and virt_lines or nil,
    hl_mode = "combine",
    priority = 200,
  })
end

---@param bufnr integer
---@param patch table
---@param encoding "utf-8"|"utf-16"|"utf-32"
local function render_diff_patch(bufnr, patch, encoding)
  local sr, sc, er, ec = protocol.normalize_range(bufnr, patch.range, encoding)
  sr, sc = clamp_pos(bufnr, sr, sc)
  er, ec = clamp_pos(bufnr, er, ec)

  local old_text = patch.old_text or ""
  local new_text = patch.new_text or ""

  if old_text ~= "" or sr ~= er or sc ~= ec then
    vim.api.nvim_buf_set_extmark(bufnr, NS, sr, sc, {
      end_row = er,
      end_col = ec,
      hl_group = "TabdDiffDelete",
      priority = 190,
    })
  end

  if new_text ~= "" then
    local lines = split_lines(new_text)
    local virt_lines = {}
    for i = 2, #lines do
      table.insert(virt_lines, { { lines[i], "TabdDiffAdd" } })
    end
    vim.api.nvim_buf_set_extmark(bufnr, NS, er, ec, {
      virt_text = lines[1] ~= "" and { { lines[1], "TabdDiffAdd" } } or nil,
      virt_text_pos = "inline",
      virt_lines = #virt_lines > 0 and virt_lines or nil,
      hl_mode = "combine",
      priority = 200,
    })
  elseif old_text ~= "" then
    vim.api.nvim_buf_set_extmark(bufnr, NS, er, ec, {
      virt_text = { { " [del]", "TabdDiffDelete" } },
      virt_text_pos = "inline",
      priority = 200,
    })
  end
end

---@param bufnr integer
---@param suggestion table
---@param encoding "utf-8"|"utf-16"|"utf-32"
local function render_jump_hint(bufnr, suggestion, encoding)
  local target_row = 0
  if suggestion.cursor_target then
    target_row = protocol.from_line_col(bufnr, suggestion.cursor_target, encoding)
  elseif suggestion.patches and suggestion.patches[1] then
    target_row = protocol.normalize_range(bufnr, suggestion.patches[1].range, encoding)
  end
  target_row = clamp_pos(bufnr, target_row, 0)

  local step_info = ""
  if type(suggestion.plan_ref) == "table" then
    local step_idx = suggestion.plan_ref[2] or suggestion.plan_ref.step_index
    local total = suggestion.plan_ref[3] or suggestion.plan_ref.total_steps
    if step_idx and total then
      step_info = string.format(" [%d/%d]", step_idx + 1, total)
    end
  end

  local hint = string.format("  >> Jump L%d%s (Tab)", target_row + 1, step_info)
  vim.api.nvim_buf_set_extmark(bufnr, NS, target_row, 0, {
    sign_text = ">>",
    sign_hl_group = "TabdJumpHint",
    virt_text = { { hint, "TabdJumpHint" } },
    virt_text_pos = "eol",
    priority = 210,
  })
end

---@param bufnr integer
---@param suggestion table
---@param encoding "utf-8"|"utf-16"|"utf-32"
local function render_safety_badges(bufnr, suggestion, encoding)
  local badges = M.safety_badge_texts(suggestion.safety_flags)
  if #badges == 0 then
    return
  end

  local target_row = 0
  if suggestion.patches and suggestion.patches[1] then
    target_row = protocol.normalize_range(bufnr, suggestion.patches[1].range, encoding)
  elseif suggestion.cursor_target then
    target_row = protocol.from_line_col(bufnr, suggestion.cursor_target, encoding)
  end
  target_row = clamp_pos(bufnr, target_row, 0)

  vim.api.nvim_buf_set_extmark(bufnr, NS, target_row, 0, {
    virt_text = { { "  " .. table.concat(badges, " "), "TabdSafetyWarning" } },
    virt_text_pos = "eol",
    priority = 220,
  })
end

---@param bufnr integer
---@param suggestion table
---@param client? vim.lsp.Client
local function draw_suggestion(bufnr, suggestion, client)
  if not vim.api.nvim_buf_is_valid(bufnr) then
    return
  end
  M.ensure_highlights()
  vim.api.nvim_buf_clear_namespace(bufnr, NS, 0, -1)

  local encoding = protocol.get_encoding(client)
  local presentation = suggestion.presentation or "GhostText"

  if presentation == "GhostText" and use_builtin_inline() then
    -- Built-in vim.lsp.inline_completion handles ghost text when enabled.
    render_safety_badges(bufnr, suggestion, encoding)
    return
  end

  if presentation == "Jump" and not suggestion._jumped then
    render_jump_hint(bufnr, suggestion, encoding)
    render_safety_badges(bufnr, suggestion, encoding)
    return
  end

  local patches = suggestion.patches or {}
  for _, patch in ipairs(patches) do
    if presentation == "GhostText" then
      render_ghost_patch(bufnr, patch, encoding)
    else
      render_diff_patch(bufnr, patch, encoding)
    end
  end

  render_safety_badges(bufnr, suggestion, encoding)
end

---@param bufnr integer
---@param suggestion table
---@param client? vim.lsp.Client
function M.on_suggestion(bufnr, suggestion, client)
  if not is_enabled() or not vim.api.nvim_buf_is_valid(bufnr) then
    return
  end

  local st = ensure_state(bufnr)
  st.gen = st.gen + 1
  local gen = st.gen
  st.suggestion = suggestion
  st.client = client

  vim.schedule(function()
    local cur = buf_state[bufnr]
    if not cur or cur.gen ~= gen or not vim.api.nvim_buf_is_valid(bufnr) then
      return
    end
    draw_suggestion(bufnr, suggestion, client)
    if suggestion.id ~= nil and client then
      protocol.report_outcome(client, "Shown", suggestion.id)
    end
  end)
end

---@param bufnr integer
---@param suggestion table
function M.rerender(bufnr, suggestion)
  local st = ensure_state(bufnr)
  st.gen = st.gen + 1
  local gen = st.gen
  st.suggestion = suggestion

  vim.schedule(function()
    local cur = buf_state[bufnr]
    if not cur or cur.gen ~= gen or not vim.api.nvim_buf_is_valid(bufnr) then
      return
    end
    draw_suggestion(bufnr, suggestion, cur.client)
  end)
end

---@param bufnr integer
---@param _reason? string
function M.clear(bufnr, _reason)
  local st = buf_state[bufnr]
  if st then
    st.gen = st.gen + 1
    st.suggestion = nil
  end
  if vim.api.nvim_buf_is_valid(bufnr) then
    vim.api.nvim_buf_clear_namespace(bufnr, NS, 0, -1)
  end
  M.close_preview_float()
end

---@param uri string
---@param reason? string
function M.clear_for_uri(uri, reason)
  local bufnr = protocol.find_buf_by_uri(uri)
  if bufnr then
    M.clear(bufnr, reason)
  end
end

---@param reason? string
function M.clear_all(reason)
  for bufnr, _ in pairs(buf_state) do
    M.clear(bufnr, reason)
  end
end

---@param bufnr? integer
---@return table|nil suggestion
---@return vim.lsp.Client|nil client
function M.get_active(bufnr)
  bufnr = bufnr or vim.api.nvim_get_current_buf()
  local st = buf_state[bufnr]
  if st and st.suggestion then
    return st.suggestion, st.client
  end
  return nil, nil
end

---@return integer|nil bufnr
---@return table|nil suggestion
---@return vim.lsp.Client|nil client
function M.get_any_active()
  local cur_buf = vim.api.nvim_get_current_buf()
  if buf_state[cur_buf] and buf_state[cur_buf].suggestion then
    return cur_buf, buf_state[cur_buf].suggestion, buf_state[cur_buf].client
  end
  for bufnr, st in pairs(buf_state) do
    if st.suggestion and vim.api.nvim_buf_is_valid(bufnr) then
      return bufnr, st.suggestion, st.client
    end
  end
  return nil, nil, nil
end

---@param bufnr integer
---@param fn function
local function run_internal_edit(bufnr, fn)
  local ok_sync, sync = pcall(require, "tabd.sync")
  if ok_sync and sync.with_internal_edit then
    sync.with_internal_edit(bufnr, fn)
  else
    fn()
  end
end

---@param bufnr integer
---@param patch table
---@param encoding "utf-8"|"utf-16"|"utf-32"
---@return integer end_row0
---@return integer end_byte_col
local function apply_single_patch(bufnr, patch, encoding)
  local sr, sc, er, ec = protocol.normalize_range(bufnr, patch.range, encoding)
  sr, sc = clamp_pos(bufnr, sr, sc)
  er, ec = clamp_pos(bufnr, er, ec)

  local new_lines = split_lines(patch.new_text or "")
  vim.api.nvim_buf_set_text(bufnr, sr, sc, er, ec, new_lines)

  if #new_lines == 1 then
    return sr, sc + #new_lines[1]
  end
  return sr + #new_lines - 1, #new_lines[#new_lines]
end

---@param bufnr integer
---@param suggestion table
---@param client? vim.lsp.Client
---@return boolean applied
function M.apply_suggestion(bufnr, suggestion, client)
  if not vim.api.nvim_buf_is_valid(bufnr) or type(suggestion) ~= "table" then
    return false
  end
  local patches = suggestion.patches or {}
  if #patches == 0 then
    return false
  end

  local encoding = protocol.get_encoding(client)
  -- Apply patches in reverse document order so earlier offsets stay valid.
  local ordered = {}
  for idx, p in ipairs(patches) do
    local sr, sc = protocol.normalize_range(bufnr, p.range, encoding)
    table.insert(ordered, { idx = idx, patch = p, sr = sr, sc = sc })
  end
  table.sort(ordered, function(a, b)
    if a.sr ~= b.sr then
      return a.sr > b.sr
    end
    if a.sc ~= b.sc then
      return a.sc > b.sc
    end
    return a.idx > b.idx
  end)

  local last_end_row, last_end_col
  run_internal_edit(bufnr, function()
    for _, item in ipairs(ordered) do
      local er, ec = apply_single_patch(bufnr, item.patch, encoding)
      if item.idx == #patches then
        last_end_row, last_end_col = er, ec
      end
    end
  end)

  M.clear(bufnr, "accepted")

  if vim.api.nvim_get_current_buf() == bufnr then
    if suggestion.cursor_target then
      local tr, tc = protocol.from_line_col(bufnr, suggestion.cursor_target, encoding)
      tr, tc = clamp_pos(bufnr, tr, tc)
      pcall(vim.api.nvim_win_set_cursor, 0, { tr + 1, tc })
    elseif last_end_row and last_end_col then
      last_end_row, last_end_col = clamp_pos(bufnr, last_end_row, last_end_col)
      pcall(vim.api.nvim_win_set_cursor, 0, { last_end_row + 1, last_end_col })
    end
  end

  return true
end

---@param text string
---@return string
local function next_word_segment(text)
  if text == "" then
    return ""
  end
  -- Match leading whitespace + word/identifier, or newline, or single punctuation run.
  local ws_word = text:match("^%s*[%w_]+")
  if ws_word and ws_word ~= "" then
    return ws_word
  end
  local nl = text:match("^\n")
  if nl then
    return nl
  end
  local ws_other = text:match("^%s*[^%s%w_]+")
  if ws_other and ws_other ~= "" then
    return ws_other
  end
  return text:sub(1, 1)
end

---@param bufnr integer
---@param suggestion table
---@param client? vim.lsp.Client
---@return integer accepted_chars
---@return boolean completed
function M.apply_word(bufnr, suggestion, client)
  if not vim.api.nvim_buf_is_valid(bufnr) or type(suggestion) ~= "table" then
    return 0, false
  end
  local patches = suggestion.patches or {}
  local patch = patches[1]
  if not patch then
    return 0, false
  end

  local encoding = protocol.get_encoding(client)
  local new_text = patch.new_text or ""
  local old_text = patch.old_text or ""
  local sr, sc, er, ec = protocol.normalize_range(bufnr, patch.range, encoding)
  sr, sc = clamp_pos(bufnr, sr, sc)
  er, ec = clamp_pos(bufnr, er, ec)

  -- Determine the insertable remainder after existing prefix if old_text is preserved.
  local insert_r, insert_c = sr, sc
  local rem = new_text
  if old_text ~= "" and vim.startswith(new_text, old_text) then
    insert_r, insert_c = er, ec
    rem = new_text:sub(#old_text + 1)
  elseif old_text ~= "" then
    -- Replacing differing text: fall back to full patch apply on word-accept.
    local ok = M.apply_suggestion(bufnr, suggestion, client)
    return ok and #new_text or 0, ok
  end

  if rem == "" then
    M.clear(bufnr, "accepted")
    return 0, true
  end

  local seg = nil
  if type(patch.word_segments) == "table" and #patch.word_segments > 0 then
    seg = table.remove(patch.word_segments, 1)
    if seg and not vim.startswith(rem, seg) then
      seg = nil
    end
  end
  if not seg or seg == "" then
    seg = next_word_segment(rem)
  end

  local seg_lines = split_lines(seg)
  local after_r, after_c
  run_internal_edit(bufnr, function()
    vim.api.nvim_buf_set_text(bufnr, insert_r, insert_c, insert_r, insert_c, seg_lines)
    if #seg_lines == 1 then
      after_r, after_c = insert_r, insert_c + #seg_lines[1]
    else
      after_r, after_c = insert_r + #seg_lines - 1, #seg_lines[#seg_lines]
    end
  end)

  if vim.api.nvim_get_current_buf() == bufnr and after_r and after_c then
    pcall(vim.api.nvim_win_set_cursor, 0, { after_r + 1, after_c })
  end

  local rest = rem:sub(#seg + 1)
  if rest == "" then
    table.remove(patches, 1)
    if #patches == 0 then
      M.clear(bufnr, "accepted")
      return #seg, true
    end
  else
    local new_pos = protocol.to_line_col(bufnr, after_r, after_c, encoding)
    patch.old_text = ""
    patch.new_text = rest
    patch.range = { start = new_pos, ["end"] = new_pos }
  end

  M.rerender(bufnr, suggestion)
  return #seg, false
end

---@param bufnr integer
function M.drop_buffer(bufnr)
  M.clear(bufnr, "detach")
  buf_state[bufnr] = nil
end

return M
