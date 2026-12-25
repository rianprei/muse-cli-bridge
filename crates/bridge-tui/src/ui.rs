//! Rendering: layout, header, sidebar, status bar, splash.
//! Transcript/composer/panels live in `panels.rs`, modals in `overlays.rs`.
//! Every clickable element records a [`HitArea`] for mouse handling.

use crate::app::{HitArea, MouseAction, ScrollRegion};
use crate::format::*;
use crate::labels::web;
use crate::protocol::ConnectionState;
use crate::store::*;
use crate::theme::{gradient_at, gradient_wave, Palette};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;

pub fn render(frame: &mut Frame, state: &State, hits: &mut Vec<HitArea>, tick: u64) {
    hits.clear();
    let area = frame.area();
    let p = state.theme_mode.palette();
    frame.render_widget(Block::default().style(Style::default().bg(p.bg)), area);
    if state.phase != BootPhase::Ready {
        render_splash(frame, area, state, tick);
        crate::overlays::render_toasts(frame, area, state);
        return;
    }
    let rows = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .split(area);
    render_header(frame, rows[0], state, hits, tick);
    let show_sidebar = sidebar_visible(state, area.width);
    let show_right = right_panel_visible(state, area.width);
    let mut constraints = Vec::new();
    if show_sidebar {
        constraints.push(Constraint::Length(SIDEBAR_WIDTH));
    }
    constraints.push(Constraint::Min(0));
    if show_right {
        constraints.push(Constraint::Length(RIGHT_PANEL_WIDTH));
    }
    let cols = Layout::horizontal(constraints).split(rows[1]);
    let mut col = 0;
    if show_sidebar {
        render_sidebar(frame, cols[col], state, hits, tick);
        col += 1;
    }
    let main = cols[col];
    col += 1;
    if state.view == View::Chat {
        let composer_height = composer_height(state, main.width);
        let parts = Layout::vertical([
            Constraint::Min(0),
            Constraint::Length(composer_height),
            Constraint::Length(1),
        ])
        .split(main);
        crate::panels::render_transcript(frame, parts[0], state, hits, tick);
        crate::panels::render_composer(frame, parts[1], state, hits);
    } else {
        crate::panels::render_panel_list(frame, main, state, hits, tick);
    }
    if show_right {
        crate::panels::render_right_panel(frame, cols[col], state, hits, tick);
    }
    render_status_bar(frame, rows[2], state);
    crate::overlays::render_toasts(frame, area, state);
    if state.overlay.is_some() {
        crate::overlays::render_overlay(frame, area, state, hits);
    }
}

fn composer_height(state: &State, width: u16) -> u16 {
    let inner = width.saturating_sub(4).max(10) as usize;
    let lines = wrap_text(&state.composer, inner).len().max(1);
    let attachments = if state.attachments.is_empty() { 0 } else { 1 };
    // border (2) + text lines (capped) + attach row (1) + chips
    (2 + lines.min(5) + 1 + attachments) as u16
}

pub fn style(fg: Color) -> Style {
    Style::default().fg(fg)
}

pub fn bold(fg: Color) -> Style {
    Style::default().fg(fg).add_modifier(Modifier::BOLD)
}

pub fn gradient_spans(text: &str, phase: f32, wave: bool, bold_text: bool) -> Vec<Span<'static>> {
    let chars: Vec<char> = text.chars().collect();
    let spread = chars.len().max(1) as f32;
    chars
        .into_iter()
        .enumerate()
        .map(|(i, ch)| {
            let t = phase + i as f32 / spread;
            let color = if wave {
                gradient_wave(t)
            } else {
                gradient_at(t)
            };
            let mut style = Style::default().fg(color);
            if bold_text {
                style = style.add_modifier(Modifier::BOLD);
            }
            Span::styled(ch.to_string(), style)
        })
        .collect()
}

pub fn wrap_text(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![String::new()];
    }
    let mut out = Vec::new();
    for paragraph in text.split('\n') {
        if paragraph.is_empty() {
            out.push(String::new());
            continue;
        }
        let options = textwrap::Options::new(width).break_words(true);
        for line in textwrap::wrap(paragraph, options) {
            out.push(line.into_owned());
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

pub fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 3,
        width,
        height,
    }
}

fn render_header(frame: &mut Frame, area: Rect, state: &State, hits: &mut Vec<HitArea>, tick: u64) {
    let p = state.theme_mode.palette();
    frame.render_widget(Block::default().style(Style::default().bg(p.surface)), area);
    let compact = area.width < 100;
    let mut spans = gradient_spans(
        "◆ muse",
        if state.awaiting {
            tick as f32 / 30.0
        } else {
            0.0
        },
        state.awaiting,
        true,
    );
    spans.push(Span::raw("  "));
    let mut x = area.x + 1;
    let logo_width = 8u16;
    x += logo_width;
    for (view, label, icon, _) in VIEWS {
        let on = view == state.view;
        let text = if compact && !on {
            format!(" {icon} ")
        } else {
            format!(" {icon} {label} ")
        };
        let w = display_width(&text) as u16;
        if x + w < area.x + area.width {
            hits.push(HitArea::new(
                Rect {
                    x,
                    y: area.y,
                    width: w,
                    height: 1,
                },
                MouseAction::View(view),
            ));
        }
        let style = if on {
            Style::default().fg(p.white).bg(p.meta_blue)
        } else {
            style(p.text_muted)
        };
        spans.push(Span::styled(text, style));
        spans.push(Span::raw(" "));
        x += w + 1;
    }
    // Right side: chat title, demo, unread, connection, theme, Ligar.
    let (conn_label, conn_color) = match state.connection {
        ConnectionState::Online => ("online", p.green),
        ConnectionState::Connecting => ("connecting", p.yellow),
        ConnectionState::Offline => ("offline", p.red),
        ConnectionState::AuthNeeded => ("sign in", p.yellow),
    };
    let theme_label = if compact {
        if state.theme_mode == crate::theme::ThemeName::Dark {
            "☾"
        } else {
            "☀"
        }
    } else if state.theme_mode == crate::theme::ThemeName::Dark {
        "tema: escuro"
    } else {
        "tema: claro"
    };
    let mut right: Vec<Span> = Vec::new();
    if state.view == View::Chat && !compact {
        right.push(Span::styled(
            truncate(&state.chat.title, 28),
            bold(p.text_soft),
        ));
        right.push(Span::raw("  "));
    }
    if state.demo {
        right.push(Span::styled("demo", style(p.yellow)));
        right.push(Span::raw("  "));
    }
    if state.unread > 0 {
        let label = if state.unread > 99 {
            "99+".to_string()
        } else {
            state.unread.to_string()
        };
        right.push(Span::styled(
            format!(" {label} "),
            Style::default().fg(p.white).bg(p.red),
        ));
        right.push(Span::raw("  "));
    }
    right.push(Span::styled("●", style(conn_color)));
    right.push(Span::styled(format!(" {conn_label}"), style(p.text_muted)));
    right.push(Span::raw("  "));
    let theme_start = display_width(&right.iter().map(|s| s.content.as_ref()).collect::<String>());
    right.push(Span::styled(theme_label, style(p.link)));
    right.push(Span::raw("  "));
    let login_start = display_width(&right.iter().map(|s| s.content.as_ref()).collect::<String>());
    right.push(Span::styled(web::CONNECT, style(p.link)));
    let right_width =
        display_width(&right.iter().map(|s| s.content.as_ref()).collect::<String>()) as u16;
    let right_x = area.x + area.width.saturating_sub(right_width + 1);
    hits.push(HitArea::new(
        Rect {
            x: right_x + theme_start as u16,
            y: area.y,
            width: display_width(theme_label) as u16,
            height: 1,
        },
        MouseAction::ThemeToggle,
    ));
    hits.push(HitArea::new(
        Rect {
            x: right_x + login_start as u16,
            y: area.y,
            width: display_width(web::CONNECT) as u16,
            height: 1,
        },
        MouseAction::Login,
    ));
    let left = Rect {
        x: area.x + 1,
        width: area.width.saturating_sub(right_width + 2),
        ..area
    };
    frame.render_widget(Paragraph::new(Line::from(spans)), left);
    frame.render_widget(
        Paragraph::new(Line::from(right)),
        Rect {
            x: right_x,
            width: right_width,
            ..area
        },
    );
}

fn render_sidebar(
    frame: &mut Frame,
    area: Rect,
    state: &State,
    hits: &mut Vec<HitArea>,
    tick: u64,
) {
    let p = state.theme_mode.palette();
    let focused = state.focus == Focus::Sidebar;
    let block = Block::default()
        .borders(Borders::RIGHT)
        .border_style(style(if focused { p.meta_blue } else { p.divider }))
        .style(Style::default().bg(p.surface));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    hits.push(HitArea::new(
        area,
        MouseAction::Region(ScrollRegion::Sidebar),
    ));
    let nav: [(&str, &str); 7] = [
        (web::CONVERSATION, "◆"),
        (web::SEARCH, "⌕"),
        (web::CREATE_SPACE, "+"),
        ("Atividade", "◈"),
        ("Aprovações", "✓"),
        ("Identidade", "◎"),
        ("Configurações", "⚙"),
    ];
    let mut lines: Vec<Line> = Vec::new();
    for (i, (label, icon)) in nav.iter().enumerate() {
        hits.push(HitArea::new(
            Rect {
                x: inner.x,
                y: inner.y + i as u16,
                width: inner.width,
                height: 1,
            },
            MouseAction::SidebarNav(i),
        ));
        lines.push(Line::from(vec![
            Span::styled(format!(" {icon} "), style(p.meta_blue)),
            Span::styled(
                label.to_string(),
                style(if focused { p.white } else { p.text_soft }),
            ),
        ]));
    }
    lines.push(Line::raw(""));
    let chats_y = inner.y + lines.len() as u16;
    hits.push(HitArea::new(
        Rect {
            x: inner.x + inner.width.saturating_sub(6),
            y: chats_y,
            width: 6,
            height: 1,
        },
        MouseAction::NewChat,
    ));
    lines.push(Line::from(vec![
        Span::styled(" CHATS", bold(if focused { p.link } else { p.text_muted })),
        Span::raw(" ".repeat(inner.width.saturating_sub(12) as usize)),
        Span::styled("+ new", style(p.link)),
    ]));
    lines.push(Line::raw(""));
    let list_start = lines.len();
    let now = now_ms();
    let sessions = state.sessions.data.clone().unwrap_or_default();
    if state.sessions.status == LoadStatus::Loading && state.sessions.data.is_none() {
        lines.push(Line::styled(
            format!(" {} loading chats", spinner(tick)),
            style(p.text_muted),
        ));
    }
    if state.sessions.status == LoadStatus::Error && state.sessions.data.is_none() {
        let error = state
            .sessions
            .error
            .clone()
            .unwrap_or_else(|| "Couldn't load chats".into());
        for line in wrap_text(&error, inner.width.saturating_sub(2) as usize) {
            lines.push(Line::styled(format!(" {line}"), style(p.red)));
        }
    }
    // Group by web day label, keep flat index for keyboard/mouse.
    let mut last_group = String::new();
    let mut row_of_index: Vec<(usize, usize)> = Vec::new(); // (session idx, line idx)
    for (i, session) in sessions.iter().enumerate() {
        let group = web_day_label(session.updated_at_ms, now);
        if group != last_group && !group.is_empty() {
            lines.push(Line::styled(format!(" {group}"), style(p.text_faint)));
            last_group = group;
        }
        row_of_index.push((i, lines.len()));
        let active = session.session_id == state.chat.session_id;
        let selected = focused && i == state.sidebar_index;
        let main = !session.is_thread && session.session_id.is_none();
        let icon = if main {
            "◆"
        } else if session.pinned {
            "★"
        } else {
            "#"
        };
        let icon_color = if main {
            gradient_at(0.15)
        } else if session.pinned {
            p.yellow
        } else {
            p.text_faint
        };
        let right = if session.unread > 0 {
            format!(
                " {} ",
                if session.unread > 9 {
                    "9+".to_string()
                } else {
                    session.unread.to_string()
                }
            )
        } else {
            ago(session.updated_at_ms, now)
        };
        let title = if main {
            "Main chat".to_string()
        } else if session.title.is_empty() {
            "untitled".to_string()
        } else {
            session.title.clone()
        };
        let title_w = (inner.width as usize).saturating_sub(4 + right.len().max(3));
        let bg = if selected {
            p.raised
        } else if active {
            p.card
        } else {
            p.surface
        };
        let title_style = Style::default()
            .fg(if active || selected {
                p.white
            } else if session.unread > 0 {
                p.text
            } else {
                p.text_soft
            })
            .bg(bg);
        let right_span = if session.unread > 0 {
            Span::styled(right.clone(), Style::default().fg(p.white).bg(p.red))
        } else {
            Span::styled(right.clone(), Style::default().fg(p.text_faint).bg(bg))
        };
        lines.push(Line::from(vec![
            Span::styled(
                "▎",
                Style::default()
                    .fg(if active { p.meta_blue } else { p.surface })
                    .bg(bg),
            ),
            Span::styled(icon, Style::default().fg(icon_color).bg(bg)),
            Span::styled(" ", Style::default().bg(bg)),
            Span::styled(pad_end(&truncate(&title, title_w), title_w), title_style),
            Span::styled(" ", Style::default().bg(bg)),
            right_span,
        ]));
    }
    // Footer hints pinned to the bottom two rows.
    let footer: Vec<Line> = if focused {
        vec![
            Line::from(vec![
                Span::styled(" ↵ ", style(p.text_soft)),
                Span::styled("open  ", style(p.text_faint)),
                Span::styled("n ", style(p.text_soft)),
                Span::styled("new  ", style(p.text_faint)),
                Span::styled("r ", style(p.text_soft)),
                Span::styled("rename", style(p.text_faint)),
            ]),
            Line::from(vec![
                Span::styled(" p ", style(p.text_soft)),
                Span::styled("pin  ", style(p.text_faint)),
                Span::styled("a ", style(p.text_soft)),
                Span::styled("archive  ", style(p.text_faint)),
                Span::styled("x ", style(p.text_soft)),
                Span::styled("del", style(p.text_faint)),
            ]),
        ]
    } else {
        vec![Line::styled(" Tab to browse chats", style(p.text_faint))]
    };
    let visible = inner.height.saturating_sub(footer.len() as u16) as usize;
    // Scroll so the selected row stays visible.
    let selected_line = row_of_index
        .iter()
        .find(|(i, _)| *i == state.sidebar_index)
        .map(|(_, line)| *line)
        .unwrap_or(list_start);
    let offset = if selected_line >= visible && visible > 0 {
        selected_line + 1 - visible
    } else {
        0
    };
    for (session_idx, line_idx) in &row_of_index {
        if *line_idx >= offset && *line_idx < offset + visible {
            hits.push(HitArea::new(
                Rect {
                    x: inner.x,
                    y: inner.y + (line_idx - offset) as u16,
                    width: inner.width,
                    height: 1,
                },
                MouseAction::ChatRow(*session_idx),
            ));
        }
    }
    let body_area = Rect {
        height: visible as u16,
        ..inner
    };
    frame.render_widget(Paragraph::new(lines).scroll((offset as u16, 0)), body_area);
    let footer_area = Rect {
        y: inner.y + inner.height.saturating_sub(footer.len() as u16),
        height: footer.len() as u16,
        ..inner
    };
    frame.render_widget(Paragraph::new(footer), footer_area);
}

fn kbd(p: Palette, key: &str, label: &str) -> Vec<Span<'static>> {
    let mut spans = vec![Span::styled(
        format!(" {key} "),
        Style::default().fg(p.text_muted).bg(p.raised),
    )];
    if !label.is_empty() {
        spans.push(Span::styled(format!(" {label}"), style(p.text_muted)));
    }
    spans.push(Span::raw(" "));
    spans
}

fn render_status_bar(frame: &mut Frame, area: Rect, state: &State) {
    let p = state.theme_mode.palette();
    frame.render_widget(Block::default().style(Style::default().bg(p.surface)), area);
    let width = area.width;
    let narrow = width < 90;
    let tiny = width < 60;
    let conn_color = match state.connection {
        ConnectionState::Online => p.green,
        ConnectionState::Offline => p.red,
        ConnectionState::AuthNeeded => p.yellow,
        ConnectionState::Connecting => p.text_muted,
    };
    // Left segments carry a keep-rank: when the bar is crowded (e.g.
    // the awaiting label on the right) whole segments drop instead of
    // clipping mid-word into the right-hand hints.
    let mut left: Vec<(u8, Span)> = vec![
        (100, Span::styled("● ", style(conn_color))),
        (
            100,
            Span::styled(state.connection.as_str(), style(p.text_soft)),
        ),
    ];
    if !tiny {
        left.push((
            10,
            Span::styled(
                format!(" · {}", short_vm_id(&state.vm_id, 8)),
                style(p.text_muted),
            ),
        ));
    }
    if !narrow && state.active_tool.is_empty() {
        if let Some(online) = state.device_online {
            left.push((
                40,
                Span::styled(
                    format!(" · device {}", if online { "online" } else { "offline" }),
                    style(if online { p.green } else { p.red }),
                ),
            ));
        }
        left.push((
            20,
            Span::styled(
                format!(" · {}", workspace_count_label(state.workspace_count())),
                style(p.text_faint),
            ),
        ));
    }
    if !tiny {
        left.push((
            30,
            Span::styled(
                format!(" · {} unread", state.unread),
                style(if state.unread > 0 {
                    p.yellow
                } else {
                    p.text_faint
                }),
            ),
        ));
    }
    left.push((
        90,
        Span::styled(
            format!(" · {}", state.approval_mode.as_str()),
            style(p.text_muted),
        ),
    ));
    if !narrow {
        left.push((
            5,
            Span::styled(
                format!(" · {}", state.theme_mode.as_str()),
                style(p.text_faint),
            ),
        ));
    }
    if !state.active_tool.is_empty() && !narrow {
        left.push((
            50,
            Span::styled(format!(" · tool: {}", state.active_tool), style(p.link)),
        ));
    }
    let mut right: Vec<Span> = Vec::new();
    if state.awaiting {
        right.push(Span::styled(
            if narrow {
                "replying… "
            } else {
                "your Muse is replying… "
            },
            style(p.text_muted),
        ));
    }
    if !narrow {
        right.extend(kbd(p, "^K", if tiny { "" } else { "go" }));
        right.extend(kbd(
            p,
            "Tab",
            if tiny {
                ""
            } else if state.focus == Focus::Sidebar {
                "back"
            } else {
                "chats"
            },
        ));
        if state.view == View::Chat {
            right.extend(kbd(p, "/", "commands"));
        }
        right.extend(kbd(p, "^N", if tiny { "" } else { "new chat" }));
    }
    right.extend(kbd(p, "F1", if tiny { "" } else { "help" }));
    let right_width =
        display_width(&right.iter().map(|s| s.content.as_ref()).collect::<String>()) as u16;
    let left_avail = area.width.saturating_sub(right_width + 2) as usize;
    while left.len() > 2
        && left
            .iter()
            .map(|(_, s)| display_width(&s.content))
            .sum::<usize>()
            > left_avail
    {
        let drop = left
            .iter()
            .enumerate()
            .min_by_key(|(_, (rank, _))| *rank)
            .map(|(i, _)| i)
            .unwrap_or(0);
        left.remove(drop);
    }
    let left: Vec<Span> = left.into_iter().map(|(_, span)| span).collect();
    frame.render_widget(
        Paragraph::new(Line::from(left)),
        Rect {
            x: area.x + 1,
            width: area.width.saturating_sub(right_width + 1),
            ..area
        },
    );
    frame.render_widget(
        Paragraph::new(Line::from(right)),
        Rect {
            x: area.x + area.width.saturating_sub(right_width),
            width: right_width,
            ..area
        },
    );
}

fn render_splash(frame: &mut Frame, area: Rect, state: &State, tick: u64) {
    let p = state.theme_mode.palette();
    let big = area.width >= 44 && area.height >= 16;
    let mut lines: Vec<Line> = Vec::new();
    if big {
        // Block-letter "muse" approximation of the OpenTUI ascii-font.
        let art = [
            "█▀▄▀█ █ █ █▀▀ █▀▀",
            "█ ▀ █ █ █ ▀▀█ █▀▀",
            "▀   ▀ ▀▀▀ ▀▀▀ ▀▀▀",
        ];
        for (i, row) in art.iter().enumerate() {
            lines.push(Line::from(gradient_spans(
                row,
                tick as f32 / 40.0 + i as f32 * 0.12,
                true,
                true,
            )));
        }
    } else {
        lines.push(Line::from(gradient_spans("◆ muse", 0.0, false, true)));
    }
    lines.push(Line::raw(""));
    lines.push(Line::styled(
        "your personal AI, in the terminal",
        style(p.text_muted),
    ));
    lines.push(Line::raw(""));
    lines.push(Line::raw(""));
    let working =
        matches!(state.phase, BootPhase::Starting | BootPhase::Connecting) || state.login_busy;
    if working {
        lines.push(Line::from(vec![
            Span::styled(spinner(tick), style(gradient_wave(tick as f32 / 40.0))),
            Span::styled(format!("  {}", state.phase_detail), style(p.text_soft)),
        ]));
    }
    let height = lines.len() as u16;
    let top = area.y + area.height.saturating_sub(height + 14) / 2;
    for (i, line) in lines.into_iter().enumerate() {
        let w = line.width() as u16;
        let x = area.x + area.width.saturating_sub(w) / 2;
        frame.render_widget(
            Paragraph::new(line),
            Rect {
                x,
                y: top + i as u16,
                width: w.min(area.width),
                height: 1,
            },
        );
    }
    let card_y = top + height + 1;
    if state.phase == BootPhase::Auth && !state.login_busy {
        let card = centered(
            Rect {
                y: card_y,
                height: area.height.saturating_sub(card_y - area.y),
                ..area
            },
            72.min(area.width.saturating_sub(4)),
            11,
        );
        let block = ratatui::widgets::Block::default()
            .borders(Borders::ALL)
            .border_type(ratatui::widgets::BorderType::Rounded)
            .border_style(style(p.meta_blue))
            .style(Style::default().bg(p.card));
        let inner = block.inner(card);
        frame.render_widget(block, card);
        let mut card_lines = vec![
            Line::styled("Let's get you signed in", bold(p.white)),
            Line::raw(""),
        ];
        for line in wrap_text(
            "Log in at muse.ai in Chrome, Brave, Arc or Edge, then press L. muse-cli copies that login to this computer; your password never leaves the browser.",
            inner.width.saturating_sub(6) as usize,
        ) {
            card_lines.push(Line::styled(line, style(p.text_soft)));
        }
        if !state.phase_detail.is_empty() {
            card_lines.push(Line::raw(""));
            for line in wrap_text(&state.phase_detail, inner.width.saturating_sub(6) as usize) {
                card_lines.push(Line::styled(line, style(p.text_muted)));
            }
        }
        card_lines.push(Line::raw(""));
        let mut keys = kbd(p, "L", "sign in from browser");
        keys.extend(kbd(p, "Q", "quit"));
        card_lines.push(Line::from(keys));
        frame.render_widget(
            Paragraph::new(card_lines),
            Rect {
                x: inner.x + 3,
                width: inner.width.saturating_sub(6),
                ..inner
            },
        );
    }
    if state.phase == BootPhase::Fatal {
        let card = centered(
            Rect {
                y: card_y,
                height: area.height.saturating_sub(card_y - area.y),
                ..area
            },
            76.min(area.width.saturating_sub(4)),
            10,
        );
        let block = ratatui::widgets::Block::default()
            .borders(Borders::ALL)
            .border_type(ratatui::widgets::BorderType::Rounded)
            .border_style(style(p.red))
            .style(Style::default().bg(p.card));
        let inner = block.inner(card);
        frame.render_widget(block, card);
        let mut card_lines = vec![
            Line::styled("Couldn't reach your Muse", bold(p.white)),
            Line::raw(""),
        ];
        for line in wrap_text(&state.phase_detail, inner.width.saturating_sub(6) as usize) {
            card_lines.push(Line::styled(line, style(p.text_soft)));
        }
        card_lines.push(Line::raw(""));
        let mut keys = kbd(p, "R", "retry");
        keys.extend(kbd(p, "Q", "quit"));
        card_lines.push(Line::from(keys));
        frame.render_widget(
            Paragraph::new(card_lines),
            Rect {
                x: inner.x + 3,
                width: inner.width.saturating_sub(6),
                ..inner
            },
        );
    }
    let footer = format!(
        "muse-cli {}{}",
        state.version,
        if state.demo { " · demo" } else { "" }
    );
    let w = display_width(&footer) as u16;
    frame.render_widget(
        Paragraph::new(Line::styled(footer, style(p.text_faint))),
        Rect {
            x: area.x + area.width.saturating_sub(w) / 2,
            y: area.y + area.height.saturating_sub(1),
            width: w,
            height: 1,
        },
    );
}
