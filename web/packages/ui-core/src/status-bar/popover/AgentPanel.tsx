// status-bar/popover/AgentPanel.tsx — Claude / Codex / Antigravity / Grok 通用面板.
//
// 排版层级(unslop 数字优先法则):
//   1. KPI Strip: 顶部 2~3 张核心大字指标卡(Context 水位 / 首要配额或实时速率 / Token 累计),一眼扫出重点;
//   2. Quota:     完整配额进度条与重置倒计时;
//   3. Session & Usage: 安静对齐的元数据行(保留全量字段不丢一字)。

import { For, Show, createMemo, type Component } from "solid-js";
import { t } from "../../i18n";
import type { RenderContext } from "../widgets";
import { formatTokens } from "../widgets";
import { Row, QuotaRow, Section, StatCard, EmptyState } from "./atoms";
import { quotaBarColor } from "./colors";
import { formatRemainMs } from "./anchor";
import {
  type AgentPanelData,
  collectClaudeData,
  collectCodexData,
  collectAgyData,
  collectGrokData,
} from "./collect";

interface KpiItem {
  label: string;
  value: string;
  sub?: string | null;
  pct?: number | null;
  accentColor?: string;
}

const AgentPanel: Component<{ data: AgentPanelData }> = (props) => {
  const d = createMemo(() => props.data);
  const hasQuota = () => d().quotas.length > 0 || d().extraCredits != null;
  const hasUsage = () =>
    d().tokensUsed != null ||
    d().burnRate != null ||
    d().elapsed != null ||
    d().tokens24h != null ||
    d().cache5mUntilMs != null ||
    d().cache1hUntilMs != null;

  const resolvedCtxPct = createMemo<number | null>(() => {
    const cur = d();
    if (cur.contextUsedPct != null) return Math.round(cur.contextUsedPct);
    if (cur.contextTokens != null && cur.contextWindow != null && cur.contextWindow > 0) {
      return Math.round((cur.contextTokens / cur.contextWindow) * 100);
    }
    return null;
  });

  const kpis = createMemo<KpiItem[]>(() => {
    const cur = d();
    const out: KpiItem[] = [];
    const ctxPct = resolvedCtxPct();
    if (ctxPct != null) {
      const sub =
        cur.contextTokens != null && cur.contextWindow != null && cur.contextWindow > 0
          ? `${formatTokens(cur.contextTokens)} / ${formatTokens(cur.contextWindow)}`
          : cur.contextWindow != null && cur.contextWindow > 0
            ? `/ ${formatTokens(cur.contextWindow)}`
            : null;
      out.push({
        label: t("statusbar.popover.context_full"),
        value: `${ctxPct}%`,
        sub,
        pct: ctxPct,
        accentColor: ctxPct >= 80 ? quotaBarColor(ctxPct) : undefined,
      });
    }

    const firstQuota = cur.quotas.find((q) => q.pct != null);
    if (firstQuota && firstQuota.pct != null) {
      const qPct = Math.round(firstQuota.pct);
      out.push({
        label: firstQuota.label,
        value: `${qPct}%`,
        sub: firstQuota.resetLabel
          ? t("statusbar.popover.resets_in", { time: firstQuota.resetLabel })
          : null,
        pct: qPct,
        accentColor: qPct >= 80 ? quotaBarColor(qPct) : undefined,
      });
    } else if (cur.burnRate) {
      out.push({
        label: t("statusbar.popover.burn_rate"),
        value: formatTokens(Math.round(cur.burnRate.rate)),
        sub: `tok/min · ${cur.burnRate.level}`,
      });
    }

    if (cur.tokensUsed != null) {
      out.push({
        label: t("statusbar.popover.tokens_used"),
        value: formatTokens(cur.tokensUsed),
        sub: cur.tokens24h != null ? `24h: ${formatTokens(cur.tokens24h)}` : null,
      });
    } else if (cur.tokens24h != null) {
      out.push({
        label: t("statusbar.popover.today"),
        value: formatTokens(cur.tokens24h),
        sub: "tokens",
      });
    }
    return out;
  });

  return (
    <Show when={d().hasSession} fallback={<EmptyState />}>
      <Show when={kpis().length > 0}>
        <div
          style={{
            display: "grid",
            "grid-template-columns": `repeat(${Math.min(3, kpis().length)}, minmax(0, 1fr))`,
            gap: "8px",
          }}
        >
          <For each={kpis()}>
            {(item) => (
              <StatCard
                label={item.label}
                value={item.value}
                sub={item.sub}
                pct={item.pct}
                accentColor={item.accentColor}
              />
            )}
          </For>
        </div>
      </Show>

      <Show when={hasQuota()}>
        <Section title={t("statusbar.popover.section.quota")}>
          <For each={d().quotas}>
            {(q) => (
              <QuotaRow
                label={q.label}
                pct={q.pct}
                resetLabel={q.resetLabel ?? null}
                resetAt={q.resetAt ?? null}
              />
            )}
          </For>
          <Show when={d().extraCredits}>
            <Row label={t("statusbar.popover.extra_credits")} value={d().extraCredits!} />
          </Show>
        </Section>
      </Show>

      <Section title={t("statusbar.popover.section.session")}>
        <Show when={d().model}>
          <Row label={t("statusbar.popover.model")} value={d().model!} mono />
        </Show>
        <Show when={d().provider}>
          <Row label={t("statusbar.popover.provider")} value={d().provider!} />
        </Show>
        <Show when={d().plan}>
          <Row label={t("statusbar.popover.plan")} value={d().plan!} />
        </Show>
        <Show when={d().effort}>
          <Row label={t("statusbar.popover.effort")} value={d().effort!} />
        </Show>
        <Show when={d().sessionId}>
          <Row label={t("statusbar.popover.session")} value={d().sessionId!} mono />
        </Show>
        <Show
          when={d().contextTokens != null && d().contextWindow != null && d().contextWindow! > 0}
          fallback={
            <Show when={d().contextUsedPct != null}>
              <Row
                label={t("statusbar.popover.context_full")}
                value={`${Math.round(d().contextUsedPct!)}%${
                  d().contextWindow != null && d().contextWindow! > 0
                    ? ` / ${formatTokens(d().contextWindow!)}`
                    : ""
                }`}
              />
            </Show>
          }
        >
          <Row
            label={t("statusbar.popover.context_full")}
            value={`${formatTokens(d().contextTokens!)} / ${formatTokens(d().contextWindow!)} (${Math.round(
              d().contextUsedPct != null
                ? d().contextUsedPct!
                : (d().contextTokens! / d().contextWindow!) * 100
            )}%)`}
          />
        </Show>
        <Show when={d().cliVersion}>
          <Row label={t("statusbar.popover.cli_version")} value={d().cliVersion!} mono />
        </Show>
      </Section>

      <Show when={hasUsage()}>
        <Section title={t("statusbar.popover.section.usage")}>
          <Show when={d().tokensUsed != null}>
            <Row
              label={t("statusbar.popover.tokens_used")}
              value={formatTokens(d().tokensUsed!)}
            />
          </Show>
          <Show when={d().burnRate}>
            <Row
              label={t("statusbar.popover.burn_rate")}
              value={`${Math.round(d().burnRate!.rate)} tok/min · ${d().burnRate!.level}`}
            />
          </Show>
          <Show when={d().elapsed}>
            <Row
              label={t("statusbar.popover.elapsed")}
              value={`${Math.round(d().elapsed!.pct)}% · ${formatRemainMs(d().elapsed!.remainMs)}`}
            />
          </Show>
          <Show when={d().tokens24h != null}>
            <Row
              label={t("statusbar.popover.today")}
              value={`${formatTokens(d().tokens24h!)} tokens`}
            />
          </Show>
          <Show when={d().cache5mUntilMs != null || d().cache1hUntilMs != null}>
            <Row
              label={t("statusbar.popover.cache_ttl")}
              value={formatCacheTtl(d().cache5mUntilMs, d().cache1hUntilMs)}
            />
          </Show>
        </Section>
      </Show>
    </Show>
  );
};

/// 把 5m/1h cache 到期时刻 → 显示文案. 两个都有: "5m 3m12s · 1h 42m"; 单个: "5m 3m12s"; 都过期: "expired".
function formatCacheTtl(c5: number | null | undefined, c1: number | null | undefined): string {
  const now = Date.now();
  const parts: string[] = [];
  if (c5 != null) {
    const r = c5 - now;
    parts.push(`5m ${r > 0 ? fmtMs(r) : "expired"}`);
  }
  if (c1 != null) {
    const r = c1 - now;
    parts.push(`1h ${r > 0 ? fmtMs(r) : "expired"}`);
  }
  return parts.join(" · ") || "—";
}

function fmtMs(ms: number): string {
  const sec = Math.max(0, Math.floor(ms / 1000));
  if (sec < 60) return `${sec}s`;
  const min = Math.floor(sec / 60);
  if (min < 60) return `${min}m${sec % 60 > 0 && min < 10 ? `${sec % 60}s` : ""}`;
  return `${Math.floor(min / 60)}h${min % 60}m`;
}

/// Claude panel — 通过 collect 函数把 ctx 信号投到统一 shape, 再用 AgentPanel 渲染.
export const ClaudePanel: Component<{ ctx: RenderContext }> = (props) => (
  <AgentPanel data={collectClaudeData(props.ctx)} />
);

/// Codex panel — 同上.
export const CodexPanel: Component<{ ctx: RenderContext }> = (props) => (
  <AgentPanel data={collectCodexData(props.ctx)} />
);

/// Antigravity (`agy`) panel — 同上.
export const AgyPanel: Component<{ ctx: RenderContext }> = (props) => (
  <AgentPanel data={collectAgyData(props.ctx)} />
);

/// xAI Grok (`grok`) panel — 同上.
export const GrokPanel: Component<{ ctx: RenderContext }> = (props) => (
  <AgentPanel data={collectGrokData(props.ctx)} />
);
