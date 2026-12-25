//! Markdown rendering for assistant transcript text.
//!
//! The Bun TUI renders assistant messages through OpenTUI's markdown
//! conceal component (`components/Transcript.tsx`): markers are hidden
//! and headings/bold/code/links/lists/tables get real styling. The Rust
//! port originally wrapped the raw text, so `**bold**`, `# heading` and
//! `[label](url)` showed literally. This module is the conceal renderer:
//! block structure (headings, fences, quotes, lists, rules, tables) plus
//! inline spans (bold/italic/code/strike/links/images/autolinks), wrapped
//! to the transcript width with styles preserved across line breaks.
//! Unmatched markers stay literal, so a streaming draft mid-token never
//! loses text.

use crate::format::{display_width, host, truncate};
use crate::theme::Palette;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

fn base(p: Palette) -> Style {
    Style::default().fg(p.text)
}

/// Render markdown `text` to styled lines wrapped at `width` cells.
pub fn markdown_lines(text: &str, width: usize, p: Palette) -> Vec<Line<'static>> {
    let width = width.max(8);
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut fence: Option<String> = None;
    let mut table: Vec<String> = Vec::new();
    fn flush_table(
        table: &mut Vec<String>,
        out: &mut Vec<Line<'static>>,
        width: usize,
        p: Palette,
    ) {
        if !table.is_empty() {
            out.extend(table_lines(table, width, p));
            table.clear();
        }
    }
    for raw in text.split('\n') {
        let line = raw.trim_end_matches('\r');
        if fence.is_some() {
            if line.trim_start().starts_with("```") {
                out.push(Line::styled("└─", Style::default().fg(p.divider)));
                fence = None;
            } else {
                for chunk in hard_wrap(line, width.saturating_sub(2).max(4)) {
                    out.push(Line::from(vec![
                        Span::styled("│ ", Style::default().fg(p.divider)),
                        Span::styled(chunk, Style::default().fg(p.text_soft).bg(p.card)),
                    ]));
                }
            }
            continue;
        }
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("```") {
            flush_table(&mut table, &mut out, width, p);
            let lang = rest.trim();
            out.push(Line::styled(
                if lang.is_empty() {
                    "┌─".to_string()
                } else {
                    format!("┌─ {lang}")
                },
                Style::default().fg(p.text_faint),
            ));
            fence = Some(lang.to_string());
            continue;
        }
        if is_table_row(trimmed) {
            table.push(trimmed.to_string());
            continue;
        }
        flush_table(&mut table, &mut out, width, p);
        if trimmed.is_empty() {
            out.push(Line::raw(""));
            continue;
        }
        if is_rule(trimmed) {
            out.push(Line::styled(
                "─".repeat(width),
                Style::default().fg(p.divider),
            ));
            continue;
        }
        if let Some((level, rest)) = heading(trimmed) {
            let mut style = Style::default()
                .fg(if level == 1 { p.link } else { p.text })
                .add_modifier(Modifier::BOLD);
            if level <= 2 {
                style = style.add_modifier(Modifier::UNDERLINED);
            }
            out.extend(wrap_spans(inline_spans(rest, p, style), width, "", ""));
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix('>') {
            let rest = rest.strip_prefix(' ').unwrap_or(rest);
            let style = Style::default()
                .fg(p.text_muted)
                .add_modifier(Modifier::ITALIC);
            out.extend(wrap_spans(inline_spans(rest, p, style), width, "│ ", "│ "));
            continue;
        }
        if let Some((indent, marker, rest)) = list_item(line) {
            let prefix = format!("{}{} ", " ".repeat(indent), marker);
            let hang = " ".repeat(display_width(&prefix));
            let mut spans = vec![Span::styled(
                prefix,
                Style::default().fg(p.link).add_modifier(Modifier::BOLD),
            )];
            spans.extend(inline_spans(rest, p, base(p)));
            out.extend(wrap_spans(spans, width, "", &hang));
            continue;
        }
        out.extend(wrap_spans(inline_spans(trimmed, p, base(p)), width, "", ""));
    }
    flush_table(&mut table, &mut out, width, p);
    while out.last().is_some_and(|l| line_text(l).is_empty()) {
        out.pop();
    }
    if out.is_empty() {
        out.push(Line::raw(""));
    }
    out
}

/// Plain text of a rendered line (tests, width math).
pub fn line_text(line: &Line) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

fn heading(line: &str) -> Option<(usize, &str)> {
    let level = line.chars().take_while(|c| *c == '#').count();
    if (1..=6).contains(&level) {
        if let Some(rest) = line[level..].strip_prefix(' ') {
            return Some((level, rest.trim_end_matches('#').trim()));
        }
    }
    None
}

fn is_rule(line: &str) -> bool {
    let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
    compact.len() >= 3
        && (compact.chars().all(|c| c == '-')
            || compact.chars().all(|c| c == '*')
            || compact.chars().all(|c| c == '_'))
}

/// `(indent, marker, rest)` for `- item`, `1. item`, `- [x] done`.
fn list_item(line: &str) -> Option<(usize, String, &str)> {
    let indent = line.len() - line.trim_start().len();
    if indent > 8 {
        return None;
    }
    let rest = line.trim_start();
    for bullet in ["- ", "* ", "+ "] {
        if let Some(item) = rest.strip_prefix(bullet) {
            if let Some(done) = item
                .strip_prefix("[x] ")
                .or_else(|| item.strip_prefix("[X] "))
            {
                return Some((indent, "☑".to_string(), done));
            }
            if let Some(todo) = item.strip_prefix("[ ] ") {
                return Some((indent, "☐".to_string(), todo));
            }
            return Some((indent, "•".to_string(), item));
        }
    }
    let digits: usize = rest.chars().take_while(|c| c.is_ascii_digit()).count();
    if (1..=3).contains(&digits) {
        let after = &rest[digits..];
        if let Some(item) = after
            .strip_prefix(". ")
            .or_else(|| after.strip_prefix(") "))
        {
            return Some((indent, format!("{}.", &rest[..digits]), item));
        }
    }
    None
}

fn is_table_row(line: &str) -> bool {
    line.starts_with('|') && line.ends_with('|') && line.matches('|').count() >= 3
}

fn table_cells(row: &str) -> Vec<String> {
    row.trim_matches('|')
        .split('|')
        .map(|c| c.trim().to_string())
        .collect()
}

fn is_table_separator(row: &str) -> bool {
    table_cells(row)
        .iter()
        .all(|c| !c.is_empty() && c.chars().all(|ch| matches!(ch, '-' | ':' | ' ')))
}

fn table_lines(rows: &[String], width: usize, p: Palette) -> Vec<Line<'static>> {
    let parsed: Vec<Vec<String>> = rows.iter().map(|r| table_cells(r)).collect();
    let cols = parsed.iter().map(|r| r.len()).max().unwrap_or(0);
    if cols == 0 {
        return Vec::new();
    }
    let plain: Vec<Vec<String>> = parsed
        .iter()
        .map(|row| {
            (0..cols)
                .map(|i| {
                    row.get(i)
                        .map(|c| {
                            inline_spans(c, p, base(p))
                                .iter()
                                .map(|s| s.content.as_ref())
                                .collect::<String>()
                        })
                        .unwrap_or_default()
                })
                .collect()
        })
        .collect();
    let budget = width.saturating_sub(3 * (cols - 1)).max(cols * 3);
    let mut widths: Vec<usize> = (0..cols)
        .map(|i| {
            plain
                .iter()
                .enumerate()
                .filter(|(idx, _)| !is_table_separator(&rows[*idx]))
                .map(|(_, r)| display_width(&r[i]))
                .max()
                .unwrap_or(1)
                .max(1)
        })
        .collect();
    while widths.iter().sum::<usize>() > budget {
        let Some((i, _)) = widths.iter().enumerate().max_by_key(|(_, w)| **w) else {
            break;
        };
        if widths[i] <= 1 {
            break;
        }
        widths[i] -= 1;
    }
    let mut out = Vec::new();
    for (row_idx, row) in plain.iter().enumerate() {
        if is_table_separator(&rows[row_idx]) {
            out.push(Line::styled(
                widths
                    .iter()
                    .map(|w| "─".repeat(*w))
                    .collect::<Vec<_>>()
                    .join("─┼─"),
                Style::default().fg(p.divider),
            ));
            continue;
        }
        let header = row_idx == 0;
        let mut spans: Vec<Span<'static>> = Vec::new();
        for (i, cell) in row.iter().enumerate() {
            if i > 0 {
                spans.push(Span::styled(" │ ", Style::default().fg(p.divider)));
            }
            let text = truncate(cell, widths[i]);
            let pad = widths[i].saturating_sub(display_width(&text));
            let style = if header {
                Style::default().fg(p.text).add_modifier(Modifier::BOLD)
            } else {
                base(p)
            };
            spans.push(Span::styled(text, style));
            if pad > 0 {
                spans.push(Span::raw(" ".repeat(pad)));
            }
        }
        out.push(Line::from(spans));
    }
    out
}

/// Inline markdown -> styled spans, markers concealed. `style` is the
/// surrounding style bold/italic compose onto.
pub fn inline_spans(text: &str, p: Palette, style: Style) -> Vec<Span<'static>> {
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut buf = String::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0usize;
    macro_rules! flush {
        () => {
            if !buf.is_empty() {
                out.push(Span::styled(std::mem::take(&mut buf), style));
            }
        };
    }
    while i < chars.len() {
        let rest: String = chars[i..].iter().collect();
        if chars[i] == '\\' && i + 1 < chars.len() && chars[i + 1].is_ascii_punctuation() {
            buf.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if chars[i] == '`' {
            let ticks = if rest.starts_with("``") { 2 } else { 1 };
            let marker = "`".repeat(ticks);
            if let Some(end) = rest[ticks..].find(&marker) {
                flush!();
                out.push(Span::styled(
                    rest[ticks..ticks + end].to_string(),
                    Style::default().fg(p.green).bg(p.card),
                ));
                i += ticks + end + ticks;
                continue;
            }
        }
        let image = rest.starts_with("![");
        if image || chars[i] == '[' {
            let start = if image { 2 } else { 1 };
            if let Some(close) = rest[start..].find("](") {
                let label = &rest[start..start + close];
                let after = &rest[start + close + 2..];
                if let Some(paren) = after.find(')') {
                    let url = after[..paren].split_whitespace().next().unwrap_or("");
                    flush!();
                    if image {
                        out.push(Span::styled(
                            format!("▣ {}", if label.is_empty() { "image" } else { label }),
                            Style::default().fg(p.link),
                        ));
                    } else {
                        out.extend(inline_spans(
                            label,
                            p,
                            Style::default()
                                .fg(p.link)
                                .add_modifier(Modifier::UNDERLINED),
                        ));
                        if (url.starts_with("http://") || url.starts_with("https://"))
                            && !label.contains(&host(url))
                        {
                            out.push(Span::styled(
                                format!(" ({})", host(url)),
                                Style::default().fg(p.text_faint),
                            ));
                        }
                    }
                    i += start + close + 2 + paren + 1;
                    continue;
                }
            }
        }
        let mut handled = false;
        for (marker, modifier) in [
            ("**", Modifier::BOLD),
            ("__", Modifier::BOLD),
            ("~~", Modifier::CROSSED_OUT),
        ] {
            if rest.starts_with(marker) {
                if let Some(end) = rest[2..].find(marker) {
                    if end > 0 {
                        flush!();
                        out.extend(inline_spans(
                            &rest[2..2 + end],
                            p,
                            style.add_modifier(modifier),
                        ));
                        i += 2 + end + 2;
                        handled = true;
                    }
                }
                break;
            }
        }
        if handled {
            continue;
        }
        if chars[i] == '*' || chars[i] == '_' {
            let marker = chars[i];
            // Underscore italic only at word edges: snake_case survives.
            let prev_ok = marker == '*' || i == 0 || !chars[i - 1].is_alphanumeric();
            if prev_ok {
                if let Some(end) = chars[i + 1..].iter().position(|c| *c == marker) {
                    let inner: String = chars[i + 1..i + 1 + end].iter().collect();
                    let next_ok = marker == '*'
                        || chars.get(i + 2 + end).is_none_or(|c| !c.is_alphanumeric());
                    if end > 0 && !inner.starts_with(' ') && !inner.ends_with(' ') && next_ok {
                        flush!();
                        out.extend(inline_spans(
                            &inner,
                            p,
                            style.add_modifier(Modifier::ITALIC),
                        ));
                        i += 2 + end;
                        continue;
                    }
                }
            }
        }
        if rest.starts_with("https://") || rest.starts_with("http://") {
            let url_len = rest
                .find(|c: char| c.is_whitespace() || matches!(c, ')' | ']' | '>' | '"'))
                .unwrap_or(rest.len());
            let url = rest[..url_len].trim_end_matches(['.', ',', ';', ':']);
            flush!();
            out.push(Span::styled(
                url.to_string(),
                Style::default()
                    .fg(p.link)
                    .add_modifier(Modifier::UNDERLINED),
            ));
            i += url.chars().count();
            continue;
        }
        buf.push(chars[i]);
        i += 1;
    }
    flush!();
    out
}

/// Word-wrap styled spans at `width`; first line gets `first_prefix`,
/// continuations `hang_prefix` (both counted inside `width`).
fn wrap_spans(
    spans: Vec<Span<'static>>,
    width: usize,
    first_prefix: &str,
    hang_prefix: &str,
) -> Vec<Line<'static>> {
    #[derive(Clone)]
    struct Tok {
        text: String,
        style: Style,
        space: bool,
    }
    let mut toks: Vec<Tok> = Vec::new();
    for span in spans {
        let mut cur = String::new();
        for ch in span.content.chars() {
            if ch == ' ' {
                if !cur.is_empty() {
                    toks.push(Tok {
                        text: std::mem::take(&mut cur),
                        style: span.style,
                        space: false,
                    });
                }
                toks.push(Tok {
                    text: " ".to_string(),
                    style: span.style,
                    space: true,
                });
            } else {
                cur.push(ch);
            }
        }
        if !cur.is_empty() {
            toks.push(Tok {
                text: cur,
                style: span.style,
                space: false,
            });
        }
    }
    fn push_line(lines: &mut Vec<Line<'static>>, cur: &mut Vec<Span<'static>>, prefix: &str) {
        let mut spans = Vec::new();
        if !prefix.is_empty() {
            spans.push(Span::raw(prefix.to_string()));
        }
        spans.append(cur);
        while let Some(last) = spans.last_mut() {
            let trimmed = last.content.trim_end().to_string();
            if trimmed.is_empty() {
                spans.pop();
            } else {
                last.content = trimmed.into();
                break;
            }
        }
        lines.push(Line::from(spans));
    }
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut prefix = first_prefix.to_string();
    let mut cur: Vec<Span<'static>> = Vec::new();
    let mut cur_w = display_width(&prefix);
    for tok in toks {
        let tok_w = display_width(&tok.text);
        if tok.space && cur.is_empty() {
            continue;
        }
        if cur_w + tok_w > width && !cur.is_empty() {
            push_line(&mut lines, &mut cur, &prefix);
            prefix = hang_prefix.to_string();
            cur_w = display_width(&prefix);
            if tok.space {
                continue;
            }
        }
        if tok_w > width.saturating_sub(cur_w) && !tok.space {
            let mut rest = tok.text.as_str();
            loop {
                let room = width.saturating_sub(cur_w).max(1);
                if display_width(rest) <= room {
                    cur.push(Span::styled(rest.to_string(), tok.style));
                    cur_w += display_width(rest);
                    break;
                }
                let (head, tail) = split_at_width(rest, room);
                cur.push(Span::styled(head.to_string(), tok.style));
                push_line(&mut lines, &mut cur, &prefix);
                prefix = hang_prefix.to_string();
                cur_w = display_width(&prefix);
                rest = tail;
            }
            continue;
        }
        cur_w += tok_w;
        cur.push(Span::styled(tok.text, tok.style));
    }
    push_line(&mut lines, &mut cur, &prefix);
    lines
}

fn split_at_width(text: &str, width: usize) -> (&str, &str) {
    let mut w = 0usize;
    for (idx, ch) in text.char_indices() {
        let cw = display_width(&ch.to_string());
        if w + cw > width && idx > 0 {
            return text.split_at(idx);
        }
        w += cw;
    }
    (text, "")
}

fn hard_wrap(text: &str, width: usize) -> Vec<String> {
    if text.is_empty() {
        return vec![String::new()];
    }
    let mut out = Vec::new();
    let mut rest = text;
    loop {
        if display_width(rest) <= width {
            out.push(rest.to_string());
            return out;
        }
        let (head, tail) = split_at_width(rest, width);
        out.push(head.to_string());
        rest = tail;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::ThemeName;

    fn plain(text: &str, width: usize) -> Vec<String> {
        markdown_lines(text, width, ThemeName::Dark.palette())
            .iter()
            .map(line_text)
            .collect()
    }

    #[test]
    fn conceals_inline_markers() {
        let lines = plain(
            "# Título\n\nUm **negrito**, *itálico*, `código` e [link](https://example.com/x).",
            80,
        );
        assert_eq!(lines[0], "Título");
        assert!(lines.iter().any(|l| l.contains("negrito, itálico, código")));
        assert!(lines.iter().any(|l| l.contains("link (example.com)")));
        assert!(!lines.join("\n").contains("**"));
        assert!(!lines.join("\n").contains('`'));
    }

    #[test]
    fn snake_case_and_unmatched_markers_survive() {
        assert_eq!(
            plain("use session_id e **aberto", 80),
            vec!["use session_id e **aberto"]
        );
    }

    #[test]
    fn lists_quote_fence_table_rule() {
        let lines = plain(
            "- um\n- [x] feito\n1. primeiro\n> citação\n---\n```rust\nlet x = **1**;\n```\n| a | b |\n|---|---|\n| 1 | 2 |",
            40,
        );
        let joined = lines.join("\n");
        for expected in [
            "• um",
            "☑ feito",
            "1. primeiro",
            "│ citação",
            "┌─ rust",
            "│ let x = **1**;",
            "a │ b",
            "1 │ 2",
        ] {
            assert!(joined.contains(expected), "missing {expected:?}\n{joined}");
        }
    }

    #[test]
    fn wraps_without_losing_words() {
        let lines = plain("palavra **forte** outra palavra longa demais aqui", 16);
        assert!(lines.iter().all(|l| display_width(l) <= 16), "{lines:?}");
        assert_eq!(
            lines.join(" ").split_whitespace().collect::<Vec<_>>(),
            vec!["palavra", "forte", "outra", "palavra", "longa", "demais", "aqui"]
        );
    }
}
