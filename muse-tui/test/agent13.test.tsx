// Rendering/UX regressions for the transcript and composer. Offline only:
// in-memory transport, no subprocess, no network, no clipboard side effects.
import { afterEach, describe, expect, test } from "bun:test"
import { testRender } from "@opentui/react/test-utils"
import { MouseButtons, type MouseButton } from "@opentui/core/testing"
import type { ScrollBoxRenderable } from "@opentui/core"
import type { Message } from "../src/protocol"
import { Store } from "../src/store"
import { AppContext } from "../src/context"
import { Bridge } from "../src/bridge"
import { Controller } from "../src/controller"
import { Composer, type ComposerHandle } from "../src/components/Composer"
import { buildRows, Transcript } from "../src/components/Transcript"
import { createFakeTransport } from "./fake"

let setup: Awaited<ReturnType<typeof testRender>> | null = null
afterEach(() => {
  setup?.renderer.destroy()
  setup = null
})

const at = 1_700_000_000_000
function msg(seq: number, role: "user" | "assistant", text: string, extra: Partial<Message> = {}): Message {
  return { seq, id: `${role}-${seq}`, role, text, at_ms: at + seq, final: true, push: false, files: [], ...extra }
}

async function mount(node: React.ReactNode, width = 120, height = 30) {
  const store = new Store()
  const fake = createFakeTransport({ streamMs: 2 })
  const copied: string[] = []
  const ctl = new Controller(new Bridge(fake), store, async (text) => {
    copied.push(text)
    return { ok: true, via: "osc52" }
  })
  ctl.onQuit = () => {}
  setup = await testRender(
    <AppContext.Provider value={{ ctl, store }}>{node}</AppContext.Provider>,
    { width, height, exitOnCtrlC: false, kittyKeyboard: true },
  )
  ;(globalThis as any).IS_REACT_ACT_ENVIRONMENT = false
  const frame = async (pred: (f: string) => boolean, ms = 2000) => {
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
  return { store, ctl, fake, copied, frame, s: setup! }
}

function clickText(s: Awaited<ReturnType<typeof testRender>>, frame: string, text: string, button?: MouseButton) {
  const lines = frame.split("\n")
  const row = lines.findIndex((l) => l.includes(text))
  if (row < 0) throw new Error(`no line contains ${text}`)
  return s.mockMouse.click(lines[row]!.indexOf(text) + 1, row, button)
}

describe("transcript rows", () => {
  test("a replayed seq paints one row, newest copy wins", () => {
    const rows = buildRows(
      [msg(1, "user", "first"), msg(2, "assistant", "old"), msg(2, "assistant", "new"), msg(3, "user", "last")],
      [],
    )
    const msgs = rows.filter((r) => r.kind === "msg")
    expect(msgs.map((r) => (r.kind === "msg" ? r.m.text : ""))).toEqual(["first", "new", "last"])
    expect(new Set(rows.map((r) => r.key)).size).toBe(rows.length)
  })

  test("a superseded card id keeps only the latest widget", () => {
    const card = { id: "w1", kind: "browser_task", title: "t", subtitle: null, url: null, status: null }
    const rows = buildRows(
      [msg(1, "assistant", "reply"), msg(2, "assistant", "", { widget: true, card }), msg(5, "assistant", "", { widget: true, card: { ...card, status: "completed" } })],
      [],
    )
    const widgets = rows.filter((r) => r.kind === "msg" && r.m.widget)
    expect(widgets.length).toBe(1)
    expect((widgets[0] as any).m.card.status).toBe("completed")
  })

  test("a send bubble retires when its echo lands, including attached sends", () => {
    const pending = [
      { key: "p1", text: "hello", at_ms: at },
      { key: "p2", text: "with file", at_ms: at },
    ]
    const messages = [
      msg(1, "user", "hello"),
      msg(2, "user", "with file\n\n[local attachments: /tmp/a.txt]"),
    ]
    const rows = buildRows(messages, pending)
    expect(rows.filter((r) => r.kind === "pending")).toEqual([])
  })

  test("two identical sends pair with two echoes instead of retiring together", () => {
    const pending = [
      { key: "p1", text: "same", at_ms: at },
      { key: "p2", text: "same", at_ms: at },
    ]
    expect(buildRows([msg(1, "user", "same")], pending).filter((r) => r.kind === "pending").length).toBe(1)
    expect(buildRows([msg(1, "user", "same"), msg(2, "user", "same")], pending).filter((r) => r.kind === "pending").length).toBe(0)
  })

  test("an empty pending bubble never renders", () => {
    const rows = buildRows([], [{ key: "p", text: "  ", at_ms: at }])
    expect(rows.length).toBe(0)
  })
})

describe("live reply follows the bottom without yanking a reader", () => {
  test("a new reply is followed at the bottom and ignored while scrolled up", async () => {
    const ref: { current: ScrollBoxRenderable | null } = { current: null }
    const { store, s } = await mount(<Transcript ref={ref} />, 80, 12)
    const settle = async () => {
      for (let i = 0; i < 8; i++) {
        await s.renderOnce()
        await Bun.sleep(15)
      }
    }
    const many = Array.from({ length: 12 }, (_, i) => msg(i + 1, i % 2 ? "assistant" : "user", `line ${i + 1}`))
    store.set({ messages: many })
    await settle()
    const sb = ref.current!
    expect(sb.scrollHeight).toBeGreaterThan(sb.viewport.height)
    // Opening a chat with history lands on its newest messages.
    expect(sb.scrollTop).toBeGreaterThan(0)

    // Reader scrolled up: a new reply must not drag them back down.
    sb.scrollTop = 0
    await settle()
    store.set({ messages: [...many, msg(90, "assistant", "reply while reading")] })
    await settle()
    expect(ref.current!.scrollTop).toBe(0)

    // At the bottom: the same kind of update follows the live tail.
    sb.scrollTop = sb.scrollHeight
    await settle()
    store.set({ messages: [...many, msg(90, "assistant", "reply while reading"), msg(91, "assistant", "reply at bottom")] })
    await settle()
    expect(ref.current!.scrollTop).toBeGreaterThan(0)
  })
})

describe("copy affordances", () => {
  test("right-clicking a reply copies it, and a visible copy hint is clickable", async () => {
    const { store, copied, frame, s } = await mount(<Transcript />, 90, 24)
    store.set({ messages: [msg(7, "assistant", "copy me please")] })
    const f = await frame((x) => x.includes("copy me please"))
    expect(f).toContain("⧉ copy")
    await clickText(s, f, "copy me please", MouseButtons.RIGHT)
    await Bun.sleep(20)
    expect(copied).toEqual(["copy me please"])

    copied.length = 0
    const g = await frame((x) => x.includes("⧉ copy"))
    await clickText(s, g, "⧉ copy")
    await Bun.sleep(20)
    expect(copied).toEqual(["copy me please"])
  })

  test("right-clicking your own bubble copies it too", async () => {
    const { store, copied, frame, s } = await mount(<Transcript />, 90, 24)
    store.set({ messages: [msg(1, "user", "my own words")] })
    const f = await frame((x) => x.includes("my own words"))
    await clickText(s, f, "my own words", MouseButtons.RIGHT)
    await Bun.sleep(20)
    expect(copied).toEqual(["my own words"])
  })
})

describe("composer input", () => {
  test("pasting multiple lines keeps them in the box and does not send", async () => {
    const { fake, frame, s } = await mount(<Composer focused />, 100, 20)
    await frame((x) => x.includes("Message your Muse"))
    await s.mockInput.pasteBracketedText("alpha\nbeta")
    const f = await frame((x) => x.includes("alpha") && x.includes("beta"))
    expect(f).toContain("beta")
    expect(fake.sent.some((r) => r.method === "send")).toBe(false)
  })

  test("shift+enter makes a newline; plain enter sends the whole draft", async () => {
    const { fake, frame, s } = await mount(<Composer focused />, 100, 20)
    await frame((x) => x.includes("Message your Muse"))
    await s.mockInput.typeText("first")
    s.mockInput.pressEnter({ shift: true })
    await s.mockInput.typeText("second")
    const f = await frame((x) => x.includes("first") && x.includes("second"))
    expect(f).toContain("second")
    expect(fake.sent.some((r) => r.method === "send")).toBe(false)
    s.mockInput.pressEnter()
    await Bun.sleep(40)
    const sent = fake.sent.find((r) => r.method === "send")
    expect(sent?.params.text).toBe("first\nsecond")
  })

  test("attach chips render, are capped, and remove by exact path", async () => {
    const { store, frame, s } = await mount(<Composer focused />, 100, 24)
    store.set({ attachments: ["/tmp/report.txt", "/tmp/notes.md", "/tmp/a", "/tmp/b", "/tmp/c", "/tmp/d"] })
    const f = await frame((x) => x.includes("report.txt"))
    expect(f).toContain("notes.md")
    expect(f).toContain("+2 more")
    expect(f).toContain("report.txt ×")
    await clickText(s, f, "report.txt ×")
    await Bun.sleep(20)
    expect(store.get().attachments).toEqual(["/tmp/notes.md", "/tmp/a", "/tmp/b", "/tmp/c", "/tmp/d"])
  })

  test("a whitespace-only draft counts as empty", async () => {
    const ref: { current: ComposerHandle | null } = { current: null }
    const { frame, s } = await mount(
      <Composer ref={ref} focused />,
      100,
      20,
    )
    await frame((x) => x.includes("Message your Muse"))
    await s.mockInput.typeText("   ")
    await Bun.sleep(20)
    expect(ref.current?.isEmpty()).toBe(true)
    expect(ref.current?.clear()).toBe(true)
  })
})
