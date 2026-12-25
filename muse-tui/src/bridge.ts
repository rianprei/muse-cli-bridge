import { mkdirSync, openSync, writeSync } from "node:fs"
import { homedir } from "node:os"
import { join } from "node:path"
import { ERROR_KINDS } from "./protocol"
import type { BridgeErrorShape, ErrorKind, Events, Methods } from "./protocol"

/**
 * Upper bound for one protocol line (characters, not bytes). The Python bridge
 * caps its own events at 64KB; 1MiB leaves room for a large history reply while
 * still bounding memory when a broken peer never sends a newline.
 */
export const MAX_LINE_BYTES = 1_048_576
/** One stderr record is never written to the log unbounded. */
const MAX_STDERR_LINE_BYTES = 8_192

/** Fixed substitutions applied to child stderr before it reaches the log. */
const REDACTIONS: [RegExp, (match: string, ...groups: string[]) => string][] = [
  [/\bBearer\s+[A-Za-z0-9._~+/=-]{8,}/gi, () => "Bearer [REDACTED]"],
  [
    /\b(token|secret|password|passwd|api[_-]?key|apikey|authorization|cookie|credentials?|private[_-]?key|access[_-]?key|refresh[_-]?token)\b(\s*[:=]\s*)(?!Bearer\b)(?:"[^"]*"|'[^']*'|[^\s,;]+)/gi,
    (_m, key: string, sep: string) => `${key}${sep}[REDACTED]`,
  ],
  [/\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}/g, () => "[REDACTED]"],
  [/\b(?:sk|pk|ghp|gho|ghu|ghs|ghr|xox[baprs]|AIza)[A-Za-z0-9_-]{12,}\b/g, () => "[REDACTED]"],
  [/\b[A-Fa-f0-9]{48,}\b/g, () => "[REDACTED]"],
]

/**
 * Redact the usual credential shapes from a single stderr line. Applied to
 * every child line before it is appended to tui.log; never echoes raw text.
 */
export function redactStderr(text: string): string {
  if (!text) return text
  let out = text.length > MAX_STDERR_LINE_BYTES ? text.slice(0, MAX_STDERR_LINE_BYTES) + "…" : text
  for (const [pattern, replacement] of REDACTIONS) out = out.replace(pattern, replacement)
  return out
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value)
}

export class BridgeError extends Error {
  kind: ErrorKind
  status?: number
  code?: string
  constructor(shape: Partial<BridgeErrorShape> = {}) {
    super(typeof shape.message === "string" ? shape.message : "bridge error")
    // Wire errors are untrusted: an unknown kind falls back to `bridge` rather
    // than smuggling an arbitrary string into the public ErrorKind union.
    this.kind = shape.kind && ERROR_KINDS.includes(shape.kind) ? shape.kind : "bridge"
    this.status = typeof shape.status === "number" && Number.isFinite(shape.status) ? shape.status : undefined
    this.code = typeof shape.code === "string" ? shape.code : undefined
  }
}

// One line of JSON in each direction. The transport hides whether the other
// end is the Python bridge process or an in-memory fake.
export interface Transport {
  send(line: string): void
  onLine(cb: (line: string) => void): void
  onClose(cb: (code: number | null) => void): void
  close(): void
}

type Listener<T> = (data: T) => void
type Pending = {
  resolve: (value: any) => void
  reject: (error: unknown) => void
  timer?: ReturnType<typeof setTimeout>
}

export class Bridge {
  private nextId = 1
  private pending = new Map<number, Pending>()
  private listeners = new Map<string, Set<Listener<any>>>()
  private exited = false
  closed = false

  constructor(private transport: Transport) {
    transport.onLine((line) => this.handleLine(line))
    transport.onClose((code) => {
      this.closed = true
      this.failPending()
      if (this.exited) return
      this.exited = true
      this.emit("exit", { code, reason: code === 0 ? "closed" : "crashed" })
    })
  }

  request<M extends keyof Methods>(method: M, params?: Methods[M][0], timeoutMs = 120_000): Promise<Methods[M][1]> {
    if (this.closed) return Promise.reject(new BridgeError({ kind: "bridge", message: "the muse-cli bridge stopped" }))
    const id = this.nextId++
    return new Promise((resolve, reject) => {
      const timer =
        timeoutMs > 0
          ? setTimeout(() => {
              this.pending.delete(id)
              reject(new BridgeError({ kind: "timeout", message: `${method} took longer than ${Math.round(timeoutMs / 1000)} s` }))
            }, timeoutMs)
          : undefined
      timer?.unref?.()
      this.pending.set(id, { resolve, reject, timer })
      try {
        this.transport.send(JSON.stringify({ id, method, params: params ?? {} }))
      } catch {
        // A dead pipe must reject now, not leave the id pending until timeout.
        this.pending.delete(id)
        if (timer !== undefined) clearTimeout(timer)
        reject(new BridgeError({ kind: "bridge", message: "the muse-cli bridge stopped" }))
      }
    })
  }

  /**
   * Invoke a method chosen at runtime (the command palette holds strings, not
   * the `keyof Methods` union). Still funnels through `request`, so ids,
   * timeouts and error shaping are identical to every other caller.
   */
  call(method: string, params?: Record<string, unknown>, timeoutMs?: number): Promise<any> {
    return this.request(method as keyof Methods, params as any, timeoutMs)
  }

  on<E extends keyof Events>(event: E, cb: Listener<Events[E]>): () => void
  // Forward-compatible escape hatch for device events added by newer bridges.
  on(event: string, cb: Listener<unknown>): () => void
  on(event: string, cb: Listener<any>): () => void {
    let set = this.listeners.get(event)
    if (!set) this.listeners.set(event, (set = new Set()))
    set.add(cb)
    return () => set!.delete(cb)
  }

  private emit<E extends keyof Events>(event: E, data: Events[E]): void
  private emit(event: string, data: unknown): void
  private emit(event: string, data: unknown): void {
    for (const cb of this.listeners.get(event) ?? []) {
      try {
        cb(data)
      } catch {
        // A broken listener must not stop the others or the read loop.
      }
    }
  }

  /** Settle every outstanding request once, clearing all timers. */
  private failPending() {
    if (this.pending.size === 0) return
    const entries = [...this.pending.values()]
    this.pending.clear()
    for (const p of entries) {
      if (p.timer !== undefined) clearTimeout(p.timer)
      p.reject(new BridgeError({ kind: "bridge", message: "the muse-cli bridge stopped" }))
    }
  }

  private handleLine(rawLine: string) {
    // Tolerate CRLF, a UTF-8 BOM and stray padding; drop unbounded lines.
    const line = rawLine.replace(/^\uFEFF/, "").trim()
    if (!line || line.length > MAX_LINE_BYTES) return
    let msg: unknown
    try {
      msg = JSON.parse(line)
    } catch {
      return
    }
    if (!isRecord(msg)) return
    const id = msg.id
    if (typeof id === "number" && Number.isSafeInteger(id)) {
      const p = this.pending.get(id)
      if (!p) return
      this.pending.delete(id)
      if (p.timer !== undefined) clearTimeout(p.timer)
      if (msg.error !== undefined) p.reject(new BridgeError(isRecord(msg.error) ? (msg.error as BridgeErrorShape) : {}))
      else p.resolve(msg.result)
      return
    }
    const event = msg.event
    if (typeof event === "string" && event) this.emit(event, msg.data)
  }

  close() {
    if (this.closed) return
    this.closed = true
    this.failPending()
    try {
      this.transport.send(JSON.stringify({ id: this.nextId++, method: "shutdown", params: {} }))
      this.transport.close()
    } catch {
      // Best effort on teardown; the exit event still reports the outcome.
    }
  }
}

export function logPath(): string {
  const dir = join(process.env.HOME || homedir(), ".config", "muse-cli")
  // A read-only HOME must not crash the app; spawnPythonBridge reports the
  // failed open as a single exit event instead.
  try {
    mkdirSync(dir, { recursive: true })
  } catch {}
  return join(dir, "tui.log")
}

/** A transport that reports a failed spawn once, so Bridge emits `exit`. */
function deadTransport(): Transport {
  const closeCbs: ((code: number | null) => void)[] = []
  const timer = setTimeout(() => {
    for (const cb of closeCbs) {
      try {
        cb(1)
      } catch {}
    }
  }, 0)
  return {
    send() {},
    onLine() {},
    onClose(cb) {
      closeCbs.push(cb)
    },
    close() {
      clearTimeout(timer)
    },
  }
}

export function spawnPythonBridge(demo: boolean): Transport {
  // The launcher sets MUSE_CLI_PYTHON to the interpreter that owns our package
  // (sys.executable). Falling back to plain python3 is only for manual runs with
  // an editable install on PYTHONPATH. The module is OUR bridge, never the
  // upstream `muse_cli.bridge` — that one has no approval gate or workflow.
  const python = process.env.MUSE_CLI_PYTHON || "python3"
  const args = [python, "-m", "muse_cli_bridge", ...(demo ? ["--demo"] : [])]
  let log: number | undefined
  let proc: any
  try {
    log = openSync(logPath(), "a")
    proc = Bun.spawn(args, {
      stdin: "pipe",
      stdout: "pipe",
      stderr: "pipe",
      env: { ...process.env, PYTHONUNBUFFERED: "1", PYTHONIOENCODING: "utf-8" },
    })
  } catch (cause) {
    const detail = cause instanceof Error ? cause.message : String(cause)
    if (log !== undefined) {
      try {
        writeSync(log, `bridge spawn failed: ${redactStderr(detail)}\n`)
      } catch {}
    }
    return deadTransport()
  }

  const writeLog = (text: string) => {
    if (log === undefined) return
    try {
      writeSync(log, text + "\n")
    } catch {}
  }
  const lineCbs: ((l: string) => void)[] = []
  const closeCbs: ((c: number | null) => void)[] = []
  let killTimer: ReturnType<typeof setTimeout> | undefined
  let done = false

  ;(async () => {
    // Drain stderr independently: a chatty child must never block on a full
    // pipe, and no raw line (which may carry a credential) reaches the log.
    ;(async () => {
      if (!proc.stderr || typeof proc.stderr.getReader !== "function") return
      const decoder = new TextDecoder()
      let buf = ""
      try {
        const reader = (proc.stderr as ReadableStream<Uint8Array>).getReader()
        for (;;) {
          const { value, done: streamDone } = await reader.read()
          if (streamDone) break
          buf += decoder.decode(value, { stream: true })
          let nl: number
          while ((nl = buf.indexOf("\n")) >= 0) {
            const line = buf.slice(0, nl).replace(/\r$/, "")
            buf = buf.slice(nl + 1)
            if (line) writeLog(redactStderr(line))
          }
          if (buf.length > MAX_STDERR_LINE_BYTES) buf = ""
        }
        buf += decoder.decode()
      } catch {
        // stderr closed underneath us; stdout and exit still carry the result.
      }
      if (buf) writeLog(redactStderr(buf))
    })()

    const decoder = new TextDecoder()
    let buf = ""
    let discarding = false
    try {
      const reader = (proc.stdout as ReadableStream<Uint8Array>).getReader()
      for (;;) {
        const { value, done: streamDone } = await reader.read()
        if (streamDone) break
        buf += decoder.decode(value, { stream: true })
        let nl: number
        while ((nl = buf.indexOf("\n")) >= 0) {
          const raw = buf.slice(0, nl)
          buf = buf.slice(nl + 1)
          if (discarding) {
            discarding = false
            continue
          }
          if (raw.length > MAX_LINE_BYTES) continue
          const line = raw.replace(/\r$/, "")
          if (line) for (const cb of lineCbs) {
            try {
              cb(line)
            } catch {}
          }
        }
        // Incomplete runaway line: drop it and ignore the rest until \n.
        if (buf.length > MAX_LINE_BYTES) {
          buf = ""
          discarding = true
        }
      }
      buf += decoder.decode()
    } catch {
      // stdout closed underneath us; the exit handler below reports it.
    }
    if (!discarding && buf) {
      const line = buf.replace(/\r$/, "")
      if (line) for (const cb of lineCbs) {
        try {
          cb(line)
        } catch {}
      }
    }

    let code: number | null
    try {
      code = await proc.exited
    } catch {
      code = 1
    }
    if (typeof code !== "number" && code !== null) code = 1
    done = true
    if (killTimer !== undefined) {
      clearTimeout(killTimer)
      killTimer = undefined
    }
    for (const cb of closeCbs) {
      try {
        cb(code)
      } catch {}
    }
  })()

  return {
    send(line) {
      if (done) return
      try {
        proc.stdin.write(line + "\n")
        proc.stdin.flush?.()
      } catch {
        // The process is gone; onClose will fire.
      }
    },
    onLine(cb) {
      lineCbs.push(cb)
    },
    onClose(cb) {
      closeCbs.push(cb)
    },
    close() {
      if (done || killTimer !== undefined) return
      try {
        proc.stdin.end()
      } catch {}
      killTimer = setTimeout(() => {
        killTimer = undefined
        try {
          proc.kill()
        } catch {}
      }, 1500)
      killTimer.unref?.()
    },
  }
}
