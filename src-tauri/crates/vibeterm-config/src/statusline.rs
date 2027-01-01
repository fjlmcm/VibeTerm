//! statusline.toml — 状态栏自定义 (schema v2: 多 profile).
//!
//! 设计:
//!   - profiles: HashMap<String, ProfileConfig> — 按 agent_kind key (`default` / `claude` / `codex` / `aider` ...)
//!   - 运行时根据当前终端的 agent_kind 选 profile, 没匹配的 fallback 到 `default`
//!   - 用户可 add custom profile 给其他 agent / 程序

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// 一个状态栏 widget 项 (同 v1).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, specta::Type)]
#[serde(untagged)]
pub enum StatusLineItem {
    Bare(String),
    Detailed(StatusLineItemDetail),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, specta::Type)]
pub struct StatusLineItemDetail {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bold: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hide: Option<bool>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub metadata: HashMap<String, String>,
}

impl StatusLineItem {
    pub fn kind(&self) -> &str {
        match self {
            Self::Bare(s) => s,
            Self::Detailed(d) => &d.kind,
        }
    }
}

/// 一个 profile = 一个终端模式的状态栏.
/// key 在 file 层是 HashMap 的 key (例如 `default` / `claude` / `codex`),
/// display_name 是 UI 显示用的中文标签 (可选).
#[derive(Debug, Clone, Serialize, Deserialize, Default, specta::Type)]
pub struct ProfileConfig {
    /// UI 显示名 (例如 "终端" / "Claude" / "Codex"). 缺省用 key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// widget 列表, 数组顺序 = 显示顺序
    #[serde(default)]
    pub items: Vec<StatusLineItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
pub struct StatusLineFile {
    #[serde(default = "default_version")]
    pub schema_version: u32,
    /// 主题色开关
    #[serde(default = "default_true")]
    pub use_theme_colors: bool,
    /// profile 映射. key 跟 agent_kind 对齐 (`default` 用作未识别 agent 的 fallback).
    #[serde(default)]
    pub profiles: HashMap<String, ProfileConfig>,
}

fn default_version() -> u32 {
    3
}
fn default_true() -> bool {
    true
}

fn bare_item(s: &str) -> StatusLineItem {
    StatusLineItem::Bare(s.into())
}

fn default_agy_profile() -> ProfileConfig {
    ProfileConfig {
        display_name: Some("Antigravity".into()),
        items: vec![
            bare_item("current-dir"),
            bare_item("git-branch"),
            bare_item("separator"),
            bare_item("agy-model"),
            bare_item("agy-effort"),
            bare_item("agy-ctx"),
            bare_item("agy-burn-rate"),
        ],
    }
}

fn default_grok_profile() -> ProfileConfig {
    ProfileConfig {
        display_name: Some("Grok".into()),
        items: vec![
            bare_item("current-dir"),
            bare_item("git-branch"),
            bare_item("separator"),
            bare_item("grok-model"),
            bare_item("grok-effort"),
            bare_item("grok-ctx"),
        ],
    }
}

impl Default for StatusLineFile {
    /// 默认布局 — 已根据真实使用打磨简化 (= 作者实际在用的配置):
    ///   - default profile: cwd + worktree + branch + stash (4 项, 极简; 不含 pr-status 避免默认轮询 gh 联网)
    ///   - claude profile: plan/model/effort/ctx/短窗/长窗
    ///   - codex profile: plan/model/effort/ctx/短窗/长窗
    ///   - agy profile: model/effort/ctx/burn-rate
    ///   - grok profile: model/effort/ctx
    fn default() -> Self {
        let mut profiles = HashMap::new();
        profiles.insert(
            "default".into(),
            ProfileConfig {
                display_name: Some("终端".into()),
                items: vec![
                    bare_item("current-dir"),
                    bare_item("worktree-name"),
                    bare_item("git-branch"),
                    bare_item("git-stash-count"),
                ],
            },
        );
        profiles.insert(
            "claude".into(),
            ProfileConfig {
                display_name: Some("Claude".into()),
                items: vec![
                    bare_item("current-dir"),
                    bare_item("git-branch"),
                    bare_item("separator"),
                    bare_item("claude-plan"),
                    bare_item("claude-model"),
                    bare_item("claude-effort"),
                    bare_item("claude-ctx"),
                    bare_item("claude-5h"),
                    bare_item("claude-7d"),
                ],
            },
        );
        profiles.insert(
            "codex".into(),
            ProfileConfig {
                display_name: Some("Codex".into()),
                items: vec![
                    bare_item("current-dir"),
                    bare_item("git-branch"),
                    bare_item("separator"),
                    bare_item("codex-plan"),
                    bare_item("codex-model"),
                    bare_item("codex-effort"),
                    bare_item("codex-ctx"),
                    bare_item("codex-5h"),
                    bare_item("codex-7d"),
                ],
            },
        );
        profiles.insert("agy".into(), default_agy_profile());
        profiles.insert("grok".into(), default_grok_profile());
        Self {
            schema_version: 3,
            use_theme_colors: true,
            profiles,
        }
    }
}

#[derive(Deserialize)]
struct RawStatusLineFile {
    #[serde(default = "default_version")]
    schema_version: u32,
    #[serde(default = "default_true")]
    use_theme_colors: bool,
    #[serde(default)]
    profiles: HashMap<String, ProfileConfig>,
    /// v1 顶层 items 字段(v1→v3 迁移至 `profiles["default"]`)
    #[serde(default)]
    items: Option<Vec<StatusLineItem>>,
}

fn parse_statusline_toml(s: &str) -> Result<StatusLineFile, toml::de::Error> {
    let raw: RawStatusLineFile = toml::from_str(s)?;
    if raw.schema_version < 2 || (raw.profiles.is_empty() && raw.items.is_some()) {
        let mut migrated = StatusLineFile {
            schema_version: 3,
            use_theme_colors: raw.use_theme_colors,
            ..Default::default()
        };
        if let Some(items) = raw.items {
            if !items.is_empty() {
                migrated.profiles.insert(
                    "default".into(),
                    ProfileConfig {
                        display_name: Some("终端".into()),
                        items,
                    },
                );
            }
        }
        return Ok(migrated);
    }
    let mut profiles = raw.profiles;
    if raw.schema_version < 3 {
        // v2 → v3 无损增量补齐新增深度适配的 agy / grok 默认 profile,不触碰用户既有自定义 profile;
        // 升至 v3 后若用户主动删除 agy/grok 并保存,后续加载不再强行复活。
        profiles
            .entry("agy".into())
            .or_insert_with(default_agy_profile);
        profiles
            .entry("grok".into())
            .or_insert_with(default_grok_profile);
        return Ok(StatusLineFile {
            schema_version: 3,
            use_theme_colors: raw.use_theme_colors,
            profiles,
        });
    }
    Ok(StatusLineFile {
        schema_version: raw.schema_version,
        use_theme_colors: raw.use_theme_colors,
        profiles,
    })
}

impl StatusLineFile {
    pub fn load() -> Self {
        let p = match super::statusline_toml_path() {
            Ok(p) => p,
            Err(_) => return Self::default(),
        };
        if !p.exists() {
            return Self::default();
        }
        match std::fs::read_to_string(&p) {
            Ok(s) => parse_statusline_toml(&s).unwrap_or_else(|e| {
                tracing::warn!(err = %e, "statusline parse failed, fallback default");
                Self::default()
            }),
            Err(e) => {
                tracing::warn!(err = %e, path = ?p, "statusline read failed, using default");
                Self::default()
            }
        }
    }

    pub fn save(&self) -> Result<(), super::ConfigError> {
        let p = super::statusline_toml_path()?;
        let s = toml::to_string_pretty(self)?;
        super::atomic_write(&p, s.as_bytes())
    }

    /// 根据 agent_kind 选 profile. 无匹配返回 default. profiles 全空时返回内置 default profile.
    pub fn profile_for<'a>(&'a self, agent_kind: Option<&str>) -> &'a ProfileConfig {
        let key = agent_kind.unwrap_or("default");
        self.profiles
            .get(key)
            .or_else(|| self.profiles.get("default"))
            .unwrap_or(EMPTY_PROFILE)
    }
}

const EMPTY_PROFILE: &ProfileConfig = &ProfileConfig {
    display_name: None,
    items: Vec::new(),
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_has_five_profiles() {
        let d = StatusLineFile::default();
        assert!(d.profiles.contains_key("default"));
        assert!(d.profiles.contains_key("claude"));
        assert!(d.profiles.contains_key("codex"));
        assert!(d.profiles.contains_key("agy"));
        assert!(d.profiles.contains_key("grok"));
    }

    #[test]
    fn profile_for_claude_picks_claude_profile() {
        let d = StatusLineFile::default();
        let p = d.profile_for(Some("claude"));
        assert!(p.items.iter().any(|i| i.kind() == "claude-model"));
        // 默认布局已含 effort (= 作者实际在用的配置, 见 Default::default)
        assert!(p.items.iter().any(|i| i.kind() == "claude-effort"));
    }

    #[test]
    fn profile_for_unknown_falls_back_to_default() {
        let d = StatusLineFile::default();
        let p = d.profile_for(Some("some-future-agent"));
        // default profile 没 claude widget
        assert!(!p.items.iter().any(|i| i.kind() == "claude-model"));
        assert!(p.items.iter().any(|i| i.kind() == "current-dir"));
    }

    #[test]
    fn detailed_item_roundtrip() {
        let raw = r##"
schema_version = 2

[profiles.default]
display_name = "终端"
items = [
  { type = "claude-ctx", color = "#f5a623", metadata = { showReset = "false" } },
]"##;
        let parsed: StatusLineFile = toml::from_str(raw).unwrap();
        let p = parsed.profile_for(None);
        assert_eq!(p.items[0].kind(), "claude-ctx");
        if let StatusLineItem::Detailed(d) = &p.items[0] {
            assert_eq!(d.color.as_deref(), Some("#f5a623"));
            assert_eq!(
                d.metadata.get("showReset").map(|s| s.as_str()),
                Some("false")
            );
        } else {
            panic!("expected detailed");
        }
    }

    #[test]
    fn default_profile_omits_pr_status() {
        let d = StatusLineFile::default();
        let p = d.profile_for(None);
        assert!(
            !p.items.iter().any(|i| i.kind() == "pr-status"),
            "pr-status must not be enabled by default"
        );
    }

    #[test]
    fn v1_migration_moves_top_level_items_into_default_profile() {
        let raw = r#"
schema_version = 1
use_theme_colors = false
items = ["current-dir", "git-branch"]
"#;
        let parsed = parse_statusline_toml(raw).unwrap();
        assert_eq!(parsed.schema_version, 3);
        assert!(!parsed.use_theme_colors);
        let p = parsed.profile_for(None);
        let kinds: Vec<&str> = p.items.iter().map(|i| i.kind()).collect();
        assert_eq!(kinds, vec!["current-dir", "git-branch"]);
        assert!(parsed.profiles.contains_key("claude"));
        assert!(parsed.profiles.contains_key("codex"));
        assert!(parsed.profiles.contains_key("agy"));
        assert!(parsed.profiles.contains_key("grok"));
    }

    #[test]
    fn v1_migration_with_empty_items_uses_default_profile() {
        let raw = r#"
schema_version = 1
items = []
"#;
        let parsed = parse_statusline_toml(raw).unwrap();
        assert_eq!(parsed.schema_version, 3);
        let p = parsed.profile_for(None);
        assert!(p.items.iter().any(|i| i.kind() == "current-dir"));
    }

    #[test]
    fn v2_migration_backfills_agy_and_grok_and_v3_respects_user_deletions() {
        let v2_raw = r#"
schema_version = 2

[profiles.default]
display_name = "终端"
items = ["current-dir"]
"#;
        let migrated = parse_statusline_toml(v2_raw).unwrap();
        assert_eq!(migrated.schema_version, 3);
        assert_eq!(migrated.profile_for(None).items.len(), 1);
        assert!(migrated.profiles.contains_key("agy"));
        assert!(migrated.profiles.contains_key("grok"));

        let v3_deleted = r#"
schema_version = 3

[profiles.default]
display_name = "终端"
items = ["current-dir"]
"#;
        let parsed_v3 = parse_statusline_toml(v3_deleted).unwrap();
        assert_eq!(parsed_v3.schema_version, 3);
        assert!(!parsed_v3.profiles.contains_key("agy"));
        assert!(!parsed_v3.profiles.contains_key("grok"));
    }
}
