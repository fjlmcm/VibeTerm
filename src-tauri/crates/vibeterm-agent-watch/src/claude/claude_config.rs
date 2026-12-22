//! 读 `~/.claude.json` — Claude Code CLI 全局 state 文件(只读).
//!
//! 用途: 解析用户订阅 plan 显示名(`plan_label`),数据来自 `oauthAccount`.

use std::io::Read;
use std::path::{Path, PathBuf};

/// `~/.claude.json` 通常 < 1MB. 16MB 是宽松上限, 超过基本是异常或攻击载荷.
/// 防止深嵌套 JSON 触发 serde_json 栈溢出 / 内存暴涨.
const CLAUDE_CONFIG_MAX_BYTES: u64 = 16 * 1024 * 1024;

fn claude_config_path() -> Option<PathBuf> {
    Some(dirs::home_dir()?.join(".claude.json"))
}

fn read_config_at(path: &Path) -> Option<serde_json::Value> {
    let (file, len) = crate::open_regular_readonly(path, CLAUDE_CONFIG_MAX_BYTES)?;
    let mut bytes = Vec::with_capacity(len.min(CLAUDE_CONFIG_MAX_BYTES) as usize);
    file.take(CLAUDE_CONFIG_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > CLAUDE_CONFIG_MAX_BYTES {
        tracing::warn!(
            "claude_config: refusing file exceeding {} bytes during read",
            CLAUDE_CONFIG_MAX_BYTES
        );
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

/// 同步读 ~/.claude.json. ~90KB 文件, 偶尔读不会引入显著开销.
/// 失败返回 None (新装用户 / 文件不存在 / symlink / 超大异常).
fn read_config() -> Option<serde_json::Value> {
    let path = claude_config_path()?;
    read_config_at(&path)
}

/// 解析用户 Claude 订阅 plan, 返回简短显示名 (例如 `Max 20x` / `Pro` / `Free`).
/// 数据来自 `~/.claude.json.oauthAccount.{organizationType, organizationRateLimitTier}`.
/// 未登录或读不到返回 None.
pub fn plan_label() -> Option<String> {
    let config = read_config()?;
    let acct = config.get("oauthAccount")?;
    let org_type = acct
        .get("organizationType")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let tier = acct
        .get("organizationRateLimitTier")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    // tier 形如 default_claude_max_20x / default_claude_max_5x / default_claude_pro
    let parse_max_multi = || -> Option<&'static str> {
        if tier.contains("20x") {
            Some("Max 20x")
        } else if tier.contains("5x") {
            Some("Max 5x")
        } else {
            None
        }
    };
    let label = match org_type {
        "claude_max" => parse_max_multi().unwrap_or("Max").to_string(),
        "claude_pro" => "Pro".to_string(),
        "claude_free" => "Free".to_string(),
        "claude_team" => "Team".to_string(),
        "claude_enterprise" => "Enterprise".to_string(),
        other if !other.is_empty() => {
            // 兜底: 去掉 "claude_" 前缀 + 首字母大写
            let stripped = other.strip_prefix("claude_").unwrap_or(other);
            let mut chars = stripped.chars();
            chars
                .next()
                .map(|c| c.to_uppercase().to_string() + chars.as_str())
                .unwrap_or_default()
        }
        _ => return None,
    };
    Some(label)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_path_is_in_home() {
        let p = claude_config_path().unwrap();
        assert!(p.ends_with(".claude.json"));
    }

    #[test]
    fn read_config_at_rejects_oversized_and_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let valid = dir.path().join("claude.json");
        std::fs::write(
            &valid,
            r#"{"oauthAccount":{"organizationType":"claude_pro"}}"#,
        )
        .unwrap();
        assert!(read_config_at(&valid).is_some());

        let huge = dir.path().join("huge.json");
        let f = std::fs::File::create(&huge).unwrap();
        f.set_len(CLAUDE_CONFIG_MAX_BYTES + 1).unwrap();
        assert!(read_config_at(&huge).is_none());

        #[cfg(unix)]
        {
            let link = dir.path().join("link.json");
            std::os::unix::fs::symlink(&valid, &link).unwrap();
            assert!(read_config_at(&link).is_none());
        }
    }
}
