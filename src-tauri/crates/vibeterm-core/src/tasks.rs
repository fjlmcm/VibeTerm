//! 任务注册表 + 任务/终端关联
//!
//!   - 任务 CRUD(create / close / rename / pin / reorder)
//!   - 每个 task 关联多个 terminal(平级 tab,无分屏)
//!   - 任务激活态(主工作区当前显示哪个 task)
//!   - 任务"在哪显示"(main / floating-<label> / nowhere)
//!   - 状态聚合规则:max(waiting_input > running > idle)
//!   - 持久化(每次 mutate 立刻 save tasks.json)

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use vibeterm_ipc::{SplitNode, TaskDto, TaskLocation, TaskStatus, TerminalId, WorktreeRef};
use vibeterm_tasks::{TaskId, TaskSnapshot, TasksFile};

#[derive(thiserror::Error, Debug)]
pub enum TaskError {
    #[error("task not found: {0}")]
    NotFound(TaskId),
    #[error("terminal {1} not attached to task {0}")]
    TerminalNotAttached(TaskId, TerminalId),
    #[error("tasks io: {0}")]
    TasksIo(#[from] vibeterm_tasks::TasksError),
    #[error("registry poisoned")]
    Poisoned,
}

#[derive(Debug, Clone)]
struct TaskRuntime {
    name: String,
    cwd: Option<String>,
    terminal_ids: Vec<TerminalId>,
    terminal_statuses: HashMap<TerminalId, TaskStatus>,
    /// 单调状态 epoch(per-terminal):拒绝旧 epoch 乱序回写覆盖新状态。
    terminal_status_epochs: HashMap<TerminalId, u64>,
    location: TaskLocation,
    split_tree: SplitNode,
    /// 挂载的 git worktree(可选)
    worktree: Option<WorktreeRef>,
    /// 用户是否看过最近一次"完成事件"。
    /// 终端从 Running → Idle 且该 task 不是 active_main 时 → seen=false。
    /// 用户切到该 task 时 → seen=true。
    /// 任何终端转为 Running/WaitingInput → seen=true(被新工作覆盖,不再算"未看")。
    seen: bool,
    /// 进程层 agent 识别结果(由后台轮询写入)。**per-terminal**:一个 task 可分屏多个 agent,
    /// 各终端独立识别(key=terminal_id),故按终端存而非 task 级单值。
    agent_kinds: HashMap<TerminalId, String>,
    /// 关键:slot_id → terminal_id 映射(后端做幂等,前端无需判断 spawn/attach)。
    /// 同一 (task, slot) 第二次 spawn 直接返回已有 terminal_id + add_sink。
    /// 主窗和浮窗同时挂载时,确保它们共享同一个 PTY。
    slot_terminals: HashMap<u32, TerminalId>,
    /// 通知静音 (持久化). 通知层每次弹之前查它.
    notify_muted: bool,
    /// agent 当前 reasoning effort 等级 (low/medium/high/xhigh/max), 来自 hook payload 的
    /// effort.level. 实时(每个携带 effort 的 event 刷新); 比 transcript 解析更直接.
    effort: Option<String>,
    /// 父工头任务 ID(持久化):None = 顶层任务, Some(pid) = 由工头派生的子 Worker。
    parent_task_id: Option<TaskId>,
    /// 运行期侧栏状态胶囊(不落盘)。
    status_pill: Option<String>,
    /// 运行期验证门禁状态(`"pending"`/`"running"`/`"passed"`/`"failed"`,不落盘)。
    verify_status: Option<String>,
    /// 当前 Worktree 已修改/暂存文件集合(不落盘,供跨 Worktree 冲突雷达内存求交)。
    worktree_changed_files: Vec<String>,
    /// 与同仓库其他 Worktree 重叠修改的文件列表(不落盘,最多 5 条)。
    conflict_files: Option<Vec<String>>,
    /// agent transcript 当前轮状态,**per-terminal**(key=terminal_id):
    /// true=该终端刚答完一轮、false=正在干、缺键=非 transcript agent(走 PTY 嗅探)。
    /// 比 PTY 输出嗅探可靠 —— 压过 codex 底部状态栏持续刷新造成的"假 Running"。
    /// 一个 task 分屏多个 agent 时各终端独立,故按终端存而非 task 级单值。
    agent_turn_done: HashMap<TerminalId, bool>,
    /// 最近一次"已判定完成"的轮 id,**per-terminal**(key=terminal_id)。完成判定去重:
    /// turn_id 变了 = 新一轮答完 → 即使 3s 轮询没采到中间 working 那一拍(快轮、纯文本秒回)
    /// 也能判出;同 id 反复读到则不重复通知。缺键=尚未判过 / 该 agent 不提供 turn id(退回布尔跃迁)。
    last_completed_turn_id: HashMap<TerminalId, String>,
    /// 完成检测**绑定的 agent 会话 id**,**per-terminal**(key=terminal_id)。
    /// 同一个 `~/.claude/projects/<编码cwd>/` 目录下可能并存多个 claude 会话(同项目多终端 /
    /// 不同终端 app / cwd 有损编码碰撞的别的项目)。"取目录最新会话"会把别的 claude 的完成
    /// 误判成本终端的。绑定后本终端只读自己这个 `<sid>.jsonl` —— 上层在本终端确有产出时把当前
    /// 会话绑定到此(那一刻在写的就是它),据此精确归属完成。缺键=尚未绑定。
    agent_session_pins: HashMap<TerminalId, String>,
}

fn default_split_tree() -> SplitNode {
    SplitNode::Leaf { slot_id: 0 }
}

impl TaskRuntime {
    /// 状态聚合(**per-terminal**,综合一个 task 下所有 agent 终端):
    ///   - 每个终端:transcript 轮态 `agent_turn_done[term]` 压过该终端自己的 PTY 嗅探余波 ——
    ///     done=true 的终端忽略其 PTY 的 WaitingInput/Running(codex 答完后输入框误判、收尾噪音)。
    ///   - task 级优先级:任一终端 WaitingInput(真授权黄灯)> 任一在跑 → Running > 任一 Stalled
    ///     > 否则按 `seen` 判 Done/Idle。
    ///   - 分屏多 agent 时:A 答完 + B 仍在跑 → Running;全答完(未看)非当前 → Done。
    fn aggregated_status(&self, is_active: bool) -> TaskStatus {
        let mut any_waiting = false;
        let mut any_running = false;
        let mut any_stalled = false;
        // ① transcript 轮态:false=该终端轮在跑 → Running(压过该终端 PTY 的 idle/状态栏误判)。
        for done in self.agent_turn_done.values() {
            if !*done {
                any_running = true;
            }
        }
        // ② PTY 嗅探:transcript 已答完(true)的终端跳过 —— 以 transcript 为准,忽略答完后输入框
        //    被误判的 WaitingInput / 收尾输出的假 Running。其余终端(在跑 / 非 transcript agent)按嗅探。
        for (tid, status) in &self.terminal_statuses {
            if self.agent_turn_done.get(tid) == Some(&true) {
                continue;
            }
            match status {
                TaskStatus::WaitingInput => any_waiting = true,
                TaskStatus::Running => any_running = true,
                TaskStatus::Stalled => any_stalled = true,
                _ => {}
            }
        }
        // ③ task 级优先级:授权黄灯 > 在跑 > 卡死 > 完成/空闲。
        if any_waiting {
            return TaskStatus::WaitingInput;
        }
        if any_running {
            return TaskStatus::Running;
        }
        if any_stalled {
            return TaskStatus::Stalled;
        }
        // ④ 都不在跑/等待:未看(seen=false)非当前 → Done;看过/当前 → Idle。
        if !self.seen && !is_active {
            TaskStatus::Done
        } else {
            TaskStatus::Idle
        }
    }
}

/// (task, slot) → 串行化锁 — 类型本身就是文档, 拆 type alias 没什么收益.
type SlotLockMap = HashMap<(TaskId, u32), Arc<Mutex<()>>>;

pub struct TaskRegistry {
    inner: Mutex<Inner>,
    /// 串行化 tasks.json 写盘:持 save_lock 后再短持 inner 取最新快照并落盘
    /// (锁序严格 save_lock -> inner,无反序不死锁),保证并发修改不会用旧快照覆盖新状态。
    save_lock: Mutex<()>,
    /// 每 (task, slot) 一个 mutex,用于序列化"查 + spawn + bind"避免并发 race。
    /// 同 task+slot 并发挂载时,后到的请求会等先到的完成 bind,
    /// 然后查到 existing 走 attach 路径。
    slot_locks: Mutex<SlotLockMap>,
    /// 启动时 tasks.json 读失败(I/O 错误,内容未知)→ 只读模式:本进程所有 save 变 no-op,
    /// 绝不用空注册表覆盖用户可能完好的文件。
    read_only: bool,
}

struct Inner {
    next_id: TaskId,
    tasks: HashMap<TaskId, TaskRuntime>,
    order: Vec<TaskId>,
    active_main: Option<TaskId>,
    /// 主窗口是否有焦点。用户切到别的 app(失焦)时,即使有 active_main,也不算"正盯着" ——
    /// 该 task 完成会显 Done(未看)并计入 Dock 角标。重新聚焦时标 active_main 为已读。
    /// 不持久化(每次启动默认聚焦);属 UI 概念,故放 Inner 而非领域快照。
    window_focused: bool,
    /// 当前获得焦点的浮窗所属 task id(如窗口 `floating-{id}` 聚焦)。
    /// 该浮窗聚焦时,对应 task 视为正在被用户查看(标已读、不升 Done、不计角标)。
    focused_floating_task: Option<TaskId>,
}

fn collect_split_slot_ids(node: &SplitNode, out: &mut HashSet<u32>) {
    match node {
        SplitNode::Leaf { slot_id } => {
            out.insert(*slot_id);
        }
        SplitNode::Split { children, .. } => {
            for c in children {
                collect_split_slot_ids(c, out);
            }
        }
    }
}

impl Default for TaskRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskRegistry {
    pub fn new() -> Self {
        let (inner, read_only) = match vibeterm_tasks::load() {
            Ok(f) => (Inner::from_file(f), false),
            Err(e) => {
                tracing::warn!(err = %e, "tasks.json load failed, starting empty (read-only, 不落盘)");
                (Inner::empty(), true)
            }
        };
        Self {
            inner: Mutex::new(inner),
            save_lock: Mutex::new(()),
            slot_locks: Mutex::new(HashMap::new()),
            read_only,
        }
    }

    /// 串行写盘 tasks.json:先拿 save_lock 再短锁 inner 取最新快照,
    /// 避免并发 mutator 在释放 inner 后乱序落盘把新状态覆盖回旧状态。
    /// 只读模式下 no-op + warn(见 `read_only`)。
    fn save_latest(&self) {
        if self.read_only {
            tracing::warn!("tasks.json 只读模式(启动时读失败),跳过保存");
            return;
        }
        let _save_guard = match self.save_lock.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let snap = match self.inner.lock() {
            Ok(inner) => inner.snapshot(),
            Err(_) => {
                tracing::warn!("tasks.json inner poisoned, 跳过保存");
                return;
            }
        };
        if let Err(e) = vibeterm_tasks::save(&snap) {
            tracing::warn!(err = %e, "tasks.json save failed");
        }
    }

    /// 返回 (task, slot) 的 mutex。同一 (task, slot) 多次调用返回同一个 Arc。
    /// 先校验 task 存在,避免不存在的 task_id 在 slot_locks 中泄漏条目。
    pub fn slot_lock(&self, task_id: TaskId, slot_id: u32) -> Result<Arc<Mutex<()>>, TaskError> {
        {
            let inner = self.lock()?;
            if !inner.tasks.contains_key(&task_id) {
                return Err(TaskError::NotFound(task_id));
            }
        }
        let mut map = self.slot_locks.lock().map_err(|_| TaskError::Poisoned)?;
        Ok(map
            .entry((task_id, slot_id))
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone())
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Inner>, TaskError> {
        self.inner.lock().map_err(|_| TaskError::Poisoned)
    }

    pub fn list(&self) -> Result<Vec<TaskDto>, TaskError> {
        let inner = self.lock()?;
        Ok(inner.list_dto())
    }

    pub fn create(
        &self,
        name: String,
        cwd: Option<String>,
        worktree: Option<WorktreeRef>,
    ) -> Result<TaskId, TaskError> {
        self.create_at(name, cwd, worktree, false)
    }

    /// 创建新任务;`prepend == true` 时插入列表顶部(索引 0),`false` 时追加至列表尾部。
    pub fn create_at(
        &self,
        name: String,
        cwd: Option<String>,
        worktree: Option<WorktreeRef>,
        prepend: bool,
    ) -> Result<TaskId, TaskError> {
        let mut inner = self.lock()?;
        let mut id = inner.next_id;
        while inner.tasks.contains_key(&id) {
            id = id.wrapping_add(1);
        }
        inner.next_id = id.wrapping_add(1);
        // 挂了 worktree:cwd 强制等于 worktree_path,避免两处不一致
        let effective_cwd = worktree.as_ref().map(|w| w.worktree_path.clone()).or(cwd);
        inner.tasks.insert(
            id,
            TaskRuntime {
                name,
                cwd: effective_cwd,
                terminal_ids: vec![],
                terminal_statuses: HashMap::new(),
                terminal_status_epochs: HashMap::new(),
                location: TaskLocation::MainWorkspace,
                split_tree: default_split_tree(),
                worktree,
                seen: true,
                agent_kinds: HashMap::new(),
                slot_terminals: HashMap::new(),
                notify_muted: false,
                effort: None,
                parent_task_id: None,
                status_pill: None,
                verify_status: None,
                worktree_changed_files: Vec::new(),
                conflict_files: None,
                agent_turn_done: HashMap::new(),
                last_completed_turn_id: HashMap::new(),
                agent_session_pins: HashMap::new(),
            },
        );
        if prepend {
            inner.order.insert(0, id);
        } else {
            inner.order.push(id);
        }
        if inner.active_main.is_none() {
            inner.active_main = Some(id);
        }
        drop(inner);
        self.save_latest();
        Ok(id)
    }

    /// 在指定父工头任务 `parent_id` 名下创建子 Worker 任务:
    ///   - 校验父任务存在且自身不是子任务(`max_depth = 1`,禁止递归套娃派生);
    ///   - 默认 `notify_muted = true`(常规完成由工头 Inbox 静默汇总,不刷爆桌面横幅);
    ///   - 插入位置紧跟在父任务及其现有子任务块末尾,保持侧栏父子分组紧凑连续;
    ///   - 不抢夺用户当前 `active_main` 焦点。
    pub fn create_child(
        &self,
        parent_id: TaskId,
        name: String,
        cwd: Option<String>,
        worktree: Option<WorktreeRef>,
        initial_pill: Option<String>,
        initial_verify: Option<String>,
    ) -> Result<TaskId, TaskError> {
        let mut inner = self.lock()?;
        let Some(parent_rt) = inner.tasks.get(&parent_id) else {
            return Err(TaskError::NotFound(parent_id));
        };
        if parent_rt.parent_task_id.is_some() {
            return Err(TaskError::NotFound(parent_id));
        }
        let mut id = inner.next_id;
        while inner.tasks.contains_key(&id) {
            id = id.wrapping_add(1);
        }
        inner.next_id = id.wrapping_add(1);
        let effective_cwd = worktree.as_ref().map(|w| w.worktree_path.clone()).or(cwd);
        inner.tasks.insert(
            id,
            TaskRuntime {
                name,
                cwd: effective_cwd,
                terminal_ids: vec![],
                terminal_statuses: HashMap::new(),
                terminal_status_epochs: HashMap::new(),
                location: TaskLocation::MainWorkspace,
                split_tree: default_split_tree(),
                worktree,
                seen: true,
                agent_kinds: HashMap::new(),
                slot_terminals: HashMap::new(),
                notify_muted: true,
                effort: None,
                parent_task_id: Some(parent_id),
                status_pill: initial_pill,
                verify_status: initial_verify,
                worktree_changed_files: Vec::new(),
                conflict_files: None,
                agent_turn_done: HashMap::new(),
                last_completed_turn_id: HashMap::new(),
                agent_session_pins: HashMap::new(),
            },
        );
        // 插在父任务及该父任务所有已有子任务紧后方
        let insert_idx = inner
            .order
            .iter()
            .enumerate()
            .rfind(|(_, &tid)| {
                tid == parent_id
                    || inner.tasks.get(&tid).and_then(|t| t.parent_task_id) == Some(parent_id)
            })
            .map(|(idx, _)| idx + 1)
            .unwrap_or(inner.order.len());
        inner.order.insert(insert_idx, id);
        if inner.active_main.is_none() {
            inner.active_main = Some(id);
        }
        drop(inner);
        self.save_latest();
        Ok(id)
    }

    pub fn parent_of(&self, id: TaskId) -> Result<Option<TaskId>, TaskError> {
        let inner = self.lock()?;
        let t = inner.tasks.get(&id).ok_or(TaskError::NotFound(id))?;
        Ok(t.parent_task_id)
    }

    pub fn children_of(&self, parent_id: TaskId) -> Result<Vec<TaskId>, TaskError> {
        let inner = self.lock()?;
        Ok(inner
            .order
            .iter()
            .copied()
            .filter(|tid| inner.tasks.get(tid).and_then(|t| t.parent_task_id) == Some(parent_id))
            .collect())
    }

    /// 更新运行期侧栏状态胶囊(仅内存,不写 tasks.json;最多截断 40 个字符)。返回是否有实际变化。
    pub fn set_status_pill(&self, id: TaskId, pill: Option<String>) -> Result<bool, TaskError> {
        let normalized = pill
            .map(|s| s.trim().chars().take(40).collect::<String>())
            .filter(|s| !s.is_empty());
        let mut inner = self.lock()?;
        let t = inner.tasks.get_mut(&id).ok_or(TaskError::NotFound(id))?;
        if t.status_pill == normalized {
            return Ok(false);
        }
        t.status_pill = normalized;
        Ok(true)
    }

    /// 更新运行期验证门禁状态(`"pending"`/`"running"`/`"passed"`/`"failed"`,仅内存)。返回是否有实际变化。
    pub fn set_verify_status(
        &self,
        id: TaskId,
        verify_status: Option<String>,
    ) -> Result<bool, TaskError> {
        let mut inner = self.lock()?;
        let t = inner.tasks.get_mut(&id).ok_or(TaskError::NotFound(id))?;
        if t.verify_status == verify_status {
            return Ok(false);
        }
        t.verify_status = verify_status;
        Ok(true)
    }

    pub fn close(&self, id: TaskId) -> Result<Vec<TerminalId>, TaskError> {
        let mut inner = self.lock()?;
        let runtime = inner.tasks.remove(&id).ok_or(TaskError::NotFound(id))?;
        // 若被关闭的是父工头任务,将其名下仍存活的子任务自动提升为顶层任务并恢复通知(解除子任务默认静音)
        for rt in inner.tasks.values_mut() {
            if rt.parent_task_id == Some(id) {
                rt.parent_task_id = None;
                rt.notify_muted = false;
            }
        }
        inner.recompute_worktree_conflicts();
        inner.order.retain(|x| *x != id);
        if inner.active_main == Some(id) {
            inner.active_main = inner.order.first().copied();
        }
        if inner.focused_floating_task == Some(id) {
            inner.focused_floating_task = None;
        }
        let term_ids = runtime.terminal_ids.clone();
        drop(inner);
        // 清理该 task 残留的 slot 锁,避免 slot_locks 随 task 关闭无界增长
        // (对齐 unbind_terminal 用 retain 清理 slot_terminals 的同类模式)。
        match self.slot_locks.lock() {
            Ok(mut map) => map.retain(|(tid, _), _| *tid != id),
            Err(_) => tracing::warn!("slot_locks poisoned, skipping cleanup on close"),
        }
        self.save_latest();
        Ok(term_ids)
    }

    pub fn rename(&self, id: TaskId, name: String) -> Result<(), TaskError> {
        let mut inner = self.lock()?;
        let t = inner.tasks.get_mut(&id).ok_or(TaskError::NotFound(id))?;
        t.name = name;
        drop(inner);
        self.save_latest();
        Ok(())
    }

    /// 按 terminal 找所属 task 并设 effort(嗅探层从 PTY 工作动画抠到的 effort 等级)。
    /// 返回 Some(task_id) 表示真变化(供 emit tasks_changed); 仅内存, 不写盘(effort 是 live 态)。
    pub fn set_effort_for_terminal(
        &self,
        term_id: TerminalId,
        effort: Option<String>,
    ) -> Result<Option<TaskId>, TaskError> {
        let mut inner = self.lock()?;
        for (tid, t) in inner.tasks.iter_mut() {
            if t.terminal_ids.contains(&term_id) {
                if t.effort == effort {
                    return Ok(None);
                }
                t.effort = effort;
                return Ok(Some(*tid));
            }
        }
        Ok(None)
    }

    /// 切换该 task 的通知静音.
    pub fn set_notify_muted(&self, id: TaskId, muted: bool) -> Result<(), TaskError> {
        let mut inner = self.lock()?;
        let t = inner.tasks.get_mut(&id).ok_or(TaskError::NotFound(id))?;
        t.notify_muted = muted;
        drop(inner);
        self.save_latest();
        Ok(())
    }

    pub fn notify_muted_of(&self, id: TaskId) -> Result<bool, TaskError> {
        let inner = self.lock()?;
        Ok(inner
            .tasks
            .get(&id)
            .map(|t| t.notify_muted)
            .unwrap_or(false))
    }

    pub fn reorder(&self, new_order: Vec<TaskId>) -> Result<(), TaskError> {
        let mut inner = self.lock()?;
        // 去重 + 过滤无效 id:防止重复 ID 在列表中复制出幽灵重复项。
        let mut seen_ids = HashSet::new();
        let valid: Vec<TaskId> = new_order
            .into_iter()
            .filter(|id| inner.tasks.contains_key(id) && seen_ids.insert(*id))
            .collect();
        // reorder 只重排,不得丢弃任何已有 task:把 new_order 没覆盖到的合法 id
        // 按其在现有 order 中的相对顺序追加到末尾,保住 "order 是 tasks key 的排列"
        // 这个不变量。从 inner.order(而非 HashMap keys)派生以保证顺序确定。
        let missing: Vec<TaskId> = inner
            .order
            .iter()
            .copied()
            .filter(|id| inner.tasks.contains_key(id) && seen_ids.insert(*id))
            .collect();
        inner.order = [valid, missing].concat();
        drop(inner);
        self.save_latest();
        Ok(())
    }

    pub fn set_active_main(&self, id: TaskId) -> Result<(), TaskError> {
        let mut inner = self.lock()?;
        if !inner.tasks.contains_key(&id) {
            return Err(TaskError::NotFound(id));
        }
        let changed = inner.active_main != Some(id);
        inner.active_main = Some(id);
        // 用户聚焦此 task → mark seen,任何 Done 状态会消化为 Idle
        if let Some(t) = inner.tasks.get_mut(&id) {
            t.seen = true;
        }
        tracing::info!(
            task_id = id,
            changed,
            "set_active_main(切换当前任务 → 标已读)"
        );
        // active_main 变更才写盘(switch tab 频率高,小心写放大)
        if changed {
            drop(inner);
            self.save_latest();
        }
        Ok(())
    }

    /// 主窗口焦点变化。失焦 → 当前选中 task 不再算"正盯着",其完成显 Done(未看)、计入 Dock 角标;
    /// 重新聚焦 → 标 active_main 为已读(用户回来看了,否则再失焦又被算未看 Done)。
    /// 返回 Ok(true) 若焦点状态真的变了(调用方据此 emit 刷新圆点 + 角标);不写盘(UI 状态)。
    pub fn set_window_focused(&self, focused: bool) -> Result<bool, TaskError> {
        let mut inner = self.lock()?;
        if inner.window_focused == focused {
            return Ok(false);
        }
        inner.window_focused = focused;
        tracing::info!(
            focused,
            active_main = ?inner.active_main,
            "set_window_focused(主窗口焦点翻转)"
        );
        // 重新聚焦 → 当前在主窗显示的 active_main 标已读(与 set_active_main 同语义)。
        if focused {
            if let Some(active) = inner.active_main {
                if inner.is_task_actively_viewed(active) {
                    if let Some(t) = inner.tasks.get_mut(&active) {
                        t.seen = true;
                    }
                }
            }
        }
        Ok(true)
    }

    /// 浮窗焦点变化:传 `Some(task_id)` 表示 `floating-{task_id}` 获得焦点,标该 task 已读;
    /// 传 `None` 表示无浮窗聚焦。返回 Ok(true) 表示焦点态有变化。
    pub fn set_focused_floating_task(&self, id: Option<TaskId>) -> Result<bool, TaskError> {
        let mut inner = self.lock()?;
        if inner.focused_floating_task == id {
            return Ok(false);
        }
        inner.focused_floating_task = id;
        if let Some(task_id) = id {
            if let Some(t) = inner.tasks.get_mut(&task_id) {
                t.seen = true;
            }
        }
        Ok(true)
    }

    /// 某浮窗失焦或销毁时清理浮窗焦点(仅当当前聚焦的正是该 task 时才清,避免竞态误清另一个新聚焦的浮窗)。
    pub fn clear_focused_floating_task(&self, id: TaskId) -> Result<bool, TaskError> {
        let mut inner = self.lock()?;
        if inner.focused_floating_task != Some(id) {
            return Ok(false);
        }
        inner.focused_floating_task = None;
        Ok(true)
    }

    /// 判断 `term_id` 是否属于指定 `task_id`(供浮窗 IPC 权限边界校验)。
    pub fn task_owns_terminal(
        &self,
        task_id: TaskId,
        term_id: TerminalId,
    ) -> Result<bool, TaskError> {
        let inner = self.lock()?;
        Ok(inner
            .tasks
            .get(&task_id)
            .is_some_and(|t| t.terminal_ids.contains(&term_id)))
    }

    /// 反查拥有 `term_id` 的任务 ID(不存在或已解绑返回 `Ok(None)`)。
    pub fn task_for_terminal(&self, term_id: TerminalId) -> Result<Option<TaskId>, TaskError> {
        let inner = self.lock()?;
        Ok(inner
            .tasks
            .iter()
            .find_map(|(&id, t)| t.terminal_ids.contains(&term_id).then_some(id)))
    }

    pub fn active_main(&self) -> Option<TaskId> {
        self.lock().ok().and_then(|i| i.active_main)
    }

    // ---- terminal 关联(spawn / close 时由上层调)----
    pub fn attach_terminal(&self, task_id: TaskId, term_id: TerminalId) -> Result<(), TaskError> {
        let mut inner = self.lock()?;
        let t = inner
            .tasks
            .get_mut(&task_id)
            .ok_or(TaskError::NotFound(task_id))?;
        if !t.terminal_ids.contains(&term_id) {
            t.terminal_ids.push(term_id);
        }
        t.terminal_statuses.insert(term_id, TaskStatus::Idle);
        Ok(())
    }

    /// 关键:在 (task, slot) 上幂等 spawn。
    /// 已有 terminal → 返回 (existing_id, false /* not_new */);
    /// 没有 → 返回 None,由上层 spawn 后调 bind_slot 回填。
    pub fn terminal_for_slot(
        &self,
        task_id: TaskId,
        slot_id: u32,
    ) -> Result<Option<TerminalId>, TaskError> {
        let inner = self.lock()?;
        Ok(inner
            .tasks
            .get(&task_id)
            .and_then(|t| t.slot_terminals.get(&slot_id).copied()))
    }

    pub fn bind_slot(
        &self,
        task_id: TaskId,
        slot_id: u32,
        term_id: TerminalId,
    ) -> Result<(), TaskError> {
        let mut inner = self.lock()?;
        let t = inner
            .tasks
            .get_mut(&task_id)
            .ok_or(TaskError::NotFound(task_id))?;
        // 拒绝绑定未挂在本 task(或已极速退出被 reap)的 terminal_id,防 slot 指向死 PTY。
        if !t.terminal_ids.contains(&term_id) {
            return Err(TaskError::TerminalNotAttached(task_id, term_id));
        }
        t.slot_terminals.insert(slot_id, term_id);
        Ok(())
    }

    /// terminal 真死(closePty)时调,清掉所有 task 里指向它的 slot 绑定
    pub fn unbind_terminal(&self, term_id: TerminalId) -> Result<(), TaskError> {
        let mut inner = self.lock()?;
        for t in inner.tasks.values_mut() {
            t.slot_terminals.retain(|_, v| *v != term_id);
        }
        Ok(())
    }

    pub fn detach_terminal(&self, term_id: TerminalId) -> Result<Option<TaskId>, TaskError> {
        let mut inner = self.lock()?;
        let mut owner = None;
        for (tid, t) in inner.tasks.iter_mut() {
            if t.terminal_ids.contains(&term_id) {
                t.terminal_ids.retain(|x| *x != term_id);
                t.terminal_statuses.remove(&term_id);
                t.terminal_status_epochs.remove(&term_id);
                // per-terminal agent 状态随终端一起清理,防关闭后残留误判聚合。
                t.agent_turn_done.remove(&term_id);
                t.agent_kinds.remove(&term_id);
                t.last_completed_turn_id.remove(&term_id);
                t.agent_session_pins.remove(&term_id);
                owner = Some(*tid);
                break;
            }
        }
        Ok(owner)
    }

    /// 更新终端状态(不带 epoch 门控,保留给现有调用方与单测)。
    pub fn update_terminal_status(
        &self,
        term_id: TerminalId,
        status: TaskStatus,
        by_osc: bool,
    ) -> Result<Option<(TaskId, TaskStatus, TaskStatus)>, TaskError> {
        self.update_terminal_status_inner(term_id, status, by_osc, None)
    }

    /// 带单调 epoch 校验的终端状态更新:若已有 `last_epoch >= epoch` 则直接丢弃旧事件,
    /// 从根本上消除 PTY 读线程与 200ms tick 线程之间的乱序回写竞态。
    pub fn update_terminal_status_with_epoch(
        &self,
        term_id: TerminalId,
        status: TaskStatus,
        by_osc: bool,
        epoch: u64,
    ) -> Result<Option<(TaskId, TaskStatus, TaskStatus)>, TaskError> {
        self.update_terminal_status_inner(term_id, status, by_osc, Some(epoch))
    }

    fn update_terminal_status_inner(
        &self,
        term_id: TerminalId,
        status: TaskStatus,
        by_osc: bool,
        epoch: Option<u64>,
    ) -> Result<Option<(TaskId, TaskStatus, TaskStatus)>, TaskError> {
        let mut inner = self.lock()?;
        let owner_id = inner
            .tasks
            .iter()
            .find_map(|(tid, t)| t.terminal_ids.contains(&term_id).then_some(*tid));
        let Some(tid) = owner_id else {
            return Ok(None);
        };
        let is_viewing = inner.is_task_actively_viewed(tid);
        let t = inner.tasks.get_mut(&tid).expect("owner_id exists");
        if let Some(ep) = epoch {
            if let Some(&last) = t.terminal_status_epochs.get(&term_id) {
                if ep <= last {
                    return Ok(None);
                }
            }
            t.terminal_status_epochs.insert(term_id, ep);
        }
        let prev_agg = t.aggregated_status(is_viewing);
        let prev = t.terminal_statuses.insert(term_id, status);
        // 新一轮真授权黄灯(prev != WaitingInput → WaitingInput)到达时,解除上一轮残留的
        // agent_turn_done=Some(true) 遮蔽(例如用户刚提交新一轮、或后台子任务自动唤醒 agent
        // 触发权限弹窗,而 transcript 尚未翻回 false)。已有 WaitingInput 后再收到
        // set_agent_turn_done(true) 仍正常压过旧黄灯。
        if status == TaskStatus::WaitingInput
            && prev != Some(TaskStatus::WaitingInput)
            && t.agent_turn_done.get(&term_id) == Some(&true)
        {
            t.agent_turn_done.remove(&term_id);
        }
        // seen 维护:
        //   - 任何终端转为 Running/WaitingInput → seen=true
        //   - 任何终端从 Running 转 Idle 且 (1) 未被用户正在查看, (2) by_osc=true → seen=false
        //   普通 shell 命令的 idle_timeout 升上来的 Idle 不算"真完成", 不打 Done 红点.
        match status {
            TaskStatus::Running | TaskStatus::WaitingInput => {
                // 轮已结束(transcript Some(true))时,终端后续的 Running/WaitingInput 是
                // agent 后台噪音(claude 收尾输出 / caffeinate keep-alive / MCP / codex 状态栏
                // 刷新),不是新一轮 —— 不能标已读,否则刚答完的未读 Done 会被冲成 Idle。
                if t.agent_turn_done.get(&term_id) != Some(&true) {
                    t.seen = true;
                }
            }
            TaskStatus::Idle => {
                if by_osc && prev == Some(TaskStatus::Running) && !is_viewing {
                    t.seen = false;
                }
            }
            TaskStatus::Stalled => {
                // Stalled 不影响 seen — 用户应该被通知,但不应该让 task 升 Done.
            }
            TaskStatus::Done => {
                // 终端层不主动报 Done;ignore
            }
        }
        let new_agg = t.aggregated_status(is_viewing);
        Ok(if prev_agg != new_agg {
            Some((tid, prev_agg, new_agg))
        } else {
            None
        })
    }

    /// 获取 task 的当前聚合状态(供通知 throttle 判断)
    pub fn aggregated_status_of(&self, id: TaskId) -> Result<Option<TaskStatus>, TaskError> {
        let inner = self.lock()?;
        let is_viewing = inner.is_task_actively_viewed(id);
        Ok(inner
            .tasks
            .get(&id)
            .map(|t| t.aggregated_status(is_viewing)))
    }

    /// 未看完成数 —— 聚合状态为 Done(完成但用户未看)的任务个数。
    /// Dock 角标用它显示"待看"数;用户切到某 Done 任务 → set_active_main 翻 seen=true →
    /// 该任务转回 Idle → 计数自然减一。锁失败按 0 处理(失败开放,不误报角标)。
    pub fn unseen_done_count(&self) -> usize {
        match self.lock() {
            Ok(inner) => inner
                .tasks
                .iter()
                .filter(|(id, t)| {
                    matches!(
                        t.aggregated_status(inner.is_task_actively_viewed(**id)),
                        TaskStatus::Done
                    )
                })
                .count(),
            Err(_) => 0,
        }
    }

    /// hook 收到"agent 完成 turn"信号时调用. 把 seen 翻为 false —
    /// 当所有 terminal 自然回落到 Idle 时, aggregated_status 会变成 Done.
    /// 返回 Ok(true) = seen 状态真切换了 (调用方可 emit tasks_changed).
    /// 不主动改 terminal_statuses, 让 status detector 按字节流自然推进.
    pub fn mark_agent_completed(&self, id: TaskId) -> Result<bool, TaskError> {
        let mut inner = self.lock()?;
        let is_viewing = inner.is_task_actively_viewed(id);
        let t = inner.tasks.get_mut(&id).ok_or(TaskError::NotFound(id))?;
        if is_viewing || !t.seen {
            return Ok(false); // 用户正盯着当前聚焦任务,或已经是 unseen 状态,不翻 seen
        }
        t.seen = false;
        Ok(true)
    }

    /// 用户或桥接向终端提交新一轮输入(回车)时调用:清除上一轮残留的 `agent_turn_done=Some(true)`
    /// (保留 `last_completed_turn_id` 供去重),避免新一轮尚未写盘前的 `WaitingInput` 被上一轮
    /// 完成态遮蔽;不插入 `false`,避免空回车把空闲任务锁死在 Running。
    pub fn mark_terminal_turn_started(
        &self,
        term_id: TerminalId,
    ) -> Result<Option<(TaskId, TaskStatus, TaskStatus)>, TaskError> {
        let mut inner = self.lock()?;
        let owner_id = inner
            .tasks
            .iter()
            .find_map(|(tid, t)| t.terminal_ids.contains(&term_id).then_some(*tid));
        let Some(tid) = owner_id else {
            return Ok(None);
        };
        let is_viewing = inner.is_task_actively_viewed(tid);
        let t = inner.tasks.get_mut(&tid).expect("owner_id exists");
        if t.agent_turn_done.get(&term_id) != Some(&true) {
            return Ok(None);
        }
        let prev_agg = t.aggregated_status(is_viewing);
        t.agent_turn_done.remove(&term_id);
        let new_agg = t.aggregated_status(is_viewing);
        Ok(if prev_agg != new_agg {
            Some((tid, prev_agg, new_agg))
        } else {
            None
        })
    }

    /// 设 agent transcript 轮状态(working/done)。返回 `(changed, just_completed)`:
    /// - `changed`:`agent_turn_done` 值是否真的变了 —— 调用方据此决定是否 emit + 刷新角标;
    /// - `just_completed`:是否"刚答完一轮" —— 供通知 + 标未看。
    ///
    /// `turn_id`:本轮的稳定标识(claude = 末条 assistant 的 uuid)。**完成判定优先用它去重**:
    /// `done==true` 且 turn_id 与上次"已判完成"的不同 = 新一轮答完 → 即使 3s 轮询没采到中间
    /// working 那一拍(快轮、纯文本秒回,`agent_turn_done` 仍停在 `Some(true)`)也能判出;同
    /// turn_id 反复读到则不重复。若终端已被 `mark_terminal_turn_started` 或新一轮 `WaitingInput`
    /// 清掉 `Some(true)`,紧随其后 3s 轮询若仍读到已消费过的旧 `turn_id`,直接忽略以免重新遮蔽新一轮状态。
    pub fn set_agent_turn_done(
        &self,
        id: TaskId,
        term_id: TerminalId,
        done: bool,
        turn_id: Option<&str>,
    ) -> Result<(bool, bool), TaskError> {
        let mut inner = self.lock()?;
        let is_viewing = inner.is_task_actively_viewed(id);
        let t = inner.tasks.get_mut(&id).ok_or(TaskError::NotFound(id))?;
        // 终端已 detach/关闭时不回插,防止幽灵 term_id 永久把任务锁死在 Running。
        if !t.terminal_ids.contains(&term_id) {
            return Ok((false, false));
        }
        let was = t.agent_turn_done.get(&term_id).copied();
        // 新一轮已启动/进入 WaitingInput(was != Some(true))后,若轮询仍读到上一轮已消费的旧 turn_id,
        // 严禁把陈旧的 done=true 回填回去把本轮 WaitingInput 盖掉。
        if done
            && was != Some(true)
            && turn_id.is_some()
            && t.last_completed_turn_id.get(&term_id).map(String::as_str) == turn_id
        {
            return Ok((false, false));
        }
        let changed = was != Some(done);
        let just_completed = done
            && match turn_id {
                // 有 turn id:新 id = 新完成(对快轮鲁棒,不依赖采到 working 那一拍)。
                Some(tid) => {
                    t.last_completed_turn_id.get(&term_id).map(String::as_str) != Some(tid)
                }
                // 无 turn id:退回布尔跃迁(该终端上一态非"已答完"才算刚完成)。
                None => was != Some(true),
            };
        t.agent_turn_done.insert(term_id, done);
        if just_completed {
            if !is_viewing {
                t.seen = false;
            }
            if let Some(tid) = turn_id {
                t.last_completed_turn_id.insert(term_id, tid.to_string());
            }
        }
        Ok((changed, just_completed))
    }

    /// 读某终端完成检测**绑定的会话 id**(per-terminal)。缺键=尚未绑定。
    pub fn agent_session_pin(
        &self,
        id: TaskId,
        term_id: TerminalId,
    ) -> Result<Option<String>, TaskError> {
        let inner = self.lock()?;
        Ok(inner
            .tasks
            .get(&id)
            .and_then(|t| t.agent_session_pins.get(&term_id).cloned()))
    }

    /// 绑定某终端的完成检测会话 id(per-terminal)。仅在本终端确有产出、当前会话即本终端所写时
    /// 由上层调用。返回 true 表示绑定值变了。
    pub fn set_agent_session_pin(
        &self,
        id: TaskId,
        term_id: TerminalId,
        session_id: &str,
    ) -> Result<bool, TaskError> {
        let mut inner = self.lock()?;
        let t = inner.tasks.get_mut(&id).ok_or(TaskError::NotFound(id))?;
        if !t.terminal_ids.contains(&term_id) {
            return Ok(false);
        }
        let changed = t.agent_session_pins.get(&term_id).map(String::as_str) != Some(session_id);
        if changed {
            t.agent_session_pins.insert(term_id, session_id.to_string());
        }
        Ok(changed)
    }

    pub fn name_of(&self, id: TaskId) -> Result<Option<String>, TaskError> {
        let inner = self.lock()?;
        Ok(inner.tasks.get(&id).map(|t| t.name.clone()))
    }

    /// task 是否有任一 agent(用于 is_agent 判断 / 通知 body)。多 agent 时按 terminal_ids 顺序取首个。
    /// 某终端自己的 agent kind(per-terminal)。完成通知归属必须用它而非 task 级
    /// `agent_kind_of`:分屏任务里普通 shell pane 跑完命令(OSC D)不该被通报成
    /// "claude 完成"。None = 该终端不是 agent。
    pub fn agent_kind_of_terminal(
        &self,
        id: TaskId,
        term_id: TerminalId,
    ) -> Result<Option<String>, TaskError> {
        let inner = self.lock()?;
        Ok(inner
            .tasks
            .get(&id)
            .and_then(|t| t.agent_kinds.get(&term_id).cloned()))
    }

    pub fn agent_kind_of(&self, id: TaskId) -> Result<Option<String>, TaskError> {
        let inner = self.lock()?;
        Ok(inner.tasks.get(&id).and_then(|t| {
            t.terminal_ids
                .iter()
                .find_map(|tid| t.agent_kinds.get(tid))
                .cloned()
        }))
    }

    /// 写入某终端的 agent 识别结果(**per-terminal**)。返回 true 表示有变化(供 caller 决定是否 emit)。
    pub fn set_agent_kind(
        &self,
        id: TaskId,
        term_id: TerminalId,
        kind: Option<String>,
    ) -> Result<bool, TaskError> {
        let mut inner = self.lock()?;
        let t = inner.tasks.get_mut(&id).ok_or(TaskError::NotFound(id))?;
        if !t.terminal_ids.contains(&term_id) {
            return Ok(false);
        }
        let changed = t.agent_kinds.get(&term_id).cloned() != kind;
        if changed {
            match kind {
                Some(k) => {
                    t.agent_kinds.insert(term_id, k);
                }
                None => {
                    t.agent_kinds.remove(&term_id);
                    // Agent 已退出回裸 Shell:同步清除 transcript 轮态,防止半途崩溃的 false 永久锁死 Running。
                    t.agent_turn_done.remove(&term_id);
                }
            }
        }
        Ok(changed)
    }

    /// 列出所有 task 的 (task_id, terminal_ids) 供后台轮询批量识别 agent
    pub fn task_terminal_ids(&self) -> Result<Vec<(TaskId, Vec<TerminalId>)>, TaskError> {
        let inner = self.lock()?;
        Ok(inner
            .tasks
            .iter()
            .map(|(id, t)| (*id, t.terminal_ids.clone()))
            .collect())
    }

    pub fn set_location(&self, id: TaskId, loc: TaskLocation) -> Result<(), TaskError> {
        let mut inner = self.lock()?;
        if !matches!(loc, TaskLocation::Floating(_)) && inner.focused_floating_task == Some(id) {
            inner.focused_floating_task = None;
        }
        let t = inner.tasks.get_mut(&id).ok_or(TaskError::NotFound(id))?;
        t.location = loc;
        Ok(())
    }

    /// 写回任务的分屏布局,持久化 tasks.json,并清理已删除 slot 的残留 slot_locks。
    pub fn set_split_tree(&self, id: TaskId, tree: SplitNode) -> Result<(), TaskError> {
        let mut live_slots = HashSet::new();
        collect_split_slot_ids(&tree, &mut live_slots);
        let mut inner = self.lock()?;
        let t = inner.tasks.get_mut(&id).ok_or(TaskError::NotFound(id))?;
        t.split_tree = tree;
        drop(inner);
        match self.slot_locks.lock() {
            Ok(mut map) => map.retain(|(tid, sid), _| *tid != id || live_slots.contains(sid)),
            Err(_) => tracing::warn!("slot_locks poisoned, skipping cleanup on set_split_tree"),
        }
        self.save_latest();
        Ok(())
    }

    /// 刷新 worktree 状态字段(head / dirty / ahead / behind / status_updated_at)
    #[allow(clippy::too_many_arguments)]
    pub fn update_worktree_status(
        &self,
        id: TaskId,
        head: String,
        branch: Option<String>,
        is_dirty: bool,
        ahead: u32,
        behind: u32,
        updated_at_ms: u64,
    ) -> Result<(), TaskError> {
        let mut inner = self.lock()?;
        let t = inner.tasks.get_mut(&id).ok_or(TaskError::NotFound(id))?;
        if let Some(w) = t.worktree.as_mut() {
            w.head = head;
            w.branch = branch;
            w.is_dirty = is_dirty;
            w.ahead = ahead;
            w.behind = behind;
            w.status_updated_at = updated_at_ms;
        }
        Ok(())
    }

    /// 刷新 worktree 状态与变更文件列表,并重算同仓库跨 Worktree 重叠修改预警(Conflict Radar)。
    /// 返回 `Ok(true)` 表示元数据或任一任务的 `conflict_files` 发生了实际变化(调用方据此 emit)。
    #[allow(clippy::too_many_arguments)]
    pub fn update_worktree_status_with_files(
        &self,
        id: TaskId,
        head: String,
        branch: Option<String>,
        is_dirty: bool,
        ahead: u32,
        behind: u32,
        changed_files: Vec<String>,
        updated_at_ms: u64,
    ) -> Result<bool, TaskError> {
        let mut inner = self.lock()?;
        let t = inner.tasks.get_mut(&id).ok_or(TaskError::NotFound(id))?;
        let mut meta_changed = false;
        if let Some(w) = t.worktree.as_mut() {
            if w.head != head
                || w.branch != branch
                || w.is_dirty != is_dirty
                || w.ahead != ahead
                || w.behind != behind
            {
                w.head = head;
                w.branch = branch;
                w.is_dirty = is_dirty;
                w.ahead = ahead;
                w.behind = behind;
                meta_changed = true;
            }
            w.status_updated_at = updated_at_ms;
        }
        let files_changed = t.worktree_changed_files != changed_files;
        if files_changed {
            t.worktree_changed_files = changed_files;
        }
        let conflicts_changed = if files_changed {
            inner.recompute_worktree_conflicts()
        } else {
            false
        };
        Ok(meta_changed || conflicts_changed)
    }

    /// 返回所有挂了 worktree 的 task(供后台轮询)
    pub fn worktree_tasks(&self) -> Result<Vec<(TaskId, WorktreeRef)>, TaskError> {
        let inner = self.lock()?;
        Ok(inner
            .tasks
            .iter()
            .filter_map(|(id, t)| t.worktree.clone().map(|w| (*id, w)))
            .collect())
    }

    pub fn worktree_of(&self, id: TaskId) -> Result<Option<WorktreeRef>, TaskError> {
        let inner = self.lock()?;
        Ok(inner.tasks.get(&id).and_then(|t| t.worktree.clone()))
    }

    pub fn task_dto(&self, id: TaskId) -> Result<Option<TaskDto>, TaskError> {
        let inner = self.lock()?;
        Ok(inner.tasks.get(&id).map(|t| inner.runtime_to_dto(id, t)))
    }

    pub fn cwd(&self, id: TaskId) -> Result<Option<String>, TaskError> {
        let inner = self.lock()?;
        Ok(inner.tasks.get(&id).and_then(|t| t.cwd.clone()))
    }
}

impl Inner {
    fn is_task_actively_viewed(&self, id: TaskId) -> bool {
        if self.focused_floating_task == Some(id) {
            return true;
        }
        self.active_main == Some(id)
            && self.window_focused
            && !matches!(
                self.tasks.get(&id).map(|t| &t.location),
                Some(TaskLocation::Floating(_))
            )
    }

    fn empty() -> Self {
        Self {
            next_id: 0,
            tasks: HashMap::new(),
            order: vec![],
            active_main: None,
            window_focused: true,
            focused_floating_task: None,
        }
    }
    fn from_file(f: TasksFile) -> Self {
        let mut tasks = HashMap::new();
        for snap in f.tasks.iter() {
            tasks.insert(
                snap.id,
                TaskRuntime {
                    name: snap.name.clone(),
                    cwd: snap.cwd.clone(),
                    terminal_ids: vec![], // 终端不自动 rerun
                    terminal_statuses: HashMap::new(),
                    terminal_status_epochs: HashMap::new(),
                    location: TaskLocation::MainWorkspace,
                    split_tree: snap.split_tree.clone(),
                    worktree: snap.worktree.clone(),
                    seen: true,
                    agent_kinds: HashMap::new(),
                    slot_terminals: HashMap::new(),
                    notify_muted: snap.notify_muted,
                    effort: None,
                    parent_task_id: snap.parent_task_id,
                    status_pill: None,
                    verify_status: None,
                    worktree_changed_files: Vec::new(),
                    conflict_files: None,
                    agent_turn_done: HashMap::new(),
                    last_completed_turn_id: HashMap::new(),
                    agent_session_pins: HashMap::new(),
                },
            );
        }
        // 若某子任务的父任务已被删除、指向自身、或父任务自身也是子任务(强制 max_depth=1),自动提升回顶层任务
        let top_level_parents: HashSet<TaskId> = tasks
            .iter()
            .filter_map(|(&id, rt)| rt.parent_task_id.is_none().then_some(id))
            .collect();
        for (&id, rt) in tasks.iter_mut() {
            if let Some(pid) = rt.parent_task_id {
                if pid == id || !top_level_parents.contains(&pid) {
                    rt.parent_task_id = None;
                    rt.notify_muted = false;
                }
            }
        }
        // 清洗 order:过滤无效 id、去重,并把 f.tasks 中漏在 f.order 外的任务补到末尾。
        let mut seen_ids = HashSet::new();
        let mut order: Vec<TaskId> = f
            .order
            .into_iter()
            .filter(|id| tasks.contains_key(id) && seen_ids.insert(*id))
            .collect();
        for snap in &f.tasks {
            if seen_ids.insert(snap.id) {
                order.push(snap.id);
            }
        }
        // 优先恢复上次 active_main;不存在或已被删的 fallback 到 order 首
        let active_main = f
            .active_main
            .filter(|id| tasks.contains_key(id))
            .or_else(|| order.first().copied());
        Self {
            next_id: f.next_task_id.max(
                f.tasks
                    .iter()
                    .map(|t| t.id.saturating_add(1))
                    .max()
                    .unwrap_or(0),
            ),
            tasks,
            order,
            active_main,
            window_focused: true,
            focused_floating_task: None,
        }
    }
    fn snapshot(&self) -> TasksFile {
        let tasks: Vec<TaskSnapshot> = self
            .order
            .iter()
            .filter_map(|id| {
                self.tasks.get(id).map(|t| TaskSnapshot {
                    id: *id,
                    name: t.name.clone(),
                    cwd: t.cwd.clone(),
                    last_terminal_ids: t.terminal_ids.clone(),
                    split_tree: t.split_tree.clone(),
                    worktree: t.worktree.clone(),
                    notify_muted: t.notify_muted,
                    parent_task_id: t.parent_task_id,
                })
            })
            .collect();
        TasksFile {
            schema_version: 1,
            next_task_id: self.next_id,
            tasks,
            order: self.order.clone(),
            active_main: self.active_main,
        }
    }
    fn list_dto(&self) -> Vec<TaskDto> {
        self.order
            .iter()
            .filter_map(|id| self.tasks.get(id).map(|t| self.runtime_to_dto(*id, t)))
            .collect()
    }
    fn runtime_to_dto(&self, id: TaskId, t: &TaskRuntime) -> TaskDto {
        let is_active = self.is_task_actively_viewed(id);
        let status = t.aggregated_status(is_active);
        // 诊断:圆点状态的完整判定依据 —— RUST_LOG=vibeterm=debug 可见。
        // turn_done(transcript 轮)/seen(已看)/is_active(当前选中 且 窗口聚焦)/window_focused 共同决定。
        tracing::debug!(
            task_id = id,
            ?status,
            turn_done = ?t.agent_turn_done,
            seen = t.seen,
            is_active,
            window_focused = self.window_focused,
            focused_floating_task = ?self.focused_floating_task,
            active_main = ?self.active_main,
            "圆点状态判定"
        );
        TaskDto {
            id,
            name: t.name.clone(),
            cwd: t.cwd.clone(),
            status,
            terminal_ids: t.terminal_ids.clone(),
            location: t.location.clone(),
            split_tree: t.split_tree.clone(),
            worktree: t.worktree.clone(),
            agent_kind: t
                .terminal_ids
                .iter()
                .find_map(|tid| t.agent_kinds.get(tid))
                .cloned(),
            // last_output 由 src-tauri 在 emit 前注入(需要 TerminalRegistry,核心层不持有)
            last_output: None,
            notify_muted: t.notify_muted,
            effort: t.effort.clone(),
            parent_task_id: t.parent_task_id,
            status_pill: t.status_pill.clone(),
            verify_status: t.verify_status.clone(),
            conflict_files: t.conflict_files.clone(),
            // worker_phase 由 src-tauri 在 emit/list 前根据 FleetState 实时注入
            worker_phase: None,
        }
    }

    /// 跨 Worktree 同文件并发修改雷达(纯内存 O(K),0 子进程开销):
    /// 在同一 `repo_path` 下的多个活跃 Worktree 间统计重叠修改的文件,每个受影响任务最多保留前 5 条。
    fn recompute_worktree_conflicts(&mut self) -> bool {
        fn norm_repo_key(p: &str) -> String {
            let mut s = p.trim().replace('\\', "/");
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
        fn norm_file_key(p: &str) -> String {
            let s = p.trim().replace('\\', "/");
            #[cfg(windows)]
            {
                s.to_lowercase()
            }
            #[cfg(not(windows))]
            {
                s
            }
        }

        let mut counts_by_repo: HashMap<String, HashMap<String, usize>> = HashMap::new();
        for t in self.tasks.values() {
            let Some(ref w) = t.worktree else { continue };
            if w.repo_path.is_empty() || t.worktree_changed_files.is_empty() {
                continue;
            }
            let repo_map = counts_by_repo
                .entry(norm_repo_key(&w.repo_path))
                .or_default();
            let mut seen_in_task = HashSet::new();
            for file in &t.worktree_changed_files {
                let fk = norm_file_key(file);
                if !fk.is_empty() && seen_in_task.insert(fk.clone()) {
                    *repo_map.entry(fk).or_insert(0) += 1;
                }
            }
        }

        let mut any_changed = false;
        for t in self.tasks.values_mut() {
            let next_conflicts = t.worktree.as_ref().and_then(|w| {
                let repo_key = norm_repo_key(&w.repo_path);
                let repo_map = counts_by_repo.get(&repo_key)?;
                let mut overlapping: Vec<String> = t
                    .worktree_changed_files
                    .iter()
                    .filter(|f| repo_map.get(&norm_file_key(f)).copied().unwrap_or(0) >= 2)
                    .take(5)
                    .map(|f| f.replace('\\', "/"))
                    .collect();
                overlapping.sort();
                overlapping.dedup();
                (!overlapping.is_empty()).then_some(overlapping)
            });
            if t.conflict_files != next_conflicts {
                t.conflict_files = next_conflicts;
                any_changed = true;
            }
        }
        any_changed
    }
}

#[cfg(test)]
mod fleet_tree_and_conflict_tests {
    use super::*;

    fn dummy_wt(repo: &str, wt: &str, branch: &str) -> WorktreeRef {
        WorktreeRef {
            repo_path: repo.into(),
            worktree_path: wt.into(),
            branch: Some(branch.into()),
            head: "abc".into(),
            is_dirty: true,
            ahead: 0,
            behind: 0,
            status_updated_at: 0,
        }
    }

    #[test]
    fn child_creation_enforces_max_depth_1_and_conflict_radar_tracks_overlaps() {
        let reg = TaskRegistry {
            inner: Mutex::new(Inner::empty()),
            save_lock: Mutex::new(()),
            slot_locks: Mutex::new(HashMap::new()),
            read_only: true,
        };
        let p1 = reg
            .create("Foreman A".into(), Some("/repoA".into()), None)
            .unwrap();
        let p2 = reg
            .create("Foreman B".into(), Some("/repoB".into()), None)
            .unwrap();

        let c1 = reg
            .create_child(
                p1,
                "Worker 1".into(),
                None,
                Some(dummy_wt("/repoA", "/wt/a1", "vt/a1")),
                Some("running".into()),
                Some("pending".into()),
            )
            .unwrap();
        let c2 = reg
            .create_child(
                p1,
                "Worker 2".into(),
                None,
                Some(dummy_wt("/repoA", "/wt/a2", "vt/a2")),
                Some("running".into()),
                None,
            )
            .unwrap();
        let other_repo_c = reg
            .create_child(
                p2,
                "Worker B1".into(),
                None,
                Some(dummy_wt("/repoB", "/wt/b1", "vt/b1")),
                None,
                None,
            )
            .unwrap();

        // 子任务插在父工头 p1 紧后方、p2 之前
        let listed_ids: Vec<TaskId> = reg.list().unwrap().into_iter().map(|d| d.id).collect();
        assert_eq!(listed_ids, vec![p1, c1, c2, p2, other_repo_c]);
        // max_depth = 1:拒绝以子任务 c1 作为父节点再建孙任务
        assert!(reg
            .create_child(c1, "Grandchild".into(), None, None, None, None)
            .is_err());

        // 同仓库 c1 与 c2 同时改动 src/auth.rs -> 双双触发 conflict_files,异仓库 other_repo_c 不触发
        reg.update_worktree_status_with_files(
            c1,
            "abc".into(),
            Some("vt/a1".into()),
            true,
            0,
            0,
            vec!["src/auth.rs".into(), "src/only1.rs".into()],
            1,
        )
        .unwrap();
        reg.update_worktree_status_with_files(
            c2,
            "abc".into(),
            Some("vt/a2".into()),
            true,
            0,
            0,
            vec!["src/auth.rs".into()],
            1,
        )
        .unwrap();
        reg.update_worktree_status_with_files(
            other_repo_c,
            "abc".into(),
            Some("vt/b1".into()),
            true,
            0,
            0,
            vec!["src/auth.rs".into()],
            1,
        )
        .unwrap();

        assert_eq!(
            reg.task_dto(c1).unwrap().unwrap().conflict_files,
            Some(vec!["src/auth.rs".into()])
        );
        assert_eq!(
            reg.task_dto(c2).unwrap().unwrap().conflict_files,
            Some(vec!["src/auth.rs".into()])
        );
        assert_eq!(
            reg.task_dto(other_repo_c).unwrap().unwrap().conflict_files,
            None
        );

        // 关闭 c2 后,c1 的冲突预警立即自动解除;关闭父工头 p1 后,c1 自动提升为顶层任务
        reg.close(c2).unwrap();
        assert_eq!(reg.task_dto(c1).unwrap().unwrap().conflict_files, None);
        reg.close(p1).unwrap();
        assert_eq!(reg.parent_of(c1).unwrap(), None);
    }

    #[test]
    fn turn2_waiting_input_and_background_wakeup_not_masked_by_stale_turn_done() {
        let reg = TaskRegistry {
            inner: Mutex::new(Inner::empty()),
            save_lock: Mutex::new(()),
            slot_locks: Mutex::new(HashMap::new()),
            read_only: true,
        };
        let task = reg.create("Agent Task".into(), None, None).unwrap();
        let other = reg.create("Other".into(), None, None).unwrap();
        reg.set_active_main(other).unwrap();
        let term: TerminalId = 10;
        reg.attach_terminal(task, term).unwrap();

        // Turn 1 完成
        let (changed, just) = reg
            .set_agent_turn_done(task, term, true, Some("turn-1"))
            .unwrap();
        assert!(changed && just);
        assert_eq!(
            reg.aggregated_status_of(task).unwrap(),
            Some(TaskStatus::Done)
        );

        // 1) 用户提交 Turn 2 (回车) -> 清除旧 agent_turn_done=true
        let _ = reg.mark_terminal_turn_started(term).unwrap();
        // Turn 2 触发授权弹窗 -> 立即显示 WaitingInput
        let _ = reg
            .update_terminal_status(term, TaskStatus::WaitingInput, false)
            .unwrap();
        assert_eq!(
            reg.aggregated_status_of(task).unwrap(),
            Some(TaskStatus::WaitingInput)
        );
        // 3s 轮询仍读到 Turn 1 陈旧 turn-1 -> 必须忽略,不得把 WaitingInput 遮回 Idle/Done
        let (changed, just) = reg
            .set_agent_turn_done(task, term, true, Some("turn-1"))
            .unwrap();
        assert!(!changed && !just);
        assert_eq!(
            reg.aggregated_status_of(task).unwrap(),
            Some(TaskStatus::WaitingInput)
        );

        // Turn 2 真正完成后(新 turn-2)正常转 Done
        let _ = reg
            .update_terminal_status(term, TaskStatus::Idle, false)
            .unwrap();
        let (changed, just) = reg
            .set_agent_turn_done(task, term, true, Some("turn-2"))
            .unwrap();
        assert!(changed && just);
        assert_eq!(
            reg.aggregated_status_of(task).unwrap(),
            Some(TaskStatus::Done)
        );

        // 2) 后台子任务无回车自动唤醒 agent 并弹出新授权框 -> 新 WaitingInput 跃迁立即解除旧遮蔽
        let _ = reg
            .update_terminal_status(term, TaskStatus::WaitingInput, false)
            .unwrap();
        assert_eq!(
            reg.aggregated_status_of(task).unwrap(),
            Some(TaskStatus::WaitingInput)
        );
        // 陈旧 turn-2 轮询不得覆盖
        let (changed, just) = reg
            .set_agent_turn_done(task, term, true, Some("turn-2"))
            .unwrap();
        assert!(!changed && !just);
        assert_eq!(
            reg.aggregated_status_of(task).unwrap(),
            Some(TaskStatus::WaitingInput)
        );
    }
}
