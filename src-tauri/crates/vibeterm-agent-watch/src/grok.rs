//! xAI Grok CLI (`grok` / Grok Build) 只读会话与对话监听。
//!
//! 只读数据源 (`$GROK_HOME` 或 `~/.grok/`):
//!   - `active_sessions.json`: `[{ "session_id": "...", "pid": ..., "cwd": "..." }]`
//!   - `sessions/<url-encoded-cwd>/<session-id>/`:
//!     - `summary.json`: `{ "info": { "id": "...", "cwd": "..." }, "current_model_id": "grok-4.5" }`
//!     - `signals.json`: `{ "turnCount": 2, "contextWindowUsage": 6, "contextTokensUsed"?: ..., "contextWindowTokens"?: ... }`
//!     - `chat_history.jsonl`: `{ "type": "user"|"assistant", "content": ..., "model_id": "...", "reasoning_effort": "high" }`
//!     - `updates.jsonl`: ACP 更新流(`user_message_chunk` / `agent_message_chunk` / `tool_call` / `turn_completed`)
//!     - `events.jsonl`: 生命周期事件兜底(`turn_started` / `turn_ended`)
//!
//! 红线:
//!   - **严格只读**: 从不写入 `~/.grok` 下任何字节;
//!   - **零凭据接触**: 绝不读取 `auth.json`、`auth.json.*` 或 `unified-install-secret`。

use std::collections::HashMap;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use notify::{Event, EventKind, RecursiveMode};
use serde::Deserialize;
use tokio::sync::mpsc;

use crate::{cwds_match, is_safe_session_id, is_unc_or_device_path, GrokSession, TranscriptReply};

const SMALL_JSON_MAX_BYTES: u64 = 4 * 1024 * 1024;
const JSONL_MAX_BYTES: u64 = 64 * 1024 * 1024;
const TAIL_THRESHOLD_BYTES: u64 = 2 * 1024 * 1024;
const TAIL_WINDOW_BYTES: u64 = 2 * 1024 * 1024;
const TAIL_WIDE_BYTES: u64 = 8 * 1024 * 1024;

pub fn grok_root() -> Option<PathBuf> {
    if let Ok(custom) = std::env::var("GROK_HOME") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() && !is_unc_or_device_path(trimmed) {
            let p = PathBuf::from(trimmed);
            if p.is_absolute() {
                return Some(p);
            }
        }
    }
    Some(dirs::home_dir()?.join(".grok"))
}

pub fn sessions_root() -> Option<PathBuf> {
    Some(grok_root()?.join("sessions"))
}

/// 按 RFC 3986 unreserved 字符集对工作目录做百分号编码(与 Grok `~/.grok/sessions/<encoded-cwd>` 一致:
/// `/Users/mt` → `%2FUsers%2Fmt`, `C:\Users\demo` → `C%3A%5CUsers%5Cdemo`)。
pub(crate) fn percent_encode_cwd(cwd: &str) -> String {
    let mut out = String::with_capacity(cwd.len() + 16);
    for &b in cwd.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

/// 百分号解码目录名(如 `%2FUsers%2Fmt` → `/Users/mt`)。非法 UTF-8 序列用替换符安全容错。
pub(crate) fn percent_decode_str(encoded: &str) -> String {
    let bytes = encoded.as_bytes();
    let mut raw = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                raw.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        raw.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&raw).into_owned()
}

fn read_json_bounded<T: serde::de::DeserializeOwned>(path: &Path, max_bytes: u64) -> Option<T> {
    let (mut file, len) = crate::open_regular_readonly(path, max_bytes)?;
    let mut bytes = Vec::with_capacity(len as usize);
    file.read_to_end(&mut bytes).ok()?;
    serde_json::from_slice(&bytes).ok()
}

#[derive(Deserialize)]
struct ActiveSessionEntry {
    session_id: String,
    cwd: String,
}

/// 读取 `active_sessions.json` 中仍然活跃的 `cwd -> session_id` 提示。
fn load_active_sessions(grok_home: &Path) -> Vec<ActiveSessionEntry> {
    let p = grok_home.join("active_sessions.json");
    read_json_bounded::<Vec<ActiveSessionEntry>>(&p, SMALL_JSON_MAX_BYTES)
        .unwrap_or_default()
        .into_iter()
        .filter(|e| is_safe_session_id(&e.session_id) && !e.cwd.is_empty())
        .collect()
}

/// 计算单个 `<session-dir>` 的最新修改时间(毫秒)与有效性:
/// 目录本身必须是非 symlink 的常规目录,且至少包含 `summary.json`/`updates.jsonl`/`chat_history.jsonl`/`events.jsonl` 之一。
fn session_dir_mtime_ms(session_dir: &Path) -> Option<i64> {
    let meta = std::fs::symlink_metadata(session_dir).ok()?;
    if !meta.file_type().is_dir() {
        return None;
    }
    let mut best: Option<i64> = None;
    for name in [
        "updates.jsonl",
        "chat_history.jsonl",
        "signals.json",
        "summary.json",
        "events.jsonl",
    ] {
        let p = session_dir.join(name);
        let Ok(fm) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        if !fm.file_type().is_file() {
            continue;
        }
        let mtime = fm
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|d| i64::try_from(d.as_millis()).ok())
            .unwrap_or(0);
        best = Some(best.map_or(mtime, |b| b.max(mtime)));
    }
    best
}

/// 在 `<grok_home>/sessions/` 下定位与 `cwd` 匹配的所有编码目录(拒绝 symlink)。
fn matching_cwd_buckets(sessions_dir: &Path, cwd: &str) -> Vec<PathBuf> {
    if cwd.trim().is_empty() {
        return Vec::new();
    }
    let Ok(root_meta) = std::fs::symlink_metadata(sessions_dir) else {
        return Vec::new();
    };
    if !root_meta.file_type().is_dir() {
        return Vec::new();
    }

    let mut out: Vec<PathBuf> = Vec::new();
    let norm = crate::normalize_cwd_str(cwd);
    for candidate in [cwd, norm.as_str()] {
        if candidate.is_empty() {
            continue;
        }
        let enc = percent_encode_cwd(candidate);
        let dir = sessions_dir.join(&enc);
        if std::fs::symlink_metadata(&dir)
            .map(|m| m.file_type().is_dir())
            .unwrap_or(false)
            && !out.contains(&dir)
        {
            out.push(dir);
        }
    }

    // 扫描同级编码目录(兼容大小写差异、软链接真实路径如 /tmp -> /private/tmp、Windows 正反斜杠编码差异)
    if let Ok(rd) = std::fs::read_dir(sessions_dir) {
        for ent in rd.flatten() {
            if !ent.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let p = ent.path();
            if out.contains(&p) {
                continue;
            }
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let decoded = percent_decode_str(name);
            if cwds_match(&decoded, cwd) {
                out.push(p);
            }
        }
    }
    out
}

/// 为指定 `cwd` 找到最佳 `(session_id, session_dir)`:
/// 优先选用 `mtime` 最新的合法会话;若 `active_sessions.json` 中存在同 `cwd` 且目录已创建的会话,
/// 给其附加微弱的新鲜度保底(刚启动尚未写首轮消息时也能立即命中)。
fn find_best_session_dir_for_cwd(grok_home: &Path, cwd: &str) -> Option<(String, PathBuf)> {
    let sessions_dir = grok_home.join("sessions");
    let buckets = matching_cwd_buckets(&sessions_dir, cwd);
    if buckets.is_empty() {
        return None;
    }
    let active_ids: Vec<String> = load_active_sessions(grok_home)
        .into_iter()
        .filter(|e| cwds_match(&e.cwd, cwd))
        .map(|e| e.session_id)
        .collect();

    let mut best: Option<(String, PathBuf, i64, bool)> = None;
    for bucket in buckets {
        let Ok(rd) = std::fs::read_dir(&bucket) else {
            continue;
        };
        for ent in rd.flatten() {
            if !ent.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let sid = ent.file_name().to_string_lossy().into_owned();
            if !is_safe_session_id(&sid) {
                continue;
            }
            let sdir = ent.path();
            let Some(mtime) = session_dir_mtime_ms(&sdir) else {
                continue;
            };
            let is_active = active_ids.contains(&sid);
            let replace = match &best {
                None => true,
                Some((_, _, bm, b_active)) => {
                    if is_active != *b_active && (mtime - *bm).abs() <= 5_000 {
                        is_active
                    } else {
                        mtime > *bm
                    }
                }
            };
            if replace {
                best = Some((sid, sdir, mtime, is_active));
            }
        }
    }
    best.map(|(sid, dir, _, _)| (sid, dir))
}

fn find_specific_session_dir(
    grok_home: &Path,
    cwd: &str,
    session_id: &str,
) -> Option<(PathBuf, i64)> {
    if !is_safe_session_id(session_id) {
        return None;
    }
    let sessions_dir = grok_home.join("sessions");
    for bucket in matching_cwd_buckets(&sessions_dir, cwd) {
        let candidate = bucket.join(session_id);
        if let Some(mtime) = session_dir_mtime_ms(&candidate) {
            return Some((candidate, mtime));
        }
    }
    None
}

fn find_latest_global_session(grok_home: &Path) -> Option<(String, PathBuf, String)> {
    let sessions_dir = grok_home.join("sessions");
    let Ok(rd) = std::fs::read_dir(&sessions_dir) else {
        return None;
    };
    let mut best: Option<(String, PathBuf, String, i64)> = None;
    for bucket_ent in rd.flatten() {
        if !bucket_ent.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let bucket_path = bucket_ent.path();
        let decoded_cwd = bucket_path
            .file_name()
            .and_then(|n| n.to_str())
            .map(percent_decode_str)
            .unwrap_or_default();
        let Ok(s_rd) = std::fs::read_dir(&bucket_path) else {
            continue;
        };
        for s_ent in s_rd.flatten() {
            if !s_ent.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let sid = s_ent.file_name().to_string_lossy().into_owned();
            if !is_safe_session_id(&sid) {
                continue;
            }
            let sdir = s_ent.path();
            let Some(mtime) = session_dir_mtime_ms(&sdir) else {
                continue;
            };
            if best.as_ref().is_none_or(|(_, _, _, bm)| mtime > *bm) {
                best = Some((sid, sdir, decoded_cwd.clone(), mtime));
            }
        }
    }
    best.map(|(sid, sdir, cwd, _)| (sid, sdir, cwd))
}

// ---- Session 文件解析 ----

#[derive(Deserialize, Default)]
struct SummaryFile {
    #[serde(default)]
    info: Option<SummaryInfo>,
    #[serde(default)]
    current_model_id: Option<String>,
}

#[derive(Deserialize, Default)]
struct SummaryInfo {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
}

#[derive(Deserialize, Default)]
struct SignalsFile {
    #[serde(rename = "turnCount", default)]
    turn_count: Option<u64>,
    #[serde(rename = "contextWindowUsage", default)]
    context_window_usage: Option<f64>,
    #[serde(rename = "contextTokensUsed", default)]
    context_tokens_used: Option<u64>,
    #[serde(rename = "contextWindowTokens", default)]
    context_window_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct ChatHistoryLine {
    #[serde(rename = "type")]
    line_type: Option<String>,
    #[serde(default)]
    model_id: Option<String>,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    content: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct UpdateEnvelope {
    #[serde(default)]
    params: Option<UpdateParams>,
}

#[derive(Deserialize)]
struct UpdateParams {
    #[serde(default)]
    update: Option<SessionUpdateObj>,
    #[serde(rename = "_meta", default)]
    outer_meta: Option<HashMap<String, serde_json::Value>>,
}

#[derive(Deserialize)]
struct SessionUpdateObj {
    #[serde(rename = "sessionUpdate", default)]
    session_update: Option<String>,
    #[serde(default)]
    prompt_id: Option<String>,
    #[serde(default)]
    stop_reason: Option<String>,
    #[serde(default)]
    content: Option<serde_json::Value>,
    #[serde(rename = "_meta", default)]
    meta: Option<HashMap<String, serde_json::Value>>,
}

#[derive(Deserialize)]
struct EventLine {
    #[serde(default)]
    ts: Option<String>,
    #[serde(rename = "type", default)]
    event_type: Option<String>,
    #[serde(default)]
    model_id: Option<String>,
    #[serde(default)]
    outcome: Option<String>,
}

pub fn context_window_for(model: &str, observed_tokens: u64) -> u64 {
    let lower = model.trim().to_ascii_lowercase();
    let base = if lower.contains("fast") && observed_tokens > 256_000 {
        2_000_000
    } else if lower.starts_with("grok-3") {
        131_072
    } else {
        // Grok README 默认 context_window = 256000 (grok-4.x / grok-build)
        256_000
    };
    if observed_tokens > base {
        if observed_tokens <= 500_000 {
            500_000
        } else {
            2_000_000
        }
    } else {
        base
    }
}

fn scan_chat_history_tail(path: &Path) -> (Option<String>, Option<String>) {
    let Some((mut file, len)) = crate::open_regular_readonly(path, JSONL_MAX_BYTES) else {
        return (None, None);
    };
    let offset = if len <= TAIL_THRESHOLD_BYTES {
        0
    } else {
        len.saturating_sub(TAIL_WINDOW_BYTES)
    };
    if file.seek(SeekFrom::Start(offset)).is_err() {
        return (None, None);
    }
    let mut reader = BufReader::new(file);
    let mut buf = Vec::with_capacity(8192);
    if offset > 0 {
        let _ = crate::read_bounded_line(&mut reader, &mut buf, crate::MAX_LINE_BYTES);
    }
    let mut model: Option<String> = None;
    let mut effort: Option<String> = None;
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
        let Ok(parsed) = serde_json::from_str::<ChatHistoryLine>(trimmed) else {
            continue;
        };
        if parsed.line_type.as_deref() == Some("assistant") {
            if let Some(m) = parsed.model_id.filter(|s| !s.is_empty()) {
                model = Some(m);
            }
            if let Some(e) = parsed.reasoning_effort.filter(|s| !s.is_empty()) {
                effort = Some(e.to_ascii_lowercase());
            }
        }
    }
    (model, effort)
}

/// 从 `updates.jsonl` 尾部解析 `(saw_turn_event, turn_done, last_turn_id, model_hint)`。
fn scan_updates_turn_state(path: &Path, sid: &str) -> (bool, bool, Option<String>, Option<String>) {
    let Some((mut file, len)) = crate::open_regular_readonly(path, JSONL_MAX_BYTES) else {
        return (false, false, None, None);
    };
    let offset = if len <= TAIL_THRESHOLD_BYTES {
        0
    } else {
        len.saturating_sub(TAIL_WINDOW_BYTES)
    };
    if file.seek(SeekFrom::Start(offset)).is_err() {
        return (false, false, None, None);
    }
    let mut reader = BufReader::new(file);
    let mut buf = Vec::with_capacity(8192);
    if offset > 0 {
        let _ = crate::read_bounded_line(&mut reader, &mut buf, crate::MAX_LINE_BYTES);
    }

    let mut saw_any = false;
    let mut turn_done = false;
    let mut turn_id: Option<String> = None;
    let mut model_hint: Option<String> = None;
    let mut seq: u64 = 0;

    while let Ok(Some((_, oversized))) =
        crate::read_bounded_line(&mut reader, &mut buf, crate::MAX_LINE_BYTES)
    {
        if oversized {
            continue;
        }
        let line = String::from_utf8_lossy(&buf);
        let trimmed = line.trim();
        if !trimmed.starts_with('{') || !trimmed.contains("\"sessionUpdate\"") {
            continue;
        }
        let Ok(env) = serde_json::from_str::<UpdateEnvelope>(trimmed) else {
            continue;
        };
        let Some(params) = env.params else { continue };
        let Some(upd) = params.update else { continue };
        let Some(kind) = upd.session_update.as_deref() else {
            continue;
        };
        seq += 1;

        if let Some(m) = upd
            .meta
            .as_ref()
            .and_then(|m| m.get("modelId"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            model_hint = Some(m.to_string());
        }

        match kind {
            "turn_completed" => {
                saw_any = true;
                let ok_stop = upd
                    .stop_reason
                    .as_deref()
                    .map(|sr| sr == "end_turn" || sr == "stop")
                    .unwrap_or(true);
                if ok_stop {
                    turn_done = true;
                    let ev_id = params
                        .outer_meta
                        .as_ref()
                        .and_then(|m| m.get("eventId"))
                        .and_then(|v| v.as_str())
                        .map(str::to_owned);
                    turn_id = upd
                        .prompt_id
                        .filter(|s| !s.is_empty())
                        .or(ev_id)
                        .or_else(|| Some(format!("{sid}:{seq}")));
                } else {
                    turn_done = false;
                }
            }
            "user_message_chunk"
            | "agent_thought_chunk"
            | "agent_message_chunk"
            | "tool_call"
            | "tool_call_update" => {
                saw_any = true;
                turn_done = false;
            }
            _ => {}
        }
    }
    (saw_any, turn_done, turn_id, model_hint)
}

/// 当 `updates.jsonl` 不存在或无有效事件时,用 `events.jsonl` 的 `turn_started` / `turn_ended` 兜底。
fn scan_events_turn_state(path: &Path, sid: &str) -> (bool, Option<String>, Option<String>) {
    let Some((mut file, len)) = crate::open_regular_readonly(path, JSONL_MAX_BYTES) else {
        return (false, None, None);
    };
    let offset = if len <= TAIL_THRESHOLD_BYTES {
        0
    } else {
        len.saturating_sub(TAIL_WINDOW_BYTES)
    };
    if file.seek(SeekFrom::Start(offset)).is_err() {
        return (false, None, None);
    }
    let mut reader = BufReader::new(file);
    let mut buf = Vec::with_capacity(8192);
    if offset > 0 {
        let _ = crate::read_bounded_line(&mut reader, &mut buf, crate::MAX_LINE_BYTES);
    }

    let mut turn_done = false;
    let mut turn_id: Option<String> = None;
    let mut model_hint: Option<String> = None;
    let mut seq: u64 = 0;

    while let Ok(Some((_, oversized))) =
        crate::read_bounded_line(&mut reader, &mut buf, crate::MAX_LINE_BYTES)
    {
        if oversized {
            continue;
        }
        let line = String::from_utf8_lossy(&buf);
        let trimmed = line.trim();
        if !trimmed.starts_with('{')
            || !(trimmed.contains("\"turn_started\"")
                || trimmed.contains("\"turn_ended\"")
                || trimmed.contains("\"loop_started\""))
        {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<EventLine>(trimmed) else {
            continue;
        };
        seq += 1;
        match ev.event_type.as_deref() {
            Some("turn_started") => {
                turn_done = false;
                if let Some(m) = ev.model_id.filter(|s| !s.is_empty()) {
                    model_hint = Some(m);
                }
            }
            Some("loop_started") => {
                turn_done = false;
            }
            Some("turn_ended") => {
                let completed = ev
                    .outcome
                    .as_deref()
                    .map(|o| o.eq_ignore_ascii_case("completed"))
                    .unwrap_or(true);
                if completed {
                    turn_done = true;
                    turn_id = ev
                        .ts
                        .filter(|s| !s.is_empty())
                        .or_else(|| Some(format!("{sid}:ev{seq}")));
                } else {
                    turn_done = false;
                }
            }
            _ => {}
        }
    }
    (turn_done, turn_id, model_hint)
}

fn build_snapshot(sid: &str, session_dir: &Path, cwd_fallback: &str) -> Option<GrokSession> {
    session_dir_mtime_ms(session_dir)?;
    let summary =
        read_json_bounded::<SummaryFile>(&session_dir.join("summary.json"), SMALL_JSON_MAX_BYTES)
            .unwrap_or_default();
    let signals =
        read_json_bounded::<SignalsFile>(&session_dir.join("signals.json"), SMALL_JSON_MAX_BYTES)
            .unwrap_or_default();

    let (chat_model, effort) = scan_chat_history_tail(&session_dir.join("chat_history.jsonl"));
    let (saw_updates, upd_done, upd_turn_id, upd_model) =
        scan_updates_turn_state(&session_dir.join("updates.jsonl"), sid);
    let (turn_done, raw_turn_id, ev_model) = if saw_updates {
        (upd_done, upd_turn_id, None)
    } else {
        scan_events_turn_state(&session_dir.join("events.jsonl"), sid)
    };

    let resolved_sid = summary
        .info
        .as_ref()
        .and_then(|i| i.id.clone())
        .filter(|id| is_safe_session_id(id))
        .unwrap_or_else(|| sid.to_string());
    let resolved_cwd = summary
        .info
        .and_then(|i| i.cwd)
        .filter(|c| !c.is_empty())
        .unwrap_or_else(|| cwd_fallback.to_string());
    let model = chat_model
        .or(summary.current_model_id.filter(|s| !s.is_empty()))
        .or(upd_model)
        .or(ev_model);

    let context_tokens = signals.context_tokens_used.filter(|&v| v > 0);
    let context_window = signals
        .context_window_tokens
        .filter(|&v| v > 0)
        .or_else(|| match (model.as_deref(), context_tokens) {
            (Some(m), Some(t)) => Some(context_window_for(m, t)),
            (Some(m), None) if signals.context_window_usage.is_some() => {
                Some(context_window_for(m, 0))
            }
            _ => None,
        });
    let context_used_pct = signals
        .context_window_usage
        .map(|p| p.clamp(0.0, 100.0))
        .or_else(|| match (context_tokens, context_window) {
            (Some(t), Some(w)) if w > 0 => Some(((t as f64 / w as f64) * 100.0).clamp(0.0, 100.0)),
            _ => None,
        });

    Some(GrokSession {
        session_id: resolved_sid,
        cwd: resolved_cwd,
        model,
        effort,
        context_tokens,
        context_window,
        context_used_pct,
        turn_count: signals.turn_count,
        turn_done,
        last_turn_id: if turn_done { raw_turn_id } else { None },
    })
}

pub fn read_once() -> Option<GrokSession> {
    let root = grok_root()?;
    read_once_in(&root)
}

pub(crate) fn read_once_in(grok_home: &Path) -> Option<GrokSession> {
    let (sid, sdir, cwd) = find_latest_global_session(grok_home)?;
    build_snapshot(&sid, &sdir, &cwd)
}

pub fn read_for_cwd(cwd: &str) -> Option<GrokSession> {
    let root = grok_root()?;
    read_for_cwd_in(&root, cwd)
}

pub(crate) fn read_for_cwd_in(grok_home: &Path, cwd: &str) -> Option<GrokSession> {
    let (sid, sdir) = find_best_session_dir_for_cwd(grok_home, cwd)?;
    build_snapshot(&sid, &sdir, cwd)
}

pub fn read_for_session(cwd: &str, session_id: &str) -> Option<GrokSession> {
    let root = grok_root()?;
    read_for_session_in(&root, cwd, session_id)
}

pub(crate) fn read_for_session_in(
    grok_home: &Path,
    cwd: &str,
    session_id: &str,
) -> Option<GrokSession> {
    let (sdir, _) = find_specific_session_dir(grok_home, cwd, session_id)?;
    build_snapshot(session_id, &sdir, cwd)
}

pub fn session_age_ms(cwd: &str, session_id: &str) -> Option<u128> {
    let root = grok_root()?;
    session_age_ms_in(&root, cwd, session_id)
}

pub(crate) fn session_age_ms_in(grok_home: &Path, cwd: &str, session_id: &str) -> Option<u128> {
    let (_, mtime_ms) = find_specific_session_dir(grok_home, cwd, session_id)?;
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis() as i64;
    Some(now_ms.saturating_sub(mtime_ms).max(0) as u128)
}

// ---- Cross-task clean transcript reply ----

fn extract_grok_content_text(val: &serde_json::Value) -> String {
    if let Some(s) = val.as_str() {
        return s.trim().to_string();
    }
    if let Some(arr) = val.as_array() {
        let mut parts = Vec::new();
        for item in arr {
            if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                let trimmed = t.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed.to_string());
                }
            }
        }
        return parts.join("\n\n");
    }
    if let Some(t) = val.get("text").and_then(|v| v.as_str()) {
        return t.trim().to_string();
    }
    String::new()
}

pub fn read_reply_for_cwd(
    cwd: &str,
    session_pin: Option<&str>,
    after_marker: Option<&str>,
) -> Option<TranscriptReply> {
    let root = grok_root()?;
    read_reply_for_cwd_in(&root, cwd, session_pin, after_marker)
}

pub(crate) fn read_reply_for_cwd_in(
    grok_home: &Path,
    cwd: &str,
    session_pin: Option<&str>,
    after_marker: Option<&str>,
) -> Option<TranscriptReply> {
    if let Some(pin) = session_pin.filter(|s| !s.is_empty()) {
        if let Some((dir, _)) = find_specific_session_dir(grok_home, cwd, pin) {
            let pinned_reply = parse_grok_reply(pin, &dir, after_marker);
            if after_marker.is_none() {
                return pinned_reply;
            }
            if pinned_reply.as_ref().is_some_and(|r| r.saw_marker) {
                return pinned_reply;
            }
            // 目标可能通过 `/clear` 或 `/new` 切到了新会话: 若同 cwd 最新会话不同且命中 marker, 则切读新会话
            if let Some((best_sid, best_dir)) = find_best_session_dir_for_cwd(grok_home, cwd) {
                if best_sid != pin {
                    if let Some(r) = parse_grok_reply(&best_sid, &best_dir, after_marker) {
                        if r.saw_marker || pinned_reply.is_none() {
                            return Some(r);
                        }
                    }
                }
            }
            return pinned_reply;
        }
    }
    let (sid, sdir) = find_best_session_dir_for_cwd(grok_home, cwd)?;
    parse_grok_reply(&sid, &sdir, after_marker)
}

fn parse_grok_reply(
    sid: &str,
    session_dir: &Path,
    after_marker: Option<&str>,
) -> Option<TranscriptReply> {
    // 1) 优先结合 updates.jsonl(含实时 user_message_chunk / agent_message_chunk / turn_completed)
    let upd_rep = scan_reply_from_updates(&session_dir.join("updates.jsonl"), sid, after_marker);
    // 2) 同时读 chat_history.jsonl 中的完整 assistant Markdown(更整洁,无流式分块边界问题)
    let chat_rep =
        scan_reply_from_chat_history(&session_dir.join("chat_history.jsonl"), after_marker);

    match (upd_rep, chat_rep) {
        (Some(mut u), Some((chat_saw, chat_text))) => {
            if chat_saw && !chat_text.is_empty() {
                u.text = chat_text;
                u.saw_marker = true;
            }
            Some(u)
        }
        (Some(u), None) => Some(u),
        (None, Some((chat_saw, chat_text))) => {
            let (ev_done, ev_turn_id, _) =
                scan_events_turn_state(&session_dir.join("events.jsonl"), sid);
            let done = ev_done && !chat_text.is_empty();
            Some(TranscriptReply {
                text: chat_text,
                turn_done: if after_marker.is_some() && !chat_saw {
                    false
                } else {
                    done
                },
                turn_id: if done { ev_turn_id } else { None },
                saw_marker: if after_marker.is_some() {
                    chat_saw
                } else {
                    true
                },
            })
        }
        (None, None) => None,
    }
}

fn scan_reply_from_chat_history(path: &Path, after_marker: Option<&str>) -> Option<(bool, String)> {
    let (mut file, len) = crate::open_regular_readonly(path, JSONL_MAX_BYTES)?;
    let offset = if len <= TAIL_THRESHOLD_BYTES {
        0
    } else {
        len.saturating_sub(TAIL_WIDE_BYTES)
    };
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut reader = BufReader::new(file);
    let mut buf = Vec::with_capacity(8192);
    if offset > 0 {
        let _ = crate::read_bounded_line(&mut reader, &mut buf, crate::MAX_LINE_BYTES);
    }

    let mut saw_marker = after_marker.is_none();
    let mut latest_assistant = String::new();
    let mut saw_any = false;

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
        let Ok(parsed) = serde_json::from_str::<ChatHistoryLine>(trimmed) else {
            continue;
        };
        match parsed.line_type.as_deref() {
            Some("user") => {
                let text = parsed
                    .content
                    .as_ref()
                    .map(extract_grok_content_text)
                    .unwrap_or_default();
                let hit = after_marker.is_some_and(|m| !m.is_empty() && text.contains(m));
                if hit {
                    saw_marker = true;
                    latest_assistant.clear();
                    saw_any = true;
                } else if saw_marker {
                    latest_assistant.clear();
                    saw_any = true;
                }
            }
            Some("assistant") if saw_marker => {
                if let Some(c) = parsed.content.as_ref() {
                    let text = extract_grok_content_text(c);
                    if !text.is_empty() {
                        latest_assistant = text;
                        saw_any = true;
                    }
                }
            }
            _ => {}
        }
    }

    if !saw_any && after_marker.is_none() {
        return None;
    }
    Some((saw_marker, latest_assistant))
}

fn scan_reply_from_updates(
    path: &Path,
    sid: &str,
    after_marker: Option<&str>,
) -> Option<TranscriptReply> {
    let (mut file, len) = crate::open_regular_readonly(path, JSONL_MAX_BYTES)?;
    let offset = if len <= TAIL_THRESHOLD_BYTES {
        0
    } else {
        len.saturating_sub(TAIL_WIDE_BYTES)
    };
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut reader = BufReader::new(file);
    let mut buf = Vec::with_capacity(8192);
    if offset > 0 {
        let _ = crate::read_bounded_line(&mut reader, &mut buf, crate::MAX_LINE_BYTES);
    }

    let mut saw_marker = after_marker.is_none();
    let mut user_accumulator = String::new();
    let mut agent_chunks = String::new();
    let mut in_user_msg = false;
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
        if !trimmed.starts_with('{') || !trimmed.contains("\"sessionUpdate\"") {
            continue;
        }
        let Ok(env) = serde_json::from_str::<UpdateEnvelope>(trimmed) else {
            continue;
        };
        let Some(params) = env.params else { continue };
        let Some(upd) = params.update else { continue };
        let Some(kind) = upd.session_update.as_deref() else {
            continue;
        };
        seq += 1;

        match kind {
            "user_message_chunk" => {
                if !in_user_msg {
                    in_user_msg = true;
                    user_accumulator.clear();
                    if saw_marker {
                        agent_chunks.clear();
                        turn_done = false;
                        turn_id = None;
                    }
                }
                if let Some(c) = upd.content.as_ref() {
                    if let Some(s) = c.get("text").and_then(|v| v.as_str()) {
                        user_accumulator.push_str(s);
                    }
                }
                if after_marker.is_some_and(|m| !m.is_empty() && user_accumulator.contains(m)) {
                    saw_marker = true;
                    agent_chunks.clear();
                    turn_done = false;
                    turn_id = None;
                    saw_any = true;
                }
            }
            "agent_message_chunk" => {
                in_user_msg = false;
                if saw_marker {
                    saw_any = true;
                    turn_done = false;
                    if let Some(c) = upd.content.as_ref() {
                        if let Some(s) = c.get("text").and_then(|v| v.as_str()) {
                            agent_chunks.push_str(s);
                        }
                    }
                }
            }
            "tool_call" | "tool_call_update" | "agent_thought_chunk" => {
                in_user_msg = false;
                if saw_marker {
                    // 工具调用后的新一轮文字优先作为最终结论
                    if kind == "tool_call" {
                        agent_chunks.clear();
                    }
                    turn_done = false;
                }
            }
            "turn_completed" => {
                in_user_msg = false;
                if saw_marker {
                    saw_any = true;
                    let ok_stop = upd
                        .stop_reason
                        .as_deref()
                        .map(|sr| sr == "end_turn" || sr == "stop")
                        .unwrap_or(true);
                    turn_done = ok_stop;
                    if ok_stop {
                        let ev_id = params
                            .outer_meta
                            .as_ref()
                            .and_then(|m| m.get("eventId"))
                            .and_then(|v| v.as_str())
                            .map(str::to_owned);
                        turn_id = upd
                            .prompt_id
                            .filter(|s| !s.is_empty())
                            .or(ev_id)
                            .or_else(|| Some(format!("{sid}:{seq}")));
                    }
                }
            }
            _ => {}
        }
    }

    if !saw_any && after_marker.is_none() {
        return None;
    }
    Some(TranscriptReply {
        text: agent_chunks.trim().to_string(),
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

pub fn spawn_watcher(tx: mpsc::UnboundedSender<Option<GrokSession>>) {
    let _ = tx.send(read_once());

    let Some(root) = sessions_root() else {
        return;
    };
    crate::spawn_dir_watcher(
        "grok session",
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
        matches!(
            p.file_name().and_then(|n| n.to_str()),
            Some(
                "summary.json"
                    | "signals.json"
                    | "updates.jsonl"
                    | "chat_history.jsonl"
                    | "events.jsonl"
            )
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_grok_session_dir(grok_home: &Path, cwd: &str, sid: &str) -> PathBuf {
        let dir = grok_home
            .join("sessions")
            .join(percent_encode_cwd(cwd))
            .join(sid);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn percent_encode_and_decode_roundtrip_unix_windows_and_cjk() {
        for p in [
            "/Users/mt/dev/VibeTerm",
            "/Users/mt/短剧项目/a2",
            r"C:\Users\Alice\My Project",
        ] {
            let enc = percent_encode_cwd(p);
            assert!(!enc.contains('/'));
            assert!(!enc.contains('\\'));
            assert_eq!(percent_decode_str(&enc), p);
        }
        assert_eq!(percent_encode_cwd("/Users/mt"), "%2FUsers%2Fmt");
    }

    #[test]
    fn parses_grok_session_summary_signals_effort_and_turn_completion() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let sdir = create_grok_session_dir(home, "/Users/demo/repo", "019f4802-aaaa-bbbb");

        std::fs::write(
            sdir.join("summary.json"),
            r#"{"info":{"id":"019f4802-aaaa-bbbb","cwd":"/Users/demo/repo"},"current_model_id":"grok-4.5"}"#,
        )
        .unwrap();
        std::fs::write(
            sdir.join("signals.json"),
            r#"{"turnCount":3,"contextWindowUsage":14}"#,
        )
        .unwrap();
        std::fs::write(
            sdir.join("chat_history.jsonl"),
            concat!(
                r#"{"type":"user","content":[{"type":"text","text":"hi"}]}"#,
                "\n",
                r#"{"type":"assistant","content":"Hello from Grok!","model_id":"grok-4.5","reasoning_effort":"high"}"#,
                "\n",
            ),
        )
        .unwrap();
        std::fs::write(
            sdir.join("updates.jsonl"),
            concat!(
                r#"{"params":{"update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"hi"},"_meta":{"modelId":"grok-4.5"}}}}"#,
                "\n",
                r#"{"params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Hello from Grok!"}}}}"#,
                "\n",
                r#"{"params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p-101","stop_reason":"end_turn"}}}"#,
                "\n",
            ),
        )
        .unwrap();

        let snap = read_for_cwd_in(home, "/Users/demo/repo/").expect("should resolve grok session");
        assert_eq!(snap.session_id, "019f4802-aaaa-bbbb");
        assert_eq!(snap.cwd, "/Users/demo/repo");
        assert_eq!(snap.model.as_deref(), Some("grok-4.5"));
        assert_eq!(snap.effort.as_deref(), Some("high"));
        assert_eq!(snap.context_used_pct, Some(14.0));
        assert_eq!(snap.context_window, Some(256_000));
        assert_eq!(snap.turn_count, Some(3));
        assert!(snap.turn_done);
        assert_eq!(snap.last_turn_id.as_deref(), Some("p-101"));

        // 新一轮 user_message_chunk 开始后, turn_done 立即翻回 false
        std::fs::write(
            sdir.join("updates.jsonl"),
            concat!(
                r#"{"params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p-101","stop_reason":"end_turn"}}}"#,
                "\n",
                r#"{"params":{"update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"next turn"}}}}"#,
                "\n",
            ),
        )
        .unwrap();
        let in_progress = read_for_cwd_in(home, "/Users/demo/repo").unwrap();
        assert!(!in_progress.turn_done);
        assert!(in_progress.last_turn_id.is_none());
    }

    #[test]
    fn read_reply_for_cwd_supports_after_marker_and_events_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let sdir = create_grok_session_dir(home, "/Users/demo/svc", "grok-sess-2");

        std::fs::write(
            sdir.join("chat_history.jsonl"),
            concat!(
                r#"{"type":"user","content":[{"type":"text","text":"old q"}]}"#,
                "\n",
                r#"{"type":"assistant","content":"old a","model_id":"grok-4.5"}"#,
                "\n",
                r#"{"type":"user","content":[{"type":"text","text":"[VibeTerm cross-task request [vt#gk9]]: check port"}]}"#,
                "\n",
                r#"{"type":"assistant","content":"Service listens on `127.0.0.1:8088`.","model_id":"grok-4.5"}"#,
                "\n",
            ),
        )
        .unwrap();
        std::fs::write(
            sdir.join("events.jsonl"),
            concat!(
                r#"{"ts":"2026-12-31T10:00:00Z","type":"turn_started","model_id":"grok-4.5"}"#,
                "\n",
                r#"{"ts":"2026-12-31T10:00:05Z","type":"turn_ended","outcome":"completed"}"#,
                "\n",
            ),
        )
        .unwrap();

        let miss = read_reply_for_cwd_in(home, "/Users/demo/svc", None, Some("vt#nope")).unwrap();
        assert!(!miss.saw_marker);
        assert!(!miss.turn_done);

        let hit = read_reply_for_cwd_in(home, "/Users/demo/svc", None, Some("vt#gk9")).unwrap();
        assert!(hit.saw_marker);
        assert!(hit.turn_done);
        assert_eq!(hit.turn_id.as_deref(), Some("2026-12-31T10:00:05Z"));
        assert_eq!(hit.text, "Service listens on `127.0.0.1:8088`.");

        // 旧 pin 会话不含新 marker(例如目标执行 `/new`), 自动回退到同 cwd 最新会话并命中
        let old_mtime = std::time::SystemTime::now() - std::time::Duration::from_secs(10);
        for fname in ["summary.json", "chat_history.jsonl", "events.jsonl"] {
            let p = sdir.join(fname);
            let _ = std::fs::File::options()
                .write(true)
                .open(&p)
                .and_then(|f| f.set_modified(old_mtime));
        }
        let sdir_new = create_grok_session_dir(home, "/Users/demo/svc", "grok-sess-3");
        std::fs::write(
            sdir_new.join("chat_history.jsonl"),
            concat!(
                r#"{"type":"user","content":[{"type":"text","text":"[VibeTerm cross-task request [vt#gk12]]: after reset"}]}"#,
                "\n",
                r#"{"type":"assistant","content":"Fresh grok reply after reset.","model_id":"grok-4.5"}"#,
                "\n",
            ),
        )
        .unwrap();
        std::fs::write(
            sdir_new.join("events.jsonl"),
            concat!(
                r#"{"ts":"2026-12-31T10:01:00Z","type":"turn_started","model_id":"grok-4.5"}"#,
                "\n",
                r#"{"ts":"2026-12-31T10:01:02Z","type":"turn_ended","outcome":"completed"}"#,
                "\n",
            ),
        )
        .unwrap();

        let switched = read_reply_for_cwd_in(
            home,
            "/Users/demo/svc",
            Some("grok-sess-2"),
            Some("vt#gk12"),
        )
        .expect("stale grok pin should fall back to newest session containing marker");
        assert!(switched.saw_marker);
        assert!(switched.turn_done);
        assert_eq!(switched.text, "Fresh grok reply after reset.");
    }

    #[test]
    fn rejects_symlink_session_dirs_and_flag_ids() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let _ = create_grok_session_dir(home, "/Users/demo/x", "--bad-flag");
        assert!(read_for_cwd_in(home, "/Users/demo/x").is_none());

        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            std::fs::write(
                outside.path().join("summary.json"),
                r#"{"info":{"id":"leak","cwd":"/Users/demo/x"},"current_model_id":"grok-4.5"}"#,
            )
            .unwrap();
            let bucket = home
                .join("sessions")
                .join(percent_encode_cwd("/Users/demo/x"));
            std::fs::create_dir_all(&bucket).unwrap();
            std::os::unix::fs::symlink(outside.path(), bucket.join("sym-sess")).unwrap();
            assert!(
                read_for_cwd_in(home, "/Users/demo/x").is_none(),
                "symlink session dir must be rejected"
            );
        }
    }
}
