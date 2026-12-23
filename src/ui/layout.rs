//! Open two-column split renderer, scrolling panes, unified footer, and dialogs.
//!
//! Layout follows SealCrypt's `chrome::split` conventions:
//! - Borderless left (Conversations) and right (Thread) columns separated by a
//!   1-column hairline vertical divider (`│`) that doubles as a scrollbar (`┃`).
//! - Full-width bottom rule (`─`) with a `┴` junction below the divider.
//! - Everything above the bottom rule is pure content (no colliding status row).
//! - Unified footer below the bottom rule: essential clickable shortcuts on the
//!   left, live status / toast / auto-refresh indicator on the right (wrapping
//!   cleanly below the rule on narrow terminals).

use crossterm::event::KeyCode;
use ratatui::Frame;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::app::{App, Focus, FrameHits, ModalState, MsgAction, NewField, TextInput, ToastKind};
use crate::modem::{NO_TIME_SHORT_LABEL, NO_TIMESTAMP_LABEL, Thread};
use crate::ui::modal::{
    self, HINT_SEP, HitMap, Modal, modal_content_styles, modal_content_width, wrapped_hint_hits,
};
use crate::ui::palette::{self, UiPalette, divider_line, hint_spans};
use crate::ui::wrap::{display_width, truncate_width, wrap_lines};

const SPLIT_MIN_WIDTH: u16 = 54;
const DIVIDER_GAP: u16 = 1;
const THREAD_ITEM_ROWS: usize = 2;
const THREAD_GAP_ROWS: usize = 1;
const THREAD_STRIDE: usize = THREAD_ITEM_ROWS + THREAD_GAP_ROWS;

/// Render the entire SMS TUI frame and update hit maps and selection overlay.
pub fn draw(f: &mut Frame, app: &mut App) {
    let area = f.area();
    let mut frame_hits = FrameHits::default();
    if area.is_empty() {
        app.frame = frame_hits;
        return;
    }

    let pal = UiPalette::current();
    let hpad: u16 = if area.width >= 50 { 1 } else { 0 };
    let inner = Rect::new(
        area.x + hpad,
        area.y,
        area.width.saturating_sub(hpad * 2),
        area.height,
    );

    // Reserve bottom rule + unified footer area strictly below the rule.
    // Everything above the rule is pure pane content.
    let show_rule = inner.height >= 4;
    let footer_plan = plan_footer(app, inner.width);
    let max_footer_rows = if show_rule {
        inner.height.saturating_sub(2).max(1)
    } else {
        1
    };
    let footer_h = (footer_plan.rows() as u16).min(max_footer_rows).max(1);
    let reserved = if show_rule { 1 + footer_h } else { footer_h };
    let body = Rect::new(inner.x, inner.y, inner.width, inner.height.saturating_sub(reserved));
    let rule_area = show_rule.then(|| Rect::new(area.x, body.bottom(), area.width, 1));
    let footer_area = Rect::new(inner.x, body.bottom() + u16::from(show_rule), inner.width, footer_h);

    let mut divider_x: Option<u16> = None;
    let mut right_scroll_info: Option<(Rect, usize, usize)> = None;

    if inner.width >= SPLIT_MIN_WIDTH {
        let left_w = ((u32::from(body.width) * 32) / 100).clamp(24, 38) as u16;
        let div_x = body.x + left_w + DIVIDER_GAP;
        let right_free = body.right().saturating_sub(div_x + 1);
        let right_pad = if right_free >= 40 { 2 } else { 1 }.min(right_free);
        let left_rect = Rect::new(body.x, body.y, left_w, body.height);
        let div_rect = Rect::new(div_x, body.y, 1, body.height);
        let right_rect = Rect::new(div_x + 1 + right_pad, body.y, right_free - right_pad, body.height);
        divider_x = Some(div_x);

        draw_divider_col(f, div_rect, &pal);
        draw_threads_pane(f, app, left_rect, &pal, &mut frame_hits);
        right_scroll_info = draw_conversation_pane(f, app, right_rect, &pal, &mut frame_hits);
        if let Some((track_area, scroll, total)) = right_scroll_info {
            draw_divider_scrollbar(f, div_rect, track_area, scroll, total, &pal);
        }
    } else {
        match app.focus {
            Focus::Threads => draw_threads_pane(f, app, body, &pal, &mut frame_hits),
            Focus::Conversation => {
                let _ = draw_conversation_pane(f, app, body, &pal, &mut frame_hits);
            }
        }
        let _ = right_scroll_info;
    }

    if let Some(row) = rule_area {
        draw_bottom_rule(f, row, divider_x, &pal);
    }
    frame_hits.hint_hits = draw_unified_footer(f, &footer_plan, footer_area, &pal);

    if let Some(modal) = app.modal.clone() {
        let (hits, popup, max_scroll) = draw_modal_overlay(f, area, &modal, &pal);
        frame_hits.modal_hits = hits;
        frame_hits.modal_popup = popup;
        frame_hits.modal_max_scroll = max_scroll;
    }

    app.selection.render_overlay(
        f,
        &[frame_hits.left_pane, frame_hits.right_pane],
        app.modal.is_none(),
    );
    app.frame = frame_hits;
    palette::finish_frame(f);
}

fn draw_divider_col(f: &mut Frame, col: Rect, pal: &UiPalette) {
    if col.is_empty() {
        return;
    }
    let lines = vec![Line::styled("│", Style::default().fg(pal.divider)); usize::from(col.height)];
    f.render_widget(Paragraph::new(lines), col);
}

fn draw_divider_scrollbar(
    f: &mut Frame,
    divider: Rect,
    content_area: Rect,
    scroll: usize,
    total: usize,
    pal: &UiPalette,
) {
    let track = divider.intersection(Rect {
        x: divider.x,
        width: 1,
        ..content_area
    });
    let track_len = usize::from(track.height);
    let viewport = usize::from(content_area.height);
    if track_len == 0 || total <= viewport {
        return;
    }
    let len = (viewport.saturating_mul(track_len) / total)
        .max(1)
        .min(track_len);
    let free = track_len - len;
    let max_scroll = total - viewport;
    let top = scroll
        .min(max_scroll)
        .saturating_mul(free)
        .saturating_add(max_scroll / 2)
        / max_scroll;
    let thumb = Rect::new(track.x, track.y + top.min(free) as u16, 1, len as u16);
    let lines = vec![Line::styled("┃", Style::default().fg(pal.divider)); len];
    f.render_widget(Paragraph::new(lines), thumb);
}

fn pane_header_area(area: Rect) -> (Rect, Rect) {
    let header = Rect::new(area.x, area.y, area.width, area.height.min(1));
    let used = if area.height >= 12 { 2 } else { header.height };
    let content = Rect::new(
        area.x,
        area.y + used,
        area.width,
        area.height.saturating_sub(used),
    );
    (header, content)
}

fn draw_threads_pane(
    f: &mut Frame,
    app: &mut App,
    area: Rect,
    pal: &UiPalette,
    hits: &mut FrameHits,
) {
    if area.is_empty() {
        return;
    }
    hits.left_pane_area = area;
    let (header, content) = pane_header_area(area);
    let focused = app.focus == Focus::Threads && app.modal.is_none();

    let title_style = if palette::no_color() {
        if focused {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        }
    } else if focused {
        Style::default().fg(pal.accent).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(pal.muted).add_modifier(Modifier::BOLD)
    };
    let dot = if focused { "● " } else { "  " };
    let title = format!("{dot}Conversations ({})", app.threads.len());
    let (sort_label, sort_arrow) = if app.threads_newest_first {
        ("newest ▼", "▼")
    } else {
        ("oldest ▲", "▲")
    };
    render_pane_header(f, header, &title, &[sort_label, sort_arrow], title_style, pal);

    hits.left_pane = content;
    if content.is_empty() {
        return;
    }

    if app.threads.is_empty() {
        let msg = if !app.has_loaded {
            "  Loading messages…"
        } else {
            "  No conversations"
        };
        f.render_widget(
            Paragraph::new(Line::styled(msg, Style::default().fg(pal.muted))),
            content,
        );
        hits.thread_page = 1;
        return;
    }

    let visible_rows = usize::from(content.height);
    let items_per_page = (visible_rows + THREAD_GAP_ROWS) / THREAD_STRIDE;
    let items_per_page = items_per_page.max(1);
    hits.thread_page = items_per_page;

    let selected = app.ti.min(app.threads.len() - 1);
    if selected < app.thread_scroll {
        app.thread_scroll = selected;
    } else if selected >= app.thread_scroll + items_per_page {
        app.thread_scroll = selected + 1 - items_per_page;
    }
    app.thread_scroll = app
        .thread_scroll
        .min(app.threads.len().saturating_sub(items_per_page));

    let width = usize::from(content.width);
    let mut y = content.y;
    for (idx, t) in app.threads.iter().enumerate().skip(app.thread_scroll) {
        if y >= content.bottom() {
            break;
        }
        let is_sel = idx == selected;
        let item_h = content.bottom().saturating_sub(y).min(THREAD_ITEM_ROWS as u16);
        let rect = Rect::new(content.x, y, content.width, item_h);
        hits.thread_hits.push(rect, idx);

        let lines = format_thread_item(t, is_sel, focused, width, pal);
        f.render_widget(Paragraph::new(lines), rect);
        y = y.saturating_add(THREAD_STRIDE as u16);
    }
}

fn render_pane_header(
    f: &mut Frame,
    header: Rect,
    title_left: &str,
    meta_candidates: &[&str],
    title_style: Style,
    pal: &UiPalette,
) {
    let meta_right = meta_candidates
        .iter()
        .copied()
        .find(|m| !m.is_empty() && header.width > display_width(m) as u16 + 4)
        .filter(|m| {
            let min_title = display_width(title_left).min(12) as u16;
            header.width >= min_title + 1 + display_width(m) as u16
        })
        .unwrap_or("");
    let meta_w = display_width(meta_right) as u16;
    if !meta_right.is_empty() && header.width > meta_w + 1 {
        let left_area = Rect::new(header.x, header.y, header.width - meta_w - 1, 1);
        let right_area = Rect::new(header.right() - meta_w, header.y, meta_w, 1);
        f.render_widget(
            Line::styled(truncate_width(title_left, usize::from(left_area.width)), title_style),
            left_area,
        );
        f.render_widget(
            Line::styled(meta_right.to_owned(), Style::default().fg(pal.muted))
                .alignment(Alignment::Right),
            right_area,
        );
    } else {
        f.render_widget(
            Line::styled(truncate_width(title_left, usize::from(header.width)), title_style),
            header,
        );
    }
}

fn format_thread_item(
    t: &Thread,
    selected: bool,
    focused: bool,
    width: usize,
    pal: &UiPalette,
) -> Vec<Line<'static>> {
    let last = t.messages.last();
    let dir = match last {
        Some(m) if m.sent => "↑ ",
        Some(_) => "↓ ",
        None => "",
    };
    let when_raw = last
        .map(|m| {
            let s: String = m.ts.chars().take(16).collect();
            if s.is_empty() {
                if m.sent {
                    NO_TIME_SHORT_LABEL.to_owned()
                } else {
                    String::new()
                }
            } else {
                s
            }
        })
        .unwrap_or_default();
    let snip_raw = last
        .map(|m| m.text.replace('\n', " "))
        .unwrap_or_default();

    let no_color = palette::no_color();
    let (rail, rail_fg, row_bg, primary_fg, secondary_fg, dir_fg, row_mod, title_mod) = if selected
    {
        let style = pal.selected_style(focused);
        let rfg = pal.selected_rail_fg(focused);
        let rch = if pal.is_256 && !no_color {
            "┃ "
        } else if focused {
            "› "
        } else {
            "│ "
        };
        let fg = style.fg.unwrap_or(pal.ink);
        let sec = pal.selected_secondary_fg(focused);
        let dfg = if last.is_some_and(|m| m.sent) {
            pal.selected_sent_fg(focused)
        } else {
            sec
        };
        (
            rch,
            rfg,
            style.bg,
            fg,
            sec,
            dfg,
            style.add_modifier,
            style.add_modifier | Modifier::BOLD,
        )
    } else {
        let dfg = if last.is_some_and(|m| m.sent) {
            pal.sent_fg
        } else {
            pal.muted
        };
        (
            "  ",
            pal.divider,
            None,
            pal.ink,
            pal.muted,
            dfg,
            Modifier::empty(),
            Modifier::BOLD,
        )
    };

    let rail_w = display_width(rail);
    let inner_w = width.saturating_sub(rail_w);
    let count = format!("{}", t.messages.len());
    let when_show = if inner_w >= display_width(&t.number) + 2 + display_width(&when_raw) {
        when_raw
    } else {
        String::new()
    };

    // Row 1: sender number (bold) + right-aligned timestamp (or message count on narrow widths).
    let right_meta = if !when_show.is_empty() {
        when_show
    } else if inner_w >= display_width(&t.number) + 2 + count.len() {
        count
    } else {
        String::new()
    };
    let num_budget = inner_w.saturating_sub(if right_meta.is_empty() {
        0
    } else {
        display_width(&right_meta) + 1
    });
    let num_text = truncate_width(&t.number, num_budget);
    let gap1 = inner_w.saturating_sub(display_width(&num_text) + display_width(&right_meta));

    let apply_row = |s: Style| {
        let s = match row_bg {
            Some(bg) => s.bg(bg),
            None => s,
        };
        if !row_mod.is_empty() {
            s.add_modifier(row_mod)
        } else {
            s
        }
    };

    let line1 = Line::from(vec![
        Span::styled(rail, apply_row(Style::default().fg(rail_fg))),
        Span::styled(num_text, apply_row(Style::default().fg(primary_fg)).add_modifier(title_mod)),
        Span::styled(" ".repeat(gap1), apply_row(Style::default().fg(primary_fg))),
        Span::styled(right_meta, apply_row(Style::default().fg(secondary_fg))),
    ]);

    // Row 2: direction indicator + truncated preview snippet.
    let snip_budget = inner_w.saturating_sub(display_width(dir));
    let snip_text = truncate_width(&snip_raw, snip_budget);
    let line2_used = display_width(dir) + display_width(&snip_text);
    let gap2 = inner_w.saturating_sub(line2_used);

    let line2 = Line::from(vec![
        Span::styled(rail, apply_row(Style::default().fg(rail_fg))),
        Span::styled(dir, apply_row(Style::default().fg(dir_fg))),
        Span::styled(snip_text, apply_row(Style::default().fg(secondary_fg))),
        Span::styled(" ".repeat(gap2), apply_row(Style::default().fg(secondary_fg))),
    ]);

    vec![line1, line2]
}

fn draw_conversation_pane(
    f: &mut Frame,
    app: &mut App,
    area: Rect,
    pal: &UiPalette,
    hits: &mut FrameHits,
) -> Option<(Rect, usize, usize)> {
    if area.is_empty() {
        return None;
    }
    hits.right_pane_area = area;
    let (header, content) = pane_header_area(area);
    let focused = app.focus == Focus::Conversation && app.modal.is_none();

    let (title_left, meta) = match app.thread() {
        Some(t) => {
            let dot = if focused { "● " } else { "  " };
            let noun = if t.messages.len() == 1 { "msg" } else { "msgs" };
            (
                format!("{dot}{}", t.number),
                format!("{} {noun}", t.messages.len()),
            )
        }
        None => {
            let text = if !app.has_loaded {
                "  Loading…"
            } else {
                "  No conversation"
            };
            (text.to_owned(), String::new())
        }
    };
    let header_style = if palette::no_color() {
        if focused {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        }
    } else if focused {
        Style::default().fg(pal.accent).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(pal.ink).add_modifier(Modifier::BOLD)
    };
    render_pane_header(f, header, &title_left, &[&meta], header_style, pal);

    hits.right_pane = content;
    if content.is_empty() {
        return None;
    }

    let Some(t) = app.thread().cloned() else {
        let empty_text = if !app.has_loaded {
            "Loading messages…"
        } else {
            "Select or create a conversation (Ctrl-N)."
        };
        f.render_widget(
            Paragraph::new(Line::styled(empty_text, Style::default().fg(pal.muted))),
            content,
        );
        hits.msg_page = 1;
        return None;
    };

    let width = content.width.max(1);
    let body_wrap_w = width.saturating_sub(2).max(1);
    let viewport = usize::from(content.height);
    let selected_idx = app.mi.min(t.messages.len().saturating_sub(1));

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut blocks: Vec<(usize, usize)> = Vec::with_capacity(t.messages.len());
    let mut body_blocks: Vec<(usize, usize)> = Vec::with_capacity(t.messages.len());
    let mut pending_action_hits: Vec<(usize, u16, u16, MsgAction)> = Vec::new();

    for (display_idx, m) in t.messages.iter().enumerate() {
        let is_sel = display_idx == selected_idx;
        let show_sel = is_sel && (focused || !app.threads.is_empty());
        let start = lines.len();

        let sel_style = pal.selected_style(focused);
        let use_sel_style = show_sel && !(palette::no_color() && !focused);
        let rail_fg = if use_sel_style {
            pal.selected_rail_fg(focused)
        } else {
            pal.divider
        };
        let body_fg = if use_sel_style {
            if m.sent {
                pal.selected_sent_fg(focused)
            } else {
                sel_style.fg.unwrap_or(pal.ink)
            }
        } else if m.sent {
            pal.sent_fg
        } else {
            pal.ink
        };
        let row_bg = use_sel_style.then_some(sel_style.bg).flatten();
        let body_mod = if use_sel_style {
            sel_style.add_modifier
        } else if show_sel {
            Modifier::BOLD
        } else {
            Modifier::empty()
        };
        let meta_fg = pal.muted;

        let ts_label = if m.ts.is_empty() && m.sent {
            NO_TIMESTAMP_LABEL
        } else {
            m.ts.as_str()
        };
        let head_text = if m.sent {
            if ts_label.is_empty() {
                "you ↑".to_owned()
            } else {
                format!("{ts_label}   you ↑")
            }
        } else if ts_label.is_empty() {
            "↓ sim".to_owned()
        } else {
            format!("↓ sim   {ts_label}")
        };
        let head_line = Line::styled(
            truncate_width(&head_text, usize::from(body_wrap_w)),
            Style::default().fg(meta_fg),
        );
        lines.push(pad_message_line(
            head_line,
            width,
            m.sent,
            is_sel,
            false,
            rail_fg,
            None,
            Modifier::empty(),
            pal,
        ));

        for raw_row in m.text.split('\n') {
            let wrapped = wrap_lines(
                vec![Line::styled(raw_row.to_owned(), Style::default().fg(body_fg))],
                body_wrap_w,
            );
            for wline in wrapped {
                lines.push(pad_message_line(
                    wline,
                    width,
                    m.sent,
                    is_sel,
                    true,
                    rail_fg,
                    row_bg,
                    body_mod,
                    pal,
                ));
            }
        }

        let body_end = lines.len();
        body_blocks.push((start, body_end));

        if focused && is_sel && viewport >= 2 {
            for (chip_line, row_hits) in build_msg_action_rows(width, m.sent, pal) {
                let line_idx = lines.len();
                lines.push(chip_line);
                for (x0, x1, act) in row_hits {
                    pending_action_hits.push((line_idx, x0, x1, act));
                }
            }
        }

        let end = lines.len();
        blocks.push((start, end));
        if display_idx + 1 < t.messages.len() {
            lines.push(Line::default());
        }
    }

    let total = lines.len();
    hits.msg_page = (t.messages.len().min(viewport / 3)).max(1);

    if let Some(&(sel_start, sel_end)) = blocks.get(selected_idx) {
        let block_h = sel_end.saturating_sub(sel_start);
        if block_h >= viewport || sel_start < app.msg_scroll {
            app.msg_scroll = sel_start;
        } else if sel_end > app.msg_scroll + viewport {
            app.msg_scroll = sel_end - viewport;
        }
    }
    app.msg_scroll = app.msg_scroll.min(total.saturating_sub(viewport));
    let scroll = app.msg_scroll;

    for (display_idx, (start, end)) in body_blocks.iter().enumerate() {
        let vis_start = (*start).max(scroll);
        let vis_end = (*end).min(scroll + viewport);
        if vis_start < vis_end {
            let y = content.y + (vis_start - scroll) as u16;
            let h = (vis_end - vis_start) as u16;
            hits.msg_hits.push(Rect::new(content.x, y, content.width, h), display_idx);
        }
    }
    for (line_idx, x0, x1, act) in pending_action_hits {
        if line_idx >= scroll && line_idx < scroll + viewport && x1 > x0 {
            let y = content.y + (line_idx - scroll) as u16;
            hits.msg_action_hits
                .push(Rect::new(content.x + x0, y, x1 - x0, 1), act);
        }
    }

    f.render_widget(
        Paragraph::new(lines).scroll((scroll.min(u16::MAX as usize) as u16, 0)),
        content,
    );

    Some((content, scroll, total))
}

const MSG_ACTIONS: [(&str, MsgAction); 3] = [
    ("y copy", MsgAction::Copy),
    ("r reply", MsgAction::Reply),
    ("Ctrl-D delete", MsgAction::Delete),
];

type ActionChipRow = (Line<'static>, Vec<(u16, u16, MsgAction)>);

/// Render SealCrypt-style inverted small button chips directly underneath the
/// focused message, wrapping whole chips onto multiple rows when narrow.
fn build_msg_action_rows(width: u16, sent: bool, pal: &UiPalette) -> Vec<ActionChipRow> {
    let total_w = usize::from(width);
    let inner_w = total_w.saturating_sub(2).max(1);
    let chip_style = pal.chip_style();

    let mut rows: Vec<Vec<(String, usize, MsgAction)>> = Vec::new();
    let mut cur: Vec<(String, usize, MsgAction)> = Vec::new();
    let mut cur_w = 0usize;

    for (raw_label, action) in MSG_ACTIONS {
        let padded = format!(" {raw_label} ");
        let label = if display_width(&padded) <= inner_w {
            padded
        } else if display_width(raw_label) <= inner_w {
            raw_label.to_owned()
        } else {
            truncate_width(raw_label, inner_w)
        };
        let lw = display_width(&label);
        if lw == 0 {
            continue;
        }
        let needed = if cur.is_empty() { lw } else { 1 + lw };
        if !cur.is_empty() && cur_w + needed > inner_w {
            rows.push(std::mem::take(&mut cur));
            cur_w = 0;
        }
        if !cur.is_empty() {
            cur_w += 1;
        }
        cur.push((label, lw, action));
        cur_w += lw;
    }
    if !cur.is_empty() {
        rows.push(cur);
    }

    rows.into_iter()
        .map(|chips| {
            let row_w: usize = chips.iter().map(|(_, w, _)| *w).sum::<usize>()
                + chips.len().saturating_sub(1);
            let start_col = if sent {
                inner_w.saturating_sub(row_w)
            } else {
                2.min(total_w.saturating_sub(row_w))
            };
            let mut spans = Vec::with_capacity(chips.len() * 2 + 1);
            let mut row_hits = Vec::with_capacity(chips.len());
            if start_col > 0 {
                spans.push(Span::raw(" ".repeat(start_col)));
            }
            let mut col = start_col;
            for (idx, (label, lw, action)) in chips.into_iter().enumerate() {
                if idx > 0 {
                    spans.push(Span::raw(" "));
                    col += 1;
                }
                let x0 = col.min(total_w) as u16;
                let x1 = col.saturating_add(lw).min(total_w) as u16;
                spans.push(Span::styled(label, chip_style));
                row_hits.push((x0, x1, action));
                col += lw;
            }
            (Line::from(spans), row_hits)
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn pad_message_line(
    mut line: Line<'static>,
    width: u16,
    sent: bool,
    selected: bool,
    is_body: bool,
    rail_fg: Color,
    row_bg: Option<Color>,
    text_mod: Modifier,
    pal: &UiPalette,
) -> Line<'static> {
    let total_w = usize::from(width);
    let inner_w = total_w.saturating_sub(2);
    let text_w = line.width();
    let pad = inner_w.saturating_sub(text_w);
    let use_rail = selected && is_body;
    let rail_glyph = if use_rail {
        if pal.is_256 && !palette::no_color() {
            "┃"
        } else if text_mod.contains(Modifier::REVERSED) {
            "›"
        } else {
            "│"
        }
    } else {
        " "
    };

    let mut bg_style = match row_bg {
        Some(bg) => Style::default().bg(bg),
        None => Style::default(),
    };
    if is_body && palette::no_color() && text_mod.contains(Modifier::REVERSED) {
        bg_style = bg_style.add_modifier(text_mod);
    }

    let line_style = line.style;
    for span in &mut line.spans {
        span.style = line_style.patch(span.style);
        if let Some(bg) = row_bg {
            span.style = span.style.bg(bg);
        }
        if is_body && !text_mod.is_empty() {
            span.style = span.style.add_modifier(text_mod);
        }
    }

    let mut spans = Vec::with_capacity(line.spans.len() + 4);
    if sent {
        spans.push(Span::styled(" ".repeat(pad), bg_style));
        spans.extend(line.spans);
        spans.push(Span::styled(" ", bg_style));
        spans.push(Span::styled(
            rail_glyph,
            bg_style.fg(if use_rail { rail_fg } else { pal.divider }),
        ));
    } else {
        spans.push(Span::styled(
            rail_glyph,
            bg_style.fg(if use_rail { rail_fg } else { pal.divider }),
        ));
        spans.push(Span::styled(" ", bg_style));
        spans.extend(line.spans);
        if pad > 0 {
            spans.push(Span::styled(" ".repeat(pad), bg_style));
        }
    }
    Line::from(spans)
}

const FOOTER_SHORTCUTS: &str = "q quit · Ctrl-N new · Ctrl-R refresh · ? help";

enum FooterPlan {
    SingleRow {
        shortcuts: String,
        status_text: String,
        status_kind: StatusKind,
    },
    Wrapped {
        shortcut_rows: Vec<String>,
        status_rows: Vec<String>,
        status_kind: StatusKind,
    },
}

#[derive(Clone, Copy)]
enum StatusKind {
    Activity { prominent: bool },
    Toast(ToastKind),
    Idle,
}

impl FooterPlan {
    fn rows(&self) -> usize {
        match self {
            FooterPlan::SingleRow { .. } => 1,
            FooterPlan::Wrapped {
                shortcut_rows,
                status_rows,
                ..
            } => shortcut_rows.len() + status_rows.len(),
        }
    }
}

fn status_content(app: &App) -> (String, StatusKind) {
    if let Some((label, prominent)) = app.activity_label() {
        return (label, StatusKind::Activity { prominent });
    }
    if let Some(toast) = &app.toast {
        return (format!(" {} ", toast.text), StatusKind::Toast(toast.kind));
    }
    let text = if !app.drain_enabled {
        "no-drain · auto-refresh 15s".to_owned()
    } else {
        "auto-refresh 15s".to_owned()
    };
    (text, StatusKind::Idle)
}

fn status_style(kind: StatusKind, pal: &UiPalette) -> Style {
    match kind {
        StatusKind::Activity { prominent: true } => Style::default()
            .fg(pal.accent_for(Color::Cyan))
            .add_modifier(Modifier::BOLD),
        StatusKind::Activity { prominent: false } | StatusKind::Idle => {
            Style::default().fg(pal.muted)
        }
        StatusKind::Toast(tk) => {
            let (fg, bg) = match tk {
                ToastKind::Ok => (pal.ok_fg, pal.ok_bg),
                ToastKind::Warn => (pal.warn_fg, pal.warn_bg),
                ToastKind::Error => (pal.fail_fg, pal.fail_bg),
                ToastKind::Info => (pal.info_fg, pal.info_bg),
            };
            if pal.is_256 && !palette::no_color() {
                Style::default().fg(fg).bg(bg)
            } else {
                Style::default().fg(fg).add_modifier(Modifier::BOLD)
            }
        }
    }
}

fn wrap_hint_segments(hints: &str, max_width: usize) -> Vec<String> {
    let max_w = max_width.max(1);
    let sep_w = display_width(HINT_SEP);
    let mut rows = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0usize;

    for raw in hints.split(HINT_SEP) {
        let seg = raw.trim();
        if seg.is_empty() {
            continue;
        }
        let seg_w = display_width(seg);
        if cur.is_empty() {
            cur = if seg_w <= max_w {
                seg.to_owned()
            } else {
                truncate_width(seg, max_w)
            };
            cur_w = display_width(&cur);
        } else if cur_w + sep_w + seg_w <= max_w {
            cur.push_str(HINT_SEP);
            cur.push_str(seg);
            cur_w += sep_w + seg_w;
        } else {
            rows.push(std::mem::take(&mut cur));
            cur = if seg_w <= max_w {
                seg.to_owned()
            } else {
                truncate_width(seg, max_w)
            };
            cur_w = display_width(&cur);
        }
    }
    if !cur.is_empty() {
        rows.push(cur);
    }
    rows
}

fn wrap_plain_text(text: &str, max_width: usize) -> Vec<String> {
    let max_w = max_width.max(1) as u16;
    wrap_lines(vec![Line::raw(text.to_owned())], max_w)
        .into_iter()
        .map(|l| l.to_string())
        .collect()
}

fn plan_footer(app: &App, width: u16) -> FooterPlan {
    let full_w = usize::from(width);
    let (status_text, status_kind) = status_content(app);
    let min_gap = 2usize;
    let sw = display_width(FOOTER_SHORTCUTS);
    let rw = display_width(&status_text);

    if sw + min_gap + rw <= full_w {
        return FooterPlan::SingleRow {
            shortcuts: FOOTER_SHORTCUTS.to_owned(),
            status_text,
            status_kind,
        };
    }

    let shortcut_rows = wrap_hint_segments(FOOTER_SHORTCUTS, full_w);
    let status_rows = wrap_plain_text(status_text.trim(), full_w)
        .into_iter()
        .map(|line| {
            if matches!(status_kind, StatusKind::Toast(_)) && display_width(&line) + 2 <= full_w {
                format!(" {line} ")
            } else {
                line
            }
        })
        .collect();
    FooterPlan::Wrapped {
        shortcut_rows,
        status_rows,
        status_kind,
    }
}

fn draw_bottom_rule(f: &mut Frame, row: Rect, divider_x: Option<u16>, pal: &UiPalette) {
    f.render_widget(divider_line(row.width, pal), row);
    if let Some(x) = divider_x.filter(|x| (row.x..row.right()).contains(x)) {
        f.render_widget(
            Line::styled("┴", Style::default().fg(pal.divider)),
            Rect::new(x, row.y, 1, 1),
        );
    }
}

fn draw_unified_footer(
    f: &mut Frame,
    plan: &FooterPlan,
    area: Rect,
    pal: &UiPalette,
) -> HitMap<KeyCode> {
    if area.is_empty() {
        return HitMap::new();
    }
    let mut hits = HitMap::new();
    let full_w = usize::from(area.width);

    match plan {
        FooterPlan::SingleRow {
            shortcuts,
            status_text,
            status_kind,
        } => {
            let sw = display_width(shortcuts).min(full_w);
            let left_area = Rect::new(area.x, area.y, sw as u16, 1);
            let shown = truncate_width(shortcuts, full_w);
            f.render_widget(Line::from(hint_spans(&shown, pal)), left_area);
            hits.append(wrapped_hint_hits(
                FOOTER_SHORTCUTS,
                &[Line::raw(shown)],
                left_area,
            ));

            let rw = display_width(status_text).min(full_w.saturating_sub(sw + 1));
            if rw > 0 {
                let rx = area.right().saturating_sub(rw as u16);
                let style = status_style(*status_kind, pal);
                f.render_widget(
                    Line::styled(truncate_width(status_text, rw), style)
                        .alignment(Alignment::Right),
                    Rect::new(rx, area.y, rw as u16, 1),
                );
            }
        }
        FooterPlan::Wrapped {
            shortcut_rows,
            status_rows,
            status_kind,
        } => {
            let style = status_style(*status_kind, pal);
            let avail_rows = usize::from(area.height);
            let status_keep = status_rows.len().min(avail_rows);
            let shortcut_budget = avail_rows.saturating_sub(status_keep);

            let mut y = area.y;
            for line in shortcut_rows.iter().take(shortcut_budget) {
                let row_area = Rect::new(area.x, y, area.width, 1);
                f.render_widget(Line::from(hint_spans(line, pal)), row_area);
                hits.append(wrapped_hint_hits(
                    FOOTER_SHORTCUTS,
                    &[Line::raw(line.clone())],
                    row_area,
                ));
                y += 1;
            }
            for line in status_rows.iter().take(area.bottom().saturating_sub(y) as usize) {
                let lw = display_width(line).min(full_w) as u16;
                let rx = area.right().saturating_sub(lw);
                f.render_widget(
                    Line::styled(truncate_width(line, usize::from(lw)), style)
                        .alignment(Alignment::Right),
                    Rect::new(rx, y, lw, 1),
                );
                y += 1;
            }
        }
    }
    hits
}

fn render_input_line(
    label: &str,
    input: &TextInput,
    focused: bool,
    width: u16,
    base: Style,
    muted: Style,
    accent: Style,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    lines.push(Line::styled(
        label.to_owned(),
        if focused {
            base.add_modifier(Modifier::BOLD)
        } else {
            muted
        },
    ));
    let (before, after) = input.split();
    let rail = if focused {
        Span::styled("┃ > ", accent.add_modifier(Modifier::BOLD))
    } else {
        Span::styled("    ", muted)
    };
    let cursor = if focused {
        Span::styled("▏", accent.add_modifier(Modifier::BOLD))
    } else {
        Span::raw("")
    };
    let mut spans = vec![rail];
    if input.value.is_empty() && !focused {
        spans.push(Span::styled("(empty)", muted));
    } else {
        spans.push(Span::styled(before.to_owned(), base));
        spans.push(cursor);
        spans.push(Span::styled(after.to_owned(), base));
    }
    let _ = width;
    lines.push(Line::from(spans));
    lines
}

fn build_help_lines(cw: u16, base: Style, muted: Style, accent: Style) -> Vec<Line<'static>> {
    const GROUPS: &[(&str, &[(&str, &str)])] = &[
        (
            "Global",
            &[
                ("Ctrl-N", "New SMS"),
                ("Ctrl-R / F5", "Refresh & sync from modem"),
                ("?", "Toggle this help dialog"),
                ("q / Esc", "Quit (Esc clears selection / closes modal)"),
                ("Ctrl-C", "Force quit"),
            ],
        ),
        (
            "Navigation",
            &[
                ("Tab / Shift-Tab", "Switch pane focus"),
                ("←/→, h/l", "Focus conversations / messages"),
                ("↑/↓, j/k", "Move selection"),
                ("PgUp / PgDn", "Page up / down"),
                ("Home/End, g/G", "Jump to top / bottom"),
            ],
        ),
        (
            "Conversations",
            &[
                ("s", "Toggle order: newest ▼ / oldest ▲"),
                ("y", "Copy selected phone number"),
                ("Enter / r", "Reply to selected conversation"),
            ],
        ),
        (
            "Message Actions",
            &[
                ("y", "Copy message body (or drag selection)"),
                ("Enter / r", "Reply to conversation"),
                ("Ctrl-D", "Delete selected message (with confirm)"),
            ],
        ),
        (
            "Modals / Compose",
            &[
                ("Tab / ↑ / ↓", "Switch To / Message field (New SMS)"),
                ("Enter", "Send (or next field) / confirm delete"),
                ("y / n", "Confirm / cancel delete"),
                ("Ctrl-A / Ctrl-E", "Start / end of line"),
                ("Ctrl-U / Ctrl-W", "Clear to start / delete prev word"),
                ("←/→, Home/End", "Move cursor (Backspace/Del delete)"),
                ("Esc", "Cancel / close modal"),
            ],
        ),
        (
            "Mouse",
            &[
                ("Click row/pane", "Focus and select item"),
                ("Drag", "Select text in a pane (copy on release)"),
                ("Wheel", "Scroll hovered pane (or help modal)"),
                ("Click chip/hint", "Run copy, reply, delete, new, sync, help"),
                ("Click outside", "Dismiss help modal"),
            ],
        ),
    ];

    let key_col = 18usize;
    let use_columns = usize::from(cw) >= key_col + 16;
    let heading_style = accent.add_modifier(Modifier::BOLD);
    let key_style = accent.add_modifier(Modifier::BOLD);

    let mut lines: Vec<Line<'static>> = Vec::new();
    for (gi, (title, entries)) in GROUPS.iter().enumerate() {
        if gi > 0 {
            lines.push(Line::raw(""));
        }
        lines.push(Line::styled((*title).to_owned(), heading_style));
        for &(keys, desc) in *entries {
            if use_columns {
                let pad = key_col.saturating_sub(display_width(keys));
                lines.push(Line::from(vec![
                    Span::styled("  ", muted),
                    Span::styled(keys.to_owned(), key_style),
                    Span::styled(" ".repeat(pad), muted),
                    Span::styled(desc.to_owned(), base),
                ]));
            } else {
                lines.push(Line::from(vec![
                    Span::styled(keys.to_owned(), key_style),
                    Span::styled(" — ", muted),
                    Span::styled(desc.to_owned(), base),
                ]));
            }
        }
    }
    lines
}

fn draw_modal_overlay(
    f: &mut Frame,
    area: Rect,
    modal: &ModalState,
    pal: &UiPalette,
) -> (HitMap<KeyCode>, Option<Rect>, u16) {
    if !modal::modal_fits(area) {
        let fallback = match modal {
            ModalState::Reply { number, body, .. } => format!("To {number}: {}▏", body.value),
            ModalState::New { to, body, .. } => format!("New {} | {}▏", to.value, body.value),
            ModalState::ConfirmDelete { id, .. } => format!("Delete #{id}? y/Esc"),
            ModalState::Help { .. } => "Keys: q quit, Ctrl-N new, Ctrl-R sync, Esc close".into(),
        };
        let row = Rect::new(area.x, area.bottom().saturating_sub(1), area.width, 1);
        f.render_widget(
            Line::styled(
                truncate_width(&fallback, usize::from(row.width)),
                Style::default().fg(pal.warn_fg).add_modifier(Modifier::BOLD),
            ),
            row,
        );
        return (HitMap::new(), None, 0);
    }

    let painted = match modal {
        ModalState::Reply {
            number,
            body,
            error,
        } => {
            let max_w = 66u16;
            let cw = modal_content_width(area, max_w);
            let (base, muted, accent) = modal_content_styles(Color::Cyan);
            let fail = Style::default().fg(pal.fail_fg);
            let mut lines = render_input_line("Message", body, true, cw, base, muted, accent);
            if let Some(err) = error {
                lines.push(Line::raw(""));
                lines.push(Line::styled(format!("✘ {err}"), fail));
            }
            modal::draw_dialog(
                f,
                area,
                Modal {
                    title: &format!("Reply to {number}"),
                    tone: Color::Cyan,
                    max_width: max_w,
                    body: lines,
                    footer: Vec::new(),
                    scroll: 0,
                },
                "Enter send · Esc cancel",
                None,
            )
        }
        ModalState::New {
            to,
            body,
            focus,
            error,
        } => {
            let max_w = 68u16;
            let cw = modal_content_width(area, max_w);
            let (base, muted, accent) = modal_content_styles(Color::Cyan);
            let fail = Style::default().fg(pal.fail_fg);
            let mut lines = render_input_line("To", to, *focus == NewField::To, cw, base, muted, accent);
            lines.push(Line::raw(""));
            lines.extend(render_input_line(
                "Message",
                body,
                *focus == NewField::Body,
                cw,
                base,
                muted,
                accent,
            ));
            if let Some(err) = error {
                lines.push(Line::raw(""));
                lines.push(Line::styled(format!("✘ {err}"), fail));
            }
            modal::draw_dialog(
                f,
                area,
                Modal {
                    title: "New SMS",
                    tone: Color::Cyan,
                    max_width: max_w,
                    body: lines,
                    footer: Vec::new(),
                    scroll: 0,
                },
                "Tab field · Enter send · Esc cancel",
                None,
            )
        }
        ModalState::ConfirmDelete {
            id,
            number,
            ts,
            snippet,
            sent,
        } => {
            let (base, muted, accent) = modal_content_styles(Color::Red);
            let dir = if *sent { "↑ to" } else { "↓ from" };
            let mut lines = vec![
                Line::styled(
                    format!("Delete SMS #{id} ({dir} {number})?"),
                    base.add_modifier(Modifier::BOLD),
                ),
            ];
            if !ts.is_empty() {
                lines.push(Line::styled(ts.clone(), muted));
            } else if *sent {
                lines.push(Line::styled(NO_TIMESTAMP_LABEL.to_owned(), muted));
            }
            if !snippet.is_empty() {
                lines.push(Line::raw(""));
                lines.push(Line::styled(format!("“{snippet}”"), accent));
            }
            modal::draw_dialog(
                f,
                area,
                Modal {
                    title: "Confirm delete",
                    tone: Color::Red,
                    max_width: 60,
                    body: lines,
                    footer: Vec::new(),
                    scroll: 0,
                },
                "Enter/y delete · Esc cancel",
                None,
            )
        }
        ModalState::Help { scroll } => {
            let max_w = 72u16;
            let cw = modal_content_width(area, max_w);
            let (base, muted, accent) = modal_content_styles(Color::Cyan);
            let lines = build_help_lines(cw, base, muted, accent);
            modal::draw_dialog(
                f,
                area,
                Modal {
                    title: "Keyboard Shortcuts",
                    tone: Color::Cyan,
                    max_width: max_w,
                    body: lines,
                    footer: Vec::new(),
                    scroll: *scroll,
                },
                "Esc/?/q close",
                None,
            )
        }
    };
    (painted.hits, Some(painted.popup), painted.max_scroll)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modem::{LoadResult, Msg, SmsBackend};
    use crate::ui::palette::TerminalTone;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::sync::Arc;
    use std::time::Instant;

    struct StaticBackend(Vec<Thread>);
    impl SmsBackend for StaticBackend {
        fn load(&self) -> Result<LoadResult, String> {
            Ok(LoadResult {
                threads: self.0.clone(),
                all_ids: Vec::new(),
                modem: "/org/freedesktop/ModemManager1/Modem/0".into(),
                failed_fetches: 0,
                drain_enabled: true,
                sync_stats: None,
            })
        }
        fn send(&self, _: &str, _: &str) -> Result<String, String> {
            Ok("ok".into())
        }
        fn delete(&self, _: i64) -> Result<(), String> {
            Ok(())
        }
    }

    fn many_messages(count: usize) -> Vec<Thread> {
        let messages = (1..=count)
            .map(|i| Msg {
                id: i as i64,
                number: "10086".into(),
                ts: format!("2026-12-01 10:{:02}", i % 60),
                text: format!("message number {i}"),
                sent: i % 2 == 0,
            })
            .collect();
        vec![Thread {
            number: "10086".into(),
            messages,
            last_id: count as i64,
        }]
    }

    fn row_text(buf: &ratatui::buffer::Buffer, y: u16) -> String {
        let mut s = String::new();
        let mut x = 0;
        while x < buf.area.width {
            let sym = buf[(x, y)].symbol();
            s.push_str(sym);
            x += (display_width(sym) as u16).max(1);
        }
        s
    }

    #[test]
    fn renders_open_split_with_divider_scrollbar_and_no_border_boxes() {
        palette::testing::with_palette(true, TerminalTone::Dark, || {
            let backend = Arc::new(StaticBackend(many_messages(20)));
            let mut app = App::new(backend);
            app.start_initial_load();
            for _ in 0..50 {
                app.tick(Instant::now());
                if !app.worker.is_busy() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            app.focus = Focus::Conversation;
            let mut term = Terminal::new(TestBackend::new(90, 20)).unwrap();
            term.draw(|f| draw(f, &mut app)).unwrap();
            let buf = term.backend().buffer();
            let all: Vec<String> = (0..20).map(|y| row_text(buf, y)).collect();
            let joined = all.join("\n");
            assert!(joined.contains('┴'), "expected bottom junction:\n{joined}");
            assert!(joined.contains('┃'), "expected scrollbar thumb:\n{joined}");
            assert!(!joined.contains("Ctrl-C"), "must not advertise Ctrl-C:\n{joined}");
            // Selecting panes must be strictly disjoint around the divider.
            assert!(app.frame.left_pane.right() < app.frame.right_pane.x);
        });
    }

    #[test]
    fn conversation_scrolls_to_keep_selected_message_visible() {
        let backend = Arc::new(StaticBackend(many_messages(18)));
        let mut app = App::new(backend);
        app.start_initial_load();
        for _ in 0..50 {
            app.tick(Instant::now());
            if !app.worker.is_busy() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        app.focus = Focus::Conversation;
        app.mi = 17; // newest message at bottom of fixed oldest-first list

        let mut term = Terminal::new(TestBackend::new(80, 14)).unwrap();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let buf = term.backend().buffer();
        let joined = (0..14).map(|y| row_text(buf, y)).collect::<Vec<_>>().join("\n");
        assert!(joined.contains("message number 18"), "newest message not scrolled into view:\n{joined}");
        assert!(app.msg_scroll > 0);

        // Moving selection back to oldest message scrolls back to top.
        app.mi = 0;
        term.draw(|f| draw(f, &mut app)).unwrap();
        let joined_top = (0..14)
            .map(|y| row_text(term.backend().buffer(), y))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined_top.contains("message number 1\n") || joined_top.contains("message number 1 "), "oldest message not scrolled into view:\n{joined_top}");
        assert_eq!(app.msg_scroll, 0);
    }

    #[test]
    fn immediate_refresh_status_renders_while_backend_is_blocked() {
        struct BlockedBackend;
        impl SmsBackend for BlockedBackend {
            fn load(&self) -> Result<LoadResult, String> {
                std::thread::sleep(std::time::Duration::from_millis(250));
                Ok(LoadResult {
                    threads: Vec::new(),
                    all_ids: Vec::new(),
                    modem: "/org/freedesktop/ModemManager1/Modem/0".into(),
                    failed_fetches: 0,
                    drain_enabled: true,
                    sync_stats: None,
                })
            }
            fn send(&self, _: &str, _: &str) -> Result<String, String> {
                Ok("ok".into())
            }
            fn delete(&self, _: i64) -> Result<(), String> {
                Ok(())
            }
        }
        let mut app = App::new(Arc::new(BlockedBackend));
        app.request_refresh(true);
        let mut term = Terminal::new(TestBackend::new(80, 16)).unwrap();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let buf = term.backend().buffer();
        let rule_y = (0..16)
            .find(|&y| row_text(buf, y).contains('─'))
            .expect("bottom horizontal rule");
        for y in 0..rule_y {
            assert!(
                !row_text(buf, y).contains("Refreshing…"),
                "status leaked above rule at row {y}: {:?}",
                row_text(buf, y)
            );
        }
        let below = ((rule_y + 1)..16)
            .map(|y| row_text(buf, y))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(below.contains("Refreshing…"), "expected immediate status below rule: {below:?}");
    }

    #[test]
    fn uses_up_down_direction_arrows_and_shows_sort_only_on_conversations_pane() {
        palette::testing::with_no_color(false, || {
            palette::testing::with_palette(true, TerminalTone::Dark, || {
                let mut threads = many_messages(4);
                // Make the latest sent message lack a timestamp to verify honest fallback labels.
                threads[0].messages[3].ts.clear();
                let backend = Arc::new(StaticBackend(threads));
                let mut app = App::new(backend);
                app.start_initial_load();
                for _ in 0..50 {
                    app.tick(Instant::now());
                    if !app.worker.is_busy() {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                app.focus = Focus::Conversation;
                let mut term = Terminal::new(TestBackend::new(96, 22)).unwrap();
                term.draw(|f| draw(f, &mut app)).unwrap();
                let buf = term.backend().buffer();
                let rows: Vec<String> = (0..22).map(|y| row_text(buf, y)).collect();
                let joined = rows.join("\n");

                // Direction arrows use ↑/↓, never →/←.
                assert!(joined.contains("you ↑"), "missing sent arrow:\n{joined}");
                assert!(joined.contains("↓ sim"), "missing received arrow:\n{joined}");
                assert!(!joined.contains('→') && !joined.contains('←'), "leftover horizontal arrow:\n{joined}");

                // Honest fallback for sent SMS without timestamp (never bare "sent").
                assert!(joined.contains("no timestamp   you ↑"), "missing sent fallback label:\n{joined}");
                assert!(joined.contains("no time"), "missing compact left-pane fallback label:\n{joined}");

                // Left header shows conversation sort direction; right header shows ONLY msg count.
                let div_x = (0..96)
                    .find(|&x| buf[(x, 0)].symbol() == "│")
                    .expect("divider col") as usize;
                let left_header: String = (0..div_x).map(|x| buf[(x as u16, 0)].symbol()).collect();
                let right_header: String = ((div_x + 1)..96).map(|x| buf[(x as u16, 0)].symbol()).collect();
                assert!(left_header.contains("newest ▼"), "left header missing sort indicator: {left_header:?}");
                assert!(right_header.contains("4 msgs"), "right header missing count: {right_header:?}");
                assert!(
                    !right_header.contains("newest")
                        && !right_header.contains("oldest")
                        && !right_header.contains('▼')
                        && !right_header.contains('▲'),
                    "right header must not show sort indicator: {right_header:?}"
                );

                // Messages inside the right pane are fixed oldest-first (msg 1 above msg 4).
                let right_pane_text: String = (1..20)
                    .map(|y| {
                        ((div_x + 1)..96)
                            .map(|x| buf[(x as u16, y)].symbol())
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let pos1 = right_pane_text.find("message number 1").expect("msg 1 visible");
                let pos4 = right_pane_text.find("message number 4").expect("msg 4 visible");
                assert!(pos1 < pos4, "messages must be oldest-first:\n{right_pane_text}");

                // Unified bottom bar below rule holds ONLY essential shortcuts on left and status on right.
                let rule_y = (0..22)
                    .find(|&y| row_text(buf, y).contains('─'))
                    .expect("horizontal divider");
                assert_eq!(rule_y, 20, "expected single-row unified footer below rule");
                let footer = &rows[21];
                assert!(footer.contains("q quit"), "{footer:?}");
                assert!(footer.contains("Ctrl-N new"), "{footer:?}");
                assert!(footer.contains("Ctrl-R refresh"), "{footer:?}");
                assert!(footer.contains("? help"), "{footer:?}");
                assert!(footer.contains("auto-refresh 15s"), "{footer:?}");
                assert!(!footer.contains("s sort"), "non-essential shortcut leaked to footer: {footer:?}");
                assert!(!footer.contains("r reply"), "message action leaked to footer: {footer:?}");
                assert!(!footer.contains("Ctrl-D delete"), "message action leaked to footer: {footer:?}");
                assert!(!footer.contains("y copy"), "message action leaked to footer: {footer:?}");
                // Nothing above the horizontal rule may contain status / auto-refresh text.
                for (y, row) in rows.iter().enumerate().take(rule_y as usize) {
                    assert!(!row.contains("auto-refresh"), "status leaked above rule at row {y}: {row:?}");
                }

                // Inline SealCrypt-style chips appear directly under the focused message.
                let pal = UiPalette::for_env(true, TerminalTone::Dark);
                assert!(joined.contains(" y copy ") && joined.contains(" r reply ") && joined.contains(" Ctrl-D delete "), "{joined}");
                let (copy_rect, _) = app
                    .frame
                    .msg_action_hits
                    .iter()
                    .find(|(_, act)| *act == MsgAction::Copy)
                    .expect("copy chip hit");
                assert_eq!(buf[(copy_rect.x, copy_rect.y)].fg, pal.keycap_fg);
                assert_eq!(buf[(copy_rect.x, copy_rect.y)].bg, pal.keycap_bg);

                // Toggle conversation sort order -> left header switches to oldest ▲; right header stays fixed; footer stays minimal.
                app.toggle_sort();
                term.draw(|f| draw(f, &mut app)).unwrap();
                let buf = term.backend().buffer();
                let left_header: String = (0..div_x).map(|x| buf[(x as u16, 0)].symbol()).collect();
                let right_header: String = ((div_x + 1)..96).map(|x| buf[(x as u16, 0)].symbol()).collect();
                let footer = row_text(buf, 21);
                assert!(left_header.contains("oldest ▲"), "{left_header:?}");
                assert!(footer.contains("? help"), "{footer:?}");
                assert!(!right_header.contains('▲') && !right_header.contains('▼'), "{right_header:?}");

                // When Threads pane is focused, inline message chips disappear.
                app.focus = Focus::Threads;
                term.draw(|f| draw(f, &mut app)).unwrap();
                assert!(app.frame.msg_action_hits.iter().next().is_none());

                // ConfirmDelete modal uses ↑/↓ direction arrows and displays no timestamp fallback.
                app.modal = Some(ModalState::ConfirmDelete {
                    id: 4,
                    number: "10086".into(),
                    ts: String::new(),
                    snippet: "hi".into(),
                    sent: true,
                });
                term.draw(|f| draw(f, &mut app)).unwrap();
                let modal_text = (0..22)
                    .map(|y| row_text(term.backend().buffer(), y))
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(modal_text.contains("↑ to 10086"), "{modal_text}");
                assert!(modal_text.contains(NO_TIMESTAMP_LABEL), "{modal_text}");
                assert!(!modal_text.contains('→') && !modal_text.contains('←'), "{modal_text}");
            });
        });
    }

    #[test]
    fn selected_rows_keep_explicit_high_contrast_colors_and_full_no_color_reverse() {
        let backend = Arc::new(StaticBackend(many_messages(2)));
        let mut app = App::new(backend);
        app.start_initial_load();
        for _ in 0..50 {
            app.tick(Instant::now());
            if !app.worker.is_busy() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        for is_256 in [true, false] {
            for tone in [TerminalTone::Dark, TerminalTone::Light, TerminalTone::Unknown] {
                palette::testing::with_palette(is_256, tone, || {
                    palette::testing::with_no_color(false, || {
                        let pal = UiPalette::for_env(is_256, tone);
                        let mut term = Terminal::new(TestBackend::new(84, 16)).unwrap();
                        app.focus = Focus::Threads;
                        term.draw(|f| draw(f, &mut app)).unwrap();
                        let buf = term.backend().buffer();
                        // Focused left thread item and unfocused right message both use explicit selection bg/fg.
                        let (t_rect, _) = app.frame.thread_hits.iter().next().unwrap();
                        let (m_rect, _) = app.frame.msg_hits.iter().find(|(_, i)| *i == app.mi).unwrap();
                        let t_cell = &buf[(t_rect.x + 2, t_rect.y)];
                        assert_eq!(t_cell.fg, pal.sel_fg);
                        assert_eq!(t_cell.bg, pal.sel_bg);
                        let m_cell = (m_rect.x + 2..m_rect.right().saturating_sub(2))
                            .map(|x| &buf[(x, m_rect.y + 1)])
                            .find(|c| !c.skip && !c.symbol().trim().is_empty())
                            .expect("non-space body cell");
                        assert_eq!(m_cell.bg, pal.sel_bg_inactive);
                        assert_eq!(m_cell.fg, pal.selected_sent_fg(false));
                    });
                });
            }
        }

        // NO_COLOR: focused row reverses entire width including gap spaces.
        palette::testing::with_palette(true, TerminalTone::Dark, || {
            palette::testing::with_no_color(true, || {
                let mut term = Terminal::new(TestBackend::new(84, 16)).unwrap();
                app.focus = Focus::Threads;
                term.draw(|f| draw(f, &mut app)).unwrap();
                let buf = term.backend().buffer();
                let (t_rect, _) = app.frame.thread_hits.iter().next().unwrap();
                for x in t_rect.x..t_rect.right() {
                    assert!(
                        buf[(x, t_rect.y)].modifier.contains(Modifier::REVERSED),
                        "expected full-width reverse at x={x} in NO_COLOR"
                    );
                }
                app.focus = Focus::Conversation;
                term.draw(|f| draw(f, &mut app)).unwrap();
                let buf = term.backend().buffer();
                let (m_rect, _) = app.frame.msg_hits.iter().find(|(_, i)| *i == app.mi).unwrap();
                for x in m_rect.x..m_rect.right() {
                    assert!(
                        buf[(x, m_rect.y + 1)].modifier.contains(Modifier::REVERSED),
                        "expected full-width message body reverse at x={x} in NO_COLOR"
                    );
                }
            });
        });
    }

    #[test]
    fn focused_right_pane_message_and_drag_selection_have_high_contrast_in_all_palettes() {
        fn xterm_rgb(color: Color) -> Option<(u8, u8, u8)> {
            let idx = match color {
                Color::Black => 0,
                Color::Red => 1,
                Color::Green => 2,
                Color::Yellow => 3,
                Color::Blue => 4,
                Color::Magenta => 5,
                Color::Cyan => 6,
                Color::Gray => 7,
                Color::DarkGray => 8,
                Color::LightRed => 9,
                Color::LightGreen => 10,
                Color::LightYellow => 11,
                Color::LightBlue => 12,
                Color::LightMagenta => 13,
                Color::LightCyan => 14,
                Color::White => 15,
                Color::Indexed(i) => i,
                _ => return None,
            };
            if idx < 16 {
                const TABLE: [(u8, u8, u8); 16] = [
                    (0, 0, 0),
                    (128, 0, 0),
                    (0, 128, 0),
                    (128, 128, 0),
                    (0, 0, 128),
                    (128, 0, 128),
                    (0, 128, 128),
                    (192, 192, 192),
                    (128, 128, 128),
                    (255, 0, 0),
                    (0, 255, 0),
                    (255, 255, 0),
                    (0, 0, 255),
                    (255, 0, 255),
                    (0, 255, 255),
                    (255, 255, 255),
                ];
                return Some(TABLE[usize::from(idx)]);
            }
            if idx < 232 {
                const STEPS: [u8; 6] = [0, 95, 135, 175, 215, 255];
                let i = usize::from(idx - 16);
                return Some((STEPS[i / 36], STEPS[(i / 6) % 6], STEPS[i % 6]));
            }
            let v = 8 + (idx - 232) * 10;
            Some((v, v, v))
        }

        fn ratio_rgb(a: (u8, u8, u8), b: (u8, u8, u8)) -> f64 {
            let rel_lum = |(r, g, b): (u8, u8, u8)| {
                let chan = |c: u8| {
                    let s = f64::from(c) / 255.0;
                    if s <= 0.03928 {
                        s / 12.92
                    } else {
                        ((s + 0.055) / 1.055).powf(2.4)
                    }
                };
                0.2126 * chan(r) + 0.7152 * chan(g) + 0.0722 * chan(b)
            };
            let (l1, l2) = (rel_lum(a), rel_lum(b));
            let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
            (hi + 0.05) / (lo + 0.05)
        }

        let assert_cell_contrast = |buf: &ratatui::buffer::Buffer,
                                    rect: Rect,
                                    tone: TerminalTone,
                                    min_ratio: f64,
                                    ctx: &str| {
            let assumed_pairs: &[(Color, Color)] = match tone {
                TerminalTone::Light => &[(Color::Black, Color::White)],
                TerminalTone::Dark => &[(Color::White, Color::Black)],
                // Unknown must remain legible on BOTH light cream and dark terminals.
                TerminalTone::Unknown => &[
                    (Color::Black, Color::White),
                    (Color::White, Color::Black),
                ],
            };
            let mut checked = 0usize;
            for y in rect.y..rect.bottom() {
                for x in rect.x..rect.right() {
                    let cell = &buf[(x, y)];
                    if cell.skip || cell.symbol().trim().is_empty() {
                        continue;
                    }
                    checked += 1;
                    assert_ne!(
                        cell.fg,
                        Color::Reset,
                        "{ctx}: Reset fg on cell {:?} at ({x},{y}) with bg={:?}",
                        cell.symbol(),
                        cell.bg
                    );
                    assert_ne!(
                        cell.bg,
                        Color::Reset,
                        "{ctx}: Reset bg on cell {:?} at ({x},{y}) with fg={:?}",
                        cell.symbol(),
                        cell.fg
                    );
                    assert!(
                        !cell.modifier.contains(Modifier::REVERSED),
                        "{ctx}: unexpected REVERSED at ({x},{y}) in color mode"
                    );
                    for &(def_fg, def_bg) in assumed_pairs {
                        let fg = if cell.fg == Color::Reset { def_fg } else { cell.fg };
                        let bg = if cell.bg == Color::Reset { def_bg } else { cell.bg };
                        let r = ratio_rgb(xterm_rgb(fg).unwrap(), xterm_rgb(bg).unwrap());
                        assert!(
                            r >= min_ratio,
                            "{ctx}: contrast {r:.2}:1 < {min_ratio:.1}:1 at ({x},{y}) sym={:?} fg={fg:?} bg={bg:?}",
                            cell.symbol()
                        );
                    }
                }
            }
            assert!(checked > 0, "{ctx}: expected non-space text cells inside {rect:?}");
        };

        let threads = vec![Thread {
            number: "+8618001035293".into(),
            last_id: 2,
            messages: vec![
                Msg {
                    id: 1,
                    number: "+8618001035293".into(),
                    ts: "2026-11-14 11:52:20+08".into(),
                    text: "Incoming body text for contrast check".into(),
                    sent: false,
                },
                Msg {
                    id: 2,
                    number: "+8618001035293".into(),
                    ts: "2026-11-14 11:55:00+08".into(),
                    text: "Outgoing reply text for contrast check".into(),
                    sent: true,
                },
            ],
        }];

        for is_256 in [true, false] {
            for tone in [TerminalTone::Light, TerminalTone::Dark, TerminalTone::Unknown] {
                palette::testing::with_palette(is_256, tone, || {
                    palette::testing::with_no_color(false, || {
                        let mut app = App::new(Arc::new(StaticBackend(threads.clone())));
                        app.start_initial_load();
                        for _ in 0..50 {
                            app.tick(Instant::now());
                            if !app.worker.is_busy() {
                                break;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        app.focus = Focus::Conversation;

                        for msg_idx in [0usize, 1usize] {
                            app.mi = msg_idx;
                            let mut term = Terminal::new(TestBackend::new(90, 20)).unwrap();
                            term.draw(|f| draw(f, &mut app)).unwrap();
                            let buf = term.backend().buffer();
                            let (m_rect, _) = app
                                .frame
                                .msg_hits
                                .iter()
                                .find(|(_, i)| *i == msg_idx)
                                .expect("selected message hit");
                            let is_sent = app.selected_msg().unwrap().sent;
                            let header_row = m_rect.y;
                            let body_rect = Rect::new(
                                m_rect.x + 2,
                                m_rect.y + 1,
                                m_rect.width.saturating_sub(4),
                                m_rect.height.saturating_sub(1),
                            );
                            let min_r = if is_sent && is_256 && tone == TerminalTone::Light {
                                4.5
                            } else {
                                7.0
                            };
                            assert_cell_contrast(
                                buf,
                                body_rect,
                                tone,
                                min_r,
                                &format!("focused body is_256={is_256} tone={tone:?} sent={is_sent}"),
                            );
                            // Header must preserve explicit muted fg (never silently dropped to Reset).
                            let header_cell = (m_rect.x..m_rect.right())
                                .map(|x| &buf[(x, header_row)])
                                .find(|c| !c.skip && !c.symbol().trim().is_empty())
                                .expect("header glyph");
                            assert_ne!(
                                header_cell.fg,
                                Color::Reset,
                                "header fg dropped for is_256={is_256} tone={tone:?}"
                            );
                        }

                        // Mouse-drag selection over both right and left panes must stay >= 7:1.
                        let mut term = Terminal::new(TestBackend::new(90, 20)).unwrap();
                        term.draw(|f| draw(f, &mut app)).unwrap();
                        let panes = [app.frame.left_pane, app.frame.right_pane];
                        for (pane_name, pane) in [("left", panes[0]), ("right", panes[1])] {
                            app.selection.resized();
                            term.draw(|f| draw(f, &mut app)).unwrap();
                            let down = crossterm::event::MouseEvent {
                                kind: crossterm::event::MouseEventKind::Down(
                                    crossterm::event::MouseButton::Left,
                                ),
                                column: pane.x,
                                row: pane.y,
                                modifiers: crossterm::event::KeyModifiers::NONE,
                            };
                            let drag = crossterm::event::MouseEvent {
                                kind: crossterm::event::MouseEventKind::Drag(
                                    crossterm::event::MouseButton::Left,
                                ),
                                column: pane.x + pane.width.saturating_sub(1),
                                row: pane.y + 2.min(pane.height.saturating_sub(1)),
                                modifiers: crossterm::event::KeyModifiers::NONE,
                            };
                            app.selection.handle_mouse_with(down, |_| true);
                            app.selection.handle_mouse_with(drag, |_| true);
                            term.draw(|f| draw(f, &mut app)).unwrap();
                            let drag_rect =
                                Rect::new(pane.x, pane.y, pane.width, 3.min(pane.height));
                            assert_cell_contrast(
                                term.backend().buffer(),
                                drag_rect,
                                tone,
                                7.0,
                                &format!("drag {pane_name} is_256={is_256} tone={tone:?}"),
                            );
                        }
                        app.selection.clear();
                    });
                });
            }
        }

        // NO_COLOR: focused message body uses REVERSED and strips all explicit colors.
        palette::testing::with_palette(true, TerminalTone::Unknown, || {
            palette::testing::with_no_color(true, || {
                let mut app = App::new(Arc::new(StaticBackend(threads)));
                app.start_initial_load();
                for _ in 0..50 {
                    app.tick(Instant::now());
                    if !app.worker.is_busy() {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                app.focus = Focus::Conversation;
                let mut term = Terminal::new(TestBackend::new(90, 20)).unwrap();
                term.draw(|f| draw(f, &mut app)).unwrap();
                let buf = term.backend().buffer();
                let (m_rect, _) = app.frame.msg_hits.iter().find(|(_, i)| *i == app.mi).unwrap();
                for y in (m_rect.y + 1)..m_rect.bottom() {
                    for x in m_rect.x..m_rect.right() {
                        let c = &buf[(x, y)];
                        assert_eq!(c.fg, Color::Reset);
                        assert_eq!(c.bg, Color::Reset);
                        assert!(c.modifier.contains(Modifier::REVERSED));
                    }
                }
            });
        });
    }

    #[test]
    fn tiny_terminal_draws_without_panicking_in_all_modes() {
        let backend = Arc::new(StaticBackend(many_messages(2)));
        let mut app = App::new(backend);
        app.start_initial_load();
        for _ in 0..50 {
            app.tick(Instant::now());
            if !app.worker.is_busy() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        for focus in [Focus::Threads, Focus::Conversation] {
            app.focus = focus;
            for (w, h) in [(10, 4), (24, 8), (53, 14), (80, 24)] {
                for is_256 in [false, true] {
                    for no_color in [false, true] {
                        palette::testing::with_palette(is_256, TerminalTone::Light, || {
                            palette::testing::with_no_color(no_color, || {
                                let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
                                term.draw(|f| draw(f, &mut app)).unwrap();
                                app.modal = Some(ModalState::Reply {
                                    number: "10086".into(),
                                    body: TextInput::new(),
                                    error: Some("err".into()),
                                });
                                term.draw(|f| draw(f, &mut app)).unwrap();
                                app.modal = Some(ModalState::New {
                                    to: TextInput::new(),
                                    body: TextInput::new(),
                                    focus: NewField::To,
                                    error: None,
                                });
                                term.draw(|f| draw(f, &mut app)).unwrap();
                                app.modal = Some(ModalState::ConfirmDelete {
                                    id: 1,
                                    number: "10086".into(),
                                    ts: "2026-12-01 10:01".into(),
                                    snippet: "message number 1".into(),
                                    sent: false,
                                });
                                term.draw(|f| draw(f, &mut app)).unwrap();
                                app.modal = Some(ModalState::Help { scroll: 0 });
                                term.draw(|f| draw(f, &mut app)).unwrap();
                                app.modal = None;
                            });
                        });
                    }
                }
            }
        }
    }

    #[test]
    fn unified_footer_never_overflows_above_divider_across_widths_and_states() {
        let backend = Arc::new(StaticBackend(many_messages(4)));
        let mut app = App::new(backend);
        app.start_initial_load();
        for _ in 0..50 {
            app.tick(Instant::now());
            if !app.worker.is_busy() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let t0 = Instant::now();

        for (w, h, expect_single_row) in [(100, 20, true), (80, 20, true), (48, 20, false), (28, 16, false)] {
            app.drain_enabled = true;
            app.show_toast(ToastKind::Ok, "✓ refreshed · 1 conversations", t0);
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            term.draw(|f| draw(f, &mut app)).unwrap();
            let buf = term.backend().buffer();
            let rule_y = (0..h)
                .find(|&y| row_text(buf, y).contains('─'))
                .expect("horizontal divider");
            let above = (0..rule_y)
                .map(|y| row_text(buf, y))
                .collect::<Vec<_>>()
                .join("\n");
            let below = ((rule_y + 1)..h)
                .map(|y| row_text(buf, y))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(!above.contains("refreshed"), "toast leaked above rule at {w}x{h}:\n{above}");
            assert!(!above.contains("auto-refresh"), "idle status leaked above rule at {w}x{h}:\n{above}");
            assert!(below.contains("q quit"), "missing q quit below rule at {w}x{h}:\n{below}");
            assert!(below.contains("? help"), "missing ? help below rule at {w}x{h}:\n{below}");
            assert!(below.contains("refreshed"), "missing toast below rule at {w}x{h}:\n{below}");
            assert!(
                app.frame.hint_hits.iter().any(|(_, c)| *c == KeyCode::Char('?')),
                "missing clickable '? help' hit target at {w}x{h}"
            );
            if expect_single_row {
                assert_eq!(h - rule_y - 1, 1, "expected 1-row footer at {w}x{h}");
            } else {
                assert!(h - rule_y > 2, "expected wrapped footer at {w}x{h}");
            }

            // Also verify --no-drain indicator stays strictly below the divider.
            app.toast = None;
            app.drain_enabled = false;
            term.draw(|f| draw(f, &mut app)).unwrap();
            let buf = term.backend().buffer();
            let rule_y = (0..h)
                .find(|&y| row_text(buf, y).contains('─'))
                .expect("horizontal divider");
            let above = (0..rule_y)
                .map(|y| row_text(buf, y))
                .collect::<Vec<_>>()
                .join("\n");
            let below = ((rule_y + 1)..h)
                .map(|y| row_text(buf, y))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(!above.contains("no-drain"), "no-drain leaked above rule at {w}x{h}");
            assert!(below.contains("no-drain"), "missing no-drain below rule at {w}x{h}:\n{below}");
        }
    }

    #[test]
    fn help_modal_renders_all_groups_handles_narrow_and_preserves_contrast() {
        fn xterm_rgb(color: Color) -> Option<(u8, u8, u8)> {
            let idx = match color {
                Color::Black => 0,
                Color::Red => 1,
                Color::Green => 2,
                Color::Yellow => 3,
                Color::Blue => 4,
                Color::Magenta => 5,
                Color::Cyan => 6,
                Color::Gray => 7,
                Color::DarkGray => 8,
                Color::LightRed => 9,
                Color::LightGreen => 10,
                Color::LightYellow => 11,
                Color::LightBlue => 12,
                Color::LightMagenta => 13,
                Color::LightCyan => 14,
                Color::White => 15,
                Color::Indexed(i) => i,
                _ => return None,
            };
            if idx < 16 {
                const TABLE: [(u8, u8, u8); 16] = [
                    (0, 0, 0),
                    (128, 0, 0),
                    (0, 128, 0),
                    (128, 128, 0),
                    (0, 0, 128),
                    (128, 0, 128),
                    (0, 128, 128),
                    (192, 192, 192),
                    (128, 128, 128),
                    (255, 0, 0),
                    (0, 255, 0),
                    (255, 255, 0),
                    (0, 0, 255),
                    (255, 0, 255),
                    (0, 255, 255),
                    (255, 255, 255),
                ];
                return Some(TABLE[usize::from(idx)]);
            }
            if idx < 232 {
                const STEPS: [u8; 6] = [0, 95, 135, 175, 215, 255];
                let i = usize::from(idx - 16);
                return Some((STEPS[i / 36], STEPS[(i / 6) % 6], STEPS[i % 6]));
            }
            let v = 8 + (idx - 232) * 10;
            Some((v, v, v))
        }

        fn ratio_rgb(a: (u8, u8, u8), b: (u8, u8, u8)) -> f64 {
            let rel_lum = |(r, g, b): (u8, u8, u8)| {
                let chan = |c: u8| {
                    let s = f64::from(c) / 255.0;
                    if s <= 0.03928 {
                        s / 12.92
                    } else {
                        ((s + 0.055) / 1.055).powf(2.4)
                    }
                };
                0.2126 * chan(r) + 0.7152 * chan(g) + 0.0722 * chan(b)
            };
            let (l1, l2) = (rel_lum(a), rel_lum(b));
            let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
            (hi + 0.05) / (lo + 0.05)
        }

        let backend = Arc::new(StaticBackend(many_messages(2)));
        let mut app = App::new(backend);
        app.start_initial_load();
        for _ in 0..50 {
            app.tick(Instant::now());
            if !app.worker.is_busy() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        app.modal = Some(ModalState::Help { scroll: 0 });

        // Wide terminal: all shortcut groups and footer close hint are visible at once.
        palette::testing::with_no_color(false, || {
            for tone in [TerminalTone::Dark, TerminalTone::Light, TerminalTone::Unknown] {
                palette::testing::with_palette(true, tone, || {
                    let pal = UiPalette::for_env(true, tone);
                    let mut term = Terminal::new(TestBackend::new(90, 44)).unwrap();
                    term.draw(|f| draw(f, &mut app)).unwrap();
                    let buf = term.backend().buffer();
                    let all = (0..44)
                        .map(|y| row_text(buf, y))
                        .collect::<Vec<_>>()
                        .join("\n");
                    for expected in [
                        "Keyboard Shortcuts",
                        "Global",
                        "Navigation",
                        "Conversations",
                        "Message Actions",
                        "Modals / Compose",
                        "Mouse",
                        "Ctrl-N",
                        "Ctrl-R / F5",
                        "Ctrl-D",
                        "Esc/?/q close",
                        "Click outside",
                    ] {
                        assert!(all.contains(expected), "tone={tone:?} missing {expected:?}:\n{all}");
                    }

                    // Every non-space text cell inside the rounded modal popup must meet >= 4.5:1 contrast.
                    let popup = app.frame.modal_popup.expect("help popup rect");
                    let mut checked = 0usize;
                    for y in (popup.y + 1)..popup.bottom().saturating_sub(1) {
                        for x in (popup.x + 2)..popup.right().saturating_sub(2) {
                            let c = &buf[(x, y)];
                            if c.skip || c.symbol().trim().is_empty() {
                                continue;
                            }
                            if matches!(c.symbol(), "╭" | "╮" | "╰" | "╯" | "─" | "│") {
                                continue;
                            }
                            checked += 1;
                            assert_eq!(c.bg, pal.surface_elevated, "tone={tone:?} unexpected modal bg at ({x},{y})");
                            assert_ne!(c.fg, Color::Reset, "tone={tone:?} Reset fg at ({x},{y})");
                            let r = ratio_rgb(xterm_rgb(c.fg).unwrap(), xterm_rgb(c.bg).unwrap());
                            assert!(
                                r >= 4.5,
                                "tone={tone:?} help modal contrast {r:.2}:1 < 4.5:1 at ({x},{y}) sym={:?} fg={:?} bg={:?}",
                                c.symbol(),
                                c.fg,
                                c.bg
                            );
                        }
                    }
                    assert!(checked > 40, "expected checked text cells inside help modal, got {checked}");
                });
            }
        });

        // Narrow terminal (40x18): scrollable rounded modal keeps close hint pinned & never panics.
        palette::testing::with_palette(true, TerminalTone::Dark, || {
            let mut term = Terminal::new(TestBackend::new(40, 18)).unwrap();
            term.draw(|f| draw(f, &mut app)).unwrap();
            assert!(app.frame.modal_max_scroll > 0);
            let buf = term.backend().buffer();
            let all = (0..18)
                .map(|y| row_text(buf, y))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(all.contains("Esc/?/q close"), "narrow help missing close hint:\n{all}");
            assert!(all.contains("↑/↓"), "narrow help missing scroll hint:\n{all}");
        });

        // NO_COLOR mode strips explicit colors inside the help modal.
        palette::testing::with_palette(true, TerminalTone::Dark, || {
            palette::testing::with_no_color(true, || {
                let mut term = Terminal::new(TestBackend::new(90, 44)).unwrap();
                term.draw(|f| draw(f, &mut app)).unwrap();
                let buf = term.backend().buffer();
                let popup = app.frame.modal_popup.expect("help popup rect");
                for y in popup.y..popup.bottom() {
                    for x in popup.x..popup.right() {
                        assert_eq!(buf[(x, y)].fg, Color::Reset);
                        assert_eq!(buf[(x, y)].bg, Color::Reset);
                    }
                }
            });
        });
    }
}
