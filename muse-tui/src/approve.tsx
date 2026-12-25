import { useKeyboard, useTerminalDimensions } from "@opentui/react"
import { theme } from "./theme"
import { WEB_LABELS } from "./web"

// Mirrors `tui_bridge.MUTATING_METHODS` plus the two dynamic gates (session
// delete and `raw`). The Python bridge remains authoritative; this set only
// decides when the user must confirm before a dispatch.
//
// `raw` is gated unconditionally: only the bridge knows the route table, so a
// caller-declared GET can still name a mutating route. Letting such a call
// through would return `pending` with no UI to approve it, stalling the action.
const GATED_METHODS = new Set(["idea_exec", "task_run", "session_delete", "download", "raw"])

export function isMutatingMethod(method: string, params: Record<string, unknown> = {}): boolean {
  if (GATED_METHODS.has(method)) return true
  if (method === "session_op" && params.op === "delete") return true
  return false
}

/** Content-free detail: parameter values may carry secrets, so only name the method. */
export function approvalDetail(method: string, params: Record<string, unknown>): string {
  if (method === "session_op" && params.op === "delete") return "method=session_op op=delete"
  return `method=${method}`
}

/**
 * Local confirmation for a mutating bridge action. Pure: it reports the
 * decision and never dispatches anything itself, so denying is a true no-op.
 */
export function ApproveModal(props: { action: string; detail: string; onDecision: (decision: "approve" | "deny") => void }) {
  const dims = useTerminalDimensions()
  useKeyboard((key) => {
    if (key.eventType === "release") return
    if (key.name === "return" || key.name === "kpenter" || key.name === "y" || key.name === "a") {
      key.preventDefault()
      props.onDecision("approve")
    } else if (key.name === "n" || key.name === "escape") {
      key.preventDefault()
      props.onDecision("deny")
    }
  })
  const w = Math.min(64, Math.max(24, dims.width - 4))
  return (
    <box position="absolute" left={0} top={0} width="100%" height="100%" backgroundColor="#000000AA" alignItems="center" zIndex={55}>
      <box height={Math.max(1, Math.floor(dims.height * 0.12))} />
      <box
        width={w}
        border
        borderStyle="rounded"
        borderColor={theme.yellow}
        backgroundColor={theme.card}
        flexDirection="column"
        title={` ${WEB_LABELS.approvals} `}
        titleAlignment="left"
        paddingX={1}
      >
        <box height={1} />
        <text fg={theme.textSoft} selectable={false}>
          {props.action}
        </text>
        <text fg={theme.textFaint} selectable={false}>
          {props.detail}
        </text>
        <box height={1} />
        <box flexDirection="row" gap={2}>
          <box onMouseDown={() => props.onDecision("approve")}>
            <text selectable={false}>
              <span fg="#FFFFFF" bg={theme.green}>{` ↵ ${WEB_LABELS.approve} `}</span>
            </text>
          </box>
          <box onMouseDown={() => props.onDecision("deny")}>
            <text selectable={false}>
              <span fg={theme.text} bg={theme.raised}>{` esc ${WEB_LABELS.deny} `}</span>
            </text>
          </box>
        </box>
      </box>
    </box>
  )
}
