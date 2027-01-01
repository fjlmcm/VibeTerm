//! Agent 状态嗅探 — 纯被动文件监听, 不联网, 不写用户配置.
//!
//! 数据源(全部严格只读, 绝不读取凭据文件):
//!   - Claude:
//!     - `~/.claude/usage_cache.json`  →  5h/7d quota (服务端给, 准确)
//!     - `~/.claude/projects/<sanitize(cwd)>/<sid>.jsonl`  →  context / model
//!   - Codex:
//!     - `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl`  →  全字段 (rate_limits 内联)
//!   - Antigravity (`agy`):
//!     - `~/.gemini/antigravity-cli/{cache/last_conversations.json, history.jsonl, brain/<cid>/.system_generated/logs/transcript.jsonl}`
//!   - xAI Grok (`grok`):
//!     - `~/.grok/sessions/<url-encoded-cwd>/<sid>/{summary.json, signals.json, updates.jsonl, events.jsonl, chat_history.jsonl}`
//!
//! 各 watcher 各自 emit(`ClaudeSession` / `CodexSnapshot` / `AgySession` / `GrokSession` / `UsageCache`), 由 IPC 层转发前端.
//!
//! 设计:
//!   - watcher 独立线程, 用 notify crate 监听 FS
//!   - 每次变更 debounce 200ms (避免 atomic write 触发多次)
//!   - 解析后通过 mpsc::UnboundedSender 推给主循环, 主循环 emit IPC

use serde::{Deserialize, Serialize};

pub mod agy;
pub mod claude;
pub mod codex;
pub mod grok;

/// 单行字节硬上限 (4MB): 跳过超长畸形行(防 OOM), 但继续扫后续行不中断。
pub(crate) const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;

/// 反序列化兜底: 字段缺失或显式为 `null` 时回退 `T::default()`,
/// 防止上游 JSONL / usage_cache 某数值或布尔字段为 null 导致整行丢弃。
pub(crate) fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// 判断路径是否为 UNC 网络路径或 Win32 设备路径(`\\server\share`、`//server/share`、
/// `\\?\UNC\...`、`\\.\...` 等), 避免在 `canonicalize` 时触发 SMB 阻塞或 NTLM 凭据外泄。
/// 允许本地扩展路径 `\\?\<Drive>:`(如 `\\?\C:\Users\alice`), 其余 `\\` / `//` 一律拒绝。
pub(crate) fn is_unc_or_device_path(raw: &str) -> bool {
    let s = raw.trim();
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        let b = rest.as_bytes();
        let is_local_drive = b.len() >= 2
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && (b.len() == 2 || matches!(b[2], b'\\' | b'/'));
        return !is_local_drive;
    }
    let b = s.as_bytes();
    b.len() >= 2 && matches!(b[0], b'\\' | b'/') && matches!(b[1], b'\\' | b'/')
}

/// 严格校验会话 ID:仅允许 `1..=128` 字节的 `[A-Za-z0-9_][A-Za-z0-9_-]*`(拒绝 `-` 开头、路径分隔符与 `.`),
/// 同时堵死路径穿越(`..`)与 CLI 选项注入(`--flag`)。
pub(crate) fn is_safe_session_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('-')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// 读取经过安全校验的自定义本地配置目录环境变量(如 `CODEX_HOME` / `CLAUDE_CONFIG_DIR`):
/// 必须为非空、绝对本地路径,且非 UNC/设备路径。
pub(crate) fn validated_env_dir(var: &str) -> Option<std::path::PathBuf> {
    let raw = std::env::var(var).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() || is_unc_or_device_path(trimmed) {
        return None;
    }
    let p = std::path::PathBuf::from(trimmed);
    p.is_absolute().then_some(p)
}

/// 规范化工作目录字符串(剥离 Windows `\\?\` / `\\?\UNC\` 扩展前缀与尾部斜杠,Windows 下统一小写反斜杠)。
pub(crate) fn normalize_cwd_str(p: &str) -> String {
    let trimmed = p.trim();
    let owned: String;
    let mut s = if trimmed.len() >= 8 && trimmed.as_bytes()[..8].eq_ignore_ascii_case(br"\\?\UNC\")
    {
        owned = format!(r"\\{}", &trimmed[8..]);
        owned.as_str()
    } else if let Some(rest) = trimmed.strip_prefix(r"\\?\") {
        rest
    } else {
        trimmed
    };
    while s.len() > 1 && (s.ends_with('/') || s.ends_with('\\')) {
        if s.len() == 3 && s.as_bytes()[1] == b':' {
            break;
        }
        s = &s[..s.len() - 1];
    }
    #[cfg(windows)]
    {
        s.replace('/', "\\").to_lowercase()
    }
    #[cfg(not(windows))]
    {
        s.to_string()
    }
}

/// 比较两个本地 CWD 是否指向同一目录(先做字符串归一匹配,未命中时在拒绝 UNC/设备路径后回退 `canonicalize`)。
pub(crate) fn cwds_match(a: &str, b: &str) -> bool {
    let na = normalize_cwd_str(a);
    let nb = normalize_cwd_str(b);
    if na.is_empty() || nb.is_empty() {
        return false;
    }
    if na == nb {
        return true;
    }
    if is_unc_or_device_path(a) || is_unc_or_device_path(b) {
        return false;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

/// 计算最近 N=10 条 `(timestamp_ms, turn_tokens)` 事件的近期速率 `(tokens_per_min, level)`。
pub(crate) fn compute_recent_burn_rate(events: &[(i64, u64)]) -> (f64, String) {
    let n = events.len().min(10);
    let slice = &events[events.len() - n..];
    if n < 2 {
        return (0.0, "normal".to_string());
    }
    let first_ts = slice.first().map(|(t, _)| *t).unwrap_or(0);
    let last_ts = slice.last().map(|(t, _)| *t).unwrap_or(0);
    let span_min = ((last_ts - first_ts).max(1_000) as f64) / 60_000.0;
    let sum: u64 = slice
        .iter()
        .fold(0u64, |acc, (_, t)| acc.saturating_add(*t));
    let rate = if span_min > 0.0 {
        sum as f64 / span_min
    } else {
        0.0
    };
    let level = if rate < 2000.0 {
        "normal"
    } else if rate < 5000.0 {
        "moderate"
    } else {
        "high"
    };
    (rate, level.to_string())
}

/// 安全只读打开常规文件并校验大小上限(防 symlink TOCTOU 与 FIFO 阻塞)。
///
/// 1. `symlink_metadata` 快速拒绝 symlink / 目录 / FIFO / 超限文件;
/// 2. Unix 用 `O_NOFOLLOW | O_NONBLOCK` 打开, 堵住 open 前后的 symlink 替换与 FIFO 挂起窗口;
///    Windows 遇到瞬态 `ERROR_SHARING_VIOLATION` (32) 时短暂退避重试最多 3 次;
/// 3. 打开后对 fd 再做 `file.metadata()` 验证 `is_file() && len <= max_bytes`。
pub(crate) fn open_regular_readonly(
    path: &std::path::Path,
    max_bytes: u64,
) -> Option<(std::fs::File, u64)> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() > max_bytes {
        return None;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    let file = {
        const ERROR_SHARING_VIOLATION: i32 = 32;
        let mut attempt = 0u8;
        loop {
            match opts.open(path) {
                Ok(f) => break f,
                Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) && attempt < 3 => {
                    attempt += 1;
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                Err(_) => return None,
            }
        }
    };
    #[cfg(not(windows))]
    let file = opts.open(path).ok()?;
    let fmeta = file.metadata().ok()?;
    if !fmeta.file_type().is_file() || fmeta.len() > max_bytes {
        return None;
    }
    Some((file, fmeta.len()))
}

/// 从 `BufRead` 读取单行原始字节存入 `buf`(复用缓冲区, 避免每行堆分配)。
///
/// 返回:
/// - `Ok(None)` = EOF
/// - `Ok(Some((consumed, false)))` = 正常完整行(长度 ≤ `max_bytes`), `consumed` 为实际消费字节数, 内容在 `buf` 中
/// - `Ok(Some((consumed, true)))` = 单行超过 `max_bytes`, 已消费并丢弃 `consumed` 字节至下一个 `\n` 或 EOF(`buf` 已清空)
///
/// 与 `BufRead::lines()` 不同: 永不因单行含非法 UTF-8 字节而中止后续行迭代,
/// 也永不为超长畸形行分配超过 `max_bytes` 的内存。
pub(crate) fn read_bounded_line<R: std::io::BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<Option<(u64, bool)>> {
    buf.clear();
    let mut oversized = false;
    let mut consumed: u64 = 0;
    loop {
        let chunk = match reader.fill_buf() {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if chunk.is_empty() {
            return Ok(if consumed > 0 {
                Some((consumed, oversized))
            } else {
                None
            });
        }
        if let Some(nl) = chunk.iter().position(|&b| b == b'\n') {
            let take = nl + 1;
            if !oversized && buf.len() + take <= max_bytes {
                buf.extend_from_slice(&chunk[..take]);
            } else {
                oversized = true;
                buf.clear();
            }
            reader.consume(take);
            consumed = consumed.saturating_add(take as u64);
            return Ok(Some((consumed, oversized)));
        }
        let len = chunk.len();
        if !oversized && buf.len() + len <= max_bytes {
            buf.extend_from_slice(chunk);
        } else {
            oversized = true;
            buf.clear();
        }
        reader.consume(len);
        consumed = consumed.saturating_add(len as u64);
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

#[cfg(unix)]
#[derive(PartialEq, Eq)]
struct DirIdentity(u64, u64);

#[cfg(windows)]
#[derive(PartialEq, Eq)]
struct DirIdentity(u32, u64);

#[cfg(not(any(unix, windows)))]
#[derive(PartialEq, Eq)]
struct DirIdentity;

fn dir_identity(path: &std::path::Path) -> Option<DirIdentity> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_dir() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(DirIdentity(meta.dev(), meta.ino()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS,
        };

        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
            .ok()?;
        // SAFETY: BY_HANDLE_FILE_INFORMATION 为纯数值 C 结构体, 全零初始化合法。
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: file 持有有效打开目录句柄, info 为有效可写输出结构体。
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
        if ok == 0 {
            return None;
        }
        let file_index = ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64);
        Some(DirIdentity(info.dwVolumeSerialNumber, file_index))
    }
    #[cfg(not(any(unix, windows)))]
    {
        Some(DirIdentity)
    }
}

/// 启动目录监听线程(三处 watcher 共用):
/// - 每 2s `recv_timeout` 轮询检查 `tx.is_closed()`, 避免接收端关闭后线程永久挂死;
/// - 若 `watch_dir` 被删除或删除后重建(含 Unix inode 替换), 自动跳出并重新等待与挂接 watcher;
/// - 收到相关事件后按 `debounce` 合并重读并通过 `tx` 推送。
pub(crate) fn spawn_dir_watcher<T, FRel, FRead>(
    label: &'static str,
    watch_dir: std::path::PathBuf,
    mode: notify::RecursiveMode,
    debounce: std::time::Duration,
    tx: tokio::sync::mpsc::UnboundedSender<T>,
    is_relevant: FRel,
    read: FRead,
) where
    T: Send + 'static,
    FRel: Fn(&notify::Result<notify::Event>) -> bool + Send + 'static,
    FRead: Fn() -> T + Send + 'static,
{
    use notify::Watcher;

    std::thread::spawn(move || {
        let mut first_attach = true;
        let mut existed_initially = watch_dir.is_dir();
        loop {
            if !wait_for_dir(&watch_dir, &tx) {
                return;
            }
            let attached_id = dir_identity(&watch_dir);
            let (n_tx, n_rx) = std::sync::mpsc::channel::<notify::Result<notify::Event>>();
            let mut watcher = match notify::recommended_watcher(n_tx) {
                Ok(w) => w,
                Err(e) => {
                    tracing::warn!("{label}: watcher init failed: {e}");
                    return;
                }
            };
            if let Err(e) = watcher.watch(&watch_dir, mode) {
                tracing::warn!("{label}: watch {} failed: {e}", watch_dir.display());
                if tx.is_closed() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_secs(2));
                continue;
            }
            tracing::info!("{label}: watching {}", watch_dir.display());
            if (!first_attach || !existed_initially) && tx.send(read()).is_err() {
                return;
            }
            first_attach = false;
            existed_initially = true;

            loop {
                let first = match n_rx.recv_timeout(std::time::Duration::from_secs(2)) {
                    Ok(r) => r,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        if tx.is_closed() {
                            return;
                        }
                        if dir_identity(&watch_dir) != attached_id {
                            tracing::info!(
                                "{label}: watch dir {} replaced/removed, re-watching",
                                watch_dir.display()
                            );
                            if tx.send(read()).is_err() {
                                return;
                            }
                            break;
                        }
                        continue;
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                };
                if tx.is_closed() {
                    return;
                }
                if !is_relevant(&first) {
                    if dir_identity(&watch_dir) != attached_id {
                        if tx.send(read()).is_err() {
                            return;
                        }
                        break;
                    }
                    continue;
                }
                let deadline = std::time::Instant::now() + debounce;
                while let Some(remaining) =
                    deadline.checked_duration_since(std::time::Instant::now())
                {
                    if n_rx.recv_timeout(remaining).is_err() {
                        break;
                    }
                }
                if tx.send(read()).is_err() {
                    return;
                }
                if dir_identity(&watch_dir) != attached_id {
                    break;
                }
            }
        }
    });
}

// ---- Cross-task clean transcript reply ----

/// 从只读 agent transcript (`claude` / `codex` / `agy` / `grok`) 提取的最新一轮纯净回复快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptReply {
    /// 最新一轮 assistant 纯净 Markdown 文本(不含 TUI 边框与 ANSI 控制码)。
    pub text: String,
    /// 当前轮是否已明确结束(Claude `end_turn`, Codex `task_complete`, Agy 终态 `PLANNER_RESPONSE`, Grok `turn_completed`/`turn_ended`)。
    pub turn_done: bool,
    /// 完成轮的去重标识。
    pub turn_id: Option<String>,
    /// 若查询时传入了 `after_marker`,表示是否已在 transcript 中观测到携带该标记的用户消息。
    pub saw_marker: bool,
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
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub utilization: f64,
    /// ISO8601 (UTC); 注意 Claude 文件里可能是 null
    #[serde(default)]
    pub resets_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, specta::Type)]
pub struct ExtraUsage {
    #[serde(default, deserialize_with = "deserialize_null_default")]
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
    #[serde(default, deserialize_with = "deserialize_null_default")]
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

// ---- Google Antigravity (`agy`) ----

#[derive(Debug, Clone, Serialize, Default, specta::Type)]
pub struct AgySession {
    pub session_id: String,
    pub cwd: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// 当前上下文占用 (`input_tokens + cache_read_tokens`)
    pub context_tokens: Option<u64>,
    pub context_window: Option<u64>,
    pub context_used_pct: Option<f64>,
    pub tokens_per_min_recent: f64,
    pub burn_rate_level: String,
    /// 最新一轮是否已由无 tool_calls 的终态 `PLANNER_RESPONSE` 结束
    pub turn_done: bool,
    /// 完成轮去重标识 (`<session_id>:<step_index>`)
    pub last_turn_id: Option<String>,
}

// ---- xAI Grok CLI (`grok`) ----

#[derive(Debug, Clone, Serialize, Default, specta::Type)]
pub struct GrokSession {
    pub session_id: String,
    pub cwd: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub context_tokens: Option<u64>,
    pub context_window: Option<u64>,
    /// 上下文占用百分比(优先读 Grok 自身 `signals.json` 的 `contextWindowUsage`)
    pub context_used_pct: Option<f64>,
    pub turn_count: Option<u64>,
    /// 最新一轮是否已结束 (`updates.jsonl` `turn_completed` 或 `events.jsonl` `turn_ended`)
    pub turn_done: bool,
    /// 完成轮去重标识 (`prompt_id` / `eventId` / `ts`)
    pub last_turn_id: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn read_bounded_line_skips_oversized_and_reports_consumed_bytes() {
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
            Some((6, false))
        );
        assert_eq!(buf, b"first\n");

        // 129-byte line > 32-byte cap → skipped, buf empty, consumed == 129
        assert_eq!(
            read_bounded_line(&mut reader, &mut buf, 32).unwrap(),
            Some((129, true))
        );
        assert!(buf.is_empty());

        // Invalid UTF-8 line still returned cleanly without aborting iteration
        assert_eq!(
            read_bounded_line(&mut reader, &mut buf, 32).unwrap(),
            Some((10, false))
        );
        assert_eq!(buf, b"bad\xFF\xFEutf8\n");

        // Final line without trailing newline
        assert_eq!(
            read_bounded_line(&mut reader, &mut buf, 32).unwrap(),
            Some((4, false))
        );
        assert_eq!(buf, b"last");

        // EOF
        assert_eq!(read_bounded_line(&mut reader, &mut buf, 32).unwrap(), None);
    }

    #[test]
    fn open_regular_readonly_enforces_size_and_rejects_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let ok = dir.path().join("ok.txt");
        std::fs::write(&ok, b"hello").unwrap();
        let (_, len) = open_regular_readonly(&ok, 10).expect("small regular file");
        assert_eq!(len, 5);
        assert!(
            open_regular_readonly(&ok, 4).is_none(),
            "oversized file must be rejected"
        );
        assert!(
            open_regular_readonly(dir.path(), 100).is_none(),
            "dir must be rejected"
        );

        #[cfg(unix)]
        {
            let link = dir.path().join("link.txt");
            std::os::unix::fs::symlink(&ok, &link).unwrap();
            assert!(
                open_regular_readonly(&link, 100).is_none(),
                "symlink must be rejected"
            );
        }
    }

    #[test]
    fn is_unc_or_device_path_classifies_paths() {
        assert!(!is_unc_or_device_path("/Users/alice/proj"));
        assert!(!is_unc_or_device_path(r"C:\Users\alice\proj"));
        assert!(!is_unc_or_device_path("C:/Users/alice/proj"));
        assert!(!is_unc_or_device_path(r"\\?\C:\Users\alice\proj"));
        assert!(!is_unc_or_device_path(r"\\?\D:"));

        assert!(is_unc_or_device_path(r"\\server\share\proj"));
        assert!(is_unc_or_device_path("//server/share/proj"));
        assert!(is_unc_or_device_path(r"\\?\UNC\server\share\proj"));
        assert!(is_unc_or_device_path(r"\\?\unc\server\share\proj"));
        assert!(is_unc_or_device_path(r"\\.\pipe\docker_engine"));
        assert!(is_unc_or_device_path(r"\\.\PhysicalDrive0"));
        assert!(is_unc_or_device_path(r"\\?\Volume{1234}\"));
    }
}
