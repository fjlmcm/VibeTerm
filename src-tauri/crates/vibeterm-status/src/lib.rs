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
const OSC_RATE_LIMIT: u32 = 10; // 每秒最多 N 个 OSC 事件
const OSC_RATE_WINDOW_MS: u64 = 1000;
/// Stalled 默认阈值: agent 在 Idle 状态超过这个时间无任何输出 → Stalled
const DEFAULT_STALL_THRESHOLD_MS: u64 = 5 * 60 * 1000;
/// match_waiting 扫描窗口在本次追加字节之前额外回看的字节数 —— 覆盖跨 chunk 被切开的
/// 授权文案(单条 waiting pattern 远短于此).
const MATCH_LOOKBACK: usize = 512;

pub struct StatusDetector {
    current: TaskStatus,
    last_chunk_at: Instant,
    /// 最近一次标题 braille spinner 帧时间(= agent 生成期信号;归属强判据)
    last_spinner_at: Option<Instant>,
    ring: Vec<u8>,
    /// 最近一次 append_ring 追加的字节数(strip 后)—— match_waiting 只扫 ring 尾部
    /// `last_appended + MATCH_LOOKBACK` 窗口, 不每 chunk 对整个 16KB 跑正则.
    last_appended: usize,
    osc_recent_count: u32,
    osc_window_start: Instant,
    agent_rules: Option<&'static agent::AgentDef>,
    /// 跨 chunk OSC 序列缓存(上次 chunk 末尾的不完整 `\x1b]<id>;<kind>;<payload>` 片段)
    /// 上限 OSC_CARRY_MAX 字节,足够承载 cwd 等长 payload
    osc_carry: Vec<u8>,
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
    /// 最近一次用户按键 / 写入 PTY 的时刻.
    /// Stalled 真实语义是"用户发指令但 agent 没回应",而非"用户离席,agent 空闲".
    /// claude/codex 跑完任务停在 `>` 提示符长时间不动,不应被判为卡住.
    /// 升 Stalled 要求 last_user_input_at > last_chunk_at — 用户是最新事件.
    last_user_input_at: Option<Instant>,
    /// agent 在 OSC 0/2 窗口标题里编码工作态: 含 braille spinner(⠋⠙⠹…) = 正在思考/工作,
    /// 转静态(claude `✳` / codex 纯 cwd 名) = 本 turn 完成. claude/codex 官方行为
    /// (VS Code 也靠此识别 agent 终端). 这是 agent 自己发的语义信号, 比"输出时序"可靠.
    /// 本字段记录"上一次标题是否在 spin", 用于检测 spinner→静态 的 turn-done 边界.
    title_spinner: bool,
    /// 从 claude 工作动画 "thinking with <effort> effort" 嗅探到的 reasoning effort
    /// 等级(high/xhigh/max…). 零侵入、不依赖 hook(原 effort 靠 hook 写 transcript, 已删).
    last_effort: Option<String>,
}

/// carry 容纳一整条 OSC(含 cwd 长 path 等)的上限。
/// 大多数 payload < 256B;> 4KB 视为异常并丢弃。
const OSC_CARRY_MAX: usize = 4 * 1024;

fn pick_rules(command: &str) -> Option<&'static agent::AgentDef> {
    let basename = command
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(command)
        .to_lowercase();
    agent::AGENT_DEFS
        .iter()
        .find(|d| d.aliases.contains(&basename.as_str()))
}

impl StatusDetector {
    pub fn new(command: &str) -> Self {
        Self {
            current: TaskStatus::Idle,
            last_chunk_at: Instant::now(),
            last_spinner_at: None,
            ring: Vec::with_capacity(RING_SIZE),
            last_appended: 0,
            osc_recent_count: 0,
            osc_window_start: Instant::now(),
            agent_rules: pick_rules(command),
            osc_carry: Vec::new(),
            current_cwd: None,
            idle_finalized_by_osc: false,
            stall_enabled: false,
            stall_threshold_ms: DEFAULT_STALL_THRESHOLD_MS,
            has_been_running: false,
            last_user_input_at: None,
            title_spinner: false,
            last_effort: None,
        }
    }

    /// 上层在 write_pty (用户键入 → PTY) 时调用. 标记用户当前正在等响应.
    /// 触发 Stalled 的必要条件之一: 此时间 > last_chunk_at.
    ///
    /// 同时解除 WaitingInput:用户已应答(键入)→ 转 Running 并清 ring(防旧授权文案再命中)。
    /// 这是非 spinner/非 OSC agent(aider/gemini 等)离开 WaitingInput 的**唯一**路径——
    /// feed 的守卫让普通输出不能拉回 Running,否则一次 (y/n) 之后整个会话恒黄灯、
    /// Stalled 检测被旁路。返回 Some(Running) 表示状态翻转(上层据此回写 registry)。
    pub fn mark_user_input(&mut self) -> Option<TaskStatus> {
        self.last_user_input_at = Some(Instant::now());
        if self.current == TaskStatus::WaitingInput {
            self.current = TaskStatus::Running;
            self.idle_finalized_by_osc = false;
            self.has_been_running = true;
            self.ring.clear();
            return Some(TaskStatus::Running);
        }
        None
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
    /// 如果当前已是 Stalled, 同步转回 Idle.
    pub fn disable_stall_detection(&mut self) -> Option<TaskStatus> {
        self.stall_enabled = false;
        if self.current == TaskStatus::Stalled {
            self.current = TaskStatus::Idle;
            self.idle_finalized_by_osc = false;
            return Some(TaskStatus::Idle);
        }
        None
    }

    /// agent 检测线程识别到该终端在跑某 agent 后调用, 装上对应授权框正则,
    /// 让 body 正则识别"等你决策"(WaitingInput)。kind = AgentKind::as_str()
    /// ("claude"/"codex"/…); None = 非 agent(回纯 shell), 清空规则。
    ///
    /// 关键修复:detector 用 shell 命令("zsh")构造, agent_rules 恒 None →
    /// match_waiting 从不执行。agent 在 shell 内跑, 必须在这里按嗅探到的 kind 补装。
    pub fn set_agent_rules(&mut self, kind: Option<&str>) {
        self.agent_rules = kind.and_then(pick_rules);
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

    /// 喂入一个 chunk,返回新状态(若变化)。
    pub fn feed(&mut self, chunk: &[u8]) -> Option<TaskStatus> {
        if chunk.is_empty() {
            return self.tick();
        }
        self.last_chunk_at = Instant::now();
        let prev = self.current;

        // OSC 133/633 / 0/1/2 / 7 优先
        match self.parse_osc(chunk) {
            OscOutcome::StatusChanged => {
                // 状态变更类 OSC 已设置 state
            }
            OscOutcome::TitleStopped => {
                // 标题 spinner→静态已置 Idle(finalized), 仍需跑 body 正则以捕获同 chunk 的授权框
                if let Some(rules) = self.agent_rules {
                    self.append_ring(chunk);
                    if self.match_waiting(rules) {
                        self.current = TaskStatus::WaitingInput;
                        self.idle_finalized_by_osc = false;
                    }
                }
            }
            OscOutcome::None => {
                // 通用规则:任何输出 → running(若不在 waiting_input)
                // Stalled 状态收到任何输出立即解除回 Running.
                if self.current != TaskStatus::WaitingInput {
                    self.current = TaskStatus::Running;
                    self.idle_finalized_by_osc = false;
                    self.has_been_running = true;
                }
                if let Some(rules) = self.agent_rules {
                    // stdout 规则(append 到 ring,跑正则)
                    self.append_ring(chunk);
                    if self.match_waiting(rules) {
                        self.current = TaskStatus::WaitingInput;
                        self.idle_finalized_by_osc = false;
                    }
                }
            }
        }

        // 嗅探 effort: claude 工作动画带 "thinking with <effort> effort"(零侵入).
        // **不**按 agent_rules 把门 —— detector 是用 shell 命令(zsh)创建的, agent_rules
        // 恒为 None(agent 在 shell 里跑), 否则此处永不执行(effort 抓不到的真因).
        // "thinking" 预检省开销; extract_effort 要求完整 "thinking with <word> effort",
        // 是 claude 独有字串, shell 输出几乎不会误命中。
        if contains_subslice(chunk, b"thinking") {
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

    /// 周期性 tick(由上层定时调用) — 检测 idle 超时 + stalled 超时。
    pub fn tick(&mut self) -> Option<TaskStatus> {
        // 1) Running 持续 IDLE_TIMEOUT_MS 无输出 → Idle
        if self.current == TaskStatus::Running
            && self.last_chunk_at.elapsed() > Duration::from_millis(IDLE_TIMEOUT_MS)
        {
            self.current = TaskStatus::Idle;
            // 超时静默 = 普通 idle, **不**算"完成"(by_osc=false)。"完成"靠可靠信号判:
            // feed 路径的 OSC 133;D / 标题 spinner→静态(apply_title), 或上层 transcript
            // (claude stop_reason=end_turn / codex task_complete)。不靠"停了多久"猜完成。
            self.idle_finalized_by_osc = false;
            return Some(TaskStatus::Idle);
        }
        // 2) Idle 状态 + stall 检测开启 + 曾 Running + 用户发过输入且
        //    比最后一次 agent 输出更新 + 超过 stall 阈值 → Stalled.
        //    WaitingInput 不升 Stalled (已知在等用户).
        //    Done/Stalled 也不重复触发.
        //    四道守门 (按代价从低到高):
        //      a. stall_enabled — 用户主动开启 Stalled 通知 + 该 terminal 跑 agent
        //      b. current == Idle — 还没卡且 agent 也不在产出 (Running 期间不算卡)
        //      c. has_been_running — 新开窗口从未活过不算"卡住"
        //      d. user_input 是最新事件 — 排除"agent 任务完成后停在 prompt"误报.
        //         claude/codex 跑完任务等输入和 agent 真挂了表象相同, 只有用户
        //         实际提了问 agent 没回应才算"卡". 用户离席 → 自然不响.
        let user_recent = match self.last_user_input_at {
            Some(t) => t > self.last_chunk_at,
            None => false,
        };
        // 用户发过输入未获回应, 或 TUI agent 的标题 spinner 仍处于活跃 turn 却长时间静默
        // (如回显用户输入后在 API 调用中途卡死) → 均视为等待 agent 响应。
        let awaiting_agent = user_recent || self.title_spinner;
        if self.stall_enabled
            && self.current == TaskStatus::Idle
            && self.has_been_running
            && awaiting_agent
            && self.last_chunk_at.elapsed() >= Duration::from_millis(self.stall_threshold_ms)
        {
            self.current = TaskStatus::Stalled;
            return Some(TaskStatus::Stalled);
        }
        None
    }

    fn append_ring(&mut self, chunk: &[u8]) {
        let stripped = strip_ansi(chunk);
        self.last_appended = stripped.len();
        self.ring.extend_from_slice(&stripped);
        if self.ring.len() > RING_SIZE {
            let drain = self.ring.len() - RING_SIZE;
            self.ring.drain(0..drain);
        }
    }

    /// 只扫 ring 尾部窗口(本次追加 + MATCH_LOOKBACK 回看):更早的内容在之前的 chunk 里
    /// 已经扫过, 再扫一遍只是白跑正则. 窗口起点回退到 UTF-8 字符边界, 不切碎多字节字符.
    fn match_waiting(&self, rules: &agent::AgentDef) -> bool {
        let len = self.ring.len();
        let mut start = len.saturating_sub(self.last_appended + MATCH_LOOKBACK);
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
    /// 支持跨 chunk 重组:仅当真正不完整的已识别 OSC 头落到 chunk 末尾时才进 `osc_carry`。
    fn parse_osc(&mut self, chunk: &[u8]) -> OscOutcome {
        // 窗口重置
        if self.osc_window_start.elapsed() > Duration::from_millis(OSC_RATE_WINDOW_MS) {
            self.osc_window_start = Instant::now();
            self.osc_recent_count = 0;
        }

        // Fast path:无 ESC 且 carry 空 → 不可能有 OSC
        if self.osc_carry.is_empty() && !chunk.contains(&0x1b) {
            return OscOutcome::None;
        }

        // Slow path:拼接 carry + chunk
        let buf: std::borrow::Cow<'_, [u8]> = if self.osc_carry.is_empty() {
            std::borrow::Cow::Borrowed(chunk)
        } else {
            let mut v: Vec<u8> = Vec::with_capacity(self.osc_carry.len() + chunk.len());
            v.extend_from_slice(&self.osc_carry);
            v.extend_from_slice(chunk);
            self.osc_carry.clear();
            std::borrow::Cow::Owned(v)
        };
        let buf: &[u8] = &buf;

        let mut outcome = OscOutcome::None;
        let mut i = 0;
        let mut incomplete_start: Option<usize> = None;

        while i < buf.len() {
            // 寻找 `\x1b]`(OSC introducer)
            if buf[i] != 0x1b {
                i += 1;
                continue;
            }
            if i + 1 >= buf.len() {
                incomplete_start = Some(i);
                break;
            }
            if buf[i + 1] != b']' {
                // 非 OSC 的 ESC(可能是 CSI),跳过
                i += 1;
                continue;
            }

            let rest = &buf[i + 2..];

            // OSC 0/1/2 = icon/window title. claude/codex 把工作态写进标题
            // (braille spinner=working / 静态=idle). 单独处理: 不计入 133/633 限速.
            if rest.len() >= 2 && matches!(rest[0], b'0' | b'1' | b'2') && rest[1] == b';' {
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
                        match self.apply_title(payload) {
                            TitleEffect::SpinnerActive => {
                                outcome = OscOutcome::StatusChanged;
                            }
                            TitleEffect::SpinnerStopped => {
                                outcome = OscOutcome::TitleStopped;
                            }
                            TitleEffect::Unchanged => {}
                        }
                        i = payload_start + rel_after;
                        continue;
                    }
                }
            }

            // OSC 7 = 标准终端工作目录上报 (`file://<host><percent-encoded-path>`), 元数据类.
            if rest.len() >= 2 && rest[0] == b'7' && rest[1] == b';' {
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

            // OSC 133 / 633: 至少需要 "<id>;<kind>" 5 字节
            if rest.len() >= 5 && (rest.starts_with(b"133;") || rest.starts_with(b"633;")) {
                let is_633 = rest[0] == b'6';
                // 限速:超额的 133/633 丢弃(找到终结符后跳过,不计数、不应用),但**继续扫描
                // 后续标题 OSC**——若一刀切 break,同 chunk 里排在后面的 spinner→静态标题帧会
                // 一并丢掉,title_spinner 残留 true,下次任意静态标题变更会伪造 turn-done。
                if self.osc_recent_count >= OSC_RATE_LIMIT {
                    match find_osc_terminator(&buf[i + 6..]) {
                        OscTerminator::Incomplete => {
                            // 超额且不完整:彻底丢弃,不入 carry(防逃逸限速到下一窗口)
                            break;
                        }
                        OscTerminator::Aborted(rel_resume) => {
                            i = i + 6 + rel_resume;
                            continue;
                        }
                        OscTerminator::Complete(_, rel_after) => {
                            i = i + 6 + rel_after;
                            continue;
                        }
                    }
                }

                let kind_idx = i + 6;
                let kind_byte = buf[kind_idx];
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
                        self.osc_recent_count += 1;
                        if self.apply_osc(is_633, kind_byte, payload) {
                            outcome = OscOutcome::StatusChanged;
                        }
                        i = payload_start + rel_after;
                        continue;
                    }
                }
            }

            // 末尾截断的已识别 OSC 前缀(如 `\x1b]`, `\x1b]7`, `\x1b]133;`) → 留待下一 chunk 拼接
            if is_known_osc_prefix(rest) {
                incomplete_start = Some(i);
                break;
            }

            // 未知 OSC (如 OSC 8/10/11/52/1337): 跳过整条序列, 绝不放进 osc_carry
            match find_osc_terminator(rest) {
                OscTerminator::Complete(_, rel_after) => {
                    i = i + 2 + rel_after;
                }
                OscTerminator::Aborted(rel_resume) => {
                    i = i + 2 + rel_resume;
                }
                OscTerminator::Incomplete => {
                    // 仅当末尾恰好是孤立 ESC 时保留该单字节(可能是下一条 OSC 的起点)
                    if buf.last() == Some(&0x1b) {
                        incomplete_start = Some(buf.len() - 1);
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

        outcome
    }

    /// 应用解析出的 OSC 133/633 payload 到状态字段。
    /// 返回 true 仅当该 OSC 触发了状态变更(`A/B/C/D`); 元数据(`633;P`)返回 false。
    fn apply_osc(&mut self, is_633: bool, kind: u8, payload: &[u8]) -> bool {
        match kind {
            b'A' | b'B' => {
                // FTCS 133;A=prompt 开始 / B=prompt 结束: shell 就绪、在 prompt 等输入。
                // 仅 133/633;D 标记 idle_finalized_by_osc = true; A/B 在本就 Idle 时保留原值
                // (支持 D 与 A 同 chunk 或相邻 chunk), 否则置 false(防启动 MOTD/首屏 prompt 误报完成)。
                if self.current != TaskStatus::Idle {
                    self.idle_finalized_by_osc = false;
                }
                self.current = TaskStatus::Idle;
                true
            }
            b'C' => {
                self.current = TaskStatus::Running;
                self.idle_finalized_by_osc = false;
                self.has_been_running = true;
                // 状态转出 WaitingInput: 清空 ring, 否则旧的 `(y/n)` 等残留文本
                // 会在下一个普通输出 chunk 触发 match_waiting, 把状态误弹回 WaitingInput.
                self.ring.clear();
                true
            }
            b'D' => {
                self.current = TaskStatus::Idle;
                self.idle_finalized_by_osc = true;
                // 同上: 命令结束转 Idle 时清空 ring, 防残留确认提示误命中.
                self.ring.clear();
                true
            }
            b'P' if is_633 => {
                // 633;P;Cwd=<path>(VSCode 还有 IsWindows= 等其他键,只关心 Cwd) — 纯元数据
                if let Ok(s) = std::str::from_utf8(payload) {
                    if let Some(path) = s.strip_prefix("Cwd=") {
                        if !path.is_empty() {
                            self.current_cwd = Some(path.to_owned());
                        }
                    }
                }
                false
            }
            _ => false,
        }
    }

    /// 应用 OSC 0/1/2 窗口标题。claude/codex 把工作态编码进标题字形:
    ///   - 含 braille spinner(⠋⠙⠹… U+2800–U+28FF) → 正在工作 → Running(并清 ring 防残留
    ///     上一轮确认提示误命中)。
    ///   - 不含 braille 且**上次在 spin** → spinner 刚停 → 本 turn 结束 → Idle(标 finalized,
    ///     等同 OSC D 的"真完成", 供通知层用)。同 chunk 若 body 有授权框, feed 的 body 正则
    ///     会把 Idle 覆盖成 WaitingInput。
    ///   - 不含 braille 且本就没在 spin → 普通标题变更, 不动状态。
    fn apply_title(&mut self, payload: &[u8]) -> TitleEffect {
        if contains_braille(payload) {
            self.current = TaskStatus::Running;
            self.idle_finalized_by_osc = false;
            self.has_been_running = true;
            self.title_spinner = true;
            self.last_spinner_at = Some(Instant::now());
            self.ring.clear();
            TitleEffect::SpinnerActive
        } else if self.title_spinner {
            self.current = TaskStatus::Idle;
            self.idle_finalized_by_osc = true;
            self.title_spinner = false;
            TitleEffect::SpinnerStopped
        } else {
            TitleEffect::Unchanged
        }
    }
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
            | b"13"
            | b"133"
            | b"133;"
            | b"6"
            | b"63"
            | b"633"
            | b"633;"
    )
}

/// 解析 OSC 7 payload: `file://<host><percent-encoded-path>` (支持 `file://hostname/path` 与
/// `file:///path`)。解码 `%XX` UTF-8 字节; 拒绝空路径、非法 scheme、畸形百分号编码、NUL 与非法 UTF-8。
fn parse_osc7_uri(payload: &[u8]) -> Option<String> {
    let s = std::str::from_utf8(payload).ok()?;
    if s.len() < 7 || !s[..7].eq_ignore_ascii_case("file://") {
        return None;
    }
    let rest = &s[7..];
    let slash = rest.find('/')?;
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

/// 标题里是否含 braille 字符(U+2800–U+28FF)。agent 的 spinner 动画帧都在此区间,
/// 出现即表示"正在工作"。UTF-8 编码为 `E2 A0..A3 80..BF`,判前两字节即可。
fn contains_braille(payload: &[u8]) -> bool {
    payload
        .windows(2)
        .any(|w| w[0] == 0xE2 && (0xA0..=0xA3).contains(&w[1]))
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

/// 极简 ANSI/CSI 序列剥离
/// 处理 CSI `\e[...m`、OSC `\e]...BEL/ST`、3 字节字符集指定(`ESC ( B` 等), 并丢弃末尾孤立 ESC
fn strip_ansi(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == 0x1b {
            if i + 1 >= input.len() {
                // 丢弃末尾孤立 ESC
                break;
            }
            match input[i + 1] {
                b'[' => {
                    // CSI 直到终结字节 0x40..=0x7e
                    let mut j = i + 2;
                    while j < input.len() && !(0x40..=0x7e).contains(&input[j]) {
                        j += 1;
                    }
                    i = (j + 1).min(input.len());
                    continue;
                }
                b']' => {
                    // OSC 直到 BEL 或 \e\\
                    let mut j = i + 2;
                    while j < input.len() && input[j] != 0x07 {
                        if input[j] == 0x1b && j + 1 < input.len() && input[j + 1] == b'\\' {
                            j += 1;
                            break;
                        }
                        j += 1;
                    }
                    i = (j + 1).min(input.len());
                    continue;
                }
                // 3 字节字符集指定序列(ESC ( B / ESC ) 0 / ESC * / ESC + / ESC #)
                b'(' | b')' | b'*' | b'+' | b'#' => {
                    i = (i + 3).min(input.len());
                    continue;
                }
                _ => {
                    i += 2;
                    continue;
                }
            }
        }
        out.push(input[i]);
        i += 1;
    }
    out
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
        let _ = d.feed(b"Apply edits? (y)\n");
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
        let cjk = "是否继续".as_bytes();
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

    /// H7: OSC 7 file:// URI 解析(主机名/无主机名/空格/CJK 百分号编码/畸形拒绝)
    #[test]
    fn osc_7_parses_cwd_and_rejects_malformed() {
        let mut d = StatusDetector::new("zsh");
        let _ = d.feed(b"\x1b]7;file://myhost.local/Users/example/my%20project\x07");
        assert_eq!(d.current_cwd(), Some("/Users/example/my project"));

        // 无主机名 file:///path + CJK UTF-8 百分号编码("中文")
        let _ = d.feed(b"\x1b]7;file:///Users/example/%E4%B8%AD%E6%96%87/repo\x1b\\");
        assert_eq!(d.current_cwd(), Some("/Users/example/中文/repo"));

        // 畸形 URI 不覆盖已有有效 cwd
        for bad in [
            b"\x1b]7;\x07".as_slice(),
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
                "malformed OSC 7 should be ignored: {:?}",
                String::from_utf8_lossy(bad)
            );
        }

        // 跨 chunk 拆分 OSC 7 仍能正常解析
        let _ = d.feed(b"\x1b]7;file:///Users/example/");
        let _ = d.feed(b"split%20dir\x07");
        assert_eq!(d.current_cwd(), Some("/Users/example/split dir"));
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
}
