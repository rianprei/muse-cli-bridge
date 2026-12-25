//! Transcript (streaming draft, pending bubbles, cards, choices),
//! composer, non-chat panel lists and the right detail panel.

use crate::app::{HitArea, MouseAction, ScrollRegion};
use crate::format::*;
use crate::labels::{slash_matches, web};
use crate::protocol::{Message, Role};
use crate::store::*;
use crate::theme::Palette;
use crate::ui::{bold, gradient_spans, style, wrap_text};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};
use ratatui::Frame;

type Row = (Line<'static>, Option<MouseAction>);

fn row(line: Line<'static>) -> Row {
    (line, None)
}

pub fn render_transcript(
    frame: &mut Frame,
    area: Rect,
    state: &State,
    hits: &mut Vec<HitArea>,
    tick: u64,
) {
    let p = state.theme_mode.palette();
    hits.push(HitArea::new(
        area,
        MouseAction::Region(ScrollRegion::Transcript),
    ));
    let width = area.width.saturating_sub(4).max(10) as usize;
    let mut rows: Vec<Row> = Vec::new();
    let empty = !state.history_loading
        && state.messages.is_empty()
        && state.draft.is_none()
        && state.thinking_since_ms.is_none()
        && state.pending.is_empty();
    if empty {
        rows.push(row(Line::raw("")));
        let greeting = if state.chat.session_id.is_none() {
            "Hi, I'm your Muse.".to_string()
        } else {
            format!("“{}”", state.chat.title)
        };
        rows.push(row(Line::from(gradient_spans(&greeting, 0.0, false, true))));
        rows.push(row(Line::raw("")));
        rows.push(row(Line::styled(
            "Ask anything, or press Ctrl+K for bridge commands.",
            style(p.text_muted),
        )));
    }
    if state.history_loading && state.messages.is_empty() {
        for i in 0..4 {
            rows.push(row(Line::styled(
                "█".repeat((width / 2).saturating_sub(i * 3).max(8)),
                style(p.card),
            )));
            rows.push(row(Line::raw("")));
        }
    }
    let mut last_day = String::new();
    for message in &state.messages {
        let day = web_day_label(message.at_ms, now_ms());
        if !day.is_empty() && day != last_day {
            rows.push(row(Line::styled(
                format!("── {day} ──"),
                style(p.text_faint),
            )));
            rows.push(row(Line::raw("")));
            last_day = day;
        }
        message_rows(&mut rows, message, state, width, false, tick);
    }
    for pending in &state.pending {
        rows.push(row(Line::styled("You", bold(p.link))));
        for line in wrap_text(&pending.text, width) {
            rows.push(row(user_bubble_line(p, &line, width)));
        }
        if pending.failed {
            rows.push((
                Line::styled("Not sent · click to retry", style(p.red)),
                Some(MouseAction::RetryPending(pending.key.clone())),
            ));
        } else {
            rows.push(row(Line::styled("Sending…", style(p.text_faint))));
        }
        rows.push(row(Line::raw("")));
    }
    if !state.activities.is_empty() && state.awaiting {
        for activity in &state.activities {
            let label = if activity.status_title.is_empty() {
                activity.title.clone()
            } else {
                activity.status_title.clone()
            };
            rows.push(row(Line::from(vec![
                Span::styled(format!("{} ", spinner(tick)), style(p.link)),
                Span::styled(
                    truncate(&label, width.saturating_sub(4)),
                    style(p.text_muted),
                ),
            ])));
        }
    }
    if let Some(draft) = &state.draft {
        message_rows(&mut rows, draft, state, width, true, tick);
    } else if state.thinking_since_ms.is_some() {
        let secs = state
            .thinking_since_ms
            .map(|since| ((now_ms() - since).max(0) / 1000) as u64)
            .unwrap_or(0);
        rows.push(row(Line::from(vec![
            Span::styled(format!("{} ", spinner(tick)), style(p.link)),
            Span::styled(
                format!("Muse is thinking… {secs}s"),
                style(p.text_muted).add_modifier(Modifier::ITALIC),
            ),
        ])));
    }
    let total = rows.len();
    let visible = area.height as usize;
    let offset = if state.follow_bottom {
        total.saturating_sub(visible)
    } else {
        state
            .transcript_scroll
            .min(total.saturating_sub(visible.min(total)))
    };
    let mut lines = Vec::new();
    for (i, (line, action)) in rows.into_iter().enumerate() {
        if i >= offset && i < offset + visible {
            if let Some(action) = action {
                hits.push(HitArea::new(
                    Rect {
                        x: area.x + 2,
                        y: area.y + (i - offset) as u16,
                        width: area.width.saturating_sub(4),
                        height: 1,
                    },
                    action,
                ));
            }
            lines.push(line);
        }
    }
    frame.render_widget(
        Paragraph::new(lines),
        Rect {
            x: area.x + 2,
            width: area.width.saturating_sub(4),
            ..area
        },
    );
}

fn user_bubble_line(p: Palette, text: &str, width: usize) -> Line<'static> {
    let padded = format!(" {} ", pad_end(text, width.saturating_sub(2)));
    Line::from(Span::styled(
        padded,
        Style::default().fg(p.user_text).bg(p.user_bubble),
    ))
}

fn message_rows(
    rows: &mut Vec<Row>,
    message: &Message,
    state: &State,
    width: usize,
    streaming: bool,
    tick: u64,
) {
    let p = state.theme_mode.palette();
    match message.role {
        Role::User => {
            rows.push(row(Line::from(vec![
                Span::styled("You", bold(p.link)),
                Span::styled(format!("  {}", clock(message.at_ms)), style(p.text_faint)),
            ])));
            for line in wrap_text(&message.text, width.saturating_sub(2)) {
                rows.push(row(user_bubble_line(p, &line, width)));
            }
        }
        Role::Assistant => {
            if !message.widget {
                let mut header = gradient_spans(
                    "◆ Muse",
                    if streaming { tick as f32 / 25.0 } else { 0.0 },
                    streaming,
                    true,
                );
                header.push(Span::styled(
                    format!("  {}", clock(message.at_ms)),
                    style(p.text_faint),
                ));
                rows.push(row(Line::from(header)));
            }
            if !message.text.trim().is_empty() {
                let text = if streaming {
                    format!("{}▌", message.text)
                } else {
                    message.text.clone()
                };
                for line in wrap_text(&text, width) {
                    rows.push(row(Line::styled(line, style(p.text))));
                }
            }
        }
    }
    for file in &message.files {
        let label = file.label.clone().unwrap_or_else(|| file_name(&file.path));
        let size = bytes(file.byte_len);
        rows.push(row(Line::styled(
            format!(
                "▤ {label}{}",
                if size.is_empty() {
                    String::new()
                } else {
                    format!(" · {size}")
                }
            ),
            style(p.link),
        )));
    }
    if let Some(card) = &message.card {
        let icon = match card.kind.as_str() {
            "internal_link_action_card" => "⚙",
            _ => "◇",
        };
        rows.push(row(Line::styled(
            format!(
                "╭─ {icon} {}",
                truncate(&card.title, width.saturating_sub(6))
            ),
            style(p.divider),
        )));
        if let Some(subtitle) = &card.subtitle {
            rows.push(row(Line::styled(
                format!("│  {}", truncate(subtitle, width.saturating_sub(4))),
                style(p.text_muted),
            )));
        }
        let where_ = card.url.as_ref().map(|u| host(u)).or_else(|| {
            if card.kind == "internal_link_action_card" {
                Some("Finish this in the Muse app".to_string())
            } else {
                None
            }
        });
        if let Some(where_) = where_ {
            rows.push(row(Line::styled(format!("│  {where_}"), style(p.link))));
        }
        if let Some(status) = &card.status {
            rows.push(row(Line::styled(
                format!("│  {status}"),
                style(p.text_faint),
            )));
        }
        rows.push(row(Line::styled("╰─", style(p.divider))));
    }
    if !streaming {
        for choice in &message.choices {
            for option in &choice.options {
                let selected = choice.selected.as_deref() == Some(option.as_str());
                rows.push(row(Line::styled(
                    format!("{} {option}", if selected { "●" } else { "○" }),
                    if selected {
                        bold(p.link)
                    } else {
                        style(p.text_soft)
                    },
                )));
            }
        }
    }
    rows.push(row(Line::raw("")));
}

pub fn render_composer(frame: &mut Frame, area: Rect, state: &State, hits: &mut Vec<HitArea>) {
    let p = state.theme_mode.palette();
    let focused = state.focus == Focus::Composer && state.overlay.is_none();
    let area = Rect {
        x: area.x + 2,
        width: area.width.saturating_sub(4),
        ..area
    };
    hits.push(HitArea::new(area, MouseAction::ComposerFocus));
    let title = if focused {
        if state.awaiting {
            " Muse is replying · you can keep typing "
        } else {
            " ↵ send · ⇧↵ newline · / commands "
        }
    } else {
        ""
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(style(if focused { p.meta_blue } else { p.divider }))
        .style(Style::default().bg(p.card))
        .title_bottom(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }
    let mut y = inner.y;
    if !state.attachments.is_empty() {
        let mut spans = Vec::new();
        let mut x = inner.x + 1;
        for (i, path) in state.attachments.iter().take(4).enumerate() {
            let label = format!(" {} × ", file_name(path));
            let w = display_width(&label) as u16;
            hits.push(HitArea::new(
                Rect {
                    x,
                    y,
                    width: w,
                    height: 1,
                },
                MouseAction::RemoveAttachment(i),
            ));
            spans.push(Span::styled(
                label,
                Style::default().fg(p.text).bg(p.raised),
            ));
            spans.push(Span::raw(" "));
            x += w + 1;
        }
        if state.attachments.len() > 4 {
            spans.push(Span::styled(
                format!("+{} more", state.attachments.len() - 4),
                style(p.text_muted),
            ));
        }
        frame.render_widget(
            Paragraph::new(Line::from(spans)),
            Rect {
                x: inner.x + 1,
                y,
                width: inner.width.saturating_sub(2),
                height: 1,
            },
        );
        y += 1;
    }
    let text_width = inner.width.saturating_sub(2) as usize;
    let placeholder = if state.chat.session_id.is_some() {
        format!("Message “{}”", state.chat.title)
    } else {
        "Message your Muse".to_string()
    };
    let text_area = Rect {
        x: inner.x + 1,
        y,
        width: inner.width.saturating_sub(2),
        height: inner.height.saturating_sub(y - inner.y + 1),
    };
    if state.composer.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::styled(placeholder, style(p.text_faint))),
            text_area,
        );
        if focused {
            frame.set_cursor_position((text_area.x, text_area.y));
        }
    } else {
        let lines = wrap_text(&state.composer, text_width.max(1));
        let visible = text_area.height as usize;
        let offset = lines.len().saturating_sub(visible.max(1));
        let rendered: Vec<Line> = lines
            .iter()
            .skip(offset)
            .map(|l| Line::styled(l.clone(), style(p.text)))
            .collect();
        frame.render_widget(Paragraph::new(rendered), text_area);
        if focused {
            // Cursor: wrap the text before the cursor and take its tail.
            let before = &state.composer[..state.composer_cursor.min(state.composer.len())];
            let wrapped = wrap_text(before, text_width.max(1));
            let line_idx = wrapped.len().saturating_sub(1);
            let col = wrapped.last().map(|l| display_width(l)).unwrap_or(0);
            let row = line_idx
                .saturating_sub(offset)
                .min(visible.saturating_sub(1));
            frame.set_cursor_position((
                text_area.x + (col as u16).min(text_area.width.saturating_sub(1)),
                text_area.y + row as u16,
            ));
        }
    }
    // Attach row pinned to the bottom of the composer box.
    let attach_y = inner.y + inner.height - 1;
    let label = format!("＋ {}", web::ATTACH);
    hits.push(HitArea::new(
        Rect {
            x: inner.x + 1,
            y: attach_y,
            width: display_width(&label) as u16,
            height: 1,
        },
        MouseAction::Attach,
    ));
    frame.render_widget(
        Paragraph::new(Line::styled(label, style(p.link))),
        Rect {
            x: inner.x + 1,
            y: attach_y,
            width: inner.width.saturating_sub(2),
            height: 1,
        },
    );
    // Slash-command menu above the composer.
    let matches = slash_matches(&state.composer);
    if focused && !matches.is_empty() {
        let height = (matches.len() as u16).min(8);
        let menu = Rect {
            x: area.x,
            y: area.y.saturating_sub(height),
            width: area.width.min(52),
            height,
        };
        frame.render_widget(Block::default().style(Style::default().bg(p.card)), menu);
        let selected = state.slash_index.min(matches.len() - 1);
        let lines: Vec<Line> = matches
            .iter()
            .take(height as usize)
            .enumerate()
            .map(|(i, (cmd, desc))| {
                let on = i == selected;
                Line::from(vec![
                    Span::styled(
                        format!(" {cmd} "),
                        if on { bold(p.white) } else { style(p.link) },
                    ),
                    Span::styled(desc.to_string(), style(p.text_muted)),
                ])
                .style(if on {
                    Style::default().bg(p.selection)
                } else {
                    Style::default().bg(p.card)
                })
            })
            .collect();
        frame.render_widget(Paragraph::new(lines), menu);
    }
}

struct PanelRow {
    title: String,
    subtitle: String,
    badge: String,
}

fn panel_rows(state: &State, view: View) -> Vec<PanelRow> {
    match view {
        View::Feed => state
            .feed
            .data
            .as_ref()
            .map(|units| {
                units
                    .iter()
                    .map(|u| PanelRow {
                        title: match &u.emoji {
                            Some(e) => format!("{e} {}", u.title),
                            None => u.title.clone(),
                        },
                        subtitle: one_line(u.summary.as_deref().unwrap_or("")),
                        badge: u.reaction.clone().unwrap_or_default(),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        View::Goals => state
            .goals
            .data
            .as_ref()
            .map(|goals| {
                goals
                    .iter()
                    .map(|g| PanelRow {
                        title: g.title.clone(),
                        subtitle: g.subtitle.clone().unwrap_or_default(),
                        badge: g.status.clone().unwrap_or_default(),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        View::Ideas => state
            .ideas
            .data
            .as_ref()
            .map(|ideas| {
                ideas
                    .iter()
                    .map(|i| PanelRow {
                        title: i.title.clone(),
                        subtitle: one_line(i.summary.as_deref().unwrap_or("")),
                        badge: i.section.clone().unwrap_or_default(),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        View::Tasks => state
            .tasks
            .data
            .as_ref()
            .map(|data| {
                let mut rows: Vec<PanelRow> = data
                    .tasks
                    .iter()
                    .map(|t| PanelRow {
                        title: if t.title.is_empty() {
                            t.id.clone()
                        } else {
                            t.title.clone()
                        },
                        subtitle: cadence(t.schedule.as_deref()),
                        badge: if t.enabled == Some(false) {
                            "off".to_string()
                        } else {
                            t.next_run.clone().unwrap_or_default()
                        },
                    })
                    .collect();
                rows.extend(data.runs.iter().map(|r| PanelRow {
                    title: format!("↳ {}", r.job_id),
                    subtitle: one_line(r.summary.as_deref().unwrap_or("")),
                    badge: r.status.clone().unwrap_or_default(),
                }));
                rows
            })
            .unwrap_or_default(),
        View::Mail => state
            .mail
            .data
            .as_ref()
            .map(|mail| {
                mail.threads
                    .iter()
                    .map(|t| PanelRow {
                        title: t.subject.clone().unwrap_or_else(|| "(no subject)".into()),
                        subtitle: one_line(t.preview.as_deref().unwrap_or("")),
                        badge: t.last_from.clone().unwrap_or_default(),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        View::Files => state
            .files
            .data
            .as_ref()
            .map(|files| {
                files
                    .iter()
                    .map(|f| PanelRow {
                        title: f
                            .file
                            .label
                            .clone()
                            .unwrap_or_else(|| file_name(&f.file.path)),
                        subtitle: f.file.path.clone(),
                        badge: bytes(f.file.byte_len),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        View::Chat => Vec::new(),
    }
}

fn view_loadable(state: &State, view: View) -> (LoadStatus, Option<String>, bool) {
    macro_rules! get {
        ($field:ident) => {
            (
                state.$field.status,
                state.$field.error.clone(),
                state.$field.off,
            )
        };
    }
    match view {
        View::Feed => get!(feed),
        View::Goals => get!(goals),
        View::Ideas => get!(ideas),
        View::Tasks => get!(tasks),
        View::Mail => get!(mail),
        View::Files => get!(files),
        View::Chat => (LoadStatus::Ready, None, false),
    }
}

pub fn render_panel_list(
    frame: &mut Frame,
    area: Rect,
    state: &State,
    hits: &mut Vec<HitArea>,
    tick: u64,
) {
    let p = state.theme_mode.palette();
    let view = state.view;
    hits.push(HitArea::new(area, MouseAction::Region(ScrollRegion::List)));
    let inner = Rect {
        x: area.x + 2,
        width: area.width.saturating_sub(4),
        ..area
    };
    let hint = VIEWS
        .iter()
        .find(|(v, ..)| *v == view)
        .map(|(_, _, _, h)| *h)
        .unwrap_or("");
    let mut lines: Vec<Line> = vec![
        Line::from(vec![
            Span::styled(view.label(), bold(p.text)),
            Span::styled(format!("  {hint}"), style(p.text_faint)),
        ]),
        Line::raw(""),
    ];
    let (status, error, off) = view_loadable(state, view);
    let rows = panel_rows(state, view);
    if status == LoadStatus::Loading && rows.is_empty() {
        lines.push(Line::styled(
            format!("{} loading…", spinner(tick)),
            style(p.text_muted),
        ));
    } else if status == LoadStatus::Error && rows.is_empty() {
        let text = if off {
            format!("{} isn't enabled on this account.", view.label())
        } else {
            error.unwrap_or_else(|| "Couldn't load this.".into())
        };
        for line in wrap_text(&text, inner.width as usize) {
            lines.push(Line::styled(line, style(p.red)));
        }
        lines.push(Line::styled("Press r to retry.", style(p.text_faint)));
    } else if rows.is_empty() && status == LoadStatus::Ready {
        lines.push(Line::styled("Nothing here yet.", style(p.text_faint)));
    }
    let selected = state.selected_index(view).min(rows.len().saturating_sub(1));
    let width = inner.width as usize;
    let header_lines = lines.len();
    for (i, row) in rows.iter().enumerate() {
        let on = i == selected && state.focus == Focus::List;
        let bg = if on { p.selection } else { p.bg };
        let badge = truncate(&row.badge, 18);
        let title_w = width.saturating_sub(display_width(&badge) + 4);
        lines.push(
            Line::from(vec![
                Span::styled(
                    if on { "▎ " } else { "  " },
                    Style::default().fg(p.meta_blue).bg(bg),
                ),
                Span::styled(
                    pad_end(&truncate(&row.title, title_w), title_w),
                    Style::default()
                        .fg(if on { p.white } else { p.text })
                        .bg(bg),
                ),
                Span::styled(badge, Style::default().fg(p.text_faint).bg(bg)),
            ])
            .style(Style::default().bg(bg)),
        );
        if !row.subtitle.is_empty() {
            lines.push(Line::styled(
                format!("    {}", truncate(&row.subtitle, width.saturating_sub(4))),
                Style::default().fg(p.text_muted).bg(bg),
            ));
        }
    }
    // Mail split: thread messages on the right half when wide enough.
    let (list_area, thread_area) =
        if view == View::Mail && state.mail_thread_id.is_some() && inner.width >= 72 {
            let half = inner.width / 2;
            (
                Rect {
                    width: half,
                    ..inner
                },
                Some(Rect {
                    x: inner.x + half + 1,
                    width: inner.width - half - 1,
                    ..inner
                }),
            )
        } else {
            (inner, None)
        };
    let visible = list_area.height as usize;
    let selected_line = header_lines + selected * 2;
    let offset = if selected_line >= visible && visible > 0 {
        selected_line + 2 - visible
    } else {
        state
            .list_scroll
            .min(lines.len().saturating_sub(visible.min(lines.len())))
    };
    // Mouse rows (approximate: each item is title + optional subtitle).
    let mut line_idx = header_lines;
    for (i, row) in rows.iter().enumerate() {
        let height = if row.subtitle.is_empty() { 1 } else { 2 };
        if line_idx >= offset && line_idx < offset + visible {
            hits.push(HitArea::new(
                Rect {
                    x: list_area.x,
                    y: list_area.y + (line_idx - offset) as u16,
                    width: list_area.width,
                    height: height as u16,
                },
                MouseAction::ListItem(i),
            ));
        }
        line_idx += height;
    }
    frame.render_widget(Paragraph::new(lines).scroll((offset as u16, 0)), list_area);
    if let Some(thread_area) = thread_area {
        render_mail_thread(frame, thread_area, state);
    } else if view == View::Mail && state.mail_thread_id.is_some() {
        // Narrow: thread replaces the list until Esc.
        render_mail_thread(frame, inner, state);
    }
}

fn render_mail_thread(frame: &mut Frame, area: Rect, state: &State) {
    let p = state.theme_mode.palette();
    frame.render_widget(Block::default().style(Style::default().bg(p.bg)), area);
    let mut lines: Vec<Line> = Vec::new();
    match state.mail_thread.status {
        LoadStatus::Loading => lines.push(Line::styled("loading…", style(p.text_muted))),
        LoadStatus::Error => lines.push(Line::styled(
            state.mail_thread.error.clone().unwrap_or_default(),
            style(p.red),
        )),
        _ => {
            if let Some(messages) = &state.mail_thread.data {
                for message in messages {
                    lines.push(Line::from(vec![
                        Span::styled(message.from.clone().unwrap_or_default(), bold(p.text_soft)),
                        Span::styled(
                            format!(" · {}", message.date.clone().unwrap_or_default()),
                            style(p.text_faint),
                        ),
                    ]));
                    for line in
                        wrap_text(message.text.as_deref().unwrap_or(""), area.width as usize)
                    {
                        lines.push(Line::styled(line, style(p.text)));
                    }
                    lines.push(Line::styled("---", style(p.divider)));
                }
            }
        }
    }
    frame.render_widget(Paragraph::new(lines), area);
}

pub fn render_right_panel(
    frame: &mut Frame,
    area: Rect,
    state: &State,
    hits: &mut Vec<HitArea>,
    _tick: u64,
) {
    let p = state.theme_mode.palette();
    let block = Block::default()
        .borders(Borders::LEFT)
        .border_style(style(p.divider))
        .style(Style::default().bg(p.surface));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    hits.push(HitArea::new(
        area,
        MouseAction::Region(ScrollRegion::RightPanel),
    ));
    let inner = Rect {
        x: inner.x + 1,
        width: inner.width.saturating_sub(2),
        ..inner
    };
    let section = state.right_panel_section;
    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::raw(""));
    let title_y = inner.y + 1;
    hits.push(HitArea::new(
        Rect {
            x: inner.x
                + inner
                    .width
                    .saturating_sub(display_width(web::CLOSE_PANEL) as u16),
            y: title_y,
            width: display_width(web::CLOSE_PANEL) as u16,
            height: 1,
        },
        MouseAction::CloseRightPanel,
    ));
    lines.push(Line::from(vec![
        Span::styled(section.label(), bold(p.text_soft)),
        Span::raw(
            " ".repeat(
                (inner.width as usize).saturating_sub(
                    display_width(section.label()) + display_width(web::CLOSE_PANEL),
                ),
            ),
        ),
        Span::styled(web::CLOSE_PANEL, style(p.link)),
    ]));
    lines.push(Line::raw(""));
    for (i, candidate) in PanelSection::ALL.iter().enumerate() {
        let on = *candidate == section;
        hits.push(HitArea::new(
            Rect {
                x: inner.x,
                y: inner.y + 3 + i as u16,
                width: inner.width,
                height: 1,
            },
            MouseAction::RightSection(*candidate),
        ));
        lines.push(Line::styled(
            format!("{} {}", if on { "▎" } else { " " }, candidate.label()),
            style(if on { p.white } else { p.text_muted }),
        ));
    }
    lines.push(Line::raw(""));
    let content_start = lines.len();
    let mut content: Vec<(Line<'static>, Option<MouseAction>)> = Vec::new();
    match section {
        PanelSection::Atividade => activity_rows(&mut content, state, inner.width as usize),
        PanelSection::Trace => trace_rows(&mut content, state, inner.width as usize),
        PanelSection::Aprovacoes => approval_rows(&mut content, state, inner.width as usize),
        PanelSection::Identidade => {
            let name = state
                .identity
                .get("name")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("Muse");
            content.push(row(Line::styled(
                truncate(name, inner.width as usize),
                style(p.text_soft),
            )));
            content.push(row(Line::styled(
                if state.vm_id.is_empty() {
                    "device-local".to_string()
                } else {
                    format!("device-local · {}", truncate(&state.vm_id, 12))
                },
                style(p.text_faint),
            )));
        }
        PanelSection::Tarefas => {
            if let Some(data) = &state.tasks.data {
                for task in &data.tasks {
                    content.push(row(Line::styled(
                        truncate(
                            if task.title.is_empty() {
                                &task.id
                            } else {
                                &task.title
                            },
                            inner.width as usize,
                        ),
                        style(p.text_soft),
                    )));
                    content.push(row(Line::styled(
                        truncate(task.schedule.as_deref().unwrap_or(""), inner.width as usize),
                        style(p.text_faint),
                    )));
                }
            }
            if content.is_empty() {
                content.push(row(Line::styled("Nenhuma tarefa", style(p.text_faint))));
            }
        }
        PanelSection::Configuracoes => settings_rows(&mut content, state, inner.width as usize),
    }
    let footer = [
        (web::DOWNLOAD_APP, MouseAction::DownloadApp),
        (web::BACK_TO_CONVERSATION, MouseAction::BackToConversation),
        (web::AVATAR_OPTIONS, MouseAction::AvatarOptions),
    ];
    let footer_height = footer.len() + 1;
    let visible = (inner.height as usize).saturating_sub(content_start + footer_height);
    let offset = state
        .list_scroll
        .min(content.len().saturating_sub(visible.min(content.len())));
    for (i, (line, action)) in content.into_iter().enumerate() {
        if i < offset || i >= offset + visible {
            continue;
        }
        if let Some(action) = action {
            let y = inner.y + (content_start + i - offset) as u16;
            if let MouseAction::ApprovalApprove(id) = &action {
                let approve_w = (display_width(web::APPROVE) + 1) as u16;
                hits.push(HitArea::new(
                    Rect {
                        x: inner.x,
                        y,
                        width: approve_w,
                        height: 1,
                    },
                    action.clone(),
                ));
                hits.push(HitArea::new(
                    Rect {
                        x: inner.x + approve_w,
                        y,
                        width: display_width(web::DENY) as u16,
                        height: 1,
                    },
                    MouseAction::ApprovalDeny(id.clone()),
                ));
            } else {
                hits.push(HitArea::new(
                    Rect {
                        x: inner.x,
                        y,
                        width: inner.width,
                        height: 1,
                    },
                    action,
                ));
            }
        }
        lines.push(line);
    }
    while lines.len() < (inner.height as usize).saturating_sub(footer_height) {
        lines.push(Line::raw(""));
    }
    lines.push(Line::raw(""));
    for (label, action) in footer {
        hits.push(HitArea::new(
            Rect {
                x: inner.x,
                y: inner.y + lines.len() as u16,
                width: inner.width,
                height: 1,
            },
            action,
        ));
        lines.push(Line::styled(label, style(p.link)));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn activity_rows(content: &mut Vec<Row>, state: &State, width: usize) {
    let p = state.theme_mode.palette();
    content.push(row(Line::styled(
        format!("{} eventos", state.events.len()),
        style(p.text_faint),
    )));
    let mut kinds: Vec<String> = state.events.iter().map(|e| e.kind.clone()).collect();
    kinds.sort();
    kinds.dedup();
    if !kinds.is_empty() {
        content.push((
            Line::styled(
                format!(
                    "{} Todos",
                    if state.event_filter.is_empty() {
                        "•"
                    } else {
                        " "
                    }
                ),
                style(if state.event_filter.is_empty() {
                    p.white
                } else {
                    p.text_muted
                }),
            ),
            Some(MouseAction::EventFilter(String::new())),
        ));
        for kind in kinds {
            let on = state.event_filter == kind;
            content.push((
                Line::styled(
                    truncate(&format!("{} {kind}", if on { "•" } else { " " }), width),
                    style(if on { p.white } else { p.text_muted }),
                ),
                Some(MouseAction::EventFilter(kind)),
            ));
        }
    }
    let mut events: Vec<_> = state
        .events
        .iter()
        .filter(|e| state.event_filter.is_empty() || e.kind == state.event_filter)
        .collect();
    events.sort_by_key(|e| e.seq);
    for event in events {
        let time = event_time(event.ts);
        content.push((
            Line::from(vec![
                Span::styled(format!("#{:<5}", event.seq), style(p.text_muted)),
                Span::styled(
                    if time.is_empty() {
                        String::new()
                    } else {
                        format!("{time} ")
                    },
                    style(p.text_faint),
                ),
                Span::styled(format!("{} ", event.kind), style(p.link)),
                Span::styled("Replay", style(p.link)),
            ]),
            Some(MouseAction::EventReplay(event.seq)),
        ));
    }
    if state.events.is_empty() {
        content.push(row(Line::styled("Nenhum evento", style(p.text_faint))));
    }
}

fn trace_rows(content: &mut Vec<Row>, state: &State, width: usize) {
    let p = state.theme_mode.palette();
    if state.trace_rows.is_empty() {
        content.push(row(Line::styled(
            "Trace desligado. Use: muse-cli-bridge trace on",
            style(p.text_faint),
        )));
        return;
    }
    content.push(row(Line::styled(
        format!(
            "{} eventos ao vivo · {}",
            state.trace_rows.len(),
            state
                .trace_rows
                .last()
                .map(|r| r.source.as_str())
                .unwrap_or("")
        ),
        style(p.text_faint),
    )));
    for trace in state
        .trace_rows
        .iter()
        .rev()
        .take(80)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        let device = trace.source == "device";
        content.push(row(Line::styled(
            truncate(
                &format!("{} {}", if device { "⚙" } else { "◆" }, trace.event),
                width,
            ),
            style(if device { p.meta_blue } else { p.green }),
        )));
        if !trace.detail.is_empty() {
            for line in wrap_text(&trace.detail, width) {
                content.push(row(Line::styled(line, style(p.text_soft))));
            }
        }
        content.push(row(Line::raw("")));
    }
}

fn approval_rows(content: &mut Vec<Row>, state: &State, width: usize) {
    let p = state.theme_mode.palette();
    let auto = state.approval_mode == crate::protocol::ApprovalMode::Auto;
    content.push(row(Line::styled(
        if auto {
            "Modo automático · sem aprovações".to_string()
        } else {
            format!("Aprovações · {}", state.approval_mode.as_str())
        },
        style(if auto { p.yellow } else { p.text_faint }),
    )));
    content.push(row(Line::styled(
        if state.approval_panel_focus {
            "▸ ↑↓ escolhe · ↵/a aprova · d nega"
        } else {
            "  Ctrl+D: focar aprovações"
        },
        style(if state.approval_panel_focus {
            p.green
        } else {
            p.text_faint
        }),
    )));
    if state.device_approvals.is_empty() {
        content.push(row(Line::styled(
            "Nenhuma aprovação pendente",
            style(p.text_faint),
        )));
        return;
    }
    for (i, approval) in state.device_approvals.iter().enumerate() {
        let on = state.approval_panel_focus && i == state.approval_selected;
        let detail = safe_detail(&approval.detail, 4000);
        for line in wrap_text(&detail, width.max(8)).into_iter().take(3) {
            content.push((
                Line::styled(line, style(if on { p.white } else { p.text_soft })),
                Some(MouseAction::ApprovalSelect(i)),
            ));
        }
        content.push((
            Line::styled(
                truncate(
                    &format!(
                        "{}{} · {}",
                        if on { "▸ " } else { "  " },
                        approval.action,
                        approval.approval_id
                    ),
                    width,
                ),
                style(if on { p.green } else { p.text_faint }),
            ),
            Some(MouseAction::ApprovalSelect(i)),
        ));
        // Aprovar / Negar on one row; render_right_panel splits the hit
        // area so each word is its own button.
        content.push((
            Line::from(vec![
                Span::styled(format!("{} ", web::APPROVE), style(p.green)),
                Span::styled(web::DENY, style(p.red)),
            ]),
            Some(MouseAction::ApprovalApprove(approval.approval_id.clone())),
        ));
        content.push(row(Line::raw("")));
    }
}

fn settings_rows(content: &mut Vec<Row>, state: &State, width: usize) {
    let p = state.theme_mode.palette();
    let task_count = if state.tasks.status == LoadStatus::Ready {
        state.tasks.data.as_ref().map(|d| d.tasks.len())
    } else {
        None
    };
    content.push(row(Line::styled(
        tasks_scheduled_label(task_count),
        style(p.text_soft),
    )));
    content.push(row(Line::styled(
        heartbeat_label(state.heartbeat.as_deref()),
        style(p.text_muted),
    )));
    content.push((
        Line::styled(web::VIEW_ALL_TASKS, style(p.link)),
        Some(MouseAction::ViewAllTasks),
    ));
    content.push(row(Line::raw("")));
    content.push(row(Line::styled(web::WORKSPACE_PATHS, style(p.text_soft))));
    if state.workspaces.is_empty() {
        content.push(row(Line::styled("(nenhum)", style(p.text_faint))));
    } else {
        for root in &state.workspaces {
            let label = truncate(root, width.saturating_sub(10));
            content.push((
                Line::from(vec![
                    Span::styled(
                        pad_end(&label, width.saturating_sub(8)),
                        style(p.text_faint),
                    ),
                    Span::styled(web::REMOVE_WORKSPACE, style(p.red)),
                ]),
                Some(MouseAction::RemoveWorkspace(root.clone())),
            ));
        }
    }
    content.push((
        Line::styled(format!("＋ {}", web::ADD_WORKSPACE), style(p.link)),
        Some(MouseAction::AddWorkspace),
    ));
    content.push(row(Line::raw("")));
    for line in wrap_text(
        &format!(
            "{}: {}",
            web::TOGGLE_APPROVAL_MODE,
            state.approval_mode.as_str()
        ),
        width,
    ) {
        content.push((
            Line::styled(line, style(p.link)),
            Some(MouseAction::ToggleApprovalMode),
        ));
    }
}
