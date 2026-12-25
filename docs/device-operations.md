# Device operations: token refresh, downloads and the pro TUI workflow

**Last Verified:** 2026-11-29
**Audience:** operator of `muse-cli-bridge` on this PC
**Source of truth:** `../README.md` and the shipped code (`device/auth.py`,
`device/link.py`, `cli.py`, `muse-tui/src/`). No real token, OTP, cookie or
credential appears here; every value that would be sensitive is a placeholder.

## Device token refresh

**Last Verified:** 2026-11-29

Browser cookies and device credentials expire independently. `muse-cli status`
can stay healthy while the device link reports `connection_failed`; renew the
device credentials rather than re-logging into the browser.

### Automatic renewal

- The standalone daemon and the embedded TUI daemon call the same best-effort
  renewal at startup, before connecting.
- The link calls it once on the first `connection_failed` of an outage, before
  the next reconnect. Refresh tokens are single use, so a failure does not
  spin: the one-per-outage budget re-arms only after a registration stays up
  for the 30s stability window. A registration that drops immediately does not
  reset backoff or re-arm renewal.
- A failed renewal keeps the previous `0600` state and logs one fixed code; an
  auth error or client exception is never logged verbatim because its text can
  quote a token.

### Manual refresh

```bash
muse-cli-bridge device refresh            # "device token refreshed"
muse-cli-bridge device refresh --json     # {"status":"refreshed","enrolled":true,"message":"device token refreshed"}
muse-cli-bridge device status [--json]    # read-only state, no token value
```

The refresh replaces the device token pair and the VM auth token in place under
the state lock: a concurrent daemon and CLI refresh cannot double-spend a
single-use token or interleave writes. A post-request comparison detects an
out-of-band change before committing.

| Fixed error | Meaning | Operator action |
| --- | --- | --- |
| `not_enrolled` | No usable device/vm pair, sdk token or node id | Re-enrol (below) |
| `refresh_failed` | Upstream refused the refresh, or returned an unchanged/empty pair | Re-check `device status`, then retry once |
| `fetch_vms_failed` | No VM could be selected with the new token | Retry; treat repeated failure as an enrolment problem |
| `refresh_conflict` | Another writer changed the pair while the refresh was in flight | Re-check `device status` before any retry |

Re-enrolment when necessary (never put the real value in argv or a log):

```bash
muse-cli-bridge device enroll --contact <EMAIL_OR_PHONE>
muse-cli-bridge device enroll          # reads the code without echo
```

### Rollback/recovery

Refresh is an in-place token rotation with no CLI rollback command. A failed
refresh leaves the old state untouched; a successful one is effective for the
next connect. If a credential is suspected compromised, re-enrol as above and
verify with `device status --json`. No token value is ever printed.

## Troubleshooting downloads

**Last Verified:** 2026-11-29

### TUI file downloads

- In the Files view (`Alt+7` or the sidebar), `↵ download` on a file, or
  clicking a file chip in the transcript, saves it to `~/Downloads/muse`.
- The TUI always shows a local "Download this file?" confirmation. On approval
  it calls the bridge's `download` method, which is gated by a request-bound
  approval with a 300s TUI timeout. Use the `Aprovações` panel, Ctrl+G to grant
  or Ctrl+Shift+G to deny. The device approval mode does not bypass this local
  confirmation; `auto` governs device invokes only.
- Results are fixed toasts: `Saved <file>`, `Already saved: <file>` or
  `Download failed: <error>`. No raw command output is rendered.

### Long-running device shell commands

A download executed through a device shell is a `system.run` command. Use
`background: true` for long commands:

```json
{"command": "curl -fL --output <DEST> <DOWNLOAD_URL>", "background": true}
```

Replace `<DEST>` with a path inside an allowlisted workspace root and
`<DOWNLOAD_URL>` with the intended URL; no credentials belong in either value.
Then poll the returned `shell_id` (for example `bg1`):

```json
{"shell_id": "bg1", "wait_s": 30}
```

- `shell.output` returns output with a `next_offset`; pass it back as `since`
  for the next chunk (`wait_s` is capped at 30).
- `shell.list` shows background shells and their status. Check it before
  starting another if a command looks stuck.
- `shell.kill` stops a shell. Background shells are capped in count, output
  size and lifetime and are killed as a process group on cancellation.
- `background: true`, `pty: true`, a longer timeout, or shell metacharacters
  make `system.run` fall back to the approval gate in `on-request`/`trusted`
  mode. In `auto` mode it runs with no prompt and full shell privileges inside
  the chosen cwd. The cwd is an allowlisted directory, not a chroot.

Operator checklist (owner: local operator):

- [ ] Destination is inside a configured workspace root (`Configurações` shows the roots).
- [ ] Long commands use `background: true` and are polled, not left unbounded.
- [ ] Pending bridge approvals are decided with the panel or Ctrl+G/Ctrl+Shift+G.
- [ ] No URL or path in this record contains a token or credential.

## Pro TUI workflow

**Last Verified:** 2026-11-29

1. Launch with `muse-cli-bridge tui --pro` (or `MUSE_TUI_PRO=1`). `bun` must be
   on PATH; the CLI `exec`s the vendored OpenTUI app and forwards extra args.
2. The TUI's child process is `python3 -m muse_cli_bridge` — our JSON-lines
   bridge with the approval gate and workflow, not upstream `muse_cli.bridge`.
   `MUSE_CLI_PYTHON` and `PYTHONPATH` are primed to the running interpreter and
   our `src/` tree; an explicit `MUSE_CLI_PYTHON` override wins.
3. When this PC is enrolled, the TUI starts the local device daemon inside its
   own bridge process and shows `device online` in the status bar. A private
   0600 pid/node lock prevents a second link with the same node id from
   registering; a live owner is skipped with a fixed log line, never killed.
   The link shuts down cleanly on TUI exit.
4. Work in the captured Portuguese layout: `Conversa`, `Pesquisar`,
   `Criar um espaço`, `Atividade`, `Aprovações`, `Identidade`, `Tarefas`,
   `Configurações`, `Anexar arquivo`, `Ligar`, `Fechar painel`,
   `Baixar o app Muse`, `Voltar à conversa principal`, `Opções de avatar`.
   The status bar shows connection, short device id, unread count, approval
   mode, device online/offline and workspace count.
5. `Aprovações` lists real pending approvals with command/path detail;
   Aprovar/Negar calls `device_approve` with the exact pending id. Ctrl+G and
   Ctrl+Shift+G do the same for the oldest pending approval from anywhere.
6. In `Configurações`, add or remove workspace roots and click
   `Alternar modo de aprovação` to cycle the device mode. See
   `approval-modes.md` before enabling `auto`.
7. Useful keys: Ctrl+K or `/` for the command palette, Ctrl+P to jump, Ctrl+T
   for the light/dark theme, Ctrl+N for a new side chat, F1 for help, Ctrl+C to
   clear the composer or quit when empty. The TUI's `send` is local, so
   suspended-VM auto-wake stays reachable.
8. No token, OTP or raw command result is ever rendered; every TUI action goes
   through the bridge. `bun run build` produces the distributable bundle.

## Security Considerations

### Authentication

- Method: local operator confirmation and enrolled device credentials. No
  credential is created by this bridge and none is printed.
- Required credentials: the enrolled device state used by the daemon; use
  placeholders such as `<EMAIL_OR_PHONE>` when re-enrolling.
- Credential source: the private 0600 device/auth state under
  `~/.config/muse-cli-bridge/`; credential files are reused, not copied.
- Rotation schedule: renew with `device refresh` when expiry is reported or on
  a `connection_failed`; automatic renewal runs at daemon startup and once per
  outage.

### Authorization

- Permission model: request-bound workflow approval for bridge mutating
  methods; mode-driven gate for device commands; workspace roots as an
  additional path allowlist.
- Required roles: local operator with write access to the private config dir.
- Least-privilege path: keep `on-request`, decide approvals in `Aprovações` or
  with Ctrl+G/Ctrl+Shift+G, and use `background: true` with bounded timeouts
  for long downloads.

### Known Limitations

- The device link runs on this PC and can only see allowlisted local roots; it
  does not control the muse.ai GUI or remote VM and is not a sandbox escape or
  chroot. An approved command inherits the user's privileges.
- `auto` mode executes device shell commands without a prompt; enable it only
  on an operator-controlled machine and record the decision (see
  `approval-modes.md`).
- TUI-local mutating actions keep their own confirmation modal even in `auto`.
- Workaround for an expiring token: `device refresh`; do not disable TLS or
  relax file permissions to work around an auth failure.
- Risk acceptance: any move to `auto` is recorded by `<OPERATOR>` on `<DATE>`
  with a review date; there is no automatic expiry in the bridge.

## Threat Model

### Assets

| Asset | Sensitivity | Location | Access pattern |
| --- | --- | --- | --- |
| Device token pair / VM auth token | CRITICAL | 0600 device state under `~/.config/muse-cli-bridge/` | Read by DeviceAuth/link; never logged or returned |
| Workspace files | HIGH | Allowlisted local roots | Read/write via device tools under the active approval mode |
| Downloaded files | MEDIUM | `~/Downloads/muse` | Written by the TUI `download` method after approval |
| Pending approvals | MEDIUM | In-process workflow inbox | Read/decide by TUI, CLI and device gate |

### Threats

| Threat | Impact | Likelihood | Mitigation |
| --- | --- | --- | --- |
| Stale token causes repeated `connection_failed` | MEDIUM | MEDIUM | Startup + one-per-outage refresh, re-armed after a 30s stable session |
| Token leaked through an error path | CRITICAL | LOW | Fixed error codes, no exception text in logs/CLI output |
| Long download blocked by a short command timeout | LOW | MEDIUM | `background: true` with `shell.output` polling |
| Shell command escapes the intended directory | HIGH | MEDIUM | Allowlisted roots with symlink checks; approval gate; `auto` risk acceptance |
| Unauthorized approval grant | HIGH | LOW | Request-bound fingerprint; exact pending id only |

### Assumptions

- The operator controls this PC and its `~/.config` permissions.
- Placeholders in this doc stand in for all real credentials and destinations.
- The TUI and daemon share one 0600 lock; a second registration fails soft.

## Error handling summary

| Situation | Result |
| --- | --- |
| `device refresh` failure | Fixed error code on stderr, exit 1, previous 0600 state kept |
| `device mode` invalid value | `error: invalid_approval_mode`, exit 1, stored mode unchanged |
| Download approval denied/times out | No download; TUI reports the fixed failure/timeout |
| No pending approval for Ctrl+G/Ctrl+Shift+G | "No pending device approval." toast |

## Related documentation

- `../README.md` — "Advanced", "Approval modes", "Web-faithful TUI (`--pro`)", "Troubleshooting".
- `approval-modes.md` — mode semantics, shortcuts, threat model and rollback.

## Bridge-anything maximization (2026-12-25)

49 device commands (39 + clipboard.get/set, notify.send, service.status,
service.restart, journal.tail, disk.info, battery.info, window.list,
docker.list). Contract, gates, params and evidence per command: BRIDGE.md.
Strict descriptor validation, dry_run previews and idempotency_key replay
are enforced in dispatch; audit events carry duration_ms. Sensitive reads
(clipboard.get, journal.tail) are approval-gated and refused in batch.
