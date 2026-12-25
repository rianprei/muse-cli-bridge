export type Chat = { session_id: string | null; title: string }

export type Session = {
  session_id: string | null
  title: string
  is_thread: boolean
  pinned: boolean
  archived: boolean
  updated_at_ms: number
  unread: number
}

export type FileRef = {
  path: string
  kind?: string
  mime?: string
  label?: string
  byte_len?: number
}

/** Quick replies the agent offered; `selected` is the one already picked, if any. */
export type Choice = { id: string; options: string[]; selected: string | null }

/** A link, browser task or other widget the agent showed, drawn as a small card. */
export type Card = {
  id: string | null
  kind: string
  title: string
  subtitle: string | null
  url: string | null
  status: string | null
}

export type Message = {
  seq: number
  id: string
  role: "user" | "assistant"
  text: string
  at_ms: number
  final: boolean
  push: boolean
  files: FileRef[]
  choices?: Choice[]
  card?: Card | null
  /** An image, file or card the agent added after its text, not a reply of its own. */
  widget?: boolean
}

export type ConnectionState = "connecting" | "online" | "offline" | "auth_needed"

/** The complete, closed set of error kinds. Derived type stays identical. */
export const ERROR_KINDS = ["auth", "not_found", "gateway", "timeout", "bad_request", "internal", "bridge"] as const
export type ErrorKind = (typeof ERROR_KINDS)[number]

export type BridgeErrorShape = { kind: ErrorKind; message: string; status?: number; code?: string }

export type FeedUnit = {
  id: string
  title: string
  date?: string
  edition?: string
  summary?: string
  reaction?: string | null
  emoji?: string | null
  kicker?: string | null
  category?: string | null
  source?: string | null
  why?: string | null
}

export type Goal = { id: string; title: string; status?: string; subtitle?: string }
export type Idea = { id: string; title: string; section?: string; summary?: string }
export type Task = {
  id: string
  title: string
  mode?: string
  enabled?: boolean
  schedule?: string
  next_run?: string | null
  timezone?: string
}
export type TaskRun = {
  run_id: string
  job_id: string
  status?: string
  trigger?: string
  scheduled?: string | null
  summary?: string | null
  error?: string | null
}
export type MailThread = {
  id: string
  subject?: string
  messages?: number
  participants?: unknown
  last_from?: string
  last_date?: string | null
  preview?: string
}
export type MailMessage = {
  id: string
  thread_id?: string
  direction?: string
  from?: string
  to?: unknown
  subject?: string
  date?: string | null
  text?: string
  attachments?: { index: number; filename?: string; mime?: string; size?: number }[]
}
export type ChatFile = FileRef & { seq?: number; message_id?: string }

/**
 * One audited row from the Python bridge's append-only event log. The bridge
 * writes `{seq, ts, kind, payload, session?}` with a sanitized payload (0600
 * file, flock, 64KB cap); `ts` is wall-clock seconds. The TUI only reads it
 * back through `replay`.
 */
export type EventRow = {
  seq: number
  kind: string
  payload: Record<string, unknown>
  session?: string | null
  /** Unix seconds from EventLog.append; rendered as HH:MM:SS in the timeline. */
  ts?: number
  at_ms?: number
}

export type Events = {
  ready: { version: string; demo: boolean }
  connection: { state: ConnectionState; detail?: string }
  message: { session_id: string | null; message: Message }
  draft: { session_id: string | null; message: Message }
  thinking: { session_id: string | null; since_ms: number }
  /** A real action the model performed for this answer (search, file edit, tool phase). */
  activity: {
    session_id: string | null
    activity: { type: string; title: string; status_title: string; status: string; at_ms: string }
  }
  /** One live event from the gateway subscription or local device audit log. */
  trace: { source: "gateway" | "device"; row: Record<string, unknown> }
  idle: { session_id: string | null; replied: boolean }
  unread: unknown
  log: { level: string; text: string }
  exit: { code: number | null; reason: string }
  "device.approval": { approval_id: string; detail: string; action: string }
  /** Advisory link state mirrored from the embedded daemon; no tokens. */
  "device.status": { enrolled?: boolean; online?: boolean; local_register?: boolean; mode?: string }
  /** The Noise XX link registered or dropped. */
  "device.linked": { online: boolean; detail?: string }
  /** The device was unpaired; the link will not reconnect until re-enrolled. */
  "device.unpaired": { detail?: string }
  /** Fixed daemon failure code; exception text is never forwarded. */
  "device.error": { code: string }
}

export type Methods = {
  connect: [{}, { vm_id?: string; chat: Chat; identity?: any }]
  login: [{}, { ok: boolean; log: string }]
  sessions: [{ archived?: boolean }, { sessions: Session[] }]
  open: [{ session_id: string | null; title: string; limit?: number }, { chat: Chat; messages: Message[] }]
  history: [{ limit?: number; before_seq?: number }, { messages: Message[] }]
  send: [{ text: string; attachments?: string[] }, { sent: boolean; baseline: number }]
  new_chat: [{ title?: string }, { chat: Chat }]
  session_op: [{ op: string; session_id: string; title?: string }, any]
  status: [{}, { vm_id?: string; sessions?: number; unread?: any; identity?: any }]
  feed: [{ limit?: number }, { units: FeedUnit[] }]
  feed_react: [{ unit: string; reaction: string }, any]
  goals: [{}, { goals: Goal[] }]
  goal: [{ id: string }, any]
  ideas: [{}, { ideas: Idea[] }]
  idea: [{ id: string }, any]
  idea_exec: [{ id: string }, any]
  tasks: [{}, { tasks: Task[] }]
  task_runs: [{ job?: string; limit?: number }, { runs: TaskRun[] }]
  email: [{}, { mailbox?: any; threads: MailThread[] }]
  email_thread: [{ id: string }, { messages: MailMessage[] }]
  files: [{ limit?: number }, { files: ChatFile[] }]
  download: [{ path: string; dir?: string }, { rows: { path: string; file?: string; bytes?: number; error?: string; skipped?: string }[] }]
  ping: [{}, { pong: boolean }]
  shutdown: [{}, {}]
  // Local workflow/agent methods. The panel calls these through `bridge.call`
  // so the transport (never a direct gateway fetch) owns ids and timeouts.
  event_log: [{ kind: string; session?: string | null; payload?: Record<string, unknown> }, EventRow]
  replay: [{ session?: string | null; after_seq?: number }, { events: EventRow[] }]
  approve: [{ approval_id: string; decision: string }, { approval_id: string; action?: string; status: string }]
  // Local, hidden device methods (not in the palette): the right panel reads
  // real pending approvals and the status bar reads the embedded link state.
  device_status: [{}, { enrolled?: boolean; online?: boolean; local_register?: boolean }]
  device_approvals: [{}, { approvals: DeviceApproval[] }]
  device_approve: [{ approval_id: string; decision: string }, { approval_id: string; action?: string; status: string }]
  // Wave 2: the Configurações panel manages the daemon's workspace allowlist.
  "device.workspaces": [{}, { roots: string[] }]
  "device.workspaces.add": [{ path: string; force?: boolean }, { roots: string[] }]
  "device.workspaces.remove": [{ path: string }, { roots: string[] }]
  // Wave 3: read or set the persisted approval posture; no workflow needed.
  "device.mode": [{ mode?: string }, { mode: string }]
}

export type DeviceApproval = { approval_id: string; action: string; detail: string }
