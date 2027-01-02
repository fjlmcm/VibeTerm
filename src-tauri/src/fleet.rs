//! 工头军团编排引擎(`vibeterm spawn / inbox / report / verify / set-status / cleanup`)
//!
//! 核心设计不变量:
//! 1. **零业务仓库污染**:所有自动创建的 Git Worktree 统一落入外部目录(`fleet_worktrees_root()`,
//!    即 `~/.vibeterm/worktrees/<repo>-<hash8>/<branch>`),业务仓库内 0 新增文件、不改 `.gitignore`;
//!    自动复制主工作树未跟踪的 `.env*`(及已存在的 `.worktreeinclude` 白名单文件)到新 Worktree。
//! 2. **权限继承且封顶(Inherit & Cap)**:仅当父工头自身的 Agent 启动链显式开启了免确认标志时,
//!    子 Worker 才继承对等的免确认标志;受控父工头绝不给子 Worker 越权提权。
//! 3. **两层深度锁(`max_depth = 1`)与动态并发池**:子 Worker 禁止再次 `spawn` 孙任务;
//!    超出 `Config::max_concurrent_workers`(默认 6)的子任务在 `Queued` 态排队,零额外 PTY/API 开销。
//! 4. **带外确定性门禁(`--verify`)与异步结构化 `Inbox`**:在 VibeTerm 宿主侧独立执行测试/构建校验,
//!    失败自动将尾部报错喂回子 Worker 自愈(最多 `max_retries` 次),收敛后写入持久化 `Inbox` 并合并唤醒空闲工头。

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tauri::{Emitter, Manager};
use tokio::io::AsyncReadExt;
use vibeterm_config::{Config, EnvFile};
use vibeterm_git::BranchSpec;
use vibeterm_ipc::{TaskId, TaskStatus, TerminalId, WorktreeRef};

use crate::bridge::{
    clean_terminal_lines, deliver_single_line_to_terminal, live_cwd_for_task, pick_target_terminal,
    read_git_head_branch_fast, resolve_target_from_list, tick_and_sync_detector, BridgeContext,
    BridgeTaskInfo,
};

/// 单任务 Inbox 保留上限(FIFO 淘汰最旧消息)。
const MAX_INBOX_MESSAGES: usize = 200;
/// 默认 `--verify` 单次执行超时(秒)。
pub(crate) const DEFAULT_VERIFY_TIMEOUT_SECS: u64 = 300;
/// `--verify` 最大允许超时(秒)。
const MAX_VERIFY_TIMEOUT_SECS: u64 = 1800;
/// `--verify` 默认最大自动自愈重试次数。
pub(crate) const DEFAULT_MAX_VERIFY_RETRIES: u32 = 3;
/// `--verify` 允许的最大自动重试上限。
const HARD_MAX_VERIFY_RETRIES: u32 = 5;
/// `.env*` 自动复制单文件体积上限(1 MB)。
const MAX_ENV_COPY_BYTES: u64 = 1024 * 1024;
/// `.worktreeinclude` 单文件体积上限(5 MB)与最大文件数。
const MAX_INCLUDE_FILE_BYTES: u64 = 5 * 1024 * 1024;
const MAX_INCLUDE_FILE_COUNT: usize = 32;
/// 工头空闲合并唤醒防抖窗口:收集并发收尾的多个子 Worker 事件合并为单条提示。
const FOREMAN_NUDGE_COALESCE: Duration = Duration::from_millis(1500);
/// 工头终端进入 Idle 至少静默此时长后才允许自动注入 Inbox 唤醒提示。
const FOREMAN_IDLE_SETTLE_MS: u128 = 3500;
/// 宿主同时执行带外验证子进程(`--verify`)的最大并发度。
const MAX_CONCURRENT_VERIFIERS: usize = 16;
/// `vibeterm watch` 实时广播事件缓冲上限(单个慢消费者 lagging 自动跳过旧事件并继续流式输出)。
const WATCH_CHANNEL_CAP: usize = 512;
/// 已完成 Worker ID 记忆集合上限(确保已完成并被 `cleanup` 回收的前置依赖仍满足后续 `--after` 任务)。
const MAX_COMPLETED_WORKERS: usize = 512;

// ============================
// Wire & Domain Types
// ============================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WorkerPhase {
    Queued,
    Running,
    Verifying,
    Completed,
    VerifyFailed,
    Exited,
}

impl From<WorkerPhase> for vibeterm_ipc::WorkerPhaseDto {
    fn from(value: WorkerPhase) -> Self {
        match value {
            WorkerPhase::Queued => Self::Queued,
            WorkerPhase::Running => Self::Running,
            WorkerPhase::Verifying => Self::Verifying,
            WorkerPhase::Completed => Self::Completed,
            WorkerPhase::VerifyFailed => Self::VerifyFailed,
            WorkerPhase::Exited => Self::Exited,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum InboxEventKind {
    WorkerDone,
    VerifyFailed,
    NeedsHuman,
    WorkerReport,
    WorkerExited,
}

impl InboxEventKind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::WorkerDone => "worker_done",
            Self::VerifyFailed => "verify_failed",
            Self::NeedsHuman => "needs_human",
            Self::WorkerReport => "worker_report",
            Self::WorkerExited => "worker_exited",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct InboxMessage {
    pub id: u64,
    pub kind: InboxEventKind,
    pub from_task_id: TaskId,
    pub from_task_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff_stat: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verify_status: Option<String>,
    pub timestamp_ms: u64,
    pub read: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParentApprovalLevel {
    Supervised,
    AutoApproveWorkspace,
    BypassAllAndSandbox,
}

impl ParentApprovalLevel {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Supervised => "supervised",
            Self::AutoApproveWorkspace => "auto_approve_workspace",
            Self::BypassAllAndSandbox => "bypass_all_and_sandbox",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BridgeWatchEvent {
    pub seq: u64,
    pub ts_ms: u64,
    pub event: String,
    pub task_id: TaskId,
    pub task_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_task_id: Option<TaskId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<TaskStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev_status: Option<TaskStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_phase: Option<WorkerPhase>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_pill: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_status: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<TaskId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct SpawnSpec {
    pub name: String,
    pub prompt: String,
    pub agent: Option<String>,
    /// `None` = 默认策略(Git 仓库内自动建外部 worktree,非 Git 目录直接复用 cwd);
    /// `Some(None)` = 显式要求 `--worktree`(自动生成分支名);
    /// `Some(Some(branch))` = 显式要求 `--worktree <branch>`;
    pub worktree: Option<Option<String>>,
    pub no_worktree: bool,
    pub base_ref: Option<String>,
    pub cwd: Option<String>,
    pub verify_cmd: Option<String>,
    pub max_retries: u32,
    pub after: Vec<TaskId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BridgeSpawnPayload {
    pub task: BridgeTaskInfo,
    pub state: WorkerPhase,
    pub queue_position: usize,
    pub agent: String,
    pub inherited_approval: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verify_cmd: Option<String>,
    pub max_retries: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<TaskId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waiting_on: Vec<TaskId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BridgeInboxPayload {
    pub task_id: TaskId,
    pub unread_remaining: usize,
    pub total_count: usize,
    pub messages: Vec<InboxMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BridgeReportPayload {
    pub delivered_to_task_id: TaskId,
    pub delivered_to_task_name: String,
    pub message_id: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BridgeVerifyPayload {
    pub task: BridgeTaskInfo,
    pub command: String,
    pub passed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub output: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BridgeSetStatusPayload {
    pub task_id: TaskId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_pill: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CleanedWorkerItem {
    pub task_id: TaskId,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_removed: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub branch_deleted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BridgeCleanupPayload {
    pub cleaned: Vec<CleanedWorkerItem>,
    pub skipped: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct VerifyOutcome {
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub output: String,
}

// ============================
// Fleet Runtime State
// ============================

#[derive(Debug, Clone)]
struct ManagedWorker {
    task_id: TaskId,
    parent_task_id: TaskId,
    name: String,
    cwd: String,
    branch: Option<String>,
    agent: String,
    approval: ParentApprovalLevel,
    inherit_agy_trust: bool,
    prompt: String,
    verify_cmd: Option<String>,
    max_verify_retries: u32,
    retries_used: u32,
    depends_on: Vec<TaskId>,
    phase: WorkerPhase,
    term_id: Option<TerminalId>,
    active_marker: Option<String>,
    saw_turn_marker: bool,
    baseline_bytes: u64,
    launch_sent: bool,
    turn_started_at: Option<Instant>,
    consecutive_waiting_ticks: u8,
    waiting_escalated: bool,
    last_escalated_bytes: u64,
}

struct InboxRuntime {
    loaded: HashMap<TaskId, Vec<InboxMessage>>,
    next_msg_id: u64,
    /// 每个接收方最近一次新消息到达时刻(供 1.5s 合并防抖)。
    last_arrival: HashMap<TaskId, Instant>,
    /// 每个接收方已发送过终端唤醒提示的最大消息 ID(防重复唤醒)。
    last_nudged_max_id: HashMap<TaskId, u64>,
}

pub(crate) struct FleetState {
    repo_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    hydrated_hashes: Mutex<HashMap<String, HashMap<String, String>>>,
    verify_sem: Arc<tokio::sync::Semaphore>,
    active_verifiers: Mutex<HashMap<u64, (Option<TaskId>, u32)>>,
    verifier_seq: AtomicU64,
    workers: Mutex<HashMap<TaskId, ManagedWorker>>,
    queue: Mutex<VecDeque<TaskId>>,
    /// 已成功到达 `WorkerPhase::Completed` 的子任务 ID(即使后续被 `cleanup` 回收也不丢失完成态,
    /// 保障依赖它的 `--after` 排队任务仍可解锁)。锁顺序严格位于 `workers` / `queue` 之后。
    completed_workers: Mutex<HashSet<TaskId>>,
    inbox: Mutex<InboxRuntime>,
    spawn_seq: AtomicU64,
    watch_tx: tokio::sync::broadcast::Sender<BridgeWatchEvent>,
    watch_seq: AtomicU64,
}

fn normalize_path_map_key(p: &Path) -> String {
    let canon = vibeterm_config::canonicalize_clean(p).unwrap_or_else(|_| p.to_path_buf());
    let mut s = vibeterm_config::strip_verbatim_drive(&canon.to_string_lossy()).replace('\\', "/");
    while s.len() > 1 && s.ends_with('/') {
        if s.len() == 3 && s.as_bytes()[1] == b':' {
            break;
        }
        s.pop();
    }
    #[cfg(windows)]
    {
        s = s.to_lowercase();
    }
    s
}

impl Default for FleetState {
    fn default() -> Self {
        Self::new()
    }
}

impl FleetState {
    pub(crate) fn new() -> Self {
        let (watch_tx, _) = tokio::sync::broadcast::channel(WATCH_CHANNEL_CAP);
        Self {
            repo_locks: Mutex::new(HashMap::new()),
            hydrated_hashes: Mutex::new(HashMap::new()),
            verify_sem: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_VERIFIERS)),
            active_verifiers: Mutex::new(HashMap::new()),
            verifier_seq: AtomicU64::new(1),
            workers: Mutex::new(HashMap::new()),
            queue: Mutex::new(VecDeque::new()),
            completed_workers: Mutex::new(HashSet::new()),
            inbox: Mutex::new(InboxRuntime {
                loaded: HashMap::new(),
                next_msg_id: 1,
                last_arrival: HashMap::new(),
                last_nudged_max_id: HashMap::new(),
            }),
            spawn_seq: AtomicU64::new(1),
            watch_tx,
            watch_seq: AtomicU64::new(1),
        }
    }

    pub(crate) fn subscribe_watch(&self) -> tokio::sync::broadcast::Receiver<BridgeWatchEvent> {
        self.watch_tx.subscribe()
    }

    pub(crate) fn next_watch_seq(&self) -> u64 {
        self.watch_seq.fetch_add(1, Ordering::Relaxed)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn emit_watch_event(
        &self,
        event: impl Into<String>,
        task_id: TaskId,
        task_name: String,
        parent_task_id: Option<TaskId>,
        status: Option<TaskStatus>,
        prev_status: Option<TaskStatus>,
        worker_phase: Option<WorkerPhase>,
        status_pill: Option<String>,
        branch: Option<String>,
        verify_status: Option<String>,
        depends_on: Vec<TaskId>,
        summary: Option<String>,
    ) {
        let ev = BridgeWatchEvent {
            seq: self.next_watch_seq(),
            ts_ms: crate::now_ms(),
            event: event.into(),
            task_id,
            task_name,
            parent_task_id,
            status,
            prev_status,
            worker_phase,
            status_pill,
            branch,
            verify_status,
            depends_on,
            summary,
        };
        let _ = self.watch_tx.send(ev);
    }

    pub(crate) fn record_completed_worker(&self, task_id: TaskId) {
        let mut set = self
            .completed_workers
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if set.len() >= MAX_COMPLETED_WORKERS && !set.contains(&task_id) {
            if let Some(&oldest) = set.iter().min() {
                set.remove(&oldest);
            }
        }
        set.insert(task_id);
    }

    pub(crate) fn worker_depends_on(&self, task_id: TaskId) -> Vec<TaskId> {
        let map = self.workers.lock().unwrap_or_else(|p| p.into_inner());
        map.get(&task_id)
            .map(|w| w.depends_on.clone())
            .unwrap_or_default()
    }

    /// 检查作用域内是否仍有处于 `Queued | Running | Verifying` 的托管子 Worker(供 `vibeterm watch --until-idle` 使用)。
    pub(crate) fn has_active_workers(
        &self,
        parent_filter: Option<TaskId>,
        target_filter: Option<&HashSet<TaskId>>,
    ) -> bool {
        let map = self.workers.lock().unwrap_or_else(|p| p.into_inner());
        map.values().any(|w| {
            let in_scope = if let Some(targets) = target_filter {
                targets.contains(&w.task_id)
            } else if let Some(pid) = parent_filter {
                w.parent_task_id == pid || w.task_id == pid
            } else {
                true
            };
            in_scope
                && matches!(
                    w.phase,
                    WorkerPhase::Queued | WorkerPhase::Running | WorkerPhase::Verifying
                )
        })
    }

    pub(crate) fn repo_lock(&self, canonical_repo: &Path) -> Arc<tokio::sync::Mutex<()>> {
        let key = normalize_path_map_key(canonical_repo);
        let mut map = self.repo_locks.lock().unwrap_or_else(|p| p.into_inner());
        if map.len() > 128 {
            map.retain(|_, arc| Arc::strong_count(arc) > 1);
        }
        map.entry(key)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub(crate) fn record_hydrated_files(&self, wt_path: &Path, hashes: HashMap<String, String>) {
        if hashes.is_empty() {
            return;
        }
        let key = normalize_path_map_key(wt_path);
        let mut map = self
            .hydrated_hashes
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        map.insert(key, hashes);
    }

    pub(crate) fn clear_hydrated_files(&self, wt_path: &Path) {
        let key = normalize_path_map_key(wt_path);
        if let Ok(mut map) = self.hydrated_hashes.lock() {
            map.remove(&key);
        }
    }

    /// 判断工作树在忽略未改动的水合文件(`.env*` / `.worktreeinclude`)后是否完全干净:
    /// 若存在任何已暂存/未暂存的已跟踪文件改动,或存在非水合/已被修改的未跟踪文件,一律返回 `false`。
    pub(crate) fn is_status_clean_ignoring_hydrated(
        &self,
        wt_path: &Path,
        st: &vibeterm_git::WorktreeStatus,
    ) -> bool {
        if !st.is_dirty {
            return true;
        }
        if st.staged > 0
            || st.unstaged > 0
            || !st.changed_files.is_empty()
            || st.untracked_overflow
            || st.untracked_files.is_empty()
            || st.untracked as usize != st.untracked_files.len()
        {
            return false;
        }
        let key = normalize_path_map_key(wt_path);
        let hydrated = {
            let map = self
                .hydrated_hashes
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            map.get(&key).cloned()
        };
        let Some(hydrated) = hydrated else {
            return false;
        };
        for rel in &st.untracked_files {
            let norm_rel = rel.replace('\\', "/");
            let Some(expected_hash) = hydrated.get(&norm_rel) else {
                return false;
            };
            let candidate = wt_path.join(&norm_rel);
            let Ok(meta) = std::fs::symlink_metadata(&candidate) else {
                return false;
            };
            if !meta.file_type().is_file() || meta.len() > MAX_INCLUDE_FILE_BYTES {
                return false;
            }
            let Ok(bytes) = std::fs::read(&candidate) else {
                return false;
            };
            if blake3::hash(&bytes).to_hex().as_str() != expected_hash {
                return false;
            }
        }
        true
    }

    fn register_verifier(&self, task_id: Option<TaskId>, pid: u32) -> u64 {
        let id = self
            .verifier_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut map = self
            .active_verifiers
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        map.insert(id, (task_id, pid));
        id
    }

    fn unregister_verifier(&self, verifier_id: u64) -> Option<u32> {
        let mut map = self
            .active_verifiers
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        map.remove(&verifier_id).map(|(_, pid)| pid)
    }

    /// 应用退出时终止全部在途的带外验证子进程树,防孤儿测试进程滞留后台。
    pub(crate) fn shutdown_all(&self) {
        let pids: Vec<u32> = {
            let mut map = self
                .active_verifiers
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            map.drain().map(|(_, (_, pid))| pid).collect()
        };
        for pid in pids {
            kill_process_tree_sync(pid);
        }
    }

    pub(crate) fn worker_phase(&self, task_id: TaskId) -> Option<WorkerPhase> {
        let map = self.workers.lock().unwrap_or_else(|p| p.into_inner());
        map.get(&task_id).map(|w| w.phase)
    }

    pub(crate) fn unread_inbox_count(&self, task_id: TaskId) -> usize {
        let mut rt = self.inbox.lock().unwrap_or_else(|p| p.into_inner());
        ensure_inbox_loaded(&mut rt, task_id);
        rt.loaded
            .get(&task_id)
            .map(|v| v.iter().filter(|m| !m.read).count())
            .unwrap_or(0)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn post_inbox_event(
        &self,
        recipient_id: TaskId,
        kind: InboxEventKind,
        from_task_id: TaskId,
        from_task_name: String,
        branch: Option<String>,
        cwd: Option<String>,
        summary: String,
        diff_stat: Option<String>,
        verify_status: Option<String>,
    ) -> u64 {
        self.post_inbox_event_with_watch_override(
            recipient_id,
            kind,
            from_task_id,
            from_task_name,
            branch,
            cwd,
            summary,
            diff_stat,
            verify_status,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn post_inbox_event_with_watch_override(
        &self,
        recipient_id: TaskId,
        kind: InboxEventKind,
        from_task_id: TaskId,
        from_task_name: String,
        branch: Option<String>,
        cwd: Option<String>,
        summary: String,
        diff_stat: Option<String>,
        verify_status: Option<String>,
        watch_event_override: Option<&str>,
    ) -> u64 {
        let mut rt = self.inbox.lock().unwrap_or_else(|p| p.into_inner());
        ensure_inbox_loaded(&mut rt, recipient_id);
        let id = rt.next_msg_id;
        rt.next_msg_id = rt.next_msg_id.saturating_add(1);
        let watch_name = from_task_name.clone();
        let watch_branch = branch.clone();
        let watch_summary = summary.clone();
        let watch_verify = verify_status.clone();
        let msg = InboxMessage {
            id,
            kind,
            from_task_id,
            from_task_name,
            branch,
            cwd,
            summary,
            diff_stat,
            verify_status,
            timestamp_ms: crate::now_ms(),
            read: false,
        };
        let list = rt.loaded.entry(recipient_id).or_default();
        list.push(msg);
        if list.len() > MAX_INBOX_MESSAGES {
            let drop_n = list.len() - MAX_INBOX_MESSAGES;
            list.drain(..drop_n);
        }
        let snapshot = list.clone();
        rt.last_arrival.insert(recipient_id, Instant::now());
        drop(rt);
        persist_inbox_file(recipient_id, &snapshot);

        let (phase_opt, deps) = {
            let workers = self.workers.lock().unwrap_or_else(|p| p.into_inner());
            match workers.get(&from_task_id) {
                Some(w) => (Some(w.phase), w.depends_on.clone()),
                None => (None, Vec::new()),
            }
        };
        let status_opt = match kind {
            InboxEventKind::WorkerDone => Some(TaskStatus::Done),
            InboxEventKind::NeedsHuman => Some(TaskStatus::WaitingInput),
            InboxEventKind::VerifyFailed | InboxEventKind::WorkerExited => Some(TaskStatus::Idle),
            InboxEventKind::WorkerReport => None,
        };
        let event_name = watch_event_override.unwrap_or_else(|| kind.label());
        self.emit_watch_event(
            event_name,
            from_task_id,
            watch_name,
            Some(recipient_id),
            status_opt,
            None,
            phase_opt,
            None,
            watch_branch,
            watch_verify,
            deps,
            Some(watch_summary),
        );
        id
    }

    pub(crate) fn query_inbox(
        &self,
        task_id: TaskId,
        include_all: bool,
        peek_only: bool,
        ack_id: Option<u64>,
        ack_all: bool,
    ) -> BridgeInboxPayload {
        let mut rt = self.inbox.lock().unwrap_or_else(|p| p.into_inner());
        ensure_inbox_loaded(&mut rt, task_id);
        let list = rt.loaded.entry(task_id).or_default();
        let mut dirty = false;

        if ack_all {
            for m in list.iter_mut() {
                if !m.read {
                    m.read = true;
                    dirty = true;
                }
            }
        } else if let Some(target_id) = ack_id {
            for m in list.iter_mut() {
                if m.id == target_id && !m.read {
                    m.read = true;
                    dirty = true;
                }
            }
        }

        let selected: Vec<InboxMessage> = list
            .iter()
            .filter(|m| include_all || !m.read)
            .cloned()
            .collect();

        if !peek_only && ack_id.is_none() && !ack_all {
            for m in list.iter_mut() {
                if !m.read && (include_all || selected.iter().any(|s| s.id == m.id)) {
                    m.read = true;
                    dirty = true;
                }
            }
        }

        let unread_remaining = list.iter().filter(|m| !m.read).count();
        let total_count = list.len();
        let snapshot = if dirty { Some(list.clone()) } else { None };
        if unread_remaining == 0 {
            rt.last_arrival.remove(&task_id);
        }
        drop(rt);

        if let Some(snap) = snapshot {
            persist_inbox_file(task_id, &snap);
        }

        BridgeInboxPayload {
            task_id,
            unread_remaining,
            total_count,
            messages: selected,
        }
    }

    pub(crate) fn remove_task_runtime(&self, task_id: TaskId) {
        let was_completed = {
            let mut w = self.workers.lock().unwrap_or_else(|p| p.into_inner());
            w.remove(&task_id)
                .is_some_and(|removed| removed.phase == WorkerPhase::Completed)
        };
        if was_completed {
            self.record_completed_worker(task_id);
        }
        {
            let mut q = self.queue.lock().unwrap_or_else(|p| p.into_inner());
            q.retain(|&id| id != task_id);
        }
        let pids_to_kill: Vec<u32> = {
            let mut av = self
                .active_verifiers
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let mut pids = Vec::new();
            av.retain(|_, (tid, pid)| {
                if *tid == Some(task_id) {
                    pids.push(*pid);
                    false
                } else {
                    true
                }
            });
            pids
        };
        for pid in pids_to_kill {
            kill_process_tree_sync(pid);
        }
        {
            let mut rt = self.inbox.lock().unwrap_or_else(|p| p.into_inner());
            rt.loaded.remove(&task_id);
            rt.last_arrival.remove(&task_id);
            rt.last_nudged_max_id.remove(&task_id);
        }
        if let Some(path) = inbox_file_path(task_id) {
            let _ = std::fs::remove_file(path);
        }
        if let Ok(base) = vibeterm_config::bridge_runtime_dir() {
            let worker_dir = base.join("workers").join(format!("task-{task_id}"));
            if worker_dir.exists()
                && !crate::skill_sync::has_symlink_component_between(&base, &worker_dir)
            {
                let _ = std::fs::remove_dir_all(&worker_dir);
            }
        }
    }
}

fn inbox_file_path(task_id: TaskId) -> Option<PathBuf> {
    let dir = vibeterm_config::bridge_runtime_dir().ok()?.join("inbox");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join(format!("task-{task_id}.json")))
}

fn ensure_inbox_loaded(rt: &mut InboxRuntime, task_id: TaskId) {
    if rt.loaded.contains_key(&task_id) {
        return;
    }
    let msgs: Vec<InboxMessage> = inbox_file_path(task_id)
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    if let Some(max_id) = msgs.iter().map(|m| m.id).max() {
        if max_id >= rt.next_msg_id {
            rt.next_msg_id = max_id.saturating_add(1);
        }
        // 已从磁盘恢复的旧未读消息不主动触发终端回车打扰,由工头按需查询或等新事件驱动
        rt.last_nudged_max_id.insert(task_id, max_id);
    }
    rt.loaded.insert(task_id, msgs);
}

fn persist_inbox_file(task_id: TaskId, messages: &[InboxMessage]) {
    let Some(path) = inbox_file_path(task_id) else {
        return;
    };
    if let Ok(bytes) = serde_json::to_vec(messages) {
        let _ = vibeterm_config::atomic_write(&path, &bytes);
    }
}

// ============================
// Permission Inheritance & CLI Command Builder
// ============================

/// 感知引号(`'...'`/`"..."`)与 `--` 分隔符的命令行分词器,返回 `(token, was_quoted)`。
/// 防止受控父工头初始 Prompt 字符串内部提到 `--yolo` 等文本时被误判为启动标志导致越权提权。
fn tokenize_cmdline_for_flags(cmdline: &str) -> Vec<(String, bool)> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut was_quoted = false;
    let mut in_tok = false;
    let mut chars = cmdline.chars().peekable();

    while let Some(c) = chars.next() {
        if in_single {
            if c == '\'' {
                in_single = false;
            } else {
                cur.push(c);
            }
        } else if in_double {
            if c == '"' {
                in_double = false;
            } else if c == '\\' {
                if let Some(&nxt) = chars.peek() {
                    if matches!(nxt, '"' | '\\' | '$' | '`') {
                        cur.push(chars.next().unwrap());
                    } else {
                        cur.push(c);
                    }
                } else {
                    cur.push(c);
                }
            } else {
                cur.push(c);
            }
        } else {
            match c {
                '\'' => {
                    in_single = true;
                    was_quoted = true;
                    in_tok = true;
                }
                '"' => {
                    in_double = true;
                    was_quoted = true;
                    in_tok = true;
                }
                c if c.is_whitespace() => {
                    if in_tok {
                        tokens.push((std::mem::take(&mut cur), was_quoted));
                        was_quoted = false;
                        in_tok = false;
                    }
                }
                _ => {
                    cur.push(c);
                    in_tok = true;
                }
            }
        }
    }
    if in_tok {
        tokens.push((cur, was_quoted));
    }
    tokens
}

/// 从父工头 Agent 的启动命令行链判定其权限放行级别:
/// - 严格忽略 `--` 之后的位置参数以及含空格的引号 Prompt 参数;
/// - 绝不误匹配 `--allow-dangerously-skip-permissions`;
/// - 显式 `-s read-only` / `--sandbox read-only` 强制保持 `Supervised`。
pub(crate) fn detect_parent_approval_level(cmdline: &str) -> ParentApprovalLevel {
    let raw_tokens = tokenize_cmdline_for_flags(cmdline);
    let mut level = ParentApprovalLevel::Supervised;
    let mut force_read_only = false;
    let mut i = 0;
    while i < raw_tokens.len() {
        let (tok_str, was_quoted) = &raw_tokens[i];
        let tok = tok_str.as_str();
        if !was_quoted && tok == "--" {
            break;
        }
        // 含空白字符的引号参数必为 Prompt/消息正文而非 CLI 开关
        if *was_quoted && tok.chars().any(char::is_whitespace) {
            i += 1;
            continue;
        }
        let next_val = raw_tokens.get(i + 1).map(|(s, _)| s.as_str());

        if matches!(tok, "-s=read-only" | "--sandbox=read-only") {
            force_read_only = true;
        } else if matches!(tok, "-s" | "--sandbox") && next_val == Some("read-only") {
            force_read_only = true;
            i += 1;
        } else if matches!(
            tok,
            "--dangerously-bypass-approvals-and-sandbox"
                | "-s=danger-full-access"
                | "--sandbox=danger-full-access"
        ) {
            level = ParentApprovalLevel::BypassAllAndSandbox;
        } else if matches!(tok, "-s" | "--sandbox") && next_val == Some("danger-full-access") {
            level = ParentApprovalLevel::BypassAllAndSandbox;
            i += 1;
        } else if level != ParentApprovalLevel::BypassAllAndSandbox {
            if matches!(
                tok,
                "--dangerously-skip-permissions"
                    | "--always-approve"
                    | "--full-auto"
                    | "--yolo"
                    | "--approve-for-me"
                    | "--permission-mode=bypassPermissions"
                    | "--permission-mode=dontAsk"
                    | "--permission-mode=auto"
                    | "--ask-for-approval=never"
                    | "-a=never"
                    | "--mode=auto"
            ) {
                level = ParentApprovalLevel::AutoApproveWorkspace;
            } else if (tok == "--permission-mode"
                && matches!(next_val, Some("bypassPermissions" | "dontAsk" | "auto")))
                || (matches!(tok, "--ask-for-approval" | "-a") && next_val == Some("never"))
                || (tok == "--mode" && next_val == Some("auto"))
            {
                level = ParentApprovalLevel::AutoApproveWorkspace;
                i += 1;
            }
        }
        i += 1;
    }
    if force_read_only {
        ParentApprovalLevel::Supervised
    } else {
        level
    }
}

pub(crate) fn normalize_worker_agent_name(raw: &str) -> Result<&'static str, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "claude" | "claude-code" => Ok("claude"),
        "codex" | "codex-cli" => Ok("codex"),
        "agy" | "antigravity" => Ok("agy"),
        "grok" | "grok-cli" => Ok("grok"),
        "shell" | "sh" => Ok("shell"),
        other => Err(format!(
            "unsupported --agent '{other}' (expected claude, codex, agy, grok, or shell)"
        )),
    }
}

/// 净化传入双引号命令行的短引导文本:剔除双引号与变量展开元字符,但保留连续空格(防含双空格路径被压扁)。
fn sanitize_double_quoted_arg(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '"' | '$' | '`' | '%' | '\\' | '\r' | '\n' | '\0' => ' ',
            c if c < ' ' || c == '\x7f' => ' ',
            other => other,
        })
        .collect::<String>()
        .trim()
        .to_string()
}

/// 生成跨全平台 Shell 安全的子 Worker CLI 启动命令。
/// `bootstrap_prompt` 为指向任务简报 `.md` 文件的单行纯文本(已替换 `\` 为 `/`)。
#[cfg(test)]
pub(crate) fn build_agent_cli_command(
    agent: &str,
    approval: ParentApprovalLevel,
    bootstrap_prompt: &str,
) -> Result<String, String> {
    build_agent_cli_command_with_extra(agent, approval, &[], bootstrap_prompt)
}

pub(crate) fn build_agent_cli_command_with_extra(
    agent: &str,
    approval: ParentApprovalLevel,
    extra_flags: &[String],
    bootstrap_prompt: &str,
) -> Result<String, String> {
    let safe_prompt = sanitize_double_quoted_arg(bootstrap_prompt);
    let extra = if extra_flags.is_empty() {
        String::new()
    } else {
        format!(" {}", extra_flags.join(" "))
    };
    match agent {
        "claude" => match approval {
            ParentApprovalLevel::Supervised => Ok(format!("claude{extra} \"{safe_prompt}\"")),
            ParentApprovalLevel::AutoApproveWorkspace
            | ParentApprovalLevel::BypassAllAndSandbox => Ok(format!(
                "claude --dangerously-skip-permissions{extra} \"{safe_prompt}\""
            )),
        },
        "codex" => match approval {
            ParentApprovalLevel::Supervised => Ok(format!("codex{extra} \"{safe_prompt}\"")),
            ParentApprovalLevel::AutoApproveWorkspace => Ok(format!(
                "codex -a never -s workspace-write{extra} \"{safe_prompt}\""
            )),
            ParentApprovalLevel::BypassAllAndSandbox => Ok(format!(
                "codex --dangerously-bypass-approvals-and-sandbox{extra} \"{safe_prompt}\""
            )),
        },
        "agy" => match approval {
            ParentApprovalLevel::Supervised => Ok(format!("agy{extra} -i \"{safe_prompt}\"")),
            ParentApprovalLevel::AutoApproveWorkspace
            | ParentApprovalLevel::BypassAllAndSandbox => Ok(format!(
                "agy --dangerously-skip-permissions{extra} -i \"{safe_prompt}\""
            )),
        },
        "grok" => match approval {
            ParentApprovalLevel::Supervised => Ok(format!("grok{extra} \"{safe_prompt}\"")),
            ParentApprovalLevel::AutoApproveWorkspace
            | ParentApprovalLevel::BypassAllAndSandbox => {
                Ok(format!("grok --always-approve{extra} \"{safe_prompt}\""))
            }
        },
        other => Err(format!("unsupported conversational agent '{other}'")),
    }
}

const AGY_SETTINGS_MAX_BYTES: u64 = 1024 * 1024;

#[derive(Deserialize)]
struct AgyTrustedSettings {
    #[serde(default)]
    #[serde(rename = "trustedWorkspaces")]
    trusted_workspaces: Vec<String>,
}

fn read_agy_trusted_workspaces_at(settings_path: &Path) -> Vec<String> {
    let Ok(meta) = std::fs::symlink_metadata(settings_path) else {
        return Vec::new();
    };
    if !meta.file_type().is_file() || meta.len() > AGY_SETTINGS_MAX_BYTES {
        return Vec::new();
    }
    let Ok(bytes) = std::fs::read(settings_path) else {
        return Vec::new();
    };
    serde_json::from_slice::<AgyTrustedSettings>(&bytes)
        .map(|s| s.trusted_workspaces)
        .unwrap_or_default()
}

fn read_user_agy_trusted_workspaces() -> Vec<String> {
    let Some(root) = vibeterm_agent_watch::agy::agy_root() else {
        return Vec::new();
    };
    read_agy_trusted_workspaces_at(&root.join("settings.json"))
}

/// 只读检查父工作区(或其所属 Git 主仓库根目录)是否已被用户在 Antigravity CLI 的 `trustedWorkspaces` 中授权信任。
fn is_workspace_trusted_in_list(
    trusted_workspaces: &[String],
    base_cwd: &Path,
    repo_root: Option<&Path>,
) -> bool {
    if trusted_workspaces.is_empty() {
        return false;
    }
    let trusted_keys: std::collections::HashSet<String> = trusted_workspaces
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| normalize_path_map_key(Path::new(s)))
        .collect();
    if trusted_keys.contains(&normalize_path_map_key(base_cwd)) {
        return true;
    }
    if let Some(root) = repo_root {
        if trusted_keys.contains(&normalize_path_map_key(root)) {
            return true;
        }
    }
    false
}

fn is_workspace_trusted_in_agy_settings(base_cwd: &Path, repo_root: Option<&Path>) -> bool {
    let list = read_user_agy_trusted_workspaces();
    is_workspace_trusted_in_list(&list, base_cwd, repo_root)
}

fn push_unique_str(out: &mut Vec<String>, candidate: String) {
    if !candidate.is_empty() && !out.iter().any(|x| x == &candidate) {
        out.push(candidate);
    }
}

/// 构造会话级 `--settings` JSON(仅本会话内存生效,`agy` 官方保证绝不回写用户 `settings.json`):
/// 在保留用户既有 `trustedWorkspaces` 基础上追加新建外部 Worktree 的等价路径形式,
/// 消除 `agy` 因精确路径匹配对每个子 Worktree 重复弹出 `Do you trust the contents of this project?`。
fn build_agy_trusted_overlay_json(
    existing: &[String],
    worker_cwd: &Path,
) -> Result<Vec<u8>, String> {
    let mut merged = Vec::with_capacity(existing.len() + 6);
    for item in existing {
        push_unique_str(&mut merged, item.clone());
    }
    let mut candidates = vec![worker_cwd.to_path_buf()];
    if let Ok(canon) = vibeterm_config::canonicalize_clean(worker_cwd) {
        candidates.push(canon);
    }
    for p in candidates {
        let raw = vibeterm_config::strip_verbatim_drive(&p.to_string_lossy());
        let trimmed = raw.trim_end_matches(['/', '\\']).to_string();
        if !trimmed.is_empty() {
            push_unique_str(&mut merged, trimmed.clone());
            push_unique_str(&mut merged, format!("{trimmed}/"));
            #[cfg(windows)]
            {
                push_unique_str(&mut merged, format!("{trimmed}\\"));
                let slash = trimmed.replace('\\', "/");
                push_unique_str(&mut merged, slash.clone());
                push_unique_str(&mut merged, format!("{slash}/"));
            }
        }
    }
    serde_json::to_vec(&serde_json::json!({
        "trustedWorkspaces": merged,
    }))
    .map_err(|e| format!("serialize agy session settings: {e}"))
}

fn quote_path_for_host_shell(path: &Path) -> String {
    #[cfg(windows)]
    {
        let clean = vibeterm_config::strip_verbatim_drive(&path.to_string_lossy())
            .replace('\\', "/")
            .replace(['\r', '\n', '\0'], "");
        let host_shell = crate::pty_ipc::resolve_server_shell();
        if crate::pty_ipc::is_powershell(&host_shell) {
            return format!("'{}'", clean.replace('\'', "''"));
        }
        return format!("\"{}\"", clean.replace(['"', '%'], ""));
    }
    #[cfg(not(windows))]
    {
        let clean = path.to_string_lossy().replace('\\', "/");
        format!("'{}'", clean.replace('\'', "'\\''"))
    }
}

fn ensure_isolated_worker_runtime_dir(task_id: TaskId) -> Result<PathBuf, String> {
    let base =
        vibeterm_config::bridge_runtime_dir().map_err(|e| format!("bridge_runtime_dir: {e}"))?;
    std::fs::create_dir_all(&base).map_err(|e| format!("create bridge runtime dir: {e}"))?;
    let dir = base.join("workers").join(format!("task-{task_id}"));
    if !create_real_dir_all_within(&base, &dir) {
        return Err("refused worker runtime dir with symlink component".into());
    }
    Ok(dir)
}

fn write_worker_runtime_markdown(
    task_id: TaskId,
    prefix: &str,
    header: &str,
    marker: &str,
    body: &str,
) -> Result<(PathBuf, PathBuf), String> {
    let worker_rt_dir = ensure_isolated_worker_runtime_dir(task_id)?;
    let safe_marker = safe_marker_token(marker);
    let md_path = worker_rt_dir.join(format!("{prefix}-{safe_marker}.md"));
    let formatted = format!("# {header}\n\n{body}\n");
    vibeterm_config::atomic_write(&md_path, formatted.as_bytes())
        .map_err(|e| format!("write worker {prefix}: {e}"))?;
    Ok((worker_rt_dir, md_path))
}

fn inspect_parent_agent_and_approval(
    ctx: &BridgeContext,
    parent_id: TaskId,
    caller_slot_id: Option<u32>,
) -> (Option<String>, ParentApprovalLevel) {
    let Some(dto) = ctx.tasks.task_dto(parent_id).ok().flatten() else {
        return (None, ParentApprovalLevel::Supervised);
    };
    let procs = vibeterm_status::ProcessTable::snapshot();
    // 优先检查发起本次 RPC 的分屏 slot 终端,避免同一任务下另一块分屏的免确认标志串权
    let mut ordered_tids = Vec::with_capacity(dto.terminal_ids.len());
    if let Some(slot) = caller_slot_id {
        if let Ok(Some(slot_tid)) = ctx.tasks.terminal_for_slot(parent_id, slot) {
            ordered_tids.push(slot_tid);
        }
    }
    for &tid in &dto.terminal_ids {
        if !ordered_tids.contains(&tid) {
            ordered_tids.push(tid);
        }
    }
    for tid in ordered_tids {
        if let Some(shell_pid) = ctx.terminals.pid_of(tid) {
            if let Some((kind, _, cmdline)) = procs.detect_agent_cmdline_for_shell(shell_pid) {
                let k = kind.as_str().to_string();
                let level = detect_parent_approval_level(&cmdline);
                if matches!(k.as_str(), "claude" | "codex" | "agy" | "grok") {
                    return (Some(k), level);
                }
            }
        }
    }
    let fallback_kind = ctx
        .tasks
        .agent_kind_of(parent_id)
        .ok()
        .flatten()
        .filter(|k| matches!(k.as_str(), "claude" | "codex" | "agy" | "grok"));
    (fallback_kind, ParentApprovalLevel::Supervised)
}

fn resolve_default_installed_agent() -> Option<&'static str> {
    ["claude", "codex", "agy", "grok"]
        .into_iter()
        .find(|&bin| crate::agent_ipc::is_ai_cli_installed(bin))
}

// ============================
// External Worktree Provisioning (Zero Repo Pollution)
// ============================

pub(crate) fn slugify_branch_component(name: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 24 {
            break;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "worker".into()
    } else {
        trimmed
    }
}

pub(crate) fn validate_branch_name(branch: &str) -> Result<String, String> {
    let b = branch.trim();
    if b.is_empty() {
        return Err("branch name cannot be empty".into());
    }
    if b.starts_with('-') || b.starts_with('/') || b.ends_with('/') || b.ends_with(".lock") {
        return Err(format!("invalid git branch name '{b}'"));
    }
    if b.contains("..") || b.contains("@{") || b.contains('\\') {
        return Err(format!("invalid git branch name '{b}'"));
    }
    if b.chars().any(|c| {
        c <= ' ' || c == '\x7f' || matches!(c, '~' | '^' | ':' | '?' | '*' | '[' | '"' | '\'')
    }) {
        return Err(format!("invalid character in git branch name '{b}'"));
    }
    Ok(b.to_string())
}

fn sanitize_fs_segment(s: &str, fallback: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(|c| c == '-' || c == '.');
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.chars().take(48).collect()
    }
}

fn is_safe_relative_subpath(rel: &str) -> bool {
    let trimmed = rel.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('#')
        || trimmed.contains('*')
        || trimmed.contains('?')
        || vibeterm_config::is_unc_or_device_path(trimmed)
    {
        return false;
    }
    let p = Path::new(trimmed);
    if p.is_absolute() {
        return false;
    }
    p.components().all(|c| matches!(c, Component::Normal(_)))
}

/// 在 `root` 内逐级创建真实目录:若途中任一已存在组件是符号链接或非目录则立即中止返回 `false`,
/// 彻底阻断 Git 跟踪的目录级符号链接(`mode 120000`)引发的工作树外写逃逸。
fn create_real_dir_all_within(root: &Path, target_dir: &Path) -> bool {
    let Ok(rel) = target_dir.strip_prefix(root) else {
        return false;
    };
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        if !matches!(comp, Component::Normal(_)) {
            return false;
        }
        cur.push(comp);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    return false;
                }
            }
            Err(_) => {
                if std::fs::create_dir(&cur).is_err() {
                    return false;
                }
            }
        }
    }
    !crate::skill_sync::has_symlink_component_between(root, target_dir)
}

fn copy_regular_hydrated_file(
    src_anchor: &Path,
    src_path: &Path,
    wt_root: &Path,
    dst_path: &Path,
    max_bytes: u64,
    recorded: &mut HashMap<String, String>,
) -> bool {
    if crate::skill_sync::has_symlink_component_between(src_anchor, src_path) {
        return false;
    }
    let Ok(meta) = std::fs::symlink_metadata(src_path) else {
        return false;
    };
    if !meta.file_type().is_file() || meta.len() > max_bytes {
        return false;
    }
    let Some(dst_parent) = dst_path.parent() else {
        return false;
    };
    if !create_real_dir_all_within(wt_root, dst_parent) {
        return false;
    }
    if std::fs::symlink_metadata(dst_path).is_ok() {
        return false;
    }
    if std::fs::copy(src_path, dst_path).is_err() {
        return false;
    }
    if crate::skill_sync::has_symlink_component_between(wt_root, dst_path) {
        let _ = std::fs::remove_file(dst_path);
        return false;
    }
    if let (Ok(rel), Ok(bytes)) = (dst_path.strip_prefix(wt_root), std::fs::read(dst_path)) {
        let rel_key = rel.to_string_lossy().replace('\\', "/");
        recorded.insert(rel_key, blake3::hash(&bytes).to_hex().to_string());
    }
    true
}

fn hydrate_single_dir_pair(
    source_dir: &Path,
    wt_root: &Path,
    target_dir: &Path,
    recorded: &mut HashMap<String, String>,
) {
    if !create_real_dir_all_within(wt_root, target_dir) {
        return;
    }
    // 1) 当前层级 `.env` / `.env.*`
    if let Ok(rd) = std::fs::read_dir(source_dir) {
        for ent in rd.flatten() {
            let name_os = ent.file_name();
            let Some(name) = name_os.to_str() else {
                continue;
            };
            if !(name == ".env" || name.starts_with(".env.")) {
                continue;
            }
            let src_path = ent.path();
            let dst_path = target_dir.join(name);
            let _ = copy_regular_hydrated_file(
                source_dir,
                &src_path,
                wt_root,
                &dst_path,
                MAX_ENV_COPY_BYTES,
                recorded,
            );
        }
    }

    // 2) 若已存在 `.worktreeinclude`,按安全相对路径复制常规文件并逐级校验无符号链接逃逸
    let include_file = source_dir.join(".worktreeinclude");
    if crate::skill_sync::has_symlink_component_between(source_dir, &include_file) {
        return;
    }
    let Ok(inc_meta) = std::fs::symlink_metadata(&include_file) else {
        return;
    };
    if !inc_meta.file_type().is_file() || inc_meta.len() > 64 * 1024 {
        return;
    }
    let Ok(raw) = std::fs::read_to_string(&include_file) else {
        return;
    };
    let mut copied = 0usize;
    for line in raw.lines() {
        if copied >= MAX_INCLUDE_FILE_COUNT {
            break;
        }
        let rel = line.trim();
        if !is_safe_relative_subpath(rel) {
            continue;
        }
        let src = source_dir.join(rel);
        let dst = target_dir.join(rel);
        if copy_regular_hydrated_file(
            source_dir,
            &src,
            wt_root,
            &dst,
            MAX_INCLUDE_FILE_BYTES,
            recorded,
        ) {
            copied += 1;
        }
    }
}

/// 将主仓库根(以及工头所在相对子目录,若处于子目录内)中的未跟踪 `.env*` 与 `.worktreeinclude` 文件
/// 安全复制到新建外部 Worktree 的对应相对位置,并返回 `(rel_path -> blake3_hex)` 供清理期识别自带水合文件。
fn hydrate_worktree_env_files(
    canonical_repo: &Path,
    source_cwd: &Path,
    canonical_wt: &Path,
) -> HashMap<String, String> {
    let mut recorded = HashMap::new();
    hydrate_single_dir_pair(canonical_repo, canonical_wt, canonical_wt, &mut recorded);
    let canon_source = vibeterm_config::canonicalize_clean(source_cwd)
        .unwrap_or_else(|_| source_cwd.to_path_buf());
    if canon_source != canonical_repo {
        if let Ok(rel_sub) = canon_source.strip_prefix(canonical_repo) {
            if !rel_sub.as_os_str().is_empty()
                && !crate::skill_sync::has_symlink_component_between(canonical_repo, &canon_source)
            {
                let target_sub = canonical_wt.join(rel_sub);
                hydrate_single_dir_pair(&canon_source, canonical_wt, &target_sub, &mut recorded);
            }
        }
    }
    recorded
}

pub(crate) async fn provision_external_worktree(
    fleet: &FleetState,
    source_cwd: &Path,
    worker_name: &str,
    requested_branch: Option<&str>,
    base_ref: Option<&str>,
    seq: u64,
) -> Result<WorktreeRef, String> {
    let repo_common = vibeterm_git::repo_common_root(source_cwd)
        .await
        .map_err(|e| format!("resolve git repository root failed: {e}"))?;
    let canonical_repo =
        vibeterm_config::canonicalize_clean(&repo_common).unwrap_or_else(|_| repo_common.clone());

    let repo_mutex = fleet.repo_lock(&canonical_repo);
    let _repo_guard = repo_mutex.lock().await;

    let fleet_root = vibeterm_config::fleet_worktrees_root()
        .map_err(|e| format!("resolve fleet worktrees root failed: {e}"))?;
    let repo_base_raw = canonical_repo
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("repo");
    let repo_base = sanitize_fs_segment(repo_base_raw, "repo");
    let hash_hex = blake3::hash(canonical_repo.to_string_lossy().as_bytes()).to_hex();
    let hash8 = &hash_hex[..8];
    let bucket_dir = fleet_root.join(format!("{repo_base}-{hash8}"));
    std::fs::create_dir_all(&bucket_dir)
        .map_err(|e| format!("create fleet worktree bucket failed: {e}"))?;

    let existing_branches = vibeterm_git::list_local_branches(&canonical_repo)
        .await
        .unwrap_or_default();

    let (branch_name, branch_exists) = match requested_branch {
        Some(raw) => {
            let valid = validate_branch_name(raw)?;
            let exists = existing_branches.iter().any(|b| b == &valid);
            (valid, exists)
        }
        None => {
            let slug = slugify_branch_component(worker_name);
            let mut candidate = format!("vt/{slug}-{seq}");
            let mut attempt = 0u32;
            while existing_branches.iter().any(|b| b == &candidate) {
                attempt += 1;
                candidate = format!("vt/{slug}-{seq}-{attempt}");
            }
            (candidate, false)
        }
    };

    let dir_slug = sanitize_fs_segment(&branch_name, &format!("worker-{seq}"));
    let mut target_wt = bucket_dir.join(&dir_slug);
    if target_wt.exists() {
        target_wt = bucket_dir.join(format!("{dir_slug}-{seq}"));
    }

    let spec = if branch_exists {
        if base_ref.is_some() {
            return Err(format!(
                "branch '{branch_name}' already exists; omit --base or choose a new branch name"
            ));
        }
        BranchSpec::Existing {
            branch: branch_name.clone(),
        }
    } else if let Some(base) = base_ref.map(str::trim).filter(|s| !s.is_empty()) {
        BranchSpec::NewFromRef {
            branch: branch_name.clone(),
            start_point: base.to_string(),
        }
    } else {
        BranchSpec::NewFromHead {
            branch: branch_name.clone(),
        }
    };

    // 从工头当前 `source_cwd` 执行 `add_worktree`,使 `NewFromHead` 自动基于工头当前分支 HEAD 派生
    let entry = vibeterm_git::add_worktree(source_cwd, &target_wt, spec)
        .await
        .map_err(|e| format!("git worktree add failed: {e}"))?;

    let canonical_wt =
        vibeterm_config::canonicalize_clean(&target_wt).unwrap_or_else(|_| target_wt.clone());
    let hydrated = hydrate_worktree_env_files(&canonical_repo, source_cwd, &canonical_wt);
    fleet.record_hydrated_files(&canonical_wt, hydrated);

    let st = vibeterm_git::worktree_status(&canonical_wt)
        .await
        .unwrap_or_default();
    let head = if !st.head.is_empty() {
        st.head
    } else {
        entry.head
    };
    let branch = st.branch.or(Some(branch_name));

    Ok(WorktreeRef {
        repo_path: vibeterm_config::strip_verbatim_drive(&canonical_repo.to_string_lossy()),
        worktree_path: vibeterm_config::strip_verbatim_drive(&canonical_wt.to_string_lossy()),
        branch,
        head,
        is_dirty: st.is_dirty,
        ahead: st.ahead,
        behind: st.behind,
        status_updated_at: crate::now_ms(),
    })
}

pub(crate) fn is_path_inside_fleet_root(candidate: &Path) -> bool {
    let Ok(root) = vibeterm_config::fleet_worktrees_root() else {
        return false;
    };
    let Ok(canon_root) = vibeterm_config::canonicalize_clean(&root) else {
        return false;
    };
    let Ok(canon_cand) = vibeterm_config::canonicalize_clean(candidate) else {
        return false;
    };
    canon_cand != canon_root && canon_cand.starts_with(&canon_root)
}

/// 带短暂退避重试的 `git worktree remove`:消除 Windows ConPTY / Defender 在 PTY 刚关闭后几十毫秒内
/// 仍持有工作树目录句柄导致的偶发删除失败。
pub(crate) async fn remove_worktree_with_retry(
    repo_path: &Path,
    wt_path: &Path,
    force: bool,
) -> Result<(), vibeterm_git::GitError> {
    let delays_ms: &[u64] = if cfg!(windows) {
        &[40, 100, 250, 500]
    } else {
        &[50]
    };
    let mut last_err = match vibeterm_git::remove_worktree(repo_path, wt_path, force).await {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };
    for &ms in delays_ms {
        if !wt_path.exists() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(ms)).await;
        match vibeterm_git::remove_worktree(repo_path, wt_path, force).await {
            Ok(()) => return Ok(()),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

/// 当用户在 UI 直接关闭(`close_task`)一个绑定了外部 `~/.vibeterm/worktrees/...` 的任务时:
/// 若该工作树无任何未提交业务改动(忽略未改动水合文件),自动移除外部目录并安全清理已合并的 `vt/*` 分支。
pub(crate) async fn auto_cleanup_clean_external_worktree(
    state: &crate::AppState,
    wt: &WorktreeRef,
) {
    let repo_path = PathBuf::from(&wt.repo_path);
    let wt_path = PathBuf::from(&wt.worktree_path);
    if !is_path_inside_fleet_root(&wt_path) || !repo_path.is_dir() || !wt_path.is_dir() {
        return;
    }
    let Some(ref br) = state.bridge else {
        return;
    };
    let Ok(st) = vibeterm_git::worktree_status(&wt_path).await else {
        return;
    };
    if !br.fleet.is_status_clean_ignoring_hydrated(&wt_path, &st) {
        return;
    }
    let lock = br.fleet.repo_lock(&repo_path);
    let _guard = lock.lock().await;
    if remove_worktree_with_retry(&repo_path, &wt_path, true)
        .await
        .is_ok()
    {
        br.fleet.clear_hydrated_files(&wt_path);
        let _ = vibeterm_git::prune_worktrees(&repo_path).await;
        if let Some(ref bname) = wt.branch {
            if bname.starts_with("vt/") && !vibeterm_git::is_protected_branch_name(bname) {
                let _ = vibeterm_git::delete_local_branch(&repo_path, bname, false).await;
            }
        }
    }
}

// ============================
// Out-of-Band Verification Runner (`--verify`)
// ============================

/// 持续排空子进程管道直至 `EOF`(绝不提前关闭读端引发 `SIGPIPE` / `ERROR_BROKEN_PIPE`),
/// 仅在内存中保留前 `head_cap` 字节与末尾 `tail_cap` 字节环形窗口。
async fn drain_pipe_head_tail<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    head_cap: usize,
    tail_cap: usize,
) -> Vec<u8> {
    let mut head = Vec::with_capacity(head_cap.min(32 * 1024));
    let mut tail: VecDeque<u8> = VecDeque::new();
    let mut truncated = false;
    let mut chunk = [0u8; 8192];

    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                let slice = &chunk[..n];
                let head_rem = head_cap.saturating_sub(head.len());
                let to_head = head_rem.min(slice.len());
                if to_head > 0 {
                    head.extend_from_slice(&slice[..to_head]);
                }
                let rest = &slice[to_head..];
                if !rest.is_empty() {
                    if tail_cap == 0 {
                        truncated = true;
                    } else if rest.len() >= tail_cap {
                        truncated = true;
                        tail.clear();
                        tail.extend(rest[rest.len() - tail_cap..].iter().copied());
                    } else {
                        let overflow = (tail.len() + rest.len()).saturating_sub(tail_cap);
                        if overflow > 0 {
                            truncated = true;
                            for _ in 0..overflow {
                                tail.pop_front();
                            }
                        }
                        tail.extend(rest.iter().copied());
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }

    if !truncated && tail.is_empty() {
        return head;
    }
    let mut out = head;
    if truncated {
        out.extend_from_slice(b"\n... [truncated middle stream output] ...\n");
    }
    let (s1, s2) = tail.as_slices();
    out.extend_from_slice(s1);
    out.extend_from_slice(s2);
    out
}

struct VerifierPidGuard<'a> {
    fleet: Option<&'a FleetState>,
    verifier_id: Option<u64>,
    fallback_pid: Option<u32>,
    disarmed: bool,
}

impl<'a> VerifierPidGuard<'a> {
    fn new(fleet: Option<&'a FleetState>, task_id: Option<TaskId>, pid: Option<u32>) -> Self {
        let verifier_id = match (fleet, pid) {
            (Some(f), Some(p)) => Some(f.register_verifier(task_id, p)),
            _ => None,
        };
        Self {
            fleet,
            verifier_id,
            fallback_pid: pid,
            disarmed: false,
        }
    }

    fn disarm(&mut self) {
        if let (Some(f), Some(id)) = (self.fleet, self.verifier_id.take()) {
            let _ = f.unregister_verifier(id);
        }
        self.disarmed = true;
    }
}

impl Drop for VerifierPidGuard<'_> {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        let pid = match (self.fleet, self.verifier_id.take()) {
            (Some(f), Some(id)) => f.unregister_verifier(id).or(self.fallback_pid),
            _ => self.fallback_pid,
        };
        if let Some(p) = pid {
            kill_process_tree_sync(p);
        }
    }
}

#[cfg(test)]
pub(crate) async fn run_verification_command(
    cwd: &Path,
    command_str: &str,
    timeout_secs: u64,
) -> Result<VerifyOutcome, String> {
    run_verification_command_tracked(None, None, cwd, command_str, timeout_secs).await
}

pub(crate) async fn run_verification_command_tracked(
    fleet: Option<&FleetState>,
    task_id: Option<TaskId>,
    cwd: &Path,
    command_str: &str,
    timeout_secs: u64,
) -> Result<VerifyOutcome, String> {
    let trimmed = command_str.trim();
    if trimmed.is_empty() {
        return Err("verification command cannot be empty".into());
    }
    if !cwd.is_dir() {
        return Err(format!(
            "working directory does not exist: {}",
            cwd.display()
        ));
    }

    let _permit = match fleet {
        Some(f) => Some(
            f.verify_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| "verifier semaphore closed".to_string())?,
        ),
        None => None,
    };

    let clamped_timeout = timeout_secs.clamp(2, MAX_VERIFY_TIMEOUT_SECS);
    let started = Instant::now();

    #[cfg(unix)]
    let mut cmd = {
        let mut c = tokio::process::Command::new("/bin/sh");
        c.args(["-c", trimmed]);
        // 独立进程组:超时或取消时整组 SIGKILL,防止测试子进程滞留后台成孤儿
        c.process_group(0);
        c
    };

    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt;
        let mut c = tokio::process::Command::new("cmd.exe");
        // 使用 raw_arg 包裹最外层引号配合 `/s`,防止 Rust 标准库 C-runtime 转义破坏 cmd.exe 引号语法
        c.arg("/d")
            .arg("/s")
            .arg("/c")
            .raw_arg(format!("\"{trimmed}\""));
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        c.env("PYTHONUTF8", "1");
        c.env("PYTHONIOENCODING", "utf-8");
        c.env("PATH", crate::agent_ipc::build_windows_search_path());
        c
    };

    if let Ok(envfile) = EnvFile::load() {
        for (k, v) in envfile.to_env_pairs() {
            if !k.is_empty() && !k.contains('=') && !k.contains('\0') && !v.contains('\0') {
                cmd.env(k, v);
            }
        }
    }

    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn verification command: {e}"))?;
    let child_pid = child.id();
    let mut pid_guard = VerifierPidGuard::new(fleet, task_id, child_pid);

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "missing stdout pipe".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "missing stderr pipe".to_string())?;

    const HEAD_CAP: usize = 32 * 1024;
    const TAIL_CAP: usize = 96 * 1024;
    let out_handle = tokio::spawn(drain_pipe_head_tail(stdout, HEAD_CAP, TAIL_CAP));
    let err_handle = tokio::spawn(drain_pipe_head_tail(stderr, HEAD_CAP, TAIL_CAP));

    let wait_res = tokio::time::timeout(Duration::from_secs(clamped_timeout), child.wait()).await;
    let duration_ms = started.elapsed().as_millis() as u64;

    let (timed_out, exit_code, passed) = match wait_res {
        Ok(Ok(status)) => {
            pid_guard.disarm();
            (false, status.code(), status.success())
        }
        Ok(Err(e)) => {
            out_handle.abort();
            err_handle.abort();
            return Err(format!("wait verification process failed: {e}"));
        }
        Err(_) => {
            kill_process_tree(child_pid).await;
            let _ = child.kill().await;
            let _ = child.wait().await;
            pid_guard.disarm();
            (true, None, false)
        }
    };

    let out_bytes = tokio::time::timeout(Duration::from_millis(800), out_handle)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    let err_bytes = tokio::time::timeout(Duration::from_millis(800), err_handle)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();

    let mut combined = String::new();
    let out_stripped = vibeterm_status::strip_ansi_bytes(&out_bytes);
    let err_stripped = vibeterm_status::strip_ansi_bytes(&err_bytes);
    let out_clean = String::from_utf8_lossy(&out_stripped);
    let err_clean = String::from_utf8_lossy(&err_stripped);
    if !out_clean.trim().is_empty() {
        combined.push_str(out_clean.trim());
    }
    if !err_clean.trim().is_empty() {
        if !combined.is_empty() {
            combined.push_str("\n--- stderr ---\n");
        }
        combined.push_str(err_clean.trim());
    }
    if timed_out {
        if !combined.is_empty() {
            combined.push('\n');
        }
        combined.push_str(&format!(
            "[Verification timed out after {clamped_timeout}s and was terminated]"
        ));
    }

    Ok(VerifyOutcome {
        passed,
        exit_code,
        timed_out,
        duration_ms,
        output: summarize_verify_output(&combined, 12_000),
    })
}

fn kill_process_tree_sync(pid: u32) {
    #[cfg(unix)]
    {
        if pid > 1 && pid <= i32::MAX as u32 {
            // SAFETY: child 已通过 process_group(0) 建立以自身 pid 为 pgid 的独立进程组,负 pid 杀整组。
            unsafe {
                let _ = libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .creation_flags(0x0800_0000)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

async fn kill_process_tree(pid: Option<u32>) {
    if let Some(p) = pid {
        kill_process_tree_sync(p);
    }
}

fn summarize_verify_output(raw: &str, max_chars: usize) -> String {
    let total = raw.chars().count();
    if total <= max_chars {
        return raw.to_string();
    }
    let head_budget = max_chars / 4;
    let tail_budget = max_chars.saturating_sub(head_budget + 48);
    let head: String = raw.chars().take(head_budget).collect();
    let tail: String = raw
        .chars()
        .rev()
        .take(tail_budget)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("{head}\n\n... [truncated middle output] ...\n\n{tail}")
}

fn truncate_summary(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let head: String = trimmed.chars().take(max_chars).collect();
    format!("{head}...")
}

async fn summarize_git_diff_stat(cwd_str: &str) -> Option<String> {
    let path = crate::safe_cwd(cwd_str)?;
    let st = vibeterm_git::worktree_status(&path).await.ok()?;
    let branch_part = st
        .branch
        .as_deref()
        .map(|b| format!("branch {b}: "))
        .unwrap_or_default();
    if !st.is_dirty && st.ahead == 0 {
        return Some(format!("{branch_part}clean (0 uncommitted, +0 ahead)"));
    }
    Some(format!(
        "{branch_part}+{} ahead, {} staged, {} unstaged, {} untracked",
        st.ahead, st.staged, st.unstaged, st.untracked
    ))
}

// ============================
// Fleet Operations (`spawn`, `inbox`, `report`, `verify`, `set-status`, `cleanup`)
// ============================

#[derive(Debug, Clone, PartialEq, Eq)]
enum DepState {
    Ready,
    Waiting(Vec<TaskId>),
    Failed(TaskId, String),
}

pub(crate) fn format_dep_ids(ids: &[TaskId]) -> String {
    ids.iter()
        .map(|id| format!("#{id}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// 评估某子 Worker 的 `--after` 依赖是否全部满足、仍在等待、或已有前置依赖失败/退出/被关闭。
fn evaluate_worker_dependencies<F>(
    depends_on: &[TaskId],
    workers: &HashMap<TaskId, ManagedWorker>,
    completed_workers: &HashSet<TaskId>,
    mut task_dto_lookup: F,
) -> DepState
where
    F: FnMut(TaskId) -> Option<vibeterm_ipc::TaskDto>,
{
    if depends_on.is_empty() {
        return DepState::Ready;
    }
    let mut waiting = Vec::new();
    for &dep_id in depends_on {
        if completed_workers.contains(&dep_id) {
            continue;
        }
        if let Some(dep_w) = workers.get(&dep_id) {
            match dep_w.phase {
                WorkerPhase::Completed => {}
                WorkerPhase::VerifyFailed => {
                    return DepState::Failed(
                        dep_id,
                        format!(
                            "dependency worker #{dep_id} \"{}\" failed verification",
                            dep_w.name
                        ),
                    );
                }
                WorkerPhase::Exited => {
                    return DepState::Failed(
                        dep_id,
                        format!(
                            "dependency worker #{dep_id} \"{}\" exited before completing",
                            dep_w.name
                        ),
                    );
                }
                WorkerPhase::Queued | WorkerPhase::Running | WorkerPhase::Verifying => {
                    if task_dto_lookup(dep_id).is_none() {
                        return DepState::Failed(
                            dep_id,
                            format!(
                                "dependency worker #{dep_id} \"{}\" was closed before completing",
                                dep_w.name
                            ),
                        );
                    }
                    waiting.push(dep_id);
                }
            }
            continue;
        }
        match task_dto_lookup(dep_id) {
            None => {
                return DepState::Failed(
                    dep_id,
                    format!("dependency task #{dep_id} was closed before completing"),
                );
            }
            Some(dto) => {
                if dto.verify_status.as_deref() == Some("failed") {
                    return DepState::Failed(
                        dep_id,
                        format!(
                            "dependency task #{dep_id} \"{}\" failed verification",
                            dto.name
                        ),
                    );
                }
                if !matches!(dto.status, TaskStatus::Done | TaskStatus::Idle) {
                    waiting.push(dep_id);
                }
            }
        }
    }
    if waiting.is_empty() {
        DepState::Ready
    } else {
        DepState::Waiting(waiting)
    }
}

/// 检测给 `node_id` 添加 `new_deps` 依赖边后是否会在已有 DAG 中形成环路。
fn has_dependency_cycle(
    node_id: TaskId,
    new_deps: &[TaskId],
    workers: &HashMap<TaskId, ManagedWorker>,
) -> bool {
    let mut stack: Vec<TaskId> = new_deps.to_vec();
    let mut visited: HashSet<TaskId> = HashSet::new();
    while let Some(cur) = stack.pop() {
        if cur == node_id {
            return true;
        }
        if !visited.insert(cur) {
            continue;
        }
        if let Some(w) = workers.get(&cur) {
            stack.extend_from_slice(&w.depends_on);
        }
    }
    false
}

pub(crate) async fn handle_spawn(
    ctx: &Arc<BridgeContext>,
    caller_task_id: Option<TaskId>,
    caller_slot_id: Option<u32>,
    spec: SpawnSpec,
) -> Result<BridgeSpawnPayload, (i32, String)> {
    let parent_id = caller_task_id.ok_or_else(|| {
        (
            1,
            "vibeterm spawn must be invoked from inside an active VibeTerm task terminal".into(),
        )
    })?;
    let name = spec.name.trim().to_string();
    if name.is_empty() {
        return Err((2, "--name <title> cannot be empty".into()));
    }
    let prompt = spec.prompt.trim().to_string();
    if prompt.is_empty() {
        return Err((2, "--prompt <task> cannot be empty".into()));
    }

    // 硬性两层深度锁(`max_depth = 1`):子 Worker 严禁再次派生孙任务
    match ctx.tasks.parent_of(parent_id) {
        Ok(Some(grand_id)) => {
            return Err((
                2,
                format!(
                    "child worker task #{parent_id} cannot spawn sub-workers (max_depth = 1). Report back to parent Foreman #{grand_id} via 'vibeterm report' instead."
                ),
            ));
        }
        Ok(None) => {}
        Err(_) => return Err((1, format!("caller task #{parent_id} not found"))),
    }

    if ctx.spawn_task_pty.is_none() {
        return Err((
            1,
            "PTY spawner is unavailable in this bridge context".into(),
        ));
    }

    let parent_dto = ctx
        .tasks
        .task_dto(parent_id)
        .ok()
        .flatten()
        .ok_or_else(|| (1, format!("parent task #{parent_id} not found")))?;

    // 0) 去重并前置校验 `--after` 依赖 DAG(在供应外部 Worktree 之前快速失败,避免留垃圾工作树)
    let mut depends_on: Vec<TaskId> = Vec::new();
    for dep_id in spec.after {
        if !depends_on.contains(&dep_id) {
            depends_on.push(dep_id);
        }
    }
    if !depends_on.is_empty() {
        let workers = ctx
            .bridge
            .fleet
            .workers
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let completed = ctx
            .bridge
            .fleet
            .completed_workers
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        for &dep_id in &depends_on {
            if dep_id == parent_id {
                return Err((
                    2,
                    format!(
                        "--after #{dep_id} cannot depend on its own parent Foreman task #{parent_id}"
                    ),
                ));
            }
            if completed.contains(&dep_id) {
                continue;
            }
            if let Some(dep_w) = workers.get(&dep_id) {
                if dep_w.parent_task_id != parent_id {
                    return Err((
                        2,
                        format!(
                            "--after #{dep_id} belongs to another Foreman (#{}); dependencies must belong to Foreman #{parent_id}",
                            dep_w.parent_task_id
                        ),
                    ));
                }
                if matches!(dep_w.phase, WorkerPhase::VerifyFailed | WorkerPhase::Exited) {
                    return Err((
                        2,
                        format!(
                            "--after #{dep_id} \"{}\" already terminated with phase {:?}; cannot schedule dependent worker",
                            dep_w.name, dep_w.phase
                        ),
                    ));
                }
            } else if let Some(dto) = ctx.tasks.task_dto(dep_id).ok().flatten() {
                if dto.parent_task_id.is_some() && dto.parent_task_id != Some(parent_id) {
                    return Err((
                        2,
                        format!(
                            "--after #{dep_id} \"{}\" belongs to another Foreman",
                            dto.name
                        ),
                    ));
                }
                if dto.verify_status.as_deref() == Some("failed") {
                    return Err((
                        2,
                        format!(
                            "--after #{dep_id} \"{}\" already failed verification",
                            dto.name
                        ),
                    ));
                }
            } else {
                return Err((2, format!("--after dependency task #{dep_id} not found")));
            }
        }
    }

    // 1) 解析父任务 CWD 与指定 `--cwd`
    let picked_parent_term = pick_target_terminal(ctx, &parent_dto, None).map(|(tid, _)| tid);
    let base_cwd_str = match spec.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(explicit) => {
            let expanded = crate::expand_path_str(explicit);
            let clean = vibeterm_config::strip_verbatim_drive(&expanded);
            if vibeterm_config::is_unc_or_device_path(&clean) || !Path::new(&clean).is_dir() {
                return Err((2, format!("--cwd directory is not accessible: {explicit}")));
            }
            clean
        }
        None => live_cwd_for_task(ctx, &parent_dto, picked_parent_term).unwrap_or_else(|| {
            dirs::home_dir()
                .map(|p| vibeterm_config::strip_verbatim_drive(&p.to_string_lossy()))
                .unwrap_or_else(|| ".".into())
        }),
    };

    // 2) 解析目标 Agent 与父工头权限继承等级(Inherit & Cap)
    let (parent_agent, raw_parent_approval) =
        inspect_parent_agent_and_approval(ctx, parent_id, caller_slot_id);
    let chosen_agent: String = match spec.agent.as_deref() {
        Some(raw) => normalize_worker_agent_name(raw)
            .map_err(|e| (2, e))?
            .to_string(),
        None => parent_agent
            .clone()
            .or_else(|| resolve_default_installed_agent().map(str::to_owned))
            .ok_or_else(|| {
                (
                    1,
                    "no supported AI CLI (claude, codex, agy, grok) found in PATH; specify --agent explicitly".into(),
                )
            })?,
    };
    // 受控人工确认模式下的对话式 AI 工头严禁借 `--agent shell` 绕过其自身的 Bash 确认框静默跑任意脚本
    if chosen_agent == "shell"
        && parent_agent.is_some()
        && raw_parent_approval == ParentApprovalLevel::Supervised
    {
        return Err((
            3,
            "Foreman AI is running in supervised confirmation mode; autonomous '--agent shell' workers are blocked without auto-approval."
                .into(),
        ));
    }
    // 跨厂商沙箱封顶:若父工头是带 workspace-write 沙箱的 Codex(`AutoApproveWorkspace`),
    // 派生无内核沙箱的其他厂商 CLI 时降回 `Supervised`,绝不静默剥离沙箱边界。
    let parent_approval = if parent_agent.as_deref() == Some("codex")
        && raw_parent_approval == ParentApprovalLevel::AutoApproveWorkspace
        && chosen_agent != "codex"
    {
        ParentApprovalLevel::Supervised
    } else {
        raw_parent_approval
    };
    if chosen_agent != "shell" && !crate::agent_ipc::is_ai_cli_installed(&chosen_agent) {
        return Err((
            1,
            format!("agent CLI '{chosen_agent}' was not found in PATH"),
        ));
    }

    let seq = ctx
        .bridge
        .fleet
        .spawn_seq
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    // 3) 外部 Worktree 隔离供应(Git 仓库默认启用,`--no-worktree` 可显式豁免)
    let base_cwd_path = PathBuf::from(&base_cwd_str);
    let worktree_ref: Option<WorktreeRef> = if spec.no_worktree {
        None
    } else {
        let is_repo = vibeterm_git::is_git_repo(&base_cwd_path)
            .await
            .unwrap_or(false);
        match (&spec.worktree, is_repo) {
            (Some(_), false) => {
                return Err((
                    2,
                    format!(
                        "--worktree requested, but '{}' is not inside a git repository",
                        base_cwd_path.display()
                    ),
                ));
            }
            (_, false) => None,
            (wt_opt, true) => {
                let req_branch = wt_opt.as_ref().and_then(|inner| inner.as_deref());
                let wt = provision_external_worktree(
                    &ctx.bridge.fleet,
                    &base_cwd_path,
                    &name,
                    req_branch,
                    spec.base_ref.as_deref(),
                    seq,
                )
                .await
                .map_err(|e| (1, e))?;
                Some(wt)
            }
        }
    };

    let effective_cwd = worktree_ref
        .as_ref()
        .map(|w| w.worktree_path.clone())
        .unwrap_or_else(|| base_cwd_str.clone());
    let effective_branch = worktree_ref
        .as_ref()
        .and_then(|w| w.branch.clone())
        .or_else(|| read_git_head_branch_fast(Path::new(&effective_cwd)));

    let max_retries = if chosen_agent == "shell" {
        0
    } else {
        spec.max_retries.min(HARD_MAX_VERIFY_RETRIES)
    };
    let verify_cmd = spec
        .verify_cmd
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    // 仅当父任务本身已是受用户信任的 `agy` 工头,或父工作区/所属 Git 主仓库已在 `agy` 的 `trustedWorkspaces` 中登记时,
    // 才通过会话级 `--settings`(绝不落盘修改 `~/.gemini`)把派生出的外部 Worktree 继承为受信任目录。
    let repo_root_for_trust = worktree_ref.as_ref().map(|w| PathBuf::from(&w.repo_path));
    let inherit_agy_trust = chosen_agent == "agy"
        && (parent_agent.as_deref() == Some("agy")
            || is_workspace_trusted_in_agy_settings(
                &base_cwd_path,
                repo_root_for_trust.as_deref(),
            ));

    // 4) 在父工头任务下创建侧栏子任务条目
    let initial_verify = verify_cmd.as_ref().map(|_| "pending".to_string());
    let initial_pill = if depends_on.is_empty() {
        "queued".to_string()
    } else {
        format!("⏳ after {}", format_dep_ids(&depends_on))
    };
    let child_id = ctx
        .tasks
        .create_child(
            parent_id,
            name.clone(),
            Some(effective_cwd.clone()),
            worktree_ref.clone(),
            Some(initial_pill.clone()),
            initial_verify.clone(),
        )
        .map_err(|e| (1, format!("create child task failed: {e}")))?;

    let managed = ManagedWorker {
        task_id: child_id,
        parent_task_id: parent_id,
        name: name.clone(),
        cwd: effective_cwd.clone(),
        branch: effective_branch.clone(),
        agent: chosen_agent.clone(),
        approval: parent_approval,
        inherit_agy_trust,
        prompt,
        verify_cmd: verify_cmd.clone(),
        max_verify_retries: max_retries,
        retries_used: 0,
        depends_on: depends_on.clone(),
        phase: WorkerPhase::Queued,
        term_id: None,
        active_marker: None,
        saw_turn_marker: false,
        baseline_bytes: 0,
        launch_sent: false,
        turn_started_at: None,
        consecutive_waiting_ticks: 0,
        waiting_escalated: false,
        last_escalated_bytes: 0,
    };

    {
        let mut workers = ctx
            .bridge
            .fleet
            .workers
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if !depends_on.is_empty() && has_dependency_cycle(child_id, &depends_on, &workers) {
            let _ = ctx.tasks.close(child_id);
            return Err((
                2,
                format!("--after dependency cycle detected for task #{child_id}"),
            ));
        }
        workers.insert(child_id, managed);
    }
    {
        let mut q = ctx
            .bridge
            .fleet
            .queue
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        q.push_back(child_id);
    }

    ctx.bridge.fleet.emit_watch_event(
        "worker_spawned",
        child_id,
        name.clone(),
        Some(parent_id),
        Some(TaskStatus::Idle),
        None,
        Some(WorkerPhase::Queued),
        Some(initial_pill),
        effective_branch.clone(),
        initial_verify.clone(),
        depends_on.clone(),
        None,
    );

    // 5) 立即驱动并发池队列:依赖已满足且槽位未满则当场分配无头 PTY 并启动 Worker
    pump_worker_queue(ctx).await;

    let (phase, queue_pos, waiting_on) = {
        let workers = ctx
            .bridge
            .fleet
            .workers
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let q = ctx
            .bridge
            .fleet
            .queue
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let completed = ctx
            .bridge
            .fleet
            .completed_workers
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let ph = workers
            .get(&child_id)
            .map(|w| w.phase)
            .unwrap_or(WorkerPhase::Queued);
        if ph == WorkerPhase::Queued {
            let dep_st = workers
                .get(&child_id)
                .map(|w| {
                    evaluate_worker_dependencies(&w.depends_on, &workers, &completed, |id| {
                        ctx.tasks.task_dto(id).ok().flatten()
                    })
                })
                .unwrap_or(DepState::Ready);
            match dep_st {
                DepState::Waiting(missing) => (ph, 0, missing),
                DepState::Ready | DepState::Failed(_, _) => {
                    let mut ready_pos = 0usize;
                    let mut found_pos = 0usize;
                    for &qid in q.iter() {
                        let is_ready = workers.get(&qid).is_some_and(|w| {
                            w.phase == WorkerPhase::Queued
                                && matches!(
                                    evaluate_worker_dependencies(
                                        &w.depends_on,
                                        &workers,
                                        &completed,
                                        |id| ctx.tasks.task_dto(id).ok().flatten()
                                    ),
                                    DepState::Ready
                                )
                        });
                        if is_ready {
                            ready_pos += 1;
                            if qid == child_id {
                                found_pos = ready_pos;
                                break;
                            }
                        }
                    }
                    (ph, found_pos, Vec::new())
                }
            }
        } else {
            (ph, 0, Vec::new())
        }
    };

    if let Some(cb) = &ctx.on_tasks_dirty {
        cb();
    }

    let task_info = BridgeTaskInfo {
        id: child_id,
        name,
        is_self: false,
        status: if phase == WorkerPhase::Running {
            TaskStatus::Running
        } else {
            TaskStatus::Idle
        },
        agent: if chosen_agent == "shell" {
            None
        } else {
            Some(chosen_agent.clone())
        },
        cwd: Some(effective_cwd.clone()),
        branch: effective_branch.clone(),
        last_output: None,
        parent_task_id: Some(parent_id),
        status_pill: ctx
            .tasks
            .task_dto(child_id)
            .ok()
            .flatten()
            .and_then(|d| d.status_pill),
        verify_status: initial_verify,
        worker_phase: Some(phase),
        depends_on: depends_on.clone(),
        unread_inbox: 0,
    };

    Ok(BridgeSpawnPayload {
        task: task_info,
        state: phase,
        queue_position: queue_pos,
        agent: chosen_agent,
        inherited_approval: parent_approval.as_str().to_string(),
        worktree_path: worktree_ref.map(|w| w.worktree_path),
        branch: effective_branch,
        verify_cmd,
        max_retries,
        depends_on,
        waiting_on,
    })
}

pub(crate) async fn handle_inbox(
    ctx: &BridgeContext,
    caller_task_id: Option<TaskId>,
    include_all: bool,
    peek_only: bool,
    ack_id: Option<u64>,
    ack_all: bool,
) -> Result<BridgeInboxPayload, (i32, String)> {
    let me = caller_task_id.ok_or_else(|| {
        (
            1,
            "caller task could not be resolved (VIBETERM_TASK_ID missing)".into(),
        )
    })?;
    Ok(ctx
        .bridge
        .fleet
        .query_inbox(me, include_all, peek_only, ack_id, ack_all))
}

pub(crate) async fn handle_report(
    ctx: &BridgeContext,
    caller_task_id: Option<TaskId>,
    target_query: Option<&str>,
    message: &str,
    status_pill: Option<&str>,
) -> Result<BridgeReportPayload, (i32, String)> {
    let me = caller_task_id.ok_or_else(|| {
        (
            1,
            "caller task could not be resolved (VIBETERM_TASK_ID missing)".into(),
        )
    })?;
    let trimmed = message.trim();
    if trimmed.is_empty() {
        return Err((2, "report message cannot be empty".into()));
    }

    let infos = crate::bridge::collect_task_infos(ctx, Some(me)).await;
    let me_info = infos
        .iter()
        .find(|t| t.id == me)
        .cloned()
        .ok_or_else(|| (1, format!("caller task #{me} not found")))?;

    let recipient = match target_query.map(str::trim).filter(|s| !s.is_empty()) {
        Some(q) => resolve_target_from_list(&infos, q, Some(me)).map_err(|e| (1, e))?,
        None => {
            let parent_id = ctx
                .tasks
                .parent_of(me)
                .ok()
                .flatten()
                .ok_or_else(|| {
                    (
                        2,
                        "current task has no parent Foreman; pass --to <target> to specify a recipient task".into(),
                    )
                })?;
            infos
                .iter()
                .find(|t| t.id == parent_id)
                .cloned()
                .ok_or_else(|| {
                    (
                        1,
                        format!("parent Foreman task #{parent_id} no longer exists"),
                    )
                })?
        }
    };

    if recipient.id == me {
        return Err((2, "cannot report to your own task".into()));
    }

    if let Some(pill) = status_pill {
        if ctx
            .tasks
            .set_status_pill(me, Some(pill.to_string()))
            .unwrap_or(false)
        {
            if let Some(cb) = &ctx.on_tasks_dirty {
                cb();
            }
        }
    }

    let diff_stat = match me_info.cwd.as_deref() {
        Some(c) => summarize_git_diff_stat(c).await,
        None => None,
    };
    let msg_id = ctx.bridge.fleet.post_inbox_event(
        recipient.id,
        InboxEventKind::WorkerReport,
        me_info.id,
        me_info.name,
        me_info.branch,
        me_info.cwd,
        truncate_summary(trimmed, 1200),
        diff_stat,
        me_info.verify_status,
    );

    Ok(BridgeReportPayload {
        delivered_to_task_id: recipient.id,
        delivered_to_task_name: recipient.name,
        message_id: msg_id,
    })
}

pub(crate) async fn handle_verify(
    ctx: &BridgeContext,
    caller_task_id: Option<TaskId>,
    target_query: Option<&str>,
    command: &str,
    timeout_secs: u64,
) -> Result<BridgeVerifyPayload, (i32, String)> {
    let me = caller_task_id.ok_or_else(|| {
        (
            1,
            "vibeterm verify must be invoked from inside an active VibeTerm task terminal".into(),
        )
    })?;
    let infos = crate::bridge::collect_task_infos(ctx, Some(me)).await;
    let target = match target_query.map(str::trim).filter(|s| !s.is_empty()) {
        Some(q) => resolve_target_from_list(&infos, q, Some(me)).map_err(|e| (1, e))?,
        None => infos
            .into_iter()
            .find(|t| t.id == me)
            .ok_or_else(|| (1, format!("task #{me} not found")))?,
    };

    // 归属边界校验:子 Worker 只能对自身执行 verify;顶层工头只能对自身或直属子 Worker 执行 verify,
    // 禁止跨仓库向无关任务目录远程投递任意 Shell 命令。
    let caller_parent = ctx.tasks.parent_of(me).ok().flatten();
    if caller_parent.is_some() {
        if target.id != me {
            return Err((
                2,
                format!(
                    "child worker #{me} may only verify its own worktree (refused target #{})",
                    target.id
                ),
            ));
        }
    } else if target.id != me && target.parent_task_id != Some(me) {
        return Err((
            2,
            format!(
                "task #{} \"{}\" is neither your own task nor a child worker of Foreman #{me}",
                target.id, target.name
            ),
        ));
    }

    let cwd_str = target.cwd.as_deref().ok_or_else(|| {
        (
            1,
            format!("task \"{}\" has no working directory", target.name),
        )
    })?;
    let cwd_path = crate::safe_cwd(cwd_str)
        .ok_or_else(|| (1, format!("working directory is not accessible: {cwd_str}")))?;

    if ctx
        .tasks
        .set_verify_status(target.id, Some("running".into()))
        .unwrap_or(false)
    {
        if let Some(cb) = &ctx.on_tasks_dirty {
            cb();
        }
    }

    let outcome = run_verification_command_tracked(
        Some(&ctx.bridge.fleet),
        Some(target.id),
        &cwd_path,
        command,
        timeout_secs,
    )
    .await
    .map_err(|e| {
        let _ = ctx
            .tasks
            .set_verify_status(target.id, Some("failed".into()));
        if let Some(cb) = &ctx.on_tasks_dirty {
            cb();
        }
        (1, e)
    })?;

    let status_label = if outcome.passed { "passed" } else { "failed" };
    let _ = ctx
        .tasks
        .set_verify_status(target.id, Some(status_label.to_string()));
    if let Some(cb) = &ctx.on_tasks_dirty {
        cb();
    }

    let mut updated_target = target;
    updated_target.verify_status = Some(status_label.to_string());
    Ok(BridgeVerifyPayload {
        task: updated_target,
        command: command.trim().to_string(),
        passed: outcome.passed,
        exit_code: outcome.exit_code,
        timed_out: outcome.timed_out,
        duration_ms: outcome.duration_ms,
        output: outcome.output,
    })
}

pub(crate) fn handle_set_status(
    ctx: &BridgeContext,
    caller_task_id: Option<TaskId>,
    pill: Option<String>,
) -> Result<BridgeSetStatusPayload, (i32, String)> {
    let me = caller_task_id.ok_or_else(|| {
        (
            1,
            "caller task could not be resolved (VIBETERM_TASK_ID missing)".into(),
        )
    })?;
    let changed = ctx
        .tasks
        .set_status_pill(me, pill)
        .map_err(|e| (1, format!("set status pill failed: {e}")))?;
    if changed {
        if let Some(cb) = &ctx.on_tasks_dirty {
            cb();
        }
    }
    let current = ctx
        .tasks
        .task_dto(me)
        .ok()
        .flatten()
        .and_then(|d| d.status_pill);
    Ok(BridgeSetStatusPayload {
        task_id: me,
        status_pill: current,
    })
}

fn close_task_floating_window_if_any(app: Option<&tauri::AppHandle>, task_id: TaskId) {
    let Some(app) = app else { return };
    let label = format!("floating-{task_id}");
    if let Some(w) = app.get_webview_window(&label) {
        let _ = w.close();
    } else {
        let _ = app.emit("floating_closed", &label);
    }
}

pub(crate) async fn handle_cleanup(
    ctx: &Arc<BridgeContext>,
    caller_task_id: Option<TaskId>,
    target_query: Option<&str>,
    done_only: bool,
    delete_branch: bool,
    force: bool,
) -> Result<BridgeCleanupPayload, (i32, String)> {
    let me = caller_task_id.ok_or_else(|| {
        (
            1,
            "vibeterm cleanup must be run from inside a Foreman task terminal".into(),
        )
    })?;
    if ctx.tasks.parent_of(me).ok().flatten().is_some() {
        return Err((2, "child workers cannot invoke vibeterm cleanup".into()));
    }

    let infos = crate::bridge::collect_task_infos(ctx, Some(me)).await;
    let my_children: Vec<BridgeTaskInfo> = infos
        .iter()
        .filter(|t| t.parent_task_id == Some(me))
        .cloned()
        .collect();

    let candidates: Vec<BridgeTaskInfo> = if let Some(q) =
        target_query.map(str::trim).filter(|s| !s.is_empty())
    {
        let resolved = resolve_target_from_list(&infos, q, Some(me)).map_err(|e| (1, e))?;
        if resolved.parent_task_id != Some(me) {
            return Err((
                2,
                format!(
                    "task #{} \"{}\" is not a child worker of Foreman #{} (cleanup only removes your own child workers)",
                    resolved.id, resolved.name, me
                ),
            ));
        }
        vec![resolved]
    } else if done_only {
        my_children
            .into_iter()
            .filter(|c| {
                matches!(
                    c.worker_phase,
                    Some(WorkerPhase::Completed | WorkerPhase::Exited)
                ) || (c.worker_phase.is_none()
                    && matches!(c.status, TaskStatus::Idle | TaskStatus::Done))
            })
            .collect()
    } else {
        return Err((
            2,
            "specify a child worker <target> or pass --done to clean up completed workers".into(),
        ));
    };

    let single_explicit = target_query.is_some();
    let mut cleaned = Vec::new();
    let mut skipped = Vec::new();

    for child in candidates {
        let wt_ref = ctx.tasks.worktree_of(child.id).ok().flatten();

        // 脏工作树保护:除非显式 `--force`,绝不销毁含未提交业务改动的 Worktree(忽略未改动水合文件)
        if let Some(ref wt) = wt_ref {
            let wt_path = PathBuf::from(&wt.worktree_path);
            if wt_path.is_dir() {
                if let Ok(st) = vibeterm_git::worktree_status(&wt_path).await {
                    if !ctx
                        .bridge
                        .fleet
                        .is_status_clean_ignoring_hydrated(&wt_path, &st)
                        && !force
                    {
                        let msg = format!(
                            "worker #{} \"{}\" has uncommitted changes in {} (commit/merge first or pass --force)",
                            child.id, child.name, wt.worktree_path
                        );
                        if single_explicit {
                            return Err((1, msg));
                        }
                        skipped.push(msg);
                        continue;
                    }
                }
            }
        }

        // 1) 关闭可能打开的浮窗、任务与所有关联 PTY
        close_task_floating_window_if_any(ctx.app_handle.as_ref(), child.id);
        if let Ok(term_ids) = ctx.tasks.close(child.id) {
            if let Ok(mut dets) = ctx.status_detectors.lock() {
                for tid in &term_ids {
                    dets.remove(tid);
                }
            }
            let terminals = ctx.terminals.clone();
            let _ = tokio::task::spawn_blocking(move || {
                for tid in term_ids {
                    let _ = terminals.close(tid);
                }
            })
            .await;
        }
        ctx.bridge.fleet.remove_task_runtime(child.id);

        // 2) 安全移除外部 Worktree 与已合并临时分支
        let mut wt_removed = None;
        let mut branch_name = None;
        let mut branch_deleted = false;
        let mut note = None;

        if let Some(wt) = wt_ref {
            let repo_path = PathBuf::from(&wt.repo_path);
            let wt_path = PathBuf::from(&wt.worktree_path);
            branch_name = wt.branch.clone();

            if is_path_inside_fleet_root(&wt_path) && repo_path.is_dir() {
                let repo_mutex = ctx.bridge.fleet.repo_lock(&repo_path);
                let _guard = repo_mutex.lock().await;
                if let Err(e) = remove_worktree_with_retry(&repo_path, &wt_path, true).await {
                    note = Some(format!("worktree remove warning: {e}"));
                } else {
                    ctx.bridge.fleet.clear_hydrated_files(&wt_path);
                    wt_removed = Some(wt.worktree_path.clone());
                }
                let _ = vibeterm_git::prune_worktrees(&repo_path).await;

                if let Some(ref br) = branch_name {
                    let should_try_delete = delete_branch || br.starts_with("vt/");
                    if should_try_delete && !vibeterm_git::is_protected_branch_name(br) {
                        let force_branch = delete_branch && force;
                        match vibeterm_git::delete_local_branch(&repo_path, br, force_branch).await
                        {
                            Ok(()) => branch_deleted = true,
                            Err(_) if !force_branch => {
                                let keep_msg = format!("preserved unmerged local branch '{br}'");
                                note = Some(match note {
                                    Some(prev) => format!("{prev}; {keep_msg}"),
                                    None => keep_msg,
                                });
                            }
                            Err(e) => {
                                let err_msg = format!("branch delete failed: {e}");
                                note = Some(match note {
                                    Some(prev) => format!("{prev}; {err_msg}"),
                                    None => err_msg,
                                });
                            }
                        }
                    }
                }
            }
        }

        ctx.bridge.fleet.emit_watch_event(
            "worker_cleaned",
            child.id,
            child.name.clone(),
            Some(me),
            None,
            None,
            None,
            None,
            branch_name.clone(),
            None,
            Vec::new(),
            note.clone(),
        );

        cleaned.push(CleanedWorkerItem {
            task_id: child.id,
            name: child.name,
            worktree_removed: wt_removed,
            branch: branch_name,
            branch_deleted,
            note,
        });
    }

    if !cleaned.is_empty() {
        if let Some(cb) = &ctx.on_tasks_dirty {
            cb();
        }
        pump_worker_queue(ctx).await;
    }

    Ok(BridgeCleanupPayload { cleaned, skipped })
}

/// 供侧栏 UI 一键批量回收已完成且工作树干净的子 Worker(可选限定在某个 `parent_id` 工头名下,或 `None` 清理全局所有工头的已完成子任务)。
pub(crate) async fn cleanup_finished_workers_from_ui(
    app: &tauri::AppHandle,
    state: &crate::AppState,
    parent_filter: Option<TaskId>,
) -> u32 {
    let Ok(all_tasks) = state.tasks.list() else {
        return 0;
    };
    let mut cleaned_count = 0u32;
    for dto in all_tasks {
        let Some(pid) = dto.parent_task_id else {
            continue;
        };
        if let Some(expected_pid) = parent_filter {
            if pid != expected_pid {
                continue;
            }
        }
        let phase = state
            .bridge
            .as_ref()
            .and_then(|br| br.fleet.worker_phase(dto.id));
        let is_done = matches!(phase, Some(WorkerPhase::Completed | WorkerPhase::Exited))
            || (phase.is_none() && matches!(dto.status, TaskStatus::Idle | TaskStatus::Done));
        if !is_done {
            continue;
        }
        let wt_ref = state.tasks.worktree_of(dto.id).ok().flatten();
        if let Some(ref wt) = wt_ref {
            let wt_path = PathBuf::from(&wt.worktree_path);
            if wt_path.is_dir() {
                if let Ok(st) = vibeterm_git::worktree_status(&wt_path).await {
                    let clean = state
                        .bridge
                        .as_ref()
                        .map(|br| br.fleet.is_status_clean_ignoring_hydrated(&wt_path, &st))
                        .unwrap_or(!st.is_dirty);
                    if !clean {
                        continue;
                    }
                }
            }
        }
        close_task_floating_window_if_any(Some(app), dto.id);
        if let Ok(term_ids) = state.tasks.close(dto.id) {
            if let Ok(mut dets) = state.status_detectors.lock() {
                for tid in &term_ids {
                    dets.remove(tid);
                }
            }
            let terminals = state.terminals.clone();
            let _ = tokio::task::spawn_blocking(move || {
                for tid in term_ids {
                    let _ = terminals.close(tid);
                }
            })
            .await;
        }
        if let Some(ref br) = state.bridge {
            br.fleet.remove_task_runtime(dto.id);
        }
        if let Some(wt) = wt_ref {
            let repo_path = PathBuf::from(&wt.repo_path);
            let wt_path = PathBuf::from(&wt.worktree_path);
            if is_path_inside_fleet_root(&wt_path) && repo_path.is_dir() {
                if let Some(ref br) = state.bridge {
                    let lock = br.fleet.repo_lock(&repo_path);
                    let _guard = lock.lock().await;
                    if remove_worktree_with_retry(&repo_path, &wt_path, true)
                        .await
                        .is_ok()
                    {
                        br.fleet.clear_hydrated_files(&wt_path);
                    }
                    let _ = vibeterm_git::prune_worktrees(&repo_path).await;
                    if let Some(ref bname) = wt.branch {
                        if bname.starts_with("vt/")
                            && !vibeterm_git::is_protected_branch_name(bname)
                        {
                            let _ =
                                vibeterm_git::delete_local_branch(&repo_path, bname, false).await;
                        }
                    }
                }
            }
        }
        cleaned_count += 1;
    }
    cleaned_count
}

// ============================
// Queue Scheduler & 1s Background Fleet Monitor
// ============================

/// 扫描并级联取消前置 `--after` 依赖已失败/退出/被关闭的排队子 Worker,返回是否产生变更。
fn cancel_failed_dep_workers(ctx: &BridgeContext) -> bool {
    let cancelled: Vec<(ManagedWorker, TaskId, String)> = {
        let mut workers = ctx
            .bridge
            .fleet
            .workers
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut q = ctx
            .bridge
            .fleet
            .queue
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let completed = ctx
            .bridge
            .fleet
            .completed_workers
            .lock()
            .unwrap_or_else(|p| p.into_inner());

        let mut out = Vec::new();
        loop {
            let mut changed = false;
            let mut idx = 0;
            while idx < q.len() {
                let cand_id = q[idx];
                if ctx.tasks.task_dto(cand_id).ok().flatten().is_none() {
                    q.remove(idx);
                    workers.remove(&cand_id);
                    changed = true;
                    continue;
                }
                let dep_state = match workers.get(&cand_id) {
                    Some(w) if w.phase == WorkerPhase::Queued => {
                        evaluate_worker_dependencies(&w.depends_on, &workers, &completed, |id| {
                            ctx.tasks.task_dto(id).ok().flatten()
                        })
                    }
                    _ => {
                        q.remove(idx);
                        changed = true;
                        continue;
                    }
                };
                if let DepState::Failed(failed_dep, reason) = dep_state {
                    q.remove(idx);
                    if let Some(w) = workers.get_mut(&cand_id) {
                        w.phase = WorkerPhase::Exited;
                        out.push((w.clone(), failed_dep, reason));
                    }
                    changed = true;
                } else {
                    idx += 1;
                }
            }
            if !changed {
                break;
            }
        }
        out
    };

    if cancelled.is_empty() {
        return false;
    }
    for (worker, failed_dep, reason) in cancelled {
        let pill = format!("⚠ dep #{failed_dep} failed");
        let _ = ctx.tasks.set_status_pill(worker.task_id, Some(pill));
        ctx.bridge.fleet.post_inbox_event_with_watch_override(
            worker.parent_task_id,
            InboxEventKind::WorkerExited,
            worker.task_id,
            worker.name,
            worker.branch,
            Some(worker.cwd),
            format!("Cancelled queued worker: {reason}"),
            None,
            None,
            Some("worker_dep_failed"),
        );
    }
    true
}

pub(crate) async fn pump_worker_queue(ctx: &Arc<BridgeContext>) {
    let mut dirty = cancel_failed_dep_workers(ctx);

    let Some(ref spawner) = ctx.spawn_task_pty else {
        if dirty {
            if let Some(cb) = &ctx.on_tasks_dirty {
                cb();
            }
        }
        return;
    };
    let max_concurrent = Config::load()
        .map(|c| c.max_concurrent_workers.clamp(1, 64))
        .unwrap_or(6) as usize;

    loop {
        let next_to_launch = {
            let mut workers = ctx
                .bridge
                .fleet
                .workers
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let active_count = workers
                .values()
                .filter(|w| matches!(w.phase, WorkerPhase::Running | WorkerPhase::Verifying))
                .count();
            if active_count >= max_concurrent {
                break;
            }
            let mut q = ctx
                .bridge
                .fleet
                .queue
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let completed = ctx
                .bridge
                .fleet
                .completed_workers
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let mut found = None;
            let mut idx = 0;
            while idx < q.len() {
                let cand_id = q[idx];
                if ctx.tasks.task_dto(cand_id).ok().flatten().is_none() {
                    q.remove(idx);
                    workers.remove(&cand_id);
                    continue;
                }
                let Some(w) = workers.get(&cand_id) else {
                    q.remove(idx);
                    continue;
                };
                if w.phase != WorkerPhase::Queued {
                    q.remove(idx);
                    continue;
                }
                match evaluate_worker_dependencies(&w.depends_on, &workers, &completed, |id| {
                    ctx.tasks.task_dto(id).ok().flatten()
                }) {
                    DepState::Ready => {
                        q.remove(idx);
                        if let Some(w_mut) = workers.get_mut(&cand_id) {
                            w_mut.phase = WorkerPhase::Running;
                            found = Some(w_mut.clone());
                        }
                        break;
                    }
                    // 跳过仍在等待前置依赖的 Worker,绝不阻塞排在其后已就绪的独立任务(无队头阻塞)
                    DepState::Waiting(_) | DepState::Failed(_, _) => {
                        idx += 1;
                    }
                }
            }
            found
        };

        let Some(worker) = next_to_launch else {
            break;
        };

        let spawner_fn = spawner.clone();
        let cwd_for_spawn = worker.cwd.clone();
        let task_id = worker.task_id;
        let spawn_res =
            tokio::task::spawn_blocking(move || spawner_fn(task_id, Some(cwd_for_spawn))).await;

        let term_id = match spawn_res {
            Ok(Ok(tid)) => tid,
            Ok(Err(err_msg)) => {
                fail_worker_launch(ctx, &worker, &err_msg);
                dirty |= cancel_failed_dep_workers(ctx);
                continue;
            }
            Err(join_err) => {
                fail_worker_launch(ctx, &worker, &format!("spawn join error: {join_err}"));
                dirty |= cancel_failed_dep_workers(ctx);
                continue;
            }
        };

        let marker = ctx.bridge.next_marker();
        let launch_cmd = match prepare_worker_launch_command(&worker, &marker) {
            Ok(cmd) => cmd,
            Err(e) => {
                fail_worker_launch(ctx, &worker, &e);
                dirty |= cancel_failed_dep_workers(ctx);
                continue;
            }
        };

        if worker.agent != "shell" {
            let _ = ctx
                .tasks
                .set_agent_kind(task_id, term_id, Some(worker.agent.clone()));
            if let Some(det) = ctx
                .status_detectors
                .lock()
                .ok()
                .and_then(|m| m.get(&term_id).cloned())
            {
                if let Ok(mut g) = det.lock() {
                    g.set_agent_rules(Some(&worker.agent));
                }
            }
        }

        {
            let mut workers = ctx
                .bridge
                .fleet
                .workers
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(w) = workers.get_mut(&task_id) {
                w.term_id = Some(term_id);
                w.active_marker = Some(marker);
                w.turn_started_at = Some(Instant::now());
            }
        }

        let _ = ctx.tasks.set_status_pill(task_id, Some("running".into()));
        let (ev_name, ev_summary) = if worker.depends_on.is_empty() {
            ("worker_started", None)
        } else {
            (
                "worker_unblocked",
                Some(format!(
                    "All dependencies satisfied ({})",
                    format_dep_ids(&worker.depends_on)
                )),
            )
        };
        ctx.bridge.fleet.emit_watch_event(
            ev_name,
            task_id,
            worker.name.clone(),
            Some(worker.parent_task_id),
            Some(TaskStatus::Running),
            Some(TaskStatus::Idle),
            Some(WorkerPhase::Running),
            Some("running".into()),
            worker.branch.clone(),
            None,
            worker.depends_on.clone(),
            ev_summary,
        );
        if let Some(cb) = &ctx.on_tasks_dirty {
            cb();
        }

        // 异步等待新 Shell 首条提示符就绪(最多 400ms),记录基准字节位置后发送启动命令
        let ctx_launch = ctx.clone();
        tokio::spawn(async move {
            let deadline = Instant::now() + Duration::from_millis(400);
            while Instant::now() < deadline {
                if ctx_launch.terminals.total_bytes(term_id).unwrap_or(0) > 0 {
                    tokio::time::sleep(Duration::from_millis(35)).await;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(35)).await;
            }
            let baseline = ctx_launch.terminals.total_bytes(term_id).unwrap_or(0);
            let mut line_bytes = launch_cmd.into_bytes();
            line_bytes.push(b'\r');
            let terminals = ctx_launch.terminals.clone();
            let write_ok =
                tokio::task::spawn_blocking(move || terminals.write(term_id, &line_bytes))
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .is_some();

            let mut workers = ctx_launch
                .bridge
                .fleet
                .workers
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(w) = workers.get_mut(&task_id) {
                w.baseline_bytes = baseline;
                w.launch_sent = write_ok;
                w.turn_started_at = Some(Instant::now());
                if !write_ok {
                    w.phase = WorkerPhase::Exited;
                }
            }
        });
    }

    // 刷新剩余排队子任务的侧栏状态胶囊:区分“等待前置依赖”与“等待并发槽位”
    let pill_updates: Vec<(TaskId, String)> = {
        let workers = ctx
            .bridge
            .fleet
            .workers
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let q = ctx
            .bridge
            .fleet
            .queue
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let completed = ctx
            .bridge
            .fleet
            .completed_workers
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut ready_pos = 0usize;
        let mut out = Vec::new();
        for &qid in q.iter() {
            let Some(w) = workers.get(&qid) else {
                continue;
            };
            if w.phase != WorkerPhase::Queued {
                continue;
            }
            match evaluate_worker_dependencies(&w.depends_on, &workers, &completed, |id| {
                ctx.tasks.task_dto(id).ok().flatten()
            }) {
                DepState::Waiting(missing) => {
                    out.push((qid, format!("⏳ after {}", format_dep_ids(&missing))));
                }
                DepState::Ready => {
                    ready_pos += 1;
                    out.push((qid, format!("queued (#{ready_pos})")));
                }
                DepState::Failed(_, _) => {}
            }
        }
        out
    };
    for (qid, pill) in pill_updates {
        if ctx.tasks.set_status_pill(qid, Some(pill)).unwrap_or(false) {
            dirty = true;
        }
    }
    if dirty {
        if let Some(cb) = &ctx.on_tasks_dirty {
            cb();
        }
    }
}

fn fail_worker_launch(ctx: &BridgeContext, worker: &ManagedWorker, reason: &str) {
    {
        let mut workers = ctx
            .bridge
            .fleet
            .workers
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(w) = workers.get_mut(&worker.task_id) {
            w.phase = WorkerPhase::Exited;
        }
    }
    let _ = ctx
        .tasks
        .set_status_pill(worker.task_id, Some("launch failed".into()));
    ctx.bridge.fleet.post_inbox_event(
        worker.parent_task_id,
        InboxEventKind::WorkerExited,
        worker.task_id,
        worker.name.clone(),
        worker.branch.clone(),
        Some(worker.cwd.clone()),
        format!("Worker failed to launch: {reason}"),
        None,
        None,
    );
    if let Some(cb) = &ctx.on_tasks_dirty {
        cb();
    }
}

fn safe_marker_token(marker: &str) -> String {
    marker
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

fn shell_done_sentinel_prefix(safe_marker: &str) -> String {
    format!("__VT_SHELL_DONE_{safe_marker}_")
}

fn prepare_worker_launch_command(worker: &ManagedWorker, marker: &str) -> Result<String, String> {
    if worker.agent == "shell" {
        let dir = vibeterm_config::bridge_runtime_dir()
            .map_err(|e| format!("bridge_runtime_dir: {e}"))?
            .join("messages");
        std::fs::create_dir_all(&dir).map_err(|e| format!("create messages dir: {e}"))?;
        let safe_marker = safe_marker_token(marker);
        #[cfg(windows)]
        {
            let script_path =
                dir.join(format!("worker-shell-{}-{safe_marker}.cmd", worker.task_id));
            // 使用格式化打印拼接完成哨兵,且通过直接调用脚本避免 `cmd.exe /s` 剥离空格用户名引号
            let content = format!(
                "@echo off\r\ncall :__vt_body\r\nset \"__vt_ec=%ERRORLEVEL%\"\r\necho(\r\necho __VT_SHELL_DONE_{safe_marker}_%__vt_ec%__\r\nexit /b %__vt_ec%\r\n:__vt_body\r\n{}\r\nexit /b\r\n",
                worker.prompt
            );
            vibeterm_config::atomic_write(&script_path, content.as_bytes())
                .map_err(|e| format!("write shell script: {e}"))?;
            let clean = vibeterm_config::strip_verbatim_drive(&script_path.to_string_lossy());
            let host_shell = crate::pty_ipc::resolve_server_shell();
            if crate::pty_ipc::is_powershell(&host_shell) {
                let ps_escaped = clean.replace('\'', "''");
                return Ok(format!("& '{ps_escaped}'"));
            }
            let cmd_clean = clean.replace('"', "");
            return Ok(format!("\"{cmd_clean}\""));
        }
        #[cfg(not(windows))]
        {
            let script_path = dir.join(format!("worker-shell-{}-{safe_marker}.sh", worker.task_id));
            let content = format!(
                "__vt_finish() {{\n  __vt_ec=$?\n  printf '\\n__VT_SHELL_DONE_%s_%d__\\n\\033]133;D;%d\\033\\\\' '{safe_marker}' \"$__vt_ec\" \"$__vt_ec\"\n}}\ntrap __vt_finish EXIT\n{}\n",
                worker.prompt
            );
            vibeterm_config::atomic_write(&script_path, content.as_bytes())
                .map_err(|e| format!("write shell script: {e}"))?;
            let clean = script_path.to_string_lossy().replace('\\', "/");
            let posix_quoted = format!("'{}'", clean.replace('\'', "'\\''"));
            return Ok(format!("sh {posix_quoted}"));
        }
    }

    let mut body = String::with_capacity(worker.prompt.len() + 256);
    body.push_str(&worker.prompt);
    body.push_str("\n\n---\n");
    body.push_str(&format!(
        "- VibeTerm Worker Task: #{id} \"{name}\" (Parent Foreman: #{pid})\n",
        id = worker.task_id,
        name = worker.name,
        pid = worker.parent_task_id
    ));
    body.push_str(
        "- Optional live progress: run `vibeterm set-status \"<short progress>\"` during long tasks.\n",
    );
    if let Some(ref vcmd) = worker.verify_cmd {
        body.push_str(&format!(
            "- Automated Verification Gate: when your turn finishes, VibeTerm will automatically run `{vcmd}` and send any failure back for you to fix.\n"
        ));
    }

    let header = format!(
        "VibeTerm Worker Assignment for \"{}\" (#{}) [{}]",
        worker.name, worker.task_id, marker
    );
    let (worker_rt_dir, brief_path) =
        write_worker_runtime_markdown(worker.task_id, "brief", &header, marker, &body)?;

    let mut extra_flags = Vec::new();
    if worker.agent == "agy" {
        if worker.inherit_agy_trust {
            let existing_tw = read_user_agy_trusted_workspaces();
            let overlay_bytes =
                build_agy_trusted_overlay_json(&existing_tw, Path::new(&worker.cwd))?;
            let overlay_path = worker_rt_dir.join("agy-settings.json");
            vibeterm_config::atomic_write(&overlay_path, &overlay_bytes)
                .map_err(|e| format!("write agy session settings: {e}"))?;
            extra_flags.push(format!(
                "--settings {}",
                quote_path_for_host_shell(&overlay_path)
            ));
        }
        extra_flags.push(format!(
            "--add-dir {}",
            quote_path_for_host_shell(&worker_rt_dir)
        ));
    } else if worker.agent == "claude" {
        extra_flags.push(format!(
            "--add-dir {}",
            quote_path_for_host_shell(&worker_rt_dir)
        ));
    }

    let slash_path =
        vibeterm_config::strip_verbatim_drive(&brief_path.to_string_lossy()).replace('\\', "/");
    let bootstrap =
        format!("Read '{slash_path}' and complete the assigned VibeTerm worker task [{marker}]");
    build_agent_cli_command_with_extra(&worker.agent, worker.approval, &extra_flags, &bootstrap)
}

/// 启动后台每秒 1 次的军团生命周期巡检循环(完成检测、`--verify` 门禁调度、黄灯升级与空闲工头合并唤醒)。
pub(crate) fn start_fleet_monitor(ctx: Arc<BridgeContext>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(900));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            tick_fleet_once(&ctx).await;
        }
    })
}

pub(crate) async fn tick_fleet_once(ctx: &Arc<BridgeContext>) {
    // 先清理已被用户在 UI 手动关闭的子任务,确保随后的 `pump_worker_queue` 能立即感知依赖被关闭
    {
        let mut workers = ctx
            .bridge
            .fleet
            .workers
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        workers.retain(|&id, _| ctx.tasks.task_dto(id).ok().flatten().is_some());
    }

    pump_worker_queue(ctx).await;

    let running_snapshots: Vec<ManagedWorker> = {
        let workers = ctx
            .bridge
            .fleet
            .workers
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        workers
            .values()
            .filter(|w| w.phase == WorkerPhase::Running && w.launch_sent)
            .cloned()
            .collect()
    };

    for snap in running_snapshots {
        inspect_running_worker(ctx, snap).await;
    }

    maybe_nudge_idle_foremen(ctx).await;
}

fn has_live_conversational_agent(ctx: &BridgeContext, term_id: TerminalId) -> bool {
    let Some(shell_pid) = ctx.terminals.pid_of(term_id) else {
        return false;
    };
    vibeterm_status::ProcessTable::snapshot()
        .detect_agent_pid_for_shell(shell_pid)
        .is_some_and(|(k, _)| matches!(k.as_str(), "claude" | "codex" | "agy" | "grok"))
}

async fn mark_worker_exited_and_pump(
    ctx: &Arc<BridgeContext>,
    snap: ManagedWorker,
    reason: String,
) {
    let transitioned = {
        let mut workers = ctx
            .bridge
            .fleet
            .workers
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(w) = workers.get_mut(&snap.task_id) {
            if w.phase == WorkerPhase::Running && w.active_marker == snap.active_marker {
                w.phase = WorkerPhase::Exited;
                true
            } else {
                false
            }
        } else {
            false
        }
    };
    if transitioned {
        let _ = ctx
            .tasks
            .set_status_pill(snap.task_id, Some("exited".into()));
        ctx.bridge.fleet.post_inbox_event(
            snap.parent_task_id,
            InboxEventKind::WorkerExited,
            snap.task_id,
            snap.name,
            snap.branch,
            Some(snap.cwd),
            reason,
            None,
            None,
        );
        if let Some(cb) = &ctx.on_tasks_dirty {
            cb();
        }
        pump_worker_queue(ctx).await;
    }
}

async fn inspect_running_worker(ctx: &Arc<BridgeContext>, snap: ManagedWorker) {
    let Some(term_id) = snap.term_id else { return };
    let started_ok = snap
        .turn_started_at
        .map(|t| t.elapsed() >= Duration::from_millis(350))
        .unwrap_or(false);
    if !started_ok {
        return;
    }

    // 1) 检查终端是否已退出
    let Ok((delta_bytes, cur_total)) = ctx.terminals.scrollback_since(term_id, snap.baseline_bytes)
    else {
        mark_worker_exited_and_pump(
            ctx,
            snap,
            "Worker terminal exited before reporting completion.".into(),
        )
        .await;
        return;
    };

    // 2) 检查 StatusDetector(短锁同步边沿 + `WaitingInput` 黄灯上报)
    let (det_status, _idle_by_osc, since_chunk_ms) =
        tick_and_sync_detector(ctx, term_id, TaskStatus::Idle);

    if det_status == TaskStatus::WaitingInput {
        let escalate_now = {
            let mut workers = ctx
                .bridge
                .fleet
                .workers
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(w) = workers.get_mut(&snap.task_id) {
                w.consecutive_waiting_ticks = w.consecutive_waiting_ticks.saturating_add(1);
                if w.consecutive_waiting_ticks >= 2 && !w.waiting_escalated {
                    w.waiting_escalated = true;
                    w.last_escalated_bytes = cur_total;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if escalate_now {
            let _ = ctx
                .tasks
                .set_status_pill(snap.task_id, Some("⚠ needs approval".into()));
            ctx.bridge.fleet.post_inbox_event(
                snap.parent_task_id,
                InboxEventKind::NeedsHuman,
                snap.task_id,
                snap.name.clone(),
                snap.branch.clone(),
                Some(snap.cwd.clone()),
                format!(
                    "Worker \"{}\" (#{}) is paused at a human permission/confirmation prompt (waiting_input).",
                    snap.name, snap.task_id
                ),
                None,
                None,
            );
            if let Some(cb) = &ctx.on_tasks_dirty {
                cb();
            }
        }
        return;
    } else if snap.waiting_escalated || snap.consecutive_waiting_ticks > 0 {
        // 仅当终端产生实质新进展(输出增长 >= 1024B)后才解除 `waiting_escalated` 防重锁,
        // 避免 TUI 底部计时器/窗口尺寸微重绘引发短暂脱离 `WaitingInput` 后重复刷出多条相同 `#id needs_human`。
        let progressed = cur_total.saturating_sub(snap.last_escalated_bytes) >= 1024;
        let restored = {
            let mut workers = ctx
                .bridge
                .fleet
                .workers
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(w) = workers.get_mut(&snap.task_id) {
                w.consecutive_waiting_ticks = 0;
                if w.waiting_escalated && progressed {
                    w.waiting_escalated = false;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if restored {
            let _ = ctx
                .tasks
                .set_status_pill(snap.task_id, Some("running".into()));
            if let Some(cb) = &ctx.on_tasks_dirty {
                cb();
            }
        }
    }

    if cur_total <= snap.baseline_bytes {
        return;
    }

    // 3) 判定本轮是否已完成
    let completed_summary: Option<String> = if snap.agent == "shell" {
        let safe_marker = snap
            .active_marker
            .as_deref()
            .map(safe_marker_token)
            .unwrap_or_default();
        let sentinel_prefix = shell_done_sentinel_prefix(&safe_marker);
        let raw_clean = clean_terminal_lines(&delta_bytes, 120, None);
        if !safe_marker.is_empty() && raw_clean.lines().any(|l| l.contains(&sentinel_prefix)) {
            let filtered: Vec<&str> = raw_clean
                .lines()
                .filter(|l| !l.contains(&sentinel_prefix))
                .collect();
            let out = filtered.join("\n");
            Some(if out.trim().is_empty() {
                "(shell command finished with no output)".into()
            } else {
                truncate_summary(&out, 800)
            })
        } else {
            None
        }
    } else {
        let cwd_for_tx = snap.cwd.clone();
        let agent_for_tx = snap.agent.clone();
        let marker_for_tx = snap.active_marker.clone();
        let pin = ctx
            .tasks
            .agent_session_pin(snap.task_id, term_id)
            .ok()
            .flatten();
        let rep = tokio::task::spawn_blocking(move || match agent_for_tx.as_str() {
            "claude" => vibeterm_agent_watch::claude::project::read_reply_for_cwd(
                &cwd_for_tx,
                pin.as_deref(),
                marker_for_tx.as_deref(),
            ),
            "codex" => vibeterm_agent_watch::codex::session::read_reply_for_cwd(
                &cwd_for_tx,
                marker_for_tx.as_deref(),
            ),
            "agy" => vibeterm_agent_watch::agy::read_reply_for_cwd(
                &cwd_for_tx,
                pin.as_deref(),
                marker_for_tx.as_deref(),
            ),
            "grok" => vibeterm_agent_watch::grok::read_reply_for_cwd(
                &cwd_for_tx,
                pin.as_deref(),
                marker_for_tx.as_deref(),
            ),
            _ => None,
        })
        .await
        .ok()
        .flatten();

        let mut latched_marker = snap.saw_turn_marker;
        if let Some(ref r) = rep {
            if r.saw_marker && !latched_marker {
                latched_marker = true;
                let mut workers = ctx
                    .bridge
                    .fleet
                    .workers
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if let Some(w) = workers.get_mut(&snap.task_id) {
                    if w.active_marker == snap.active_marker {
                        w.saw_turn_marker = true;
                    }
                }
            }
        }

        if let Some(r) = rep.filter(|r| (r.saw_marker || latched_marker) && r.turn_done) {
            let _ =
                ctx.tasks
                    .set_agent_turn_done(snap.task_id, term_id, true, r.turn_id.as_deref());
            if let Some(det) = ctx
                .status_detectors
                .lock()
                .ok()
                .and_then(|m| m.get(&term_id).cloned())
            {
                let flipped = det
                    .lock()
                    .ok()
                    .and_then(|mut g| g.mark_turn_completed().map(|s| (s, g.epoch())));
                if let Some((s, epoch)) = flipped {
                    let _ = ctx
                        .tasks
                        .update_terminal_status_with_epoch(term_id, s, false, epoch);
                }
            }
            let summary_text = if r.text.trim().is_empty() {
                "(completed turn with tool actions)".into()
            } else {
                truncate_summary(&r.text, 800)
            };
            Some(summary_text)
        } else {
            // 若终端已安静回落 Idle 且超过启动宽限期,检查对话 Agent 子进程是否已异常退回父 Shell:
            // 若已退出而未产生 turn_done,直接转 Exited 释放并发槽位(绝不误入 Verifying,也绝不向裸 Shell 注入命令)。
            let grace_elapsed = snap
                .turn_started_at
                .map(|t| t.elapsed() >= Duration::from_millis(2500))
                .unwrap_or(false);
            if grace_elapsed && det_status == TaskStatus::Idle && since_chunk_ms >= 1500 {
                let terms_chk = ctx.clone();
                let alive = tokio::task::spawn_blocking(move || {
                    has_live_conversational_agent(&terms_chk, term_id)
                })
                .await
                .unwrap_or(true);
                if !alive {
                    let out = clean_terminal_lines(&delta_bytes, 40, snap.active_marker.as_deref());
                    let msg = if out.is_empty() {
                        format!(
                            "Agent CLI '{}' exited before completing its turn.",
                            snap.agent
                        )
                    } else {
                        format!(
                            "Agent CLI '{}' exited before completing its turn:\n{}",
                            snap.agent,
                            truncate_summary(&out, 600)
                        )
                    };
                    mark_worker_exited_and_pump(ctx, snap, msg).await;
                    return;
                }
            }
            None
        }
    };

    let Some(turn_summary) = completed_summary else {
        return;
    };

    // 4) 本轮已完成:进入无 `--verify` 直接收敛,或切入 `Verifying` 门禁流程
    match snap.verify_cmd.clone() {
        None => {
            let claimed = {
                let mut workers = ctx
                    .bridge
                    .fleet
                    .workers
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if let Some(w) = workers.get_mut(&snap.task_id) {
                    if w.phase == WorkerPhase::Running && w.active_marker == snap.active_marker {
                        w.phase = WorkerPhase::Completed;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            };
            if !claimed {
                return;
            }
            ctx.bridge.fleet.record_completed_worker(snap.task_id);
            let _ = ctx
                .tasks
                .set_status_pill(snap.task_id, Some("✓ done".into()));
            let _ = ctx.tasks.mark_agent_completed(snap.task_id);
            let diff_stat = summarize_git_diff_stat(&snap.cwd).await;
            ctx.bridge.fleet.post_inbox_event(
                snap.parent_task_id,
                InboxEventKind::WorkerDone,
                snap.task_id,
                snap.name,
                snap.branch,
                Some(snap.cwd),
                turn_summary,
                diff_stat,
                None,
            );
            if let Some(cb) = &ctx.on_tasks_dirty {
                cb();
            }
            pump_worker_queue(ctx).await;
        }
        Some(vcmd) => {
            let claimed = {
                let mut workers = ctx
                    .bridge
                    .fleet
                    .workers
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if let Some(w) = workers.get_mut(&snap.task_id) {
                    if w.phase == WorkerPhase::Running && w.active_marker == snap.active_marker {
                        w.phase = WorkerPhase::Verifying;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            };
            if !claimed {
                return;
            }

            let verifying_pill = format!(
                "verifying ({}/{})",
                snap.retries_used + 1,
                snap.max_verify_retries + 1
            );
            let _ = ctx
                .tasks
                .set_verify_status(snap.task_id, Some("running".into()));
            let _ = ctx
                .tasks
                .set_status_pill(snap.task_id, Some(verifying_pill.clone()));
            ctx.bridge.fleet.emit_watch_event(
                "worker_verifying",
                snap.task_id,
                snap.name.clone(),
                Some(snap.parent_task_id),
                Some(TaskStatus::Running),
                None,
                Some(WorkerPhase::Verifying),
                Some(verifying_pill),
                snap.branch.clone(),
                Some("running".into()),
                snap.depends_on.clone(),
                Some(format!("Running verify gate `{vcmd}`")),
            );
            if let Some(cb) = &ctx.on_tasks_dirty {
                cb();
            }

            let ctx_verify = ctx.clone();
            tokio::spawn(async move {
                run_worker_verify_and_transition(&ctx_verify, snap, term_id, vcmd, turn_summary)
                    .await;
            });
        }
    }
}

async fn run_worker_verify_and_transition(
    ctx: &Arc<BridgeContext>,
    snap: ManagedWorker,
    term_id: TerminalId,
    verify_cmd: String,
    turn_summary: String,
) {
    let outcome = run_verification_command_tracked(
        Some(&ctx.bridge.fleet),
        Some(snap.task_id),
        Path::new(&snap.cwd),
        &verify_cmd,
        DEFAULT_VERIFY_TIMEOUT_SECS,
    )
    .await
    .unwrap_or_else(|e| VerifyOutcome {
        passed: false,
        exit_code: None,
        timed_out: false,
        duration_ms: 0,
        output: e,
    });

    // 若验证执行期间该任务已被用户或工头关闭,立即静默退出,绝不发送幽灵 Inbox 事件
    let still_verifying = {
        let workers = ctx
            .bridge
            .fleet
            .workers
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        workers
            .get(&snap.task_id)
            .is_some_and(|w| w.phase == WorkerPhase::Verifying)
    };
    if !still_verifying {
        return;
    }

    if outcome.passed {
        let updated = {
            let mut workers = ctx
                .bridge
                .fleet
                .workers
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(w) = workers.get_mut(&snap.task_id) {
                if w.phase == WorkerPhase::Verifying {
                    w.phase = WorkerPhase::Completed;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if !updated {
            return;
        }
        ctx.bridge.fleet.record_completed_worker(snap.task_id);
        let _ = ctx
            .tasks
            .set_verify_status(snap.task_id, Some("passed".into()));
        let _ = ctx
            .tasks
            .set_status_pill(snap.task_id, Some("✓ verified".into()));
        let _ = ctx.tasks.mark_agent_completed(snap.task_id);
        let diff_stat = summarize_git_diff_stat(&snap.cwd).await;
        ctx.bridge.fleet.post_inbox_event(
            snap.parent_task_id,
            InboxEventKind::WorkerDone,
            snap.task_id,
            snap.name,
            snap.branch,
            Some(snap.cwd),
            format!(
                "{turn_summary}\n[Verified `{verify_cmd}` passed in {}ms]",
                outcome.duration_ms
            ),
            diff_stat,
            Some("passed".into()),
        );
        if let Some(cb) = &ctx.on_tasks_dirty {
            cb();
        }
        pump_worker_queue(ctx).await;
        return;
    }

    // 验证未通过:仅当仍有重试额度且目标终端内对话式 AI Agent 仍真实存活时,才将报错写入文件并投喂自愈
    let agent_alive = if snap.agent != "shell" && snap.retries_used < snap.max_verify_retries {
        let ctx_chk = ctx.clone();
        tokio::task::spawn_blocking(move || has_live_conversational_agent(&ctx_chk, term_id))
            .await
            .unwrap_or(false)
    } else {
        false
    };
    if agent_alive {
        let next_retry = snap.retries_used + 1;
        let repair_marker = ctx.bridge.next_marker();
        let header = format!(
            "VibeTerm Verification Failed (repair {next_retry}/{}) [{}]",
            snap.max_verify_retries, repair_marker
        );
        let body = format!(
            "Verification command `{verify_cmd}` failed (exit_code={:?}, timed_out={}).\n\n## Output\n```\n{}\n```\n\nFix the root cause in this worktree and finish your turn; VibeTerm will automatically re-run `{verify_cmd}`.",
            outcome.exit_code, outcome.timed_out, outcome.output
        );
        if let Ok((_, fail_file)) =
            write_worker_runtime_markdown(snap.task_id, "repair", &header, &repair_marker, &body)
        {
            let clean_path = vibeterm_config::strip_verbatim_drive(&fail_file.to_string_lossy())
                .replace('\\', "/");
            // 注入行严禁包含反引号(`),双重防止极端竞态下退回裸 Shell 时触发命令替换
            let inject_line = format!(
                "[{header}]: Verification failed. Read full error output at '{clean_path}', fix the issue, and complete your turn."
            );
            let baseline = ctx.terminals.total_bytes(term_id).unwrap_or(0);
            let _ = ctx
                .tasks
                .set_agent_turn_done(snap.task_id, term_id, false, None);
            if deliver_single_line_to_terminal(ctx, term_id, &snap.name, &inject_line, true)
                .await
                .is_ok()
            {
                let transitioned = {
                    let mut workers = ctx
                        .bridge
                        .fleet
                        .workers
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    if let Some(w) = workers.get_mut(&snap.task_id) {
                        if w.phase == WorkerPhase::Verifying {
                            w.retries_used = next_retry;
                            w.active_marker = Some(repair_marker);
                            w.saw_turn_marker = false;
                            w.baseline_bytes = baseline;
                            w.turn_started_at = Some(Instant::now());
                            w.phase = WorkerPhase::Running;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                };
                if transitioned {
                    let _ = ctx
                        .tasks
                        .set_verify_status(snap.task_id, Some("failed".into()));
                    let _ = ctx.tasks.set_status_pill(
                        snap.task_id,
                        Some(format!(
                            "repairing ({next_retry}/{})",
                            snap.max_verify_retries
                        )),
                    );
                    if let Some(cb) = &ctx.on_tasks_dirty {
                        cb();
                    }
                }
                return;
            }
        }
    }

    // 重试耗尽、Agent 已退出或非对话式 Shell Worker:标记 `VerifyFailed` 并汇总上报父工头 Inbox
    let marked_failed = {
        let mut workers = ctx
            .bridge
            .fleet
            .workers
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(w) = workers.get_mut(&snap.task_id) {
            if w.phase == WorkerPhase::Verifying {
                w.phase = WorkerPhase::VerifyFailed;
                true
            } else {
                false
            }
        } else {
            false
        }
    };
    if !marked_failed {
        return;
    }
    let _ = ctx
        .tasks
        .set_verify_status(snap.task_id, Some("failed".into()));
    let _ = ctx
        .tasks
        .set_status_pill(snap.task_id, Some("✗ verify failed".into()));
    let diff_stat = summarize_git_diff_stat(&snap.cwd).await;
    let tail_err = truncate_summary(&outcome.output, 900);
    ctx.bridge.fleet.post_inbox_event(
        snap.parent_task_id,
        InboxEventKind::VerifyFailed,
        snap.task_id,
        snap.name,
        snap.branch,
        Some(snap.cwd),
        format!(
            "Verification `{verify_cmd}` failed after {} attempt(s):\n{tail_err}",
            snap.retries_used + 1
        ),
        diff_stat,
        Some("failed".into()),
    );
    if let Some(cb) = &ctx.on_tasks_dirty {
        cb();
    }
    pump_worker_queue(ctx).await;
}

/// 当接收方工头存在未读新 Inbox 消息、已过 1.5s 合并防抖窗口、且工头正在运行对话式 AI Agent 并处于安静 Idle 态时,
/// 单行温和唤醒工头执行 `vibeterm inbox`。绝不在工头 Running / WaitingInput / 裸 Shell 时注入。
async fn maybe_nudge_idle_foremen(ctx: &BridgeContext) {
    let candidates: Vec<(TaskId, usize, u64, String)> = {
        let rt = ctx
            .bridge
            .fleet
            .inbox
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        let mut out = Vec::new();
        for (&task_id, arrival) in &rt.last_arrival {
            if now.duration_since(*arrival) < FOREMAN_NUDGE_COALESCE {
                continue;
            }
            let Some(msgs) = rt.loaded.get(&task_id) else {
                continue;
            };
            let unread: Vec<&InboxMessage> = msgs.iter().filter(|m| !m.read).collect();
            let Some(max_id) = unread.iter().map(|m| m.id).max() else {
                continue;
            };
            let prev_nudged = rt.last_nudged_max_id.get(&task_id).copied().unwrap_or(0);
            if max_id <= prev_nudged {
                continue;
            }
            let mut seen_pairs = Vec::new();
            let mut brief = Vec::new();
            for m in unread.iter().rev() {
                let pair = (m.from_task_id, m.kind.label());
                if !seen_pairs.contains(&pair) {
                    seen_pairs.push(pair);
                    brief.push(format!("#{} {}", pair.0, pair.1));
                    if brief.len() >= 4 {
                        break;
                    }
                }
            }
            out.push((task_id, unread.len(), max_id, brief.join(", ")));
        }
        out
    };

    for (foreman_id, unread_count, max_id, brief) in candidates {
        let Some(dto) = ctx.tasks.task_dto(foreman_id).ok().flatten() else {
            continue;
        };
        let Some((term_id, Some(agent_kind))) = pick_target_terminal(ctx, &dto, None) else {
            continue;
        };
        if !matches!(agent_kind.as_str(), "claude" | "codex" | "agy" | "grok") {
            continue;
        }
        if matches!(dto.status, TaskStatus::Running | TaskStatus::WaitingInput) {
            continue;
        }
        if !ctx
            .bridge
            .terminal_quiet_for_nudge(term_id, Duration::from_millis(4000))
        {
            continue;
        }
        let (st, _, since_chunk_ms) = tick_and_sync_detector(ctx, term_id, dto.status);
        if st != TaskStatus::Idle && st != TaskStatus::Done {
            continue;
        }
        if since_chunk_ms < FOREMAN_IDLE_SETTLE_MS {
            continue;
        }
        // 实时复核对话式 AI 子进程仍存活(防 Agent 刚退出回裸 Shell 而 3s 轮询尚未刷新)
        let ctx_chk = BridgeContext {
            terminals: ctx.terminals.clone(),
            tasks: ctx.tasks.clone(),
            status_detectors: ctx.status_detectors.clone(),
            bridge: ctx.bridge.clone(),
            app_handle: None,
            on_tasks_dirty: None,
            spawn_task_pty: None,
        };
        let agent_alive =
            tokio::task::spawn_blocking(move || has_live_conversational_agent(&ctx_chk, term_id))
                .await
                .unwrap_or(false);
        if !agent_alive {
            continue;
        }

        // 不含任何反引号;只要唤醒文本已上屏(Ok 或因临门黄灯返回 Err(3) 留在输入栏),均推进 `last_nudged_max_id` 防重复拼接
        let line = format!(
            "[VibeTerm Fleet]: {unread_count} unread inbox event(s) ({brief}). Run 'vibeterm inbox' to review."
        );
        let res = deliver_single_line_to_terminal(ctx, term_id, &dto.name, &line, true).await;
        if matches!(res, Ok(_) | Err((3, _))) {
            let mut rt = ctx
                .bridge
                .fleet
                .inbox
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let cur = rt.last_nudged_max_id.get(&foreman_id).copied().unwrap_or(0);
            if max_id > cur {
                rt.last_nudged_max_id.insert(foreman_id, max_id);
            }
        }
    }
}

// ============================
// Unit Tests
// ============================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_inheritance_maps_flags_without_privilege_escalation() {
        // 1) 受控父工头(包括仅带 --allow-dangerously-skip-permissions 但未激活 bypass)必须保持 Supervised
        assert_eq!(
            detect_parent_approval_level("claude"),
            ParentApprovalLevel::Supervised
        );
        assert_eq!(
            detect_parent_approval_level(
                "claude --allow-dangerously-skip-permissions --model opus"
            ),
            ParentApprovalLevel::Supervised
        );
        assert_eq!(
            build_agent_cli_command("claude", ParentApprovalLevel::Supervised, "Read /tmp/a.md")
                .unwrap(),
            "claude \"Read /tmp/a.md\""
        );
        assert_eq!(
            build_agent_cli_command("codex", ParentApprovalLevel::Supervised, "Read /tmp/a.md")
                .unwrap(),
            "codex \"Read /tmp/a.md\""
        );
        assert_eq!(
            build_agent_cli_command("agy", ParentApprovalLevel::Supervised, "Read /tmp/a.md")
                .unwrap(),
            "agy -i \"Read /tmp/a.md\""
        );
        assert_eq!(
            build_agent_cli_command("grok", ParentApprovalLevel::Supervised, "Read /tmp/a.md")
                .unwrap(),
            "grok \"Read /tmp/a.md\""
        );

        // 2) 父工头开启免确认时,跨厂商映射对等免确认标志(且 Codex 默认保留 workspace-write 沙箱)
        assert_eq!(
            detect_parent_approval_level("node /opt/bin/claude --dangerously-skip-permissions"),
            ParentApprovalLevel::AutoApproveWorkspace
        );
        assert_eq!(
            detect_parent_approval_level("claude --permission-mode bypassPermissions"),
            ParentApprovalLevel::AutoApproveWorkspace
        );
        assert_eq!(
            detect_parent_approval_level("agy --mode auto"),
            ParentApprovalLevel::AutoApproveWorkspace
        );
        assert_eq!(
            detect_parent_approval_level("grok --always-approve"),
            ParentApprovalLevel::AutoApproveWorkspace
        );
        assert_eq!(
            detect_parent_approval_level("codex -a never -s workspace-write"),
            ParentApprovalLevel::AutoApproveWorkspace
        );
        assert_eq!(
            build_agent_cli_command(
                "codex",
                ParentApprovalLevel::AutoApproveWorkspace,
                "Read /tmp/a.md"
            )
            .unwrap(),
            "codex -a never -s workspace-write \"Read /tmp/a.md\""
        );
        assert_eq!(
            build_agent_cli_command(
                "grok",
                ParentApprovalLevel::AutoApproveWorkspace,
                "Read /tmp/a.md"
            )
            .unwrap(),
            "grok --always-approve \"Read /tmp/a.md\""
        );

        // 3) 仅当父工头显式关闭沙箱时,Codex 子 Worker 才继承 --dangerously-bypass-approvals-and-sandbox
        assert_eq!(
            detect_parent_approval_level("codex --dangerously-bypass-approvals-and-sandbox"),
            ParentApprovalLevel::BypassAllAndSandbox
        );
        assert_eq!(
            detect_parent_approval_level("codex -a never -s danger-full-access"),
            ParentApprovalLevel::BypassAllAndSandbox
        );
        // 4) 受控防提权加固:引号内 Prompt 提及 `--yolo`、`--` 之后的参数、以及显式 `-s read-only` 一律保持 Supervised
        assert_eq!(
            detect_parent_approval_level("claude \"explain what --yolo and --full-auto do\""),
            ParentApprovalLevel::Supervised
        );
        assert_eq!(
            detect_parent_approval_level("claude -- --dangerously-skip-permissions"),
            ParentApprovalLevel::Supervised
        );
        assert_eq!(
            detect_parent_approval_level("codex -a never -s read-only"),
            ParentApprovalLevel::Supervised
        );
        assert_eq!(
            detect_parent_approval_level("claude --permission-mode dontAsk"),
            ParentApprovalLevel::AutoApproveWorkspace
        );
        assert_eq!(
            build_agent_cli_command(
                "codex",
                ParentApprovalLevel::BypassAllAndSandbox,
                "Read /tmp/a.md"
            )
            .unwrap(),
            "codex --dangerously-bypass-approvals-and-sandbox \"Read /tmp/a.md\""
        );
    }

    #[test]
    fn branch_slug_and_validator_handle_cjk_and_reject_unsafe_refs() {
        assert_eq!(
            slugify_branch_component("Fix Auth Token!"),
            "fix-auth-token"
        );
        assert_eq!(slugify_branch_component("订单支付重构"), "worker");
        assert_eq!(
            validate_branch_name("vt/auth-fix-1").unwrap(),
            "vt/auth-fix-1"
        );
        assert!(validate_branch_name("-bad").is_err());
        assert!(validate_branch_name("feat/..escape").is_err());
        assert!(validate_branch_name("feat/space here").is_err());
        assert!(validate_branch_name("refs.lock").is_err());
    }

    #[tokio::test]
    async fn verification_runner_captures_pass_fail_and_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let ok = run_verification_command(dir.path(), "echo VERIFY_OK", 10)
            .await
            .unwrap();
        assert!(ok.passed);
        assert_eq!(ok.exit_code, Some(0));
        assert!(ok.output.contains("VERIFY_OK"));

        #[cfg(unix)]
        {
            let fail = run_verification_command(dir.path(), "echo BAD_TEST >&2; exit 7", 10)
                .await
                .unwrap();
            assert!(!fail.passed);
            assert_eq!(fail.exit_code, Some(7));
            assert!(fail.output.contains("BAD_TEST"));

            let timed = run_verification_command(dir.path(), "sleep 10", 2)
                .await
                .unwrap();
            assert!(!timed.passed);
            assert!(timed.timed_out);

            // >256KB 大输出验证:必须全程排空至 EOF 不触发 SIGPIPE 假失败,且完整保留末尾标记
            let large = run_verification_command(
                dir.path(),
                "awk 'BEGIN { for (i = 0; i < 6000; i++) printf \"line-%04d-0123456789012345678901234567890123456789\\n\", i; print \"FINAL_TAIL_MARKER_OK\" }'",
                15,
            )
            .await
            .unwrap();
            assert!(
                large.passed,
                "large stdout must not fail with SIGPIPE: {}",
                large.output
            );
            assert!(large.output.contains("FINAL_TAIL_MARKER_OK"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn hydrate_blocks_symlink_escape_and_exempts_unmodified_hydrated_files() {
        let src_tmp = tempfile::tempdir().unwrap();
        let wt_tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();

        let repo = vibeterm_config::canonicalize_clean(src_tmp.path()).unwrap();
        let wt = vibeterm_config::canonicalize_clean(wt_tmp.path()).unwrap();

        std::fs::write(repo.join(".env.local"), "SECRET=1\n").unwrap();
        std::fs::create_dir_all(repo.join("config")).unwrap();
        std::fs::write(repo.join("config/local.json"), "{\"ok\":true}\n").unwrap();
        std::fs::write(
            repo.join(".worktreeinclude"),
            "config/local.json\nescape/pwn.txt\n",
        )
        .unwrap();
        std::fs::create_dir_all(repo.join("escape")).unwrap();
        std::fs::write(repo.join("escape/pwn.txt"), "PWNED").unwrap();

        // 在目标 worktree 中预置指向外部目录的符号链接 `escape` -> 必须被拒绝写入
        std::os::unix::fs::symlink(outside.path(), wt.join("escape")).unwrap();

        let fleet = FleetState::new();
        let hashes = hydrate_worktree_env_files(&repo, &repo, &wt);
        fleet.record_hydrated_files(&wt, hashes);

        assert!(wt.join(".env.local").is_file());
        assert!(wt.join("config/local.json").is_file());
        assert!(
            !outside.path().join("pwn.txt").exists(),
            "symlink directory escape must be blocked"
        );

        let mut st = vibeterm_git::WorktreeStatus {
            is_dirty: true,
            untracked: 2,
            untracked_files: vec![".env.local".into(), "config/local.json".into()],
            ..Default::default()
        };
        assert!(
            fleet.is_status_clean_ignoring_hydrated(&wt, &st),
            "unmodified hydrated files should be treated as clean"
        );

        // 一旦水合文件被修改或新增了其他未跟踪文件,必须立即判为脏工作树予以保护
        std::fs::write(wt.join(".env.local"), "SECRET=MODIFIED\n").unwrap();
        assert!(!fleet.is_status_clean_ignoring_hydrated(&wt, &st));

        std::fs::write(wt.join(".env.local"), "SECRET=1\n").unwrap();
        st.untracked = 3;
        st.untracked_files.push("src/new_code.rs".into());
        assert!(!fleet.is_status_clean_ignoring_hydrated(&wt, &st));
    }

    #[test]
    fn agy_worktree_trust_overlay_inherits_only_for_trusted_parent_and_cleans_up() {
        // 与 bridge::tests 共享 VIBETERM_CONFIG_DIR 互斥隔离守卫,消除 Windows CI 并行测试路径竞争
        let _iso = crate::bridge::tests::IsolatedBridgeEnv::new();
        let tmp = tempfile::tempdir().unwrap();
        let trusted_repo = tmp.path().join("VibeTerm");
        let untrusted_repo = tmp.path().join("UntrustedProj");
        let wt_dir = tmp.path().join("worktrees").join("wt-worker-1");
        std::fs::create_dir_all(&trusted_repo).unwrap();
        std::fs::create_dir_all(&untrusted_repo).unwrap();
        std::fs::create_dir_all(&wt_dir).unwrap();

        // 模拟用户 settings.json 中带末尾斜杠的历史信任记录
        let fake_settings = tmp.path().join("settings.json");
        let settings_raw = serde_json::to_vec(&serde_json::json!({
            "model": "Gemini Neon (XHigh)",
            "trustedWorkspaces": [format!("{}/", trusted_repo.display())],
        }))
        .unwrap();
        std::fs::write(&fake_settings, &settings_raw).unwrap();

        let loaded = read_agy_trusted_workspaces_at(&fake_settings);
        assert_eq!(loaded.len(), 1);
        assert!(is_workspace_trusted_in_list(&loaded, &trusted_repo, None));
        assert!(is_workspace_trusted_in_list(
            &loaded,
            &wt_dir,
            Some(&trusted_repo)
        ));
        assert!(!is_workspace_trusted_in_list(
            &loaded,
            &untrusted_repo,
            None
        ));

        // 生成会话级 overlay JSON:保留既有项并追加新建外部 Worktree 变体,且原 settings.json 零改动
        let overlay_bytes = build_agy_trusted_overlay_json(&loaded, &wt_dir).unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&overlay_bytes).unwrap();
        let arr: Vec<String> = parsed["trustedWorkspaces"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        assert!(arr.contains(&loaded[0]));
        assert!(is_workspace_trusted_in_list(&arr, &wt_dir, None));
        assert_eq!(std::fs::read(&fake_settings).unwrap(), settings_raw);

        // 验证命令拼接:inherit_agy_trust=true 时带 --settings 与 --add-dir;false 时绝不注入 --settings
        let mut worker = ManagedWorker {
            task_id: 9001,
            parent_task_id: 1,
            name: "agy-slice-1".into(),
            cwd: wt_dir.to_string_lossy().to_string(),
            branch: Some("vt/agy-slice-1".into()),
            agent: "agy".into(),
            approval: ParentApprovalLevel::Supervised,
            inherit_agy_trust: true,
            prompt: "Implement feature X".into(),
            verify_cmd: None,
            max_verify_retries: 0,
            retries_used: 0,
            depends_on: Vec::new(),
            phase: WorkerPhase::Running,
            term_id: None,
            active_marker: None,
            saw_turn_marker: false,
            baseline_bytes: 0,
            launch_sent: false,
            turn_started_at: None,
            consecutive_waiting_ticks: 0,
            waiting_escalated: false,
            last_escalated_bytes: 0,
        };
        let cmd_trusted = prepare_worker_launch_command(&worker, "VT-1").unwrap();
        assert!(cmd_trusted.contains("--settings "));
        assert!(cmd_trusted.contains("agy-settings.json"));
        assert!(cmd_trusted.contains("--add-dir "));

        worker.inherit_agy_trust = false;
        let cmd_untrusted = prepare_worker_launch_command(&worker, "VT-2").unwrap();
        assert!(!cmd_untrusted.contains("--settings "));
        assert!(cmd_untrusted.contains("--add-dir "));

        // 清理子任务运行时状态时同步删除隔离目录 workers/task-9001
        let rt_dir = ensure_isolated_worker_runtime_dir(9001).unwrap();
        assert!(rt_dir.is_dir());
        let fleet = FleetState::new();
        fleet.remove_task_runtime(9001);
        assert!(!rt_dir.exists());
    }

    fn make_test_worker(
        task_id: TaskId,
        phase: WorkerPhase,
        depends_on: Vec<TaskId>,
    ) -> ManagedWorker {
        ManagedWorker {
            task_id,
            parent_task_id: 1,
            name: format!("worker-{task_id}"),
            cwd: ".".into(),
            branch: None,
            agent: "shell".into(),
            approval: ParentApprovalLevel::Supervised,
            inherit_agy_trust: false,
            prompt: "echo ok".into(),
            verify_cmd: None,
            max_verify_retries: 0,
            retries_used: 0,
            depends_on,
            phase,
            term_id: None,
            active_marker: None,
            saw_turn_marker: false,
            baseline_bytes: 0,
            launch_sent: false,
            turn_started_at: None,
            consecutive_waiting_ticks: 0,
            waiting_escalated: false,
            last_escalated_bytes: 0,
        }
    }

    fn make_test_task_dto(
        id: TaskId,
        status: TaskStatus,
        verify_status: Option<&str>,
    ) -> vibeterm_ipc::TaskDto {
        vibeterm_ipc::TaskDto {
            id,
            name: format!("task-{id}"),
            cwd: Some(".".into()),
            status,
            terminal_ids: vec![],
            location: vibeterm_ipc::TaskLocation::MainWorkspace,
            split_tree: vibeterm_ipc::SplitNode::Leaf { slot_id: 0 },
            worktree: None,
            agent_kind: None,
            last_output: None,
            notify_muted: false,
            effort: None,
            parent_task_id: None,
            status_pill: None,
            verify_status: verify_status.map(str::to_string),
            conflict_files: None,
            worker_phase: None,
        }
    }

    #[test]
    fn evaluate_dependencies_handles_ready_waiting_completed_cleanup_and_failures() {
        let mut workers = HashMap::new();
        workers.insert(10, make_test_worker(10, WorkerPhase::Running, vec![]));
        workers.insert(11, make_test_worker(11, WorkerPhase::Completed, vec![]));
        workers.insert(12, make_test_worker(12, WorkerPhase::VerifyFailed, vec![]));
        let mut completed = HashSet::new();
        completed.insert(13); // 模拟已完成并被 cleanup 移除的任务

        let live_dto = |id: TaskId| {
            if matches!(id, 10..=12) {
                Some(make_test_task_dto(id, TaskStatus::Running, None))
            } else if id == 20 {
                Some(make_test_task_dto(20, TaskStatus::Done, Some("passed")))
            } else if id == 21 {
                Some(make_test_task_dto(21, TaskStatus::Done, Some("failed")))
            } else {
                None
            }
        };

        // 无依赖 / 已完成 / 已 cleanup 的已完成任务 / 已 Done 的非托管任务 -> Ready
        assert_eq!(
            evaluate_worker_dependencies(&[], &workers, &completed, live_dto),
            DepState::Ready
        );
        assert_eq!(
            evaluate_worker_dependencies(&[11, 13, 20], &workers, &completed, live_dto),
            DepState::Ready
        );
        assert_eq!(format_dep_ids(&[10, 11]), "#10,#11");

        // 依赖仍在 Running -> Waiting
        assert_eq!(
            evaluate_worker_dependencies(&[10, 11], &workers, &completed, live_dto),
            DepState::Waiting(vec![10])
        );

        // 前置 Worker VerifyFailed -> Failed
        assert!(matches!(
            evaluate_worker_dependencies(&[11, 12], &workers, &completed, live_dto),
            DepState::Failed(12, _)
        ));

        // 前置非托管任务验证失败 -> Failed
        assert!(matches!(
            evaluate_worker_dependencies(&[21], &workers, &completed, live_dto),
            DepState::Failed(21, _)
        ));

        // 前置任务未完成就被关闭 -> Failed
        assert!(matches!(
            evaluate_worker_dependencies(&[999], &workers, &completed, live_dto),
            DepState::Failed(999, _)
        ));
    }

    #[test]
    fn dependency_cycle_detector_catches_direct_and_indirect_cycles() {
        let mut workers = HashMap::new();
        workers.insert(10, make_test_worker(10, WorkerPhase::Queued, vec![]));
        workers.insert(11, make_test_worker(11, WorkerPhase::Queued, vec![10]));
        workers.insert(12, make_test_worker(12, WorkerPhase::Queued, vec![11]));

        assert!(!has_dependency_cycle(13, &[12], &workers));
        assert!(has_dependency_cycle(10, &[10], &workers));
        assert!(has_dependency_cycle(10, &[12], &workers));
    }

    #[test]
    fn remove_task_runtime_preserves_completed_worker_memory() {
        let _iso = crate::bridge::tests::IsolatedBridgeEnv::new();
        let fleet = FleetState::new();
        {
            let mut w = fleet.workers.lock().unwrap();
            w.insert(50, make_test_worker(50, WorkerPhase::Completed, vec![]));
            w.insert(51, make_test_worker(51, WorkerPhase::Running, vec![]));
        }
        fleet.remove_task_runtime(50);
        fleet.remove_task_runtime(51);
        let done = fleet.completed_workers.lock().unwrap();
        assert!(done.contains(&50));
        assert!(!done.contains(&51));
    }
}
