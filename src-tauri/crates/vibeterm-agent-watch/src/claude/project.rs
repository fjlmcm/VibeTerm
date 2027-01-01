//! Claude project transcript 监听 — `~/.claude/projects/<sanitize(cwd)>/<sid>.jsonl`.
//!
//! 解析最后一条 `type=assistant` 消息, 拿到:
//!   - model (顶层 `.model` 或 `.message.model`)
//!   - context_tokens = input_tokens + cache_creation_input_tokens + cache_read_input_tokens
//!     (不含 output_tokens — 这是上下文窗口占用算法, 参考 ccusage commands/mod.rs:572-611)
//!
//! 设计:
//!   - 全局监听 `~/.claude/projects/` (RecursiveMode::Recursive)
//!   - 任何 jsonl 写入 → debounce 200ms → 找全局 mtime 最新的 jsonl
//!   - 该 jsonl 是"当前活跃 session", 解析后 emit ClaudeSession
//!
//! v4 会改成"按 cwd 过滤", 当前 v2 全局取最新.

use std::io::{BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use notify::{Event, EventKind, RecursiveMode};
use serde::Deserialize;
use tokio::sync::mpsc;

use crate::{deserialize_null_default, ClaudeSession};

const PROJECTS_SUBDIR: &str = "projects";

/// 单个 jsonl 文件大小软上限 — 完成检测跳过超大文件; parse_last_assistant 对大文件只扫尾部。
pub(crate) const JSONL_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// 超过此阈值(2MB)的文件在 `parse_last_assistant` 中从文件尾向前 seek, 避免 200ms/3s 高频重扫全文件。
const TAIL_THRESHOLD_BYTES: u64 = 2 * 1024 * 1024;
/// 首次尾部扫描窗口(2MB); 若末 2MB 不含 assistant 行则扩大至 `TAIL_BYTES`(8MB)。
const TAIL_WINDOW_BYTES: u64 = 2 * 1024 * 1024;
/// 扩大尾部扫描窗口(8MB) —— 覆盖长工具输出后最近的 assistant 行。
const TAIL_BYTES: u64 = 8 * 1024 * 1024;

pub fn projects_root() -> Option<PathBuf> {
    if let Some(custom) = crate::validated_env_dir("CLAUDE_CONFIG_DIR") {
        return Some(custom.join(PROJECTS_SUBDIR));
    }
    Some(dirs::home_dir()?.join(".claude").join(PROJECTS_SUBDIR))
}

/// 把 cwd 编码为 project dir 名,须与 Claude Code 完全一致:**每个非 ASCII 字母数字字符
/// (`/` `.` `_`、空格、CJK 等)都逐字符替换为 `-`**,大小写保留,连续分隔符不合并。
/// 编码前剥离 Windows `\\?\` / `\\?\UNC\` 扩展路径前缀及尾部路径分隔符(`/` 或 `\`, 保留根目录 `/` 及 Windows 盘符根如 `C:\`)。
/// 例:`/Users/demo/dev/VibeTerm/` → `-Users-demo-dev-VibeTerm`;`/x/jj_upload` → `-x-jj-upload`;
/// `/x/.claude` → `-x--claude`;`/Users/u/短剧多agent` → `-Users-u----agent`(`短剧多`→`---`)。
pub fn cwd_to_project_dir(cwd: &str) -> String {
    let owned: String;
    let mut s = if let Some(unc) = cwd.strip_prefix(r"\\?\UNC\") {
        owned = format!(r"\\{unc}");
        owned.as_str()
    } else if let Some(rest) = cwd.strip_prefix(r"\\?\") {
        rest
    } else {
        cwd
    };
    while s.len() > 1 && (s.ends_with('/') || s.ends_with('\\')) {
        if s.len() == 3 && s.as_bytes()[1] == b':' {
            break;
        }
        s = &s[..s.len() - 1];
    }
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// 找一个目录下 mtime 最新的常规 *.jsonl(跳过 symlink), 返回路径 + mtime_ms.
pub(crate) fn latest_jsonl_in(dir: &Path) -> Option<(PathBuf, i64)> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut best: Option<(PathBuf, i64)> = None;
    for ent in entries.flatten() {
        if !ent.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let p = ent.path();
        if p.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let Ok(m) = ent.metadata() else { continue };
        let mtime = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        match &best {
            Some((_, bm)) if *bm >= mtime => {}
            _ => best = Some((p, mtime)),
        }
    }
    best
}

/// 取目录下 mtime 最新、且大小 ≤ `max_bytes` 的前 `limit` 个常规 jsonl(按 mtime 降序,跳过 symlink)。
pub(crate) fn recent_jsonls_under(dir: &Path, max_bytes: u64, limit: usize) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut items: Vec<(PathBuf, i64)> = Vec::new();
    for ent in entries.flatten() {
        if !ent.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let p = ent.path();
        if p.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let Ok(m) = ent.metadata() else { continue };
        if m.len() > max_bytes {
            continue;
        }
        let mtime = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        items.push((p, mtime));
    }
    items.sort_by_key(|(_, m)| std::cmp::Reverse(*m));
    items.into_iter().take(limit).map(|(p, _)| p).collect()
}

/// 取目录下 mtime 最新、且大小 ≤ `max_bytes` 的常规 jsonl(跳过 symlink, 完成检测专用)。
pub(crate) fn newest_jsonl_under(dir: &Path, max_bytes: u64) -> Option<PathBuf> {
    recent_jsonls_under(dir, max_bytes, 1).into_iter().next()
}

/// 全局扫所有 project dir(跳过 symlink), 找 mtime 最新的 jsonl. 返回 (path, project_dir_name, mtime).
fn find_active_session_file() -> Option<(PathBuf, String, i64)> {
    let root = projects_root()?;
    let entries = std::fs::read_dir(&root).ok()?;
    let mut best: Option<(PathBuf, String, i64)> = None;
    for ent in entries.flatten() {
        if !ent.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let p = ent.path();
        let name = p.file_name()?.to_string_lossy().into_owned();
        let Some((jsonl, mtime)) = latest_jsonl_in(&p) else {
            continue;
        };
        match &best {
            Some((_, _, bm)) if *bm >= mtime => {}
            _ => best = Some((jsonl, name, mtime)),
        }
    }
    best
}

// --- JSONL 解析 ---

#[derive(Debug, Deserialize)]
struct AssistantLine<'a> {
    #[serde(rename = "type")]
    line_type: Option<&'a str>,
    // 新格式: 顶层 model + usage
    model: Option<String>,
    usage: Option<UsageBlock>,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
    // 顶层真实 cwd(无损路径, 优于从 project dir 名反推)
    cwd: Option<String>,
    // 旧格式: 嵌套在 message.{model, usage}
    message: Option<Message>,
    // 顶层 timestamp (ISO8601) — prompt-cache TTL 算法用
    timestamp: Option<&'a str>,
    // 顶层 uuid — 完成检测去重标识
    uuid: Option<&'a str>,
    // 顶层 stop_reason(部分格式); 主要在 message.stop_reason
    stop_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Message {
    model: Option<String>,
    usage: Option<UsageBlock>,
    // 一轮结束标志: "end_turn" = 答完, "tool_use" = 中间步骤
    stop_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct UsageBlock {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    input_tokens: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    cache_creation_input_tokens: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    cache_read_input_tokens: u64,
    /// Anthropic prompt cache 细分 — 5m / 1h 两种 TTL.
    /// 每条 assistant 行只填该 turn 新写入 cache 的 token 数 (cache_creation_input_tokens 总和).
    /// 后续 turn 命中已有 cache (read) 时这俩都是 0, 但 cache_read_input_tokens 才会涨.
    #[serde(default)]
    cache_creation: Option<CacheCreationDetail>,
}

#[derive(Debug, Deserialize, Default)]
struct CacheCreationDetail {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    ephemeral_5m_input_tokens: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    ephemeral_1h_input_tokens: u64,
}

const FIVE_MIN_MS: i64 = 5 * 60 * 1000;
const ONE_HOUR_MS: i64 = 60 * 60 * 1000;

/// 流式扫 jsonl 找最后一条 type=assistant, 解析 context_tokens + model + session_id +
/// prompt-cache TTL 到期时刻.
/// 大文件(> 2MB)使用已打开 fd 的 len 做安全尾部 seek, 避免 200ms/3s 高频重扫 64MB 全文件;
/// 若尾部 2MB 未命中 assistant 行则扩大至 8MB(或并发收缩时回退文件头重扫)。
fn parse_last_assistant(path: &Path) -> Option<ParsedSession> {
    let (mut file, len) = crate::open_regular_readonly(path, u64::MAX)?;
    if len <= TAIL_THRESHOLD_BYTES {
        return scan_last_assistant(&mut file, SeekFrom::Start(0), false);
    }
    let first_offset = len.saturating_sub(TAIL_WINDOW_BYTES);
    if let Some(parsed) =
        scan_last_assistant(&mut file, SeekFrom::Start(first_offset), first_offset > 0)
    {
        return Some(parsed);
    }
    // 末 2MB 全是 tool_result/attachment 等非 assistant 行 → 扩大窗口到 8MB 或整文件
    let second_offset = len.saturating_sub(TAIL_BYTES);
    scan_last_assistant(&mut file, SeekFrom::Start(second_offset), second_offset > 0)
}

fn scan_last_assistant(
    file: &mut std::fs::File,
    start: SeekFrom,
    skip_partial_first: bool,
) -> Option<ParsedSession> {
    let mut skip_partial = match file.seek(start) {
        Ok(_) => skip_partial_first,
        Err(_) => {
            file.seek(SeekFrom::Start(0)).ok()?;
            false
        }
    };
    let mut reader = BufReader::new(file);
    let mut buf = Vec::with_capacity(8192);
    if skip_partial {
        // seek 后首行多半是半行, 丢弃; 若并发截断导致 seek 越过 EOF, 回退到文件头重扫
        match crate::read_bounded_line(&mut reader, &mut buf, crate::MAX_LINE_BYTES) {
            Ok(Some(_)) => {}
            Ok(None) => {
                reader.get_mut().seek(SeekFrom::Start(0)).ok()?;
                reader = BufReader::new(reader.into_inner());
                skip_partial = false;
            }
            Err(_) => return None,
        }
    }
    let _ = skip_partial;
    let mut last: Option<ParsedSession> = None;
    let mut last_cwd: Option<String> = None;
    // 跟踪最后一条写入 5m/1h cache 的 timestamp — TTL 从该时刻起算.
    let mut last_5m_write_ms: Option<i64> = None;
    let mut last_1h_write_ms: Option<i64> = None;
    // 跟踪最后一条 hook 回传 (attachment) 携带的 reasoning effort 等级.
    let mut last_effort: Option<String> = None;
    // 跟踪最近一次 /effort 命令选定的会话级 effort 模式(含 "ultracode"/"max"). 这是
    // 拿到 ultracode 的唯一途径: ultracode 底层 effort=xhigh, attachment 区分不出.
    let mut last_effort_command: Option<String> = None;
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
        // attachment(async_hook_response) 行带 Claude hook 回传的 effort 等级,
        // 不是 assistant 行, 单独抽取后跳过 (晚出现的覆盖早的 → 最终拿最新).
        if trimmed.contains("\"attachment\"") && !trimmed.contains("\"assistant\"") {
            if let Some(level) = extract_effort_level(trimmed) {
                last_effort = Some(level);
            }
            continue;
        }
        // /effort 命令回显(user 事件) → 用户选定的会话级 effort 模式. "this session only"
        // 的选择持续整个会话, 故最近一次即当前模式. 唯一能拿到 ultracode 的途径.
        if trimmed.contains("\"user\"") && trimmed.contains("Set effort level to") {
            if let Some(level) = extract_effort_command(trimmed) {
                last_effort_command = Some(level);
            }
            continue;
        }
        // 空白无关的快速预检(后续由 serde_json 校验 parsed.line_type == Some("assistant"))
        if !trimmed.contains("\"assistant\"") {
            continue;
        }
        let parsed: AssistantLine = match serde_json::from_str(trimmed) {
            Ok(p) => p,
            Err(_) => continue,
        };
        if parsed.line_type != Some("assistant") {
            continue;
        }
        if let Some(c) = parsed.cwd.filter(|s| !s.is_empty()) {
            last_cwd = Some(c);
        }
        let model = parsed
            .model
            .or_else(|| parsed.message.as_ref().and_then(|m| m.model.clone()));
        // 完成检测:stop_reason(顶层优先, 否则 message 内)+ uuid(去重)。须在 move message 前取。
        let stop_reason = parsed
            .stop_reason
            .clone()
            .or_else(|| parsed.message.as_ref().and_then(|m| m.stop_reason.clone()));
        let turn_id = parsed.uuid.map(|s| s.to_string());
        let ts_ms = parsed.timestamp.and_then(super::blocks::chrono_parse_iso);
        let usage = parsed
            .usage
            .or_else(|| parsed.message.and_then(|m| m.usage));
        let Some(usage) = usage else {
            continue;
        };
        // 更新 cache TTL 起点 — 仅当本 turn 写入新 cache (ephemeral_*_input_tokens > 0)
        if let (Some(ts), Some(cc)) = (ts_ms, &usage.cache_creation) {
            if cc.ephemeral_5m_input_tokens > 0 {
                last_5m_write_ms = Some(ts);
            }
            if cc.ephemeral_1h_input_tokens > 0 {
                last_1h_write_ms = Some(ts);
            }
        }
        let ctx = usage
            .input_tokens
            .saturating_add(usage.cache_creation_input_tokens)
            .saturating_add(usage.cache_read_input_tokens);
        last = Some(ParsedSession {
            model,
            context_tokens: ctx,
            session_id: parsed.session_id,
            cwd: last_cwd.clone(),
            cache_5m_until_ms: None,
            cache_1h_until_ms: None,
            effort: None,
            stop_reason,
            turn_id,
        });
    }
    // 最后填 TTL 到期时刻 — 仅在 last 存在时填
    if let Some(ref mut p) = last {
        p.cache_5m_until_ms = last_5m_write_ms.map(|t| t + FIVE_MIN_MS);
        p.cache_1h_until_ms = last_1h_write_ms.map(|t| t + ONE_HOUR_MS);
        // /effort 命令选定的模式优先(含 ultracode), 回退 attachment 的 effort.level.
        p.effort = last_effort_command.or(last_effort);
        if p.cwd.is_none() {
            p.cwd = last_cwd;
        }
    }
    last
}

struct ParsedSession {
    model: Option<String>,
    context_tokens: u64,
    session_id: Option<String>,
    cwd: Option<String>,
    cache_5m_until_ms: Option<i64>,
    cache_1h_until_ms: Option<i64>,
    effort: Option<String>,
    stop_reason: Option<String>,
    turn_id: Option<String>,
}

/// 从一行 transcript 里抠出 `"effort": { "level": "<x>" }` 的 level 值(空白无关)。
fn extract_effort_level(line: &str) -> Option<String> {
    let mut from = 0;
    while let Some(rel) = line[from..].find("\"effort\"") {
        let mut rest = line[from + rel + "\"effort\"".len()..].trim_start();
        if let Some(after_colon) = rest.strip_prefix(':') {
            rest = after_colon.trim_start();
            if let Some(after_brace) = rest.strip_prefix('{') {
                if let Some(lvl_rel) = after_brace.find("\"level\"") {
                    let after_lvl = after_brace[lvl_rel + "\"level\"".len()..].trim_start();
                    if let Some(after_c2) = after_lvl.strip_prefix(':') {
                        let after_c2 = after_c2.trim_start();
                        if let Some(after_quote) = after_c2.strip_prefix('"') {
                            let end = after_quote.find('"')?;
                            let level = &after_quote[..end];
                            if !level.is_empty() {
                                return Some(level.to_string());
                            }
                        }
                    }
                }
            }
        }
        from += rel + "\"effort\"".len();
    }
    None
}

/// 从 `/effort` 命令的回显行抠出用户选定的 effort 模式(low/medium/high/xhigh/max/ultracode).
/// 仅认 `local-command-stdout` 之后的 `Set effort level to <level>`, 避免误吃讨论文本.
/// 这是拿到 "ultracode" 的唯一途径 —— ultracode 底层 effort=xhigh, attachment 的
/// effort.level 区分不出, 只有用户的 /effort 选择本身带字面 ultracode.
fn extract_effort_command(line: &str) -> Option<String> {
    let stdout_at = line.find("local-command-stdout")?;
    const KEY: &str = "Set effort level to ";
    let start = line[stdout_at..].find(KEY)? + stdout_at + KEY.len();
    let rest = &line[start..];
    let end = rest
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(rest.len());
    let level = &rest[..end];
    if level.is_empty() {
        None
    } else {
        Some(level.to_string())
    }
}

/// 模型 → 默认上下文窗口. 按版本号规则判定(`models::context_window_of`:4.6+ / fable /
/// mythos 为 1M,其余 200k),新型号自动落入正确一侧,取代旧版手维护前缀表和后来的
/// LiteLLM 快照 —— 前者每出新模型漏一次(opus-4-8、fable-5 都虚高过 5 倍 ctx%),
/// 后者给的是 API 上限而非默认值(sonnet-4-5 被标 1M,反向低 5 倍).
/// 优先级:
///   1. model id 带显式 `[1m]` 后缀 → 1,000,000 (Claude Code 明确处于 1M 模式)
///   2. 规则命中 → 取规则窗口; 但实测 ctx 已超出 → 1M (物理推断优先)
///   3. 数据缺失: 观测 ctx > 200,000 → 1M, 否则缺省 200k
pub fn context_window_for(model: &str, observed_ctx: u64) -> u64 {
    if model.trim().to_ascii_lowercase().ends_with("[1m]") {
        return 1_000_000;
    }
    match crate::claude::models::context_window_of(model) {
        Some(w) if observed_ctx <= w => w,
        Some(_) => 1_000_000,
        None if observed_ctx > 200_000 => 1_000_000,
        None => 200_000,
    }
}

/// 解析 project dir 名 (`-Users-demo-dev-VibeTerm` 或 `C--Users-Alice`) → 原 cwd
/// (`/Users/demo/dev/VibeTerm` 或 `C:/Users/Alice`).
/// 简单恢复 (`-` → `/`); 注意路径里如果原本含 `-` 字符会被破坏, 接受不完美.
pub fn project_dir_to_cwd(dir_name: &str) -> String {
    let b = dir_name.as_bytes();
    if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b'-' && b[2] == b'-' {
        let drive = b[0] as char;
        let rest = dir_name[3..].replace('-', "/");
        return format!("{drive}:/{rest}");
    }
    dir_name.replace('-', "/")
}

/// 由 latest jsonl 组装出 ClaudeSession; 文件不可读或没 assistant 行 → None.
/// `cwd_hint`: 已知真 cwd 时传入 (调用方持有), 作为 project_path(比从目录名反推更准).
fn build_snapshot(path: &Path, project_dir: &str, cwd_hint: Option<&str>) -> Option<ClaudeSession> {
    let parsed = parse_last_assistant(path)?;
    let session_id = parsed.session_id.unwrap_or_else(|| {
        path.file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    });
    let project_path = cwd_hint
        .map(|s| s.to_string())
        .or(parsed.cwd)
        .unwrap_or_else(|| project_dir_to_cwd(project_dir));
    let context_window = parsed
        .model
        .as_deref()
        .map(|m| context_window_for(m, parsed.context_tokens))
        .unwrap_or_else(|| {
            if parsed.context_tokens > 200_000 {
                1_000_000
            } else {
                200_000
            }
        });
    Some(ClaudeSession {
        session_id,
        project_path,
        model: parsed.model,
        context_tokens: Some(parsed.context_tokens),
        context_window: Some(context_window),
        cache_5m_until_ms: parsed.cache_5m_until_ms,
        cache_1h_until_ms: parsed.cache_1h_until_ms,
        effort: parsed.effort,
        stop_reason: parsed.stop_reason,
        last_turn_id: parsed.turn_id,
    })
}

/// 同步拉一次"当前活跃 Claude session" — 前端启动时调用.
pub fn read_once() -> Option<ClaudeSession> {
    find_active_session_file()
        .and_then(|(path, project_dir, _)| build_snapshot(&path, &project_dir, None))
}

/// 跨所有 project dir 累加过去 24 小时 (滚动窗口) jsonl 中的 token 总量.
/// 返回 (input + cache_creation + cache_read + output) 之和.
/// 用于状态栏 24h-tokens widget — 重度用户跟踪近 24h 消耗.
///
/// **流式实现**: 用 BufReader 行迭代器, 单文件硬上限 `JSONL_MAX_BYTES`,
/// 防止大 session 文件 (可达数百 MB) 触发 OOM.
pub fn total_tokens_last_24h() -> u64 {
    let Some(root) = projects_root() else {
        return 0;
    };
    let Ok(entries) = std::fs::read_dir(&root) else {
        return 0;
    };
    let now_ms = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0),
    )
    .unwrap_or(i64::MAX);
    let cutoff_ms = now_ms - 86_400_000;
    let mut total: u64 = 0;
    for ent in entries.flatten() {
        if !ent.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let p = ent.path();
        let Ok(files) = std::fs::read_dir(&p) else {
            continue;
        };
        for f in files.flatten() {
            if !f.file_type().map(|t| t.is_file()).unwrap_or(false) {
                continue;
            }
            let fp = f.path();
            if fp.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Ok(meta) = f.metadata() else { continue };
            if meta.len() > JSONL_MAX_BYTES {
                tracing::debug!(
                    "claude project: skip oversized {} ({} bytes)",
                    fp.display(),
                    meta.len()
                );
                continue;
            }
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
                .unwrap_or(0);
            if mtime < cutoff_ms {
                continue;
            }
            total = total.saturating_add(scan_file_tokens(&fp, cutoff_ms));
        }
    }
    total
}

/// 流式扫单个 jsonl 文件, 累加 cutoff_ms 之后的 assistant 行 usage tokens.
fn scan_file_tokens(fp: &Path, cutoff_ms: i64) -> u64 {
    let Some((file, _)) = crate::open_regular_readonly(fp, JSONL_MAX_BYTES) else {
        return 0;
    };
    let mut reader = BufReader::new(file);
    let mut buf = Vec::with_capacity(8192);
    let mut sub: u64 = 0;
    while let Ok(Some((_, oversized))) =
        crate::read_bounded_line(&mut reader, &mut buf, crate::MAX_LINE_BYTES)
    {
        if oversized {
            continue;
        }
        let line = String::from_utf8_lossy(&buf);
        let trimmed = line.trim();
        if !trimmed.starts_with('{') || !trimmed.contains("\"assistant\"") {
            continue;
        }
        let v: serde_json::Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if v.get("type").and_then(|t| t.as_str()) != Some("assistant") {
            continue;
        }
        let ts = v.get("timestamp").and_then(|t| t.as_str()).or_else(|| {
            v.get("message")
                .and_then(|m| m.get("timestamp"))
                .and_then(|t| t.as_str())
        });
        // 缺时间戳或解析失败一律视为"不在 24h 内"而跳过, 否则旧/脏数据会被错误计入.
        let ts_ms = ts.and_then(super::blocks::chrono_parse_iso).unwrap_or(0);
        if ts_ms < cutoff_ms {
            continue;
        }
        let usage = v
            .get("usage")
            .or_else(|| v.get("message").and_then(|m| m.get("usage")));
        if let Some(u) = usage {
            let input = u.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
            let cache_creation = u
                .get("cache_creation_input_tokens")
                .and_then(|x| x.as_u64())
                .unwrap_or(0);
            let cache_read = u
                .get("cache_read_input_tokens")
                .and_then(|x| x.as_u64())
                .unwrap_or(0);
            let output = u.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
            sub = sub.saturating_add(
                input
                    .saturating_add(cache_creation)
                    .saturating_add(cache_read)
                    .saturating_add(output),
            );
        }
    }
    sub
}

/// 按 cwd 查 Claude session — 用于状态栏的"当前终端"语义.
/// cwd 编码后即 project dir 名 (`/Users/demo/dev/VibeTerm` → `-Users-demo-dev-VibeTerm`).
/// 取该 dir 下 mtime 最新的 jsonl, 解析最后 assistant 行.
///
/// **安全**: canonicalize 后必须仍在 `projects_root()` 内, 防止前端构造路径
/// + symlink 把 watcher 引向 ~/.ssh 等敏感目录.
pub fn read_for_cwd(cwd: &str) -> Option<ClaudeSession> {
    let (canon_dir, project_dir_name) = project_dir_for_cwd(cwd)?;
    // 完成检测:排除超限的巨型同 cwd 会话(典型即 Claude Code 自身几百 MB 的 transcript),
    // 否则会掩盖本任务 agent 真正的小会话 → 漏判完成(见 newest_jsonl_under 文档)。
    let path = newest_jsonl_under(&canon_dir, JSONL_MAX_BYTES)?;
    build_snapshot(&path, &project_dir_name, Some(cwd))
}

/// 解析 cwd → (canonicalized project dir, project_dir_name),含空 cwd 拒绝与 symlink 逃逸防护。
///
/// **安全**: canonicalize 后必须严格位于 `projects_root()` 内(且不是 root 本身),
/// 防前端构造路径 + symlink 把 watcher 引向 ~/.ssh 等敏感目录。
pub(crate) fn project_dir_for_cwd(cwd: &str) -> Option<(PathBuf, String)> {
    let root = projects_root()?;
    project_dir_for_cwd_in(&root, cwd)
}

fn project_dir_for_cwd_in(root: &Path, cwd: &str) -> Option<(PathBuf, String)> {
    if cwd.is_empty() {
        return None;
    }
    let canon_root = std::fs::canonicalize(root).ok()?;
    let try_resolve = |candidate_cwd: &str| -> Option<(PathBuf, String)> {
        let project_dir_name = cwd_to_project_dir(candidate_cwd);
        if project_dir_name.is_empty() {
            return None;
        }
        let dir = root.join(&project_dir_name);
        let canon_dir = std::fs::canonicalize(&dir).ok()?;
        if !canon_dir.starts_with(&canon_root) || canon_dir == canon_root {
            tracing::warn!(
                "claude project: refusing symlink escape {} → {}",
                dir.display(),
                canon_dir.display()
            );
            return None;
        }
        Some((canon_dir, project_dir_name))
    };
    if let Some(found) = try_resolve(cwd) {
        return Some(found);
    }
    // 拒绝 UNC / Win32 设备路径, 避免 canonicalize(cwd) 触发 SMB 阻塞或 NTLM 凭据外泄
    if crate::is_unc_or_device_path(cwd) {
        return None;
    }
    // 原始编码目录不存在时回退 canonicalize(cwd)(例如 macOS /tmp → /private/tmp)
    let canon_cwd = std::fs::canonicalize(cwd).ok()?;
    let canon_str = canon_cwd.to_str()?;
    if canon_str == cwd {
        return None;
    }
    try_resolve(canon_str)
}

/// `<project dir>/<session_id>.jsonl` 的安全路径 —— session_id 必须是纯文件名(防 path 注入)。
fn session_jsonl_path(canon_dir: &Path, session_id: &str) -> Option<PathBuf> {
    if session_id.is_empty()
        || session_id.contains('/')
        || session_id.contains('\\')
        || session_id.contains("..")
    {
        return None;
    }
    Some(canon_dir.join(format!("{session_id}.jsonl")))
}

/// 读**指定 session** 的快照(完成检测精确归属):本终端只看自己绑定的 `<sid>.jsonl`,
/// 无视同 cwd 编码目录下别的 claude 会话(同项目多终端 / 不同终端 app / lossy 编码碰撞的别项目)。
/// claude 约定 jsonl 文件名即 sessionId,故直接按名打开。拒绝 symlink 与超限巨型文件。
pub fn read_for_session(cwd: &str, session_id: &str) -> Option<ClaudeSession> {
    let root = projects_root()?;
    read_for_session_in(&root, cwd, session_id)
}

fn read_for_session_in(root: &Path, cwd: &str, session_id: &str) -> Option<ClaudeSession> {
    let (canon_dir, project_dir_name) = project_dir_for_cwd_in(root, cwd)?;
    let path = session_jsonl_path(&canon_dir, session_id)?;
    // symlink_metadata 不跟随符号链接: 防止 project dir 内放置的 symlink 逃逸 projects_root
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.file_type().is_file() || meta.len() > JSONL_MAX_BYTES {
        return None;
    }
    build_snapshot(&path, &project_dir_name, Some(cwd))
}

/// 绑定会话距上次写入的毫秒数 —— 完成归属自愈判据:本终端在产出却发现绑定会话久不更新
/// (claude 重启 / `/clear` 换了文件 / 早先误绑)→ 上层据此换绑到目录最新会话。
pub fn session_age_ms(cwd: &str, session_id: &str) -> Option<u128> {
    let (canon_dir, _) = project_dir_for_cwd(cwd)?;
    let path = session_jsonl_path(&canon_dir, session_id)?;
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let mtime = meta.modified().ok()?;
    Some(mtime.elapsed().ok()?.as_millis())
}

/// 读取指定 `cwd`(可选绑定 `session_pin`)的最新一轮 Claude assistant 纯净回复。
/// 若传入 `after_marker`,仅统计包含该标记的用户消息出现之后的回复与完成状态(供排队上屏的 `ask --wait` 精确归属)。
pub fn read_reply_for_cwd(
    cwd: &str,
    session_pin: Option<&str>,
    after_marker: Option<&str>,
) -> Option<crate::TranscriptReply> {
    let root = projects_root()?;
    read_reply_for_cwd_in(&root, cwd, session_pin, after_marker)
}

pub(crate) fn read_reply_for_cwd_in(
    root: &Path,
    cwd: &str,
    session_pin: Option<&str>,
    after_marker: Option<&str>,
) -> Option<crate::TranscriptReply> {
    let (canon_dir, _) = project_dir_for_cwd_in(root, cwd)?;
    let pinned_path = session_pin
        .filter(|s| !s.is_empty())
        .and_then(|sid| session_jsonl_path(&canon_dir, sid))
        .filter(|p| {
            std::fs::symlink_metadata(p)
                .is_ok_and(|m| m.file_type().is_file() && m.len() <= JSONL_MAX_BYTES)
        });

    if let Some(ref p) = pinned_path {
        let pinned_reply = parse_reply_from_file(p, after_marker);
        if after_marker.is_none() {
            return pinned_reply;
        }
        if pinned_reply.as_ref().is_some_and(|r| r.saw_marker) {
            return pinned_reply;
        }
        // 目标可能通过 `/clear` 或同目录并发多会话切到了别的会话:遍历近期至多 6 个会话寻找 marker
        let mut fallback = pinned_reply;
        for cand in recent_jsonls_under(&canon_dir, JSONL_MAX_BYTES, 6) {
            if cand == *p {
                continue;
            }
            if let Some(r) = parse_reply_from_file(&cand, after_marker) {
                if r.saw_marker {
                    return Some(r);
                }
                if fallback.is_none() {
                    fallback = Some(r);
                }
            }
        }
        return fallback;
    }

    let candidates = recent_jsonls_under(&canon_dir, JSONL_MAX_BYTES, 6);
    if after_marker.is_none() {
        let newest = candidates.into_iter().next()?;
        return parse_reply_from_file(&newest, None);
    }
    let mut fallback = None;
    for cand in candidates {
        if let Some(r) = parse_reply_from_file(&cand, after_marker) {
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

fn parse_reply_from_file(
    path: &Path,
    after_marker: Option<&str>,
) -> Option<crate::TranscriptReply> {
    let (mut file, len) = crate::open_regular_readonly(path, JSONL_MAX_BYTES)?;
    let start_offset = if len <= TAIL_THRESHOLD_BYTES {
        0
    } else {
        len.saturating_sub(TAIL_WINDOW_BYTES)
    };
    if let Some(r) = scan_reply(&mut file, start_offset, after_marker) {
        if after_marker.is_none() || r.saw_marker || start_offset == 0 {
            return Some(r);
        }
    }
    if start_offset > 0 {
        let wider = len.saturating_sub(TAIL_BYTES);
        if wider < start_offset {
            return scan_reply(&mut file, wider, after_marker);
        }
    }
    None
}

fn extract_claude_content_texts(content: &serde_json::Value) -> (Vec<String>, bool) {
    if let Some(s) = content.as_str() {
        let trimmed = s.trim();
        let texts = if trimmed.is_empty() {
            Vec::new()
        } else {
            vec![trimmed.to_string()]
        };
        return (texts, false);
    }
    let Some(arr) = content.as_array() else {
        return (Vec::new(), false);
    };
    let mut texts = Vec::new();
    let mut has_non_tool_result = false;
    let mut has_tool_result = false;
    for item in arr {
        let kind = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if kind == "tool_result" {
            has_tool_result = true;
        } else if kind == "text" {
            has_non_tool_result = true;
            if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                let trimmed = t.trim();
                if !trimmed.is_empty() {
                    texts.push(trimmed.to_string());
                }
            }
        } else {
            has_non_tool_result = true;
        }
    }
    let is_pure_tool_result = has_tool_result && !has_non_tool_result;
    (texts, is_pure_tool_result)
}

fn scan_reply(
    file: &mut std::fs::File,
    offset: u64,
    after_marker: Option<&str>,
) -> Option<crate::TranscriptReply> {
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

    let mut saw_marker = after_marker.is_none();
    let mut all_turn_texts: Vec<String> = Vec::new();
    let mut post_tool_texts: Vec<String> = Vec::new();
    let mut turn_done = false;
    let mut turn_id: Option<String> = None;
    let mut saw_any_record = false;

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
        if !marker_hit && !trimmed.contains("\"user\"") && !trimmed.contains("\"assistant\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        let line_type = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
        match line_type {
            "user" => {
                let content = v
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .or_else(|| v.get("content"));
                let (_, is_pure_tool_result) = content
                    .map(extract_claude_content_texts)
                    .unwrap_or((Vec::new(), false));
                if marker_hit {
                    saw_marker = true;
                    all_turn_texts.clear();
                    post_tool_texts.clear();
                    turn_done = false;
                    turn_id = None;
                    saw_any_record = true;
                } else if is_pure_tool_result {
                    if saw_marker {
                        // 工具结果返回:新一轮模型总结即将生成,清空 post_tool_texts 以优先返回最终结论
                        post_tool_texts.clear();
                        turn_done = false;
                    }
                } else if saw_marker {
                    // 新的真实用户输入开始新一轮
                    all_turn_texts.clear();
                    post_tool_texts.clear();
                    turn_done = false;
                    turn_id = None;
                    saw_any_record = true;
                }
            }
            "assistant" if saw_marker => {
                saw_any_record = true;
                if let Some(content) = v
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .or_else(|| v.get("content"))
                {
                    let (texts, _) = extract_claude_content_texts(content);
                    for t in texts {
                        if all_turn_texts.last() != Some(&t) {
                            all_turn_texts.push(t.clone());
                        }
                        if post_tool_texts.last() != Some(&t) {
                            post_tool_texts.push(t);
                        }
                    }
                }
                let sr = v.get("stop_reason").and_then(|s| s.as_str()).or_else(|| {
                    v.get("message")
                        .and_then(|m| m.get("stop_reason"))
                        .and_then(|s| s.as_str())
                });
                match sr {
                    Some("end_turn") => {
                        turn_done = true;
                        turn_id = v.get("uuid").and_then(|u| u.as_str()).map(str::to_owned);
                    }
                    Some("tool_use") => {
                        turn_done = false;
                        post_tool_texts.clear();
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    if !saw_any_record && after_marker.is_none() {
        return None;
    }
    let chosen = if !post_tool_texts.is_empty() {
        post_tool_texts.join("\n\n")
    } else {
        all_turn_texts.join("\n\n")
    };
    Some(crate::TranscriptReply {
        text: chosen,
        turn_done,
        turn_id,
        saw_marker: if after_marker.is_some() {
            saw_marker
        } else {
            true
        },
    })
}

/// 启动 watcher; 立即推一次初值, 之后变更触发重算.
///
/// 选用无界 channel: 生产端速率受下方 200ms debounce 锁死在约 5 条/秒上界, 单条消息小,
/// 消费端 (IPC emit) 处理极快, 不会无界增长; 用有界 channel 反而会引入丢消息/阻塞.
pub fn spawn_watcher(tx: mpsc::UnboundedSender<Option<ClaudeSession>>) {
    // 启动时拉一次
    let _ = tx.send(read_once());

    let Some(root) = projects_root() else {
        return;
    };
    crate::spawn_dir_watcher(
        "claude project",
        root,
        RecursiveMode::Recursive,
        Duration::from_millis(200),
        tx,
        is_relevant,
        || {
            find_active_session_file()
                .and_then(|(path, project_dir, _)| build_snapshot(&path, &project_dir, None))
        },
    );
}

fn is_relevant(ev: &notify::Result<Event>) -> bool {
    let Ok(ev) = ev else { return true };
    if ev.need_rescan() {
        return true;
    }
    // 任意 .jsonl 的 Create / Modify / Remove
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
    fn cwd_encoding() {
        // 纯字母数字 + `/`:旧实现也对(开发机路径属此类,故 bug 长期未暴露)。
        assert_eq!(cwd_to_project_dir("/Users/u/Proj"), "-Users-u-Proj");
        // 尾部斜杠剥离(保留根目录 `/`)
        assert_eq!(cwd_to_project_dir("/Users/u/Proj/"), "-Users-u-Proj");
        assert_eq!(cwd_to_project_dir("/Users/u/Proj///"), "-Users-u-Proj");
        assert_eq!(cwd_to_project_dir("/"), "-");
        assert_eq!(cwd_to_project_dir(""), "");
        // 关键回归:其余字符须逐字符替换为 `-`(连续分隔符不合并),与 Claude Code 一致。
        assert_eq!(cwd_to_project_dir("/a/b_c"), "-a-b-c"); // 下划线 → -
        assert_eq!(cwd_to_project_dir("/a/b.c"), "-a-b-c"); // 点 → -
        assert_eq!(cwd_to_project_dir("/a/b c"), "-a-b-c"); // 空格 → -
        assert_eq!(cwd_to_project_dir("/a/.x/b"), "-a--x-b"); // 隐藏目录:`/.` → `--`
        assert_eq!(cwd_to_project_dir("/a/中文/b"), "-a----b"); // CJK 逐字符 → -
                                                                // Windows 扩展路径前缀 \\?\ 与 \\?\UNC\ 剥离
        assert_eq!(
            cwd_to_project_dir(r"\\?\C:\Users\demo\proj"),
            "C--Users-demo-proj"
        );
        assert_eq!(
            cwd_to_project_dir(r"\\?\UNC\server\share\proj"),
            "--server-share-proj"
        );
        // project_dir_to_cwd 兼容 Windows 盘符编码名与 Unix 编码名
        assert_eq!(project_dir_to_cwd("C--Users-Alice"), "C:/Users/Alice");
        assert_eq!(project_dir_to_cwd("C--"), "C:/");
        assert_eq!(
            project_dir_to_cwd("-Users-demo-dev-VibeTerm"),
            "/Users/demo/dev/VibeTerm"
        );
    }

    #[test]
    fn prefers_jsonl_cwd_and_handles_whitespace_and_canonical_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let jsonl = r#"{ "type" : "assistant", "sessionId": "s-cwd", "cwd": "/Users/demo/my-real-proj", "model": "claude-opus-4-7", "usage": {"input_tokens": 50, "cache_read_input_tokens": null, "output_tokens": 5} }
"#;
        let tmp = dir.path().join("cwd.jsonl");
        std::fs::write(&tmp, jsonl).unwrap();
        // 不传 cwd_hint 时优先用 JSONL 内的无损 cwd, 而非有损的 project_dir_to_cwd
        let snap = build_snapshot(&tmp, "-Users-demo-my-real-proj", None).unwrap();
        assert_eq!(snap.project_path, "/Users/demo/my-real-proj");
        assert_eq!(snap.context_tokens, Some(50));

        // canonicalize fallback: cwd 为 symlink 指向真实目录, 仅真实目录编码存在于 projects root
        #[cfg(unix)]
        {
            let root = tempfile::tempdir().unwrap();
            let real_cwd = tempfile::tempdir().unwrap();
            let link_parent = tempfile::tempdir().unwrap();
            let link_cwd = link_parent.path().join("alias");
            std::os::unix::fs::symlink(real_cwd.path(), &link_cwd).unwrap();

            let canon_real = std::fs::canonicalize(real_cwd.path()).unwrap();
            let encoded = cwd_to_project_dir(canon_real.to_str().unwrap());
            std::fs::create_dir_all(root.path().join(&encoded)).unwrap();

            let (_, name) = project_dir_for_cwd_in(root.path(), link_cwd.to_str().unwrap())
                .expect("should fall back to canonicalize(cwd)");
            assert_eq!(name, encoded);

            // UNC-prefixed `//<real_dir>` must be rejected before canonicalize(cwd) fallback
            let unc_like = format!("/{}", real_cwd.path().display());
            assert!(unc_like.starts_with("//"));
            assert!(project_dir_for_cwd_in(root.path(), &unc_like).is_none());
        }
    }

    #[test]
    fn parses_stop_reason_and_uuid() {
        let dir = tempfile::tempdir().unwrap();
        // assistant end_turn = 一轮答完(供完成检测)
        let jsonl = r#"{"type":"assistant","uuid":"u-end","timestamp":"2026-05-27T20:23:00.000Z","message":{"model":"claude-opus-4-8","stop_reason":"end_turn","usage":{"input_tokens":100,"output_tokens":10}}}
"#;
        let tmp = dir.path().join("endturn.jsonl");
        std::fs::write(&tmp, jsonl).unwrap();
        let s = build_snapshot(&tmp, "-x", Some("/x")).unwrap();
        assert_eq!(s.stop_reason.as_deref(), Some("end_turn"));
        assert_eq!(s.last_turn_id.as_deref(), Some("u-end"));

        // tool_use = 中间步骤, 不算完成
        let jsonl2 = r#"{"type":"assistant","uuid":"u-tool","timestamp":"2026-05-27T20:24:00.000Z","message":{"model":"claude-opus-4-8","stop_reason":"tool_use","usage":{"input_tokens":50,"output_tokens":5}}}
"#;
        let tmp2 = dir.path().join("tooluse.jsonl");
        std::fs::write(&tmp2, jsonl2).unwrap();
        let s2 = build_snapshot(&tmp2, "-x", Some("/x")).unwrap();
        assert_eq!(s2.stop_reason.as_deref(), Some("tool_use"));
    }

    // 根因回归:同 cwd 的 project dir 下并存"本任务小会话"+"Claude Code 自身巨型会话"时,
    // 完成检测必须落到小会话,不能被 mtime 最新但超限的巨型会话掩盖。
    #[test]
    fn newest_jsonl_under_skips_oversized_sibling() {
        let dir = tempfile::tempdir().unwrap();
        // 本任务 agent 的小会话(先写)
        std::fs::write(dir.path().join("small.jsonl"), b"{}\n").unwrap();
        // 巨型会话(Claude Code 自身)—— 写在最后 → mtime 最新,但 4096 > 1024 上限
        std::fs::write(dir.path().join("huge.jsonl"), vec![b'x'; 4096]).unwrap();

        let picked = newest_jsonl_under(dir.path(), 1024).expect("应选出未超限的小会话");
        assert_eq!(picked.file_name().unwrap(), "small.jsonl");
        assert!(std::fs::metadata(&picked).unwrap().len() <= 1024);
    }

    #[test]
    fn session_jsonl_path_rejects_traversal() {
        let dir = tempfile::tempdir().unwrap();
        // 正常 session id → <dir>/<sid>.jsonl
        let ok = session_jsonl_path(dir.path(), "abc-123-def").expect("正常 sid 应放行");
        assert_eq!(ok, dir.path().join("abc-123-def.jsonl"));
        // path 注入一律拒绝(防越目录读 ~/.ssh 等)
        assert!(session_jsonl_path(dir.path(), "").is_none());
        assert!(session_jsonl_path(dir.path(), "../secret").is_none());
        assert!(session_jsonl_path(dir.path(), "a/b").is_none());
        assert!(session_jsonl_path(dir.path(), "a\\b").is_none());
        assert!(session_jsonl_path(dir.path(), "..").is_none());
    }

    #[test]
    fn context_window_inference_paths() {
        // 200k 模型 — 数据表命中
        assert_eq!(context_window_for("claude-sonnet-4-5", 50_000), 200_000);
        assert_eq!(
            context_window_for("claude-haiku-4-5-20251001", 50_000),
            200_000
        );
        assert_eq!(context_window_for("claude-opus-4-5", 100_000), 200_000);
        // 1M 模型 — ctx < 200k 时也必须判 1M, 否则 ctx% 虚高 5 倍
        // (硬编码前缀表时代 opus-4-8、fable-5 都栽过这个坑, 现在由数据表覆盖)
        assert_eq!(context_window_for("claude-opus-4-6", 50_000), 1_000_000);
        assert_eq!(context_window_for("claude-opus-4-8", 50_000), 1_000_000);
        assert_eq!(context_window_for("claude-sonnet-4-6", 50_000), 1_000_000);
        assert_eq!(context_window_for("claude-fable-5", 50_000), 1_000_000);
        // 未来日期后缀 id → 数据表前缀命中
        assert_eq!(
            context_window_for("claude-opus-4-8-20991231", 50_000),
            1_000_000
        );
        // [1m] 显式后缀 → 直接 1M (不依赖数据表)
        assert_eq!(context_window_for("claude-opus-4-7[1m]", 50_000), 1_000_000);
        // 实测超出数据窗口 → 物理推断 1M 优先于过时数据 (如 [1m] beta 漏标的场景)
        assert_eq!(context_window_for("claude-sonnet-4-5", 300_000), 1_000_000);
        // 数据缺失: observed > 200k → 1M; 否则缺省 200k
        assert_eq!(
            context_window_for("claude-future-model-xyz", 300_000),
            1_000_000
        );
        assert_eq!(
            context_window_for("claude-future-model-xyz", 150_000),
            200_000
        );
    }

    #[test]
    fn parses_assistant_line() {
        let dir = tempfile::tempdir().unwrap();
        let jsonl = r#"{"type":"user","message":{"content":"hi"}}
{"type":"assistant","sessionId":"abc-123","model":"claude-opus-4-7","usage":{"input_tokens":1,"cache_creation_input_tokens":382,"cache_read_input_tokens":279307,"output_tokens":260}}
{"type":"assistant","sessionId":"abc-123","model":"claude-opus-4-7","usage":{"input_tokens":1,"cache_creation_input_tokens":556,"cache_read_input_tokens":279689,"output_tokens":236}}
"#;
        let tmp = dir.path().join("proj.jsonl");
        std::fs::write(&tmp, jsonl).unwrap();
        let parsed = parse_last_assistant(&tmp).unwrap();
        assert_eq!(parsed.model.as_deref(), Some("claude-opus-4-7"));
        // 取最后一条: 1 + 556 + 279689 = 280246
        assert_eq!(parsed.context_tokens, 280_246);
        assert_eq!(parsed.session_id.as_deref(), Some("abc-123"));
    }

    #[test]
    fn extract_effort_level_parses_hook_attachment() {
        assert_eq!(
            extract_effort_level(r#"{"effort":{"level":"high"}}"#).as_deref(),
            Some("high")
        );
        assert_eq!(
            extract_effort_level(r#"{"x":1,"effort":{"level":"xhigh"},"y":2}"#).as_deref(),
            Some("xhigh")
        );
        // /effort max 期间 hook payload 实测会原样写 "max"(本会话 6 条实证)
        assert_eq!(
            extract_effort_level(r#"{"effort":{"level":"max"}}"#).as_deref(),
            Some("max")
        );
        assert_eq!(
            extract_effort_level(r#"{"text":"talking about effort"}"#),
            None
        );
        assert_eq!(extract_effort_level(r#"{"effort":{"level":""}}"#), None);
    }

    #[test]
    fn parses_effort_from_attachment_latest_wins() {
        let dir = tempfile::tempdir().unwrap();
        // attachment(async_hook_response) 行带 Claude hook 回传的 effort; 晚出现的覆盖早的.
        let jsonl = concat!(
            r#"{"type":"assistant","sessionId":"s1","model":"claude-opus-4-7","usage":{"input_tokens":1,"cache_read_input_tokens":1000,"output_tokens":10}}"#,
            "\n",
            r#"{"type":"attachment","attachment":{"type":"async_hook_response","response":{"session_id":"s1","permission_mode":"default","effort":{"level":"high"},"hook_event_name":"Stop"}}}"#,
            "\n",
            r#"{"type":"attachment","attachment":{"type":"async_hook_response","response":{"effort":{"level":"xhigh"},"hook_event_name":"Stop"}}}"#,
            "\n",
            r#"{"type":"assistant","sessionId":"s1","model":"claude-opus-4-7","usage":{"input_tokens":1,"cache_read_input_tokens":2000,"output_tokens":10}}"#,
            "\n",
        );
        let tmp = dir.path().join("effort.jsonl");
        std::fs::write(&tmp, jsonl).unwrap();
        let parsed = parse_last_assistant(&tmp).unwrap();
        assert_eq!(parsed.effort.as_deref(), Some("xhigh"));
        // attachment 行不破坏 assistant 解析
        assert_eq!(parsed.model.as_deref(), Some("claude-opus-4-7"));
        assert_eq!(parsed.session_id.as_deref(), Some("s1"));
    }

    #[test]
    fn no_effort_when_no_attachment() {
        let dir = tempfile::tempdir().unwrap();
        let jsonl = r#"{"type":"assistant","sessionId":"s2","model":"claude-opus-4-7","usage":{"input_tokens":1,"cache_read_input_tokens":500,"output_tokens":5}}
"#;
        let tmp = dir.path().join("noeffort.jsonl");
        std::fs::write(&tmp, jsonl).unwrap();
        let parsed = parse_last_assistant(&tmp).unwrap();
        assert_eq!(parsed.effort, None);
    }

    #[test]
    fn extract_effort_command_parses_slash_effort() {
        let line = r#"{"type":"user","message":{"content":"<command-name>/effort</command-name>\n<local-command-stdout>Set effort level to ultracode (this session only): xhigh + dynamic workflow orchestration</local-command-stdout>"}}"#;
        assert_eq!(extract_effort_command(line).as_deref(), Some("ultracode"));
        assert_eq!(
            extract_effort_command(
                r#"<local-command-stdout>Set effort level to max (this session only): ...</local-command-stdout>"#
            )
            .as_deref(),
            Some("max")
        );
        // 无 local-command-stdout 标记 → 不认, 避免误吃讨论文本
        assert_eq!(
            extract_effort_command(r#"{"text":"聊 Set effort level to ultracode 这个话题"}"#),
            None
        );
    }

    #[test]
    fn effort_command_overrides_attachment_for_ultracode() {
        let dir = tempfile::tempdir().unwrap();
        // /effort ultracode 时 attachment.effort.level 仍是 xhigh(ultracode 底层即 xhigh),
        // 但 /effort 命令回显带字面 ultracode → 应优先取 ultracode.
        let jsonl = concat!(
            r#"{"type":"assistant","sessionId":"s1","model":"claude-opus-4-7","usage":{"input_tokens":1,"cache_read_input_tokens":1000,"output_tokens":10}}"#,
            "\n",
            r#"{"type":"user","message":{"content":"<command-name>/effort</command-name>\n<local-command-stdout>Set effort level to ultracode (this session only): xhigh + dynamic workflow orchestration</local-command-stdout>"}}"#,
            "\n",
            r#"{"type":"attachment","attachment":{"type":"async_hook_response","response":{"effort":{"level":"xhigh"},"hook_event_name":"Stop"}}}"#,
            "\n",
        );
        let tmp = dir.path().join("effort-cmd.jsonl");
        std::fs::write(&tmp, jsonl).unwrap();
        let parsed = parse_last_assistant(&tmp).unwrap();
        assert_eq!(parsed.effort.as_deref(), Some("ultracode"));
        assert_eq!(parsed.model.as_deref(), Some("claude-opus-4-7"));
    }

    /// H8b + L: symlink 逃逸(无论项目目录本身还是会话 jsonl 为 symlink)及空 cwd 一律拒绝
    #[test]
    fn read_for_session_rejects_empty_cwd_and_symlink_escape() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();

        let secret = outside.path().join("secret.jsonl");
        std::fs::write(
            &secret,
            r#"{"type":"assistant","sessionId":"secret","model":"claude-opus-4-7","usage":{"input_tokens":1,"output_tokens":1}}"#,
        )
        .unwrap();

        // 空 cwd 必须返回 None (不能落回 projects_root 本身)
        assert!(project_dir_for_cwd_in(root.path(), "").is_none());
        assert!(read_for_session_in(root.path(), "", "secret").is_none());

        // 正常项目目录 + 正常会话文件 → 可读
        let proj = root.path().join(cwd_to_project_dir("/Users/demo/proj"));
        std::fs::create_dir_all(&proj).unwrap();
        let real = proj.join("ok.jsonl");
        std::fs::write(
            &real,
            r#"{"type":"assistant","sessionId":"ok","model":"claude-opus-4-7","usage":{"input_tokens":10,"output_tokens":2}}"#,
        )
        .unwrap();
        assert_eq!(
            read_for_session_in(root.path(), "/Users/demo/proj/", "ok")
                .unwrap()
                .session_id,
            "ok"
        );

        #[cfg(unix)]
        {
            // 项目目录内的 symlink jsonl 指向 root 外 → 拒绝
            let escaped_file = proj.join("escape.jsonl");
            std::os::unix::fs::symlink(&secret, &escaped_file).unwrap();
            assert!(
                read_for_session_in(root.path(), "/Users/demo/proj", "escape").is_none(),
                "symlink session jsonl must be rejected"
            );
            // directory scan 也不得选中 symlink
            let scan_dir = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(&secret, scan_dir.path().join("link.jsonl")).unwrap();
            assert!(newest_jsonl_under(scan_dir.path(), JSONL_MAX_BYTES).is_none());
            assert!(latest_jsonl_in(scan_dir.path()).is_none());

            // 项目目录本身是 symlink 指向 root 外 → 拒绝
            let escaped_dir = root.path().join(cwd_to_project_dir("/Users/demo/evil"));
            std::os::unix::fs::symlink(outside.path(), &escaped_dir).unwrap();
            assert!(
                read_for_session_in(root.path(), "/Users/demo/evil", "secret").is_none(),
                "symlink project dir escaping root must be rejected"
            );
        }
    }

    /// H8c: 坏 UTF-8 字节与大文件尾部 seek 不丢失 EOF 的最后一条 assistant
    #[test]
    fn parse_last_assistant_survives_invalid_utf8_and_large_file_tail() {
        let dir = tempfile::tempdir().unwrap();
        let bad_utf8 = dir.path().join("bad-utf8.jsonl");
        let mut content = Vec::new();
        content.extend_from_slice(b"{\"type\":\"user\",\"text\":\"\xFF\xFEbad\"}\n");
        content.extend_from_slice(
            br#"{"type":"assistant","sessionId":"s-eof","model":"claude-opus-4-7","usage":{"input_tokens":42,"output_tokens":5}}"#,
        );
        content.push(b'\n');
        std::fs::write(&bad_utf8, &content).unwrap();
        let parsed =
            parse_last_assistant(&bad_utf8).expect("invalid UTF-8 line must not abort scan");
        assert_eq!(parsed.session_id.as_deref(), Some("s-eof"));
        assert_eq!(parsed.context_tokens, 42);

        // 大文件 (> 2MB) 走尾部 seek 路径仍能准确读到末尾 assistant
        let large = dir.path().join("large.jsonl");
        let mut big = Vec::with_capacity((TAIL_THRESHOLD_BYTES as usize) + 4096);
        let filler = b"{\"type\":\"user\",\"message\":\"padding-padding-padding-padding-padding-padding\"}\n";
        while big.len() <= TAIL_THRESHOLD_BYTES as usize + 1024 {
            big.extend_from_slice(filler);
        }
        big.extend_from_slice(
            br#"{"type":"assistant","sessionId":"s-tail","model":"claude-opus-4-7","usage":{"input_tokens":777,"output_tokens":9}}"#,
        );
        big.push(b'\n');
        std::fs::write(&large, &big).unwrap();
        let parsed_big =
            parse_last_assistant(&large).expect("tail scan should find last assistant");
        assert_eq!(parsed_big.session_id.as_deref(), Some("s-tail"));
        assert_eq!(parsed_big.context_tokens, 777);
    }

    #[test]
    fn read_reply_for_cwd_extracts_post_tool_text_and_respects_after_marker() {
        let root = tempfile::tempdir().unwrap();
        let proj = root.path().join(cwd_to_project_dir("/Users/demo/api"));
        std::fs::create_dir_all(&proj).unwrap();
        let jsonl = concat!(
            // Turn 1 (旧轮次已完成): 不应被带 vt#m2 的排队请求误读成自己的回复
            r#"{"type":"user","message":{"role":"user","content":"old question"}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"u-old","message":{"stop_reason":"end_turn","content":[{"type":"text","text":"old turn answer"}]}}"#,
            "\n",
            // Turn 2 (带跨任务标记 vt#m2): 先调一次工具, 再给出最终回复
            r#"{"type":"user","message":{"role":"user","content":"[From VibeTerm task \"web\" (#1) [vt#m2]]: check 422"}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"u-mid","message":{"stop_reason":"tool_use","content":[{"type":"text","text":"Let me inspect orders.rs"},{"type":"tool_use","id":"t1","name":"Read"}]}}"#,
            "\n",
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"field amount required"}]}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"u-final","message":{"stop_reason":"end_turn","content":[{"type":"text","text":"422 is caused by missing `amount_cents` integer field."}]}}"#,
            "\n",
        );
        std::fs::write(proj.join("s1.jsonl"), jsonl).unwrap();

        // 未出现的 marker -> saw_marker=false, 绝不返回 Turn 1/2 的旧答案
        let pending = read_reply_for_cwd_in(
            root.path(),
            "/Users/demo/api",
            Some("s1"),
            Some("vt#notyet"),
        )
        .expect("should return status struct");
        assert!(!pending.saw_marker);
        assert!(!pending.turn_done);

        // 命中 vt#m2 -> 跳过中间 tool 过渡语, 精确返回最终 end_turn 结论
        let hit = read_reply_for_cwd_in(root.path(), "/Users/demo/api", Some("s1"), Some("vt#m2"))
            .expect("should match vt#m2");
        assert!(hit.saw_marker);
        assert!(hit.turn_done);
        assert_eq!(hit.turn_id.as_deref(), Some("u-final"));
        assert_eq!(
            hit.text,
            "422 is caused by missing `amount_cents` integer field."
        );

        // 旧 pin 会话不含新 marker(例如目标执行了 `/clear` 或 `/new`), 自动回退到同目录最新会话并命中
        let old_path = proj.join("s1.jsonl");
        let old_mtime = std::time::SystemTime::now() - std::time::Duration::from_secs(10);
        let _ = std::fs::File::options()
            .write(true)
            .open(&old_path)
            .and_then(|f| f.set_modified(old_mtime));
        let fresh_jsonl = concat!(
            r#"{"type":"user","message":{"role":"user","content":"[VibeTerm cross-task request [vt#m9]]: after clear"}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"u-fresh","message":{"stop_reason":"end_turn","content":[{"type":"text","text":"Fresh session reply after /clear."}]}}"#,
            "\n",
        );
        std::fs::write(proj.join("s2.jsonl"), fresh_jsonl).unwrap();

        let switched =
            read_reply_for_cwd_in(root.path(), "/Users/demo/api", Some("s1"), Some("vt#m9"))
                .expect("stale pin should fall back to newest session containing marker");
        assert!(switched.saw_marker);
        assert!(switched.turn_done);
        assert_eq!(switched.text, "Fresh session reply after /clear.");
    }
}
