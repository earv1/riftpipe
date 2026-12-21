-- Two headless nvims, each running the bridge against a REAL `riftpipe … --pipe`
-- (pipe share/join over loopback iroh), driven over RPC. Asserts convergence for
-- sequential, multibyte, concurrent-typing, delete-vs-type, cursor and fuzz
-- scenarios, then the Phase 1 (RIFTPIPE_MODE=snapshot) fallback.
--
-- Run from the repo root:  cargo build && nvim --headless -u NONE -l nvim/test/e2e.lua
-- (RIFTPIPE_BIN overrides the binary; defaults to target/debug/riftpipe).
local root = vim.fn.getcwd()
local bin = vim.env.RIFTPIPE_BIN or (root .. "/target/debug/riftpipe")
local plugin = root .. "/nvim/riftpipe.lua"
local helpers = root .. "/nvim/test/e2e_helpers.lua"
if vim.fn.executable(bin) ~= 1 then
  print("e2e: no riftpipe binary at " .. bin .. " — run `cargo build` or set RIFTPIPE_BIN")
  os.exit(1)
end
local work = vim.fn.tempname()
vim.fn.mkdir(work, "p")
local peers = {} -- name -> { proc, chan, sock }
local failures = 0

local function spawn(name, file, args, mode)
  local sock = string.format("/tmp/rp-e2e-%d-%s.sock", vim.fn.getpid(), name)
  os.remove(sock)
  local env = { RIFTPIPE_BIN = bin, RIFTPIPE_ARGS = args, RIFTPIPE_MODE = mode or "auto" }
  local proc = vim.system({ vim.v.progpath, "--headless", "-u", "NONE", "--listen", sock,
    "-c", "luafile " .. helpers, "-c", "luafile " .. plugin, file }, { env = env })
  assert(vim.wait(10000, function() return vim.uv.fs_stat(sock) ~= nil end, 20), name .. ": no RPC socket")
  local chan = vim.fn.sockconnect("pipe", sock, { rpc = true })
  peers[name] = { proc = proc, chan = chan, sock = sock }
end
local function call(name, code, ...)
  return vim.rpcrequest(peers[name].chan, "nvim_exec_lua", code, { ... })
end
local function text(name)
  return call(name, "return RPT.text()")
end
local function wait_ticket(file)
  local t = file .. ".ticket"
  assert(vim.wait(30000, function()
    local st = vim.uv.fs_stat(t)
    return st ~= nil and st.size > 0
  end, 50), "no ticket at " .. t)
  return vim.trim(table.concat(vim.fn.readfile(t), ""))
end
local function start_pair(a, b, mode, seed)
  local fa, fb = work .. "/" .. a .. ".txt", work .. "/" .. b .. ".txt"
  vim.fn.writefile({ seed }, fa)
  vim.fn.writefile({}, fb)
  spawn(a, fa, "pipe share " .. fa .. " --pipe", mode)
  local ticket = wait_ticket(fa)
  spawn(b, fb, "pipe join " .. ticket .. " " .. fb .. " --pipe", mode)
end
local function wait_idle(names, ms)
  for _, n in ipairs(names) do
    assert(vim.wait(ms or 30000, function() return not call(n, "return RPT.busy()") end, 50), n .. " still busy")
  end
end
-- Converged = identical buffers, optionally satisfying `pred(text)`.
local function converge(a, b, pred, ms)
  local ok = vim.wait(ms or 30000, function()
    local ta, tb = text(a), text(b)
    return ta == tb and (pred == nil or pred(ta))
  end, 100)
  if not ok then
    error(string.format("not converged:\n  %s=%s\n  %s=%s", a, vim.inspect(text(a)), b, vim.inspect(text(b))), 2)
  end
  return text(a)
end
local function count(s, needle)
  return vim.fn.count(s, needle)
end
local function healthy(name)
  local st = call(name, "return RPT.stats()")
  assert(st.desyncs == 0, name .. " desynced: " .. vim.inspect(st))
  assert(st.shadow_ok, name .. " shadow != buffer: " .. vim.inspect(st))
  return st
end
local function scenario(label, fn)
  local ok, err = pcall(fn)
  print((ok and "PASS " or "FAIL ") .. label .. (ok and "" or ("\n  " .. tostring(err))))
  if not ok then
    failures = failures + 1
  end
end

-- ---- protocol v2 (granular on_bytes edits) ----
start_pair("A", "B", nil, "seed line")
scenario("handshake: both bridges speak v2", function()
  for _, n in ipairs({ "A", "B" }) do
    assert(vim.wait(20000, function() return call(n, "return RPT.mode()") == "v2" end, 50), n .. " mode=" .. call(n, "return RPT.mode()"))
  end
end)
scenario("seed reaches the joiner", function()
  converge("A", "B", function(t) return t == "seed line" end, 60000)
end)
scenario("sequential multibyte typing", function()
  call("A", "return RPT.burst(...)", "1GA", " héllo wörld 😀 e\u{301}!", 5)
  wait_idle({ "A" })
  converge("A", "B", function(t) return t == "seed line héllo wörld 😀 e\u{301}!" end)
  call("B", "return RPT.burst(...)", "Go", "ünïcødé 漢字", 5)
  wait_idle({ "B" })
  converge("A", "B", function(t) return t == "seed line héllo wörld 😀 e\u{301}!\nünïcødé 漢字" end)
  assert(call("A", "return RPT.delete_first(...)", "😀"))
  converge("A", "B", function(t) return t == "seed line héllo wörld  e\u{301}!\nünïcødé 漢字" end)
end)
scenario("concurrent typing on the same line keeps every keystroke", function()
  local before = text("A")
  call("A", "return RPT.burst(...)", "1GA", ("Aé"):rep(40), 2)
  call("B", "return RPT.burst(...)", "1GA", ("b😀"):rep(40), 3)
  wait_idle({ "A", "B" })
  local t = converge("A", "B")
  assert(count(t, "A") == count(before, "A") + 40, "lost A keystrokes: " .. t)
  assert(count(t, "é") == count(before, "é") + 40, "lost é keystrokes: " .. t)
  assert(count(t, "b") == count(before, "b") + 40, "lost b keystrokes: " .. t)
  assert(count(t, "😀") == count(before, "😀") + 40, "lost 😀 keystrokes: " .. t)
  local sa, sb = healthy("A"), healthy("B")
  print(string.format("  (stale batches discarded: A=%d B=%d)", sa.stale, sb.stale))
end)
scenario("delete a line while the peer types in it", function()
  call("B", "return RPT.burst(...)", "2GA", ("zz"):rep(20), 3)
  vim.wait(30)
  call("A", "return RPT.keys(...)", "2Gdd")
  wait_idle({ "A", "B" })
  converge("A", "B")
  healthy("A")
  healthy("B")
end)
scenario("remote edits keep the cursor on its character", function()
  call("B", "return RPT.keys(...)", "ggIQ<Esc>")
  converge("A", "B", function(t) return t:sub(1, 1) == "Q" end)
  assert(call("B", "return RPT.char_under_cursor()") == "Q", "setup: cursor not on Q")
  call("A", "return RPT.burst(...)", "ggI", ("<é>"):rep(10), 3)
  wait_idle({ "A" })
  call("A", "return RPT.keys(...)", "ggOabove<Esc>")
  converge("A", "B", function(t) return t:sub(1, 6) == "above\n" end)
  local ch = call("B", "return RPT.char_under_cursor()")
  assert(ch == "Q", "B's cursor moved off its char: on " .. vim.inspect(ch))
end)
scenario("random concurrent multibyte fuzz converges", function()
  call("A", "return RPT.random_edits(...)", 11, 200, 2)
  call("B", "return RPT.random_edits(...)", 23, 200, 3)
  wait_idle({ "A", "B" }, 60000)
  converge("A", "B", nil, 60000)
  healthy("A")
  healthy("B")
end)
for _, n in ipairs({ "A", "B" }) do
  pcall(call, n, "return RPT.quit()")
end

-- ---- Phase 1 fallback (whole-buffer snapshots) ----
start_pair("C", "D", "snapshot", "legacy seed")
scenario("snapshot-mode fallback still syncs", function()
  assert(call("C", "return RPT.mode()") == "snapshot")
  converge("C", "D", function(t) return t == "legacy seed" end, 60000)
  call("D", "return RPT.burst(...)", "1GA", " ok é", 20)
  wait_idle({ "D" })
  converge("C", "D", function(t) return t == "legacy seed ok é" end)
end)
for _, n in ipairs({ "C", "D" }) do
  pcall(call, n, "return RPT.quit()")
end
for _, p in pairs(peers) do
  pcall(function() p.proc:wait(5000) end)
  os.remove(p.sock)
end
print(failures == 0 and "e2e: all passed" or ("e2e: " .. failures .. " failed"))
os.exit(failures == 0 and 0 or 1)
