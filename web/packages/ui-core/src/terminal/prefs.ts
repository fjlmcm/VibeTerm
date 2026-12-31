// 终端外观 / 行为偏好 —— 纯前端 localStorage 持久化。
//
// 零侵入:只写浏览器 localStorage(VibeTerm 自身渲染状态),绝不碰用户
// dotfiles。镜像 terminal/index.tsx 既有 fontSize 的 signal + localStorage 模式。
// 改动经 terminal/index.tsx 里的 createEffect 实时应用到所有已挂载终端。
//
// 默认值 = 改造前的硬编码值,因此不设置任何项时行为零变化。

import { createSignal } from "solid-js";

export type CursorStyle = "block" | "bar" | "underline";
export type ExternalEditor =
  | "reveal"
  | "vscode"
  | "cursor"
  | "windsurf"
  | "zed"
  | "xcode"
  | "system";

// ---- 默认值(= 改造前硬编码值) ----
// Cascadia Mono: Win10+ 自带等宽;Microsoft YaHei: Windows CJK fallback
// (Windows 无好用的 CJK 等宽,显式声明雅黑避免浏览器落到宋体——衬线 CJK 在终端里更难看)。
const DEFAULT_FONT_FAMILY =
  'JetBrains Mono, SF Mono, Menlo, Cascadia Mono, Consolas, "Microsoft YaHei", "Microsoft JhengHei", "Yu Gothic", "Malgun Gothic", monospace';
const DEFAULT_LINE_HEIGHT = 1.2;
const DEFAULT_CURSOR_STYLE: CursorStyle = "block"; // xterm.js 原生默认
const DEFAULT_CURSOR_BLINK = true; // = 改造前 cursorBlink: true
const DEFAULT_PAD_X = 6; // = 改造前 padding "4px 6px" 的横向 6
const DEFAULT_PAD_Y = 4; // = 改造前 padding "4px 6px" 的纵向 4
const DEFAULT_CONFIRM_CLOSE = true;
const DEFAULT_CLICK_MOVES_CURSOR = true;
const DEFAULT_COPY_ON_SELECT = false;
const DEFAULT_PASTE_PROTECTION = true;
const DEFAULT_DIM_INACTIVE_SPLITS = true;
const DEFAULT_MIN_CONTRAST = 1;
const DEFAULT_EXTERNAL_EDITOR: ExternalEditor = "reveal";

const LINE_HEIGHT_MIN = 1.0;
const LINE_HEIGHT_MAX = 2.0;
const MIN_CONTRAST_MIN = 1.0;
const MIN_CONTRAST_MAX = 21.0;
const PAD_MAX = 40;
const CURSOR_STYLES: readonly CursorStyle[] = ["block", "bar", "underline"];
const EXTERNAL_EDITORS: readonly ExternalEditor[] = [
  "reveal",
  "vscode",
  "cursor",
  "windsurf",
  "zed",
  "xcode",
  "system",
];

const K_FONT_FAMILY = "vibeterm.terminal.fontFamily";
const K_LINE_HEIGHT = "vibeterm.terminal.lineHeight";
const K_CURSOR_STYLE = "vibeterm.terminal.cursorStyle";
const K_CURSOR_BLINK = "vibeterm.terminal.cursorBlink";
const K_PAD_X = "vibeterm.terminal.paddingX";
const K_PAD_Y = "vibeterm.terminal.paddingY";
const K_CONFIRM_CLOSE = "vibeterm.confirmCloseTask";
const K_CLICK_MOVES_CURSOR = "vibeterm.terminal.clickMovesCursor";
const K_COPY_ON_SELECT = "vibeterm.terminal.copyOnSelect";
const K_PASTE_PROTECTION = "vibeterm.terminal.pasteProtection";
const K_DIM_INACTIVE_SPLITS = "vibeterm.terminal.dimInactiveSplits";
const K_MIN_CONTRAST = "vibeterm.terminal.minContrast";
const K_EXTERNAL_EDITOR = "vibeterm.terminal.externalEditor";

// ---- localStorage 读写守门(private mode / 损坏值 一律回退默认) ----
function readStr(key: string, def: string): string {
  try {
    const raw = localStorage.getItem(key);
    return raw && raw.trim() ? raw : def;
  } catch {
    return def;
  }
}

export function readNum(key: string, def: number, min: number, max: number): number {
  try {
    const raw = localStorage.getItem(key);
    const n = raw != null ? Number(raw) : def;
    if (!Number.isFinite(n) || n < min || n > max) return def;
    return n;
  } catch {
    return def;
  }
}

function readBool(key: string, def: boolean): boolean {
  try {
    const raw = localStorage.getItem(key);
    if (raw == null) return def;
    return raw === "true";
  } catch {
    return def;
  }
}

function readCursorStyle(): CursorStyle {
  const raw = readStr(K_CURSOR_STYLE, DEFAULT_CURSOR_STYLE);
  return CURSOR_STYLES.includes(raw as CursorStyle) ? (raw as CursorStyle) : DEFAULT_CURSOR_STYLE;
}

function readExternalEditor(): ExternalEditor {
  const raw = readStr(K_EXTERNAL_EDITOR, DEFAULT_EXTERNAL_EDITOR);
  return EXTERNAL_EDITORS.includes(raw as ExternalEditor)
    ? (raw as ExternalEditor)
    : DEFAULT_EXTERNAL_EDITOR;
}

export function write(key: string, val: string) {
  try {
    localStorage.setItem(key, val);
  } catch {
    /* private mode — 忽略 */
  }
}

// ---- signals(全局共享,改一处所有终端联动) ----
const [fontFamily, setFontFamilySig] = createSignal<string>(readStr(K_FONT_FAMILY, DEFAULT_FONT_FAMILY));
const [lineHeight, setLineHeightSig] = createSignal<number>(
  readNum(K_LINE_HEIGHT, DEFAULT_LINE_HEIGHT, LINE_HEIGHT_MIN, LINE_HEIGHT_MAX),
);
const [cursorStyle, setCursorStyleSig] = createSignal<CursorStyle>(readCursorStyle());
const [cursorBlink, setCursorBlinkSig] = createSignal<boolean>(readBool(K_CURSOR_BLINK, DEFAULT_CURSOR_BLINK));
const [paddingX, setPaddingXSig] = createSignal<number>(readNum(K_PAD_X, DEFAULT_PAD_X, 0, PAD_MAX));
const [paddingY, setPaddingYSig] = createSignal<number>(readNum(K_PAD_Y, DEFAULT_PAD_Y, 0, PAD_MAX));
const [confirmCloseTask, setConfirmCloseTaskSig] = createSignal<boolean>(
  readBool(K_CONFIRM_CLOSE, DEFAULT_CONFIRM_CLOSE),
);
const [clickMovesCursor, setClickMovesCursorSig] = createSignal<boolean>(
  readBool(K_CLICK_MOVES_CURSOR, DEFAULT_CLICK_MOVES_CURSOR),
);
const [copyOnSelect, setCopyOnSelectSig] = createSignal<boolean>(
  readBool(K_COPY_ON_SELECT, DEFAULT_COPY_ON_SELECT),
);
const [pasteProtection, setPasteProtectionSig] = createSignal<boolean>(
  readBool(K_PASTE_PROTECTION, DEFAULT_PASTE_PROTECTION),
);
const [dimInactiveSplits, setDimInactiveSplitsSig] = createSignal<boolean>(
  readBool(K_DIM_INACTIVE_SPLITS, DEFAULT_DIM_INACTIVE_SPLITS),
);
const [minContrast, setMinContrastSig] = createSignal<number>(
  readNum(K_MIN_CONTRAST, DEFAULT_MIN_CONTRAST, MIN_CONTRAST_MIN, MIN_CONTRAST_MAX),
);
const [externalEditor, setExternalEditorSig] = createSignal<ExternalEditor>(readExternalEditor());

// ---- 只读 accessor(供终端组件 createEffect 订阅) ----
export const terminalFontFamily = fontFamily;
export const terminalLineHeight = lineHeight;
export const terminalCursorStyle = cursorStyle;
export const terminalCursorBlink = cursorBlink;
export const terminalPaddingX = paddingX;
export const terminalPaddingY = paddingY;
export const shouldConfirmCloseTask = confirmCloseTask;
export const terminalClickMovesCursor = clickMovesCursor;
export const terminalCopyOnSelect = copyOnSelect;
export const terminalPasteProtection = pasteProtection;
export const terminalDimInactiveSplits = dimInactiveSplits;
export const terminalMinContrast = minContrast;
export const terminalExternalEditor = externalEditor;

// ---- setter(写 signal + 持久化) ----
export function setTerminalFontFamily(v: string) {
  const next = v.trim() || DEFAULT_FONT_FAMILY;
  setFontFamilySig(next);
  write(K_FONT_FAMILY, next);
}

export function setTerminalLineHeight(v: number) {
  const next = Math.max(LINE_HEIGHT_MIN, Math.min(LINE_HEIGHT_MAX, v));
  setLineHeightSig(next);
  write(K_LINE_HEIGHT, String(next));
}

export function setTerminalCursorStyle(v: CursorStyle) {
  setCursorStyleSig(v);
  write(K_CURSOR_STYLE, v);
}

export function setTerminalCursorBlink(v: boolean) {
  setCursorBlinkSig(v);
  write(K_CURSOR_BLINK, String(v));
}

export function setTerminalPaddingX(v: number) {
  const next = Math.max(0, Math.min(PAD_MAX, Math.round(v)));
  setPaddingXSig(next);
  write(K_PAD_X, String(next));
}

export function setTerminalPaddingY(v: number) {
  const next = Math.max(0, Math.min(PAD_MAX, Math.round(v)));
  setPaddingYSig(next);
  write(K_PAD_Y, String(next));
}

export function setConfirmCloseTask(v: boolean) {
  setConfirmCloseTaskSig(v);
  write(K_CONFIRM_CLOSE, String(v));
}

export function setTerminalClickMovesCursor(v: boolean) {
  setClickMovesCursorSig(v);
  write(K_CLICK_MOVES_CURSOR, String(v));
}

export function setTerminalCopyOnSelect(v: boolean) {
  setCopyOnSelectSig(v);
  write(K_COPY_ON_SELECT, String(v));
}

export function setTerminalPasteProtection(v: boolean) {
  setPasteProtectionSig(v);
  write(K_PASTE_PROTECTION, String(v));
}

export function setTerminalDimInactiveSplits(v: boolean) {
  setDimInactiveSplitsSig(v);
  write(K_DIM_INACTIVE_SPLITS, String(v));
}

export function setTerminalMinContrast(v: number) {
  const next = Math.max(MIN_CONTRAST_MIN, Math.min(MIN_CONTRAST_MAX, Math.round(v * 10) / 10));
  setMinContrastSig(next);
  write(K_MIN_CONTRAST, String(next));
}

export function setTerminalExternalEditor(v: ExternalEditor) {
  const next = EXTERNAL_EDITORS.includes(v) ? v : DEFAULT_EXTERNAL_EDITOR;
  setExternalEditorSig(next);
  write(K_EXTERNAL_EDITOR, next);
}

// ---- 恢复默认(供设置面板 Reset) ----
export function resetTerminalPrefs() {
  setTerminalFontFamily(DEFAULT_FONT_FAMILY);
  setTerminalLineHeight(DEFAULT_LINE_HEIGHT);
  setTerminalCursorStyle(DEFAULT_CURSOR_STYLE);
  setTerminalCursorBlink(DEFAULT_CURSOR_BLINK);
  setTerminalPaddingX(DEFAULT_PAD_X);
  setTerminalPaddingY(DEFAULT_PAD_Y);
  setTerminalClickMovesCursor(DEFAULT_CLICK_MOVES_CURSOR);
  setTerminalCopyOnSelect(DEFAULT_COPY_ON_SELECT);
  setTerminalPasteProtection(DEFAULT_PASTE_PROTECTION);
  setTerminalDimInactiveSplits(DEFAULT_DIM_INACTIVE_SPLITS);
  setTerminalMinContrast(DEFAULT_MIN_CONTRAST);
  setTerminalExternalEditor(DEFAULT_EXTERNAL_EDITOR);
}

export const TERMINAL_PREF_DEFAULTS = {
  fontFamily: DEFAULT_FONT_FAMILY,
  lineHeight: DEFAULT_LINE_HEIGHT,
  cursorStyle: DEFAULT_CURSOR_STYLE,
  cursorBlink: DEFAULT_CURSOR_BLINK,
  paddingX: DEFAULT_PAD_X,
  paddingY: DEFAULT_PAD_Y,
  clickMovesCursor: DEFAULT_CLICK_MOVES_CURSOR,
  copyOnSelect: DEFAULT_COPY_ON_SELECT,
  pasteProtection: DEFAULT_PASTE_PROTECTION,
  dimInactiveSplits: DEFAULT_DIM_INACTIVE_SPLITS,
  minContrast: DEFAULT_MIN_CONTRAST,
  externalEditor: DEFAULT_EXTERNAL_EDITOR,
} as const;

// 跨窗口同步:主窗 Settings 修改 localStorage 后,浮窗通过 storage 事件即时跟进
if (typeof window !== "undefined") {
  window.addEventListener("storage", (e) => {
    const k = e.key;
    if (k === null || k === K_FONT_FAMILY) {
      setFontFamilySig(readStr(K_FONT_FAMILY, DEFAULT_FONT_FAMILY));
    }
    if (k === null || k === K_LINE_HEIGHT) {
      setLineHeightSig(readNum(K_LINE_HEIGHT, DEFAULT_LINE_HEIGHT, LINE_HEIGHT_MIN, LINE_HEIGHT_MAX));
    }
    if (k === null || k === K_CURSOR_STYLE) {
      setCursorStyleSig(readCursorStyle());
    }
    if (k === null || k === K_CURSOR_BLINK) {
      setCursorBlinkSig(readBool(K_CURSOR_BLINK, DEFAULT_CURSOR_BLINK));
    }
    if (k === null || k === K_PAD_X) {
      setPaddingXSig(readNum(K_PAD_X, DEFAULT_PAD_X, 0, PAD_MAX));
    }
    if (k === null || k === K_PAD_Y) {
      setPaddingYSig(readNum(K_PAD_Y, DEFAULT_PAD_Y, 0, PAD_MAX));
    }
    if (k === null || k === K_CONFIRM_CLOSE) {
      setConfirmCloseTaskSig(readBool(K_CONFIRM_CLOSE, DEFAULT_CONFIRM_CLOSE));
    }
    if (k === null || k === K_CLICK_MOVES_CURSOR) {
      setClickMovesCursorSig(readBool(K_CLICK_MOVES_CURSOR, DEFAULT_CLICK_MOVES_CURSOR));
    }
    if (k === null || k === K_COPY_ON_SELECT) {
      setCopyOnSelectSig(readBool(K_COPY_ON_SELECT, DEFAULT_COPY_ON_SELECT));
    }
    if (k === null || k === K_PASTE_PROTECTION) {
      setPasteProtectionSig(readBool(K_PASTE_PROTECTION, DEFAULT_PASTE_PROTECTION));
    }
    if (k === null || k === K_DIM_INACTIVE_SPLITS) {
      setDimInactiveSplitsSig(readBool(K_DIM_INACTIVE_SPLITS, DEFAULT_DIM_INACTIVE_SPLITS));
    }
    if (k === null || k === K_MIN_CONTRAST) {
      setMinContrastSig(
        readNum(K_MIN_CONTRAST, DEFAULT_MIN_CONTRAST, MIN_CONTRAST_MIN, MIN_CONTRAST_MAX),
      );
    }
    if (k === null || k === K_EXTERNAL_EDITOR) {
      setExternalEditorSig(readExternalEditor());
    }
  });
}
