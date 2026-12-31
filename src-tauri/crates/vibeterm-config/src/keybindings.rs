//! keybindings.toml — 用户自定义快捷键
//!
//! 结构:
//!   bindings = [
//!     { command = "new_task",        keys = "Mod+N" },
//!     { command = "command_palette", keys = "Mod+K" },
//!     ...
//!   ]
//!
//! 用户文件不存在时返回默认键位(default_bindings)
//! Web 端拉到后绑定全局快捷键监听

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
pub struct KeybindingEntry {
    pub command: String,
    pub keys: String,
    #[serde(default)]
    pub when: Option<String>, // 上下文限制
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
pub struct KeybindingsFile {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub bindings: Vec<KeybindingEntry>,
}

fn default_schema_version() -> u32 {
    1
}

impl KeybindingsFile {
    pub fn load() -> Self {
        let p = match super::keybindings_toml_path() {
            Ok(p) => p,
            Err(_) => return Self::default(),
        };
        if !p.exists() {
            return Self::default();
        }
        match std::fs::read_to_string(&p) {
            Ok(s) => match toml::from_str::<Self>(&s) {
                Ok(loaded) => loaded.with_missing_defaults(),
                Err(e) => {
                    tracing::warn!(err = %e, "keybindings parse failed, fallback default");
                    Self::default()
                }
            },
            Err(_) => Self::default(),
        }
    }

    /// 升级兼容:若老版本保存的 `keybindings.toml` 缺少新版本新增的 command,
    /// 在不改动用户既有键位且不撞键的前提下自动补齐缺失默认项。
    fn with_missing_defaults(mut self) -> Self {
        let defaults = Self::default();
        for def in defaults.bindings {
            let has_cmd = self.bindings.iter().any(|b| b.command == def.command);
            if !has_cmd {
                let chord_taken = self
                    .bindings
                    .iter()
                    .any(|b| b.keys.eq_ignore_ascii_case(&def.keys));
                if !chord_taken {
                    self.bindings.push(def);
                }
            }
        }
        self
    }

    pub fn save(&self) -> Result<(), super::ConfigError> {
        let p = super::keybindings_toml_path()?;
        let s = toml::to_string_pretty(self)?;
        super::atomic_write(&p, s.as_bytes())
    }
}

fn bind(cmd: &str, k: &str) -> KeybindingEntry {
    KeybindingEntry {
        command: cmd.into(),
        keys: k.into(),
        when: None,
    }
}

#[cfg(any(target_os = "macos", test))]
fn default_macos_bindings() -> Vec<KeybindingEntry> {
    vec![
        bind("command_palette", "Mod+K"),
        bind("new_task", "Mod+N"),
        bind("new_terminal", "Mod+T"),
        bind("close_terminal", "Mod+W"),
        bind("next_task", "Mod+]"),
        bind("prev_task", "Mod+["),
        bind("jump_attention_task", "Mod+Shift+U"),
        bind("jump_last_task", "Mod+Shift+J"),
        bind("split_horizontal", "Mod+D"),
        bind("split_vertical", "Mod+Shift+D"),
        bind("close_split", "Mod+Shift+W"),
        bind("focus_split_left", "Mod+Alt+ArrowLeft"),
        bind("focus_split_right", "Mod+Alt+ArrowRight"),
        bind("focus_split_up", "Mod+Alt+ArrowUp"),
        bind("focus_split_down", "Mod+Alt+ArrowDown"),
        bind("toggle_split_zoom", "Mod+Shift+Enter"),
        bind("font_size_up", "Mod+="),
        bind("font_size_down", "Mod+-"),
        bind("font_size_reset", "Mod+0"),
        bind("find_in_terminal", "Mod+F"),
        bind("jump_prev_prompt", "Mod+ArrowUp"),
        bind("jump_next_prompt", "Mod+ArrowDown"),
        bind("quick_select", "Mod+Shift+H"),
        bind("scroll_to_bottom", "Mod+End"),
        bind("open_settings", "Mod+,"),
        // prompt picker — 默认双击 Mod (macOS=Cmd / Win+Linux=Ctrl).
        // 不送字符流, agent TUI (codex/claude code/aider) 内都生效.
        // 即使 300ms 内连按两次误触发, 也有两层防御保证不会误干扰用户输入:
        //   1. highlighted 初始 -1, 没主动选 Enter 不 insert
        //   2. listener 注册时挂在 owner scope, 不会 leak 累积
        // 用户偏好改为 chord (Mod+Shift+P) 或换双击键 (DoubleTap+Shift) 可在设置改.
        bind("prompt_picker", "DoubleTap+Mod"),
    ]
}

/// Windows / Linux 主流终端快捷键(避免与 shell 的 Ctrl+C/D/F/K/N/P/R/T/V/W/[/] 冲突)。
#[cfg(any(not(target_os = "macos"), test))]
fn default_non_macos_bindings() -> Vec<KeybindingEntry> {
    vec![
        bind("command_palette", "Ctrl+Shift+P"),
        bind("new_task", "Ctrl+Shift+N"),
        bind("new_terminal", "Ctrl+Shift+T"),
        bind("close_terminal", "Ctrl+Shift+W"),
        bind("next_task", "Ctrl+Shift+]"),
        bind("prev_task", "Ctrl+Shift+["),
        bind("jump_attention_task", "Ctrl+Shift+U"),
        bind("jump_last_task", "Ctrl+Shift+J"),
        bind("split_horizontal", "Ctrl+Shift+D"),
        bind("split_vertical", "Alt+Shift+D"),
        bind("close_split", "Alt+Shift+W"),
        bind("focus_split_left", "Alt+Shift+ArrowLeft"),
        bind("focus_split_right", "Alt+Shift+ArrowRight"),
        bind("focus_split_up", "Alt+Shift+ArrowUp"),
        bind("focus_split_down", "Alt+Shift+ArrowDown"),
        bind("toggle_split_zoom", "Ctrl+Shift+Enter"),
        bind("font_size_up", "Mod+="),
        bind("font_size_down", "Mod+-"),
        bind("font_size_reset", "Mod+0"),
        bind("find_in_terminal", "Ctrl+Shift+F"),
        bind("jump_prev_prompt", "Ctrl+Shift+ArrowUp"),
        bind("jump_next_prompt", "Ctrl+Shift+ArrowDown"),
        bind("quick_select", "Ctrl+Shift+H"),
        bind("scroll_to_bottom", "Mod+End"),
        bind("open_settings", "Mod+,"),
        bind("prompt_picker", "DoubleTap+Mod"),
    ]
}

impl Default for KeybindingsFile {
    /// 平台感知默认键位:macOS 用 Cmd(Mod),Windows/Linux 用 Ctrl+Shift / Alt+Shift 避开 shell 控制符与 AltGr。
    fn default() -> Self {
        #[cfg(target_os = "macos")]
        let bindings = default_macos_bindings();
        #[cfg(not(target_os = "macos"))]
        let bindings = default_non_macos_bindings();
        Self {
            schema_version: 1,
            bindings,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_macos_defaults_do_not_collide_with_shell_ctrl_keys() {
        let bindings = default_non_macos_bindings();
        let find = |cmd: &str| {
            bindings
                .iter()
                .find(|b| b.command == cmd)
                .map(|b| b.keys.as_str())
        };
        assert_eq!(find("command_palette"), Some("Ctrl+Shift+P"));
        assert_eq!(find("new_task"), Some("Ctrl+Shift+N"));
        assert_eq!(find("new_terminal"), Some("Ctrl+Shift+T"));
        assert_eq!(find("close_terminal"), Some("Ctrl+Shift+W"));
        assert_eq!(find("next_task"), Some("Ctrl+Shift+]"));
        assert_eq!(find("prev_task"), Some("Ctrl+Shift+["));
        assert_eq!(find("split_horizontal"), Some("Ctrl+Shift+D"));
        assert_eq!(find("split_vertical"), Some("Alt+Shift+D"));
        assert_eq!(find("close_split"), Some("Alt+Shift+W"));
        assert_eq!(find("find_in_terminal"), Some("Ctrl+Shift+F"));
        assert_eq!(find("prompt_picker"), Some("DoubleTap+Mod"));
        // 避免 Ctrl+Alt+<letter> 在 Windows 欧洲/国际键盘上撞 AltGr
        assert!(
            bindings.iter().all(|b| !b.keys.starts_with("Ctrl+Alt+")),
            "non-macOS default keybindings must not use Ctrl+Alt (AltGr collision)"
        );
        // 核对命令集合与 macOS 完全一致
        let mac_cmds: Vec<_> = default_macos_bindings()
            .into_iter()
            .map(|b| b.command)
            .collect();
        let non_mac_cmds: Vec<_> = bindings.into_iter().map(|b| b.command).collect();
        assert_eq!(mac_cmds, non_mac_cmds);
    }

    #[test]
    fn backfill_adds_new_defaults_without_overwriting_user_chords() {
        let partial = KeybindingsFile {
            schema_version: 1,
            bindings: vec![bind("command_palette", "Mod+Shift+P")],
        };
        let merged = partial.with_missing_defaults();
        assert_eq!(
            merged
                .bindings
                .iter()
                .find(|b| b.command == "command_palette")
                .map(|b| b.keys.as_str()),
            Some("Mod+Shift+P")
        );
        assert!(merged.bindings.iter().any(|b| b.command == "quick_select"));
        assert!(merged
            .bindings
            .iter()
            .any(|b| b.command == "jump_prev_prompt"));
        assert!(merged
            .bindings
            .iter()
            .any(|b| b.command == "toggle_split_zoom"));
    }
}
