-- riftpipe neovim bridge (session-local; no install).
--
-- Load per-invocation:
--   RIFTPIPE_BIN=/path/to/riftpipe \
--   RIFTPIPE_ARGS="pipe share /path/file --pipe" \
--   nvim -c 'luafile /path/to/nvim/riftpipe.lua' /path/file
--
-- Spawns `riftpipe ... --pipe` and bridges the CURRENT buffer to its stdio
-- (DESIGN.md §15). Two modes:
--   * v2 (default; Phase 2): the job gets RIFTPIPE_PIPE_PROTO=2 and answers
--     {"op":"hello","proto":2}. Local changes are tracked with
--     nvim_buf_attach on_bytes (row bounds only) and sent as minimal
--     insert/delete ops in CHAR coordinates (Unicode scalar values over the
--     lines joined by "\n", no trailing newline), each stamped with
--     `ack` = seq of the last remote batch applied. Remote changes arrive as
--     {"op":"batch","seq","lseq","ops"}; a batch is applied (nvim_buf_set_text,
--     cursor kept on its character via extmarks) only if `lseq` equals the
--     number of local ops we have sent — otherwise it predates our latest edit
--     and the core re-sends a corrected one. This closes the §16 snapshot race.
--   * snapshot (Phase 1 fallback): RIFTPIPE_MODE=snapshot, or no hello within
--     HELLO_TIMEOUT_MS, or a non-hello first line (an older riftpipe). Every
--     change sends the whole buffer as {"op":"snapshot","text":...}. A hello
--     arriving (as the first line) after the timeout still upgrades to v2.
--
-- The file on disk is only read at startup; sync is buffer<->pipe.
-- Tests: nvim --headless -u NONE -l nvim/test/unit.lua (and test/e2e.lua).
local M = {}
M.PROTO = 2
-- Generous: `riftpipe pipe share` waits up to ~5 s to get online before its pipe
-- loop (and hello) starts. Edits made meanwhile are not lost — they ride the
-- initial snapshot. An older riftpipe is detected sooner by its first line.
M.HELLO_TIMEOUT_MS = 15000

local api = vim.api

function M.nchars(s)
  return vim.fn.strchars(s)
end

local function is_cont(b)
  return b ~= nil and b >= 0x80 and b <= 0xBF
end

-- Byte lengths (p, s) of the common prefix/suffix of `old` and `new`, backed
-- off so both cut points fall on UTF-8 character boundaries.
function M.trim(old, new)
  local lo, ln = #old, #new
  local m = math.min(lo, ln)
  local p = 0
  while p < m and old:byte(p + 1) == new:byte(p + 1) do
    p = p + 1
  end
  while p > 0 and (is_cont(old:byte(p + 1)) or is_cont(new:byte(p + 1))) do
    p = p - 1
  end
  local s = 0
  while s < m - p and old:byte(lo - s) == new:byte(ln - s) do
    s = s + 1
  end
  while s > 0 and is_cont(old:byte(lo - s + 1)) do
    s = s - 1
  end
  return p, s
end

local Bridge = {}
Bridge.__index = Bridge

function M.new(buf, transport, opts)
  opts = opts or {}
  local self = setmetatable({
    buf = buf,
    transport = transport,
    mode = (opts.mode == "snapshot") and "snapshot" or nil,
    sent = 0,
    applied = 0,
    desyncs = 0,
    stale = 0,
    applying = false,
    win = nil,
    flush_scheduled = false,
    S = {},
    CC = {},
    ns = api.nvim_create_namespace("riftpipe_cursor"),
  }, Bridge)
  self:reset_shadow()
  return self
end

function Bridge:reset_shadow()
  self.S = api.nvim_buf_get_lines(self.buf, 0, -1, false)
  self.CC = {}
  for i, l in ipairs(self.S) do
    self.CC[i] = M.nchars(l)
  end
  self.win = nil
end

function Bridge:text()
  return table.concat(self.S, "\n")
end

function Bridge:send(msg)
  self.transport.send(vim.json.encode(msg))
end

function Bridge:send_snapshot(with_ack)
  self:reset_shadow()
  local msg = { op = "snapshot", text = self:text() }
  -- Until a late hello is ruled out, fallback snapshots carry ack 0 (no batch
  -- applied — true, none precedes hello): a v2 core then anchors them at our
  -- last edit, not at batches still in flight. v1 cores ignore `ack`.
  if with_ack or self.awaiting_hello then
    msg.ack = self.applied
  end
  -- Counted even in snapshot mode: a v2 core counts every line toward lseq,
  -- which matters if a late hello upgrades the hello-timeout fallback.
  self.sent = self.sent + 1
  self:send(msg)
end

-- on_bytes coordinates are only used to bound the changed ROWS: `head` = the
-- first touched row, `tail` = untouched rows at the end (a distance from the
-- end is stable under later edits above it). Text is read once, at flush, so
-- multi-event commands (undo, :s, J) whose in-callback buffer state is not
-- per-event are handled correctly.
function Bridge:on_bytes(sr, oer, ner)
  if self.applying then
    return
  end
  local w = self.win
  if w == nil then
    w = { head = sr, tail = math.huge, count = #self.S }
    self.win = w
  end
  w.head = math.min(w.head, sr)
  w.count = w.count - oer + ner
  w.tail = math.min(w.tail, math.max(w.count - (sr + ner + 1), 0))
  self:schedule_flush()
end

function Bridge:on_reload()
  self.win = { head = 0, tail = 0, count = 0 }
  self:schedule_flush()
end

function Bridge:schedule_flush()
  if self.flush_scheduled then
    return
  end
  self.flush_scheduled = true
  vim.schedule(function()
    self.flush_scheduled = false
    self:flush()
  end)
end

-- Replace shadow rows S[first..last] (1-based, inclusive; last = first-1 means
-- a pure insert) with `rows`, keeping the per-row char counts CC in step.
function Bridge:splice(first, last, rows)
  local S, CC = self.S, self.CC
  local n_old = last - first + 1
  local n_new = #rows
  local delta = n_new - n_old
  if delta ~= 0 then
    local len = #S
    table.move(S, last + 1, len, last + 1 + delta)
    table.move(CC, last + 1, len, last + 1 + delta)
    if delta < 0 then
      for i = len + delta + 1, len do
        S[i] = nil
        CC[i] = nil
      end
    end
  end
  for i = 1, n_new do
    S[first + i - 1] = rows[i]
    CC[first + i - 1] = M.nchars(rows[i])
  end
end

-- Turn the pending changed-row window into ops: diff shadow vs buffer over the
-- window (widened by one untouched row so a joined/split newline is inside
-- it), trim the common prefix/suffix -> at most one delete + one insert.
function Bridge:flush()
  if self.win == nil then
    return
  end
  if self.mode == nil then
    return -- handshake pending: the initial snapshot will carry these edits
  end
  if self.mode == "snapshot" then
    self:send_snapshot(false)
    return
  end
  local S = self.S
  local N = api.nvim_buf_get_lines(self.buf, 0, -1, false)
  local h, t = self.win.head, self.win.tail
  self.win = nil
  if h + t > math.min(#S, #N) then
    h, t = 0, 0
  end
  if h > 0 then
    h = h - 1
  elseif t > 0 then
    t = t - 1
  end
  local base = 0
  for i = 1, h do
    base = base + self.CC[i] + 1
  end
  local old = table.concat(S, "\n", h + 1, #S - t)
  local new = table.concat(N, "\n", h + 1, #N - t)
  local rows = {}
  for i = h + 1, #N - t do
    rows[#rows + 1] = N[i]
  end
  self:splice(h + 1, #S - t, rows)
  if old == new then
    return
  end
  local p, s = M.trim(old, new)
  local pos = base + M.nchars(old:sub(1, p))
  local del = M.nchars(old:sub(p + 1, #old - s))
  local ins = new:sub(p + 1, #new - s)
  if del > 0 then
    self.sent = self.sent + 1
    self:send({ op = "delete", pos = pos, len = del, ack = self.applied })
  end
  if ins ~= "" then
    self.sent = self.sent + 1
    self:send({ op = "insert", pos = pos, text = ins, ack = self.applied })
  end
end

-- Char offset into the doc -> (0-based row, byte col) using the shadow; nil
-- if past the end.
function Bridge:rowcol(pos)
  local rem = pos
  for i = 1, #self.S do
    if rem <= self.CC[i] then
      return i - 1, vim.fn.byteidxcomp(self.S[i], rem)
    end
    rem = rem - self.CC[i] - 1
  end
  return nil
end

-- nvim_buf_set_text + the identical edit on the shadow.
function Bridge:set_text(r1, c1, r2, c2, lines)
  api.nvim_buf_set_text(self.buf, r1, c1, r2, c2, lines)
  local first = self.S[r1 + 1]:sub(1, c1)
  local last = self.S[r2 + 1]:sub(c2 + 1)
  local rows = {}
  for i, l in ipairs(lines) do
    rows[i] = l
  end
  rows[1] = first .. rows[1]
  rows[#rows] = rows[#rows] .. last
  self:splice(r1 + 1, r2 + 1, rows)
end

function Bridge:apply_one(op)
  if op.op == "insert" then
    local r, c = self:rowcol(op.pos)
    assert(r, "insert out of range")
    self:set_text(r, c, r, c, vim.split(op.text, "\n", { plain = true }))
  elseif op.op == "delete" then
    local r1, c1 = self:rowcol(op.pos)
    local r2, c2 = self:rowcol(op.pos + op.len)
    assert(r1 and r2, "delete out of range")
    self:set_text(r1, c1, r2, c2, { "" })
  elseif op.op == "snapshot" then
    api.nvim_buf_set_lines(self.buf, 0, -1, false, vim.split(op.text, "\n", { plain = true }))
    self:reset_shadow()
  end
end

-- Apply remote ops in order without echoing them back (on_bytes ignores
-- changes while `applying`) and keep every window's cursor on its character
-- (an extmark per window rides the edits; right gravity = follows the char).
function Bridge:apply_ops(ops)
  local marks = {}
  for _, w in ipairs(vim.fn.win_findbuf(self.buf)) do
    local c = api.nvim_win_get_cursor(w)
    marks[w] = api.nvim_buf_set_extmark(self.buf, self.ns, c[1] - 1, c[2], { right_gravity = true })
  end
  self.applying = true
  local ok, err = pcall(function()
    for _, op in ipairs(ops) do
      self:apply_one(op)
    end
  end)
  self.applying = false
  for w, id in pairs(marks) do
    local m = api.nvim_buf_get_extmark_by_id(self.buf, self.ns, id, {})
    if m[1] and api.nvim_win_is_valid(w) then
      pcall(api.nvim_win_set_cursor, w, { m[1] + 1, m[2] })
    end
    api.nvim_buf_del_extmark(self.buf, self.ns, id)
  end
  return ok, err
end

function Bridge:start_v2()
  self.mode = "v2"
  self:send_snapshot(true)
end

-- `awaiting_hello`: fell back on the hello timeout, so a v2 core that got
-- online late may still send hello as its first line (see receive).
function Bridge:fallback(awaiting_hello)
  self.mode = "snapshot"
  self.awaiting_hello = awaiting_hello or false
  self:send_snapshot(false)
end

function Bridge:receive(line)
  local ok, msg = pcall(vim.json.decode, line)
  if not ok or type(msg) ~= "table" or type(msg.op) ~= "string" then
    return
  end
  if self.mode == nil then
    if msg.op == "hello" and (tonumber(msg.proto) or 0) >= M.PROTO then
      self:start_v2()
      return
    end
    self:fallback()
  end
  if self.awaiting_hello then
    -- First core line after the hello-timeout fallback. A hello upgrades to v2:
    -- every fallback snapshot was counted in `sent`, and no batch precedes
    -- hello, so `sent` matches the core's lseq and ack 0 is exact.
    self.awaiting_hello = false
    if msg.op == "hello" and (tonumber(msg.proto) or 0) >= M.PROTO then
      self:start_v2()
      return
    end
  end
  if msg.op == "hello" then
    return
  end
  if self.mode == "snapshot" then
    -- A pending (unflushed) local edit is in the buffer but not the shadow:
    -- reload the shadow so positions map onto the live text, and keep the
    -- pending window so the scheduled flush still sends that edit.
    local ops = msg.op == "batch" and msg.ops or { msg }
    local w = self.win
    if w then
      self:reset_shadow()
    end
    local ok2 = self:apply_ops(ops)
    if not ok2 then
      self:reset_shadow()
    end
    self.win = w
    return
  end
  if msg.op ~= "batch" then
    return
  end
  self:flush()
  if msg.lseq ~= self.sent then
    self.stale = self.stale + 1 -- made before our latest edit; the core re-sends
    return
  end
  local prev = self:text()
  local ok3, err = self:apply_ops(msg.ops)
  if ok3 then
    self.applied = msg.seq
    return
  end
  -- Roll the partial batch back and resync from the last batch fully applied:
  -- the core diffs this snapshot against that version (a no-op) and re-sends
  -- everything since as a correction computed from exact texts. Acking the
  -- failed batch instead would revert its unapplied part for every peer.
  self.desyncs = self.desyncs + 1
  vim.notify("riftpipe: bridge desync (" .. tostring(err) .. ") — resyncing", vim.log.levels.WARN)
  self:apply_ops({ { op = "snapshot", text = prev } })
  self:send_snapshot(true)
end

function M.attach(buf, transport, opts)
  local b = M.new(buf, transport, opts)
  api.nvim_buf_attach(buf, false, {
    on_bytes = function(_, _, _, sr, _, _, oer, _, _, ner)
      b:on_bytes(sr, oer, ner)
    end,
    on_reload = function()
      b:on_reload()
    end,
  })
  if b.mode == nil then
    vim.defer_fn(function()
      if b.mode == nil then
        b:fallback(true)
      end
    end, M.HELLO_TIMEOUT_MS)
  else
    b:send_snapshot(false)
  end
  return b
end

function M.start()
  local buf = api.nvim_get_current_buf()
  local bin = vim.env.RIFTPIPE_BIN or "riftpipe"
  local cmd = { bin }
  for a in string.gmatch(vim.env.RIFTPIPE_ARGS or "", "%S+") do
    table.insert(cmd, a)
  end
  if vim.fn.executable(bin) == 0 then
    vim.notify("riftpipe: `" .. bin .. "` not found (set RIFTPIPE_BIN)", vim.log.levels.ERROR)
    return
  end
  local mode = (vim.env.RIFTPIPE_MODE == "snapshot") and "snapshot" or nil
  local b -- assigned right after jobstart; callbacks only run on a later loop tick
  local acc = ""
  local job = vim.fn.jobstart(cmd, {
    env = { RIFTPIPE_PIPE_PROTO = mode == "snapshot" and "1" or tostring(M.PROTO) },
    on_stdout = function(_, data)
      if not data then
        return
      end
      acc = acc .. table.concat(data, "\n")
      while true do
        local nl = acc:find("\n", 1, true)
        if not nl then
          break
        end
        local line = acc:sub(1, nl - 1)
        acc = acc:sub(nl + 1)
        if #line > 0 and b then
          b:receive(line)
        end
      end
    end,
    on_stderr = function() end,
    on_exit = function()
      vim.schedule(function()
        vim.notify("riftpipe: sync process exited", vim.log.levels.WARN)
      end)
    end,
  })
  if job <= 0 then
    vim.notify("riftpipe: failed to start `" .. bin .. "`", vim.log.levels.ERROR)
    return
  end
  b = M.attach(buf, {
    send = function(line)
      vim.fn.chansend(job, line .. "\n")
    end,
  }, { mode = mode })
  M.bridge = b
  vim.notify("riftpipe: bridge attached", vim.log.levels.INFO)
end

_G.riftpipe = M
if not vim.g.riftpipe_no_autostart then
  M.start()
end
return M
