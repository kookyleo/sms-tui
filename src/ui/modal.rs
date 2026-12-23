//! Shared modal dialog renderer and click hit-map.
//!
//! Adapted from SealCrypt's `chrome::modal` and `chrome::hit`:
//! - Full-screen dimmed scrim so background panes step back cleanly.
//! - Elevated surface card + offset 2x1 drop shadow on 256-color terminals;
//!   clean rounded frame on 16-color terminals.
//! - Wide CJK character clearance along popup/shadow left edges.
//! - Adaptive roomy/compact layout with pinned footer and clickable key hints.

use crossterm::event::KeyCode;
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Margin, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph};
use std::ops::Range;

use super::palette::{self, UiPalette};
use super::wrap::{display_width, wrap_lines};

/// Separator between key hints across footer and dialogs.
pub const HINT_SEP: &str = " · ";

/// Click targets recorded during one frame; topmost (last-pushed) wins.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HitMap<A> {
    hits: Vec<(Rect, A)>,
}

impl<A> Default for HitMap<A> {
    fn default() -> Self {
        Self { hits: Vec::new() }
    }
}

impl<A: Copy> HitMap<A> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, rect: Rect, act: A) {
        if !rect.is_empty() {
            self.hits.push((rect, act));
        }
    }

    pub fn at(&self, col: u16, row: u16) -> Option<A> {
        let at = Position::new(col, row);
        self.hits
            .iter()
            .rev()
            .find(|(r, _)| r.contains(at))
            .map(|(_, a)| *a)
    }

    pub fn append(&mut self, other: HitMap<A>) {
        self.hits.extend(other.hits);
    }

    #[cfg(test)]
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &(Rect, A)> {
        self.hits.iter()
    }
}

/// Map a key hint segment to its keyboard action, excluding destructive/quit keys.
pub fn hint_key(hint: &str) -> Option<KeyCode> {
    let token = hint.split_whitespace().next()?;
    match token {
        "Enter" | "Enter/y" | "y/Enter" => Some(KeyCode::Enter),
        "Esc" | "Esc/?/q" => Some(KeyCode::Esc),
        "Tab" => Some(KeyCode::Tab),
        "F5" => Some(KeyCode::F(5)),
        "Ctrl-R" => Some(KeyCode::F(5)),
        "Ctrl-N" => Some(KeyCode::Char('n')),
        "?" => Some(KeyCode::Char('?')),
        "s" => Some(KeyCode::Char('s')),
        "r" => Some(KeyCode::Char('r')),
        "y" => Some(KeyCode::Char('y')),
        _ => None,
    }
}

/// Build click targets for wrapped key hint rows drawn in `area`.
pub fn wrapped_hint_hits(keys: &str, rows: &[Line<'_>], area: Rect) -> HitMap<KeyCode> {
    let mut hits = HitMap::new();
    for (r, row) in rows.iter().enumerate().take(usize::from(area.height)) {
        let text = row.to_string();
        for seg in keys.split(HINT_SEP) {
            if let (Some(k), Some(at)) = (hint_key(seg), text.find(seg)) {
                let x = area.x + display_width(&text[..at]) as u16;
                let w = (display_width(seg) as u16).min(area.right().saturating_sub(x));
                hits.push(Rect::new(x, area.y + r as u16, w, 1), k);
            }
        }
    }
    hits
}

/// Specification for one floating dialog.
pub struct Modal<'a> {
    pub title: &'a str,
    pub tone: Color,
    pub max_width: u16,
    pub body: Vec<Line<'static>>,
    pub footer: Vec<Line<'static>>,
    pub scroll: u16,
}

/// Resolved cursor coordinates relative to the popup content area.
#[derive(Clone, Copy, Debug)]
pub struct ModalCursor {
    /// Row inside `body_area` (0-indexed from top of `body`).
    pub row: u16,
    /// Column inside `body_area`.
    pub col: u16,
}

/// Result of painting a dialog.
pub struct PaintedModal {
    pub hits: HitMap<KeyCode>,
    pub popup: Rect,
    pub max_scroll: u16,
}

struct ModalLayout {
    popup: Rect,
    frame: Rect,
    padding: Padding,
    body: Vec<Line<'static>>,
    footer: Vec<Line<'static>>,
    body_area: Rect,
    footer_area: Rect,
}

impl ModalLayout {
    fn max_scroll(&self) -> u16 {
        rows(&self.body).saturating_sub(self.body_area.height)
    }
}

/// Minimum bounds needed to show a floating modal.
pub fn modal_fits(bounds: Rect) -> bool {
    bounds.width >= 24 && bounds.height >= 8
}

/// Columns available to modal content inside `bounds`.
pub fn modal_content_width(bounds: Rect, max_width: u16) -> u16 {
    inner_width(popup_width(bounds, max_width), &UiPalette::current())
}

/// Base, muted, and accent content styles without backgrounds so wrapping stays natural.
pub fn modal_content_styles(accent: Color) -> (Style, Style, Style) {
    let pal = UiPalette::current();
    (
        Style::default().fg(pal.surface_ink),
        Style::default().fg(pal.surface_muted),
        Style::default().fg(pal.accent_for(accent)),
    )
}

/// Draw a dialog with clickable `keys` appended as the last footer line.
pub fn draw_dialog(
    f: &mut Frame,
    bounds: Rect,
    mut modal: Modal<'_>,
    keys: &str,
    cursor: Option<ModalCursor>,
) -> PaintedModal {
    let muted = Style::default().fg(UiPalette::current().surface_muted);
    modal.footer.push(Line::styled(keys.to_owned(), muted));
    paint(f, bounds, modal, keys, cursor)
}

fn layout_modal(bounds: Rect, modal: &Modal<'_>, pal: &UiPalette) -> ModalLayout {
    let width = popup_width(bounds, modal.max_width);
    let inner_w = inner_width(width, pal);
    let body = wrap_lines(modal.body.clone(), inner_w);
    let mut footer = wrap_lines(modal.footer.clone(), inner_w);

    let gap = u16::from(!body.is_empty() && !footer.is_empty());
    let content = rows(&body).saturating_add(rows(&footer));
    let spacing = if pal.is_256 && !palette::no_color() { 4 } else { 2 };
    let roomy_h = content.saturating_add(gap + spacing + 2);
    let compact = roomy_h > bounds.height;
    let (height, vpad, gap) = if compact {
        (content.saturating_add(2).min(bounds.height), 0, 0)
    } else {
        (roomy_h, 1, gap)
    };
    let popup = popup_rect(bounds, width, height);
    let use_card = pal.is_256 && !palette::no_color();
    let frame = popup.inner(Margin {
        horizontal: card_margin(width, use_card),
        vertical: if use_card { vpad } else { 0 },
    });
    let hpad = frame_hpad(width, use_card);
    let padding = Padding::new(hpad, hpad, vpad, vpad);
    let inner = Block::bordered().padding(padding).inner(frame);

    let footer_max = inner.height.saturating_sub(u16::from(!body.is_empty())).max(1);
    let footer_h = rows(&footer).min(footer_max).min(inner.height);
    let drop_n = footer.len().saturating_sub(usize::from(footer_h));
    footer.drain(..drop_n);
    let footer_area = Rect::new(inner.x, inner.bottom() - footer_h, inner.width, footer_h);
    let body_area = Rect::new(
        inner.x,
        inner.y,
        inner.width,
        inner.height.saturating_sub(footer_h + gap),
    );
    ModalLayout {
        popup,
        frame,
        padding,
        body,
        footer,
        body_area,
        footer_area,
    }
}

fn paint(
    f: &mut Frame,
    bounds: Rect,
    modal: Modal<'_>,
    keys: &str,
    cursor: Option<ModalCursor>,
) -> PaintedModal {
    let bounds = bounds.intersection(f.area());
    if bounds.is_empty() {
        return PaintedModal {
            hits: HitMap::new(),
            popup: Rect::default(),
            max_scroll: 0,
        };
    }
    let pal = UiPalette::current();
    let use_card = pal.is_256 && !palette::no_color();
    let layout = layout_modal(bounds, &modal, &pal);
    let popup = layout.popup;
    let surface = if use_card {
        Style::default().fg(pal.surface_ink).bg(pal.surface_elevated)
    } else {
        Style::default().fg(pal.surface_ink).bg(Color::Reset)
    };

    let screen = f.area();
    paint_scrim(f.buffer_mut(), screen);
    if use_card {
        paint_shadow(f.buffer_mut(), bounds, popup, &pal);
    }
    clear_wide_overlap(f.buffer_mut(), popup.x, popup.y..popup.bottom(), bounds.x);
    f.render_widget(Clear, popup);
    f.buffer_mut().set_style(popup, surface);

    let border = Style::default().fg(pal.accent_for(modal.tone));
    let max_scroll = layout.max_scroll();
    let scroll = modal.scroll.min(max_scroll);
    let mut block = Block::bordered()
        .border_type(BorderType::Rounded)
        .borders(Borders::ALL)
        .border_style(border)
        .title(Span::styled(
            format!(" {} ", modal.title.trim()),
            border.add_modifier(Modifier::BOLD),
        ))
        .padding(layout.padding);
    if max_scroll > 0 {
        block = block.title_bottom(Line::styled(" ↑/↓ ", border).right_aligned());
    }
    f.render_widget(block, layout.frame);
    f.render_widget(
        Paragraph::new(layout.body).style(surface).scroll((scroll, 0)),
        layout.body_area,
    );
    let footer_rows = layout.footer.clone();
    f.render_widget(
        Paragraph::new(layout.footer).style(surface),
        layout.footer_area,
    );

    if let Some(c) = cursor {
        if c.row >= scroll && c.row - scroll < layout.body_area.height {
            let max_col = layout.body_area.width.saturating_sub(1);
            let x = layout.body_area.x + c.col.min(max_col);
            let y = layout.body_area.y + (c.row - scroll);
            f.set_cursor_position((x, y));
        }
    }

    let hint_rows = wrap_lines(vec![Line::raw(keys.to_owned())], layout.footer_area.width).len();
    let first = footer_rows.len().saturating_sub(hint_rows);
    let hint_area = Rect::new(
        layout.footer_area.x,
        layout.footer_area.y + first as u16,
        layout.footer_area.width,
        layout.footer_area.height.saturating_sub(first as u16),
    );
    let hits = wrapped_hint_hits(keys, &footer_rows[first..], hint_area);

    PaintedModal {
        hits,
        popup,
        max_scroll,
    }
}

fn rows(lines: &[Line<'_>]) -> u16 {
    u16::try_from(lines.len()).unwrap_or(u16::MAX)
}

fn popup_width(bounds: Rect, max_width: u16) -> u16 {
    max_width
        .min(bounds.width.saturating_sub(4))
        .max(bounds.width.min(20))
}

fn card_margin(popup_width: u16, use_card: bool) -> u16 {
    if use_card && popup_width >= 26 { 2 } else { 0 }
}

fn frame_hpad(popup_width: u16, use_card: bool) -> u16 {
    if !use_card && popup_width >= 30 { 2 } else { 1 }
}

fn inner_width(popup_width: u16, pal: &UiPalette) -> u16 {
    let use_card = pal.is_256 && !palette::no_color();
    popup_width
        .saturating_sub(2 * (card_margin(popup_width, use_card) + 1 + frame_hpad(popup_width, use_card)))
        .max(1)
}

fn popup_rect(bounds: Rect, width: u16, height: u16) -> Rect {
    let x = bounds.x + bounds.width.saturating_sub(width) / 2;
    let top = bounds.y + 1;
    let bottom = bounds.bottom().saturating_sub(2);
    let free = bottom.saturating_sub(top);
    let y = if height < free {
        top + (free - height) * 28 / 100
    } else {
        let lowest = bounds.bottom().saturating_sub(height + 1);
        top.min(lowest).max(bounds.y)
    };
    Rect::new(x, y, width, height)
}

fn paint_scrim(buf: &mut Buffer, area: Rect) {
    let style = Style::default()
        .fg(Color::DarkGray)
        .bg(Color::Reset)
        .add_modifier(Modifier::DIM);
    for pos in area.positions() {
        let cell = &mut buf[pos];
        cell.modifier = Modifier::empty();
        cell.set_style(style);
    }
}

fn paint_shadow(buf: &mut Buffer, bounds: Rect, popup: Rect, pal: &UiPalette) {
    let shadow =
        Rect::new(popup.x + 2, popup.y + 1, popup.width, popup.height).intersection(bounds);
    clear_wide_overlap(buf, shadow.x, shadow.y..shadow.bottom(), bounds.x);
    for pos in shadow.positions() {
        let cell = &mut buf[pos];
        cell.reset();
        cell.set_fg(pal.shadow).set_bg(pal.shadow);
    }
}

fn clear_wide_overlap(buf: &mut Buffer, x: u16, rows: Range<u16>, min_x: u16) {
    if x <= min_x {
        return;
    }
    for y in rows {
        let cell = &mut buf[(x - 1, y)];
        if Span::raw(cell.symbol()).width() > 1 {
            cell.set_symbol(" ");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::palette::TerminalTone;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    #[test]
    fn scrim_dims_background_and_popup_survives_wide_chars() {
        palette::testing::with_palette(true, TerminalTone::Dark, || {
            let mut term = Terminal::new(TestBackend::new(60, 18)).unwrap();
            let mut hits = HitMap::new();
            term.draw(|f| {
                let area = f.area();
                for y in area.y..area.bottom() {
                    f.buffer_mut()
                        .set_string(0, y, "中文背景文字".repeat(5), Style::default().fg(Color::White));
                }
                let painted = draw_dialog(
                    f,
                    area,
                    Modal {
                        title: "Reply",
                        tone: Color::Cyan,
                        max_width: 44,
                        body: vec![Line::raw("Hello")],
                        footer: Vec::new(),
                        scroll: 0,
                    },
                    "Enter send · Esc cancel",
                    None,
                );
                hits = painted.hits;
            })
            .unwrap();
            let buf = term.backend().buffer();
            assert!(buf[(0, 0)].modifier.contains(Modifier::DIM));
            assert!(hits.iter().any(|(_, k)| *k == KeyCode::Enter));
            assert!(hits.iter().any(|(_, k)| *k == KeyCode::Esc));
        });
    }

    #[test]
    fn short_terminal_keeps_footer_visible_without_panicking() {
        let mut term = Terminal::new(TestBackend::new(40, 8)).unwrap();
        term.draw(|f| {
            draw_dialog(
                f,
                f.area(),
                Modal {
                    title: "Delete",
                    tone: Color::Red,
                    max_width: 50,
                    body: (0..20).map(|i| Line::raw(format!("line {i}"))).collect(),
                    footer: Vec::new(),
                    scroll: 0,
                },
                "Enter/y delete · Esc cancel",
                None,
            );
        })
        .unwrap();
        let buf = term.backend().buffer();
        let all: String = (0..8)
            .map(|y| (0..40).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(all.contains("Esc cancel"), "{all}");
    }
}
