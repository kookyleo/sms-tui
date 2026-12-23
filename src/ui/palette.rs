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
    pub shadow: Color,
    pub ink: Color,
    pub muted: Color,
    pub divider: Color,
    pub accent: Color,
    pub sel_bg: Color,
    pub sel_bg_inactive: Color,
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
            let (sel_bg, sel_bg_inactive) = match tone {
                TerminalTone::Dark => (Color::Blue, Color::DarkGray),
                TerminalTone::Light | TerminalTone::Unknown => (Color::Gray, Color::Reset),
            };
            return Self {
                is_256: false,
                tone,
                surface_subtle: Color::Reset,
                surface_elevated: Color::Reset,
                shadow: Color::DarkGray,
                ink: Color::Reset,
                muted: Color::DarkGray,
                divider: Color::DarkGray,
                accent: Color::Cyan,
                sel_bg,
                sel_bg_inactive,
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
            // Unknown defaults to Dark only? No, wait: SealCrypt uses Light/Unknown
            // with high-contrast charcoal ink, OR safe Dark/Light? Keep SealCrypt's exact tokens
            // for Dark and Light, and for Unknown use a terminal-default-friendly scheme
            // whose `ink` is `Color::Reset` (readable on both dark and light backgrounds).
            TerminalTone::Dark => Self {
                is_256: true,
                tone,
                surface_subtle: Color::Indexed(234),
                surface_elevated: Color::Indexed(236),
                shadow: Color::Indexed(232),
                ink: Color::Indexed(255),
                muted: Color::Indexed(245),
                divider: Color::Indexed(238),
                accent: Color::Indexed(75),
                sel_bg: Color::Indexed(237),
                sel_bg_inactive: Color::Indexed(235),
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
                shadow: Color::Indexed(246),
                ink: Color::Indexed(235),
                muted: Color::Indexed(243),
                divider: Color::Indexed(251),
                accent: Color::Indexed(24),
                sel_bg: Color::Indexed(252),
                sel_bg_inactive: Color::Indexed(254),
                ok_fg: Color::Indexed(28),
                ok_bg: Color::Indexed(194),
                warn_fg: Color::Indexed(130),
                warn_bg: Color::Indexed(230),
                fail_fg: Color::Indexed(160),
                fail_bg: Color::Indexed(224),
                info_fg: Color::Indexed(24),
                info_bg: Color::Indexed(195),
                sent_fg: Color::Indexed(28),
            },
            TerminalTone::Unknown => Self {
                is_256: true,
                tone,
                surface_subtle: Color::Indexed(235),
                surface_elevated: Color::Indexed(236),
                shadow: Color::Indexed(232),
                ink: Color::Indexed(253),
                muted: Color::Indexed(245),
                divider: Color::Indexed(240),
                accent: Color::Indexed(75),
                sel_bg: Color::Indexed(237),
                sel_bg_inactive: Color::Indexed(235),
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
            Color::Reset | Color::White => self.ink,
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
            if self.is_256 {
                Style::default().fg(self.ink).bg(self.sel_bg)
            } else {
                let fg = match self.tone {
                    TerminalTone::Dark => Color::White,
                    TerminalTone::Light | TerminalTone::Unknown => Color::Black,
                };
                Style::default()
                    .fg(fg)
                    .bg(self.sel_bg)
                    .add_modifier(Modifier::BOLD)
            }
        } else if self.is_256 {
            Style::default().fg(self.muted).bg(self.sel_bg_inactive)
        } else {
            Style::default().add_modifier(Modifier::BOLD)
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
