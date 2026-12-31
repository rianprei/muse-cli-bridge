# muse-cli-bridge

One CLI that puts the three existing ways of talking to muse.ai behind a single
interface: the official Muse Code CLI, the personal Muse agent over Noise-XX,
and the browser-CDP bridge (`muse-bridge`). It speaks OpenAI Chat Completions,
Anthropic Messages, MCP over stdio, and passes ACP straight through to `muse acp`.
It also ships a web-faithful local TUI, the full 42-command surface plus the
402-method `raw` gateway escape hatch, a tool/hook/automation extension layer,
and an optional device-local registration.

The browser-CDP engine is optional and expects a separate `muse-bridge`
checkout/service when used. This project does not create new credentials and it
never prints a token, cookie or password value.

## Quick start

```bash
muse-cli-bridge tui --pro
```

That is the only command you need. The TUI starts the **local device daemon
inside its own Rust bridge process** at launch when this PC is enrolled,
shows the link as `device online` in the status bar, lists real pending device
approvals (command/path detail) in the `Aprovações` panel, and lets you
Aprovar/Negar each one there. The `Configurações` panel shows and edits the
workspace roots the daemon is allowed to touch, and the status bar shows the
workspace count. It shuts the link down cleanly when the TUI exits. A private
0600 pid/node lock prevents a second link with the same node id from
registering; a live owner is skipped with a fixed log line, never killed.

Everything else in this document is optional. See **Advanced** below for the
scripting/debugging commands — you do not need `device daemon`,
`device approvals`, `device approve` or `device autostart` for the normal TUI
experience.

## Install

Rust stable is the only build requirement. From the repository root:

```bash
cargo build --release --workspace
./target/release/muse-cli-bridge doctor
```

The test suite is fully offline: no login, no browser account, no network.

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

### Android / Termux

The workspace builds natively on Termux (aarch64, bionic). Two small vendored
patches are applied through `[patch.crates-io]` in `Cargo.toml`:
`vendor/termios` and `vendor/serial-unix` (used by `portable-pty`) carry the
`target_os = "android"` cfg, and `bridge-device`'s abstract-socket notify
uses `std::os::android::net::SocketAddrExt` on Android.

Device-host commands keep their JSON contracts and bind to Android tools:

| Command | Android backend |
| --- | --- |
| `system.info` | `getprop`, `uname -r`, `CLOCK_BOOTTIME`, plus an `android` block |
| `battery.info` | `termux-battery-status` (falls back to sysfs, then `present:false`) |
| `disk.info` | toybox `df -P -k`, fstype from `/proc/mounts` |
| `journal.tail` | `$PREFIX/var/log/sv/<unit>/current` (svlogd), else `logcat -d -t N` |
| `service.status` / `service.restart` | runit: `sv status|restart $PREFIX/var/service/<unit>` (self-restart refused) |
| `clipboard.get` / `clipboard.set` | `termux-clipboard-get` / `termux-clipboard-set` |
| `notify.send` | `termux-notification` when `notify-send` is absent |
| `window.list` | `dumpsys window` (`mCurrentFocus`/`mFocusedApp`; unavailable for untrusted apps) |
| `screen.capture` | `screencap -p <file>` (fails honestly without capture permission/root) |
| TUI clipboard / browser open | `termux-clipboard-set`, `termux-open-url` |
| automations shell | `/system/bin/sh` |

`device autostart` writes a runit service at
`$PREFIX/var/service/muse-cli-bridge/` (`run` + `log/run` → `svlogd -tt
$PREFIX/var/log/sv/muse-cli-bridge`). When runit (`termux-services`) is not
installed it falls back to `~/.termux/boot/muse-cli-bridge-device.sh`
(Termux:Boot) with a best-effort `termux-wake-lock`. Status reports
`manager: "runit" | "termux-boot"`. The optional HTTP server is a separate
service; keep its directory named `muse-cli-bridge-http` so it does not
collide with the headless daemon unit.

```bash
cargo build --release --workspace
install -m 0755 target/release/muse-cli-bridge "$PREFIX/bin/muse-cli-bridge"
muse-cli-bridge doctor
```

Android/Termux lacks systemd, journald, `wmctrl` and GNU `df`; the backends
above require `termux-api` (Termux:API app) for clipboard, notifications and
battery, and `termux-services` for runit service control.

## Check your setup

```bash
muse-cli-bridge doctor
```

The report lists each engine's health status and whether its credential file is
present with mode `0600`. It reports metadata only — never file contents. Example:

```
official: missing_auth - run: muse login
noise: ok
cdp: degraded - no accounts configured; log in via the muse-bridge dashboard
```

Credentials are reused, not copied:

| Engine | Credential |
| --- | --- |
| `official` | `~/.config/muse/auth.json` (Meta account — opt-in only, mode `0600`) |
| `noise` | `~/.config/muse-cli/cookies.txt` (muse.ai login — the default, mode `0600`) |
| `cdp` | `../muse-bridge/data/accounts.json` (optional CDP engine; add accounts via that dashboard, mode `0600`) |

## The three engines

| Engine | How it works | Capabilities | When it is chosen |
| --- | --- | --- | --- |
| `official` | Spawns `muse exec --json` and streams its MSP/JSONL events (Muse Code, Meta account) | `code`, `chat` | Only with explicit `--engine official` |
| `noise` | Private Noise-XX gateway to the personal **muse.ai** agent: sessions, goals, ideas, feed | `chat`, `code`, `goals`, `ideas`, `feed`, `sessions` | Default for chat and code; also personal-agent intent (`goal`, `idea`, `feed`, `minha sessão`, `what did I ask muse`) |
| `cdp` | Reuses `muse-bridge` services/HTTP: account pool, image and video generation | `chat`, `image`, `video`, `multi_account` | Media or multi-account intent (`image`, `video`, `multi-account`, `imagem`, `foto`, …) |

Health is probed before each stream. A failing engine falls back to the next
healthy one and the switch is marked in the stream. An explicit `--engine` is
fixed: no fallback, and an unhealthy engine returns HTTP 503.

Inspect a decision without running a prompt:

```bash
muse-cli-bridge route --explain "refactor this Python function"
# official: default-code
```

Policy is optional: `~/.config/muse-cli-bridge/routes.yaml` can reorder rules
and the engine preference list. Explicit engine selection always wins.

```yaml
rules: [explicit, capability, personal, code]
engines: [official, noise, cdp]
```

### Noise `chat.send`

The Noise engine maps `chat.send` to the vendored `chat.stream` gateway
route with a send-then-poll-history fallback. Proven live 2026-12-25:
auth, websocket upgrade, Noise XX handshake, sessions read and a real
chat reply in 3s. Tests never attempt a live call or touch a real
credential value.

### Suspended-VM auto-wake

A suspended personal VM shows up two ways, both handled in the shipped bridge:
a websocket upgrade answered with 502 (or "refused websocket upgrade"), and
`api/session` returning 200 *without* a `vm_id`. The first is detected as a
typed `VmAsleepError` (with a string check kept for injected fakes) and retried
inside the connect loop; the second wakes the last known VM id — from
`MUSE_VM_ID` or the 0600 cache at `~/.config/muse-cli-bridge/vm_id`, written
after a successful connect — then re-fetches `api/session` once. Backoff is
`1s + 2s + 3s`, with 10s websocket and 8s wake-POST timeouts: the worst-case
wake+retry budget is 70s, under the TUI's 90s connect timeout. No token, cookie
or error text is logged or returned.

## Advanced

Only use these for scripting, automation or debugging. The TUI does all of the
device work for you and is the only supported interactive workflow.

```bash
# chat / routing / diagnostics
muse-cli-bridge chat [--engine official|noise|cdp] [--pro]   # alias: tui
muse-cli-bridge exec "prompt" [--engine ...] [--json]        # one headless answer
muse-cli-bridge route --explain "prompt"                     # engine + rule
muse-cli-bridge doctor                                       # status, no secrets

# servers and extension layer
muse-cli-bridge serve [--http 127.0.0.1:8765]                # OpenAI + Anthropic HTTP
muse-cli-bridge serve --mcp                                  # MCP over stdio
muse-cli-bridge serve --acp                                  # pass-through to `muse acp`
muse-cli-bridge tool list [--json] / tool call <name> [k=v ...]
muse-cli-bridge hook list [--json]
muse-cli-bridge automation list|add|run [--json]

# device scripting (the TUI does all of this for you)
muse-cli-bridge device status [--json]                       # read-only state
muse-cli-bridge device refresh [--json]                      # renew an expired device token
muse-cli-bridge device mode [on-request|trusted|auto] [--json]  # read/set approval posture
muse-cli-bridge device enroll [--contact EMAIL]              # bare = read OTP without echo
muse-cli-bridge device approvals [--json]                    # list pending approvals
muse-cli-bridge device approve <id> [--yes|--no] [--json]    # decide one approval
muse-cli-bridge device daemon [--workspace DIR]... [--once]  # headless link
muse-cli-bridge device autostart install|status|remove       # systemd --user unit
muse-cli-bridge device register [--yes] [--json]             # legacy local state
```

Device credentials expire independently of the browser cookies: `muse-cli
status` can keep working while the device link reports `connection_failed`.
`device refresh` renews the token pair and the VM auth token in place; output
is fixed (`status`, `enrolled`, `message`) and never carries a token or id.
The standalone daemon, the embedded TUI daemon and the link itself all try the
same renewal automatically: once at startup and once more on the first
`connection_failed`, before the next reconnect. A failed renewal keeps the
previous 0600 state and logs only a fixed code. A dropped registration does not
count as a healthy session: backoff and the one-per-outage renewal budget re-arm
only after a registration stays up for the 30s stability window. Refresh
contract and troubleshooting: `docs/device-operations.md`.

`--json` emits one machine-readable value per line. `tool call` keeps JSON
literals typed; automations store only a digest and a length. `chat` launches the Rust TUI and `serve --acp` passes stdio through to
`muse acp` (Meta account); extra arguments go after `--`. No Python, Bun
or external muse-cli is involved anywhere. `device autostart` writes the unit but **never** runs
`systemctl`: after `install`, run the two printed `systemctl --user` commands
yourself (`daemon-reload`, then `enable --now`). The headless daemon and the
TUI share the 0600 lock, so a second registration fails soft.

### HTTP server

`serve` with no flags binds exactly `127.0.0.1:8765`. Endpoints:

- `GET /v1/models` (ids `muse` and `muse-spark-1.3`), `GET /v1/models/{id}`
- `POST /v1/chat/completions` (SSE streaming and buffered)
- `POST /v1/messages` (Anthropic Messages, SSE streaming and buffered)
- `POST /v1/images/generations` and `POST /v1/images/edits` (OpenAI Images
  shape; JSON or multipart for edits, `response_format` `url` or `b64_json`)
- `POST /v1/videos`, `GET /v1/videos`, `GET /v1/videos/{id}`,
  `GET /v1/videos/{id}/content`, `DELETE /v1/videos/{id}` (OpenAI Videos
  shape, async task + poll)
- `GET /v1/media/{id}` (generated bytes, in-memory store, 1h TTL)
- `POST /v1/panel` (alias `POST /v1/best-of-n`): best-of-N panel +
  judge, shape inspired by kenxyzt/musemux (MIT), reimplemented.
  Body: `prompt` or `messages`, optional `system`/`model`/`rubric`,
  `n` 1-4 (default 3), `judge` (default true). Candidates run
  sequentially on the primary engine, one ephemeral session each;
  the judge grades them blind and the reply carries every candidate,
  per-candidate scores, winner, reasoning and revision notes.
  Multi-account fan-out is **off by default**: it needs
  `MUSE_BRIDGE_PANEL_MULTI_ACCOUNT=1` plus per-account engines
  injected by the binary (`with_panel_accounts`); asking for
  `accounts: [...]` while it is off answers 409
  `multi_account_disabled`, never a silent single-account fake.
- `POST /v1/tasks`, `GET /v1/tasks`, `GET /v1/tasks/{id}`,
  `DELETE /v1/tasks/{id}`: video task API, shape inspired by
  lynbyte/muse-gateway (MIT), reimplemented. Same body as
  `POST /v1/videos` plus optional `type: "video"` and
  `webhook_url`; answers 202 with the task (`poll_url`,
  `content_url`), `GET` polls status/progress. On completion or
  failure a terminal webhook POSTs
  `{"event": "task.completed"|"task.failed", "task": {...}}`
  (also accepted on `POST /v1/videos`, whose shape is unchanged).
  Webhook URLs must be http(s) without embedded credentials
  (cloud-metadata hosts refused), redirects are never followed,
  delivery retries at most 3 times, and with
  `MUSE_BRIDGE_WEBHOOK_SECRET` set each callback carries
  `x-bridge-signature: sha256=<HMAC-SHA256 of the body>`. The URL
  itself is never echoed or logged; task objects only report
  `webhook: {configured, delivered, attempts, last_status}`.
  Panel and task routes sit in the `chat` auth scope.

Media spend guards (opt-in, concept inspired by ffroliva/musectl, MIT):
set `MUSE_BRIDGE_MEDIA_SPEND=true` (or `1`/`yes`) and generation is capped
at `MUSE_BRIDGE_MEDIA_MAX_ATTEMPTS` admitted attempts per server process
(default 10, `0` admits none) and an identical image/video request is
refused with 429 for `MUSE_BRIDGE_MEDIA_REPEAT_WINDOW_SECS` (default 900,
`0` disables the anti-repeat window) instead of spending quota twice.
Admission counts before generation, since a sent request may already have
spent; refused duplicates do not consume an attempt. Only a SHA-256
fingerprint is kept in memory, never the prompt. Reads are not gated.

Session-cookie renewal (concept inspired by yodeput/mused, MIT): when an
auth response (`/api/auth/check` and siblings) rotates `hatch_sess` via
`Set-Cookie`, the bridge merges it into the in-flight requests and
persists it atomically (mode `0600`, format preserved) to
`~/.config/muse-cli/cookies.txt`. Long-running `serve --http` / `serve
--mcp` also run an auth/check-only keep-alive every
`MUSE_BRIDGE_COOKIE_REFRESH_HOURS` (default 6, `0` disables): no chat
turn, no VM wake, zero tokens. The cookie value is never logged.

Media generation runs as an ephemeral side chat over the Noise engine: the
agent creates the file with its own image/video tools, the bridge harvests
the presentation event, downloads the workspace file, then deletes the side
chat and the generated file. Protocol reference: shroomgaze/muse-app (MIT),
reimplemented in Rust. Timeout: `MUSE_BRIDGE_MEDIA_TIMEOUT_SECS`
(default 240, clamped 30..=900). Media routes sit in the `chat` auth scope,
so an existing scoped admin key keeps working.

Authentication is optional: with `MUSE2API_ADMIN_KEY` unset or empty and no
client keys configured, the HTTP surface is open for local/offline use. The
bind is loopback-only: a non-loopback `--http` address is refused outright,
never served. Error responses use fixed, status-keyed messages and never echo
upstream exception text.

#### Per-client keys (daily limit + usage)

Following the `www222fff/muse2api` pattern, each local client (OpenCode,
Claude Code, a script) can get its own key instead of sharing one secret:

```sh
muse-cli-bridge keys create opencode --daily-limit 200
muse-cli-bridge keys list
muse-cli-bridge keys usage
muse-cli-bridge keys revoke <key_id>
muse-cli-bridge keys delete <key_id>
```

The plaintext (`mbk-...`) is shown exactly once at creation. Only its
SHA-256 hash plus a short display prefix are stored, in
`~/.config/muse-cli-bridge/client-keys.json` (mode `0600`, override with
`MUSE_BRIDGE_CLIENT_KEYS_FILE`); a malformed or loosely-permissioned store
fails closed. Keys carry scopes (`models`, `chat`, `health`) and an optional
per-day request limit (UTC day). Metered routes are the model/chat/message
and proxy surfaces; `/health`, `/metrics` and `GET /v1/usage` never consume
the budget, and auth/scope denials are not metered. Over the limit the
surface returns `429` with `Retry-After` and `x-ratelimit-*` headers; a
limited key also gets limit/remaining headers on admitted requests. Usage
(requests/errors today and total, last used) is readable at `GET /v1/usage`
(a client key sees only itself; the admin key sees all). With
`MUSE2API_ADMIN_KEY` set, keys can also be managed over HTTP:
`GET|POST /admin/keys`, `GET /admin/keys/usage`,
`PATCH|DELETE /admin/keys/{id}` — admin-only, closed in open mode, and a
client key can never administer keys. Flow audit records carry only the
`key_id`, never key material. Client-key requests are scoped per key and
never fall into the dedicated brain session.

#### Native tool calling, connection pool, pre-warm

Tool calls from HTTP clients no longer rely on the model printing a fenced
block. Following the protocol shape of
[Echiiiro453/muse-gateway](https://github.com/Echiiiro453/muse-gateway)
(MIT), the bridge registers the client's tools as `device_commands`
capabilities (`POST /client/register-capabilities`) on the conversation's
own Noise connection, receives native `client.invoke` events, returns them
as OpenAI `tool_calls` / Anthropic `tool_use` with the invoke id as the
tool-call id, and answers the still-live daemon turn with
`POST /client/invoke-result` when the client sends the tool result back.
Parallel invokes are batched; foreign-session or unknown commands are
rejected with an invoke-result error, never executed. If registration or
the invoke stream fails before the send, the turn falls back to the fenced
emulation and logs the reason. `MUSE_BRIDGE_NATIVE_TOOLS=0` forces the
emulation.

Each conversation owns one pooled Noise connection (registration and
invokes are per-connection), so parallel conversations never share a
toolset or bleed invokes; turns of the same conversation serialize. The
pool keeps up to `MUSE_BRIDGE_MAX_CONNS` connections (default 6) and
pre-warms `MUSE_BRIDGE_PREWARM_N` standby connections with materialized
sessions (default 2, `0` disables) that new conversations adopt and the
pool replenishes. Idle conversations are evicted LRU; a conversation with
a pending invoke is never evicted. `MUSE_BRIDGE_POOL_WAIT_SECS` bounds how
long a new conversation waits for a slot. Node ids persist per slot in
`~/.config/muse-cli-bridge/gateway-nodes.json` so restarts reuse the same
paired devices.

### MCP server

`serve --mcp` reads one JSON-RPC frame per stdin line and writes one frame per
stdout line. Sixteen tools are advertised from the single canonical registry in
`tools.py`: `muse_status`, `muse_chat`, `muse_new_chat`, `muse_read_last`,
`muse_goals`, `muse_ideas`, `muse_feed`, `muse_generate_image`,
`muse_generate_video`, `muse_doctor`, plus the six workflow tools `muse_plan`,
`muse_grill`, `muse_goal`, `muse_replay`, `muse_approve` and `muse_raw`.
`serve --mcp` builds the server through the same
`_cli_mcp_server()` factory as `tool call`, so the bridge, workflow, event log
and hooks are all wired (and cleaned up) on both paths; `muse_raw` therefore
uses the bridge's real approval gate instead of reporting "bridge unavailable".
Notifications produce no response frame, and frames not labeled
`"jsonrpc": "2.0"` are rejected with `-32600`. `tool list|call` in the CLI reads
the same registry, so the two surfaces cannot drift.

### ACP server (Zed / JetBrains) + delegation inbox

`muse-cli-bridge acp [--mode read-only|ask|auto] [--inbox <db>]
[--audit <file>]` speaks the Agent Client Protocol (JSON-RPC over
stdio, protocolVersion 1) with the real Muse router as backend —
shape inspired by yodeput/mused and BrokkAi/muse-acp (MIT/Apache),
reimplemented in `crates/bridge-acp-inbox`. Tools are confined to the
session cwd (symlink-escape blocked, 512 KiB caps); `ask` mode routes
writes/exec through the editor's `session/request_permission`.
Editor-supplied `mcpServers` are accepted in the handshake but never
spawned. Zed: `"agent_servers": { "Muse CLI Bridge": { "command":
"muse-cli-bridge", "args": ["acp", "--mode", "ask"] } }`.

`muse-cli-bridge inbox [--db <path>] enqueue|claim|ack|nack|list|stats`
is the async agent-delegation queue: idempotent enqueue by key,
lease-token claim/ack/nack with expiry sweep and dead-letter after
max attempts, atomic JSON persistence, append-only audit with
ids/kinds only (payloads/tokens never audited). With `acp --inbox`,
a prompt `delegate <agent> <idempotency-key>: <payload>` enqueues
instead of prompting. Default db:
`~/.config/muse-cli-bridge/inbox.json`.

## Full command surface

### The 42 muse.ai commands

The design inventory lists 42 `muse-cli` commands, grouped below. The bridge
covers that surface through its 24 upstream plus 18 extended method names
(snake_case internally, kebab-case on the CLI, e.g. `session_start` →
`session-start`) and adds 11 local methods. The union is the **53-method**
surface listed by the command palette; `initialize`, `ping` and `shutdown` are
protocol control frames rather than user commands.

| Group | Commands |
| --- | --- |
| Conversa | `chat`, `tui`, `send`, `history`, `threads`, `watch`, `unread`, `seen` |
| Sessões | `session-start`, `session-rename`, `session-pin`, `session-unpin`, `session-archive`, `session-unarchive`, `session-delete` |
| Conteúdo | `feed`, `feed-status`, `feed-react`, `feed-prompt`, `goals`, `goal`, `ideas`, `idea`, `idea-exec`, `tasks`, `task-runs`, `task-run` |
| Arquivos | `files`, `download`, `export-data` |
| Email | `email`, `email-thread`, `email-message`, `email-attachment` |
| Voz/identidade | `voices`, `voice`, `status`, `peers` |
| Infra | `auth`, `wake`, `update`, `raw` |

Four names in that inventory — `feed-status`, `email-message`, `email-attachment`
and `update` — have no first-class bridge method. They stay reachable through
the `raw` gateway using the route table's own names (`feed.status`,
`email.messages.get`, `email.attachment.get`, `config.update`). The command
palette's 53 methods deliberately stay in parity with `tui_bridge.METHODS`; a
CLI name is not automatically a bridge method.

Read commands are delegated to `muse-cli <cmd>` with `create_subprocess_exec`
(an explicit allowlist, no shell); list commands print JSON arrays, which the
runner wraps with the key the TUI expects. Conversation methods use the
Noise-XX engine directly: `send` is local whenever an engine is configured,
because a `muse-cli` child never imports our engine (and would make auto-wake
unreachable); without one it keeps the documented CLI delegation fallback.
`connect`, `sessions`, `open` and `login` are local first-boot methods with no
CLI subcommand. Eleven local methods round the surface out to
**53 bridge methods**: the four workflow methods `event_log`, `replay`, `plan`,
`grill`, and the seven agent methods `request_approval`, `approve`, `background`,
`cancel_agent`, `remember`, `recall`, `worktree`. `goal` is one of the 42 but is
answered locally when an engine is configured.

### `raw`: 402 gateway methods

`raw` is the escape hatch to every one of the **402 methods** in the vendored
`engines/assets/routes.json` route table: `muse-cli raw <method> --body <json>
--param k=v ...`. A method not present in that table is rejected with a fixed,
secret-free error and an audited `raw.rejected` event — never a traceback.
Child `stderr` is discarded because it may contain credentials.

**Warning:** `raw` is an explicit, low-level pass-through, not a supported
stable API. It follows the upstream route table, so an upstream change can
break a call without notice; the bridge reports a fixed error rather than
guessing. Routes whose registered verb is not GET/HEAD/OPTIONS are always gated
by the bridge's request-bound approval gate (see "Approval modes" below), and
nothing about `raw` is a performance or quality guarantee.

## Approval modes

There are two distinct gates.

**Bridge mutating methods** — `idea_exec`, `task_run`, `session_delete`,
`download`, `session_op` with `op=delete`, and any `raw` call whose route verb
is not GET/HEAD/OPTIONS — are *always* gated by the workflow. They return
`status: pending` with an `approval_id`; the same request retried with that id
is granted only if the request-bound fingerprint still matches.
`muse_approve`/`approve` accepts `approve` or `deny`. An id meant for a different
request yields a fresh pending id instead of inheriting a grant. Without a
workflow there is nobody who can grant approval, so mutating calls **fail
closed**. This gate is not changed by the device approval mode.

**Device commands** (the headless link's `code.*`, `system.run`, `shell.*`) use
the persisted device approval mode:

| Mode | Behaviour | How it is enabled |
| --- | --- | --- |
| `on-request` (default) | Every mutating device command creates a fingerprint-bound approval request and waits for a human | Fail-closed default: no config file, insecure permissions or malformed data all resolve to this mode |
| `trusted` | Auto-approves only in-workspace file tools (`code.write`, `code.edit`, `code.delete`, `code.rename`, `code.mkdir`, `code.copy`) whose paths resolve inside an allowlisted root; `system.run` and other shell-like tools still need a human | Explicit, persisted operator opt-in |
| `auto` | Executes **every** device command, including `system.run` shell commands, with no approval request and no prompt at all | Explicit, persisted operator opt-in |

Read or change the device mode with the CLI:

```bash
muse-cli-bridge device mode                # {"mode": "on-request"} by default
muse-cli-bridge device mode auto           # explicit opt-in; shell runs without prompts
muse-cli-bridge device mode trusted        # narrower opt-in: in-workspace file tools only
muse-cli-bridge device mode on-request     # revert to the default, fail-closed posture
```

The value lives in `~/.config/muse-cli-bridge/approval.json` (mode `0600`): pure
local config, no secret, and a remote device invoke cannot change it. A
config-backed (embedded TUI) daemon picks up a CLI/TUI switch before the next
call without a restart; a daemon started with explicit `--workspace` flags
reads the mode at startup. In `auto` mode the bridge logs a content-free
`approval.auto_granted` audit event per auto-granted mutating command (action
name only — no argv, path or payload). An approved command inherits the user's
privileges inside an allowlisted cwd: the roots are not a chroot or a sandbox,
so `auto` belongs on
an operator-controlled machine, not a shared or unattended one. Full details,
threat model and the rollback checklist are in `docs/approval-modes.md`. Device
registration is a separate, purely local confirmation (below).

## Extensibility: tools, hooks, automations

Configuration and state live under `~/.config/muse-cli-bridge/` in `0600` files.

- **Tools** — the 16 tools above come from one `ToolRegistry`. `tool list` and
  `tool call` are the CLI view of the same registry that MCP advertises.
- **Hooks** — `hooks.yaml` enables named callables per `pre_tool`, `post_tool`
  and `on_event` phase. Hooks receive a sanitised argument view; a broken
  config, unknown name or failing hook is skipped and never breaks a call.
  `hook list` shows what is configured.
- **Automations** — `automation add|list|run` manages recurring local commands
  in a `0600` JSONL store. The raw command is never returned: results carry a
  digest and a byte length only. Each due-run is **recorded** (started/completed)
  in the event log; the default runner is a no-op that returns `{"ok": true}`
  and spawns no stored command. Automations describe intent until a caller
  injects a real runner.
- **Local extras** — replay-exact event log, plan/grill/goal workflow,
  background agents, worktree creation and persistent per-session memory are
  all implemented locally and exposed through the bridge, not the gateway.

## Web-faithful TUI (`--pro`)

`muse-cli-bridge tui --pro` (or `MUSE_TUI_PRO=1`) launches the Rust ratatui TUI. It reproduces the captured muse.ai layout and Portuguese labels —
`Conversa`, `Pesquisar`, `Criar um espaço`, `Atividade`, `Aprovações`,
`Identidade`, `Tarefas`, `Configurações`, `Anexar arquivo`, `Ligar`,
`Fechar painel`, `Baixar o app Muse`, `Voltar à conversa principal`,
`Opções de avatar` — across a navigation sidebar, a centre transcript and a
right detail panel. `Muse` wordmark, light/dark themes and the upstream key
hints are preserved; press Ctrl+T (or click the theme label in the header) to
switch themes. All 42 commands plus workflow methods are reachable from the `/`
and Ctrl+K command palette.

The TUI's child process is the Rust binary's hidden `bridge` subcommand —
our JSON-lines bridge with the approval gate and workflow. The event log's
`ts` field is rendered as a UTC timestamp next to each event.

The "até mais" local powers are surfaced without breaking fidelity:
replay-exact event log with kind filters, **real pending device approvals**
with Aprovar/Negar, background-agent status and cancellation, worktrees and
approval mode in the status bar, and tools/hooks/automations/device-local.
The `Aprovações` panel reads the bridge child's shared approval inbox through
the hidden `device_approvals` method; granting or denying calls
`device_approve` with the exact pending id, so an approval can never be
replayed against a different command. The status bar polls `device_status` for
the embedded link's online/offline state. No token, OTP or raw command result
is ever rendered, and every TUI action goes through the bridge.

The status bar also shows the active approval mode (`· on-request`, `· trusted`
or `· auto`), refreshed from the bridge every 15s. The `Configurações` panel's
`Alternar modo de aprovação` entry cycles
on-request → trusted → auto → on-request through the hidden `device.mode`
method. **Ctrl+G** approves and **Ctrl+Shift+G** denies the oldest pending
approval in the shared bridge inbox, from anywhere including the composer; each
grant is still bound to that exact request and fingerprint. In `auto` mode
device invokes create no pending approval, so the shortcuts report "No pending
device approval." TUI-local mutating actions (such as a file `download`) still
show their own confirmation modal regardless of the device mode.

`cargo build --release` produces the single distributable binary.

`Anexar arquivo` asks for a **local path** and adds it as a composer chip. That
path is a reference passed in the `send` params (`attachments`) and as prompt
context; it is not an upload protocol and no file contents are read, copied or
sent by the bridge. Selecting a palette method with required parameters opens a
JSON input; invalid JSON produces a fixed, content-free error toast. The
`Configurações` panel shows the live scheduled-task count, feed heartbeat and
the current workspace roots, with an add-path input and a Remove button per
root; an invalid path shows one fixed, secret-free error. The status bar shows
the workspace count.

## Local device tools, workspaces and PTY

The headless link exposes the expanded **16-command** `commands_v2` surface:

| Read-only (auto-allowed inside the roots) | Requires approval |
| --- | --- |
| `code.read`, `code.list`, `code.search`, `file.info`, `git.status`, `git.diff`, `shell.output`, `shell.list` | `code.write`, `code.edit`, `code.delete`, `code.rename`, `code.mkdir`, `code.copy`, `system.run`, `shell.kill` |

`system.run` also auto-allows a small grammar of **safe read-only forms** with
no approval: `pwd`; `ls` (optionally `-la`, `-l`, `-a`, one target);
`cat <one-file>`; `git status`; `git diff --stat`; and
`rg <pattern> <path>`. They are parsed into list-form argv and run without a
shell; paths are resolved against an allowlisted root with symlink checks, and
output is capped. Anything else (shell metacharacters, a longer timeout, PTY or
background mode) falls back to the approval gate. `system.run` with
`pty=true` allocates a real terminal for interactive commands; use
`background=true` with `shell.output`/`shell.list`/`shell.kill` for long-running
processes. Background shells are capped in count, output size and lifetime, and
are killed as a process group on cancellation.

### Multi-workspace configuration

Roots live in `~/.config/muse-cli-bridge/workspaces.json` (mode `0600`):

```json
{"workspaces": ["/home/me/project", "/home/me/notes"]}
```

With no file, the daemon falls back to the directory it was launched from.
Paths must exist and be directories; they are resolved and deduplicated, and
adding the filesystem root `/` is rejected unless the caller passes an explicit
force flag. The TUI's `Configurações` panel calls the hidden local methods
`device.workspaces`, `device.workspaces.add` and `device.workspaces.remove` —
no subprocess, no echoed path on failure. The scripted daemon accepts the same
roots as repeatable flags (`--workspace DIR --workspace DIR2`). Autostart pins
the current roots into the unit at install time; reinstall it after changing
the config.

### Autostart and platform limit

`device autostart install` writes
`~/.config/systemd/user/muse-cli-bridge.service` (`Type=simple`,
`Restart=on-failure`, `ExecStart` = the installed `muse-cli-bridge` executable
plus `device daemon --workspace …`). `status` reports only `installed` and
`enabled`; `remove` deletes the unit. Nothing runs `systemctl` for you: after
`install` the CLI prints the two `--user` commands to reload and
`enable --now` the unit. The 0600 lock from the embedded-daemon work stays
intact — a headless daemon and an open TUI can never both register the same
node; the second one skips the link instead of killing the first.

**Platform limit:** the device link runs binaries on *this* PC and can only see
the allowlisted local roots. It does not control the muse.ai GUI or its remote
VM/desktop, and it is not a sandbox escape or a chroot — an approved command
inherits the user's privileges. GUI/VM separation is a platform boundary that
this bridge does not cross.

## Device-local registration (caveats)

The TUI handles device enrolment, the daemon and approvals for you; the
`device …` commands remain available for scripts and debugging only.
`device status` is read-only. `device register` is a no-op by design: it prints
a confirmation hint and changes **nothing** unless `--yes` is passed. With
`--yes` it stores an opaque, locally generated id (`dev-…`) and the
`local_files` capability in a `0600` JSON file under the private config dir.

This is a **local trust record**, not a remote enrolment: the bridge reads no
credential, contacts no gateway and spawns no subprocess for it. The id is
random, not a hostname, MAC address or account identifier, and the state file
never holds a token. Registration is idempotent and does not re-register an
already-registered machine. To revoke, remove the state file (or run
`device status` first to see what is recorded).

Caveats: registering grants no capability by itself and overrides no approval
gate. In the default `on-request` mode mutating actions still require approval
on every request; the separate persisted mode (`device mode`) determines
whether device invokes are auto-granted (`trusted` for in-workspace file tools,
`auto` for all commands including shell), while bridge mutating methods stay
gated. Because the state is local-only, it is only as trustworthy as the
machine and the config directory permissions. Vendor benchmark numbers quoted
elsewhere are not a quality promise for this bridge; see "Benchmarks: read with
care" below.

## Client configuration examples

Use the HTTP bridge for chat, or the MCP/ACP modes when the client supports
those protocols. The placeholder keys below work while `MUSE2API_ADMIN_KEY` is
unset; when it is set, use that same value in the client's API-key field.

### OpenCode — OpenAI-compatible provider

`~/.config/opencode/opencode.json`:

```json
{
  "$schema": "https://opencode.ai/config.json",
  "provider": {
    "muse": {
      "npm": "@ai-sdk/openai-compatible",
      "name": "Muse CLI Bridge",
      "options": {
        "baseURL": "http://127.0.0.1:8765/v1",
        "apiKey": "local"
      },
      "models": {
        "muse-spark-1.3": { "name": "Muse Spark 1.3 (via bridge)" }
      }
    }
  }
}
```

OpenCode MCP hosts can also use:

```json
{
  "mcpServers": {
    "muse": { "type": "local", "command": "muse-cli-bridge", "args": ["serve", "--mcp"] }
  }
}
```

### Claude Code — Anthropic Messages and MCP

`~/.claude/settings.json`:

```json
{
  "env": {
    "ANTHROPIC_BASE_URL": "http://127.0.0.1:8765",
    "ANTHROPIC_AUTH_TOKEN": "local",
    "ANTHROPIC_MODEL": "muse",
    "ANTHROPIC_SMALL_FAST_MODEL": "muse"
  }
}
```

For tool access, register the MCP server with `claude mcp add muse --
muse-cli-bridge serve --mcp` (or add an equivalent `mcpServers.muse` entry to
your client config).

### Codex CLI — OpenAI-compatible provider

`~/.codex/config.toml`:

```toml
model = "muse"
model_provider = "muse-cli-bridge"

[model_providers.muse-cli-bridge]
name = "Muse CLI Bridge"
base_url = "http://127.0.0.1:8765/v1"
wire_api = "chat"
```

Then set `OPENAI_API_KEY=local` and start `muse-cli-bridge serve`. Editors that
speak ACP can launch `muse-cli-bridge serve --acp` directly instead.

## Troubleshooting

**Last Verified:** 2026-11-29 (for the device, approval-mode and pro TUI procedures below)

### Device token refresh

`muse-cli status` can keep working while the device link reports
`connection_failed`, because the browser cookies and device credentials expire
independently. Run `muse-cli-bridge device refresh [--json]` to renew the device
token pair and VM auth token in place. Success prints `device token refreshed`
(or fixed JSON with `status`, `enrolled`, `message`) and never a token or id.
Failures keep the previous `0600` state and print one fixed code:
`not_enrolled`, `refresh_failed`, `fetch_vms_failed` or `refresh_conflict`. A
refresh token is single use, so `refresh_conflict` means another writer already
consumed it — re-check with `device status` before retrying. Full contract and
recovery: `docs/device-operations.md`.

### Downloads and long-running commands

- A file download from the TUI Files pane (`↵ download`, also clickable in the
  transcript) saves to `~/Downloads/muse`. The TUI always shows a local
  "Download this file?" confirmation, then the bridge gates `download` with a
  request-bound approval (300s TUI timeout). Use `Aprovações` or Ctrl+G to grant
  it and Ctrl+Shift+G to deny it; the device approval mode does not bypass this
  local confirmation.
- A download run through a device shell is a `system.run` command. Use
  `background: true` for long commands, then poll with `shell.output` (`wait_s`
  up to 30), track with `shell.list`, and stop with `shell.kill`:

  ```json
  {"command": "curl -fL --output <DEST> <DOWNLOAD_URL>", "background": true}
  ```

  Replace `<DEST>` with a path inside an allowlisted workspace root and
  `<DOWNLOAD_URL>` with the real URL; no credentials belong in either value.
  Start it with `system.run`, then call `shell.output` with the returned
  `shell_id` (for example `bg1`). `background: true`, `pty: true`, a longer
  timeout or shell metacharacters all fall back to the approval gate in
  `on-request`/`trusted` mode; in `auto` mode the command runs with no prompt
  and full shell privileges inside the chosen cwd. If a shell looks stuck,
  check `shell.list` before starting another: background shells are capped in
  count, output size and lifetime and are killed as a process group on
  cancellation. Details in `docs/device-operations.md`.

## Benchmarks: read with care

Any Muse Code benchmark numbers quoted in the design documents (for example
Terminal-Bench 2.1 82.9%, DeepSWE 1.1 59.3%, Meta internal coding bench 70.6%
for Muse Spark 1.2, versus Claude Opus 5 / GPT-5.6 Terra figures) are
**vendor-published by Meta at launch in August 2026, with no methodology
published alongside them**. They are not independently reproduced, are not a
quality guarantee for this bridge, and must not be used as a performance
promise. The reason to use the official CLI here is its runtime behaviour —
replay-exact event logs, crash recovery and persistent agents — not the scores.
