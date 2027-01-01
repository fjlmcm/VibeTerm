// status-bar/popover/DetailPopover.tsx — 状态栏详情浮层容器.
//
// 单一全局触发 (StatusBar 内的 Info 图标按钮), popover 内固定显示当前终端的:
//   - 当前 Agent KPI 与会话面板(若有活跃 Agent 则置顶呈现核心指标)
//   - TerminalPanel (工作区目录 / Git 状态 / 任务元信息)

import { Show, createSignal, onCleanup, onMount, type Component } from "solid-js";
import { X } from "lucide-solid";
import { t } from "../../i18n";
import type { RenderContext } from "../widgets";
import { computeAnchor } from "./anchor";
import { TerminalPanel } from "./TerminalPanel";
import { ClaudePanel, CodexPanel, AgyPanel, GrokPanel } from "./AgentPanel";

export interface DetailPopoverProps {
  ctx: RenderContext;
  anchor: HTMLElement | undefined;
  onClose: () => void;
}

function formatAgentTitle(kind: string | null): string | null {
  switch (kind) {
    case "claude":
      return "Claude Code";
    case "codex":
      return "OpenAI Codex";
    case "agy":
      return "Google Antigravity";
    case "grok":
      return "xAI Grok";
    default:
      return kind;
  }
}

export const DetailPopover: Component<DetailPopoverProps> = (props) => {
  const [pos, setPos] = createSignal(computeAnchor(undefined));
  onMount(() => {
    const recompute = () => setPos(computeAnchor(props.anchor?.getBoundingClientRect()));
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.isComposing || e.keyCode === 229) return;
      if (e.key === "Escape") {
        e.preventDefault();
        props.onClose();
      }
    };
    recompute();
    window.addEventListener("resize", recompute);
    window.addEventListener("keydown", onKeyDown);
    onCleanup(() => {
      window.removeEventListener("resize", recompute);
      window.removeEventListener("keydown", onKeyDown);
    });
  });

  const kind = () => props.ctx.agentKind();

  return (
    <div
      data-status-popover="true"
      style={{
        position: "fixed",
        top: pos().top,
        bottom: pos().bottom,
        left: pos().left,
        "z-index": 9999,
        "min-width": "392px",
        "max-width": "min(520px, calc(100vw - 16px))",
        "max-height": pos().maxHeight,
        background: "var(--color-surface)",
        border: "1px solid var(--color-border)",
        "border-radius": "var(--r-lg, 10px)",
        "box-shadow": "var(--vt-shadow-pop, 0 10px 28px rgba(0,0,0,0.38))",
        display: "flex",
        "flex-direction": "column",
        "font-size": "12px",
        overflow: "hidden",
      }}
    >
      {/* Header — 安静句首大写标题 + 统一线宽关闭图标按钮 */}
      <div
        style={{
          display: "flex",
          "align-items": "center",
          "justify-content": "space-between",
          padding: "10px 12px 10px 14px",
          "border-bottom": "1px solid var(--color-border)",
        }}
      >
        <span
          style={{
            "font-size": "13px",
            "font-weight": 600,
            color: "var(--color-text)",
          }}
        >
          {formatAgentTitle(kind()) ?? t("statusbar.popover.tab.terminal")}
        </span>
        <button
          type="button"
          class="vt-icon-btn"
          onClick={() => props.onClose()}
          title={t("statusbar.popover.toggle_close")}
          style={{ padding: "3px" }}
        >
          <X size={14} strokeWidth={1.65} />
        </button>
      </div>

      {/* Content (滚动) — 有活跃 Agent 时核心指标置顶,下方跟工作区/Git 元信息 */}
      <div
        style={{
          "overflow-y": "auto",
          padding: "14px",
          display: "flex",
          "flex-direction": "column",
          gap: "16px",
        }}
      >
        <Show when={kind() === "claude"}>
          <ClaudePanel ctx={props.ctx} />
        </Show>
        <Show when={kind() === "codex"}>
          <CodexPanel ctx={props.ctx} />
        </Show>
        <Show when={kind() === "agy"}>
          <AgyPanel ctx={props.ctx} />
        </Show>
        <Show when={kind() === "grok"}>
          <GrokPanel ctx={props.ctx} />
        </Show>
        <TerminalPanel ctx={props.ctx} />
      </div>
    </div>
  );
};
