// status-bar/popover/TerminalPanel.tsx — 终端工作区与 Git 段.
//
// 消除旧版「标题写 TASK、第一行又重复写 Task;标题写 CWD、第一行又重复写 CWD」的冗余标签,
// 同时 100% 保留任务名、状态语义胶囊、worktree、agent、完整目录、分支、commit、ahead/behind、变更、stash 与 PR 数值。

import { Show, type Component } from "solid-js";
import { t } from "../../i18n";
import type { RenderContext } from "../widgets";
import { Row, Section, StatusPill } from "./atoms";

export const TerminalPanel: Component<{ ctx: RenderContext }> = (props) => {
  const cwd = () => props.ctx.cwd();
  const git = () => props.ctx.git();
  const gitStashCount = () => props.ctx.gitStashCount();
  const prStatus = () => props.ctx.prStatus();
  const task = () => props.ctx.task();
  const kind = () => props.ctx.agentKind();

  return (
    <>
      <Show when={task()}>
        {(tk) => (
          <Section title={t("statusbar.popover.task")}>
            <div
              style={{
                display: "flex",
                "align-items": "center",
                "justify-content": "space-between",
                gap: "12px",
                "padding-top": "1px",
              }}
            >
              <span
                style={{
                  "font-size": "13px",
                  "font-weight": 600,
                  color: "var(--color-text)",
                  overflow: "hidden",
                  "text-overflow": "ellipsis",
                  "white-space": "nowrap",
                }}
                title={tk().name}
              >
                {tk().name}
              </span>
              <StatusPill status={tk().status} />
            </div>
            <Show when={tk().worktree}>
              <Row
                label={t("statusbar.popover.worktree")}
                value={`${tk().worktree!.worktree_path.split(/[/\\]/).filter(Boolean).pop() ?? ""}${
                  tk().worktree!.branch ? ` · ${tk().worktree!.branch}` : ""
                }`}
                mono
              />
            </Show>
            <Show when={kind()}>
              <Row label={t("statusbar.popover.agent")} value={kind()!} />
            </Show>
          </Section>
        )}
      </Show>

      <Show when={cwd() || git()}>
        <Section title={t("statusbar.popover.tab.terminal")}>
          <Show when={cwd()}>
            <Row label={t("statusbar.popover.cwd")} value={cwd()!} mono />
          </Show>
          <Show when={git()?.branch}>
            <Row label={t("statusbar.popover.branch")} value={git()!.branch!} mono />
          </Show>
          <Show when={git()?.head}>
            <Row label={t("statusbar.popover.commit")} value={git()!.head.slice(0, 12)} mono />
          </Show>
          <Show when={git() && (git()!.ahead > 0 || git()!.behind > 0)}>
            <Row
              label={t("statusbar.popover.tracking")}
              value={`${git()!.ahead > 0 ? `↑${git()!.ahead}` : ""}${
                git()!.behind > 0 ? ` ↓${git()!.behind}` : ""
              }`.trim()}
            />
          </Show>
          <Show
            when={
              git() &&
              ((git()!.staged ?? 0) > 0 ||
                (git()!.unstaged ?? 0) > 0 ||
                (git()!.untracked ?? 0) > 0)
            }
            fallback={
              <Show when={git()?.branch}>
                <Row
                  label={t("statusbar.popover.changes")}
                  value={t("statusbar.popover.no_changes")}
                />
              </Show>
            }
          >
            <Row
              label={t("statusbar.popover.changes")}
              value={[
                (git()!.staged ?? 0) > 0 ? `staged ${git()!.staged}` : null,
                (git()!.unstaged ?? 0) > 0 ? `unstaged ${git()!.unstaged}` : null,
                (git()!.untracked ?? 0) > 0 ? `untracked ${git()!.untracked}` : null,
              ]
                .filter(Boolean)
                .join(" · ")}
            />
          </Show>
          <Show when={gitStashCount() > 0}>
            <Row label={t("statusbar.popover.stash")} value={String(gitStashCount())} />
          </Show>
          <Show when={prStatus()}>
            <Row label={t("statusbar.popover.pr")} value={prStatus()!} />
          </Show>
        </Section>
      </Show>
    </>
  );
};
