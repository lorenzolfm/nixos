-- Updates every plugin as far as its spec allows, then writes a Markdown list of the pins that
-- moved, each with a compare link, to the file named by $UPDATE_SUMMARY. Exits 1 if any plugin
-- failed to update, after listing it in the summary.
--
-- XDG_CONFIG_HOME=$PWD/home/.config nvim --headless --cmd "luafile .github/nvim-update.lua"

local function pins(lockfile)
    local commits = {}
    for name, pin in pairs(vim.json.decode(table.concat(vim.fn.readfile(lockfile), "\n"))) do
        commits[name] = pin.commit
    end
    return commits
end

local function moved(name, url, from, to)
    if url == nil then
        return ("- %s: `%s` → `%s`"):format(name, from:sub(1, 7), to:sub(1, 7))
    end
    return ("- [%s](%s/compare/%s...%s)"):format(name, (url:gsub("%.git$", "")), from:sub(1, 7), to:sub(1, 7))
end

-- A plugin that fails to update keeps its old pin, and lazy records the error on its tasks
-- instead of raising, so it is collected here. Returns the plugins that failed.
local function update()
    local config = require("lazy.core.config")
    local plugin_state = require("lazy.core.plugin")
    local before = pins(config.options.lockfile)
    require("lazy").update({ wait = true, show = false })
    local after = pins(config.options.lockfile)

    local failed = {}
    for name, plugin in vim.spairs(config.plugins) do
        if plugin_state.has_errors(plugin) then
            local status = {}
            for _, task in ipairs(plugin._.tasks) do
                if task:has_errors() then
                    table.insert(status, task:status() or task.name)
                end
            end
            assert(#status > 0, name .. " has errors but no failed task")
            table.insert(failed, ("- %s: %s"):format(name, table.concat(status, "; ")))
        end
    end

    local lines = {}
    for name, commit in vim.spairs(after) do
        if before[name] == nil then
            table.insert(lines, ("- %s: added at `%s`"):format(name, commit:sub(1, 7)))
        elseif before[name] ~= commit then
            local plugin = config.plugins[name]
            table.insert(lines, moved(name, plugin and plugin.url, before[name], commit))
        end
    end
    if #failed > 0 then
        table.insert(lines, "")
        table.insert(lines, "Did not update, kept at the old pin:")
        vim.list_extend(lines, failed)
    end
    assert(vim.env.UPDATE_SUMMARY, "UPDATE_SUMMARY is not set")
    vim.fn.writefile(lines, vim.env.UPDATE_SUMMARY)
    return failed
end

vim.api.nvim_create_autocmd("VimEnter", {
    once = true,
    callback = vim.schedule_wrap(function()
        local ok, result = pcall(update)
        if not ok then
            io.stderr:write(result, "\n")
        elseif #result > 0 then
            io.stderr:write(table.concat(result, "\n"), "\n")
        end
        vim.cmd((ok and #result == 0) and "qall!" or "cquit 1")
    end),
})
