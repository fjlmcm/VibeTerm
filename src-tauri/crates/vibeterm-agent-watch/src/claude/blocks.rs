//! 5 小时滚动块识别 — 移植自 ccusage `blocks.rs`.
//!
//! Anthropic 的 5h block 规则:
//!   - block 起点向下取整到整点 (`floor_to_hour`)
//!   - 距 block 起点 > 5h → 关闭旧 block, 开新的
//!   - 距上一条 entry > 5h → 也关闭 (出现"空档")
//!   - 当前 block "活跃" = now - last_entry < 5h 且 now < end
//!
//! VibeTerm 只需要"当前活跃 block"统计 (累积 token + 剩余时间), 不需要历史块.
//! 所以这里做了简化版: 单遍扫 jsonl 求 active block, O(N).

use std::io::BufReader;
use std::path::Path;

use serde::Serialize;

use super::project::{newest_jsonl_under, project_dir_for_cwd, JSONL_MAX_BYTES};

const FIVE_HOURS_MS: i64 = 5 * 60 * 60 * 1000;

#[derive(Debug, Clone, Serialize, specta::Type)]
pub struct ActiveBlock {
    /// block 起点 (unix ms), 向下取整到整点
    pub start_at_ms: i64,
    /// block 终点 = start + 5h
    pub end_at_ms: i64,
    /// 最后一条 entry 时间 (用来判断 active)
    pub last_entry_at_ms: i64,
    /// 已用的 token 之和 (input + cache_creation + cache_read + output)
    pub tokens_used: u64,
    /// 当前 block 已经过了多久 (now - start)
    pub elapsed_ms: i64,
    /// 剩余时间 (end - now), 已过期为 0
    pub remaining_ms: i64,
    /// 已用比 (elapsed / 5h × 100, 用作时间维度的进度条)
    pub elapsed_pct: f64,
    /// burn rate — 整个 block 平均 tokens / min
    pub tokens_per_min_avg: f64,
    /// burn rate — 最近 N 条 entry (N≈10) 的 tokens / min, 反映"当下速度"
    pub tokens_per_min_recent: f64,
    /// 等级 (匹配 ccusage 阈值): "normal" / "moderate" / "high"
    pub burn_rate_level: String,
}

fn floor_to_hour_ms(ms: i64) -> i64 {
    const HOUR_MS: i64 = 60 * 60 * 1000;
    ms.div_euclid(HOUR_MS) * HOUR_MS
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// jsonl 一条 assistant 行的解析结果 — 用于 block 计算
struct Entry {
    ts_ms: i64,
    total_tokens: u64,
}

/// 解析 jsonl 文件, 算当前活跃 5h block. 文件不存在、非普通文件(含 symlink)、超限(`JSONL_MAX_BYTES`)、全空或已过期返回 None.
/// BufReader 逐行流式读, 不整读进内存.
pub fn active_block_for_file(path: &Path) -> Option<ActiveBlock> {
    active_block_for_file_at(path, now_ms())
}

fn active_block_for_file_at(path: &Path, now: i64) -> Option<ActiveBlock> {
    let (file, _) = crate::open_regular_readonly(path, JSONL_MAX_BYTES)?;
    let mut reader = BufReader::new(file);
    let mut buf = Vec::with_capacity(8192);
    let mut entries: Vec<Entry> = Vec::new();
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
        let Some(ts) = v.get("timestamp").and_then(|t| t.as_str()).or_else(|| {
            v.get("message")
                .and_then(|m| m.get("timestamp"))
                .and_then(|t| t.as_str())
        }) else {
            continue;
        };
        let Some(ts_ms) = chrono_parse_iso(ts) else {
            continue;
        };
        let Some(usage_v) = v
            .get("usage")
            .or_else(|| v.get("message").and_then(|m| m.get("usage")))
        else {
            continue;
        };
        let input = usage_v
            .get("input_tokens")
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
        let cache_creation = usage_v
            .get("cache_creation_input_tokens")
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
        let cache_read = usage_v
            .get("cache_read_input_tokens")
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
        let output = usage_v
            .get("output_tokens")
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
        entries.push(Entry {
            ts_ms,
            total_tokens: input
                .saturating_add(cache_creation)
                .saturating_add(cache_read)
                .saturating_add(output),
        });
    }
    if entries.is_empty() {
        return None;
    }
    entries.sort_by_key(|e| e.ts_ms);

    let mut current_start: Option<i64> = None;
    let mut current_last: i64 = 0;
    let mut current_tokens: u64 = 0;
    let mut current_entries: Vec<(i64, u64)> = Vec::new();

    for e in &entries {
        match current_start {
            Some(start) => {
                let since_start = e.ts_ms - start;
                let since_last = e.ts_ms - current_last;
                if since_start > FIVE_HOURS_MS || since_last > FIVE_HOURS_MS {
                    current_start = Some(floor_to_hour_ms(e.ts_ms));
                    current_tokens = 0;
                    current_entries.clear();
                }
            }
            None => {
                current_start = Some(floor_to_hour_ms(e.ts_ms));
            }
        }
        current_last = e.ts_ms;
        current_tokens = current_tokens.saturating_add(e.total_tokens);
        current_entries.push((e.ts_ms, e.total_tokens));
    }

    let start = current_start?;
    let end = start + FIVE_HOURS_MS;
    if now >= end || now - current_last >= FIVE_HOURS_MS {
        return None;
    }
    let elapsed = (now - start).max(0);
    let remaining = (end - now).max(0);
    let elapsed_min = (elapsed as f64) / 60_000.0;
    let avg = if elapsed_min > 0.0 {
        current_tokens as f64 / elapsed_min
    } else {
        0.0
    };
    // 最近 N=10 条 entry — 时间跨度下限 1000ms, 防止相邻毫秒事件把 burn rate 放大 60000 倍
    let recent_n = current_entries.len().min(10);
    let recent_slice = &current_entries[current_entries.len() - recent_n..];
    let recent = if recent_n >= 2 {
        let first_ts = recent_slice.first().map(|(t, _)| *t).unwrap_or(0);
        let last_ts = recent_slice.last().map(|(t, _)| *t).unwrap_or(0);
        let span_min = ((last_ts - first_ts).max(1_000) as f64) / 60_000.0;
        let tokens_sum: u64 = recent_slice
            .iter()
            .fold(0u64, |acc, (_, t)| acc.saturating_add(*t));
        if span_min > 0.0 {
            tokens_sum as f64 / span_min
        } else {
            0.0
        }
    } else {
        avg
    };
    let level = if recent < 2000.0 {
        "normal"
    } else if recent < 5000.0 {
        "moderate"
    } else {
        "high"
    };
    Some(ActiveBlock {
        start_at_ms: start,
        end_at_ms: end,
        last_entry_at_ms: current_last,
        tokens_used: current_tokens,
        elapsed_ms: elapsed,
        remaining_ms: remaining,
        elapsed_pct: ((elapsed as f64 / FIVE_HOURS_MS as f64) * 100.0).min(100.0),
        tokens_per_min_avg: avg,
        tokens_per_min_recent: recent,
        burn_rate_level: level.to_string(),
    })
}

/// 按 cwd 取 active block — 找该 project 下 mtime 最新、且 ≤ `JSONL_MAX_BYTES` 的 jsonl, 跑算法.
/// (超限的巨型会话跳过, 与 `project::read_for_cwd` 同一守门, 不整读几百 MB.)
///
/// **安全**: 复用 `project_dir_for_cwd` 拒绝空 cwd 及 symlink 逃逸。
pub fn active_block_for_cwd(cwd: &str) -> Option<ActiveBlock> {
    let (canon_dir, _) = project_dir_for_cwd(cwd)?;
    let jsonl = newest_jsonl_under(&canon_dir, JSONL_MAX_BYTES)?;
    active_block_for_file(&jsonl)
}

/// 最小化的 ISO8601 → unix ms 解析. 不引入 chrono 依赖 (该 crate 已小, 避免膨胀).
/// 仅支持 RFC3339 形如 `2026-05-27T15:23:25.486Z` 或 `2026-05-27T15:23:25+00:00`(兼容小写 `t`/`z`).
pub(crate) fn chrono_parse_iso(s: &str) -> Option<i64> {
    // 简单 parser: yyyy-MM-dd(T|t)HH:mm:ss(.fff)?(Z|z|±HH:MM)
    // 用 std 实现, 不依赖 chrono.
    let bytes = s.as_bytes();
    if bytes.len() < 19
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    if ![
        &bytes[0..4],
        &bytes[5..7],
        &bytes[8..10],
        &bytes[11..13],
        &bytes[14..16],
        &bytes[17..19],
    ]
    .iter()
    .all(|part| part.iter().all(u8::is_ascii_digit))
    {
        return None;
    }
    let year: i64 = std::str::from_utf8(&bytes[0..4]).ok()?.parse().ok()?;
    let month: u32 = std::str::from_utf8(&bytes[5..7]).ok()?.parse().ok()?;
    let day: u32 = std::str::from_utf8(&bytes[8..10]).ok()?.parse().ok()?;
    let hour: u32 = std::str::from_utf8(&bytes[11..13]).ok()?.parse().ok()?;
    let minute: u32 = std::str::from_utf8(&bytes[14..16]).ok()?.parse().ok()?;
    let sec: u32 = std::str::from_utf8(&bytes[17..19]).ok()?.parse().ok()?;
    // 字段范围校验:month/day 为 0 会让 days_from_civil 的 `d - 1` 下溢 panic(u64)。
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || sec > 60
    {
        return None;
    }
    // 可选小数秒
    let mut idx = 19usize;
    let mut frac_ms: i64 = 0;
    if bytes.get(idx) == Some(&b'.') {
        idx += 1;
        let start = idx;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() {
            idx += 1;
        }
        if idx == start {
            return None;
        }
        // 取前 3 位作 ms
        let frac_str = &s[start..idx];
        let take = frac_str.get(..3.min(frac_str.len()))?;
        frac_ms = take.parse().ok()?;
        if take.len() < 3 {
            frac_ms *= 10i64.pow(3 - take.len() as u32);
        }
    }
    // 时区
    let tz_offset_min: i64 = if idx < bytes.len() {
        let c = bytes[idx];
        if matches!(c, b'Z' | b'z') {
            if idx + 1 != bytes.len() {
                return None;
            }
            0
        } else if c == b'+' || c == b'-' {
            if idx + 6 != bytes.len() || bytes[idx + 3] != b':' {
                return None;
            }
            if !bytes[idx + 1..idx + 3].iter().all(u8::is_ascii_digit)
                || !bytes[idx + 4..idx + 6].iter().all(u8::is_ascii_digit)
            {
                return None;
            }
            let sign = if c == b'+' { 1i64 } else { -1i64 };
            let hh: i64 = std::str::from_utf8(&bytes[idx + 1..idx + 3])
                .ok()?
                .parse()
                .ok()?;
            let mm: i64 = std::str::from_utf8(&bytes[idx + 4..idx + 6])
                .ok()?
                .parse()
                .ok()?;
            if hh > 23 || mm > 59 {
                return None;
            }
            sign * (hh * 60 + mm)
        } else {
            return None;
        }
    } else {
        0
    };

    // 转 unix ms (假设输入是 UTC + offset)
    // 用 chrono 算太重, 自己实现一个 days_from_civil (天文台公式)
    let days = days_from_civil(year, month, day);
    let epoch_days = days - days_from_civil(1970, 1, 1);
    let mut total_sec =
        epoch_days * 86400 + (hour as i64) * 3600 + (minute as i64) * 60 + sec as i64;
    total_sec -= tz_offset_min * 60;
    Some(total_sec * 1000 + frac_ms)
}

/// Howard Hinnant 公历日数算法 (`days_from_civil`).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = (y - era * 400) as u64;
    let m = m as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe as i64 - 719468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_parse_basic() {
        // 2026-01-01T00:00:00Z = 1764547200 unix sec
        let ms = chrono_parse_iso("2026-01-01T00:00:00Z").unwrap();
        assert_eq!(ms, 1_767_225_600_000);
    }

    #[test]
    fn iso_parse_with_offset_and_frac() {
        // 2026-05-27T17:20:00.627+00:00
        let ms = chrono_parse_iso("2026-05-27T17:20:00.627+00:00").unwrap();
        // 跟 2026-05-27T17:20:00.627Z 一致
        let ms_z = chrono_parse_iso("2026-05-27T17:20:00.627Z").unwrap();
        assert_eq!(ms, ms_z);
        assert_eq!(ms % 1000, 627);
    }

    #[test]
    fn iso_parse_positive_offset() {
        // 2026-01-01T08:00:00+08:00 = 2026-01-01T00:00:00Z
        let a = chrono_parse_iso("2026-01-01T08:00:00+08:00").unwrap();
        let b = chrono_parse_iso("2026-01-01T00:00:00Z").unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn iso_parse_rejects_out_of_range_fields() {
        // day=00 曾让 days_from_civil 的 u64 减法下溢 panic
        assert!(chrono_parse_iso("2026-01-00T00:00:00Z").is_none());
        assert!(chrono_parse_iso("2026-00-01T00:00:00Z").is_none());
        assert!(chrono_parse_iso("2026-13-01T00:00:00Z").is_none());
        assert!(chrono_parse_iso("2026-01-32T00:00:00Z").is_none());
        assert!(chrono_parse_iso("2026-01-01T24:00:00Z").is_none());
        assert!(chrono_parse_iso("2026-01-01T00:60:00Z").is_none());
        assert!(chrono_parse_iso("2026-12-31T23:59:59Z").is_some());
    }

    #[test]
    fn floor_to_hour_basic() {
        // 2026-01-01T12:34:56Z → 2026-01-01T12:00:00Z
        let ms = chrono_parse_iso("2026-01-01T12:34:56Z").unwrap();
        let floored = floor_to_hour_ms(ms);
        let expected = chrono_parse_iso("2026-01-01T12:00:00Z").unwrap();
        assert_eq!(floored, expected);
    }

    #[test]
    fn iso_parse_hardening() {
        // 接受小写 t / z
        let lower = chrono_parse_iso("2026-01-01t00:00:00z").unwrap();
        let upper = chrono_parse_iso("2026-01-01T00:00:00Z").unwrap();
        assert_eq!(lower, upper);
        // 拒绝缺少冒号或非法偏移分隔符、越界时区、多余尾缀
        assert!(chrono_parse_iso("2026-01-01T08:00:00+0800").is_none());
        assert!(chrono_parse_iso("2026-01-01T08:00:00+08x00").is_none());
        assert!(chrono_parse_iso("2026-01-01T08:00:00+24:00").is_none());
        assert!(chrono_parse_iso("2026-01-01T08:00:00+08:60").is_none());
        assert!(chrono_parse_iso("2026-01-01T08:00:00Zextra").is_none());
        assert!(chrono_parse_iso("2026-01-01T08:00:00garbage").is_none());
    }

    #[test]
    fn active_block_single_session() {
        let dir = tempfile::tempdir().unwrap();
        // 写一个临时 jsonl, 两条 assistant 在同一小时
        let jsonl = r#"{"type":"assistant","timestamp":"2026-05-27T15:23:25.486Z","model":"claude-opus-4-7","usage":{"input_tokens":100,"cache_creation_input_tokens":50,"cache_read_input_tokens":200,"output_tokens":40}}
{"type":"assistant","timestamp":"2026-05-27T15:25:00.000Z","model":"claude-opus-4-7","usage":{"input_tokens":200,"cache_creation_input_tokens":0,"cache_read_input_tokens":390,"output_tokens":80}}
"#;
        let tmp = dir.path().join("block.jsonl");
        std::fs::write(&tmp, jsonl).unwrap();
        let now_active = chrono_parse_iso("2026-05-27T16:00:00.000Z").unwrap();
        let blk = active_block_for_file_at(&tmp, now_active).unwrap();
        // 起点是 2026-05-27T15:00:00 (floor to hour)
        let expected_start = chrono_parse_iso("2026-05-27T15:00:00Z").unwrap();
        assert_eq!(blk.start_at_ms, expected_start);
        // tokens = sum of all input+cache+output
        // 100+50+200+40 + 200+0+390+80 = 1060
        assert_eq!(blk.tokens_used, 1060);

        // 过期检查: now >= end (20:00:00Z) 返回 None
        let now_expired = chrono_parse_iso("2026-05-27T20:00:00.000Z").unwrap();
        assert!(
            active_block_for_file_at(&tmp, now_expired).is_none(),
            "expired 5h block must return None"
        );
    }

    #[test]
    fn iso_rejects_signed_digits_floor_handles_negative_and_burn_rate_clamps_span() {
        // 拒绝带 `+` 前缀的数字字段与空小数点
        assert!(chrono_parse_iso("2026-+1-01T00:00:00Z").is_none());
        assert!(chrono_parse_iso("2026-01-+1T00:00:00Z").is_none());
        assert!(chrono_parse_iso("2026-01-01T+1:00:00Z").is_none());
        assert!(chrono_parse_iso("2026-01-01T00:00:00.Z").is_none());
        // div_euclid 负数向下取整到整点
        assert_eq!(floor_to_hour_ms(-1), -3_600_000);

        // 带空格 JSON 仍可解析, 且同毫秒两条事件 burn rate 受 1000ms 下限约束不爆表
        let dir = tempfile::tempdir().unwrap();
        let jsonl = r#"{ "type" : "assistant", "timestamp": "2026-05-27T15:00:00.000Z", "usage": {"input_tokens": 10, "output_tokens": 0} }
{ "type" : "assistant", "timestamp": "2026-05-27T15:00:00.000Z", "usage": {"input_tokens": 10, "output_tokens": 0} }
"#;
        let tmp = dir.path().join("spaced.jsonl");
        std::fs::write(&tmp, jsonl).unwrap();
        let now = chrono_parse_iso("2026-05-27T15:10:00.000Z").unwrap();
        let blk = active_block_for_file_at(&tmp, now).expect("spaced jsonl should parse");
        assert_eq!(blk.tokens_used, 20);
        // 20 tokens / (1000ms / 60000ms) = 1200 tokens/min (而非 1,200,000)
        assert!((blk.tokens_per_min_recent - 1200.0).abs() < 1.0);
        assert_eq!(blk.burn_rate_level, "normal");
    }
}
