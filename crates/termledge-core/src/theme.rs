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
    pub bg: Rgb,
    pub fg: Rgb,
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
            bg: Rgb::hex(0x222428),
            fg: Rgb::hex(0xE6E7E9),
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
            bg: Rgb::hex(0x2E3440),
            fg: Rgb::hex(0xD8DEE9),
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
            bg: Rgb::hex(0x1A1B26),
            fg: Rgb::hex(0xC0CAF5),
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
            bg: Rgb::hex(0x1E1E2E),
            fg: Rgb::hex(0xCDD6F4),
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
            bg: Rgb::hex(0x282828),
            fg: Rgb::hex(0xEBDBB2),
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
            bg: Rgb::hex(0x282C34),
            fg: Rgb::hex(0xABB2BF),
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
            bg: Rgb::hex(0x1F1F28),
            fg: Rgb::hex(0xDCD7BA),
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
            bg: Rgb::hex(0x282A36),
            fg: Rgb::hex(0xF8F8F2),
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
            bg: Rgb::hex(0xF7F7F8),
            fg: Rgb::hex(0x1F2023),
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
            bg: Rgb::hex(0xFFFFFF),
            fg: Rgb::hex(0x24292F),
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
            bg: Rgb::hex(0xFDF6E3),
            fg: Rgb::hex(0x586E75),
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
            bg: Rgb::hex(0xEFF1F5),
            fg: Rgb::hex(0x4C4F69),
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
