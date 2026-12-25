# Approval modes: `on-request`, `trusted`, `auto`

**Last Verified:** 2026-11-29
**Audience:** operator running `muse-cli-bridge` on this PC (not a remote agent)
**Source of truth:** the README section "Approval modes" and the shipped code
(`device/tools.py`, `tui_bridge.py`, `muse-tui/src/controller.ts`,
`muse-tui/src/app.tsx`). Version this doc with the bridge; it describes the
current code, not a future roadmap.

## Scope: two gates, one approval inbox

| Gate | Applies to | Mode-dependent? |
| --- | --- | --- |
| Bridge workflow gate | `idea_exec`, `task_run`, `session_delete`, `download`, `session_op` with `op=delete`, non-GET/HEAD/OPTIONS `raw` | No — always request-bound, fails closed without a workflow |
| Device gate | Headless/TUI-embedded device link commands (`code.*`, `system.run`, `shell.*`) | Yes — `on-request`, `trusted` or `auto` |

The pro TUI's `Aprovações` panel and the Ctrl+G / Ctrl+Shift+G shortcuts read
the **shared workflow inbox**, so they can decide bridge mutating requests and
device approval requests from one place. They never bypass the fingerprint
bound to a request.

## Quick reference

| Mode | Mutating device command | Shell (`system.run`) | How it is reached |
| --- | --- | --- | --- |
| `on-request` (default) | Pending request, waits for a human | Pending request, waits for a human | Fail-closed default; also the fallback for a missing/invalid/insecure config |
| `trusted` | Auto-approved only for in-workspace file tools with verified path arguments | Still requires a human | Explicit, persisted operator opt-in |
| `auto` | Executed immediately, no request created | Executed immediately, no request created, no prompt | Explicit, persisted operator opt-in |

The read-only device tools (`code.read`, `code.list`, `code.search`,
`file.info`, `git.status`, `git.diff`, `shell.output`, `shell.list`) and the
small safe `system.run` read grammar (`pwd`, `ls`, `cat <one-file>`,
`git status`, `git diff --stat`, `rg <pattern> <path>`) do not need a grant in
any mode; they are parsed into list-form argv and run without a shell.

## Set or revert the device mode

### From the CLI

```bash
muse-cli-bridge device mode                  # read: {"mode": "on-request"} initially
muse-cli-bridge device mode trusted          # narrow opt-in: in-workspace file tools
muse-cli-bridge device mode auto             # full opt-in: device shell runs without prompts
muse-cli-bridge device mode on-request       # revert to the default posture
muse-cli-bridge device mode --json           # machine-readable read
```

An invalid value is rejected with `error: invalid_approval_mode` on stderr and
a non-zero exit; the stored mode is unchanged. The mode is written to
`~/.config/muse-cli-bridge/approval.json` with mode `0600` and contains only
`{"mode": "<value>"}` — no token, cookie, id or command text. A config-backed
(the embedded TUI) daemon reloads the mode before the next call, so a CLI
switch takes effect without a restart. A daemon started with explicit
`--workspace` flags reads the mode once at startup.

### From the pro TUI

1. Open `muse-cli-bridge tui --pro` (or set `MUSE_TUI_PRO=1`).
2. Go to `Configurações` and click `Alternar modo de aprovação: <mode>`.
3. Each click cycles `on-request` → `trusted` → `auto` → `on-request`. A toast
   confirms the new value; a rejected write shows
   "Não foi possível alterar o modo de aprovação." and keeps the old value.
4. Confirm the mode in the status bar (`· on-request`, `· trusted`, `· auto`).
   It is mirrored from the bridge and refreshed every 15 seconds.

### Rollback (revert to default)

Run `muse-cli-bridge device mode on-request` (or click the toggle until the
status bar reads `· on-request`). This takes effect before the next device call
on a config-backed daemon. Verify with `muse-cli-bridge device mode --json` and
by confirming that a subsequent mutating device action produces a pending
approval instead of executing. There is no automatic expiry of `auto`: the
operator owns the review.

## Approval shortcuts

| Shortcut | Action | Notes |
| --- | --- | --- |
| Ctrl+G | Approve the oldest pending approval | Works from anywhere, including the composer and while an overlay is open |
| Ctrl+Shift+G | Deny the oldest pending approval | Same reach; denial is a no-op for the underlying action |
| Enter / `y` / `a` in the local confirmation modal | Confirm that TUI-local action | The modal used for `download`, `idea_exec`, etc. is separate from the device mode |
| Esc / `n` in the local confirmation modal | Deny that TUI-local action | Esc never silently approves |

If no approval is pending, Ctrl+G / Ctrl+Shift+G report "No pending device
approval." In `auto` mode device invokes create no pending approval, so these
shortcuts apply only to bridge mutating methods. Every grant is checked against
the request-bound fingerprint; an id from a different request yields a fresh
pending id rather than inheriting a grant.

## Security Considerations

### Authentication

- Method: local operator confirmation. `device mode` reads/writes local config
  only; it does not contact a gateway or read a credential.
- Required credentials: none for a mode change. Device commands that need a
  token use the separate 0600 device state (see `device-operations.md`).
- Credential source: no credential store is consulted by `approval.json`; the
  file holds a single mode string under `~/.config/muse-cli-bridge/`.
- Rotation schedule: the mode is not a credential; rotate device tokens with
  `muse-cli-bridge device refresh` per `device-operations.md`.

### Authorization

- Permission model: explicit operator opt-in recorded per user; a workflow
  approval gate for bridge mutating methods; a mode-driven gate for device
  commands.
- Required roles: local operator with write access to the private config dir.
  A remote device invoke cannot set, clear or name an approval id/fingerprint.
- Least-privilege path: keep `on-request`; move to `trusted` only if
  in-workspace file writes are routine; use `auto` only on a single-operator,
  controlled machine after accepting the shell risk below.

### Known Limitations

- `auto` removes the human check for **every** device command, including shell.
  An approved command inherits the user's privileges inside the allowlisted
  cwd; the roots are not a chroot or a sandbox.
- `trusted` never auto-approves shell-like tools: `system.run`, `pty` and
  background forms always fall back to a human request.
- A missing, world/group-readable, oversized, malformed or unknown-mode config
  silently resolves to `on-request`; no anomaly can silently enable `auto`.
- Bridge mutating methods remain gated even in `auto`; only device commands are
  affected by the mode.
- Workaround for a noisy workflow: use `trusted` to auto-approve bounded
  in-workspace file tools instead of enabling `auto`. This keeps shell approvals
  human-only.
- Risk acceptance template: `auto` enabled by `<OPERATOR>` on `<DATE>`,
  reviewed `<REVIEW_DATE>`; the bridge has no automatic expiry, so schedule the
  review manually. Approval of this change is the operator's own decision.

## Threat Model

### Assets

| Asset | Sensitivity | Location | Access pattern |
| --- | --- | --- | --- |
| Mode value (`approval.json`) | MEDIUM | `~/.config/muse-cli-bridge/` (0600) | Read by CLI/TUI/daemon; write by local operator only |
| Pending approval inbox | MEDIUM | In-process workflow | Read/decide via TUI, CLI and device gate |
| Device shell privileges | HIGH | Allowlisted workspace roots | Granted per mode; inherits user privileges |
| Device credentials (separate subsystem) | CRITICAL | 0600 device state | DeviceAuth only; never touched by a mode change |

### Threats

| Threat | Impact | Likelihood | Mitigation |
| --- | --- | --- | --- |
| Remote invoke sets `auto` to skip approvals | HIGH | LOW | Mode setter is local-only; remote approval keys are stripped from invoke params |
| Local compromise writes a permissive mode | HIGH | LOW | 0600 file + 0700 config dir; anomaly fails closed to `on-request` |
| `trusted` used as a shell bypass via `system.run` | HIGH | MEDIUM | Shell tools are excluded from the trusted allowlist; path arguments are resolved against roots |
| Stale grant reused for a different command | HIGH | MEDIUM | Request-bound fingerprint; mismatch issues a fresh pending id |
| Accidental `auto` on a shared machine | HIGH | MEDIUM | Explicit opt-in, visible status-bar mode, content-free `approval.auto_granted` audit event |

### Assumptions

- The local user account and `~/.config` are trusted; this is not a sandbox
  boundary against a compromised local user.
- The device link runs binaries on this PC and sees only allowlisted roots; it
  does not control the muse.ai remote VM or GUI.
- No token, OTP or command payload appears in docs, logs or audit events.

## Error handling and verification

| Condition | Behaviour |
| --- | --- |
| Invalid mode written from CLI | `error: invalid_approval_mode`, exit 1, stored mode unchanged |
| TUI cannot persist a mode | Fixed error toast; store and status bar keep the previous mode |
| Config missing / insecure / malformed | Load resolves to `on-request` |
| `auto` grants a mutating device command | Content-free `approval.auto_granted` audit event with action name only |

Operator checklist (owner: local operator):

- [ ] `muse-cli-bridge device mode --json` matches the status bar after a 15s refresh.
- [ ] `stat -c '%a' ~/.config/muse-cli-bridge/approval.json` reports `600`.
- [ ] After reverting to `on-request`, a mutating device call returns `pending` instead of running.
- [ ] No secret or command detail appears in CLI output or the event log.
- [ ] `auto` enablement has a recorded operator, date and review date.

## Related documentation

- `../README.md` — "Approval modes", "Web-faithful TUI (`--pro`)", "Troubleshooting".
- `device-operations.md` — device token refresh, downloads and the pro TUI workflow.
