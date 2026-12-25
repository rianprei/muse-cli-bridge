import { describe, expect, test } from "bun:test"
import { Bridge, type Transport } from "../src/bridge"
import { Controller } from "../src/controller"
import type { Message } from "../src/protocol"
import { Store } from "../src/store"

const msg = (seq: number, role: "user" | "assistant", text: string): Message => ({
  seq,
  id: `${role}-${seq}`,
  role,
  text,
  at_ms: 1,
  final: true,
  push: false,
  files: [],
})

type TransportOpts = {
  previous: Message
  reply: Message
  /** Which `history {limit:20}` call first contains the reply. */
  replyOnPoll?: number
  /** Make `send` reject with a BridgeError of kind `timeout`. */
  sendTimeout?: boolean
  /** Make every `history {limit:20}` call fail with a secret-bearing error. */
  historyFails?: boolean
}

/** Minimal transport: answers history/send, emits nothing on its own. */
function pollTransport(opts: TransportOpts) {
  const lines: ((l: string) => void)[] = []
  const requests: any[] = []
  let polls = 0
  const t: Transport = {
    send(line) {
      const req = JSON.parse(line)
      requests.push(req)
      let result: any = {}
      let error: any
      if (req.method === "history") {
        if (req.params?.limit === 1) result = { messages: [opts.previous] }
        else {
          polls++
          if (opts.historyFails) error = { kind: "gateway", message: "SECRET_TOKEN leak-4242" }
          else result = { messages: polls >= (opts.replyOnPoll ?? 1) ? [opts.reply] : [] }
        }
      } else if (req.method === "send") {
        if (opts.sendTimeout) error = { kind: "timeout", message: "send took longer than 120 s" }
        else result = { sent: true, baseline: opts.previous.seq }
      }
      setTimeout(() => {
        for (const cb of lines) cb(JSON.stringify(error ? { id: req.id, error } : { id: req.id, result }))
      }, 0)
    },
    onLine(cb) {
      lines.push(cb)
    },
    onClose() {},
    close() {},
  }
  return { t, requests, polls: () => polls }
}

function eventTransport() {
  const lines: ((l: string) => void)[] = []
  return {
    t: {
      send() {},
      onLine(cb) {
        lines.push(cb)
      },
      onClose() {},
      close() {},
    } as Transport,
    emit(event: string, data: unknown) {
      for (const cb of lines) cb(JSON.stringify({ event, data }))
    },
  }
}

function controller(t: Transport) {
  const store = new Store()
  const ctl = new Controller(new Bridge(t), store)
  ;(ctl as any).replyPollInterval = 5
  ;(ctl as any).replyPollBudget = 1_000
  return { ctl, store }
}

const until = async (pred: () => boolean, ms = 1_000) => {
  const start = Date.now()
  while (!pred()) {
    if (Date.now() - start > ms) throw new Error("timed out")
    await Bun.sleep(5)
  }
}

describe("history fallback for a reply that never arrived as an event", () => {
  test("send resolves with no events; the reply on the 2nd history poll renders and clears awaiting", async () => {
    const previous = msg(662, "user", "your question")
    const reply = msg(663, "assistant", "the missing reply")
    const { t, polls, requests } = pollTransport({ previous, reply, replyOnPoll: 2 })
    const { ctl, store } = controller(t)

    await ctl.send("your question")
    await until(() => !store.get().awaiting)

    expect(requests.filter((r) => r.method === "history" && r.params?.limit === 1)).toHaveLength(1)
    expect(polls()).toBe(2)
    expect(store.get().messages.filter((m) => m.role === "assistant").map((m) => m.text)).toEqual(["the missing reply"])
    expect(store.get().awaiting).toBe(false)
    expect(store.get().thinkingSince).toBeNull()
    expect(store.get().pending).toEqual([])
  })

  test("send times out; history still finds the late reply without treating the send as failed", async () => {
    const previous = msg(662, "user", "your question")
    const reply = msg(663, "assistant", "late but landed")
    const { t } = pollTransport({ previous, reply, replyOnPoll: 1, sendTimeout: true })
    const { ctl, store } = controller(t)

    await ctl.send("your question")
    await until(() => !store.get().awaiting)

    expect(store.get().messages.some((m) => m.seq === 663 && m.text === "late but landed")).toBe(true)
    expect(store.get().awaiting).toBe(false)
    expect(store.get().thinkingSince).toBeNull()
    expect(store.get().pending.every((p) => !p.failed)).toBe(true)
    expect(store.get().pending).toEqual([])
    expect(store.get().toasts.some((x) => x.text.includes("120"))).toBe(false)
  })

  test("feeding the same message twice renders it once and clears awaiting", () => {
    const { t, emit } = eventTransport()
    const store = new Store()
    new Controller(new Bridge(t), store)
    const reply = msg(663, "assistant", "only once")

    emit("message", { session_id: null, message: reply })
    emit("message", { session_id: null, message: reply })

    expect(store.get().messages.filter((m) => m.seq === 663)).toHaveLength(1)
    expect(store.get().awaiting).toBe(false)
  })

  test("repeated poll failures show fixed copy, never raw error text", async () => {
    const previous = msg(662, "user", "your question")
    const reply = msg(663, "assistant", "unused")
    const { t } = pollTransport({ previous, reply, historyFails: true })
    const { ctl, store } = controller(t)

    await ctl.send("your question")
    await until(() => store.get().toasts.some((x) => x.text.includes("Reopen this chat")), 3_000)

    expect(store.get().toasts.some((x) => x.text.includes("SECRET_TOKEN"))).toBe(false)
    expect(store.get().toasts.some((x) => x.text.includes("Reopen this chat"))).toBe(true)
    expect(store.get().awaiting).toBe(false)
  })
})
