# chaos-clamp

First-party model CLI subprocess transports.

For Google policy restrictions, account-risk context, rejected approaches, and
the full Antigravity security design, see
[`docs/antigravity-oauth-risk-and-design.md`](../../../docs/antigravity-oauth-risk-and-design.md).
The separate ACP migration is not enabled: supported bounded runtime IPC under
the native macOS sandbox remains unverified.

- **Claude Code (clamp protocol v2, Claude Code 2.1.341+):** bidirectional
  stream-JSON control transport. Older CLIs are refused at spawn. The child gets
  none of a parent Claude Code session's identity or messaging variables, never
  runs a deferred tool call on resume, and waits on silent streams as long as
  Chaos does. `rate_limit_event`s are parsed and reach the host. Chaos owns
  tools and permissions through its MCP bridge. User messages are sent over
  stdin; nonempty system prompts use `--system-prompt-file`, and MCP
  configuration uses `--mcp-config` with a JSON file path. Both files are
  owner-only temporary files, keeping prompt contents and MCP bridge credentials
  out of process arguments. The files are removed when the transport is shut
  down or dropped (including spawn failures). Claude Code must support
  `--system-prompt-file`.
- **Google Antigravity (`agy` 1.1.15+):** one subprocess per model turn with
  explicit provider conversation resume and normalized JSONL usage. An older
  `agy` has no `--input-format stream-json` and is refused before the turn
  starts. `agy` runs
  sandboxed with native command, filesystem, unsandboxed, and URL operations
  denied. Its sole action surface is the session-scoped Chaos MCP bridge.
  Metered Gemini API-key environment variables are removed, and the ephemeral
  bridge socket/token are inherited by the MCP child without being written to
  persistent configuration.

ChaOS owns the prompt as well as tools and policy. The kernel supplies its
canonical base instructions to AGY's egress proxy before each fresh or resumed
turn. The proxy replaces `request.systemInstruction` on Cloud Code generation
requests and `systemInstruction` on Gemini generation requests, without touching
conversation content, tool definitions, authentication, or control requests.
An empty prompt removes the CLI's system instructions. This does not configure a
custom AGY agent or embed system instructions in a user message. Unsupported
generation endpoints, encoded/non-JSON bodies, and explicit cached-content
requests fail closed because their system instructions cannot be safely replaced.

Every Antigravity turn also starts a loopback `CONNECT` proxy and runs `agy`
under the platform sandbox helper. The helper permits exactly one TCP
destination — the port the proxy bound — and the proxy answers `403` for any
host outside its allowlist. Landlock network rules are port-scoped rather than
host-scoped, which is why the destination policy lives in the proxy while the
kernel supplies the enforcement. A CLI that ignores `HTTPS_PROXY` reaches
nothing. When no sandbox helper is available the turn still runs proxied, and
the missing confinement is logged.

The proxy terminates TLS with a per-session certificate authority written
owner-only next to the conversation state and exported as `SSL_CERT_FILE`, so
request and response bodies land in the same wiretap sink as the Claude Code
transport. Kernel-managed AGY clamp requires inspection for system-prompt
replacement; a CLI that pins certificates cannot fall back to opaque relay.

As with Claude Code, authentication remains an external responsibility of the
official provider CLI:

```bash
export CHAOS_AGY_HOME=/private/antigravity-state
env -u GEMINI_API_KEY -u GOOGLE_API_KEY \
  HOME="$CHAOS_AGY_HOME" \
  XDG_CONFIG_HOME="$CHAOS_AGY_HOME/.config" \
  "${CHAOS_AGY_PATH:-agy}" models
```

Every knob is a user setting (`chaos config set <key> <json>`), and each key
has an environment override for one-off runs:

```toml
[antigravity]
cli_path = "/opt/antigravity/bin/agy"   # CHAOS_AGY_PATH
home = "/private/antigravity-state"     # CHAOS_AGY_HOME
cwd = "/srv/workspaces/agy"             # CHAOS_AGY_CWD
model = "gemini-3.1-pro-high"           # CHAOS_AGY_MODEL
conversation_dir = "/private/agy-state" # CHAOS_AGY_CONVERSATION_DIR
print_timeout_seconds = 900             # CHAOS_AGY_PRINT_TIMEOUT_SECONDS
```

`model` bypasses the derived slug entirely, which is the escape hatch when
Google renames a model or ships a tier this build does not know about.

`CHAOS_AGY_HOME` must be a dedicated persistent private directory outside the
source checkout. Chaos preserves OAuth and unrelated top-level settings but
owns the effective MCP server list and permission policy inside this home.
`CHAOS_AGY_PATH` may pin the official CLI binary. Chaos does not wrap provider
login, status, or logout in a separate clamp command namespace. Service
integrations must preserve the Chaos process ID and this home directory, and
must pass the original `-m` model selection again, to resume the same provider
conversation across operating-system processes.
