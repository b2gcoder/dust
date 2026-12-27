//! Colors for the modern (non `--classic`) output.
//!
//! The palette knows how many colors the terminal can show and which theme
//! was picked, and hands out ready-made `nu_ansi_term` styles. When colors
//! are off every style is the empty style, so the output is plain text.

use nu_ansi_term::{Color, Style};

use crate::cli::Theme;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorLevel {
    /// No escape codes at all
    None,
    /// The 16 standard ANSI colors
    Basic,
    /// xterm 256-color palette
    Ansi256,
    /// 24-bit color
    TrueColor,
}

impl ColorLevel {
    /// Work out the color depth from the environment. Only call this once
    /// colors are known to be on (see `should_init_color` in main.rs).
    pub fn from_env() -> ColorLevel {
        Self::detect(
            std::env::var("COLORTERM").ok().as_deref(),
            std::env::var("TERM").ok().as_deref(),
        )
    }

    pub fn detect(colorterm: Option<&str>, term: Option<&str>) -> ColorLevel {
        let colorterm = colorterm.unwrap_or("").to_ascii_lowercase();
        if colorterm == "truecolor" || colorterm == "24bit" {
            ColorLevel::TrueColor
        } else if term.unwrap_or("").contains("256color") {
            ColorLevel::Ansi256
        } else {
            ColorLevel::Basic
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Palette {
    pub level: ColorLevel,
    pub theme: Theme,
    pub dim: bool,
}

type Rgb = (u8, u8, u8);

// Mid-tone stops: readable on both dark and light backgrounds.
const GRADIENT: [(f32, Rgb); 5] = [
    (0.00, (42, 161, 152)), // teal
    (0.25, (106, 176, 76)), // green
    (0.50, (222, 170, 40)), // amber
    (0.75, (236, 122, 44)), // orange
    (1.00, (220, 70, 60)),  // red
];

const GRAY: Rgb = (138, 138, 138);

impl Palette {
    #[cfg(test)]
    pub fn plain() -> Palette {
        Palette {
            level: ColorLevel::None,
            theme: Theme::Default,
            dim: false,
        }
    }

    pub fn is_on(&self) -> bool {
        self.level != ColorLevel::None
    }

    fn hues(&self) -> bool {
        self.is_on() && matches!(self.theme, Theme::Default)
    }

    fn color(&self, rgb: Rgb) -> Color {
        match self.level {
            ColorLevel::TrueColor => Color::Rgb(rgb.0, rgb.1, rgb.2),
            ColorLevel::Ansi256 => Color::Fixed(rgb_to_256(rgb)),
            // Callers pick their own basic colors
            ColorLevel::Basic | ColorLevel::None => Color::Default,
        }
    }

    /// Tree connectors: a quiet gray
    pub fn connector(&self) -> Style {
        if !self.is_on() {
            Style::new()
        } else if self.hues() && self.level != ColorLevel::Basic {
            Style::new().fg(self.color(GRAY))
        } else {
            Style::new().dimmed()
        }
    }

    /// The unfilled part of a bar
    pub fn track(&self) -> Style {
        if !self.is_on() {
            Style::new()
        } else if self.hues() && self.level != ColorLevel::Basic {
            Style::new().fg(self.color(GRAY)).dimmed()
        } else {
            Style::new().dimmed()
        }
    }

    /// Unit suffixes and header labels
    pub fn faint(&self) -> Style {
        if self.is_on() {
            Style::new().dimmed()
        } else {
            Style::new()
        }
    }

    pub fn bold(&self) -> Style {
        if self.is_on() {
            Style::new().bold()
        } else {
            Style::new()
        }
    }

    /// Color for a bar and its percentage, by the node's share (0.0 to 1.0)
    pub fn share(&self, share: f32) -> Style {
        if !self.is_on() {
            return Style::new();
        }
        if !self.hues() {
            return if self.dim {
                Style::new().dimmed()
            } else {
                Style::new()
            };
        }
        let share = if share.is_finite() {
            share.clamp(0.0, 1.0)
        } else {
            0.0
        };
        match self.level {
            ColorLevel::Basic => {
                let color = if share < 0.25 {
                    Color::Cyan
                } else if share < 0.5 {
                    Color::Green
                } else if share < 0.75 {
                    Color::Yellow
                } else {
                    Color::Red
                };
                let style = Style::new().fg(color);
                if self.dim { style.dimmed() } else { style }
            }
            _ => {
                let mut rgb = gradient(share);
                if self.dim {
                    rgb = soften(rgb);
                }
                Style::new().fg(self.color(rgb))
            }
        }
    }
}

fn lerp(a: u8, b: u8, t: f32) -> u8 {
    (a as f32 + (b as f32 - a as f32) * t).round() as u8
}

pub fn gradient(share: f32) -> Rgb {
    for pair in GRADIENT.windows(2) {
        let (start, a) = pair[0];
        let (end, b) = pair[1];
        if share <= end {
            let t = ((share - start) / (end - start)).clamp(0.0, 1.0);
            return (lerp(a.0, b.0, t), lerp(a.1, b.1, t), lerp(a.2, b.2, t));
        }
    }
    GRADIENT[GRADIENT.len() - 1].1
}

/// Lower saturation and brightness, for --dim
fn soften(rgb: Rgb) -> Rgb {
    let mix = |c: u8| lerp(c, GRAY.0, 0.55).saturating_sub(12);
    (mix(rgb.0), mix(rgb.1), mix(rgb.2))
}

/// Nearest color in the xterm 6x6x6 color cube
pub fn rgb_to_256(rgb: Rgb) -> u8 {
    const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    let nearest = |c: u8| {
        LEVELS
            .iter()
            .enumerate()
            .min_by_key(|(_, l)| (**l as i16 - c as i16).abs())
            .map(|(i, _)| i as u8)
            .unwrap_or(0)
    };
    16 + 36 * nearest(rgb.0) + 6 * nearest(rgb.1) + nearest(rgb.2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_detect_color_level() {
        assert_eq!(
            ColorLevel::detect(Some("truecolor"), Some("xterm")),
            ColorLevel::TrueColor
        );
        assert_eq!(
            ColorLevel::detect(Some("24bit"), None),
            ColorLevel::TrueColor
        );
        assert_eq!(
            ColorLevel::detect(None, Some("xterm-256color")),
            ColorLevel::Ansi256
        );
        assert_eq!(
            ColorLevel::detect(Some(""), Some("xterm")),
            ColorLevel::Basic
        );
        assert_eq!(ColorLevel::detect(None, None), ColorLevel::Basic);
    }

    #[test]
    fn test_gradient_ends() {
        assert_eq!(gradient(0.0), GRADIENT[0].1);
        assert_eq!(gradient(1.0), GRADIENT[4].1);
        assert_eq!(gradient(0.5), GRADIENT[2].1);
    }

    #[test]
    fn test_rgb_to_256() {
        assert_eq!(rgb_to_256((0, 0, 0)), 16);
        assert_eq!(rgb_to_256((255, 255, 255)), 231);
        assert_eq!(rgb_to_256((255, 0, 0)), 196);
    }

    #[test]
    fn test_plain_palette_has_no_codes() {
        let p = Palette::plain();
        assert_eq!(p.share(0.5).paint("x").to_string(), "x");
        assert_eq!(p.connector().paint("x").to_string(), "x");
        assert_eq!(p.track().paint("x").to_string(), "x");
        assert_eq!(p.bold().paint("x").to_string(), "x");
    }

    #[test]
    fn test_mono_has_no_hues() {
        let p = Palette {
            level: ColorLevel::TrueColor,
            theme: Theme::Mono,
            dim: false,
        };
        let s = p.share(0.9).paint("x").to_string();
        assert!(!s.contains("38;"), "{s:?}");
        let s = p.connector().paint("x").to_string();
        assert!(!s.contains("38;"), "{s:?}");
    }
}
