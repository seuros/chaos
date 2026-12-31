+++
title = "chaos-mcp(7)"
summary = "MCP client and server usage."
+++

# chaos-mcp(7)

## CLIENT USAGE

```bash
chaos mcp add my-server -- bunx my-mcp-server       # stdio
chaos mcp add my-api --url https://api.example.com/mcp  # Streamable HTTP
```

### Managing servers

```bash
chaos mcp list              # List all configured servers
chaos mcp get my-server     # Show config for a server
chaos mcp remove my-server  # Remove a server
```

### OAuth

```bash
chaos mcp login my-api      # Browser login; tokens go to the vault
chaos mcp logout my-api     # Forget them
```

`chaos mcp add --url` logs in right away when the server advertises OAuth.
Tokens are tied to the server URL and refresh on their own; sessions share
one set, and processes on the same home take turns refreshing it.
`mcp_oauth_callback_port` fixes the loopback port; `mcp_oauth_callback_url`
advertises another redirect for a proxy or tunnel.
A server's `oauth` block (`clientId`, `callbackPort`) names a pre-registered
client. Otherwise Chaos identifies by its client metadata document
(`https://freechaos.github.io/oauth/client-metadata.json`) where the server
accepts one, else registers. That document lists loopback redirects only; with
`mcp_oauth_callback_url`, set `mcp_oauth_client_metadata_url` to a document
listing it. A session whose server is not logged in says so at startup, and picks
up a login made elsewhere on its next turn.

### Operator administration

`chaos serve --mcp --operator-token` adds operator tools on `/mcp` for global
servers: `mcp_list`, `mcp_login`, `mcp_login_complete`, `mcp_login_status`,
`mcp_login_cancel`, `mcp_logout`, `mcp_set_enabled`, `mcp_remove`. Changes are
audited with the operator as actor; running sessions reconnect or reload on
their own. `mcp_login` returns a URL to approve in any browser. On the serve
host the redirect completes the login; elsewhere it fails to load, so pass the
address the browser ended on to `mcp_login_complete`.

### Storage

Manage global servers with `chaos mcp ...`; project-local definitions use `.mcp.json`.

Trusted projects auto-connect `mise mcp` from `PATH` when supported. An explicit
`mise` entry wins, even if disabled. Default tool: `list_commands`. Resources
may expose environment secrets.

### Project-local `.mcp.json`

Place a `.mcp.json` in your project root for cross-harness configuration shared
with FreeChaOS, Claude Code, and other MCP-aware tools:

```json
{
  "mcpServers": {
    "my-server": {
      "command": "bun",
      "args": ["server.js"],
      "env": {
        "API_KEY": "..."
      }
    }
  }
}
```

### In-session management

In the console, `/mcp` lists the session's servers with connection and sign-in
state; pick one to log in (browser), log out, reconnect, enable, disable or
remove it. Global servers change in the registry, project servers in
`.mcp.json`. "Tools and resources" prints the full listing.

Use the native MCP management tools rather than editing `.mcp.json`.
Read `chaos://mcp` before and after changes to check startup and authentication.
Server reconnects preserve conversation identity, not expired server leases.

`mcp_server` with `action: "reset"` reconnects only the named server in the current
session, whether its definition is global or project-local. It uses the session's
effective configuration, so a project definition overrides a global definition
with the same name. Reset preserves client identity and restores desired resource
subscriptions, but does not edit configuration, erase saved credentials, enable a
disabled server, or reset other sessions. A failed reconnect is returned as an
error; read `chaos://mcp` for its startup status.

Enable, disable, and remove remain project-local configuration changes.

### Persistent tool approvals

Personal MCP trust decisions are user settings in the database, separate from
shared project server definitions:

```sh
chaos config set mcp_tool_approvals.browser.approval_mode '"auto"'
chaos config set mcp_tool_approvals.browser.tools.evaluate '"prompt"'
```

The modes are:

- `auto` — use the tool's MCP annotations to decide whether to ask.
- `prompt` — always ask before running the tool.
- `approve` — skip the ordinary approval prompt. Safety monitoring can still
  interrupt or ask for confirmation when it detects unusual risk.

Per-tool settings take precedence over the server default. `approve` cannot be
written with `chaos config set`; selecting **Allow and don't ask me again** in
an approval prompt records the grant for that specific server and tool in the
database (`chaos approvals list`). Connector/app approvals use the `apps`
settings the same way.

#### Stdio server options

```bash
chaos mcp add my-server -- my-mcp-server --port 3000
```

#### HTTP server options

```bash
chaos mcp add remote --url https://api.example.com/mcp \
  --bearer-token-env-var REMOTE_API_KEY

# Or store the token directly in the runtime MCP registry
chaos mcp add remote --url https://api.example.com/mcp \
  --bearer-token "$REMOTE_API_KEY"
```

## SERVER USAGE

Stdio: `chaos mcp serve` requires `mcpd` (default).
Inspect: `bunx @mcpjam/inspector@latest chaos mcp serve`.
Client config: `{"mcpServers":{"chaos":{"command":"chaos","args":["mcp","serve"]}}}`.

### Refreshing provider models

Use `refresh_models` when a provider's catalog is empty or stale.
Reading `chaos://models` does not refresh it; refreshing does not switch providers.

## EXPOSED INTERFACE

### Scheduled shell commands

Shell jobs run with `bash -c` (non-login), sandboxing, and a 60-second deadline.

Both session and config rules must allow unattended execution. If approval
is required, obtain a durable operator execpolicy allow rule. Base filesystem,
network and shell environment must match config. No managed proxy or external
sandbox. Jobs retain no temporary grants, sandbox bypass, credentials or shell snapshots.

Policy change: recreate job, restart scheduler with matching config. Recreate
legacy jobs lacking policy. Revoke via config rules or `cron_toggle` for future
runs only; disabling does not stop active commands. Multiple schedulers on
one store can duplicate execution.

### Resources

| URI | Description |
|-----|-------------|
| `chaos://sessions` | List all sessions |
| `chaos://sessions/{id}` | Read session details |
| `chaos://crons` | List scheduled jobs |
| `chaos://spool` | List persisted spool jobs |
| `chaos://models` | List available model presets |
| `chaos://recall` | Check Recall's embedding model cache, readiness, and last error |
| `chaos://modes` | List the caller-visible collaboration mode catalog |
| `chaos://mcp` | List configured MCP servers with auth and startup status |
| `chaos://hooks` | List database lifecycle hooks visible to the caller, revisions, and activation status |
| `chaos://hooks/{id}` | Read one visible hook definition |
| `chaos://machine` | Read host, power, thermal, storage, and indexing status |
| `chaos://recovery` | Read attached-session recovery status, latest note, and retained note URIs |
| `chaos://recovery/{id}` | Read one retained session checkpoint |
| `chaos://man` | Sorted JSON array of page URIs |
| `chaos://man/{page}` | Markdown reference; not live state |

For hook management and approval requirements, see
[chaos-hooks(7)](./chaos-hooks.7.md).

These built-in resources are read-on-demand snapshots. The standalone
`chaos mcp serve` endpoint does not support subscriptions to them; read them
again to refresh their contents.

Read `chaos://mcp` inside a live session for startup errors; standalone serving
has no per-session startup state. Credentials are omitted.

`chaos://machine` observes the harness host. Storage checks cover the working
directory, ChaOS home/cache/log paths, and temporary filesystem.
macOS reports thermal pressure.

On macOS, `indexing` reports workspace-volume Spotlight state and visible host
indexers with averaged CPU usage. On Linux, it reports recognized visible
Tracker/LocalSearch, Baloo, and `updatedb` executables with process-lifetime CPU
averages. FreeBSD reports recognized desktop indexers and native `locate`
binary helpers with decaying CPU averages, confirming accounting names through
native executable-path queries. Shell-script parents and generic `find`/`sort`
processes are not attributed to indexing. Spotlight state remains `unsupported`
and volume is null on Linux/FreeBSD. An empty process list does not establish that
indexing is disabled. Probes are read-only and on demand, with explicit
availability status; hidden processes and unrecognized indexers may be missed.

### Machine warnings

Live host warnings provide recovery instructions. For checkpoint storage, see
[chaos-storage(7)](./chaos-storage.7.md).

Manage global `machine_warnings` with `chaos config set` / `chaos config unset`.
Restart to apply changes. Project configuration cannot override this host policy.

Model requests reuse the session's latest successful warning check for less than
30 seconds, only for the same storage targets and policy. Missing or stale
readings trigger a check. Reuse does not advance recovery. `chaos://machine`
reads and recovery wake checks always probe again.

| Setting | Default | Meaning |
|---|---|---|
| `machine_warnings.enabled` | `true` | Enable warning evaluation and automatic model-request checks |
| `machine_warnings.probe_timeout_ms` | `3000` | Observation wait budget, including queued probes; integer 1–60000 ms |
| `machine_warnings.battery_percent` | `5` | Warn at or below this charge percentage; integer 0–100 |
| `machine_warnings.disk_free_percent` | `5` | Warn at or below this caller-available percentage and the byte cap; integer 0–100 |
| `machine_warnings.disk_free_bytes_cap` | `21474836480` | Cap the warning reserve at 20 GiB; positive integer bytes |
| `machine_warnings.thermal` | `true` | Warn on OS thermal warning/critical state or a CPU channel reaching its own critical limit |
| `machine_warnings.cpu_temperature_celsius` | unset | Additional physical CPU temperature threshold; finite −100–250°C, inclusive |
| `machine_warnings.recovery_stable_seconds` | `300` | Continuous observed recovery after a thermal warning before an opted-in wake; integer 30–86400 seconds |
| `machine_warnings.recovery_instant_seconds` | `5` | Same, after a power or disk warning, whose readings flip immediately; integer 1–86400 seconds |
| `machine_warnings.recovery_temperature_margin_celsius` | `5.0` | Headroom below a triggering sensor's threshold; finite 0.1–100 degrees on that channel's scale |
| `machine_warnings.recovery_disk_margin_percent` | `2` | Additional free percentage points for recovery, subject to the byte cap; integer 0–100 |
| `machine_warnings.recovery_disk_margin_bytes` | `1073741824` | Additional free bytes above the capped warning reserve; also required for recovery |

Disk warnings: `available <= min(total * percent / 100, cap)`.
Recovery requires the greater of the capped percentage-with-margin reserve
(rounded up) and the warning reserve plus the byte margin, then a stable window.
Defaults cap warnings at 20 GiB and require 21 GiB for recovery on large disks.
Impossible recovery targets stay blocked; this is not a capacity guarantee.
Every condition keeps its recovery headroom until its warning threshold fires again.

### Opt-in recovery wake

`wait_for_machine_recovery` requests one wake after stable recovery; call it
**alone**. It does not save work, stop processes, suspend the host, or restart commands.

Missing readings or observation gaps over 60 seconds reset stability; suspension
does not count. Input, interruption, workspace/policy changes, closure, or restart
cancel waits. Read `chaos://machine` for progress. No wait means no recovery turn.

Standalone MCP clients must reread the resource; warnings are not pushed.
See [chaos-appearance(7)](./chaos-appearance.7.md) for UI indicators.

### Resource tool rules

- Use resource listing for discovery; prefer resources over tool calls or web
  searches when they already contain the needed data.
- For templates, pass raw values in `parameters`; do not pre-encode them.
  For concrete URIs, omit `parameters`.
- For `read_mcp_resource`, omit `server` to discover a unique provider from
  advertised resources and templates. If more than one server serves the URI,
  use `server` to choose one. Unlisted external resources need an explicit
  server, as do external subscriptions.
- Follow async work through its task handle. Internal tasks use `tasks://get/<id>`
  and `tasks://result/<id>`; external tasks require their originating server.
  Cancel explicitly; stopping polling does not stop work.
- If a subscription call returns `fallback: "read_once"`, consume `snapshot`
  as a successful read. Do not retry the subscription or report it as a failure.
- `subscribed: false` means no updates will arrive. Do not claim to be watching
  the resource. Call `read_mcp_resource` again only when fresh data is needed.
- `fallback: "no_op"` acknowledges unsubscribe; no further action is needed.
- Subscribe only when the server advertises support. On failure, correct the
  server, URI, or access issue rather than retrying blindly.

### Waking on a resource

`set_mcp_resource_subscription` takes an optional `wake` (default `false`) next to
`subscribed: true`. Without it an update is only noted: injected into the running turn,
or recorded in history when the session is idle. With `wake: true`, an update that
arrives while the session is idle also starts a turn, so a long-lived session can wait
for a server to say "something happened" instead of polling.

```json
{"server": "hallucination-http", "uri": "game:///world", "subscribed": true, "wake": true}
```

- The model chooses per subscription; there is no configuration. `subscribed: false`
  clears the wake, and so does any other unsubscribe.
- Updates that arrive in a burst before the wake turn starts produce **one** wake.
  Once that turn has begun, the next update can wake again.
- The wake names the server and URI and nothing else. Read the resource with
  `read_mcp_resource` to learn what changed; the wake carries no content.
- A wake is a hint from an untrusted server. It is not an instruction, not a permission
  grant, and never an acknowledgement. The server's own tools decide what counts as handled.
- The wake survives a server reconnect: Chaos re-subscribes, and the wake flag follows.
- Needs a named external server that advertises subscription support. Internal resources
  never send updates and refuse `wake`.
- A wake is admitted like any other background completion: the session must be alive
  and idle. A session resumed from a saved one holds wakes until its owner sends input
  when the saved run had closed them or died mid-continuation. A process that exits
  after one turn has nothing left to wake.

### Events and approvals

While a conversation runs, the server emits `chaos/event` notifications for
live agent events.

Clients must handle MCP `elicitation/create` for approval requests, replying with
`accept`, `decline`, or `cancel` and the requested form content.

## TIMEOUTS

| Setting | Default | Description |
|---------|---------|-------------|
| `startup_timeout_seconds` | 10 | Time to wait for server initialization |
| `tool_timeout_seconds` | 120 | Time to wait for a tool call to complete |

Servers that fail to start within the timeout are skipped. Tool calls that
exceed the timeout return an error.

## TROUBLESHOOTING

**Server fails to start** — Check that the command exists and runs manually.
Read `chaos://mcp` for the server's startup state and error, then look at
`~/.chaos/log/` for additional connection details.

**Tool not appearing** — Run `chaos mcp list` to verify the server is
configured. Check any `enabled_tools` / `disabled_tools` filters.

**Timeouts** — Review the server entry and increase startup or tool timeout
settings if the remote side is slow.

**Connection drops** — HTTP servers reconnect automatically. Stdio servers are
restarted if they crash.

## FILES

- `.mcp.json` - project-local MCP server definitions
- `~/.chaos/config.toml` - bootstrap: `storage_url` and `egress_url` only
- runtime MCP registry - global MCP server storage used by `chaos mcp ...`

## SEE ALSO

- [chaos-install.7](./chaos-install.7.md)
- [chaos-modes.7](./chaos-modes.7.md)
- [chaos-providers.7](./chaos-providers.7.md)
- [chaos-httpd.8](./chaos-httpd.8.md)
