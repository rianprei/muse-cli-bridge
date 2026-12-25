//! App state + store (`muse-tui/src/store.ts`). [`Store`] is a
//! cheap-to-clone handle over `Arc<Mutex<State>>` so the render loop,
//! background polls and the controller share one state.

use crate::protocol::*;
use crate::theme::ThemeName;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum View {
    Chat,
    Feed,
    Goals,
    Ideas,
    Tasks,
    Mail,
    Files,
}

pub const VIEWS: [(View, &str, &str, &str); 7] = [
    (View::Chat, "Chat", "◆", "Talk with your Muse"),
    (View::Feed, "Feed", "◈", "Your daily editions"),
    (View::Goals, "Goals", "◎", "What you're working toward"),
    (View::Ideas, "Ideas", "◇", "Things your Muse can do"),
    (View::Tasks, "Tasks", "◷", "Reminders and recurring jobs"),
    (View::Mail, "Mail", "@", "Muse Mail inbox"),
    (View::Files, "Files", "▤", "Images and files in this chat"),
];

impl View {
    pub fn id(self) -> &'static str {
        match self {
            View::Chat => "chat",
            View::Feed => "feed",
            View::Goals => "goals",
            View::Ideas => "ideas",
            View::Tasks => "tasks",
            View::Mail => "mail",
            View::Files => "files",
        }
    }
    pub fn label(self) -> &'static str {
        VIEWS
            .iter()
            .find(|(v, ..)| *v == self)
            .map(|(_, l, ..)| *l)
            .unwrap_or("")
    }
}

/// Sections of the web-faithful right detail panel (Portuguese labels).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelSection {
    Atividade,
    Aprovacoes,
    Identidade,
    Tarefas,
    Configuracoes,
    Trace,
}

impl PanelSection {
    pub fn label(self) -> &'static str {
        match self {
            PanelSection::Atividade => "Atividade",
            PanelSection::Aprovacoes => "Aprovações",
            PanelSection::Identidade => "Identidade",
            PanelSection::Tarefas => "Tarefas",
            PanelSection::Configuracoes => "Configurações",
            PanelSection::Trace => "Trace",
        }
    }
    pub const ALL: [PanelSection; 6] = [
        PanelSection::Atividade,
        PanelSection::Aprovacoes,
        PanelSection::Identidade,
        PanelSection::Tarefas,
        PanelSection::Configuracoes,
        PanelSection::Trace,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LoadStatus {
    #[default]
    Idle,
    Loading,
    Ready,
    Error,
}

/// `off`: the account doesn't have this feature, retrying won't help.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Loadable<T> {
    pub status: LoadStatus,
    pub data: Option<T>,
    pub error: Option<String>,
    pub off: bool,
    pub at_ms: i64,
}
impl<T> Loadable<T> {
    pub fn ready(data: T, at_ms: i64) -> Self {
        Loadable {
            status: LoadStatus::Ready,
            data: Some(data),
            error: None,
            off: false,
            at_ms,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastLevel {
    Info,
    Success,
    Error,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Toast {
    pub id: u64,
    pub text: String,
    pub level: ToastLevel,
    pub at_ms: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ConfirmAction {
    Login,
    ArchiveChat { session_id: String },
    Method { method: String, params: Value },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptAction {
    NewChat,
    Rename,
}

/// Modal layer. Exactly one at a time; Esc closes (approval Esc denies).
#[derive(Debug, Clone, PartialEq)]
pub enum Overlay {
    Palette {
        query: String,
        index: usize,
    },
    Go {
        query: String,
        index: usize,
    },
    Help,
    Prompt {
        title: String,
        placeholder: String,
        input: String,
        action: PromptAction,
        target: Option<String>,
    },
    Confirm {
        title: String,
        body: String,
        confirm: String,
        danger: bool,
        action: ConfirmAction,
    },
    Detail {
        title: String,
        subtitle: Option<String>,
        body: String,
        loading: bool,
    },
    Json {
        method: String,
        fields: Vec<String>,
        input: String,
    },
    Path {
        title: String,
        placeholder: String,
        input: String,
    },
    Workspace {
        input: String,
        error: Option<String>,
    },
    Approve {
        action: String,
        label: Option<String>,
        detail: String,
        method: String,
        params: Value,
        timeout_ms: Option<u64>,
    },
    /// Sign-in card (auth expired / Ligar). L or Enter starts login.
    SignIn {
        detail: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BootPhase {
    #[default]
    Starting,
    Connecting,
    Auth,
    Ready,
    Fatal,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Pending {
    pub key: String,
    pub text: String,
    pub at_ms: i64,
    pub failed: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ActivityItem {
    pub key: String,
    pub kind: String,
    pub title: String,
    pub status_title: String,
    pub status: String,
    pub at_ms: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TraceRow {
    pub key: String,
    pub source: String,
    pub event: String,
    pub detail: String,
    pub at_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Focus {
    #[default]
    Composer,
    Sidebar,
    List,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct TasksData {
    pub tasks: Vec<Task>,
    pub runs: Vec<TaskRun>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct MailData {
    pub mailbox: Value,
    pub threads: Vec<MailThread>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct State {
    pub phase: BootPhase,
    pub phase_detail: String,
    pub version: String,
    pub demo: bool,
    pub connection: ConnectionState,
    pub connection_detail: String,
    pub vm_id: String,
    pub identity: Value,
    pub chat: Chat,
    pub sessions: Loadable<Vec<Session>>,
    pub messages: Vec<Message>,
    pub history_loading: bool,
    pub draft: Option<Message>,
    pub thinking_since_ms: Option<i64>,
    pub awaiting: bool,
    pub pending: Vec<Pending>,
    pub activities: Vec<ActivityItem>,
    pub trace_rows: Vec<TraceRow>,
    pub attachments: Vec<String>,
    pub last_copied: Option<(String, String, i64)>,
    pub workspaces: Vec<String>,
    pub workspaces_loaded: bool,
    pub approval_mode: ApprovalMode,
    pub view: View,
    pub focus: Focus,
    pub sidebar_open: Option<bool>,
    pub sidebar_peek: bool,
    pub sidebar_index: usize,
    pub active_tool: String,
    pub right_panel_open: bool,
    pub right_panel_section: PanelSection,
    pub theme_mode: ThemeName,
    pub overlay: Option<Overlay>,
    pub toasts: Vec<Toast>,
    pub unread: u64,
    pub feed: Loadable<Vec<FeedUnit>>,
    pub goals: Loadable<Vec<Goal>>,
    pub ideas: Loadable<Vec<Idea>>,
    pub tasks: Loadable<TasksData>,
    pub mail: Loadable<MailData>,
    pub mail_thread: Loadable<Vec<MailMessage>>,
    pub mail_thread_id: Option<String>,
    pub files: Loadable<Vec<ChatFile>>,
    pub selected: HashMap<View, usize>,
    pub login_busy: bool,
    pub composer: String,
    pub composer_cursor: usize,
    pub composer_history: Vec<String>,
    pub composer_history_index: Option<usize>,
    pub slash_index: usize,
    pub transcript_scroll: usize,
    pub follow_bottom: bool,
    pub list_scroll: usize,
    pub device_online: Option<bool>,
    pub device_enrolled: bool,
    pub device_approvals: Vec<DeviceApproval>,
    pub approval_selected: usize,
    pub approval_panel_focus: bool,
    pub events: Vec<EventRow>,
    pub event_filter: String,
    pub heartbeat: Option<String>,
    pub should_quit: bool,
}

impl Default for State {
    fn default() -> Self {
        State {
            phase: BootPhase::Starting,
            phase_detail: "Starting up".to_string(),
            version: String::new(),
            demo: false,
            connection: ConnectionState::Connecting,
            connection_detail: String::new(),
            vm_id: String::new(),
            identity: Value::Null,
            chat: Chat::main(),
            sessions: Loadable::default(),
            messages: Vec::new(),
            history_loading: false,
            draft: None,
            thinking_since_ms: None,
            awaiting: false,
            pending: Vec::new(),
            activities: Vec::new(),
            trace_rows: Vec::new(),
            attachments: Vec::new(),
            last_copied: None,
            workspaces: Vec::new(),
            workspaces_loaded: false,
            approval_mode: ApprovalMode::OnRequest,
            view: View::Chat,
            focus: Focus::Composer,
            sidebar_open: None,
            sidebar_peek: false,
            sidebar_index: 0,
            active_tool: String::new(),
            right_panel_open: true,
            right_panel_section: PanelSection::Atividade,
            theme_mode: ThemeName::Dark,
            overlay: None,
            toasts: Vec::new(),
            unread: 0,
            feed: Loadable::default(),
            goals: Loadable::default(),
            ideas: Loadable::default(),
            tasks: Loadable::default(),
            mail: Loadable::default(),
            mail_thread: Loadable::default(),
            mail_thread_id: None,
            files: Loadable::default(),
            selected: HashMap::new(),
            login_busy: false,
            composer: String::new(),
            composer_cursor: 0,
            composer_history: Vec::new(),
            composer_history_index: None,
            slash_index: 0,
            transcript_scroll: 0,
            follow_bottom: true,
            list_scroll: 0,
            device_online: None,
            device_enrolled: false,
            device_approvals: Vec::new(),
            approval_selected: 0,
            approval_panel_focus: false,
            events: Vec::new(),
            event_filter: String::new(),
            heartbeat: None,
            should_quit: false,
        }
    }
}

impl State {
    pub fn selected_index(&self, view: View) -> usize {
        self.selected.get(&view).copied().unwrap_or(0)
    }
    pub fn workspace_count(&self) -> Option<usize> {
        if self.workspaces_loaded {
            Some(self.workspaces.len())
        } else {
            None
        }
    }
}

pub const SIDEBAR_AUTO: u16 = 100;
pub const SIDEBAR_MIN: u16 = 60;
pub const SIDEBAR_WIDTH: u16 = 30;
pub const RIGHT_PANEL_WIDTH: u16 = 38;
pub const RIGHT_PANEL_MIN_WIDTH: u16 = 110;

pub fn sidebar_visible(state: &State, width: u16) -> bool {
    if width < SIDEBAR_MIN {
        return false;
    }
    state.sidebar_peek || state.sidebar_open.unwrap_or(width >= SIDEBAR_AUTO)
}

pub fn right_panel_visible(state: &State, width: u16) -> bool {
    state.right_panel_open && width >= RIGHT_PANEL_MIN_WIDTH
}

/// Shared state handle. Clone freely; lock briefly, never across awaits.
#[derive(Clone, Default)]
pub struct Store {
    state: Arc<Mutex<State>>,
}

impl Store {
    pub fn new(state: State) -> Self {
        Store {
            state: Arc::new(Mutex::new(state)),
        }
    }
    pub fn get(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }
    pub fn snapshot(&self) -> State {
        self.state.lock().unwrap().clone()
    }
    pub fn update<F: FnOnce(&mut State)>(&self, f: F) {
        f(&mut self.state.lock().unwrap());
    }
}
