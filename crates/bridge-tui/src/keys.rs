//! Keyboard map (`app.tsx` useKeyboard + overlay/composer/sidebar keys).
//! Global chords first, then the overlay, then focus-specific keys.

use crate::controller::{new_chat_prompt, spawn, Controller};
use crate::labels::{filter_go_items, go_items, slash_matches, web, GoAction};
use crate::methods::{filter_methods, required_params, METHODS};
use crate::protocol::Chat;
use crate::store::*;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use serde_json::json;

impl Controller {
    /// Handle one key press. `width` is the last rendered terminal width
    /// (sidebar visibility depends on it). Async because Enter/approval
    /// decisions dispatch bridge calls; tests drive this directly.
    pub async fn handle_key(&self, key: KeyEvent, width: u16) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let ch = match key.code {
            KeyCode::Char(c) => Some(c.to_ascii_lowercase()),
            _ => None,
        };
        let phase = self.store.get().phase;

        if ctrl && ch == Some('q') {
            self.on_quit();
            return;
        }
        if phase != BootPhase::Ready {
            // Splash keys: sign-in / retry / quit.
            match (phase, key.code, ch) {
                (_, _, Some('c')) if ctrl => self.on_quit(),
                (BootPhase::Auth, KeyCode::Enter, _) | (BootPhase::Auth, _, Some('l')) => {
                    if !self.store.get().login_busy {
                        self.login().await;
                    }
                }
                (BootPhase::Fatal, _, Some('r')) => self.boot().await,
                (BootPhase::Auth | BootPhase::Fatal, KeyCode::Esc, _)
                | (BootPhase::Auth | BootPhase::Fatal, _, Some('q')) => self.on_quit(),
                _ => {}
            }
            return;
        }

        // Chords ahead of Ctrl+C (which clears, then quits).
        if ctrl && shift && ch == Some('c') {
            self.copy_transcript();
            return;
        }
        if ctrl && ch == Some('y') {
            self.copy_last_reply();
            return;
        }
        if ctrl && ((shift && ch == Some('t')) || ch == Some('e')) {
            self.store.update(|s| {
                s.right_panel_open = true;
                s.right_panel_section = PanelSection::Trace;
            });
            return;
        }
        if ctrl && shift && ch == Some('g') {
            self.decide_next_device_approval("deny").await;
            return;
        }
        if ctrl && ch == Some('g') {
            self.decide_next_device_approval("approve").await;
            return;
        }
        if ctrl && ch == Some('c') {
            let overlay = self.store.get().overlay.clone();
            match overlay {
                Some(Overlay::Approve { .. }) => self.decide_approval("deny").await,
                Some(_) => self.set_overlay(None),
                None => {
                    if !self.clear_composer() {
                        self.on_quit();
                    }
                }
            }
            return;
        }
        // Ctrl+D focuses the Aprovações panel selection.
        if ctrl && ch == Some('d') {
            let s = self.store.get();
            if s.right_panel_open
                && s.right_panel_section == PanelSection::Aprovacoes
                && s.overlay.is_none()
            {
                drop(s);
                self.store
                    .update(|s| s.approval_panel_focus = !s.approval_panel_focus);
                return;
            }
        }
        if self.store.get().approval_panel_focus
            && self.store.get().overlay.is_none()
            && self.approval_panel_key(key, ctrl, shift).await
        {
            return;
        }

        if self.store.get().overlay.is_some() {
            self.overlay_key(key, ctrl, shift).await;
            return;
        }

        if ctrl && ch == Some('k') {
            self.set_overlay(Some(Overlay::Palette {
                query: String::new(),
                index: 0,
            }));
            return;
        }
        if ctrl && ch == Some('p') {
            self.set_overlay(Some(Overlay::Go {
                query: String::new(),
                index: 0,
            }));
            return;
        }
        let focus = self.store.get().focus;
        if (key.code == KeyCode::Char('?') || (shift && key.code == KeyCode::Char('/')))
            && focus != Focus::Composer
        {
            self.set_overlay(Some(Overlay::Help));
            return;
        }
        if key.code == KeyCode::Char('/') && focus != Focus::Composer && !ctrl {
            self.set_overlay(Some(Overlay::Palette {
                query: String::new(),
                index: 0,
            }));
            return;
        }
        if ctrl && ch == Some('n') {
            self.set_overlay(Some(new_chat_prompt()));
            return;
        }
        if ctrl && ch == Some('b') {
            let shown = sidebar_visible(&self.store.get(), width);
            self.store.update(|s| {
                s.sidebar_open = Some(!shown);
                s.sidebar_peek = false;
            });
            return;
        }
        if ctrl && shift && ch == Some('a') {
            self.toggle_approval_mode().await;
            return;
        }
        if ctrl && ch == Some('t') {
            self.toggle_theme();
            return;
        }
        if ctrl && ch == Some('z') && self.can_undo() {
            self.undo_archive().await;
            return;
        }
        if key.code == KeyCode::F(1) {
            self.set_overlay(Some(Overlay::Help));
            return;
        }
        if let Some(c) = ch {
            if ('1'..='7').contains(&c) && (alt || focus != Focus::Composer) && !ctrl {
                let view = VIEWS[(c as u8 - b'1') as usize].0;
                self.go(view).await;
                return;
            }
        }
        if key.code == KeyCode::Tab && !ctrl {
            // Tab completes a slash command first (composer menu open).
            if focus == Focus::Composer && self.complete_slash() {
                return;
            }
            self.cycle_focus(width);
            return;
        }
        if key.code == KeyCode::BackTab {
            self.cycle_focus(width);
            return;
        }

        match focus {
            Focus::Sidebar => self.sidebar_key(key, shift).await,
            Focus::Composer => self.composer_key(key, ctrl, shift, alt).await,
            Focus::List => self.list_key(key).await,
        }
    }

    fn cycle_focus(&self, width: u16) {
        let s = self.store.get();
        let shown = sidebar_visible(&s, width);
        let view = s.view;
        drop(s);
        self.store.update(|s| {
            if s.focus == Focus::Sidebar {
                s.focus = if view == View::Chat {
                    Focus::Composer
                } else {
                    Focus::List
                };
                s.sidebar_peek = false;
            } else if shown {
                s.focus = Focus::Sidebar;
            } else if width >= SIDEBAR_MIN {
                s.sidebar_peek = true;
                s.focus = Focus::Sidebar;
            }
        });
    }

    fn clear_composer(&self) -> bool {
        let mut cleared = false;
        self.store.update(|s| {
            if !s.composer.is_empty() {
                s.composer.clear();
                s.composer_cursor = 0;
                s.composer_history_index = None;
                cleared = true;
            }
        });
        cleared
    }

    async fn approval_panel_key(&self, key: KeyEvent, ctrl: bool, shift: bool) -> bool {
        if ctrl {
            return false;
        }
        let ch = match key.code {
            KeyCode::Char(c) => Some(c.to_ascii_lowercase()),
            _ => None,
        };
        let len = self.store.get().device_approvals.len();
        match key.code {
            KeyCode::Up => self.move_approval_selection(-1, len),
            KeyCode::Down => self.move_approval_selection(1, len),
            KeyCode::Home => self.store.update(|s| s.approval_selected = 0),
            KeyCode::End => self.store.update(|s| {
                s.approval_selected = len.saturating_sub(1);
            }),
            KeyCode::Esc => self.store.update(|s| s.approval_panel_focus = false),
            KeyCode::Enter => return self.decide_selected_approval("approve").await,
            KeyCode::Delete | KeyCode::Backspace => {
                return self.decide_selected_approval("deny").await;
            }
            _ => match ch {
                Some('k') => self.move_approval_selection(-1, len),
                Some('j') => self.move_approval_selection(1, len),
                Some('g') if !shift => self.store.update(|s| s.approval_selected = 0),
                Some('g') => self.store.update(|s| {
                    s.approval_selected = len.saturating_sub(1);
                }),
                Some('a') | Some('y') => return self.decide_selected_approval("approve").await,
                Some('d') | Some('n') => return self.decide_selected_approval("deny").await,
                _ => return false,
            },
        }
        true
    }

    fn move_approval_selection(&self, delta: i64, len: usize) {
        self.store.update(|s| {
            s.approval_selected =
                crate::format::clamp_index(s.approval_selected as i64 + delta, len);
        });
    }

    async fn decide_selected_approval(&self, decision: &str) -> bool {
        let id = {
            let s = self.store.get();
            s.device_approvals
                .get(crate::format::clamp_index(
                    s.approval_selected as i64,
                    s.device_approvals.len(),
                ))
                .map(|r| r.approval_id.clone())
        };
        if let Some(id) = id {
            self.decide_device_approval(&id, decision).await;
        }
        true
    }

    async fn overlay_key(&self, key: KeyEvent, ctrl: bool, shift: bool) {
        let overlay = self.store.get().overlay.clone();
        let Some(overlay) = overlay else { return };
        match overlay {
            Overlay::Palette { query, index } => {
                self.palette_key(key, ctrl, query, index).await;
            }
            Overlay::Go { query, index } => {
                self.go_key(key, ctrl, query, index).await;
            }
            Overlay::Help => {
                if matches!(key.code, KeyCode::Esc | KeyCode::F(1))
                    || matches!(key.code, KeyCode::Char('q') | KeyCode::Char('?'))
                {
                    self.set_overlay(None);
                }
            }
            Overlay::Approve { .. } => {
                // Only a bare key counts: a chord must never slip through
                // as y/a and dispatch a mutation by accident.
                if ctrl || key.modifiers.contains(KeyModifiers::ALT) {
                    return;
                }
                match key.code {
                    KeyCode::Enter => self.decide_approval("approve").await,
                    KeyCode::Char('y')
                    | KeyCode::Char('Y')
                    | KeyCode::Char('a')
                    | KeyCode::Char('A') => self.decide_approval("approve").await,
                    KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                        self.decide_approval("deny").await;
                    }
                    _ => {}
                }
            }
            Overlay::Confirm { action, .. } => {
                if ctrl || key.modifiers.contains(KeyModifiers::ALT) {
                    return;
                }
                match key.code {
                    KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
                        self.set_overlay(None);
                        match action {
                            ConfirmAction::Login => self.login().await,
                            ConfirmAction::ArchiveChat { session_id } => {
                                self.session_op("archive", &session_id, None).await;
                            }
                            ConfirmAction::Method { method, params } => {
                                self.dispatch_method(&method, params).await;
                            }
                        }
                    }
                    KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                        self.set_overlay(None);
                    }
                    _ => {}
                }
            }
            Overlay::SignIn { .. } => match key.code {
                KeyCode::Enter | KeyCode::Char('l') | KeyCode::Char('L') => {
                    if !self.store.get().login_busy {
                        self.login().await;
                    }
                }
                KeyCode::Esc | KeyCode::Char('q') => self.set_overlay(None),
                _ => {}
            },
            Overlay::Prompt {
                input,
                action,
                target,
                ..
            } => {
                if key.code == KeyCode::Esc {
                    self.set_overlay(None);
                } else if key.code == KeyCode::Enter {
                    self.set_overlay(None);
                    match action {
                        PromptAction::NewChat => {
                            let title = input.trim().to_string();
                            self.new_chat(if title.is_empty() { None } else { Some(title) })
                                .await;
                        }
                        PromptAction::Rename => {
                            if let Some(sid) = target {
                                self.session_op("rename", &sid, Some(input.trim().to_string()))
                                    .await;
                            }
                        }
                    }
                } else {
                    edit_overlay_input(self, key);
                }
            }
            Overlay::Json { method, input, .. } => {
                if key.code == KeyCode::Esc {
                    self.set_overlay(None);
                } else if key.code == KeyCode::Enter {
                    self.submit_method_params(&method, &input);
                } else {
                    edit_overlay_input(self, key);
                }
            }
            Overlay::Path { input, .. } => {
                if key.code == KeyCode::Esc {
                    self.set_overlay(None);
                } else if key.code == KeyCode::Enter {
                    self.set_overlay(None);
                    self.add_attachment(&input);
                } else {
                    edit_overlay_input(self, key);
                }
            }
            Overlay::Workspace { input, .. } => {
                if key.code == KeyCode::Esc {
                    self.set_overlay(None);
                } else if key.code == KeyCode::Enter {
                    self.add_workspace(&input).await;
                } else {
                    edit_overlay_input(self, key);
                }
            }
            Overlay::Detail { .. } => {
                if key.code == KeyCode::Esc {
                    self.set_overlay(None);
                }
            }
        }
        let _ = shift;
    }

    async fn palette_key(&self, key: KeyEvent, ctrl: bool, query: String, index: usize) {
        let list = filter_methods(&METHODS, &query);
        let sel = index.min(list.len().saturating_sub(1));
        match key.code {
            KeyCode::Esc => {
                if query.is_empty() {
                    self.set_overlay(None);
                } else {
                    self.set_overlay(Some(Overlay::Palette {
                        query: String::new(),
                        index: 0,
                    }));
                }
            }
            KeyCode::Up => self.set_overlay(Some(Overlay::Palette {
                query,
                index: sel.saturating_sub(1),
            })),
            KeyCode::Down => self.set_overlay(Some(Overlay::Palette {
                query,
                index: (sel + 1).min(list.len().saturating_sub(1)),
            })),
            KeyCode::Char('p') if ctrl => self.set_overlay(Some(Overlay::Palette {
                query,
                index: sel.saturating_sub(1),
            })),
            KeyCode::Char('n') if ctrl => self.set_overlay(Some(Overlay::Palette {
                query,
                index: (sel + 1).min(list.len().saturating_sub(1)),
            })),
            KeyCode::Enter => {
                if let Some(method) = list.get(sel) {
                    let method = method.to_string();
                    let fields = required_params(&method);
                    if fields.is_empty() {
                        self.set_overlay(None);
                        self.dispatch_method(&method, json!({})).await;
                    } else {
                        self.set_overlay(Some(Overlay::Json {
                            method,
                            fields: fields.iter().map(|f| f.to_string()).collect(),
                            input: String::new(),
                        }));
                    }
                }
            }
            KeyCode::Backspace => {
                let mut q = query;
                q.pop();
                self.set_overlay(Some(Overlay::Palette { query: q, index: 0 }));
            }
            KeyCode::Char(c) if !ctrl => {
                let mut q = query;
                q.push(c);
                self.set_overlay(Some(Overlay::Palette { query: q, index: 0 }));
            }
            _ => {}
        }
    }

    async fn go_key(&self, key: KeyEvent, ctrl: bool, query: String, index: usize) {
        let items = filter_go_items(go_items(&self.store.snapshot()), &query);
        let sel = index.min(items.len().saturating_sub(1));
        match key.code {
            KeyCode::Esc => {
                if query.is_empty() {
                    self.set_overlay(None);
                } else {
                    self.set_overlay(Some(Overlay::Go {
                        query: String::new(),
                        index: 0,
                    }));
                }
            }
            KeyCode::Up => self.set_overlay(Some(Overlay::Go {
                query,
                index: sel.saturating_sub(1),
            })),
            KeyCode::Down => self.set_overlay(Some(Overlay::Go {
                query,
                index: (sel + 1).min(items.len().saturating_sub(1)),
            })),
            KeyCode::Char('p') if ctrl => self.set_overlay(Some(Overlay::Go {
                query,
                index: sel.saturating_sub(1),
            })),
            KeyCode::Char('n') if ctrl => self.set_overlay(Some(Overlay::Go {
                query,
                index: (sel + 1).min(items.len().saturating_sub(1)),
            })),
            KeyCode::Enter => {
                if let Some(item) = items.into_iter().nth(sel) {
                    self.run_go_action(item.action).await;
                }
            }
            KeyCode::Backspace => {
                let mut q = query;
                q.pop();
                self.set_overlay(Some(Overlay::Go { query: q, index: 0 }));
            }
            KeyCode::Char(c) if !ctrl => {
                let mut q = query;
                q.push(c);
                self.set_overlay(Some(Overlay::Go { query: q, index: 0 }));
            }
            _ => {}
        }
    }

    pub async fn run_go_action(&self, action: GoAction) {
        match action {
            GoAction::View(view) => self.go(view).await,
            GoAction::OpenChat { session_id, title } => {
                self.set_overlay(None);
                let _ = self.open_chat(Chat { session_id, title }, false).await;
            }
            GoAction::NewChat => self.set_overlay(Some(new_chat_prompt())),
            GoAction::Palette => self.set_overlay(Some(Overlay::Palette {
                query: String::new(),
                index: 0,
            })),
            GoAction::Help => self.set_overlay(Some(Overlay::Help)),
            GoAction::CopyReply => {
                self.set_overlay(None);
                self.copy_last_reply();
            }
            GoAction::CopyTranscript => {
                self.set_overlay(None);
                self.copy_transcript();
            }
            GoAction::ToggleSidebar => {
                self.set_overlay(None);
                self.store.update(|s| {
                    let shown = s.sidebar_open.unwrap_or(true);
                    s.sidebar_open = Some(!shown);
                    s.sidebar_peek = false;
                });
            }
            GoAction::ToggleTheme => {
                self.set_overlay(None);
                self.toggle_theme();
            }
            GoAction::RightSection(section) => {
                self.set_overlay(None);
                self.open_right_section(section).await;
            }
            GoAction::ArchiveCurrent => {
                let chat = self.store.get().chat.clone();
                match chat.session_id {
                    Some(sid) => self.set_overlay(Some(Overlay::Confirm {
                        title: "Archive this chat?".to_string(),
                        body: format!(
                            "“{}” moves out of your list. Ctrl+Z right after brings it back; later, restore it on muse.ai.",
                            chat.title
                        ),
                        confirm: "Archive".to_string(),
                        danger: false,
                        action: ConfirmAction::ArchiveChat { session_id: sid },
                    })),
                    None => {
                        self.set_overlay(None);
                        self.toast(
                            "Your main chat stays put: it can't be renamed, pinned or removed.",
                            ToastLevel::Info,
                        );
                    }
                }
            }
            GoAction::Quit => self.on_quit(),
        }
    }

    /// Open a right-panel section and load its backing data.
    pub async fn open_right_section(&self, section: PanelSection) {
        self.store.update(|s| {
            s.right_panel_open = true;
            s.right_panel_section = section;
            if section != PanelSection::Aprovacoes {
                s.approval_panel_focus = false;
            }
        });
        match section {
            PanelSection::Atividade => self.load_events().await,
            PanelSection::Aprovacoes => {
                self.refresh_device_approvals().await;
            }
            PanelSection::Tarefas => self.load_view(View::Tasks, false).await,
            PanelSection::Configuracoes => {
                self.load_view(View::Tasks, false).await;
                self.load_workspaces().await;
                self.load_heartbeat().await;
            }
            _ => {}
        }
    }

    async fn sidebar_key(&self, key: KeyEvent, shift: bool) {
        if key.code == KeyCode::Esc {
            self.store.update(|s| {
                s.focus = if s.view == View::Chat {
                    Focus::Composer
                } else {
                    Focus::List
                };
                s.sidebar_peek = false;
            });
            return;
        }
        let (len, index) = {
            let s = self.store.get();
            (
                s.sessions.data.as_ref().map(|d| d.len()).unwrap_or(0),
                s.sidebar_index,
            )
        };
        let move_to = |ctl: &Controller, i: i64| {
            ctl.store.update(|s| {
                s.sidebar_index = crate::format::clamp_index(i, len);
            });
        };
        match key.code {
            KeyCode::Up => move_to(self, index as i64 - 1),
            KeyCode::Down => move_to(self, index as i64 + 1),
            KeyCode::Home => move_to(self, 0),
            KeyCode::End => move_to(self, len as i64 - 1),
            KeyCode::PageUp => move_to(self, index as i64 - 10),
            KeyCode::PageDown => move_to(self, index as i64 + 10),
            KeyCode::Char('k') => move_to(self, index as i64 - 1),
            KeyCode::Char('j') => move_to(self, index as i64 + 1),
            KeyCode::Char('n') => self.set_overlay(Some(new_chat_prompt())),
            KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Right | KeyCode::Char('l') => {
                if let Some(session) = self.selected_session() {
                    let _ = self
                        .open_chat(
                            Chat {
                                session_id: session.session_id,
                                title: session.title,
                            },
                            false,
                        )
                        .await;
                }
            }
            KeyCode::Char('r')
            | KeyCode::Char('p')
            | KeyCode::Char('a')
            | KeyCode::Char('x')
            | KeyCode::Delete
            | KeyCode::Backspace => {
                let Some(session) = self.selected_session() else {
                    return;
                };
                let Some(sid) = session.session_id.clone() else {
                    self.toast(
                        "Your main chat stays put: it can't be renamed, pinned or removed.",
                        ToastLevel::Info,
                    );
                    return;
                };
                match key.code {
                    KeyCode::Char('r') => self.set_overlay(Some(Overlay::Prompt {
                        title: "Rename chat".to_string(),
                        placeholder: "New title".to_string(),
                        input: session.title.clone(),
                        action: PromptAction::Rename,
                        target: Some(sid),
                    })),
                    KeyCode::Char('p') => {
                        self.session_op(if session.pinned { "unpin" } else { "pin" }, &sid, None)
                            .await;
                    }
                    KeyCode::Char('a') => self.set_overlay(Some(Overlay::Confirm {
                        title: "Archive this chat?".to_string(),
                        body: format!(
                            "“{}” moves out of your list. Ctrl+Z right after brings it back; later, restore it on muse.ai.",
                            session.title
                        ),
                        confirm: "Archive".to_string(),
                        danger: false,
                        action: ConfirmAction::ArchiveChat { session_id: sid },
                    })),
                    KeyCode::Delete | KeyCode::Char('x') => {
                        self.session_op("delete", &sid, None).await;
                    }
                    KeyCode::Backspace if shift => {
                        self.session_op("delete", &sid, None).await;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn selected_session(&self) -> Option<crate::protocol::Session> {
        let s = self.store.get();
        s.sessions
            .data
            .as_ref()
            .and_then(|d| d.get(s.sidebar_index).cloned())
    }

    fn complete_slash(&self) -> bool {
        let composer = self.store.get().composer.clone();
        let matches = slash_matches(&composer);
        if matches.is_empty() {
            return false;
        }
        let index = self.store.get().slash_index.min(matches.len() - 1);
        let completed = format!("{} ", matches[index].0);
        self.store.update(|s| {
            s.composer_cursor = completed.len();
            s.composer = completed;
            s.slash_index = 0;
        });
        true
    }

    async fn composer_key(&self, key: KeyEvent, ctrl: bool, shift: bool, alt: bool) {
        match key.code {
            KeyCode::Enter if shift || alt => self.composer_insert("\n"),
            KeyCode::Char('j') if ctrl => self.composer_insert("\n"),
            KeyCode::Enter => {
                // Slash menu open + exact partial: Enter still sends the
                // typed text (run_slash resolves it), matching the web TUI.
                let (text, attachments) = {
                    let mut s = self.store.get();
                    let text = std::mem::take(&mut s.composer);
                    s.composer_cursor = 0;
                    s.slash_index = 0;
                    s.composer_history_index = None;
                    if !text.trim().is_empty() && s.composer_history.last() != Some(&text) {
                        s.composer_history.push(text.clone());
                        if s.composer_history.len() > 100 {
                            let excess = s.composer_history.len() - 100;
                            s.composer_history.drain(..excess);
                        }
                    }
                    let attachments = std::mem::take(&mut s.attachments);
                    (text, attachments)
                };
                if !text.trim().is_empty() {
                    self.send(&text, &attachments).await;
                }
            }
            KeyCode::Backspace => self.composer_backspace(),
            KeyCode::Delete => self.composer_delete(),
            KeyCode::Left => self.composer_move(-1),
            KeyCode::Right => self.composer_move(1),
            KeyCode::Home => self.store.update(|s| s.composer_cursor = 0),
            KeyCode::End if ctrl => {
                self.store.update(|s| s.follow_bottom = true);
            }
            KeyCode::End => self.store.update(|s| s.composer_cursor = s.composer.len()),
            KeyCode::Char('a') if ctrl => self.store.update(|s| s.composer_cursor = 0),
            KeyCode::Char('e') if ctrl => {
                self.store.update(|s| s.composer_cursor = s.composer.len())
            }
            KeyCode::Char('u') if ctrl => {
                self.store.update(|s| {
                    s.composer.drain(..s.composer_cursor);
                    s.composer_cursor = 0;
                });
            }
            KeyCode::Char('k') if ctrl => {
                self.store
                    .update(|s| s.composer.truncate(s.composer_cursor));
            }
            KeyCode::Char('w') if ctrl => self.composer_delete_word(),
            KeyCode::Up => {
                if !self.slash_move(-1) {
                    self.composer_history_move(-1);
                }
            }
            KeyCode::Down => {
                if !self.slash_move(1) {
                    self.composer_history_move(1);
                }
            }
            KeyCode::PageUp => {
                self.store.update(|s| {
                    s.follow_bottom = false;
                    s.transcript_scroll = s.transcript_scroll.saturating_sub(10);
                });
                let ctl = self.clone();
                spawn(async move { ctl.load_older().await });
            }
            KeyCode::PageDown => {
                self.store.update(|s| {
                    s.transcript_scroll = s.transcript_scroll.saturating_add(10);
                });
            }
            KeyCode::Char(c) if !ctrl => {
                let mut buf = [0u8; 4];
                self.composer_insert(c.encode_utf8(&mut buf));
            }
            _ => {}
        }
    }

    fn slash_move(&self, delta: i64) -> bool {
        let composer = self.store.get().composer.clone();
        let matches = slash_matches(&composer);
        if matches.len() < 2 {
            return false;
        }
        self.store.update(|s| {
            s.slash_index = crate::format::clamp_index(s.slash_index as i64 + delta, matches.len());
        });
        true
    }

    fn composer_history_move(&self, delta: i64) {
        self.store.update(|s| {
            if s.composer_history.is_empty() {
                return;
            }
            let next = match (s.composer_history_index, delta) {
                (None, -1) => Some(s.composer_history.len() - 1),
                (None, _) => None,
                (Some(0), -1) => Some(0),
                (Some(i), -1) => Some(i - 1),
                (Some(i), _) if i + 1 < s.composer_history.len() => Some(i + 1),
                (Some(_), _) => None,
            };
            s.composer_history_index = next;
            s.composer = next
                .and_then(|i| s.composer_history.get(i).cloned())
                .unwrap_or_default();
            s.composer_cursor = s.composer.len();
        });
    }

    fn composer_insert(&self, text: &str) {
        self.store.update(|s| {
            let at = s.composer_cursor.min(s.composer.len());
            s.composer.insert_str(at, text);
            s.composer_cursor = at + text.len();
            s.composer_history_index = None;
            s.slash_index = 0;
        });
    }

    fn composer_backspace(&self) {
        self.store.update(|s| {
            if s.composer_cursor > 0 {
                let prev = prev_boundary(&s.composer, s.composer_cursor);
                s.composer.drain(prev..s.composer_cursor);
                s.composer_cursor = prev;
            }
        });
    }

    fn composer_delete(&self) {
        self.store.update(|s| {
            if s.composer_cursor < s.composer.len() {
                let next = next_boundary(&s.composer, s.composer_cursor);
                s.composer.drain(s.composer_cursor..next);
            }
        });
    }

    fn composer_move(&self, delta: i64) {
        self.store.update(|s| {
            s.composer_cursor = if delta < 0 {
                prev_boundary(&s.composer, s.composer_cursor)
            } else {
                next_boundary(&s.composer, s.composer_cursor)
            };
        });
    }

    fn composer_delete_word(&self) {
        self.store.update(|s| {
            let before = &s.composer[..s.composer_cursor];
            let trimmed = before.trim_end();
            let start = trimmed
                .rfind(char::is_whitespace)
                .map(|i| i + 1)
                .unwrap_or(0);
            s.composer.drain(start..s.composer_cursor);
            s.composer_cursor = start;
        });
    }

    async fn list_key(&self, key: KeyEvent) {
        let view = self.store.get().view;
        if key.code == KeyCode::Esc {
            let mail_open =
                view == View::Mail && self.store.get().mail_thread.status != LoadStatus::Idle;
            if mail_open {
                self.store.update(|s| {
                    s.mail_thread = Loadable::default();
                    s.mail_thread_id = None;
                });
            } else {
                self.go(View::Chat).await;
            }
            return;
        }
        let n = panel_item_count(&self.store.snapshot(), view);
        let cur = self
            .store
            .get()
            .selected_index(view)
            .min(n.saturating_sub(1));
        let set = |ctl: &Controller, i: i64| {
            ctl.store.update(|s| {
                s.selected.insert(view, crate::format::clamp_index(i, n));
            });
        };
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => set(self, cur as i64 - 1),
            KeyCode::Down | KeyCode::Char('j') => set(self, cur as i64 + 1),
            KeyCode::Home | KeyCode::Char('g') => set(self, 0),
            KeyCode::End => set(self, n as i64 - 1),
            KeyCode::PageUp => set(self, cur as i64 - 5),
            KeyCode::PageDown => set(self, cur as i64 + 5),
            KeyCode::Char('r') => self.load_view(view, true).await,
            KeyCode::Enter | KeyCode::Char(' ') => self.panel_open_selected(view, cur).await,
            KeyCode::Char('l') | KeyCode::Char('h') | KeyCode::Char('d') if view == View::Feed => {
                let unit = self
                    .store
                    .get()
                    .feed
                    .data
                    .as_ref()
                    .and_then(|units| units.get(cur).map(|u| u.id.clone()));
                if let Some(unit) = unit {
                    let reaction = match key.code {
                        KeyCode::Char('l') => "like",
                        KeyCode::Char('h') => "love",
                        _ => "dislike",
                    };
                    self.react(&unit, reaction).await;
                }
            }
            KeyCode::Char('x') if view == View::Ideas => {
                let id = self
                    .store
                    .get()
                    .ideas
                    .data
                    .as_ref()
                    .and_then(|ideas| ideas.get(cur).map(|i| i.id.clone()));
                if let Some(id) = id {
                    self.run_idea(&id);
                }
            }
            _ => {}
        }
    }

    async fn panel_open_selected(&self, view: View, index: usize) {
        let state = self.store.snapshot();
        match view {
            View::Feed => {
                if let Some(unit) = state.feed.data.as_ref().and_then(|u| u.get(index)) {
                    let title = match &unit.emoji {
                        Some(emoji) => format!("{emoji} {}", unit.title),
                        None => unit.title.clone(),
                    };
                    let body = [
                        unit.kicker.clone(),
                        unit.summary.clone(),
                        unit.why.clone(),
                        unit.source.clone(),
                    ]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join("\n\n");
                    self.set_overlay(Some(Overlay::Detail {
                        title,
                        subtitle: unit.date.clone(),
                        body,
                        loading: false,
                    }));
                }
            }
            View::Goals => {
                if let Some(goal) = state.goals.data.as_ref().and_then(|g| g.get(index)) {
                    self.show_detail_fetch(
                        goal.title.clone(),
                        goal.status.clone(),
                        "goal",
                        json!({"id": goal.id}),
                        goal.subtitle.clone().unwrap_or_default(),
                    )
                    .await;
                }
            }
            View::Ideas => {
                if let Some(idea) = state.ideas.data.as_ref().and_then(|i| i.get(index)) {
                    self.show_detail_fetch(
                        idea.title.clone(),
                        idea.section.clone(),
                        "idea",
                        json!({"id": idea.id}),
                        idea.summary.clone().unwrap_or_default(),
                    )
                    .await;
                }
            }
            View::Tasks => {
                if let Some(data) = &state.tasks.data {
                    if let Some(task) = data.tasks.get(index) {
                        let runs = data
                            .runs
                            .iter()
                            .filter(|r| r.job_id == task.id)
                            .map(|r| {
                                format!(
                                    "{} · {}",
                                    r.status.as_deref().unwrap_or(""),
                                    r.summary.as_deref().unwrap_or("")
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        self.set_overlay(Some(Overlay::Detail {
                            title: if task.title.is_empty() {
                                task.id.clone()
                            } else {
                                task.title.clone()
                            },
                            subtitle: task.schedule.clone(),
                            body: runs,
                            loading: false,
                        }));
                    } else if let Some(run) = data.runs.get(index - data.tasks.len()) {
                        self.set_overlay(Some(Overlay::Detail {
                            title: run.job_id.clone(),
                            subtitle: run.status.clone(),
                            body: run.summary.clone().unwrap_or_default(),
                            loading: false,
                        }));
                    }
                }
            }
            View::Mail => {
                if let Some(thread) = state.mail.data.as_ref().and_then(|m| m.threads.get(index)) {
                    self.open_mail_thread(&thread.id).await;
                }
            }
            View::Files => {
                if let Some(file) = state.files.data.as_ref().and_then(|f| f.get(index)) {
                    self.download(&file.file.path.clone());
                }
            }
            View::Chat => {}
        }
    }

    async fn show_detail_fetch(
        &self,
        title: String,
        subtitle: Option<String>,
        method: &str,
        params: serde_json::Value,
        fallback: String,
    ) {
        self.set_overlay(Some(Overlay::Detail {
            title: title.clone(),
            subtitle: subtitle.clone(),
            body: String::new(),
            loading: true,
        }));
        let body = match self.bridge.call(method, params).await {
            Ok(res) => detail_body(&res).unwrap_or(fallback),
            Err(e) => format!("**Couldn't load this.** {}", e.message),
        };
        // Only replace if the user hasn't closed/replaced the overlay.
        self.store.update(|s| {
            if matches!(&s.overlay, Some(Overlay::Detail { loading: true, .. })) {
                s.overlay = Some(Overlay::Detail {
                    title,
                    subtitle,
                    body,
                    loading: false,
                });
            }
        });
    }
}

pub fn panel_item_count(state: &State, view: View) -> usize {
    match view {
        View::Chat => 0,
        View::Feed => state.feed.data.as_ref().map(|d| d.len()).unwrap_or(0),
        View::Goals => state.goals.data.as_ref().map(|d| d.len()).unwrap_or(0),
        View::Ideas => state.ideas.data.as_ref().map(|d| d.len()).unwrap_or(0),
        View::Tasks => state
            .tasks
            .data
            .as_ref()
            .map(|d| d.tasks.len() + d.runs.len())
            .unwrap_or(0),
        View::Mail => state
            .mail
            .data
            .as_ref()
            .map(|d| d.threads.len())
            .unwrap_or(0),
        View::Files => state.files.data.as_ref().map(|d| d.len()).unwrap_or(0),
    }
}

fn detail_body(value: &serde_json::Value) -> Option<String> {
    for key in [
        "body",
        "summary",
        "description",
        "detail",
        "text",
        "subtitle",
    ] {
        if let Some(s) = value.get(key).and_then(|v| v.as_str()) {
            if !s.trim().is_empty() {
                return Some(s.to_string());
            }
        }
    }
    // Nested shapes: {goal: {...}}, {idea: {...}}.
    for (_, nested) in value.as_object()? {
        if nested.is_object() {
            if let Some(body) = detail_body(nested) {
                return Some(body);
            }
        }
    }
    None
}

fn edit_overlay_input(ctl: &Controller, key: KeyEvent) {
    ctl.store.update(|s| {
        let input = match &mut s.overlay {
            Some(Overlay::Prompt { input, .. })
            | Some(Overlay::Json { input, .. })
            | Some(Overlay::Path { input, .. })
            | Some(Overlay::Workspace { input, .. }) => input,
            _ => return,
        };
        match key.code {
            KeyCode::Backspace => {
                input.pop();
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                input.push(c);
            }
            _ => {}
        }
    });
}

fn prev_boundary(text: &str, at: usize) -> usize {
    text[..at.min(text.len())]
        .char_indices()
        .last()
        .map(|(i, _)| i)
        .unwrap_or(0)
}

fn next_boundary(text: &str, at: usize) -> usize {
    let at = at.min(text.len());
    text[at..]
        .char_indices()
        .nth(1)
        .map(|(i, _)| at + i)
        .unwrap_or(text.len())
}

/// Attach-file overlay constructor used by the composer mouse button.
pub fn attach_overlay() -> Overlay {
    Overlay::Path {
        title: web::ATTACH.to_string(),
        placeholder: "/caminho/para/arquivo.txt".to_string(),
        input: String::new(),
    }
}
