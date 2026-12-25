// Transport hardening: framing boundaries, bounded buffers, stderr hygiene,
// spawn/exit failures and timer cleanup. Fully offline — Bun.spawn is stubbed.
import { describe, expect, test } from "bun:test"
import { readFileSync, statSync } from "node:fs"
import { Bridge, BridgeError, MAX_LINE_BYTES, logPath, redactStderr, spawnPythonBridge, type Transport } from "../src/bridge"

const until = async (pred: () => boolean, ms = 2000) => {
  const start = Date.now()
  while (!pred()) {
    if (Date.now() - start > ms) throw new Error("timed out waiting for condition")
    await Bun.sleep(5)
  }
}

function pipe() {
  const lines: ((l: string) => void)[] = []
  const closes: ((c: number | null) => void)[] = []
  const sent: string[] = []
  const t: Transport = {
    send: (l) => sent.push(l),
    onLine: (cb) => lines.push(cb),
    onClose: (cb) => closes.push(cb),
    close: () => {},
  }
  return {
    t,
    sent,
    push: (o: unknown) => lines.forEach((cb) => cb(JSON.stringify(o))),
    raw: (s: string) => lines.forEach((cb) => cb(s)),
    end: (c: number | null) => closes.forEach((cb) => cb(c)),
  }
}

/** Controllable child stdio, installed as the Bun.spawn result for one test. */
function fakeChild() {
  let stdoutCtrl!: ReadableStreamDefaultController<Uint8Array>
  let stderrCtrl!: ReadableStreamDefaultController<Uint8Array>
  const stdout = new ReadableStream<Uint8Array>({ start(c) { stdoutCtrl = c } })
  const stderr = new ReadableStream<Uint8Array>({ start(c) { stderrCtrl = c } })
  let resolveExited!: (code: number | null) => void
  const exited = new Promise<number | null>((r) => { resolveExited = r })
  let kills = 0
  const realSpawn = Bun.spawn
  ;(Bun as any).spawn = () => ({
    stdout,
    stderr,
    stdin: { write() {}, flush() {}, end() {} },
    exited,
    kill() { kills++ },
  })
  const transport = spawnPythonBridge(true)
  ;(Bun as any).spawn = realSpawn
  const enc = (s: string) => new TextEncoder().encode(s)
  return {
    transport,
    out: (s: string) => stdoutCtrl.enqueue(enc(s)),
    err: (s: string) => stderrCtrl.enqueue(enc(s)),
    endOut: () => stdoutCtrl.close(),
    endErr: () => stderrCtrl.close(),
    exit: (code: number | null) => resolveExited(code),
    kills: () => kills,
  }
}

describe("JSON-lines framing", () => {
  test("reassembles a line split across chunks and tolerates CRLF", async () => {
    const c = fakeChild()
    const seen: string[] = []
    c.transport.onLine((l) => seen.push(l))
    const frame = JSON.stringify({ event: "ready", data: { version: "1.2.3", demo: true } })
    c.out(frame.slice(0, 17))
    await Bun.sleep(10)
    expect(seen).toEqual([])
    c.out(frame.slice(17) + "\r\n")
    c.endOut()
    c.endErr()
    c.exit(0)
    await until(() => seen.length === 1)
    expect(JSON.parse(seen[0]!)).toEqual({ event: "ready", data: { version: "1.2.3", demo: true } })
  })

  test("flushs a final partial line without a trailing newline", async () => {
    const c = fakeChild()
    const seen: string[] = []
    c.transport.onLine((l) => seen.push(l))
    c.out(JSON.stringify({ event: "connection", data: { state: "online" } }))
    c.endOut()
    c.endErr()
    c.exit(0)
    await until(() => seen.length === 1)
    expect(JSON.parse(seen[0]!).event).toBe("connection")
  })

  test("drops an oversized line without losing the next valid line", async () => {
    const c = fakeChild()
    const seen: string[] = []
    c.transport.onLine((l) => seen.push(l))
    c.out("x".repeat(MAX_LINE_BYTES + 128) + "\n")
    c.out(JSON.stringify({ event: "connection", data: { state: "offline" } }) + "\r\n")
    c.endOut()
    c.endErr()
    c.exit(0)
    await until(() => seen.length >= 1)
    expect(seen).toEqual([JSON.stringify({ event: "connection", data: { state: "offline" } })])
  })

  test("Bridge ignores oversized and padded junk lines", () => {
    const p = pipe()
    const b = new Bridge(p.t)
    const seen: unknown[] = []
    b.on("connection", (d) => seen.push(d))
    p.raw("x".repeat(MAX_LINE_BYTES + 1))
    p.raw("  " + JSON.stringify({ event: "connection", data: { state: "connecting" } }) + "\r  ")
    p.raw("not json")
    expect(seen).toEqual([{ state: "connecting" }])
  })
})

describe("stderr hygiene", () => {
  test("redacts bearer tokens, key/value secrets, JWTs and long blob keys", () => {
    const line = [
      "Authorization: Bearer abcdefghijklmnopqrstuvwxyz",
      "token=supersecret-value",
      `api_key: "another-secret"`,
      "jwt=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.signaturepayload123",
      ["sk", "live", "1234567890abcdefghij"].join("_"),
      "fingerprint=" + "a".repeat(64),
    ].join(" ")
    const clean = redactStderr(line)
    for (const secret of [
      "abcdefghijklmnopqrstuvwxyz",
      "supersecret-value",
      "another-secret",
      "eyJhbGciOiJIUzI1NiJ9",
      ["sk", "live", "1234567890abcdefghij"].join("_"),
      "a".repeat(64),
    ]) {
      expect(clean.includes(secret)).toBe(false)
    }
    expect(clean).toContain("Bearer [REDACTED]")
    expect(clean).toContain("token=[REDACTED]")
  })

  test("caps an unbounded stderr line before writing it to the log", async () => {
    const c = fakeChild()
    const before = statSync(logPath()).size
    c.err("token=leak " + "z".repeat(20_000) + "\n")
    c.endErr()
    c.endOut()
    c.exit(0)
    await until(() => statSync(logPath()).size > before)
    const written = readFileSync(logPath()).subarray(before).toString("utf8")
    expect(written.includes("token=[REDACTED]")).toBe(true)
    expect(written.length).toBeLessThan(9_000)
  })
})

describe("spawn and exit handling", () => {
  test("a failed spawn becomes a bridge failure and an exit event", async () => {
    const realSpawn = Bun.spawn
    ;(Bun as any).spawn = () => { throw new Error("spawn python ENOENT") }
    let transport: Transport
    try {
      transport = spawnPythonBridge(false)
    } finally {
      ;(Bun as any).spawn = realSpawn
    }
    const b = new Bridge(transport!)
    const exits: { code: number | null; reason: string }[] = []
    b.on("exit", (d) => exits.push(d))
    const error = await b.request("ping", {}, 1000).catch((e) => e)
    expect(error).toBeInstanceOf(BridgeError)
    expect(error.kind).toBe("bridge")
    await until(() => exits.length === 1)
    expect(exits[0]).toEqual({ code: 1, reason: "crashed" })
  })

  test("exit reason follows the code and is emitted once", () => {
    const clean = pipe()
    const b1 = new Bridge(clean.t)
    const reasons1: string[] = []
    b1.on("exit", (d) => reasons1.push(d.reason))
    clean.end(0)
    clean.end(0)
    expect(reasons1).toEqual(["closed"])

    const crashed = pipe()
    const b2 = new Bridge(crashed.t)
    const reasons2: string[] = []
    b2.on("exit", (d) => reasons2.push(d.reason))
    crashed.end(null)
    expect(reasons2).toEqual(["crashed"])
  })

  test("close is idempotent and sends exactly one shutdown", () => {
    const p = pipe()
    const b = new Bridge(p.t)
    b.close()
    b.close()
    const shutdowns = p.sent.map((l) => JSON.parse(l)).filter((f) => f.method === "shutdown")
    expect(shutdowns).toHaveLength(1)
  })
})

describe("timeout and pending cleanup", () => {
  test("a late response after timeout cannot settle another request", async () => {
    const p = pipe()
    const b = new Bridge(p.t)
    const timedOut = await b.request("ping", {}, 10).catch((e) => e)
    expect(timedOut.kind).toBe("timeout")
    const id = JSON.parse(p.sent[0]!).id
    p.push({ id, result: { pong: "late" } })
    const live = b.request("ping", {}, 500)
    const frames = p.sent.map((l) => JSON.parse(l))
    expect(frames[1].id).toBe(id + 1)
    p.push({ id: frames[1].id, result: { pong: true } })
    expect(await live).toEqual({ pong: true })
  })

  test("a transport write failure rejects immediately, not at timeout", async () => {
    const t: Transport = {
      send() { throw new Error("broken pipe") },
      onLine() {},
      onClose() {},
      close() {},
    }
    const b = new Bridge(t)
    const start = Date.now()
    const error = await b.request("ping", {}, 5000).catch((e) => e)
    expect(error.kind).toBe("bridge")
    expect(Date.now() - start).toBeLessThan(1000)
  })

  test("error kinds are validated and known kinds are preserved", async () => {
    const p = pipe()
    const b = new Bridge(p.t)
    const r1 = b.request("ping")
    p.push({ id: JSON.parse(p.sent[0]!).id, error: { kind: "auth", message: "no cookies" } })
    expect((await r1.catch((e) => e)).kind).toBe("auth")

    const r2 = b.request("ping")
    p.push({ id: JSON.parse(p.sent[1]!).id, error: { kind: "not-a-kind", message: 42 } })
    const bad = await r2.catch((e) => e)
    expect(bad).toBeInstanceOf(BridgeError)
    expect(bad.kind).toBe("bridge")
    expect(bad.message).toBe("bridge error")
  })
})

describe("typed device events", () => {
  test("every device event delivers its typed payload", () => {
    const p = pipe()
    const b = new Bridge(p.t)
    const approvals: { approval_id: string; detail: string; action: string }[] = []
    const statuses: { enrolled?: boolean; online?: boolean; local_register?: boolean; mode?: string }[] = []
    const linked: { online: boolean; detail?: string }[] = []
    const unpaired: { detail?: string }[] = []
    const errors: { code: string }[] = []
    b.on("device.approval", (d) => approvals.push(d))
    b.on("device.status", (d) => statuses.push(d))
    b.on("device.linked", (d) => linked.push(d))
    b.on("device.unpaired", (d) => unpaired.push(d))
    b.on("device.error", (d) => errors.push(d))

    p.push({ event: "device.approval", data: { approval_id: "apr-1", detail: "redacted command", action: "device" } })
    p.push({ event: "device.status", data: { enrolled: true, online: true, mode: "auto" } })
    p.push({ event: "device.linked", data: { online: true } })
    p.push({ event: "device.unpaired", data: { detail: "device_unpaired" } })
    p.push({ event: "device.error", data: { code: "device_unavailable" } })

    expect(approvals).toEqual([{ approval_id: "apr-1", detail: "redacted command", action: "device" }])
    expect(statuses).toEqual([{ enrolled: true, online: true, mode: "auto" }])
    expect(linked).toEqual([{ online: true }])
    expect(unpaired).toEqual([{ detail: "device_unpaired" }])
    expect(errors).toEqual([{ code: "device_unavailable" }])
  })
})
