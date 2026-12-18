-- Headless check of tsover.lua against a workspace made by
-- `node vscode-test/run.mjs --scenario <alias|side-by-side> --workspace-only`:
--   nvim --headless --clean -u editors/neovim/tsover.lua -l editors/neovim/test.lua <workspace>
-- Prints one line per check and exits non-zero on failure.
local workspace = assert(arg[1], 'usage: test.lua <workspace>')
local failures = 0
local function check(name, ok, detail)
  io.write((ok and 'ok   ' or 'FAIL ') .. name .. (ok and '' or ('\n     ' .. vim.inspect(detail))) .. '\n')
  if not ok then failures = failures + 1 end
end

vim.cmd.cd(workspace)
vim.cmd.edit(workspace .. '/src/bad.ts')
local bad = vim.api.nvim_get_current_buf()

local client
vim.wait(30000, function()
  client = vim.lsp.get_clients({ bufnr = bad, name = 'tsover' })[1]
  return client ~= nil and client.initialized
end, 100)
check('the tsover client attached', client ~= nil, vim.lsp.get_clients())
if not client then os.exit(1) end

-- Diagnostics (pulled or pushed, depending on what the server offers).
local errors = {}
vim.wait(30000, function()
  errors = vim.diagnostic.get(bad, { severity = vim.diagnostic.severity.ERROR })
  return #errors > 0
end, 100)
local first = errors[1] or {}
check(
  'TS2365 on the bad operand pair, over the operator expression',
  #errors == 1 and first.code == 2365
    and first.message == "Operator '+' cannot be applied to types 'Vec' and 'Date'."
    and first.lnum == 3 and first.col == 19 and first.end_lnum == 3 and first.end_col == 49,
  errors
)

-- Hover on the operator of valid code.
vim.cmd.edit(workspace .. '/src/good.ts')
local good = vim.api.nvim_get_current_buf()
vim.wait(30000, function()
  return #vim.lsp.get_clients({ bufnr = good, name = 'tsover' }) > 0
end, 100)
local line = vim.api.nvim_buf_get_lines(good, 0, -1, false)
local row, column
for index, text in ipairs(line) do
  local found = text:find('a + b', 1, true)
  if found then row, column = index - 1, found + 1 break end
end
local hover = vim.lsp.buf_request_sync(good, 'textDocument/hover', {
  textDocument = { uri = vim.uri_from_bufnr(good) },
  position = { line = row, character = column },
}, 30000)
local text = ''
for _, answer in pairs(hover or {}) do
  local contents = answer.result and answer.result.contents
  if contents then text = text .. (contents.value or vim.inspect(contents)) end
end
check('hovering the operator shows the overload', text:find('(operator) +<Vec, Vec>: Vec', 1, true) ~= nil, text)

vim.wait(3000, function()
  return #vim.diagnostic.get(good, { severity = vim.diagnostic.severity.ERROR }) > 0
end, 100)
local good_errors = vim.diagnostic.get(good, { severity = vim.diagnostic.severity.ERROR })
check('no errors on valid overloaded code', #good_errors == 0, good_errors)

-- Formatting `a+b` in a scope.
vim.cmd.edit(workspace .. '/src/format.ts')
local format = vim.api.nvim_get_current_buf()
vim.wait(30000, function()
  return #vim.lsp.get_clients({ bufnr = format, name = 'tsover' }) > 0
end, 100)
vim.lsp.buf.format({ bufnr = format, timeout_ms = 30000 })
local formatted = table.concat(vim.api.nvim_buf_get_lines(format, 0, -1, false), '\n')
check('formatting `a+b` in a scope gives `a + b`', formatted:find('return a + b * 2;', 1, true) ~= nil, formatted)

-- The process behind the client is tsover: a child of this Neovim, running
-- the platform package's executable, with the stock compiler below it.
local children = {}
for entry in vim.fn.system({ 'ps', '-A', '-o', 'pid=,ppid=,args=' }):gmatch('[^\n]+') do
  local pid, ppid, args = entry:match('^%s*(%d+)%s+(%d+)%s+(.*)$')
  if pid then children[#children + 1] = { pid = tonumber(pid), ppid = tonumber(ppid), args = args } end
end
local server, compiler
for _, entry in ipairs(children) do
  for _, below in ipairs(children) do
    if entry.ppid == vim.fn.getpid() and below.ppid == entry.pid and below.args:find('--lsp', 1, true) then
      server, compiler = entry, below
    end
  end
end
io.write('     server: ' .. (server and server.args or '?') .. '\n')
io.write('     compiler: ' .. (compiler and compiler.args or '?') .. '\n')
check(
  'the server process is the tsover binary, running the stock compiler',
  -- `tsover lsp` is the binary itself: the launcher replaces its own process.
  server
    and (server.args:find('@tsover/typescript-', 1, true) or server.args:find('^tsover lsp'))
    and compiler
    and compiler.args:find('tsover', 1, true)
    and compiler.args:find('--lsp', 1, true),
  children
)

for _, c in ipairs(vim.lsp.get_clients()) do c:stop(true) end
vim.wait(2000, function() return #vim.lsp.get_clients() == 0 end, 100)
os.exit(failures == 0 and 0 or 1)
