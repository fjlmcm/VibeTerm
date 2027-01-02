// 全局 keybindings store + dispatcher.
//
// 之前 keybindings.toml 是个"展示性 manifest" — 20 项里只有 4 项真生效,
// 其他 16 项要么硬编码在 terminal/main 不可改, 要么完全没接通.
// 此模块把 keybindings.toml 升级为唯一权威 source:
//   - 启动时拉一次 + 监听 keybindings_changed 事件 hot reload
//   - matchChord / matchDoubleTap 工具
//   - createKeybindingDispatcher 工厂: caller 注册 actions = { cmd: handler },
//     dispatcher 是一个 keydown listener, 拿到 event → 查当前 keybindings →
//     match 命中就调 handler.
//
// 设计原则:
//   - 全局命令 (command_palette / new_task / open_settings 等) 在 main.tsx 注册
//   - per-terminal 命令 (find_in_terminal / font_size_up 等) 在 Terminal 组件注册
//   - 同一个 KeybindingsFile 被多个 dispatcher 复用,每个只看自己关心的 commands

import { createSignal } from "solid-js";
import { getKeybindings, onKeybindingsChanged } from "../ipc";
import type { KeybindingsFile } from "@vibeterm/ipc-types";

const [keybindings, setKeybindings] = createSignal<KeybindingsFile | null>(null);

export { keybindings };

// 设置页录入快捷键时置 true:抑制全局快捷键 / 原生菜单动作执行,让录入框完整拿到按键。
let recordingKeybinding = false;
export function setKeybindingRecording(active: boolean): void {
  recordingKeybinding = active;
  if (active) resetDoubleTap();
}
export function isKeybindingRecording(): boolean {
  return recordingKeybinding;
}

let initStarted = false;
let initGen = 0;
let unlisten: (() => void) | null = null;

/** 拉一次 keybindings + 监听 keybindings_changed 自动 reload. 幂等. */
export async function initKeybindings(): Promise<void> {
  if (initStarted) return;
  initStarted = true;
  const gen = ++initGen;
  try {
    const kb = await getKeybindings();
    if (gen !== initGen) return;
    setKeybindings(kb);
  } catch (e) {
    console.error("[keybindings] initial load failed", e);
  }
  if (gen !== initGen) return;
  try {
    const fn = await onKeybindingsChanged(async () => {
      try {
        const kb = await getKeybindings();
        if (gen === initGen) setKeybindings(kb);
      } catch (e) {
        console.error("[keybindings] reload failed", e);
      }
    });
    if (gen !== initGen) {
      fn();
      return;
    }
    unlisten = fn;
  } catch (e) {
    console.error("[keybindings] listener failed", e);
  }
}

export function disposeKeybindings(): void {
  initGen++;
  unlisten?.();
  unlisten = null;
  initStarted = false;
}

/** 给定 command 名取当前绑定 keys; 未加载/未绑定返回 undefined. */
export function keysFor(command: string): string | undefined {
  return keybindings()?.bindings.find((b) => b.command === command)?.keys;
}

// 平台检测统一出口:用 navigator.userAgent(navigator.platform 已废弃)。
// titlebar / settings 等处不要自行复制检测逻辑,从这里 import。
export const isMacPlatform = () =>
  typeof navigator !== "undefined" &&
  /Mac|iPhone|iPod|iPad/.test(navigator.userAgent);

/** 快捷键提示文案用的修饰键名:macOS → Cmd,其它平台 → Ctrl。 */
export const modKeyLabel = () => (isMacPlatform() ? "Cmd" : "Ctrl");

/** Windows 平台检测(shell quoting / 路径拼接等按平台分支用)。 */
export const isWindowsPlatform = () =>
  typeof navigator !== "undefined" && /Windows/.test(navigator.userAgent);

/** 将配置里的逻辑快捷键格式化为当前平台的展示文本(Mod → macOS Cmd / 其它平台 Ctrl)。 */
export function formatChord(chord: string): string {
  const mod = modKeyLabel();
  return chord
    .split("+")
    .map((part) => (part.trim().toLowerCase() === "mod" ? mod : part))
    .join("+");
}

/**
 * 非 macOS 下需要屏蔽的 WebView2/Chromium 浏览器原生热键:
 * F5 / F3 / Ctrl+R / Ctrl+Shift+R / Ctrl+P / Ctrl+F / Ctrl+G / Alt+Left / Alt+Right。
 * 仅在事件目标不在 .terminal-host 内时调用,确保终端内 Ctrl+R/P/F/G 仍直达 shell。
 */
export function isWebViewBrowserHotkey(e: KeyboardEvent): boolean {
  if (isMacPlatform() || e.getModifierState?.("AltGraph")) return false;
  const k = e.key.toLowerCase();
  if ((e.key === "F5" || e.key === "F3") && !e.altKey && !e.metaKey) return true;
  if (e.ctrlKey && !e.altKey && !e.metaKey) {
    if (k === "r" || k === "g") return true;
    if (!e.shiftKey && (k === "p" || k === "f")) return true;
  }
  if (e.altKey && !e.ctrlKey && !e.metaKey && !e.shiftKey) {
    if (e.key === "ArrowLeft" || e.key === "ArrowRight") return true;
  }
  return false;
}

const SYMBOL_KEYS = new Set(["=", "+", "-", "[", "]", ",", "."]);
const SHIFTED_BRACKET_MAP: Record<string, { shifted: string; code: string }> = {
  "[": { shifted: "{", code: "BracketLeft" },
  "]": { shifted: "}", code: "BracketRight" },
};

/**
 * 匹配 chord 字符串 (e.g. "Mod+Shift+P").
 *   - "Mod" 在 macOS 解释为 Cmd, 其他平台为 Ctrl
 *   - "Control" / "Ctrl" 强制 Ctrl, "Meta" / "Cmd" 强制 Cmd, "Alt" / "Option" 强制 Alt
 *   - 符号键容错:非 US 键盘若需要 Shift/AltGr 才能打出 =/+/-/[/]/,/.,当 wantShift=false 时按 e.key 放行;
 *     wantShift=true 的 [/] 同时匹配移位字符 {/} 与物理键码 BracketLeft/BracketRight
 *   - macOS wantAlt=true 的单字母同时匹配 e.code ("KeyX"),避开 Option 产生的死键/特殊字符
 *   - 大小写不敏感,仅 keydown 阶段调用,e.repeat 由 caller 过滤
 */
export function matchChord(e: KeyboardEvent, chord: string): boolean {
  const parts = chord.split("+").map((s) => s.trim());
  if (parts.length === 0) return false;
  const isMac = isMacPlatform();
  // Windows/Linux 国际键盘 AltGr 会同时置位 ctrlKey+altKey (AltGraph=true) 用于输入
  // @ € [ ] { } \ ~ | 等普通字符,绝不能误触发应用快捷键。
  if (!isMac && (e.getModifierState?.("AltGraph") || e.key === "AltGraph")) {
    return false;
  }
  // 处理末尾 "+" 键本身 (e.g. "Mod++" → ["Mod", "", ""], "+" → ["", ""])
  let keyToken: string | undefined;
  if (parts.length >= 2 && parts[parts.length - 1] === "" && parts[parts.length - 2] === "") {
    parts.splice(parts.length - 2, 2);
    keyToken = "+";
  } else {
    keyToken = parts.pop();
  }
  if (!keyToken) return false;
  const mods = parts.map((p) => p.toLowerCase());
  const wantMod = mods.includes("mod");
  const wantShift = mods.includes("shift");
  const wantAlt = mods.includes("alt") || mods.includes("opt") || mods.includes("option");
  const wantCtrl = mods.includes("control") || mods.includes("ctrl");
  const wantMeta = mods.includes("meta") || mods.includes("cmd") || mods.includes("command");

  const expectMeta = isMac ? wantMod || wantMeta : wantMeta;
  const expectCtrl = isMac ? wantCtrl : wantMod || wantCtrl;
  if (e.metaKey !== expectMeta) return false;
  if (e.ctrlKey !== expectCtrl) return false;

  const isSymbol = SYMBOL_KEYS.has(keyToken);
  if (isSymbol && !wantShift) {
    if (wantAlt && !e.altKey) return false;
    // 非 US 布局打出 =/+/-/[/]/,/. 可能需要 Shift(macOS 也可能用 Option):只要 e.key 精确命中符号即接受
    if (!wantAlt && e.altKey && !isMac) return false;
    return e.key === keyToken;
  }

  if (wantShift && keyToken in SHIFTED_BRACKET_MAP) {
    if (!e.shiftKey) return false;
    if (e.altKey !== wantAlt) return false;
    const info = SHIFTED_BRACKET_MAP[keyToken];
    return e.key === keyToken || e.key === info.shifted || e.code === info.code;
  }

  if (e.shiftKey !== wantShift) return false;
  if (e.altKey !== wantAlt) return false;

  // 键名匹配 — 单字符大小写不敏感, F1-F12 / Arrow* / End / Home 等按 key 名比较
  const k = keyToken.toLowerCase();
  if (e.key.toLowerCase() === k) return true;
  // macOS Option+字母会产出非 ASCII 字符(如 Option+D → ∂),回退用物理键码匹配
  if (isMac && wantAlt && /^[a-z]$/.test(k) && e.code === `Key${k.toUpperCase()}`) {
    return true;
  }
  return false;
}

// ---- DoubleTap+Mod 干净敲击序列追踪 ----
// 仅当同一修饰键经历干净的 keydown → keyup(期间无任何其它按键/鼠标点击/copy/paste/blur/原生菜单动作)
// 且 300ms 内再次按下才算双击 —— 彻底消除 Cmd+C → Cmd+V 误触 PromptPicker。
const MODIFIER_KEYS = new Set(["Meta", "Control", "Shift", "Alt"]);
const MAX_SINGLE_TAP_HOLD_MS = 400;

let doubleTapResetSeq = 0;
let activeModDown: { key: string; at: number; seq: number } | null = null;
let lastCleanTap: { key: string; at: number; seq: number } | null = null;

function hasOtherModifier(e: KeyboardEvent, expectedKey: string): boolean {
  return (
    (expectedKey !== "Meta" && e.metaKey) ||
    (expectedKey !== "Control" && e.ctrlKey) ||
    (expectedKey !== "Alt" && e.altKey) ||
    (expectedKey !== "Shift" && e.shiftKey) ||
    Boolean(e.getModifierState?.("AltGraph"))
  );
}

/** 重置双击修饰键状态(供 window_action / blur / copy / paste / 任意打断动作调用)。 */
export function resetDoubleTap(): void {
  doubleTapResetSeq++;
  activeModDown = null;
  lastCleanTap = null;
}

let doubleTapListenersAttached = false;
function ensureDoubleTapListeners(): void {
  if (doubleTapListenersAttached || typeof window === "undefined") return;
  doubleTapListenersAttached = true;
  window.addEventListener("blur", resetDoubleTap);
  window.addEventListener("mousedown", resetDoubleTap, true);
  window.addEventListener("copy", resetDoubleTap, true);
  window.addEventListener("paste", resetDoubleTap, true);
  window.addEventListener("compositionstart", resetDoubleTap, true);
  window.addEventListener("compositionend", resetDoubleTap, true);
  window.addEventListener(
    "keydown",
    (e: KeyboardEvent) => {
      if (e.isComposing || e.keyCode === 229) {
        resetDoubleTap();
        return;
      }
      if (!MODIFIER_KEYS.has(e.key)) {
        resetDoubleTap();
        return;
      }
      if (e.repeat) return;
      if (hasOtherModifier(e, e.key)) {
        resetDoubleTap();
        return;
      }
      activeModDown = { key: e.key, at: Date.now(), seq: doubleTapResetSeq };
    },
    true,
  );
  window.addEventListener(
    "keyup",
    (e: KeyboardEvent) => {
      if (e.isComposing || e.keyCode === 229) {
        resetDoubleTap();
        return;
      }
      if (
        activeModDown &&
        e.key === activeModDown.key &&
        activeModDown.seq === doubleTapResetSeq
      ) {
        const now = Date.now();
        if (now - activeModDown.at < MAX_SINGLE_TAP_HOLD_MS) {
          lastCleanTap = { key: e.key, at: now, seq: doubleTapResetSeq };
        } else {
          lastCleanTap = null;
        }
        activeModDown = null;
      } else if (MODIFIER_KEYS.has(e.key)) {
        activeModDown = null;
      }
    },
    true,
  );
}

ensureDoubleTapListeners();

/**
 * createDoubleTapMatcher: 工厂方法, 返回 keydown 判定函数(命中返回 true).
 * 阈值 300ms (JetBrains Search Everywhere 默认),要求首击经历干净的 keydown → keyup。
 */
export function createDoubleTapMatcher(triggerTag: string): (e: KeyboardEvent) => boolean {
  ensureDoubleTapListeners();
  const DOUBLE_TAP_MS = 300;
  const isMac = isMacPlatform();
  const expectedKey =
    triggerTag === "Mod" ? (isMac ? "Meta" : "Control") :
    triggerTag === "Control" || triggerTag === "Ctrl" ? "Control" :
    triggerTag === "Shift" ? "Shift" :
    triggerTag === "Alt" ? "Alt" :
    triggerTag === "Meta" ? "Meta" :
    triggerTag;
  return (e: KeyboardEvent) => {
    if (e.key !== expectedKey || e.repeat) return false;
    if (hasOtherModifier(e, expectedKey)) {
      resetDoubleTap();
      return false;
    }
    const now = Date.now();
    if (
      lastCleanTap &&
      lastCleanTap.key === expectedKey &&
      lastCleanTap.seq === doubleTapResetSeq &&
      now - lastCleanTap.at < DOUBLE_TAP_MS
    ) {
      resetDoubleTap();
      return true;
    }
    activeModDown = { key: expectedKey, at: now, seq: doubleTapResetSeq };
    return false;
  };
}

export type ActionHandler = (e: KeyboardEvent) => void;
export type ActionMap = Record<string, ActionHandler>;

/**
 * 创建一个 keydown dispatcher. caller 调用返回值传给 keydown listener.
 *
 * actions 是 { command: handler } 的 map. dispatcher 遍历当前 keybindings,
 * 对每个 actions 里有 handler 的 command 检查 keys:
 *   - "DoubleTap+X" → 用 doubleTap matcher
 *   - 其他 → 用 matchChord
 *
 * 命中即 preventDefault + stopImmediatePropagation + 调 handler, 返回 true.
 * 没命中返回 false, caller 可继续处理.
 */
export function createKeybindingDispatcher(actions: ActionMap): (e: KeyboardEvent) => boolean {
  const doubleTapMatchers: Record<string, (e: KeyboardEvent) => boolean> = {};
  return (e: KeyboardEvent): boolean => {
    if (e.isComposing || e.keyCode === 229) return false;
    const kb = keybindings();
    if (!kb) return false;
    for (const b of kb.bindings) {
      const handler = actions[b.command];
      if (!handler) continue;
      const keys = b.keys;
      let hit = false;
      if (keys.startsWith("DoubleTap+")) {
        const tag = keys.slice("DoubleTap+".length);
        const cacheKey = `${b.command}:${keys}`;
        let m = doubleTapMatchers[cacheKey];
        if (!m) {
          m = createDoubleTapMatcher(tag);
          doubleTapMatchers[cacheKey] = m;
        }
        hit = m(e);
      } else {
        if (e.repeat) continue;
        hit = matchChord(e, keys);
      }
      if (hit) {
        e.preventDefault();
        e.stopImmediatePropagation();
        handler(e);
        return true;
      }
    }
    return false;
  };
}

// Terminal focus registry — picker / dialog 关闭后调 focusTerminal(id)
// 让 xterm 拿回焦点, 用户立刻能按 Enter 提交插入的命令.
const terminalFocusers = new Map<number, () => void>();

export function registerTerminalFocus(id: number, fn: () => void): () => void {
  terminalFocusers.set(id, fn);
  return () => {
    if (terminalFocusers.get(id) === fn) terminalFocusers.delete(id);
  };
}

export function focusTerminal(id: number): void {
  terminalFocusers.get(id)?.();
}

export interface TerminalInputModes {
  bracketedPasteMode: boolean;
  applicationCursorKeysMode: boolean;
}

const terminalInputModeGetters = new Map<number, () => TerminalInputModes>();

export function registerTerminalInputModes(
  id: number,
  fn: () => TerminalInputModes,
): () => void {
  terminalInputModeGetters.set(id, fn);
  return () => {
    if (terminalInputModeGetters.get(id) === fn) {
      terminalInputModeGetters.delete(id);
    }
  };
}

export function getTerminalInputModes(id: number): TerminalInputModes | undefined {
  return terminalInputModeGetters.get(id)?.();
}
