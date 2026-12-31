// 浮窗 entry
//
// 设计要点:
//   - 有:键盘 / 终端工作 / 新建终端 / 分屏(h+v 嵌套)/ 切 tab / 右键菜单
//   - 无:命令面板 / 任务列表 / 新建-删除-重命名任务 / 设置页 / 状态栏
//
// 实现:
//   - 浮窗内有自己的 splitTree(SolidJS signal)
//   - 第一片 leaf attach 到主窗口已 spawn 的 task.terminal_ids[0]
//   - 后续分屏新 leaf 走 spawn_terminal_in_task(后端把 PTY 关联到同一 task)
//   - Cmd+T 新建终端 = 在当前 active slot 水平分屏新 leaf
//   - Cmd+W 关闭当前 slot;Cmd+D / Cmd+Shift+D 水平/垂直分屏
//   - 全局快捷键(Cmd+K / Cmd+N / Cmd+, / Cmd+Shift+]/[)拉主窗口前台

import { createSignal, createEffect, onMount, onCleanup, Show } from "solid-js";
import { render, Portal } from "solid-js/web";
import {
  Terminal,
  Titlebar,
  ipc,
  t,
  theme as themeMod,
  menuClampRef,
  initKeybindings,
  keysFor,
  formatChord,
  isMacPlatform,
  isWebViewBrowserHotkey,
  createKeybindingDispatcher,
  resetDoubleTap,
  performEditCopy,
  performSelectAll,
  performFindInTerminal,
  SplitView,
  singleLeaf,
  splitLeaf,
  removeLeaf,
  newSlotId,
  bumpSlotIdAtLeast,
  collectSlots,
  setRatiosAt,
  rightmostBottomSlot,
  leftmostBottomSlot,
  findNeighborSlot,
  focusTerminal,
  terminalDimInactiveSplits,
  type SplitNode,
  type SplitDirection,
} from "@vibeterm/ui-core";
import {
  ArrowLeft,
  Maximize2,
  Minimize2,
  SplitSquareHorizontal,
  SplitSquareVertical,
  X,
} from "lucide-solid";
import type { TaskDto, Theme } from "@vibeterm/ipc-types";

// 平台标记:仅 macOS 启用圆角裁剪(Windows/Linux 保持 0px)
document.documentElement.dataset.platform = isMacPlatform() ? "macos" : "other";

const chordHint = (cmd: string, macFallback: string, otherFallback: string) =>
  formatChord(keysFor(cmd) ?? (isMacPlatform() ? macFallback : otherFallback));

// 同主:HMR 整页 reload,避免 Terminal 重 mount 重 spawn
if (import.meta.hot) {
  import.meta.hot.accept(() => location.reload());
}

function FloatingApp() {
  const params = new URLSearchParams(location.search);
  const taskId = Number(params.get("taskId") ?? "0");
  const [task, setTask] = createSignal<TaskDto | null>(null);
  const [theme, setTheme] = createSignal<Theme | null>(null);
  const [ctxMenu, setCtxMenu] = createSignal<{ x: number; y: number } | null>(null);

  // 分屏树读自 task.split_tree(后端 source of truth)。
  // 主窗 + 浮窗都从同一处读写,自然同步。
  const tree = (): SplitNode | null => task()?.split_tree ?? null;
  const writeTree = (next: SplitNode) => {
    setTask((prev) => (prev ? { ...prev, split_tree: next } : prev));
    ipc.setTaskSplitTree(taskId, next).catch((e) =>
      console.error("[floating] setTaskSplitTree failed", e),
    );
  };
  const [activeSlot, setActiveSlot] = createSignal<number | null>(null);
  const [zoomedSlot, setZoomedSlot] = createSignal<number | null>(null);
  // slot → terminalId 映射:本窗口本地缓存(浮窗启动后,首槽 = 首个 terminal_id;
  // 后续新分屏 leaf spawn 时回填)。主窗也有自己的 slotToTerm — 同 slot 在不同
  // 窗口可能映射到不同终端,但任务至多一处显示,实际同一时间只有一窗活跃。
  const [slotToTerm, setSlotToTerm] = createSignal<Map<number, number>>(new Map());
  const inheritedCwds = new Map<number, Promise<string | null>>();
  const consumeInheritedCwd = (slotId: number): Promise<string | null> | null => {
    const p = inheritedCwds.get(slotId) ?? null;
    if (p) inheritedCwds.delete(slotId);
    return p;
  };

  const resolveSlot = (): number | null => {
    const t = tree();
    if (!t) return null;
    const ids = collectSlots(t);
    const ex = activeSlot();
    if (ex !== null && ids.includes(ex)) return ex;
    return ids[0] ?? null;
  };

  const splitCurrent = (orientation: "h" | "v") => {
    const t = tree();
    if (!t) return;
    const slot = resolveSlot();
    if (slot === null) return;
    setZoomedSlot(null);
    const parentTerm = slotToTerm().get(slot);
    const { root, newSlot } = splitLeaf(t, slot, orientation);
    if (parentTerm !== undefined) {
      inheritedCwds.set(newSlot, ipc.getTerminalCwd(parentTerm).catch(() => null));
    }
    writeTree(root);
    setActiveSlot(newSlot);
  };

  const toggleSplitZoom = () => {
    const t = tree();
    if (!t || collectSlots(t).length <= 1) return;
    const slot = resolveSlot();
    if (slot === null) return;
    setZoomedSlot((cur) => (cur === slot ? null : slot));
  };

  const focusSplit = (dir: SplitDirection) => {
    const t = tree();
    if (!t) return;
    const cur = resolveSlot();
    if (cur === null) return;
    const next = findNeighborSlot(t, cur, dir);
    if (next === null) return;
    setZoomedSlot(null);
    setActiveSlot(next);
    const termId = slotToTerm().get(next);
    if (termId !== undefined) {
      requestAnimationFrame(() => focusTerminal(termId));
    }
  };

  const closeCurrentSlot = () => {
    const t = tree();
    if (!t) return;
    const slot = resolveSlot();
    if (slot === null) return;
    setZoomedSlot(null);
    const next = removeLeaf(t, slot);
    writeTree(next ?? singleLeaf(newSlotId()));
    const term = slotToTerm().get(slot);
    if (term !== undefined) {
      ipc.closePty(term).catch(console.error);
      setSlotToTerm((m) => {
        const nx = new Map(m);
        nx.delete(slot);
        return nx;
      });
    }
    setActiveSlot(null);
  };

  function ctxItemStyle() {
    return {
      padding: "6px 12px",
      cursor: "pointer",
      color: "var(--color-text)",
      "font-size": "13px",
    };
  }

  // onMount 内 await 之后注册的 onCleanup 会被 Solid 丢弃,故在同步上下文注册,
  // 句柄在 await 后逐个推入。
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

  const returnToMain = () => {
    const loc = task()?.location;
    if (loc && loc.kind === "Floating") {
      ipc.closeFloating(loc.label).catch(console.error);
    }
  };

  // 全局快捷键 → 拉主窗口前台 + 触发 action
  // 本地快捷键:split_horizontal/new_terminal / split_vertical / close_terminal/close_split
  // 走 keybindings.toml dispatcher(自动区分 macOS Cmd vs Ctrl + IME 组合态守门)。
  const floatingDispatcher = createKeybindingDispatcher({
    command_palette: () => {
      ipc.invokeGlobalAction("command_palette").catch(console.error);
    },
    new_task: () => {
      ipc.invokeGlobalAction("new_task").catch(console.error);
    },
    next_task: () => {
      ipc.invokeGlobalAction("next_task").catch(console.error);
    },
    prev_task: () => {
      ipc.invokeGlobalAction("prev_task").catch(console.error);
    },
    jump_attention_task: () => {
      ipc.invokeGlobalAction("jump_attention_task").catch(console.error);
    },
    jump_last_task: () => {
      ipc.invokeGlobalAction("jump_last_task").catch(console.error);
    },
    open_settings: () => {
      ipc.invokeGlobalAction("open_settings").catch(console.error);
    },
    split_horizontal: () => splitCurrent("h"),
    new_terminal: () => splitCurrent("h"),
    split_vertical: () => splitCurrent("v"),
    focus_split_left: () => focusSplit("left"),
    focus_split_right: () => focusSplit("right"),
    focus_split_up: () => focusSplit("up"),
    focus_split_down: () => focusSplit("down"),
    toggle_split_zoom: () => toggleSplitZoom(),
    close_terminal: () => closeCurrentSlot(),
    close_split: () => closeCurrentSlot(),
  });

  const onKey = (e: KeyboardEvent) => {
    if (e.isComposing || e.keyCode === 229) return;
    if (e.key === "Escape" && ctxMenu()) {
      e.preventDefault();
      e.stopPropagation();
      setCtxMenu(null);
      return;
    }
    if (floatingDispatcher(e)) return;
    const inTerminalHost = e.target instanceof Element && Boolean(e.target.closest(".terminal-host"));
    if (!inTerminalHost && isWebViewBrowserHotkey(e)) {
      e.preventDefault();
    }
  };
  window.addEventListener("keydown", onKey, true);
  onCleanup(() => window.removeEventListener("keydown", onKey, true));

  const handleWindowAction = (action: string) => {
    resetDoubleTap();
    switch (action) {
      case "edit_copy": performEditCopy(); break;
      case "edit_select_all": performSelectAll(); break;
      case "find_in_terminal": performFindInTerminal(); break;
      case "split_horizontal": splitCurrent("h"); break;
      case "split_vertical": splitCurrent("v"); break;
      case "new_terminal": splitCurrent("h"); break;
      case "close_terminal": closeCurrentSlot(); break;
      default: break;
    }
  };

  onMount(async () => {
    await initKeybindings();

    try {
      const cfg = await ipc.getConfig();
      const th = await ipc.getTheme(cfg.active_theme);
      themeMod.applyShellTheme(th);
      setTheme(th);
    } catch (e) {
      console.error("[floating] config/theme load failed", e);
    }

    const applyTask = (t: TaskDto) => {
      setTask(t);
      // 同步 frontend slotId 计数器,避免新 slot 与后端 tree 已有 id 冲突。
      // slotToTerm 仅由 Terminal.onReady(termId) 按真实 (taskId, slotId) 映射填充。
      const slots = collectSlots(t.split_tree);
      const maxSlot = slots.reduce((a, b) => (b > a ? b : a), 0);
      bumpSlotIdAtLeast(maxSlot);
    };

    const refresh = async () => {
      try {
        const list = await ipc.listTasks();
        if (disposed) return;
        const t = list.find((x) => x.id === taskId);
        if (t) applyTask(t);
      } catch (e) {
        console.error("[floating] listTasks failed", e);
      }
    };
    await refresh();
    if (disposed) return;

    await Promise.all([
      ipc
        .onTasksChanged((list) => {
          const t = list.find((x) => x.id === taskId);
          if (t) applyTask(t);
        })
        .then(registerUnlisten),
      ipc
        .onThemeChanged((th) => {
          themeMod.applyShellTheme(th);
          setTheme(th);
        })
        .then(registerUnlisten),
      ipc.onWindowAction(handleWindowAction).then(registerUnlisten),
    ]).catch((e) => console.error("[floating] listener setup failed", e));
  });

  const statusDotStyle = () => {
    const s = task()?.status;
    if (s === "waiting_input") {
      return {
        background: "var(--color-status-waiting)",
        "box-shadow": "0 0 8px var(--color-status-waiting)",
        animation: "vibeterm-breath 2s infinite",
        border: "none",
      };
    }
    if (s === "running") {
      return {
        background: "var(--color-status-running)",
        "box-shadow": "0 0 5px var(--color-status-running)",
        animation: undefined,
        border: "none",
      };
    }
    if (s === "done") {
      return {
        background: "transparent",
        "box-shadow": "none",
        animation: undefined,
        border: "2px solid var(--color-status-done, var(--color-accent))",
      };
    }
    if (s === "stalled") {
      return {
        background: "transparent",
        "box-shadow": "0 0 6px var(--color-status-stalled, #d97757)",
        animation: "vibeterm-breath 3s infinite",
        border: "2px solid var(--color-status-stalled, #d97757)",
      };
    }
    return {
      background: "var(--color-status-idle)",
      "box-shadow": "none",
      animation: undefined,
      border: "none",
    };
  };

  createEffect(() => {
    document.title = `VibeTerm — ${task()?.name ?? "Floating"}`;
  });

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
        left={
          <strong
            style={{
              "font-size": "12px",
              "min-width": 0,
              overflow: "hidden",
              "text-overflow": "ellipsis",
              "white-space": "nowrap",
            }}
          >
            {task()?.name ?? `Task ${taskId}`}
          </strong>
        }
      />

      {/* 浮窗工具条 — 任务名 + 状态点 + 新建终端 / 分屏按钮 */}
      <header
        data-testid="floating-header"
        data-task-id={taskId}
        data-task-status={task()?.status ?? "unknown"}
        style={{
          padding: "4px 10px",
          background: "var(--color-surface)",
          "border-bottom": "1px solid var(--color-border)",
          display: "flex",
          "align-items": "center",
          gap: "8px",
          "font-size": "12px",
        }}
      >
        <span
          data-testid="floating-status-dot"
          style={{
            width: "8px",
            height: "8px",
            "border-radius": "50%",
            "box-sizing": "border-box",
            "flex-shrink": 0,
            ...statusDotStyle(),
          }}
        />
        <strong
          style={{
            overflow: "hidden",
            "text-overflow": "ellipsis",
            "white-space": "nowrap",
            "min-width": 0,
          }}
        >
          {task()?.name ?? `Task ${taskId}`}
        </strong>
        <div style={{ flex: 1 }} />
        <button
          data-testid="floating-return-main"
          title={t("ctx.return_to_main")}
          onClick={returnToMain}
          style={{ ...toolBtn(), gap: "4px", "font-size": "11px", "white-space": "nowrap" }}
        >
          <ArrowLeft size={11} />
          <span>{t("ctx.return_to_main")}</span>
        </button>
        <Show when={tree() !== null && collectSlots(tree()!).length > 1}>
          <button
            data-testid="floating-split-zoom"
            title={t("tooltip.split_zoom", {
              key: chordHint("toggle_split_zoom", "Mod+Shift+Enter", "Ctrl+Shift+Enter"),
            })}
            onClick={() => toggleSplitZoom()}
            style={toolBtn()}
          >
            {zoomedSlot() !== null ? <Minimize2 size={12} /> : <Maximize2 size={12} />}
          </button>
        </Show>
        <button
          data-testid="floating-split-h"
          title={t("tooltip.split_h", { key: chordHint("split_horizontal", "Mod+D", "Ctrl+Shift+D") })}
          onClick={() => splitCurrent("h")}
          style={toolBtn()}
        >
          <SplitSquareHorizontal size={12} />
        </button>
        <button
          data-testid="floating-split-v"
          title={t("tooltip.split_v", { key: chordHint("split_vertical", "Mod+Shift+D", "Ctrl+Alt+D") })}
          onClick={() => splitCurrent("v")}
          style={toolBtn()}
        >
          <SplitSquareVertical size={12} />
        </button>
        <button
          data-testid="floating-close-slot"
          title={t("tooltip.close_term", { key: chordHint("close_terminal", "Mod+W", "Ctrl+Shift+W") })}
          onClick={closeCurrentSlot}
          style={toolBtn()}
        >
          <X size={12} />
        </button>
      </header>

      {/* SplitView — 与主窗口同款扁平渲染,leaf attach / spawn 自适应 */}
      <div
        style={{ flex: 1, "min-height": 0, position: "relative" }}
        onContextMenu={(e: MouseEvent) => {
          e.preventDefault();
          setCtxMenu({ x: e.clientX, y: e.clientY });
        }}
        onClick={() => setCtxMenu(null)}
      >
        <Show
          when={Boolean(task()?.split_tree)}
          fallback={
            <div style={{ padding: "16px", color: "var(--color-text-2)" }}>
              {t("floating.loading")}
            </div>
          }
        >
        <SplitView
          node={tree()!}
          zoomedSlotId={zoomedSlot()}
          onRatiosChange={(path, ratios) => {
            const t = tree();
            if (t) writeTree(setRatiosAt(t, path, ratios));
          }}
          renderLeaf={(slotId) => {
            const isActive = () => resolveSlot() === slotId;
            const shouldDim = () =>
              terminalDimInactiveSplits() &&
              tree() !== null &&
              collectSlots(tree()!).length > 1 &&
              zoomedSlot() === null &&
              !isActive();
            // 触底叶子 → 跟浮窗外框圆角对齐. macOS 浮窗系统圆角 ≈14px,
            // overlay 至 slot 边缘无 inset (slot padding 已去), 直接用同值.
            const isBottomRight = () => {
              if (zoomedSlot() === slotId) return true;
              const t = tree();
              return t ? rightmostBottomSlot(t) === slotId : false;
            };
            const isBottomLeft = () => {
              if (zoomedSlot() === slotId) return true;
              const t = tree();
              return t ? leftmostBottomSlot(t) === slotId : false;
            };
            const overlayRadius = () => {
              if (!isMacPlatform()) return "0";
              const br = isBottomRight() ? "17px" : "0";
              const bl = isBottomLeft() ? "17px" : "0";
              return `0 0 ${br} ${bl}`;
            };
            return (
              <div
                data-testid={`floating-slot-${slotId}`}
                data-active={isActive() ? "true" : "false"}
                onClick={() => setActiveSlot(slotId)}
                style={{
                  width: "100%",
                  height: "100%",
                  "box-sizing": "border-box",
                  background: "var(--color-bg)",
                  position: "relative",
                  "z-index": isActive() ? 2 : "auto",
                  opacity: shouldDim() ? 0.78 : 1,
                  transition: "opacity 120ms ease",
                }}
              >
                {/* 后端按 (task, slot) 幂等:主窗已 spawn → 这里自动 attach 共享 PTY */}
                <Terminal
                  taskId={taskId}
                  slotId={slotId}
                  theme={theme() ?? undefined}
                  resolveInitialCwd={() => consumeInheritedCwd(slotId)}
                  extraMenuItems={[
                    {
                      testid: "floating-ctx-palette",
                      label: t("floating.open_palette"),
                      onClick: () => {
                        ipc.invokeGlobalAction("command_palette").catch(console.error);
                      },
                    },
                    {
                      testid: "floating-ctx-return-main",
                      label: t("ctx.return_to_main"),
                      onClick: returnToMain,
                    },
                  ]}
                  onReady={(termId) => {
                    setSlotToTerm((m) => {
                      const nx = new Map(m);
                      nx.set(slotId, termId);
                      return nx;
                    });
                    if (activeSlot() === null) setActiveSlot(slotId);
                  }}
                />
                {/* 边框 + 内发光 overlay — 压在 xterm canvas 上,不阻塞点击 */}
                <div
                  aria-hidden="true"
                  style={{
                    position: "absolute",
                    inset: 0,
                    "pointer-events": "none",
                    "box-sizing": "border-box",
                    border:
                      activeSlot() === slotId
                        ? "1px solid var(--color-accent)"
                        : "1px solid var(--color-border)",
                    "border-radius": overlayRadius(),
                    "box-shadow":
                      activeSlot() === slotId
                        ? "inset 0 0 8px -3px var(--color-accent)"
                        : "none",
                    transition: "box-shadow 120ms ease, border-color 120ms ease",
                  }}
                />
              </div>
            );
          }}
        />
        </Show>
      </div>

      {/* 右键菜单 — 命令面板 / 回主窗口 */}
      {/* keyed:每次右键都重建菜单 DOM,ref 里的视口夹取才会对新坐标重跑 */}
      <Show when={ctxMenu()} keyed>
        {(menu) => (
          // Portal + 视口夹取:浮窗窗口小,贴边右键时菜单不得伸出窗外被裁切。
          <Portal>
            <div
              data-testid="floating-ctx-backdrop"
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
              data-testid="floating-ctx-menu"
              ref={menuClampRef(menu.x, menu.y)}
              onClick={(e) => e.stopPropagation()}
              style={{
                position: "fixed",
                left: `${menu.x}px`,
                top: `${menu.y}px`,
                background: "var(--color-surface)",
                border: "1px solid var(--color-border)",
                "border-radius": "6px",
                "box-shadow": "0 4px 12px rgba(0,0,0,0.3)",
                padding: "4px 0",
                "z-index": 10001,
                "min-width": "180px",
              }}
            >
              <div
                data-testid="floating-ctx-palette"
                onClick={() => {
                  ipc.invokeGlobalAction("command_palette").catch(console.error);
                  setCtxMenu(null);
                }}
                style={ctxItemStyle()}
              >
                {t("floating.open_palette")}
              </div>
              <div
                data-testid="floating-ctx-return-main"
                onClick={() => {
                  returnToMain();
                  setCtxMenu(null);
                }}
                style={ctxItemStyle()}
              >
                {t("ctx.return_to_main")}
              </div>
            </div>
          </Portal>
        )}
      </Show>

      <style>{`
        @keyframes vibeterm-breath { 0%,100% { opacity:1; } 50% { opacity:0.5; } }
        @media (prefers-reduced-motion: reduce) {
          @keyframes vibeterm-breath { 0%,100%,50% { opacity:1; } }
        }
      `}</style>
    </div>
  );
}

function toolBtn() {
  return {
    background: "transparent",
    color: "var(--color-text-2)",
    border: "1px solid var(--color-border)",
    padding: "3px 6px",
    "border-radius": "4px",
    cursor: "pointer",
    display: "flex",
    "align-items": "center",
  };
}

const root = document.getElementById("root");
if (!root) throw new Error("missing #root");
render(() => <FloatingApp />, root);
