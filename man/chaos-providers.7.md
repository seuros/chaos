+++
title = "chaos-providers(7)"
summary = "Provider configuration and model selection."
+++

# chaos-providers(7)

## NAME

chaos-providers - configure and select LLM providers for FreeChaOS

## DESCRIPTION

Each session selects a provider ID and model. Provider settings control the
endpoint, credentials, wire format, and transport. Additional providers are
persisted user settings under `model_providers.<id>`, written with
`chaos config set` and read back with `chaos config get`. Do not put them in
`config.toml`; that file holds bootstrap settings only.

See [chaos-support(7)](./chaos-support.7.md) for available providers and formats,
and [chaos-storage(7)](./chaos-storage.7.md) for configuration storage.

## GLOBAL EGRESS

Route all model providers through LLM Service Daemon (LSD):

```sh
export CHAOS_EGRESS_URL="http://localhost:8847/egress/chaos"
```

This overrides the `egress_url` bootstrap key
(`chaos config bootstrap set egress_url <url>`).
Keep provider URLs and credentials unchanged. Invalid or empty values fail
configuration loading. LSD rejects local/private providers; gateway failures
are reported as errors. Leave both settings unset for direct access.

Use a trusted gateway: it receives credentials and prompts. See LSD's
documentation for gateway setup and policy.

## BUILT-IN PROVIDERS

FreeChaOS ships with these providers preconfigured:

| Provider | Wire format | Notes |
|----------|-------------|-------|
| `openai` | Responses API | Default provider |
| `anthropic` | Anthropic Messages | Native Anthropic API |
| `xai` | Responses API | Native `web_search` / `x_search` tools |
| `moonshotai` | Responses API | Moonshot AI pay-per-token API |
| `moonshotai-coding` | Responses API | Kimi Code subscription |
| `zai` | Chat Completions | Z.ai pay-per-token (GLM-5 / GLM-5.1) |
| `zai-coding` | Chat Completions | Z.ai GLM Coding Plan subscription |
| `charm` | Chat Completions | Charm API |

Add other providers with a custom configuration entry.

### API-key validation

Add keys through `/accounts` or `chaos accounts --with-api-key`.
Choose the correct vendor and billing route; mismatched key formats are rejected
without replacing existing credentials. Keys must be nonempty printable ASCII
without embedded whitespace. Local validation does not prove the key is active.

### Responses transport

```sh
CHAOS_OPENAI_WEBSOCKET=0 chaos # Explicitly disable WS and use HTTP/SSE
```

OpenAI uses Responses WebSocket v2 by default. Other providers use it only
when `supports_websockets = true` and `wire_api` is `auto` or `responses`.
Set `supports_websockets = false` to disable it for a provider, or use
`CHAOS_OPENAI_WEBSOCKET=0` to disable it globally.

Azure and providers routed through global egress use HTTP/SSE. Clamped
sessions use the selected CLI transport.

WebSocket failures terminate the request with an error.

### ChatGPT subscription web search

ChatGPT subscription web search is text-only, even when the catalog advertises
image search. Image input and generation are unaffected. For explicit HTTP/SSE,
launch with `CHAOS_OPENAI_WEBSOCKET=0 chaos`.

## CLAMP TRANSPORTS

Clamp uses an installed, authenticated first-party CLI with Chaos tools over MCP.
Claude Code is the default; Antigravity (`agy`) is experimental. CLI, authentication,
or bridge failures terminate the turn with an error.

- `/clamp claude` or `/clamp agy` selects a backend (`claude-code` and `antigravity`
  are aliases).
- Bare `/clamp` toggles the configured or last-selected backend; `/clamp off`
  restores the original API model and reasoning settings.
- Switching is session-local, disabled during turns, and needs no API account.
- Start clamped with `--clamp` or `-c clamp=true`; select AGY with
  `-c clamp_backend=antigravity`.

With AGY, `/model` accepts a slug from `agy models`. `antigravity.model` or
`CHAOS_AGY_MODEL` pins the model until a new session; otherwise activation keeps
a compatible current model or uses `gemini-3.1-pro-low`.

Chaos instructions and permissions still apply when clamped.

Claude Code clamp speaks protocol v2 and needs Claude Code 2.1.341 or later; an
older CLI is refused before the turn starts. The CLI's account limits show as
Chaos rate limits (five-hour and seven-day windows). Its stream timeout follows
the provider's `stream_idle_timeout_ms`.

### Context window and compaction under clamp

Claude Code reports the context window of the model that served each turn
(`result.modelUsage[<model>].contextWindow`). When the catalog has no entry for
the clamp slug, Chaos records that window as observed for the slug, so from the
next turn the compaction reflex, auto-compaction and `compaction_control` work
as they do for API models, with the usual 80% auto-compaction default. Explicit
`model_context_window` and `model_auto_compact_token_limit` still take
precedence and apply from the first turn. AGY does not report a window.

Observations are scoped to the configured account, API protocol and endpoint.
Resume and fork restore the latest window for each model and scope, including
ACP resume. Identical reports are recorded only once per session until the
window changes.

### Antigravity setup

Use a dedicated private home: Chaos replaces its MCP/permission configuration
and disables native AGY tools. Malformed configuration is rejected, not overwritten.
Authenticate through the official CLI using that home:

```bash
export CHAOS_AGY_HOME=/private/antigravity-state
export CHAOS_AGY_PATH=/opt/antigravity/bin/agy # optional if agy is on PATH
mkdir -p "$CHAOS_AGY_HOME"
chmod 700 "$CHAOS_AGY_HOME"
env -u GEMINI_API_KEY -u GOOGLE_API_KEY \
  HOME="$CHAOS_AGY_HOME" XDG_CONFIG_HOME="$CHAOS_AGY_HOME/.config" \
  "${CHAOS_AGY_PATH:-agy}" models
```

The CLI owns login, refresh, account selection, and logout. Keep its home on private
persistent storage for hosted workers; never put browser authorization codes in
config or logs. Chaos removes metered API keys from AGY's environment.
Using the official CLI does not guarantee provider approval; verify that your
subscription terms permit this use.

### Headless sessions and resume

```bash
chaos exec --json -c clamp=true -m claude-sonnet-4-5 "say ok"
chaos exec --json -c clamp=true -c clamp_backend=antigravity \
  -m gemini-3.1-pro-low "say ok"
chaos exec --json -c clamp=true -c clamp_backend=antigravity \
  -m gemini-3.1-pro-low resume <process_id> "continue"
```

To attach a short local WAV audio clip to an Antigravity Gemini turn or a
direct ChatGPT subscription turn with an audio-capable OpenAI model, pass
`--audio <FILE>` (one regular WAV file per turn, up to 8 MiB, validated as
RIFF/WAVE before send):

```bash
chaos exec --provider openai -m gpt-6.3-astra --audio clip.wav "What do you hear?"

chaos exec --json -c clamp=true -c clamp_backend=antigravity \
  -m gemini-4-neon --audio clip.wav "What do you hear?"
```

OpenAI audio uses HTTP Responses only, without WebSocket or Chat Completions
fallback. API keys, compatible endpoints and routed gateways are not supported
for audio. Antigravity uses its egress proxy. On both paths, clips are spliced
into the current generation request; raw audio bytes stay on the live turn and
are never written to history, rollout logs, or compaction prompts (only the
permanent text placeholder enters history). Unsupported routes, models without
audio support, or mid-turn steers with audio fail before sending.

Resumes require the same effective clamp configuration, including any non-default
backend. For AGY, retain the process ID, dedicated home, CLI path, and model
selection across invocations and workers.

### Sub-agents under clamp

A sub-agent spawned or resumed by a clamped parent inherits the parent's live
transport, including a `/clamp` toggle made during the session. When the child
resolves to a different provider (through an explicit provider or a role), it
uses that provider's own transport and is never routed through the parent's CLI.

With Claude Code, choose a model and effort advertised by the CLI (for example
`haiku`, `sonnet`, `opus`), not an arbitrary API slug. No Anthropic API key is needed.

### Continuation behavior

Claude Code resumes also require its native session files (normally under
`~/.claude/projects`) and the same working directory to survive between
invocations. Clamp passes `--allow-account-switch` on resume. If you change
Claude accounts or API keys, the current account receives the prior session
history without a confirmation prompt.

Changed model, instructions, cwd, or rewritten/compacted history may start a new
provider conversation from the current Chaos transcript.

A missing native session or failed resume is reported as an error. Antigravity
transport errors are terminal for that turn and do not automatically replay
tool actions. A subsequent explicit attempt starts a new provider conversation
when no compatible completed resume state is available.

Failure does not roll back side effects. Inspect the session history before
retrying an interrupted turn. For Antigravity, keep the configured conversation
directory and native CLI history together.

### Model discovery under clamp

CLI-backed (`clamp = true`) sessions use cached model metadata without automatic
native API discovery or authentication. Missing metadata uses the default model
descriptor.

Explicit `refresh_models` or `models --refresh` performs discovery for the
requested provider/account and reports credential or discovery errors. A CLI
login alone does not supply native API credentials. Custom authoritative
catalogs remain unchanged.

## SESSION PICKER

The resume and fork pickers show sessions across providers. When the selected
session uses another provider, opening it automatically restores that provider
and its saved model. A notice explains the switch; press **Tab** before opening
to keep the current model instead, or Tab again to restore automatic switching.
The override is per session within the picker. **Shift+Tab** changes the sort order.
This does not change your saved provider defaults. Missing providers or saved
model metadata produce an error rather than silently using another model.

## WIRE FORMATS

Providers speak one of four wire formats:

- **Responses API** — `/v1/responses`.
- **Chat Completions** — `/v1/chat/completions`.
- **Anthropic Messages** — `/v1/messages` on `api.anthropic.com`.
- **LSD** (LLM Service Daemon) — native `/inference` endpoint. Select `wire_api = "lsd"`.

For HTTP providers, `wire_api = "auto"` tries Responses first and falls back
to Chat Completions on 404/405/501. The winning format is cached for the
session. Enabled WebSocket v2 selects Responses directly.

## EXAMPLES

### OpenAI ChatGPT context window

For GPT-5.6 Sol, Chaos uses the context window advertised by the provider
catalog by default:

```bash
chaos config set chatgpt_context_window '"catalog"'
```

The optional `observed-400k` preset applies to `gpt-5.6-sol` on the built-in
OpenAI ChatGPT OAuth route:

```bash
chaos config set chatgpt_context_window '"observed-400k"'
```

You can also persist either choice from the TUI:

```text
/context-window catalog
/context-window observed-400k
```

Run `/context-window` or `/context-window status` to show the active preset.
Changes made through the command apply to newly started Chaos sessions.

For `gpt-5.6-sol` on the built-in OpenAI provider, this selects a 400,000-token
window and automatic compaction at 350,000 tokens. It does not change other
models or providers. The provider's enforced context limit may differ from
the configured preset.

Explicit numeric settings are also available:

```bash
chaos config set model_context_window 400000
chaos config set model_auto_compact_token_limit 350000
```

An explicit `model_context_window` disables the named preset. An explicit
`model_auto_compact_token_limit` overrides the preset's 350,000-token
compaction point.

Before compaction, a continuity notice gives the agent a chance to save important
state. Use it for concise checkpoints; do not assume all history will remain in
context afterward.

A deferral extends the current pressure window by at most one reflex reserve
past the compaction limit (the smaller of the gap to the effective window and a
quarter of the limit), and never past the fixed safety ceiling. With a 1M
window and a 400k limit the warning arrives around 300k and a deferral may run
to 500k; the named ChatGPT preset keeps its 360k ceiling. Under
`model_auto_compact_token_limit_scope = "body-after-prefix"` the limit is
relative to a pressure-window baseline that is not persisted across processes,
so a deferral there keeps the window-derived safety ceiling instead.

To enable bounded agent control over compaction timing:

```bash
chaos config set agent_compaction_control '"bounded"'
```

The default is `"disabled"`. Bounded mode permits one deferral per pressure
window, not unlimited extension. The hard ceiling is the smaller of 90% of the
raw window and effective input capacity minus 20,000 tokens (360,000 for
`observed-400k`). Doing nothing retains automatic compaction.
Decisions survive resume, not forks.

### Protected context

A compaction summary keeps the gist of a session but not its exact words.
Use `protected_context_files` for any file that has to survive compaction
word for word, such as the agent's identity document or memory index:

```toml
protected_context_files = ["soul.md", "/home/agent/identity/memory/MEMORY.md"]
protected_context_max_bytes = 131072  # default; the cap covers all files together
```

Relative paths resolve against the session's working directory. The files are
read **once, when the session is created**. The snapshot is stored in the
session's meta record and sent as a developer section after
`developer_instructions`, in every initial context. That includes the context
rebuilt after each compaction, and the clamp replay. Editing a file later does
not change a running session. A resumed or forked session keeps the snapshot
it was created with. Fresh sub-agents do not read the files.

The section appears exactly once in the prompt. A fork removes the inherited
protected section before adding its own initial context, including when that
section came from a compaction checkpoint. Repeated forks do not multiply it.

A missing, unreadable, non-regular (a FIFO, device or socket) or non-UTF-8
file produces a startup warning and is
skipped. If the cap cuts a file short, the file is trimmed at a character
boundary, a warning names it, and the section is marked truncated. Files that
come after the cut are left out. The snapshot counts toward the compaction
limit. A host with a large stable prefix can measure only growth with
`model_auto_compact_token_limit_scope = "body-after-prefix"`.

### Terminal session titles

Chaos can mirror the active session's durable process name into the terminal
title. This lets terminals such as WezTerm display descriptive tab labels:

```bash
# Never emit terminal-title changes.
chaos config set terminal_title '"off"'

# Mirror names set with /rename or restored on resume. This is the default.
chaos config set terminal_title '"process-name"'

# Also let the current root agent name the session.
chaos config set terminal_title '"agent"'

# Optional idle identity marker is TUI presentation only.
chaos config set tui.terminal_title_icon '"✦"'
```

The optional idle icon prefixes both named sessions and the `new session`
fallback. It must be one grapheme cluster and no more than four terminal cells;
an empty string disables it.

In agent mode, keep an existing title when it still describes the primary work.

The title is the process name used by `/rename` and `chaos resume`. An explicit
`/rename` prevents the agent from replacing that name. Agent-generated names
must be distinct from other unarchived sessions.

Terminal-title updates are cleared when the TUI exits. Terminal configuration
may override their display.

### xAI (Grok)

Bundled — no config needed. Just export the key:

```bash
export XAI_API_KEY=xai-...
chaos --provider xai --model grok-4
```

The exact `api.x.ai` host exposes xAI's native `web_search` and
`x_search` server-side tools. Override the provider through
`chaos config set model_providers.xai.<field>`.

The Grok subscription proxy supports image input for Grok 4 chat models.
Coding models remain text-only unless discovery advertises vision.

After upgrading an existing subscription session, refresh its model catalog
with the session's `refresh_models` tool (`provider: "xai"`) before the next turn.
Alternatively, run the updated `chaos --provider xai models --refresh` against
the same Chaos home and runtime database, then restart the session. A restart
alone can reuse cached text-only capabilities.

Provider HTTP 402 (Payment Required) responses, including Grok Build balance
exhaustion, are reported as a non-retryable quota error (`UsageLimitExceeded`
in protocol events). Replenish the balance or switch providers before retrying.

### Anthropic (Claude)

Already built-in, but you can override its config:

```bash
chaos config set model_providers.anthropic \
  '{"name":"Anthropic","base_url":"https://api.anthropic.com/v1","env_key":"ANTHROPIC_API_KEY"}'
```

```bash
export ANTHROPIC_API_KEY=sk-ant-...
chaos --provider anthropic --model haiku
```

The Anthropic provider uses the Messages API at `api.anthropic.com`.
Five-minute prompt caching is enabled by default. Set
`CHAOS_ANTHROPIC_CACHE_TTL=1h` for the extended TTL or
`CHAOS_ANTHROPIC_CACHE_TTL=off` to disable caching.

### LSD

```bash
chaos config set model_providers.lsd \
  '{"name":"LSD","base_url":"http://localhost:8847","wire_api":"lsd"}'
```

```bash
chaos --provider lsd --model my-function
```

LSD has its own inference protocol — explicit `wire_api = "lsd"` required.

- A bare model is an LSD function; `provider::model` names a model.
- Within a turn, requests continue the LSD trip and send only new messages; a
  rewritten history or a lost trip is replayed in full.
- `chaos serve` speaks the same protocol, so `base_url` may point at another chaos.

### Z.ai (GLM)

Bundled as two separate providers — Z.ai runs distinct endpoints for
pay-per-token API access and the GLM Coding Plan subscription. Both
share the same `ZAI_API_KEY` env var; pick the provider that matches
your billing.

Pay-per-token (standard API):

```bash
export ZAI_API_KEY=your-key
chaos --provider zai --model glm-5.1
```

GLM Coding Plan (subscription):

```bash
export ZAI_API_KEY=your-key
chaos --provider zai-coding --model glm-5.1
```

Z.ai is the international brand for ZhipuAI's GLM models (GLM-5, GLM-5.1).

### Moonshot AI (Kimi)

Bundled as two providers with separate endpoints and credentials. No custom
provider configuration is required.

In the TUI, open `/accounts` and choose **Moonshot AI** for the pay-per-token
API or **Moonshot AI Coding** for a Kimi Code subscription. Both open API-key
entry with the corresponding key-creation instructions. Paste the key and
press Enter to save it in the configured credential store; environment
variables are not required. The two providers keep separate credentials.

Pay-per-token API:

```bash
export MOONSHOT_API_KEY=your-platform-key
chaos --provider moonshotai --model kimi-k3
```

Kimi Code subscription:

```bash
export KIMI_API_KEY=your-coding-key
chaos --provider moonshotai-coding --model kimi-for-coding
```

`moonshotai` uses `https://api.moonshot.ai/v1`; `moonshotai-coding` uses the international
Kimi Code endpoint, `https://api.kimi.ai/coding/v1`. Create the corresponding
key in the Kimi API Platform or Kimi Code console. These are separate billing
routes with separate credentials.

Both support function tools and native `web_search`.
Use `low`, `high`, or `max` effort; `none`/`minimal` map to `low`, `medium` to
`high`, and `xhigh`/`ultra` to `max`.

The pay-per-token Responses endpoint currently supports `kimi-k3`; other
models advertised by `/models` may require a different wire API. Kimi Code
model access depends on your subscription. Refresh the catalog with:

```bash
chaos --provider moonshotai models --refresh
chaos --provider moonshotai-coding models --refresh
```

Context windows and image/thinking capabilities are taken from the provider's
model catalog. For a regional endpoint, override the provider's settings and
use a key for that region.
For example, the China Kimi Code endpoint is:

```bash
chaos config set model_providers.moonshotai-coding '{
  "name": "Moonshot AI Coding",
  "model_family": "kimi",
  "base_url": "https://api.kimi.com/coding/v1",
  "env_key": "KIMI_API_KEY",
  "wire_api": "responses",
  "native_server_side_tools": ["web_search"]
}'
```

Protocol references:
`https://platform.kimi.ai/docs/api/responses` and
`https://www.kimi.com/code/docs/en/third-party-tools/codex.html`.

### DeepSeek

```bash
chaos config set model_providers.deepseek \
  '{"name":"DeepSeek","base_url":"https://api.deepseek.com/v1","env_key":"DEEPSEEK_API_KEY"}'
```

### Groq

```bash
chaos config set model_providers.groq \
  '{"name":"Groq","base_url":"https://api.groq.com/openai/v1","env_key":"GROQ_API_KEY"}'
```

### Ollama (local)

```bash
chaos config set model_providers.ollama \
  '{"name":"Ollama","base_url":"http://localhost:11434/v1"}'
```

No `env_key` needed — Ollama runs locally without authentication.

```bash
chaos --provider ollama --model llama3
```

### Other self-hosted servers

vLLM, llama.cpp, LocalAI, SGLang, NIM, and DGX Spark hosts are added with
one command, keyless by default:

```bash
chaos config set model_providers.local \
  '{"name":"Local server","base_url":"http://<host>:<port>/v1","wire_api":"chat_completions"}'
```

Server switches for structured tool calls, LAN access, wire format choice,
and troubleshooting are in [chaos-local-models(7)](./chaos-local-models.7.md).

## REFLEX

Use `/reflex` to configure judgment backends and save keys securely.
Test the configured action-risk backend with `/reflex test` or `chaos reflex test`.
See [chaos-reflex(7)](./chaos-reflex.7.md).

## CONFIGURATION

| Field | Required | Description |
|-------|----------|-------------|
| `name` | yes | Display name for logs and model selection |
| `base_url` | yes | Provider API endpoint |
| `env_key` | no | Environment variable holding the API key |
| `env_key_instructions` | no | Help text shown when the key is missing |
| `wire_api` | no | `"auto"` (default), `"responses"`, `"chat_completions"`, or `"lsd"`. Requests to `api.anthropic.com` use Messages. |
| `http_headers` | no | Static headers as `{ "Header-Name" = "value" }` |
| `env_http_headers` | no | Headers from env vars as `{ "Header-Name" = "ENV_VAR" }` |
| `query_params` | no | Query string parameters as `{ "key" = "value" }` |
| `request_max_retries` | no | HTTP retry limit (default: 4, max: 100) |
| `stream_max_retries` | no | Stream reconnect limit (default: 5, max: 100) |
| `stream_idle_timeout_ms` | no | Idle timeout in ms (default: 300000) |
| `supports_websockets` | no | Use Responses WS v2 (OpenAI: true; other providers: false by default). Set false to disable. |
| `experimental_bearer_token` | no | Bearer token or credential reference |

## TROUBLESHOOTING

**"env var not set"** — Export the API key variable listed in `env_key`.

**Provider returns errors** — Check that `base_url` points to the correct
API version endpoint. Most OpenAI-compatible providers use `/v1`.

**Timeouts on slow providers** — Increase `stream_idle_timeout_ms`:

```bash
chaos config set model_providers.slow.stream_idle_timeout_ms 600000
```

**Rate limiting** — FreeChaOS retries 429s automatically. Increase
`request_max_retries` if needed.

## FILES

- `~/.chaos/config.toml` - bootstrap: `storage_url` and `egress_url` only

## SEE ALSO

- [chaos-install.7](./chaos-install.7.md)
- [chaos-storage.7](./chaos-storage.7.md)
- [chaos-reflex.7](./chaos-reflex.7.md)
- [chaos-mcp.7](./chaos-mcp.7.md)
- [chaos-halluacinate.7](./chaos-halluacinate.7.md)
- [chaos-local-models.7](./chaos-local-models.7.md)
