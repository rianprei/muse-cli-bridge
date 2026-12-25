import { useSyncExternalStore } from "react"
import type { ThemeName } from "./theme"
import type { ApprovalMode } from "./web"
import type {
  Chat,
  ChatFile,
  ConnectionState,
  DeviceApproval,
  FeedUnit,
  Goal,
  Idea,
  MailMessage,
  MailThread,
  Message,
  Session,
  Task,
  TaskRun,
} from "./protocol"

export type View = "chat" | "feed" | "goals" | "ideas" | "tasks" | "mail" | "files"

/** Sections of the web-faithful right detail panel. */
export type PanelSection = "Atividade" | "Aprovações" | "Identidade" | "Tarefas" | "Configurações" | "Trace"

export const VIEWS: { id: View; label: string; icon: string; hint: string }[] = [
  { id: "chat", label: "Chat", icon: "◆", hint: "Talk with your Muse" },
  { id: "feed", label: "Feed", icon: "◈", hint: "Your daily editions" },
  { id: "goals", label: "Goals", icon: "◎", hint: "What you're working toward" },
  { id: "ideas", label: "Ideas", icon: "◇", hint: "Things your Muse can do" },
  { id: "tasks", label: "Tasks", icon: "◷", hint: "Reminders and recurring jobs" },
  { id: "mail", label: "Mail", icon: "@", hint: "Muse Mail inbox" },
  { id: "files", label: "Files", icon: "▤", hint: "Images and files in this chat" },
]

// `off`: the account doesn't have this feature, so retrying won't help.
export type Loadable<T> = { status: "idle" | "loading" | "ready" | "error"; data?: T; error?: string; off?: boolean; at?: number }

export type Toast = { id: number; text: string; level: "info" | "success" | "error"; at: number }

export type Overlay =
  | null
  | { kind: "palette"; query: string }
  | { kind: "go"; query: string }
  | { kind: "help" }
  | { kind: "prompt"; title: string; placeholder: string; initial: string; action: "new_chat" | "rename"; target?: string }
  | { kind: "confirm"; title: string; body: string; confirm: string; danger?: boolean; run: () => void }
  | { kind: "detail"; title: string; subtitle?: string; body: string; loading?: boolean }
  | { kind: "json"; method: string; fields: readonly string[] }
  | { kind: "path"; title: string; placeholder: string }
  | { kind: "workspace"; error?: string }
  | {
      kind: "approve"
      action: string
      detail: string
      method: string
      params: Record<string, unknown>
      label?: string
      timeoutMs?: number
      onApproved?: (result: any) => void
    }

export type BootPhase = "starting" | "connecting" | "auth" | "ready" | "fatal"

export type Pending = { key: string; text: string; at_ms: number; failed?: boolean }

/** Live action reported by the gateway while the model writes its answer. */
export type ActivityItem = {
  key: string
  type: string
  title: string
  status_title: string
  status: string
  at_ms: number
}

export type State = {
  phase: BootPhase
  phaseDetail: string
  version: string
  demo: boolean
  connection: ConnectionState
  connectionDetail: string
  vmId: string
  identity: any
  chat: Chat
  sessions: Loadable<Session[]>
  messages: Message[]
  historyLoading: boolean
  draft: Message | null
  thinkingSince: number | null
  awaiting: boolean
  pending: Pending[]
  /** Live web searches / file edits / tool phases for the current answer. */
  activities: ActivityItem[]
  /** Full live event feed shown in the Trace panel (trace mode only). */
  traceRows: { key: string; source: string; event: string; detail: string; at: number }[]
  /** Local path references from the composer (never file contents). */
  attachments: string[]
  /** Last text handed to the clipboard, for reference in this session only. */
  lastCopied: { text: string; via: string; at: number } | null
  /** Allowlisted device workspace roots shown in Configurações. */
  workspaces: string[]
  /** Local approval posture, mirrored from the hidden `device.mode` method. */
  approvalMode: ApprovalMode
  view: View
  focus: "composer" | "sidebar" | "list"
  /** null follows the terminal width; Ctrl+B pins it open or shut. */
  sidebarOpen: boolean | null
  /** Shown just while it has focus, on a terminal too narrow to keep it. */
  sidebarPeek: boolean
  sidebarIndex: number
  /** Tool waiting on an approval decision, shown in the status bar. */
  activeTool: string
  /** Web topology: navigation | main chat | right detail panel. */
  rightPanelOpen: boolean
  rightPanelSection: PanelSection
  /** Web-faithful light/dark theme; mirrored into theme.ts on every change. */
  themeMode: ThemeName
  overlay: Overlay
  toasts: Toast[]
  unread: number
  feed: Loadable<FeedUnit[]>
  goals: Loadable<Goal[]>
  ideas: Loadable<Idea[]>
  tasks: Loadable<{ tasks: Task[]; runs: TaskRun[] }>
  mail: Loadable<{ mailbox: any; threads: MailThread[] }>
  mailThread: Loadable<MailMessage[]> & { id?: string }
  files: Loadable<ChatFile[]>
  selected: Record<View, number>
  loginBusy: boolean
}

// Below SIDEBAR_AUTO columns the chat list hides unless asked for; below SIDEBAR_MIN it never fits.
export const SIDEBAR_AUTO = 100
export const SIDEBAR_MIN = 60

export function sidebarVisible(s: Pick<State, "sidebarOpen" | "sidebarPeek">, width: number): boolean {
  if (width < SIDEBAR_MIN) return false
  return s.sidebarPeek || (s.sidebarOpen ?? width >= SIDEBAR_AUTO)
}

export function initialState(): State {
  return {
    phase: "starting",
    phaseDetail: "Starting up",
    version: "",
    demo: false,
    connection: "connecting",
    connectionDetail: "",
    vmId: "",
    identity: null,
    chat: { session_id: null, title: "main chat" },
    sessions: { status: "idle" },
    messages: [],
    historyLoading: false,
    draft: null,
    thinkingSince: null,
    awaiting: false,
    pending: [],
    activities: [],
    traceRows: [],
    attachments: [],
    lastCopied: null,
    workspaces: [],
    approvalMode: "on-request",
    view: "chat",
    focus: "composer",
    sidebarOpen: null,
    sidebarPeek: false,
    sidebarIndex: 0,
    activeTool: "",
    rightPanelOpen: true,
    rightPanelSection: "Atividade",
    themeMode: "dark",
    overlay: null,
    toasts: [],
    unread: 0,
    feed: { status: "idle" },
    goals: { status: "idle" },
    ideas: { status: "idle" },
    tasks: { status: "idle" },
    mail: { status: "idle" },
    mailThread: { status: "idle" },
    files: { status: "idle" },
    selected: { chat: 0, feed: 0, goals: 0, ideas: 0, tasks: 0, mail: 0, files: 0 },
    loginBusy: false,
  }
}

export class Store {
  private state: State
  private listeners = new Set<() => void>()

  constructor(state: State = initialState()) {
    this.state = state
  }

  get = (): State => this.state

  set = (patch: Partial<State> | ((s: State) => Partial<State>)) => {
    const next = typeof patch === "function" ? patch(this.state) : patch
    this.state = { ...this.state, ...next }
    for (const l of this.listeners) l()
  }

  subscribe = (l: () => void) => {
    this.listeners.add(l)
    return () => this.listeners.delete(l)
  }
}

export function useStore<T>(store: Store, select: (s: State) => T): T {
  return useSyncExternalStore(store.subscribe, () => select(store.get()))
}

// Insert or replace by seq, keep seq order. A widget that changes (a browser
// task finishing) comes back with a new seq but the same card id; keep the latest.
export function mergeMessages(list: Message[], incoming: Message[]): Message[] {
  if (!incoming.length) return list
  const bySeq = new Map(list.map((m) => [m.seq, m]))
  for (const m of incoming) bySeq.set(m.seq, m)
  const sorted = [...bySeq.values()].sort((a, b) => a.seq - b.seq)
  const latest = new Map<string, number>()
  for (const m of sorted) if (m.card?.id) latest.set(m.card.id, m.seq)
  return latest.size ? sorted.filter((m) => !m.card?.id || latest.get(m.card.id) === m.seq) : sorted
}

/** Upper bound on rows rendered in the Aprovações panel. */
export const MAX_VISIBLE_APPROVALS = 50

// The Python bridge already redacts secrets. These guards keep a buggy or
// hostile detail from injecting terminal escapes, control characters or bidi
// spoofing into a <text> node before it reaches the renderer.
const ANSI_RE = /\u001b(?:\[[0-?]*[ -/]*[@-~]|\][^\u0007\u001b]*(?:\u0007|\u001b\\))/g
const CONTROL_RE = /[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f-\u009f\u202a-\u202e\u2066-\u2069]/g

/** Flatten a bridge-supplied detail into one safe, printable line. */
export function safeDetail(text: string, max = 4000): string {
  return text
    .replace(ANSI_RE, "")
    .replace(CONTROL_RE, "")
    .replace(/\r/g, " ")
    .replace(/\t/g, " ")
    .replace(/[\n\u2028\u2029]+/g, " ")
    .replace(/\s{2,}/g, " ")
    .trim()
    .slice(0, max)
}

/**
 * Turn a `device_approvals` reply into renderable rows. Malformed rows,
 * duplicates and records already decided (either by `status` or by a local
 * decision the poll must not revive) are dropped before they reach the UI.
 */
export function normalizeApprovals(
  value: unknown,
  decided: ReadonlySet<string> = new Set<string>(),
  max = MAX_VISIBLE_APPROVALS,
): DeviceApproval[] {
  const rows = value && typeof value === "object" ? (value as { approvals?: unknown }).approvals : []
  if (!Array.isArray(rows)) return []
  const out: DeviceApproval[] = []
  const seen = new Set<string>()
  for (const row of rows) {
    if (!row || typeof row !== "object") continue
    const r = row as Record<string, unknown>
    const id = r.approval_id
    if (typeof id !== "string" || !id.trim() || seen.has(id) || decided.has(id)) continue
    // The bridge only returns pending rows, but tolerate a decided one from a
    // newer/older daemon instead of offering an action that can never succeed.
    if (r.status !== undefined && r.status !== "pending") continue
    seen.add(id)
    out.push({
      approval_id: id,
      action: typeof r.action === "string" ? safeDetail(r.action, 120) : "",
      detail: typeof r.detail === "string" ? safeDetail(r.detail) : "",
    })
    if (out.length >= max) break
  }
  return out
}

/** Optimistically drop a decided id so an in-flight poll cannot restore it. */
export function withoutApproval(rows: DeviceApproval[], id: string): DeviceApproval[] {
  return rows.filter((r) => r.approval_id !== id)
}

/** Keep a stored selection valid when the list shrinks under it. */
export function clampIndex(i: number, length: number): number {
  if (!Number.isFinite(i) || length <= 0) return 0
  return Math.max(0, Math.min(Math.floor(i), length - 1))
}

/** 2s steady poll; 4/8/16/30s while it keeps failing; reset on the next success. */
export function approvalPollDelay(failures: number): number {
  if (!Number.isFinite(failures) || failures <= 0) return 2000
  return Math.min(30_000, 2000 * 2 ** Math.min(Math.floor(failures), 4))
}
