--- Status tracking and statusline component helper for Tabd.
local M = {}

---@class TabdStatusSnapshot
---@field tier? string
---@field backend_id? string
---@field active_backend? string
---@field latency_p50_ms? number
---@field latency_p90_ms? number
---@field cache_hit_rate? number
---@field quota_used? number
---@field quota_limit? number
---@field quota_label? string
---@field consent_state? string
---@field mode? string

---@type TabdStatusSnapshot
local latest_snapshot = {}

---@param snapshot? table
function M.on_status_update(snapshot)
  if type(snapshot) ~= "table" then
    return
  end
  latest_snapshot = vim.tbl_extend("force", latest_snapshot, snapshot)
end

---@return TabdStatusSnapshot
function M.get_snapshot()
  return vim.deepcopy(latest_snapshot)
end

---@param rate? number
---@return string|nil
local function format_cache_rate(rate)
  if type(rate) ~= "number" then
    return nil
  end
  -- Accept either 0..1 ratio or 0..100 percentage.
  local pct = rate <= 1.0 and (rate * 100.0) or rate
  return string.format("%.0f%%", pct)
end

---@param snap TabdStatusSnapshot
---@return string|nil
local function format_quota(snap)
  if type(snap.quota_label) == "string" and snap.quota_label ~= "" then
    return snap.quota_label
  end
  if type(snap.quota_used) == "number" then
    if type(snap.quota_limit) == "number" and snap.quota_limit > 0 then
      return string.format("%d/%d", snap.quota_used, snap.quota_limit)
    end
    return string.format("%d", snap.quota_used)
  end
  return nil
end

---@return string|nil
local function format_plan_progress()
  local ok, plan_mod = pcall(require, "tabd.plan")
  if not ok or not plan_mod.get_progress then
    return nil
  end
  local done, total = plan_mod.get_progress()
  if total and total > 0 then
    return string.format("Plan %d/%d", done, total)
  end
  return nil
end

---@return table
function M.get_parts()
  local attached = false
  local enabled = true
  local ok_tabd, tabd = pcall(require, "tabd")
  if ok_tabd then
    if tabd.get_client then
      attached = tabd.get_client(vim.api.nvim_get_current_buf()) ~= nil
    end
    if tabd.is_enabled then
      enabled = tabd.is_enabled()
    end
  end

  local snap = latest_snapshot
  return {
    attached = attached,
    enabled = enabled,
    tier = snap.tier,
    backend = snap.backend_id or snap.active_backend,
    cache_rate = format_cache_rate(snap.cache_hit_rate),
    quota = format_quota(snap),
    plan_progress = format_plan_progress(),
    latency_p50_ms = snap.latency_p50_ms,
    latency_p90_ms = snap.latency_p90_ms,
    consent_state = snap.consent_state,
  }
end

---@param opts? { prefix?: string, separator?: string, show_when_inactive?: boolean }
---@return string
function M.component(opts)
  opts = opts or {}
  local parts = M.get_parts()
  if not parts.attached and not opts.show_when_inactive then
    return ""
  end

  local prefix = opts.prefix or "Tabd"
  local sep = opts.separator or " "

  if not parts.enabled then
    return prefix .. "[paused]"
  end

  local items = {}
  if parts.tier and parts.tier ~= "" then
    table.insert(items, parts.tier)
  end
  if parts.cache_rate then
    table.insert(items, "cache:" .. parts.cache_rate)
  end
  if parts.quota then
    table.insert(items, "quota:" .. parts.quota)
  end
  if parts.plan_progress then
    table.insert(items, parts.plan_progress)
  end

  if #items == 0 then
    return parts.attached and (prefix .. "[ready]") or prefix
  end
  return string.format("%s[%s]", prefix, table.concat(items, sep))
end

---@return string[]
function M.format_lines()
  local parts = M.get_parts()
  local snap = latest_snapshot
  local lines = {
    "Tabd Status",
    "-----------",
    "Attached:      " .. tostring(parts.attached),
    "Enabled:       " .. tostring(parts.enabled),
    "Tier:          " .. tostring(parts.tier or "n/a"),
    "Backend:       " .. tostring(parts.backend or "n/a"),
    "Cache hit:     " .. tostring(parts.cache_rate or "n/a"),
    "Quota:         " .. tostring(parts.quota or "n/a"),
    "Consent:       " .. tostring(parts.consent_state or "n/a"),
    string.format(
      "Latency p50/90: %s / %s ms",
      snap.latency_p50_ms and tostring(snap.latency_p50_ms) or "n/a",
      snap.latency_p90_ms and tostring(snap.latency_p90_ms) or "n/a"
    ),
    "Plan progress: " .. tostring(parts.plan_progress or "none"),
  }
  return lines
end

---@param client? vim.lsp.Client
function M.show_status(client)
  local function display()
    vim.notify(table.concat(M.format_lines(), "\n"), vim.log.levels.INFO, { title = "Tabd Status" })
  end

  if not client then
    display()
    return
  end

  local protocol = require("tabd.protocol")
  local ok = protocol.request_status(client, {}, function(err, result)
    vim.schedule(function()
      if not err and type(result) == "table" then
        M.on_status_update(result)
      end
      display()
    end)
  end)
  if not ok then
    display()
  end
end

return M
