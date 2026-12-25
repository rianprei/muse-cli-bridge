// Offline integration: the bridge child registers a real pending device
// approval, and the TUI grants/denies it through the hidden bridge methods.
// No subprocess, no network — only the in-memory transport stand-in.
import { afterEach, describe, expect, test } from "bun:test"
import { testRender } from "@opentui/react/test-utils"
import { App } from "../src/app"
import { Bridge } from "../src/bridge"
import { AppContext } from "../src/context"
import { Controller } from "../src/controller"
import type { DeviceApproval } from "../src/protocol"
import { Store } from "../src/store"
import { createFakeTransport } from "./fake"

let setup: Awaited<ReturnType<typeof testRender>> | null = null
afterEach(() => {
  setup?.renderer.destroy()
  setup = null
})

function framePoll() {
  const active = setup!
  return async (pred: (f: string) => boolean, ms = 4000) => {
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

async function mount(opts: Parameters<typeof createFakeTransport>[0] = {}) {
  const store = new Store()
  const fake = createFakeTransport({ streamMs: 1, deviceApprovals: [], ...opts })
  const ctl = new Controller(new Bridge(fake), store)
  ctl.onQuit = () => {}
  setup = await testRender(
    <AppContext.Provider value={{ ctl, store }}>
      <App />
    </AppContext.Provider>,
    { width: 150, height: 48, exitOnCtrlC: false },
  )
  ;(globalThis as any).IS_REACT_ACT_ENVIRONMENT = false
  await ctl.boot()
  store.set({ rightPanelSection: "Aprovações" })
  return { store, ctl, fake, frame: framePoll() }
}

function clickText(s: { mockMouse: { click: (x: number, y: number) => Promise<void> } }, frame: string, text: string) {
  const lines = frame.split("\n")
  const row = lines.findIndex((l) => l.includes(text))
  if (row < 0) throw new Error(`no line contains ${text}`)
  return s.mockMouse.click(lines[row]!.indexOf(text) + 1, row)
}

describe("TUI device approval integration", () => {
  test("a pending approval registered by the bridge is rendered and granted", async () => {
    const { fake, frame } = await mount()
    const pending: DeviceApproval = {
      approval_id: "apr-42",
      action: "device.code.write",
      detail: "write src/main.py (42 bytes)",
    }
    // Simulate the daemon's workflow receiving a local tool request.
    fake.addDeviceApproval(pending)

    const rendered = await frame((x) => x.includes("write src/main.py") && x.includes("Aprovar"))
    expect(rendered).toContain("apr-42")
    expect(fake.sent.some((r) => r.method === "device_approvals")).toBe(true)

    await clickText(setup!, rendered, "Aprovar")
    await frame(() => fake.sent.some((r) => r.method === "device_approve"))
    const call = fake.sent.find((r) => r.method === "device_approve")
    expect(call?.params.approval_id).toBe("apr-42")
    expect(call?.params.decision).toBe("approve")
    // The panel refreshes and no longer shows the decided approval.
    await frame((x) => !x.includes("write src/main.py"))
  })

  test("denial is bound to the exact pending id", async () => {
    const { fake, frame } = await mount()
    fake.addDeviceApproval({
      approval_id: "apr-77",
      action: "device.system.run",
      detail: "shell command in /tmp: rm build",
    })
    const rendered = await frame((x) => x.includes("rm build") && x.includes("Negar"))
    await clickText(setup!, rendered, "Negar")
    await frame(() => fake.sent.some((r) => r.method === "device_approve"))
    const call = fake.sent.find((r) => r.method === "device_approve")
    expect(call?.params.approval_id).toBe("apr-77")
    expect(call?.params.decision).toBe("deny")
  })

  test("the status bar reads the embedded device link state", async () => {
    const { fake, frame } = await mount({ deviceOnline: true })
    const online = await frame((x) => x.includes("device online"))
    expect(online).toContain("online")
    expect(fake.sent.some((r) => r.method === "device_status")).toBe(true)
  })
})

describe("device approval surfacing", () => {
  test("a device.approval event opens the approvals panel and a single decision grants it", async () => {
    const { fake, ctl, store, frame } = await mount()
    store.set({ rightPanelOpen: false, rightPanelSection: "Atividade" })
    fake.addDeviceApproval({
      approval_id: "apr-9",
      action: "device.system.run",
      detail: "shell command in .: curl -L -o /tmp/file.zip https://example.com/file.zip",
    })
    fake.emitEvent("device.approval", {
      approval_id: "apr-9",
      action: "device.system.run",
      detail: "shell command in .: curl -L -o /tmp/file.zip https://example.com/file.zip",
    })
    await frame(() => store.get().rightPanelOpen && store.get().rightPanelSection === "Aprovações")
    await frame((x) => x.includes("Approval needed"))
    await ctl.decideNextDeviceApproval("approve")
    const call = fake.sent.find((r) => r.method === "device_approve")
    expect(call?.params.approval_id).toBe("apr-9")
    expect(call?.params.decision).toBe("approve")
  })
})
