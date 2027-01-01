// 设置 · 终端 tab
//
// 外观:字体族 / 字号 / 行高 / 光标样式 / 光标闪烁 / 内边距
// 行为:关闭含终端的任务前是否确认
//
// 全部经 @vibeterm/ui-core 的 terminal/prefs (localStorage) 持久化 —— 纯前端、
// 零侵入,改动经 createEffect 实时应用到所有已挂载终端。

import { For, createSignal, onMount, type Component, type JSX } from "solid-js";
import { RotateCcw } from "lucide-solid";
import type { NewTaskPosition } from "@vibeterm/ipc-types";
import {
  ipc,
  t,
  getTerminalFontSize,
  setTerminalFontSize,
  terminalFontFamily,
  setTerminalFontFamily,
  terminalLineHeight,
  setTerminalLineHeight,
  terminalCursorStyle,
  setTerminalCursorStyle,
  terminalCursorBlink,
  setTerminalCursorBlink,
  terminalPaddingX,
  setTerminalPaddingX,
  terminalPaddingY,
  setTerminalPaddingY,
  shouldConfirmCloseTask,
  setConfirmCloseTask,
  terminalClickMovesCursor,
  setTerminalClickMovesCursor,
  terminalCopyOnSelect,
  setTerminalCopyOnSelect,
  terminalPasteProtection,
  setTerminalPasteProtection,
  terminalDimInactiveSplits,
  setTerminalDimInactiveSplits,
  terminalMinContrast,
  setTerminalMinContrast,
  terminalExternalEditor,
  setTerminalExternalEditor,
  isMacPlatform,
  resetTerminalPrefs,
  type CursorStyle,
  type ExternalEditor,
} from "@vibeterm/ui-core";

const CURSOR_STYLES: readonly CursorStyle[] = ["block", "bar", "underline"];
const CONTRAST_PRESETS: ReadonlyArray<{ value: number; key: string }> = [
  { value: 1, key: "off" },
  { value: 3, key: "soft" },
  { value: 4.5, key: "aa" },
  { value: 7, key: "aaa" },
];
const EDITOR_OPTIONS: readonly ExternalEditor[] = [
  "reveal",
  "vscode",
  "cursor",
  "windsurf",
  "zed",
  "xcode",
  "system",
];
const DEFAULT_FONT_SIZE = 13;
const NEW_TASK_POSITIONS: readonly NewTaskPosition[] = ["bottom", "top"];

export const TerminalTab: Component = () => {
  // shell 集成、跨任务 AI 桥接与新建任务插入位置来自后端 config.toml,非 localStorage
  const [shellIntegration, setShellIntegrationSig] = createSignal(true);
  const [agentBridge, setAgentBridgeSig] = createSignal(true);
  const [newTaskPosition, setNewTaskPositionSig] = createSignal<NewTaskPosition>("bottom");
  const [maxConcurrentWorkers, setMaxConcurrentWorkersSig] = createSignal(6);
  onMount(async () => {
    try {
      const cfg = await ipc.getConfig();
      setShellIntegrationSig(cfg.shell_integration);
      setAgentBridgeSig(cfg.agent_bridge ?? true);
      setNewTaskPositionSig(cfg.new_task_position ?? "bottom");
      setMaxConcurrentWorkersSig(cfg.max_concurrent_workers ?? 6);
    } catch {
      /* 取不到就保持默认 */
    }
  });
  const toggleShellIntegration = (v: boolean) => {
    setShellIntegrationSig(v);
    ipc.setShellIntegration(v).catch((e) => console.warn("[settings] setShellIntegration failed", e));
  };
  const toggleAgentBridge = (v: boolean) => {
    setAgentBridgeSig(v);
    ipc.setAgentBridge(v).catch((e) => console.warn("[settings] setAgentBridge failed", e));
  };
  const changeNewTaskPosition = (pos: NewTaskPosition) => {
    setNewTaskPositionSig(pos);
    ipc
      .setNewTaskPosition(pos)
      .catch((e) => console.warn("[settings] setNewTaskPosition failed", e));
  };
  const changeMaxConcurrentWorkers = (raw: number) => {
    const clamped = Math.max(1, Math.min(64, Math.round(raw)));
    setMaxConcurrentWorkersSig(clamped);
    ipc
      .setMaxConcurrentWorkers(clamped)
      .catch((e) => console.warn("[settings] setMaxConcurrentWorkers failed", e));
  };

  return (
    <div style={{ display: "flex", "flex-direction": "column", gap: "18px", "max-width": "520px" }}>
      {/* ---- 外观 ---- */}
      <section style={{ display: "flex", "flex-direction": "column", gap: "10px" }}>
        <SectionTitle
          title={t("settings.terminal.appearance")}
          action={
            <button
              onClick={() => {
                resetTerminalPrefs();
                setTerminalFontSize(DEFAULT_FONT_SIZE);
              }}
              title={t("settings.terminal.reset")}
              style={resetBtn()}
            >
              <RotateCcw size={11} /> {t("settings.terminal.reset")}
            </button>
          }
        />

        <Field label={t("settings.terminal.font_family")} hint={t("settings.terminal.font_family_hint")}>
          <input
            type="text"
            value={terminalFontFamily()}
            spellcheck={false}
            onChange={(e) => setTerminalFontFamily(e.currentTarget.value)}
            placeholder="JetBrains Mono, ..."
            style={{ ...inputStyle(), flex: 1, "min-width": "240px" }}
          />
        </Field>

        <Field label={t("settings.terminal.font_size")}>
          <input
            type="number"
            min={8}
            max={32}
            value={getTerminalFontSize()}
            onInput={(e) => {
              const n = parseInt(e.currentTarget.value, 10);
              if (Number.isFinite(n)) setTerminalFontSize(n);
            }}
            style={{ ...inputStyle(), width: "72px" }}
          />
          <Unit>px</Unit>
        </Field>

        <Field label={t("settings.terminal.line_height")}>
          <input
            type="number"
            min={1}
            max={2}
            step={0.05}
            value={terminalLineHeight()}
            onInput={(e) => {
              const n = Number(e.currentTarget.value);
              if (Number.isFinite(n)) setTerminalLineHeight(n);
            }}
            style={{ ...inputStyle(), width: "72px" }}
          />
        </Field>

        <Field label={t("settings.terminal.cursor_style")}>
          <select
            value={terminalCursorStyle()}
            onChange={(e) => setTerminalCursorStyle(e.currentTarget.value as CursorStyle)}
            style={{ ...inputStyle(), width: "140px", cursor: "pointer" }}
          >
            <For each={CURSOR_STYLES}>
              {(s) => <option value={s}>{t(`settings.terminal.cursor.${s}`)}</option>}
            </For>
          </select>
        </Field>

        <Field label={t("settings.terminal.cursor_blink")}>
          <input
            type="checkbox"
            checked={terminalCursorBlink()}
            onChange={(e) => setTerminalCursorBlink(e.currentTarget.checked)}
          />
        </Field>

        <Field label={t("settings.terminal.padding")}>
          <Unit>X</Unit>
          <input
            type="number"
            min={0}
            max={40}
            value={terminalPaddingX()}
            onInput={(e) => {
              const n = parseInt(e.currentTarget.value, 10);
              if (Number.isFinite(n)) setTerminalPaddingX(n);
            }}
            style={{ ...inputStyle(), width: "64px" }}
          />
          <Unit>Y</Unit>
          <input
            type="number"
            min={0}
            max={40}
            value={terminalPaddingY()}
            onInput={(e) => {
              const n = parseInt(e.currentTarget.value, 10);
              if (Number.isFinite(n)) setTerminalPaddingY(n);
            }}
            style={{ ...inputStyle(), width: "64px" }}
          />
          <Unit>px</Unit>
        </Field>

        <Field
          label={t("settings.terminal.min_contrast")}
          hint={t("settings.terminal.min_contrast_hint")}
        >
          <select
            data-testid="terminal-min-contrast-select"
            value={String(terminalMinContrast())}
            onChange={(e) => setTerminalMinContrast(Number(e.currentTarget.value))}
            style={{ ...inputStyle(), width: "180px", cursor: "pointer" }}
          >
            <For each={CONTRAST_PRESETS}>
              {(opt) => (
                <option value={String(opt.value)}>
                  {t(`settings.terminal.contrast.${opt.key}`)}
                </option>
              )}
            </For>
          </select>
        </Field>

        <label
          style={{
            display: "flex",
            "align-items": "center",
            gap: "8px",
            cursor: "pointer",
            "font-size": "12px",
            "margin-top": "2px",
          }}
        >
          <input
            type="checkbox"
            data-testid="terminal-dim-inactive-checkbox"
            checked={terminalDimInactiveSplits()}
            onChange={(e) => setTerminalDimInactiveSplits(e.currentTarget.checked)}
          />
          {t("settings.terminal.dim_inactive_splits")}
        </label>
      </section>

      {/* ---- 行为 ---- */}
      <section style={{ display: "flex", "flex-direction": "column", gap: "10px" }}>
        <SectionTitle title={t("settings.terminal.behavior")} />

        <Field
          label={t("settings.terminal.external_editor")}
          hint={t("settings.terminal.external_editor_hint")}
        >
          <select
            data-testid="terminal-editor-select"
            value={terminalExternalEditor()}
            onChange={(e) => setTerminalExternalEditor(e.currentTarget.value as ExternalEditor)}
            style={{ ...inputStyle(), width: "220px", cursor: "pointer" }}
          >
            <For each={EDITOR_OPTIONS.filter((ed) => ed !== "xcode" || isMacPlatform())}>
              {(ed) => <option value={ed}>{t(`settings.terminal.editor.${ed}`)}</option>}
            </For>
          </select>
        </Field>

        <Field
          label={t("settings.terminal.new_task_position")}
          hint={t("settings.terminal.new_task_position_hint")}
        >
          <select
            data-testid="select-new-task-position"
            value={newTaskPosition()}
            onChange={(e) => changeNewTaskPosition(e.currentTarget.value as NewTaskPosition)}
            style={{ ...inputStyle(), width: "220px", cursor: "pointer" }}
          >
            <For each={NEW_TASK_POSITIONS}>
              {(pos) => <option value={pos}>{t(`settings.terminal.new_task_pos.${pos}`)}</option>}
            </For>
          </select>
        </Field>

        <label style={{ display: "flex", "align-items": "center", gap: "8px", cursor: "pointer", "font-size": "12px" }}>
          <input
            type="checkbox"
            data-testid="terminal-click-cursor-checkbox"
            checked={terminalClickMovesCursor()}
            onChange={(e) => setTerminalClickMovesCursor(e.currentTarget.checked)}
          />
          {t("settings.terminal.click_moves_cursor")}
        </label>
        <div style={{ "font-size": "11px", color: "var(--color-text-2)", "line-height": "1.5", "padding-left": "24px" }}>
          {t("settings.terminal.click_moves_cursor_hint")}
        </div>

        <label style={{ display: "flex", "align-items": "center", gap: "8px", cursor: "pointer", "font-size": "12px" }}>
          <input
            type="checkbox"
            data-testid="terminal-copy-on-select-checkbox"
            checked={terminalCopyOnSelect()}
            onChange={(e) => setTerminalCopyOnSelect(e.currentTarget.checked)}
          />
          {t("settings.terminal.copy_on_select")}
        </label>

        <label style={{ display: "flex", "align-items": "center", gap: "8px", cursor: "pointer", "font-size": "12px" }}>
          <input
            type="checkbox"
            data-testid="terminal-paste-protection-checkbox"
            checked={terminalPasteProtection()}
            onChange={(e) => setTerminalPasteProtection(e.currentTarget.checked)}
          />
          {t("settings.terminal.paste_protection")}
        </label>
        <div style={{ "font-size": "11px", color: "var(--color-text-2)", "line-height": "1.5", "padding-left": "24px" }}>
          {t("settings.terminal.paste_protection_hint")}
        </div>
        <label style={{ display: "flex", "align-items": "center", gap: "8px", cursor: "pointer", "font-size": "12px" }}>
          <input
            type="checkbox"
            checked={shouldConfirmCloseTask()}
            onChange={(e) => setConfirmCloseTask(e.currentTarget.checked)}
          />
          {t("settings.terminal.confirm_close")}
        </label>
        <div style={{ "font-size": "11px", color: "var(--color-text-2)", "line-height": "1.5", "padding-left": "24px" }}>
          {t("settings.terminal.confirm_close_hint")}
        </div>

        <label style={{ display: "flex", "align-items": "center", gap: "8px", cursor: "pointer", "font-size": "12px", "margin-top": "4px" }}>
          <input
            type="checkbox"
            checked={shellIntegration()}
            onChange={(e) => toggleShellIntegration(e.currentTarget.checked)}
          />
          {t("settings.terminal.shell_integration")}
        </label>
        <div style={{ "font-size": "11px", color: "var(--color-text-2)", "line-height": "1.5", "padding-left": "24px" }}>
          {t("settings.terminal.shell_integration_hint")}
        </div>

        <label style={{ display: "flex", "align-items": "center", gap: "8px", cursor: "pointer", "font-size": "12px", "margin-top": "4px" }}>
          <input
            type="checkbox"
            data-testid="toggle-agent-bridge"
            checked={agentBridge()}
            onChange={(e) => toggleAgentBridge(e.currentTarget.checked)}
          />
          {t("settings.terminal.agent_bridge")}
        </label>
        <div style={{ "font-size": "11px", color: "var(--color-text-2)", "line-height": "1.5", "padding-left": "24px" }}>
          {t("settings.terminal.agent_bridge_hint")}
        </div>

        <Field
          label={t("settings.terminal.max_concurrent_workers")}
          hint={t("settings.terminal.max_concurrent_workers_hint")}
        >
          <input
            type="number"
            data-testid="input-max-concurrent-workers"
            min={1}
            max={64}
            value={maxConcurrentWorkers()}
            onInput={(e) => {
              const n = parseInt(e.currentTarget.value, 10);
              if (Number.isFinite(n)) changeMaxConcurrentWorkers(n);
            }}
            onChange={(e) => {
              const n = parseInt(e.currentTarget.value, 10);
              const next = Number.isFinite(n)
                ? Math.max(1, Math.min(64, Math.round(n)))
                : maxConcurrentWorkers();
              changeMaxConcurrentWorkers(next);
              e.currentTarget.value = String(next);
            }}
            style={{ ...inputStyle(), width: "72px" }}
          />
        </Field>
      </section>
    </div>
  );
};

// ---- 小组件 ----

const SectionTitle: Component<{ title: string; action?: JSX.Element }> = (props) => (
  <div style={{ display: "flex", "align-items": "center", gap: "8px" }}>
    <h3 style={{ margin: 0, "font-size": "13px", "font-weight": 600 }}>{props.title}</h3>
    <div style={{ flex: 1 }} />
    {props.action}
  </div>
);

const Field: Component<{ label: string; hint?: string; children: JSX.Element }> = (props) => (
  <div style={{ display: "flex", "flex-direction": "column", gap: "3px" }}>
    <div style={{ display: "flex", "align-items": "center", gap: "8px" }}>
      <span style={{ "min-width": "88px", "font-size": "12px", color: "var(--color-text)" }}>{props.label}</span>
      {props.children}
    </div>
    {props.hint && (
      <span style={{ "font-size": "11px", color: "var(--color-text-2)", "padding-left": "96px" }}>{props.hint}</span>
    )}
  </div>
);

const Unit: Component<{ children: JSX.Element }> = (props) => (
  <span style={{ "font-size": "11px", color: "var(--color-text-2)" }}>{props.children}</span>
);

function inputStyle(): JSX.CSSProperties {
  return {
    background: "var(--color-surface)",
    border: "1px solid var(--color-border)",
    "border-radius": "4px",
    color: "var(--color-text)",
    padding: "4px 8px",
    "font-size": "12px",
  };
}

function resetBtn(): JSX.CSSProperties {
  return {
    display: "inline-flex",
    "align-items": "center",
    gap: "4px",
    padding: "4px 10px",
    background: "transparent",
    color: "var(--color-text-2)",
    border: "1px solid var(--color-border)",
    "border-radius": "4px",
    cursor: "pointer",
    "font-size": "11px",
  };
}
