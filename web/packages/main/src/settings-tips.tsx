// 设置 · 使用小技巧 tab(隐藏高频能力速查:AI 协作 / 光标与自然编辑 / 路径与无鼠标提取 / 多任务与分屏)

import { For, Show, type Component } from "solid-js";
import { formatChord, isMacPlatform, keysFor, t } from "@vibeterm/ui-core";

export interface TipsTabProps {
  onNavigateTab?: (tab: "terminal" | "keys" | "prompts") => void;
}

interface TipCardItem {
  id: string;
  badge: () => string;
  titleKey: string;
  descKey: string;
  jumpTab?: "terminal" | "keys" | "prompts";
  jumpLabelKey?: string;
}

const liveChord = (cmd: string, macDef: string, otherDef: string) =>
  formatChord(keysFor(cmd) ?? (isMacPlatform() ? macDef : otherDef));

export const TipsTab: Component<TipsTabProps> = (props) => {
  const sections = (): Array<{ id: string; titleKey: string; items: TipCardItem[] }> => [
    {
      id: "input",
      titleKey: "tips.section.input",
      items: [
        {
          id: "click_cursor",
          badge: () => (isMacPlatform() ? "Click / Option+Click" : "Click / Alt+Click"),
          titleKey: "tips.card.click_cursor.title",
          descKey: "tips.card.click_cursor.desc",
          jumpTab: "terminal",
          jumpLabelKey: "tips.jump.terminal",
        },
        {
          id: "natural_edit",
          badge: () =>
            isMacPlatform()
              ? "Option+←/→ · Cmd+←/→ · Shift+Enter"
              : "Alt+←/→ · Ctrl+A/E · Shift+Enter",
          titleKey: "tips.card.natural_edit.title",
          descKey: "tips.card.natural_edit.desc",
        },
        {
          id: "prompt_and_image",
          badge: () =>
            `${liveChord("prompt_picker", "DoubleTap+Mod", "DoubleTap+Mod")} · ${
              isMacPlatform() ? "Cmd+V" : "Ctrl+Shift+V"
            }`,
          titleKey: "tips.card.prompt_image.title",
          descKey: "tips.card.prompt_image.desc",
          jumpTab: "prompts",
          jumpLabelKey: "tips.jump.prompts",
        },
      ],
    },
    {
      id: "links",
      titleKey: "tips.section.links",
      items: [
        {
          id: "smart_links",
          badge: () => (isMacPlatform() ? "Cmd+Click" : "Ctrl+Click"),
          titleKey: "tips.card.smart_links.title",
          descKey: "tips.card.smart_links.desc",
          jumpTab: "terminal",
          jumpLabelKey: "tips.jump.terminal",
        },
        {
          id: "quick_select",
          badge: () => liveChord("quick_select", "Mod+Shift+H", "Ctrl+Shift+H"),
          titleKey: "tips.card.quick_select.title",
          descKey: "tips.card.quick_select.desc",
        },
      ],
    },
    {
      id: "commands",
      titleKey: "tips.section.commands",
      items: [
        {
          id: "prompt_jump",
          badge: () =>
            `${liveChord("jump_prev_prompt", "Mod+ArrowUp", "Ctrl+Shift+ArrowUp")} / ↓`,
          titleKey: "tips.card.prompt_jump.title",
          descKey: "tips.card.prompt_jump.desc",
        },
        {
          id: "search_and_scroll",
          badge: () => liveChord("find_in_terminal", "Mod+F", "Ctrl+Shift+F"),
          titleKey: "tips.card.search_scroll.title",
          descKey: "tips.card.search_scroll.desc",
        },
      ],
    },
    {
      id: "multitask",
      titleKey: "tips.section.multitask",
      items: [
        {
          id: "fleet_legion",
          badge: () => "vibeterm spawn · --after · --verify · watch · inbox",
          titleKey: "tips.card.fleet_legion.title",
          descKey: "tips.card.fleet_legion.desc",
          jumpTab: "terminal",
          jumpLabelKey: "tips.jump.terminal",
        },
        {
          id: "agent_bridge",
          badge: () => "vibeterm list · vibeterm ask",
          titleKey: "tips.card.agent_bridge.title",
          descKey: "tips.card.agent_bridge.desc",
          jumpTab: "terminal",
          jumpLabelKey: "tips.jump.terminal",
        },
        {
          id: "attention_jump",
          badge: () =>
            `${liveChord("jump_attention_task", "Mod+Shift+U", "Ctrl+Shift+U")} · ${liveChord(
              "jump_last_task",
              "Mod+Shift+J",
              "Ctrl+Shift+J",
            )}`,
          titleKey: "tips.card.attention_jump.title",
          descKey: "tips.card.attention_jump.desc",
        },
        {
          id: "split_mastery",
          badge: () =>
            `${liveChord("toggle_split_zoom", "Mod+Shift+Enter", "Ctrl+Shift+Enter")} · ${
              isMacPlatform() ? "Cmd+Option+←/→/↑/↓" : "Alt+Shift+←/→/↑/↓"
            }`,
          titleKey: "tips.card.split_mastery.title",
          descKey: "tips.card.split_mastery.desc",
          jumpTab: "keys",
          jumpLabelKey: "tips.jump.keys",
        },
      ],
    },
  ];

  return (
    <div
      data-testid="settings-tips-view"
      style={{ display: "flex", "flex-direction": "column", gap: "18px", "max-width": "740px" }}
    >
      <div>
        <h3 style={{ margin: "0 0 6px 0", "font-size": "14px" }}>{t("tips.title")}</h3>
        <div style={{ color: "var(--color-text-2)", "font-size": "12px", "line-height": "1.5" }}>
          {t("tips.subtitle")}
        </div>
      </div>

      <For each={sections()}>
        {(sec) => (
          <section style={{ display: "flex", "flex-direction": "column", gap: "8px" }}>
            <div
              style={{
                "font-size": "12px",
                "font-weight": 600,
                color: "var(--color-text-2)",
              }}
            >
              {t(sec.titleKey)}
            </div>
            <div
              style={{
                display: "grid",
                "grid-template-columns": "repeat(auto-fill, minmax(310px, 1fr))",
                gap: "12px",
              }}
            >
              <For each={sec.items}>
                {(card) => (
                  <div
                    data-testid={`tip-card-${card.id}`}
                    style={{
                      background: "var(--color-bg)",
                      border: "1px solid var(--color-border)",
                      "border-radius": "var(--r-md, 8px)",
                      padding: "14px 16px",
                      display: "flex",
                      "flex-direction": "column",
                      gap: "8px",
                    }}
                  >
                    <div
                      style={{
                        display: "flex",
                        "align-items": "center",
                        "justify-content": "space-between",
                        gap: "8px",
                        "flex-wrap": "wrap",
                      }}
                    >
                      <strong style={{ "font-size": "13px", "font-weight": 600, color: "var(--color-text)" }}>
                        {t(card.titleKey)}
                      </strong>
                      <code
                        style={{
                          "font-family": "var(--font-mono)",
                          "font-size": "10.5px",
                          background: "var(--vt-chip-bg, var(--color-surface))",
                          "border-radius": "var(--r-xs, 4px)",
                          padding: "2px 6px",
                          color: "var(--color-text-2)",
                        }}
                      >
                        {card.badge()}
                      </code>
                    </div>
                    <div
                      style={{
                        "font-size": "12px",
                        color: "var(--color-text-2)",
                        "line-height": "1.55",
                        flex: 1,
                      }}
                    >
                      {t(card.descKey)}
                    </div>
                    <Show when={card.jumpTab && props.onNavigateTab}>
                      <div>
                        <button
                          type="button"
                          class="vt-ghost-btn"
                          onClick={() => props.onNavigateTab?.(card.jumpTab!)}
                          style={{
                            padding: "3px 7px",
                            "margin-left": "-7px",
                            color: "var(--color-accent)",
                            "font-size": "11.5px",
                          }}
                        >
                          {t(card.jumpLabelKey!)} →
                        </button>
                      </div>
                    </Show>
                  </div>
                )}
              </For>
            </div>
          </section>
        )}
      </For>
    </div>
  );
};
