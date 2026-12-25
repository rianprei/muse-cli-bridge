// Offline coverage for the Aprovações panel hardening: safe detail rendering,
// stale-row cleanup, keyboard navigation/activation, polling backoff and
// selection/state consistency. No subprocess, no network, no full suite.
import { afterEach, describe, expect, test } from "bun:test"
import { testRender } from "@opentui/react/test-utils"
import { App } from "../src/app"
import { Bridge } from "../src/bridge"
import { AppContext } from "../src/context"
import { Controller } from "../src/controller"
import type { DeviceApproval } from "../src/protocol"
import {
  approvalPollDelay,
  clampIndex,
  normalizeApprovals,
  safeDetail,
  withoutApproval,
} from "../src/store"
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
  return async (pred: (f: string) => boolean, ms = 5000) => {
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

function clickText(frame: string, text: string) {
  const lines = frame.split("\n")
  const row = lines.findIndex((l) => l.includes(text))
  if (row < 0) throw new Error(`no line contains ${text}`)
  return setup!.mockMouse.click(lines[row]!.indexOf(text) + 1, row)
}

describe("approval panel helpers", () => {
  test("safeDetail strips escapes, controls, bidi overrides and line breaks", () => {
    expect(safeDetail("shell \u001b[31mrm -rf\u001b[0m in /tmp\n\tls -la")).toBe("shell rm -rf in /tmp ls -la")
    expect(safeDetail("a\u0000b\u202ec\u2066d")).toBe("abcd")
    expect(safeDetail("x".repeat(50), 8)).toBe("x".repeat(8))
  })

  test("normalizeApprovals drops malformed, duplicate and decided rows", () => {
    const rows = [
      { approval_id: "a1", action: "run", detail: "first" },
      { approval_id: "a1", action: "run", detail: "duplicate" },
      { approval_id: "a2", action: "run", detail: "already granted", status: "approved" },
      { approval_id: "a3", action: "run", detail: "pending elsewhere", status: "pending" },
      { approval_id: 7, detail: "bad id" },
      { detail: "missing id" },
    ]
    expect(normalizeApprovals({ approvals: rows }, new Set(["a3"]))).toEqual([
      { approval_id: "a1", action: "run", detail: "first" },
    ])
    expect(normalizeApprovals({ approvals: "not an array" })).toEqual([])
    expect(normalizeApprovals(null)).toEqual([])
  })

  test("withoutApproval and clampIndex keep local state consistent", () => {
    const rows: DeviceApproval[] = [
      { approval_id: "a1", action: "run", detail: "one" },
      { approval_id: "a2", action: "run", detail: "two" },
    ]
    expect(withoutApproval(rows, "a1").map((r) => r.approval_id)).toEqual(["a2"])
    expect(rows).toHaveLength(2) // no in-place mutation
    expect(clampIndex(9, 2)).toBe(1)
    expect(clampIndex(-3, 2)).toBe(0)
    expect(clampIndex(9, 0)).toBe(0)
  })

  test("approvalPollDelay backs off on failures and caps at 30s", () => {
    expect([0, 1, 2, 3, 4, 5, 99].map(approvalPollDelay)).toEqual([2000, 4000, 8000, 16000, 30000, 30000, 30000])
  })
})

describe("Aprovações panel", () => {
  test("renders real pending approvals and keeps mouse approve/deny", async () => {
    const { fake, frame } = await mount({
      deviceApprovals: [{ approval_id: "apr-mouse", action: "device.system.run", detail: "run bun test" }],
    })
    const f = await frame((x) => x.includes("run bun test") && x.includes(WEB_LABELS.approve))
    expect(f).toContain("apr-mouse")
    expect(fake.sent.some((r) => r.method === "device_approvals")).toBe(true)

    await clickText(f, WEB_LABELS.approve)
    await frame(() => fake.sent.some((r) => r.method === "device_approve"))
    const grant = fake.sent.find((r) => r.method === "device_approve")
    expect(grant?.params).toEqual({ approval_id: "apr-mouse", decision: "approve" })
    await frame((x) => !x.includes("run bun test"))
  })

  test("Ctrl+D focuses the panel; arrows select and Enter acts on the selected id", async () => {
    const { fake, frame } = await mount({
      deviceApprovals: [
        { approval_id: "apr-a", action: "run", detail: "first command" },
        { approval_id: "apr-b", action: "run", detail: "second command" },
      ],
    })
    await frame((x) => x.includes("second command") && x.includes("Ctrl+D"))

    // Without focus, plain keys must stay with the composer.
    setup!.mockInput.pressKey("d")
    await Bun.sleep(50)
    expect(fake.sent.some((r) => r.method === "device_approve")).toBe(false)

    setup!.mockInput.pressKey("d", { ctrl: true })
    const focused = await frame((x) => x.includes("↑↓ escolhe"))
    expect(focused).toContain("apr-a")
    setup!.mockInput.pressArrow("down")
    const moved = await frame((x) => x.split("\n").some((l) => l.includes("▸") && l.includes("apr-b")))
    expect(moved).toContain("second command")

    setup!.mockInput.pressEnter()
    await frame(() => fake.sent.some((r) => r.method === "device_approve"))
    const call = fake.sent.find((r) => r.method === "device_approve")
    expect(call?.params).toEqual({ approval_id: "apr-b", decision: "approve" })
  })

  test("d and n deny the selected row; Escape releases panel focus", async () => {
    const { fake, frame } = await mount({
      deviceApprovals: [
        { approval_id: "apr-1", action: "run", detail: "alpha command" },
        { approval_id: "apr-2", action: "run", detail: "beta command" },
      ],
    })
    await frame((x) => x.includes("beta command"))
    setup!.mockInput.pressKey("d", { ctrl: true })
    await frame((x) => x.includes("↑↓ escolhe"))
    setup!.mockInput.pressKey("n")
    await frame(() => fake.sent.some((r) => r.method === "device_approve"))
    const deny = fake.sent.find((r) => r.method === "device_approve")
    expect(deny?.params).toEqual({ approval_id: "apr-1", decision: "deny" })

    setup!.mockInput.pressEscape()
    await frame((x) => x.includes("Ctrl+D"))
    setup!.mockInput.pressKey("d")
    await Bun.sleep(50)
    expect(fake.sent.filter((r) => r.method === "device_approve")).toHaveLength(1)
  })

  test("a decided id is not revived by a later poll", async () => {
    const { fake, frame } = await mount({
      deviceApprovals: [{ approval_id: "apr-stale", action: "run", detail: "stale command" }],
    })
    const f = await frame((x) => x.includes("stale command") && x.includes(WEB_LABELS.approve))
    await clickText(f, WEB_LABELS.approve)
    await frame((x) => !x.includes("stale command"))

    // Simulate a bridge that briefly reports the already-decided row again.
    fake.addDeviceApproval({ approval_id: "apr-stale", action: "run", detail: "stale command" })
    const before = fake.sent.filter((r) => r.method === "device_approvals").length
    await frame(() => fake.sent.filter((r) => r.method === "device_approvals").length > before)
    expect(await frame(() => true)).not.toContain("stale command")
  })

  test("auto mode shows its indicator in the approvals panel", async () => {
    const { frame } = await mount({ approvalMode: "auto", deviceApprovals: [] })
    const f = await frame((x) => x.includes("Modo automático"))
    expect(f).toContain("Modo automático · sem aprovações")
    expect(f).toContain("Nenhuma aprovação pendente")
  })

  test("control characters in a detail never reach the rendered frame", async () => {
    const detail = "run \u001b[31mrm -rf\u001b[0m\u0000 in /tmp\n\tthen ls"
    const { frame } = await mount({
      deviceApprovals: [{ approval_id: "apr-safe", action: "run", detail }],
    })
    const f = await frame((x) => x.includes("run rm -rf"))
    expect(f).toContain("in /tmp then ls")
    expect(f).not.toContain("\u001b")
    expect(f).not.toContain("\u0000")
  })
})
