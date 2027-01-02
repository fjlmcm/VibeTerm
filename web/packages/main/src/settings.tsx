// 设置页(modal)
//
// 4 tabs:
//   - 主题(Theme):网格 + 当前激活 + 点击切换
//   - 环境变量(Env):env.toml [env] / [proxy] form,value 默认掩码
//   - 快捷键(Keys):只读列表(加录入)
//   - AI CLI:detect + 状态 + PATH 修复一键复制

import { For, Index, Show, createEffect, createSignal, createMemo, onMount, untrack, type Component, type JSX } from "solid-js";
import {
  ArrowLeft,
  Bell,
  Bot,
  Check,
  Eye,
  EyeOff,
  Globe,
  Info,
  Keyboard,
  Lightbulb,
  Palette,
  PanelTop,
  Plus,
  RefreshCw,
  RotateCcw,
  Shield,
  SlidersHorizontal,
  Sparkles,
  TerminalSquare,
  Trash2,
} from "lucide-solid";
import {
  ipc,
  t,
  Titlebar,
  promptDisplayName,
  promptDisplayContent,
  promptStockName,
  promptStockContent,
  promptCategoryLabel,
  truncateGraphemes,
} from "@vibeterm/ui-core";
import type { Theme, EnvFile, CliStatus, PromptsFile, PromptEntry, PromptKind } from "@vibeterm/ipc-types";
import { ConfirmDialog, PromptDialog } from "./dialogs";
import { StatuslineTab } from "./settings-statusline";
import { NotifyTab } from "./settings-notify";
import { TerminalTab } from "./settings-terminal";
import { KeysTab } from "./settings-keys";
import { TipsTab } from "./settings-tips";
import { AboutTab } from "./settings-about";
import { UpdateTab } from "./settings-update";
import { LanguageTab } from "./settings-language";

const strArrayEq = (a: string[], b: string[]) =>
  a.length === b.length && a.every((v, i) => v === b[i]);

export type SettingsTabId = "language" | "theme" | "terminal" | "env" | "keys" | "tips" | "prompts" | "cli" | "privacy" | "statusline" | "notify" | "update" | "about";

export interface SettingsProps {
  onClose: () => void;
  activeThemeId: string;
  /** 当前激活的 terminal id, 给状态栏标签 PREVIEW 用 */
  activeTerminalId?: number | null;
  /** 初始打开的 tab(菜单"检查更新"→ "update")。默认 theme。 */
  initialTab?: SettingsTabId;
}

export const Settings: Component<SettingsProps> = (props) => {
  const [tab, setTab] = createSignal<SettingsTabId>(untrack(() => props.initialTab) ?? "theme");
  createEffect(() => {
    if (props.initialTab) setTab(props.initialTab);
  });
  return (
    <div
      role="dialog"
      aria-modal="true"
      data-testid="settings-panel"
      style={{
        position: "fixed",
        inset: 0,
        background: "var(--color-surface)",
        "z-index": 2000,
        display: "grid",
        "grid-template-rows": "auto 1fr",
        "min-height": 0,
      }}
    >
      {/* 顶部标题栏 — 返回按钮在右侧(去框安静按钮), 标题居中 */}
      <Titlebar
        center={
          <span style={{ "font-weight": 600, color: "var(--color-text)", "font-size": "12px" }}>
            {t("settings.title")}
          </span>
        }
        right={
          <button
            type="button"
            class="vt-ghost-btn"
            data-testid="settings-back"
            onClick={() => props.onClose()}
            title={t("settings.back")}
          >
            <span>{t("settings.back")}</span>
            <ArrowLeft size={13} strokeWidth={1.65} style={{ transform: "rotate(180deg)" }} />
          </button>
        }
      />

      <div
        style={{
          display: "grid",
          "grid-template-columns": "216px 1fr",
          overflow: "hidden",
          "min-height": 0,
        }}
      >
        {/* Sidebar — 按心智模型拆为 4 个安静分组 + 统一 15px/1.65 线宽单色图标 + 圆角柔和激活行 */}
        <div
          style={{
            background: "var(--color-bg)",
            "border-right": "1px solid var(--color-border)",
            padding: "10px 0 16px 0",
            "overflow-y": "auto",
          }}
        >
          <SidebarGroup label={t("settings.group.workspace")} first />
          <SidebarItem icon={<TerminalSquare size={15} strokeWidth={1.65} />} label={t("settings.tab.terminal")} tab="terminal" current={tab()} onSelect={setTab} testid="settings-tab-terminal" />
          <SidebarItem icon={<Palette size={15} strokeWidth={1.65} />} label={t("settings.tab.theme")} tab="theme" current={tab()} onSelect={setTab} testid="settings-tab-theme" />
          <SidebarItem icon={<PanelTop size={15} strokeWidth={1.65} />} label={t("settings.tab.statusline")} tab="statusline" current={tab()} onSelect={setTab} testid="settings-tab-statusline" />
          <SidebarItem icon={<Globe size={15} strokeWidth={1.65} />} label={t("settings.tab.language")} tab="language" current={tab()} onSelect={setTab} testid="settings-tab-language" />

          <SidebarGroup label={t("settings.group.workflow")} />
          <SidebarItem icon={<Keyboard size={15} strokeWidth={1.65} />} label={t("settings.tab.keys")} tab="keys" current={tab()} onSelect={setTab} testid="settings-tab-keys" />
          <SidebarItem icon={<Sparkles size={15} strokeWidth={1.65} />} label={t("settings.tab.prompts")} tab="prompts" current={tab()} onSelect={setTab} testid="settings-tab-prompts" />
          <SidebarItem icon={<Bot size={15} strokeWidth={1.65} />} label={t("settings.tab.cli")} tab="cli" current={tab()} onSelect={setTab} testid="settings-tab-cli" />
          <SidebarItem icon={<SlidersHorizontal size={15} strokeWidth={1.65} />} label={t("settings.tab.env")} tab="env" current={tab()} onSelect={setTab} testid="settings-tab-env" />

          <SidebarGroup label={t("settings.group.alerts")} />
          <SidebarItem icon={<Bell size={15} strokeWidth={1.65} />} label={t("settings.tab.notify")} tab="notify" current={tab()} onSelect={setTab} testid="settings-tab-notify" />

          <SidebarGroup label={t("settings.group.system")} />
          <SidebarItem icon={<Lightbulb size={15} strokeWidth={1.65} />} label={t("settings.tab.tips")} tab="tips" current={tab()} onSelect={setTab} testid="settings-tab-tips" />
          <SidebarItem icon={<Shield size={15} strokeWidth={1.65} />} label={t("settings.tab.privacy")} tab="privacy" current={tab()} onSelect={setTab} testid="settings-tab-privacy" />
          <SidebarItem icon={<RefreshCw size={15} strokeWidth={1.65} />} label={t("settings.tab.update")} tab="update" current={tab()} onSelect={setTab} testid="settings-tab-update" />
          <SidebarItem icon={<Info size={15} strokeWidth={1.65} />} label={t("settings.tab.about")} tab="about" current={tab()} onSelect={setTab} testid="settings-tab-about" />
          {/* hidden marker for E2E to detect active tab */}
          <div data-testid="settings-active-tab" data-tab={tab()} style={{ display: "none" }} />
        </div>

        {/* Content */}
        <div style={{ "overflow-y": "auto", padding: "24px", "min-height": 0 }}>
          <Show when={tab() === "language"}>
            <LanguageTab />
          </Show>
          <Show when={tab() === "theme"}>
            <ThemeTab activeThemeId={props.activeThemeId} />
          </Show>
          <Show when={tab() === "terminal"}>
            <TerminalTab />
          </Show>
          <Show when={tab() === "env"}>
            <EnvTab />
          </Show>
          <Show when={tab() === "keys"}>
            <KeysTab />
          </Show>
          <Show when={tab() === "tips"}>
            <TipsTab onNavigateTab={(next) => setTab(next)} />
          </Show>
          <Show when={tab() === "prompts"}>
            <PromptsTab />
          </Show>
          <Show when={tab() === "statusline"}>
            <StatuslineTab activeTerminalId={props.activeTerminalId ?? null} />
          </Show>
          <Show when={tab() === "notify"}>
            <NotifyTab />
          </Show>
          <Show when={tab() === "cli"}>
            <CliTab />
          </Show>
          <Show when={tab() === "privacy"}>
            <PrivacyTab />
          </Show>
          <Show when={tab() === "update"}>
            <UpdateTab />
          </Show>
          <Show when={tab() === "about"}>
            <AboutTab />
          </Show>
        </div>
      </div>
    </div>
  );
};

const SidebarGroup: Component<{ label: string; first?: boolean }> = (p) => (
  <div
    style={{
      padding: p.first ? "4px 18px 4px 18px" : "14px 18px 4px 18px",
      "font-size": "11.5px",
      "font-weight": 500,
      color: "var(--color-text-2)",
      opacity: 0.85,
      "user-select": "none",
    }}
  >
    {p.label}
  </div>
);

const SidebarItem: Component<{
  icon: JSX.Element;
  label: string;
  tab: SettingsTabId;
  current: SettingsTabId;
  onSelect: (t: SettingsTabId) => void;
  testid?: string;
}> = (p) => (
  <div
    class="vt-nav-item"
    data-testid={p.testid}
    data-active={p.current === p.tab ? "true" : undefined}
    onClick={() => p.onSelect(p.tab)}
  >
    <span
      style={{
        display: "inline-flex",
        "align-items": "center",
        color: p.current === p.tab ? "var(--color-text)" : "var(--color-text-2)",
        "flex-shrink": 0,
      }}
    >
      {p.icon}
    </span>
    <span style={{ overflow: "hidden", "text-overflow": "ellipsis", "white-space": "nowrap" }}>
      {p.label}
    </span>
  </div>
);

// ---- Theme tab ----
const ThemeTab: Component<{ activeThemeId: string }> = (p) => {
  const [themes, setThemes] = createSignal<Theme[]>([]);
  onMount(async () => {
    setThemes(await ipc.listThemes().catch(() => []));
  });
  return (
    <div>
      <h3 style={{ margin: "0 0 12px 0", "font-size": "14px" }}>{t("settings.tab.theme")}</h3>
      <div
        style={{
          display: "grid",
          "grid-template-columns": "repeat(auto-fill, minmax(220px, 1fr))",
          gap: "8px",
        }}
      >
        <For each={themes()}>
          {(th) => (
            <div
              data-testid={`theme-card-${th.id}`}
              data-theme-id={th.id}
              data-active={p.activeThemeId === th.id ? "true" : "false"}
              onClick={() => ipc.setActiveTheme(th.id).catch(console.error)}
              style={{
                background: th.shell.surface,
                color: th.shell.text_primary,
                border:
                  p.activeThemeId === th.id
                    ? "2px solid var(--color-accent)"
                    : "1px solid " + th.shell.border,
                "border-radius": "6px",
                padding: "8px",
                cursor: "pointer",
                "font-size": "11px",
              }}
            >
              <div
                style={{
                  display: "flex",
                  "align-items": "center",
                  "justify-content": "space-between",
                  background: th.shell.accent_subtle,
                  "border-radius": "4px",
                  padding: "4px 6px",
                }}
              >
                <span style={{ "font-size": "12px", "font-weight": 600, color: th.shell.text_primary }}>
                  {th.name}
                </span>
                <span style={{ display: "inline-flex", "align-items": "center", gap: "4px" }}>
                  <span
                    style={{
                      width: "6px",
                      height: "6px",
                      "border-radius": "50%",
                      background: th.shell.status_running,
                    }}
                  />
                  <span
                    style={{
                      width: "6px",
                      height: "6px",
                      "border-radius": "50%",
                      background: th.shell.status_waiting,
                    }}
                  />
                </span>
              </div>
              <div style={{ color: th.shell.text_secondary, "margin-top": "5px", padding: "0 2px" }}>
                {th.appearance} · {th.id}
              </div>
              <div style={{ display: "flex", gap: "3px", "margin-top": "6px", padding: "0 2px" }}>
                <For
                  each={[
                    th.terminal.red,
                    th.terminal.green,
                    th.terminal.yellow,
                    th.terminal.blue,
                    th.terminal.magenta,
                    th.terminal.cyan,
                  ]}
                >
                  {(c) => (
                    <span
                      style={{
                        display: "inline-block",
                        width: "16px",
                        height: "16px",
                        background: c,
                        "border-radius": "3px",
                      }}
                    />
                  )}
                </For>
              </div>
              <div
                style={{
                  background: th.terminal.background,
                  color: th.terminal.foreground,
                  border: "1px solid " + th.shell.border,
                  "border-radius": "4px",
                  padding: "5px 7px",
                  "margin-top": "8px",
                  "font-family": "var(--font-mono)",
                  display: "flex",
                  "justify-content": "space-between",
                  "align-items": "center",
                }}
              >
                <span>$ echo {th.id}</span>
                <span style={{ color: th.terminal.bright_black, "font-size": "10px" }}># dim</span>
              </div>
            </div>
          )}
        </For>
      </div>
    </div>
  );
};

// ---- Env tab ----
const EnvTab: Component = () => {
  const [file, setFile] = createSignal<EnvFile | null>(null);
  const [revealed, setRevealed] = createSignal<Set<string>>(new Set());
  const [savedAt, setSavedAt] = createSignal(0);
  const [saveErr, setSaveErr] = createSignal(false);
  const [addPromptOpen, setAddPromptOpen] = createSignal(false);

  const envKeys = createMemo<string[]>(
    () => Object.keys(file()?.env ?? {}),
    [],
    { equals: strArrayEq },
  );

  const reload = async () => {
    setFile(await ipc.getEnvFile().catch(() => null));
  };
  onMount(reload);

  const toggleReveal = (k: string) => {
    const s = new Set(revealed());
    if (s.has(k)) s.delete(k);
    else s.add(k);
    setRevealed(s);
  };

  const updateEnv = (k: string, v: string) => {
    const f = file();
    if (!f) return;
    const env = { ...f.env, [k]: v };
    setFile({ ...f, env });
  };

  const deleteEnv = (k: string) => {
    const f = file();
    if (!f) return;
    const env = { ...f.env };
    delete env[k];
    setFile({ ...f, env });
  };

  const commitAddEnv = (k: string) => {
    setAddPromptOpen(false);
    const key = k.trim();
    if (!key) return;
    const f = file();
    if (!f) return;
    setFile({ ...f, env: { ...f.env, [key]: f.env[key] ?? "" } });
  };

  const updateProxy = (patch: Partial<NonNullable<EnvFile["proxy"]>>) => {
    const f = file();
    if (!f) return;
    const proxy = {
      enabled: false,
      http: null,
      https: null,
      no_proxy: null,
      ...(f.proxy ?? {}),
      ...patch,
    };
    setFile({ ...f, proxy });
  };

  const save = async () => {
    const f = file();
    if (!f) return;
    try {
      await ipc.saveEnvFile(f);
      setSaveErr(false);
      setSavedAt(Date.now());
      setTimeout(() => setSavedAt(0), 3000);
    } catch (e) {
      console.error("[settings] save env failed", e);
      setSaveErr(true);
    }
  };

  return (
    <div>
      <div style={{ display: "flex", "align-items": "center", "justify-content": "space-between", "margin-bottom": "12px" }}>
        <h3 style={{ margin: 0, "font-size": "14px" }}>{t("settings.tab.env")}</h3>
        <button data-testid="env-save-btn" onClick={save} style={btnStyle()}>
          <span style={{ display: "flex", "align-items": "center", gap: "4px" }}>
            {t("settings.env.save")} {savedAt() > 0 ? <Check size={11} /> : null}
            {saveErr() ? <span style={{ color: "var(--color-danger, #e5484d)" }}>{t("settings.save_failed")}</span> : null}
          </span>
        </button>
      </div>
      <Show when={file()}>
        {(f) => (
          <>
            <div style={{ "margin-bottom": "16px", color: "var(--color-text-2)", "font-size": "11px" }}>
              {t("settings.env.note")}
            </div>

            {/* [env] */}
            <div style={sectionStyle()}>
              <div style={sectionHeaderStyle()}>
                <span>{t("settings.env.section_env")}</span>
                <button data-testid="env-add-btn" onClick={() => setAddPromptOpen(true)} style={btnStyle()}>{t("settings.env.add")}</button>
              </div>
              <For each={envKeys()}>
                {(k) => {
                  const isRevealed = createMemo(() => revealed().has(k));
                  return (
                    <div data-testid={`env-row-${k}`} style={rowStyle()}>
                      <span style={{ "font-family": "var(--font-mono)", "min-width": "180px", "font-size": "12px" }}>{k}</span>
                      <input
                        data-testid={`env-input-${k}`}
                        type={isRevealed() ? "text" : "password"}
                        value={file()?.env[k] ?? ""}
                        onInput={(e) => updateEnv(k, e.currentTarget.value)}
                        style={inputStyle()}
                      />
                      <button data-testid={`env-reveal-${k}`} onClick={() => toggleReveal(k)} style={btnStyle()} title={isRevealed() ? t("settings.env.hide") : t("settings.env.reveal")}>
                        {isRevealed() ? <EyeOff size={12} /> : <Eye size={12} />}
                      </button>
                      <button data-testid={`env-delete-${k}`} onClick={() => deleteEnv(k)} style={btnStyle()} title={t("settings.env.delete")}>
                        <Trash2 size={12} />
                      </button>
                    </div>
                  );
                }}
              </For>
              <Show when={envKeys().length === 0}>
                <div style={{ "font-size": "12px", color: "var(--color-text-2)", padding: "8px" }}>
                  {t("settings.env.empty")}
                </div>
              </Show>
            </div>

            {/* [proxy] */}
            <div style={sectionStyle()}>
              <div style={sectionHeaderStyle()}>{t("settings.env.section_proxy")}</div>
              <label style={{ display: "flex", "align-items": "center", gap: "8px", padding: "4px 0" }}>
                <input
                  data-testid="env-proxy-enabled"
                  type="checkbox"
                  checked={f().proxy?.enabled ?? false}
                  onChange={(e) => updateProxy({ enabled: e.currentTarget.checked })}
                />
                <span>{t("settings.env.enable")}</span>
              </label>
              <ProxyRow label="http" value={f().proxy?.http} onChange={(v) => updateProxy({ http: v || null })} />
              <ProxyRow label="https" value={f().proxy?.https} onChange={(v) => updateProxy({ https: v || null })} />
              <ProxyRow label="no_proxy" value={f().proxy?.no_proxy} onChange={(v) => updateProxy({ no_proxy: v || null })} />
            </div>
          </>
        )}
      </Show>
      <Show when={addPromptOpen()}>
        <PromptDialog
          testid="env-add-dialog"
          message={t("settings.env.add_prompt")}
          placeholder="ANTHROPIC_API_KEY"
          submitLabel={t("prompts.add")}
          onCancel={() => setAddPromptOpen(false)}
          onSubmit={commitAddEnv}
        />
      </Show>
    </div>
  );
};

const ProxyRow: Component<{ label: string; value: string | null | undefined; onChange: (v: string) => void }> = (p) => (
  <div style={rowStyle()}>
    <span style={{ "min-width": "80px", "font-size": "12px", "font-family": "var(--font-mono)" }}>{p.label}</span>
    <input
      data-testid={`env-proxy-${p.label}`}
      value={p.value ?? ""}
      onInput={(e) => p.onChange(e.currentTarget.value)}
      style={inputStyle()}
      placeholder="http://127.0.0.1:7890"
    />
  </div>
);

// ---- Prompts tab ----
// 区分 agent 类 (LLM 提问) / terminal 类 (shell 命令片段). 新增/编辑/删除.
interface PromptDraft {
  origId: string;
  id: string;
  name: string;
  content: string;
}

const PromptsTab: Component = () => {
  const [file, setFile] = createSignal<PromptsFile | null>(null);
  const [activeKind, setActiveKind] = createSignal<PromptKind>("agent");
  const [draft, setDraft] = createSignal<PromptDraft | null>(null);
  const [dupIdErr, setDupIdErr] = createSignal<string | null>(null);
  const [savedAt, setSavedAt] = createSignal(0);
  const [saveErr, setSaveErr] = createSignal(false);
  const [pendingDelete, setPendingDelete] = createSignal<PromptEntry | null>(null);
  const [confirmResetOpen, setConfirmResetOpen] = createSignal(false);

  onMount(async () => {
    setFile(await ipc.getPrompts().catch(() => ({ schema_version: 1, prompts: [] })));
  });

  const promptsOfKind = createMemo(() => {
    const kind = activeKind();
    return (file()?.prompts ?? []).filter((p) => (p.kind ?? "agent") === kind);
  });

  const startEdit = (p: PromptEntry) => {
    setDupIdErr(null);
    setDraft({
      origId: p.id,
      id: p.id,
      name: promptDisplayName(p),
      content: promptDisplayContent(p),
    });
  };

  const findDuplicateId = (f: PromptsFile, d: PromptDraft): string | null => {
    const nextId = d.id.trim() || d.origId;
    if (nextId !== d.origId && f.prompts.some((p) => p.id === nextId)) return nextId;
    return null;
  };

  const applyDraftToFile = (f: PromptsFile, d: PromptDraft): PromptsFile | null => {
    const dup = findDuplicateId(f, d);
    if (dup) {
      setDupIdErr(dup);
      return null;
    }
    setDupIdErr(null);
    const nextId = d.id.trim() || d.origId;
    const stockLocalName = promptStockName(nextId);
    const stockLocalContent = promptStockContent(nextId);
    return {
      ...f,
      prompts: f.prompts.map((p) => {
        if (p.id !== d.origId) return p;
        const nextName =
          p.name === p.id && stockLocalName !== undefined && d.name === stockLocalName
            ? nextId
            : d.name;
        const nextContent =
          stockLocalContent !== undefined && d.content === stockLocalContent && p.id === nextId
            ? p.content
            : d.content;
        return { ...p, id: nextId, name: nextName, content: nextContent };
      }),
    };
  };

  const commitDraft = () => {
    const d = draft();
    const f = file();
    if (d && f) {
      const next = applyDraftToFile(f, d);
      if (!next) return;
      setFile(next);
    }
    setDraft(null);
  };

  const cancelDraft = () => {
    setDupIdErr(null);
    setDraft(null);
  };

  const patchDraft = (patch: Partial<Pick<PromptDraft, "id" | "name" | "content">>) => {
    if ("id" in patch) setDupIdErr(null);
    setDraft((cur) => (cur ? { ...cur, ...patch } : cur));
  };

  const addPrompt = () => {
    const base = file();
    if (!base) return;
    const curDraft = draft();
    let f: PromptsFile = base;
    if (curDraft) {
      const applied = applyDraftToFile(base, curDraft);
      if (!applied) return;
      f = applied;
    }
    // 生成唯一 id
    let i = 1;
    while (f.prompts.find((p) => p.id === `new-${i}`)) i++;
    const id = `new-${i}`;
    const next: PromptEntry = {
      id,
      name: id,
      content: "{{cursor}}",
      kind: activeKind(),
      shortcut: null,
    };
    setFile({ ...f, prompts: [...f.prompts, next] });
    setDraft({ origId: id, id, name: id, content: next.content });
  };

  const confirmDeletePrompt = () => {
    const target = pendingDelete();
    setPendingDelete(null);
    if (!target) return;
    const f = file();
    if (!f) return;
    if (draft()?.origId === target.id) {
      setDupIdErr(null);
      setDraft(null);
    }
    setFile({ ...f, prompts: f.prompts.filter((x) => x.id !== target.id) });
  };

  const save = async () => {
    const base = file();
    if (!base) return;
    const curDraft = draft();
    let f: PromptsFile = base;
    if (curDraft) {
      const applied = applyDraftToFile(base, curDraft);
      if (!applied) return;
      f = applied;
      setFile(f);
      setDraft(null);
    }
    try {
      await ipc.savePrompts(f);
      setSaveErr(false);
      setSavedAt(Date.now());
      setTimeout(() => setSavedAt(0), 3000);
    } catch (e) {
      console.error("[settings] save prompts failed", e);
      setSaveErr(true);
    }
  };

  const doResetAll = async () => {
    setConfirmResetOpen(false);
    try {
      const fresh = await ipc.resetPrompts();
      setFile(fresh);
      setSavedAt(Date.now());
      setDraft(null);
    } catch (e) {
      console.error("[settings] reset prompts failed", e);
    }
  };

  return (
    <div>
      <div style={{ display: "flex", "align-items": "center", "justify-content": "space-between", "margin-bottom": "12px" }}>
        <h3 style={{ margin: 0, "font-size": "14px" }}>{t("prompts.title")}</h3>
        <div style={{ display: "flex", gap: "6px" }}>
          <button data-testid="prompts-reset-all-btn" onClick={() => setConfirmResetOpen(true)} style={btnStyle()} title={t("prompts.reset_all")}>
            <span style={{ display: "flex", "align-items": "center", gap: "4px" }}>
              <RotateCcw size={11} />
              {t("prompts.reset_all")}
            </span>
          </button>
          <button data-testid="prompts-save-btn" onClick={save} style={btnStyle()}>
            <span style={{ display: "flex", "align-items": "center", gap: "4px" }}>
              {t("prompts.save")}
              {savedAt() > 0 ? <Check size={11} /> : null}
              {saveErr() ? <span style={{ color: "var(--color-danger, #e5484d)" }}>{t("settings.save_failed")}</span> : null}
            </span>
          </button>
        </div>
      </div>

      {/* kind 切换 */}
      <div style={{ display: "flex", gap: "4px", "margin-bottom": "6px" }}>
        <KindToggle kind="agent" active={activeKind()} onSelect={setActiveKind} />
        <KindToggle kind="terminal" active={activeKind()} onSelect={setActiveKind} />
      </div>
      <div style={{ color: "var(--color-text-2)", "font-size": "11px", "margin-bottom": "12px" }}>
        {activeKind() === "agent" ? t("prompts.kind.agent_hint") : t("prompts.kind.terminal_hint")}
      </div>

      <Show when={file()}>
        <Index each={promptsOfKind()}>
          {(p) => (
            <PromptRow
              prompt={p()}
              draft={draft()?.origId === p().id ? draft()! : null}
              dupIdErr={draft()?.origId === p().id ? dupIdErr() : null}
              onEdit={() => startEdit(p())}
              onPatchDraft={patchDraft}
              onDelete={() => setPendingDelete(p())}
              onCommitEdit={commitDraft}
              onCancelEdit={cancelDraft}
            />
          )}
        </Index>

        <button
          data-testid="prompts-add-btn"
          onClick={addPrompt}
          style={{
            ...btnStyle(),
            "margin-top": "8px",
            display: "flex",
            "align-items": "center",
            gap: "4px",
          }}
        >
          <Plus size={11} />
          {t("prompts.add")}
        </button>
      </Show>

      <Show when={pendingDelete()}>
        {(target) => (
          <ConfirmDialog
            testid="prompts-delete-dialog"
            message={t("prompts.confirm_delete", { name: promptDisplayName(target()) })}
            confirmLabel={t("prompts.delete")}
            danger
            onCancel={() => setPendingDelete(null)}
            onConfirm={confirmDeletePrompt}
          />
        )}
      </Show>

      <Show when={confirmResetOpen()}>
        <ConfirmDialog
          testid="prompts-reset-all-dialog"
          message={t("prompts.reset_all_confirm")}
          confirmLabel={t("prompts.reset_all")}
          danger
          onCancel={() => setConfirmResetOpen(false)}
          onConfirm={() => void doResetAll()}
        />
      </Show>
    </div>
  );
};

const KindToggle: Component<{ kind: PromptKind; active: PromptKind; onSelect: (k: PromptKind) => void }> = (p) => {
  const isActive = () => p.active === p.kind;
  const label = () => p.kind === "agent" ? t("prompts.kind.agent") : t("prompts.kind.terminal");
  return (
    <button
      data-testid={`prompts-kind-${p.kind}`}
      onClick={() => p.onSelect(p.kind)}
      style={{
        background: isActive() ? "var(--color-accent)" : "transparent",
        color: isActive() ? "var(--color-bg)" : "var(--color-text-2)",
        border: "1px solid var(--color-border)",
        "border-radius": "4px",
        padding: "4px 10px",
        cursor: "pointer",
        "font-size": "12px",
      }}
    >
      <span style={{ display: "inline-flex", "align-items": "center", "margin-right": "5px", "vertical-align": "-1px" }}>
        {p.kind === "agent" ? <Sparkles size={12} /> : <TerminalSquare size={12} />}
      </span>
      {label()}
    </button>
  );
};

const PromptRow: Component<{
  prompt: PromptEntry;
  draft: PromptDraft | null;
  dupIdErr: string | null;
  onEdit: () => void;
  onPatchDraft: (patch: Partial<Pick<PromptDraft, "id" | "name" | "content">>) => void;
  onDelete: () => void;
  onCommitEdit: () => void;
  onCancelEdit: () => void;
}> = (p) => {
  return (
    <div
      data-testid={`prompt-row-${p.prompt.id}`}
      style={{
        "border": "1px solid var(--color-border)",
        "border-radius": "4px",
        padding: "8px 10px",
        "margin-bottom": "6px",
        background: "var(--color-bg)",
      }}
    >
      <Show
        when={p.draft}
        fallback={
          <div style={{ display: "flex", "align-items": "center", "justify-content": "space-between", gap: "8px" }}>
            <div style={{ flex: 1, overflow: "hidden" }}>
              <div style={{ display: "flex", "align-items": "center", gap: "6px" }}>
                <span style={{ "font-weight": 600, "font-size": "12px", color: "var(--color-text)" }}>{promptDisplayName(p.prompt)}</span>
                <Show when={promptCategoryLabel(p.prompt)}>
                  <span style={{ "font-size": "10px", color: "var(--color-text-2)", background: "color-mix(in srgb, var(--color-text) 7%, transparent)", padding: "1px 6px", "border-radius": "4px" }}>
                    {promptCategoryLabel(p.prompt)}
                  </span>
                </Show>
              </div>
              <div style={{ "font-family": "var(--font-mono)", "font-size": "10px", color: "var(--color-text-2)", "white-space": "nowrap", overflow: "hidden", "text-overflow": "ellipsis", "margin-top": "3px" }}>
                {truncateGraphemes(promptDisplayContent(p.prompt).replace(/\n/g, " ↵ "), 100)}
              </div>
            </div>
            <button onClick={() => p.onEdit()} style={btnStyle()} title={t("prompts.edit")}>
              {t("prompts.edit")}
            </button>
            <button onClick={() => p.onDelete()} style={btnStyle()} title={t("prompts.delete")}>
              <Trash2 size={11} />
            </button>
          </div>
        }
      >
        {(d) => (
          <div
            onKeyDown={(e) => {
              if (e.isComposing || e.keyCode === 229) return;
              if (e.key === "Escape") {
                e.preventDefault();
                e.stopPropagation();
                p.onCancelEdit();
              }
            }}
          >
            <div style={{ display: "grid", "grid-template-columns": "80px 1fr", gap: "6px", "align-items": "center" }}>
              <label style={{ "font-size": "11px", color: "var(--color-text-2)" }}>{t("prompts.id")}</label>
              <input
                value={d().id}
                onInput={(e) => p.onPatchDraft({ id: e.currentTarget.value })}
                onKeyDown={(e) => {
                  if (e.isComposing || e.keyCode === 229) return;
                  if (e.key === "Enter") {
                    e.preventDefault();
                    p.onCommitEdit();
                  }
                }}
                style={{
                  ...inputStyle(),
                  "border-color": p.dupIdErr ? "var(--color-danger, #e5484d)" : "var(--color-border)",
                }}
              />
              <Show when={p.dupIdErr}>
                <div />
                <div
                  data-testid="prompt-dup-id-error"
                  style={{ "font-size": "11px", color: "var(--color-danger, #e5484d)" }}
                >
                  {t("statusbar.profile_exists", { key: p.dupIdErr! })}
                </div>
              </Show>
              <label style={{ "font-size": "11px", color: "var(--color-text-2)" }}>{t("prompts.name")}</label>
              <input
                value={d().name}
                onInput={(e) => p.onPatchDraft({ name: e.currentTarget.value })}
                onKeyDown={(e) => {
                  if (e.isComposing || e.keyCode === 229) return;
                  if (e.key === "Enter") {
                    e.preventDefault();
                    p.onCommitEdit();
                  }
                }}
                style={inputStyle()}
              />
              <label style={{ "font-size": "11px", color: "var(--color-text-2)", "align-self": "flex-start", "padding-top": "4px" }}>{t("prompts.content")}</label>
              <textarea
                value={d().content}
                onInput={(e) => p.onPatchDraft({ content: e.currentTarget.value })}
                rows={4}
                style={{ ...inputStyle(), "font-family": "var(--font-mono)", resize: "vertical" }}
              />
              <div />
              <div style={{ "font-size": "10px", color: "var(--color-text-2)" }}>{t("prompts.cursor_hint")}</div>
            </div>
            <div style={{ display: "flex", "justify-content": "flex-end", gap: "4px", "margin-top": "6px" }}>
              <button onClick={() => p.onCancelEdit()} style={btnStyle()}>
                {t("dialog.cancel")}
              </button>
              <button onClick={() => p.onCommitEdit()} style={btnStyle()}>
                {t("prompts.save")}
              </button>
            </div>
          </div>
        )}
      </Show>
    </div>
  );
};

// ---- CLI tab ----
const CliTab: Component = () => {
  const [clis, setClis] = createSignal<CliStatus[]>([]);
  const reload = async () => {
    setClis(await ipc.detectAiClis().catch(() => []));
  };
  onMount(reload);

  return (
    <div>
      <div style={{ display: "flex", "align-items": "center", "justify-content": "space-between" }}>
        <h3 style={{ margin: 0, "font-size": "14px" }}>{t("settings.cli.title")}</h3>
        <button data-testid="cli-rescan-btn" onClick={reload} style={{ ...btnStyle(), display: "flex", "align-items": "center", gap: "4px" }}>
          <RefreshCw size={11} /> Rescan
        </button>
      </div>

      <table style={{ width: "100%", "border-collapse": "collapse", "margin-top": "12px", "font-size": "12px" }}>
        <thead>
          <tr style={{ "border-bottom": "1px solid var(--color-border)" }}>
            <th style={thStyle()}>CLI</th>
            <th style={thStyle()}>{t("settings.cli.col_status")}</th>
            <th style={thStyle()}>{t("settings.cli.col_path")}</th>
          </tr>
        </thead>
        <tbody>
          <For each={clis()}>
            {(c) => (
              <tr
                data-testid={`cli-row-${c.name}`}
                data-installed={c.installed ? "true" : "false"}
                style={{ "border-bottom": "1px solid var(--color-border)" }}
              >
                <td style={tdStyle()}><code>{c.name}</code></td>
                <td style={tdStyle()}>
                  {c.installed ? (
                    <span
                      style={{
                        color: "var(--vt-ok-fg, var(--color-status-running))",
                        background: "var(--vt-ok-bg, rgba(16,185,129,0.14))",
                        padding: "2px 7px",
                        "border-radius": "var(--r-xs, 4px)",
                        "font-size": "11px",
                        "font-weight": 500,
                        display: "inline-flex",
                        "align-items": "center",
                        gap: "4px",
                      }}
                    >
                      <Check size={11} /> {t("settings.cli.installed")}
                    </span>
                  ) : (
                    <span
                      style={{
                        color: "var(--color-text-2)",
                        background: "var(--vt-chip-bg, rgba(255,255,255,0.06))",
                        padding: "2px 7px",
                        "border-radius": "var(--r-xs, 4px)",
                        "font-size": "11px",
                      }}
                    >
                      {t("settings.cli.uninstalled")}
                    </span>
                  )}
                </td>
                <td style={{ ...tdStyle(), "font-family": "var(--font-mono)", "font-size": "11px", color: "var(--color-text-2)" }}>
                  {c.path ?? "—"}
                </td>
              </tr>
            )}
          </For>
        </tbody>
      </table>
    </div>
  );
};

// ---- 隐私 / 临时图 ----
const PrivacyTab: Component = () => {
  const [dir, setDir] = createSignal<string>("");
  const [draftDir, setDraftDir] = createSignal<string>("");
  const [maxCount, setMaxCount] = createSignal<string>("");
  const [maxMb, setMaxMb] = createSignal<string>("");
  const [saving, setSaving] = createSignal(false);
  const [cleared, setCleared] = createSignal<number | null>(null);
  const [resolved, setResolved] = createSignal<string>("");
  const [confirmClearOpen, setConfirmClearOpen] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);

  const refresh = async () => {
    try {
      const f = await ipc.getEnvFile();
      const sec = f.clipboard_images;
      setDraftDir(sec?.dir ?? "");
      setMaxCount(sec?.max_count != null ? String(sec.max_count) : "");
      setMaxMb(sec?.max_mb != null ? String(sec.max_mb) : "");
      setDir(sec?.dir ?? "");
    } catch (e) {
      console.error("load env failed", e);
      setError(ipc.formatIpcError(e));
    }
    try {
      setResolved(await ipc.getClipboardImagesDir());
    } catch (e) {
      console.error("getClipboardImagesDir failed", e);
      setError(ipc.formatIpcError(e));
    }
  };

  onMount(refresh);

  const save = async () => {
    setSaving(true);
    setCleared(null);
    setError(null);
    try {
      const f = await ipc.getEnvFile();
      const trimmed = draftDir().trim();
      const cnt = maxCount().trim();
      const mb = maxMb().trim();
      const section =
        trimmed || cnt || mb
          ? {
              dir: trimmed || null,
              max_count: cnt ? Math.max(1, parseInt(cnt, 10) || 0) : null,
              max_mb: mb ? Math.max(1, parseInt(mb, 10) || 0) : null,
            }
          : null;
      await ipc.saveEnvFile({ ...f, clipboard_images: section });
      await refresh();
    } catch (e) {
      console.error("saveEnvFile failed", e);
      setError(`${t("settings.save_failed")}: ${ipc.formatIpcError(e)}`);
    } finally {
      setSaving(false);
    }
  };

  const reset = async () => {
    setDraftDir("");
    setMaxCount("");
    setMaxMb("");
    await save();
  };

  return (
    <div data-testid="settings-privacy" style={{ display: "flex", "flex-direction": "column", gap: "16px" }}>
      <div style={sectionStyle()}>
        <div style={sectionHeaderStyle()}>{t("privacy.clipboard_images.title")}</div>
        <p style={{ "font-size": "12px", color: "var(--color-text-2)", margin: "0 0 12px 0", "line-height": "1.5" }}>
          {t("settings.privacy.desc")}
        </p>

        <div style={rowStyle()}>
          <label style={{ "min-width": "120px", "font-size": "12px", color: "var(--color-text-2)" }}>{t("settings.privacy.current")}</label>
          <code
            data-testid="privacy-current-dir"
            style={{
              flex: 1,
              "font-family": "var(--font-mono)",
              "font-size": "11px",
              color: "var(--color-text)",
              "word-break": "break-all",
            }}
          >
            {resolved() || t("settings.privacy.unresolved")}
          </code>
          <button
            data-testid="privacy-open-dir"
            style={btnStyle()}
            onClick={() => {
              setError(null);
              void ipc.openClipboardImagesDir().catch((e) => {
                console.error("openClipboardImagesDir failed", e);
                setError(ipc.formatIpcError(e));
              });
            }}
            title={t("settings.privacy.open_hint")}
          >
            {t("settings.privacy.open_dir")}
          </button>
        </div>

        <div style={rowStyle()}>
          <label style={{ "min-width": "120px", "font-size": "12px", color: "var(--color-text-2)" }}>{t("settings.privacy.custom_dir")}</label>
          <input
            data-testid="privacy-dir-input"
            value={draftDir()}
            onInput={(e) => setDraftDir(e.currentTarget.value)}
            placeholder={t("settings.privacy.dir_ph")}
            style={inputStyle()}
          />
        </div>

        <div style={rowStyle()}>
          <label style={{ "min-width": "120px", "font-size": "12px", color: "var(--color-text-2)" }}>{t("settings.privacy.max_count")}</label>
          <input
            data-testid="privacy-max-count"
            value={maxCount()}
            onInput={(e) => setMaxCount(e.currentTarget.value.replace(/[^0-9]/g, ""))}
            placeholder={t("settings.privacy.default_ph")}
            style={{ ...inputStyle(), "max-width": "120px" }}
          />
          <label style={{ "min-width": "80px", "font-size": "12px", color: "var(--color-text-2)" }}>{t("settings.privacy.max_mb")}</label>
          <input
            data-testid="privacy-max-mb"
            value={maxMb()}
            onInput={(e) => setMaxMb(e.currentTarget.value.replace(/[^0-9]/g, ""))}
            placeholder={t("settings.privacy.default_ph")}
            style={{ ...inputStyle(), "max-width": "120px" }}
          />
        </div>

        <div style={{ display: "flex", gap: "8px", "margin-top": "12px" }}>
          <button data-testid="privacy-save" style={btnStyle()} onClick={save} disabled={saving()}>
            {saving() ? t("settings.privacy.saving") : t("settings.privacy.save")}
          </button>
          <button data-testid="privacy-reset" style={btnStyle()} onClick={reset} disabled={saving()}>
            {t("settings.privacy.reset")}
          </button>
          <div style={{ flex: 1 }} />
          <button
            data-testid="privacy-clear"
            style={btnStyle()}
            onClick={() => setConfirmClearOpen(true)}
          >
            <Trash2 size={12} /> {t("settings.privacy.clear_all")}
          </button>
        </div>
        <Show when={confirmClearOpen()}>
          <ConfirmDialog
            testid="privacy-clear-dialog"
            message={t("settings.privacy.clear_confirm")}
            confirmLabel={t("settings.privacy.clear_all")}
            danger
            onCancel={() => setConfirmClearOpen(false)}
            onConfirm={() => {
              setConfirmClearOpen(false);
              setError(null);
              void ipc
                .clearClipboardImages()
                .then((n) => setCleared(n))
                .catch((e) => {
                  console.error("clearClipboardImages failed", e);
                  setError(ipc.formatIpcError(e));
                });
            }}
          />
        </Show>
        <Show when={error()}>
          <div
            data-testid="privacy-error"
            style={{
              "font-size": "11px",
              color: "var(--color-danger, #e5484d)",
              "margin-top": "8px",
              "word-break": "break-word",
            }}
          >
            {error()}
          </div>
        </Show>
        <Show when={cleared() !== null}>
          <div
            data-testid="privacy-cleared-toast"
            style={{ "font-size": "11px", color: "var(--color-text-2)", "margin-top": "8px" }}
          >
            {t("settings.privacy.cleared", { count: cleared() ?? 0 })}
          </div>
        </Show>
        <Show when={dir() && dir() !== resolved()}>
          <div style={{ "font-size": "11px", color: "var(--color-text-2)", "margin-top": "8px" }}>
            {t("settings.privacy.no_migrate")}
          </div>
        </Show>
      </div>
    </div>
  );
};

// ---- 共享样式 ----
function btnStyle() {
  return {
    background: "var(--vt-chip-bg, var(--color-accent-subtle))",
    color: "var(--color-text)",
    border: "1px solid var(--color-border)",
    "border-radius": "var(--r-sm, 6px)",
    padding: "4px 10px",
    cursor: "pointer",
    "font-size": "11.5px",
    "font-weight": 500,
  };
}
function inputStyle() {
  return {
    flex: "1",
    background: "var(--color-bg)",
    color: "var(--color-text)",
    border: "1px solid var(--color-border)",
    "border-radius": "var(--r-sm, 6px)",
    padding: "6px 8px",
    "font-size": "12px",
    "font-family": "var(--font-mono)",
  };
}
function sectionStyle() {
  return {
    background: "var(--color-bg)",
    border: "1px solid var(--color-border)",
    "border-radius": "var(--r-md, 8px)",
    padding: "16px",
    "margin-bottom": "12px",
  };
}
function sectionHeaderStyle() {
  return {
    "font-size": "13px",
    "font-weight": 600,
    "margin-bottom": "8px",
    display: "flex",
    "justify-content": "space-between",
    "align-items": "center",
  };
}
function rowStyle() {
  return {
    display: "flex",
    "align-items": "center",
    gap: "8px",
    padding: "4px 0",
  };
}
function thStyle() {
  return {
    "text-align": "left" as const,
    padding: "8px 10px",
    "font-size": "11.5px",
    "font-weight": 500,
    color: "var(--color-text-2)",
  };
}
function tdStyle() {
  return { padding: "9px 10px" };
}

void t; // i18n 占位 — 加翻译
