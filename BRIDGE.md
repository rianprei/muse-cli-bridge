# BRIDGE.md — muse-cli-bridge contract & evidence (bridge-anything method, 2026-12-23)

System of record: the operator's Linux PC. Client: Muse (device homelink-<device-id>).
Access path: vendor gateway link.invoke -> DeviceTools.dispatch (no open port, no REST exposed).
Contract: DEFAULT_COMMANDS in src/muse_cli_bridge/device/tools.py (32 commands).
Evidence rule: every command below was live-tested or unit-tested; nothing guessed.

## Data areas -> access path -> mode
- Files in allowlisted roots (/home) -> code.*/file.* -> read + write (approval-gated, symlink/hardlink refused, atomic writes)
- Shell -> system.run/shell.* -> exact read-only forms auto-allowed (argv, no shell); everything else approval-gated; pty=true proven live 2026-12-23 (/dev/pts, isatty=True)
- Git -> git.status/diff/log/branch -> read-only argv, GIT_SAFE_CONFIG (fsmonitor/pager off)
- Host/bridge state -> bridge.health/system.info -> read-only, no env/secrets
- Batch -> device.batch -> up to 20 read-only calls, mutating refused per-item
- Activity/autonomy -> activity.* -> timeline, pause/resume, opt-in

## Write safeguards
Approval modes on-request/trusted/auto (local config only, remote invoke cannot target config files),
protected config paths, output/file caps, process-group kill, audit events without argument values.

## Max-2 (2026-12-23)
- 39 commands: +process.list/kill, file.search, net.check, pkg.info, device.batch_write, screen.capture
- code.read: 10000 lines / 240KB byte cap, next_offset pagination, mtime+size cache (stats in bridge.health)
- Output: head/tail compression over 256KB, full output spilled to /tmp/muse-bridge-output (0600)
- Gateway ceiling measured: 250000B result OK, 500000B result_too_large
- Healthcheck: ~/.local/bin/muse-bridge-healthcheck + systemd user timer 2min, log ~/.local/state/muse-bridge/health.log, auto-restart on drop
- Approval mode auto (operator-set) = max autonomy; audit/activity recording stays on; no new ports; secrets never logged
