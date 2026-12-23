//! Semantic 256-color palette with automatic 16-color and NO_COLOR fallback.
//!
//! Adapted from SealCrypt's `chrome::ui` and OpenCode's low-chrome conventions:
//! - Calm surface hierarchy (`surface_subtle`, `surface_elevated`, `shadow`).
//! - Left accent rail (`┃`) + tinted selection row instead of harsh inversion.
//! - Plain-text key hints without backgrounds (ink key, muted description).
//! - Clean degradation to 16-color ANSI and `NO_COLOR` terminals.

use ratatui::Frame;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

/// Detected terminal background tone from `COLORFGBG`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalTone {
    Light,
    Dark,
    Unknown,
}

/// Parse a `COLORFGBG` value (e.g. `"0;15"`, `"15;0"`, `"0;default;15"`).
pub fn parse_colorfgbg(val: &str) -> TerminalTone {
    let trimmed = val.trim();
    let Some((_, bg_str)) = trimmed.rsplit_once(';') else {
        return TerminalTone::Unknown;
    };
    let Ok(bg) = bg_str.trim().parse::<u8>() else {
        return TerminalTone::Unknown;
    };
    match bg {
        0..=6 | 8 => TerminalTone::Dark,
        7 | 9..=15 => TerminalTone::Light,
        16..=231 => {
            let idx = u32::from(bg - 16);
            let r = idx / 36;
            let g = (idx / 6) % 6;
            let b = idx % 6;
            let luma = 2126 * r + 7152 * g + 722 * b;
            if luma >= 25_000 {
                TerminalTone::Light
            } else {
                TerminalTone::Dark
            }
        }
        232..=243 => TerminalTone::Dark,
        244..=255 => TerminalTone::Light,
    }
}

/// Detect terminal background tone from `COLORFGBG` without terminal I/O.
pub fn detect_terminal_tone() -> TerminalTone {
    match std::env::var("COLORFGBG") {
        Ok(val) => parse_colorfgbg(&val),
        Err(_) => TerminalTone::Unknown,
    }
}

/// Detect whether the active terminal likely supports 256-color / TrueColor.
pub fn supports_256_color() -> bool {
    if let Ok(ct) = std::env::var("COLORTERM") {
        let ct = ct.to_ascii_lowercase();
        if ct.contains("truecolor") || ct.contains("24bit") {
            return true;
        }
    }
    if let Ok(term) = std::env::var("TERM") {
        let t = term.to_ascii_lowercase();
        if t.contains("256color")
            || t.contains("truecolor")
            || t.contains("direct")
            || t.contains("kitty")
            || t.contains("wezterm")
            || t.contains("alacritty")
            || t.contains("ghostty")
        {
            return true;
        }
    }
    false
}

/// Whether `NO_COLOR` is active (non-empty value per no-color.org).
pub fn no_color() -> bool {
    #[cfg(test)]
    if let Some(forced) = testing::no_color_override() {
        return forced;
    }
    std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty())
}

/// Semantic color tokens shared across all TUI widgets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UiPalette {
    pub is_256: bool,
    pub tone: TerminalTone,
    pub surface_subtle: Color,
    pub surface_elevated: Color,
    pub surface_ink: Color,
    pub surface_muted: Color,
    pub shadow: Color,
    pub ink: Color,
    pub muted: Color,
    pub divider: Color,
    pub accent: Color,
    pub sel_fg: Color,
    pub sel_bg: Color,
    pub sel_sec_fg: Color,
    pub sel_sent_fg: Color,
    pub sel_rail_fg: Color,
    pub sel_fg_inactive: Color,
    pub sel_bg_inactive: Color,
    pub sel_sec_fg_inactive: Color,
    pub sel_sent_fg_inactive: Color,
    pub sel_rail_fg_inactive: Color,
    pub drag_sel_fg: Color,
    pub drag_sel_bg: Color,
    pub keycap_fg: Color,
    pub keycap_bg: Color,
    pub ok_fg: Color,
    pub ok_bg: Color,
    pub warn_fg: Color,
    pub warn_bg: Color,
    pub fail_fg: Color,
    pub fail_bg: Color,
    pub info_fg: Color,
    pub info_bg: Color,
    pub sent_fg: Color,
}

impl UiPalette {
    /// Resolve palette for the current terminal environment.
    pub fn current() -> Self {
        #[cfg(test)]
        if let Some(pinned) = testing::pinned() {
            return pinned;
        }
        Self::for_env(supports_256_color(), detect_terminal_tone())
    }

    /// Deterministic palette constructor for explicit color modes and tests.
    pub fn for_env(is_256: bool, tone: TerminalTone) -> Self {
        if !is_256 {
            // Pair explicit fg/bg on every selection state so dark, light, and
            // unknown 16-color terminals remain legible without relying on default fg.
            return Self {
                is_256: false,
                tone,
                surface_subtle: Color::Reset,
                surface_elevated: Color::Reset,
                surface_ink: Color::Reset,
                surface_muted: Color::DarkGray,
                shadow: Color::DarkGray,
                ink: Color::Reset,
                muted: Color::DarkGray,
                divider: Color::DarkGray,
                accent: Color::Cyan,
                sel_fg: Color::White,
                sel_bg: Color::Blue,
                sel_sec_fg: Color::White,
                sel_sent_fg: Color::LightYellow,
                sel_rail_fg: Color::LightCyan,
                sel_fg_inactive: Color::Black,
                sel_bg_inactive: Color::Gray,
                sel_sec_fg_inactive: Color::Black,
                sel_sent_fg_inactive: Color::Black,
                sel_rail_fg_inactive: Color::Blue,
                drag_sel_fg: Color::Black,
                drag_sel_bg: Color::LightCyan,
                keycap_fg: Color::Reset,
                keycap_bg: Color::Reset,
                ok_fg: Color::Green,
                ok_bg: Color::Reset,
                warn_fg: Color::Yellow,
                warn_bg: Color::Reset,
                fail_fg: Color::Red,
                fail_bg: Color::Reset,
                info_fg: Color::Cyan,
                info_bg: Color::Reset,
                sent_fg: Color::Green,
            };
        }

        match tone {
            TerminalTone::Dark => Self {
                is_256: true,
                tone,
                surface_subtle: Color::Indexed(234),
                surface_elevated: Color::Indexed(236),
                surface_ink: Color::Indexed(255),
                surface_muted: Color::Indexed(249),
                shadow: Color::Indexed(232),
                ink: Color::Indexed(255),
                muted: Color::Indexed(249),
                divider: Color::Indexed(240),
                accent: Color::Indexed(75),
                sel_fg: Color::Indexed(231),
                sel_bg: Color::Indexed(239),
                sel_sec_fg: Color::Indexed(252),
                sel_sent_fg: Color::Indexed(157),
                sel_rail_fg: Color::Indexed(117),
                sel_fg_inactive: Color::Indexed(254),
                sel_bg_inactive: Color::Indexed(237),
                sel_sec_fg_inactive: Color::Indexed(250),
                sel_sent_fg_inactive: Color::Indexed(157),
                sel_rail_fg_inactive: Color::Indexed(250),
                drag_sel_fg: Color::Indexed(231),
                drag_sel_bg: Color::Indexed(24),
                keycap_fg: Color::Indexed(234),
                keycap_bg: Color::Indexed(250),
                ok_fg: Color::Indexed(114),
                ok_bg: Color::Indexed(22),
                warn_fg: Color::Indexed(221),
                warn_bg: Color::Indexed(58),
                fail_fg: Color::Indexed(210),
                fail_bg: Color::Indexed(52),
                info_fg: Color::Indexed(117),
                info_bg: Color::Indexed(23),
                sent_fg: Color::Indexed(114),
            },
            TerminalTone::Light => Self {
                is_256: true,
                tone,
                surface_subtle: Color::Indexed(255),
                surface_elevated: Color::Indexed(254),
                surface_ink: Color::Indexed(234),
                surface_muted: Color::Indexed(240),
                shadow: Color::Indexed(246),
                ink: Color::Indexed(234),
                muted: Color::Indexed(240),
                divider: Color::Indexed(249),
                accent: Color::Indexed(24),
                sel_fg: Color::Indexed(232),
                sel_bg: Color::Indexed(252),
                sel_sec_fg: Color::Indexed(237),
                sel_sent_fg: Color::Indexed(22),
                sel_rail_fg: Color::Indexed(24),
                sel_fg_inactive: Color::Indexed(234),
                sel_bg_inactive: Color::Indexed(254),
                sel_sec_fg_inactive: Color::Indexed(239),
                sel_sent_fg_inactive: Color::Indexed(22),
                sel_rail_fg_inactive: Color::Indexed(239),
                drag_sel_fg: Color::Indexed(232),
                drag_sel_bg: Color::Indexed(153),
                keycap_fg: Color::Indexed(255),
                keycap_bg: Color::Indexed(238),
                ok_fg: Color::Indexed(22),
                ok_bg: Color::Indexed(194),
                warn_fg: Color::Indexed(94),
                warn_bg: Color::Indexed(230),
                fail_fg: Color::Indexed(124),
                fail_bg: Color::Indexed(224),
                info_fg: Color::Indexed(24),
                info_bg: Color::Indexed(195),
                sent_fg: Color::Indexed(28),
            },
            // When COLORFGBG is unset, keep plain-canvas ink at Color::Reset so
            // both dark and light themes stay readable, while pairing explicit
            // high-contrast fg/bg on selections, modals, chips, and toasts.
            TerminalTone::Unknown => Self {
                is_256: true,
                tone,
                surface_subtle: Color::Indexed(235),
                surface_elevated: Color::Indexed(236),
                surface_ink: Color::Indexed(255),
                surface_muted: Color::Indexed(249),
                shadow: Color::Indexed(232),
                ink: Color::Reset,
                muted: Color::Indexed(244),
                divider: Color::Indexed(240),
                accent: Color::Indexed(75),
                sel_fg: Color::Indexed(231),
                sel_bg: Color::Indexed(239),
                sel_sec_fg: Color::Indexed(254),
                sel_sent_fg: Color::Indexed(194),
                sel_rail_fg: Color::Indexed(117),
                sel_fg_inactive: Color::Indexed(254),
                sel_bg_inactive: Color::Indexed(237),
                sel_sec_fg_inactive: Color::Indexed(250),
                sel_sent_fg_inactive: Color::Indexed(157),
                sel_rail_fg_inactive: Color::Indexed(250),
                drag_sel_fg: Color::Indexed(232),
                drag_sel_bg: Color::Indexed(153),
                keycap_fg: Color::Indexed(234),
                keycap_bg: Color::Indexed(250),
                ok_fg: Color::Indexed(114),
                ok_bg: Color::Indexed(22),
                warn_fg: Color::Indexed(221),
                warn_bg: Color::Indexed(58),
                fail_fg: Color::Indexed(210),
                fail_bg: Color::Indexed(52),
                info_fg: Color::Indexed(117),
                info_bg: Color::Indexed(23),
                sent_fg: Color::Indexed(114),
            },
        }
    }

    /// Resolve a semantic accent color so it remains legible on elevated surfaces.
    pub fn accent_for(&self, accent: Color) -> Color {
        if !self.is_256 {
            return accent;
        }
        match accent {
            Color::Yellow => self.warn_fg,
            Color::Green => self.ok_fg,
            Color::Red => self.fail_fg,
            Color::Cyan => self.accent,
            Color::Reset | Color::White => self.surface_ink,
            other => other,
        }
    }

    /// Background/foreground style for a selected row depending on pane focus.
    pub fn selected_style(&self, focused: bool) -> Style {
        if no_color() {
            return if focused {
                Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
            } else {
                Style::default().add_modifier(Modifier::BOLD)
            };
        }
        if focused {
            let style = Style::default().fg(self.sel_fg).bg(self.sel_bg);
            if self.is_256 {
                style
            } else {
                style.add_modifier(Modifier::BOLD)
            }
        } else {
            Style::default()
                .fg(self.sel_fg_inactive)
                .bg(self.sel_bg_inactive)
        }
    }

    /// High-contrast secondary text (timestamps/snippets) on a selected row.
    pub fn selected_secondary_fg(&self, focused: bool) -> Color {
        if focused {
            self.sel_sec_fg
        } else {
            self.sel_sec_fg_inactive
        }
    }

    /// High-contrast outgoing-message foreground on a selected row.
    pub fn selected_sent_fg(&self, focused: bool) -> Color {
        if focused {
            self.sel_sent_fg
        } else {
            self.sel_sent_fg_inactive
        }
    }

    /// High-contrast rail glyph foreground on a selected row.
    pub fn selected_rail_fg(&self, focused: bool) -> Color {
        if focused {
            self.sel_rail_fg
        } else {
            self.sel_rail_fg_inactive
        }
    }

    /// High-contrast style for mouse-drag text selection overlays.
    pub fn drag_selection_style(&self) -> Style {
        if no_color() {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default().fg(self.drag_sel_fg).bg(self.drag_sel_bg)
        }
    }

    /// SealCrypt-style inverted button chip style for inline per-message actions.
    pub fn chip_style(&self) -> Style {
        if no_color() || !self.is_256 {
            Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
        } else {
            Style::default()
                .fg(self.keycap_fg)
                .bg(self.keycap_bg)
                .add_modifier(Modifier::BOLD)
        }
    }
}

/// Hairline horizontal divider (`─`).
pub fn divider_line(width: u16, pal: &UiPalette) -> Line<'static> {
    Line::styled(
        "─".repeat(usize::from(width)),
        Style::default().fg(pal.divider),
    )
}

/// Whether the first token of a key hint names a key (not descriptive prose).
fn names_a_key(word: &str) -> bool {
    word.chars().count() == 1
        || (word.is_ascii() && !word.chars().all(|c| c.is_ascii_lowercase()))
        || word.contains(['↑', '↓', '←', '→', '/'])
}

/// Render `"KEY desc · KEY desc"` hints as plain text without a background.
pub fn hint_spans(keys: &str, pal: &UiPalette) -> Vec<Span<'static>> {
    let key_style = if no_color() {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(pal.ink)
    };
    let muted = Style::default().fg(pal.muted);
    let sep = Style::default().fg(pal.divider);

    let mut spans = Vec::new();
    for (idx, part) in keys.split(" · ").enumerate() {
        if idx > 0 {
            spans.push(Span::styled(" · ", sep));
        }
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (word, rest) = match trimmed.split_once(' ') {
            Some((word, rest)) => (word, format!(" {rest}")),
            None => (trimmed, String::new()),
        };
        if names_a_key(word) {
            spans.push(Span::styled(word.to_owned(), key_style));
            if !rest.is_empty() {
                spans.push(Span::styled(rest, muted));
            }
        } else {
            spans.push(Span::styled(trimmed.to_owned(), muted));
        }
    }
    spans
}

/// Strip color attributes at frame end when `NO_COLOR` is active so modifiers
/// such as `REVERSED` are never cleared by empty SGR resets.
pub fn finish_frame(f: &mut Frame) {
    if no_color() {
        for cell in &mut f.buffer_mut().content {
            cell.fg = Color::Reset;
            cell.bg = Color::Reset;
        }
    }
}

#[cfg(test)]
pub mod testing {
    use super::{TerminalTone, UiPalette};
    use std::cell::Cell;

    thread_local! {
        static PALETTE: Cell<Option<UiPalette>> = const { Cell::new(None) };
        static NO_COLOR: Cell<Option<bool>> = const { Cell::new(None) };
    }

    pub(super) fn pinned() -> Option<UiPalette> {
        PALETTE.get()
    }

    pub(super) fn no_color_override() -> Option<bool> {
        NO_COLOR.get()
    }

    pub fn with_palette<R>(is_256: bool, tone: TerminalTone, f: impl FnOnce() -> R) -> R {
        struct Restore(Option<UiPalette>);
        impl Drop for Restore {
            fn drop(&mut self) {
                PALETTE.set(self.0);
            }
        }
        let _restore = Restore(PALETTE.replace(Some(UiPalette::for_env(is_256, tone))));
        f()
    }

    pub fn with_no_color<R>(enabled: bool, f: impl FnOnce() -> R) -> R {
        struct Restore(Option<bool>);
        impl Drop for Restore {
            fn drop(&mut self) {
                NO_COLOR.set(self.0);
            }
        }
        let _restore = Restore(NO_COLOR.replace(Some(enabled)));
        f()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_colorfgbg_tones() {
        assert_eq!(parse_colorfgbg("15;0"), TerminalTone::Dark);
        assert_eq!(parse_colorfgbg("0;15"), TerminalTone::Light);
        assert_eq!(parse_colorfgbg("0;default;7"), TerminalTone::Light);
        assert_eq!(parse_colorfgbg("default"), TerminalTone::Unknown);
        assert_eq!(parse_colorfgbg("0;default"), TerminalTone::Unknown);
        assert_eq!(parse_colorfgbg("0;231"), TerminalTone::Light);
        assert_eq!(parse_colorfgbg("15;233"), TerminalTone::Dark);
        assert_eq!(parse_colorfgbg("0;252"), TerminalTone::Light);
    }

    #[test]
    fn palette_has_distinct_modes() {
        let dark = UiPalette::for_env(true, TerminalTone::Dark);
        let light = UiPalette::for_env(true, TerminalTone::Light);
        let basic = UiPalette::for_env(false, TerminalTone::Dark);
        assert!(dark.is_256 && light.is_256 && !basic.is_256);
        assert_ne!(dark.surface_elevated, light.surface_elevated);
        assert_eq!(basic.surface_elevated, Color::Reset);
    }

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

    fn contrast_ratio(fg: Color, bg: Color) -> f64 {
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
        let l1 = rel_lum(xterm_rgb(fg).expect("explicit fg color"));
        let l2 = rel_lum(xterm_rgb(bg).expect("explicit bg color"));
        let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
        (hi + 0.05) / (lo + 0.05)
    }

    #[test]
    fn selection_modal_chip_and_toast_meet_wcag_aa_contrast_in_every_palette() {
        testing::with_no_color(false, || {
            for is_256 in [true, false] {
                for tone in [TerminalTone::Dark, TerminalTone::Light, TerminalTone::Unknown] {
                    let pal = UiPalette::for_env(is_256, tone);
                    for focused in [true, false] {
                        let sel = pal.selected_style(focused);
                        let fg = sel.fg.expect("selection must set explicit fg");
                        let bg = sel.bg.expect("selection must set explicit bg");
                        let ratio = contrast_ratio(fg, bg);
                        assert!(
                            ratio >= 7.0,
                            "selection primary contrast too low ({ratio:.2}:1) for is_256={is_256} tone={tone:?} focused={focused}: {fg:?} on {bg:?}"
                        );
                        for (label, c) in [
                            ("secondary", pal.selected_secondary_fg(focused)),
                            ("sent", pal.selected_sent_fg(focused)),
                            ("rail", pal.selected_rail_fg(focused)),
                        ] {
                            let r = contrast_ratio(c, bg);
                            assert!(
                                r >= 4.5,
                                "selection {label} contrast too low ({r:.2}:1) for is_256={is_256} tone={tone:?} focused={focused}: {c:?} on {bg:?}"
                            );
                        }
                    }
                    let drag = pal.drag_selection_style();
                    let drag_fg = drag.fg.expect("drag selection must set explicit fg");
                    let drag_bg = drag.bg.expect("drag selection must set explicit bg");
                    let drag_r = contrast_ratio(drag_fg, drag_bg);
                    assert!(
                        drag_r >= 7.0,
                        "drag selection contrast too low ({drag_r:.2}:1) for is_256={is_256} tone={tone:?}: {drag_fg:?} on {drag_bg:?}"
                    );

                    if is_256 {
                        let chip = pal.chip_style();
                        let chip_r = contrast_ratio(chip.fg.unwrap(), chip.bg.unwrap());
                        assert!(chip_r >= 7.0, "chip contrast {chip_r:.2}:1 for {tone:?}");
                        let modal_ink_r = contrast_ratio(pal.surface_ink, pal.surface_elevated);
                        assert!(modal_ink_r >= 7.0, "modal ink contrast {modal_ink_r:.2}:1 for {tone:?}");
                        let modal_muted_r = contrast_ratio(pal.surface_muted, pal.surface_elevated);
                        assert!(modal_muted_r >= 4.5, "modal muted contrast {modal_muted_r:.2}:1 for {tone:?}");
                        for (name, tfg, tbg) in [
                            ("ok", pal.ok_fg, pal.ok_bg),
                            ("warn", pal.warn_fg, pal.warn_bg),
                            ("fail", pal.fail_fg, pal.fail_bg),
                            ("info", pal.info_fg, pal.info_bg),
                        ] {
                            let tr = contrast_ratio(tfg, tbg);
                            assert!(tr >= 4.5, "toast {name} contrast {tr:.2}:1 for {tone:?}");
                        }
                    } else {
                        assert!(pal.chip_style().add_modifier.contains(Modifier::REVERSED));
                    }
                }
            }
        });

        testing::with_no_color(true, || {
            let pal = UiPalette::for_env(true, TerminalTone::Dark);
            assert!(pal.selected_style(true).add_modifier.contains(Modifier::REVERSED));
            assert!(pal.selected_style(false).add_modifier.contains(Modifier::BOLD));
            assert!(!pal.selected_style(false).add_modifier.contains(Modifier::REVERSED));
            assert!(pal.chip_style().add_modifier.contains(Modifier::REVERSED));
        });
    }

    #[test]
    fn hint_spans_leave_backgrounds_unset() {
        testing::with_no_color(false, || {
            let pal = UiPalette::for_env(true, TerminalTone::Dark);
            let spans = hint_spans("Tab pane · Ctrl-R refresh · q quit", &pal);
            let plain: String = spans.iter().map(|s| s.content.as_ref()).collect();
            assert_eq!(plain, "Tab pane · Ctrl-R refresh · q quit");
            assert!(spans.iter().all(|s| s.style.bg.is_none()));
            assert_eq!(spans[0].style.fg, Some(pal.ink));
            assert_eq!(spans[1].style.fg, Some(pal.muted));
        });
        testing::with_no_color(true, || {
            let pal = UiPalette::for_env(true, TerminalTone::Dark);
            let spans = hint_spans("Tab pane · q quit", &pal);
            assert!(spans[0].style.add_modifier.contains(Modifier::BOLD));
            assert!(spans.iter().all(|s| s.style.bg.is_none()));
        });
    }
}
