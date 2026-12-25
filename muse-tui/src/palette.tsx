import { TextAttributes } from "@opentui/core"
import { useKeyboard, useTerminalDimensions } from "@opentui/react"
import { useState } from "react"
import { METHODS } from "./methods"
import { theme } from "./theme"

/**
 * Fuzzy substring filter over bridge method names.
 *
 * A direct substring hit always wins and keeps the bridge's declared order, so
 * "voi" offers `voices` then `voice`. If nothing contains the query verbatim we
 * fall back to a subsequence match (the usual fuzzy behaviour) so short
 * abbreviations such as "sa" still find `session_archive`.
 */
export function filterMethods(methods: readonly string[], filter: string): string[] {
  const q = filter.toLowerCase().trim()
  if (!q) return [...methods]
  const direct: string[] = []
  const fuzzy: string[] = []
  for (const method of methods) {
    const target = method.toLowerCase()
    if (target.includes(q)) {
      direct.push(method)
      continue
    }
    let at = 0
    let matched = true
    for (const ch of q) {
      if (ch === " ") continue
      const found = target.indexOf(ch, at)
      if (found < 0) {
        matched = false
        break
      }
      at = found + 1
    }
    if (matched) fuzzy.push(method)
  }
  return [...direct, ...fuzzy]
}

/**
 * Command palette for every method the Python bridge can answer.
 *
 * Pure on purpose: it holds only its own filter/selection and reports the
 * chosen method through `onSelect`, so the app can route it to
 * `bridge.call(method)` and tests can drive it without a bridge or store.
 * Esc clears a non-empty filter first; a second Esc (or Esc on an empty
 * filter) calls `onClose`.
 */
export function Palette(props: {
  filter?: string
  onSelect: (method: string) => void
  onFilterChange?: (value: string) => void
  onClose?: () => void
  methods?: readonly string[]
}) {
  const dims = useTerminalDimensions()
  const [q, setQ] = useState(props.filter ?? "")
  const [idx, setIdx] = useState(0)
  const methods = props.methods ?? METHODS
  const list = filterMethods(methods, q)
  const sel = Math.min(idx, Math.max(0, list.length - 1))
  const max = Math.max(5, Math.min(14, dims.height - 10))
  const start = Math.max(0, Math.min(sel - Math.floor(max / 2), list.length - max))
  const view = list.slice(start, start + max)

  useKeyboard((key) => {
    if (key.name === "escape") {
      key.preventDefault()
      if (q) {
        setQ("")
        setIdx(0)
        props.onFilterChange?.("")
      } else props.onClose?.()
      return
    }
    if (key.name === "up" || (key.ctrl && key.name === "p")) {
      key.preventDefault()
      setIdx((i) => Math.max(0, i - 1))
      return
    }
    if (key.name === "down" || (key.ctrl && key.name === "n")) {
      key.preventDefault()
      setIdx((i) => Math.min(list.length - 1, i + 1))
      return
    }
    if (key.name === "return" || key.name === "kpenter") {
      key.preventDefault()
      const method = list[sel]
      if (method) props.onSelect(method)
    }
  })

  const w = Math.min(72, Math.max(24, dims.width - 4))
  return (
    <box position="absolute" left={0} top={0} width="100%" height="100%" backgroundColor="#000000AA" alignItems="center" zIndex={50}>
      <box height={Math.max(1, Math.floor(dims.height * 0.1))} />
      <box width={w} border borderStyle="rounded" borderColor={theme.metaBlue} backgroundColor={theme.card} flexDirection="column" paddingX={1}>
        <box height={1}>
          <text fg={theme.textSoft} attributes={TextAttributes.BOLD} selectable={false}>
            {" Go anywhere "}
          </text>
        </box>
        <box flexDirection="row" height={1} marginTop={1}>
          <text fg={theme.metaBlue} selectable={false}>
            {"❯ "}
          </text>
          <input
            focused
            value={q}
            placeholder="Search the 42 commands + raw + workflow"
            placeholderColor={theme.textFaint}
            textColor="#FFFFFF"
            focusedTextColor="#FFFFFF"
            backgroundColor={theme.card}
            focusedBackgroundColor={theme.card}
            cursorColor={theme.metaBlue}
            onInput={(v) => {
              setQ(v)
              setIdx(0)
              props.onFilterChange?.(v)
            }}
            flexGrow={1}
          />
        </box>
        <box height={1} />
        {view.map((method, i) => {
          const on = start + i === sel
          return (
            <box key={method} flexDirection="row" height={1} backgroundColor={on ? theme.selection : undefined}>
              <text fg={on ? theme.metaBlue : theme.textFaint} selectable={false}>
                {on ? "▎" : " "}
              </text>
              <text fg={on ? "#FFFFFF" : theme.text} selectable={false}>
                {` ${method}`}
              </text>
            </box>
          )
        })}
        {!list.length ? (
          <text fg={theme.textMuted} selectable={false}>
            {"Nothing matches. Try another word."}
          </text>
        ) : null}
        <box flexDirection="row" gap={2} marginTop={1}>
          <text fg={theme.textFaint} selectable={false}>
            {"↑↓ move   ↵ bridge.call   esc clear/close"}
          </text>
        </box>
      </box>
    </box>
  )
}
