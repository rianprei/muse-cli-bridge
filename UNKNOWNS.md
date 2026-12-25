# UNKNOWNS.md
- Approval queue validity + push job-completion: gateway-side, bridge cannot change. Probe: gateway release notes.
- Interactive sudo/vim over pty: pty proven for commands; full-screen TUI input has no stdin channel in foreground pty (bg shells now have shell.write). Probe: shell.write + cat test passed 2026-12-23.
- code.read 2000-line cap: bridge-side constant; raising needs gateway payload budget check.
