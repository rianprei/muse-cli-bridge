import { mkdtemp, readFile, rm, stat, writeFile } from "node:fs/promises"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { describe, expect, test } from "bun:test"
import { clipboardFilePath, copyText, osc52Payload } from "../src/clipboard"

const noWrite = () => {}
const noneExist = () => null

describe("clipboard", () => {
  test("OSC 52 payload is the exact terminal escape for a known UTF-8 string", () => {
    expect(osc52Payload("hello ✓")).toBe("\u001b]52;c;aGVsbG8g4pyT\u0007")
    expect(osc52Payload("")).toBe("\u001b]52;c;\u0007")
  })

  test("a TTY takes the OSC 52 path and sends only base64, never plaintext", async () => {
    const writes: string[] = []
    const secret = "secret token 123"
    const res = await copyText(secret, { isTTY: true, write: (s) => writes.push(s) })
    expect(res).toEqual({ ok: true, via: "osc52" })
    expect(writes).toEqual(["\u001b]52;c;c2VjcmV0IHRva2VuIDEyMw==\u0007"])
    expect(writes.join("")).not.toContain(secret)
  })

  test("without a TTY it tries list-form xclip with the text on stdin", async () => {
    const calls: { argv: string[]; text: string }[] = []
    const res = await copyText("payload", {
      isTTY: false,
      write: noWrite,
      which: (cmd) => (cmd === "xclip" ? "/usr/bin/xclip" : null),
      spawn: async (argv, text) => {
        calls.push({ argv, text })
        return true
      },
    })
    expect(res).toEqual({ ok: true, via: "xclip" })
    expect(calls).toEqual([{ argv: ["xclip", "-selection", "clipboard"], text: "payload" }])
  })

  test("a failing tool is swallowed and the next one is tried in order", async () => {
    const argv: string[][] = []
    const res = await copyText("next", {
      isTTY: false,
      write: noWrite,
      which: () => "/bin/tool",
      spawn: async (args) => {
        argv.push(args)
        if (args[0] === "wl-copy") throw new Error("no display")
        if (args[0] === "xclip") return false
        return true
      },
    })
    expect(res).toEqual({ ok: true, via: "xsel" })
    expect(argv).toEqual([["wl-copy"], ["xclip", "-selection", "clipboard"], ["xsel", "--clipboard", "--input"]])
  })

  test("last resort writes the text to a 0600 file under HOME", async () => {
    const home = await mkdtemp(join(tmpdir(), "muse-copy-"))
    try {
      const res = await copyText("cat me", { isTTY: false, write: noWrite, which: noneExist, home })
      expect(res).toEqual({ ok: true, via: "file" })
      expect(await readFile(clipboardFilePath(home), "utf8")).toBe("cat me")
      expect((await stat(clipboardFilePath(home))).mode & 0o777).toBe(0o600)

      // An older, looser file must be tightened too.
      await writeFile(clipboardFilePath(home), "old", { mode: 0o644 })
      await copyText("new", { isTTY: false, write: noWrite, which: noneExist, home })
      expect((await stat(clipboardFilePath(home))).mode & 0o777).toBe(0o600)
      expect(await readFile(clipboardFilePath(home), "utf8")).toBe("new")
    } finally {
      await rm(home, { recursive: true, force: true })
    }
  })

  test("copying never writes the text to the console or logs", async () => {
    const secret = "super-secret-copy-text"
    const home = await mkdtemp(join(tmpdir(), "muse-quiet-"))
    const logged: unknown[][] = []
    const originals = { log: console.log, info: console.info, warn: console.warn, error: console.error, debug: console.debug }
    for (const key of Object.keys(originals) as (keyof typeof originals)[]) {
      console[key] = (...args: unknown[]) => { logged.push([key, ...args]) }
    }
    try {
      await copyText(secret, { isTTY: true, write: noWrite })
      await copyText(secret, { isTTY: false, write: noWrite, which: noneExist, home })
    } finally {
      Object.assign(console, originals)
      await rm(home, { recursive: true, force: true })
    }
    expect(logged).toEqual([])
  })
})
