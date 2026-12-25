import { TextAttributes, type InputRenderable } from "@opentui/core"
import { useKeyboard, useTerminalDimensions } from "@opentui/react"
import { useMemo, useRef, useState, type ReactNode } from "react"
import type { Controller } from "../controller"
import { useApp, useRenderNode, useS, useSyntaxStyle, useTick } from "../context"
import { fuzzyScore, truncate } from "../format"
import { VIEWS, sidebarVisible, type State } from "../store"
import { gradientAt, theme } from "../theme"
import { WEB_LABELS } from "../web"
import { GradientText, Kbd, spinner } from "./common"

type Cmd = { id: string; group: string; icon?: string; label: string; hint?: string; run: () => void }

export function paletteCommands(ctl: Controller, s: State, width = 120): Cmd[] {
  const shown = sidebarVisible(s, width)
  const cmds: Cmd[] = []
  VIEWS.forEach((v, i) => cmds.push({ id: `go-${v.id}`, group: "Go to", icon: v.icon, label: v.label, hint: `Alt+${i + 1}`, run: () => ctl.go(v.id) }))
  const sid = s.chat.session_id
  cmds.push(
    { id: "new", group: "Actions", label: "New chat", hint: "Ctrl+N", run: () => ctl.setOverlay({ kind: "prompt", title: "New chat", placeholder: "What's it about?", initial: "", action: "new_chat" }) },
    { id: "main", group: "Actions", label: WEB_LABELS.backToConversation, run: () => ctl.openChat({ session_id: null, title: "main chat" }) },
  )
  if (sid) {
    const cur = s.sessions.data?.find((x) => x.session_id === sid)
    cmds.push(
      { id: "rename", group: "Actions", label: "Rename this chat", run: () => ctl.setOverlay({ kind: "prompt", title: "Rename chat", placeholder: "New title", initial: s.chat.title, action: "rename" }) },
      { id: "pin", group: "Actions", label: cur?.pinned ? "Unpin this chat" : "Pin this chat", run: () => ctl.sessionOp(cur?.pinned ? "unpin" : "pin", sid) },
      {
        id: "archive",
        group: "Actions",
        label: "Archive this chat",
        run: () => ctl.setOverlay({ kind: "confirm", title: "Archive this chat?", body: `“${s.chat.title}” moves out of your list. Ctrl+Z right after brings it back; later, restore it on muse.ai.`, confirm: "Archive", run: () => ctl.sessionOp("archive", sid) }),
      },
      {
        id: "delete",
        group: "Actions",
        label: "Delete this chat",
        // sessionOp("delete") opens the approval modal itself: one confirmation.
        run: () => void ctl.sessionOp("delete", sid),
      },
    )
  }
  cmds.push(
    { id: "older", group: "Actions", label: "Load older messages", run: () => (ctl.go("chat"), ctl.loadOlder()) },
    { id: "copy-reply", group: "Actions", label: "Copy the last reply", hint: "Ctrl+Y", run: () => void ctl.copyLastReply() },
    { id: "copy-transcript", group: "Actions", label: "Copy the transcript as markdown", hint: "Ctrl+Shift+C", run: () => void ctl.copyTranscript() },
    { id: "sidebar", group: "Actions", label: shown ? "Hide the chat list" : "Show the chat list", hint: "Ctrl+B", run: () => ctl.store.set({ sidebarOpen: !shown, sidebarPeek: false }) },
    { id: "refresh", group: "Actions", label: "Refresh chats", run: () => ctl.refreshSessions() },
    { id: "login", group: "Actions", label: "Sign in again from the browser", run: () => ctl.login() },
    { id: "help", group: "Actions", label: "Keys and commands", hint: "F1", run: () => ctl.setOverlay({ kind: "help" }) },
    { id: "quit", group: "Actions", label: "Quit", hint: "Ctrl+Q", run: () => ctl.onQuit() },
  )
  for (const x of s.sessions.data ?? []) {
    const main = !x.session_id
    cmds.push({
      id: `chat-${x.session_id ?? "main"}`,
      group: "Chats",
      icon: main ? "◆" : x.pinned ? "★" : "#",
      label: main ? "Main chat" : x.title || "untitled",
      hint: x.unread ? `${x.unread} new` : undefined,
      run: () => ctl.openChat({ session_id: x.session_id, title: x.title }),
    })
  }
  return cmds
}

function Modal(props: { width: number; title?: string; children: ReactNode; borderColor?: string; top?: number }) {
  const dims = useTerminalDimensions()
  const w = Math.min(props.width, dims.width - 4)
  return (
    <box position="absolute" left={0} top={0} width="100%" height="100%" backgroundColor="#000000AA" alignItems="center" zIndex={50}>
      <box height={props.top ?? Math.max(1, Math.floor(dims.height * 0.12))} />
      <box
        width={w}
        border
        borderStyle="rounded"
        borderColor={props.borderColor ?? theme.metaBlue}
        backgroundColor={theme.card}
        flexDirection="column"
        title={props.title ? ` ${props.title} ` : undefined}
        titleAlignment="left"
        paddingX={1}
      >
        {props.children}
      </box>
    </box>
  )
}

/**
 * Upstream "go anywhere" navigation palette (chats, spaces, actions). Kept on
 * Ctrl+P; Ctrl+K now opens the bridge-method command palette in `palette.tsx`.
 */
export function GoPalette(props: { query: string }) {
  const { ctl } = useApp()
  const sessions = useS((x) => x.sessions)
  const chat = useS((x) => x.chat)
  const sidebarOpen = useS((x) => x.sidebarOpen)
  const [q, setQ] = useState(props.query)
  const [idx, setIdx] = useState(0)
  const dims = useTerminalDimensions()
  const all = useMemo(() => paletteCommands(ctl, ctl.store.get(), dims.width), [ctl, sessions, chat, sidebarOpen, dims.width])
  const list = useMemo(() => {
    if (!q.trim()) return all
    return all
      .map((c) => ({ c, score: fuzzyScore(q, c.label + " " + c.group) }))
      .filter((x) => x.score >= 0)
      .sort((a, b) => b.score - a.score)
      .map((x) => x.c)
  }, [q, all])
  const max = Math.max(4, Math.min(14, dims.height - 12))
  const sel = Math.min(idx, Math.max(0, list.length - 1))
  const start = Math.max(0, Math.min(sel - Math.floor(max / 2), list.length - max))
  const view = list.slice(start, start + max)

  useKeyboard((key) => {
    if (key.name === "up" || (key.ctrl && key.name === "p")) {
      setIdx((i) => Math.max(0, Math.min(i, list.length - 1) - 1))
      key.preventDefault()
    } else if (key.name === "down" || (key.ctrl && key.name === "n")) {
      setIdx((i) => Math.min(list.length - 1, i + 1))
      key.preventDefault()
    } else if (key.name === "return") {
      const c = list[sel]
      key.preventDefault()
      ctl.setOverlay(null)
      c?.run()
    }
  })

  return (
    <Modal width={72} title="Go anywhere">
      <box flexDirection="row" height={1} marginTop={1}>
        <text fg={theme.metaBlue}>{"❯ "}</text>
        <input
          focused
          value={q}
          placeholder="Search chats, spaces and actions"
          placeholderColor={theme.textFaint}
          textColor="#FFFFFF"
          focusedTextColor="#FFFFFF"
          backgroundColor={theme.card}
          focusedBackgroundColor={theme.card}
          cursorColor={theme.metaBlue}
          onInput={(v) => {
            setQ(v)
            setIdx(0)
          }}
          flexGrow={1}
        />
      </box>
      <box height={1} />
      {view.map((c, i) => {
        const on = start + i === sel
        const prev = start + i > 0 ? list[start + i - 1] : undefined
        const header = !q.trim() && c.group !== prev?.group
        return (
          <box key={c.id} flexDirection="column">
            {header ? (
              <text fg={theme.textMuted} attributes={TextAttributes.BOLD}>
                {c.group.toUpperCase()}
              </text>
            ) : null}
            <box
              flexDirection="row"
              height={1}
              backgroundColor={on ? theme.selection : undefined}
              onMouseDown={() => {
                ctl.setOverlay(null)
                c.run()
              }}
            >
              <text fg={on ? theme.metaBlue : theme.card}>{"▎"}</text>
              <text fg={on ? theme.metaBlue : theme.textMuted}>{`${c.icon ?? "›"}  `}</text>
              <text fg={on ? "#FFFFFF" : theme.text}>{truncate(c.label, 49)}</text>
              <box flexGrow={1} />
              <text fg={on ? theme.textSoft : theme.textFaint}>{c.hint ?? (q.trim() ? c.group : "")}</text>
              <text>{" "}</text>
            </box>
          </box>
        )
      })}
      {!list.length ? <text fg={theme.textMuted}>Nothing matches. Try another word.</text> : null}
      <box flexDirection="row" gap={2} marginTop={1}>
        <Kbd k="↑↓" label="move" dim />
        <Kbd k="↵" label="go" dim />
        <Kbd k="esc" label="close" dim />
      </box>
    </Modal>
  )
}

export function Prompt(props: { title: string; placeholder: string; initial: string; action: "new_chat" | "rename"; target?: string }) {
  const { ctl } = useApp()
  const chat = useS((s) => s.chat)
  const ref = useRef<InputRenderable>(null)
  const submit = (v: string) => {
    ctl.setOverlay(null)
    const target = props.target ?? chat.session_id
    if (props.action === "new_chat") ctl.newChat(v.trim())
    else if (props.action === "rename" && target && v.trim() && v.trim() !== props.initial) ctl.sessionOp("rename", target, v.trim())
  }
  return (
    <Modal width={60} title={props.title}>
      <box height={1} />
      <box border borderStyle="rounded" borderColor={theme.metaBlue} backgroundColor={theme.raised} paddingX={1} height={3}>
        <input
          ref={ref}
          focused
          value={props.initial}
          placeholder={props.placeholder}
          placeholderColor={theme.textMuted}
          textColor="#FFFFFF"
          focusedTextColor="#FFFFFF"
          backgroundColor={theme.raised}
          focusedBackgroundColor={theme.raised}
          cursorColor={theme.metaBlue}
          onSubmit={(v) => submit(String(v ?? ref.current?.value ?? ""))}
        />
      </box>
      <box flexDirection="row" gap={2} marginBottom={0}>
        <Kbd k="↵" label={props.action === "new_chat" ? "start chat" : "save"} dim />
        <Kbd k="esc" label="cancel" dim />
        {props.action === "new_chat" ? <text fg={theme.textFaint}>a title is optional</text> : null}
      </box>
    </Modal>
  )
}

/**
 * JSON params for a palette method that cannot run with `{}`. The parse is
 * owned by the controller so a bad frame yields one fixed, secret-free toast.
 * Esc is handled by the App (it closes every non-palette overlay).
 */
export function JsonParamsInput(props: { method: string; fields: readonly string[] }) {
  const { ctl } = useApp()
  const ref = useRef<InputRenderable>(null)
  const hint = props.fields.join(", ")
  return (
    <Modal width={70} title={`Params · ${props.method}`}>
      <box height={1} />
      <text fg={theme.textSoft} selectable={false}>
        {`Required: ${hint}`}
      </text>
      <box height={1} />
      <box border borderStyle="rounded" borderColor={theme.metaBlue} backgroundColor={theme.raised} paddingX={1} height={3}>
        <input
          ref={ref}
          focused
          value=""
          placeholder={`{"${props.fields[0] ?? "key"}": ...}`}
          placeholderColor={theme.textMuted}
          textColor="#FFFFFF"
          focusedTextColor="#FFFFFF"
          backgroundColor={theme.raised}
          focusedBackgroundColor={theme.raised}
          cursorColor={theme.metaBlue}
          onSubmit={(v) => ctl.submitMethodParams(props.method, String(v ?? ref.current?.value ?? ""))}
        />
      </box>
      <box height={1} />
      <box flexDirection="row" gap={2}>
        <Kbd k="↵" label="dispatch" dim />
        <Kbd k="esc" label="cancel" dim />
      </box>
    </Modal>
  )
}

/** Local path reference added as a composer chip; no upload happens here. */
export function PathInput(props: { title: string; placeholder: string }) {
  const { ctl } = useApp()
  const ref = useRef<InputRenderable>(null)
  return (
    <Modal width={70} title={props.title}>
      <box height={1} />
      <box border borderStyle="rounded" borderColor={theme.metaBlue} backgroundColor={theme.raised} paddingX={1} height={3}>
        <input
          ref={ref}
          focused
          value=""
          placeholder={props.placeholder}
          placeholderColor={theme.textMuted}
          textColor="#FFFFFF"
          focusedTextColor="#FFFFFF"
          backgroundColor={theme.raised}
          focusedBackgroundColor={theme.raised}
          cursorColor={theme.metaBlue}
          onSubmit={(v) => {
            ctl.addAttachment(String(v ?? ref.current?.value ?? ""))
            ctl.setOverlay(null)
          }}
        />
      </box>
      <box height={1} />
      <box flexDirection="row" gap={2}>
        <Kbd k="↵" label="attach path" dim />
        <Kbd k="esc" label="cancel" dim />
        <text fg={theme.textFaint}>local path only · no file is uploaded</text>
      </box>
    </Modal>
  )
}

/** Wave 2: add one workspace root to the headless daemon's allowlist. */
export function WorkspaceInput(props: { error?: string }) {
  const { ctl } = useApp()
  const ref = useRef<InputRenderable>(null)
  return (
    <Modal width={70} title={WEB_LABELS.addWorkspace}>
      <box height={1} />
      <text fg={theme.textSoft} selectable={false}>
        {WEB_LABELS.workspacePaths}
      </text>
      <box height={1} />
      <box border borderStyle="rounded" borderColor={theme.metaBlue} backgroundColor={theme.raised} paddingX={1} height={3}>
        <input
          ref={ref}
          focused
          value=""
          placeholder={WEB_LABELS.workspacePlaceholder}
          placeholderColor={theme.textMuted}
          textColor="#FFFFFF"
          focusedTextColor="#FFFFFF"
          backgroundColor={theme.raised}
          focusedBackgroundColor={theme.raised}
          cursorColor={theme.metaBlue}
          onSubmit={(v) => void ctl.addWorkspace(String(v ?? ref.current?.value ?? ""))}
        />
      </box>
      {props.error ? (
        <text fg={theme.red} selectable={false}>
          {props.error}
        </text>
      ) : null}
      <box height={1} />
      <box flexDirection="row" gap={2}>
        <Kbd k="↵" label="add" dim />
        <Kbd k="esc" label="cancel" dim />
        <text fg={theme.textFaint}>local directory · must already exist</text>
      </box>
    </Modal>
  )
}

export function Confirm(props: { title: string; body: string; confirm: string; danger?: boolean; run: () => void }) {
  const { ctl } = useApp()
  useKeyboard((key) => {
    // Modifier chords belong to the app: Ctrl+Y copies, Ctrl+C closes. Without
    // this guard Ctrl+Y would confirm a destructive `Confirm` as a bare `y`.
    if (key.defaultPrevented || key.eventType === "release" || key.ctrl || key.meta || key.option) return
    if (key.name === "return" || key.name === "kpenter" || key.name === "y") {
      key.preventDefault()
      ctl.setOverlay(null)
      props.run()
    } else if (key.name === "n") {
      key.preventDefault()
      ctl.setOverlay(null)
    }
  })
  const color = props.danger ? theme.red : theme.metaBlue
  return (
    <Modal width={58} title={props.title} borderColor={color} top={8}>
      <box height={1} />
      <text fg={theme.text} wrapMode="word">
        {props.body}
      </text>
      <box height={1} />
      <box flexDirection="row" gap={2}>
        <box onMouseDown={() => (ctl.setOverlay(null), props.run())}>
          <text>
            <span fg="#FFFFFF" bg={color}>{` ↵ ${props.confirm} `}</span>
          </text>
        </box>
        <box onMouseDown={() => ctl.setOverlay(null)}>
          <text>
            <span fg={theme.text} bg={theme.raised}>{" esc Cancel "}</span>
          </text>
        </box>
      </box>
    </Modal>
  )
}

/**
 * Gate for a mutating bridge action. Keyboard handlers in child components run
 * before the App's global handler, so this one must ignore every modifier
 * chord: Ctrl+Y copies, Ctrl+C quits/denies and Ctrl+G decides a device
 * request. Only a bare approval key counts — a chord must never slip through
 * as `y`/`a` and dispatch a mutation by accident. Escape always denies.
 */
export function ApproveOverlay(props: { action: string; detail: string; onDecision: (decision: "approve" | "deny") => void }) {
  const dims = useTerminalDimensions()
  useKeyboard((key) => {
    if (key.defaultPrevented || key.eventType === "release") return
    if (key.ctrl || key.meta || key.option) return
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

function detailHeight(body: string, w: number, max: number, loading: boolean): number {
  if (loading) return 3
  const est = (body || " ").split("\n").reduce((n, l) => n + Math.max(1, Math.ceil(l.length / Math.max(10, w))), 0) + 2
  return Math.max(3, Math.min(max, est))
}

export function Detail(props: { title: string; subtitle?: string; body: string; loading?: boolean }) {
  const style = useSyntaxStyle()
  const renderNode = useRenderNode()
  const dims = useTerminalDimensions()
  const tick = useTick(80, !!props.loading)
  return (
    <Modal width={92} title={truncate(props.title, 70)} top={2}>
      {props.subtitle ? <text fg={theme.textMuted}>{props.subtitle}</text> : null}
      <box height={1} />
      <scrollbox height={detailHeight(props.body, Math.min(92, dims.width - 4) - 4, dims.height - 12, !!props.loading)} focused>
        {props.loading ? (
          <text fg={theme.textMuted}>{`${spinner(tick)} loading…`}</text>
        ) : (
          <markdown content={props.body || "_Nothing more to show._"} syntaxStyle={style} renderNode={renderNode} internalBlockMode="top-level" conceal fg={theme.text} />
        )}
      </scrollbox>
      <box flexDirection="row" gap={2} marginTop={1}>
        <Kbd k="↑↓" label="scroll" dim />
        <Kbd k="esc" label="close" dim />
      </box>
    </Modal>
  )
}

const HELP: [string, [string, string][]][] = [
  [
    "Everywhere",
    [
      ["Ctrl+K", "command palette: bridge methods"],
      ["Ctrl+P", "go anywhere: chats and actions"],
      ["Alt+1…7", "Chat, Feed, Goals, Ideas, Tasks, Mail, Files"],
      ["Tab", "switch between the chat list and the main pane"],
      ["Ctrl+N", "new side chat"],
      ["Ctrl+B", "show or hide the chat list"],
      ["Ctrl+T", "switch the light/dark theme"],
      ["Ctrl+Y", "copy the last reply to the clipboard"],
      ["Ctrl+G", "approve the next device request"],
      ["Ctrl+Shift+G", "deny the next device request"],
      ["Ctrl+E / Ctrl+Shift+T", "open the live Trace panel (trace on)"],
      ["Ctrl+Shift+A", "cycle approval mode: on-request → trusted → auto"],
      ["Ctrl+Shift+C", "copy the transcript as markdown"],
      ["Ctrl+End", "jump to the latest message"],
      ["F1  /  ?", "this help"],
      ["Ctrl+C", "clear the message box, or quit when it's empty"],
      ["Ctrl+Q", "quit"],
    ],
  ],
  [
    "Approvals",
    [
      ["on-request", "every mutating action asks first (default)"],
      ["trusted", "workspace actions auto-approved; others ask"],
      ["auto", "device commands run without asking"],
    ],
  ],
  [
    "Chat",
    [
      ["↵", "send"],
      ["Shift+↵  Ctrl+J", "new line"],
      ["/", "commands: /new /rename /feed /login …"],
      ["↑ in an empty box", "bring back what you sent"],
      ["PgUp PgDn", "scroll; PgUp at the top loads older messages"],
      ["click a file", "download it to ~/Downloads/muse"],
    ],
  ],
  [
    "Chat list",
    [
      ["↑↓ ↵", "move, open"],
      ["n  r  p", "new, rename, pin or unpin"],
      ["a  Del", "archive, delete"],
      ["Ctrl+Z", "undo an archive, right after"],
    ],
  ],
]

export function Help() {
  const version = useS((s) => s.version)
  return (
    <Modal width={70} title="Keys" top={2}>
      <box height={1} />
      {HELP.map(([group, rows], gi) => (
        <box key={group} flexDirection="column" marginBottom={1}>
          <text fg={gradientAt(gi / HELP.length)} attributes={TextAttributes.BOLD}>
            {group.toUpperCase()}
          </text>
          {rows.map(([k, d]) => (
            <box key={k} flexDirection="row" height={1}>
              <text fg={theme.link}>{k.padEnd(20)}</text>
              <text fg={theme.textSoft}>{d}</text>
            </box>
          ))}
        </box>
      ))}
      <box flexDirection="row">
        <GradientText text="◆ muse-cli" />
        <text fg={theme.textFaint}>{` ${version} · plain mode: muse-cli chat`}</text>
      </box>
    </Modal>
  )
}

export function Toasts() {
  const toasts = useS((s) => s.toasts)
  if (!toasts.length) return null
  return (
    <box position="absolute" right={3} bottom={6} flexDirection="column" alignItems="flex-end" zIndex={60} gap={0}>
      {toasts.map((t) => {
        const color = t.level === "error" ? theme.red : t.level === "success" ? theme.green : theme.metaBlue
        const icon = t.level === "error" ? "✕" : t.level === "success" ? "✓" : "◆"
        return (
          <box key={t.id} border={["left"]} borderColor={color} backgroundColor={theme.raised} paddingX={1} maxWidth={60}>
            <text wrapMode="word">
              <span fg={color}>{`${icon} `}</span>
              <span fg={theme.text}>{t.text}</span>
            </text>
          </box>
        )
      })}
    </box>
  )
}
