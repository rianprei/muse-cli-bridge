// Offline coverage for approval UX and Controller robustness (agent 09).
// Everything runs through fake/in-memory transports: no subprocess, no network,
// no real clipboard. The tests pin the defects fixed in controller.ts/web.ts.
import { afterEach, describe, expect, test } from "bun:test"
import { Bridge, type Transport } from "../src/bridge"
import { Controller } from "../src/controller"
import type { Message } from "../src/protocol"
import { Store } from "../src/store"
import {
  WEB_LABELS,
  approvalModeShortLabel,
  approvalModeToast,
  readApprovalMode,
} from "../src/web"
import { createFakeTransport } from "./fake"

const controllers: Controller[] = []
afterEach(() => {
  for (const c of controllers) c.dispose()
  controllers.length = 0
})

async function until(pred: () => boolean, ms = 2_000): Promise<void> {
  const start = Date.now()
  while (!pred()) {
    if (Date.now() - start > ms) throw new Error("timed out waiting for a condition")
    await Bun.sleep(5)
  }
}

const texts = (s: Store) => s.get().toasts.map((t) => t.text)

const msg = (seq: number, role: "user" | "assistant", text: string, extra: Partial<Message> = {}): Message => ({
  seq,
  id: `${role}-${seq}`,
  role,
  text,
  at_ms: 1,
  final: true,
  push: false,
  files: [],
  ...extra,
})

type Handler = (method: string, params: any) => any

/** Minimal JSON-lines stand-in: answers requests and can push unsolicited events. */
function stubTransport(handler: Handler) {
  const lines: ((line: string) => void)[] = []
  const sent: any[] = []
  const t: Transport = {
    send(line) {
      const req = JSON.parse(line)
      sent.push(req)
      setTimeout(() => {
        try {
          const result = handler(req.method, req.params ?? {})
          for (const cb of lines) cb(JSON.stringify({ id: req.id, result }))
        } catch (e: any) {
          for (const cb of lines) cb(JSON.stringify({ id: req.id, error: { kind: e.kind ?? "internal", message: e.message ?? String(e) } }))
        }
      }, 0)
    },
    onLine(cb) {
      lines.push(cb)
    },
    onClose() {},
    close() {},
  }
  return {
    t,
    sent,
    emit(event: string, data: unknown) {
      for (const cb of lines) cb(JSON.stringify({ event, data }))
    },
  }
}

function baseHandler(overrides: Record<string, Handler> = {}): Handler {
  return (method, params) => {
    if (overrides[method]) return overrides[method]!(method, params)
    switch (method) {
      case "connect":
        return { vm_id: "vm-t", chat: { session_id: null, title: "main chat" }, identity: {} }
      case "open":
        return { chat: { session_id: params.session_id ?? null, title: params.title ?? "main chat" }, messages: [] }
      case "history":
        return { messages: [] }
      case "sessions":
        return { sessions: [] }
      case "send":
        return { sent: true, baseline: 0 }
      case "device.mode":
        return { mode: typeof params.mode === "string" ? params.mode : "on-request" }
      case "device_approvals":
        return { approvals: [] }
      case "device_approve":
        return { approval_id: params.approval_id, status: "approved" }
      default:
        return {}
    }
  }
}

function controller(t: Transport) {
  const store = new Store()
  const ctl = new Controller(new Bridge(t), store)
  controllers.push(ctl)
  // Keep fire-and-forget polls from leaking into unrelated tests.
  ;(ctl as any).deviceApprovalPollInterval = 60_000
  ;(ctl as any).replyPollInterval = 5
  ;(ctl as any).replyPollBudget = 250
  ;(ctl as any).approvalReminderMs = 60_000
  return { ctl, store }
}

describe("approval labels and posture helpers", () => {
  test("auto is a real mode; unknown values fail closed", () => {
    expect(readApprovalMode("auto")).toBe("auto")
    expect(readApprovalMode("trusted")).toBe("trusted")
    expect(readApprovalMode("AUTO")).toBe("on-request")
    expect(readApprovalMode(null)).toBe("on-request")
    expect(approvalModeShortLabel("auto")).toBe("auto")
    expect(approvalModeShortLabel("on-request")).toBe("on-request")
  })

  test("the mode-toast table keeps the three existing texts and levels", () => {
    expect(approvalModeToast("auto")).toEqual({ text: WEB_LABELS.autoModeToast, level: "info" })
    expect(approvalModeToast("trusted")).toEqual({ text: WEB_LABELS.trustedModeToast, level: "info" })
    expect(approvalModeToast("on-request")).toEqual({ text: WEB_LABELS.onRequestModeToast, level: "success" })
  })
})

describe("surfacing pending approvals without the panel", () => {
  test("boot finds a pending request and reopens the closed approvals panel", async () => {
    const fake = createFakeTransport({
      deviceApprovals: [{ approval_id: "apr-boot", action: "device.code.write", detail: "write src/boot.py" }],
    })
    const { ctl, store } = controller(fake as Transport)
    store.set({ rightPanelOpen: false, rightPanelSection: "Atividade" })
    await ctl.boot()

    await until(() => texts(store).some((x) => x.includes("Approval needed") && x.includes("write src/boot.py")))
    expect(store.get().rightPanelOpen).toBe(true)
    expect(store.get().rightPanelSection).toBe(WEB_LABELS.approvals)
    ctl.dispose()
  })

  test("a still-pending request is re-surfaced without forcing a closed panel open", async () => {
    const fake = createFakeTransport({
      deviceApprovals: [{ approval_id: "apr-keep", action: "device.system.run", detail: "bun test" }],
    })
    const { ctl, store } = controller(fake as Transport)
    ;(ctl as any).approvalReminderMs = 0
    await ctl.boot()

    await until(() => texts(store).some((x) => x.includes("bun test")))
    store.set({ rightPanelOpen: false })
    const before = texts(store).filter((x) => x.includes("Approval needed")).length
    await ctl.refreshDeviceApprovals()
    expect(texts(store).filter((x) => x.includes("Approval needed")).length).toBe(before + 1)
    expect(store.get().rightPanelOpen).toBe(false)
    ctl.dispose()
  })

  test("escape sequences in an event detail never reach the chat toast", async () => {
    const fake = createFakeTransport({ deviceApprovals: [] })
    const { ctl, store } = controller(fake as Transport)
    await ctl.boot()
    fake.emitEvent("device.approval", {
      approval_id: "apr-esc",
      action: "device",
      detail: "rm\u001b[31m -rf\u202e /tmp",
    })
    await until(() => texts(store).some((x) => x.includes("Approval needed")))
    const toast = texts(store).find((x) => x.includes("Approval needed"))!
    expect(toast).toContain("rm -rf /tmp")
    expect(toast).not.toContain("\u001b")
    expect(toast).not.toContain("\u202e")
    ctl.dispose()
  })

  test("a repeated event is not re-toasted, but a new id is", async () => {
    const fake = createFakeTransport({ deviceApprovals: [] })
    const { ctl, store } = controller(fake as Transport)
    await ctl.boot()

    const row = { approval_id: "apr-1", action: "device", detail: "first command" }
    fake.emitEvent("device.approval", row)
    fake.emitEvent("device.approval", row)
    await until(() => texts(store).some((x) => x.includes("first command")))
    await Bun.sleep(20)
    expect(texts(store).filter((x) => x.includes("Approval needed")).length).toBe(1)

    fake.emitEvent("device.approval", { approval_id: "apr-2", action: "device", detail: "second command" })
    await until(() => texts(store).some((x) => x.includes("second command")))
    expect(texts(store).filter((x) => x.includes("Approval needed")).length).toBe(2)
    ctl.dispose()
  })
})

describe("fast device decision", () => {
  test("the event's id is decided directly, not the oldest row in the queue", async () => {
    const fake = createFakeTransport({
      deviceApprovals: [
        { approval_id: "apr-old", action: "device", detail: "older request" },
        { approval_id: "apr-fast", action: "device", detail: "newest request" },
      ],
    })
    const { ctl } = controller(fake as Transport)
    await ctl.boot()
    fake.emitEvent("device.approval", { approval_id: "apr-fast", action: "device", detail: "newest request" })
    await until(() => (ctl as any).lastDeviceApproval === "apr-fast")

    await ctl.decideNextDeviceApproval("approve")
    const approve = fake.sent.find((r) => r.method === "device_approve")
    expect(approve?.params.approval_id).toBe("apr-fast")
    expect(approve?.params.decision).toBe("approve")
    ctl.dispose()
  })

  test("a stale event id falls back to the real queue", async () => {
    const fake = createFakeTransport({
      deviceApprovals: [{ approval_id: "apr-live", action: "device", detail: "still queued" }],
    })
    const { ctl, store } = controller(fake as Transport)
    await ctl.boot()
    fake.emitEvent("device.approval", { approval_id: "apr-gone", action: "device", detail: "already decided" })
    await until(() => (ctl as any).lastDeviceApproval === "apr-gone")

    await ctl.decideNextDeviceApproval("deny")
    const calls = fake.sent.filter((r) => r.method === "device_approve")
    expect(calls[0]?.params.approval_id).toBe("apr-gone")
    expect(calls.at(-1)?.params).toEqual({ approval_id: "apr-live", decision: "deny" })
    expect(texts(store)).toContain("Device request denied")
    ctl.dispose()
  })

  test("an already-decided row is never offered again", async () => {
    const fake = createFakeTransport({
      deviceApprovals: [{ approval_id: "apr-done", action: "device", detail: "decided", status: "approved" } as any],
    })
    const { ctl, store } = controller(fake as Transport)
    await ctl.boot()

    await ctl.decideNextDeviceApproval("approve")
    expect(fake.sent.some((r) => r.method === "device_approve")).toBe(false)
    expect(texts(store)).toContain("No pending device approval.")
    ctl.dispose()
  })
})

describe("auto mode label and toast", () => {
  test("a stale event in auto mode explains it ran without approval", async () => {
    const fake = createFakeTransport({ approvalMode: "auto", deviceApprovals: [] })
    const { ctl, store } = controller(fake as Transport)
    await ctl.boot()
    await until(() => store.get().approvalMode === "auto")
    store.set({ rightPanelOpen: false })

    fake.emitEvent("device.approval", { approval_id: "apr-auto", action: "device", detail: "shell command" })
    await until(() => texts(store).includes(WEB_LABELS.autoModeApproval))
    expect(texts(store).some((x) => x.includes("Approval needed"))).toBe(false)
    expect(store.get().rightPanelOpen).toBe(false)

    // Back to on-request: the same event must surface for a human again.
    await ctl.toggleApprovalMode()
    expect(store.get().approvalMode).toBe("on-request")
    fake.emitEvent("device.approval", { approval_id: "apr-manual", action: "device", detail: "shell command" })
    await until(() => texts(store).some((x) => x.includes("Approval needed")))
    expect(store.get().rightPanelOpen).toBe(true)
    ctl.dispose()
  })

  test("a mode changed outside the TUI is announced with its short label", async () => {
    let mode = "on-request"
    const stub = stubTransport(baseHandler({ "device.mode": (_m: string, p: any) => ((mode = p.mode ?? mode), { mode }) }))
    const { ctl, store } = controller(stub.t)
    await ctl.boot()
    await until(() => (ctl as any).modeKnown === true)
    expect(store.get().approvalMode).toBe("on-request")

    mode = "auto"
    await ctl.loadApprovalMode()
    expect(store.get().approvalMode).toBe("auto")
    expect(texts(store)).toContain(`${WEB_LABELS.approvalModeChanged}: auto`)
    ctl.dispose()
  })
})

describe("boot and reconnect", () => {
  test("auth expiry during boot still opens the sign-in overlay", async () => {
    let emitEvent: (event: string, data: unknown) => void = () => {}
    const stub = stubTransport(
      baseHandler({
        connect: () => {
          emitEvent("connection", { state: "auth_needed" })
          return { chat: { session_id: null, title: "main chat" } }
        },
      }),
    )
    emitEvent = stub.emit
    const { ctl, store } = controller(stub.t)
    await ctl.boot()

    expect(store.get().overlay).toMatchObject({ kind: "confirm", title: "Your muse.ai login expired" })
    expect(store.get().connection).toBe("auth_needed")
    ctl.dispose()
  })

  test("reconnect re-reads sessions, mode and the approval queue", async () => {
    const fake = createFakeTransport({ deviceApprovals: [], approvalMode: "trusted" })
    const { ctl, store } = controller(fake as Transport)
    await ctl.boot()
    await until(() => store.get().approvalMode === "trusted")

    fake.addDeviceApproval({ approval_id: "apr-late", action: "device", detail: "sent while offline" })
    const sessionsBefore = fake.sent.filter((r) => r.method === "sessions").length
    const approvalsBefore = fake.sent.filter((r) => r.method === "device_approvals").length
    fake.emitEvent("connection", { state: "offline" })
    fake.emitEvent("connection", { state: "online" })

    await until(() => fake.sent.filter((r) => r.method === "sessions").length > sessionsBefore)
    expect(fake.sent.filter((r) => r.method === "device_approvals").length).toBeGreaterThan(approvalsBefore)
    await until(() => texts(store).some((x) => x.includes("sent while offline")))
    expect(texts(store)).toContain("Back online")
    ctl.dispose()
  })
})

describe("reply polling edge cases", () => {
  test("a final reply retires the bubble even when the user event never arrived", async () => {
    const stub = stubTransport(baseHandler())
    const { ctl, store } = controller(stub.t)
    await ctl.boot()
    await ctl.send("hello")

    stub.emit("message", { session_id: null, message: msg(200, "assistant", "the answer") })
    await until(() => store.get().pending.length === 0)
    expect(store.get().awaiting).toBe(false)
    expect(store.get().messages.some((m) => m.text === "the answer")).toBe(true)
    ctl.dispose()
  })

  test("attachment text no longer leaves a stale pending bubble", async () => {
    const stub = stubTransport(baseHandler())
    const { ctl, store } = controller(stub.t)
    await ctl.boot()
    await ctl.send("hello", ["/tmp/note.txt"])

    stub.emit("message", {
      session_id: null,
      message: msg(199, "user", "hello\n\n[local attachments: /tmp/note.txt]"),
    })
    await until(() => store.get().pending.length === 0)
    ctl.dispose()
  })

  test("poll timeout clears the bubble, draft and replying state", async () => {
    const stub = stubTransport(baseHandler())
    const { ctl, store } = controller(stub.t)
    ;(ctl as any).replyPollBudget = 120
    await ctl.boot()
    await ctl.send("never answered")

    store.set({ draft: msg(300, "assistant", "partial", { final: false }) })
    await until(() => !store.get().awaiting)
    await Bun.sleep(10)
    expect(store.get().pending).toEqual([])
    expect(store.get().draft).toBeNull()
    expect(store.get().thinkingSince).toBeNull()
    ctl.dispose()
  })

  test("a poll that outlives a chat switch never paints the new transcript", async () => {
    const reply = msg(401, "assistant", "late reply for the old chat")
    const stub = stubTransport(
      baseHandler({
        history: (_m: string, p: any) => (p.limit === 1 ? { messages: [msg(400, "user", "old")] } : { messages: [reply] }),
      }),
    )
    const { ctl, store } = controller(stub.t)
    ;(ctl as any).replyPollBudget = 600
    await ctl.boot()
    await ctl.send("old question")
    await ctl.openChat({ session_id: "s-other", title: "Other chat" })

    await Bun.sleep(80)
    expect(store.get().chat.session_id).toBe("s-other")
    expect(store.get().messages.some((m) => m.text === "late reply for the old chat")).toBe(false)
    expect(store.get().awaiting).toBe(false)
    expect(store.get().pending).toEqual([])
    ctl.dispose()
  })

  test("widgets and pushes in history do not settle the send", async () => {
    const reply = msg(502, "assistant", "real reply")
    const stub = stubTransport(
      baseHandler({
        history: (_m: string, p: any) =>
          p.limit === 1
            ? { messages: [msg(500, "user", "old")] }
            : {
                messages: [
                  msg(501, "assistant", "", { widget: true, card: { id: "c1", kind: "card", title: "t", subtitle: null, url: null, status: null } }),
                  reply,
                ],
              },
      }),
    )
    const { ctl, store } = controller(stub.t)
    await ctl.boot()
    await ctl.send("question")

    await until(() => store.get().awaiting === false)
    await until(() => store.get().pending.length === 0)
    expect(store.get().messages.some((m) => m.text === "real reply")).toBe(true)
    ctl.dispose()
  })
})
