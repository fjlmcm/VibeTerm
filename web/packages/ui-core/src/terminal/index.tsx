// SolidJS xterm.js 封装
//
// 在指定 taskId 的任务下 spawn;(taskId, slotId) 为后端 spawn/attach 幂等键
// 支持 theme prop(xterm options 立即应用)

import { For, onCleanup, onMount, createEffect, createSignal, Show } from "solid-js";
import { Portal } from "solid-js/web";

import { Terminal as XTerm, type IMarker } from "@xterm/xterm";
// xterm 自带样式随依赖图打包(此前 index.html/floating.html 用
// `/node_modules/@xterm/xterm/css/xterm.css` 裸链接,生产构建解析不到该路径时
// 原样保留 → 运行时 404 → 终端无样式渲染成空白)。
import "@xterm/xterm/css/xterm.css";
import { WebglAddon } from "@xterm/addon-webgl";
import { FitAddon } from "@xterm/addon-fit";
import { UnicodeGraphemesAddon } from "@xterm/addon-unicode-graphemes";
import { SearchAddon } from "@xterm/addon-search";
import { SerializeAddon } from "@xterm/addon-serialize";
import { WebLinksAddon } from "@xterm/addon-web-links";
import {
  commitScrollback,
  peekScrollback,
  registerScrollbackSnapshot,
  RESTORE_SEPARATOR,
} from "../scrollback";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { getCurrentWindow } from "@tauri-apps/api/window";
import type { UnlistenFn } from "@tauri-apps/api/event";

import type { Theme, TaskId } from "@vibeterm/ipc-types";
import { toXtermTheme } from "../theme";
import { t } from "../i18n";
import { menuClampRef } from "../menu-clamp";
import {
  Channel,
  closePty,
  resizePty,
  terminalSize,
  spawnTerminalInTask,
  writePty,
  detachTerminal,
  pasteClipboard,
  writeClipboardText,
  openExternal,
  getTerminalCwd,
} from "../ipc";
import {
  createKeybindingDispatcher as kbCreateDispatcher,
  isMacPlatform,
  isWindowsPlatform,
  registerTerminalFocus,
  resetDoubleTap,
} from "../keybindings";
import { shellQuotePaths } from "./shell-quote";
import { computeClickMoveSequence, type PromptBoundary } from "./click-cursor";
import { scanBufferLineLinks } from "./links";
import { QuickSelectOverlay, scanQuickSelectHints, type QuickSelectHint } from "./quick-select";
import {
  terminalFontFamily,
  terminalLineHeight,
  terminalCursorStyle,
  terminalCursorBlink,
  terminalPaddingX,
  terminalPaddingY,
  terminalClickMovesCursor,
  terminalCopyOnSelect,
  terminalPasteProtection,
  terminalMinContrast,
  terminalExternalEditor,
  readNum,
  write,
} from "./prefs";

// 复用 TextEncoder 单例 — onData/drag-drop/粘贴热路径每次构造产生无谓 GC 压力
const ENCODER = new TextEncoder();

// 字号配置(全局共享 + localStorage 持久化)
// 范围 8-32,默认 13;Cmd+ / Cmd- / Cmd+0 跨所有终端实例一致改
const FONT_MIN = 8;
const FONT_MAX = 32;
const FONT_DEFAULT = 13;
const FONT_KEY = "vibeterm.terminal.fontSize";

const [fontSize, setFontSize] = createSignal<number>(readNum(FONT_KEY, FONT_DEFAULT, FONT_MIN, FONT_MAX));

/**
 * CJK 复制守门: xterm.js 选区在极端 case 切在代理对 / ZWJ 序列中间时的兜底 ——
 * 先剥离所有孤立的 UTF-16 unpaired surrogate, 再去掉每行首尾悬空的 U+200D(半截 emoji ZWJ sequence)。
 */
function normalizeGraphemes(input: string): string {
  return input
    .replace(/[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/g, "")
    .replace(/^\u200D+|\u200D+$/gm, "");
}

export function getTerminalFontSize(): number {
  return fontSize();
}

export function setTerminalFontSize(n: number) {
  const clamped = Math.max(FONT_MIN, Math.min(FONT_MAX, Math.round(n)));
  setFontSize(clamped);
  write(FONT_KEY, String(clamped));
}

if (typeof window !== "undefined") {
  window.addEventListener("storage", (e) => {
    if (e.key === FONT_KEY || e.key === null) {
      setFontSize(readNum(FONT_KEY, FONT_DEFAULT, FONT_MIN, FONT_MAX));
    }
  });
}

// 窗口级终端动作路由(供 macOS 原生菜单 Cmd+C / Cmd+A / Cmd+F 调用)。
// 优先级:① 普通输入框(排除 xterm 隐藏 textarea)→ ② 当前聚焦终端 → ③ 页面 DOM 选区(Copy) →
// ④ 无模态对话框时的任一可见终端 → ⑤ 页面原生 DOM。
type TerminalWindowHandlers = {
  copy: (requireFocus: boolean) => boolean;
  selectAll: (requireFocus: boolean) => boolean;
  find: (requireFocus: boolean) => boolean;
};
const windowHandlers = new Set<TerminalWindowHandlers>();

function isEditableInput(el: Element | null): el is HTMLInputElement | HTMLTextAreaElement {
  return (
    el instanceof HTMLInputElement ||
    (el instanceof HTMLTextAreaElement && !el.classList.contains("xterm-helper-textarea"))
  );
}

function activeModalDialog(): Element | null {
  return document.querySelector('[role="dialog"][aria-modal="true"]');
}

export function performEditCopy(): boolean {
  const active = document.activeElement;
  if (isEditableInput(active)) {
    const start = active.selectionStart ?? 0;
    const end = active.selectionEnd ?? 0;
    if (end > start) {
      writeClipboardText(active.value.slice(start, end)).catch(console.error);
      return true;
    }
    return false;
  }
  for (const h of windowHandlers) if (h.copy(true)) return true;
  const domSel = window.getSelection()?.toString() ?? "";
  if (domSel) {
    writeClipboardText(domSel).catch(console.error);
    return true;
  }
  if (!activeModalDialog()) {
    for (const h of windowHandlers) if (h.copy(false)) return true;
  }
  return false;
}

export function performSelectAll(): boolean {
  const active = document.activeElement;
  if (isEditableInput(active)) {
    active.select();
    return true;
  }
  for (const h of windowHandlers) if (h.selectAll(true)) return true;
  const modal = activeModalDialog();
  if (!modal) {
    for (const h of windowHandlers) if (h.selectAll(false)) return true;
  }
  const sel = window.getSelection();
  const container = modal ?? document.body;
  if (sel && container) {
    sel.selectAllChildren(container);
    return true;
  }
  return false;
}

export function performFindInTerminal(): boolean {
  for (const h of windowHandlers) if (h.find(true)) return true;
  if (!activeModalDialog()) {
    for (const h of windowHandlers) if (h.find(false)) return true;
  }
  return false;
}

// WebGL 渲染层偶发损坏自愈。
// 现象:部分字形画错/丢失(W、h、CJK 等画成错误方块或空白)但底层数据无损——选中
// 复制出的文本是对的。典型触发:OS 睡眠唤醒 / GPU 进程波动;macOS 26.x WebKit 另有
// 纹理对象级 WebGL bug(xterm.js#5816),CJK 大字符集填图集远快于拉丁文,概率更高。
//
// 实测教训(2026-06-12,带血):clearTextureAtlas() 只把字形**重传进同一个纹理对象**,
// 修不了 WebKit 纹理对象/多页绑定层面的损坏 —— focus 清图集无效,而分屏增减(行列变化
// → renderer 完整重建,拿到**全新纹理**)立刻恢复。因此 repair 动作升级为 dispose 再
// loadAddon 整个 WebglAddon:全新 WebGL context + 纹理页,与分屏 resize 等价但可随时触发。
//
// 触发源收敛到一个 module 级 signal(同 fontSize 模式),各 Terminal 实例
// createEffect 订阅,随组件自动释放:
//   1. 窗口聚焦 / 文档恢复可见(下方 DOM 监听,覆盖唤醒/切回场景);
//   2. Tauri 原生 onFocusChanged —— WKWebView 在终端 textarea 持焦时窗口切换
//      不一定派发 window focus 事件,DOM 监听会整条漏掉,原生事件兜底;
//   3. 命令面板「修复文字渲染」调用 requestRenderRepair() —— 乱码在眼前时一键重建。
// 成本:context 创建 + 可见区重栅格化(毫秒级,触发频度低);多源同时触发用 1.5s 窗口合并。
const [repairTick, setRepairTick] = createSignal(0);

// 渲染后端:统一 WebGL。xterm 6.0 已移除 CanvasAddon;此前 macOS 26 因 xterm.js#5816
// (WebGL 字形纹理损坏)回退 Canvas,2026-09-28 在 macOS 26.6 实测 6.0 WebGL 无花屏,回退删除。

let lastRepairAt = 0;
/** 让所有 Terminal 实例重建 WebGL 渲染层(修复偶发字形乱码) */
export function requestRenderRepair() {
  const now = Date.now();
  if (now - lastRepairAt < 1500) return; // 合并 DOM focus / visibility / Tauri focus 同时触发
  lastRepairAt = now;
  setRepairTick((n) => n + 1);
}

// app 生命周期常驻,只挂一次;浮窗是独立 webview,各自实例化本 module 同样生效。
window.addEventListener("focus", requestRenderRepair);
document.addEventListener("visibilitychange", () => {
  if (document.visibilityState === "visible") requestRenderRepair();
});
// Tauri 原生窗口焦点事件兜底(触发源 2)。非 Tauri 环境(Playwright 直连 vite)注册失败即跳过。
try {
  getCurrentWindow()
    .onFocusChanged(({ payload: focused }) => {
      if (focused) requestRenderRepair();
    })
    .catch(() => {});
} catch {
  /* 非 Tauri 环境 */
}

export interface TerminalProps {
  /** 在该 task 下 spawn */
  taskId: TaskId;
  /** (task, slot) 幂等键:后端按它判断 spawn vs attach,前端无需自己判断
   *  主窗和浮窗传同一 slotId,后端保证只 spawn 一个 PTY,另一次自动 attach */
  slotId?: number;
  /** 主题(改变时立即重新 apply xterm.options.theme) */
  theme?: Theme;
  /** 新建分屏时可选传入父分屏的实时工作目录(返回 null 则回退任务默认 cwd) */
  resolveInitialCwd?: () => string | null | Promise<string | null>;
  onReady?: (id: number) => void;
  /** 附加到终端右键菜单底部的扩展项(如浮窗的命令面板 / 返回主窗口) */
  extraMenuItems?: Array<{ label: string; onClick: () => void; testid?: string }>;
}

export function Terminal(props: TerminalProps) {
  let hostEl!: HTMLDivElement;
  let term: XTerm | null = null;
  let renderer: WebglAddon | null = null;
  // GPU 渲染层不可用(初始化失败 / WebGL context loss)→ 永久回 DOM 渲染器,repair 不再重试
  let gpuDisabled = false;
  // 由 IntersectionObserver 维护的可见态(配合 offsetParent 兜底),用于 WebGL context loss 后重建
  let isVisible = false;
  // tryFit 度量异常重试上限 + timer 句柄(onCleanup 清理,防无限重试)
  let fitRetries = 0;
  const MAX_FIT_RETRIES = 5;
  let fitRetryTimer: ReturnType<typeof setTimeout> | null = null;
  // repair 到达时本实例不可见(display:none 的非激活任务)→ 0 尺寸下建 context 不可靠,
  // 记账推迟,变可见(onBecameVisible)时补建
  let fit: FitAddon | null = null;
  let search: SearchAddon | null = null;
  let serialize: SerializeAddon | null = null;
  // G5 scrollback 快照注销函数(组件卸载时注销序列化注册)
  let unregisterSnapshot: (() => void) | null = null;
  let resizeObserver: ResizeObserver | null = null;
  let intersectionObserver: IntersectionObserver | null = null;
  let terminalId: number | null = null;
  // slot 幂等命中(本视图 attach 到共享 PTY)时后端返回的订阅 id;卸载时据此 detach,
  // 否则浮窗每次开关都给共享 PTY 永久多挂一个 sink。全新 spawn 为 null(主嗅探 sink 不可摘)。
  let sinkId: number | null = null;
  let onDataDispose: { dispose(): void } | null = null;
  let onResizeDispose: { dispose(): void } | null = null;
  let onScrollDispose: { dispose(): void } | null = null;
  let onWriteParsedDispose: { dispose(): void } | null = null;
  let onSelectionDispose: { dispose(): void } | null = null;
  let osc133Dispose: { dispose(): void } | null = null;
  let dragDropUnlisten: UnlistenFn | null = null;
  // focus registry 注销函数 — 必须在同步 onCleanup 里调用
  //   (在异步 rAF 回调里调 onCleanup 时 owner 已丢失,注册会被静默忽略)
  let unregisterFocus: (() => void) | null = null;
  // 卸载守卫:异步 spawn 链(rAF + 50ms + spawn await)期间组件可能先卸载.
  //   onCleanup 同步置 true;每个 await 后检查,确保 PTY / 监听器无论何时卸载都被清理.
  let disposed = false;

  // OSC 133 命令边界追踪(用于:① 单击输入行移光标的左边界保护;② 上下跳命令;③ 一键复制某次命令输出)
  interface CommandBlock {
    promptMarker: IMarker;
    outputStartMarker: IMarker | null;
    outputEndMarker: IMarker | null;
  }
  const MAX_COMMAND_BLOCKS = 300;
  const commandBlocks: CommandBlock[] = [];
  let osc133PromptEnd: PromptBoundary | null = null;
  let lastJumpedPromptLine: number | null = null;
  const [promptFlashTopPx, setPromptFlashTopPx] = createSignal<number | null>(null);
  let promptFlashTimer: ReturnType<typeof setTimeout> | null = null;

  // 上翻历史时的「↓ 回到底部 / 新输出」悬浮胶囊状态
  const [scrolledUp, setScrolledUp] = createSignal(false);
  const [hasUnreadBelow, setHasUnreadBelow] = createSignal(false);

  // QuickSelect 屏幕角标提取状态
  const [quickSelectState, setQuickSelectState] = createSignal<{
    hints: QuickSelectHint[];
    cellWidth: number;
    cellHeight: number;
    offsetLeft: number;
    offsetTop: number;
  } | null>(null);

  // 非 Bracketed-Paste 多行粘贴防误执行确认框
  const [pendingPasteText, setPendingPasteText] = createSignal<string | null>(null);

  // Cmd+F 搜索浮层(每个终端独立 UI,支持区分大小写 Aa 与正则 .*)
  const [searchOpen, setSearchOpen] = createSignal(false);
  const [searchTerm, setSearchTerm] = createSignal("");
  const [searchCaseSensitive, setSearchCaseSensitive] = createSignal(false);
  const [searchRegex, setSearchRegex] = createSignal(false);
  const [searchCounter, setSearchCounter] = createSignal<{ idx: number; total: number } | null>(null);
  let searchInputEl: HTMLInputElement | undefined;

  // 右键菜单:位置 + 当前是否有选区 + 光标下命中的可复制命令输出
  const [ctxMenu, setCtxMenu] = createSignal<{
    x: number;
    y: number;
    hasSel: boolean;
    cmdOutput: string | null;
  } | null>(null);
  const closeCtxMenu = () => setCtxMenu(null);
  const openSearchOverlay = () => {
    setSearchOpen(true);
    requestAnimationFrame(() => {
      searchInputEl?.focus();
      searchInputEl?.select();
    });
  };

  // 搜索结果高亮配色 — 主题感知:用 var(--color-accent) 当前 / 半透明当背景
  const SEARCH_DECORATIONS = {
    matchBackground: "rgba(255, 200, 0, 0.25)",
    activeMatchBackground: "#ffcc00",
    matchOverviewRuler: "#ffcc00",
    activeMatchColorOverviewRuler: "#ffaa00",
  } as const;
  const buildSearchOpts = () => ({
    caseSensitive: searchCaseSensitive(),
    regex: searchRegex(),
    decorations: SEARCH_DECORATIONS,
  });

  const closeSearch = () => {
    setSearchOpen(false);
    setSearchCounter(null);
    search?.clearDecorations();
    // 把焦点还给终端
    requestAnimationFrame(() => term?.focus());
  };

  // hostEl 有可见尺寸时才 fit,避免 0×0 容器(display:none / 首帧未布局)报错
  const tryFit = () => {
    if (!fit || !hostEl || !term) return;
    if (hostEl.offsetWidth <= 0 || hostEl.offsetHeight <= 0) return;
    // 字形度量 sanity 守卫:渲染层整层重建(窗口 focus 触发的 repairTick)/字体切换
    // 的窗口期,cell 宽度可能异常偏大,fit 会算出离谱的窄列数(如 900px÷60px≈14 列)
    // 并连带 PTY —— TUI 按 14 列重绘的竖排行**永久**写进 scrollback(2026-07-02 用户
    // 截图实锤:内容挤在左侧一窄条按 ~14 列硬折行,右侧全空)。等宽字体 cell 宽约
    // 0.5-0.7 倍字号,超过 1.6 倍判定度量损坏:本次跳过,200ms 后重试(最多 MAX_FIT_RETRIES 次;
    // 度量恢复后 RO/IO 等其余触发源也会再 fit)。真实的窄容器(用户拉窄窗口)cell
    // 宽正常,不会误伤。
    let dims;
    try {
      dims = fit.proposeDimensions();
    } catch (e) {
      console.warn("[terminal] proposeDimensions failed", e);
      return;
    }
    if (!dims || dims.cols < 2 || dims.rows < 1) return;
    const cellW = hostEl.offsetWidth / dims.cols;
    const px = term.options.fontSize ?? 14;
    if (cellW > px * 1.6) {
      console.warn("[terminal] fit skipped: suspicious cell metrics", {
        cellW: Math.round(cellW * 10) / 10,
        fontSize: px,
        proposedCols: dims.cols,
        hostW: hostEl.offsetWidth,
      });
      if (fitRetries < MAX_FIT_RETRIES) {
        fitRetries += 1;
        if (fitRetryTimer !== null) clearTimeout(fitRetryTimer);
        fitRetryTimer = setTimeout(() => {
          fitRetryTimer = null;
          if (!disposed) requestAnimationFrame(tryFit);
        }, 200);
      }
      return;
    }
    fitRetries = 0;
    // follow-bottom 守门:fit 触发的 resize 会按行数增减扰动 xterm 视口(ydisp/ybase),
    // 用户正向上看历史时会被冲走。记录 fit 前是否贴底:仅当原本在底部才跟随到底,
    // 否则不打断用户正在看的历史(agent 提问/界面变动引起的频繁 resize 不再冲乱滚动)。
    const buf = term.buffer.active;
    const wasAtBottom = buf.viewportY >= buf.baseY;
    try {
      fit.fit();
    } catch (e) {
      console.warn("[terminal] fit failed", e);
    }
    if (wasAtBottom) term.scrollToBottom();
  };

  // 返回终端(display:none → block)时强制 xterm 重新同步滚动区。
  // 根因:后台 agent 的输出会写进隐藏(display:none)的本终端(多 sink 共享 PTY)。隐藏期间
  // xterm Viewport 缓存的滚动高度会失真;返回后若窗口尺寸未变,fit() 是 no-op、不重算缓存,
  // 导致滚轮往下"触底差一截"(需按方向键走 scrollToBottom 才回到底)。这里发一次"真实滚动
  // 往返"触发 Viewport.syncScrollArea 校正缓存——同帧内完成、还原原位置,无可见闪烁。
  const resyncScroll = () => {
    if (!term) return;
    const buf = term.buffer.active;
    if (buf.baseY <= 0) return; // 无 scrollback → 不存在触底问题
    const y = buf.viewportY;
    if (y >= buf.baseY) {
      // 贴底:上滚 1 行(必触发 scroll 事件 → 校正)再回到底部
      term.scrollLines(-1);
      term.scrollToBottom();
    } else {
      // 非贴底:滚到底部触发校正,再还原用户原本所在行
      term.scrollToBottom();
      term.scrollToLine(y);
    }
  };

  // PTY resize 串行化:Tauri async command 并发执行,快速连发(拖拽窗口边缘触发
  // 几十次 onResize)时后端应用顺序无保证,最后落地的可能是旧尺寸 → PTY 与 xterm
  // 失同步,TUI 按错误宽度重绘(偶发排版错乱,过去要开关分屏才恢复)。
  // 同一时刻只允许一个 in-flight;期间到达的新尺寸只保留最新,前一个完成后续发。
  // 到达顺序 = 应用顺序,中间值天然合并(拖拽期间几十次 resize 压缩成几次)。
  let resizeInflight = false;
  let pendingResize: { rows: number; cols: number } | null = null;
  const sendPtyResize = (rows: number, cols: number) => {
    if (terminalId === null) return;
    if (resizeInflight) {
      pendingResize = { rows, cols };
      return;
    }
    resizeInflight = true;
    resizePty(terminalId, rows, cols)
      .catch((err) => {
        console.error("[terminal] resizePty failed", err);
      })
      .finally(() => {
        resizeInflight = false;
        if (pendingResize !== null && !disposed) {
          const p = pendingResize;
          pendingResize = null;
          sendPtyResize(p.rows, p.cols);
        }
      });
  };

  // xterm ↔ PTY 锁步同步:
  // 过去把 120ms trailing debounce 放在 fit.fit() **之后**(xterm 0ms 即时改列数,PTY 120ms 后才改),
  // 导致拖拽侧边栏/窗口期间出现长达数百毫秒的「窄 xterm + 宽 PTY」失同步窗口:内联式 Agent TUI
  // (Claude Code / Codex / Gemini / Antigravity 等后台任务计时刷新)按旧宽吐行、被窄 xterm 多折行后,
  // 相对光标上移 ESC[nA] 少算行数,光标下移漂移且内联 TUI 不走全屏清屏而把错位固化。
  //
  // 现改为:将防抖前置到 ResizeObserver(scheduleResizeFit,80ms trailing),使瞬态布局抖动与拖拽过程
  // 中 xterm 与 PTY 始终保持同一旧列宽;一旦 tryFit() 落地修改 xterm 行列,onResize 立即调用
  // syncPtySize() 同步下发 resizePty(零时间差 + resizeInflight 串行化)。
  // 同时守卫隐藏视图(offsetWidth/Height <= 0,如主窗在任务弹出浮窗后变 display:none)绝不抢写共享 PTY 尺寸。
  let resizeFitTimer: ReturnType<typeof setTimeout> | null = null;
  const RESIZE_SETTLE_MS = 80;
  let suppressAutoPtySync = false;
  const scheduleResizeFit = () => {
    if (resizeFitTimer !== null) clearTimeout(resizeFitTimer);
    resizeFitTimer = setTimeout(() => {
      resizeFitTimer = null;
      if (!disposed) requestAnimationFrame(tryFit);
    }, RESIZE_SETTLE_MS);
  };

  const syncPtySize = () => {
    if (suppressAutoPtySync || disposed || terminalId === null || !term) return;
    if (!hostEl || hostEl.offsetWidth <= 0 || hostEl.offsetHeight <= 0) return;
    if (term.cols < 20) {
      console.warn("[terminal] narrow PTY resize", {
        terminalId,
        rows: term.rows,
        cols: term.cols,
        hostW: hostEl.offsetWidth,
      });
    }
    sendPtyResize(term.rows, term.cols);
  };

  // 聚焦对账:用户点进终端(focusin)或 app 窗口焦点回归时,重新 fit 并断言 PTY 尺寸。
  // 兜住浮窗切换或 IPC 乱序导致 PTY 尺寸过期的情况,把恢复动作从「手工开关分屏」变成
  // 交互瞬间自动完成。仲裁语义:谁被聚焦谁拥有 PTY 尺寸。幂等:尺寸未变时全程 no-op。
  const reconcileSize = () => {
    if (disposed || terminalId === null) return;
    tryFit();
    syncPtySize();
  };
  const onWinFocus = () => {
    // 延后 250ms:窗口 focus 同刻触发渲染层整层重建(repairTick),重建窗口期字形
    // 度量不可靠,立即 fit 恰是竖排残迹的放大器(v1.1.4 复盘)。错峰执行,tryFit 的
    // 度量守卫再兜一层。
    setTimeout(() => {
      // 仅本实例可见时对账;隐藏实例变可见时另有 onBecameVisible 全套处理
      if (!disposed && hostEl && hostEl.offsetParent !== null) reconcileSize();
    }, 250);
  };

  // 释放 WebGL 渲染层(@xterm/addon-webgl 0.20+ 已内置 WEBGL_lose_context.loseContext())
  const disposeRenderer = () => {
    const r = renderer;
    renderer = null;
    if (!r) return;
    try {
      r.dispose();
    } catch {
      /* 上下文已失效时 dispose 可能抛 */
    }
  };

  // 挂载 WebGL 渲染层。只在本实例可见时持有(见 IntersectionObserver):WebKit 对活动
  // WebGL 上下文有数量上限(约 16),超出即驱逐最早的;隐藏终端不占上下文,可见数远小于上限。
  // 环境不支持(addon 抛)才永久回 DOM;上下文被驱逐不是硬件故障,下次变可见时重挂。
  const attachRenderer = () => {
    if (!term || gpuDisabled) return;
    try {
      const webgl = new WebglAddon();
      webgl.onContextLoss(() => {
        console.warn("[terminal] WebGL context lost — DOM until next visible");
        if (renderer === webgl) disposeRenderer();
      });
      renderer = webgl;
      term.loadAddon(webgl);
    } catch (e) {
      console.warn("[terminal] GPU renderer addon unavailable", e);
      gpuDisabled = true;
      renderer = null;
    }
  };

  // 整层重建:dispose 旧 addon(旧 context/纹理一并释放)→ 全新挂载。
  // 即使此前 WebGL context loss 导致 renderer===null,只要本实例当前可见且未禁用 GPU 也重新挂回 WebGL;
  // 隐藏实例不占上下文,变可见时由 onBecameVisible 挂载。
  const rebuildRenderer = () => {
    if (disposed || !term || gpuDisabled) return;
    const visible = isVisible || (!!hostEl && hostEl.offsetParent !== null);
    if (!visible) return;
    disposeRenderer();
    attachRenderer();
  };

  // 视图从 display:none → 可见时的重排 + 反污染处理。
  //
  // 根因:一个 PTY 多 sink(主窗 + 浮窗)共享同一字节流,但各自是独立、可不同尺寸的 xterm。
  // 浮窗调尺寸会把共享 PTY 改成浮窗宽度,Claude Code 等全屏 TUI 据此发出「光标上移 N 行 +
  // 清行 + 重绘」序列;这些序列也写进隐藏的本主窗模拟器,而它 grid 还停在主窗宽度 → 行数
  // 计算错位,把 banner 等内容重叠进 buffer。返回可见时 fit 是 no-op、app 又按浮窗宽度残留 →
  // 主窗顶部出现重复 banner。
  //
  // 修法(不碰 reflow —— 用户确认拉伸窗口本身重排是正确的):变可见时先静默 fit 本视图尺寸
  // (suppressAutoPtySync 暂停 onResize 自动下发,避免抢在 terminalSize 读取前改写后端尺寸),
  // 再比对 PTY 当前尺寸与本视图尺寸;若不一致(= 隐藏期被别的视图改过、buffer 已污染)则先清当前屏
  // (ESC[2J + 光标归位,保留 scrollback、不 reset 以免丢 app 的 cursor-keys / bracketed-paste 等模式),
  // 最后 syncPtySize 把 PTY 断言回本视图尺寸 → app 收 SIGWINCH 在干净屏上重绘,消除重叠。
  // 尺寸一致(普通切任务)则跳过清屏,零副作用。
  const onBecameVisible = async () => {
    if (disposed || !isVisible) return;
    const xt = term;
    if (!xt) return;
    if (!renderer) attachRenderer();
    if (terminalId === null) return;
    suppressAutoPtySync = true;
    try {
      tryFit();
    } finally {
      suppressAutoPtySync = false;
    }
    try {
      const [ptyRows, ptyCols] = await terminalSize(terminalId);
      if (disposed || !isVisible || term !== xt) return;
      const contaminated =
        ptyRows > 0 &&
        ptyCols > 0 &&
        (ptyRows !== xt.rows || ptyCols !== xt.cols);
      if (contaminated) {
        // 清可见屏 + 光标归位;不动 scrollback、不 reset 模式
        xt.write("\x1b[2J\x1b[H");
      }
    } catch (e) {
      console.warn("[terminal] visible-resync size check failed", e);
    }
    if (disposed || !isVisible || term !== xt) return;
    syncPtySize();
    resyncScroll();
  };

  const findNext = () => {
    const q = searchTerm();
    if (q && search) {
      try {
        search.findNext(q, buildSearchOpts());
      } catch {
        setSearchCounter(null);
      }
    }
  };
  const findPrev = () => {
    const q = searchTerm();
    if (q && search) {
      try {
        search.findPrevious(q, buildSearchOpts());
      } catch {
        setSearchCounter(null);
      }
    }
  };

  const getScreenMetrics = () => {
    if (!hostEl || !term) return null;
    const screenEl = hostEl.querySelector(".xterm-screen") as HTMLElement | null;
    const targetEl = screenEl ?? hostEl;
    const screenRect = targetEl.getBoundingClientRect();
    const wrapperRect = hostEl.parentElement?.getBoundingClientRect() ?? screenRect;
    if (screenRect.width <= 0 || screenRect.height <= 0 || term.cols <= 0 || term.rows <= 0) {
      return null;
    }
    return {
      screenRect,
      cellWidth: screenRect.width / term.cols,
      cellHeight: screenRect.height / term.rows,
      offsetLeft: screenRect.left - wrapperRect.left,
      offsetTop: screenRect.top - wrapperRect.top,
    };
  };

  const pruneDisposedBlocks = () => {
    for (let i = commandBlocks.length - 1; i >= 0; i--) {
      if (commandBlocks[i].promptMarker.isDisposed) {
        commandBlocks.splice(i, 1);
      }
    }
  };

  const flashViewportRow = (viewRow0: number) => {
    const m = getScreenMetrics();
    if (!m) return;
    if (viewRow0 < 0 || viewRow0 >= (term?.rows ?? 0)) return;
    setPromptFlashTopPx(m.offsetTop + viewRow0 * m.cellHeight);
    if (promptFlashTimer !== null) clearTimeout(promptFlashTimer);
    promptFlashTimer = setTimeout(() => {
      promptFlashTimer = null;
      setPromptFlashTopPx(null);
    }, 650);
  };

  // Ghostty / VS Code 同款:按 OSC 133;A 锚点在上下命令之间秒跳
  const jumpToPrompt = (dir: -1 | 1) => {
    if (!term) return;
    pruneDisposedBlocks();
    const lines = Array.from(
      new Set(
        commandBlocks
          .map((b) => b.promptMarker.line)
          .filter((ln) => ln >= 0),
      ),
    ).sort((a, b) => a - b);
    if (lines.length === 0) return;

    const buf = term.buffer.active;
    const anchor =
      lastJumpedPromptLine !== null &&
      lastJumpedPromptLine >= buf.viewportY &&
      lastJumpedPromptLine < buf.viewportY + term.rows
        ? lastJumpedPromptLine
        : dir < 0
          ? buf.viewportY + Math.min(2, Math.floor(term.rows / 4))
          : buf.viewportY;

    if (dir < 0) {
      let target: number | null = null;
      for (let i = lines.length - 1; i >= 0; i--) {
        if (lines[i] < anchor) {
          target = lines[i];
          break;
        }
      }
      if (target !== null) {
        lastJumpedPromptLine = target;
        const scrollTarget = Math.max(0, target - 1);
        term.scrollToLine(scrollTarget);
        flashViewportRow(target - term.buffer.active.viewportY);
      }
    } else {
      let target: number | null = null;
      for (let i = 0; i < lines.length; i++) {
        if (lines[i] > anchor) {
          target = lines[i];
          break;
        }
      }
      if (target !== null) {
        lastJumpedPromptLine = target;
        const scrollTarget = Math.max(0, target - 1);
        term.scrollToLine(scrollTarget);
        flashViewportRow(target - term.buffer.active.viewportY);
      } else {
        lastJumpedPromptLine = null;
        term.scrollToBottom();
      }
    }
  };

  // 提取右键所在位置(或最近一条已完成命令)的输出文本(自动合并软折行)
  const extractCommandOutputAt = (clickAbsRow: number | null): string | null => {
    if (!term) return null;
    pruneDisposedBlocks();
    const buf = term.buffer.active;
    const candidates = commandBlocks.filter(
      (b) => b.outputStartMarker !== null && !b.outputStartMarker.isDisposed,
    );
    if (candidates.length === 0) return null;

    let chosen: CommandBlock | null = null;
    if (clickAbsRow !== null) {
      for (let i = candidates.length - 1; i >= 0; i--) {
        const b = candidates[i];
        const pLine = b.promptMarker.line;
        const eLine =
          b.outputEndMarker && !b.outputEndMarker.isDisposed
            ? b.outputEndMarker.line
            : buf.baseY + buf.cursorY;
        if (clickAbsRow >= pLine && clickAbsRow <= eLine) {
          chosen = b;
          break;
        }
      }
    }
    if (!chosen) {
      chosen = candidates[candidates.length - 1];
    }

    let promptEndRow = chosen.promptMarker.line;
    while (promptEndRow + 1 < buf.length && buf.getLine(promptEndRow + 1)?.isWrapped) {
      promptEndRow++;
    }
    const rawStart = chosen.outputStartMarker!.line;
    // PowerShell 在 AcceptLine 换行前发 133;C,zsh preexec 在换行后发 133;C —— 两边自适应
    const startLine = rawStart <= promptEndRow ? promptEndRow + 1 : rawStart;
    const endLine =
      chosen.outputEndMarker && !chosen.outputEndMarker.isDisposed
        ? chosen.outputEndMarker.line - 1
        : buf.baseY + buf.cursorY;
    if (endLine < startLine) return null;

    const paragraphs: string[] = [];
    for (let r = startLine; r <= endLine && r < buf.length; r++) {
      const line = buf.getLine(r);
      if (!line) continue;
      const piece = line.translateToString(true);
      if (line.isWrapped && paragraphs.length > 0) {
        paragraphs[paragraphs.length - 1] += piece;
      } else {
        paragraphs.push(piece);
      }
    }
    while (paragraphs.length > 0 && paragraphs[paragraphs.length - 1].trim() === "") {
      paragraphs.pop();
    }
    const joined = paragraphs.join("\n");
    return joined.trim().length > 0 ? joined : null;
  };

  const openQuickSelect = () => {
    if (!term || terminalId === null) return;
    const m = getScreenMetrics();
    if (!m) return;
    const hints = scanQuickSelectHints(term);
    if (hints.length === 0) return;
    setQuickSelectState({
      hints,
      cellWidth: m.cellWidth,
      cellHeight: m.cellHeight,
      offsetLeft: m.offsetLeft,
      offsetTop: m.offsetTop,
    });
  };

  // 粘贴图片/文本注入。
  //
  // 走 Rust 侧 tauri-plugin-clipboard-manager(包 arboard),绕开 WebView
  // 对纯 image 剪贴板内容的 paste 事件兼容性问题。
  //   - paste_clipboard_image:Some(path) → 注入路径
  //   - 否则 readText:非空 → 走 xterm.paste(保留 bracketed paste 行为)
  //   - 都没有 → noop
  //
  // 双入口拦截:Cmd+V/Ctrl+V keydown(键盘)+ paste 事件(右键菜单)。
  // keydown 先 preventDefault → 后续 paste 事件不再触发,两者互斥。
  const focusInHost = () =>
    !!hostEl &&
    (hostEl === document.activeElement ||
      hostEl.contains(document.activeElement));

  const doPaste = async (source: string) => {
    resetDoubleTap();
    try {
      const r = await pasteClipboard();
      // await 期间组件可能已卸载(onCleanup 置 term=null、关 PTY)——
      // 不守门会向已关闭的 PTY 写入 / 在 null 上调 paste。
      if (disposed || !term || terminalId === null) return;
      if (r.kind === "files") {
        // 走 term.paste 让 bracketed paste 包裹注入路径,防止异常字节直接触发 shell 执行
        term.paste(shellQuotePaths(r.paths) + " ");
      } else if (r.kind === "image") {
        // claude code 只把 bracketed paste(粘贴/拖拽)里的图片路径转成图片附件,裸键入的路径
        // 当普通文本;且路径【加引号会阻止转图片】。故走 term.paste 注入【裸路径】—— xterm 会按
        // PTY 的 bracketed paste 模式自动包 ESC[200~/201~(claude/codex/shell 都会开启),
        // 等价于"拖拽文件入终端"。见 anthropics/claude-code#4705 / #27904 / #62208。
        term.paste(r.path);
      } else if (r.kind === "text") {
        if (
          terminalPasteProtection() &&
          /[\r\n]/.test(r.text) &&
          !term.modes.bracketedPasteMode
        ) {
          setPendingPasteText(r.text);
          return;
        }
        term.paste(r.text);
      }
      // 粘贴后把键盘焦点交回 xterm —— 右键菜单粘贴会让 activeElement 漂到菜单,
      // 窗口刚激活时 textarea 也可能没焦点;不回焦用户得再点一次终端才能继续输入。
      term?.focus();
    } catch (err) {
      console.error(`[terminal:${source}] paste failed`, err);
    }
  };

  // per-terminal 命令通过 keybindings dispatcher 路由 (用户改 toml 立即生效).
  const perTerminalDispatcher = kbCreateDispatcher({
    find_in_terminal: () => {
      if (terminalId === null || !term) return;
      openSearchOverlay();
    },
    font_size_up: () => setTerminalFontSize(fontSize() + 1),
    font_size_down: () => setTerminalFontSize(fontSize() - 1),
    font_size_reset: () => setTerminalFontSize(FONT_DEFAULT),
    scroll_to_bottom: () => {
      lastJumpedPromptLine = null;
      term?.scrollToBottom();
    },
    jump_prev_prompt: () => jumpToPrompt(-1),
    jump_next_prompt: () => jumpToPrompt(1),
    quick_select: () => openQuickSelect(),
  });

  // Win32 Input Mode 孤儿 keyup 防护:onWinKeydown 或 customKeyEventHandler 拦截 keydown 后,
  // 若对应 keyup 仍落进 xterm._keyUp,win32InputMode 会给 ConPTY 发一条无配对 keydown 的 kd=0 序列。
  const suppressedKeyCodes = new Set<string>();
  // CJK IME 合成态:由 compositionstart/end 维护,比 keydown 的 isComposing/keyCode===229 可靠。
  // WKWebView 下拼音选词「提交候选的数字键 keydown」常不带这俩标记 → 漏进 PTY(打中文成 2112)。
  // 合成期间用本标志在 customKeyEventHandler 里一律拦下。
  let composing = false;
  // compositionend 后 xterm CompositionHelper 要 setTimeout(0) 才读 textarea.value.substring(start)
  // 提交合成结果,并且**设计上**会把这一拍里合成后追加的字符一起带出(源码注释:"pick up any
  // characters after the composition")。标点键提交拼音时("zhongwen,")compositionend 与
  // 标点的 insertText 在同一事件链里:组件若直送 "," 再清空 value → xterm 读到空串,中文丢;
  // 若直送但不清空 → xterm 再把 "," 带出一次,双发(e2e 已实锤)。所以这一拍内组件完全让路。
  let finalizing = false;
  let finalizingTimer: ReturnType<typeof setTimeout> | null = null;
  const onCompositionStart = () => {
    composing = true;
  };
  const onCompositionEnd = () => {
    composing = false;
    finalizing = true;
    if (finalizingTimer !== null) clearTimeout(finalizingTimer);
    finalizingTimer = setTimeout(() => {
      finalizing = false;
      finalizingTimer = null;
    }, 0);
  };
  const onCompositionReset = () => {
    composing = false;
  };
  const onTextareaBlur = () => {
    composing = false;
    suppressedKeyCodes.clear();
  };

  // IME 直提交字符的事件驱动直送(v1.1.4 的 textarea 差分方案对第三方 IME 无效,复盘):
  //   微信/豆包/搜狗等第三方输入法让系统对**每个键**都报 keyCode 229(xterm#5887),
  //   且 insertText 经输入法进程 IPC **异步**落进 textarea —— xterm CompositionHelper
  //   在 keydown 时 setTimeout(0) 做的 value 差分永远扑空(字符还没到),字符滞后一拍,
  //   总被"下一次按键"的差分带出 → 症状:全角标点/字母连按两次才出一个。
  //   系统拼音是同步落值所以差分能中 —— 时序赌博,不同 IME 结果不同。
  // 修法:彻底不赌时序。keydown 229 一律拦下(customKeyEventHandler,路径唯一化,
  //   xterm 的差分路径不再参与);字符到达的唯一可靠信号是 input 事件本身 ——
  //   非合成态的 insertText 直接 term.input() 送 PTY,与到达时机无关。
  // 必须挂 hostEl capture 而非 textarea(v1.1.5 双发复盘):xterm 原生 _inputEvent
  //   也是 textarea capture 监听,条件 `!_keyDownSeen` —— 快速连敲时 insertText 落值
  //   已晚于 keyup(_keyDownSeen 已清 false),它会自己 triggerDataEvent 发一次;
  //   而它随后的 cancel(ev) 因 cancelEvents 默认 false 并不 preventDefault,
  //   任何靠 defaultPrevented 判"xterm 已处理"的防线都扑空 → 敲一次出两个。
  //   祖先 capture 必然先于 target 上的监听执行:在这里截走 + stopPropagation,
  //   xterm 的 _inputEvent 永远收不到非合成 insertText(emoji 面板路径一并接管,
  //   行为等价)。合成态(拼音上屏)放行,仍走 CompositionHelper 的 compositionend
  //   原子提交。
  const onHostInputCapture = (ev: Event) => {
    const ie = ev as InputEvent;
    if (ie.target !== term?.textarea) return;
    if (ie.isComposing || composing) return;
    if (ie.inputType !== "insertText" || !ie.data) return;
    // 祖先 capture 截走,xterm 原生 _inputEvent 永远看不到非合成 insertText。
    ev.stopPropagation();
    // compositionend 后的 finalizing 一拍:字符已在 textarea.value 里排在合成文本之后,
    // xterm 的 timer 会连同合成文本一次性送出 —— 这里不直送、不清空,否则丢字或双发。
    if (finalizing) return;
    // xterm 6.1 对大写字母 / 空格 / Option / 死键走 _keyPress(或无障碍模式 _keyDown)发送并置位标志,
    // 随后浏览器仍派发 insertText input —— 若不守门会重复送一次(双输入)。
    const core = (
      term as (XTerm & { _core?: { _keyPressHandled?: boolean; _keyDownHandled?: boolean } }) | null
    )?._core;
    if (core?._keyPressHandled || core?._keyDownHandled) {
      // 立即复位标志:快速滚键(rollover)时前一字符尚未 keyup,紧随其后的 Windows IME 直提交标点
      // 不应被残留的 _keyPressHandled/_keyDownHandled 吞掉。
      core._keyPressHandled = false;
      core._keyDownHandled = false;
      (ie.target as HTMLTextAreaElement).value = "";
      return;
    }
    term?.input(ie.data, true);
    // 字符已直送 PTY,清掉 textarea 里的副本 —— 留着会被 composition 差分类路径
    // 当作新增重复计入。非合成态清空无副作用(xterm 仅在合成/读屏时依赖 value)。
    (ie.target as HTMLTextAreaElement).value = "";
  };

  const copySelectionToClipboard = (): boolean => {
    const sel = term?.getSelection() ?? "";
    if (!sel) return false;
    writeClipboardText(normalizeGraphemes(sel)).catch(console.error);
    return true;
  };

  const onWinKeydown = (e: KeyboardEvent) => {
    // CJK IME 合成期间不拦截快捷键 — 让 IME 自己消费 Enter / Esc / 上下选词.
    if (e.isComposing || e.keyCode === 229 || composing) return;

    if (!focusInHost()) return;
    if (terminalId === null || !term) return;

    // per-terminal 命令路由 (字号 / 搜索 / 滚动)
    if (perTerminalDispatcher(e)) {
      if (e.code) suppressedKeyCodes.add(e.code);
      return;
    }

    // Cmd+C (macOS) / Ctrl+Shift+C (Windows/Linux) 复制终端选区:
    // 绝不拦截普通 Ctrl+C(SIGINT)。非 macOS 下即使无选区也必须 preventDefault 阻止 WebView2 DevTools/穿透。
    const isCopyShortcut = isMacPlatform()
      ? e.metaKey && !e.ctrlKey && !e.altKey && !e.shiftKey && (e.key === "c" || e.key === "C")
      : e.ctrlKey && e.shiftKey && !e.metaKey && !e.altKey && (e.key === "c" || e.key === "C");
    if (isCopyShortcut) {
      const copied = copySelectionToClipboard();
      if (copied || !isMacPlatform()) {
        if (e.code) suppressedKeyCodes.add(e.code);
        e.preventDefault();
        e.stopImmediatePropagation();
        return;
      }
    }

    // Cmd+A (macOS) / Ctrl+Shift+A (Windows/Linux) 全选终端缓冲
    const isSelectAllShortcut = isMacPlatform()
      ? e.metaKey && !e.ctrlKey && !e.altKey && !e.shiftKey && (e.key === "a" || e.key === "A")
      : e.ctrlKey && e.shiftKey && !e.metaKey && !e.altKey && (e.key === "a" || e.key === "A");
    if (isSelectAllShortcut) {
      if (e.code) suppressedKeyCodes.add(e.code);
      e.preventDefault();
      e.stopImmediatePropagation();
      term.selectAll();
      return;
    }

    // Cmd+V (macOS) / Ctrl+Shift+V (Windows/Linux) 粘贴 — 保留原始 Ctrl+V 给 Vim Visual Block / readline quoted-insert
    const isPasteShortcut = isMacPlatform()
      ? e.metaKey && !e.ctrlKey && !e.altKey && !e.shiftKey && (e.key === "v" || e.key === "V")
      : e.ctrlKey && e.shiftKey && !e.metaKey && !e.altKey && (e.key === "v" || e.key === "V");
    if (isPasteShortcut) {
      if (e.code) suppressedKeyCodes.add(e.code);
      e.preventDefault();
      e.stopImmediatePropagation();
      void doPaste("keydown");
    }
  };

  const onWinPaste = (e: ClipboardEvent) => {
    if (terminalId === null || !term) return;
    if (!focusInHost()) {
      // 也尝试看 target 是否在我们 hostEl 子树里(右键菜单可能让 activeElement 漂)
      const tgt = e.target as Node | null;
      if (!tgt || !hostEl.contains(tgt)) return;
    }
    e.preventDefault();
    e.stopImmediatePropagation();
    void doPaste("paste");
  };

  // Cmd+C / 浏览器原生复制路径的 grapheme 守门(右键菜单 Copy 已单独走 normalizeGraphemes)
  const onHostCopy = (e: ClipboardEvent) => {
    const sel = term?.getSelection() ?? "";
    if (!sel || !e.clipboardData) return;
    e.preventDefault();
    e.stopImmediatePropagation();
    e.clipboardData.setData("text/plain", normalizeGraphemes(sel));
  };

  // 鼠标左键单击输入行移动光标:记录 mousedown 起点与时间以排除拖拽选区
  let mouseDownInfo: { x: number; y: number; t: number; button: number } | null = null;
  const onHostMouseDown = (e: MouseEvent) => {
    if (e.button === 0) {
      mouseDownInfo = { x: e.clientX, y: e.clientY, t: e.timeStamp, button: e.button };
    } else {
      mouseDownInfo = null;
    }
  };
  const onHostMouseUp = (e: MouseEvent) => {
    const info = mouseDownInfo;
    mouseDownInfo = null;
    if (!info || !term || terminalId === null) return;
    if (!terminalClickMovesCursor() && !e.altKey) return;
    if (e.button !== 0 || e.detail !== 1) return;
    if (e.metaKey || e.ctrlKey || e.shiftKey) return;
    if (e.timeStamp - info.t > 450) return;
    if (Math.hypot(e.clientX - info.x, e.clientY - info.y) >= 5) return;
    if (term.hasSelection() || ctxMenu()) return;

    const m = getScreenMetrics();
    if (!m) return;
    const relX = e.clientX - m.screenRect.left;
    const relY = e.clientY - m.screenRect.top;
    if (relX < 0 || relY < 0 || relX > m.screenRect.width || relY > m.screenRect.height) return;

    const col0 = Math.floor(relX / m.cellWidth);
    const row0 = Math.floor(relY / m.cellHeight);
    const seq = computeClickMoveSequence(term, col0, row0, osc133PromptEnd);
    if (seq) {
      writePty(terminalId, ENCODER.encode(seq)).catch((err) =>
        console.error("[terminal] click-move writePty failed", err),
      );
    }
  };

  // 终端区右键 — 阻止系统默认菜单(macOS Cut/Copy/Spelling 等),弹自定义菜单
  const onHostContextMenu = (e: MouseEvent) => {
    e.preventDefault();
    e.stopPropagation();
    const sel = term?.getSelection() ?? "";
    let clickAbsRow: number | null = null;
    const m = getScreenMetrics();
    if (m && term) {
      const relY = e.clientY - m.screenRect.top;
      if (relY >= 0 && relY <= m.screenRect.height) {
        clickAbsRow = term.buffer.active.viewportY + Math.floor(relY / m.cellHeight);
      }
    }
    const cmdOutput = extractCommandOutputAt(clickAbsRow);
    setCtxMenu({ x: e.clientX, y: e.clientY, hasSel: sel.length > 0, cmdOutput });
  };
  // E2E:暴露 terminal_id + term 实例 给测试用
  const setHostAttrs = (id: number | null) => {
    if (hostEl) {
      if (id !== null) hostEl.setAttribute("data-terminal-id", String(id));
      // E2E 直读 xterm buffer(WebglAddon 渲染到 canvas,DOM 不带文本)
      (hostEl as unknown as { __vibeterm_term__: XTerm | null }).__vibeterm_term__ = term;
    }
  };

  // 三态 PTY 清理 — onCleanup 与异步 spawn 续体(竞态发现已卸载时)共用:
  //   1. slot attach 命中(sinkId 非 null)→ 只 detach 本视图的订阅,不杀 PTY(主视图还在用)
  //   2. slot 全新 spawn → 不动 PTY(任务切走只是 display:none;关 pane 走 closeActiveSlot)
  //   3. 无 slot 的 spawn → 杀 PTY
  const teardownPty = () => {
    if (terminalId === null) return;
    if (sinkId !== null) {
      detachTerminal(terminalId, sinkId).catch(console.error);
    } else if (props.slotId !== undefined) {
      // slot 全新 spawn:不调任何 close/detach,PTY 保留
    } else {
      closePty(terminalId).catch(console.error);
    }
  };

  // 注册到全局窗口级动作路由:仅在可见时响应 macOS Edit → Copy / Select All / Find
  const isVisibleTarget = (requireFocus: boolean) => {
    if (disposed || !hostEl || hostEl.offsetParent === null || !term) return false;
    if (requireFocus && !focusInHost()) return false;
    return true;
  };
  const handlers: TerminalWindowHandlers = {
    copy: (requireFocus) => isVisibleTarget(requireFocus) && copySelectionToClipboard(),
    selectAll: (requireFocus) => {
      if (!isVisibleTarget(requireFocus) || !term) return false;
      term.selectAll();
      return true;
    },
    find: (requireFocus) => {
      if (!isVisibleTarget(requireFocus)) return false;
      openSearchOverlay();
      return true;
    },
  };
  windowHandlers.add(handlers);
  onCleanup(() => windowHandlers.delete(handlers));

  onMount(() => {
    const initialXtermTheme = props.theme ? toXtermTheme(props.theme) : undefined;

    term = new XTerm({
      fontFamily: terminalFontFamily(),
      fontSize: fontSize(),
      lineHeight: terminalLineHeight(),
      scrollback: 10000,
      cursorStyle: terminalCursorStyle(),
      cursorBlink: terminalCursorBlink(),
      // 关闭 xterm 内置的按 cell 计数 altClickMovesCursor(中文宽字符会错位一倍且误点历史乱发方向键),
      // 改用 VibeTerm 自身的字素级 click-cursor 实现
      altClickMovesCursor: false,
      // 允许按住 Option/Alt 在 vim/tmux 鼠标捕获模式下强制拉取普通文本选区
      macOptionClickForcesSelection: true,
      minimumContrastRatio: terminalMinContrast(),
      allowProposedApi: true,
      linkHandler: {
        activate(event, uri) {
          if (event.metaKey || event.ctrlKey) {
            const ed = terminalExternalEditor();
            openExternal(uri, ed !== "reveal" ? { editor: ed } : undefined).catch((err) =>
              console.warn("[terminal] openExternal failed", err),
            );
          }
        },
      },
      vtExtensions: {
        // 原生 Kitty Keyboard Protocol (CSI =|?|>|< u):Claude Code / Codex / Neovim 自动协商增强键码
        kittyKeyboard: true,
        // Windows ConPTY 下支持 DECSET 9001 Win32 Input Mode
        win32InputMode: isWindowsPlatform(),
      },
      theme: initialXtermTheme,
    });

    fit = new FitAddon();
    term.loadAddon(fit);
    const unicode = new UnicodeGraphemesAddon();
    term.loadAddon(unicode);
    term.unicode.activeVersion = "15-graphemes";

    // 搜索(浮层 UI 自渲,见 return)
    search = new SearchAddon();
    term.loadAddon(search);
    // G5:序列化 addon(会话 scrollback 快照),纯读缓冲,不影响渲染 / CJK / fit。
    serialize = new SerializeAddon();
    term.loadAddon(serialize);
    // n / total 计数:addon 每次定位后 emit resultIndex / resultCount
    search.onDidChangeResults(({ resultIndex, resultCount }) => {
      setSearchCounter(resultCount > 0 ? { idx: resultIndex + 1, total: resultCount } : null);
    });

    // URL Cmd+Click 打开 — handler 仅在按住 modifier 时触发
    // 否则单击不响应,避免误触
    const webLinks = new WebLinksAddon((event, uri) => {
      if (!(event.metaKey || event.ctrlKey)) return;
      openExternal(uri).catch((err) => console.warn("[terminal] openExternal failed", err));
    });
    term.loadAddon(webLinks);

    // OSC 133 命令边界注册:记录 prompt 锚点、prompt 结束列(133;B)与输出起止行(133;C / 133;D)
    osc133Dispose = term.parser.registerOscHandler(133, (data) => {
      if (!term) return true;
      const kind = data[0];
      if (kind === "A") {
        pruneDisposedBlocks();
        const prev = commandBlocks[commandBlocks.length - 1];
        if (prev && prev.outputStartMarker && !prev.outputEndMarker) {
          prev.outputEndMarker = term.registerMarker(0) ?? null;
        }
        const pm = term.registerMarker(0);
        if (pm) {
          commandBlocks.push({
            promptMarker: pm,
            outputStartMarker: null,
            outputEndMarker: null,
          });
          if (commandBlocks.length > MAX_COMMAND_BLOCKS) {
            const dropped = commandBlocks.shift();
            dropped?.promptMarker.dispose();
            dropped?.outputStartMarker?.dispose();
            dropped?.outputEndMarker?.dispose();
          }
        }
      } else if (kind === "B") {
        const buf = term.buffer.active;
        osc133PromptEnd = {
          absRow: buf.baseY + buf.cursorY,
          col0: buf.cursorX,
        };
      } else if (kind === "C") {
        const m = term.registerMarker(0);
        if (m) {
          const cur = commandBlocks[commandBlocks.length - 1];
          if (cur && !cur.outputStartMarker) {
            cur.outputStartMarker = m;
          } else {
            const pm = term.registerMarker(0);
            if (pm) {
              commandBlocks.push({
                promptMarker: pm,
                outputStartMarker: m,
                outputEndMarker: null,
              });
            } else {
              m.dispose();
            }
          }
        }
      } else if (kind === "D") {
        const cur = commandBlocks[commandBlocks.length - 1];
        if (cur && cur.outputStartMarker && !cur.outputEndMarker) {
          cur.outputEndMarker = term.registerMarker(0) ?? null;
        }
      }
      return true;
    });

    // 文件路径(绝对 / ~ / Windows 盘符 / 相对路径)与跨折行 URL link provider — 要求 Cmd/Ctrl + Click
    term.registerLinkProvider({
      provideLinks(bufferLineNumber, callback) {
        if (!term) return callback(undefined);
        const links = scanBufferLineLinks(term, bufferLineNumber, (e, item) => {
          if (!(e.metaKey || e.ctrlKey)) return;
          void (async () => {
            const ed = terminalExternalEditor();
            const isUrl = /^https?:\/\//i.test(item.target);
            if (isUrl) {
              await openExternal(item.target);
              return;
            }
            const target =
              ed === "reveal" || ed === "system"
                ? item.target.replace(/:\d+(?::\d+)?$/, "")
                : item.target;
            let cwd: string | null = null;
            if (item.isRelative && terminalId !== null) {
              cwd = await getTerminalCwd(terminalId).catch(() => null);
            }
            const opts =
              cwd !== null || ed !== "reveal"
                ? { cwd, editor: ed !== "reveal" ? ed : null }
                : undefined;
            await openExternal(target, opts);
          })().catch((err) => console.warn("[terminal] open path failed", err));
        });
        callback(links.length > 0 ? links : undefined);
      },
    });

    term.open(hostEl);

    // CJK IME composition 守门.
    //   claude-code#1547 (241👍) / #8405 (95👍) 都是 IME 合成期间 Enter
    //   被误当作"提交命令"送 PTY. 根因: xterm.js 默认在 keydown 里直接
    //   送数据, 不区分 isComposing.
    //   修法: customKeyEventHandler 返回 false 时 xterm.js 跳过该 keydown,
    //   把字符交给 IME 完成合成. compositionend 由 xterm.js textarea 自身
    //   产生完整 input event 走 onData 路径 -> 一次性原子推到 PTY.
    //   keyCode 229(IME 已吞键)也一律拦下:字符的实际投递统一走 onHostInputCapture
    //   的事件驱动直送(见其注释),xterm 的 keydown 差分路径不再参与 —— 路径唯一,
    //   不存在双发,也不赌第三方 IME 异步 insertText 的落值时序。
    term.attachCustomKeyEventHandler((e) => {
      if (e.type === "keyup" && e.code && suppressedKeyCodes.delete(e.code)) {
        return false;
      }
      if (composing || e.isComposing || e.keyCode === 229) {
        if (e.keyCode === 229) {
          const core = (
            term as (XTerm & { _core?: { _keyPressHandled?: boolean } }) | null
          )?._core;
          if (core) core._keyPressHandled = false;
        }
        if (e.type === "keydown" && e.code) suppressedKeyCodes.add(e.code);
        return false;
      }
      const xt = term as (XTerm & {
        _core?: { coreService?: { kittyKeyboard?: { flags?: number } } };
      }) | null;
      const kittyFlags = xt?._core?.coreService?.kittyKeyboard?.flags ?? 0;
      const enhancedKeys = Boolean(xt?.modes.win32InputMode) || (kittyFlags & 0b1011) !== 0;

      // Shift+Enter 换行:
      // - 若 TUI 已启用 Kitty Keyboard Protocol 或 Win32 Input Mode → 放行给 xterm 6.1 原生编码(如 CSI 13;2u)
      // - 否则(普通 shell / 未协商 Kitty 的 CLI)→ 发送行业通用 ESC+CR (\x1b\r)
      if (e.key === "Enter" && e.shiftKey && !e.ctrlKey && !e.altKey && !e.metaKey) {
        if (enhancedKeys) return true;
        if (e.type === "keydown") {
          if (e.code) suppressedKeyCodes.add(e.code);
          e.preventDefault();
          term?.input("\x1b\r", true);
        }
        return false;
      }

      // 自然文本编辑键位(Ghostty / iTerm2 Natural Text Editing):
      //   - macOS Cmd+Left / Cmd+Right / Cmd+Backspace → 跳行首(\x01) / 跳行尾(\x05) / 删至行首(\x15)
      //   - Option/Alt+Left / Right / Backspace(非增强键盘协议、非 AltGr)→ 按词左移(\x1bb) / 右移(\x1bf) / 删词(\x1b\x7f)
      if (isMacPlatform() && e.metaKey && !e.ctrlKey && !e.altKey && !e.shiftKey) {
        const cmdSeq =
          e.key === "ArrowLeft"
            ? "\x01"
            : e.key === "ArrowRight"
              ? "\x05"
              : e.key === "Backspace"
                ? "\x15"
                : null;
        if (cmdSeq !== null) {
          if (e.type === "keydown") {
            if (e.code) suppressedKeyCodes.add(e.code);
            e.preventDefault();
            term?.input(cmdSeq, true);
          }
          return false;
        }
      }
      if (
        !enhancedKeys &&
        e.altKey &&
        !e.ctrlKey &&
        !e.metaKey &&
        !e.shiftKey &&
        !e.getModifierState?.("AltGraph")
      ) {
        const altSeq =
          e.key === "ArrowLeft"
            ? "\x1bb"
            : e.key === "ArrowRight"
              ? "\x1bf"
              : e.key === "Backspace"
                ? "\x1b\x7f"
                : null;
        if (altSeq !== null) {
          if (e.type === "keydown") {
            if (e.code) suppressedKeyCodes.add(e.code);
            e.preventDefault();
            term?.input(altSeq, true);
          }
          return false;
        }
      }
      if (e.type === "keydown" && e.code) suppressedKeyCodes.delete(e.code);
      return true;
    });
    // compositionstart/end 在 xterm 自己的隐藏 textarea 上触发 — 在此订阅维护合成态。
    const ta = term.textarea;
    if (ta) {
      ta.addEventListener("compositionstart", onCompositionStart);
      ta.addEventListener("compositionend", onCompositionEnd);
      ta.addEventListener("compositioncancel", onCompositionReset);
      ta.addEventListener("blur", onTextareaBlur);
    }
    // 直送监听挂 hostEl capture(不挂 textarea):见 onHostInputCapture 注释。
    // 附带的好处:renderer 整层重建(repairTick)不触碰 hostEl,监听天然存活。
    hostEl.addEventListener("input", onHostInputCapture, true);
    hostEl.addEventListener("mousedown", onHostMouseDown);
    hostEl.addEventListener("mouseup", onHostMouseUp);

    // 跟踪滚动状态(驱动「↓ 回到底部 / 新输出」悬浮胶囊)与选中自动复制
    const syncScrollState = () => {
      if (!term) return;
      const buf = term.buffer.active;
      const up = buf.baseY - buf.viewportY > 1;
      setScrolledUp(up);
      if (!up) setHasUnreadBelow(false);
    };
    onScrollDispose = term.onScroll(() => syncScrollState());
    onWriteParsedDispose = term.onWriteParsed(() => syncScrollState());
    onSelectionDispose = term.onSelectionChange(() => {
      if (!terminalCopyOnSelect() || !term) return;
      const sel = term.getSelection();
      if (sel) {
        writeClipboardText(normalizeGraphemes(sel)).catch(console.error);
      }
    });

    requestAnimationFrame(async () => {
      if (disposed) return;
      try {
        tryFit();
      } catch (e) {
        console.warn("[terminal] initial tryFit failed", e);
      }
      // 修 race:首次 mount 时 Tauri Channel bridge 可能未完全就绪,
      // shell 启动写 prompt 时 channel.send 静默丢弃。让 microtask 跑一轮再 spawn。
      await new Promise((r) => setTimeout(r, 50));
      // 50ms 窗口内组件可能已卸载;此刻 onCleanup 已执行(terminalId 仍为 null,
      // 它清理不到尚未分配的 PTY),直接退出,避免注册永不释放的资源。
      if (disposed || !term) return;
      // 50ms 等待期间 WebGL 挂载与父容器 flex/grid 可能刚稳定,spawn 前再 fit 一次确保首帧尺寸准确。
      try {
        tryFit();
      } catch (e) {
        console.warn("[terminal] pre-spawn tryFit failed", e);
      }
      let pendingChunks: Uint8Array[] | null = [];
      const channel = new Channel<number[] | Uint8Array>();
      channel.onmessage = (data: number[] | Uint8Array) => {
        const bytes = data instanceof Uint8Array ? data : Uint8Array.from(data);
        if (pendingChunks !== null) {
          pendingChunks.push(bytes);
        } else {
          if (scrolledUp()) setHasUnreadBelow(true);
          term?.write(bytes);
        }
      };

      try {
        // spawn 新 terminal 关联到该 task(slot 幂等:后端已绑则 attach)
        // 捕获当前实例:new Channel() 等调用会重置 TS 对闭包 let 的 narrowing
        const xt = term;
        // G5:重启后回放该 task/slot 的旧 scrollback。peek 不消费——等 spawn 返回后再决定:
        // 全新 PTY 先写本地快照再 flush 缓冲 chunk;attach 命中则跳过本地快照直接 flush ring 回放。
        const snapKey = props.slotId !== undefined ? `${props.taskId}:${props.slotId}` : null;
        const restored = snapKey ? peekScrollback(snapKey) : null;
        let initialCwd: string | null = null;
        if (props.resolveInitialCwd) {
          try {
            initialCwd = (await props.resolveInitialCwd()) ?? null;
          } catch {
            initialCwd = null;
          }
        }
        if (disposed || !term) return;
        const opts = {
          rows: xt.rows,
          cols: xt.cols,
          cwd: initialCwd,
          command: null,
          args: null,
          env: null,
        };
        const r = await spawnTerminalInTask(props.taskId, props.slotId ?? null, opts, channel);
        terminalId = r.terminal_id;
        sinkId = r.sink_id ?? null;
        // spawn/attach await 期间组件可能已卸载:onCleanup 此前以 terminalId===null
        // 退出,清理不到刚分配的 PTY/sink — 这里补做 teardown 并停止注册监听器。
        if (disposed || !term) {
          pendingChunks = null;
          teardownPty();
          return;
        }
        if (sinkId === null && restored && snapKey) {
          // 真·全新 spawn 且本组件存活:本地快照在 PTY 首包之前写入,然后消费
          xt.write(restored);
          xt.write(RESTORE_SEPARATOR);
          commitScrollback(snapKey);
        }
        // sinkId !== null(attach 到已存活 PTY):跳过本地快照、不调用 xt.reset(),
        // 后端 scrollback ring 回放已在 pendingChunks 或紧随其后到达。
        const queued = pendingChunks;
        pendingChunks = null;
        if (queued) {
          for (const c of queued) xt.write(c);
        }
        // 捕获当前实例:后续函数调用会重置 TS 对闭包 let 变量的 narrowing,
        // 且 onCleanup 可能把 term 置 null;用 const 捕获既类型安全又锁定当前实例。
        const xterm = term;
        setHostAttrs(terminalId);
        props.onReady?.(terminalId);

        // 注册到 focus registry, picker / dialog 关闭后能让 xterm 拿回焦点.
        //   仅赋值给同步声明的 unregisterFocus;注销由组件级 onCleanup 调用
        //   (在异步上下文里调 onCleanup owner 已丢失,会被静默忽略)。
        unregisterFocus = registerTerminalFocus(terminalId, () => {
          term?.focus();
        });

        // G5:注册 scrollback 序列化(仅 task 终端 + 主 spawn 视图;attach 副本不重复存)。
        if (sinkId === null && props.slotId !== undefined) {
          unregisterSnapshot = registerScrollbackSnapshot(
            `${props.taskId}:${props.slotId}`,
            () => serialize?.serialize({ scrollback: 1000 }) ?? "",
          );
        }

        onDataDispose = xterm.onData((data: string) => {
          if (terminalId === null) return;
          writePty(terminalId, ENCODER.encode(data)).catch((err) => {
            console.error("[terminal] writePty failed", err);
          });
        });
        onResizeDispose = xterm.onResize(() => {
          syncPtySize();
        });
        // 挂载后立即对账一次:
        //   1. await spawnTerminalInTask 期间若布局改变(彼时 onResize 尚未注册),tryFit() 捕获最新尺寸;
        //   2. sinkId !== null(如浮窗 attach 已有共享 PTY)时后端 attach_sink 不按 opts 改 PTY 尺寸,
        //      且首次 IntersectionObserver 因 terminalId===null 早退 —— 此处若本视图可见则立即同步 PTY,
        //      消除首次点击前的前后端列数失同步窗口。
        tryFit();
        if (sinkId !== null || xterm.rows !== opts.rows || xterm.cols !== opts.cols) {
          syncPtySize();
        }

        // Tauri 2 native drag-drop — 仅处理 drop 事件;事件全 webview 广播,
        // 按 hostEl 的 viewport 矩形过滤,确保多终端布局下命中正确实例
        try {
          dragDropUnlisten = await getCurrentWebview().onDragDropEvent((event) => {
            if (event.payload.type !== "drop") return;
            if (disposed || !term || terminalId === null) return;
            // 顶层打开了模态对话框(新建任务/设置/关闭确认等)时不向底层被遮挡终端粘贴路径
            if (document.querySelector('[role="dialog"][aria-modal="true"]')) return;
            const paths = event.payload.paths ?? [];
            if (paths.length === 0) return;
            const r = hostEl.getBoundingClientRect();
            // Windows WebView2 drag-drop 回调给物理像素坐标,需除以 devicePixelRatio 对齐 CSS 像素
            const scale = isWindowsPlatform() ? window.devicePixelRatio || 1 : 1;
            const x = event.payload.position.x / scale;
            const y = event.payload.position.y / scale;
            if (x < r.left || x > r.right || y < r.top || y > r.bottom) return;
            // 命中点最顶层的 terminal host 才接收,避免被遮挡的终端误收路径文本。
            const topHost = document
              .elementsFromPoint(x, y)
              .find((el) => el.hasAttribute("data-terminal-id"));
            if (topHost && topHost !== hostEl) return;
            const text = shellQuotePaths(paths);
            term.paste(text);
          });
          // 订阅返回前组件可能已卸载:onCleanup 调过的 dragDropUnlisten?.() 此时还是 null,
          // 监听器永不释放 — 这里立即注销并退出,不再注册 window 监听器。
          if (disposed) {
            dragDropUnlisten?.();
            dragDropUnlisten = null;
            return;
          }
        } catch (e) {
          console.warn("[terminal] drag-drop subscribe failed", e);
        }

        // 粘贴图片/文本 — 双入口 window 级 capture(键盘 + 右键菜单)
        window.addEventListener("keydown", onWinKeydown, true);
        window.addEventListener("paste", onWinPaste, true);
        // 拦截 WKWebView 默认右键(Cut/Copy/Paste/Spelling/AutoFill…),
        // 改用自定义 i18n ContextMenu(仅终端区生效)
        hostEl.addEventListener("contextmenu", onHostContextMenu);
        // Cmd+C / 自动复制与右键菜单 Copy 走同一 grapheme 守门:xterm 选区可能切在宽字符
        // /代理对/ZWJ 中间,normalizeGraphemes 防撕裂(CJK 一等公民红线)。
        hostEl.addEventListener("copy", onHostCopy, true);
      } catch (e) {
        console.error("[terminal] spawn failed", e);
      }
    });

    resizeObserver = new ResizeObserver(() => {
      scheduleResizeFit();
    });
    resizeObserver.observe(hostEl);

    // 兜底:多次延迟 fit,覆盖
    //   - 首帧 hostEl 还是 0 高度(被 display:none 父级遮)
    //   - parent layout 在后续 frame 才 settle(grid + flex 链)
    //   - 切换任务从 display:none → block 后 ResizeObserver 偶有不触发
    for (const ms of [0, 50, 200, 600, 1500]) {
      setTimeout(() => requestAnimationFrame(tryFit), ms);
    }

    // 聚焦对账(挂载即注册,spawn 前 reconcileSize 有 terminalId 守卫自然 no-op):
    // 点进终端 / app 焦点回归 → fit + PTY 尺寸断言,详见 reconcileSize 注释。
    hostEl.addEventListener("focusin", reconcileSize);
    window.addEventListener("focus", onWinFocus);

    // 父级 display:none ↔ block 切换时,IntersectionObserver 触发 fit
    // (ResizeObserver 对该转换不可靠)。初始回调即决定首次 WebGL 挂载;
    // 隐藏时释放 WebGL(退 DOM),避免占用 WebKit 的上下文配额。
    const io = new IntersectionObserver(
      (entries) => {
        for (const e of entries) {
          if (!e.isIntersecting) {
            isVisible = false;
            disposeRenderer();
            continue;
          }
          isVisible = true;
          // 变可见:挂 WebGL + fit + 反污染(尺寸不一致则清屏重绘)+ 重同步滚动区,详见 onBecameVisible。
          requestAnimationFrame(() => {
            void onBecameVisible();
          });
          // 首帧 hostEl 可能 0 高度致 syncScrollArea 读到错尺寸,稍后再校正一次兜底。
          setTimeout(() => {
            if (disposed) return;
            requestAnimationFrame(resyncScroll);
          }, 120);
        }
      },
      { threshold: 0 },
    );
    io.observe(hostEl);
    intersectionObserver = io;
  });

  // 主题变化时立即应用到 xterm
  createEffect(() => {
    if (term && props.theme) {
      term.options.theme = toXtermTheme(props.theme);
    }
  });

  // 字号变化时立即应用 + refit(字号变了 row/col 跟着变)
  //  reflow + glyph metrics 重新测量跨多 frame,
  //  单次 RAF fit 会拿到陈旧 char 宽度,导致文字挤在左侧.
  //  多次延迟 fit 覆盖 reflow 不同阶段的稳定时点.
  createEffect(() => {
    const px = fontSize();
    if (!term) return;
    term.options.fontSize = Math.max(4, Math.round(px));
    for (const ms of [0, 50, 200]) {
      setTimeout(() => requestAnimationFrame(tryFit), ms);
    }
  });

  // 字体族 / 行高变化:改 glyph 度量,需 refit(同字号逻辑)
  createEffect(() => {
    const family = terminalFontFamily();
    const lh = terminalLineHeight();
    if (!term) return;
    term.options.fontFamily = family;
    term.options.lineHeight = lh;
    for (const ms of [0, 50, 200]) {
      setTimeout(() => requestAnimationFrame(tryFit), ms);
    }
  });

  // 光标样式 / 闪烁 / 最小对比度变化:不影响布局,直接改 options
  createEffect(() => {
    const style = terminalCursorStyle();
    const blink = terminalCursorBlink();
    const contrast = terminalMinContrast();
    if (!term) return;
    term.options.cursorStyle = style;
    term.options.cursorBlink = blink;
    term.options.minimumContrastRatio = contrast;
  });

  // GPU 渲染层自愈:订阅 module 级 repairTick(触发源与"为什么是整层重建
  // 而非 clearTextureAtlas"见文件顶部注释)。
  // 首跑 = mount 当下(addon 刚挂),跳过;之后每次 tick 重建。
  // DOM fallback(gpuDisabled)时 rebuildRenderer 自然 no-op。
  createEffect<number>((prev) => {
    const tick = repairTick();
    if (tick !== prev) rebuildRenderer();
    return tick;
  }, repairTick());

  // 右键菜单打开时按 Escape 关闭
  createEffect(() => {
    if (!ctxMenu()) return;
    const onEsc = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        closeCtxMenu();
      }
    };
    window.addEventListener("keydown", onEsc, true);
    onCleanup(() => window.removeEventListener("keydown", onEsc, true));
  });

  onCleanup(() => {
    // 卸载守卫:让仍在排队/await 中的异步 spawn 续体知道组件已销毁,
    // 续体会自行 teardownPty 并跳过 window 监听器注册。
    disposed = true;
    if (fitRetryTimer !== null) {
      clearTimeout(fitRetryTimer);
      fitRetryTimer = null;
    }
    if (resizeFitTimer !== null) {
      clearTimeout(resizeFitTimer);
      resizeFitTimer = null;
    }
    if (promptFlashTimer !== null) {
      clearTimeout(promptFlashTimer);
      promptFlashTimer = null;
    }
    onDataDispose?.dispose();
    onResizeDispose?.dispose();
    onScrollDispose?.dispose();
    onWriteParsedDispose?.dispose();
    onSelectionDispose?.dispose();
    osc133Dispose?.dispose();
    for (const b of commandBlocks) {
      b.promptMarker.dispose();
      b.outputStartMarker?.dispose();
      b.outputEndMarker?.dispose();
    }
    commandBlocks.length = 0;
    dragDropUnlisten?.();
    unregisterFocus?.();
    unregisterSnapshot?.();
    window.removeEventListener("keydown", onWinKeydown, true);
    window.removeEventListener("paste", onWinPaste, true);
    window.removeEventListener("focus", onWinFocus);
    hostEl?.removeEventListener("contextmenu", onHostContextMenu);
    hostEl?.removeEventListener("copy", onHostCopy, true);
    hostEl?.removeEventListener("focusin", reconcileSize);
    hostEl?.removeEventListener("mousedown", onHostMouseDown);
    hostEl?.removeEventListener("mouseup", onHostMouseUp);
    term?.textarea?.removeEventListener("compositionstart", onCompositionStart);
    term?.textarea?.removeEventListener("compositionend", onCompositionEnd);
    term?.textarea?.removeEventListener("compositioncancel", onCompositionReset);
    term?.textarea?.removeEventListener("blur", onTextareaBlur);
    suppressedKeyCodes.clear();
    if (finalizingTimer !== null) clearTimeout(finalizingTimer);
    hostEl?.removeEventListener("input", onHostInputCapture, true);
    resizeObserver?.disconnect();
    intersectionObserver?.disconnect();
    // 三态 PTY cleanup(见 teardownPty 注释):
    //   1. attach → 只 detach 不杀 PTY
    //   2. slot 幂等 → 不动 PTY(可能另一视图还在用 / 用户切回来时复用)
    //   3. 独立 spawn → unmount 即杀 PTY
    teardownPty();
    disposeRenderer();
    if (hostEl) {
      delete (hostEl as unknown as { __vibeterm_term__?: XTerm | null }).__vibeterm_term__;
    }
    term?.dispose();
    term = null;
  });

  // 搜索浮层 — 输入框 + 上/下/关闭;Enter=findNext,Shift+Enter=findPrev,Esc=close
  const onSearchKeydown = (e: KeyboardEvent) => {
    if (e.key === "Escape") {
      e.preventDefault();
      closeSearch();
      return;
    }
    if (e.key === "Enter") {
      e.preventDefault();
      if (e.shiftKey) findPrev();
      else findNext();
    }
  };

  return (
    <div
      style={{
        position: "relative",
        width: "100%",
        height: "100%",
        padding: `${terminalPaddingY()}px ${terminalPaddingX()}px`,
        "box-sizing": "border-box",
        background: "var(--color-bg)",
      }}
    >
      <div
        ref={hostEl}
        class="terminal-host"
        data-testid="terminal-host"
        style={{ width: "100%", height: "100%" }}
      />
      <Show when={searchOpen()}>
        <div
          data-testid="terminal-search"
          style={{
            position: "absolute",
            top: "8px",
            right: "16px",
            background: "var(--color-surface)",
            border: "1px solid var(--color-border)",
            "border-radius": "6px",
            padding: "4px 6px",
            display: "flex",
            "align-items": "center",
            gap: "4px",
            "box-shadow": "0 4px 12px rgba(0,0,0,0.4)",
            "z-index": 5,
          }}
        >
          <input
            ref={searchInputEl}
            data-testid="terminal-search-input"
            value={searchTerm()}
            onInput={(e) => {
              const v = e.currentTarget.value;
              setSearchTerm(v);
              // 增量搜索:每次按键即时找一次(addon 内部 debounced)
              if (v && search) {
                try {
                  search.findNext(v, buildSearchOpts());
                } catch {
                  setSearchCounter(null);
                }
              } else {
                search?.clearDecorations();
                setSearchCounter(null);
              }
            }}
            onKeyDown={onSearchKeydown}
            placeholder={t("terminal.search.placeholder")}
            style={{
              background: "transparent",
              border: "none",
              outline: "none",
              color: "var(--color-text)",
              "font-size": "12px",
              width: "168px",
            }}
          />
          <button
            type="button"
            data-testid="terminal-search-case"
            title={t("terminal.search.match_case")}
            onClick={() => {
              setSearchCaseSensitive((v) => !v);
              findNext();
            }}
            style={{
              ...searchBtnStyle(),
              "font-weight": 600,
              color: searchCaseSensitive() ? "var(--color-accent)" : "var(--color-text-2)",
              background: searchCaseSensitive() ? "var(--color-accent-subtle)" : "transparent",
              "border-radius": "3px",
            }}
          >
            Aa
          </button>
          <button
            type="button"
            data-testid="terminal-search-regex"
            title={t("terminal.search.regex")}
            onClick={() => {
              setSearchRegex((v) => !v);
              findNext();
            }}
            style={{
              ...searchBtnStyle(),
              "font-family": "var(--font-mono)",
              "font-weight": 600,
              color: searchRegex() ? "var(--color-accent)" : "var(--color-text-2)",
              background: searchRegex() ? "var(--color-accent-subtle)" : "transparent",
              "border-radius": "3px",
            }}
          >
            .*
          </button>
          <Show when={searchCounter()}>
            {(c) => (
              <span
                data-testid="terminal-search-count"
                style={{
                  "font-size": "11px",
                  color: "var(--color-text-2)",
                  "font-variant-numeric": "tabular-nums",
                  "white-space": "nowrap",
                  "padding-right": "2px",
                }}
              >
                {c().idx}/{c().total}
              </span>
            )}
          </Show>
          <button
            type="button"
            title={t("terminal.search.prev")}
            onClick={findPrev}
            style={searchBtnStyle()}
          >
            ↑
          </button>
          <button
            type="button"
            title={t("terminal.search.next")}
            onClick={findNext}
            style={searchBtnStyle()}
          >
            ↓
          </button>
          <button
            type="button"
            title={t("terminal.search.close")}
            onClick={closeSearch}
            style={searchBtnStyle()}
          >
            ×
          </button>
        </div>
      </Show>

      {/* OSC 133 命令跳转视觉定位高亮条 */}
      <Show when={promptFlashTopPx()}>
        {(topPx) => (
          <div
            aria-hidden="true"
            style={{
              position: "absolute",
              left: "4px",
              right: "14px",
              top: `${topPx()}px`,
              height: "20px",
              background: "var(--color-accent-subtle)",
              "border-left": "3px solid var(--color-accent)",
              "border-radius": "2px",
              "pointer-events": "none",
              "z-index": 4,
            }}
          />
        )}
      </Show>

      {/* 上翻历史时的「↓ 回到底部 / 新输出」悬浮小胶囊 */}
      <Show when={scrolledUp()}>
        <button
          type="button"
          data-testid="terminal-scroll-bottom-pill"
          onClick={() => {
            lastJumpedPromptLine = null;
            term?.scrollToBottom();
            setScrolledUp(false);
            setHasUnreadBelow(false);
            term?.focus();
          }}
          style={{
            position: "absolute",
            bottom: "12px",
            right: "18px",
            display: "inline-flex",
            "align-items": "center",
            gap: "6px",
            padding: "4px 10px",
            background: "var(--color-surface)",
            color: hasUnreadBelow() ? "var(--color-accent)" : "var(--color-text)",
            border: `1px solid ${hasUnreadBelow() ? "var(--color-accent)" : "var(--color-border)"}`,
            "border-radius": "999px",
            "font-size": "11px",
            "font-weight": 500,
            cursor: "pointer",
            "box-shadow": "0 4px 12px rgba(0,0,0,0.35)",
            "z-index": 5,
          }}
        >
          {hasUnreadBelow() && (
            <span
              style={{
                width: "6px",
                height: "6px",
                "border-radius": "50%",
                background: "var(--color-accent)",
              }}
            />
          )}
          <span>↓ {hasUnreadBelow() ? t("terminal.scroll.new_output") : t("terminal.scroll.to_bottom")}</span>
        </button>
      </Show>

      {/* QuickSelect 无鼠标角标提取浮层 */}
      <Show when={quickSelectState()} keyed>
        {(qs) => (
          <QuickSelectOverlay
            hints={qs.hints}
            cellWidth={qs.cellWidth}
            cellHeight={qs.cellHeight}
            offsetLeft={qs.offsetLeft}
            offsetTop={qs.offsetTop}
            onPick={(picked, mode) => {
              setQuickSelectState(null);
              if (mode === "insert") {
                term?.paste(picked);
              } else {
                writeClipboardText(normalizeGraphemes(picked)).catch(console.error);
              }
              requestAnimationFrame(() => term?.focus());
            }}
            onClose={() => {
              setQuickSelectState(null);
              requestAnimationFrame(() => term?.focus());
            }}
          />
        )}
      </Show>

      {/* 非 Bracketed-Paste 多行粘贴安全确认框 */}
      <Show when={pendingPasteText()} keyed>
        {(raw) => {
          const lineCount = () => raw.split(/\r\n|\r|\n/).length;
          const preview = () =>
            raw
              .split(/\r\n|\r|\n/)
              .slice(0, 4)
              .join("\n");
          const closeConfirm = () => {
            setPendingPasteText(null);
            requestAnimationFrame(() => term?.focus());
          };
          return (
            <div
              data-testid="terminal-paste-confirm"
              onClick={closeConfirm}
              style={{
                position: "absolute",
                inset: 0,
                background: "rgba(0,0,0,0.45)",
                display: "flex",
                "align-items": "center",
                "justify-content": "center",
                "z-index": 9,
              }}
            >
              <div
                onClick={(e) => e.stopPropagation()}
                style={{
                  background: "var(--color-surface)",
                  border: "1px solid var(--color-border)",
                  "border-radius": "8px",
                  padding: "14px 16px",
                  width: "min(420px, calc(100% - 24px))",
                  "box-shadow": "0 10px 28px rgba(0,0,0,0.5)",
                  display: "flex",
                  "flex-direction": "column",
                  gap: "10px",
                }}
              >
                <div style={{ "font-size": "13px", "font-weight": 600, color: "var(--color-text)" }}>
                  {t("terminal.paste_confirm.title", { count: String(lineCount()) })}
                </div>
                <div style={{ "font-size": "11px", color: "var(--color-text-2)", "line-height": "1.5" }}>
                  {t("terminal.paste_confirm.desc")}
                </div>
                <pre
                  style={{
                    margin: 0,
                    padding: "8px",
                    background: "var(--color-bg)",
                    border: "1px solid var(--color-border)",
                    "border-radius": "4px",
                    "font-family": "var(--font-mono)",
                    "font-size": "11px",
                    color: "var(--color-text)",
                    "max-height": "88px",
                    overflow: "auto",
                    "white-space": "pre-wrap",
                    "word-break": "break-all",
                  }}
                >
                  {preview()}
                </pre>
                <div style={{ display: "flex", "justify-content": "flex-end", gap: "8px" }}>
                  <button
                    type="button"
                    onClick={closeConfirm}
                    style={{
                      padding: "4px 10px",
                      background: "transparent",
                      color: "var(--color-text-2)",
                      border: "1px solid var(--color-border)",
                      "border-radius": "4px",
                      cursor: "pointer",
                      "font-size": "12px",
                    }}
                  >
                    {t("dialog.cancel")}
                  </button>
                  <button
                    type="button"
                    data-testid="terminal-paste-trim-btn"
                    onClick={() => {
                      const trimmed = raw.replace(/[\r\n]+$/, "");
                      setPendingPasteText(null);
                      if (trimmed) term?.paste(trimmed);
                      requestAnimationFrame(() => term?.focus());
                    }}
                    style={{
                      padding: "4px 10px",
                      background: "transparent",
                      color: "var(--color-text)",
                      border: "1px solid var(--color-border)",
                      "border-radius": "4px",
                      cursor: "pointer",
                      "font-size": "12px",
                    }}
                  >
                    {t("terminal.paste_confirm.paste_trimmed")}
                  </button>
                  <button
                    type="button"
                    data-testid="terminal-paste-anyway-btn"
                    onClick={() => {
                      setPendingPasteText(null);
                      term?.paste(raw);
                      requestAnimationFrame(() => term?.focus());
                    }}
                    style={{
                      padding: "4px 10px",
                      background: "var(--color-accent)",
                      color: "var(--color-bg)",
                      border: "none",
                      "border-radius": "4px",
                      cursor: "pointer",
                      "font-size": "12px",
                      "font-weight": 600,
                    }}
                  >
                    {t("terminal.paste_confirm.paste_anyway")}
                  </button>
                </div>
              </div>
            </div>
          );
        }}
      </Show>
      {/* keyed:每次右键都重建菜单 DOM,ref 里的视口夹取才会对新坐标重跑 */}
      <Show when={ctxMenu()} keyed>
        {(m) => (
          // Portal 到 body:逃出容器的 stacking context,避免菜单被相邻面板遮挡。
          <Portal>
            {/* 全屏隐形 backdrop:点空白处或滚轮关闭 */}
            <div
              onClick={closeCtxMenu}
              onContextMenu={(e) => {
                e.preventDefault();
                closeCtxMenu();
              }}
              onWheel={closeCtxMenu}
              style={{
                position: "fixed",
                inset: 0,
                "z-index": 10000,
              }}
            />
            <div
              data-testid="terminal-ctxmenu"
              ref={menuClampRef(m.x, m.y)}
              style={{
                position: "fixed",
                left: `${m.x}px`,
                top: `${m.y}px`,
                background: "var(--color-surface)",
                border: "1px solid var(--color-border)",
                "border-radius": "6px",
                padding: "4px",
                "box-shadow": "0 8px 24px rgba(0,0,0,0.35)",
                "z-index": 10001,
                "min-width": "160px",
                "font-size": "13px",
                color: "var(--color-text)",
                "user-select": "none",
              }}
            >
              <CtxItem
                label={t("ctxmenu.terminal.copy")}
                disabled={!m.hasSel}
                onClick={() => {
                  const sel = term?.getSelection() ?? "";
                  if (sel) {
                    // Rust 侧 arboard 写剪贴板 —— navigator.clipboard 在右键菜单
                    // 焦点漂移后会静默失败(尤其 Windows WebView2)。
                    writeClipboardText(normalizeGraphemes(sel)).catch(console.error);
                  }
                  closeCtxMenu();
                }}
              />
              <CtxItem
                label={t("ctxmenu.terminal.paste")}
                onClick={() => {
                  closeCtxMenu();
                  void doPaste("ctxmenu");
                }}
              />
              <CtxItem
                label={t("ctxmenu.terminal.select_all")}
                onClick={() => {
                  term?.selectAll();
                  closeCtxMenu();
                }}
              />
              <CtxItem
                testid="ctxmenu-copy-cmd-output"
                label={t("ctxmenu.terminal.copy_output")}
                disabled={!m.cmdOutput}
                onClick={() => {
                  if (m.cmdOutput) {
                    writeClipboardText(normalizeGraphemes(m.cmdOutput)).catch(console.error);
                  }
                  closeCtxMenu();
                }}
              />
              <CtxSep />
              <CtxItem
                label={t("ctxmenu.terminal.find")}
                onClick={() => {
                  closeCtxMenu();
                  openSearchOverlay();
                }}
              />
              <CtxItem
                testid="ctxmenu-quick-select"
                label={t("ctxmenu.terminal.quick_select")}
                onClick={() => {
                  closeCtxMenu();
                  openQuickSelect();
                }}
              />
              <CtxItem
                label={t("ctxmenu.terminal.clear")}
                onClick={() => {
                  term?.clear();
                  closeCtxMenu();
                }}
              />
              <Show when={props.extraMenuItems && props.extraMenuItems.length > 0}>
                <CtxSep />
                <For each={props.extraMenuItems}>
                  {(item) => (
                    <CtxItem
                      testid={item.testid}
                      label={item.label}
                      onClick={() => {
                        closeCtxMenu();
                        item.onClick();
                      }}
                    />
                  )}
                </For>
              </Show>
            </div>
          </Portal>
        )}
      </Show>
    </div>
  );
}

function CtxItem(props: { label: string; onClick: () => void; disabled?: boolean; testid?: string }) {
  return (
    <div
      data-testid={props.testid}
      onClick={() => {
        if (props.disabled) return;
        props.onClick();
      }}
      style={{
        padding: "5px 10px",
        "border-radius": "4px",
        cursor: props.disabled ? "default" : "pointer",
        opacity: props.disabled ? "0.4" : "1",
      }}
      onMouseEnter={(e) => {
        if (!props.disabled) e.currentTarget.style.background = "var(--color-hover, rgba(255,255,255,0.06))";
      }}
      onMouseLeave={(e) => {
        e.currentTarget.style.background = "transparent";
      }}
    >
      {props.label}
    </div>
  );
}

function CtxSep() {
  return (
    <div
      style={{
        height: "1px",
        background: "var(--color-border)",
        margin: "4px 2px",
      }}
    />
  );
}

function searchBtnStyle() {
  return {
    background: "transparent",
    border: "none",
    color: "var(--color-text-2)",
    cursor: "pointer",
    padding: "2px 6px",
    "font-size": "12px",
    "line-height": "1",
  } as const;
}
