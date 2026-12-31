// 设置 · 快捷键 tab(VibeTerm + xterm 全量总览:可自定义录入 + 内置固定键盘/鼠标操作)

import {
  For,
  Show,
  createEffect,
  createMemo,
  createSignal,
  onCleanup,
  onMount,
  type Component,
} from "solid-js";
import { Check, RotateCcw, Search } from "lucide-solid";
import {
  formatChord,
  ipc,
  isMacPlatform,
  setKeybindingRecording,
  t,
} from "@vibeterm/ui-core";
import type { KeybindingEntry, KeybindingsFile } from "@vibeterm/ipc-types";
import { ConfirmDialog } from "./dialogs";

const TASK_GLOBAL_CMDS = new Set([
  "command_palette",
  "new_task",
  "next_task",
  "prev_task",
  "jump_attention_task",
  "jump_last_task",
  "open_settings",
  "prompt_picker",
]);

const SPLIT_CMDS = new Set([
  "new_terminal",
  "close_terminal",
  "split_horizontal",
  "split_vertical",
  "close_split",
  "focus_split_left",
  "focus_split_right",
  "focus_split_up",
  "focus_split_down",
  "toggle_split_zoom",
]);

interface BuiltinShortcutItem {
  id: string;
  labelKey: string;
  descKey: string;
  macKeys: string;
  otherKeys: string;
}

const BUILTIN_SHORTCUTS: readonly BuiltinShortcutItem[] = [
  {
    id: "jump_task_num",
    labelKey: "kb.builtin.jump_task_num",
    descKey: "kb.builtin.jump_task_num_desc",
    macKeys: "Cmd+1..9",
    otherKeys: "Ctrl+Alt+1..9",
  },
  {
    id: "copy",
    labelKey: "kb.builtin.copy",
    descKey: "kb.builtin.copy_desc",
    macKeys: "Cmd+C",
    otherKeys: "Ctrl+Shift+C",
  },
  {
    id: "paste",
    labelKey: "kb.builtin.paste",
    descKey: "kb.builtin.paste_desc",
    macKeys: "Cmd+V",
    otherKeys: "Ctrl+Shift+V",
  },
  {
    id: "select_all",
    labelKey: "kb.builtin.select_all",
    descKey: "kb.builtin.select_all_desc",
    macKeys: "Cmd+A",
    otherKeys: "Ctrl+Shift+A",
  },
  {
    id: "newline",
    labelKey: "kb.builtin.newline",
    descKey: "kb.builtin.newline_desc",
    macKeys: "Shift+Enter",
    otherKeys: "Shift+Enter",
  },
  {
    id: "word_move",
    labelKey: "kb.builtin.word_move",
    descKey: "kb.builtin.word_move_desc",
    macKeys: "Option+← / →",
    otherKeys: "Alt+← / →",
  },
  {
    id: "word_delete",
    labelKey: "kb.builtin.word_delete",
    descKey: "kb.builtin.word_delete_desc",
    macKeys: "Option+Backspace",
    otherKeys: "Alt+Backspace",
  },
  {
    id: "line_move",
    labelKey: "kb.builtin.line_move",
    descKey: "kb.builtin.line_move_desc",
    macKeys: "Cmd+← / → (Ctrl+A / E)",
    otherKeys: "Ctrl+A / Ctrl+E",
  },
  {
    id: "line_delete",
    labelKey: "kb.builtin.line_delete",
    descKey: "kb.builtin.line_delete_desc",
    macKeys: "Cmd+Backspace (Ctrl+U)",
    otherKeys: "Ctrl+U",
  },
  {
    id: "click_cursor",
    labelKey: "kb.builtin.click_cursor",
    descKey: "kb.builtin.click_cursor_desc",
    macKeys: "Click / Option+Click",
    otherKeys: "Click / Alt+Click",
  },
  {
    id: "open_link",
    labelKey: "kb.builtin.open_link",
    descKey: "kb.builtin.open_link_desc",
    macKeys: "Cmd+Click",
    otherKeys: "Ctrl+Click",
  },
  {
    id: "force_select",
    labelKey: "kb.builtin.force_select",
    descKey: "kb.builtin.force_select_desc",
    macKeys: "Option+Drag",
    otherKeys: "Shift+Drag",
  },
  {
    id: "equalize_split",
    labelKey: "kb.builtin.equalize_split",
    descKey: "kb.builtin.equalize_split_desc",
    macKeys: "Double-Click Splitter",
    otherKeys: "Double-Click Splitter",
  },
];

export const KeysTab: Component = () => {
  const [file, setFile] = createSignal<KeybindingsFile | null>(null);
  const [recordingCmd, setRecordingCmd] = createSignal<string | null>(null);
  const [query, setQuery] = createSignal("");
  const [savedAt, setSavedAt] = createSignal(0);
  const [saveErr, setSaveErr] = createSignal(false);
  const [confirmResetOpen, setConfirmResetOpen] = createSignal(false);
  const DOUBLE_TAP_MS = 300;
  let lastModTap: { key: string; t: number } | null = null;

  createEffect(() => setKeybindingRecording(recordingCmd() !== null));
  onCleanup(() => setKeybindingRecording(false));

  onMount(async () => {
    setFile(await ipc.getKeybindings().catch(() => null));
  });

  const startRecord = (cmd: string) => {
    setRecordingCmd(cmd);
    lastModTap = null;
  };

  const writeKeys = (cmd: string, newKeys: string) => {
    const f = file();
    if (!f) return;
    const bindings = f.bindings.map((b) =>
      b.command === cmd ? { ...b, keys: newKeys } : b,
    );
    setFile({ ...f, bindings });
    setRecordingCmd(null);
  };

  const captureKey = (e: KeyboardEvent, cmd: string) => {
    if (e.isComposing || e.keyCode === 229) return;
    e.preventDefault();
    e.stopPropagation();
    e.stopImmediatePropagation();
    if (e.key === "AltGraph" || e.getModifierState?.("AltGraph")) {
      lastModTap = null;
      return;
    }
    if (e.key === "Escape") {
      setRecordingCmd(null);
      lastModTap = null;
      return;
    }
    const isMac = isMacPlatform();
    if (["Meta", "Control", "Shift", "Alt"].includes(e.key)) {
      if (e.repeat) return;
      const now = Date.now();
      if (lastModTap && lastModTap.key === e.key && now - lastModTap.t < DOUBLE_TAP_MS) {
        const tag =
          e.key === "Meta"
            ? isMac
              ? "Mod"
              : "Meta"
            : e.key === "Control"
              ? isMac
                ? "Control"
                : "Mod"
              : e.key;
        writeKeys(cmd, `DoubleTap+${tag}`);
        lastModTap = null;
        return;
      }
      lastModTap = { key: e.key, t: now };
      return;
    }
    lastModTap = null;
    const isFnKey = /^F([1-9]|1[0-2])$/.test(e.key);
    const hasPrimaryMod = e.metaKey || e.ctrlKey || e.altKey;
    const isNonPrintable = e.key.length > 1 && e.key !== " ";
    if (!hasPrimaryMod && !isFnKey && !(e.shiftKey && isNonPrintable)) {
      return;
    }
    const parts: string[] = [];
    if (isMac) {
      if (e.metaKey) parts.push("Mod");
      if (e.ctrlKey) parts.push("Control");
    } else {
      if (e.ctrlKey) parts.push("Mod");
      if (e.metaKey) parts.push("Meta");
    }
    if (e.shiftKey) parts.push("Shift");
    if (e.altKey) parts.push("Alt");
    let key = e.key;
    if (isMac && e.altKey && /^Key[A-Z]$/.test(e.code)) {
      key = e.code.slice(3);
    } else if (e.shiftKey && e.code === "BracketLeft") {
      key = "[";
    } else if (e.shiftKey && e.code === "BracketRight") {
      key = "]";
    } else if (key.length === 1) {
      key = key.toUpperCase();
    }
    parts.push(key);
    writeKeys(cmd, parts.join("+"));
  };

  const reset = async (cmd: string) => {
    setRecordingCmd(null);
    try {
      const defaults = await ipc.getDefaultKeybindings();
      const def = defaults.bindings.find((b) => b.command === cmd);
      if (!def) return;
      setFile((cur) => {
        if (!cur) return cur;
        return {
          ...cur,
          bindings: cur.bindings.map((b) => (b.command === cmd ? { ...b, keys: def.keys } : b)),
        };
      });
    } catch (e) {
      console.error("[settings] reset keybinding failed", e);
    }
  };

  const save = async () => {
    const f = file();
    if (!f) return;
    try {
      await ipc.saveKeybindings(f);
      setSaveErr(false);
      setSavedAt(Date.now());
      setTimeout(() => setSavedAt(0), 3000);
    } catch (e) {
      console.error("[settings] save keybindings failed", e);
      setSaveErr(true);
    }
  };

  const doResetAll = async () => {
    setConfirmResetOpen(false);
    try {
      const fresh = await ipc.resetKeybindings();
      setFile(fresh);
      setSavedAt(Date.now());
    } catch (e) {
      console.error("[settings] reset keybindings failed", e);
    }
  };

  const matchesFilter = (textParts: string[]) => {
    const q = query().trim().toLowerCase();
    if (!q) return true;
    return textParts.some((s) => s.toLowerCase().includes(q));
  };

  const groupedEditable = createMemo(() => {
    const bindings = file()?.bindings ?? [];
    const filtered = bindings.filter((b) =>
      matchesFilter([t(`kb.command.${b.command}`), formatChord(b.keys), b.command]),
    );
    const tasksGroup: KeybindingEntry[] = [];
    const splitsGroup: KeybindingEntry[] = [];
    const terminalGroup: KeybindingEntry[] = [];
    for (const b of filtered) {
      if (TASK_GLOBAL_CMDS.has(b.command)) tasksGroup.push(b);
      else if (SPLIT_CMDS.has(b.command)) splitsGroup.push(b);
      else terminalGroup.push(b);
    }
    return [
      { id: "tasks", title: t("settings.keys.group.tasks"), items: tasksGroup },
      { id: "splits", title: t("settings.keys.group.splits"), items: splitsGroup },
      { id: "terminal", title: t("settings.keys.group.terminal"), items: terminalGroup },
    ].filter((g) => g.items.length > 0);
  });

  const filteredBuiltins = createMemo(() => {
    const isMac = isMacPlatform();
    return BUILTIN_SHORTCUTS.filter((it) =>
      matchesFilter([
        t(it.labelKey),
        t(it.descKey),
        isMac ? it.macKeys : it.otherKeys,
      ]),
    );
  });

  return (
    <div style={{ display: "flex", "flex-direction": "column", gap: "14px", "max-width": "720px" }}>
      <div style={{ display: "flex", "align-items": "center", "justify-content": "space-between", gap: "8px", "flex-wrap": "wrap" }}>
        <h3 style={{ margin: 0, "font-size": "14px" }}>{t("settings.keys.title")}</h3>
        <div style={{ display: "flex", gap: "6px", "align-items": "center" }}>
          <button
            data-testid="keys-reset-all-btn"
            onClick={() => setConfirmResetOpen(true)}
            style={btnStyle()}
            title={t("settings.keys.reset_all")}
          >
            <span style={{ display: "flex", "align-items": "center", gap: "4px" }}>
              <RotateCcw size={11} />
              {t("settings.keys.reset_all")}
            </span>
          </button>
          <button data-testid="keys-save-btn" onClick={save} style={btnStyle()}>
            <span style={{ display: "flex", "align-items": "center", gap: "4px" }}>
              {t("settings.keys.save")} {savedAt() > 0 ? <Check size={11} /> : null}
              {saveErr() ? (
                <span style={{ color: "var(--color-danger, #e5484d)" }}>{t("settings.save_failed")}</span>
              ) : null}
            </span>
          </button>
        </div>
      </div>

      <div style={{ color: "var(--color-text-2)", "font-size": "11px", "line-height": "1.5" }}>
        {t("settings.keys.hint")}
      </div>

      {/* 搜索过滤栏 */}
      <div
        style={{
          display: "flex",
          "align-items": "center",
          gap: "8px",
          background: "var(--color-bg)",
          border: "1px solid var(--color-border)",
          "border-radius": "6px",
          padding: "5px 10px",
        }}
      >
        <Search size={13} style={{ color: "var(--color-text-2)", "flex-shrink": 0 }} />
        <input
          type="text"
          data-testid="keys-search-input"
          value={query()}
          onInput={(e) => setQuery(e.currentTarget.value)}
          placeholder={t("settings.keys.search_placeholder")}
          style={{
            flex: 1,
            background: "transparent",
            border: "none",
            outline: "none",
            color: "var(--color-text)",
            "font-size": "12px",
          }}
        />
      </div>

      {/* 可自定义快捷键分组 */}
      <Show when={file()}>
        <For each={groupedEditable()}>
          {(group) => (
            <section
              style={{
                background: "var(--color-bg)",
                border: "1px solid var(--color-border)",
                "border-radius": "6px",
                overflow: "hidden",
              }}
            >
              <div
                style={{
                  padding: "7px 12px",
                  "font-size": "11px",
                  "font-weight": 600,
                  color: "var(--color-text-2)",
                  "border-bottom": "1px solid var(--color-border)",
                  background: "var(--color-surface)",
                }}
              >
                {group.title}
              </div>
              <For each={group.items}>
                {(b) => (
                  <div
                    data-testid={`keys-row-${b.command}`}
                    data-keys={b.keys}
                    style={{
                      display: "grid",
                      "grid-template-columns": "minmax(180px, 230px) 1fr auto auto",
                      gap: "8px",
                      padding: "7px 12px",
                      "border-bottom": "1px solid var(--color-border)",
                      "font-size": "12px",
                      "align-items": "center",
                    }}
                  >
                    <span style={{ color: "var(--color-text)", "font-size": "12px" }}>
                      {t(`kb.command.${b.command}`)}
                    </span>
                    <Show
                      when={recordingCmd() === b.command}
                      fallback={
                        <div>
                          <code style={kbdBadgeStyle()}>{formatChord(b.keys)}</code>
                        </div>
                      }
                    >
                      <input
                        ref={(el) => queueMicrotask(() => el.focus())}
                        data-testid={`keys-capture-${b.command}`}
                        readonly
                        value={t("settings.keys.recording")}
                        onKeyDown={(e) => captureKey(e, b.command)}
                        style={{
                          background: "var(--color-accent)",
                          color: "var(--color-bg)",
                          border: "none",
                          "border-radius": "3px",
                          padding: "3px 6px",
                          "font-size": "12px",
                          outline: "none",
                        }}
                      />
                    </Show>
                    <button
                      data-testid={`keys-record-${b.command}`}
                      onClick={() => startRecord(b.command)}
                      style={btnStyle()}
                      title={t("settings.keys.record")}
                    >
                      {t("settings.keys.record")}
                    </button>
                    <button
                      data-testid={`keys-reset-${b.command}`}
                      onClick={() => void reset(b.command)}
                      style={btnStyle()}
                      title={t("settings.keys.reset")}
                    >
                      <RotateCcw size={11} />
                    </button>
                  </div>
                )}
              </For>
            </section>
          )}
        </For>
      </Show>

      {/* 内置终端 & 鼠标操作(只读总览,让用户清晰发现全部能力) */}
      <Show when={filteredBuiltins().length > 0}>
        <section
          data-testid="keys-builtin-section"
          style={{
            background: "var(--color-bg)",
            border: "1px solid var(--color-border)",
            "border-radius": "6px",
            overflow: "hidden",
          }}
        >
          <div
            style={{
              padding: "7px 12px",
              "font-size": "11px",
              "font-weight": 600,
              color: "var(--color-text-2)",
              "border-bottom": "1px solid var(--color-border)",
              background: "var(--color-surface)",
              display: "flex",
              "justify-content": "space-between",
              "align-items": "center",
            }}
          >
            <span>{t("settings.keys.group.builtin")}</span>
            <span style={{ "font-weight": 400 }}>{t("settings.keys.builtin_note")}</span>
          </div>
          <For each={filteredBuiltins()}>
            {(it) => (
              <div
                data-testid={`keys-builtin-${it.id}`}
                style={{
                  display: "grid",
                  "grid-template-columns": "minmax(180px, 230px) minmax(150px, 200px) 1fr auto",
                  gap: "8px",
                  padding: "8px 12px",
                  "border-bottom": "1px solid var(--color-border)",
                  "font-size": "12px",
                  "align-items": "center",
                }}
              >
                <span style={{ color: "var(--color-text)" }}>{t(it.labelKey)}</span>
                <div>
                  <code style={kbdBadgeStyle()}>
                    {isMacPlatform() ? it.macKeys : it.otherKeys}
                  </code>
                </div>
                <span style={{ color: "var(--color-text-2)", "font-size": "11px", "line-height": "1.4" }}>
                  {t(it.descKey)}
                </span>
                <span
                  style={{
                    "font-size": "10px",
                    color: "var(--color-text-2)",
                    border: "1px solid var(--color-border)",
                    "border-radius": "999px",
                    padding: "1px 7px",
                    "white-space": "nowrap",
                  }}
                >
                  {t("settings.keys.builtin_badge")}
                </span>
              </div>
            )}
          </For>
        </section>
      </Show>

      <Show when={confirmResetOpen()}>
        <ConfirmDialog
          testid="keys-reset-all-dialog"
          message={t("settings.keys.reset_all_confirm")}
          confirmLabel={t("settings.keys.reset_all")}
          danger
          onCancel={() => setConfirmResetOpen(false)}
          onConfirm={() => void doResetAll()}
        />
      </Show>
    </div>
  );
};

function btnStyle() {
  return {
    background: "var(--color-accent-subtle)",
    color: "var(--color-text)",
    border: "1px solid var(--color-border)",
    "border-radius": "4px",
    padding: "3px 10px",
    cursor: "pointer",
    "font-size": "11px",
  };
}

function kbdBadgeStyle() {
  return {
    "font-family": "var(--font-mono)",
    "font-size": "11px",
    background: "var(--color-surface)",
    border: "1px solid var(--color-border)",
    "border-radius": "4px",
    padding: "2px 6px",
    color: "var(--color-text)",
  };
}
