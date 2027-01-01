// 终端链接嗅探:支持跨软折行(isWrapped)长链接拼接、本机 file:// 与编辑器 ://file/ 超链接、
// 绝对/波浪号/Windows 盘符路径(含 `@`/`+`/`~`/`%`/`=` 段)、`...`/`…` 截断路径、
// 句末单句号裁剪,以及结合当前终端实时 CWD 的多段相对路径与单文件名 `:line` 点击。

import type { ILink, Terminal as XTerm } from "@xterm/xterm";

// 绝对路径 / ~ / Windows 盘符路径(拒绝 UNC // 或 \\ 前缀)
const ABS_FILE_PATH_REGEX =
  /(?:^|[\s'"`(\[{=])((?:[A-Za-z]:[\\/]|~?[\\/])(?![\\/])[\p{L}\p{M}\p{N}._\-@+~%=\\/]+\u2026?(?::\d+(?::\d+)?)?)/gu;

// 相对路径:
//   1) 显式 `./foo` 或 `../foo`
//   2) 含至少一个 `/` 的多段相对路径(如 `src/main.rs:42:10`、`@vibeterm/ui-core/src/index.ts`、`b/Cargo.toml`),
//      要求带常见扩展名、`:line` 行号后缀或 `...`/`…` 截断符,避免把自然语言 `yes/no`、`and/or` 误判为链接
//   3) 当前目录下带文件扩展名与 `:line(:col)` 行号的裸文件名(如 `Cargo.toml:12`、`main.tsx:316:5`),
//      排除常见网络域名后缀避免把 `example.com:8080` 误识别为本地文件
const REL_FILE_PATH_REGEX =
  /(?:^|[\s'"`(\[{=])((?:\.\.?[\\/][\p{L}\p{M}\p{N}._\-@+~%=\\/]+\u2026?(?::\d+(?::\d+)?)?)|(?:[@\p{L}\p{M}\p{N}_\-][\p{L}\p{M}\p{N}._\-@+~%=]*\/[\p{L}\p{M}\p{N}._\-@+~%=/]+(?:\.[A-Za-z0-9]{1,10}|:\d+(?::\d+)?|\.{3}|\u2026)(?::\d+(?::\d+)?)?)|(?:[\p{L}\p{M}\p{N}_\-][\p{L}\p{M}\p{N}._\-@+~]*\.(?!(?:com|net|org|edu|gov|mil|int|arpa|localhost|local)\b)[A-Za-z][A-Za-z0-9]{0,9}:\d+(?::\d+)?))/gu;

// HTTP(S) URL(单行与跨软折行统一扫描;单行默认交给 WebLinksAddon,直接点击命中检测则开启 includeSingleLineHttp)
const HTTP_URL_REGEX = /\b(https?:\/\/[^\s<>"'`)\]]+)/giu;

// 终端屏幕明文打印的本机 `file:///...` 或编辑器 `vscode://file/...` 超链接(含 `#L10-L20` / `?line=10` / `:42:10`)
const LOCAL_FILE_URI_REGEX =
  /\b((?:file:\/\/(?:localhost)?\/|(?:vscode(?:-insiders)?|cursor|windsurf|zed):\/\/file\/(?!\/))[^\s<>"'`)\]]+)/giu;

const EDITOR_FILE_URI_PREFIX =
  /^(?:vscode(?:-insiders)?|cursor|windsurf|zed):\/\/file(\/(?!\/).*)$/i;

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

function trimFileUriTrailingPunct(raw: string): string {
  if (raw.endsWith("...")) return raw;
  return raw.replace(/[.,;!?]+$/, "");
}

/**
 * 归一化并白名单预检 OSC 8 / 明文 URI 目标:
 * - `https://` / `http://` → 原样交后端 `is_allowed_external_url` 校验
 * - `file://` → 原样交后端 `resolve_external_fs_path` 校验
 * - `vscode://file/...` / `cursor://file/...` / `windsurf://file/...` / `zed://file/...` → 转为本机 `file:///...`
 * - 其他未知 scheme(`javascript:` / `mailto:` / `ssh://` / UNC `//` 等) → 返回 `null` 拒绝激活
 * - 无 scheme 的绝对路径或相对路径 → 区分 `isRelative` 交后端结合实时 CWD 解析
 */
export function normalizeOscLinkTarget(
  rawUri: string,
): { target: string; isRelative: boolean } | null {
  const trimmed = rawUri.trim();
  if (!trimmed || /[\u0000-\u001f]/.test(trimmed)) return null;

  if (/^https?:\/\//i.test(trimmed)) {
    return { target: trimmed, isRelative: false };
  }
  if (/^file:\/\//i.test(trimmed)) {
    return { target: trimmed, isRelative: false };
  }
  const editorMatch = EDITOR_FILE_URI_PREFIX.exec(trimmed);
  if (editorMatch) {
    return { target: `file://${editorMatch[1]}`, isRelative: false };
  }
  // 拒绝所有其他 URI scheme(含 `mailto:`、`javascript:`、`data:`、`smb://`、`ssh://` 等)与 UNC `//`、`\\`
  if (/^[A-Za-z][A-Za-z0-9+.\-]*:/.test(trimmed) && !/^[A-Za-z]:[\\/]/.test(trimmed)) {
    return null;
  }
  if (trimmed.startsWith("//") || trimmed.startsWith("\\\\")) {
    return null;
  }
  const isAbs = /^(?:[A-Za-z]:[\\/]|~?[\\/])/.test(trimmed);
  return { target: trimmed, isRelative: !isAbs };
}

/**
 * 同步收集 `bufferLineNumber`(1-based)所属软折行段落与该行相交的全部链接项。
 * - `includeSingleLineHttp = false`(默认):单行 `https?://` 留给 `WebLinksAddon`,避免重复注册 provider;
 * - `includeSingleLineHttp = true`:供捕获阶段直接坐标命中与悬停提示一次性覆盖全部链接类型。
 */
export function collectBufferLineLinkItems(
  term: XTerm,
  bufferLineNumber: number,
  opts?: { includeSingleLineHttp?: boolean },
): DetectedLinkItem[] {
  const includeSingleLineHttp = Boolean(opts?.includeSingleLineHttp);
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

  // 1. 先扫 HTTP(S) URL:阻断 URL 内部的 `/path/foo.js` 被后续路径正则误拆;跨折行 URL 一并激活
  HTTP_URL_REGEX.lastIndex = 0;
  for (let m = HTTP_URL_REGEX.exec(text); m !== null; m = HTTP_URL_REGEX.exec(text)) {
    const rawUrl = m[1];
    const startIdx = m.index ?? 0;
    const cleanUrl = trimUrlTrailingPunct(rawUrl);
    const endIdx = startIdx + cleanUrl.length - 1;
    if (endIdx >= startIdx && endIdx < positions.length - 1) {
      const startLine1 = positions[startIdx].line1;
      const endLine1 = positions[endIdx].line1;
      if (includeSingleLineHttp || startLine1 !== endLine1) {
        pushCandidate(startIdx, cleanUrl, cleanUrl, false, !includeSingleLineHttp);
      } else {
        // 单行 URL 交给 WebLinksAddon,但占住区间避免内部路径段被当成本地路径
        usedSpans.push([startIdx, endIdx]);
      }
    }
  }

  // 2. 明文 `file:///...` 与编辑器 `vscode://file/...` 超链接(单行与跨软折行均由本扫描器接管,WebLinksAddon 不覆盖非 http 协议)
  LOCAL_FILE_URI_REGEX.lastIndex = 0;
  for (let m = LOCAL_FILE_URI_REGEX.exec(text); m !== null; m = LOCAL_FILE_URI_REGEX.exec(text)) {
    const rawUri = m[1];
    const startIdx = m.index ?? 0;
    const cleanUri = trimFileUriTrailingPunct(rawUri);
    const norm = normalizeOscLinkTarget(cleanUri);
    if (norm) {
      pushCandidate(startIdx, cleanUri, norm.target, norm.isRelative);
    }
  }

  // 3. 绝对 / ~ / Windows 盘符路径(保留 `:line:col` 给后端编辑器跳转;无编辑器时按需剥离并 reveal)
  ABS_FILE_PATH_REGEX.lastIndex = 0;
  for (let m = ABS_FILE_PATH_REGEX.exec(text); m !== null; m = ABS_FILE_PATH_REGEX.exec(text)) {
    const rawPath = m[1];
    const startIdx = (m.index ?? 0) + (m[0].length - rawPath.length);
    const cleanPath = trimSentenceTrailingDot(rawPath);
    if (!cleanPath) continue;
    pushCandidate(startIdx, cleanPath, cleanPath, false);
  }

  // 4. 相对路径与当前目录裸 `file.ext:line`(结合当前终端实时 CWD 打开)
  REL_FILE_PATH_REGEX.lastIndex = 0;
  for (let m = REL_FILE_PATH_REGEX.exec(text); m !== null; m = REL_FILE_PATH_REGEX.exec(text)) {
    const rawPath = m[1];
    const startIdx = (m.index ?? 0) + (m[0].length - rawPath.length);
    // 排除紧跟在 `://`、`:` 或 `/` 之后的片段
    if (
      startIdx >= 1 &&
      (text[startIdx - 1] === ":" || text[startIdx - 1] === "/")
    ) {
      continue;
    }
    const cleanPath = trimSentenceTrailingDot(rawPath);
    if (!cleanPath) continue;
    pushCandidate(startIdx, cleanPath, cleanPath, true);
  }

  return detected;
}

/**
 * 扫描 `bufferLineNumber`(1-based)所属的软折行逻辑段落,返回与该行相交的所有路径、file:// 与跨行 URL 链接。
 */
export function scanBufferLineLinks(
  term: XTerm,
  bufferLineNumber: number,
  onActivate: (e: MouseEvent, item: DetectedLinkItem) => void,
): ILink[] {
  return collectBufferLineLinkItems(term, bufferLineNumber, {
    includeSingleLineHttp: false,
  }).map((item) => ({
    range: item.range,
    text: item.text,
    activate: (e: MouseEvent) => onActivate(e, item),
  }));
}
