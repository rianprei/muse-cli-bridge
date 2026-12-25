/**
 * Bridge method names offered by the `/` + Ctrl+K command palette.
 *
 * Keep this list byte-for-byte in sync with `tui_bridge.METHODS` in
 * `../src/muse_cli_bridge/tui_bridge.py`. The Python test
 * `test_palette_methods_match_bridge_methods` compares the two sets, so a
 * method added on one side but not the other fails CI instead of shipping a
 * palette entry the bridge cannot answer (or hiding one it can).
 *
 * 53 names: 24 upstream muse.ai commands, 22 surface/workflow names (including
 * `raw`) and 7 local agent names.
 */
export const METHODS = [
  // 24 upstream bridge commands.
  "connect",
  "login",
  "sessions",
  "open",
  "history",
  "send",
  "new_chat",
  "session_op",
  "status",
  "feed",
  "feed_react",
  "goals",
  "goal",
  "ideas",
  "idea",
  "idea_exec",
  "tasks",
  "task_runs",
  "email",
  "email_thread",
  "files",
  "download",
  "ping",
  "shutdown",
  // 22 pro-surface names: voices, session helpers, raw and workflow.
  "voices",
  "voice",
  "peers",
  "unread",
  "seen",
  "wake",
  "export_data",
  "task_run",
  "feed_prompt",
  "session_start",
  "session_rename",
  "session_pin",
  "session_unpin",
  "session_archive",
  "session_unarchive",
  "session_delete",
  "watch",
  "raw",
  "event_log",
  "replay",
  "plan",
  "grill",
  // 7 local agent names (approvals, background agents, memory, worktrees).
  "request_approval",
  "approve",
  "background",
  "cancel_agent",
  "remember",
  "recall",
  "worktree",
] as const

export type Method = (typeof METHODS)[number]

/**
 * Required params for palette methods that cannot work with an empty object.
 * One place for the UI hint and the tests: selecting one of these opens the
 * JSON-params overlay, everything else dispatches immediately. Keys are the
 * exact names the Python bridge reads from the request frame.
 */
export const METHOD_PARAMS: Record<string, readonly string[]> = {
  send: ["text"],
  open: ["session_id"],
  session_op: ["op", "session_id"],
  session_rename: ["session_id"],
  session_pin: ["session_id"],
  session_unpin: ["session_id"],
  session_archive: ["session_id"],
  session_unarchive: ["session_id"],
  session_delete: ["session_id"],
  goal: ["id"],
  idea: ["id"],
  idea_exec: ["id"],
  feed_react: ["unit", "reaction"],
  task_run: ["id"],
  email_thread: ["id"],
  download: ["path"],
  raw: ["method"],
  event_log: ["kind"],
  plan: ["prompt"],
  grill: ["plan_text"],
  request_approval: ["action", "detail"],
  approve: ["approval_id", "decision"],
  background: ["session", "prompt"],
  cancel_agent: ["agent_id"],
  remember: ["session", "text"],
  recall: ["session"],
  worktree: ["name"],
}

/** Required param names for a method; empty means dispatch with `{}`. */
export function requiredParams(method: string): readonly string[] {
  return METHOD_PARAMS[method] ?? []
}

/** Fixed, content-free message: never echo the rejected JSON back to the UI. */
export const INVALID_JSON_PARAMS = "Invalid JSON params. Use a JSON object with the required fields."
