//! Modal overlays: palette, go-anywhere, help, prompt, JSON params,
//! confirm, approval, detail, path/workspace inputs, sign-in, toasts.

use crate::app::{HitArea, MouseAction};
use crate::format::*;
use crate::labels::{filter_go_items, go_items, web, HELP_GROUPS};
use crate::methods::{filter_methods, METHODS};
use crate::store::*;
use crate::theme::Palette;
use crate::ui::{bold, centered, style, wrap_text};
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};
use ratatui::Frame;

pub fn render_toasts(frame: &mut Frame, area: Rect, state: &State) {
    let p = state.theme_mode.palette();
    for (i, toast) in state.toasts.iter().rev().take(4).enumerate() {
        let color = match toast.level {
            ToastLevel::Info => p.link,
            ToastLevel::Success => p.green,
            ToastLevel::Error => p.red,
        };
        let width = (display_width(&toast.text) as u16 + 4)
            .min(62)
            .min(area.width);
        let rect = Rect {
            x: area.x + area.width.saturating_sub(width + 1),
            y: area.y + area.height.saturating_sub(2 + i as u16),
            width,
            height: 1,
        };
        frame.render_widget(Clear, rect);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("▎ ", Style::default().fg(color).bg(p.raised)),
                Span::styled(
                    truncate(&toast.text, width.saturating_sub(4) as usize),
                    Style::default().fg(p.text).bg(p.raised),
                ),
            ])),
            rect,
        );
    }
}

fn modal(
    frame: &mut Frame,
    area: Rect,
    p: Palette,
    width: u16,
    height: u16,
    border: ratatui::style::Color,
    title: Option<&str>,
) -> Rect {
    let rect = centered(
        area,
        width.min(area.width.saturating_sub(4).max(24)),
        height,
    );
    frame.render_widget(Clear, rect);
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(style(border))
        .style(Style::default().bg(p.card));
    if let Some(title) = title {
        block = block.title(format!(" {title} "));
    }
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    Rect {
        x: inner.x + 1,
        width: inner.width.saturating_sub(2),
        ..inner
    }
}

pub fn render_overlay(frame: &mut Frame, area: Rect, state: &State, hits: &mut Vec<HitArea>) {
    let p = state.theme_mode.palette();
    let Some(overlay) = &state.overlay else {
        return;
    };
    match overlay {
        Overlay::Palette { query, index } => palette(frame, area, state, hits, query, *index),
        Overlay::Go { query, index } => go(frame, area, state, hits, query, *index),
        Overlay::Help => help(frame, area, state),
        Overlay::Approve {
            action,
            label,
            detail,
            ..
        } => {
            let inner = modal(frame, area, p, 64, 8, p.yellow, Some("Aprovações"));
            let lines = vec![
                Line::raw(""),
                Line::styled(
                    label.clone().unwrap_or_else(|| action.clone()),
                    style(p.text_soft),
                ),
                Line::styled(detail.clone(), style(p.text_faint)),
                Line::raw(""),
            ];
            frame.render_widget(Paragraph::new(lines), inner);
            let y = inner.y + 4;
            let approve = format!(" ↵ {} ", web::APPROVE);
            let deny = format!(" esc {} ", web::DENY);
            hits.push(HitArea::new(
                Rect {
                    x: inner.x,
                    y,
                    width: display_width(&approve) as u16,
                    height: 1,
                },
                MouseAction::OverlayApprove,
            ));
            hits.push(HitArea::new(
                Rect {
                    x: inner.x + display_width(&approve) as u16 + 2,
                    y,
                    width: display_width(&deny) as u16,
                    height: 1,
                },
                MouseAction::OverlayDeny,
            ));
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(approve, Style::default().fg(p.white).bg(p.green)),
                    Span::raw("  "),
                    Span::styled(deny, Style::default().fg(p.text).bg(p.raised)),
                ])),
                Rect {
                    x: inner.x,
                    y,
                    width: inner.width,
                    height: 1,
                },
            );
        }
        Overlay::Confirm {
            title,
            body,
            confirm,
            danger,
            ..
        } => {
            let body_lines = wrap_text(body, 58);
            let height = body_lines.len() as u16 + 6;
            let inner = modal(
                frame,
                area,
                p,
                64,
                height,
                if *danger { p.red } else { p.meta_blue },
                Some(title),
            );
            let mut lines = vec![Line::raw("")];
            for line in &body_lines {
                lines.push(Line::styled(line.clone(), style(p.text_soft)));
            }
            lines.push(Line::raw(""));
            frame.render_widget(Paragraph::new(lines), inner);
            let y = inner.y + body_lines.len() as u16 + 2;
            let yes = format!(" ↵ {confirm} ");
            let no = " esc Cancel ".to_string();
            hits.push(HitArea::new(
                Rect {
                    x: inner.x,
                    y,
                    width: display_width(&yes) as u16,
                    height: 1,
                },
                MouseAction::ConfirmYes,
            ));
            hits.push(HitArea::new(
                Rect {
                    x: inner.x + display_width(&yes) as u16 + 2,
                    y,
                    width: display_width(&no) as u16,
                    height: 1,
                },
                MouseAction::ConfirmNo,
            ));
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(
                        yes,
                        Style::default()
                            .fg(p.white)
                            .bg(if *danger { p.red } else { p.meta_blue }),
                    ),
                    Span::raw("  "),
                    Span::styled(no, Style::default().fg(p.text).bg(p.raised)),
                ])),
                Rect {
                    x: inner.x,
                    y,
                    width: inner.width,
                    height: 1,
                },
            );
        }
        Overlay::SignIn { detail } => {
            let inner = modal(frame, area, p, 72, 10, p.meta_blue, None);
            let mut lines = vec![
                Line::styled("Let's get you signed in", bold(p.white)),
                Line::raw(""),
            ];
            for line in wrap_text(
                "Log in at muse.ai in Chrome, Brave, Arc or Edge, then press L. muse-cli copies that login to this computer; your password never leaves the browser.",
                inner.width as usize,
            ) {
                lines.push(Line::styled(line, style(p.text_soft)));
            }
            if !detail.is_empty() {
                lines.push(Line::raw(""));
                for line in wrap_text(detail, inner.width as usize) {
                    lines.push(Line::styled(line, style(p.text_muted)));
                }
            }
            let body_height = lines.len() as u16;
            frame.render_widget(Paragraph::new(lines), inner);
            let y = inner.y + body_height + 1;
            let sign_in = format!(" L {} ", web::CONNECT);
            hits.push(HitArea::new(
                Rect {
                    x: inner.x,
                    y,
                    width: display_width(&sign_in) as u16,
                    height: 1,
                },
                MouseAction::SignIn,
            ));
            hits.push(HitArea::new(
                Rect {
                    x: inner.x + display_width(&sign_in) as u16 + 2,
                    y,
                    width: 9,
                    height: 1,
                },
                MouseAction::CloseOverlay,
            ));
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(sign_in, Style::default().fg(p.white).bg(p.meta_blue)),
                    Span::raw("  "),
                    Span::styled(" esc Fechar ", Style::default().fg(p.text).bg(p.raised)),
                ])),
                Rect {
                    x: inner.x,
                    y,
                    width: inner.width,
                    height: 1,
                },
            );
        }
        Overlay::Prompt {
            title,
            placeholder,
            input,
            ..
        } => {
            input_modal(
                frame,
                area,
                state,
                title,
                placeholder,
                input,
                "↵ confirm · esc cancel",
            );
        }
        Overlay::Path {
            title,
            placeholder,
            input,
        } => {
            input_modal(
                frame,
                area,
                state,
                title,
                placeholder,
                input,
                "↵ attach · esc cancel",
            );
        }
        Overlay::Workspace { input, error } => {
            let inner = modal(frame, area, p, 64, 7, p.meta_blue, Some(web::ADD_WORKSPACE));
            let mut lines = vec![
                Line::styled(web::WORKSPACE_PLACEHOLDER, style(p.text_faint)),
                Line::from(vec![
                    Span::styled("❯ ", style(p.meta_blue)),
                    Span::styled(input.clone(), style(p.white)),
                ]),
            ];
            if let Some(error) = error {
                lines.push(Line::styled(error.clone(), style(p.red)));
            }
            lines.push(Line::styled("↵ add · esc cancel", style(p.text_faint)));
            frame.render_widget(Paragraph::new(lines), inner);
            frame.set_cursor_position((inner.x + 2 + display_width(input) as u16, inner.y + 1));
        }
        Overlay::Json {
            method,
            fields,
            input,
        } => {
            let title = format!("{method} params");
            let placeholder = format!(
                "{{\"{}\": ...}}",
                fields.first().cloned().unwrap_or_else(|| "key".into())
            );
            let inner = modal(frame, area, p, 72, 7, p.meta_blue, Some(&title));
            let lines = vec![
                Line::styled(
                    format!("Required: {}", fields.join(", ")),
                    style(p.text_muted),
                ),
                Line::from(vec![
                    Span::styled("❯ ", style(p.meta_blue)),
                    if input.is_empty() {
                        Span::styled(placeholder, style(p.text_faint))
                    } else {
                        Span::styled(input.clone(), style(p.white))
                    },
                ]),
                Line::styled("↵ bridge.call · esc cancel", style(p.text_faint)),
            ];
            frame.render_widget(Paragraph::new(lines), inner);
            frame.set_cursor_position((inner.x + 2 + display_width(input) as u16, inner.y + 1));
        }
        Overlay::Detail {
            title,
            subtitle,
            body,
            loading,
        } => {
            let height = (area.height * 2 / 3).clamp(8, 30);
            let inner = modal(frame, area, p, 84, height, p.meta_blue, Some(title));
            let mut lines = Vec::new();
            if let Some(subtitle) = subtitle {
                lines.push(Line::styled(subtitle.clone(), style(p.text_muted)));
                lines.push(Line::raw(""));
            }
            if *loading {
                lines.push(Line::styled("loading…", style(p.text_muted)));
            } else {
                for line in wrap_text(body, inner.width as usize) {
                    lines.push(Line::styled(line, style(p.text)));
                }
            }
            frame.render_widget(Paragraph::new(lines), inner);
        }
    }
}

fn input_modal(
    frame: &mut Frame,
    area: Rect,
    state: &State,
    title: &str,
    placeholder: &str,
    input: &str,
    hint: &str,
) {
    let p = state.theme_mode.palette();
    let inner = modal(frame, area, p, 64, 6, p.meta_blue, Some(title));
    let lines = vec![
        Line::from(vec![
            Span::styled("❯ ", style(p.meta_blue)),
            if input.is_empty() {
                Span::styled(placeholder.to_string(), style(p.text_faint))
            } else {
                Span::styled(input.to_string(), style(p.white))
            },
        ]),
        Line::raw(""),
        Line::styled(hint.to_string(), style(p.text_faint)),
    ];
    frame.render_widget(Paragraph::new(lines), inner);
    frame.set_cursor_position((inner.x + 2 + display_width(input) as u16, inner.y));
}

fn palette(
    frame: &mut Frame,
    area: Rect,
    state: &State,
    hits: &mut Vec<HitArea>,
    query: &str,
    index: usize,
) {
    let p = state.theme_mode.palette();
    let list = filter_methods(&METHODS, query);
    let sel = index.min(list.len().saturating_sub(1));
    let max = ((area.height as usize).saturating_sub(10)).clamp(5, 14);
    let height = (max + 7) as u16;
    let inner = modal(frame, area, p, 72, height, p.meta_blue, None);
    let mut lines = vec![
        Line::styled(" Go anywhere ", bold(p.text_soft)),
        Line::raw(""),
        Line::from(vec![
            Span::styled("❯ ", style(p.meta_blue)),
            if query.is_empty() {
                Span::styled(
                    "Search the 42 commands + raw + workflow",
                    style(p.text_faint),
                )
            } else {
                Span::styled(query.to_string(), style(p.white))
            },
        ]),
        Line::raw(""),
    ];
    let start = sel
        .saturating_sub(max / 2)
        .min(list.len().saturating_sub(max));
    if list.is_empty() {
        lines.push(Line::styled(
            "Nothing matches. Try another word.",
            style(p.text_muted),
        ));
    }
    for (i, method) in list.iter().enumerate().skip(start).take(max) {
        let on = i == sel;
        hits.push(HitArea::new(
            Rect {
                x: inner.x,
                y: inner.y + 4 + (i - start) as u16,
                width: inner.width,
                height: 1,
            },
            MouseAction::PaletteItem(i),
        ));
        lines.push(
            Line::from(vec![
                Span::styled(if on { "▎" } else { " " }, style(p.meta_blue)),
                Span::styled(
                    format!(" {method}"),
                    style(if on { p.white } else { p.text }),
                ),
            ])
            .style(Style::default().bg(if on { p.selection } else { p.card })),
        );
    }
    lines.push(Line::raw(""));
    lines.push(Line::styled(
        "↑↓ move   ↵ bridge.call   esc clear/close",
        style(p.text_faint),
    ));
    frame.render_widget(Paragraph::new(lines), inner);
    frame.set_cursor_position((inner.x + 2 + display_width(query) as u16, inner.y + 2));
}

fn go(
    frame: &mut Frame,
    area: Rect,
    state: &State,
    hits: &mut Vec<HitArea>,
    query: &str,
    index: usize,
) {
    let p = state.theme_mode.palette();
    let items = filter_go_items(go_items(state), query);
    let sel = index.min(items.len().saturating_sub(1));
    let max = ((area.height as usize).saturating_sub(10)).clamp(5, 14);
    let height = (max + 7) as u16;
    let inner = modal(frame, area, p, 72, height, p.meta_blue, None);
    let mut lines = vec![
        Line::styled(" Go anywhere ", bold(p.text_soft)),
        Line::raw(""),
        Line::from(vec![
            Span::styled("❯ ", style(p.meta_blue)),
            if query.is_empty() {
                Span::styled("Chats, views and actions", style(p.text_faint))
            } else {
                Span::styled(query.to_string(), style(p.white))
            },
        ]),
        Line::raw(""),
    ];
    let start = sel
        .saturating_sub(max / 2)
        .min(items.len().saturating_sub(max));
    if items.is_empty() {
        lines.push(Line::styled(
            "Nothing matches. Try another word.",
            style(p.text_muted),
        ));
    }
    let mut last_group = "";
    let mut drawn = 0usize;
    for (i, item) in items.iter().enumerate().skip(start) {
        if drawn >= max {
            break;
        }
        if item.group != last_group && query.is_empty() {
            lines.push(Line::styled(item.group, style(p.text_faint)));
            drawn += 1;
            last_group = item.group;
            if drawn >= max {
                break;
            }
        }
        let on = i == sel;
        hits.push(HitArea::new(
            Rect {
                x: inner.x,
                y: inner.y + 4 + drawn as u16,
                width: inner.width,
                height: 1,
            },
            MouseAction::GoItem(i),
        ));
        let label = truncate(&item.label, (inner.width as usize).saturating_sub(24));
        lines.push(
            Line::from(vec![
                Span::styled(if on { "▎" } else { " " }, style(p.meta_blue)),
                Span::styled(
                    format!(
                        " {}",
                        pad_end(&label, (inner.width as usize).saturating_sub(22))
                    ),
                    style(if on { p.white } else { p.text }),
                ),
                Span::styled(truncate(&item.hint, 20), style(p.text_faint)),
            ])
            .style(Style::default().bg(if on { p.selection } else { p.card })),
        );
        drawn += 1;
    }
    lines.push(Line::raw(""));
    lines.push(Line::styled(
        "↑↓ move   ↵ go   esc clear/close",
        style(p.text_faint),
    ));
    frame.render_widget(Paragraph::new(lines), inner);
    frame.set_cursor_position((inner.x + 2 + display_width(query) as u16, inner.y + 2));
}

fn help(frame: &mut Frame, area: Rect, state: &State) {
    let p = state.theme_mode.palette();
    let height = (area.height * 3 / 4).clamp(12, 40);
    let inner = modal(
        frame,
        area,
        p,
        76,
        height,
        p.meta_blue,
        Some("Keys and commands"),
    );
    let mut lines = Vec::new();
    for (group, rows) in HELP_GROUPS {
        lines.push(Line::styled(group, bold(p.text_soft)));
        for (key, label) in rows {
            lines.push(Line::from(vec![
                Span::styled(format!("  {}", pad_end(key, 24)), style(p.link)),
                Span::styled(label.to_string(), style(p.text_muted)),
            ]));
        }
        lines.push(Line::raw(""));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}
