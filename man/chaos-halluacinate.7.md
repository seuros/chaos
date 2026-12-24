+++
title = "chaos-halluacinate(7)"
summary = "Lua scripting engine and extension APIs."
+++

# chaos-halluacinate(7)

## NAME

chaos-halluacinate - extend FreeChaOS with Lua tools, hooks, and statusline scripts

## DESCRIPTION

Use Lua scripts to add tools, event hooks, or a custom TUI status line.
Import user scripts; project scripts require project trust.

## QUICK START

Write a script, say `project_info.lua`, and store it with
`chaos scripts import project_info.lua`:

```lua
chaos.tool({
    name = "project_info",
    description = "Summarize the current session context",
    input_schema = {
        type = "object",
        properties = {}
    },
    handler = function(_args)
        return "cwd=" .. chaos.cwd .. " provider=" .. chaos.provider
    end
})
```

Start a session. The LLM now has a `project_info` tool it can call.

Halluacinate also owns the TUI status line. ChaOS ships a built-in Lua renderer,
and you can override it by registering your own `chaos.statusline(...)` script.
The built-in script loads first, then user scripts, then project scripts, so the
last registered statusline wins.

## FILES

Scripts are loaded automatically on session startup from two places:

| Layer | Source | Priority |
|-------|--------|----------|
| User | runtime database (`chaos scripts import|list|show|export|remove|enable|disable`) | Lower |
| Project | `.chaos/scripts/` in a **trusted** project (relative to working directory) | Higher |

Project scripts load after user scripts and can override tools with the
same name. Scripts load in alphabetical order within each layer. Project
scripts are executable code shipped by the repository, so they only load once
the project is trusted. `~/.config/chaos/scripts/` is no longer read.

Only `.lua` files are loaded.

Commands run by an agent's shell cannot import, remove, enable or disable scripts.

## API

### Session context

Read-only information about the current session:

```lua
chaos.session_id   -- unique conversation ID
chaos.cwd          -- working directory
chaos.provider     -- provider name (e.g. "anthropic", "openai")
```

### Registering tools

```lua
chaos.tool({
    name = "tool_name",
    description = "What it does — the LLM reads this",
    input_schema = {
        type = "object",
        properties = {
            param = { type = "string", description = "..." }
        },
        required = { "param" }
    },
    handler = function(args)
        -- args is a Lua table with parsed parameters
        -- return a string with the result
        return "done"
    end
})
```

Use JSON Schema for `input_schema`; handlers receive a Lua table and return a
string, or a table that is sent as JSON.

### Calling other tools

List the tools in `calls`, then use `chaos.call`:

```lua
chaos.tool({
    name = "count_todos",
    description = "Count TODOs in a file",
    calls = { "read_file" },
    input_schema = { type = "object", properties = { path = { type = "string" } } },
    handler = function(args)
        local file = chaos.call("read_file", { file_path = args.path })
        local _, count = file.text:gsub("TODO", "")
        return tostring(count)
    end
})
```

- Each call follows the session's tool groups, mode, approvals, and sandbox.
- It returns a table (plain text is in `.text`) or raises an error.
- Control tools and other Lua tools that use `calls` are refused.
- It does not work inside your own coroutines or `table.sort`/`gsub` callbacks.
- Workflows can only run Lua tools without `calls`.

### Tools written by the model

With the `scripting` tool group enabled, the model can add a tool with
`create_lua_tool`. Names start with `lua_`, and the tool lasts for the session.
`save_lua_tool` shows you the source and stores it as a user script if you
approve; headless sessions cannot save.

### Hooks

Run a function when something happens in the session. Return a table to act on
it, or nothing to just observe:

```lua
chaos.on("before_tool", function(event)
    local args = event.arguments
    if event.tool == "exec_command" and (args.cmd or ""):find("git push") then
        return { deny = "ask me before pushing" }
    end
end)
```

| Event | Payload | May return |
|-------|---------|------------|
| `session_start` | `source`, `model` | `context`, `stop` |
| `before_turn` | `input` (messages), `model` | `context`, `stop` |
| `before_tool` | `tool`, `arguments`, `mutating`, `call_id`; MCP adds `server`, `server_tool` | `deny` |
| `after_tool` | the same plus `success`, `duration_ms`, `output` (preview) | |
| `stop` | `last_assistant_message`, `stop_hook_active` | `stop`, `continue` |

- Values are text: `context` is added to the conversation, `stop` and `deny`
  give a reason, `continue` is the next prompt. Every payload has `turn_id`.
- All handlers run, after any [command hooks](./chaos-hooks.7.md). A refusal
  always wins, and a hook can never grant permission.
- A `before_tool` handler that fails or returns anything unexpected refuses the
  call. Failures in other handlers show a warning and the turn goes on.
- `before_tool` covers calls made by Lua tools and workflows, but not tools the
  model provider runs itself.
- Check `stop_hook_active` before returning `continue`, or the turn never ends.
- Handlers share state with tools in the same script. They cannot use
  `chaos.call`.

### Logging

```lua
chaos.log.info("message")
chaos.log.warn("message")
chaos.log.debug("message")
```

Logs go to the FreeChaOS log file (`~/.chaos/log/`).

### Status line

Override the default TUI status line:

```lua
chaos.statusline(function(ctx)
    return {
        { text = ctx.model, bold = true },
        { text = " · " },
        { text = tostring(ctx.context.remaining_pct) .. "% left" },
        { text = " · " },
        { text = ctx.cwd_display or ctx.cwd },
    }
end)
```

Store a statusline script in either of the normal script layers:

- Per-user: `chaos scripts import statusline.lua`
- Per-project: `.chaos/scripts/statusline.lua` (trusted projects only)

The built-in renderer is a Doom-style HUD. By default it shows:

- `HP`, where remaining context is treated as health and color-coded
- `CRIT` when context health gets dangerously low
- `WPN`, showing the active model and reasoning effort
- `MAP`, using the current branch, project root, or directory
- `ARM`, showing sandbox and approval posture
- `CTX`, showing effective context load above the fixed prompt baseline
- `AMMO`, showing last-response output with optional context growth
- `DIR`, when it adds extra path context beyond `MAP`

The `ctx` table currently includes:

```lua
ctx.model
ctx.reasoning_effort
ctx.provider
ctx.branch
ctx.cwd
ctx.cwd_display
ctx.project_root
ctx.approval
ctx.sandbox
ctx.version
ctx.session_id
ctx.context.remaining_pct
ctx.context.used_pct
ctx.context.window_size
ctx.tokens.available
ctx.tokens.used
ctx.tokens.input
ctx.tokens.output
ctx.tokens.blended
ctx.tokens.context_raw
ctx.tokens.context_effective
ctx.tokens.last_raw
ctx.tokens.last_effective
ctx.tokens.last_input
ctx.tokens.last_output
ctx.tokens.last_blended
ctx.five_hour
ctx.weekly
```

`ctx.tokens.used/input/output` are the legacy cumulative counters. For statusline
UX, prefer the explicit fields like `ctx.tokens.context_effective` and
`ctx.tokens.last_output`.

## SANDBOX

Scripts run in a sandbox. The following standard libraries are available:

- `string`, `table`, `math`, `utf8`, `coroutine`
- `assert`, `error`, `ipairs`, `next`, `pairs`, `pcall`, `print`,
  `select`, `tonumber`, `tostring`, `type`, `unpack`, `xpcall`

The following are **blocked**:

- `os`, `io`, `debug`, `package`
- `require`, `load`, `loadfile`, `dofile`, `collectgarbage`

Each script runs in its own Lua VM — scripts cannot interfere
with each other.

## LIMITS

| Limit | Value |
|-------|-------|
| Memory per script | 8 MiB |
| Lua time per tool call | 10 seconds, excluding `chaos.call` |
| `chaos.call` per tool call | 128 |
| Tools written by the model | 32 per session |
| Batch load timeout | 30 seconds |

If a script exceeds these limits, the call fails and FreeChaOS continues
without it.

## TROUBLESHOOTING

**Script doesn't load** — The session shows a warning with the reason.

**Tool doesn't appear** — Check `chaos scripts list` shows it enabled, or that
the project is trusted and the file is in `.chaos/scripts/` with a `.lua`
extension. Check logs for load errors.

**Script fails silently** — Look at `~/.chaos/log/` for error details.
Common causes: syntax errors, exceeding memory or time limits.

**Tool returns nothing** — The handler returned nil. Return a string or table.

## SEE ALSO

- [chaos-install.7](./chaos-install.7.md)
- [chaos-mcp.7](./chaos-mcp.7.md)
