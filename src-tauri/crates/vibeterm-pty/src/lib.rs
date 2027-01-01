//! PTY 抽象层
//!
//! 设计要点:
//!   - 每 PTY 1 个专属 std 阻塞 read 线程,chunk 通过用户提供的 sink 推出
//!   - read 用 try_clone_reader,write 走 take_writer + Mutex<Box<dyn Write>>
//!   - 字节级原样写入,Bracketed Paste 由上层包裹
//!   - 子进程退出 → child.wait → 通过 sink 推 EOF 标记,上层决定关 panel
//!   - 关闭顺序(unix):置 closing(读线程转为 try_wait + 读空)→ killpg SIGHUP 整个进程组
//!     → 500ms → killpg SIGKILL
//!
//! 本 crate 不知道 Tauri,不依赖 IPC schema。chunk sink 是注入的 trait,
//! 上层(vibeterm-core / src-tauri main.rs)负责把 sink 绑到 Tauri Channel<Vec<u8>>。

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use portable_pty::{native_pty_system, CommandBuilder, PtySize};

/// PTY chunk 消费者抽象。
///
/// 实现需在多线程下安全(Send + Sync,因为读线程持有 Arc<Self>)。
pub trait ChunkSink: Send + Sync + 'static {
    fn push(&self, chunk: Vec<u8>);
    /// PTY EOF / read 错误时调用。可不实现(noop)。
    fn finish(&self, _info: ExitInfo) {}
}

/// 子进程退出信息。
///
/// `signal` 是 portable-pty 提供的信号名(unix 上为 `strsignal` 结果,如 "Killed"/
/// "Terminated";非数字编号),正常退出为 `None`。用于区分「正常退出」与「被信号杀死」。
#[derive(Debug, Clone)]
pub struct ExitInfo {
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
}

/// Spawn 参数(与 IPC schema 解耦 — 由 core 层做转换)。
#[derive(Debug, Clone)]
pub struct SpawnOpts {
    pub rows: u16,
    pub cols: u16,
    pub cwd: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

#[derive(thiserror::Error, Debug)]
pub enum PtyError {
    #[error("openpty: {0}")]
    OpenPty(String),
    #[error("spawn: {0}")]
    Spawn(String),
    #[error("resize: {0}")]
    Resize(String),
    #[error("lock poisoned: {0}")]
    Lock(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

/// Sink subscription id —— `add_sink` 返回,`remove_sink` 用
pub type SinkId = u64;

struct SinkEntry {
    id: SinkId,
    sink: Arc<dyn ChunkSink>,
    /// 单 sink 串行门锁: 保证 add_sink 历史回放先于实时 chunk / finish 到达该 sink,
    /// 且回调在全局 sinks 锁外执行, 慢 sink 不阻塞其它 sink 或 remove_sink。
    gate: Mutex<()>,
}

struct SinkState {
    entries: Vec<Arc<SinkEntry>>,
    /// 读线程收口后记录的退出信息: EOF 后再 add_sink 仍能立即收到 finish(info)。
    finished: Option<ExitInfo>,
}

type SharedSinks = Arc<Mutex<SinkState>>;
type SharedWriter = Arc<Mutex<Box<dyn Write + Send>>>;
type SharedMaster = Arc<Mutex<Box<dyn portable_pty::MasterPty + Send>>>;
type SharedKiller = Arc<Mutex<Box<dyn portable_pty::ChildKiller + Send + Sync>>>;

const DEFAULT_ROWS: u16 = 24;
const DEFAULT_COLS: u16 = 80;
/// 上限远低于 i16::MAX, 防止超大终端尺寸在 ConPTY / ioctl 层溢出。
const MAX_PTY_DIM: u16 = 1000;

/// scrollback ring buffer + 单调递增总输出字节计数(供跨任务读取新增输出切片)。
/// 上限按字节(256KB 默认 ≈ 1000 行 80 列)。read 线程 fanout 后 push,
/// `add_sink` 时回放给新订阅,修复浮窗 reparent scrollback 丢失。
const SCROLLBACK_CAP: usize = 256 * 1024;

struct ScrollbackState {
    buf: std::collections::VecDeque<u8>,
    total_bytes: u64,
}

type Scrollback = Arc<Mutex<ScrollbackState>>;

fn invoke_sink_push(sink: &Arc<dyn ChunkSink>, chunk: Vec<u8>) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sink.push(chunk))).is_err() {
        tracing::warn!("chunk sink panicked in push");
    }
}

fn invoke_sink_finish(sink: &Arc<dyn ChunkSink>, info: ExitInfo) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sink.finish(info))).is_err() {
        tracing::warn!("chunk sink panicked in finish");
    }
}

/// 跳过 scrollback 开头可能残留的半截 UTF-8 / 行 / ANSI 转义前缀,
/// 保证回放永远从干净边界开始。
fn align_scrollback_start(sb: &mut std::collections::VecDeque<u8>) {
    // 1) 跳过截断产生的 UTF-8 续字节 (10xxxxxx)
    while let Some(&b) = sb.front() {
        if (b & 0xC0) == 0x80 {
            sb.pop_front();
        } else {
            break;
        }
    }
    // 2) 若前 4KB 内有换行符,推进到首个 '\n' 之后,保证从完整行起头(不落进半截 ANSI/OSC)
    const MAX_LINE_SCAN: usize = 4096;
    let scan_limit = sb.len().min(MAX_LINE_SCAN);
    if let Some(nl_pos) = sb.iter().take(scan_limit).position(|&b| b == b'\n') {
        sb.drain(..=nl_pos);
        return;
    }
    // 3) 无换行符时: 若前 4KB 内有 ESC(0x1B), 推进至首个 ESC 边界, 避免从半截转义参数起头
    if let Some(esc_pos) = sb.iter().take(scan_limit).position(|&b| b == 0x1B) {
        if esc_pos > 0 {
            sb.drain(..esc_pos);
        }
        return;
    }
    // 4) 无换行也无后续 ESC 时: 检查开头是否明显是被截断的 CSI 序列残片(如 `[38;5;196m` 或 `;5;196m`)
    if let Some(end_idx) = leading_torn_csi_end(sb) {
        sb.drain(..=end_idx);
    }
}

/// 检测 scrollback 头部是否为被切断的 CSI 残片(缺少前导 0x1B):
/// 形如 `[` + 参数字节(0x30..=0x3F) + 终结字节(0x40..=0x7E),
/// 或含 `;` 的参数字节(0x30..=0x3F) + 终结字节(0x40..=0x7E), 上限 64 字节。
fn leading_torn_csi_end(sb: &std::collections::VecDeque<u8>) -> Option<usize> {
    let limit = sb.len().min(64);
    if limit < 2 {
        return None;
    }
    let mut i = 0;
    let has_bracket = sb[0] == b'[';
    if has_bracket {
        i = 1;
    }
    let mut has_semi = false;
    while i < limit && (0x30..=0x3F).contains(&sb[i]) {
        if sb[i] == b';' {
            has_semi = true;
        }
        i += 1;
    }
    while i < limit && (0x20..=0x2F).contains(&sb[i]) {
        i += 1;
    }
    if i < limit && (0x40..=0x7E).contains(&sb[i]) && (has_bracket || has_semi) {
        Some(i)
    } else {
        None
    }
}

/// 先裁剪多余旧字节再追加新 chunk, 防止 `VecDeque` 因临时越界而把容量翻倍到 2*cap。
fn push_scrollback(sb: &mut std::collections::VecDeque<u8>, chunk: &[u8], cap: usize) {
    if cap == 0 || chunk.is_empty() {
        return;
    }
    if chunk.len() >= cap {
        sb.clear();
        sb.extend(&chunk[chunk.len() - cap..]);
        align_scrollback_start(sb);
        return;
    }
    let total = sb.len() + chunk.len();
    if total > cap {
        sb.drain(..(total - cap));
        sb.extend(chunk.iter().copied());
        align_scrollback_start(sb);
    } else {
        sb.extend(chunk.iter().copied());
    }
}

/// 把 scrollback 裁剪到 <= cap 字节,并对齐到合法 UTF-8 / 行 / 转义序列边界,
/// 避免回放开头出现截断的多字节 UTF-8 或半截 ANSI 转义序列。
#[cfg(test)]
fn trim_scrollback(sb: &mut std::collections::VecDeque<u8>, cap: usize) {
    if sb.len() <= cap {
        return;
    }
    let excess = sb.len() - cap;
    sb.drain(..excess);
    align_scrollback_start(sb);
}

#[cfg(unix)]
fn valid_pgid(pid: u32) -> Option<libc::pid_t> {
    libc::pid_t::try_from(pid).ok().filter(|&p| p > 1)
}

#[cfg(unix)]
fn reap_child_blocking(pid: libc::pid_t) {
    loop {
        // SAFETY: pid > 1, 属本进程尚未 wait 的子进程; EINTR 时重试保证收尸完成。
        let ret = unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) };
        if ret < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        break;
    }
}

/// `Terminal::spawn` 中途失败守卫: `spawn_command` 成功之后若后续任意 `?` / 线程创建失败,
/// 自动强杀并回收子进程, 防止僵尸或孤儿进程泄漏。
struct SpawnChildGuard {
    child_pid: Option<u32>,
    killer: Option<Box<dyn portable_pty::ChildKiller + Send + Sync>>,
}

impl SpawnChildGuard {
    fn disarm(&mut self) {
        self.child_pid = None;
        self.killer = None;
    }
}

impl Drop for SpawnChildGuard {
    fn drop(&mut self) {
        if self.child_pid.is_none() && self.killer.is_none() {
            return;
        }
        #[cfg(unix)]
        if let Some(pgid) = self.child_pid.and_then(valid_pgid) {
            // SAFETY: child 尚未移交且未被 wait, pgid > 1 为本进程子进程组。
            unsafe { libc::killpg(pgid, libc::SIGKILL) };
            reap_child_blocking(pgid);
            return;
        }
        if let Some(mut k) = self.killer.take() {
            let _ = k.kill();
        }
    }
}

/// Windows ConPTY 进程树清理句柄: 启用 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`,
/// Terminal Drop 关闭该 HANDLE 时由内核一次性终结整个子进程树。
#[cfg(windows)]
struct WinJobObject(windows_sys::Win32::Foundation::HANDLE);

// SAFETY: Win32 Job Object HANDLE 是内核对象句柄, 可跨线程安全转移/共享,
// 仅在唯一所有者 Drop 时调用一次 CloseHandle。
#[cfg(windows)]
unsafe impl Send for WinJobObject {}
#[cfg(windows)]
unsafe impl Sync for WinJobObject {}

#[cfg(windows)]
impl Drop for WinJobObject {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: self.0 由 CreateJobObjectW 返回且尚未关闭。
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }
}

#[cfg(windows)]
fn attach_win_job_object(pid: u32) -> Option<WinJobObject> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    };

    // SAFETY: 传入 null 安全属性与 null 名称创建匿名 Job Object。
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job.is_null() {
        tracing::warn!(pid, "CreateJobObjectW failed");
        return None;
    }
    // SAFETY: JOBOBJECT_EXTENDED_LIMIT_INFORMATION 为纯数值 C 结构体, 全零初始化合法。
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    let set_ok = unsafe {
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if set_ok == 0 {
        tracing::warn!(pid, "SetInformationJobObject failed");
        // SAFETY: job 为有效非空句柄。
        unsafe { CloseHandle(job) };
        return None;
    }
    // SAFETY: 仅申请 AssignProcessToJobObject 所需的最小权限。
    let proc_handle = unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid) };
    if proc_handle.is_null() {
        tracing::warn!(pid, "OpenProcess failed for Job Object assignment");
        // SAFETY: job 为有效非空句柄。
        unsafe { CloseHandle(job) };
        return None;
    }
    // SAFETY: job 与 proc_handle 均为有效句柄。
    let assign_ok = unsafe { AssignProcessToJobObject(job, proc_handle) };
    // SAFETY: 立即释放临时进程句柄, Job Object 内部仍引用目标进程。
    unsafe { CloseHandle(proc_handle) };
    if assign_ok == 0 {
        // 受限嵌套 Job 宿主上允许优雅降级, 回退到 portable-pty killer
        tracing::warn!(
            pid,
            "AssignProcessToJobObject failed, falling back to killer"
        );
        // SAFETY: job 为有效非空句柄。
        unsafe { CloseHandle(job) };
        return None;
    }
    Some(WinJobObject(job))
}

fn clamp_spawn_dims(rows: u16, cols: u16) -> (u16, u16) {
    let rows = if rows == 0 {
        DEFAULT_ROWS
    } else {
        rows.clamp(1, MAX_PTY_DIM)
    };
    let cols = if cols == 0 {
        DEFAULT_COLS
    } else {
        cols.clamp(1, MAX_PTY_DIM)
    };
    (rows, cols)
}

fn is_valid_env_entry(key: &str, value: &str) -> bool {
    !key.is_empty() && !key.contains('=') && !key.contains('\0') && !value.contains('\0')
}

/// 一个活的 PTY + 子进程句柄。Drop 时强 kill。
pub struct Terminal {
    /// Windows Job Object 必须声明在 `master` 之前: 即使 Drop 早退或 unwind,
    /// 字段逆序/声明序 drop 也保证先关闭 Job Object 杀净子进程树, 再让 `master`
    /// 调用同步的 `ClosePseudoConsole`。
    #[cfg(windows)]
    _win_job: Option<WinJobObject>,
    writer: SharedWriter,
    master: SharedMaster,
    /// 持有 child killer 以便强 kill;实际 wait 在 read 线程内
    killer: SharedKiller,
    /// 多 sink 订阅(per-Web-window 一个)
    sinks: SharedSinks,
    next_sink_id: Arc<Mutex<SinkId>>,
    /// 回滚缓冲(用于 add_sink 时回放给新订阅者)
    scrollback: Scrollback,
    /// shell 进程 pid。用于扫前台进程识别 agent。
    /// portable-pty 的 process_id() 在 unix 返回 Some(pid)。
    child_pid: Option<u32>,
    /// 串行化「child.try_wait() 收尸置位」与「Drop / pty-kill 检查并 killpg」:
    /// 已收尸(*reaped == true)的 pid 可能立刻被系统复用,绝不再对其发信号。
    reaped_lock: Arc<Mutex<bool>>,
    /// Drop 置位 → 读线程进入收口模式(unix):非阻塞 try_wait 子进程 + 读空 master,
    /// 子进程一退出就结束(≤200ms 轮询)。没有它,逃出进程组的后代(交互 shell 有
    /// job control,`nohup x & disown` 的进程自成一组)仍持 slave fd,master read 永不
    /// EOF,读线程 / master fd / sinks 链每关一个终端泄漏一份。
    closing: Arc<AtomicBool>,
    /// 最近一次实际下发的 (rows, cols)。resize 幂等守卫:尺寸没变就跳过 TIOCSWINSZ,
    /// 避免普通切任务/返回可见时多余的 SIGWINCH 让 TUI agent 白白重绘。
    /// 初始 (0,0) 保证 spawn 后首次 resize 必定生效。
    last_size: Arc<Mutex<(u16, u16)>>,
}

impl Terminal {
    /// 启动 PTY + 子进程 + read 线程;initial_sink 自动注册为第一个订阅者
    pub fn spawn<S: ChunkSink>(opts: SpawnOpts, initial_sink: S) -> Result<Self, PtyError> {
        let (rows, cols) = clamp_spawn_dims(opts.rows, opts.cols);
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| PtyError::OpenPty(e.to_string()))?;

        let mut cmd = CommandBuilder::new(&opts.command);
        for a in &opts.args {
            cmd.arg(a);
        }
        cmd.cwd(&opts.cwd);
        for (k, v) in &opts.env {
            if !is_valid_env_entry(k, v) {
                tracing::warn!(key = %k, "ignoring invalid PTY env entry");
                continue;
            }
            cmd.env(k, v);
        }

        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| PtyError::Spawn(e.to_string()))?;

        let child_pid = child.process_id();
        let mut child_guard = SpawnChildGuard {
            child_pid,
            killer: Some(child.clone_killer()),
        };

        // slave 在 spawn 后立即 drop(防 fd 泄漏)
        drop(pair.slave);

        #[cfg(windows)]
        let win_job = child_pid.and_then(attach_win_job_object);

        // unix:自己 dup 一个 master fd 当读端,拿得到 raw fd 才能 poll + closing 检查。
        // Windows:沿用 portable-pty reader(ConPTY 无 poll,Drop 后靠 ConPTY 关闭收口)。
        #[cfg(unix)]
        let reader = {
            let raw = pair
                .master
                .as_raw_fd()
                .ok_or_else(|| PtyError::Spawn("master as_raw_fd".into()))?;
            // SAFETY: raw 属于仍存活的 pair.master;仅借用来 dup 出独立 OwnedFd(cloexec)。
            let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(raw) }.try_clone_to_owned()?;
            std::fs::File::from(fd)
        };
        #[cfg(not(unix))]
        let reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| PtyError::Spawn(format!("try_clone_reader: {e}")))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| PtyError::Spawn(format!("take_writer: {e}")))?;
        let killer = child.clone_killer();
        let reaped_lock = Arc::new(Mutex::new(false));
        let reaped_lock_for_read = reaped_lock.clone();
        let closing = Arc::new(AtomicBool::new(false));
        let closing_for_read = closing.clone();

        // 多 sink:初始 sink 进 vec
        let initial_entry = Arc::new(SinkEntry {
            id: 0,
            sink: Arc::new(initial_sink),
            gate: Mutex::new(()),
        });
        let sinks: SharedSinks = Arc::new(Mutex::new(SinkState {
            entries: vec![initial_entry],
            finished: None,
        }));
        let sinks_for_read = sinks.clone();
        // scrollback
        let scrollback: Scrollback = Arc::new(Mutex::new(ScrollbackState {
            buf: std::collections::VecDeque::with_capacity(SCROLLBACK_CAP),
            total_bytes: 0,
        }));
        let scrollback_for_read = scrollback.clone();

        // 阻塞 read 线程 — fan-out chunk 到所有 sinks + 追加 scrollback
        let read_thread = std::thread::Builder::new()
            .name("pty-read".to_string())
            .spawn(move || {
                let mut reader = reader;
                let mut buf = [0u8; 8192];
                // closing 后由 try_wait 抢先拿到的退出状态(此时不再阻塞 wait)
                #[cfg(unix)]
                let mut early_status = None;
                #[cfg(not(unix))]
                let early_status: Option<portable_pty::ExitStatus> = None;
                loop {
                    let closing = closing_for_read.load(Ordering::SeqCst);
                    // unix:closing 后转为「非阻塞等子进程退出 + 继续读空 master(丢弃)」。
                    // 不能停读:关最后一个 slave fd 的进程会在 ttywait 里等 master 把 outq
                    // 读空(XNU ptsclose→ttywflush),停读 + 阻塞 wait() 会互相等死。
                    // 逃出进程组、仍持 slave 的后代不会给 EOF,所以退出条件是 try_wait。
                    #[cfg(unix)]
                    {
                        if closing {
                            let mut reaped = reaped_lock_for_read
                                .lock()
                                .unwrap_or_else(|p| p.into_inner());
                            match child.try_wait() {
                                Ok(Some(status)) => {
                                    *reaped = true;
                                    early_status = Some(status);
                                    break;
                                }
                                Ok(None) => {}
                                Err(e) => {
                                    tracing::warn!(error = %e, "child.try_wait failed");
                                    break;
                                }
                            }
                        }
                        if !poll_readable(&reader) {
                            continue; // 200ms 超时,回到顶部重查 closing / try_wait
                        }
                    }
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(_) if closing => {} // 收口中:只读空不分发
                        Ok(n) => {
                            let chunk = buf[..n].to_vec();
                            // 仅在 sinks 锁内追加 scrollback + 快照 sink 列表,
                            // 释放全局锁后再逐 sink 回调(单 sink 锁 gate 保证回放先于实时 chunk)。
                            let snapshot = {
                                let Ok(state) = sinks_for_read.lock() else {
                                    tracing::warn!("sinks mutex poisoned, pty-read 退出");
                                    break;
                                };
                                match scrollback_for_read.lock() {
                                    Ok(mut sb) => {
                                        sb.total_bytes =
                                            sb.total_bytes.saturating_add(chunk.len() as u64);
                                        push_scrollback(&mut sb.buf, &chunk, SCROLLBACK_CAP);
                                    }
                                    Err(_) => {
                                        drop(state);
                                        tracing::warn!("scrollback mutex poisoned, pty-read 退出");
                                        break;
                                    }
                                }
                                state.entries.clone()
                            };
                            for entry in snapshot {
                                let _gate = entry.gate.lock().unwrap_or_else(|p| p.into_inner());
                                invoke_sink_push(&entry.sink, chunk.clone());
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        #[cfg(unix)]
                        Err(e) if e.raw_os_error() == Some(libc::EIO) => {
                            // Unix PTY: 最后一个 slave fd 关闭时 master read 常返回 EIO,属正常 EOF
                            tracing::debug!(error = %e, "pty read EIO (normal EOF)");
                            break;
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "pty read error");
                            break;
                        }
                    }
                }
                let waited = match early_status {
                    Some(status) => Ok(status),
                    None => {
                        #[cfg(unix)]
                        {
                            // 在 reaped_lock 内做非阻塞 try_wait 并原子置 *reaped = true,
                            // 既避免阻塞 wait() 持锁与 Drop::killpg 死锁,又彻底消除
                            // 「收尸后 pid 被复用 → 延迟 killpg 误杀」竞态窗口。
                            let mut backoff_ms = 5u64;
                            loop {
                                {
                                    let mut reaped = reaped_lock_for_read
                                        .lock()
                                        .unwrap_or_else(|p| p.into_inner());
                                    match child.try_wait() {
                                        Ok(Some(status)) => {
                                            *reaped = true;
                                            break Ok(status);
                                        }
                                        Ok(None) => {}
                                        Err(e) => break Err(e),
                                    }
                                }
                                std::thread::sleep(std::time::Duration::from_millis(backoff_ms));
                                backoff_ms = (backoff_ms * 2).min(50);
                            }
                        }
                        #[cfg(not(unix))]
                        {
                            let res = child.wait();
                            if res.is_ok() {
                                let mut reaped = reaped_lock_for_read
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner());
                                *reaped = true;
                            }
                            res
                        }
                    }
                };
                let info = match waited {
                    Ok(status) => {
                        let raw_code = status.exit_code();
                        // u32→i32:unix 上恒为 0-255,绝不溢出;仅 Windows 异常退出码
                        // (如 0xC0000005)可能 >= 2^31,此时记录警告而非静默丢失。
                        let exit_code = match i32::try_from(raw_code) {
                            Ok(c) => Some(c),
                            Err(_) => {
                                tracing::warn!(raw_code, "exit_code 超出 i32 范围,丢弃");
                                None
                            }
                        };
                        ExitInfo {
                            exit_code,
                            // 保留 portable-pty 提供的信号名(被信号杀死时)
                            signal: status.signal().map(|s| s.to_string()),
                        }
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "child.wait failed");
                        ExitInfo {
                            exit_code: None,
                            signal: None,
                        }
                    }
                };
                let snapshot = {
                    let mut state = sinks_for_read.lock().unwrap_or_else(|p| p.into_inner());
                    state.finished = Some(info.clone());
                    state.entries.clone()
                };
                for entry in snapshot {
                    let _gate = entry.gate.lock().unwrap_or_else(|p| p.into_inner());
                    invoke_sink_finish(&entry.sink, info.clone());
                }
            });
        if let Err(e) = read_thread {
            // child_guard Drop 自动负责 killpg + EINTR 重试 waitpid / killer.kill()
            return Err(PtyError::Spawn(format!("pty-read thread: {e}")));
        }
        child_guard.disarm();

        Ok(Self {
            #[cfg(windows)]
            _win_job: win_job,
            writer: Arc::new(Mutex::new(writer)),
            master: Arc::new(Mutex::new(pair.master)),
            killer: Arc::new(Mutex::new(killer)),
            sinks,
            next_sink_id: Arc::new(Mutex::new(1)), // 0 = initial
            scrollback,
            child_pid,
            reaped_lock,
            closing,
            last_size: Arc::new(Mutex::new((0, 0))),
        })
    }

    /// 返回 shell 子进程 pid(unix 上一定 Some,Windows 也支持)
    pub fn child_pid(&self) -> Option<u32> {
        self.child_pid
    }

    /// 增加一个 sink 订阅(浮窗 attach 现有 PTY 用)
    /// 订阅前先回放 scrollback,保证新 sink 看到完整历史;若 PTY 已 EOF 则立即送达 finish。
    ///
    /// 锁序 `entry.gate -> sinks -> scrollback`:
    ///   - 在 sinks 锁内原子读 scrollback 快照 + finished 状态 + 注册 entry, 不遗漏也不重复 chunk;
    ///   - 释放 sinks 锁后仅持该新 sink 自己的 gate 完成历史回放(与 post-EOF finish),
    ///     慢回调/重入 remove_sink/panic 均不阻塞或拖垮其它 sink。
    pub fn add_sink<S: ChunkSink>(&self, sink: S) -> SinkId {
        let id = {
            let mut n = self.next_sink_id.lock().unwrap_or_else(|p| p.into_inner());
            let id = *n;
            *n = n.wrapping_add(1);
            id
        };

        let entry = Arc::new(SinkEntry {
            id,
            sink: Arc::new(sink),
            gate: Mutex::new(()),
        });
        let _gate = entry.gate.lock().unwrap_or_else(|p| p.into_inner());
        let (history, finished) = {
            let mut state = self.sinks.lock().unwrap_or_else(|p| p.into_inner());
            let history: Vec<u8> = match self.scrollback.lock() {
                Ok(sb) => sb.buf.iter().copied().collect(),
                Err(_) => {
                    tracing::warn!("scrollback poisoned, 新 sink 跳过历史回放");
                    Vec::new()
                }
            };
            let finished = state.finished.clone();
            if finished.is_none() {
                state.entries.push(entry.clone());
            }
            (history, finished)
        };
        if !history.is_empty() {
            invoke_sink_push(&entry.sink, history);
        }
        if let Some(info) = finished {
            invoke_sink_finish(&entry.sink, info);
        }
        id
    }

    /// 取消订阅(Web 端 Terminal 组件 onCleanup)
    pub fn remove_sink(&self, sink_id: SinkId) {
        match self.sinks.lock() {
            Ok(mut state) => state.entries.retain(|e| e.id != sink_id),
            Err(_) => tracing::warn!("sinks poisoned, remove_sink 跳过"),
        }
    }

    /// 快照 scrollback ring buffer。
    /// 不加 sink、不影响 stream;给 grep / export / debug-dump 等只读用途。
    /// 返回的 `Vec<u8>` 已脱离锁,调用方可任意处理。
    pub fn scrollback_snapshot(&self) -> Vec<u8> {
        match self.scrollback.lock() {
            Ok(sb) => sb.buf.iter().copied().collect(),
            Err(_) => {
                tracing::warn!("scrollback poisoned, snapshot 返回空");
                Vec::new()
            }
        }
    }

    /// 返回自 spawn 以来累计输出的字节总数(单调递增,不受 256KB ring 截断影响)。
    pub fn total_bytes(&self) -> u64 {
        self.scrollback.lock().map(|sb| sb.total_bytes).unwrap_or(0)
    }

    /// 读取自 `since_total_bytes` 之后的新增输出切片及最新 `total_bytes`(超过 256KB 时返回当前完整 ring,
    /// 并跳过头部截断产生的孤立 UTF-8 续字节)。
    pub fn scrollback_since(&self, since_total_bytes: u64) -> (Vec<u8>, u64) {
        let Ok(sb) = self.scrollback.lock() else {
            return (Vec::new(), since_total_bytes);
        };
        let total = sb.total_bytes;
        let delta = usize::try_from(total.saturating_sub(since_total_bytes)).unwrap_or(usize::MAX);
        if delta == 0 || sb.buf.is_empty() {
            return (Vec::new(), total);
        }
        let take = delta.min(sb.buf.len());
        let start = sb.buf.len() - take;
        let mut out: Vec<u8> = sb.buf.iter().skip(start).copied().collect();
        let trim_utf8 = out
            .iter()
            .take(4)
            .take_while(|&&b| (b & 0xC0) == 0x80)
            .count();
        if trim_utf8 > 0 {
            out.drain(..trim_utf8);
        }
        (out, total)
    }

    /// 写字节到 PTY stdin。并发安全(内部 Mutex)。
    pub fn write(&self, data: &[u8]) -> Result<(), PtyError> {
        let mut w = self
            .writer
            .lock()
            .map_err(|_| PtyError::Lock("writer".into()))?;
        w.write_all(data)?;
        w.flush()?;
        Ok(())
    }

    /// 调整 PTY 尺寸(下发 TIOCSWINSZ → 子进程收 SIGWINCH)。
    ///
    /// 幂等:同尺寸跳过(TIOCSWINSZ 即便同尺寸也会发 SIGWINCH → TUI agent 白白重绘)。
    /// 此幂等也让上层可以"无条件断言尺寸"——视图变可见时直接下发本视图尺寸,真没变则 no-op
    /// (修浮窗调尺寸后返回主窗:主窗隐藏期 fit 是 no-op、PTY 停在浮窗尺寸,回主窗须强制断言回来)。
    pub fn resize(&self, rows: u16, cols: u16) -> Result<(), PtyError> {
        if rows == 0 || cols == 0 {
            return Ok(()); // 无效尺寸(0×0 容器),忽略
        }
        let rows = rows.clamp(1, MAX_PTY_DIM);
        let cols = cols.clamp(1, MAX_PTY_DIM);
        // 持 last_size 锁跨越整个下发(锁序 last_size → master,无他处反序,不死锁):
        // - TIOCSWINSZ 成功后才记录新值——失败不留脏值,否则同尺寸重试被幂等挡掉,
        //   且 size() 会报告一个 PTY 从未生效的尺寸,误导前端的污染检测;
        // - 并发 resize 串行化,保证 last_size 与 PTY 实际尺寸一致。
        let mut last = self
            .last_size
            .lock()
            .map_err(|_| PtyError::Lock("last_size".into()))?;
        if *last == (rows, cols) {
            return Ok(()); // 尺寸未变 → 跳过,避免多余 SIGWINCH
        }
        let m = self
            .master
            .lock()
            .map_err(|_| PtyError::Lock("master".into()))?;
        m.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| PtyError::Resize(e.to_string()))?;
        *last = (rows, cols);
        Ok(())
    }

    /// 最近一次实际下发的 (rows, cols)。spawn 后首次 resize 前为 (0, 0)。
    /// 供上层判断「本视图变可见时 PTY 是否已被别的视图(浮窗)改成了别的尺寸」——
    /// 若不一致说明隐藏期消费过别的宽度的重绘,buffer 已被污染,需清屏后重绘。
    pub fn size(&self) -> (u16, u16) {
        self.last_size.lock().map(|s| *s).unwrap_or((0, 0))
    }
}

/// poll master 最多 200ms。true = 可读(含 POLLHUP/POLLERR/非 EINTR 错误,交给 read()
/// 报 EOF / 错误走原路径);false = 超时,调用方回去重查 closing。
#[cfg(unix)]
fn poll_readable(fd: &impl std::os::fd::AsRawFd) -> bool {
    let mut pfd = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: pfd 是有效的单元素数组,fd 由调用方持有、存活。
    let n = unsafe { libc::poll(&mut pfd, 1, 200) };
    n > 0 || (n < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted)
}

impl Drop for Terminal {
    /// 关闭顺序(unix):closing 置位(读线程转收口模式)→ killpg SIGHUP → 500ms → killpg SIGKILL。
    ///
    /// portable-pty spawn 时 setsid(),子进程是新会话 / 进程组 leader,pgid == pid。
    /// killpg 杀整组(shell + 同组后代,如非交互 shell 的 `x &`);组内还有成员时系统
    /// 不会复用该 pgid,故没有单 pid kill 在 reaped 检查与 kill 之间 pid 被复用的误杀窗口。
    /// 子进程已被读线程 wait() 收尸则跳过 kill 链。
    fn drop(&mut self) {
        // 先让读线程进入收口模式:逃出进程组、仍持 slave 的后代不会给 EOF,靠这个退出。
        self.closing.store(true, Ordering::SeqCst);
        #[cfg(unix)]
        if let Some(pgid) = self.child_pid.and_then(valid_pgid) {
            let fg_pgid = self
                .master
                .lock()
                .ok()
                .and_then(|m| m.process_group_leader())
                .filter(|&fg| fg > 1 && fg != pgid);
            {
                let reaped = self.reaped_lock.lock().unwrap_or_else(|p| p.into_inner());
                if *reaped {
                    return;
                }
                // SAFETY: 纯 FFI;持 reaped_lock 且 *reaped == false,子进程尚未被收尸,
                // pgid (> 1) 属本进程子进程组; fg_pgid (> 1) 为当前控制终端前台进程组。
                unsafe {
                    libc::killpg(pgid, libc::SIGHUP);
                    if let Some(fg) = fg_pgid {
                        libc::killpg(fg, libc::SIGHUP);
                    }
                }
            }
            // SIGHUP 免疫进程(nohup/自定义 handler)500ms 后仍未退出 → SIGKILL。
            // 分离线程执行,不阻塞 Drop 调用方;用 Builder 避免线程创建失败时 panic。
            let reaped_lock = self.reaped_lock.clone();
            let spawned = std::thread::Builder::new()
                .name("pty-kill".to_string())
                .spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    let reaped = reaped_lock.lock().unwrap_or_else(|p| p.into_inner());
                    if !*reaped {
                        // SAFETY: 同上,持 reaped_lock 且尚未收尸。
                        unsafe {
                            libc::killpg(pgid, libc::SIGKILL);
                            if let Some(fg) = fg_pgid {
                                libc::killpg(fg, libc::SIGKILL);
                            }
                        }
                    }
                });
            if let Err(e) = spawned {
                tracing::warn!(
                    error = %e,
                    pgid,
                    "spawn pty-kill thread failed, falling back to immediate SIGKILL"
                );
                let reaped = self.reaped_lock.lock().unwrap_or_else(|p| p.into_inner());
                if !*reaped {
                    // SAFETY: 同上。
                    unsafe {
                        libc::killpg(pgid, libc::SIGKILL);
                        if let Some(fg) = fg_pgid {
                            libc::killpg(fg, libc::SIGKILL);
                        }
                    }
                }
            }
            return;
        }
        #[cfg(windows)]
        {
            // 先关闭 Job Object(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE), 在 *reaped 判断与
            // master Drop(同步 ClosePseudoConsole)之前立刻终结整个 ConPTY 子进程树。
            self._win_job.take();
        }
        // Windows(TerminateProcess 兜底)/ unix 无有效 pid 兜底
        {
            let reaped = self.reaped_lock.lock().unwrap_or_else(|p| p.into_inner());
            if *reaped {
                return;
            }
        }
        if let Ok(mut k) = self.killer.lock() {
            let _ = k.kill();
        }
    }
}

#[cfg(all(test, unix))]
mod drop_tests {
    use super::sinks::MpscSink;
    use super::*;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    fn spawn_sh(script: &str, tx: mpsc::Sender<Vec<u8>>) -> Terminal {
        Terminal::spawn(
            SpawnOpts {
                rows: 24,
                cols: 80,
                cwd: "/".into(),
                command: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
                env: vec![("TERM".into(), "dumb".into())],
            },
            MpscSink::new(tx),
        )
        .expect("spawn")
    }

    /// 读线程持有最后一个 MpscSink → 线程退出 ⇔ channel Disconnected。
    fn wait_for_ready_then_drop(rx: &mpsc::Receiver<Vec<u8>>, t: Terminal) -> Duration {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut acc = Vec::new();
        while !acc.windows(5).any(|w| w == b"READY") {
            let chunk = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("shell 未在 5s 内输出 READY");
            acc.extend(chunk);
        }
        let start = Instant::now();
        drop(t);
        loop {
            match rx.recv_timeout(Duration::from_secs(2)) {
                Ok(_) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => return start.elapsed(),
                Err(mpsc::RecvTimeoutError::Timeout) => panic!("读线程 2s 内未退出"),
            }
        }
    }

    #[test]
    fn drop_kills_whole_process_group_and_read_thread_exits() {
        let (tx, rx) = mpsc::channel();
        // 后台 sleep 与 exec 后的 sleep 同进程组,都持 slave fd
        let t = spawn_sh("sleep 30 & echo READY; exec sleep 30", tx);
        let pgid = t.child_pid().expect("pid") as libc::pid_t;
        wait_for_ready_then_drop(&rx, t);
        // 整组已无存活成员(zombie 被 init 收尸需一点时间)
        let deadline = Instant::now() + Duration::from_secs(2);
        while unsafe { libc::killpg(pgid, 0) } == 0 {
            assert!(Instant::now() < deadline, "进程组 {pgid} 仍有存活成员");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn drop_unblocks_read_thread_when_descendant_escapes_pgrp() {
        let (tx, rx) = mpsc::channel();
        // perl setsid 逃出进程组、仍持 slave 3s → killpg 够不着,read 不会 EOF,
        // 读线程必须靠 closing + try_wait 退出。
        let t = spawn_sh(
            "perl -e 'use POSIX; POSIX::setsid(); sleep 3' & echo READY; exec sleep 30",
            tx,
        );
        let elapsed = wait_for_ready_then_drop(&rx, t);
        assert!(
            elapsed < Duration::from_secs(2),
            "读线程退出耗时 {elapsed:?}"
        );
    }

    #[test]
    fn drop_after_child_already_exited_is_clean() {
        struct FinishNotifySink {
            done_tx: mpsc::Sender<ExitInfo>,
        }
        impl ChunkSink for FinishNotifySink {
            fn push(&self, _chunk: Vec<u8>) {}
            fn finish(&self, info: ExitInfo) {
                let _ = self.done_tx.send(info);
            }
        }
        let (done_tx, done_rx) = mpsc::channel();
        let t = Terminal::spawn(
            SpawnOpts {
                rows: 24,
                cols: 80,
                cwd: "/".into(),
                command: "/bin/sh".into(),
                args: vec!["-c".into(), "echo DONE; exit 0".into()],
                env: vec![("TERM".into(), "dumb".into())],
            },
            FinishNotifySink { done_tx },
        )
        .expect("spawn");
        let info = done_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("子进程 3s 内未触发 finish");
        assert_eq!(info.exit_code, Some(0));
        // 已收尸后再 drop:直接命中 *reaped == true 返回,不发信号也不 panic
        assert!(*t.reaped_lock.lock().unwrap());
        drop(t);
    }
}

#[cfg(test)]
mod scrollback_tests {
    use super::*;
    use std::collections::VecDeque;

    #[test]
    fn trim_scrollback_preserves_utf8_and_line_boundary() {
        let mut sb = VecDeque::new();
        // 先写带 ANSI + 中文的行,把长度推过 cap
        sb.extend(b"\x1B[31m\xE4\xB8\xAD\xE6\x96\x87\x1B[0m first line\n");
        sb.extend(b"second line \xE4\xBD\xA0\xE5\xA5\xBD\n");
        sb.extend(b"third line ok\n");
        let cap = 36;
        trim_scrollback(&mut sb, cap);
        assert!(sb.len() <= cap);
        let bytes: Vec<u8> = sb.into_iter().collect();
        let s = std::str::from_utf8(&bytes).expect("trimmed scrollback must be valid UTF-8");
        assert!(
            s.starts_with("third line ok\n") || s.starts_with("second line"),
            "should start on a clean line boundary without torn ANSI/UTF-8, got {s:?}"
        );
        assert!(!s.contains('\x1B'), "torn ANSI prefix should be dropped");
    }

    #[test]
    fn trim_scrollback_without_newline_skips_utf8_continuation_bytes() {
        let mut sb = VecDeque::new();
        // 纯中文无换行,每个汉字 3 字节,故意选非 3 倍数的 cap 使 drain 落在字符中间
        let text = "中文测试字符".repeat(20);
        sb.extend(text.as_bytes());
        let cap = 20; // 20 % 3 != 0
        trim_scrollback(&mut sb, cap);
        assert!(sb.len() <= cap);
        let bytes: Vec<u8> = sb.into_iter().collect();
        let s = std::str::from_utf8(&bytes).expect("must skip leading UTF-8 continuation bytes");
        assert!(!s.is_empty());
        assert!(text.ends_with(s));
    }

    #[test]
    fn trim_scrollback_without_newline_aligns_to_escape_boundary() {
        // 无换行但有后续 ESC: 推进到首个 0x1B, 不从半截 CSI 参数起头
        let mut sb = VecDeque::new();
        sb.extend(b"prefix\x1B[38;5;196mRED\x1B[0m world");
        trim_scrollback(&mut sb, 22); // 落在 "38;5;196mRED\x1B[0m world" 中间
        let bytes: Vec<u8> = sb.into_iter().collect();
        assert!(
            bytes.starts_with(b"\x1B[0m"),
            "should advance to first ESC boundary, got {:?}",
            String::from_utf8_lossy(&bytes)
        );

        // 无换行也无后续 ESC, 头部为被截断 CSI 残片: 丢弃半截 CSI
        let mut sb2 = VecDeque::new();
        sb2.extend(b"aaaa\x1B[38;5;196mvisible");
        trim_scrollback(&mut sb2, 16); // "[38;5;196mvisible"
        let bytes2: Vec<u8> = sb2.into_iter().collect();
        assert_eq!(bytes2, b"visible");
    }

    #[test]
    fn push_scrollback_drains_before_extend_to_bound_capacity() {
        let cap = 64;
        let mut sb = VecDeque::with_capacity(cap);
        let initial_cap = sb.capacity();
        for _ in 0..20 {
            push_scrollback(&mut sb, b"0123456789abcdef\n", cap);
        }
        assert!(sb.len() <= cap);
        assert_eq!(
            sb.capacity(),
            initial_cap,
            "VecDeque capacity should not grow when draining before extend"
        );
    }

    #[test]
    fn spawn_dims_and_env_validation() {
        assert_eq!(clamp_spawn_dims(0, 0), (DEFAULT_ROWS, DEFAULT_COLS));
        assert_eq!(clamp_spawn_dims(5000, 60000), (MAX_PTY_DIM, MAX_PTY_DIM));
        assert_eq!(clamp_spawn_dims(30, 120), (30, 120));

        assert!(is_valid_env_entry("TERM", "xterm-256color"));
        assert!(!is_valid_env_entry("", "val"));
        assert!(!is_valid_env_entry("A=B", "val"));
        assert!(!is_valid_env_entry("A\0B", "val"));
        assert!(!is_valid_env_entry("KEY", "val\0ue"));
    }

    #[cfg(unix)]
    #[test]
    fn valid_pgid_rejects_zero_one_and_overflow() {
        assert_eq!(valid_pgid(0), None);
        assert_eq!(valid_pgid(1), None);
        assert_eq!(valid_pgid(u32::MAX), None);
        assert_eq!(valid_pgid(42), Some(42));
    }
}

// 公开标准 sink 实现:把 chunk 推进 std mpsc channel,供测试 / 简单消费者用。
// 真实生产路径在 src-tauri/main.rs 中 sink 包 Tauri Channel<Vec<u8>>。
pub mod sinks {
    use super::*;
    use std::sync::mpsc::Sender;

    pub struct MpscSink {
        tx: Sender<Vec<u8>>,
    }

    impl MpscSink {
        pub fn new(tx: Sender<Vec<u8>>) -> Self {
            Self { tx }
        }
    }

    impl ChunkSink for MpscSink {
        fn push(&self, chunk: Vec<u8>) {
            let _ = self.tx.send(chunk);
        }
    }

    /// 任务名下状态行:跟踪终端 stdout 的「最后一行非空可见文本」。
    ///
    /// 设计:
    ///   - push 时实时 strip ANSI / OSC,逐字符累积到 current_line
    ///   - 遇到 \n 或 \r → 把 current 提交到 last_line(覆盖),清 current
    ///   - last_line/current_line 都限长(80 字符),防止异常长行爆内存
    ///   - 外部通过 `snapshot()` 拿当前末行,优先用 last_line(完成的),否则 current_line(进行中)
    pub struct TailSink {
        inner: Arc<Mutex<TailInner>>,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum AnsiState {
        Ground,
        Esc,
        /// ESC 后跟中间字节 0x20..=0x2F(如 `ESC ( B` / `ESC ) 0` / `ESC # 8`)或 SS2/SS3,
        /// 等待单个终结字节 0x30..=0x7E 结束。
        EscIntermediate,
        /// CSI (`ESC [`): 消费参数/中间字节直到终结字节 0x40..=0x7E。
        Csi,
        /// 字符串类控制序列(OSC `ESC ]` / DCS `ESC P` / PM `ESC ^` / APC `ESC _`):
        /// 消费直到 BEL (`\x07`) 或 ST (`ESC \`)。
        Osc,
        /// 在 Osc 态读到 ESC,若下一字符是 `\` 则结束回到 Ground。
        OscEsc,
    }

    /// 未终结 OSC/DCS/APC/PM/SOS 最大消费长度: 超过后强制回 Ground, 防止畸形控制串永久卡死 TailSink。
    const TAIL_MAX_OSC_BYTES: usize = 4096;

    struct TailInner {
        current_line: String,
        current_line_chars: usize,
        last_line: String,
        max_chars: usize,
        /// 最近一次有可见输出的 Unix 毫秒时间戳; 0 表示从未更新.
        /// 分屏场景下 emit_tasks_changed 用这个挑该 task 下"最近活跃"的终端.
        last_update_ms: u64,
        ansi_state: AnsiState,
        osc_bytes: usize,
        /// 跨 chunk 截断的不完整 UTF-8 多字节前缀(最多 3 字节)。
        utf8_tail: [u8; 3],
        utf8_len: usize,
    }

    impl TailInner {
        fn push_char(&mut self, c: char, touched: &mut bool) {
            if self.max_chars == 0 {
                return;
            }
            match self.ansi_state {
                AnsiState::Ground => {
                    if c == '\x1B' {
                        self.ansi_state = AnsiState::Esc;
                    } else if c == '\n' || c == '\r' {
                        let trimmed = self.current_line.trim();
                        if !trimmed.is_empty() {
                            self.last_line = truncate_chars(trimmed, self.max_chars);
                            *touched = true;
                        }
                        self.current_line.clear();
                        self.current_line_chars = 0;
                    } else if !c.is_control() {
                        // 过滤全部 C0(0x00-0x1F)、DEL(0x7F) 与 C1(0x80-0x9F) 控制字符
                        self.current_line.push(c);
                        self.current_line_chars += 1;
                        *touched = true;
                        // 防爆 — current_line 不要无限增长;按增量计数 O(1) 触发,消除 O(N^2)
                        let cap = self.max_chars.saturating_mul(4);
                        if cap > 0 && self.current_line_chars > cap {
                            let keep = self.max_chars.saturating_mul(2);
                            let skip = self.current_line_chars - keep;
                            if let Some((byte_idx, _)) = self.current_line.char_indices().nth(skip)
                            {
                                self.current_line.drain(..byte_idx);
                                self.current_line_chars = keep;
                            }
                        }
                    }
                }
                AnsiState::Esc => {
                    self.ansi_state = match c {
                        '[' => AnsiState::Csi,
                        ']' | 'P' | '^' | '_' | 'X' => {
                            self.osc_bytes = 0;
                            AnsiState::Osc
                        }
                        '\x20'..='\x2F' | 'O' | 'N' => AnsiState::EscIntermediate,
                        '\x1B' => AnsiState::Esc,
                        _ => AnsiState::Ground,
                    };
                }
                AnsiState::EscIntermediate => {
                    self.ansi_state = match c {
                        '\x20'..='\x2F' => AnsiState::EscIntermediate,
                        '\x1B' => AnsiState::Esc,
                        _ => AnsiState::Ground,
                    };
                }
                AnsiState::Csi => {
                    if matches!(c, '\x40'..='\x7E' | '\x07' | '\x18' | '\x1A') {
                        self.ansi_state = AnsiState::Ground;
                    } else if c == '\x1B' {
                        self.ansi_state = AnsiState::Esc;
                    }
                }
                AnsiState::Osc => {
                    if matches!(c, '\x07' | '\x18' | '\x1A') {
                        self.ansi_state = AnsiState::Ground;
                        self.osc_bytes = 0;
                    } else if c == '\x1B' {
                        self.ansi_state = AnsiState::OscEsc;
                    } else {
                        self.osc_bytes = self.osc_bytes.saturating_add(c.len_utf8());
                        if self.osc_bytes >= TAIL_MAX_OSC_BYTES {
                            self.ansi_state = AnsiState::Ground;
                            self.osc_bytes = 0;
                        }
                    }
                }
                AnsiState::OscEsc => {
                    self.ansi_state = match c {
                        '\\' | '\x07' | '\x18' | '\x1A' => {
                            self.osc_bytes = 0;
                            AnsiState::Ground
                        }
                        '\x1B' => AnsiState::OscEsc,
                        '[' => {
                            self.osc_bytes = 0;
                            AnsiState::Csi
                        }
                        _ => {
                            self.osc_bytes = self.osc_bytes.saturating_add(1 + c.len_utf8());
                            if self.osc_bytes >= TAIL_MAX_OSC_BYTES {
                                self.osc_bytes = 0;
                                AnsiState::Ground
                            } else {
                                AnsiState::Osc
                            }
                        }
                    };
                }
            }
        }
    }

    /// 增量 UTF-8 解码:衔接跨 chunk 截断的多字节序列(CJK / Emoji),避免产生 `\u{FFFD}`。
    fn decode_utf8_stream(
        tail: &mut [u8; 3],
        tail_len: &mut usize,
        chunk: &[u8],
        mut on_str: impl FnMut(&str),
    ) {
        let mut rest = chunk;
        while *tail_len > 0 && !rest.is_empty() {
            let mut combined = [0u8; 4];
            combined[..*tail_len].copy_from_slice(&tail[..*tail_len]);
            let take = (4 - *tail_len).min(rest.len());
            combined[*tail_len..*tail_len + take].copy_from_slice(&rest[..take]);
            let total = *tail_len + take;

            match std::str::from_utf8(&combined[..total]) {
                Ok(s) => {
                    on_str(s);
                    *tail_len = 0;
                    rest = &rest[take..];
                }
                Err(e) => {
                    let valid_len = e.valid_up_to();
                    if valid_len > 0 {
                        if let Ok(s) = std::str::from_utf8(&combined[..valid_len]) {
                            on_str(s);
                        }
                        if valid_len >= *tail_len {
                            let consumed_from_rest = valid_len - *tail_len;
                            *tail_len = 0;
                            rest = &rest[consumed_from_rest..];
                        } else {
                            let rem = *tail_len - valid_len;
                            tail.copy_within(valid_len..*tail_len, 0);
                            *tail_len = rem;
                        }
                    } else {
                        match e.error_len() {
                            None => {
                                tail[..total].copy_from_slice(&combined[..total]);
                                *tail_len = total;
                                return;
                            }
                            Some(err_len) => {
                                on_str("\u{FFFD}");
                                if err_len >= *tail_len {
                                    let consumed_from_rest = err_len - *tail_len;
                                    *tail_len = 0;
                                    rest = &rest[consumed_from_rest..];
                                } else {
                                    let rem = *tail_len - err_len;
                                    tail.copy_within(err_len..*tail_len, 0);
                                    *tail_len = rem;
                                }
                            }
                        }
                    }
                }
            }
        }

        while !rest.is_empty() {
            match std::str::from_utf8(rest) {
                Ok(s) => {
                    on_str(s);
                    break;
                }
                Err(e) => {
                    let valid_len = e.valid_up_to();
                    if valid_len > 0 {
                        if let Ok(s) = std::str::from_utf8(&rest[..valid_len]) {
                            on_str(s);
                        }
                        rest = &rest[valid_len..];
                    }
                    match e.error_len() {
                        None => {
                            let rem = rest.len().min(3);
                            tail[..rem].copy_from_slice(&rest[..rem]);
                            *tail_len = rem;
                            break;
                        }
                        Some(err_len) => {
                            on_str("\u{FFFD}");
                            rest = &rest[err_len..];
                        }
                    }
                }
            }
        }
    }

    impl TailSink {
        pub fn new(max_chars: usize) -> (Self, TailSinkHandle) {
            let inner = Arc::new(Mutex::new(TailInner {
                current_line: String::new(),
                current_line_chars: 0,
                last_line: String::new(),
                max_chars,
                last_update_ms: 0,
                ansi_state: AnsiState::Ground,
                osc_bytes: 0,
                utf8_tail: [0; 3],
                utf8_len: 0,
            }));
            (
                Self {
                    inner: inner.clone(),
                },
                TailSinkHandle { inner },
            )
        }
    }

    fn now_ms() -> u64 {
        use std::time::{SystemTime, UNIX_EPOCH};
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    /// 与 TailSink 共享内部状态的查询 handle(Send + Sync,可放 Registry)。
    #[derive(Clone)]
    pub struct TailSinkHandle {
        inner: Arc<Mutex<TailInner>>,
    }

    impl TailSinkHandle {
        /// 取末行快照:优先返回进行中的当前行(最新),否则返回最近完成行;为空返回 None。
        pub fn snapshot(&self) -> Option<String> {
            let inner = self.inner.lock().ok()?;
            let current_trimmed = inner.current_line.trim();
            let pick = if !current_trimmed.is_empty() {
                current_trimmed.to_string()
            } else {
                inner.last_line.clone()
            };
            if pick.is_empty() {
                None
            } else {
                Some(truncate_chars(&pick, inner.max_chars))
            }
        }

        /// 最近一次有可见输出的时间戳(Unix ms);从未更新返回 0。
        pub fn last_update_ms(&self) -> u64 {
            self.inner
                .lock()
                .ok()
                .map(|i| i.last_update_ms)
                .unwrap_or(0)
        }
    }

    impl ChunkSink for TailSink {
        fn push(&self, chunk: Vec<u8>) {
            let Ok(mut inner) = self.inner.lock() else {
                return;
            };
            let mut touched = false;
            let mut tail = inner.utf8_tail;
            let mut tail_len = inner.utf8_len;
            decode_utf8_stream(&mut tail, &mut tail_len, &chunk, |s| {
                for c in s.chars() {
                    inner.push_char(c, &mut touched);
                }
            });
            inner.utf8_tail = tail;
            inner.utf8_len = tail_len;
            if touched {
                inner.last_update_ms = now_ms();
            }
        }
    }

    fn truncate_chars(s: &str, max: usize) -> String {
        if s.chars().count() <= max {
            s.to_string()
        } else {
            let mut t: String = s.chars().take(max).collect();
            t.push('…');
            t
        }
    }

    #[cfg(test)]
    mod tail_tests {
        use super::*;

        #[test]
        fn strips_csi() {
            let (sink, h) = TailSink::new(80);
            sink.push(b"\x1B[31mhello\x1B[0m world".to_vec());
            assert_eq!(h.snapshot().as_deref(), Some("hello world"));
        }

        #[test]
        fn strips_osc_bel() {
            let (sink, h) = TailSink::new(80);
            sink.push(b"\x1B]0;title\x07rest".to_vec());
            assert_eq!(h.snapshot().as_deref(), Some("rest"));
        }

        #[test]
        fn tail_handles_chunk_split_utf8() {
            let (sink, h) = TailSink::new(80);
            let msg = "你好世界🚀done";
            // 逐字节推送,强制拆裂所有 3 字节 CJK 与 4 字节 Emoji
            for b in msg.as_bytes() {
                sink.push(vec![*b]);
            }
            assert_eq!(h.snapshot().as_deref(), Some(msg));
        }

        #[test]
        fn tail_handles_chunk_split_csi_and_osc() {
            let (sink, h) = TailSink::new(80);
            sink.push(b"\x1B[38;5;".to_vec());
            sink.push(b"196mRED ".to_vec());
            sink.push(b"\x1B]0;win title\x1B".to_vec());
            sink.push(b"\\OK\x1B[0m".to_vec());
            assert_eq!(h.snapshot().as_deref(), Some("RED OK"));
        }

        #[test]
        fn tail_strips_charset_designation_sequences() {
            let (sink, h) = TailSink::new(80);
            // ESC ( B 与 ESC ) 0,包括跨 chunk 拆开
            sink.push(b"\x1B(Bhello\x1B".to_vec());
            sink.push(b")0 world\x1B(".to_vec());
            sink.push(b"B!".to_vec());
            assert_eq!(h.snapshot().as_deref(), Some("hello world!"));
        }

        #[test]
        fn tail_long_line_caps_memory_incrementally() {
            let (sink, h) = TailSink::new(10);
            // 推入超过 4 * max_chars 的单行文本(含多字节 CJK)
            let chunk = "甲乙丙丁戊己庚辛壬癸".repeat(20);
            sink.push(chunk.into_bytes());
            let snap = h.snapshot().expect("non-empty");
            assert_eq!(snap.chars().count(), 11); // 10 chars + '…'
            assert!(snap.ends_with('…'));
        }

        #[test]
        fn tail_picks_last_nonempty_line() {
            let (sink, h) = TailSink::new(80);
            sink.push(b"foo\n\nbar\n".to_vec());
            assert_eq!(h.snapshot().as_deref(), Some("bar"));
        }

        #[test]
        fn carriage_return_resets_current() {
            let (sink, h) = TailSink::new(80);
            sink.push(b"progress 30%\rprogress 50%\rprogress 80%".to_vec());
            assert_eq!(h.snapshot().as_deref(), Some("progress 80%"));
        }

        #[test]
        fn truncates_to_max() {
            let (sink, h) = TailSink::new(5);
            sink.push(b"hello world\n".to_vec());
            assert_eq!(h.snapshot().as_deref(), Some("hello…"));
        }

        #[test]
        fn empty_when_no_visible_text() {
            let (sink, h) = TailSink::new(80);
            sink.push(b"\x1B[2K\x1B[1G".to_vec());
            assert_eq!(h.snapshot(), None);
        }

        #[test]
        fn last_update_ms_advances_on_visible_output() {
            // 初始为 0;有可见字节后 > 0;后续输出 ts 单调不减.
            let (sink, h) = TailSink::new(80);
            assert_eq!(h.last_update_ms(), 0);
            sink.push(b"foo\n".to_vec());
            let t1 = h.last_update_ms();
            assert!(t1 > 0);
            // 让时间向前(分辨率毫秒,sleep 几毫秒就够)
            std::thread::sleep(std::time::Duration::from_millis(5));
            sink.push(b"bar\n".to_vec());
            let t2 = h.last_update_ms();
            assert!(t2 >= t1, "ts 应单调不减: t1={t1} t2={t2}");
        }

        #[test]
        fn last_update_ms_unchanged_for_pure_ansi() {
            // 纯 ANSI 控制序列没有可见字符 → ts 不动.
            let (sink, h) = TailSink::new(80);
            sink.push(b"hi\n".to_vec());
            let before = h.last_update_ms();
            std::thread::sleep(std::time::Duration::from_millis(3));
            sink.push(b"\x1B[2K\x1B[1G".to_vec());
            assert_eq!(h.last_update_ms(), before, "纯 ANSI 不应推进 ts");
        }

        #[test]
        fn tail_zero_max_chars_is_safe_noop() {
            let (sink, h) = TailSink::new(0);
            sink.push(vec![b'a'; 10_000]);
            assert_eq!(h.snapshot(), None);
            assert_eq!(h.last_update_ms(), 0);
        }

        #[test]
        fn tail_unterminated_osc_aborts_after_4kb() {
            let (sink, h) = TailSink::new(80);
            let mut payload = b"\x1B]0;".to_vec();
            payload.extend(std::iter::repeat_n(b'x', TAIL_MAX_OSC_BYTES));
            payload.extend_from_slice(b"\nrecovered line\n");
            sink.push(payload);
            assert_eq!(h.snapshot().as_deref(), Some("recovered line"));
        }

        #[test]
        fn tail_filters_c1_controls() {
            let (sink, h) = TailSink::new(80);
            // U+0085 (NEL) / U+009B (C1 CSI) 属于 Unicode C1 控制字符, 不应混入末行文本
            sink.push("hello\u{0085}\u{009B}world".as_bytes().to_vec());
            assert_eq!(h.snapshot().as_deref(), Some("helloworld"));
        }

        #[cfg(unix)]
        #[test]
        fn scrollback_since_tracks_monotonic_delta() {
            use crate::sinks::MpscSink;
            use std::sync::mpsc;

            let (tx, rx) = mpsc::channel::<Vec<u8>>();
            #[cfg(unix)]
            let (command, args) = (
                "/bin/sh".to_string(),
                vec![
                    "-c".to_string(),
                    "printf 'alpha\\n'; sleep 0.15; printf '中文beta\\n'".to_string(),
                ],
            );
            #[cfg(windows)]
            let (command, args) = (
                "cmd.exe".to_string(),
                vec![
                    "/C".to_string(),
                    "echo alpha & ping -n 2 127.0.0.1 >nul & echo beta".to_string(),
                ],
            );
            let cwd = std::env::current_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| ".".into());
            let term = Terminal::spawn(
                SpawnOpts {
                    rows: 24,
                    cols: 80,
                    cwd,
                    command,
                    args,
                    env: vec![],
                },
                MpscSink::new(tx),
            )
            .expect("spawn");

            // 等第一批输出到达
            let _ = rx
                .recv_timeout(std::time::Duration::from_secs(3))
                .expect("chunk 1");
            let base = term.total_bytes();
            assert!(base > 0);

            // 等进程跑完第二批输出
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let (delta, cur) = term.scrollback_since(base);
                let s = String::from_utf8_lossy(&delta);
                if cur > base && s.contains("beta") {
                    assert!(
                        !s.contains("alpha"),
                        "delta must only contain post-baseline bytes: {s:?}"
                    );
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for second output"
                );
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
        }
    }
}

const _: fn() = || {
    // 强制 Send 检查:Terminal 必须能跨 tokio worker 传(被存进 core 注册表 + IPC handler 间共享)
    fn is_send_sync<T: Send + Sync>() {}
    is_send_sync::<Terminal>();
};
