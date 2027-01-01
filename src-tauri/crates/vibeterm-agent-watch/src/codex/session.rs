//! Codex session 监听 — `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl`.
//!
//! 一个 rollout 文件 = 一次 Codex session, 行格式:
//!   - `type=session_meta` (首行): id / cwd / model_provider / cli_version
//!   - `type=turn_context`: model / effort
//!   - `type=event_msg`, `payload.type=token_count`: 上下文 + rate_limits
//!
//! v3 实现: 全局取最新 rollout (any cwd), 解析最新 token_count 给前端.
//! v4 会按 cwd 过滤.

use std::io::{BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use notify::{Event, EventKind, RecursiveMode};
use serde::Deserialize;
use tokio::sync::mpsc;

use crate::{deserialize_null_default, CodexSnapshot, RateLimit};

/// 单个 rollout 全量读取阈值 (2MB, 对齐 claude `TAIL_THRESHOLD_BYTES`);
/// 超出 2MB 时改用「头部 64KB + 尾部 2MB」策略, 避免 50+ 并发 Codex 会话每轮全扫 16MB 放大磁盘 I/O。
const ROLLOUT_MAX_BYTES: u64 = 2 * 1024 * 1024;
const ROLLOUT_HEAD_BYTES: u64 = 64 * 1024;
const ROLLOUT_TAIL_BYTES: u64 = 2 * 1024 * 1024;
/// 扫最近 N 个日历日目录(按解析的 YYYY/MM/DD 倒序, 不依赖目录 mtime)。
pub(crate) const RECENT_DAY_LIMIT: usize = 14;

pub fn sessions_root() -> Option<PathBuf> {
    if let Some(custom) = crate::validated_env_dir("CODEX_HOME") {
        return Some(custom.join("sessions"));
    }
    Some(dirs::home_dir()?.join(".codex").join("sessions"))
}

fn parse_ascii_u32(s: &std::ffi::OsStr) -> Option<u32> {
    let s = s.to_str()?;
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// 扫最新 `max_days` 个日历日目录(`YYYY/MM/DD`)下的常规 rollout-*.jsonl(跳过 symlink),
/// 先按解析出的 `(year, month, day)` 倒序选日历日目录, 再按文件 mtime 倒序返回 `(path, mtime_ms)`。
pub(crate) fn recent_rollouts_in(root: &Path, max_days: usize) -> Vec<(PathBuf, i64)> {
    fn mtime_ms(e: &std::fs::DirEntry) -> i64 {
        e.metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|d| i64::try_from(d.as_millis()).ok())
            .unwrap_or(0)
    }
    fn subdirs(p: &Path) -> Vec<std::fs::DirEntry> {
        std::fs::read_dir(p)
            .map(|rd| {
                rd.flatten()
                    .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                    .collect()
            })
            .unwrap_or_default()
    }
    // 进入 YYYY 目录 -> MM 目录 -> DD 目录, 按日历日期降序取最近 max_days 天
    let mut day_dirs: Vec<((u32, u32, u32), PathBuf)> = Vec::new();
    for y in subdirs(root) {
        let Some(year) = parse_ascii_u32(&y.file_name()) else {
            continue;
        };
        for m in subdirs(&y.path()) {
            let Some(month) = parse_ascii_u32(&m.file_name()).filter(|v| (1..=12).contains(v))
            else {
                continue;
            };
            for d in subdirs(&m.path()) {
                let Some(day) = parse_ascii_u32(&d.file_name()).filter(|v| (1..=31).contains(v))
                else {
                    continue;
                };
                day_dirs.push(((year, month, day), d.path()));
            }
        }
    }
    day_dirs.sort_by_key(|(ymd, _)| std::cmp::Reverse(*ymd));
    day_dirs.truncate(max_days);

    let mut candidates: Vec<(PathBuf, i64)> = Vec::new();
    for (_, dir) in day_dirs {
        if let Ok(files) = std::fs::read_dir(&dir) {
            for f in files.flatten() {
                if !f.file_type().map(|t| t.is_file()).unwrap_or(false) {
                    continue;
                }
                let fp = f.path();
                if fp.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                    continue;
                }
                candidates.push((fp, mtime_ms(&f)));
            }
        }
    }
    candidates.sort_by_key(|e| std::cmp::Reverse(e.1));
    candidates
}

/// 扫近 RECENT_DAY_LIMIT 个日历日目录下所有常规 rollout-*.jsonl, 按文件 mtime 倒序返回。
fn recent_rollouts(root: &Path) -> Vec<(PathBuf, i64)> {
    recent_rollouts_in(root, RECENT_DAY_LIMIT)
}

/// 全局 mtime 最新的 rollout (any cwd).
fn find_latest_rollout() -> Option<PathBuf> {
    let root = sessions_root()?;
    if !root.exists() {
        return None;
    }
    recent_rollouts(&root).into_iter().next().map(|(p, _)| p)
}

// --- JSONL 解析 ---

#[derive(Debug, Deserialize)]
struct CodexLine {
    #[serde(rename = "type")]
    line_type: String,
    #[serde(default)]
    timestamp: Option<String>,
    payload: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct SessionMeta {
    id: String,
    cwd: String,
    #[serde(default)]
    model_provider: Option<String>,
    #[serde(default)]
    cli_version: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TurnContext {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TokenCountPayload {
    #[serde(rename = "type")]
    sub_type: String,
    #[serde(default)]
    info: Option<TokenCountInfo>,
    #[serde(default)]
    rate_limits: Option<RateLimits>,
}

#[derive(Debug, Deserialize)]
struct TokenCountInfo {
    /// 上一个 turn 的 token 用量 — `total_tokens` 为当前上下文占用。
    #[serde(default)]
    last_token_usage: Option<TurnTokens>,
    #[serde(default)]
    model_context_window: Option<u64>,
}

#[derive(Debug, Deserialize, Default)]
struct TurnTokens {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    input_tokens: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    output_tokens: u64,
    /// 整个 turn 的 token 总量 (input + output + reasoning). Codex CLI 把它作为
    /// "tokens_in_context_window", 所以 ctx 占用应该用这个值, 不是 input_tokens.
    #[serde(default, deserialize_with = "deserialize_null_default")]
    total_tokens: u64,
}

#[derive(Debug, Deserialize)]
struct RateLimits {
    primary: Option<RateLimit>,
    secondary: Option<RateLimit>,
    plan_type: Option<String>,
}

#[derive(Default)]
struct RolloutAccum {
    session_id: String,
    cwd: String,
    model_provider: Option<String>,
    cli_version: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    context_tokens: Option<u64>,
    context_window: Option<u64>,
    primary: Option<RateLimit>,
    /// (ts_ms, turn_tokens=input+output) — 用于算 burn rate
    token_events: Vec<(i64, u64)>,
    secondary: Option<RateLimit>,
    plan_type: Option<String>,
    /// 单调行序号 — 避免依赖 ISO8601 字符串字典序比较 task_started 与 task_complete
    line_seq: u64,
    last_task_complete: Option<(u64, Option<String>)>,
    last_task_started_seq: Option<u64>,
}

impl RolloutAccum {
    fn feed_line(&mut self, trimmed: &str) {
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            return;
        }
        // 廉价子串预检: 跳过与状态无关的普通消息/工具调用行, 节省 serde 开销
        if !(trimmed.contains("\"session_meta\"")
            || trimmed.contains("\"turn_context\"")
            || trimmed.contains("\"token_count\"")
            || trimmed.contains("\"task_complete\"")
            || trimmed.contains("\"task_started\""))
        {
            return;
        }
        let parsed: CodexLine = match serde_json::from_str(trimmed) {
            Ok(p) => p,
            Err(_) => return,
        };
        self.line_seq += 1;
        let seq = self.line_seq;
        match parsed.line_type.as_str() {
            "session_meta" => {
                if let Ok(m) = serde_json::from_value::<SessionMeta>(parsed.payload) {
                    self.session_id = m.id;
                    self.cwd = m.cwd;
                    self.model_provider = m.model_provider;
                    self.cli_version = m.cli_version;
                }
            }
            "turn_context" => {
                if let Ok(t) = serde_json::from_value::<TurnContext>(parsed.payload) {
                    if t.model.is_some() {
                        self.model = t.model;
                    }
                    if t.effort.is_some() {
                        self.effort = t.effort;
                    }
                }
            }
            "event_msg" => {
                let ts_ms = parsed.timestamp.as_deref().and_then(parse_iso);
                let sub = parsed
                    .payload
                    .get("type")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                if sub.as_deref() == Some("task_complete") {
                    self.last_task_complete = Some((seq, parsed.timestamp));
                } else if sub.as_deref() == Some("task_started") {
                    self.last_task_started_seq = Some(seq);
                } else if let Ok(tc) = serde_json::from_value::<TokenCountPayload>(parsed.payload) {
                    if tc.sub_type != "token_count" {
                        return;
                    }
                    if let Some(info) = tc.info {
                        if let Some(last) = info.last_token_usage {
                            self.context_tokens = Some(last.total_tokens);
                            if let Some(ts) = ts_ms {
                                let turn = last.input_tokens.saturating_add(last.output_tokens);
                                self.token_events.push((ts, turn));
                            }
                        }
                        if info.model_context_window.is_some() {
                            self.context_window = info.model_context_window;
                        }
                    }
                    if let Some(rl) = tc.rate_limits {
                        if rl.primary.is_some() {
                            self.primary = rl.primary;
                        }
                        if rl.secondary.is_some() {
                            self.secondary = rl.secondary;
                        }
                        if rl.plan_type.is_some() {
                            self.plan_type = rl.plan_type;
                        }
                    }
                }
            }
            "task_complete" => {
                self.last_task_complete = Some((seq, parsed.timestamp));
            }
            "task_started" => {
                self.last_task_started_seq = Some(seq);
            }
            _ => {}
        }
    }

    fn finish(self) -> Option<CodexSnapshot> {
        if self.session_id.is_empty() {
            return None;
        }
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);

        // burn rate: 最近 N=10 条 token_count 事件的 turn_tokens / 跨度分钟(下限 1000ms)
        let (tokens_per_min_recent, burn_level) =
            crate::compute_recent_burn_rate(&self.token_events);

        let context_used_pct =
            compute_codex_context_used_pct(self.context_tokens, self.context_window);
        // 当前轮是否已完成: 最后一个 task_complete 行号严格晚于最后一个 task_started
        let task_completed = match (&self.last_task_complete, self.last_task_started_seq) {
            (Some((c_seq, _)), Some(s_seq)) => *c_seq > s_seq,
            (Some(_), None) => true,
            _ => false,
        };
        let last_turn_id = self.last_task_complete.and_then(|(_, ts)| ts);

        Some(CodexSnapshot {
            session_id: self.session_id,
            cwd: self.cwd,
            model: self.model,
            model_provider: self.model_provider,
            cli_version: self.cli_version,
            context_tokens: self.context_tokens,
            context_window: self.context_window,
            context_used_pct,
            primary_limit: self.primary,
            secondary_limit: self.secondary,
            plan_type: self.plan_type,
            updated_at_ms: now_ms,
            tokens_per_min_recent,
            burn_rate_level: burn_level,
            effort: self.effort,
            task_completed,
            last_turn_id,
        })
    }
}

/// 解析 rollout 文件, 提取最关键字段.
/// 小文件(≤ 16MB)流式全扫; 超大文件读头部 64KB(取 session_meta)+ 尾部 2MB(取最新 turn/limits)。
fn build_snapshot(path: &Path) -> Option<CodexSnapshot> {
    build_snapshot_with_limits(
        path,
        ROLLOUT_MAX_BYTES,
        ROLLOUT_HEAD_BYTES,
        ROLLOUT_TAIL_BYTES,
        crate::MAX_LINE_BYTES,
    )
}

fn build_snapshot_with_limits(
    path: &Path,
    max_full_bytes: u64,
    head_bytes: u64,
    tail_bytes: u64,
    max_line_bytes: usize,
) -> Option<CodexSnapshot> {
    let (mut file, len) = crate::open_regular_readonly(path, u64::MAX)?;
    let mut acc = RolloutAccum::default();
    let mut buf = Vec::with_capacity(8192);

    if len <= max_full_bytes {
        let mut reader = BufReader::new(file);
        while let Ok(Some((_, oversized))) =
            crate::read_bounded_line(&mut reader, &mut buf, max_line_bytes)
        {
            if oversized {
                continue;
            }
            let line = String::from_utf8_lossy(&buf);
            acc.feed_line(line.trim());
        }
    } else {
        // 1) Head: 前 head_bytes 取 session_meta(及早期 turn_context);
        //    按实际消费字节数推进 head_end, 即使跳过超长行也不空转扫完整文件。
        let mut head_end: u64 = 0;
        {
            let mut reader = BufReader::new(&mut file);
            while head_end < head_bytes {
                match crate::read_bounded_line(&mut reader, &mut buf, max_line_bytes) {
                    Ok(Some((consumed, oversized))) => {
                        head_end = head_end.saturating_add(consumed);
                        if !oversized {
                            let line = String::from_utf8_lossy(&buf);
                            acc.feed_line(line.trim());
                        }
                    }
                    _ => break,
                }
            }
        }
        // 2) Tail: 从 max(len - tail_bytes, head_end) 起读最新 turn_context / token_count / task_complete;
        //    仅当 tail_start > head_end (可能落在半行中间) 时跳过首行残片, 避免与 head 重叠或误丢首行。
        let tail_start = len.saturating_sub(tail_bytes).max(head_end);
        if tail_start < len && file.seek(SeekFrom::Start(tail_start)).is_ok() {
            let mut reader = BufReader::new(file);
            let skip_ok = if tail_start > head_end {
                matches!(
                    crate::read_bounded_line(&mut reader, &mut buf, max_line_bytes),
                    Ok(Some(_))
                )
            } else {
                true
            };
            if skip_ok {
                while let Ok(Some((_, oversized))) =
                    crate::read_bounded_line(&mut reader, &mut buf, max_line_bytes)
                {
                    if oversized {
                        continue;
                    }
                    let line = String::from_utf8_lossy(&buf);
                    acc.feed_line(line.trim());
                }
            }
        }
    }

    acc.finish()
}

/// Codex CLI 上下文百分比 — 严格按 `codex-rs/tui/src/token_usage.rs` 算法.
///   - BASELINE_TOKENS = 12000 (系统 prompt 假设占用), 从分子分母都扣掉
///   - 边缘: window <= baseline 返回 None
///
/// 参考: <https://github.com/openai/codex> codex-rs/tui/src/token_usage.rs
fn compute_codex_context_used_pct(tokens: Option<u64>, window: Option<u64>) -> Option<f64> {
    const BASELINE_TOKENS: u64 = 12_000;
    let t = tokens?;
    let w = window?;
    if w <= BASELINE_TOKENS {
        return None;
    }
    let effective_window = w - BASELINE_TOKENS;
    let used = t.saturating_sub(BASELINE_TOKENS);
    let used_pct = (used as f64 / effective_window as f64) * 100.0;
    Some(used_pct.clamp(0.0, 100.0))
}

fn parse_iso(s: &str) -> Option<i64> {
    crate::claude::blocks::chrono_parse_iso(s)
}

/// 同步拉一次 Codex 当前活跃 snapshot.
pub fn read_once() -> Option<CodexSnapshot> {
    find_latest_rollout().and_then(|p| build_snapshot(&p))
}

/// 只读 rollout 文件头, 取 `session_meta.cwd`. session_meta 按协议是首行, 宽容到前 3 行.
/// 供 `read_for_cwd` 先做 cwd 匹配, 命中再 `build_snapshot` 全文解析 —— 否则每个候选
/// (最多 3 天内所有 rollout, 单个可到 16MB) 都被整读一遍.
fn rollout_cwd(path: &Path) -> Option<String> {
    let (file, _) = crate::open_regular_readonly(path, u64::MAX)?;
    let mut reader = BufReader::new(file);
    let mut buf = Vec::with_capacity(4096);
    for _ in 0..3 {
        match crate::read_bounded_line(&mut reader, &mut buf, crate::MAX_LINE_BYTES) {
            Ok(Some((_, false))) => {
                let line = String::from_utf8_lossy(&buf);
                let Ok(parsed) = serde_json::from_str::<CodexLine>(line.trim()) else {
                    continue;
                };
                if parsed.line_type == "session_meta" {
                    return serde_json::from_value::<SessionMeta>(parsed.payload)
                        .ok()
                        .map(|m| m.cwd);
                }
            }
            Ok(Some((_, true))) => continue,
            _ => break,
        }
    }
    None
}

use crate::cwds_match;
#[cfg(test)]
use crate::normalize_cwd_str;

/// 按 cwd 查 Codex session — 扫近 3 天 rollout, 找首行 session_meta.cwd 匹配的 mtime 最新.
pub fn read_for_cwd(cwd: &str) -> Option<CodexSnapshot> {
    let root = sessions_root()?;
    if !root.exists() {
        return None;
    }
    read_for_cwd_in(&root, cwd)
}

fn read_for_cwd_in(root: &Path, cwd: &str) -> Option<CodexSnapshot> {
    // 按 mtime 倒序遍历, 只读头部匹配 cwd, 命中的才全文解析
    recent_rollouts(root)
        .into_iter()
        .filter(|(p, _)| {
            rollout_cwd(p)
                .as_deref()
                .is_some_and(|c| cwds_match(c, cwd))
        })
        .find_map(|(p, _)| build_snapshot(&p))
}

/// 读取指定 `cwd` 匹配的 Codex 会话最新一轮纯净 assistant 回复。
/// 若传入 `after_marker`,仅统计携带该标记的用户消息之后的回复与 `task_complete` 完成态。
pub fn read_reply_for_cwd(cwd: &str, after_marker: Option<&str>) -> Option<crate::TranscriptReply> {
    let root = sessions_root()?;
    if !root.exists() {
        return None;
    }
    read_reply_for_cwd_in(&root, cwd, after_marker)
}

pub(crate) fn read_reply_for_cwd_in(
    root: &Path,
    cwd: &str,
    after_marker: Option<&str>,
) -> Option<crate::TranscriptReply> {
    let matching = recent_rollouts(root).into_iter().filter(|(p, _)| {
        rollout_cwd(p)
            .as_deref()
            .is_some_and(|c| cwds_match(c, cwd))
    });
    if after_marker.is_none() {
        return matching
            .take(8)
            .find_map(|(p, _)| parse_codex_reply(&p, None));
    }
    // 传入 after_marker 时(如 `--no-worktree` 同目录多 Codex 并发会话):
    // 优先命中实际包含该 marker 的会话,避免被同目录另一个更新的兄弟会话遮蔽;若暂未写入则回退最新匹配项。
    let mut fallback: Option<crate::TranscriptReply> = None;
    for (p, _) in matching.take(8) {
        if let Some(r) = parse_codex_reply(&p, after_marker) {
            if r.saw_marker {
                return Some(r);
            }
            if fallback.is_none() {
                fallback = Some(r);
            }
        }
    }
    fallback
}

fn extract_codex_item_text(payload: &serde_json::Value) -> Option<String> {
    if let Some(arr) = payload.get("content").and_then(|c| c.as_array()) {
        let mut parts = Vec::new();
        for item in arr {
            let kind = item.get("type").and_then(|t| t.as_str()).unwrap_or("");
            if matches!(kind, "output_text" | "text" | "input_text") {
                if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                    let trimmed = t.trim();
                    if !trimmed.is_empty() {
                        parts.push(trimmed.to_string());
                    }
                }
            }
        }
        if !parts.is_empty() {
            return Some(parts.join("\n\n"));
        }
    }
    payload
        .get("message")
        .or_else(|| payload.get("text"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn parse_codex_reply(path: &Path, after_marker: Option<&str>) -> Option<crate::TranscriptReply> {
    const MARKER_HEAD_SCAN_BYTES: u64 = 256 * 1024;
    let (mut file, len) = crate::open_regular_readonly(path, u64::MAX)?;
    let offset = if len <= ROLLOUT_MAX_BYTES {
        0
    } else {
        len.saturating_sub(ROLLOUT_TAIL_BYTES)
    };

    // 若单轮工具输出超过 2MB 导致首轮 user prompt 落在 tail 窗口之前,先扫头部 256KB 确认是否命中 marker。
    let mut pre_saw_marker = after_marker.is_none();
    if offset > 0 {
        if let Some(m) = after_marker.filter(|s| !s.is_empty()) {
            let mut head_consumed: u64 = 0;
            let head_cap = MARKER_HEAD_SCAN_BYTES.min(offset);
            let mut head_reader = BufReader::new(&mut file);
            let mut hbuf = Vec::with_capacity(8192);
            while head_consumed < head_cap {
                match crate::read_bounded_line(&mut head_reader, &mut hbuf, crate::MAX_LINE_BYTES) {
                    Ok(Some((consumed, oversized))) => {
                        head_consumed = head_consumed.saturating_add(consumed);
                        if oversized {
                            continue;
                        }
                        let line = String::from_utf8_lossy(&hbuf);
                        let trimmed = line.trim();
                        if !trimmed.starts_with('{') {
                            continue;
                        }
                        let hit = trimmed.contains(m);
                        if !hit
                            && !trimmed.contains("\"user_message\"")
                            && !trimmed.contains("\"user\"")
                        {
                            continue;
                        }
                        let Ok(parsed) = serde_json::from_str::<CodexLine>(trimmed) else {
                            continue;
                        };
                        let is_user_turn = (parsed.line_type == "event_msg"
                            && parsed.payload.get("type").and_then(|v| v.as_str())
                                == Some("user_message"))
                            || (parsed.line_type == "response_item"
                                && parsed.payload.get("role").and_then(|v| v.as_str())
                                    == Some("user"));
                        if is_user_turn {
                            pre_saw_marker = hit;
                        }
                    }
                    _ => break,
                }
            }
        }
    }

    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut reader = BufReader::new(file);
    let mut buf = Vec::with_capacity(8192);
    if offset > 0
        && crate::read_bounded_line(&mut reader, &mut buf, crate::MAX_LINE_BYTES)
            .ok()??
            .0
            == 0
    {
        return None;
    }

    let mut saw_marker = pre_saw_marker;
    let mut latest_text = String::new();
    let mut seq: u64 = 0;
    let mut last_complete: Option<(u64, Option<String>)> = None;
    let mut last_started_seq: Option<u64> = None;
    let mut saw_any = false;

    while let Ok(Some((_, oversized))) =
        crate::read_bounded_line(&mut reader, &mut buf, crate::MAX_LINE_BYTES)
    {
        if oversized {
            continue;
        }
        let line = String::from_utf8_lossy(&buf);
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            continue;
        }
        let marker_hit = after_marker.is_some_and(|m| !m.is_empty() && trimmed.contains(m));
        let Ok(parsed) = serde_json::from_str::<CodexLine>(trimmed) else {
            continue;
        };
        seq += 1;

        // 检查是否为用户输入事件(重置当前轮文本;若携带 marker 则解锁 saw_marker)
        let is_user_turn = (parsed.line_type == "event_msg"
            && parsed.payload.get("type").and_then(|v| v.as_str()) == Some("user_message"))
            || (parsed.line_type == "response_item"
                && parsed.payload.get("role").and_then(|v| v.as_str()) == Some("user"));
        if marker_hit && is_user_turn {
            saw_marker = true;
            latest_text.clear();
            last_complete = None;
            last_started_seq = Some(seq);
            saw_any = true;
            continue;
        }
        if is_user_turn && saw_marker {
            latest_text.clear();
            last_complete = None;
            last_started_seq = Some(seq);
            saw_any = true;
            continue;
        }
        if !saw_marker {
            continue;
        }

        match parsed.line_type.as_str() {
            "task_started" => {
                last_started_seq = Some(seq);
                saw_any = true;
            }
            "task_complete" => {
                if let Some(msg) = parsed
                    .payload
                    .get("last_agent_message")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    latest_text = msg.to_owned();
                }
                last_complete = Some((seq, parsed.timestamp));
                saw_any = true;
            }
            "event_msg" => {
                let sub = parsed.payload.get("type").and_then(|v| v.as_str());
                match sub {
                    Some("task_started") => {
                        last_started_seq = Some(seq);
                        saw_any = true;
                    }
                    Some("task_complete") => {
                        if let Some(msg) = parsed
                            .payload
                            .get("last_agent_message")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            latest_text = msg.to_owned();
                        }
                        last_complete = Some((seq, parsed.timestamp));
                        saw_any = true;
                    }
                    Some("agent_message") => {
                        if let Some(msg) = extract_codex_item_text(&parsed.payload) {
                            latest_text = msg;
                        }
                        saw_any = true;
                    }
                    _ => {}
                }
            }
            "response_item"
                if parsed.payload.get("role").and_then(|v| v.as_str()) == Some("assistant") =>
            {
                if let Some(msg) = extract_codex_item_text(&parsed.payload) {
                    latest_text = msg;
                }
                saw_any = true;
            }
            _ => {}
        }
    }

    if !saw_any && after_marker.is_none() {
        return None;
    }
    let turn_done = match (&last_complete, last_started_seq) {
        (Some((c_seq, _)), Some(s_seq)) => *c_seq > s_seq,
        (Some(_), None) => true,
        _ => false,
    };
    let turn_id = last_complete.and_then(|(_, ts)| ts);
    Some(crate::TranscriptReply {
        text: latest_text,
        turn_done,
        turn_id,
        saw_marker: if after_marker.is_some() {
            saw_marker
        } else {
            true
        },
    })
}

/// 选用无界 channel: 生产端速率受下方 200ms debounce 锁死在约 5 条/秒上界, 单条消息小,
/// 消费端 (IPC emit) 处理极快, 不会无界增长; 用有界 channel 反而会引入丢消息/阻塞.
pub fn spawn_watcher(tx: mpsc::UnboundedSender<Option<CodexSnapshot>>) {
    let _ = tx.send(read_once());

    let Some(root) = sessions_root() else { return };
    crate::spawn_dir_watcher(
        "codex session",
        root,
        RecursiveMode::Recursive,
        Duration::from_millis(200),
        tx,
        is_relevant,
        read_once,
    );
}

fn is_relevant(ev: &notify::Result<Event>) -> bool {
    let Ok(ev) = ev else { return true };
    if ev.need_rescan() {
        return true;
    }
    let has_jsonl = ev
        .paths
        .iter()
        .any(|p| p.extension().and_then(|e| e.to_str()) == Some("jsonl"));
    has_jsonl
        && matches!(
            ev.kind,
            EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore] // 诊断:跑真实最新 rollout 看 Rust 实际算的 task_completed(turn_done)
    fn debug_latest_rollout() {
        let p = find_latest_rollout().expect("no rollout");
        eprintln!("rollout: {}", p.display());
        let s = build_snapshot(&p).expect("build None");
        eprintln!(
            "DEBUG task_completed={} cwd={:?} turn_id={:?}",
            s.task_completed, s.cwd, s.last_turn_id
        );
    }

    #[test]
    fn parses_codex_rollout() {
        let dir = tempfile::tempdir().unwrap();
        let jsonl = r#"{"timestamp":"2026-05-27T20:21:51.000Z","type":"session_meta","payload":{"id":"abc-123","timestamp":"2026-05-27T20:21:51.000Z","cwd":"/Users/test","originator":"codex-tui","cli_version":"0.133.0","model_provider":"openai"}}
{"timestamp":"2026-05-27T20:22:00.000Z","type":"turn_context","payload":{"turn_id":"t1","cwd":"/Users/test","current_date":"2026-05-27","model":"gpt-5.5","effort":"xhigh"}}
{"timestamp":"2026-05-27T20:23:00.000Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":22337,"cached_input_tokens":6528,"output_tokens":144,"total_tokens":22481},"last_token_usage":{"input_tokens":22337,"output_tokens":144,"total_tokens":22481},"model_context_window":258400},"rate_limits":{"limit_id":"codex","primary":{"used_percent":32.0,"window_minutes":10080,"resets_at":1780144255},"secondary":null,"plan_type":"free"}}}
"#;
        let tmp = dir.path().join("rollout.jsonl");
        std::fs::write(&tmp, jsonl).unwrap();
        let snap = build_snapshot(&tmp).unwrap();
        assert_eq!(snap.session_id, "abc-123");
        assert_eq!(snap.cwd, "/Users/test");
        assert_eq!(snap.model.as_deref(), Some("gpt-5.5"));
        assert_eq!(snap.model_provider.as_deref(), Some("openai"));
        assert_eq!(snap.cli_version.as_deref(), Some("0.133.0"));
        // context_tokens 用 last_token_usage.total_tokens (跟 Codex CLI 对齐)
        assert_eq!(snap.context_tokens, Some(22481));
        assert_eq!(snap.context_window, Some(258400));
        // context_used_pct: (22481 - 12000) / (258400 - 12000) * 100 = 10481 / 246400 ≈ 4.25%
        let pct = snap.context_used_pct.unwrap();
        assert!((pct - 4.25).abs() < 0.05, "got {pct}");
        assert_eq!(snap.plan_type.as_deref(), Some("free"));
        let p = snap.primary_limit.as_ref().unwrap();
        assert_eq!(p.used_percent, 32.0);
        assert_eq!(p.window_minutes, Some(10080));
        assert_eq!(p.resets_at, Some(1780144255));
        assert!(snap.secondary_limit.is_none());
    }

    #[test]
    fn detects_task_complete() {
        let dir = tempfile::tempdir().unwrap();
        // codex 答完一轮 = event_msg 的 payload.type=task_complete(实测真实结构,非顶层 type)
        let jsonl = concat!(
            r#"{"timestamp":"2026-05-31T14:00:00.000Z","type":"session_meta","payload":{"id":"c1","timestamp":"2026-05-31T14:00:00.000Z","cwd":"/Users/test","cli_version":"0.140.0","model_provider":"openai"}}"#,
            "\n",
            r#"{"timestamp":"2026-05-31T14:02:30.000Z","type":"event_msg","payload":{"type":"task_complete","last_agent_message":"done"}}"#,
            "\n",
        );
        let tmp = dir.path().join("taskcomplete.jsonl");
        std::fs::write(&tmp, jsonl).unwrap();
        let snap = build_snapshot(&tmp).unwrap();
        assert!(
            snap.task_completed,
            "event_msg payload.type=task_complete 应置 task_completed=true"
        );
        assert_eq!(
            snap.last_turn_id.as_deref(),
            Some("2026-05-31T14:02:30.000Z")
        );
    }

    #[test]
    fn no_task_complete_is_false() {
        let dir = tempfile::tempdir().unwrap();
        let jsonl = concat!(
            r#"{"timestamp":"2026-05-31T14:00:00.000Z","type":"session_meta","payload":{"id":"c2","timestamp":"2026-05-31T14:00:00.000Z","cwd":"/y","cli_version":"0.140.0","model_provider":"openai"}}"#,
            "\n",
            r#"{"timestamp":"2026-05-31T14:01:00.000Z","type":"task_started","payload":{}}"#,
            "\n",
        );
        let tmp = dir.path().join("notask.jsonl");
        std::fs::write(&tmp, jsonl).unwrap();
        let snap = build_snapshot(&tmp).unwrap();
        assert!(!snap.task_completed);
        assert!(snap.last_turn_id.is_none());
    }

    /// M10b: 单调行号顺序判定 task_started / task_complete (含顶层 task_started 与不同时区/同毫秒)
    #[test]
    fn task_state_uses_monotonic_line_order_and_top_level_task_started() {
        let dir = tempfile::tempdir().unwrap();
        // 先 task_complete, 后顶层 task_started(即使时间戳相同) → 新一轮进行中, task_completed=false
        let jsonl = concat!(
            r#"{"timestamp":"2026-05-31T14:00:00.000Z","type":"session_meta","payload":{"id":"c3","cwd":"/y"}}"#,
            "\n",
            r#"{"timestamp":"2026-05-31T14:02:00.000Z","type":"task_complete","payload":{}}"#,
            "\n",
            r#"{"timestamp":"2026-05-31T14:02:00.000Z","type":"task_started","payload":{}}"#,
            "\n",
        );
        let tmp = dir.path().join("restarted.jsonl");
        std::fs::write(&tmp, jsonl).unwrap();
        let snap = build_snapshot(&tmp).unwrap();
        assert!(
            !snap.task_completed,
            "top-level task_started after task_complete must clear task_completed"
        );
    }

    /// read_for_cwd 只读候选文件头做 cwd 匹配, 不整读. 验证: 第一个(mtime 更新)文件首行
    /// session_meta.cwd 不匹配、但第 5 行藏着一条 cwd 匹配的 session_meta —— 若被全文解析,
    /// 后一条会覆盖 cwd 并被误选中(session_id=a); 只读头则跳过它, 选中第二个文件(b).
    #[test]
    fn read_for_cwd_matches_on_file_head_only() {
        let root_dir = tempfile::tempdir().unwrap();
        let root = root_dir.path();
        let day = root.join("2026").join("01").join("01");
        std::fs::create_dir_all(&day).unwrap();
        let older = day.join("rollout-b.jsonl");
        std::fs::write(
            &older,
            r#"{"timestamp":"2026-01-01T00:00:00.000Z","type":"session_meta","payload":{"id":"b","timestamp":"2026-01-01T00:00:00.000Z","cwd":"/target"}}
"#,
        )
        .unwrap();
        let newer = day.join("rollout-a.jsonl");
        std::fs::write(
            &newer,
            r#"{"timestamp":"2026-01-01T01:00:00.000Z","type":"session_meta","payload":{"id":"a","timestamp":"2026-01-01T01:00:00.000Z","cwd":"/other"}}
not json
not json
not json
{"timestamp":"2026-01-01T01:00:01.000Z","type":"session_meta","payload":{"id":"a","timestamp":"2026-01-01T01:00:01.000Z","cwd":"/target"}}
"#,
        )
        .unwrap();
        // 明确 mtime: a 比 b 新
        let base = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        // Windows 下 set_modified 需要写句柄, File::open 只读会 PermissionDenied
        let writable =
            |p: &std::path::Path| std::fs::OpenOptions::new().write(true).open(p).unwrap();
        writable(&older).set_modified(base).unwrap();
        writable(&newer)
            .set_modified(base + std::time::Duration::from_secs(10))
            .unwrap();
        assert_eq!(rollout_cwd(&newer).as_deref(), Some("/other"));
        let snap = read_for_cwd_in(root, "/target").expect("b should match");
        assert_eq!(snap.session_id, "b");
        // M10b: 尾部斜杠归一也能匹配
        let snap_trailing = read_for_cwd_in(root, "/target/").expect("trailing slash should match");
        assert_eq!(snap_trailing.session_id, "b");
        assert!(read_for_cwd_in(root, "/nowhere").is_none());
    }

    #[test]
    fn rate_limit_null_window_does_not_drop_token_count() {
        let dir = tempfile::tempdir().unwrap();
        // free 计划 / 新模型常出现 window_minutes/resets_at 为 null。
        // 必须容错: 否则整条 token_count 反序列化失败, 连 context_window 一起丢。
        let jsonl = concat!(
            r#"{"timestamp":"2026-05-27T20:21:51.000Z","type":"session_meta","payload":{"id":"s9","timestamp":"2026-05-27T20:21:51.000Z","cwd":"/x","cli_version":"0.140.0","model_provider":"openai"}}"#,
            "\n",
            r#"{"timestamp":"2026-05-27T20:22:00.000Z","type":"turn_context","payload":{"turn_id":"t1","cwd":"/x","current_date":"2026-05-27","model":"gpt-5.5"}}"#,
            "\n",
            r#"{"timestamp":"2026-05-27T20:23:00.000Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"output_tokens":10,"total_tokens":110},"last_token_usage":{"input_tokens":100,"output_tokens":10,"total_tokens":110},"model_context_window":258400},"rate_limits":{"limit_id":"codex","primary":{"used_percent":45.0,"window_minutes":null,"resets_at":null},"secondary":null,"plan_type":"free"}}}"#,
            "\n",
        );
        let tmp = dir.path().join("nullwin.jsonl");
        std::fs::write(&tmp, jsonl).unwrap();
        let snap = build_snapshot(&tmp).unwrap();
        // 关键: context_window 没被 null rate_limit 拖累
        assert_eq!(snap.context_window, Some(258400));
        let p = snap.primary_limit.as_ref().unwrap();
        assert_eq!(p.used_percent, 45.0);
        assert_eq!(p.window_minutes, None);
        assert_eq!(p.resets_at, None);
    }

    /// H8c: 超限 rollout 通过「头+尾」读取仍能拿到 session_meta + 最新 turn/task_complete,
    /// 且中间坏 UTF-8 行不会中止扫描。
    #[test]
    fn oversized_rollout_uses_head_plus_tail_and_survives_bad_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big-rollout.jsonl");
        let mut content = Vec::new();
        content.extend_from_slice(
            br#"{"timestamp":"2026-05-31T14:00:00.000Z","type":"session_meta","payload":{"id":"big-1","cwd":"/proj","cli_version":"0.140.0","model_provider":"openai"}}"#,
        );
        content.push(b'\n');
        // 中间灌入大量无关行 + 坏 UTF-8 行
        let filler = b"{\"timestamp\":\"2026-05-31T14:00:01.000Z\",\"type\":\"message\",\"payload\":{\"text\":\"padding-data-padding-data\"}}\n";
        for _ in 0..200 {
            content.extend_from_slice(filler);
        }
        content.extend_from_slice(b"{\"type\":\"message\",\"payload\":\"\xFF\xFE\"}\n");
        content.extend_from_slice(
            br#"{"timestamp":"2026-05-31T14:05:00.000Z","type":"turn_context","payload":{"model":"gpt-5.5","effort":"high"}}"#,
        );
        content.push(b'\n');
        content.extend_from_slice(
            br#"{"timestamp":"2026-05-31T14:06:00.000Z","type":"event_msg","payload":{"type":"task_complete"}}"#,
        );
        content.push(b'\n');
        std::fs::write(&path, &content).unwrap();

        // 用较小阈值触发头(1KB)+尾(1KB) 路径
        let snap = build_snapshot_with_limits(&path, 2048, 1024, 1024, crate::MAX_LINE_BYTES)
            .expect("head+tail should preserve oversized rollout");
        assert_eq!(snap.session_id, "big-1");
        assert_eq!(snap.cwd, "/proj");
        assert_eq!(snap.model.as_deref(), Some("gpt-5.5"));
        assert_eq!(snap.effort.as_deref(), Some("high"));
        assert!(snap.task_completed);
    }

    /// P1-20a: recent_rollouts 按 YYYY/MM/DD 日历日降序选目录(最多 14 天), 不受旧目录 mtime 干扰
    #[test]
    fn recent_rollouts_sorts_by_calendar_day_not_dir_mtime() {
        let root_dir = tempfile::tempdir().unwrap();
        let root = root_dir.path();
        // 先建最新日历日目录, 再建 4 个更老日历日目录(因此旧目录 mtime 更新)
        let newest_day = root.join("2026").join("06").join("15");
        std::fs::create_dir_all(&newest_day).unwrap();
        let newest_file = newest_day.join("rollout-latest.jsonl");
        std::fs::write(&newest_file, b"{}\n").unwrap();

        for d in ["01", "02", "03", "04"] {
            let old_day = root.join("2025").join("01").join(d);
            std::fs::create_dir_all(&old_day).unwrap();
            let f = old_day.join("rollout-old.jsonl");
            std::fs::write(&f, b"{}\n").unwrap();
            let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
            std::fs::OpenOptions::new()
                .write(true)
                .open(&f)
                .unwrap()
                .set_modified(old_time)
                .unwrap();
        }

        let found = recent_rollouts_in(root, 3);
        assert_eq!(
            found.first().map(|(p, _)| p.as_path()),
            Some(newest_file.as_path()),
            "latest calendar day rollout must be included regardless of directory mtime"
        );
    }

    /// P1-20b: head 含超长行时按实际消费字节推进 head_end, tail 从 max(len-tail, head_end) 起读且不丢首行
    #[test]
    fn oversized_head_line_advances_head_end_without_skipping_tail_first_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("huge-line.jsonl");
        let mut content = Vec::new();
        content.extend_from_slice(
            br#"{"timestamp":"2026-05-31T14:00:00.000Z","type":"session_meta","payload":{"id":"hl-1","cwd":"/proj"}}"#,
        );
        content.push(b'\n');
        // 超长行 (500 字节 > 测试 max_line_bytes=256), 消费后 head_end > head_bytes(200) 且落入 tail_bytes(1024) 内
        content.extend_from_slice(&vec![b'x'; 500]);
        content.push(b'\n');
        // 紧跟在超长行后的首行正是 turn_context(若 tail_start == head_end 错误跳首行, model 会丢失!)
        content.extend_from_slice(
            br#"{"timestamp":"2026-05-31T14:05:00.000Z","type":"turn_context","payload":{"model":"gpt-5.5","effort":"max"}}"#,
        );
        content.push(b'\n');
        std::fs::write(&path, &content).unwrap();

        let snap = build_snapshot_with_limits(&path, 400, 200, 1024, 256)
            .expect("should recover session_meta and exact post-oversized turn_context");
        assert_eq!(snap.session_id, "hl-1");
        assert_eq!(snap.model.as_deref(), Some("gpt-5.5"));
        assert_eq!(snap.effort.as_deref(), Some("max"));
    }

    /// P2-14: token_count 中 info=null / 缺 total_token_usage / 部分字段为 null 不丢弃或覆盖已有数据
    #[test]
    fn token_count_resilient_to_null_info_and_partial_rate_limits() {
        let dir = tempfile::tempdir().unwrap();
        let jsonl = concat!(
            r#"{"timestamp":"2026-05-27T20:00:00.000Z","type":"session_meta","payload":{"id":"res-1","cwd":"/x"}}"#,
            "\n",
            r#"{"timestamp":"2026-05-27T20:01:00.000Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":15000,"output_tokens":null,"total_tokens":15000},"model_context_window":200000},"rate_limits":{"primary":{"used_percent":20.0,"window_minutes":300,"resets_at":1780000000},"secondary":{"used_percent":10.0,"window_minutes":10080,"resets_at":1780500000},"plan_type":"pro"}}}"#,
            "\n",
            // 后续事件 info=null 且只带 primary (secondary/plan_type 为 null): 不得清空 context_window / secondary / plan_type
            r#"{"timestamp":"2026-05-27T20:02:00.000Z","type":"event_msg","payload":{"type":"token_count","info":null,"rate_limits":{"primary":{"used_percent":35.0,"window_minutes":300,"resets_at":1780000000},"secondary":null,"plan_type":null}}}"#,
            "\n",
        );
        let tmp = dir.path().join("resilient.jsonl");
        std::fs::write(&tmp, jsonl).unwrap();
        let snap = build_snapshot(&tmp).unwrap();
        assert_eq!(snap.context_tokens, Some(15000));
        assert_eq!(snap.context_window, Some(200000));
        assert_eq!(snap.primary_limit.as_ref().unwrap().used_percent, 35.0);
        assert_eq!(snap.secondary_limit.as_ref().unwrap().used_percent, 10.0);
        assert_eq!(snap.plan_type.as_deref(), Some("pro"));
    }

    #[test]
    fn normalize_cwd_strips_extended_prefixes_and_cwds_match_rejects_unc() {
        #[cfg(windows)]
        {
            assert_eq!(
                normalize_cwd_str(r"\\?\C:\Users\Alice\proj\"),
                r"c:\users\alice\proj"
            );
            assert_eq!(
                normalize_cwd_str(r"\\?\UNC\Server\Share\proj\"),
                r"\\server\share\proj"
            );
        }
        #[cfg(not(windows))]
        {
            assert_eq!(
                normalize_cwd_str(r"\\?\C:\Users\Alice\proj\"),
                r"C:\Users\Alice\proj"
            );
            assert_eq!(
                normalize_cwd_str(r"\\?\UNC\Server\Share\proj\"),
                r"\\Server\Share\proj"
            );
        }
        assert!(cwds_match(
            r"\\?\C:\Users\Alice\proj",
            r"C:\Users\Alice\proj\"
        ));
        assert!(!cwds_match(r"\\server\share\a", r"\\server\share\b"));
        assert!(!cwds_match(
            r"\\?\UNC\server\share\a",
            r"C:\Users\Alice\proj"
        ));
        assert!(!cwds_match(r"\\.\PhysicalDrive0", r"C:\Users\Alice\proj"));

        // Unix 上对真实目录构造 `//<path>` 双斜杠 UNC 形态, 验证不会回退 canonicalize 误匹配
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().unwrap();
            let real = dir.path().to_str().unwrap();
            let unc_like = format!("/{real}");
            assert!(unc_like.starts_with("//"));
            assert!(!cwds_match(&unc_like, real));
        }
    }

    #[test]
    fn read_reply_for_cwd_extracts_codex_reply_and_respects_after_marker() {
        let root = tempfile::tempdir().unwrap();
        let day = root.path().join("2026").join("12").join("31");
        std::fs::create_dir_all(&day).unwrap();
        let jsonl = concat!(
            r#"{"timestamp":"2026-12-31T10:00:00Z","type":"session_meta","payload":{"id":"cx-1","cwd":"/Users/demo/backend"}}"#,
            "\n",
            r#"{"timestamp":"2026-12-31T10:01:00Z","type":"event_msg","payload":{"type":"user_message","message":"initial task"}}"#,
            "\n",
            r#"{"timestamp":"2026-12-31T10:01:10Z","type":"event_msg","payload":{"type":"task_complete","last_agent_message":"initial done"}}"#,
            "\n",
            r#"{"timestamp":"2026-12-31T10:02:00Z","type":"event_msg","payload":{"type":"user_message","message":"[From VibeTerm task \"frontend\" [vt#99aa]]: why 422?"}}"#,
            "\n",
            r#"{"timestamp":"2026-12-31T10:02:01Z","type":"event_msg","payload":{"type":"task_started"}}"#,
            "\n",
            r#"{"timestamp":"2026-12-31T10:02:09Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Pass `currency: \"USD\"` in request body."}]}}"#,
            "\n",
            r#"{"timestamp":"2026-12-31T10:02:10Z","type":"event_msg","payload":{"type":"task_complete"}}"#,
            "\n",
        );
        std::fs::write(day.join("rollout-1.jsonl"), jsonl).unwrap();

        let miss = read_reply_for_cwd_in(root.path(), "/Users/demo/backend", Some("vt#missing"))
            .expect("should return reply state");
        assert!(!miss.saw_marker);
        assert!(!miss.turn_done);

        let hit = read_reply_for_cwd_in(root.path(), "/Users/demo/backend", Some("vt#99aa"))
            .expect("should find vt#99aa");
        assert!(hit.saw_marker);
        assert!(hit.turn_done);
        assert_eq!(hit.text, "Pass `currency: \"USD\"` in request body.");
    }
}
