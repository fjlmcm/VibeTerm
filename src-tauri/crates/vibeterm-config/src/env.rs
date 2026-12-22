//! env.toml — 公共环境变量 + 代理
//!
//! 结构:
//!   [env]               — 任意 user env(API key / BASE_URL ...)
//!   [proxy]
//!     enabled = false
//!     http     = "http://..."
//!     https    = "http://..."
//!     no_proxy = "..."
//!
//! 注入逻辑:
//!   proxy.enabled = true → 自动追加 HTTP_PROXY / HTTPS_PROXY / NO_PROXY env
//!   若 [env] 同名 key 已存在 → 用户显式优先(4 层 env 合并)

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize, specta::Type)]
pub struct EnvFile {
    #[serde(default = "EnvFile::default_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub proxy: Option<ProxySection>,
    /// 粘贴图片落盘配置(None / 全字段 None → 用代码默认)
    #[serde(default)]
    pub clipboard_images: Option<ClipboardImagesSection>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, specta::Type)]
pub struct ProxySection {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub http: Option<String>,
    #[serde(default)]
    pub https: Option<String>,
    #[serde(default)]
    pub no_proxy: Option<String>,
}

/// 粘贴图片临时落盘的位置 + 容量
///
/// - `dir`:绝对路径或 `~/...`;留空 → 用 config_dir 下 `clipboard-images/`
/// - `max_count`:文件数上限,留空 → 200
/// - `max_mb`:总字节上限(MB),留空 → 200
///
/// 全字段都不填等价于不写本 section,行为完全等同上一版本。
#[derive(Debug, Clone, Default, Serialize, Deserialize, specta::Type)]
pub struct ClipboardImagesSection {
    #[serde(default)]
    pub dir: Option<String>,
    #[serde(default)]
    pub max_count: Option<usize>,
    #[serde(default)]
    pub max_mb: Option<u64>,
}

impl EnvFile {
    fn default_version() -> u32 {
        1
    }

    pub fn load() -> Result<Self, super::ConfigError> {
        let p: PathBuf = super::env_toml_path()?;
        if !p.exists() {
            return Ok(Self::default());
        }
        let s = std::fs::read_to_string(&p)?;
        Ok(toml::from_str(&s)?)
    }

    pub fn save(&self) -> Result<(), super::ConfigError> {
        let p = super::env_toml_path()?;
        let s = toml::to_string_pretty(self)?;
        super::atomic_write(&p, s.as_bytes())
    }

    /// 把 env + proxy 转成 Vec<(K,V)>,供 PTY spawn 使用。
    /// 顺序:proxy(若 enabled)→ env(用户显式优先)
    pub fn to_env_pairs(&self) -> Vec<(String, String)> {
        let mut out: HashMap<String, String> = HashMap::new();
        if let Some(p) = &self.proxy {
            if p.enabled {
                for (k, v) in [
                    ("HTTP_PROXY", p.http.as_deref()),
                    ("HTTPS_PROXY", p.https.as_deref()),
                    ("NO_PROXY", p.no_proxy.as_deref()),
                ] {
                    if let Some(v) = v {
                        if is_valid_env_pair(k, v) {
                            out.insert(k.into(), v.to_string());
                        } else {
                            tracing::warn!(key = %k, "skipping invalid proxy env var (contains '=' or NUL)");
                        }
                    }
                }
            }
        }
        // [env] 显式优先(覆盖 proxy 注入的同名 key;Windows 下环境变量名大小写不敏感)
        for (k, v) in &self.env {
            // std::process::Command::env 对含 '=' 或 NUL 的 key、含 NUL 的 value 会 panic;
            // env.toml 用户可控,跳过非法对并记 warn,避免 PTY spawn 时崩溃。
            if !is_valid_env_pair(k, v) {
                tracing::warn!(key = %k, "skipping invalid env var (contains '=' or NUL)");
                continue;
            }
            #[cfg(target_os = "windows")]
            out.retain(|existing_k, _| !existing_k.eq_ignore_ascii_case(k));
            out.insert(k.clone(), v.clone());
        }
        out.into_iter().collect()
    }
}

fn is_valid_env_pair(k: &str, v: &str) -> bool {
    !k.is_empty() && !k.contains('=') && !k.contains('\0') && !v.contains('\0')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_env_pairs_filters_invalid_proxy_and_env_values() {
        let mut env = HashMap::new();
        env.insert("GOOD".into(), "ok".into());
        env.insert("BAD=KEY".into(), "x".into());
        env.insert("".into(), "empty".into());
        env.insert("NUL_VAL".into(), "a\0b".into());

        let file = EnvFile {
            schema_version: 1,
            env,
            proxy: Some(ProxySection {
                enabled: true,
                http: Some("http://127.0.0.1:7890".into()),
                https: Some("http://bad\0proxy".into()),
                no_proxy: Some("localhost,127.0.0.1\0".into()),
            }),
            clipboard_images: None,
        };

        let pairs: HashMap<String, String> = file.to_env_pairs().into_iter().collect();
        assert_eq!(pairs.get("GOOD").map(String::as_str), Some("ok"));
        assert_eq!(
            pairs.get("HTTP_PROXY").map(String::as_str),
            Some("http://127.0.0.1:7890")
        );
        assert!(!pairs.contains_key("HTTPS_PROXY"));
        assert!(!pairs.contains_key("NO_PROXY"));
        assert!(!pairs.contains_key("BAD=KEY"));
        assert!(!pairs.contains_key(""));
        assert!(!pairs.contains_key("NUL_VAL"));
    }
}
