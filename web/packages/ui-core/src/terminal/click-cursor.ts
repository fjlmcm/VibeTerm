// 输入行鼠标单击移动光标(Ghostty / VS Code 同款体验,CJK / Emoji 字素级精准计数)
//
// xterm.js 内置 altClickMovesCursor 有两个缺陷:
//   1. 直接按单元格列差(cell diff)发方向键 —— 中文宽字符占 2 cell,点左 5 个汉字会发 10 次 ← 飞过头;
//   2. 误点历史输出行会一口气狂发数百个 ← 污染输入。
//
// 本模块仅在鼠标点击落在「当前硬件光标所在的同一逻辑输入行(含软折行多行)」时生效,
// 结合 OSC 133;B 提示符边界(或常见 shell / AI CLI 提示符前缀启发式)与行末非空白边界做夹取,
// 并按真实字素簇(Intl.Segmenter grapheme)计算方向键步数。

import type { Terminal as XTerm } from "@xterm/xterm";

const SEGMENTER =
  typeof Intl !== "undefined" && "Segmenter" in Intl
    ? new Intl.Segmenter(undefined, { granularity: "grapheme" })
    : null;

export function countGraphemeSteps(text: string): number {
  if (!text) return 0;
  if (SEGMENTER) {
    let n = 0;
    for (const _ of SEGMENTER.segment(text)) n++;
    return n;
  }
  return Array.from(text).length;
}

export interface PromptBoundary {
  /** active buffer 绝对行号(baseY + cursorY) */
  absRow: number;
  /** 0-based 单元格列号 */
  col0: number;
}

interface CellToken {
  absRow: number;
  col0: number;
  width: number;
  chars: string;
}

// 常见单行提示符前缀(OSC 133;B 未触发时为 Claude Code / Codex / Antigravity `> `、`❯ `、`$ ` 兜底)
const FALLBACK_PROMPT_RE = /^(\s*(?:[❯>$%#]|PS [^>\r\n]{1,60}>)\s)/u;
const MAX_ARROW_STEPS = 512;

/**
 * 计算将光标从当前位置移动到被点击单元格所需的方向键转义序列。
 * 不满足安全移动条件(不在底部、开启了鼠标上报、点在历史输出或状态栏等)时返回空串 `""`。
 */
export function computeClickMoveSequence(
  term: XTerm,
  clickViewportCol0: number,
  clickViewportRow0: number,
  promptEnd: PromptBoundary | null,
): string {
  const buf = term.buffer.active;
  // 正在上翻历史或 TUI 开启了鼠标追踪(vim / tmux / htop 等) → 绝不发方向键
  if (buf.viewportY < buf.baseY) return "";
  if (term.modes.mouseTrackingMode !== "none") return "";

  const cols = term.cols;
  if (cols <= 0) return "";

  const cursorAbsRow = buf.baseY + buf.cursorY;
  const cursorCol0 = Math.max(0, Math.min(cols, buf.cursorX));
  const clickAbsRow = buf.viewportY + clickViewportRow0;
  const clickCol0 = Math.max(0, Math.min(cols - 1, clickViewportCol0));

  // 找到当前光标所在的完整软折行逻辑区块 [startRow..endRow]
  let startRow = cursorAbsRow;
  while (startRow > 0 && buf.getLine(startRow)?.isWrapped) {
    startRow--;
  }
  let endRow = cursorAbsRow;
  while (endRow + 1 < buf.length && buf.getLine(endRow + 1)?.isWrapped) {
    endRow++;
  }

  // 只允许在当前活跃输入逻辑行内点选移光标;点上方历史或下方 AI 状态栏一律忽略
  if (clickAbsRow < startRow || clickAbsRow > endRow) return "";

  // 展平 [startRow..endRow] 内的所有主单元格(跳过宽字符占位的第 2 格 width===0)
  const tokens: CellToken[] = [];
  // (row, col) → tokens 下标映射(行末 cols 位置映射到 tokens.length 哨兵)
  const findTokenIndex = (absRow: number, col0: number): number => {
    for (let i = 0; i < tokens.length; i++) {
      const tk = tokens[i];
      if (tk.absRow < absRow) continue;
      if (tk.absRow > absRow) return i;
      if (col0 < tk.col0 + Math.max(1, tk.width)) return i;
    }
    return tokens.length;
  };

  for (let r = startRow; r <= endRow; r++) {
    const line = buf.getLine(r);
    if (!line) continue;
    for (let c = 0; c < cols; c++) {
      const cell = line.getCell(c);
      const w = cell?.getWidth() ?? 1;
      if (w === 0) continue; // 宽字符右半格,归属前一主格
      const chars = cell?.getChars() || " ";
      tokens.push({ absRow: r, col0: c, width: w, chars });
    }
  }
  if (tokens.length === 0) return "";

  const cursorIdx =
    cursorAbsRow === endRow && cursorCol0 >= cols
      ? tokens.length
      : findTokenIndex(cursorAbsRow, cursorCol0);
  let targetIdx = findTokenIndex(clickAbsRow, clickCol0);

  // 左边界保护:不越过 OSC 133;B 记录的 prompt 终点;无 OSC 133 时启发式保护 `> ` / `❯ ` / `$ `
  let minIdx = 0;
  if (promptEnd && promptEnd.absRow >= startRow && promptEnd.absRow <= endRow) {
    const pIdx = findTokenIndex(promptEnd.absRow, promptEnd.col0);
    if (pIdx <= cursorIdx) {
      minIdx = pIdx;
    }
  } else {
    const firstLineText = buf.getLine(startRow)?.translateToString(false) ?? "";
    const m = FALLBACK_PROMPT_RE.exec(firstLineText);
    if (m && m[1]) {
      // 计算前缀占用的 token 数
      let accLen = 0;
      let pIdx = 0;
      while (pIdx < tokens.length && tokens[pIdx].absRow === startRow && accLen < m[1].length) {
        accLen += tokens[pIdx].chars.length;
        pIdx++;
      }
      if (pIdx <= cursorIdx) {
        minIdx = pIdx;
      }
    }
  }

  // 右边界保护:不超过已输入非空白内容的末尾(或当前光标处,若用户刚敲了尾随空格)
  let lastNonSpaceIdx = minIdx;
  for (let i = tokens.length - 1; i >= minIdx; i--) {
    if (tokens[i].chars.trim().length > 0) {
      lastNonSpaceIdx = i + 1;
      break;
    }
  }
  const maxIdx = Math.max(lastNonSpaceIdx, cursorIdx);

  targetIdx = Math.max(minIdx, Math.min(maxIdx, targetIdx));
  if (targetIdx === cursorIdx) return "";

  const from = Math.min(cursorIdx, targetIdx);
  const to = Math.max(cursorIdx, targetIdx);
  let slice = "";
  for (let i = from; i < to; i++) {
    slice += tokens[i].chars;
  }

  const steps = countGraphemeSteps(slice);
  if (steps <= 0 || steps > MAX_ARROW_STEPS) return "";

  const dir = targetIdx < cursorIdx ? "D" : "C";
  const unit = term.modes.applicationCursorKeysMode ? `\x1bO${dir}` : `\x1b[${dir}`;
  return unit.repeat(steps);
}
