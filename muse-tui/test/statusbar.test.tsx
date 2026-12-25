import { afterEach, describe, expect, test } from "bun:test"
import { testRender } from "@opentui/react/test-utils"
import { App } from "../src/app"
import { Bridge } from "../src/bridge"
import { AppContext } from "../src/context"
import { Controller } from "../src/controller"
import { shortVmId, StatusBar } from "../src/statusbar"
import { Store } from "../src/store"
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

describe("status bar helpers", () => {
  test("shortVmId keeps short ids and truncates long device ids", () => {
    expect(shortVmId("vm-test")).toBe("vm-test")
    expect(shortVmId("vm-abcdef123456")).toBe("vm-abcde")
    expect(shortVmId("")).toBe("")
  })
})

describe("StatusBar component", () => {
  test("renders connection, short VM id, unread, approval mode and active tool", async () => {
    setup = await testRender(
      <box width={140}>
        <StatusBar width={140} connection="online" vmId="vm-abcdef123456" unread={3} activeTool="download" />
      </box>,
      { width: 140, height: 10, exitOnCtrlC: false },
    )
    ;(globalThis as any).IS_REACT_ACT_ENVIRONMENT = false
    const f = await framePoll()((x) => x.includes("on-request"))
    for (const label of ["online", "vm-abcde", "3 unread", "on-request", "tool: download"]) {
      expect(f).toContain(label)
    }
  })

  test("omits the tool field when no tool is active and shows a non-online state", async () => {
    setup = await testRender(
      <box width={140}>
        <StatusBar width={140} connection="offline" vmId="vm-test" unread={0} />
      </box>,
      { width: 140, height: 10, exitOnCtrlC: false },
    )
    ;(globalThis as any).IS_REACT_ACT_ENVIRONMENT = false
    const f = await framePoll()((x) => x.includes("offline"))
    expect(f).toContain("vm-test")
    expect(f).toContain("0 unread")
    expect(f).toContain("on-request")
    expect(f).not.toContain("tool:")
    expect(f).not.toContain("online")
  })
})

describe("status bar in the app", () => {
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
    return { store, ctl, fake, frame: framePoll() }
  }

  test("reads status and unread through the bridge and shows the captured mode", async () => {
    const { fake, frame } = await mount()
    const f = await frame((x) => x.includes("on-request") && x.includes("2 unread"))
    expect(f).toContain("online")
    expect(f).toContain("vm-test")
    expect(fake.sent.some((r) => r.method === "status")).toBe(true)
    expect(fake.sent.some((r) => r.method === "unread")).toBe(true)
  })

  test("reflects the active tool from the store when an approval is requested", async () => {
    const { store, frame } = await mount()
    await frame((x) => x.includes("on-request"))
    store.set({ activeTool: "idea_exec" })
    const f = await frame((x) => x.includes("tool: idea_exec"))
    expect(f).toContain("vm-test")
  })

  test("renders loaded falsy status values instead of stale store values", async () => {
    const store = new Store()
    const fake = createFakeTransport({
      streamMs: 1,
      statusResult: { vm_id: "", unread: { total: 0 } },
      unreadResult: { total: 0 },
    })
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
    const frame = framePoll()
    const f = await frame((x) => x.includes("on-request") && x.includes("0 unread"))
    expect(f).not.toContain("vm-test")
    // Once the bridge has answered, a stale store value must not win again.
    store.set({ vmId: "vm-stale", unread: 7 })
    const f2 = await frame((x) => x.includes("on-request"))
    expect(f2).toContain("0 unread")
    expect(f2).not.toContain("7 unread")
    expect(f2).not.toContain("vm-stale")
  })
})
