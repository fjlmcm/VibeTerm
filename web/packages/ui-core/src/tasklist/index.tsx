// 任务列表(支持顶层工头 ▾ → 子 Worker 二级折叠树、待介入/已完成过滤栏、跨 Worktree 冲突雷达与一键清理)
//
//   - 单击激活
//   - 双击重命名
//   - 右键菜单(关闭 / 浮窗中打开 / 通知静音 / 清理已完成子任务)
//   - 状态点(idle / running / waiting_input / done / stalled,呼吸动画)
//   - 父子折叠汇总胶囊(子任务黄灯自动上浮预警) + verify_status / status_pill / conflict_files 徽章
//   - 拖拽排序(拖动父工头时整组子任务联动平移)

import { For, Show, createEffect, createMemo, createSignal, onCleanup, onMount, type Component } from "solid-js";
import { Portal } from "solid-js/web";
import { ChevronDown, ChevronRight, GitBranch, Sparkles } from "lucide-solid";
import type { TaskDto, TaskId } from "@vibeterm/ipc-types";
import {
  cleanupDoneWorkers,
  closeTask,
  closeFloating,
  focusWindow,
  openFloating,
  onTaskFlash,
  renameTask,
  setTaskNotifyMuted,
} from "../ipc";
import { t } from "../i18n";
import { isMacPlatform } from "../keybindings";
import { menuClampRef } from "../menu-clamp";

export interface TaskListProps {
  tasks: TaskDto[];
  activeTaskId: number | null;
  onActivate: (id: number) => void;
  /** 右键 close 改回调上层,弹自定义模态(WKWebView 禁 confirm()) */
  onRequestClose?: (task: TaskDto) => void;
  /** 拖拽排序 — 列表回传新顺序 id[] */
  onReorder?: (newOrder: TaskId[]) => void;
  /** 可选受控折叠父工头集合(与主窗口 Mod+[/] 切任务顺序保持一致) */
  collapsedParents?: Set<number>;
  onToggleCollapse?: (parentId: number) => void;
}

type TaskFilterMode = "all" | "attention" | "done";

interface FleetChildSummary {
  total: number;
  running: number;
  waiting: number;
  failed: number;
  done: number;
  cleanable: number;
}

/** 按「顶层工头紧跟其全部直属子 Worker」的树状视觉顺序排列全量任务(供侧栏角标、`Cmd+1..9` 与 `Mod+[/]` 共用)。 */
export function computeTreeTaskOrder(tasks: TaskDto[]): TaskDto[] {
  const byId = new Map<number, TaskDto>();
  for (const tk of tasks) byId.set(tk.id, tk);
  const grouped = new Map<number, TaskDto[]>();
  for (const tk of tasks) {
    const pid = tk.parent_task_id;
    if (pid != null && pid !== tk.id && byId.has(pid)) {
      let arr = grouped.get(pid);
      if (!arr) {
        arr = [];
        grouped.set(pid, arr);
      }
      arr.push(tk);
    }
  }
  const out: TaskDto[] = [];
  for (const tk of tasks) {
    const pid = tk.parent_task_id;
    if (pid != null && pid !== tk.id && byId.has(pid)) continue;
    out.push(tk);
    const kids = grouped.get(tk.id);
    if (kids) {
      for (const c of kids) out.push(c);
    }
  }
  return out;
}

export function isTaskAttention(tk: TaskDto): boolean {
  // 仅纳入确定性“需要人工介入”信号(授权/信任弹窗、验证失败、跨 Worktree 文件冲突);
  // 启发式 `stalled`(长时间无 PTY 输出)仍保留侧栏橙红呼吸环视觉提示,但不误占“待介入”过滤与跳转。
  return (
    tk.status === "waiting_input" ||
    tk.verify_status === "failed" ||
    tk.worker_phase === "verify_failed" ||
    Boolean(tk.conflict_files && tk.conflict_files.length > 0)
  );
}

function isTaskFinished(tk: TaskDto): boolean {
  if (tk.worker_phase) {
    return tk.worker_phase === "completed" || tk.worker_phase === "exited";
  }
  if (
    tk.verify_status === "failed" ||
    tk.verify_status === "running" ||
    tk.verify_status === "pending"
  ) {
    return false;
  }
  if (tk.status === "done" || tk.verify_status === "passed") return true;
  if (tk.status_pill && tk.status_pill.startsWith("✓")) return true;
  return tk.parent_task_id != null && tk.status === "idle";
}

function isCleanableWorker(tk: TaskDto): boolean {
  if (tk.parent_task_id == null || tk.worktree?.is_dirty) return false;
  if (tk.worker_phase) {
    return tk.worker_phase === "completed" || tk.worker_phase === "exited";
  }
  return (
    (tk.status === "idle" || tk.status === "done") &&
    tk.verify_status !== "running" &&
    tk.verify_status !== "pending" &&
    tk.verify_status !== "failed"
  );
}

export const TaskList: Component<TaskListProps> = (props) => {
  const [editingId, setEditingId] = createSignal<number | null>(null);
  const [editingName, setEditingName] = createSignal("");
  // 前台"非当前任务完成"→ 后端 emit task_flash,这一行闪一下高亮(配合轻提示音)。
  const [flashingId, setFlashingId] = createSignal<number | null>(null);
  const [filterMode, setFilterMode] = createSignal<TaskFilterMode>("all");
  const [localCollapsedParents, setLocalCollapsedParents] = createSignal<Set<number>>(new Set());
  const collapsedParents = () => props.collapsedParents ?? localCollapsedParents();
  // Esc 取消 flag — onBlur 在 unmount 时也会触发,有可能在 setEditingId(null)
  // 之后才跑(SolidJS 渲染 + DOM 移除时序),会把 ghost 名字提交。这里加显式标志拒绝。
  let cancelOnce = false;
  const [ctxMenu, setCtxMenu] = createSignal<{
    x: number;
    y: number;
    task: TaskDto;
  } | null>(null);

  // 稳定树状排序全量 id 数组(保证 #1..#9 角标与主窗口 Cmd+1..9 严格一一对齐)
  const allTaskIds = createMemo<number[]>(
    () => computeTreeTaskOrder(props.tasks).map((tk) => tk.id),
    [],
    {
      equals: (a, b) => a.length === b.length && a.every((v, i) => v === b[i]),
    },
  );
  // O(1) 索引表:避免 100 并发任务下每次 tasks_changed 触发 100 行各自线性 .find() / .indexOf() 造成 O(N²) 扫描。
  const taskById = createMemo<Map<number, TaskDto>>(() => {
    const m = new Map<number, TaskDto>();
    for (const item of props.tasks) m.set(item.id, item);
    return m;
  });
  const orderById = createMemo<Map<number, number>>(() => {
    const m = new Map<number, number>();
    const ids = allTaskIds();
    for (let i = 0; i < ids.length; i++) m.set(ids[i], i + 1);
    return m;
  });

  // 父工头 → 子 Worker 分组索引 + 聚合摘要(O(N) 一次构建)
  const childrenByParent = createMemo<Map<number, TaskDto[]>>(() => {
    const byId = taskById();
    const grouped = new Map<number, TaskDto[]>();
    for (const tk of props.tasks) {
      const pid = tk.parent_task_id;
      if (pid != null && pid !== tk.id && byId.has(pid)) {
        let arr = grouped.get(pid);
        if (!arr) {
          arr = [];
          grouped.set(pid, arr);
        }
        arr.push(tk);
      }
    }
    return grouped;
  });

  const summaryByParent = createMemo<Map<number, FleetChildSummary>>(() => {
    const out = new Map<number, FleetChildSummary>();
    for (const [pid, kids] of childrenByParent().entries()) {
      let running = 0;
      let waiting = 0;
      let failed = 0;
      let done = 0;
      let cleanable = 0;
      for (const c of kids) {
        if (c.status === "waiting_input" || (c.conflict_files && c.conflict_files.length > 0)) {
          waiting += 1;
        } else if (
          c.status === "stalled" ||
          c.verify_status === "failed" ||
          c.worker_phase === "verify_failed"
        ) {
          failed += 1;
        } else if (
          c.status === "running" ||
          c.verify_status === "running" ||
          c.worker_phase === "running" ||
          c.worker_phase === "verifying"
        ) {
          running += 1;
        } else if (isTaskFinished(c)) {
          done += 1;
        }
        if (isCleanableWorker(c)) cleanable += 1;
      }
      out.set(pid, {
        total: kids.length,
        running,
        waiting,
        failed,
        done,
        cleanable,
      });
    }
    return out;
  });

  const hasAnyChildren = createMemo(() => childrenByParent().size > 0);
  const attentionCount = createMemo(() => props.tasks.filter(isTaskAttention).length);
  const doneCount = createMemo(() => props.tasks.filter(isTaskFinished).length);
  const cleanableWorkerCount = createMemo(() => props.tasks.filter(isCleanableWorker).length);
  const showFilterBar = createMemo(
    () => hasAnyChildren() || attentionCount() > 0 || filterMode() !== "all",
  );

  // 当通过快捷键(如 jump_attention_task)切到某个被折叠工头旗下的子 Worker 时,自动展开其父工头
  createEffect(() => {
    const active = props.activeTaskId;
    if (active === null) return;
    const tk = taskById().get(active);
    const pid = tk?.parent_task_id;
    if (pid != null && collapsedParents().has(pid)) {
      if (props.onToggleCollapse) {
        props.onToggleCollapse(pid);
      } else {
        setLocalCollapsedParents((prev) => {
          const next = new Set(prev);
          next.delete(pid);
          return next;
        });
      }
    }
  });

  const toggleCollapse = (parentId: number) => {
    if (props.onToggleCollapse) {
      props.onToggleCollapse(parentId);
      return;
    }
    setLocalCollapsedParents((prev) => {
      const next = new Set(prev);
      if (next.has(parentId)) next.delete(parentId);
      else next.add(parentId);
      return next;
    });
  };

  // 当前可见行稳定 ID 列表(保持父工头紧跟其子任务块,且 id 序列不变时不触发行 remount)
  const visibleTaskIds = createMemo<number[]>(
    () => {
      const mode = filterMode();
      const byId = taskById();
      const grouped = childrenByParent();
      const collapsed = collapsedParents();
      const out: number[] = [];
      for (const tk of props.tasks) {
        if (tk.parent_task_id != null && tk.parent_task_id !== tk.id && byId.has(tk.parent_task_id)) {
          continue;
        }
        const kids = grouped.get(tk.id) ?? [];
        if (mode === "all") {
          out.push(tk.id);
          if (!collapsed.has(tk.id)) {
            for (const c of kids) out.push(c.id);
          }
        } else {
          const matchFn = mode === "attention" ? isTaskAttention : isTaskFinished;
          const matchingKids = kids.filter(matchFn);
          if (matchFn(tk) || matchingKids.length > 0) {
            out.push(tk.id);
            for (const c of matchingKids) out.push(c.id);
          }
        }
      }
      return out;
    },
    [],
    {
      equals: (a, b) => a.length === b.length && a.every((v, i) => v === b[i]),
    },
  );

  // 拖拽 — 用 Pointer Events 自实现,绕开 HTML5 drag API 在 WKWebView 上的诸多坑
  const [dropIndicator, setDropIndicator] = createSignal<
    { targetId: number; before: boolean } | null
  >(null);
  const DRAG_THRESHOLD = 5;
  let pointerStart: { id: number; y: number; sourceId: number } | null = null;
  let pointerActive = false;
  let suppressClickUntil = 0;
  let listEl!: HTMLDivElement;

  const onRowPointerDown = (e: PointerEvent, task: TaskDto) => {
    if (e.button !== 0) return;
    if (editingId() !== null || filterMode() !== "all") return;
    e.preventDefault();
    pointerStart = { id: e.pointerId, y: e.clientY, sourceId: task.id };
    pointerActive = false;
  };

  const onWinPointerMove = (e: PointerEvent) => {
    if (!pointerStart || e.pointerId !== pointerStart.id) return;
    const dy = Math.abs(e.clientY - pointerStart.y);
    if (!pointerActive && dy > DRAG_THRESHOLD) {
      pointerActive = true;
    }
    if (!pointerActive) return;
    const target = rowAt(e.clientX, e.clientY);
    if (target) {
      const rect = target.el.getBoundingClientRect();
      const before = e.clientY < rect.top + rect.height / 2;
      setDropIndicator({ targetId: target.taskId, before });
    } else {
      setDropIndicator(null);
    }
  };

  const onWinPointerUp = (e: PointerEvent) => {
    if (!pointerStart || e.pointerId !== pointerStart.id) return;
    const wasActive = pointerActive;
    const sourceId = pointerStart.sourceId;
    const upX = e.clientX;
    const upY = e.clientY;
    pointerStart = null;
    pointerActive = false;
    const indicator = dropIndicator();
    setDropIndicator(null);
    if (!wasActive) return;
    suppressClickUntil = Date.now() + 250;

    const resolveParent = (id: number): number | null => {
      const map = taskById();
      const pid = map.get(id)?.parent_task_id;
      return pid != null && pid !== id && map.has(pid) ? pid : null;
    };

    const target = rowAt(upX, upY);
    if (target && target.taskId !== sourceId) {
      const before = indicator?.targetId === target.taskId ? indicator.before : true;
      const grouped = childrenByParent();
      const srcParent = resolveParent(sourceId);
      const tgtParent = resolveParent(target.taskId);
      const orderedIds = computeTreeTaskOrder(props.tasks).map((tk) => tk.id);

      if (srcParent !== null) {
        // 子任务仅允许在同一个父工头旗下的兄弟间重排(或拖到父工头行下方置为首个子任务)
        if (tgtParent === srcParent) {
          const remaining = orderedIds.filter((id) => id !== sourceId);
          let tgtIdx = remaining.indexOf(target.taskId);
          if (tgtIdx < 0) return;
          if (!before) tgtIdx += 1;
          remaining.splice(tgtIdx, 0, sourceId);
          props.onReorder?.(remaining);
        } else if (target.taskId === srcParent && !before) {
          const remaining = orderedIds.filter((id) => id !== sourceId);
          const pIdx = remaining.indexOf(srcParent);
          if (pIdx < 0) return;
          remaining.splice(pIdx + 1, 0, sourceId);
          props.onReorder?.(remaining);
        }
        return;
      }

      // 顶层任务(或父工头整组):若落点是他人旗下的子任务,自动对齐到该父工头整组首尾,不劈裂他人父子组
      const srcKids = grouped.get(sourceId) ?? [];
      const movingIds = [sourceId, ...srcKids.map((c) => c.id)];
      const anchorTopId = tgtParent ?? target.taskId;
      if (movingIds.includes(anchorTopId)) return;

      const movingSet = new Set(movingIds);
      const remaining = orderedIds.filter((id) => !movingSet.has(id));

      let anchorId = anchorTopId;
      if (!before) {
        const tgtKids = grouped.get(anchorTopId);
        if (tgtKids && tgtKids.length > 0) {
          const lastKid = tgtKids[tgtKids.length - 1]!.id;
          if (remaining.includes(lastKid)) anchorId = lastKid;
        }
      }
      let tgtIdx = remaining.indexOf(anchorId);
      if (tgtIdx < 0) return;
      if (!before) tgtIdx += 1;
      remaining.splice(tgtIdx, 0, ...movingIds);
      props.onReorder?.(remaining);
      return;
    }

    // 没命中 row — 判断是否拖出了整个侧栏 <aside>(在侧栏顶栏/过滤栏松手不误开浮窗)
    const containerEl = (listEl.closest('[data-testid="task-sidebar"]') as HTMLElement | null) ?? listEl;
    const rect = containerEl.getBoundingClientRect();
    const insideSidebar =
      upX >= rect.left && upX <= rect.right && upY >= rect.top && upY <= rect.bottom;
    if (!insideSidebar) {
      const src = taskById().get(sourceId);
      if (src && src.location.kind !== "Floating") {
        openFloating(sourceId).catch(console.error);
      }
    }
  };

  const rowAt = (x: number, y: number): { el: HTMLElement; taskId: number } | null => {
    const els = document.elementsFromPoint(x, y);
    for (const el of els) {
      if (el instanceof HTMLElement && el.classList.contains("task-row")) {
        const idStr = el.getAttribute("data-task-id");
        if (idStr) return { el, taskId: parseInt(idStr, 10) };
      }
    }
    return null;
  };

  let disposed = false;
  let unlistenFlash: (() => void) | undefined;
  onMount(() => {
    window.addEventListener("pointermove", onWinPointerMove);
    window.addEventListener("pointerup", onWinPointerUp);
    window.addEventListener("pointercancel", onWinPointerUp);
    onTaskFlash((id) => {
      setFlashingId(id);
      setTimeout(() => setFlashingId((cur) => (cur === id ? null : cur)), 800);
    })
      .then((un) => {
        if (disposed) {
          un();
        } else {
          unlistenFlash = un;
        }
      })
      .catch(console.error);
  });
  onCleanup(() => {
    disposed = true;
    window.removeEventListener("pointermove", onWinPointerMove);
    window.removeEventListener("pointerup", onWinPointerUp);
    window.removeEventListener("pointercancel", onWinPointerUp);
    unlistenFlash?.();
    unlistenFlash = undefined;
  });

  createEffect(() => {
    if (!ctxMenu()) return;
    const onEsc = (e: KeyboardEvent) => {
      if (e.isComposing || e.keyCode === 229) return;
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        setCtxMenu(null);
      }
    };
    window.addEventListener("keydown", onEsc, true);
    onCleanup(() => window.removeEventListener("keydown", onEsc, true));
  });

  const startEdit = (tk: TaskDto) => {
    cancelOnce = false;
    setEditingId(tk.id);
    setEditingName(tk.name);
  };
  const cancelEdit = () => {
    cancelOnce = true;
    setEditingId(null);
  };
  const commitEdit = async () => {
    if (cancelOnce) {
      cancelOnce = false;
      return;
    }
    const id = editingId();
    const name = editingName().trim();
    setEditingId(null);
    if (id !== null && name) {
      await renameTask(id, name).catch(console.error);
    }
  };

  const onTaskClick = (tk: TaskDto) => {
    if (tk.location.kind === "Floating") {
      void focusWindow(tk.location.label).catch(console.error);
    } else {
      // 立即同步切换前端激活态并回焦终端输入框(setActiveTask 由主窗口 activeMainTaskId effect 单点异步同步)
      props.onActivate(tk.id);
    }
  };

  const onCtxMenu = (e: MouseEvent, tk: TaskDto) => {
    e.preventDefault();
    setCtxMenu({ x: e.clientX, y: e.clientY, task: tk });
  };

  return (
    <div
      data-testid="task-list"
      style={{
        height: "100%",
        display: "flex",
        "flex-direction": "column",
        "user-select": "none",
        "font-family": "var(--font-sans, system-ui, sans-serif)",
        "font-size": "13px",
      }}
      onClick={() => setCtxMenu(null)}
    >
      <style>{`
        .task-row:hover {
          background: var(--vt-hover, rgba(255, 255, 255, 0.055));
        }
        .task-row[data-row-active="true"] {
          background: var(--color-accent-subtle);
        }
        .task-row:hover .task-wt-branch {
          max-width: 72px;
        }
        .task-row[data-parent-task-id]:hover .task-wt-branch {
          max-width: 52px;
        }
        @keyframes task-flash {
          0% { background: var(--color-accent-subtle); }
          100% { background: transparent; }
        }
      `}</style>
      <div
        ref={listEl}
        style={{ flex: "1", "min-height": 0, "overflow-y": "auto", "padding-bottom": "6px" }}
      >
        {/* 军团/注意力粘性过滤栏:置于滚动容器内部顶部,不改变外层 DOM 子节点结构且长列表滚动时吸顶 */}
        <Show when={showFilterBar()}>
          <div
            data-testid="task-filter-bar"
            style={{
              position: "sticky",
              top: "0",
              "z-index": 3,
              display: "flex",
              "align-items": "center",
              gap: "4px",
              padding: "6px 8px",
              "margin-bottom": "4px",
              background: "var(--color-surface)",
              "border-bottom": "1px solid var(--color-border)",
            }}
          >
            <FilterPill
              testid="task-filter-all"
              active={filterMode() === "all"}
              label={t("sidebar.filter.all")}
              count={props.tasks.length}
              onClick={() => setFilterMode("all")}
            />
            <FilterPill
              testid="task-filter-attention"
              active={filterMode() === "attention"}
              label={t("sidebar.filter.attention")}
              count={attentionCount()}
              highlightColor={attentionCount() > 0 ? "var(--vt-warn-fg, var(--color-status-waiting))" : undefined}
              onClick={() =>
                setFilterMode((cur) => (cur === "attention" ? "all" : "attention"))
              }
            />
            <FilterPill
              testid="task-filter-done"
              active={filterMode() === "done"}
              label={t("sidebar.filter.done")}
              count={doneCount()}
              onClick={() => setFilterMode((cur) => (cur === "done" ? "all" : "done"))}
            />
            <div style={{ flex: "1" }} />
            <Show when={cleanableWorkerCount() > 0}>
              <button
                type="button"
                data-testid="fleet-cleanup-done-btn"
                aria-label={t("sidebar.fleet.cleanup_done")}
                title={t("sidebar.fleet.cleanup_done")}
                onPointerDown={(e) => e.stopPropagation()}
                onClick={(e) => {
                  e.stopPropagation();
                  void cleanupDoneWorkers(null).catch(console.error);
                }}
                style={{
                  display: "inline-flex",
                  "align-items": "center",
                  gap: "3px",
                  background: "var(--vt-chip-bg, rgba(255,255,255,0.06))",
                  color: "var(--color-text-2)",
                  border: "none",
                  "border-radius": "var(--r-xs, 4px)",
                  padding: "3px 6px",
                  "font-size": "10.5px",
                  "font-variant-numeric": "tabular-nums",
                  cursor: "pointer",
                  "flex-shrink": 0,
                }}
              >
                <Sparkles size={10} />
                <span>{cleanableWorkerCount()}</span>
              </button>
            </Show>
          </div>
        </Show>

        <For each={visibleTaskIds()}>
          {(taskId) => {
            const taskAccessor = () => taskById().get(taskId);
            return (
              <Show when={taskAccessor()}>
                {(getTask) => {
                  const task = getTask;
                  const isActive = () => task().id === props.activeTaskId;
                  const isFloating = () => task().location.kind === "Floating";
                  const isChild = () => {
                    const pid = task().parent_task_id;
                    return pid != null && pid !== task().id && taskById().has(pid);
                  };
                  const childSummary = () => summaryByParent().get(task().id);
                  const isCollapsed = () => collapsedParents().has(task().id);
                  const indicator = () => dropIndicator();
                  const showAbove = () =>
                    indicator()?.targetId === task().id && indicator()!.before;
                  const showBelow = () =>
                    indicator()?.targetId === task().id && !indicator()!.before;
                  const orderNum = () => orderById().get(task().id) ?? 0;

                  const dotStyle = () => {
                    const s = task().status;
                    // 折叠态工头若名下有子 Worker 处于黄灯/冲突,将黄灯呼吸直接上浮到父行状态点
                    const collapsedBubbleWaiting =
                      isCollapsed() && (childSummary()?.waiting ?? 0) > 0;
                    if (s === "waiting_input" || collapsedBubbleWaiting) {
                      return {
                        background: "var(--color-status-waiting)",
                        "box-shadow": "0 0 0 3px var(--vt-warn-bg, rgba(245, 158, 11, 0.16))",
                        animation: "vibeterm-breath 2s infinite",
                        border: "none",
                        opacity: 1,
                      } as const;
                    }
                    if (s === "running") {
                      return {
                        background: "var(--color-status-running)",
                        "box-shadow": "none",
                        animation: undefined,
                        border: "none",
                        opacity: 1,
                      } as const;
                    }
                    if (s === "done") {
                      return {
                        background: "transparent",
                        "box-shadow": "none",
                        animation: undefined,
                        border: "1.75px solid var(--vt-ok-fg, var(--color-accent))",
                        opacity: 1,
                      } as const;
                    }
                    if (s === "stalled") {
                      return {
                        background: "transparent",
                        "box-shadow": "0 0 0 3px var(--vt-bad-bg, rgba(239, 68, 68, 0.15))",
                        animation: "vibeterm-breath 3s infinite",
                        border: "1.75px solid var(--vt-bad-fg, #d97757)",
                        opacity: 1,
                      } as const;
                    }
                    return {
                      background: "var(--color-status-idle)",
                      "box-shadow": "none",
                      animation: undefined,
                      border: "none",
                      opacity: 0.55,
                    } as const;
                  };

                  const statusTooltip = () => {
                    const s = task().status;
                    const collapsedBubbleWaiting =
                      isCollapsed() && (childSummary()?.waiting ?? 0) > 0;
                    if (s === "waiting_input" || collapsedBubbleWaiting) {
                      return t("task.status.waiting_input");
                    }
                    if (s === "running") return t("task.status.running");
                    if (s === "done") return t("task.status.done");
                    if (s === "stalled") return t("task.status.stalled");
                    return t("task.status.idle");
                  };

                  return (
                    <div
                      class="task-row"
                      data-testid={`task-item-${task().id}`}
                      data-task-id={task().id}
                      data-task-name={task().name}
                      data-task-status={task().status}
                      data-task-order={orderNum()}
                      data-row-active={isActive() ? "true" : undefined}
                      data-parent-task-id={isChild() ? String(task().parent_task_id) : undefined}
                      onPointerDown={(e) => onRowPointerDown(e, task())}
                      onClick={(e) => {
                        if (Date.now() < suppressClickUntil) {
                          e.stopPropagation();
                          return;
                        }
                        onTaskClick(task());
                      }}
                      onDblClick={() => startEdit(task())}
                      onContextMenu={(e) => onCtxMenu(e, task())}
                      style={{
                        position: "relative",
                        margin: "1px 5px",
                        padding: isChild() ? "4px 7px 4px 18px" : "4.5px 7px",
                        "border-radius": "var(--r-sm, 6px)",
                        cursor: "pointer",
                        display: "flex",
                        "flex-direction": "column",
                        gap: "2px",
                        animation:
                          flashingId() === task().id
                            ? "task-flash 0.7s ease-out"
                            : undefined,
                        outline: isFloating()
                          ? "1px dashed color-mix(in srgb, var(--color-accent) 45%, transparent)"
                          : undefined,
                        "outline-offset": "-1px",
                        opacity: task().location.kind === "Nowhere" ? 0.7 : 1,
                      }}
                    >
                      {/* 子任务左侧树状引导竖线 */}
                      <Show when={isChild()}>
                        <span
                          aria-hidden="true"
                          style={{
                            position: "absolute",
                            left: "9px",
                            top: "0",
                            bottom: "0",
                            width: "1px",
                            background: "var(--color-border)",
                            "pointer-events": "none",
                          }}
                        />
                      </Show>

                      {/* 拖拽插入线 */}
                      <Show when={showAbove()}>
                        <div
                          style={{
                            position: "absolute",
                            left: "4px",
                            right: "4px",
                            top: "-1px",
                            height: "2px",
                            "border-radius": "1px",
                            background: "var(--color-accent)",
                            "pointer-events": "none",
                          }}
                        />
                      </Show>
                      <Show when={showBelow()}>
                        <div
                          style={{
                            position: "absolute",
                            left: "4px",
                            right: "4px",
                            bottom: "-1px",
                            height: "2px",
                            "border-radius": "1px",
                            background: "var(--color-accent)",
                            "pointer-events": "none",
                          }}
                        />
                      </Show>

                      {/* Agent 标识:克制内缩细胶囊条(不再与激活行左边框打架) */}
                      <Show when={task().agent_kind}>
                        {(getKind) => {
                          const k = getKind;
                          return (
                            <span
                              data-testid={`task-agent-${task().id}`}
                              data-agent-kind={k()}
                              title={`agent: ${k()}`}
                              style={{
                                position: "absolute",
                                left: "2px",
                                top: "5px",
                                bottom: "5px",
                                width: "2.5px",
                                background: agentColor(k()),
                                "border-radius": "2px",
                                opacity: isActive() ? 0.95 : 0.7,
                                "pointer-events": "none",
                              }}
                            />
                          );
                        }}
                      </Show>

                      {/* 第一行:折叠箭头 + 状态点 + 任务名/状态徽章 + 右侧紧凑元数据(子Worker数 · 分支 · 快捷键) */}
                      <div
                        style={{
                          display: "flex",
                          "align-items": "center",
                          gap: "5px",
                          "min-width": "0",
                          "line-height": "1.25",
                        }}
                      >
                        {/* 父工头折叠/展开切换箭头 */}
                        <Show when={childSummary()}>
                          <button
                            type="button"
                            data-testid={`task-collapse-btn-${task().id}`}
                            aria-expanded={!isCollapsed()}
                            title={
                              isCollapsed()
                                ? t("sidebar.fleet.expand")
                                : t("sidebar.fleet.collapse")
                            }
                            onPointerDown={(e) => e.stopPropagation()}
                            onClick={(e) => {
                              e.stopPropagation();
                              toggleCollapse(task().id);
                            }}
                            style={{
                              display: "inline-flex",
                              "align-items": "center",
                              "justify-content": "center",
                              width: "12px",
                              height: "12px",
                              padding: "0",
                              margin: "0 -2px 0 -3px",
                              background: "transparent",
                              border: "none",
                              color: "var(--color-text-2)",
                              cursor: "pointer",
                              "flex-shrink": 0,
                            }}
                          >
                            {isCollapsed() ? (
                              <ChevronRight size={11} />
                            ) : (
                              <ChevronDown size={11} />
                            )}
                          </button>
                        </Show>

                        <span
                          data-testid={`task-status-dot-${task().id}`}
                          title={statusTooltip()}
                          style={{
                            width: isChild() ? "6.5px" : "7px",
                            height: isChild() ? "6.5px" : "7px",
                            "border-radius": "50%",
                            "flex-shrink": 0,
                            "box-sizing": "border-box",
                            ...dotStyle(),
                          }}
                        />

                        <Show
                          when={editingId() === task().id}
                          fallback={
                            <div
                              style={{
                                flex: "1",
                                "min-width": "0",
                                display: "flex",
                                "align-items": "center",
                                gap: "4px",
                              }}
                            >
                              <span
                                style={{
                                  "white-space": "nowrap",
                                  overflow: "hidden",
                                  "text-overflow": "ellipsis",
                                  "font-size": isChild() ? "12px" : "12.5px",
                                  "font-weight": isActive() ? 500 : 400,
                                  color: isActive() ? "var(--color-text)" : undefined,
                                }}
                              >
                                {task().name}
                              </span>
                              {/* 确定性验证门禁徽章(passed / failed / running) */}
                              <Show
                                when={
                                  task().verify_status &&
                                  task().verify_status !== "pending"
                                    ? task().verify_status
                                    : null
                                }
                              >
                                {(getVs) => (
                                  <span
                                    data-testid={`task-verify-badge-${task().id}`}
                                    data-verify-status={getVs()}
                                    title={`verify: ${getVs()}`}
                                    style={{
                                      "font-size": "10px",
                                      "font-weight": 600,
                                      "flex-shrink": 0,
                                      color:
                                        getVs() === "passed"
                                          ? "var(--vt-ok-fg, #34d399)"
                                          : getVs() === "failed"
                                            ? "var(--vt-bad-fg, #f87171)"
                                            : "var(--color-status-running)",
                                    }}
                                  >
                                    {getVs() === "passed"
                                      ? "✓"
                                      : getVs() === "failed"
                                        ? "✗"
                                        : "⟳"}
                                  </span>
                                )}
                              </Show>
                              {/* 跨 Worktree 文件重叠冲突雷达徽章(软底深字无硬框) */}
                              <Show
                                when={
                                  task().conflict_files &&
                                  task().conflict_files!.length > 0
                                    ? task().conflict_files
                                    : null
                                }
                              >
                                {(getFiles) => (
                                  <span
                                    data-testid={`task-conflict-badge-${task().id}`}
                                    title={t("sidebar.fleet.conflict_hint", {
                                      files: getFiles().join(", "),
                                    })}
                                    style={{
                                      display: "inline-flex",
                                      "align-items": "center",
                                      gap: "1px",
                                      padding: "0 4px",
                                      "border-radius": "3px",
                                      "font-size": "9.5px",
                                      "font-weight": 500,
                                      "font-variant-numeric": "tabular-nums",
                                      background: "var(--vt-warn-bg, rgba(245, 158, 11, 0.15))",
                                      color: "var(--vt-warn-fg, var(--color-status-waiting))",
                                      "flex-shrink": 0,
                                    }}
                                  >
                                    ⚡{getFiles().length}
                                  </span>
                                )}
                              </Show>
                            </div>
                          }
                        >
                          <input
                            data-testid="task-rename-input"
                            ref={(el) =>
                              queueMicrotask(() => {
                                el.focus();
                                el.select();
                              })
                            }
                            value={editingName()}
                            onInput={(e) => setEditingName(e.currentTarget.value)}
                            onBlur={commitEdit}
                            onKeyDown={(e) => {
                              // 🔴 红线4:IME 组合态下回车=确认候选、Esc=取消候选,不提交/取消重命名
                              if (e.isComposing || e.keyCode === 229) return;
                              if (e.key === "Enter") commitEdit();
                              if (e.key === "Escape") cancelEdit();
                            }}
                            onClick={(e) => e.stopPropagation()}
                            style={{
                              flex: "1",
                              "min-width": "0",
                              background: "var(--color-bg)",
                              color: "var(--color-text)",
                              border: "1px solid var(--color-border)",
                              padding: "1px 5px",
                              "font-size": "12.5px",
                            }}
                          />
                        </Show>

                        {/* 第一行右侧紧凑尾标组:子 Worker 数 · 分支图标 · 快捷键(不遮挡第二行副标题) */}
                        <div
                          style={{
                            display: "inline-flex",
                            "align-items": "center",
                            gap: "4px",
                            "flex-shrink": 0,
                            "margin-left": "auto",
                          }}
                        >
                          <Show when={childSummary()}>
                            {(getSum) => {
                              const sum = getSum;
                              return (
                                <span
                                  data-testid={`task-fleet-summary-${task().id}`}
                                  onPointerDown={(e) => e.stopPropagation()}
                                  onClick={(e) => {
                                    e.stopPropagation();
                                    toggleCollapse(task().id);
                                  }}
                                  style={{
                                    display: "inline-flex",
                                    "align-items": "center",
                                    gap: "2.5px",
                                    padding: "1px 4px",
                                    "border-radius": "3px",
                                    "font-size": "9.5px",
                                    "line-height": "1.2",
                                    "font-variant-numeric": "tabular-nums",
                                    background:
                                      sum().waiting > 0
                                        ? "var(--vt-warn-bg, rgba(245, 158, 11, 0.16))"
                                        : "var(--vt-chip-bg, rgba(255, 255, 255, 0.06))",
                                    color: "var(--color-text-2)",
                                    "flex-shrink": 0,
                                  }}
                                >
                                  <Show when={sum().running > 0}>
                                    <span style={{ color: "var(--color-status-running)" }}>
                                      ●{sum().running}
                                    </span>
                                  </Show>
                                  <Show when={sum().waiting > 0}>
                                    <span style={{ color: "var(--vt-warn-fg, var(--color-status-waiting))", "font-weight": 600 }}>
                                      ⚠{sum().waiting}
                                    </span>
                                  </Show>
                                  <Show when={sum().failed > 0}>
                                    <span style={{ color: "var(--vt-bad-fg, #f87171)", "font-weight": 600 }}>
                                      ✗{sum().failed}
                                    </span>
                                  </Show>
                                  <Show when={sum().done > 0}>
                                    <span style={{ color: "var(--vt-ok-fg, #34d399)" }}>✓{sum().done}</span>
                                  </Show>
                                  <Show
                                    when={
                                      sum().running === 0 &&
                                      sum().waiting === 0 &&
                                      sum().failed === 0 &&
                                      sum().done === 0
                                    }
                                  >
                                    <span>{sum().total}</span>
                                  </Show>
                                </span>
                              );
                            }}
                          </Show>

                          <Show when={task().worktree}>
                            {(getWt) => {
                              const wt = getWt;
                              return (
                                <span
                                  data-testid={`task-wt-badge-${task().id}`}
                                  data-task-wt-branch={wt().branch ?? ""}
                                  class="task-wt-badge"
                                  title={`${wt().branch ?? "(detached)"} · ${wt().worktree_path}`}
                                  style={{
                                    display: "inline-flex",
                                    "align-items": "center",
                                    gap: "2px",
                                    "font-size": "9.5px",
                                    "line-height": "1.2",
                                    "font-variant-numeric": "tabular-nums",
                                    color: "var(--color-text-2)",
                                    opacity: 0.85,
                                    "flex-shrink": 0,
                                  }}
                                >
                                  <GitBranch size={9.5} />
                                  <span
                                    class="task-wt-branch"
                                    style={{
                                      "max-width": "0",
                                      overflow: "hidden",
                                      "text-overflow": "ellipsis",
                                      "white-space": "nowrap",
                                      transition: "max-width 200ms ease",
                                    }}
                                  >
                                    {wt().branch ?? "(detached)"}
                                  </span>
                                  <Show when={wt().is_dirty}>
                                    <span
                                      data-testid={`task-wt-dirty-${task().id}`}
                                      title="uncommitted changes"
                                      style={{
                                        width: "4.5px",
                                        height: "4.5px",
                                        "border-radius": "50%",
                                        background: "var(--color-status-waiting)",
                                      }}
                                    />
                                  </Show>
                                  <Show when={(wt().ahead ?? 0) > 0}>
                                    <span data-testid={`task-wt-ahead-${task().id}`}>↑{wt().ahead}</span>
                                  </Show>
                                  <Show when={(wt().behind ?? 0) > 0}>
                                    <span data-testid={`task-wt-behind-${task().id}`}>↓{wt().behind}</span>
                                  </Show>
                                </span>
                              );
                            }}
                          </Show>

                          <Show when={orderNum() <= 9}>
                            <span
                              data-testid={`task-order-${task().id}`}
                              title={isMacPlatform() ? `Cmd+${orderNum()}` : `Ctrl+Alt+${orderNum()}`}
                              style={{
                                "font-size": "9.5px",
                                "line-height": "1.2",
                                color: "var(--color-text-2)",
                                "font-variant-numeric": "tabular-nums",
                                "flex-shrink": 0,
                                opacity: 0.58,
                              }}
                            >
                              #{orderNum()}
                            </span>
                          </Show>
                        </div>
                      </div>

                      {/* 第二行:整行铺满不被右侧图标遮挡 —— status_pill 进度胶囊 + 最近一行输出预览 */}
                      <Show when={editingId() !== task().id && (task().status_pill || task().last_output)}>
                        <div
                          style={{
                            display: "flex",
                            "align-items": "center",
                            gap: "5px",
                            "min-width": "0",
                            "padding-left": childSummary() ? "21px" : "12px",
                            "line-height": "1.25",
                          }}
                        >
                          <Show when={task().status_pill}>
                            {(getPill) => (
                              <span
                                data-testid={`task-status-pill-${task().id}`}
                                title={getPill()}
                                style={{
                                  "font-size": "10px",
                                  padding: "0.5px 4px",
                                  "border-radius": "3px",
                                  background: "var(--vt-chip-bg, rgba(255,255,255,0.06))",
                                  color: "var(--color-text-2)",
                                  "white-space": "nowrap",
                                  overflow: "hidden",
                                  "text-overflow": "ellipsis",
                                  "max-width": "132px",
                                  "flex-shrink": 0,
                                }}
                              >
                                {getPill()}
                              </span>
                            )}
                          </Show>
                          <Show when={task().last_output}>
                            {(getLine) => (
                              <span
                                data-testid={`task-last-output-${task().id}`}
                                title={getLine()}
                                style={{
                                  "font-size": "10.5px",
                                  color: "var(--color-text-2)",
                                  "white-space": "nowrap",
                                  overflow: "hidden",
                                  "text-overflow": "ellipsis",
                                  "font-family": "var(--font-mono, monospace)",
                                  opacity: 0.75,
                                }}
                              >
                                {getLine()}
                              </span>
                            )}
                          </Show>
                        </div>
                      </Show>
                    </div>
                  );
                }}
              </Show>
            );
          }}
        </For>
      </div>

      {/* 右键菜单 */}
      <Show when={ctxMenu()} keyed>
        {(menu) => {
          const cleanableUnderForeman =
            summaryByParent().get(menu.task.id)?.cleanable ?? 0;
          return (
            <Portal>
              <div
                onClick={() => setCtxMenu(null)}
                onContextMenu={(e) => {
                  e.preventDefault();
                  setCtxMenu(null);
                }}
                style={{
                  position: "fixed",
                  inset: 0,
                  "z-index": 10000,
                }}
              />
              <div
                data-testid="task-ctx-menu"
                data-task-id={menu.task.id}
                ref={menuClampRef(menu.x, menu.y)}
                style={{
                  position: "fixed",
                  left: `${menu.x}px`,
                  top: `${menu.y}px`,
                  background: "var(--color-surface)",
                  border: "1px solid var(--color-border)",
                  "border-radius": "var(--r-md, 8px)",
                  "box-shadow": "var(--vt-shadow-pop, 0 8px 24px rgba(0,0,0,0.35))",
                  padding: "4px",
                  "z-index": 10001,
                  "min-width": "180px",
                }}
                onClick={(e) => e.stopPropagation()}
              >
                <MenuItem
                  testid="task-ctx-floating"
                  label={
                    menu.task.location.kind === "Floating"
                      ? t("ctx.return_to_main")
                      : t("ctx.open_in_floating")
                  }
                  onClick={() => {
                    const tt = menu.task;
                    setCtxMenu(null);
                    if (tt.location.kind === "Floating") {
                      void closeFloating(tt.location.label).catch(console.error);
                    } else {
                      void openFloating(tt.id).catch(console.error);
                    }
                  }}
                />
                <MenuItem
                  testid="task-ctx-rename"
                  label={t("ctx.rename")}
                  onClick={() => {
                    startEdit(menu.task);
                    setCtxMenu(null);
                  }}
                />
                <MenuItem
                  testid="task-ctx-mute"
                  label={
                    menu.task.notify_muted
                      ? t("ctx.unmute_notify")
                      : t("ctx.mute_notify")
                  }
                  onClick={() => {
                    const tt = menu.task;
                    setCtxMenu(null);
                    setTaskNotifyMuted(tt.id, !tt.notify_muted).catch(console.error);
                  }}
                />
                <Show when={cleanableUnderForeman > 0}>
                  <MenuItem
                    testid="task-ctx-cleanup-workers"
                    label={`${t("ctx.cleanup_done_workers")} (${cleanableUnderForeman})`}
                    onClick={() => {
                      const tt = menu.task;
                      setCtxMenu(null);
                      void cleanupDoneWorkers(tt.id).catch(console.error);
                    }}
                  />
                </Show>
                <MenuItem
                  testid="task-ctx-close"
                  label={t("ctx.close")}
                  onClick={() => {
                    const tt = menu.task;
                    setCtxMenu(null);
                    if (props.onRequestClose) {
                      props.onRequestClose(tt);
                    } else {
                      closeTask(tt.id).catch(console.error);
                    }
                  }}
                />
              </div>
            </Portal>
          );
        }}
      </Show>
    </div>
  );
};

const FilterPill: Component<{
  label: string;
  count: number;
  active: boolean;
  highlightColor?: string;
  testid: string;
  onClick: () => void;
}> = (props) => (
  <button
    type="button"
    data-testid={props.testid}
    aria-pressed={props.active}
    onPointerDown={(e) => e.stopPropagation()}
    onClick={(e) => {
      e.stopPropagation();
      props.onClick();
    }}
  style={{
      display: "inline-flex",
      "align-items": "center",
      gap: "4px",
      padding: "3px 7px",
      "border-radius": "var(--r-sm, 6px)",
      border: "none",
      background: props.active ? "var(--vt-active-row, var(--color-accent-subtle))" : "transparent",
      color: props.highlightColor ?? (props.active ? "var(--color-text)" : "var(--color-text-2)"),
      "font-size": "11.5px",
      "font-weight": props.active ? 500 : 400,
      "font-variant-numeric": "tabular-nums",
      "white-space": "nowrap",
      "flex-shrink": 0,
      cursor: "pointer",
    }}
  >
    <span>{props.label}</span>
    <span style={{ opacity: props.active ? 0.9 : 0.7 }}>{props.count}</span>
  </button>
);

const MenuItem: Component<{ label: string; onClick: () => void; testid?: string }> = (props) => (
  <div
    data-testid={props.testid}
    onClick={() => props.onClick()}
    style={{
      padding: "6px 10px",
      "border-radius": "5px",
      cursor: "pointer",
      color: "var(--color-text)",
      "font-size": "13px",
    }}
    onMouseEnter={(e) => (e.currentTarget.style.background = "var(--vt-hover, var(--color-accent-subtle))")}
    onMouseLeave={(e) => (e.currentTarget.style.background = "transparent")}
  >
    {props.label}
  </div>
);

function agentColor(k: string): string {
  switch (k) {
    case "claude": return "#cc785c";
    case "codex": return "#10a37f";
    case "agy": return "#4285f4";
    case "grok": return "var(--vt-grok-fg, #cbd5e1)";
    case "gemini": return "#8e75f0";
    case "cursor": return "#94a3b8";
    case "cline": return "#3b82f6";
    case "opencode": return "#f59e0b";
    case "copilot": return "#8b949e";
    case "kimi": return "#ff6b6b";
    case "droid": return "#6b7280";
    case "amp": return "#a855f7";
    case "aider": return "#ec4899";
    case "pi": return "#06b6d4";
    default: return "var(--color-text-2)";
  }
}
