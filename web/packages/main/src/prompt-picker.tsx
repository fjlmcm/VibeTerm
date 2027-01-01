// Prompt 选择器
//
// 触发方式: 双击 Cmd/Ctrl (默认) / 用户自定义 keybinding.
// 区分两类 prompt:
//   - kind="agent" — 当前 task 跑 agent (claude / codex / agy / grok 等) 时显示
//   - kind="terminal" — 当前 task 在普通 shell 时显示
//   - kind 未指定 → 全部显示
//
// 多行安全注入与光标精准定位:
//   1. 目标终端开启 Bracketed Paste (?2004h, 四大 AI CLI 与现代 zsh/bash/pwsh 默认开启)时,
//      自动包裹 \x1b[200~...\x1b[201~ 并将 \n 归一为 \r、过滤内嵌 ESC,多行模板整段进入草稿框不误触发回车提交;
//   2. 目标终端未开启 Bracketed Paste (旧 cmd.exe / 裸 /bin/sh / REPL) 且模板含换行时,
//      自动折叠换行为空格,杜绝裸换行直接触发多条命令执行;
//   3. {{cursor}} 光标回退按 Unicode 15 字素簇(Intl.Segmenter grapheme,而非终端显示列宽)计步,
//      修正 CJK 汉字/Emoji 回退双倍飞过头及多行跨行回退漏算的缺陷,并兼容 DECCKM (\x1bOD / \x1b[D)。

import { For, Show, createMemo, createSignal, onMount, onCleanup, type Component } from "solid-js";
import {
  ipc,
  t,
  focusTerminal,
  getTerminalInputModes,
  countGraphemeSteps,
  isWindowsPlatform,
  promptDisplayName,
  promptDisplayContent,
  promptCategoryLabel,
  truncateGraphemes,
} from "@vibeterm/ui-core";
import type { PromptEntry, PromptKind, TerminalId } from "@vibeterm/ipc-types";

const ENCODER = new TextEncoder();
const CURSOR_MARKER = "{{cursor}}";
const MAX_CURSOR_BACK_STEPS = 4096;

export interface PreparedPromptPayload {
  /** 是否需要先发送 Ctrl+U 清空当前 Shell 输入行 */
  sendCtrlU: boolean;
  /** 注入 PTY 的主文本(必要时已包裹 Bracketed Paste 序列) */
  pastePayload: string;
  /** 粘贴完成后向左回退到 {{cursor}} 所需的方向键序列(空串表示无需回退) */
  cursorBackPayload: string;
}

export function buildPromptPayloads(
  rawTemplate: string,
  kind: PromptKind,
  opts: {
    bracketedPasteMode: boolean;
    applicationCursorKeysMode: boolean;
    isWindows: boolean;
  },
): PreparedPromptPayload {
  const normalized = rawTemplate.replace(/\r\n?/g, "\n");
  const idx = normalized.indexOf(CURSOR_MARKER);
  const beforeRaw = idx >= 0 ? normalized.slice(0, idx) : normalized;
  const afterRaw =
    idx >= 0
      ? normalized.slice(idx + CURSOR_MARKER.length).replace(/\{\{cursor\}\}/g, "")
      : "";

  // 仅在非 Windows 的普通 Shell 命令下发 Ctrl+U 清空半截旧命令;
  // Agent TUI 下绝不发 Ctrl+U,避免清空用户已贴入的图片附件([Image #1])或 @file 上下文。
  const sendCtrlU = kind === "terminal" && !opts.isWindows;

  const hasNewline = beforeRaw.includes("\n") || afterRaw.includes("\n");
  let pastePayload: string;
  let afterEffective: string;

  if (opts.bracketedPasteMode) {
    const full = beforeRaw + afterRaw;
    const sanitized = full.replace(/\n/g, "\r").replace(/\x1b/g, "\u241b");
    pastePayload = `\x1b[200~${sanitized}\x1b[201~`;
    afterEffective = afterRaw;
  } else if (hasNewline) {
    const beforeFlat = beforeRaw.replace(/\n+/g, " ");
    let afterFlat = afterRaw.replace(/\n+/g, " ");
    if (beforeFlat.endsWith(" ") && afterFlat.startsWith(" ")) {
      afterFlat = afterFlat.slice(1);
    }
    pastePayload = beforeFlat + afterFlat;
    afterEffective = afterFlat;
  } else {
    pastePayload = beforeRaw + afterRaw;
    afterEffective = afterRaw;
  }

  let cursorBackPayload = "";
  if (idx >= 0 && afterEffective.length > 0) {
    const steps = countGraphemeSteps(afterEffective);
    if (steps > 0 && steps <= MAX_CURSOR_BACK_STEPS) {
      const leftUnit = opts.applicationCursorKeysMode ? "\x1bOD" : "\x1b[D";
      cursorBackPayload = leftUnit.repeat(steps);
    }
  }

  return { sendCtrlU, pastePayload, cursorBackPayload };
}

export interface PromptPickerProps {
  terminalId: TerminalId | null;
  onClose: () => void;
  /** 根据 kind 过滤 prompts. undefined = 全部. */
  kind?: PromptKind;
}

export const PromptPicker: Component<PromptPickerProps> = (props) => {
  const [prompts, setPrompts] = createSignal<PromptEntry[]>([]);
  const [q, setQ] = createSignal("");
  // highlighted=-1 表示用户尚未主动选择. 防止 picker 误弹出时 Enter 误 insert.
  // 用户按 ArrowDown / 开始输入搜索 → 设为 0 才进入"可 Enter 选中"状态.
  const [highlighted, setHighlighted] = createSignal(-1);
  // kind 用 signal — props.kind 是 task DTO 的 agent_kind (3s 缓存),
  // mount 时立即对当前焦点 terminal 做一次实时嗅探, 把结果覆盖到 detectedKind.
  const [detectedKind, setDetectedKind] = createSignal<PromptKind | undefined>(undefined);
  const effectiveKind = () => detectedKind() ?? props.kind;
  let inputEl: HTMLInputElement | undefined;
  let listEl: HTMLDivElement | undefined;

  onMount(async () => {
    if (props.terminalId !== null) {
      ipc
        .detectAgentForTerminal(props.terminalId)
        .then((r) => {
          setDetectedKind(r ? "agent" : "terminal");
        })
        .catch((e) => console.warn("[prompt-picker] detect agent failed", e));
    } else {
      console.warn("[prompt-picker] no terminalId, cannot detect");
    }
    try {
      const f = await ipc.getPrompts();
      setPrompts(f.prompts);
    } catch (e) {
      console.error("[prompt-picker] load failed", e);
    }
    requestAnimationFrame(() => {
      inputEl?.focus();
      inputEl?.select();
    });
  });

  const filtered = createMemo(() => {
    const query = q().trim().toLowerCase();
    const kind = effectiveKind();
    return prompts().filter((p) => {
      const k = p.kind ?? "agent";
      if (kind && k !== kind) return false;
      if (!query) return true;
      const display = promptDisplayName(p).toLowerCase();
      const displayContent = promptDisplayContent(p).toLowerCase();
      const category = promptCategoryLabel(p).toLowerCase();
      return (
        display.includes(query) ||
        category.includes(query) ||
        displayContent.includes(query) ||
        p.id.toLowerCase().includes(query) ||
        p.name.toLowerCase().includes(query) ||
        p.content.toLowerCase().includes(query)
      );
    });
  });

  const insert = async (p: PromptEntry) => {
    const tid = props.terminalId;
    if (tid === null) {
      props.onClose();
      return;
    }

    const modes = getTerminalInputModes(tid);
    const { sendCtrlU, pastePayload, cursorBackPayload } = buildPromptPayloads(
      promptDisplayContent(p),
      p.kind ?? "agent",
      {
        bracketedPasteMode: Boolean(modes?.bracketedPasteMode),
        applicationCursorKeysMode: Boolean(modes?.applicationCursorKeysMode),
        isWindows: isWindowsPlatform(),
      },
    );

    if (sendCtrlU) {
      await ipc.writePty(tid, new Uint8Array([0x15])).catch(console.error);
    }
    if (pastePayload.length > 0) {
      await ipc.writePty(tid, ENCODER.encode(pastePayload)).catch(console.error);
    }
    if (cursorBackPayload.length > 0) {
      await ipc.writePty(tid, ENCODER.encode(cursorBackPayload)).catch(console.error);
    }

    props.onClose();
    requestAnimationFrame(() => focusTerminal(tid));
  };

  let consumedThisKey = false;

  const handleKey = (e: KeyboardEvent): boolean => {
    if (e.isComposing || e.keyCode === 229) return false;
    if (consumedThisKey) return true;
    const items = filtered();
    let consumed = false;
    if (e.key === "ArrowDown") {
      setHighlighted((h) => Math.min(items.length - 1, Math.max(0, h) + (h < 0 ? 0 : 1)));
      scrollHighlightedIntoView();
      consumed = true;
    } else if (e.key === "ArrowUp") {
      setHighlighted((h) => Math.max(0, h - 1));
      scrollHighlightedIntoView();
      consumed = true;
    } else if (e.key === "Enter") {
      const h = highlighted();
      if (h >= 0) {
        const it = items[h];
        if (it) void insert(it);
      } else {
        props.onClose();
      }
      consumed = true;
    } else if (e.key === "Escape") {
      props.onClose();
      consumed = true;
    }
    if (consumed) {
      e.preventDefault();
      e.stopPropagation();
      e.stopImmediatePropagation();
      consumedThisKey = true;
      queueMicrotask(() => {
        consumedThisKey = false;
      });
    }
    return consumed;
  };

  const onWindowKey = (e: KeyboardEvent) => {
    handleKey(e);
  };

  const onKey = (e: KeyboardEvent) => handleKey(e);

  // listener 注册 + onCleanup 必须在组件函数体顶层同步执行(不能放进 async onMount)
  window.addEventListener("keydown", onWindowKey, true);
  onCleanup(() => window.removeEventListener("keydown", onWindowKey, true));

  const scrollHighlightedIntoView = () => {
    if (!listEl) return;
    const child = listEl.children[highlighted()] as HTMLElement | undefined;
    child?.scrollIntoView({ block: "nearest" });
  };

  const placeholderKey = () => {
    const k = effectiveKind();
    if (k === "terminal") return "prompts.placeholder.terminal";
    if (k === "agent") return "prompts.placeholder.agent";
    return "prompts.placeholder.all";
  };

  return (
    <div
      data-testid="prompt-picker"
      style={{
        position: "fixed",
        inset: 0,
        background: "rgba(0,0,0,0.34)",
        display: "flex",
        "justify-content": "center",
        "align-items": "flex-end",
        "padding-bottom": "16vh",
        "z-index": 1500,
      }}
      onClick={() => props.onClose()}
    >
      <div
        role="dialog"
        aria-modal="true"
        onClick={(e) => e.stopPropagation()}
        style={{
          background: "var(--color-surface)",
          border: "1px solid var(--color-border)",
          "border-radius": "10px",
          width: "560px",
          "max-width": "92vw",
          "max-height": "54vh",
          display: "flex",
          "flex-direction": "column",
          overflow: "hidden",
          "box-shadow": "0 14px 36px rgba(0,0,0,0.45)",
        }}
      >
        <input
          ref={(el) => (inputEl = el)}
          data-testid="prompt-picker-input"
          value={q()}
          onInput={(e) => {
            setQ(e.currentTarget.value);
            setHighlighted(e.currentTarget.value.length > 0 ? 0 : -1);
          }}
          onKeyDown={onKey}
          placeholder={t(placeholderKey())}
          style={{
            background: "var(--color-bg)",
            color: "var(--color-text)",
            border: "none",
            "border-bottom": "1px solid var(--color-border)",
            padding: "11px 14px",
            "font-size": "13px",
            outline: "none",
          }}
        />
        <div ref={(el) => (listEl = el)} style={{ "overflow-y": "auto", flex: "1", padding: "4px 0" }}>
          <For each={filtered()}>
            {(p, i) => {
              const isSelected = () => i() === highlighted();
              const cat = () => promptCategoryLabel(p);
              return (
                <div
                  data-testid={`prompt-picker-item-${p.id}`}
                  onClick={() => void insert(p)}
                  onMouseEnter={() => setHighlighted(i())}
                  style={{
                    padding: "8px 14px 8px 12px",
                    cursor: "pointer",
                    background: isSelected() ? "var(--color-accent-subtle)" : "transparent",
                    "border-left": isSelected()
                      ? "2px solid var(--color-accent)"
                      : "2px solid transparent",
                    color: "var(--color-text)",
                    "font-size": "12px",
                  }}
                >
                  <div style={{ display: "flex", "align-items": "center", "justify-content": "space-between", gap: "8px" }}>
                    <span style={{ "font-weight": 600, "font-size": "12.5px", overflow: "hidden", "text-overflow": "ellipsis", "white-space": "nowrap" }}>
                      {promptDisplayName(p)}
                    </span>
                    <Show when={cat()}>
                      <span
                        style={{
                          "flex-shrink": 0,
                          "font-size": "10px",
                          "font-weight": 500,
                          color: isSelected() ? "var(--color-accent)" : "var(--color-text-2)",
                          background: "color-mix(in srgb, var(--color-text) 7%, transparent)",
                          padding: "1px 6px",
                          "border-radius": "4px",
                        }}
                      >
                        {cat()}
                      </span>
                    </Show>
                  </div>
                  <div
                    style={{
                      color: "var(--color-text-2)",
                      "font-size": "11px",
                      "line-height": "1.4",
                      "margin-top": "3px",
                      "font-family": (p.kind ?? "agent") === "terminal" ? "var(--font-mono)" : "inherit",
                      display: "-webkit-box",
                      "-webkit-line-clamp": "2",
                      "-webkit-box-orient": "vertical",
                      overflow: "hidden",
                    }}
                  >
                    {truncateGraphemes(
                      promptDisplayContent(p)
                        .replace(/\{\{cursor\}\}/g, "▏")
                        .replace(/\r?\n+/g, " ↵ "),
                      150,
                    )}
                  </div>
                </div>
              );
            }}
          </For>
          <Show when={filtered().length === 0}>
            <div style={{ padding: "20px 16px", color: "var(--color-text-2)", "font-size": "12px", "text-align": "center" }}>
              {t("prompts.empty")}
            </div>
          </Show>
        </div>
      </div>
    </div>
  );
};
