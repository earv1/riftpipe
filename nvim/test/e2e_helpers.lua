-- Test-only helpers loaded into each headless nvim the e2e orchestrator
-- (nvim/test/e2e.lua) drives over RPC: `RPT.<fn>(...)` via nvim_exec_lua.
RPT = {}
local api = vim.api
local busy = 0

local function bridge()
  return _G.riftpipe and _G.riftpipe.bridge
end
local function utf8_chars(s)
  local out = {}
  for ch in s:gmatch("[%z\1-\127\194-\244][\128-\191]*") do
    out[#out + 1] = ch
  end
  return out
end

function RPT.mode()
  local b = bridge()
  return b and b.mode or "none"
end
function RPT.text()
  return table.concat(api.nvim_buf_get_lines(0, 0, -1, false), "\n")
end
function RPT.busy()
  return busy > 0
end
function RPT.stats()
  local b = bridge()
  return { desyncs = b.desyncs, stale = b.stale, sent = b.sent, applied = b.applied, shadow_ok = b:text() == RPT.text() }
end
function RPT.keys(keys)
  api.nvim_input(keys)
  return true
end

-- Type `text` one character every `interval_ms`, after `start_keys` (e.g.
-- "1GA" = append to line 1, "Go" = open a new last line), then <Esc>. Real
-- keystrokes through the input queue, so job output interleaves with typing.
function RPT.burst(start_keys, text, interval_ms)
  local chars = utf8_chars(text)
  busy = busy + 1
  api.nvim_input(start_keys)
  local i = 0
  local t = vim.uv.new_timer()
  t:start(interval_ms, interval_ms, vim.schedule_wrap(function()
    i = i + 1
    if i > #chars then
      if not t:is_closing() then
        t:stop()
        t:close()
        api.nvim_input("<Esc>")
        vim.defer_fn(function()
          busy = busy - 1
        end, 50)
      end
      return
    end
    local ch = chars[i]
    if ch == "<" then
      ch = "<lt>"
    elseif ch == "\n" then
      ch = "<CR>"
    end
    api.nvim_input(ch)
  end))
  return true
end

-- Delete the first occurrence of `needle` with an API edit (a local change).
function RPT.delete_first(needle)
  for r, line in ipairs(api.nvim_buf_get_lines(0, 0, -1, false)) do
    local s = line:find(needle, 1, true)
    if s then
      api.nvim_buf_set_text(0, r - 1, s - 1, r - 1, s - 1 + #needle, { "" })
      return true
    end
  end
  return false
end

-- The (UTF-8) character under the cursor of the current window.
function RPT.char_under_cursor()
  local c = api.nvim_win_get_cursor(0)
  local line = api.nvim_buf_get_lines(0, c[1] - 1, c[1], false)[1] or ""
  return line:sub(c[2] + 1):match("^[%z\1-\127\194-\244][\128-\191]*") or ""
end

-- `n` random local API edits (seeded, deterministic per seed), one every
-- `interval_ms`: inserts of multibyte/combining/newline tokens and short deletes.
function RPT.random_edits(seed, n, interval_ms)
  local state = seed
  local function rand(k)
    state = (state * 16807) % 2147483647
    return state % k
  end
  local tokens = { "a", "é", "😀", "e\u{301}", "\n", "xy", "漢" }
  busy = busy + 1
  local done = 0
  local t = vim.uv.new_timer()
  t:start(interval_ms, interval_ms, vim.schedule_wrap(function()
    if done >= n then
      if not t:is_closing() then
        t:stop()
        t:close()
        vim.defer_fn(function()
          busy = busy - 1
        end, 50)
      end
      return
    end
    done = done + 1
    local lines = api.nvim_buf_get_lines(0, 0, -1, false)
    local r = rand(#lines)
    local line = lines[r + 1]
    local nc = vim.fn.strchars(line)
    local c = rand(nc + 1)
    local bc = vim.fn.byteidxcomp(line, c)
    if rand(3) == 0 and nc > 0 then
      local c2 = math.min(nc, c + 1 + rand(3))
      if c2 > c then
        api.nvim_buf_set_text(0, r, bc, r, vim.fn.byteidxcomp(line, c2), { "" })
      elseif r + 1 < #lines then
        api.nvim_buf_set_text(0, r, #line, r + 1, 0, { "" }) -- join with next line
      end
    else
      local tok = tokens[rand(#tokens) + 1]
      api.nvim_buf_set_text(0, r, bc, r, bc, vim.split(tok, "\n", { plain = true }))
    end
  end))
  return true
end

function RPT.quit()
  vim.defer_fn(function()
    vim.cmd("qa!")
  end, 20)
  return true
end
