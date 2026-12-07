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

use notify::{Event, EventKind, RecursiveMode, Watcher};
use serde::Deserialize;
use tokio::sync::mpsc;

use crate::{CodexSnapshot, RateLimit};

/// 单个 rollout 全量读取上限 (16MB); 超限时改用「头部 64KB + 尾部 2MB」策略而非整单丢弃。
const ROLLOUT_MAX_BYTES: u64 = 16 * 1024 * 1024;
const ROLLOUT_HEAD_BYTES: u64 = 64 * 1024;
const ROLLOUT_TAIL_BYTES: u64 = 2 * 1024 * 1024;

pub fn sessions_root() -> Option<PathBuf> {
    Some(dirs::home_dir()?.join(".codex").join("sessions"))
}

/// 扫近 3 天目录下所有常规 rollout-*.jsonl(跳过 symlink), 按 mtime 倒序返回 (path, mtime_ms).
/// 不全盘扫 (深目录开销), 只看 mtime 最新的 3 个 DD 目录.
fn recent_rollouts(root: &Path) -> Vec<(PathBuf, i64)> {
    fn mtime_ms(e: &std::fs::DirEntry) -> i64 {
        e.metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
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
    // 进入 YYYY 目录 -> MM 目录 -> DD 目录 -> rollout.jsonl
    let mut day_dirs: Vec<(PathBuf, i64)> = Vec::new();
    for y in subdirs(root) {
        for m in subdirs(&y.path()) {
            for d in subdirs(&m.path()) {
                day_dirs.push((d.path(), mtime_ms(&d)));
            }
        }
    }
    day_dirs.sort_by_key(|e| std::cmp::Reverse(e.1));
    day_dirs.truncate(3);

    let mut candidates: Vec<(PathBuf, i64)> = Vec::new();
    for (dir, _) in day_dirs {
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
    info: TokenCountInfo,
    rate_limits: Option<RateLimits>,
}

#[derive(Debug, Deserialize)]
struct TokenCountInfo {
    /// 累积值 — 整个 session 所有 turn 加起来的 token (大、随时间单调增长).
    /// 不是 context 占用, 长 session 里能涨到几百 M tokens.
    #[allow(dead_code)]
    total_token_usage: TurnTokens,
    /// 上一个 turn 的 token 用量 — `input_tokens` 是发给模型的上下文大小,
    /// 这才是真正的 "当前 context 窗口占用". output_tokens 是模型回复, 进入下次 context.
    last_token_usage: TurnTokens,
    model_context_window: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct TurnTokens {
    input_tokens: u64,
    #[serde(default)]
    #[allow(dead_code)]
    cached_input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    /// 整个 turn 的 token 总量 (input + output + reasoning). Codex CLI 把它作为
    /// "tokens_in_context_window", 所以 ctx 占用应该用这个值, 不是 input_tokens.
    #[serde(default)]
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
                    self.context_tokens = Some(tc.info.last_token_usage.total_tokens);
                    self.context_window = tc.info.model_context_window;
                    if let Some(ts) = ts_ms {
                        let turn = tc.info.last_token_usage.input_tokens
                            + tc.info.last_token_usage.output_tokens;
                        self.token_events.push((ts, turn));
                    }
                    if let Some(rl) = tc.rate_limits {
                        self.primary = rl.primary;
                        self.secondary = rl.secondary;
                        self.plan_type = rl.plan_type;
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

        // burn rate: 最近 N=10 条 token_count 事件的 turn_tokens / 跨度分钟
        let n = self.token_events.len().min(10);
        let slice = &self.token_events[self.token_events.len() - n..];
        let (tokens_per_min_recent, burn_level) = if n >= 2 {
            let first_ts = slice.first().map(|(t, _)| *t).unwrap_or(0);
            let last_ts = slice.last().map(|(t, _)| *t).unwrap_or(0);
            let span_min = ((last_ts - first_ts).max(1) as f64) / 60_000.0;
            let sum: u64 = slice.iter().map(|(_, t)| t).sum();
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
        } else {
            (0.0, "normal".to_string())
        };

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
    )
}

fn build_snapshot_with_limits(
    path: &Path,
    max_full_bytes: u64,
    head_bytes: u64,
    tail_bytes: u64,
) -> Option<CodexSnapshot> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let len = meta.len();
    let mut file = std::fs::File::open(path).ok()?;
    let mut acc = RolloutAccum::default();
    let mut buf = Vec::with_capacity(8192);

    if len <= max_full_bytes {
        let mut reader = BufReader::new(file);
        while let Ok(Some(oversized)) =
            crate::read_bounded_line(&mut reader, &mut buf, crate::MAX_LINE_BYTES)
        {
            if oversized {
                continue;
            }
            let line = String::from_utf8_lossy(&buf);
            acc.feed_line(line.trim());
        }
    } else {
        // 1) Head: 前 head_bytes 取 session_meta(及早期 turn_context)
        {
            let mut reader = BufReader::new(&mut file);
            let mut bytes_read: u64 = 0;
            while bytes_read < head_bytes {
                match crate::read_bounded_line(&mut reader, &mut buf, crate::MAX_LINE_BYTES) {
                    Ok(Some(oversized)) => {
                        bytes_read = bytes_read.saturating_add(buf.len() as u64);
                        if !oversized {
                            let line = String::from_utf8_lossy(&buf);
                            acc.feed_line(line.trim());
                        }
                    }
                    _ => break,
                }
            }
        }
        // 2) Tail: 末尾 tail_bytes 取最新 turn_context / token_count / task_complete
        let seek_back = tail_bytes.min(len) as i64;
        if file.seek(SeekFrom::End(-seek_back)).is_ok() {
            let mut reader = BufReader::new(file);
            // 丢弃 seek 后的首行残片
            if matches!(
                crate::read_bounded_line(&mut reader, &mut buf, crate::MAX_LINE_BYTES),
                Ok(Some(_))
            ) {
                while let Ok(Some(oversized)) =
                    crate::read_bounded_line(&mut reader, &mut buf, crate::MAX_LINE_BYTES)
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
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let mut reader = BufReader::new(std::fs::File::open(path).ok()?);
    let mut buf = Vec::with_capacity(4096);
    for _ in 0..3 {
        match crate::read_bounded_line(&mut reader, &mut buf, crate::MAX_LINE_BYTES) {
            Ok(Some(false)) => {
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
            Ok(Some(true)) => continue,
            _ => break,
        }
    }
    None
}

fn normalize_cwd_str(p: &str) -> String {
    let mut s = p.trim();
    while s.len() > 1 && (s.ends_with('/') || s.ends_with('\\')) {
        if s.len() == 3 && s.as_bytes()[1] == b':' {
            break;
        }
        s = &s[..s.len() - 1];
    }
    #[cfg(windows)]
    {
        s.replace('/', "\\").to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        s.to_string()
    }
}

fn cwds_match(a: &str, b: &str) -> bool {
    let na = normalize_cwd_str(a);
    let nb = normalize_cwd_str(b);
    if na.is_empty() || nb.is_empty() {
        return false;
    }
    if na == nb {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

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

/// 选用无界 channel: 生产端速率受下方 200ms debounce 锁死在约 5 条/秒上界, 单条消息小,
/// 消费端 (IPC emit) 处理极快, 不会无界增长; 用有界 channel 反而会引入丢消息/阻塞.
pub fn spawn_watcher(tx: mpsc::UnboundedSender<Option<CodexSnapshot>>) {
    let _ = tx.send(read_once());

    let Some(root) = sessions_root() else { return };
    std::thread::spawn(move || {
        let existed = root.is_dir();
        if !crate::wait_for_dir(&root, &tx) {
            return;
        }
        let (n_tx, n_rx) = std::sync::mpsc::channel::<notify::Result<Event>>();
        let mut watcher = match notify::recommended_watcher(n_tx) {
            Ok(w) => w,
            Err(e) => {
                tracing::warn!("codex session: watcher init failed: {e}");
                return;
            }
        };
        if let Err(e) = watcher.watch(&root, RecursiveMode::Recursive) {
            tracing::warn!("codex session: watch failed: {e}");
            return;
        }
        tracing::info!("codex session: watching {}", root.display());
        if !existed && tx.send(read_once()).is_err() {
            return;
        }

        loop {
            let first = match n_rx.recv() {
                Ok(r) => r,
                Err(_) => return,
            };
            if !is_relevant(&first) {
                continue;
            }
            let deadline = std::time::Instant::now() + Duration::from_millis(200);
            while let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) {
                if n_rx.recv_timeout(remaining).is_err() {
                    break;
                }
            }
            let snapshot = read_once();
            if tx.send(snapshot).is_err() {
                return;
            }
        }
    });
}

fn is_relevant(ev: &notify::Result<Event>) -> bool {
    let Ok(ev) = ev else { return false };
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
        let snap = build_snapshot_with_limits(&path, 2048, 1024, 1024)
            .expect("head+tail should preserve oversized rollout");
        assert_eq!(snap.session_id, "big-1");
        assert_eq!(snap.cwd, "/proj");
        assert_eq!(snap.model.as_deref(), Some("gpt-5.5"));
        assert_eq!(snap.effort.as_deref(), Some("high"));
        assert!(snap.task_completed);
    }
}
