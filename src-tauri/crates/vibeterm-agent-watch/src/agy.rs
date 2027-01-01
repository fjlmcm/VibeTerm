//! Google Antigravity CLI (`agy`) 只读会话与 transcript 监听。
//!
//! 只读数据源 (`~/.gemini/antigravity-cli/`):
//!   - `cache/last_conversations.json`: `{ "<workspace_cwd>": "<conversation_id>" }`
//!   - `cache/conversation_metadata.json`: `{ "conversations": { "<cid>": { "is_internal": bool } } }`(过滤内部子 agent)
//!   - `history.jsonl`: `{ "conversationId": "...", "workspace": "...", "timestamp": ... }`
//!   - `settings.json`: `{ "model": "Gemini Neon (XHigh)", "effort": "..." }`(新会话尚未产出首轮响应时的兜底显示)
//!   - `brain/<cid>/.system_generated/logs/transcript.jsonl`(及 `transcript_full.jsonl` 截断回补)
//!
//! 红线:
//!   - **严格只读**: 从不写入 `~/.gemini` 下任何字节;
//!   - **零凭据接触**: 绝不读取 `antigravity-oauth-token-unified` 或任何认证/数据库文件。

use std::collections::{HashMap, HashSet};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use notify::{Event, EventKind, RecursiveMode};
use serde::Deserialize;
use tokio::sync::mpsc;

use crate::{
    compute_recent_burn_rate, cwds_match, deserialize_null_default, is_safe_session_id, AgySession,
    TranscriptReply,
};

const JSON_META_MAX_BYTES: u64 = 16 * 1024 * 1024;
const SETTINGS_MAX_BYTES: u64 = 1024 * 1024;
const HISTORY_TAIL_BYTES: u64 = 2 * 1024 * 1024;
const TRANSCRIPT_MAX_BYTES: u64 = 64 * 1024 * 1024;
const TAIL_THRESHOLD_BYTES: u64 = 2 * 1024 * 1024;
const TAIL_WINDOW_BYTES: u64 = 2 * 1024 * 1024;
const TAIL_WIDE_BYTES: u64 = 8 * 1024 * 1024;

pub fn agy_root() -> Option<PathBuf> {
    Some(dirs::home_dir()?.join(".gemini").join("antigravity-cli"))
}

fn read_json_bounded<T: serde::de::DeserializeOwned>(path: &Path, max_bytes: u64) -> Option<T> {
    let (mut file, len) = crate::open_regular_readonly(path, max_bytes)?;
    let mut bytes = Vec::with_capacity(len as usize);
    file.read_to_end(&mut bytes).ok()?;
    serde_json::from_slice(&bytes).ok()
}

#[derive(Deserialize)]
struct ConversationMetaRoot {
    #[serde(default)]
    conversations: HashMap<String, ConversationMetaEntry>,
}

#[derive(Deserialize)]
struct ConversationMetaEntry {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    is_internal: bool,
}

fn load_internal_conversation_ids(root: &Path) -> HashSet<String> {
    let path = root.join("cache").join("conversation_metadata.json");
    let Some(parsed) = read_json_bounded::<ConversationMetaRoot>(&path, JSON_META_MAX_BYTES) else {
        return HashSet::new();
    };
    parsed
        .conversations
        .into_iter()
        .filter_map(|(k, v)| v.is_internal.then_some(k))
        .collect()
}

#[derive(Deserialize)]
struct AgySettings {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
}

fn read_settings_defaults(root: &Path) -> (Option<String>, Option<String>) {
    let path = root.join("settings.json");
    let Some(s) = read_json_bounded::<AgySettings>(&path, SETTINGS_MAX_BYTES) else {
        return (None, None);
    };
    let explicit_effort = s
        .effort
        .as_deref()
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .map(|e| e.to_ascii_lowercase());
    match s.model.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
        Some(raw) => {
            let (m, eff_from_model) = split_agy_model_and_effort(raw);
            (Some(m), explicit_effort.or(eff_from_model))
        }
        None => (None, explicit_effort),
    }
}

/// 拆分 `agy` 模型字符串与内嵌 effort:
///   - transcript slug: `"gemini-4-neon-xhigh"` → `("gemini-4-neon", Some("xhigh"))`
///   - 带 tiered 段: `"gemini-4-hydrogen-tiered-high"` → `("gemini-4-hydrogen", Some("high"))`
///   - settings 显示名: `"Gemini Neon (XHigh)"` → `("Gemini Neon", Some("xhigh"))`
///   - 无 effort 后缀(如 `"claude-opus-4-7"`): 原样保留 model, effort 为 None。
pub(crate) fn split_agy_model_and_effort(raw: &str) -> (String, Option<String>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (String::new(), None);
    }
    // 1. `"Gemini Neon (XHigh)"` 括号形态
    if let Some(open) = trimmed.rfind('(') {
        if trimmed.ends_with(')') && open > 0 {
            let inside = trimmed[open + 1..trimmed.len() - 1].trim();
            let lower = inside.to_ascii_lowercase();
            if is_effort_token(&lower) {
                let base = trimmed[..open].trim().to_string();
                if !base.is_empty() {
                    return (base, Some(lower));
                }
            }
        }
    }
    // 2. `"gemini-4-neon-xhigh"` 连字符后缀形态
    if let Some((prefix, tail)) = trimmed.rsplit_once('-') {
        let lower = tail.to_ascii_lowercase();
        if is_effort_token(&lower) && !prefix.is_empty() {
            let clean_prefix = prefix.strip_suffix("-tiered").unwrap_or(prefix);
            return (clean_prefix.to_string(), Some(lower));
        }
    }
    (trimmed.to_string(), None)
}

fn is_effort_token(s: &str) -> bool {
    matches!(s, "none" | "low" | "medium" | "high" | "xhigh" | "max")
}

/// Antigravity 模型上下文窗口推断:
///   - 第三方 Claude 模型复用 `claude::project::context_window_for` 规则;
///   - Gemini / Antigravity 自有模型 (Neon / Helium / Carbon / Hydrogen / Argon / Orchestrator / Gemini 3+) 默认 `1,048,576` (1M), 超出则升 `2,097,152`;
///   - 其它未知第三方模型默认 `200,000` (实测超出则 `1,048,576`)。
pub fn context_window_for(model: &str, observed_tokens: u64) -> u64 {
    let lower = model.trim().to_ascii_lowercase();
    if lower.starts_with("claude-") || lower.starts_with("claude ") {
        let slug = lower.replace(' ', "-");
        return crate::claude::project::context_window_for(&slug, observed_tokens);
    }
    let is_gemini_family = lower.starts_with("gemini")
        || [
            "neon",
            "helium",
            "carbon",
            "hydrogen",
            "argon",
            "orchestrator",
        ]
        .iter()
        .any(|k| lower.contains(k));
    if is_gemini_family {
        if observed_tokens > 1_048_576 {
            2_097_152
        } else {
            1_048_576
        }
    } else if observed_tokens > 200_000 {
        1_048_576
    } else {
        200_000
    }
}

/// 安全定位 `<root>/brain/<cid>/.system_generated/logs/transcript.jsonl`:
/// 逐级校验非 symlink 常规目录/文件, 阻断任何符号链接逃逸或路径注入。
fn transcript_path_for_id(root: &Path, cid: &str) -> Option<(PathBuf, i64)> {
    if !is_safe_session_id(cid) {
        return None;
    }
    let brain_dir = root.join("brain");
    if !std::fs::symlink_metadata(&brain_dir)
        .ok()?
        .file_type()
        .is_dir()
    {
        return None;
    }
    let conv_dir = brain_dir.join(cid);
    if !std::fs::symlink_metadata(&conv_dir)
        .ok()?
        .file_type()
        .is_dir()
    {
        return None;
    }
    let sys_dir = conv_dir.join(".system_generated");
    if !std::fs::symlink_metadata(&sys_dir)
        .ok()?
        .file_type()
        .is_dir()
    {
        return None;
    }
    let logs_dir = sys_dir.join("logs");
    if !std::fs::symlink_metadata(&logs_dir)
        .ok()?
        .file_type()
        .is_dir()
    {
        return None;
    }
    let tp = logs_dir.join("transcript.jsonl");
    let meta = std::fs::symlink_metadata(&tp).ok()?;
    if !meta.file_type().is_file() || meta.len() > TRANSCRIPT_MAX_BYTES {
        return None;
    }
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0);
    Some((tp, mtime_ms))
}

#[derive(Deserialize)]
struct HistoryLine {
    #[serde(rename = "conversationId")]
    conversation_id: Option<String>,
    workspace: Option<String>,
}

/// 收集 `(conversation_id, workspace_cwd)` 候选对(来自 `last_conversations.json` 与 `history.jsonl` 尾部)。
fn collect_workspace_candidates(root: &Path) -> Vec<(String, String)> {
    let internal = load_internal_conversation_ids(root);
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<(String, String)> = Vec::new();

    let last_path = root.join("cache").join("last_conversations.json");
    if let Some(map) = read_json_bounded::<HashMap<String, String>>(&last_path, JSON_META_MAX_BYTES)
    {
        for (ws, cid) in map {
            if is_safe_session_id(&cid) && !internal.contains(&cid) && seen.insert(cid.clone()) {
                out.push((cid, ws));
            }
        }
    }

    let hist_path = root.join("history.jsonl");
    if let Some((mut file, len)) = crate::open_regular_readonly(&hist_path, TRANSCRIPT_MAX_BYTES) {
        let offset = len.saturating_sub(HISTORY_TAIL_BYTES);
        if file.seek(SeekFrom::Start(offset)).is_ok() {
            let mut reader = BufReader::new(file);
            let mut buf = Vec::with_capacity(4096);
            if offset > 0 {
                let _ = crate::read_bounded_line(&mut reader, &mut buf, crate::MAX_LINE_BYTES);
            }
            while let Ok(Some((_, oversized))) =
                crate::read_bounded_line(&mut reader, &mut buf, crate::MAX_LINE_BYTES)
            {
                if oversized {
                    continue;
                }
                let line = String::from_utf8_lossy(&buf);
                let trimmed = line.trim();
                if !trimmed.starts_with('{') || !trimmed.contains("\"conversationId\"") {
                    continue;
                }
                if let Ok(h) = serde_json::from_str::<HistoryLine>(trimmed) {
                    if let (Some(cid), Some(ws)) = (h.conversation_id, h.workspace) {
                        if !ws.is_empty()
                            && is_safe_session_id(&cid)
                            && !internal.contains(&cid)
                            && seen.insert(cid.clone())
                        {
                            out.push((cid, ws));
                        }
                    }
                }
            }
        }
    }
    out
}

/// 为指定 `cwd` 找到最新的非内部会话 `(conversation_id, transcript_path, workspace_cwd)`。
fn find_best_for_cwd_in(root: &Path, cwd: &str) -> Option<(String, PathBuf, String)> {
    if cwd.trim().is_empty() {
        return None;
    }
    let mut best: Option<(String, PathBuf, String, i64)> = None;
    for (cid, ws) in collect_workspace_candidates(root) {
        if !cwds_match(&ws, cwd) {
            continue;
        }
        let Some((tp, mtime)) = transcript_path_for_id(root, &cid) else {
            continue;
        };
        match &best {
            Some((_, _, _, bm)) if *bm >= mtime => {}
            _ => best = Some((cid, tp, ws, mtime)),
        }
    }
    best.map(|(cid, tp, ws, _)| (cid, tp, ws))
}

/// 全局找 mtime 最新的非内部 `agy` 会话(供 `read_once` / watcher 使用)。
fn find_latest_global_in(root: &Path) -> Option<(String, PathBuf, String)> {
    let mut best: Option<(String, PathBuf, String, i64)> = None;
    for (cid, ws) in collect_workspace_candidates(root) {
        let Some((tp, mtime)) = transcript_path_for_id(root, &cid) else {
            continue;
        };
        match &best {
            Some((_, _, _, bm)) if *bm >= mtime => {}
            _ => best = Some((cid, tp, ws, mtime)),
        }
    }
    best.map(|(cid, tp, ws, _)| (cid, tp, ws))
}

// ---- Transcript JSONL 解析 ----

#[derive(Deserialize)]
struct AgyTranscriptLine {
    #[serde(rename = "type")]
    line_type: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    step_index: Option<u64>,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    input_tokens: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    cache_read_tokens: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    output_tokens: u64,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    tool_calls: Option<serde_json::Value>,
    #[serde(default)]
    truncated_fields: Vec<String>,
}

impl AgyTranscriptLine {
    fn has_tool_calls(&self) -> bool {
        let non_empty_arr = self
            .tool_calls
            .as_ref()
            .and_then(|v| v.as_array())
            .is_some_and(|a| !a.is_empty());
        let non_null_other = self
            .tool_calls
            .as_ref()
            .is_some_and(|v| !v.is_null() && !v.is_array());
        non_empty_arr || non_null_other || self.truncated_fields.iter().any(|f| f == "tool_calls")
    }

    fn is_done_status(&self) -> bool {
        self.status
            .as_deref()
            .unwrap_or("DONE")
            .eq_ignore_ascii_case("DONE")
    }
}

#[derive(Default)]
struct AgyAccum {
    raw_model: Option<String>,
    clean_model: Option<String>,
    effort: Option<String>,
    context_tokens: Option<u64>,
    token_events: Vec<(i64, u64)>,
    turn_done: bool,
    last_turn_id: Option<String>,
    saw_any_line: bool,
    line_seq: u64,
}

impl AgyAccum {
    fn feed(&mut self, cid: &str, trimmed: &str) {
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            return;
        }
        let Ok(parsed) = serde_json::from_str::<AgyTranscriptLine>(trimmed) else {
            return;
        };
        let Some(kind) = parsed.line_type.as_deref() else {
            return;
        };
        self.saw_any_line = true;
        self.line_seq += 1;

        match kind {
            "PLANNER_RESPONSE" => {
                if let Some(raw_m) = parsed.model.as_deref().filter(|s| !s.is_empty()) {
                    let (cm, eff) = split_agy_model_and_effort(raw_m);
                    self.raw_model = Some(raw_m.to_string());
                    self.clean_model = Some(cm);
                    if eff.is_some() {
                        self.effort = eff;
                    }
                }
                let ctx = parsed.input_tokens.saturating_add(parsed.cache_read_tokens);
                if ctx > 0 {
                    self.context_tokens = Some(ctx);
                }
                if let Some(ts_ms) = parsed
                    .created_at
                    .as_deref()
                    .and_then(crate::claude::blocks::chrono_parse_iso)
                {
                    let turn_toks = parsed.input_tokens.saturating_add(parsed.output_tokens);
                    if turn_toks > 0 {
                        self.token_events.push((ts_ms, turn_toks));
                    }
                }
                let has_content = parsed
                    .content
                    .as_deref()
                    .is_some_and(|c| !c.trim().is_empty())
                    || parsed.truncated_fields.iter().any(|f| f == "content");
                if !parsed.has_tool_calls() && parsed.is_done_status() && has_content {
                    self.turn_done = true;
                    let step_tag = parsed.step_index.unwrap_or(self.line_seq);
                    self.last_turn_id = Some(format!("{cid}:{step_tag}"));
                } else {
                    self.turn_done = false;
                }
            }
            "CHECKPOINT" => {
                let ctx = parsed.input_tokens.saturating_add(parsed.cache_read_tokens);
                if ctx > 0 {
                    self.context_tokens = Some(ctx);
                }
            }
            "USER_INPUT" | "GENERIC" | "SYSTEM_MESSAGE" | "ERROR_MESSAGE" => {
                self.turn_done = false;
            }
            _ => {}
        }
    }
}

fn build_snapshot(root: &Path, cid: &str, path: &Path, cwd: &str) -> Option<AgySession> {
    let (mut file, len) = crate::open_regular_readonly(path, TRANSCRIPT_MAX_BYTES)?;
    let offset = if len <= TAIL_THRESHOLD_BYTES {
        0
    } else {
        len.saturating_sub(TAIL_WINDOW_BYTES)
    };
    let mut acc = scan_accum(&mut file, cid, offset)?;
    if offset > 0 && acc.clean_model.is_none() {
        let wider = len.saturating_sub(TAIL_WIDE_BYTES);
        if wider < offset {
            if let Some(w_acc) = scan_accum(&mut file, cid, wider) {
                acc = w_acc;
            }
        }
    }
    if !acc.saw_any_line {
        return None;
    }

    let (fallback_model, fallback_effort) = if acc.clean_model.is_none() || acc.effort.is_none() {
        read_settings_defaults(root)
    } else {
        (None, None)
    };
    let model = acc.clean_model.or(fallback_model);
    let effort = acc.effort.or(fallback_effort);
    let model_for_window = acc.raw_model.as_deref().or(model.as_deref());
    let context_window = match (model_for_window, acc.context_tokens) {
        (Some(m), Some(toks)) => Some(context_window_for(m, toks)),
        (Some(m), None) => Some(context_window_for(m, 0)),
        (None, Some(toks)) => Some(if toks > 200_000 { 1_048_576 } else { 200_000 }),
        (None, None) => None,
    };
    let context_used_pct = match (acc.context_tokens, context_window) {
        (Some(t), Some(w)) if w > 0 => Some(((t as f64 / w as f64) * 100.0).clamp(0.0, 100.0)),
        _ => None,
    };
    let (tokens_per_min_recent, burn_rate_level) = compute_recent_burn_rate(&acc.token_events);

    Some(AgySession {
        session_id: cid.to_string(),
        cwd: cwd.to_string(),
        model,
        effort,
        context_tokens: acc.context_tokens,
        context_window,
        context_used_pct,
        tokens_per_min_recent,
        burn_rate_level,
        turn_done: acc.turn_done,
        last_turn_id: if acc.turn_done {
            acc.last_turn_id
        } else {
            None
        },
    })
}

fn scan_accum(file: &mut std::fs::File, cid: &str, offset: u64) -> Option<AgyAccum> {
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
    let mut acc = AgyAccum::default();
    while let Ok(Some((_, oversized))) =
        crate::read_bounded_line(&mut reader, &mut buf, crate::MAX_LINE_BYTES)
    {
        if oversized {
            continue;
        }
        let line = String::from_utf8_lossy(&buf);
        acc.feed(cid, line.trim());
    }
    Some(acc)
}

pub fn read_once() -> Option<AgySession> {
    let root = agy_root()?;
    read_once_in(&root)
}

pub(crate) fn read_once_in(root: &Path) -> Option<AgySession> {
    let (cid, tp, ws) = find_latest_global_in(root)?;
    build_snapshot(root, &cid, &tp, &ws)
}

pub fn read_for_cwd(cwd: &str) -> Option<AgySession> {
    let root = agy_root()?;
    read_for_cwd_in(&root, cwd)
}

pub(crate) fn read_for_cwd_in(root: &Path, cwd: &str) -> Option<AgySession> {
    let (cid, tp, _) = find_best_for_cwd_in(root, cwd)?;
    build_snapshot(root, &cid, &tp, cwd)
}

pub fn read_for_session(cwd: &str, session_id: &str) -> Option<AgySession> {
    let root = agy_root()?;
    read_for_session_in(&root, cwd, session_id)
}

pub(crate) fn read_for_session_in(root: &Path, cwd: &str, session_id: &str) -> Option<AgySession> {
    if cwd.trim().is_empty() {
        return None;
    }
    let (tp, _) = transcript_path_for_id(root, session_id)?;
    build_snapshot(root, session_id, &tp, cwd)
}

pub fn session_age_ms(_cwd: &str, session_id: &str) -> Option<u128> {
    let root = agy_root()?;
    session_age_ms_in(&root, session_id)
}

pub(crate) fn session_age_ms_in(root: &Path, session_id: &str) -> Option<u128> {
    let (tp, _) = transcript_path_for_id(root, session_id)?;
    let meta = std::fs::symlink_metadata(&tp).ok()?;
    Some(meta.modified().ok()?.elapsed().ok()?.as_millis())
}

// ---- Cross-task clean transcript reply ----

/// 当 `transcript.jsonl` 某一步的 `content` 被标记在 `truncated_fields` 中时,
/// 按 `step_index` 从同目录 `transcript_full.jsonl` 回补完整未截断正文。
fn lookup_full_step_content(compact_path: &Path, target_step: u64) -> Option<String> {
    let full_path = compact_path.with_file_name("transcript_full.jsonl");
    let (mut file, len) = crate::open_regular_readonly(&full_path, TRANSCRIPT_MAX_BYTES)?;
    let offset = len.saturating_sub(TAIL_WIDE_BYTES);
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut reader = BufReader::new(file);
    let mut buf = Vec::with_capacity(8192);
    if offset > 0 {
        let _ = crate::read_bounded_line(&mut reader, &mut buf, crate::MAX_LINE_BYTES);
    }
    while let Ok(Some((_, oversized))) =
        crate::read_bounded_line(&mut reader, &mut buf, crate::MAX_LINE_BYTES)
    {
        if oversized {
            continue;
        }
        let line = String::from_utf8_lossy(&buf);
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(parsed) = serde_json::from_str::<AgyTranscriptLine>(trimmed) else {
            continue;
        };
        if parsed.step_index == Some(target_step) {
            return parsed
                .content
                .map(|c| c.trim().to_string())
                .filter(|c| !c.is_empty());
        }
    }
    None
}

pub fn read_reply_for_cwd(
    cwd: &str,
    session_pin: Option<&str>,
    after_marker: Option<&str>,
) -> Option<TranscriptReply> {
    let root = agy_root()?;
    read_reply_for_cwd_in(&root, cwd, session_pin, after_marker)
}

pub(crate) fn read_reply_for_cwd_in(
    root: &Path,
    cwd: &str,
    session_pin: Option<&str>,
    after_marker: Option<&str>,
) -> Option<TranscriptReply> {
    if cwd.trim().is_empty() {
        return None;
    }
    if let Some(sid) = session_pin.filter(|s| !s.is_empty()) {
        if let Some((tp, _)) = transcript_path_for_id(root, sid) {
            let pinned_reply = parse_agy_reply(sid, &tp, after_marker);
            if after_marker.is_none() {
                return pinned_reply;
            }
            if pinned_reply.as_ref().is_some_and(|r| r.saw_marker) {
                return pinned_reply;
            }
            // 目标可能通过 `/new` 或 `/clear` 切到了新对话: 若同 cwd 最新会话不同且命中 marker, 则切读新会话
            if let Some((best_cid, best_tp, _)) = find_best_for_cwd_in(root, cwd) {
                if best_cid != sid {
                    if let Some(r) = parse_agy_reply(&best_cid, &best_tp, after_marker) {
                        if r.saw_marker || pinned_reply.is_none() {
                            return Some(r);
                        }
                    }
                }
            }
            return pinned_reply;
        }
    }
    let (cid, tp, _) = find_best_for_cwd_in(root, cwd)?;
    parse_agy_reply(&cid, &tp, after_marker)
}

fn parse_agy_reply(cid: &str, path: &Path, after_marker: Option<&str>) -> Option<TranscriptReply> {
    let (mut file, len) = crate::open_regular_readonly(path, TRANSCRIPT_MAX_BYTES)?;
    let start_offset = if len <= TAIL_THRESHOLD_BYTES {
        0
    } else {
        len.saturating_sub(TAIL_WINDOW_BYTES)
    };
    if let Some(r) = scan_agy_reply(&mut file, cid, path, start_offset, after_marker) {
        if after_marker.is_none() || r.saw_marker || start_offset == 0 {
            return Some(r);
        }
    }
    if start_offset > 0 {
        let wider = len.saturating_sub(TAIL_WIDE_BYTES);
        if wider < start_offset {
            return scan_agy_reply(&mut file, cid, path, wider, after_marker);
        }
    }
    None
}

fn scan_agy_reply(
    file: &mut std::fs::File,
    cid: &str,
    compact_path: &Path,
    offset: u64,
    after_marker: Option<&str>,
) -> Option<TranscriptReply> {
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
    let mut saw_any = false;
    let mut seq: u64 = 0;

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
        let Ok(parsed) = serde_json::from_str::<AgyTranscriptLine>(trimmed) else {
            continue;
        };
        let Some(kind) = parsed.line_type.as_deref() else {
            continue;
        };
        seq += 1;

        match kind {
            "USER_INPUT" => {
                let mut marker_hit =
                    after_marker.is_some_and(|m| !m.is_empty() && trimmed.contains(m));
                if !marker_hit && after_marker.is_some() {
                    if let Some(step) = parsed
                        .step_index
                        .filter(|_| parsed.truncated_fields.iter().any(|f| f == "content"))
                    {
                        if let (Some(m), Some(full)) =
                            (after_marker, lookup_full_step_content(compact_path, step))
                        {
                            marker_hit = !m.is_empty() && full.contains(m);
                        }
                    }
                }
                if marker_hit {
                    saw_marker = true;
                    all_turn_texts.clear();
                    post_tool_texts.clear();
                    turn_done = false;
                    turn_id = None;
                    saw_any = true;
                } else if saw_marker {
                    all_turn_texts.clear();
                    post_tool_texts.clear();
                    turn_done = false;
                    turn_id = None;
                    saw_any = true;
                }
            }
            "GENERIC" | "SYSTEM_MESSAGE" | "ERROR_MESSAGE" if saw_marker => {
                post_tool_texts.clear();
                turn_done = false;
            }
            "PLANNER_RESPONSE" if saw_marker => {
                saw_any = true;
                let content_truncated = parsed.truncated_fields.iter().any(|f| f == "content");
                let text = if content_truncated {
                    parsed
                        .step_index
                        .and_then(|st| lookup_full_step_content(compact_path, st))
                        .or_else(|| {
                            parsed
                                .content
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned)
                        })
                } else {
                    parsed
                        .content
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                };

                if let Some(t) = text {
                    if all_turn_texts.last() != Some(&t) {
                        all_turn_texts.push(t.clone());
                    }
                    if post_tool_texts.last() != Some(&t) {
                        post_tool_texts.push(t);
                    }
                }

                if parsed.has_tool_calls() || !parsed.is_done_status() {
                    turn_done = false;
                    post_tool_texts.clear();
                } else if !post_tool_texts.is_empty() || content_truncated {
                    turn_done = true;
                    let step_tag = parsed.step_index.unwrap_or(seq);
                    turn_id = Some(format!("{cid}:{step_tag}"));
                }
            }
            _ => {}
        }
    }

    if !saw_any && after_marker.is_none() {
        return None;
    }
    let chosen = if !post_tool_texts.is_empty() {
        post_tool_texts.join("\n\n")
    } else {
        all_turn_texts.join("\n\n")
    };
    Some(TranscriptReply {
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

// ---- FS Watcher ----

pub fn spawn_watcher(tx: mpsc::UnboundedSender<Option<AgySession>>) {
    let _ = tx.send(read_once());

    let Some(root) = agy_root() else {
        return;
    };
    crate::spawn_dir_watcher(
        "agy session",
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
    if !matches!(
        ev.kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
    ) {
        return false;
    }
    ev.paths.iter().any(|p| {
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        matches!(
            name,
            "transcript.jsonl" | "history.jsonl" | "last_conversations.json" | "settings.json"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_transcript(root: &Path, cid: &str, lines: &str) -> PathBuf {
        let dir = root
            .join("brain")
            .join(cid)
            .join(".system_generated")
            .join("logs");
        std::fs::create_dir_all(&dir).unwrap();
        let tp = dir.join("transcript.jsonl");
        std::fs::write(&tp, lines).unwrap();
        tp
    }

    #[test]
    fn split_agy_model_and_effort_handles_slugs_and_display_names() {
        assert_eq!(
            split_agy_model_and_effort("gemini-4-neon-xhigh"),
            ("gemini-4-neon".into(), Some("xhigh".into()))
        );
        assert_eq!(
            split_agy_model_and_effort("gemini-4-hydrogen-tiered-high"),
            ("gemini-4-hydrogen".into(), Some("high".into()))
        );
        assert_eq!(
            split_agy_model_and_effort("Gemini Neon (XHigh)"),
            ("Gemini Neon".into(), Some("xhigh".into()))
        );
        assert_eq!(
            split_agy_model_and_effort("claude-opus-4-7"),
            ("claude-opus-4-7".into(), None)
        );
    }

    #[test]
    fn resolves_by_cwd_skips_internal_subagents_and_tracks_turn_completion() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("cache")).unwrap();

        // subagent 会话(mtime 更新,但 is_internal=true,必须跳过)
        std::fs::write(
            root.join("cache").join("conversation_metadata.json"),
            r#"{"conversations":{"sub-agent-1":{"is_internal":true},"main-conv-1":{"is_internal":false}}}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("cache").join("last_conversations.json"),
            r#"{"/Users/demo/proj":"main-conv-1"}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("history.jsonl"),
            r#"{"conversationId":"sub-agent-1","workspace":"/Users/demo/proj","timestamp":1790000009000}
"#,
        )
        .unwrap();

        write_transcript(
            root,
            "main-conv-1",
            concat!(
                r#"{"step_index":0,"type":"USER_INPUT","status":"DONE","created_at":"2026-12-31T10:00:00Z","content":"hello"}"#,
                "\n",
                r#"{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-31T10:00:05Z","model":"gemini-4-neon-xhigh","input_tokens":4200,"cache_read_tokens":10000,"output_tokens":300,"tool_calls":[{"name":"read_file","args":{}}]}"#,
                "\n",
                r#"{"step_index":2,"type":"GENERIC","status":"DONE","created_at":"2026-12-31T10:00:06Z","content":"ok"}"#,
                "\n",
                r#"{"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-31T10:01:05Z","model":"gemini-4-neon-xhigh","input_tokens":5000,"cache_read_tokens":14000,"output_tokens":200,"content":"All fixed!"}"#,
                "\n",
                r#"{"step_index":4,"type":"CHECKPOINT","status":"DONE","created_at":"2026-12-31T10:01:06Z","input_tokens":2000,"cache_read_tokens":18000,"output_tokens":100,"content":"summary"}"#,
                "\n",
            ),
        );
        write_transcript(
            root,
            "sub-agent-1",
            r#"{"step_index":0,"type":"PLANNER_RESPONSE","status":"DONE","model":"gemini-4-hydrogen-medium","input_tokens":100,"cache_read_tokens":0,"output_tokens":10,"content":"sub"}"#,
        );

        let snap = read_for_cwd_in(root, "/Users/demo/proj/").expect("should resolve main-conv-1");
        assert_eq!(snap.session_id, "main-conv-1");
        assert_eq!(snap.model.as_deref(), Some("gemini-4-neon"));
        assert_eq!(snap.effort.as_deref(), Some("xhigh"));
        assert_eq!(snap.context_tokens, Some(20_000));
        assert_eq!(snap.context_window, Some(1_048_576));
        assert!(snap.turn_done, "CHECKPOINT 不得冲掉已完成轮次的 turn_done");
        assert_eq!(snap.last_turn_id.as_deref(), Some("main-conv-1:3"));

        // 若最新一步为带 truncated_fields: ["tool_calls"] 的中间步骤 → turn_done 必须为 false
        write_transcript(
            root,
            "main-conv-1",
            r#"{"step_index":5,"type":"PLANNER_RESPONSE","status":"DONE","model":"gemini-4-carbon-high","input_tokens":1000,"cache_read_tokens":2000,"output_tokens":50,"truncated_fields":["tool_calls"]}"#,
        );
        let running = read_for_cwd_in(root, "/Users/demo/proj").unwrap();
        assert!(!running.turn_done);
        assert!(running.last_turn_id.is_none());
    }

    #[test]
    fn read_reply_for_cwd_supports_after_marker_and_full_transcript_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("cache")).unwrap();
        std::fs::write(
            root.join("cache").join("last_conversations.json"),
            r#"{"/Users/demo/api":"conv-api"}"#,
        )
        .unwrap();

        let tp = write_transcript(
            root,
            "conv-api",
            concat!(
                r#"{"step_index":0,"type":"USER_INPUT","status":"DONE","content":"earlier prompt"}"#,
                "\n",
                r#"{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","content":"earlier answer"}"#,
                "\n",
                r#"{"step_index":2,"type":"USER_INPUT","status":"DONE","content":"[VibeTerm cross-task request [vt#agy7]]: check schema"}"#,
                "\n",
                r#"{"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","content":"Let me read schema.rs","tool_calls":[{"name":"read_file"}]}"#,
                "\n",
                r#"{"step_index":4,"type":"GENERIC","status":"DONE","content":"struct Order"}"#,
                "\n",
                r#"{"step_index":5,"type":"PLANNER_RESPONSE","status":"DONE","content":"truncated...","truncated_fields":["content"]}"#,
                "\n",
            ),
        );
        std::fs::write(
            tp.with_file_name("transcript_full.jsonl"),
            r#"{"step_index":5,"type":"PLANNER_RESPONSE","status":"DONE","content":"Full untruncated schema answer: use `order_id: String`."}"#,
        )
        .unwrap();

        let miss = read_reply_for_cwd_in(root, "/Users/demo/api", None, Some("vt#other")).unwrap();
        assert!(!miss.saw_marker);
        assert!(!miss.turn_done);

        let hit = read_reply_for_cwd_in(root, "/Users/demo/api", None, Some("vt#agy7")).unwrap();
        assert!(hit.saw_marker);
        assert!(hit.turn_done);
        assert_eq!(hit.turn_id.as_deref(), Some("conv-api:5"));
        assert_eq!(
            hit.text,
            "Full untruncated schema answer: use `order_id: String`."
        );

        // 旧 pin 会话未收到新 marker(例如目标执行 `/new`), 自动回退到同 cwd 最新会话并命中
        let old_mtime = std::time::SystemTime::now() - std::time::Duration::from_secs(10);
        let _ = std::fs::File::options()
            .write(true)
            .open(&tp)
            .and_then(|f| f.set_modified(old_mtime));
        std::fs::write(
            root.join("cache").join("last_conversations.json"),
            r#"{"/Users/demo/api":"conv-api-v2"}"#,
        )
        .unwrap();
        let _ = write_transcript(
            root,
            "conv-api-v2",
            concat!(
                r#"{"step_index":0,"type":"USER_INPUT","status":"DONE","content":"[VibeTerm cross-task request [vt#agy9]]: after new"}"#,
                "\n",
                r#"{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","content":"Fresh agy conversation reply."}"#,
                "\n",
            ),
        );
        let switched =
            read_reply_for_cwd_in(root, "/Users/demo/api", Some("conv-api"), Some("vt#agy9"))
                .expect("stale agy pin should fall back to newest conversation containing marker");
        assert!(switched.saw_marker);
        assert!(switched.turn_done);
        assert_eq!(switched.text, "Fresh agy conversation reply.");
    }

    #[test]
    fn rejects_traversal_ids_and_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(transcript_path_for_id(root, "../evil").is_none());
        assert!(transcript_path_for_id(root, "-flag").is_none());
        assert!(transcript_path_for_id(root, "a/b").is_none());

        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            let real_tp = write_transcript(
                outside.path(),
                "real-conv",
                r#"{"step_index":0,"type":"PLANNER_RESPONSE","status":"DONE","content":"secret"}"#,
            );
            let logs_dir = root
                .join("brain")
                .join("sym-conv")
                .join(".system_generated")
                .join("logs");
            std::fs::create_dir_all(&logs_dir).unwrap();
            std::os::unix::fs::symlink(&real_tp, logs_dir.join("transcript.jsonl")).unwrap();
            assert!(
                transcript_path_for_id(root, "sym-conv").is_none(),
                "symlink transcript.jsonl must be rejected"
            );
        }
    }
}
