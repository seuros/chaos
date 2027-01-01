# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).
Versions follow [VibeSemVer](SEMVER.md): `47.MAJOR.MINOR+SHA[-dirty]`. A MAJOR
entry means read this file before upgrading. A MINOR entry means you probably
should. The build identifies its source commit rather than a patch level.

## [Unreleased]

### Changed
- The Antigravity clamp now requires `agy` 1.1.15 or later and refuses an older
  one before the turn starts. Run `agy update`. (#258)

### Fixed
- Gemini sessions on the Antigravity clamp no longer compact too early. Their
  context load now comes from the turn's last model call, not from a running
  total for the whole conversation. (#257)

## [47.20.1] - 2026-12-30

### Added
- The HTTP monitor shows startup settings and MCP server instructions.

### Changed
- `chaos://man` now returns a sorted array of page URIs instead of an
  object with a `pages` field. Read a URI to get the page.
- File searches reuse the index, and the console skips offscreen rows when
  scrolling through long transcripts.

### Fixed
- On FreeBSD without `mac_gulag`, you can now approve individual shell
  commands that would otherwise need the sandbox. They run with your
  filesystem and network access. Headless sessions still block them. (#255)

## [47.20.0] - 2026-12-28

### Upgrade notes
- Install Bash before upgrading. Shell tools no longer accept shell overrides,
  and `exec_command` rejects unknown arguments.
- FreeBSD now uses [GULAG](sys/arch/freebsd/README.md) instead of Capsicum.
  Restricted filesystem access requires a matching kernel module and supervisor.
  GULAG is experimental and opt-in.

### Added
- Switch saved provider logins from `/account` or the CLI.
- Reflex supports OpenAI Decisions and remembers the selected backend.
- Planning tools can list workspaces and locate the current checkout binding.

### Changed
- SQLite and PostgreSQL cache journal history to speed up session resume.
- Headless sessions no longer offer `request_user_input` when nobody can answer.

## [47.19.3] - 2026-12-25

### Added
- The model can write its own Lua tools during a session (`scripting` tool
  group). They run sandboxed and reach other tools only through the session's
  normal approvals. Keeping one for later sessions needs your approval.
- Lua scripts can call other tools with `chaos.call`.
- Lua `chaos.on` hooks now run, on `session_start`, `before_turn`, `before_tool`,
  `after_tool` and `stop`. `before_tool` can refuse a call. An unknown event name
  now fails the script, and scripts that fail to load show a warning.
- `chaos://recall` reports the pinned embedding model's cache, readiness, and
  last preparation error. Operators can use `chaos recall prefetch` to stage the
  model and `chaos recall prefetch --offline` to verify it without network access.

### Changed
- Recall downloads its model in the background and asks callers to retry when
  ready instead of blocking the session. A cached model still loads right away.
- Unlocking the credential vault is faster at startup, once its next write has
  resealed it. Vaults under an operator-provided passphrase are unchanged.
- File search no longer rescans earlier matches as it discovers new files.
- `just install` and `just debug` now build `chaos` and `journald` together
  instead of compiling shared dependencies twice.

### Fixed
- `Up` and `Down` now recall prompts only from the current project across
  sessions and subdirectories. Outside a project, each directory has its
  own history.
- Chaos asks you to sign in again when a provider rejects a stored account.
- Long-lived MCP connections no longer keep every idle conversation in memory.
- Lua scripts can no longer outrun their time limit with `pcall` or coroutines,
  and one script can no longer use up another's memory.
- Automatic recall now covers the first message of a session.
- Interrupting a user shell command now terminates its process tree instead of
  abandoning the command's children. These commands no longer stop after an hour.
- Chat Completions turns now finish when the provider omits usage and leaves the
  stream open, instead of failing after the idle timeout.
- An unreachable OpenTelemetry collector no longer delays exit by up to a minute.
- Losing the terminal no longer turns an error message into a crash.
- Claude Code clamp reports `clamp_subscription_unavailable` with a billing
  link instead of a generic runtime error when Claude refuses the subscription.

### Security
- Project trust now fails closed if any directory decision cannot be read.
  A failed lookup can no longer inherit an earlier root grant (#146).

## [47.19.2] - 2026-12-21

### Changed
- Claude Code clamp now requires Claude Code 2.1.341 or later. Resuming a
  thread after switching accounts or API keys shares its history with the
  current account without prompting.

### Fixed
- Long sessions now account for pending input and limit large tool results
  before sampling. If xAI or vLLM rejects an oversized prompt, Chaos compacts
  the session and retries once (#242, #248).
- When a Responses turn hits its output limit, Chaos can continue once
  without replaying tools that already ran (#248).

## [47.19.1] - 2026-12-15

### Fixed
- Chat Completions backends that require a tool name on tool results,
  such as Kimi K3 on Unleashed API, no longer reject turns that follow a
  tool call.

## [47.19.0] - 2026-12-09

### Changed
- Recall embeds a memory's whole text, not its first 512 tokens. After
  upgrading, Recall stays off until the `recall_reindex` operator tool of
  `chaos serve --operator-token` re-embeds what is stored.

### Added
- Operator import of another agent's sessions and memories over
  `chaos serve --mcp` (chaos-import(7)). Imported sessions show up in
  `chaos resume`.

## [47.18.1] - 2026-12-02

### Added
- Unleashed API provider (`unleashed`), connected with a stored API key.
- A provider can hold several accounts: `chaos accounts --with-api-key
  --label NAME`, `chaos accounts list`, `chaos accounts use NAME` and
  `chaos accounts disconnect --label NAME`. Existing stored credentials
  keep working unchanged.

## [47.18.0] - 2026-11-29

### Changed
- **Breaking:** MCP server config takes `headers` instead of `http_headers`.
- MCP servers receive the sandbox state as its own notification and are no
  longer offered sampling.
- Built against ACP SDK 5, jiff 1, notify 9 and the current machine crates.

### Fixed
- A batch submission whose rollback stalls resumes rolling back after a
  restart.
- Batch submissions without polling no longer record poll steps as done.

## [47.17.2] - 2026-11-26

### Changed
- Headless sessions automatically accept single-checkbox MCP confirmation forms
  from Skipper and Dictator without answering requests for other user input.
- Skipper can stage and commit changes in a tracked submodule without staging
  its new revision in the parent repository.

## [47.17.1] - 2026-11-25

### Added
- Trusted projects auto-connect `mise mcp` unless explicitly configured.
- Trusted workspace-write sessions allow the mbx cache on macOS and Linux,
  plus the cache-agent socket on macOS when network policy permits.

### Fixed
- Machine recovery reports health without prompting the model for another turn.

## [47.17.0] - 2026-11-24

### Changed
- `chaos --version` reports a short Git SHA instead of a build timestamp,
  with `-dirty` when tracked changes are uncommitted.

### Fixed
- `apply_patch` rejects large `Add File` rewrites of existing files while
  accepting small edits.
- MCP resource reads can resolve the server when its name is omitted.
- Recall guidance is shown only on backends that support memory.

## [47.16.0] - 2026-11-23

### Added
- The vault unlock key can be provisioned as the systemd credential
  `chaos-vault-key`.
- `chaos review --uncommitted|--base|--commit "<instructions>"` focuses a
  review; instructions alone remain a custom review.
- Independently publishable `mcp-goals` 0.1.0: the `chaos/goals` wire types
  and goal lifecycle, shared by chaos and helmsman.

### Changed
- Claude Code clamp needs Claude Code 2.1.330 or later and says so when the
  installed CLI is older.
- A model stream or remote compaction stops retrying when the server asks to
  wait more than five minutes.
- Failed execution deliveries retry after a jittered delay instead of an exact
  power of two, so a fleet of them no longer retries in lockstep.
- Upgrading fails any spool submit that was interrupted while compensating: its
  saved state cannot resume. The error names the batch to cancel by hand.
- A `chaos serve` turn's tool calls stop at the request deadline, and shell
  timeouts never outlive it. Interactive turns keep their own timeouts.

### Fixed
- Provider reasoning appears in the Ctrl-T transcript after the reasoning item
  completes, unless `hide_agent_reasoning` is enabled (#209).
- Clamped Claude Code shows its account rate limits instead of going quiet at
  a limit, and keeps long silent streams open as long as the provider allows.
- A Claude Code clamped from inside another Claude Code session no longer
  inherits that session's identity or messaging credentials.
- On FreeBSD, chaos sees the machine's model, chassis, displays, each battery,
  ACPI thermal state and lid, instead of an anonymous host with one aggregate
  battery.
- On Linux the vault unlock key no longer lives only in the kernel keyring,
  which forgets it at reboot or when the login session ends. It is kept in the
  Secret Service or `$CHAOS_HOME/secrets/vault.key`, and a key found only in
  the kernel keyring is moved there on next use.
- Vault unlock errors name every key source and why it failed.
- Sandboxed commands on Linux can no longer reach the kernel keyring
  (`keyctl`, `add_key`, `request_key`, x32 included), whatever their network
  policy. Every restricted sandbox now refuses 32-bit compat binaries, as the
  network-restricted one already did.
- `chaos review` prints the review it ran, and exits non-zero when the review
  did not complete, instead of exiting 0 with no output.
- A due cron job runs once, not once per chaos process sharing the runtime
  database.
- An execution delivery that never succeeds dies after 32 attempts instead of
  retrying hourly forever; deliveries list their state and why they died. A
  dead delivery no longer blocks archiving its session.
- Machine recovery no longer flaps while a battery, disk or CPU reading
  hovers inside its recovery margin, and a wall-clock step no longer resets
  its stability window.
- A recovery checkpoint saved before a workspace or config change can never
  bind to a later warning episode. Recovery status and checkpoint observations
  report the live `episode` (null while healthy) instead of `generation`.
- A recovery observation the clock cannot order reads as unavailable instead
  of leaving the last phase, perhaps recovered, standing for it.
- A blocked machine recovery names the capacity it exceeds, battery or
  filesystem, instead of always blaming the filesystem.

## [47.15.0] - 2026-11-16

### Added
- Per-request tool guidance and warnings travel apart from the conversation,
  so an LSD trip continues across a turn's tool rounds.
- Anthropic models get the chosen reasoning effort, keep their signed thinking
  across tool calls, and end the turn on a refusal.
- `chaos serve` answers `POST /inference`, the native LSD protocol, so an LSD
  provider can point at another chaos.
- The LSD provider continues the gateway's trip within a turn, sends signed
  reasoning back, and replays the conversation when the trip is lost.
- The monitor shows each session's MCP servers, lit while one of their tools
  runs, and a server that fails to start.
- The monitor shows idle sessions too, and can switch to one machine's view.
- `chaos serve`'s monitor also shows the console, `chaos exec`, MCP and ACP
  processes of the same Chaos home, and with Postgres storage those on every
  machine sharing the database.
- `chaos serve`'s `/monitor` shows the resident live: a station map with each
  tool call moving to where it runs, dials for context, cache and limits
  (with pace), a needs-attention list, session lanes with each session's
  minions under it, and an activity feed.
- `CHAOS_AUTH_HOME` moves provider credentials into their own directory while
  sessions, history, settings, trust and hooks stay in `$CHAOS_HOME`, so one
  home can serve both API-key and subscription runs for the same provider. An
  invalid value fails config load instead of falling back. See
  [chaos-storage(7)](man/chaos-storage.7.md).
- Operator project trust tools on `chaos serve --mcp`: `trust_list` and
  `trust_show` read decisions; `trust_set` grants or revokes one project root
  only when the stored decision matches `expect` (a revoke stores a denial, so
  a manifest exported earlier cannot restore trust); `trust_export`,
  `trust_plan` and `trust_apply` carry an installation's granted and denied
  decisions through a manifest bound to the installation identity and a
  reviewed digest, re-checking every committed entry at commit. A grant that
  fails the grant guards is held, and `trust_apply` refuses while any grant is
  held unless the call allows a partial apply. The tools exist only on the
  HTTP endpoint and only with `--operator-token` (`CHAOS_OPERATOR_TOKEN`), a
  credential apart from the trigger bearer; stdio never lists them. This is the supported path for moving the same installation
  from SQLite to PostgreSQL without per-home onboarding. Decisions are not
  yet isolated per installation within one database: give each Chaos home its
  own database. See [chaos-trust(7)](man/chaos-trust.7.md).
- `chaos serve --mcp` now refuses to start when its shell environment policy
  would pass `CHAOS_BEARER_TOKEN`, `CHAOS_RECOVERY_TOKEN` or
  `CHAOS_OPERATOR_TOKEN` to commands or MCP
  servers, as `--sessions` already did.
- Project trust writes, onboarding included, now record a
  `configuration_events` row with path, before, after, installation and actor.
  Grants sit on the key hooks read (the Git root); denials reach paths grants
  cannot (`~`, deleted directories, and decisions stored below a root that
  appeared later); and reading trust no longer creates an installation
  identity.

### Security
- A project marked `untrusted` now gets the same read-only default sandbox as a
  project with no trust decision. It used to resolve to workspace-write, so
  denying a project nobody had decided on loosened its sandbox. Its approval
  policy stays `supervised`. Only a grant widens the default. Explicit
  `sandbox_mode` settings are unaffected.

### Changed
- The MCP client is the published `mcp-guest` 0.17, built on the shared `mcp-wire`
  protocol types, with `mcp-host` 0.24 on the server side.
- Anthropic requests use API version `2026-10-21`.
- Release `mcp-guest` 0.13.0 against `mcp-host` 0.19.0. `mcp_guest::protocol`
  re-exports `mcp-host` types, so applications that also depend on `mcp-host`
  must move to 0.19 together with it. Requests now emit `mcp.guest.request`
  spans through the application's `tracing` subscriber, and stdio shutdown
  closes the child's stdin so the server sees EOF.
- Update `mcp-host` to 0.20.0 and release `mcp-guest` 0.14.0 against it.
  `mcp-host` 0.20 follows `throttle-machines` 0.5 and `deadline-machines` 0.3,
  which chaos already used, so the 0.4 and 0.2 copies drop out of the build.
  The drivers still build against `mcp-host` 0.19.
- Token usage reports cache reads as `cache_read_input_tokens` everywhere:
  session history, `chaos serve` session usage and `chaos exec --json`, which
  drops its `cached_input_tokens` duplicate. Upgrading rewrites stored session
  history once; stop old writers first.
- `chaos serve`'s `/monitor` needs no token; set `--monitor-token` to require
  a viewer-only one when sharing it over an untrusted network.

### Fixed
- Anthropic user keys (`sk-ant-usr-…`) can be stored with `chaos accounts`, beside
  `sk-ant-api…` keys; OAuth, session and admin tokens are still refused.
- An Anthropic key stored with `chaos accounts` now works for turns and model
  discovery; before, only `ANTHROPIC_API_KEY` did.
- `chaos serve` `/inference` works on a fresh home: it fetches a provider's
  model catalog when none is cached.
- The monitor shows each machine's own health and limits, and a monitor that
  starts late still learns a machine is recovering.
- A monitor watching other machines keeps listening after the database drops
  its connection, instead of going quiet until restarted.
- The monitor keeps an exited process's sessions for ten minutes, so a short
  `chaos exec` run is still there when you look.
- Clamped sessions report the model Claude Code actually ran, not the configured
  slug, without warning that the request was rerouted.
- `chaos serve` refuses `-c clamp=…` instead of starting unclamped; a
  `clamp = true` meant for the console is still ignored there.
- The monitor files tools a clamped CLI calls by what they do, not as an MCP
  server named `chaos`.
- macOS's "fair" thermal state no longer counts as a machine warning, so
  ordinary build load stops parking agents. Warnings start at "serious".

## [47.14.8] - 2026-11-04

### Changed
- Power and disk warnings no longer wait the five-minute thermal recovery
  window before an opted-in wake. They recover after the new
  `machine_warnings.recovery_instant_seconds` (default 5); thermal keeps
  `recovery_stable_seconds` because cooling takes real time.
- Bump the driver submodules: `dictator` 0.28.0, `helmsman` 0.5.1, and
  `skipper` 0.10.0. All three now return structured MCP tool results, and the
  latter two build against `mcp-host` 0.19. Reinstall with
  `just install-drivers`.
- Commands run through bash when it is installed instead of the account's
  login shell. The new `shell` setting selects another shell by name or
  absolute path.
- The skipper driver installs as `skipper`. Re-register it with
  `chaos mcp add skipper -- skipper`.
- Update `mcp-host` to 0.18.0, `breaker-machines` to 0.22, `chrono-machines`
  to 0.10, `throttle-machines` to 0.4, `state-machines` to 0.34, and
  `behavior-machines` to 0.3.0; release `mcp-guest` 0.12.2 against the
  refreshed set.
- Update `mcp-host` to 0.19.0, matching the driver releases above.

### Fixed
- A turn no longer ends after a preamble message. `completed_item_is_answer_boundary`
  treated every assistant message as the final answer, so steered input was
  deferred and the turn finished mid-task. Chat-completions providers now tag
  text that arrives beside tool calls as commentary.
- `chaos://mcp` now reflects a project `.mcp.json` reload instead of the
  configuration the MCP server started with, and subscribers receive
  `notifications/resources/updated` when a management tool changes it.
  `resources/subscribe` was previously always rejected for built-in resources.
- Spawned commands no longer print `setlocale: LC_ALL: cannot change locale
  (C.UTF-8)`. The locale handed to child processes is probed against the host
  libc instead of being hardcoded to the glibc-only `C.UTF-8`, and an unusable
  inherited locale is corrected at startup.
- `chaos-console.log` and `chaos-accounts.log` no longer grow without bound;
  each keeps at most 10 MiB plus one `.1` backup.
- An unreachable runtime database is reported by host or path, with the
  setting that names it and how to repoint it.
- A SQLite database that was moved or deleted stops startup instead of being
  replaced by an empty one.
- Sandboxed interactive commands no longer fail when no `alcatraz` binary is
  installed on PATH.

## [47.14.7] - 2026-10-31

### Added
- Settings are stored per installation on top of the shared document. The
  console and `chaos config set` write to this installation; `-g` writes to
  the shared document. `chaos config get` shows the effective merge.
- `protected_context_files` (capped by `protected_context_max_bytes`, default
  128 KiB across all files) names files that are read once at session start,
  stored in the session meta record, and restored word for word in every
  initial context, including the one rebuilt after each compaction. Resume
  and fork keep the original snapshot; problems reading a file become startup
  warnings. See chaos-providers(7).
- Clamp sessions learn the model's context window from Claude Code's
  `result.modelUsage` and record it when the catalog has no entry for the
  slug, so the compaction reflex, auto-compaction and `compaction_control`
  work under clamp without a hardcoded model table. Explicit
  `model_context_window` and `model_auto_compact_token_limit` still win.
- MCP resource reads and subscriptions accept an optional `parameters` map
  with a URI template, using `mcp-host` 0.15 to percent-encode raw string values
  such as `github-actions[bot]` before sending the request.

### Changed
- Startup warnings name the cause: an unusable saved model says which account
  lacks credentials or the model, and an MCP server that fails to start reports
  `nothing is listening at <origin>` or `<origin> answered 401 Unauthorized`
  instead of the transport's error chain. The duplicate "MCP startup
  incomplete" line is gone.
- A compaction deferral (`compaction_control` `defer_once`) now extends at most
  one reflex reserve past the configured compaction limit instead of running to
  the window-derived safety ceiling, so a limit set well below the window (a
  400k limit on a 1M model: ceiling 500k, not 900k) keeps its meaning. The
  ChatGPT preset and catalog defaults keep their existing ceilings, and so
  does the `body-after-prefix` scope, whose limit is relative to a baseline
  that is not persisted across processes.
- Prefer major-only requirements for stable dependencies (including ACP,
  schemars, Tokio, and UUID), with exact resolved versions in `Cargo.lock`.
- Refresh workspace dependencies, including ACP 3.6, Tokio 1.54, ICU4X 2.4,
  resvg 0.49, LRU 0.19, and vt100 0.18. Caches allocate lazily; terminal tests
  use native scrollback-aware resizing. Remove unused dependencies and enable
  Rust-version-aware dependency resolution.
- Use unicode-width 0.2.3's native halfwidth sound-mark measurements, removing
  the compatibility adjustment that would now double-count their columns.
- ACP 3.6 validates initialization negotiation inside the SDK; incompatible
  replies surface as protocol errors and still close the transport.
- Keep OpenTelemetry on 0.32 and `time` on 0.3.47 to match Rama 0.4's APIs
  and exact version requirements.

### Fixed
- A saved model the current installation cannot use no longer aborts startup;
  the session starts on the active provider's default model with a warning.
- Concurrent first starts on one home could read a half-written installation
  id.
- `/mcp` omits resource and resource-template sections for servers that do not
  advertise the MCP `resources` capability, rather than showing `(none)`.

## [47.14.6] - 2026-10-27

### Added
- `hook_output_limit_kib` config key: the per-stream cap on hook stdout/stderr,
  default 128 KiB as before. A stream over the cap fails the hook rather than
  being truncated, which silently dropped a session-start hook's whole
  `additionalContext` once a resident's identity and journals outgrew 128 KiB.
  Installs that inject large context raise the key; nothing changes for the rest.

### Fixed
- `/mcp` uses shared connection-manager startup state instead of configuration
  enablement. Failed, cancelled, and uninitialized servers are hidden; ready
  servers show `connected` and pending servers show `starting`, even when no
  tools or resources are available.

## [47.14.5] - 2026-10-24

### Fixed
- Resumed sessions no longer inherit a permanently closed background-wake
  policy from the previous session's shutdown. Operator input can re-enable
  automatic wakes, including opt-in machine-recovery wakes. Live shutdowns
  remain irreversible, unattended recovery still excludes closed sessions,
  and saved machine-recovery waits are not replayed.

## [47.14.4] - 2026-10-22

### Fixed
- `/model` and ACP share a catalog spanning authenticated provider accounts,
  with account-qualified selections and provider-isolated credentials,
  metadata, and transports.

## [47.14.3] - 2026-10-21

### Added
- Raw macOS IOPM return code/warning level and NSProcessInfo thermal state
  in `chaos://machine` under `machine.thermal.macos`, so sessions reporting
  different merged thermal states can identify the source without changing
  warning or recovery policy.
- ACP slash-command discovery and native dispatch for session controls,
  compaction, reviews, renaming and stored custom prompts. Custom prompt
  argument expansion is shared with the console; console-only UI actions
  are not advertised.
- ACP editor-backed single-file creation, with existing-parent policy and
  identity checks, confirmed absence on disk and in the editor, and native
  approval. Creation never falls back to a disk write or retries an
  unacknowledged client write.

### Fixed
- Resuming a conversation restores acknowledged tool-group activation,
  including web-search declarations required to replay native search history.
  Failed, incomplete, or malformed activation calls are not replayed.
- Provider "response protection is unavailable" errors use retryable
  service-unavailable handling instead of generic stream-disconnect errors.
- Native session renaming targets the session's mounted runtime store rather
  than the first store mounted in the process.

## [47.14.2] - 2026-10-20

### Fixed
- Unconfigured or unavailable reflex checks no longer block MCP calls or add
  approval prompts; ordinary tool approval and sandbox rules still apply.
- ACP request timeouts no longer close established connections or replay
  requests. Permission deadlines deny access; uncertain editor writes still
  invalidate their session.

## [47.14.1] - 2026-10-20

### Added
- ACP model/mode selectors and durable session list/load/resume, with public
  history replay and native policy checks before restoring a session.
- Capability-negotiated editor text reads and approved single-file text
  updates through ACP, including unsaved text and bounded client requests.
- Optional `acp-host` backend hooks for session controls, durable sessions,
  and typed editor text access.

### Fixed
- ACP cancellation keeps sessions busy until cleanup joins; uncertain prompts
  and unacknowledged editor writes invalidate the session without retries or
  falling back to disk writes.

## [47.14.0] - 2026-10-20

### Removed (MAJOR: read before upgrading)
- TOML is no longer a configuration source. `/etc/chaos/config.toml` and
  project `.chaos/config.toml` files are not read. `$CHAOS_HOME/config.toml`
  is a strict two-key bootstrap file (`storage_url`, `egress_url`); any other
  key stops startup with the `chaos config set` command that replaces it.
- `chaos config migrate` and the TOML-to-database migration path. Settings
  already in the database are unaffected.
- The `sqlite_home` bootstrap key and the `CHAOS_SQLITE_HOME` environment
  variable. Name the SQLite file in the storage URL instead
  (`sqlite:///path/chaos.sqlite`); `CHAOS_STORAGE_URL` is the only storage
  environment variable.
- IPC: `ConfigLayerSource::{System, User, Bootstrap, Project}`, the `filePath`
  fields on config write requests/responses, and the `configLayerReadonly`
  error code.

### Changed
- Storage is never chosen silently. Every command requires `storage_url` or
  `CHAOS_STORAGE_URL`; the console runs first-run setup when neither is set,
  everything else exits with setup instructions.
- `chaos config export` prints JSON and `chaos config import` reads JSON.
- Administrator network constraints come only from
  `/etc/chaos/requirements.toml` (`[experimental_network]`).
- File-based `rules/*.decrees` and `agents/` come from two places only:
  `/etc/chaos` (rules may grant) and trusted project `.chaos` folders
  (restrictions only). The user's own rules and roles are database rows
  (`chaos rules`, `chaos agents`); `$CHAOS_HOME/rules` and
  `$CHAOS_HOME/agents` are not read.

### Added
- `chaos acp` exposes native Chaos sessions to ACP editors over stdio,
  including continued conversations, streamed text/tool activity, once-only
  approvals and cancellation. Existing provider accounts, project trust,
  instructions and sandbox policy remain kernel-owned.
- Independently publishable `acp-host` 0.1.0: bounded stable ACP v1 hosting
  over caller-owned Tokio streams using the official SDK, with no Chaos
  runtime dependencies.
- Editor MCP declarations select matching enabled Chaos registrations;
  unregistered commands or mismatching arguments/environment are rejected.
  Disconnect and uncertain cancellation fail closed without replaying work.
- `docs/getting-started.md`: database provisioning (PostgreSQL recommended),
  first run, headless bootstrap, first provider.
- `chaos agents list|show|import|export|remove|enable|disable`: agent role
  documents live in the runtime database. `$CHAOS_HOME/agents/` and
  `/etc/chaos/agents/` are no longer read; trusted project `.chaos/agents/`
  files still overlay stored roles.
- `chaos rules list|show|import|remove`: your exec-policy rules live in the
  runtime database as named documents and can only restrict; importing an
  `allow` decision is refused. `$CHAOS_HOME/rules/` is no longer read.
  Administrator `/etc/chaos/rules` and trusted project `.chaos/rules` are
  unchanged.
- `chaos modes` and `chaos prompts` (`list|show|import|export|remove|enable|
  disable`): custom collaboration modes and `/prompts:<name>` documents live
  in the runtime database. `$CHAOS_HOME/modes/` and `$CHAOS_HOME/prompts/`
  are no longer read. A stored mode that fails to parse is skipped with a
  warning instead of failing session start.
- `chaos themes` and `chaos scripts`: custom `.tmTheme` syntax themes and
  halluacinate Lua scripts live in the runtime database. `$CHAOS_HOME/themes/`
  and `~/.config/chaos/scripts/` are no longer read. Project `.chaos/scripts/`
  now load only when the project is trusted; previously any clone's scripts
  ran at session start.

### Fixed
- `chaos rules import`/`remove` bind the write to the settings revision read
  before the rules document, so two concurrent edits can no longer silently
  drop one another's restriction; the loser gets a revision conflict.
- `chaos themes import` validates with the tmTheme loader the console uses,
  so an import that succeeds is a theme that appears; a bad replacement
  leaves the stored theme untouched.
- Applying a stored agent role no longer drops the other stored roles from
  the resulting config, so nested agents can still select them.
- The message-history generation token now reads the SQLite file name from
  the open connection, so a storage URL outside ChaOS home still rejects
  stale history after the file is recreated.
- Compatible endpoints that accept one system block (self-hosted servers
  with strict chat templates) now receive every `developer`/`system`
  instruction hoisted into that block, in order, on both wire formats.
  47.13.2 relabeled instructions that arrived after the first user turn as
  `user` messages, so permission and mode changes reached the model as if
  the human had typed them.
- The workspace minimum Rust version remains 1.99, matching the toolchain
  pinned through `mise` and `rust-toolchain.toml`.
- PostgreSQL mounts now enforce the same per-partition log retention as
  SQLite; previously only time-based cleanup ran.
- The message-history log id on PostgreSQL changes when the table is
  rewritten, matching the SQLite inode semantics, so a stale client cursor
  cannot survive a reset.
- `chaos_journald` (SQLite) heartbeats and releases a lease inside one
  transaction; a stale owner can no longer extend or delete a lease another
  owner acquired in between.
- Machine status no longer probes free space on the SQLite directory when the
  mounted backend is PostgreSQL, and the model catalog cache logs the real
  backend instead of a filesystem path.

### Removed
- The evicted memory-consolidation and backfill tables' SQLite-only code in
  `chaos-proc` (no caller on either backend) and the unused `chaos-daemon`
  crate. Migration `0023` drops the orphaned `stage1_outputs`, `jobs`, and
  `backfill_state` tables on both backends.
- `Config.sqlite_home` is now `Config.storage_home`: a mount-registry key on
  every backend, the SQLite directory only under SQLite.

## [47.13.2] - 2026-10-11

### Added
- `chaos-local-models(7)` manual: self-hosted OpenAI-compatible servers (vLLM,
  Ollama, llama.cpp, LocalAI, SGLang, NIM, DGX Spark) as providers,
  with the structured tool-call switch for each backend.

### Fixed
- Keyless custom providers over `wire_api = "chat_completions"` no longer fail
  with "No credentials found for provider"; no `Authorization` header is sent
  when neither `env_key` nor a bearer token is configured.
- Self-hosted Responses and Chat Completions endpoints receive one leading
  system block: leading instruction items fold into it and later ones are sent
  as user messages, so strict chat templates (Qwen3.6/3.8 under vLLM) no longer
  reject requests with "System message must be at the beginning".

## [47.13.1] - 2026-10-10

### Added
- `chaos update` installs the latest GitHub release after confirmation,
  verifying its SHA-256 and the complete binary bundle before atomically
  replacing it. Only GitHub release builds include it; Nix, cargo, and source
  installs are refused. Package builds omit it unless `self-update` is enabled.

### Fixed
- Update the workspace to `mcp-host` 0.8.0 and remove redundant payload copies
  across MCP parsing, notifications, catalog/cache conversion, context
  distillation, and UI rendering. Reuse bounded stdio buffers without losing
  partial frames on cancelled reads.
- Share encoded provider payloads across retries, serialize WebSocket requests
  by borrowing, and avoid redundant history, Markdown, and journal allocations.
- Reconnect ChatGPT subscription WebSockets before lazily activating native web
  search on a socket initialized without it, avoiding hosted-tool authorization
  failures without replaying requests or disabling search.
- Keep ChatGPT subscription web search text-only when its catalog advertises
  unsupported image search, avoiding `rustponsesapi` turn failures without
  changing public API or custom-endpoint search capabilities.
- `chaos://models` and `refresh_models` emit `input_modalities` when a catalog
  preset advertises image input, so hosted vision is visible in the model-facing
  catalog instead of only in the cache.

## [47.13.0] - 2026-10-07

Recall requires a PostgreSQL VFS mount with pgvector. The first activation needs
network permission unless the pinned model is already cached under `chaos_home`.
Changing models requires explicit reindexing.

### Added
- Native recall tools for scoped memory search, explicit storage and deletion,
  permission-checked source opening, and receipt-gated use reinforcement.
  Project and session memories are isolated; shared global search is opt-in.
- Local Model2Vec embeddings and concurrent semantic/lexical retrieval through
  Bonsai, with reciprocal-rank fusion, scoped deduplication, cancellation,
  deadlines, and degraded results when one retrieval branch fails.
- Opt-in automatic memory previews, treated as untrusted data. Reading a memory
  does not reinforce it; explicit use is bounded and protected against replay.
- Lazy, process-shared model preparation with pinned, verified artifacts.
  Downloads honor network grants and configured egress across redirects;
  verified cached models work offline. No sidecar or remote embedding service.

### Changed
- Consolidate terminal, multiplexer, SSH, and display detection.
- Headless builds no longer identify the terminal emulator.

### Fixed
- Desktop notifications inside tmux.
- Provider API keys with surrounding whitespace in the environment.
- Continue reading legacy `unified_exec` model catalog metadata and
  `unified_exec_startup` / `unified_exec_interaction` journal events after the
  exec rename. Newly serialized data retains the canonical `exec` names.

## [47.12.0] - 2026-10-05

### Added
- Inline Mermaid diagrams in assistant replies, rendered locally in the
  background. Terminal graphics support includes Ghostty/Kitty through tmux and
  inline image transport over SSH. The scrollable chat viewport keeps the
  composer pinned, while transcripts, copying, and fallback rendering preserve
  diagram source.
- Markdown bodies for plans and tasks, append-only clarifications, and explicitly
  requested background consolidation using a model chosen from the catalog.

### Fixed
- Keep long plans scrollable with the mouse wheel and paging keys while the
  "Implement this plan?" prompt stays open, without changing its selection or
  dismissing it.

## [47.11.0] - 2026-10-04

### Added
- Database-backed workspaces, multi-project plans, and nested tasks with immutable
  short references, independent ordering, cancellation, revision checks,
  idempotent mutations, and append-only history. PostgreSQL supports shared
  multi-machine plans and a separate dependency DAG; SQLite supports local nesting.
- Operator-facing `chaos workspace` and `chaos plan` commands, installation-local
  checkout bindings, and explicit session attachments restored from the database
  on resume.
- NixOS support: a flake (`nix profile install github:seuros/chaos`) building
  the release binary set against the pinned `rust-toolchain.toml` toolchain,
  plus a `nix develop` shell with the native build prerequisites.
  `install.sh` now detects NixOS and points at the flake instead of
  installing glibc-linked binaries that cannot run there
  (`CHAOS_ALLOW_NIXOS_BINARY=1` overrides for `programs.nix-ld` users).

### Fixed
- Compact model-facing JSON from `chaos://machine`, Skipper tools, Helmsman skill
  resources, and Dictator tools instead of spending model context on indentation.
- Wire IPC `ListModels` requests to correlated, local-only catalog responses
  without starting a model turn or persisting catalog data in session history.
- Honor custom CA bundles and client certificate/private key pairs in OTLP
  HTTP exporters for logs, traces, and metrics. Invalid TLS files or incomplete
  or mismatched mTLS identities now fail exporter initialization.

### Changed
- Expose plan authoring only in Plan mode and compact progress tools only when
  an execution-mode session has an attached plan. Render planning instructions
  and schemas from the mounted database's capabilities.
- Render committed plan snapshots with stable task references, nesting, statuses,
  and revisions in the terminal UI and JSONL output.
- Consolidate managed sessions and one-shot process execution under `exec`, retaining
  PTYs, pipes, stdin, background tracking, direct argv, hard timeouts, and cancellation.
  Shell model metadata now uses `exec`; execution-source tags are `exec_startup` and
  `exec_interaction`, without compatibility aliases. Tool names `exec_command` and
  `write_stdin` are unchanged.
- Replace FFF-backed file-search sessions with a single root-scoped walker and
  local fuzzy ranking. Content grep uses byte regexes and ignore-aware traversal
  without a Git backend or external binary.

### Removed
- The transcript-only `update_plan` tool and legacy todo-list output. Finishing
  a model turn no longer fabricates plan completion.
- `fff-search` and its transitive `git2`/vendored-libgit2 dependency.

## [47.10.2] - 2026-10-03

### Added
- Automatic terminal-title attention markers alternating between `◻` and `❏`
  for pending approvals, permission requests, user-input questions, and MCP
  elicitation, including queued and background-agent requests. These markers
  are built-in, with no override. Attention takes precedence over working and
  idle markers, restoring the normal title when requests are answered or
  cancelled.
- MCP Apps `ui://` resource discovery and reads with typed tool UI metadata,
  HTML decoding, and validated sandbox metadata. Terminal clients continue not
  to advertise Apps rendering support.

### Changed
- Animate working terminal titles through the built-in `◰`, `◱`, `◲`, and `◳`
  markers, with no activity-animation toggle.
- Update `mcp-host` and its macros to 0.6.0 and `mcp-guest` to 0.11.0.

### Removed
- The `tui.terminal_title_working_icon` override; working and attention
  activity markers are built-in rather than configurable replacements.
- Obsolete steer-mode test shim, redundant shell runtime backend selection, and
  the unused `ConversationPathResponseEvent` type.

## [47.10.1] - 2026-10-02

### Added
- Payload-free direct-child lifecycle updates in `chaos exec --json`, independent
  of collaboration tool results. Failed initialization does not create a pending
  child entry.

### Changed
- Replace hand-rolled kernel, UI, and HTTP transport lifecycles with the existing
  `state-machines` crate while preserving persisted state formats and recovery
  behavior.
- Update the Skipper driver to 0.4.0 with PR watching, discussion/list resources,
  and workspace metadata. Building the driver now requires Rust 1.99.
- Replace the Git fork dependencies for `ratatui-hypertile` and
  `ratatui-hypertile-extras` with their upstream crates.io 0.4.2 releases,
  adapting to the palette API while preserving pane filtering and selection handling.

### Fixed
- Resolve patch scenario fixtures relative to their own crate for reliable QA
  runs.
- Keep request-only runtime guidance and machine warnings out of native resume
  checkpoints, preserving Claude and Antigravity tool history across turns while
  still delivering current guidance on every request.
- Update prompt-caching tests to verify request-local guidance separately from
  the canonical conversation prefix.

## [47.10.0] - 2026-10-01

Upgrading: integrations must use `user_turn` with `vfs_policy` and
`socket_policy`. Legacy session records using `sandbox_policy` or compaction
records without `replacement_history` are no longer supported.

### Changed
- Simplified built-in model guidance and limited terminal formatting instructions
  to interactive TUI sessions.
- Mouse-wheel and keyboard paging now scroll output directly in the chat pane,
  keeping the composer and other panes visible instead of opening the transcript.
  Incoming output preserves the reading position; `End` or `Esc` resumes following
  live output, while `Ctrl+T` explicitly opens the transcript viewer.
- Resuming a session already in use now shows a concise message with retry
  guidance instead of nested journal errors; diagnostic details remain in logs.

### Removed
- Legacy `user_input` submissions; callers must send `user_turn` with turn context.
- The single `sandbox_policy` field in `user_turn`; turn submissions now carry
  `vfs_policy` and `socket_policy` directly, preserving fine-grained restrictions.
- Sandbox aliases and the single `sandbox_policy` field in stored turn contexts
  and session-configured events. Both `vfs_policy` and `socket_policy` are required.
- Compaction records without `replacement_history`. Old records are rejected;
  no replay fallback or automatic migration remains.
- Deprecated raw configuration loading, automatic personality migration, PTY
  type aliases, and the unused ConPTY support shim.

## [47.9.0] - 2026-09-30

Upgrading: already-migrated credential vaults continue to work unchanged.
If credentials still use the pre-47.8 per-item Keychain store, stop ChaOS and
run `chaos config migrate-secrets` with **47.8.x before installing 47.9.0**, or
re-enter credentials in the new version. See the
[upgrade guide](README.md#upgrading-to-4790).

### Added
- Explicit `chaos hooks --yes` operator provisioning without a terminal prompt,
  including disabled legacy import followed by deliberate enabling.
- Opt-in `hook_approval_policy = "automatic"` for unattended native hook-tool
  management. Human elicitation remains the default; revision checks,
  installation-local grants, project trust, and execution sandboxing are unchanged.

### Fixed
- Agent-role application preserves the parent's hook approval policy, preventing
  trusted project roles from enabling automatic hook authorization.
- Bound the turn task's inline future size when loading database hooks, avoiding
  worker-thread stack overflows. Keep integration-test homes and working
  directories alive for lifecycle hook resolution.

### Removed
- `chaos config migrate-secrets` and the legacy settings, MCP, and provider
  Keychain import paths, including import-only vault APIs. No alias or runtime
  fallback remains. The separate `chaos config migrate` settings command is
  unchanged.

## [47.8.0] - 2026-09-29

Upgrading: stop older ChaOS processes and run `chaos config migrate-secrets`
with the new binary before restarting. The one-time import may prompt for each
legacy Keychain item. It preserves credential references and MCP approval
identities; normal operation never falls back to those legacy items. Do not run
older binaries against the upgraded vault. See
[credential vault migration](docs/database-configuration.md#credential-vault-and-macos-prompts).

### Added
- Explicit, retryable `chaos config migrate-secrets` command. Source Keychain
  items are retained for recovery; retries never overwrite live credentials or
  resurrect deleted ones. This command will be removed in **47.9.0**; migrate
  with **47.8.x** before upgrading further. See the
  [upgrade guide](README.md#upgrading-to-4790).

### Changed
- Settings, MCP credentials, named secrets, and provider auth in `keyring`/`auto`
  mode share one encrypted vault per ChaOS home, with one OS-held unlock key
  cached per process.
- Vault schema v2 uses process-shared snapshots, cross-process write locking,
  atomic owner-only writes, and deletion records that preserve logout across
  migration retries. Back up both the encrypted vault and its unlock key.

### Removed
- Plaintext fallback for provider `auto` auth. If it previously used
  `auth.json`, explicitly select `file` mode or reconnect the account into the
  vault. The existing default `file` mode and `ephemeral` mode are unchanged.
- FreeBSD onboarding's plaintext connection-URL fallback. Use `env:VARIABLE`
  when the OS credential store is unavailable.

## [47.7.1] - 2026-09-28

### Added
- Optional `case_sensitive` control for `grep_files`, using fff-search 0.11's
  explicit case modes while preserving smart-case matching by default.

### Changed
- Upgrade gix to 0.88 and use structured error classification to distinguish
  missing references, invalid inputs, and other Git failures.
- Refresh Cargo dependencies, including bonsai-bt 0.14, mcp-host 0.5.3, and
  usage-rs 6.12.

## [47.7.0] - 2026-09-28

### Added
- Database-backed lifecycle hooks for `session_start`, `before_turn`, and `stop`,
  with global and project scopes in SQLite/PostgreSQL. See
  [chaos-hooks(7)](man/chaos-hooks.7.md).
- Interactive `chaos hooks` management and optional atomic file import with
  hooks disabled by default.
- `chaos://hooks` resources and revision-checked `hooks_*` tools requiring human
  elicitation for every mutation, including disable and delete.
- Installation-local execution approvals, lifecycle refresh, sandbox enforcement,
  bounded output, and process-group cleanup on timeout or cancellation.

### Changed
- Built-in resource tools are available without external MCP servers.

## [47.6.0] - 2026-09-23

Upgrading: the model loses its git tools until skipper is installed and
registered. Install `skipper-mcp` (`just install-skipper` or the installer at
https://github.com/seuros/skipper), then run `chaos mcp add skipper -- skipper-mcp`.
See the Drivers section of `man/chaos-install.7.md`.

### Added
- `drivers/skipper` submodule: MCP driver for local git and GitHub, GitLab,
  Gitea, and Forgejo read access.

### Removed
- In-tree `git_*` tools and the `git` / `git-write` tool groups. Local git
  access for the model now comes from skipper.
- `git://branches` resource template.

[Unreleased]: https://github.com/seuros/chaos/compare/v47.14.6...HEAD
[47.14.6]: https://github.com/seuros/chaos/compare/v47.14.5...v47.14.6
[47.14.1]: https://github.com/seuros/chaos/compare/v47.14.0...v47.14.1
[47.14.0]: https://github.com/seuros/chaos/compare/v47.13.2...v47.14.0
[47.13.2]: https://github.com/seuros/chaos/compare/v47.13.1...v47.13.2
[47.13.1]: https://github.com/seuros/chaos/compare/v47.13.0...v47.13.1
[47.13.0]: https://github.com/seuros/chaos/compare/v47.12.0...v47.13.0
[47.12.0]: https://github.com/seuros/chaos/compare/v47.11.0...v47.12.0
[47.10.0]: https://github.com/seuros/chaos/compare/v47.9.0...v47.10.0
[47.9.0]: https://github.com/seuros/chaos/compare/v47.8.0...v47.9.0
[47.8.0]: https://github.com/seuros/chaos/compare/v47.7.1...v47.8.0
[47.7.1]: https://github.com/seuros/chaos/compare/v47.7.0...v47.7.1
[47.7.0]: https://github.com/seuros/chaos/compare/v47.6.0...v47.7.0
[47.6.0]: https://github.com/seuros/chaos/releases/tag/v47.6.0
