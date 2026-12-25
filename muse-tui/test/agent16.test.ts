// Offline integration for the pro TUI. Everything runs through the in-memory
// transport stand-in in ./fake: no subprocess, no network, no gateway fetch.
// Covers approval surfacing, the persisted auto posture, live seq ordering,
// transport close/reconnect, help rendering, and bounded polling/timers.
import { afterEach, describe, expect, test } from "bun:test"
import { testRender } from "@opentui/react/test-utils"
import { createElement } from "react"
import { App } from "../src/app"
import { Bridge, BridgeError, type Transport } from "../src/bridge"
import { AppContext } from "../src/context"
import { Controller } from "../src/controller"
import type { Message } from "../src/protocol"
import { Store, mergeMessages } from "../src/store"
import { WEB_LABELS, readApprovalMode } from "../src/web"
import { createFakeTransport } from "./fake"

let setup: Awaited<ReturnType<typeof testRender>> | null = null
afterEach(() => {
  setup?.renderer.destroy()
  setup = null
})

type FakeOpts = Parameters<typeof createFakeTransport>[0]

function harness(opts: FakeOpts = {}) {
  const store = new Store()
  const fake = createFakeTransport({ streamMs: 1, delayMs: 3, deviceApprovals: [], ...opts })
  const bridge = new Bridge(fake)
  const ctl = new Controller(bridge, store)
  ctl.onQuit = () => {}
  return { store, fake, bridge, ctl }
}

/** A transport that emits events but answers no method and owns no timers. */
function eventHarness() {
  const lines: ((l: string) => void)[] = []
  const closers: ((c: number | null) => void)[] = []
  const transport: Transport = {
    send() {},
    onLine(cb) {
      lines.push(cb)
    },
    onClose(cb) {
      closers.push(cb)
    },
    close() {
      closers.forEach((cb) => cb(0))
    },
  }
  const store = new Store()
  const bridge = new Bridge(transport)
  const ctl = new Controller(bridge, store)
  return {
    store,
    bridge,
    ctl,
    emit(event: string, data: unknown) {
      for (const cb of lines) cb(JSON.stringify({ event, data }))
    },
    close(code: number | null = 0) {
      for (const cb of closers) cb(code)
    },
  }
}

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

const until = async (pred: () => boolean, ms = 2_000) => {
  const start = Date.now()
  while (!pred()) {
    if (Date.now() - start > ms) throw new Error("timed out waiting for condition")
    await Bun.sleep(5)
  }
}

function framePoll(active: Awaited<ReturnType<typeof testRender>>) {
  return async (pred: (f: string) => boolean, ms = 3_000) => {
    const start = Date.now()
    let last = ""
    while (Date.now() - start < ms) {
      await active.renderOnce()
      last = active.captureCharFrame()
      if (pred(last)) return last
      await Bun.sleep(10)
    }
    throw new Error(`frame never matched:\n${last}`)
  }
}

async function renderApp(opts: FakeOpts = {}, width = 150, height = 60) {
  const store = new Store()
  const fake = createFakeTransport({ streamMs: 1, delayMs: 3, deviceApprovals: [], ...opts })
  const ctl = new Controller(new Bridge(fake), store)
  ctl.onQuit = () => {}
  setup = await testRender(createElement(AppContext.Provider, { value: { ctl, store } }, createElement(App)), {
    width,
    height,
    exitOnCtrlC: false,
  })
  ;(globalThis as any).IS_REACT_ACT_ENVIRONMENT = false
  await ctl.boot()
  return { store, ctl, fake, frame: framePoll(setup!) }
}

describe("approval surfacing", () => {
  test("a device.approval event opens the approvals panel and shows the detail", async () => {
    const { store, ctl } = harness()
    await ctl.boot()
    store.set({ rightPanelOpen: false, rightPanelSection: "Atividade" })
    const approvalDetailText: string = "shell command in .: curl -L -o /tmp/file.zip https://example.com/file.zip"
    ;(ctl.bridge as any).emit("device.approval", { approval_id: "apr-9", action: "device.system.run", detail: approvalDetailText })

    expect(store.get().rightPanelOpen).toBe(true)
    expect(store.get().rightPanelSection).toBe(WEB_LABELS.approvals)
    const toast = store.get().toasts.at(-1)
    expect(toast?.text).toContain("Approval needed:")
    expect(toast?.text).toContain(approvalDetailText)
  })

  test("a long detail is clipped so the toast stays bounded", async () => {
    const { store, ctl } = harness()
    await ctl.boot()
    ;(ctl.bridge as any).emit("device.approval", { approval_id: "apr-10", action: "device.system.run", detail: "x".repeat(500) })
    const text = store.get().toasts.at(-1)?.text ?? ""
    expect(text.length).toBeLessThan(200)
    expect(text).toContain("x".repeat(140))
    expect(text).not.toContain("x".repeat(141))
  })

  test("a mutating action surfaces a content-free approval gate; deny is a no-op, approve dispatches once", async () => {
    const { store, ctl, fake } = harness()
    const secret = "SECRET_TOKEN_4242"
    ctl.dispatchMethod("raw", { method: "feed.status", secret })
    const overlay = store.get().overlay
    expect(overlay?.kind).toBe("approve")
    expect(store.get().activeTool).toBe("raw")
    expect(overlay?.kind === "approve" && overlay.detail).toBe("method=raw")
    // The modal renders only the content-free detail, never the raw params.
    expect(overlay?.kind === "approve" && overlay.detail.includes(secret)).toBe(false)
    expect(fake.sent.some((r) => r.method === "raw")).toBe(false)

    await ctl.decideApproval("deny")
    expect(store.get().overlay).toBeNull()
    expect(store.get().activeTool).toBe("")
    expect(fake.sent.some((r) => r.method === "raw")).toBe(false)

    ctl.dispatchMethod("raw", { method: "feed.status" })
    await ctl.decideApproval("approve")
    expect(fake.sent.filter((r) => r.method === "raw")).toHaveLength(1)
    // The approved call itself stays free of unrelated secret params.
    expect(JSON.stringify(fake.sent.filter((r) => r.method === "raw"))).not.toContain(secret)
  })

  test("the approve modal renders the action, detail and decision buttons", async () => {
    const { ctl, fake, frame } = await renderApp()
    ctl.requestApproval("download", { path: "sandbox://workspace/note.png" }, { label: "Download this file?" })
    const rendered = await frame((x) => x.includes("Download this file?") && x.includes("method=download"))
    // A supplied label replaces the raw action line; both decision buttons show.
    expect(rendered).toContain("Download this file?")
    expect(rendered).toContain(WEB_LABELS.approve)
    expect(rendered).toContain(WEB_LABELS.deny)
    // Without a label the modal surfaces the gated action itself.
    ctl.setOverlay(null)
    ctl.requestApproval("download", { path: "sandbox://workspace/note.png" })
    const actionFrame = await frame((x) => x.includes("bridge:download"))
    expect(actionFrame).toContain("method=download")
    await ctl.decideApproval("approve")
    expect(fake.sent.filter((r) => r.method === "download")).toHaveLength(1)
  })
})

describe("auto mode read and cycle", () => {
  test("reads the persisted posture through device.mode and fails closed on junk", async () => {
    expect(readApprovalMode("auto")).toBe("auto")
    expect(readApprovalMode("trusted")).toBe("trusted")
    expect(readApprovalMode("something-else")).toBe("on-request")
    const { store, ctl, fake } = harness({ approvalMode: "auto" })
    expect(await ctl.loadApprovalMode()).toBe("auto")
    expect(store.get().approvalMode).toBe("auto")
    expect(fake.sent.some((r) => r.method === "device.mode" && !("mode" in (r.params ?? {})))).toBe(true)
  })

  test("cycles auto -> on-request -> trusted -> auto and persists every step", async () => {
    const { store, ctl, fake } = harness({ approvalMode: "auto" })
    expect(await ctl.loadApprovalMode()).toBe("auto")
    expect(await ctl.toggleApprovalMode()).toBe("on-request")
    expect(await ctl.toggleApprovalMode()).toBe("trusted")
    expect(await ctl.toggleApprovalMode()).toBe("auto")
    expect(store.get().approvalMode).toBe("auto")
    expect(fake.sent.filter((r) => r.method === "device.mode" && "mode" in (r.params ?? {})).map((r) => r.params.mode)).toEqual([
      "on-request",
      "trusted",
      "auto",
    ])
    expect(store.get().toasts.at(-1)?.text).toBe(WEB_LABELS.autoModeToast)
  })
})

describe("live message seq ordering", () => {
  test("out-of-order live events merge into strict seq order and duplicates collapse", () => {
    const { store, emit } = eventHarness()
    emit("message", { session_id: null, message: msg(13, "assistant", "latest") })
    emit("message", { session_id: null, message: msg(10, "user", "first") })
    emit("message", { session_id: null, message: msg(11, "assistant", "second") })
    emit("message", { session_id: null, message: msg(12, "user", "third") })
    emit("message", { session_id: null, message: msg(13, "assistant", "old text") })
    expect(store.get().messages.map((m) => m.seq)).toEqual([10, 11, 12, 13])
    // Same seq, second delivery: the newest event replaces the earlier one.
    expect(store.get().messages[3]?.text).toBe("old text")

    // A final message retires the draft for the same seq.
    emit("draft", { session_id: null, message: msg(14, "assistant", "partial", { final: false }) })
    expect(store.get().draft?.seq).toBe(14)
    emit("message", { session_id: null, message: msg(14, "assistant", "complete") })
    expect(store.get().draft).toBeNull()
    expect(store.get().messages.map((m) => m.seq)).toEqual([10, 11, 12, 13, 14])
  })

  test("a widget replacing a card id wins without leaving the older seq behind", () => {
    const rows = [
      msg(20, "assistant", "browser", { card: { id: "card-1", kind: "link", title: "t", subtitle: null, url: null, status: "open" }, widget: true }),
    ]
    const merged = mergeMessages(rows, [
      msg(21, "assistant", "browser", { card: { id: "card-1", kind: "link", title: "t", subtitle: null, url: "https://x", status: "done" }, widget: true }),
    ])
    expect(merged.map((m) => m.seq)).toEqual([21])
    expect(merged[0]?.card?.status).toBe("done")
  })

  test("messages for a non-active session never enter the transcript", () => {
    const { store, emit } = eventHarness()
    emit("message", { session_id: "s-lisbon", message: msg(30, "assistant", "wrong chat") })
    expect(store.get().messages).toEqual([])
    emit("message", { session_id: null, message: msg(31, "assistant", "this chat") })
    expect(store.get().messages.map((m) => m.seq)).toEqual([31])
  })
})

describe("transport close and reconnect", () => {
  test("closing the transport rejects in-flight calls, closes the bridge and enters fatal", async () => {
    const { store, bridge, fake, ctl } = harness({ delayMs: 30 })
    await ctl.boot()
    const pending = bridge.request("ping")
    fake.close()

    let err: unknown
    try {
      await pending
    } catch (e) {
      err = e
    }
    expect(err).toBeInstanceOf(BridgeError)
    expect((err as BridgeError).kind).toBe("bridge")
    expect(bridge.closed).toBe(true)
    expect(store.get().phase).toBe("fatal")

    let after: unknown
    try {
      await bridge.request("ping")
    } catch (e) {
      after = e
    }
    expect((after as BridgeError).kind).toBe("bridge")
  })

  test("connection events surface offline/online, and a fresh bridge reconnects the session", async () => {
    const first = harness()
    await first.ctl.boot()
    // emitEvent is delivered on the next tick, like a real bridge line.
    first.fake.emitEvent("connection", { state: "offline", detail: "link down" })
    await until(() => first.store.get().connection === "offline")
    expect(first.store.get().toasts.some((t) => t.text.includes("Lost the connection"))).toBe(true)
    first.fake.emitEvent("connection", { state: "online" })
    await until(() => first.store.get().connection === "online")
    expect(first.store.get().toasts.some((t) => t.text === "Back online")).toBe(true)

    const second = harness()
    await second.ctl.boot()
    expect(second.store.get().phase).toBe("ready")
    expect(second.store.get().connection).toBe("online")
    expect(second.store.get().messages.length).toBeGreaterThan(0)
    expect(second.fake.sent.some((r) => r.method === "connect")).toBe(true)
    expect(second.fake.sent.some((r) => r.method === "open")).toBe(true)
  })
})

describe("help rendering", () => {
  test("F1 help renders every key group, the version and no gateway calls", async () => {
    const { ctl, fake, frame } = await renderApp()
    ctl.setOverlay({ kind: "help" })
    const rendered = await frame((x) => x.includes("EVERYWHERE") && x.includes("0.0.0-test"))
    expect(rendered).toContain("Keys")
    expect(rendered).toContain("Ctrl+K")
    expect(rendered).toContain("Ctrl+G")
    expect(rendered).toContain("F1")
    expect(rendered).toContain("this help")
    expect(rendered).toContain("CHAT")
    expect(rendered).toContain("CHAT LIST")
    expect(fake.sent.some((r) => r.method === "raw")).toBe(false)

    ctl.setOverlay(null)
    await frame((x) => !x.includes("EVERYWHERE"))
  })
})

describe("bounded work (no unbounded polling or timers)", () => {
  test("reply polling stops at the budget, never spins, and leaves no polls running", async () => {
    const lines: ((l: string) => void)[] = []
    let polls = 0
    const transport: Transport = {
      send(line) {
        const req = JSON.parse(line)
        let result: any = {}
        if (req.method === "history") {
          if (req.params?.limit === 1) result = { messages: [] }
          else {
            polls++
            result = { messages: [] }
          }
        } else if (req.method === "send") result = { sent: true, baseline: 0 }
        setTimeout(() => {
          for (const cb of lines) cb(JSON.stringify({ id: req.id, result }))
        }, 0)
      },
      onLine(cb) {
        lines.push(cb)
      },
      onClose() {},
      close() {},
    }
    const store = new Store()
    const ctl = new Controller(new Bridge(transport), store)
    ;(ctl as any).replyPollInterval = 10
    ;(ctl as any).replyPollBudget = 150

    await ctl.send("no reply will arrive")
    await until(() => !store.get().awaiting, 2_000)
    // A tight loop would issue thousands of reads; a 10 ms / 150 ms budget must stay small.
    expect(polls).toBeGreaterThanOrEqual(1)
    expect(polls).toBeLessThan(40)
    const settled = polls
    await Bun.sleep(80)
    expect(polls).toBe(settled)
    expect(store.get().messages.some((m) => m.role === "assistant")).toBe(false)
  })

  test("toasts cap their visible state and schedule exactly one bounded cleanup timer each", async () => {
    const { store, ctl } = harness()
    const realSetTimeout = globalThis.setTimeout
    const realSetInterval = globalThis.setInterval
    let timeouts = 0
    let intervals = 0
    const delays: number[] = []
    ;(globalThis as any).setTimeout = function (this: unknown, ...args: any[]) {
      timeouts++
      delays.push(typeof args[1] === "number" ? args[1] : 0)
      return (realSetTimeout as any).apply(this, args)
    }
    ;(globalThis as any).setInterval = function (this: unknown, ...args: any[]) {
      intervals++
      return (realSetInterval as any).apply(this, args)
    }
    try {
      for (let i = 0; i < 12; i++) ctl.toast(`bounded-${i}`)
    } finally {
      ;(globalThis as any).setTimeout = realSetTimeout
      ;(globalThis as any).setInterval = realSetInterval
    }
    expect(timeouts).toBe(12)
    expect(intervals).toBe(0)
    expect(store.get().toasts).toHaveLength(4)
    expect(store.get().toasts.at(-1)?.text).toBe("bounded-11")
    expect(delays.every((d) => d >= 0 && d <= 6_000)).toBe(true)
  })
})
