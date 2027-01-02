//! 状态嗅探
//!
//! 实现:
//!   - OSC 133 / OSC 633 序列解析(优先,准确率最高)
//!   - 通用进程行为推断(N 秒无输出 → idle)
//!   - 内置 agent stdout 规则(claude / codex / aider — strip ANSI 后匹配)
//!   - 16KB ring buffer 跨 chunk 正则
//!   - OSC 限速(每 terminal 每秒 ≤10 个事件,防伪造)
//!
//! 本 crate 输入:PTY chunk(由上层 fan-out 调用 StatusDetector::feed);
//!         输出:StatusChange { new_status }(由上层 emit IPC event)。
//! 不依赖 tauri / channel,纯算法。

use std::time::{Duration, Instant};

use vibeterm_ipc::TaskStatus;

pub mod agent;
pub use agent::{AgentKind, ProcessTable};

const RING_SIZE: usize = 16 * 1024; // 16KB
const IDLE_TIMEOUT_MS: u64 = 800; // N 秒无输出 → idle
const OSC_RATE_LIMIT: u32 = 10; // 每秒最多 N 个状态变更 OSC 133/633 事件
const TITLE_FLIP_RATE_LIMIT: u32 = 60; // 每秒最多 N 次标题 spinner 状态翻转
const OSC_RATE_WINDOW_MS: u64 = 1000;
/// 未知 OSC(如 OSC 52 剪贴板 / 1337)与未终结控制串的最大吞吐上限(64KB):
/// 既容纳常见大载荷跨 chunk 不泄漏为 stdout, 又防止畸形未终结串永久吞噬后续提示。
const STRING_SEQ_MAX_BYTES: usize = 64 * 1024;
const CSI_MAX_BYTES: usize = 256;
/// Stalled 默认阈值: agent 在提交或 spinner 活跃后持续无任何输出超此时间 → Stalled (15 分钟,
/// 避免现代长推理 / 长工具调用 / 后台任务被 5 分钟阈值频繁误判)。
const DEFAULT_STALL_THRESHOLD_MS: u64 = 15 * 60 * 1000;
/// 真实 PTY 终端启用 `WaitingInput` 静默确认窗口的推荐时长(毫秒):
/// 命中授权文案后静默满该时长且无后续流式正文覆盖才正式升为 `WaitingInput`, 消除流式输出闪假黄灯。
pub const DEFAULT_WAITING_CONFIRM_MS: u64 = 500;
/// 待确认 `WaitingInput` 期间若后续涌入超过此字节数的非命中可见输出, 视为流式正文/日志途经而非停在弹窗, 立即撤回。
const PENDING_WAITING_CANCEL_BYTES: usize = 512;
/// 已进入 `WaitingInput` 后的流式自愈滑动窗口(毫秒)与非命中可见字节阈值:
/// 普通 1Hz TUI 计时器/后台任务栏重绘不会跨过阈值; 若 agent 持续流式输出正文/工具结果则自动逃逸回 `Running`。
const WAITING_BURST_WINDOW_MS: u64 = 1500;
const WAITING_BURST_ESCAPE_BYTES: usize = 1024;
/// `set_agent_rules` 首次挂载规则时向前回扫 `ring` 的尾部字节上限(覆盖首屏信任/授权框, 避开更早的 shell 历史)。
const STARTUP_BACKSCAN_BYTES: usize = 1024;
/// match_waiting 扫描窗口在本次追加字节之前额外回看的字节数 —— 覆盖跨 chunk 被切开的
/// 授权文案(单条 waiting pattern 远短于此).
const MATCH_LOOKBACK: usize = 512;

pub struct StatusDetector {
    current: TaskStatus,
    /// 单调递增的状态变更版本号(每次 current 实际变化时 +1)
    epoch: u64,
    last_chunk_at: Instant,
    /// 最近一次标题 braille spinner 帧时间(= agent 生成期信号;归属强判据)
    last_spinner_at: Option<Instant>,
    ring: Vec<u8>,
    /// 最近一次 append_ring 追加的字节数(strip 后)—— match_waiting 只扫 ring 尾部
    /// `last_appended + MATCH_LOOKBACK` 窗口, 不每 chunk 对整个 16KB 跑正则.
    last_appended: usize,
    osc_recent_count: u32,
    title_flip_count: u32,
    osc_window_start: Instant,
    agent_rules: Option<&'static agent::AgentDef>,
    /// 跨 chunk OSC 序列缓存(上次 chunk 末尾的不完整 `\x1b]<id>;<kind>;<payload>` 片段)
    /// 上限 OSC_CARRY_MAX 字节,足够承载 cwd 等长 payload
    osc_carry: Vec<u8>,
    /// 跨 chunk 未知 OSC 状态(如 >8KB 的 OSC 52 / 1337 载荷), 防止续块泄漏为 stdout。
    in_unknown_osc: bool,
    unknown_osc_prev_esc: bool,
    unknown_osc_bytes: usize,
    /// 跨 chunk 有状态 ANSI 剥离器(CSI / OSC / DCS / APC / PM / SOS)
    ansi_stripper: AnsiStripper,
    /// OSC 633 P;Cwd= 或 OSC 7 file:// 携带的当前工作目录
    current_cwd: Option<String>,
    /// 当 current == Idle 时, 标记这个 Idle 是否由 OSC 133/633 D 触发(真完成)
    /// 而非 IDLE_TIMEOUT_MS 超时触发(可能是 ping/tail -f 这种长 streaming
    /// 命令的间歇期). 通知层用它判断要不要弹"任务完成", 避免误报.
    idle_finalized_by_osc: bool,
    /// Stalled 检测开关. 默认关; agent 嗅探层识别到 agent_kind 后开启.
    /// 普通 shell (ping/tail -f) 不开 — 它们的"长时间无输出"是正常的.
    stall_enabled: bool,
    stall_threshold_ms: u64,
    /// 本 detector 生命周期内是否曾 Running.
    /// 纯 idle 的终端 (新开窗口 + 无输入) 不应升 Stalled — "从来没活过" 不算 "卡住".
    has_been_running: bool,
    /// 最近一次用户提交指令的时刻(通过 `mark_user_input_bytes` 仅在真实提交非空输入回车时更新,
    /// 方向键/Tab/Esc/草稿键入与空提示符误按回车均不触发)。
    /// Stalled 真实语义是"用户发指令但 agent 没回应",而非"用户离席,agent 空闲".
    /// 升 Stalled 要求 last_user_input_at > last_chunk_at — 用户提交是最新事件.
    last_user_input_at: Option<Instant>,
    /// 自上次提交以来用户是否输入/粘贴过实质内容(防空提示符误按回车后假报 Stalled)。
    has_typed_since_submit: bool,
    /// `WaitingInput` 静默确认窗口(毫秒): `0` = 立即生效(默认,保持同步单测确定性);
    /// 真实 PTY 设为 `DEFAULT_WAITING_CONFIRM_MS` (500ms)。
    waiting_confirm_ms: u64,
    /// 已命中 `waiting_patterns` 但尚未静默满 `waiting_confirm_ms` 的待确认起点。
    pending_waiting_at: Option<Instant>,
    /// 待确认期间累计的后续非命中可见字节数; 超过 `PENDING_WAITING_CANCEL_BYTES` 立即撤回。
    pending_after_bytes: usize,
    /// 已进入 `WaitingInput` 后的流式自愈窗口起点与累计非命中可见字节数。
    waiting_burst_start: Option<Instant>,
    waiting_burst_bytes: usize,
    /// agent 在 OSC 0/2 窗口标题里编码工作态: 含 braille spinner(⠋⠙⠹…) = 正在思考/工作,
    /// 转静态(claude `✳` / codex 纯 cwd 名) = 本 turn 完成. claude/codex 官方行为
    /// (VS Code 也靠此识别 agent 终端). 这是 agent 自己发的语义信号, 比"输出时序"可靠.
    /// 本字段记录"上一次标题是否在 spin", 用于检测 spinner→静态 的 turn-done 边界.
    title_spinner: bool,
    /// 从 claude 工作动画 "thinking with <effort> effort" 嗅探到的 reasoning effort
    /// 等级(high/xhigh/max…). 零侵入、不依赖 hook(原 effort 靠 hook 写 transcript, 已删).
    last_effort: Option<String>,
    /// 终端应用是否已通过 `\x1b[?2004h` 或复合 DECSET (`\x1b[?1004;2004h`) 开启 Bracketed Paste Mode
    /// (`\x1b[?2004l` / 复合 DECRST / `\x1bc` 关闭)。仅跨 chunk 缓存未终结的 ESC/CSI 私有模式残片(上限 64B),
    /// 供跨任务消息投递安全决定是否包裹 `\x1b[200~...\x1b[201~`。
    bracketed_paste: bool,
    mode_tail: [u8; 64],
    mode_tail_len: u8,
}

/// 写入 PTY 的输入字节分类:区分终端协议自动回报、菜单导航与真实用户操作,
/// 防止点击聚焦(`\x1b[I`)、鼠标滚动/移动、DSR/DA 回报或方向键浏览选项把 `WaitingInput` 误清。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PtyInputKind {
    /// 终端模拟器自动发出的协议回报(Focus In/Out、SGR/X10 鼠标、CPR、DA1/2/3、DECRPM、DSR、
    /// OSC 10/11/12 配色回复、DCS XTVERSION/DECRQSS、Kitty 键盘协议查询回复、尺寸回报)。
    TerminalReport,
    /// 纯菜单/光标导航键(方向键、Tab / Shift+Tab、Home/End/PgUp/PgDn)。
    /// 仅更新 `last_user_input_at`,不解除 `WaitingInput`(用户仍在浏览审批菜单选项)。
    MenuNavigation,
    /// 真实用户交互动作(回车确认、Esc、Ctrl+C/D、空格、数字/字母快捷键、文本输入、粘贴等)。
    UserAction,
}

/// 分类单次 `write_pty` 写入的字节流(支持 xterm 一次批量合包多条控制序列)。
pub fn classify_pty_input(data: &[u8]) -> PtyInputKind {
    if data.is_empty() {
        return PtyInputKind::TerminalReport;
    }
    let mut i = 0;
    let mut saw_nav = false;
    while i < data.len() {
        let (consumed, kind) = classify_pty_token(&data[i..]);
        match kind {
            PtyInputKind::UserAction => return PtyInputKind::UserAction,
            PtyInputKind::MenuNavigation => saw_nav = true,
            PtyInputKind::TerminalReport => {}
        }
        i += consumed.max(1);
    }
    if saw_nav {
        PtyInputKind::MenuNavigation
    } else {
        PtyInputKind::TerminalReport
    }
}

/// 判断该输入是否包含"提交/回车"动作(普通 `\r`/`\n` 或 Kitty 键盘协议 CSI-u 回车 `\x1b[13u`/`\x1b[13;1u`)。
pub fn is_pty_submit_input(data: &[u8]) -> bool {
    if data.contains(&b'\r') || data.contains(&b'\n') {
        return true;
    }
    contains_subslice(data, b"\x1b[13u") || contains_subslice(data, b"\x1b[13;1u")
}

/// 判断一次写入是否包含除回车/控制中断键之外的实质输入内容(用于区分"输入/粘贴后回车"与"空提示符误按回车")。
fn has_substantive_input(data: &[u8]) -> bool {
    let mut i = 0;
    while i < data.len() {
        let b = data[i];
        if b == 0x1b {
            // 跳过 bracketed paste 定界符 `\x1b[200~` / `\x1b[201~` 与 Kitty 回车序列本身
            if data[i..].starts_with(b"\x1b[200~") || data[i..].starts_with(b"\x1b[201~") {
                i += 6;
                continue;
            }
            if data[i..].starts_with(b"\x1b[13u") {
                i += 5;
                continue;
            }
            if data[i..].starts_with(b"\x1b[13;1u") {
                i += 7;
                continue;
            }
            let (consumed, _) = classify_pty_token(&data[i..]);
            i += consumed.max(1);
            continue;
        }
        // 可打印 ASCII(非纯空白)或非 ASCII UTF-8 字节视为实质输入
        if (0x21..=0x7e).contains(&b) || b >= 0x80 {
            return true;
        }
        i += 1;
    }
    false
}

/// 是否为会清空或取消当前草稿行的控制键(裸 Esc、Ctrl+C、Ctrl+D、Ctrl+U)。
fn is_draft_cancel_input(data: &[u8]) -> bool {
    matches!(data, b"\x1b" | b"\x03" | b"\x04" | b"\x15")
}

fn classify_pty_token(slice: &[u8]) -> (usize, PtyInputKind) {
    match slice[0] {
        b'\t' => (1, PtyInputKind::MenuNavigation),
        0x1b => {
            if slice.len() == 1 {
                // 裸 Esc:取消/退出对话框,属于真实用户操作
                return (1, PtyInputKind::UserAction);
            }
            match slice[1] {
                b'[' => classify_csi_input(slice),
                b'O' => {
                    if slice.len() >= 3 {
                        let kind = if matches!(slice[2], b'A'..=b'D' | b'F' | b'H') {
                            PtyInputKind::MenuNavigation
                        } else {
                            PtyInputKind::UserAction
                        };
                        (3, kind)
                    } else {
                        (slice.len(), PtyInputKind::UserAction)
                    }
                }
                b']' => {
                    // OSC 颜色/剪贴板查询回复(如 `\x1b]10;rgb:...\x07` / `\x1b]11;rgb:...\x1b\\`)
                    let rest = &slice[2..];
                    let is_query_reply = rest.starts_with(b"10;")
                        || rest.starts_with(b"11;")
                        || rest.starts_with(b"12;")
                        || rest.starts_with(b"4;")
                        || rest.starts_with(b"52;");
                    if is_query_reply {
                        if let OscTerminator::Complete(_, rel_after) = find_osc_terminator(rest) {
                            return (2 + rel_after, PtyInputKind::TerminalReport);
                        }
                    }
                    (slice.len(), PtyInputKind::UserAction)
                }
                b'P' => {
                    // DCS 终端能力回复(如 XTVERSION `\x1bP>|...\x1b\\`、DECRQSS `\x1bP1$r...\x1b\\`)
                    if let Some(rel) = find_st_terminator(&slice[2..]) {
                        return (2 + rel, PtyInputKind::TerminalReport);
                    }
                    (slice.len(), PtyInputKind::UserAction)
                }
                _ => (2, PtyInputKind::UserAction),
            }
        }
        _ => (1, PtyInputKind::UserAction),
    }
}

fn find_st_terminator(bytes: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == 0x1b && bytes[i + 1] == b'\\' {
            return Some(i + 2);
        }
        i += 1;
    }
    None
}

fn classify_csi_input(slice: &[u8]) -> (usize, PtyInputKind) {
    // X10 / 传统鼠标报告: `\x1b[M` + 3 字节(button, x, y)
    if slice.len() >= 6 && slice[2] == b'M' {
        return (6, PtyInputKind::TerminalReport);
    }
    let mut p_end = 2;
    while p_end < slice.len() && (0x30..=0x3F).contains(&slice[p_end]) {
        p_end += 1;
    }
    let mut i_end = p_end;
    while i_end < slice.len() && (0x20..=0x2F).contains(&slice[i_end]) {
        i_end += 1;
    }
    if i_end >= slice.len() || !(0x40..=0x7E).contains(&slice[i_end]) {
        return (slice.len(), PtyInputKind::UserAction);
    }
    let params = &slice[2..p_end];
    let inter = &slice[p_end..i_end];
    let final_b = slice[i_end];
    let total = i_end + 1;

    // 1) 终端自动协议回报
    let is_report = (inter.is_empty()
        && ((params.is_empty() && matches!(final_b, b'I' | b'O')) // Focus In / Out
            || (params.starts_with(b"<") && matches!(final_b, b'M' | b'm')) // SGR mouse
            || (!params.is_empty() && params.contains(&b';') && final_b == b'M') // URXVT mouse
            || (!params.is_empty() && params.contains(&b';') && final_b == b'R') // CPR
            || (matches!(params.first(), Some(b'?' | b'>' | b'=')) && final_b == b'c') // DA1/2/3
            || (final_b == b'n') // DSR / color-scheme report
            || (params.starts_with(b"?") && final_b == b'u') // Kitty kbd query reply
            || (params.contains(&b';') && final_b == b't'))) // window/cell/in-band resize report
        || (inter == b"$" && final_b == b'y'); // DECRPM mode report
    if is_report {
        return (total, PtyInputKind::TerminalReport);
    }

    // 2) 菜单/滚动导航键(方向键、Home/End、Shift+Tab、PgUp/PgDn)
    let is_nav = inter.is_empty()
        && (matches!(final_b, b'A'..=b'D' | b'F' | b'H')
            || (params.is_empty() && final_b == b'Z')
            || (final_b == b'~'
                && matches!(
                    params.split(|&b| b == b';').next().unwrap_or(b""),
                    b"1" | b"4" | b"5" | b"6" | b"7" | b"8"
                )));
    if is_nav {
        return (total, PtyInputKind::MenuNavigation);
    }

    (total, PtyInputKind::UserAction)
}

/// carry 容纳一整条 OSC(含 cwd 长 path 等)的上限。
/// 大多数 payload < 256B;> 4KB 视为异常并丢弃。
const OSC_CARRY_MAX: usize = 4 * 1024;

fn pick_rules(command: &str) -> Option<&'static agent::AgentDef> {
    let raw = command
        .trim()
        .trim_matches(|c| c == '"' || c == '\'')
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(command)
        .to_lowercase();
    let basename = [".exe", ".cmd", ".bat", ".ps1"]
        .iter()
        .find_map(|ext| raw.strip_suffix(ext))
        .unwrap_or(&raw);
    agent::AGENT_DEFS
        .iter()
        .find(|d| d.aliases.contains(&basename))
}

impl StatusDetector {
    pub fn new(command: &str) -> Self {
        Self {
            current: TaskStatus::Idle,
            epoch: 0,
            last_chunk_at: Instant::now(),
            last_spinner_at: None,
            ring: Vec::with_capacity(RING_SIZE),
            last_appended: 0,
            osc_recent_count: 0,
            title_flip_count: 0,
            osc_window_start: Instant::now(),
            agent_rules: pick_rules(command),
            osc_carry: Vec::new(),
            in_unknown_osc: false,
            unknown_osc_prev_esc: false,
            unknown_osc_bytes: 0,
            ansi_stripper: AnsiStripper::default(),
            current_cwd: None,
            idle_finalized_by_osc: false,
            stall_enabled: false,
            stall_threshold_ms: DEFAULT_STALL_THRESHOLD_MS,
            has_been_running: false,
            last_user_input_at: None,
            has_typed_since_submit: false,
            waiting_confirm_ms: 0,
            pending_waiting_at: None,
            pending_after_bytes: 0,
            waiting_burst_start: None,
            waiting_burst_bytes: 0,
            title_spinner: false,
            last_effort: None,
            bracketed_paste: false,
            mode_tail: [0; 64],
            mode_tail_len: 0,
        }
    }

    fn set_status(&mut self, next: TaskStatus) {
        if self.current != next {
            self.current = next;
            self.epoch = self.epoch.wrapping_add(1);
        }
    }

    /// 状态变更单调计数器(每次 `current` 发生改变时递增)。
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    fn clear_pending_waiting(&mut self) {
        self.pending_waiting_at = None;
        self.pending_after_bytes = 0;
    }

    fn reset_waiting_burst(&mut self) {
        self.waiting_burst_start = None;
        self.waiting_burst_bytes = 0;
    }

    /// 配置 `WaitingInput` 静默确认窗口(毫秒): `0` = 立即生效; 真实 PTY 设为 `DEFAULT_WAITING_CONFIRM_MS`。
    pub fn set_waiting_confirm_ms(&mut self, ms: u64) {
        self.waiting_confirm_ms = ms;
    }

    /// 上层只读 transcript 轮询确认本终端当前轮已结束(`turn_done = true`)时调用:
    /// 清空本轮残留的 `ring`、`pending_waiting_at`、`title_spinner` 与 `last_user_input_at`,
    /// 防止收尾重绘或下一轮启动前把上一轮旧文本/旧状态复活为幽灵 `WaitingInput` 或 `Stalled`。
    /// 若当前处于 `WaitingInput` 或 `Stalled`,同步回落到 `Idle`(推进 `epoch`)并返回 `Some(Idle)`。
    pub fn mark_turn_completed(&mut self) -> Option<TaskStatus> {
        self.ring.clear();
        self.last_appended = 0;
        self.clear_pending_waiting();
        self.reset_waiting_burst();
        self.title_spinner = false;
        self.last_user_input_at = None;
        self.has_typed_since_submit = false;
        self.ansi_stripper.reset();
        if matches!(self.current, TaskStatus::WaitingInput | TaskStatus::Stalled) {
            self.set_status(TaskStatus::Idle);
            self.idle_finalized_by_osc = false;
            return Some(TaskStatus::Idle);
        }
        None
    }

    /// 上层在 write_pty (用户键入 → PTY) 时调用. 标记用户当前正在等响应.
    /// 触发 Stalled 的必要条件之一: 此时间 > last_chunk_at.
    ///
    /// 同时解除 WaitingInput:用户已应答(键入)→ 转 Running 并清 ring(防旧授权文案再命中)。
    /// 这是非 spinner/非 OSC agent(aider 等)离开 WaitingInput 的**唯一**路径——
    /// feed 的守卫让普通输出不能拉回 Running,否则一次 (y/n) 之后整个会话恒黄灯、
    /// Stalled 检测被旁路。返回 Some(Running) 表示状态翻转(上层据此回写 registry)。
    pub fn mark_user_input(&mut self) -> Option<TaskStatus> {
        self.last_user_input_at = Some(Instant::now());
        self.has_typed_since_submit = false;
        self.clear_pending_waiting();
        self.reset_waiting_burst();
        if self.current == TaskStatus::WaitingInput {
            self.set_status(TaskStatus::Running);
            self.idle_finalized_by_osc = false;
            self.has_been_running = true;
            self.ring.clear();
            self.last_appended = 0;
            return Some(TaskStatus::Running);
        }
        None
    }

    /// 按输入字节分类处理 PTY 写入:
    /// - `TerminalReport`(焦点/鼠标/CPR/DA/DECRPM/配色回报):完全忽略,不碰 `last_user_input_at`、不解除 `WaitingInput`;
    /// - `MenuNavigation`(方向键/Tab/PgUp/PgDn):仅浏览选项/历史,不武装 Stalled、不解除 `WaitingInput`;
    /// - `UserAction`(回车/Esc/数字/y/n/文本输入等):解除 `WaitingInput` / 撤回 `pending_waiting_at`,
    ///   且**仅当真实提交非空输入回车**时更新 `last_user_input_at`,消除草稿键入/Esc/空回车误报 Stalled。
    pub fn mark_user_input_bytes(&mut self, data: &[u8]) -> Option<TaskStatus> {
        match classify_pty_input(data) {
            PtyInputKind::TerminalReport | PtyInputKind::MenuNavigation => None,
            PtyInputKind::UserAction => {
                self.clear_pending_waiting();
                self.reset_waiting_burst();
                if is_pty_submit_input(data) {
                    if self.has_typed_since_submit || has_substantive_input(data) {
                        self.last_user_input_at = Some(Instant::now());
                    }
                    self.has_typed_since_submit = false;
                } else if is_draft_cancel_input(data) {
                    self.has_typed_since_submit = false;
                } else if has_substantive_input(data) {
                    self.has_typed_since_submit = true;
                }
                if self.current == TaskStatus::WaitingInput {
                    self.set_status(TaskStatus::Running);
                    self.idle_finalized_by_osc = false;
                    self.has_been_running = true;
                    self.ring.clear();
                    self.last_appended = 0;
                    return Some(TaskStatus::Running);
                }
                None
            }
        }
    }

    /// 打开 Stalled 检测. 通常由 main.rs 的 agent 嗅探线程
    /// 在识别到 agent_kind 后调用. threshold_ms = 0 表示用默认值.
    pub fn enable_stall_detection(&mut self, threshold_ms: u64) {
        self.stall_enabled = true;
        if threshold_ms > 0 {
            self.stall_threshold_ms = threshold_ms;
        }
    }

    /// 关闭 Stalled 检测 (task 的 agent_kind 从 Some 变 None 时, 例如 agent 退出回 shell).
    /// 同步清理残留的 title_spinner / ring / last_effort; 若当前处于 Stalled 或 WaitingInput 则转回 Idle.
    pub fn disable_stall_detection(&mut self) -> Option<TaskStatus> {
        self.stall_enabled = false;
        self.title_spinner = false;
        self.ring.clear();
        self.last_appended = 0;
        self.clear_pending_waiting();
        self.reset_waiting_burst();
        self.last_user_input_at = None;
        self.has_typed_since_submit = false;
        self.last_effort = None;
        self.ansi_stripper.reset();
        if matches!(self.current, TaskStatus::Stalled | TaskStatus::WaitingInput) {
            self.set_status(TaskStatus::Idle);
            self.idle_finalized_by_osc = false;
            return Some(TaskStatus::Idle);
        }
        None
    }

    /// agent 检测线程识别到该终端在跑某 agent 后调用, 装上对应授权框正则,
    /// 让 body 正则识别"等你决策"(WaitingInput)。kind = AgentKind::as_str()
    /// ("claude"/"codex"/…); None = 非 agent(回纯 shell), 清空规则及残留 agent 状态。
    ///
    /// 关键修复:
    /// 1) 幂等守卫:同 kind 反复轮询(每 3s)直接 no-op,绝不中途 `ansi_stripper.reset()` 撕裂跨 chunk CSI;
    /// 2) 补扫首屏启动窗口:agent 启动 0~3s 内、规则尚未挂载前打印的信任/授权框已提前缓存在 `ring`,
    ///    首次挂载规则时回扫尾部 1KB 并遵循 `waiting_confirm_ms`(已静默满窗口则立即触发, 否则进入待确认)。
    pub fn set_agent_rules(&mut self, kind: Option<&str>) {
        let next = kind.and_then(pick_rules);
        if self.agent_rules.map(|r| r.kind) == next.map(|r| r.kind) {
            return;
        }
        self.agent_rules = next;
        match next {
            Some(rules) => {
                if self.current != TaskStatus::WaitingInput
                    && !self.ring.is_empty()
                    && self.match_waiting_window(rules, STARTUP_BACKSCAN_BYTES)
                {
                    if self.waiting_confirm_ms == 0
                        || self.last_chunk_at.elapsed()
                            >= Duration::from_millis(self.waiting_confirm_ms)
                    {
                        self.clear_pending_waiting();
                        self.set_status(TaskStatus::WaitingInput);
                        self.idle_finalized_by_osc = false;
                        self.reset_waiting_burst();
                    } else if self.pending_waiting_at.is_none() {
                        self.pending_waiting_at = Some(self.last_chunk_at);
                        self.pending_after_bytes = 0;
                    }
                }
            }
            None => {
                self.ansi_stripper.reset();
                self.title_spinner = false;
                self.ring.clear();
                self.last_appended = 0;
                self.clear_pending_waiting();
                self.reset_waiting_burst();
                self.last_user_input_at = None;
                self.has_typed_since_submit = false;
                self.last_effort = None;
                if self.current == TaskStatus::WaitingInput {
                    self.set_status(TaskStatus::Idle);
                    self.idle_finalized_by_osc = false;
                }
            }
        }
    }

    pub fn current(&self) -> TaskStatus {
        self.current
    }

    /// 最近从 claude 工作动画嗅探到的 reasoning effort 等级(high/xhigh/max…). 无则 None.
    pub fn last_effort(&self) -> Option<&str> {
        self.last_effort.as_deref()
    }

    /// 最近一次 OSC 633;P;Cwd= 或 OSC 7 上报的工作目录
    pub fn current_cwd(&self) -> Option<&str> {
        self.current_cwd.as_deref()
    }

    /// 当前 Idle 状态是否由 OSC 133/633 D 触发(真完成),
    /// 而非 IDLE_TIMEOUT_MS 超时触发(可能误判).
    /// 仅在 current() == Idle 时有意义,其他状态返回 false.
    pub fn idle_by_osc(&self) -> bool {
        matches!(self.current, TaskStatus::Idle) && self.idle_finalized_by_osc
    }

    /// 距上次收到本终端 PTY 输出的毫秒数。
    ///
    /// 完成归属判据:上层 transcript 轮询报"某会话答完一轮"时,只有本终端 PTY 最近**确有产出**
    /// 才算本终端的完成。否则那是同一个 `~/.claude/projects/<编码cwd>/` 目录下**另一个 claude
    /// 进程**(同项目另一终端 / 另一个终端 app / 甚至 cwd 有损编码把不同项目映射进同一目录)写的
    /// 会话被 `read_for_cwd` 选成 mtime 最新而已 —— 本终端没产出 = 不是本终端答的,不应据此发完成通知。
    pub fn since_last_chunk_ms(&self) -> u128 {
        self.last_chunk_at.elapsed().as_millis()
    }

    /// 距上次看到标题 braille spinner 帧(= agent 真在生成)的毫秒数;从未见过返回 None。
    ///
    /// 比 `since_last_chunk_ms` 强的归属判据:PTY 输出包含键入回显和 codex 空闲状态栏重绘,
    /// "近期有输出"不等于"agent 在生成"。完成归属的换绑/首绑用本判据,堵住
    /// 「同 cwd 外部 agent 答完 → 误归属到本终端(它只是有回显/重绘)」的洞。
    /// 代价:标题不透传的环境(tmux 默认)拿不到 spinner → 换绑/首绑保守跳过。
    pub fn since_last_spinner_ms(&self) -> Option<u128> {
        self.last_spinner_at.map(|t| t.elapsed().as_millis())
    }

    /// 当前终端内的前台程序是否已开启 Bracketed Paste Mode (`CSI ? 2004 h`)。
    pub fn bracketed_paste_enabled(&self) -> bool {
        self.bracketed_paste
    }

    /// 跨任务桥接向空闲终端写入新一轮程序化输入前调用:清空历史 `ring` 残留文本,
    /// 防止 TUI 回显本次粘贴文本时在 `MATCH_LOOKBACK` 回看窗口内误命中上一轮对话残留的授权字样而假闪黄灯中断回车提交。
    pub fn prepare_programmatic_input(&mut self) {
        if self.current != TaskStatus::WaitingInput {
            self.ring.clear();
            self.last_appended = 0;
            self.clear_pending_waiting();
        }
    }

    /// 跨任务桥接向本终端提交新一轮输入(`\r`)时调用:清除上一条命令残留的 `idle_finalized_by_osc`,
    /// 确保后续完成检测只认本次提交之后新到达的 `OSC 133;D` / 输出完成信号。
    pub fn notify_input_submitted(&mut self) {
        self.idle_finalized_by_osc = false;
        self.last_user_input_at = Some(Instant::now());
        self.has_typed_since_submit = false;
        self.clear_pending_waiting();
        self.reset_waiting_burst();
        self.ring.clear();
        self.last_appended = 0;
    }

    fn scan_terminal_modes(&mut self, chunk: &[u8]) {
        // 仅拼接上次末尾未终结的 ESC/CSI 私有模式残片(最多 64B),既支持复合 DECSET/DECRST
        // (`\x1b[?1004;2004h` / `\x1b[?1000;2004;1006l`)与任意分块切分,又避免重放已消费序列。
        let tail_len = usize::from(self.mode_tail_len).min(self.mode_tail.len());
        let mut combined_small = [0u8; 128];
        let scan_buf: Vec<u8>;
        let bytes: &[u8] = if tail_len == 0 {
            chunk
        } else if tail_len + chunk.len() <= combined_small.len() {
            combined_small[..tail_len].copy_from_slice(&self.mode_tail[..tail_len]);
            combined_small[tail_len..tail_len + chunk.len()].copy_from_slice(chunk);
            &combined_small[..tail_len + chunk.len()]
        } else {
            let mut v = Vec::with_capacity(tail_len + chunk.len());
            v.extend_from_slice(&self.mode_tail[..tail_len]);
            v.extend_from_slice(chunk);
            scan_buf = v;
            &scan_buf
        };

        let mut i = 0;
        let mut carry_from: Option<usize> = None;
        while let Some(rel) = bytes[i..].iter().position(|&b| b == 0x1b) {
            let pos = i + rel;
            let rem = &bytes[pos..];
            if rem.len() == 1 {
                carry_from = Some(pos);
                break;
            }
            match rem[1] {
                b'c' => {
                    // RIS full terminal reset
                    self.bracketed_paste = false;
                    i = pos + 2;
                }
                b'[' => {
                    if rem.len() == 2 {
                        carry_from = Some(pos);
                        break;
                    }
                    if rem[2] != b'?' {
                        i = if rem[2] == 0x1b { pos + 2 } else { pos + 3 };
                        continue;
                    }
                    let mut j = 3;
                    while j < rem.len() && (rem[j].is_ascii_digit() || rem[j] == b';') {
                        j += 1;
                    }
                    if j == rem.len() {
                        if rem.len() <= self.mode_tail.len() {
                            carry_from = Some(pos);
                            break;
                        }
                        i = pos + j;
                        continue;
                    }
                    let final_byte = rem[j];
                    if final_byte == b'h' || final_byte == b'l' {
                        let has_2004 = rem[3..j].split(|&b| b == b';').any(|tok| {
                            let trimmed = match tok.iter().position(|&b| b != b'0') {
                                Some(nz) => &tok[nz..],
                                None => b"",
                            };
                            trimmed == b"2004"
                        });
                        if has_2004 {
                            self.bracketed_paste = final_byte == b'h';
                        }
                        i = pos + j + 1;
                    } else {
                        i = if final_byte == 0x1b {
                            pos + j
                        } else {
                            pos + j + 1
                        };
                    }
                }
                _ => {
                    i = pos + 1;
                }
            }
        }

        if let Some(start) = carry_from {
            let carry = &bytes[start..];
            let keep = carry.len().min(self.mode_tail.len());
            self.mode_tail[..keep].copy_from_slice(&carry[..keep]);
            self.mode_tail_len = keep as u8;
        } else {
            self.mode_tail_len = 0;
        }
    }

    /// 喂入一个 chunk,返回新状态(若变化)。
    pub fn feed(&mut self, chunk: &[u8]) -> Option<TaskStatus> {
        if chunk.is_empty() {
            return self.tick();
        }
        self.last_chunk_at = Instant::now();
        self.scan_terminal_modes(chunk);
        let prev = self.current;

        // OSC 133/633 / 0/1/2 / 7 优先
        let scan = self.parse_osc(chunk);
        let append_slice = match (scan.ring_clear_offset, scan.post_unknown_osc_offset) {
            (Some(c), Some(u)) => {
                self.ansi_stripper.reset();
                &chunk[c.max(u).min(chunk.len())..]
            }
            (Some(c), None) => {
                self.ansi_stripper.reset();
                &chunk[c.min(chunk.len())..]
            }
            (None, Some(u)) => {
                self.ansi_stripper.reset();
                &chunk[u.min(chunk.len())..]
            }
            (None, None) => chunk,
        };

        match scan.outcome {
            OscOutcome::StatusChanged | OscOutcome::TitleStopped => {
                // 状态变更类 OSC(133;C / spinner 帧 / spinner→静态)已更新 state,
                // 仍对同 chunk 中的 post-OSC 文本做 append_ring(即使 agent_rules 尚未挂载,
                // 供 0~3s 启动窗口内首次识别到 agent 时补扫信任/授权框)。
                self.append_ring(append_slice);
                if let Some(rules) = self.agent_rules {
                    self.handle_waiting_rules(rules);
                }
            }
            OscOutcome::None => {
                if scan.has_non_unknown_osc_bytes {
                    // 通用规则:任何输出 → running(若不在 waiting_input)
                    // Stalled 状态收到任何输出立即解除回 Running.
                    if self.current != TaskStatus::WaitingInput {
                        self.set_status(TaskStatus::Running);
                        self.idle_finalized_by_osc = false;
                        self.has_been_running = true;
                    }
                    // 始终剥离并维护 16KB ring,确保启动前 0~3s 尚未挂规则时的信任/授权框不丢失。
                    self.append_ring(append_slice);
                    if let Some(rules) = self.agent_rules {
                        self.handle_waiting_rules(rules);
                    }
                }
            }
        }

        // 嗅探 effort: claude 工作动画带 "thinking with <effort> effort"(零侵入).
        // **不**按 agent_rules 把门 —— detector 是用 shell 命令(zsh)创建的, agent_rules
        // 恒为 None(agent 在 shell 里跑), 否则此处永不执行(effort 抓不到的真因).
        // "thinking" 预检省开销; extract_effort 要求完整 "thinking with <word> effort",
        // 是 claude 独有字串, shell 输出几乎不会误命中。
        if scan.has_non_unknown_osc_bytes && contains_subslice(chunk, b"thinking") {
            if let Some(eff) = extract_effort(&strip_ansi(chunk)) {
                self.last_effort = Some(eff);
            }
        }

        if self.current != prev {
            Some(self.current)
        } else {
            None
        }
    }

    /// 周期性 tick(由上层定时调用) — 推进待确认 WaitingInput + 检测 idle 超时 + stalled 超时。
    pub fn tick(&mut self) -> Option<TaskStatus> {
        // 0) 待确认授权弹窗静默满 waiting_confirm_ms → 正式晋升 WaitingInput
        if let Some(pending_at) = self.pending_waiting_at {
            if pending_at.elapsed() >= Duration::from_millis(self.waiting_confirm_ms) {
                self.clear_pending_waiting();
                self.set_status(TaskStatus::WaitingInput);
                self.idle_finalized_by_osc = false;
                self.reset_waiting_burst();
                return Some(TaskStatus::WaitingInput);
            }
            // 仍在确认窗口内:不提前回落 Idle,等待静默确认完成或被后续流式输出撤回。
            return None;
        }
        // 1) Running 持续 IDLE_TIMEOUT_MS 无输出 → Idle
        if self.current == TaskStatus::Running
            && self.last_chunk_at.elapsed() > Duration::from_millis(IDLE_TIMEOUT_MS)
        {
            self.set_status(TaskStatus::Idle);
            // 超时静默 = 普通 idle, **不**算"完成"(by_osc=false)。"完成"靠可靠信号判:
            // feed 路径的 OSC 133;D / 标题 spinner→静态(apply_title), 或上层 transcript
            // (claude stop_reason=end_turn / codex task_complete)。不靠"停了多久"猜完成。
            self.idle_finalized_by_osc = false;
            return Some(TaskStatus::Idle);
        }
        // 2) Idle 状态 + stall 检测开启 + 曾 Running + 等待 agent 响应超阈值 → Stalled.
        //    当用户键入晚于最后一次输出(user_recent)时, 必须从 `last_user_input_at` 起算,
        //    而非 `last_chunk_at` —— 否则空闲 >5min 后用户刚敲一条指令就会立即误报 Stalled。
        //    当仅 title_spinner 仍为 true 时(回显后 API 中途卡死), 从 `last_chunk_at` 起算。
        let wait_elapsed =
            if let Some(input_at) = self.last_user_input_at.filter(|&t| t > self.last_chunk_at) {
                Some(input_at.elapsed())
            } else if self.title_spinner {
                Some(self.last_chunk_at.elapsed())
            } else {
                None
            };
        if self.stall_enabled
            && self.current == TaskStatus::Idle
            && self.has_been_running
            && wait_elapsed.is_some_and(|e| e >= Duration::from_millis(self.stall_threshold_ms))
        {
            self.set_status(TaskStatus::Stalled);
            return Some(TaskStatus::Stalled);
        }
        None
    }

    fn append_ring(&mut self, chunk: &[u8]) {
        let stripped = self.ansi_stripper.strip(chunk);
        self.last_appended = stripped.len();
        if stripped.is_empty() {
            return;
        }
        if stripped.len() >= RING_SIZE {
            self.ring.clear();
            self.ring
                .extend_from_slice(&stripped[stripped.len() - RING_SIZE..]);
        } else {
            let total = self.ring.len() + stripped.len();
            if total > RING_SIZE {
                self.ring.drain(0..(total - RING_SIZE));
            }
            self.ring.extend_from_slice(&stripped);
        }
    }

    /// 统一处理 `waiting_patterns` 匹配、待确认静默窗口的流式撤回, 以及已进入 `WaitingInput` 后的流式突发自愈。
    fn handle_waiting_rules(&mut self, rules: &'static agent::AgentDef) {
        let appended = self.last_appended;
        if self.current == TaskStatus::WaitingInput {
            if appended == 0 {
                return;
            }
            // 若本次新到达的块本身再次命中授权菜单(如 Ink/Ratatui 整帧重绘弹窗),
            // 重置逃逸窗口,保持稳态 WaitingInput。
            if self.match_waiting_window(rules, appended) {
                self.reset_waiting_burst();
                return;
            }
            // 否则在短滑动窗口内累计非命中可见输出: 1Hz TUI 计时器/状态栏小幅刷新不会越界;
            // 若 agent 持续流式输出正文/工具结果(>= 1024B / 1.5s), 说明先前为误命中或弹窗已结束, 自动回 Running。
            let now = Instant::now();
            let reset_window = self.waiting_burst_start.is_none_or(|t| {
                now.duration_since(t) > Duration::from_millis(WAITING_BURST_WINDOW_MS)
            });
            if reset_window {
                self.waiting_burst_start = Some(now);
                self.waiting_burst_bytes = appended;
            } else {
                self.waiting_burst_bytes = self.waiting_burst_bytes.saturating_add(appended);
            }
            if self.waiting_burst_bytes >= WAITING_BURST_ESCAPE_BYTES {
                self.set_status(TaskStatus::Running);
                self.idle_finalized_by_osc = false;
                self.has_been_running = true;
                self.ring.clear();
                self.last_appended = 0;
                self.reset_waiting_burst();
            }
            return;
        }

        if self.pending_waiting_at.is_some() {
            if appended > 0 {
                if self.match_waiting_window(rules, appended) {
                    // 弹窗自身的后续选项(如 Codex 底部选项 3)命中:保留原起点并清零尾随字节。
                    self.pending_after_bytes = 0;
                } else {
                    self.pending_after_bytes = self.pending_after_bytes.saturating_add(appended);
                    if self.pending_after_bytes >= PENDING_WAITING_CANCEL_BYTES {
                        // 命中后紧跟着大量非弹窗流式输出 → 必为正文/代码/日志途经,立即撤回待确认并清 ring!
                        self.clear_pending_waiting();
                        self.ring.clear();
                        self.last_appended = 0;
                    }
                }
            }
            return;
        }

        if self.match_waiting(rules) {
            if self.waiting_confirm_ms == 0 {
                self.set_status(TaskStatus::WaitingInput);
                self.idle_finalized_by_osc = false;
                self.reset_waiting_burst();
            } else {
                self.pending_waiting_at = Some(Instant::now());
                self.pending_after_bytes = 0;
            }
        }
    }

    /// 只扫 ring 尾部窗口(本次追加 + MATCH_LOOKBACK 回看):更早的内容在之前的 chunk 里
    /// 已经扫过, 再扫一遍只是白跑正则. 窗口起点回退到 UTF-8 字符边界, 不切碎多字节字符.
    fn match_waiting(&self, rules: &agent::AgentDef) -> bool {
        self.match_waiting_window(rules, self.last_appended + MATCH_LOOKBACK)
    }

    fn match_waiting_window(&self, rules: &agent::AgentDef, window_bytes: usize) -> bool {
        let len = self.ring.len();
        let mut start = len.saturating_sub(window_bytes);
        while start > 0 && (self.ring[start] & 0xC0) == 0x80 {
            start -= 1;
        }
        let text = String::from_utf8_lossy(&self.ring[start..]);
        rules
            .compiled_patterns()
            .iter()
            .any(|re| re.is_match(&text))
    }

    /// OSC 0/1/2/7/133/633 完整 parser
    /// 形如 `\x1b]<id>;<payload><ST>` ,ST = `\x1b\\` 或 BEL `\x07`。
    ///
    /// 区分状态变更类 OSC(`133;A/B/C/D`、`633;A/B/C/D`、标题 spinner)与元数据类
    /// OSC(`633;P;Cwd=`、OSC 7 `file://`、静态标题): 仅含元数据 OSC 时返回 `OscOutcome::None`,
    /// 确保同 chunk 中的授权框仍被 `append_ring`/`match_waiting` 扫描。
    ///
    /// 支持跨 chunk 重组:仅当真正不完整的已识别 OSC 头落到 chunk 末尾时才进 `osc_carry`;
    /// 跨 chunk 的未知 OSC(如 >8KB 的 OSC 52 / 1337)通过 `in_unknown_osc` 吞掉, 不泄漏为 stdout。
    fn parse_osc(&mut self, chunk: &[u8]) -> OscScan {
        // 窗口重置
        if self.osc_window_start.elapsed() > Duration::from_millis(OSC_RATE_WINDOW_MS) {
            self.osc_window_start = Instant::now();
            self.osc_recent_count = 0;
            self.title_flip_count = 0;
        }

        // Fast path:无 ESC、carry 空且不在跨 chunk 未知 OSC 中 → 不可能有 OSC
        if self.osc_carry.is_empty() && !self.in_unknown_osc && !chunk.contains(&0x1b) {
            return OscScan {
                outcome: OscOutcome::None,
                ring_clear_offset: None,
                post_unknown_osc_offset: None,
                has_non_unknown_osc_bytes: true,
            };
        }

        // Slow path:拼接 carry + chunk
        let carry_len = self.osc_carry.len();
        let buf: std::borrow::Cow<'_, [u8]> = if carry_len == 0 {
            std::borrow::Cow::Borrowed(chunk)
        } else {
            let mut v: Vec<u8> = Vec::with_capacity(carry_len + chunk.len());
            v.extend_from_slice(&self.osc_carry);
            v.extend_from_slice(chunk);
            self.osc_carry.clear();
            std::borrow::Cow::Owned(v)
        };
        let buf: &[u8] = &buf;

        let mut outcome = OscOutcome::None;
        let mut ring_clear_offset: Option<usize> = None;
        let mut post_unknown_osc_offset: Option<usize> = None;
        let mut has_non_unknown_osc_bytes = false;
        let mut i: usize = 0;
        let mut incomplete_start: Option<usize> = None;

        // 若上一 chunk 结束在未知 OSC 内部, 先继续吞掉该未知 OSC 直到终结/中止/超限
        if self.in_unknown_osc {
            let mut resumed = false;
            if self.unknown_osc_prev_esc {
                self.unknown_osc_prev_esc = false;
                if buf.first() == Some(&b'\\') {
                    // 跨 chunk ST (`\x1b` + `\`) 完成
                    self.in_unknown_osc = false;
                    self.unknown_osc_bytes = 0;
                    i = 1;
                    post_unknown_osc_offset = Some(i.saturating_sub(carry_len));
                    resumed = true;
                } else {
                    // 上一 chunk 末尾的 ESC 不是 ST, 而是新转义序列起点: 立即中止未知 OSC
                    self.in_unknown_osc = false;
                    self.unknown_osc_bytes = 0;
                    post_unknown_osc_offset = Some(0);
                    resumed = true;
                }
            }
            if !resumed {
                match find_osc_terminator(buf) {
                    OscTerminator::Complete(_, rel_after) => {
                        self.in_unknown_osc = false;
                        self.unknown_osc_bytes = 0;
                        i = rel_after;
                        post_unknown_osc_offset = Some(i.saturating_sub(carry_len));
                    }
                    OscTerminator::Aborted(rel_resume) => {
                        self.in_unknown_osc = false;
                        self.unknown_osc_bytes = 0;
                        i = rel_resume;
                        post_unknown_osc_offset = Some(i.saturating_sub(carry_len));
                    }
                    OscTerminator::Incomplete => {
                        self.unknown_osc_bytes = self.unknown_osc_bytes.saturating_add(buf.len());
                        if self.unknown_osc_bytes >= STRING_SEQ_MAX_BYTES {
                            self.in_unknown_osc = false;
                            self.unknown_osc_prev_esc = false;
                            self.unknown_osc_bytes = 0;
                            post_unknown_osc_offset = Some(buf.len().saturating_sub(carry_len));
                        } else if buf.last() == Some(&0x1b) {
                            self.unknown_osc_prev_esc = true;
                        }
                        i = buf.len();
                    }
                }
            }
        }

        while i < buf.len() {
            // 寻找 `\x1b]`(OSC introducer)
            if buf[i] != 0x1b {
                has_non_unknown_osc_bytes = true;
                i += 1;
                continue;
            }
            if i + 1 >= buf.len() {
                incomplete_start = Some(i);
                break;
            }
            if buf[i + 1] != b']' {
                // 非 OSC 的 ESC(可能是 CSI),跳过
                has_non_unknown_osc_bytes = true;
                i += 1;
                continue;
            }

            let rest = &buf[i + 2..];

            // OSC 0/1/2 = icon/window title. claude/codex 把工作态写进标题
            // (braille spinner=working / 静态=idle). 单独处理: 走独立翻转限速, 不计入 133/633 限速.
            if rest.len() >= 2 && matches!(rest[0], b'0'..=b'2') && rest[1] == b';' {
                has_non_unknown_osc_bytes = true;
                let payload_start = i + 4;
                match find_osc_terminator(&buf[payload_start..]) {
                    OscTerminator::Incomplete => {
                        incomplete_start = Some(i);
                        break;
                    }
                    OscTerminator::Aborted(rel_resume) => {
                        i = payload_start + rel_resume;
                        continue;
                    }
                    OscTerminator::Complete(rel_end, rel_after) => {
                        let payload = &buf[payload_start..payload_start + rel_end];
                        let after_pos = payload_start + rel_after;
                        match self.apply_title(payload) {
                            TitleEffect::SpinnerActive => {
                                outcome = OscOutcome::StatusChanged;
                                ring_clear_offset = Some(after_pos.saturating_sub(carry_len));
                            }
                            TitleEffect::SpinnerStopped => {
                                outcome = OscOutcome::TitleStopped;
                            }
                            TitleEffect::Unchanged => {}
                        }
                        i = after_pos;
                        continue;
                    }
                }
            }

            // OSC 7 = 标准终端工作目录上报 (`file://<host><percent-encoded-path>`), 元数据类.
            if rest.len() >= 2 && rest[0] == b'7' && rest[1] == b';' {
                has_non_unknown_osc_bytes = true;
                let payload_start = i + 4;
                match find_osc_terminator(&buf[payload_start..]) {
                    OscTerminator::Incomplete => {
                        incomplete_start = Some(i);
                        break;
                    }
                    OscTerminator::Aborted(rel_resume) => {
                        i = payload_start + rel_resume;
                        continue;
                    }
                    OscTerminator::Complete(rel_end, rel_after) => {
                        let payload = &buf[payload_start..payload_start + rel_end];
                        if let Some(path) = parse_osc7_uri(payload) {
                            self.current_cwd = Some(path);
                        }
                        i = payload_start + rel_after;
                        continue;
                    }
                }
            }

            // OSC 9;9 = Windows Terminal / ConPTY 原生工作目录上报 (`\x1b]9;9;<path><ST>`), 元数据类.
            if rest.starts_with(b"9;9;") {
                has_non_unknown_osc_bytes = true;
                let payload_start = i + 6;
                match find_osc_terminator(&buf[payload_start..]) {
                    OscTerminator::Incomplete => {
                        incomplete_start = Some(i);
                        break;
                    }
                    OscTerminator::Aborted(rel_resume) => {
                        i = payload_start + rel_resume;
                        continue;
                    }
                    OscTerminator::Complete(rel_end, rel_after) => {
                        let payload = &buf[payload_start..payload_start + rel_end];
                        if !payload.is_empty() && !payload.contains(&0) {
                            if let Ok(path) = std::str::from_utf8(payload) {
                                self.current_cwd = Some(path.to_owned());
                            }
                        }
                        i = payload_start + rel_after;
                        continue;
                    }
                }
            }

            // OSC 133 / 633: 至少需要 "<id>;<kind>" 5 字节
            if rest.len() >= 5 && (rest.starts_with(b"133;") || rest.starts_with(b"633;")) {
                has_non_unknown_osc_bytes = true;
                let is_633 = rest[0] == b'6';
                let kind_idx = i + 6;
                let kind_byte = buf[kind_idx];

                // 空 kind 防御: 如 `\x1b]133;\x07\x1b]133;D;0\x07` 或 `\x1b]133;\x1b\\...`,
                // kind_byte 本身就是终结/中止字节, 不能吞掉后续合法 OSC。
                match kind_byte {
                    0x07 | 0x18 | 0x1a => {
                        i = kind_idx + 1;
                        continue;
                    }
                    0x1b => {
                        if kind_idx + 1 >= buf.len() {
                            incomplete_start = Some(i);
                            break;
                        }
                        if buf[kind_idx + 1] == b'\\' {
                            i = kind_idx + 2;
                        } else {
                            i = kind_idx;
                        }
                        continue;
                    }
                    _ => {}
                }

                let is_state_osc = matches!(kind_byte, b'A'..=b'D');
                // 限速:仅限速状态变更类 A/B/C/D(不限元数据 633;P/E/F/G);超额时跳过本条但继续扫后续标题 OSC
                if is_state_osc && self.osc_recent_count >= OSC_RATE_LIMIT {
                    match find_osc_terminator(&buf[kind_idx + 1..]) {
                        OscTerminator::Incomplete => {
                            // 超额且不完整:彻底丢弃,不入 carry(防逃逸限速到下一窗口)
                            break;
                        }
                        OscTerminator::Aborted(rel_resume) => {
                            i = kind_idx + 1 + rel_resume;
                            continue;
                        }
                        OscTerminator::Complete(_, rel_after) => {
                            i = kind_idx + 1 + rel_after;
                            continue;
                        }
                    }
                }

                // payload 起点 = kind 之后(可能跟 `;` 分隔,也可能直接 ST)
                let payload_start = if kind_idx + 1 < buf.len() && buf[kind_idx + 1] == b';' {
                    kind_idx + 2
                } else {
                    kind_idx + 1
                };
                match find_osc_terminator(&buf[payload_start..]) {
                    OscTerminator::Incomplete => {
                        incomplete_start = Some(i);
                        break;
                    }
                    OscTerminator::Aborted(rel_resume) => {
                        i = payload_start + rel_resume;
                        continue;
                    }
                    OscTerminator::Complete(rel_payload_end, rel_after) => {
                        let payload = &buf[payload_start..payload_start + rel_payload_end];
                        let after_pos = payload_start + rel_after;
                        let (changed, cleared_ring) = self.apply_osc(is_633, kind_byte, payload);
                        if changed {
                            self.osc_recent_count += 1;
                            outcome = OscOutcome::StatusChanged;
                        }
                        if cleared_ring {
                            ring_clear_offset = Some(after_pos.saturating_sub(carry_len));
                        }
                        i = after_pos;
                        continue;
                    }
                }
            }

            // 末尾截断的已识别 OSC 前缀(如 `\x1b]`, `\x1b]7`, `\x1b]133;`) → 留待下一 chunk 拼接
            if is_known_osc_prefix(rest) {
                incomplete_start = Some(i);
                break;
            }

            // 未知 OSC (如 OSC 8/10/11/52/1337): 跳过整条序列, 绝不放进 osc_carry;
            // 若跨 chunk 未终结, 置 in_unknown_osc 避免后续 chunk 泄漏为 stdout。
            match find_osc_terminator(rest) {
                OscTerminator::Complete(_, rel_after) => {
                    i = i + 2 + rel_after;
                }
                OscTerminator::Aborted(rel_resume) => {
                    i = i + 2 + rel_resume;
                }
                OscTerminator::Incomplete => {
                    if rest.len() < STRING_SEQ_MAX_BYTES {
                        self.in_unknown_osc = true;
                        self.unknown_osc_bytes = rest.len();
                        self.unknown_osc_prev_esc = buf.last() == Some(&0x1b);
                    }
                    break;
                }
            }
        }

        // 不完整的已识别 OSC 头存进 carry
        if let Some(start) = incomplete_start {
            let tail = &buf[start..];
            if tail.len() <= OSC_CARRY_MAX {
                self.osc_carry.extend_from_slice(tail);
            }
            // 超长 → 视为伪造/损坏,丢弃
        }

        OscScan {
            outcome,
            ring_clear_offset,
            post_unknown_osc_offset,
            has_non_unknown_osc_bytes,
        }
    }

    /// 应用解析出的 OSC 133/633 payload 到状态字段。
    /// 返回 `(state_changed_osc, cleared_ring)`:
    /// 仅 `A/B/C/D` 返回 `state_changed_osc = true`(计入限速); 元数据(`633;P`)返回 `(false, false)`。
    fn apply_osc(&mut self, is_633: bool, kind: u8, payload: &[u8]) -> (bool, bool) {
        match kind {
            b'A' | b'B' => {
                // FTCS 133;A=prompt 开始 / B=prompt 结束: shell 就绪、在 prompt 等输入。
                // 仅 133/633;D 标记 idle_finalized_by_osc = true; A/B 在本就 Idle 时保留原值
                // (支持 D 与 A 同 chunk 或相邻 chunk), 否则置 false(防启动 MOTD/首屏 prompt 误报完成)。
                self.title_spinner = false;
                self.clear_pending_waiting();
                self.reset_waiting_burst();
                let mut cleared = false;
                if self.current == TaskStatus::WaitingInput {
                    self.ring.clear();
                    cleared = true;
                }
                if self.current != TaskStatus::Idle {
                    self.idle_finalized_by_osc = false;
                }
                self.set_status(TaskStatus::Idle);
                (true, cleared)
            }
            b'C' => {
                self.set_status(TaskStatus::Running);
                self.idle_finalized_by_osc = false;
                self.has_been_running = true;
                self.clear_pending_waiting();
                self.reset_waiting_burst();
                // 状态转出 WaitingInput: 清空 ring, 否则旧的 `(y/n)` 等残留文本
                // 会在下一个普通输出 chunk 触发 match_waiting, 把状态误弹回 WaitingInput.
                self.ring.clear();
                (true, true)
            }
            b'D' => {
                self.set_status(TaskStatus::Idle);
                self.idle_finalized_by_osc = true;
                self.title_spinner = false;
                self.clear_pending_waiting();
                self.reset_waiting_burst();
                // 同上: 命令结束转 Idle 时清空 ring, 防残留确认提示误命中.
                self.ring.clear();
                (true, true)
            }
            b'P' if is_633 => {
                // 633;P;Cwd=<path>(VSCode 还有 IsWindows= 等其他键,只关心 Cwd) — 纯元数据
                if let Some(raw_path) = payload.strip_prefix(b"Cwd=") {
                    if let Some(path) = unescape_osc633_value(raw_path) {
                        self.current_cwd = Some(path);
                    }
                }
                (false, false)
            }
            _ => (false, false),
        }
    }

    /// 应用 OSC 0/1/2 窗口标题。claude/codex 把工作态编码进标题字形:
    ///   - 含 braille spinner(⠋⠙⠹… U+2801–U+28FF) → 正在工作 → Running(并清 ring 防残留
    ///     上一轮确认提示误命中)。
    ///   - 不含 braille 且**上次在 spin** → spinner 刚停 → 本 turn 结束 → Idle(标 finalized,
    ///     等同 OSC D 的"真完成", 供通知层用)。同 chunk 若 body 有授权框, feed 的 body 正则
    ///     会把 Idle 覆盖成 WaitingInput。
    ///   - 不含 braille 且本就没在 spin → 普通标题变更, 不动状态。
    fn apply_title(&mut self, payload: &[u8]) -> TitleEffect {
        if contains_braille(payload) {
            let is_flip = !self.title_spinner || self.current != TaskStatus::Running;
            if is_flip {
                if self.title_flip_count >= TITLE_FLIP_RATE_LIMIT {
                    return TitleEffect::Unchanged;
                }
                self.title_flip_count += 1;
            }
            self.set_status(TaskStatus::Running);
            self.idle_finalized_by_osc = false;
            self.has_been_running = true;
            self.title_spinner = true;
            self.last_spinner_at = Some(Instant::now());
            self.clear_pending_waiting();
            self.reset_waiting_burst();
            self.ring.clear();
            TitleEffect::SpinnerActive
        } else if self.title_spinner {
            // Windows ConPTY 共享控制台标题: agent 回合中调用 .cmd/cmd.exe/powershell 工具 shim 时
            // 会短暂把标题刷成壳进程路径(无 braille), 必须忽略以免提前误判 turn 完成。
            if is_transient_win_shell_title(payload) {
                return TitleEffect::Unchanged;
            }
            if self.title_flip_count >= TITLE_FLIP_RATE_LIMIT {
                return TitleEffect::Unchanged;
            }
            self.title_flip_count += 1;
            self.title_spinner = false;
            // 若前一个 chunk 已触发 WaitingInput 或处于待确认窗口(授权框先渲染、随后标题 spinner 才停),
            // 严禁把 WaitingInput / 待确认覆盖回 Idle/标真完成,否则"待介入"黄灯闪一下就灭且误弹完成通知。
            if self.current != TaskStatus::WaitingInput && self.pending_waiting_at.is_none() {
                self.set_status(TaskStatus::Idle);
                self.idle_finalized_by_osc = true;
            }
            TitleEffect::SpinnerStopped
        } else {
            TitleEffect::Unchanged
        }
    }
}

struct OscScan {
    outcome: OscOutcome,
    ring_clear_offset: Option<usize>,
    post_unknown_osc_offset: Option<usize>,
    has_non_unknown_osc_bytes: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OscOutcome {
    None,
    StatusChanged,
    TitleStopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TitleEffect {
    Unchanged,
    SpinnerActive,
    SpinnerStopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OscTerminator {
    /// 合法终结符: `(payload_end_relative, after_terminator_relative)`
    Complete(usize, usize),
    /// 未见终结符且到达缓冲区末尾(可能跨 chunk)
    Incomplete,
    /// 畸形/中止(遇到非 ST 的 ESC, 或 CAN 0x18 / SUB 0x1a): 给出外层恢复扫描的相对偏移
    Aborted(usize),
}

fn is_known_osc_prefix(rest: &[u8]) -> bool {
    matches!(
        rest,
        b"" | b"0"
            | b"1"
            | b"2"
            | b"7"
            | b"9"
            | b"9;"
            | b"9;9"
            | b"13"
            | b"133"
            | b"133;"
            | b"6"
            | b"63"
            | b"633"
            | b"633;"
    )
}

/// 识别 Windows ConPTY 在子进程调用 `.cmd` / `cmd.exe` / `powershell.exe` / `pwsh.exe` 时
/// 短暂覆盖控制台窗口标题产生的瞬态壳标题(大小写不敏感, 不含 braille)。
fn is_transient_win_shell_title(payload: &[u8]) -> bool {
    let s = String::from_utf8_lossy(payload);
    let lower = s.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    const SUFFIXES: &[&str] = &[
        "cmd.exe",
        "powershell.exe",
        "pwsh.exe",
        "command prompt",
        "windows powershell",
    ];
    if SUFFIXES.iter().any(|suf| lower.ends_with(suf)) {
        return true;
    }
    const PATH_CONTAINS: &[&str] = &[r"\cmd.exe", r"\powershell.exe", r"\pwsh.exe"];
    PATH_CONTAINS.iter().any(|pat| lower.contains(pat))
}

/// 解码 VS Code OSC 633;P 转义值: 仅在 `\` 后紧跟 `\` 或 `xHH` 时反转义,
/// 其余 `\` 原样保留(兼容未转义的 Windows 路径如 `C:\Users\alice`); 拒绝空串、NUL 与非法 UTF-8。
fn unescape_osc633_value(raw: &[u8]) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'\\' && i + 1 < raw.len() {
            if raw[i + 1] == b'\\' {
                out.push(b'\\');
                i += 2;
                continue;
            }
            if raw[i + 1] == b'x' && i + 3 < raw.len() {
                if let (Some(hi), Some(lo)) = (hex_val(raw[i + 2]), hex_val(raw[i + 3])) {
                    let b = (hi << 4) | lo;
                    if b == 0 {
                        return None;
                    }
                    out.push(b);
                    i += 4;
                    continue;
                }
            }
        }
        if raw[i] == 0 {
            return None;
        }
        out.push(raw[i]);
        i += 1;
    }
    if out.is_empty() {
        return None;
    }
    String::from_utf8(out).ok()
}

fn local_hostnames() -> &'static Vec<String> {
    static HOSTS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    HOSTS.get_or_init(|| {
        let mut names = Vec::new();
        let mut push_name = |raw: &str| {
            let s = raw.trim().to_ascii_lowercase();
            if s.is_empty() {
                return;
            }
            if !names.contains(&s) {
                names.push(s.clone());
            }
            if let Some((short, _)) = s.split_once('.') {
                if !short.is_empty() && !names.iter().any(|n| n == short) {
                    names.push(short.to_string());
                }
            } else {
                let mdns = format!("{s}.local");
                if !names.contains(&mdns) {
                    names.push(mdns);
                }
            }
        };
        #[cfg(unix)]
        {
            let mut buf = [0u8; 256];
            // SAFETY: buf 为 256 字节有效可写栈缓冲, gethostname 写入长度不超过 buf.len()。
            if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0 {
                let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
                if let Ok(s) = std::str::from_utf8(&buf[..end]) {
                    push_name(s);
                }
            }
        }
        #[cfg(windows)]
        {
            if let (Ok(computer), Ok(domain)) = (
                std::env::var("COMPUTERNAME"),
                std::env::var("USERDNSDOMAIN"),
            ) {
                let computer = computer.trim();
                let domain = domain.trim();
                if !computer.is_empty() && !domain.is_empty() {
                    push_name(&format!("{computer}.{domain}"));
                }
            }
        }
        for var in ["HOSTNAME", "COMPUTERNAME"] {
            if let Ok(v) = std::env::var(var) {
                push_name(&v);
            }
        }
        names
    })
}

fn is_local_osc7_host(host: &str) -> bool {
    if host.is_empty() || host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let h = host.to_ascii_lowercase();
    local_hostnames().iter().any(|local| local == &h)
}

/// 解析本机 `file://` URI(供 OSC 8 超链接与 `open_external` 共用):
/// - 校验 `file://` 前缀并拒绝控制字符与远端主机名(仅放行空 host / `localhost` / 本机 hostname);
/// - 在百分号解码前剥离 URI `?query` 与 `#fragment`(如 `#L42` / `?line=10`),而编码态 `%23`/`%3F`
///   仍能正常还原为文件名中的 `#`/`?`;
/// - 解码 `%XX` UTF-8 字节,拒绝空路径、畸形编码、NUL,并剥离 Windows 盘符路径前导 `/`。
pub fn parse_local_file_uri(uri: &str) -> Option<String> {
    let trimmed = uri.trim();
    if trimmed.len() < 7
        || !trimmed.as_bytes()[..7].eq_ignore_ascii_case(b"file://")
        || trimmed.chars().any(|c| c.is_control())
    {
        return None;
    }
    let without_query_or_frag = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    parse_osc7_uri(without_query_or_frag.as_bytes())
}

/// 解析 OSC 7 payload: `file://<host><percent-encoded-path>` (支持 `file://localhost/path`、
/// `file://<local-hostname>/path` 与 `file:///path`)。
/// - 先在原始字节层面校验 ASCII `file://` 前缀, 防止多字节 UTF-8 在字节 7 切片 panic;
/// - 拒绝远程主机(如 SSH 会话里的远端主机名), 防止远端路径污染本地 cwd;
/// - 解码 `%XX` UTF-8 字节并拒绝空路径、畸形百分号编码、NUL 与非法 UTF-8;
/// - 剥离 Windows 盘符路径前导 `/` (`file:///C:/Users/a` → `C:/Users/a`)。
fn parse_osc7_uri(payload: &[u8]) -> Option<String> {
    if payload.len() < 7 || !payload[..7].eq_ignore_ascii_case(b"file://") {
        return None;
    }
    let s = std::str::from_utf8(payload).ok()?;
    let rest = &s[7..];
    let slash = rest.find('/')?;
    let host = &rest[..slash];
    if !is_local_osc7_host(host) {
        return None;
    }
    let encoded = &rest[slash..];
    let bytes = encoded.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_val(bytes[i + 1])?;
            let lo = hex_val(bytes[i + 2])?;
            let b = (hi << 4) | lo;
            if b == 0 {
                return None;
            }
            decoded.push(b);
            i += 3;
        } else {
            if bytes[i] == 0 {
                return None;
            }
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    let path = String::from_utf8(decoded).ok()?;
    if path.is_empty() {
        return None;
    }
    // Windows 盘符 URI: `file:///C:/Users/alice` → `C:/Users/alice`,
    // `file://MYPC/C:\Users\alice` → `C:\Users\alice`, `file:///C:` → `C:`
    let pb = path.as_bytes();
    if pb.len() >= 3
        && pb[0] == b'/'
        && pb[1].is_ascii_alphabetic()
        && pb[2] == b':'
        && (pb.len() == 3 || matches!(pb[3], b'/' | b'\\'))
    {
        return Some(path[1..].to_string());
    }
    Some(path)
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 标题里是否含非空 braille 字符(U+2801–U+28FF)。agent 的 spinner 动画帧都在此区间,
/// 出现即表示"正在工作"。严格校验完整 3 字节 UTF-8(排除空白 U+2800 与截断 2 字节)。
fn contains_braille(payload: &[u8]) -> bool {
    payload.windows(3).any(|w| {
        w[0] == 0xE2
            && matches!(
                (w[1], w[2]),
                (0xA0, 0x81..=0xBF) | (0xA1..=0xA3, 0x80..=0xBF)
            )
    })
}

/// 子串包含(廉价 pre-check, 避免对每个 chunk 都 strip_ansi)。
fn contains_subslice(hay: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || hay.len() < needle.len() {
        return false;
    }
    hay.windows(needle.len()).any(|w| w == needle)
}

/// 从 claude 工作动画 "thinking with <effort> effort" 抠 reasoning effort 等级。
/// 例: "✶ Working… (4s · ↓82 tokens · thinking with xhigh effort)" → "xhigh"。
/// 零侵入(PTY 输出里就有), 不依赖 hook 写 transcript。
fn extract_effort(stripped: &[u8]) -> Option<String> {
    const PREFIX: &str = "thinking with ";
    const SUFFIX: &str = " effort";
    let s = String::from_utf8_lossy(stripped);
    let mut offset = 0;
    while let Some(rel) = s[offset..].find(PREFIX) {
        let start = offset + rel + PREFIX.len();
        let rest = &s[start..];
        let word_len = rest
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric())
            .count();
        if word_len > 0 && rest[word_len..].starts_with(SUFFIX) {
            return Some(rest[..word_len].to_string());
        }
        offset = start;
    }
    None
}

/// 在 OSC payload 后扫描终结符。
/// 合法终结符: BEL(`\x07`) 或 ST(`\x1b\\`)。
/// 中止条件: CAN(`\x18`)、SUB(`\x1a`) 或非 ST 的未转义 ESC(`\x1b` 后非 `\\`),
/// 避免畸形未终结 OSC 吞掉同 chunk 后续合法 OSC。
fn find_osc_terminator(s: &[u8]) -> OscTerminator {
    let mut j = 0;
    while j < s.len() {
        match s[j] {
            0x07 => return OscTerminator::Complete(j, j + 1),
            0x18 | 0x1a => return OscTerminator::Aborted(j + 1),
            0x1b => {
                if j + 1 >= s.len() {
                    // 末尾孤立 ESC 可能是跨 chunk 的 ST 前半截
                    return OscTerminator::Incomplete;
                }
                if s[j + 1] == b'\\' {
                    return OscTerminator::Complete(j, j + 2);
                }
                // 新逃逸序列起点 → 当前 OSC 中止, 从该 ESC 处恢复扫描
                return OscTerminator::Aborted(j);
            }
            _ => j += 1,
        }
    }
    OscTerminator::Incomplete
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StripState {
    Ground,
    Esc,
    EscIntermediate,
    Csi {
        len: usize,
        /// 解析首段十进制参数(如 `CSI row;col H` 中的 `row`), 供行变化时还原 `\n`
        first_param: u16,
        first_param_done: bool,
    },
    /// 控制字符串: OSC (`\x1b]`) / DCS (`\x1bP`) / APC (`\x1b_`) / PM (`\x1b^`) / SOS (`\x1bX`)
    StringSeq {
        is_osc: bool,
        len: usize,
    },
    StringEsc {
        is_osc: bool,
        len: usize,
    },
}

/// 有状态 ANSI / 控制序列剥离器: 跨 chunk 处理 CSI、OSC、DCS、APC、PM、SOS、字符集指定,
/// 并在 Ratatui/ConPTY 跨行光标定位时还原 `\n`、同行定位时补单空格, 防止粘连或合并多行破坏行首锚定正则。
#[derive(Debug, Clone)]
struct AnsiStripper {
    state: StripState,
    last_csi_row: Option<u16>,
    had_output_since_nl: bool,
}

impl Default for AnsiStripper {
    fn default() -> Self {
        Self {
            state: StripState::Ground,
            last_csi_row: None,
            had_output_since_nl: false,
        }
    }
}

impl AnsiStripper {
    fn reset(&mut self) {
        self.state = StripState::Ground;
        self.last_csi_row = None;
        self.had_output_since_nl = false;
    }

    fn dispatch_esc(&mut self, b: u8) {
        self.state = match b {
            b'[' => StripState::Csi {
                len: 0,
                first_param: 0,
                first_param_done: false,
            },
            b']' => StripState::StringSeq {
                is_osc: true,
                len: 0,
            },
            b'P' | b'_' | b'^' | b'X' => StripState::StringSeq {
                is_osc: false,
                len: 0,
            },
            0x20..=0x2f => StripState::EscIntermediate,
            0x1b => StripState::Esc,
            _ => StripState::Ground,
        };
    }

    fn strip(&mut self, input: &[u8]) -> Vec<u8> {
        if self.state == StripState::Ground && !input.contains(&0x1b) {
            if let Some(&last) = input.last() {
                if last == b'\n' {
                    self.had_output_since_nl = false;
                    self.last_csi_row = None;
                } else {
                    self.had_output_since_nl = last != b'\r';
                }
            }
            return input.to_vec();
        }
        let mut out = Vec::with_capacity(input.len());
        for &b in input {
            match self.state {
                StripState::Ground => {
                    if b == 0x1b {
                        self.state = StripState::Esc;
                    } else {
                        if b == b'\n' {
                            self.had_output_since_nl = false;
                            self.last_csi_row = None;
                        } else {
                            self.had_output_since_nl = b != b'\r';
                        }
                        out.push(b);
                    }
                }
                StripState::Esc => {
                    self.dispatch_esc(b);
                }
                StripState::EscIntermediate => {
                    if (0x20..=0x2f).contains(&b) {
                        // 继续消费中间字节
                    } else if b == 0x1b {
                        self.state = StripState::Esc;
                    } else {
                        self.state = StripState::Ground;
                    }
                }
                StripState::Csi {
                    len,
                    first_param,
                    first_param_done,
                } => {
                    if (0x40..=0x7e).contains(&b) {
                        // 区分跨行光标定位(补 `\n`, 供全屏 Ratatui/ConPTY 还原视觉行边界)与
                        // 同行水平光标移动(补单空格, 避免 ConPTY `\x1b[1C` / 同行 `\x1b[r;cH` 粘连单词)。
                        match b {
                            b'H' | b'f' => {
                                let row = if first_param == 0 { 1 } else { first_param };
                                let row_changed = self.last_csi_row.is_some_and(|prev| prev != row);
                                self.last_csi_row = Some(row);
                                if row_changed {
                                    if self.had_output_since_nl {
                                        out.push(b'\n');
                                        self.had_output_since_nl = false;
                                    }
                                } else if !out.is_empty()
                                    && !matches!(out.last(), Some(b' ' | b'\n' | b'\r'))
                                {
                                    out.push(b' ');
                                }
                            }
                            b'A' | b'B' | b'E' | b'F' | b'd' => {
                                self.last_csi_row = None;
                                if self.had_output_since_nl {
                                    out.push(b'\n');
                                    self.had_output_since_nl = false;
                                }
                            }
                            b'C' | b'G'
                                if !out.is_empty()
                                    && !matches!(out.last(), Some(b' ' | b'\n' | b'\r')) =>
                            {
                                out.push(b' ');
                            }
                            _ => {}
                        }
                        self.state = StripState::Ground;
                    } else if matches!(b, 0x07 | 0x18 | 0x1a) {
                        self.state = StripState::Ground;
                    } else if b == 0x1b {
                        self.state = StripState::Esc;
                    } else if len + 1 >= CSI_MAX_BYTES {
                        self.state = StripState::Ground;
                    } else {
                        let (next_param, next_done) = if !first_param_done {
                            if b.is_ascii_digit() {
                                (
                                    first_param
                                        .saturating_mul(10)
                                        .saturating_add(u16::from(b - b'0')),
                                    false,
                                )
                            } else {
                                (first_param, true)
                            }
                        } else {
                            (first_param, true)
                        };
                        self.state = StripState::Csi {
                            len: len + 1,
                            first_param: next_param,
                            first_param_done: next_done,
                        };
                    }
                }
                StripState::StringSeq { is_osc, len } => {
                    if (is_osc && b == 0x07) || matches!(b, 0x18 | 0x1a) {
                        self.state = StripState::Ground;
                    } else if b == 0x1b {
                        self.state = StripState::StringEsc { is_osc, len };
                    } else if len + 1 >= STRING_SEQ_MAX_BYTES {
                        self.state = StripState::Ground;
                    } else {
                        self.state = StripState::StringSeq {
                            is_osc,
                            len: len + 1,
                        };
                    }
                }
                StripState::StringEsc { is_osc, len } => {
                    if b == b'\\' || (is_osc && b == 0x07) || matches!(b, 0x18 | 0x1a) {
                        self.state = StripState::Ground;
                    } else if b == 0x1b {
                        self.state = StripState::StringEsc { is_osc, len };
                    } else {
                        // 非 ST 的 ESC 序列: 中止当前控制串并按新 ESC 派发
                        self.dispatch_esc(b);
                    }
                }
            }
        }
        out
    }
}

/// 单块 ANSI 序列剥离(供 extract_effort、跨任务终端输出读取与单测使用)
pub fn strip_ansi_bytes(input: &[u8]) -> Vec<u8> {
    AnsiStripper::default().strip(input)
}

fn strip_ansi(input: &[u8]) -> Vec<u8> {
    strip_ansi_bytes(input)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc_133_finished_sets_idle() {
        let mut d = StatusDetector::new("zsh");
        let _ = d.feed(b"hello");
        assert_eq!(d.current(), TaskStatus::Running);
        let _ = d.feed(b"\x1b]133;D;0\x1b\\");
        assert_eq!(d.current(), TaskStatus::Idle);
    }

    #[test]
    fn osc_133_prompt_ready_is_idle_not_waiting() {
        // FTCS 133;A=prompt 就绪 应判 Idle(灰), 不能是 WaitingInput(黄)。
        // shell 集成注入后每个 prompt 都发 D+A, 空 shell 不该恒黄。
        let mut d = StatusDetector::new("zsh");
        let _ = d.feed(b"\x1b]133;D;0\x1b\\\x1b]133;A\x1b\\");
        assert_eq!(d.current(), TaskStatus::Idle);
        assert!(d.idle_by_osc(), "prompt-ready 应是 OSC 确认的 Idle");
    }

    #[test]
    fn claude_trust_folder_detected() {
        // 实测首次进目录的"信任此文件夹"框
        let mut d = StatusDetector::new("claude");
        let _ = d.feed(b"1. Yes, I trust this folder");
        assert_eq!(d.current(), TaskStatus::WaitingInput);
    }

    #[test]
    fn claude_prose_does_not_false_trigger_yellow() {
        // 校准后:agent 正文里的泛化确认语 / (y/n) 不再误触发黄灯。
        // (只认菜单独有措辞 → 减少 agent 工作期间的假 WaitingInput)
        let mut d = StatusDetector::new("claude");
        let _ = d.feed(b"I'll proceed. Do you want to proceed with option A? (y/n)");
        assert_eq!(
            d.current(),
            TaskStatus::Running,
            "泛化措辞不应误判为 WaitingInput"
        );
    }

    #[test]
    fn gemini_proceed_detected() {
        let mut d = StatusDetector::new("gemini");
        let _ = d.feed(b"Apply changes? ");
        assert_eq!(d.current(), TaskStatus::WaitingInput);
    }

    #[test]
    fn cursor_accept_detected() {
        let mut d = StatusDetector::new("cursor-agent");
        let _ = d.feed(b"Keep changes? ");
        assert_eq!(d.current(), TaskStatus::WaitingInput);
    }

    #[test]
    fn cline_approve_detected() {
        let mut d = StatusDetector::new("cline");
        let _ = d.feed(b"Approve? [y/n]");
        assert_eq!(d.current(), TaskStatus::WaitingInput);
    }

    #[test]
    fn opencode_confirm_detected() {
        let mut d = StatusDetector::new("opencode");
        let _ = d.feed(b"Please confirm before continuing?");
        assert_eq!(d.current(), TaskStatus::WaitingInput);

        // 普通叙述里的 "confirm" 不应误触发黄灯
        let mut d2 = StatusDetector::new("opencode");
        let _ = d2.feed(b"I can confirm the build passes now.");
        assert_eq!(d2.current(), TaskStatus::Running);
    }

    #[test]
    fn copilot_allow_detected() {
        let mut d = StatusDetector::new("ghcs");
        let _ = d.feed(b"Allow this command to run?");
        assert_eq!(d.current(), TaskStatus::WaitingInput);
    }

    #[test]
    fn kimi_chinese_prompt_detected() {
        // Kimi 是 Moonshot 国产 agent, 中文 prompt 是常态
        let mut d = StatusDetector::new("kimi");
        let _ = d.feed("是否继续执行?".as_bytes());
        assert_eq!(d.current(), TaskStatus::WaitingInput);
    }

    #[test]
    fn droid_continue_detected() {
        let mut d = StatusDetector::new("droid");
        let _ = d.feed(b"Continue? (y/n)");
        assert_eq!(d.current(), TaskStatus::WaitingInput);
    }

    #[test]
    fn amp_approve_detected() {
        let mut d = StatusDetector::new("amp");
        let _ = d.feed(b"Approve and continue?");
        assert_eq!(d.current(), TaskStatus::WaitingInput);

        // 普通叙述里的 "approve"/"proceed" 不应误触发黄灯
        let mut d2 = StatusDetector::new("amp");
        let _ = d2.feed(b"I will proceed after the reviewer can approve the PR.");
        assert_eq!(d2.current(), TaskStatus::Running);
    }

    #[test]
    fn unknown_command_no_rules() {
        // 普通 shell 不应被 agent 规则误命中
        let mut d = StatusDetector::new("zsh");
        let _ = d.feed(b"Do you want to proceed? (y/n)");
        // 没有 agent 规则,只有 idle/running 状态机, 当前应是 Running 而非 WaitingInput
        assert_eq!(d.current(), TaskStatus::Running);
    }

    #[test]
    fn pick_rules_handles_path_and_case() {
        // basename + lowercase 处理
        assert!(pick_rules("/usr/local/bin/claude").is_some());
        assert!(pick_rules("CLAUDE-CODE").is_some());
        assert!(pick_rules("cursor-agent").is_some());
        assert!(pick_rules("vim").is_none());
    }

    #[test]
    fn idle_after_silence() {
        let mut d = StatusDetector::new("zsh");
        let _ = d.feed(b"x");
        assert_eq!(d.current(), TaskStatus::Running);
        std::thread::sleep(std::time::Duration::from_millis(IDLE_TIMEOUT_MS + 50));
        assert_eq!(d.tick(), Some(TaskStatus::Idle));
    }

    #[test]
    fn since_last_chunk_resets_on_feed_grows_on_silence() {
        // 完成归属窗口判据:刚收到 PTY 输出 → 距上次产出极小;静默后单调增长。
        let mut d = StatusDetector::new("zsh");
        let _ = d.feed(b"output");
        assert!(
            d.since_last_chunk_ms() < 500,
            "刚 feed 应几乎为 0,实际 {}ms",
            d.since_last_chunk_ms()
        );
        std::thread::sleep(std::time::Duration::from_millis(120));
        assert!(
            d.since_last_chunk_ms() >= 100,
            "静默 120ms 后应 ≥100ms,实际 {}ms",
            d.since_last_chunk_ms()
        );
        // 再来一拍输出 → 重新归零
        let _ = d.feed(b"more");
        assert!(d.since_last_chunk_ms() < 500, "再 feed 后应重置");
    }

    // Stalled 状态机
    #[test]
    fn stall_not_triggered_when_disabled() {
        // 默认 stall_enabled=false (普通 shell), 久不输出也不升 Stalled
        let mut d = StatusDetector::new("zsh");
        let _ = d.feed(b"hello");
        d.mark_user_input();
        // 模拟超过 idle timeout
        std::thread::sleep(std::time::Duration::from_millis(IDLE_TIMEOUT_MS + 50));
        let _ = d.tick();
        assert_eq!(d.current(), TaskStatus::Idle);
        // 把 last_chunk_at 拉远 (借助小阈值)
        d.enable_stall_detection(50);
        d.mark_user_input(); // 用户提了问 + 没回应 → 才能升 Stalled
                             // 阈值开启前 last_chunk_at 已经 > 50ms, 立刻 tick 应升 Stalled
        std::thread::sleep(std::time::Duration::from_millis(60));
        let r = d.tick();
        assert_eq!(r, Some(TaskStatus::Stalled));
    }

    #[test]
    fn stall_cleared_by_new_output() {
        let mut d = StatusDetector::new("claude");
        d.enable_stall_detection(50);
        let _ = d.feed(b"thinking...");
        d.mark_user_input(); // 模拟用户后续提问 (last_user_input > last_chunk_at)
                             // 必须等过 IDLE_TIMEOUT_MS (800ms) 才能让 Running -> Idle, 再让 Idle -> Stalled
        std::thread::sleep(std::time::Duration::from_millis(IDLE_TIMEOUT_MS + 60));
        let _ = d.tick(); // Running -> Idle
        let _ = d.tick(); // Idle -> Stalled (此时 elapsed 已 > 50ms 远超 stall 阈值)
        assert_eq!(d.current(), TaskStatus::Stalled);
        // 任何新输出 -> Running
        let r = d.feed(b"continuing");
        assert_eq!(r, Some(TaskStatus::Running));
        assert_eq!(d.current(), TaskStatus::Running);
    }

    #[test]
    fn stall_disabled_restores_idle() {
        // disable_stall_detection 在 Stalled 状态时应转回 Idle
        let mut d = StatusDetector::new("claude");
        d.enable_stall_detection(50);
        let _ = d.feed(b"x");
        d.mark_user_input();
        std::thread::sleep(std::time::Duration::from_millis(IDLE_TIMEOUT_MS + 60));
        let _ = d.tick(); // -> Idle
        let _ = d.tick(); // -> Stalled
        assert_eq!(d.current(), TaskStatus::Stalled);
        let r = d.disable_stall_detection();
        assert_eq!(r, Some(TaskStatus::Idle));
        assert_eq!(d.current(), TaskStatus::Idle);
    }

    // 修复"纯 idle 终端误报 Stalled".
    // 新开窗口 + 无输入 → 从未 Running → 不应升 Stalled.
    #[test]
    fn never_running_never_stalls() {
        let mut d = StatusDetector::new("claude");
        d.enable_stall_detection(50);
        // 从不 feed 任何输出 — has_been_running 始终 false
        std::thread::sleep(std::time::Duration::from_millis(IDLE_TIMEOUT_MS + 100));
        let r1 = d.tick();
        let r2 = d.tick();
        assert_eq!(
            r1, None,
            "tick should not promote never-running detector to Stalled"
        );
        assert_eq!(r2, None);
        assert_eq!(d.current(), TaskStatus::Idle);
    }

    // 核心场景 — claude/codex 跑完任务后等输入 (没用户操作) 不应升 Stalled.
    // 没有 mark_user_input 调用 = 用户没提任何问 = "去喝咖啡了" = 不是卡住.
    #[test]
    fn agent_finished_idle_without_user_input_never_stalls() {
        let mut d = StatusDetector::new("claude");
        d.enable_stall_detection(50);
        // 模拟 agent 跑完任务输出
        let _ = d.feed(b"Done. Result: ...");
        std::thread::sleep(std::time::Duration::from_millis(IDLE_TIMEOUT_MS + 60));
        let _ = d.tick(); // Running -> Idle
        assert_eq!(d.current(), TaskStatus::Idle);
        // 用户从不提问. 远超 stall_threshold 也不升 Stalled.
        std::thread::sleep(std::time::Duration::from_millis(200));
        let r = d.tick();
        assert_eq!(r, None, "agent finished + 用户未提问 不算 Stalled");
        assert_eq!(d.current(), TaskStatus::Idle);
    }

    // 核心场景 — 用户提问后 agent 沉默 → 才是真卡住.
    #[test]
    fn stall_fires_only_when_user_waited_after_silence() {
        let mut d = StatusDetector::new("claude");
        d.enable_stall_detection(50);
        // agent 跑完任务输出, 用户读到 prompt
        let _ = d.feed(b"Done.");
        std::thread::sleep(std::time::Duration::from_millis(IDLE_TIMEOUT_MS + 60));
        let _ = d.tick(); // -> Idle
                          // 用户提了新问题, agent 没回应任何输出.
        d.mark_user_input();
        std::thread::sleep(std::time::Duration::from_millis(80)); // 远超 50ms 阈值
        let r = d.tick();
        assert_eq!(
            r,
            Some(TaskStatus::Stalled),
            "用户已提问但 agent 沉默 → Stalled"
        );
    }

    // agent echo 用户输入后停止 → 视为已响应, 不升 Stalled (保守策略).
    #[test]
    fn user_input_followed_by_agent_echo_does_not_stall() {
        let mut d = StatusDetector::new("claude");
        d.enable_stall_detection(50);
        let _ = d.feed(b"Done.");
        std::thread::sleep(std::time::Duration::from_millis(IDLE_TIMEOUT_MS + 60));
        let _ = d.tick(); // -> Idle
                          // 用户提问, agent echo 回显 (=输出, last_chunk_at 又更新)
        d.mark_user_input();
        let _ = d.feed(b"user-message-echo");
        std::thread::sleep(std::time::Duration::from_millis(IDLE_TIMEOUT_MS + 60));
        let _ = d.tick(); // Running -> Idle
                          // 此时 last_user_input < last_chunk_at, 不再视为"用户在等"
        std::thread::sleep(std::time::Duration::from_millis(80));
        let r = d.tick();
        assert_eq!(
            r, None,
            "agent 有 echo 输出 → 已响应, 即便后续沉默也不升 Stalled"
        );
    }

    #[test]
    fn waiting_input_not_overridden_by_stall() {
        // WaitingInput 不应被 Stalled 覆盖 (已知在等用户, 不是卡)
        let mut d = StatusDetector::new("claude");
        d.enable_stall_detection(50);
        let _ = d.feed(b"3. No, and tell Claude what to do differently");
        assert_eq!(d.current(), TaskStatus::WaitingInput);
        std::thread::sleep(std::time::Duration::from_millis(60));
        let r = d.tick();
        assert_eq!(r, None, "tick should not promote WaitingInput to Stalled");
        assert_eq!(d.current(), TaskStatus::WaitingInput);
    }

    #[test]
    fn strip_csi() {
        let s = strip_ansi(b"\x1b[31mhello\x1b[0m world");
        assert_eq!(s, b"hello world");
    }

    /// OSC 限速 — 1 秒内 >10 个事件 应被丢弃,不影响 current_status
    #[test]
    fn osc_rate_limit_drops_excess() {
        let mut d = StatusDetector::new("zsh");
        // 一次喂 30 个 OSC 133;D(idle)在同一窗口内
        let mut buf = Vec::with_capacity(30 * 8);
        for _ in 0..30 {
            buf.extend_from_slice(b"\x1b]133;D\x1b\\");
        }
        let _ = d.feed(&buf);
        // 状态仍合法(最后一次 D 在第 11 次时被限速拒绝;但前 10 次合法已落地 idle)
        assert_eq!(d.current(), TaskStatus::Idle);
        // 关键断言:计数器封顶在限制值,未无限增长
        // (访问私有字段;使用 cfg(test) 内部已可见)
        assert!(d.osc_recent_count <= OSC_RATE_LIMIT);
    }

    /// idle_by_osc: OSC D 触发的 Idle 标记 true
    #[test]
    fn idle_by_osc_true_when_d_triggered() {
        let mut d = StatusDetector::new("zsh");
        let _ = d.feed(b"output");
        let _ = d.feed(b"\x1b]133;D;0\x1b\\");
        assert_eq!(d.current(), TaskStatus::Idle);
        assert!(d.idle_by_osc(), "OSC D 触发的 Idle 应标记 by_osc=true");
    }

    /// idle_by_osc: timeout 触发的 Idle 标记 false(ping 误判防护)
    #[test]
    fn idle_by_osc_false_when_timeout_triggered() {
        let mut d = StatusDetector::new("zsh");
        let _ = d.feed(b"ping output");
        std::thread::sleep(std::time::Duration::from_millis(IDLE_TIMEOUT_MS + 50));
        assert_eq!(d.tick(), Some(TaskStatus::Idle));
        assert!(!d.idle_by_osc(), "timeout 触发的 Idle 应标记 by_osc=false");
    }

    /// idle_by_osc: 转 Running 后再 timeout 不应继承上次的 osc 标记
    #[test]
    fn idle_by_osc_clears_on_new_command() {
        let mut d = StatusDetector::new("zsh");
        // 先 OSC D → Idle by_osc=true
        let _ = d.feed(b"\x1b]133;D;0\x1b\\");
        assert!(d.idle_by_osc());
        // 新 chunk → Running, 清掉
        let _ = d.feed(b"more output");
        assert_eq!(d.current(), TaskStatus::Running);
        // timeout → Idle 应该 by_osc=false
        std::thread::sleep(std::time::Duration::from_millis(IDLE_TIMEOUT_MS + 50));
        let _ = d.tick();
        assert!(!d.idle_by_osc(), "新命令后 timeout 不应继承上次 OSC D 标记");
    }

    /// OSC 633;P;Cwd= 捕获 cwd
    #[test]
    fn osc_633_p_cwd_captured() {
        let mut d = StatusDetector::new("zsh");
        let _ = d.feed(b"\x1b]633;P;Cwd=/Users/demo/dev/VibeTerm\x1b\\");
        assert_eq!(d.current_cwd(), Some("/Users/demo/dev/VibeTerm"));
    }

    /// BEL 终结符也支持(替代 ST)
    #[test]
    fn osc_terminated_by_bel() {
        let mut d = StatusDetector::new("zsh");
        let _ = d.feed(b"\x1b]133;D;7\x07");
        assert_eq!(d.current(), TaskStatus::Idle);
    }

    /// 跨 chunk 携带 cwd payload(carry 容量足够)
    #[test]
    fn osc_633_cwd_split_across_chunks() {
        let mut d = StatusDetector::new("zsh");
        let _ = d.feed(b"\x1b]633;P;Cwd=/Users/demo/");
        assert_eq!(d.current_cwd(), None, "未见 ST,不应过早 commit");
        let _ = d.feed(b"workspace\x1b\\");
        assert_eq!(d.current_cwd(), Some("/Users/demo/workspace"));
    }

    // ---- OSC 0/2 标题 spinner 状态信号(claude/codex 实测) ----

    #[test]
    fn braille_detection() {
        assert!(contains_braille("⠋ Claude Code".as_bytes()));
        assert!(contains_braille("⠹ vt-capture".as_bytes()));
        assert!(!contains_braille("✳ Claude Code".as_bytes())); // ✳ 不是 braille
        assert!(!contains_braille(b"vt-capture"));
    }

    /// claude 工作中标题(braille spinner)→ Running
    #[test]
    fn claude_title_spinner_sets_running() {
        let mut d = StatusDetector::new("claude");
        let _ = d.feed(b"\x1b]0;\xe2\xa0\x8b Claude Code\x07"); // "⠋ Claude Code"
        assert_eq!(d.current(), TaskStatus::Running);
    }

    /// spinner→静态(✳)且无 body 授权框 → 精确 turn-done(Idle + finalized)
    #[test]
    fn claude_title_spinner_stop_is_idle_done() {
        let mut d = StatusDetector::new("claude");
        let _ = d.feed(b"\x1b]0;\xe2\xa0\x8b Claude Code\x07"); // working
        assert_eq!(d.current(), TaskStatus::Running);
        let _ = d.feed(b"\x1b]0;\xe2\x9c\xb3 Claude Code\x07"); // "✳ Claude Code" 静态
        assert_eq!(d.current(), TaskStatus::Idle);
        assert!(d.idle_by_osc(), "标题 spinner→静态 应判为真完成(供通知)");
    }

    /// spinner 停 + body 同时有授权框 → WaitingInput 覆盖 Idle(不能误判完成)
    #[test]
    fn claude_title_stop_with_permission_body_is_waiting() {
        let mut d = StatusDetector::new("claude");
        let _ = d.feed(b"\x1b]0;\xe2\xa0\x8b Claude Code\x07"); // working
        let _ = d
            .feed(b"No, and tell Claude what to do differently\x1b]0;\xe2\x9c\xb3 Claude Code\x07");
        assert_eq!(d.current(), TaskStatus::WaitingInput);
    }

    /// claude 真实授权菜单措辞("No, and tell Claude…")命中
    #[test]
    fn claude_permission_menu_detected() {
        let mut d = StatusDetector::new("claude");
        let _ = d.feed("❯ 1. Yes\n  3. No, and tell Claude what to do differently".as_bytes());
        assert_eq!(d.current(), TaskStatus::WaitingInput);
    }

    /// 从 claude 工作动画嗅探 effort
    #[test]
    fn effort_sniffed_from_spinner() {
        assert_eq!(
            extract_effort("✶ Working… (4s · ↓82 tokens · thinking with xhigh effort)".as_bytes()),
            Some("xhigh".to_string())
        );
        assert_eq!(
            extract_effort(b"thinking with high effort"),
            Some("high".to_string())
        );
        assert_eq!(extract_effort(b"Working..."), None);

        // detector 用 shell 命令创建(agent 在 shell 里跑), 仍要能嗅探到 effort —
        // 这正是不按 agent_rules 把门的原因。
        let mut d = StatusDetector::new("zsh");
        let _ = d.feed("✻ Cogitating (2s · thinking with max effort)".as_bytes());
        assert_eq!(d.last_effort(), Some("max"));
    }

    /// codex 标题 spinner → Running, 转静态(纯 cwd 名) → Idle
    #[test]
    fn codex_title_spinner_running_then_idle() {
        let mut d = StatusDetector::new("codex");
        let _ = d.feed(b"\x1b]0;\xe2\xa0\x8b vt-capture\x07"); // "⠋ vt-capture"
        assert_eq!(d.current(), TaskStatus::Running);
        let _ = d.feed(b"\x1b]0;vt-capture\x07"); // 静态 = idle
        assert_eq!(d.current(), TaskStatus::Idle);
    }

    /// 普通(非 spin)标题变更不应把 Running 弄成 Idle
    #[test]
    fn static_title_without_prior_spin_no_change() {
        let mut d = StatusDetector::new("zsh");
        let _ = d.feed(b"output");
        assert_eq!(d.current(), TaskStatus::Running);
        let _ = d.feed(b"\x1b]0;my project\x07");
        assert_eq!(d.current(), TaskStatus::Running);
    }

    /// codex 的 OSC 10;?/11;?(颜色查询)不应被误当标题, 不影响状态
    #[test]
    fn osc_color_query_ignored() {
        let mut d = StatusDetector::new("codex");
        let _ = d.feed(b"\x1b]0;\xe2\xa0\x8b x\x07"); // working
        let _ = d.feed(b"\x1b]10;?\x07\x1b]11;?\x07"); // 颜色查询
        assert_eq!(d.current(), TaskStatus::Running, "颜色查询不该改状态");
    }

    /// 窗口重置后,新一秒可以再接 10 个
    #[test]
    fn osc_rate_limit_resets_after_window() {
        let mut d = StatusDetector::new("zsh");
        let mut buf = Vec::new();
        for _ in 0..10 {
            buf.extend_from_slice(b"\x1b]133;D\x1b\\");
        }
        let _ = d.feed(&buf);
        assert_eq!(d.osc_recent_count, 10);

        std::thread::sleep(std::time::Duration::from_millis(OSC_RATE_WINDOW_MS + 50));
        // 下次 feed 触发窗口重置
        let _ = d.feed(b"\x1b]133;C\x1b\\");
        assert_eq!(d.current(), TaskStatus::Running);
        assert_eq!(d.osc_recent_count, 1);
    }
}

#[cfg(test)]
mod logic_fix_tests {
    use super::*;

    /// 用户应答(键入)解除 WaitingInput → Running。
    /// 非 spinner/非 OSC 的 agent(aider 等)没有其它路径离开黄灯——
    /// 没有这条,一次 (y/n) 之后整个会话恒黄、Stalled 检测被旁路。
    #[test]
    fn user_input_releases_waiting_input() {
        let mut d = StatusDetector::new("aider");
        let _ = d.feed(b"Apply edits? (Y)es/(N)o\n");
        assert_eq!(d.current(), TaskStatus::WaitingInput);
        // 普通输出不能离开 WaitingInput(feed 守卫,防 agent 正文回写冲掉黄灯)
        let _ = d.feed(b"some more output\n");
        assert_eq!(d.current(), TaskStatus::WaitingInput);
        // 用户键入 → 解除
        assert_eq!(d.mark_user_input(), Some(TaskStatus::Running));
        assert_eq!(d.current(), TaskStatus::Running);
        // ring 已清:旧授权文案不会在下一个 chunk 再次命中
        let _ = d.feed(b"continuing...\n");
        assert_eq!(d.current(), TaskStatus::Running);
        // 非 WaitingInput 时 mark_user_input 不翻状态
        assert_eq!(d.mark_user_input(), None);
    }

    /// OSC 限速超额时,同 chunk 里排在后面的标题 OSC 不能陪葬——
    /// 否则 spinner→静态帧丢失,title_spinner 残留,下次标题变更伪造 turn-done。
    #[test]
    fn rate_limited_chunk_still_applies_trailing_title() {
        let mut d = StatusDetector::new("zsh");
        // 1) 先用 braille 标题置 spinner 态
        let _ = d.feed(b"\x1b]0;\xe2\xa0\x8b working\x07");
        assert_eq!(d.current(), TaskStatus::Running);
        // 2) 一个 chunk 内塞 11 条 133;C(超 10/s 限速),**末尾**跟一条静态标题
        let mut chunk = Vec::new();
        for _ in 0..11 {
            chunk.extend_from_slice(b"\x1b]133;C\x07");
        }
        chunk.extend_from_slice(b"\x1b]0;done\x07");
        let _ = d.feed(&chunk);
        // 静态标题必须被看到:spinner→静态 = turn done → Idle(by_osc)
        assert_eq!(d.current(), TaskStatus::Idle);
        assert!(d.idle_by_osc(), "spinner 停帧不能被限速 break 丢弃");
    }

    /// 授权文案跨 chunk 被切开(含多字节 CJK 在字符中间切断)仍能命中:
    /// match_waiting 尾部窗口回看 MATCH_LOOKBACK 字节且起点对齐 UTF-8 边界。
    #[test]
    fn waiting_pattern_split_across_chunks() {
        let mut d = StatusDetector::new("kimi");
        // 先灌 1KB 无关文本, 让窗口起点落在 ring 中间而非 0
        let _ = d.feed(&vec![b'x'; 1024]);
        assert_eq!(d.current(), TaskStatus::Running);
        let cjk = "是否继续？".as_bytes();
        // 在第二个字的多字节序列中间切断
        let _ = d.feed(&cjk[..4]);
        assert_eq!(d.current(), TaskStatus::Running);
        let _ = d.feed(&cjk[4..]);
        assert_eq!(d.current(), TaskStatus::WaitingInput);

        let mut d = StatusDetector::new("claude");
        let _ = d.feed(b"3. No, and tell");
        let _ = d.feed(b" Claude what to do differently");
        assert_eq!(d.current(), TaskStatus::WaitingInput);
    }

    /// since_last_spinner_ms:见过 braille 帧后给出毫秒数;从未见过为 None。
    #[test]
    fn spinner_recency_tracking() {
        let mut d = StatusDetector::new("zsh");
        assert!(d.since_last_spinner_ms().is_none());
        let _ = d.feed(b"\x1b]0;\xe2\xa0\x99 thinking\x07");
        let ms = d.since_last_spinner_ms().expect("spinner seen");
        assert!(ms < 1000);
        // 静态标题不更新 spinner 时间
        let _ = d.feed(b"\x1b]0;idle\x07");
        assert!(d.since_last_spinner_ms().is_some());
    }

    /// H7: OSC 7 file:// URI 解析(localhost/本机/无主机名/空格/CJK 百分号编码/Windows 盘符/远程 host 拒绝/多字节 UTF-8 不 panic)
    #[test]
    fn osc_7_parses_cwd_and_rejects_malformed() {
        let mut d = StatusDetector::new("zsh");
        let _ = d.feed(b"\x1b]7;file://localhost/Users/example/my%20project\x07");
        assert_eq!(d.current_cwd(), Some("/Users/example/my project"));

        // 无主机名 file:///path + CJK UTF-8 百分号编码("中文")
        let _ = d.feed(b"\x1b]7;file:///Users/example/%E4%B8%AD%E6%96%87/repo\x1b\\");
        assert_eq!(d.current_cwd(), Some("/Users/example/中文/repo"));

        // 畸形 URI、多字节 UTF-8 在字节 7 处、以及远程主机一律拒绝(不 panic 且不覆盖有效 cwd)
        for bad in [
            b"\x1b]7;\x07".as_slice(),
            "\x1b]7;中文中文\x07".as_bytes(),
            "\x1b]7;🚀🔥a\x07".as_bytes(),
            b"\x1b]7;file://evil.example/etc\x07",
            b"\x1b]7;http://example.com/foo\x07",
            b"\x1b]7;file://\x07",
            b"\x1b]7;file://onlyhost\x07",
            b"\x1b]7;file:///bad%ZZpath\x07",
            b"\x1b]7;file:///bad%2\x07",
            b"\x1b]7;file:///bad%FF%FE\x07",
            b"\x1b]7;file:///bad%00path\x07",
        ] {
            let _ = d.feed(bad);
            assert_eq!(
                d.current_cwd(),
                Some("/Users/example/中文/repo"),
                "malformed/remote OSC 7 should be ignored: {:?}",
                String::from_utf8_lossy(bad)
            );
        }

        // Windows 盘符 URI 剥离前导 '/'
        let _ = d.feed(b"\x1b]7;file:///C:/Users/alice\x07");
        assert_eq!(d.current_cwd(), Some("C:/Users/alice"));

        // 跨 chunk 拆分 OSC 7 仍能正常解析
        let _ = d.feed(b"\x1b]7;file:///Users/example/");
        let _ = d.feed(b"split%20dir\x07");
        assert_eq!(d.current_cwd(), Some("/Users/example/split dir"));

        // parse_local_file_uri: 剥离 #fragment / ?query,保留 %23,拒绝远端 host
        assert_eq!(
            parse_local_file_uri("file://localhost/Users/example/%E4%B8%AD%E6%96%87/a.rs#L42-L50"),
            Some("/Users/example/中文/a.rs".to_string())
        );
        assert_eq!(
            parse_local_file_uri("file:///Users/example/file%231.rs?line=10"),
            Some("/Users/example/file#1.rs".to_string())
        );
        assert_eq!(
            parse_local_file_uri("file:///C:/Users/alice/main.rs#42"),
            Some("C:/Users/alice/main.rs".to_string())
        );
        assert_eq!(
            parse_local_file_uri("file://evil.example.invalid/etc/passwd"),
            None
        );
    }

    /// M9a: 已终结的未知 OSC(OSC 8/10/11/52)绝不残留进 osc_carry;
    /// 未终结的畸形 OSC 遇新 ESC 或 CAN/SUB 必须中止, 不能吞掉同 chunk 后续合法 OSC。
    #[test]
    fn osc_carry_does_not_rebuffer_complete_unknown_and_recovers_on_abort() {
        let mut d = StatusDetector::new("zsh");
        let _ = d.feed(b"\x1b]8;;https://example.com\x07link\x1b]8;;\x07");
        assert!(d.osc_carry.is_empty(), "complete OSC 8 must not be carried");

        let _ = d.feed(b"\x1b]10;?\x07\x1b]11;?\x07\x1b]52;c;YWJj\x07");
        assert!(
            d.osc_carry.is_empty(),
            "complete OSC 10/11/52 must not be carried"
        );

        // 畸形未终结 OSC 0 后紧跟新 OSC 133;D → 新 ESC 中止前一条, 合法 133;D 照常解析
        let _ = d.feed(b"running");
        assert_eq!(d.current(), TaskStatus::Running);
        let _ = d.feed(b"\x1b]0;unterminated title\x1b]133;D;0\x1b\\");
        assert_eq!(d.current(), TaskStatus::Idle);
        assert!(d.idle_by_osc());
        assert!(d.osc_carry.is_empty());

        // CAN (0x18) / SUB (0x1a) 中止前一条 OSC 7, 后续 133;D 正常生效
        let _ = d.feed(b"running again");
        let _ = d.feed(b"\x1b]7;file:///broken\x18\x1b]133;D\x07");
        assert_eq!(d.current(), TaskStatus::Idle);
        assert!(d.idle_by_osc());

        let _ = d.feed(b"running third");
        let _ = d.feed(b"\x1b]7;file:///broken2\x1a\x1b]133;D\x07");
        assert_eq!(d.current(), TaskStatus::Idle);
        assert!(d.idle_by_osc());
    }

    /// M9b: 元数据类 OSC(633;P / 7 / 静态标题)同 chunk 携带授权框时, 仍须触发 WaitingInput
    #[test]
    fn metadata_osc_does_not_suppress_waiting_pattern() {
        for meta_prefix in [
            b"\x1b]633;P;Cwd=/Users/example/proj\x1b\\".as_slice(),
            b"\x1b]7;file:///Users/example/proj\x07",
            b"\x1b]0;static title\x07",
        ] {
            let mut d = StatusDetector::new("claude");
            let mut chunk = meta_prefix.to_vec();
            chunk.extend_from_slice(b"3. No, and tell Claude what to do differently");
            let _ = d.feed(&chunk);
            assert_eq!(
                d.current(),
                TaskStatus::WaitingInput,
                "metadata OSC must not swallow permission prompt"
            );
        }
    }

    /// M9c: 仅 133/633;D 置 idle_finalized_by_osc=true; A/B 不应将 MOTD/启动首屏误标为真完成
    #[test]
    fn osc_prompt_a_b_does_not_falsely_finalize_idle() {
        // 1) 新终端首屏 133;A → Idle 但 by_osc=false
        let mut d = StatusDetector::new("zsh");
        let _ = d.feed(b"\x1b]133;A\x1b\\");
        assert_eq!(d.current(), TaskStatus::Idle);
        assert!(!d.idle_by_osc(), "startup 133;A must not mark finalized");

        // 2) MOTD 输出后 133;A / 633;B → Idle 但 by_osc=false
        let _ = d.feed(b"Welcome to macOS\n");
        assert_eq!(d.current(), TaskStatus::Running);
        let _ = d.feed(b"\x1b]133;A\x1b\\");
        assert_eq!(d.current(), TaskStatus::Idle);
        assert!(!d.idle_by_osc(), "MOTD + 133;A must not mark finalized");

        let _ = d.feed(b"banner\n");
        let _ = d.feed(b"\x1b]633;B\x1b\\");
        assert_eq!(d.current(), TaskStatus::Idle);
        assert!(!d.idle_by_osc(), "MOTD + 633;B must not mark finalized");

        // 3) 133;D 后紧跟 133;A (跨 chunk) → 保留 finalized=true
        let _ = d.feed(b"cmd output");
        let _ = d.feed(b"\x1b]133;D;0\x1b\\");
        assert!(d.idle_by_osc());
        let _ = d.feed(b"\x1b]133;A\x1b\\");
        assert_eq!(d.current(), TaskStatus::Idle);
        assert!(
            d.idle_by_osc(),
            "133;A after 133;D (already Idle) must preserve finalized"
        );
    }

    /// M9d: extract_effort 须校验 " effort" 后缀且容忍同 chunk 含截断多字节 UTF-8
    #[test]
    fn effort_requires_suffix_and_tolerates_split_utf8() {
        assert_eq!(extract_effort(b"thinking with clarity and focus"), None);
        assert_eq!(
            extract_effort(b"thinking with clarity ... thinking with high effort"),
            Some("high".to_string())
        );
        // 含截断的多字节 UTF-8 字节 (0xE2 0xA0) 不应令 extract_effort 整体失败
        let mut broken = vec![0xE2, 0xA0];
        broken.extend_from_slice(b" (3s thinking with xhigh effort)");
        assert_eq!(extract_effort(&broken), Some("xhigh".to_string()));
    }

    /// M9e: TUI agent 的标题 spinner 在活跃 turn 中途静默超阈值 → Stalled
    #[test]
    fn stall_fires_when_title_spinner_hangs_mid_turn() {
        let mut d = StatusDetector::new("claude");
        d.enable_stall_detection(50);
        // 启动 spinner, 模拟回显后在 API 调用中途彻底无输出(无后续 user_input)
        let _ = d.feed(b"\x1b]0;\xe2\xa0\x8b Claude Code\x07");
        assert_eq!(d.current(), TaskStatus::Running);
        std::thread::sleep(std::time::Duration::from_millis(IDLE_TIMEOUT_MS + 60));
        assert_eq!(d.tick(), Some(TaskStatus::Idle));
        assert_eq!(
            d.tick(),
            Some(TaskStatus::Stalled),
            "active title spinner hanging past threshold should become Stalled"
        );

        // 若 spinner 正常转静态(turn 完成), 长时间静默不应误报 Stalled
        let mut d2 = StatusDetector::new("claude");
        d2.enable_stall_detection(50);
        let _ = d2.feed(b"\x1b]0;\xe2\xa0\x8b Claude Code\x07");
        let _ = d2.feed(b"\x1b]0;\xe2\x9c\xb3 Claude Code\x07");
        assert_eq!(d2.current(), TaskStatus::Idle);
        std::thread::sleep(std::time::Duration::from_millis(80));
        assert_eq!(d2.tick(), None);
    }

    /// L: strip_ansi 剥离 3 字节字符集指定序列并丢弃末尾孤立 ESC
    #[test]
    fn strip_ansi_handles_charset_designation_and_trailing_esc() {
        assert_eq!(strip_ansi(b"\x1b(Bhello\x1b)0 world\x1b"), b"hello world");
        assert_eq!(strip_ansi(b"plain\x1b#8end"), b"plainend");
    }

    /// M9g: Cline / Aider 收紧后的正则不应被普通叙述误触发, 真实提示仍命中
    #[test]
    fn cline_and_aider_prose_does_not_false_trigger() {
        let mut cline = StatusDetector::new("cline");
        let _ = cline.feed(b"I will proceed with refactoring the module.");
        assert_eq!(cline.current(), TaskStatus::Running);
        let _ = cline.feed(b"Proceed with this command?");
        assert_eq!(cline.current(), TaskStatus::WaitingInput);

        let mut aider = StatusDetector::new("aider");
        let _ = aider.feed(b"I will edit the files now.");
        assert_eq!(aider.current(), TaskStatus::Running);
        let _ = aider.feed(b"Edit the files?");
        assert_eq!(aider.current(), TaskStatus::WaitingInput);
    }

    /// P1-16: 状态变更 OSC (spinner 帧 / 133;C) 与授权框同 chunk 到达时不得漏检 WaitingInput
    #[test]
    fn status_changing_osc_still_scans_post_osc_waiting_prompt() {
        let mut d = StatusDetector::new("claude");
        let _ = d.feed(
            b"\x1b]0;\xe2\xa0\x8b Claude Code\x073. No, and tell Claude what to do differently",
        );
        assert_eq!(d.current(), TaskStatus::WaitingInput);

        let mut d2 = StatusDetector::new("claude");
        let _ = d2.feed(b"\x1b]133;C\x1b\\3. No, and tell Claude what to do differently");
        assert_eq!(d2.current(), TaskStatus::WaitingInput);
    }

    /// P1-17: agent 久闲后用户刚键入不应立刻触发 Stalled, 须从 mark_user_input 时刻起算阈值
    #[test]
    fn stall_measures_from_user_input_not_stale_last_chunk() {
        let mut d = StatusDetector::new("claude");
        d.enable_stall_detection(120);
        let _ = d.feed(b"finished previous task");
        std::thread::sleep(std::time::Duration::from_millis(IDLE_TIMEOUT_MS + 60));
        assert_eq!(d.tick(), Some(TaskStatus::Idle));
        // 此时 last_chunk_at.elapsed() 已远超 120ms 阈值
        std::thread::sleep(std::time::Duration::from_millis(80));
        // 用户刚输入一条新指令: 立刻 tick 绝不能瞬间 Stalled
        d.mark_user_input();
        assert_eq!(
            d.tick(),
            None,
            "fresh user input after long idle must not immediately Stall"
        );
        assert_eq!(d.current(), TaskStatus::Idle);
        // 真正等过 120ms 仍无回应才升 Stalled
        std::thread::sleep(std::time::Duration::from_millis(140));
        assert_eq!(d.tick(), Some(TaskStatus::Stalled));
    }

    /// P1-18: 空 kind OSC 133/633 不吞后续合法 OSC; title_spinner 清理; epoch 单调递增
    #[test]
    fn empty_kind_osc_and_epoch_and_title_spinner_reset() {
        let mut d = StatusDetector::new("claude");
        assert_eq!(d.epoch(), 0);
        let _ = d.feed(b"\x1b]0;\xe2\xa0\x8b Claude Code\x07");
        assert_eq!(d.current(), TaskStatus::Running);
        assert!(d.title_spinner);
        let e1 = d.epoch();
        assert!(e1 >= 1);

        // 空 kind BEL + 紧邻 133;D;0 必须正常解析并清 title_spinner
        let _ = d.feed(b"\x1b]133;\x07\x1b]133;D;0\x07");
        assert_eq!(d.current(), TaskStatus::Idle);
        assert!(d.idle_by_osc());
        assert!(!d.title_spinner);
        assert!(d.epoch() > e1);

        // 空 kind ST (`\x1b\\`) 后紧邻 133;C 与 133;D 同样正常解析
        let _ = d.feed(b"\x1b]133;\x1b\\\x1b]133;C\x07");
        assert_eq!(d.current(), TaskStatus::Running);
        let _ = d.feed(b"\x1b]633;\x1b\\\x1b]133;D;0\x07");
        assert_eq!(d.current(), TaskStatus::Idle);

        // set_agent_rules(None) 清理 WaitingInput → Idle、ring、title_spinner、last_effort 并推进 epoch
        let _ = d.feed(b"\x1b]0;\xe2\xa0\x8b working\x07thinking with high effort\n");
        let _ = d.feed(b"3. No, and tell Claude what to do differently");
        assert_eq!(d.current(), TaskStatus::WaitingInput);
        assert_eq!(d.last_effort(), Some("high"));
        let before = d.epoch();
        d.set_agent_rules(None);
        assert_eq!(d.current(), TaskStatus::Idle);
        assert!(!d.title_spinner);
        assert_eq!(d.last_effort(), None);
        assert!(d.ring.is_empty());
        assert!(d.epoch() > before);
    }

    /// P2-12 + P2-13 + P3: 元数据不耗限速、大跨 chunk 未知 OSC 52 不泄漏、有状态 ANSI 剥离、braille 严格 3 字节、规则收紧
    #[test]
    fn metadata_rate_limit_unknown_osc_stateful_strip_and_braille() {
        // 1) 633;P 元数据不消耗 133/633 限速额度
        let mut d = StatusDetector::new("zsh");
        let mut meta_burst = Vec::new();
        for i in 0..20 {
            meta_burst.extend_from_slice(format!("\x1b]633;P;Cwd=/tmp/p{i}\x07").as_bytes());
        }
        meta_burst.extend_from_slice(b"\x1b]133;D;0\x07");
        let _ = d.feed(&meta_burst);
        assert_eq!(d.current(), TaskStatus::Idle);
        assert!(d.idle_by_osc());
        assert_eq!(d.osc_recent_count, 1);

        // 2) >8KB 跨 chunk OSC 52 不泄漏为 stdout 也不翻转 Idle → Running
        let mut d2 = StatusDetector::new("claude");
        let mut part1 = b"\x1b]52;c;".to_vec();
        part1.extend(vec![b'A'; 8192]);
        let _ = d2.feed(&part1);
        assert_eq!(d2.current(), TaskStatus::Idle);
        assert!(d2.ring.is_empty());
        let mut part2 = vec![b'B'; 8192];
        part2.push(0x07);
        let _ = d2.feed(&part2);
        assert_eq!(d2.current(), TaskStatus::Idle);
        assert!(d2.ring.is_empty());

        // 3) 有状态 ANSI 剥离: 跨 chunk CSI + DCS/APC/PM/SOS
        let mut d3 = StatusDetector::new("claude");
        let _ = d3.feed(b"\x1b[38;5;");
        let _ = d3.feed(b"196m3. No, and\x1bPignored dcs\x1b\\\x1b_ignored apc\x1b\\\x1b^pm\x1b\\\x1bXsos\x1b\\ tell Claude");
        assert_eq!(d3.current(), TaskStatus::WaitingInput);

        // 4) 严格 3 字节 braille 校验: 排除空白 U+2800 与截断 2 字节
        assert!(!contains_braille("\u{2800} blank".as_bytes()));
        assert!(!contains_braille(&[0xE2, 0xA0]));
        assert!(!contains_braille(&[0xE2, 0xA0, 0x20]));
        assert!(contains_braille("\u{2801}".as_bytes()));
        assert!(contains_braille("\u{28FF}".as_bytes()));

        // 5) 规则收紧: Aider f(y) / Claude 正文 "don't ask again" / Kimi 无问号叙述均不误报;
        //    大小写无关 (Y/n) 正常命中
        let mut aider = StatusDetector::new("aider");
        let _ = aider.feed(b"let z = f(y) + g(x);");
        assert_eq!(aider.current(), TaskStatus::Running);

        let mut claude = StatusDetector::new("claude");
        let _ = claude.feed(b"Please don't ask again in the docs.\n");
        assert_eq!(claude.current(), TaskStatus::Running);
        let _ = claude.feed(b"2. Yes, and don't ask again");
        assert_eq!(claude.current(), TaskStatus::WaitingInput);

        let mut kimi = StatusDetector::new("kimi");
        let _ = kimi.feed("由用户决定是否继续该步骤。".as_bytes());
        assert_eq!(kimi.current(), TaskStatus::Running);
        let _ = kimi.feed("是否同意修改？".as_bytes());
        assert_eq!(kimi.current(), TaskStatus::WaitingInput);

        // Codex 使用编号菜单, 不应被日志/正文中的 (Y/n) / [y/n] 误触发; Gemini 等仍支持大小写无关 (Y/n)
        let mut codex = StatusDetector::new("codex");
        let _ = codex.feed(b"Proceed? (Y/n)\nConfirm [y/n]\n");
        assert_eq!(codex.current(), TaskStatus::Running);
        let mut gemini = StatusDetector::new("gemini");
        let _ = gemini.feed(b"Proceed? (Y/n)");
        assert_eq!(gemini.current(), TaskStatus::WaitingInput);

        // agy / grok: 普通模型叙述不闪假黄灯, 真实授权菜单项精准进 WaitingInput
        let mut agy = StatusDetector::new("agy");
        let _ = agy.feed(b"Do you want to proceed with refactoring the module?\n");
        assert_eq!(agy.current(), TaskStatus::Running);
        let _ = agy.feed(b"2. Yes, and always allow for commands that start with 'cargo test'");
        assert_eq!(agy.current(), TaskStatus::WaitingInput);

        let mut grok = StatusDetector::new("grok");
        let _ = grok.feed(b"Always allow sufficient buffer capacity before reading.\n");
        assert_eq!(grok.current(), TaskStatus::Running);
        let _ = grok.feed(b"3. No, and tell Grok what to do differently");
        assert_eq!(grok.current(), TaskStatus::WaitingInput);

        // 6) 未终结的畸形 OSC 超过上限后自动回 Ground, 不会永久吞掉后续授权框
        let mut d4 = StatusDetector::new("claude");
        let mut malformed = b"\x1b]0;".to_vec();
        malformed.extend(vec![b'z'; STRING_SEQ_MAX_BYTES + 16]);
        malformed.extend_from_slice(b"\n3. No, and tell Claude what to do differently");
        let _ = d4.feed(&malformed);
        assert_eq!(d4.current(), TaskStatus::WaitingInput);

        // 7) OSC 0/2 标题状态翻转受每秒上限保护(不无限刷状态)
        let mut d5 = StatusDetector::new("claude");
        let mut spam = Vec::new();
        for _ in 0..(TITLE_FLIP_RATE_LIMIT + 20) {
            spam.extend_from_slice(b"\x1b]0;\xe2\xa0\x8b spin\x07\x1b]0;idle\x07");
        }
        let _ = d5.feed(&spam);
        assert!(d5.title_flip_count <= TITLE_FLIP_RATE_LIMIT);
    }

    /// P0-4: Windows ConPTY 共享标题被工具 shim 短暂改成 cmd.exe/powershell.exe/pwsh.exe 时,
    /// 不得提前把 spinner(Running) 误判为 turn 完成(Idle + by_osc=true)。
    #[test]
    fn transient_windows_shell_title_does_not_stop_spinner() {
        let mut d = StatusDetector::new("claude");
        let _ = d.feed(b"\x1b]0;\xe2\xa0\x8b Claude Code\x07");
        assert_eq!(d.current(), TaskStatus::Running);
        assert!(d.title_spinner);

        for transient in [
            b"\x1b]0;C:\\Windows\\System32\\cmd.exe\x07".as_slice(),
            b"\x1b]0;C:\\Windows\\System32\\cmd.exe - npm test\x07",
            b"\x1b]0;cmd.exe\x07",
            b"\x1b]0;C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\x07",
            b"\x1b]0;C:\\Program Files\\PowerShell\\7\\pwsh.exe -NoProfile\x07",
            b"\x1b]0;Administrator: Command Prompt\x07",
            b"\x1b]0;Windows PowerShell\x07",
        ] {
            let _ = d.feed(transient);
            assert_eq!(
                d.current(),
                TaskStatus::Running,
                "transient shell title must not end turn: {:?}",
                String::from_utf8_lossy(transient)
            );
            assert!(!d.idle_by_osc());
            assert!(d.title_spinner);
        }

        // 真正 turn 结束的静态标题仍正常转 Idle(by_osc=true)
        let _ = d.feed(b"\x1b]0;\xe2\x9c\xb3 Claude Code\x07");
        assert_eq!(d.current(), TaskStatus::Idle);
        assert!(d.idle_by_osc());
        assert!(!d.title_spinner);
    }

    /// P1-7: ConPTY 光标移动 CSI (`\x1b[1C` / `\x1b[r;cH`) 剥离时补单空格, 避免粘连单词漏检授权菜单
    #[test]
    fn conpty_cursor_csi_inserts_space_for_waiting_pattern() {
        assert_eq!(
            strip_ansi(b"No,\x1b[1Cand\x1b[1Ctell\x1b[1CClaude"),
            b"No, and tell Claude"
        );
        // 连续光标移动不叠加多余空格; 开头不补前导空格; SGR 不补空格
        assert_eq!(
            strip_ansi(b"\x1b[2;1Hfoo\x1b[1C\x1b[1Cbar\x1b[31mbaz\x1b[0m"),
            b"foo barbaz"
        );

        let mut d = StatusDetector::new("claude");
        let _ = d.feed(b"3.\x1b[1CNo,\x1b[1Cand\x1b[1Ctell\x1b[1CClaude");
        assert_eq!(d.current(), TaskStatus::WaitingInput);

        let mut d2 = StatusDetector::new("claude");
        let _ = d2.feed(b"No,\x1b[10;5Hand\x1b[10;9Htell\x1b[10;14HClaude");
        assert_eq!(d2.current(), TaskStatus::WaitingInput);
    }

    /// P2-1 + P2-2 + P3: OSC 7 反斜杠盘符、OSC 9;9、OSC 633;P;Cwd= 反转义、pick_rules Windows 后缀
    #[test]
    fn windows_osc7_osc9_9_osc633_unescape_and_pick_rules() {
        // P3: pick_rules 剥离 .exe/.cmd/.bat/.ps1
        assert!(pick_rules(r"C:\Users\alice\.local\bin\claude.exe").is_some());
        assert!(pick_rules(r"C:\Users\alice\AppData\Roaming\npm\CODEX.CMD").is_some());
        assert!(pick_rules(r#""C:\Tools\aider.bat""#).is_some());
        assert!(pick_rules(r"C:\Users\alice\AppData\Roaming\npm\claude.ps1").is_some());

        // P2-1: OSC 7 反斜杠 Windows 盘符 URI
        let mut d = StatusDetector::new("zsh");
        let _ = d.feed(b"\x1b]7;file://localhost/C:\\Users\\alice\\proj\x07");
        assert_eq!(d.current_cwd(), Some(r"C:\Users\alice\proj"));

        // P2-2: Windows Terminal 原生 OSC 9;9;<path>(含跨 chunk 与非法载荷拒绝)
        let _ = d.feed(b"\x1b]9;9;C:\\Users\\John Doe\\repo\x07");
        assert_eq!(d.current_cwd(), Some(r"C:\Users\John Doe\repo"));

        let _ = d.feed(b"\x1b]9;");
        let _ = d.feed(b"9;D:\\work\\split\x1b\\");
        assert_eq!(d.current_cwd(), Some(r"D:\work\split"));

        for bad in [
            b"\x1b]9;9;\x07".as_slice(),
            b"\x1b]9;9;C:\\bad\x00path\x07",
            b"\x1b]9;9;\xff\xfe\x07",
        ] {
            let _ = d.feed(bad);
            assert_eq!(
                d.current_cwd(),
                Some(r"D:\work\split"),
                "invalid OSC 9;9 must be ignored"
            );
        }

        // P2-2: OSC 633;P;Cwd= 反转义 `\\` 与 `\xHH`, 且保留未转义普通 Windows 路径
        let _ = d.feed(b"\x1b]633;P;Cwd=C:\\\\Users\\\\alice\\\\a\\x3bb\x1b\\");
        assert_eq!(d.current_cwd(), Some(r"C:\Users\alice\a;b"));

        let _ = d.feed(b"\x1b]633;P;Cwd=C:\\Users\\alice\\xenon\x07");
        assert_eq!(d.current_cwd(), Some(r"C:\Users\alice\xenon"));

        let _ = d.feed(b"\x1b]633;P;Cwd=/Users/\\xE4\\xB8\\xAD\\xE6\\x96\\x87\x07");
        assert_eq!(d.current_cwd(), Some("/Users/中文"));

        // NUL 与非法 UTF-8 反转义必须被拒绝
        let _ = d.feed(b"\x1b]633;P;Cwd=bad\\x00path\x07");
        assert_eq!(d.current_cwd(), Some("/Users/中文"));
        let _ = d.feed(b"\x1b]633;P;Cwd=bad\\xFF\\xFE\x07");
        assert_eq!(d.current_cwd(), Some("/Users/中文"));
    }

    #[test]
    fn bracketed_paste_mode_tracks_enable_disable_split_and_ris() {
        let mut d = StatusDetector::new("zsh");
        assert!(!d.bracketed_paste_enabled());

        // 跨 chunk 拆分 `\x1b[?2004h`
        let _ = d.feed(b"prompt \x1b[?20");
        assert!(!d.bracketed_paste_enabled());
        let _ = d.feed(b"04h> ");
        assert!(d.bracketed_paste_enabled());

        // 跨 chunk 拆分 `\x1b[?2004l`
        let _ = d.feed(b"\x1b[?");
        let _ = d.feed(b"2004l");
        assert!(!d.bracketed_paste_enabled());

        // RIS (`\x1bc`) 重置终端状态应关闭 bracketed paste
        let _ = d.feed(b"\x1b[?2004h");
        assert!(d.bracketed_paste_enabled());
        let _ = d.feed(b"out\x1b");
        let _ = d.feed(b"c");
        assert!(!d.bracketed_paste_enabled());

        // 复合 DECSET/DECRST (`\x1b[?1004;2004h`, `\x1b[?1000;2004;1006l`) 及跨 chunk 拆分
        let _ = d.feed(b"\x1b[?1004;2004h");
        assert!(d.bracketed_paste_enabled());
        let _ = d.feed(b"\x1b[?1000;20");
        assert!(d.bracketed_paste_enabled());
        let _ = d.feed(b"04;1006l");
        assert!(!d.bracketed_paste_enabled());

        // 前导零 (`02004`) 合法, 但 `20040`/`12004` 与 DECRQM 查询 (`\x1b[?2004$p`) 不得误触发
        let _ = d.feed(b"\x1b[?20040h\x1b[?12004h\x1b[?2004$p");
        assert!(!d.bracketed_paste_enabled());
        let _ = d.feed(b"\x1b[?1000;02004h");
        assert!(d.bracketed_paste_enabled());

        // 畸形残片后紧跟新 ESC 序列仍应准确识别
        let _ = d.feed(b"\x1b[?1004\x1b[?1000;2004l");
        assert!(!d.bracketed_paste_enabled());
    }

    /// Bug A: 启动前 0~3s 尚未挂 agent_rules 时打印的信任/授权框必须缓冲在 ring 里,
    /// 等 agent-poll 首次装规则时立即触发 WaitingInput; 同 kind 重复调用不重置跨 chunk ANSI 剥离器。
    #[test]
    fn startup_prompt_before_agent_rules_and_idempotent_rule_refresh() {
        let mut d = StatusDetector::new("zsh");
        let _ = d.feed(b"Do you trust the contents of this project?\r\n> Yes, I trust this folder\r\n  No, exit\r\n");
        assert_eq!(d.current(), TaskStatus::Running);

        let before = d.epoch();
        d.set_agent_rules(Some("agy"));
        assert_eq!(d.current(), TaskStatus::WaitingInput);
        assert!(d.epoch() > before);

        // 同 kind 重复 set_agent_rules 不得重置跨 chunk ANSI 剥离器
        let mut d2 = StatusDetector::new("zsh");
        d2.set_agent_rules(Some("claude"));
        let _ = d2.feed(b"\x1b[38;5;");
        d2.set_agent_rules(Some("claude"));
        let _ = d2.feed(b"196m3. No, and tell Claude");
        assert_eq!(d2.current(), TaskStatus::WaitingInput);
    }

    /// Bug C: 终端协议自动回报(Focus In/Out、鼠标、CPR、DA、DECRPM、OSC 11、Kitty 查询)与
    /// 菜单方向键/Tab 导航绝不清除 WaitingInput; 真实确认键(Enter/Esc/y/1/Kitty Enter)立即解除。
    #[test]
    fn terminal_reports_and_menu_navigation_preserve_waiting_input() {
        assert_eq!(classify_pty_input(b"\x1b[I"), PtyInputKind::TerminalReport);
        assert_eq!(classify_pty_input(b"\x1b[O"), PtyInputKind::TerminalReport);
        assert_eq!(
            classify_pty_input(b"\x1b[<64;20;10M"),
            PtyInputKind::TerminalReport
        );
        assert_eq!(
            classify_pty_input(b"\x1b[<0;20;10m"),
            PtyInputKind::TerminalReport
        );
        assert_eq!(
            classify_pty_input(b"\x1b[M !#"),
            PtyInputKind::TerminalReport
        );
        assert_eq!(
            classify_pty_input(b"\x1b[24;1R"),
            PtyInputKind::TerminalReport
        );
        assert_eq!(
            classify_pty_input(b"\x1b[?62;4c"),
            PtyInputKind::TerminalReport
        );
        assert_eq!(
            classify_pty_input(b"\x1b[>0;276;0c"),
            PtyInputKind::TerminalReport
        );
        assert_eq!(
            classify_pty_input(b"\x1b[?2004;1$y"),
            PtyInputKind::TerminalReport
        );
        assert_eq!(
            classify_pty_input(b"\x1b[?997;1n"),
            PtyInputKind::TerminalReport
        );
        assert_eq!(
            classify_pty_input(b"\x1b[?1u"),
            PtyInputKind::TerminalReport
        );
        assert_eq!(
            classify_pty_input(b"\x1b]11;rgb:0d0d/0e0e/1414\x07"),
            PtyInputKind::TerminalReport
        );
        assert_eq!(
            classify_pty_input(b"\x1bP>|xterm.js(6.0)\x1b\\"),
            PtyInputKind::TerminalReport
        );
        // 合包多个协议回报
        assert_eq!(
            classify_pty_input(b"\x1b[I\x1b[<35;10;10M\x1b[24;1R"),
            PtyInputKind::TerminalReport
        );
        // 菜单方向键 / Tab / Shift+Tab / PgDn
        for nav in [
            b"\x1b[A".as_slice(),
            b"\x1b[B",
            b"\x1bOA",
            b"\x1bOB",
            b"\t",
            b"\x1b[Z",
            b"\x1b[5~",
            b"\x1b[6~",
            b"\x1b[I\x1b[B",
        ] {
            assert_eq!(classify_pty_input(nav), PtyInputKind::MenuNavigation);
        }
        // 真实操作
        for act in [
            b"\r".as_slice(),
            b"\n",
            b"\x1b",
            b"y",
            b"1",
            b" ",
            b"\x03",
            b"\x1b[13u",
            b"\x1b[200~hello\x1b[201~",
        ] {
            assert_eq!(classify_pty_input(act), PtyInputKind::UserAction);
        }
        assert!(is_pty_submit_input(b"\r"));
        assert!(is_pty_submit_input(b"\x1b[13u"));
        assert!(!is_pty_submit_input(b"\x1b[I"));
        assert!(!is_pty_submit_input(b"\x1b[B"));

        let mut d = StatusDetector::new("claude");
        let _ = d.feed(b"3. No, and tell Claude what to do differently");
        assert_eq!(d.current(), TaskStatus::WaitingInput);

        // 切入任务触发 Focus In + 鼠标滚轮 + 方向键下移: 始终保持 WaitingInput
        assert_eq!(d.mark_user_input_bytes(b"\x1b[I"), None);
        assert_eq!(d.mark_user_input_bytes(b"\x1b[<64;12;5M"), None);
        assert_eq!(d.mark_user_input_bytes(b"\x1b[B"), None);
        assert_eq!(d.mark_user_input_bytes(b"\t"), None);
        assert_eq!(d.current(), TaskStatus::WaitingInput);

        // 回车确认: 立即解除 WaitingInput → Running
        assert_eq!(d.mark_user_input_bytes(b"\r"), Some(TaskStatus::Running));
        assert_eq!(d.current(), TaskStatus::Running);
    }

    /// Bug D: Codex 与 Agy 原生二进制实测审批/信任菜单匹配
    #[test]
    fn codex_and_agy_approval_and_trust_menus_match() {
        for sample in [
            "Would you like to run the following command?\n  git push\n1. Yes, proceed\n2. No, and tell Codex what to do differently",
            "Would you like to make the following edits?\n1. Yes, proceed\n2. Yes, and don't ask again for these files",
            "Would you like to grant these permissions?\n1. Yes, and allow these permissions for this session",
            "Do you want to approve network access to \"api.example.com\"?",
        ] {
            let mut d = StatusDetector::new("codex");
            let _ = d.feed(sample.as_bytes());
            assert_eq!(d.current(), TaskStatus::WaitingInput, "codex sample: {sample}");
        }
        // Codex 普通正文不误报
        let mut codex_prose = StatusDetector::new("codex");
        let _ =
            codex_prose.feed(b"Done! All tests pass. Would you like me to refactor anything else?");
        assert_eq!(codex_prose.current(), TaskStatus::Running);

        for sample in [
            "Do you trust the contents of this project?\n> Yes, I trust this folder\n  No, exit",
            "Yes, grant permission for /tmp/foo (Persist to settings)",
            "Yes, allow creation\nNo, deny creation",
        ] {
            let mut d = StatusDetector::new("agy");
            let _ = d.feed(sample.as_bytes());
            assert_eq!(
                d.current(),
                TaskStatus::WaitingInput,
                "agy sample: {sample}"
            );
        }
    }

    /// Bug E: 权限框先在一个 chunk 到达进入 WaitingInput, 下一个 chunk 标题 spinner 停止时,
    /// 不得把 WaitingInput 覆盖成 Idle / 误标真完成。
    #[test]
    fn title_stop_in_later_chunk_preserves_waiting_input() {
        let mut d = StatusDetector::new("claude");
        let _ = d.feed(b"\x1b]0;\xe2\xa0\x8b Claude Code\x07");
        assert_eq!(d.current(), TaskStatus::Running);
        assert!(d.title_spinner);

        // Chunk 1: 权限菜单到达 → WaitingInput
        let _ =
            d.feed(b"Do you want to proceed?\r\n3. No, and tell Claude what to do differently\r\n");
        assert_eq!(d.current(), TaskStatus::WaitingInput);

        // Chunk 2: 随后标题 spinner 切回静态
        let _ = d.feed(b"\x1b]0;\xe2\x9c\xb3 Claude Code\x07");
        assert_eq!(d.current(), TaskStatus::WaitingInput);
        assert!(!d.title_spinner);
        assert!(!d.idle_by_osc());
    }

    /// 误报回归 1: 行首锚定拦截正文叙述、引号、源码字符串、git diff 与 Codex (y/n);
    /// 同时 AnsiStripper 还原 Ratatui/ConPTY 跨行 CSI 定位 `\n`, 真实全屏审批框照常命中。
    #[test]
    fn line_anchored_patterns_block_prose_diffs_and_keep_ratatui_boxes() {
        for (agent, noise) in [
            (
                "claude",
                "We should trust this folder before running tests.\n",
            ),
            (
                "claude",
                "Click \"No, and tell Claude\" or 'Yes, and don't ask again'.\n",
            ),
            (
                "claude",
                "+            menu_pat!(r\"yes, i trust this folder\\b\"),\n",
            ),
            ("codex", "git apply patch? (y/n) or [y/n] in log output\n"),
            (
                "codex",
                "Docs mention \"No, and tell Codex what to do differently\".\n",
            ),
            (
                "agy",
                "User reported seeing 'Yes, I trust this folder' on startup.\n",
            ),
            (
                "agy",
                "-  > Yes, I trust this folder\n+  > Yes, allow once\n",
            ),
            ("agy", "src/agent.rs:150: r\"(?i)\\byes, allow once\\b\"\n"),
            (
                "grok",
                "Test asserts \"No, and tell Grok\" appears in menu.\n",
            ),
        ] {
            let mut d = StatusDetector::new(agent);
            let _ = d.feed(noise.as_bytes());
            assert_eq!(
                d.current(),
                TaskStatus::Running,
                "{agent} must not false-trigger WaitingInput on noise: {noise:?}"
            );
        }

        // Ratatui / ConPTY 无字面 `\n` 的多行光标定位弹窗: 必须还原行边界并准确命中
        let mut codex = StatusDetector::new("codex");
        let _ = codex.feed(
            b"\x1b[10;1H\xe2\x94\x8c\xe2\x94\x80\xe2\x94\x80\xe2\x94\x80\x1b[11;1H\xe2\x94\x82 1. Yes, proceed\x1b[12;1H\xe2\x94\x82 2. No, and tell Codex what to do differently",
        );
        assert_eq!(codex.current(), TaskStatus::WaitingInput);

        // 跨 chunk 换行定位同样保留行边界
        let mut agy = StatusDetector::new("agy");
        let _ = agy.feed(b"\x1b[8;1HProject permissions:");
        let _ = agy.feed(b"\x1b[9;1H> Yes, I trust this folder");
        assert_eq!(agy.current(), TaskStatus::WaitingInput);
    }

    /// 误报回归 2: `waiting_confirm_ms` 静默确认窗口拦截流式途经误报(后续正文流式输出或新 spinner 帧撤回),
    /// 真弹窗静默满窗口(含随后标题 spinner 停止)稳定晋升 `WaitingInput`。
    #[test]
    fn waiting_confirm_window_filters_streaming_and_promotes_settled_prompt() {
        // A) 流式途经命中后紧跟 >=512B 正常输出 → 撤回待确认, 全程绝不闪 WaitingInput
        let mut stream_d = StatusDetector::new("agy");
        stream_d.set_waiting_confirm_ms(60);
        let _ = stream_d.feed(b"> Yes, I trust this folder\n");
        assert_eq!(stream_d.current(), TaskStatus::Running);
        let _ = stream_d.feed(&[b'a'; 300]);
        let _ = stream_d.feed(&[b'b'; 300]);
        std::thread::sleep(std::time::Duration::from_millis(80));
        assert_eq!(stream_d.tick(), None);
        assert_eq!(stream_d.current(), TaskStatus::Running);

        // B) 待确认期间新到达标题 spinner 帧 → 撤回待确认
        let mut spin_d = StatusDetector::new("claude");
        spin_d.set_waiting_confirm_ms(60);
        let _ = spin_d.feed(b"3. No, and tell Claude what to do differently\n");
        assert_eq!(spin_d.current(), TaskStatus::Running);
        let _ = spin_d.feed(b"\x1b]0;\xe2\xa0\x8b Claude Code\x07");
        std::thread::sleep(std::time::Duration::from_millis(80));
        assert_eq!(spin_d.tick(), None);
        assert_eq!(spin_d.current(), TaskStatus::Running);

        // C) 真实弹窗: chunk 1 命中 + chunk 2 标题 spinner 停 + 少量 footer 提示 → 静默满窗口后稳定晋升 WaitingInput
        let mut real_d = StatusDetector::new("claude");
        real_d.set_waiting_confirm_ms(60);
        let _ = real_d.feed(b"\x1b]0;\xe2\xa0\x8b Claude Code\x07");
        let _ = real_d.feed(b"3. No, and tell Claude what to do differently\r\n");
        let _ = real_d.feed(b"\x1b]0;\xe2\x9c\xb3 Claude Code\x07  Esc to cancel\r\n");
        assert_eq!(
            real_d.current(),
            TaskStatus::Running,
            "spinner stop during pending confirm must not jump to Idle"
        );
        assert!(!real_d.idle_by_osc());
        std::thread::sleep(std::time::Duration::from_millis(80));
        assert_eq!(real_d.tick(), Some(TaskStatus::WaitingInput));
        assert_eq!(real_d.current(), TaskStatus::WaitingInput);
    }

    /// 误报回归 3: 已进入 WaitingInput 后, TUI 小幅重绘/弹窗重绘维持稳态, 而持续流式突发(>=1024B/1.5s)自动自愈回 Running。
    #[test]
    fn waiting_input_survives_footer_redraw_and_escapes_streaming_burst() {
        let mut d = StatusDetector::new("agy");
        let _ = d.feed(b"> Yes, I trust this folder\n");
        assert_eq!(d.current(), TaskStatus::WaitingInput);

        // 1) 少量状态栏刷新(~200B)不脱离 WaitingInput
        let _ = d.feed(&[b'.'; 200]);
        assert_eq!(d.current(), TaskStatus::WaitingInput);

        // 2) TUI 重绘弹窗自身(即使重复多次)重置逃逸累计, 稳态保持 WaitingInput
        for _ in 0..8 {
            let _ = d.feed(b"> Yes, I trust this folder\n  No, exit\n");
        }
        assert_eq!(d.current(), TaskStatus::WaitingInput);

        // 3) 持续流式非命中输出 >=1024B → 自动自愈回 Running 并清 ring
        let _ = d.feed(&[b'x'; 600]);
        let _ = d.feed(&[b'y'; 600]);
        assert_eq!(d.current(), TaskStatus::Running);
        assert!(d.ring.is_empty());
    }

    /// 误报回归 4: 方向键/Tab/Esc/草稿键入/空行回车不武装 Stalled; 仅输入实质内容后回车才武装;
    /// 且 `mark_turn_completed()` 清空旧 ring / WaitingInput / title_spinner 杜绝幽灵复燃。
    #[test]
    fn non_submit_keys_do_not_stall_and_turn_completed_clears_stale_state() {
        let mut d = StatusDetector::new("agy");
        d.enable_stall_detection(50);
        let _ = d.feed(b"Done.\n");
        std::thread::sleep(std::time::Duration::from_millis(IDLE_TIMEOUT_MS + 60));
        assert_eq!(d.tick(), Some(TaskStatus::Idle));

        // 导航键、Esc、草稿未提交、空行回车均不得触发 Stalled
        for non_submit in [
            b"\x1b[A".as_slice(),
            b"\t",
            b"\x1b",
            b"\x7f",
            b"draft text without enter",
            b"\x03", // Ctrl+C 清掉草稿
            b"\r",   // 空提示符误按回车
        ] {
            let _ = d.mark_user_input_bytes(non_submit);
        }
        std::thread::sleep(std::time::Duration::from_millis(80));
        assert_eq!(
            d.tick(),
            None,
            "navigation/draft/empty-enter must never trigger false Stalled"
        );

        // 真实输入内容 + 回车且 agent 彻底静默 → 正常触发 Stalled
        let _ = d.mark_user_input_bytes(b"fix the bug");
        let _ = d.mark_user_input_bytes(b"\r");
        std::thread::sleep(std::time::Duration::from_millis(80));
        assert_eq!(d.tick(), Some(TaskStatus::Stalled));

        // mark_turn_completed 清理 Stalled/WaitingInput/ring/title_spinner, 后续微重绘不会复活旧文本
        let mut d2 = StatusDetector::new("agy");
        let _ = d2.feed(b"\x1b]0;\xe2\xa0\x8b working\x07\n> Yes, I trust this folder\n");
        assert_eq!(d2.current(), TaskStatus::WaitingInput);
        let before_ep = d2.epoch();
        assert_eq!(d2.mark_turn_completed(), Some(TaskStatus::Idle));
        assert_eq!(d2.current(), TaskStatus::Idle);
        assert!(d2.epoch() > before_ep);
        assert!(!d2.title_spinner);
        assert!(d2.ring.is_empty());

        // 随后状态栏微重绘绝不能借旧 ring 复活 WaitingInput
        let _ = d2.feed(b"footer 00:01");
        assert_eq!(d2.current(), TaskStatus::Running);
    }
}
