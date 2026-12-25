// Offline keyboard audit: global chords must not be swallowed as modal
// confirmations, dismissing an approval must record a denial, and every
// mouse-only posture switch needs a keyboard route.
import { afterEach, describe, expect, test } from "bun:test"
import { testRender } from "@opentui/react/test-utils"
import { App } from "../src/app"
import { Bridge } from "../src/bridge"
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

type Opts = {
  copy?: (text: string) => Promise<{ ok: boolean; via: string }>
  kittyKeyboard?: boolean
  approvalMode?: string
  pending?: { approval_id: string; action: string; detail: string }[]
}

async function mount(opts: Opts = {}) {
  const { copy, kittyKeyboard, approvalMode, pending = [], ...fakeOpts } = opts
  const store = new Store()
  const fake = createFakeTransport({ streamMs: 1, deviceApprovals: pending, ...fakeOpts, ...(approvalMode ? { approvalMode } : {}) })
  const ctl = new Controller(new Bridge(fake), store, copy)
  let quit = false
  ctl.onQuit = () => (quit = true)
  setup = await testRender(<AppContext.Provider value={{ ctl, store }}><App /></AppContext.Provider>, {
    width: 140,
    height: 60,
    exitOnCtrlC: false,
    kittyKeyboard,
  })
  ;(globalThis as any).IS_REACT_ACT_ENVIRONMENT = false
  await ctl.boot()
  const frame = async (pred: (f: string) => boolean, ms = 4000) => {
    const start = Date.now()
    let last = ""
    while (Date.now() - start < ms) {
      await setup!.renderOnce()
      last = setup!.captureCharFrame()
      if (pred(last)) return last
      await Bun.sleep(10)
    }
    throw new Error(`frame never matched:\n${last}`)
  }
  return { store, ctl, fake, setup: setup!, frame, quit: () => quit }
}

function clickText(text: string, f: string) {
  const lines = f.split("\n")
  const row = lines.findIndex((l) => l.includes(text))
  if (row < 0) throw new Error(`no line contains ${text}`)
  return setup!.mockMouse.click(lines[row]!.indexOf(text) + 1, row)
}

describe("modal safety: chords are not confirmations", () => {
  test("Ctrl+Y copies while an approval is open and never dispatches the mutation", async () => {
    const copied: string[] = []
    const { ctl, store, fake, frame } = await mount({ copy: async (t) => (copied.push(t), { ok: true, via: "osc52" }) })
    await frame((x) => x.includes("Message your Muse"))
    ctl.download("sandbox://workspace/note.png")
    await frame((x) => x.includes("Download this file?"))
    setup!.mockInput.pressKey("y", { ctrl: true })
    await frame((x) => x.includes("Copied to clipboard"))
    expect(copied.length).toBe(1)
    expect(store.get().overlay?.kind).toBe("approve")
    expect(fake.sent.some((r) => r.method === "download")).toBe(false)
  })

  test("Ctrl+Y does not confirm a destructive Confirm modal", async () => {
    const copied: string[] = []
    const { fake, store, frame } = await mount({ copy: async (t) => (copied.push(t), { ok: true, via: "osc52" }) })
    await frame((x) => x.includes("Trip to Lisbon"))
    setup!.mockInput.pressTab()
    await frame(() => store.get().focus === "sidebar")
    setup!.mockInput.pressArrow("down")
    setup!.mockInput.pressKey("a")
    await frame((x) => x.includes("Archive this chat?"))
    setup!.mockInput.pressKey("y", { ctrl: true })
    await frame((x) => x.includes("Copied to clipboard"))
    expect(copied.length).toBe(1)
    expect(store.get().overlay?.kind).toBe("confirm")
    expect(fake.sent.some((r) => r.method === "session_op" && r.params.op === "archive")).toBe(false)
    setup!.mockInput.pressKey("n")
    await frame(() => store.get().overlay === null)
  })

  test("a bare y or Escape still approves/denies; the mouse buttons still work", async () => {
    const { ctl, store, fake, frame } = await mount()
    await frame((x) => x.includes("Message your Muse"))

    ctl.download("sandbox://workspace/one.png")
    await frame((x) => x.includes("Download this file?"))
    await clickText(WEB_LABELS.deny, await frame((x) => x.includes(WEB_LABELS.deny)))
    await frame(() => store.get().overlay === null)
    expect(fake.sent.some((r) => r.method === "download")).toBe(false)

    ctl.download("sandbox://workspace/two.png")
    await frame((x) => x.includes("Download this file?"))
    setup!.mockInput.pressKey("y")
    await frame(() => fake.sent.some((r) => r.method === "download"))
    expect(store.get().overlay).toBeNull()

    ctl.download("sandbox://workspace/three.png")
    await frame((x) => x.includes("Download this file?"))
    setup!.mockInput.pressEscape()
    await frame(() => store.get().overlay === null)
    expect(fake.sent.filter((r) => r.method === "download").length).toBe(1)
    expect(store.get().activeTool).toBe("")
  })

  test("Ctrl+C on an approval denies instead of dropping the request", async () => {
    const { ctl, store, fake, frame } = await mount()
    await frame((x) => x.includes("Message your Muse"))
    ctl.download("sandbox://workspace/note.png")
    await frame((x) => x.includes("Download this file?"))
    setup!.mockInput.pressCtrlC()
    await frame(() => store.get().overlay === null)
    expect(fake.sent.some((r) => r.method === "download")).toBe(false)
    expect(store.get().activeTool).toBe("")
  })

  test("Ctrl+C keeps clear-then-quit with no modal", async () => {
    const { setup: s, frame, quit } = await mount()
    await frame((x) => x.includes("Message your Muse"))
    await s.mockInput.typeText("half a thought")
    await frame((x) => x.includes("half a thought"))
    s.mockInput.pressCtrlC()
    await frame((x) => !x.includes("half a thought"))
    expect(quit()).toBe(false)
    s.mockInput.pressCtrlC()
    expect(quit()).toBe(true)
  })
})

describe("preserved device chords", () => {
  test("Ctrl+G approves and Ctrl+Shift+G denies the next device request", async () => {
    const { fake, frame } = await mount({
      kittyKeyboard: true,
      pending: [
        { approval_id: "apr-a", action: "device.code.write", detail: "write one.py" },
        { approval_id: "apr-b", action: "device.system.run", detail: "run two.sh" },
      ],
    })
    await frame((x) => x.includes("Message your Muse"))
    setup!.mockInput.pressKey("g", { ctrl: true })
    await frame(() => fake.sent.some((r) => r.method === "device_approve" && r.params.approval_id === "apr-a"))
    expect(fake.sent.find((r) => r.method === "device_approve")?.params.decision).toBe("approve")

    setup!.mockInput.pressKey("g", { ctrl: true, shift: true })
    await frame(() => fake.sent.some((r) => r.method === "device_approve" && r.params.approval_id === "apr-b"))
    expect(fake.sent.find((r) => r.method === "device_approve" && r.params.approval_id === "apr-b")?.params.decision).toBe("deny")
  })
})

describe("focus routing and help", () => {
  test("? opens help from the chat list and / still opens the palette", async () => {
    const { store, frame } = await mount()
    await frame((x) => x.includes("Message your Muse"))
    setup!.mockInput.pressTab()
    await frame(() => store.get().focus === "sidebar")
    setup!.mockInput.pressKey("?")
    await frame((x) => x.includes("APPROVALS"))
    expect(store.get().overlay?.kind).toBe("help")
    setup!.mockInput.pressEscape()
    await frame(() => store.get().overlay === null)
    setup!.mockInput.pressKey("/")
    await frame((x) => x.includes("Go anywhere"))
    expect(store.get().overlay?.kind).toBe("palette")
  })

  test("Ctrl+Shift+A cycles on-request -> trusted -> auto without the mouse", async () => {
    const { fake, store, frame } = await mount({ kittyKeyboard: true })
    await frame((x) => x.includes("Message your Muse"))
    expect(store.get().approvalMode).toBe("on-request")
    for (const expected of ["trusted", "auto", "on-request"] as const) {
      setup!.mockInput.pressKey("a", { ctrl: true, shift: true })
      await frame(() => store.get().approvalMode === expected)
      expect(fake.sent.some((r) => r.method === "device.mode" && r.params.mode === expected)).toBe(true)
    }
  })

  test("help documents auto mode and the full shortcut set", async () => {
    const { store, frame } = await mount()
    await frame((x) => x.includes("Message your Muse"))
    setup!.mockInput.pressKey("F1")
    const f = await frame((x) => x.includes("APPROVALS") && x.includes("CHAT LIST"))
    expect(store.get().overlay?.kind).toBe("help")
    expect(f).toContain("Ctrl+Shift+A")
    expect(f).toContain("Ctrl+P")
    expect(f).toContain("Ctrl+Q")
    expect(f).toContain("command palette: bridge methods")
    expect(f).toContain("on-request")
    expect(f).toContain("device commands run without asking")
  })

  test("the go-to palette keeps the typed filter in its input", async () => {
    const { store, frame } = await mount()
    await frame((x) => x.includes("Message your Muse"))
    setup!.mockInput.pressKey("p", { ctrl: true })
    await frame((x) => x.includes("Go anywhere"))
    await setup!.mockInput.typeText("zzz")
    const f = await frame((x) => x.includes("Nothing matches"))
    expect(f).toContain("zzz")
    expect(store.get().overlay?.kind).toBe("go")
  })
})
