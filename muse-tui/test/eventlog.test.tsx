import { afterEach, describe, expect, test } from "bun:test"
import { testRender } from "@opentui/react/test-utils"
import { App } from "../src/app"
import { Bridge } from "../src/bridge"
import { AppContext } from "../src/context"
import { Controller } from "../src/controller"
import { EventLogPanel, distinctKinds, eventTime, pendingApprovals, visibleEvents } from "../src/eventlog"
import type { EventRow } from "../src/protocol"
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

const sample: EventRow[] = [
  { seq: 7, kind: "agent.completed", payload: { agent_id: "agent-1" } },
  { seq: 2, kind: "approval.requested", payload: { approval_id: "apr-1", action: "download:x" } },
  { seq: 5, kind: "agent.started", payload: { agent_id: "agent-1" } },
  { seq: 3, kind: "approval.requested", payload: { approval_id: "apr-2", action: "raw:y" } },
  { seq: 6, kind: "approval.approved", payload: { approval_id: "apr-1" } },
]

async function mountPanel(events: EventRow[], filterKind = "", onReplay?: (seq: number) => void) {
  setup = await testRender(
    <box width={48} flexDirection="column">
      <EventLogPanel events={events} filterKind={filterKind} onReplay={onReplay} />
    </box>,
    { width: 48, height: 20, exitOnCtrlC: false },
  )
  ;(globalThis as any).IS_REACT_ACT_ENVIRONMENT = false
  return { setup: setup!, frame: framePoll() }
}

async function mountApp(width = 150, height = 48) {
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
  return { store, ctl, fake, setup: setup!, frame: framePoll() }
}

function columnOf(frame: string, needle: string): number {
  const line = frame.split("\n").find((l) => l.includes(needle))
  if (!line) throw new Error(`no line contains ${needle}`)
  return line.indexOf(needle)
}

function clickText(s: { mockMouse: { click: (x: number, y: number) => Promise<void> } }, frame: string, text: string, lineContains?: string) {
  const lines = frame.split("\n")
  const row = lines.findIndex((l) => l.includes(text) && (!lineContains || l.includes(lineContains)))
  if (row < 0) throw new Error(`no line contains ${text}${lineContains ? ` on a line with ${lineContains}` : ""}`)
  return s.mockMouse.click(lines[row]!.indexOf(text) + 1, row)
}

describe("event timeline helpers", () => {
  test("orders rows by seq and filters by kind", () => {
    expect(visibleEvents(sample).map((e) => e.seq)).toEqual([2, 3, 5, 6, 7])
    expect(visibleEvents(sample, "approval.requested").map((e) => e.seq)).toEqual([2, 3])
    expect(visibleEvents(sample, "no.such.kind")).toEqual([])
    expect(distinctKinds(sample)).toEqual(["agent.completed", "agent.started", "approval.approved", "approval.requested"])
  })

  test("pending approvals exclude already decided ones", () => {
    const events: EventRow[] = [
      { seq: 1, kind: "approval.requested", payload: { approval_id: "apr-1", action: "download:x" } },
      { seq: 2, kind: "approval.requested", payload: { approval_id: "apr-2", action: "raw:y" } },
      { seq: 3, kind: "approval.approved", payload: { approval_id: "apr-1" } },
    ]
    expect(pendingApprovals(events)).toEqual([{ approvalId: "apr-2", action: "raw:y", seq: 2 }])
  })
})

describe("EventLogPanel", () => {
  test("renders only the chosen kind, in seq order", async () => {
    const { frame } = await mountPanel(sample, "approval.requested")
    const f = await frame((x) => x.includes("#2 ") && x.includes("#3 "))
    const eventLines = f.split("\n").filter((l) => /^#\d/.test(l.trim()))
    expect(eventLines.length).toBe(2)
    expect(eventLines[0]).toContain("#2")
    expect(eventLines[1]).toContain("#3")
    expect(f).not.toContain("#5 ")
    expect(f).not.toContain("#7 ")
  })

  test("renders the captured ts as a UTC HH:MM:SS column", async () => {
    const ts = Date.UTC(2026, 0, 2, 12, 34, 56) / 1000
    expect(eventTime(ts)).toBe("12:34:56")
    expect(eventTime(undefined)).toBe("")
    const { frame } = await mountPanel([{ seq: 1, kind: "probe", ts, payload: {} }])
    const f = await frame((x) => x.includes("12:34:56"))
    expect(f).toContain("#1")
    expect(f).toContain("probe")
  })

  test("the replay button emits onReplay(seq)", async () => {
    const got: { value: number | null } = { value: null }
    const { setup: s, frame } = await mountPanel([{ seq: 9, kind: "probe", payload: {} }], "", (seq) => {
      got.value = seq
    })
    const f = await frame((x) => x.includes("Replay"))
    await clickText(s, f, "Replay")
    expect(got.value).toBe(9)
  })
})

describe("web-faithful right panel", () => {
  test("keeps the captured labels and wires replay through bridge.call", async () => {
    const { fake, frame } = await mountApp()
    const f = await frame((x) => x.includes("Fechar painel") && x.includes("approval.requested"))
    for (const label of [
      WEB_LABELS.activity,
      WEB_LABELS.approvals,
      WEB_LABELS.identity,
      WEB_LABELS.closePanel,
      "Tarefas",
    ]) {
      expect(f).toContain(label)
    }
    const sidebarCol = columnOf(f, "Criar um espaço")
    const chatCol = columnOf(f, "Message your Muse")
    const rightCol = columnOf(f, "Fechar painel")
    expect(sidebarCol).toBeLessThan(chatCol)
    expect(chatCol).toBeLessThan(rightCol)
    // The timeline is read exclusively through the bridge; no gateway call.
    const call = fake.sent.find((r) => r.method === "replay")
    expect(call).toBeTruthy()
    expect(call.params).toEqual({})
  })

  test("Aprovações lists REAL pending device approvals and grants one", async () => {
    const { store, fake, setup: s, frame } = await mountApp()
    fake.addDeviceApproval({
      approval_id: "apr-2",
      action: "device.system.run",
      detail: "shell command in /home/user/muse-bridge: bun test",
    })
    store.set({ rightPanelSection: "Aprovações" })
    // The detail (real command + cwd) comes from device_approvals, not events.
    const f = await frame((x) => x.includes("shell command in") && x.includes("Aprovar") && x.includes("Negar"))
    expect(f).toContain("bun test")
    expect(f).toContain("apr-2")
    expect(fake.sent.some((r) => r.method === "device_approvals")).toBe(true)
    await clickText(s, f, "Aprovar")
    await frame(() => fake.sent.some((r) => r.method === "device_approve"))
    const approve = fake.sent.find((r) => r.method === "device_approve")
    expect(approve?.params.approval_id).toBe("apr-2")
    expect(approve?.params.decision).toBe("approve")
  })

  test("Aprovações denies a device approval by its exact id", async () => {
    const { store, fake, setup: s, frame } = await mountApp()
    fake.addDeviceApproval({
      approval_id: "apr-2",
      action: "device.system.run",
      detail: "shell command in /home/user/muse-bridge: bun test",
    })
    store.set({ rightPanelSection: "Aprovações" })
    const f = await frame((x) => x.includes("Aprovar") && x.includes("Negar"))
    await clickText(s, f, "Negar")
    await frame(() => fake.sent.some((r) => r.method === "device_approve" && r.params.decision === "deny"))
    const deny = fake.sent.find((r) => r.method === "device_approve")
    expect(deny?.params.approval_id).toBe("apr-2")
  })

  test("replay button records the action and re-reads events after that seq", async () => {
    const { fake, setup: s, frame } = await mountApp()
    const f = await frame((x) => x.includes("#2 ") && x.includes("Replay"))
    await clickText(s, f, "Replay", "#2 ")
    await frame(() => fake.sent.some((r) => r.method === "event_log"))
    const logged = fake.sent.find((r) => r.method === "event_log")
    expect(logged?.params.kind).toBe("ui.replay")
    expect(logged?.params.payload).toEqual({ after_seq: 2 })
    const again = fake.sent.find((r) => r.method === "replay" && r.params.after_seq === 2)
    expect(again).toBeTruthy()
  })
})
