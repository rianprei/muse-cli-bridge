# BRIDGE.md — muse-cli-bridge contract & evidence (bridge-anything method)

System of record: the operator's Linux PC. Client: Muse (device homelink-<device-id>).
Access path: vendor gateway link.invoke -> DeviceTools.dispatch (no open port, no REST exposed).
Contract: `crates/bridge-device/src/commands_v2.json` (descriptor advertised in
link.register) == `COMMAND_NAMES` in `crates/bridge-device/src/lib.rs` == this file.
A drift-guard test (`tests/contract_max.rs`) fails if any of the three diverges.
Evidence rule: every command below is unit/contract-tested and live-tested on the
operator PC before it is advertised; nothing guessed, no stub announced.

## Method placar (2026-12-25 maximization)
- Already had (Python Max-2, ported to Rust): 39 commands, safe-forms, PTY,
  batch/batch_write, bridge.health, system.info, git.log/branch, shell.write,
  process.*, file.search, net.check, pkg.info, screen.capture, code.read cache,
  output compression + spill, healthcheck timer, dedupe journal, daemon flock,
  sd_notify watchdog (Type=notify, WatchdogSec=30), activity/audit append-only,
  approval modes, protected config paths, loopback HTTP bind, MCP tools/list+call.
- Missing -> closed in this round: strict descriptor validation (unknown param /
  wrong type / missing required refused as invalid_params, no silent coercion),
  dry_run previews on writes, idempotency_key replay/conflict on mutating
  commands, audit duration_ms + structured invoke log (request_id, command,
  status, duration; never values), HTTP admin key stored only as SHA-256 hash
  with per-route scopes (models/chat) + x-request-id log, descriptor/docs drift
  guard test, this per-command table, UNKNOWNS/DATA-PROTECTION refresh.
- Maximized beyond 39: +10 host commands (49 total), each argv-form, capped,
  honest fixed error code when the host tool is unavailable:
  clipboard.get, clipboard.set, notify.send, service.status, service.restart,
  journal.tail, disk.info, battery.info, window.list, docker.list.
  Sensitive reads (clipboard.get, journal.tail) are approval-gated and refused
  in device.batch; service.restart refuses the bridge's own unit
  (self_restart_refused: the healthcheck timer owns that restart).

## Safeguards (named)
- Approval: modes on-request/trusted/auto from local config only; remote invoke
  cannot target config files (protected paths) nor name an approval id.
- Validation: descriptor-first (contract.rs); batch inner calls validated too.
- Dry-run: dry_run=true validates + previews, no approval, no mutation.
- Idempotency: idempotency_key (mutating only), same key+params replays the
  stored result for 1h in-memory, different params = idempotency_conflict;
  gateway retries also covered by the persisted invoke dedupe journal.
- Audit: activity.jsonl append-only 0600, fields ts/task_id/kind/command/
  status/duration_ms only; structured stderr log per invoke, no values.
- Bind/auth: device link is outbound-only (no listening port); optional HTTP
  surface binds 127.0.0.1:8765 by default, admin key hashed + scoped.
- Caps: file 2MB, code.read 10000 lines/240KB, output 256KB head/tail +
  0600 spill, clipboard 64KB, journal 200 lines/60KB, batch 20 calls, shells 16.
- Three lines: no unauthenticated internet port, no secret logged/printed,
  audit record never deleted by the bridge.

## Commands (49)

| command | gate | required | optional | meta | description |
|---|---|---|---|---|---|
| activity.config | read; approval on set | - | proactive_read_only:boolean, local_opt_in:boolean, approval_instructions:string | idempotency_key | Get or set autonomy config: proactive_read_only, local_opt_in, approval_instructions (set requires approval). |
| activity.correct | approval | task_id:string, text:string | - | idempotency_key | Attach a correction to a task id on its timeline (requires approval). |
| activity.list | read-only | - | task_id:string, limit:integer | - | Activity timeline per task id plus autonomy config (read-only). |
| activity.pause | read-only | - | - | - | Pause local/scheduled work: mutating invokes are refused until resume. |
| activity.resume | approval | - | - | idempotency_key | Resume paused local work (requires approval). |
| battery.info | read-only | - | - | - | Battery state from /sys/class/power_supply (read-only); present=false on desktops. |
| bridge.health | read-only | - | - | - | Bridge health snapshot (read-only): version, approval mode, roots count, shells, uptime, limits. No secrets. |
| clipboard.get | approval | - | - | idempotency_key | Read clipboard text, capped 64KB (sensitive read, requires approval). |
| clipboard.set | approval | text:string | - | dry_run, idempotency_key | Set clipboard text, max 64KB (requires approval). |
| code.copy | approval | src:string, dst:string | - | dry_run, idempotency_key | Copy a file inside the workspace (requires approval). |
| code.delete | approval | path:string | - | dry_run, idempotency_key | Delete one regular file in the workspace (requires approval). |
| code.edit | approval | path:string, old_string:string, new_string:string | replace_all:boolean | dry_run, idempotency_key | Replace an exact, unique string in a workspace file (requires approval). |
| code.list | read-only | - | path:string, pattern:string, grep:string, ignore_case:boolean, limit:integer | - | List or grep files under a workspace folder without a shell. |
| code.mkdir | approval | path:string | - | dry_run, idempotency_key | Create a directory, including parents, in the workspace (requires approval). |
| code.read | read-only | path:string | offset:integer, limit:integer | - | Read a UTF-8 text file in the workspace with line numbers. |
| code.rename | approval | src:string, dst:string | - | dry_run, idempotency_key | Rename or move a file between two workspace paths (requires approval). |
| code.search | read-only | query:string | path:string, ignore_case:boolean, limit:integer | - | Recursive, regex-based text search in the workspace (read-only). |
| code.write | approval | path:string, content:string | - | dry_run, idempotency_key | Create or overwrite a text file in the workspace (requires approval). |
| device.batch | read-only | calls:array | - | - | Run up to 20 read-only commands in one invoke (code.read/list/search, file.info/sha256, git.*, bridge.health, system.info, shell.list/output, activity.list). Mutating commands are refused per-item. |
| device.batch_write | approval | calls:array | - | dry_run, idempotency_key | Up to 20 explicitly listed file mutations in one invoke under one approval (code.write/edit/delete/rename/mkdir/copy, file.write_base64). |
| disk.info | read-only | - | path:string, all:boolean | - | Filesystem usage via df -B1 (read-only). |
| docker.list | read-only | - | all:boolean, limit:integer | - | List Docker containers via docker ps (read-only). |
| file.info | read-only | path:string | - | - | Return mode, size and directory/file flags for a workspace path (read-only). |
| file.read_base64 | read-only | path:string | offset:integer, length:integer | - | Read a chunk of a workspace file as base64 (read-only). Use offset/length to page large files; returns sha256 of the chunk. |
| file.search | read-only | query:string | path:string, ignore_case:boolean, limit:integer | - | Structured ripgrep search in workspace (read-only): path, line, text. |
| file.sha256 | read-only | path:string | - | - | SHA-256 and size of a workspace file (read-only). |
| file.write_base64 | approval | path:string, base64:string | offset:integer | dry_run, idempotency_key | Write a base64 chunk to a workspace file (requires approval). offset=0 truncates/creates; offset>0 must equal current size (append). Returns size and sha256 of chunk. |
| git.branch | read-only | - | path:string | - | Current git branch + short HEAD (read-only). |
| git.diff | read-only | - | path:string | - | Run git diff --stat via list-form argv in the workspace (read-only). |
| git.log | read-only | - | path:string, limit:integer | - | git log --oneline -n via list-form argv (read-only). |
| git.status | read-only | - | path:string | - | Run git status --short via list-form argv in the workspace (read-only). |
| journal.tail | approval | - | unit:string, lines:integer, priority:string | idempotency_key | Tail the systemd user journal, capped (sensitive read, requires approval). |
| net.check | read-only | host:string, port:integer | timeout_s:number | - | TCP connect check host:port, short timeout (read-only). |
| notify.send | approval | title:string | body:string, urgency:string | dry_run, idempotency_key | Send a desktop notification via notify-send (requires approval). |
| pkg.info | read-only | name:string | - | - | Installed package info via dpkg-query/pacman/rpm (read-only) + binary path. |
| process.kill | approval | pid:integer | signal:string | dry_run, idempotency_key | Kill one process by pid, TERM default or KILL (requires approval; refuses pid<=1 and bridge itself). |
| process.list | read-only | - | filter:string, limit:integer | - | List processes (read-only): pid, ppid, cpu, mem, comm; optional filter/limit. |
| screen.capture | approval | - | path:string | dry_run, idempotency_key | Silent screenshot via spectacle/grim to a workspace PNG (requires approval). Returns path+bytes. |
| service.restart | approval | unit:string | - | dry_run, idempotency_key | Restart a systemd user unit (requires approval; the bridge unit itself is refused). |
| service.status | read-only | unit:string | - | - | systemd user unit status via systemctl show (read-only). |
| shell.kill | read-only | shell_id:string | - | - | Stop a background shell. |
| shell.list | read-only | - | - | - | List background shells and their status. |
| shell.output | read-only | shell_id:string | since:integer, wait_s:integer | - | Read new output from a background shell. |
| shell.pause | approval | shell_id:string | - | idempotency_key | Pause a background shell (SIGSTOP; requires approval). |
| shell.resume | approval | shell_id:string | - | idempotency_key | Resume a paused background shell (SIGCONT; requires approval). |
| shell.write | approval | shell_id:string, text:string | eof:boolean | idempotency_key | Write text to a background shell stdin (requires approval). Enables interactive prompts in bg shells. |
| system.info | read-only | - | - | - | Host snapshot (read-only): OS, kernel, arch, CPU count, load, memory, disk of workspace, uptime. No env/secrets. |
| system.run | approval (safe forms auto) | command:string | cwd:string, timeout_ms:integer, timeout_s:number, background:boolean, pty:boolean | dry_run, idempotency_key | Run an approved command in a shell inside the workspace. Strict read-only forms (pwd, ls, cat, git status, git diff --stat, rg) run without approval. Set background=true for a long-running process or pty=true for a terminal. Approval grants full shell privileges inside the chosen cwd (an allowlisted directory, not a chroot). |
| window.list | read-only | - | - | - | List X11/XWayland windows via wmctrl (read-only). |

## Evidence
- Contract/drift/validation/dry-run/idempotency/audit: `cargo test -p bridge-device --test contract_max`
- All-39 parity dispatch + approval/path safety: `cargo test -p bridge-device --test parity39`
- Link register/invoke/dedupe/auth: `cargo test -p bridge-device --test link_auth`
- MCP list/call + HTTP auth/scopes: `cargo test -p bridge-server`
- Live: isolated node (separate node id + config dir, --no-refresh) first,
  then the real daemon via device.invoke (bridge.health + new commands).
- Healthcheck: systemd user timer 2min, auto-restart on drop;
  watchdog: sd_notify READY/WATCHDOG, WatchdogSec=30 in the unit.
- Gateway ceiling measured earlier: 250000B result OK, 500000B result_too_large.
