// Wave 2: the Configurações panel manages the headless daemon's workspace
// roots through three hidden local bridge methods. No subprocess or network.
import { afterEach, describe, expect, test } from "bun:test"
import { testRender } from "@opentui/react/test-utils"
import { App } from "../src/app"
import { Bridge } from "../src/bridge"
import { AppContext } from "../src/context"
import { Controller } from "../src/controller"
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
  const fake = createFakeTransport({
    streamMs: 1,
    deviceApprovals: [],
    workspaceRoots: ["/home/tester/alpha", "/home/tester/beta"],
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
  return { store, ctl, fake, frame: framePoll(), setup }
}

function clickText(s: { mockMouse: { click: (x: number, y: number) => Promise<void> } }, frame: string, text: string) {
  const lines = frame.split("\n")
  const row = lines.findIndex((l) => l.includes(text))
  if (row < 0) throw new Error(`no line contains ${text}`)
  return s.mockMouse.click(lines[row]!.indexOf(text) + 1, row)
}

describe("TUI workspace roots integration", () => {
  test("Configurações renders the current roots through device.workspaces", async () => {
    const { fake, frame } = await mount()
    const rendered = await frame(
      (x) => x.includes("/home/tester/alpha") && x.includes("/home/tester/beta") && x.includes("Adicionar workspace"),
    )
    expect(rendered).toContain("Diretórios permitidos")
    expect(fake.sent.some((r) => r.method === "device.workspaces")).toBe(true)
  })

  test("add calls device.workspaces.add with the exact typed path", async () => {
    const { fake, frame, setup: s } = await mount()
    const rendered = await frame((x) => x.includes("Adicionar workspace"))
    await clickText(s!, rendered, "Adicionar workspace")
    await frame((x) => x.includes("local directory"))
    s!.mockInput.typeText("/home/tester/new-project")
    s!.mockInput.pressEnter()
    await frame((x) => x.includes("/home/tester/new-project"))
    const call = fake.sent.find((r) => r.method === "device.workspaces.add")
    expect(call?.params).toEqual({ path: "/home/tester/new-project" })
  })

  test("remove calls device.workspaces.remove for the clicked root", async () => {
    const { fake, frame, setup: s } = await mount()
    const rendered = await frame(
      (x) => x.includes("/home/tester/alpha") && x.includes("Remover"),
    )
    const line = rendered.split("\n").find((l) => l.includes("/home/tester/alpha"))!
    const row = rendered.split("\n").indexOf(line)
    await s!.mockMouse.click(line.indexOf("Remover") + 1, row)
    await frame(() => fake.sent.some((r) => r.method === "device.workspaces.remove"))
    const call = fake.sent.find((r) => r.method === "device.workspaces.remove")
    expect(call?.params).toEqual({ path: "/home/tester/alpha" })
    await frame((x) => !x.includes("/home/tester/alpha"))
  })

  test("an invalid path shows the fixed error and leaves the roots untouched", async () => {
    const { fake, frame, setup: s, store } = await mount()
    const rendered = await frame((x) => x.includes("Adicionar workspace"))
    await clickText(s!, rendered, "Adicionar workspace")
    await frame((x) => x.includes("local directory"))
    s!.mockInput.typeText("/home/tester/missing")
    s!.mockInput.pressEnter()
    const errored = await frame((x) => x.includes("invalid workspace path"))
    expect(errored).toContain("invalid workspace path")
    expect(store.get().workspaces).toEqual(["/home/tester/alpha", "/home/tester/beta"])
    expect(fake.sent.some((r) => r.method === "device.workspaces.add")).toBe(true)
    // The input stays open with the fixed error; the rejected value is never
    // committed to the store, so the roots list is unchanged.
    expect(store.get().workspaces).toEqual(["/home/tester/alpha", "/home/tester/beta"])
  })

  test("the status bar shows the workspace count", async () => {
    const { frame } = await mount()
    const rendered = await frame((x) => x.includes("2 workspaces"))
    expect(rendered).toContain("2 workspaces")
  })
})
