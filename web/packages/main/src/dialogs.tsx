// 任务管理模态(隐私 tab 风格统一 / L1 worktree 挂载)
//
// 用 SolidJS 自渲模态替掉 prompt() / confirm():
//   - macOS WKWebView 默认禁用这两个原生对话框 → 按钮无响应
//   - 自渲可以贴主题 / i18n / 嵌入更复杂内容(close 模态展示终端数 / 等待数)
//
// 行为:
//   - ESC 关
//   - 点 backdrop 关(传 onClose)
//   - autofocus input(NewTaskDialog)
//   - Enter 提交(L1:勾了 worktree 后改成 Cmd+Enter,避免在 branch 字段误触发)

import { For, Show, createSignal, createEffect, onCleanup, onMount, type Component, type JSX } from "solid-js";
import { Folder, FolderOpen, GitBranch, Check, X as XIcon } from "lucide-solid";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { t, ipc, isWindowsPlatform } from "@vibeterm/ui-core";
import type { BranchSpec, TaskDto, WorktreeRef } from "@vibeterm/ipc-types";

/** L1:勾选挂 worktree 时的表单值 */
export interface WorktreeFormValue {
  repoPath: string;
  branchMode: "existing" | "new_from_head";
  branch: string;
  worktreePath: string;
}

export interface NewTaskDialogProps {
  /** 侧栏拖入文件夹时预填的任务名(文件夹名) */
  initialName?: string;
  /** 侧栏拖入文件夹时预填的工作目录路径 */
  initialCwd?: string;
  onClose: () => void;
  /**
   * L1:如果用户勾了 worktree,会先 `git worktree add` 再 createTask({name, cwd: null, worktree})。
   * 失败时抛出异常(对话框不关,在表单内展示错误)。
   */
  onSubmit: (name: string, cwd: string | null, worktree: WorktreeRef | null) => void | Promise<void>;
}

export const NewTaskDialog: Component<NewTaskDialogProps> = (props) => {
  const [name, setName] = createSignal(props.initialName ?? "");
  const [cwd, setCwd] = createSignal(props.initialCwd ?? "");
  const [attachWt, setAttachWt] = createSignal(false);
  const [repoPath, setRepoPath] = createSignal(props.initialCwd ?? "");
  const [repoValid, setRepoValid] = createSignal<null | boolean>(null);
  const [branches, setBranches] = createSignal<string[]>([]);
  const [branchMode, setBranchMode] = createSignal<"existing" | "new_from_head">("new_from_head");
  const [branch, setBranch] = createSignal("");
  const [worktreePath, setWorktreePath] = createSignal("");
  const [worktreePathTouched, setWorktreePathTouched] = createSignal(false);
  const [submitting, setSubmitting] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);
  let inputEl: HTMLInputElement | undefined;

  onMount(() => {
    const timer = setTimeout(() => {
      inputEl?.focus();
      if (props.initialName) inputEl?.select();
    }, 0);
    onCleanup(() => clearTimeout(timer));
  });

  // 对话框已打开时再次拖入新文件夹 → 同步刷新预填名称与路径
  let lastAppliedCwd = props.initialCwd ?? "";
  createEffect(() => {
    const nextCwd = props.initialCwd ?? "";
    const nextName = props.initialName ?? "";
    if (nextCwd && nextCwd !== lastAppliedCwd) {
      lastAppliedCwd = nextCwd;
      setName(nextName);
      setCwd(nextCwd);
      setRepoPath(nextCwd);
      setRepoValid(null);
      if (attachWt()) void validateRepo();
      requestAnimationFrame(() => {
        inputEl?.focus();
        inputEl?.select();
      });
    }
  });

  const onWindowKey = (e: KeyboardEvent) => {
    if (e.isComposing || e.keyCode === 229) return;
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      e.stopImmediatePropagation();
      if (!submitting()) props.onClose();
    }
  };
  window.addEventListener("keydown", onWindowKey, true);
  onCleanup(() => window.removeEventListener("keydown", onWindowKey, true));

  // repoPath 失焦或变化时 → 校验 + 拉分支(validateGen 防并发竞态覆写最新结果)
  let validateGen = 0;
  const validateRepo = async () => {
    const gen = ++validateGen;
    const p = repoPath().trim();
    if (!p) {
      setRepoValid(null);
      setBranches([]);
      return;
    }
    try {
      const ok = await ipc.gitIsRepo(p);
      if (gen !== validateGen) return;
      setRepoValid(ok);
      if (ok) {
        let effectivePath = p;
        try {
          const root = await ipc.gitRepoRoot(p);
          if (gen !== validateGen) return;
          if (root && root !== p) {
            setRepoPath(root);
            effectivePath = root;
          }
        } catch {
          // 忽略,继续用用户输入的 path
        }
        try {
          const br = await ipc.gitListBranches(effectivePath);
          if (gen !== validateGen) return;
          setBranches(br);
        } catch {
          if (gen === validateGen) setBranches([]);
        }
      } else {
        setBranches([]);
      }
    } catch {
      if (gen !== validateGen) return;
      setRepoValid(false);
      setBranches([]);
    }
  };

  // 自动建议 worktree path:<repo>/.worktrees/<branch>(Windows 下用 \ 并规范分支斜杠)
  // 用户手动改过后(touched)不再覆盖
  createEffect(() => {
    if (worktreePathTouched()) return;
    const r = repoPath().trim();
    const b = branch().trim();
    if (r && b && repoValid() === true) {
      const sep = isWindowsPlatform() || r.includes("\\") ? "\\" : "/";
      const normalizedBranch = sep === "\\" ? b.replace(/\//g, "\\") : b;
      setWorktreePath(`${r.replace(/[/\\]+$/, "")}${sep}.worktrees${sep}${normalizedBranch}`);
    } else {
      setWorktreePath("");
    }
  });

  const canSubmit = () => {
    if (submitting()) return false;
    if (!name().trim()) return false;
    if (!attachWt()) return true;
    if (repoValid() !== true) return false;
    if (!branch().trim()) return false;
    if (!worktreePath().trim()) return false;
    return true;
  };

  const submit = async () => {
    if (!canSubmit()) return;
    const n = name().trim();
    setSubmitting(true);
    setError(null);
    try {
      let wt: WorktreeRef | null = null;
      if (attachWt()) {
        // 挂 worktree:先 git_add_worktree,拿到 WorktreeRef 再交给上层 createTask
        const spec: BranchSpec =
          branchMode() === "existing"
            ? { mode: "existing", branch: branch().trim() }
            : { mode: "new_from_head", branch: branch().trim() };
        wt = await ipc.gitAddWorktree(repoPath().trim(), worktreePath().trim(), spec);
      }
      await props.onSubmit(n, attachWt() ? null : cwd().trim() || null, wt);
    } catch (e) {
      setError(ipc.formatIpcError(e));
      setSubmitting(false);
    }
  };

  return (
    <Backdrop onClose={() => { if (!submitting()) props.onClose(); }}>
      <div
        role="dialog"
        aria-modal="true"
        data-testid="new-task-dialog"
        onClick={(e) => e.stopPropagation()}
        onKeyDown={(e) => {
          // 🔴 红线4:IME 组合态下,回车=确认候选词、Esc=取消候选,都不应触发对话框提交/关闭。
          // 否则中文/日文等用户敲回车选词时会被误当"提交"而直接建任务。
          if (e.isComposing || e.keyCode === 229) return;
          // 按钮持焦时 Enter 走按钮自身的点击行为(如取消/浏览目录),不劫持成提交
          if (e.key === "Enter" && !(e.target instanceof HTMLButtonElement)) {
            // L1:勾了 worktree 用 Cmd+Enter 提交,避免误触发
            if (!attachWt() || e.metaKey || e.ctrlKey) {
              e.preventDefault();
              void submit();
            }
          }
        }}
        style={{
          background: "var(--color-surface)",
          border: "1px solid var(--color-border)",
          "border-radius": "10px",
          width: "480px",
          padding: "20px 24px",
          "box-shadow": "var(--vt-shadow-pop, 0 12px 32px rgba(0,0,0,0.5))",
          display: "flex",
          "flex-direction": "column",
          gap: "14px",
          color: "var(--color-text)",
        }}
      >
        <h2 style={{ margin: 0, "font-size": "15px", "font-weight": 600 }}>
          {t("dialog.new_task.title")}
        </h2>
        <label style={labelStyle()}>
          {t("dialog.new_task.name_label")}
          <input
            ref={inputEl}
            data-testid="new-task-name"
            value={name()}
            onInput={(e) => setName(e.currentTarget.value)}
            placeholder={t("dialog.new_task.name_placeholder")}
            style={inputStyle()}
          />
        </label>

        <Show when={!attachWt()}>
          <label style={labelStyle()}>
            <span style={{ display: "flex", "align-items": "center", gap: "6px" }}>
              <Folder size={12} />
              {t("dialog.new_task.cwd_label")}
            </span>
            <div style={{ display: "flex", gap: "4px" }}>
              <input
                data-testid="new-task-cwd"
                value={cwd()}
                onInput={(e) => setCwd(e.currentTarget.value)}
                placeholder="~/projects/foo"
                style={{ ...inputStyle(), flex: 1 }}
              />
              <BrowseBtn testid="new-task-cwd-browse" onPick={setCwd} />
            </div>
          </label>
        </Show>

        {/* L1 worktree section */}
        <label
          style={{
            display: "flex",
            "align-items": "center",
            gap: "8px",
            "font-size": "12px",
            color: "var(--color-text)",
            cursor: "pointer",
            "user-select": "none",
          }}
        >
          <input
            type="checkbox"
            data-testid="new-task-attach-wt"
            checked={attachWt()}
            onChange={(e) => {
              const checked = e.currentTarget.checked;
              if (checked && !repoPath().trim() && cwd().trim()) {
                setRepoPath(cwd().trim());
              }
              setAttachWt(checked);
              if (checked && repoPath().trim()) {
                void validateRepo();
              }
            }}
          />
          <GitBranch size={13} />
          {t("dialog.new_task.attach_worktree")}
        </label>

        <Show when={attachWt()}>
          <div
            data-testid="new-task-wt-section"
            style={{
              display: "flex",
              "flex-direction": "column",
              gap: "10px",
              padding: "12px",
              background: "var(--color-bg)",
              border: "1px solid var(--color-border)",
              "border-radius": "6px",
            }}
          >
            <label style={labelStyle()}>
              <span style={{ display: "flex", "align-items": "center", gap: "6px" }}>
                {t("dialog.new_task.repo_label")}
                <Show when={repoValid() === true}>
                  <Check size={12} style={{ color: "var(--color-status-running)" }} />
                </Show>
                <Show when={repoValid() === false}>
                  <XIcon size={12} style={{ color: "var(--color-status-waiting)" }} />
                </Show>
              </span>
              <div style={{ display: "flex", gap: "4px" }}>
                <input
                  data-testid="new-task-repo-path"
                  value={repoPath()}
                  onInput={(e) => setRepoPath(e.currentTarget.value)}
                  onBlur={validateRepo}
                  placeholder="~/projects/foo"
                  style={{ ...inputStyle(), flex: 1 }}
                />
                <BrowseBtn
                  testid="new-task-repo-path-browse"
                  onPick={(p) => {
                    setRepoPath(p);
                    validateRepo();
                  }}
                />
              </div>
            </label>

            <div style={{ display: "flex", gap: "16px", "font-size": "12px" }}>
              <label style={{ display: "flex", "align-items": "center", gap: "6px", cursor: "pointer" }}>
                <input
                  type="radio"
                  name="branch-mode"
                  data-testid="branch-mode-new"
                  checked={branchMode() === "new_from_head"}
                  onChange={() => setBranchMode("new_from_head")}
                />
                {t("dialog.new_task.branch_mode_new")}
              </label>
              <label style={{ display: "flex", "align-items": "center", gap: "6px", cursor: "pointer" }}>
                <input
                  type="radio"
                  name="branch-mode"
                  data-testid="branch-mode-existing"
                  checked={branchMode() === "existing"}
                  onChange={() => setBranchMode("existing")}
                />
                {t("dialog.new_task.branch_mode_existing")}
              </label>
            </div>

            <label style={labelStyle()}>
              {t("dialog.new_task.branch_label")}
              <input
                data-testid="new-task-branch"
                value={branch()}
                onInput={(e) => setBranch(e.currentTarget.value)}
                list="vt-branches-datalist"
                placeholder={branchMode() === "new_from_head" ? "feature/foo" : "main"}
                style={inputStyle()}
              />
              <datalist id="vt-branches-datalist">
                <For each={branches()}>{(b) => <option value={b} />}</For>
              </datalist>
            </label>

            <label style={labelStyle()}>
              {t("dialog.new_task.worktree_path_label")}
              <div style={{ display: "flex", gap: "4px" }}>
                <input
                  data-testid="new-task-wt-path"
                  value={worktreePath()}
                  onInput={(e) => {
                    setWorktreePath(e.currentTarget.value);
                    setWorktreePathTouched(true);
                  }}
                  placeholder="<repo>/.worktrees/<branch>"
                  style={{ ...inputStyle(), flex: 1 }}
                />
                <BrowseBtn
                  testid="new-task-wt-path-browse"
                  onPick={(p) => {
                    setWorktreePath(p);
                    setWorktreePathTouched(true);
                  }}
                />
              </div>
            </label>
          </div>
        </Show>

        <Show when={error()}>
          <div
            data-testid="new-task-wt-error"
            style={{
              "font-size": "12px",
              color: "var(--color-status-waiting)",
              "white-space": "pre-wrap",
              "word-break": "break-all",
            }}
          >
            {error()}
          </div>
        </Show>

        <div style={{ display: "flex", "justify-content": "flex-end", gap: "8px", "margin-top": "8px" }}>
          <button
            data-testid="new-task-cancel"
            style={btnStyle(false)}
            onClick={() => props.onClose()}
            disabled={submitting()}
          >
            {t("dialog.cancel")}
          </button>
          <button
            data-testid="new-task-submit"
            style={btnStyle(true)}
            onClick={submit}
            disabled={!canSubmit()}
          >
            {submitting() ? t("dialog.new_task.submitting") : t("dialog.new_task.submit")}
          </button>
        </div>
      </div>
    </Backdrop>
  );
};

export interface ConfirmCloseDialogProps {
  task: TaskDto;
  /** 若该任务是父工头,其名下仍存活的子任务数 */
  childCount?: number;
  /** 该任务下所有终端的 status,用于摘要 */
  terminalStatuses: ("idle" | "running" | "waiting_input")[];
  onCancel: () => void;
  /** 确认关闭。`removeWorktree` 仅 task.worktree 存在时由 UI 询问后传 true */
  onConfirm: (removeWorktree: boolean, force: boolean) => void;
}

/** 通用 "浏览目录" 按钮 — 弹 native folder picker, 选中后回填. */
const BrowseBtn: Component<{ testid: string; onPick: (p: string) => void }> = (p) => (
  <button
    type="button"
    data-testid={p.testid}
    title={t("dialog.browse")}
    onClick={async () => {
      try {
        const picked = await openDialog({
          directory: true,
          multiple: false,
        });
        if (typeof picked === "string" && picked) p.onPick(picked);
      } catch (e) {
        console.error("[dialog] pick directory failed", e);
      }
    }}
    style={{
      background: "var(--color-surface)",
      color: "var(--color-text)",
      border: "1px solid var(--color-border)",
      "border-radius": "4px",
      padding: "0 10px",
      cursor: "pointer",
      display: "flex",
      "align-items": "center",
      gap: "4px",
      "font-size": "12px",
    }}
  >
    <FolderOpen size={12} />
  </button>
);

export const ConfirmCloseDialog: Component<ConfirmCloseDialogProps> = (props) => {
  const totalCount = () => props.terminalStatuses.length;
  const waitingCount = () =>
    props.terminalStatuses.filter((s) => s === "waiting_input").length;
  const runningCount = () =>
    props.terminalStatuses.filter((s) => s === "running").length;
  const hasWorktree = () => !!props.task.worktree;
  const wtDirty = () => !!props.task.worktree?.is_dirty;
  const isManagedFleetWt = () =>
    Boolean(
      props.task.worktree?.worktree_path
        .replace(/\\/g, "/")
        .includes("/.vibeterm/worktrees/"),
    );
  const [removeWt, setRemoveWt] = createSignal(isManagedFleetWt());
  const [force, setForce] = createSignal(false);
  let cancelBtn: HTMLButtonElement | undefined;

  onMount(() => {
    const timer = setTimeout(() => cancelBtn?.focus(), 0);
    onCleanup(() => clearTimeout(timer));
  });

  const onWindowKey = (e: KeyboardEvent) => {
    if (e.isComposing || e.keyCode === 229) return;
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      e.stopImmediatePropagation();
      props.onCancel();
    }
  };
  window.addEventListener("keydown", onWindowKey, true);
  onCleanup(() => window.removeEventListener("keydown", onWindowKey, true));

  return (
    <Backdrop onClose={() => props.onCancel()}>
      <div
        role="dialog"
        aria-modal="true"
        data-testid="confirm-close-dialog"
        onClick={(e) => e.stopPropagation()}
        style={{
          background: "var(--color-surface)",
          border: "1px solid var(--color-border)",
          "border-radius": "10px",
          width: "460px",
          padding: "20px 24px",
          "box-shadow": "var(--vt-shadow-pop, 0 12px 32px rgba(0,0,0,0.5))",
          display: "flex",
          "flex-direction": "column",
          gap: "12px",
          color: "var(--color-text)",
        }}
      >
        <h2 style={{ margin: 0, "font-size": "15px", "font-weight": 600 }}>
          {t("dialog.confirm_close.title", { name: props.task.name })}
        </h2>
        <Show when={totalCount() > 0} fallback={
          <p style={{ margin: 0, "font-size": "13px", color: "var(--color-text-2)" }}>
            {t("dialog.confirm_close.no_terminals")}
          </p>
        }>
          <p style={{ margin: 0, "font-size": "13px", color: "var(--color-text-2)", "line-height": "1.6" }}>
            {t("dialog.confirm_close.summary_prefix", { count: totalCount() })}
            <Show when={waitingCount() > 0}>
              <span
                data-testid="confirm-close-waiting-count"
                style={{ color: "var(--color-status-waiting)", "font-weight": 600 }}
              >
                {t("dialog.confirm_close.waiting", { count: waitingCount() })}
              </span>
            </Show>
            <Show when={waitingCount() === 0 && runningCount() > 0}>
              <span style={{ color: "var(--color-status-running)" }}>
                {t("dialog.confirm_close.running", { count: runningCount() })}
              </span>
            </Show>
          </p>
        </Show>

        <Show when={(props.childCount ?? 0) > 0}>
          <div
            data-testid="confirm-close-children-note"
            style={{
              "font-size": "12px",
              padding: "8px 10px",
              background: "var(--color-bg)",
              border: "1px solid var(--color-border)",
              "border-radius": "6px",
              color: "var(--color-text-2)",
            }}
          >
            {`Closing this Foreman keeps its ${props.childCount} child worker(s) alive as top-level tasks.`}
          </div>
        </Show>

        <Show when={hasWorktree()}>
          <div
            data-testid="confirm-close-wt-section"
            style={{
              "font-size": "12px",
              padding: "10px 12px",
              background: "var(--color-bg)",
              border: "1px solid var(--color-border)",
              "border-radius": "6px",
              display: "flex",
              "flex-direction": "column",
              gap: "8px",
            }}
          >
            <div style={{ color: "var(--color-text-2)" }}>
              <GitBranch size={11} style={{ display: "inline", "margin-right": "4px" }} />
              {props.task.worktree?.branch ?? "(detached)"} · {props.task.worktree?.worktree_path}
            </div>
            <label style={{ display: "flex", "align-items": "center", gap: "6px", cursor: "pointer" }}>
              <input
                type="checkbox"
                data-testid="confirm-close-remove-wt"
                checked={removeWt()}
                onChange={(e) => setRemoveWt(e.currentTarget.checked)}
              />
              {t("dialog.confirm_close.remove_worktree")}
            </label>
            <Show when={removeWt() && wtDirty()}>
              <label
                style={{
                  display: "flex",
                  "align-items": "center",
                  gap: "6px",
                  cursor: "pointer",
                  color: "var(--color-status-waiting)",
                }}
              >
                <input
                  type="checkbox"
                  data-testid="confirm-close-force"
                  checked={force()}
                  onChange={(e) => setForce(e.currentTarget.checked)}
                />
                {t("dialog.confirm_close.force_dirty")}
              </label>
            </Show>
          </div>
        </Show>

        <div style={{ display: "flex", "justify-content": "flex-end", gap: "8px", "margin-top": "8px" }}>
          <button
            ref={cancelBtn}
            data-testid="confirm-close-cancel"
            style={btnStyle(false)}
            onClick={() => props.onCancel()}
          >
            {t("dialog.cancel")}
          </button>
          <button
            data-testid="confirm-close-submit"
            style={{
              ...btnStyle(true),
              background: "var(--color-status-waiting)",
              "border-color": "var(--color-status-waiting)",
            }}
            onClick={() => props.onConfirm(removeWt(), force())}
            disabled={removeWt() && wtDirty() && !force()}
          >
            {t("dialog.confirm_close.submit")}
          </button>
        </div>
      </div>
    </Backdrop>
  );
};

export interface ConfirmDialogProps {
  message: string;
  title?: string;
  confirmLabel?: string;
  cancelLabel?: string;
  danger?: boolean;
  testid?: string;
  onCancel: () => void;
  onConfirm: () => void;
}

export const ConfirmDialog: Component<ConfirmDialogProps> = (props) => {
  let cancelBtn: HTMLButtonElement | undefined;

  onMount(() => {
    const timer = setTimeout(() => cancelBtn?.focus(), 0);
    onCleanup(() => clearTimeout(timer));
  });

  const onWindowKey = (e: KeyboardEvent) => {
    if (e.isComposing || e.keyCode === 229) return;
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      e.stopImmediatePropagation();
      props.onCancel();
    }
  };
  window.addEventListener("keydown", onWindowKey, true);
  onCleanup(() => window.removeEventListener("keydown", onWindowKey, true));

  return (
    <Backdrop onClose={() => props.onCancel()}>
      <div
        role="dialog"
        aria-modal="true"
        data-testid={props.testid ?? "confirm-dialog"}
        onClick={(e) => e.stopPropagation()}
        style={modalCardStyle("420px")}
      >
        <Show when={props.title}>
          <h2 style={{ margin: 0, "font-size": "15px", "font-weight": 600 }}>{props.title}</h2>
        </Show>
        <p style={{ margin: 0, "font-size": "13px", color: "var(--color-text)", "line-height": "1.6", "white-space": "pre-wrap" }}>
          {props.message}
        </p>
        <div style={{ display: "flex", "justify-content": "flex-end", gap: "8px", "margin-top": "8px" }}>
          <button
            ref={cancelBtn}
            type="button"
            data-testid="confirm-dialog-cancel"
            style={btnStyle(false)}
            onClick={() => props.onCancel()}
          >
            {props.cancelLabel ?? t("dialog.cancel")}
          </button>
          <button
            type="button"
            data-testid="confirm-dialog-confirm"
            style={
              props.danger
                ? {
                    ...btnStyle(true),
                    background: "var(--color-status-waiting)",
                    "border-color": "var(--color-status-waiting)",
                  }
                : btnStyle(true)
            }
            onClick={() => props.onConfirm()}
          >
            {props.confirmLabel ?? t("dialog.confirm_close.submit")}
          </button>
        </div>
      </div>
    </Backdrop>
  );
};

export interface PromptDialogProps {
  message: string;
  title?: string;
  placeholder?: string;
  initialValue?: string;
  submitLabel?: string;
  cancelLabel?: string;
  testid?: string;
  onCancel: () => void;
  onSubmit: (value: string) => void;
}

export const PromptDialog: Component<PromptDialogProps> = (props) => {
  const [value, setValue] = createSignal("");
  let inputEl: HTMLInputElement | undefined;

  onMount(() => {
    if (props.initialValue) setValue(props.initialValue);
    const timer = setTimeout(() => {
      inputEl?.focus();
      inputEl?.select();
    }, 0);
    onCleanup(() => clearTimeout(timer));
  });

  const onWindowKey = (e: KeyboardEvent) => {
    if (e.isComposing || e.keyCode === 229) return;
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      e.stopImmediatePropagation();
      props.onCancel();
    }
  };
  window.addEventListener("keydown", onWindowKey, true);
  onCleanup(() => window.removeEventListener("keydown", onWindowKey, true));

  const submit = () => {
    const v = value().trim();
    if (!v) return;
    props.onSubmit(v);
  };

  return (
    <Backdrop onClose={() => props.onCancel()}>
      <div
        role="dialog"
        aria-modal="true"
        data-testid={props.testid ?? "prompt-dialog"}
        onClick={(e) => e.stopPropagation()}
        style={modalCardStyle("420px")}
      >
        <Show when={props.title}>
          <h2 style={{ margin: 0, "font-size": "15px", "font-weight": 600 }}>{props.title}</h2>
        </Show>
        <label style={labelStyle()}>
          <span style={{ color: "var(--color-text)", "font-size": "13px" }}>{props.message}</span>
          <input
            ref={inputEl}
            data-testid="prompt-dialog-input"
            value={value()}
            placeholder={props.placeholder}
            onInput={(e) => setValue(e.currentTarget.value)}
            onKeyDown={(e) => {
              if (e.isComposing || e.keyCode === 229) return;
              if (e.key === "Enter") {
                e.preventDefault();
                submit();
              }
            }}
            style={inputStyle()}
          />
        </label>
        <div style={{ display: "flex", "justify-content": "flex-end", gap: "8px", "margin-top": "8px" }}>
          <button
            type="button"
            data-testid="prompt-dialog-cancel"
            style={btnStyle(false)}
            onClick={() => props.onCancel()}
          >
            {props.cancelLabel ?? t("dialog.cancel")}
          </button>
          <button
            type="button"
            data-testid="prompt-dialog-submit"
            style={btnStyle(true)}
            onClick={submit}
            disabled={!value().trim()}
          >
            {props.submitLabel ?? t("prompts.add")}
          </button>
        </div>
      </div>
    </Backdrop>
  );
};

export interface AlertDialogProps {
  message: string;
  title?: string;
  okLabel?: string;
  testid?: string;
  onClose: () => void;
}

export const AlertDialog: Component<AlertDialogProps> = (props) => {
  let okBtn: HTMLButtonElement | undefined;

  onMount(() => {
    const timer = setTimeout(() => okBtn?.focus(), 0);
    onCleanup(() => clearTimeout(timer));
  });

  const onWindowKey = (e: KeyboardEvent) => {
    if (e.isComposing || e.keyCode === 229) return;
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      e.stopImmediatePropagation();
      props.onClose();
    }
  };
  window.addEventListener("keydown", onWindowKey, true);
  onCleanup(() => window.removeEventListener("keydown", onWindowKey, true));

  return (
    <Backdrop onClose={() => props.onClose()}>
      <div
        role="dialog"
        aria-modal="true"
        data-testid={props.testid ?? "alert-dialog"}
        onClick={(e) => e.stopPropagation()}
        style={modalCardStyle("400px")}
      >
        <Show when={props.title}>
          <h2 style={{ margin: 0, "font-size": "15px", "font-weight": 600 }}>{props.title}</h2>
        </Show>
        <p style={{ margin: 0, "font-size": "13px", color: "var(--color-text)", "line-height": "1.6", "white-space": "pre-wrap" }}>
          {props.message}
        </p>
        <div style={{ display: "flex", "justify-content": "flex-end", gap: "8px", "margin-top": "8px" }}>
          <button
            ref={okBtn}
            type="button"
            data-testid="alert-dialog-ok"
            style={btnStyle(true)}
            onClick={() => props.onClose()}
          >
            {props.okLabel ?? t("statusbar.close")}
          </button>
        </div>
      </div>
    </Backdrop>
  );
};

function modalCardStyle(width: string) {
  return {
    background: "var(--color-surface)",
    border: "1px solid var(--color-border)",
    "border-radius": "10px",
    width,
    "max-width": "90vw",
    padding: "20px 24px",
    "box-shadow": "var(--vt-shadow-pop, 0 12px 32px rgba(0,0,0,0.5))",
    display: "flex",
    "flex-direction": "column" as const,
    gap: "12px",
    color: "var(--color-text)",
  };
}

const Backdrop: Component<{ onClose: () => void; children: JSX.Element }> = (p) => (
  <div
    onClick={() => p.onClose()}
    style={{
      position: "fixed",
      inset: 0,
      background: "rgba(0,0,0,0.5)",
      display: "flex",
      "justify-content": "center",
      "align-items": "center",
      "z-index": 2100,
    }}
  >
    {p.children}
  </div>
);

function labelStyle() {
  return {
    display: "flex",
    "flex-direction": "column" as const,
    gap: "6px",
    "font-size": "12px",
    color: "var(--color-text-2)",
  };
}

function inputStyle() {
  return {
    background: "var(--color-bg)",
    color: "var(--color-text)",
    border: "1px solid var(--color-border)",
    "border-radius": "4px",
    padding: "6px 10px",
    "font-size": "13px",
    "font-family": "inherit",
  };
}

function btnStyle(primary: boolean) {
  return {
    background: primary ? "var(--color-accent)" : "transparent",
    color: primary ? "white" : "var(--color-text)",
    border: `1px solid ${primary ? "var(--color-accent)" : "var(--color-border)"}`,
    "border-radius": "4px",
    padding: "6px 14px",
    "font-size": "13px",
    "font-family": "inherit",
    cursor: "pointer",
  };
}
