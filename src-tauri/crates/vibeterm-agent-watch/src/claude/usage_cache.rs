//! 监听 `~/.claude/usage_cache.json` — Claude Code 主进程定期写入的服务端 quota 快照.
//!
//! 文件格式参见 lib.rs 的 UsageCache. 文件由 Claude 用 `.lock` 做原子写入,
//! 我们只需要:
//!   1. 启动时尝试读一次 (用户已有 Claude session 时立即有值)
//!   2. notify watcher 监听变更, debounce 100ms 后重读
//!   3. 文件不存在不算错, 返回 None (用户没装 Claude 或新装)
//!
//! 不写文件, 不联网, 不需要权限.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use notify::{Event, EventKind, RecursiveMode};
use tokio::sync::mpsc;

use crate::{QuotaWindow, UsageCache};

/// 解析的事件 — None 表示文件不存在或读取失败 (前端应显示 "—").
#[derive(Debug, Clone, serde::Serialize, specta::Type)]
pub struct UsageCacheUpdate {
    pub cache: Option<UsageCache>,
    pub mtime_ms: i64,
}

/// 返回 usage_cache.json 路径; 不保证存在.
pub fn cache_path() -> Option<PathBuf> {
    if let Some(custom) = crate::validated_env_dir("CLAUDE_CONFIG_DIR") {
        return Some(custom.join("usage_cache.json"));
    }
    let home = dirs::home_dir()?;
    Some(home.join(".claude").join("usage_cache.json"))
}

/// usage_cache.json 通常 < 50KB. 4MB 是宽松上限, 防异常文件 OOM.
const USAGE_CACHE_MAX_BYTES: u64 = 4 * 1024 * 1024;

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

fn clear_if_expired(win: Option<QuotaWindow>, now_ms: i64) -> Option<QuotaWindow> {
    let mut w = win?;
    if let Some(ref ts) = w.resets_at {
        if let Some(reset_ms) = super::blocks::chrono_parse_iso(ts) {
            if reset_ms <= now_ms {
                w.utilization = 0.0;
                w.resets_at = None;
            }
        }
    }
    Some(w)
}

/// 将 `resets_at` 已过期的配额窗口归零并清空重置时间, 防止陈旧缓存一直显示高占用。
fn sanitize_expired_windows(mut cache: UsageCache, now_ms: i64) -> UsageCache {
    cache.five_hour = clear_if_expired(cache.five_hour, now_ms);
    cache.seven_day = clear_if_expired(cache.seven_day, now_ms);
    cache.seven_day_sonnet = clear_if_expired(cache.seven_day_sonnet, now_ms);
    cache.seven_day_opus = clear_if_expired(cache.seven_day_opus, now_ms);
    cache.seven_day_oauth_apps = clear_if_expired(cache.seven_day_oauth_apps, now_ms);
    cache
}

/// 同步读一次 cache 文件; 文件不存在、非普通文件(含 symlink)、超限或解析失败都返回 None.
/// 调用方应只在 Claude 可能已用过的场景下调用 (UI 显示降级).
pub fn read_once() -> Option<UsageCache> {
    let path = cache_path()?;
    read_once_at(&path)
}

fn read_bounded_cache_bytes(path: &Path) -> Option<(Vec<u8>, i64)> {
    let (file, len) = crate::open_regular_readonly(path, USAGE_CACHE_MAX_BYTES)?;
    let mtime_ms = file
        .metadata()
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0);
    let mut bytes = Vec::with_capacity(len.min(USAGE_CACHE_MAX_BYTES) as usize);
    file.take(USAGE_CACHE_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > USAGE_CACHE_MAX_BYTES {
        tracing::warn!(
            "usage_cache: refusing file exceeding {} bytes during read",
            USAGE_CACHE_MAX_BYTES
        );
        return None;
    }
    Some((bytes, mtime_ms))
}

fn read_once_at(path: &Path) -> Option<UsageCache> {
    let (bytes, _) = read_bounded_cache_bytes(path)?;
    serde_json::from_slice::<UsageCache>(&bytes)
        .map(|c| sanitize_expired_windows(c, now_ms()))
        .map_err(|e| {
            tracing::warn!("usage_cache parse failed: {e}");
            e
        })
        .ok()
}

fn read_with_mtime() -> UsageCacheUpdate {
    let Some(path) = cache_path() else {
        return UsageCacheUpdate {
            cache: None,
            mtime_ms: 0,
        };
    };
    read_with_mtime_at(&path)
}

fn read_with_mtime_at(path: &Path) -> UsageCacheUpdate {
    let Some((bytes, mtime_ms)) = read_bounded_cache_bytes(path) else {
        return UsageCacheUpdate {
            cache: None,
            mtime_ms: 0,
        };
    };
    let cache = serde_json::from_slice::<UsageCache>(&bytes)
        .map(|c| sanitize_expired_windows(c, now_ms()))
        .map_err(|e| {
            tracing::warn!("usage_cache parse failed: {e}");
            e
        })
        .ok();
    UsageCacheUpdate { cache, mtime_ms }
}

/// 启动 watcher; 通过 `tx` 推送 update. 后台线程持有 watcher 直到 sender 关闭.
/// 启动时立刻推一次当前值 (即使是 None) 让前端拿到初始状态.
pub fn spawn_watcher(tx: mpsc::UnboundedSender<UsageCacheUpdate>) {
    // 立刻推一次初值
    let initial = read_with_mtime();
    let _ = tx.send(initial);

    let Some(path) = cache_path() else {
        tracing::info!("usage_cache: no $HOME, watcher skipped");
        return;
    };
    // 监听 ~/.claude 目录 (文件可能尚未创建) 而非具体文件
    let watch_dir = match path.parent() {
        Some(p) => p.to_path_buf(),
        None => return,
    };
    let target_name = path.file_name().map(|n| n.to_os_string());
    crate::spawn_dir_watcher(
        "usage_cache",
        watch_dir,
        RecursiveMode::NonRecursive,
        Duration::from_millis(100),
        tx,
        move |ev| is_relevant(ev, &target_name),
        read_with_mtime,
    );
}

fn is_relevant(ev: &notify::Result<Event>, target_name: &Option<std::ffi::OsString>) -> bool {
    let Ok(ev) = ev else { return true };
    if ev.need_rescan() {
        return true;
    }
    // 我们关心: usage_cache.json 的 Create / Modify / Remove
    // 但 atomic write 会触发 .lock 文件事件 — 这些不相关
    let Some(name) = target_name.as_ref() else {
        return true;
    };
    let matches_target = ev
        .paths
        .iter()
        .any(|p| p.file_name().map(|n| n == name).unwrap_or(false));
    matches_target
        && matches!(
            ev.kind,
            EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_path_uses_home() {
        let p = cache_path();
        assert!(p.is_some());
        let s = p.unwrap();
        assert!(s.ends_with(".claude/usage_cache.json"));
    }

    #[test]
    fn parses_sample_json() {
        let sample = r#"{"five_hour":{"utilization":6.0,"resets_at":"2026-05-27T17:20:00.627649+00:00"},"seven_day":{"utilization":19.0,"resets_at":"2026-06-01T09:00:00.627668+00:00"},"seven_day_oauth_apps":null,"seven_day_opus":null,"seven_day_sonnet":{"utilization":0.0,"resets_at":null},"extra_usage":{"is_enabled":false,"monthly_limit":null,"used_credits":null,"utilization":null,"currency":null,"disabled_reason":null}}"#;
        let parsed: UsageCache = serde_json::from_str(sample).expect("parse");
        assert_eq!(parsed.five_hour.as_ref().unwrap().utilization, 6.0);
        assert_eq!(parsed.seven_day.as_ref().unwrap().utilization, 19.0);
        assert_eq!(parsed.seven_day_sonnet.as_ref().unwrap().utilization, 0.0);
        assert!(parsed
            .seven_day_sonnet
            .as_ref()
            .unwrap()
            .resets_at
            .is_none());
        assert!(!parsed.extra_usage.as_ref().unwrap().is_enabled);
    }

    #[test]
    fn null_fields_default_and_expired_windows_reset() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("usage_cache.json");
        std::fs::write(
            &file,
            r#"{
                "five_hour": {"utilization": 85.0, "resets_at": "2020-01-01T00:00:00Z"},
                "seven_day": {"utilization": 42.0, "resets_at": "2099-01-01T00:00:00Z"},
                "seven_day_sonnet": {"utilization": null, "resets_at": null},
                "extra_usage": {"is_enabled": null}
            }"#,
        )
        .unwrap();
        let parsed = read_once_at(&file).expect("should parse with null fields");
        // 已过期的 5h 窗口应归零并清空 resets_at
        let fh = parsed.five_hour.unwrap();
        assert_eq!(fh.utilization, 0.0);
        assert_eq!(fh.resets_at, None);
        // 未过期的 7d 窗口保留
        let sd = parsed.seven_day.unwrap();
        assert_eq!(sd.utilization, 42.0);
        assert_eq!(sd.resets_at.as_deref(), Some("2099-01-01T00:00:00Z"));
        // null 数值/布尔回退默认值
        assert_eq!(parsed.seven_day_sonnet.unwrap().utilization, 0.0);
        assert!(!parsed.extra_usage.unwrap().is_enabled);
    }

    #[test]
    fn read_with_mtime_rejects_oversized_and_reads_valid() {
        let dir = tempfile::tempdir().unwrap();

        // 合法 cache 文件正常解析并返回非零 mtime
        let valid = dir.path().join("usage_cache.json");
        std::fs::write(
            &valid,
            r#"{"five_hour":{"utilization":12.5,"resets_at":null}}"#,
        )
        .unwrap();
        let u = read_with_mtime_at(&valid);
        assert!(u.mtime_ms > 0);
        assert_eq!(u.cache.unwrap().five_hour.unwrap().utilization, 12.5);

        // 超出 USAGE_CACHE_MAX_BYTES 的文件必须被 read_with_mtime_at 和 read_once_at 拒绝
        let huge = dir.path().join("oversized.json");
        let f = std::fs::File::create(&huge).unwrap();
        f.set_len(USAGE_CACHE_MAX_BYTES + 1).unwrap();
        let u2 = read_with_mtime_at(&huge);
        assert!(u2.cache.is_none(), "oversized cache must be rejected");
        assert_eq!(u2.mtime_ms, 0);
        assert!(read_once_at(&huge).is_none());

        #[cfg(unix)]
        {
            let link = dir.path().join("link.json");
            std::os::unix::fs::symlink(&valid, &link).unwrap();
            let u3 = read_with_mtime_at(&link);
            assert!(u3.cache.is_none(), "symlink must not be followed");
            assert!(read_once_at(&link).is_none());
        }
    }
}
