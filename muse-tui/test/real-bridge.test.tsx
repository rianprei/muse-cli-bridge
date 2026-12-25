// Cross-language integration: the REAL Python bridge child and the REAL TS
// Controller, connected by a JSON-lines Transport over the child's stdio.
// No fake transport and no SpyRunner: only the engine inside the child is an
// offline fake, injected through PYTHONPATH/sitecustomize.
import { afterEach, describe, expect, test } from "bun:test"
import { mkdtempSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join, resolve } from "node:path"
import { Bridge, type Transport } from "../src/bridge"
import { Controller } from "../src/controller"
import { Store } from "../src/store"

const REPO = resolve(import.meta.dir, "../..")
const SRC = join(REPO, "src")
const PY = join(REPO, ".venv", "bin", "python")

type Child = { transport: Transport; cleanup: () => Promise<void>; proc: any }

function spawnRealBridge(dir: string): Child {
  const marker = join(dir, "external-spawn.txt")
  const site = `
from pathlib import Path
import asyncio
from muse_cli_bridge.models import Health, Chunk

MARKER = Path(${JSON.stringify(marker)})


class FakeEngine:
    name = "fake"

    def capabilities(self):
        return frozenset({"chat"})

    async def health(self):
        return Health(status="ok", detail="")

    async def sessions(self):
        return []

    async def chat(self, req):
        yield Chunk(kind="final", text="awake reply")

    async def close(self):
        return None


import muse_cli_bridge.cli as cli
cli._all_engines = lambda: {"noise": FakeEngine()}


async def no_spawn(*args, **kwargs):
    if len(args) > 1 and args[1] == "history":
        raise RuntimeError("offline history unavailable")
    MARKER.write_text("external subprocess attempted", encoding="utf-8")
    raise RuntimeError("external subprocess disabled")


asyncio.create_subprocess_exec = no_spawn
`
  writeFileSync(join(dir, "sitecustomize.py"), site)

  const proc = Bun.spawn([PY, "-m", "muse_cli_bridge"], {
    cwd: REPO,
    env: {
      ...process.env,
      PYTHONPATH: [dir, SRC].join(":"),
      HOME: dir,
      PYTHONUNBUFFERED: "1",
    },
    stdin: "pipe",
    stdout: "pipe",
    stderr: "pipe",
  })

  const lineCbs: ((line: string) => void)[] = []
  const closeCbs: ((code: number | null) => void)[] = []
  ;(async () => {
    const reader = proc.stdout.getReader()
    const decoder = new TextDecoder()
    let buf = ""
    try {
      for (;;) {
        const { value, done } = await reader.read()
        if (done) break
        buf += decoder.decode(value, { stream: true })
        let nl: number
        while ((nl = buf.indexOf("\n")) >= 0) {
          const line = buf.slice(0, nl).trim()
          buf = buf.slice(nl + 1)
          if (line) for (const cb of lineCbs) cb(line)
        }
      }
    } catch {
      // stdout closed; the exit handler below reports the code.
    }
    const code = await proc.exited
    for (const cb of closeCbs) cb(code)
  })()

  const transport: Transport = {
    send(line) {
      proc.stdin.write(line + "\n")
    },
    onLine(cb) {
      lineCbs.push(cb)
    },
    onClose(cb) {
      closeCbs.push(cb)
    },
    close() {
      try {
        proc.stdin.end()
      } catch {
        // already closed
      }
    },
  }
  return {
    transport,
    proc,
    cleanup: async () => {
      transport.close()
      try {
        await Promise.race([proc.exited, Bun.sleep(3000)])
      } finally {
        if (proc.exitCode === null) proc.kill()
      }
    },
  }
}

const dirs: string[] = []
afterEach(() => {
  for (const d of dirs) rmSync(d, { recursive: true, force: true })
  dirs.length = 0
})

describe("real Python bridge + real Controller", () => {
  test("connect → open → send boots to ready and renders the reply once", async () => {
    const dir = mkdtempSync(join(tmpdir(), "muse-wave-d-"))
    dirs.push(dir)
    const { transport, cleanup } = spawnRealBridge(dir)
    const store = new Store()
    const ctl = new Controller(new Bridge(transport), store)

    try {
      await ctl.boot()
      expect(store.get().phase).toBe("ready")
      expect(store.get().vmId).toBe("")

      await ctl.send("ping")

      const deadline = Date.now() + 10_000
      while (Date.now() < deadline) {
        const s = store.get()
        const landed = s.messages.some((m) => m.role === "assistant" && m.text === "awake reply")
        if (landed && !s.awaiting) break
        await Bun.sleep(20)
      }

      const s = store.get()
      const users = s.messages.filter((m) => m.role === "user" && m.text === "ping")
      const replies = s.messages.filter((m) => m.role === "assistant" && m.text === "awake reply")
      expect(users.length).toBe(1)
      expect(replies.length).toBe(1)
      expect(s.awaiting).toBe(false)
      expect(s.thinkingSince).toBeNull()
      expect(s.draft).toBeNull()
      expect(s.pending.length).toBe(0)
    } finally {
      await cleanup()
    }
  })
})
