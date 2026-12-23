//! CJK-aware line wrapping for SMS messages, threads, and dialogs.
//!
//! Adapted from SealCrypt's `chrome::wrap_lines` / `wrap_line_hanging`:
//! breaks smoothly at CJK character boundaries while preserving ASCII words
//! and keeping closing punctuation attached to the preceding character.

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

fn is_cjk_breakable(ch: char) -> bool {
    matches!(
        ch as u32,
        0x2E80..=0x2FFF
            | 0x3000..=0x303F
            | 0x3040..=0x30FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0xFF01..=0xFF60
            | 0xFFE0..=0xFFE6
    )
}

fn is_cjk_closing_punct(ch: char) -> bool {
    matches!(
        ch,
        '，' | '。' | '、' | '；' | '：' | '！' | '？' | '）' | '》' | '」' | '】' | '”' | '’'
    )
}

/// Display width of a single Unicode scalar value in terminal cells.
pub fn char_width(ch: char) -> usize {
    if is_cjk_breakable(ch) {
        2
    } else if ch.is_control() {
        0
    } else {
        Span::raw(ch.to_string()).width()
    }
}

/// Display width of a string in terminal cells.
pub fn display_width(text: &str) -> usize {
    Span::raw(text).width()
}

/// Truncate `text` to at most `max_width` terminal columns, adding `…` when cut.
pub fn truncate_width(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if display_width(text) <= max_width {
        return text.to_owned();
    }
    if max_width == 1 {
        return "…".to_owned();
    }
    let budget = max_width - 1;
    let mut used = 0;
    let mut out = String::new();
    for ch in text.chars() {
        let w = char_width(ch);
        if used + w > budget {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

/// Wrap each line to `max_width`, preserving leading spaces as hanging indent.
pub fn wrap_lines<'a>(lines: Vec<Line<'a>>, max_width: u16) -> Vec<Line<'static>> {
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        let indent = line
            .spans
            .iter()
            .flat_map(|s| s.content.chars())
            .take_while(|c| *c == ' ')
            .count();
        out.extend(wrap_line_hanging(line, max_width, indent));
    }
    out
}

/// Wrap a single line to `max_width` columns with `indent` leading spaces on continuations.
pub fn wrap_line_hanging(line: Line<'_>, max_width: u16, indent: usize) -> Vec<Line<'static>> {
    let max_w = usize::from(max_width).max(1);
    let indent = indent.min(max_w / 2);
    let line_style = line.style;
    if line.spans.iter().all(|s| s.content.is_empty()) {
        return vec![Line::default().style(line_style)];
    }

    let mut tokens: Vec<(String, Style, usize, bool)> = Vec::new();
    for span in line.spans {
        let style = span.style;
        let text = span.content.as_ref();
        if text.is_empty() {
            continue;
        }
        if matches!(style.bg, Some(c) if c != Color::Reset) {
            tokens.push((text.to_owned(), style, display_width(text), false));
            continue;
        }
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == ' ' || ch == '\t' {
                let mut s = String::from(' ');
                while matches!(chars.peek(), Some(' ' | '\t')) {
                    chars.next();
                    s.push(' ');
                }
                let w = s.len();
                tokens.push((s, style, w, true));
            } else if is_cjk_breakable(ch) {
                let mut s = String::from(ch);
                let mut w = char_width(ch);
                while matches!(chars.peek(), Some(&next) if is_cjk_closing_punct(next)) {
                    let p = chars.next().unwrap();
                    s.push(p);
                    w += char_width(p);
                }
                tokens.push((s, style, w, false));
            } else {
                let mut s = String::from(ch);
                let mut w = char_width(ch);
                while let Some(&next) = chars.peek() {
                    if next == ' ' || next == '\t' || is_cjk_breakable(next) {
                        break;
                    }
                    s.push(chars.next().unwrap());
                    w += char_width(next);
                }
                while matches!(chars.peek(), Some(&next) if is_cjk_closing_punct(next)) {
                    let p = chars.next().unwrap();
                    s.push(p);
                    w += char_width(p);
                }
                tokens.push((s, style, w, false));
            }
        }
    }

    let push_piece = |cur: &mut Vec<Span<'static>>, text: &str, style: Style| {
        if let Some(last) = cur.last_mut() {
            if last.style == style {
                last.content.to_mut().push_str(text);
                return;
            }
        }
        cur.push(Span::styled(text.to_owned(), style));
    };

    let mut out: Vec<Line<'static>> = Vec::new();
    let mut cur: Vec<Span<'static>> = Vec::new();
    let mut cur_w: usize = 0;
    let mut fresh = false;
    let break_row = |cur: &mut Vec<Span<'static>>,
                     cur_w: &mut usize,
                     fresh: &mut bool,
                     out: &mut Vec<Line<'static>>| {
        out.push(Line::from(std::mem::take(cur)).style(line_style));
        if indent > 0 {
            cur.push(Span::raw(" ".repeat(indent)));
        }
        *cur_w = indent;
        *fresh = true;
    };

    for (text, style, w, is_space) in tokens {
        if is_space {
            if fresh {
                continue;
            }
            if cur_w + w <= max_w {
                push_piece(&mut cur, &text, style);
                cur_w += w;
            } else {
                break_row(&mut cur, &mut cur_w, &mut fresh, &mut out);
            }
            continue;
        }
        if cur_w + w > max_w && w > max_w - indent {
            if cur_w > indent {
                break_row(&mut cur, &mut cur_w, &mut fresh, &mut out);
            }
            for ch in text.chars() {
                let cw = char_width(ch);
                if cur_w + cw > max_w && !fresh && cur_w > 0 {
                    break_row(&mut cur, &mut cur_w, &mut fresh, &mut out);
                }
                let mut buf = [0u8; 4];
                push_piece(&mut cur, ch.encode_utf8(&mut buf), style);
                cur_w += cw;
                fresh = false;
            }
            continue;
        }
        if cur_w + w > max_w {
            break_row(&mut cur, &mut cur_w, &mut fresh, &mut out);
        }
        push_piece(&mut cur, &text, style);
        cur_w += w;
        fresh = false;
    }
    if !cur.is_empty() && !fresh {
        out.push(Line::from(cur).style(line_style));
    }
    if out.is_empty() {
        out.push(Line::default().style(line_style));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_cjk_text_without_breaking_closing_punctuation() {
        let lines = wrap_lines(vec![Line::raw("您好，您的验证码是123456。")], 12);
        assert!(lines.len() >= 2);
        for line in &lines {
            assert!(line.width() <= 12, "line too wide: {line:?}");
            let s = line.to_string();
            assert!(!s.starts_with('。'), "orphan punctuation: {s:?}");
        }
    }

    #[test]
    fn truncates_by_display_width() {
        assert_eq!(truncate_width("验证码123456", 7), "验证码…");
        assert_eq!(truncate_width("short", 10), "short");
        assert_eq!(truncate_width("abcdef", 1), "…");
        assert_eq!(truncate_width("abcdef", 0), "");
    }
}
