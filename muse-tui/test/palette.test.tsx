import { afterEach, describe, expect, test } from "bun:test"
import { testRender } from "@opentui/react/test-utils"
import { METHODS } from "../src/methods"
import { Palette, filterMethods } from "../src/palette"

let setup: Awaited<ReturnType<typeof testRender>> | null = null

afterEach(() => {
  setup?.renderer.destroy()
  setup = null
})

describe("METHODS", () => {
  test("is the full 53-name bridge surface, without duplicates", () => {
    expect(METHODS.length).toBe(53)
    expect(new Set(METHODS).size).toBe(METHODS.length)
    expect(METHODS).toContain("voices")
    expect(METHODS).toContain("voice")
    expect(METHODS).toContain("raw")
    expect(METHODS).toContain("event_log")
    expect(METHODS).toContain("worktree")
  })
})

describe("filterMethods", () => {
  test("substring filter: 'voi' matches voices and voice", () => {
    const result = filterMethods(METHODS, "voi")
    expect(result).toContain("voices")
    expect(result).toContain("voice")
  })

  test("is case-insensitive and keeps bridge order", () => {
    expect(filterMethods(METHODS, "VOI")).toEqual(filterMethods(METHODS, "voi"))
    expect(filterMethods(METHODS, "")).toEqual([...METHODS])
  })

  test("returns nothing for a filter with no match", () => {
    expect(filterMethods(METHODS, "zzzznotamethod")).toEqual([])
  })
})

describe("Palette component", () => {
  async function mount(opts: { onSelect: (m: string) => void; onClose?: () => void; filter?: string }) {
    setup = await testRender(
      <Palette
        filter={opts.filter ?? ""}
        methods={METHODS}
        onSelect={opts.onSelect}
        onClose={opts.onClose ?? (() => {})}
      />,
      { width: 80, height: 24, exitOnCtrlC: false },
    )
    ;(globalThis as any).IS_REACT_ACT_ENVIRONMENT = false
    const frame = async (pred: (f: string) => boolean, ms = 1500) => {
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
    return { setup: setup!, frame }
  }

  test("Enter selects the highlighted method and calls onSelect", async () => {
    const selected: { value: string | null } = { value: null }
    const { setup: s, frame } = await mount({ onSelect: (m) => (selected.value = m) })
    await frame((f) => f.includes("Go anywhere"))
    await s.mockInput.typeText("voi")
    await frame((f) => f.includes("voices"))
    s.mockInput.pressEnter()
    expect(selected.value).toBe("voices")
  })

  test("Esc clears the filter before it closes", async () => {
    let closed = 0
    const { setup: s, frame } = await mount({ onSelect: () => {}, onClose: () => (closed += 1) })
    await frame((f) => f.includes("Go anywhere"))
    await s.mockInput.typeText("voi")
    await frame((f) => f.includes("voices"))
    s.mockInput.pressEscape()
    await frame((f) => !f.includes("voi"))
    expect(closed).toBe(0)
    // Let the cleared filter commit so the second Esc sees the new closure.
    await Bun.sleep(30)
    await s.renderOnce()
    s.mockInput.pressEscape()
    await Bun.sleep(30)
    await s.renderOnce()
    expect(closed).toBe(1)
  })
})
