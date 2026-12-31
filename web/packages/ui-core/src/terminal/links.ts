// 终端链接嗅探:支持跨软折行(isWrapped)长链接拼接、绝对/波浪号/Windows 盘符路径、
// `...`/`…` 截断路径、句末单句号裁剪,以及结合当前终端实时 CWD 的相对路径点击。

import type { ILink, Terminal as XTerm } from "@xterm/xterm";

// 绝对路径 / ~ / Windows 盘符路径(拒绝 UNC // 或 \\ 前缀)
const ABS_FILE_PATH_REGEX =
  /(?:^|[\s'"`(\[{])((?:[A-Za-z]:[\\/]|~?[\\/])(?![\\/])[\p{L}\p{M}\p{N}._\-\\/]+\u2026?(?::\d+(?::\d+)?)?)/gu;

// 相对路径:
//   1) 显式 `./foo` 或 `../foo`
//   2) 含至少一个 `/` 的多段相对路径(如 `src/main.rs:42:10`、`web/packages/main/src/main.tsx`、`b/Cargo.toml`),
//      要求带常见扩展名、`:line` 行号后缀或 `...`/`…` 截断符,避免把自然语言 `yes/no`、`and/or` 误判为链接。
const REL_FILE_PATH_REGEX =
  /(?:^|[\s'"`(\[{])((?:\.\.?[\\/][\p{L}\p{M}\p{N}._\-\\/]+\u2026?(?::\d+(?::\d+)?)?)|(?:[\p{L}\p{M}\p{N}_\-][\p{L}\p{M}\p{N}._\-]*\/[\p{L}\p{M}\p{N}._\-/]+(?:\.[A-Za-z0-9]{1,10}|:\d+(?::\d+)?|\.{3}|\u2026)(?::\d+(?::\d+)?)?))/gu;

// 跨折行 URL(单行 URL 已由 WebLinksAddon 覆盖;此处仅补充跨多行的软折行 URL,避免单行重复注册)
const WRAPPED_URL_REGEX = /\b(https?:\/\/[^\s<>"'`)\]]+)/gu;

const MAX_WRAP_SCAN = 6;

interface CharPos {
  /** 1-based buffer 行号 */
  line1: number;
  /** 0-based 显示列(cell) */
  col0: number;
}

export interface DetectedLinkItem {
  range: {
    start: { x: number; y: number };
    end: { x: number; y: number };
  };
  text: string;
  target: string;
  isRelative: boolean;
}

function trimSentenceTrailingDot(raw: string): string {
  if (raw.endsWith(".") && !raw.endsWith("..")) {
    return raw.slice(0, -1);
  }
  return raw;
}

function trimUrlTrailingPunct(raw: string): string {
  return raw.replace(/[.,;:!?]+$/, "");
}

/**
 * 扫描 `bufferLineNumber`(1-based)所属的软折行逻辑段落,返回与该行相交的所有路径与跨行 URL 链接。
 */
export function scanBufferLineLinks(
  term: XTerm,
  bufferLineNumber: number,
  onActivate: (e: MouseEvent, item: DetectedLinkItem) => void,
): ILink[] {
  const buf = term.buffer.active;
  const targetRow0 = bufferLineNumber - 1;
  const centerLine = buf.getLine(targetRow0);
  if (!centerLine) return [];

  let startRow0 = targetRow0;
  let upSteps = 0;
  while (startRow0 > 0 && upSteps < MAX_WRAP_SCAN && buf.getLine(startRow0)?.isWrapped) {
    startRow0--;
    upSteps++;
  }

  let endRow0 = targetRow0;
  let downSteps = 0;
  while (
    endRow0 + 1 < buf.length &&
    downSteps < MAX_WRAP_SCAN &&
    buf.getLine(endRow0 + 1)?.isWrapped
  ) {
    endRow0++;
    downSteps++;
  }

  const positions: CharPos[] = [];
  let text = "";

  for (let r = startRow0; r <= endRow0; r++) {
    const line = buf.getLine(r);
    if (!line) continue;
    // 非最末折行取满全宽(拼合无缝跨行路径/URL);最末行保留全长用于精确列映射
    for (let cell = 0; cell < line.length; ) {
      const c = line.getCell(cell);
      const chars = c?.getChars() || " ";
      text += chars;
      for (let i = 0; i < chars.length; i++) {
        positions.push({ line1: r + 1, col0: cell });
      }
      cell += (c?.getWidth() ?? 1) || 1;
    }
  }
  const lastLine = buf.getLine(endRow0);
  positions.push({ line1: endRow0 + 1, col0: lastLine ? lastLine.length : term.cols });

  const usedSpans: Array<[number, number]> = [];
  const overlapsUsed = (s: number, e: number) =>
    usedSpans.some(([us, ue]) => s <= ue && e >= us);

  const detected: DetectedLinkItem[] = [];

  const pushCandidate = (
    startIdx: number,
    cleanText: string,
    target: string,
    isRelative: boolean,
    requireMultiLine = false,
  ) => {
    if (!cleanText) return;
    const endIdx = startIdx + cleanText.length - 1;
    if (startIdx < 0 || endIdx >= positions.length - 1) return;
    if (overlapsUsed(startIdx, endIdx)) return;

    const startPos = positions[startIdx];
    const afterEndPos = positions[endIdx + 1];
    // 计算结束字符自身的 (line1, endCol1) —— 若下一个字符刚折到下一行行首(col0===0 且 line1 > endCharPos.line1),
    // 则当前链接实际停在本行末尾 term.cols
    const endCharPos = positions[endIdx];
    const endLine1 = endCharPos.line1;
    const endCol1 =
      afterEndPos.line1 === endLine1 ? afterEndPos.col0 : term.cols;

    if (requireMultiLine && startPos.line1 === endLine1) return;
    // 只返回覆盖当前查询行 bufferLineNumber 的链接
    if (bufferLineNumber < startPos.line1 || bufferLineNumber > endLine1) return;

    usedSpans.push([startIdx, endIdx]);
    detected.push({
      range: {
        start: { x: startPos.col0 + 1, y: startPos.line1 },
        end: { x: endCol1, y: endLine1 },
      },
      text: cleanText,
      target,
      isRelative,
    });
  };

  // 1. 先扫 URL:阻断 URL 内部的 `/path/foo.js` 被后续路径正则误拆;跨折行 URL 一并激活
  WRAPPED_URL_REGEX.lastIndex = 0;
  for (let m = WRAPPED_URL_REGEX.exec(text); m !== null; m = WRAPPED_URL_REGEX.exec(text)) {
    const rawUrl = m[1];
    const startIdx = m.index ?? 0;
    const cleanUrl = trimUrlTrailingPunct(rawUrl);
    const endIdx = startIdx + cleanUrl.length - 1;
    if (endIdx >= startIdx && endIdx < positions.length - 1) {
      const startLine1 = positions[startIdx].line1;
      const endLine1 = positions[endIdx].line1;
      if (startLine1 !== endLine1) {
        pushCandidate(startIdx, cleanUrl, cleanUrl, false, true);
      } else {
        // 单行 URL 交给 WebLinksAddon,但占住区间避免内部路径段被当成本地路径
        usedSpans.push([startIdx, endIdx]);
      }
    }
  }

  // 2. 绝对 / ~ / Windows 盘符路径(保留 `:line:col` 给后端编辑器跳转;无编辑器时后端自动剥离并 reveal)
  ABS_FILE_PATH_REGEX.lastIndex = 0;
  for (let m = ABS_FILE_PATH_REGEX.exec(text); m !== null; m = ABS_FILE_PATH_REGEX.exec(text)) {
    const rawPath = m[1];
    const startIdx = (m.index ?? 0) + (m[0].length - rawPath.length);
    const cleanPath = trimSentenceTrailingDot(rawPath);
    if (!cleanPath) continue;
    // 剥离 `:line:col` 的动作仅在纯无行号需求时才做;此处保留完整目标(若用户未配编辑器,后端会自动剥离 `:line:col` 再 reveal;
    // 同时为兼容既有单测/E2E 对无编辑器默认模式下的预期,我们在 activate 时按需决定是否保留 `:line:col`)
    pushCandidate(startIdx, cleanPath, cleanPath, false);
  }

  // 3. 相对路径(结合当前终端实时 CWD 打开)
  REL_FILE_PATH_REGEX.lastIndex = 0;
  for (let m = REL_FILE_PATH_REGEX.exec(text); m !== null; m = REL_FILE_PATH_REGEX.exec(text)) {
    const rawPath = m[1];
    const startIdx = (m.index ?? 0) + (m[0].length - rawPath.length);
    // 排除紧跟在 `://` 或 `@` 之后的片段
    if (startIdx >= 1 && (text[startIdx - 1] === "@" || text[startIdx - 1] === "/")) continue;
    const cleanPath = trimSentenceTrailingDot(rawPath);
    if (!cleanPath) continue;
    pushCandidate(startIdx, cleanPath, cleanPath, true);
  }

  return detected.map((item) => ({
    range: item.range,
    text: item.text,
    activate: (e: MouseEvent) => onActivate(e, item),
  }));
}
