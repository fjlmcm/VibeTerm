//! 零侵入跨任务 AI 沟通桥接(`vibeterm` 内置 CLI + 本机回环鉴权 RPC)
//!
//! 设计要点(严守 CLAUDE.md 红线):
//! 1. **100% 零侵入**:绝不修改 `~/.claude`、`~/.codex` 或用户 shell dotfiles;平时 0 Prompt 注入、0 Token 占用。
//! 2. **自然语言自发现**:仅在子进程内存环境变量注入 `VIBETERM_TASK_NAME` / `VIBETERM_CLI_HINT` 并将内置 `vibeterm`
//!    包装脚本目录加入子进程 `PATH`。用户对窗口 A 的 AI 说「你去和 B(标题)窗口沟通」时,AI 探测环境变量即可通过
//!    `vibeterm list` / `vibeterm ask "B" "..."` 自动寻址、自动排队上屏并等回纯净回复。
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
/// 临时跨任务消息文件保留上限(FIFO 淘汰)。
const BRIDGE_MSG_MAX_FILES: usize = 64;
/// 单条 RPC 请求最大字节数(256KB)。
const MAX_REQ_LINE_BYTES: usize = 256 * 1024;
/// 默认 `--wait` 超时时间(秒)。
const DEFAULT_WAIT_TIMEOUT_SECS: u64 = 300;
/// `--wait` 允许的最大超时时间(秒)。
const MAX_WAIT_TIMEOUT_SECS: u64 = 1800;

/// 内部 CLI 包装脚本传入的哨兵参数:确保即使裸敲 `vibeterm` 或拼错子命令也走纯 CLI 模式,
/// 绝不误触发 `tauri_plugin_single_instance` 抢主窗口焦点。
pub(crate) const CLI_SENTINEL_FLAG: &str = "--__vt-cli";

/// 注入到终端子进程内存环境变量 `VIBETERM_AI_PROTOCOL` 的单行自描述跨任务沟通协议:
/// - **严格单行(无 `\n`)**:保证 AI 执行 `env | grep -iE 'vibe|term'` 时一行完整输出、不被 grep 截断后半段,省掉额外一次 `vibeterm --help` 调用;
/// - **平时 0 Token 占用**:CLI Agent 不会自动把宿主环境变量塞进系统提示词,仅在用户开口要求跨窗口沟通、AI 主动探测 `env` 时才被读取;
/// - **内嵌防乒乓约定**:明确告知调用方 `vibeterm ask` 会自动上屏入队并取回回复,无需让目标窗口反向回拨 `vibeterm send`。
pub(crate) const BRIDGE_AI_PROTOCOL_ENV: &str = "VibeTerm Cross-Task Protocol v1 | 1. Discover windows/tasks: `vibeterm list --json` (match peer by task title, #id, or repo folder; skip is_self=true) | 2. Ask & wait for clean reply: `vibeterm ask \"<title_or_#id>\" \"<concise context & question>\"` (auto-queues onto target screen and returns its reply; target just answers normally—do NOT ask target to call vibeterm back) | 3. Other ops: `vibeterm send \"<target>\" \"<msg>\"` (async), `vibeterm read \"<target>\"`, `vibeterm diff \"<target>\"` | 4. Safety: exit code 3 means target is at a human permission prompt (waiting_input) or hit the 8-round loop guard—stop and report to the user.";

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

pub(crate) struct BridgeHandle {
    addr: SocketAddr,
    token: String,
    bin_dir: Option<PathBuf>,
    cli_path: Option<PathBuf>,
    pair_rounds: Mutex<HashMap<(TaskId, TaskId), (u32, Instant)>>,
    msg_seq: AtomicU64,
}

pub(crate) struct BridgeContext {
    pub terminals: Arc<TerminalRegistry>,
    pub tasks: Arc<TaskRegistry>,
    pub status_detectors: DetectorMap,
    pub bridge: Arc<BridgeHandle>,
    pub on_tasks_dirty: Option<Arc<dyn Fn() + Send + Sync>>,
}

fn generate_random_token_hex() -> String {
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
    let mut out = String::with_capacity(64);
    for b in raw {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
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
pub(crate) fn ensure_bridge_cli_wrappers_for(exe_path: &Path) -> Option<(PathBuf, PathBuf)> {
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
        return Some((bin_dir, cmd_path));
    }

    #[cfg(not(windows))]
    {
        Some((bin_dir, sh_path))
    }
}

impl BridgeHandle {
    /// 同步绑定本机 `127.0.0.1:0` 随机高端口并初始化 CLI 包装脚本。
    /// 返回 `(Arc<BridgeHandle>, std::net::TcpListener)`;随后在异步运行时内调 [`start_bridge_server`]。
    pub(crate) fn bind_local() -> std::io::Result<(Arc<Self>, std::net::TcpListener)> {
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        std_listener.set_nonblocking(true)?;
        let addr = std_listener.local_addr()?;
        let token = generate_random_token_hex();
        let (bin_dir, cli_path) = std::env::current_exe()
            .ok()
            .and_then(|exe| ensure_bridge_cli_wrappers_for(&exe))
            .map(|(b, c)| (Some(b), Some(c)))
            .unwrap_or((None, None));
        let handle = Arc::new(Self {
            addr,
            token,
            bin_dir,
            cli_path,
            pair_rounds: Mutex::new(HashMap::new()),
            msg_seq: AtomicU64::new(1),
        });
        Ok((handle, std_listener))
    }

    pub(crate) fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    pub(crate) fn bin_dir(&self) -> Option<&Path> {
        self.bin_dir.as_deref()
    }

    pub(crate) fn cli_path(&self) -> Option<&Path> {
        self.cli_path.as_deref()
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

    fn next_marker(&self) -> String {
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
    Ok(tokio::spawn(async move {
        loop {
            let Ok((stream, peer)) = listener.accept().await else {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            };
            if !peer.ip().is_loopback() {
                continue;
            }
            let ctx_clone = ctx.clone();
            tokio::spawn(async move {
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

async fn dispatch_request(req: BridgeRequest, ctx: &BridgeContext) -> BridgeResponse {
    if !constant_time_eq(&req.token, ctx.bridge.token()) {
        return BridgeResponse::err(1, "unauthorized: invalid VibeTerm bridge token");
    }
    if !agent_bridge_enabled() {
        return BridgeResponse::err(
            1,
            "Cross-Task AI Bridge is currently disabled in VibeTerm Settings → Terminal.",
        );
    }

    let caller_task_id = resolve_caller_task_id(ctx, req.caller_task_id, req.caller_slot_id);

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
fn pick_target_terminal(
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

fn live_cwd_for_task(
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

fn live_terminal_status(ctx: &BridgeContext, tid: TerminalId, fallback: TaskStatus) -> TaskStatus {
    let det = ctx
        .status_detectors
        .lock()
        .ok()
        .and_then(|m| m.get(&tid).cloned());
    if let Some(d) = det {
        if let Ok(mut guard) = d.lock() {
            let _ = guard.tick();
            return guard.current();
        }
    }
    fallback
}

async fn collect_task_infos(
    ctx: &BridgeContext,
    caller_task_id: Option<TaskId>,
) -> Vec<BridgeTaskInfo> {
    let Ok(list) = ctx.tasks.list() else {
        return Vec::new();
    };
    let need_proc_scan = list
        .iter()
        .any(|d| d.agent_kind.is_none() && !d.terminal_ids.is_empty());
    let procs = if need_proc_scan {
        tokio::task::spawn_blocking(vibeterm_status::ProcessTable::snapshot)
            .await
            .ok()
    } else {
        None
    };

    let mut out = Vec::with_capacity(list.len());
    for dto in list {
        let picked = pick_target_terminal(ctx, &dto, procs.as_ref());
        let primary_tid = picked.as_ref().map(|(tid, _)| *tid);
        let agent = picked.and_then(|(_, k)| k);
        let cwd = live_cwd_for_task(ctx, &dto, primary_tid);
        let branch = match dto.worktree.as_ref().and_then(|w| w.branch.clone()) {
            Some(b) => Some(b),
            None => match cwd.as_deref().and_then(crate::safe_cwd) {
                Some(path) => vibeterm_git::worktree_status(&path)
                    .await
                    .ok()
                    .and_then(|s| s.branch),
                None => None,
            },
        };
        let status = match primary_tid {
            Some(tid) => {
                let term_st = live_terminal_status(ctx, tid, dto.status);
                if term_st == TaskStatus::WaitingInput || dto.status == TaskStatus::WaitingInput {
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
            ctx.terminals.most_recent_tail(&dto.terminal_ids)
        };
        out.push(BridgeTaskInfo {
            id: dto.id,
            name: dto.name,
            is_self: caller_task_id == Some(dto.id),
            status,
            agent,
            cwd,
            branch,
            last_output,
        });
    }
    out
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

fn clean_terminal_lines(raw_bytes: &[u8], max_lines: usize, skip_marker: Option<&str>) -> String {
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
fn write_bridge_message_file(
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
            "[{sender_header}]: {first_line} ... (Full message saved at {clean_path} — please read that file and respond)"
        );
        (sanitize_single_line_for_pty(&line), Some(clean_path))
    } else {
        let line = format!("[{sender_header}]: {trimmed_msg}");
        (sanitize_single_line_for_pty(&line), None)
    };

    let was_busy = live_status == TaskStatus::Running || target_info.status == TaskStatus::Running;
    let baseline_bytes = ctx
        .terminals
        .total_bytes(target_tid)
        .map_err(|e| (1, format!("target terminal unavailable: {e}")))?;

    let bracketed = ctx
        .status_detectors
        .lock()
        .ok()
        .and_then(|m| m.get(&target_tid).cloned())
        .and_then(|d| d.lock().ok().map(|g| g.bracketed_paste_enabled()))
        .unwrap_or(false);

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

    if submit {
        // 留 60ms 让 Ink / Crossterm TUI 将粘贴文本提交进输入态,随后单独下发 CR 触发上屏/入队
        tokio::time::sleep(Duration::from_millis(60)).await;
        if live_terminal_status(ctx, target_tid, TaskStatus::Idle) == TaskStatus::WaitingInput {
            return Err((
                3,
                format!(
                    "target task \"{}\" entered waiting_input right before submit; left text unsubmitted in input bar for safety",
                    target_info.name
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
        let terminals_for_cr = ctx.terminals.clone();
        tokio::task::spawn_blocking(move || terminals_for_cr.write(target_tid, b"\r"))
            .await
            .map_err(|e| (1, format!("pty submit join error: {e}")))?
            .map_err(|e| (1, format!("pty submit failed: {e}")))?;
    }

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

        let (det_status, idle_by_osc, since_chunk_ms) = {
            let det = ctx
                .status_detectors
                .lock()
                .ok()
                .and_then(|m| m.get(&term_id).cloned());
            match det {
                Some(d) => match d.lock() {
                    Ok(mut g) => {
                        if let Some(new_s) = g.tick() {
                            let epoch = g.epoch();
                            let by_osc = g.idle_by_osc();
                            if ctx
                                .tasks
                                .update_terminal_status_with_epoch(term_id, new_s, by_osc, epoch)
                                .ok()
                                .flatten()
                                .is_some()
                            {
                                if let Some(cb) = &ctx.on_tasks_dirty {
                                    cb();
                                }
                            }
                        }
                        (g.current(), g.idle_by_osc(), g.since_last_chunk_ms())
                    }
                    Err(_) => (TaskStatus::Idle, false, 0),
                },
                None => (TaskStatus::Idle, false, 0),
            }
        };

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
                if r.saw_marker && r.turn_done && !r.text.trim().is_empty() {
                    return Ok(("transcript".into(), r.text, TaskStatus::Idle, None));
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
            // 非 JSONL Agent 或 transcript 未命中的回退路径:静默稳定后返回去 ANSI 输出
            let settle_ms: u128 = if was_busy { 2400 } else { 1600 };
            let ready = if is_non_transcript {
                (saw_second_activity || saw_marker_in_pty) && since_chunk_ms >= settle_ms
            } else {
                // Claude/Codex 若处于自定义目录/未落标准 JSONL 的罕见降级:要求更长静默窗口(4s)
                (saw_second_activity || saw_marker_in_pty) && since_chunk_ms >= 4000
            };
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
            | "wait" | "diff" | "help" | "--help" | "-h" | "--version" | "-V",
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
        return if resp.ok { 0 } else { resp.exit_code.max(1) };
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
    0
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
        other => Err(format!("unknown subcommand '{other}'")),
    }
}

fn format_human_output(op: &BridgeOp, data: serde_json::Value, out: &mut dyn Write) {
    match op {
        BridgeOp::List => {
            if let Ok(items) = serde_json::from_value::<Vec<BridgeTaskInfo>>(data) {
                for t in items {
                    let self_mark = if t.is_self { " (self)" } else { "" };
                    let agent = t.agent.as_deref().unwrap_or("shell");
                    let cwd = t.cwd.as_deref().unwrap_or("-");
                    let branch = t
                        .branch
                        .as_deref()
                        .map(|b| format!(" [{b}]"))
                        .unwrap_or_default();
                    let _ = writeln!(
                        out,
                        "#{} \"{}\" — status={:?} agent={} cwd={}{}{}",
                        t.id, t.name, t.status, agent, cwd, branch, self_mark
                    );
                }
            }
        }
        BridgeOp::Whoami => {
            if let Ok(t) = serde_json::from_value::<BridgeTaskInfo>(data) {
                let _ = writeln!(
                    out,
                    "#{} \"{}\" (agent={}, status={:?}, cwd={})",
                    t.id,
                    t.name,
                    t.agent.as_deref().unwrap_or("shell"),
                    t.status,
                    t.cwd.as_deref().unwrap_or("-")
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
    fn ai_protocol_env_is_single_line_for_grep_discovery() {
        assert!(!BRIDGE_AI_PROTOCOL_ENV.contains('\n'));
        assert!(!BRIDGE_AI_PROTOCOL_ENV.contains('\r'));
        assert!(!BRIDGE_AI_PROTOCOL_ENV.contains('\0'));
        assert!(BRIDGE_AI_PROTOCOL_ENV.contains("vibeterm list --json"));
        assert!(BRIDGE_AI_PROTOCOL_ENV.contains("vibeterm ask"));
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
        let token_str = bridge.token().to_string();
        let ctx = Arc::new(BridgeContext {
            terminals: terminals.clone(),
            tasks: tasks.clone(),
            status_detectors: detectors.clone(),
            bridge: bridge.clone(),
            on_tasks_dirty: None,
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
        let token_str = bridge.token().to_string();
        let ctx = Arc::new(BridgeContext {
            terminals: terminals.clone(),
            tasks: tasks.clone(),
            status_detectors: detectors.clone(),
            bridge: bridge.clone(),
            on_tasks_dirty: None,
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
}
