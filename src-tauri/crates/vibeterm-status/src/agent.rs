//! 进程层 agent 识别(借鉴 Prowl 的 AgentClassifier)
//!
//! 输入:shell 子进程 pid。
//! 流程:
//!   1. 每轮拉一次全进程表 `ProcessTable::snapshot()`(unix:`ps -axww -o pid=,ppid=,command=`),
//!      对各 shell pid 做 PPID 链 DFS 枚举子孙进程
//!   2. 取每行 command 第一个 token,小写归一
//!   3. 对照 AGENT_DEFS 表识别 → 返回 AgentKind
//!
//! 性能:上层 3s 轮询每轮只 spawn 一次 ps(而非每终端两次),不是 hot path。
//!
//! 当前简化版本:
//!   - 不跨轮缓存 — 每轮 fresh 跑一次 ps(macOS 上 < 5ms,Linux 类似)
//!   - 不打分(Prowl 用打分应对 wrapped runtimes 如 npm-exec 启动 claude;
//!     这里先做基础识别,后续如有需要再加候选打分)
//!   - Windows 走两阶段轻量级 Win32 枚举: `snapshot()` 仅用 Toolhelp32 扫 `(pid, ppid, exe_name)`
//!     (绝不对无关系统进程调用 OpenProcess / ReadProcessMemory), 仅对 VibeTerm shell 的
//!     少量后裔按需调用 `NtQueryInformationProcess(ProcessCommandLineInformation)` 拿完整 cmdline;
//!     npm 全局装的 claude 在 Windows 是 `node …\claude-code\cli.js`, 靠
//!     `mentions_binary` 的反斜杠分隔兜底命中

use serde::{Deserialize, Serialize};

/// 14 种 agent — 与 Prowl 对齐并扩展深度适配的 Antigravity (`agy`) 与 xAI Grok (`grok`)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum AgentKind {
    Pi,
    Claude,
    Codex,
    Agy,
    Grok,
    Gemini,
    Cursor,
    Cline,
    // snake_case 会导出 "open_code",但运行时值(as_str()/tasks.json/前端比较)
    // 一律是 "opencode" —— rename 对齐,否则 TS 镜像类型与实际 wire 值漂移。
    #[serde(rename = "opencode")]
    OpenCode,
    Copilot,
    Kimi,
    Droid,
    Amp,
    Aider, // 本项目已有的(Prowl 没列入但 status crate 已有规则)
}

impl AgentKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            AgentKind::Pi => "pi",
            AgentKind::Claude => "claude",
            AgentKind::Codex => "codex",
            AgentKind::Agy => "agy",
            AgentKind::Grok => "grok",
            AgentKind::Gemini => "gemini",
            AgentKind::Cursor => "cursor",
            AgentKind::Cline => "cline",
            AgentKind::OpenCode => "opencode",
            AgentKind::Copilot => "copilot",
            AgentKind::Kimi => "kimi",
            AgentKind::Droid => "droid",
            AgentKind::Amp => "amp",
            AgentKind::Aider => "aider",
        }
    }
}

/// 单个 agent 的完整定义 —— **全项目唯一的 agent 数据源**。
/// 此前 classify / cmdline 关键字表 / pick_rules / AgentKind::ALL 四处平行维护,
/// 加一个 agent 要改四处且无机制保证同步;现在全部从本表派生。
pub struct AgentDef {
    pub kind: AgentKind,
    /// 进程/命令 basename 别名(classify 与 pick_rules 精确匹配,小写)
    pub aliases: &'static [&'static str],
    /// cmdline 关键字扫描用(wrapper 进程如 `node /path/claude` 的兜底识别)。
    /// **只列假阳性风险低的独特关键字**:pi/amp/cursor 这类泛词留空,
    /// 否则普通命令行(`pip`/`ampere`/编辑器路径)会让终端被误判成 agent。
    pub cmdline_keywords: &'static [&'static str],
    /// 授权框正则(strip ANSI 后在 16KB ring 上匹配 → WaitingInput)。
    /// 校准原则(2026-05-30,带血):必须用**菜单独有措辞**,agent 正文里
    /// 自然出现的泛词("do you want to proceed"/"(y/n)" 在 claude 叙述中常见)会闪假黄灯。
    pub waiting_patterns: &'static [&'static str],
    /// 编译后的 regex 缓存(OnceLock 只 build 一次)
    pub compiled: std::sync::OnceLock<Vec<regex::Regex>>,
}

impl AgentDef {
    pub fn compiled_patterns(&self) -> &[regex::Regex] {
        self.compiled.get_or_init(|| {
            self.waiting_patterns
                .iter()
                .filter_map(|p| regex::Regex::new(p).ok())
                .collect()
        })
    }
}

macro_rules! agent_def {
    ($kind:expr, $aliases:expr, $kws:expr, $patterns:expr) => {
        AgentDef {
            kind: $kind,
            aliases: $aliases,
            cmdline_keywords: $kws,
            waiting_patterns: $patterns,
            compiled: std::sync::OnceLock::new(),
        }
    };
}

/// 匹配真实交互审批/信任菜单行首(兼容 `\n` / `\r` 换行、常见方框竖边 `│┃║|╭╰┌└├`、
/// 选中光标 `❯>›●•▸►→` 与编号前缀 `1. `), 拦截正文叙述、引号、代码字符串与 git diff 中的误报。
macro_rules! menu_pat {
    ($body:literal) => {
        concat!(
            r"(?im)(?:^|\r)[ \t]*(?:[│┃║|╭╰┌└├]\s*)?(?:[❯>›●•▸►→]\s*)?(?:\d+\.\s*)?",
            $body
        )
    };
}

/// 14 个 agent 的唯一数据源。新增 agent 只改这里(TS 镜像测试会提醒同步 ipc-types)。
pub static AGENT_DEFS: [AgentDef; 14] = [
    // claude 真实授权 UI(2.x, 实测): 带框编号菜单
    //   "Do you want to proceed?  ❯ 1. Yes / 2. Yes, and don't ask again / 3. No, and tell Claude…"
    // 信任框(实测): "Do you trust the files in this folder? / ❯ 1. Yes, I trust this folder / 2. No, exit"。
    //   - claude 2.x 菜单根本不用 (y/n);
    //   - 全部行首锚定, 杜绝正文/代码/diff 里出现 "trust this folder" 或引号引用菜单文案时假闪黄灯。
    agent_def!(
        AgentKind::Claude,
        &["claude", "claude-code"],
        &["claude"],
        &[
            menu_pat!(r"no, and tell claude\b"), // 授权菜单选项 3, 菜单独有, 最稳
            menu_pat!(r"yes, and don't ask again\b"), // 授权菜单选项 2(避免正文 "don't ask again" 误报)
            menu_pat!(r"do you trust the files in this folder\?"), // 首次进目录信任框标题
            menu_pat!(r"yes, i trust this folder\b"), // 首次进目录信任框选项 1(替代泛词 "trust this folder")
            menu_pat!(r"continue with this plan\?"),  // plan 模式确认
        ]
    ),
    // codex 命令/编辑/权限/网络审批 & 信任框 UI(原生 Rust 二进制实测校准):
    //   - Codex 原生 TUI 使用编号菜单, 不用 (y/n) / [y/n], 移除后彻底消除测试日志与正文误报;
    //   - 全部行首锚定(配合 AnsiStripper 的 CSI 行变化换行还原, 兼容 Ratatui / ConPTY 全屏框)。
    agent_def!(
        AgentKind::Codex,
        &["codex"],
        &["codex"],
        &[
            menu_pat!(
                r"would you like to (run the following command|make the following edits|grant these permissions|send input to (the existing )?terminal)\?"
            ),
            menu_pat!(r"do you want to approve network access to\b"),
            menu_pat!(r"no, and tell codex what to do differently\b"),
            menu_pat!(r"no, continue without running it\b"),
            menu_pat!(
                r"yes, and don't ask again for (this command|commands that start with|these files)\b"
            ),
            menu_pat!(r"yes, and allow these permissions for this session\b"),
            menu_pat!(r"trust all and continue\b"),
        ]
    ),
    // Google Antigravity CLI (`agy`) — 授权与项目信任菜单独有选项(行首锚定, 避开正文/代码/diff 误报)
    agent_def!(
        AgentKind::Agy,
        &["agy", "antigravity", "antigravity-cli"],
        &["antigravity-cli", "antigravity", "agy"],
        &[
            menu_pat!(r"yes, and always (allow|grant permission)\b"),
            menu_pat!(r"no, and always deny\b"),
            menu_pat!(r"yes, grant permission for\b"),
            menu_pat!(
                r"yes, allow (for this (conversation|task)|tool call|once|access|creation)\b"
            ),
            menu_pat!(
                r"no, (deny (tool call|permission|access|creation)|reject (this change|call))\b"
            ),
            menu_pat!(r"do you trust the contents of this project\?"),
            menu_pat!(r"yes, i trust this folder\b"),
        ]
    ),
    // xAI Grok CLI (`grok` / Grok Build, 实际可执行目标常链接到 ~/.grok/[downloads/]agent-host*)
    agent_def!(
        AgentKind::Grok,
        &["grok", "grok-cli"],
        &[
            "grok",
            ".grok/agent-host",
            ".grok\\agent-host",
            ".grok/downloads/agent-host",
            ".grok\\downloads\\agent-host",
        ],
        &[
            menu_pat!(r"no, and tell grok\b"),
            menu_pat!(r"yes, and don't ask again\b"),
            menu_pat!(r"no, reject \(type to add feedback\)"),
            menu_pat!(r"do you trust the contents of this directory\b"),
            menu_pat!(r"always allow (this command|on all sessions)\b"),
            menu_pat!(r"yes, allow (edits in|once)\b"),
        ]
    ),
    agent_def!(
        AgentKind::Aider,
        &["aider"],
        &["aider"],
        &[
            r"(?i)\byes/no\b",
            r"(?i)\(y\)es/\(n\)o|\(y\)es",
            r"(?i)\badd .* to the chat\?",
            r"(?i)\bedit the files\?",
        ]
    ),
    // Gemini CLI — Google 官方, 多用 ? 结尾的英文确认 + y/n
    agent_def!(
        AgentKind::Gemini,
        &["gemini"],
        &["gemini"],
        &[
            r"(?i)\(y/n\)",
            r"(?i)\[y/n\]",
            r"(?i)\bproceed\?",
            r"(?i)\bapply changes\?",
        ]
    ),
    // Cursor CLI / cursor-agent — 关键字只认 cursor-agent(裸 "cursor" 误报高:编辑器路径)
    agent_def!(
        AgentKind::Cursor,
        &["cursor", "cursor-agent"],
        &["cursor-agent"],
        &[
            r"(?i)\(y/n\)",
            r"(?i)\[y/n\]",
            r"(?i)\baccept\?",
            r"(?i)\bkeep changes\?",
        ]
    ),
    // Cline — VSCode 插件 + 独立 CLI 形态
    agent_def!(
        AgentKind::Cline,
        &["cline"],
        &["cline"],
        &[
            r"(?i)\(y/n\)",
            r"(?i)\[y/n\]",
            r"(?i)\bapprove\?",
            r"(?i)\bproceed with [^.\n]{0,40}\?",
        ]
    ),
    // OpenCode — 开源 Claude Code-like
    agent_def!(
        AgentKind::OpenCode,
        &["opencode", "open-code"],
        &["opencode"],
        &[
            r"(?i)\(y/n\)",
            r"(?i)\[y/n\]",
            r"(?i)\byes/no\b",
            r"(?i)\(y\)es",
            r"(?i)\bconfirm\b[^.\n]{0,40}\?",
        ]
    ),
    // GitHub Copilot CLI / ghcs
    agent_def!(
        AgentKind::Copilot,
        &["copilot", "github-copilot", "ghcs"],
        &["copilot", "ghcs"],
        &[
            r"(?i)\(y/n\)",
            r"(?i)\[y/n\]",
            r"(?i)\bselect an option\b",
            r"(?i)\ballow this command\b",
        ]
    ),
    // Kimi / Moonshot CLI
    agent_def!(
        AgentKind::Kimi,
        &["kimi"],
        &["kimi"],
        &[
            r"(?i)\(y/n\)",
            r"(?i)\[y/n\]",
            r"是否继续[^。！\n]{0,20}[?？]",
            r"是否同意[^。！\n]{0,20}[?？]",
        ]
    ),
    // Droid (Factory.ai)
    agent_def!(
        AgentKind::Droid,
        &["droid"],
        &["droid"],
        &[
            r"(?i)\(y/n\)",
            r"(?i)\[y/n\]",
            r"(?i)\bapprove plan\b",
            r"(?i)\bcontinue\?",
        ]
    ),
    // Amp (Sourcegraph) — "amp" 太泛, 不参与 cmdline 关键字扫描
    agent_def!(
        AgentKind::Amp,
        &["amp", "amp-local"],
        &[],
        &[
            r"(?i)\(y/n\)",
            r"(?i)\[y/n\]",
            r"(?i)\(y\)es",
            r"(?i)\b(approve|proceed)\b[^.\n]{0,40}\?",
        ]
    ),
    // Pi — "pi" 太泛(pip/pipx…), 不参与 cmdline 关键字扫描
    agent_def!(
        AgentKind::Pi,
        &["pi"],
        &[],
        &[r"(?i)\(y/n\)", r"(?i)\[y/n\]"]
    ),
];

/// 进程名 → AgentKind(小写比对;从 AGENT_DEFS 派生)
fn classify(name: &str) -> Option<AgentKind> {
    let lower = name.to_lowercase();
    AGENT_DEFS
        .iter()
        .find(|d| d.aliases.contains(&lower.as_str()))
        .map(|d| d.kind)
}

/// Wrapped runtime — 这些 binary 本身不是 agent,但其参数往往包含真正的 agent 命令。
/// 如 `node /usr/local/bin/claude`、`python3.12 /path/aider` 应识别为对应 agent。
/// cmd / powershell / pwsh:Windows 上 npm shim(claude.cmd)经它们二跳启动。
fn is_wrapper(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "node"
            | "deno"
            | "bun"
            | "python"
            | "pythonw"
            | "ruby"
            | "npx"
            | "pnpx"
            | "yarn"
            | "cmd"
            | "powershell"
            | "pwsh"
    ) {
        return true;
    }
    // 兼容带版本号的 Python: python3 / python3.11 / python3.12 / pythonw3.13 等
    if let Some(ver) = lower
        .strip_prefix("pythonw")
        .or_else(|| lower.strip_prefix("python"))
    {
        return !ver.is_empty()
            && ver.as_bytes()[0].is_ascii_digit()
            && ver.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    }
    false
}

/// 从命令行 token 提取候选 agent 名(去引号、去 path、去扩展名、去 --flag)。
/// Windows 形态一并处理:反斜杠路径、`"C:\…\claude.exe"` 引号、.exe/.cmd/.bat/.ps1。
fn token_to_name(token: &str) -> Option<String> {
    let trimmed = token.trim().trim_matches(|c| c == '"' || c == '\'');
    if trimmed.starts_with('-') || trimmed.is_empty() {
        return None;
    }
    // 去 path 前缀(`/` 与 `\` 都是分隔符)
    let last = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    // 去常见后缀(大小写不敏感 —— Windows 下可能是 .EXE)。
    // 长度从 last 自身减后缀长算(to_lowercase 对非 ASCII 可能变长,不能用 lower 的下标)。
    let lower = last.to_lowercase();
    let base_len = [".js", ".mjs", ".exe", ".cmd", ".bat", ".ps1"]
        .iter()
        .find(|ext| lower.ends_with(*ext))
        .map(|ext| last.len().saturating_sub(ext.len()))
        .unwrap_or(last.len());
    let base = &last[..base_len];
    if base.is_empty() {
        return None;
    }
    Some(base.to_string())
}

/// 一次拉取的全进程表快照 (pid, ppid, cmdline_or_exe) + ppid → 子进程索引。
/// 上层每轮识别拉一次, 对所有 shell pid 共享, 避免每终端各 spawn 一次 ps。
pub struct ProcessTable {
    procs: Vec<(u32, u32, String)>,
    children: std::collections::HashMap<u32, Vec<usize>>,
    /// Windows 下 Toolhelp32 快照仅含 exe_name, 置 true 后在 `descendant_entries` 中
    /// 仅对实际后裔 PID 按需查询完整命令行; 测试合成表置 false 避免误查宿主同号 PID。
    #[cfg(windows)]
    lazy_cmdline: bool,
}

impl ProcessTable {
    /// 拉一次全进程表. 拿不到(ps 失败 / 不支持的平台)则为空表 → 一律识别为 None.
    pub fn snapshot() -> Self {
        let procs = list_all_processes().unwrap_or_default();
        Self::build(
            procs,
            #[cfg(windows)]
            true,
        )
    }

    fn build(procs: Vec<(u32, u32, String)>, #[cfg(windows)] lazy_cmdline: bool) -> Self {
        let mut children: std::collections::HashMap<u32, Vec<usize>> =
            std::collections::HashMap::new();
        for (i, (_, ppid, _)) in procs.iter().enumerate() {
            children.entry(*ppid).or_default().push(i);
        }
        Self {
            procs,
            children,
            #[cfg(windows)]
            lazy_cmdline,
        }
    }

    /// 给 shell pid,返回识别到的 `(agent, descendant_pid)`;无前台命令或不在 agent 表中返回 None
    pub fn detect_agent_pid_for_shell(&self, shell_pid: u32) -> Option<(AgentKind, u32)> {
        detect_agent_pid_in_entries(&self.descendant_entries(shell_pid))
    }

    /// 给 shell pid,返回识别到的 `(agent, agent_pid, launch_chain_cmdline)`。
    /// `launch_chain_cmdline` 仅拼接从 `agent_pid` 沿 `ppid` 向上回溯至 `shell_pid`(不含 `shell_pid` 自身、
    /// 且不含 `agent_pid` 再往下派生的工具子进程)的启动链命令行 —— 既能无损保留 `node codex.js --full-auto`
    /// 等包装脚本传入的权限标志,又绝不会被 Agent 正在执行的 `bash -c "echo --yolo"` 子命令污染提权。
    pub fn detect_agent_cmdline_for_shell(
        &self,
        shell_pid: u32,
    ) -> Option<(AgentKind, u32, String)> {
        let entries = self.descendant_entries(shell_pid);
        let (kind, agent_pid) = detect_agent_pid_in_entries(&entries)?;
        let cmd_by_pid: std::collections::HashMap<u32, String> = entries.into_iter().collect();
        let ppid_by_pid: std::collections::HashMap<u32, u32> =
            self.procs.iter().map(|&(p, pp, _)| (p, pp)).collect();

        let mut chain = Vec::new();
        let mut cur = agent_pid;
        let mut seen = std::collections::HashSet::new();
        while cur != 0 && cur != shell_pid && seen.insert(cur) {
            if let Some(c) = cmd_by_pid.get(&cur) {
                chain.push(c.as_str());
            }
            match ppid_by_pid.get(&cur) {
                Some(&pp) => cur = pp,
                None => break,
            }
        }
        chain.reverse();
        Some((kind, agent_pid, chain.join(" ")))
    }

    /// 给 shell pid,返回识别到的 agent;无前台命令或不在 agent 表中返回 None
    pub fn detect_agent_for_shell(&self, shell_pid: u32) -> Option<AgentKind> {
        self.detect_agent_pid_for_shell(shell_pid).map(|(k, _)| k)
    }

    /// 列 shell_pid 的所有后裔进程 `(pid, cmdline)` (DFS via PPID).
    /// 穿透 process group 边界 — codex / node 等用 setsid 起新 pgid 时仍能找到.
    fn descendant_entries(&self, shell_pid: u32) -> Vec<(u32, String)> {
        // visited 防御 ppid 环导致死循环.
        let mut frontier = vec![shell_pid];
        let mut visited = std::collections::HashSet::new();
        visited.insert(shell_pid);
        let mut found = Vec::<(u32, String)>::new();
        while let Some(parent) = frontier.pop() {
            let Some(kids) = self.children.get(&parent) else {
                continue;
            };
            for &i in kids {
                let (pid, _, cmd) = &self.procs[i];
                if visited.insert(*pid) {
                    #[cfg(windows)]
                    let resolved = if self.lazy_cmdline {
                        query_windows_cmdline(*pid).unwrap_or_else(|| cmd.clone())
                    } else {
                        cmd.clone()
                    };
                    #[cfg(not(windows))]
                    let resolved = cmd.clone();
                    found.push((*pid, resolved));
                    frontier.push(*pid);
                }
            }
        }
        found
    }

    #[cfg(test)]
    fn descendant_commands(&self, shell_pid: u32) -> Vec<String> {
        self.descendant_entries(shell_pid)
            .into_iter()
            .map(|(_, cmd)| cmd)
            .collect()
    }
}

/// 返回包含字节偏移 `idx` 的当前命令行 token 范围(去掉包裹引号)。
fn token_bounds_at(hay: &str, idx: usize) -> (usize, usize) {
    let bytes = hay.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            let start = i + 1;
            let mut end = start;
            while end < bytes.len() && bytes[end] != quote {
                end += 1;
            }
            if idx >= i && idx <= end {
                return (start, end);
            }
            i = if end < bytes.len() { end + 1 } else { end };
        } else {
            let start = i;
            let mut end = start;
            while end < bytes.len() && !bytes[end].is_ascii_whitespace() {
                end += 1;
            }
            if idx >= start && idx < end {
                return (start, end);
            }
            i = end;
        }
    }
    (0, hay.len())
}

/// 路径前缀中是否包含 `node_modules` / `bin` / Windows Python venv 的 `scripts` / `site-packages` 段。
fn has_pkg_or_bin_segment(prefix: &str) -> bool {
    prefix
        .split(['/', '\\'])
        .any(|seg| matches!(seg, "node_modules" | "bin" | "scripts" | "site-packages"))
}

/// `kw` 是否在 cmdline(已 lowercase)里作为**可执行/脚本文件名、独立 token、或 `node_modules`/`bin` 下的包名**出现:
/// - 左边界须为 `/`、`\`、引号、空白或字符串开头(排除 `~/.codex` 点目录与前缀粘连词 `xcodex`);
/// - 右边界须为 token 末尾、`/`、`\`、`.`、`-`、`)`、`:`(排除 `codexify`/`claudebot`);
/// - 若 `kw` 落在父目录段(同 token 内后方仍有 `/` 或 `\`), 仅当该 token 前缀含 `node_modules` 或 `bin` 段时放行,
///   防止 `node ~/dev/claude-tools/server.js` 这类无关项目路径误报为 agent。
fn mentions_binary(hay: &str, kw: &str) -> bool {
    let mut from = 0;
    while let Some(rel) = hay[from..].find(kw) {
        let idx = from + rel;
        let before_ok = idx == 0
            || matches!(
                hay[..idx].chars().next_back(),
                Some('/' | '\\' | '"' | '\'' | ' ' | '\t')
            );
        let end = idx + kw.len();
        let next_char = hay[end..].chars().next();
        let after_ok = matches!(
            next_char,
            None | Some(' ' | '\t' | '/' | '\\' | '"' | '\'' | '.' | '-' | ')' | ':')
        );
        if before_ok && after_ok {
            let (tok_start, tok_end) = token_bounds_at(hay, idx);
            let prefix = &hay[tok_start.min(idx)..idx];
            let suffix = &hay[end..tok_end.max(end)];
            let in_basename = !suffix.contains('/') && !suffix.contains('\\');
            if in_basename || has_pkg_or_bin_segment(prefix) {
                return true;
            }
        }
        from = idx + kw.len();
    }
    false
}

fn has_win_exec_ext(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    [".exe", ".cmd", ".bat", ".ps1"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

fn is_win_drive_path(tok: &str) -> bool {
    let b = tok.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/')
}

/// token 末段是否带常见文件扩展名(如 `tool.py` / `index.js`, 排除 `.local` 隐藏目录与 `v1.2` 版本号)。
fn has_file_ext(tok: &str) -> bool {
    let last = tok.rsplit(['/', '\\']).next().unwrap_or(tok);
    let Some((stem, ext)) = last.rsplit_once('.') else {
        return false;
    };
    !stem.is_empty()
        && !ext.is_empty()
        && ext.len() <= 10
        && ext.as_bytes()[0].is_ascii_alphabetic()
        && ext.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn is_standard_unix_bin_path(tok: &str) -> bool {
    [
        "/bin/",
        "/sbin/",
        "/usr/bin/",
        "/usr/sbin/",
        "/usr/local/bin/",
        "/opt/homebrew/bin/",
    ]
    .iter()
    .any(|p| tok.starts_with(p))
}

/// 拆分 cmdline 为 `(argv0, rest)`，兼容:
/// 1. 单/双引号包裹路径;
/// 2. 未加引号的 Windows 含空格可执行路径(同时兼容反斜杠与 `C:/...` 正斜杠盘符路径,
///    按 token 顺序遇到 `.exe`/`.cmd`/`.bat`/`.ps1` 收口, 遇到引号/选项/新盘符/已有文件扩展名即停,
///    防止贪婪吞并后续参数里的 `.exe`);
/// 3. 未加引号的 Unix 含空格可执行路径(如 `/Users/John Doe/.local/bin/claude --flag`)。
fn split_argv0(cmd: &str) -> (&str, &str) {
    let trimmed = cmd.trim_start();
    if let Some(quote) = trimmed.chars().next().filter(|&c| c == '"' || c == '\'') {
        if let Some(close) = trimmed[1..].find(quote) {
            let end = 1 + close + 1;
            return (&trimmed[..end], trimmed[end..].trim_start());
        }
    }
    let first_ws = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
    let first_tok = &trimmed[..first_ws];
    let is_win_path = first_tok.contains('\\') || is_win_drive_path(first_tok);
    if is_win_path
        && first_ws < trimmed.len()
        && !has_win_exec_ext(first_tok)
        && !has_file_ext(first_tok)
    {
        let mut cursor = first_ws;
        while cursor < trimmed.len() {
            let ws_len = trimmed[cursor..]
                .find(|c: char| !c.is_whitespace())
                .unwrap_or(trimmed.len() - cursor);
            let tok_start = cursor + ws_len;
            if tok_start >= trimmed.len() {
                break;
            }
            let tok_len = trimmed[tok_start..]
                .find(char::is_whitespace)
                .unwrap_or(trimmed.len() - tok_start);
            let tok_end = tok_start + tok_len;
            let tok = &trimmed[tok_start..tok_end];
            if tok.starts_with('-')
                || tok.starts_with('/')
                || tok.starts_with('\\')
                || tok.contains('"')
                || tok.contains('\'')
                || is_win_drive_path(tok)
            {
                break;
            }
            if has_win_exec_ext(tok) {
                return (&trimmed[..tok_end], trimmed[tok_end..].trim_start());
            }
            if has_file_ext(tok) {
                break;
            }
            cursor = tok_end;
        }
    }
    if first_tok.starts_with('/')
        && first_ws < trimmed.len()
        && !is_standard_unix_bin_path(first_tok)
        && !token_to_name(first_tok).is_some_and(|n| classify(&n).is_some() || is_wrapper(&n))
        && !std::path::Path::new(first_tok).is_file()
    {
        // 扫描后续由空格切开的路径片段(不以 '-'/'/'/引号开头),
        // 遇到实际文件或已知 agent/wrapper 立即收口, 否则落到最后一段含 '/' 的路径续接处。
        let mut cursor = first_ws;
        let mut last_slash_end: Option<usize> = None;
        while cursor < trimmed.len() {
            let ws_len = trimmed[cursor..]
                .find(|c: char| !c.is_whitespace())
                .unwrap_or(trimmed.len() - cursor);
            let tok_start = cursor + ws_len;
            if tok_start >= trimmed.len() {
                break;
            }
            let tok_len = trimmed[tok_start..]
                .find(char::is_whitespace)
                .unwrap_or(trimmed.len() - tok_start);
            let tok_end = tok_start + tok_len;
            let tok = &trimmed[tok_start..tok_end];
            if tok.starts_with('-')
                || tok.starts_with('/')
                || tok.starts_with('"')
                || tok.starts_with('\'')
            {
                break;
            }
            if tok.contains('/') {
                let candidate = &trimmed[..tok_end];
                if std::path::Path::new(candidate).is_file()
                    || token_to_name(candidate)
                        .is_some_and(|n| classify(&n).is_some() || is_wrapper(&n))
                {
                    return (candidate, trimmed[tok_end..].trim_start());
                }
                last_slash_end = Some(tok_end);
            }
            cursor = tok_end;
        }
        if let Some(end) = last_slash_end {
            return (&trimmed[..end], trimmed[end..].trim_start());
        }
    }
    (first_tok, trimmed[first_ws..].trim_start())
}

/// 在后裔进程 `(pid, cmdline)` 列表上跑识别(纯字符串逻辑,跨平台,单测友好)
fn detect_agent_pid_in_entries(entries: &[(u32, String)]) -> Option<(AgentKind, u32)> {
    for (pid, cmd) in entries {
        let (argv0, rest) = split_argv0(cmd);
        if let Some(name) = token_to_name(argv0) {
            if let Some(agent) = classify(&name) {
                return Some((agent, *pid));
            }
            if is_wrapper(&name) {
                for t in rest.split_whitespace() {
                    if let Some(n) = token_to_name(t) {
                        if let Some(agent) = classify(&n) {
                            return Some((agent, *pid));
                        }
                    }
                }
            }
        }
    }
    // 兜底: cmdline 把 agent 名作为**路径 basename / 独立 token**出现 — 修 codex/claude 这种被
    // wrapper 隐藏在长 path 里、token 切分丢失的情况。
    // 仅对 wrapper 进程扫完整 cmdline, 非 wrapper 只查 argv0 自身: 防止 `vim claude-notes.md`、
    // `grep codex README.md`、`git commit -m "fix claude"` 等普通命令被误判为运行 AI agent。
    for (pid, cmd) in entries {
        let (argv0, _) = split_argv0(cmd);
        let wrapper = token_to_name(argv0).is_some_and(|n| is_wrapper(&n));
        let hay = if wrapper {
            cmd.to_lowercase()
        } else {
            argv0.to_lowercase()
        };
        // 关键字从 AGENT_DEFS 派生(cmdline_keywords 只含低假阳性的独特词)
        for def in &AGENT_DEFS {
            for kw in def.cmdline_keywords {
                if mentions_binary(&hay, kw) {
                    return Some((def.kind, *pid));
                }
            }
        }
    }
    None
}

#[cfg(test)]
fn detect_agent_in_cmdlines(cmdlines: &[String]) -> Option<AgentKind> {
    let entries: Vec<(u32, String)> = cmdlines
        .iter()
        .enumerate()
        .map(|(i, c)| (i as u32 + 1, c.clone()))
        .collect();
    detect_agent_pid_in_entries(&entries).map(|(k, _)| k)
}

/// 全进程表 (pid, ppid, cmdline) —— unix 走 ps 文本解析
#[cfg(unix)]
fn list_all_processes() -> Option<Vec<(u32, u32, String)>> {
    let out = std::process::Command::new("ps")
        .args(["-axww", "-o", "pid=,ppid=,command="])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut all: Vec<(u32, u32, String)> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        let mut it = trimmed.splitn(3, char::is_whitespace);
        // splitn 对任意字符串(含空串)首次 next() 必为 Some, 故这里用 else continue
        // 而非 `?`(原 `?` 永不触发, 且若触发会 return None 丢弃整张表 — 语义错).
        // 空行/空 token 真正的过滤由下方 parse::<u32>() 失败自然跳过.
        let Some(pid_s) = it.next() else { continue };
        let after_pid = trimmed[pid_s.len()..].trim_start();
        let mut it2 = after_pid.splitn(2, char::is_whitespace);
        let Some(ppid_s) = it2.next() else { continue };
        let cmd = it2.next().unwrap_or("").trim_start();
        if let (Ok(pid), Ok(ppid)) = (pid_s.parse::<u32>(), ppid_s.parse::<u32>()) {
            all.push((pid, ppid, cmd.to_string()));
        }
    }
    Some(all)
}

/// 全进程表 —— Windows 仅用 Toolhelp32 快照枚举 `(pid, ppid, exe_name)`，
/// 绝不对无关系统进程调用 `OpenProcess` / `ReadProcessMemory`（轻量且 EDR 友好）。
#[cfg(windows)]
fn list_all_processes() -> Option<Vec<(u32, u32, String)>> {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };

    // SAFETY: TH32CS_SNAPPROCESS 配合 pid=0 创建系统进程快照。
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap.is_null() || snap == INVALID_HANDLE_VALUE {
        return None;
    }
    struct SnapGuard(HANDLE);
    impl Drop for SnapGuard {
        fn drop(&mut self) {
            // SAFETY: self.0 为 CreateToolhelp32Snapshot 返回的有效非空句柄。
            unsafe { CloseHandle(self.0) };
        }
    }
    let _guard = SnapGuard(snap);

    // SAFETY: PROCESSENTRY32W 为纯数值 C 结构体, 全零初始化后填写 dwSize。
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;

    let mut all = Vec::new();
    // SAFETY: snap 有效, entry.dwSize 已初始化。
    let mut ok = unsafe { Process32FirstW(snap, &mut entry) };
    while ok != 0 {
        let nul = entry
            .szExeFile
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(entry.szExeFile.len());
        let exe_name = String::from_utf16_lossy(&entry.szExeFile[..nul]);
        all.push((entry.th32ProcessID, entry.th32ParentProcessID, exe_name));
        // SAFETY: snap 有效, entry 为同一合法结构体。
        ok = unsafe { Process32NextW(snap, &mut entry) };
    }
    Some(all)
}

/// 按需读取单个 Windows 进程的原始命令行（保留原始引号，兼容提权子进程，零 `PROCESS_VM_READ`）。
/// 使用 `PROCESS_QUERY_LIMITED_INFORMATION` + `NtQueryInformationProcess(ProcessCommandLineInformation)`。
#[cfg(windows)]
fn query_windows_cmdline(pid: u32) -> Option<String> {
    use windows_sys::Wdk::System::Threading::{
        NtQueryInformationProcess, ProcessCommandLineInformation,
    };
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, UNICODE_STRING};
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

    const INITIAL_BYTES: usize = 4096;
    const MAX_BYTES: usize = 64 * 1024;

    // SAFETY: 仅申请最小查询权限 PROCESS_QUERY_LIMITED_INFORMATION。
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            // SAFETY: self.0 由 OpenProcess 返回且非空。
            unsafe { CloseHandle(self.0) };
        }
    }
    let _guard = HandleGuard(handle);

    // Vec<u64> 保证 8 字节对齐, 同时满足 UNICODE_STRING 与 UTF-16 缓冲区对齐要求。
    let mut buf: Vec<u64> = vec![0u64; INITIAL_BYTES.div_ceil(8)];
    let mut return_len: u32 = 0;

    // SAFETY: handle 为有效进程句柄, buf 字节长度精确传入。
    let mut status = unsafe {
        NtQueryInformationProcess(
            handle,
            ProcessCommandLineInformation,
            buf.as_mut_ptr().cast(),
            (buf.len() * std::mem::size_of::<u64>()) as u32,
            &mut return_len,
        )
    };

    if status != 0 {
        let needed = return_len as usize;
        let cur_bytes = buf.len() * std::mem::size_of::<u64>();
        if needed > cur_bytes && needed <= MAX_BYTES {
            buf.resize(needed.div_ceil(8), 0);
            return_len = 0;
            // SAFETY: handle 有效, buf 已扩容至 >= needed 字节。
            status = unsafe {
                NtQueryInformationProcess(
                    handle,
                    ProcessCommandLineInformation,
                    buf.as_mut_ptr().cast(),
                    (buf.len() * std::mem::size_of::<u64>()) as u32,
                    &mut return_len,
                )
            };
        }
    }

    if status != 0 {
        return None;
    }

    let total_bytes = buf.len() * std::mem::size_of::<u64>();
    if total_bytes < std::mem::size_of::<UNICODE_STRING>() {
        return None;
    }

    // SAFETY: buf 8 字节对齐且长度 >= size_of::<UNICODE_STRING>(), 已由内核成功写入。
    let us = unsafe { std::ptr::read(buf.as_ptr().cast::<UNICODE_STRING>()) };
    if us.Buffer.is_null() || us.Length == 0 {
        return None;
    }

    let base_addr = buf.as_ptr() as usize;
    let end_addr = base_addr.checked_add(total_bytes)?;
    let str_addr = us.Buffer as usize;
    let byte_len = us.Length as usize;
    if str_addr < base_addr
        || str_addr.checked_add(byte_len).is_none_or(|e| e > end_addr)
        || !us.Buffer.is_aligned()
    {
        return None;
    }

    let units = byte_len / 2;
    if units == 0 {
        return None;
    }
    // SAFETY: 已校验 us.Buffer 非空、2 字节对齐, 且读取区间完全落在 buf 范围内。
    let slice = unsafe { std::slice::from_raw_parts(us.Buffer, units) };
    let decoded = String::from_utf16_lossy(slice);
    let trimmed = decoded.trim_end_matches('\0').trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[cfg(not(any(unix, windows)))]
fn list_all_processes() -> Option<Vec<(u32, u32, String)>> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mentions_binary_matches_real_invocation_not_dotdir() {
        // 真正的 codex 二进制调用 → 命中
        assert!(mentions_binary("/opt/homebrew/bin/codex --json", "codex"));
        assert!(mentions_binary("node codex serve", "codex"));
        assert!(mentions_binary("codex", "codex"));
        // ~/.codex 配置目录路径 → 不命中(否则任何读配置的进程都误判终端为 codex)
        assert!(!mentions_binary(
            "cat /users/example/.codex/sessions/x.jsonl",
            "codex"
        ));
        assert!(!mentions_binary("grep foo ~/.codex/config.toml", "codex"));
        // 粘连词不命中(左右边界均须匹配)
        assert!(!mentions_binary("xcodex", "codex"));
        assert!(!mentions_binary("codexify --help", "codex"));
        assert!(!mentions_binary("/usr/local/bin/claudebot", "claude"));
        assert!(mentions_binary("/usr/local/bin/codex-cli --json", "codex"));
        // 位于 node_modules 或 bin 下的包目录放行; 普通数据/项目父目录不误报
        assert!(mentions_binary("node '/opt/bin/claude/index.js'", "claude"));
        assert!(mentions_binary(
            "node /usr/local/lib/node_modules/@anthropic-ai/claude-code/cli.js",
            "claude"
        ));
        assert!(!mentions_binary(
            "node /users/example/dev/claude-tools/server.js",
            "claude"
        ));
        assert!(!mentions_binary(
            "python3 ~/dev/claude-tools/server.py",
            "claude"
        ));
    }

    #[test]
    fn ordinary_commands_referencing_agent_names_not_misclassified() {
        assert_eq!(
            detect_agent_in_cmdlines(&["vim claude-notes.md".into()]),
            None
        );
        assert_eq!(
            detect_agent_in_cmdlines(&["grep codex README.md".into()]),
            None
        );
        assert_eq!(
            detect_agent_in_cmdlines(&[r#"git commit -m "fix claude""#.into()]),
            None
        );
        assert_eq!(
            detect_agent_in_cmdlines(&["less /tmp/cline/output.log".into()]),
            None
        );
        // Wrapper 进程仍能通过路径识别真实 agent
        assert_eq!(
            detect_agent_in_cmdlines(&[
                "node /usr/local/lib/node_modules/@anthropic-ai/claude-code/cli.js".into()
            ]),
            Some(AgentKind::Claude)
        );
        // argv0 自身包含 agent 二进制名变体仍能识别
        assert_eq!(
            detect_agent_in_cmdlines(&["/opt/homebrew/bin/codex-cli --json".into()]),
            Some(AgentKind::Codex)
        );
    }

    #[test]
    fn classify_exact_names() {
        assert_eq!(classify("claude"), Some(AgentKind::Claude));
        assert_eq!(classify("CLAUDE-CODE"), Some(AgentKind::Claude));
        assert_eq!(classify("codex"), Some(AgentKind::Codex));
        assert_eq!(classify("agy"), Some(AgentKind::Agy));
        assert_eq!(classify("antigravity"), Some(AgentKind::Agy));
        assert_eq!(classify("antigravity-cli"), Some(AgentKind::Agy));
        assert_eq!(classify("grok"), Some(AgentKind::Grok));
        assert_eq!(classify("grok-cli"), Some(AgentKind::Grok));
        assert_eq!(classify("cursor-agent"), Some(AgentKind::Cursor));
        assert_eq!(classify("aider"), Some(AgentKind::Aider));
        assert_eq!(classify("vim"), None);
    }

    #[test]
    fn detect_agy_and_grok_variants_without_false_positives() {
        // agy 直接启动与 wrapper / Windows 形态
        assert_eq!(
            detect_agent_in_cmdlines(&["/Users/demo/.local/bin/agy --effort xhigh".into()]),
            Some(AgentKind::Agy)
        );
        assert_eq!(
            detect_agent_in_cmdlines(&[r"C:\Users\demo\.local\bin\agy.exe --continue".into()]),
            Some(AgentKind::Agy)
        );
        assert_eq!(
            detect_agent_in_cmdlines(&["npx @google/antigravity-cli".into()]),
            Some(AgentKind::Agy)
        );
        // grok 直接启动 + 解析后的 ~/.grok/downloads/agent-host-* 形态(Unix 与 Windows)
        assert_eq!(
            detect_agent_in_cmdlines(&["/Users/demo/.grok/bin/grok -c".into()]),
            Some(AgentKind::Grok)
        );
        assert_eq!(
            detect_agent_in_cmdlines(&[
                "/Users/demo/.grok/downloads/agent-host-2.0.31-macos-aarch64".into()
            ]),
            Some(AgentKind::Grok)
        );
        assert_eq!(
            detect_agent_in_cmdlines(&[
                r"C:\Users\demo\.grok\downloads\agent-host-2.0.31-windows-x86_64.exe".into()
            ]),
            Some(AgentKind::Grok)
        );
        // 普通命令含 agy / grok / .grok 字样不得误判
        assert_eq!(detect_agent_in_cmdlines(&["vim agy-notes.md".into()]), None);
        assert_eq!(
            detect_agent_in_cmdlines(&["cat /Users/demo/.grok/config.toml".into()]),
            None
        );
        assert_eq!(
            detect_agent_in_cmdlines(&["python3 /Users/demo/.grok/custom_tool.py".into()]),
            None
        );
    }

    #[test]
    fn token_to_name_strips_path_and_ext() {
        assert_eq!(
            token_to_name("/usr/local/bin/claude"),
            Some("claude".into())
        );
        assert_eq!(token_to_name("/opt/foo/index.js"), Some("index".into()));
        assert_eq!(token_to_name("--flag"), None);
        assert_eq!(token_to_name(""), None);
        assert_eq!(token_to_name("npx"), Some("npx".into()));
    }

    #[test]
    fn token_to_name_handles_windows_paths() {
        // native 安装:%USERPROFILE%\.local\bin\claude.exe
        assert_eq!(
            token_to_name(r"C:\Users\demo\.local\bin\claude.exe"),
            Some("claude".into())
        );
        // 引号包裹的带空格路径
        assert_eq!(
            token_to_name(r#""C:\Program Files\nodejs\node.exe""#),
            Some("node".into())
        );
        // npm shim
        assert_eq!(
            token_to_name(r"C:\Users\demo\AppData\Roaming\npm\claude.cmd"),
            Some("claude".into())
        );
        // 大写扩展名
        assert_eq!(token_to_name(r"D:\TOOLS\CODEX.EXE"), Some("CODEX".into()));
    }

    #[test]
    fn wrapper_detection() {
        assert!(is_wrapper("node"));
        assert!(is_wrapper("python"));
        assert!(is_wrapper("python3"));
        assert!(is_wrapper("python3.11"));
        assert!(is_wrapper("python3.12"));
        assert!(is_wrapper("python3.13"));
        assert!(is_wrapper("pythonw"));
        assert!(is_wrapper("pythonw3.12"));
        assert!(is_wrapper("pwsh"));
        assert!(is_wrapper("cmd"));
        assert!(!is_wrapper("python-config"));
        assert!(!is_wrapper("claude"));
    }

    #[test]
    fn split_argv0_handles_windows_earliest_ext_and_unix_spaces() {
        // Windows: .cmd 在 .exe 之前, 必须按最早位置拆出 argv0 而非先扫 .exe
        let (a0, rest) = split_argv0(r"C:\My Tools\claude.cmd C:\Program Files\helper.exe --flag");
        assert_eq!(a0, r"C:\My Tools\claude.cmd");
        assert_eq!(rest, r"C:\Program Files\helper.exe --flag");

        // Unix 含空格路径
        let (u0, urest) = split_argv0("/Users/John Doe/.local/bin/claude --model opus");
        assert_eq!(u0, "/Users/John Doe/.local/bin/claude");
        assert_eq!(urest, "--model opus");
        assert_eq!(
            detect_agent_in_cmdlines(&["/Users/John Doe/.local/bin/claude --model opus".into()]),
            Some(AgentKind::Claude)
        );
        // 版本化 Python wrapper + aider
        assert_eq!(
            detect_agent_in_cmdlines(&[
                "/Users/John Doe/.venv/bin/python3.12 /Users/John Doe/.venv/bin/aider".into()
            ]),
            Some(AgentKind::Aider)
        );
        // 无关项目路径下的脚本不误判
        assert_eq!(
            detect_agent_in_cmdlines(&["node /Users/example/dev/claude-tools/server.js".into()]),
            None
        );
        // 普通系统命令带相对路径参数不被误拼进 argv0
        assert_eq!(
            detect_agent_in_cmdlines(&["/usr/bin/vim notes/claude".into()]),
            None
        );
    }

    #[test]
    fn mentions_binary_windows_paths() {
        // npm 全局装的 claude 在 Windows 的真实形态:node + 反斜杠路径
        assert!(mentions_binary(
            r"node c:\users\demo\appdata\roaming\npm\node_modules\@anthropic-ai\claude-code\cli.js",
            "claude"
        ));
        // 引号包裹
        assert!(mentions_binary(r#""c:\tools\codex.exe" --json"#, "codex"));
        // Windows 点目录路径不命中(与 unix ~/.codex 同语义)
        assert!(!mentions_binary(
            r"type c:\users\demo\.codex\config.toml",
            "codex"
        ));
    }

    #[test]
    fn process_table_descendants_follow_ppid_chain() {
        let table = ProcessTable::build(
            vec![
                (100, 1, "zsh".into()),
                (101, 100, "node /usr/local/bin/claude".into()),
                (102, 101, "claude-helper".into()),
                (200, 1, "zsh".into()),
                (201, 200, "vim".into()),
                // ppid 环(防御)
                (300, 301, "a".into()),
                (301, 300, "b".into()),
            ],
            #[cfg(windows)]
            false,
        );
        assert_eq!(table.detect_agent_for_shell(100), Some(AgentKind::Claude));
        assert_eq!(
            table.detect_agent_pid_for_shell(100),
            Some((AgentKind::Claude, 101))
        );
        assert_eq!(table.detect_agent_for_shell(200), None);
        assert_eq!(table.detect_agent_pid_for_shell(200), None);
        assert_eq!(table.detect_agent_for_shell(999), None);
        assert_eq!(table.descendant_commands(300), vec!["b".to_string()]);
    }

    #[test]
    fn detect_agent_in_windows_cmdlines() {
        // native claude.exe
        assert_eq!(
            detect_agent_in_cmdlines(&[r"C:\Users\demo\.local\bin\claude.exe".into()]),
            Some(AgentKind::Claude)
        );
        // unquoted C:\Program Files\nodejs\node.exe + cli.js 长路径
        assert_eq!(
            detect_agent_in_cmdlines(&[
                r"C:\Program Files\nodejs\node.exe C:\Users\demo\AppData\Roaming\npm\node_modules\@anthropic-ai\claude-code\cli.js".into()
            ]),
            Some(AgentKind::Claude)
        );
        // quoted C:\Program Files\nodejs\node.exe + quoted space path
        assert_eq!(
            detect_agent_in_cmdlines(&[
                r#""C:\Program Files\nodejs\node.exe" "C:\Users\John Doe\AppData\Roaming\npm\node_modules\@anthropic-ai\claude-code\cli.js""#.into()
            ]),
            Some(AgentKind::Claude)
        );
        // forward-slash Windows drive paths with spaces
        let (fa0, frest) = split_argv0("C:/Program Files/nodejs/node.exe C:/Users/John Doe/app.js");
        assert_eq!(fa0, "C:/Program Files/nodejs/node.exe");
        assert_eq!(frest, "C:/Users/John Doe/app.js");
        assert_eq!(
            detect_agent_in_cmdlines(&[
                "C:/Users/John Doe/.local/bin/claude.exe --model opus".into()
            ]),
            Some(AgentKind::Claude)
        );
        assert_eq!(
            detect_agent_in_cmdlines(&[
                "C:/Program Files/nodejs/node.exe C:/Users/John Doe/AppData/Roaming/npm/node_modules/@anthropic-ai/claude-code/cli.js".into()
            ]),
            Some(AgentKind::Claude)
        );
        // 非贪婪: 前序 token 已有文件扩展名或遇到引号/新盘符时, 不把后续参数里的 .exe 吞进 argv0
        let (na0, nrest) = split_argv0(r"C:\Users\demo\mytool.py C:\Tools\claude.exe");
        assert_eq!(na0, r"C:\Users\demo\mytool.py");
        assert_eq!(nrest, r"C:\Tools\claude.exe");
        assert_eq!(
            detect_agent_in_cmdlines(&[r"C:\Users\demo\mytool.py C:\Tools\claude.exe".into()]),
            None
        );
        let (qa0, qrest) = split_argv0(r#"C:\Users\demo\viewer "C:\Tools\claude.exe""#);
        assert_eq!(qa0, r"C:\Users\demo\viewer");
        assert_eq!(qrest, r#""C:\Tools\claude.exe""#);
        assert_eq!(
            detect_agent_in_cmdlines(&[r#"C:\Users\demo\viewer "C:\Tools\claude.exe""#.into()]),
            None
        );
        // Windows Python venv: Scripts\aider.exe 与 site-packages\aider\main.py
        assert_eq!(
            detect_agent_in_cmdlines(&[
                r"C:\Users\John Doe\.venv\Scripts\python.exe C:\Users\John Doe\.venv\Scripts\aider.exe".into()
            ]),
            Some(AgentKind::Aider)
        );
        assert_eq!(
            detect_agent_in_cmdlines(&[
                r"C:\Users\John Doe\.venv\Scripts\python.exe C:\Users\John Doe\.venv\Lib\site-packages\aider\main.py".into()
            ]),
            Some(AgentKind::Aider)
        );
        // cmd shim 二跳
        assert_eq!(
            detect_agent_in_cmdlines(&[
                r"cmd /c C:\Users\demo\AppData\Roaming\npm\codex.cmd".into()
            ]),
            Some(AgentKind::Codex)
        );
        // 普通 shell 不误判
        assert_eq!(
            detect_agent_in_cmdlines(&[
                r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe".into()
            ]),
            None
        );
    }
}

#[cfg(test)]
mod ts_mirror_sync_tests {
    use super::*;

    /// AgentKind 全集必须出现在 TS 镜像(ipc-types)里——后端加第 N 个 agent 忘改 TS 时
    /// `TaskDto.agent_kind` 会是 TS 类型里不存在的字符串且编译期零报错,此测试让它在 CI 红掉。
    #[test]
    fn agent_kinds_present_in_ts_mirror() {
        let p = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../../web/packages/ipc-types/src/generated.ts");
        let ts = std::fs::read_to_string(&p)
            .unwrap_or_else(|e| panic!("读 TS 镜像失败 {}: {e}", p.display()));
        for def in &AGENT_DEFS {
            let lit = format!("\"{}\"", def.kind.as_str());
            assert!(
                ts.contains(&lit),
                "AgentKind {lit} 不在 ipc-types/index.ts 的 AgentKind union —— Rust/TS 镜像漂移"
            );
        }
    }
}
