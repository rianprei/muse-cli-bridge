# DATA-PROTECTION.md
Bridge returns only what a command explicitly reads inside allowlisted roots.
No env vars, cookies, tokens or credentials are returned by bridge.health/system.info.
Audit/activity logs store command names, ok/error and duration only — never argument or result values.
Secrets in files the user asks to read travel only to the user's own Muse session.
