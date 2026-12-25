import { describe, expect, test } from "bun:test"
import { Bridge } from "../src/bridge"
import { Controller, transcriptMarkdown } from "../src/controller"
import type { Message } from "../src/protocol"
import { Store } from "../src/store"
import type { CopyResult } from "../src/clipboard"
import { createFakeTransport } from "./fake"

const message = (seq: number, role: "user" | "assistant", text: string, extra: Partial<Message> = {}): Message => ({
  seq,
  id: `${role}-${seq}`,
  role,
  text,
  at_ms: 1_700_000_000_000 + seq,
  final: true,
  push: false,
  files: [],
  ...extra,
})

function harness() {
  const store = new Store()
  const fake = createFakeTransport()
  const copied: string[] = []
  let result: CopyResult = { ok: true, via: "osc52" }
  const ctl = new Controller(new Bridge(fake), store, async (text) => {
    copied.push(text)
    return result
  })
  const setResult = (r: CopyResult) => { result = r }
  return { store, fake, ctl, copied, setResult }
}

describe("controller copy", () => {
  test("copyLastReply copies the newest assistant reply and toasts fixed text", async () => {
    const { store, ctl, copied } = harness()
    store.set({
      messages: [
        message(1, "user", "hello there"),
        message(2, "assistant", "the answer"),
        message(3, "assistant", "", { widget: true, card: { id: "w", kind: "browser_task", title: "x", subtitle: null, url: null, status: null } }),
      ],
    })
    await ctl.copyLastReply()
    expect(copied).toEqual(["the answer"])
    expect(store.get().lastCopied).toMatchObject({ text: "the answer", via: "osc52" })
    const toasts = store.get().toasts.map((t) => t.text)
    expect(toasts).toContain("Copied to clipboard")
    expect(toasts.join(" ")).not.toContain("the answer")
  })

  test("copyMessage copies that message; failure shows the fixed error toast", async () => {
    const { store, ctl, copied, setResult } = harness()
    const m = message(4, "assistant", "private reply")
    setResult({ ok: false, via: "none" })
    expect(await ctl.copyMessage(m)).toEqual({ ok: false, via: "none" })
    expect(copied).toEqual(["private reply"])
    expect(store.get().lastCopied?.via).toBe("none")
    const toasts = store.get().toasts.map((t) => t.text)
    expect(toasts).toContain("Couldn't copy. Nothing was saved.")
    expect(toasts.join(" ")).not.toContain("private reply")
  })

  test("an empty chat copies nothing and says so", async () => {
    const { store, ctl, copied } = harness()
    expect(await ctl.copyLastReply()).toBeNull()
    expect(await ctl.copyTranscript()).toBeNull()
    expect(copied).toEqual([])
    expect(store.get().toasts.map((t) => t.text)).toEqual(["Nothing to copy yet.", "Nothing to copy yet."])
  })

  test("transcriptMarkdown emits user and assistant lines separated by newlines", () => {
    expect(transcriptMarkdown([
      message(1, "user", "hi"),
      message(2, "assistant", "**hello**\nthere"),
      message(3, "assistant", "", { widget: true }),
    ])).toBe("**You**: hi\n**Muse**: **hello**\nthere")
  })

  test("/copy dispatches to copyLastReply without sending a message", async () => {
    const { store, fake, ctl, copied } = harness()
    store.set({ messages: [message(1, "assistant", "slash reply")] })
    expect(ctl.runSlash("/copy")).toBe(true)
    await Bun.sleep(10)
    expect(copied).toEqual(["slash reply"])
    expect(fake.sent.some((r) => r.method === "send")).toBe(false)
  })

  test("copyTranscript sends the whole visible transcript to the clipboard", async () => {
    const { store, ctl, copied } = harness()
    store.set({ messages: [message(1, "user", "question"), message(2, "assistant", "answer")] })
    await ctl.copyTranscript()
    expect(copied).toEqual(["**You**: question\n**Muse**: answer"])
    expect(store.get().toasts.map((t) => t.text)).not.toContain("**You**: question")
  })
})
