//! 配置加载 / 持久化 / 主题
//!
//! 范围:
//!   - 配置目录 + atomic write helper
//!   - config.toml 读 / 主题激活项
//!   - themes/*.toml 读 + 内置 2 套(Vibe / Catppuccin Mocha)
//!   - notify watcher(50ms debounce)

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub mod actions;
pub mod env;
pub mod keybindings;
pub mod layouts;
pub mod notify_prefs;
pub mod prompts;
pub mod statusline;
pub mod theme;

pub use env::{ClipboardImagesSection, EnvFile, ProxySection};
pub use keybindings::{KeybindingEntry, KeybindingsFile};
pub use layouts::{LayoutPane, LayoutTemplate, LayoutsFile};
pub use notify_prefs::{EventNotifyPrefs, EventsPrefs, NotifyFile, QuietHours};
pub use prompts::{PromptEntry, PromptsFile};
pub use statusline::{ProfileConfig, StatusLineFile, StatusLineItem, StatusLineItemDetail};
pub use theme::{Theme, ThemeShell, ThemeTerminal};

// ---- 错误 ----
#[derive(thiserror::Error, Debug)]
pub enum ConfigError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("toml parse: {0}")]
    TomlParse(#[from] toml::de::Error),
    #[error("toml serialize: {0}")]
    TomlSer(#[from] toml::ser::Error),
    #[error("notify: {0}")]
    Notify(#[from] notify::Error),
    #[error("no data dir")]
    NoDataDir,
    #[error("invalid: {0}")]
    Invalid(String),
}

// ---- 配置目录 ----
pub fn config_dir() -> Result<PathBuf, ConfigError> {
    // 测试友好:VIBETERM_CONFIG_DIR 环境变量可重定向 — 仅 debug 构建生效,
    // 防 release 二进制因继承的环境变量(被恶意 shell / dotenv 注入)
    // 导致 save_statusline_config 写到任意攻击者控制路径.
    #[cfg(debug_assertions)]
    if let Ok(override_path) = std::env::var("VIBETERM_CONFIG_DIR") {
        let trimmed = override_path.trim();
        if !trimmed.is_empty() {
            let dir = PathBuf::from(trimmed);
            if !dir.exists() {
                std::fs::create_dir_all(&dir)?;
            }
            return Ok(dir);
        }
    }
    let base = dirs::data_dir().ok_or(ConfigError::NoDataDir)?;
    let dir = base.join("VibeTerm");
    if !dir.exists() {
        std::fs::create_dir_all(&dir)?;
    }
    Ok(dir)
}

pub fn themes_dir() -> Result<PathBuf, ConfigError> {
    let d = config_dir()?.join("themes");
    if !d.exists() {
        std::fs::create_dir_all(&d)?;
    }
    Ok(d)
}

pub fn tasks_json_path() -> Result<PathBuf, ConfigError> {
    Ok(config_dir()?.join("tasks.json"))
}

pub fn config_toml_path() -> Result<PathBuf, ConfigError> {
    Ok(config_dir()?.join("config.toml"))
}

pub fn env_toml_path() -> Result<PathBuf, ConfigError> {
    Ok(config_dir()?.join("env.toml"))
}

pub fn keybindings_toml_path() -> Result<PathBuf, ConfigError> {
    Ok(config_dir()?.join("keybindings.toml"))
}

pub fn prompts_toml_path() -> Result<PathBuf, ConfigError> {
    Ok(config_dir()?.join("prompts.toml"))
}

pub fn actions_toml_path() -> Result<PathBuf, ConfigError> {
    Ok(config_dir()?.join("actions.toml"))
}

pub fn statusline_toml_path() -> Result<PathBuf, ConfigError> {
    Ok(config_dir()?.join("statusline.toml"))
}

pub fn notify_toml_path() -> Result<PathBuf, ConfigError> {
    Ok(config_dir()?.join("notify.toml"))
}

/// 布局模板文件(命令面板的任务预设)。仅 VibeTerm 自己的 config 目录。
pub fn layouts_toml_path() -> Result<PathBuf, ConfigError> {
    Ok(config_dir()?.join("layouts.toml"))
}

/// scrollback 快照(会话恢复 best-effort,按 "taskId:slotId" 键存序列化终端缓冲)。
/// 仅 VibeTerm 自己的 config 目录。
pub fn scrollback_json_path() -> Result<PathBuf, ConfigError> {
    Ok(config_dir()?.join("scrollback.json"))
}

/// 跨任务 AI 桥接运行态目录(存放内置 `vibeterm` CLI 包装脚本与超长跨任务消息临时文件)。
/// 优先使用无空格的 `cache_dir/com.vibeterm.desktop/bridge`,让裸路径注入任意 Agent CLI 都能直接被识别;
/// debug 构建若显式指定了 `VIBETERM_CONFIG_DIR` 则跟随隔离目录,避免测试跨实例干扰。
pub fn bridge_runtime_dir() -> Result<PathBuf, ConfigError> {
    #[cfg(debug_assertions)]
    if let Ok(override_path) = std::env::var("VIBETERM_CONFIG_DIR") {
        if !override_path.trim().is_empty() {
            let d = config_dir()?.join("bridge");
            if !d.exists() {
                std::fs::create_dir_all(&d)?;
            }
            return Ok(d);
        }
    }
    let d = if let Some(base) = dirs::cache_dir() {
        base.join("com.vibeterm.desktop").join("bridge")
    } else {
        config_dir()?.join("bridge")
    };
    if !d.exists() {
        std::fs::create_dir_all(&d)?;
    }
    Ok(d)
}

/// 军团自动派生的外部 Git Worktree 根目录(`~/.vibeterm/worktrees`),彻底脱离业务仓库目录树:
///   - 零业务仓库文件污染(不碰 `.gitignore` / `.git/info/exclude`),且避免主项目 IDE / Vite / ripgrep 递归扫描子 worktree;
///   - macOS 下路径不含空格(`/Users/<name>/.vibeterm/worktrees/...`),便于任意 CLI 工具安全引用;
///   - debug 构建若显式指定 `VIBETERM_CONFIG_DIR` 则跟随隔离测试目录,确保单测绝不触碰真实 `~/.vibeterm`。
pub fn fleet_worktrees_root() -> Result<PathBuf, ConfigError> {
    #[cfg(debug_assertions)]
    if let Ok(override_path) = std::env::var("VIBETERM_CONFIG_DIR") {
        if !override_path.trim().is_empty() {
            let d = config_dir()?.join("worktrees");
            if !d.exists() {
                std::fs::create_dir_all(&d)?;
            }
            return Ok(d);
        }
    }
    let d = if let Some(home) = dirs::home_dir() {
        home.join(".vibeterm").join("worktrees")
    } else {
        config_dir()?.join("worktrees")
    };
    if !d.exists() {
        std::fs::create_dir_all(&d)?;
    }
    Ok(d)
}

/// 粘贴图片临时目录(自动创建)。
///
/// 优先级:env.toml `[clipboard_images].dir` > `<config_dir>/clipboard-images/`。
/// 支持 `~/...` 前缀展开;相对路径相对 `config_dir()`。
pub fn clipboard_images_dir() -> Result<PathBuf, ConfigError> {
    let d = resolve_clipboard_images_dir()?;
    if !d.exists() {
        std::fs::create_dir_all(&d)?;
    }
    Ok(d)
}

fn resolve_clipboard_images_dir() -> Result<PathBuf, ConfigError> {
    let env_file = EnvFile::load().unwrap_or_default();
    let configured = env_file
        .clipboard_images
        .as_ref()
        .and_then(|c| c.dir.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(s) = configured {
        let candidate = expand_user_path(s);
        return validate_clipboard_images_dir(candidate)
            .or_else(|_| default_clipboard_images_dir());
    }
    default_clipboard_images_dir()
}

/// 粘贴图片的默认目录,**必须无空格** —— 路径会被裸注入 PTY 喂给 agent CLI,只有无空格裸路径
/// 才能被 claude code / codex 自动识别为图片附件。config_dir 在 macOS 是
/// `~/Library/Application Support/VibeTerm`(含空格),裸注入会让 claude code 把断裂的路径当
/// 普通文本(codex 容错能 unquote 带引号路径,claude code 不能)。故改落到无空格的 cache 目录
/// `~/Library/Caches/com.vibeterm.desktop/clipboard-images`(Linux: `~/.cache/...`)。
/// 注:用户名本身含空格(`/Users/John Doe/...`)的极少数情况无法靠换目录消除,属已知边界。
fn default_clipboard_images_dir() -> Result<PathBuf, ConfigError> {
    if let Some(base) = dirs::cache_dir() {
        return Ok(base.join("com.vibeterm.desktop").join("clipboard-images"));
    }
    // cache_dir 不可用(极罕见)→ 退回 config_dir,至少能落盘(可能含空格)。
    Ok(config_dir()?.join("clipboard-images"))
}

/// 跨平台 canonicalize:Windows 下借助 `dunce::canonicalize` 自动剥离普通盘符路径(< 260 字符)
/// 的 `\\?\` verbatim 前缀,避免污染 Git for Windows / `gh` / `ShellExecuteExW` / PTY 粘贴路径。
pub fn canonicalize_clean(path: &Path) -> std::io::Result<PathBuf> {
    dunce::canonicalize(path)
}

/// 剥离本地盘符的 Windows verbatim 前缀(`\\?\C:\...` → `C:\...`),不触碰 UNC(`\\?\UNC\...`)、
/// 设备路径(`\\.\...`)或普通路径。供 sysinfo/配置等可能透出 `\\?\` 的路径入口统一净化。
pub fn strip_verbatim_drive(path: &str) -> String {
    let b = path.as_bytes();
    if b.len() >= 6
        && path.starts_with(r"\\?\")
        && b[4].is_ascii_alphabetic()
        && b[5] == b':'
        && (b.len() == 6 || b[6] == b'\\' || b[6] == b'/')
    {
        path[4..].to_string()
    } else {
        path.to_string()
    }
}

/// 判断路径字符串是否为 Windows UNC(`\\server\share` / `//server/share`)或设备命名空间
/// (`\\.\...` / `\\?\...` / `Prefix::UNC` / `Prefix::VerbatimUNC` / `Prefix::DeviceNS`)。
/// 必须在 `canonicalize` / `symlink_metadata` 之前调用,防止 Windows 触发 SMB 外连 NTLM 认证或设备访问。
pub fn is_unc_or_device_path(raw: &str) -> bool {
    if raw.starts_with("\\\\") || raw.starts_with("//") {
        return true;
    }
    use std::path::{Component, Prefix};
    matches!(
        Path::new(raw).components().next(),
        Some(Component::Prefix(p))
            if matches!(
                p.kind(),
                Prefix::UNC(..) | Prefix::VerbatimUNC(..) | Prefix::DeviceNS(..)
            )
    )
}

/// 校验用户配置的粘贴图片目录:必须位于 home_dir 或 config_dir 之内,
/// 防止渲染进程被攻陷后经 save_env_file 把落盘/清理路径重定向到任意敏感目录。
///
/// 目录可能尚未创建,故对"最近的已存在祖先"做 canonicalize 后再用 starts_with
/// 校验(对齐 git/cwd 路径校验的 canonicalize + starts_with 范式),
/// 这样既能解析 `..`/符号链接,又不要求目标目录已存在。
fn validate_clipboard_images_dir(candidate: PathBuf) -> Result<PathBuf, ConfigError> {
    let raw = candidate.to_string_lossy();
    if raw.contains('\0') || is_unc_or_device_path(&raw) {
        tracing::warn!(
            dir = ?candidate,
            "clipboard_images.dir is UNC/device/NUL path, rejecting",
        );
        return Err(ConfigError::Invalid(
            "clipboard_images.dir must not be a UNC/device path".into(),
        ));
    }

    let candidate = if candidate.is_absolute() {
        candidate
    } else {
        config_dir()?.join(candidate)
    };

    let mut allowed: Vec<PathBuf> = Vec::new();
    if let Some(home) = dirs::home_dir() {
        if let Ok(c) = canonicalize_clean(&home) {
            allowed.push(c);
        }
    }
    if let Ok(cfg) = config_dir() {
        if let Ok(c) = canonicalize_clean(&cfg) {
            allowed.push(c);
        }
    }
    if allowed.is_empty() {
        // 无法确定任何允许前缀时,拒绝用户路径(交由调用方回退默认目录)。
        return Err(ConfigError::Invalid(
            "cannot resolve allowed base dirs for clipboard_images.dir".into(),
        ));
    }

    // 找到 candidate 中最近的已存在祖先并 canonicalize,再拼回剩余的未创建部分。
    // 用 symlink_metadata 而非 exists():悬空符号链接 exists()==false 会被误判为"不存在"而跳过。
    let mut existing = candidate.as_path();
    while std::fs::symlink_metadata(existing).is_err() {
        match existing.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => existing = parent,
            _ => {
                return Err(ConfigError::Invalid(
                    "clipboard_images.dir has no existing ancestor".into(),
                ));
            }
        }
    }
    let canon_base = canonicalize_clean(existing).map_err(ConfigError::Io)?;
    let suffix = candidate
        .strip_prefix(existing)
        .map_err(|_| ConfigError::Invalid("clipboard_images.dir strip_prefix failed".into()))?;
    // 未创建后缀若含 `..`,Path::starts_with 不会折叠它,导致 `~/nonexistent/../../../tmp/victim`
    // 绕过前缀校验 —— 必须显式拒绝;同时逐段 push Component::Normal 以统一平台路径分隔符。
    let mut resolved = canon_base;
    for comp in suffix.components() {
        match comp {
            std::path::Component::ParentDir => {
                tracing::warn!(
                    dir = ?candidate,
                    "clipboard_images.dir contains '..' traversal in non-existent suffix, rejecting",
                );
                return Err(ConfigError::Invalid(
                    "clipboard_images.dir must not contain '..' traversal".into(),
                ));
            }
            std::path::Component::Normal(part) => resolved.push(part),
            std::path::Component::CurDir => {}
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                return Err(ConfigError::Invalid(
                    "clipboard_images.dir has unexpected absolute suffix".into(),
                ));
            }
        }
    }

    if allowed.iter().any(|base| resolved.starts_with(base)) {
        Ok(resolved)
    } else {
        tracing::warn!(
            dir = ?candidate,
            "clipboard_images.dir escapes home/config dir, falling back to default",
        );
        Err(ConfigError::Invalid(
            "clipboard_images.dir must reside under home or config dir".into(),
        ))
    }
}

/// 把 `~` / `~/...`(或 Windows 习惯的 `~\...`)展开到 home,其它路径原样。
/// 不读 $HOME 环境变量 —— Windows 默认没有,dirs::home_dir() 两边都对。
pub fn expand_user_path(s: &str) -> PathBuf {
    if let Some(rest) = s.strip_prefix("~/").or_else(|| s.strip_prefix("~\\")) {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    } else if s == "~" {
        if let Some(home) = dirs::home_dir() {
            return home;
        }
    }
    PathBuf::from(s)
}

/// 临时图片清理上限(代码默认 200 张 / 200MB,FIFO 淘汰)。
/// 用户可通过 env.toml `[clipboard_images].max_count` / `max_mb` 覆盖。
pub const CLIPBOARD_IMAGES_MAX_COUNT: usize = 200;
pub const CLIPBOARD_IMAGES_MAX_BYTES: u64 = 200 * 1024 * 1024;
/// 剪贴板图片缓存目录标记文件:仅默认 cache 目录或含此普通文件的目录才允许淘汰/清空,
/// 防止用户把 `clipboard_images.dir` 指向 `~/Desktop` 等个人目录后误删用户 PNG。
pub const CLIPBOARD_IMAGES_MARKER: &str = ".vibeterm-clipboard-cache";

/// 判断文件名是否匹配 VibeTerm 产出的剪贴板图片格式(`<16-hex>.png` 或 `<digits>.png`)。
pub fn is_vibeterm_clipboard_image_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".png") else {
        return false;
    };
    if stem.is_empty() {
        return false;
    }
    stem.bytes().all(|b| b.is_ascii_digit())
        || (stem.len() == 16 && stem.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

/// 目录是否安全可清理:必须是默认 app cache 目录,或包含普通文件标记 `.vibeterm-clipboard-cache`。
pub fn is_safe_clipboard_cache_dir(dir: &Path) -> bool {
    let marker = dir.join(CLIPBOARD_IMAGES_MARKER);
    if std::fs::symlink_metadata(&marker)
        .map(|m| m.file_type().is_file())
        .unwrap_or(false)
    {
        return true;
    }
    if let Ok(default_dir) = default_clipboard_images_dir() {
        if dir == default_dir {
            return true;
        }
        if let (Ok(a), Ok(b)) = (canonicalize_clean(dir), canonicalize_clean(&default_dir)) {
            if a == b {
                return true;
            }
        }
    }
    false
}

fn ensure_clipboard_cache_marker(dir: &Path) -> Result<(), ConfigError> {
    let marker = dir.join(CLIPBOARD_IMAGES_MARKER);
    let has_regular_marker = std::fs::symlink_metadata(&marker)
        .map(|m| m.file_type().is_file())
        .unwrap_or(false);
    if !has_regular_marker {
        atomic_write(&marker, b"")?;
    }
    Ok(())
}

/// 从 env.toml 读取生效的上限,缺省字段取常量。
pub fn clipboard_images_caps() -> (usize, u64) {
    let env_file = EnvFile::load().unwrap_or_default();
    let section = env_file.clipboard_images.unwrap_or_default();
    let max_count = section.max_count.unwrap_or(CLIPBOARD_IMAGES_MAX_COUNT);
    let max_bytes = section
        .max_mb
        .map(|mb| mb.saturating_mul(1024).saturating_mul(1024))
        .unwrap_or(CLIPBOARD_IMAGES_MAX_BYTES);
    (max_count, max_bytes)
}

/// 保存粘贴的图片到 clipboard_images_dir,自动 FIFO 清理。
///
/// 用代码默认上限。函数可以注入 `dir` 与 `now_ms`,方便单测;
/// 生产路径(paste_clipboard)走 [`save_clipboard_image_at`] + [`enforce_clipboard_images_caps`]。
pub fn save_clipboard_image_in(
    dir: &Path,
    bytes: &[u8],
    now_ms: u128,
) -> Result<PathBuf, ConfigError> {
    save_clipboard_image_in_with_caps(
        dir,
        bytes,
        now_ms,
        CLIPBOARD_IMAGES_MAX_COUNT,
        CLIPBOARD_IMAGES_MAX_BYTES,
    )
}

/// 共享 FIFO 淘汰核心:按 mtime 升序删除最旧的 VibeTerm `*.png`,直到腾出足够配额容纳
/// `incoming_count` / `incoming_bytes`。拒绝未标记目录、拒绝符号链接与非 VibeTerm 命名文件。
fn evict_clipboard_images(
    dir: &Path,
    max_count: usize,
    max_bytes: u64,
    incoming_count: usize,
    incoming_bytes: u64,
) -> Result<usize, ConfigError> {
    if !is_safe_clipboard_cache_dir(dir) {
        tracing::warn!(
            ?dir,
            "refusing to evict clipboard images from unmarked directory"
        );
        return Ok(0);
    }
    let mut entries: Vec<(PathBuf, std::time::SystemTime, u64)> = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = match entry {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(ConfigError::Io(e)),
        };
        let ft = match entry.file_type() {
            Ok(ft) => ft,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(ConfigError::Io(e)),
        };
        // 严禁删符号链接或子目录
        if !ft.is_file() {
            continue;
        }
        let name = entry.file_name();
        if !name.to_str().is_some_and(is_vibeterm_clipboard_image_name) {
            continue;
        }
        let p = entry.path();
        let md = match std::fs::symlink_metadata(&p) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(ConfigError::Io(e)),
        };
        if !md.file_type().is_file() {
            continue;
        }
        let mtime = md.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        entries.push((p, mtime, md.len()));
    }
    entries.sort_by_key(|(_, t, _)| *t);

    let mut total: u64 = entries
        .iter()
        .fold(0u64, |acc, (_, _, l)| acc.saturating_add(*l));
    let mut count = entries.len();
    let mut removed = 0usize;
    for (p, _, l) in &entries {
        if count.saturating_add(incoming_count) <= max_count
            && total.saturating_add(incoming_bytes) <= max_bytes
        {
            break;
        }
        match std::fs::remove_file(p) {
            Ok(()) => {
                total = total.saturating_sub(*l);
                count = count.saturating_sub(1);
                removed += 1;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                total = total.saturating_sub(*l);
                count = count.saturating_sub(1);
            }
            Err(e) => {
                // 淘汰受阻(如 Windows 单文件被占用):跳过当前文件继续尝试淘汰其它旧图。
                tracing::warn!(
                    path = ?p,
                    err = %e,
                    count, max_count, total, incoming_bytes, max_bytes,
                    "clipboard-image evict failed; skipping locked file and continuing",
                );
                continue;
            }
        }
    }
    Ok(removed)
}

/// 清空 `dir` 下所有 VibeTerm 剪贴板图片(`<16-hex>.png` / `<digits>.png`)。
/// 拒绝未标记目录、拒绝符号链接、不触碰其它用户 PNG 文件。
pub fn clear_clipboard_images_in(dir: &Path) -> Result<usize, ConfigError> {
    if !std::fs::symlink_metadata(dir)
        .map(|m| m.file_type().is_dir())
        .unwrap_or(false)
    {
        return Ok(0);
    }
    if !is_safe_clipboard_cache_dir(dir) {
        tracing::warn!(
            ?dir,
            "refusing to clear clipboard images from unmarked directory"
        );
        return Ok(0);
    }
    let mut removed = 0usize;
    let read = match std::fs::read_dir(dir) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(ConfigError::Io(e)),
    };
    for entry in read.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        if !entry
            .file_name()
            .to_str()
            .is_some_and(is_vibeterm_clipboard_image_name)
        {
            continue;
        }
        if std::fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    Ok(removed)
}

/// 与 [`save_clipboard_image_in`] 相同,但 caps 可注入(供生产路径从
/// env.toml 读出后传入)。
pub fn save_clipboard_image_in_with_caps(
    dir: &Path,
    bytes: &[u8],
    now_ms: u128,
    max_count: usize,
    max_bytes: u64,
) -> Result<PathBuf, ConfigError> {
    if !dir.exists() {
        std::fs::create_dir_all(dir)?;
    }
    ensure_clipboard_cache_marker(dir)?;
    evict_clipboard_images(dir, max_count, max_bytes, 1, bytes.len() as u64)?;
    let target = dir.join(format!("{now_ms}.png"));
    atomic_write(&target, bytes)?;
    Ok(target)
}

/// 直接写到指定路径(命名由调用方决定,例如内容 hash),走原子写绝不跟随符号链接;
/// 不做 FIFO 清理,清理由 [`enforce_clipboard_images_caps`] 单独调度。
pub fn save_clipboard_image_at(target: &Path, bytes: &[u8]) -> Result<(), ConfigError> {
    if let Some(parent) = target.parent() {
        if !parent.exists() {
            std::fs::create_dir_all(parent)?;
        }
        ensure_clipboard_cache_marker(parent)?;
    }
    atomic_write(target, bytes)?;
    Ok(())
}

/// 对 `dir` 下 VibeTerm `*.png` 应用 FIFO 上限(按 mtime 升序删除最旧)。
/// 与 [`save_clipboard_image_at`] 解耦:hash 命名场景下也能复用同一清理逻辑。
pub fn enforce_clipboard_images_caps(
    dir: &Path,
    max_count: usize,
    max_bytes: u64,
) -> Result<usize, ConfigError> {
    if !dir.exists() {
        return Ok(0);
    }
    evict_clipboard_images(dir, max_count, max_bytes, 0, 0)
}

// ---- atomic write ----
// macOS / Linux:tempfile + fsync + rename(POSIX 原子)
// Windows:
//   - 优先用 tempfile.persist()(底层走 MoveFileEx with REPLACE_EXISTING)
//   - 失败 → 3 次 retry 间隔 50ms(OneDrive / 杀软 / 网络盘短暂占用)
//   - 仍失败 → fallback "truncate + write"(非原子,记 warn log)
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), ConfigError> {
    let parent = path
        .parent()
        .ok_or_else(|| ConfigError::Invalid(format!("no parent: {path:?}")))?;
    use std::io::Write;

    #[cfg(not(target_os = "windows"))]
    {
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        tmp.write_all(bytes)?;
        tmp.as_file().sync_all()?;
        tmp.persist(path).map_err(|e| ConfigError::Io(e.error))?;
        // rename 后 fsync 父目录,让目录项本身落盘(掉电时不丢新文件名);失败可忽略。
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    }

    #[cfg(target_os = "windows")]
    {
        // 只写一次临时文件 + fsync,persist 失败时保留 e.file 并按 25/50/100/200ms 递增退避重试,
        // 避免反复建新临时文件持续触发 Defender / OneDrive 扫描锁。
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        tmp.write_all(bytes)?;
        tmp.as_file().sync_all()?;
        for (attempt, delay_ms) in [25u64, 50, 100, 200].iter().enumerate() {
            match tmp.persist(path) {
                Ok(_) => return Ok(()),
                Err(e) => {
                    tracing::warn!(
                        attempt,
                        delay_ms,
                        err = %e.error,
                        "atomic rename failed (likely OneDrive / AV / locked), retrying"
                    );
                    tmp = e.file;
                    std::thread::sleep(Duration::from_millis(*delay_ms));
                }
            }
        }
        match tmp.persist(path) {
            Ok(_) => return Ok(()),
            Err(e) => {
                tracing::warn!(
                    ?path,
                    err = %e.error,
                    "atomic rename retries exhausted, falling back to truncate+write"
                );
                // drop(e.file) 自动清理临时文件
            }
        }
        // Fallback 前校验目标不是符号链接,防止 File::create 跟随 symlink 覆写越界目标。
        if let Ok(md) = std::fs::symlink_metadata(path) {
            if md.file_type().is_symlink() {
                return Err(ConfigError::Invalid(format!(
                    "refusing to overwrite symlink in atomic_write fallback: {path:?}"
                )));
            }
        }
        let mut f = std::fs::File::create(path)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    }
}

/// 新建任务在左侧任务列表中的插入位置(`config.toml` `new_task_position`)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum NewTaskPosition {
    Top,
    #[default]
    Bottom,
}

// ---- config.toml ----
#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
pub struct Config {
    #[serde(default = "Config::default_schema_version")]
    pub schema_version: u32,
    #[serde(default = "Config::default_active_theme")]
    pub active_theme: String,
    /// zsh shell 集成自动注入(spawn 时临时 ZDOTDIR,让 OSC 133 标记可靠发出)。
    /// 默认开;纯临时 env 注入,不写用户 dotfiles。
    #[serde(default = "Config::default_shell_integration")]
    pub shell_integration: bool,
    /// 启动时自动检查软件更新(默认关,用户在设置中开启后才联网)。仅 GET GitHub latest release 比对版本号 —— 只读、
    /// 不上传、零遥测、不自动下载安装。可在设置·更新页关闭(关闭后开箱完全不主动联网)。
    #[serde(default = "Config::default_auto_check_updates")]
    pub auto_check_updates: bool,
    /// 跨任务 AI 沟通桥接与托管全局 `vibeterm/SKILL.md`(默认开):
    /// 暴露内置 `vibeterm` CLI 并同步轻量全局 Skill(关闭开关即自动卸载干净,绝不污染业务 Git 仓库或 shell dotfiles)。
    #[serde(default = "Config::default_agent_bridge")]
    pub agent_bridge: bool,
    /// 新建任务插入到任务列表顶部(`top`)或尾部(`bottom`,默认)。
    #[serde(default)]
    pub new_task_position: NewTaskPosition,
    /// `vibeterm spawn` 军团同时活跃运行的最大子 Worker 并发数(默认 6,范围 1..=64;超出时自动排队按序拉起)。
    #[serde(default = "Config::default_max_concurrent_workers")]
    pub max_concurrent_workers: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            schema_version: Self::default_schema_version(),
            active_theme: Self::default_active_theme(),
            shell_integration: Self::default_shell_integration(),
            auto_check_updates: Self::default_auto_check_updates(),
            agent_bridge: Self::default_agent_bridge(),
            new_task_position: NewTaskPosition::default(),
            max_concurrent_workers: Self::default_max_concurrent_workers(),
        }
    }
}

impl Config {
    fn default_schema_version() -> u32 {
        1
    }
    fn default_active_theme() -> String {
        "gruvbox".into()
    }
    fn default_shell_integration() -> bool {
        true
    }
    fn default_auto_check_updates() -> bool {
        false
    }
    fn default_agent_bridge() -> bool {
        true
    }
    fn default_max_concurrent_workers() -> u32 {
        6
    }

    pub fn load() -> Result<Self, ConfigError> {
        let p = config_toml_path()?;
        if !p.exists() {
            return Ok(Self::default());
        }
        let s = std::fs::read_to_string(&p)?;
        Ok(toml::from_str(&s)?)
    }

    pub fn save(&self) -> Result<(), ConfigError> {
        let p = config_toml_path()?;
        let s = toml::to_string_pretty(self)?;
        atomic_write(&p, s.as_bytes())
    }
}

// ---- 主题加载(内置 + 用户文件)----
pub fn load_all_themes() -> Vec<Theme> {
    let mut out = theme::builtins();
    // 用户自定义
    if let Ok(dir) = themes_dir() {
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for ent in rd.flatten() {
                let p = ent.path();
                if !p
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("toml"))
                {
                    continue;
                }
                match std::fs::read_to_string(&p) {
                    Ok(s) => match toml::from_str::<Theme>(&s) {
                        Ok(t) => out.push(t),
                        Err(e) => tracing::warn!(path = ?p, err = %e, "theme parse failed"),
                    },
                    Err(e) => tracing::warn!(path = ?p, err = %e, "theme read failed"),
                }
            }
        }
    }
    out
}

pub fn get_theme(id: &str) -> Theme {
    // load_all_themes() 永远以内置主题打头(load_all_themes 内 `theme::builtins()`),
    // 故首元素可作为无 panic 的最终兜底;若未来 builtins() 为空则回退到 builtins() 首项,
    // 仍为空时构造一个内联默认主题,彻底消除生产路径上的 expect/panic。
    let themes = load_all_themes();
    let fallback = themes.first().cloned();
    themes
        .into_iter()
        .find(|t| t.id == id)
        .or(fallback)
        .unwrap_or_else(|| {
            theme::builtins()
                .into_iter()
                .next()
                .unwrap_or_else(theme::vibe)
        })
}

// ---- 文件监听 watcher(50ms debounce)----

/// 只有 `*.toml` 才算配置变更:config 目录里还有 tasks.json / scrollback.json
/// 以及 atomic_write 的临时文件,这些由 VibeTerm 自己频繁写入,不过滤会自触发 config_changed 回环。
fn is_config_toml(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("toml"))
}

pub struct ConfigWatcher {
    _watcher: notify::RecommendedWatcher,
    _last_change: Arc<Mutex<std::time::Instant>>,
}

impl ConfigWatcher {
    /// 创建 watcher;changed 回调在去抖后调用。
    pub fn start<F>(on_change: F) -> Result<Self, ConfigError>
    where
        F: Fn() + Send + Sync + 'static,
    {
        use notify::{Event, EventKind, RecursiveMode, Watcher};
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = config_dir()?;
        let last_change = Arc::new(Mutex::new(std::time::Instant::now()));
        let last_change_w = last_change.clone();
        let cb = Arc::new(on_change);
        // 去抖在途标志:同一时刻最多一个 debounce 线程,避免每个 FS 事件都
        // spawn 新线程导致突发期线程尖峰。在途线程会复读最新时间戳,
        // 因此活动平息 50ms 后仍会触发一次回调。
        let pending = Arc::new(AtomicBool::new(false));

        let mut watcher: notify::RecommendedWatcher =
            notify::recommended_watcher(move |res: notify::Result<Event>| match res {
                Ok(ev) => match ev.kind {
                    EventKind::Modify(_) | EventKind::Create(_) | EventKind::Remove(_)
                        if ev.paths.iter().any(|p| is_config_toml(p)) =>
                    {
                        // 持 last_change 锁同时更新时间戳与 pending 标志,与去抖线程里的
                        // elapsed 判定 + pending.store(false) 形成严格临界区,消除漏唤醒竞态。
                        let should_spawn = {
                            let mut t = last_change_w.lock().unwrap_or_else(|p| p.into_inner());
                            *t = std::time::Instant::now();
                            !pending.swap(true, Ordering::SeqCst)
                        };
                        if !should_spawn {
                            return;
                        }
                        let lc = last_change_w.clone();
                        let cb2 = cb.clone();
                        let pending2 = pending.clone();
                        std::thread::spawn(move || {
                            // 自旋等待至最后一次事件后静默满 50ms 再触发。
                            loop {
                                std::thread::sleep(Duration::from_millis(50));
                                let lc_guard = lc.lock().unwrap_or_else(|p| p.into_inner());
                                if lc_guard.elapsed() >= Duration::from_millis(50) {
                                    pending2.store(false, Ordering::SeqCst);
                                    break;
                                }
                            }
                            cb2();
                        });
                    }
                    _ => {}
                },
                Err(e) => tracing::warn!(err = %e, "watcher error"),
            })?;

        // 监听父目录(alacritty 模式)
        watcher.watch(&dir, RecursiveMode::NonRecursive)?;
        Ok(Self {
            _watcher: watcher,
            _last_change: last_change,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 波浪号展开:`~` / `~/` / `~\` 都展开到 home;非波浪号原样
    #[test]
    fn expand_user_path_uses_home_dir() {
        let home = dirs::home_dir().expect("home dir");
        assert_eq!(expand_user_path("~"), home);
        assert_eq!(expand_user_path("~/x/y.mp3"), home.join("x/y.mp3"));
        assert_eq!(expand_user_path("~\\x\\y.wav"), home.join("x\\y.wav"));
        assert_eq!(expand_user_path("/abs/p.mp3"), PathBuf::from("/abs/p.mp3"));
    }

    #[test]
    fn watcher_only_reacts_to_toml() {
        assert!(is_config_toml(Path::new("/cfg/config.toml")));
        assert!(is_config_toml(Path::new("/cfg/statusline.TOML")));
        assert!(is_config_toml(Path::new("/cfg/Env.Toml")));
        assert!(!is_config_toml(Path::new("/cfg/tasks.json")));
        assert!(!is_config_toml(Path::new("/cfg/.tmpAbC123")));
    }

    #[test]
    fn strip_verbatim_drive_handles_local_unc_and_device() {
        assert_eq!(
            strip_verbatim_drive(r"\\?\C:\Users\Alice\proj"),
            r"C:\Users\Alice\proj"
        );
        assert_eq!(strip_verbatim_drive(r"\\?\d:\"), r"d:\");
        assert_eq!(strip_verbatim_drive(r"\\?\C:"), "C:");
        // UNC / 设备路径必须原样保留,由后续安全门拒绝
        assert_eq!(
            strip_verbatim_drive(r"\\?\UNC\server\share"),
            r"\\?\UNC\server\share"
        );
        assert_eq!(
            strip_verbatim_drive(r"\\.\PhysicalDrive0"),
            r"\\.\PhysicalDrive0"
        );
        assert_eq!(strip_verbatim_drive("/Users/demo/proj"), "/Users/demo/proj");
    }

    #[test]
    fn auto_check_updates_defaults_off() {
        assert!(!Config::default().auto_check_updates);
        let cfg: Config = toml::from_str("").expect("empty config parses");
        assert!(!cfg.auto_check_updates);
    }

    #[test]
    fn validate_clipboard_dir_rejects_parent_dir_traversal() {
        let candidate = expand_user_path("~/nonexistent_vt_dir/../../../tmp/victim");
        assert!(validate_clipboard_images_dir(candidate).is_err());
    }

    #[test]
    fn unc_and_device_paths_rejected() {
        assert!(is_unc_or_device_path(r"\\evil\share\file"));
        assert!(is_unc_or_device_path("//evil/share/file"));
        assert!(is_unc_or_device_path(r"\\?\C:\Windows"));
        assert!(is_unc_or_device_path(r"\\.\PhysicalDrive0"));
        assert!(!is_unc_or_device_path("/Users/demo/project"));
        assert!(!is_unc_or_device_path(r"C:\Users\demo\project"));
        assert!(validate_clipboard_images_dir(PathBuf::from(r"\\evil\share")).is_err());
        assert!(validate_clipboard_images_dir(PathBuf::from("//evil/share")).is_err());
    }

    #[test]
    fn clipboard_image_name_filter() {
        assert!(is_vibeterm_clipboard_image_name("0123456789abcdef.png"));
        assert!(is_vibeterm_clipboard_image_name("1700000000000.png"));
        assert!(is_vibeterm_clipboard_image_name("0.png"));
        assert!(!is_vibeterm_clipboard_image_name("vacation.png"));
        assert!(!is_vibeterm_clipboard_image_name("file_0.png"));
        assert!(!is_vibeterm_clipboard_image_name("0123456789abcde.png")); // 15 hex
        assert!(!is_vibeterm_clipboard_image_name("0123456789abcdef0.png")); // 17 hex
        assert!(!is_vibeterm_clipboard_image_name("0123456789ABCDEF.png")); // uppercase
        assert!(!is_vibeterm_clipboard_image_name(".png"));
        assert!(!is_vibeterm_clipboard_image_name("0123456789abcdef.jpg"));
    }
}
