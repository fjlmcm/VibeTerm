//! Agent 状态嗅探 — 纯被动文件监听, 不联网, 不写用户配置.
//!
//! 数据源:
//!   - Claude:
//!     - `~/.claude/usage_cache.json`  →  5h/7d quota (服务端给, 准确)
//!     - `~/.claude/projects/<sanitize(cwd)>/<sid>.jsonl`  →  context / model
//!   - Codex:
//!     - `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl`  →  全字段 (rate_limits 内联)
//!
//! 各 watcher 各自 emit(`ClaudeSession` / `CodexSnapshot` / `UsageCache`), 由 IPC 层转发前端.
//!
//! 设计:
//!   - watcher 独立线程, 用 notify crate 监听 FS
//!   - 每次变更 debounce 200ms (避免 atomic write 触发多次)
//!   - 解析后通过 mpsc::UnboundedSender 推给主循环, 主循环 emit IPC

use serde::{Deserialize, Serialize};

pub mod claude;
pub mod codex;

/// 单行字节硬上限 (4MB): 跳过超长畸形行(防 OOM), 但继续扫后续行不中断。
pub(crate) const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;

/// 从 `BufRead` 读取单行原始字节存入 `buf`(复用缓冲区, 避免每行堆分配)。
///
/// 返回:
/// - `Ok(None)` = EOF
/// - `Ok(Some(false))` = 正常完整行(长度 ≤ `max_bytes`), 内容在 `buf` 中
/// - `Ok(Some(true))` = 单行超过 `max_bytes`, 已丢弃至下一个 `\n` 或 EOF(`buf` 已清空)
///
/// 与 `BufRead::lines()` 不同: 永不因单行含非法 UTF-8 字节而中止后续行迭代,
/// 也永不为超长畸形行分配超过 `max_bytes` 的内存。
pub(crate) fn read_bounded_line<R: std::io::BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<Option<bool>> {
    buf.clear();
    let mut oversized = false;
    let mut read_any = false;
    loop {
        let chunk = match reader.fill_buf() {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if chunk.is_empty() {
            return Ok(if read_any { Some(oversized) } else { None });
        }
        read_any = true;
        if let Some(nl) = chunk.iter().position(|&b| b == b'\n') {
            let take = nl + 1;
            if !oversized && buf.len() + take <= max_bytes {
                buf.extend_from_slice(&chunk[..take]);
            } else {
                oversized = true;
                buf.clear();
            }
            reader.consume(take);
            return Ok(Some(oversized));
        }
        let len = chunk.len();
        if !oversized && buf.len() + len <= max_bytes {
            buf.extend_from_slice(chunk);
        } else {
            oversized = true;
            buf.clear();
        }
        reader.consume(len);
    }
}

/// 等待目标监听目录出现(每 5s 轮询一次, 以 500ms 切片检查发送端是否关闭以快速响应退出)。
/// 返回 `true` 表示目录已存在, `false` 表示发送端已关闭应退出线程。
pub(crate) fn wait_for_dir<T>(
    dir: &std::path::Path,
    tx: &tokio::sync::mpsc::UnboundedSender<T>,
) -> bool {
    if dir.is_dir() {
        return true;
    }
    tracing::info!(
        "agent-watch: {} doesn't exist yet, polling until created",
        dir.display()
    );
    while !dir.is_dir() {
        if tx.is_closed() {
            return false;
        }
        for _ in 0..10 {
            if tx.is_closed() {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
    }
    true
}

// ---- Claude ----

/// `~/.claude/usage_cache.json` 完整反序列化结构
#[derive(Debug, Clone, Serialize, Deserialize, Default, specta::Type)]
pub struct UsageCache {
    pub five_hour: Option<QuotaWindow>,
    pub seven_day: Option<QuotaWindow>,
    /// Sonnet 独占 7d 配额 (付费/分级用户)
    pub seven_day_sonnet: Option<QuotaWindow>,
    /// Opus 独占 7d 配额
    pub seven_day_opus: Option<QuotaWindow>,
    pub seven_day_oauth_apps: Option<QuotaWindow>,
    pub extra_usage: Option<ExtraUsage>,
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
pub struct QuotaWindow {
    /// 0..=100, 服务端给的已用百分比
    pub utilization: f64,
    /// ISO8601 (UTC); 注意 Claude 文件里可能是 null
    pub resets_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, specta::Type)]
pub struct ExtraUsage {
    pub is_enabled: bool,
    pub monthly_limit: Option<f64>,
    pub used_credits: Option<f64>,
    pub utilization: Option<f64>,
    pub currency: Option<String>,
    pub disabled_reason: Option<String>,
}

/// Session 级信息 — 由 v2 的 project transcript watcher 填充
#[derive(Debug, Clone, Serialize, Default, specta::Type)]
pub struct ClaudeSession {
    pub session_id: String,
    pub project_path: String,
    pub model: Option<String>,
    /// 当前 context 使用量 (input + cache_read + cache_creation, 不含 output)
    pub context_tokens: Option<u64>,
    /// 模型上下文窗口上限 (根据 model_id 查表)
    pub context_window: Option<u64>,
    /// Prompt cache 5min TTL 到期时刻 (unix ms) — None = 没用过 5min cache.
    /// Anthropic prompt cache 5m 跟 1h 是两个独立 TTL, 取最后一次 cache_creation
    /// 写入时刻 + TTL 长度作为到期时刻. 后续 cache_read 命中不刷新 TTL.
    pub cache_5m_until_ms: Option<i64>,
    /// Prompt cache 1h TTL 到期时刻 (unix ms) — None = 没用过 1h cache.
    pub cache_1h_until_ms: Option<i64>,
    /// 最新一次 hook 回传 (transcript 里的 attachment.response) 携带的 reasoning effort
    /// 等级 (`low` / `medium` / `high` / `xhigh` 等). Claude 仅在 hook 触发时把 effort
    /// 写进 transcript, 没 hook / 没取到 → None (widget 不显, 不臆造).
    pub effort: Option<String>,
    /// 最后一条 assistant 的 `stop_reason`:`"end_turn"` = 一轮答完(供完成检测),
    /// `"tool_use"` = 中间步骤。None = 该格式无此字段(优雅降级,不臆造完成)。
    pub stop_reason: Option<String>,
    /// 最后一条 assistant 顶层 `uuid` — 完成检测去重(同一轮 watcher 多次 emit 只标一次)。
    pub last_turn_id: Option<String>,
}

// ---- Codex ----

#[derive(Debug, Clone, Serialize, Default, specta::Type)]
pub struct CodexSnapshot {
    pub session_id: String,
    pub cwd: String,
    pub model: Option<String>,
    pub model_provider: Option<String>,
    pub cli_version: Option<String>,
    /// 当前 turn 的 total_tokens (跟 Codex CLI `tokens_in_context_window` 一致).
    pub context_tokens: Option<u64>,
    pub context_window: Option<u64>,
    /// Context 占用百分比 — 严格按 Codex CLI 算法 (扣 BASELINE_TOKENS=12000).
    /// 公式: (total_tokens - 12000) / (context_window - 12000) * 100, clamp 0..100.
    /// 不算就 None (window 太小或缺数据). 前端 codex-ctx widget 直接用这个值,
    /// 不要自己 ratio, 否则跟 Codex CLI 显示对不上.
    pub context_used_pct: Option<f64>,
    /// rate_limits.primary — Codex 主配额 (window_minutes / used_percent / resets_at)
    pub primary_limit: Option<RateLimit>,
    /// rate_limits.secondary — 次配额 (一般是 5h 之类)
    pub secondary_limit: Option<RateLimit>,
    pub plan_type: Option<String>,
    pub updated_at_ms: i64,
    /// 最近几次 turn 的 tokens / min (用 token_count 事件时间戳算)
    pub tokens_per_min_recent: f64,
    /// "normal" / "moderate" / "high" — 跟 Claude 同阈值
    pub burn_rate_level: String,
    /// 最新 turn 的 reasoning effort (`xhigh` / `high` / `normal` / `low`)
    pub effort: Option<String>,
    /// 最近一条记录是否为 `task_complete` 事件(= codex 答完一轮,供完成检测)。
    pub task_completed: bool,
    /// 最后一个 `task_complete` 的去重标识(timestamp/序号)。
    pub last_turn_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
pub struct RateLimit {
    pub used_percent: f64,
    /// 窗口长度 (分钟) — 10080 = 7 天, 300 = 5 小时.
    /// 上游 Codex 协议是 Option (free 计划 / 新模型常为 null), 必须容错:
    /// 否则 null 会让整条 token_count 反序列化失败, 连 context_window 一起丢。
    #[serde(default)]
    pub window_minutes: Option<u64>,
    /// unix seconds — 上游可能为 null → Option
    #[serde(default)]
    pub resets_at: Option<i64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn read_bounded_line_skips_oversized_and_preserves_subsequent_lines() {
        let mut data = Vec::new();
        data.extend_from_slice(b"first\n");
        data.extend_from_slice(&[b'x'; 128]);
        data.push(b'\n');
        data.extend_from_slice(b"bad\xFF\xFEutf8\n");
        data.extend_from_slice(b"last");

        let mut reader = Cursor::new(data);
        let mut buf = Vec::new();

        assert_eq!(
            read_bounded_line(&mut reader, &mut buf, 32).unwrap(),
            Some(false)
        );
        assert_eq!(buf, b"first\n");

        // 129-byte line > 32-byte cap → skipped, buf empty
        assert_eq!(
            read_bounded_line(&mut reader, &mut buf, 32).unwrap(),
            Some(true)
        );
        assert!(buf.is_empty());

        // Invalid UTF-8 line still returned cleanly without aborting iteration
        assert_eq!(
            read_bounded_line(&mut reader, &mut buf, 32).unwrap(),
            Some(false)
        );
        assert_eq!(buf, b"bad\xFF\xFEutf8\n");

        // Final line without trailing newline
        assert_eq!(
            read_bounded_line(&mut reader, &mut buf, 32).unwrap(),
            Some(false)
        );
        assert_eq!(buf, b"last");

        // EOF
        assert_eq!(read_bounded_line(&mut reader, &mut buf, 32).unwrap(), None);
    }
}
