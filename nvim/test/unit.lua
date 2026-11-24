-- Bridge unit tests — no riftpipe binary needed (an in-memory transport stands
-- in for the core). Run from the repo root:
--   nvim --headless -u NONE -l nvim/test/unit.lua
vim.g.riftpipe_no_autostart = true
local M = dofile("nvim/riftpipe.lua")
local api = vim.api
local passed, failed = 0, 0
local function test(name, fn)
  local ok, err = pcall(fn)
  if ok then passed = passed + 1 else failed = failed + 1; print("FAIL " .. name .. ": " .. tostring(err)) end
end
local function eq(a, b, what) if a ~= b then error((what or "") .. " expected " .. vim.inspect(b) .. " got " .. vim.inspect(a), 2) end end
local function buftext(buf) return table.concat(api.nvim_buf_get_lines(buf, 0, -1, false), "\n") end
local function charsub(s, i, n) if n then return vim.fn.strcharpart(s, i, n) end return vim.fn.strcharpart(s, i) end
local function apply_ref(doc, op)
  if op.op == "insert" then return charsub(doc, 0, op.pos) .. op.text .. charsub(doc, op.pos)
  elseif op.op == "delete" then return charsub(doc, 0, op.pos) .. charsub(doc, op.pos + op.len)
  elseif op.op == "snapshot" then return op.text end
end
-- fresh buffer + v2 bridge (handshake done). Returns buf, bridge, outbox
local function setup(lines, opts)
  local buf = api.nvim_create_buf(true, false)
  api.nvim_set_current_buf(buf)
  api.nvim_buf_set_lines(buf, 0, -1, false, lines)
  local out = {}
  local b = M.attach(buf, { send = function(l) table.insert(out, vim.json.decode(l)) end }, opts)
  if not (opts and opts.mode) then b:receive('{"op":"hello","proto":2}') end
  return buf, b, out
end
local function batch(b, seq, ops) return vim.json.encode({ op = "batch", seq = seq, lseq = b.sent, ops = ops }) end

test("trim keeps utf8 boundaries", function()
  local p, s = M.trim("é", "è"); eq(p, 0); eq(s, 0)
  p, s = M.trim("a😀b", "a😁b"); eq(p, 1); eq(s, 1)
  p, s = M.trim("aaa", "aaaa"); eq(p + s, 3)
  eq(M.nchars("é😀e\u{301}"), 4)
end)

test("handshake sends initial snapshot with ack 0", function()
  local _, b, out = setup({ "seed", "line" })
  eq(b.mode, "v2"); eq(#out, 1); eq(out[1].op, "snapshot"); eq(out[1].text, "seed\nline"); eq(out[1].ack, 0); eq(b.sent, 1)
end)

test("local edits map to minimal char ops", function()
  local buf, b, out = setup({ "a", "b" })
  local doc = out[1].text
  local cmds = { "normal! Gdd", "normal! ggox", "normal! ggJ", "normal! ihé😀", "normal! u", "normal! u", "normal! \18",
    "normal! yyp", "normal! ggdG", "normal! iline1\rline2\rline3", "normal! ggVGJ", "%s/e/É/g", "normal! 0x", "normal! $x",
    "normal! oe\204\129x", "normal! ggO", "normal! ggdd", "normal! Gp", "normal! ggP", "normal! gg0\22jjIX\27", "normal! ggd2j",
    "normal! ggyGP", "%d", "normal! ia\rb\rc", "normal! ggjdd", "normal! G$a\r", "normal! u", "normal! ggVG>",
    "1,2sort", "normal! ggguG", "normal! ggg~G", "normal! 3u" }
  for _, c in ipairs(cmds) do
    local n0 = #out
    pcall(vim.cmd, c)
    b:flush()
    for i = n0 + 1, #out do doc = apply_ref(doc, out[i]); eq(out[i].ack, 0, "ack") end
    eq(doc, buftext(buf), "after " .. c)
    eq(b:text(), buftext(buf), "shadow after " .. c)
    assert(#out - n0 <= 2, "at most delete+insert per flush")
  end
end)

test("remote batch applies, keeps cursor on its char, no echo", function()
  local buf, b, out = setup({ "héllo", "wörld" })
  api.nvim_win_set_cursor(0, { 2, 3 }) -- on 'r'
  local n0 = #out
  b:receive(batch(b, 1, { { op = "insert", pos = 8, text = "XY" }, { op = "insert", pos = 0, text = "A\nB" }, { op = "delete", pos = 1, len = 3 } }))
  eq(buftext(buf), "Aéllo\nwöXYrld"); eq(b:text(), buftext(buf)); eq(b.applied, 1)
  local c = api.nvim_win_get_cursor(0)
  eq(api.nvim_buf_get_lines(buf, c[1] - 1, c[1], false)[1]:sub(c[2] + 1, c[2] + 1), "r")
  b:flush(); vim.wait(10)
  eq(#out, n0, "no echo")
end)

test("stale batch is discarded after flushing pending local edit", function()
  local buf, b, out = setup({ "abc" })
  local stale_lseq = b.sent
  api.nvim_buf_set_text(buf, 0, 3, 0, 3, { "X" }) -- local edit, not flushed yet
  b:receive(vim.json.encode({ op = "batch", seq = 1, lseq = stale_lseq, ops = { { op = "insert", pos = 0, text = "R" } } }))
  eq(buftext(buf), "abcX"); eq(b.applied, 0); eq(b.stale, 1); eq(out[#out].op, "insert"); eq(out[#out].pos, 3); eq(out[#out].ack, 0)
  -- the core's correction batch (lseq == sent) applies
  b:receive(batch(b, 2, { { op = "insert", pos = 0, text = "R" } }))
  eq(buftext(buf), "RabcX"); eq(b.applied, 2)
  api.nvim_buf_set_text(buf, 0, 0, 0, 0, { "L" }); b:flush()
  eq(out[#out].ack, 2)
end)

test("multibyte positions", function()
  local buf, b = setup({ "aé😀b" })
  b:receive(batch(b, 1, { { op = "insert", pos = 3, text = "X" } }))
  eq(buftext(buf), "aé😀Xb")
  b:receive(batch(b, 2, { { op = "delete", pos = 2, len = 1 } }))
  eq(buftext(buf), "aéXb")
end)

test("out-of-range batch: desync -> roll back, snapshot acked at the last good batch", function()
  local buf, b, out = setup({ "ab" })
  b:receive(batch(b, 1, { { op = "insert", pos = 0, text = "Q" } }))
  eq(buftext(buf), "Qab"); eq(b.applied, 1)
  -- the first op applies, the second fails: the partial batch must not stick
  b:receive(batch(b, 2, { { op = "insert", pos = 0, text = "R" }, { op = "delete", pos = 1, len = 50 } }))
  eq(b.desyncs, 1); eq(buftext(buf), "Qab", "rolled back"); eq(b:text(), buftext(buf)); eq(b.applied, 1)
  eq(out[#out].op, "snapshot"); eq(out[#out].text, "Qab"); eq(out[#out].ack, 1, "acks the last fully applied batch")
  -- the core's correction (lseq == sent) applies
  b:receive(batch(b, 3, { { op = "insert", pos = 0, text = "R" } }))
  eq(buftext(buf), "RQab"); eq(b.applied, 3)
end)

test("legacy line before hello -> snapshot fallback", function()
  local buf = api.nvim_create_buf(true, false)
  api.nvim_buf_set_lines(buf, 0, -1, false, { "q" })
  local out = {}
  local b = M.attach(buf, { send = function(l) table.insert(out, vim.json.decode(l)) end })
  b:receive('{"op":"insert","pos":0,"text":"x"}')
  eq(b.mode, "snapshot"); eq(out[1].op, "snapshot"); eq(out[1].ack, nil); eq(buftext(buf), "xq")
  api.nvim_buf_set_text(buf, 0, 2, 0, 2, { "!" }); b:flush()
  eq(out[#out].op, "snapshot"); eq(out[#out].text, "xq!")
end)

test("hello timeout -> fallback", function()
  M.HELLO_TIMEOUT_MS = 30
  local buf = api.nvim_create_buf(true, false)
  local out = {}
  local b = M.attach(buf, { send = function(l) table.insert(out, vim.json.decode(l)) end })
  vim.wait(500, function() return b.mode ~= nil end)
  eq(b.mode, "snapshot"); eq(out[1].op, "snapshot")
  M.HELLO_TIMEOUT_MS = 15000
end)

test("hello after the timeout fallback upgrades to v2", function()
  M.HELLO_TIMEOUT_MS = 30
  local buf = api.nvim_create_buf(true, false)
  api.nvim_buf_set_lines(buf, 0, -1, false, { "s" })
  local out = {}
  local b = M.attach(buf, { send = function(l) table.insert(out, vim.json.decode(l)) end })
  vim.wait(500, function() return b.mode ~= nil end)
  M.HELLO_TIMEOUT_MS = 15000
  eq(b.mode, "snapshot")
  api.nvim_buf_set_text(buf, 0, 1, 0, 1, { "t" }); b:flush()
  eq(out[#out].text, "st"); eq(out[#out].ack, 0, "fallback snapshot anchored at our last edit")
  -- a v2 core that got online late: hello is still its first line
  b:receive('{"op":"hello","proto":2}')
  eq(b.mode, "v2"); eq(out[#out].op, "snapshot"); eq(out[#out].ack, 0)
  eq(b.sent, #out, "every fallback snapshot counted toward lseq")
  b:receive(batch(b, 1, { { op = "insert", pos = 0, text = "R" } }))
  eq(buftext(buf), "Rst"); eq(b.applied, 1)
end)

test("snapshot fallback after a legacy first line never upgrades", function()
  local buf = api.nvim_create_buf(true, false)
  local out = {}
  local b = M.attach(buf, { send = function(l) table.insert(out, vim.json.decode(l)) end })
  b:receive('{"op":"insert","pos":0,"text":"x"}')
  b:receive('{"op":"hello","proto":2}')
  eq(b.mode, "snapshot")
end)

test("snapshot mode sends whole buffer, no ack", function()
  local buf, b, out = setup({ "z" }, { mode = "snapshot" })
  eq(out[1].op, "snapshot"); eq(out[1].ack, nil)
  api.nvim_buf_set_text(buf, 0, 1, 0, 1, { "y" }); b:flush()
  eq(out[#out].text, "zy")
  b:receive('{"op":"batch","seq":1,"lseq":0,"ops":[{"op":"insert","pos":0,"text":"W"}]}')
  eq(buftext(buf), "Wzy")
end)

test("snapshot mode: remote op with an unflushed local edit uses the live buffer", function()
  local buf, b, out = setup({ "aé" }, { mode = "snapshot" })
  api.nvim_buf_set_text(buf, 0, 0, 0, 0, { "é" }) -- local edit, not flushed yet
  b:receive('{"op":"insert","pos":1,"text":"X"}')
  eq(buftext(buf), "éXaé"); eq(b:text(), buftext(buf), "shadow")
  b:flush()
  eq(out[#out].op, "snapshot"); eq(out[#out].text, "éXaé", "pending edit still sent")
end)

test("snapshot mode: a failed remote op keeps the pending local edit", function()
  local buf, b, out = setup({ "ab" }, { mode = "snapshot" })
  api.nvim_buf_set_text(buf, 0, 2, 0, 2, { "!" }) -- local edit, not flushed yet
  local n0 = #out
  b:receive('{"op":"delete","pos":1,"len":50}')
  eq(b:text(), buftext(buf), "shadow")
  b:flush()
  eq(#out, n0 + 1, "pending edit sent"); eq(out[#out].text, "ab!")
end)

-- CRLF: the doc is the buffer's lines joined by "\n". An ff=dos file's line
-- endings are not in the doc; a literal "\r" inside a line is one character.
test("ff=dos buffer: CR line endings are not part of the doc", function()
  local f = vim.fn.tempname()
  local fh = assert(io.open(f, "wb")); fh:write("ab\r\ncd\r\n"); fh:close()
  vim.cmd("edit " .. vim.fn.fnameescape(f))
  local buf = api.nvim_get_current_buf()
  eq(vim.bo[buf].fileformat, "dos")
  local out = {}
  local b = M.attach(buf, { send = function(l) table.insert(out, vim.json.decode(l)) end })
  b:receive('{"op":"hello","proto":2}')
  eq(out[1].text, "ab\ncd")
  api.nvim_buf_set_text(buf, 1, 0, 1, 0, { "é" }); b:flush()
  eq(out[#out].op, "insert"); eq(out[#out].pos, 3); eq(out[#out].text, "é")
  b:receive(batch(b, 1, { { op = "insert", pos = 2, text = "!" }, { op = "delete", pos = 5, len = 1 } }))
  eq(buftext(buf), "ab!\néd"); eq(b:text(), buftext(buf))
  vim.cmd("bwipeout! " .. buf)
  os.remove(f)
end)

test("literal CR inside a line counts as one char both ways", function()
  local buf, b, out = setup({ "a\rb", "c" })
  eq(out[1].text, "a\rb\nc")
  api.nvim_buf_set_text(buf, 0, 2, 0, 2, { "Z" }); b:flush()
  eq(out[#out].op, "insert"); eq(out[#out].pos, 2); eq(out[#out].text, "Z")
  -- remote "\r\n" splits on "\n" only: the "\r" stays a char at the line end
  b:receive(batch(b, 1, { { op = "delete", pos = 1, len = 1 }, { op = "insert", pos = 4, text = "y\r\nz" } }))
  eq(buftext(buf), "aZb\ny\r\nzc"); eq(b:text(), buftext(buf))
  api.nvim_buf_set_text(buf, 1, 2, 1, 2, { "W" }); b:flush()
  eq(out[#out].op, "insert"); eq(out[#out].pos, 6); eq(out[#out].text, "W")
end)

print(string.format("unit: %d passed, %d failed", passed, failed))
os.exit(failed == 0 and 0 or 1)
