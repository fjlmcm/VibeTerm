//! 跨任务 AI 沟通与工头军团控制面桥接(`vibeterm` 内置 CLI + 本机回环鉴权 RPC)
//!
//! 设计要点:
//! 1. **渐进式全局 Skill 发现**:由 [`crate::skill_sync`] 托管精炼全局 `vibeterm/SKILL.md`(~35 tokens 渐进披露,
//!    绝不污染用户业务 Git 仓库或 shell dotfiles,关闭开关即自动卸载干净);子进程仅注入连接凭据与 `PATH`。
//! 2. **跨任务对等沟通与工头军团编排**:统一承载 `list / whoami / ask / send / read / wait / diff` 对等联调,
//!    以及 `spawn / inbox / report / verify / set-status / cleanup` 工头 → 子 Worker 军团生命周期。
//! 3. **安全护栏**:
//!    - 仅绑定本机 `127.0.0.1:0` 随机端口 + 256-bit 随机 Bearer Token 恒定时间校验(仅本实例衍生的终端子进程可调);
//!    - CLI 客户端强制校验目标地址 `ip().is_loopback()`,杜绝环境变量篡改触发任何外网连接;
//!    - 目标处于黄灯 `WaitingInput` 权限确认框时严禁代敲回车(返回退出码 3 提示人工确认);
//!    - 同一对任务在无人工键入介入下连续自动发送上限 `MAX_AUTONOMOUS_ROUNDS = 8` 轮,防两个 AI 乒乓死循环烧干额度。

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use vibeterm_config::Config;
use vibeterm_core::{TaskRegistry, TerminalRegistry};
use vibeterm_ipc::{TaskDto, TaskId, TaskStatus, TerminalId};
use vibeterm_status::StatusDetector;

/// 同一对任务在无人工键入期间允许的最大连续跨任务自动投递轮数(防死循环护栏)。
pub(crate) const MAX_AUTONOMOUS_ROUNDS: u32 = 8;
/// 超过此静默时长后自动重置跨任务连续计数。
const ROUND_RESET_IDLE: Duration = Duration::from_secs(600);
/// 单行直投的最大字符数;超出或含换行时自动落盘到 `<bridge_dir>/messages/*.md` 并单行引用路径,
/// 避免撑爆目标 TUI 输入框或因内嵌换行提前触发提交。
const INLINE_MSG_MAX_CHARS: usize = 600;
/// 临时跨任务消息文件保留上限(FIFO 淘汰;容纳 100+ 并发军团长消息派发而不提前驱逐未读文件)。
const BRIDGE_MSG_MAX_FILES: usize = 512;
/// 单条 RPC 请求最大字节数(256KB)。
const MAX_REQ_LINE_BYTES: usize = 256 * 1024;
/// 默认 `--wait` 超时时间(秒)。
const DEFAULT_WAIT_TIMEOUT_SECS: u64 = 300;
/// `--wait` 允许的最大超时时间(秒)。
const MAX_WAIT_TIMEOUT_SECS: u64 = 1800;
/// 本机回环 RPC 服务端最大并发连接数(防本机异常脚本洪泛连接耗尽运行时资源)。
const BRIDGE_MAX_CONCURRENT_CONNS: usize = 128;

/// 内部 CLI 包装脚本传入的哨兵参数:确保即使裸敲 `vibeterm` 或拼错子命令也走纯 CLI 模式,
/// 绝不误触发 `tauri_plugin_single_instance` 抢主窗口焦点。
pub(crate) const CLI_SENTINEL_FLAG: &str = "--__vt-cli";

pub(crate) type DetectorMap = Arc<Mutex<HashMap<TerminalId, Arc<Mutex<StatusDetector>>>>>;

// ============================
// config.toml `agent_bridge` 内存缓存
// ============================

type BridgeCfgStamp = Option<(PathBuf, std::time::SystemTime, u64)>;
static BRIDGE_ENABLED_CACHE: Mutex<Option<(BridgeCfgStamp, bool)>> = Mutex::new(None);

pub(crate) fn invalidate_agent_bridge_cache() {
    if let Ok(mut g) = BRIDGE_ENABLED_CACHE.lock() {
        *g = None;
    }
}

pub(crate) fn agent_bridge_enabled() -> bool {
    let stamp: BridgeCfgStamp = vibeterm_config::config_toml_path().ok().and_then(|p| {
        let m = std::fs::metadata(&p).ok()?;
        Some((p, m.modified().ok()?, m.len()))
    });
    let mut g = BRIDGE_ENABLED_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some((cached_stamp, enabled)) = g.as_ref() {
        if *cached_stamp == stamp {
            return *enabled;
        }
    }
    let enabled = Config::load().map(|c| c.agent_bridge).unwrap_or(true);
    *g = Some((stamp, enabled));
    enabled
}

// ============================
// Wire Protocol (Loopback JSON-line)
// ============================

#[derive(Debug, Serialize, Deserialize)]
struct BridgeRequest {
    token: String,
    #[serde(default)]
    caller_task_id: Option<TaskId>,
    #[serde(default)]
    caller_slot_id: Option<u32>,
    op: BridgeOp,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum BridgeOp {
    List,
    Whoami,
    Read {
        target: String,
        #[serde(default = "default_read_lines")]
        lines: usize,
        #[serde(default)]
        raw: bool,
    },
    Diff {
        target: String,
        #[serde(default = "default_diff_source")]
        source: String,
        #[serde(default)]
        base: Option<String>,
    },
    Send {
        target: String,
        message: String,
        #[serde(default)]
        wait: bool,
        #[serde(default = "default_true")]
        submit: bool,
        #[serde(default = "default_wait_timeout")]
        timeout_secs: u64,
    },
    Wait {
        target: String,
        #[serde(default = "default_wait_timeout")]
        timeout_secs: u64,
    },
    Spawn {
        name: String,
        prompt: String,
        #[serde(default)]
        agent: Option<String>,
        #[serde(default)]
        worktree: Option<Option<String>>,
        #[serde(default)]
        no_worktree: bool,
        #[serde(default)]
        base_ref: Option<String>,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        verify_cmd: Option<String>,
        #[serde(default = "default_max_verify_retries")]
        max_retries: u32,
    },
    Inbox {
        #[serde(default)]
        all: bool,
        #[serde(default)]
        peek: bool,
        #[serde(default)]
        ack_id: Option<u64>,
        #[serde(default)]
        ack_all: bool,
    },
    Report {
        #[serde(default)]
        target: Option<String>,
        message: String,
        #[serde(default)]
        status_pill: Option<String>,
    },
    Verify {
        #[serde(default)]
        target: Option<String>,
        command: String,
        #[serde(default = "default_verify_timeout")]
        timeout_secs: u64,
    },
    SetStatus {
        #[serde(default)]
        pill: Option<String>,
    },
    Cleanup {
        #[serde(default)]
        target: Option<String>,
        #[serde(default)]
        done_only: bool,
        #[serde(default)]
        delete_branch: bool,
        #[serde(default)]
        force: bool,
    },
}

fn default_read_lines() -> usize {
    80
}
fn default_diff_source() -> String {
    "unstaged".into()
}
fn default_true() -> bool {
    true
}
fn default_wait_timeout() -> u64 {
    DEFAULT_WAIT_TIMEOUT_SECS
}
fn default_verify_timeout() -> u64 {
    crate::fleet::DEFAULT_VERIFY_TIMEOUT_SECS
}
fn default_max_verify_retries() -> u32 {
    crate::fleet::DEFAULT_MAX_VERIFY_RETRIES
}
fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BridgeTaskInfo {
    pub id: TaskId,
    pub name: String,
    pub is_self: bool,
    pub status: TaskStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_task_id: Option<TaskId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_pill: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_phase: Option<crate::fleet::WorkerPhase>,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub unread_inbox: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BridgeReadPayload {
    task: BridgeTaskInfo,
    source: String,
    content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BridgeDiffPayload {
    task: BridgeTaskInfo,
    diff_source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    base: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_dirty: Option<bool>,
    #[serde(default)]
    staged: u32,
    #[serde(default)]
    unstaged: u32,
    #[serde(default)]
    untracked: u32,
    truncated: bool,
    diff: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BridgeSendPayload {
    target: BridgeTaskInfo,
    delivered: bool,
    submitted: bool,
    queued_while_busy: bool,
    marker: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    message_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct BridgeResponse {
    ok: bool,
    #[serde(default)]
    exit_code: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<serde_json::Value>,
}

impl BridgeResponse {
    fn ok<T: Serialize>(data: T) -> Self {
        Self {
            ok: true,
            exit_code: 0,
            error: None,
            data: serde_json::to_value(data).ok(),
        }
    }

    fn err(code: i32, msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            exit_code: if code == 0 { 1 } else { code },
            error: Some(msg.into()),
            data: None,
        }
    }
}

// ============================
// Bridge Server State & Lifecycle
// ============================

pub(crate) type PtySpawnFn =
    Arc<dyn Fn(TaskId, Option<String>) -> Result<TerminalId, String> + Send + Sync>;

pub(crate) struct BridgeHandle {
    addr: SocketAddr,
    master_key: [u8; 32],
    bin_dir: Option<PathBuf>,
    pair_rounds: Mutex<HashMap<(TaskId, TaskId), (u32, Instant)>>,
    /// 单目标终端异步发送互斥锁:防止多个任务并发向同一目标终端注入消息时发生 PTY 字节流与 `\r` 穿插。
    send_locks: Mutex<HashMap<TerminalId, Arc<tokio::sync::Mutex<()>>>>,
    /// 每个终端最近输入时刻与是否存在未提交草稿 `(last_input_at, has_unsubmitted_user_text)`:
    /// 防止空闲工头唤醒提示打断用户正在输入的未提交文本或紧随回车后的 3s 轮询窗口。
    terminal_input_state: Mutex<HashMap<TerminalId, (Instant, bool)>>,
    msg_seq: AtomicU64,
    /// 工头军团编排状态机(并发池队列、外部 Worktree 仓库锁、`--verify` 门禁、结构化持久化 `Inbox`)。
    pub(crate) fleet: crate::fleet::FleetState,
}

pub(crate) struct BridgeContext {
    pub terminals: Arc<TerminalRegistry>,
    pub tasks: Arc<TaskRegistry>,
    pub status_detectors: DetectorMap,
    pub bridge: Arc<BridgeHandle>,
    pub app_handle: Option<tauri::AppHandle>,
    pub on_tasks_dirty: Option<Arc<dyn Fn() + Send + Sync>>,
    pub spawn_task_pty: Option<PtySpawnFn>,
}

fn generate_random_key_bytes() -> [u8; 32] {
    let mut raw = [0u8; 32];
    if getrandom::getrandom(&mut raw).is_err() {
        let mut hasher = blake3::Hasher::new();
        hasher.update(&std::process::id().to_le_bytes());
        if let Ok(d) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            hasher.update(&d.as_nanos().to_le_bytes());
        }
        let addr = &raw as *const _ as usize;
        hasher.update(&addr.to_le_bytes());
        raw.copy_from_slice(hasher.finalize().as_bytes());
    }
    raw
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn posix_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// 生成内置 `vibeterm` CLI 包装脚本目录(`<bridge_runtime_dir>/bin`),指向当前可执行文件 `--__vt-cli`。
pub(crate) fn ensure_bridge_cli_wrappers_for(exe_path: &Path) -> Option<PathBuf> {
    let bin_dir = vibeterm_config::bridge_runtime_dir().ok()?.join("bin");
    std::fs::create_dir_all(&bin_dir).ok()?;
    let exe_clean = vibeterm_config::strip_verbatim_drive(&exe_path.to_string_lossy());

    // POSIX sh 包装脚本(macOS / Linux / Windows Git Bash 均可用)
    let sh_path = bin_dir.join("vibeterm");
    let sh_content = format!(
        "#!/bin/sh\nexec {} {} \"$@\"\n",
        posix_single_quote(&exe_clean),
        CLI_SENTINEL_FLAG
    );
    if std::fs::read(&sh_path).ok().as_deref() != Some(sh_content.as_bytes()) {
        vibeterm_config::atomic_write(&sh_path, sh_content.as_bytes()).ok()?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&sh_path, std::fs::Permissions::from_mode(0o755));
    }

    #[cfg(windows)]
    {
        let cmd_path = bin_dir.join("vibeterm.cmd");
        let cmd_escaped = exe_clean.replace('"', "");
        let cmd_content = format!(
            "@echo off\r\n\"{cmd_escaped}\" {CLI_SENTINEL_FLAG} %*\r\nexit /b %ERRORLEVEL%\r\n"
        );
        if std::fs::read(&cmd_path).ok().as_deref() != Some(cmd_content.as_bytes()) {
            vibeterm_config::atomic_write(&cmd_path, cmd_content.as_bytes()).ok()?;
        }
    }

    Some(bin_dir)
}

impl BridgeHandle {
    /// 同步绑定本机 `127.0.0.1:0` 随机高端口并初始化 CLI 包装脚本。
    /// 返回 `(Arc<BridgeHandle>, std::net::TcpListener)`;随后在异步运行时内调 [`start_bridge_server`]。
    pub(crate) fn bind_local() -> std::io::Result<(Arc<Self>, std::net::TcpListener)> {
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        std_listener.set_nonblocking(true)?;
        let addr = std_listener.local_addr()?;
        let master_key = generate_random_key_bytes();
        let bin_dir = std::env::current_exe()
            .ok()
            .and_then(|exe| ensure_bridge_cli_wrappers_for(&exe));
        let handle = Arc::new(Self {
            addr,
            master_key,
            bin_dir,
            pair_rounds: Mutex::new(HashMap::new()),
            send_locks: Mutex::new(HashMap::new()),
            terminal_input_state: Mutex::new(HashMap::new()),
            msg_seq: AtomicU64::new(1),
            fleet: crate::fleet::FleetState::new(),
        });
        Ok((handle, std_listener))
    }

    pub(crate) fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// 签发绑定调用方 `(task_id, slot_id)` 作用域的不可伪造令牌(`vt1.<tid>.<sid>.<blake3_keyed_hex>`)。
    /// 服务端鉴权后仅从令牌提取调用方身份,彻底杜绝子 Worker 篡改 `VIBETERM_TASK_ID` 冒充父工头越权。
    pub(crate) fn token_for_scope(&self, task_id: Option<TaskId>, slot_id: Option<u32>) -> String {
        let t_part = task_id
            .map(|t| t.to_string())
            .unwrap_or_else(|| "none".into());
        let s_part = slot_id
            .map(|s| s.to_string())
            .unwrap_or_else(|| "none".into());
        let payload = format!("vibeterm-bridge-v1:{t_part}:{s_part}");
        let mac = blake3::keyed_hash(&self.master_key, payload.as_bytes()).to_hex();
        format!("vt1.{t_part}.{s_part}.{mac}")
    }

    /// 恒定时间校验作用域令牌并返回已认证的 `(caller_task_id, caller_slot_id)`。
    pub(crate) fn verify_scoped_token(&self, token: &str) -> Option<(Option<TaskId>, Option<u32>)> {
        let mut it = token.split('.');
        let ver = it.next()?;
        let t_part = it.next()?;
        let s_part = it.next()?;
        let mac = it.next()?;
        if ver != "vt1" || it.next().is_some() {
            return None;
        }
        let task_id = if t_part == "none" {
            None
        } else {
            Some(t_part.parse::<TaskId>().ok()?)
        };
        let slot_id = if s_part == "none" {
            None
        } else {
            Some(s_part.parse::<u32>().ok()?)
        };
        let payload = format!("vibeterm-bridge-v1:{t_part}:{s_part}");
        let expected = blake3::keyed_hash(&self.master_key, payload.as_bytes()).to_hex();
        if !constant_time_eq(mac, expected.as_str()) {
            return None;
        }
        Some((task_id, slot_id))
    }

    pub(crate) fn bin_dir(&self) -> Option<&Path> {
        self.bin_dir.as_deref()
    }

    /// 记录人工在终端的键入:重置跨任务连续轮数,并更新未提交草稿标记。
    pub(crate) fn record_user_input(&self, tasks: &TaskRegistry, term_id: TerminalId, data: &[u8]) {
        self.reset_rounds_for_terminal(tasks, term_id);
        let finishes_or_clears = data
            .iter()
            .any(|&b| matches!(b, b'\r' | b'\n' | 0x03 | 0x15));
        let mut map = self
            .terminal_input_state
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if map.len() > 256 {
            let now = Instant::now();
            map.retain(|_, (t, _)| now.duration_since(*t) < Duration::from_secs(600));
        }
        map.insert(term_id, (Instant::now(), !finishes_or_clears));
    }

    /// 记录宿主桥接向目标终端的注入时刻,防止紧随其后的巡检在 3s 窗口内重复唤醒。
    pub(crate) fn record_bridge_input(&self, term_id: TerminalId, submitted: bool) {
        let mut map = self
            .terminal_input_state
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        map.insert(term_id, (Instant::now(), !submitted));
    }

    /// 判断终端是否已安静且不存在人工未提交草稿(供工头空闲唤醒使用)。
    pub(crate) fn terminal_quiet_for_nudge(
        &self,
        term_id: TerminalId,
        min_quiet: Duration,
    ) -> bool {
        let map = self
            .terminal_input_state
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let Some(&(last_at, has_unsubmitted)) = map.get(&term_id) else {
            return true;
        };
        let elapsed = last_at.elapsed();
        if elapsed < min_quiet {
            return false;
        }
        if has_unsubmitted && elapsed < Duration::from_secs(120) {
            return false;
        }
        true
    }

    /// 获取特定目标终端的异步发送锁(保证 `[text_payload -> submit_delay -> \r]` 原子串行化)。
    pub(crate) fn terminal_send_lock(&self, term_id: TerminalId) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.send_locks.lock().unwrap_or_else(|p| p.into_inner());
        if map.len() > 256 {
            map.retain(|_, arc| Arc::strong_count(arc) > 1);
        }
        map.entry(term_id)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// 人工在终端键入时重置与该任务相关的所有跨任务连续对话轮次计数。
    pub(crate) fn reset_rounds_for_terminal(&self, tasks: &TaskRegistry, term_id: TerminalId) {
        let Ok(Some(task_id)) = tasks.task_for_terminal(term_id) else {
            return;
        };
        if let Ok(mut map) = self.pair_rounds.lock() {
            map.retain(|&(a, b), _| a != task_id && b != task_id);
        }
    }

    fn check_and_bump_round(&self, caller: Option<TaskId>, target: TaskId) -> Result<(), String> {
        let a = caller.unwrap_or(0);
        let key = if a <= target {
            (a, target)
        } else {
            (target, a)
        };
        let mut map = self.pair_rounds.lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        let entry = map.entry(key).or_insert((0, now));
        if now.duration_since(entry.1) > ROUND_RESET_IDLE {
            entry.0 = 0;
        }
        if entry.0 >= MAX_AUTONOMOUS_ROUNDS {
            return Err(format!(
                "Autonomous cross-task communication limit ({MAX_AUTONOMOUS_ROUNDS} rounds without human keyboard input) reached. Ask the user before sending more cross-task messages."
            ));
        }
        entry.0 += 1;
        entry.1 = now;
        Ok(())
    }

    pub(crate) fn next_marker(&self) -> String {
        let seq = self.msg_seq.fetch_add(1, Ordering::Relaxed);
        let millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let mixed = (millis & 0xffff).wrapping_mul(65537) ^ seq;
        format!("vt#{:06x}", mixed & 0xff_ffff)
    }
}

pub(crate) fn start_bridge_server(
    std_listener: std::net::TcpListener,
    ctx: Arc<BridgeContext>,
) -> std::io::Result<tokio::task::JoinHandle<()>> {
    let listener = tokio::net::TcpListener::from_std(std_listener)?;
    let conn_sem = Arc::new(tokio::sync::Semaphore::new(BRIDGE_MAX_CONCURRENT_CONNS));
    Ok(tokio::spawn(async move {
        loop {
            let Ok((stream, peer)) = listener.accept().await else {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            };
            if !peer.ip().is_loopback() {
                continue;
            }
            let Ok(permit) = conn_sem.clone().try_acquire_owned() else {
                drop(stream);
                continue;
            };
            let ctx_clone = ctx.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let _ = handle_connection(stream, ctx_clone).await;
            });
        }
    }))
}

async fn handle_connection(
    stream: tokio::net::TcpStream,
    ctx: Arc<BridgeContext>,
) -> std::io::Result<()> {
    let (rd, mut wr) = stream.into_split();
    let mut reader = tokio::io::BufReader::new(rd);
    let mut raw_line = Vec::with_capacity(1024);

    let read_res = tokio::time::timeout(Duration::from_secs(5), async {
        let mut total = 0usize;
        loop {
            let buf = reader.fill_buf().await?;
            if buf.is_empty() {
                break;
            }
            if let Some(nl) = buf.iter().position(|&b| b == b'\n') {
                let take = nl + 1;
                if total + take > MAX_REQ_LINE_BYTES {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "request too large",
                    ));
                }
                raw_line.extend_from_slice(&buf[..take]);
                reader.consume(take);
                break;
            }
            let len = buf.len();
            if total + len > MAX_REQ_LINE_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "request too large",
                ));
            }
            raw_line.extend_from_slice(buf);
            total += len;
            reader.consume(len);
        }
        Ok::<(), std::io::Error>(())
    })
    .await;

    let resp = match read_res {
        Err(_) => BridgeResponse::err(1, "bridge request read timed out"),
        Ok(Err(e)) => BridgeResponse::err(1, format!("bridge read error: {e}")),
        Ok(Ok(())) if raw_line.is_empty() => return Ok(()),
        Ok(Ok(())) => match serde_json::from_slice::<BridgeRequest>(&raw_line) {
            Err(e) => BridgeResponse::err(2, format!("invalid bridge request JSON: {e}")),
            Ok(req) => dispatch_request(req, &ctx).await,
        },
    };

    if let Ok(mut out) = serde_json::to_vec(&resp) {
        out.push(b'\n');
        let _ = wr.write_all(&out).await;
        let _ = wr.flush().await;
    }
    Ok(())
}

// ============================
// Server Request Dispatch
// ============================

async fn dispatch_request(req: BridgeRequest, ctx: &Arc<BridgeContext>) -> BridgeResponse {
    let Some((scoped_task_id, scoped_slot_id)) = ctx.bridge.verify_scoped_token(&req.token) else {
        return BridgeResponse::err(1, "unauthorized: invalid VibeTerm bridge token");
    };
    if !agent_bridge_enabled() {
        return BridgeResponse::err(
            1,
            "Cross-Task AI Bridge is currently disabled in VibeTerm Settings → Terminal.",
        );
    }

    // 仅从服务端已鉴权的 scoped token 解析调用方身份,忽略客户端自报的 caller_task_id / caller_slot_id。
    let _ = (req.caller_task_id, req.caller_slot_id);
    let caller_task_id = resolve_caller_task_id(ctx, scoped_task_id, scoped_slot_id);

    match req.op {
        BridgeOp::List => {
            let infos = collect_task_infos(ctx, caller_task_id).await;
            BridgeResponse::ok(infos)
        }
        BridgeOp::Whoami => {
            let infos = collect_task_infos(ctx, caller_task_id).await;
            match caller_task_id.and_then(|cid| infos.into_iter().find(|t| t.id == cid)) {
                Some(me) => BridgeResponse::ok(me),
                None => BridgeResponse::err(
                    1,
                    "caller task could not be resolved (VIBETERM_TASK_ID missing or closed)",
                ),
            }
        }
        BridgeOp::Read { target, lines, raw } => {
            match handle_read(ctx, caller_task_id, &target, lines, raw).await {
                Ok(payload) => BridgeResponse::ok(payload),
                Err((code, msg)) => BridgeResponse::err(code, msg),
            }
        }
        BridgeOp::Diff {
            target,
            source,
            base,
        } => match handle_diff(ctx, caller_task_id, &target, &source, base).await {
            Ok(payload) => BridgeResponse::ok(payload),
            Err((code, msg)) => BridgeResponse::err(code, msg),
        },
        BridgeOp::Send {
            target,
            message,
            wait,
            submit,
            timeout_secs,
        } => {
            match handle_send(
                ctx,
                caller_task_id,
                &target,
                &message,
                wait,
                submit,
                timeout_secs,
            )
            .await
            {
                Ok(payload) => BridgeResponse::ok(payload),
                Err((code, msg)) => BridgeResponse::err(code, msg),
            }
        }
        BridgeOp::Wait {
            target,
            timeout_secs,
        } => match handle_wait(ctx, caller_task_id, &target, timeout_secs).await {
            Ok(payload) => BridgeResponse::ok(payload),
            Err((code, msg)) => BridgeResponse::err(code, msg),
        },
        BridgeOp::Spawn {
            name,
            prompt,
            agent,
            worktree,
            no_worktree,
            base_ref,
            cwd,
            verify_cmd,
            max_retries,
        } => {
            let spec = crate::fleet::SpawnSpec {
                name,
                prompt,
                agent,
                worktree,
                no_worktree,
                base_ref,
                cwd,
                verify_cmd,
                max_retries,
            };
            match crate::fleet::handle_spawn(ctx, caller_task_id, scoped_slot_id, spec).await {
                Ok(payload) => BridgeResponse::ok(payload),
                Err((code, msg)) => BridgeResponse::err(code, msg),
            }
        }
        BridgeOp::Inbox {
            all,
            peek,
            ack_id,
            ack_all,
        } => {
            match crate::fleet::handle_inbox(ctx, caller_task_id, all, peek, ack_id, ack_all).await
            {
                Ok(payload) => BridgeResponse::ok(payload),
                Err((code, msg)) => BridgeResponse::err(code, msg),
            }
        }
        BridgeOp::Report {
            target,
            message,
            status_pill,
        } => {
            match crate::fleet::handle_report(
                ctx,
                caller_task_id,
                target.as_deref(),
                &message,
                status_pill.as_deref(),
            )
            .await
            {
                Ok(payload) => BridgeResponse::ok(payload),
                Err((code, msg)) => BridgeResponse::err(code, msg),
            }
        }
        BridgeOp::Verify {
            target,
            command,
            timeout_secs,
        } => {
            match crate::fleet::handle_verify(
                ctx,
                caller_task_id,
                target.as_deref(),
                &command,
                timeout_secs,
            )
            .await
            {
                Ok(payload) => BridgeResponse {
                    ok: true,
                    exit_code: if payload.passed { 0 } else { 4 },
                    error: None,
                    data: serde_json::to_value(payload).ok(),
                },
                Err((code, msg)) => BridgeResponse::err(code, msg),
            }
        }
        BridgeOp::SetStatus { pill } => {
            match crate::fleet::handle_set_status(ctx, caller_task_id, pill) {
                Ok(payload) => BridgeResponse::ok(payload),
                Err((code, msg)) => BridgeResponse::err(code, msg),
            }
        }
        BridgeOp::Cleanup {
            target,
            done_only,
            delete_branch,
            force,
        } => {
            match crate::fleet::handle_cleanup(
                ctx,
                caller_task_id,
                target.as_deref(),
                done_only,
                delete_branch,
                force,
            )
            .await
            {
                Ok(payload) => BridgeResponse::ok(payload),
                Err((code, msg)) => BridgeResponse::err(code, msg),
            }
        }
    }
}

fn resolve_caller_task_id(
    ctx: &BridgeContext,
    caller_task_id: Option<TaskId>,
    caller_slot_id: Option<u32>,
) -> Option<TaskId> {
    if let (Some(tid), Some(slot)) = (caller_task_id, caller_slot_id) {
        if let Ok(Some(term_id)) = ctx.tasks.terminal_for_slot(tid, slot) {
            if let Ok(Some(actual_task)) = ctx.tasks.task_for_terminal(term_id) {
                return Some(actual_task);
            }
        }
    }
    caller_task_id.filter(|&id| ctx.tasks.task_dto(id).ok().flatten().is_some())
}

/// 选择任务内的主交互终端:优先挑选已识别出 AI Agent 的分屏终端,否则回退 `terminal_ids[0]`。
pub(crate) fn pick_target_terminal(
    ctx: &BridgeContext,
    dto: &TaskDto,
    procs_fallback: Option<&vibeterm_status::ProcessTable>,
) -> Option<(TerminalId, Option<String>)> {
    if dto.terminal_ids.is_empty() {
        return None;
    }
    for &tid in &dto.terminal_ids {
        if let Ok(Some(kind)) = ctx.tasks.agent_kind_of_terminal(dto.id, tid) {
            return Some((tid, Some(kind)));
        }
    }
    if let Some(procs) = procs_fallback {
        for &tid in &dto.terminal_ids {
            if let Some(kind) = ctx
                .terminals
                .pid_of(tid)
                .and_then(|pid| procs.detect_agent_pid_for_shell(pid))
                .map(|(k, _)| k.as_str().to_string())
            {
                let _ = ctx.tasks.set_agent_kind(dto.id, tid, Some(kind.clone()));
                return Some((tid, Some(kind)));
            }
        }
    }
    Some((dto.terminal_ids[0], dto.agent_kind.clone()))
}

pub(crate) fn live_cwd_for_task(
    ctx: &BridgeContext,
    dto: &TaskDto,
    primary_tid: Option<TerminalId>,
) -> Option<String> {
    primary_tid
        .and_then(|tid| {
            crate::terminal_cwd_for_parts(&ctx.terminals, &ctx.tasks, &ctx.status_detectors, tid)
        })
        .or_else(|| dto.cwd.clone())
}

/// 短锁推进 `StatusDetector::tick()` 并在释放锁后把状态边沿同步写回 `TaskRegistry`。
/// 杜绝直接丢弃 `tick()` 返回值导致 Running->Idle 跃迁丢失或持锁重入回调。
pub(crate) fn tick_and_sync_detector(
    ctx: &BridgeContext,
    tid: TerminalId,
    fallback: TaskStatus,
) -> (TaskStatus, bool, u128) {
    let det = ctx
        .status_detectors
        .lock()
        .ok()
        .and_then(|m| m.get(&tid).cloned());
    let Some(d) = det else {
        return (fallback, false, 0);
    };
    let (ticked, cur, by_osc, ep, since_ms) = match d.lock() {
        Ok(mut g) => {
            let t = g.tick();
            (
                t,
                g.current(),
                g.idle_by_osc(),
                g.epoch(),
                g.since_last_chunk_ms(),
            )
        }
        Err(_) => return (fallback, false, 0),
    };
    if let Some(new_s) = ticked {
        if ctx
            .tasks
            .update_terminal_status_with_epoch(tid, new_s, by_osc, ep)
            .ok()
            .flatten()
            .is_some()
        {
            if let Some(cb) = &ctx.on_tasks_dirty {
                cb();
            }
        }
    }
    (cur, by_osc, since_ms)
}

pub(crate) fn live_terminal_status(
    ctx: &BridgeContext,
    tid: TerminalId,
    fallback: TaskStatus,
) -> TaskStatus {
    tick_and_sync_detector(ctx, tid, fallback).0
}

/// 纯 Rust 零子进程读取 `dir` 所属 Git 工作树的当前分支名(支持常规 `.git/HEAD` 与 linked worktree `.git` gitdir 文件)。
/// 消除 `collect_task_infos` 在 100 并发任务下每次 CLI 请求串行拉起 100 次 `git status` 子进程的秒级延迟。
pub(crate) fn read_git_head_branch_fast(dir: &Path) -> Option<String> {
    for anc in dir.ancestors().take(12) {
        let dot_git = anc.join(".git");
        let Ok(meta) = std::fs::symlink_metadata(&dot_git) else {
            continue;
        };
        let head_path = if meta.file_type().is_dir() {
            dot_git.join("HEAD")
        } else if meta.file_type().is_file() && meta.len() <= 2048 {
            let raw = std::fs::read_to_string(&dot_git).ok()?;
            let gitdir_str = raw
                .lines()
                .find_map(|l| l.trim().strip_prefix("gitdir:"))?
                .trim();
            let gitdir_path = Path::new(gitdir_str);
            let resolved = if gitdir_path.is_absolute() {
                gitdir_path.to_path_buf()
            } else {
                anc.join(gitdir_path)
            };
            resolved.join("HEAD")
        } else {
            return None;
        };
        let Ok(hmeta) = std::fs::symlink_metadata(&head_path) else {
            return None;
        };
        if !hmeta.file_type().is_file() || hmeta.len() > 1024 {
            return None;
        }
        let head_raw = std::fs::read_to_string(&head_path).ok()?;
        let first = head_raw.lines().next()?.trim();
        return first
            .strip_prefix("ref: refs/heads/")
            .map(|b| b.trim().to_string())
            .filter(|b| !b.is_empty());
    }
    None
}

pub(crate) async fn collect_task_infos(
    ctx: &BridgeContext,
    caller_task_id: Option<TaskId>,
) -> Vec<BridgeTaskInfo> {
    let ctx_clone = BridgeContext {
        terminals: ctx.terminals.clone(),
        tasks: ctx.tasks.clone(),
        status_detectors: ctx.status_detectors.clone(),
        bridge: ctx.bridge.clone(),
        app_handle: None,
        on_tasks_dirty: None,
        spawn_task_pty: None,
    };
    tokio::task::spawn_blocking(move || {
        let Ok(list) = ctx_clone.tasks.list() else {
            return Vec::new();
        };
        let need_proc_scan = list
            .iter()
            .any(|d| d.agent_kind.is_none() && !d.terminal_ids.is_empty());
        let procs = if need_proc_scan {
            Some(vibeterm_status::ProcessTable::snapshot())
        } else {
            None
        };

        let mut out = Vec::with_capacity(list.len());
        for dto in list {
            let picked = pick_target_terminal(&ctx_clone, &dto, procs.as_ref());
            let primary_tid = picked.as_ref().map(|(tid, _)| *tid);
            let agent = picked.and_then(|(_, k)| k);
            let cwd = live_cwd_for_task(&ctx_clone, &dto, primary_tid);
            let branch = dto
                .worktree
                .as_ref()
                .and_then(|w| w.branch.clone())
                .or_else(|| {
                    cwd.as_deref()
                        .and_then(crate::safe_cwd)
                        .and_then(|p| read_git_head_branch_fast(&p))
                });
            let status = match primary_tid {
                Some(tid) => {
                    let term_st = live_terminal_status(&ctx_clone, tid, dto.status);
                    if term_st == TaskStatus::WaitingInput || dto.status == TaskStatus::WaitingInput
                    {
                        TaskStatus::WaitingInput
                    } else if term_st == TaskStatus::Running || dto.status == TaskStatus::Running {
                        TaskStatus::Running
                    } else {
                        dto.status
                    }
                }
                None => dto.status,
            };
            let last_output = if dto.terminal_ids.is_empty() {
                None
            } else {
                ctx_clone.terminals.most_recent_tail(&dto.terminal_ids)
            };
            let worker_phase = ctx_clone.bridge.fleet.worker_phase(dto.id);
            let unread_inbox = ctx_clone.bridge.fleet.unread_inbox_count(dto.id);
            out.push(BridgeTaskInfo {
                id: dto.id,
                name: dto.name,
                is_self: caller_task_id == Some(dto.id),
                status,
                agent,
                cwd,
                branch,
                last_output,
                parent_task_id: dto.parent_task_id,
                status_pill: dto.status_pill,
                verify_status: dto.verify_status,
                worker_phase,
                unread_inbox,
            });
        }
        out
    })
    .await
    .unwrap_or_default()
}

/// 按任务标题 / `#id` / 唯一标题子串 / CWD 目录名解析目标任务。
/// 支持纯函数单测(`resolve_target_from_list`)。
pub(crate) fn resolve_target_from_list(
    tasks: &[BridgeTaskInfo],
    query_raw: &str,
    caller_task_id: Option<TaskId>,
) -> Result<BridgeTaskInfo, String> {
    let q = query_raw.trim();
    if q.is_empty() {
        return Err("target task name or ID cannot be empty".into());
    }
    if tasks.is_empty() {
        return Err("no active tasks in VibeTerm".into());
    }

    let available_summary = || -> String {
        tasks
            .iter()
            .map(|t| {
                let self_tag = if t.is_self { " (self)" } else { "" };
                let cwd = t.cwd.as_deref().unwrap_or("-");
                format!("[#{}] \"{}\" ({}){}", t.id, t.name, cwd, self_tag)
            })
            .collect::<Vec<_>>()
            .join(", ")
    };

    // 1) 显式 `#<id>` 或 `task:<id>` 语法
    let explicit_id = q
        .strip_prefix('#')
        .or_else(|| q.strip_prefix("task:"))
        .and_then(|s| s.trim().parse::<TaskId>().ok());
    if let Some(id) = explicit_id {
        if let Some(found) = tasks.iter().find(|t| t.id == id) {
            return Ok(found.clone());
        }
        return Err(format!(
            "task #{id} not found. Available tasks: {}",
            available_summary()
        ));
    }

    let q_lower = q.to_lowercase();
    let others: Vec<&BridgeTaskInfo> = tasks
        .iter()
        .filter(|t| Some(t.id) != caller_task_id)
        .collect();

    // 2) 非自身任务的标题精确匹配(大小写不敏感)
    let exact_others: Vec<&BridgeTaskInfo> = others
        .iter()
        .copied()
        .filter(|t| t.name.trim().to_lowercase() == q_lower)
        .collect();
    if exact_others.len() == 1 {
        return Ok(exact_others[0].clone());
    }
    if exact_others.len() > 1 {
        let matches_str = exact_others
            .iter()
            .map(|t| {
                format!(
                    "#{} \"{}\" ({})",
                    t.id,
                    t.name,
                    t.cwd.as_deref().unwrap_or("-")
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "multiple tasks share title \"{q}\": {matches_str}. Specify by #<id>."
        ));
    }

    // 3) 纯数字 ID 匹配(当没有非自身任务以此数字为标题时)
    if let Ok(id) = q.parse::<TaskId>() {
        if let Some(found) = tasks.iter().find(|t| t.id == id) {
            return Ok(found.clone());
        }
    }

    // 若精确匹配到了自身任务名,也返回(由 send/ask 层单独提示不可向自身发消息,但 read/diff 允许自查)
    if let Some(self_exact) = tasks
        .iter()
        .find(|t| t.name.trim().to_lowercase() == q_lower)
    {
        return Ok(self_exact.clone());
    }

    // 4) 非自身任务的标题子串唯一匹配
    let sub_others: Vec<&BridgeTaskInfo> = others
        .iter()
        .copied()
        .filter(|t| t.name.to_lowercase().contains(&q_lower))
        .collect();
    if sub_others.len() == 1 {
        return Ok(sub_others[0].clone());
    }
    if sub_others.len() > 1 {
        let matches_str = sub_others
            .iter()
            .map(|t| {
                format!(
                    "#{} \"{}\" ({})",
                    t.id,
                    t.name,
                    t.cwd.as_deref().unwrap_or("-")
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "ambiguous task query \"{q}\" matches multiple tasks: {matches_str}. Specify exact title or #<id>."
        ));
    }

    // 5) 非自身任务的 CWD 末尾目录名匹配(如用户说「去和 mall-api 仓库沟通」)
    let cwd_others: Vec<&BridgeTaskInfo> = others
        .iter()
        .copied()
        .filter(|t| {
            t.cwd
                .as_deref()
                .and_then(|p| p.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next())
                .is_some_and(|base| base.to_lowercase() == q_lower)
        })
        .collect();
    if cwd_others.len() == 1 {
        return Ok(cwd_others[0].clone());
    }

    Err(format!(
        "no task matching \"{q}\". Available tasks: {}",
        available_summary()
    ))
}

pub(crate) fn clean_terminal_lines(
    raw_bytes: &[u8],
    max_lines: usize,
    skip_marker: Option<&str>,
) -> String {
    let stripped = vibeterm_status::strip_ansi_bytes(raw_bytes);
    let text = String::from_utf8_lossy(&stripped);
    // 处理回车覆写行(`\r` 不带 `\n` 的进度条/重绘只保留每行最后一次 `\r` 之后的片段)
    let mut lines: Vec<String> = Vec::new();
    let mut skipped_echo = false;
    for raw_line in text.split('\n') {
        let after_cr = raw_line
            .rsplit('\r')
            .find(|seg| !seg.trim().is_empty())
            .unwrap_or("");
        let cleaned: String = after_cr
            .chars()
            .filter(|&c| c == '\t' || c >= ' ')
            .collect();
        let trimmed = cleaned.trim_end();
        if trimmed.is_empty() {
            continue;
        }
        if !skipped_echo {
            if let Some(m) = skip_marker {
                // 仅剔除首条终端输入栏对注入请求的回显行(行首仅允许空白或 `> `/`❯ `/`% `/`$ ` 等非字母数字提示符),
                // 绝不误删回复正文中引用 marker 或回显内容的有效输出行。
                if !m.is_empty() && trimmed.contains(m) {
                    if let Some(idx) = trimmed.find("[VibeTerm cross-task request") {
                        if idx <= 16 && trimmed[..idx].chars().all(|c| !c.is_ascii_alphanumeric()) {
                            skipped_echo = true;
                            continue;
                        }
                    }
                }
            }
        }
        lines.push(trimmed.to_string());
    }
    let cap = max_lines.clamp(1, 500);
    if lines.len() > cap {
        lines.drain(..(lines.len() - cap));
    }
    lines.join("\n")
}

fn read_transcript_for_target(
    ctx: &BridgeContext,
    task_id: TaskId,
    term_id: TerminalId,
    agent_kind: Option<&str>,
    cwd: Option<&str>,
    after_marker: Option<&str>,
) -> Option<vibeterm_agent_watch::TranscriptReply> {
    let cwd = cwd.filter(|s| !s.is_empty())?;
    match agent_kind {
        Some("claude") => {
            let pin = ctx.tasks.agent_session_pin(task_id, term_id).ok().flatten();
            vibeterm_agent_watch::claude::project::read_reply_for_cwd(
                cwd,
                pin.as_deref(),
                after_marker,
            )
        }
        Some("codex") => {
            vibeterm_agent_watch::codex::session::read_reply_for_cwd(cwd, after_marker)
        }
        Some("agy") => {
            let pin = ctx.tasks.agent_session_pin(task_id, term_id).ok().flatten();
            vibeterm_agent_watch::agy::read_reply_for_cwd(cwd, pin.as_deref(), after_marker)
        }
        Some("grok") => {
            let pin = ctx.tasks.agent_session_pin(task_id, term_id).ok().flatten();
            vibeterm_agent_watch::grok::read_reply_for_cwd(cwd, pin.as_deref(), after_marker)
        }
        _ => None,
    }
}

async fn handle_read(
    ctx: &BridgeContext,
    caller_task_id: Option<TaskId>,
    target_query: &str,
    lines: usize,
    raw: bool,
) -> Result<BridgeReadPayload, (i32, String)> {
    let infos = collect_task_infos(ctx, caller_task_id).await;
    let target_info =
        resolve_target_from_list(&infos, target_query, caller_task_id).map_err(|e| (1, e))?;
    let dto = ctx
        .tasks
        .task_dto(target_info.id)
        .ok()
        .flatten()
        .ok_or_else(|| (1, format!("task #{} no longer exists", target_info.id)))?;
    let (tid, _) = pick_target_terminal(ctx, &dto, None).ok_or_else(|| {
        (
            1,
            format!("task \"{}\" has no active terminal", target_info.name),
        )
    })?;

    if !raw {
        let task_id = target_info.id;
        let agent = target_info.agent.clone();
        let cwd = target_info.cwd.clone();
        let ctx_ref_pin = ctx.tasks.agent_session_pin(task_id, tid).ok().flatten();
        let transcript = tokio::task::spawn_blocking(move || match agent.as_deref() {
            Some("claude") => cwd.as_deref().and_then(|c| {
                vibeterm_agent_watch::claude::project::read_reply_for_cwd(
                    c,
                    ctx_ref_pin.as_deref(),
                    None,
                )
            }),
            Some("codex") => cwd
                .as_deref()
                .and_then(|c| vibeterm_agent_watch::codex::session::read_reply_for_cwd(c, None)),
            Some("agy") => cwd.as_deref().and_then(|c| {
                vibeterm_agent_watch::agy::read_reply_for_cwd(c, ctx_ref_pin.as_deref(), None)
            }),
            Some("grok") => cwd.as_deref().and_then(|c| {
                vibeterm_agent_watch::grok::read_reply_for_cwd(c, ctx_ref_pin.as_deref(), None)
            }),
            _ => None,
        })
        .await
        .ok()
        .flatten();

        if let Some(rep) = transcript.filter(|r| !r.text.trim().is_empty()) {
            return Ok(BridgeReadPayload {
                task: target_info,
                source: "transcript".into(),
                content: rep.text,
            });
        }
    }

    let sb = ctx
        .terminals
        .scrollback(tid)
        .map_err(|e| (1, format!("read scrollback failed: {e}")))?;
    let content = clean_terminal_lines(&sb, lines, None);
    Ok(BridgeReadPayload {
        task: target_info,
        source: "terminal".into(),
        content,
    })
}

async fn handle_diff(
    ctx: &BridgeContext,
    caller_task_id: Option<TaskId>,
    target_query: &str,
    source: &str,
    base: Option<String>,
) -> Result<BridgeDiffPayload, (i32, String)> {
    let infos = collect_task_infos(ctx, caller_task_id).await;
    let target_info =
        resolve_target_from_list(&infos, target_query, caller_task_id).map_err(|e| (1, e))?;
    let cwd = target_info.cwd.as_deref().ok_or_else(|| {
        (
            1,
            format!("task \"{}\" has no working directory", target_info.name),
        )
    })?;
    let path = crate::safe_cwd(cwd).ok_or_else(|| {
        (
            1,
            format!(
                "task \"{}\" directory is not accessible: {cwd}",
                target_info.name
            ),
        )
    })?;

    let status = vibeterm_git::worktree_status(&path).await.ok();
    use vibeterm_git::DiffSource;
    let (diff_src, base_used) = match source {
        "unstaged" => (DiffSource::Unstaged, None),
        "staged" => (DiffSource::Staged, None),
        "base" => {
            let b = match base {
                Some(b) if !b.trim().is_empty() => b,
                _ => vibeterm_git::default_base_ref(&path).await.ok_or_else(|| {
                    (
                        1,
                        format!(
                            "could not determine default base branch in {}",
                            path.display()
                        ),
                    )
                })?,
            };
            (DiffSource::VsRef(b.clone()), Some(b))
        }
        other => {
            return Err((
                2,
                format!("unknown diff source '{other}' (expected unstaged, staged, or base)"),
            ));
        }
    };
    let (diff, truncated) = vibeterm_git::diff(&path, &diff_src)
        .await
        .map_err(|e| (1, format!("git diff failed in {}: {e}", path.display())))?;

    Ok(BridgeDiffPayload {
        task: target_info,
        diff_source: source.to_string(),
        base: base_used,
        is_dirty: status.as_ref().map(|s| s.is_dirty),
        staged: status.as_ref().map(|s| s.staged).unwrap_or(0),
        unstaged: status.as_ref().map(|s| s.unstaged).unwrap_or(0),
        untracked: status.as_ref().map(|s| s.untracked).unwrap_or(0),
        truncated,
        diff,
    })
}

/// 将多行或超长跨任务消息写入 `<bridge_runtime_dir>/messages/` 并做 FIFO 淘汰。
pub(crate) fn write_bridge_message_file(
    sender_header: &str,
    marker: &str,
    body: &str,
) -> Result<PathBuf, String> {
    let dir = vibeterm_config::bridge_runtime_dir()
        .map_err(|e| format!("bridge_runtime_dir: {e}"))?
        .join("messages");
    std::fs::create_dir_all(&dir).map_err(|e| format!("create bridge messages dir: {e}"))?;

    // FIFO 淘汰旧的 `msg-*.md`(绝不碰符号链接或非本前缀文件)
    if let Ok(rd) = std::fs::read_dir(&dir) {
        let mut files: Vec<(PathBuf, std::time::SystemTime)> = rd
            .flatten()
            .filter_map(|ent| {
                let ft = ent.file_type().ok()?;
                if !ft.is_file() {
                    return None;
                }
                let name = ent.file_name();
                let s = name.to_str()?;
                if !(s.starts_with("msg-") && s.ends_with(".md")) {
                    return None;
                }
                let mtime = ent
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                Some((ent.path(), mtime))
            })
            .collect();
        if files.len() >= BRIDGE_MSG_MAX_FILES {
            files.sort_by_key(|(_, t)| *t);
            let remove_count = files.len() + 1 - BRIDGE_MSG_MAX_FILES;
            for (p, _) in files.into_iter().take(remove_count) {
                let _ = std::fs::remove_file(p);
            }
        }
    }

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let safe_marker: String = marker
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let file_path = dir.join(format!("msg-{now_ms}-{safe_marker}.md"));
    let content = format!("# {sender_header}\n\n{body}\n");
    vibeterm_config::atomic_write(&file_path, content.as_bytes())
        .map_err(|e| format!("write bridge message file: {e}"))?;
    Ok(file_path)
}

/// 净化注入终端的单行文本:剔除 ESC 及控制字符(防控制序列逃逸),将 Tab 归一为空格。
fn sanitize_single_line_for_pty(s: &str) -> String {
    s.chars()
        .map(|c| if c < ' ' || c == '\x7f' { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_string()
}

/// 原子化向目标终端注入单行文本并按需敲回车提交(自带每终端异步互斥锁、黄灯拦截、Bracketed Paste 与防抖延时)。
/// 返回 `(was_busy, baseline_bytes)`。
pub(crate) async fn deliver_single_line_to_terminal(
    ctx: &BridgeContext,
    target_tid: TerminalId,
    target_name: &str,
    raw_line: &str,
    submit: bool,
) -> Result<(bool, u64), (i32, String)> {
    let line_to_inject = sanitize_single_line_for_pty(raw_line);
    let send_lock = ctx.bridge.terminal_send_lock(target_tid);
    let _send_guard = send_lock.lock().await;

    let live_after_lock = live_terminal_status(ctx, target_tid, TaskStatus::Idle);
    if live_after_lock == TaskStatus::WaitingInput {
        return Err((
            3,
            format!(
                "target task \"{target_name}\" entered waiting_input before delivery. Ask the user to resolve the prompt first."
            ),
        ));
    }

    let was_busy = live_after_lock == TaskStatus::Running;
    let baseline_bytes = ctx
        .terminals
        .total_bytes(target_tid)
        .map_err(|e| (1, format!("target terminal unavailable: {e}")))?;

    let bracketed = ctx
        .status_detectors
        .lock()
        .ok()
        .and_then(|m| m.get(&target_tid).cloned())
        .and_then(|d| {
            d.lock().ok().map(|mut g| {
                g.prepare_programmatic_input();
                g.bracketed_paste_enabled()
            })
        })
        .unwrap_or(false);

    let line_char_len = line_to_inject.chars().count();
    let text_payload = if bracketed {
        let mut v = Vec::with_capacity(line_to_inject.len() + 12);
        v.extend_from_slice(b"\x1b[200~");
        v.extend_from_slice(line_to_inject.as_bytes());
        v.extend_from_slice(b"\x1b[201~");
        v
    } else {
        line_to_inject.into_bytes()
    };

    let terminals_for_text = ctx.terminals.clone();
    tokio::task::spawn_blocking(move || terminals_for_text.write(target_tid, &text_payload))
        .await
        .map_err(|e| (1, format!("pty write join error: {e}")))?
        .map_err(|e| (1, format!("pty write failed: {e}")))?;

    // 文本字节已落入目标终端输入栏:立即登记为"存在未提交草稿"(submitted=false)。
    // 若下方 submit 前因目标突发黄灯安全中止,该标记可确保后续空闲唤醒绝不会在未提交文本后重复拼接第二段。
    ctx.bridge.record_bridge_input(target_tid, false);

    if submit {
        let delay_ms = submit_delay_ms(bracketed, line_char_len);
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        if live_terminal_status(ctx, target_tid, TaskStatus::Idle) == TaskStatus::WaitingInput {
            return Err((
                3,
                format!(
                    "target task \"{target_name}\" entered waiting_input right before submit; left text unsubmitted in input bar for safety"
                ),
            ));
        }
        if let Some(d) = ctx
            .status_detectors
            .lock()
            .ok()
            .and_then(|m| m.get(&target_tid).cloned())
        {
            if let Ok(mut g) = d.lock() {
                g.notify_input_submitted();
            }
        }
        let _ = ctx.tasks.mark_terminal_turn_started(target_tid);
        let terminals_for_cr = ctx.terminals.clone();
        tokio::task::spawn_blocking(move || terminals_for_cr.write(target_tid, b"\r"))
            .await
            .map_err(|e| (1, format!("pty submit join error: {e}")))?
            .map_err(|e| (1, format!("pty submit failed: {e}")))?;
        ctx.bridge.record_bridge_input(target_tid, true);
    }

    Ok((was_busy, baseline_bytes))
}

#[allow(clippy::too_many_arguments)]
async fn handle_send(
    ctx: &BridgeContext,
    caller_task_id: Option<TaskId>,
    target_query: &str,
    message: &str,
    wait: bool,
    submit: bool,
    timeout_secs: u64,
) -> Result<BridgeSendPayload, (i32, String)> {
    let trimmed_msg = message.trim();
    if trimmed_msg.is_empty() {
        return Err((2, "message cannot be empty".into()));
    }

    let infos = collect_task_infos(ctx, caller_task_id).await;
    let target_info =
        resolve_target_from_list(&infos, target_query, caller_task_id).map_err(|e| (1, e))?;
    if Some(target_info.id) == caller_task_id {
        return Err((
            2,
            format!(
                "target \"{target_query}\" resolved to your own task (#{} \"{}\"); specify another task",
                target_info.id, target_info.name
            ),
        ));
    }

    let dto = ctx
        .tasks
        .task_dto(target_info.id)
        .ok()
        .flatten()
        .ok_or_else(|| (1, format!("task #{} no longer exists", target_info.id)))?;
    let (target_tid, target_agent) = pick_target_terminal(ctx, &dto, None).ok_or_else(|| {
        (
            1,
            format!("task \"{}\" has no active terminal", target_info.name),
        )
    })?;

    // 状态门禁:目标处于黄灯权限确认框(WaitingInput)时严禁自动写入或敲回车
    let live_status = live_terminal_status(ctx, target_tid, target_info.status);
    if live_status == TaskStatus::WaitingInput || target_info.status == TaskStatus::WaitingInput {
        return Err((
            3,
            format!(
                "target task \"{}\" (#{}) is currently waiting for human permission/confirmation in VibeTerm (status: waiting_input). Ask the user to resolve the prompt in \"{}\" first.",
                target_info.name, target_info.id, target_info.name
            ),
        ));
    }

    // 连续无人值守轮次熔断检查
    ctx.bridge
        .check_and_bump_round(caller_task_id, target_info.id)
        .map_err(|e| (3, e))?;

    let sender_info = caller_task_id.and_then(|cid| infos.iter().find(|t| t.id == cid));
    let marker = ctx.bridge.next_marker();
    let sender_header = match sender_info {
        Some(me) => {
            let cwd_part = me
                .cwd
                .as_deref()
                .map(|c| format!(", cwd: {c}"))
                .unwrap_or_default();
            format!(
                "VibeTerm cross-task request from \"{}\" (#{}{}) [{}] — reply directly here",
                me.name, me.id, cwd_part, marker
            )
        }
        None => format!("VibeTerm cross-task request [{marker}] — reply directly here"),
    };

    let is_multiline_or_long = trimmed_msg.contains('\n')
        || trimmed_msg.contains('\r')
        || trimmed_msg.chars().count() > INLINE_MSG_MAX_CHARS;

    let (line_to_inject, message_file) = if is_multiline_or_long {
        let first_line: String = trimmed_msg
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim()
            .chars()
            .take(80)
            .collect();
        let path =
            write_bridge_message_file(&sender_header, &marker, trimmed_msg).map_err(|e| (1, e))?;
        let clean_path = vibeterm_config::strip_verbatim_drive(&path.to_string_lossy());
        let line = format!(
            "[{sender_header}]: {first_line} ... (Full message saved at '{clean_path}' — please read that file and respond)"
        );
        (sanitize_single_line_for_pty(&line), Some(clean_path))
    } else {
        let line = format!("[{sender_header}]: {trimmed_msg}");
        (sanitize_single_line_for_pty(&line), None)
    };

    let (was_busy_det, baseline_bytes) = deliver_single_line_to_terminal(
        ctx,
        target_tid,
        &target_info.name,
        &line_to_inject,
        submit,
    )
    .await?;
    let was_busy = was_busy_det || target_info.status == TaskStatus::Running;

    if !wait || !submit {
        return Ok(BridgeSendPayload {
            target: target_info,
            delivered: true,
            submitted: submit,
            queued_while_busy: was_busy,
            marker,
            message_file,
            reply_source: None,
            reply: None,
            note: if was_busy && submit {
                Some("Target AI was running; message was delivered to its input queue.".into())
            } else {
                None
            },
        });
    }

    let (reply_source, reply_text, final_status, note) = wait_for_reply(
        ctx,
        target_info.id,
        target_tid,
        target_agent.as_deref(),
        target_info.cwd.as_deref(),
        baseline_bytes,
        was_busy,
        Some(&marker),
        timeout_secs,
    )
    .await?;

    let mut updated_target = target_info;
    updated_target.status = final_status;
    Ok(BridgeSendPayload {
        target: updated_target,
        delivered: true,
        submitted: true,
        queued_while_busy: was_busy,
        marker,
        message_file,
        reply_source: Some(reply_source),
        reply: Some(reply_text),
        note,
    })
}

async fn handle_wait(
    ctx: &BridgeContext,
    caller_task_id: Option<TaskId>,
    target_query: &str,
    timeout_secs: u64,
) -> Result<BridgeReadPayload, (i32, String)> {
    let infos = collect_task_infos(ctx, caller_task_id).await;
    let target_info =
        resolve_target_from_list(&infos, target_query, caller_task_id).map_err(|e| (1, e))?;
    let dto = ctx
        .tasks
        .task_dto(target_info.id)
        .ok()
        .flatten()
        .ok_or_else(|| (1, format!("task #{} no longer exists", target_info.id)))?;
    let (target_tid, target_agent) = pick_target_terminal(ctx, &dto, None).ok_or_else(|| {
        (
            1,
            format!("task \"{}\" has no active terminal", target_info.name),
        )
    })?;

    let baseline_bytes = ctx
        .terminals
        .total_bytes(target_tid)
        .unwrap_or(0)
        .saturating_sub(16 * 1024);

    let (source, content, final_status, note) = wait_for_reply(
        ctx,
        target_info.id,
        target_tid,
        target_agent.as_deref(),
        target_info.cwd.as_deref(),
        baseline_bytes,
        false,
        None,
        timeout_secs,
    )
    .await?;

    let mut updated_target = target_info;
    updated_target.status = final_status;
    let final_content = match note {
        Some(n) if !content.is_empty() => format!("[Note: {n}]\n\n{content}"),
        Some(n) => format!("[Note: {n}]"),
        None => content,
    };
    Ok(BridgeReadPayload {
        task: updated_target,
        source,
        content: final_content,
    })
}

/// 计算文本注入 PTY 后到下发 `\r` 提交之间的等待毫秒数。
/// 必须大于主流 Agent TUI 的 paste-burst 防抖窗口(`codex` ~120ms `paste_burst`,
/// `agy` `model.pasteBurst` / `absorbUnbracketedPasteNewline`, `claude` Ink 粘贴缓冲),
/// 避免紧随其后的 `\r` 被吞成换行符而不触发提交; 同时严禁补发第二次 `\r`(防误确认弹窗)。
fn submit_delay_ms(bracketed: bool, line_chars: usize) -> u64 {
    if bracketed && line_chars <= 200 {
        240
    } else {
        300
    }
}

/// 判断在 `wait_for_reply` 轮询中是否允许触发 PTY 静默回退返回。
/// 当目标为已知 transcript-backed Agent (`claude`/`codex`/`agy`/`grok`) 且已观测到活跃 transcript 时,
/// 严禁因模型长思考期间的 PTY 静默提前截断并返回 TUI 底部栏, 必须等待 transcript `saw_marker && turn_done`。
fn should_fallback_on_pty_silence(
    is_non_transcript: bool,
    saw_live_transcript: bool,
    saw_second_activity: bool,
    saw_marker_in_pty: bool,
    was_busy: bool,
    since_chunk_ms: u128,
) -> bool {
    if !(saw_second_activity || saw_marker_in_pty) {
        return false;
    }
    if is_non_transcript {
        let settle_ms: u128 = if was_busy { 2400 } else { 1600 };
        since_chunk_ms >= settle_ms
    } else if saw_live_transcript {
        false
    } else {
        // 仅在自定义目录 / transcript 不可读的罕见降级路径下允许 PTY 静默回退, 静默窗口放宽至 8s
        since_chunk_ms >= 8000
    }
}

#[allow(clippy::too_many_arguments)]
async fn wait_for_reply(
    ctx: &BridgeContext,
    task_id: TaskId,
    term_id: TerminalId,
    initial_agent: Option<&str>,
    initial_cwd: Option<&str>,
    baseline_bytes: u64,
    was_busy: bool,
    marker: Option<&str>,
    timeout_secs: u64,
) -> Result<(String, String, TaskStatus, Option<String>), (i32, String)> {
    let clamped_secs = timeout_secs.clamp(2, MAX_WAIT_TIMEOUT_SECS);
    let deadline = Instant::now() + Duration::from_secs(clamped_secs);
    let started_at = Instant::now();

    let mut agent_kind: Option<String> = initial_agent.map(str::to_owned);
    let mut saw_post_send_output = false;
    let mut saw_marker_in_pty = marker.is_none();
    let mut saw_live_transcript = false;
    let mut saw_idle_gap_after_busy = !was_busy;
    let mut saw_second_activity = !was_busy;
    let mut consecutive_waiting_input = 0u8;

    loop {
        tokio::time::sleep(Duration::from_millis(250)).await;

        let (delta_bytes, cur_total) = match ctx.terminals.scrollback_since(term_id, baseline_bytes)
        {
            Ok(pair) => pair,
            Err(_) => {
                return Err((1, "target terminal closed while waiting for reply".into()));
            }
        };
        if cur_total > baseline_bytes {
            saw_post_send_output = true;
            if let Some(m) = marker {
                if !saw_marker_in_pty
                    && String::from_utf8_lossy(&vibeterm_status::strip_ansi_bytes(&delta_bytes))
                        .contains(m)
                {
                    saw_marker_in_pty = true;
                }
            }
        }

        // 若初始尚未识别出 agent(刚启动 < 3s),定期补查 TaskRegistry
        if agent_kind.is_none() {
            agent_kind = ctx
                .tasks
                .agent_kind_of_terminal(task_id, term_id)
                .ok()
                .flatten();
        }

        let (det_status, idle_by_osc, since_chunk_ms) =
            tick_and_sync_detector(ctx, term_id, TaskStatus::Idle);

        // 1) 目标中途弹出黄灯权限确认框(连续 3 次采样 = ~750ms 确认为真暂停而非瞬态)
        if det_status == TaskStatus::WaitingInput {
            consecutive_waiting_input = consecutive_waiting_input.saturating_add(1);
            if consecutive_waiting_input >= 3 {
                let partial = clean_terminal_lines(&delta_bytes, 60, marker);
                return Ok((
                    "terminal".into(),
                    partial,
                    TaskStatus::WaitingInput,
                    Some(
                        "Target task paused at a permission/confirmation prompt (waiting_input) in VibeTerm. Ask the user to approve it in that task."
                            .into(),
                    ),
                ));
            }
        } else {
            consecutive_waiting_input = 0;
        }

        // 2) Claude / Codex / Agy / Grok: 优先从只读 JSONL transcript 精确判定完成(含 marker 排队归属)
        if matches!(
            agent_kind.as_deref(),
            Some("claude" | "codex" | "agy" | "grok")
        ) {
            let cwd = crate::terminal_cwd_for_parts(
                &ctx.terminals,
                &ctx.tasks,
                &ctx.status_detectors,
                term_id,
            )
            .or_else(|| initial_cwd.map(str::to_owned));
            let kind_clone = agent_kind.clone();
            let marker_owned = marker.map(str::to_owned);
            let pin = ctx.tasks.agent_session_pin(task_id, term_id).ok().flatten();
            let rep = tokio::task::spawn_blocking(move || match kind_clone.as_deref() {
                Some("claude") => cwd.as_deref().and_then(|c| {
                    vibeterm_agent_watch::claude::project::read_reply_for_cwd(
                        c,
                        pin.as_deref(),
                        marker_owned.as_deref(),
                    )
                }),
                Some("codex") => cwd.as_deref().and_then(|c| {
                    vibeterm_agent_watch::codex::session::read_reply_for_cwd(
                        c,
                        marker_owned.as_deref(),
                    )
                }),
                Some("agy") => cwd.as_deref().and_then(|c| {
                    vibeterm_agent_watch::agy::read_reply_for_cwd(
                        c,
                        pin.as_deref(),
                        marker_owned.as_deref(),
                    )
                }),
                Some("grok") => cwd.as_deref().and_then(|c| {
                    vibeterm_agent_watch::grok::read_reply_for_cwd(
                        c,
                        pin.as_deref(),
                        marker_owned.as_deref(),
                    )
                }),
                _ => None,
            })
            .await
            .ok()
            .flatten();

            if let Some(r) = rep {
                saw_live_transcript = true;
                if r.saw_marker && r.turn_done {
                    let reply_body = if r.text.trim().is_empty() {
                        "(completed turn)".into()
                    } else {
                        r.text
                    };
                    return Ok(("transcript".into(), reply_body, TaskStatus::Idle, None));
                }
            }
        }

        // 3) 通用终端 / 非 JSONL Agent(gemini / aider / opencode / shell)完成判定
        if was_busy {
            if !saw_idle_gap_after_busy && det_status == TaskStatus::Idle {
                saw_idle_gap_after_busy = true;
            } else if saw_idle_gap_after_busy && det_status == TaskStatus::Running {
                saw_second_activity = true;
            }
        }

        let is_non_transcript = !matches!(
            agent_kind.as_deref(),
            Some("claude" | "codex" | "agy" | "grok")
        );
        if marker.is_none() {
            // 纯 `vibeterm wait <target>` 模式:只要当前已不在 Running 即可返回
            if det_status != TaskStatus::Running
                && (started_at.elapsed() >= Duration::from_millis(400) || idle_by_osc)
            {
                if let Some(rep) = read_transcript_for_target(
                    ctx,
                    task_id,
                    term_id,
                    agent_kind.as_deref(),
                    initial_cwd,
                    None,
                )
                .filter(|r| !r.text.trim().is_empty())
                {
                    return Ok(("transcript".into(), rep.text, det_status, None));
                }
                let out = clean_terminal_lines(&delta_bytes, 80, None);
                return Ok(("terminal".into(), out, det_status, None));
            }
        } else if saw_post_send_output && det_status == TaskStatus::Idle {
            // OSC 133;D 明确命令完成(普通 shell 立即返回)
            if !was_busy && agent_kind.is_none() && idle_by_osc {
                let out = clean_terminal_lines(&delta_bytes, 100, marker);
                return Ok(("terminal".into(), out, TaskStatus::Idle, None));
            }
            // 非 JSONL Agent 或 transcript 不可读的回退路径:静默稳定后返回去 ANSI 输出
            let ready = should_fallback_on_pty_silence(
                is_non_transcript,
                saw_live_transcript,
                saw_second_activity,
                saw_marker_in_pty,
                was_busy,
                since_chunk_ms,
            );
            if ready {
                let out = clean_terminal_lines(&delta_bytes, 120, marker);
                if !out.is_empty() {
                    return Ok(("terminal".into(), out, TaskStatus::Idle, None));
                }
            }
        }

        if Instant::now() >= deadline {
            let partial = clean_terminal_lines(&delta_bytes, 80, marker);
            return Err((
                1,
                if partial.is_empty() {
                    format!(
                        "timed out after {clamped_secs}s waiting for target task reply (current status: {det_status:?})"
                    )
                } else {
                    format!(
                        "timed out after {clamped_secs}s waiting for target task to finish (status: {det_status:?}). Partial output:\n{partial}"
                    )
                },
            ));
        }
    }
}

// ============================
// Standalone CLI Frontend (`vibeterm ...`)
// ============================

const CLI_HELP: &str = "\
VibeTerm Cross-Task CLI — Discover and communicate with other VibeTerm tasks/windows

USAGE:
  vibeterm list [--json]
      List all tasks in VibeTerm (ID, title, status, AI agent, repo cwd, git branch).

  vibeterm ask <target> <message> [--no-wait] [--timeout <secs>] [--json]
      Send a message to <target> (matched by task title, #id, or repo folder name),
      auto-queue/submit it on <target>'s screen, and wait for <target>'s reply.

  vibeterm send <target> <message> [--wait] [--no-enter] [--timeout <secs>] [--json]
      Send a message to <target> immediately without waiting (unless --wait is set).

  vibeterm read <target> [--lines <n>] [--raw] [--json]
      Read <target>'s latest clean AI reply (or last <n> lines of terminal output with --raw).

  vibeterm wait <target> [--timeout <secs>] [--json]
      Wait until <target> finishes running and print its latest reply/output.

  vibeterm diff <target> [--staged | --base [<ref>]] [--json]
      Inspect git status and unified diff of <target>'s working directory / worktree.

  vibeterm whoami [--json]
      Show the current VibeTerm task info for this terminal.

FOREMAN LEGION COMMANDS:
  vibeterm spawn --name <title> --prompt <spec> [--agent claude|codex|agy|grok|shell]
                 [--worktree [<branch>] | --no-worktree] [--base <ref>] [--cwd <dir>]
                 [--verify <cmd>] [--max-retries <n>] [--json]
      Spawn an isolated child worker task under the current Foreman task.
      Automatically creates an external git worktree under ~/.vibeterm/worktrees/,
      hydrates .env* files, inherits your CLI approval mode, and enforces --verify gates.

  vibeterm inbox [--all] [--peek] [--ack [<id> | --all]] [--json]
      Read structured completion, verification-failure, or human-approval events.

  vibeterm report <message> [--to <target>] [--status <pill>] [--json]
      Post a structured report to your parent Foreman's (or <target>'s) inbox.

  vibeterm verify [<target>] --cmd <command> [--timeout <secs>] [--json]
      Run an out-of-band verification command in <target>'s working directory
      (returns exit code 0 when passed, 4 when failed).

  vibeterm set-status <text | --clear> [--json]
      Update your live sidebar status pill in VibeTerm.

  vibeterm cleanup [<target> | --done] [--delete-branch] [--force] [--json]
      Close finished child worker tasks and prune their external git worktrees.
";

/// Windows GUI 子系统二进制从无管道的交互式 cmd/pwsh 直接运行时附加父控制台,
/// 让 `--help` 等输出正常显示;AI Agent 工具调用本身带 stdout 管道(已有有效句柄),不受影响。
#[cfg(windows)]
fn ensure_windows_console_if_unpiped() {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::{
        AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_OUTPUT_HANDLE,
    };
    // SAFETY: GetStdHandle / AttachConsole 为标准 Win32 Console API,无悬垂指针。
    unsafe {
        let h = GetStdHandle(STD_OUTPUT_HANDLE);
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

/// 在 `main()` 最早期检查命令行参数是否为 CLI 调用。
/// 返回 `Some(exit_code)` 表示已按 CLI 执行完毕(调用方直接 `std::process::exit(code)`),
/// 返回 `None` 表示正常启动 Tauri GUI 应用。
pub(crate) fn try_run_cli_from_env_args() -> Option<i32> {
    let args: Vec<String> = std::env::args().collect();
    let slice: &[String] = match args.get(1).map(String::as_str) {
        Some(CLI_SENTINEL_FLAG) => &args[2..],
        Some(
            "list" | "ls" | "peers" | "tasks" | "whoami" | "self" | "ask" | "send" | "read"
            | "wait" | "diff" | "spawn" | "inbox" | "report" | "verify" | "set-status" | "cleanup"
            | "help" | "--help" | "-h" | "--version" | "-V",
        ) => &args[1..],
        _ => return None,
    };

    #[cfg(windows)]
    ensure_windows_console_if_unpiped();

    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    let env_lookup = |k: &str| std::env::var(k).ok();
    Some(run_cli_with_io(slice, &env_lookup, &mut out, &mut err))
}

pub(crate) fn run_cli_with_io(
    args: &[String],
    env_lookup: &dyn Fn(&str) -> Option<String>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    if args.is_empty() || matches!(args[0].as_str(), "help" | "--help" | "-h") {
        let _ = stdout.write_all(CLI_HELP.as_bytes());
        return 0;
    }
    if matches!(args[0].as_str(), "--version" | "-V") {
        let _ = writeln!(stdout, "vibeterm {}", env!("CARGO_PKG_VERSION"));
        return 0;
    }

    let (op, json_out, client_timeout_secs) = match parse_cli_args(args) {
        Ok(Some(parsed)) => parsed,
        Ok(None) => {
            let _ = stdout.write_all(CLI_HELP.as_bytes());
            return 0;
        }
        Err(msg) => {
            let _ = writeln!(stderr, "error: {msg}\n\nRun 'vibeterm --help' for usage.");
            return 2;
        }
    };

    let Some(addr_raw) = env_lookup("VIBETERM_BRIDGE_ADDR").filter(|s| !s.trim().is_empty()) else {
        let _ = writeln!(
            stderr,
            "error: VIBETERM_BRIDGE_ADDR is not set. Run 'vibeterm' inside a VibeTerm terminal (with Cross-Task AI Bridge enabled)."
        );
        return 1;
    };
    let Ok(addr) = addr_raw.trim().parse::<SocketAddr>() else {
        let _ = writeln!(stderr, "error: invalid VIBETERM_BRIDGE_ADDR '{addr_raw}'");
        return 1;
    };
    if !addr.ip().is_loopback() {
        let _ = writeln!(
            stderr,
            "error: refusing non-loopback VIBETERM_BRIDGE_ADDR '{addr}'"
        );
        return 1;
    }
    let Some(token) = env_lookup("VIBETERM_BRIDGE_TOKEN").filter(|s| !s.trim().is_empty()) else {
        let _ = writeln!(stderr, "error: VIBETERM_BRIDGE_TOKEN is not set.");
        return 1;
    };

    let caller_task_id = env_lookup("VIBETERM_TASK_ID").and_then(|s| s.trim().parse().ok());
    let caller_slot_id = env_lookup("VIBETERM_SLOT_ID").and_then(|s| s.trim().parse().ok());

    let req = BridgeRequest {
        token,
        caller_task_id,
        caller_slot_id,
        op,
    };

    let mut stream = match std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(3)) {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(stderr, "error: failed to connect to VibeTerm bridge: {e}");
            return 1;
        }
    };
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_read_timeout(Some(Duration::from_secs(
        client_timeout_secs.saturating_add(15),
    )));

    let Ok(mut payload) = serde_json::to_vec(&req) else {
        let _ = writeln!(stderr, "error: failed to encode request");
        return 1;
    };
    payload.push(b'\n');
    if let Err(e) = stream.write_all(&payload).and_then(|_| stream.flush()) {
        let _ = writeln!(stderr, "error: failed to send bridge request: {e}");
        return 1;
    }

    let mut line = String::new();
    let mut reader = BufReader::new(stream);
    if let Err(e) = reader.read_line(&mut line) {
        let _ = writeln!(
            stderr,
            "error: failed waiting for VibeTerm bridge response: {e}"
        );
        return 1;
    }
    let Ok(resp) = serde_json::from_str::<BridgeResponse>(line.trim()) else {
        let _ = writeln!(stderr, "error: malformed response from VibeTerm bridge");
        return 1;
    };

    if json_out {
        let rendered = if let Some(ref d) = resp.data {
            if resp.ok {
                serde_json::to_string_pretty(d).unwrap_or_else(|_| line.trim().to_string())
            } else {
                serde_json::to_string_pretty(&resp).unwrap_or_else(|_| line.trim().to_string())
            }
        } else {
            serde_json::to_string_pretty(&resp).unwrap_or_else(|_| line.trim().to_string())
        };
        let _ = writeln!(stdout, "{rendered}");
        return if resp.ok {
            resp.exit_code
        } else {
            resp.exit_code.max(1)
        };
    }

    if !resp.ok {
        let _ = writeln!(
            stderr,
            "error: {}",
            resp.error.as_deref().unwrap_or("unknown bridge error")
        );
        return resp.exit_code.max(1);
    }

    if let Some(data) = resp.data {
        format_human_output(&req.op, data, stdout);
    }
    resp.exit_code
}

fn parse_cli_args(args: &[String]) -> Result<Option<(BridgeOp, bool, u64)>, String> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return Ok(None);
    }
    let sub = args[0].as_str();
    let rest = &args[1..];
    let mut json_out = false;

    match sub {
        "list" | "ls" | "peers" | "tasks" => {
            for a in rest {
                match a.as_str() {
                    "--json" => json_out = true,
                    other => return Err(format!("unexpected argument '{other}' for '{sub}'")),
                }
            }
            Ok(Some((BridgeOp::List, json_out, 10)))
        }
        "whoami" | "self" => {
            for a in rest {
                match a.as_str() {
                    "--json" => json_out = true,
                    other => return Err(format!("unexpected argument '{other}' for '{sub}'")),
                }
            }
            Ok(Some((BridgeOp::Whoami, json_out, 10)))
        }
        "read" => {
            let mut target: Option<String> = None;
            let mut lines: usize = 80;
            let mut raw = false;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--json" => json_out = true,
                    "--raw" => raw = true,
                    "--lines" | "-n" => {
                        i += 1;
                        let v = rest
                            .get(i)
                            .ok_or_else(|| "--lines requires a number".to_string())?;
                        lines = v
                            .parse::<usize>()
                            .map_err(|_| format!("invalid --lines value '{v}'"))?;
                    }
                    s if s.starts_with('-') => {
                        return Err(format!("unknown flag '{s}' for 'read'"));
                    }
                    s => {
                        if target.is_none() {
                            target = Some(s.to_string());
                        } else {
                            return Err(format!("unexpected extra argument '{s}' for 'read'"));
                        }
                    }
                }
                i += 1;
            }
            let target = target.ok_or_else(|| "missing <target> task name or #id".to_string())?;
            Ok(Some((BridgeOp::Read { target, lines, raw }, json_out, 15)))
        }
        "wait" => {
            let mut target: Option<String> = None;
            let mut timeout_secs = DEFAULT_WAIT_TIMEOUT_SECS;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--json" => json_out = true,
                    "--timeout" | "-t" => {
                        i += 1;
                        let v = rest
                            .get(i)
                            .ok_or_else(|| "--timeout requires seconds".to_string())?;
                        timeout_secs = v
                            .parse::<u64>()
                            .map_err(|_| format!("invalid --timeout value '{v}'"))?;
                    }
                    s if s.starts_with('-') => {
                        return Err(format!("unknown flag '{s}' for 'wait'"));
                    }
                    s => {
                        if target.is_none() {
                            target = Some(s.to_string());
                        } else {
                            return Err(format!("unexpected extra argument '{s}' for 'wait'"));
                        }
                    }
                }
                i += 1;
            }
            let target = target.ok_or_else(|| "missing <target> task name or #id".to_string())?;
            Ok(Some((
                BridgeOp::Wait {
                    target,
                    timeout_secs,
                },
                json_out,
                timeout_secs,
            )))
        }
        "diff" => {
            let mut target: Option<String> = None;
            let mut source = "unstaged".to_string();
            let mut base: Option<String> = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--json" => json_out = true,
                    "--staged" => source = "staged".into(),
                    "--unstaged" => source = "unstaged".into(),
                    "--base" => {
                        source = "base".into();
                        if let Some(next) = rest.get(i + 1) {
                            if !next.starts_with('-') && target.is_some() {
                                base = Some(next.clone());
                                i += 1;
                            }
                        }
                    }
                    s if s.starts_with('-') => {
                        return Err(format!("unknown flag '{s}' for 'diff'"));
                    }
                    s => {
                        if target.is_none() {
                            target = Some(s.to_string());
                        } else if source == "base" && base.is_none() {
                            base = Some(s.to_string());
                        } else {
                            return Err(format!("unexpected extra argument '{s}' for 'diff'"));
                        }
                    }
                }
                i += 1;
            }
            let target = target.ok_or_else(|| "missing <target> task name or #id".to_string())?;
            Ok(Some((
                BridgeOp::Diff {
                    target,
                    source,
                    base,
                },
                json_out,
                15,
            )))
        }
        "ask" | "send" => {
            let mut wait = sub == "ask";
            let mut submit = true;
            let mut timeout_secs = DEFAULT_WAIT_TIMEOUT_SECS;
            let mut positional: Vec<String> = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--json" => json_out = true,
                    "--wait" | "-w" => wait = true,
                    "--no-wait" => wait = false,
                    "--no-enter" | "--no-submit" => submit = false,
                    "--text" | "-m" => {
                        i += 1;
                        let v = rest
                            .get(i)
                            .ok_or_else(|| "--text requires a message string".to_string())?;
                        positional.push(v.clone());
                    }
                    "--target" => {
                        i += 1;
                        let v = rest
                            .get(i)
                            .ok_or_else(|| "--target requires a task title or #id".to_string())?;
                        positional.insert(0, v.clone());
                    }
                    "--timeout" | "-t" => {
                        i += 1;
                        let v = rest
                            .get(i)
                            .ok_or_else(|| "--timeout requires seconds".to_string())?;
                        timeout_secs = v
                            .parse::<u64>()
                            .map_err(|_| format!("invalid --timeout value '{v}'"))?;
                    }
                    "--" => {
                        positional.extend_from_slice(&rest[i + 1..]);
                        break;
                    }
                    s if s.starts_with('-') => {
                        return Err(format!("unknown flag '{s}' for '{sub}'"));
                    }
                    s => positional.push(s.to_string()),
                }
                i += 1;
            }
            if positional.len() < 2 {
                return Err(format!(
                    "'{sub}' requires <target> and <message> (e.g. vibeterm {sub} \"backend\" \"check /api/orders\")"
                ));
            }
            let target = positional[0].clone();
            let message = positional[1..].join(" ");
            let effective_wait = wait && submit;
            let wait_budget = if effective_wait { timeout_secs } else { 15 };
            Ok(Some((
                BridgeOp::Send {
                    target,
                    message,
                    wait: effective_wait,
                    submit,
                    timeout_secs,
                },
                json_out,
                wait_budget,
            )))
        }
        "spawn" => {
            let mut name: Option<String> = None;
            let mut prompt: Option<String> = None;
            let mut prompt_file: Option<String> = None;
            let mut agent: Option<String> = None;
            let mut worktree: Option<Option<String>> = None;
            let mut no_worktree = false;
            let mut base_ref: Option<String> = None;
            let mut cwd: Option<String> = None;
            let mut verify_cmd: Option<String> = None;
            let mut max_retries: u32 = crate::fleet::DEFAULT_MAX_VERIFY_RETRIES;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--json" => json_out = true,
                    "--name" | "-n" => {
                        i += 1;
                        let v = rest
                            .get(i)
                            .ok_or_else(|| "--name requires a task title".to_string())?;
                        name = Some(v.clone());
                    }
                    "--prompt" | "-p" | "-m" => {
                        i += 1;
                        let v = rest
                            .get(i)
                            .ok_or_else(|| "--prompt requires a task specification".to_string())?;
                        prompt = Some(v.clone());
                    }
                    "--prompt-file" => {
                        i += 1;
                        let v = rest
                            .get(i)
                            .ok_or_else(|| "--prompt-file requires a file path".to_string())?;
                        prompt_file = Some(v.clone());
                    }
                    "--agent" | "-a" => {
                        i += 1;
                        let v = rest.get(i).ok_or_else(|| {
                            "--agent requires claude|codex|agy|grok|shell".to_string()
                        })?;
                        agent = Some(v.clone());
                    }
                    "--worktree" | "-w" => {
                        if let Some(next) = rest.get(i + 1) {
                            if !next.starts_with('-') {
                                worktree = Some(Some(next.clone()));
                                i += 1;
                            } else {
                                worktree = Some(None);
                            }
                        } else {
                            worktree = Some(None);
                        }
                    }
                    "--no-worktree" => {
                        no_worktree = true;
                    }
                    "--base" => {
                        i += 1;
                        let v = rest
                            .get(i)
                            .ok_or_else(|| "--base requires a git ref".to_string())?;
                        base_ref = Some(v.clone());
                    }
                    "--cwd" => {
                        i += 1;
                        let v = rest
                            .get(i)
                            .ok_or_else(|| "--cwd requires a directory path".to_string())?;
                        cwd = Some(v.clone());
                    }
                    "--verify" => {
                        i += 1;
                        let v = rest
                            .get(i)
                            .ok_or_else(|| "--verify requires a shell command".to_string())?;
                        verify_cmd = Some(v.clone());
                    }
                    "--max-retries" => {
                        i += 1;
                        let v = rest
                            .get(i)
                            .ok_or_else(|| "--max-retries requires a number".to_string())?;
                        max_retries = v
                            .parse::<u32>()
                            .map_err(|_| format!("invalid --max-retries value '{v}'"))?;
                    }
                    s if s.starts_with('-') => {
                        return Err(format!("unknown flag '{s}' for 'spawn'"));
                    }
                    s => {
                        if name.is_none() {
                            name = Some(s.to_string());
                        } else if prompt.is_none() {
                            prompt = Some(s.to_string());
                        } else {
                            return Err(format!("unexpected extra argument '{s}' for 'spawn'"));
                        }
                    }
                }
                i += 1;
            }
            if prompt.is_none() {
                if let Some(pf) = prompt_file {
                    let content = std::fs::read_to_string(&pf)
                        .map_err(|e| format!("failed to read --prompt-file '{pf}': {e}"))?;
                    prompt = Some(content);
                }
            }
            let name = name.ok_or_else(|| "spawn requires --name <title>".to_string())?;
            let prompt = prompt
                .ok_or_else(|| "spawn requires --prompt <task> (or --prompt-file)".to_string())?;
            Ok(Some((
                BridgeOp::Spawn {
                    name,
                    prompt,
                    agent,
                    worktree,
                    no_worktree,
                    base_ref,
                    cwd,
                    verify_cmd,
                    max_retries,
                },
                json_out,
                30,
            )))
        }
        "inbox" => {
            let mut all = false;
            let mut peek = false;
            let mut ack_id: Option<u64> = None;
            let mut ack_all = false;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--json" => json_out = true,
                    "--all" => all = true,
                    "--peek" => peek = true,
                    "--ack-all" => ack_all = true,
                    "--ack" => {
                        if let Some(next) = rest.get(i + 1) {
                            if next == "--all" {
                                ack_all = true;
                                i += 1;
                            } else if !next.starts_with('-') {
                                ack_id =
                                    Some(next.parse::<u64>().map_err(|_| {
                                        format!("invalid --ack message id '{next}'")
                                    })?);
                                i += 1;
                            } else {
                                ack_all = true;
                            }
                        } else {
                            ack_all = true;
                        }
                    }
                    other => return Err(format!("unexpected argument '{other}' for 'inbox'")),
                }
                i += 1;
            }
            Ok(Some((
                BridgeOp::Inbox {
                    all,
                    peek,
                    ack_id,
                    ack_all,
                },
                json_out,
                10,
            )))
        }
        "report" => {
            let mut target: Option<String> = None;
            let mut status_pill: Option<String> = None;
            let mut msg_parts: Vec<String> = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--json" => json_out = true,
                    "--to" | "--target" => {
                        i += 1;
                        let v = rest.get(i).ok_or_else(|| {
                            "--to requires a target task title or #id".to_string()
                        })?;
                        target = Some(v.clone());
                    }
                    "--status" => {
                        i += 1;
                        let v = rest
                            .get(i)
                            .ok_or_else(|| "--status requires a short status text".to_string())?;
                        status_pill = Some(v.clone());
                    }
                    "--" => {
                        msg_parts.extend_from_slice(&rest[i + 1..]);
                        break;
                    }
                    s if s.starts_with('-') => {
                        return Err(format!("unknown flag '{s}' for 'report'"));
                    }
                    s => msg_parts.push(s.to_string()),
                }
                i += 1;
            }
            let message = msg_parts.join(" ");
            if message.trim().is_empty() {
                return Err("report requires a <message> summary".into());
            }
            Ok(Some((
                BridgeOp::Report {
                    target,
                    message,
                    status_pill,
                },
                json_out,
                15,
            )))
        }
        "verify" => {
            let mut target: Option<String> = None;
            let mut command: Option<String> = None;
            let mut timeout_secs = crate::fleet::DEFAULT_VERIFY_TIMEOUT_SECS;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--json" => json_out = true,
                    "--cmd" | "-c" => {
                        i += 1;
                        let v = rest
                            .get(i)
                            .ok_or_else(|| "--cmd requires a verification command".to_string())?;
                        command = Some(v.clone());
                    }
                    "--timeout" | "-t" => {
                        i += 1;
                        let v = rest
                            .get(i)
                            .ok_or_else(|| "--timeout requires seconds".to_string())?;
                        timeout_secs = v
                            .parse::<u64>()
                            .map_err(|_| format!("invalid --timeout value '{v}'"))?;
                    }
                    s if s.starts_with('-') => {
                        return Err(format!("unknown flag '{s}' for 'verify'"));
                    }
                    s => {
                        if target.is_none() {
                            target = Some(s.to_string());
                        } else if command.is_none() {
                            command = Some(s.to_string());
                        } else {
                            return Err(format!("unexpected extra argument '{s}' for 'verify'"));
                        }
                    }
                }
                i += 1;
            }
            let command = command.ok_or_else(|| "verify requires --cmd <command>".to_string())?;
            Ok(Some((
                BridgeOp::Verify {
                    target,
                    command,
                    timeout_secs,
                },
                json_out,
                timeout_secs,
            )))
        }
        "set-status" => {
            let mut clear = false;
            let mut parts: Vec<String> = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--json" => json_out = true,
                    "--clear" => clear = true,
                    "--" => {
                        parts.extend_from_slice(&rest[i + 1..]);
                        break;
                    }
                    s if s.starts_with('-') => {
                        return Err(format!("unknown flag '{s}' for 'set-status'"));
                    }
                    s => parts.push(s.to_string()),
                }
                i += 1;
            }
            let pill = if clear {
                None
            } else {
                let text = parts.join(" ");
                if text.trim().is_empty() {
                    return Err("set-status requires <text> or --clear".into());
                }
                Some(text)
            };
            Ok(Some((BridgeOp::SetStatus { pill }, json_out, 10)))
        }
        "cleanup" => {
            let mut target: Option<String> = None;
            let mut done_only = false;
            let mut delete_branch = false;
            let mut force = false;
            for a in rest {
                match a.as_str() {
                    "--json" => json_out = true,
                    "--done" => done_only = true,
                    "--delete-branch" => delete_branch = true,
                    "--force" | "-f" => force = true,
                    s if s.starts_with('-') => {
                        return Err(format!("unknown flag '{s}' for 'cleanup'"));
                    }
                    s => {
                        if target.is_none() {
                            target = Some(s.to_string());
                        } else {
                            return Err(format!("unexpected extra argument '{s}' for 'cleanup'"));
                        }
                    }
                }
            }
            if target.is_none() && !done_only {
                return Err("cleanup requires <target> or --done".into());
            }
            Ok(Some((
                BridgeOp::Cleanup {
                    target,
                    done_only,
                    delete_branch,
                    force,
                },
                json_out,
                30,
            )))
        }
        other => Err(format!("unknown subcommand '{other}'")),
    }
}

fn format_human_output(op: &BridgeOp, data: serde_json::Value, out: &mut dyn Write) {
    match op {
        BridgeOp::List => {
            if let Ok(items) = serde_json::from_value::<Vec<BridgeTaskInfo>>(data) {
                for t in items {
                    let self_mark = if t.is_self { " (self)" } else { "" };
                    let parent_mark = t
                        .parent_task_id
                        .map(|pid| format!(" [child of #{pid}]"))
                        .unwrap_or_default();
                    let agent = t.agent.as_deref().unwrap_or("shell");
                    let cwd = t.cwd.as_deref().unwrap_or("-");
                    let branch = t
                        .branch
                        .as_deref()
                        .map(|b| format!(" [{b}]"))
                        .unwrap_or_default();
                    let pill = t
                        .status_pill
                        .as_deref()
                        .map(|p| format!(" ({p})"))
                        .unwrap_or_default();
                    let inbox_mark = if t.unread_inbox > 0 {
                        format!(" [inbox: {} unread]", t.unread_inbox)
                    } else {
                        String::new()
                    };
                    let _ = writeln!(
                        out,
                        "#{} \"{}\"{} — status={:?}{} agent={} cwd={}{}{}{}",
                        t.id,
                        t.name,
                        parent_mark,
                        t.status,
                        pill,
                        agent,
                        cwd,
                        branch,
                        inbox_mark,
                        self_mark
                    );
                }
            }
        }
        BridgeOp::Whoami => {
            if let Ok(t) = serde_json::from_value::<BridgeTaskInfo>(data) {
                let parent_part = t
                    .parent_task_id
                    .map(|pid| format!(", parent=#{pid}"))
                    .unwrap_or_default();
                let _ = writeln!(
                    out,
                    "#{} \"{}\" (agent={}, status={:?}{}, cwd={}, unread_inbox={})",
                    t.id,
                    t.name,
                    t.agent.as_deref().unwrap_or("shell"),
                    t.status,
                    parent_part,
                    t.cwd.as_deref().unwrap_or("-"),
                    t.unread_inbox
                );
            }
        }
        BridgeOp::Read { .. } | BridgeOp::Wait { .. } => {
            if let Ok(p) = serde_json::from_value::<BridgeReadPayload>(data) {
                let _ = writeln!(
                    out,
                    "[Task #{} \"{}\" | status={:?} | source={}]",
                    p.task.id, p.task.name, p.task.status, p.source
                );
                if p.content.is_empty() {
                    let _ = writeln!(out, "(no output)");
                } else {
                    let _ = writeln!(out, "{}", p.content);
                }
            }
        }
        BridgeOp::Diff { .. } => {
            if let Ok(p) = serde_json::from_value::<BridgeDiffPayload>(data) {
                let _ = writeln!(
                    out,
                    "[Task #{} \"{}\" | cwd={} | branch={} | staged={} unstaged={} untracked={}]",
                    p.task.id,
                    p.task.name,
                    p.task.cwd.as_deref().unwrap_or("-"),
                    p.task.branch.as_deref().unwrap_or("-"),
                    p.staged,
                    p.unstaged,
                    p.untracked
                );
                if p.diff.trim().is_empty() {
                    let _ = writeln!(out, "(working tree clean for source '{}')", p.diff_source);
                } else {
                    let _ = write!(out, "{}", p.diff);
                    if !p.diff.ends_with('\n') {
                        let _ = writeln!(out);
                    }
                    if p.truncated {
                        let _ = writeln!(out, "[diff truncated]");
                    }
                }
            }
        }
        BridgeOp::Send { .. } => {
            if let Ok(p) = serde_json::from_value::<BridgeSendPayload>(data) {
                if let Some(reply) = p.reply {
                    let _ = writeln!(
                        out,
                        "[Reply from task #{} \"{}\" | status={:?} | source={}]",
                        p.target.id,
                        p.target.name,
                        p.target.status,
                        p.reply_source.as_deref().unwrap_or("terminal")
                    );
                    if let Some(note) = p.note {
                        let _ = writeln!(out, "[Note: {note}]");
                    }
                    let _ = writeln!(out, "{reply}");
                } else {
                    let mode = if !p.submitted {
                        "inserted into input bar (not submitted)"
                    } else if p.queued_while_busy {
                        "queued on target AI screen (target was running)"
                    } else {
                        "sent and submitted"
                    };
                    let _ = writeln!(
                        out,
                        "Delivered to task #{} \"{}\" ({mode}).",
                        p.target.id, p.target.name
                    );
                }
            }
        }
        BridgeOp::Spawn { .. } => {
            if let Ok(p) = serde_json::from_value::<crate::fleet::BridgeSpawnPayload>(data) {
                let state_desc = if p.queue_position > 0 {
                    format!("{:?} (queue #{})", p.state, p.queue_position)
                } else {
                    format!("{:?}", p.state)
                };
                let _ = writeln!(
                    out,
                    "Spawned child worker #{} \"{}\" — state={} agent={} approval={} cwd={}{}",
                    p.task.id,
                    p.task.name,
                    state_desc,
                    p.agent,
                    p.inherited_approval,
                    p.task.cwd.as_deref().unwrap_or("-"),
                    p.branch
                        .as_deref()
                        .map(|b| format!(" [{b}]"))
                        .unwrap_or_default()
                );
                if let Some(v) = p.verify_cmd {
                    let _ = writeln!(out, "  verify gate: `{v}` (max_retries={})", p.max_retries);
                }
            }
        }
        BridgeOp::Inbox { .. } => {
            if let Ok(p) = serde_json::from_value::<crate::fleet::BridgeInboxPayload>(data) {
                if p.messages.is_empty() {
                    let _ = writeln!(
                        out,
                        "[Inbox for task #{} | 0 messages ({} total)]",
                        p.task_id, p.total_count
                    );
                } else {
                    let _ = writeln!(
                        out,
                        "[Inbox for task #{} | showing {} message(s), {} unread remaining]",
                        p.task_id,
                        p.messages.len(),
                        p.unread_remaining
                    );
                    for m in p.messages {
                        let br = m
                            .branch
                            .as_deref()
                            .map(|b| format!(" [{b}]"))
                            .unwrap_or_default();
                        let vf = m
                            .verify_status
                            .as_deref()
                            .map(|v| format!(" verify={v}"))
                            .unwrap_or_default();
                        let _ = writeln!(
                            out,
                            "--- [msg #{} | {} | from #{} \"{}\"{}{}] ---",
                            m.id,
                            m.kind.label(),
                            m.from_task_id,
                            m.from_task_name,
                            br,
                            vf
                        );
                        if let Some(ds) = m.diff_stat {
                            let _ = writeln!(out, "git: {ds}");
                        }
                        let _ = writeln!(out, "{}", m.summary);
                    }
                }
            }
        }
        BridgeOp::Report { .. } => {
            if let Ok(p) = serde_json::from_value::<crate::fleet::BridgeReportPayload>(data) {
                let _ = writeln!(
                    out,
                    "Reported to task #{} \"{}\" (inbox msg #{}).",
                    p.delivered_to_task_id, p.delivered_to_task_name, p.message_id
                );
            }
        }
        BridgeOp::Verify { .. } => {
            if let Ok(p) = serde_json::from_value::<crate::fleet::BridgeVerifyPayload>(data) {
                let verdict = if p.passed { "PASSED" } else { "FAILED" };
                let _ = writeln!(
                    out,
                    "[Verify {} | task #{} \"{}\" | cmd=`{}` | exit={:?} | {}ms]",
                    verdict, p.task.id, p.task.name, p.command, p.exit_code, p.duration_ms
                );
                if !p.output.is_empty() {
                    let _ = writeln!(out, "{}", p.output);
                }
            }
        }
        BridgeOp::SetStatus { .. } => {
            if let Ok(p) = serde_json::from_value::<crate::fleet::BridgeSetStatusPayload>(data) {
                match p.status_pill {
                    Some(s) => {
                        let _ = writeln!(out, "Task #{} status pill set to \"{s}\".", p.task_id);
                    }
                    None => {
                        let _ = writeln!(out, "Task #{} status pill cleared.", p.task_id);
                    }
                }
            }
        }
        BridgeOp::Cleanup { .. } => {
            if let Ok(p) = serde_json::from_value::<crate::fleet::BridgeCleanupPayload>(data) {
                if p.cleaned.is_empty() && p.skipped.is_empty() {
                    let _ = writeln!(out, "No matching completed child workers to clean up.");
                }
                for item in p.cleaned {
                    let wt = item
                        .worktree_removed
                        .as_deref()
                        .map(|w| format!(" worktree_removed={w}"))
                        .unwrap_or_default();
                    let br = item
                        .branch
                        .as_deref()
                        .map(|b| format!(" branch={b}(deleted={})", item.branch_deleted))
                        .unwrap_or_default();
                    let note = item
                        .note
                        .as_deref()
                        .map(|n| format!(" ({n})"))
                        .unwrap_or_default();
                    let _ = writeln!(
                        out,
                        "Cleaned worker #{} \"{}\"{}{}{}",
                        item.task_id, item.name, wt, br, note
                    );
                }
                for sk in p.skipped {
                    let _ = writeln!(out, "Skipped: {sk}");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static CFG_ENV_LOCK: Mutex<()> = Mutex::new(());

    struct IsolatedBridgeEnv {
        _guard: std::sync::MutexGuard<'static, ()>,
        _dir: tempfile::TempDir,
        prev: Option<String>,
    }

    impl IsolatedBridgeEnv {
        fn new() -> Self {
            let guard = CFG_ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
            let dir = tempfile::tempdir().expect("tempdir");
            let prev = std::env::var("VIBETERM_CONFIG_DIR").ok();
            std::env::set_var("VIBETERM_CONFIG_DIR", dir.path());
            invalidate_agent_bridge_cache();
            Self {
                _guard: guard,
                _dir: dir,
                prev,
            }
        }
    }

    impl Drop for IsolatedBridgeEnv {
        fn drop(&mut self) {
            match &self.prev {
                Some(v) => std::env::set_var("VIBETERM_CONFIG_DIR", v),
                None => std::env::remove_var("VIBETERM_CONFIG_DIR"),
            }
            invalidate_agent_bridge_cache();
        }
    }

    fn sample_tasks() -> Vec<BridgeTaskInfo> {
        vec![
            BridgeTaskInfo {
                id: 1,
                name: "前端商城".into(),
                is_self: true,
                status: TaskStatus::Running,
                agent: Some("claude".into()),
                cwd: Some("/Users/demo/dev/mall-web".into()),
                branch: Some("feat/cart".into()),
                last_output: None,
                parent_task_id: None,
                status_pill: None,
                verify_status: None,
                worker_phase: None,
                unread_inbox: 0,
            },
            BridgeTaskInfo {
                id: 2,
                name: "订单后端".into(),
                is_self: false,
                status: TaskStatus::Idle,
                agent: Some("codex".into()),
                cwd: Some("/Users/demo/dev/mall-api".into()),
                branch: Some("feat/order".into()),
                last_output: None,
                parent_task_id: None,
                status_pill: None,
                verify_status: None,
                worker_phase: None,
                unread_inbox: 0,
            },
            BridgeTaskInfo {
                id: 3,
                name: "支付网关".into(),
                is_self: false,
                status: TaskStatus::Idle,
                agent: Some("claude".into()),
                cwd: Some("/Users/demo/dev/pay-service".into()),
                branch: Some("main".into()),
                last_output: None,
                parent_task_id: None,
                status_pill: None,
                verify_status: None,
                worker_phase: None,
                unread_inbox: 0,
            },
        ]
    }

    #[test]
    fn resolve_target_by_title_id_substring_and_repo_folder() {
        let list = sample_tasks();
        // 精确中文标题
        assert_eq!(
            resolve_target_from_list(&list, "订单后端", Some(1))
                .unwrap()
                .id,
            2
        );
        // 显式 #id 与纯数字 id
        assert_eq!(
            resolve_target_from_list(&list, "#3", Some(1)).unwrap().id,
            3
        );
        assert_eq!(resolve_target_from_list(&list, "2", Some(1)).unwrap().id, 2);
        // 唯一标题子串
        assert_eq!(
            resolve_target_from_list(&list, "后端", Some(1)).unwrap().id,
            2
        );
        // 仓库目录名匹配
        assert_eq!(
            resolve_target_from_list(&list, "mall-api", Some(1))
                .unwrap()
                .id,
            2
        );
        // 不存在的目标应列出当前可用任务供 AI 自纠偏
        let err = resolve_target_from_list(&list, "不存在的窗口", Some(1)).unwrap_err();
        assert!(err.contains("订单后端") && err.contains("#2"), "err={err}");
    }

    #[test]
    fn cli_rejects_non_loopback_addr_before_connecting() {
        let args = vec!["list".to_string()];
        let env_fn = |k: &str| match k {
            "VIBETERM_BRIDGE_ADDR" => Some("8.8.8.8:9999".to_string()),
            "VIBETERM_BRIDGE_TOKEN" => Some("tok".to_string()),
            _ => None,
        };
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_cli_with_io(&args, &env_fn, &mut out, &mut err);
        assert_eq!(code, 1);
        let err_s = String::from_utf8_lossy(&err);
        assert!(
            err_s.contains("non-loopback"),
            "must reject external IP: {err_s}"
        );
    }

    /// 跨平台 RPC 测试(Windows / Linux / macOS 均运行,不依赖长驻交互式 ConPTY 子进程):
    /// 覆盖鉴权拒绝、`list --json`、`whoami`、自发拦截、`WaitingInput` 权限框禁写与 8 轮防死循环熔断。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bridge_rpc_auth_list_whoami_and_safety_guards() {
        let _iso = IsolatedBridgeEnv::new();
        let terminals = Arc::new(TerminalRegistry::new());
        let tasks = Arc::new(TaskRegistry::new());
        let detectors: DetectorMap = Arc::new(Mutex::new(HashMap::new()));

        let cwd = std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| ".".into());
        let task_a = tasks
            .create("前端A".into(), Some(cwd.clone()), None)
            .unwrap();
        let task_b = tasks
            .create("后端B".into(), Some(cwd.clone()), None)
            .unwrap();

        let fake_tid_b: TerminalId = 42;
        let det_b = Arc::new(Mutex::new(StatusDetector::new("sh")));
        detectors.lock().unwrap().insert(fake_tid_b, det_b.clone());
        tasks.attach_terminal(task_b, fake_tid_b).unwrap();
        tasks.bind_slot(task_b, 0, fake_tid_b).unwrap();

        let (bridge, listener) = BridgeHandle::bind_local().expect("bind bridge");
        let addr_str = bridge.addr().to_string();
        let token_str = bridge.token_for_scope(Some(task_a), Some(0));
        let ctx = Arc::new(BridgeContext {
            terminals: terminals.clone(),
            tasks: tasks.clone(),
            status_detectors: detectors.clone(),
            bridge: bridge.clone(),
            app_handle: None,
            on_tasks_dirty: None,
            spawn_task_pty: None,
        });
        let server_task = start_bridge_server(listener, ctx).expect("start server");

        let run_cli = |cli_args: &[&str], override_token: Option<&str>| -> (i32, String, String) {
            let owned: Vec<String> = cli_args.iter().map(|s| (*s).to_string()).collect();
            let tok = override_token.unwrap_or(&token_str).to_string();
            let addr_c = addr_str.clone();
            let task_a_s = task_a.to_string();
            std::thread::spawn(move || {
                let env_fn = |k: &str| match k {
                    "VIBETERM_BRIDGE_ADDR" => Some(addr_c.clone()),
                    "VIBETERM_BRIDGE_TOKEN" => Some(tok.clone()),
                    "VIBETERM_TASK_ID" => Some(task_a_s.clone()),
                    _ => None,
                };
                let mut out = Vec::new();
                let mut err = Vec::new();
                let code = run_cli_with_io(&owned, &env_fn, &mut out, &mut err);
                (
                    code,
                    String::from_utf8_lossy(&out).into_owned(),
                    String::from_utf8_lossy(&err).into_owned(),
                )
            })
            .join()
            .unwrap()
        };

        // 1) 错误 Token 必须被拒绝
        let (code, _, err) = run_cli(&["list"], Some("wrong-token"));
        assert_eq!(code, 1);
        assert!(err.contains("unauthorized"), "err={err}");

        // 2) `list --json` 与 `whoami` 能发现两个任务且标记前端A 为 self
        let (code, out, err) = run_cli(&["list", "--json"], None);
        assert_eq!(code, 0, "err={err}");
        let listed: Vec<BridgeTaskInfo> = serde_json::from_str(&out).expect("parse list json");
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().any(|t| t.name == "前端A" && t.is_self));
        assert!(listed.iter().any(|t| t.name == "后端B" && !t.is_self));

        let (code, out, _) = run_cli(&["whoami"], None);
        assert_eq!(code, 0);
        assert!(out.contains("前端A"));

        // 3) 向自身任务发消息必须报错拦截
        let (code, _, err) = run_cli(&["send", "前端A", "hello self"], None);
        assert_eq!(code, 2);
        assert!(err.contains("your own task"), "err={err}");

        // 4) 目标处于黄灯权限确认框(WaitingInput)时严禁自动写入(返回退出码 3)
        {
            let mut g = det_b.lock().unwrap();
            g.set_agent_rules(Some("claude"));
            let _ = g.feed(
                "Do you want to proceed?\n❯ 1. Yes\n  2. Yes, and don't ask again\n  3. No, and tell Claude what to do differently\n"
                    .as_bytes(),
            );
            assert_eq!(g.current(), TaskStatus::WaitingInput);
        }
        let (code, _, err) = run_cli(&["ask", "后端B", "should block"], None);
        assert_eq!(code, 3);
        assert!(err.contains("waiting_input"), "err={err}");

        // 5) 连续自动唤醒轮次熔断护栏 + 人工键入重置
        {
            let mut g = det_b.lock().unwrap();
            let _ = g.mark_user_input();
            let _ = g.feed(b"\x1b]133;D;0\x1b\\");
        }
        for _ in 0..MAX_AUTONOMOUS_ROUNDS {
            bridge.check_and_bump_round(Some(task_a), task_b).unwrap();
        }
        let (code, _, err) = run_cli(&["send", "后端B", "round 9 blocked"], None);
        assert_eq!(code, 3);
        assert!(err.contains("limit"), "err={err}");
        bridge.reset_rounds_for_terminal(&tasks, fake_tid_b);
        assert!(bridge.check_and_bump_round(Some(task_a), task_b).is_ok());

        server_task.abort();
    }

    /// 真实 PTY 闭环端到端测试(与 vibeterm-core/flows.rs 一致,交互式 PTY Drop 测试仅在 Unix 运行):
    /// 验证 `vibeterm ask "后端B" "..."` 自动投递上屏、等待命令完成并取回纯净应答。
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bridge_e2e_pty_ask_and_reply() {
        let _iso = IsolatedBridgeEnv::new();
        let terminals = Arc::new(TerminalRegistry::new());
        let tasks = Arc::new(TaskRegistry::new());
        let detectors: DetectorMap = Arc::new(Mutex::new(HashMap::new()));

        let cwd = std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| ".".into());
        let task_a = tasks
            .create("前端A".into(), Some(cwd.clone()), None)
            .unwrap();
        let task_b = tasks
            .create("后端B".into(), Some(cwd.clone()), None)
            .unwrap();

        struct DetectorSink {
            det: Arc<Mutex<StatusDetector>>,
        }
        impl vibeterm_pty::ChunkSink for DetectorSink {
            fn push(&self, chunk: Vec<u8>) {
                if let Ok(mut g) = self.det.lock() {
                    let _ = g.feed(&chunk);
                }
            }
        }

        let det_b = Arc::new(Mutex::new(StatusDetector::new("sh")));
        let tid_b = terminals
            .spawn(
                vibeterm_pty::SpawnOpts {
                    rows: 24,
                    cols: 120,
                    cwd: cwd.clone(),
                    command: "/bin/sh".into(),
                    args: vec![
                        "-c".into(),
                        "IFS= read -r line; printf 'PONG_FROM_B:%s\\n\\033]133;D;0\\033\\\\' \"$line\"; sleep 2"
                            .into(),
                    ],
                    env: vec![],
                },
                DetectorSink { det: det_b.clone() },
            )
            .expect("spawn target pty");
        detectors.lock().unwrap().insert(tid_b, det_b);
        tasks.attach_terminal(task_b, tid_b).unwrap();
        tasks.bind_slot(task_b, 0, tid_b).unwrap();

        let (bridge, listener) = BridgeHandle::bind_local().expect("bind bridge");
        let addr_str = bridge.addr().to_string();
        let token_str = bridge.token_for_scope(Some(task_a), Some(0));
        let ctx = Arc::new(BridgeContext {
            terminals: terminals.clone(),
            tasks: tasks.clone(),
            status_detectors: detectors.clone(),
            bridge: bridge.clone(),
            app_handle: None,
            on_tasks_dirty: None,
            spawn_task_pty: None,
        });
        let server_task = start_bridge_server(listener, ctx).expect("start server");

        let task_a_s = task_a.to_string();
        let (code, out, err) = std::thread::spawn(move || {
            let args = vec![
                "ask".to_string(),
                "后端B".to_string(),
                "check-order-schema".to_string(),
                "--timeout".to_string(),
                "10".to_string(),
            ];
            let env_fn = |k: &str| match k {
                "VIBETERM_BRIDGE_ADDR" => Some(addr_str.clone()),
                "VIBETERM_BRIDGE_TOKEN" => Some(token_str.clone()),
                "VIBETERM_TASK_ID" => Some(task_a_s.clone()),
                _ => None,
            };
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = run_cli_with_io(&args, &env_fn, &mut out, &mut err);
            (
                code,
                String::from_utf8_lossy(&out).into_owned(),
                String::from_utf8_lossy(&err).into_owned(),
            )
        })
        .join()
        .unwrap();

        assert_eq!(code, 0, "ask failed: err={err} out={out}");
        assert!(
            out.contains("PONG_FROM_B:") && out.contains("check-order-schema"),
            "expected clean reply from B, got: {out}"
        );

        server_task.abort();
        terminals.close_all();
    }

    #[test]
    fn submit_delay_clears_tui_paste_burst_windows() {
        assert_eq!(submit_delay_ms(true, 40), 240);
        assert_eq!(submit_delay_ms(true, 200), 240);
        assert_eq!(submit_delay_ms(true, 201), 300);
        assert_eq!(submit_delay_ms(false, 20), 300);
        assert_eq!(submit_delay_ms(false, 260), 300);
    }

    #[test]
    fn prepare_programmatic_input_prevents_stale_lookback_false_waiting() {
        let mut det = vibeterm_status::StatusDetector::new("zsh");
        det.set_agent_rules(Some("agy"));
        // 模拟工头在上一轮输出/读取子任务日志时 ring 尾部残留了信任菜单字样,随后本轮已正常结束回到 Idle
        let _ = det.feed(b"Child log: > Yes, I trust this folder\r\n");
        let _ = det.mark_user_input();
        let _ = det.feed(b"Foreman summary: quoted Yes, I trust this folder.\r\n");
        // 标题 spinner 停止或用户已应答回到 Idle(用 set_agent_rules 重挂模拟当前处于 Idle 但 ring 若残留文本的场景)
        let mut det2 = vibeterm_status::StatusDetector::new("zsh");
        det2.set_agent_rules(Some("agy"));
        let _ = det2.feed(b"\x1b]0;\xe2\xa0\x8b Working\x07");
        let _ = det2.feed(b"Log excerpt: Yes, I trust this folder\r\n\x1b]0;Idle\x07");
        let _ = det2.mark_user_input();
        let _ = det2.feed(b"\x1b]0;\xe2\xa0\x8b Finishing\x07");
        let _ = det2.feed(b"\x1b]0;Done\x07");
        assert_eq!(det2.current(), TaskStatus::Idle);

        // 注入唤醒文本前调用 prepare_programmatic_input 清空旧 ring:后续回显不得被 512B 回看窗口误判为黄灯
        det2.prepare_programmatic_input();
        let _ = det2.feed(b"[VibeTerm Fleet]: 4 unread inbox event(s). Run 'vibeterm inbox'.");
        assert_ne!(det2.current(), TaskStatus::WaitingInput);
    }

    #[test]
    fn live_transcript_blocks_premature_pty_silence_fallback() {
        // 已知 transcript-backed Agent 且观测到活跃 transcript 时, 即便模型静默思考 30s 也不得误回退
        assert!(!should_fallback_on_pty_silence(
            false, true, true, true, false, 30_000
        ));
        // transcript 尚未落盘/不可读时, 4s 静默仍不得提前截断; 满 8s 才允许降级
        assert!(!should_fallback_on_pty_silence(
            false, false, false, true, false, 4_000
        ));
        assert!(!should_fallback_on_pty_silence(
            false, false, false, true, false, 7_999
        ));
        assert!(should_fallback_on_pty_silence(
            false, false, false, true, false, 8_000
        ));
        // 非 transcript Agent(aider/shell 等)保持原有快速静默判定
        assert!(!should_fallback_on_pty_silence(
            true, false, false, true, false, 1_599
        ));
        assert!(should_fallback_on_pty_silence(
            true, false, false, true, false, 1_600
        ));
        assert!(!should_fallback_on_pty_silence(
            true, false, true, false, true, 2_399
        ));
        assert!(should_fallback_on_pty_silence(
            true, false, true, false, true, 2_400
        ));
        // 既无 marker 回显也无二次活动时一律不回退
        assert!(!should_fallback_on_pty_silence(
            true, false, false, false, true, 10_000
        ));
    }

    #[test]
    fn read_git_head_branch_fast_handles_repo_subdir_and_worktree_gitfile() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/feat/fleet-v1\n").unwrap();
        let sub = repo.join("crates/core/src");
        std::fs::create_dir_all(&sub).unwrap();
        assert_eq!(
            read_git_head_branch_fast(&sub).as_deref(),
            Some("feat/fleet-v1")
        );

        // Linked worktree: `.git` 为指向主仓库 `.git/worktrees/wt1` 的文本文件
        let wt_meta = repo.join(".git/worktrees/wt1");
        std::fs::create_dir_all(&wt_meta).unwrap();
        std::fs::write(wt_meta.join("HEAD"), "ref: refs/heads/vt/worker-7\n").unwrap();
        let wt_dir = tmp.path().join("wt1");
        std::fs::create_dir_all(&wt_dir).unwrap();
        std::fs::write(
            wt_dir.join(".git"),
            format!("gitdir: {}\n", wt_meta.display()),
        )
        .unwrap();
        assert_eq!(
            read_git_head_branch_fast(&wt_dir).as_deref(),
            Some("vt/worker-7")
        );

        // Detached HEAD -> None
        std::fs::write(
            repo.join(".git/HEAD"),
            "0123456789abcdef0123456789abcdef01234567\n",
        )
        .unwrap();
        assert!(read_git_head_branch_fast(&repo).is_none());
    }

    /// 军团全链路闭环集成测试(外部 Worktree 零污染创建 + `.env*` 水合 + `max_depth=1` 深度锁 +
    /// `--verify` 自动门禁 + `inbox` 结构化收取 + `set-status` / `report` / `verify` + `cleanup --done` 回收)。
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fleet_e2e_spawn_worktree_verify_inbox_and_cleanup() {
        let _iso = IsolatedBridgeEnv::new();

        // 1) 初始化真实临时 Git 仓库 + 未跟踪 `.env.local`
        let repo_tmp = tempfile::tempdir().unwrap();
        let repo_dir = repo_tmp.path().join("demo-app");
        std::fs::create_dir_all(&repo_dir).unwrap();
        for git_args in [
            &["init", "-b", "main"][..],
            &["config", "user.email", "test@vibeterm.local"][..],
            &["config", "user.name", "VibeTerm Test"][..],
        ] {
            let st = std::process::Command::new("git")
                .args(git_args)
                .current_dir(&repo_dir)
                .status()
                .unwrap();
            assert!(st.success());
        }
        std::fs::write(repo_dir.join("README.md"), "# Demo\n").unwrap();
        assert!(std::process::Command::new("git")
            .args(["add", "README.md"])
            .current_dir(&repo_dir)
            .status()
            .unwrap()
            .success());
        assert!(std::process::Command::new("git")
            .args(["commit", "-m", "init"])
            .current_dir(&repo_dir)
            .status()
            .unwrap()
            .success());
        // 未跟踪的本地环境变量文件:应被自动水合到外部 Worktree,且主仓库保持 0 新增污染
        std::fs::write(repo_dir.join(".env.local"), "API_PORT=9090\n").unwrap();

        let terminals = Arc::new(TerminalRegistry::new());
        let tasks = Arc::new(TaskRegistry::new());
        let detectors: DetectorMap = Arc::new(Mutex::new(HashMap::new()));

        let repo_cwd = repo_dir.to_string_lossy().into_owned();
        let foreman_id = tasks
            .create("主工头".into(), Some(repo_cwd.clone()), None)
            .unwrap();

        struct TestDetectorSink {
            det: Arc<Mutex<StatusDetector>>,
        }
        impl vibeterm_pty::ChunkSink for TestDetectorSink {
            fn push(&self, chunk: Vec<u8>) {
                if let Ok(mut g) = self.det.lock() {
                    let _ = g.feed(&chunk);
                }
            }
        }

        let terms_for_spawner = terminals.clone();
        let tasks_for_spawner = tasks.clone();
        let dets_for_spawner = detectors.clone();
        let spawner: PtySpawnFn = Arc::new(move |task_id, cwd| {
            let det = Arc::new(Mutex::new(StatusDetector::new("sh")));
            let tid = terms_for_spawner
                .spawn(
                    vibeterm_pty::SpawnOpts {
                        rows: 24,
                        cols: 120,
                        cwd: cwd.unwrap_or_else(|| ".".into()),
                        command: "/bin/sh".into(),
                        args: vec![],
                        env: vec![],
                    },
                    TestDetectorSink { det: det.clone() },
                )
                .map_err(|e| e.to_string())?;
            dets_for_spawner.lock().unwrap().insert(tid, det);
            tasks_for_spawner
                .attach_terminal(task_id, tid)
                .map_err(|e| e.to_string())?;
            tasks_for_spawner
                .bind_slot(task_id, 0, tid)
                .map_err(|e| e.to_string())?;
            Ok(tid)
        });

        let (bridge, listener) = BridgeHandle::bind_local().expect("bind bridge");
        let addr_str = bridge.addr().to_string();
        let ctx = Arc::new(BridgeContext {
            terminals: terminals.clone(),
            tasks: tasks.clone(),
            status_detectors: detectors.clone(),
            bridge: bridge.clone(),
            app_handle: None,
            on_tasks_dirty: None,
            spawn_task_pty: Some(spawner),
        });
        let monitor_task = crate::fleet::start_fleet_monitor(ctx.clone());
        let server_task = start_bridge_server(listener, ctx.clone()).expect("start server");

        let call_cli = |caller: TaskId, cli_args: Vec<String>| -> (i32, String, String) {
            let addr_c = addr_str.clone();
            let tok_c = bridge.token_for_scope(Some(caller), Some(0));
            let caller_s = caller.to_string();
            std::thread::spawn(move || {
                let env_fn = |k: &str| match k {
                    "VIBETERM_BRIDGE_ADDR" => Some(addr_c.clone()),
                    "VIBETERM_BRIDGE_TOKEN" => Some(tok_c.clone()),
                    "VIBETERM_TASK_ID" => Some(caller_s.clone()),
                    _ => None,
                };
                let mut out = Vec::new();
                let mut err = Vec::new();
                let code = run_cli_with_io(&cli_args, &env_fn, &mut out, &mut err);
                (
                    code,
                    String::from_utf8_lossy(&out).into_owned(),
                    String::from_utf8_lossy(&err).into_owned(),
                )
            })
            .join()
            .unwrap()
        };

        // 2) 工头派生子 Worker:自动建外部 Worktree + 水合 `.env.local` + 提交并通过 `--verify`
        let (code, spawn_out, spawn_err) = call_cli(
            foreman_id,
            vec![
                "spawn".into(),
                "--name".into(),
                "auth-worker".into(),
                "--agent".into(),
                "shell".into(),
                "--prompt".into(),
                "cp .env.local verified.txt && git add verified.txt && git commit -m 'worker commit'"
                    .into(),
                "--verify".into(),
                "grep -q 'API_PORT=9090' verified.txt".into(),
                "--json".into(),
            ],
        );
        assert_eq!(code, 0, "spawn failed: err={spawn_err} out={spawn_out}");
        let spawned: crate::fleet::BridgeSpawnPayload =
            serde_json::from_str(&spawn_out).expect("parse spawn json");
        let child_id = spawned.task.id;
        assert_eq!(spawned.task.parent_task_id, Some(foreman_id));
        let wt_path = PathBuf::from(spawned.worktree_path.as_ref().expect("worktree_path"));
        assert!(wt_path.is_dir());
        assert!(
            !wt_path.starts_with(&repo_dir),
            "worktree must live outside business repo: {}",
            wt_path.display()
        );
        // 主业务仓库内绝无 `.worktrees` 或 `.vibeterm` 污染
        assert!(!repo_dir.join(".worktrees").exists());
        assert!(!repo_dir.join(".vibeterm").exists());

        // 3) `max_depth = 1` 硬锁:子 Worker 再次 `spawn` 孙任务必须以退出码 2 被拒绝
        let (sub_code, _, sub_err) = call_cli(
            child_id,
            vec![
                "spawn".into(),
                "--name".into(),
                "grandchild".into(),
                "--agent".into(),
                "shell".into(),
                "--prompt".into(),
                "echo nope".into(),
            ],
        );
        assert_eq!(sub_code, 2);
        assert!(sub_err.contains("max_depth = 1"), "sub_err={sub_err}");

        // 3b) Token 作用域防伪造校验:即便子 Worker 在环境变量中把 VIBETERM_TASK_ID 篡改为父工头 ID,
        //     服务端仍严格以 scoped token 绑定的 child_id 判定身份并拦截越权 spawn / cleanup。
        {
            let addr_c = addr_str.clone();
            let child_tok = bridge.token_for_scope(Some(child_id), Some(0));
            let spoofed_foreman = foreman_id.to_string();
            let (sp_code, _, sp_err) = std::thread::spawn(move || {
                let env_fn = |k: &str| match k {
                    "VIBETERM_BRIDGE_ADDR" => Some(addr_c.clone()),
                    "VIBETERM_BRIDGE_TOKEN" => Some(child_tok.clone()),
                    "VIBETERM_TASK_ID" => Some(spoofed_foreman.clone()),
                    _ => None,
                };
                let mut out = Vec::new();
                let mut err = Vec::new();
                let code = run_cli_with_io(
                    &[
                        "spawn".into(),
                        "--name".into(),
                        "spoof".into(),
                        "--prompt".into(),
                        "echo no".into(),
                    ],
                    &env_fn,
                    &mut out,
                    &mut err,
                );
                (code, out, String::from_utf8_lossy(&err).into_owned())
            })
            .join()
            .unwrap();
            assert_eq!(sp_code, 2, "spoofed VIBETERM_TASK_ID must still be blocked");
            assert!(sp_err.contains("max_depth = 1"), "sp_err={sp_err}");
        }

        // 4) 子任务 `set-status` 与 `report`
        let (st_code, _, st_err) =
            call_cli(child_id, vec!["set-status".into(), "1/1 checks".into()]);
        assert_eq!(st_code, 0, "set-status err={st_err}");
        let (rep_code, _, rep_err) = call_cli(
            child_id,
            vec!["report".into(), "progress checkpoint".into()],
        );
        assert_eq!(rep_code, 0, "report err={rep_err}");

        // 5) 轮询等待后台 FleetMonitor 完成 `--verify` 并将 `worker_done` 投递进工头 Inbox
        let deadline = Instant::now() + Duration::from_secs(12);
        let mut saw_verified_done = false;
        while Instant::now() < deadline {
            let (ib_code, ib_out, _) = call_cli(
                foreman_id,
                vec!["inbox".into(), "--peek".into(), "--json".into()],
            );
            assert_eq!(ib_code, 0);
            let inbox: crate::fleet::BridgeInboxPayload =
                serde_json::from_str(&ib_out).expect("parse inbox");
            if inbox.messages.iter().any(|m| {
                m.from_task_id == child_id
                    && m.kind == crate::fleet::InboxEventKind::WorkerDone
                    && m.verify_status.as_deref() == Some("passed")
            }) {
                saw_verified_done = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        assert!(saw_verified_done, "expected verified worker_done in inbox");

        // 正式读取并消费 Inbox(unread 归零)
        let (ib_code, ib_out, _) = call_cli(foreman_id, vec!["inbox".into(), "--json".into()]);
        assert_eq!(ib_code, 0);
        let consumed: crate::fleet::BridgeInboxPayload = serde_json::from_str(&ib_out).unwrap();
        assert_eq!(consumed.unread_remaining, 0);
        assert!(consumed.messages.len() >= 2);

        // 6) 独立 `vibeterm verify` 命令:通过返回 0,失败返回退出码 4
        let (v_ok, _, _) = call_cli(
            foreman_id,
            vec![
                "verify".into(),
                format!("#{child_id}"),
                "--cmd".into(),
                "test -f verified.txt".into(),
            ],
        );
        assert_eq!(v_ok, 0);
        let (v_fail, _, _) = call_cli(
            foreman_id,
            vec![
                "verify".into(),
                format!("#{child_id}"),
                "--cmd".into(),
                "test -f nonexistent_file.xyz".into(),
            ],
        );
        assert_eq!(v_fail, 4);

        // 7) 保留自动水合的未改动 `.env.local` 在外部 Worktree 中(验证宿主不会把自带水合文件误判为未提交脏改动),
        //    把分支合并回主工头后测试 `vibeterm cleanup --done` 一键回收子任务、外部 Worktree 目录及已合并 `vt/*` 分支
        assert!(wt_path.join(".env.local").is_file());
        let worker_branch = spawned.branch.expect("worker branch");
        assert!(std::process::Command::new("git")
            .args(["merge", "--ff-only", &worker_branch])
            .current_dir(&repo_dir)
            .status()
            .unwrap()
            .success());

        let (cl_code, cl_out, cl_err) = call_cli(
            foreman_id,
            vec!["cleanup".into(), "--done".into(), "--json".into()],
        );
        assert_eq!(cl_code, 0, "cleanup err={cl_err} out={cl_out}");
        let cl_payload: crate::fleet::BridgeCleanupPayload = serde_json::from_str(&cl_out).unwrap();
        assert_eq!(cl_payload.cleaned.len(), 1);
        assert_eq!(cl_payload.cleaned[0].task_id, child_id);
        assert!(cl_payload.cleaned[0].branch_deleted);
        assert!(
            !wt_path.exists(),
            "external worktree directory must be removed"
        );
        assert!(tasks.task_dto(child_id).unwrap().is_none());

        monitor_task.abort();
        server_task.abort();
        terminals.close_all();
    }
}
