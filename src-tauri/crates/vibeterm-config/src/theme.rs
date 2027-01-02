//! 主题数据结构 + 内置主题
//!
//! 内置:Vibe(自家原创默认)+ Catppuccin Mocha
//! 补全 10 套(Nord / Tokyo Night / GitHub Light / Solarized 等)

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
pub struct Theme {
    pub schema_version: u32,
    pub id: String,
    pub name: String,
    pub appearance: String, // "dark" | "light"
    pub author: String,
    pub shell: ThemeShell,
    pub terminal: ThemeTerminal,
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
pub struct ThemeShell {
    pub background: String,
    pub surface: String,
    pub border: String,
    pub text_primary: String,
    pub text_secondary: String,
    pub accent: String,
    pub accent_subtle: String,
    pub status_running: String,
    pub status_waiting: String,
    pub status_idle: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
pub struct ThemeTerminal {
    pub background: String,
    pub foreground: String,
    pub cursor: String,
    pub selection_bg: String,
    pub black: String,
    pub red: String,
    pub green: String,
    pub yellow: String,
    pub blue: String,
    pub magenta: String,
    pub cyan: String,
    pub white: String,
    pub bright_black: String,
    pub bright_red: String,
    pub bright_green: String,
    pub bright_yellow: String,
    pub bright_blue: String,
    pub bright_magenta: String,
    pub bright_cyan: String,
    pub bright_white: String,
}

pub fn builtins() -> Vec<Theme> {
    // 顺序:Vibe 排首位作 default,其余按 1-9 列
    vec![
        vibe(),
        nord(),
        tokyo_night(),
        catppuccin_mocha(),
        catppuccin_latte(),
        solarized_dark(),
        solarized_light(),
        github_light(),
        one_dark_pro(),
        gruvbox(),
    ]
}

pub(crate) fn vibe() -> Theme {
    Theme {
        schema_version: 1,
        id: "vibe".into(),
        name: "Vibe".into(),
        appearance: "dark".into(),
        author: "Built-in".into(),
        shell: ThemeShell {
            background: "#0d0e14".into(),
            surface: "#161821".into(),
            border: "#252836".into(),
            text_primary: "#e6e8ed".into(),
            text_secondary: "#8e95a8".into(),
            accent: "#7c9cff".into(),
            accent_subtle: "#212842".into(),
            status_running: "#7cb3ff".into(),
            status_waiting: "#ffb86c".into(),
            status_idle: "#525569".into(),
        },
        terminal: ThemeTerminal {
            background: "#0d0e14".into(),
            foreground: "#e6e8ed".into(),
            cursor: "#7c9cff".into(),
            selection_bg: "#2b3358".into(),
            black: "#1a1c25".into(),
            red: "#ff6b81".into(),
            green: "#9eea6a".into(),
            yellow: "#ffd866".into(),
            blue: "#7c9cff".into(),
            magenta: "#c792ea".into(),
            cyan: "#62d6e8".into(),
            white: "#cfd2da".into(),
            bright_black: "#646a82".into(),
            bright_red: "#ff8598".into(),
            bright_green: "#b3f285".into(),
            bright_yellow: "#ffe285".into(),
            bright_blue: "#99b3ff".into(),
            bright_magenta: "#d7a8f5".into(),
            bright_cyan: "#80e3f2".into(),
            bright_white: "#f0f2f7".into(),
        },
    }
}

fn nord() -> Theme {
    Theme {
        schema_version: 1,
        id: "nord".into(),
        name: "Nord".into(),
        appearance: "dark".into(),
        author: "Built-in (based on nordtheme.com)".into(),
        shell: ThemeShell {
            background: "#2e3440".into(),
            surface: "#272c36".into(),
            border: "#3e4656".into(),
            text_primary: "#eceff4".into(),
            text_secondary: "#a5b1c7".into(),
            accent: "#88c0d0".into(),
            accent_subtle: "#364659".into(),
            status_running: "#81a1c1".into(),
            status_waiting: "#ebcb8b".into(),
            status_idle: "#59647a".into(),
        },
        terminal: ThemeTerminal {
            background: "#2e3440".into(),
            foreground: "#d8dee9".into(),
            cursor: "#d8dee9".into(),
            selection_bg: "#434c5e".into(),
            black: "#3b4252".into(),
            red: "#c96b74".into(),
            green: "#a3be8c".into(),
            yellow: "#ebcb8b".into(),
            blue: "#81a1c1".into(),
            magenta: "#b48ead".into(),
            cyan: "#88c0d0".into(),
            white: "#e5e9f0".into(),
            bright_black: "#707e99".into(),
            bright_red: "#d87f88".into(),
            bright_green: "#b4ce9e".into(),
            bright_yellow: "#f2d69d".into(),
            bright_blue: "#94b3d1".into(),
            bright_magenta: "#c5a1bf".into(),
            bright_cyan: "#8fbcbb".into(),
            bright_white: "#eceff4".into(),
        },
    }
}

fn tokyo_night() -> Theme {
    Theme {
        schema_version: 1,
        id: "tokyo-night".into(),
        name: "Tokyo Night".into(),
        appearance: "dark".into(),
        author: "Built-in (based on enkia/tokyo-night)".into(),
        shell: ThemeShell {
            background: "#1a1b26".into(),
            surface: "#16161e".into(),
            border: "#292e42".into(),
            text_primary: "#c0caf5".into(),
            text_secondary: "#9aa5ce".into(),
            accent: "#7aa2f7".into(),
            accent_subtle: "#24304f".into(),
            status_running: "#7aa2f7".into(),
            status_waiting: "#e0af68".into(),
            status_idle: "#565f89".into(),
        },
        terminal: ThemeTerminal {
            background: "#1a1b26".into(),
            foreground: "#c0caf5".into(),
            cursor: "#c0caf5".into(),
            selection_bg: "#33467c".into(),
            black: "#15161e".into(),
            red: "#f7768e".into(),
            green: "#9ece6a".into(),
            yellow: "#e0af68".into(),
            blue: "#7aa2f7".into(),
            magenta: "#bb9af7".into(),
            cyan: "#7dcfff".into(),
            white: "#a9b1d6".into(),
            bright_black: "#646e99".into(),
            bright_red: "#ff899d".into(),
            bright_green: "#afd67a".into(),
            bright_yellow: "#e9bd7c".into(),
            bright_blue: "#8db0ff".into(),
            bright_magenta: "#c8abff".into(),
            bright_cyan: "#97d8ff".into(),
            bright_white: "#dce3ff".into(),
        },
    }
}

fn catppuccin_latte() -> Theme {
    Theme {
        schema_version: 1,
        id: "catppuccin-latte".into(),
        name: "Catppuccin Latte".into(),
        appearance: "light".into(),
        author: "Built-in".into(),
        shell: ThemeShell {
            background: "#eff1f5".into(),
            surface: "#e6e9ef".into(),
            border: "#ccd0da".into(),
            text_primary: "#40435a".into(),
            text_secondary: "#585b73".into(),
            accent: "#8839ef".into(),
            accent_subtle: "#dbd3ef".into(),
            status_running: "#1e66f5".into(),
            status_waiting: "#a86200".into(),
            status_idle: "#8c8fa1".into(),
        },
        terminal: ThemeTerminal {
            background: "#eff1f5".into(),
            foreground: "#40435a".into(),
            cursor: "#dc8a78".into(),
            selection_bg: "#cfc9e6".into(),
            black: "#40435a".into(),
            red: "#d20f39".into(),
            green: "#348422".into(),
            yellow: "#a86200".into(),
            blue: "#1e66f5".into(),
            magenta: "#b83b9c".into(),
            cyan: "#158188".into(),
            white: "#63667d".into(),
            bright_black: "#585b73".into(),
            bright_red: "#b80d32".into(),
            bright_green: "#2a6e1c".into(),
            bright_yellow: "#8f5300".into(),
            bright_blue: "#1656d6".into(),
            bright_magenta: "#9f2f86".into(),
            bright_cyan: "#106b71".into(),
            bright_white: "#40435a".into(),
        },
    }
}

fn solarized_dark() -> Theme {
    Theme {
        schema_version: 1,
        id: "solarized-dark".into(),
        name: "Solarized Dark".into(),
        appearance: "dark".into(),
        author: "Built-in (Ethan Schoonover)".into(),
        shell: ThemeShell {
            background: "#002b36".into(),
            surface: "#073642".into(),
            border: "#194d5c".into(),
            text_primary: "#eee8d5".into(),
            text_secondary: "#9eaeae".into(),
            accent: "#3598de".into(),
            accent_subtle: "#104554".into(),
            status_running: "#3598de".into(),
            status_waiting: "#d19a00".into(),
            status_idle: "#657b83".into(),
        },
        terminal: ThemeTerminal {
            background: "#002b36".into(),
            foreground: "#9eaeae".into(),
            cursor: "#eee8d5".into(),
            selection_bg: "#144d5e".into(),
            black: "#073642".into(),
            red: "#dc322f".into(),
            green: "#859900".into(),
            yellow: "#b58900".into(),
            blue: "#268bd2".into(),
            magenta: "#d33682".into(),
            cyan: "#2aa198".into(),
            white: "#eee8d5".into(),
            bright_black: "#657b83".into(),
            bright_red: "#cb4b16".into(),
            bright_green: "#9eb300".into(),
            bright_yellow: "#d4a017".into(),
            bright_blue: "#4aa3e0".into(),
            bright_magenta: "#8c90dc".into(),
            bright_cyan: "#3cc0b6".into(),
            bright_white: "#fdf6e3".into(),
        },
    }
}

fn solarized_light() -> Theme {
    Theme {
        schema_version: 1,
        id: "solarized-light".into(),
        name: "Solarized Light".into(),
        appearance: "light".into(),
        author: "Built-in (Ethan Schoonover)".into(),
        shell: ThemeShell {
            background: "#fdf6e3".into(),
            surface: "#eee8d5".into(),
            border: "#d3cbb8".into(),
            text_primary: "#073642".into(),
            text_secondary: "#4c6168".into(),
            accent: "#1a75b8".into(),
            accent_subtle: "#d0dfd8".into(),
            status_running: "#1a75b8".into(),
            status_waiting: "#9a6b00".into(),
            status_idle: "#7b8d90".into(),
        },
        terminal: ThemeTerminal {
            background: "#fdf6e3".into(),
            foreground: "#4c6168".into(),
            cursor: "#073642".into(),
            selection_bg: "#cbd9c5".into(),
            black: "#073642".into(),
            red: "#cb2d2a".into(),
            green: "#6a7a00".into(),
            yellow: "#9a6b00".into(),
            blue: "#1a75b8".into(),
            magenta: "#c02d74".into(),
            cyan: "#1f857d".into(),
            white: "#586e75".into(),
            bright_black: "#586e75".into(),
            bright_red: "#b84214".into(),
            bright_green: "#586600".into(),
            bright_yellow: "#825a00".into(),
            bright_blue: "#14629c".into(),
            bright_magenta: "#5b60b5".into(),
            bright_cyan: "#186e67".into(),
            bright_white: "#073642".into(),
        },
    }
}

fn github_light() -> Theme {
    Theme {
        schema_version: 1,
        id: "github-light".into(),
        name: "GitHub Light".into(),
        appearance: "light".into(),
        author: "Built-in (GitHub Primer)".into(),
        shell: ThemeShell {
            background: "#ffffff".into(),
            surface: "#f6f8fa".into(),
            border: "#d0d7de".into(),
            text_primary: "#1f2328".into(),
            text_secondary: "#59636e".into(),
            accent: "#0969da".into(),
            accent_subtle: "#d4e8ff".into(),
            status_running: "#0969da".into(),
            status_waiting: "#9a6700".into(),
            status_idle: "#818b98".into(),
        },
        terminal: ThemeTerminal {
            background: "#ffffff".into(),
            foreground: "#1f2328".into(),
            cursor: "#0969da".into(),
            selection_bg: "#c2e0ff".into(),
            black: "#1f2328".into(),
            red: "#cf222e".into(),
            green: "#116329".into(),
            yellow: "#9a6700".into(),
            blue: "#0969da".into(),
            magenta: "#8250df".into(),
            cyan: "#1b7c83".into(),
            white: "#59636e".into(),
            bright_black: "#57606a".into(),
            bright_red: "#a40e26".into(),
            bright_green: "#1a7f37".into(),
            bright_yellow: "#7d4e00".into(),
            bright_blue: "#0550ae".into(),
            bright_magenta: "#6639ba".into(),
            bright_cyan: "#136068".into(),
            bright_white: "#1f2328".into(),
        },
    }
}

fn one_dark_pro() -> Theme {
    Theme {
        schema_version: 1,
        id: "one-dark-pro".into(),
        name: "One Dark Pro".into(),
        appearance: "dark".into(),
        author: "Built-in (Atom One Dark)".into(),
        shell: ThemeShell {
            background: "#282c34".into(),
            surface: "#21252b".into(),
            border: "#383e4a".into(),
            text_primary: "#d0d7e3".into(),
            text_secondary: "#929bab".into(),
            accent: "#61afef".into(),
            accent_subtle: "#2c384a".into(),
            status_running: "#61afef".into(),
            status_waiting: "#e5c07b".into(),
            status_idle: "#636b78".into(),
        },
        terminal: ThemeTerminal {
            background: "#282c34".into(),
            foreground: "#c5ccd9".into(),
            cursor: "#528bff".into(),
            selection_bg: "#3e485c".into(),
            black: "#1e222a".into(),
            red: "#e06c75".into(),
            green: "#98c379".into(),
            yellow: "#e5c07b".into(),
            blue: "#61afef".into(),
            magenta: "#c678dd".into(),
            cyan: "#56b6c2".into(),
            white: "#abb2bf".into(),
            bright_black: "#747d8f".into(),
            bright_red: "#eb828a".into(),
            bright_green: "#add390".into(),
            bright_yellow: "#edd096".into(),
            bright_blue: "#7cc0f7".into(),
            bright_magenta: "#d592e8".into(),
            bright_cyan: "#6fc7d2".into(),
            bright_white: "#f0f4fa".into(),
        },
    }
}

fn gruvbox() -> Theme {
    Theme {
        schema_version: 1,
        id: "gruvbox".into(),
        name: "Gruvbox".into(),
        appearance: "dark".into(),
        author: "Built-in (morhetz)".into(),
        shell: ThemeShell {
            background: "#282828".into(),
            surface: "#1d2021".into(),
            border: "#3c3836".into(),
            text_primary: "#ebdbb2".into(),
            text_secondary: "#b0a18c".into(),
            accent: "#fabd2f".into(),
            accent_subtle: "#3b3428".into(),
            status_running: "#83a598".into(),
            status_waiting: "#fabd2f".into(),
            status_idle: "#7c6f64".into(),
        },
        terminal: ThemeTerminal {
            background: "#282828".into(),
            foreground: "#ebdbb2".into(),
            cursor: "#ebdbb2".into(),
            selection_bg: "#4e463e".into(),
            black: "#1d2021".into(),
            red: "#ea6962".into(),
            green: "#a9b665".into(),
            yellow: "#d8a657".into(),
            blue: "#7daea3".into(),
            magenta: "#d3869b".into(),
            cyan: "#89b482".into(),
            white: "#d4be98".into(),
            bright_black: "#928374".into(),
            bright_red: "#fb4934".into(),
            bright_green: "#b8bb26".into(),
            bright_yellow: "#fabd2f".into(),
            bright_blue: "#83a598".into(),
            bright_magenta: "#e09aae".into(),
            bright_cyan: "#8ec07c".into(),
            bright_white: "#fbf1c7".into(),
        },
    }
}

fn catppuccin_mocha() -> Theme {
    Theme {
        schema_version: 1,
        id: "catppuccin-mocha".into(),
        name: "Catppuccin Mocha".into(),
        appearance: "dark".into(),
        author: "Built-in".into(),
        shell: ThemeShell {
            background: "#1e1e2e".into(),
            surface: "#181825".into(),
            border: "#313244".into(),
            text_primary: "#cdd6f4".into(),
            text_secondary: "#a6adc8".into(),
            accent: "#cba6f7".into(),
            accent_subtle: "#2c2842".into(),
            status_running: "#89b4fa".into(),
            status_waiting: "#f9e2af".into(),
            status_idle: "#585b70".into(),
        },
        terminal: ThemeTerminal {
            background: "#1e1e2e".into(),
            foreground: "#cdd6f4".into(),
            cursor: "#f5e0dc".into(),
            selection_bg: "#45475a".into(),
            black: "#45475a".into(),
            red: "#f38ba8".into(),
            green: "#a6e3a1".into(),
            yellow: "#f9e2af".into(),
            blue: "#89b4fa".into(),
            magenta: "#f5c2e7".into(),
            cyan: "#94e2d5".into(),
            white: "#bac2de".into(),
            bright_black: "#6c7086".into(),
            bright_red: "#f59ab3".into(),
            bright_green: "#b5eab1".into(),
            bright_yellow: "#fae8bf".into(),
            bright_blue: "#9cc1fb".into(),
            bright_magenta: "#f7ceec".into(),
            bright_cyan: "#a7e8de".into(),
            bright_white: "#cdd6f4".into(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_hex(hex: &str) -> (f64, f64, f64) {
        let h = hex.strip_prefix('#').expect("hex must start with #");
        assert_eq!(h.len(), 6, "hex must be #rrggbb: {hex}");
        let r = u8::from_str_radix(&h[0..2], 16).unwrap() as f64 / 255.0;
        let g = u8::from_str_radix(&h[2..4], 16).unwrap() as f64 / 255.0;
        let b = u8::from_str_radix(&h[4..6], 16).unwrap() as f64 / 255.0;
        (r, g, b)
    }

    fn rel_luminance(hex: &str) -> f64 {
        let (r, g, b) = parse_hex(hex);
        let lin = |c: f64| {
            if c <= 0.03928 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b)
    }

    fn contrast(a: &str, b: &str) -> f64 {
        let la = rel_luminance(a);
        let lb = rel_luminance(b);
        let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
        (hi + 0.05) / (lo + 0.05)
    }

    #[test]
    fn builtin_themes_meet_wcag_and_legibility_floors() {
        let all = builtins();
        assert_eq!(all.len(), 10);
        for th in &all {
            let s = &th.shell;
            let t = &th.terminal;
            let is_dark = th.appearance == "dark";
            assert!(
                th.appearance == "dark" || th.appearance == "light",
                "{}: invalid appearance {}",
                th.id,
                th.appearance
            );

            // Shell readability & active-row separation
            assert!(
                contrast(&s.text_primary, &s.background) >= 7.0,
                "{}: text_primary/background contrast too low",
                th.id
            );
            assert!(
                contrast(&s.text_primary, &s.surface) >= 7.0,
                "{}: text_primary/surface contrast too low",
                th.id
            );
            assert!(
                contrast(&s.text_primary, &s.accent_subtle) >= 5.5,
                "{}: text_primary/accent_subtle contrast too low",
                th.id
            );
            assert!(
                contrast(&s.text_secondary, &s.background) >= 4.5,
                "{}: text_secondary/background contrast too low",
                th.id
            );
            assert!(
                contrast(&s.text_secondary, &s.surface) >= 4.5,
                "{}: text_secondary/surface contrast too low",
                th.id
            );
            assert!(
                contrast(&s.text_secondary, &s.accent_subtle) >= 3.8,
                "{}: text_secondary/accent_subtle contrast too low",
                th.id
            );
            assert!(
                contrast(&s.background, &s.accent) >= 4.5,
                "{}: primary button (background on accent) contrast too low",
                th.id
            );
            assert_ne!(
                s.accent_subtle.to_lowercase(),
                s.surface.to_lowercase(),
                "{}: accent_subtle must differ from surface",
                th.id
            );
            assert!(
                contrast(&s.accent_subtle, &s.surface) >= if is_dark { 1.12 } else { 1.10 },
                "{}: accent_subtle/surface separation too weak",
                th.id
            );
            assert!(
                contrast(&s.status_running, &s.surface) >= 3.5,
                "{}: status_running/surface contrast too low",
                th.id
            );
            assert!(
                contrast(&s.status_waiting, &s.surface) >= 3.5,
                "{}: status_waiting/surface contrast too low",
                th.id
            );

            // Terminal foreground, dim text, selection, and ANSI palette
            assert!(
                contrast(&t.foreground, &t.background) >= 5.5,
                "{}: terminal foreground/background contrast too low",
                th.id
            );
            assert!(
                contrast(&t.bright_black, &t.background) >= if is_dark { 3.0 } else { 4.5 },
                "{}: terminal bright_black (dim text) contrast too low",
                th.id
            );
            assert!(
                contrast(&t.selection_bg, &t.background) >= 1.30,
                "{}: terminal selection_bg contrast too low",
                th.id
            );
            assert!(
                contrast(&t.white, &t.background) >= 3.5,
                "{}: terminal white contrast too low",
                th.id
            );
            assert!(
                contrast(&t.bright_white, &t.background) >= 4.5,
                "{}: terminal bright_white contrast too low",
                th.id
            );
            if is_dark {
                assert_ne!(
                    t.black.to_lowercase(),
                    t.background.to_lowercase(),
                    "{}: dark terminal black must not equal background",
                    th.id
                );
            }
            for (label, color) in [
                ("red", &t.red),
                ("green", &t.green),
                ("yellow", &t.yellow),
                ("blue", &t.blue),
                ("magenta", &t.magenta),
                ("cyan", &t.cyan),
                ("bright_red", &t.bright_red),
                ("bright_green", &t.bright_green),
                ("bright_yellow", &t.bright_yellow),
                ("bright_blue", &t.bright_blue),
                ("bright_magenta", &t.bright_magenta),
                ("bright_cyan", &t.bright_cyan),
            ] {
                assert!(
                    contrast(color, &t.background) >= 3.2,
                    "{}: terminal ANSI {label} ({color}) contrast too low ({:.2})",
                    th.id,
                    contrast(color, &t.background)
                );
            }
        }
    }

    #[test]
    fn builtin_themes_match_site_mirror() {
        let site_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../site/src/data/themes.ts");
        let ts = std::fs::read_to_string(&site_path).expect("site/src/data/themes.ts must exist");
        for th in builtins() {
            let marker = format!("id: '{}',", th.id);
            let start = ts
                .find(&marker)
                .unwrap_or_else(|| panic!("site themes.ts missing id {}", th.id));
            let next_block = ts[start + marker.len()..]
                .find("  {\n    id: '")
                .map(|off| start + marker.len() + off)
                .unwrap_or(ts.len());
            let block = &ts[start..next_block];

            for (key, val) in [
                ("background", &th.shell.background),
                ("surface", &th.shell.surface),
                ("border", &th.shell.border),
                ("textPrimary", &th.shell.text_primary),
                ("textSecondary", &th.shell.text_secondary),
                ("accent", &th.shell.accent),
                ("accentSubtle", &th.shell.accent_subtle),
                ("statusRunning", &th.shell.status_running),
                ("statusWaiting", &th.shell.status_waiting),
                ("statusIdle", &th.shell.status_idle),
                ("foreground", &th.terminal.foreground),
                ("cursor", &th.terminal.cursor),
                ("selectionBg", &th.terminal.selection_bg),
                ("black", &th.terminal.black),
                ("red", &th.terminal.red),
                ("green", &th.terminal.green),
                ("yellow", &th.terminal.yellow),
                ("blue", &th.terminal.blue),
                ("magenta", &th.terminal.magenta),
                ("cyan", &th.terminal.cyan),
                ("white", &th.terminal.white),
                ("brightBlack", &th.terminal.bright_black),
                ("brightRed", &th.terminal.bright_red),
                ("brightGreen", &th.terminal.bright_green),
                ("brightYellow", &th.terminal.bright_yellow),
                ("brightBlue", &th.terminal.bright_blue),
                ("brightMagenta", &th.terminal.bright_magenta),
                ("brightCyan", &th.terminal.bright_cyan),
                ("brightWhite", &th.terminal.bright_white),
            ] {
                let needle = format!("{key}: '{val}'");
                assert!(
                    block.contains(&needle),
                    "site/src/data/themes.ts out of sync for {} -> expected `{needle}`",
                    th.id
                );
            }
        }
    }
}
