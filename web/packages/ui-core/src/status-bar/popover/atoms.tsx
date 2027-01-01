// status-bar/popover 原子组件 — StatCard / StatusPill / Row / QuotaRow / Section / EmptyState.
//
// 设计原则(unslop 层级法则):
//   - 核心数值用大字号(20px / 600 + tabular-nums)领衔,标签退居安静灰(11px),通过眯眼测试;
//   - 结构靠留白与 1px 细边建立,不使用重阴影或全大写吼叫式小标题;
//   - 所有数值统一开启 tabular-nums,跳变零抖动。

import { Show, type Component, type ParentComponent } from "solid-js";
import { t } from "../../i18n";
import { quotaBarColor } from "./colors";

/// 顶部核心指标卡(每卡只聚焦 1 个核心数字 + 安静标签 + 可选副文案/进度条)
export const StatCard: Component<{
  label: string;
  value: string;
  sub?: string | null;
  pct?: number | null;
  accentColor?: string;
}> = (props) => (
  <div
    style={{
      background: "var(--color-bg)",
      border: "1px solid var(--color-border)",
      "border-radius": "var(--r-md, 8px)",
      padding: "10px 12px",
      display: "flex",
      "flex-direction": "column",
      gap: "4px",
      "min-width": 0,
    }}
  >
    <div
      style={{
        "font-size": "11px",
        color: "var(--color-text-2)",
        "white-space": "nowrap",
        overflow: "hidden",
        "text-overflow": "ellipsis",
      }}
    >
      {props.label}
    </div>
    <div
      style={{
        "font-size": "20px",
        "line-height": "1.15",
        "font-weight": 600,
        "letter-spacing": "-0.3px",
        "font-variant-numeric": "tabular-nums",
        color: props.accentColor ?? "var(--color-text)",
        "white-space": "nowrap",
        overflow: "hidden",
        "text-overflow": "ellipsis",
      }}
    >
      {props.value}
    </div>
    <Show when={props.sub}>
      <div
        style={{
          "font-size": "11px",
          color: "var(--color-text-2)",
          "font-variant-numeric": "tabular-nums",
          "white-space": "nowrap",
          overflow: "hidden",
          "text-overflow": "ellipsis",
        }}
      >
        {props.sub}
      </div>
    </Show>
    <Show when={props.pct != null}>
      <div
        style={{
          position: "relative",
          width: "100%",
          height: "4px",
          "margin-top": "4px",
          background: "var(--color-border)",
          "border-radius": "2px",
          overflow: "hidden",
        }}
      >
        <div
          style={{
            position: "absolute",
            left: 0,
            top: 0,
            bottom: 0,
            width: `${Math.min(100, Math.max(0, props.pct ?? 0))}%`,
            background: props.accentColor ?? quotaBarColor(props.pct ?? 0),
            transition: "width 200ms ease",
          }}
        />
      </div>
    </Show>
  </div>
);

/// 语义状态小标签(4px 圆角软底深字,不画硬边框)
export const StatusPill: Component<{ status: string }> = (props) => {
  const tone = () => {
    switch (props.status) {
      case "waiting_input":
        return {
          bg: "var(--vt-warn-bg, rgba(245,158,11,0.15))",
          fg: "var(--vt-warn-fg, var(--color-status-waiting))",
        };
      case "stalled":
        return {
          bg: "var(--vt-bad-bg, rgba(239,68,68,0.15))",
          fg: "var(--vt-bad-fg, #f87171)",
        };
      case "done":
      case "running":
        return {
          bg: "var(--vt-ok-bg, rgba(16,185,129,0.14))",
          fg: "var(--vt-ok-fg, #34d399)",
        };
      default:
        return {
          bg: "var(--vt-chip-bg, rgba(255,255,255,0.06))",
          fg: "var(--color-text-2)",
        };
    }
  };
  return (
    <span
      style={{
        display: "inline-flex",
        "align-items": "center",
        padding: "2px 6px",
        "border-radius": "var(--r-xs, 4px)",
        "font-size": "11px",
        "font-weight": 500,
        background: tone().bg,
        color: tone().fg,
      }}
    >
      {props.status}
    </span>
  );
};

/// 单行 label/value — label 不截断, value 长时 ellipsis + 标 title + 等宽数字对齐.
export const Row: Component<{ label: string; value: string; mono?: boolean }> = (props) => (
  <div
    style={{
      display: "grid",
      "grid-template-columns": "minmax(0, max-content) 1fr",
      "column-gap": "12px",
      "align-items": "baseline",
      "min-height": "20px",
    }}
  >
    <span style={{ color: "var(--color-text-2)", "white-space": "nowrap" }}>{props.label}</span>
    <span
      style={{
        color: "var(--color-text)",
        "font-family": props.mono ? "var(--font-mono, monospace)" : undefined,
        "font-size": props.mono ? "11.5px" : "12px",
        "font-weight": props.mono ? 400 : 500,
        "font-variant-numeric": "tabular-nums",
        "min-width": 0,
        overflow: "hidden",
        "text-overflow": "ellipsis",
        "white-space": "nowrap",
        "text-align": "right",
      }}
      title={props.value}
    >
      {props.value}
    </span>
  </div>
);

/// 配额行 — label · pct · 进度条 · 可选 reset 信息. pct null 时显示 "—" 不画条.
export const QuotaRow: Component<{
  label: string;
  pct: number | null;
  resetLabel?: string | null;
  resetAt?: string | null;
}> = (props) => (
  <div style={{ display: "flex", "flex-direction": "column", gap: "4px" }}>
    <div
      style={{
        display: "flex",
        "align-items": "baseline",
        "justify-content": "space-between",
        gap: "8px",
        "font-size": "12px",
      }}
    >
      <span style={{ color: "var(--color-text-2)" }}>{props.label}</span>
      <span
        style={{
          color: props.pct != null ? quotaBarColor(props.pct) : "var(--color-text-2)",
          "font-variant-numeric": "tabular-nums",
          "font-weight": 600,
        }}
      >
        {props.pct != null ? `${Math.round(props.pct)}%` : "—"}
      </span>
    </div>
    <Show when={props.pct != null}>
      <div
        style={{
          position: "relative",
          width: "100%",
          height: "5px",
          background: "var(--color-border)",
          "border-radius": "2.5px",
          overflow: "hidden",
        }}
      >
        <div
          style={{
            position: "absolute",
            left: 0,
            top: 0,
            bottom: 0,
            width: `${Math.min(100, Math.max(0, props.pct ?? 0))}%`,
            background: quotaBarColor(props.pct ?? 0),
            transition: "width 200ms ease",
          }}
        />
      </div>
    </Show>
    <Show when={props.resetLabel || props.resetAt}>
      <div
        style={{
          "font-size": "11px",
          color: "var(--color-text-2)",
          "font-variant-numeric": "tabular-nums",
          display: "flex",
          "justify-content": "space-between",
          gap: "8px",
        }}
      >
        <Show when={props.resetLabel}>
          <span>{t("statusbar.popover.resets_in", { time: props.resetLabel! })}</span>
        </Show>
        <Show when={props.resetAt}>
          <span>
            {t("statusbar.popover.reset_at")} {props.resetAt}
          </span>
        </Show>
      </div>
    </Show>
  </div>
);

/// 分组块:安静句首大写小标题(去除全大写宽字距与重复顶底粗线) + 统一 6px 行距.
export const Section: ParentComponent<{ title: string }> = (props) => (
  <section style={{ display: "flex", "flex-direction": "column", gap: "8px" }}>
    <header
      style={{
        "font-size": "11.5px",
        color: "var(--color-text-2)",
        "font-weight": 500,
      }}
    >
      {props.title}
    </header>
    <div style={{ display: "flex", "flex-direction": "column", gap: "6px" }}>{props.children}</div>
  </section>
);

/// 该 agent 当前无活跃 session 的占位.
export const EmptyState: Component = () => (
  <div
    style={{
      padding: "20px 12px",
      "text-align": "center",
      color: "var(--color-text-2)",
      "font-size": "12px",
    }}
  >
    {t("statusbar.popover.no_session")}
  </div>
);
