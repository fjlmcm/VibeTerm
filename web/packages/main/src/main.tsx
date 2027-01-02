// VibeTerm 主窗口 — 完整 layout
//
// 左侧:任务列表 + 顶部"新建"按钮
// 右侧:激活任务的终端工作区(多 tab + 当前 tab xterm)

import { For, Show, createEffect, createMemo, createSignal, onMount, onCleanup } from "solid-js";
import { render } from "solid-js/web";

import {
  Terminal,
  TaskList,
  computeTreeTaskOrder,
  isTaskAttention,
  Titlebar,
  theme as themeMod,
  ipc,
  t,
  SplitView,
  singleLeaf,
  splitLeaf,
  removeLeaf,
  newSlotId,
  bumpSlotIdAtLeast,
  collectSlots,
  setRatiosAt,
  initKeybindings,
  keysFor,
  createKeybindingDispatcher,
  matchChord,
  formatChord,
  isWebViewBrowserHotkey,
  resetDoubleTap,
  isKeybindingRecording,
  focusTerminal,
  rightmostBottomSlot,
  findNeighborSlot,
  StatusBar,
  playNotifySound,
  disposeNotifyAudio,
  shouldConfirmCloseTask,
  terminalDimInactiveSplits,
  loadSavedScrollback,
  startScrollbackAutosave,
  pruneScrollbackForTasks,
  isMacPlatform,
  isWindowsPlatform,
  shellQuoteOne,
  performEditCopy,
  performSelectAll,
  performFindInTerminal,
  type SplitNode,
  type SplitDirection,
} from "@vibeterm/ui-core";
import {
  Plus,
  X,
  Settings as SettingsIcon,
  SplitSquareHorizontal,
  SplitSquareVertical,
  Maximize2,
  Minimize2,
  CircleHelp,
} from "lucide-solid";
import { check as checkUpdate } from "@tauri-apps/plugin-updater";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import type { UnlistenFn } from "@tauri-apps/api/event";
import type { TaskDto, Theme, LayoutTemplate } from "@vibeterm/ipc-types";
import { CommandPalette } from "./command-palette";
import { DiffViewer } from "./diff-viewer";
import { Settings, type SettingsTabId } from "./settings";
import { PromptPicker } from "./prompt-picker";
import { NewTaskDialog, ConfirmCloseDialog } from "./dialogs";
// Terminal 组件持有真 PTY 句柄;HMR 不能仅重 mount(会导致旧 PTY 孤儿 + 新 PTY 重复 spawn)
// 解决:接收 HMR 信号但 reload 整页,确保 Web 重连 + Rust 端唯一一份 PTY
// 生产构建无 HMR,此 guard 无影响。
if (import.meta.hot) {
  import.meta.hot.accept(() => location.reload());
}

// 平台标记:仅 macOS 透明无边框窗口启用 16px CSS 圆角裁剪(Windows/Linux 保持 0px)
document.documentElement.dataset.platform = isMacPlatform() ? "macos" : "other";

// 复用单例 encoder(避免每次发布局/resume 命令都 new 一个,对齐 terminal 里的 ENCODER 约定)
const PTY_ENCODER = new TextEncoder();

const chordHint = (cmd: string, macFallback: string, otherFallback: string) =>
  formatChord(keysFor(cmd) ?? (isMacPlatform() ? macFallback : otherFallback));

function App() {
  const [tasks, setTasks] = createSignal<TaskDto[]>([]);
  const [activeTaskId, setActiveTaskId] = createSignal<number | null>(null);
  // tab 改为 split tree per task(替代简化 2 路)
  //   - 每 task 1 棵 SplitNode
  //   - 切 tab 模式被分屏取代;UI 上仅一个工作区(若需要多 tab 可复用 task)
  // splitTree 现在是后端 source of truth(TaskDto.split_tree),主 + 浮窗都从此读写
  // 当前聚焦的 slotId(用于 split / close 等操作)
  // activeSlot:按 task 区分(slot_id 不同 task 间可能重复 — 后端默认每 task 第一个 leaf 都是 slot_id=0)
  const [activeSlotByTask, setActiveSlotByTask] = createSignal<Map<number, number | null>>(new Map());
  const activeSlotOf = (tid: number): number | null => activeSlotByTask().get(tid) ?? null;
  const setActiveSlotFor = (tid: number, slot: number | null) => {
    setActiveSlotByTask((m) => {
      const nx = new Map(m);
      if (slot === null) nx.delete(tid);
      else nx.set(tid, slot);
      return nx;
    });
  };
  // 兼容旧 callsite:不带 task id 时操作当前活跃 task
  const activeSlot = (): number | null => {
    const tid = activeTaskId();
    return tid === null ? null : activeSlotOf(tid);
  };
  const setActiveSlot = (slot: number | null) => {
    const tid = activeTaskId();
    if (tid !== null) setActiveSlotFor(tid, slot);
  };

  // 左侧任务列表宽度,可拖动 + localStorage 持久化(纯 UI preference,不入 env.toml)
  const SIDEBAR_KEY = "vibeterm.sidebar.width";
  const SIDEBAR_MIN = 140;
  const SIDEBAR_MAX = 480;
  const readStoredWidth = (): number => {
    try {
      const raw = localStorage.getItem(SIDEBAR_KEY);
      const n = raw ? parseInt(raw, 10) : NaN;
      return Number.isFinite(n) && n >= SIDEBAR_MIN && n <= SIDEBAR_MAX ? n : 220;
    } catch {
      return 220;
    }
  };
  const [sidebarWidth, setSidebarWidth] = createSignal<number>(readStoredWidth());
  const persistSidebarWidth = (w: number) => {
    try {
      localStorage.setItem(SIDEBAR_KEY, String(Math.round(w)));
    } catch {
      // private mode / quota — 忽略
    }
  };
  let stopSidebarDrag: (() => void) | null = null;
  onCleanup(() => stopSidebarDrag?.());
  const startSidebarDrag = (e: MouseEvent) => {
    e.preventDefault();
    stopSidebarDrag?.();
    const startX = e.clientX;
    const initialWidth = sidebarWidth();
    const onMove = (mv: MouseEvent) => {
      const next = Math.min(SIDEBAR_MAX, Math.max(SIDEBAR_MIN, initialWidth + (mv.clientX - startX)));
      setSidebarWidth(next);
    };
    const finish = () => {
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", finish);
      window.removeEventListener("blur", finish);
      if (stopSidebarDrag === finish) stopSidebarDrag = null;
      persistSidebarWidth(sidebarWidth());
    };
    stopSidebarDrag = finish;
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", finish);
    window.addEventListener("blur", finish);
  };
  // (taskId, slotId) → terminal_id 映射(Terminal 组件 spawn 完成时回填)。
  // 注意 slot_id 是 per-task 命名空间(不同 task 都有 slot 0),所以必须复合 key。
  const slotKey = (taskId: number, slotId: number) => `${taskId}:${slotId}`;
  const [slotToTerm, setSlotToTerm] = createSignal<Map<string, number>>(new Map());
  const [currentTheme, setCurrentTheme] = createSignal<Theme | null>(null);
  const [paletteOpen, setPaletteOpen] = createSignal(false);
  const [missingClis, setMissingClis] = createSignal<string[]>([]);
  const [cliBannerDismissed, setCliBannerDismissed] = createSignal(false);
  const [settingsOpen, setSettingsOpen] = createSignal(false);
  // 菜单"检查更新"/"切换主题"/"快捷键列表"/"小技巧"→ 打开设置并定位到对应页
  const [settingsInitialTab, setSettingsInitialTab] = createSignal<SettingsTabId | undefined>(undefined);
  // 最近一次激活的任务 id(供 jump_last_task 乒乓往返切换)
  const [lastActiveTaskId, setLastActiveTaskId] = createSignal<number | null>(null);
  createEffect<number | null>((prev) => {
    const cur = activeTaskId();
    if (prev !== null && cur !== null && prev !== cur) {
      setLastActiveTaskId(prev);
    }
    return cur;
  }, null);
  // 单分屏临时放大(taskId → zoomedSlotId)
  const [zoomedSlotByTask, setZoomedSlotByTask] = createSignal<Map<number, number>>(new Map());
  const zoomedSlotOf = (tid: number): number | null => zoomedSlotByTask().get(tid) ?? null;
  const clearZoomForTask = (tid: number) => {
    setZoomedSlotByTask((m) => {
      if (!m.has(tid)) return m;
      const nx = new Map(m);
      nx.delete(tid);
      return nx;
    });
  };
  // 新建分屏继承父分屏实时 cwd:slotKey → Promise<string | null>,Terminal 挂载时消费一次
  const inheritedCwdPromises = new Map<string, Promise<string | null>>();
  const consumeInheritedCwd = (taskId: number, slotId: number): Promise<string | null> | null => {
    const key = slotKey(taskId, slotId);
    const p = inheritedCwdPromises.get(key) ?? null;
    if (p) inheritedCwdPromises.delete(key);
    return p;
  };
  const [promptPickerOpen, setPromptPickerOpen] = createSignal(false);
  // Diff 查看器:打开时存目标 cwd(null = 关闭)
  const [diffCwd, setDiffCwd] = createSignal<string | null>(null);
  // 启动自动检查更新发现新版 → 设置按钮显示角标(仅提示,安装仍手动)
  const [updateAvailable, setUpdateAvailable] = createSignal(false);
  // G6 布局模板:slotKey → 待发送启动命令。终端首次 onReady 时消费一次。
  const [pendingCommands, setPendingCommands] = createSignal<Map<string, string>>(new Map());
  // 布局/resume 命令的延迟发送计时器 —— 卸载时统一清理,避免悬空回调。
  const pendingTimers = new Set<ReturnType<typeof setTimeout>>();
  onCleanup(() => {
    for (const t of pendingTimers) clearTimeout(t);
    pendingTimers.clear();
    disposeNotifyAudio();
  });
  const [activeTerminalId, setActiveTerminalId] = createSignal<number | null>(null);
  const [tasksLoaded, setTasksLoaded] = createSignal(false);
  const [collapsedParents, setCollapsedParents] = createSignal<Set<number>>(new Set());
  const toggleCollapsedParent = (pid: number) => {
    setCollapsedParents((prev) => {
      const next = new Set(prev);
      if (next.has(pid)) next.delete(pid);
      else next.add(pid);
      return next;
    });
  };

  // O(1) 任务查询索引 + 100 并发任务前端 XTerm LRU 虚拟化挂载池(上限 12 个实例):
  //   - Queued 排队态子任务与尚未首次点击访问的后台无头子 Worker 延迟挂载(杜绝 display:none 24×80 尺寸失配与排队态提前拉起 PTY);
  //   - <= 12 个顶层/已访问任务时常驻挂载,保持零延迟切页;
  //   - > 12 个任务时仅挂载「当前激活 + 待执行启动命令 + 最近访问 MRU」最多 12 个主窗口 XTerm,
  //     被淘汰任务的 PTY 在 Rust 后台由 HeadlessStatusSink 无损保活,切回时从 Rust 256KB 环形缓冲毫秒级回放。
  const TERMINAL_MOUNT_CAP = 12;
  const taskById = createMemo<Map<number, TaskDto>>(() => {
    const m = new Map<number, TaskDto>();
    for (const tk of tasks()) m.set(tk.id, tk);
    return m;
  });
  const orderedTasks = createMemo<TaskDto[]>(() => computeTreeTaskOrder(tasks()));
  const [mruTaskIds, setMruTaskIds] = createSignal<number[]>([]);
  createEffect(() => {
    const cur = activeTaskId();
    if (cur === null) return;
    setMruTaskIds((prev) => {
      if (prev[0] === cur) return prev;
      return [cur, ...prev.filter((id) => id !== cur)].slice(0, TERMINAL_MOUNT_CAP * 3);
    });
  });
  createEffect(() => {
    const list = tasks();
    if (!tasksLoaded()) return;
    const alive = new Set(list.map((t) => t.id));
    pruneScrollbackForTasks(alive);
  });
  const mountedTaskIds = createMemo<Set<number>>(
    () => {
      const list = tasks();
      const byId = taskById();
      const active = activeTaskId();
      const visited = new Set<number>(mruTaskIds());
      if (active !== null) visited.add(active);
      const pendingKeys = [...pendingCommands().keys()];
      const pendingTaskIds = new Set<number>();
      for (const k of pendingKeys) {
        const colon = k.indexOf(":");
        if (colon > 0) pendingTaskIds.add(Number(k.slice(0, colon)));
      }
      // 排队态(Queued)尚未分配 PTY,绝不挂载 <Terminal> 抢跑创建 PTY;
      // 后台自动派生的子 Worker(parent_task_id != null)仅在用户首次激活查看或带前端启动命令时按需挂载。
      const eligible = list.filter(
        (tk) =>
          tk.worker_phase !== "queued" &&
          (tk.parent_task_id == null || visited.has(tk.id) || pendingTaskIds.has(tk.id)),
      );
      const eligibleIds = new Set<number>(eligible.map((t) => t.id));
      if (eligible.length <= TERMINAL_MOUNT_CAP) {
        return eligibleIds;
      }
      const keep = new Set<number>();
      if (active !== null && eligibleIds.has(active)) {
        keep.add(active);
      }
      for (const tk of eligible) {
        if (pendingTaskIds.has(tk.id)) keep.add(tk.id);
      }
      for (const id of mruTaskIds()) {
        if (keep.size >= TERMINAL_MOUNT_CAP) break;
        const tk = byId.get(id);
        if (tk && tk.location.kind !== "Floating" && eligibleIds.has(id)) {
          keep.add(id);
        }
      }
      for (const tk of eligible) {
        if (keep.size >= TERMINAL_MOUNT_CAP) break;
        if (tk.location.kind !== "Floating") keep.add(tk.id);
      }
      return keep;
    },
    new Set<number>(),
    {
      equals: (a, b) => {
        if (a.size !== b.size) return false;
        for (const id of a) {
          if (!b.has(id)) return false;
        }
        return true;
      },
    },
  );

  // 单点同步后端 active_main:只要激活的是非浮窗任务即通知后端(memo 去重,避免 tasks_changed 高频重发)。
  const activeMainTaskId = createMemo<number | null>(() => {
    const tid = activeTaskId();
    if (tid === null) return null;
    const tk = taskById().get(tid);
    if (!tk || tk.location.kind === "Floating") return null;
    return tid;
  });
  createEffect(() => {
    const tid = activeMainTaskId();
    if (tid === null) return;
    ipc.setActiveTask(tid).catch((e) => console.warn("[main] setActiveTask failed", e));
  });

  // "离开期间某 agent 终端刚完成" 的待消费记录:taskId → terminalId(最近一次完成覆盖)。
  // agent_terminal_completed 事件在该 task 非当前激活时写入;切回该 task 时一次性消费,
  // 把焦点定位到那个终端(一个 task 多 agent 场景)。
  const [pendingFocusTermByTask, setPendingFocusTermByTask] = createSignal<Map<number, number>>(
    new Map(),
  );
  // 反查:terminalId 在 task tid 下属于哪个 slot(无则 null,如终端已关闭)。
  const slotOfTerminalInTask = (tid: number, termId: number): number | null => {
    const tk = tasks().find((t) => t.id === tid);
    if (!tk) return null;
    const map = slotToTerm();
    for (const s of collectSlots(tk.split_tree)) {
      if (map.get(slotKey(tid, s)) === termId) return s;
    }
    return null;
  };

  // 判定当前是否允许把键盘焦点自动交回主工作区终端(无模态遮挡、且焦点不在侧栏重命名/搜索等普通输入框内)
  const canAutoFocusWorkspaceTerminal = (): boolean => {
    if (
      paletteOpen() ||
      settingsOpen() ||
      promptPickerOpen() ||
      newTaskOpen() ||
      closeTarget() !== null ||
      diffCwd() !== null
    ) {
      return false;
    }
    if (document.querySelector('[role="dialog"][aria-modal="true"]')) {
      return false;
    }
    const ae = document.activeElement as HTMLElement | null;
    if (
      ae &&
      (ae.tagName === "INPUT" ||
        (ae.tagName === "TEXTAREA" && !ae.classList.contains("xterm-helper-textarea")) ||
        ae.isContentEditable)
    ) {
      return false;
    }
    return true;
  };

  let focusRetryTimer: ReturnType<typeof setTimeout> | null = null;
  onCleanup(() => {
    if (focusRetryTimer !== null) clearTimeout(focusRetryTimer);
  });

  const scheduleFocusTaskTerminal = (expectedTaskId: number, termId: number) => {
    // 非浮窗任务采用 visibility:visible 同步切层(无需等 display:none 重排),
    // 先立即同步落焦实现 0ms 首键响应,再留一帧 rAF 兜底(覆盖模态关闭/焦点迁移瞬态)。
    if (!disposed && activeTaskId() === expectedTaskId && !isActiveTaskInFloating()) {
      if (canAutoFocusWorkspaceTerminal()) {
        focusTerminal(termId);
      }
    }
    requestAnimationFrame(() => {
      if (disposed || activeTaskId() !== expectedTaskId || isActiveTaskInFloating()) return;
      if (!canAutoFocusWorkspaceTerminal()) return;
      focusTerminal(termId);
      if (focusRetryTimer !== null) clearTimeout(focusRetryTimer);
      focusRetryTimer = setTimeout(() => {
        focusRetryTimer = null;
        if (disposed || activeTaskId() !== expectedTaskId || isActiveTaskInFloating()) return;
        if (!canAutoFocusWorkspaceTerminal()) return;
        focusTerminal(termId);
      }, 40);
    });
  };

  const resolveReadyTermForTask = (tid: number): number | undefined => {
    const slot = activeSlotOf(tid);
    if (slot !== null) {
      const mapped = slotToTerm().get(slotKey(tid, slot));
      if (mapped !== undefined) return mapped;
    }
    const tk = taskById().get(tid);
    if (tk) {
      for (const s of collectSlots(tk.split_tree)) {
        const t2 = slotToTerm().get(slotKey(tid, s));
        if (t2 !== undefined) return t2;
      }
    }
    return undefined;
  };

  // 切换 task (点 sidebar / Cmd+1..9 / Mod+[/] / 新建任务) 时同步 activeTerminalId
  createEffect(() => {
    const tid = activeTaskId();
    if (tid === null) {
      setActiveTerminalId(null);
      return;
    }
    const termId = resolveReadyTermForTask(tid);
    // 切到新任务但其 slot→terminal 映射尚未就绪时,先清空避免下游误操作上一个
    // 任务的终端;Terminal onReady 回填后此 effect 重跑会写入正确值。
    if (termId !== undefined) setActiveTerminalId(termId);
    else setActiveTerminalId(null);
  });

  // 切换任务后自动把光标落入当前激活终端的 AI 输入框(用户无需再手动点一次终端区域)。
  // 若目标任务刚新建或从 LRU 池按需挂载(此刻 termId 尚未就绪),由下方 Terminal.onReady 接力完成回焦。
  createEffect<number | null>((prevTaskId) => {
    const tid = activeTaskId();
    if (tid === null || tid === prevTaskId) return tid;
    if (pendingFocusTermByTask().has(tid)) return tid;
    const termId = resolveReadyTermForTask(tid);
    if (termId !== undefined) {
      scheduleFocusTaskTerminal(tid, termId);
    }
    return tid;
  }, null);

  // 模态面板(设置 / 命令面板 / 新建任务 / 关闭确认 / Diff / PromptPicker)关闭后自动恢复当前终端输入框焦点
  createEffect<boolean>((wasModalOpen) => {
    const isModalOpen =
      paletteOpen() ||
      settingsOpen() ||
      promptPickerOpen() ||
      newTaskOpen() ||
      closeTarget() !== null ||
      diffCwd() !== null;
    if (wasModalOpen && !isModalOpen) {
      const tid = activeTaskId();
      if (tid !== null) {
        const termId = resolveReadyTermForTask(tid);
        if (termId !== undefined) {
          scheduleFocusTaskTerminal(tid, termId);
        }
      }
    }
    return isModalOpen;
  }, false);

  // 切回某 task 时:若它在"离开期间"有 agent 终端刚完成(未消费),把高亮外框 + 焦点
  // 都定位到那个终端。一次性消费(无论是否解析到 slot 都清掉,避免悬挂)。
  //   设 active slot + focus 都放到 rAF 里:切任务的 onActivate 会同步 setActiveSlot(null)
  //   清空高亮,而 Solid 在每个顶层 setter 后就 flush 本 effect —— 同步设会被随后的清空
  //   覆盖(光标走 rAF 不受影响,故曾出现"光标落了外框却没亮")。挪到下一帧既晚于那次
  //   清空,又等 display:none→block 布局就绪。
  createEffect(() => {
    const tid = activeTaskId();
    if (tid === null) return;
    const termId = pendingFocusTermByTask().get(tid);
    if (termId === undefined) return;
    const slot = slotOfTerminalInTask(tid, termId);
    setPendingFocusTermByTask((m) => {
      const n = new Map(m);
      n.delete(tid);
      return n;
    });
    if (slot === null) return; // 终端已关闭 / 映射未就绪 → 消费但不强切
    requestAnimationFrame(() => {
      if (activeTaskId() !== tid) return; // 这一帧内又切走了 → 放弃,别抢当前任务焦点
      setActiveSlotFor(tid, slot);
      focusTerminal(termId);
    });
  });

  // Custom Actions(A4)— shortcut 表,响应 keydown 即时触发
  const [actionsList, setActionsList] = createSignal<import("@vibeterm/ipc-types").ActionEntry[]>([]);
  const reloadActions = async () => {
    try {
      const f = await ipc.getActions();
      setActionsList(f.actions);
    } catch (e) {
      console.error("[main] getActions failed", e);
    }
  };

  // onMount 内 await 之后注册的 onCleanup 会被 Solid 丢弃(owner 已失效),
  // 故在同步上下文注册,监听句柄在 await 后逐个推入。
  let disposed = false;
  const unlisteners: (() => void)[] = [];
  const registerUnlisten = (off: () => void) => {
    if (disposed) off();
    else unlisteners.push(off);
  };
  onCleanup(() => {
    disposed = true;
    for (const off of unlisteners.splice(0)) off();
  });

  const cycleTask = (delta: number) => {
    const byId = taskById();
    const collapsed = collapsedParents();
    // 基于与侧栏一致的树状分组顺序切换,并跳过已折叠父工头旗下的隐藏子项
    const order = orderedTasks().filter((tk) => {
      const pid = tk.parent_task_id;
      return !(pid != null && pid !== tk.id && byId.has(pid) && collapsed.has(pid));
    });
    const idx = order.findIndex((t) => t.id === activeTaskId());
    if (idx < 0) return;
    const next = idx + delta;
    if (next >= 0 && next < order.length) setActiveTaskId(order[next].id);
  };

  // 一键跳到下一个待介入任务(waiting_input 优先,其次验证失败/文件冲突/stalled)
  const jumpAttentionTask = () => {
    const list = orderedTasks();
    if (list.length === 0) return;
    const curIdx = list.findIndex((t) => t.id === activeTaskId());
    const base = Math.max(0, curIdx);
    for (let step = 1; step <= list.length; step++) {
      const candidate = list[(base + step) % list.length];
      if (candidate && candidate.status === "waiting_input") {
        setActiveTaskId(candidate.id);
        return;
      }
    }
    for (let step = 1; step <= list.length; step++) {
      const candidate = list[(base + step) % list.length];
      if (candidate && isTaskAttention(candidate)) {
        setActiveTaskId(candidate.id);
        return;
      }
    }
  };

  // 在最近两个激活任务之间乒乓回跳
  const jumpLastTask = () => {
    const last = lastActiveTaskId();
    if (last === null || last === activeTaskId()) return;
    if (tasks().some((t) => t.id === last)) {
      setActiveTaskId(last);
    }
  };

  const toggleActiveSplitZoom = () => {
    const tid = activeTaskId();
    if (tid === null || isActiveTaskInFloating()) return;
    const tree = getSplitTree(tid);
    if (!tree || collectSlots(tree).length <= 1) return;
    const slot = resolveActiveSlot(tid);
    if (slot === null) return;
    setZoomedSlotByTask((m) => {
      const nx = new Map(m);
      if (nx.get(tid) === slot) nx.delete(tid);
      else nx.set(tid, slot);
      return nx;
    });
  };

  const focusActiveSplit = (dir: SplitDirection) => {
    const tid = activeTaskId();
    if (tid === null || isActiveTaskInFloating()) return;
    const tree = getSplitTree(tid);
    if (!tree) return;
    const curSlot = resolveActiveSlot(tid);
    if (curSlot === null) return;
    const nextSlot = findNeighborSlot(tree, curSlot, dir);
    if (nextSlot === null) return;
    clearZoomForTask(tid);
    setActiveSlotFor(tid, nextSlot);
    const termId = slotToTerm().get(slotKey(tid, nextSlot));
    if (termId !== undefined) {
      setActiveTerminalId(termId);
      requestAnimationFrame(() => focusTerminal(termId));
    }
  };

  // 全局快捷键 — 从 keybindings.toml 路由 (用户改 toml / 设置 UI 立刻生效).
  const globalDispatcher = createKeybindingDispatcher({
    command_palette: () => setPaletteOpen((v) => !v),
    new_task: () => handleCreateTask(),
    open_settings: () => setSettingsOpen(true),
    prompt_picker: () => setPromptPickerOpen(true),
    new_terminal: () => splitActive("h"),
    close_terminal: () => closeActiveSlot(),
    close_split: () => closeActiveSlot(),
    split_horizontal: () => splitActive("h"),
    split_vertical: () => splitActive("v"),
    focus_split_left: () => focusActiveSplit("left"),
    focus_split_right: () => focusActiveSplit("right"),
    focus_split_up: () => focusActiveSplit("up"),
    focus_split_down: () => focusActiveSplit("down"),
    toggle_split_zoom: () => toggleActiveSplitZoom(),
    next_task: () => cycleTask(1),
    prev_task: () => cycleTask(-1),
    jump_attention_task: () => jumpAttentionTask(),
    jump_last_task: () => jumpLastTask(),
  });

  const scheduleWriteCommand = (termId: number, cmd: string) => {
    // Windows PowerShell 冷启动较慢,多留 450ms 待 prompt 就绪再下发首条命令
    const delayMs = isWindowsPlatform() ? 450 : 150;
    const timer = setTimeout(() => {
      pendingTimers.delete(timer);
      ipc.writePty(termId, PTY_ENCODER.encode(cmd + "\r")).catch((e) =>
        console.error("[main] command send failed", e),
      );
    }, delayMs);
    pendingTimers.add(timer);
  };

  const queueOrWriteSlotCommand = (taskId: number, slotId: number, cmd: string) => {
    const key = slotKey(taskId, slotId);
    const existing = slotToTerm().get(key);
    if (existing !== undefined) {
      scheduleWriteCommand(existing, cmd);
      return;
    }
    setPendingCommands((m) => {
      const nx = new Map(m);
      nx.set(key, cmd);
      return nx;
    });
    const ready = slotToTerm().get(key);
    if (ready !== undefined) {
      consumePendingCommand(taskId, slotId, ready);
    }
  };

  // A4 Custom Actions 统一执行入口(快捷键 + 命令面板共用),完整处理 new_task 返回值。
  const runCustomAction = async (actionId: string) => {
    try {
      const res = await ipc.executeAction(actionId, activeTerminalId() ?? null);
      if (res.kind === "new_task") {
        if (res.command) {
          queueOrWriteSlotCommand(res.task_id, 0, res.command);
        }
        setActiveTaskId(res.task_id);
      }
    } catch (err) {
      console.error(`[main] executeAction(${actionId}) failed`, err);
    }
  };

  const onKey = (e: KeyboardEvent) => {
    // 快捷键录入期间完全放行,让录入框捕获按键且不触发任何全局动作
    if (isKeybindingRecording()) return;
    // 🔴 红线4:IME 组合态(中文/日文候选)下任何按键交给输入法,不驱动全局快捷键——
    // 子组件(palette 等)各自守门后事件仍会冒泡到 window,Esc 取消候选若不在这拦,
    // 会把整个面板关掉、输入全丢(7daf710 修的症状漏了这条冒泡路径)。
    if (e.isComposing || e.keyCode === 229) return;
    // custom action (A4 自定义快捷键):焦点在普通可编辑控件(任务重命名/对话框输入)时跳过,
    // 但放行终端的 xterm-helper-textarea,使自定义快捷键在终端聚焦时同样可用。
    const target = e.target as HTMLElement | null;
    const inEditable =
      !!target &&
      (target.tagName === "INPUT" ||
        (target.tagName === "TEXTAREA" && !target.classList.contains("xterm-helper-textarea")) ||
        target.isContentEditable);
    if (!inEditable && !e.repeat) {
      const a = actionsList().find((x) => x.shortcut && matchChord(e, x.shortcut));
      if (a) {
        e.preventDefault();
        e.stopImmediatePropagation();
        void runCustomAction(a.id);
        return;
      }
    }
    // keybindings.toml 命令
    if (globalDispatcher(e)) return;
    // Cmd+1..9 (macOS) / Ctrl+Alt+1..9 (Windows/Linux) 跳第 N 个任务:
    // 非 macOS 不用 Ctrl+1..9(避免拦截 Ctrl+3..7 PTY 控制字节)也不用 Alt+1..9(保留 readline),
    // 同时排除 AltGr 国际键盘修饰组合
    const isTaskSwitchMod = isMacPlatform()
      ? e.metaKey && !e.ctrlKey && !e.altKey && !e.shiftKey
      : e.ctrlKey && e.altKey && !e.metaKey && !e.shiftKey && !e.getModifierState?.("AltGraph");
    if (isTaskSwitchMod && !e.repeat && /^[1-9]$/.test(e.key)) {
      e.preventDefault();
      e.stopImmediatePropagation();
      const idx = parseInt(e.key, 10) - 1;
      const list = orderedTasks();
      if (list[idx]) setActiveTaskId(list[idx].id);
      return;
    }
    // 非 macOS:屏蔽 WebView2/Chromium 浏览器热键(刷新/打印/页内查找/历史前进后退);
    // 焦点在 .terminal-host 内时放行,让 Ctrl+R/P/F/G 与 F3/F5 直达 shell/TUI。
    const inTerminalHost = e.target instanceof Element && Boolean(e.target.closest(".terminal-host"));
    if (!inTerminalHost && isWebViewBrowserHotkey(e)) {
      e.preventDefault();
    }
  };
  // Escape 兜底留冒泡阶段,让嵌套对话框 / PromptRow / CatalogPopover 优先消费而不误关设置面板
  const onEscapeFallback = (e: KeyboardEvent) => {
    if (e.defaultPrevented || e.isComposing || e.keyCode === 229 || isKeybindingRecording()) return;
    if (e.key === "Escape") {
      setPaletteOpen(false);
      setSettingsOpen(false);
    }
  };
  window.addEventListener("keydown", onKey, true);
  window.addEventListener("keydown", onEscapeFallback);
  onCleanup(() => {
    window.removeEventListener("keydown", onKey, true);
    window.removeEventListener("keydown", onEscapeFallback);
  });

  const handleTasksChanged = (list: TaskDto[]) => {
    const prev = tasks();
    setTasks(list);
    setTasksLoaded(true);
    // slot 计数器跟随后端树:浮窗里分屏产生的新 slot 写回后,主窗计数器若不同步,
    // 主窗再分屏会撞 id —— 两个 pane 叠同一矩形、绑同一 PTY、删一个连删俩。
    let maxSlot = 0;
    for (const tk of list) {
      for (const s of collectSlots(tk.split_tree)) {
        if (s > maxSlot) maxSlot = s;
      }
    }
    bumpSlotIdAtLeast(maxSlot);
    // 清扫已关闭任务的本地 Map 残留(task id 不复用,残留无错误表现但缓慢泄漏)
    const aliveIds = new Set(list.map((t) => t.id));
    const sweepByTaskId = <V,>(m: Map<number, V>): Map<number, V> => {
      if (![...m.keys()].some((k) => !aliveIds.has(k))) return m;
      const nx = new Map(m);
      for (const k of nx.keys()) if (!aliveIds.has(k)) nx.delete(k);
      return nx;
    };
    const sweepByTaskKey = <V,>(m: Map<string, V>): Map<string, V> => {
      const dead = [...m.keys()].filter(
        (k) => !aliveIds.has(parseInt(k.split(":")[0], 10)),
      );
      if (dead.length === 0) return m;
      const nx = new Map(m);
      for (const k of dead) nx.delete(k);
      return nx;
    };
    setActiveSlotByTask(sweepByTaskId);
    setPendingFocusTermByTask(sweepByTaskId);
    setSlotToTerm(sweepByTaskKey);
    setPendingCommands(sweepByTaskKey);
    // 用户反馈:关闭浮窗后该任务应回到主右侧 — 探测任意 task
    // 由 Floating 转出(关浮窗)→ 自动 setActive 那个 task。
    // (与 "工作区保持原状" 微妙冲突,以用户需求为准)
    const justReturned = prev.find((p) => {
      if (p.location.kind !== "Floating") return false;
      const now = list.find((t) => t.id === p.id);
      return !!now && now.location.kind !== "Floating";
    });
    if (justReturned) {
      setActiveTaskId(justReturned.id);
    }
    // 若激活任务不在了,fallback 到第一个
    const aid = activeTaskId();
    if (aid !== null && !list.find((t) => t.id === aid)) {
      setActiveTaskId(list.length > 0 ? list[0].id : null);
    }
  };

  const handleWindowAction = (action: string) => {
    resetDoubleTap();
    if (isKeybindingRecording()) return;
    switch (action) {
      case "edit_copy": performEditCopy(); break;
      case "edit_select_all": performSelectAll(); break;
      case "find_in_terminal": performFindInTerminal(); break;
      case "split_horizontal": splitActive("h"); break;
      case "split_vertical": splitActive("v"); break;
      case "new_terminal": splitActive("h"); break;
      case "close_terminal": closeActiveSlot(); break;
      default:
        console.warn("unknown window action", action);
    }
  };

  const handleGlobalAction = (action: string) => {
    resetDoubleTap();
    if (isKeybindingRecording()) return;
    switch (action) {
      case "command_palette": setPaletteOpen((v) => !v); break;
      case "new_task": handleCreateTask(); break;
      case "split_horizontal": splitActive("h"); break;
      case "split_vertical": splitActive("v"); break;
      case "close_terminal": closeActiveSlot(); break;
      case "new_terminal": splitActive("h"); break; // 简化:新建终端 = 水平分屏
      case "find_in_terminal": performFindInTerminal(); break;
      case "next_task":
        cycleTask(1);
        break;
      case "prev_task":
        cycleTask(-1);
        break;
      case "open_settings":
        setSettingsOpen(true);
        break;
      case "switch_theme":
        setSettingsInitialTab("theme");
        setSettingsOpen(true);
        break;
      case "open_shortcuts":
        setSettingsInitialTab("keys");
        setSettingsOpen(true);
        break;
      case "open_tips":
        setSettingsInitialTab("tips");
        setSettingsOpen(true);
        break;
      case "jump_attention_task":
        jumpAttentionTask();
        break;
      case "jump_last_task":
        jumpLastTask();
        break;
      case "check_update":
        setSettingsInitialTab("update");
        setSettingsOpen(true);
        break;
      default:
        console.warn("unknown global action", action);
    }
  };

  const handleNotifyFocus = (taskId: number) => {
    if (tasks().some((t) => t.id === taskId)) {
      setActiveTaskId(taskId);
    }
  };

  const handleAgentDone = ({ task_id, terminal_id }: { task_id: number; terminal_id: number }) => {
    if (activeTaskId() === task_id) return;
    setPendingFocusTermByTask((m) => {
      const n = new Map(m);
      n.set(task_id, terminal_id);
      return n;
    });
  };

  // 启动:尽早注册事件监听 + 加载主题/快捷键/任务;通知权限申请与 AI CLI 检测放后台不阻塞启动。
  onMount(async () => {
    // 先并行挂事件监听与 keybindings/actions,避免 listTasks() 后漏掉事件或快捷键延迟响应
    const listenersReady = Promise.all([
      ipc.onTasksChanged(handleTasksChanged).then(registerUnlisten),
      ipc
        .onThemeChanged((th) => {
          themeMod.applyShellTheme(th);
          setCurrentTheme(th);
        })
        .then(registerUnlisten),
      ipc.onGlobalAction(handleGlobalAction).then(registerUnlisten),
      ipc.onWindowAction(handleWindowAction).then(registerUnlisten),
      ipc.onActionsChanged(reloadActions).then(registerUnlisten),
      ipc.onNotificationFocusTarget(handleNotifyFocus).then(registerUnlisten),
      ipc
        .onNotificationPlaySound((sound) => {
          playNotifySound(sound).catch((e) => console.warn("[main] play notify sound failed", e));
        })
        .then(registerUnlisten),
      ipc.onAgentTerminalCompleted(handleAgentDone).then(registerUnlisten),
      ipc
        .onTerminalExited(({ terminal_id }) => {
          setSlotToTerm((m) => {
            let changed = false;
            const nx = new Map(m);
            for (const [k, v] of m.entries()) {
              if (v === terminal_id) {
                nx.delete(k);
                changed = true;
              }
            }
            return changed ? nx : m;
          });
        })
        .then(registerUnlisten),
    ]).catch((e) => console.error("[main] event listener setup failed", e));

    void initKeybindings();
    void reloadActions();

    // 后台申请通知权限(不阻塞启动与事件注册):macOS 不会自动申请,用户从不进「设置→通知」点按钮就永远收不到横幅。
    // 仅在尚未授权时申请(default 弹系统框;已 denied 则 request 直接返回、不打扰)。
    void (async () => {
      try {
        if ((await ipc.notifyPermission()) !== "granted") {
          await ipc.requestNotifyPermission();
        }
      } catch (e) {
        console.error("[main] notify permission request failed", e);
      }
    })();

    // 后台 AI CLI 检测(首启动 banner,不阻塞启动)
    void (async () => {
      try {
        const clis = await ipc.detectAiClis();
        const missing = clis.filter((c) => !c.installed).map((c) => c.name);
        // 仅当全部缺失时显示 banner
        if (missing.length === clis.length) {
          setMissingClis(missing);
        }
      } catch (e) {
        console.error("[main] detect_ai_clis failed", e);
      }
    })();

    // G5:先载入 scrollback 快照(必须早于任何终端 mount 调 takeScrollback),再起自动保存。
    await loadSavedScrollback();
    startScrollbackAutosave();

    try {
      const cfg = await ipc.getConfig();
      const th = await ipc.getTheme(cfg.active_theme);
      themeMod.applyShellTheme(th);
      setCurrentTheme(th);

      // 自动检查更新(可在设置关闭)。updater 插件 check() 只拉 latest.json 比对版本:
      // 不上传、零遥测、不自动下载安装。发现新版只在设置按钮显示角标;安装永远是用户手动点。
      if (cfg.auto_check_updates) {
        checkUpdate()
          .then((u) => {
            setUpdateAvailable(u !== null);
            if (u) void u.close().catch(() => {});
          })
          .catch((e) => console.error("[main] auto update check failed", e));
      }
    } catch (e) {
      console.error("[main] config/theme load failed", e);
    }

    await listenersReady;

    try {
      const list = await ipc.listTasks();
      setTasks(list);
      setTasksLoaded(true);
      // 后端 task 已带 split_tree 字段(老 tasks.json 也走 #[serde(default)]);
      // 同步 frontend 的 newSlotId 计数器,避免新 slot id 冲突
      let maxSlot = 0;
      for (const tk of list) {
        for (const s of collectSlots(tk.split_tree)) {
          if (s > maxSlot) maxSlot = s;
        }
      }
      bumpSlotIdAtLeast(maxSlot);
      // 延迟 setActiveTaskId 让 Tauri Channel bridge 完全就绪 — 否则首次
      // 自动 mount Terminal 会与 Channel 注册时序竞争,导致 PTY 输出永远不到 xterm。
      // 手动切换任务时无此问题(那时 bridge 已暖)
      if (list.length > 0 && activeTaskId() === null) {
        // 启动时恢复上次激活的 task;后端没记或 id 已删 → 用 order[0]
        let restored: number | null = null;
        try {
          restored = await ipc.getActiveTask();
        } catch (e) {
          console.warn("[main] get_active_task failed", e);
        }
        const valid = restored !== null && list.some((t) => t.id === restored);
        setActiveTaskId(valid ? restored! : list[0].id);
      }
    } catch (e) {
      console.error("[main] list_tasks failed", e);
    }
  });

  // splitTree 读自 task.split_tree(后端 source of truth)。
  // 写入走 ipc.setTaskSplitTree → 后端持久化 → tasks_changed event 同步两窗。
  const getSplitTree = (taskId: number): SplitNode | undefined =>
    tasks().find((t) => t.id === taskId)?.split_tree;
  const writeSplitTree = (taskId: number, tree: SplitNode) => {
    // 乐观更新本地树:快速连续分屏/关屏不再基于陈旧快照互相覆盖
    // (第二次操作读到第一次的结果;后端 tasks_changed 到达后仍以后端为准)。
    setTasks((prev) =>
      prev.map((t) => (t.id === taskId ? { ...t, split_tree: tree } : t)),
    );
    ipc.setTaskSplitTree(taskId, tree).catch((e) =>
      console.error("[main] setTaskSplitTree failed", e),
    );
  };

  const [newTaskOpen, setNewTaskOpen] = createSignal(false);
  const [newTaskPrefill, setNewTaskPrefill] = createSignal<{ name: string; cwd: string } | null>(
    null,
  );
  const [sidebarDragOver, setSidebarDragOver] = createSignal(false);
  const [closeTarget, setCloseTarget] = createSignal<TaskDto | null>(null);
  let sidebarEl: HTMLElement | undefined;

  // Cmd+N / 侧栏 + 按钮 / 命令面板 → 弹模态(macOS WKWebView 禁用 prompt())
  const handleCreateTask = () => {
    setNewTaskPrefill(null);
    setNewTaskOpen(true);
  };

  const closeNewTaskDialog = () => {
    setNewTaskOpen(false);
    setNewTaskPrefill(null);
  };

  const submitNewTask = async (
    name: string,
    cwd: string | null,
    worktree: import("@vibeterm/ipc-types").WorktreeRef | null,
  ) => {
    const task = await ipc.createTask({ name, cwd, worktree });
    setActiveTaskId(task.id);
    closeNewTaskDialog();
    // 后端 create_task 已带 split_tree=Leaf(0) 默认;不需要再 ensure
  };

  // 将文件夹拖入左侧任务列表(或已打开的新建任务对话框)→ 自动弹出新建任务框并填好文件夹名与路径
  onMount(() => {
    let disposed = false;
    let unlistenDrop: UnlistenFn | null = null;
    const hitRect = (el: Element | null | undefined, x: number, y: number): boolean => {
      if (!el) return false;
      const r = el.getBoundingClientRect();
      return r.width > 0 && r.height > 0 && x >= r.left && x <= r.right && y >= r.top && y <= r.bottom;
    };
    const onSidebarDragDrop: Parameters<ReturnType<typeof getCurrentWebview>["onDragDropEvent"]>[0] = (
      event,
    ) => {
      if (disposed) return;
      const payload = event.payload;
      if (payload.type === "leave") {
        setSidebarDragOver(false);
        return;
      }
      // 设置面板 / 关闭确认 / 命令面板 / 提示词面板打开时不响应侧栏文件夹拖放
      if (settingsOpen() || closeTarget() !== null || paletteOpen() || promptPickerOpen()) {
        setSidebarDragOver(false);
        return;
      }
      const scale = isWindowsPlatform() ? window.devicePixelRatio || 1 : 1;
      const x = payload.position.x / scale;
      const y = payload.position.y / scale;
      const inSidebar = hitRect(sidebarEl, x, y);
      const isDialogOpen = newTaskOpen();
      const dialogEl = isDialogOpen
        ? document.querySelector('[data-testid="new-task-dialog"]')
        : null;
      const inNewTaskDialog = hitRect(dialogEl, x, y);

      if (payload.type === "enter" || payload.type === "over") {
        setSidebarDragOver(inSidebar && !isDialogOpen);
        return;
      }
      if (payload.type === "drop") {
        setSidebarDragOver(false);
        if (!inSidebar && !inNewTaskDialog) return;
        const paths = payload.paths ?? [];
        if (paths.length === 0) return;
        void ipc
          .resolveDroppedFolder(paths)
          .then((info) => {
            if (!disposed && info) {
              setNewTaskPrefill({ name: info.name, cwd: info.path });
              setNewTaskOpen(true);
            }
          })
          .catch((e) => console.warn("[main] resolveDroppedFolder failed", e));
      }
    };
    void getCurrentWebview()
      .onDragDropEvent(onSidebarDragDrop)
      .then((fn) => {
        if (disposed) {
          fn();
        } else {
          unlistenDrop = fn;
        }
      })
      .catch((e) => console.warn("[main] sidebar drag-drop subscribe failed", e));

    onCleanup(() => {
      disposed = true;
      unlistenDrop?.();
      unlistenDrop = null;
    });
  });

  // G6:应用布局模板 —— 创建任务 + 按 panes 构建分屏树 + 登记各 pane 启动命令(onReady 消费)。
  // 链式模型:pane[0]=根 leaf(slot 0,复用 create_task 默认),后续每个把上一个按其方向劈开。
  const applyLayout = async (tpl: LayoutTemplate) => {
    const buildCmd = (p: { command?: string | null; cwd?: string | null }): string | null => {
      const cwd = p.cwd?.trim() || null;
      const cmd = p.command?.trim() || null;
      if (!cwd && !cmd) return null;
      if (!cwd) return cmd;
      if (isWindowsPlatform()) {
        const cdCmd = `Set-Location -LiteralPath ${shellQuoteOne(cwd)}`;
        return cmd ? `${cdCmd}; if ($?) { ${cmd} }` : cdCmd;
      }
      const cdCmd = `cd ${shellQuoteOne(cwd)}`;
      return cmd ? `${cdCmd} && ${cmd}` : cdCmd;
    };
    try {
      const task = await ipc.createTask({ name: tpl.name, cwd: tpl.cwd ?? null, worktree: null });
      const panes = tpl.panes.length > 0 ? tpl.panes : [{ command: null }];
      let tree: SplitNode = singleLeaf(0);
      const cmdBySlot = new Map<string, string>();
      let prevSlot = 0;
      const c0 = buildCmd(panes[0]);
      if (c0) cmdBySlot.set(slotKey(task.id, 0), c0);
      for (let i = 1; i < panes.length; i++) {
        const orient = panes[i].split === "v" ? "v" : "h";
        const r = splitLeaf(tree, prevSlot, orient);
        tree = r.root;
        const c = buildCmd(panes[i]);
        if (c) cmdBySlot.set(slotKey(task.id, r.newSlot), c);
        prevSlot = r.newSlot;
      }
      setPendingCommands((m) => {
        const nx = new Map(m);
        for (const [k, v] of cmdBySlot) nx.set(k, v);
        return nx;
      });
      // 若 slot 0 的 Terminal 在 createTask → pendingCommands 窗口内已就绪,直接补发
      const existingTerm0 = slotToTerm().get(slotKey(task.id, 0));
      if (existingTerm0 !== undefined) {
        consumePendingCommand(task.id, 0, existingTerm0);
      }
      setActiveTaskId(task.id);
      writeSplitTree(task.id, tree);
    } catch (e) {
      console.error("[main] applyLayout failed", e);
    }
  };

  // 解析当前任务/终端的工作目录:task.cwd 为空时回退查当前活跃终端的实时 cwd
  const resolveActiveCwd = async (): Promise<string | null> => {
    const tkCwd = activeTask()?.cwd;
    if (tkCwd) return tkCwd;
    const tid = activeTerminalId();
    if (tid === null) return null;
    try {
      return await ipc.getTerminalCwd(tid);
    } catch (e) {
      console.warn("[main] getTerminalCwd failed", e);
      return null;
    }
  };

  // 在指定任务里劈一个新 pane 并登记其启动命令(onReady 时发送)。复用 G6 的 pendingCommands 机制。
  const spawnPaneWithCommand = (taskId: number, command: string) => {
    const tree = getSplitTree(taskId);
    if (!tree) return;
    const slot = resolveActiveSlot(taskId);
    if (slot === null) return;
    const { root, newSlot } = splitLeaf(tree, slot, "h");
    setPendingCommands((m) => {
      const nx = new Map(m);
      nx.set(slotKey(taskId, newSlot), command);
      return nx;
    });
    writeSplitTree(taskId, root);
    setActiveSlotFor(taskId, newSlot);
  };

  const openDiff = async () => {
    setPaletteOpen(false);
    const cwd = await resolveActiveCwd();
    if (!disposed && cwd) setDiffCwd(cwd);
  };

  // Y1–Y3:恢复当前任务的 agent 会话 —— 只读嗅探 session_id 构造 resume 命令,
  // 开一个新 pane 跑它。用户手动触发,无 hook、无自动执行。
  const resumeAgent = async () => {
    const tk = activeTask();
    if (!tk) return;
    const cwd = await resolveActiveCwd();
    if (!cwd) return;
    try {
      const info = await ipc.agentResumeCommand(cwd, tk.agent_kind ?? null);
      if (info) spawnPaneWithCommand(tk.id, info.command);
      else console.warn("[main] no resumable agent session for", cwd);
    } catch (e) {
      console.error("[main] resumeAgent failed", e);
    }
  };

  // 终端首次就绪时,若该 slot 有待发送的布局启动命令则发一次(150ms 让 shell rc 就位后再发)。
  const consumePendingCommand = (taskId: number, slotId: number, termId: number) => {
    const key = slotKey(taskId, slotId);
    const cmd = pendingCommands().get(key);
    if (cmd === undefined) return;
    setPendingCommands((m) => {
      const nx = new Map(m);
      nx.delete(key);
      return nx;
    });
    scheduleWriteCommand(termId, cmd);
  };

  // 关闭确认 — 可选同时 git worktree remove(+ force 若 dirty)
  const confirmCloseTask = async (removeWorktree: boolean, force: boolean) => {
    const tgt = closeTarget();
    setCloseTarget(null);
    if (!tgt) return;
    try {
      // 先 closeTask 终止终端进程释放目录句柄(Windows NTFS 下活 ConPTY 进程持有 cwd 句柄会锁死 worktree 删除)
      await ipc.closeTask(tgt.id);
    } catch (e) {
      console.error("[main] close_task failed", e);
      return;
    }
    if (removeWorktree && tgt.worktree) {
      const wt = tgt.worktree;
      const removeOnce = () => ipc.gitRemoveWorktree(wt.repo_path, wt.worktree_path, force);
      if (isWindowsPlatform()) {
        await new Promise((r) => setTimeout(r, 120));
      }
      try {
        await removeOnce();
      } catch (e) {
        if (isWindowsPlatform()) {
          // ConPTY 进程退出后 NTFS 目录句柄释放偶有延迟,稍等后重试一次
          await new Promise((r) => setTimeout(r, 250));
          try {
            await removeOnce();
            return;
          } catch (retryErr) {
            console.error("[main] git_remove_worktree retry failed", retryErr);
            return;
          }
        }
        console.error("[main] git_remove_worktree failed", e);
      }
    }
  };

  // 分屏 / 关闭分屏
  // 任务持久挂载后,onReady 只在首次 mount 触发,切换任务时 activeSlot 不会自动重置。
  // 这里加 fallback:slot 为空 → 取活跃任务树的第一片叶子,让按钮在切换后立即可用。
  const resolveActiveSlot = (tid: number): number | null => {
    const tree = getSplitTree(tid);
    if (!tree) return null;
    const slots = collectSlots(tree);
    const explicit = activeSlot();
    if (explicit !== null && slots.includes(explicit)) return explicit;
    return slots[0] ?? null;
  };

  const splitActive = (orientation: "h" | "v") => {
    const tid = activeTaskId();
    if (tid === null) return;
    // 任务在浮窗中:主窗只是占位,分屏会凭空往浮窗里塞 pane
    // (工具栏按钮已隐藏,但快捷键/菜单仍路由到这里)
    if (isActiveTaskInFloating()) return;
    const tree = getSplitTree(tid);
    if (!tree) return;
    const slot = resolveActiveSlot(tid);
    if (slot === null) return;
    clearZoomForTask(tid);
    const parentTermId = slotToTerm().get(slotKey(tid, slot));
    const { root, newSlot } = splitLeaf(tree, slot, orientation);
    if (parentTermId !== undefined) {
      inheritedCwdPromises.set(
        slotKey(tid, newSlot),
        ipc.getTerminalCwd(parentTermId).catch(() => null),
      );
    }
    writeSplitTree(tid, root);
    setActiveSlot(newSlot);
  };

  const closeActiveSlot = () => {
    const tid = activeTaskId();
    if (tid === null) return;
    // 任务在浮窗中:resolveActiveSlot 会 fallback 到 slots[0],在主窗按
    // close_terminal 会静默杀掉浮窗里正在用的第一个 pane 连同 PTY
    if (isActiveTaskInFloating()) return;
    clearZoomForTask(tid);
    const tree = getSplitTree(tid);
    if (!tree) return;
    const slot = resolveActiveSlot(tid);
    if (slot === null) return;
    const next = removeLeaf(tree, slot);
    const finalTree = next ?? singleLeaf(newSlotId());
    writeSplitTree(tid, finalTree);
    // 关闭对应 PTY
    const key = slotKey(tid, slot);
    const map = slotToTerm();
    const term = map.get(key);
    if (term !== undefined) {
      ipc.closePty(term).catch(console.error);
      setSlotToTerm((m) => {
        const nx = new Map(m);
        nx.delete(key);
        return nx;
      });
    }
    setActiveSlot(null);
  };

  const activeTask = () => tasks().find((t) => t.id === activeTaskId());
  const isActiveTaskInFloating = () =>
    activeTask()?.location.kind === "Floating";

  // 关键:用稳定的 id 数组 key <For>,避免后端 tasks_changed 给来的全新对象
  // 引起整列 row 重 mount → Terminal 重 spawn → 计数无限增长。
  // equals 自定义为逐元素比较,id 集合不变时返回 same → 不重渲染。
  const taskIds = createMemo<number[]>(
    () => tasks().map((t) => t.id),
    [],
    {
      equals: (a, b) =>
        a.length === b.length && a.every((v, i) => v === b[i]),
    },
  );

  // 默认即用户手动拖拽序(reorderTasks 已存),不再做"按 urgency 自动排"
  const displayedTasks = () => tasks();

  return (
    <div
      style={{
        display: "flex",
        "flex-direction": "column",
        height: "100vh",
        background: "var(--color-bg)",
        color: "var(--color-text)",
        "font-family": "var(--font-sans)",
      }}
    >
      <Titlebar
        left={<strong style={{ "font-size": "12px", "font-weight": 600 }}>VibeTerm</strong>}
        right={
          <div style={{ display: "flex", "align-items": "center", gap: "2px" }}>
            <button
              type="button"
              class="vt-icon-btn"
              data-testid="tips-btn"
              onClick={() => {
                setSettingsInitialTab("tips");
                setSettingsOpen(true);
              }}
              title={t("settings.tab.tips")}
            >
              <CircleHelp size={14} strokeWidth={1.65} />
            </button>
            <button
              type="button"
              class="vt-icon-btn"
              data-testid="settings-btn"
              onClick={() => setSettingsOpen(true)}
              title={t("tooltip.settings", { key: chordHint("open_settings", "Mod+,", "Mod+,") })}
              style={{ position: "relative" }}
            >
              <SettingsIcon size={14} strokeWidth={1.65} />
              {/* 有新版可用 → 右上角 accent 小圆点(静默提示,点进设置·更新页查看) */}
              <Show when={updateAvailable()}>
                <span
                  data-testid="update-badge"
                  aria-label="update available"
                  style={{
                    position: "absolute",
                    top: "3px",
                    right: "3px",
                    width: "6px",
                    height: "6px",
                    "border-radius": "50%",
                    background: "var(--color-accent)",
                  }}
                />
              </Show>
            </button>
          </div>
        }
      />
      {/* AI CLI 缺失 banner */}
      <Show when={missingClis().length > 0 && !cliBannerDismissed()}>
        <div
          data-testid="cli-banner"
          style={{
            background: "var(--color-status-waiting)",
            color: "var(--color-bg)",
            padding: "6px 12px",
            "font-size": "12px",
            display: "flex",
            "align-items": "center",
            "justify-content": "space-between",
          }}
        >
          <span>{t("banner.cli_missing", { list: missingClis().join(" / ") })}</span>
          <button
            data-testid="cli-banner-dismiss"
            onClick={() => setCliBannerDismissed(true)}
            style={{
              background: "transparent",
              border: "1px solid var(--color-bg)",
              color: "var(--color-bg)",
              padding: "2px 6px",
              "border-radius": "3px",
              cursor: "pointer",
              display: "flex",
              "align-items": "center",
            }}
          >
            <X size={12} />
          </button>
        </div>
      </Show>
      <div
        style={{
          display: "grid",
          "grid-template-columns": `${sidebarWidth()}px 1px 1fr`,
          // 行高钉死为容器高度:隐式行默认 auto 会随侧栏任务数长高、撑破视口
          "grid-template-rows": "minmax(0, 1fr)",
          flex: 1,
          "min-height": 0,
        }}
      >
      {/* 左侧任务列表 + header */}
      <aside
        ref={sidebarEl}
        data-testid="task-sidebar"
        data-drop-active={sidebarDragOver() ? "true" : undefined}
        style={{
          background: "var(--color-surface)",
          // border-right 删了 — resizer 自己画 1px 中线, 不再画两条
          display: "flex",
          "flex-direction": "column",
          "min-height": 0,
          outline: sidebarDragOver() ? "1.5px dashed var(--color-accent)" : undefined,
          "outline-offset": "-3px",
        }}
      >
        <div
          style={{
            height: "34px",
            padding: "0 12px",
            "box-sizing": "border-box",
            "border-bottom": "1px solid var(--color-border)",
            "flex-shrink": 0,
            display: "flex",
            "align-items": "center",
            "justify-content": "space-between",
          }}
        >
          <span style={{ "font-size": "12px", "font-weight": 500, color: "var(--color-text-2)" }}>{t("sidebar.tasks")}</span>
          <div style={{ display: "flex", gap: "4px", "align-items": "center" }}>
            {/* 设置按钮已搬到 Titlebar 右侧;此处新建任务改为安静无框图标按钮,悬停柔和亮起 */}
            <button
              type="button"
              class="vt-icon-btn"
              data-testid="task-create-btn"
              onClick={handleCreateTask}
              title={t("tooltip.new_task", { key: chordHint("new_task", "Mod+N", "Ctrl+Shift+N") })}
              style={{ padding: "4px" }}
            >
              <Plus size={14} strokeWidth={1.75} />
            </button>
          </div>
        </div>
        <div style={{ flex: "1", "min-height": 0, "min-width": 0, overflow: "hidden" }}>
          <TaskList
            tasks={displayedTasks()}
            activeTaskId={activeTaskId()}
            collapsedParents={collapsedParents()}
            onToggleCollapse={toggleCollapsedParent}
            onActivate={(id) => {
              const wasSame = activeTaskId() === id;
              setActiveTaskId(id);
              setActiveSlot(null);
              if (wasSame) {
                const termId = resolveReadyTermForTask(id);
                if (termId !== undefined) {
                  scheduleFocusTaskTerminal(id, termId);
                }
              }
            }}
            onRequestClose={(task) => {
              // 关闭确认开关(设置·终端):关掉则直接关任务、保留 worktree
              if (shouldConfirmCloseTask()) {
                setCloseTarget(task);
                return;
              }
              ipc.closeTask(task.id).catch((e) => console.error("[main] close_task failed", e));
            }}
            onReorder={(newOrder) => {
              void ipc.reorderTasks(newOrder).catch((e) => {
                console.error("[main] reorderTasks failed", e);
              });
            }}
          />
        </div>
      </aside>

      {/* Resizer — grid 占 1px(线本体), 拖动 4px 命中区由 absolute overlay 提供.
          这样 sidebar 右缘紧贴竖线, workspace 左缘紧贴竖线, 任何 splitter 横线都能顶到. */}
      <div
        data-testid="sidebar-resizer"
        style={{
          background: "var(--color-border)",
          position: "relative",
          display: "block",
          "user-select": "none",
        }}
      >
        <div
          onMouseDown={startSidebarDrag}
          title={t("tooltip.resize_sidebar")}
          style={{
            position: "absolute",
            left: "-2px",
            right: "-2px",
            top: 0,
            bottom: 0,
            cursor: "col-resize",
            "z-index": 5,
          }}
        />
      </div>

      {/* 右侧工作区 —— 每个非浮窗任务的 SplitView 常驻挂载,切换任务只切 display
         (修 task switch 时 Terminal unmount → closePty 杀掉正在跑的 PTY 的 bug) */}
      <main style={{ display: "flex", "flex-direction": "column", "min-width": 0, position: "relative" }}>
        <Show when={activeTask() && !isActiveTaskInFloating()}>
          <div
            style={{
              display: "flex",
              background: "var(--color-surface)",
              "border-bottom": "1px solid var(--color-border)",
              height: "34px",
              "box-sizing": "border-box",
              "flex-shrink": 0,
              "align-items": "center",
              padding: "0 12px",
              gap: "2px",
            }}
          >
            <StatusBar activeTerminalId={activeTerminalId()} activeTask={activeTask() ?? null} />
            <div style={{ flex: 1, "min-width": 0 }} />
            <Show
              when={(() => {
                const tid = activeTaskId();
                const tr = tid !== null ? getSplitTree(tid) : undefined;
                return tr !== undefined && collectSlots(tr).length > 1;
              })()}
            >
              <button
                type="button"
                class="vt-icon-btn"
                data-testid="split-zoom-btn"
                data-active={
                  activeTaskId() !== null && zoomedSlotOf(activeTaskId()!) !== null
                    ? "true"
                    : undefined
                }
                onClick={() => toggleActiveSplitZoom()}
                title={t("tooltip.split_zoom", {
                  key: chordHint("toggle_split_zoom", "Mod+Shift+Enter", "Ctrl+Shift+Enter"),
                })}
              >
                {activeTaskId() !== null && zoomedSlotOf(activeTaskId()!) !== null ? (
                  <Minimize2 size={13.5} strokeWidth={1.65} />
                ) : (
                  <Maximize2 size={13.5} strokeWidth={1.65} />
                )}
              </button>
            </Show>
            <button
              type="button"
              class="vt-icon-btn"
              data-testid="split-h-btn"
              onClick={() => splitActive("h")}
              title={t("tooltip.split_h", { key: chordHint("split_horizontal", "Mod+D", "Ctrl+Shift+D") })}
            >
              <SplitSquareHorizontal size={13.5} strokeWidth={1.65} />
            </button>
            <button
              type="button"
              class="vt-icon-btn"
              data-testid="split-v-btn"
              onClick={() => splitActive("v")}
              title={t("tooltip.split_v", { key: chordHint("split_vertical", "Mod+Shift+D", "Ctrl+Alt+D") })}
            >
              <SplitSquareVertical size={13.5} strokeWidth={1.65} />
            </button>
            <button
              type="button"
              class="vt-icon-btn"
              data-testid="split-close-btn"
              onClick={closeActiveSlot}
              title={t("tooltip.close_slot", { key: chordHint("close_terminal", "Mod+W", "Ctrl+Shift+W") })}
            >
              <X size={13.5} strokeWidth={1.65} />
            </button>
          </div>
        </Show>

        {/* 终端工作区:SplitView 常驻 DOM,仅当前非浮窗任务可见。 */}
        <div
          data-testid="workspace"
          style={{
            flex: 1,
            "min-height": 0,
            position: "relative",
            overflow: "hidden",
          }}
        >
          <For each={taskIds()}>
            {(taskId) => {
              const taskOf = () => taskById().get(taskId);
              const isFloating = () => taskOf()?.location.kind === "Floating";
              // 浮窗化时保留挂载; >12 个并发任务时按 MRU 仅挂载活跃与最近访问的 12 个 XTerm 实例,
              // 淘汰的隐藏视图通过 detachTerminal 释放前端缓冲与监听,Rust 侧 PTY 继续无头运行。
              const visible = () =>
                activeTaskId() === taskId && !isFloating();
              const shouldMountTerminal = () => mountedTaskIds().has(taskId);
              return (
                <Show when={getSplitTree(taskId)}>
                  {(tree) => (
                    <div
                      data-testid={`task-pane-${taskId}`}
                      data-task-active={visible() ? "true" : "false"}
                      data-task-status={taskOf()?.status ?? "unknown"}
                      style={{
                        position: "absolute",
                        inset: 0,
                        // 浮窗化任务用 display:none 让出主窗 GPU 预算;主工作区任务常驻排版层
                        // (visibility + z-index + contain:strict),消除 display:none 导致的 0×0 塌陷、
                        // 滚动条归零与冷重建闪烁,切换任务如切浏览器标签般单帧到位。
                        display: isFloating() ? "none" : "block",
                        visibility: visible() ? "visible" : "hidden",
                        "pointer-events": visible() ? "auto" : "none",
                        "z-index": visible() ? 1 : 0,
                        contain: "strict",
                      }}
                    >
                      <Show
                        when={shouldMountTerminal()}
                        fallback={
                          <Show when={taskOf()?.worker_phase === "queued"}>
                            <div
                              data-testid={`task-queued-placeholder-${taskId}`}
                              style={{
                                height: "100%",
                                display: "flex",
                                "flex-direction": "column",
                                "align-items": "center",
                                "justify-content": "center",
                                gap: "8px",
                                color: "var(--color-text-2)",
                                "font-size": "13px",
                              }}
                            >
                              <span>{taskOf()?.status_pill ?? "queued"}</span>
                            </div>
                          </Show>
                        }
                      >
                      <div style={{ "min-height": 0, position: "relative", height: "100%" }}>
                      <SplitView
                        node={tree()}
                        zoomedSlotId={zoomedSlotOf(taskId)}
                        onRatiosChange={(path, ratios) => {
                          const cur = getSplitTree(taskId);
                          if (!cur) return;
                          writeSplitTree(taskId, setRatiosAt(cur, path, ratios));
                        }}
                        renderLeaf={(slotId, isLeafVisible = true) => {
                          // activeSlot 按 task 区分 — slot_id 不同 task 间可能重复(默认都是 0)
                          const isActiveSlot = () => resolveActiveSlot(taskId) === slotId;
                          const isMultiSplit = () => collectSlots(tree()).length > 1;
                          const shouldDim = () =>
                            terminalDimInactiveSplits() &&
                            isMultiSplit() &&
                            zoomedSlotOf(taskId) === null &&
                            !isActiveSlot();
                          // 只有触底叶子才跟外框圆角对齐;其他位置 (中间 / 顶部分屏) 直角
                          const isBottomRight = () =>
                            zoomedSlotOf(taskId) === slotId || rightmostBottomSlot(tree()) === slotId;
                          // 激活边框只在 macOS 主窗口右下角保留圆角,Windows/Linux 保持直角。
                          const activeRadius = () =>
                            isMacPlatform() && isActiveSlot() && isBottomRight() ? "0 0 17px 0" : "0";
                          return (
                          <div
                            data-testid={`split-slot-${taskId}-${slotId}`}
                            data-active={isActiveSlot() ? "true" : "false"}
                            onClick={() => {
                              setActiveTaskId(taskId);
                              setActiveSlotFor(taskId, slotId);
                              const tid = slotToTerm().get(slotKey(taskId, slotId));
                              if (tid !== undefined) setActiveTerminalId(tid);
                            }}
                            style={{
                              width: "100%",
                              height: "100%",
                              "box-sizing": "border-box",
                              background: "var(--color-bg)",
                              position: "relative",
                              "z-index": isActiveSlot() ? 2 : "auto",
                              opacity: shouldDim() ? 0.78 : 1,
                              transition: "opacity 120ms ease",
                            }}
                          >
                            <Terminal
                              taskId={taskId}
                              slotId={slotId}
                              visible={visible() && isLeafVisible}
                              theme={currentTheme() ?? undefined}
                              resolveInitialCwd={() => consumeInheritedCwd(taskId, slotId)}
                              onUnmount={() => {
                                setSlotToTerm((m) => {
                                  const k = slotKey(taskId, slotId);
                                  if (!m.has(k)) return m;
                                  const nx = new Map(m);
                                  nx.delete(k);
                                  return nx;
                                });
                              }}
                              onReady={(termId) => {
                                setSlotToTerm((m) => {
                                  const nx = new Map(m);
                                  nx.set(slotKey(taskId, slotId), termId);
                                  return nx;
                                });
                                if (activeTaskId() === taskId) {
                                  if (activeSlotOf(taskId) === null) {
                                    setActiveSlotFor(taskId, slotId);
                                  }
                                  if (resolveActiveSlot(taskId) === slotId) {
                                    setActiveTerminalId(termId);
                                    scheduleFocusTaskTerminal(taskId, termId);
                                  }
                                }
                                // G6:该 slot 有布局启动命令则发一次
                                consumePendingCommand(taskId, slotId, termId);
                              }}
                            />
                            <Show when={isMultiSplit() && zoomedSlotOf(taskId) === null && isActiveSlot()}>
                              <div
                                aria-hidden="true"
                                style={{
                                  position: "absolute",
                                  // 仅在多路分屏并排展示时用克制 1px 细线标示焦点分屏;单终端时零边框零发光。
                                  inset: "0",
                                  "pointer-events": "none",
                                  "box-sizing": "border-box",
                                  border: "1px solid color-mix(in srgb, var(--color-accent) 55%, transparent)",
                                  "border-radius": activeRadius(),
                                }}
                              />
                            </Show>
                          </div>
                          );
                        }}
                      />
                      </div>
                      </Show>
                    </div>
                  )}
                </Show>
              );
            }}
          </For>

          {/* 空状态 / 浮窗占位 — overlay 形式,不影响下层 Terminal 常驻 */}
          <Show when={!activeTask() || isActiveTaskInFloating()}>
            <div
              data-testid="empty-hint"
              style={{
                position: "absolute",
                inset: 0,
                display: "flex",
                "flex-direction": "column",
                "align-items": "center",
                "justify-content": "center",
                color: "var(--color-text-2)",
                "font-size": "13px",
                gap: "16px",
                padding: "20px",
                "text-align": "center",
                background: "var(--color-bg)",
              }}
            >
              <Show
                when={isActiveTaskInFloating()}
                fallback={
                  <>
                    <div style={{ "font-size": "32px", opacity: 0.4 }}>$_</div>
                    <div style={{ "font-size": "15px", color: "var(--color-text)" }}>
                      {t("task.empty_hint", { key: chordHint("new_task", "Mod+N", "Ctrl+Shift+N") })}
                    </div>
                    <div style={{ display: "flex", gap: "24px", "font-size": "12px" }}>
                      <span><kbd style={kbdStyle()}>{chordHint("new_task", "Mod+N", "Ctrl+Shift+N")}</kbd> {t("task.new")}</span>
                      <span><kbd style={kbdStyle()}>{chordHint("command_palette", "Mod+K", "Ctrl+Shift+P")}</kbd> {t("kb.command.command_palette")}</span>
                      <span><kbd style={kbdStyle()}>{chordHint("open_settings", "Mod+,", "Mod+,")}</kbd> {t("settings.title")}</span>
                    </div>
                  </>
                }
              >
                <span>{t("task.in_floating")}</span>
              </Show>
            </div>
          </Show>
        </div>

      </main>
      </div>

      <Show when={paletteOpen()}>
        <CommandPalette
          tasks={tasks()}
          currentTerminalId={activeTerminalId()}
          onClose={() => setPaletteOpen(false)}
          onActivateTask={(id) => {
            setActiveTaskId(id);
            setActiveSlot(null);
            setPaletteOpen(false);
          }}
          onCreateTask={handleCreateTask}
          onOpenSettings={() => {
            setPaletteOpen(false);
            setSettingsInitialTab(undefined);
            setSettingsOpen(true);
          }}
          onOpenShortcuts={() => {
            setPaletteOpen(false);
            setSettingsInitialTab("keys");
            setSettingsOpen(true);
          }}
          onOpenTips={() => {
            setPaletteOpen(false);
            setSettingsInitialTab("tips");
            setSettingsOpen(true);
          }}
          onOpenDiff={openDiff}
          onExecuteAction={runCustomAction}
          onApplyLayout={applyLayout}
          onResumeAgent={resumeAgent}
        />
      </Show>

      <Show when={diffCwd()}>
        <DiffViewer cwd={diffCwd()!} onClose={() => setDiffCwd(null)} />
      </Show>

      <Show when={settingsOpen()}>
        <Settings
          activeThemeId={currentTheme()?.id ?? "vibe"}
          activeTerminalId={activeTerminalId()}
          initialTab={settingsInitialTab()}
          onClose={() => {
            setSettingsOpen(false);
            setSettingsInitialTab(undefined);
          }}
        />
      </Show>

      <Show when={promptPickerOpen()}>
        <PromptPicker
          terminalId={activeTerminalId()}
          onClose={() => setPromptPickerOpen(false)}
          kind={
            tasks().find((t) => t.id === activeTaskId())?.agent_kind
              ? "agent"
              : "terminal"
          }
        />
      </Show>

      <Show when={newTaskOpen()}>
        <NewTaskDialog
          initialName={newTaskPrefill()?.name}
          initialCwd={newTaskPrefill()?.cwd}
          onClose={closeNewTaskDialog}
          onSubmit={submitNewTask}
        />
      </Show>

      <Show when={closeTarget()}>
        {(getTask) => {
          const task = getTask();
          // 摘要 — 前端只有任务级聚合 status(无 per-terminal),用它替代旧的
          // 全造假 "running"。映射到弹窗接受的 idle/running/waiting_input:
          //   stalled→running(进程卡住仍在跑) · done/idle→idle · 其余原样
          const cs =
            task.status === "waiting_input"
              ? "waiting_input"
              : task.status === "running" || task.status === "stalled"
                ? "running"
                : "idle";
          const stats = task.terminal_ids.map(() => cs as "idle" | "running" | "waiting_input");
          const childCount = tasks().filter((t) => t.parent_task_id === task.id).length;
          return (
            <ConfirmCloseDialog
              task={task}
              childCount={childCount}
              terminalStatuses={stats}
              onCancel={() => setCloseTarget(null)}
              onConfirm={confirmCloseTask}
            />
          );
        }}
      </Show>

      {/* CSS:呼吸动画 */}
      <style>{`
        @keyframes vibeterm-breath {
          0%, 100% { opacity: 1; }
          50% { opacity: 0.5; }
        }
        @media (prefers-reduced-motion: reduce) {
          @keyframes vibeterm-breath { 0%,100%,50% { opacity: 1; } }
        }
      `}</style>
    </div>
  );
}

// 注:用 SplitView 取代旧 TerminalsWorkspace(展示 split tree 内的 Terminal 们)

function kbdStyle() {
  return {
    background: "var(--color-surface)",
    border: "1px solid var(--color-border)",
    "border-radius": "var(--r-xs, 4px)",
    padding: "2px 6px",
    "font-family": "var(--font-mono)",
    "font-size": "11px",
    color: "var(--color-text)",
    "margin-right": "4px",
  };
}

const root = document.getElementById("root");
if (!root) throw new Error("missing #root");
render(() => <App />, root);
