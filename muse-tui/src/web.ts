/**
 * Portuguese labels captured from the logged-in muse.ai web UI, plus the
 * helpers that reproduce its navigation/date grouping. Kept in one module so
 * the sidebar, header, composer and right panel cannot drift apart — and so
 * tests can assert the exact strings the user sees.
 */
export const WEB_LABELS = {
  conversation: "Conversa",
  search: "Pesquisar",
  createSpace: "Criar um espaço",
  downloadApp: "Baixar o app Muse",
  activity: "Atividade",
  trace: "Trace",
  approvals: "Aprovações",
  identity: "Identidade",
  settings: "Configurações",
  attach: "Anexar arquivo",
  closePanel: "Fechar painel",
  connect: "Ligar",
  tasks: "Tarefas",
  viewAllTasks: "Ver todas as tarefas programadas",
  backToConversation: "Voltar à conversa principal",
  avatarOptions: "Opções de avatar",
  yesterday: "Ontem",
  // Approval decision buttons and the default posture shown in the status bar.
  approve: "Aprovar",
  deny: "Negar",
  approvalMode: "on-request",
  // Wave 3: explicit approval posture, toggled from Configurações.
  toggleApprovalMode: "Alternar modo de aprovação",
  trustedModeToast:
    "Modo confiável: ações dentro do workspace são aprovadas automaticamente. Fora do workspace, a aprovação continua necessária.",
  onRequestModeToast: "Aprovação sob demanda: cada ação pede confirmação.",
  autoModeToast: "Modo automático: comandos do dispositivo executam sem pedir aprovação.",
  approvalModeFailedToast: "Não foi possível alterar o modo de aprovação.",
  // A mode changed from the CLI is mirrored by the 15 s refresh; name it so the
  // toast is legible even when the user never opened Configurações.
  approvalModeChanged: "Approval mode changed",
  // Approval surfacing in the chat area. Keep the English prefix used by the
  // original device.approval toast so the existing UI copy does not drift.
  approvalNeeded: "Approval needed",
  approvalNeededFallback: "Approval needed from your device",
  // In auto mode the bridge executes without asking; a stale event must not
  // claim a decision is required.
  autoModeApproval: "Modo automático: comando do dispositivo executado sem aprovação.",
  // Wave 2: workspace roots in the Configurações panel.
  addWorkspace: "Adicionar workspace",
  removeWorkspace: "Remover",
  workspacePaths: "Diretórios permitidos",
  workspacePlaceholder: "/caminho/para/o/projeto",
} as const

/** The three values accepted from the local `device.mode` method. */
export type ApprovalMode = "on-request" | "trusted" | "auto"

/** Fail closed: anything but an exact known mode is the default posture. */
export function readApprovalMode(value: unknown): ApprovalMode {
  return value === "trusted" || value === "auto" ? value : "on-request"
}

/** Short, secret-free label for the status line and mode-change toasts. */
export function approvalModeShortLabel(mode: ApprovalMode): string {
  return mode === "trusted" || mode === "auto" ? mode : "on-request"
}

/** One place maps a mode to its explanation toast and emphasis, so the
 * Configurações toggle and a change made from the CLI cannot disagree. */
export function approvalModeToast(mode: ApprovalMode): { text: string; level: "info" | "success" } {
  if (mode === "trusted") return { text: WEB_LABELS.trustedModeToast, level: "info" }
  if (mode === "auto") return { text: WEB_LABELS.autoModeToast, level: "info" }
  return { text: WEB_LABELS.onRequestModeToast, level: "success" }
}

/** Fixed, secret-free errors shown when the bridge rejects a workspace path. */
export const INVALID_WORKSPACE_PATH = "invalid workspace path"
export const WORKSPACE_ROOT_FORBIDDEN = "filesystem root requires force"

/** Status-bar count; `null` means the bridge has not answered yet. */
export function workspaceCountLabel(count: number | null): string {
  if (count === null || !Number.isFinite(count)) return "workspaces indisponíveis"
  return `${count} ${count === 1 ? "workspace" : "workspaces"}`
}

/** Live count from `tasks`; null means the bridge has not answered yet. */
export function tasksScheduledLabel(count: number | null): string {
  if (count === null || !Number.isFinite(count)) return "Tarefas programadas indisponíveis"
  return `${count} ${count === 1 ? "tarefa programada" : "tarefas programadas"}`
}

/** Pull a short, secret-free status string out of a `feed.status` reply. */
export function heartbeatDetail(value: unknown): string | null {
  if (!value || typeof value !== "object") return null
  const outer = value as Record<string, any>
  const body = outer.body && typeof outer.body === "object" ? outer.body : outer
  const result = body.result && typeof body.result === "object" ? body.result : body
  for (const source of [result, body]) {
    const candidate = source.heartbeat ?? source.heartbeat_status ?? source.status ?? source.next_run ?? source.interval ?? source.schedule
    if (typeof candidate === "string" && candidate.trim()) return candidate.trim().slice(0, 80)
    if (typeof candidate === "number" && Number.isFinite(candidate)) return String(candidate)
    if (candidate && typeof candidate === "object") {
      const inner = candidate.status ?? candidate.state ?? candidate.description ?? candidate.interval ?? candidate.next_run
      if (typeof inner === "string" && inner.trim()) return inner.trim().slice(0, 80)
    }
  }
  return null
}

/** Live heartbeat line; graceful fallback when the bridge has no answer. */
export function heartbeatLabel(detail: string | null): string {
  return detail ? `Heartbeat ${detail}` : "Heartbeat indisponível"
}

const MONTHS = ["Jan", "Fev", "Mar", "Abr", "Mai", "Jun", "Jul", "Ago", "Set", "Out", "Nov", "Dez"] as const

function startOfDay(ms: number): number {
  const d = new Date(ms)
  return new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime()
}

/** Web-style group header: Hoje / Ontem / weekday / "Nov 21". */
export function webDayLabel(ms: number, now = Date.now()): string {
  if (!ms) return ""
  const d = new Date(ms)
  const today = new Date(now)
  const diff = Math.round((startOfDay(now) - startOfDay(ms)) / 86_400_000)
  if (diff === 0) return "Hoje"
  if (diff === 1) return "Ontem"
  if (diff > 1 && diff < 7) return d.toLocaleDateString("pt-BR", { weekday: "long" })
  return `${MONTHS[d.getMonth()]} ${d.getDate()}${d.getFullYear() === today.getFullYear() ? "" : ` ${d.getFullYear()}`}`
}
