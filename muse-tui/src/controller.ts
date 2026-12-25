import { approvalDetail, isMutatingMethod } from "./approve"
import { Bridge, BridgeError } from "./bridge"
import { copyText, type CopyResult } from "./clipboard"
import { INVALID_JSON_PARAMS } from "./methods"
import type { Chat, Message } from "./protocol"
import { Store, VIEWS, mergeMessages, normalizeApprovals, safeDetail, type Overlay, type State, type Toast, type View } from "./store"
import { nextTheme, setTheme } from "./theme"
import {
  INVALID_WORKSPACE_PATH,
  WEB_LABELS,
  WORKSPACE_ROOT_FORBIDDEN,
  approvalModeShortLabel,
  approvalModeToast,
  readApprovalMode,
  type ApprovalMode,
} from "./web"

const HISTORY = 60
const REPLY_POLL_INTERVAL = 3_000
const REPLY_POLL_BUDGET = 300_000
// Fixed copy: never echo a raw transport error (it can carry tokens/paths).
const REPLY_POLL_FAILED_TOAST = "The reply reached the server but couldn't be shown here. Reopen this chat to see it."
const DEVICE_APPROVAL_POLL_INTERVAL = 5_000
const DEVICE_APPROVAL_REMINDER_MS = 30_000
const DEVICE_APPROVAL_DETAIL_MAX = 140
// Fixed toasts: the copied text is never traced back into the UI or logs.
const COPY_OK = "Copied to clipboard"
const COPY_FILE_OK = "Copied to clipboard.txt in ~/.config/muse-cli"
const COPY_FAIL = "Couldn't copy. Nothing was saved."
const COPY_EMPTY = "Nothing to copy yet."

export class Controller {
  private toastId = 1
  private unsubs: (() => void)[] = []
  /** Overridden by tests; production uses the 3s / 300s constants above. */
  private replyPollInterval = REPLY_POLL_INTERVAL
  private replyPollBudget = REPLY_POLL_BUDGET
  /** Overridden by tests; production checks the device queue every 5 s. */
  private deviceApprovalPollInterval = DEVICE_APPROVAL_POLL_INTERVAL
  private approvalReminderMs = DEVICE_APPROVAL_REMINDER_MS
  /** id -> last time the user was told; pruned when the request leaves the queue. */
  private surfacedApprovals = new Map<string, number>()
  /** Id from the last unsolicited event, for the one-call decision fast path. */
  private lastDeviceApproval: string | null = null
  /** Bumped on a chat switch so a stale reply poll cannot paint a new chat. */
  private chatGeneration = 0
  private approvalPollTimer: ReturnType<typeof setInterval> | null = null
  private modeKnown = false
  onQuit: () => void = () => {}

  constructor(
    public bridge: Bridge,
    public store: Store,
    /** Overridden by tests; production uses the real clipboard module. */
    private readonly copy: (text: string) => Promise<CopyResult> = copyText,
  ) {
    this.wire()
  }

  get s(): State {
    return this.store.get()
  }

  private wire() {
    const b = this.bridge
    this.unsubs.push(
      b.on("ready", (d) => this.store.set({ version: d.version, demo: d.demo })),
      b.on("connection", (d) => {
        const was = this.s.connection
        this.store.set({ connection: d.state, connectionDetail: d.detail ?? "" })
        // Auth can expire while boot is still in flight. Waiting for `ready`
        // used to swallow the event and leave the user staring at a dead UI.
        if (d.state === "auth_needed" && was !== "auth_needed") {
          this.askLogin()
          return
        }
        if (this.s.phase !== "ready") return
        if (d.state === "offline" && was !== "offline") this.toast("Lost the connection. Reconnecting…", "error")
        if (d.state === "online" && was === "offline") {
          this.toast("Back online", "success")
          // Unsolicited events can be lost during a reconnect. Re-read the
          // state the UI shows instead of trusting pre-drop snapshots.
          this.refreshSessions()
          void this.loadApprovalMode()
          void this.refreshDeviceApprovals()
        }
      }),
      b.on("message", (d) => {
        if (!this.isActive(d.session_id)) return
        this.receive(d.message)
      }),
      b.on("draft", (d) => {
        if (!this.isActive(d.session_id)) return
        this.store.set({ draft: d.message, thinkingSince: null })
      }),
      b.on("thinking", (d) => {
        if (!this.isActive(d.session_id)) return
        this.store.set({ thinkingSince: d.since_ms || Date.now(), awaiting: true })
      }),
      b.on("trace", (d) => {
        const source = d?.source === "device" ? "device" : "gateway"
        const row = d?.row
        if (!row || typeof row !== "object") return
        const event = String((row as any).event ?? (row as any).type ?? (row as any).event_name ?? "event")
        const parts = Object.entries(row as Record<string, unknown>)
          .filter(([k]) => !["event", "type", "event_name", "seq", "ts_ms", "at"].includes(k))
          .slice(0, 5)
          .map(([k, v]) => `${k}=${String(v).slice(0, 80)}`)
        const key = `${source}-${event}-${Date.now()}-${Math.random()}`
        this.store.set((s) => ({
          traceRows: [...s.traceRows.slice(-299), {
            key, source, event: event.slice(0, 60), detail: parts.join(" · ").slice(0, 300), at: Date.now(),
          }],
        }))
      }),
      b.on("activity", (d) => {
        if (!this.isActive(d.session_id)) return
        const a = d?.activity
        if (!a || typeof a !== "object") return
        const key = `${a.type}|${a.title}|${a.at_ms}`
        this.store.set((s) => {
          if (s.activities.some((item) => item.key === key)) return s
          return { activities: [...s.activities.slice(-19), {
            key,
            type: typeof a.type === "string" ? a.type.slice(0, 40) : "",
            title: typeof a.title === "string" ? a.title.slice(0, 300) : "",
            status_title: typeof a.status_title === "string" ? a.status_title.slice(0, 200) : "",
            status: typeof a.status === "string" ? a.status.slice(0, 40) : "",
            at_ms: Number(a.at_ms) || Date.now(),
          }] }
        })
      }),
      b.on("idle", (d) => {
        if (!this.isActive(d.session_id)) return
        const hadDraft = this.s.draft
        this.store.set({ awaiting: false, thinkingSince: null, draft: null })
        if (!d.replied && !hadDraft) this.toast("No reply yet. Your Muse may answer later; it will show up here.", "info")
      }),
      b.on("unread", (d: any) => {
        const n = countUnread(d)
        if (n === null) return
        const changed = n !== this.s.unread
        this.store.set({ unread: n })
        // A reply in a side chat you aren't viewing only shows up as this count; refresh the list's badges.
        if (changed && this.s.phase === "ready") this.refreshSessions()
      }),
      b.on("device.approval", (d) => {
        // Auto mode executes without a human decision. A late/duplicate event
        // must not claim approval is needed or open an empty Aprovações panel.
        if (this.s.approvalMode === "auto") {
          this.toast(WEB_LABELS.autoModeApproval, "info")
          return
        }
        const id = typeof d?.approval_id === "string" && d.approval_id ? d.approval_id : null
        // Remember the unsolicited id: Ctrl+G can then decide it in one call
        // instead of listing and racing another request for the same row.
        this.lastDeviceApproval = id
        // A device invoke has a short server deadline. Surface the request in
        // the chat area and open the approvals panel immediately — waiting for
        // the user to find the panel used to burn the decision window.
        this.surfaceDeviceApproval(d, true)
      }),
      b.on("log", (d) => this.toast(d.text, d.level === "error" ? "error" : "info")),
      b.on("exit", () => {
        this.store.set({ phase: "fatal", phaseDetail: "The muse-cli bridge stopped. See ~/.config/muse-cli/tui.log." })
      }),
    )
  }

  private isActive(sessionId: string | null | undefined) {
    return (sessionId ?? null) === (this.s.chat.session_id ?? null)
  }

  /**
   * Tell the user about a pending device request once. A reminder is re-sent
   * periodically while it stays pending (the panel may have been closed), but
   * a closed panel is never forced open again on a reminder.
   */
  private surfaceDeviceApproval(row: any, reopen: boolean): void {
    const id = typeof row?.approval_id === "string" ? row.approval_id : ""
    if (!id) return
    const now = Date.now()
    const last = this.surfacedApprovals.get(id)
    if (last !== undefined && now - last < this.approvalReminderMs) return
    this.surfacedApprovals.set(id, now)
    // The event detail is bridge-supplied; strip escapes before it reaches a
    // toast, just as the approvals panel does for its rows.
    const detail = typeof row?.detail === "string" ? safeDetail(row.detail, DEVICE_APPROVAL_DETAIL_MAX) : ""
    this.toast(detail ? `${WEB_LABELS.approvalNeeded}: ${detail}` : WEB_LABELS.approvalNeededFallback, "info")
    if (reopen && last === undefined) this.store.set({ rightPanelOpen: true, rightPanelSection: WEB_LABELS.approvals })
  }

  /** True pending rows only: malformed and already-decided rows are dropped. */
  private pendingApprovalRows(rows: any[]) {
    return normalizeApprovals({ approvals: rows })
  }

  /**
   * The `device.approval` event can be missed (daemon emitted before the
   * listener attached, or the link dropped mid-request). The bridge's queue is
   * the source of truth, so re-read it on boot, on reconnect and periodically.
   */
  async refreshDeviceApprovals(): Promise<void> {
    let rows: any[]
    try {
      const res: any = await this.bridge.call("device_approvals", {})
      rows = Array.isArray(res?.approvals) ? res.approvals : []
    } catch {
      return // The device workflow is optional; never leak its error text.
    }
    const pending = this.pendingApprovalRows(rows)
    const ids = new Set(pending.map((r) => r.approval_id as string))
    for (const id of this.surfacedApprovals.keys()) if (!ids.has(id)) this.surfacedApprovals.delete(id)
    // Oldest first: this is the same request the Ctrl+G fast path decides.
    for (const row of pending.slice(0, 20)) this.surfaceDeviceApproval(row, true)
    this.lastDeviceApproval = pending[0]?.approval_id ?? null
  }

  private startApprovalWatch(): void {
    if (this.approvalPollTimer) return
    this.approvalPollTimer = setInterval(() => {
      if (this.s.phase === "ready") void this.refreshDeviceApprovals()
    }, this.deviceApprovalPollInterval)
  }

  private receive(m: Message, retireKey?: string) {
    this.store.set((s) => {
      let pending = s.pending
      if (m.role === "user") {
        // The outgoing wire text carries an "[local attachments: ...]" suffix,
        // so an exact match used to leave the bubble behind for attached sends.
        const got = m.text.trim()
        const i = pending.findIndex((p) => {
          const sent = p.text.trim()
          return got === sent || (got.startsWith(sent) && /^[\s\n]/.test(got.slice(sent.length)))
        })
        if (i >= 0) pending = pending.filter((_, j) => j !== i)
      }
      const replyLanded = m.role === "assistant" && !m.push && !m.widget
      if (replyLanded) {
        // A final reply settles the whole send batch. The user event can be
        // dropped or carry attachment text, so no single match is reliable.
        pending = []
      } else if (retireKey) {
        pending = pending.filter((p) => p.key !== retireKey)
      }
      const draft = s.draft && (s.draft.seq === m.seq || s.draft.id === m.id || replyLanded) ? null : s.draft
      return {
        messages: mergeMessages(s.messages, [m]),
        pending,
        draft,
        thinkingSince: replyLanded ? null : s.thinkingSince,
        // The bridge keeps listening a little longer for follow-ups, but the reply is here.
        awaiting: replyLanded ? false : s.awaiting,
      }
    })
  }

  toast(text: string, level: Toast["level"] = "info") {
    const id = this.toastId++
    this.store.set((s) => ({ toasts: [...s.toasts.slice(-3), { id, text, level, at: Date.now() }] }))
    setTimeout(() => this.store.set((s) => ({ toasts: s.toasts.filter((t) => t.id !== id) })), level === "error" ? 6000 : 3500)
  }

  private async copyAndReport(text: string): Promise<CopyResult> {
    const res = await this.copy(text)
    this.store.set({ lastCopied: { text, via: res.via, at: Date.now() } })
    if (!res.ok) this.toast(COPY_FAIL, "error")
    else this.toast(res.via === "file" ? COPY_FILE_OK : COPY_OK, "success")
    return res
  }

  async copyMessage(m: Message): Promise<CopyResult | null> {
    if (!m?.text?.trim()) return null
    return this.copyAndReport(m.text)
  }

  async copyLastReply(): Promise<CopyResult | null> {
    const m = [...this.s.messages].reverse().find((x) => x.role === "assistant" && !x.widget && !!x.text.trim())
    if (!m) {
      this.toast(COPY_EMPTY)
      return null
    }
    return this.copyMessage(m)
  }

  async copyTranscript(): Promise<CopyResult | null> {
    const text = transcriptMarkdown(this.s.messages)
    if (!text) {
      this.toast(COPY_EMPTY)
      return null
    }
    return this.copyAndReport(text)
  }

  async boot() {
    this.store.set({ phase: "connecting", phaseDetail: "Signing in to muse.ai" })
    try {
      const res = await this.bridge.request("connect", {}, 90_000)
      this.store.set({ vmId: res.vm_id ?? "", identity: res.identity ?? null, phaseDetail: "Opening your chat" })
      await this.openChat(res.chat, { quiet: true })
      // Don't overwrite an auth/offline state reported while `connect` was in
      // flight; the connection listener may have already surfaced it.
      this.store.set((s) => ({ phase: "ready", connection: s.connection === "connecting" ? "online" : s.connection }))
      this.refreshSessions()
      // The mode and the pending queue survive a TUI restart outside this
      // process. Load them now instead of waiting for the UI's first interval.
      void this.loadApprovalMode()
      void this.refreshDeviceApprovals()
      this.startApprovalWatch()
    } catch (e) {
      if (e instanceof BridgeError && e.kind === "auth") {
        this.store.set({ phase: "auth", phaseDetail: e.message })
      } else {
        this.store.set({ phase: "fatal", phaseDetail: errText(e) })
      }
    }
  }

  async login() {
    if (this.s.loginBusy) return
    this.store.set({ loginBusy: true, phaseDetail: "Reading your muse.ai login from the browser…" })
    try {
      const res = await this.bridge.request("login", {}, 180_000)
      if (res.ok) {
        this.toast("Signed in", "success")
        this.store.set({ loginBusy: false, overlay: null })
        if (this.s.phase !== "ready") await this.boot()
      } else {
        const last = res.log.trim().split("\n").filter(Boolean).slice(0, 3).join(" ")
        this.store.set({ loginBusy: false, phaseDetail: last || "Could not read a muse.ai login." })
        this.toast("Sign-in failed. Log in at muse.ai in your browser, then try again.", "error")
      }
    } catch (e) {
      this.store.set({ loginBusy: false, phaseDetail: errText(e) })
    }
  }

  askLogin() {
    this.setOverlay({
      kind: "confirm",
      title: "Your muse.ai login expired",
      body: "Read a fresh login from your browser now? Log in at muse.ai first if you signed out there.",
      confirm: "Sign in",
      run: () => this.login(),
    })
  }

  async refreshSessions() {
    this.store.set((s) => ({ sessions: { ...s.sessions, status: s.sessions.data ? "ready" : "loading" } }))
    try {
      const res = await this.bridge.request("sessions", { archived: false })
      const idx = res.sessions.findIndex((x) => (x.session_id ?? null) === (this.s.chat.session_id ?? null))
      this.store.set((s) => ({
        sessions: { status: "ready", data: res.sessions, at: Date.now() },
        sidebarIndex: s.focus === "sidebar" ? Math.min(s.sidebarIndex, Math.max(0, res.sessions.length - 1)) : Math.max(0, idx),
      }))
    } catch (e) {
      this.store.set((s) => ({ sessions: { ...s.sessions, status: "error", error: errText(e) } }))
    }
  }

  async openChat(chat: Chat, opts: { quiet?: boolean } = {}) {
    if (!chat.session_id) chat = { session_id: null, title: "main chat" }
    const same = (chat.session_id ?? null) === (this.s.chat.session_id ?? null) && this.s.messages.length > 0
    // Any reply poll started in the previous chat must stop before this one
    // renders; history is read for the bridge's active session, not ours.
    this.chatGeneration++
    this.store.set({
      chat,
      historyLoading: !same,
      messages: same ? this.s.messages : [],
      draft: null,
      thinkingSince: null,
      awaiting: false,
      pending: [],
      files: { status: "idle" },
      view: "chat",
      focus: "composer",
    })
    try {
      const res = await this.bridge.request("open", { session_id: chat.session_id, title: chat.title, limit: HISTORY })
      if ((this.s.chat.session_id ?? null) !== (res.chat.session_id ?? null)) return
      this.store.set((s) => ({ chat: res.chat, messages: mergeMessages(s.messages, res.messages), historyLoading: false }))
      const idx = (this.s.sessions.data ?? []).findIndex((x) => (x.session_id ?? null) === (res.chat.session_id ?? null))
      if (idx >= 0) this.store.set({ sidebarIndex: idx })
      if (!opts.quiet) this.markSeen(res.chat.session_id)
    } catch (e) {
      this.store.set({ historyLoading: false })
      if (e instanceof BridgeError && e.kind === "not_found" && chat.session_id) {
        this.toast(`"${chat.title}" was deleted. Back to your main chat.`, "error")
        await this.openChat({ session_id: null, title: "main chat" })
        this.refreshSessions()
        return
      }
      if (opts.quiet) throw e
      this.toast(errText(e), "error")
    }
  }

  private markSeen(sessionId: string | null) {
    this.store.set((s) => ({
      sessions: s.sessions.data
        ? { ...s.sessions, data: s.sessions.data.map((x) => ((x.session_id ?? null) === (sessionId ?? null) ? { ...x, unread: 0 } : x)) }
        : s.sessions,
    }))
  }

  async loadOlder() {
    const first = this.s.messages[0]
    if (!first || this.s.historyLoading) return
    this.store.set({ historyLoading: true })
    try {
      const res = await this.bridge.request("history", { limit: HISTORY, before_seq: first.seq })
      this.store.set((s) => ({ messages: mergeMessages(s.messages, res.messages), historyLoading: false }))
      if (!res.messages.length) this.toast("That's the beginning of this chat.")
    } catch (e) {
      this.store.set({ historyLoading: false })
      this.toast(errText(e), "error")
    }
  }

  async send(raw: string, attachments: string[] = []) {
    const text = raw.replace(/\s+$/, "")
    if (!text.trim()) return
    if (text.startsWith("/") && this.runSlash(text)) return
    const refs = Array.isArray(attachments) ? attachments.filter((p) => typeof p === "string" && p.trim()).slice(0, 20) : []
    // Local path references are part of the outgoing message so the agent can
    // see them; no file is read or uploaded by the TUI.
    const wireText = refs.length ? `${text}\n\n[local attachments: ${refs.join(", ")}]` : text
    const key = `p${Date.now()}${Math.random()}`
    const sessionId = this.s.chat.session_id ?? null
    const generation = this.chatGeneration
    this.store.set((s) => ({
      pending: [...s.pending, { key, text, at_ms: Date.now() }],
      thinkingSince: Date.now(),
      awaiting: true,
      activities: [],
    }))
    // Take the baseline before sending: anything newer in history is our reply.
    const baseline = await this.captureBaseline()
    try {
      const res: any = await this.bridge.request("send", { text: wireText, attachments: refs })
      // The Python bridge pushes message/draft/idle events while answering.
      // A pending entry is removed by the user `message` event, so its presence
      // here means no events arrived: render a legacy {text, seq} reply exactly
      // once as a defensive fallback for older/alternate bridges.
      const settledByEvents = !this.s.pending.some((p) => p.key === key)
      if (!settledByEvents && res && typeof res.text === "string" && Number.isInteger(res.seq)) {
        const at = Date.now()
        const n = res.seq as number
        this.receive({ seq: n, id: `user-${n}`, role: "user", text: wireText, at_ms: at, final: true, push: false, files: [] })
        this.receive({ seq: n + 1, id: `assistant-${n + 1}`, role: "assistant", text: res.text, at_ms: at + 1, final: true, push: false, files: [] })
        this.store.set((s) => ({
          awaiting: false,
          thinkingSince: null,
          draft: null,
          // Never leave a local bubble behind for a reply rendered from the response.
          pending: s.pending.filter((p) => p.key !== key),
        }))
      }
    } catch (e) {
      if (e instanceof BridgeError && e.kind === "timeout") {
        // The server may still be answering. A device-link reconnect can drop
        // the unsolicited message event, so keep waiting via history below.
      } else {
        this.store.set((s) => ({
          pending: s.pending.map((p) => (p.key === key ? { ...p, failed: true } : p)),
          thinkingSince: null,
          awaiting: false,
        }))
        if (e instanceof BridgeError && e.kind === "auth") this.askLogin()
        else if (e instanceof BridgeError && e.kind === "not_found") {
          this.toast("This chat was deleted. Back to your main chat.", "error")
          await this.openChat({ session_id: null, title: "main chat" })
        } else this.toast(`Not sent: ${errText(e)}`, "error")
        return
      }
    }
    // Live events normally settle `awaiting` before send returns. If they did
    // not (timeout, dropped event, or a reply that arrived after the response),
    // the server's history is the source of truth — poll it instead of spinning.
    // Fire-and-forget: send must not block the composer for the whole budget.
    if (this.s.awaiting) void this.pollForReply(key, baseline, sessionId, generation)
  }

  /** Highest seq already known, from a one-message history read (safe on junk). */
  private async captureBaseline(): Promise<number> {
    // The loaded store is a reliable floor when the bridge is briefly offline.
    let baseline = 0
    for (const m of this.s.messages) if (Number.isFinite(m?.seq) && m.seq > baseline) baseline = m.seq
    try {
      const res: any = await this.bridge.request("history", { limit: 1 }, 10_000)
      const list = Array.isArray(res?.messages) ? res.messages : []
      for (const m of list) {
        const seq = Number(m?.seq)
        if (Number.isFinite(seq) && seq > baseline) baseline = seq
      }
    } catch {
      // Keep the local floor; the poll still catches anything newer.
    }
    return baseline
  }

  /**
   * Feed new assistant replies through `receive` so they render like live events.
   * Bound to the chat and generation that started the send: history is read for
   * the bridge's *active* session, so a poll that outlives a chat switch must
   * never render another chat's messages into the new transcript.
   */
  private async pollForReply(key: string, baseline: number, sessionId: string | null, generation: number): Promise<boolean> {
    const started = Date.now()
    let nextPollAt = started + this.replyPollInterval
    let failures = 0
    const stale = () => generation !== this.chatGeneration || !this.isActive(sessionId)
    while (Date.now() - started < this.replyPollBudget) {
      // Live events can settle the reply at any moment; don't hammer history.
      if (stale()) return false
      if (!this.s.awaiting) return true
      await Bun.sleep(Math.min(200, this.replyPollInterval))
      if (stale()) return false
      if (!this.s.awaiting) return true
      if (Date.now() < nextPollAt) continue
      nextPollAt = Date.now() + this.replyPollInterval
      try {
        const res: any = await this.bridge.request("history", { limit: 20 })
        if (stale()) return false
        const list = Array.isArray(res?.messages) ? res.messages : []
        let landed = false
        for (const m of list) {
          // Widgets and pushes share the reply's seq range; only a normal final
          // assistant message settles the send and retires the pending bubble.
          if (!m || m.role !== "assistant" || m.push || m.widget || m.final === false) continue
          if (!Number.isFinite(m.seq) || (m.seq as number) <= baseline) continue
          this.receive(m as Message, key)
          landed = true
        }
        if (landed && !this.s.awaiting) return true
        failures = 0
      } catch {
        failures++
      }
    }
    if (stale()) return false
    if (failures > 0) this.toast(REPLY_POLL_FAILED_TOAST, "error")
    // The budget expired without a reply. Clear the local bubble and draft so
    // neither lingers as if the message were still being answered.
    this.store.set((s) => ({
      awaiting: false,
      thinkingSince: null,
      draft: null,
      pending: s.pending.filter((p) => p.key !== key),
    }))
    return false
  }

  retry(key: string) {
    const p = this.s.pending.find((x) => x.key === key)
    if (!p) return
    this.store.set((s) => ({ pending: s.pending.filter((x) => x.key !== key) }))
    this.send(p.text)
  }

  // Slash commands typed in the composer. Returns true when handled.
  runSlash(line: string): boolean {
    const [cmd, ...rest] = line.slice(1).split(/\s+/)
    const arg = rest.join(" ").trim()
    const c = (cmd ?? "").toLowerCase()
    const view = VIEWS.find((v) => v.id === c || v.label.toLowerCase() === c || (c === "email" && v.id === "mail"))
    if (view) {
      this.go(view.id)
      return true
    }
    switch (c) {
      case "new":
        if (arg) this.newChat(arg)
        else this.setOverlay({ kind: "prompt", title: "New chat", placeholder: "What's it about?", initial: "", action: "new_chat" })
        return true
      case "main":
        this.openChat({ session_id: null, title: "main chat" })
        return true
      case "chats":
        this.store.set({ sidebarPeek: true, focus: "sidebar" })
        return true
      case "rename":
        if (!this.s.chat.session_id) {
          this.toast("The main chat can't be renamed.")
          return true
        }
        if (arg) this.sessionOp("rename", this.s.chat.session_id, arg)
        else this.setOverlay({ kind: "prompt", title: "Rename chat", placeholder: "New title", initial: this.s.chat.title, action: "rename" })
        return true
      case "login":
        this.login()
        return true
      case "help":
      case "?":
        this.setOverlay({ kind: "help" })
        return true
      case "quit":
      case "exit":
        this.onQuit()
        return true
      case "history":
        this.loadOlder()
        return true
      case "copy":
        void this.copyLastReply()
        return true
    }
    return false
  }

  async newChat(title?: string) {
    try {
      const res = await this.bridge.request("new_chat", { title: title || undefined })
      this.toast(`Started "${res.chat.title}"`, "success")
      await this.openChat(res.chat)
      this.refreshSessions()
    } catch (e) {
      this.toast(errText(e), "error")
    }
  }

  // The chat list never shows archived chats, so an archive is only undoable right away.
  private archived: { sid: string; until: number } | null = null

  canUndo() {
    return !!this.archived && Date.now() < this.archived.until
  }

  async undoArchive() {
    if (!this.canUndo()) return
    const sid = this.archived!.sid
    this.archived = null
    await this.sessionOp("unarchive", sid)
  }

  sessionOp(op: "rename" | "pin" | "unpin" | "archive" | "unarchive" | "delete", sessionId: string, title?: string) {
    if (op === "delete") {
      this.requestApproval("session_op", { op, session_id: sessionId }, {
        label: "Delete this chat?",
        onApproved: () => void this.applySessionOp(op, sessionId, title),
      })
      return Promise.resolve()
    }
    return this.applySessionOp(op, sessionId, title)
  }

  private async applySessionOp(op: "rename" | "pin" | "unpin" | "archive" | "unarchive" | "delete", sessionId: string, title?: string) {
    try {
      await this.bridge.request("session_op", { op, session_id: sessionId, title })
      const verb = { rename: "Renamed", pin: "Pinned", unpin: "Unpinned", archive: "Archived", unarchive: "Restored", delete: "Deleted" }[op]
      if (op === "archive") {
        this.archived = { sid: sessionId, until: Date.now() + 10_000 }
        this.toast("Archived. Press Ctrl+Z to undo.", "success")
      } else this.toast(verb, "success")
      if ((op === "delete" || op === "archive") && sessionId === this.s.chat.session_id) {
        await this.openChat({ session_id: null, title: "main chat" })
      } else if (op === "rename" && sessionId === this.s.chat.session_id && title) {
        this.store.set((s) => ({ chat: { ...s.chat, title } }))
      }
      this.refreshSessions()
    } catch (e) {
      this.toast(errText(e), "error")
    }
  }

  /** Add a local path reference (chip) to the next outgoing message. */
  addAttachment(rawPath: string) {
    const path = typeof rawPath === "string" ? rawPath.trim().slice(0, 500) : ""
    if (!path) return
    this.store.set((s) => ({
      attachments: s.attachments.includes(path) ? s.attachments : [...s.attachments, path].slice(0, 20),
    }))
  }

  removeAttachment(index: number) {
    this.store.set((s) => ({ attachments: s.attachments.filter((_p, i) => i !== index) }))
  }

  clearAttachments() {
    this.store.set({ attachments: [] })
  }

  /**
   * Wave 2: workspace roots. Every call goes through the hidden local bridge
   * methods; no value from a rejected path is ever echoed into the UI.
   */
  async loadWorkspaces(): Promise<string[]> {
    try {
      const res: any = await this.bridge.call("device.workspaces")
      const roots = readWorkspaceRoots(res?.roots)
      this.store.set({ workspaces: roots })
      return roots
    } catch {
      return this.s.workspaces
    }
  }

  openWorkspaceInput(): void {
    this.setOverlay({ kind: "workspace" })
  }

  async addWorkspace(raw: string): Promise<boolean> {
    const path = typeof raw === "string" ? raw.trim() : ""
    if (!path) {
      this.setOverlay({ kind: "workspace", error: INVALID_WORKSPACE_PATH })
      return false
    }
    try {
      const res: any = await this.bridge.call("device.workspaces.add", { path })
      this.store.set({ workspaces: readWorkspaceRoots(res?.roots) })
      this.setOverlay(null)
      this.toast(WEB_LABELS.addWorkspace, "success")
      return true
    } catch (error) {
      const message =
        error instanceof Error && error.message === WORKSPACE_ROOT_FORBIDDEN
          ? WORKSPACE_ROOT_FORBIDDEN
          : INVALID_WORKSPACE_PATH
      this.setOverlay({ kind: "workspace", error: message })
      this.toast(message, "error")
      return false
    }
  }

  async removeWorkspace(path: string): Promise<void> {
    if (typeof path !== "string" || !path) return
    try {
      const res: any = await this.bridge.call("device.workspaces.remove", { path })
      this.store.set({ workspaces: readWorkspaceRoots(res?.roots) })
    } catch {
      this.toast(INVALID_WORKSPACE_PATH, "error")
      await this.loadWorkspaces()
    }
  }

  /**
   * Wave 3: the persisted approval posture. Both directions go through the
   * hidden local `device.mode` method; the bridge validates the value and
   * persists it with 0600 permissions. A rejected value never enters the store.
   */
  async loadApprovalMode(): Promise<ApprovalMode> {
    try {
      const res: any = await this.bridge.call("device.mode")
      const mode = readApprovalMode(res?.mode)
      const previous = this.s.approvalMode
      const changed = this.modeKnown && mode !== previous
      this.modeKnown = true
      this.store.set({ approvalMode: mode })
      // A mode set from the CLI used to appear silently in the status bar.
      // Name it and its short label so the security posture change is visible.
      if (changed) this.toast(`${WEB_LABELS.approvalModeChanged}: ${approvalModeShortLabel(mode)}`, "info")
      return mode
    } catch {
      return this.s.approvalMode
    }
  }

  async toggleApprovalMode(): Promise<ApprovalMode> {
    const modes: ApprovalMode[] = ["on-request", "trusted", "auto"]
    const current = modes.indexOf(this.s.approvalMode)
    const next = modes[(current + 1) % modes.length]!
    try {
      const res: any = await this.bridge.call("device.mode", { mode: next })
      const mode = readApprovalMode(res?.mode)
      this.modeKnown = true
      this.store.set({ approvalMode: mode })
      const notice = approvalModeToast(mode)
      this.toast(notice.text, notice.level)
      return mode
    } catch {
      this.toast(WEB_LABELS.approvalModeFailedToast, "error")
      return this.s.approvalMode
    }
  }

  private reportDeviceDecision(decision: "approve" | "deny", result: any): void {
    this.toast(
      decision === "approve" ? "Device request approved" : "Device request denied",
      result?.status === "error" ? "error" : "success",
    )
  }

  /** Decide the oldest pending device request with one keystroke. */
  async decideNextDeviceApproval(decision: "approve" | "deny"): Promise<void> {
    // Fast path: the event already told us the exact id, so decide it directly
    // in one round trip instead of listing and racing another pending request.
    const eventId = this.lastDeviceApproval
    if (eventId) {
      this.lastDeviceApproval = null
      try {
        const result: any = await this.bridge.call("device_approve", { approval_id: eventId, decision })
        this.surfacedApprovals.delete(eventId)
        this.reportDeviceDecision(decision, result)
        void this.refreshDeviceApprovals()
        return
      } catch {
        // Stale event (already decided, or replaced). Fall back to the queue.
        this.surfacedApprovals.delete(eventId)
      }
    }
    try {
      const res: any = await this.bridge.call("device_approvals", {})
      const rows = Array.isArray(res?.approvals) ? res.approvals : []
      const next = this.pendingApprovalRows(rows)[0]
      if (!next) {
        this.toast("No pending device approval.", "info")
        return
      }
      const result: any = await this.bridge.call("device_approve", {
        approval_id: next.approval_id,
        decision,
      })
      this.surfacedApprovals.delete(next.approval_id)
      this.reportDeviceDecision(decision, result)
      void this.refreshDeviceApprovals()
    } catch {
      this.toast("Could not record that decision.", "error")
    }
  }

  /** Submit JSON params from the palette overlay, with a fixed parse error. */
  submitMethodParams(method: string, source: string): boolean {
    let parsed: unknown
    try {
      parsed = JSON.parse(source)
    } catch {
      this.toast(INVALID_JSON_PARAMS, "error")
      return false
    }
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
      this.toast(INVALID_JSON_PARAMS, "error")
      return false
    }
    this.setOverlay(null)
    void this.dispatchMethod(method, parsed as Record<string, unknown>).catch(() => {})
    return true
  }

  setOverlay(overlay: Overlay) {
    this.store.set({ overlay })
  }

  /** Single dispatch path for runtime-selected methods (the command palette). */
  dispatchMethod(method: string, params: Record<string, unknown> = {}): Promise<void> {
    if (isMutatingMethod(method, params)) {
      this.requestApproval(method, params)
      return Promise.resolve()
    }
    // Resolve on failure too: the caller owns the fire-and-forget, and a
    // rejected palette call must never become an unhandled promise rejection.
    return this.bridge.call(method, params).then(
      () => undefined,
      () => undefined,
    )
  }

  /** Web-faithful light/dark switch: update the live palette, then repaint. */
  toggleTheme(): void {
    const next = nextTheme(this.s.themeMode)
    setTheme(next)
    this.store.set({ themeMode: next })
  }

  /**
   * A mutating bridge action must be confirmed before anything is dispatched.
   * The overlay is the gate: no `bridge.call` happens until `decideApproval`
   * receives an affirmative decision.
   */
  requestApproval(
    method: string,
    params: Record<string, unknown> = {},
    opts: { label?: string; timeoutMs?: number; onApproved?: (result: any) => void } = {},
  ) {
    this.store.set({ activeTool: method })
    this.setOverlay({
      kind: "approve",
      action: `bridge:${method}`,
      detail: approvalDetail(method, params),
      method,
      params,
      ...opts,
    })
  }

  async decideApproval(decision: "approve" | "deny") {
    const overlay = this.s.overlay
    if (!overlay || overlay.kind !== "approve") return
    const { method, params, timeoutMs, onApproved } = overlay
    this.setOverlay(null)
    this.store.set({ activeTool: "" })
    if (decision !== "approve") return

    try {
      let result: any = await this.bridge.call(method, params, timeoutMs)
      // The Python bridge binds mutating requests to a request-specific id.
      // The user just granted this exact action, so settle that bound approval
      // and retry once with its id; never reuse a grant for a different call.
      if (result && result.status === "pending" && typeof result.approval_id === "string") {
        const settled: any = await this.bridge.call("approve", { approval_id: result.approval_id, decision: "approve" })
        if (settled?.status === "approved") result = await this.bridge.call(method, { ...params, approval_id: result.approval_id }, timeoutMs)
      }
      onApproved?.(result)
    } catch (e) {
      this.toast(`Couldn't run ${method}: ${errText(e)}`, "error")
    }
  }

  go(view: View) {
    this.store.set({ view, focus: view === "chat" ? "composer" : "list", overlay: null })
    if (view !== "chat") this.loadView(view)
  }

  async loadView(view: View, force = false) {
    const key = view as Exclude<View, "chat">
    if (view === "chat") return
    const cur = this.s[key] as any
    if (!force && cur.status === "ready" && cur.at && Date.now() - cur.at < 60_000) return
    this.store.set({ [key]: { ...cur, status: "loading" } } as any)
    try {
      let data: any
      if (view === "feed") data = (await this.bridge.request("feed", { limit: 50 })).units
      else if (view === "goals") data = (await this.bridge.request("goals", {})).goals
      else if (view === "ideas") data = (await this.bridge.request("ideas", {})).ideas
      else if (view === "tasks") {
        const [t, r] = await Promise.all([this.bridge.request("tasks", {}), this.bridge.request("task_runs", { limit: 10 })])
        data = { tasks: t.tasks, runs: r.runs }
      } else if (view === "mail") {
        const m = await this.bridge.request("email", {})
        data = { mailbox: m.mailbox, threads: m.threads }
      } else if (view === "files") data = (await this.bridge.request("files", { limit: 200 })).files
      this.store.set({ [key]: { status: "ready", data, at: Date.now() } } as any)
    } catch (e) {
      const off = e instanceof BridgeError && !!e.code?.endsWith("_not_enabled")
      this.store.set({ [key]: { ...cur, status: "error", error: errText(e), off } } as any)
      if (e instanceof BridgeError && e.kind === "auth") this.askLogin()
    }
  }

  async showDetail(title: string, subtitle: string | undefined, load: () => Promise<string>) {
    this.setOverlay({ kind: "detail", title, subtitle, body: "", loading: true })
    // The overlay object itself is the ticket: a newer detail or a close replaces it.
    const mine = this.s.overlay
    try {
      const body = await load()
      if (this.s.overlay === mine) this.setOverlay({ kind: "detail", title, subtitle, body, loading: false })
    } catch (e) {
      if (this.s.overlay === mine) this.setOverlay({ kind: "detail", title, subtitle, body: `**Couldn't load this.** ${errText(e)}` })
    }
  }

  async react(unit: string, reaction: "like" | "love" | "dislike") {
    const prev = this.s.feed.data?.find((u) => u.id === unit)?.reaction ?? null
    const mark = (r: string | null) =>
      this.store.set((s) => ({
        feed: s.feed.data ? { ...s.feed, data: s.feed.data.map((u) => (u.id === unit ? { ...u, reaction: r } : u)) } : s.feed,
      }))
    mark(reaction)
    try {
      await this.bridge.request("feed_react", { unit, reaction })
      this.toast(reaction === "love" ? "Loved it ♥" : reaction === "like" ? "Liked" : "Got it, less like this", "success")
    } catch (e) {
      mark(prev)
      this.toast(errText(e), "error")
    }
  }

  runIdea(id: string, title: string) {
    this.requestApproval("idea_exec", { id }, {
      label: "Ask your Muse to do this?",
      onApproved: () => {
        this.toast(`Your Muse is on it: ${title}`, "success")
        this.go("chat")
      },
    })
  }

  openUrl(url: string) {
    if (!/^https?:\/\//.test(url)) return
    const cmd = process.platform === "darwin" ? ["open", url] : process.platform === "win32" ? ["cmd", "/c", "start", "", url] : ["xdg-open", url]
    try {
      Bun.spawn(cmd, { stdin: "ignore", stdout: "ignore", stderr: "ignore" })
      this.toast("Opened in your browser")
    } catch {
      this.toast(`Couldn't open a browser: ${url}`, "error")
    }
  }

  download(path: string) {
    this.requestApproval("download", { path }, {
      label: "Download this file?",
      timeoutMs: 300_000,
      onApproved: (res: any) => this.finishDownload(path, res),
    })
  }

  private finishDownload(path: string, res: any) {
    const row = res?.rows?.[0]
    if (!row) return
    if (row.error) this.toast(`Download failed: ${row.error}`, "error")
    else if (row.skipped) this.toast(`Already saved: ${row.file}`)
    else this.toast(`Saved ${row.file}`, "success")
  }

  async openMailThread(id: string) {
    this.store.set({ mailThread: { status: "loading", id } })
    try {
      const res = await this.bridge.request("email_thread", { id })
      this.store.set({ mailThread: { status: "ready", id, data: res.messages, at: Date.now() } })
    } catch (e) {
      this.store.set({ mailThread: { status: "error", id, error: errText(e) } })
    }
  }

  dispose() {
    for (const u of this.unsubs) u()
    if (this.approvalPollTimer) {
      clearInterval(this.approvalPollTimer)
      this.approvalPollTimer = null
    }
  }
}

export function errText(e: unknown): string {
  if (e instanceof Error) return e.message
  return String(e)
}

/** The visible transcript as markdown, one speaker line per message. */
export function transcriptMarkdown(messages: Message[]): string {
  return messages
    .filter((m) => !!m?.text?.trim())
    .map((m) => `${m.role === "user" ? "**You**" : "**Muse**"}: ${m.text.trim()}`)
    .join("\n")
}

/** Keep only path strings from a workspace response; ignore anything else. */
export function readWorkspaceRoots(value: unknown): string[] {
  if (!Array.isArray(value)) return []
  return value.filter((item): item is string => typeof item === "string" && !!item).slice(0, 100)
}

export function countUnread(d: any): number | null {
  if (typeof d === "number") return d
  if (!d || typeof d !== "object") return null
  for (const k of ["total", "unread", "count", "unread_count"]) if (typeof d[k] === "number") return d[k]
  if (typeof d.counts === "object" && d.counts) {
    return Object.values(d.counts).reduce((a: number, v) => a + (typeof v === "number" ? v : 0), 0)
  }
  return null
}
