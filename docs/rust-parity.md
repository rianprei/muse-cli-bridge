# Rust parity matrix — muse-cli-bridge rewrite

Status legend: every row starts `TODO`. A row flips only when the Rust
implementation exists **and** its expected test passes in CI
(`.github/workflows/rust.yml`) or, for live-only rows, on the operator PC
with a separate node id (see Acceptance). Python/Bun removal happens only
in the final parity commit (`RUST_REWRITE.md`).

Baseline (main `181ae82`, per `RUST_REWRITE.md`): Python src 13,710 LOC +
tests 15,780 LOC, **746 passed**; TUI src 6,451 LOC + tests 4,557 LOC,
**208 passed**. Inventoried 2026-12-25 on branch `rust-rewrite`:

- Python: 47 test files in `tests/` (+ `conftest.py`, `fixtures/`).
  By area (file count, overlapping): device/link/tools/auth/cli/
  workspaces/autostart/security/trust/activity/always-on/bridge-max
  ≈ 21; engines (noise/cdp/msp/official/auth) ≈ 7; CLI/main/route/
  trace ≈ 6; adapters/MCP/tools ≈ 6; workflow/automations/tui_bridge/
  pro-bridge ≈ 5; agent15 edge suites ≈ 4; review-fix/streaming ≈ 2.
- Bun/TUI: 20 test files in `muse-tui/test/` (+ `fake.ts` helper):
  app/palette/statusbar/web-faithful/workspaces/approval-mode/approve/
  device-integration/real-bridge/eventlog/history-poll/logic/clipboard/
  copy + agent09-13/agent16 suites.

How to run the baseline:

```bash
# Python (pyproject: requires-python >=3.11, dev extra = pytest + pytest-asyncio)
uv run --extra dev pytest -q            # or: pip install -e '.[dev]' && pytest -q
# Bun/TUI (muse-tui/package.json scripts)
cd muse-tui && bun install --frozen-lockfile && bun test && bun run typecheck
# Rust workspace (6 crates, edition 2021, profile.release: lto=thin, strip)
cargo fmt --check && cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace && cargo build --release --workspace
```

## Crate ownership (from `RUST_REWRITE.md` workspace shape)

| Crate | Owns |
| --- | --- |
| `crates/bridge-core` | models, config paths, credential metadata, sanitize/redact, approval modes, activity/audit, workflow primitives |
| `crates/bridge-device` | device link/framing/auth/lock/autostart + the 39-command tool surface, approval + path-safety rules |
| `crates/bridge-protocol` | Muse engines (Noise-XX + protobuf, official CLI/MSP, CDP), router, TUI JSON-lines bridge methods |
| `crates/bridge-server` | OpenAI/Anthropic HTTP, MCP stdio, ACP pass-through, tool/hook/automation registries |
| `crates/bridge-tui` | ratatui/crossterm TUI, visual + shortcut parity |
| `crates/muse-cli-bridge` | the single binary + CLI surface |

## 1. CLI — 24 leaf commands

Source: `src/muse_cli_bridge/cli.py` `_build_parser()` (l.1086-1268);
entry `muse-cli-bridge = muse_cli_bridge.cli:main` (`pyproject.toml`).
Owner for all rows: `crates/muse-cli-bridge` (dispatch) delegating to the
crate named in the test column where relevant. Global contract: fixed,
secret-free one-line `error: <code>` on stderr + exit 1 (`main()`,
l.1271-1291); `--json` variants print machine-readable JSON.

| Command | Args / flags | Source | Expected Rust test | Status |
| --- | --- | --- | --- | --- |
| `exec` | `prompt`, `--engine` (default `noise`), `--model`, `--json` or `--text` | cli.py:1093 | golden stdout/exit vs Python, both output modes (bridge-protocol) | TODO |
| `doctor` | — | cli.py:1102 | engine/credential status, metadata only, no secret values | TODO |
| `route` | `[prompt]`, `--explain` | cli.py:1105 | routing decision table parity (bridge-protocol router) | TODO |
| `serve --http [BIND]` | default `127.0.0.1:8765` | cli.py:1110, server.py:31 | loopback default; explicit bind honored (bridge-server) | TODO |
| `serve --mcp` | stdio | cli.py:1118 | MCP golden frames (bridge-server) | TODO |
| `serve --acp [args...]` | remainder passthrough to `muse acp` | cli.py:1119 | argv passthrough, stdio relay | TODO |
| `chat` | `--engine`, `--pro`, remainder | cli.py:1125 | launches Rust TUI; `--pro` no longer needs bun at parity | TODO |
| `tui` | `--engine`, `--pro`, remainder | cli.py:1133 | same handler as `chat` | TODO |
| `trace [on/off/status/true/false/1/0/yes/no]` | `--json` | cli.py:1141 | persisted 0600 `trace.json`; write failure = fixed error | TODO |
| `tool list` | `--json` | cli.py:1152 | exactly the 16 canonical tools (bridge-server) | TODO |
| `tool call NAME [k=v...]` | `--json`; JSON literals keep type | cli.py:1155 | arg parsing + dispatch parity | TODO |
| `hook list` | `--json` | cli.py:1163 | phases `pre_tool/post_tool/on_event` from hooks.yaml | TODO |
| `automation list` | `--json` | cli.py:1169 | stored automations listing (bridge-server) | TODO |
| `automation add NAME COMMAND` | `--due-at`, `--interval`, `--json` | cli.py:1172 | private storage, reschedule fields | TODO |
| `automation run` | `--now`, `--json` | cli.py:1179 | due-run + reschedule semantics | TODO |
| `device status` | `--json` | cli.py:1191 | read-only state, no token value (bridge-device) | TODO |
| `device refresh` | `--json` | cli.py:1194 | fixed errors `not_enrolled/refresh_failed/fetch_vms_failed/refresh_conflict` | TODO |
| `device mode [on-request/trusted/auto]` | `--json` | cli.py:1199 | read/set `approval.json` 0600; invalid = `error: invalid_approval_mode`, exit 1, unchanged | TODO |
| `device enroll` | `--contact`, `--json`; bare reads code without echo | cli.py:1215 | enrol flow, code never in argv/log | TODO |
| `device approvals` | `--json` | cli.py:1222 | pending list with details from 0600 inbox | TODO |
| `device approve ID` | `--yes` or `--no`, `--json` | cli.py:1227 | grant/deny bound to exact pending id/fingerprint | TODO |
| `device daemon` | `--workspace DIR` (repeatable), `--once` | cli.py:1236 | headless link; roots default workspaces.json or cwd | TODO |
| `device autostart install/status/remove` | `--json` | cli.py:1247 | systemd user unit write/inspect/remove, no secrets | TODO |
| `device register` | `--yes` required, `--json` | cli.py:1259 | legacy local-only; without `--yes` nothing changes | TODO |

## 2. Device commands — 39

Source: `DEFAULT_COMMANDS` in `src/muse_cli_bridge/device/tools.py`
(l.339-549); advertised as `commands_v2` in `link.register`
(`device/link.py:44-46`). Owner: `crates/bridge-device` (activity/audit
primitives in `bridge-core`). `MUTATING_COMMANDS` (tools.py:551-569) =
17 commands marked M; the other 22 are read-only. Expected test for every
row: parity test incl. refusal paths (outside roots, symlink/hardlink,
protected config, approval pending/denied per mode) — see section 7.

| # | Command | Required -> optional | M | Expected test focus | Status |
| --- | --- | --- | --- | --- | --- |
| 1 | `activity.config` | — -> `proactive_read_only`, `local_opt_in`, `approval_instructions` | M (set) | get vs set gating | TODO |
| 2 | `activity.correct` | `task_id`, `text` | M | timeline correction append | TODO |
| 3 | `activity.list` | — -> `task_id`, `limit` | | timeline + autonomy config | TODO |
| 4 | `activity.pause` | — | | mutating invokes refused until resume | TODO |
| 5 | `activity.resume` | — | M | resume requires approval | TODO |
| 6 | `bridge.health` | — | | version/mode/roots/shells/uptime/limits, no secrets | TODO |
| 7 | `code.copy` | `src`, `dst` | M | in-workspace copy only | TODO |
| 8 | `code.delete` | `path` | M | regular file only | TODO |
| 9 | `code.edit` | `path`, `old_string`, `new_string` -> `replace_all` | M | exact unique match semantics | TODO |
| 10 | `code.list` | — -> `path`, `pattern`, `grep`, `ignore_case`, `limit` | | glob + grep listing | TODO |
| 11 | `code.mkdir` | `path` | M | parents created | TODO |
| 12 | `code.read` | `path` -> `offset`, `limit` | | 10,000 lines / 240KB cap, `next_offset`, mtime+size cache | TODO |
| 13 | `code.rename` | `src`, `dst` | M | both ends contained | TODO |
| 14 | `code.search` | `query` -> `path`, `ignore_case`, `limit` (max 200) | | regex search | TODO |
| 15 | `code.write` | `path`, `content` | M | atomic write | TODO |
| 16 | `device.batch` | `calls` (max 20) | | read-only only; mutating refused per-item | TODO |
| 17 | `device.batch_write` | `calls` (max 20) | M | one approval for listed mutations | TODO |
| 18 | `file.info` | `path` | | mode/size/flags | TODO |
| 19 | `file.read_base64` | `path` -> `offset`, `length` (max 262144) | | chunk + sha256 of chunk | TODO |
| 20 | `file.search` | `query` -> `path`, `ignore_case`, `limit` (max 500) | | ripgrep-structured results | TODO |
| 21 | `file.sha256` | `path` | | sha256 + size | TODO |
| 22 | `file.write_base64` | `path`, `base64` -> `offset` | M | offset=0 truncates; offset>0 must equal size | TODO |
| 23 | `git.branch` | — -> `path` | | branch + short HEAD, list-form argv | TODO |
| 24 | `git.diff` | — -> `path` | | `git diff --stat`, safe config (fsmonitor/pager off) | TODO |
| 25 | `git.log` | — -> `path`, `limit` (max 100) | | `git log --oneline -n` | TODO |
| 26 | `git.status` | — -> `path` | | `git status --short` | TODO |
| 27 | `net.check` | `host`, `port` -> `timeout_s` (max 5) | | TCP connect check | TODO |
| 28 | `pkg.info` | `name` | | dpkg/pacman/rpm + binary path | TODO |
| 29 | `process.kill` | `pid` -> `signal` TERM/KILL/INT/HUP | M | refuses pid<=1 and bridge itself | TODO |
| 30 | `process.list` | — -> `filter`, `limit` (max 200) | | pid/ppid/cpu/mem/comm | TODO |
| 31 | `screen.capture` | — -> `path` | M | spectacle/grim PNG, path+bytes | TODO |
| 32 | `shell.kill` | `shell_id` | | process-group kill | TODO |
| 33 | `shell.list` | — | | background shells + status | TODO |
| 34 | `shell.output` | `shell_id` -> `since`, `wait_s` (max 30) | | `next_offset` paging | TODO |
| 35 | `shell.pause` | `shell_id` | M | SIGSTOP | TODO |
| 36 | `shell.resume` | `shell_id` | M | SIGCONT | TODO |
| 37 | `shell.write` | `shell_id`, `text` -> `eof` | M | stdin to background shell / PTY prompts | TODO |
| 38 | `system.info` | — | | OS/kernel/arch/cpu/load/mem/disk/uptime, no env/secrets | TODO |
| 39 | `system.run` | `command` -> `cwd`, `timeout_ms`/`timeout_s`, `background`, `pty` | M | safe read grammar auto-allowed (argv, no shell); else approval; PTY proven live 2026-12-23 | TODO |

Group check: activity 5 + bridge.health 1 + code 9 + device.batch/
batch_write 2 + file 5 + git 4 + net.check 1 + pkg.info 1 + process 2 +
screen.capture 1 + shell 6 + system 2 = **39**. Note `BRIDGE.md` line 5
still says "32 commands" (pre-Max-2); the 39 above are the contract.
Output contract: head/tail compression over 256KB, full output spilled to
`/tmp/muse-bridge-output` (0600); gateway ceiling measured 250,000B OK /
500,000B `result_too_large` (`BRIDGE.md:23-24`).

## 3. TUI bridge methods — 53 palette + 7 hidden device + initialize

Sources: `muse-tui/src/methods.ts` (`METHODS`, `METHOD_PARAMS`,
`INVALID_JSON_PARAMS`) kept byte-for-byte in sync with
`tui_bridge.METHODS` (`src/muse_cli_bridge/tui_bridge.py:62-96` =
UPSTREAM 24 + EXTRA 22 + AGENT 7); Python test
`test_palette_methods_match_bridge_methods` enforces the sync today —
the Rust equivalent must compare `bridge-tui` palette vs
`bridge-protocol` method table. Owners: method dispatch
`crates/bridge-protocol`, palette/UI `crates/bridge-tui`. Required
params below are from `METHOD_PARAMS`; unlisted methods dispatch `{}`.
Fixed error copy preserved, incl. `INVALID_JSON_PARAMS` (never echo the
rejected JSON). Expected test per row: golden JSON-lines frame
(request -> response/error) + required-params behavior.

| # | Method | Required params | Class | Status |
| --- | --- | --- | --- | --- |
| 1 | `connect` | — | upstream, bootstrap-local | TODO |
| 2 | `login` | — | upstream, bootstrap-local | TODO |
| 3 | `sessions` | — | upstream, bootstrap-local | TODO |
| 4 | `open` | `session_id` | upstream, bootstrap-local | TODO |
| 5 | `history` | — | upstream | TODO |
| 6 | `send` | `text` | upstream | TODO |
| 7 | `new_chat` | — | upstream (CLI `session-start`) | TODO |
| 8 | `session_op` | `op`, `session_id` | upstream; ops rename/pin/unpin/archive/unarchive/delete only | TODO |
| 9 | `status` | — | upstream | TODO |
| 10 | `feed` | — | upstream | TODO |
| 11 | `feed_react` | `unit`, `reaction` | upstream (CLI `feed-react`) | TODO |
| 12 | `goals` | — | upstream | TODO |
| 13 | `goal` | `id` | upstream, workflow-local with engine | TODO |
| 14 | `ideas` | — | upstream | TODO |
| 15 | `idea` | `id` | upstream | TODO |
| 16 | `idea_exec` | `id` | upstream, mutating-gated | TODO |
| 17 | `tasks` | — | upstream | TODO |
| 18 | `task_runs` | — | upstream (CLI `task-runs`) | TODO |
| 19 | `email` | — | upstream | TODO |
| 20 | `email_thread` | `id` | upstream (CLI `email-thread`) | TODO |
| 21 | `files` | — | upstream | TODO |
| 22 | `download` | `path` | upstream, mutating-gated, 300s TUI timeout | TODO |
| 23 | `ping` | — | upstream, local | TODO |
| 24 | `shutdown` | — | upstream, local | TODO |
| 25 | `voices` | — | extra | TODO |
| 26 | `voice` | — | extra | TODO |
| 27 | `peers` | — | extra | TODO |
| 28 | `unread` | — | extra | TODO |
| 29 | `seen` | — | extra | TODO |
| 30 | `wake` | — | extra | TODO |
| 31 | `export_data` | — | extra (CLI `export-data`) | TODO |
| 32 | `task_run` | `id` | extra (CLI `task-run`), mutating-gated | TODO |
| 33 | `feed_prompt` | — | extra (CLI `feed-prompt`) | TODO |
| 34 | `session_start` | — | extra (CLI `session-start`) | TODO |
| 35 | `session_rename` | `session_id` | extra (CLI `session-rename`) | TODO |
| 36 | `session_pin` | `session_id` | extra (CLI `session-pin`) | TODO |
| 37 | `session_unpin` | `session_id` | extra (CLI `session-unpin`) | TODO |
| 38 | `session_archive` | `session_id` | extra (CLI `session-archive`) | TODO |
| 39 | `session_unarchive` | `session_id` | extra (CLI `session-unarchive`) | TODO |
| 40 | `session_delete` | `session_id` | extra (CLI `session-delete`), mutating-gated | TODO |
| 41 | `watch` | — | extra | TODO |
| 42 | `raw` | `method` | extra; non-GET/HEAD/OPTIONS gated; payload caps | TODO |
| 43 | `event_log` | `kind` | workflow-local | TODO |
| 44 | `replay` | — | workflow-local | TODO |
| 45 | `plan` | `prompt` | workflow-local | TODO |
| 46 | `grill` | `plan_text` | workflow-local | TODO |
| 47 | `request_approval` | `action`, `detail` | agent-local | TODO |
| 48 | `approve` | `approval_id`, `decision` | agent-local | TODO |
| 49 | `background` | `session`, `prompt` | agent-local | TODO |
| 50 | `cancel_agent` | `agent_id` | agent-local | TODO |
| 51 | `remember` | `session`, `text` | agent-local, 0600 memory file | TODO |
| 52 | `recall` | `session` | agent-local | TODO |
| 53 | `worktree` | `name` | agent-local | TODO |

Hidden but answered locally (absent from palette, `tui_bridge.py:87-93`,
175-183) — parity required, owner `bridge-protocol` + `bridge-device`:
`device_status`, `device_approvals`, `device_approve`,
`device.workspaces`, `device.workspaces.add`, `device.workspaces.remove`,
`device.mode`, plus protocol `initialize` and the `ready` startup event
(`{event: ready, data: {version, demo}}`, tui_bridge.py:214-217).
Also: array-wrapping of CLI JSON arrays (`ARRAY_WRAPPERS`, l.153-164),
`session_op` fixed-error rejection, 30s delegate timeout / 120s chat
timeout (l.202-207), mutating set {idea_exec, task_run, session_delete,
download} + non-safe `raw` always request-bound (l.187-191).

TUI visual/shortcut parity (owner `bridge-tui`, source `muse-tui/src/`):
chat list, transcript, composer, right panel, approvals panel
(Ctrl+G approve oldest / Ctrl+Shift+G deny), Ctrl+K or `/` palette,
Ctrl+P jump, Ctrl+T theme, Ctrl+N new side chat, F1 help, Ctrl+C
clear/quit, Alt+7 Files, themes, mouse, Portuguese layout labels
(`docs/device-operations.md` Pro TUI workflow). Status: TODO.

## 4. MCP / canonical tools — 16

Source: `MCP_TOOL_SPECS` in `src/muse_cli_bridge/tools.py` (l.49+),
single source for MCP `tools/list` (`adapters/mcp.py`) and CLI
`tool list/call`. Owner: `crates/bridge-server` (registry + MCP stdio);
hooks `pre_tool/post_tool/on_event` from
`~/.config/muse-cli-bridge/hooks.yaml`, sanitize-filtered args.
Expected test per row: golden MCP frame + schema equality + dispatch.
Required args for rows 8-16 are the exact `input_schema` in tools.py
(schema-equality test is the contract; do not retype from memory).

| # | Tool | Required args | Status |
| --- | --- | --- | --- |
| 1 | `muse_status` | — | TODO |
| 2 | `muse_chat` | `message` (+ `engine`, `model`, `workspace`) | TODO |
| 3 | `muse_new_chat` | — | TODO |
| 4 | `muse_read_last` | — | TODO |
| 5 | `muse_goals` | — | TODO |
| 6 | `muse_ideas` | — | TODO |
| 7 | `muse_feed` | — | TODO |
| 8 | `muse_generate_image` | per schema in tools.py | TODO |
| 9 | `muse_generate_video` | per schema in tools.py | TODO |
| 10 | `muse_doctor` | — | TODO |
| 11 | `muse_plan` | per schema in tools.py | TODO |
| 12 | `muse_grill` | per schema in tools.py | TODO |
| 13 | `muse_goal` | per schema in tools.py | TODO |
| 14 | `muse_replay` | per schema in tools.py | TODO |
| 15 | `muse_approve` | per schema in tools.py | TODO |
| 16 | `muse_raw` | per schema in tools.py | TODO |

## 5. HTTP routes

Source: `src/muse_cli_bridge/server.py` (+ `adapters/openai.py`,
`adapters/anthropic.py`). Owner: `crates/bridge-server` (axum).

| Route | Contract | Expected test | Status |
| --- | --- | --- | --- |
| `GET /v1/models` | model list, default model `muse` (server.py:29,179) | golden body | TODO |
| `POST /v1/chat/completions` | OpenAI shape + SSE streaming, `chatcmpl-` ids, disconnect closes generator (server.py:190) | golden SSE + disconnect | TODO |
| `POST /v1/messages` | Anthropic shape + SSE, `msg_` ids (server.py:272) | golden SSE | TODO |
| bind | loopback default `127.0.0.1:8765`; no new exposed ports | bind tests | TODO |
| admin auth | optional `MUSE2API_ADMIN_KEY` env; Bearer or `x-api-key`, constant-time compare, one bad header cannot veto the other (server.py:32,69-94) | auth matrix tests | TODO |
| errors | fixed secret-free bodies: 401 authentication-required shape per path; 503/502/other fixed messages, never echo exception text (server.py:51-66,97+) | golden error bodies | TODO |

Engines behind the router (owner `bridge-protocol`, source `engines/` +
`router.py` + `auth.py`): Noise-XX gateway, official CLI/MSP, CDP;
`routes.yaml` policy may reorder engines. Hard parts per
`RUST_REWRITE.md`: snow+prost Noise with vendored protobuf descriptors,
curl_cffi Chrome-TLS auth equivalent, CDP without Python services.
Status: TODO.

## 6. Config / credentials — same paths, 0600 rules

Owner: `crates/bridge-core` (paths/metadata) + owning crate per file.
Rule: metadata only in reports; never print token/cookie/password values;
config dir `~/.config/muse-cli-bridge/` (0700), files 0600, atomic
replace, anomaly (missing/loose/oversized/malformed) fails closed.

| Path | Contents / rule | Source | Status |
| --- | --- | --- | --- |
| `approval.json` | mode-only JSON, 0600 | device/tools.py:240, docs/approval-modes.md | TODO |
| `workspaces.json` | allowlisted roots, 0600; missing = cwd | device/tools.py:91-95 | TODO |
| `device.json` + device/auth state | enrolled ids/token pair, 0600, never logged/returned | devices.py:28, device/auth.py | TODO |
| `device-daemon.lock` | 0600 pid/node lock; live owner skipped, never killed | device/lock.py:18 | TODO |
| `approvals.json` | durable 0600 approval inbox shared daemon/CLI | workflow.py:34-38 | TODO |
| `events.jsonl` | 0600 event log, flock append | workflow.py:3-31 | TODO |
| `memory/` | per-session 0600 memory files | workflow.py:33,670+ | TODO |
| `trace.json` | persisted trace toggle, 0600 | trace_config.py:26 | TODO |
| `hooks.yaml` | hook selection per phase; malformed = no hooks | tools.py:31 | TODO |
| `routes.yaml` | router policy reorder | router.py:37 | TODO |
| `vm_id` | cached VM id only, 0600, never a token | engines/noise.py:82,952+ | TODO |
| cookie / `auth.json` / `accounts.json` | loose mode = degraded health, fixed detail | engines/noise.py:701, official.py:22, cdp.py:38 | TODO |
| `~/.config/systemd/user/muse-cli-bridge.service` | autostart unit | cli.py:1252 | TODO |
| `/tmp/muse-bridge-output` | spill files 0600 | BRIDGE.md:23 | TODO |
| `~/Downloads/muse` | TUI downloads after approval | docs/device-operations.md | TODO |

## 7. Approval modes + safety invariants

Sources: `docs/approval-modes.md`, `docs/device-operations.md`,
`BRIDGE.md`, device/tools.py:551-587. Owners: `bridge-core` (modes,
audit) + `bridge-device` (gate) + `bridge-protocol` (workflow gate).
Expected tests: mode matrix x mutating/read-only/safe-grammar, refusal
and fingerprint-mismatch cases, secret-free audit assertions.

| Invariant | Contract | Status |
| --- | --- | --- |
| `on-request` (default) | mutating device commands + shell wait for a human; fallback for missing/invalid/insecure config | TODO |
| `trusted` | auto-approve only 7 in-workspace file tools (`TRUSTED_AUTO_FILE_TOOLS`); shell never | TODO |
| `auto` | every device command executes, no request; explicit persisted opt-in; content-free `approval.auto_granted` audit | TODO |
| workflow gate | bridge mutating methods always request-bound, even in `auto`; fails closed without workflow | TODO |
| safe read grammar | `pwd`, `ls`, `cat <one-file>`, `git status`, `git diff --stat`, `rg <pattern> <path>` -> list-form argv, no shell, no grant any mode | TODO |
| remote invoke | cannot set mode, cannot name approval id/fingerprint (`_REMOTE_APPROVAL_KEYS` stripped) | TODO |
| fingerprint | grant bound to exact request; mismatch = fresh pending id | TODO |
| path safety | allowlisted roots, symlink/hardlink refusal, protected config paths, atomic writes | TODO |
| caps | output/file caps, spill files, shell count/size/lifetime caps, process-group kill | TODO |
| audit/activity | events without argument values; no token/OTP/command payload in docs, logs or audit | TODO |
| ports | device link via gateway `link.invoke`, no open/rest port; HTTP loopback default | TODO |
| token refresh | startup + once-per-outage, re-arm after 30s stable; single-use, state lock, fixed error codes, old 0600 state kept on failure | TODO |
| healthcheck | systemd user timer 2min, auto-restart, log under `~/.local/state/muse-bridge/` (BRIDGE.md:25) | TODO |

## Acceptance gates (from `RUST_REWRITE.md`)

1. Rust unit/integration tests ported from the Python (746) and Bun (208)
   suites; this matrix's rows flip TODO -> done only with passing tests.
2. Golden-frame tests for TUI bridge JSON-lines and MCP.
3. Device parity tests for all 39 commands, including refusals.
4. Live proof on the operator PC with a separate node id before any
   daemon swap; running daemon untouched until parity is proven.
5. Python/Bun removed only in the final parity commit.

CI: `.github/workflows/rust.yml` — fmt/clippy/test/release-size on
push/PR to `main` + `rust-rewrite`; Python/Bun baseline jobs are
conservative (non-blocking) until proven green on GitHub runners.

## Status 2026-12-25 (completion fronts)

Rust workspace: `cargo test --workspace` 161 passed, 0 failed
(core 49, device 7+11, protocol 6+7, server 33, tui 41, cli 7).
`cargo clippy --workspace --all-targets -- -D warnings`: clean.
`cargo fmt --all -- --check`: clean.

Done and proven:
- Noise gateway client in Rust: cookie formats (JSON/Netscape/k=v),
  HTTPS auth api/session -> auth/check -> hatch/token + VM wake,
  websocket + Noise_XX handshake, protobuf envelopes mirroring the
  vendored desc0/desc1 descriptors (golden frames), chunk reassembly,
  _open/_exchange/_request over the 402-route table (path placeholders,
  requestBody/streamMode), chat baseline+history polling with preview
  deltas/final seq/activity, lists (goals/ideas/feed/sessions), raw
  routes, subscribe. Offline integration test: local auth mock +
  websocket Noise responder + goals read, all status 200.
  TUI bridge read/write surfaces run natively over Noise with the
  muse-cli delegation as fallback; hidden device_* methods
  (status/approvals/approve/mode/workspaces) implemented locally.
- Device link live: daemon/refresh/enroll/register implemented;
  isolated node registered live (online, 39 commands), real invokes
  (bridge.health/code.read/code.write/system.run), lock refusal,
  on-request approval created and granted via the Rust CLI, journal
  dedupe. Running Python daemon untouched and online throughout.
- Automations: real command execution (/bin/sh -c, output discarded,
  timeout + process-group kill), due/reschedule/disable, flock claim,
  secret-free audit (digest only), Python record shape preserved.
- TUI in a real PTY: markdown renderer, cards/files/choices,
  copy-on-click, user bubble, typewriter, kitty keyboard
  (Ctrl+Shift+G), demo transport + bin; automated PTY test and tmux
  manual proof (palette 53, composer send, mouse, approvals, clean
  exit). Bridge stdio ping/status/shutdown proven.

Live proof 2026-12-25 (cookie renewed locally via Brave CDP to
~/.config/muse-cli/cookies.txt mode 600, values never printed):
- Noise gateway LIVE: api/session 200, auth/check 200,
  hatch/token 200, websocket upgrade, Noise XX handshake,
  sessions.list read 200. Chat reply proven real (2 chars) in 3s
  after fixing the root cause of the earlier 100s timeout: live
  top-level events carry reply_to_message_id="" (empty string);
  the Rust filter treated "" as a follow-up marker and discarded
  every reply, polling history until timeout while the answer had
  already landed. The filter now mirrors Python truthiness (only a
  non-empty marker rejects), with a regression test.
- TUI bridge bootstrap is native over Noise (connect/sessions/
  open/history/login), no external muse-cli spawn: connect ok
  (vm_id present), 25 sessions, open returned 50 messages.
  Previously connect delegated to `muse-cli status --json`, absent
  from PATH on the operator PC, leaving the TUI on its Fatal screen
  despite a valid cookie.
- TUI Ready in a real PTY (tmux 160x45) against the live gateway:
  boot to Ready, main chat rendered, no fatal/error markers,
  Ctrl+K palette opens, clean exit.

NOT done (explicit, never fake success):
- Device enroll/refresh LIVE: implemented + offline-proven; enroll
  needs the operator OTP, refresh would rotate the running daemon's
  single-use token. Next step: enroll on an isolated config dir, or
  authorize refresh in a maintenance window.
- Matrix rows above remain TODO until each flips with its own
  golden/live proof; the status block is not a blanket flip.

Python/Bun are NOT removed and the running daemon is NOT swapped:
removal/swap only after the enroll/refresh live proofs above and
the remaining matrix rows. The swap step is: build release, stop Python daemon,
start `muse-cli-bridge device daemon` with the same config dir,
verify node online + invoke, then remove Python/Bun in the final
parity commit. No merge to main without a new order.
