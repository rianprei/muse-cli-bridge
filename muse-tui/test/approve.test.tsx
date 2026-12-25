import { afterEach, describe, expect, test } from "bun:test"
import { testRender } from "@opentui/react/test-utils"
import { App } from "../src/app"
import { ApproveModal, isMutatingMethod } from "../src/approve"
import { Bridge, type Transport } from "../src/bridge"
import { AppContext } from "../src/context"
import { Controller } from "../src/controller"
import { Store } from "../src/store"
import { WEB_LABELS } from "../src/web"
import { createFakeTransport } from "./fake"

let setup: Awaited<ReturnType<typeof testRender>> | null = null

afterEach(() => {
  setup?.renderer.destroy()
  setup = null
})

function framePoll() {
  const active = setup!
  return async (pred: (f: string) => boolean, ms = 3000) => {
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

function clickText(s: { mockMouse: { click: (x: number, y: number) => Promise<void> } }, frame: string, text: string) {
  const lines = frame.split("\n")
  const row = lines.findIndex((l) => l.includes(text))
  if (row < 0) throw new Error(`no line contains ${text}`)
  return s.mockMouse.click(lines[row]!.indexOf(text) + 1, row)
}

async function mountAppForConfirm() {
  const store = new Store()
  const fake = createFakeTransport({ streamMs: 1 })
  const ctl = new Controller(new Bridge(fake), store)
  ctl.onQuit = () => {}
  setup = await testRender(
    <AppContext.Provider value={{ ctl, store }}>
      <App />
    </AppContext.Provider>,
    { width: 140, height: 40, exitOnCtrlC: false },
  )
  ;(globalThis as any).IS_REACT_ACT_ENVIRONMENT = false
  await ctl.boot()
  return { store, ctl, fake, setup: setup!, frame: framePoll() }
}

describe("mutating method classification", () => {
  test("the four gated methods and a session delete are mutating", () => {
    for (const m of ["idea_exec", "task_run", "session_delete", "download"]) {
      expect(isMutatingMethod(m)).toBe(true)
    }
    expect(isMutatingMethod("session_op", { op: "delete" })).toBe(true)
    expect(isMutatingMethod("session_op", { op: "rename" })).toBe(false)
  })

  test("raw is always gated, even when the caller declares a safe verb", () => {
    expect(isMutatingMethod("raw")).toBe(true)
    expect(isMutatingMethod("raw", { method: "chat.history" })).toBe(true)
    expect(isMutatingMethod("raw", { method: "chat.history", http_method: "POST" })).toBe(true)
    // The server owns the route table: a caller-declared GET can still be a
    // mutating route, so the client must always ask before dispatching raw.
    expect(isMutatingMethod("raw", { method: "chat.history", http_method: "GET" })).toBe(true)
    expect(isMutatingMethod("raw", { method: "chat.history", verb: "HEAD" })).toBe(true)
  })

  test("read-only bridge methods are not gated", () => {
    for (const m of ["ping", "status", "unread", "replay", "event_log", "sessions", "send"]) {
      expect(isMutatingMethod(m)).toBe(false)
    }
  })
})

describe("ApproveModal component", () => {
  async function mount(onDecision: (d: string) => void) {
    setup = await testRender(<ApproveModal action="bridge:download" detail="method=download" onDecision={onDecision} />, {
      width: 80,
      height: 20,
      exitOnCtrlC: false,
    })
    ;(globalThis as any).IS_REACT_ACT_ENVIRONMENT = false
    return { setup: setup!, frame: framePoll() }
  }

  test("renders the action, the detail and the captured Portuguese labels", async () => {
    const decisions: string[] = []
    const { frame } = await mount((d) => decisions.push(d))
    const f = await frame((x) => x.includes(WEB_LABELS.approve) && x.includes(WEB_LABELS.deny))
    expect(f).toContain(WEB_LABELS.approvals)
    expect(f).toContain("bridge:download")
    expect(f).toContain("method=download")
  })

  test("Enter and y approve; n and Escape deny", async () => {
    for (const [key, expected] of [
      ["enter", "approve"],
      ["y", "approve"],
      ["n", "deny"],
      ["escape", "deny"],
    ] as const) {
      const decisions: string[] = []
      const { setup: s, frame } = await mount((d) => decisions.push(d))
      await frame((x) => x.includes(WEB_LABELS.approve))
      if (key === "enter") s.mockInput.pressEnter()
      else if (key === "escape") s.mockInput.pressEscape()
      else s.mockInput.pressKey(key)
      // ESC is a timeout-disambiguated escape sequence in the mock renderer.
      const start = Date.now()
      while (decisions.length === 0 && Date.now() - start < 1000) await Bun.sleep(5)
      expect({ key, decisions }).toEqual({ key, decisions: [expected] })
      setup?.renderer.destroy()
      setup = null
    }
  })

  test("the Aprovar and Negar buttons report their decision", async () => {
    const decisions: string[] = []
    const { setup: s, frame } = await mount((d) => decisions.push(d))
    const f = await frame((x) => x.includes(WEB_LABELS.approve) && x.includes(WEB_LABELS.deny))
    await clickText(s, f, WEB_LABELS.approve)
    expect(decisions).toEqual(["approve"])
    await clickText(s, f, WEB_LABELS.deny)
    expect(decisions).toEqual(["approve", "deny"])
  })
})

describe("approval gate in the app", () => {
  async function mount() {
    const store = new Store()
    const fake = createFakeTransport({ streamMs: 1 })
    const ctl = new Controller(new Bridge(fake), store)
    ctl.onQuit = () => {}
    setup = await testRender(
      <AppContext.Provider value={{ ctl, store }}>
        <App />
      </AppContext.Provider>,
      { width: 140, height: 40, exitOnCtrlC: false },
    )
    ;(globalThis as any).IS_REACT_ACT_ENVIRONMENT = false
    await ctl.boot()
    return { store, ctl, fake, setup: setup!, frame: framePoll() }
  }

  async function openDownloadModal(s: Awaited<ReturnType<typeof testRender>>, frame: ReturnType<typeof framePoll>) {
    await frame((x) => x.includes("Message your Muse"))
    s.mockInput.pressKey("k", { ctrl: true })
    await frame((x) => x.includes("Go anywhere"))
    await s.mockInput.typeText("download")
    await frame((x) => x.includes("download"))
    s.mockInput.pressEnter()
    // `download` has required params: the JSON overlay comes before the gate.
    await frame((x) => x.includes("Required: path"))
    await s.mockInput.typeText('{"path":"/tmp/report.txt"}')
    s.mockInput.pressEnter()
    return frame((x) => x.includes(WEB_LABELS.approvals) && x.includes("bridge:download"))
  }

  test("a mutating palette command opens the modal before any dispatch", async () => {
    const { fake, setup: s, frame } = await mount()
    await openDownloadModal(s, frame)
    expect(fake.sent.some((r) => r.method === "download")).toBe(false)
  })

  test("deny closes the modal without dispatching the mutating method", async () => {
    const { store, fake, setup: s, frame } = await mount()
    await openDownloadModal(s, frame)
    s.mockInput.pressKey("n")
    await frame(() => store.get().overlay === null)
    expect(fake.sent.some((r) => r.method === "download")).toBe(false)
    expect(store.get().activeTool).toBe("")
  })

  test("approve dispatches the mutating method through the bridge", async () => {
    const { store, fake, setup: s, frame } = await mount()
    await openDownloadModal(s, frame)
    s.mockInput.pressEnter()
    await frame(() => fake.sent.some((r) => r.method === "download"))
    expect(store.get().overlay).toBeNull()
    expect(store.get().activeTool).toBe("")
  })

  test("palette dispatch of raw opens the modal before bridge.call; deny is a no-op", async () => {
    const { store, fake, setup: s, frame } = await mount()
    await frame((x) => x.includes("Message your Muse"))
    s.mockInput.pressKey("k", { ctrl: true })
    await frame((x) => x.includes("Go anywhere"))
    await s.mockInput.typeText("raw")
    await frame((x) => x.includes("Go anywhere"))
    s.mockInput.pressEnter()
    await frame((x) => x.includes("Required: method"))
    await s.mockInput.typeText('{"method":"chat.history"}')
    s.mockInput.pressEnter()
    await frame((x) => x.includes(WEB_LABELS.approvals))
    expect(fake.sent.some((r) => r.method === "raw")).toBe(false)
    s.mockInput.pressKey("n")
    await frame(() => store.get().overlay === null)
    expect(fake.sent.some((r) => r.method === "raw")).toBe(false)
  })
})

describe("curated mutating actions use the same gate", () => {
  async function controller() {
    const fake = createFakeTransport({ streamMs: 1 })
    const store = new Store()
    const ctl = new Controller(new Bridge(fake), store)
    await ctl.boot()
    return { ctl, store, fake }
  }

  test("a file download does not dispatch until it is approved", async () => {
    const { ctl, store, fake } = await controller()
    ctl.download("sandbox://workspace/note.png")
    expect(store.get().overlay?.kind).toBe("approve")
    expect(fake.sent.some((r) => r.method === "download")).toBe(false)
    await ctl.decideApproval("deny")
    expect(fake.sent.some((r) => r.method === "download")).toBe(false)
  })

  test("idea execution does not dispatch until it is approved", async () => {
    const { ctl, store, fake } = await controller()
    ctl.runIdea("i1", "Picnic")
    expect(store.get().overlay?.kind).toBe("approve")
    expect(fake.sent.some((r) => r.method === "idea_exec")).toBe(false)
    await ctl.decideApproval("deny")
    expect(fake.sent.some((r) => r.method === "idea_exec")).toBe(false)
  })

  test("deleting a chat does not dispatch until it is approved", async () => {
    const { ctl, store, fake } = await controller()
    ctl.sessionOp("delete", "s-bread")
    expect(store.get().overlay?.kind).toBe("approve")
    expect(fake.sent.some((r) => r.method === "session_op")).toBe(false)
    await ctl.decideApproval("approve")
    await Bun.sleep(20)
    expect(fake.sent.some((r) => r.method === "session_op" && r.params.op === "delete")).toBe(true)
  })

  test("a raw call declared GET is gated by the dispatcher before any bridge call", async () => {
    const { ctl, store, fake } = await controller()
    ctl.dispatchMethod("raw", { method: "chat.history", http_method: "GET" })
    expect(store.get().overlay?.kind).toBe("approve")
    expect(fake.sent.some((r) => r.method === "raw")).toBe(false)
    await ctl.decideApproval("deny")
    expect(fake.sent.some((r) => r.method === "raw")).toBe(false)
  })

  test("curated actions show their stored label, not the generic bridge:method action", async () => {
    const { ctl, store } = await controller()
    ctl.download("sandbox://workspace/note.png")
    expect(store.get().overlay).toMatchObject({ kind: "approve", label: "Download this file?" })
    await ctl.decideApproval("deny")
    ctl.runIdea("i1", "Picnic")
    expect(store.get().overlay).toMatchObject({ kind: "approve", label: "Ask your Muse to do this?" })
    await ctl.decideApproval("deny")
    ctl.sessionOp("delete", "s-bread")
    expect(store.get().overlay).toMatchObject({ kind: "approve", label: "Delete this chat?" })
  })

  test("the modal renders the curated label instead of bridge:method", async () => {
    const { ctl, frame } = await mountAppForConfirm()
    await frame((x) => x.includes("Message your Muse"))
    ctl.download("sandbox://workspace/note.png")
    const f = await frame((x) => x.includes(WEB_LABELS.approvals) && x.includes("Download this file?"))
    expect(f).not.toContain("bridge:download")
  })

  test("deleting from the chat list skips the upstream Confirm", async () => {
    const { store, fake, setup: s, frame } = await mountAppForConfirm()
    await frame((x) => x.includes("Trip to Lisbon"))
    s.mockInput.pressTab()
    await frame(() => store.get().focus === "sidebar")
    s.mockInput.pressArrow("down")
    s.mockInput.pressKey("x")
    await frame((x) => x.includes(WEB_LABELS.approvals) && x.includes("Delete this chat?"))
    expect(store.get().overlay?.kind).toBe("approve")
    s.mockInput.pressEnter()
    await frame(() => fake.sent.some((r) => r.method === "session_op" && r.params.op === "delete"))
  })

  test("executing an idea skips the upstream Confirm", async () => {
    const { store, setup: s, frame } = await mountAppForConfirm()
    await frame((x) => x.includes("Message your Muse"))
    await s.mockInput.typeText("/ideas")
    s.mockInput.pressEnter()
    await frame((x) => x.includes("Plan a picnic"))
    s.mockInput.pressKey("x")
    await frame((x) => x.includes(WEB_LABELS.approvals) && x.includes("Ask your Muse to do this?"))
    expect(store.get().overlay?.kind).toBe("approve")
  })
})

describe("request-bound approval settling", () => {
  test("a pending bridge response is approved and retried with its bound id", async () => {
    const sent: any[] = []
    const lines: ((l: string) => void)[] = []
    let downloads = 0
    const transport: Transport = {
      send(line) {
        const req = JSON.parse(line)
        sent.push(req)
        setTimeout(() => {
          let result: any = {}
          if (req.method === "download") {
            downloads += 1
            result = downloads === 1 ? { status: "pending", approval_id: "apr-9", action: "bridge:download:abc" } : { rows: [] }
          } else if (req.method === "approve") {
            result = { approval_id: req.params.approval_id, status: "approved" }
          } else if (req.method === "connect") {
            result = { vm_id: "vm-x", chat: { session_id: null, title: "main chat" } }
          } else if (req.method === "open") {
            result = { chat: { session_id: null, title: "main chat" }, messages: [] }
          }
          for (const cb of lines) cb(JSON.stringify({ id: req.id, result }))
        }, 0)
      },
      onLine(cb) {
        lines.push(cb)
      },
      onClose() {},
      close() {},
    }
    const ctl = new Controller(new Bridge(transport), new Store())
    ctl.requestApproval("download", {})
    await ctl.decideApproval("approve")
    expect(sent.find((r) => r.method === "approve")?.params).toEqual({ approval_id: "apr-9", decision: "approve" })
    const retried = sent.filter((r) => r.method === "download")[1]
    expect(retried?.params.approval_id).toBe("apr-9")
  })
})
