import type { ScrollBoxRenderable } from "@opentui/core"
import { useKeyboard, useTerminalDimensions } from "@opentui/react"
import { useEffect, useRef } from "react"
import { useApp, useS } from "./context"
import { requiredParams } from "./methods"
import { SIDEBAR_MIN, VIEWS, sidebarVisible, type View } from "./store"
import {
  StatusBar,
  useApprovalModeBridge,
  useDeviceBridge,
  useStatusBridge,
  useWorkspaceBridge,
} from "./statusbar"
import { theme } from "./theme"
import { WEB_LABELS } from "./web"
import { Composer, type ComposerHandle } from "./components/Composer"
import { Header } from "./components/Header"
import { ApproveOverlay, Confirm, Detail, GoPalette, Help, JsonParamsInput, PathInput, Prompt, Toasts, WorkspaceInput } from "./components/Overlays"
import { MAIL_SPLIT, Panel, feedDetail, feedMeta, goalDetail, ideaDetail, panelItems, runDetail, scheduleLine, taskDetail, taskName } from "./components/Panels"
import { RIGHT_PANEL_WIDTH, RightPanel } from "./components/RightPanel"
import { SIDEBAR_WIDTH, Sidebar } from "./components/Sidebar"
import { Splash } from "./components/Splash"
import { Transcript } from "./components/Transcript"
import { Palette } from "./palette"

function Overlay() {
  const { ctl } = useApp()
  const overlay = useS((s) => s.overlay)
  if (!overlay) return null
  switch (overlay.kind) {
    case "palette":
      return (
        <Palette
          filter={overlay.query}
          onSelect={(method) => {
            // Methods with required params need a JSON frame before dispatch;
            // the rest go straight to the controller's gate + bridge call.
            const fields = requiredParams(method)
            if (fields.length) ctl.setOverlay({ kind: "json", method, fields })
            else {
              ctl.setOverlay(null)
              void ctl.dispatchMethod(method).catch(() => {})
            }
          }}
          onFilterChange={(query) => ctl.store.set((s) => (s.overlay?.kind === "palette" ? { overlay: { kind: "palette", query } } : {}))}
          onClose={() => ctl.setOverlay(null)}
        />
      )
    case "go":
      return <GoPalette query={overlay.query} />
    case "help":
      return <Help />
    case "prompt":
      return <Prompt {...overlay} />
    case "json":
      return <JsonParamsInput method={overlay.method} fields={overlay.fields} />
    case "path":
      return <PathInput title={overlay.title} placeholder={overlay.placeholder} />
    case "workspace":
      return <WorkspaceInput error={overlay.error} />
    case "confirm":
      return <Confirm {...overlay} />
    case "detail":
      return <Detail {...overlay} />
    case "approve":
      return <ApproveOverlay action={overlay.label ?? overlay.action} detail={overlay.detail} onDecision={(d) => void ctl.decideApproval(d)} />
  }
}

export function App() {
  const { ctl, store } = useApp()
  const phase = useS((s) => s.phase)
  const view = useS((s) => s.view)
  const focus = useS((s) => s.focus)
  const overlay = useS((s) => s.overlay)
  const sidebarOpen = useS((s) => s.sidebarOpen)
  const sidebarPeek = useS((s) => s.sidebarPeek)
  const rightPanelOpen = useS((s) => s.rightPanelOpen)
  const connection = useS((s) => s.connection)
  const vmId = useS((s) => s.vmId)
  const unread = useS((s) => s.unread)
  const activeTool = useS((s) => s.activeTool)
  const awaiting = useS((s) => s.awaiting)
  // Subscribing here repaints the whole tree when the live theme binding swaps.
  const themeMode = useS((s) => s.themeMode)
  const status = useStatusBridge()
  const device = useDeviceBridge()
  const workspaceCount = useWorkspaceBridge()
  const approvalMode = useApprovalModeBridge()
  const dims = useTerminalDimensions()
  const transcript = useRef<ScrollBoxRenderable>(null)
  const composer = useRef<ComposerHandle>(null)
  const showSidebar = sidebarVisible({ sidebarOpen, sidebarPeek }, dims.width)
  // Web topology: navigation | main chat | right detail panel. The panel needs
  // room to breathe, so it only fits once the terminal is wide enough.
  const showRightPanel = rightPanelOpen && dims.width >= 110
  const mainWidth = dims.width - (showSidebar ? SIDEBAR_WIDTH : 0) - (showRightPanel ? RIGHT_PANEL_WIDTH : 0)

  useEffect(() => {
    if (!showSidebar && focus === "sidebar") store.set({ focus: view === "chat" ? "composer" : "list" })
    if (sidebarPeek && focus !== "sidebar") store.set({ sidebarPeek: false })
  }, [showSidebar, focus, view, sidebarPeek])

  async function pageUp() {
    const sb = transcript.current
    if (!sb) return
    if (sb.scrollTop <= 0) {
      // Pin the oldest message in place while the older page lands above it. React
      // commits the new rows a frame or two after the store changes, so hold the
      // anchor briefly rather than releasing it on the next layout.
      const first = sb.content.getChildren().find((c) => c.id.startsWith("msg-"))
      const release = first ? sb.anchor(first) : null
      await ctl.loadOlder()
      if (release) setTimeout(() => sb.isDestroyed || sb.afterLayout(release), 250)
    } else sb.scrollBy(-Math.max(3, Math.floor(sb.viewport.height * 0.8)))
  }

  function panelAction(name: string): boolean {
    const s = store.get()
    const v = s.view as Exclude<View, "chat">
    const items = panelItems(s, v)
    const it = items[Math.min(s.selected[v], items.length - 1)]
    if (name === "r") {
      ctl.loadView(v, true)
      return true
    }
    if (!it) return false
    if (name === "return" || name === "space") {
      switch (it.kind) {
        case "feed":
          ctl.showDetail(`${it.v.emoji ? `${it.v.emoji} ` : ""}${it.v.title}`, feedMeta(it.v), async () => feedDetail(it.v))
          return true
        case "goal":
          ctl.showDetail(it.v.title, it.v.status, async () => goalDetail(await ctl.bridge.request("goal", { id: it.v.id })) || it.v.subtitle || "")
          return true
        case "idea":
          ctl.showDetail(it.v.title, `${it.section}  ·  press x in the list to have your Muse do it`, async () => ideaDetail(await ctl.bridge.request("idea", { id: it.v.id })) || it.v.summary || "")
          return true
        case "task":
          ctl.showDetail(taskName(it.v), scheduleLine(it.v), async () => {
            const res = await ctl.bridge.request("task_runs", { job: it.v.id, limit: 10 })
            return taskDetail(it.v, res.runs ?? [])
          })
          return true
        case "run":
          ctl.showDetail(it.task || "Task run", it.v.status ?? "", async () => runDetail(it.v))
          return true
        case "thread":
          if (mainWidth - 4 >= MAIL_SPLIT) ctl.openMailThread(it.v.id)
          else
            ctl.showDetail(it.v.subject || "(no subject)", it.v.last_from, async () => {
              const res = await ctl.bridge.request("email_thread", { id: it.v.id })
              return (res.messages ?? []).map((m) => `**${m.from ?? ""}** · ${m.date ?? ""}\n\n${m.text ?? ""}`).join("\n\n---\n\n")
            })
          return true
        case "file":
          ctl.download(it.v.path)
          return true
      }
    }
    if (it.kind === "feed" && (name === "l" || name === "h" || name === "d")) {
      ctl.react(it.v.id, name === "l" ? "like" : name === "h" ? "love" : "dislike")
      return true
    }
    if (it.kind === "idea" && name === "x") {
      // runIdea opens the approval modal itself; no second confirmation.
      ctl.runIdea(it.v.id, it.v.title)
      return true
    }
    return false
  }

  function sidebarKey(name: string, shift: boolean): boolean {
    const s = store.get()
    const list = s.sessions.data ?? []
    const cur = list[s.sidebarIndex]
    const move = (d: number) => store.set({ sidebarIndex: Math.max(0, Math.min(list.length - 1, s.sidebarIndex + d)) })
    if (name === "up" || name === "k") return move(-1), true
    if (name === "down" || name === "j") return move(1), true
    if (name === "home") return store.set({ sidebarIndex: 0 }), true
    if (name === "end") return store.set({ sidebarIndex: list.length - 1 }), true
    if (name === "pageup") return move(-10), true
    if (name === "pagedown") return move(10), true
    if (name === "n") return ctl.setOverlay({ kind: "prompt", title: "New chat", placeholder: "What's it about?", initial: "", action: "new_chat" }), true
    if (!cur) return false
    if (name === "return" || name === "space" || name === "right" || name === "l") {
      ctl.openChat({ session_id: cur.session_id, title: cur.title })
      return true
    }
    const sid = cur.session_id
    if (!sid) {
      if (["r", "p", "a", "delete", "backspace"].includes(name)) ctl.toast("Your main chat stays put: it can't be renamed, pinned or removed.")
      return ["r", "p", "a", "delete", "backspace"].includes(name)
    }
    if (name === "r") {
      ctl.setOverlay({ kind: "prompt", title: "Rename chat", placeholder: "New title", initial: cur.title, action: "rename", target: sid })
      return true
    }
    if (name === "p") return ctl.sessionOp(cur.pinned ? "unpin" : "pin", sid), true
    if (name === "a")
      return (
        ctl.setOverlay({ kind: "confirm", title: "Archive this chat?", body: `“${cur.title}” moves out of your list. Ctrl+Z right after brings it back; later, restore it on muse.ai.`, confirm: "Archive", run: () => ctl.sessionOp("archive", sid) }),
        true
      )
    if (name === "delete" || (name === "backspace" && shift) || name === "x")
      // sessionOp("delete") opens the approval modal itself: one confirmation.
      return (void ctl.sessionOp("delete", sid), true)
    return false
  }

  function listKey(name: string): boolean {
    const s = store.get()
    const v = s.view as Exclude<View, "chat">
    const n = panelItems(s, v).length
    // Data can shrink under a stored index (a refresh, a delete).
    const cur = Math.min(s.selected[v], Math.max(0, n - 1))
    const set = (i: number) => store.set({ selected: { ...s.selected, [v]: Math.max(0, Math.min(n - 1, i)) } })
    if (name === "up" || name === "k") return set(cur - 1), true
    if (name === "down" || name === "j") return set(cur + 1), true
    if (name === "home" || name === "g") return set(0), true
    if (name === "end") return set(n - 1), true
    if (name === "pageup") return set(cur - 5), true
    if (name === "pagedown") return set(cur + 5), true
    return panelAction(name)
  }

  useKeyboard((key) => {
    if (key.defaultPrevented || key.eventType === "release") return
    const s = store.get()
    const name = key.name
    const done = () => key.preventDefault()
    if (key.ctrl && name === "q") return done(), ctl.onQuit()
    if (s.phase !== "ready") {
      if (key.ctrl && name === "c") return done(), ctl.onQuit()
      return
    }
    // Keep these ahead of Ctrl+C, which clears the composer then quits.
    if (key.ctrl && key.shift && name === "c") return done(), void ctl.copyTranscript()
    if (key.ctrl && name === "y") return done(), void ctl.copyLastReply()
    // Full live event trace (operator opt-in): open the dedicated panel.
    if (key.ctrl && ((key.shift && name === "t") || name === "e")) {
      done()
      store.set({ rightPanelOpen: true, rightPanelSection: WEB_LABELS.trace })
      return
    }
    // Device invokes expire fast; let the human decide without hunting for
    // the panel. The bridge still verifies the fingerprint on every grant.
    if (key.ctrl && key.shift && name === "g") return done(), void ctl.decideNextDeviceApproval("deny")
    if (key.ctrl && name === "g") return done(), void ctl.decideNextDeviceApproval("approve")
    if (key.ctrl && name === "c") {
      done()
      if (s.overlay) {
        // Dropping an approval overlay without a decision leaves activeTool
        // stuck and the mutating request unanswered. Ctrl+C denies it.
        if (s.overlay.kind === "approve") return void ctl.decideApproval("deny")
        return ctl.setOverlay(null)
      }
      if (composer.current?.clear()) return
      return ctl.onQuit()
    }
    if (s.overlay) {
      if (name === "escape") {
        done()
        // The command palette owns Esc: the first press clears its filter and
        // the second closes it (through onClose). The approval modal owns Esc
        // as "deny" so no mutating action slips through when it is dismissed.
        if (s.overlay.kind === "approve") return void ctl.decideApproval("deny")
        if (s.overlay.kind !== "palette") ctl.setOverlay(null)
      } else if (s.overlay.kind === "help" && (name === "q" || name === "f1" || name === "?")) {
        done()
        ctl.setOverlay(null)
      }
      return
    }
    if (key.ctrl && name === "k") return done(), ctl.setOverlay({ kind: "palette", query: "" })
    if (key.ctrl && name === "p") return done(), ctl.setOverlay({ kind: "go", query: "" })
    // `?` (Shift+/) is help from any non-composer focus. The bare `/` rule
    // below would otherwise swallow it as the command palette.
    if ((name === "?" || (key.shift && name === "/")) && s.focus !== "composer") return done(), ctl.setOverlay({ kind: "help" })
    // `/` opens the same palette when focus isn't in the composer. In the
    // composer it stays the upstream slash-command prefix (see Composer).
    if (name === "/" && s.focus !== "composer") return done(), ctl.setOverlay({ kind: "palette", query: "" })
    if (key.ctrl && name === "n") return done(), ctl.setOverlay({ kind: "prompt", title: "New chat", placeholder: "What's it about?", initial: "", action: "new_chat" })
    if (key.ctrl && name === "b") return done(), store.set({ sidebarOpen: !showSidebar, sidebarPeek: false })
    if (key.ctrl && name === "t") return done(), ctl.toggleTheme()
    // Keyboard fallback for the Configurações toggle: plain Ctrl+A belongs to
    // text selection in the composer, so the posture chord carries Shift.
    if (key.ctrl && key.shift && name.toLowerCase() === "a") return done(), void ctl.toggleApprovalMode()
    if (key.ctrl && name === "z" && ctl.canUndo()) return done(), void ctl.undoArchive()
    if (name === "f1") return done(), ctl.setOverlay({ kind: "help" })
    const digit = /^[1-7]$/.test(name) ? Number(name) : 0
    if (digit && (key.meta || key.option || s.focus !== "composer")) return done(), ctl.go(VIEWS[digit - 1]!.id)
    // Tab completes a slash command; the composer handles that itself.
    if (name === "tab" && s.focus === "composer" && composer.current?.menuOpen()) return
    if (name === "tab" && !key.ctrl) {
      done()
      if (s.focus === "sidebar") return store.set({ focus: s.view === "chat" ? "composer" : "list" })
      if (showSidebar) return store.set({ focus: "sidebar" })
      if (dims.width >= SIDEBAR_MIN) return store.set({ sidebarPeek: true, focus: "sidebar" })
      return
    }
    if (s.focus === "sidebar") {
      if (name === "escape") return done(), store.set({ focus: s.view === "chat" ? "composer" : "list" })
      if (sidebarKey(name, key.shift)) return done()
      return
    }
    if (s.view === "chat") {
      if (name === "pageup") return done(), void pageUp()
      if (name === "pagedown") {
        done()
        const sb = transcript.current
        if (sb) sb.scrollBy(Math.max(3, Math.floor(sb.viewport.height * 0.8)))
        return
      }
      if (key.ctrl && name === "end") return done(), transcript.current?.scrollTo(Infinity)
      return
    }
    if (s.focus === "list") {
      if (name === "escape") {
        done()
        if (s.view === "mail" && s.mailThread.status !== "idle") return store.set({ mailThread: { status: "idle" } })
        return ctl.go("chat")
      }
      if (listKey(name)) return done()
    }
  })

  if (phase !== "ready") return <Splash />

  return (
    <box width="100%" height="100%" flexDirection="column" backgroundColor={theme.bg}>
      <Header width={dims.width} />
      <box flexDirection="row" flexGrow={1} minHeight={0}>
        {showSidebar ? <Sidebar /> : null}
        <box flexDirection="column" flexGrow={1} minWidth={0}>
          {view === "chat" ? (
            <>
              <Transcript ref={transcript} />
              <Composer ref={composer} focused={focus === "composer" && !overlay} />
              <box height={1} flexShrink={0} />
            </>
          ) : (
            <Panel view={view} width={mainWidth - 4} />
          )}
        </box>
        {showRightPanel ? <RightPanel /> : null}
      </box>
      <StatusBar
        width={dims.width}
        connection={connection}
        vmId={status.loaded ? status.vmId : vmId}
        unread={status.loaded ? status.unread : unread}
        deviceOnline={device.loaded ? device.online : undefined}
        workspaceCount={workspaceCount}
        approvalMode={approvalMode}
        activeTool={activeTool}
        focus={focus}
        view={view}
        awaiting={awaiting}
        themeMode={themeMode}
      />
      <Toasts />
      <Overlay />
    </box>
  )
}
