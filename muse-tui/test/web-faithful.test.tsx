import { afterEach, describe, expect, test } from "bun:test"
import { testRender } from "@opentui/react/test-utils"
import { App } from "../src/app"
import { Bridge } from "../src/bridge"
import { AppContext } from "../src/context"
import { Controller } from "../src/controller"
import { Store } from "../src/store"
import { darkTheme, lightTheme, setTheme, theme } from "../src/theme"
import { createFakeTransport } from "./fake"

let setup: Awaited<ReturnType<typeof testRender>> | null = null

afterEach(() => {
  setup?.renderer.destroy()
  setup = null
  setTheme("dark")
})

async function mount(width = 140, height = 40) {
  const store = new Store()
  const fake = createFakeTransport({ streamMs: 2 })
  const ctl = new Controller(new Bridge(fake), store)
  ctl.onQuit = () => {}
  setup = await testRender(
    <AppContext.Provider value={{ ctl, store }}>
      <App />
    </AppContext.Provider>,
    { width, height, exitOnCtrlC: false },
  )
  ;(globalThis as any).IS_REACT_ACT_ENVIRONMENT = false
  await ctl.boot()
  const frame = async (pred: (f: string) => boolean, ms = 3000) => {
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
  return { store, ctl, setup: setup!, frame }
}

function columnOf(frame: string, needle: string): number {
  const line = frame.split("\n").find((l) => l.includes(needle))
  if (!line) throw new Error(`no line contains ${needle}`)
  return line.indexOf(needle)
}

describe("web-faithful navigation", () => {
  test("sidebar shows the captured Portuguese navigation labels", async () => {
    const { frame } = await mount()
    const f = await frame((x) => x.includes("Conversa"))
    for (const label of ["Conversa", "Pesquisar", "Criar um espaço", "Atividade", "Aprovações", "Identidade", "Configurações"]) {
      expect(f).toContain(label)
    }
  })

  test("sidebar history is grouped by date, including Ontem", async () => {
    const { frame } = await mount()
    const f = await frame((x) => x.includes("Ontem") && x.includes("Trip to Lisbon"))
    expect(f).toContain("Hoje")
    expect(f).toContain("Ontem")
    expect(f).toContain("Sourdough lab")
  })

  test("main chat and right panel keep the web three-column topology", async () => {
    const { frame } = await mount()
    const f = await frame((x) => x.includes("Fechar painel") && x.includes("Message your Muse"))
    for (const label of ["Atividade", "Aprovações", "Identidade", "Fechar painel"]) expect(f).toContain(label)
    const sidebarCol = columnOf(f, "Criar um espaço")
    const mainCol = columnOf(f, "Message your Muse")
    const rightCol = columnOf(f, "Fechar painel")
    expect(sidebarCol).toBeLessThan(mainCol)
    expect(mainCol).toBeLessThan(rightCol)
  })

  test("header and composer expose Ligar and Anexar arquivo", async () => {
    const { frame } = await mount()
    const f = await frame((x) => x.includes("Ligar") && x.includes("Anexar arquivo"))
    expect(f).toContain("Ligar")
    expect(f).toContain("Anexar arquivo")
  })

  test("captured account actions are rendered, not just defined", async () => {
    const { frame } = await mount()
    const f = await frame((x) => x.includes("Baixar o app Muse"))
    for (const label of [
      "Baixar o app Muse",
      "Voltar à conversa principal",
      "Opções de avatar",
    ]) {
      expect(f).toContain(label)
    }
  })

  test("the light/dark toggle swaps the live palette and the header label", async () => {
    const { ctl, frame } = await mount()
    const dark = await frame((x) => x.includes("tema: escuro"))
    expect(dark).toContain("tema: escuro")
    expect(theme.bg).toBe(darkTheme.bg)

    ctl.toggleTheme()
    const light = await frame((x) => x.includes("tema: claro"))
    expect(light).toContain("tema: claro")
    expect(theme.bg).toBe(lightTheme.bg)

    ctl.toggleTheme()
    await frame((x) => x.includes("tema: escuro"))
    expect(theme.bg).toBe(darkTheme.bg)
  })
})
