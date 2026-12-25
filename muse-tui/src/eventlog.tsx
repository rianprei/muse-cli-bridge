import { useEffect, useState } from "react"
import { truncate } from "./format"
import type { EventRow } from "./protocol"
import { theme } from "./theme"

/**
 * Presentation-only view of the bridge's audited event log. It never fetches
 * anything itself: the owner feeds it rows and handles `onReplay(seq)` through
 * `bridge.call`, so no secret-bearing gateway request can originate here.
 */

/**
 * Render an event's wall-clock `ts` (Unix seconds) as a fixed-width UTC time.
 * UTC keeps the column deterministic across machines; the seq column stays the
 * authoritative order. Missing/invalid timestamps render nothing.
 */
export function eventTime(ts?: number): string {
  if (typeof ts !== "number" || !Number.isFinite(ts)) return ""
  const d = new Date(ts * 1000)
  if (Number.isNaN(d.getTime())) return ""
  return d.toISOString().slice(11, 19)
}

/** Defensive sort: the bridge already returns seq order, but a caller may not. */
export function visibleEvents(events: EventRow[], filterKind = ""): EventRow[] {
  const rows = filterKind ? events.filter((e) => e.kind === filterKind) : [...events]
  return rows.sort((a, b) => a.seq - b.seq)
}

export function distinctKinds(events: EventRow[]): string[] {
  return [...new Set(events.map((e) => e.kind))].sort()
}

export function mergeEvents(previous: EventRow[], incoming: EventRow[]): EventRow[] {
  const bySeq = new Map(previous.map((e) => [e.seq, e]))
  for (const e of incoming) bySeq.set(e.seq, e)
  return [...bySeq.values()].sort((a, b) => a.seq - b.seq)
}

export type PendingApproval = { approvalId: string; action: string; seq: number }

/** Reduce `approval.requested` rows minus their decision rows to what is pending. */
export function pendingApprovals(events: EventRow[]): PendingApproval[] {
  const decided = new Set<string>()
  const pending = new Map<string, PendingApproval>()
  for (const e of visibleEvents(events)) {
    const id = e.payload?.approval_id
    if (typeof id !== "string" || !id) continue
    if (e.kind.startsWith("approval.") && e.kind !== "approval.requested") {
      decided.add(id)
      pending.delete(id)
    } else if (e.kind === "approval.requested" && !decided.has(id) && !pending.has(id)) {
      const action = typeof e.payload?.action === "string" ? e.payload.action : ""
      pending.set(id, { approvalId: id, action, seq: e.seq })
    }
  }
  return [...pending.values()].sort((a, b) => a.seq - b.seq)
}

export type EventLogPanelProps = {
  events: EventRow[]
  filterKind?: string
  onReplay?: (seq: number) => void
  onFilterChange?: (kind: string) => void
}

export function EventLogPanel({ events, filterKind = "", onReplay, onFilterChange }: EventLogPanelProps) {
  // Controlled when the owner supplies onFilterChange, uncontrolled otherwise.
  const [local, setLocal] = useState(filterKind)
  useEffect(() => setLocal(filterKind), [filterKind])
  const active = onFilterChange ? filterKind : local
  const choose = (kind: string) => {
    if (onFilterChange) onFilterChange(kind)
    else setLocal(kind)
  }
  const kinds = distinctKinds(events)
  const rows = visibleEvents(events, active)

  return (
    <box flexDirection="column" flexShrink={0}>
      {kinds.length ? (
        <box flexDirection="column" flexShrink={0}>
          <box height={1} onMouseDown={() => choose("")}>
            <text fg={!active ? "#FFFFFF" : theme.textMuted} selectable={false}>
              {`${!active ? "•" : " "} Todos`}
            </text>
          </box>
          {kinds.map((k) => (
            <box key={k} height={1} onMouseDown={() => choose(k)}>
              <text fg={active === k ? "#FFFFFF" : theme.textMuted} selectable={false}>
                {truncate(`${active === k ? "•" : " "} ${k}`, 24)}
              </text>
            </box>
          ))}
        </box>
      ) : null}
      {rows.map((e) => (
        <box key={e.seq} flexDirection="row" height={1} flexShrink={0}>
          <text fg={theme.textMuted} selectable={false}>
            {`#${e.seq}`.padEnd(5)}
          </text>
          {eventTime(e.ts) ? (
            <text fg={theme.textFaint} selectable={false}>
              {`${eventTime(e.ts)} `}
            </text>
          ) : null}
          <text fg={theme.link} selectable={false}>
            {`${e.kind} `}
          </text>
          <box onMouseDown={() => onReplay?.(e.seq)}>
            <text fg={theme.link} selectable={false}>
              {"Replay"}
            </text>
          </box>
        </box>
      ))}
      {!rows.length ? (
        <text fg={theme.textFaint} selectable={false}>
          {"Nenhum evento"}
        </text>
      ) : null}
    </box>
  )
}
