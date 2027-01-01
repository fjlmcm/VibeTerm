//! IPC schema
//!
//! 本 crate 只定义跨 Rust/Web 的数据结构与统一错误类型,不依赖任何业务 crate。
//! Web 侧(packages/ipc-types/src/generated.ts)由 specta 自动生成(见 src/ts_export.rs)。

use serde::{Deserialize, Serialize};

// ---- IDs ----
pub type TerminalId = u32;
pub type TaskId = u32;

// ---- Tasks ----
#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
pub struct TaskDto {
    pub id: TaskId,
    pub name: String,
    pub cwd: Option<String>,
    pub status: TaskStatus,
    pub terminal_ids: Vec<TerminalId>,
    /// 任务在哪显示("main" / "floating-<label>" / "nowhere")
    pub location: TaskLocation,
    /// 任务的分屏布局,后端为 source of truth,主 + 浮窗都读它。
    /// 老 tasks.json 没此字段时 default singleLeaf(0)。
    #[serde(default = "default_split_tree")]
    pub split_tree: SplitNode,
    /// Git worktree 挂载(可选,L1)。挂载后 PTY cwd = worktree_path。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeRef>,
    /// 识别到的 agent(从前台进程扫出来,周期刷新)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_kind: Option<String>,
    /// 终端最新输出末行(任务名下显示一行 Prowl 风格状态)。
    /// 不持久化到 tasks.json,emit_tasks_changed 时实时填充。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_output: Option<String>,
    /// 通知静音. true 时该 task 不弹系统通知 (持久化到 tasks.json).
    #[serde(default)]
    pub notify_muted: bool,
    /// agent 当前 reasoning effort 等级 (low/medium/high/xhigh/max). None = 未知.
    /// 来源:嗅探 claude 工作动画 "thinking with <effort> effort"(零侵入)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// 父工头任务 ID(None = 顶层任务/工头; Some(pid) = 由工头 `vibeterm spawn` 派生的子 Worker 任务)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_task_id: Option<TaskId>,
    /// Agent 或军团调度器写入的简短侧栏进度胶囊(如 `"queued"` / `"verifying..."` / `"3/8 passed"`),不持久化。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_pill: Option<String>,
    /// 宿主确定性验证门禁状态(`"pending"` / `"running"` / `"passed"` / `"failed"`),不持久化。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_status: Option<String>,
    /// 同一主仓库下与其他并发 Worktree 重叠修改的文件路径预警(Conflict Radar,最多 5 条,不持久化)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict_files: Option<Vec<String>>,
    /// 宿主军团子 Worker 生命周期阶段(仅 `vibeterm spawn` 派生的受管 Worker 携带,不持久化)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_phase: Option<WorkerPhaseDto>,
}

/// 受管子 Worker 的宿主状态机阶段(供前端精确区分排队/运行/验证/完成/失败/异常退出)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum WorkerPhaseDto {
    Queued,
    Running,
    Verifying,
    Completed,
    VerifyFailed,
    Exited,
}

/// 任务挂载的 git worktree 信息(L1)。
/// `head/is_dirty/ahead/behind/status_updated_at` 由后台轮询刷新。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, specta::Type)]
pub struct WorktreeRef {
    /// 主仓库 toplevel(用于 `git worktree` 命令的 cwd)
    pub repo_path: String,
    /// worktree 实际路径(也是 PTY cwd)
    pub worktree_path: String,
    /// 当前分支(detached 时为 None)
    pub branch: Option<String>,
    /// HEAD commit sha(可能为空,首次未刷新时)
    #[serde(default)]
    pub head: String,
    #[serde(default)]
    pub is_dirty: bool,
    #[serde(default)]
    pub ahead: u32,
    #[serde(default)]
    pub behind: u32,
    /// 上次状态刷新的 unix ms(0 = 从未刷新)
    #[serde(default)]
    pub status_updated_at: u64,
}

fn default_split_tree() -> SplitNode {
    SplitNode::Leaf { slot_id: 0 }
}

/// 分屏树 mirror(前端 ui-core/src/split TS 类型 1:1 对应)
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, specta::Type)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SplitNode {
    Leaf {
        slot_id: u32,
    },
    Split {
        orientation: Orientation,
        children: Vec<SplitNode>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ratios: Option<Vec<f64>>,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum Orientation {
    H,
    V,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Idle,
    Running,
    WaitingInput,
    /// agent/命令"完成但用户未看"。语义层:
    /// 当所有终端归于 idle 且该 task 不是当前 active main 时,聚合状态 = Done。
    /// 用户切到该 task 后转回 Idle。
    Done,
    /// agent 在 Running 状态超过 stall_threshold_ms (默认 5 分钟) 无任何输出,
    /// 且进程层识别为 agent_kind.is_some()(普通 shell 命令不打这个标)。
    /// 通常是 agent 卡死 / 网络挂了 / 等待用户但 prompt 没识别出来.
    /// 触发系统通知,用户可点回看。
    Stalled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, specta::Type)]
#[serde(tag = "kind", content = "label")]
pub enum TaskLocation {
    Nowhere,
    MainWorkspace,
    Floating(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
pub struct CreateTaskOpts {
    pub name: String,
    pub cwd: Option<String>,
    /// 同时挂一个 worktree(可选)。携带时 task.cwd 会被覆盖为 worktree_path。
    #[serde(default)]
    pub worktree: Option<WorktreeRef>,
}

// ---- Spawn ----
#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
pub struct SpawnPtyOpts {
    pub rows: u16,
    pub cols: u16,
    pub cwd: Option<String>,
    pub command: Option<String>,
    pub args: Option<Vec<String>>,
    pub env: Option<Vec<(String, String)>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
pub struct SpawnPtyResult {
    pub terminal_id: TerminalId,
    /// slot 幂等命中、attach 共享 PTY 时为 Some(订阅 id):前端组件卸载时据此 detach,
    /// 否则浮窗每次开关都给共享 PTY 永久多挂一个 sink。全新 spawn 为 None(初始
    /// sink 是状态嗅探主 sink,随 PTY 生命周期存续,不可 detach)。
    pub sink_id: Option<u64>,
    /// 本次调用是否全新创建了底层 PTY(`true` = 冷启动或已退出后重建,前端可回放持久化快照;
    /// `false` = 幂等附着已存活 PTY,后端 `add_sink` 已回放内存 ring,前端切勿重复灌入旧快照)。
    #[serde(default)]
    pub created: bool,
}

// ---- Statistics 等(暂不用,留 schema) ----

// ---- 统一错误模型 ----
#[derive(Debug, thiserror::Error, Serialize, Deserialize, Clone, specta::Type)]
#[serde(tag = "kind", content = "detail")]
pub enum IpcError {
    #[error("not found: {resource} ({id})")]
    NotFound { resource: String, id: String },

    #[error("permission denied: {reason}")]
    PermissionDenied { reason: String },

    #[error("pty spawn failed: {reason}")]
    PtySpawnFailed { reason: String },

    /// panic 在 IPC handler 内被捕获 / 未分类错误。trace_id 关联日志。
    #[error("internal error (trace_id={trace_id})")]
    Unknown { trace_id: String },
}

/// IPC Result 别名 — 所有 invoke 命令应返回 `IpcResult<T>`。
pub type IpcResult<T> = Result<T, IpcError>;
