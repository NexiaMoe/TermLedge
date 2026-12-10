#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl Rgb {
    pub const fn hex(v: u32) -> Self {
        Self(((v >> 16) & 0xFF) as u8, ((v >> 8) & 0xFF) as u8, (v & 0xFF) as u8)
    }
}

#[derive(Debug, Clone)]
pub struct TerminalTheme {
    pub id: &'static str,
    pub name: &'static str,
    pub is_dark: bool,
    pub chrome: Rgb,
    pub bg: Rgb,
    pub raised: Rgb,
    pub backdrop: Rgb,
    pub fg: Rgb,
    pub text_2: Rgb,
    pub text_3: Rgb,
    pub accent: Rgb,
    pub accent_text: Rgb,
    pub cursor: Rgb,
    pub selection_bg: Rgb,
    /// Standard 16 ANSI colors (0..8 normal, 8..16 bright).
    pub ansi: [Rgb; 16],
}

pub fn builtin_themes() -> Vec<TerminalTheme> {
    vec![
        TerminalTheme {
            id: "dark-copper",
            name: "Dark Copper",
            is_dark: true,
            chrome: Rgb::hex(0x2B2D31),
            bg: Rgb::hex(0x222428),
            raised: Rgb::hex(0x2E3136),
            backdrop: Rgb::hex(0x17191C),
            fg: Rgb::hex(0xE6E7E9),
            text_2: Rgb::hex(0xA9ADB5),
            text_3: Rgb::hex(0x71767F),
            accent: Rgb::hex(0xD4845A),
            accent_text: Rgb::hex(0x1B1210),
            cursor: Rgb::hex(0xD4845A),
            selection_bg: Rgb::hex(0x47362D),
            ansi: [
                Rgb::hex(0x2B2D31), Rgb::hex(0xF07A7E), Rgb::hex(0x63C376), Rgb::hex(0xE2B93B),
                Rgb::hex(0x6BA3E8), Rgb::hex(0xC28BE8), Rgb::hex(0x5CC4C1), Rgb::hex(0xC8CBD0),
                Rgb::hex(0x6C707A), Rgb::hex(0xF59699), Rgb::hex(0x83D492), Rgb::hex(0xEED06B),
                Rgb::hex(0x8CBAF0), Rgb::hex(0xD4AAF0), Rgb::hex(0x7FD6D4), Rgb::hex(0xF2F3F5),
            ],
        },
        TerminalTheme {
            id: "nord",
            name: "Nord",
            is_dark: true,
            chrome: Rgb::hex(0x242933),
            bg: Rgb::hex(0x2E3440),
            raised: Rgb::hex(0x3B4252),
            backdrop: Rgb::hex(0x1E222A),
            fg: Rgb::hex(0xD8DEE9),
            text_2: Rgb::hex(0xA5B1C2),
            text_3: Rgb::hex(0x717E96),
            accent: Rgb::hex(0x88C0D0),
            accent_text: Rgb::hex(0x1B2228),
            cursor: Rgb::hex(0x88C0D0),
            selection_bg: Rgb::hex(0x434C5E),
            ansi: [
                Rgb::hex(0x3B4252), Rgb::hex(0xBF616A), Rgb::hex(0xA3BE8C), Rgb::hex(0xEBCB8B),
                Rgb::hex(0x81A1C1), Rgb::hex(0xB48EAD), Rgb::hex(0x88C0D0), Rgb::hex(0xE5E9F0),
                Rgb::hex(0x4C566A), Rgb::hex(0xBF616A), Rgb::hex(0xA3BE8C), Rgb::hex(0xEBCB8B),
                Rgb::hex(0x81A1C1), Rgb::hex(0xB48EAD), Rgb::hex(0x8FBCBB), Rgb::hex(0xECEFF4),
            ],
        },
        TerminalTheme {
            id: "tokyo-night",
            name: "Tokyo Night",
            is_dark: true,
            chrome: Rgb::hex(0x16161E),
            bg: Rgb::hex(0x1A1B26),
            raised: Rgb::hex(0x24283B),
            backdrop: Rgb::hex(0x11121A),
            fg: Rgb::hex(0xC0CAF5),
            text_2: Rgb::hex(0x9AA5CE),
            text_3: Rgb::hex(0x6B7394),
            accent: Rgb::hex(0x7AA2F7),
            accent_text: Rgb::hex(0x111420),
            cursor: Rgb::hex(0xC0CAF5),
            selection_bg: Rgb::hex(0x33467C),
            ansi: [
                Rgb::hex(0x15161E), Rgb::hex(0xF7768E), Rgb::hex(0x9ECE6A), Rgb::hex(0xE0AF68),
                Rgb::hex(0x7AA2F7), Rgb::hex(0xBB9AF7), Rgb::hex(0x7DCFFF), Rgb::hex(0xA9B1D6),
                Rgb::hex(0x414868), Rgb::hex(0xF7768E), Rgb::hex(0x9ECE6A), Rgb::hex(0xE0AF68),
                Rgb::hex(0x7AA2F7), Rgb::hex(0xBB9AF7), Rgb::hex(0x7DCFFF), Rgb::hex(0xC0CAF5),
            ],
        },
        TerminalTheme {
            id: "catppuccin",
            name: "Catppuccin",
            is_dark: true,
            chrome: Rgb::hex(0x181825),
            bg: Rgb::hex(0x1E1E2E),
            raised: Rgb::hex(0x313244),
            backdrop: Rgb::hex(0x11111B),
            fg: Rgb::hex(0xCDD6F4),
            text_2: Rgb::hex(0xA6ADC8),
            text_3: Rgb::hex(0x7F849C),
            accent: Rgb::hex(0xCBA6F7),
            accent_text: Rgb::hex(0x181426),
            cursor: Rgb::hex(0xF5E0DC),
            selection_bg: Rgb::hex(0x45475A),
            ansi: [
                Rgb::hex(0x45475A), Rgb::hex(0xF38BA8), Rgb::hex(0xA6E3A1), Rgb::hex(0xF9E2AF),
                Rgb::hex(0x89B4FA), Rgb::hex(0xF5C2E7), Rgb::hex(0x94E2D5), Rgb::hex(0xBAC2DE),
                Rgb::hex(0x585B70), Rgb::hex(0xF38BA8), Rgb::hex(0xA6E3A1), Rgb::hex(0xF9E2AF),
                Rgb::hex(0x89B4FA), Rgb::hex(0xF5C2E7), Rgb::hex(0x94E2D5), Rgb::hex(0xA6ADC8),
            ],
        },
        TerminalTheme {
            id: "gruvbox",
            name: "Gruvbox",
            is_dark: true,
            chrome: Rgb::hex(0x1D2021),
            bg: Rgb::hex(0x282828),
            raised: Rgb::hex(0x3C3836),
            backdrop: Rgb::hex(0x141617),
            fg: Rgb::hex(0xEBDBB2),
            text_2: Rgb::hex(0xBDAE93),
            text_3: Rgb::hex(0x928374),
            accent: Rgb::hex(0xFE8019),
            accent_text: Rgb::hex(0x1D150D),
            cursor: Rgb::hex(0xEBDBB2),
            selection_bg: Rgb::hex(0x504945),
            ansi: [
                Rgb::hex(0x282828), Rgb::hex(0xCC241D), Rgb::hex(0x98971A), Rgb::hex(0xD79921),
                Rgb::hex(0x458588), Rgb::hex(0xB16286), Rgb::hex(0x689D6A), Rgb::hex(0xA89984),
                Rgb::hex(0x928374), Rgb::hex(0xFB4934), Rgb::hex(0xB8BB26), Rgb::hex(0xFABD2F),
                Rgb::hex(0x83A598), Rgb::hex(0xD3869B), Rgb::hex(0x8EC07C), Rgb::hex(0xEBDBB2),
            ],
        },
        TerminalTheme {
            id: "one-dark",
            name: "One Dark",
            is_dark: true,
            chrome: Rgb::hex(0x21252B),
            bg: Rgb::hex(0x282C34),
            raised: Rgb::hex(0x323842),
            backdrop: Rgb::hex(0x181B20),
            fg: Rgb::hex(0xABB2BF),
            text_2: Rgb::hex(0x8B92A0),
            text_3: Rgb::hex(0x636B78),
            accent: Rgb::hex(0x61AFEF),
            accent_text: Rgb::hex(0x121B24),
            cursor: Rgb::hex(0x528BFF),
            selection_bg: Rgb::hex(0x3E4451),
            ansi: [
                Rgb::hex(0x282C34), Rgb::hex(0xE06C75), Rgb::hex(0x98C379), Rgb::hex(0xE5C07B),
                Rgb::hex(0x61AFEF), Rgb::hex(0xC678DD), Rgb::hex(0x56B6C2), Rgb::hex(0xABB2BF),
                Rgb::hex(0x5C6370), Rgb::hex(0xE06C75), Rgb::hex(0x98C379), Rgb::hex(0xE5C07B),
                Rgb::hex(0x61AFEF), Rgb::hex(0xC678DD), Rgb::hex(0x56B6C2), Rgb::hex(0xFFFFFF),
            ],
        },
        TerminalTheme {
            id: "kanagawa",
            name: "Kanagawa",
            is_dark: true,
            chrome: Rgb::hex(0x16161D),
            bg: Rgb::hex(0x1F1F28),
            raised: Rgb::hex(0x2A2A37),
            backdrop: Rgb::hex(0x111118),
            fg: Rgb::hex(0xDCD7BA),
            text_2: Rgb::hex(0xB5AF93),
            text_3: Rgb::hex(0x727169),
            accent: Rgb::hex(0x7E9CD8),
            accent_text: Rgb::hex(0x141926),
            cursor: Rgb::hex(0xC8C093),
            selection_bg: Rgb::hex(0x2D4F67),
            ansi: [
                Rgb::hex(0x090618), Rgb::hex(0xC34043), Rgb::hex(0x76946A), Rgb::hex(0xC0A36E),
                Rgb::hex(0x7E9CD8), Rgb::hex(0x957FB8), Rgb::hex(0x6A9589), Rgb::hex(0xC8C093),
                Rgb::hex(0x727169), Rgb::hex(0xE82424), Rgb::hex(0x98BB6C), Rgb::hex(0xE6C384),
                Rgb::hex(0x7FB4CA), Rgb::hex(0x938AA9), Rgb::hex(0x7AA89F), Rgb::hex(0xDCD7BA),
            ],
        },
        TerminalTheme {
            id: "dracula",
            name: "Dracula",
            is_dark: true,
            chrome: Rgb::hex(0x21222C),
            bg: Rgb::hex(0x282A36),
            raised: Rgb::hex(0x343746),
            backdrop: Rgb::hex(0x191A21),
            fg: Rgb::hex(0xF8F8F2),
            text_2: Rgb::hex(0xBFBFD0),
            text_3: Rgb::hex(0x7B84A8),
            accent: Rgb::hex(0xBD93F9),
            accent_text: Rgb::hex(0x1B1526),
            cursor: Rgb::hex(0xF8F8F2),
            selection_bg: Rgb::hex(0x44475A),
            ansi: [
                Rgb::hex(0x21222C), Rgb::hex(0xFF5555), Rgb::hex(0x50FA7B), Rgb::hex(0xF1FA8C),
                Rgb::hex(0xBD93F9), Rgb::hex(0xFF79C6), Rgb::hex(0x8BE9FD), Rgb::hex(0xF8F8F2),
                Rgb::hex(0x6272A4), Rgb::hex(0xFF6E6E), Rgb::hex(0x69FF94), Rgb::hex(0xFFFFA5),
                Rgb::hex(0xD6ACFF), Rgb::hex(0xFF92DF), Rgb::hex(0xA4FFFF), Rgb::hex(0xFFFFFF),
            ],
        },
        TerminalTheme {
            id: "light-copper",
            name: "Light Copper",
            is_dark: false,
            chrome: Rgb::hex(0xECEDEF),
            bg: Rgb::hex(0xF7F7F8),
            raised: Rgb::hex(0xFFFFFF),
            backdrop: Rgb::hex(0xE2E4E8),
            fg: Rgb::hex(0x1F2328),
            text_2: Rgb::hex(0x59606B),
            text_3: Rgb::hex(0x8A919C),
            accent: Rgb::hex(0xA95B34),
            accent_text: Rgb::hex(0xFFFFFF),
            cursor: Rgb::hex(0xA95B34),
            selection_bg: Rgb::hex(0xE6D3C7),
            ansi: [
                Rgb::hex(0x1F2023), Rgb::hex(0xB42318), Rgb::hex(0x2F7D32), Rgb::hex(0x9A6B00),
                Rgb::hex(0x2B5EA7), Rgb::hex(0x7B4397), Rgb::hex(0x1D7874), Rgb::hex(0x5B5E66),
                Rgb::hex(0x6E727C), Rgb::hex(0xCD2B31), Rgb::hex(0x3B963F), Rgb::hex(0xB57F00),
                Rgb::hex(0x3973C4), Rgb::hex(0x9156B0), Rgb::hex(0x26928D), Rgb::hex(0x8A8D94),
            ],
        },
        TerminalTheme {
            id: "github-light",
            name: "GitHub Light",
            is_dark: false,
            chrome: Rgb::hex(0xF6F8FA),
            bg: Rgb::hex(0xFFFFFF),
            raised: Rgb::hex(0xFFFFFF),
            backdrop: Rgb::hex(0xEAECEF),
            fg: Rgb::hex(0x24292F),
            text_2: Rgb::hex(0x57606A),
            text_3: Rgb::hex(0x6E7781),
            accent: Rgb::hex(0x0969DA),
            accent_text: Rgb::hex(0xFFFFFF),
            cursor: Rgb::hex(0x0969DA),
            selection_bg: Rgb::hex(0xDDF4FF),
            ansi: [
                Rgb::hex(0x24292F), Rgb::hex(0xCF222E), Rgb::hex(0x116329), Rgb::hex(0x4D2D00),
                Rgb::hex(0x0969DA), Rgb::hex(0x8250DF), Rgb::hex(0x1B7C83), Rgb::hex(0x6E7781),
                Rgb::hex(0x57606A), Rgb::hex(0xA40E26), Rgb::hex(0x1A7F37), Rgb::hex(0x633C01),
                Rgb::hex(0x218BFF), Rgb::hex(0xA475F9), Rgb::hex(0x3192AA), Rgb::hex(0x8C959F),
            ],
        },
        TerminalTheme {
            id: "solarized-light",
            name: "Solarized Light",
            is_dark: false,
            chrome: Rgb::hex(0xEEE8D5),
            bg: Rgb::hex(0xFDF6E3),
            raised: Rgb::hex(0xFFFBF0),
            backdrop: Rgb::hex(0xE4DEC9),
            fg: Rgb::hex(0x586E75),
            text_2: Rgb::hex(0x657B83),
            text_3: Rgb::hex(0x839496),
            accent: Rgb::hex(0x1E6FA8),
            accent_text: Rgb::hex(0xFFFFFF),
            cursor: Rgb::hex(0x657B83),
            selection_bg: Rgb::hex(0xEEE8D5),
            ansi: [
                Rgb::hex(0x073642), Rgb::hex(0xDC322F), Rgb::hex(0x859900), Rgb::hex(0xB58900),
                Rgb::hex(0x268BD2), Rgb::hex(0xD33682), Rgb::hex(0x2AA198), Rgb::hex(0xEEE8D5),
                Rgb::hex(0x002B36), Rgb::hex(0xCB4B16), Rgb::hex(0x586E75), Rgb::hex(0x657B83),
                Rgb::hex(0x839496), Rgb::hex(0x6C71C4), Rgb::hex(0x93A1A1), Rgb::hex(0xFDF6E3),
            ],
        },
        TerminalTheme {
            id: "catppuccin-latte",
            name: "Catppuccin Latte",
            is_dark: false,
            chrome: Rgb::hex(0xE6E9EF),
            bg: Rgb::hex(0xEFF1F5),
            raised: Rgb::hex(0xFFFFFF),
            backdrop: Rgb::hex(0xDCE0E8),
            fg: Rgb::hex(0x4C4F69),
            text_2: Rgb::hex(0x6C6F85),
            text_3: Rgb::hex(0x8C8FA1),
            accent: Rgb::hex(0x8839EF),
            accent_text: Rgb::hex(0xFFFFFF),
            cursor: Rgb::hex(0xDC8A78),
            selection_bg: Rgb::hex(0xCCD0DA),
            ansi: [
                Rgb::hex(0x5C5F77), Rgb::hex(0xD20F39), Rgb::hex(0x40A02B), Rgb::hex(0xDF8E1D),
                Rgb::hex(0x1E66F5), Rgb::hex(0xEA76CB), Rgb::hex(0x179299), Rgb::hex(0xACB0BE),
                Rgb::hex(0x6C6F85), Rgb::hex(0xD20F39), Rgb::hex(0x40A02B), Rgb::hex(0xDF8E1D),
                Rgb::hex(0x1E66F5), Rgb::hex(0xEA76CB), Rgb::hex(0x179299), Rgb::hex(0xBCC0CC),
            ],
        },
    ]
}

pub fn theme_by_id(id: &str) -> TerminalTheme {
    let themes = builtin_themes();
    themes
        .iter()
        .find(|t| t.id == id)
        .cloned()
        .unwrap_or_else(|| themes.into_iter().next().expect("builtin themes non-empty"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn relative_luminance(c: Rgb) -> f64 {
        fn channel(v: u8) -> f64 {
            let s = f64::from(v) / 255.0;
            if s <= 0.03928 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        }
        0.2126 * channel(c.0) + 0.7152 * channel(c.1) + 0.0722 * channel(c.2)
    }

    fn contrast_ratio(a: Rgb, b: Rgb) -> f64 {
        let la = relative_luminance(a);
        let lb = relative_luminance(b);
        let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
        (hi + 0.05) / (lo + 0.05)
    }

    #[test]
    fn all_builtin_themes_have_accessible_accent_contrast() {
        for theme in builtin_themes() {
            let ratio = contrast_ratio(theme.accent, theme.accent_text);
            assert!(
                ratio >= 4.5,
                "theme '{}' accent contrast too low: {:.2}:1",
                theme.id,
                ratio
            );
        }
    }
}
