-- tsover as the TypeScript language server in Neovim 0.11+.
--
-- Put this in your config (for example ~/.config/nvim/lsp/tsover.lua plus
-- `vim.lsp.enable('tsover')`, or source it from init.lua), and disable other
-- TypeScript servers (ts_ls, vtsls, tsgo) for the same buffers.
--
-- It runs the project's own install: `node_modules/.bin/tsover lsp` when
-- `tsover` is installed next to stock TypeScript, otherwise
-- `node_modules/.bin/tsc --lsp --stdio` when `typescript` is aliased to
-- @tsover/typescript.

vim.lsp.config('tsover', {
  cmd = function(dispatchers, config)
    local root = config.root_dir or vim.fn.getcwd()
    local bin = root .. '/node_modules/.bin/'
    local cmd
    if vim.fn.executable(bin .. 'tsover') == 1 then
      cmd = { bin .. 'tsover', 'lsp' }
    else
      cmd = { bin .. 'tsc', '--lsp', '--stdio' }
    end
    return vim.lsp.rpc.start(cmd, dispatchers, { cwd = root })
  end,
  filetypes = { 'javascript', 'javascriptreact', 'typescript', 'typescriptreact' },
  root_markers = { 'tsconfig.json', 'jsconfig.json', 'package.json', '.git' },
})

vim.lsp.enable('tsover')
