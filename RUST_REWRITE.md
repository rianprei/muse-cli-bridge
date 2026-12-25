# Rust rewrite — full parity plan

Goal: replace the Python bridge and Bun/OpenTUI TUI with one Rust binary,
without changing the running daemon until parity is proven.

Baseline: main at 181ae82. Python src 13,710 LOC + tests 15,780 LOC;
TUI src 6,451 LOC + tests 4,557 LOC. Baseline tests: Python 746 passed,
Bun/TUI 208 passed.

## Workspace shape

- `crates/bridge-core` — models, config paths, credential metadata,
  sanitize/redact, approval modes, activity/audit, workflow primitives.
- `crates/bridge-device` — device link/framing/auth/lock/autostart and the
  39-command tool surface with the same approval and path-safety rules.
- `crates/bridge-protocol` — Muse engines: Noise-XX + protobuf,
  official CLI/MSP, CDP, router, TUI JSON-lines bridge methods.
- `crates/bridge-server` — OpenAI/Anthropic HTTP, MCP stdio, ACP pass-through,
  tool/hook/automation registries.
- `crates/bridge-tui` — ratatui/crossterm TUI with visual and shortcut parity.
- `crates/muse-cli-bridge` — the single binary and CLI surface.

## Parity contracts

- CLI: exec, doctor, route, serve, chat, tui, trace, tool list/call,
  hook list, automation list/add/run, device status/refresh/mode/enroll/
  approvals/approve/daemon/autostart/register.
- Device: 39 commands — activity.* (5), bridge.health, code.* (9),
  device.batch, device.batch_write, file.* (5), git.* (4), net.check,
  pkg.info, process.* (2), screen.capture, shell.* (6), system.* (2).
- TUI bridge: the exact 53 method names (crates/bridge-protocol/src/methods.rs),
  including required-params behavior and fixed error copy.
- HTTP: GET /v1/models, POST /v1/chat/completions, POST /v1/messages,
  loopback default, optional admin-key auth, fixed error bodies.
- MCP/tools: the canonical 16 `muse_*` tools (crates/bridge-server/src/tools.rs).
- Config/credentials: same paths and 0600 rules; metadata only in reports;
  never print token, cookie or password values.
- Safety: approval modes on-request/trusted/auto, protected config paths,
  symlink/hardlink refusal, atomic writes, output caps + spill files,
  audit/activity without argument values, no new exposed ports.

## Hard parts, in order

1. Noise-XX gateway + vendored protobuf descriptors (`snow` + `prost`).
2. Auth HTTPS where Python uses curl_cffi Chrome TLS fingerprinting.
3. CDP engine parity without the Python muse-bridge services.
4. TUI visual parity: chat list, transcript, composer, right panel,
   approvals, palette, overlays, themes, mouse and shortcuts.
5. PTY/shell/process semantics and approval queue behavior.

## Acceptance

- Rust unit/integration tests ported from the Python and Bun suites.
- Golden-frame tests for TUI bridge JSON-lines and MCP.
- Device command parity tests for all 39 commands, including refusals.
- Live proof on the operator PC with a separate node id before any daemon swap.
- Python/Bun code is removed only in the final parity commit.


## Status 2026-12-25 — DONE, Rust-only

Live Noise gateway proven (auth 200s, websocket upgrade, Noise XX
handshake, sessions.list 200, real chat reply in 3s); TUI Ready in a
real PTY against the live gateway; device link live with an isolated
node (39 commands, real invokes, lock, approvals); automations
executing; parity dispatch tests for all 39 device commands, 53 TUI
methods + hidden, and 16 MCP tools. External muse-cli/Python
delegation removed; Python and Bun trees deleted; CI is Rust-only.
Enroll/refresh are implemented and offline-proven; a fresh live enroll
needs the operator OTP by design and live refresh is not run against
the running daemon (single-use token). No merge to main and no daemon
swap without a new order.
