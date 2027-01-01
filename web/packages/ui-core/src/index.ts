export * as ipc from "./ipc";
export { playNotifySound, stopNotifySound, disposeNotifyAudio } from "./notify-audio";
export * as theme from "./theme";
export * as i18n from "./i18n";
export * as split from "./split";
export { t, tOr, promptDisplayName, promptDisplayContent, promptStockName, promptStockContent, promptCategoryLabel, setLang, currentLang, LANGS, LANG_NAMES } from "./i18n";
export type { Lang } from "./i18n";
export { Terminal, getTerminalFontSize, setTerminalFontSize, requestRenderRepair, performEditCopy, performSelectAll, performFindInTerminal } from "./terminal";
export { shellQuoteOne, shellQuotePaths } from "./terminal/shell-quote";
export { countGraphemeSteps } from "./terminal/click-cursor";
export {
  loadSavedScrollback,
  startScrollbackAutosave,
  flushScrollbackNow,
  markScrollbackDirty,
  pruneScrollbackForTasks,
} from "./scrollback";
export {
  terminalFontFamily,
  terminalLineHeight,
  terminalCursorStyle,
  terminalCursorBlink,
  terminalPaddingX,
  terminalPaddingY,
  shouldConfirmCloseTask,
  terminalClickMovesCursor,
  terminalCopyOnSelect,
  terminalPasteProtection,
  terminalDimInactiveSplits,
  terminalMinContrast,
  terminalExternalEditor,
  setTerminalFontFamily,
  setTerminalLineHeight,
  setTerminalCursorStyle,
  setTerminalCursorBlink,
  setTerminalPaddingX,
  setTerminalPaddingY,
  setConfirmCloseTask,
  setTerminalClickMovesCursor,
  setTerminalCopyOnSelect,
  setTerminalPasteProtection,
  setTerminalDimInactiveSplits,
  setTerminalMinContrast,
  setTerminalExternalEditor,
  resetTerminalPrefs,
  TERMINAL_PREF_DEFAULTS,
  type CursorStyle,
  type ExternalEditor,
} from "./terminal/prefs";
export { TaskList, computeTreeTaskOrder, isTaskAttention } from "./tasklist";
export { Titlebar } from "./titlebar";
export {
  SplitView,
  splitLeaf,
  removeLeaf,
  normalize,
  collectSlots,
  singleLeaf,
  newSlotId,
  bumpSlotIdAtLeast,
  setRatiosAt,
  rightmostBottomSlot,
  leftmostBottomSlot,
  findNeighborSlot,
} from "./split";
export type { SplitNode, Orientation, SplitDirection } from "./split";
export { StatusBar } from "./status-bar";
export { WIDGETS, WIDGET_LIST, type WidgetMeta } from "./status-bar/widgets";
export {
  initKeybindings,
  keybindings,
  keysFor,
  matchChord,
  createDoubleTapMatcher,
  resetDoubleTap,
  setKeybindingRecording,
  isKeybindingRecording,
  createKeybindingDispatcher,
  registerTerminalFocus,
  focusTerminal,
  registerTerminalInputModes,
  getTerminalInputModes,
  isMacPlatform,
  isWindowsPlatform,
  modKeyLabel,
  formatChord,
  isWebViewBrowserHotkey,
} from "./keybindings";
export type { ActionHandler, ActionMap, TerminalInputModes } from "./keybindings";
export { clampMenuToViewport, menuClampRef } from "./menu-clamp";
export { truncateGraphemes } from "./text";
