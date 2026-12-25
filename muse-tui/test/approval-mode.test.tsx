// Wave 3: the TUI reads and toggles the persisted approval posture through
// the hidden local `device.mode` method. No subprocess and no gateway calls.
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
  const fake = createFakeTransport({
    streamMs: 1,
    deviceApprovals: [],
    workspaceRoots: ["/home/tester/alpha"],
    ...opts,
  })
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
  store.set({ rightPanelSection: "Configurações" })
  return { store, ctl, fake, frame: framePoll() }
}

function clickText(s: { mockMouse: { click: (x: number, y: number) => Promise<void> } }, frame: string, text: string) {
  const lines = frame.split("\n")
  const row = lines.findIndex((l) => l.includes(text))
  if (row < 0) throw new Error(`no line contains ${text}`)
  return s.mockMouse.click(lines[row]!.indexOf(text) + 1, row)
}

describe("approval mode integration", () => {
  test("reads device.mode on boot and reuses the status-bar indicator", async () => {
    const { fake, frame } = await mount({ approvalMode: "trusted" })
    const rendered = await frame((x) => x.includes("· trusted"))
    expect(rendered).toContain("trusted")
    expect(fake.sent.some((r) => r.method === "device.mode" && !("mode" in (r.params ?? {})))).toBe(true)
  })

  test("Configurações toggle calls device.mode with the next mode", async () => {
    const { fake, frame, store, ctl } = await mount()
    const rendered = await frame((x) => x.includes(WEB_LABELS.toggleApprovalMode))
    await clickText(setup!, rendered, WEB_LABELS.toggleApprovalMode)
    await frame(() => fake.sent.some((r) => r.method === "device.mode" && r.params?.mode === "trusted"))
    expect(store.get().approvalMode).toBe("trusted")
    expect(ctl.s.approvalMode).toBe("trusted")
    expect(store.get().toasts[0]?.text).toBe(WEB_LABELS.trustedModeToast)
    // The toast explains that only in-workspace actions are auto-approved.
    expect(WEB_LABELS.trustedModeToast).toContain("workspace")
    expect(WEB_LABELS.trustedModeToast).toContain("aprovadas automaticamente")
    const withMode = await frame((x) => x.includes("· trusted"))
    expect(withMode).toContain("trusted")
  })

  test("toggling from trusted advances to auto", async () => {
    const { fake, frame, store } = await mount({ approvalMode: "trusted" })
    const rendered = await frame((x) => x.includes(WEB_LABELS.toggleApprovalMode))
    await clickText(setup!, rendered, WEB_LABELS.toggleApprovalMode)
    await frame(() => fake.sent.some((r) => r.method === "device.mode" && r.params?.mode === "auto"))
    expect(store.get().approvalMode).toBe("auto")
    expect(store.get().toasts[0]?.text).toBe(WEB_LABELS.autoModeToast)
    const withMode = await frame((x) => x.includes("· auto"))
    expect(withMode).toContain("auto")
  })
})

test("the TUI reads and cycles the explicit auto mode", async () => {
  const { store, ctl, fake } = await mount({ approvalMode: "auto" })
  expect(store.get().approvalMode).toBe("auto")
  const next = await ctl.toggleApprovalMode()
  expect(next).toBe("on-request")
  expect(fake.sent.filter((r) => r.method === "device.mode").at(-1)?.params.mode).toBe("on-request")
  await ctl.toggleApprovalMode()
  expect(await ctl.toggleApprovalMode()).toBe("auto")
})
