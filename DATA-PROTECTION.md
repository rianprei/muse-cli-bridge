# DATA-PROTECTION.md
Bridge returns only what a command explicitly reads inside allowlisted roots,
plus the named host reads (service/journal/disk/battery/window/docker/
clipboard) the operator approved by running the daemon in its approval mode.
No env vars, cookies, tokens or credentials are returned by
bridge.health/system.info/disk.info/battery.info.
Sensitive reads (clipboard.get, journal.tail) are approval-gated, refused in
device.batch, capped, and never written to audit or logs.
Audit/activity logs store command names, status, duration and ids only —
never argument or result values. The structured invoke/HTTP logs carry
request id, command/route, status and duration only.
The HTTP admin key is stored only as a SHA-256 hash, scoped per route class,
and never logged or echoed. Secrets in files the user asks to read travel
only to the user's own Muse session. The audit record is append-only and
is never deleted by the bridge.
