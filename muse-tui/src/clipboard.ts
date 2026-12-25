import { chmod, mkdir, writeFile } from "node:fs/promises"
import { homedir } from "node:os"
import { join } from "node:path"

export type CopyResult = { ok: boolean; via: string }

/**
 * Test seam. Production uses the defaults; tests inject a fake TTY, writer,
 * command lookup and spawner so no escape sequence or subprocess is emitted.
 */
type CopyDeps = {
  isTTY?: boolean
  write?: (chunk: string) => void
  which?: (cmd: string) => string | null
  spawn?: (argv: string[], text: string) => Promise<boolean>
  home?: string
}

/** OSC 52 clipboard set: `c` = system clipboard, base64 = UTF-8 payload. */
export function osc52Payload(text: string): string {
  return `\u001b]52;c;${Buffer.from(text, "utf8").toString("base64")}\u0007`
}

export function clipboardDir(home?: string): string {
  return join(home ?? process.env.HOME ?? homedir(), ".config", "muse-cli")
}

export function clipboardFilePath(home?: string): string {
  return join(clipboardDir(home), "clipboard.txt")
}

// List-form argv only: no shell, no interpolation, text travels through stdin.
const TOOLS: [string, string[]][] = [
  ["wl-copy", ["wl-copy"]],
  ["xclip", ["xclip", "-selection", "clipboard"]],
  ["xsel", ["xsel", "--clipboard", "--input"]],
]

async function runTool(argv: string[], text: string): Promise<boolean> {
  try {
    const child = Bun.spawn(argv, {
      stdin: new Blob([text], { type: "text/plain" }),
      stdout: "ignore",
      stderr: "ignore",
    })
    return (await child.exited) === 0
  } catch {
    return false
  }
}

/**
 * Copy `text` with the least friction available. The text is never logged:
 * stdout gets only the base64 OSC 52 payload, subprocesses get it on stdin,
 * and failures collapse to a fixed `via` label.
 */
export async function copyText(text: string, deps: CopyDeps = {}): Promise<CopyResult> {
  const write = deps.write ?? ((chunk: string) => { process.stdout.write(chunk) })
  const isTTY = deps.isTTY ?? !!process.stdout.isTTY
  // Always send the escape — some hosts misreport isTTY — but only claim
  // success when a terminal is really attached to receive it.
  try { write(osc52Payload(text)) } catch { /* terminal is gone; try fallbacks */ }
  if (isTTY) return { ok: true, via: "osc52" }

  const which = deps.which ?? ((cmd: string) => Bun.which(cmd))
  const spawn = deps.spawn ?? runTool
  for (const [name, argv] of TOOLS) {
    try {
      if (!which(name)) continue
      if (await spawn(argv, text)) return { ok: true, via: name }
    } catch { /* try the next clipboard tool */ }
  }

  // Last resort: a private file the user can always `cat`.
  try {
    const dir = clipboardDir(deps.home)
    const file = join(dir, "clipboard.txt")
    await mkdir(dir, { recursive: true, mode: 0o700 })
    await writeFile(file, text, { encoding: "utf8", mode: 0o600 })
    await chmod(file, 0o600) // writeFile keeps the old mode for an existing file
    return { ok: true, via: "file" }
  } catch {
    return { ok: false, via: "none" }
  }
}
