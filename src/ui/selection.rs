//! Pane-scoped mouse text selection and clipboard copy.
//!
//! Adapted directly from SealCrypt's `chrome::PaneSelection`:
//! - `MouseDown` inside a registered pane anchors selection without highlighting.
//! - `MouseDrag` clamps strictly to that pane so selections never cross columns.
//! - `MouseUp` without moving yields `MouseOutcome::Click` so clicks still work.
//! - `MouseUp` after dragging extracts pane-clamped text and copies it via a
//!   local clipboard helper or OSC 52 (preferring OSC 52 over SSH).

#[cfg(not(test))]
use std::io::Write;
#[cfg(not(test))]
use std::process::{Command, Stdio};

use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::Modifier;
use ratatui::text::Line;

use super::palette::{self, UiPalette};

/// Result of routing a mouse event through [`PaneSelection`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MouseOutcome {
    /// Event consumed by selection anchor/drag/release.
    Consumed,
    /// Drag ended and copied text (empty when selection held no text).
    Copied(String),
    /// Left button pressed and released on the same cell without dragging.
    Click { col: u16, row: u16 },
    /// Event was not a left-button gesture inside a selectable pane.
    PassThrough,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum SelectionPhase {
    #[default]
    Idle,
    Anchored,
    Dragging,
    Done,
}

/// Three-phase pane-clamped mouse selection state machine.
#[derive(Debug, Clone, Default)]
pub struct PaneSelection {
    phase: SelectionPhase,
    pane: Rect,
    anchor: (u16, u16),
    cursor: (u16, u16),
    panes: Vec<Rect>,
    last_buffer: Option<Buffer>,
    #[cfg(test)]
    last_copied: Option<String>,
}

impl PaneSelection {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.phase = SelectionPhase::Idle;
    }

    pub fn is_visible(&self) -> bool {
        matches!(
            self.phase,
            SelectionPhase::Dragging | SelectionPhase::Done
        )
    }

    /// Return the currently selected text if a drag selection is visible and non-empty.
    pub fn selected_text(&self) -> Option<String> {
        if !self.is_visible() {
            return None;
        }
        let text = self.extract_selected_text();
        (!text.is_empty()).then_some(text)
    }

    /// Clear selection, panes, and cached buffer after a terminal resize.
    pub fn resized(&mut self) {
        self.clear();
        self.pane = Rect::default();
        self.panes.clear();
        self.last_buffer = None;
    }

    #[cfg(test)]
    pub fn last_copied(&self) -> Option<&str> {
        self.last_copied.as_deref()
    }

    /// Snapshot the drawn buffer, record selectable panes, and overlay highlight.
    pub fn render_overlay(&mut self, f: &mut Frame, panes: &[Rect], draw_highlight: bool) {
        self.panes = panes.iter().copied().filter(|r| !r.is_empty()).collect();
        if !self.panes.contains(&self.pane) {
            self.clear();
        }
        self.last_buffer = Some(f.buffer_mut().clone());

        if !draw_highlight || !self.is_visible() || self.pane.is_empty() {
            return;
        }
        let buf = f.buffer_mut();
        let no_color = palette::no_color();
        let sel_style = UiPalette::current().drag_selection_style();
        for rect in self.visible_rects() {
            if rect.is_empty() {
                continue;
            }
            for y in rect.y..rect.bottom() {
                for x in rect.x..rect.right() {
                    if let Some(cell) = buf.cell_mut(Position::new(x, y)) {
                        if no_color {
                            cell.modifier.toggle(Modifier::REVERSED);
                        } else {
                            cell.set_style(sel_style);
                            cell.modifier.remove(Modifier::REVERSED);
                        }
                    }
                }
            }
        }
    }

    /// Process a mouse event using the default clipboard backend.
    #[cfg(not(test))]
    pub fn handle_mouse(&mut self, m: MouseEvent) -> MouseOutcome {
        self.handle_mouse_with(m, copy_to_clipboard)
    }

    /// Process a mouse event with an injectable clipboard function.
    pub fn handle_mouse_with(
        &mut self,
        m: MouseEvent,
        copy_fn: impl FnOnce(&[u8]) -> bool,
    ) -> MouseOutcome {
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let pos = Position::new(m.column, m.row);
                if let Some(&pane) = self.panes.iter().find(|r| r.contains(pos)) {
                    self.pane = pane;
                    let rel = clamp_to_pane(m.column, m.row, pane);
                    self.anchor = rel;
                    self.cursor = rel;
                    self.phase = SelectionPhase::Anchored;
                    MouseOutcome::Consumed
                } else {
                    self.clear();
                    MouseOutcome::PassThrough
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if matches!(
                    self.phase,
                    SelectionPhase::Anchored | SelectionPhase::Dragging
                ) && !self.pane.is_empty()
                {
                    let rel = clamp_to_pane(m.column, m.row, self.pane);
                    self.cursor = rel;
                    if self.cursor != self.anchor {
                        self.phase = SelectionPhase::Dragging;
                    }
                    MouseOutcome::Consumed
                } else {
                    MouseOutcome::PassThrough
                }
            }
            MouseEventKind::Up(MouseButton::Left) => match self.phase {
                SelectionPhase::Anchored => {
                    self.phase = SelectionPhase::Idle;
                    MouseOutcome::Click {
                        col: m.column,
                        row: m.row,
                    }
                }
                SelectionPhase::Dragging => {
                    self.phase = SelectionPhase::Done;
                    let text = self.extract_selected_text();
                    if !text.is_empty() {
                        let _ = copy_fn(text.as_bytes());
                        #[cfg(test)]
                        {
                            self.last_copied = Some(text.clone());
                        }
                        MouseOutcome::Copied(text)
                    } else {
                        MouseOutcome::Consumed
                    }
                }
                _ => MouseOutcome::PassThrough,
            },
            _ => MouseOutcome::PassThrough,
        }
    }

    fn ordered(&self) -> ((u16, u16), (u16, u16)) {
        let (ar, ac) = self.anchor;
        let (cr, cc) = self.cursor;
        if ar < cr || (ar == cr && ac <= cc) {
            ((ar, ac), (cr, cc))
        } else {
            ((cr, cc), (ar, ac))
        }
    }

    fn visible_rects(&self) -> [Rect; 3] {
        let mut rects = [Rect::default(); 3];
        if !self.is_visible() || self.pane.is_empty() {
            return rects;
        }
        let inner = self.pane;
        let ((sr, sc), (er, ec)) = self.ordered();
        let make = |first_r: u16, end_r: u16, left: u16, right: u16| {
            let first_r = first_r.min(inner.height);
            let end_r = end_r.min(inner.height);
            let left = left.min(inner.width);
            let right = right.min(inner.width);
            if first_r >= end_r || left >= right {
                Rect::default()
            } else {
                Rect::new(
                    inner.x + left,
                    inner.y + first_r,
                    right - left,
                    end_r - first_r,
                )
            }
        };
        if sr == er {
            rects[0] = make(sr, sr.saturating_add(1), sc, ec.saturating_add(1));
        } else {
            rects[0] = make(sr, sr.saturating_add(1), sc, inner.width);
            rects[1] = make(sr.saturating_add(1), er, 0, inner.width);
            rects[2] = make(er, er.saturating_add(1), 0, ec.saturating_add(1));
        }
        rects
    }

    fn extract_selected_text(&self) -> String {
        let Some(buf) = self.last_buffer.as_ref() else {
            return String::new();
        };
        if self.pane.is_empty() {
            return String::new();
        }
        let inner = self.pane;
        let ((sr, sc), (er, ec)) = self.ordered();
        let mut out_lines = Vec::new();
        for rel_row in sr..=er.min(inner.height.saturating_sub(1)) {
            let mut col_start = if rel_row == sr { sc } else { 0 };
            let col_end = if rel_row == er {
                ec.min(inner.width.saturating_sub(1))
            } else {
                inner.width.saturating_sub(1)
            };
            let y = inner.y + rel_row;
            if col_start > 0
                && buf
                    .cell(Position::new(inner.x + col_start - 1, y))
                    .is_some_and(|c| !c.skip && Line::raw(c.symbol()).width() >= 2)
            {
                col_start -= 1;
            }
            let mut line = String::new();
            let mut rel_col = col_start;
            while rel_col <= col_end {
                let x = inner.x + rel_col;
                if let Some(cell) = buf.cell(Position::new(x, y)) {
                    if !cell.skip {
                        let sym = cell.symbol();
                        let w = Line::raw(sym).width().max(1) as u16;
                        line.push_str(sym);
                        rel_col = rel_col.saturating_add(w);
                        continue;
                    }
                }
                rel_col = rel_col.saturating_add(1);
            }
            out_lines.push(line.trim_end_matches(' ').to_string());
        }
        out_lines.join("\n")
    }
}

fn clamp_to_pane(screen_col: u16, screen_row: u16, pane: Rect) -> (u16, u16) {
    let col = screen_col.clamp(pane.x, pane.x + pane.width.saturating_sub(1));
    let row = screen_row.clamp(pane.y, pane.y + pane.height.saturating_sub(1));
    (row - pane.y, col - pane.x)
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Format an OSC 52 clipboard write sequence.
pub fn osc52_sequence(bytes: &[u8]) -> String {
    format!("\x1b]52;c;{}\x07", base64_encode(bytes))
}

#[cfg(not(test))]
fn try_local_clipboard(bytes: &[u8]) -> bool {
    let candidates: &[(&str, &[&str])] = &[
        ("wl-copy", &[]),
        ("xclip", &["-selection", "clipboard"]),
        ("xsel", &["--clipboard", "--input"]),
        ("pbcopy", &[]),
    ];
    for (bin, args) in candidates {
        if let Ok(mut child) = Command::new(bin)
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                if stdin.write_all(bytes).is_ok() {
                    drop(stdin);
                    if child.wait().is_ok_and(|s| s.success()) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Write `bytes` to the system clipboard (local helper off SSH, OSC 52 fallback / SSH).
#[cfg(not(test))]
pub fn copy_to_clipboard(bytes: &[u8]) -> bool {
    let over_ssh =
        std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some();
    if !over_ssh && try_local_clipboard(bytes) {
        return true;
    }
    let seq = osc52_sequence(bytes);
    let mut stdout = std::io::stdout();
    stdout.write_all(seq.as_bytes()).is_ok() && stdout.flush().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::style::{Color, Style};

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn drag_never_crosses_into_other_pane() {
        palette::testing::with_no_color(false, || {
            let left = Rect::new(0, 0, 10, 3);
            let right = Rect::new(12, 0, 10, 3);
            let mut sel = PaneSelection::new();
            let mut term = Terminal::new(TestBackend::new(24, 3)).unwrap();
            term.draw(|f| {
                let buf = f.buffer_mut();
                buf.set_string(0, 0, "LEFT_AAA  ", Style::default());
                buf.set_string(0, 1, "LEFT_BBB  ", Style::default());
                buf.set_string(10, 0, "│ ", Style::default());
                buf.set_string(10, 1, "│ ", Style::default());
                buf.set_string(12, 0, "RIGHT_111 ", Style::default());
                buf.set_string(12, 1, "RIGHT_222 ", Style::default());
                sel.render_overlay(f, &[left, right], true);
            })
            .unwrap();

            assert_eq!(
                sel.handle_mouse_with(
                    mouse(MouseEventKind::Down(MouseButton::Left), 0, 0),
                    |_| true,
                ),
                MouseOutcome::Consumed
            );
            // Drag far across the divider into the right pane.
            assert_eq!(
                sel.handle_mouse_with(
                    mouse(MouseEventKind::Drag(MouseButton::Left), 20, 1),
                    |_| true,
                ),
                MouseOutcome::Consumed
            );
            let outcome = sel.handle_mouse_with(
                mouse(MouseEventKind::Up(MouseButton::Left), 20, 1),
                |_| true,
            );
            assert_eq!(outcome, MouseOutcome::Copied("LEFT_AAA\nLEFT_BBB".into()));
            assert_eq!(sel.last_copied(), Some("LEFT_AAA\nLEFT_BBB"));

            // Redrawing highlights only cells in `left`, never `right`.
            let pal = UiPalette::current();
            term.draw(|f| {
                sel.render_overlay(f, &[left, right], true);
            })
            .unwrap();
            let buf = term.backend().buffer();
            assert_eq!(buf[(5, 0)].fg, pal.drag_sel_fg);
            assert_eq!(buf[(5, 0)].bg, pal.drag_sel_bg);
            assert_eq!(buf[(12, 0)].bg, Color::Reset);
        });
    }

    #[test]
    fn no_color_selection_toggles_reverse_strictly_inside_pane() {
        palette::testing::with_no_color(true, || {
            let left = Rect::new(0, 0, 6, 1);
            let right = Rect::new(8, 0, 6, 1);
            let mut sel = PaneSelection::new();
            let mut term = Terminal::new(TestBackend::new(14, 1)).unwrap();
            term.draw(|f| {
                let buf = f.buffer_mut();
                buf.set_string(0, 0, "ABCDEF", Style::default());
                buf.set_string(8, 0, "123456", Style::default());
                sel.render_overlay(f, &[left, right], true);
            })
            .unwrap();
            sel.handle_mouse_with(mouse(MouseEventKind::Down(MouseButton::Left), 1, 0), |_| true);
            sel.handle_mouse_with(mouse(MouseEventKind::Drag(MouseButton::Left), 12, 0), |_| true);
            term.draw(|f| {
                sel.render_overlay(f, &[left, right], true);
            })
            .unwrap();
            let buf = term.backend().buffer();
            assert!(buf[(4, 0)].modifier.contains(Modifier::REVERSED));
            assert!(!buf[(8, 0)].modifier.contains(Modifier::REVERSED));
        });
    }

    #[test]
    fn stationary_down_up_reports_click() {
        let pane = Rect::new(2, 1, 10, 4);
        let mut sel = PaneSelection::new();
        let mut term = Terminal::new(TestBackend::new(16, 6)).unwrap();
        term.draw(|f| sel.render_overlay(f, &[pane], true)).unwrap();

        assert_eq!(
            sel.handle_mouse_with(mouse(MouseEventKind::Down(MouseButton::Left), 4, 2), |_| true),
            MouseOutcome::Consumed
        );
        assert_eq!(
            sel.handle_mouse_with(mouse(MouseEventKind::Up(MouseButton::Left), 4, 2), |_| true),
            MouseOutcome::Click { col: 4, row: 2 }
        );
    }

    #[test]
    fn selection_includes_wide_cjk_lead_cell() {
        let pane = Rect::new(0, 0, 12, 2);
        let mut sel = PaneSelection::new();
        let mut term = Terminal::new(TestBackend::new(12, 2)).unwrap();
        term.draw(|f| {
            f.buffer_mut().set_string(0, 0, "中文测试", Style::default());
            sel.render_overlay(f, &[pane], true);
        })
        .unwrap();

        sel.handle_mouse_with(mouse(MouseEventKind::Down(MouseButton::Left), 1, 0), |_| true);
        sel.handle_mouse_with(mouse(MouseEventKind::Drag(MouseButton::Left), 5, 0), |_| true);
        let outcome =
            sel.handle_mouse_with(mouse(MouseEventKind::Up(MouseButton::Left), 5, 0), |_| true);
        assert_eq!(outcome, MouseOutcome::Copied("中文测".into()));
    }

    #[test]
    fn osc52_encodes_utf8_bytes() {
        assert_eq!(osc52_sequence(b"123456"), "\x1b]52;c;MTIzNDU2\x07");
    }
}
