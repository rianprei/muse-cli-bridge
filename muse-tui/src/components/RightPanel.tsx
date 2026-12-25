import { TextAttributes } from "@opentui/core"
import { useKeyboard } from "@opentui/react"
import { useCallback, useEffect, useRef, useState } from "react"
import { useApp, useS } from "../context"
import { EventLogPanel, mergeEvents } from "../eventlog"
import { truncate } from "../format"
import type { DeviceApproval, EventRow } from "../protocol"
import {
  approvalPollDelay,
  clampIndex,
  normalizeApprovals,
  safeDetail,
  withoutApproval,
  type PanelSection,
} from "../store"
import { theme } from "../theme"
import { WEB_LABELS, heartbeatDetail, heartbeatLabel, tasksScheduledLabel } from "../web"

export const RIGHT_PANEL_WIDTH = 38

export const PANEL_SECTIONS: PanelSection[] = [
  WEB_LABELS.activity,
  WEB_LABELS.approvals,
  WEB_LABELS.identity,
  WEB_LABELS.tasks,
  WEB_LABELS.settings,
  WEB_LABELS.trace,
]

const AUTO_MODE_LABEL = "Modo automático · sem aprovações"
const NAV_HINT = "↑↓ escolhe · ↵/a aprova · d nega"
// Ctrl+Shift+A belongs to the mode toggle; Ctrl+D = "decisions" stays free.
const FOCUS_HINT = "Ctrl+D: focar aprovações"

/** Wrap a redacted approval detail so the command/path stays readable. */
function detailLines(text: string, width: number, max = 3): string[] {
  const safe = safeDetail(text)
  const w = Math.max(8, Math.floor(width))
  const lines: string[] = []
  for (let i = 0; i < safe.length && lines.length < max; i += w) {
    lines.push(safe.slice(i, i + w))
  }
  return lines
}

function rowsOf(value: unknown): EventRow[] {
  if (!value || typeof value !== "object") return []
  const rows = (value as { events?: unknown }).events
  return Array.isArray(rows) ? (rows as EventRow[]) : []
}

/**
 * Web-faithful right detail panel. The four captured sections stay in the
 * same order and grouping as muse.ai; their content is backed exclusively by
 * local bridge methods (`replay`, `event_log`, `approve`, `tasks`) so no secret
 * can travel through a gateway frame or be printed into the UI.
 */
export function RightPanel() {
  const { ctl } = useApp()
  const section = useS((s) => s.rightPanelSection)
  const identity = useS((s) => s.identity)
  const vmId = useS((s) => s.vmId)
  const tasks = useS((s) => s.tasks)
  const workspaces = useS((s) => s.workspaces)
  const approvalMode = useS((s) => s.approvalMode)
  const traceRows = useS((s) => s.traceRows)
  const rightPanelOpen = useS((s) => s.rightPanelOpen)
  const focus = useS((s) => s.focus)
  const overlay = useS((s) => s.overlay)
  const [events, setEvents] = useState<EventRow[]>([])
  const [approvals, setApprovals] = useState<DeviceApproval[]>([])
  const [selected, setSelected] = useState(0)
  const [panelFocus, setPanelFocus] = useState(false)
  const [filterKind, setFilterKind] = useState("")
  const [heartbeat, setHeartbeat] = useState<string | null>(null)

  // Polls and decisions race: a late reply must never revive a row already
  // decided locally, and a failed decision must be allowed to come back.
  const decidedRef = useRef<Set<string>>(new Set())
  const busyRef = useRef<Set<string>>(new Set())
  const generationRef = useRef(0)
  const approvalsRef = useRef(approvals)
  const selectedRef = useRef(selected)
  approvalsRef.current = approvals
  selectedRef.current = selected

  const close = () => ctl.store.set({ rightPanelOpen: false })
  const open = (s: PanelSection) => ctl.store.set({ rightPanelOpen: true, rightPanelSection: s })

  const loadEvents = useCallback(async () => {
    try {
      setEvents(rowsOf(await ctl.bridge.call("replay", {})))
    } catch {
      setEvents([])
    }
  }, [ctl])

  useEffect(() => {
    void loadEvents()
  }, [loadEvents, section])

  useEffect(() => {
    if (section === WEB_LABELS.tasks || section === WEB_LABELS.settings) void ctl.loadView("tasks")
  }, [section, ctl])

  // Aprovações shows REAL pending device approvals from the bridge child's
  // shared workflow — the full command/path detail, not an event-log guess.
  const loadApprovals = useCallback(async (): Promise<boolean> => {
    const gen = ++generationRef.current
    try {
      const res: any = await ctl.bridge.call("device_approvals", {})
      const rows = normalizeApprovals(res, decidedRef.current)
      if (gen !== generationRef.current) return true
      setApprovals(rows)
      setSelected((i) => clampIndex(i, rows.length))
      return true
    } catch {
      // A transient bridge failure must not erase real pending requests that
      // are still waiting for a human; the poll retries with backoff.
      return false
    }
  }, [ctl])

  useEffect(() => {
    if (section !== WEB_LABELS.approvals || !rightPanelOpen) {
      // Leaving the panel drops stale rows and local decision state so a
      // later visit always reflects the bridge, not an old snapshot.
      decidedRef.current.clear()
      busyRef.current.clear()
      setApprovals([])
      setSelected(0)
      setPanelFocus(false)
      return
    }
    let alive = true
    let failures = 0
    let timer: ReturnType<typeof setTimeout> | null = null
    const tick = async () => {
      if (!alive) return
      const ok = await loadApprovals()
      if (!alive) return
      failures = ok ? 0 : failures + 1
      timer = setTimeout(() => void tick(), approvalPollDelay(failures))
    }
    void tick()
    return () => {
      alive = false
      if (timer) clearTimeout(timer)
    }
  }, [section, rightPanelOpen, loadApprovals])

  // Keyboard focus is modal to this panel; an overlay or the composer takes
  // priority, so never leave the panel holding keys the user cannot see.
  useEffect(() => {
    if (overlay || focus === "composer") setPanelFocus(false)
  }, [overlay, focus])

  // Configurações shows live task count, feed heartbeat and the device's
  // allowlisted workspace roots through hidden local bridge methods. Every
  // call degrades to an "unavailable" fallback; no secret is ever rendered.
  useEffect(() => {
    if (section !== WEB_LABELS.settings) return
    void ctl.loadWorkspaces()
  }, [section, ctl])

  useEffect(() => {
    if (section !== WEB_LABELS.settings) return
    let alive = true
    void ctl.bridge
      .call("raw", { method: "feed.status", body: {}, params: {}, timeout: 5 })
      .then((res) => { if (alive) setHeartbeat(heartbeatDetail(res)) })
      .catch(() => { if (alive) setHeartbeat(null) })
    return () => { alive = false }
  }, [section, ctl])

  // "Replay" is the local superpower the web lacks: record the user action in
  // the audited log, then re-read everything after that seq through the same
  // bridge. Both calls go through `bridge.call` — never a gateway fetch.
  const replayFrom = useCallback(
    async (seq: number) => {
      try {
        await ctl.bridge.call("event_log", { kind: "ui.replay", payload: { after_seq: seq } })
        const res = await ctl.bridge.call("replay", { after_seq: seq })
        setEvents((prev) => mergeEvents(prev, rowsOf(res)))
      } catch {
        // Keep the timeline we already have if the bridge is unavailable.
      }
    },
    [ctl],
  )

  const decide = async (approvalId: string, decision: "approve" | "deny") => {
    if (busyRef.current.has(approvalId)) return
    busyRef.current.add(approvalId)
    // Hide it now and keep polls from restoring it while the decision is in
    // flight. On failure the guard is released so the next poll brings it back.
    decidedRef.current.add(approvalId)
    setApprovals((prev) => withoutApproval(prev, approvalId))
    setSelected((i) => clampIndex(i, Math.max(0, approvalsRef.current.length - 1)))
    let ok = false
    try {
      // Bind the decision to this exact pending id; the bridge verifies it.
      const res: any = await ctl.bridge.call("device_approve", { approval_id: approvalId, decision })
      const status = typeof res?.status === "string" ? res.status : ""
      ok = status !== "error" && status !== "unknown" && status !== "pending"
      if (!ok) ctl.toast("Could not record that decision.", "error")
    } catch {
      ctl.toast("Could not record that decision.", "error")
    } finally {
      if (!ok) decidedRef.current.delete(approvalId)
      busyRef.current.delete(approvalId)
    }
    await loadApprovals()
    if (ok) await loadEvents()
  }

  useKeyboard((key) => {
    if (key.defaultPrevented || key.eventType === "release") return
    const s = ctl.store.get()
    if (!s.rightPanelOpen || s.rightPanelSection !== WEB_LABELS.approvals || s.overlay) return
    const done = () => key.preventDefault()
    // Ctrl+G already approves the oldest request globally; Ctrl+D focuses the
    // panel so j/k/Enter act on the visible selection instead. It works in
    // both legacy and kitty keyboard modes (no Shift bit required).
    if (key.ctrl && !key.meta && !key.option && key.name.toLowerCase() === "d") {
      done()
      setPanelFocus((v) => !v)
      return
    }
    if (!panelFocus) return
    if (key.ctrl || key.meta || key.option || key.super || key.hyper) return
    const rows = approvalsRef.current
    const name = key.name
    if (name === "up" || name === "k") {
      done()
      setSelected((i) => clampIndex(i - 1, rows.length))
      return
    }
    if (name === "down" || name === "j") {
      done()
      setSelected((i) => clampIndex(i + 1, rows.length))
      return
    }
    if (name === "home" || name === "g") {
      done()
      setSelected(0)
      return
    }
    if (name === "end" || (name === "G" && key.shift)) {
      done()
      setSelected(Math.max(0, rows.length - 1))
      return
    }
    if (name === "escape") {
      done()
      setPanelFocus(false)
      return
    }
    if (!rows.length) return
    const id = rows[clampIndex(selectedRef.current, rows.length)]!.approval_id
    if (name === "return" || name === "kpenter" || name === "enter" || name === "a" || name === "y") {
      done()
      void decide(id, "approve")
    } else if (name === "d" || name === "n" || name === "delete" || name === "backspace") {
      done()
      void decide(id, "deny")
    }
  })

  const name = typeof identity?.name === "string" && identity.name ? identity.name : "Muse"

  return (
    <box
      width={RIGHT_PANEL_WIDTH}
      flexShrink={0}
      flexDirection="column"
      backgroundColor={theme.surface}
      border={["left"]}
      borderColor={theme.divider}
      paddingX={1}
    >
      <box flexDirection="row" height={1} marginTop={1} flexShrink={0}>
        <text fg={theme.textSoft} attributes={TextAttributes.BOLD} selectable={false}>
          {section}
        </text>
        <box flexGrow={1} />
        <box onMouseDown={close}>
          <text fg={theme.link} selectable={false}>
            {WEB_LABELS.closePanel}
          </text>
        </box>
      </box>
      <box height={1} flexShrink={0} />
      <box flexDirection="column" flexShrink={0}>
        {PANEL_SECTIONS.map((s) => {
          const on = s === section
          return (
            <box key={s} flexDirection="row" height={1} onMouseDown={() => open(s)}>
              <text fg={on ? "#FFFFFF" : theme.textMuted} selectable={false}>
                {`${on ? "▎" : " "} ${s}`}
              </text>
            </box>
          )
        })}
      </box>
      <box height={1} flexShrink={0} />
      <scrollbox flexGrow={1} flexBasis={0} minHeight={0} scrollbarOptions={{ visible: false }}>
        {section === WEB_LABELS.activity ? (
          <box flexDirection="column">
            <text fg={theme.textFaint} selectable={false}>
              {`${events.length} eventos`}
            </text>
            <EventLogPanel events={events} filterKind={filterKind} onFilterChange={setFilterKind} onReplay={replayFrom} />
          </box>
        ) : null}
        {section === WEB_LABELS.trace ? (
          <box flexDirection="column">
            <text fg={theme.textFaint} selectable={false}>
              {traceRows.length
                ? `${traceRows.length} eventos ao vivo · ${traceRows[traceRows.length - 1]!.source}`
                : "Trace desligado. Use: muse-cli-bridge trace on"}
            </text>
            {traceRows.slice(-80).map((r) => (
              <box key={r.key} flexDirection="column" paddingBottom={1}>
                <text fg={r.source === "device" ? theme.metaBlue : theme.green} selectable={false} wrapMode="word">
                  {`${r.source === "device" ? "⚙" : "◆"} ${r.event.slice(0, 60)}`}
                </text>
                {r.detail ? (
                  <text fg={theme.textSoft} selectable={false} wrapMode="word">
                    {r.detail.slice(0, 300)}
                  </text>
                ) : null}
              </box>
            ))}
          </box>
        ) : null}
        {section === WEB_LABELS.approvals ? (
          <box flexDirection="column">
            <text fg={approvalMode === "auto" ? theme.yellow : theme.textFaint} selectable={false}>
              {approvalMode === "auto" ? AUTO_MODE_LABEL : `${WEB_LABELS.approvals} · ${approvalMode}`}
            </text>
            <text fg={panelFocus ? theme.green : theme.textFaint} selectable={false}>
              {panelFocus ? `▸ ${NAV_HINT}` : `  ${FOCUS_HINT}`}
            </text>
            {approvals.length ? (
              approvals.map((a, i) => {
                const on = panelFocus && i === selected
                return (
                  <box
                    key={a.approval_id}
                    flexDirection="column"
                    onMouseDown={() => { setSelected(i); setPanelFocus(true) }}
                  >
                    {detailLines(a.detail, RIGHT_PANEL_WIDTH - 4).map((line, li) => (
                      <text key={li} fg={on ? "#FFFFFF" : theme.textSoft} selectable={false}>
                        {line}
                      </text>
                    ))}
                    <text fg={on ? theme.green : theme.textFaint} selectable={false}>
                      {`${on ? "▸ " : "  "}${truncate(`${a.action} · ${a.approval_id}`, RIGHT_PANEL_WIDTH - 6)}`}
                    </text>
                    <box flexDirection="row" height={1}>
                      <box onMouseDown={() => void decide(a.approval_id, "approve")}>
                        <text fg={theme.green} selectable={false}>
                          {`${WEB_LABELS.approve} `}
                        </text>
                      </box>
                      <box onMouseDown={() => void decide(a.approval_id, "deny")}>
                        <text fg={theme.red} selectable={false}>
                          {WEB_LABELS.deny}
                        </text>
                      </box>
                    </box>
                  </box>
                )
              })
            ) : (
              <text fg={theme.textFaint} selectable={false}>
                {"Nenhuma aprovação pendente"}
              </text>
            )}
          </box>
        ) : null}
        {section === WEB_LABELS.identity ? (
          <box flexDirection="column">
            <text fg={theme.textSoft} selectable={false}>
              {truncate(name, RIGHT_PANEL_WIDTH - 4)}
            </text>
            <text fg={theme.textFaint} selectable={false}>
              {vmId ? `device-local · ${truncate(vmId, 12)}` : "device-local"}
            </text>
          </box>
        ) : null}
        {section === WEB_LABELS.tasks ? (
          <box flexDirection="column">
            {(tasks.data?.tasks ?? []).map((t) => (
              <box key={t.id} flexDirection="column">
                <text fg={theme.textSoft} selectable={false}>
                  {truncate(t.title || t.id, RIGHT_PANEL_WIDTH - 4)}
                </text>
                <text fg={theme.textFaint} selectable={false}>
                  {truncate(t.schedule ?? "", RIGHT_PANEL_WIDTH - 4)}
                </text>
              </box>
            ))}
          </box>
        ) : null}
        {section === WEB_LABELS.settings ? (
          <box flexDirection="column">
            <text fg={theme.textSoft} selectable={false}>
              {tasksScheduledLabel(tasks.status === "ready" && tasks.data ? tasks.data.tasks.length : null)}
            </text>
            <text fg={theme.textMuted} selectable={false}>
              {heartbeatLabel(heartbeat)}
            </text>
            <box onMouseDown={() => ctl.go("tasks")}>
              <text fg={theme.link} selectable={false}>
                {WEB_LABELS.viewAllTasks}
              </text>
            </box>
            <box height={1} flexShrink={0} />
            <text fg={theme.textSoft} selectable={false}>
              {WEB_LABELS.workspacePaths}
            </text>
            {workspaces.length ? (
              workspaces.map((root) => (
                <box key={root} flexDirection="row" height={1}>
                  <text fg={theme.textFaint} selectable={false}>
                    {truncate(root, RIGHT_PANEL_WIDTH - 14)}
                  </text>
                  <box flexGrow={1} />
                  <box onMouseDown={() => void ctl.removeWorkspace(root)}>
                    <text fg={theme.red} selectable={false}>
                      {WEB_LABELS.removeWorkspace}
                    </text>
                  </box>
                </box>
              ))
            ) : (
              <text fg={theme.textFaint} selectable={false}>
                {"(nenhum)"}
              </text>
            )}
            <box onMouseDown={() => ctl.openWorkspaceInput()}>
              <text fg={theme.link} selectable={false}>
                {`＋ ${WEB_LABELS.addWorkspace}`}
              </text>
            </box>
            <box height={1} flexShrink={0} />
            <box onMouseDown={() => void ctl.toggleApprovalMode()}>
              <text fg={theme.link} selectable={false}>
                {`${WEB_LABELS.toggleApprovalMode}: ${approvalMode}`}
              </text>
            </box>
          </box>
        ) : null}
      </scrollbox>
      <box height={1} flexShrink={0} />
      {/* The three captured account actions stay visible in every section. */}
      <box flexDirection="column" paddingX={1} flexShrink={0}>
        <box onMouseDown={() => ctl.toast("The Muse app is a web download; this local TUI has nothing to install.")}>
          <text fg={theme.link} selectable={false}>
            {WEB_LABELS.downloadApp}
          </text>
        </box>
        <box onMouseDown={() => ctl.openChat({ session_id: null, title: "main chat" })}>
          <text fg={theme.link} selectable={false}>
            {WEB_LABELS.backToConversation}
          </text>
        </box>
        <box onMouseDown={() => open(WEB_LABELS.identity)}>
          <text fg={theme.link} selectable={false}>
            {WEB_LABELS.avatarOptions}
          </text>
        </box>
      </box>
    </box>
  )
}
