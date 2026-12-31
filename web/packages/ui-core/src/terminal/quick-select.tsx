// QuickSelect 屏幕文本角标提取浮层(WezTerm QuickSelect / Kitty Hints 同款)
//
// 全键盘无鼠标操作:扫描当前可见视口内的 URL、绝对/相对文件路径、Git Commit Hash、
// localhost/IP:端口与 UUID,在起始单元格旁渲染短字母角标:
//   - 直接敲角标字母 → 复制到系统剪贴板
//   - 按住 Shift 敲最后一位角标字母 → 直接粘贴到当前终端光标处
//   - Backspace 回退已敲前缀,Esc 关闭并归还终端焦点

import { For, createEffect, createMemo, createSignal, onCleanup } from "solid-js";
import type { Terminal as XTerm } from "@xterm/xterm";
import { t } from "../i18n";

export interface QuickSelectHint {
  label: string;
  text: string;
  /** 视口内 0-based 行号 */
  viewRow0: number;
  /** 视口内 0-based 起始列(cell) */
  col0: number;
}

const HINT_ALPHABET = "asdfghjklweruiopcvnm";
const MAX_HINTS = 60;

function generateLabels(count: number): string[] {
  if (count <= 0) return [];
  const chars = HINT_ALPHABET.split("");
  if (count <= chars.length) {
    return chars.slice(0, count);
  }
  const singleCount = Math.max(0, chars.length - Math.ceil((count - chars.length) / (chars.length - 1)) - 1);
  const out: string[] = chars.slice(0, singleCount);
  for (let i = singleCount; i < chars.length && out.length < count; i++) {
    for (let j = 0; j < chars.length && out.length < count; j++) {
      out.push(chars[i] + chars[j]);
    }
  }
  return out;
}

const TOKEN_PATTERNS: readonly RegExp[] = [
  // HTTP / HTTPS URL
  /\b(https?:\/\/[^\s<>"'`)\]]+)/gu,
  // 绝对路径 / ~ / Windows 盘符路径
  /(?:^|[\s'"`(\[{])((?:[A-Za-z]:[\\/]|~?[\\/])(?![\\/])[\p{L}\p{M}\p{N}._\-\\/]+\u2026?(?::\d+(?::\d+)?)?)/gu,
  // 相对路径
  /(?:^|[\s'"`(\[{])((?:\.\.?[\\/][\p{L}\p{M}\p{N}._\-\\/]+(?::\d+(?::\d+)?)?)|(?:[\p{L}\p{M}\p{N}_\-][\p{L}\p{M}\p{N}._\-]*\/[\p{L}\p{M}\p{N}._\-/]+(?:\.[A-Za-z0-9]{1,10}|:\d+(?::\d+)?)(?::\d+(?::\d+)?)?))/gu,
  // UUID
  /\b([0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12})\b/gu,
  // localhost / IPv4 + port
  /\b((?:localhost|\d{1,3}(?:\.\d{1,3}){3}):\d{2,5}(?:\/[^\s<>"'`)\]]*)?)\b/gu,
  // Git SHA(7–40 位小写十六进制,必须同时含数字与 a-f 字母避免命中普通单词或纯数字)
  /\b(?=[0-9a-f]{7,40}\b)(?=[0-9a-f]*[0-9])(?=[0-9a-f]*[a-f])([0-9a-f]{7,40})\b/gu,
];

/** 扫描当前可见终端视口内的可提取条目并分配角标字母。 */
export function scanQuickSelectHints(term: XTerm): QuickSelectHint[] {
  const buf = term.buffer.active;
  const startY = buf.viewportY;
  const endY = Math.min(buf.length - 1, startY + term.rows - 1);
  if (endY < startY) return [];

  interface RawMatch {
    text: string;
    viewRow0: number;
    col0: number;
    globalStart: number;
    globalEnd: number;
  }

  // 按软折行段落分组扫描,跨行路径/URL 也能完整提取
  const rawMatches: RawMatch[] = [];
  const seenTexts = new Set<string>();
  let globalOffset = 0;

  let r = startY;
  while (r <= endY) {
    let segEnd = r;
    while (segEnd + 1 <= endY && buf.getLine(segEnd + 1)?.isWrapped) {
      segEnd++;
    }

    const posMap: Array<{ viewRow0: number; col0: number }> = [];
    let segText = "";
    for (let row = r; row <= segEnd; row++) {
      const line = buf.getLine(row);
      if (!line) continue;
      for (let cell = 0; cell < line.length; ) {
        const c = line.getCell(cell);
        const chars = c?.getChars() || " ";
        segText += chars;
        for (let i = 0; i < chars.length; i++) {
          posMap.push({ viewRow0: row - startY, col0: cell });
        }
        cell += (c?.getWidth() ?? 1) || 1;
      }
    }

    const localSpans: Array<[number, number]> = [];
    for (const pat of TOKEN_PATTERNS) {
      pat.lastIndex = 0;
      for (let m = pat.exec(segText); m !== null; m = pat.exec(segText)) {
        const raw = m[1] ?? m[0];
        const startIdx = (m.index ?? 0) + (m[0].length - raw.length);
        const cleaned = raw.replace(/[.,;:!?]+$/, "");
        if (cleaned.length < 4) continue;
        const endIdx = startIdx + cleaned.length - 1;
        if (startIdx < 0 || endIdx >= posMap.length) continue;
        if (localSpans.some(([s, e]) => startIdx <= e && endIdx >= s)) continue;
        localSpans.push([startIdx, endIdx]);
        if (seenTexts.has(cleaned)) continue;
        seenTexts.add(cleaned);
        const p = posMap[startIdx];
        rawMatches.push({
          text: cleaned,
          viewRow0: p.viewRow0,
          col0: p.col0,
          globalStart: globalOffset + startIdx,
          globalEnd: globalOffset + endIdx,
        });
      }
    }

    globalOffset += segText.length + 1;
    r = segEnd + 1;
  }

  rawMatches.sort((a, b) => a.viewRow0 - b.viewRow0 || a.col0 - b.col0);
  const limited = rawMatches.slice(0, MAX_HINTS);
  const labels = generateLabels(limited.length);
  return limited.map((item, idx) => ({
    label: labels[idx],
    text: item.text,
    viewRow0: item.viewRow0,
    col0: item.col0,
  }));
}

export interface QuickSelectOverlayProps {
  hints: QuickSelectHint[];
  cellWidth: number;
  cellHeight: number;
  offsetLeft: number;
  offsetTop: number;
  onPick: (text: string, mode: "copy" | "insert") => void;
  onClose: () => void;
}

export function QuickSelectOverlay(props: QuickSelectOverlayProps) {
  const [prefix, setPrefix] = createSignal("");

  const visibleHints = createMemo(() => {
    const p = prefix();
    return p ? props.hints.filter((h) => h.label.startsWith(p)) : props.hints;
  });

  createEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.isComposing || e.keyCode === 229) return;
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopImmediatePropagation();
        props.onClose();
        return;
      }
      if (e.key === "Backspace") {
        e.preventDefault();
        e.stopImmediatePropagation();
        setPrefix((cur) => cur.slice(0, -1));
        return;
      }
      if (e.metaKey || e.ctrlKey || e.altKey) return;
      if (/^[a-zA-Z]$/.test(e.key)) {
        e.preventDefault();
        e.stopImmediatePropagation();
        const next = prefix() + e.key.toLowerCase();
        const exact = props.hints.find((h) => h.label === next);
        if (exact) {
          props.onPick(exact.text, e.shiftKey ? "insert" : "copy");
          return;
        }
        if (props.hints.some((h) => h.label.startsWith(next))) {
          setPrefix(next);
        }
      }
    };
    window.addEventListener("keydown", onKeyDown, true);
    onCleanup(() => window.removeEventListener("keydown", onKeyDown, true));
  });

  return (
    <div
      data-testid="terminal-quick-select"
      onClick={() => props.onClose()}
      style={{
        position: "absolute",
        inset: 0,
        "z-index": 8,
        background: "rgba(0, 0, 0, 0.18)",
        "user-select": "none",
      }}
    >
      <div
        onClick={(e) => e.stopPropagation()}
        style={{
          position: "absolute",
          top: "8px",
          left: "50%",
          transform: "translateX(-50%)",
          background: "var(--color-surface)",
          border: "1px solid var(--color-accent)",
          "border-radius": "999px",
          padding: "3px 12px",
          "font-size": "11px",
          color: "var(--color-text)",
          "box-shadow": "0 4px 14px rgba(0,0,0,0.45)",
          display: "flex",
          "align-items": "center",
          gap: "8px",
          "white-space": "nowrap",
        }}
      >
        <span>{t("terminal.quick_select.banner")}</span>
        {prefix() && (
          <code
            style={{
              background: "var(--color-accent)",
              color: "var(--color-bg)",
              padding: "1px 5px",
              "border-radius": "4px",
              "font-weight": 700,
            }}
          >
            {prefix()}
          </code>
        )}
      </div>

      <For each={visibleHints()}>
        {(h) => (
          <button
            type="button"
            data-testid={`quick-select-hint-${h.label}`}
            title={h.text}
            onClick={(e) => {
              e.stopPropagation();
              props.onPick(h.text, e.shiftKey ? "insert" : "copy");
            }}
            style={{
              position: "absolute",
              left: `${Math.max(2, props.offsetLeft + h.col0 * props.cellWidth - 2)}px`,
              top: `${Math.max(2, props.offsetTop + h.viewRow0 * props.cellHeight)}px`,
              height: `${Math.max(15, Math.round(props.cellHeight))}px`,
              "line-height": `${Math.max(13, Math.round(props.cellHeight) - 2)}px`,
              padding: "0 4px",
              background: "var(--color-accent)",
              color: "var(--color-bg)",
              border: "1px solid rgba(0,0,0,0.35)",
              "border-radius": "3px",
              "font-family": "var(--font-mono)",
              "font-size": "11px",
              "font-weight": 700,
              cursor: "pointer",
              "box-shadow": "0 2px 6px rgba(0,0,0,0.4)",
            }}
          >
            <span style={{ opacity: 0.55 }}>{h.label.slice(0, prefix().length)}</span>
            <span>{h.label.slice(prefix().length)}</span>
          </button>
        )}
      </For>
    </div>
  );
}
