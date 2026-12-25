import { useEffect, useState } from "react"
import { useApp, useS } from "./context"
import { countUnread } from "./controller"
import type { ConnectionState } from "./protocol"
import type { View } from "./store"
import { theme, type ThemeName } from "./theme"
import { Kbd } from "./components/common"
import { WEB_LABELS, workspaceCountLabel, type ApprovalMode } from "./web"

/** Device ids are opaque; show just enough to tell two local machines apart. */
export function shortVmId(vmId: string, max = 8): string {
  return vmId.length > max ? vmId.slice(0, max) : vmId
}

/** `loaded` is a sentinel: an answered empty id or zero unread is real data. */
export type StatusSnapshot = { loaded: boolean; vmId: string; unread: number }
const STATUS_REFRESH_MS = 30_000

/**
 * Read the two read-only status methods through the bridge. The transport owns
 * ids and timeouts; nothing here touches a gateway directly. `loaded` flips on
 * the first successful answer so callers can render falsy answers verbatim
 * instead of falling back to stale boot data with `||`. Failures are silent.
 */
export function useStatusBridge(): StatusSnapshot {
  const { ctl } = useApp()
  const connection = useS((s) => s.connection)
  const [status, setStatus] = useState<StatusSnapshot>({ loaded: false, vmId: "", unread: 0 })
  useEffect(() => {
    let live = true
    const refresh = async () => {
      try {
        const res: any = await ctl.bridge.call("status")
        if (!live) return
        setStatus({
          loaded: true,
          vmId: typeof res?.vm_id === "string" ? res.vm_id : "",
          unread: countUnread(res?.unread) ?? 0,
        })
      } catch {
        // Keep whatever the connection events already gave us.
      }
      try {
        const res: any = await ctl.bridge.call("unread")
        const count = countUnread(res)
        if (live && count !== null) setStatus((prev) => ({ ...prev, loaded: true, unread: count }))
      } catch {
        // Some accounts do not expose an unread count; zero is fine.
      }
    }
    void refresh()
    // Long sessions would otherwise show a count frozen at boot.
    const timer = setInterval(() => void refresh(), STATUS_REFRESH_MS)
    return () => {
      live = false
      clearInterval(timer)
    }
  }, [ctl, connection])
  return status
}

export type DeviceSnapshot = { loaded: boolean; enrolled: boolean; online: boolean }
const DEVICE_REFRESH_MS = 5000

/** Read the embedded device link's state through the hidden local method. */
export function useDeviceBridge(): DeviceSnapshot {
  const { ctl } = useApp()
  const [state, setState] = useState<DeviceSnapshot>({ loaded: false, enrolled: false, online: false })
  useEffect(() => {
    let live = true
    const refresh = async () => {
      try {
        const res: any = await ctl.bridge.call("device_status")
        if (!live) return
        setState({
          loaded: true,
          enrolled: !!res?.enrolled,
          online: !!res?.online,
        })
      } catch {
        // The device link is optional; keep the last known state.
      }
    }
    void refresh()
    const timer = setInterval(() => void refresh(), DEVICE_REFRESH_MS)
    return () => {
      live = false
      clearInterval(timer)
    }
  }, [ctl])
  return state
}

const WORKSPACE_REFRESH_MS = 15_000

/** Read the number of allowlisted workspaces through the hidden local method. */
export function useWorkspaceBridge(): number | null {
  const { ctl } = useApp()
  const [count, setCount] = useState<number | null>(null)
  useEffect(() => {
    let live = true
    const refresh = async () => {
      try {
        const res: any = await ctl.bridge.call("device.workspaces")
        if (live && Array.isArray(res?.roots)) setCount(res.roots.length)
      } catch {
        // The workspace list is optional; keep the last known count.
      }
    }
    void refresh()
    const timer = setInterval(() => void refresh(), WORKSPACE_REFRESH_MS)
    return () => {
      live = false
      clearInterval(timer)
    }
  }, [ctl])
  return count
}

const APPROVAL_MODE_REFRESH_MS = 15_000

/** Mirror the persisted `device.mode` into the store for the status bar. */
export function useApprovalModeBridge(): ApprovalMode {
  const { ctl } = useApp()
  const mode = useS((s) => s.approvalMode)
  useEffect(() => {
    void ctl.loadApprovalMode()
    const timer = setInterval(() => void ctl.loadApprovalMode(), APPROVAL_MODE_REFRESH_MS)
    return () => clearInterval(timer)
  }, [ctl])
  return mode
}

export type StatusBarProps = {
  width?: number
  connection?: ConnectionState
  vmId?: string
  unread?: number
  approvalMode?: string
  deviceOnline?: boolean
  workspaceCount?: number | null
  activeTool?: string
  focus?: "composer" | "sidebar" | "list"
  view?: View
  awaiting?: boolean
  /** Active palette, shown on wide terminals; ^T switches it. */
  themeMode?: ThemeName
}

/**
 * Bottom status line: connection, short device id, unread count, the local
 * approval posture and the tool currently waiting on the user. The upstream
 * key hints stay in place on wide terminals so shortcuts do not disappear.
 */
export function StatusBar(props: StatusBarProps) {
  const width = props.width ?? 120
  const narrow = width < 90
  const tiny = width < 60
  const connection = props.connection ?? "offline"
  const vm = shortVmId(props.vmId ?? "")
  const unread = props.unread ?? 0
  const mode = props.approvalMode ?? WEB_LABELS.approvalMode
  const active = props.activeTool ?? ""
  const color =
    connection === "online" ? theme.green : connection === "offline" ? theme.red : connection === "auth_needed" ? theme.yellow : theme.textMuted

  return (
    <box height={1} flexDirection="row" backgroundColor={theme.surface} paddingX={1} flexShrink={0} gap={1}>
      <text fg={color} selectable={false}>
        {"●"}
      </text>
      <text fg={theme.textSoft} selectable={false}>
        {connection}
      </text>
      {tiny ? null : (
        <text fg={theme.textMuted} selectable={false}>
          {`· ${vm}`}
        </text>
      )}
      {props.deviceOnline === undefined || narrow || !!props.activeTool ? null : (
        <text fg={props.deviceOnline ? theme.green : theme.red} selectable={false}>
          {`· device ${props.deviceOnline ? "online" : "offline"}`}
        </text>
      )}
      {props.workspaceCount === undefined || narrow || !!props.activeTool ? null : (
        <text fg={theme.textFaint} selectable={false}>
          {`· ${workspaceCountLabel(props.workspaceCount)}`}
        </text>
      )}
      {tiny ? null : (
        <text fg={unread ? theme.yellow : theme.textFaint} selectable={false}>
          {`· ${unread} unread`}
        </text>
      )}
      <text fg={theme.textMuted} selectable={false}>
        {`· ${mode}`}
      </text>
      {props.themeMode && !narrow ? (
        <text fg={theme.textFaint} selectable={false}>
          {`· ${props.themeMode}`}
        </text>
      ) : null}
      {active && !narrow ? (
        <text fg={theme.link} selectable={false}>
          {`· tool: ${active}`}
        </text>
      ) : null}
      <box flexGrow={1} />
      {props.awaiting ? (
        <text fg={theme.textMuted} selectable={false}>
          {narrow ? "replying…" : "your Muse is replying…"}
        </text>
      ) : null}
      {!narrow ? (
        <>
          <Kbd k="^K" label={tiny ? "" : "go"} dim />
          <Kbd k="Tab" label={tiny ? "" : props.focus === "sidebar" ? "back" : "chats"} dim />
          {props.view === "chat" ? <Kbd k="/" label="commands" dim /> : null}
          <Kbd k="^N" label={tiny ? "" : "new chat"} dim />
        </>
      ) : null}
      <Kbd k="F1" label={tiny ? "" : "help"} dim />
    </box>
  )
}
