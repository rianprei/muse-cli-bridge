// In-memory stand-in for `python -m muse_cli_bridge`, for tests and quick UI work
// (MUSE_CLI_TUI_FAKE=1). The Python bridge's --demo mode is the real demo.
import type { Transport } from "../src/bridge"
import type { DeviceApproval, EventRow, Message, Session } from "../src/protocol"

export type FakeOptions = {
  authFails?: boolean
  mailOff?: boolean
  delayMs?: number
  streamMs?: number
  statusResult?: any
  unreadResult?: any
  deviceApprovals?: DeviceApproval[]
  deviceOnline?: boolean
  workspaceRoots?: string[]
  workspaceError?: string
  approvalMode?: string
}

const now = Date.now()
const min = 60_000
// Always on the previous calendar day, so "Ontem" grouping never depends on
// the wall-clock hour when the suite runs.
const yesterday = (() => {
  const d = new Date(now)
  d.setDate(d.getDate() - 1)
  d.setHours(12, 0, 0, 0)
  return d.getTime()
})()

function msg(seq: number, role: "user" | "assistant", text: string, agoMin: number, extra: Partial<Message> = {}): Message {
  return { seq, id: `${role}-${seq}`, role, text, at_ms: now - agoMin * min, final: true, push: false, files: [], ...extra }
}

export function fakeData() {
  const sessions: Session[] = [
    { session_id: null, title: "main chat", is_thread: false, pinned: false, archived: false, updated_at_ms: now - 2 * min, unread: 0 },
    { session_id: "s-lisbon", title: "Trip to Lisbon", is_thread: true, pinned: true, archived: false, updated_at_ms: now - 50 * min, unread: 2 },
    { session_id: "s-bread", title: "Sourdough lab", is_thread: true, pinned: false, archived: false, updated_at_ms: yesterday, unread: 0 },
  ]
  const messages: Record<string, Message[]> = {
    main: [
      msg(10, "user", "Morning! What's on today?", 30),
      msg(11, "assistant", "Morning! Three things:\n\n- **10:00** design review\n- **13:30** dentist\n- Pick up the *sourdough starter* from Maya", 29),
      msg(12, "user", "Can you draft a quick note to Maya?", 3),
      msg(13, "assistant", "Sure, here's a draft:\n\n> Hi Maya! Still okay if I swing by around 5 for the starter? 🍞", 2, {
        files: [{ path: "sandbox://workspace/note.png", kind: "image", mime: "image/png", byte_len: 48213 }],
      }),
    ],
    "s-lisbon": [msg(20, "user", "Best day trip from Lisbon?", 70), msg(21, "assistant", "**Sintra**, easily. Go early to beat the crowds.", 69)],
    "s-bread": [],
  }
  return { sessions, messages }
}

// Secret-free samples for the right panel's event timeline. One approval is
// still pending so Aprovações has something real to render.
function fakeEvents(): EventRow[] {
  return [
    { seq: 1, kind: "session.created", payload: { chars: 9 } },
    { seq: 2, kind: "approval.requested", payload: { approval_id: "apr-1", action: "bridge:download:abc123" } },
    { seq: 3, kind: "agent.started", payload: { agent_id: "agent-1" } },
    { seq: 4, kind: "approval.requested", payload: { approval_id: "apr-2", action: "bridge:raw:def456" } },
    { seq: 5, kind: "agent.completed", payload: { agent_id: "agent-1", reply_chars: 42 } },
    { seq: 6, kind: "approval.approved", payload: { approval_id: "apr-1" } },
  ]
}

export function createFakeTransport(opts: FakeOptions = {}): Transport & {
  sent: any[]
  emitEvent: (event: string, data: unknown) => void
  addDeviceApproval: (row: DeviceApproval) => void
} {
  const data = fakeData()
  const events = fakeEvents()
  // No pending approval by default: tests that need one opt in explicitly, so
  // boot never auto-opens the approvals panel over an unrelated test's view.
  const deviceApprovals: DeviceApproval[] = [...(opts.deviceApprovals ?? [])]
  let active: string | null = null
  let seq = 100
  const lineCbs: ((l: string) => void)[] = []
  const closeCbs: ((c: number | null) => void)[] = []
  const sent: any[] = []
  const delay = opts.delayMs ?? 5
  const emit = (obj: unknown) => setTimeout(() => lineCbs.forEach((cb) => cb(JSON.stringify(obj))), 0)
  const key = () => active ?? "main"
  let authed = !opts.authFails
  const workspaceRoots: string[] = [...(opts.workspaceRoots ?? ["/home/tester/project"])]
  let approvalMode = opts.approvalMode === "trusted" || opts.approvalMode === "auto" ? opts.approvalMode : "on-request"

  setTimeout(() => emit({ event: "ready", data: { version: "0.0.0-test", demo: true } }), 0)

  function handle(method: string, params: any): any {
    switch (method) {
      case "connect":
        if (!authed) throw { kind: "auth", message: "no cookies at ~/.config/muse-cli/cookies.txt" }
        return { vm_id: "vm-test", chat: { session_id: null, title: "main chat" }, identity: { name: "Test" } }
      case "login":
        authed = true
        return { ok: true, log: "saved 4 muse.ai cookies" }
      case "sessions":
        return { sessions: data.sessions }
      case "open": {
        active = params.session_id ?? null
        const s = data.sessions.find((x) => (x.session_id ?? null) === active)
        if (!s && active) throw { kind: "not_found", message: "session not found", status: 404 }
        return { chat: { session_id: active, title: s?.title ?? "main chat" }, messages: data.messages[key()] ?? [] }
      }
      case "history": {
        const list = data.messages[key()] ?? []
        return { messages: list.filter((m) => params.before_seq == null || m.seq < params.before_seq) }
      }
      case "send": {
        const sid = active
        const user = { ...msg(++seq, "user", params.text, 0), at_ms: Date.now() }
        ;(data.messages[key()] ??= []).push(user)
        const reply = `You said **${params.text}**. Here's a list:\n\n- one\n- two`
        const id = `assistant-${++seq}`
        const replySeq = seq
        setTimeout(() => {
          emit({ event: "message", data: { session_id: sid, message: user } })
          emit({ event: "thinking", data: { session_id: sid, since_ms: Date.now() } })
        }, delay)
        const words = reply.split(/(?<= )/)
        let acc = ""
        const step = opts.streamMs ?? 20
        words.forEach((w, i) => {
          setTimeout(() => {
            acc += w
            emit({ event: "draft", data: { session_id: sid, message: { ...msg(replySeq, "assistant", acc, 0), id, final: false, at_ms: Date.now() } } })
          }, delay * 2 + step * (i + 1))
        })
        setTimeout(() => {
          const final = { ...msg(replySeq, "assistant", reply, 0), id, at_ms: Date.now() }
          ;(data.messages[sid ?? "main"] ??= []).push(final)
          emit({ event: "message", data: { session_id: sid, message: final } })
          emit({ event: "idle", data: { session_id: sid, replied: true } })
        }, delay * 3 + step * (words.length + 1))
        return { sent: true, baseline: replySeq - 2 }
      }
      case "new_chat": {
        const s: Session = { session_id: `s-${++seq}`, title: params.title || "New chat", is_thread: true, pinned: false, archived: false, updated_at_ms: Date.now(), unread: 0 }
        data.sessions.splice(1, 0, s)
        data.messages[s.session_id!] = []
        return { chat: { session_id: s.session_id, title: s.title } }
      }
      case "session_op": {
        const s = data.sessions.find((x) => x.session_id === params.session_id)
        if (!s) throw { kind: "not_found", message: "session not found", status: 404 }
        if (params.op === "rename") s.title = params.title
        if (params.op === "pin") s.pinned = true
        if (params.op === "unpin") s.pinned = false
        if (params.op === "delete" || params.op === "archive") data.sessions.splice(data.sessions.indexOf(s), 1)
        return { ok: true }
      }
      case "feed":
        return { units: [{ id: "u1", title: "Your morning edition", date: "2026-11-08", edition: "morning", summary: "Rain after 3pm. Bring the good umbrella." }] }
      case "feed_react":
        return { ok: true }
      case "goals":
        return { goals: [{ id: "g1", title: "Run a half marathon", status: "in_progress", subtitle: "12 of 16 weeks done" }] }
      case "goal":
        return { goal: { title: "Run a half marathon", status: "active", momentum_status: "on_track", description: "Training plan" }, updates: [{ title: "Ran a 10k", effective_at: "2026-11-01T09:00:00Z" }] }
      case "ideas":
        return { ideas: [{ id: "i1", title: "Plan a picnic", section: "This weekend", summary: "Sunny Saturday" }] }
      case "idea":
        return { card: { title: "Plan a picnic", summary: "Find a park and pack food.", primaryLabel: "This weekend", content: { buildSummary: "Checks the weather first." } } }
      case "idea_exec":
        return { ok: true }
      case "tasks":
        return { tasks: [{ id: "t1", title: "Water the plants", enabled: true, schedule: "every 3 days", next_run: "2026-11-09 09:00" }] }
      case "task_runs":
        return { runs: [{ run_id: "r1", job_id: "t1", status: "completed", scheduled: "2026-11-06 09:00", summary: "Reminded you" }] }
      case "email":
        if (opts.mailOff) throw { kind: "gateway", status: 403, code: "email_not_enabled", message: "Muse mail is not enabled for this account" }
        return { mailbox: { address: "muse@example.com" }, threads: [{ id: "th1", subject: "Your flight to Lisbon", messages: 2, last_from: "TAP", last_date: "2026-11-07 18:20", preview: "Check-in opens tomorrow" }] }
      case "email_thread":
        return { messages: [{ id: "em1", from: "TAP <no-reply@flytap.example>", subject: "Your flight to Lisbon", date: "2026-11-07 18:20", text: "Check-in opens tomorrow." }] }
      case "files":
        return { files: (data.messages[key()] ?? []).flatMap((m) => m.files.map((f) => ({ ...f, seq: m.seq, message_id: m.id }))) }
      case "download":
        return { rows: [{ path: params.path, file: `/tmp/${params.path.split("/").pop()}`, bytes: 10 }] }
      case "status":
        return opts.statusResult ?? { vm_id: "vm-test", sessions: data.sessions.length, unread: { total: 2 }, identity: {} }
      case "unread":
        return opts.unreadResult ?? { total: 2 }
      case "replay": {
        const after = typeof params.after_seq === "number" ? params.after_seq : 0
        return { events: events.filter((e) => e.seq > after && (!params.session || e.session === params.session)) }
      }
      case "event_log": {
        const last = events.reduce((m, e) => Math.max(m, e.seq), 0)
        const row: EventRow = { seq: last + 1, kind: String(params.kind ?? "ui.event"), payload: params.payload ?? {} }
        if (typeof params.session === "string") row.session = params.session
        events.push(row)
        return row
      }
      case "approve": {
        const id = String(params.approval_id ?? "")
        const decision = String(params.decision ?? "")
        const final = /^(approve|approved|allow|yes)$/i.test(decision) ? "approved" : "denied"
        for (const e of events) {
          if (e.kind === "approval.requested" && e.payload?.approval_id === id) {
            e.kind = `approval.${final}`
          }
        }
        return { approval_id: id, action: `bridge:raw:${id}`, status: final }
      }
      case "device.workspaces":
        return { roots: [...workspaceRoots] }
      case "device.workspaces.add": {
        const path = String(params.path ?? "").trim()
        if (!path || path.includes("missing") || path === "/") {
          throw { kind: "bad_request", message: opts.workspaceError ?? "invalid workspace path" }
        }
        if (!workspaceRoots.includes(path)) workspaceRoots.push(path)
        return { roots: [...workspaceRoots] }
      }
      case "device.workspaces.remove": {
        const path = String(params.path ?? "").trim()
        const index = workspaceRoots.indexOf(path)
        if (index >= 0) workspaceRoots.splice(index, 1)
        return { roots: [...workspaceRoots] }
      }
      case "device.mode": {
        if (typeof params.mode === "string") {
          if (params.mode !== "trusted" && params.mode !== "on-request" && params.mode !== "auto") {
            throw { kind: "bad_request", message: "invalid approval mode" }
          }
          approvalMode = params.mode
        }
        return { mode: approvalMode }
      }
      case "device_status":
        return { enrolled: true, online: opts.deviceOnline ?? true, local_register: false }
      case "device_approvals":
        return { approvals: [...deviceApprovals] }
      case "device_approve": {
        const id = String(params.approval_id ?? "")
        const decision = String(params.decision ?? "")
        const final = /^(approve|approved|allow|yes)$/i.test(decision) ? "approved" : "denied"
        const index = deviceApprovals.findIndex((a) => a.approval_id === id)
        if (index < 0) throw { kind: "bad_request", message: "unknown approval" }
        const [row] = deviceApprovals.splice(index, 1)
        for (const e of events) {
          if (e.kind === "approval.requested" && e.payload?.approval_id === id) e.kind = `approval.${final}`
        }
        return { approval_id: id, action: row.action, status: final }
      }
      case "raw": {
        if (params.method === "feed.status") {
          return { ok: true, result: { heartbeat: "online · every 30 minutes" } }
        }
        throw { kind: "bad_request", message: `unknown gateway method ${String(params.method)}` }
      }
      case "ping":
        return { pong: true }
      case "shutdown":
        return {}
    }
    throw { kind: "bad_request", message: `unknown method ${method}` }
  }

  return {
    sent,
    emitEvent: (event, data) => emit({ event, data }),
    addDeviceApproval: (row) => { deviceApprovals.push(row) },
    send(line) {
      const req = JSON.parse(line)
      sent.push(req)
      setTimeout(() => {
        try {
          emit({ id: req.id, result: handle(req.method, req.params ?? {}) })
        } catch (e: any) {
          emit({ id: req.id, error: { kind: e.kind ?? "internal", message: e.message ?? String(e), status: e.status, code: e.code } })
        }
      }, delay)
    },
    onLine(cb) {
      lineCbs.push(cb)
    },
    onClose(cb) {
      closeCbs.push(cb)
    },
    close() {
      closeCbs.forEach((cb) => cb(0))
    },
  }
}
