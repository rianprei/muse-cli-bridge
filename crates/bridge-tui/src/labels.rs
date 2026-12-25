//! Portuguese web labels (`web.ts`), slash commands, go-anywhere items
//! and help rows. One place so sidebar/header/panel cannot drift apart.

use crate::format::fuzzy_score;
use crate::store::{PanelSection, State, View, VIEWS};

pub mod web {
    pub const CONVERSATION: &str = "Conversa";
    pub const SEARCH: &str = "Pesquisar";
    pub const CREATE_SPACE: &str = "Criar um espaço";
    pub const DOWNLOAD_APP: &str = "Baixar o app Muse";
    pub const ATTACH: &str = "Anexar arquivo";
    pub const CLOSE_PANEL: &str = "Fechar painel";
    pub const CONNECT: &str = "Ligar";
    pub const VIEW_ALL_TASKS: &str = "Ver todas as tarefas programadas";
    pub const BACK_TO_CONVERSATION: &str = "Voltar à conversa principal";
    pub const AVATAR_OPTIONS: &str = "Opções de avatar";
    pub const APPROVE: &str = "Aprovar";
    pub const DENY: &str = "Negar";
    pub const TOGGLE_APPROVAL_MODE: &str = "Alternar modo de aprovação";
    pub const APPROVAL_MODE_FAILED: &str = "Não foi possível alterar o modo de aprovação.";
    pub const APPROVAL_MODE_CHANGED: &str = "Approval mode changed";
    pub const APPROVAL_NEEDED: &str = "Approval needed";
    pub const APPROVAL_NEEDED_FALLBACK: &str = "Approval needed from your device";
    pub const AUTO_MODE_APPROVAL: &str =
        "Modo automático: comando do dispositivo executado sem aprovação.";
    pub const ADD_WORKSPACE: &str = "Adicionar workspace";
    pub const REMOVE_WORKSPACE: &str = "Remover";
    pub const WORKSPACE_PATHS: &str = "Diretórios permitidos";
    pub const WORKSPACE_PLACEHOLDER: &str = "/caminho/para/o/projeto";
}

pub const INVALID_WORKSPACE_PATH: &str = "invalid workspace path";
pub const WORKSPACE_ROOT_FORBIDDEN: &str = "filesystem root requires force";

/// Composer slash-command menu (`Composer.tsx`).
pub const SLASH_COMMANDS: [(&str, &str); 12] = [
    ("/feed", "Your daily feed"),
    ("/goals", "Your goals"),
    ("/ideas", "Idea cards"),
    ("/tasks", "Reminders and recurring jobs"),
    ("/mail", "Muse Mail inbox"),
    ("/files", "Images and files in this chat"),
    ("/new", "New side chat"),
    ("/main", "Back to the main chat"),
    ("/chats", "Browse chats"),
    ("/rename", "Rename this chat"),
    ("/copy", "Copy the last reply"),
    ("/help", "Keys and commands"),
];

pub fn slash_matches(composer: &str) -> Vec<(&'static str, &'static str)> {
    if !composer.starts_with('/') || composer.contains(char::is_whitespace) {
        return Vec::new();
    }
    SLASH_COMMANDS
        .iter()
        .filter(|(cmd, _)| cmd.starts_with(composer))
        .copied()
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub enum GoAction {
    View(View),
    OpenChat {
        session_id: Option<String>,
        title: String,
    },
    NewChat,
    Palette,
    Help,
    CopyReply,
    CopyTranscript,
    ToggleSidebar,
    ToggleTheme,
    RightSection(PanelSection),
    ArchiveCurrent,
    Quit,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GoItem {
    pub id: String,
    pub group: &'static str,
    pub label: String,
    pub hint: String,
    pub action: GoAction,
}

/// Ctrl+P go-anywhere items (`Overlays.tsx` paletteCommands): views,
/// chats, panel sections and actions, fuzzy-filtered by the caller.
pub fn go_items(state: &State) -> Vec<GoItem> {
    let mut items = Vec::new();
    for (view, label, _icon, hint) in VIEWS {
        items.push(GoItem {
            id: format!("view-{}", view.id()),
            group: "Views",
            label: label.to_string(),
            hint: hint.to_string(),
            action: GoAction::View(view),
        });
    }
    if let Some(sessions) = &state.sessions.data {
        for session in sessions {
            let title = if session.session_id.is_none() {
                "Main chat".to_string()
            } else if session.title.is_empty() {
                "untitled".to_string()
            } else {
                session.title.clone()
            };
            items.push(GoItem {
                id: format!("chat-{}", session.session_id.as_deref().unwrap_or("main")),
                group: "Chats",
                label: title,
                hint: if session.unread > 0 {
                    format!("{} unread", session.unread)
                } else {
                    String::new()
                },
                action: GoAction::OpenChat {
                    session_id: session.session_id.clone(),
                    title: session.title.clone(),
                },
            });
        }
    }
    for section in PanelSection::ALL {
        items.push(GoItem {
            id: format!("panel-{}", section.label()),
            group: "Panel",
            label: section.label().to_string(),
            hint: String::new(),
            action: GoAction::RightSection(section),
        });
    }
    let actions: [(&str, &str, &str, GoAction); 9] = [
        ("new", "New chat", "Ctrl+N", GoAction::NewChat),
        (
            "palette",
            "Command palette: bridge methods",
            "Ctrl+K",
            GoAction::Palette,
        ),
        (
            "copy-reply",
            "Copy the last reply",
            "Ctrl+Y",
            GoAction::CopyReply,
        ),
        (
            "copy-transcript",
            "Copy the transcript as markdown",
            "Ctrl+Shift+C",
            GoAction::CopyTranscript,
        ),
        (
            "sidebar",
            "Show or hide the chat list",
            "Ctrl+B",
            GoAction::ToggleSidebar,
        ),
        (
            "theme",
            "Switch the light/dark theme",
            "Ctrl+T",
            GoAction::ToggleTheme,
        ),
        ("archive", "Archive this chat", "", GoAction::ArchiveCurrent),
        ("help", "Keys and commands", "F1", GoAction::Help),
        ("quit", "Quit", "Ctrl+Q", GoAction::Quit),
    ];
    for (id, label, hint, action) in actions {
        items.push(GoItem {
            id: id.to_string(),
            group: "Actions",
            label: label.to_string(),
            hint: hint.to_string(),
            action,
        });
    }
    items
}

pub fn filter_go_items(items: Vec<GoItem>, query: &str) -> Vec<GoItem> {
    if query.trim().is_empty() {
        return items;
    }
    let mut scored: Vec<(f64, usize, GoItem)> = items
        .into_iter()
        .enumerate()
        .filter_map(|(i, item)| {
            let score = fuzzy_score(query, &item.label).max(fuzzy_score(query, item.group));
            if score < 0.0 {
                None
            } else {
                Some((score, i, item))
            }
        })
        .collect();
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap().then(a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, _, item)| item).collect()
}

/// Help overlay rows (`Overlays.tsx` Help), grouped.
pub const HELP_GROUPS: [(&str, &[(&str, &str)]); 3] = [
    (
        "Everywhere",
        &[
            ("Ctrl+K", "command palette: bridge methods"),
            ("Ctrl+P", "go anywhere: chats and actions"),
            ("/", "command palette (outside the message box)"),
            ("Tab", "switch between the chat list and the main pane"),
            ("Ctrl+N", "new side chat"),
            ("Ctrl+B", "show or hide the chat list"),
            ("Ctrl+T", "switch the light/dark theme"),
            ("Ctrl+Y", "copy the last reply to the clipboard"),
            ("Ctrl+G", "approve the next device request"),
            ("Ctrl+Shift+G", "deny the next device request"),
            ("Ctrl+D", "focus the Aprovações panel"),
            (
                "Ctrl+E / Ctrl+Shift+T",
                "open the live Trace panel (trace on)",
            ),
            (
                "Ctrl+Shift+A",
                "cycle approval mode: on-request → trusted → auto",
            ),
            ("Ctrl+Shift+C", "copy the transcript as markdown"),
            ("Ctrl+End", "jump to the latest message"),
            ("F1  /  ?", "this help"),
            ("Ctrl+C", "clear the message box, or quit when it's empty"),
            ("Ctrl+Q", "quit"),
            ("Esc", "close the open overlay"),
        ],
    ),
    (
        "Message box",
        &[
            ("↵", "send"),
            ("Shift+↵  Ctrl+J", "new line"),
            ("↑ ↓", "recall earlier messages"),
            ("Tab", "complete a / command"),
        ],
    ),
    (
        "Chat list",
        &[
            ("↑ ↓  j k", "move"),
            ("↵", "open chat"),
            ("n", "new chat"),
            ("r", "rename"),
            ("p", "pin / unpin"),
            ("a", "archive"),
            ("x", "delete (asks first)"),
            ("Ctrl+Z", "undo an archive, right after"),
        ],
    ),
];
