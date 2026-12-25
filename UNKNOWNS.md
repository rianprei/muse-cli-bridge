# UNKNOWNS.md
- Approval queue validity + push job-completion: gateway-side, bridge cannot
  change. Probe: gateway release notes / a pushed job completing end-to-end.
- New command names in the descriptor: proven live 2026-12-25 on an isolated
  node first (separate node id + config dir, --no-refresh), then on the real
  daemon; see BRIDGE.md evidence. If a future gateway filters unknown names,
  device.describe on the isolated node is the probe that shows it.
- window.list on Wayland: wmctrl enumerates X11/XWayland windows only;
  native Wayland windows need compositor scripting (KWin D-Bus), not wired.
  The result carries source=wmctrl so the limit is explicit, not silent.
- battery.info on this PC: no Battery entry under /sys/class/power_supply
  (desktop), so present=false is the live answer; parsing is unit-tested
  against a fake sysfs tree.
- docker.list needs a reachable Docker daemon; when it is down the command
  returns docker_unavailable instead of an empty list.
- clipboard backend: wl-copy/wl-paste on Wayland, xclip on X11; a headless
  session with neither returns clipboard_unavailable.
- Idempotency store is in-memory (1h TTL): a daemon restart forgets keys;
  gateway-level retries remain covered by the persisted dedupe journal.
- Interactive sudo/vim over pty: pty proven for commands; full-screen TUI
  input has no stdin channel in foreground pty (bg shells have shell.write).
